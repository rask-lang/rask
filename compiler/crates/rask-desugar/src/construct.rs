// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! `Point(x: 1, y: 2)` builds a struct; `Point(x, y)` takes it apart.
//!
//! Values are written in parentheses whatever they are, so the parser can't
//! tell a construction from a call: `Point(x)` and `Circle(r)` look the same.
//! The declarations can. A struct, or a variant whose fields have names, is
//! filled by name, and a bare name is short for `name: name`. A positional
//! variant and a function are filled by position. So this pass turns every
//! call that names a struct or a named variant into the struct literal the
//! later passes already understand, and does the same for patterns.
//!
//! A name a struct and a variant share is no question in an expression: a
//! variant is built through its enum, `Shape.Pair(…)`, so bare `Pair(…)` is
//! the struct. In a pattern the enum can be left off, so bare `Pair(a, b)`
//! is whichever the matched value is. That takes its type, so this pass
//! leaves the pattern for the checker (`struct_shorthand_patterns`).

use rask_ast::decl::{Decl, DeclKind};

use crate::scope::{Key, Owner, Scope};
use rask_ast::expr::{ArgMode, CallArg, Expr, ExprKind, FieldInit, Pattern, PatternKind};
use rask_ast::rewrite::{self, Rewrite};
use rask_ast::ty::TypeExpr;
use rask_ast::Span;
use std::collections::{HashMap, HashSet};

use crate::DesugarError;

const CODE: &str = "E0416";

/// A declared field: its name, and the type it was written with.
#[derive(Clone)]
struct Field {
    name: String,
    ty: TypeExpr,
}

impl Field {
    fn of(f: &rask_ast::decl::Field) -> Field {
        Field { name: f.name.clone(), ty: f.ty.clone() }
    }
}

/// What the declarations say about each name a value can be built from.
struct Shapes<'a> {
    scope: Scope<'a>,
    /// Struct → its field names.
    structs: HashMap<Key, Vec<Field>>,
    /// Enum → variant name → its field names, `None` when positional.
    enums: HashMap<Key, HashMap<String, Option<Vec<Field>>>>,
    /// Variant name → field names, for variants with named fields in any
    /// enum. Empty when two enums name one differently: which one a bare use
    /// means takes the matched type, so the checker judges its fields.
    named_variants: HashMap<String, Vec<Field>>,
    /// Variant names with positional fields, in any enum.
    positional_variants: HashSet<String>,
    /// Names the program's imports put in scope: modules, packages, C headers.
    imported: HashSet<String>,
}

impl<'a> Shapes<'a> {
    /// Does a bare name in a pattern read as a type? Resolution hasn't run, so
    /// this is a guess for a fix hint only: a declared struct or enum, a
    /// primitive, or a capitalised name.
    fn names_type(&self, name: &str) -> bool {
        self.structs.keys().chain(self.enums.keys()).any(|(_, n)| n == name)
            || rask_ast::primitives::is_scalar(name)
            || rask_ast::primitives::is_string_valued(name)
            || name.starts_with(|c: char| c.is_ascii_uppercase())
    }

