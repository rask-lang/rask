// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Function calling and ensure blocks.

use rask_ast::decl::FnDecl;
use rask_ast::stmt::{Stmt, StmtKind};
use rask_ast::Span;
use rask_ast::ty::TypeExpr;

use crate::value::{GenericFrame, Value};

use super::{Interpreter, RuntimeDiagnostic, RuntimeError};

impl Interpreter {
    /// End a scope's resource tracking. Under `RASK_RUNTIME_CHECKS`, a linear
    /// value still live here panics, naming where it was made and where the
    /// scope (spanning `scope`) ended. The static linearity check is what the
    /// language promises; this only catches a hole in it (rask-lang/rask#1296).
    pub(crate) fn end_resource_scope(
        &mut self,
        scope_depth: usize,
        scope: Span,
    ) -> Result<(), RuntimeDiagnostic> {
        let leaked = self.resource_tracker.end_scope(scope_depth);
        if leaked.is_empty() || !self.runtime_checks {
            return Ok(());
        }
        let end = Span { start: scope.end.saturating_sub(1), end: scope.end, file_id: scope.file_id };
        let what: Vec<String> = leaked.iter().map(|l| {
            let name = l.var_name.as_deref().map(|n| format!(" '{}'", n)).unwrap_or_default();
            let born = l.born.map(|b| format!(" (made at {})", self.origin_string(b))).unwrap_or_default();
            format!("{}{}{}", l.type_name, name, born)
        }).collect();
        Err(RuntimeDiagnostic::new(
            RuntimeError::Panic(format!(
                "resource leak: {} never consumed before its scope ended at {} \
                 (RASK_RUNTIME_CHECKS; the static linearity check should have caught this, \
                 so please report it)",
                what.join(", "),
                self.origin_string(end),
            )),
            end,
        ))
    }

    /// Keep recursing past the end of the host stack by moving onto a new one.
    ///
    /// The interpreter spends one host stack frame per Rask call, and those
    /// frames are large — `eval_expr` is a single match over 80 expression kinds
    /// and Rust sizes a frame for the union of every arm's locals. 16 MiB is
    /// therefore only ~465 Rask calls deep. Running out used to be a SIGABRT
    /// with no message at all, then an R0023 diagnostic (#759) — but both are
    /// wrong answers to `down(300)`, because the same program compiled natively
    /// recurses into the millions and the interpreter is the reference for what
    /// the answer should be.
    ///
    /// So a call that can't fit continues on a thread with a fresh stack; this
    /// one blocks in `join` until it returns. Nothing the program can observe
    /// changes — same interpreter, same environment, same values.
    ///
    /// Whether there's room is measured against the stack pointer rather than
    /// counted, because one Rask frame costs anywhere from a few KB to tens of
    /// KB depending on how deeply nested the expressions in the body are: 467
    /// frames of `return 1 + down(n - 1)` fit in the same stack as 227 of a body
    /// doing nested arithmetic and interpolation. A fixed depth limit is either
    /// wrong for the heavy body or needlessly low for the light one.
    ///
    /// The chain of stacks is capped, so runaway recursion is still a diagnostic
    /// rather than a machine out of threads.
    ///
    /// `generics` is what the body's type parameters stand for in this call,
    /// handed over by whoever made it: the call site's own record for a call
    /// written in the source, the function value's for one passed around.
    pub(crate) fn call_function(
        &mut self,
        func: &FnDecl,
        args: Vec<Value>,
        generics: GenericFrame,
    ) -> Result<Value, RuntimeDiagnostic> {
        // A template at these type arguments is the copy written out for them
        // (`rask-template`, ctrl.comptime/CT50): the same function native
        // compiles.
        if let Some(copy) = self.template_copy(func, generics.as_deref()) {
            return self.call_function(&copy, args, None);
        }
        if crate::stack_nearly_exhausted() {
            let extra = if self.overflow_unwinding { crate::OVERFLOW_ENSURE_SEGMENTS } else { 0 };
            if crate::stack_segments_exhausted(extra) {
                // A second overflow while the first unwinds has no room left
                // to unwind in: an abort (ctrl.panics/A1), as on native.
                if self.overflow_unwinding {
                    eprintln!(
                        "stack overflow while a stack overflow unwinds: \
                         an ensure needs more stack than is left"
                    );
                    std::process::abort();
                }
                self.overflow_unwinding = true;
                return Err(RuntimeDiagnostic::new(
                    RuntimeError::RecursionTooDeep {
                        function: func.name.clone(),
                        depth: self.call_depth,
                    },
                    func.span,
                ));
            }
            return crate::grow_interp_stack(move || self.call_counted(func, args, generics));
        }
        self.call_counted(func, args, generics)
    }

