// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Derived `eq`, `hash`, `compare` and `clone`, written by the checker.
//!
//! The checker decides which types are Equal, Hashable, Comparable and
//! Cloneable (`auto_derive_interfaces`), so it is also the one that writes what
//! those methods do: once the field types are known, for the types that qualify and
//! no others. The bodies are ordinary declarations, checked here like a method
//! somebody typed, and handed down with the program (`TypedProgram::
//! derived_decls`). Both backends then answer `==`, `.hash()`, `.clone()` and a
//! map key's bucket from the same code (#1391, #1428).
//!
//! The wrapper shapes have no methods: `T?`, `T or E` and tuples are
//! operator-only. So a wrapper that needs comparing through its parts' own
//! `eq` — a tuple holding a `Vec`, an optional user struct — gets a free
//! function, `derived#eq#N`, written from its shape. A field of that type
//! calls it, a `==` on two of them is rewritten to call it
//! (`TypedProgram::wrapper_calls`), and a map keyed by one hashes and
//! compares through the pair (`TypedProgram::wrapper_fns`) (#1392).

use rask_ast::decl::{Decl, DeclKind, FnDecl, ImplDecl, Param};
use rask_ast::expr::{ArgMode, BinOp, CallArg, Expr, ExprKind, MatchArm, Pattern, PatternKind};
use rask_ast::stmt::{Stmt, StmtKind};
use rask_ast::token::IntSuffix;
use rask_ast::ty::TypeExpr;
use rask_ast::{NodeId, Span};

use super::type_table::TypeOwner;
use super::TypeChecker;
use rask_types::TypeDef;
use rask_types::{Type, TypeId};

/// First NodeId of a compiler-written body. Its own band: the parser counts up
/// from 0, desugaring uses 10M and 20M, the stdlib 1M–3M and 40M–50M.
pub const DERIVED_ID_BASE: u32 = 30_000_000;

/// FNV-1a's offset basis and prime — what `rask_int_hash` and the string hash
/// use, so a struct's hash is built from the same mixing as its fields'.
const FNV_OFFSET: i128 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: i128 = 0x0000_0100_0000_01b3;

const SP: Span = Span::new(0, 0);

/// The `eq` and `hash` written for one wrapper type: each only when the type
/// has it (a tuple holding an `f64` is Equal and not Hashable).
#[derive(Debug, Clone)]
pub struct WrapperFns {
    pub ty: Type,
    pub eq: Option<String>,
    pub hash: Option<String>,
    /// Tuples only: `T?` and `T or E` have no order.
    pub compare: Option<String>,
    /// Only for a wrapper holding something a copy can't duplicate: a
    /// `string?` or a `(Vec<i64>, i64)`. An `i64?` clones by being copied.
    pub clone: Option<String>,
    /// Each method a value of the type answers, by the method's name → what
    /// it runs. A generic body's call through a bound reads this
    /// (`TypedProgram::wrapper_method`).
    pub methods: Vec<(String, super::type_defs::WrapperMethod)>,
}

impl TypeChecker {
    // ─── Struct and enum methods ───────────────────────────────

    /// Write the derived bodies for every type `auto_derive_interfaces` gave a
    /// derived `eq`, `hash`, `compare` or `clone`.
    ///
    /// Not for a fieldless stdlib struct: `Duration`, `File`, `Random` are
    /// stand-ins for a runtime object, and an `eq` derived from no fields says
    /// yes to every pair. A program's empty struct really is always equal to
    /// another. `compare` for any struct with fields (a `Vec<Metadata>` sorts
    /// by it) and any enum with a payload; a fieldless enum compares tags in
    /// place. `clone` on the
    /// same terms as `eq`: a fieldless stdlib struct is a runtime object's
    /// stand-in that each backend copies as one, while a stdlib struct with
    /// fields (`Path`) is copied field by field like a program's.
    pub(super) fn write_derived_methods(&mut self) {
        for idx in 0..self.types.types.len() {
            let id = TypeId(idx as u32);
            if self.derived_written.contains(&id) {
                continue;
            }
            // An annotation is never a runtime value, so nothing copies or
            // compares one.
            if self.types.annotation_decl(id).is_some() {
                self.derived_written.insert(id);
                continue;
            }
            let Some(def) = self.types.get(id).cloned() else { continue };
            if matches!(def, TypeDef::Struct { .. } | TypeDef::Enum { .. }) {
                self.derived_written.insert(id);
            }
            let program_type = !matches!(self.types.declared_by(id), TypeOwner::Stdlib);
            // A stdlib type's derived methods carry its stdlib span too. The
            // passes that skip the stdlib unless something reaches it go by
            // span, so with the empty span every one of them (~450) was rooted,
            // lowered and ownership-checked on every `rask check` (#2828).
            self.derive_span = self.types.declared_at(id).unwrap_or(SP);
            let derived = |methods: &[rask_types::MethodSig], name: &str| {
                methods.iter().any(|m| m.name == name && m.origin == rask_types::MethodOrigin::Structural)
            };
            let mut written = Vec::new();
            let mut params: &[String] = &[];
            // The derived bodies name the type in code (`Cat.Black`,
            // `Cat { .. }`), so they use the symbol: the written name can
            // belong to another type in scope.
            let symbol = self.types.type_name(id);
            match &def {
                // A generic type's methods are written once over its
                // parameters and instantiated like hand-written ones. Its
                // derived `eq`, `hash` or `compare` reads a bare `T` only
                // where `T` has one (`derive_bounds`), and a field like
                // `Vec<string>` still needs its own
                // `eq`: left structural, codegen compared the vectors by
                // pointer, and two equal values were unequal. Without a
                // written `clone`, native copied the value in place and freed
                // the source before reading the vector it was deep-copying
                // (#1434).
                TypeDef::Struct { type_params, fields, methods, .. }
                    if !type_params.is_empty() =>
                {
                    params = type_params;
                    let has_body = program_type || !fields.is_empty();
                    if has_body {
                        if derived(methods, "eq") {
                            let body = self.struct_eq(fields);
                            written.push(self.method("eq", true, "bool", body));
                        }
                        if derived(methods, "hash") {
                            let body = self.struct_hash(fields);
                            written.push(self.method("hash", false, "u64", body));
                        }
                        if !fields.is_empty() && derived(methods, "compare") {
                            let body = self.struct_compare(fields);
                            written.extend(self.compare_family(methods, body));
                        }
                        if derived(methods, "clone") {
                            let body = self.struct_clone(&symbol, fields, params);
                            written.push(self.method("clone", false, "Self", body));
                        }
                    }
                }
                TypeDef::Enum { type_params, variants, methods, .. }
                    if !type_params.is_empty() =>
                {
                    params = type_params;
                    if !variants.is_empty() {
                        if derived(methods, "eq") {
                            let body = self.enum_eq(id, &symbol, variants);
                            written.push(self.method("eq", true, "bool", body));
                        }
                        if derived(methods, "hash") {
                            let body = self.enum_hash(id, &symbol, variants);
                            written.push(self.method("hash", false, "u64", body));
                        }
                        if variants.iter().any(|(_, tys)| !tys.is_empty()) && derived(methods, "compare") {
                            let body = self.enum_compare(id, &symbol, variants);
                            written.extend(self.compare_family(methods, body));
                        }
                        if derived(methods, "clone") {
                            let body = self.enum_clone(id, &symbol, variants, params);
                            written.push(self.method("clone", false, "Self", body));
                        }
                    }
                }
                TypeDef::Struct { fields, methods, .. } => {
                    let has_body = program_type || !fields.is_empty();
                    if has_body && derived(methods, "eq") {
                        let body = self.struct_eq(fields);
                        written.push(self.method("eq", true, "bool", body));
                    }
                    if has_body && derived(methods, "hash") {
                        let body = self.struct_hash(fields);
                        written.push(self.method("hash", false, "u64", body));
                    }
                    if !fields.is_empty() && derived(methods, "compare") {
                        let body = self.struct_compare(fields);
                        written.extend(self.compare_family(methods, body));
                    }
                    if has_body && derived(methods, "clone") {
                        let body = self.struct_clone(&symbol, fields, &[]);
                        written.push(self.method("clone", false, "Self", body));
                    }
                }
                TypeDef::Enum { variants, methods, .. } => {
                    if variants.is_empty() {
                        continue;
                    }
                    if derived(methods, "eq") {
                        let body = self.enum_eq(id, &symbol, variants);
                        written.push(self.method("eq", true, "bool", body));
                    }
                    if derived(methods, "hash") {
                        let body = self.enum_hash(id, &symbol, variants);
                        written.push(self.method("hash", false, "u64", body));
                    }
                    // A fieldless enum compares its tags in place; with
                    // payloads there's more to compare, and nothing else
                    // writes it (#1774).
                    if variants.iter().any(|(_, tys)| !tys.is_empty()) && derived(methods, "compare") {
                        let body = self.enum_compare(id, &symbol, variants);
                        written.extend(self.compare_family(methods, body));
                    }
                    if derived(methods, "clone") {
                        let body = self.enum_clone(id, &symbol, variants, &[]);
                        written.push(self.method("clone", false, "Self", body));
                    }
                }
                _ => continue,
            }
            if written.is_empty() {
                continue;
            }
            // Every method written here has a body now, and a call to one is a
            // call: `Structural` is what lowering reads as "no body, do it in
            // place". That includes `compare` and its four operators, so `<`
            // on a struct runs the derived `compare`, which asks each field
            // its own order. Done in place, `<` walked the fields with the
            // primitive comparison and ignored a field's hand-written
            // `compare` (#2492).
            let names: Vec<String> = written.iter().map(|f| f.name.clone()).collect();
            if let Some(TypeDef::Struct { methods, .. } | TypeDef::Enum { methods, .. }) =
                self.types.get_mut(id)
            {
                for m in methods.iter_mut() {
                    if let Some(f) = written.iter().find(|f| f.name == m.name) {
                        m.decl = Some(f.id);
                        m.origin = rask_types::MethodOrigin::Derived;
                    }
                }
            }
            if !params.is_empty() {
                let ty_name = self.types.type_name(id);
                for n in &names {
                    self.derived_generic_methods.insert(format!("{ty_name}_{n}"));
                }
            }
            // `Slot<T>` for a generic type: its methods are checked, and later
            // instantiated, over the type's own parameters.
            let target = TypeExpr::generic(
                self.types.type_name(id),
                params.iter().map(|p| TypeExpr::named(p.as_str())).collect(),
            );
            let decl = Decl {
                id: self.derived_id(),
                kind: DeclKind::Impl(ImplDecl {
                    interface: None,
                    target_ty: target,
                    methods: written,
                    is_unsafe: false,
                    is_pub: true,
                    where_bounds: Vec::new(),
                    assoc_bindings: Vec::new(),
                    doc: None,
                    header_params: Some(params.to_vec()),
                }),
                span: self.derive_span,
            };
            self.pending_derived.push((decl, Some(id)));
        }
        self.derive_span = SP;
    }

