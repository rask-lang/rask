// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Written types → checker types.

use rask_ast::Span;
use rask_ast::ty::TypeExpr;
use rask_ast::WrittenAt;

use rask_types::TypeDef;
use super::type_table::{TypeTable, WrittenType};
use super::errors::{TypeArgSite, TypeError};
use super::TypeChecker;

use rask_types::{ArrayLen, FnParam, GenericArg, Type, TypeId};

impl TypeChecker {
    /// A type the program wrote, resolved, with anything wrong with it
    /// reported at `span`. `None` after reporting, so the caller falls back
    /// the way it does for any type it can't use.
    ///
    /// The one place a written type's errors get reported. Resolution happens
    /// in many places, several of them more than once for the same type, and
    /// those stay quiet: each position the program writes a type in reports
    /// through here exactly once.
    ///
    /// Four things can be wrong: the shape (`Box2<i64, string>` on a
    /// one-parameter `Box2`), which resolution itself refuses; a name that
    /// names nothing (PC2); a value past the size cap (VS12); and a fixed
    /// array of values that must be consumed (RC6). Resolution
    /// can't judge the name or the size, because an unknown name and a type parameter
    /// come out the same, so they're asked here against the parameters in
    /// scope at this position. Resolution outside the checker (MIR's
    /// signatures) has no such scope and would size `Pair<T>` with `T` read
    /// as a concrete type.
    pub(super) fn resolve_written(&mut self, ty: &TypeExpr, span: Span) -> Option<Type> {
        self.resolve_written_shape(ty, span).ok()
    }

    /// `resolve_written`, keeping the type of one refused for what it is
    /// rather than how it's built: too large (VS12) or a fixed array of
    /// resources (RC6). That type is still the right shape for the value
    /// that fills it. Left with nothing to go by, `let a: [Heap<Conn>?; 2]
    /// = [Heap(..), none]` couldn't tell the `none` was an empty optional
    /// and got a second, wrong error on top of RC6's (#2500).
    pub(super) fn resolve_written_shape(&mut self, ty: &TypeExpr, span: Span) -> Result<Type, Option<Type>> {
        let resolved = match resolve_type_expr(ty, &self.types) {
            Ok(t) => t,
            Err(e) => {
                self.errors.push(e.at(span));
                return Err(None);
            }
        };
        let unknown = self.unknown_type_names(&resolved);
        if !unknown.is_empty() {
            for name in unknown {
                self.report_unknown_type_name(name, span);
            }
            return Err(None);
        }
        if let Some(e) = self.misplaced_type_arg(&resolved, span) {
            self.errors.push(e);
            return Err(None);
        }
        if let Some((ty, bytes)) = self.types.first_too_large(&resolved) {
            self.errors.push(TypeError::ValueTooLarge { ty, bytes, span });
            return Err(Some(resolved));
        }
        if let Some(array) = self.types.resource_array(&resolved) {
            let within = (array != resolved).then(|| resolved.clone());
            self.errors.push(TypeError::ResourceArray { array, within, span });
            return Err(Some(resolved));
        }
        Ok(resolved)
    }