    fn call_counted(
        &mut self,
        func: &FnDecl,
        args: Vec<Value>,
        generics: GenericFrame,
    ) -> Result<Value, RuntimeDiagnostic> {
        self.call_depth += 1;
        let result = self.call_function_at_depth(func, args, generics);
        self.call_depth -= 1;
        // Where it actually happened, for the callers that lose it. Everything
        // between a method call and this point hands back a bare
        // `RuntimeError`, so the span is gone by the time anyone rebuilds a
        // diagnostic and each frame re-attached its own — leaving the outermost
        // call in `main` as the reported line (#1110). Read and restored around
        // the call in `eval_expr`, so a swallowed error can't leave a stale one
        // for something later.
        if let Err(diag) = &result {
            self.failed_call_span = Some(diag.span);
        }
        result
    }

    fn call_function_at_depth(
        &mut self,
        func: &FnDecl,
        mut args: Vec<Value>,
        generics: GenericFrame,
    ) -> Result<Value, RuntimeDiagnostic> {
        // Taken before anything else runs, so a default argument's own calls
        // can't see it. Only the call it was made for may use it.
        let (lent, arg_depths): (Vec<Option<crate::env::Slot>>, Vec<Option<usize>>) = self
            .lent_args
            .take()
            .filter(|l| l.depth + 1 == self.call_depth && l.callee == func.name)
            .map(|l| (l.slots, l.depths))
            .unwrap_or_default();
        // Fill in default values for missing trailing arguments
        if args.len() < func.params.len() {
            for i in args.len()..func.params.len() {
                if let Some(ref default_expr) = func.params[i].default {
                    let val = self.eval_expr(default_expr)?;
                    args.push(val);
                } else {
                    return Err(RuntimeDiagnostic::new(
                        RuntimeError::ArityMismatch {
                            expected: func.params.len(),
                            got: i,
                        },
                        Span::new(0, 0)
                    ));
                }
            }
        }
        if args.len() != func.params.len() {
            return Err(RuntimeDiagnostic::new(
                RuntimeError::ArityMismatch {
                    expected: func.params.len(),
                    got: args.len(),
                },
                Span::new(0, 0)
            ));
        }

        self.env.push_scope();

        let generics = self.with_projections(func, generics);
        self.generic_frames.push(generics);

        for (i, (param, arg)) in func.params.iter().zip(args.into_iter()).enumerate() {
            // A by-value parameter receives an independent copy (VS1): mutating
            // it inside the callee can't alias the caller's value. `mutate`/`self`
            // borrows share the caller's storage by design. A `take` copies too:
            // a moved value's source is dead, but a copyable one's caller still
            // has it, and `p.x = 50` reached the caller's `b` (#1757).
            let arg = if param.is_mutate || (param.name == "self" && !self.param_is_take(func, param)) {
                arg
            } else {
                arg.copy_on_bind()
            };
            // OPT6: a bare `T` passed where the parameter is `T?` widens at the
            // call. Without it `present_bare(3)` bound a raw 3 and `x?` had no
            // tag to read (#393).
            let arg = match &param.ty {
                Some(ty) => wrap_optional_layers(arg, &self.resolve_type_param(ty), arg_depths.get(i).copied().flatten()),
                None => arg,
            };
            // PM2: a `mutate` parameter is the caller's place, bound as such.
            // An argument that isn't one (a temporary) gets storage of its
            // own, since nobody can see what is written there. Either way the
            // binding is borrowed, which a closure built here has to know (CM3).
            if self.param_is_mutate(func, param) {
                let cell = lent.get(i).cloned().flatten().unwrap_or_else(|| crate::env::slot(arg));
                self.env.define_lent(param.name.clone(), cell);
                continue;
            }
            self.env.define(param.name.clone(), arg);
        }

        let result = self.exec_stmts(&func.body);
        // Read while this call's frame still binds its type parameters.
        let ret_ty = func.ret_ty.as_ref().map(|t| self.resolve_type_param(t));
        let returned_depth = match &result {
            Err(diag) if matches!(&diag.error, RuntimeError::Return(_)) => self.returned_depth.take(),
            _ => None,
        };

        let scope_depth = self.env.scope_depth();
        let caller_depth = scope_depth.saturating_sub(1);
        match &result {
            Err(diag) if matches!(&diag.error, RuntimeError::Return(_)) => {
                if let RuntimeError::Return(v) = &diag.error {
                    self.transfer_resource_to_scope(v, caller_depth);
                }
            }
            Ok(v) => {
                self.transfer_resource_to_scope(v, caller_depth);
            }
            Err(diag) if matches!(&diag.error, RuntimeError::TryError(_)) => {
                if let RuntimeError::TryError(v) = &diag.error {
                    self.transfer_resource_to_scope(v, caller_depth);
                }
            }
            _ => {}
        }
        let mutate_params: Vec<&str> =
            func.params.iter().filter(|p| self.param_is_mutate(func, p)).map(|p| p.name.as_str()).collect();
        for name in mutate_params {
            if let Some(v) = self.env.get(name) {
                self.hand_resources_to_caller(&v, caller_depth);
            }
        }

        // A body that panicked leaves its linear values unconsumed because it
        // panicked; that's unwind, not a leak, so only a normal exit is checked.
        let body_failed = matches!(
            &result,
            Err(diag) if !matches!(
                diag.error,
                RuntimeError::Return(_)
                    | RuntimeError::TryError(_)
                    | RuntimeError::Break(_, _)
                    | RuntimeError::Continue(_)
            )
        );
        if body_failed {
            self.resource_tracker.end_scope(scope_depth);
        } else if let Err(leak) = self.end_resource_scope(scope_depth, func.span) {
            self.generic_frames.pop();
            self.env.pop_scope();
            return Err(leak);
        }

        self.generic_frames.pop();
        self.env.pop_scope();

        // A `try` that left hands back the failure already shaped as the
        // whole return: `none` from `try b` in a `-> i64??` is the outer
        // `none`, not an absent inner value to wrap.
        let propagated = matches!(&result, Err(diag) if matches!(diag.error, RuntimeError::TryError(_)));
        let value = match result {
            Ok(_) => Value::Unit,
            Err(diag) if matches!(&diag.error, RuntimeError::Return(_)) => {
                if let RuntimeError::Return(v) = diag.error {
                    v
                } else {
                    unreachable!()
                }
            }
            Err(diag) if matches!(&diag.error, RuntimeError::TryError(_)) => {
                if let RuntimeError::TryError(v) = diag.error {
                    v
                } else {
                    unreachable!()
                }
            }
            Err(e) => return Err(e),
        };

        let result_sides = ret_ty.as_ref().and_then(result_sides);
        let returns_result = result_sides.is_some();
        // Both spellings. `wrap_optional_layers` has always understood
        // `Option<T>` as well as `T?` — this gate didn't, so a function
        // declared the long way handed back a bare `T` and the caller's `!`
        // said "requires Option or Result, got i64". `get_clone` in
        // `stdlib/collections.rk` is written that way, so every `get_clone` on
        // the interpreter was broken (#1211).
        let returns_option = ret_ty.as_ref().is_some_and(|t| optional_depth(t) > 0);
        if propagated && !returns_result {
            Ok(value)
        } else if returns_result {
            // Already a Result: pass through. That includes every return
            // the checker put on the error side — `return` wrapped those.
            if matches!(&value, Value::Enum { name, .. } if name == "Result") {
                return Ok(value);
            }
            // ER9: the ok value still has to satisfy the ok side. `KV? or E`
            // returning a bare KV needs the optional layer too — without it,
            // `try f()` handed back a KV where the caller expected a KV? and
            // read it as absent (#383).
            let payload = match result_sides {
                Some((ok, _)) => wrap_optional_layers(value, ok, returned_depth),
                None => value,
            };
            return Ok(Value::ok(payload));
        } else if returns_option {
            // As many layers as the signature declares, not one: `-> T??`
            // returning a bare `T` got a single Some, and the caller's second
            // peel found a `T` where it expected an Option and read it as
            // absent. Same helper the ok side and the arguments use.
            match ret_ty.as_ref() {
                Some(ret) => Ok(wrap_optional_layers(value, ret, returned_depth)),
                None => Ok(value),
            }
        } else {
            Ok(value)
        }
    }

