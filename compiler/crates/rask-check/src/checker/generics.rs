// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Generic type substitution and type variable instantiation.

use std::collections::HashMap;

use rask_types::TypeDef;
use super::TypeChecker;
use rask_ast::ty::TypeExpr;

use rask_types::{FnParam, GenericArg, Type, TypeVarId};
use super::inference::TypeConstraint;

impl TypeChecker {
    /// Resolve the self type for an extend block, handling generic params.
    /// "SpscRingBuffer<T, N>" -> Type::Generic { base, args: [T, N] }
    /// "TimingStats" -> Type::Named(id)
    ///
    /// The header wins where it says anything: `extend Sequence<(K, V)>` makes
    /// `Self` a `Sequence<(K, V)>`, not the `Sequence<T>` the declaration spells.
    /// Rebuilding it from the declaration's own names gave `self` an element
    /// type of `T`, which no binding in such a block ever fills — so the copy
    /// dropped the record and `for (k, v) in self` fell through to the
    /// index-based path and walked a closure as if it were a Vec (#1046).
    pub(super) fn resolve_impl_self_type(&self, target_ty: &TypeExpr) -> Option<Type> {
        let base_name = target_ty.name()?;
        let Some(type_id) = self.types.get_type_id(&base_name) else {
            // `extend string` and `extend char` have no TypeId to find — a
            // primitive is its own `Type` variant, not an entry in the table.
            // This answered `None` for them, so `self` inside such a body was
            // never given a type and every `self.other()` call recorded its
            // receiver as the literal name `Self`. Dispatch then mangled
            // `Self_first_nul`, which nothing declares (#949).
            return super::resolve_type_expr(&TypeExpr::named(base_name), &self.types)
                .ok()
                .filter(|t| !matches!(t, Type::UnresolvedNamed(_) | Type::Error));
        };

        let declared = self.declared_type_params(type_id).len();
        let header_args = target_ty.args();
        if !header_args.is_empty() && header_args.len() == declared {
            let args = header_args
                .iter()
                .map(|arg| {
                    // The block's parameters are in scope (`header_type_params`),
                    // so a parameter stays symbolic even when it shares a name
                    // with a real type.
                    let ty = super::resolve_type_expr(arg, &self.types)
                        .unwrap_or_else(|_| Type::UnresolvedNamed(arg.to_string()));
                    GenericArg::Type(Box::new(ty))
                })
                .collect();
            return Some(Type::Generic { base: type_id, args });
        }

        Some(self.own_self_type(type_id))
    }

    /// `Self` inside a type's own body: the type over its own parameters,
    /// `Shape<N>` for `enum Shape<comptime N>`, plain `Named` for a type
    /// without any. Typed bare `Shape`, an instance had nothing to fill `N`
    /// from, and a payload `[i64; N]` reached lowering with no length (#2498).
    /// Built from the id, never the name: the name may be a program type's.
    pub(super) fn own_self_type(&self, type_id: rask_types::TypeId) -> Type {
        let params = self.types.get(type_id).map(|def| def.type_params().to_vec()).unwrap_or_default();
        if params.is_empty() {
            return Type::Named(type_id);
        }
        let args = params
            .into_iter()
            .map(|p| GenericArg::Type(Box::new(Type::UnresolvedNamed(p))))
            .collect();
        Type::Generic { base: type_id, args }
    }

    /// The inverse of `resolve_named`, for diagnostics: a `Named(TypeId)`
    /// prints as `<type#75>`, which tells the reader nothing. Errors that read
    /// well happen to be holding the unresolved-name form already; this puts a
    /// resolved type back into it so a message can name the struct or enum.
    pub(super) fn nameable(&self, ty: &Type) -> Type {
        match ty {
            Type::Named(id) => Type::UnresolvedNamed(self.types.type_name(*id)),
            other => other.clone(),
        }
    }

    /// The `Ordering` enum, resolved to its registered type where possible.
    ///
    /// Nine places built `UnresolvedNamed("Ordering")` by hand, and an
    /// unresolved name slips past checks that key on a real type: `Ordering`
    /// doesn't implement `Displayable`, so `println("{a.compare(b)}")` is an
    /// error — but only `string.compare` was caught, because its return type
    /// comes from a stub and resolves. `(1).compare(2)` sailed through and
    /// printed the raw tag natively against `Ordering.Less` on the interpreter.
    pub(super) fn ordering_type(&self) -> Type {
        self.resolve_named(&Type::UnresolvedNamed("Ordering".to_string()))
    }

    /// Declared type parameter names of an enum; empty for anything else.
    pub(super) fn enum_type_params(&self, id: rask_types::TypeId) -> Vec<String> {
        match self.types.get(id) {
            Some(TypeDef::Enum { type_params, .. }) => type_params.clone(),
            _ => Vec::new(),
        }
    }

