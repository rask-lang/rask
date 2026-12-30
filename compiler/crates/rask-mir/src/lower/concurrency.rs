// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Concurrency lowering: Shared read/write blocks, Mutex lock blocks.

use super::{LoweringError, MirLowerer, TypedOperand};
use crate::operand::Mint;
use crate::{
    operand::MirConst, FunctionRef,
    MirOperand, MirRValue, MirStmt, MirStmtKind, MirTerminator, MirTerminatorKind, MirType,
};
use rask_ast::expr::{Expr, ExprKind};
use rask_ast::{NodeId, Span};
use rask_types::Type;

/// Which runtime calls a box's `with` block takes and drops access through.
///
/// Every box in the family hands back the payload's address the same way, so the
/// block itself is one piece of code; only these three names differ. `release` is
/// `None` for a box holding no lock: `Cell` is the internal spelling of the
/// `Local` strategy, which takes none and can't cross a task (`conc.sync/SH7`),
/// so there's nothing to unlock on the way out.
pub(super) struct BoxWithSyms {
    /// Takes exclusive access, returns the payload's address.
    pub acquire: Mint,
    /// The payload's address again, for the write-back — acquire consumed its own
    /// result. Must not re-take access.
    pub data: Mint,
    /// Drops access. `None` when the box holds none.
    pub release: Option<Mint>,
    /// Staged only: takes the lock and sets an empty working copy aside,
    /// handing back the payload's address, for a payload whose clone runs
    /// program code. The block calls that clone and stores the result in the
    /// working copy itself (`lower_box_with_block`).
    pub open: Option<Mint>,
}

/// Which synchronization a `Shared<T, S>` takes (`conc.sync/SH1`). The strategy
/// is a type argument resolved here, at lowering, so nothing about it survives
/// into the emitted code — a `Local` box calls the no-lock runtime directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SharedStrategy {
    /// No lock at all. Several accessors, one task.
    Local,
    /// Read-write lock: many readers at once, or one writer.
    Readers,
    /// Plain lock: one holder at a time, reader or writer.
    Mutex,
}

impl SharedStrategy {
    /// Read it off a type argument's spelling. Anything unrecognised — a bare
    /// `Shared<T>`, an unresolved variable — is `Readers`, which is what bare
    /// `Shared<T>` means (SH3) and the conservative answer (SH8): a box that
    /// turns out to cross tasks is locked, and the one that didn't need to be
    /// only paid for it.
    pub(super) fn from_name(name: &str) -> Self {
        match name.trim() {
            "Local" => SharedStrategy::Local,
            "Mutex" => SharedStrategy::Mutex,
            _ => SharedStrategy::Readers,
        }
    }

    /// The MIR prefix its runtime family answers to. The three families already
    /// existed as three types; the merge is that one type now picks between
    /// them instead of the user doing it at declaration time.
    pub(super) fn prefix(self) -> &'static str {
        match self {
            SharedStrategy::Local => "Cell",
            SharedStrategy::Readers => "Shared",
            SharedStrategy::Mutex => "Mutex",
        }
    }

    /// What gives back one handle on a box of this strategy.
    pub(super) fn release(self) -> &'static str {
        rask_stdlib::handles::shared_release(Some(match self {
            SharedStrategy::Local => "Local",
            SharedStrategy::Readers => "Readers",
            SharedStrategy::Mutex => "Mutex",
        }))
    }

    /// The acquire/data/release triple for a `with` block over this strategy.
    /// `write` picks the exclusive side where the strategy has two.
    pub(super) fn with_syms(self, write: bool) -> BoxWithSyms {
        match self {
            SharedStrategy::Local => BoxWithSyms::CELL,
            SharedStrategy::Mutex => BoxWithSyms::MUTEX,
            SharedStrategy::Readers => {
                if write { BoxWithSyms::SHARED_WRITE } else { BoxWithSyms::SHARED_READ }
            }
        }
    }

    /// What `try_read`/`try_write` take access through: the payload's address
    /// with the lock held, or 0 when someone else holds it (R3). `None` for
    /// `Local`, which takes no lock and so always gets in.
    pub(super) fn try_acquire(self, write: bool) -> Option<Mint> {
        match self {
            SharedStrategy::Local => None,
            SharedStrategy::Mutex => Some(Mint::like("rask_mutex_try_acquire", "Shared_read")),
            SharedStrategy::Readers => Some(if write {
                Mint::like("rask_shared_try_write_acquire", "Shared_read")
            } else {
                Mint::like("rask_shared_try_read_acquire", "Shared_read")
            }),
        }
    }

    /// The staged triple (ST1–ST3). `Local` has none — ST3a rejects it at the
    /// call site, and this falls back to plain exclusive access so a program
    /// that got past the checker still does something defined.
    pub(super) fn staged_syms(self) -> BoxWithSyms {
        match self {
            SharedStrategy::Local => BoxWithSyms::CELL,
            SharedStrategy::Mutex => BoxWithSyms::MUTEX_STAGED,
            SharedStrategy::Readers => BoxWithSyms::SHARED_STAGED,
        }
    }

    /// Acquire and release for an inline guard access. `Local` takes no lock,
    /// so it has nothing to give back. The name that used to stand there,
    /// `Cell_noop_release`, was declared nowhere and codegen stopped at
    /// "Function not found" for every inline `.read()`/`.write()` chain on a
    /// `Shared<T, Local>`.
    pub(super) fn guard_syms(self, write: bool) -> (Mint, Option<Mint>) {
        match self {
            SharedStrategy::Local => (BoxWithSyms::CELL.acquire, None),
            SharedStrategy::Mutex => (BoxWithSyms::MUTEX.acquire, BoxWithSyms::MUTEX.release),
            SharedStrategy::Readers => {
                let syms = if write { BoxWithSyms::SHARED_WRITE } else { BoxWithSyms::SHARED_READ };
                (syms.acquire, syms.release)
            }
        }
    }
}

