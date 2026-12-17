// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Statement execution.

use rask_ast::expr::{ExprKind, PatternKind};
use rask_ast::stmt::{ForBinding, Stmt, StmtKind};
use rask_ast::ty::TypeExpr;

use crate::value::{map_entries_seeded, FloatKind, Value};

use super::{Interpreter, RuntimeDiagnostic, RuntimeError};

/// Does this break stop at a loop labeled `label` (CF23)? An unlabeled break
/// stops at the nearest loop; a labeled one only at the loop it names, so
/// `break outer` from an inner loop keeps unwinding.
fn breaks_here(err: &RuntimeError, label: Option<&str>) -> bool {
    matches!(err, RuntimeError::Break(_, target) if target.is_none() || target.as_deref() == label)
}

/// Same question for `continue` (CF24).
fn continues_here(err: &RuntimeError, label: Option<&str>) -> bool {
    matches!(err, RuntimeError::Continue(target) if target.is_none() || target.as_deref() == label)
}

impl Interpreter {
    pub(super) fn exec_stmt(&mut self, stmt: &Stmt) -> Result<Value, RuntimeDiagnostic> {
        let moves_from = self.pending_moves.len();
        let result = self.exec_stmt_kind(stmt);
        match result {
            Ok(_) => self.complete_moves(moves_from),
            // Left before the hand-over: the names still own what they hold.
            Err(_) => self.pending_moves.truncate(moves_from),
        }
        result
    }