    /// Runs ensure blocks in LIFO order on block exit.
    pub(super) fn exec_stmts(&mut self, stmts: &[Stmt]) -> Result<Value, RuntimeDiagnostic> {
        crate::preempt_point();
        let mut last_value = Value::Unit;
        let mut ensures: Vec<Scheduled> = Vec::new();
        let mut exit_error: Option<RuntimeDiagnostic> = None;

        for stmt in stmts {
            if matches!(&stmt.kind, StmtKind::Ensure { .. }) {
                ensures.push(self.schedule_ensure(stmt));
            } else {
                match self.exec_stmt(stmt) {
                    Ok(v) => last_value = v,
                    Err(e) => {
                        exit_error = Some(e);
                        break;
                    }
                }
            }
        }

        // P5/EX3: `os.exit` terminates immediately — no unwind, no ensures. The
        // ensure-inside-ensure case was already handled below; a plain
        // `os.exit(7)` in the body still ran every scheduled cleanup on the way
        // out, which is the opposite of what exit means.
        if matches!(&exit_error, Some(d) if matches!(d.error, RuntimeError::Exit(_))) {
            return Err(exit_error.unwrap());
        }

        // A panic exiting the body means we're already unwinding; ensure-body
        // panics during that unwind are secondary (ctrl.panic/E3).
        let body_panicked = matches!(&exit_error, Some(d) if d.error.is_panic());
        let ensure_fatal = self.run_ensures(&ensures, body_panicked);

        match (exit_error, ensure_fatal) {
            // os.exit() inside an ensure terminates immediately, no matter what (P5).
            (_, Some(f)) if matches!(f.error, RuntimeError::Exit(_)) => Err(f),
            // A panic from the body is primary; ensure panics were already
            // reported as secondary inside run_ensures. (A body `Exit` never
            // reaches here — it returned above without running any ensure.)
            (Some(e), _) if e.error.is_panic() => Err(e),
            // A panic raised by an ensure kills the task (E1), overriding a
            // non-panic body exit (error propagation, return, break, continue).
            (_, Some(f)) => Err(f),
            // No ensure fatal: the body's own exit propagates.
            (Some(e), _) => Err(e),
            (None, None) => Ok(last_value),
        }
    }