    /// Declared type parameter names of a struct, an enum or a newtype; empty
    /// for anything that has none.
    pub(super) fn declared_type_params(&self, id: rask_types::TypeId) -> Vec<String> {
        self.types.get(id).map(|d| d.type_params().to_vec()).unwrap_or_default()
    }

    /// The type declares `method` and the method has no type parameters of
    /// its own. A method's signature lists the type's parameters too: `new`
    /// in `extend Bag<T>` carries `T`, and counting it as the method's let
    /// `Sack.new<string>()` drop the `<string>` it spells for the alias.
    pub(super) fn method_takes_no_type_params(&self, id: rask_types::TypeId, method: &str) -> bool {
        let methods = match self.types.get(id) {
            Some(TypeDef::Struct { methods, .. }) | Some(TypeDef::Enum { methods, .. }) => methods,
            _ => return false,
        };
        let receiver = self.declared_type_params(id);
        methods
            .iter()
            .find(|m| m.name == method)
            .is_some_and(|m| m.type_params.iter().all(|(n, _)| receiver.contains(n)))
    }

    pub(super) fn resolve_named(&self, ty: &Type) -> Type {
        match ty {
            // AT6: read the associated type off the conformance. A lookup —
            // if the base isn't concrete yet, or nothing answers, the
            // projection stays as written and the error names it.
            Type::Assoc { base, name } => {
                let base_ty = self.resolve_named(base);
                if let Some(id) = match &base_ty {
                    Type::Named(id) => Some(*id),
                    Type::Generic { base, .. } => Some(*base),
                    _ => None,
                } {
                    if let Some(bound) = self.types.assoc_binding_any(id, name) {
                        let bound = self.types.instantiate_assoc(&base_ty, bound);
                        return self.resolve_named(&bound);
                    }
                }
                Type::Assoc { base: Box::new(base_ty), name: name.clone() }
            }
            Type::UnresolvedNamed(name) => {
                if name == "Self" {
                    if let Some(self_ty) = &self.current_self_type {
                        return self_ty.clone();
                    }
                }
                // A parameter in scope is the parameter, whatever else shares
                // its name: `Holder<Output>`'s `self.v.clone()` dispatched to
                // `os.Output`'s clone (#1487).
                if self.types.is_type_param_in_scope(name) {
                    return ty.clone();
                }
                if let Some(type_id) = self.types.get_type_id(name) {
                    return Type::Named(type_id);
                }
                // Qualified type name: "pkg.Type" → look up "Type" then "pkg$Type"
                if let Some(dot) = name.find('.') {
                    let type_name = &name[dot + 1..];
                    if let Some(type_id) = self.types.get_type_id(type_name) {
                        return Type::Named(type_id);
                    }
                    let prefixed = format!("{}${}", &name[..dot], type_name);
                    if let Some(type_id) = self.types.get_type_id(&prefixed) {
                        return Type::Named(type_id);
                    }
                }
                ty.clone()
            }
            // The arguments are types too. Resolving only the base left
            // `Map<K2, string>` holding `UnresolvedNamed("K2")` for a declared
            // struct, and an unresolved name is treated as "fits anything" by
            // every check downstream — so `m.insert(1, "a")` on a
            // `Map<K2, string>` type-checked (#812). A name that genuinely
            // doesn't resolve, like the type parameter `T`, still doesn't, so
            // the leniency stays exactly where it's needed.
            Type::Heap(inner) => Type::Heap(Box::new(self.resolve_named(inner))),
            Type::UnresolvedGeneric { name, args } => {
                let args = self.resolve_named_args(args);
                match self.types.get_type_id(name) {
                    Some(type_id) => Type::Generic { base: type_id, args },
                    None => Type::UnresolvedGeneric { name: name.clone(), args },
                }
            }
            Type::Generic { base, args } => {
                Type::Generic { base: *base, args: self.resolve_named_args(args) }
            }
            _ => ty.clone(),
        }
    }

    /// `resolve_named` over each type argument, leaving const arguments alone.
    fn resolve_named_args(&self, args: &[GenericArg]) -> Vec<GenericArg> {
        args.iter()
            .map(|a| match a {
                GenericArg::Type(t) => GenericArg::Type(Box::new(self.resolve_named(t))),
            })
            .collect()
    }

