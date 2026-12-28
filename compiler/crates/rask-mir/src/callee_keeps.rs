// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! What a callee keeps of what it is handed.
//!
//! The free pass asks this at every call: an argument the callee keeps is
//! handed over, one it doesn't is only lent, and the caller still frees it.
//! A parameter's declared mode answers most of it. These read the bodies for
//! the rest: a `for` body that keeps its item, a closure call whose target
//! keeps an argument, a borrowed aggregate the callee copies before storing.

use std::collections::{HashMap, HashSet};
use rask_ast::ty::ParamMode;

use crate::closure_reach::ClosureReach;
use crate::closure_targets::ClosureTargets;
use crate::{
    FuncId,
    BlockId, FunctionRef, LocalId, MirFunction, MirOperand, MirRValue, MirStmt,
    MirStmtKind, MirTerminatorKind, MirType,
};

/// Give each `for` body over a sequence the item mode its body calls for:
/// Take where it keeps the item, so the sequence hands the item over instead of
/// releasing it after the call (type.sequence/SEQ47).
///
/// Ownership can't say this. It tracks bindings by name, so a body-local
/// that shadows the item read as the item, and `return x`, `keep = x` or a
/// field store keep a value without passing through a consume. Reading the
/// body lowering made sees every one.
///
/// Grows to a fixed point: a body may keep its item by handing it to a call
/// through a closure that reaches another loop body.
pub(crate) fn settle_loop_item_modes(fns: &mut [MirFunction], vtables: &crate::vtable_layout::VtableBodies) {
    let targets = crate::closure_targets::ClosureTargets::build(fns);
    let reach = ClosureReach::build(fns, vtables);
    let index: HashMap<FuncId, usize> = fns.iter().enumerate().map(|(i, f)| (f.id, i)).collect();
    // Loop bodies a yield call nobody can place may reach. That call lends
    // its item and frees it once the body returns, so a body behind it can't
    // take the item: one that keeps it keeps a copy instead. A closure item looks like a
    // sequence's yield to the reach analysis, so `map(keep_i).to_vec()` had
    // `to_vec`'s body take each closure while `map` freed it. Only a closure
    // item: that copy exists for closures alone, and a `Vec` item a body keeps
    // without taking would be pushed as-is while the caller frees it.
    let item_is_closure = |f: &MirFunction| {
        f.params.get(1).is_some_and(|p| matches!(f.local_ty(p.id), Some(crate::MirType::FuncPtr(_))))
    };
    let mut lent_to = vec![false; fns.len()];
    for f in fns.iter() {
        for stmt in f.blocks.iter().flat_map(|b| b.statements.iter()) {
            let MirStmtKind::ClosureCall { closure, args, .. } = &stmt.kind else { continue };
            if args.len() != 1 || targets.known(f.id, *closure).is_some() {
                continue;
            }
            let bodies: Vec<usize> =
                reach.may_hold(f.id, *closure).into_iter().filter_map(|n| index.get(&n).copied()).collect();
            if !bodies.iter().all(|i| fns[*i].for_body.is_some_and(|b| b.item_mode_from_body)) {
                for i in bodies {
                    lent_to[i] |= item_is_closure(&fns[i]);
                }
            }
        }
    }
    loop {
        let kept = params_a_callee_keeps(fns);
        let mut keeps: HashSet<usize> = fns
            .iter()
            .enumerate()
            .filter(|(i, f)| f.for_body.is_some_and(|b| b.item_mode_from_body) && f.param_modes.get(1) == Some(&ParamMode::Borrow) && !lent_to[*i])
            .filter(|(_, f)| local_is_kept_by(f, f.params[1].id, &kept, &targets, &reach))
            .map(|(i, _)| i)
            .collect();
        // One yield call hands its item over or lends it, whichever body is
        // behind it, so every body one call may reach has to take the item if
        // any of them does. Two `for` loops over the same sequence share its
        // closure: the inner one kept its item and the outer one only read
        // its own, so the yield handed every item over and nobody freed the
        // outer loop's (#2009). A body taking an item it doesn't keep frees it.
        for f in fns.iter() {
            for stmt in f.blocks.iter().flat_map(|b| b.statements.iter()) {
                let MirStmtKind::ClosureCall { closure, args, .. } = &stmt.kind else { continue };
                if args.len() != 1 {
                    continue;
                }
                let bodies: Vec<usize> = match targets.known(f.id, *closure) {
                    Some(b) => b.iter().filter_map(|n| index.get(n).copied()).collect(),
                    None => reach.may_hold(f.id, *closure).into_iter().filter_map(|n| index.get(&n).copied()).collect(),
                };
                // Only a call every target of which is a loop body. A closure
                // taken out of a vector may reach every one-argument closure in
                // the program; reading that as a yield made the `for` bodies in
                // it take their items, and then the call itself looked like it
                // kept its argument, so `h(v)` left `v` to nobody.
                if bodies.is_empty() || !bodies.iter().all(|i| fns[*i].for_body.is_some_and(|b| b.item_mode_from_body)) {
                    continue;
                }
                let item_takers = |i: &usize| fns[*i].param_modes.get(1) == Some(&ParamMode::Take) || keeps.contains(i);
                if !bodies.iter().any(item_takers) {
                    continue;
                }
                let lenders: Vec<usize> = bodies
                    .iter()
                    .copied()
                    .filter(|i| fns[*i].for_body.is_some_and(|b| b.item_mode_from_body) && fns[*i].param_modes.get(1) == Some(&ParamMode::Borrow))
                    .collect();
                keeps.extend(lenders);
            }
        }
        if keeps.is_empty() {
            return;
        }
        for i in keeps {
            fns[i].param_modes[1] = ParamMode::Take;
        }
    }
}