    /// Note that `stmt`'s ensure is scheduled. Keeps the storage of each name
    /// it reads as bound here: a later `let` of the same name shadows it for
    /// the code that follows, not for the ensure (#2026).
    pub(super) fn schedule_ensure<'s>(&mut self, stmt: &'s Stmt) -> Scheduled<'s> {
        let mut names: Vec<&str> = Vec::new();
        rask_ast::visit::walk_stmt(stmt, &mut |e| {
            if let rask_ast::expr::ExprKind::Ident(name) = &e.kind {
                if !names.contains(&name.as_str()) {
                    names.push(name);
                }
            }
        });
        let reads = names
            .into_iter()
            .filter_map(|n| self.env.binding(n).map(|(slot, lent)| (n.to_string(), slot, lent)))
            .collect();
        Scheduled { stmt, was_cancelled: self.cancelled_ensures.remove(&stmt.id), reads }
    }

    /// Runs ensures in LIFO order. Every scheduled ensure runs even if an earlier
    /// one panics (E2). Returns the first ensure-body panic (E3) — or an `Exit`,
    /// which stops the remaining ensures (P5). Later panics, and every ensure
    /// panic when already unwinding from a prior panic, are reported to stderr as
    /// secondary panics. Skips the ensures something consumed their value since
    /// they were scheduled (C1); the ownership pass says which expressions do.
    pub(super) fn run_ensures(&mut self, ensures: &[Scheduled], unwinding: bool) -> Option<RuntimeDiagnostic> {
        let outcome = self.run_scheduled(ensures, unwinding);
        for e in ensures {
            if e.was_cancelled {
                self.cancelled_ensures.insert(e.stmt.id);
            } else {
                self.cancelled_ensures.remove(&e.stmt.id);
            }
        }
        outcome
    }

    fn run_scheduled(&mut self, ensures: &[Scheduled], unwinding: bool) -> Option<RuntimeDiagnostic> {
        let mut first_panic: Option<RuntimeDiagnostic> = None;
        for scheduled in ensures.iter().rev() {
            let ensure_stmt = scheduled.stmt;
            if let StmtKind::Ensure { body, catch_handler } = &ensure_stmt.kind {
                if self.cancelled_ensures.contains(&ensure_stmt.id) {
                    continue;
                }

                self.env.push_scope();
                for (name, slot, lent) in &scheduled.reads {
                    if *lent {
                        self.env.define_lent(name.clone(), slot.clone());
                    } else {
                        self.env.define_slot(name.clone(), slot.clone());
                    }
                }
                let result = self.exec_ensure_body(body);
                self.env.pop_scope();

                match result {
                    Ok(value) => {
                        if let Value::Enum { name, variant, fields, .. } = &value {
                            if name == "Result" && variant == "Err" {
                                let err_val = fields.first().cloned().unwrap_or(Value::Unit);
                                self.handle_ensure_error(err_val, catch_handler);
                            }
                        }
                    }
                    Err(diag) if diag.error.is_panic() => {
                        // E3: first panic wins. A panic here while already unwinding,
                        // or after a prior ensure-panic, is contained + reported.
                        if unwinding || first_panic.is_some() {
                            // Contained here. An overflow it raised is over
                            // once this frame is back inside the cap, as
                            // native puts its limit back at the catch.
                            if !crate::stack_segments_exhausted(0) {
                                self.overflow_unwinding = false;
                            }
                            self.report_secondary_panic(&diag);
                        } else {
                            first_panic = Some(diag);
                        }
                        // E2: keep running the remaining ensures.
                    }
                    Err(diag) if matches!(&diag.error, RuntimeError::Exit(_)) => {
                        return Some(diag);
                    }
                    Err(diag) if matches!(&diag.error, RuntimeError::TryError(_)) => {
                        if let RuntimeError::TryError(val) = diag.error {
                            self.handle_ensure_error(val, catch_handler);
                        }
                    }
                    // Anything else is the interpreter failing, not the
                    // program: a missing method, a type error. Dropping it made
                    // an `ensure` that couldn't run look like one that did.
                    Err(diag) => {
                        if first_panic.is_none() {
                            first_panic = Some(diag);
                        }
                    }
                }
            }
        }
        first_panic
    }

    /// Is this parameter `mutate`? Written, or a bare `self` the checker
    /// inferred as `mutate` (GC9), which binds the same way.
    fn param_is_mutate(&self, func: &FnDecl, param: &rask_ast::decl::Param) -> bool {
        param.is_mutate
            || (param.name == "self" && !self.param_is_take(func, param) && self.mutate_self_fns.contains(&func.id))
    }

    /// Is this parameter `take`? Written, or a bare `self` the checker
    /// inferred as `take` (GC9).
    pub(crate) fn param_is_take(&self, func: &FnDecl, param: &rask_ast::decl::Param) -> bool {
        param.is_take || (param.name == "self" && self.take_self_fns.contains(&func.id))
    }

    /// Report a panic that fired during unwind and was contained (E3). The first
    /// panic remains the task's panic; this one goes to stderr and continues.
    fn report_secondary_panic(&self, diag: &RuntimeDiagnostic) {
        let msg = match &diag.error {
            RuntimeError::Panic(m) => m.clone(),
            e => format!("{}", e),
        };
        eprintln!(
            "secondary panic during unwind at {}: {}",
            self.origin_string(diag.span),
            msg
        );
    }

    /// An ensure body is a block like any other (ctrl.ensure/EN1): an `ensure`
    /// inside it is scheduled where it stands and runs when the body ends, on
    /// the way out of an error as much as on the way out of the last statement.
    /// It used to evaluate to nothing, so the inner cleanup never ran (#1915).
    fn exec_ensure_body(&mut self, body: &[Stmt]) -> Result<Value, RuntimeDiagnostic> {
        let mut last_value = Value::Unit;
        let mut nested: Vec<Scheduled> = Vec::new();
        let mut failure: Option<RuntimeDiagnostic> = None;
        for stmt in body {
            if matches!(&stmt.kind, StmtKind::Ensure { .. }) {
                nested.push(self.schedule_ensure(stmt));
                continue;
            }
            match self.exec_stmt(stmt) {
                Ok(v) => last_value = v,
                Err(e) => {
                    failure = Some(e);
                    break;
                }
            }
            // A binding statement evaluates to Unit, but the cleanup call whose
            // failure the `else` handler exists for is its initializer — so
            // `ensure { let n = s.close() }` has to read `n` back, or a failed
            // close looks like a body that produced nothing.
            if let Some(name) = binding_name(&stmt.kind) {
                if let Some(bound) = self.env.get(name) {
                    last_value = bound.clone();
                }
            }
        }
        if nested.is_empty() {
            return match failure {
                Some(e) => Err(e),
                None => Ok(last_value),
            };
        }
        let panicked = matches!(&failure, Some(d) if d.error.is_panic());
        let nested_fatal = self.run_ensures(&nested, panicked);
        match (failure, nested_fatal) {
            (_, Some(f)) if matches!(f.error, RuntimeError::Exit(_)) => Err(f),
            (Some(e), _) if e.error.is_panic() => Err(e),
            (_, Some(f)) => Err(f),
            (Some(e), _) => Err(e),
            (None, None) => Ok(last_value),
        }
    }

    fn handle_ensure_error(&mut self, error_value: Value, catch_handler: &Option<(String, Vec<Stmt>)>) {
        if let Some((name, handler)) = catch_handler {
            self.env.push_scope();
            self.env.define(name.clone(), error_value);
            let _ = self.exec_ensure_body(handler);
            self.env.pop_scope();
        }
    }
}