    /// Replace type parameter names (UnresolvedNamed) with concrete types.
    /// The type of a call to a generic function or method whose inferred
    /// return is still the variable `ret` here: its body returns what an
    /// untyped helper's per-call copy returns, and those copies are checked
    /// after every body. Substituting the call's type arguments into a
    /// variable matches no name, so `outer<T>(v: T) { return wrap(v) }`
    /// handed `main` the bare `T` (#2876). The call gets a variable of its
    /// own instead, filled in once `ret` settles.
    ///
    /// Not inside the callee's own body: there `ret` is the return being
    /// inferred, and a recursive call shares it.
    pub(super) fn open_generic_return(&mut self, ret: Type, subst: &HashMap<&str, Type>, span: rask_ast::Span) -> Type {
        let own_return = self.current_return_type.as_ref().map(|r| self.ctx.apply(r));
        if own_return.as_ref() == Some(&ret) {
            return ret;
        }
        let result = self.ctx.fresh_var();
        self.ctx.add_constraint(super::inference::TypeConstraint::GenericReturn {
            ret,
            args: subst.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(),
            result: result.clone(),
            span,
        });
        result
    }

    pub fn substitute_type_params(ty: &Type, subst: &HashMap<&str, Type>) -> Type {
        match ty {
            Type::UnresolvedNamed(name) => {
                if let Some(replacement) = subst.get(name.as_str()) {
                    return replacement.clone();
                }
                ty.clone()
            }
            // AT3/AT6: substituting `T` in `T.Out` gives `Meters.Out`, which
            // `resolve_named` then reads off Meters' conformance.
            Type::Assoc { base, name } => Type::Assoc {
                base: Box::new(Self::substitute_type_params(base, subst)),
                name: name.clone(),
            },
            Type::Result { ok, err } if **err == Type::None => {
                Type::option(Self::substitute_type_params(ok, subst))
            }
            Type::Result { ok, err } => Type::Result {
                ok: Box::new(Self::substitute_type_params(ok, subst)),
                err: Box::new(Self::substitute_type_params(err, subst)),
            },
            Type::Array { elem, len } => Type::Array {
                elem: Box::new(Self::substitute_type_params(elem, subst)),
                len: len.map(|t| Self::substitute_type_params(t, subst)),
            },
            Type::SimdVector { elem, lanes: len } => Type::SimdVector {
                elem: Box::new(Self::substitute_type_params(elem, subst)),
                lanes: len.map(|t| Self::substitute_type_params(t, subst)),
            },
            // Every other compound type recursed; pointers didn't, so a method
            // returning `*T` — `Vec<T>.as_ptr()` — kept a literal `T` here. The
            // freshening pass right after this then turned that surviving `T`
            // into a variable tied to nothing, and `let p = v.as_ptr()` came
            // back "type is still open here" (#696).
            Type::RawPtr(inner) => {
                Type::RawPtr(Box::new(Self::substitute_type_params(inner, subst)))
            }
            Type::ArrayView(inner) => {
                Type::ArrayView(Box::new(Self::substitute_type_params(inner, subst)))
            }
            t @ Type::InterfaceObject { .. } => t.map_interface_args(|a| Self::substitute_type_params(a, subst)),
            Type::Tuple(elems) => {
                Type::Tuple(elems.iter().map(|e| Self::substitute_type_params(e, subst)).collect())
            }
            // A union error side kept its `T` too: `pick<T>` returning
            // `string or (GrowError<T> | Aa)` gave every call site a literal
            // `GrowError<T>`, and a `Full(x)` arm bound `x` as a placeholder
            // word instead of the caller's `f64`.
            //
            // Substituting can make two members one: `Mm | T` at `T = Mm` is
            // `Mm`, and a match covering `Mm` covers it. The order is left
            // alone; MIR lays every union out in canonical order.
            Type::Union(members) => {
                let mut out: Vec<Type> = Vec::with_capacity(members.len());
                for m in members {
                    let m = Self::substitute_type_params(m, subst);
                    if !out.contains(&m) {
                        out.push(m);
                    }
                }
                if out.len() == 1 { out.pop().unwrap() } else { Type::Union(out) }
            }
            Type::Fn { params, ret } => Type::Fn {
                params: params.iter().map(|p| p.map(|p| Self::substitute_type_params(p, subst))).collect(),
                ret: Box::new(Self::substitute_type_params(ret, subst)),
            },
            Type::Generic { base, args } => Type::Generic {
                base: *base,
                args: args.iter().map(|a| match a {
                    GenericArg::Type(t) => GenericArg::Type(Box::new(Self::substitute_type_params(t, subst))),
                }).collect(),
            },
            Type::Heap(inner) => Type::Heap(Box::new(Self::substitute_type_params(inner, subst))),
            Type::UnresolvedGeneric { name, args } => {
                // Check if whole name is a type param
                if let Some(replacement) = subst.get(name.as_str()) {
                    return replacement.clone();
                }
                Type::UnresolvedGeneric {
                    name: name.clone(),
                    args: args.iter().map(|a| match a {
                        GenericArg::Type(t) => GenericArg::Type(Box::new(Self::substitute_type_params(t, subst))),
                    }).collect(),
                }
            }
            _ => ty.clone(),
        }
    }