    fn exec_stmt_kind(&mut self, stmt: &Stmt) -> Result<Value, RuntimeDiagnostic> {
        match &stmt.kind {
            StmtKind::Expr(expr) => self.eval_expr(expr),

            StmtKind::Let { name, init, ty, .. } => {
                let mut value = self.eval_owned(init)?;
                if let Some(ty_str) = ty {
                    let ty_str = self.resolve_type_param(ty_str);
                    value = auto_wrap_for_annotation(value, &ty_str, self.static_option_depth(init));
                }
                if let Some(id) = self.get_resource_id(&value) {
                    self.resource_tracker.set_var_name(id, name.clone(), stmt.span);
                }
                crate::rack::register_nested(&value);
                self.env.define(name.clone(), value);
                Ok(Value::Unit)
            }

            StmtKind::Mut { name, name_span: _, ty, init } => {
                let value = self.eval_owned(init)?;
                // Coerce Vec to SimdF32x8 when type annotation says f32x8
                let value = if ty.as_ref().is_some_and(|t| t.is_name("f32x8")) {
                    Self::coerce_to_simd_f32x8(value)
                        .map_err(|e| RuntimeDiagnostic::new(e, stmt.span))?
                } else {
                    value
                };
                // OPT6: auto-wrap bare T into T? / T or E when annotated.
                let value = if let Some(ty_str) = ty {
                    let ty_str = self.resolve_type_param(ty_str);
                    auto_wrap_for_annotation(value, &ty_str, self.static_option_depth(init))
                } else {
                    value
                };
                if let Some(id) = self.get_resource_id(&value) {
                    self.resource_tracker.set_var_name(id, name.clone(), stmt.span);
                }
                crate::rack::register_nested(&value);
                self.env.define(name.clone(), value);
                Ok(Value::Unit)
            }

            // `let (n, list) = t` takes the parts out of a tuple this frame
            // owns. Out of one it only borrows (a `mutate` parameter, a `with`
            // binding, a capture of a closure that stays in its frame) it
            // reads them, as `let list = t.1` does: emptying it handed the
            // owner back nothing.
            StmtKind::MutTuple { patterns, init } | StmtKind::LetTuple { patterns, init } => {
                let moves_from = self.pending_moves.len();
                let value = self.eval_owned(init)?;
                if matches!(&init.kind, ExprKind::Ident(name) if self.env.borrows(name)) {
                    self.pending_moves.truncate(moves_from);
                } else if let Some((whole, ty)) = self.moved_whole(init, moves_from) {
                    self.move_tuple_parts(patterns, whole, &ty);
                }
                self.destructure_tuple_pats(patterns, value)
                    .map_err(|e| RuntimeDiagnostic::new(e, stmt.span))?;
                Ok(Value::Unit)
            }

            // `let Point(x, ..) = p` and the guard `let Circle(r) = s else { … }`:
            // the same match a `match` arm does, then the bindings it produced go
            // into the current scope. On a miss the guard's else runs and
            // diverges, so its control flow carries out of here.
            StmtKind::LetPattern { pattern, init, else_branch, .. } => {
                let moves_from = self.pending_moves.len();
                let value = self.eval_owned(init)?;
                if let (PatternKind::Struct { fields, .. }, None) = (&pattern.kind, else_branch) {
                    if fields.iter().all(|(_, p)| matches!(p.kind, PatternKind::Ident(_))) {
                        if let Some((whole, ty)) = self.moved_whole(init, moves_from) {
                            self.move_struct_parts(fields, whole, &ty);
                        }
                    }
                }
                let Some(bindings) = self.match_pattern(pattern, &value) else {
                    if let Some(else_branch) = else_branch {
                        self.eval_expr(else_branch)?;
                        return Ok(Value::Unit);
                    }
                    return Err(RuntimeDiagnostic::new(
                        RuntimeError::TypeError(
                            "destructuring binding didn't match the value".to_string(),
                        ),
                        stmt.span,
                    ));
                };
                for (name, val) in bindings {
                    self.env.define(name, val);
                }
                Ok(Value::Unit)
            }

            StmtKind::Assign { target, value, .. } => {
                let moves_from = self.pending_moves.len();
                let val = self.eval_owned(value)?;
                // The value holds what it moved before the store: in
                // `left = Expr.Add(left: left, …)` the place written is the
                // one read, and emptying it after the statement would empty
                // the new value.
                self.complete_moves(moves_from);
                // The place's type says how many layers it holds, and the
                // value's type how many it brings: `m = a` with `m: i64??` and
                // `a: i64?` stores `some(a)` even when `a` is `none` (#2044).
                let val = match (self.static_option_depth(target), self.static_option_depth(value)) {
                    (Some(want), Some(have)) => (have..want).fold(val, |v, _| Value::some(v)),
                    _ => val,
                };
                // Same as a binding: a vector of links that arrives whole is
                // an edge holder from here on.
                crate::rack::register_nested(&val);
                self.assign_target(target, val)
                    .map_err(|e| RuntimeDiagnostic::new(e, stmt.span))?;
                Ok(Value::Unit)
            }

            StmtKind::Return(expr) => {
                let value = match expr {
                    // ER9: the checker said which side this return takes.
                    Some(e) if self.err_returns.contains(&e.id) => Value::err(self.eval_expr(e)?),
                    Some(e) => self.eval_expr(e)?,
                    None => Value::Unit,
                };
                self.returned_depth = expr.as_ref().and_then(|e| self.static_option_depth(e));
                Err(RuntimeDiagnostic::new(RuntimeError::Return(value), stmt.span))
            }

            StmtKind::While { label, cond, body } => {
                let loop_label = label.as_deref();
                // `while x is Pat(v) && …` binds v for the rest of the condition
                // and for the body, so the condition is evaluated inside the same
                // scope the body runs in (#256).
                let binds = super::eval_expr::cond_binds_pattern(cond);
                loop {
                    if binds {
                        self.env.push_scope();
                        let taken = match self.eval_cond_bindings(cond) {
                            Ok(t) => t,
                            Err(e) => {
                                self.env.pop_scope();
                                return Err(e);
                            }
                        };
                        if !taken {
                            self.env.pop_scope();
                            break;
                        }
                    } else {
                        let cond_val = self.eval_expr(cond)?;
                        if !self.is_truthy(&cond_val) {
                            break;
                        }
                        self.env.push_scope();
                    }
                    match self.exec_stmts(body) {
                        Ok(_) => {}
                        Err(diag) if breaks_here(&diag.error, loop_label) => {
                            self.env.pop_scope();
                            break;
                        }
                        Err(diag) if continues_here(&diag.error, loop_label) => {
                            self.env.pop_scope();
                            continue;
                        }
                        Err(e) => {
                            self.env.pop_scope();
                            return Err(e);
                        }
                    }
                    self.env.pop_scope();
                }
                Ok(Value::Unit)
            }

            StmtKind::WhileLet {
                label,
                pattern,
                expr,
                body,
            } => {
                let loop_label = label.as_deref();
                loop {
                    let value = self.eval_expr(expr)?;

                    if let Some(bindings) = self.match_pattern(pattern, &value) {
                        self.env.push_scope();
                        for (name, val) in bindings {
                            self.env.define(name, val);
                        }
                        match self.exec_stmts(body) {
                            Ok(_) => {}
                            Err(diag) if breaks_here(&diag.error, loop_label) => {
                                self.env.pop_scope();
                                break;
                            }
                            Err(diag) if continues_here(&diag.error, loop_label) => {
                                self.env.pop_scope();
                                continue;
                            }
                            Err(e) => {
                                self.env.pop_scope();
                                return Err(e);
                            }
                        }
                        self.env.pop_scope();
                    } else {
                        break;
                    }
                }
                Ok(Value::Unit)
            }

            StmtKind::Loop { body, label } => {
                let loop_label = label.as_deref();
                loop {
                    self.env.push_scope();
                    match self.exec_stmts(body) {
                        Ok(_) => {}
                        Err(diag) if breaks_here(&diag.error, loop_label) => {
                            self.env.pop_scope();
                            break Ok(Value::Unit);
                        }
                        Err(diag) if continues_here(&diag.error, loop_label) => {
                            self.env.pop_scope();
                            continue;
                        }
                        Err(e) => {
                            self.env.pop_scope();
                            break Err(e);
                        }
                    }
                    self.env.pop_scope();
                }
            }

            StmtKind::Break { label, value } => {
                let moves_from = self.pending_moves.len();
                let val = match value {
                    Some(expr) => self.eval_expr(expr)?,
                    None => Value::Unit,
                };
                // `break tx` hands `tx` to the loop's value. The statement
                // leaves by `Err`, which `exec_stmt` reads as "left before
                // the hand-over", so the move completes here.
                self.complete_moves(moves_from);
                Err(RuntimeDiagnostic::new(
                    RuntimeError::Break(val, label.clone()),
                    stmt.span,
                ))
            }

            StmtKind::Continue(label) => Err(RuntimeDiagnostic::new(
                RuntimeError::Continue(label.clone()),
                stmt.span,
            )),

            StmtKind::For {
                label,
                binding,
                mutate,
                iter,
                body,
            } => {
                let loop_label = label.as_deref();
                if let Some(kind) = self.float_step_loop(iter) {
                    return self.exec_float_step(kind, iter, binding, body, loop_label);
                }
                let mut iter_val = self.eval_expr(iter)?;

                // A range walks by index rather than through its own
                // `as_sequence()`, the same way native fuses `for i in 0..n`
                // into a counted loop: the common loop in the language shouldn't
                // pay for a yield closure per element.
                if let Some((start, end, inclusive, step, descending, bounded)) =
                    crate::interp::as_range(&iter_val)
                {
                    let (first, walk_step) = if descending {
                        (start, -step)
                    } else {
                        (start, step)
                    };
                    // An unbounded range has no count, so it gets none. This
                    // used to substitute `i64::MAX` for the missing end and
                    // count from there, which made `for x in (big..) { }` stop
                    // at `i64::MAX - 1` and *finish* — where R3 and OV2 say it
                    // panics on overflow. The walk below is `wrapping_`, so a
                    // count is the only thing that was ever stopping it, and
                    // the checked step at the end of the body is what stops it
                    // now.
                    let n = match bounded {
                        true if descending => {
                            Some(crate::value::range_count(start, end, inclusive, -step))
                        }
                        true => Some(crate::value::range_count(start, end, inclusive, step)),
                        // Downward from an unbounded start has nowhere to go:
                        // the empty range SP2 asks for, same as `Range.step`
                        // and `Range.rev` answer for one.
                        false if descending => Some(0),
                        false => None,
                    };
                    let mut k: i64 = 0;
                    loop {
                        if n.is_some_and(|n| k >= n) {
                            break;
                        }
                        let i = first.wrapping_add(k.wrapping_mul(walk_step));
                        self.env.push_scope();
                        self.define_for_binding(binding, Value::int(i));
                        let outcome = self.exec_stmts(body);
                        self.env.pop_scope();
                        match outcome {
                            Ok(_) => {}
                            Err(diag) if breaks_here(&diag.error, loop_label) => break,
                            // Falls through to the step below rather than
                            // taking Rust's `continue`. This was `continue`
                            // when the walk was `for k in 0..n`, where it
                            // advanced the iterator; against the counter below
                            // it skipped the step and re-ran the same value
                            // forever. `t48_loops.rk`, `t_loop_labels.rk` and
                            // `t05_control_flow.rk` all hung.
                            Err(diag) if continues_here(&diag.error, loop_label) => {}
                            Err(e) => return Err(e),
                        }
                        k += 1;
                        // Only the unbounded loop needs checked arithmetic, and
                        // it needs it to end at all: nothing else stops it, and
                        // R3 says an overflow panic is one of the four ways out.
                        // A counted loop can't reach it — `k` stops at `n` —
                        // and this fast path exists to be cheap, so it doesn't
                        // pay for the check.
                        if n.is_none() {
                            crate::interp::overflow::checked_binop(
                                crate::value::IntKind::I64,
                                crate::interp::overflow::ArithOp::Mul,
                                k,
                                walk_step,
                            )
                            .and_then(|off| {
                                crate::interp::overflow::checked_binop(
                                    crate::value::IntKind::I64,
                                    crate::interp::overflow::ArithOp::Add,
                                    first,
                                    off,
                                )
                            })
                            .map_err(|e| RuntimeDiagnostic::new(e, iter.span))?;
                        }
                    }
                    return Ok(Value::Unit);
                }
                // A range the counted walk above can't hold (128-bit bounds)
                // walks through its own `as_sequence`, the body native runs.
                if crate::interp::is_range(&iter_val) {
                    iter_val = self
                        .call_method(iter_val, "as_sequence", vec![], None)
                        .map_err(|e| RuntimeDiagnostic::new(e, iter.span))?;
                }

                match iter_val {
                    Value::Vec(ref v) if *mutate => {
                        let len = v.lock().unwrap().len();
                        // Each element is read and written back by index, and the
                        // checker refuses a resize during the loop (LP14). If one
                        // gets through anyway, say so the way an index does rather
                        // than abort the interpreter (#1670).
                        let in_bounds = |i: usize| -> Result<(), RuntimeDiagnostic> {
                            let now = v.lock().unwrap().len();
                            if i < now {
                                Ok(())
                            } else {
                                Err(RuntimeDiagnostic::new(
                                    RuntimeError::IndexOutOfBounds { index: i as i64, len: now },
                                    iter.span,
                                ))
                            }
                        };
                        for i in 0..len {
                            in_bounds(i)?;
                            let item = v.lock().unwrap()[i].clone();
                            self.env.push_scope();
                            // The item is the vector's element, lent to the body
                            // and written back after it, so a read that would
                            // move it (`let (n, list) = item`) leaves it whole.
                            match binding {
                                ForBinding::Single(name) => self.env.define_lent(
                                    name.clone(),
                                    crate::env::Slot::Var(std::sync::Arc::new(std::sync::Mutex::new(item))),
                                ),
                                _ => self.define_for_binding(binding, item),
                            }
                            let outcome = self.exec_stmts(body);
                            // Write back however the body ended. It used to be
                            // written three times — once each for break, continue
                            // and falling off the end — and the fourth way out was
                            // missing, so `return item` inside the body handed back
                            // the new value and left the collection unchanged (#650).
                            if let ForBinding::Single(name) = binding {
                                if let Some(val) = self.env.get(name) {
                                    let val = val.clone();
                                    if let Err(e) = in_bounds(i) {
                                        self.env.pop_scope();
                                        // A panic in the body is the first thing
                                        // that went wrong; report it, not this.
                                        return match outcome {
                                            Err(d) if !breaks_here(&d.error, loop_label)
                                                && !continues_here(&d.error, loop_label) => Err(d),
                                            _ => Err(e),
                                        };
                                    }
                                    v.lock().unwrap()[i] = val;
                                }
                            }
                            self.env.pop_scope();
                            match outcome {
                                Ok(_) => {}
                                Err(diag) if breaks_here(&diag.error, loop_label) => break,
                                Err(diag) if continues_here(&diag.error, loop_label) => continue,
                                Err(e) => return Err(e),
                            }
                        }
                        Ok(Value::Unit)
                    }
                    // LP13: for mutate on Map — write back values by key
                    Value::Map(ref m) if *mutate => {
                        let map_arc = std::sync::Arc::clone(m);
                        let pairs = map_entries_seeded(&map_arc.lock().unwrap());
                        for (key, val) in pairs {
                            self.env.push_scope();
                            // Bind as tuple (k, v) or single pair
                            if let ForBinding::Tuple(names) = binding {
                                if names.len() >= 2 {
                                    self.env.define(names[0].clone(), key.clone());
                                    self.env.define(names[1].clone(), val);
                                }
                            } else {
                                let pair = Value::tuple(vec![key.clone(), val]);
                                self.define_for_binding(binding, pair);
                            }
                            let outcome = self.exec_stmts(body);
                            // However the body ended — see the Vec arm above (#650).
                            if let ForBinding::Tuple(names) = binding {
                                if names.len() >= 2 {
                                    if let Some(v) = self.env.get(&names[1]) {
                                        let stored = self.map_key(key.clone())
                                            .map_err(|e| RuntimeDiagnostic::new(e, stmt.span))?;
                                        let mut guard = map_arc.lock().unwrap();
                                        if let Some(i) = self.map_index(&guard, &stored)
                                            .map_err(|e| RuntimeDiagnostic::new(e, stmt.span))?
                                        {
                                            guard[i] = v;
                                        }
                                    }
                                }
                            }
                            self.env.pop_scope();
                            match outcome {
                                Ok(_) => {}
                                Err(diag) if breaks_here(&diag.error, loop_label) => break,
                                Err(diag) if continues_here(&diag.error, loop_label) => continue,
                                Err(e) => return Err(e),
                            }
                        }
                        Ok(Value::Unit)
                    }
                    // Map iteration (non-mutating): yield (key, value) tuples
                    Value::Map(ref m) => {
                        let pairs = map_entries_seeded(&m.lock().unwrap());
                        for (key, val) in pairs {
                            self.env.push_scope();
                            if let ForBinding::Tuple(names) = binding {
                                if names.len() >= 2 {
                                    self.env.define(names[0].clone(), key);
                                    self.env.define(names[1].clone(), val);
                                } else if names.len() == 1 {
                                    let pair = Value::tuple(vec![key, val]);
                                    self.define_for_binding(binding, pair);
                                }
                            } else {
                                let pair = Value::tuple(vec![key, val]);
                                self.define_for_binding(binding, pair);
                            }
                            match self.exec_stmts(body) {
                                Ok(_) => {}
                                Err(diag) if breaks_here(&diag.error, loop_label) => {
                                    self.env.pop_scope();
                                    break;
                                }
                                Err(diag) if continues_here(&diag.error, loop_label) => {
                                    self.env.pop_scope();
                                    continue;
                                }
                                Err(e) => {
                                    self.env.pop_scope();
                                    return Err(e);
                                }
                            }
                            self.env.pop_scope();
                        }
                        Ok(Value::Unit)
                    }
                    Value::Vec(ref v) => self.exec_vec_loop(iter, &v, binding, body, loop_label),
                    // type.sequence/SEQ6: a Sequence is a function taking a
                    // yield. Iterating one is calling it — the loop hands over a
                    // yield that runs the body and answers whether to continue,
                    // so the sequence keeps its own traversal state in its own
                    // frame and nothing has to be stored between items (SEQ38).
                    seq @ (Value::Closure { .. } | Value::Function { .. }) => {
                        self.yield_stack.push(super::YieldFrame {
                            binding: binding.clone(),
                            body: body.clone(),
                            label: label.clone(),
                            escaped: None,
                            scope: self.env.capture_shared(),
                            lent: self.env.lent_names(),
                        });
                        // Blame the line inside the sequence that failed, not
                        // this loop, as a method call does (#1110).
                        let outer = self.failed_call_span.take();
                        let driven = self.call_value(seq, vec![Value::Builtin(
                            crate::value::BuiltinKind::SequenceYield,
                        )]);
                        let inner = self.failed_call_span.take();
                        self.failed_call_span = outer;
                        let frame = self.yield_stack.pop();
                        // The body's own escape wins over anything the sequence
                        // says on the way out: a `return` in the loop body is
                        // what the program asked for, and a source unwinding
                        // afterwards is a consequence of it (SEQ8).
                        if let Some(diag) = frame.and_then(|f| f.escaped) {
                            return Err(diag);
                        }
                        driven
                            .map(|_| Value::Unit)
                            .map_err(|e| RuntimeDiagnostic::new(e, inner.unwrap_or(stmt.span)))
                    }
                    _ => Err(RuntimeDiagnostic::new(
                        RuntimeError::TypeError(format!(
                            "cannot iterate over {}",
                            iter_val.type_name()
                        )),
                        stmt.span
                    )),
                }
            }

            StmtKind::Ensure { .. } => Ok(Value::Unit),

            StmtKind::Discard { name, .. } => {
                // Remove the binding from the environment (D1: invalidates binding)
                self.env.remove(name);
                Ok(Value::Unit)
            }

            StmtKind::Comptime(body) => {
                self.env.push_scope();
                let result = self.exec_stmts(body);
                self.env.pop_scope();
                result
            }

            // Every `comptime for` is written out before the program runs, as
            // a plain body per instance (`rask-template`, ctrl.comptime/CT50).
            StmtKind::ComptimeFor { .. } => Err(RuntimeDiagnostic::new(
                RuntimeError::Generic("internal: a `comptime for` reached the interpreter without being written out".into()),
                stmt.span,
            )),

        }
    }

