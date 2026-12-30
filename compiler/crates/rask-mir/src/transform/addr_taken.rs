// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Give a captured scalar a home in memory.
//!
//! A scope-limited closure *borrows* what it captures: the environment holds
//! the variable's address and the body reads and writes through it, so a write
//! inside the closure is a write to the enclosing variable (mem.closures/MC1).
//!
//! For anything passed by address that costs nothing — the local's Cranelift
//! variable already holds the address. For a scalar it can't work at all: an
//! SSA value has no address. `Ref` on a scalar used to spill a *copy* to a
//! fresh stack slot and hand back that, so every write through it landed on
//! the copy and vanished (#1038).
//!
//! This pass makes those scalars memory-resident. A read becomes a load, a
//! write becomes a store, and the local itself stops being used as a value:
//!
//! ```text
//! _5 = _5 + 1        →    _t0 = Deref(_5)
//!                         _t1 = _t0 + 1
//!                         Store { addr: _5, value: _t1 }
//! ```
//!
//! `_5` is now only ever an address, which frees its Cranelift variable to
//! hold the stack slot rather than the value — the same convention a struct
//! local already uses. Codegen needs no notion of a local that is secretly in
//! memory.
//!
//! Doing it here rather than in codegen is also what keeps the write path
//! honest. MIR has one place that knows how a statement touches a local
//! (`analysis::uses`) and every pass already depends on it; the Cranelift
//! builder has twenty-seven unmarked `def_var` calls, and missing one leaves
//! the variable's memory stale while the SSA copy moves on — a silently wrong
//! answer, which is the failure mode that let #1038 hide in the first place.
//!
//! Runs before SSA construction, so no phi is ever built over a variable that
//! lives in memory. That is what a mem2reg pass refuses to promote, reached
//! from the other side.

use std::collections::HashSet;

use crate::analysis::uses::{self, UseKind};
use crate::{
    LocalId, MirFunction, MirLocal, MirOperand, MirRValue, MirStmt, MirStmtKind, MirType,
};

/// The locals a function addresses rather than holds, split by who owns the
/// storage.
#[derive(Debug, Default)]
pub struct AddrTaken {
    /// Scalars whose address is handed to a closure environment built here.
    /// This frame owns the storage, so each needs a stack slot — an aggregate
    /// has one already, which is why only scalars are listed.
    pub owned: HashSet<LocalId>,
    /// Locals whose address arrived from somewhere else, of any type: a
    /// closure environment (a by-ref `LoadCapture`), or a collection's slot
    /// (`BindPlace`). The storage belongs to the frame that
    /// created the closure, so these must get no slot of their own: a local
    /// listed in `stack_slot_map` while its variable points somewhere else is
    /// read through whichever of the two a given site happens to consult, and
    /// a word-sized struct came back from `|| { return s }` as the address
    /// instead of the value.
    pub borrowed: HashSet<LocalId>,
}

impl AddrTaken {
    pub fn contains(&self, id: LocalId) -> bool {
        self.owned.contains(&id) || self.borrowed.contains(&id)
    }

    pub fn is_empty(&self) -> bool {
        self.owned.is_empty() && self.borrowed.is_empty()
    }
}

/// Which locals something wants the *address* of, before the rewrite runs.
///
/// This is the rewrite's own input. It says who needs memory, not who has it
/// yet — `analyze` is the post-rewrite question, and codegen asks that one.
pub fn wants_address(func: &MirFunction) -> AddrTaken {
    let mut found = AddrTaken::default();

    for block in &func.blocks {
        for stmt in &block.statements {
            match &stmt.kind {
                MirStmtKind::ClosureCreate { captures, .. }
                | MirStmtKind::EnsureHookRegister { captures, .. } => {
                    for c in captures.iter().filter(|c| c.by_ref) {
                        found.owned.insert(c.local_id);
                    }
                }
                // Both addressed modes name storage this frame does not own —
                // the creating frame's for a borrow, the environment block's
                // for an `own` capture — so neither gets a slot here.
                _ if establishes_address(stmt).is_some() => {
                    found.borrowed.extend(establishes_address(stmt));
                }
                // Any local whose address is taken needs a stable one. `Ref` on
                // a scalar used to spill a copy and hand back the copy's
                // address, which is a lie the moment anything writes through it
                // — that is #899 as well as #1038. An aggregate has a slot
                // already, but `x = v` written as a value made a new SSA version
                // in a new slot, and `&x` kept pointing at the old one (#2625).
                MirStmtKind::Assign { rvalue: MirRValue::Ref(id), .. } => {
                    if func.local_ty(*id).is_some_and(|ty| *ty != MirType::Void) {
                        found.owned.insert(*id);
                    }
                }
                _ => {}
            }
        }
    }

    // A closure body that captures one of its own by-ref captures names the
    // same local both ways. The pointer it already holds is the address to
    // pass on, so there is nothing for this frame to own.
    for id in &found.borrowed {
        found.owned.remove(id);
    }
    found
}