    /// Rebuild `ty` with every projection `f` answers for replaced.
    pub(super) fn map_projections(ty: &Type, f: &mut dyn FnMut(&Type, &str) -> Option<Type>) -> Type {
        let mut arg = |a: &GenericArg, f: &mut dyn FnMut(&Type, &str) -> Option<Type>| match a {
            GenericArg::Type(t) => GenericArg::Type(Box::new(Self::map_projections(t, f))),
        };
        match ty {
            Type::Assoc { base, name } => match f(base, name) {
                Some(t) => t,
                None => Type::Assoc { base: Box::new(Self::map_projections(base, f)), name: name.clone() },
            },
            Type::Result { ok, err } => Type::Result {
                ok: Box::new(Self::map_projections(ok, f)),
                err: Box::new(Self::map_projections(err, f)),
            },
            Type::RawPtr(inner) => Type::RawPtr(Box::new(Self::map_projections(inner, f))),
            Type::ArrayView(inner) => Type::ArrayView(Box::new(Self::map_projections(inner, f))),
            t @ Type::InterfaceObject { .. } => t.map_interface_args(|a| Self::map_projections(a, f)),
            Type::Array { elem, len } => Type::Array { elem: Box::new(Self::map_projections(elem, f)), len: len.map(|t| Self::map_projections(t, f)), },
            Type::SimdVector { elem, lanes } => Type::SimdVector { elem: Box::new(Self::map_projections(elem, f)), lanes: lanes.map(|t| Self::map_projections(t, f)) },
            Type::Tuple(elems) => Type::Tuple(elems.iter().map(|e| Self::map_projections(e, f)).collect()),
            Type::Union(elems) => Type::Union(elems.iter().map(|e| Self::map_projections(e, f)).collect()),
            Type::Fn { params, ret } => Type::Fn {
                params: params.iter().map(|p| FnParam { mode: p.mode, ty: Self::map_projections(&p.ty, f) }).collect(),
                ret: Box::new(Self::map_projections(ret, f)),
            },
            Type::Generic { base, args } => Type::Generic {
                base: *base,
                args: args.iter().map(|a| arg(a, f)).collect(),
            },
            Type::Heap(inner) => Type::Heap(Box::new(Self::map_projections(inner, f))),
            Type::UnresolvedGeneric { name, args } => Type::UnresolvedGeneric {
                name: name.clone(),
                args: args.iter().map(|a| arg(a, f)).collect(),
            },
            _ => ty.clone(),
        }
    }

    /// AT8: a generic callee's `T.Out` means `Out` of the conformance `T`'s
    /// bound names. Read once `T` is known, through that bound: a `Meters`
    /// carrying both `Mul<f64>` and `Mul<Meters>` has two `Out`s, and only the
    /// bound says which one `doubled<T: Mul<f64>>` returns (#1330).
    ///
    /// Each projection on a bounded parameter becomes a fresh variable here,
    /// while the parameter is still spelled by name, and a `Projection`
    /// constraint fills it in.
    pub(super) fn project_through_bounds(
        &mut self,
        ty: &Type,
        bounds: &HashMap<String, Vec<TypeExpr>>,
        pairs: &[(String, Type)],
        span: rask_ast::Span,
    ) -> Type {
        let mut pending = Vec::new();
        let out = Self::map_projections(ty, &mut |base, assoc| {
            let Type::UnresolvedNamed(param) = base else { return None };
            let (_, fresh_base) = pairs.iter().find(|(p, _)| p == param)?;
            let bound = self.types.projection_bound(bounds.get(param)?, assoc)?.clone();
            let result = self.ctx.fresh_var();
            pending.push(TypeConstraint::Projection {
                base: fresh_base.clone(),
                bound,
                args: pairs.to_vec(),
                assoc: assoc.to_string(),
                result: result.clone(),
                span,
            });
            Some(result)
        });
        for c in pending {
            self.ctx.add_constraint(c);
        }
        out
    }