    fn collect(decls: &[Decl], stdlib: &[Decl], scope: &Scope<'a>) -> Shapes<'a> {
        let mut shapes = Shapes {
            scope: scope.clone(),
            structs: HashMap::new(),
            enums: HashMap::new(),
            named_variants: HashMap::new(),
            positional_variants: HashSet::new(),
            imported: HashSet::new(),
        };
        for decl in stdlib.iter().chain(decls) {
            let key = |name: &str| shapes.scope.key(decl, name);
            match &decl.kind {
                DeclKind::Struct(s) => {
                    let fields = s.fields.iter().map(Field::of).collect();
                    shapes.structs.insert(key(&s.name), fields);
                }
                // Built the same way, from the one member that's live (UN1).
                DeclKind::Union(u) => {
                    let fields = u.fields.iter().map(Field::of).collect();
                    shapes.structs.insert(key(&u.name), fields);
                }
                DeclKind::Enum(e) => {
                    let mut variants = HashMap::new();
                    for v in &e.variants {
                        let Some(first) = v.fields.first() else { continue };
                        if is_positional_name(&first.name) {
                            variants.insert(v.name.clone(), None);
                            shapes.positional_variants.insert(v.name.clone());
                        } else {
                            let fields: Vec<Field> = v.fields.iter().map(Field::of).collect();
                            variants.insert(v.name.clone(), Some(fields.clone()));
                            match shapes.named_variants.get(&v.name) {
                                Some(seen) if !same_names(seen, &fields) => {
                                    shapes.named_variants.insert(v.name.clone(), Vec::new());
                                }
                                _ => {
                                    shapes.named_variants.insert(v.name.clone(), fields);
                                }
                            }
                        }
                    }
                    shapes.enums.insert(key(&e.name), variants);
                }
                _ => {}
            }
        }
        for decl in decls {
            match &decl.kind {
                DeclKind::Import(i) if !i.is_glob => {
                    if let Some(name) = i.alias.as_ref().or(i.path.last()) {
                        shapes.imported.insert(name.clone());
                    }
                }
                DeclKind::CImport(c) => {
                    shapes.imported.insert(c.alias.clone());
                }
                _ => {}
            }
        }
        shapes
    }

    /// The type `path[ty]` names from code `from` writes. A body copied out
    /// of the stdlib into a program type (an interface default) still means
    /// the stdlib's names: `Solo(v: 1)` in `hex.rk` builds hex's `Solo`,
    /// whatever the program declares (#3152).
    fn type_at(&self, from: Owner, path: &[String], ty: usize, has: impl Fn(&Key) -> bool) -> Option<Key> {
        match from {
            Owner::Program(at) => self.scope.type_at(at, path, ty, has),
            Owner::Stdlib => Some((Owner::Stdlib, path[ty].clone())).filter(|k| has(k)),
        }
    }

    fn struct_at(&self, from: Owner, path: &[String]) -> Option<&Vec<Field>> {
        let key = self.type_at(from, path, path.len() - 1, |k| self.structs.contains_key(k))?;
        self.structs.get(&key)
    }

    /// The fields `path(…)` fills by name in an expression, or `None` when
    /// it's a call (a function, a static method, a positional variant).
    fn built_fields(&self, from: Owner, path: &[String], labelled: bool, method: bool) -> Option<Vec<Field>> {
        let last = path.last()?;
        if let Some(variant) = self.variant_of(from, path) {
            return variant;
        }
        // `Response.json(…)`: a type's own function, not something built.
        if method && path.len() >= 2 && self.names_a_type(from, &path[..path.len() - 1]) {
            return None;
        }
        // `w.os()` is a method on the value `w`, not the `os` namespace built:
        // a struct is reached through a module or package, which an import
        // names.
        if method && !self.imported.contains(path[0].as_str()) {
            return None;
        }
        if let Some(fields) = self.struct_at(from, path) {
            return Some(fields.clone());
        }
        if self.named_variants.contains_key(last.as_str()) || self.positional_variants.contains(last.as_str()) {
            return self.bare_named_variant(last, labelled);
        }
        None
    }

    /// The fields the pattern `path(…)`, written without labels, matches by
    /// name, or `None` when it matches by position.
    fn matched_fields(&self, from: Owner, path: &[String]) -> Option<Vec<Field>> {
        let last = path.last()?;
        if let Some(variant) = self.variant_of(from, path) {
            return variant;
        }
        if self.named_variants.contains_key(last.as_str()) || self.positional_variants.contains(last.as_str()) {
            return self.bare_named_variant(last, false);
        }
        self.struct_at(from, path).cloned()
    }

    /// A bare name both a struct with fields and some variant go by.
    fn struct_or_variant(&self, from: Owner, name: &str) -> bool {
        self.struct_and_variant(from, name, name)
    }

    /// `ty` is a struct with fields and `variant` is a bare variant name. They
    /// are spelled alike unless a package's rename gave the struct a new name
    /// (`Constructor::as_type`).
    fn struct_and_variant(&self, from: Owner, variant: &str, ty: &str) -> bool {
        !variant.contains('.')
            && self.struct_at(from, &[ty.to_string()]).is_some_and(|f| !f.is_empty())
            && (self.named_variants.contains_key(variant) || self.positional_variants.contains(variant))
    }

    /// `Enum.Variant`: that variant's fields, if `path` names one.
    fn variant_of(&self, from: Owner, path: &[String]) -> Option<Option<Vec<Field>>> {
        let [.., variant] = path else { return None };
        let ty = path.len().checked_sub(2)?;
        let key = self.type_at(from, path, ty, |k| self.enums.contains_key(k))?;
        self.enums.get(&key)?.get(variant.as_str()).cloned()
    }

    /// A struct with fields or an enum. A struct with none is a namespace
    /// (`struct http { }`), and `http.Response(…)` builds what it holds.
    fn names_a_type(&self, from: Owner, path: &[String]) -> bool {
        self.struct_at(from, path).is_some_and(|f| !f.is_empty())
            || self.type_at(from, path, path.len() - 1, |k| self.enums.contains_key(k)).is_some()
    }

    /// A bare variant name. Two enums can each have one, one named and one
    /// positional; then a label written says which.
    fn bare_named_variant(&self, name: &str, labelled: bool) -> Option<Vec<Field>> {
        let fields = self.named_variants.get(name)?;
        (!self.positional_variants.contains(name) || labelled).then(|| fields.clone())
    }
}

fn same_names(a: &[Field], b: &[Field]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.name == y.name)
}

