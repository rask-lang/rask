// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Validation for `T or E` type formation (ER3, ER4).

use rask_ast::Span;

use super::errors::TypeError;
use rask_types::{MethodSig, SelfParam, TypeDef};
use super::TypeChecker;
use super::check_expr::PendingBoxing;

use rask_types::Type;

/// ER3a: "after substitution, `left` and `right` must still be different types."
/// `left`/`right` carry the fresh vars standing in for the call's type args;
/// `param`/`other` are the source spellings, for the message.
pub(super) struct DisjointObligation {
    pub callee: String,
    pub param: String,
    pub left: Type,
    pub right: Type,
    pub other: Type,
    pub span: Span,
}

/// A type argument that has to satisfy its parameter's bounds (#314).
///
/// `args` pairs every type parameter of the same instantiation with what stands
/// in for it, because a bound can name a sibling or the parameter itself:
/// `T: Mul<T>` at a call where `T` is `Meters` asks for `Mul<Meters>` (#1463).
pub(super) struct BoundObligation {
    pub ty: Type,
    pub bounds: Vec<rask_ast::ty::TypeExpr>,
    pub args: Vec<(String, Type)>,
    /// The bound is this type's, met by building or naming a value of it,
    /// not a callee's.
    pub on_type: Option<String>,
    pub span: Span,
    /// The type parameters in scope where the obligation arose. It's checked
    /// after every declaration, when that scope has closed.
    pub scope: Vec<super::type_table::ScopedTypeParam>,
    /// The bounds those parameters were declared with, for an obligation that
    /// lands on one of them.
    pub param_bounds: std::collections::HashMap<String, Vec<rask_ast::ty::TypeExpr>>,
    /// The parameters are a struct's or enum's, whose bounds can only be
    /// written inline (`struct Cache<K: Hashable>`), not in a `where`.
    pub in_type_decl: bool,
    /// An inferred binding's type, made by the expression at this span. A
    /// bound that already failed inside it is the same mistake, reported
    /// where it was made: `let m = v.to_map()` on float keys fails
    /// `to_map`'s `where K: Hashable`, and the binding's `Map<f64, i64>`
    /// would say so again.
    pub within: Option<Span>,
    /// The bound is an interface this newtype's `implements` clause lists,
    /// asked of the type it wraps (type.aliases/T11).
    pub inherited_by: Option<String>,
}

/// A binding whose type was inferred, checked against the bounds its types
/// declare once inference has settled it (`note_inferred_type_bounds`).
pub(super) struct InferredBinding {
    pub ty: Type,
    pub span: Span,
    pub within: Span,
    pub scope: Vec<super::type_table::ScopedTypeParam>,
    pub param_bounds: std::collections::HashMap<String, Vec<rask_ast::ty::TypeExpr>>,
}

/// Why a type that names type parameters misses a bound.
enum Culprit {
    /// This parameter's declared bounds don't give it the interface.
    Param(String),
    /// This type, with no parameter to blame, doesn't implement it.
    Type(Type),
}

/// Gather every `T or E` node in a type as an `(ok, err)` pair.
fn collect_result_nodes<'a>(ty: &'a Type, out: &mut Vec<(&'a Type, &'a Type)>) {
    match ty {
        Type::Result { ok, err } => {
            out.push((ok, err));
            collect_result_nodes(ok, out);
            collect_result_nodes(err, out);
        }
        Type::RawPtr(inner) => collect_result_nodes(inner, out),
        Type::ArrayView(inner) => collect_result_nodes(inner, out),
        Type::Array { elem, .. } | Type::SimdVector { elem, .. } => collect_result_nodes(elem, out),
        Type::Tuple(elems) | Type::Union(elems) => {
            for e in elems {
                collect_result_nodes(e, out);
            }
        }
        Type::Fn { params, ret } => {
            for p in params.iter().map(|p| &p.ty) {
                collect_result_nodes(p, out);
            }
            collect_result_nodes(ret, out);
        }
        Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => {
            for a in args {
                if let rask_types::GenericArg::Type(inner) = a {
                    collect_result_nodes(inner, out);
                }
            }
        }
        Type::Heap(inner) => collect_result_nodes(inner, out),
        _ => {}
    }
}

impl TypeChecker {
    /// Walk `ty` and validate every `Result { ok, err }` node against ER3, ER4,
    /// and the duplicate-variant rule (U5 from union-types.md).
    ///
    /// ER3: T ≠ E (disjointness).
    /// ER4: E (or each component of a union E) implements `Error`.
    /// U5:  flattening the nested `or` tree must not yield a repeated variant
    ///      (e.g. `(T or E) or E`). `none` is exempt — repeated `none` layers
    ///      are nested optionals, which stay distinct (type.optionals/OPT28).
    ///
    /// Unresolved components (`Var`, `Error`) are skipped to avoid false positives
    /// during inference.
    pub(super) fn validate_result_types_in(&mut self, ty: &Type, span: Span) {
        let mut errs = Vec::new();
        collect_result_errors(ty, span, self, &mut errs);
        self.errors.extend(errs);
    }

    /// #314: verify each generic call's type argument satisfies the interface
    /// bounds declared on the callee. Runs after constraint solving so the
    /// type-arg vars are resolved. Type args that are still generic (a bound
    /// param forwarded to another generic call) or unresolved are skipped —
    /// they're checked at the outermost concrete call site.
    /// ST1: a staged block's working copy is a clone, so the payload must
    /// clone. A type parameter does through its bounds, a type built from
    /// them through its parts; one still unsolved says nothing.
    pub(super) fn validate_pending_staged(&mut self) {
        let cloneable = rask_ast::ty::TypeExpr::named("Cloneable");
        for st in std::mem::take(&mut self.pending_staged) {
            let payload = self.resolve_named(&self.ctx.apply(&st.payload));
            if matches!(payload, Type::Error) || self.param_culprit(&payload, &cloneable, &st.bounds).is_none() {
                continue;
            }
            self.errors.push(TypeError::StagedNotCloneable {
                payload: self.types.display_type(&payload),
                name: st.name,
                span: st.span,
            });
        }
    }

