// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Constraint solving and type unification.

use rask_ast::Span;

use rask_ast::coercion::CoercionSite;

use super::inference::{LiteralElem, TypeConstraint};
use super::errors::TypeError;
use super::check_expr::ContainerElem;
use super::TypeChecker;
use rask_types::TypeDef;

use rask_types::{ArrayLen, FnParam, GenericArg, Type, TypeId};
use rask_ast::ty::ParamMode;

/// Can a bare literal of this kind stand in for `ty`? An integer literal takes
/// any numeric width (including a float, so `const x: f64 = 1` reads fine); a
/// float literal only a float. Anything still unknown — a plain var, a name not
/// yet registered — defers rather than rejects.
///
/// Without this a literal var bound to whatever it met first, so
/// `func f() -> string { return 1 }` type-checked.
fn literal_fits(kind: super::inference::LiteralKind, ty: &Type) -> bool {
    use super::inference::LiteralKind;
    match ty {
        Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
        | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize => {
            kind == LiteralKind::Integer
        }
        Type::F32 | Type::F64 => true,
        Type::Var(_)
        | Type::UnresolvedNamed(_)
        | Type::UnresolvedGeneric { .. }
        | Type::Error
        | Type::Never => true,
        _ => false,
    }
}

impl TypeChecker {
    /// Solve what can be solved now and keep the rest waiting: no last
    /// attempts and nothing reported as unsolvable. Copies of functions
    /// checked per call are picked between rounds of this, once their
    /// arguments' types have reached the call.
    pub(super) fn propagate_constraints(&mut self) {
        let mut changed = true;
        let mut iterations = 0;
        const MAX_ITERATIONS: usize = 100;
        while changed && iterations < MAX_ITERATIONS {
            changed = false;
            iterations += 1;

            let constraints = std::mem::take(&mut self.ctx.constraints);
            for constraint in constraints {
                match self.solve_constraint(constraint) {
                    Ok(true) => changed = true,
                    Ok(false) => {}
                    Err(e) => self.errors.push(e),
                }
            }
        }
    }

    pub(super) fn solve_constraints(&mut self) {
        for carried in std::mem::take(&mut self.carried_coalesce) {
            self.ctx.add_constraint(carried);
        }

        self.propagate_constraints();

        // `return try x` with `x` still open takes the success type the
        // return expects (#961), now that nothing else settled it.
        let mut pinned = false;
        for (got, want, span) in std::mem::take(&mut self.open_try_returns) {
            if matches!(self.ctx.apply(&got), Type::Var(_)) {
                let _ = self.unify(&got, &want, span);
                pinned = true;
            }
        }
        if pinned {
            self.propagate_constraints();
        }

        // One last attempt at the shape constraints that only ever wait on
        // another type settling — `??`, `!`, indexing. A constraint that defers
        // reports no progress, so if nothing else moved in the same pass the
        // loop above exits and the drain below throws it away, even though the
        // substitution it was waiting for landed earlier in that very pass. That
        // ordering is what left `try t.lookup(key) ?? continue` un-inferrable:
        // the `try`'s ok type was bound after the `??` had already deferred.
        //
        // Bounded to a single retry on purpose — anything still unresolved after
        // it genuinely has nothing to resolve from, and looping until quiet
        // risks never going quiet.
        let deferred = std::mem::take(&mut self.ctx.constraints);
        self.final_shape_pass = true;
        for constraint in deferred {
            if matches!(
                constraint,
                TypeConstraint::Coalesce { .. }
                    | TypeConstraint::Projection { .. }
                    | TypeConstraint::Lanewise { .. }
                    | TypeConstraint::GenericReturn { .. }
                    | TypeConstraint::Unwrap { .. }
                    | TypeConstraint::Deref { .. }
                    | TypeConstraint::Not { .. }
                    | TypeConstraint::Index { .. }
                    | TypeConstraint::OptionalChain { .. }
                    | TypeConstraint::TakePlace { .. }
                    | TypeConstraint::ElementOf { .. }
                    | TypeConstraint::ErrorBranch { .. }
                    | TypeConstraint::Coerce { site: CoercionSite::Branch, .. }
            ) {
                match self.solve_constraint(constraint) {
                    Ok(_) => {}
                    Err(e) => self.errors.push(e),
                }
            } else {
                self.ctx.constraints.push(constraint);
            }
        }

        self.final_shape_pass = false;

        // Report leftover constraints that the solver couldn't resolve.
        // These are real errors — silently dropping them lets bad code
        // reach MIR/codegen where it panics or produces wrong results.
        let leftovers = std::mem::take(&mut self.ctx.constraints);
        let mut still_open = Vec::new();
        for constraint in leftovers {
            match constraint {
                // Waiting on a call that hasn't resolved yet, possibly one in a
                // later statement. Kept for the next round; anything nothing
                // ever pins becomes an array in `settle_collection_literals`.
                c @ TypeConstraint::CollectionLiteral { .. } => still_open.push(c),
                TypeConstraint::HasField { ty, field, expected, span, self_type, through_chain } => {
                    let resolved = self.resolve_named(&self.ctx.apply(&ty));
                    // A receiver that's still a variable has something left to
                    // wait for, the same as the `HasMethod` case below — and the
                    // commonest one is a closure parameter, which its *caller*
                    // pins when the method taking the closure resolves. That can
                    // land after this pass, and dropping the constraint here left
                    // `|x, y| x.rank.compare(y.rank)` with no type for `x.rank`
                    // at all: four open nodes per `sort_by` (#1026). Retry it
                    // once everything else has settled.
                    if matches!(resolved, Type::Var(_)) {
                        self.deferred_shapes.push(TypeConstraint::HasField {
                            ty, field, expected, span, self_type, through_chain,
                        });
                        continue;
                    }
                    // A `?.` read whose object settled late still needs its
                    // optional layer peeled, or rejected.
                    if through_chain {
                        let c = TypeConstraint::HasField { ty, field, expected, span, self_type, through_chain };
                        if let Err(e) = self.solve_constraint(c) {
                            self.errors.push(e);
                        }
                        continue;
                    }
                    if !Self::is_placeholder_type(&resolved) {
                        self.poison(&expected);
                        self.errors.push(TypeError::NoSuchField {
                            ty: resolved,
                            field,
                            span,
                        });
                    }
                }
                TypeConstraint::HasMethod { ty, method, args, ret, span, call_node } => {
                    let resolved = self.resolve_named(&self.ctx.apply(&ty));
                    // A receiver that's still an inference variable is usually an
                    // unsuffixed literal waiting on `apply_literal_defaults`,
                    // which runs after all solving. Dropping the constraint here
                    // means the call is never resolved against the type the
                    // literal ends up with: `let x = 3.75` then `x.floor()`
                    // recorded no dispatch target, so MIR had to re-derive the
                    // receiver from its own type further down the chain (#425).
                    // Keep it and retry once defaults have landed.
                    if matches!(resolved, Type::Var(_)) {
                        self.defer_method(TypeConstraint::HasMethod {
                            ty, method, args, ret, span, call_node,
                        });
                        continue;
                    }
                    // Operator methods on primitive types are desugared from
                    // `+`, `==` and friends and resolved at the MIR level, so
                    // there's no method to look up. Their *operand* still has to
                    // agree with the receiver, and dropping the whole constraint
                    // meant nothing ever checked it: `some_u8 == 'h'` and even
                    // `some_u8 == "x"` type-checked, then native compared `char`
                    // as its underlying scalar and answered `true` while the
                    // interpreter refused at runtime (#1034).
                    if Self::is_operator_on_primitive(&resolved, &method) {
                        if let Some(arg) = args.first() {
                            let arg = self.resolve_named(&self.ctx.apply(arg));
                            if !Self::operand_agrees(&resolved, &arg, &method) {
                                self.errors.push(TypeError::IncomparableOperands {
                                    left: resolved,
                                    right: arg,
                                    op: Self::operator_spelling(&method).to_string(),
                                    span,
                                });
                            }
                        }
                    } else if !Self::is_placeholder_type(&resolved) {
                        self.poison(&ret);
                        self.errors.push(TypeError::NoSuchMethod {
                            ty: resolved,
                            method,
                            span,
                        });
                    }
                }
                // A leftover `Equal` is usually harmless — a type var waiting on
                // literal defaults — but not always. `unify` defers instead of
                // deciding whenever either side is an unresolved name or
                // generic, since the name may still resolve, and every one of
                // those landed here and was dropped. So a genuine mismatch that
                // took the deferred path was recorded and thrown away:
                //
                //     let m = Mutex.new(0)
                //     let probe: string = m      // type-checked fine (#730)
                //
                // Reported only when both sides name something concrete.
                TypeConstraint::Equal(t1, t2, span) => {
                    let a = self.ctx.apply(&t1);
                    let b = self.ctx.apply(&t2);
                    if self.primitive_against_container(&a, &b) {
                        self.errors.push(TypeError::Mismatch {
                            expected: a,
                            found: b,
                            span,
                            convert: Default::default(),
                        });
                    }
                }
                // A `for` item whose source is still open. The source is often
                // a call that deferred itself and resolves in the retry after
                // literal defaults: `for r in rows.as_sequence().map(|v|
                // v.as_sequence()).flatten()` settles `flatten` only there.
                // Dropped here, `r` took any type at all, and native lowering
                // found no receiver type for `r.len()` (#2045).
                c @ TypeConstraint::ElementOf { node, .. } => {
                    self.remember_scope(node);
                    self.deferred_shapes.push(c)
                }
                // The same holds for anything else waiting on that item, or on
                // any value that settles in the retry: `r[0]`, `x!`, a `?.`
                // read. Dropped here, `let first = r[0]` had no type (#2045).
                c @ (TypeConstraint::Index { .. }
                | TypeConstraint::Unwrap { .. }
                | TypeConstraint::Deref { .. }
                | TypeConstraint::Not { .. }
                | TypeConstraint::ErrorBranch { .. }
                | TypeConstraint::OptionalChain { .. }
                | TypeConstraint::TakePlace { .. }
                | TypeConstraint::Lanewise { .. }
                | TypeConstraint::GenericReturn { .. }
                | TypeConstraint::Projection { .. }) => {
                    if Self::shape_waits_on(&c).is_some_and(|t| matches!(self.ctx.apply(t), Type::Var(_))) {
                        self.deferred_shapes.push(c);
                    }
                }
                // A `??` whose fallback is a closure parameter its caller pins
                // late: `.map(|x| … v.map(|y| f(y) ?? x) …)` on a receiver that
                // settles only in the retry of deferred calls. Dropped here, the
                // inner closure's return type stayed open (#2817).
                c @ TypeConstraint::Coalesce { .. } => {
                    if Self::shape_waits_on(&c).is_some_and(|t| matches!(self.ctx.apply(t), Type::Var(_))) {
                        self.deferred_shapes.push(c);
                    }
                }
                // A widening into `T?` whose value never settled. The coercion
                // re-defers while the value is a variable, waiting to find out
                // whether it's already optional — and if nothing ever tells it,
                // the constraint lands here and used to be dropped, leaving the
                // value with no type at all:
                //
                //     extend Bin<T> {
                //         func take(mutate self) -> T? {
                //             return self.items.remove(last)   // no type (#1026)
                //         }
                //     }
                //
                // `pop()` in the same position was fine, because it answers
                // `T?` outright and unified. There is only one answer left for
                // the widening case — the value is the payload — so give it.
                //
                // The value may yet settle in the retry of deferred calls, so
                // the coercion waits for that first: a `for` item checked
                // before its source resolved took `let z: i32 = v` on an `i64`
                // and native truncated it (#2045). Whatever is still open
                // afterwards gets the payload answer in
                // `settle_deferred_before_defaults`.
                c @ TypeConstraint::Coerce { .. } => {
                    if Self::shape_waits_on(&c).is_some_and(|t| matches!(self.ctx.apply(t), Type::Var(_))) {
                        self.deferred_shapes.push(c);
                    }
                }
                _ => {}
            }
        }
        self.ctx.constraints.extend(still_open);
    }

    /// Whether `id` is a newtype whose wrapped type would unify with `other`,
    /// so a mismatch between them is fixed by wrapping or by `.value`.
    ///
    /// It has to be a trial unify, not `==`: `Vec.new()` into
    /// `type Names = Vec<string>` is still `Vec<_>`, and a newtype declared
    /// above the struct it wraps holds that struct by name. Whatever the trial
    /// binds is thrown away, since the caller is reporting an error anyway.
    fn wraps(&mut self, id: TypeId, other: &Type, span: Span) -> bool {
        let Some(underlying) = self.types.get_nominal_underlying(id).cloned() else {
            return false;
        };
        let substitutions = self.ctx.substitutions.clone();
        let constraints = self.ctx.constraints.len();
        let fits = matches!(self.unify(&underlying, other, span), Ok(_));
        self.ctx.substitutions = substitutions;
        self.ctx.constraints.truncate(constraints);
        fits
    }

    /// A number literal where a type parameter is expected: `let y: T = 5`.
    /// Only a numeric bound gives the literal a way to become a `T`
    /// (type.generics, numeric literals): `Integer`, `Float` or `Numeric` for
    /// `5`, and only `Float` for `5.0`. A `Numeric` may be an `i64`, which a
    /// `0.5` would have been cut down to: `half(5)` with `0.5 * s` gave 2.
    /// Any other `T` may be a `string`.
    fn literal_into_rigid_param(&self, kind: super::inference::LiteralKind, ty: &Type) -> bool {
        let Type::UnresolvedNamed(name) = ty else { return false };
        if !self.types.is_type_param_in_scope(name) {
            return false;
        }
        let accepts = |b: &rask_ast::ty::TypeExpr| match kind {
            super::inference::LiteralKind::Integer => {
                b.is_name("Integer") || b.is_name("Float") || b.is_name("Numeric")
            }
            super::inference::LiteralKind::Float => b.is_name("Float"),
        };
        let fits = self
            .current_type_param_bounds
            .get(name)
            .is_some_and(|bounds| bounds.iter().any(accepts));
        !fits
    }

    /// Inside a generic body a type parameter is one fixed, unknown type. It
    /// equals itself and whatever a variable settles to, and nothing else:
    /// `func f<T>(x: T) -> T { return 5 }` has no `T` for which `5` is one.
    /// Deferring these as "a name that may still resolve" let every such body
    /// through, and native then read an `i64` where a `string` was laid out.
    fn is_rigid_param_mismatch(&self, a: &Type, b: &Type) -> bool {
        let param = |t: &Type| match t {
            Type::UnresolvedNamed(n) if self.types.is_type_param_in_scope(n) => Some(n.clone()),
            _ => None,
        };
        let concrete = |t: &Type| matches!(
            t,
            Type::Unit | Type::Bool | Type::Char | Type::String | Type::Bytes
            | Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
            | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
            | Type::F32 | Type::F64
            | Type::Named(_) | Type::Generic { .. } | Type::Tuple(_) | Type::Array { .. }
            | Type::Fn { .. } | Type::Result { .. } | Type::RawPtr(_)
        );
        match (param(a), param(b)) {
            (Some(x), Some(y)) => x != y,
            (Some(_), None) => concrete(b),
            (None, Some(_)) => concrete(a),
            (None, None) => false,
        }
    }

    /// A primitive on one side and a stdlib container on the other.
    ///
    /// `unify` defers instead of deciding whenever either side is an unresolved
    /// generic, because the name may still resolve — and every deferred `Equal`
    /// that never resolved was dropped here in silence. So this type-checked:
    ///
    /// ```text
    /// let m = Mutex.new(0)
    /// let probe: string = m
    /// ```
    ///
    /// This is deliberately the narrowest pair that can't be anything else. A
    /// primitive and a `Mutex`/`Sender`/`Vec` have no coercion between them in
    /// either direction, so the constraint is a mismatch rather than something
    /// still settling. Two *named* types are left alone — union members, enum
    /// variants, interface objects and nominal aliases all legitimately unify across
    /// names, and judging those from here reported the stdlib's own source as
    /// broken (#730).
    fn primitive_against_container(&self, a: &Type, b: &Type) -> bool {
        let is_primitive = |t: &Type| matches!(
            t,
            Type::Bool | Type::Char | Type::String | Type::Bytes | Type::Unit
            | Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
            | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
            | Type::F32 | Type::F64
        );
        let is_stdlib_container = |t: &Type| match t {
            Type::UnresolvedGeneric { name, .. } => {
                rask_stdlib::mir_metadata::stdlib_type_names().contains(name)
            }
            _ => false,
        };
        (is_primitive(a) && is_stdlib_container(b))
            || (is_stdlib_container(a) && is_primitive(b))
    }

    /// Re-solve method calls that deferred on an unresolved receiver, after
    /// literal defaults have given that receiver a type.
    ///
    /// Errors are reported. These calls used to be dropped in silence, so a
    /// method that doesn't exist on the type the literal defaulted to was
    /// accepted here and failed later — in MIR lowering, in codegen, or not at
    /// all.
    /// Field accesses and `for` items whose receiver or source was still a
    /// variable when the leftovers pass ran. One still open stays queued for
    /// the next round; true when any was solved.
    /// The type a deferred shape constraint is waiting to see settle.
    fn shape_waits_on(c: &TypeConstraint) -> Option<&Type> {
        match c {
            TypeConstraint::HasField { ty, .. } => Some(ty),
            TypeConstraint::ElementOf { container, .. } => Some(container),
            TypeConstraint::Index { object, .. } => Some(object),
            TypeConstraint::Unwrap { value, .. }
            | TypeConstraint::Deref { operand: value, .. }
            | TypeConstraint::Not { operand: value, .. }
            | TypeConstraint::ErrorBranch { value, .. }
            | TypeConstraint::Coerce { value, .. } => Some(value),
            TypeConstraint::OptionalChain { field, .. } => Some(field),
            TypeConstraint::TakePlace { place, .. } => Some(place),
            TypeConstraint::Projection { base, .. } => Some(base),
            TypeConstraint::Lanewise { arg, .. } => Some(arg),
            TypeConstraint::GenericReturn { ret, .. } => Some(ret),
            TypeConstraint::Coalesce { default, .. } => Some(default),
            _ => None,
        }
    }