    /// One yield from a `Sequence<T>` being driven by a `for` loop: run the
    /// loop body with the item bound, and answer whether to keep going
    /// (type.sequence/SEQ3).
    ///
    /// The frame comes off the stack for the length of the body so a nested
    /// `for` over another sequence pushes its own on top, and goes back on
    /// afterwards.
    pub(crate) fn run_yield_body(&mut self, args: Vec<Value>) -> Value {
        let Some(mut frame) = self.yield_stack.pop() else {
            // Nothing is driving a loop, so nobody is owed another item. Only
            // reachable if a sequence stored the yield and called it later,
            // which SL2 says it may not.
            return Value::Bool(false);
        };
        // A source that ignored an earlier `false` is calling again after the
        // body already returned or broke out (SEQ13a). Answer `false` again
        // rather than run the body a second time — the loop is over.
        if frame.escaped.is_some() {
            self.yield_stack.push(frame);
            return Value::Bool(false);
        }

        let item = args.into_iter().next().unwrap_or(Value::Unit);
        // An adapter chain over a vector of links (`v.filter(…)`,
        // `v.enumerate()`) yields entries the body may have deleted since the
        // source read them; the loop doesn't visit those (mem.racks/RK15).
        if crate::rack::entry_is_dead(&item) {
            self.yield_stack.push(frame);
            return Value::Bool(true);
        }
        // Rebind the loop's own variables on top of the sequence's frame. The
        // body reads and writes the scope the `for` sits in, not the one the
        // yield was called from.
        self.env.push_scope();
        for (name, cell) in &frame.scope {
            let cell = cell.clone();
            if frame.lent.contains(name) {
                self.env.define_lent(name.clone(), cell);
            } else {
                self.env.define_slot(name.clone(), cell);
            }
        }
        self.define_for_binding(&frame.binding, item);
        let outcome = self.exec_stmts(&frame.body);
        self.env.pop_scope();

        let label = frame.label.as_deref();
        let keep_going = match outcome {
            Ok(_) => true,
            // SEQ7: `break` is `return false`, `continue` is `return true`.
            Err(diag) if breaks_here(&diag.error, label) => false,
            Err(diag) if continues_here(&diag.error, label) => true,
            // A `return`, a `try` propagation, or a `break` aimed further out.
            // Park it for the loop to re-raise and stop the source (SEQ8).
            Err(diag) => {
                frame.escaped = Some(diag);
                false
            }
        };
        self.yield_stack.push(frame);
        Value::Bool(keep_going)
    }