    /// The derived `compare` with the body given, and the `lt`, `le`, `gt`
    /// and `ge` the type derives with it, each asking `compare`:
    /// `return self.compare(other) == Ordering.Less`. A type that writes any
    /// of the four keeps its own; `auto_derive_interfaces` gave it no sig.
    fn compare_family(&mut self, methods: &[rask_types::MethodSig], body: Vec<Stmt>) -> Vec<FnDecl> {
        let mut family = vec![self.method("compare", true, "Ordering", body)];
        // `le` is "not Greater": `op` writes `!=` as a bare `eq` call, so the
        // negation is spelled out here.
        for (name, negate, answer) in [
            ("lt", false, "Less"),
            ("le", true, "Greater"),
            ("gt", false, "Greater"),
            ("ge", true, "Less"),
        ] {
            if !methods.iter().any(|m| m.name == name && m.origin == rask_types::MethodOrigin::Structural) {
                continue;
            }
            let (a, b) = (self.ident("self"), self.ident("other"));
            let order = self.method_call(a, "compare", vec![b]);
            let answer = self.ordering(answer);
            let same = self.op(order, BinOp::Eq, answer);
            let test = if negate {
                self.expr(ExprKind::Unary { op: rask_ast::expr::UnaryOp::Not, operand: Box::new(same) })
            } else {
                same
            };
            let ret = self.ret(test);
            family.push(self.method(name, true, "bool", vec![ret]));
        }
        family
    }

    /// `return self.a == other.a && self.b == other.b`
    fn struct_eq(&mut self, fields: &[(String, Type)]) -> Vec<Stmt> {
        let compares: Vec<Expr> = fields
            .iter()
            .map(|(f, ty)| {
                let (a, b) = (self.path("self", f), self.path("other", f));
                self.eq_of(a, b, ty)
            })
            .collect();
        let all = self.all(compares);
        vec![self.ret(all)]
    }

    /// FNV over the fields' own hashes, in declaration order.
    fn struct_hash(&mut self, fields: &[(String, Type)]) -> Vec<Stmt> {
        let hashes: Vec<Expr> = fields
            .iter()
            .map(|(f, ty)| {
                let v = self.path("self", f);
                self.hash_of(v, ty)
            })
            .collect();
        let seed = self.u64_lit(FNV_OFFSET);
        let mixed = self.mix(seed, hashes);
        vec![self.ret(mixed)]
    }

    /// Lexicographic by field: `if self.a < other.a { return Ordering.Less }`,
    /// `if self.a > other.a { return Ordering.Greater }`, … `return Ordering.Equal`.
    ///
    /// `Ordering`, not a raw `-1 / 0 / 1`, because that is what `compare` is
    /// (type.operators/ORD1). Converting for the sort runtime is the sort
    /// lowering's job, at the one boundary that needs it.
    fn struct_compare(&mut self, fields: &[(String, Type)]) -> Vec<Stmt> {
        let mut body = Vec::new();
        for (f, ty) in fields {
            let (a, b) = (self.path("self", f), self.path("other", f));
            body.extend(self.compare_step(a, b, ty));
        }
        let equal = self.ordering("Equal");
        body.push(self.ret(equal));
        body
    }

    /// One lexicographic step: return the order if this pair decides it.
    ///
    /// `if a < b { return Ordering.Less }`, `if a > b { return Ordering.Greater }`.
    /// Two kinds are ordered through their own compare instead: `let c =
    /// a.compare(b)`, and `c` returned unless it is `Ordering.Equal`.
    /// - A tuple has no `<` (the wrappers are operator-only for `==`).
    /// - A float's `<` is IEEE, where NaN is neither less nor greater and
    ///   `-0.0` equals `0.0`. `compare` is the total order (type.operators/ORD3),
    ///   so a derived `compare` that went through `<` called NaN equal to
    ///   everything and sorted a vector holding one out of order.
    fn compare_step(&mut self, a: Expr, b: Expr, ty: &Type) -> Vec<Stmt> {
        // A tuple naming the generic type's parameter has no function (see
        // `eq_of`): its parts are compared in turn, in place.
        if let Type::Tuple(elems) = ty {
            if !is_concrete(ty) {
                let mut steps = Vec::new();
                for (i, t) in elems.iter().enumerate() {
                    let (x, y) = (self.field(a.clone(), &i.to_string()), self.field(b.clone(), &i.to_string()));
                    steps.extend(self.compare_step(x, y, t));
                }
                return steps;
            }
        }
        let order = match ty {
            Type::Tuple(_) => self
                .wrapper_fns(ty)
                .compare
                .map(|cmp| self.call_wrapper(&cmp, vec![a.clone(), b.clone()])),
            Type::F32 | Type::F64 => Some(self.method_call(a.clone(), "compare", vec![b.clone()])),
            // A field naming the parameter may be a float at some instance, so
            // `<`/`>` would read NaN as equal to everything there: its own
            // `compare` decides, as for a float field.
            _ if !is_concrete(ty) && !Self::is_wrapper(ty) => {
                Some(self.method_call(a.clone(), "compare", vec![b.clone()]))
            }
            _ => None,
        };
        if let Some(order) = order {
            let c = self.fresh_name();
            let bind = self.stmt(StmtKind::Let {
                name: c.clone(),
                name_span: SP,
                ty: None,
                init: order,
            });
            let ce = self.ident(&c);
            let equal = self.ordering("Equal");
            let decided = self.op(ce, BinOp::Eq, equal);
            let not = self.expr(ExprKind::Unary {
                op: rask_ast::expr::UnaryOp::Not,
                operand: Box::new(decided),
            });
            let ret_c = self.ident(&c);
            let then = self.ret_block(ret_c);
            let check = self.expr_stmt(ExprKind::If {
                cond: Box::new(not),
                then_branch: Box::new(then),
                else_branch: None,
            });
            return vec![bind, check];
        }
        let mut out = Vec::new();
        for (op, answer) in [(BinOp::Lt, "Less"), (BinOp::Gt, "Greater")] {
            let cond = self.op(a.clone(), op, b.clone());
            let ordering = self.ordering(answer);
            let then = self.ret_block(ordering);
            out.push(self.expr_stmt(ExprKind::If {
                cond: Box::new(cond),
                then_branch: Box::new(then),
                else_branch: None,
            }));
        }
        out
    }

    /// ```text
    /// match self {
    ///     E.A(a0, a1) => match other {
    ///         E.A(b0, b1) => return a0 == b0 && a1 == b1
    ///         _ => return false
    ///     }
    ///     E.B => match other { E.B => return true, _ => return false }
    /// }
    /// ```
    fn enum_eq(&mut self, id: TypeId, name: &str, variants: &[(String, Vec<Type>)]) -> Vec<Stmt> {
        let single = variants.len() == 1;
        let mut arms = Vec::new();
        for (variant, tys) in variants {
            let path = format!("{name}.{variant}");
            let compares: Vec<Expr> = tys
                .iter()
                .enumerate()
                .map(|(i, ty)| {
                    let (a, b) = (self.ident(&format!("__a{i}")), self.ident(&format!("__b{i}")));
                    self.eq_of(a, b, ty)
                })
                .collect();
            let all = self.all(compares);
            let mut inner = vec![arm(self.variant_pattern(id, variant, &path, tys.len(), "__b"), self.ret_block(all))];
            // One variant: a wildcard would never match, and the checker says so.
            if !single {
                let no = self.bool_lit(false);
                inner.push(arm(self.pat(PatternKind::Wildcard), self.ret_block(no)));
            }
            let other = self.ident("other");
            let body = self.expr(ExprKind::Match { scrutinee: Box::new(other), arms: inner });
            arms.push(arm(self.variant_pattern(id, variant, &path, tys.len(), "__a"), body));
        }
        let scrutinee = self.ident("self");
        vec![self.expr_stmt(ExprKind::Match { scrutinee: Box::new(scrutinee), arms })]
    }