    /// A type argument of the wrong kind anywhere in `ty`: a number for a
    /// type parameter, `Bag<4>`, or a type for a `comptime` length,
    /// `Buf<i64>`. Lowering has no way to build either, and crashed on both
    /// (#3021).
    ///
    /// A type parameter written as the argument is judged only inside a
    /// function body, where every length in scope is known. In a signature
    /// or a field, `check_param_kinds` judges the declaration's own names.
    pub(super) fn misplaced_type_arg(&self, ty: &Type, span: Span) -> Option<TypeError> {
        let found = std::cell::RefCell::new(None);
        let length = |arg: &Type| match arg {
            Type::Len(_) => true,
            Type::UnresolvedNamed(n) => self.is_length_param(n),
            _ => false,
        };
        ty.contains(&|t| {
            // A compiler-provided type has no declaration and takes types
            // only: `Heap<4>`, `Channel<4>`, `Option<4>`, `N or E`, `(N, i64)`.
            let (name, parts): (String, Vec<&Type>) = match t {
                Type::UnresolvedGeneric { name, args } => {
                    (name.clone(), args.iter().map(|GenericArg::Type(a)| &**a).collect())
                }
                Type::Result { ok, .. } if t.is_option() => ("Option".to_string(), vec![&**ok]),
                Type::Result { ok, err } => ("Result".to_string(), vec![&**ok, &**err]),
                Type::Tuple(elems) | Type::Union(elems) => (self.fmt_ty(t), elems.iter().collect()),
                Type::Array { elem, .. } | Type::RawPtr(elem) => (self.fmt_ty(t), vec![&**elem]),
                Type::Heap(inner) => ("Heap".to_string(), vec![&**inner]),
                Type::Fn { params, ret } => {
                    (self.fmt_ty(t), params.iter().map(|p| &p.ty).chain([&**ret]).collect())
                }
                _ => (String::new(), Vec::new()),
            };
            if let Some(arg) = parts.into_iter().find(|a| length(a)) {
                *found.borrow_mut() = Some(TypeError::TypeArgKind {
                    name,
                    param: String::new(),
                    wants_length: false,
                    found: self.fmt_ty(arg),
                    span,
                });
                return true;
            }
            let Type::Generic { base, args } = t else { return false };
            for (i, GenericArg::Type(arg)) in args.iter().enumerate() {
                let is_length = match &**arg {
                    Type::Len(_) => true,
                    Type::UnresolvedNamed(n) if self.is_length_param(n) => true,
                    // In a body every length in scope is known, so any other
                    // parameter is a type.
                    Type::UnresolvedNamed(n) if self.types.is_type_param_in_scope(n) => {
                        if self.current_comptime_params.is_none() {
                            continue;
                        }
                        false
                    }
                    Type::Var(_) | Type::Error => continue,
                    _ => false,
                };
                let wants_length = self.types.arg_is_length(*base, i);
                if is_length != wants_length {
                    let param = self
                        .types
                        .get(*base)
                        .and_then(|d| d.type_params().get(i).cloned())
                        .unwrap_or_default();
                    *found.borrow_mut() = Some(TypeError::TypeArgKind {
                        name: self.types.type_name(*base),
                        param,
                        wants_length,
                        found: self.fmt_ty(arg),
                        span,
                    });
                    return true;
                }
            }
            false
        });
        found.into_inner()
    }

    /// Resolve written types with `params` in scope on top of whatever
    /// encloses them: a declaration's own, for its header and members.
    pub(super) fn with_type_params<R>(
        &mut self,
        params: Vec<String>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let outer = self.types.push_type_params(params);
        let out = f(self);
        self.types.pop_type_params(outer);
        out
    }

    /// Run a pass one declaration at a time, each in its own code's names.
    pub(super) fn per_decl(&mut self, decls: &[rask_ast::decl::Decl], pass: fn(&mut Self, &[rask_ast::decl::Decl])) {
        for decl in decls {
            self.in_code_at(decl.span, |this| pass(this, std::slice::from_ref(decl)));
        }
    }

    /// Run `f` reading type names the way the code at `span` does: the
    /// stdlib's names for stdlib code, else the names its package sees.
    /// Inside stdlib code everything stays the stdlib's (#1624). An empty
    /// span is code the compiler wrote (a derived `eq`), which names no file:
    /// whoever wrote it has already set the context it is read in.
    pub(super) fn in_code_at<R>(&mut self, span: Span, f: impl FnOnce(&mut Self) -> R) -> R {
        let outer_mode = self.types.stdlib_mode;
        let outer_pkg = self.types.package;
        let outer_file = self.types.stdlib_file;
        let written_by_compiler = span.start == span.end;
        if !written_by_compiler {
            if rask_stdlib::is_stdlib_span(span) {
                self.types.stdlib_mode = true;
                self.types.stdlib_file = Some(span.file_id);
            } else if outer_mode {
                // A program's span inside stdlib code: a template's copy.
                // Its names stay the stdlib file's.
            } else {
                self.types.package = self.resolved.file_packages.get(&span.file_id).copied();
            }
        }
        let out = f(self);
        self.types.stdlib_mode = outer_mode;
        self.types.package = outer_pkg;
        self.types.stdlib_file = outer_file;
        out
    }
}