/// The local a statement makes name storage elsewhere: an addressed
/// `LoadCapture` or a `BindPlace`. That is the one write such a local keeps.
fn establishes_address(stmt: &MirStmt) -> Option<LocalId> {
    match &stmt.kind {
        MirStmtKind::LoadCapture { dst, access, .. } if access.is_addressed() => Some(*dst),
        MirStmtKind::BindPlace { dst, .. } => Some(*dst),
        _ => None,
    }
}

/// Which locals of `func` actually live in memory — what codegen needs to know
/// to type their variables and hand them slots.
///
/// A local qualifies when something wants its address *and* nothing writes it
/// as a value any more. The second half is what the rewrite establishes, so
/// asking for it here rather than assuming it means codegen reads the MIR in
/// front of it instead of trusting that a pass ran. MIR that never went through
/// `run` keeps its old meaning — `Ref` spills a copy — rather than being
/// miscompiled, which is what tests and other MIR producers depend on.
pub fn analyze(func: &MirFunction) -> AddrTaken {
    let wanted = wants_address(func);
    if wanted.is_empty() {
        return wanted;
    }
    let written = locals_written_as_values(func);
    AddrTaken {
        // Only a scalar needs a slot of its own here; an aggregate local
        // already has one and its variable already holds the address.
        owned: wanted
            .owned
            .difference(&written)
            .copied()
            .filter(|id| is_scalar(func, *id))
            .collect(),
        borrowed: wanted.borrowed.difference(&written).copied().collect(),
    }
}

/// Locals some statement still assigns a value to.
///
/// The statement that establishes a local's address is excluded: that is the
/// one write a memory-resident local keeps.
fn locals_written_as_values(func: &MirFunction) -> HashSet<LocalId> {
    let mut written = HashSet::new();
    for block in &func.blocks {
        for stmt in &block.statements {
            if establishes_address(stmt).is_some() {
                continue;
            }
            if let Some(dst) = uses::stmt_def(stmt) {
                written.insert(dst);
            }
        }
    }
    written
}

/// A by-ref capture whose local codegen would not treat as memory-resident.
///
/// There is no safe way to compile that: the environment would hold the
/// scalar's value while the closure body loads through it as a pointer, which
/// is a wrong answer rather than a crash. It means a pass moved a
/// `ClosureCreate` into a function the rewrite had already finished with —
/// `transform::inline` declines such functions for exactly this reason.
pub fn unprepared_capture(func: &MirFunction) -> Option<LocalId> {
    let wanted = wants_address(func);
    if wanted.is_empty() {
        return None;
    }
    let written = locals_written_as_values(func);
    for block in &func.blocks {
        for stmt in &block.statements {
            let MirStmtKind::ClosureCreate { captures, .. } = &stmt.kind else { continue };
            for c in captures.iter().filter(|c| c.by_ref) {
                if wanted.owned.contains(&c.local_id) && written.contains(&c.local_id) {
                    return Some(c.local_id);
                }
            }
        }
    }
    None
}

/// True when the local is held in an SSA value rather than addressed.
///
/// `passed_by_address` is the shared answer to "does the variable hold the
/// data or a pointer to it" — its own doc records what went wrong when callers
/// spelled out their own lists instead.
fn is_scalar(func: &MirFunction, id: LocalId) -> bool {
    func.local_ty(id).is_some_and(|ty| !ty.passed_by_address() && *ty != MirType::Void)
}