/// The name a single-binding statement binds, if it is one. Destructuring forms
/// are deliberately absent: a `T or E` can't be taken apart by one.
fn binding_name(kind: &StmtKind) -> Option<&str> {
    match kind {
        StmtKind::Let { name, .. } | StmtKind::Mut { name, .. } => Some(name),
        _ => None,
    }
}

/// The two sides of a result type, either spelling: `T or E`, `Result<T, E>`.
pub(super) fn result_sides(ty: &TypeExpr) -> Option<(&TypeExpr, &TypeExpr)> {
    match ty {
        TypeExpr::Result { ok, err } => Some((ok, err)),
        TypeExpr::Named { path, args, .. } if path.len() == 1 && path[0] == "Result" => match args.as_slice() {
            [ok, err] => Some((ok, err)),
            _ => None,
        },
        _ => None,
    }
}

/// How many optional layers a written type asks for: `KV?` and `Option<KV>`
/// one, `KV??` two.
pub(super) fn optional_depth(ty: &TypeExpr) -> usize {
    match ty {
        TypeExpr::Optional(inner) => 1 + optional_depth(inner),
        TypeExpr::Named { path, args, .. } if path.len() == 1 && path[0] == "Option" && args.len() == 1 => {
            1 + optional_depth(&args[0])
        }
        // `T or none` is `T?` (type.optionals/OPT1): the parser reads it as a
        // result whose error type is `none`, the long spelling of the same
        // type, so a `none` or a bare `T` stored under it takes the same layer.
        TypeExpr::Result { ok, err } if matches!(&**err, TypeExpr::NoneType) => {
            1 + optional_depth(ok)
        }
        _ => 0,
    }
}