/// The checker's type for a written one.
pub fn resolve_type_expr(ty: &TypeExpr, types: &TypeTable) -> Result<Type, TypeError> {
    let resolve_all = |ts: &[TypeExpr]| -> Result<Vec<Type>, TypeError> {
        ts.iter().map(|t| resolve_type_expr(t, types)).collect()
    };
    match ty {
        TypeExpr::Unit => Ok(Type::Unit),
        TypeExpr::NoneType => Ok(Type::None),
        TypeExpr::NoReturn => Ok(Type::Never),
        TypeExpr::Union(parts) => {
            let members = resolve_all(parts)?;
            // U5: the canonical union dedups its members, so a repeat has to
            // be caught while the written list is still here. `A | A` would
            // otherwise quietly become `A`.
            if let Some(i) = (1..members.len()).find(|&i| members[..i].contains(&members[i])) {
                let variant = members[i].clone();
                return Err(TypeError::DuplicateSumVariant {
                    // As written: the canonical form has already merged the repeat.
                    ty: Type::Union(members),
                    variant,
                    span: Span::new(0, 0),
                });
            }
            Ok(Type::union_named(members, |id| Some(types.type_name(id))))
        }
        TypeExpr::Optional(inner) => Ok(Type::option(resolve_type_expr(inner, types)?)),
        TypeExpr::Result { ok, err } => Ok(Type::Result {
            ok: Box::new(resolve_type_expr(ok, types)?),
            err: Box::new(resolve_type_expr(err, types)?),
        }),
        TypeExpr::Tuple(elems) => Ok(Type::Tuple(resolve_all(elems)?)),
        TypeExpr::Array { elem, len } => {
            let elem = resolve_type_expr(elem, types)?;
            // A literal size, a `comptime N` parameter (which stays `N` until
            // a call binds it), or a module-level `const`. The parameter
            // shadows a const of the same name, as it would any other name.
            // Whether a parameter used here is a length rather than a type is
            // the declaration's check (`check_param_kinds`).
            let len = if let Ok(n) = len.parse() {
                ArrayLen::Known(n)
            } else if let Some(bound) = types.bound_type_param(len) {
                // A copy checked for `Ring<3>` binds `N` to the length 3.
                // Missing this, `[i64; N]` in that copy said `N` isn't an
                // array length (#3025).
                ArrayLen::of(bound.clone())
            } else if types.is_type_param_in_scope(len) {
                ArrayLen::Of(Box::new(Type::UnresolvedNamed(len.clone())))
            } else if let Some(n) = types.const_length(len) {
                ArrayLen::Known(n)
            } else {
                return Err(TypeError::GenericError(
                    format!(
                        "`{len}` isn't an array length: write a number, a module `const`, \
                         or declare `comptime {len}: usize` on the function or type"
                    ),
                    Span::new(0, 0),
                ));
            };
            Ok(Type::Array { elem: Box::new(elem), len })
        }
        // `[N]T` is a layout spelling for `@binary` fields, not a value type.
        TypeExpr::FixedCount { .. } => Err(TypeError::GenericError(
            format!("`{}` is only a field layout in a `@binary` struct", ty.source()),
            Span::new(0, 0),
        )),
        TypeExpr::RawPtr(inner) => Ok(Type::RawPtr(Box::new(resolve_type_expr(inner, types)?))),
        TypeExpr::ArrayView(elem) => Ok(Type::ArrayView(Box::new(resolve_type_expr(elem, types)?))),
        // Already resolved once: the id is the declaration, whatever its name
        // finds from here.
        TypeExpr::Declared { id, args, .. } if args.is_empty() => Ok(Type::Named(TypeId(*id))),
        TypeExpr::Declared { id, args, .. } => {
            let id = TypeId(*id);
            resolve_generic(&types.type_name(id), Some(id), resolve_type_args(args, types)?, types)
        }
        TypeExpr::Func { params, ret } => Ok(Type::Fn {
            params: params
                .iter()
                .map(|p| Ok(FnParam { mode: p.mode, ty: resolve_type_expr(&p.ty, types)? }))
                .collect::<Result<_, TypeError>>()?,
            ret: Box::new(resolve_type_expr(ret, types)?),
        }),
        // A qualified name is the module's interface under the name the table
        // holds it by — the same unwrapping `resolve_named` does for
        // `io.Buffer`. Without it, `any io.Writer` named an interface nothing
        // could satisfy.
        // `any i64` and `any Point` named a box with no methods to reach, and
        // nothing stopped either (#1726).
        TypeExpr::Any(inner) => {
            if !crate::interfaces::InterfaceChecker::new(types).names_an_interface(inner) {
                return Err(TypeError::NoSuchInterface {
                    interface_name: inner.to_string(),
                    known: Vec::new(),
                    span: Span::new(0, 0),
                });
            }
            let written_args = inner
                .args()
                .iter()
                .map(|a| resolve_type_expr(a, types))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(types.interface_object_written(inner, written_args))
        }
        TypeExpr::Int(n) => Err(TypeError::GenericError(
            format!("`{}` is a value, not a type", n),
            Span::new(0, 0),
        )),
        TypeExpr::Named { path, args, at } => resolve_named_expr(path, args, *at, types),
    }
}