    /// A generic function named as a value rather than called: `v.map(keep)`,
    /// `let f = keep`. That use is an instantiation of its own, so it gets a
    /// fresh variable per type parameter, recorded under the name's node the
    /// way a call records them under the call. Monomorphization makes that
    /// copy, and the interpreter gives the function value those types.
    ///
    /// Left as the bare signature, `keep` passed to `map` had a parameter
    /// spelled `T` that nothing ever bound: native had no copy to point at, and
    /// the interpreter ran the body not knowing what `T` was.
    pub(super) fn instantiate_fn_value(
        &mut self,
        node: rask_ast::NodeId,
        sym: rask_resolve::SymbolId,
        ty: Type,
        span: rask_ast::Span,
    ) -> Type {
        let Some(params) = self.fn_type_params.get(&sym).cloned() else { return ty };
        if params.is_empty() || !matches!(ty, Type::Fn { .. }) {
            return ty;
        }
        let bounds = self.fn_type_param_bounds.get(&sym).cloned();
        let pairs: Vec<(String, Type)> = params
            .into_iter()
            .map(|name| (name, self.ctx.fresh_var()))
            .collect();
        if let Some(bounds) = &bounds {
            self.note_bound_obligations(&pairs, bounds, span);
        }
        self.pending_call_type_args.push((node, pairs.clone()));
        let subst: HashMap<&str, Type> = pairs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        Self::substitute_type_params(&self.ctx.apply(&ty), &subst)
    }