/// Add the optional layers `ty` asks for beyond the `have` the checker gave
/// the value's expression, or, when that isn't known, beyond what the value
/// carries (see `Interpreter::static_option_depth` for why the count alone
/// is ambiguous).
fn wrap_optional_layers(value: Value, ty: &TypeExpr, have: Option<usize>) -> Value {
    let want = optional_depth(ty);
    let have = have.unwrap_or_else(|| option_depth(&value));
    let mut out = value;
    for _ in have..want {
        out = Value::some(out);
    }
    out
}

/// How many optional layers a value already carries at its head.
pub(crate) fn option_depth(value: &Value) -> usize {
    match value {
        Value::Enum { name, fields, .. } if name == "Option" => {
            1 + fields.first().map_or(0, option_depth)
        }
        _ => 0,
    }
}

impl Interpreter {
    /// The plain function a template instance was written out as: the copy
    /// of `func` whose instance arguments are what this call's frame binds.
    fn template_copy(&self, func: &FnDecl, generics: Option<&std::collections::HashMap<String, rask_types::Type>>) -> Option<std::sync::Arc<FnDecl>> {
        let copies = self.template_copies.get(&func.id)?;
        let frame = generics?;
        copies
            .iter()
            .find(|(bound, _)| bound.iter().all(|b| frame.get(&b.param) == Some(&b.ty)))
            .map(|(_, copy)| std::sync::Arc::clone(copy))
    }
}

/// A scheduled `ensure`.
pub(super) struct Scheduled<'s> {
    stmt: &'s Stmt,
    /// An earlier activation of the same ensure (a recursive call, an outer
    /// iteration still unwinding) had it cancelled; `run_ensures` puts that
    /// back once this activation is done.
    was_cancelled: bool,
    /// The names the body reads, bound to the storage they named where the
    /// ensure was written, and whether that storage was lent.
    reads: Vec<(String, crate::env::Slot, bool)>,
}