    pub(super) fn validate_pending_bound_checks(&mut self) {
        for b in std::mem::take(&mut self.pending_inferred_bounds) {
            let ty = self.resolve_named(&self.ctx.apply(&b.ty));
            let from = self.pending_bound_checks.len();
            self.note_type_bounds(&ty, b.span);
            for ob in &mut self.pending_bound_checks[from..] {
                ob.scope = b.scope.clone();
                ob.param_bounds = b.param_bounds.clone();
                ob.within = Some(b.within);
            }
        }
        let pending = std::mem::take(&mut self.pending_bound_checks);
        // Dedup identical (type, interface, span) reports.
        let mut reported: Vec<(String, String, Span)> = Vec::new();
        for mut ob in pending {
            // The obligation's own scope back: `Inl<Output>`'s `Output` is the
            // parameter there, not the stdlib's `os.Output` (#1813).
            let outer = self.types.isolate_type_params();
            self.types.restore_type_params(std::mem::take(&mut ob.scope));
            self.check_bound_obligation(ob, &mut reported);
            self.types.restore_type_params(outer);
        }
    }

    /// Boxings into `any I` made while the value's type was open, asked
    /// again now that inference is done.
    pub(super) fn validate_pending_boxings(&mut self) {
        for pb in std::mem::take(&mut self.pending_boxings) {
            let PendingBoxing { source, interface_name, decl, args, scope_bounds, span } = pb;
            let found = self.resolve_named(&self.ctx.apply(&source));
            let args: Vec<Type> = args.iter().map(|a| self.ctx.apply(a)).collect();
            if found.has_unsolved_var() {
                // Inference has had its say. A value nothing settled (`let s:
                // any Shout = Opt.Nothing`) where the interface's methods come
                // from per-instance blocks has no one body to box (#2568).
                let required: Vec<String> = crate::interfaces::InterfaceChecker::new(&self.types)
                    .interface_object_methods(&interface_name, decl)
                    .into_iter()
                    .map(|m| m.name)
                    .collect();
                let used_as = format!("`any {interface_name}`'s methods have a body");
                self.report_unsettled_instance(&found, &required, used_as, span);
                continue;
            }
            if matches!(found, Type::Error) {
                continue;
            }
            let bounds = match &found {
                Type::UnresolvedNamed(p) => scope_bounds.get(p).cloned(),
                _ => None,
            };
            if !self.boxes_as_bounded(&found, bounds, &interface_name, decl, &args) {
                let err = self.not_boxable(&found, &interface_name, &args, span);
                self.errors.push(err);
            }
        }
    }