/// Per function, which of its parameters it *keeps* rather than just reads:
/// the ones written `take`.
///
/// Borrow is the default (`mem.parameters/PM1`): `func first(v: Vec<i32>)`
/// reads the vector and the caller still owns it. A borrowed Copy value the
/// callee stores is a copy with references of its own
/// (`retains_what_it_hands_on`), a borrowed non-Copy one can't be
/// given away (PM6), and a `mutate` slot the callee moves out of comes back
/// refilled (PM7), the new value the caller's to release (#1885).
///
/// Every function says how it takes each parameter (`BlockBuilder::add_param`),
/// lowering's own as well, and a loop body's item once `settle_loop_item_modes`
/// has run. This was once worked out from every function's body, grown to a
/// fixed point, though a declared function's mode already said it (PM6).
pub(crate) fn params_a_callee_keeps(fns: &[MirFunction]) -> HashMap<FuncId, Vec<bool>> {
    fns.iter()
        .map(|f| {
            let kept = (0..f.params.len())
                .map(|i| f.param_modes.get(i) == Some(&ParamMode::Take))
                .collect();
            (f.id, kept)
        })
        .collect()
}

/// Does `func` hold on to the value in `param`: returned, stored, captured by
/// a closure that outlives the frame, or handed to a parameter written `take`?
///
/// Asked of the two values that arrive without a declared mode: what a task
/// block loads from its captures, and the item a `for` body over a sequence is
/// handed (`settle_loop_item_modes`). Both are code lowering made, so reading
/// it is reading the declaration.
fn local_is_kept_by(
    func: &MirFunction,
    param: LocalId,
    kept: &HashMap<FuncId, Vec<bool>>,
    targets: &ClosureTargets,
    reach: &ClosureReach,
) -> bool {
    // Follow the value through renames: lowering copies a parameter into a
    // local before doing anything with it often enough that reading only the
    // parameter's own id saw nothing.
    //
    // Not into a copy that took references of its own: that one is a new
    // value, and handing it on hands on its references, not the parameter.
    // `return p` on a Copy aggregate parameter returns such a copy (#1447).
    let owns_copy: HashSet<LocalId> = func
        .blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .filter_map(|st| match &st.kind {
            MirStmtKind::RcIncContents { local, for_hand_off: false } => Some(*local),
            _ => None,
        })
        .collect();
    // Which names hold the parameter at each point. A name stops holding it
    // where a whole new value is made in its slot: `mut x = first` then
    // `x = second`, with `x` reassigned in place because the rack records its
    // links, is `first` until the write and the frame's own value after it,
    // so `return x` hands back the new value and `first` is still the
    // caller's to free.
    let preds = crate::analysis::cfg::predecessors(func);
    let step = |names: &mut HashSet<LocalId>, stmt: &MirStmt| match &stmt.kind {
        MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(src)) }
            if names.contains(src) && !owns_copy.contains(dst) =>
        {
            names.insert(*dst);
        }
        MirStmtKind::Phi { dst, args } => {
            if args.iter().any(|(_, op)| matches!(op, MirOperand::Local(s) if names.contains(s))) {
                names.insert(*dst);
            }
        }
        MirStmtKind::ZeroAggregate { local } if *local != param => {
            names.remove(local);
        }
        // A parameter a closure captures by reference lives in a memory cell,
        // and the body reads it back with `x = *param`. That read is the
        // parameter's value until something new is written into the cell.
        // Missed, `for v in s { let g = || v.len(); if c { keep = v } }`
        // stored the item without the sequence knowing, so it freed it after
        // the call (#2008).
        MirStmtKind::Assign { dst, rvalue: MirRValue::Deref(MirOperand::Local(src)) }
            if *src == param && names.contains(&param) && func.local_ty(*dst) == func.local_ty(param) =>
        {
            names.insert(*dst);
        }
        MirStmtKind::Store { addr, offset: 0, .. } if *addr == param => {
            names.remove(&param);
        }
        _ => {}
    };
    let mut entry: HashMap<BlockId, HashSet<LocalId>> = HashMap::new();
    let mut exit: HashMap<BlockId, HashSet<LocalId>> = HashMap::new();
    loop {
        let mut changed = false;
        for (bi, block) in func.blocks.iter().enumerate() {
            let mut names: HashSet<LocalId> = if bi == 0 { HashSet::from([param]) } else { HashSet::new() };
            for p in preds.get(&block.id).into_iter().flatten() {
                if let Some(out) = exit.get(p) {
                    names.extend(out.iter().copied());
                }
            }
            if entry.get(&block.id) != Some(&names) {
                entry.insert(block.id, names.clone());
                changed = true;
            }
            for stmt in &block.statements {
                step(&mut names, stmt);
            }
            if exit.get(&block.id) != Some(&names) {
                exit.insert(block.id, names);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    for block in &func.blocks {
        let mut names = entry.get(&block.id).cloned().unwrap_or_default();
        for stmt in &block.statements {
            let holds = |op: &MirOperand| matches!(op, MirOperand::Local(id) if names.contains(id));
            match &stmt.kind {
                MirStmtKind::Call { func: fref, args, .. } => {
                    for (i, arg) in args.iter().enumerate() {
                        if holds(arg) && call_keeps_argument(fref, i, kept) {
                            return true;
                        }
                    }
                }
                MirStmtKind::ClosureCall { closure, args, .. } => {
                    for (i, arg) in args.iter().enumerate() {
                        if holds(arg)
                            && closure_call_keeps_argument(targets, reach, kept, func.id, *closure, i, args.len())
                        {
                            return true;
                        }
                    }
                }
                MirStmtKind::InterfaceCall { args, .. } => {
                    if args.iter().any(holds) {
                        return true;
                    }
                }
                MirStmtKind::Store { value, .. }
                | MirStmtKind::ArrayStore { value, .. }
                | MirStmtKind::InterfaceBox { value, .. } => {
                    if holds(value) {
                        return true;
                    }
                }
                // Carried in by value: the environment owns it now (CM2). A
                // lent capture is held for the caller (CM3), and one by
                // reference points at the frame's variable.
                MirStmtKind::ClosureCreate { captures, .. } => {
                    if captures.iter().any(|c| names.contains(&c.local_id) && !c.lent && !c.by_ref) {
                        return true;
                    }
                }
                _ => {}
            }
            step(&mut names, stmt);
        }
        match &block.terminator.kind {
            MirTerminatorKind::Return { value: Some(op) }
            | MirTerminatorKind::CleanupReturn { value: Some(op), .. } => {
                if matches!(op, MirOperand::Local(id) if names.contains(id)) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}


/// Does this call keep the argument at `index`?
///
/// A function this pass can see answers for itself. Anything else — a runtime
/// function, a stdlib method — falls back to the declared metadata, whose own
/// unmapped default leans to leaking rather than to a double free.
pub(crate) fn call_keeps_argument(
    fref: &FunctionRef,
    index: usize,
    kept: &HashMap<FuncId, Vec<bool>>,
) -> bool {
    if let Some(v) = fref.func_id().and_then(|id| kept.get(&id)) {
        return v.get(index).copied().unwrap_or(true);
    }
    fref.gives(index)
}

/// Does `closure(args)` in `func` keep the argument at `index`?
///
/// A closure call has no name to look up, but `ClosureTargets` says which
/// bodies it reaches, and each of those answers for itself. The call borrows
/// only when every one of them does. Argument `i` is the body's parameter
/// `i + 1`, after the environment.
///
/// Reading every closure call as a hand-over left the argument to nobody: the
/// caller stopped owing it and the body, which only borrows, never freed it
/// (#1468).
///
/// When `ClosureTargets` can't say which bodies — a closure loaded out of a
/// `Vec` — the call asks every body `ClosureReach` says it might hold, the way
/// an interface call asks every implementation. Answering "kept" there instead
/// leaked the argument (#1469).
pub(crate) fn closure_call_keeps_argument(
    targets: &ClosureTargets,
    reach: &ClosureReach,
    kept: &HashMap<FuncId, Vec<bool>>,
    func: FuncId,
    closure: LocalId,
    index: usize,
    arg_count: usize,
) -> bool {
    let body_keeps = |b: FuncId| kept.get(&b).and_then(|v| v.get(index + 1)).copied().unwrap_or(true);
    match targets.known(func, closure) {
        Some(bodies) => bodies.iter().any(|b| body_keeps(*b)),
        None => {
            // A body taking a different number of arguments can't be behind
            // it; one this pass has no MIR for could be anything.
            let fits = |b: &FuncId| kept.get(b).map_or(true, |v| v.len() == arg_count + 1);
            let bodies: Vec<FuncId> = reach.may_hold(func, closure).into_iter().filter(fits).collect();
            // Nothing at all could be behind it: nothing is known either.
            bodies.is_empty() || bodies.into_iter().any(body_keeps)
        }
    }
}

/// Whether `func` takes a reference of its own whenever it hands parameter
/// `i` to a keeper, leaving the caller's untouched.
///
/// True of a borrowed or `mutate` Copy aggregate that may hold strings: the
/// caller didn't give it up, so a callee that stores it stores a copy. The
/// free pass takes those references, and `params_a_callee_keeps` reads the
/// same answer as "not kept", so the caller goes on releasing its own.
pub(crate) fn retains_what_it_hands_on(func: &MirFunction, i: usize, copy_layouts: &crate::CopyLayouts) -> bool {
    let Some(p) = func.params.get(i) else { return false };
    let mode = func.param_modes.get(i);
    // A borrowed parameter that isn't Copy can only reach a keeper through a
    // generic body or a sequence's yield, where the checker lets a terminal
    // hand back the item it was lent (`find`). Either way the keeper gets a
    // copy, so the references are taken.
    matches!(mode, Some(ParamMode::Borrow | ParamMode::Mutate))
        && (aggregate_may_hold_string(&p.ty) || matches!(p.ty, MirType::InterfaceObject { .. }))
        && (copy_layouts.is_copy(&p.ty) || mode == Some(&ParamMode::Borrow))
}

/// Shapes that can hold a string somewhere inside them. The layouts that would
/// settle it live in codegen, so this only rules out what it can.
pub(crate) fn aggregate_may_hold_string(ty: &MirType) -> bool {
    match ty {
        MirType::Struct(_) | MirType::Enum(_) => true,
        MirType::Tuple(elems) => elems.iter().any(slot_is_releasable),
        MirType::Array { elem, .. } => slot_is_releasable(elem),
        MirType::Option(inner) => slot_is_releasable(inner),
        MirType::Result { ok, err } => slot_is_releasable(ok) || slot_is_releasable(err),
        // A union is tagged the same way, one member at a time: a
        // `usize or (Afail | Gen<Vec<i64>>)` dropped never freed the vector.
        MirType::Union(members) => members.iter().any(slot_is_releasable),
        _ => false,
    }
}

/// Is there something to give back in a slot of this type?
///
/// A `Heap<T>` slot is: storing a block in an aggregate moves it in
/// (mem.heap/HP4), so the aggregate gives it back, and a tuple of them had no
/// release emitted at all. A *bare* `Heap` local is not — that one is the
/// obligation itself and `drop` is what discharges it. Releasing it here as
/// well freed an `own` closure's captured block a second time.
fn slot_is_releasable(ty: &MirType) -> bool {
    *ty == MirType::Buffer
        || matches!(ty, MirType::Heap(_))
        // A closure or an interface object stored into an aggregate is handed
        // over, so the aggregate is its last owner (#1253).
        || matches!(ty, MirType::FuncPtr(_) | MirType::InterfaceObject { .. })
        || aggregate_may_hold_string(ty)
}