/// `_0`, `_1`: what the parser names a positional field.
fn is_positional_name(name: &str) -> bool {
    name.strip_prefix('_').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// `a.b.C` as segments, with the type arguments written on it:
/// `Slot<i64>.Pair`, `Pair<i32, string>`.
fn callee_path(e: &Expr) -> Option<(Vec<String>, Vec<TypeExpr>, Span)> {
    match &e.kind {
        ExprKind::Ident(n) => Some((n.split('.').map(str::to_string).collect(), Vec::new(), e.span)),
        ExprKind::GenericName { name, name_span, type_args } => {
            Some((name.split('.').map(str::to_string).collect(), type_args.clone(), *name_span))
        }
        ExprKind::Field { object, field, field_span, .. } => {
            let (mut path, args, _) = callee_path(object)?;
            path.push(field.clone());
            Some((path, args, *field_span))
        }
        _ => None,
    }
}

/// "`blocks: n`" — the field at the position a value was written in, as the
/// fix to suggest.
fn suggestion(fields: &[Field], index: usize, value: &str) -> String {
    match fields.get(index).or(fields.first()) {
        Some(f) => format!("`{}: {}`", f.name, value),
        None => "`field: value`".to_string(),
    }
}

/// What to write for a bare `name` in a pattern that isn't a field's name.
///
/// A name that reads as a type is a test of the field: `field: name`. When the
/// field is exactly that type there is nothing to test, and `field: name` is
/// E0423, so the fix is the bare field. Any other name is a binding the field
/// should go to: `field as name`. A rename written `field: name` is E0100.
fn bare_pattern_fix(fields: &[Field], index: usize, name: &str, names_type: bool) -> String {
    let exact = |f: &Field| matches!(&f.ty, TypeExpr::Named { path, args, .. } if args.is_empty() && path.as_slice() == [name]);
    match fields.get(index).or(fields.first()) {
        Some(f) if !names_type => format!("`{} as {}` to bind it, or just `{}`", f.name, name, f.name),
        Some(f) if exact(f) => {
            format!("`{}`, since the field there is already of type `{}`", f.name, name)
        }
        _ => suggestion(fields, index, name),
    }
}

/// What the construct pass reads off the declarations, gathered once: the
/// copies of interface defaults made after the first pass need it again.
pub(crate) struct Constructions<'a> {
    shapes: Shapes<'a>,
}