    fn check_bound_obligation(&mut self, ob: BoundObligation, reported: &mut Vec<(String, String, Span)>) {
        let BoundObligation { ty: var, bounds, args, on_type, span, scope: _, param_bounds, in_type_decl, within, inherited_by } = ob;
        if let Some(w) = within {
            let inside = |at: &Span| at.file_id == w.file_id && w.start <= at.start && at.end <= w.end;
            if self.errors.iter().any(|e| match e {
                TypeError::InterfaceNotSatisfied { span, .. }
                | TypeError::UnhashableKey { span, .. }
                | TypeError::EqCancelled { span, .. } => inside(span),
                _ => false,
            }) {
                return;
            }
        }
        // Resolve `UnresolvedNamed("Foo")` to `Named(id)` so `check_satisfies`
        // can find the type's methods (an unresolved name reports none).
        let ty = self.resolve_named(&self.ctx.apply(&var));
        // A type parameter of the body the obligation arose in is one fixed,
        // unknown type: it meets a bound only through the bounds it was
        // declared with. `func g<T>(a: Bx<T>, b: Bx<T>) { a == b }` reaches
        // `Bx`'s `eq`, which needs `T: Equal`, and nothing says `T` has it.
        // Skipped, every instance compiled, and `g` at `Bx<f64>.hash` failed
        // in codegen or compared two closures.
        if let Type::UnresolvedNamed(name) = &ty {
            if let Some(declared) = param_bounds.get(name) {
                self.check_param_meets(name, declared, &bounds, &args, in_type_decl, span, reported);
                return;
            }
        }
        // A type built from them meets a bound the way its parts do:
        // `(K, i64)` and `Wrap<K>` are Hashable exactly when `K` is. Read
        // as concrete, a tuple holding `K` was never Hashable (a `K:
        // Hashable` body was refused its own key) and `Wrap<K>`'s derived
        // `hash` always was (an unbounded body hashed an `f64`).
        let names_param = |t: &Type| t.contains(&|l| matches!(l, Type::UnresolvedNamed(n) if param_bounds.contains_key(n)));
        if names_param(&ty) {
            for bound in &bounds {
                if args.iter().any(|(p, t)| t.has_unsolved_var() && bound.mentions(&|n| n == p)) {
                    continue;
                }
                let bound = bound.substitute(&|n| args.iter().find(|(p, _)| p == n).map(|(_, t)| self.types.written(t)));
                match self.param_culprit(&ty, &bound, &param_bounds) {
                    None => {}
                    Some(Culprit::Param(p)) => {
                        let declared = param_bounds.get(&p).cloned().unwrap_or_default();
                        self.check_param_meets(&p, &declared, std::slice::from_ref(&bound), &[], in_type_decl, span, reported);
                    }
                    Some(Culprit::Type(t)) => self.check_bound_obligation(
                        BoundObligation {
                            ty: t,
                            bounds: vec![bound],
                            args: Vec::new(),
                            on_type: on_type.clone(),
                            span,
                            scope: Vec::new(),
                            param_bounds: Default::default(),
                            in_type_decl,
                            within: None,
                            inherited_by: inherited_by.clone(),
                        },
                        reported,
                    ),
                }
            }
            return;
        }
        // Only check concrete, registered types — skip vars, errors, and
        // bare type parameters (unresolved names with no registered type).
        // A `Vec`, `Map` or `Set` still in its written spelling is checked
        // for the four contract interfaces, which `check_satisfies` answers
        // from the type arguments alone. Skipped, `T: Comparable` took a
        // `Vec` or a `Map` and `vv.sort()` ran on a `Vec<Vec<T>>`, which
        // has no order (#1491, #1495).
        let written_collection = match &ty {
            Type::UnresolvedGeneric { .. } => crate::interfaces::Collection::of(&self.types, &ty),
            _ => None,
        };
        // A compiler-provided generic (`Shared<T, S>`, `Sender<T>`) also
        // stays in its written spelling, which has no methods to read but
        // does answer `Copy`: the copy rule knows each of them. Skipped,
        // `fill<T: Copy>(sh)` copied one counted box into two slots.
        let copy_only = matches!(ty, Type::UnresolvedGeneric { .. })
            && written_collection.is_none()
            && self.types.copy_verdict_with(&ty, &rask_layout::no_params, &|_| false) == crate::CopyVerdict::Move;
        match &ty {
            Type::Var(_) | Type::Error => return,
            Type::UnresolvedGeneric { .. } if written_collection.is_some() || copy_only => {}
            Type::UnresolvedNamed(_) | Type::UnresolvedGeneric { .. } => return,
            _ => {}
        }
        // A value nothing settled, passed where a bound needs an interface
        // whose methods come from per-instance blocks: `gen(Pk(a: none))`
        // with only `Pk<string> implements Shout`. No one body satisfies it
        // (#2568); the conformance check below admits open arguments.
        if ty.has_unsolved_var() {
            for bound in &bounds {
                let required: Vec<String> = crate::interfaces::InterfaceChecker::new(&self.types)
                    .interface_methods_written(bound)
                    .into_iter()
                    .map(|m| m.name)
                    .collect();
                let used_as = format!("`{}`'s methods have a body", self.types.interface_name(bound));
                if self.report_unsettled_instance(&ty, &required, used_as, span) {
                    return;
                }
            }
        }
        // The bound as this instantiation reads it: every type parameter it
        // names replaced by that parameter's argument. One still unsolved
        // drops the bound rather than checking the literal spelling.
        let args: Vec<(String, Type)> = args
            .iter()
            .map(|(p, t)| (p.clone(), self.resolve_named(&self.ctx.apply(t))))
            .collect();
        let interfaces: Vec<rask_ast::ty::TypeExpr> = bounds
            .iter()
            .filter(|b| !args.iter().any(|(p, t)| t.has_unsolved_var() && b.mentions(&|n| n == p)))
            .map(|b| {
                b.substitute(&|n| {
                    args.iter()
                        .find(|(p, _)| p == n)
                        .map(|(_, t)| self.types.written(t))
                })
            })
            .collect();
        // XC3: a bound is a place that needs the conformance, so it's a
        // place two of them collide. Checked before satisfaction — with two
        // declarations in scope the type does satisfy the bound, it just
        // isn't said which way.
        for t in &interfaces {
            self.check_bound_conformance_ambiguity(&ty, t, span);
        }
        // A bound naming no interface was reported at its declaration
        // (`check_bound_names`), once; nothing can satisfy it here.
        let interfaces: Vec<_> = {
            let checker = crate::interfaces::InterfaceChecker::new(&self.types);
            interfaces
                .into_iter()
                .filter(|t| checker.names_an_interface(t))
                .filter(|t| !copy_only || self.types.interface_name(t) == "Copy")
                .filter(|t| match &written_collection {
                    Some(c) => c.contract(&self.types.interface_name(t)).is_some(),
                    None => true,
                })
                .collect()
        };
        // A type built from the body's own parameters copies in the body when
        // its fields do (type.generics/G1b): `Pair<T>` with `T: Copy` meets
        // `U: Copy` here, and each call is checked again at its own size.
        // The checker below sees no parameters, so it would call `T` unknown.
        let interfaces: Vec<_> = if ty.mentions_type_param(&|n| param_bounds.contains_key(n)) {
            let param_is_copy = |n: &str| {
                param_bounds
                    .get(n)
                    .is_some_and(|bs| bs.iter().any(|b| crate::interfaces::bound_implies_copy(&self.types.interface_name(b))))
            };
            let copies = self.types.copy_verdict_with(&ty, &|n| param_bounds.contains_key(n), &param_is_copy)
                == crate::CopyVerdict::Copy;
            interfaces.into_iter().filter(|t| !(copies && self.types.interface_name(t) == "Copy")).collect()
        } else {
            interfaces
        };
        let bound = crate::interfaces::InterfaceBound::new("_", interfaces);
        if let Err(errs) = crate::interfaces::verify_instantiation(&self.types, &ty, std::slice::from_ref(&bound), span) {
            for e in errs {
                let (ty_name, interface_name) = interface_error_parts(&e);
                let key = (ty_name.clone(), interface_name.clone(), span);
                if reported.contains(&key) {
                    continue;
                }
                reported.push(key);
                // An unknown interface has no type to blame, so reporting it as
                // "`_` does not implement X" pointed at the wrong thing
                // entirely — the name is the problem (#713).
                if matches!(e, crate::interfaces::InterfaceError::UnknownInterface(_)) {
                    self.errors.push(TypeError::NoSuchInterface {
                        interface_name,
                        known: self.declared_interface_names(),
                        span,
                    });
                    continue;
                }
                // A type's `Hashable` bound on its key: the key's own advice
                // (the float, the newtype, the box, the cancelling `eq`), the
                // same error the place it's written gets.
                if interface_name == "Hashable" {
                    if let Some(owner) = &on_type {
                        if let Some(err) = self.unhashable_key_error(&ty, owner.clone(), span) {
                            self.errors.push(err);
                            continue;
                        }
                    }
                }
                let mut err = self.bound_error(&ty, ty_name, interface_name, span);
                if let (Some(newtype), TypeError::InterfaceNotSatisfied { context, .. }) = (&inherited_by, &mut err) {
                    if !matches!(context, super::InterfaceBoundContext::NumericBound | super::InterfaceBoundContext::CopyBound) {
                        *context = super::InterfaceBoundContext::NewtypeInherits { newtype: newtype.clone() };
                    }
                } else if on_type.is_some() {
                    if let TypeError::InterfaceNotSatisfied { context, .. } = &mut err {
                        let declarable = match context {
                            super::InterfaceBoundContext::GenericBound => Some(true),
                            super::InterfaceBoundContext::BuiltinTypeBound => Some(false),
                            _ => None,
                        };
                        if let Some(declarable) = declarable {
                            *context = super::InterfaceBoundContext::TypeParamBound { declarable };
                        }
                    }
                }
                self.errors.push(err);
            }
        }
    }