    /// Declaration order first, then the payloads in order (type.generics/CO1):
    ///
    /// ```text
    /// let __d1 = match self { E.A(_) => 0, E.B => 1 }
    /// let __d2 = match other { E.A(_) => 0, E.B => 1 }
    /// if __d1 < __d2 { return Ordering.Less }
    /// if __d1 > __d2 { return Ordering.Greater }
    /// match self {
    ///     E.A(__a0) => match other { E.A(__b0) => { <compare __a0, __b0> }, _ => {} }
    ///     E.B => {}
    /// }
    /// return Ordering.Equal
    /// ```
    fn enum_compare(&mut self, id: TypeId, name: &str, variants: &[(String, Vec<Type>)]) -> Vec<Stmt> {
        let mut body = Vec::new();
        let mut positions = Vec::new();
        for side in ["self", "other"] {
            let arms = variants
                .iter()
                .enumerate()
                .map(|(index, (variant, tys))| {
                    let pattern = self.variant_wildcard_pattern(id, variant, &format!("{name}.{variant}"), tys.len());
                    arm(pattern, self.u64_lit(index as i128))
                })
                .collect();
            let scrutinee = self.ident(side);
            let position = self.expr(ExprKind::Match { scrutinee: Box::new(scrutinee), arms });
            let c = self.fresh_name();
            body.push(self.stmt(StmtKind::Let { name: c.clone(), name_span: SP, ty: None, init: position }));
            positions.push(c);
        }
        let (a, b) = (self.ident(&positions[0]), self.ident(&positions[1]));
        body.extend(self.compare_step(a, b, &Type::U64));

        let single = variants.len() == 1;
        let mut arms = Vec::new();
        for (variant, tys) in variants {
            let path = format!("{name}.{variant}");
            let mut steps = Vec::new();
            for (i, ty) in tys.iter().enumerate() {
                let (a, b) = (self.ident(&format!("__a{i}")), self.ident(&format!("__b{i}")));
                steps.extend(self.compare_step(a, b, ty));
            }
            let same = self.block(steps);
            let mut inner = vec![arm(self.variant_pattern(id, variant, &path, tys.len(), "__b"), same)];
            if !single {
                let nothing = self.block(Vec::new());
                inner.push(arm(self.pat(PatternKind::Wildcard), nothing));
            }
            let other = self.ident("other");
            let compared = self.expr(ExprKind::Match { scrutinee: Box::new(other), arms: inner });
            arms.push(arm(self.variant_pattern(id, variant, &path, tys.len(), "__a"), compared));
        }
        let scrutinee = self.ident("self");
        body.push(self.expr_stmt(ExprKind::Match { scrutinee: Box::new(scrutinee), arms }));
        let equal = self.ordering("Equal");
        body.push(self.ret(equal));
        body
    }

    /// The variant's position, then its payload's hashes.
    fn enum_hash(&mut self, id: TypeId, name: &str, variants: &[(String, Vec<Type>)]) -> Vec<Stmt> {
        let mut arms = Vec::new();
        for (index, (variant, tys)) in variants.iter().enumerate() {
            let mut parts = vec![self.u64_lit(index as i128)];
            for (i, ty) in tys.iter().enumerate() {
                let v = self.ident(&format!("__a{i}"));
                parts.push(self.hash_of(v, ty));
            }
            let seed = self.u64_lit(FNV_OFFSET);
            let mixed = self.mix(seed, parts);
            arms.push(arm(
                self.variant_pattern(id, variant, &format!("{name}.{variant}"), tys.len(), "__a"),
                self.ret_block(mixed),
            ));
        }
        let scrutinee = self.ident("self");
        vec![self.expr_stmt(ExprKind::Match { scrutinee: Box::new(scrutinee), arms })]
    }

    /// `return S { a: self.a.clone(), n: self.n }`
    fn struct_clone(&mut self, name: &str, fields: &[(String, Type)], params: &[String]) -> Vec<Stmt> {
        let mut body = Vec::new();
        let inits = fields
            .iter()
            .map(|(f, ty)| {
                let v = self.path("self", f);
                rask_ast::expr::FieldInit { name: f.clone(), value: self.clone_of(v, ty, params, &mut body), name_span: rask_ast::Span::new(0, 0) }
            })
            .collect();
        let lit = self.expr(ExprKind::StructLit {
            name: name.to_string(),
            type_args: Vec::new(),
            fields: inits,
            spread: None,
            comptime_fields: Vec::new(),
            declared: None,
            reflected: Vec::new(), name_span: rask_ast::Span::new(0, 0)
        });
        body.push(self.ret(lit));
        body
    }

    /// ```text
    /// match self {
    ///     E.A(a0, a1) => return E.A(a0.clone(), a1)
    ///     E.B => return E.B
    /// }
    /// ```
    ///
    /// Each payload is cloned out of the value being read, so the copy never
    /// shares a buffer with it. A recursive enum recurses through its own
    /// `clone`: `Node(Vec<Tree>)` clones the vector, and the vector clones
    /// each `Tree` (#1428).
    fn enum_clone(&mut self, id: TypeId, name: &str, variants: &[(String, Vec<Type>)], params: &[String]) -> Vec<Stmt> {
        let mut arms = Vec::new();
        for (variant, tys) in variants {
            let path = format!("{name}.{variant}");
            let ty_name = self.ident(name);
            let mut body = Vec::new();
            let built = if tys.is_empty() {
                self.field(ty_name, variant)
            } else {
                let parts: Vec<Expr> = tys
                    .iter()
                    .enumerate()
                    .map(|(i, ty)| {
                        let v = self.ident(&format!("__a{i}"));
                        self.clone_of(v, ty, params, &mut body)
                    })
                    .collect();
                self.method_call(ty_name, variant, parts)
            };
            body.push(self.ret(built));
            let block = self.block(body);
            arms.push(arm(self.variant_pattern(id, variant, &path, tys.len(), "__a"), block));
        }
        let scrutinee = self.ident("self");
        vec![self.expr_stmt(ExprKind::Match { scrutinee: Box::new(scrutinee), arms })]
    }

    /// Check what `write_derived_methods` and `wrapper_fns` wrote, like any
    /// declaration. Checking one can ask for another wrapper's pair, so it
    /// drains until nothing is left.
    pub(super) fn check_pending_derived(&mut self) {
        let outer_derived = std::mem::replace(&mut self.in_derived_body, true);
        while !self.pending_derived.is_empty() {
            let batch = std::mem::take(&mut self.pending_derived);
            for (decl, owner) in batch {
                let decl = match (owner, decl.kind) {
                    // A type's methods are checked against the type itself, not
                    // its name: `Span` in program scope can be an alias of
                    // something else entirely (`type alias Span = Duration`),
                    // and the stdlib's `Span` is the one being derived. So the
                    // parameters say `Self` while they're checked and get the
                    // name back afterwards, for the passes that resolve names
                    // in their own scope.
                    (Some(id), DeclKind::Impl(mut imp)) => {
                        // `clone` builds a value, and building one names the
                        // type. A program type of the same name takes that name
                        // over — `struct IoError` beside the stdlib's enum — so
                        // the body would build the program's type. Such a
                        // stdlib type keeps its in-place copy. Asked the way
                        // the body's struct literal asks, so an alias taking
                        // the name (`type alias Span = Duration`) counts too.
                        let named_here = imp.target_ty.name().and_then(|n| self.types.lookup(&n))
                            == Some(Type::Named(id));
                        if !named_here && imp.methods.iter().any(|m| m.name == "clone") {
                            imp.methods.retain(|m| m.name != "clone");
                            if let Some(TypeDef::Struct { methods, .. } | TypeDef::Enum { methods, .. }) =
                                self.types.get_mut(id)
                            {
                                // No body is written for it now, so the
                                // method names none: a call that asks which
                                // declaration it runs gets `None` and copies
                                // in place, rather than calling a
                                // `IoError_clone` that never exists.
                                for m in methods.iter_mut().filter(|m| m.name == "clone") {
                                    m.origin = rask_types::MethodOrigin::Structural;
                                    m.decl = None;
                                }
                            }
                            if imp.methods.is_empty() {
                                continue;
                            }
                        }
                        let named = imp.target_ty.clone();
                        let name_self = |imp: &mut ImplDecl| {
                            for m in &mut imp.methods {
                                for p in &mut m.params {
                                    if p.ty.as_ref().is_some_and(|t| t.is_name("Self")) {
                                        p.ty = Some(named.clone());
                                    }
                                }
                                if m.ret_ty.as_ref().is_some_and(|t| t.is_name("Self")) {
                                    m.ret_ty = Some(named.clone());
                                }
                            }
                        };
                        // A generic type's `Self` is the type over its own
                        // parameters, `Slot<T>`, which only the written name
                        // carries. The parameters come into scope from there.
                        if !named.args().is_empty() {
                            name_self(&mut imp);
                        }
                        // A stdlib type's bodies name its variants the way
                        // the stdlib does: `Color.Red` in `terminal.Color`'s
                        // `eq` is the stdlib's `Color`, whatever the program
                        // calls `Color`.
                        let outer_mode = self.types.stdlib_mode;
                        let outer_pkg = self.types.package;
                        let outer_file = self.types.stdlib_file;
                        self.types.stdlib_mode = matches!(self.types.declared_by(id), TypeOwner::Stdlib);
                        self.types.package = self.types.type_package(id);
                        self.types.stdlib_file = self.types.stdlib_file_of(id);
                        let params = super::declarations::header_type_params(&imp, &self.types);
                        // A derived `eq` over a `T` field calls `T`'s `eq`,
                        // which it may: it exists only where `T: Equal`
                        // (`derive_bounds`). The body is checked under that
                        // condition, as a written `where` would put it.
                        let conditions: Vec<_> = match self.types.get(id) {
                            Some(TypeDef::Struct { methods, .. } | TypeDef::Enum { methods, .. }) => imp
                                .methods
                                .iter()
                                .map(|f| {
                                    methods
                                        .iter()
                                        .find(|m| m.name == f.name)
                                        .map(|m| m.owner_bounds.iter().cloned().collect())
                                        .unwrap_or_default()
                                })
                                .collect(),
                            _ => vec![std::collections::HashMap::new(); imp.methods.len()],
                        };
                        // The type's own declared bounds hold in every
                        // method too: `BufferedReader<R: Reader>`'s derived
                        // `eq` still knows `R: Reader`.
                        let declared = super::declarations::declared_header_bounds(&imp, &self.types);
                        let outer = self.with_type_params(params, |this| {
                            let me = this.own_self_type(id);
                            let outer = this.current_self_type.replace(me);
                            for (m, mut bounds) in imp.methods.iter().zip(conditions) {
                                for (p, b) in &declared {
                                    bounds.entry(p.clone()).or_default().extend(b.iter().cloned());
                                }
                                this.current_impl_type_param_bounds = bounds;
                                this.check_fn(m);
                            }
                            this.current_impl_type_param_bounds = std::collections::HashMap::new();
                            outer
                        });
                        self.types.stdlib_mode = outer_mode;
                        self.types.package = outer_pkg;
                        self.types.stdlib_file = outer_file;
                        self.current_self_type = outer;
                        name_self(&mut imp);
                        // Filed with its type, so mono reads the owner by
                        // identity: by name, a program `Wide<comptime N>`'s
                        // `clone` was taken for the stdlib `Wide<T>`'s (#2540).
                        self.types.record_method_decl(id, decl.id);
                        Decl { id: decl.id, kind: DeclKind::Impl(imp), span: decl.span }
                    }
                    (_, kind) => {
                        let decl = Decl { id: decl.id, kind, span: decl.span };
                        self.check_decl(&decl);
                        decl
                    }
                };
                self.derived_decls.push(decl);
            }
        }
        self.in_derived_body = outer_derived;
    }