    fn retry_deferred_shapes(&mut self) -> bool {
        let deferred = std::mem::take(&mut self.deferred_shapes);
        let mut solved = false;
        for constraint in deferred {
            let Some(waits_on) = Self::shape_waits_on(&constraint) else {
                continue;
            };
            match self.ctx.apply(waits_on) {
                Type::Error => continue,
                Type::Var(_) => {
                    self.deferred_shapes.push(constraint);
                    continue;
                }
                _ => {}
            }
            solved = true;
            if let Err(e) = self.solve_constraint(constraint) {
                self.errors.push(e);
            }
        }
        solved
    }

    /// Settle the `??`s still carried with an open operand. First the deferred
    /// operators whose literal `settle_operator_literals` just pinned, since
    /// those are what such an operand is usually waiting on.
    pub(super) fn resolve_carried_coalesce(&mut self) {
        if self.carried_coalesce.is_empty() {
            return;
        }
        for constraint in std::mem::take(&mut self.deferred_methods) {
            if let Err(e) = self.solve_constraint(constraint) {
                self.errors.push(e);
            }
        }
        self.late_coalesce = true;
        self.solve_constraints();
        self.late_coalesce = false;
    }

    /// Give the literals that method calls are waiting on their default, then
    /// resolve those calls, before any other literal defaults.
    ///
    /// `let x = 3.75` then `x.powi(2)` defers on the unsuffixed receiver. The
    /// `2` stays an open literal until the call resolves and meets `exp: i32`.
    /// Defaulting every literal first made the `2` an `i64` on its own, and
    /// the call then failed to take it. It only worked while the default
    /// happened to be `i32` (#1935).
    pub(super) fn settle_literal_receivers(&mut self) {
        let mut receivers = std::collections::HashSet::new();
        for c in &self.deferred_methods {
            if let TypeConstraint::HasMethod { ty, .. } = c {
                if let Type::Var(tail) = self.ctx.apply(ty) {
                    receivers.insert(tail);
                }
            }
        }
        if receivers.is_empty() {
            return;
        }
        let waited_on: std::collections::HashSet<_> = self
            .ctx
            .literal_vars
            .keys()
            .copied()
            .filter(|id| matches!(self.ctx.apply(&Type::Var(*id)), Type::Var(t) if receivers.contains(&t)))
            .collect();
        self.ctx.apply_literal_defaults_where(|id| waited_on.contains(&id));
        self.drain_deferred_methods();
    }

    /// Retry deferred method calls until a round resolves nothing new.
    pub(super) fn drain_deferred_methods(&mut self) {
        // A deferred call can be waiting on another deferred call. The receiver
        // of `"{n.compare(m)}"`'s `to_string` is compare's *result*, which only
        // binds once compare itself resolves — and compare deferred too, since
        // `n` is an unsuffixed literal. One pass took the queue in order, so the
        // `to_string` sitting ahead of its own dependency saw an open receiver,
        // re-deferred, and was dropped: `{n.compare(m)}` type-checked and
        // printed a raw `Ordering` tag (#729). Go round until a pass resolves
        // nothing new.
        //
        // Bounded, and it stops as soon as a round makes no progress — a
        // receiver that is still open then has nothing left to wait for.
        const MAX_ROUNDS: usize = 8;
        for _ in 0..MAX_ROUNDS {
            let deferred = std::mem::take(&mut self.deferred_methods);
            if deferred.is_empty() {
                break;
            }
            let before = deferred.len();
            for constraint in deferred {
                // Still nothing to resolve against. Solving it would file it
                // with the main constraints, which have finished and are never
                // read again, so it stays here for the next round. In
                // `users.map(|u| (0, u.name)).to_map().len()` the `to_map`
                // waits for the `0` to default, and `len` waits for `to_map`:
                // retried before the default landed, `len` went to the main
                // queue and was dropped with it, leaving no dispatch record.
                if let TypeConstraint::HasMethod { ty, .. } = &constraint {
                    if matches!(self.resolve_named(&self.ctx.apply(ty)), Type::Var(_)) {
                        self.deferred_methods.push(constraint);
                        continue;
                    }
                }
                match self.solve_constraint(constraint) {
                    Ok(_) => {}
                    Err(e) => self.errors.push(e),
                }
            }
            if self.deferred_methods.len() >= before {
                break;
            }
        }
    }

    /// Resolve the deferred calls, fields and `for` items whose receiver the
    /// main solve settled, before literals default. In
    /// `mut c = 0; for r in rows.map(|v| v.seq()).flatten() { c += r.len() }`
    /// the `flatten` waits on the closure's return type, `r.len()` waits on
    /// `flatten`, and `c`'s `0` waits on `len`. Left to the retry after
    /// defaults, `c` became an `i64` and `c += r.len()` a mismatch (#2045).
    /// Calls on a still-open receiver stay queued for that retry.
    pub(super) fn settle_deferred_before_defaults(&mut self) {
        const MAX_ROUNDS: usize = 8;
        for _ in 0..MAX_ROUNDS {
            let waiting = self.deferred_methods.len();
            self.drain_deferred_methods();
            let methods_moved = self.deferred_methods.len() < waiting;
            let shapes_moved = self.retry_deferred_shapes();
            if !methods_moved && !shapes_moved {
                break;
            }
            self.solve_constraints();
        }
        // A coercion whose value nothing settled gets the one answer left: into
        // `T?` the value is the payload (#1026), into `any I` it is the
        // interface. Any other has nothing to check.
        //
        // A `*x` whose operand nothing ever described is a raw read: not
        // knowing isn't the same as knowing it's safe.
        let shapes = std::mem::take(&mut self.deferred_shapes);
        for c in shapes {
            match c {
                TypeConstraint::Deref { operand, result, span, in_unsafe, assign_target } => {
                    if !matches!(self.ctx.apply(&operand), Type::Var(_)) {
                        let c = TypeConstraint::Deref { operand, result, span, in_unsafe, assign_target };
                        if let Err(e) = self.solve_constraint(c) {
                            self.errors.push(e);
                        }
                        continue;
                    }
                    self.note_pointer_deref(span, in_unsafe, assign_target);
                    let pointee = self.ctx.fresh_var();
                    let read = self
                        .unify(&operand, &Type::RawPtr(Box::new(pointee.clone())), span)
                        .and_then(|_| self.unify(&result, &pointee, span));
                    if let Err(e) = read {
                        self.errors.push(e);
                    }
                }
                TypeConstraint::Coerce { value, target, span, .. } => {
                    if !matches!(self.ctx.apply(&value), Type::Var(_)) {
                        continue;
                    }
                    let target = self.ctx.apply(&target);
                    if let Some(mut inner) = target.as_option().cloned() {
                        // A number literal is never itself optional, so into
                        // `i64??` it is the innermost payload: `deep(7)` with
                        // `deep(x: i64??)` (t_static_method_args).
                        if let Type::Var(id) = self.ctx.apply(&value) {
                            if self.ctx.literal_vars.contains_key(&id) {
                                while let Some(next) = self.ctx.apply(&inner).as_option().cloned() {
                                    inner = next;
                                }
                            }
                        }
                        // The last answer, so a refusal is the mismatch:
                        // `return k` with `k` an unsuffixed number, into a
                        // `string?` a caller's `?? "x"` asked for. Dropped,
                        // the literal kept no type and both backends read the
                        // number as a string (#3132).
                        if let Err(e) = self.unify(&value, &inner, span) {
                            self.errors.push(e);
                        }
                    } else if let Type::InterfaceObject { interface_name, decl, args } = self.resolve_named(&target) {
                        // A bare literal is a number all the same: it takes
                        // its default type and is boxed as that, as `5 as
                        // i64` would be (#2284).
                        if let Type::Var(id) = self.ctx.apply(&value) {
                            if let Some(&kind) = self.ctx.literal_vars.get(&id) {
                                let ty = self.ctx.literal_default(id, kind);
                                if crate::interfaces::implements_interface_object(&self.types, &ty, &interface_name, decl, &args) {
                                    self.ctx.bind_var(id, ty);
                                    continue;
                                }
                            }
                        }
                        if let Err(e) = self.unify(&target, &value, span) {
                            self.errors.push(e);
                        }
                    }
                }
                c => self.deferred_shapes.push(c),
            }
        }
    }

    pub(super) fn retry_deferred_methods(&mut self) {
        // Methods, fields and `for` items wait on each other: `r.len()` waits
        // on `r`, which waits on the `flatten` call its loop walks. Go round
        // until a round settles no field or item.
        const MAX_ROUNDS: usize = 8;
        for _ in 0..MAX_ROUNDS {
            self.drain_deferred_methods();
            if !self.retry_deferred_shapes() {
                break;
            }
        }
        // A lane-wise call whose arguments nothing ever settled: a vector
        // never comes from a default, so the type argument is the argument
        // type itself.
        for c in std::mem::take(&mut self.deferred_shapes) {
            match c {
                TypeConstraint::Lanewise { param, arg, span, .. } => {
                    if let Err(e) = self.unify(&param, &arg, span) {
                        self.errors.push(e);
                    }
                }
                // A generic call whose callee's return nothing settled: the
                // open return has no parameter names to fill in, so the call
                // shares it.
                TypeConstraint::GenericReturn { ret, result, span, .. } => {
                    if let Err(e) = self.unify(&result, &ret, span) {
                        self.errors.push(e);
                    }
                }
                _ => {}
            }
        }
        // GT7: a call still unsure which conformance it reaches has nothing
        // left to tell it. Dropping it would leave the plain name, which no
        // longer names any body once the methods are filed.
        let mut waiting: Vec<_> = std::mem::take(&mut self.waiting_conformance_calls).into_values().collect();
        waiting.sort_by_key(|(_, _, _, span)| (span.file_id, span.start));
        for (ty, method, candidates, span) in waiting {
            self.errors.push(TypeError::AmbiguousConformanceCall { ty, method, candidates, span });
        }
        // A call on an instance whose argument nothing settled, where that
        // argument picks the block the method comes from: no telling which
        // body runs (#2568).
        for constraint in std::mem::take(&mut self.deferred_methods) {
            if let TypeConstraint::HasMethod { ty, method, span, .. } = &constraint {
                let used_as = format!("`{method}` has a body");
                let (ty, method, span) = (ty.clone(), method.clone(), *span);
                if self.report_unsettled_instance(&ty, std::slice::from_ref(&method), used_as, span) {
                    continue;
                }
            }
            self.deferred_methods.push(constraint);
        }
        // Anything else still deferred has nothing left to wait for. Those
        // were silently dropped before this existed, and reporting them is a
        // separate question from reporting a real no-such-method — leave them.
        self.ctx.constraints.clear();
    }

    /// Is this a type whose identity is settled — something a mismatch can be
    /// judged against? A variable, an error, or a name that isn't a declared or
    /// stdlib type (a type parameter like `T`, `Self`, a `__module_` marker) is
    /// not, and is left alone.
    fn names_a_concrete_type(&self, ty: &Type) -> bool {
        match ty {
            Type::Var(_) | Type::Error => false,
            Type::UnresolvedNamed(name) | Type::UnresolvedGeneric { name, .. } => {
                self.types.type_names.contains_key(name)
                    || self.types.stdlib_type_names.contains_key(name)
                    || rask_stdlib::mir_metadata::stdlib_type_names().contains(name)
            }
            // A wrapper is only as settled as what it wraps.
            Type::RawPtr(inner) | Type::Heap(inner) => self.names_a_concrete_type(inner),
            Type::ArrayView(inner) => self.names_a_concrete_type(inner),
            Type::Result { ok, err } => {
                self.names_a_concrete_type(ok) && self.names_a_concrete_type(err)
            }
            Type::Tuple(elems) => elems.iter().all(|e| self.names_a_concrete_type(e)),
            _ => true,
        }
    }