    /// What keeps `ty`, which names type parameters of `params`, from
    /// meeting `bound`; `None` when nothing does or nothing can be said yet.
    /// A parameter meets it through its declared bounds; a tuple, optional,
    /// result or builtin collection through its parts; a struct or enum
    /// through the `where` on its method (a derived `hash` on `Wrap<T>` asks
    /// `T: Hashable`). A part naming no parameter is checked as it stands.
    fn param_culprit(
        &self,
        ty: &Type,
        bound: &rask_ast::ty::TypeExpr,
        params: &std::collections::HashMap<String, Vec<rask_ast::ty::TypeExpr>>,
    ) -> Option<Culprit> {
        let mut checker = crate::interfaces::InterfaceChecker::new(&self.types);
        let names_param = |t: &Type| t.contains(&|l| matches!(l, Type::UnresolvedNamed(n) if params.contains_key(n)));
        if !names_param(ty) {
            let ty = self.resolve_named(ty);
            if ty.has_unsolved_var() || ty.contains(&|l| matches!(l, Type::Error | Type::UnresolvedNamed(_))) {
                return None;
            }
            return checker.check_satisfies(&ty, bound, Span::new(0, 0)).is_err().then_some(Culprit::Type(ty));
        }
        if let Type::UnresolvedNamed(p) = ty {
            let has: Vec<String> = params[p]
                .iter()
                .flat_map(|b| checker.methods_bound_gives(b))
                .map(|m| m.name)
                .collect();
            let meets = checker.interface_methods_written(bound).iter().all(|m| has.contains(&m.name));
            return (!meets).then(|| Culprit::Param(p.clone()));
        }
        let iface = self.types.interface_name(bound);
        let through = |parts: &[Type]| parts.iter().find_map(|t| self.param_culprit(t, bound, params));
        if let Some(c) = crate::interfaces::Collection::of(&self.types, ty) {
            if let Some(through_parts) = c.contract(&iface) {
                return if through_parts { through(&c.parts) } else { Some(Culprit::Type(ty.clone())) };
            }
        }
        if let Some(shape) = crate::interfaces::shape_of(&self.types, ty) {
            return if shape.conformances.contains(&iface.as_str()) {
                through(&shape.parts)
            } else {
                Some(Culprit::Type(ty.clone()))
            };
        }
        let Type::Generic { base, args } = ty else { return None };
        let methods = match self.types.get(*base) {
            Some(TypeDef::Struct { methods, .. } | TypeDef::Enum { methods, .. }) => methods,
            _ => return None,
        };
        // A `@copies` generic copies at some instances and not others, and
        // each call is checked at the instance it makes (G1b).
        if iface == "Copy" {
            return None;
        }
        // Whether the type conforms at all is the conformance check's answer:
        // `Pair<string> implements Marker` leaves `Pair<T>` out. It counts a
        // parameter argument as meeting whatever its methods ask of it, so
        // what they ask is read below.
        if checker.check_satisfies(ty, bound, Span::new(0, 0)).is_err() {
            return Some(Culprit::Type(ty.clone()));
        }
        for required in checker.interface_methods_written(bound) {
            let found = methods.iter().find(|m| {
                self.types.written_method_name(*base, &m.name) == required.name
                    && self.types.header_fit(m, *base, args) != super::Fit::No
            });
            let Some(m) = found else { continue };
            let names = self.types.header_names(&m.owner_patterns, &m.header_params, *base, args);
            for (param, wanted) in &m.owner_bounds {
                let Some(t) = names.get(param) else { continue };
                if let Some(c) = wanted.iter().find_map(|b| self.param_culprit(t, b, params)) {
                    return Some(c);
                }
            }
        }
        None
    }

    /// Every method `bounds` require of `param`, the parameters they name
    /// read through `args`, is one some bound in `declared` gives it.
    fn check_param_meets(
        &mut self,
        param: &str,
        declared: &[rask_ast::ty::TypeExpr],
        bounds: &[rask_ast::ty::TypeExpr],
        args: &[(String, Type)],
        in_type_decl: bool,
        span: Span,
        reported: &mut Vec<(String, String, Span)>,
    ) {
        let checker = crate::interfaces::InterfaceChecker::new(&self.types);
        let has: Vec<String> = declared
            .iter()
            .flat_map(|b| checker.methods_bound_gives(b))
            .map(|m| m.name)
            .collect();
        let missing: Vec<String> = bounds
            .iter()
            .filter(|b| !args.iter().any(|(p, t)| t.has_unsolved_var() && b.mentions(&|n| n == p)))
            .map(|b| b.substitute(&|n| args.iter().find(|(p, _)| p == n).map(|(_, t)| self.types.written(t))))
            .filter(|b| checker.names_an_interface(b))
            .filter(|b| checker.interface_methods_written(b).iter().any(|m| !has.contains(&m.name)))
            .map(|b| self.types.interface_name(&b))
            .collect();
        for interface_name in missing {
            let key = (param.to_string(), interface_name.clone(), span);
            if reported.contains(&key) {
                continue;
            }
            reported.push(key);
            let ty = Type::UnresolvedNamed(param.to_string());
            let mut err = self.bound_error(&ty, param.to_string(), interface_name, span);
            if let TypeError::InterfaceNotSatisfied { context, .. } = &mut err {
                if !matches!(context, super::InterfaceBoundContext::NumericBound | super::InterfaceBoundContext::CopyBound) {
                    *context = super::InterfaceBoundContext::ParamLacksBound { where_ok: !in_type_decl };
                }
            }
            self.errors.push(err);
        }
    }

