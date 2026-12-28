// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Removes the functions inlining left without a caller.
//!
//! Inlining splices a body into every call site and leaves the callee in
//! place, so a function called once (IN3) outlives its last call. It still
//! counts for every whole-program question a later pass asks, and the closures
//! it builds call the same shared bodies the live code does: a dead caller
//! that kept its `Vec` item could make a live adapter take it too, and free
//! one block twice.
//!
//! Liveness starts from two kinds of root. One is what the caller says runs
//! from outside the program's own calls (`PassContext::outside_roots`). The
//! other is every function that wasn't made for a call: not a
//! monomorphized instance and named by no body before inlining. Lowering made it for something else (a const's init
//! thunk, drop glue codegen calls by name), and neither inlining nor a chain
//! lowering fused can have been what orphaned it.

use std::collections::HashSet;

use crate::{FuncId, MirFunction, MirRValue, MirStmtKind};

/// Every function `f` names: calls, addresses taken, closures and ensure hooks
/// built. A boxed interface's methods are roots of their own (the vtable is
/// built from monomorphization's table, not from the box).
pub(crate) fn named_by(f: &MirFunction) -> impl Iterator<Item = FuncId> + '_ {
    f.blocks.iter().flat_map(|b| &b.statements).filter_map(|stmt| match &stmt.kind {
        MirStmtKind::Call { func, .. } => func.func_id(),
        MirStmtKind::Assign { rvalue: MirRValue::FuncAddr(callee), .. } => callee.func(),
        MirStmtKind::ClosureCreate { func, .. } => Some(*func),
        MirStmtKind::EnsureHookRegister { thunk, .. } => Some(*thunk),
        _ => None,
    })
}

/// Every function any function in `fns` names.
pub(crate) fn named_anywhere(fns: &[MirFunction]) -> HashSet<FuncId> {
    fns.iter().flat_map(named_by).collect()
}

/// Drop every function no root reaches. `made_for_calls` is the
/// monomorphized instances and `named_anywhere` taken before inlining.
pub(crate) fn remove_dead_functions(
    fns: &mut Vec<MirFunction>,
    made_for_calls: &HashSet<FuncId>,
    outside_roots: &HashSet<FuncId>,
) {
    let mut live: HashSet<FuncId> = HashSet::new();
    let mut queue: Vec<FuncId> = fns
        .iter()
        .filter(|f| f.is_extern_c || !made_for_calls.contains(&f.id) || outside_roots.contains(&f.id))
        .map(|f| f.id)
        .collect();
    let by_id: std::collections::HashMap<FuncId, &MirFunction> = fns.iter().map(|f| (f.id, f)).collect();
    while let Some(id) = queue.pop() {
        if !live.insert(id) {
            continue;
        }
        if let Some(f) = by_id.get(&id) {
            queue.extend(named_by(f));
        }
    }
    fns.retain(|f| live.contains(&f.id));
}