    /// The part of a tuple, optional or result that has no `eq`, which `==`
    /// on the whole would have to call. Those answer through their parts (an
    /// optional is a result whose error side is `none`); anything else is a
    /// part, and has `eq` when it implements `Equal`.
    fn part_without_eq(&self, ty: &Type) -> Option<Type> {
        match ty {
            Type::Tuple(elems) | Type::Union(elems) => elems.iter().find_map(|e| self.part_without_eq(e)),
            Type::Result { ok, err } => self.part_without_eq(ok).or_else(|| self.part_without_eq(err)),
            Type::Unit | Type::None | Type::Never | Type::Error => None,
            t if crate::interfaces::implements_interface(&self.types, t, "Equal") => None,
            t => Some(t.clone()),
        }
    }

    /// Settle the operator `eq` calls on wrappers, now their operand types are
    /// known, and write the pairs a wrapper type argument needs.
    ///
    /// A type argument because that is where a map key is: `Map<(i64, string),
    /// V>`, and `Set<(i64, string)>`, whose map lives in a generic body this
    /// checker never sees instantiated. Native looks the pair up by the key's
    /// type (`TypedProgram::wrapper_fns`) wherever it builds the map.
    pub(super) fn settle_derived_wrappers(&mut self, decls: &[Decl]) {
        let pending = std::mem::take(&mut self.pending_wrapper_eq);
        for (call, recv, arg, span, against_none) in pending {
            let ty_of = |this: &Self, id: NodeId| this.node_types.get(&id).map(|t| this.ctx.apply(t));
            let (Some(a), Some(b)) = (ty_of(self, recv), ty_of(self, arg)) else { continue };
            // `opt == value` is the optional against the value made present:
            // the same `eq`, with the bare side widened at the call. `value ==
            // opt` goes through the function whatever the payload is, since
            // only a call widens a receiver.
            let (wrapper, mixed) = if a == b {
                (a.clone(), false)
            } else if a.as_option() == Some(&b) {
                (a.clone(), false)
            } else if b.as_option() == Some(&a) {
                (b.clone(), true)
            } else {
                continue;
            };
            if !Self::is_wrapper(&wrapper) {
                continue;
            }
            // A tuple or optional compares part by part through each part's
            // own `eq` (type.tuples/TU9, EQ5), so every part needs one. With
            // a part that has none — a struct holding a closure, an `any I`
            // whose `eq` the box can't call (type.interfaces/TR2) — nothing
            // made the comparison an error, and it answered `false` for two
            // equal values.
            if is_concrete(&wrapper) && !against_none {
                if let Some(part) = self.part_without_eq(&wrapper) {
                    self.errors.push(super::TypeError::NoEquality { ty: wrapper, part, span });
                    continue;
                }
            }
            if !(mixed || Self::wrapper_needs_fns(&wrapper)) {
                continue;
            }
            let a = wrapper;
            let Some(name) = self.wrapper_fns(&a).eq else { continue };
            let sym = self.wrapper_symbols[&name];
            let callee = self.derived_id();
            self.resolved.resolutions.insert(callee, sym);
            self.node_types.insert(callee, Type::fn_borrowing(vec![a.clone(), a.clone()], Type::Bool));
            self.call_targets.insert(call, super::type_defs::Callee::Free(sym));
            self.wrapper_calls.insert(call, (callee, name));
        }

        // `.clone()` on a wrapper has no method to reach: `T?`, `T or E` and
        // tuples aren't types anything declares methods on. The call goes
        // through the wrapper's own `clone`, or is the value itself when a
        // copy is already a clone. Natively it was a call to an
        // `Option_clone` nothing emits (#1611).
        let pending = std::mem::take(&mut self.pending_wrapper_clone);
        for (call, recv) in pending {
            let Some(ty) = self.node_types.get(&recv).map(|t| self.ctx.apply(t)) else { continue };
            // A newtype that writes no `clone` clones as what it wraps, so
            // `Id(4).clone()` over an `i64` is the value and a `Pair` over a
            // tuple runs the tuple's function.
            let ty = self.types.clone_as(&ty);
            if !is_concrete(&ty) {
                // A wrapper naming the body's own type parameters, like
                // `(Vec<T>, i64)` inside `func pair<T>`: its concrete type
                // exists only per instance, so it runs a clone generic over
                // those parameters, which each instance binds to its own.
                self.generic_clone_call(call, &ty);
                continue;
            }
            if self.clone_is_the_value(&ty) {
                self.copied_clones.insert(call);
                self.copied_reads.insert(recv);
                continue;
            }
            if !Self::is_wrapper(&ty) {
                continue;
            }
            let Some(name) = self.wrapper_fns(&ty).clone else { continue };
            let sym = self.wrapper_symbols[&name];
            let callee = self.derived_id();
            self.resolved.resolutions.insert(callee, sym);
            self.node_types.insert(callee, Type::fn_borrowing(vec![ty.clone()], ty.clone()));
            self.call_targets.insert(call, super::type_defs::Callee::Free(sym));
            self.wrapper_calls.insert(call, (callee, name));
        }

        // The program's own expressions only: a stdlib body's types are its
        // business, and are full of `void or E` nobody keys a map with.
        let mut ids = Vec::new();
        rask_ast::visit::walk_decls(decls, &mut |e| ids.push(e.id));
        let mut args: Vec<Type> = Vec::new();
        let own: std::collections::HashSet<NodeId> = ids.iter().copied().collect();
        for id in ids {
            if let Some(ty) = self.node_types.get(&id) {
                let ty = self.ctx.apply(ty);
                collect_wrapper_args(&ty, &mut args, &self.types);
                // A wrapper whose clone runs program code: cloning an array
                // of them clones each element with this `clone`, and no call
                // node asks for it. (A closure's clone takes wrappers apart
                // itself, so a generic instance needs none of these.)
                if Self::is_wrapper(&ty) && !args.contains(&ty) && self.types.clone_runs_program_code(&ty) {
                    args.push(ty);
                }
            }
        }
        // A generic call's type arguments: `code((1, 2))` with `K: Hashable`
        // calls `k.hash()` on a tuple at that instance (#1976).
        let call_args: Vec<Type> = self
            .pending_call_type_args
            .iter()
            .filter(|(call, _)| own.contains(call))
            .flat_map(|(_, vars)| vars.iter().map(|(_, t)| self.ctx.apply(t)))
            .collect();
        for ty in call_args {
            // A newtype bound to `T` clones as what it wraps: `dup(pair)`
            // with `type Pair = (Names, i64)` runs the tuple's clone.
            let peeled = self.types.clone_as(&ty);
            if Self::is_wrapper(&peeled) && !args.contains(&peeled) {
                collect_wrapper_args(&peeled, &mut args, &self.types);
                args.push(peeled);
            }
            collect_wrapper_args(&ty, &mut args, &self.types);
            if Self::is_wrapper(&ty) && !args.contains(&ty) {
                args.push(ty);
            }
        }
        for ty in args {
            if is_concrete(&ty) {
                self.wrapper_fns(&ty);
            }
        }

        self.push_scope();
        self.check_pending_derived();
        self.pop_scope();
        self.solve_constraints();
    }

    /// `.clone()` on a wrapper whose parts name type parameters, sent to
    /// `generic_wrapper_clone` with each parameter bound to itself.
    fn generic_clone_call(&mut self, call: NodeId, ty: &Type) {
        if !Self::is_wrapper(ty) || ty.contains(&|t| matches!(t, Type::Var(_) | Type::Error)) {
            return;
        }
        let params = std::cell::RefCell::new(Vec::<String>::new());
        ty.contains(&|t| {
            if let Type::UnresolvedNamed(n) = t {
                if !params.borrow().contains(n) {
                    params.borrow_mut().push(n.clone());
                }
            }
            false
        });
        let params = params.into_inner();
        if params.is_empty() {
            return;
        }
        let name = self.generic_wrapper_clone(ty, &params);
        let sym = self.wrapper_symbols[&name];
        let callee = self.derived_id();
        self.resolved.resolutions.insert(callee, sym);
        self.node_types.insert(callee, Type::fn_borrowing(vec![ty.clone()], ty.clone()));
        self.call_targets.insert(call, super::type_defs::Callee::Free(sym));
        self.wrapper_calls.insert(call, (callee, name));
        let bound = self.fn_type_params[&sym].iter().map(|p| (p.clone(), Type::UnresolvedNamed(p.clone()))).collect();
        self.pending_call_type_args.push((call, bound));
    }

    // ─── Wrappers ──────────────────────────────────────────────

    /// A tuple, optional or result, which only `==` and the derived code reach.
    pub(super) fn is_wrapper(ty: &Type) -> bool {
        matches!(ty, Type::Tuple(_) | Type::Result { .. })
    }

    /// Whether `==` on this wrapper has to go through its parts' own `eq`:
    /// it holds something other than a scalar or a string, which the backends
    /// compare in place. Two `(i64, string)` don't need a function; two
    /// `(Vec<i64>, i64)` or `Version?` do.
    pub(super) fn wrapper_needs_fns(ty: &Type) -> bool {
        match ty {
            Type::Tuple(elems) => elems.iter().any(Self::wrapper_needs_fns),
            Type::Result { ok, err } => Self::wrapper_needs_fns(ok) || Self::wrapper_needs_fns(err),
            Type::Named(_) | Type::Generic { .. } | Type::UnresolvedNamed(_) | Type::UnresolvedGeneric { .. } => true,
            _ => false,
        }
    }