    /// ER3a: read the disjointness obligations off a generic callee's signature
    /// and record them against this call site.
    ///
    /// `sig` is the callee's signature with type params still spelled as
    /// `UnresolvedNamed`; `subst` maps each param name to the fresh var standing
    /// in for its type argument. For every `T or E` node in the signature, each
    /// success leaf is obliged to differ from each error leaf. The obligation
    /// only bites when a type param is involved — a signature that writes two
    /// concrete colliding types was already rejected at its declaration.
    pub(super) fn note_disjointness_obligations(
        &mut self,
        callee: &str,
        sig: &Type,
        subst: &std::collections::HashMap<&str, Type>,
        span: Span,
    ) {
        let mut nodes = Vec::new();
        collect_result_nodes(sig, &mut nodes);
        for (ok, err) in nodes {
            let mut ok_leaves = Vec::new();
            let mut err_leaves = Vec::new();
            collect_or_leaves(ok, &mut ok_leaves);
            collect_or_leaves(err, &mut err_leaves);
            for l in &ok_leaves {
                for r in &err_leaves {
                    // `none` layers instead of colliding (ER3b).
                    if matches!(l, Type::None) || matches!(r, Type::None) {
                        continue;
                    }
                    // Blame the type param; if both sides are params, the first.
                    // Neither being a param means nothing substitution can
                    // change, and the declaration site already checked it.
                    let param = [l, r].into_iter().find_map(|t| match t {
                        Type::UnresolvedNamed(n) if subst.contains_key(n.as_str()) => Some(n.clone()),
                        _ => None,
                    });
                    let Some(param) = param else { continue };
                    let other = if matches!(l, Type::UnresolvedNamed(n) if *n == param) { r } else { l };
                    self.pending_disjointness.push(DisjointObligation {
                        callee: callee.to_string(),
                        param,
                        left: TypeChecker::substitute_type_params(l, subst),
                        right: TypeChecker::substitute_type_params(r, subst),
                        other: (*other).clone(),
                        span,
                    });
                }
            }
        }
    }

    /// ER3a: report every recorded obligation whose two sides resolved to the
    /// same concrete type. One error per (call site, parameter).
    pub(super) fn validate_pending_disjointness(&mut self) {
        let pending = std::mem::take(&mut self.pending_disjointness);
        let mut reported: Vec<(Span, String)> = Vec::new();
        for ob in pending {
            let left = self.ctx.apply(&ob.left);
            let right = self.ctx.apply(&ob.right);
            if is_unresolved(&left) || is_unresolved(&right) || left != right {
                continue;
            }
            if left == Type::None {
                continue;
            }
            let key = (ob.span, ob.param.clone());
            if reported.contains(&key) {
                continue;
            }
            reported.push(key);
            self.errors.push(TypeError::ResultNotDisjointAtInstantiation {
                callee: ob.callee,
                param: ob.param,
                arg: left,
                other: ob.other,
                span: ob.span,
            });
        }
    }

    /// Record a site whose type is checked once its element types are
    /// settled: a rack's node must be a struct (mem.racks/RK14). `ty` may
    /// still contain type vars here.
    pub(super) fn note_container_site(&mut self, span: Span, ty: Type) {
        self.pending_container_sites.push((span, ty));
    }

    /// conc.sync/SH10: a `Shared` field or payload whose box can hold the
    /// owner's type again. Two such boxes pointing at each other keep both
    /// counts above zero for good (#1672). Checked here rather than at the
    /// declaration because the cycle can close through a type declared later.
    pub(super) fn validate_shared_cycles(&mut self) {
        let pending = std::mem::take(&mut self.pending_shared_fields);
        for (owner, field, ty, span) in pending {
            let Some(owner_id) = self.types.get_type_id(&owner) else { continue };
            let ty = self.ctx.apply(&ty);
            for payload in self.types.direct_shared_payloads(&ty) {
                if let Some(path) = self.types.shared_cycle(owner_id, &payload) {
                    self.errors.push(TypeError::SharedCycle {
                        owner: owner.clone(),
                        field: field.clone(),
                        payload: self.types.resolve_type_names(&payload),
                        path,
                        span,
                    });
                    break;
                }
            }
        }
    }