    /// `for x in v` over a vector. Its own function so its locals stay out of
    /// `exec_stmt`'s frame, which every interpreted statement pays for (#759).
    #[inline(never)]
    fn exec_vec_loop(
        &mut self,
        iter: &rask_ast::expr::Expr,
        v: &std::sync::Arc<std::sync::Mutex<crate::value::VecData>>,
        binding: &ForBinding,
        body: &[Stmt],
        loop_label: Option<&str>,
    ) -> Result<Value, RuntimeDiagnostic> {
        // A loop source nothing registered — a temporary, a parameter — is an
        // edge holder while the loop walks it, as natively (mem.racks/RK15). A
        // temporary gives its records back when the loop ends, the way the
        // native loop's cleanup does; a named vector keeps them for as long as
        // it lives.
        let temporary = !matches!(
            iter.kind,
            rask_ast::expr::ExprKind::Field { .. } | rask_ast::expr::ExprKind::Ident(_)
        );
        if !matches!(iter.kind, rask_ast::expr::ExprKind::Field { .. }) {
            let items: Vec<Value> = v.lock().unwrap().items.clone();
            for item in &items {
                crate::rack::register_element(v, item);
            }
        }
        // The loop walks the live vector through a cursor, not a snapshot: a
        // call in the body can pop, clear, swap or replace entries, and the
        // loop visits what is in the vector when it gets there. Its end is
        // fixed at the start, so an entry added meanwhile isn't visited, and a
        // removal moves the cursor back so none is skipped (mem.racks/RK15).
        let cursor = {
            let mut guard = v.lock().unwrap();
            let cursor = std::sync::Arc::new(std::sync::Mutex::new(crate::value::VecCursor {
                next: 0,
                end: guard.len(),
                detached: false,
            }));
            guard.cursors.0.push(std::sync::Arc::clone(&cursor));
            cursor
        };
        let mut outcome = Ok(Value::Unit);
        loop {
            let item = {
                let guard = v.lock().unwrap();
                let mut c = cursor.lock().unwrap();
                // The body deleted the node that owned the vector, or dropped
                // the vector, and it went with it.
                if guard.freed || c.detached || c.next >= c.end || c.next >= guard.len() {
                    break;
                }
                let item = guard.items[c.next].clone();
                c.next += 1;
                item
            };
            self.env.push_scope();
            self.define_for_binding(binding, item);
            let ran = self.exec_stmts(body);
            self.env.pop_scope();
            match ran {
                Ok(_) => {}
                Err(diag) if breaks_here(&diag.error, loop_label) => break,
                Err(diag) if continues_here(&diag.error, loop_label) => continue,
                Err(e) => {
                    outcome = Err(e);
                    break;
                }
            }
        }
        v.lock().unwrap().cursors.0.retain(|c| !std::sync::Arc::ptr_eq(c, &cursor));
        if temporary {
            crate::rack::forget_vec_links(&Value::Vec(std::sync::Arc::clone(v)));
        }
        outcome
    }