    /// The `eq`/`hash` pair for a wrapper type, written the first time it is
    /// asked for.
    pub(super) fn wrapper_fns(&mut self, ty: &Type) -> WrapperFns {
        if let Some(found) = self.wrapper_fns.iter().find(|w| &w.ty == ty) {
            return found.clone();
        }
        let outer_span = std::mem::replace(&mut self.derive_span, SP);
        let fns = self.write_wrapper_fns(ty);
        self.derive_span = outer_span;
        fns
    }

    fn write_wrapper_fns(&mut self, ty: &Type) -> WrapperFns {
        let n = self.wrapper_fns.len();
        let mut fns = WrapperFns {
            ty: ty.clone(),
            eq: self.type_has_method(ty, "eq").then(|| derived_fn_name("eq", n)),
            hash: self.type_has_method(ty, "hash").then(|| derived_fn_name("hash", n)),
            compare: (matches!(ty, Type::Tuple(_)) && self.type_has_method(ty, "compare"))
                .then(|| derived_fn_name("compare", n)),
            clone: (!self.clone_is_the_value(ty) && self.type_has_method(ty, "clone"))
                .then(|| derived_fn_name("clone", n)),
            methods: Vec::new(),
        };
        if self.clone_is_the_value(ty) && self.type_has_method(ty, "clone") {
            fns.methods.push(("clone".to_string(), super::type_defs::WrapperMethod::IsCopy));
        }
        // Registered before the bodies are written: one holding another
        // wrapper asks for that one's pair while this one is half built.
        self.wrapper_fns.push(fns.clone());
        let mut written = Vec::new();
        if let Some(name) = &fns.eq {
            let sym = self.wrapper_symbol(name, ty, Type::Bool);
            self.wrapper_symbols.insert(name.clone(), sym);
            written.push((name.clone(), 0, sym));
        }
        if let Some(name) = &fns.hash {
            let sym = self.wrapper_symbol(name, ty, Type::U64);
            self.wrapper_symbols.insert(name.clone(), sym);
            written.push((name.clone(), 1, sym));
        }
        if let Some(name) = &fns.compare {
            let ordering = self.ordering_type();
            let sym = self.wrapper_symbol(name, ty, ordering);
            self.wrapper_symbols.insert(name.clone(), sym);
            written.push((name.clone(), 2, sym));
        }
        if let Some(name) = &fns.clone {
            let sym = self.wrapper_symbol(name, ty, ty.clone());
            self.wrapper_symbols.insert(name.clone(), sym);
            written.push((name.clone(), 3, sym));
        }
        // The method each `which` writes, in the order of the arms below.
        const METHODS: [&str; 4] = ["eq", "hash", "compare", "clone"];
        for (_, which, sym) in &written {
            fns.methods.push((METHODS[*which].to_string(), super::type_defs::WrapperMethod::Runs(*sym)));
        }
        if let Some(entry) = self.wrapper_fns.iter_mut().find(|w| &w.ty == ty) {
            entry.methods = fns.methods.clone();
        }
        for (name, which, sym) in written {
            let f = match which {
                0 => {
                    let body = self.wrapper_eq_body(ty);
                    self.free_fn(&name, ty, true, "bool", body)
                }
                1 => {
                    let body = self.wrapper_hash_body(ty);
                    self.free_fn(&name, ty, false, "u64", body)
                }
                3 => {
                    let body = self.wrapper_clone_body(ty);
                    let mut f = self.free_fn(&name, ty, false, "void", body);
                    f.ret_ty = Some(self.written(ty));
                    f
                }
                _ => {
                    let body = self.wrapper_compare_body(ty);
                    self.free_fn(&name, ty, true, "Ordering", body)
                }
            };
            self.symbol_runs(sym, f.id);
            let id = self.derived_id();
            self.resolved.decl_symbols.insert(id, sym);
            self.pending_derived.push((Decl { id, kind: DeclKind::Fn(f), span: SP }, None));
        }
        fns
    }

    fn wrapper_symbol(&mut self, name: &str, ty: &Type, ret: Type) -> rask_resolve::SymbolId {
        let ret_written = self.written(&ret);
        let sym = self.resolved.symbols.insert(
            name.to_string(),
            rask_resolve::SymbolKind::Function {
                params: Vec::new(),
                ret_ty: Some(ret_written),
                is_unsafe: false,
                // Set by `symbol_runs` once the body is written.
                decl: rask_ast::NodeId::DUMMY,
            },
            None,
            SP,
            false,
        );
        // `hash` and `clone` take one value; `eq` and `compare` take two.
        let params = if ret == Type::U64 || &ret == ty {
            vec![ty.clone()]
        } else {
            vec![ty.clone(), ty.clone()]
        };
        self.symbol_types.insert(sym, Type::fn_borrowing(params, ret));
        sym
    }

    fn wrapper_eq_body(&mut self, ty: &Type) -> Vec<Stmt> {
        let (a, b) = (self.ident("a"), self.ident("b"));
        let body = self.eq_by_shape(a, b, ty);
        vec![self.ret(body)]
    }

    /// Lexicographic, element by element.
    fn wrapper_compare_body(&mut self, ty: &Type) -> Vec<Stmt> {
        let Type::Tuple(elems) = ty else { return Vec::new() };
        let mut body = Vec::new();
        for (i, t) in elems.iter().enumerate() {
            let (a, b) = (self.path("a", &i.to_string()), self.path("b", &i.to_string()));
            body.extend(self.compare_step(a, b, t));
        }
        let equal = self.ordering("Equal");
        body.push(self.ret(equal));
        body
    }

    fn wrapper_hash_body(&mut self, ty: &Type) -> Vec<Stmt> {
        let a = self.ident("a");
        let body = self.hash_by_shape(a, ty);
        vec![self.ret(body)]
    }