    /// RC5: a method that drops elements (`clear`) or copies one out (`get`)
    /// can't be called on a container whose elements must be consumed. The
    /// method says which it does (`@drops_elements`, `@copies_elements`); the
    /// element's linearity is what rules it out.
    pub(super) fn validate_pending_element_uses(&mut self) {
        let pending = std::mem::take(&mut self.pending_element_uses);
        let mut reported: Vec<Span> = Vec::new();
        for (span, recv, method) in pending {
            let recv = self.ctx.apply(&recv);
            let Type::Generic { base, args } = &recv else { continue };
            if !self.types.is_obligation_container(&recv) {
                continue;
            }
            if self.types.copies_into_storage(*base, &method) && !reported.contains(&span) {
                let handle = args.iter().find_map(|a| match a {
                    crate::GenericArg::Type(t) => self.types.uncloneable_handle(&self.ctx.apply(t)),
                });
                if let Some(handle) = handle {
                    reported.push(span);
                    self.errors.push(TypeError::CloneHandle {
                        ty: self.types.display_type(&recv),
                        method,
                        handle: self.types.display_type(&handle),
                        boxed: matches!(handle, Type::InterfaceObject { .. }),
                        inherited: None,
                        span,
                    });
                    continue;
                }
            }
            let elem = args.iter().rev().find_map(|a| match a {
                crate::GenericArg::Type(t) if self.types.holds_linear_value(t) => Some((**t).clone()),
                _ => None,
            });
            let Some(elem) = elem else { continue };
            let kind = if method == "=" {
                Some(rask_ast::decl::ElementLoss::Drops)
            } else {
                match self.types.get(*base) {
                    Some(rask_types::TypeDef::Struct { methods, .. }) => {
                        methods.iter().find(|m| m.name == method).and_then(|m| m.effect.loses_elements())
                    }
                    _ => None,
                }
            };
            let Some(kind) = kind else { continue };
            if reported.contains(&span) {
                continue;
            }
            reported.push(span);
            self.errors.push(TypeError::LinearElementLost {
                container: self.types.type_name(*base),
                method,
                elem,
                kind,
                span,
            });
        }
    }

    /// RC5: a `for` over a vector it owns drops the rest on an early exit, so
    /// elements that must be consumed are drained with `while v.pop()? as x`.
    pub(super) fn validate_pending_owned_loops(&mut self) {
        for (span, ty) in std::mem::take(&mut self.pending_owned_loops) {
            let ty = self.ctx.apply(&ty);
            if self.types.is_obligation_container(&ty)
                && self.types.holds_linear_value(&ty)
            {
                self.errors.push(TypeError::OwnedLoopOverLinear { container: ty, span });
            }
        }
    }

    /// `key` can't be hashed, as the key of `container`: the eq that
    /// cancelled its `hash` if one did, else which kind of key it is. `None`
    /// when `key` is Hashable or not settled.
    fn unhashable_key_error(&self, key: &Type, container: String, span: Span) -> Option<TypeError> {
        let (key, fix) = self.types.key_unhashable(key)?;
        let what = match container.as_str() {
            "Set" => "a Set value".to_string(),
            "Map" => "a Map key".to_string(),
            c => format!("a key of `{}`", c),
        };
        Some(match self.types.eq_cancel_cause(&key, "hash") {
            Some((cause, eq_at, _)) => TypeError::EqCancelled {
                wanted_by: if cause == key {
                    format!("{} is hashed", what)
                } else {
                    format!(
                        "{} is hashed, and `{}` holds a `{}`",
                        what,
                        self.types.display_type(&key),
                        self.types.display_type(&cause)
                    )
                },
                ty: cause,
                method: "hash",
                eq_at,
                owner: None,
                span,
            },
            None => TypeError::UnhashableKey { key, container, fix, span },
        })
    }

    /// RK14 and TR2's box with nothing to call at every recorded site, one
    /// error per span. Deferred because a `Rack.new()` node type isn't known
    /// until the inserts have been seen. A Map key is a bound like any other
    /// (`Map<K: Hashable, V>`), checked with the rest.
    pub(super) fn validate_pending_container_sites(&mut self) {
        let pending = std::mem::take(&mut self.pending_container_sites);
        let mut rack_reported: Vec<Span> = Vec::new();
        let mut box_reported: Vec<String> = Vec::new();
        for (span, ty) in pending {
            let ty = self.ctx.apply(&ty);
            if let Some(node) = self.types.find_rack_of_non_struct(&ty) {
                if !rack_reported.contains(&span) {
                    rack_reported.push(span);
                    self.errors.push(TypeError::RackNodeNotStruct { node, span });
                }
            }
            // Once per interface: `let x = 5 as any Equal` writes the type
            // at the cast and again at the binding, and the type is what's
            // wrong, not either place.
            if let Some(interface) = self.types.find_methodless_box(&ty) {
                if !box_reported.contains(&interface) {
                    box_reported.push(interface.clone());
                    self.errors.push(TypeError::MethodlessBox { interface, span });
                }
            }
        }
    }
}

fn collect_result_errors(
    ty: &Type,
    span: Span,
    checker: &TypeChecker,
    errs: &mut Vec<TypeError>,
) {
    match ty {
        Type::Result { ok, err } => {
            validate_single_result(ok, err, span, checker, errs);
            check_duplicate_sum_variants(ty, ok, err, span, errs);
            collect_result_errors(ok, span, checker, errs);
            collect_result_errors(err, span, checker, errs);
        }
        Type::RawPtr(inner) => collect_result_errors(inner, span, checker, errs),
        Type::ArrayView(inner) => collect_result_errors(inner, span, checker, errs),
        Type::Array { elem, .. } | Type::SimdVector { elem, .. } => {
            collect_result_errors(elem, span, checker, errs)
        }
        Type::Tuple(elems) | Type::Union(elems) => {
            for e in elems {
                collect_result_errors(e, span, checker, errs);
            }
        }
        Type::Fn { params, ret } => {
            for p in params.iter().map(|p| &p.ty) {
                collect_result_errors(p, span, checker, errs);
            }
            collect_result_errors(ret, span, checker, errs);
        }
        Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => {
            for a in args {
                if let rask_types::GenericArg::Type(inner) = a {
                    collect_result_errors(inner, span, checker, errs);
                }
            }
        }
        Type::Heap(inner) => collect_result_errors(inner, span, checker, errs),
        _ => {}
    }
}