fn resolve_named_expr(
    path: &[String],
    args: &[TypeExpr],
    at: WrittenAt,
    types: &TypeTable,
) -> Result<Type, TypeError> {
    // Navigation reads which declaration a spelling named; type parameters
    // and projections are left out.
    let declared = |ty: &Type| match ty {
        Type::Named(id) | Type::Generic { base: id, .. } => types.note_written(at, WrittenType::Decl(*id)),
        _ => {}
    };
    // `io.Buffer` is the module's `Buffer`, whatever the program calls its
    // own types (#1470).
    let (path, module) = match path {
        [module, rest @ ..] if !rest.is_empty() && types.module_named(module).is_some() => {
            (rest, Some(module.as_str()))
        }
        _ => (path, None),
    };
    if let (Some(module), [name]) = (module, path) {
        if let Some(id) = types.module_type_id(module, name) {
            types.note_written(at, WrittenType::Decl(id));
            if args.is_empty() {
                return Ok(Type::Named(id));
            }
            let args = resolve_type_args(args, types)?;
            return resolve_generic(name, Some(id), args, types);
        }
        // `memory.Heap<T>` is the compiler's `Heap`, which has no
        // declaration to pin, so it can't go through the name: that found a
        // program's own `enum Heap` instead.
        if name == "Heap" && types.module_named(module) == Some("memory") {
            return builtin_heap(resolve_type_args(args, types)?);
        }
    }

    // AT3: a projection — `Self.Out`, `T.Out`. A dot that isn't one of these
    // belongs to a C namespace, registered under its dotted spelling.
    if let [head, tail] = path {
        if args.is_empty() && is_projection(head, tail, types) {
            return Ok(Type::Assoc {
                base: Box::new(resolve_named_expr(std::slice::from_ref(head), &[], WrittenAt::NONE, types)?),
                name: tail.clone(),
            });
        }
    }

    let name = path.join(".");

    if !args.is_empty() {
        if let Some(expanded) = types.alias_at(&name, args) {
            if let Some(alias) = types.alias(&name) {
                types.note_written(at, WrittenType::Alias(alias.symbol));
            }
            return resolve_type_expr(&expanded, types);
        }
        // `import sync.Shared as Sh`, then `Sh<i64>`: an import alias renames
        // the declaration, so the arguments are the declaration's. The same
        // for `import memory.Heap as Box`, whose target is `memory.Heap`.
        if let Some(alias) = types.alias(&name).filter(|a| a.params.is_empty()) {
            let renamed = match &alias.target {
                TypeExpr::Declared { id, name: decl, args: none } if none.is_empty() => {
                    Some(TypeExpr::Declared { id: *id, name: decl.clone(), args: args.to_vec() })
                }
                TypeExpr::Named { path, args: none, at } if none.is_empty() && path.len() == 2 => {
                    Some(TypeExpr::Named { path: path.clone(), args: args.to_vec(), at: *at })
                }
                _ => None,
            };
            if let Some(renamed) = renamed {
                return resolve_type_expr(&renamed, types);
            }
        }
        // `Ints<string>` on a non-generic alias, or a miscount on a generic
        // one: the arguments went nowhere and the alias's own target stood
        // (#1726).
        if let Some(alias) = types.alias(&name) {
            return Err(TypeError::TypeArgCount {
                name,
                params: alias.params.clone(),
                expected: alias.params.len(),
                found: args.len(),
                site: TypeArgSite::Type,
                span: Span::new(0, 0),
            });
        }
        // `T<i64>`: a type parameter stands for a whole type.
        if types.is_type_param_in_scope(&name) {
            return Err(TypeError::TypeArgCount {
                name,
                params: Vec::new(),
                expected: 0,
                found: args.len(),
                site: TypeArgSite::Type,
                span: Span::new(0, 0),
            });
        }
        let args = resolve_type_args(args, types)?;
        let ty = resolve_generic(&name, None, args, types)?;
        declared(&ty);
        return Ok(ty);
    }

    // A declared type parameter wins over a type of the same name. Without
    // this, `struct Holder<Output>` resolved `Output` to the stdlib's
    // `os.Output` and every use of the field mismatched against a type nobody
    // wrote (#915).
    if let Some(ty) = types.bound_type_param(&name) {
        return Ok(ty.clone());
    }
    if types.is_type_param_in_scope(&name) {
        return Ok(Type::UnresolvedNamed(name));
    }
    // Bare `Error` means the erased error box, same as `any Error` (#1095),
    // where the name is the interface: a program's own `struct Error` is
    // that struct. After the type-parameter check on purpose: a `<Error>`
    // parameter is still the parameter.
    let alias = types.alias(&name).map(|a| a.symbol);
    if let Some(symbol) = alias {
        types.note_written(at, WrittenType::Alias(symbol));
    }
    match types.lookup(&name) {
        Some(Type::Named(id))
            if rask_ast::interfaces::is_bare_error(&name)
                && matches!(types.get(id), Some(rask_types::TypeDef::Interface { .. })) =>
        {
            types.note_written(at, WrittenType::Decl(id));
            Ok(types.interface_object("Error"))
        }
        Some(ty) => {
            if alias.is_none() {
                declared(&ty);
            }
            Ok(ty)
        }
        None => Ok(Type::UnresolvedNamed(name)),
    }
}