/// Settle the closure-environment questions that have to be answered before
/// SSA, then make the remaining captured scalars memory-resident.
///
/// Three steps, in this order and for this reason:
///
///   1. Decide stack or heap for every environment. It is the first thing
///      because step 2 reads the answer: whether a capture may stay a borrow
///      turns on whether the *other* closure holding it escapes.
///   2. Withdraw the borrow from closures the frame hands on. Whole-program,
///      because the flag lives in two places that must agree — the
///      `ClosureCreate` that builds the environment and the `LoadCapture`s in
///      the closure's own function, which is a separate `MirFunction`.
///   3. Rewrite the still-borrowed scalars into loads and stores, per function.
///
/// Step 1 used to be the pipeline's first pass, which ran after this. Nothing
/// else sat between them, so moving it here changes only what step 2 gets to
/// read.
pub fn run_all(fns: &mut [MirFunction], target: rask_ast::Target, vtables: &crate::vtable_layout::VtableBodies) {
    crate::optimize_all_closures(fns, vtables);
    let by_value = crate::closures::closures_handed_on(fns, vtables);
    if !by_value.is_empty() {
        withdraw_borrows(fns, &by_value, target);
    }
    for func in fns.iter_mut() {
        run(func, target);
    }
}

/// Turn the named closures' captures back into copies, on both sides.
fn withdraw_borrows(fns: &mut [MirFunction], by_value: &HashSet<crate::FuncId>, target: rask_ast::Target) {
    // The environment layout changes with the flag — a by-ref slot is a word,
    // a by-value one is as wide as the type — so the offsets have to be rebuilt
    // to match on both sides. Rebuilding from the local's own MIR type is what
    // lowering did.
    let mut layouts: Vec<(crate::FuncId, Vec<(u32, bool)>)> = Vec::new();

    for func in fns.iter_mut() {
        let types: Vec<(LocalId, MirType)> = func
            .locals
            .iter()
            .chain(func.params.iter())
            .map(|l| (l.id, l.ty.clone()))
            .collect();
        let lenders: HashSet<LocalId> = func.params.iter().map(|p| p.id).filter(|id| points_at_lender(func, *id)).collect();
        for block in &mut func.blocks {
            for stmt in &mut block.statements {
                let MirStmtKind::ClosureCreate { func: body, captures, .. } = &mut stmt.kind else {
                    continue;
                };
                if !by_value.contains(body) {
                    continue;
                }
                let tys: Vec<MirType> = captures
                    .iter()
                    .map(|c| types.iter().find(|(id, _)| *id == c.local_id).map_or(MirType::Ptr, |(_, ty)| ty.clone()))
                    .collect();
                // A `mutate` aggregate parameter's address is the caller's
                // storage, which outlives this frame: that borrow stays.
                let keeps: Vec<bool> = captures.iter().map(|c| c.by_ref && lenders.contains(&c.local_id)).collect();
                let laid = crate::lay_out_captures(
                    captures.iter().zip(&tys).zip(&keeps).map(|((c, ty), keep)| (c.local_id, ty.clone(), *keep, c.copy)),
                    target,
                );
                let mut offsets = Vec::with_capacity(captures.len());
                for (((c, l), ty), keep) in captures.iter_mut().zip(&laid).zip(tys).zip(keeps) {
                    if keep {
                        c.offset = l.offset;
                        offsets.push((l.offset, true));
                        continue;
                    }
                    // A Copy value is copied in with references of its own,
                    // taken at the create (the free pass runs after this), so the
                    // environment gives them back. `|| tag` handed to
                    // `Shared.mutex` leaked its string. Anything else stays the
                    // frame's: it was never moved in.
                    if c.copy {
                        c.owns = Some(ty);
                    }
                    c.by_ref = false;
                    c.size = l.size;
                    c.offset = l.offset;
                    offsets.push((l.offset, false));
                }
                layouts.push((*body, offsets));
            }
        }
    }

    for func in fns.iter_mut() {
        let Some((_, offsets)) = layouts.iter().find(|(n, _)| *n == func.id) else {
            continue;
        };
        // The body emits one `LoadCapture` per capture, in capture order, at the
        // top of the entry block — a nested closure has a function of its own —
        // so the nth one here is the nth capture there. Counting only the by-ref
        // ones would misalign the moment a closure mixed the two.
        let mut nth = 0usize;
        for block in &mut func.blocks {
            for stmt in &mut block.statements {
                if let MirStmtKind::LoadCapture { offset, access, .. } = &mut stmt.kind {
                    let keep = offsets.get(nth).is_some_and(|(_, keep)| *keep);
                    if let Some((o, _)) = offsets.get(nth) {
                        *offset = *o;
                    }
                    // The environment now holds the value rather than a pointer
                    // to a frame that has gone. It is the variable's home from
                    // here on, so the body still works through its address —
                    // dropping to a loaded copy would throw away every write.
                    if !keep {
                        *access = crate::CaptureAccess::Owned;
                    }
                    nth += 1;
                }
            }
        }
    }
}