/// U5: walk an `or`-tree (nested Result/Option/Union) and report any leaf type
/// that appears more than once. Each unique duplicate is reported once.
///
/// `none` is exempt: repeated `none` layers form a nested optional, where the
/// layers are told apart by position rather than by type (type.optionals/OPT28).
/// `collect_or_leaves` therefore never descends into an optional.
///
/// Skips any variant that disjointness (ER3) already flagged at this span — the
/// fix is the same and reporting both is noise.
fn check_duplicate_sum_variants(
    full_ty: &Type,
    ok: &Type,
    err: &Type,
    span: Span,
    errs: &mut Vec<TypeError>,
) {
    let mut leaves = Vec::new();
    collect_or_leaves(ok, &mut leaves);
    collect_or_leaves(err, &mut leaves);

    // Variants already reported by disjointness on this span — skip to avoid
    // double-reporting the same type.
    let already_disjoint: Vec<Type> = errs
        .iter()
        .filter_map(|e| match e {
            TypeError::ResultNotDisjoint { ty, span: s } if *s == span => Some(ty.clone()),
            _ => None,
        })
        .collect();

    let mut seen = Vec::new();
    let mut reported = Vec::new();
    for leaf in &leaves {
        if seen.contains(leaf) {
            if !reported.contains(leaf) && !already_disjoint.iter().any(|t| t == *leaf) {
                errs.push(TypeError::DuplicateSumVariant {
                    ty: full_ty.clone(),
                    variant: (*leaf).clone(),
                    span,
                });
                reported.push(*leaf);
            }
        } else {
            seen.push(*leaf);
        }
    }
}

/// Gather the leaf types of an `or`-tree. `Result { ok, err }` recurses both
/// sides; `Union` contributes each component. Anything else is a leaf.
///
/// An optional (`X or none`) is a leaf, not a node to flatten. Flattening it
/// would make `T??` look like two `none` variants of one sum, when it is really
/// two layers that stay distinct (type.optionals/OPT28).
fn collect_or_leaves<'a>(ty: &'a Type, out: &mut Vec<&'a Type>) {
    match ty {
        Type::Result { err, .. } if **err == Type::None => out.push(ty),
        Type::Result { ok, err } => {
            collect_or_leaves(ok, out);
            collect_or_leaves(err, out);
        }
        Type::Union(types) => {
            for t in types {
                collect_or_leaves(t, out);
            }
        }
        other => out.push(other),
    }
}

fn validate_single_result(
    ok: &Type,
    err: &Type,
    span: Span,
    checker: &TypeChecker,
    errs: &mut Vec<TypeError>,
) {
    let ok_r = checker.ctx.apply(ok);
    let err_r = checker.ctx.apply(err);

    if is_unresolved(&err_r) {
        return;
    }

    // ER3: disjointness — T ≠ E, and T ∉ components of a union E.
    // ER3b: `none` is exempt. `none?` is a two-layer optional, not a collision.
    // A success side still open (a type parameter) is checked where it's
    // bound (E0358); the error side's own rule below doesn't wait for it.
    // It used to: `func f<T>(…) -> T or string` passed with no `message`
    // on `string`, while `i64 or string` was rejected (#1767).
    let err_components: Vec<&Type> = match &err_r {
        Type::Union(types) => types.iter().collect(),
        other => vec![other],
    };
    for comp in err_components.iter().filter(|_| ok_r != Type::None && !is_unresolved(&ok_r)) {
        if &&ok_r == comp {
            errs.push(TypeError::ResultNotDisjoint {
                ty: ok_r.clone(),
                span,
            });
            break;
        }
    }

    // ER4: E (or each component of a union E) must implement Error.
    // `none` is exempt — it's the absent sentinel for `T or none` (the optional
    // shape), not an error type.
    for comp in &err_components {
        if is_unresolved(comp) {
            continue;
        }
        if matches!(comp, Type::None) {
            continue;
        }
        // `any Error` is the interface itself — no need to check it satisfies itself
        if matches!(comp, Type::InterfaceObject { interface_name, .. } if interface_name == "Error") {
            continue;
        }
        if !implements_error_message(comp, checker) {
            errs.push(TypeError::ErrorInterfaceMissing {
                ty: (*comp).clone(),
                span,
            });
        }
    }
}

fn is_unresolved(ty: &Type) -> bool {
    matches!(ty, Type::Var(_) | Type::Error | Type::UnresolvedNamed(_) | Type::UnresolvedGeneric { .. })
}

/// Structural check: does `ty` have `func message(self) -> string`?
///
/// Primitives and builtins without user methods fail this check.
/// For nominal aliases, methods are on the alias's `Named` TypeId (registered
/// via `extend Alias { ... }` → `register_impl_methods`).
pub(super) fn implements_error_message(ty: &Type, checker: &TypeChecker) -> bool {
    let type_id = match ty {
        Type::Named(id) => *id,
        Type::Generic { base, .. } => *base,
        // Primitives, functions, tuples, arrays, etc. cannot have user methods.
        _ => return false,
    };

    let def = match checker.types.get(type_id) {
        Some(d) => d,
        None => return false,
    };

    let methods: &[MethodSig] = match def {
        TypeDef::Struct { methods, .. }
        | TypeDef::Enum { methods, .. }
        | TypeDef::NominalAlias { methods, .. } => methods,
        _ => return false,
    };

    methods.iter().any(|m| {
        m.name == "message"
            && matches!(m.self_param, SelfParam::Value)
            && m.params.is_empty()
            && matches!(m.ret, Type::String)
    })
}

impl TypeChecker {
    /// Can this value only be an error? A type with `message(self) -> string`,
    /// an `any Error`, or `none`, the absent side of a `T?`. Where a return
    /// has both sides open, these go to the error side and anything else is
    /// the success value (GC7).
    pub(super) fn is_error_typed(&self, ty: &Type) -> bool {
        match ty {
            Type::None => true,
            Type::InterfaceObject { interface_name, .. } => interface_name == "Error",
            _ => implements_error_message(ty, self),
        }
    }

    /// The right error for a failed bound. `Encode`/`Decode` aren't method sets,
    /// so they get their own shape of message — one that names the field that
    /// blocked it rather than telling you to implement an interface you can't.
    /// Every interface the program declares, for a did-you-mean on a misspelt one.
    pub(super) fn declared_interface_names(&self) -> Vec<String> {
        self.types
            .iter()
            .filter_map(|def| match def {
                rask_types::TypeDef::Interface { name, .. } => Some(name.clone()),
                _ => None,
            })
            .chain(std::iter::once("ClaimInput".to_string()))
            .collect()
    }

