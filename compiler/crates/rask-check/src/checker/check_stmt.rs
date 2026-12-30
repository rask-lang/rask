// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Statement type checking.

use rask_ast::coercion::CoercionSite;
use rask_ast::expr::{Expr, ExprKind};
use rask_ast::stmt::{ForBinding, Stmt, StmtKind};
use rask_ast::ty::ParamMode;
use rask_ast::Span;

use super::errors::TypeError;
use super::inference::TypeConstraint;
use super::check_expr::ContainerElem;
use super::TypeChecker;

use rask_types::Type;

/// One inline `.read()`/`.write()` found inside an expression: which
/// verb, how the receiver was written, and where.
struct SyncAccess {
    method: String,
    recv: String,
    span: Span,
}

impl TypeChecker {
    /// A `comptime if` inside a `comptime for` is settled while the loop
    /// unrolls (ctrl.comptime/CT56), so its conditions, `else if` links
    /// included, may read the loop's item, module consts, literals and
    /// `reflect` answers. A local of the function holds a run-time value:
    /// the interpreter used to read it anyway and native failed in lowering
    /// with a message about the loop (#1881).
    pub(super) fn check_unrolled_comptime_if(&mut self, stmt: &Stmt) {
        struct Names<'a>(Vec<&'a Expr>);
        impl<'a> rask_ast::visit::Visit<'a> for Names<'a> {
            fn expr(&mut self, e: &'a Expr) -> bool {
                if matches!(e.kind, ExprKind::Ident(_)) {
                    self.0.push(e);
                }
                // A closure's parameters are its own, not the function's.
                !matches!(e.kind, ExprKind::Closure { .. })
            }
        }
        let Some((cond, _, mut rest)) = rask_ast::comptime_if::parts(stmt) else { return };
        let mut names = Names(Vec::new());
        rask_ast::visit::visit_expr(cond, &mut names);
        while let Some(ExprKind::If { cond, else_branch, .. }) = rest.map(|e| &e.kind) {
            rask_ast::visit::visit_expr(cond, &mut names);
            rest = else_branch.as_deref();
        }
        let mut reported = std::collections::HashSet::new();
        for e in names.0 {
            let ExprKind::Ident(n) = &e.kind else { continue };
            let Some(d) = self.local_types.iter().rposition(|scope| scope.contains_key(n)) else { continue };
            // A module const is decided before the loop unrolls, and a
            // `comptime N: usize` generic parameter is a constant of the instance.
            if matches!(self.local_types[d].get(n), Some((_, super::BindingKind::ModuleConst)))
                || self.comptime_for_bindings.contains(&(n.clone(), d))
                || self.is_length_param(n)
                || !reported.insert(n.clone())
            {
                continue;
            }
            self.errors.push(TypeError::ComptimeIfReadsRuntime { name: n.clone(), span: e.span });
        }
    }

    /// Type a `for` binding takes when iterating `iter_ty`.
    ///
    /// The element type is spelled out wherever it can be read off the
    /// container: leaving it a free var loses the element's identity, and a
    /// `Vec<any Interface>` binding then has no interface to dispatch against.
    ///
    /// Everything else gets a fresh var plus an `ElementOf` constraint — either
    /// because the container is a field access whose type hasn't resolved yet,
    /// or because it genuinely can't say (a bare `Range` carries no element
    /// type, so the body's arithmetic pins the width). The constraint is what
    /// reports a container that turns out not to be iterable at all.
    ///
    /// This is deliberately *not* the `Index` constraint, though both wait on
    /// the same field to resolve: indexing a container and iterating it don't
    /// agree on a Map. `m[k]` is a `V` while `for e in m` is a `(K, V)`,
    /// and `p[h]` is a `T` while `for h in p` is a `Handle<T>`.
    fn iter_elem_type(&mut self, iter_ty: &Type, iter: &Expr) -> Type {
        let (node, span) = (iter.id, iter.span);
        if let Some(text) = crate::lent_items::place_text(iter) {
            self.loop_sources.insert(node, text);
        }
        // `for x in 5`: the literal is still a variable, and an open
        // container waits. Nothing it waited for would make a number
        // iterable; native segfaulted.
        let resolved = self.settle_number(iter_ty);
        if matches!(resolved, Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128
            | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128
            | Type::Isize | Type::Usize | Type::F32 | Type::F64)
        {
            self.errors.push(TypeError::NotIterable { found: resolved, shape: crate::checker::NotIterableShape::Value, span });
            return Type::Error;
        }
        if let ContainerElem::Known(elem) = self.container_elem_type(&resolved) {
            return elem;
        }
        let elem = self.ctx.fresh_var();
        // A field's type is a deferred `HasField`, so the container can still be
        // unresolved here. Tie the element to it and come back once it settles —
        // otherwise `for t in self.tables` leaves `t` open forever and every
        // binding derived from it reports E0361 (#632).
        self.ctx.add_constraint(TypeConstraint::ElementOf {
            container: iter_ty.clone(),
            elem: elem.clone(),
            node,
            span,
        });
        elem
    }

    /// SEQ45: `for mutate x in src` needs a source that lends its items for
    /// writing. A `Sequence<T>` lends them read-only, so the loop compiled and
    /// every write landed in a copy (#1512). A `Set` reaches the same place:
    /// it's walked through its `as_sequence()` (SEQ48), and its values are its
    /// keys besides.
    pub(super) fn validate_for_mutate_sources(&mut self) {
        for (node, ty, span) in std::mem::take(&mut self.pending_for_mutate) {
            let resolved = self.resolve_named(&self.ctx.apply(&ty));
            if matches!(resolved, Type::ArrayView(_)) && !self.writable_views.contains(&node) {
                self.errors.push(TypeError::ArrayViewWrite { how: super::errors::ArrayViewWriteKind::ForMutate, span });
                continue;
            }
            // A rack's loop hands out links, and a link already writes the
            // node it names. `mutate` would only let the body point the
            // binding at another node, which changes nothing in the rack.
            if self.generic_base_name(&resolved) == Some("Rack") {
                self.errors.push(TypeError::ForMutateOverRack { found: resolved, span });
                continue;
            }
            let through_as_sequence = self.sequence_coercions.contains_key(&node);
            let read_only = through_as_sequence
                || matches!(self.sequence_element(&resolved), Some((_, ParamMode::Borrow)));
            if read_only {
                self.errors.push(TypeError::ForMutateReadOnlySource {
                    found: resolved,
                    through_as_sequence,
                    span,
                });
            }
        }
    }

    // ------------------------------------------------------------------------
    // Statement Checking
    // ------------------------------------------------------------------------

    pub(super) fn check_stmt(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::Expr(expr) => {
                self.infer_stmt_expr(expr);
                // E5: Bare sync access without chaining is a compile error
                self.check_bare_sync_access(expr);
                // ESAD Phase 1: Clear borrows at statement end (semicolon)
                self.clear_expression_borrows();
            }
            StmtKind::Mut { name, name_span, ty, init } => {
                // A `mut` can be reassigned, so whatever this name meant to
                // `value.(name)` before, it doesn't now.
                self.note_comptime_string(name, false);
                let (init_ty, declared_ty) = if let Some(ty_str) = ty {
                    // AN8: an annotation name here would leave the binding
                    // asking for a value nothing can produce, and the type
                    // error would blame the initializer for it.
                    self.reject_annotation_binding_type(ty_str, *name_span);
                    self.infer_initializer_of_written(ty_str, *name_span, init)
                } else {
                    (self.infer_expr(init), None)
                };
                let binding_ty = if let Some(declared) = declared_ty {
                    // ER11/optionals: at binding position, only the optional
                    // shape (T or none) widens. Bare T into T or E (E ≠ none)
                    // is rejected so the error-branch coercion stays visible.
                    self.coerce_into(
                        CoercionSite::AnnotatedBinding,
                        init_ty,
                        declared.clone(),
                        Some(init.id),
                        stmt.span,
                    );
                    self.define_local(name.clone(), declared.clone());
                    declared
                } else {
                    self.define_local(name.clone(), init_ty.clone());
                    self.note_inferred_type_bounds(&init_ty, *name_span, init.span);
                    init_ty
                };
                self.span_types.insert((name_span.start, name_span.end, name_span.file_id), binding_ty.clone());
                // The statement's own type is what it binds.
                self.node_types.insert(stmt.id, binding_ty.clone());
                // RC1/RC3: a `Vec`/`Map` binding can't hold linear elements.
                self.note_container_site(*name_span, binding_ty);
                // E5: Cannot store sync access result in a variable
                self.check_sync_access_in_binding(init);
                self.clear_expression_borrows();
            }
            StmtKind::Let { name, name_span, ty, init } => {
                // CT53: a `let` bound to a compile-time string can name a field
                // in `value.(name)`. MIR records the same fact to do the
                // rewrite; this records whether it will be able to, so a name
                // that won't is an error here rather than a lowering failure.
                let known = self.comptime_field_name_shape(init);
                self.note_comptime_string(name, known);
                let (init_ty, declared_ty) = if let Some(ty_str) = ty {
                    // AN8: an annotation name here would leave the binding
                    // asking for a value nothing can produce, and the type
                    // error would blame the initializer for it.
                    self.reject_annotation_binding_type(ty_str, *name_span);
                    self.infer_initializer_of_written(ty_str, *name_span, init)
                } else {
                    (self.infer_expr(init), None)
                };
                // type.enums/PM8: a capital never binds, so `let Dot = s` on a
                // `Shape` is the pattern `Dot`, which a `Circle` gets past.
                if declared_ty.is_none()
                    && name.starts_with(|c: char| c.is_ascii_uppercase())
                    && self.variant_of_scrutinee(name, &init_ty).is_some()
                {
                    let pattern = rask_ast::expr::Pattern::new(
                        rask_ast::NodeId::DUMMY,
                        rask_ast::expr::PatternKind::Ident(name.clone()),
                        *name_span,
                    );
                    self.reject_refutable_let(&pattern, &init_ty, stmt.span);
                }
                let binding_ty = if let Some(declared) = declared_ty {
                    // ER11/optionals: at binding position, only the optional
                    // shape (T or none) widens — same rule as Mut above.
                    self.coerce_into(
                        CoercionSite::AnnotatedBinding,
                        init_ty,
                        declared.clone(),
                        Some(init.id),
                        stmt.span,
                    );
                    self.define_local_const(name.clone(), declared.clone());
                    declared
                } else {
                    self.define_local_const(name.clone(), init_ty.clone());
                    self.note_inferred_type_bounds(&init_ty, *name_span, init.span);
                    init_ty
                };
                self.span_types.insert((name_span.start, name_span.end, name_span.file_id), binding_ty.clone());
                // The statement's own type is what it binds.
                self.node_types.insert(stmt.id, binding_ty.clone());
                // RC1/RC3: a `Vec`/`Map` binding can't hold linear elements.
                self.note_container_site(*name_span, binding_ty);
                // E5: Cannot store sync access result in a variable
                self.check_sync_access_in_binding(init);
                self.clear_expression_borrows();
            }
            StmtKind::Assign { target, value, .. } => {
                // Reject mutation of read-only bindings (const) and read-only
                // parameters (default params). `const` is deep: rebinding,
                // index/field assign, and mutating method calls all forbidden.
                if let Some(root) = Self::root_ident_name(target) {
                    // Writing *through* a reference is not mutating the binding
                    // that holds it: `l.field = v` on a `Link<T>` lands in the
                    // node, because a link is the node's address. Only a bare
                    // rebind (`l = other`) mutates the binding.
                    //
                    // Whether the root is such a reference depends on its type,
                    // and at this point the type is often still a variable — a
                    // link bound by `if e.target? as t` comes from a deferred
                    // `HasField`. So field and index writes are always judged in
                    // `validate_pending_mutations`, after solving, and never here.
                    // One decision site, reading a resolved type.
                    let writes_through_place = Self::place_object(target).is_some();
                    if writes_through_place {
                        if let Some(kind) = self.lookup_binding_kind(&root) {
                            let steps = Self::place_steps(target);
                            self.pending_mutations.push(super::PendingMutation {
                                root: root.clone(),
                                ty: self.lookup_local(&root).unwrap_or(Type::Error),
                                kind,
                                span: stmt.span,
                                steps,
                                call: None,
                            });
                        }
                    } else {
                        match self.lookup_binding_kind(&root) {
                            Some(super::BindingKind::Let) => {
                                self.errors.push(TypeError::MutateConst {
                                    name: root.clone(),
                                    span: stmt.span,
                                });
                            }
                            // PS2: `AA = 3` in a function rebound a module
                            // `const` for every task at once.
                            Some(super::BindingKind::ModuleConst) => {
                                let ty = self.lookup_local(&root).unwrap_or(Type::Error);
                                let ty = self.render_type(&self.ctx.apply(&ty));
                                self.errors.push(TypeError::MutatePackageState {
                                    name: root.clone(),
                                    ty,
                                    span: stmt.span,
                                });
                            }
                            Some(super::BindingKind::WithRead) => {
                                self.errors.push(TypeError::MutateWithBinding {
                                    name: root.clone(),
                                    span: stmt.span,
                                });
                            }
                            Some(super::BindingKind::Param) => {
                                let declared = self.lookup_local(&root).unwrap_or(Type::Error);
                                self.refuse_param_write(root.clone(), stmt.span, &declared);
                            }
                            Some(super::BindingKind::Bound(from)) => {
                                self.errors.push(TypeError::MutateBoundName {
                                    name: root.clone(),
                                    from,
                                    span: stmt.span,
                                });
                            }
                            // `s = Tiny(..)` on `mutate s: any Src`: the caller
                            // lent a value of its own type, and the new one may
                            // be another type that doesn't fit its slot.
                            Some(super::BindingKind::WithView) => {
                                self.errors.push(TypeError::RepointArrayView { name: root.clone(), span: stmt.span });
                            }
                            Some(super::BindingKind::MutateParam) => {
                                let ty = self.lookup_local(&root).unwrap_or(Type::Error);
                                if matches!(self.resolve_named(&self.ctx.apply(&ty)), Type::ArrayView(_)) {
                                    self.errors.push(TypeError::RepointArrayView { name: root.clone(), span: stmt.span });
                                }
                                if let Type::InterfaceObject { interface_name, .. } = self.ctx.apply(&ty) {
                                    self.errors.push(TypeError::ReplaceLentInterface {
                                        name: root.clone(),
                                        interface: interface_name,
                                        span: stmt.span,
                                    });
                                }
                            }
                            _ => {}
                        }
                    }

                }
                self.in_assign_target = true;
                let target_ty = self.infer_expr(target);
                self.in_assign_target = false;
                self.check_assignment_target(target);
                // RC5: writing over `v[i]` drops what was there.
                if let rask_ast::expr::ExprKind::Index { object, .. } = &target.kind {
                    if let Some(container) = self.node_types.get(&object.id).cloned() {
                        self.pending_element_uses.push((stmt.span, container, "=".to_string()));
                    }
                }

                // `*x = v` requires unsafe only when `x` really is a raw
                // pointer. Writing through an `Owned` is a mutable borrow
                // (mem.owned/OW3), not a raw-pointer store. Checked here rather
                // than before the target is inferred, because "what is x" is
                // the whole question and there's no answer until then (#737).
                if let rask_ast::expr::ExprKind::Unary {
                    op: rask_ast::expr::UnaryOp::Deref, operand,
                } = &target.kind {
                    let operand_ty = self
                        .node_types
                        .get(&operand.id)
                        .map(|t| self.ctx.apply(t));
                    let needs_unsafe = match operand_ty {
                        Some(t) => matches!(t, Type::RawPtr(_) | Type::Var(_)),
                        // Never inferred — can't prove it's safe.
                        None => true,
                    };
                    if needs_unsafe {
                        self.unsafe_ops.push((stmt.span, super::UnsafeCategory::PointerDerefWrite));
                        if !self.in_unsafe {
                            self.errors.push(TypeError::UnsafeRequired {
                                operation: "pointer dereference write".to_string(),
                                span: stmt.span,
                            });
                        }
                    }
                }
                let value_ty = self.infer_expr_expecting(value, &target_ty);
                // Assignment is a widening position (optionals/O-widen, SYNTAX L521):
                // the optional shape `T` widens to `T?` at the lvalue, same as a
                // binding. Bind keeps `T or E` (E ≠ none) strict.
                self.coerce_into(CoercionSite::Assignment, value_ty, target_ty, Some(value.id), stmt.span);
                self.clear_expression_borrows();
            }
            StmtKind::Return(value) => {
                self.check_exit_from_ensure("return", None, stmt.span);
                // A `@noreturn` function's result is "never comes back", so
                // there is nothing a `return` could hand back.
                if let Some(expected) = &self.current_return_type {
                    if matches!(self.ctx.apply(expected), Type::Never) {
                        self.errors.push(TypeError::NoReturnReturns { span: stmt.span });
                    }
                }
                let ret_ty = if let Some(expr) = value {
                    let ty = if let Some(shape) = self.refused_return_shape.clone() {
                        self.infer_into_refused(expr, Some(shape))
                    } else if let Some(expected) = &self.current_return_type.clone() {
                        // Expecting `T or E`, the value is asked for as the `T`, so
                        // `return 42` infers the ok side's type. An optional is a
                        // `Result` whose error is `none` and isn't peeled: `none`
                        // takes its type from the slot, and `return none` from an
                        // `-> i64??` was typed an `i64?` and then wrapped into a
                        // present outer layer (#2044).
                        let applied = self.ctx.apply(expected);
                        let effective = match &applied {
                            Type::Result { ok, .. } if !applied.is_option() => (**ok).clone(),
                            _ => expected.clone(),
                        };
                        self.infer_expr_expecting(expr, &effective)
                    } else {
                        self.infer_expr(expr)
                    };
                    // `return s.read()` hands back what the lock guarded after
                    // the lock is gone, the same as `let r = s.read()` (R5).
                    self.check_unchained_sync(expr, false);
                    ty
                } else {
                    Type::Unit
                };
                // A test or benchmark has no return type, which the `try`
                // checks read as "the error ends the test". It returns
                // nothing all the same: `return 0` passed here and native
                // codegen then failed on a value the test has no slot for
                // (#2345).
                let expected = if self.in_test_body && self.current_return_type.is_none() {
                    if let Some(v) = value {
                        self.errors.push(TypeError::ValueFromTest { span: v.span });
                    }
                    None
                } else {
                    self.current_return_type.clone()
                };
                if let (Some(held), true) = (self.held_returns.as_mut(), self.accumulate_errors) {
                    // The function's own return, with its type still open:
                    // coerced once the body says what shape it has (GC7).
                    held.push((ret_ty, value.as_ref().map(|e| e.id), stmt.span));
                } else if let Some(expected) = &expected {
                    // Defer auto-wrap — the solver resolves this after
                    // method/field constraints are solved, so we know if the
                    // return expression is already a Result or needs wrapping.
                    // Return position permits the full ER9 wrap.
                    self.coerce_into(
                        CoercionSite::Return,
                        ret_ty,
                        expected.clone(),
                        value.as_ref().map(|e| e.id),
                        stmt.span,
                    );
                }
                self.clear_expression_borrows();
            }
            StmtKind::While { cond, body, label } => {
                // The condition's bindings reach the body, bound afresh on
                // each iteration, and nothing after the loop.
                self.push_scope();
                let cond_ty = self.infer_cond(cond, super::BindingReach::Onward);
                self.ctx
                    .add_constraint(TypeConstraint::Equal(Type::Bool, cond_ty, stmt.span));
                self.loop_forms.push(super::LoopFrame { form: "while", header: stmt.span, label: label.clone(), value: None });
                for s in body {
                    self.check_stmt(s);
                }
                self.loop_forms.pop();
                self.pop_scope();
            }
            StmtKind::For { binding, iter, body, mutate, label } => {
                let (iter_ty, float_step) = self.infer_loop_iterable(iter);
                if !float_step {
                    self.pending_loop_ranges.push((iter_ty.clone(), iter.span));
                }
                if !matches!(iter.kind, ExprKind::Ident(_) | ExprKind::Field { .. } | ExprKind::Index { .. }) {
                    self.pending_owned_loops.push((iter.span, iter_ty.clone()));
                }
                self.push_scope();
                let elem_ty = self.iter_elem_type(&iter_ty, iter);
                if *mutate {
                    self.pending_for_mutate.push((iter.id, iter_ty.clone(), iter.span));
                    // The loop writes into what it walks, so that has to be
                    // writable: `for mutate x in v` on a `let v` changed `v`.
                    // Judged after solving, like any write through a place.
                    if let Some(root) = Self::root_ident_name(iter) {
                        if let Some(kind) = self.lookup_binding_kind(&root) {
                            let mut steps = Vec::new();
                            let mut place: &rask_ast::expr::Expr = iter;
                            while let ExprKind::Field { object, .. } | ExprKind::Index { object, .. } = &place.kind {
                                steps.push(object.id);
                                place = object;
                            }
                            self.pending_mutations.push(super::PendingMutation {
                                root: root.clone(),
                                ty: self.lookup_local(&root).unwrap_or(Type::Error),
                                kind,
                                span: iter.span,
                                steps,
                                call: None,
                            });
                        }
                    }
                }
                // std.iteration/I1: a plain `for` yields elements read-only;
                // `for mutate x in xs` is the mode whose writes reach the
                // collection. Nothing enforced this, so `for c in xs { c.n += 1 }`
                // compiled and then the backends disagreed — the interpreter
                // wrote through to the element, native dropped the write.
                let define = |c: &mut Self, name: String, ty: Type| {
                    if *mutate {
                        c.define_local(name, ty);
                    } else {
                        c.define_local_bound(name, ty, super::BoundFrom::Element);
                    }
                };
                match binding {
                    ForBinding::Single(name) => define(self, name.clone(), elem_ty),
                    ForBinding::Tuple(names) => {
                        // Each name takes its position in the element tuple.
                        // They used to get fresh unconstrained variables, so
                        // `for (k, v) in m { k.len() }` left `k` with no type at
                        // all — and the program compiled only because MIR guessed
                        // the receiver from the variable's tracked prefix, the
                        // last of the nine dispatch fallbacks (#425).
                        let elems: Vec<Type> = match self.ctx.apply(&elem_ty) {
                            Type::Tuple(elems) if elems.len() == names.len() => elems,
                            tuple @ Type::Tuple(_) => {
                                self.errors.push(TypeError::TupleArity {
                                    names: names.len(),
                                    tuple,
                                    span: iter.span,
                                });
                                names.iter().map(|_| Type::Error).collect()
                            }
                            // Still open: the element comes from a chain like
                            // `.lines().enumerate()`, whose tuple only appears
                            // once the solver runs. Fresh variables alone left
                            // the names untyped forever, so `line.trim()` died
                            // in lowering (#1022). Say the element IS a tuple of
                            // these parts and let the solver fill them in.
                            open => {
                                let parts: Vec<Type> =
                                    names.iter().map(|_| self.ctx.fresh_var()).collect();
                                if matches!(open, Type::Var(_)) {
                                    self.ctx.add_constraint(TypeConstraint::Equal(
                                        Type::Tuple(parts.clone()),
                                        elem_ty.clone(),
                                        iter.span,
                                    ));
                                }
                                parts
                            }
                        };
                        for (name, ty) in names.iter().zip(elems) {
                            define(self, name.clone(), ty);
                        }
                    }
                }
                self.loop_forms.push(super::LoopFrame { form: "for", header: stmt.span, label: label.clone(), value: None });
                for s in body {
                    self.check_stmt(s);
                }
                self.loop_forms.pop();
                self.pop_scope();
            }
            StmtKind::Break { label, value, .. } => {
                self.check_exit_from_ensure("break", label.as_deref(), stmt.span);
                // The loop this leaves: the innermost, or the one named.
                let target = match label {
                    None => self.loop_forms.last().cloned(),
                    Some(l) => self.loop_forms.iter().rev().find(|f| f.label.as_deref() == Some(l)).cloned(),
                };
                if value.is_none() {
                    // A plain `break` out of a value-producing `loop` gives
                    // it `void`: `let x: i32 = loop { break }` was accepted,
                    // and the two backends printed 0 and `()`.
                    if let Some(loop_ty) = target.as_ref().and_then(|f| f.value.clone()) {
                        if let Err(e) = self.unify(&loop_ty, &Type::Unit, stmt.span) {
                            self.errors.push(e);
                        }
                    }
                }
                if let Some(v) = value {
                    // CF20/CF21: `loop` is the form that produces a value.
                    // A `while` or a `for` is a statement — there is nowhere
                    // for the value to go when the condition goes false.
                    //
                    // Only for an unlabelled break, which is the innermost
                    // loop. A labelled one names an outer loop this stack
                    // doesn't identify, and guessing the innermost would blame
                    // a `while` for a `break outer 42` aimed past it.
                    if let (None, Some(super::LoopFrame { form, header, .. })) =
                        (label.as_ref(), self.loop_forms.last().cloned())
                    {
                        if form != "loop" {
                            self.errors.push(TypeError::BreakValueFromStatementLoop {
                                form,
                                header,
                                span: v.span,
                            });
                        }
                    }
                    let ty = self.infer_expr(v);
                    self.check_unchained_sync(v, false);
                    if let Some(loop_ty) = target.as_ref().and_then(|f| f.value.clone()) {
                        if let Err(e) = self.unify(&ty, &loop_ty, v.span) {
                            self.errors.push(e);
                        }
                    }
                }
            }
            StmtKind::Continue(label) => {
                self.check_exit_from_ensure("continue", label.as_deref(), stmt.span);
            }
            StmtKind::Ensure { body, catch_handler } => {
                // ER4/ER3: cleanup has no caller to propagate to. Report the
                // `try` itself, then keep checking — the rest of the body is
                // still worth type-checking.
                Self::report_try_in(body, &|span| TypeError::TryInEnsure { region: "inside an `ensure` body", span }, &mut self.errors);
                let mut body_ty = None;
                let outer_floor = self.ensure_floor.replace(self.loop_forms.len());
                for (i, s) in body.iter().enumerate() {
                    let last = i + 1 == body.len();
                    match &s.kind {
                        // With a handler, the body's last expression is the
                        // value it looks at: an `if` or a `match` there is
                        // typed from its arms, as any block's tail is, not
                        // thrown away as a statement (#2918).
                        StmtKind::Expr(e) if last && catch_handler.is_some() => {
                            body_ty = Some(self.infer_expr(e));
                            self.check_bare_sync_access(e);
                            self.clear_expression_borrows();
                        }
                        _ => {
                            self.check_stmt(s);
                            if last {
                                body_ty = Self::ensure_body_value(&s.kind).and_then(|e| self.node_types.get(&e.id).cloned());
                            }
                        }
                    }
                }
                if let Some((name, handler)) = catch_handler {
                    Self::report_try_in(handler, &|span| TypeError::TryInEnsure { region: "in an `ensure` error handler", span }, &mut self.errors);
                    self.ensure_floor = Some(self.loop_forms.len());
                    // ER2: the handler binds the error branch of whatever the
                    // body's last expression produced. That type is still a
                    // variable here — the body is a method call — so tie the two
                    // together and let the solver settle it. Without a binding at
                    // all, `e.message()` had no receiver type and died in MIR
                    // lowering as an unresolved receiver.
                    let err_ty = self.ctx.fresh_var();
                    if let Some(body_ty) = body_ty {
                        self.ctx.add_constraint(TypeConstraint::ErrorBranch {
                            value: body_ty,
                            result: err_ty.clone(),
                            span: stmt.span,
                        });
                    }
                    self.push_scope();
                    self.define_local_const(name.clone(), err_ty);
                    for s in handler {
                        self.check_stmt(s);
                    }
                    self.pop_scope();
                }
                self.ensure_floor = outer_floor;
            }
            StmtKind::ComptimeIf(expr) => {
                if !self.comptime_for_bindings.is_empty() {
                    self.check_unrolled_comptime_if(stmt);
                }
                self.infer_stmt_expr(expr);
                self.check_bare_sync_access(expr);
                self.clear_expression_borrows();
            }
            StmtKind::Comptime(body) => {
                for s in body {
                    self.check_stmt(s);
                }
            }
            // One field of a struct literal's `comptime for` (std.encoding/E26).
            // Which field is known only once the loop unrolls, so the value is
            // checked against it on the recheck after template expansion.
            StmtKind::NamedArg { name, value } => {
                let name_ty = self.infer_expr(name);
                if let Err(e) = self.unify(&name_ty, &Type::String, name.span) {
                    self.errors.push(e);
                }
                self.infer_expr(value);
            }
            StmtKind::ComptimeFor { binding, iter, body, .. } => {
                // CT48–CT54: comptime for loop type checking
                let iter_ty = self.infer_expr(iter);
                self.push_scope();
                // The same element-type machinery an ordinary `for` uses. The
                // hand-written match this replaces knew about arrays and slices
                // and nothing else, so `reflect.fields<T>()` — a `Vec<FieldInfo>`
                // — fell through to a fresh variable with nothing tying it to the
                // iterable. `f` was then typeless for good, and `f.name` had no
                // type to dispatch a string method from or to infer a Vec's
                // element from (#931).
                let elem_ty = self.iter_elem_type(&iter_ty, iter);
                let unrolled = self.comptime_for_bindings.len();
                match binding {
                    ForBinding::Single(name) => {
                        self.define_local(name.clone(), elem_ty);
                        self.comptime_for_bindings.push((name.clone(), self.local_types.len() - 1));
                    }
                    ForBinding::Tuple(names) => {
                        let vars: Vec<_> = names.iter().map(|_| self.ctx.fresh_var()).collect();
                        for (name, var) in names.iter().zip(vars) {
                            self.define_local(name.clone(), var);
                        }
                    }
                }
                // The body's own scope, so a `let` there shadows the binding
                // rather than overwriting it in place.
                self.push_scope();
                for s in body {
                    self.check_stmt(s);
                }
                self.pop_scope();
                self.comptime_for_bindings.truncate(unrolled);
                self.pop_scope();
            }
            StmtKind::MutTuple { patterns, init } | StmtKind::LetTuple { patterns, init } => {
                let is_const = matches!(&stmt.kind, StmtKind::LetTuple { .. });
                let init_ty = self.infer_expr(init);
                self.bind_tuple_patterns(patterns, &init_ty, is_const, stmt.span);
            }
            // `let Point(x, y) = p` and the guard `let Circle(r) = s else { return }`.
            // The pattern types its own bindings, as a match arm's does, and
            // they live on after the statement. The `else` runs before any
            // are bound, so it is checked first and can't see them.
            StmtKind::LetPattern { pattern, init, is_mut, else_branch } => {
                let init_ty = self.infer_expr(init);
                if let Some(else_branch) = else_branch {
                    let else_ty = self.infer_expr(else_branch);
                    if !matches!(self.ctx.apply(&else_ty), Type::Never) {
                        self.errors.push(TypeError::GuardElseMustDiverge { span: else_branch.span });
                    }
                }
                let errors_before = self.errors.len();
                let bindings = self.check_pattern(pattern, &init_ty, stmt.span);
                // A pattern that is wrong in itself says so; what it would or
                // wouldn't match is beside the point.
                if self.errors.len() == errors_before {
                    match else_branch {
                        None => self.reject_refutable_let(pattern, &init_ty, stmt.span),
                        Some(else_branch) => self.reject_needless_guard(pattern, &init_ty, else_branch.span, stmt.span),
                    }
                }
                for (name, ty) in bindings {
                    if *is_mut {
                        self.define_local(name, ty);
                    } else {
                        self.define_local_const(name, ty);
                    }
                }
            }
            StmtKind::WhileLet { pattern, expr, body, label } => {
                let value_ty = self.infer_expr(expr);
                self.push_scope();
                let bindings = self.check_pattern(pattern, &value_ty, stmt.span);
                for (name, ty) in bindings {
                    self.define_local_bound(name, ty, super::BoundFrom::Payload);
                }
                self.loop_forms.push(super::LoopFrame { form: "while", header: stmt.span, label: label.clone(), value: None });
                for s in body {
                    self.check_stmt(s);
                }
                self.loop_forms.pop();
                self.pop_scope();
            }
            StmtKind::Loop { body, label } => {
                self.push_scope();
                self.loop_forms.push(super::LoopFrame { form: "loop", header: stmt.span, label: label.clone(), value: None });
                for s in body {
                    self.check_stmt(s);
                }
                self.loop_forms.pop();
                self.pop_scope();
            }
            StmtKind::Discard { name, name_span } => {
                // D1, a use after the discard, is the ownership pass's: it
                // follows each function's paths, where a name here would
                // match every later binding spelled the same, in any function.
                if let Some(ty) = self.lookup_local(name) {
                    let resolved = self.ctx.apply(&ty);
                    // D3: a value that must be consumed can't be discarded,
                    // nor one that holds such a value: freeing a `Heap<Tok>`
                    // or a `Vec<Tok>` loses the `Tok` with no consume.
                    if self.is_resource_type(&resolved) || self.discard_loses(&resolved) {
                        let carrier = !self.is_resource_type(&resolved);
                        // The fix names this type's own consuming calls, the
                        // ones the leak errors offer; it used to say `.close()`
                        // whether the type had one or not (#2483).
                        let consume = if carrier { Vec::new() } else { self.types.consume_calls(&resolved, name) };
                        self.errors.push(TypeError::DiscardResourceType {
                            name: name.clone(),
                            ty: resolved,
                            carrier,
                            consume,
                            span: stmt.span,
                        });
                    }
                    // D2: `discard` on a Copy type. The binding still goes
                    // away — that's D1, and it's the same for every type — but
                    // the freeing half, which is the reason to write `discard`
                    // rather than let the scope end, does nothing here. A
                    // warning rather than an error: the program is correct,
                    // it just says it's doing something it isn't.
                    else {
                        self.pending_discards.push((name.clone(), resolved, stmt.span));
                    }
                    self.span_types.insert((name_span.start, name_span.end, name_span.file_id), ty.clone());
                    // The variable's type, for lowering: a name a pattern
                    // bound (`for x in xs`, `if o? as v`) has none recorded
                    // there, so `discard x` didn't count as moving `x`.
                    self.node_types.insert(stmt.id, ty);
                } else {
                    self.errors.push(TypeError::UndefinedName {
                        name: name.clone(),
                        span: *name_span,
                    });
                }
            }
        }
        // DL4 for every statement that holds an expression, not only a bare
        // expression statement (those go through `check_bare_sync_access`).
        // `let x = l.read().a + m.read().a`, an assignment and a `return`
        // took two locks unchecked (#2940). An assignment's two sides are one
        // statement, so `l.write().a = m.read().a` holds both locks.
        let own: Vec<&Expr> = match &stmt.kind {
            StmtKind::Let { init, .. }
            | StmtKind::Mut { init, .. }
            | StmtKind::LetTuple { init, .. }
            | StmtKind::MutTuple { init, .. }
            | StmtKind::LetPattern { init, .. } => vec![init],
            // `x.a += 1` arrives as `x.a = x.a + 1`, the target copied into
            // the value: the value alone is what runs, once.
            StmtKind::Assign { value, op: Some(_), .. } => vec![value],
            StmtKind::Assign { target, value, .. } => vec![target, value],
            StmtKind::Return(Some(e)) | StmtKind::Break { value: Some(e), .. } => vec![e],
            StmtKind::While { cond: e, .. }
            | StmtKind::WhileLet { expr: e, .. }
            | StmtKind::For { iter: e, .. }
            | StmtKind::NamedArg { value: e, .. } => vec![e],
            _ => Vec::new(),
        };
        if !own.is_empty() {
            self.check_lock_count(&own);
        }
    }

    /// Recursively bind tuple destructuring patterns to types.
    /// Handles nested patterns like `(a, (b, c))` matched against `(i32, (i32, i32))`.
    fn bind_tuple_patterns(
        &mut self,
        patterns: &[rask_ast::stmt::TuplePat],
        init_ty: &Type,
        is_const: bool,
        span: rask_ast::Span,
    ) {
        use rask_ast::stmt::TuplePat;

        let resolved = self.ctx.apply(init_ty);
        if let Type::Tuple(elems) = &resolved {
            // `let (a, b) = (1, 2, 3)` dropped the `3` natively and failed
            // at run time on the interpreter.
            if elems.len() != patterns.len() {
                self.errors.push(TypeError::TupleArity {
                    names: patterns.len(),
                    tuple: resolved.clone(),
                    span,
                });
            }
            for (i, pat) in patterns.iter().enumerate() {
                let elem_ty = elems.get(i).cloned().unwrap_or(Type::Error);
                match pat {
                    TuplePat::Name(name) => {
                        if is_const {
                            self.define_local_const(name.clone(), elem_ty);
                        } else {
                            self.define_local(name.clone(), elem_ty);
                        }
                    }
                    TuplePat::Wildcard => {} // discard
                    TuplePat::Nested(sub_pats) => {
                        self.bind_tuple_patterns(sub_pats, &elem_ty, is_const, span);
                    }
                }
            }
        } else {
            // Type not yet resolved — create fresh vars for each element
            let elem_vars: Vec<Type> = patterns.iter()
                .map(|_| self.ctx.fresh_var())
                .collect();
            let tuple_ty = Type::Tuple(elem_vars.clone());
            if let Err(e) = self.unify(init_ty, &tuple_ty, span) {
                self.errors.push(e);
            }
            for (pat, var) in patterns.iter().zip(elem_vars) {
                match pat {
                    TuplePat::Name(name) => {
                        if is_const {
                            self.define_local_const(name.clone(), var);
                        } else {
                            self.define_local(name.clone(), var);
                        }
                    }
                    TuplePat::Wildcard => {}
                    TuplePat::Nested(sub_pats) => {
                        self.bind_tuple_patterns(sub_pats, &var, is_const, span);
                    }
                }
            }
        }
    }

    /// D2, once every literal has settled on a type.
    pub(super) fn validate_pending_discards(&mut self) {
        for (name, ty, span) in std::mem::take(&mut self.pending_discards) {
            let ty = self.ctx.apply(&ty);
            if self.is_copy_type(&ty) {
                self.errors.push(TypeError::DiscardCopyType { name, ty, span });
            }
        }
    }

    /// Check if a type is a primitive Copy type (trivially cleaned up).
    fn is_copy_type(&self, ty: &Type) -> bool {
        matches!(
            ty,
            Type::Bool | Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
            | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
            | Type::F32 | Type::F64 | Type::Char | Type::Unit
        )
    }

    /// Check if a type is marked @resource.
    /// Freeing this value loses something that must be consumed. A `Heap`
    /// block is itself consumed by freeing it, so only what it holds counts.
    fn discard_loses(&self, ty: &Type) -> bool {
        match ty.heap_payload() {
            Some(payload) => self.discard_loses(payload),
            None => self.types.holds_linear_value(ty),
        }
    }

    fn is_resource_type(&self, ty: &Type) -> bool {
        match ty {
            Type::Named(id) => self.types.is_resource_type_by_id(*id),
            Type::UnresolvedNamed(name) => self.types.is_resource_type(name),
            _ => false,
        }
    }

    // ── E5: Sync inline access validation ──────────────────────────────
    //
    // E5/R5/MX3: `.read()/.write()` on a `Shared` produce
    // expression-scoped locks. Validation rules:
    //
    // 1. Must be chained: `shared.read().field` or `shared.read().method()`.
    //    Bare `shared.read()` is a compile error.
    // 2. Cannot be stored: `const x = shared.read()` is a compile error.
    //    Only Copy-out or inline mutation allowed.
    // 3. DL4: Multiple sync accesses in one expression is a compile error
    //    (deadlock risk).

    /// Validate E5 rules for a top-level expression statement.
    /// Called from check_stmt after type inference.
    pub(super) fn check_bare_sync_access(&mut self, expr: &Expr) {
        // Rule 1: Bare sync access at statement level
        if let Some((ty_name, method, span)) = self.is_sync_access(expr) {
            self.errors.push(TypeError::BareSyncAccess {
                ty: ty_name,
                method,
                span,
            });
            return;
        }
        self.check_lock_count(&[expr]);
    }

    /// DL4: one statement's expressions take at most one lock between them.
    /// Each inline access holds its lock until the statement ends, so two of
    /// them hold two locks at once, and two tasks doing that in opposite
    /// orders wait on each other forever.
    fn check_lock_count(&mut self, exprs: &[&Expr]) {
        // Most statements name no `.read()`/`.write()` at all, or one: they
        // can't take two locks, so they don't pay for a solve.
        let mut named = 0;
        for e in exprs {
            rask_ast::visit::walk_expr(e, &mut |n| {
                if matches!(&n.kind, ExprKind::MethodCall { method, args, .. }
                    if args.is_empty() && matches!(method.as_str(), "read" | "write"))
                {
                    named += 1;
                }
            });
        }
        if named < 2 {
            return;
        }
        // A method call's result type is settled by the solver. Unsolved,
        // `w.read().inner` had no type yet, so its own `.read()` wasn't
        // counted, and `{lw.read().inner.read().a} {r.read().a}` passed with
        // two locks once a `Local` read stopped counting (#2890).
        self.solve_constraints();
        let mut accesses = Vec::new();
        for e in exprs {
            self.walk_sync_accesses(e, &mut accesses);
        }
        if accesses.len() > 1 {
            // On the second access — the one that makes it two. Its own error,
            // not a `BareSyncAccess` with the explanation glued onto the method
            // name: that read as "standalone `.read (multiple sync accesses in
            // one expression — deadlock risk [conc.sync/DL4])()` has nothing
            // chained onto it", which names a method nobody wrote and then says
            // the wrong thing about it.
            let second = &accesses[1];
            self.errors.push(TypeError::MultipleSyncAccesses {
                count: accesses.len(),
                recv: second.recv.clone(),
                method: second.method.clone(),
                span: second.span,
            });
        }
    }

    /// The left side of `=` has to name somewhere to store: a variable, a
    /// field, an index or `*p`. Anything else type-checked and then failed in
    /// whichever backend ran it, as "invalid assignment target" on the
    /// interpreter and a lowering error natively.
    fn check_assignment_target(&mut self, target: &Expr) {
        use rask_ast::expr::UnaryOp;
        // A place is rooted at a variable. A function, a type or a variant
        // isn't one: `f = g` and `Color.Red = Color.Green` type-checked and
        // then failed in lowering on one backend and at run time on the other.
        let rooted_at_nothing = matches!(target.kind, ExprKind::Ident(_) | ExprKind::Field { .. } | ExprKind::Index { .. })
            && Self::root_ident_name(target).is_some_and(|root| self.lookup_local(&root).is_none());
        if rooted_at_nothing {
            let root = Self::root_ident_name(target).unwrap_or_default();
            let what = if self.types.get_type_id(&root).is_some() {
                "a type or one of its variants"
            } else {
                "a function or a module"
            };
            self.errors.push(TypeError::NotAPlace { what, span: target.span });
            return;
        }
        if matches!(target.kind, ExprKind::Field { .. }) {
            self.check_write_through_force(target);
        }
        let what = match &target.kind {
            ExprKind::Ident(_)
            | ExprKind::Field { .. }
            | ExprKind::Index { .. }
            | ExprKind::Unary { op: UnaryOp::Deref, .. } => return,
            // `(unsafe *p) = v`: the block's one expression names the place.
            ExprKind::Unsafe { body } if matches!(body.as_slice(), [s] if matches!(s.kind, rask_ast::stmt::StmtKind::Expr(_))) => {
                if let rask_ast::stmt::StmtKind::Expr(inner) = &body[0].kind {
                    self.check_assignment_target(inner);
                }
                return;
            }
            // `s.write() += 1`: the guard with nothing chained, which R5
            // already has words for.
            _ if self.is_sync_access(target).is_some() => {
                self.check_unchained_sync(target, false);
                return;
            }
            ExprKind::MethodCall { .. } => "a method call",
            ExprKind::Call { .. } => "a function call",
            // Inside `comptime for`, a field the loop names is a place like
            // any other: the written-out copy has `q.p` (ctrl.comptime/CT50).
            ExprKind::DynamicField { .. } if !self.comptime_for_bindings.is_empty() => return,
            ExprKind::DynamicField { .. } => "a comptime field access",
            ExprKind::OptionalField { .. } => "an optional field access",
            ExprKind::Int { .. }
            | ExprKind::Float { .. }
            | ExprKind::String { .. }
            | ExprKind::StringInterp { .. }
            | ExprKind::Bool(_)
            | ExprKind::Char(_) => "a literal",
            _ => "this expression",
        };
        self.errors.push(TypeError::NotAPlace { what, span: target.span });
    }

    /// `x!.f = v` writes into the payload `!` read out, which is a copy unless
    /// a link sits between the `!` and the write: a link's field is the node's
    /// (OPT19, #2075). An index ends the walk, since a container's elements
    /// live in the container, not in the copy.
    fn check_write_through_force(&mut self, target: &Expr) {
        let mut current = target;
        while let ExprKind::Field { object, .. } = &current.kind {
            let object_ty = self.node_types.get(&object.id).map(|t| self.ctx.apply(t));
            if object_ty.is_some_and(|t| self.link_node_type(&t).is_some()) {
                return;
            }
            if let ExprKind::Unwrap { .. } = &object.kind {
                self.errors.push(TypeError::WriteThroughForce { span: object.span });
                return;
            }
            current = object;
        }
    }

    /// Validate E5 for let/const bindings: `const x = shared.read()` is an error.
    /// Only `const x = shared.read().field` (Copy out) is allowed.
    fn check_sync_access_in_binding(&mut self, init: &Expr) {
        self.check_unchained_sync(init, false);
    }

    /// R5/MX3: an inline `.read()`/`.write()` is scoped to the chain
    /// it starts, so one with nothing chained onto it is an error — wherever it
    /// sits, not only when it's the whole initializer.
    ///
    /// `let a = cfg.read() + 1` slipped past, because only the initializer as a
    /// whole was asked and that's a `+`. Native then dispatched to the
    /// closure-taking runtime entry point with the element size where the
    /// closure belongs, built a function pointer out of the integer 8 and
    /// called it: `cfg.read() + 1` on a `Shared.new(41)` printed 49 natively
    /// and 42 on the interpreter (#958). Copying the value out is `cfg.get()`.
    fn check_unchained_sync(&mut self, expr: &Expr, chained: bool) {
        if !chained {
            if let Some((ty_name, method, span)) = self.is_sync_access(expr) {
                self.errors.push(TypeError::BareSyncAccess {
                    ty: ty_name,
                    method,
                    span,
                });
                return;
            }
        }
        match &expr.kind {
            ExprKind::Field { object, .. } | ExprKind::OptionalField { object, .. } => {
                self.check_unchained_sync(object, true);
            }
            // A method call chains — unless it's an operator. Desugaring turns
            // `cfg.read() + 1` into `cfg.read().add(1)`, which is why an
            // operand position looked like a chain and slipped through.
            ExprKind::MethodCall { object, method, args, .. } => {
                let chains = !rask_ast::expr::is_operator_method(method);
                self.check_unchained_sync(object, chains);
                for a in args {
                    self.check_unchained_sync(&a.expr, false);
                }
            }
            ExprKind::Index { object, index } => {
                self.check_unchained_sync(object, true);
                self.check_unchained_sync(index, false);
            }
            ExprKind::Binary { left, right, .. } => {
                self.check_unchained_sync(left, false);
                self.check_unchained_sync(right, false);
            }
            ExprKind::Unary { operand, .. } => self.check_unchained_sync(operand, false),
            ExprKind::Call { func, args } => {
                self.check_unchained_sync(func, false);
                for a in args {
                    self.check_unchained_sync(&a.expr, false);
                }
            }
            ExprKind::Tuple(elems) | ExprKind::Array(elems) => {
                for e in elems {
                    self.check_unchained_sync(e, false);
                }
            }
            ExprKind::Cast { expr: inner, .. } | ExprKind::Convert { expr: inner, .. } => {
                self.check_unchained_sync(inner, false);
            }
            _ => {}
        }
    }

    /// Check if an expression is a sync access call (not chained).
    /// Returns Some if this is a bare `.read()/.write()`.
    fn is_sync_access(&self, expr: &Expr) -> Option<(String, String, rask_ast::Span)> {
        match &expr.kind {
            ExprKind::MethodCall { object, method, args, .. } => {
                if args.is_empty() && matches!(method.as_str(), "read" | "write") {
                    if let Some(ty_name) = self.sync_type_of(object) {
                        return Some((ty_name, method.clone(), expr.span));
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// How to spell a sync receiver back to the author, for the suggestion.
    /// `None` for anything that isn't a name or a field path.
    pub(super) fn sync_source_text(e: &Expr) -> Option<String> {
        match &e.kind {
            ExprKind::Ident(name) => Some(name.clone()),
            ExprKind::Field { object, field, .. } => {
                Some(format!("{}.{}", Self::sync_source_text(object)?, field))
            }
            _ => None,
        }
    }

    /// The locking accesses one statement's expression takes, in order.
    ///
    /// Every child counts, so an access inside an `assert`, a `try`, a `??`
    /// or a cast is found; the walk used to know nine node kinds and skipped
    /// the rest. It stops where a body of statements starts (a block, a
    /// closure, a loop, `unsafe`, `with`): those statements are checked on
    /// their own. An `if` or a `match` lets go of its condition's lock
    /// before a branch runs, and only one branch runs, so it counts as the
    /// most any one of those parts takes: `if l.read().a > 5 {..} else if
    /// m.read().a > 5 {..}` holds one lock at a time, and so does a guard
    /// after its scrutinee.
    fn walk_sync_accesses(&mut self, expr: &Expr, out: &mut Vec<SyncAccess>) {
        match &expr.kind {
            // A closure runs later, on its own: its accesses are a statement
            // of their own. A `{}` body's statements are checked as such; an
            // expression body is no statement, so it's checked here (#2940).
            ExprKind::Closure { body, .. } => {
                if !matches!(body.kind, ExprKind::Block(_)) {
                    self.check_lock_count(&[body]);
                }
                return;
            }
            ExprKind::Block(_)
            | ExprKind::Spawn { .. }
            | ExprKind::Loop { .. }
            | ExprKind::Unsafe { .. }
            | ExprKind::Comptime { .. }
            | ExprKind::UsingBlock { .. }
            | ExprKind::WithAs { .. }
            | ExprKind::Select { .. } => return,
            ExprKind::If { cond: head, then_branch, else_branch }
            | ExprKind::IfLet { expr: head, then_branch, else_branch, .. } => {
                let parts = std::iter::once(&**head).chain(std::iter::once(&**then_branch)).chain(else_branch.as_deref());
                let most = parts.map(|p| self.sync_accesses_of(p)).max_by_key(Vec::len);
                out.extend(most.into_iter().flatten());
                return;
            }
            ExprKind::Match { scrutinee, arms } => {
                let mut most = self.sync_accesses_of(scrutinee);
                for arm in arms {
                    for part in arm.guard.iter().map(|g| &**g).chain(std::iter::once(&*arm.body)) {
                        let found = self.sync_accesses_of(part);
                        if found.len() > most.len() {
                            most = found;
                        }
                    }
                }
                out.extend(most);
                return;
            }
            // A `Local` box takes no lock, so it can't be one of two locks
            // that deadlock: `{l.read().c} {m.read().a}` on two
            // `Shared.local` boxes is fine (#2890).
            ExprKind::MethodCall { object, method, args, .. }
                if args.is_empty()
                    && matches!(method.as_str(), "read" | "write")
                    && !self.takes_no_lock(object)
                    && self.sync_type_of(object).is_some() =>
            {
                // The receiver's own accesses come first: `w.read().inner.read()`
                // takes `w`'s lock before `inner`'s.
                self.walk_sync_accesses(object, out);
                out.push(SyncAccess {
                    method: method.clone(),
                    recv: Self::sync_source_text(object).unwrap_or_else(|| "shared".to_string()),
                    span: expr.span,
                });
                return;
            }
            _ => {}
        }
        let mut children = Vec::new();
        rask_ast::visit::walk_expr_pruned(expr, &mut |n| {
            if std::ptr::eq(n, expr) {
                return true;
            }
            children.push(n);
            false
        });
        for child in children {
            self.walk_sync_accesses(child, out);
        }
    }

    fn sync_accesses_of(&mut self, expr: &Expr) -> Vec<SyncAccess> {
        let mut found = Vec::new();
        self.walk_sync_accesses(expr, &mut found);
        found
    }

    /// `Some("Shared")` when the expression is a `Shared` box.
    /// A `Shared` under the `Local` strategy: its accessors take no lock.
    fn takes_no_lock(&self, expr: &Expr) -> bool {
        self.node_types
            .get(&expr.id)
            .map(|t| self.resolve_named(&self.ctx.apply(t)))
            .is_some_and(|ty| self.is_shared_box(&ty) && self.shared_strategy_name(&ty) == "Local")
    }

    pub(super) fn sync_type_of(&self, expr: &Expr) -> Option<String> {
        let ty = self.node_types.get(&expr.id)?;
        self.is_shared_box(&self.ctx.apply(ty)).then(|| "Shared".to_string())
    }

    /// The expression an `ensure` body's last statement leaves as its result —
    /// whatever the `catch` handler binds the error branch of. A binding, or a
    /// plain assignment, counts: writing
    /// `let n = s.close()` can fail in exactly the way a bare `s.close()` can,
    /// and taking only bare expressions left the handler's parameter untyped.
    fn ensure_body_value(kind: &StmtKind) -> Option<&Expr> {
        use rask_ast::stmt::StmtKind as SK;
        match kind {
            SK::Expr(e) | SK::Let { init: e, .. } | SK::Mut { init: e, .. } => Some(e),
            SK::Assign { value: e, op: None, .. } => Some(e),
            _ => None,
        }
    }

    /// EX4 for cleanup: an `ensure` body runs while its block is already
    /// leaving, so it can't start another exit. `return` there would replace
    /// the value the function is already returning, and a `break` or
    /// `continue` aimed past the loops opened inside it would leave the
    /// cleanup half-run. Native failed the Cranelift verifier on the first
    /// and looped forever on the second; the interpreter did each once.
    fn check_exit_from_ensure(&mut self, what: &'static str, label: Option<&str>, span: rask_ast::Span) {
        let Some(floor) = self.ensure_floor else { return };
        let inner = &self.loop_forms[floor.min(self.loop_forms.len())..];
        let leaves = match (what, label) {
            ("return", _) => true,
            (_, None) => inner.is_empty(),
            (_, Some(l)) => !inner.iter().any(|f| f.label.as_deref() == Some(l)),
        };
        if leaves {
            self.errors.push(TypeError::ExitInEnsure { what, span });
        }
    }

    /// Report every `try` that would run in this frame, as `report` words it.
    /// Used where `try` has nowhere to propagate to: an `ensure` (ER3/ER4)
    /// and an unwrap message (ER15).
    ///
    /// A closure or `spawn` body nested in here is its own frame with its own
    /// caller, so the walk stops at those. Everything else recurses.
    pub(super) fn report_try_in(
        body: &[Stmt],
        report: &dyn Fn(Span) -> TypeError,
        errors: &mut Vec<TypeError>,
    ) {
        for stmt in body {
            Self::scan_stmt_for_try(stmt, report, errors);
        }
    }

    fn scan_stmt_for_try(stmt: &Stmt, report: &dyn Fn(Span) -> TypeError, errors: &mut Vec<TypeError>) {
        use rask_ast::stmt::StmtKind as SK;
        let mut exprs: Vec<&Expr> = Vec::new();
        let mut bodies: Vec<&Vec<Stmt>> = Vec::new();
        match &stmt.kind {
            SK::Let { init, .. } | SK::Mut { init, .. } => exprs.push(init),
            SK::LetTuple { init, .. } | SK::MutTuple { init, .. } => exprs.push(init),
            SK::LetPattern { init, else_branch, .. } => {
                exprs.push(init);
                exprs.extend(else_branch.as_deref());
            }
            SK::Expr(e) | SK::ComptimeIf(e) => exprs.push(e),
            SK::Return(Some(e)) => exprs.push(e),
            SK::Assign { target, value, .. } => {
                exprs.push(target);
                exprs.push(value);
            }
            SK::While { cond, body, .. } => {
                exprs.push(cond);
                bodies.push(body);
            }
            SK::WhileLet { expr, body, .. } => {
                exprs.push(expr);
                bodies.push(body);
            }
            SK::For { iter, body, .. } => {
                exprs.push(iter);
                bodies.push(body);
            }
            SK::Loop { body, .. } | SK::Comptime(body) => bodies.push(body),
            SK::ComptimeFor { iter, body, .. } => {
                exprs.push(iter);
                bodies.push(body);
            }
            SK::Break { value, .. } => exprs.extend(value.iter()),
            SK::NamedArg { name, value } => {
                exprs.push(name);
                exprs.push(value);
            }
            // A nested `ensure` reports against its own region on its own pass.
            SK::Ensure { .. } => {}
            // Nothing to walk: no sub-expression, no body.
            SK::Return(None) | SK::Continue(_) | SK::Discard { .. } => {}
        }
        for e in exprs {
            Self::scan_expr_for_try(e, report, errors);
        }
        for b in bodies {
            for s in b {
                Self::scan_stmt_for_try(s, report, errors);
            }
        }
    }

    pub(super) fn scan_expr_for_try(expr: &Expr, report: &dyn Fn(Span) -> TypeError, errors: &mut Vec<TypeError>) {
        use rask_ast::expr::ExprKind as EK;
        let mut kids: Vec<&Expr> = Vec::new();
        let mut bodies: Vec<&Vec<Stmt>> = Vec::new();
        match &expr.kind {
            EK::Try { .. } => {
                errors.push(report(expr.span));
                return;
            }
            // Own frame, own caller — `try` there is the callee's business.
            EK::Closure { .. } | EK::Spawn { .. } => return,

            EK::Binary { left, right, .. } => {
                kids.push(left);
                kids.push(right);
            }
            EK::Unary { operand, .. } => kids.push(operand),
            EK::Call { func, args } => {
                kids.push(func);
                kids.extend(args.iter().map(|a| &a.expr));
            }
            EK::MethodCall { object, args, .. } => {
                kids.push(object);
                kids.extend(args.iter().map(|a| &a.expr));
            }
            EK::Field { object, .. } | EK::OptionalField { object, .. } => kids.push(object),
            EK::Unwrap { expr: inner, message, .. } => {
                kids.push(inner);
                kids.extend(message.iter().map(|m| m.as_ref()));
            }
            EK::IsPresent { expr: inner, .. }
            | EK::Cast { expr: inner, .. }
            | EK::Convert { expr: inner, .. }
            | EK::IsPattern { expr: inner, .. } => kids.push(inner),
            EK::DynamicField { object, field_expr } => {
                kids.push(object);
                kids.push(field_expr);
            }
            EK::Index { object, index } => {
                kids.push(object);
                kids.push(index);
            }
            EK::NullCoalesce { value, default } => {
                kids.push(value);
                kids.push(default);
            }
            EK::Catch { value, .. } => kids.push(value),
            EK::Take { place } => kids.push(place),
            EK::If { cond, then_branch, else_branch, .. } => {
                kids.push(cond);
                kids.push(then_branch);
                if let Some(e) = else_branch {
                    kids.push(e);
                }
            }
            EK::IfLet { expr: scrut, then_branch, else_branch, .. } => {
                kids.push(scrut);
                kids.push(then_branch);
                if let Some(e) = else_branch {
                    kids.push(e);
                }
            }
            EK::Match { scrutinee, arms } => {
                kids.push(scrutinee);
                // A guard runs in this frame too, so `try` in one is just as
                // unpropagatable as `try` in the arm body.
                kids.extend(arms.iter().filter_map(|a| a.guard.as_deref()));
                kids.extend(arms.iter().map(|a| a.body.as_ref()));
            }
            EK::Range { start, end, .. } => {
                kids.extend(start.iter().map(|b| b.as_ref()));
                kids.extend(end.iter().map(|b| b.as_ref()));
            }
            EK::StructLit { fields, .. } => kids.extend(fields.iter().map(|f| &f.value)),
            EK::Array(items) | EK::Tuple(items) => kids.extend(items.iter()),
            EK::ArrayRepeat { value, count } => {
                kids.push(value);
                kids.push(count);
            }
            EK::WithAs { bindings, body } => {
                kids.extend(bindings.iter().map(|b| &b.source));
                bodies.push(body);
            }
            EK::Block(body)
            | EK::Loop { body, .. }
            | EK::UsingBlock { body, .. }
            | EK::Unsafe { body }
            | EK::Comptime { body } => bodies.push(body),
            EK::Assert { condition, message } | EK::Check { condition, message } => {
                kids.push(condition);
                kids.extend(message.iter().map(|m| m.as_ref()));
            }
            EK::StringInterp(segments) => {
                use rask_ast::expr::StringSegment;
                for seg in segments {
                    if let StringSegment::Expr(e, _) = seg {
                        kids.push(e);
                    }
                }
            }
            _ => {}
        }
        for k in kids {
            Self::scan_expr_for_try(k, report, errors);
        }
        for b in bodies {
            for s in b {
                Self::scan_stmt_for_try(s, report, errors);
            }
        }
    }


}