    /// Same nominal type, whatever the arguments — `Mutex<i64>` vs `Mutex<_>`.
    /// Their arguments unify (or don't) on their own; the names agreeing is
    /// enough to say this isn't the mismatch this pass is looking for.
    fn same_named_type(a: &Type, b: &Type) -> bool {
        if matches!((a, b), (Type::Heap(_), Type::Heap(_))) {
            return true;
        }
        let name_of = |t: &Type| match t {
            Type::UnresolvedNamed(n) => Some(n.clone()),
            Type::UnresolvedGeneric { name, .. } => Some(name.clone()),
            _ => None,
        };
        match (name_of(a), name_of(b)) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        }
    }

    /// Types that legitimately stay unresolved (generic params, placeholders).
    fn is_placeholder_type(ty: &Type) -> bool {
        match ty {
            Type::UnresolvedNamed(name) => {
                name == "Self"
                    || name.starts_with('_')
                    || name.starts_with("__module_")
            }
            Type::Var(_) | Type::Error => true,
            _ => false,
        }
    }

    /// A method a primitive answers: one its conformances require (`add` on
    /// an integer, `compare` on a float) or one its stdlib file declares
    /// (`abs`, `pow`). Read from the declarations, so a float has no
    /// `bit_and` here just as it has none in `stdlib/float.rk` (#813).
    fn is_operator_on_primitive(ty: &Type, method: &str) -> bool {
        let is_primitive = matches!(
            ty,
            Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
            | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
            | Type::F32 | Type::F64 | Type::Bool | Type::Char
        );
        is_primitive
            && (crate::interfaces::primitive_conformances(ty)
                .iter()
                .any(|i| crate::interfaces::interface_requires(i, method))
                || rask_stdlib::has_method(&ty.to_string(), method))
    }

    /// Whether an operator's operand type works with its receiver.
    ///
    /// Mixed signedness is the one deliberate exception (`type.operators/ORD4`),
    /// so any two integers agree. Everything else has to be the same type: a
    /// `char` is a Unicode scalar, not a number, and comparing it to an integer
    /// would answer by code point — which is right for ASCII and silently wrong
    /// for everything else.
    ///
    /// Only asked of two concrete primitives. Anything still settling, or a
    /// named type that might yet resolve, is left to the rest of inference.
    fn operand_agrees(recv: &Type, arg: &Type, method: &str) -> bool {
        // Bit operations and shifts take a count or mask whose width is its own
        // business — `x << 2` is not a claim that both sides are the same type.
        let checked = matches!(
            method,
            "eq" | "ne" | "lt" | "gt" | "le" | "ge" | "compare"
            | "add" | "sub" | "mul" | "div" | "rem" | "pow" | "min" | "max"
        );
        if !checked {
            return true;
        }
        let is_int = |t: &Type| matches!(
            t,
            Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
            | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
        );
        let is_float = |t: &Type| matches!(t, Type::F32 | Type::F64);
        let is_concrete_primitive = |t: &Type| is_int(t) || is_float(t)
            || matches!(t, Type::Bool | Type::Char | Type::String | Type::Bytes);

        if !is_concrete_primitive(recv) || !is_concrete_primitive(arg) {
            return true;
        }
        if is_int(recv) && is_int(arg) {
            return true;
        }
        if is_float(recv) && is_float(arg) {
            return true;
        }
        recv == arg
    }

    pub(super) fn solve_constraint(&mut self, constraint: TypeConstraint) -> Result<bool, TypeError> {
        match constraint {
            TypeConstraint::Equal(t1, t2, span) => self.unify(&t1, &t2, span),
            TypeConstraint::Lanewise { param, arg, call, span } => match self.ctx.apply(&arg) {
                Type::SimdVector { elem, .. } => {
                    self.lanewise_calls.insert(call);
                    self.unify(&param, &elem, span)
                }
                // Still open: wait, even in the final pass. The arguments may be
                // an element (`min(vs[0], vs[1])`) or closure parameters that
                // settle only in the retry after literal defaults, and deciding
                // now made `T` the vector, which has no `Comparable`. What is
                // still open when the retries end is settled in
                // `retry_deferred_methods`.
                Type::Var(_) => {
                    self.ctx.add_constraint(TypeConstraint::Lanewise { param, arg, call, span });
                    Ok(false)
                }
                _ => self.unify(&param, &arg, span),
            },
            TypeConstraint::GenericReturn { ret, args, result, span } => match self.ctx.apply(&ret) {
                // Still open, even in the final pass: the callee's return may
                // settle only when its per-call copies are checked.
                Type::Var(_) => {
                    self.ctx.add_constraint(TypeConstraint::GenericReturn { ret, args, result, span });
                    Ok(false)
                }
                settled => {
                    let subst: std::collections::HashMap<&str, Type> =
                        args.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
                    self.unify(&result, &Self::substitute_type_params(&settled, &subst), span)
                }
            },
            TypeConstraint::Projection { base, bound, args, assoc, result, span } => {
                let base_ty = self.resolve_named(&self.ctx.apply(&base));
                let arg_tys: Vec<(String, Type)> = args
                    .iter()
                    .map(|(p, t)| (p.clone(), self.resolve_named(&self.ctx.apply(t))))
                    .collect();
                let open = matches!(base_ty, Type::Var(_))
                    || arg_tys.iter().any(|(p, t)| t.has_unsolved_var() && bound.mentions(&|n| n == p));
                if open {
                    self.ctx.add_constraint(TypeConstraint::Projection { base, bound, args, assoc, result, span });
                    return Ok(false);
                }
                let applied = bound.substitute(&|n| {
                    arg_tys
                        .iter()
                        .find(|(p, _)| p == n)
                        .map(|(_, t)| self.types.written(t))
                });
                match self.types.project(&base_ty, &applied, &assoc) {
                    Some(t) => {
                        let t = self.resolve_named(&t);
                        self.unify(&result, &t, span)
                    }
                    // No such conformance: the bound check reports that. Leave
                    // the projection as written so anything else names it.
                    None => self.unify(
                        &result,
                        &Type::Assoc { base: Box::new(base_ty), name: assoc },
                        span,
                    ),
                }
            }
            TypeConstraint::HasField {
                ty,
                field,
                expected,
                span,
                self_type,
                through_chain,
            } => {
                let ty = if through_chain {
                    let settled = self.resolve_named(&self.ctx.apply(&ty));
                    match settled {
                        Type::Var(_) => {
                            self.ctx.add_constraint(TypeConstraint::HasField {
                                ty: settled,
                                field,
                                expected,
                                span,
                                self_type,
                                through_chain,
                            });
                            return Ok(false);
                        }
                        Type::Error => settled,
                        _ => match settled.as_option() {
                            // `?.` unwraps one layer at run time, so a payload
                            // that is itself optional has no fields (OPT19).
                            Some(payload) if payload.is_option() => {
                                self.poison(&expected);
                                return Err(TypeError::WrapperFieldCut {
                                    field,
                                    receiver: payload.clone(),
                                    chained: true,
                                    span,
                                });
                            }
                            Some(payload) => payload.clone(),
                            // `T or E` has no `?.` either; `resolve_field` reports it.
                            None if matches!(settled, Type::Result { .. }) => settled,
                            // `?.` is for optionals (OPT3). On a plain value
                            // native read the field and the interpreter failed
                            // at run time.
                            None => {
                                self.poison(&expected);
                                return Err(TypeError::TryOnNonResult { found: settled, op: "?.", span });
                            }
                        },
                    }
                } else {
                    ty
                };
                // A read that failed was reported here; its result is an
                // error, not an open variable to report again (#1485).
                let result = expected.clone();
                self.resolve_field(ty, field, expected, span, self_type)
                    .inspect_err(|_| { self.poison(&result); })
            }
            TypeConstraint::HasMethod {
                ty,
                method,
                args,
                ret,
                span,
                call_node,
            } => {
                // Same for a call that failed.
                let result = ret.clone();
                self.resolve_method(ty, method, args, ret, span, call_node)
                    .inspect_err(|_| { self.poison(&result); })
            }
            TypeConstraint::Coerce {
                value,
                target,
                site,
                value_node,
                span,
            } => self.resolve_coercion(value, target, site, value_node, span),
            TypeConstraint::TypePatternMatches {
                scrutinee,
                narrow_ty,
                bound,
                ty_name,
                span,
            } => self.resolve_type_pattern(scrutinee, narrow_ty, bound, ty_name, span),

            TypeConstraint::Unwrap { value, result, span } => {
                self.resolve_unwrap(value, result, span)
            }

            TypeConstraint::Deref { operand, result, span, in_unsafe, assign_target } => {
                self.resolve_deref(operand, result, span, in_unsafe, assign_target)
            }

            TypeConstraint::Not { operand, result, span } => {
                self.resolve_not(operand, result, span)
            }

            TypeConstraint::ErrorBranch { value, result, span } => {
                self.resolve_error_branch(value, result, span)
            }

            TypeConstraint::Index { object, index, result, span } => {
                self.resolve_index(object, index, result, span)
            }

            TypeConstraint::OptionalChain { field, result, span } => {
                self.resolve_optional_chain(field, result, span)
            }

            TypeConstraint::Coalesce { node, default_node, value, default, result, value_span, default_span, span } => {
                self.resolve_coalesce(node, default_node, value, default, result, value_span, default_span, span)
            }

            TypeConstraint::TakePlace { place, result, span } => {
                self.resolve_take_place(place, result, span)
            }

            TypeConstraint::ElementOf { container, elem, node, span } => {
                self.in_written_scope(Some(node), |this| this.resolve_element_of(container, elem, node, span))
            }

            TypeConstraint::CollectionLiteral { literal, elems, span } => {
                self.resolve_collection_literal(literal, elems, span)
            }
        }
    }

    /// Put a deferred literal's elements into the collection its slot turned
    /// out to be. Waits while the slot is still a variable.
    fn resolve_collection_literal(
        &mut self,
        literal: Type,
        elems: Vec<LiteralElem>,
        span: Span,
    ) -> Result<bool, TypeError> {
        let shape = self.resolve_named(&self.ctx.apply(&literal));
        let slot = match &shape {
            Type::Var(_) => {
                self.ctx.add_constraint(TypeConstraint::CollectionLiteral { literal, elems, span });
                return Ok(false);
            }
            Type::Error => return Ok(false),
            Type::Array { elem, len } if len.known() == Some(elems.len()) => (**elem).clone(),
            // `[i64; N]` at a call: the literal says what `N` is.
            Type::Array { elem, len: ArrayLen::Of(n) } => {
                if self.unify(n, &Type::Len(elems.len()), span).is_err() {
                    return Err(self.literal_mismatch(shape.clone(), &elems, span));
                }
                (**elem).clone()
            }
            Type::Generic { base, args } if self.types.type_name(*base) == "Vec" => {
                match args.first() {
                    Some(GenericArg::Type(t)) => (**t).clone(),
                    _ => return Err(self.literal_mismatch(shape.clone(), &elems, span)),
                }
            }
            Type::UnresolvedGeneric { name, args } if name == "Vec" => match args.first() {
                Some(GenericArg::Type(t)) => (**t).clone(),
                _ => return Err(self.literal_mismatch(shape.clone(), &elems, span)),
            },
            _ => return Err(self.literal_mismatch(shape.clone(), &elems, span)),
        };
        for elem in elems {
            if elem.nested {
                // A nested literal fills the present side of an optional slot,
                // the same as `infer_expr_expecting` peels one.
                let want = match self.ctx.apply(&slot).as_option() {
                    Some(inner) => inner.clone(),
                    None => slot.clone(),
                };
                self.unify(&elem.ty, &want, elem.span)?;
            } else {
                self.resolve_coercion(
                    elem.ty,
                    slot.clone(),
                    CoercionSite::CollectionElement,
                    None,
                    elem.span,
                )?;
            }
        }
        Ok(true)
    }

    /// The fixed array a deferred literal is on its own, for a mismatch.
    fn literal_mismatch(&mut self, expected: Type, elems: &[LiteralElem], span: Span) -> TypeError {
        let elem = match elems.first() {
            Some(e) => self.ctx.apply(&e.ty),
            None => self.ctx.fresh_var(),
        };
        TypeError::Mismatch {
            expected,
            found: Type::Array { elem: Box::new(elem), len: elems.len().into() },
            span,
            convert: Default::default(),
        }
    }

    /// The deferred literals nothing ever gave a slot to. Each becomes the fixed
    /// array its elements make, which is what it would have been without a
    /// slot to wait for. Runs once, after solving and before literal defaults,
    /// so the elements' own literals still default inside the array.
    pub(super) fn settle_collection_literals(&mut self) {
        let constraints = std::mem::take(&mut self.ctx.constraints);
        let mut rest = Vec::new();
        let mut settled_any = false;
        for constraint in constraints {
            let TypeConstraint::CollectionLiteral { literal, elems, span } = constraint else {
                rest.push(constraint);
                continue;
            };
            settled_any = true;
            if !matches!(self.ctx.apply(&literal), Type::Var(_)) {
                if let Err(e) = self.resolve_collection_literal(literal, elems, span) {
                    self.errors.push(e);
                }
                continue;
            }
            let types: Vec<Type> = elems.iter().map(|e| e.ty.clone()).collect();
            let elem = match types.first() {
                None => self.ctx.fresh_var(),
                Some(first) => self.widest_integer(&types).unwrap_or_else(|| first.clone()),
            };
            for e in &elems {
                if let Err(err) = self.unify(&elem, &e.ty, e.span) {
                    self.errors.push(err);
                }
            }
            let own = Type::Array { elem: Box::new(elem), len: elems.len().into() };
            if let Err(err) = self.unify(&literal, &own, span) {
                self.errors.push(err);
            }
        }
        self.ctx.constraints.extend(rest);
        if settled_any {
            self.solve_constraints();
        }
    }

    /// The element type of an iterated container, once the container is known.
    ///
    /// A chain head the loop doesn't walk itself — `Set`, where `Vec` and `Map`
    /// are walked inline (SEQ5) — is walked through its `as_sequence()`, which
    /// gets written around the loop's source (SEQ48). The checker used to
    /// leave its element open, and both backends then failed on the loop.
    fn resolve_element_of(
        &mut self,
        container: Type,
        elem: Type,
        node: rask_ast::NodeId,
        span: Span,
    ) -> Result<bool, TypeError> {
        let resolved = self.ctx.apply(&container);
        if matches!(resolved, Type::Var(_)) {
            self.ctx.add_constraint(TypeConstraint::ElementOf { container, elem, node, span });
            return Ok(false);
        }
        match self.container_elem_type(&resolved) {
            // The item is the element itself, so the two match exactly: a body
            // that pinned the item to `i32` before an `i64` source settled
            // would read each element at the wrong width.
            ContainerElem::Known(found) => match self.unify(&elem, &found, span) {
                Ok(_) => Ok(true),
                // The body pinned the item before the source settled, so a plain
                // mismatch would name the use's type as what the loop expects.
                Err(TypeError::Mismatch { .. }) => Err(TypeError::LoopItemMismatch {
                    yields: self.ctx.apply(&found),
                    used_as: self.ctx.apply(&elem),
                    span,
                }),
                Err(e) => Err(e),
            },
            ContainerElem::Deferred => {
                if let Some(seq) = self.chain_head_sequence(&resolved, node, span)? {
                    self.ctx.add_constraint(TypeConstraint::ElementOf { container: seq, elem, node, span });
                }
                Ok(true)
            }
            ContainerElem::NotIterable => Err(TypeError::NotIterable {
                found: self.nameable(&resolved),
                shape: if matches!(&resolved, Type::UnresolvedNamed(_)) {
                    super::errors::NotIterableShape::TypeParam { source: self.loop_sources.get(&node).cloned() }
                } else if resolved.heap_payload().is_some() {
                    super::errors::NotIterableShape::Heap { source: self.loop_sources.get(&node).cloned() }
                } else if self.channel_element_type(&resolved).is_some() {
                    super::errors::NotIterableShape::ChannelEnd
                } else {
                    super::errors::NotIterableShape::Value
                },
                span,
            }),
        }
    }

    /// Do these two name the same type, ignoring type arguments?
    ///
    /// Only useful when one side has none: a pattern written `CasFailed`
    /// against a `CasFailed<i64>` branch. Two *different* instantiations would
    /// both answer true here, which is why the caller requires exactly one
    /// branch to match.
    pub(super) fn same_type_head(&self, a: &Type, b: &Type) -> bool {
        let head = |t: &Type| -> Option<String> {
            match t {
                Type::Named(id) | Type::Generic { base: id, .. } => {
                    Some(self.types.type_name(*id))
                }
                Type::UnresolvedNamed(n) => Some(n.clone()),
                Type::UnresolvedGeneric { name, .. } => Some(name.clone()),
                _ => None,
            }
        };
        let bare = |t: &Type| matches!(t, Type::Named(_) | Type::UnresolvedNamed(_));
        // One side written bare, the other generic — otherwise this is either
        // an exact match (already handled) or a genuine mismatch.
        if bare(a) == bare(b) {
            return false;
        }
        match (head(a), head(b)) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        }
    }

    /// ER27: verify that `narrow_ty` matches either the ok or err branch of
    /// the scrutinee's `T or E` type. Defer if scrutinee is still unresolved.
    fn resolve_type_pattern(
        &mut self,
        scrutinee: Type,
        narrow_ty: Type,
        bound: Option<Type>,
        ty_name: String,
        span: Span,
    ) -> Result<bool, TypeError> {
        // The binding takes the branch the test picked; on a test that can't
        // pick one, the named type, so the error isn't followed by more.
        let bind = |this: &mut Self, picked: &Type| -> Result<(), TypeError> {
            match &bound {
                Some(b) => this.unify(b, picked, span).map(|_| ()),
                None => Ok(()),
            }
        };
        let resolved = self.ctx.apply(&scrutinee);
        let narrow_applied = super::check_pattern::normalize_type(
            &self.ctx.apply(&narrow_ty),
            &self.types,
        );
        match &resolved {
            Type::Result { .. } => {
                // Every branch the scrutinee could hold — a flat `T? or E`
                // offers `T`, `none` and `E` (OPT30).
                let branches = super::check_pattern::two_branch_leaves(
                    &mut self.ctx,
                    &self.types,
                    &resolved,
                );
                // Exactly one open branch could be the pattern's type and no
                // branch is it: the pattern names that one. `"42".parse<i32>()
                // is i32` pins the ok side that way, instead of failing on a
                // type nothing had fixed yet, and `Vec<string> as v` against
                // `Vec<?T> or Bad` settles `?T` (#2719).
                let unresolved: Vec<Type> = branches
                    .iter()
                    .filter(|b| open_branch_could_be(b, &narrow_applied))
                    .cloned()
                    .collect();
                // A generic branch named without its arguments. `T or
                // CasFailed<T>` is matched `CasFailed as e` in mem.atomics's
                // own example, and repeating the payload type at the pattern
                // adds nothing — there is only one branch it could mean. Bind
                // the pattern to the whole branch so `e.found` still resolves.
                if !branches.contains(&narrow_applied) {
                    let heads: Vec<Type> = branches
                        .iter()
                        .filter(|b| self.same_type_head(b, &narrow_applied))
                        .cloned()
                        .collect();
                    if heads.len() == 1 {
                        bind(self, &heads[0])?;
                        return Ok(true);
                    }
                }
                if !branches.contains(&narrow_applied) && unresolved.len() == 1 {
                    self.unify(&unresolved[0], &narrow_applied, span)?;
                    bind(self, &narrow_applied)?;
                    return Ok(true);
                }
                if !branches.contains(&narrow_applied) && !unresolved.is_empty() {
                    self.ctx.add_constraint(TypeConstraint::TypePatternMatches {
                        scrutinee,
                        narrow_ty,
                        bound,
                        ty_name,
                        span,
                    });
                    return Ok(false);
                }
                bind(self, &narrow_applied)?;
                if !branches.contains(&narrow_applied) {
                    Err(TypeError::TypePatternNotResult { ty_name, found: resolved, span })
                } else {
                    Ok(true)
                }
            }
            Type::Var(_) => {
                // Still unresolved — re-queue and try again later.
                self.ctx.add_constraint(TypeConstraint::TypePatternMatches {
                    scrutinee,
                    narrow_ty,
                    bound,
                    ty_name,
                    span,
                });
                Ok(false)
            }
            // A bare name checked before its scrutinee was known: once it's
            // an enum declaring that variant, the name was a variant test.
            Type::Named(id) | Type::Generic { base: id, .. }
                if matches!(
                    self.types.get(*id),
                    Some(TypeDef::Enum { variants, .. }) if variants.iter().any(|(v, _)| *v == ty_name)
                ) =>
            {
                bind(self, &narrow_applied)?;
                Ok(true)
            }
            _ => {
                bind(self, &narrow_applied)?;
                Err(TypeError::TypePatternNotResult { ty_name, found: resolved, span })
            }
        }
    }

    /// ER14a: settle `value ?? default` once the right side's shape is known.
    ///
    /// Three cases, in order: a divergence collapses to the payload; a still-
    /// wrapped right side with the same success type keeps the shape and the
    /// chain carries on; a bare success value collapses. Only the second one
    /// needs the left side, and only to tell a chain from a layer collapse
    /// (`T??` fed a `T?`, OPT30) — unresolved, the chain reading wins.
    /// `x!` yields the success payload of `x`. Both shapes read the same way —
    /// `T?` is a `Result` whose error side is `none` — so the ok side is the
    /// answer for either. Defers while the operand is still a variable.
    /// ER2: settle an `ensure … catch e =>` binding once the body's type is known.
    ///
    /// An infallible body has no error branch and the handler can never run, so
    /// the binding is left as its own free variable rather than reported — ER1
    /// already says a cleanup result is ignored by default, and a `T` body with a
    /// handler is a redundant handler, not a type error.
    fn resolve_error_branch(
        &mut self,
        value: Type,
        result: Type,
        span: Span,
    ) -> Result<bool, TypeError> {
        match self.ctx.apply(&value) {
            Type::Result { err, .. } => {
                self.unify(&result, &err, span)?;
                Ok(true)
            }
            Type::Var(_) => {
                self.ctx.add_constraint(TypeConstraint::ErrorBranch { value, result, span });
                Ok(false)
            }
            _ => Ok(true),
        }
    }

    fn resolve_unwrap(
        &mut self,
        value: Type,
        result: Type,
        span: Span,
    ) -> Result<bool, TypeError> {
        let val = self.ctx.apply(&value);
        match &val {
            Type::Result { ok, .. } => {
                self.unify(&result, ok, span)?;
                Ok(true)
            }
            // Not settled yet — come back once the operand resolves.
            Type::Var(_) => {
                self.ctx.add_constraint(TypeConstraint::Unwrap { value, result, span });
                Ok(false)
            }
            // `!` on something that can't fail or be absent. The direct arm in
            // check_expr already reports this when the type is known up front;
            // this catches the case that only resolved later.
            Type::Error => Ok(true),
            other => Err(TypeError::Mismatch {
                expected: Type::option(self.ctx.fresh_var()),
                found: other.clone(),
                span,
                convert: Default::default(),
            }),
        }
    }

    /// Settle `!operand` once the operand's type is known. A mask negates
    /// lane by lane (type.simd/K2); anything else is a `bool`. `T?` doesn't
    /// coerce to `T` (OPT5), so a `bool?` is refused rather than lifted —
    /// there's no telling "negate the payload" from "test for absence".
    pub(super) fn resolve_not(&mut self, operand: Type, result: Type, span: Span) -> Result<bool, TypeError> {
        let resolved = self.ctx.apply(&operand);
        match &resolved {
            Type::Var(_) if !self.final_shape_pass => {
                self.ctx.add_constraint(TypeConstraint::Not { operand, result, span });
                Ok(false)
            }
            Type::SimdVector { elem, .. } if matches!(self.ctx.apply(elem), Type::Bool | Type::Var(_)) => {
                self.unify(elem, &Type::Bool, span)?;
                self.unify(&result, &resolved, span)
            }
            t if t.is_option() => {
                self.unify(&result, &Type::Bool, span)?;
                Err(TypeError::NotOnOptional { found: resolved, span })
            }
            // Nothing ever said otherwise: `!` is about bools.
            _ => {
                self.unify(&result, &Type::Bool, span)?;
                self.unify(&Type::Bool, &operand, span)
            }
        }
    }

    /// Settle `*operand` once the operand's type is known (#1700).
    fn resolve_deref(
        &mut self,
        operand: Type,
        result: Type,
        span: Span,
        in_unsafe: bool,
        assign_target: bool,
    ) -> Result<bool, TypeError> {
        let resolved = self.ctx.apply(&operand);
        let pointee = match &resolved {
            t if t.heap_payload().is_some() => t.heap_payload().expect("just checked").clone(),
            Type::RawPtr(inner) => {
                self.note_pointer_deref(span, in_unsafe, assign_target);
                (**inner).clone()
            }
            // Still open: wait. The operand may be a call to an unannotated
            // function whose copy is only checked once every body has been
            // walked, so the end of this body is too early to give up on it.
            // `let b = make(5); *b` with `func make(n) { return Heap(n) }`
            // guessed a raw pointer here and the copy's `Heap<i64>` return
            // then clashed with `*_` (#3090). What nothing ever settles gets
            // the raw-read answer in `settle_deferred_before_defaults`.
            Type::Var(_) => {
                self.ctx.add_constraint(TypeConstraint::Deref {
                    operand,
                    result,
                    span,
                    in_unsafe,
                    assign_target,
                });
                return Ok(false);
            }
            t if matches!(t.as_option(), Some(Type::RawPtr(_))) => {
                let inner = match t.as_option() {
                    Some(Type::RawPtr(inner)) => (**inner).clone(),
                    _ => unreachable!("matched above"),
                };
                self.errors.push(TypeError::DerefOptionalPointer { found: t.clone(), span });
                inner
            }
            // `*` on an `Owned<T>` or a plain value borrows it as is.
            _ => resolved.clone(),
        };
        self.unify(&result, &pointee, span)?;
        Ok(true)
    }

    /// A read through a raw pointer: audited, and an error outside `unsafe`.
    /// `*p = v` is reported by the assignment as a write, so not here.
    pub(super) fn note_pointer_deref(&mut self, span: Span, in_unsafe: bool, assign_target: bool) {
        if assign_target {
            return;
        }
        self.unsafe_ops.push((span, super::UnsafeCategory::PointerDeref));
        if !in_unsafe {
            self.errors.push(TypeError::UnsafeRequired {
                operation: "pointer dereference".to_string(),
                span,
            });
        }
    }

    /// OPT32: settle `take <place>` once the place's type is known.
    ///
    /// A place that is always there has no absent branch to leave behind, which
    /// is the whole mechanism — so it's rejected, naming the place's real type.
    /// The walk can't do this: the place is usually a field, and its type comes
    /// from a constraint of its own.
    fn resolve_take_place(
        &mut self,
        place: Type,
        result: Type,
        span: Span,
    ) -> Result<bool, TypeError> {
        let resolved = self.ctx.apply(&place);
        if resolved.is_option() {
            self.unify(&result, &resolved, span)?;
            return Ok(true);
        }
        match &resolved {
            Type::Var(_) => {
                self.ctx.add_constraint(TypeConstraint::TakePlace { place, result, span });
                Ok(false)
            }
            // Already poisoned by whatever produced the place. One diagnostic
            // for one mistake.
            Type::Error => Ok(true),
            other => {
                if let Type::Var(id) = self.ctx.apply(&result) {
                    self.ctx.bind_var(id, Type::Error);
                }
                Err(TypeError::TakeOnNonOptional { found: other.clone(), span })
            }
        }
    }

    /// Settle `object[index]` once the container's shape is known. Defers while
    /// the container is still a variable — a container behind a struct field only
    /// gets its type when that field's own constraint resolves.
    /// `a?.b` — the chain's result once `b`'s type is known.
    ///
    /// A field that is already optional stays one layer deep; anything else
    /// gains the layer the chain adds. Deferred rather than decided at the
    /// access, because at that point the field's type is a bare variable and
    /// the answer would always be "not an option" (#938).
    fn resolve_optional_chain(
        &mut self,
        field: Type,
        result: Type,
        span: Span,
    ) -> Result<bool, TypeError> {
        let field = self.ctx.apply(&field);
        // Still open — nothing to decide from. Re-defer; the bounded retry
        // gives it one more chance, and a variable that never settles is
        // reported by the leftover-constraint pass like any other.
        if matches!(field, Type::Var(_)) {
            self.ctx.add_constraint(TypeConstraint::OptionalChain {
                field,
                result,
                span,
            });
            return Ok(false);
        }
        let chained = if field.is_option() { field } else { Type::option(field) };
        self.unify(&result, &chained, span)
    }

    fn resolve_index(
        &mut self,
        object: Type,
        index: Type,
        result: Type,
        span: Span,
    ) -> Result<bool, TypeError> {
        let obj = self.ctx.apply(&object);
        if matches!(obj, Type::Var(_)) {
            self.ctx.add_constraint(TypeConstraint::Index { object, index, result, span });
            return Ok(false);
        }
        if matches!(obj, Type::RawPtr(_)) && !self.ptr_method_sites.get(&span).copied().unwrap_or(true) {
            return Err(TypeError::UnsafeRequired {
                operation: "indexing a pointer".to_string(),
                span,
            });
        }
        let progressed = match self.index_result_type(&obj) {
            Some(elem) => {
                self.unify(&result, &elem, span)?;
                true
            }
            // A container with no element type to read — an unparameterized
            // generic, say. Nothing to say about the result type.
            None => false,
        };
        // #310 polices the *index* type, but it ran at the index site with the
        // container still a variable, so it classified nothing and a field-reached
        // index went unchecked — `self.rows["nope"]` on a `Vec<Row>` field passed.
        // The container is known now, and `validate_pending_index` runs after the
        // solver, so registering here still lands in time.
        self.check_index_types(&obj, &index, span);
        Ok(progressed)
    }

    /// Could the left side of a `??` be absent?
    ///
    /// True for the optional shape, for a `T or E` (ER12 rejects that one at
    /// the `??` itself, with advice about `catch` — this isn't the place to
    /// re-answer it), and for anything not yet known. False only when the value
    /// is a settled type that is always there.
    pub(super) fn coalesce_operand_can_be_absent(&self, ty: &Type) -> bool {
        match ty {
            Type::Result { .. } => true,
            Type::Heap(inner) => self.coalesce_operand_can_be_absent(inner),
            // Nothing pinned it yet, or it's already poisoned by an earlier
            // error. Neither is a reason to add a second diagnostic. An interface
            // object is in the same class: the concrete type behind it is what
            // decides, and it isn't known here.
            Type::Var(_)
            | Type::Error
            | Type::Never
            | Type::UnresolvedNamed(_)
            | Type::UnresolvedGeneric { .. }
            | Type::InterfaceObject { .. } => true,
            // `Option<T>` written the long way, or a bare `none`.
            Type::None => true,
            Type::Named(id) => Some(*id) == self.types.get_option_type_id(),
            Type::Generic { base, .. } => Some(*base) == self.types.get_option_type_id(),
            _ => false,
        }
    }

    fn resolve_coalesce(
        &mut self,
        node: rask_ast::NodeId,
        default_node: rask_ast::NodeId,
        value: Type,
        default: Type,
        result: Type,
        value_span: Span,
        default_span: Span,
        span: Span,
    ) -> Result<bool, TypeError> {
        let def = self.ctx.apply(&default);
        // An unsuffixed number on the right (`?? -1`) is a variable that nothing
        // else will ever pin — literal defaulting is the only thing that settles
        // it, and that runs after the last solve, by which point a deferred
        // constraint has been dropped. So `v.first() ?? -1` left its binding with
        // no type at all (#620). Fall through instead: the literal, the operand's
        // success type and the result all tie to one variable, and defaulting
        // lands on it. Any other variable can still be pinned by something later,
        // so those keep deferring.
        let def_is_bare_literal = match def {
            Type::Var(id) => {
                self.ctx.is_integer_literal_var(id) || self.ctx.is_float_literal_var(id)
            }
            _ => false,
        };
        if matches!(def, Type::Var(_)) && !def_is_bare_literal {
            self.ctx.add_constraint(TypeConstraint::Coalesce { node, default_node, value, default, result, value_span, default_span, span });
            return Ok(false);
        }
        // An operand that is itself an unsuffixed number is never absent.
        if let Type::Var(id) = self.ctx.apply(&value) {
            if self.ctx.is_integer_literal_var(id) || self.ctx.is_float_literal_var(id) {
                let _ = self.unify(&result, &value, span);
                self.pending_literal_coalesce.push((node, value, value_span, default_span, span));
                return Ok(true);
            }
        }
        // An operand still open has its answer coming, and it can come late:
        // `m.modify_with_default(…, |v| { return v + 1 })` returns what the
        // closure does, and `v + 1` waits on its literal until the whole
        // program is walked. Committing the operand to `<literal> or _` here
        // turned `?? -1` on that plain `i64` into "expected `i32 or _`",
        // reported on an earlier line that had touched the map's value type,
        // instead of telling the `??` its operand can't be absent (#1290).
        // So the constraint is carried from solve to solve, and only takes the
        // literal's shape if nothing ever settles it.
        if def_is_bare_literal
            && !self.late_coalesce
            && matches!(self.ctx.apply(&value), Type::Var(_))
        {
            let waiting = TypeConstraint::Coalesce { node, default_node, value, default, result, value_span, default_span, span };
            if self.final_shape_pass {
                self.carried_coalesce.push(waiting);
            } else {
                self.ctx.add_constraint(waiting);
            }
            return Ok(false);
        }

        // A diverging right side contributes no type of its own, so the result
        // can only come from the left — and if the left hasn't resolved yet,
        // there's nothing to take. Going ahead anyway bound the left to a shape
        // whose payload was a fresh variable that nothing would ever fill, so
        // `let v = try t.lookup(key) ?? continue` came out un-inferrable however
        // `lookup` later resolved (#620 family).
        if matches!(def, Type::Never) && matches!(self.ctx.apply(&value), Type::Var(_)) {
            self.ctx.add_constraint(TypeConstraint::Coalesce { node, default_node, value, default, result, value_span, default_span, span });
            return Ok(false);
        }

        // What the left side's success branch has to be, and what the whole
        // expression produces.
        let (want_ok, produces) = match &def {
            Type::Never => {
                let payload = self.ctx.fresh_var();
                (payload.clone(), payload)
            }
            Type::Result { ok: def_ok, .. } => {
                let val = self.ctx.apply(&value);
                let collapses = match &val {
                    Type::Result { ok, .. } => {
                        let val_ok = super::check_pattern::normalize_type(&self.ctx.apply(ok), &self.types);
                        let def_norm = super::check_pattern::normalize_type(&def, &self.types);
                        if matches!(val_ok, Type::Var(_)) {
                            false
                        } else if val_ok == def_norm {
                            true
                        } else {
                            // A fallback whose payload is still open — a bare
                            // `none` — fits the operand's payload slot when that
                            // slot is itself optional: `x ?? none` on an `i64??`
                            // is the inner absent and gives `i64?`. Read as the
                            // outer absent instead, it would hand back `x`
                            // unchanged, which no one writes a `??` for (#2233).
                            let def_payload_open = def
                                .as_option()
                                .is_some_and(|p| matches!(self.ctx.apply(p), Type::Var(_)));
                            def_payload_open && val_ok.as_option().is_some()
                        }
                    }
                    _ => false,
                };
                if collapses {
                    (def.clone(), def.clone())
                } else {
                    self.fallback_keeps_shape.insert(node);
                    ((**def_ok).clone(), def.clone())
                }
            }
            // An erased payload is what the expression produces, and the
            // default is boxed into it. Typed as the default's own struct,
            // `f.maybe(1) ?? Tag(…)` read the present branch's box as a `Tag`.
            other => match self.ctx.apply(&value) {
                Type::Result { ok, .. } if matches!(self.ctx.apply(&ok), Type::InterfaceObject { .. }) => {
                    let payload = self.ctx.apply(&ok);
                    (payload.clone(), payload)
                }
                // `x ?? 5` on an `i64??` removes one layer, so it gives `i64?`
                // and the fallback widens into that. Taking the fallback's
                // own type asked the operand to be an `i64?` (#2246). The
                // fallback still has to be the inner payload; a bare literal
                // takes its type from there.
                Type::Result { ok, .. }
                    if self.ctx.apply(&ok).as_option().is_some() && other.as_option().is_none() =>
                {
                    let payload = self.ctx.apply(&ok);
                    let inner = payload.as_option().cloned().expect("checked in the guard");
                    self.unify(&inner, other, default_span)?;
                    (payload.clone(), payload)
                }
                // A narrower integer fallback widens into the payload (CV1a):
                // `m.get(k) ?? a` with `a: i32` on an `i64?` gives an `i64`.
                // MIR converts the fallback at its own node.
                Type::Result { ok, .. }
                    if Self::is_integer_widening(other, &self.ctx.apply(&ok)) && self.ctx.apply(&ok) != *other =>
                {
                    let payload = self.ctx.apply(&ok);
                    self.arm_widenings.entry(default_node).or_insert_with(|| payload.clone());
                    (payload.clone(), payload)
                }
                _ => (other.clone(), other.clone()),
            },
        };

        // OPT3/OPT11: `??` supplies the branch a `T?` has and nothing else
        // does. A left side that's always present has no branch to supply, and
        // the unify below can only report that as a shape mismatch — "expected
        // `i64`, found `i32 or _`", which names the compiler's own rewrite and
        // then advises changing the type to what it already is (#645).
        //
        // Checked here rather than at the `??` because the operand's type often
        // isn't known there: `m[key]` waits on a deferred Index constraint.
        // Anything still open is left alone — it can still turn out optional.
        let resolved_value = self.ctx.apply(&value);

        // ER12, the same check `??` makes at inference and for the same reason
        // it's repeated here: a generic call's error side is still a variable
        // when the operand is first seen, so `text.parse<i64>() ?? 3` slipped
        // through and dropped the `ParseError` in silence (#1250). By now the
        // call is instantiated and the branch has a name.
        if let Type::Result { err, .. } = &resolved_value {
            if **err != Type::None && !matches!(**err, Type::Var(_) | Type::Error) {
                self.errors.push(TypeError::CoalesceOnResult {
                    found: resolved_value.clone(),
                    span,
                });
                if let Type::Var(id) = self.ctx.apply(&result) {
                    self.ctx.bind_var(id, Type::Error);
                }
                return Ok(true);
            }
        }

        if !self.coalesce_operand_can_be_absent(&resolved_value) {
            self.errors.push(TypeError::CoalesceOnNonOptional {
                found: resolved_value,
                from_index: self.coalesce_index_operands.contains(&node),
                value_span,
                default_span,
                span,
            });
            // Poison the result rather than leaving it open. Returning the
            // error and stopping left the binding with no type, so one wrong
            // `??` also reported "couldn't work out the type of `v`" — a second
            // diagnostic for a problem the first one already explained.
            if let Type::Var(id) = self.ctx.apply(&result) {
                self.ctx.bind_var(id, Type::Error);
            }
            return Ok(true);
        }

        // The error side stays free so both shapes fit: `T?` binds it to
        // `none`, and an operand whose shape isn't pinned yet still unifies.
        let free_err = self.ctx.fresh_var();
        let shape = Type::Result { ok: Box::new(want_ok), err: Box::new(free_err) };
        self.unify(&value, &shape, span)?;
        self.unify(&result, &produces, span)?;
        Ok(true)
    }

    /// ER11 rejection: a bare value at a non-return position, where the target
    /// is a `T or E` whose `E` isn't `none`.
    ///
    /// Only ever built after the ordinary unify has already failed, so this
    /// replaces the message and never the verdict. Type names are filled in
    /// later, by the one pass that does that for every error.
    fn er11_error(&self, value: &Type, target: &Type, span: Span) -> TypeError {
        TypeError::NoAutoWrapOutsideReturn {
            value: value.clone(),
            target: target.clone(),
            span,
        }
    }

    /// An argument landing in a declared parameter.
    ///
    /// Method dispatch runs inside the solver, so this resolves the coercion on
    /// the spot instead of queueing one: a constraint pushed from in here is
    /// dropped without a word if nothing else makes progress in the same round,
    /// and a dropped coercion is an accepted program.
    ///
    /// Method arguments used to plain-unify while function arguments coerced,
    /// which is why `f(2)` and `w.m(2)` disagreed about an `i64?` parameter.
    ///
    /// `value_node` is the argument's expression when the caller knows it
    /// (`method_arg_node`); a coercion that rewrites the argument needs it.
    pub(super) fn coerce_arg(
        &mut self,
        param_ty: &Type,
        arg_ty: &Type,
        value: Option<(rask_ast::NodeId, Span)>,
        call_span: Span,
    ) -> Result<bool, TypeError> {
        // A mismatch points at the argument, not the whole call.
        let value_node = value.map(|(node, _)| node);
        let span = value.map_or(call_span, |(_, span)| span);
        if let Some(node) = value_node {
            let applied = self.ctx.apply(param_ty);
            let peeled = applied.as_option().cloned().unwrap_or_else(|| applied.clone());
            if matches!(peeled, Type::InterfaceObject { .. }) {
                let package = self.boxing_package(span);
                self.pending_interface_coercions.push((node, applied, arg_ty.clone(), package));
            }
        }
        self.resolve_coercion(
            arg_ty.clone(),
            param_ty.clone(),
            CoercionSite::Argument,
            value_node,
            span,
        )
    }

    /// The expression filling parameter `i` of the method call `call`, and
    /// where it's written. `None` when a default fills it.
    pub(super) fn method_arg(
        &self,
        call: Option<rask_ast::NodeId>,
        i: usize,
    ) -> Option<(rask_ast::NodeId, Span)> {
        let call = call?;
        let written = self.written_arg_for(call, i)?;
        self.method_call_args.get(&call)?.get(written).copied()
    }

    /// mem.heap/HP5: a `Heap<T>` going where a `T` goes is read as its
    /// payload, and a `T` going where a `Heap<T>` goes is boxed by the slot.
    /// Only a whole value meets a box this way, at a position with a
    /// direction. Inside a type nothing converts: a `Vec<Heap<i64>>` holds
    /// pointers, and read as a `Vec<i64>` it handed out addresses and freed
    /// them twice (#3088).
    ///
    /// The payload read or the boxing is recorded on the value's node, and
    /// MIR does it exactly there. Lowering used to guess from the types at
    /// the few places it looked, and every place it didn't look (an
    /// assignment, an array element) used the box's address as the value.
    fn heap_payload_coercion(
        &mut self,
        value: &Type,
        expected: &Type,
        site: CoercionSite,
        value_node: Option<rask_ast::NodeId>,
        span: Span,
    ) -> Result<Option<bool>, TypeError> {
        let value_now = self.ctx.apply(value);
        let expected_core = self.wrapper_core(expected);
        // What has no `T` to compare with keeps the box: an open variable, an
        // interface object (the box is boxed as itself), a raw pointer.
        let concrete = |t: &Type| {
            !matches!(
                t,
                Type::Heap(_) | Type::Var(_) | Type::Error | Type::InterfaceObject { .. } | Type::RawPtr(_) | Type::UnresolvedGeneric { .. }
            )
        };
        // A literal's variable is a number still to be sized, never a box:
        // `mut x = 0` then `x = h` reads the payload into `x`.
        let literal = |t: &Type| matches!(t, Type::Var(id) if self.ctx.literal_vars.contains_key(id));
        if let Type::Heap(inner) = &value_now {
            let core = self.resolve_named(&expected_core);
            // Lowering reads the payload only where the read is recorded, so a
            // site that can't name its value keeps the box and the mismatch
            // stands: `1 + h` passed the block's address to the addition.
            let Some(node) = value_node else { return Ok(None) };
            if concrete(&core) || literal(&core) {
                self.heap_payload_reads.insert(node);
                return self.resolve_coercion((**inner).clone(), expected.clone(), site, value_node, span).map(Some);
            }
            return Ok(None);
        }
        // A `T` going where a `Heap<T>` goes is boxed by the slot, recorded
        // on the value's node so lowering allocates there whatever the site.
        // Boxing only at struct fields and enum payloads left an annotated
        // `let`, an argument and a `return` using the number as the block's
        // address. A literal never has a box type of its own: `1 + h` is not
        // box plus box.
        if let Type::Heap(inner) = self.ctx.apply(expected) {
            let Some(node) = value_node else { return Ok(None) };
            if concrete(&value_now) || literal(&value_now) {
                self.heap_slot_boxes.insert(node);
                return self.resolve_coercion(value_now, *inner, site, value_node, span).map(Some);
            }
        }
        Ok(None)
    }

    /// `t` with its optional and result layers off: the slot a value lands
    /// in once every layer that wraps it is built.
    fn wrapper_core(&self, t: &Type) -> Type {
        let mut cur = self.ctx.apply(t);
        loop {
            match cur {
                Type::Result { ok, .. } => cur = self.ctx.apply(&ok),
                other => return other,
            }
        }
    }

    /// A collection filling a `Sequence<E>` slot stands for its own chain head
    /// (type.sequence/SEQ48): `total(v)` with `total(items: Sequence<i64>)`
    /// is `total(v.as_sequence())`.
    ///
    /// The call is typed here like one the program wrote, on a node of its
    /// own, and `attach_derived` writes it around the value. So everything
    /// after the checker — ownership, mono, both backends — sees an ordinary
    /// `as_sequence()` call. Only the stdlib's chain heads qualify; anything
    /// else keeps the ordinary mismatch.
    ///
    /// `Ok(None)` when this isn't that case. A value whose type is still open
    /// isn't: it unifies with the slot as before.
    fn coerce_chain_head(
        &mut self,
        value: &Type,
        slot: &Type,
        node: rask_ast::NodeId,
        span: Span,
    ) -> Result<Option<bool>, TypeError> {
        let is_sequence = match slot {
            Type::Generic { base, .. } => self.types.stdlib_type("Sequence") == Some(*base),
            Type::UnresolvedGeneric { name, .. } => name == "Sequence",
            _ => false,
        };
        if !is_sequence {
            return Ok(None);
        }
        match self.chain_head_sequence(value, node, span)? {
            Some(seq) => self.unify(slot, &seq, span).map(Some),
            None => Ok(None),
        }
    }

    /// Two different integer types: the value widens into the slot, or is
    /// refused as a narrowing, by `check_fits` on the inner layer. Wrapped
    /// first, `i64? = big_u32` met `u32?` against `i64?`, where nothing
    /// knows which side is the value.
    fn other_integer(value: &Type, slot: &Type) -> bool {
        value != slot && Self::int_shape(value).is_some() && Self::int_shape(slot).is_some()
    }

    /// A slot whose coercion changes the value at its node: a `*func` takes a
    /// function's code address (CB1) and a `Sequence<T>` a collection's
    /// `as_sequence()` (SEQ48). An optional around one has to look inside
    /// before it wraps, or the value goes in unconverted.
    fn converts_at_node(&self, slot: &Type) -> bool {
        match self.resolve_named(slot) {
            Type::RawPtr(pointee) => matches!(self.resolve_named(&self.ctx.apply(&pointee)), Type::Fn { .. }),
            Type::Generic { base, .. } => self.types.stdlib_type("Sequence") == Some(base),
            Type::UnresolvedGeneric { name, .. } => name == "Sequence",
            _ => false,
        }
    }

    /// The `value.as_sequence()` a chain head stands for (SEQ48), typed on a
    /// node of its own and recorded for `attach_derived` to write around
    /// `node`. `None` when `value` isn't one of the stdlib's chain heads.
    pub(super) fn chain_head_sequence(
        &mut self,
        value: &Type,
        node: rask_ast::NodeId,
        span: Span,
    ) -> Result<Option<Type>, TypeError> {
        let value = self.resolve_named(&self.ctx.apply(value));
        let head = match &value {
            Type::Generic { base, .. } => self.types.type_name(*base),
            _ => return Ok(None),
        };
        if !rask_stdlib::forwarders::is_chain_head(&head) {
            return Ok(None);
        }
        let call = match self.sequence_coercions.get(&node) {
            Some(call) => *call,
            None => {
                let call = self.derived_id();
                self.sequence_coercions.insert(node, call);
                call
            }
        };
        let seq = self.ctx.fresh_var();
        self.node_types.insert(call, seq.clone());
        self.resolve_method(value, "as_sequence".to_string(), Vec::new(), seq.clone(), span, Some(call))?;
        Ok(Some(seq))
    }

    /// The one place that decides whether a value gains wrapper layers.
    ///
    /// `T or E`: at a `return` (or a `catch` arm) a bare `T` wraps to ok and a
    /// bare `E` — or one component of a union `E` — wraps to err. ER9, with the
    /// branch picked by type; ER3 disjointness makes that unambiguous. At every
    /// other position ER11 suppresses the wrap: the value has to arrive already
    /// carrying the union type. `CoercionSite::wraps_error_branch` is what makes
    /// that distinction, and MIR lowering asks the same method, so neither half
    /// can quietly grow its own opinion about a position.
    ///
    /// `T?` (= `T or none`): widens everywhere. `none` carries nothing, so
    /// there's no hidden branch choice to make visible.
    ///
    /// If the value's type is still unresolved, defer — at an argument or a
    /// field it usually is.
    pub(super) fn resolve_coercion(
        &mut self,
        ret_ty: Type,
        expected: Type,
        site: CoercionSite,
        value_node: Option<rask_ast::NodeId>,
        span: Span,
    ) -> Result<bool, TypeError> {
        let resolved_expected = self.ctx.apply(&expected);
        // A branch value whose slot is still open (a `catch` handler after a
        // method call) waits for the slot: settled first by the value, an
        // erased `any I` success type would become the handler's struct and
        // nothing would box it. The final shape pass settles what is left.
        if site == CoercionSite::Branch
            && matches!(resolved_expected, Type::Var(_))
            && !self.final_shape_pass
        {
            self.ctx.add_constraint(TypeConstraint::Coerce {
                value: ret_ty,
                target: expected,
                site,
                value_node,
                span,
            });
            return Ok(false);
        }
        // The whole expression's type, which MIR widens the arm into.
        // Widening recurses into inner layers with the same node, and those
        // calls mustn't replace it. Boxing isn't widening: MIR boxes the arm
        // from `interface_coercions`, and a widening recorded here would
        // take its place.
        if let (CoercionSite::Branch, Some(node)) = (site, value_node) {
            if !matches!(self.resolve_named(&resolved_expected), Type::InterfaceObject { .. }) {
                self.arm_widenings.entry(node).or_insert_with(|| expected.clone());
            }
        }

        // CB1/CB2: a function where C wants a function pointer passes its
        // code address. Which functions can is MIR's to say: it knows whether
        // a closure captured anything.
        if let Type::RawPtr(pointee) = self.resolve_named(&resolved_expected) {
            if let Type::Fn { params: want, ret: want_ret } = self.resolve_named(&pointee) {
                if let Type::Fn { params: got, ret: got_ret } = self.resolve_named(&self.ctx.apply(&ret_ty)) {
                    if got.len() == want.len() {
                        for (g, w) in got.iter().zip(want.iter()) {
                            self.unify(&g.ty, &w.ty, span)?;
                        }
                        self.unify(&got_ret, &want_ret, span)?;
                        if let Some(node) = value_node {
                            self.c_fn_pointers.insert(node, span);
                        }
                        return Ok(true);
                    }
                }
            }
        }

        if let Some(progress) = self.heap_payload_coercion(&ret_ty, &resolved_expected, site, value_node, span)? {
            return Ok(progress);
        }

        if let Some(node) = value_node {
            if let Some(progress) = self.coerce_chain_head(&ret_ty, &resolved_expected, node, span)? {
                return Ok(progress);
            }
        }

        // AR2: where a `[T]` is wanted, a `Vec<T>` or `[T; N]` passes as all
        // of it. MIR sees the two checked types differ and builds the view.
        if let Type::ArrayView(want) = self.resolve_named(&resolved_expected) {
            let got = self.resolve_named(&self.ctx.apply(&ret_ty));
            if !matches!(got, Type::ArrayView(_)) {
                if let Some(elem) = self.array_run_elem(&got) {
                    return self.unify(&want, &elem, span);
                }
            }
        }

        // CV1a/CV2: a position that carries a direction — `expected` is the slot
        // being filled, `ret_ty` is the value going into it — is where "does
        // every value fit" can be enforced. The general `Equal` arm can't: it's
        // reached with the two types in either order, so it tests widening both
        // ways round and accepts narrowing as a result (#649).
        self.check_fits(&ret_ty, &resolved_expected, span)?;

        // An integer widens into a wider slot of its sign here, where the
        // direction is known and MIR converts the value at this site. Only a
        // whole value: inside a type (`Vec<i32>` passed as `Vec<i64>`, a
        // function's parameter or return) the bytes are laid out for one width
        // and nothing converts them, so those have to match (#2641).
        let value_now = self.ctx.apply(&ret_ty);
        if value_now != resolved_expected && Self::is_integer_widening(&value_now, &resolved_expected) {
            return Ok(true);
        }
        // An optional widens with its payload, `i32?` into `i64?`: MIR
        // converts the present value (#1981).
        if let (Some(from), Some(to)) = (value_now.as_option(), resolved_expected.as_option()) {
            let (from, to) = (self.ctx.apply(from), self.ctx.apply(to));
            if Self::other_integer(&from, &to) {
                self.check_fits(&from, &to, span)?;
                return Ok(true);
            }
        }

        if let Type::Result { ok, err } = &resolved_expected {
            let resolved_ret = self.ctx.apply(&ret_ty);
            // Optional shape (T or none) is widened freely; non-optional sums
            // wrap only at return.
            let err_is_none = matches!(self.ctx.apply(err), Type::None);
            let allow_wrap = site.wraps_error_branch() || err_is_none;
            // A newtype over this very `T?` or `T or E` (`type Opt = i64?`) is
            // unwrapped with `.value`. Widening would compare it against the
            // `T` inside and blame the wrong pair.
            if let Type::Named(id) = resolved_ret {
                if self.wraps(id, &resolved_expected, span) {
                    return Err(TypeError::NominalMismatch {
                        expected: resolved_expected.clone(),
                        found: resolved_ret.clone(),
                        nominal_name: self.types.get_nominal_name(id).unwrap(),
                        expected_is_nominal: false,
                        span,
                    });
                }
            }
            // OPT29/OPT31: widening adds an optional layer. A value already
            // typed as the target's *inner* optional fills the outer present
            // branch — `const x: T?? = y` where `y: T?` means "the inner one".
            // Anything else keeps the ordinary same-shape unify.
            if err_is_none {
                let inner = self.ctx.apply(ok);
                let ret_now = self.ctx.apply(&ret_ty);
                // A value that already has the inner optional type, or one that
                // isn't optional-shaped at all and so can only reach the target
                // by gaining layers. A bare `none` is neither — its own `ok` is
                // still a var, and it binds to the outermost layer (OPT29).
                let widens = inner.is_option()
                    && ret_now != resolved_expected
                    && !matches!(ret_now, Type::Var(_))
                    && (ret_now == inner || !ret_now.is_option());
                if widens {
                    return self.resolve_coercion(ret_ty, *ok.clone(), site, value_node, span);
                }
            }
            match &resolved_ret {
                // GC7: no `->`, a `try`, and a returned value that is
                // already a `T or E` or a `T?`. Its success side is the
                // function's; its error side (or `none`) is one more thing
                // the function can fail with, collected beside the `try`s'.
                // Unified whole, it settled the error side to its own `Bad`
                // and the `try`'s `Other` was thrown away, so a failing `try`
                // handed the caller an `Other` read as a `Bad`.
                Type::Result { ok: ret_ok, err: ret_err }
                    if self.accumulate_errors
                        && site == CoercionSite::Return
                        && matches!(self.ctx.apply(err), Type::Var(_))
                        && !matches!(self.ctx.apply(ret_err), Type::Var(_)) =>
                {
                    let ret_err = self.ctx.apply(ret_err);
                    self.unify(ok, ret_ok, span)?;
                    self.inferred_errors.push((ret_err.clone(), span));
                    self.whole_error_returns.push((ret_err, span));
                    Ok(true)
                }
                Type::Result { err: ret_err, .. } => {
                    // ER9: in a `T? or E` function, a `T?` value is the success
                    // branch — not a sum to match against the whole return
                    // type. `return none` and `return some(v)` both arrive as
                    // an option-shaped Result, and matching them whole put
                    // `none` up against `E` (#383).
                    let ok_is_option = self.ctx.apply(ok).is_option();
                    let ret_is_option = matches!(self.ctx.apply(ret_err), Type::None);
                    // A `T or E` fills a `(T or E)?` slot as its present
                    // side. Paired branch by branch, `T` met `T or E` and the
                    // value was refused, so no `(T or E)?` could be built from
                    // one: not by `let`, not by `return`, and not by the clone
                    // a struct holding one derives (#2616). Only this way
                    // round: a `(T or E)?` is not a `T or E`.
                    let has_error = |t: &Type| matches!(t, Type::Result { err, .. } if !matches!(self.ctx.apply(err), Type::None | Type::Var(_)));
                    if err_is_none && has_error(&resolved_ret) && has_error(&self.ctx.apply(ok)) {
                        return self.resolve_coercion(ret_ty, *ok.clone(), site, value_node, span);
                    }
                    //
                    // The success side is itself an optional slot, so the
                    // value widens into it like into any other: `return a`
                    // with `a: i64?` in an `i64?? or E` function gains the
                    // one layer it lacks (OPT31, #2064).
                    if allow_wrap
                        && ok_is_option
                        && ret_is_option
                        && !resolved_expected.is_option()
                    {
                        return self.resolve_coercion(ret_ty, *ok.clone(), site, value_node, span);
                    }
                    // A `(T or E)?` where a `T or E` goes: paired branch by
                    // branch the mismatch named `T` against `T or E` and
                    // offered `try`. Name the whole types, so the message
                    // offers what an absent value should do.
                    if ret_is_option && !err_is_none {
                        return self.unify(&expected, &ret_ty, span).map_err(|e| match e {
                            TypeError::Mismatch { .. } => TypeError::Mismatch {
                                expected: resolved_expected.clone(),
                                found: self.ctx.apply(&ret_ty),
                                span,
                                convert: Default::default(),
                            },
                            other => other,
                        });
                    }
                    self.unify(&expected, &ret_ty, span)
                }
                Type::Var(id) if !allow_wrap && self.ctx.literal_vars.contains_key(id) => {
                    // Bind position with a non-optional sum: a bare literal can
                    // never satisfy the union type. Default the literal var
                    // immediately so unify reports a precise type mismatch
                    // instead of silently dropping a deferred constraint.
                    let default = self.ctx.literal_default(*id, self.ctx.literal_vars[id]);
                    let id = *id;
                    self.ctx.substitutions.insert(id, default);
                    let resolved_ret = self.ctx.apply(&ret_ty);
                    self.unify(&expected, &resolved_ret, span)
                        .map_err(|_| self.er11_error(&resolved_ret, &resolved_expected, span))
                }
                // ER11: where nothing wraps, a value has to arrive as the
                // whole `T or E`, so an unknown one is that. Deferring left
                // it open when nothing else ever said (`claims.input(…)`
                // passed straight to a `u8 or Fault` parameter).
                Type::Var(_) if !allow_wrap => self.unify(&expected, &ret_ty, span),
                Type::Var(_) => {
                    self.ctx.add_constraint(TypeConstraint::Coerce {
                        value: ret_ty,
                        target: expected,
                        site,
                        value_node,
                        span,
                    });
                    Ok(false)
                }
                // ER11: the value must already have the union type here. Say
                // that rather than letting the generic mismatch answer, whose
                // "change this to type `T or E`" is advice the author has
                // already taken — and there's no Ok constructor to write
                // instead, so it sends them nowhere (#641, #550).
                _ if !allow_wrap => self
                    .unify(&expected, &ret_ty, span)
                    .map_err(|_| self.er11_error(&resolved_ret, &resolved_expected, span)),
                _ => {
                    // ER9: pick the branch by type. A value whose type equals
                    // (or is in) E goes to the error branch; otherwise it goes
                    // to T. Disjointness (ER3) makes this unambiguous.
                    let resolved_err = self.ctx.apply(err);
                    let resolved_ok = self.ctx.apply(ok);
                    // Both sides through the name table before they are
                    // compared. A type that reached here as
                    // `UnresolvedNamed("ParseError")` and one that reached here
                    // as `Named(TypeId(17))` are the same type spelled two
                    // ways, and `==` on the enum says they aren't — so the
                    // error went to the *success* branch and the author was
                    // told to change `ParseError` into an `i64`:
                    //
                    //     let n = text.parse<i64>() catch e => { return e }
                    //     error[E0308]: expected `i64`, found `ParseError`
                    //
                    // The stdlib's own signatures are where the unresolved
                    // spelling comes from, which is why the same code against a
                    // user function was fine (#1255).
                    let resolved_err = self.resolve_named(&resolved_err);
                    let resolved_ok = self.resolve_named(&resolved_ok);
                    let resolved_ret = self.resolve_named(&resolved_ret);
                    // ER39: inferred err. If err is unresolved and the return
                    // value doesn't match ok, treat as an err and accumulate.
                    // Don't unify err here — leave it for the function-level
                    // finalization to compute the union.
                    //
                    // With the success side open too (no `->`, a `try` and a
                    // `return n * 2`), only an error-typed value is an error
                    // (GC7); anything else is what the function returns, and
                    // settles the success side.
                    let settles_success =
                        matches!(resolved_ok, Type::Var(_)) && !self.is_error_typed(&resolved_ret);
                    if self.accumulate_errors
                        && matches!(resolved_err, Type::Var(_))
                        && resolved_ret != resolved_ok
                        && !settles_success
                    {
                        self.inferred_errors.push((resolved_ret, span));
                        if let (CoercionSite::Return, Some(node)) = (site, value_node) {
                            self.err_returns.insert(node);
                        }
                        return Ok(false);
                    }
                    // A closure filling a `T or E` slot whose `E` nothing has
                    // fixed yet: a returned value that can't be the success
                    // side is the error, and it is what `E` is. A function
                    // collects these instead (ER39, above).
                    if site == CoercionSite::Return
                        && !self.accumulate_errors
                        && matches!(resolved_err, Type::Var(_))
                        && !matches!(resolved_ok, Type::Var(_))
                        && !resolved_ok.is_option()
                        && !matches!(resolved_ret, Type::Var(_) | Type::Unit | Type::Never | Type::Error)
                        && resolved_ret != resolved_ok
                    {
                        self.unify(&resolved_err, &resolved_ret, span)?;
                        if let Some(node) = value_node {
                            self.err_returns.insert(node);
                        }
                        return Ok(true);
                    }
                    let is_err_branch = match &resolved_err {
                        Type::Union(variants) => self.error_member_for(variants, &resolved_ret, span),
                        // ER32: `any Interface` error. A concrete type implementing
                        // the interface goes to err, and so does a value that is
                        // already that `any Interface`: no type implements an
                        // interface object, so `return pick()` with
                        // `pick() -> any Error` was sent to the success side.
                        Type::InterfaceObject { interface_name, decl, args } => {
                            resolved_ret == resolved_err
                                || crate::interfaces::implements_interface_object(&self.types, &resolved_ret, interface_name, *decl, &args)
                        }
                        other => self.error_member_for(std::slice::from_ref(other), &resolved_ret, span),
                    };
                    // ER32 again, from the other side: deciding the branch is
                    // only half of it. The value is a concrete error and the
                    // branch it lands on is erased, so it needs a vtable — and
                    // MIR boxes at the value, keyed by its node (TR5).
                    //
                    // Without this the checker said "error", MIR built a Result
                    // whose tag said Ok and whose payload was the bare concrete
                    // error, and `return Boom.Bad("x")` from an
                    // `i64 or any Error` came back as a *success* holding 0 on
                    // native while the interpreter reported the error (#708).
                    if is_err_branch {
                        if let (CoercionSite::Return, Some(node)) = (site, value_node) {
                            self.err_returns.insert(node);
                        }
                        if let (Type::InterfaceObject { interface_name, decl, args }, Some(node)) =
                            (&resolved_err, value_node)
                        {
                            if !matches!(resolved_ret, Type::InterfaceObject { .. }) {
                                let boxed = super::type_defs::BoxedAs {
                                    interface: self.types.interface_symbol(interface_name, *decl),
                                    decl: *decl,
                                    args: args.clone(),
                                    package: self.boxing_package(span),
                                };
                                self.interface_coercions.insert(node, boxed);
                            }
                        }
                    }
                    let wrapped = if is_err_branch {
                        Type::Result {
                            ok: ok.clone(),
                            err: Box::new(resolved_err),
                        }
                    } else if matches!(resolved_ok, Type::InterfaceObject { .. })
                        || self.converts_at_node(&resolved_ok)
                        || Self::other_integer(&resolved_ret, &resolved_ok)
                    {
                        // The success side boxes the value, a coercion of
                        // its own (TR5); so does one that becomes a code
                        // address or a sequence (#2429).
                        return self.resolve_coercion(ret_ty, *ok.clone(), site, value_node, span);
                    } else if resolved_ok.is_option() {
                        // `return k` in a `KV? or E` function fills the
                        // present side, as many layers deep as the side has
                        // (#383, #2064).
                        return self.resolve_coercion(ret_ty, *ok.clone(), site, value_node, span);
                    } else {
                        Type::Result {
                            ok: Box::new(ret_ty),
                            err: err.clone(),
                        }
                    };
                    self.unify(&expected, &wrapped, span)
                }
            }
        } else if resolved_expected.is_option() {
            let resolved_ret = self.ctx.apply(&ret_ty);
            // Named(option_type_id) is Option-shaped (e.g. bare `None` or Option<T> reference).
            let is_option_shaped = resolved_ret.is_option()
                || matches!(&resolved_ret, Type::Named(id) if Some(*id) == self.types.get_option_type_id());
            match &resolved_ret {
                _ if is_option_shaped => self.unify(&expected, &ret_ty, span),
                Type::Var(_) => {
                    self.ctx.add_constraint(TypeConstraint::Coerce {
                        value: ret_ty,
                        target: expected,
                        site,
                        value_node,
                        span,
                    });
                    Ok(false)
                }
                _ => match resolved_expected.as_option().map(|inner| self.resolve_named(&self.ctx.apply(inner))) {
                    // Boxed first, then wrapped: the box is a coercion of
                    // its own (TR5).
                    Some(inner @ Type::InterfaceObject { .. }) => {
                        self.resolve_coercion(ret_ty, inner, site, value_node, span)
                    }
                    Some(inner) if self.converts_at_node(&inner)
                        || Self::other_integer(&self.ctx.apply(&ret_ty), &inner) =>
                    {
                        self.resolve_coercion(ret_ty, inner, site, value_node, span)
                    }
                    _ => {
                        let wrapped = Type::option(ret_ty);
                        self.unify(&expected, &wrapped, span)
                    }
                },
            }
        } else if matches!(self.resolve_named(&resolved_expected), Type::InterfaceObject { .. })
            && matches!(self.ctx.apply(&ret_ty), Type::Var(_))
        {
            // A value still open going into `any I` waits to be boxed rather
            // than becoming the interface itself. A `for` item checked before
            // its source resolved turned into `any Describe` at `show(d)`,
            // lost its fields, and native failed in MIR (#2045).
            self.ctx.add_constraint(TypeConstraint::Coerce {
                value: ret_ty,
                target: expected,
                site,
                value_node,
                span,
            });
            Ok(false)
        } else if let Type::InterfaceObject { interface_name, decl, args } = self.resolve_named(&resolved_expected) {
            // Boxing into `any I` (TR5) has a direction, and this is the
            // only place that knows it: the value goes into the interface,
            // never the reverse. Plain unification has no direction, so it
            // treats `any I` against a concrete type as a mismatch, which is
            // what keeps `let b: Btn = w` with `w: any Widget` out (#1723).
            let found = self.resolve_named(&self.ctx.apply(&ret_ty));
            if !matches!(found, Type::InterfaceObject { .. } | Type::Error)
                && self.boxes_as(&found, &interface_name, decl, &args)
            {
                // `Wrap(v: 7)` is a `Wrap<_>` here, and an open argument fits
                // every block header, so `Wrap<string> implements Shout`
                // answered yes. The literal becomes i64 later, and nothing
                // asked again: the string block's body ran on an integer.
                if found.has_unsolved_var() {
                    let boxing = self.pending_boxing(found, interface_name, decl, args, span);
                    self.pending_boxings.push(boxing);
                }
                return Ok(false);
            }
            // A settled value that doesn't implement the interface: say that,
            // rather than "mismatched types", which read as a layout problem
            // inside some other type. A type parameter is settled: its bounds
            // are all it has, so `return t` from `f<T: Other>` into `any Bump`
            // is refused here as `t as any Bump` is at a cast (#2323).
            if !matches!(
                found,
                Type::InterfaceObject { .. } | Type::Error | Type::Var(_) | Type::UnresolvedGeneric { .. } | Type::Heap(_)
            ) && !found.has_unsolved_var()
            {
                return Err(self.not_boxable(&found, &interface_name, &args, span));
            }
            self.unify(&expected, &ret_ty, span)
        } else {
            self.unify(&expected, &ret_ty, span)
        }
    }

    /// A result read off a value whose type is already an error is an error
    /// too: what went wrong was reported where it went wrong, and an open
    /// variable here would be reported again as "couldn't work out the type"
    /// (#1485). True if that bound something.
    pub(super) fn poison(&mut self, result: &Type) -> bool {
        match self.ctx.apply(result) {
            Type::Var(id) => {
                self.ctx.bind_var(id, Type::Error);
                true
            }
            _ => false,
        }
    }

    pub(super) fn unify(&mut self, t1: &Type, t2: &Type, span: Span) -> Result<bool, TypeError> {
        let t1 = self.ctx.apply(t1);
        let t2 = self.ctx.apply(t2);

        // Poison propagation: if either side is already an error, unify
        // silently to Error. No new diagnostic — the root cause was
        // already reported when the Error was created, or is an untyped
        // parameter nothing has called with a type yet (type.gradual/GC17).
        // A variable it meets becomes the error too: left open, it read as
        // a type nothing settled, and `v.push(x)` reported `v` (#2675).
        match (&t1, &t2) {
            (Type::Var(id), Type::Error) | (Type::Error, Type::Var(id)) => {
                self.ctx.bind_var(*id, Type::Error);
                return Ok(true);
            }
            (Type::Error, _) | (_, Type::Error) => return Ok(false),
            _ => {}
        }

        // type.sequence/SEQ36: a closure literal fills a Sequence-typed slot with
        // no constructor, so the two shapes have to unify.
        if let Some(progress) = self.unify_sequence_shape(&t1, &t2, span)? {
            return Ok(progress);
        }

        // Two `Heap`s unify their payloads. A `Heap<T>` meets a `T` only at a
        // value position, in `heap_payload_coercion`: inside a type it is a
        // different layout, so `Vec<Heap<i64>>` is not a `Vec<i64>`.
        if let (Type::Heap(a), Type::Heap(b)) = (&t1, &t2) {
            return self.unify(a, b, span);
        }

        // AT6: a projection is whatever its base's conformance says. Read it as
        // soon as the base is concrete; while the base is still open, wait for
        // it rather than binding anything to the projection itself. Without
        // this `let x: i64 = first(c)` compared `i64` against the raw
        // `Cell1<i32>.Out` and failed, though the same call unannotated was
        // fine (#1365).
        if t1 != t2 && (matches!(t1, Type::Assoc { .. }) || matches!(t2, Type::Assoc { .. })) {
            let r1 = self.resolve_named(&t1);
            let r2 = self.resolve_named(&t2);
            if r1 != t1 || r2 != t2 {
                return self.unify(&r1, &r2, span);
            }
            let open = |t: &Type| matches!(t, Type::Assoc { base, .. } if matches!(**base, Type::Var(_)));
            if open(&t1) || open(&t2) {
                self.ctx.add_constraint(TypeConstraint::Equal(t1, t2, span));
                return Ok(false);
            }
        }

        match (&t1, &t2) {
            (a, b) if a == b => Ok(false),

            // Empty tuple and Unit are equivalent
            (Type::Tuple(elems), Type::Unit) | (Type::Unit, Type::Tuple(elems))
                if elems.is_empty() =>
            {
                Ok(false)
            }

            // Never is the bottom type: it fits anywhere, so unifying it must
            // never *bind* anything. These arms sit above the Var arms for that
            // reason — below them, `(Never, Var)` matched the var arm and pinned
            // the variable to Never. That's how a closure over an inferred float
            // lost its type: the body `{ return c }` diverges, so its type is
            // Never, and unifying that with the closure's return variable
            // clobbered the literal var the `return` had just bound it to. Once
            // it read Never instead of Var, literal defaulting skipped it, MIR
            // fell back to i64, and `|| { return 2.5 }` printed 2. Integers hid
            // it — i64 was the right guess for them.
            (Type::Never, _) => Ok(false),
            (_, Type::Never) => Ok(false),

            // Two bare vars, one of them a literal's: point the plain var at the
            // literal var, not the other way round. Binding the literal var
            // takes it off the defaulting list, and if nothing else ever pins
            // the pair down both stay unresolved — `"3.5".parse<f64>() ?? -1.0`
            // ended up with an untyped result that printed as an integer (#480).
            (Type::Var(a), Type::Var(b))
                if self.ctx.literal_vars.contains_key(a)
                    && !self.ctx.literal_vars.contains_key(b) =>
            {
                self.ctx.substitutions.insert(*b, Type::Var(*a));
                Ok(true)
            }

            (Type::Var(id), other) => {
                if self.ctx.occurs_in(*id, other) {
                    // No type can be this; once it's said, nothing after it
                    // should ask for the type again.
                    self.ctx.substitutions.insert(*id, Type::Error);
                    return Err(TypeError::InfiniteType {
                        var: *id,
                        ty: other.clone(),
                        span,
                    });
                }
                if let Some(kind) = self.ctx.literal_vars.get(id).copied() {
                    // L9: a type that builds itself from literals takes one,
                    // nominal or not. `validate_pending_literals` records it.
                    if self.literal_builder(kind, other).is_some() {
                        self.ctx.substitutions.insert(*id, other.clone());
                        return Ok(true);
                    }
                    // A literal the wrapped type takes still needs wrapping
                    // to become the newtype.
                    if let Type::Named(type_id) = other {
                        let fits_wrapped = self.types.get_nominal_underlying(*type_id)
                            .is_some_and(|u| literal_fits(kind, u));
                        // The literal is the slot here (`v.push(1)` then
                        // `v.push(meters)`), so the nominal is what was found.
                        if let Some(name) = self.types.get_nominal_name(*type_id).filter(|_| fits_wrapped) {
                            return Err(TypeError::NominalMismatch {
                                expected: self.ctx.literal_default(*id, kind),
                                found: other.clone(),
                                nominal_name: name,
                                expected_is_nominal: false,
                                span,
                            });
                        }
                    }
                    if !literal_fits(kind, other) || self.literal_into_rigid_param(kind, other) {
                        return Err(TypeError::Mismatch {
                            expected: self.ctx.literal_default(*id, kind),
                            found: other.clone(),
                            span,
                            convert: Default::default(),
                        });
                    }
                }
                self.ctx.substitutions.insert(*id, other.clone());
                Ok(true)
            }

            (other, Type::Var(id)) => {
                if self.ctx.occurs_in(*id, other) {
                    // No type can be this; once it's said, nothing after it
                    // should ask for the type again.
                    self.ctx.substitutions.insert(*id, Type::Error);
                    return Err(TypeError::InfiniteType {
                        var: *id,
                        ty: other.clone(),
                        span,
                    });
                }
                if let Some(kind) = self.ctx.literal_vars.get(id).copied() {
                    // L9: a type that builds itself from literals takes one,
                    // nominal or not. `validate_pending_literals` records it.
                    if self.literal_builder(kind, other).is_some() {
                        self.ctx.substitutions.insert(*id, other.clone());
                        return Ok(true);
                    }
                    // A literal the wrapped type takes still needs wrapping
                    // to become the newtype.
                    if let Type::Named(type_id) = other {
                        let fits_wrapped = self.types.get_nominal_underlying(*type_id)
                            .is_some_and(|u| literal_fits(kind, u));
                        if let Some(name) = self.types.get_nominal_name(*type_id).filter(|_| fits_wrapped) {
                            return Err(TypeError::NominalMismatch {
                                expected: other.clone(),
                                found: t2,
                                nominal_name: name,
                                expected_is_nominal: true,
                                span,
                            });
                        }
                    }
                    if !literal_fits(kind, other) || self.literal_into_rigid_param(kind, other) {
                        return Err(TypeError::Mismatch {
                            expected: other.clone(),
                            found: self.ctx.literal_default(*id, kind),
                            span,
                            convert: Default::default(),
                        });
                    }
                }
                self.ctx.substitutions.insert(*id, other.clone());
                Ok(true)
            }

            // `Shared<T, S>`: the strategy decides which lock the accessors
            // take, so a mismatch has to be caught here. Left to the generic
            // arms below it becomes an `Equal` constraint between two
            // `UnresolvedNamed`s that nothing ever discharges — and a `Local`
            // box read through the read-write-lock entry points blocks forever
            // on an allocation that has no lock (#960).
            //
            // Ahead of those arms, and blind to how the type is spelled, because
            // `Shared<i32>` and `Shared<i32, Readers>` are the same type and
            // don't arrive the same way: the first is an `UnresolvedGeneric`
            // built by the defaulting step, the second a resolved `Generic`.
            //
            // An unwritten strategy stays generic: `extend Shared<T, S>` reaches
            // here with `S` unresolved and its accessors work under every
            // strategy. Only two *named* strategies that differ are wrong.
            (a, b) if self.shared_strategy_conflict(a, b).is_some() => {
                let (expected, found) = self.shared_strategy_conflict(a, b).unwrap();
                Err(TypeError::SharedStrategyMismatch { found, expected, span })
            }

            (Type::Generic { base: b1, args: a1 }, Type::Generic { base: b2, args: a2 }) => {
                if b1 != b2 || a1.len() != a2.len() {
                    return Err(TypeError::Mismatch {
                        expected: t1,
                        found: t2,
                        span,
                        convert: Default::default(),
                    });
                }
                let mut progress = false;
                for (arg1, arg2) in a1.iter().zip(a2.iter()) {
                    progress |= self.unify_generic_arg(arg1, arg2, span).map_err(|e| lengths_as_whole(e, &t1, &t2))?;
                }
                Ok(progress)
            }

            // Same container, one side already resolved to a TypeId and the other
            // still spelled by name. There were cases for both-resolved and
            // both-by-name but not for the mix, so the constraint deferred
            // forever and the args never met: `func lenof<T>(items: Vec<T>)`
            // called twice left `T` free, both instantiations mangled to
            // `lenof$_`, and codegen died on DuplicateDefinition.
            (Type::Generic { base, args: ga }, Type::UnresolvedGeneric { name, args: ua })
            | (Type::UnresolvedGeneric { name, args: ua }, Type::Generic { base, args: ga })
                if self.types.get_type_id(name) == Some(*base) && ga.len() == ua.len() =>
            {
                let mut progress = false;
                for (arg1, arg2) in ga.iter().zip(ua.iter()) {
                    progress |= self.unify_generic_arg(arg1, arg2, span).map_err(|e| lengths_as_whole(e, &t1, &t2))?;
                }
                Ok(progress)
            }

            // Function types
            (
                Type::Fn {
                    params: p1,
                    ret: r1,
                },
                Type::Fn {
                    params: p2,
                    ret: r2,
                },
            ) => {
                if p1.len() != p2.len() {
                    return Err(TypeError::Mismatch {
                        expected: t1,
                        found: t2,
                        span,
                        convert: Default::default(),
                    });
                }
                // FT1: a parameter's mode is part of the function type. A
                // `take` function in a borrowing slot would let the caller go
                // on using what the callee consumed; a borrowing one in a
                // `take` slot would leak what it was handed. Neither happens
                // to a value that copies: the caller keeps its own copy and
                // there is nothing to release, so borrowed and `take` are the
                // same there (FT3). Types first, so the copy question is asked
                // of `i64` and not of the variable `fold`'s `U` started as.
                if let Some(index) = p1.iter().zip(p2.iter()).position(|(a, b)| a.mode != b.mode
                    && (a.mode == ParamMode::Mutate || b.mode == ParamMode::Mutate))
                {
                    return Err(TypeError::FnParamModeMismatch { expected: t1, found: t2, index, span });
                }
                // A closure parameter checked before its slot was known takes
                // the slot's `take` now (mem.closures/CP4). Its variable may
                // have been joined to a sibling's since (`return a` in one arm
                // and `return b` in the other), so the parameters still sharing
                // its unsolved variable go with it. This runs before the slot's
                // types are unified in: once solved, every open parameter of
                // that type would look the same.
                let mut taken_late = vec![false; p1.len()];
                for (i, (a, b)) in p1.iter().zip(p2.iter()).enumerate() {
                    let open = match (a.mode, b.mode, &a.ty, &b.ty) {
                        (ParamMode::Take, ParamMode::Borrow, _, Type::Var(id))
                        | (ParamMode::Borrow, ParamMode::Take, Type::Var(id), _) => *id,
                        _ => continue,
                    };
                    let root = self.ctx.apply(&Type::Var(open));
                    let found: Vec<(rask_ast::NodeId, usize)> = self.open_closure_params.iter()
                        .filter(|(v, _)| **v == open
                            || (matches!(root, Type::Var(_)) && self.ctx.apply(&Type::Var(**v)) == root))
                        .map(|(_, at)| *at)
                        .collect();
                    taken_late[i] = !found.is_empty();
                    self.closure_params_taken.extend(found);
                }
                // A part that differs is reported as the two function types:
                // "expected `i32`, found `i64`" under a closure, with a fix to
                // change the closure to `i32`, pointed nowhere useful (#2641).
                let whole = |e: TypeError, this: &mut Self| match e {
                    TypeError::Mismatch { span, .. } => TypeError::Mismatch {
                        expected: this.ctx.apply(&t1),
                        found: this.ctx.apply(&t2),
                        span,
                        convert: Default::default(),
                    },
                    e => e,
                };
                let mut progress = false;
                for (param1, param2) in p1.iter().zip(p2.iter()) {
                    match self.unify(&param1.ty, &param2.ty, span) {
                        Ok(p) => progress |= p,
                        Err(e) => return Err(whole(e, self)),
                    }
                }
                for (index, (a, b)) in p1.iter().zip(p2.iter()).enumerate() {
                    if a.mode == b.mode || taken_late[index] {
                        continue;
                    }
                    let ty = self.ctx.apply(&a.ty);
                    if matches!(ty, Type::Var(_)) {
                        // An unsuffixed literal's type settles later; asked then.
                        let params = self.types.type_params_in_scope();
                        self.pending_fn_modes.push((ty, t1.clone(), t2.clone(), index, span, params));
                    } else if !self.types.is_copy_in_scope(&ty) {
                        return Err(TypeError::FnParamModeMismatch { expected: t1, found: t2, index, span });
                    }
                }
                match self.unify(r1, r2, span) {
                    Ok(p) => progress |= p,
                    Err(e) => return Err(whole(e, self)),
                }
                Ok(progress)
            }

            (Type::Tuple(e1), Type::Tuple(e2)) => {
                if e1.len() != e2.len() {
                    return Err(TypeError::Mismatch {
                        expected: t1,
                        found: t2,
                        span,
                        convert: Default::default(),
                    });
                }
                let mut progress = false;
                for (elem1, elem2) in e1.iter().zip(e2.iter()) {
                    if self.unify(elem1, elem2, span)? {
                        progress = true;
                    }
                }
                Ok(progress)
            }

            (
                Type::Result { ok: o1, err: e1 },
                Type::Result { ok: o2, err: e2 },
            ) => {
                let p1 = self.unify(o1, o2, span)?;
                // Allow subset widening: Result<T, A> ⊆ Result<T, A|B>
                if e1.is_subset_of(e2) {
                    return Ok(p1);
                }
                let p2 = self.unify(e1, e2, span)?;
                Ok(p1 || p2)
            }

            (Type::Array { elem: e1, len: l1 }, Type::Array { elem: e2, len: l2 })
            | (Type::SimdVector { elem: e1, lanes: l1 }, Type::SimdVector { elem: e2, lanes: l2 }) => {
                // Two numbers agree or don't. A `comptime N` length unifies
                // the way a type parameter does: at a call it is a variable,
                // and meeting `[i64; 3]` binds it to 3.
                let mismatch = || TypeError::Mismatch {
                    expected: t1.clone(),
                    found: t2.clone(),
                    span,
                    convert: Default::default(),
                };
                let lens = match (l1, l2) {
                    (ArrayLen::Known(a), ArrayLen::Known(b)) if a == b => false,
                    (ArrayLen::Known(_), ArrayLen::Known(_)) => return Err(mismatch()),
                    (ArrayLen::Known(n), ArrayLen::Of(t)) | (ArrayLen::Of(t), ArrayLen::Known(n)) => {
                        self.unify(t, &Type::Len(*n), span).map_err(|_| mismatch())?
                    }
                    (ArrayLen::Of(a), ArrayLen::Of(b)) => self.unify(a, b, span).map_err(|_| mismatch())?,
                };
                Ok(self.unify(e1, e2, span)? || lens)
            }

            // `*void` is the untyped pointer — an address with no element type,
            // which is what an opaque C handle and every `void *` parameter is.
            // It unified like any other pointee, so `memcpy(dst, src, n)` and
            // anything else taking a `void *` rejected every pointer anyone had.
            // Direction is `check_fits`'s job: `*T` goes in where `*void` is
            // declared, and coming back out needs `cast<T>()`.
            (Type::RawPtr(inner1), Type::RawPtr(inner2))
                if matches!(self.ctx.apply(inner1), Type::Unit)
                    || matches!(self.ctx.apply(inner2), Type::Unit) =>
            {
                Ok(false)
            }

            (Type::RawPtr(inner1), Type::RawPtr(inner2)) => self.unify(inner1, inner2, span),
            (Type::ArrayView(elem1), Type::ArrayView(elem2)) => self.unify(elem1, elem2, span),

            // `any Render<?T>` against `any Render<Html>`: the same interface
            // at arguments that unify. Different interfaces fall through to
            // the mismatch.
            (
                Type::InterfaceObject { interface_name: n1, decl: d1, args: a1 },
                Type::InterfaceObject { interface_name: n2, decl: d2, args: a2 },
            ) if n1 == n2 && d1 == d2 && a1.len() == a2.len() && a1 != a2 => {
                let mut progress = false;
                for (x, y) in a1.iter().zip(a2) {
                    progress |= self.unify(x, y, span)?;
                }
                Ok(progress)
            }

            // Union types: exact match element-wise, or subset widening for try propagation (ER31).
            (Type::Union(types1), Type::Union(types2)) => {
                // ER31: smaller union is compatible with a larger union that contains all its members.
                // Resolve names first — a propagated `UnresolvedNamed("X")` and a declared
                // `Named(id)` for the same type would otherwise miss on a raw `==`.
                let resolved1: Vec<Type> = types1.iter().map(|t| self.resolve_named(t)).collect();
                let resolved2: Vec<Type> = types2.iter().map(|t| self.resolve_named(t)).collect();
                if resolved1.iter().all(|t| resolved2.contains(t)) {
                    return Ok(false);
                }
                // A union is a set. Members the two share are settled; what is
                // left of each side pairs up by shape, so a member still open
                // at an argument (`GrowError<_>`, or a bare `T` the callee has
                // not been instantiated at yet) meets the one member it can be,
                // wherever the two spellings happen to list it. Zipping them in
                // written order paired `Mm` with `Aa` (#1853).
                let rest1: Vec<&Type> = resolved1.iter().filter(|t| !resolved2.contains(t)).collect();
                let rest2: Vec<&Type> = resolved2.iter().filter(|t| !resolved1.contains(t)).collect();
                if rest1.len() == rest2.len() {
                    let mut taken = vec![false; rest2.len()];
                    let mut pairs: Vec<(Type, Type)> = Vec::new();
                    for a in &rest1 {
                        let fits: Vec<usize> = (0..rest2.len())
                            .filter(|&i| !taken[i] && self.fits_with_holes(a, rest2[i]))
                            .collect();
                        if let [only] = fits.as_slice() {
                            taken[*only] = true;
                            pairs.push(((*a).clone(), rest2[*only].clone()));
                        }
                    }
                    if pairs.len() == rest1.len() {
                        let mut progress = false;
                        for (a, b) in &pairs {
                            if self.unify(a, b, span)? {
                                progress = true;
                            }
                        }
                        return Ok(progress);
                    }
                }
                if types1.len() != types2.len() {
                    return Err(TypeError::Mismatch {
                        expected: t1,
                        found: t2,
                        span,
                        convert: Default::default(),
                    });
                }
                let mut progress = false;
                for (a, b) in types1.iter().zip(types2.iter()) {
                    if self.unify(a, b, span)? {
                        progress = true;
                    }
                }
                Ok(progress)
            }

            // Single type is a subset of a union containing it (for try propagation).
            // Resolve names first so a propagated `UnresolvedNamed("X")` matches a
            // declared `Named(id)` member. If the name still can't be resolved this
            // pass, defer instead of rejecting (same as the general UnresolvedNamed arm).
            (single, Type::Union(types)) if !matches!(single, Type::Union(_)) => {
                let single_r = self.resolve_named(single);
                if types.iter().any(|t| self.resolve_named(t) == single_r) {
                    return Ok(false); // member of the union — compatible
                }
                // Still open somewhere (`Gen<Vec<_>>`): it meets the one member
                // it can be, as members do between two unions.
                let fits: Vec<Type> = types
                    .iter()
                    .map(|t| self.resolve_named(t))
                    .filter(|t| self.fits_with_holes(&single_r, t))
                    .collect();
                if let [only] = fits.as_slice() {
                    self.unify(&single_r, only, span)
                } else if matches!(single_r, Type::UnresolvedNamed(_)) {
                    self.ctx.add_constraint(TypeConstraint::Equal(t1, t2, span));
                    Ok(false)
                } else {
                    Err(TypeError::Mismatch {
                        expected: t2,
                        found: t1,
                        span,
                        convert: Default::default(),
                    })
                }
            }

            (Type::Error, _) | (_, Type::Error) => Ok(false),

            (Type::Result { ok: _, err: _ }, Type::Named(id)) | (Type::Named(id), Type::Result { ok: _, err: _ }) => {
                if Some(*id) == self.types.get_result_type_id() {
                    Ok(false)
                } else {
                    Err(TypeError::Mismatch {
                        expected: t1,
                        found: t2,
                        span,
                        convert: Default::default(),
                    })
                }
            }

            // Option-shaped Result (T or none) unified with Named option type id
            (t, Type::Named(id)) | (Type::Named(id), t) if t.is_option() => {
                if Some(*id) == self.types.get_option_type_id() {
                    Ok(false)
                } else {
                    Err(TypeError::Mismatch {
                        expected: t1,
                        found: t2,
                        span,
                        convert: Default::default(),
                    })
                }
            }

            // Unresolved generics with same name: unify args element-wise
            (
                Type::UnresolvedGeneric { name: n1, args: a1 },
                Type::UnresolvedGeneric { name: n2, args: a2 },
            ) if n1 == n2 && a1.len() == a2.len() => {
                let mut progress = false;
                for (arg1, arg2) in a1.iter().zip(a2.iter()) {
                    if self.unify_generic_arg(arg1, arg2, span)? {
                        progress = true;
                    }
                }
                Ok(progress)
            }

            (Type::UnresolvedNamed(_), _) | (_, Type::UnresolvedNamed(_)) => {
                // Resolve the name before giving up on it. A stdlib signature
                // arrives spelled `UnresolvedNamed("IoError")` while the type
                // table holds the same type as `Named(id)`, and deferring a name
                // that *is* declared parks the constraint where nothing
                // discharges it — so the mismatch is never reported at all.
                // That's why `catch e => { let x: i64 = e }` on an `IoError`
                // type-checked, and `grep_clone` lost every error message it
                // ever tried to print (#950).
                //
                // A name that still won't resolve is a type parameter mid-flight
                // and keeps the old deferral.
                let r1 = self.resolve_named(&t1);
                let r2 = self.resolve_named(&t2);
                let both_known = !matches!(r1, Type::UnresolvedNamed(_))
                    && !matches!(r2, Type::UnresolvedNamed(_));
                if both_known && (r1 != t1 || r2 != t2) {
                    return self.unify(&r1, &r2, span);
                }
                if self.is_rigid_param_mismatch(&r1, &r2) {
                    return Err(TypeError::Mismatch {
                        expected: t1,
                        found: t2,
                        span,
                        convert: Default::default(),
                    });
                }
                self.ctx
                    .add_constraint(TypeConstraint::Equal(t1, t2, span));
                Ok(false)
            }

            (Type::UnresolvedGeneric { .. }, _) | (_, Type::UnresolvedGeneric { .. }) => {
                self.ctx
                    .add_constraint(TypeConstraint::Equal(t1, t2, span));
                Ok(false)
            }

            // A newtype met its own wrapped type: say how to wrap or unwrap.
            // Anything else (`Money` against `Board`) is a plain mismatch, so
            // the hint never offers a `.value` that has the wrong type.
            (Type::Named(id), other) | (other, Type::Named(id))
                if self.wraps(*id, other, span) =>
            {
                let nominal_name = self.types.get_nominal_name(*id).unwrap();
                let expected_is_nominal = t1 == Type::Named(*id);
                Err(TypeError::NominalMismatch {
                    expected: t1,
                    found: t2,
                    nominal_name,
                    expected_is_nominal,
                    span,
                })
            }

            _ => Err(TypeError::Mismatch {
                expected: t1,
                found: t2,
                span,
                convert: Default::default(),
            }),
        }
    }

    /// The two strategies of a pair of `Shared` types, when both are named and
    /// differ.
    ///
    /// Returned in argument order, which `unify` takes as (expected, found) —
    /// the same convention the `Mismatch` errors here use.
    fn shared_strategy_conflict(&self, t1: &Type, t2: &Type) -> Option<(String, String)> {
        let s1 = self.named_strategy(self.types.shared_args(t1)?)?;
        let s2 = self.named_strategy(self.types.shared_args(t2)?)?;
        if s1 == s2 { None } else { Some((s1, s2)) }
    }

    /// The strategy a `Shared`'s arguments name, if they name one of the three.
    ///
    /// The three strategies are declared structs in `stdlib/sync.rk`, so a
    /// written one arrives as a resolved `Named` while the one the defaulting
    /// step inserts is still an `UnresolvedNamed`. Both count. A type variable,
    /// a generic parameter, or a missing argument does not — those stay generic,
    /// which is what makes `func serve<S>(c: Shared<Config, S>)` work (SH4).
    fn named_strategy(&self, args: &[GenericArg]) -> Option<String> {
        let GenericArg::Type(ty) = args.get(1)? else { return None };
        const STRATEGIES: [&str; 3] = ["Readers", "Mutex", "Local"];
        match ty.as_ref() {
            Type::UnresolvedNamed(name) => STRATEGIES
                .iter()
                .find(|s| *s == name)
                .map(|s| s.to_string()),
            Type::Named(id) => STRATEGIES
                .iter()
                .find(|s| self.types.get_type_id(s) == Some(*id))
                .map(|s| s.to_string()),
            _ => None,
        }
    }

    /// The element type behind `Sequence<T>` or `SequenceMut<T>`, if this is
    /// one, with the mode its yield closure lends each element in: a borrow
    /// for `Sequence`, `mutate` for `SequenceMut` (SEQ1, SEQ2).
    ///
    /// `Sequence` is nominal so that adapters can attach to the name — `extend`
    /// is name-keyed, and an alias has dissolved into its function type before
    /// method resolution runs (type.sequence/SEQ1). But a closure of the right
    /// shape still fills a Sequence-typed slot with no constructor (SEQ36), so
    /// the checker has to know the shape the name stands for. Same arrangement
    /// as `string`: a compiler type whose representation the compiler knows.
    pub(super) fn sequence_element(&self, ty: &Type) -> Option<(Type, ParamMode)> {
        let (base, args) = match ty {
            Type::Generic { base, args } => (Some(*base), args),
            Type::UnresolvedGeneric { name, args } => (self.types.get_type_id(name), args),
            _ => return None,
        };
        let base = base?;
        let mode = if self.types.stdlib_type("Sequence") == Some(base) {
            ParamMode::Borrow
        } else if self.types.stdlib_type("SequenceMut") == Some(base) {
            ParamMode::Mutate
        } else {
            return None;
        };
        if args.len() != 1 {
            return None;
        }
        match &args[0] {
            GenericArg::Type(t) => Some(((**t).clone(), mode)),
        }
    }

    /// The function type a sequence over `elem` is written as:
    /// `func(func(elem) -> bool)`, or `func(func(mutate elem) -> bool)` for a
    /// `SequenceMut`.
    pub(super) fn sequence_fn_shape((elem, mode): (Type, ParamMode)) -> Type {
        let yield_fn = Type::Fn {
            params: vec![FnParam { mode, ty: elem }],
            ret: Box::new(Type::Bool),
        };
        Type::fn_borrowing(vec![yield_fn], Type::Unit)
    }

    /// Unify a `Sequence<T>` against the function shape it stands for (SEQ36).
    ///
    /// `Ok(None)` means neither side is a sequence facing a function, so the
    /// ordinary rules apply.
    fn unify_sequence_shape(
        &mut self,
        t1: &Type,
        t2: &Type,
        span: Span,
    ) -> Result<Option<bool>, TypeError> {
        // A sequence on both sides is an ordinary nominal comparison, and two
        // function types are an ordinary function comparison. Only the mixed
        // case needs the bridge.
        let pair = match (self.sequence_element(t1), self.sequence_element(t2)) {
            (Some(elem), None) if matches!(t2, Type::Fn { .. }) => (elem, t2.clone()),
            (None, Some(elem)) if matches!(t1, Type::Fn { .. }) => (elem, t1.clone()),
            _ => return Ok(None),
        };
        let (elem, actual) = pair;
        // A closure the checker hasn't pinned down yet arrives with variables in
        // it. Unifying against the shape is what pins them: the yield's
        // parameter becomes the element type and its answer becomes `bool`,
        // which is how `|yield| { if !yield(1) { return } }` gets typed at all.
        let progress = self.unify(&Self::sequence_fn_shape(elem), &actual, span)?;
        Ok(Some(progress))
    }

    pub(super) fn unify_generic_arg(&mut self, arg1: &GenericArg, arg2: &GenericArg, span: Span) -> Result<bool, TypeError> {
        match (arg1, arg2) {
            (GenericArg::Type(t1), GenericArg::Type(t2)) => self.unify(t1, t2, span),
        }
    }

    /// CV1a: the one of these types every other one fits into.
    ///
    /// `None` unless they're all resolved integers and one of them is that
    /// type — a join with no such element (mixed signedness, say) is left to
    /// ordinary unification so the mismatch is reported where it happens.
    pub(super) fn widest_integer(&mut self, types: &[Type]) -> Option<Type> {
        let resolved: Vec<Type> = types.iter().map(|t| self.ctx.apply(t)).collect();
        if resolved.iter().any(|t| Self::int_shape(t).is_none()) {
            return None;
        }
        resolved
            .iter()
            .find(|target| {
                resolved
                    .iter()
                    .all(|src| src == *target || Self::is_integer_widening(src, target))
            })
            .cloned()
    }

    /// CV1a/CV2: reject a value that can't fit the slot it's going into.
    ///
    /// Only for positions that know which side is the source — assignment,
    /// field, return, and a call's arguments. Plain `unify` sees the two types
    /// in whichever order it happens to get them, so it can only ask "are these
    /// related by widening", which is true of a narrowing read backwards. That
    /// is how `v.push(big_u64)` on a `Vec<u8>` type-checked and then the
    /// backends disagreed about it — the interpreter kept 300, native truncated
    /// to 44 (#649).
    pub(super) fn check_fits(
        &mut self,
        source: &Type,
        target: &Type,
        span: Span,
    ) -> Result<(), TypeError> {
        let source = self.ctx.apply(source);
        let target = self.ctx.apply(target);

        // A pointer's element type is part of it (mem.unsafe, struct.c-interop/
        // TM2). Nothing converts here — the pointer is an address and the reader
        // picks the stride from its own type — so `*i64` where `*i32` is wanted
        // is a different pointer, not a narrowing with a policy to choose.
        //
        // Only checked at a position that knows which side is the source, same
        // as the integer rule below. `import c` translates `int` to `c_int`, and
        // handing `Vec<i64>.as_ptr()` to a `const int *` parameter used to pass
        // in silence: the C side then read the 64-bit buffer as 32-bit ints and
        // returned arithmetic that looked fine (#947).
        // A pointer into a `*T?` slot fills the present side, which is the
        // pointer the element type is checked against: `*i64` where C wants
        // a `const int *` is wrong whether or not the header lets it be NULL.
        if let (Type::RawPtr(_), Type::Result { ok, err }) = (&source, &target) {
            if matches!(self.ctx.apply(err), Type::None) {
                let ok = (**ok).clone();
                return self.check_fits(&source, &ok, span);
            }
        }
        if let (Type::RawPtr(from), Type::RawPtr(to)) = (&source, &target) {
            let from_inner = self.resolve_named(&self.ctx.apply(from));
            let to_inner = self.resolve_named(&self.ctx.apply(to));
            // `*T` into a `*void` slot is the whole point of `*void`. The other
            // direction isn't: an address with no element type doesn't become
            // one by being assigned somewhere, so it needs `cast<T>()`.
            if to_inner == Type::Unit {
                return Ok(());
            }
            // A pointer reads and writes its pointee, so the two pointees are
            // one type. Unify first so a pointee still open inside (`Vec<?T>`
            // from `Vec.from([1])`) settles to the `Vec<i64>` it is about to
            // become (#2611); then compare, because `unify` lets integers
            // widen and `*i64` is not a `*i32` (#947).
            let settled = self.unify(&from_inner, &to_inner, span).is_ok()
                && self.resolve_named(&self.ctx.apply(&from_inner))
                    == self.resolve_named(&self.ctx.apply(&to_inner));
            if !settled {
                return Err(TypeError::PointeeMismatch {
                    from: self.ctx.apply(&source),
                    to: self.ctx.apply(&target),
                    span,
                });
            }
            return Ok(());
        }

        // An error side never narrows (type.errors/ER11, ER31): a `Fault | Other`
        // value in a `Fault` slot would hold an `Other` the slot can't say it
        // has. Plain `unify` checks a single type against
        // a union in whichever order it gets them, so it said yes both ways —
        // and then the interpreter kept the `Other` while native read its
        // member index as a `Fault` tag (#1520).
        if let (Type::Result { err: from_err, .. }, Type::Result { err: to_err, .. }) =
            (&source, &target)
        {
            if let Some(extra) = self.error_member_missing_from(from_err, to_err) {
                return Err(TypeError::ErrorUnionNarrowing {
                    from: source.clone(),
                    to: target.clone(),
                    extra,
                    span,
                });
            }
        }

        if Self::int_shape(&source).is_none() || Self::int_shape(&target).is_none() {
            return Ok(());
        }
        if source == target || Self::is_integer_widening(&source, &target) {
            return Ok(());
        }
        Err(TypeError::NarrowingNeedsPolicy { from: source, to: target, span })
    }

    /// Is `value` one of the error types in `members`?
    ///
    /// A generic error whose argument isn't known yet (`GrowError.Closed` is
    /// `GrowError<_>` until the slot says which) is the member that has its
    /// head, when exactly one does: it can't be the success side, and the
    /// unify that follows settles the argument. Deciding on exact equality
    /// alone sent it to the success side, and the author was told to change a
    /// `GrowError` into a `string` (#1853).
    fn error_member_for(&mut self, members: &[Type], value: &Type, span: Span) -> bool {
        if members.iter().any(|m| m == value) {
            return true;
        }
        // An error type nothing has fixed yet (`E` in `E or void`) is not a
        // reason to call the value an error: a `void` body is the success
        // side there, and `E` is settled by the values that really are errors.
        // Only a member with a head to match counts.
        let has_head = |t: &Type| !matches!(self.ctx.apply(t), Type::Var(_));
        if !has_head(value) {
            return false;
        }
        let open: Vec<&Type> =
            members.iter().filter(|m| has_head(m) && self.fits_with_holes(m, value)).collect();
        let [only] = open.as_slice() else { return false };
        let only = (*only).clone();
        self.unify(&only, value, span).is_ok()
    }

    /// A declared generic's name and arguments, by id or by the name it
    /// hasn't been settled from.
    fn generic_head_args<'a>(&self, t: &'a Type) -> Option<(String, &'a [rask_types::GenericArg])> {
        match t {
            Type::Generic { base, args } => Some((self.types.type_name(*base), args.as_slice())),
            Type::UnresolvedGeneric { name, args } => Some((name.clone(), args.as_slice())),
            _ => None,
        }
    }

    /// Could `value` be `member` once the type variables in either are
    /// settled? Variables match anything; everything else matches by shape.
    pub(super) fn fits_with_holes(&self, member: &Type, value: &Type) -> bool {
        let (member, value) = (self.ctx.apply(member), self.ctx.apply(value));
        let args_fit = |a: &[rask_types::GenericArg], b: &[rask_types::GenericArg]| {
            a.len() == b.len()
                && a.iter().zip(b).all(|(x, y)| match (x, y) {
                    (rask_types::GenericArg::Type(x), rask_types::GenericArg::Type(y)) => {
                        self.fits_with_holes(x, y)
                    }
                    (x, y) => x == y,
                })
        };
        if let (Some((h1, a1)), Some((h2, a2))) = (self.generic_head_args(&member), self.generic_head_args(&value)) {
            return h1 == h2 && args_fit(a1, a2);
        }
        match (&member, &value) {
            (Type::Var(x), Type::Var(y)) if x == y => true,
            // A literal's variable only fits the family it can become: a
            // `{float}` is never an `i64`, so `E<f64> | E<i64>` still has one
            // member a `2.25` payload can be.
            (Type::Var(id), other) | (other, Type::Var(id)) => {
                use super::inference::LiteralKind;
                match self.ctx.literal_vars.get(id) {
                    Some(LiteralKind::Float) => Self::is_float_type(other) || matches!(other, Type::Var(_)),
                    Some(LiteralKind::Integer) => Self::is_integer_type(other) || matches!(other, Type::Var(_)),
                    None => true,
                }
            }
            (Type::Tuple(x), Type::Tuple(y)) => {
                x.len() == y.len() && x.iter().zip(y).all(|(x, y)| self.fits_with_holes(x, y))
            }
            (Type::Array { elem: x, len: l1 }, Type::Array { elem: y, len: l2 })
            | (Type::SimdVector { elem: x, lanes: l1 }, Type::SimdVector { elem: y, lanes: l2 }) => {
                l1 == l2 && self.fits_with_holes(x, y)
            }
            _ => member == value,
        }
    }

    /// The first error type `from` can hold that `to` can't, when both are
    /// settled nominal errors or unions of them. `None` when every member fits,
    /// and when either side is still open, absent (`T?`) or an interface —
    /// those are decided elsewhere.
    fn error_member_missing_from(&self, from: &Type, to: &Type) -> Option<Type> {
        let members = |t: &Type| -> Option<Vec<Type>> {
            let t = self.resolve_named(&self.ctx.apply(t));
            let list = match t {
                Type::Union(ms) => ms.iter().map(|m| self.resolve_named(&self.ctx.apply(m))).collect(),
                single => vec![single],
            };
            list.iter()
                .all(|m| matches!(m, Type::Named(_) | Type::Generic { .. }))
                .then_some(list)
        };
        let (from, to) = (members(from)?, members(to)?);
        // A member still open at an argument (`GrowError<_>`) is the one in
        // `to` it can become; the unify after this settles which.
        from.into_iter().find(|m| !to.iter().any(|t| self.fits_with_holes(t, m)))
    }

    /// The narrowest and widest an integer type is on any target, and its
    /// signedness; `None` if it isn't an integer. Only `usize` and `isize`
    /// differ: 32 bits on a 32-bit target, 64 on a 64-bit one.
    pub(super) fn int_shape(ty: &Type) -> Option<(u32, u32, bool)> {
        let fixed = |bits, signed| (bits, bits, signed);
        Some(match ty {
            Type::I8 => fixed(8, true),
            Type::I16 => fixed(16, true),
            Type::I32 => fixed(32, true),
            Type::I64 => fixed(64, true),
            Type::I128 => fixed(128, true),
            Type::Isize => (32, 64, true),
            Type::U8 => fixed(8, false),
            Type::U16 => fixed(16, false),
            Type::U32 => fixed(32, false),
            Type::U64 => fixed(64, false),
            Type::U128 => fixed(128, false),
            Type::Usize => (32, 64, false),
            _ => return None,
        })
    }

    /// Can every value of `from` be represented in `to`?
    ///
    /// This is the whole test for whether a conversion is implicit
    /// (type.primitives/CV1a). A conversion that cannot fail tells the reader
    /// nothing, and ceremony that informs nobody is a design bug
    /// (NORTH_STAR commitment 5) — so it's implicit. A conversion that *can*
    /// fail has to be written, and there are named verbs for those
    /// (`to`, `wrap`, `clamp`, `round`, `floor`, `ceil`).
    ///
    /// Cross-sign is allowed in exactly one direction and only when the target
    /// is strictly wider: every `u32` fits an `i64`, so rejecting that protected
    /// nobody. `u64` → `i64` stays rejected because a `u64` above `i64::MAX`
    /// doesn't fit, and `i*` → `u*` never coerces because negatives never fit.
    ///
    /// Asked at positions (assignment, argument, return, field) and between an
    /// arithmetic operator's operands, where the narrower side widens to the
    /// other (`widened_integer_result`). Where neither fits the other there's no
    /// answer: C picks one anyway, and it's why `-1 < 1u` is true there.
    pub(super) fn is_integer_widening(from: &Type, to: &Type) -> bool {
        // On every target: the widest the source can be against the narrowest
        // the target can be. `usize` → `u64` fits everywhere; `u64` → `usize`
        // doesn't fit on a 32-bit target, so it isn't implicit on any (VS7a's
        // reason: a program means the same thing wherever it's built).
        let (Some((_, from_bits, from_signed)), Some((to_bits, _, to_signed))) =
            (Self::int_shape(from), Self::int_shape(to))
        else {
            return false;
        };
        match (from_signed, to_signed) {
            // Same signedness: fits when the target is no narrower.
            (true, true) | (false, false) => from_bits <= to_bits,
            // Unsigned into signed: the target loses a bit to the sign, so it
            // has to be strictly wider. u8 → i16 fits; u8 → i8 does not.
            (false, true) => from_bits < to_bits,
            // Signed into unsigned: negatives have nowhere to go.
            (true, false) => false,
        }
    }
}