/// Written type arguments, resolved.
fn resolve_type_args(args: &[TypeExpr], types: &TypeTable) -> Result<Vec<GenericArg>, TypeError> {
    args.iter()
        .map(|a| match a {
            // A length argument (`Buf<4>`) is a length type, the same as one
            // a call infers.
            TypeExpr::Int(n) => n
                .parse::<usize>()
                .map(|n| GenericArg::Type(Box::new(Type::Len(n))))
                .map_err(|_| TypeError::GenericError(
                    format!("`{}` is not a size", n),
                    Span::new(0, 0),
                )),
            t => Ok(GenericArg::Type(Box::new(resolve_type_expr(t, types)?))),
        })
        .collect()
}

/// `Name<args>` once the arguments are resolved. `pinned` is the declaration
/// a module-qualified spelling already named; `None` looks the name up.
fn resolve_generic(
    name: &str,
    pinned: Option<TypeId>,
    args: Vec<GenericArg>,
    types: &TypeTable,
) -> Result<Type, TypeError> {
    if let Some((params, required)) = declared_params(name, pinned, types) {
        let found = args.len();
        if found < required || found > params.len() {
            return Err(TypeError::TypeArgCount {
                name: name.to_string(),
                expected: if found > params.len() { params.len() } else { required },
                params,
                found,
                site: TypeArgSite::Type,
                span: Span::new(0, 0),
            });
        }
    }
    match name {
        // `Heap<T>` keeps its wrapper. HP5 says it behaves as `T`, and this
        // used to implement that by unwrapping — which is transparency and
        // erasure at once. Nothing downstream could tell a block from the value
        // in it, so `func() -> Heap<i64>` was checked as `func() -> i64` and
        // `*f()` had nothing to load through. `unify` peels it instead (#1256).
        // A program's own `struct Heap<T>` is its own type: written as a
        // return type, it was the built-in, and `return Heap(items: …)` didn't
        // match it (#2872).
        "Heap" if args.len() == 1 && pinned.is_none() && !types.program_declares(name) => builtin_heap(args),
        // `Shared<T, S = Readers>` (conc.sync/SH2). The strategy is a defaulted
        // type parameter, so fill it in rather than leaving the arity short:
        // while `Shared<T>` carried no strategy, unify had nothing to compare
        // and a `Local` box flowed into a `Readers` annotation unchallenged —
        // then deadlocked at the first access (#960).
        _ if args.len() == 1 && names_shared(name, pinned, types) => {
            let readers = types.stdlib_type("Readers").expect("stdlib/sync.rk declares `Readers`");
            let mut args = args;
            args.push(GenericArg::Type(Box::new(Type::Named(readers))));
            Ok(generic_named(name, pinned, args, types))
        }
        // type.simd/T1: `Lanes<T, N>`, compiler-provided like `Heap`.
        _ if names_builtin_lanes(name, pinned, types) => lanes(args, types),
        "Option" if args.len() == 1 => match args.into_iter().next() {
            Some(GenericArg::Type(ty)) => Ok(Type::option(*ty)),
            _ => Err(TypeError::GenericError(
                "Option expects a type argument, not a const".to_string(),
                Span::new(0, 0),
            )),
        },
        "Result" if args.len() == 2 => {
            let mut iter = args.into_iter();
            match (iter.next(), iter.next()) {
                (Some(GenericArg::Type(ok)), Some(GenericArg::Type(err))) => Ok(Type::Result { ok, err }),
                _ => Err(TypeError::GenericError(
                    "Result expects two type arguments, not const".to_string(),
                    Span::new(0, 0),
                )),
            }
        }
        _ => Ok(generic_named(name, pinned, args, types)),
    }
}