    /// A copy of a wrapper, part by part. Each shape returns, because a
    /// `return` is where a part widens back into the wrapper.
    ///
    /// `if a? as x { return x.clone() }` then `return none`; `return (a.0.clone(),
    /// a.1)`; `match a { T as x => { return x.clone() }, E as e => … }`.
    fn wrapper_clone_body(&mut self, ty: &Type) -> Vec<Stmt> {
        match ty {
            Type::Result { ok, err } if **err == Type::None => {
                let x = self.fresh_name();
                let xe = self.ident(&x);
                let copy = self.clone_of(xe, ok, &[], &mut Vec::new());
                let then = self.ret_block(copy);
                let a = self.ident("a");
                let cond = self.expr(ExprKind::IsPresent { expr: Box::new(a), binding: Some(x), chain: false });
                let check = self.expr_stmt(ExprKind::If {
                    cond: Box::new(cond),
                    then_branch: Box::new(then),
                    else_branch: None,
                });
                let none = self.expr(ExprKind::None);
                vec![check, self.ret(none)]
            }
            Type::Result { .. } => self.result_clone_body(ty, &[]),
            Type::Tuple(elems) => {
                let parts: Vec<Expr> = elems
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        let a = self.ident("a");
                        let x = self.field(a, &i.to_string());
                        self.clone_of(x, t, &[], &mut Vec::new())
                    })
                    .collect();
                let tuple = self.expr(ExprKind::Tuple(parts));
                vec![self.ret(tuple)]
            }
            _ => Vec::new(),
        }
    }

    /// A copy of a value of `ty`, as the derived code spells it. A value whose
    /// bytes are all of it is just read; a wrapper has no `.clone()` and goes
    /// through its function; everything else calls its own `clone`.
    ///
    /// `params` are the generic type's own, whose body this is. A tuple or
    /// optional naming one is copied in line: `(v.0.clone(), v.1)` for a
    /// tuple, and for an optional, statements pushed onto `prelude` ahead of
    /// the use:
    ///
    /// ```text
    /// mut r: T? = none
    /// if v? as x { r = x.clone() }
    /// ```
    ///
    /// Not `if v? as x { x.clone() } else { none }`: an `if` doesn't widen its
    /// branches to `T?`. A `T or E` goes through `generic_wrapper_clone`.
    fn clone_of(&mut self, v: Expr, ty: &Type, params: &[String], prelude: &mut Vec<Stmt>) -> Expr {
        // A newtype that writes no `clone` clones as what it wraps. Over a
        // scalar the value is its copy; over a tuple or optional the copy is
        // the wrapped value's, wrapped again: `Pair(v.value…)`. Called as a
        // method, the call named an `i64_clone` or a tuple's derived clone
        // that nothing emits. Over anything else the method call reaches the
        // wrapped type's `clone` (`dispatch_receiver`).
        let peeled = self.types.clone_as(ty);
        if self.clone_is_the_value(&peeled) {
            return v;
        }
        if Self::is_wrapper(&peeled) {
            if let Some((name, args, inner)) = self.newtype_layer(ty) {
                let x = self.field(v, "value");
                let value = self.clone_of(x, &inner, params, prelude);
                // A generic newtype is rebuilt at its own arguments: a bare
                // `P2(…)` would type as `P2` with none (E0308).
                let type_args = args.iter().map(|a| self.written(a)).collect();
                return self.expr(ExprKind::StructLit {
                    name,
                    type_args,
                    fields: vec![rask_ast::expr::FieldInit { name: "value".to_string(), value, name_span: rask_ast::Span::new(0, 0) }],
                    spread: None,
                    comptime_fields: Vec::new(),
                    declared: None,
                    reflected: Vec::new(), name_span: rask_ast::Span::new(0, 0)
                });
            }
        }
        if self.clone_is_the_value(ty) {
            return v;
        }
        if Self::is_wrapper(ty) && Self::names_param(ty, params) {
            match ty {
                Type::Tuple(elems) => {
                    let parts = elems
                        .iter()
                        .enumerate()
                        .map(|(i, t)| {
                            let x = self.field(v.clone(), &i.to_string());
                            self.clone_of(x, t, params, prelude)
                        })
                        .collect();
                    return self.expr(ExprKind::Tuple(parts));
                }
                t if t.is_option() => {
                    let ok = t.as_option().expect("checked by is_option").clone();
                    let (r, x) = (self.fresh_name(), self.fresh_name());
                    let none = self.expr(ExprKind::None);
                    prelude.push(self.stmt(StmtKind::Mut {
                        name: r.clone(),
                        name_span: SP,
                        ty: Some(self.written(ty)),
                        init: none,
                    }));
                    // The payload's own prelude runs where `x` is bound.
                    let mut inner = Vec::new();
                    let xe = self.ident(&x);
                    let copy = self.clone_of(xe, &ok, params, &mut inner);
                    let target = self.ident(&r);
                    inner.push(self.stmt(StmtKind::Assign { target, value: copy, op: None }));
                    let then = self.block(inner);
                    let cond = self.expr(ExprKind::IsPresent { expr: Box::new(v), binding: Some(x), chain: false });
                    prelude.push(self.expr_stmt(ExprKind::If {
                        cond: Box::new(cond),
                        then_branch: Box::new(then),
                        else_branch: None,
                    }));
                    return self.ident(&r);
                }
                Type::Result { err, .. } if **err != Type::None => {
                    let name = self.generic_wrapper_clone(ty, params);
                    return self.call_wrapper(&name, vec![v]);
                }
                _ => {}
            }
        }
        if Self::is_wrapper(ty) {
            if let Some(clone) = self.wrapper_fns(ty).clone {
                return self.call_wrapper(&clone, vec![v]);
            }
        }
        self.write_element_wrappers(ty);
        self.method_call(v, "clone", vec![])
    }

    /// A newtype that writes no `clone`, one layer down: its name and the
    /// arguments, and the type it wraps at those arguments. `None` for
    /// anything else.
    fn newtype_layer(&self, ty: &Type) -> Option<(String, Vec<Type>, Type)> {
        let (id, args) = match ty {
            Type::Named(id) => (*id, &[][..]),
            Type::Generic { base, args } => (*base, &args[..]),
            _ => return None,
        };
        let Some(TypeDef::NominalAlias { name, methods, .. }) = self.types.get(id) else {
            return None;
        };
        if methods.iter().any(|m| m.name == "clone") {
            return None;
        }
        let wraps = self.types.newtype_wraps(ty)?;
        Some((name.clone(), args.iter().map(|rask_types::GenericArg::Type(t)| (**t).clone()).collect(), wraps))
    }

    /// Whether `ty` mentions one of a generic type's own parameters.
    fn names_param(ty: &Type, params: &[String]) -> bool {
        !params.is_empty() && ty.contains(&|t| matches!(t, Type::UnresolvedNamed(n) if params.contains(n)))
    }

    /// `match a { T as x => { return x.clone() }, none => { return none }, E as e => … }`,
    /// a `void` side being the trailing `_` with a bare `return`. Each arm
    /// returns, since a `return` is where a branch widens back into the result.
    fn result_clone_body(&mut self, ty: &Type, params: &[String]) -> Vec<Stmt> {
        let a = self.ident("a");
        let m = self.branch_match(a, ty, |s, _, branch, x| match branch {
            Branch::Value(side) => {
                let mut body = Vec::new();
                let copy = s.clone_of(x.expect("a value branch binds"), side, params, &mut body);
                body.push(s.ret(copy));
                s.block(body)
            }
            Branch::None => {
                let none = s.expr(ExprKind::None);
                s.ret_block(none)
            }
            Branch::Void => {
                let r = s.stmt(StmtKind::Return(None));
                s.block(vec![r])
            }
        });
        vec![self.stmt(StmtKind::Expr(m))]
    }

    /// `match scrutinee { … }` over a `T or E`, one arm per branch, each body
    /// written by `body` from the branch's position, the branch, and its bound
    /// payload. Derived clone, `==` and hash all build their matches here, so
    /// they agree on what the branches are.
    fn branch_match(
        &mut self,
        scrutinee: Expr,
        ty: &Type,
        mut body: impl FnMut(&mut Self, usize, &Branch, Option<Expr>) -> Expr,
    ) -> Expr {
        let mut arms = Vec::new();
        for (i, branch) in result_branches(ty).iter().enumerate() {
            let (pattern, bound) = self.branch_pattern(branch, true);
            let e = body(self, i, branch, bound);
            arms.push(arm(pattern, e));
        }
        self.expr(ExprKind::Match { scrutinee: Box::new(scrutinee), arms })
    }

    /// The pattern naming `branch`, and the payload it binds when `bind` asks.
    fn branch_pattern(&mut self, branch: &Branch, bind: bool) -> (Pattern, Option<Expr>) {
        match branch {
            Branch::Value(side) => {
                let written = self.written(side);
                if !bind {
                    return (self.pat(PatternKind::TypePat { ty: written, binding: None }), None);
                }
                let x = self.fresh_name();
                let xe = self.ident(&x);
                (self.pat(PatternKind::TypePat { ty: written, binding: Some(x) }), Some(xe))
            }
            Branch::None => (self.pat(PatternKind::TypePat { ty: TypeExpr::NoneType, binding: None }), None),
            Branch::Void => (self.pat(PatternKind::Wildcard), None),
        }
    }

    /// The copy of a tuple, optional or `T or E` naming type parameters: a
    /// generic function over the parameters it names. A derived clone
    /// writes a tuple or optional in line and asks this only for a `T or E`;
    /// a `.clone()` in a generic body asks it for any of them.
    ///
    /// ```text
    /// func derived#clone_generic#0<T>(a: T or MyErr) -> T or MyErr {
    ///     match a {
    ///         T as x => { return x.clone() }
    ///         MyErr as x => { return x.clone() }
    ///     }
    /// }
    /// ```
    ///
    /// A function because only a `return` widens a branch back into `T or E`,
    /// and generic because the wrapper functions the concrete case uses are one
    /// per concrete type. Without it the type kept MIR's in-place copy, which
    /// freed the source before deep-copying out of it (#1439).
    fn generic_wrapper_clone(&mut self, ty: &Type, params: &[String]) -> String {
        if let Some((_, name)) = self.generic_wrapper_clones.iter().find(|(t, _)| t == ty) {
            return name.clone();
        }
        let outer_span = std::mem::replace(&mut self.derive_span, SP);
        let name = self.write_generic_wrapper_clone(ty, params);
        self.derive_span = outer_span;
        name
    }

    fn write_generic_wrapper_clone(&mut self, ty: &Type, params: &[String]) -> String {
        let name = derived_fn_name("clone_generic", self.generic_wrapper_clones.len());
        self.generic_wrapper_clones.push((ty.clone(), name.clone()));
        let named: Vec<String> = params
            .iter()
            .filter(|p| ty.contains(&|t| matches!(t, Type::UnresolvedNamed(n) if n == *p)))
            .cloned()
            .collect();

        let body = if matches!(ty, Type::Result { err, .. } if **err != Type::None) {
            self.result_clone_body(ty, params)
        } else {
            let mut body = Vec::new();
            let a = self.ident("a");
            let copy = self.clone_of(a, ty, params, &mut body);
            body.push(self.ret(copy));
            body
        };

        let sym = self.wrapper_symbol(&name, ty, ty.clone());
        self.wrapper_symbols.insert(name.clone(), sym);
        self.fn_type_params.insert(sym, named.clone());
        let mut f = self.free_fn(&name, ty, false, "void", body);
        f.ret_ty = Some(self.written(ty));
        f.type_params = named
            .into_iter()
            .map(|name| rask_ast::decl::TypeParam {
                name,
                is_comptime: false,
                comptime_type: None,
                bounds: Vec::new(),
                default: None,
            })
            .collect();
        self.symbol_runs(sym, f.id);
        let id = self.derived_id();
        self.resolved.decl_symbols.insert(id, sym);
        self.pending_derived.push((Decl { id, kind: DeclKind::Fn(f), span: SP }, None));
        name
    }

    /// A wrapper's symbol is made before its body, so it learns which
    /// declaration a call to it runs once there is one.
    fn symbol_runs(&mut self, sym: rask_resolve::SymbolId, fn_id: rask_ast::NodeId) {
        if let Some(rask_resolve::SymbolKind::Function { decl, .. }) =
            self.resolved.symbols.get_mut(sym).map(|s| &mut s.kind)
        {
            *decl = fn_id;
        }
    }

    /// Whether `x.clone()` can be `x` itself: the bytes are the whole value
    /// and the type copies. A tuple of scalars clones by copying its bytes,
    /// but a tuple moves (VS5c), so reading it bare is a view of the original
    /// (#1843) or a move of a borrowed one (#2205). Its clone builds a new
    /// tuple from the parts.
    fn clone_is_the_value(&self, ty: &Type) -> bool {
        Self::clones_by_copy(ty) && self.types.is_copy(ty)
    }

    /// Whether copying the bytes is the whole of a clone: scalars, and the
    /// wrappers built only from them.
    fn clones_by_copy(ty: &Type) -> bool {
        match ty {
            Type::Unit | Type::Bool | Type::Char | Type::None
            | Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
            | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
            | Type::F32 | Type::F64 => true,
            // An address: the copy points where the original does.
            Type::RawPtr(_) => true,
            Type::Tuple(elems) => elems.iter().all(Self::clones_by_copy),
            Type::Result { ok, err } => Self::clones_by_copy(ok) && Self::clones_by_copy(err),
            _ => false,
        }
    }

    /// `a == b` for two values of `ty`, as the derived code spells it: through
    /// the wrapper's function when it has one, otherwise the operator.
    fn eq_of(&mut self, a: Expr, b: Expr, ty: &Type) -> Expr {
        // A wrapper naming the generic type's own parameter (`T?`, `(T,
        // string)`) has no function: those are written per concrete type. It
        // is spelled out in place, and each `T` part calls the instance's own
        // `eq`.
        if Self::is_wrapper(ty) && !is_concrete(ty) {
            return self.eq_by_shape(a, b, ty);
        }
        if Self::is_wrapper(ty) && Self::wrapper_needs_fns(ty) {
            if let Some(eq) = self.wrapper_fns(ty).eq {
                return self.call_wrapper(&eq, vec![a, b]);
            }
        }
        // `T or E` has no `==` of its own; written out by shape even when it
        // holds only scalars.
        if matches!(ty, Type::Result { err, .. } if **err != Type::None) {
            return self.eq_by_shape(a, b, ty);
        }
        self.write_element_wrappers(ty);
        self.op(a, BinOp::Eq, b)
    }

    /// The hash of a value of `ty`. A wrapper has no `.hash()`.
    fn hash_of(&mut self, v: Expr, ty: &Type) -> Expr {
        // Spelled out in place when it names a parameter, as in `eq_of`.
        if Self::is_wrapper(ty) && !is_concrete(ty) {
            return self.hash_by_shape(v, ty);
        }
        if Self::is_wrapper(ty) {
            if let Some(hash) = self.wrapper_fns(ty).hash {
                return self.call_wrapper(&hash, vec![v]);
            }
        }
        self.write_element_wrappers(ty);
        self.method_call(v, "hash", vec![])
    }

    /// The pairs for wrappers `ty` holds as elements. A field of type
    /// `[(string, i64); 2]` hashes through the array's generic body, which
    /// calls `hash` on each tuple through its bound; that call reads the
    /// tuple's pair, and nothing else asked for it (#2879).
    fn write_element_wrappers(&mut self, ty: &Type) {
        let mut parts = Vec::new();
        collect_wrapper_args(ty, &mut parts, &self.types);
        for part in parts {
            if is_concrete(&part) {
                self.wrapper_fns(&part);
            }
        }
    }

    fn eq_by_shape(&mut self, a: Expr, b: Expr, ty: &Type) -> Expr {
        match ty {
            // `if a? as x { if b? as y { x == y } else { false } } else { !b? }`
            Type::Result { ok, err } if **err == Type::None => {
                let (x, y) = (self.fresh_name(), self.fresh_name());
                let (xe, ye) = (self.ident(&x), self.ident(&y));
                let inner_eq = self.eq_of(xe, ye, ok);
                let no = self.bool_lit(false);
                let both = self.present(b.clone(), Some(y), inner_eq, no);
                let b_present = self.expr(ExprKind::IsPresent { expr: Box::new(b), binding: None, chain: false });
                let b_absent = self.expr(ExprKind::Unary {
                    op: rask_ast::expr::UnaryOp::Not,
                    operand: Box::new(b_present),
                });
                self.present(a, Some(x), both, b_absent)
            }
            // `match a { T as x => match b { T as y => x == y, _ => false },
            // none => match b { none => true, _ => false }, E as x => … }`
            //
            // The trailing `_` of a `void` side matches when `b` is in none of
            // the other branches.
            Type::Result { .. } => {
                let others: Vec<Branch> =
                    result_branches(ty).into_iter().filter(|br| !matches!(br, Branch::Void)).collect();
                self.branch_match(a, ty, |s, _, branch, x| {
                    let mut arms = Vec::new();
                    if let Branch::Void = branch {
                        for other in &others {
                            let (pattern, _) = s.branch_pattern(other, false);
                            let no = s.bool_lit(false);
                            arms.push(arm(pattern, no));
                        }
                        let yes = s.bool_lit(true);
                        arms.push(arm(s.pat(PatternKind::Wildcard), yes));
                    } else {
                        let (pattern, y) = s.branch_pattern(branch, true);
                        let same = match (branch, x, y) {
                            (Branch::Value(side), Some(x), Some(y)) => s.eq_of(x, y, side),
                            _ => s.bool_lit(true),
                        };
                        let no = s.bool_lit(false);
                        arms.push(arm(pattern, same));
                        arms.push(arm(s.pat(PatternKind::Wildcard), no));
                    }
                    s.expr(ExprKind::Match { scrutinee: Box::new(b.clone()), arms })
                })
            }
            // `a.0 == b.0 && a.1 == b.1`
            Type::Tuple(elems) => {
                let compares: Vec<Expr> = elems
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        let (x, y) = (self.field(a.clone(), &i.to_string()), self.field(b.clone(), &i.to_string()));
                        self.eq_of(x, y, t)
                    })
                    .collect();
                self.all(compares)
            }
            _ => self.op(a, BinOp::Eq, b),
        }
    }

    fn hash_by_shape(&mut self, v: Expr, ty: &Type) -> Expr {
        match ty {
            // `if v? as x { mix(1, x) } else { 0 }`
            Type::Result { ok, err } if **err == Type::None => {
                let x = self.fresh_name();
                let xe = self.ident(&x);
                let inner = self.hash_of(xe, ok);
                let one = self.u64_lit(1);
                let some = self.mix(one, vec![inner]);
                let none = self.u64_lit(0);
                self.present(v, Some(x), some, none)
            }
            // `match v { T as o => mix(1, o), none => 2, E as e => mix(3, e) }`,
            // each branch seeded by its position and one with no payload
            // hashing to that alone.
            Type::Result { .. } => self.branch_match(v, ty, |s, i, branch, x| {
                let tag = s.u64_lit(i as i128 + 1);
                match (branch, x) {
                    (Branch::Value(side), Some(x)) => {
                        let inner = s.hash_of(x, side);
                        s.mix(tag, vec![inner])
                    }
                    _ => tag,
                }
            }),
            Type::Tuple(elems) => {
                let parts: Vec<Expr> = elems
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        let x = self.field(v.clone(), &i.to_string());
                        self.hash_of(x, t)
                    })
                    .collect();
                let seed = self.u64_lit(FNV_OFFSET);
                self.mix(seed, parts)
            }
            _ => self.method_call(v, "hash", vec![]),
        }
    }

    // ─── AST shorthands ────────────────────────────────────────

    pub(super) fn derived_id(&mut self) -> NodeId {
        let id = NodeId(self.next_derived_id);
        self.next_derived_id += 1;
        id
    }

    fn pat(&mut self, kind: PatternKind) -> Pattern {
        Pattern::new(self.derived_id(), kind, Span::new(0, 0))
    }

    /// `E.V` or `E.V(prefix0, prefix1, …)`, with what each part means filed
    /// the way the checker files a written pattern's: the derived bodies are
    /// written after checking, and nothing resolves them again.
    fn variant_pattern(&mut self, enum_id: TypeId, variant: &str, path: &str, n: usize, prefix: &str) -> Pattern {
        let pattern = if n == 0 {
            self.pat(PatternKind::Ident(path.to_string()))
        } else {
            let fields: Vec<Pattern> = (0..n).map(|i| self.pat(PatternKind::Ident(format!("{prefix}{i}")))).collect();
            for field in &fields {
                self.pattern_targets.insert(field.id, rask_types::PatternTarget::Binding);
            }
            self.pat(PatternKind::Constructor { name: path.to_string(), fields, as_type: None, name_span: rask_ast::Span::new(0, 0) })
        };
        self.pattern_targets.insert(
            pattern.id,
            rask_types::PatternTarget::Variant { enum_id, variant: variant.to_string() },
        );
        pattern
    }

    /// `E.A(_, _)`, or `E.A` with no payload: matches the variant, binds nothing.
    fn variant_wildcard_pattern(&mut self, enum_id: TypeId, variant: &str, path: &str, n: usize) -> Pattern {
        let pattern = if n == 0 {
            self.pat(PatternKind::Ident(path.to_string()))
        } else {
            let fields: Vec<Pattern> = (0..n).map(|_| self.pat(PatternKind::Wildcard)).collect();
            self.pat(PatternKind::Constructor { name: path.to_string(), fields, as_type: None, name_span: rask_ast::Span::new(0, 0) })
        };
        self.pattern_targets.insert(
            pattern.id,
            rask_types::PatternTarget::Variant { enum_id, variant: variant.to_string() },
        );
        pattern
    }

    fn fresh_name(&mut self) -> String {
        self.derived_names += 1;
        format!("__d{}", self.derived_names)
    }

    fn written(&self, ty: &Type) -> TypeExpr {
        self.types.written(ty)
    }

    fn expr(&mut self, kind: ExprKind) -> Expr {
        Expr { id: self.derived_id(), kind, span: self.derive_span }
    }

    fn stmt(&mut self, kind: StmtKind) -> Stmt {
        Stmt { id: self.derived_id(), kind, span: self.derive_span }
    }

    fn ident(&mut self, name: &str) -> Expr {
        self.expr(ExprKind::Ident(name.to_string()))
    }

    /// `base.name`
    fn path(&mut self, base: &str, name: &str) -> Expr {
        let object = self.ident(base);
        self.field(object, name)
    }

    fn field(&mut self, object: Expr, name: &str) -> Expr {
        self.expr(ExprKind::Field { object: Box::new(object), field: name.to_string(), reflected: false, type_args: Vec::new(), field_span: rask_ast::Span::new(0, 0) })
    }

    /// An operator in its desugared form, marked as one.
    fn op(&mut self, left: Expr, op: BinOp, right: Expr) -> Expr {
        match rask_ast::expr::binary_op_method(op) {
            Some(method) => {
                let call = self.method_call(left, method, vec![right]);
                self.operator_calls.insert(call.id);
                call
            }
            None => self.expr(ExprKind::Binary { op, left: Box::new(left), right: Box::new(right) }),
        }
    }

    fn method_call(&mut self, object: Expr, method: &str, args: Vec<Expr>) -> Expr {
        self.expr(ExprKind::MethodCall {
            object: Box::new(object),
            method: method.to_string(),
            type_args: None,
            args: args.into_iter().map(|e| CallArg { name: None, mode: ArgMode::Default, expr: e, name_span: rask_ast::Span::new(0, 0) }).collect(), method_span: rask_ast::Span::new(0, 0)
        })
    }

    /// A call to one of the wrapper functions. The callee resolves to the
    /// symbol `wrapper_fns` minted for it, as a written call resolves to the
    /// declaration the resolver found.
    fn call_wrapper(&mut self, name: &str, args: Vec<Expr>) -> Expr {
        let callee = self.ident(name);
        if let Some(&sym) = self.wrapper_symbols.get(name) {
            self.resolved.resolutions.insert(callee.id, sym);
        }
        self.expr(ExprKind::Call {
            func: Box::new(callee),
            args: args.into_iter().map(|e| CallArg { name: None, mode: ArgMode::Default, expr: e, name_span: rask_ast::Span::new(0, 0) }).collect(),
        })
    }

    /// `((seed ^ x0).wrapping_mul(P) ^ x1).wrapping_mul(P) …`
    fn mix(&mut self, seed: Expr, parts: Vec<Expr>) -> Expr {
        parts.into_iter().fold(seed, |h, x| {
            let xored = self.op(h, BinOp::BitXor, x);
            let prime = self.u64_lit(FNV_PRIME);
            self.method_call(xored, "wrapping_mul", vec![prime])
        })
    }

    fn all(&mut self, compares: Vec<Expr>) -> Expr {
        let mut it = compares.into_iter();
        match it.next() {
            None => self.bool_lit(true),
            Some(first) => it.fold(first, |acc, c| {
                self.expr(ExprKind::Binary { op: BinOp::And, left: Box::new(acc), right: Box::new(c) })
            }),
        }
    }

    /// `if value? as bind { then } else { otherwise }`
    fn present(&mut self, value: Expr, bind: Option<String>, then: Expr, otherwise: Expr) -> Expr {
        let cond = self.expr(ExprKind::IsPresent { expr: Box::new(value), binding: bind, chain: false });
        let then = self.block_value(then);
        let otherwise = self.block_value(otherwise);
        self.expr(ExprKind::If {
            cond: Box::new(cond),
            then_branch: Box::new(then),
            else_branch: Some(Box::new(otherwise)),
        })
    }

    fn block_value(&mut self, e: Expr) -> Expr {
        let s = self.stmt(StmtKind::Expr(e));
        self.block(vec![s])
    }

    /// `{ return e }`
    fn ret_block(&mut self, e: Expr) -> Expr {
        let r = self.ret(e);
        self.block(vec![r])
    }

    fn expr_stmt(&mut self, kind: ExprKind) -> Stmt {
        let e = self.expr(kind);
        self.stmt(StmtKind::Expr(e))
    }

    fn block(&mut self, stmts: Vec<Stmt>) -> Expr {
        self.expr(ExprKind::Block(stmts))
    }

    fn ret(&mut self, e: Expr) -> Stmt {
        self.stmt(StmtKind::Return(Some(e)))
    }

    fn u64_lit(&mut self, v: i128) -> Expr {
        self.expr(ExprKind::Int(v, Some(IntSuffix::U64)))
    }

    fn bool_lit(&mut self, b: bool) -> Expr {
        self.expr(ExprKind::Bool(b))
    }

    /// `Ordering.Less` and friends.
    fn ordering(&mut self, variant: &str) -> Expr {
        let ordering = self.ident("Ordering");
        self.field(ordering, variant)
    }

    fn method(&mut self, name: &str, takes_other: bool, ret: &str, body: Vec<Stmt>) -> FnDecl {
        let mut params = vec![param("self", TypeExpr::named("Self"))];
        if takes_other {
            params.push(param("other", TypeExpr::named("Self")));
        }
        fn_decl(self.derived_id(), name, params, ret, body)
    }

    fn free_fn(&mut self, name: &str, ty: &Type, takes_other: bool, ret: &str, body: Vec<Stmt>) -> FnDecl {
        let written = self.written(ty);
        let mut params = vec![param("a", written.clone())];
        if takes_other {
            params.push(param("b", written));
        }
        fn_decl(self.derived_id(), name, params, ret, body)
    }
}