/// Two lengths that differ are reported as the types that hold them, as
/// arrays are: "expected `4`, found `3`" named neither `Buf<4>` nor `Buf<3>`.
fn lengths_as_whole(e: TypeError, whole1: &Type, whole2: &Type) -> TypeError {
    match e {
        TypeError::Mismatch { expected: Type::Len(_), found: Type::Len(_), span, .. } => TypeError::Mismatch {
            expected: whole1.clone(),
            found: whole2.clone(),
            span,
            convert: Default::default(),
        },
        e => e,
    }
}

/// Whether a branch that still holds unsolved variables could turn out to
/// be `want` once they're solved: the same shape, with each variable free
/// to be anything. `Vec<?T>` could be `Vec<string>`; `Vec<?T>` can never
/// be `Bad`, whatever `?T` becomes. A type-pattern arm against an open
/// branch waits only while this holds, and once one open branch is the
/// only one that could be the arm's type, the arm settles it.
pub(super) fn open_branch_could_be(branch: &Type, want: &Type) -> bool {
    branch.has_unsolved_var() && could_become(branch, want)
}

fn could_become(have: &Type, want: &Type) -> bool {
    let args_fit = |x: &[GenericArg], y: &[GenericArg]| {
        x.len() == y.len()
            && x.iter().zip(y).all(|(a, b)| match (a, b) {
                (GenericArg::Type(a), GenericArg::Type(b)) => could_become(a, b),
            })
    };
    match (have, want) {
        (Type::Var(_), _) => true,
        (Type::Generic { base: a, args: x }, Type::Generic { base: b, args: y }) => a == b && args_fit(x, y),
        (Type::Tuple(x), Type::Tuple(y)) => x.len() == y.len() && x.iter().zip(y).all(|(a, b)| could_become(a, b)),
        (Type::Result { ok: a, err: b }, Type::Result { ok: c, err: d }) => could_become(a, c) && could_become(b, d),
        (Type::RawPtr(a), Type::RawPtr(b)) => could_become(a, b),
        _ => have == want,
    }
}