impl<'a> Constructions<'a> {
    pub fn collect(decls: &[Decl], stdlib: &[Decl], scope: &Scope<'a>) -> Constructions<'a> {
        Constructions { shapes: Shapes::collect(decls, stdlib, scope) }
    }

    /// Turn constructions written as calls into struct literals, everywhere.
    pub fn resolve(&self, decls: &mut [Decl]) -> Vec<DesugarError> {
        let mut errors = Vec::new();
        for decl in decls.iter_mut() {
            let type_params = decl_type_params(decl);
            let from = Owner::Program(self.shapes.scope.packages.at(decl.span));
            let mut pass = self.pass(&mut errors, decl.span, from, type_params);
            rewrite::rewrite_decl(decl, &mut pass);
        }
        errors
    }

    /// The same for the methods at `positions` of the `extend` block `decl`,
    /// copied there from a stdlib interface after the first pass ran. The
    /// stdlib's declarations come unrewritten, so a copy still has its
    /// constructions as calls, and they mean the stdlib's types (#3152).
    /// A copy from one of the program's interfaces was rewritten in the
    /// interface already.
    pub fn resolve_stdlib_copies(&self, decl: &mut Decl, positions: &HashSet<usize>) -> Vec<DesugarError> {
        let mut errors = Vec::new();
        let type_params = decl_type_params(decl);
        let DeclKind::Impl(block) = &mut decl.kind else { return errors };
        for &position in positions {
            let Some(method) = block.methods.get_mut(position) else { continue };
            let from = self.shapes.scope.owner_of(method.span, None);
            if from != Owner::Stdlib {
                continue;
            }
            let mut pass = self.pass(&mut errors, method.span, from, type_params.clone());
            rewrite::rewrite_fn(method, &mut pass);
        }
        errors
    }

    fn pass<'p>(&'p self, errors: &'p mut Vec<DesugarError>, at: Span, from: Owner, type_params: Vec<String>) -> Construct<'p> {
        Construct { shapes: &self.shapes, errors, at, from, placed: HashSet::new(), type_params }
    }
}

struct Construct<'a> {
    shapes: &'a Shapes<'a>,
    errors: &'a mut Vec<DesugarError>,
    /// The latest expression's span: patterns carry none of their own.
    at: Span,
    /// Whose names the code means: the package the declaration is in, or
    /// the stdlib for a body copied out of it.
    from: Owner,
    /// Patterns already handled with a better location — a match arm's, an
    /// `is` test's, a destructuring `let`'s — by address, so the walk that
    /// reaches them afterwards leaves them be.
    placed: HashSet<*const Pattern>,
    /// Every type parameter the declaration declares, its own and its
    /// functions': what `T(comptime for …)` may build.
    type_params: Vec<String>,
}

/// The type parameters declared anywhere in `decl`: a function's, a type's
/// and its methods', an `extend` header's words and its methods'. A header
/// word that is a concrete type is harmless here, since only a name with no
/// shape of its own is looked up.
fn decl_type_params(decl: &Decl) -> Vec<String> {
    use rask_ast::type_params::{enum_type_param_names, signature_type_param_names, struct_type_param_names};
    let of_methods = |methods: &[rask_ast::decl::FnDecl]| -> Vec<String> {
        methods.iter().flat_map(signature_type_param_names).collect()
    };
    match &decl.kind {
        DeclKind::Fn(f) => signature_type_param_names(f),
        DeclKind::Struct(s) => [struct_type_param_names(s), of_methods(&s.methods)].concat(),
        DeclKind::Enum(e) => [enum_type_param_names(e), of_methods(&e.methods)].concat(),
        DeclKind::Impl(i) => {
            let mut names = Vec::new();
            i.target_ty.walk_paths(&mut |path| {
                if let [name] = path {
                    names.push(name.clone());
                }
            });
            names.extend(i.where_bounds.iter().map(|p| p.name.clone()));
            names.extend(of_methods(&i.methods));
            names
        }
        _ => Vec::new(),
    }
}