/// `Lanes<T, N>` with its arguments resolved: T2's element types, T3's lane
/// counts. Inside a generic body the element can be a type parameter and the
/// count a `comptime N`; the declaration checks that each is the right kind.
fn lanes(args: Vec<GenericArg>, types: &TypeTable) -> Result<Type, TypeError> {
    let refuse = |why: String| Err(TypeError::GenericError(why, Span::new(0, 0)));
    let [GenericArg::Type(elem), GenericArg::Type(lanes)] = args.as_slice() else {
        return refuse(format!(
            "`Lanes` takes an element type and a lane count, `Lanes<f32, 4>`; found {} argument{}",
            args.len(),
            if args.len() == 1 { "" } else { "s" },
        ));
    };
    let param = |t: &Type| matches!(t, Type::UnresolvedNamed(n) if types.is_type_param_in_scope(n));
    if !param(elem) && !elem.is_simd_lane() {
        return refuse(format!(
            "`{elem}` can't be a SIMD lane: a lane is one of {}",
            rask_ast::primitives::SIMD_ELEMS.join(", "),
        ));
    }
    match **lanes {
        Type::Len(n) if rask_ast::primitives::is_simd_lane_count(n) => {
            Ok(Type::SimdVector { elem: elem.clone(), lanes: n.into() })
        }
        ref n if param(n) => Ok(Type::SimdVector { elem: elem.clone(), lanes: ArrayLen::of(n.clone()) }),
        Type::Len(n) => refuse(format!(
            "{n} isn't a SIMD lane count: it has to be a power of two from 2 to 64"
        )),
        ref other => refuse(format!(
            "`{other}` isn't a lane count: write a number, as in `Lanes<{elem}, 4>`, or a `comptime` parameter"
        )),
    }
}