/// The name of a function the compiler wrote: `derived#eq#3`.
///
/// `#` can't appear in an identifier, so no program can declare one of these
/// or call one by name, and a program's own `derived_eq_3` stays its own.
/// Not `$`: that is what an instance's symbol is mangled with, and passes
/// split names on it.
fn derived_fn_name(what: &str, n: usize) -> String {
    format!("derived#{what}#{n}")
}

fn param(name: &str, ty: TypeExpr) -> Param {
    Param {
        name: name.to_string(),
        name_span: SP,
        ty: Some(ty),
        is_take: false,
        is_mutate: false,
        is_deleting: false,
        default: None,
    }
}

fn fn_decl(id: NodeId, name: &str, params: Vec<Param>, ret: &str, body: Vec<Stmt>) -> FnDecl {
    FnDecl {
        id,
        name: name.to_string(),
        type_params: Vec::new(),
        params,
        ret_ty: Some(TypeExpr::named(ret)),
        body,
        is_pub: true,
        is_private: false,
        is_comptime: false,
        is_unsafe: false,
        abi: None,
        attrs: Vec::new(),
        doc: None,
        span: SP,
        decl_start: 0, header: None,
    }
}

fn arm(pattern: Pattern, body: Expr) -> MatchArm {
    MatchArm { pattern, guard: None, body: Box::new(body) }
}