impl Construct<'_> {
    fn error(&mut self, message: String, label: &str, span: Span) {
        self.errors.push(DesugarError { message, span, code: CODE, label: label.to_string() });
    }

    /// `name(args)` as a struct literal. A value that can't be a field — a
    /// positional one, or a bare name that isn't a field — is reported with
    /// the field its position suggests.
    fn struct_literal(&mut self, name: String, name_span: Span, type_args: Vec<TypeExpr>, args: &[CallArg], declared: &[Field]) -> ExprKind {
        let mut fields = Vec::new();
        let mut spread = None;
        let mut comptime_fields = Vec::new();
        for (i, arg) in args.iter().enumerate() {
            match (arg.mode, &arg.name) {
                (ArgMode::Spread, _) => spread = Some(Box::new(arg.expr.clone())),
                (ArgMode::ComptimeFor, _) => {
                    if let ExprKind::Block(stmts) = &arg.expr.kind {
                        comptime_fields.extend(stmts.iter().cloned());
                    }
                }
                (ArgMode::Mutate | ArgMode::Deleting, _) => self.error(
                    format!("`{}(…)` builds a value, so a field takes no `mutate` or `deleting`", name),
                    "a field's value",
                    arg.expr.span,
                ),
                (ArgMode::Default, Some(label)) => {
                    fields.push(FieldInit { name: label.clone(), value: arg.expr.clone(), name_span: arg.name_span })
                }
                (ArgMode::Default, None) => match &arg.expr.kind {
                    // `Point(x)` is `Point(x: x)`. With no declaration to
                    // hand, the checker says whether `x` is a field.
                    ExprKind::Ident(n) if declared.is_empty() || declared.iter().any(|f| f.name == *n) => {
                        fields.push(FieldInit { name: n.clone(), value: arg.expr.clone(), name_span: arg.expr.span })
                    }
                    ExprKind::Ident(n) => {
                        self.error(
                            format!(
                                "`{}` has no field `{}`: a bare name fills the field it names. Write {}",
                                name, n, suggestion(declared, i, n)
                            ),
                            "no field by this name",
                            arg.expr.span,
                        );
                        self.assume_positional(&mut fields, declared, i, arg);
                    }
                    _ => {
                        self.error(
                            format!("`{}(…)` takes its fields by name. Write {}", name, suggestion(declared, i, "…")),
                            "a value with no field name",
                            arg.expr.span,
                        );
                        self.assume_positional(&mut fields, declared, i, arg);
                    }
                },
            }
        }
        ExprKind::StructLit { name, type_args, fields, spread, comptime_fields, declared: None, reflected: Vec::new(), name_span }
    }

    /// After reporting a value with no field name, carry on as if it filled
    /// the field its position suggests — the one the error names — so the
    /// checker types it there instead of reporting that field missing too.
    fn assume_positional(&self, fields: &mut Vec<FieldInit>, declared: &[Field], index: usize, arg: &CallArg) {
        if let Some(field) = declared.get(index) {
            if !fields.iter().any(|f| f.name == field.name) {
                fields.push(FieldInit { name: field.name.clone(), value: arg.expr.clone(), name_span: Span::new(0, 0) });
            }
        }
    }
}

impl Rewrite for Construct<'_> {
    fn expr(&mut self, e: &mut Expr) {
        self.at = e.span;
        match &mut e.kind {
            ExprKind::Match { arms, .. } => {
                for arm in arms.iter_mut() {
                    let at = arm.body.span;
                    self.place(&mut arm.pattern, at);
                }
            }
            ExprKind::IsPattern { pattern, .. } => {
                let at = e.span;
                self.place(pattern, at);
            }
            _ => {}
        }
        let labelled = |args: &[CallArg]| args.iter().any(|a| a.name.is_some() || a.mode == ArgMode::Spread);
        // `T(comptime for …)` in a template builds whatever `T` turns out to
        // be.
        let unrolls = |args: &[CallArg]| args.iter().any(|a| a.mode == ArgMode::ComptimeFor);
        let built = match &e.kind {
            ExprKind::Call { func, args } => callee_path(func).and_then(|(path, type_args, name_span)| {
                let fields = match self.shapes.built_fields(self.from, &path, labelled(args), false) {
                    Some(fields) => fields,
                    None if unrolls(args)
                        && matches!(path.as_slice(), [n] if self.type_params.contains(n)) =>
                    {
                        Vec::new()
                    }
                    None => return None,
                };
                Some((path.join("."), name_span, type_args, args.clone(), fields))
            }),
            // `libpkg.Box<i64>(item: 3)` parses as the method `Box` on
            // `libpkg`, with the struct's type arguments on the method.
            ExprKind::MethodCall { object, method, method_span, type_args: method_args, args } => {
                callee_path(object).and_then(|(mut path, object_args, _)| {
                    path.push(method.clone());
                    let fields = self.shapes.built_fields(self.from, &path, labelled(args), true)?;
                    let type_args = match method_args {
                        Some(written) if object_args.is_empty() => written.clone(),
                        Some(_) => return None,
                        None => object_args,
                    };
                    Some((path.join("."), *method_span, type_args, args.clone(), fields))
                })
            }
            _ => None,
        };
        if let Some((name, name_span, type_args, args, fields)) = built {
            e.kind = self.struct_literal(name, name_span, type_args, &args, &fields);
            return;
        }
        // A `..base` or a `comptime for` anywhere else has nothing to fill.
        let stray = |mode: ArgMode| match &e.kind {
            ExprKind::Call { args, .. } | ExprKind::MethodCall { args, .. } => {
                args.iter().find(|a| a.mode == mode).map(|a| a.expr.span)
            }
            _ => None,
        };
        if let Some(span) = stray(ArgMode::Spread) {
            self.error(
                "`..base` builds a value from another one, like `Point(x: 1, ..p)`; a function has no fields for it to fill".to_string(),
                "not building a value",
                span,
            );
        }
        if let Some(span) = stray(ArgMode::ComptimeFor) {
            self.error(
                "a `comptime for` in parentheses writes a struct's fields, like `T(comptime for f in reflect.fields<T>() { (f.name): v })`; a function has no fields for it to fill".to_string(),
                "not building a value",
                span,
            );
        }
    }

    fn body(&mut self, stmts: &mut Vec<rask_ast::stmt::Stmt>) {
        for stmt in stmts.iter_mut() {
            if let rask_ast::stmt::StmtKind::LetPattern { pattern, init, .. } = &mut stmt.kind {
                let at = init.span;
                self.place(pattern, at);
            }
        }
    }

    fn pattern(&mut self, p: &mut Pattern) {
        if self.placed.contains(&(p as *const Pattern)) {
            return;
        }
        let at = self.at;
        self.convert(p, at);
    }
}