    /// #314: each type argument in `pairs` has to satisfy its parameter's
    /// bounds, read with the whole of `pairs` substituted in.
    pub(super) fn note_bound_obligations<'b>(
        &mut self,
        pairs: &[(String, Type)],
        bounds: impl IntoIterator<Item = (&'b String, &'b Vec<TypeExpr>)>,
        span: rask_ast::Span,
    ) {
        self.note_bounds(pairs, bounds, None, span);
    }

    fn note_bounds<'b>(
        &mut self,
        pairs: &[(String, Type)],
        bounds: impl IntoIterator<Item = (&'b String, &'b Vec<TypeExpr>)>,
        on_type: Option<String>,
        span: rask_ast::Span,
    ) {
        for (name, param_bounds) in bounds {
            let Some((_, ty)) = pairs.iter().find(|(p, _)| p == name) else { continue };
            if param_bounds.is_empty() {
                continue;
            }
            self.pending_bound_checks.push(super::validate::BoundObligation {
                ty: ty.clone(),
                bounds: param_bounds.clone(),
                args: pairs.to_vec(),
                on_type: on_type.clone(),
                span,
                scope: self.types.type_param_scope.clone(),
                param_bounds: self.scope_param_bounds(),
                in_type_decl: false,
                within: None,
                inherited_by: None,
            });
        }
    }

    /// A struct or enum's bounds on its parameters hold for every type it's
    /// instantiated with — `struct Holder<T: Named>` means no `Holder<i64>`
    /// (#1462). Walks `ty` so a bounded type nested in another counts too.
    /// A type written in a declaration's field or payload meets the bounds
    /// its own type declares, read against the declaration's parameters:
    /// `struct Cache<K> { m: Map<K, i64> }` needs `K: Hashable` written, as
    /// a generic body does. Checked once here, so no instance of `Cache` has
    /// to be (type.generics/G1).
    pub(super) fn note_declared_type_bounds(
        &mut self,
        ty: &Type,
        span: rask_ast::Span,
        own: &[(String, Vec<TypeExpr>)],
    ) {
        let from = self.pending_bound_checks.len();
        self.note_type_bounds(ty, span);
        for ob in &mut self.pending_bound_checks[from..] {
            ob.in_type_decl = true;
            for (p, b) in own {
                ob.param_bounds.entry(p.clone()).or_default().extend(b.iter().cloned());
            }
        }
    }

    /// The type parameters in scope here, each with the bounds it was
    /// declared with.
    fn scope_param_bounds(&self) -> HashMap<String, Vec<TypeExpr>> {
        self.types
            .type_params_in_scope()
            .into_iter()
            .map(|p| {
                let declared = self.current_type_param_bounds.get(&p).cloned().unwrap_or_default();
                (p, declared)
            })
            .collect()
    }

    /// An inferred binding's type meets the bounds its types declare, as a
    /// written one does: `mut m = Map.new()` in a `func fill<K>` holding `K`
    /// keys needs `K: Hashable` as much as `let m: Map<K, i64>` does. Made
    /// by the expression at `within`; a bound it already failed isn't
    /// reported twice. Read once inference is done, since `Map.new()`'s
    /// arguments are only known from the inserts that follow.
    pub(super) fn note_inferred_type_bounds(&mut self, ty: &Type, span: rask_ast::Span, within: rask_ast::Span) {
        let ty = match &self.current_self_type {
            Some(self_ty) => crate::substitute_type(ty, &HashMap::from([("Self".to_string(), self_ty.clone())])),
            None => ty.clone(),
        };
        self.pending_inferred_bounds.push(super::validate::InferredBinding {
            ty,
            span,
            within,
            scope: self.types.type_param_scope.clone(),
            param_bounds: self.scope_param_bounds(),
        });
    }

    pub(super) fn note_type_bounds(&mut self, ty: &Type, span: rask_ast::Span) {
        // `Set<Self>` in a method is a set of the receiver type: in
        // `extend Wrap<T>` that's `Wrap<T>`, whose hash needs `T: Hashable`.
        // A written annotation reaches here with `Self` still a name, and the
        // bound check runs after the block, when nothing says what it meant.
        if let Some(self_ty) = &self.current_self_type {
            if ty.contains(&|t: &Type| matches!(t, Type::UnresolvedNamed(n) if n == "Self")) {
                let map = HashMap::from([("Self".to_string(), self_ty.clone())]);
                let ty = crate::substitute_type(ty, &map);
                return self.note_type_bounds(&ty, span);
            }
        }
        let walk_args = |this: &mut Self, args: &[GenericArg]| {
            for a in args {
                if let GenericArg::Type(t) = a {
                    this.note_type_bounds(t, span);
                }
            }
        };
        match ty {
            Type::Generic { base, args } => {
                let bounds = self.types.param_bounds(*base).to_vec();
                if !bounds.is_empty() {
                    let pairs: Vec<(String, Type)> = bounds
                        .iter()
                        .zip(args.iter())
                        .filter_map(|((name, _), a)| match a {
                            GenericArg::Type(t) => Some((name.clone(), (**t).clone())),
                        })
                        .collect();
                    let owner = self.types.type_name(*base);
                    self.note_bounds(&pairs, bounds.iter().map(|(n, b)| (n, b)), Some(owner), span);
                }
                walk_args(self, args);
            }
            Type::Heap(inner) => self.note_type_bounds(inner, span),
            Type::UnresolvedGeneric { args, .. } => walk_args(self, args),
            Type::Result { ok, err } => {
                self.note_type_bounds(ok, span);
                self.note_type_bounds(err, span);
            }
            Type::Array { elem, .. } => self.note_type_bounds(elem, span),
            Type::Tuple(elems) | Type::Union(elems) => {
                for e in elems {
                    self.note_type_bounds(e, span);
                }
            }
            _ => {}
        }
    }

    /// Build a substitution map from type param names to concrete types from generic args.
    pub(super) fn build_type_param_subst<'a>(
        type_params: &'a [String],
        args: &[GenericArg],
    ) -> HashMap<&'a str, Type> {
        let mut subst = HashMap::new();
        for (param, arg) in type_params.iter().zip(args.iter()) {
            if let GenericArg::Type(ty) = arg {
                subst.insert(param.as_str(), *ty.clone());
            }
        }
        subst
    }

    /// What an extend header's target arguments bind to, given the receiver's
    /// actual arguments.
    ///
    /// `extend Sequence<(K, V)>` on a `Sequence<(i64, string)>` binds `K` to
    /// `i64` and `V` to `string` — the pattern is matched against the argument
    /// member-wise, so a parameter nested in a tuple gets the matching half
    /// rather than the whole thing. A pattern that is just a name is the
    /// ordinary case and binds exactly as `build_type_param_subst` does.
    ///
    /// A header that doesn't fit what arrived binds nothing, which leaves the
    /// names unbound rather than bound to the wrong type.
    pub(super) fn build_owner_pattern_subst(
        &self,
        patterns: &[TypeExpr],
        params: &[String],
        args: &[GenericArg],
    ) -> HashMap<String, Type> {
        bind_header_patterns(&self.types, patterns, params, args).unwrap_or_default()
    }

    /// Replace a signature's *own* type parameters with fresh inference vars.
    ///
    /// `build_type_param_subst` only knows the receiving type's parameters. A
    /// method can declare more — `Vec<T>.map(self, f: func(T) -> U) -> Vec<U>`
    /// has a `U` that belongs to the call, not the Vec. Left literal it came
    /// out as the element type of the result, and `doubled[0] == 2` reported
    /// "no method `eq` found for type `U`" (#327).
    ///
    /// PC3: a single uppercase name is always a type parameter. `seen` is
    /// shared across the whole signature so every `U` in it is the same var.
    pub(super) fn freshen_free_type_params(
        &mut self,
        ty: &Type,
        seen: &mut HashMap<String, Type>,
    ) -> Type {
        fn is_param(name: &str) -> bool {
            let mut chars = name.chars();
            matches!((chars.next(), chars.next()), (Some(c), None) if c.is_ascii_uppercase())
        }
        match ty {
            // A parameter the enclosing function, type or extend block already
            // binds keeps its name. Freshening it would hand this call a
            // variable the caller's type argument never reaches, and the chain
            // after it would have no receiver type at all.
            Type::UnresolvedNamed(name) if self.types.is_declared_type_param(name) => {
                ty.clone()
            }
            Type::UnresolvedNamed(name) if is_param(name) => seen
                .entry(name.clone())
                .or_insert_with(|| self.ctx.fresh_var())
                .clone(),
            Type::Result { ok, err } => Type::Result {
                ok: Box::new(self.freshen_free_type_params(ok, seen)),
                err: Box::new(self.freshen_free_type_params(err, seen)),
            },
            Type::Fn { params, ret } => Type::Fn {
                params: params.iter().map(|p| p.map(|p| self.freshen_free_type_params(p, seen))).collect(),
                ret: Box::new(self.freshen_free_type_params(ret, seen)),
            },
            Type::Tuple(elems) => Type::Tuple(
                elems.iter().map(|e| self.freshen_free_type_params(e, seen)).collect(),
            ),
            Type::Union(variants) => Type::Union(
                variants.iter().map(|v| self.freshen_free_type_params(v, seen)).collect(),
            ),
            Type::Array { elem, len } => Type::Array {
                elem: Box::new(self.freshen_free_type_params(elem, seen)),
                len: len.map(|t| self.freshen_free_type_params(t, seen)),
            },
            Type::SimdVector { elem, lanes: len } => Type::SimdVector {
                elem: Box::new(self.freshen_free_type_params(elem, seen)),
                lanes: len.map(|t| self.freshen_free_type_params(t, seen)),
            },
            Type::RawPtr(inner) => Type::RawPtr(Box::new(self.freshen_free_type_params(inner, seen))),
            Type::ArrayView(inner) => Type::ArrayView(Box::new(self.freshen_free_type_params(inner, seen))),
            t @ Type::InterfaceObject { .. } => t.map_interface_args(|a| self.freshen_free_type_params(a, seen)),
            Type::Heap(inner) => Type::Heap(Box::new(self.freshen_free_type_params(inner, seen))),
            Type::UnresolvedGeneric { name, args } => Type::UnresolvedGeneric {
                name: name.clone(),
                args: args.iter().map(|a| self.freshen_generic_arg(a, seen)).collect(),
            },
            Type::Generic { base, args } => Type::Generic {
                base: *base,
                args: args.iter().map(|a| self.freshen_generic_arg(a, seen)).collect(),
            },
            other => other.clone(),
        }
    }

    fn freshen_generic_arg(
        &mut self,
        arg: &GenericArg,
        seen: &mut HashMap<String, Type>,
    ) -> GenericArg {
        match arg {
            GenericArg::Type(t) => {
                GenericArg::Type(Box::new(self.freshen_free_type_params(t, seen)))
            }
        }
    }

    pub(super) fn instantiate_type_vars(&mut self, types: &[Type]) -> Vec<Type> {
        let mut subst: HashMap<TypeVarId, Type> = HashMap::new();
        for ty in types {
            self.collect_type_vars(ty, &mut subst);
        }
        types
            .iter()
            .map(|ty| self.apply_type_var_substitution(ty, &subst))
            .collect()
    }

    pub(super) fn collect_type_vars(&mut self, ty: &Type, subst: &mut HashMap<TypeVarId, Type>) {
        match ty {
            Type::Var(id) => {
                subst.entry(*id).or_insert_with(|| self.ctx.fresh_var());
            }
            Type::Tuple(elems) => {
                for e in elems {
                    self.collect_type_vars(e, subst);
                }
            }
            Type::Array { elem, .. } => {
                self.collect_type_vars(elem, subst);
            }
            Type::Result { ok, err } => {
                self.collect_type_vars(ok, subst);
                self.collect_type_vars(err, subst);
            }
            Type::Generic { args, .. } => {
                for a in args {
                    self.collect_type_vars_generic_arg(a, subst);
                }
            }
            Type::Fn { params, ret } => {
                for p in params.iter().map(|p| &p.ty) {
                    self.collect_type_vars(p, subst);
                }
                self.collect_type_vars(ret, subst);
            }
            _ => {}
        }
    }

    pub(super) fn collect_type_vars_generic_arg(&mut self, arg: &GenericArg, subst: &mut HashMap<TypeVarId, Type>) {
        match arg {
            GenericArg::Type(ty) => self.collect_type_vars(ty, subst),
        }
    }

    pub(super) fn apply_type_var_substitution(
        &self,
        ty: &Type,
        substitution: &HashMap<TypeVarId, Type>,
    ) -> Type {
        match ty {
            Type::Var(id) => substitution.get(id).cloned().unwrap_or_else(|| ty.clone()),
            Type::Tuple(elems) => Type::Tuple(
                elems
                    .iter()
                    .map(|e| self.apply_type_var_substitution(e, substitution))
                    .collect(),
            ),
            Type::Array { elem, len } => Type::Array {
                elem: Box::new(self.apply_type_var_substitution(elem, substitution)),
                len: len.map(|t| self.apply_type_var_substitution(t, substitution)),
            },
            Type::SimdVector { elem, lanes: len } => Type::SimdVector {
                elem: Box::new(self.apply_type_var_substitution(elem, substitution)),
                lanes: len.map(|t| self.apply_type_var_substitution(t, substitution)),
            },
            Type::Result { ok, err } if **err == Type::None => {
                Type::option(self.apply_type_var_substitution(ok, substitution))
            }
            Type::Result { ok, err } => Type::Result {
                ok: Box::new(self.apply_type_var_substitution(ok, substitution)),
                err: Box::new(self.apply_type_var_substitution(err, substitution)),
            },
            Type::Generic { base, args } => Type::Generic {
                base: *base,
                args: args
                    .iter()
                    .map(|a| self.apply_type_var_substitution_generic_arg(a, substitution))
                    .collect(),
            },
            Type::Fn { params, ret } => Type::Fn {
                params: params
                    .iter()
                    .map(|p| p.map(|p| self.apply_type_var_substitution(p, substitution)))
                    .collect(),
                ret: Box::new(self.apply_type_var_substitution(ret, substitution)),
            },
            _ => ty.clone(),
        }
    }

    pub(super) fn apply_type_var_substitution_generic_arg(
        &self,
        arg: &GenericArg,
        substitution: &HashMap<TypeVarId, Type>,
    ) -> GenericArg {
        match arg {
            GenericArg::Type(ty) => {
                GenericArg::Type(Box::new(self.apply_type_var_substitution(ty, substitution)))
            }
        }
    }
}