/// One branch a `T or E` value can be in, as a match arm names it. A flat
/// `T? or E` has three, `none` among them (OPT30). A `void` side has no
/// pattern of its own and is the trailing `_`.
enum Branch {
    Value(Type),
    None,
    Void,
}

fn result_branches(ty: &Type) -> Vec<Branch> {
    fn push(side: &Type, out: &mut Vec<Branch>, void: &mut bool) {
        if *side == Type::Unit {
            *void = true;
        } else if let Some(inner) = side.as_option() {
            push(inner, out, void);
            out.push(Branch::None);
        } else if let Type::Union(members) = side {
            // `T or (A | B)` has three branches: `A` and `B` are each one.
            members.iter().for_each(|m| push(m, out, void));
        } else {
            out.push(Branch::Value(side.clone()));
        }
    }
    let Type::Result { ok, err } = ty else { return Vec::new() };
    let (mut out, mut void) = (Vec::new(), false);
    push(ok, &mut out, &mut void);
    push(err, &mut out, &mut void);
    if void {
        out.push(Branch::Void);
    }
    out
}


/// Every wrapper type standing as a type argument or array element inside `ty`.
///
/// A newtype argument counts as what it wraps: `Map<Pair, V>` with
/// `type Pair = (string, i64)` hashes its keys with the tuple's pair, and
/// nothing else asks for it (#3164).
fn collect_wrapper_args(ty: &Type, out: &mut Vec<Type>, types: &super::type_table::TypeTable) {
    collect_wrapper_args_in(ty, out, types, &mut Vec::new());
}

/// `peeled` holds the newtypes already looked through, so one that holds
/// itself (`type Tree = Vec<Tree>`) is read once and one that grows stops at
/// the instantiation limit.
fn collect_wrapper_args_in(
    ty: &Type,
    out: &mut Vec<Type>,
    types: &super::type_table::TypeTable,
    peeled: &mut Vec<Type>,
) {
    match ty {
        Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => {
            for a in args {
                if let rask_types::GenericArg::Type(t) = a {
                    visit_wrapper_arg(t, out, types, peeled);
                }
            }
        }
        Type::Heap(t) => visit_wrapper_arg(t, out, types, peeled),
        // An array's elements reach its generic body as `T`, like a type argument.
        Type::Array { elem, .. } => visit_wrapper_arg(elem, out, types, peeled),
        Type::Tuple(elems) => elems.iter().for_each(|e| collect_wrapper_args_in(e, out, types, peeled)),
        Type::Result { ok, err } => {
            collect_wrapper_args_in(ok, out, types, peeled);
            collect_wrapper_args_in(err, out, types, peeled);
        }
        Type::Fn { params, ret } => {
            params.iter().for_each(|p| collect_wrapper_args_in(&p.ty, out, types, peeled));
            collect_wrapper_args_in(ret, out, types, peeled);
        }
        _ => {}
    }
}

/// A type standing as a type argument, and, for a newtype, what it wraps,
/// which stands there too.
fn visit_wrapper_arg(t: &Type, out: &mut Vec<Type>, types: &super::type_table::TypeTable, peeled: &mut Vec<Type>) {
    if TypeChecker::is_wrapper(t) && !out.contains(t) {
        out.push(t.clone());
    }
    collect_wrapper_args_in(t, out, types, peeled);
    if peeled.contains(t) || peeled.len() > rask_types::INSTANTIATION_LIMIT {
        return;
    }
    if let Some(wraps) = types.newtype_wraps(t) {
        peeled.push(t.clone());
        visit_wrapper_arg(&wraps, out, types, peeled);
    }
}

/// Settled all the way down: no inference variable, and no type parameter
/// still standing for itself (`(K, V)` inside a generic body). Those are
/// written per instantiation or not at all.
fn is_concrete(ty: &Type) -> bool {
    // `Heap<T>` stays an unresolved generic on purpose (`heap_payload`), so
    // it is settled when its payload is. Read as unsettled, a tuple holding
    // one got no `clone` and `.clone()` on it reached MIR with nothing to
    // call (#2468).
    if let Some(payload) = ty.heap_payload() {
        return is_concrete(payload);
    }
    match ty {
        Type::Var(_) | Type::UnresolvedNamed(_) | Type::UnresolvedGeneric { .. } | Type::Error => false,
        Type::Generic { args, .. } => args.iter().all(|a| match a {
            rask_types::GenericArg::Type(t) => is_concrete(t),
        }),
        Type::Tuple(elems) => elems.iter().all(is_concrete),
        Type::Result { ok, err } => is_concrete(ok) && is_concrete(err),
        Type::Fn { params, ret } => params.iter().all(|p| is_concrete(&p.ty)) && is_concrete(ret),
        Type::Array { elem, .. } => is_concrete(elem),
        _ => true,
    }
}