impl Construct<'_> {
    /// Convert a whole pattern tree, reporting at `at`.
    fn place(&mut self, p: &mut Pattern, at: Span) {
        self.convert(p, at);
        self.placed.insert(p as *const Pattern);
        match &mut p.kind {
            PatternKind::Constructor { fields, .. } | PatternKind::Tuple(fields) | PatternKind::Or(fields) => {
                for f in fields {
                    self.place(f, at);
                }
            }
            PatternKind::Struct { fields, .. } => {
                for (_, _, f) in fields {
                    self.place(f, at);
                }
            }
            PatternKind::Wildcard
            | PatternKind::Ident(_)
            | PatternKind::Literal(_)
            | PatternKind::Range { .. }
            | PatternKind::TypePat { .. } => {}
        }
    }

    fn convert(&mut self, p: &mut Pattern, at: Span) {
        let PatternKind::Constructor { name, fields, as_type, name_span } = &mut p.kind else { return };
        let ambiguous = match as_type {
            Some(ty) => self.shapes.struct_and_variant(self.from, name, ty),
            None => self.shapes.struct_or_variant(self.from, name),
        };
        if ambiguous {
            return;
        }
        let path: Vec<String> = name.split('.').map(str::to_string).collect();
        let Some(declared) = self.shapes.matched_fields(self.from, &path) else { return };
        let mut named = Vec::new();
        for (i, field) in fields.iter().enumerate() {
            if let Some((f, f_span, b, b_span)) = field.as_field_rename() {
                if declared.is_empty() || declared.iter().any(|d| d.name == f) {
                    let renamed = Pattern::new(field.id, PatternKind::Ident(b.to_string()), b_span);
                    named.push((f.to_string(), f_span, renamed));
                    continue;
                }
            }
            let problem = match &field.kind {
                PatternKind::Ident(n) if declared.is_empty() || declared.iter().any(|f| f.name == *n) => {
                    named.push((n.clone(), field.span, field.clone()));
                    continue;
                }
                PatternKind::Ident(n) => format!(
                    "`{}` has no field `{}`: a bare name binds the field it names. Write {}",
                    name, n, bare_pattern_fix(&declared, i, n, self.shapes.names_type(n))
                ),
                _ => format!("`{}(…)` matches its fields by name. Write {}", name, suggestion(&declared, i, "…")),
            };
            self.error(problem, "in this pattern", at);
            return;
        }
        p.kind = PatternKind::Struct { name: name.clone(), fields: named, rest: false, name_span: *name_span };
    }
}