impl BoxWithSyms {
    // Each strategy's acquire and data are the declared `Shared.read`: the
    // payload's address, which the box keeps owning. The release hands the
    // access back and keeps nothing.
    pub(super) const MUTEX: Self = Self {
        acquire: Mint::like("rask_mutex_acquire", "Shared_read").box_payload(),
        data: Mint::like("rask_mutex_data", "Shared_read").payload_address(),
        release: Some(Mint::borrowing("rask_mutex_release")),
        open: None,
    };

    /// Acquire and data are both `rask_cell_get`, the slot's address with no
    /// lock involved. The acquire hands it back as the access; `cell.get()`
    /// (CE6) is the same call loading the value out.
    pub(super) const CELL: Self = Self {
        acquire: Mint::like("rask_cell_get", "Shared_read").box_payload(),
        data: Mint::like("rask_cell_get", "Shared_read").payload_address(),
        release: None,
        open: None,
    };

    pub(super) const SHARED_READ: Self = Self {
        acquire: Mint::like("rask_shared_read_acquire", "Shared_read").box_payload(),
        data: Mint::like("rask_shared_data", "Shared_read").payload_address(),
        release: Some(Mint::borrowing("rask_shared_release")),
        open: None,
    };

    pub(super) const SHARED_WRITE: Self = Self {
        acquire: Mint::like("rask_shared_write_acquire", "Shared_write").box_payload(),
        data: Mint::like("rask_shared_data", "Shared_read").payload_address(),
        release: Some(Mint::borrowing("rask_shared_release")),
        open: None,
    };

    /// ST1–ST3. `release` is the *commit*: it copies the working copy back and
    /// unlocks. It sits on the inline cleanup path, which every non-panic exit
    /// chains through (ST2); a panic skips it and the runtime's unwind drain runs
    /// the discard the acquire registered instead (ST3).
    pub(super) const MUTEX_STAGED: Self = Self {
        acquire: Mint::like("rask_mutex_staged_acquire", "Shared_read").box_payload(),
        data: Mint::like("rask_mutex_staged_data", "Shared_read").payload_address(),
        release: Some(Mint::borrowing("rask_mutex_staged_commit")),
        open: Some(Mint::like("rask_mutex_staged_open", "Shared_read")),
    };

    pub(super) const SHARED_STAGED: Self = Self {
        acquire: Mint::like("rask_shared_staged_acquire", "Shared_staged").box_payload(),
        data: Mint::like("rask_shared_staged_data", "Shared_staged").payload_address(),
        release: Some(Mint::borrowing("rask_shared_staged_commit")),
        open: Some(Mint::like("rask_shared_staged_open", "Shared_read")),
    };
}

impl<'a> MirLowerer<'a> {

    /// Type argument `i` of a sync box's type: the `T` (0) or the strategy
    /// (1) of `Shared<T, S>`, the `T` of `Mutex<T>`.
    pub(super) fn sync_type_arg(&self, object: &Expr, i: usize) -> Option<rask_types::Type> {
        let ty = self.checked_type_of(object)?;
        let args = self.generic_args(&ty)?;
        match args.get(i)? {
            rask_types::GenericArg::Type(t) => Some((**t).clone()),
        }
    }

    /// The strategy of a `Shared<T, S>` receiver — the second type argument.
    ///
    /// Absent means `Readers`: bare `Shared<T>` is `Shared<T, Readers>` in every
    /// position (SH3), and an unresolved receiver gets the same answer — a lock
    /// you didn't need costs time, and one you did need and skipped costs
    /// correctness (SH8).
    pub(super) fn shared_strategy(&self, object: &Expr) -> SharedStrategy {
        self.sync_type_arg(object, 1)
            .and_then(|s| super::MirContext::type_prefix(&s, self.ctx.type_names))
            .map(|name| SharedStrategy::from_name(&name))
            .unwrap_or(SharedStrategy::Readers)
    }

    /// The MIR type of what a sync box holds: the `T` of `Mutex<T>`/`Shared<T>`.
    /// Only the type name was resolved before, so anything that isn't a named
    /// struct — a `string`, a tuple — fell back to `i64` and got treated as a
    /// word-sized payload. The lock then handed back an address and codegen
    /// loaded eight bytes out of it, which for a `Mutex<string>` is the string's
    /// first half read as a pointer.
    pub(super) fn resolve_sync_payload_mir(&self, object: &Expr) -> Option<MirType> {
        Some(self.ctx.type_to_mir(&self.sync_type_arg(object, 0)?))
    }