    pub(super) fn bound_error(
        &self,
        ty: &Type,
        ty_name: String,
        interface_name: String,
        span: Span,
    ) -> TypeError {
        let method = match interface_name.as_str() {
            "Hashable" => Some("hash"),
            "Comparable" => Some("compare"),
            _ => None,
        };
        if let Some((cause, eq_at, _)) = method.and_then(|m| self.types.eq_cancel_cause(ty, m)) {
            let wanted_by = if cause == *ty {
                format!("this needs `{}` to be `{}`", ty_name, interface_name)
            } else {
                format!(
                    "this needs `{}` to be `{}`, and it holds a `{}`",
                    ty_name,
                    interface_name,
                    self.types.display_type(&cause)
                )
            };
            return TypeError::EqCancelled {
                ty: cause,
                method: method.unwrap_or_default(),
                wanted_by,
                eq_at,
                owner: None,
                span,
            };
        }
        // A collection's missing order has its own message: the generic one
        // offers `Vec<i64> implements Comparable`, which XC1 forbids and CO1
        // says has no right answer anyway.
        if interface_name == "Comparable" {
            if let Some(c) = crate::interfaces::Collection::of(&self.types, ty) {
                return TypeError::CollectionNotOrderable {
                    op: "Comparable".to_string(),
                    recv: ty_name,
                    noun: c.kind.noun().to_string(),
                    span,
                };
            }
        }
        // A claim input that can't be built is reported as the decode it would
        // have been; a `claims.Generate` conformance is the other way out.
        let interface_name = if interface_name == "ClaimInput" { "Decode".to_string() } else { interface_name };
        if interface_name != "Encode" && interface_name != "Decode" {
            let context = if matches!(interface_name.as_str(), "Numeric" | "Integer" | "Float") {
                super::InterfaceBoundContext::NumericBound
            } else if interface_name == "Copy" {
                super::InterfaceBoundContext::CopyBound
            } else if matches!(ty, Type::Named(_) | Type::Generic { .. })
                // `Set<T>` is a struct, but its contract interfaces are the
                // stdlib's to declare (XC1): "declare the conformance" would
                // be advice the compiler then rejects.
                && crate::interfaces::Collection::of(&self.types, ty).is_none()
            {
                super::InterfaceBoundContext::GenericBound
            } else {
                super::InterfaceBoundContext::BuiltinTypeBound
            };
            let namesake = self.types.conformance_target(ty)
                .is_some_and(|id| self.types.conforms_to_namesake(id, &interface_name));
            let undeclared = crate::interfaces::InterfaceChecker::new(&self.types)
                .undeclared_conformance(ty, &rask_ast::ty::TypeExpr::named(&interface_name));
            return TypeError::InterfaceNotSatisfied {
                ty: ty_name, interface_name, context, missing: None, namesake, undeclared, span,
            };
        }
        let verb = if interface_name == "Encode" { "encoded" } else { "decoded" };
        let checker = match interface_name.as_str() {
            "Decode" => crate::interfaces::InterfaceChecker::for_decode(&self.types),
            "Encode" => crate::interfaces::InterfaceChecker::for_encode(&self.types),
            _ => crate::interfaces::InterfaceChecker::new(&self.types),
        };
        // E16: the declaration refused. Reported before the field hunt, because
        // the fields are usually fine — `@no_encode` goes on a credential whose
        // `string` would serialize perfectly well, and that's the problem. The
        // old message named an "offending field" there was none of.
        if checker.opts_out_of(ty, &interface_name) {
            let attr = if interface_name == "Encode" { "no_encode" } else { "no_decode" };
            return TypeError::SerializationOptedOut {
                ty: ty_name,
                interface_name,
                attr: attr.to_string(),
                span,
            };
        }
        // E13a: a decode blocked by an excluded field with no default is a
        // different problem with a different fix — the field's type is fine, it
        // just has nothing to be built from. Report that first, since when both
        // are true the structural one is the one the reader can't act on.
        if interface_name == "Decode" && checker.first_unencodable_field(ty).is_none() {
            if let Some(field) = checker.first_defaultless_excluded_field(ty) {
                return TypeError::ExcludedFieldNeedsDefault {
                    ty: ty_name,
                    field,
                    span,
                };
            }
        }
        // E12e: the fields are fine; the type reads itself through its own
        // `decode` and has no `encode` to write it back.
        if interface_name == "Encode" && checker.first_unencodable_field(ty).is_none() {
            if let Some(unpaired) = checker.encode_skips_decode(ty) {
                return TypeError::EncodeSkipsDecode {
                    ty: ty_name,
                    through: checker.named_type_id(ty) != Some(unpaired.id),
                    owner: unpaired.ty,
                    wire: unpaired.wire,
                    span,
                };
            }
        }
        let (field, field_ty) = match checker.first_unencodable_field(ty) {
            Some((f, fty)) => (Some(f), Some(fty)),
            None => (None, None),
        };
        TypeError::NotSerializable {
            ty: ty_name,
            interface_name,
            verb: verb.to_string(),
            field,
            field_ty,
            span,
        }
    }
}

/// Best-effort `(type name, interface name)` for reporting a failed bound.
pub(super) fn interface_error_parts(e: &crate::interfaces::InterfaceError) -> (String, String) {
    use crate::interfaces::InterfaceError::*;
    match e {
        NotSatisfied { ty, interface_name, .. } => (ty.clone(), interface_name.clone()),
        MissingMethod { ty, interface_name, .. } => (ty.clone(), interface_name.clone()),
        SignatureMismatch { ty, interface_name, .. } => (ty.clone(), interface_name.clone()),
        UnknownInterface(name) => (String::from("_"), name.clone()),
    }
}