/// The parameter names an extend header's target argument introduces:
/// `["K", "V"]` for `(K, V)`, `["T"]` for `T`, `["U"]` for `Sequence<U>`, and
/// nothing for a concrete spelling like `i64`.
pub(super) fn pattern_names(pattern: &TypeExpr, params: &[String]) -> Vec<String> {
    match pattern {
        TypeExpr::Tuple(parts) => parts.iter().flat_map(|p| pattern_names(p, params)).collect(),
        TypeExpr::Named { args, .. } if !args.is_empty() => {
            args.iter().flat_map(|p| pattern_names(p, params)).collect()
        }
        _ => match pattern.bare_name() {
            Some(n) if params.iter().any(|p| p == n) => vec![n.to_string()],
            _ => Vec::new(),
        },
    }
}

/// The words in a header pattern that could be names it binds: `Wrap<U>`
/// gives `U`, `(K, V)` gives `K` and `V`, `T?` and `[T; 2]` give `T`. A
/// concrete word (`i64`) comes out too; callers keep the block's parameters.
/// Each word once: `Two<T, T>` names one parameter.
pub fn header_pattern_names(pattern: &TypeExpr, out: &mut Vec<String>) {
    match pattern {
        TypeExpr::Tuple(parts) => parts.iter().for_each(|p| header_pattern_names(p, out)),
        TypeExpr::Named { args, .. } if !args.is_empty() => args.iter().for_each(|p| header_pattern_names(p, out)),
        TypeExpr::Optional(inner) | TypeExpr::Array { elem: inner, .. } => header_pattern_names(inner, out),
        TypeExpr::Result { ok, err } => {
            header_pattern_names(ok, out);
            header_pattern_names(err, out);
        }
        _ => {
            let word = pattern.to_string();
            if !out.contains(&word) {
                out.push(word);
            }
        }
    }
}

/// What a header's parameters stand for in one instance: the patterns
/// (`Vec<T>`, `T?`, `(K, V)`) matched against the instance's type arguments,
/// with `params` the words that are parameters. `None` when the header
/// doesn't fit, so a name is never left bound to the wrong thing; a concrete
/// part (`i64` in `Pair<i64, T>`) has to be the argument.
///
/// The one matcher. The checker, monomorphization and the interpreter all
/// bind a method's receiver through `TypeTable::match_header`, so the
/// backends agree on what a header's names stand for. Monomorphization used
/// to have a matcher of its own that read `T?` as a type named `T?`, so a
/// method in `extend Box2<T?>` got `T` = `i64?` and its body's types
/// disagreed with the caller's (#2576).
pub fn bind_header_patterns(
    types: &super::TypeTable,
    patterns: &[TypeExpr],
    params: &[String],
    args: &[GenericArg],
) -> Option<HashMap<String, Type>> {
    let (fit, binds) = types.match_header(patterns, &|n: &str| params.iter().any(|p| p == n), args);
    (fit != super::Fit::No).then_some(binds)
}