    /// `for x in (a..b).step(s)` over floats is a loop form, not a `Range`
    /// method (ctrl.ranges/R9). The checker typed the loop's iterable as the
    /// float range; that type is what picks this walk.
    fn float_step_loop(&self, iter: &rask_ast::expr::Expr) -> Option<FloatKind> {
        let ExprKind::MethodCall { object, method, args, .. } = &iter.kind else { return None };
        if method != "step" || args.len() != 1 || !matches!(object.kind, ExprKind::Range { .. }) {
            return None;
        }
        let ty = self.node_types.get(&iter.id)?;
        // A `T: Float` loop reads its width off the call's type arguments.
        let ty = match self.generic_frames.last().and_then(|f| f.as_deref()) {
            Some(frame) => rask_check::substitute_type(ty, frame),
            None => ty.clone(),
        };
        let rask_types::Type::Generic { args: elems, .. } = ty else { return None };
        match elems.as_slice() {
            [rask_types::GenericArg::Type(t)] if matches!(**t, rask_types::Type::F32 | rask_types::Type::F64) => {
                Some(FloatKind::from_type(t))
            }
            _ => None,
        }
    }

    /// Each value is `start + k * step`, so rounding doesn't build up, and the
    /// loop runs while it's short of the end in the step's direction. Native
    /// lowers the same walk (`lower_for_float_step`).
    fn exec_float_step(
        &mut self,
        kind: FloatKind,
        iter: &rask_ast::expr::Expr,
        binding: &ForBinding,
        body: &[Stmt],
        loop_label: Option<&str>,
    ) -> Result<Value, RuntimeDiagnostic> {
        let ExprKind::MethodCall { object, args, .. } = &iter.kind else { unreachable!("checked by float_step_loop") };
        let ExprKind::Range { start, end, inclusive } = &object.kind else { unreachable!("checked by float_step_loop") };
        let mut float = |this: &mut Self, e: Option<&rask_ast::expr::Expr>| -> Result<Option<f64>, RuntimeDiagnostic> {
            let Some(e) = e else { return Ok(None) };
            match this.eval_expr(e)? {
                Value::Float(f, _) => Ok(Some(f)),
                v => Err(RuntimeDiagnostic::new(
                    RuntimeError::TypeError(format!("float range bound is {}", v.type_name())),
                    e.span,
                )),
            }
        };
        let start = float(self, start.as_deref())?.unwrap_or(0.0);
        let end = float(self, end.as_deref())?;
        let step = float(self, Some(&args[0].expr))?.unwrap_or(0.0);
        let mut k = 0.0f64;
        loop {
            // An `f32` loop works in `f64` and rounds once, as native's does.
            let x = match kind {
                FloatKind::F32 => (start + k * step) as f32 as f64,
                _ => start + k * step,
            };
            let short = match end {
                None => step > 0.0,
                Some(end) if step > 0.0 => if *inclusive { x <= end } else { x < end },
                Some(end) if step < 0.0 => if *inclusive { x >= end } else { x > end },
                Some(_) => false,
            };
            if !short {
                break;
            }
            self.env.push_scope();
            self.define_for_binding(binding, Value::Float(x, kind));
            let outcome = self.exec_stmts(body);
            self.env.pop_scope();
            match outcome {
                Ok(_) => {}
                Err(diag) if breaks_here(&diag.error, loop_label) => break,
                Err(diag) if continues_here(&diag.error, loop_label) => {}
                Err(e) => return Err(e),
            }
            k += 1.0;
        }
        Ok(Value::Unit)
    }