    /// Lower `with <box> as v { body }` for a box whose payload is reached by
    /// address — `Mutex` (via `.lock()` or bare) and `Cell`.
    ///
    /// The body runs in this frame, between acquire and release, not in a
    /// synthesized closure. The closure form got two things wrong that no amount
    /// of patching inside it could fix: a `return` in the body returned from the
    /// closure instead of the enclosing function, so the function fell through to
    /// whatever came after the `with`; and the write-back of a word-sized payload
    /// was skipped whenever the body ended terminated, so the mutation was lost
    /// too.
    ///
    /// ```text
    /// func bump(m: Mutex<i64>) -> i64 {
    ///     with m.lock() as v { v = v + 5; return v }
    ///     return -1
    /// }
    /// // was: returns -1, mutex still holds 1.  now: returns 6, holds 6.
    /// ```
    ///
    /// Release (and the write-back) go in a cleanup block on the ensure stack,
    /// so `return`, `try`, `break` and `continue` all run them on the way out.
    pub(super) fn lower_box_with_block(
        &mut self,
        object: &Expr,
        binding: &rask_ast::expr::WithBinding,
        read_only: bool,
        body: &[rask_ast::stmt::Stmt],
        syms: &BoxWithSyms,
    ) -> Result<TypedOperand, LoweringError> {
        let binding_name = binding.name.as_str();
        let (box_op, _) = self.lower_expr(object)?;

        // The binding is the box's payload where it sits (`BindPlace`), the way
        // `with v[i] as x` binds an element: acquire takes access, and `data`
        // hands back the payload's address. A write to `x`, or `&x` passed to
        // a `mutate` parameter, lands in the box. A copy written back on exit
        // dropped the value `x = new` replaced (#2039), and an aggregate bound
        // as acquire's pointer got a slot of its own when `&x` was taken, so
        // `sets(mutate x)` changed that copy and left the box as it was
        // (#2800).
        let guard_ty = self.resolve_sync_payload_mir(object).unwrap_or_else(|| crate::fallback::unknown_type("lower/concurrency:278"));
        let guard_local = self.builder.alloc_local(binding_name.to_string(), guard_ty.clone());
        // A staged copy is the payload's clone (ST1). Where that clone is
        // only storage the runtime copies it; a `clone` the program wrote,
        // anywhere inside, is called here. The runtime's copy shared what
        // such a clone makes anew (a rack it can't copy), and the commit
        // freed it under the copy.
        let program_clone = syms.open.zip(self.sync_type_arg(object, 0)).filter(|(_, payload)| {
            self.ctx.type_defs.clone_runs_program_code(payload)
        });
        let slot = self.builder.alloc_temp(MirType::Ptr);
        if let Some((open, payload)) = program_clone {
            let source = self.builder.alloc_temp(MirType::Ptr);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(source),
                func: open.call(),
                args: vec![box_op.clone()],
            }));
            let held = self.builder.alloc_temp(guard_ty.clone());
            self.bind_place(held, source);
            let cloned = self.clone_one(held, &payload, &guard_ty)?;
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(slot),
                func: syms.data.call(),
                args: vec![box_op.clone()],
            }));
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                addr: slot,
                offset: 0,
                value: MirOperand::Local(cloned),
                store_size: rask_layout::size_of(&guard_ty, self.ctx.target()),
                field: None,
            }));
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: None,
                func: Mint::borrowing("rask_staged_filled").call(),
                args: vec![box_op.clone()],
            }));
        } else {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: None,
                func: syms.acquire.call(),
                args: vec![box_op.clone()],
            }));
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(slot),
                func: syms.data.call(),
                args: vec![box_op.clone()],
            }));
        }
        self.bind_place(guard_local, slot);

        let saved_binding = self.locals.insert(binding_name.to_string(), (guard_local, guard_ty.clone()));
        if read_only {
            self.read_only_withs.insert(guard_local);
        }
        // The binding shadows any outer name for the block only, metadata
        // included.
        let saved_meta = self.local_meta.remove(binding_name);
        self.meta_mut(binding_name).checked_type = self.sync_type_arg(object, 0);
        let depth = self.ensure_stack.len();
        self.push_guard_cleanup(&box_op, syms);

        // `read` and `write` bind the payload where it sits, and `staged` the
        // working copy the exit commits back into it. Either way the box owns
        // what `x` is, so the body may not give it away.
        let hold = match &box_op {
            MirOperand::Local(b) => Some(self.builder.open_hold(
                *b,
                None,
                Self::held_name(object),
                crate::HoldForm::With,
                binding.source.span,
                vec![(guard_local, binding.name.clone())],
            )),
            _ => None,
        };
        let result = self.lower_block(body);
        if let Some(h) = hold {
            self.builder.close_hold(h);
        }

        // Park the block's value in a local of its own before the guard is
        // released. A `with` block is an expression (mem.borrowing, the
        // `const name = with pool[h] as entity { entity.name }` form), and the
        // value has to be read out while the lock is still held.
        let result = result.map(|(op, ty)| {
            if matches!(ty, MirType::Void) || !self.builder.current_block_unterminated() {
                return (op, ty);
            }
            let out = self.builder.alloc_temp(ty.clone());
            // A block ending in a fresh linear value (`go(x.n)` making a
            // `Handle`) owes it; the parked copy is what the caller gets, so
            // the debt goes with it (#2357). A named one (`k`) moves into
            // the copy like any other assignment.
            if let MirOperand::Local(l) = op {
                self.builder.pass_unnamed_linear(l, out);
            }
            // Spanned at the block's last statement, so a discarded value is
            // reported where it was made.
            let mut park = MirStmt::dummy(MirStmtKind::Assign {
                dst: out,
                rvalue: crate::MirRValue::Use(op),
            });
            if let Some(tail) = body.last() {
                park.span = tail.span;
            }
            self.builder.push_stmt(park);
            (MirOperand::Local(out), ty)
        });

        // Fall-through exit runs the same cleanup inline. Early exits already
        // chained through the block on the ensure stack — but they left the
        // current block terminated, and whatever follows the `with` still has to
        // be lowered somewhere. Without a fresh block it landed on top of the
        // body's own terminator and erased it.
        if self.builder.current_block_unterminated() {
            self.emit_scope_cleanup(depth);
        } else {
            let unreachable = self.builder.create_block();
            self.builder.switch_to_block(unreachable);
        }
        self.ensure_stack.truncate(depth);
        match saved_binding {
            Some(prev) => { self.locals.insert(binding_name.to_string(), prev); }
            None => { self.locals.remove(binding_name); }
        }
        match saved_meta {
            Some(prev) => { self.local_meta.insert(binding_name.to_string(), prev); }
            None => { self.local_meta.remove(binding_name); }
        }

        result
    }

    /// Lower `box.try_read(f)` / `box.try_write(f)` (conc.sync/R3): take the
    /// lock if it is free, call `f` with the payload here, release, and answer
    /// `f`'s result as present — or absent, without calling `f`, if someone
    /// else held the lock.
    ///
    /// The runtime used to call the closure itself and hand back
    /// `(result << 1) | 1`, a word no option is laid out as, and it gave the
    /// closure the payload's address where a word-sized payload was expected:
    /// `Shared.mutex(10).try_write(|v| v + 1)` printed 743263169. Run here, the
    /// closure is an ordinary closure call: any payload, any result type.
    ///
    /// A payload with its own storage is handed over where it sits, so
    /// `m.try_write(|v| v.push(x))` lands in the box. A panic in `f` still
    /// unlocks: the acquire registered the access, and the unwind drains it.
    pub(super) fn lower_shared_try(
        &mut self,
        expr: &Expr,
        object: &Expr,
        write: bool,
        f: &Expr,
    ) -> Result<TypedOperand, LoweringError> {
        let strategy = self.shared_strategy(object);
        let syms = strategy.with_syms(write);
        let result_ty = self
            .ctx
            .lookup_raw_type(expr.id)
            .map(|t| self.ctx.type_to_mir(&t))
            .filter(|t| matches!(t, MirType::Option(_)))
            .ok_or_else(|| LoweringError::InvalidConstruct(
                "`try_read`/`try_write` answers an option the checker didn't record".to_string(),
            ))?;
        let MirType::Option(ret_ty) = result_ty.clone() else { unreachable!() };
        let payload_ty = self.resolve_sync_payload_mir(object).ok_or_else(|| {
            LoweringError::InvalidConstruct("`try_read`/`try_write` on a box whose payload the checker didn't record".to_string())
        })?;

        let (box_op, _) = self.lower_expr(object)?;
        let (closure_op, closure_ty) = self.lower_expr(f)?;
        let closure = match closure_op {
            MirOperand::Local(l) => l,
            op => {
                let t = self.builder.alloc_temp(closure_ty);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: t,
                    rvalue: MirRValue::Use(op),
                }));
                t
            }
        };

        let result = self.builder.alloc_temp(result_ty.clone());
        let held_block = self.builder.create_block();
        let merge_block = self.builder.create_block();
        let busy_block = match strategy.try_acquire(write) {
            Some(acquire) => {
                let addr = self.builder.alloc_temp(MirType::Ptr);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(addr),
                    func: acquire.call(),
                    args: vec![box_op.clone()],
                }));
                let held = self.builder.alloc_temp(MirType::Bool);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: held,
                    rvalue: MirRValue::BinaryOp {
                        op: crate::operand::BinOp::Ne,
                        left: MirOperand::Local(addr),
                        right: MirOperand::Constant(MirConst::Int(0)),
                    },
                }));
                let busy = self.builder.create_block();
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: MirOperand::Local(held),
                    then_block: held_block,
                    else_block: busy,
                }));
                Some(busy)
            }
            None => {
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: held_block }));
                None
            }
        };

        // Holding it: hand `f` the payload the way a call hands an argument.
        // `try_write`'s closure takes it `mutate`, so a word-sized payload goes
        // as its slot's address, as any `mutate` scalar does; one with its own
        // storage is already an address into the box.
        self.builder.switch_to_block(held_block);
        let mode = if write { rask_ast::ty::ParamMode::Mutate } else { rask_ast::ty::ParamMode::Borrow };
        let payload = self.builder.alloc_temp(payload_ty.clone());
        let arg = if payload_ty.passed_by_address() {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(payload),
                func: syms.data.box_payload().call(),
                args: vec![box_op.clone()],
            }));
            payload
        } else {
            let slot = self.builder.alloc_temp(MirType::Ptr);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(slot),
                func: syms.data.call(),
                args: vec![box_op.clone()],
            }));
            if super::mutate_param_passing(mode, false, &payload_ty).0.is_some() {
                slot
            } else {
                self.bind_place(payload, slot);
                payload
            }
        };
        let answer = (!matches!(*ret_ty, MirType::Void)).then(|| self.builder.alloc_temp((*ret_ty).clone()));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ClosureCall {
            dst: answer,
            closure,
            args: vec![MirOperand::Local(arg)],
            modes: vec![mode],
        }));
        if let Some(release) = syms.release {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: None,
                func: release.call(),
                args: vec![box_op],
            }));
        }
        let value = match answer {
            Some(a) => MirOperand::Local(a),
            None => MirOperand::Constant(MirConst::Int(0)),
        };
        self.fill_present(result, value);
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge_block }));

        if let Some(busy) = busy_block {
            self.builder.switch_to_block(busy);
            self.fill_absent(result);
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: merge_block }));
        }

        self.builder.switch_to_block(merge_block);
        Ok((MirOperand::Local(result), result_ty))
    }

    /// Schedule the unlock as a scope cleanup, the same shape `ensure` uses:
    /// the main flow skips the block, and every exit path chains through it.
    fn push_guard_cleanup(&mut self, box_op: &MirOperand, syms: &BoxWithSyms) {
        let cleanup_block = self.builder.create_block();
        let continue_block = self.builder.create_block();

        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::EnsurePush { cleanup_block }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: continue_block }));

        self.builder.switch_to_block(cleanup_block);
        if let Some(release) = syms.release {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: None,
                func: release.call(),
                args: vec![box_op.clone()],
            }));
        }
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));

        self.ensure_stack.push(cleanup_block);
        self.builder.switch_to_block(continue_block);
    }

    /// True when `object` is a `Shared<T, S>`, by the checker's type.
    pub(super) fn is_shared_expr(&self, object: &Expr) -> bool {
        matches!(
            self.checked_type_of(object),
            Some(Type::Named(id) | Type::Generic { base: id, .. }) if self.ctx.handle_releases.is_shared(id)
        )
    }

    /// If `object` is a no-arg guard access on a `Shared` — `shared.read()`,
    /// `shared.write()` — return the box
    /// expression and the acquire/release runtime functions for it. The caller
    /// runs the trailing method or field access on the guard between them.
    pub(super) fn sync_guard<'e>(
        &self,
        object: &'e Expr,
    ) -> Option<(&'e Expr, Mint, Option<Mint>)> {
        let ExprKind::MethodCall { object: box_obj, method, args, .. } = &object.kind else {
            return None;
        };
        if !args.is_empty() {
            return None;
        }
        match method.as_str() {
            // `read`/`write` on a `Shared<T, S>`: which lock, if any, is the
            // strategy's business (SH5). All three answer to both verbs — a
            // `read()` under `Mutex` takes the exclusive lock, slower than
            // `Readers` would be there and never wrong.
            "read" | "write" if self.is_shared_expr(box_obj) => {
                let (acquire, release) = self
                    .shared_strategy(box_obj)
                    .guard_syms(method == "write");
                Some((box_obj, acquire, release))
            }
            _ => None,
        }
    }

    /// Lower a guard access on a sync box: `box.lock()/.read()/.write()`
    /// followed by a method call or field access. Acquire the lock and take a
    /// pointer to the inner value, run the trailing operation on that pointer
    /// in this frame, then release. Running in-frame (rather than in a closure,
    /// as the `with` form does) lets the operation return an aggregate — a
    /// `T or E` result — through the normal ABI. A `mutate self` method writes
    /// through to the real value; the lock is held for exactly the operation.
    ///
    /// `make_op` builds the trailing operation given the guard as an ident:
    /// `|g| g.method(args)` or `|g| g.field`.
    /// Take the lock and bind the payload to a synthetic guard local.
    ///
    /// The guard aliases the box's inner value — the acquire call returns a
    /// pointer to it. The local is typed as the inner struct so method dispatch
    /// and field offsets resolve, exactly like a `with pool[h] as e` binding.
    /// Codegen special-cases the acquire functions to bind the returned pointer
    /// directly (a struct pointer-alias), so it isn't copied into a fresh slot —
    /// a `mutate self` method then writes through to the real value.
    ///
    /// Hands back the lowered box, the guard's name, its local and its type. The
    /// caller runs whatever the chain does next and then releases.
    pub(super) fn acquire_sync_guard(
        &mut self,
        box_obj: &Expr,
        acquire: Mint,
    ) -> Result<(MirOperand, String, crate::LocalId, MirType), LoweringError> {
        let (box_op, _) = self.lower_expr(box_obj)?;
        // The guard has the payload's own type: codegen reads it to decide
        // whether to alias the payload where it sits (one passed by address)
        // or load it (a word). Typing every non-struct payload `Ptr` loaded a
        // string's first word and handed that to `string_len` (#1997).
        let guard_ty = self.resolve_sync_payload_mir(box_obj).unwrap_or(MirType::Ptr);
        let guard_name = format!("__lock_guard_{}", self.closure_counter);
        self.closure_counter += 1;
        let guard_local = self.builder.alloc_local(guard_name.clone(), guard_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(guard_local),
            func: acquire.call(),
            args: vec![box_op.clone()],
        }));
        self.locals.insert(guard_name.clone(), (guard_local, guard_ty.clone()));
        // The guard is a name lowering made up, so it carries the payload's
        // type itself: `self.counters.lock().get(k)` on a
        // `Mutex<Map<string, u64>>` resolves the value type from it.
        self.meta_mut(&guard_name).checked_type = self.sync_type_arg(box_obj, 0);
        Ok((box_op, guard_name, guard_local, guard_ty))
    }

    pub(super) fn lower_sync_guard_access(
        &mut self,
        box_obj: &Expr,
        acquire: Mint,
        release: Option<Mint>,
        ret_hint: Option<MirType>,
        make_op: impl FnOnce(Expr) -> Expr,
    ) -> Result<TypedOperand, LoweringError> {
        let (box_op, guard_name, _guard_local, _guard_ty) =
            self.acquire_sync_guard(box_obj, acquire)?;

        // Lower the trailing operation on the guard through the normal path.
        let guard_ident = Expr {
            id: NodeId::DUMMY,
            span: Span::new(0, 0),
            kind: ExprKind::Ident(guard_name.clone()),
        };
        let (result, inner_ret_ty) = self.lower_expr(&make_op(guard_ident))?;

        // Release. The operation's value is a copy (or lives in a caller slot),
        // so it stays valid after the lock is released. A `Local` box took no
        // lock and has nothing to give back.
        if let Some(release) = release {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: None,
                func: release.call(),
                args: vec![box_op],
            }));
        }

        // Pick the return type. The inner op's type (from the method's own
        // signature) is authoritative — it carries a resolved `T or E` result,
        // which the outer expression's checker type often doesn't (a lock chain
        // is frequently left an inference var, collapsing to Ptr). Fall back to
        // the checker hint only when the inner type is an unresolved bare Ptr.
        let ret_ty = if matches!(inner_ret_ty, MirType::Ptr) {
            ret_hint
                .filter(|t| !matches!(t, MirType::Void | MirType::Ptr))
                .unwrap_or(inner_ret_ty)
        } else {
            inner_ret_ty
        };
        Ok((result, ret_ty))
    }

}