/// The compiler's `Heap<T>`, from its resolved arguments.
fn builtin_heap(args: Vec<GenericArg>) -> Result<Type, TypeError> {
    let found = args.len();
    match <[GenericArg; 1]>::try_from(args) {
        Ok([GenericArg::Type(inner)]) => Ok(Type::Heap(inner)),
        Err(_) => Err(TypeError::TypeArgCount {
            name: "Heap".to_string(),
            params: vec!["T".to_string()],
            expected: 1,
            found,
            site: TypeArgSite::Type,
            span: Span::new(0, 0),
        }),
    }
}

/// The parameters a generic name declares, and how many of them have to be
/// written. `None` where there's nothing to count against: a type parameter,
/// an interface (GT2 counts those, in bounds and headers), a name nothing
/// declares.
///
/// `Heap` is compiler-provided and has no declaration to read. `Shared`'s
/// strategy is a defaulted parameter (conc.sync/SH2), the one type-side
/// default there is.
fn declared_params(name: &str, pinned: Option<TypeId>, types: &TypeTable) -> Option<(Vec<String>, usize)> {
    if name == "Heap" && pinned.is_none() && !types.program_declares(name) {
        return Some((vec!["T".to_string()], 1));
    }
    if names_shared(name, pinned, types) {
        return Some((vec!["T".to_string(), "S".to_string()], 1));
    }
    if names_builtin_lanes(name, pinned, types) {
        return None;
    }
    let id = match pinned {
        Some(id) => id,
        None if types.is_type_param_in_scope(name) => return None,
        None => types.get_type_id(name)?,
    };
    let type_params = types.get(id)?.type_params();
    match types.get(id)? {
        TypeDef::Struct { .. } | TypeDef::Enum { .. } | TypeDef::NominalAlias { .. } => {
            Some((type_params.to_vec(), type_params.len()))
        }
        _ => None,
    }
}

/// Does this spelling name the compiler's `Lanes<T, N>`? The stdlib's code
/// always means it: it found a program's own `struct Lanes<T>` through the
/// program's names and refused `Lanes<T, N>` in stdlib/math.rk as one type
/// argument too many (#3046).
fn names_builtin_lanes(name: &str, pinned: Option<TypeId>, types: &TypeTable) -> bool {
    name == super::type_table::LANES && pinned.is_none() && (types.stdlib_mode || types.get_type_id(name).is_none())
}

/// Does this spelling name the stdlib's `Shared`? By the declaration it
/// reaches: a program's own `struct Shared` takes no strategy (#2640).
fn names_shared(name: &str, pinned: Option<TypeId>, types: &TypeTable) -> bool {
    pinned.or_else(|| types.get_type_id(name)).is_some_and(|id| types.is_shared_id(id))
}

fn generic_named(name: &str, pinned: Option<TypeId>, args: Vec<GenericArg>, types: &TypeTable) -> Type {
    match pinned.or_else(|| types.get_type_id(name)) {
        Some(base) => Type::Generic { base, args },
        None => Type::UnresolvedGeneric { name: name.to_string(), args },
    }
}

/// AT3: does `head.tail` name an associated type rather than a module or C type?
///
/// `Self` on the left always does. Otherwise the left has to be a type
/// parameter — a name nothing declares — and the right has to look like a type.
/// `c.Rect` fails on both counts: it's registered under that exact spelling,
/// and `c` isn't a type name.
fn is_projection(head: &str, tail: &str, types: &TypeTable) -> bool {
    let plain = |n: &str| !n.is_empty() && n.chars().all(|c| c.is_alphanumeric() || c == '_');
    if !plain(head) || !plain(tail) {
        return false;
    }
    if !tail.starts_with(|c: char| c.is_ascii_uppercase()) {
        return false;
    }
    if head == "Self" {
        return true;
    }
    head.starts_with(|c: char| c.is_ascii_uppercase())
        && types.get_type_id(head).is_none()
        && types.get_type_id(&format!("{}.{}", head, tail)).is_none()
}