    fn define_for_binding(&mut self, binding: &ForBinding, value: Value) {
        match binding {
            ForBinding::Single(name) => self.env.define(name.clone(), value),
            ForBinding::Tuple(names) => {
                // Destructure tuple/array value into bindings
                if let Some(items) = value.as_tuple_elements() {
                    for (i, name) in names.iter().enumerate() {
                        let val = items.get(i).cloned().unwrap_or(Value::Unit);
                        self.env.define(name.clone(), val);
                    }
                } else {
                    // Single value bound to first name, rest get Unit
                    for (i, name) in names.iter().enumerate() {
                        if i == 0 {
                            self.env.define(name.clone(), value.clone());
                        } else {
                            self.env.define(name.clone(), Value::Unit);
                        }
                    }
                }
            }
        }
    }
}

/// OPT6/OPT29: wrap `value` to match the declared `T?` / `T??` / `Result<T, E>`
/// annotation. No-op for non-Option/non-Result annotations, or when the value
/// already has as many optional layers as the annotation asks for. For Result,
/// picks Ok vs Err by the value's type.
///
/// `have` is how many optional layers the checker gave the value's
/// expression; the annotation's extra layers are added on top. Counting the
/// value's own layers instead can't tell a `none` meant for the outer layer
/// (`let x: i64?? = none`, nothing at all) from an inner `i64?` that is absent
/// (`some(none)`), so it is only the fallback when the type is still open.
pub(crate) fn auto_wrap_for_annotation(value: Value, ty: &TypeExpr, have: Option<usize>) -> Value {
    // `i128`/`u128` are 16-byte types (type.primitives), and the interpreter has
    // a value variant for each with full 128-bit arithmetic behind it. What was
    // missing was ever *producing* one: `IntKind` is a tag on an i64 payload and
    // has no 128-bit width, so `let a: i128 = …` bound a plain `Value::Int` and
    // `a + a` wrapped at 64 bits — `i64::MAX + i64::MAX` came back as -2,
    // silently (#762). The annotation is where the width is known.
    if let Value::Int(n, kind) = value {
        // A literal above `i64::MAX` is carried as its *bit pattern* in an i64
        // with an unsigned kind (that's how `u64::MAX` became writable at all —
        // #517), so widening it has to go through u64 or `18446744073709551615`
        // arrives as -1.
        let widened = if kind.signed() { n as i128 } else { n as u64 as i128 };
        match ty.bare_name().unwrap_or_default() {
            "i128" => return Value::Int128(widened),
            // A genuinely negative value has no u128 to widen into; leave it for
            // the ordinary signedness check rather than wrapping it here.
            "u128" if widened >= 0 => return Value::Uint128(widened as u128),
            // `let a: f64 = 1` — type.primitives/L1 lets an unsuffixed literal
            // take the annotated type, and a float is one of the types it can
            // take. This bound a plain `Value::Int`, so the binding printed as
            // `1` and then `a * 2.0` failed with "expected int, got f64" while
            // native computed 2 (#798). The annotation is where the width and
            // the kind are both known.
            "f64" => return Value::Float(n as f64, FloatKind::F64),
            "f32" => return Value::Float(n as f32 as f64, FloatKind::F32),
            _ => {}
        }
    }
    // `T?`, `T??`, and the long spelling. A parenthesised payload was excluded
    // outright, so `let o: (i64, bool)? = (42, true)` bound the tuple bare and
    // `if o? as v` then found no `Some` to open — and `Option<(i64, bool)>`
    // was never recognised here at all (#1238).
    let want = super::call::optional_depth(ty);
    if want > 0 {
        let have = have.unwrap_or_else(|| value_option_depth(&value));
        let mut out = value;
        for _ in have..want {
            out = Value::some(out);
        }
        return out;
    }
    // A bare value here is the success side: only a `return` may put a bare
    // error on the error side (ER9); a binding needs the whole `T or E`
    // (ER11), and the checker rejects anything else.
    if super::call::result_sides(ty).is_some() {
        if matches!(&value, Value::Enum { name, .. } if name == "Result") {
            return value;
        }
        return Value::ok(value);
    }
    value
}

/// How many optional layers a value already carries at its head.
/// `none` is one layer; `Some(none)` is two; a bare payload is zero.
fn value_option_depth(value: &Value) -> usize {
    match value {
        Value::Enum { name, fields, .. } if name == "Option" => {
            1 + fields.first().map_or(0, value_option_depth)
        }
        _ => 0,
    }
}


impl Interpreter {
}