/// `id` is a `mutate` parameter whose local is the caller's address: an
/// aggregate, not a scalar or a handle that gets a pointer of its own.
fn points_at_lender(func: &MirFunction, id: LocalId) -> bool {
    func.params.iter().position(|p| p.id == id).is_some_and(|i| {
        func.param_modes.get(i) == Some(&rask_ast::ty::ParamMode::Mutate)
            && crate::lower::mutate_param_by_pointer(&func.params[i].ty)
            && !crate::lower::is_runtime_handle(&func.params[i].ty)
    })
}

/// Rewrite every read of an address-taken scalar into a load and every write
/// into a store. Returns the locals that were made memory-resident.
pub fn run(func: &mut MirFunction, target: rask_ast::Target) -> AddrTaken {
    let taken = wants_address(func);
    if taken.is_empty() {
        return taken;
    }

    let mut next_local = func
        .locals
        .iter()
        .chain(func.params.iter())
        .map(|l| l.id.0 + 1)
        .max()
        .unwrap_or(0);
    let mut fresh: Vec<MirLocal> = Vec::new();

    // A fresh temp of the same type, to carry the loaded or about-to-be-stored
    // value. Named after its source so `--dump-mir` stays readable.
    let mut new_temp = |ty: &MirType, of: LocalId, fresh: &mut Vec<MirLocal>| {
        let id = LocalId(next_local);
        next_local += 1;
        fresh.push(MirLocal {
            id,
            name: Some(format!("__mem{}_{}", of.0, id.0)),
            ty: ty.clone(),
            is_param: false,
        });
        id
    };

    // Every address-taken local has to stop being written as a value, whatever
    // its type. Otherwise SSA versions it, each version gets storage of its
    // own, and the capture points at one while the write lands in another —
    // which is how `mut hit: T? = none` written from inside a closure stayed
    // `none` while the same write to an `i32` worked.
    //
    // Reads are the part that differs by type. A scalar's variable holds its
    // value, so a read becomes a load. An aggregate's variable holds its
    // address already and every read of one goes through that address, so
    // reads are left as they are.
    let types: Vec<(LocalId, MirType)> = func
        .locals
        .iter()
        .chain(func.params.iter())
        .filter(|l| taken.contains(l.id))
        .filter(|l| l.ty != MirType::Void)
        .map(|l| (l.id, l.ty.clone()))
        .collect();
    if types.is_empty() {
        return taken;
    }
    let rewritable: HashSet<LocalId> = types.iter().map(|(id, _)| *id).collect();
    let load_on_read: HashSet<LocalId> = types
        .iter()
        .filter(|(_, ty)| !ty.passed_by_address())
        .map(|(id, _)| *id)
        .collect();
    let ty_of = |id: LocalId| -> MirType {
        types.iter().find(|(i, _)| *i == id).map(|(_, t)| t.clone()).unwrap()
    };

    for block in &mut func.blocks {
        let mut out: Vec<MirStmt> = Vec::with_capacity(block.statements.len());

        for mut stmt in block.statements.drain(..) {
            // The by-ref LoadCapture is what *establishes* the address. Leave
            // it alone: rewriting its destination into a store would store the
            // pointer through itself.
            if establishes_address(&stmt).is_some_and(|dst| rewritable.contains(&dst)) {
                out.push(stmt);
                continue;
            }

            let span = stmt.span;
            // `drop(h)` on a `Heap` releases the payload the handle points
            // at: a release of some other type than the local's own goes
            // through its value, so with `h` in memory it needs the load.
            // Released as its own type, the slot is what's released.
            if let MirStmtKind::ReleaseSlot { addr, ty, .. } = &mut stmt.kind {
                if load_on_read.contains(addr) && *ty != ty_of(*addr) {
                    let tmp = new_temp(&ty_of(*addr), *addr, &mut fresh);
                    out.push(MirStmt::new(
                        MirStmtKind::Assign { dst: tmp, rvalue: MirRValue::Deref(MirOperand::Local(*addr)) },
                        span,
                    ));
                    *addr = tmp;
                }
            }

            // Reads first, so a statement that both reads and writes the same
            // local loads the old value before storing the new one.
            uses::visit_stmt_use_locals_mut(&mut stmt, &mut |id, kind| {
                if kind == UseKind::AddressOf || !load_on_read.contains(id) {
                    return;
                }
                let ty = ty_of(*id);
                let tmp = new_temp(&ty, *id, &mut fresh);
                out.push(MirStmt::new(
                    MirStmtKind::Assign {
                        dst: tmp,
                        rvalue: MirRValue::Deref(MirOperand::Local(*id)),
                    },
                    span,
                ));
                *id = tmp;
            });

            // Then the write, redirected into a temp the store reads back.
            match uses::stmt_def(&stmt) {
                Some(dst) if rewritable.contains(&dst) => {
                    let ty = ty_of(dst);
                    let tmp = new_temp(&ty, dst, &mut fresh);
                    let reads_old = uses::stmt_reads(&stmt, dst);
                    redirect_def(&mut stmt, tmp);
                    out.push(stmt);
                    // An aggregate written whole is a new value in its slot:
                    // the release pass then gives back the one it held, which
                    // a closure borrowing the slot knows nothing about
                    // (`c = mk(2)` after `let f = || c.label.len()` leaked the
                    // first `c`, #1839). Not when the new value is built from
                    // the old one, which the zeroing would wipe.
                    // Only a variable this frame owns: a `with` binding or a
                    // closure's capture names storage somewhere else, and
                    // lowering already gives back what a write over it
                    // replaces.
                    if taken.owned.contains(&dst) && ty.passed_by_address() && !reads_old {
                        out.push(MirStmt::new(MirStmtKind::ZeroAggregate { local: dst }, span));
                    }
                    out.push(MirStmt::new(
                        MirStmtKind::Store {
                            addr: dst,
                            offset: 0,
                            value: MirOperand::Local(tmp),
                            // The slot is a word, but a narrower scalar has to
                            // be stored at its own width or the load reads
                            // bytes the store never wrote — an f32 stored as a
                            // promoted f64 reads back as noise.
                            store_size: rask_layout::size_of(&ty, target),
                            field: None,
                        },
                        span,
                    ));
                }
                _ => out.push(stmt),
            }
        }

        block.statements = out;

        // A terminator reads its operand from the block it ends, so its loads
        // go at the end of that block's statements.
        let mut loads: Vec<MirStmt> = Vec::new();
        let span = block.terminator.span;
        uses::visit_terminator_use_locals_mut(&mut block.terminator, &mut |id, kind| {
            if kind == UseKind::AddressOf || !load_on_read.contains(id) {
                return;
            }
            let ty = ty_of(*id);
            let tmp = new_temp(&ty, *id, &mut fresh);
            loads.push(MirStmt::new(
                MirStmtKind::Assign {
                    dst: tmp,
                    rvalue: MirRValue::Deref(MirOperand::Local(*id)),
                },
                span,
            ));
            *id = tmp;
        });
        block.statements.extend(loads);
    }

    func.locals.extend(fresh);
    taken
}

/// Point a statement's write at a different local.
///
/// The destination positions are the ones `uses::stmt_def` reports, kept in
/// step with it by construction — both match on the same statement kinds.
fn redirect_def(stmt: &mut MirStmt, to: LocalId) {
    match &mut stmt.kind {
        MirStmtKind::Assign { dst, .. }
        | MirStmtKind::Phi { dst, .. }
        | MirStmtKind::ClosureCreate { dst, .. }
        | MirStmtKind::LoadCapture { dst, .. }
        | MirStmtKind::BindPlace { dst, .. }
        | MirStmtKind::ResourceRegister { dst, .. }
        | MirStmtKind::GlobalRef { dst, .. }
        | MirStmtKind::InterfaceBox { dst, .. }
        | MirStmtKind::InterfaceLend { dst, .. } => *dst = to,
        MirStmtKind::Call { dst: Some(d), .. }
        | MirStmtKind::ClosureCall { dst: Some(d), .. }
        | MirStmtKind::InterfaceCall { dst: Some(d), .. } => *d = to,
        _ => {}
    }
}