// ─── select ────────────────────────────────────────────────────────────────

impl<'a> MirLowerer<'a> {
    /// `select { rx -> v: …, tx <- msg: …, _: … }` (conc.select).
    ///
    /// Compiles to a poll loop over the arms. Each arm gets one non-blocking
    /// probe per round; the first that succeeds jumps to its body. With a
    /// `_:` arm, a round where nothing was ready falls into it (A3). Without
    /// one, the loop yields and goes round again — unless every channel came
    /// back closed (CL1) or the task was cancelled while it waited (CN1): then
    /// the select's value is `Err(SelectError…)`, and an arm's is `Ok(v)`.
    ///
    /// The old lowering fell straight into arm 0 and ran every body in
    /// sequence, so a receive binding was never defined and MIR failed with
    /// `UnresolvedVariable("v")`.
    pub(super) fn lower_select(
        &mut self,
        expr: &Expr,
        arms: &[rask_ast::expr::SelectArm],
        is_priority: bool,
    ) -> Result<TypedOperand, LoweringError> {
        use rask_ast::expr::SelectArmKind;

        if arms.is_empty() {
            return Err(LoweringError::InvalidConstruct(
                "select with zero arms [conc.select/P3]".to_string(),
            ));
        }

        // Channel operands and send payloads are evaluated once, before the
        // loop — polling must not re-run them each round.
        enum Probe {
            Recv { rx: MirOperand, buf: crate::LocalId, elem: MirType, binding: String, arm: usize },
            Send { tx: MirOperand, buf: crate::LocalId, arm: usize, leaves: Option<crate::NodesGone> },
        }
        let mut probes = Vec::new();
        let mut default_arm: Option<usize> = None;

        for (i, arm) in arms.iter().enumerate() {
            match &arm.kind {
                SelectArmKind::Recv { channel, binding } => {
                    let (rx, _) = self.lower_expr(channel)?;
                    let elem = self.channel_elem_type(channel)?;
                    // One-element array so the buffer is a real stack slot the
                    // runtime can write into; a scalar local would spill to a
                    // fresh slot per `Ref` and lose the value.
                    let buf = self.builder.alloc_temp(MirType::Array {
                        elem: Box::new(elem.clone()),
                        len: 1,
                    });
                    probes.push(Probe::Recv { rx, buf, elem, binding: binding.clone(), arm: i });
                }
                SelectArmKind::Send { channel, value } => {
                    let (tx, _) = self.lower_expr(channel)?;
                    let elem = self.channel_elem_type(channel)?;
                    // The channel cuts a rack in it as it takes it (RK24);
                    // the caller's local links into it die at the probe.
                    let leaves = self
                        .ctx
                        .lookup_raw_type(value.id)
                        .filter(|t| self.carries_nodes(t))
                        .map(|t| self.left_nodes(&[&t]));
                    let (value, value_ty) = self.lower_expr(value)?;
                    // The runtime copies the element out of a buffer, at the
                    // channel's element size — the same one-element slot the
                    // receive arm reads into.
                    let value = self.coerce_into_wrapper(
                        rask_ast::coercion::CoercionSite::Argument, value, &value_ty, &elem,
                    );
                    let value = self.as_slot_value(value, &elem);
                    let buf = self.builder.alloc_temp(MirType::Array {
                        elem: Box::new(elem.clone()),
                        len: 1,
                    });
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                        addr: buf,
                        offset: 0,
                        value,
                        store_size: rask_layout::size_of(&elem, self.ctx.target()),
                        field: None,
                    }));
                    probes.push(Probe::Send { tx, buf, arm: i, leaves });
                }
                SelectArmKind::Default => default_arm = Some(i),
            }
        }

        // A send arm that didn't fire still owns its payload: the select
        // took it from the caller, and nothing else will release it. The
        // checker moves a value into one arm only, so each buffer holds a
        // value of its own.
        let unsent: Vec<(usize, crate::LocalId)> = probes
            .iter()
            .filter_map(|p| match p {
                Probe::Send { buf, arm, .. } => Some((*arm, *buf)),
                Probe::Recv { .. } => None,
            })
            .collect();
        let drop_unsent = |this: &mut Self, fired: Option<usize>| {
            for &(arm, buf) in &unsent {
                if Some(arm) != fired {
                    this.builder.push_stmt(MirStmt::dummy(MirStmtKind::Drop { local: buf }));
                }
            }
        };

        let merge_block = self.builder.create_block();
        let poll_block = self.builder.create_block();
        let landing_block = self.builder.create_block();
        let arm_blocks: Vec<crate::BlockId> =
            arms.iter().map(|_| self.builder.create_block()).collect();
        let probe_blocks: Vec<crate::BlockId> =
            (0..probes.len()).map(|_| self.builder.create_block()).collect();
        // One "move to the next arm in the cycle, or stop" block per probe —
        // see the rotation comment below.
        let advance_blocks: Vec<crate::BlockId> =
            (0..probes.len()).map(|_| self.builder.create_block()).collect();

        // Tracks whether any channel could still deliver. Reset every round so
        // a channel closing mid-wait is noticed.
        let any_open = self.builder.alloc_temp(MirType::Bool);
        // `T or SelectError` when the select can wait; the checker's type.
        let select_ty = self.lookup_expr_type(expr);
        let wrapped = match (default_arm, &select_ty) {
            (None, Some(ty @ MirType::Result { .. })) => Some(ty.clone()),
            _ => None,
        };
        // The checker's type, so a string an arm hands out is held by a
        // string local. Typed `i64`, the copy into it took no reference and
        // the arm's release freed what the select returned (#1983).
        let result_ty = select_ty.unwrap_or(MirType::Void);
        let result_local = self.builder.alloc_temp(if matches!(result_ty, MirType::Void) {
            MirType::I64
        } else {
            result_ty.clone()
        });
        // How many arms this round has probed — the cycle stops once every
        // arm's had exactly one turn, wherever it started.
        let visited = self.builder.alloc_temp(MirType::I64);
        // Read before the arms are probed, so a channel that changes after a
        // probe found it not ready still wakes the wait below (#1342).
        let epoch = self.builder.alloc_temp(MirType::I64);

        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: poll_block }));
        self.builder.switch_to_block(poll_block);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(epoch),
            func: FunctionRef::reading("rask_select_epoch"),
            args: vec![],
        }));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: any_open,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Bool(false))),
        }));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: visited,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(0))),
        }));

        // conc.select/P1: a plain `select` picks uniformly among the ready arms
        // so one busy channel can't starve the rest. A full shuffle every poll
        // is more than that guarantee needs — starting the probe cycle at a
        // rotating offset removes the starvation for the cost of one runtime
        // counter bump. `select_priority` keeps listed order, so it always
        // starts at arm 0.
        if probes.is_empty() {
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                target: landing_block,
            }));
        } else if is_priority || probes.len() == 1 {
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                target: probe_blocks[0],
            }));
        } else {
            let start = self.builder.alloc_temp(MirType::I64);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(start),
                func: FunctionRef::reading("rask_select_rotate"),
                args: vec![MirOperand::Constant(MirConst::Int(probes.len() as i64))],
            }));
            let cases = (0..probes.len()).map(|i| (i as u64, probe_blocks[i])).collect();
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Switch {
                value: MirOperand::Local(start),
                cases,
                default: probe_blocks[0],
            }));
        }

        for (p, probe) in probes.iter().enumerate() {
            self.builder.switch_to_block(probe_blocks[p]);
            let (status, arm_idx) = match probe {
                Probe::Recv { rx, buf, .. } => {
                    let addr = self.builder.alloc_temp(MirType::Ptr);
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: addr,
                        rvalue: MirRValue::Ref(*buf),
                    }));
                    let status = self.builder.alloc_temp(MirType::I64);
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                        dst: Some(status),
                        func: FunctionRef::reading("rask_channel_try_recv_into"),
                        args: vec![rx.clone(), MirOperand::Local(addr)],
                    }));
                    (status, *match probe { Probe::Recv { arm, .. } => arm, _ => unreachable!() })
                }
                Probe::Send { tx, buf, arm, leaves } => {
                    let addr = self.builder.alloc_temp(MirType::Ptr);
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: addr,
                        rvalue: MirRValue::Ref(*buf),
                    }));
                    let status = self.builder.alloc_temp(MirType::I64);
                    let mut func = FunctionRef::reading("rask_channel_try_send_ptr");
                    if leaves.is_some() {
                        func.nodes_gone = leaves.clone();
                    }
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                        dst: Some(status),
                        func,
                        args: vec![tx.clone(), MirOperand::Local(addr)],
                    }));
                    (status, *arm)
                }
            };

            // RASK_CHAN_OK is 0; CLOSED is -1; FULL/EMPTY are -2/-3.
            let ready = self.builder.alloc_temp(MirType::Bool);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: ready,
                rvalue: MirRValue::BinaryOp {
                    op: crate::operand::BinOp::Eq,
                    left: MirOperand::Local(status),
                    right: MirOperand::Constant(MirConst::Int(0)),
                },
            }));
            let not_ready = self.builder.create_block();
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                cond: MirOperand::Local(ready),
                then_block: arm_blocks[arm_idx],
                else_block: not_ready,
            }));

            // Not ready: still open unless the channel reported CLOSED (CL2 —
            // a closed channel is skipped, the others keep being waited on).
            self.builder.switch_to_block(not_ready);
            let closed = self.builder.alloc_temp(MirType::Bool);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: closed,
                rvalue: MirRValue::BinaryOp {
                    op: crate::operand::BinOp::Eq,
                    left: MirOperand::Local(status),
                    right: MirOperand::Constant(MirConst::Int(-1)),
                },
            }));
            let mark_open = self.builder.create_block();
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                cond: MirOperand::Local(closed),
                then_block: advance_blocks[p],
                else_block: mark_open,
            }));
            self.builder.switch_to_block(mark_open);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: any_open,
                rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Bool(true))),
            }));
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: advance_blocks[p] }));

            // Count this arm as checked; once every arm's had its turn this
            // round, land — otherwise carry on to the next arm in the cycle
            // (wrapping past the end, since the cycle can start anywhere).
            self.builder.switch_to_block(advance_blocks[p]);
            let new_visited = self.builder.alloc_temp(MirType::I64);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: new_visited,
                rvalue: MirRValue::BinaryOp {
                    op: crate::operand::BinOp::Add,
                    left: MirOperand::Local(visited),
                    right: MirOperand::Constant(MirConst::Int(1)),
                },
            }));
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: visited,
                rvalue: MirRValue::Use(MirOperand::Local(new_visited)),
            }));
            let done = self.builder.alloc_temp(MirType::Bool);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: done,
                rvalue: MirRValue::BinaryOp {
                    op: crate::operand::BinOp::Eq,
                    left: MirOperand::Local(new_visited),
                    right: MirOperand::Constant(MirConst::Int(probes.len() as i64)),
                },
            }));
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                cond: MirOperand::Local(done),
                then_block: landing_block,
                else_block: probe_blocks[(p + 1) % probes.len()],
            }));
        }

        // Nothing fired this round.
        self.builder.switch_to_block(landing_block);
        if let Some(idx) = default_arm {
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                target: arm_blocks[idx],
            }));
        } else {
            let wait = self.builder.create_block();
            let all_closed = self.builder.create_block();
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                cond: MirOperand::Local(any_open),
                then_block: wait,
                else_block: all_closed,
            }));

            // Nothing ready: sleep until some channel changes, then probe
            // again. It used to yield and probe straight away, which spun a
            // worker and, under sim, hid a deadlocked select as a busy one.
            // A cancel ends the wait (conc.async/CN3), after a round that found
            // nothing ready.
            self.builder.switch_to_block(wait);
            let cancelled = self.builder.alloc_temp(MirType::I64);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(cancelled),
                func: FunctionRef::reading("rask_select_wait"),
                args: vec![MirOperand::Local(epoch)],
            }));
            let cancelled_block = self.builder.create_block();
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                cond: MirOperand::Local(cancelled),
                then_block: cancelled_block,
                else_block: poll_block,
            }));

            let Some(sel_ty) = &wrapped else {
                return Err(LoweringError::InvalidConstruct(
                    "select without a `_:` arm has no `T or SelectError` type".to_string(),
                ));
            };
            for (block, variant) in [(all_closed, "Closed"), (cancelled_block, "Cancelled")] {
                self.builder.switch_to_block(block);
                drop_unsent(self, None);
                self.store_select_err(result_local, sel_ty, variant)?;
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                    target: merge_block,
                }));
            }
        }

        // Arm bodies. A receive arm binds its value from the probe's buffer.
        for (i, arm) in arms.iter().enumerate() {
            self.builder.switch_to_block(arm_blocks[i]);
            drop_unsent(self, Some(i));
            if let Some(Probe::Recv { buf, elem, binding, .. }) =
                probes.iter().find(|p| matches!(p, Probe::Recv { arm, .. } if *arm == i))
            {
                // The value left the channel: the binding owns it, the way
                // `v.remove(i)` owns what it took. Read as a plain index, it
                // was a view of the buffer and nothing ever released it
                // (#1983).
                let addr = self.builder.alloc_temp(MirType::Ptr);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: addr,
                    rvalue: MirRValue::Ref(*buf),
                }));
                let bound = self.builder.alloc_local(binding.clone(), elem.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(bound),
                    func: crate::runtime_ops::field_take(),
                    args: vec![
                        MirOperand::Local(addr),
                        MirOperand::Constant(MirConst::Int(rask_layout::size_of(elem, self.ctx.target()) as i64)),
                    ],
                }));
                self.locals.insert(binding.clone(), (bound, elem.clone()));
            }
            let (arm_val, arm_ty) = self.lower_expr(&arm.body)?;
            if wrapped.is_some() {
                self.store_result_arm(result_local, 0, arm_val, &arm_ty);
            } else if !matches!(result_ty, MirType::Void) {
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: result_local,
                    rvalue: MirRValue::Use(arm_val),
                }));
            }
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
                target: merge_block,
            }));
        }

        self.builder.switch_to_block(merge_block);
        if let Some(ty) = wrapped {
            return Ok((MirOperand::Local(result_local), ty));
        }
        Ok((MirOperand::Local(result_local), result_ty))
    }

    /// `Err(SelectError.<variant>)` into the select's result.
    fn store_select_err(
        &mut self,
        result: crate::LocalId,
        sel_ty: &MirType,
        variant: &str,
    ) -> Result<(), LoweringError> {
        let declared = match sel_ty {
            MirType::Result { err, .. } => Some((**err).clone()),
            _ => None,
        };
        let (err, err_ty) = declared.and_then(|t| self.lower_enum_variant(&t, variant)).ok_or_else(|| {
            LoweringError::InvalidConstruct(format!(
                "SelectError.{variant} missing — stdlib/builtins.rk declares it"
            ))
        })?;
        self.store_result_arm(result, 1, err, &err_ty);
        Ok(())
    }

    /// A Result's tag, zeroed origin, and payload, the way `coerce_into_wrapper`
    /// builds one.
    fn store_result_arm(&mut self, result: crate::LocalId, tag: i64, val: MirOperand, ty: &MirType) {
        let result_ty = self.builder.local_type(result).unwrap_or(MirType::Void);
        // Each arm makes the result anew, so the release pass owns what it holds.
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local: result }));
        self.store_wrapper_tag(result, &result_ty, tag);
        if matches!(ty, MirType::Void) {
            return;
        }
        self.store_wrapper_payload(result, &result_ty, val, ty);
    }

    /// Element type behind a channel expression, from its checked
    /// `Receiver<T>` or `Sender<T>`.
    fn channel_elem_type(&self, channel: &Expr) -> Result<MirType, LoweringError> {
        let ty = self.ctx.lookup_raw_type(channel.id);
        match ty.as_deref() {
            Some(rask_types::Type::Generic { args, .. } | rask_types::Type::UnresolvedGeneric { args, .. }) => match args.first() {
                Some(rask_types::GenericArg::Type(t)) if !matches!(**t, rask_types::Type::Var(_)) => Ok(self.ctx.type_to_mir(t)),
                _ => Err(LoweringError::no_checked_type("channel's element")),
            },
            _ => Err(LoweringError::no_checked_type("channel")),
        }
    }
}
