// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Closure escape analysis: whether each closure's environment lives on the
//! stack or the heap.
//!
//! Entry point: `optimize_all_closures(fns)`, before inlining. Where a heap
//! environment is freed is the free pass's (`crate::frees`).
//!
//! Per function, using cross-function callee escape info:
//! 1. Identifies closure locals (destinations of ClosureCreate)
//! 2. Determines which closures escape — passed to unknown or escaping callees,
//!    stored to memory, or returned. Borrow-only callees (param doesn't escape)
//!    don't count as escaping → closure stays on the stack.
//! 3. Downgrades non-escaping closures to stack allocation (heap: false)
//! 4. Identifies transferred closures (escaping Call arg or Store, no local use)
//! 5. Inserts ClosureDrop before Return terminators for heap-allocated
//!    closures that aren't returned and weren't transferred

use std::collections::{HashMap, HashSet};

use crate::analysis::uses;
use crate::{FuncId, LocalId, MirFunction, MirOperand, MirStmt, MirStmtKind, MirTerminatorKind};

/// Decide, for every closure, whether it lives on the stack or the heap.
///
/// A call keeps a closure argument exactly when the callee declares that
/// parameter `take` (`declared_keeps`); a lent one stays in this frame, so the
/// closure can stay on its stack. A callee with no body here (a runtime call)
/// keeps it unless it's written down as using its callback up. A call through
/// an interface keeps it when the interface declares that parameter `take`.
pub fn optimize_all_closures(fns: &mut [MirFunction]) {
    let callee_escapes = declared_keeps(fns);
    let kept = KeptThroughCalls::build(fns);
    let heap_slots = captures_holding_heap_closures(fns);
    let lent = LentCells::build(fns, heap_slots);

    for func in fns.iter_mut() {
        decide_allocation(func, &callee_escapes, &kept, &lent);
    }
}

/// Where a closure stored in a variable passes to another frame that may
/// replace it, so every closure stored there has to be a heap one: the other
/// frame releases the one it replaces.
struct LentCells {
    /// (closure body, offset) of a captured variable the body assigns to or
    /// hands on (`captures_holding_heap_closures`).
    slots: HashSet<(FuncId, u32)>,
    /// (function, index) of each `mutate` parameter. `setit(mutate g)` lends
    /// `g` itself, and a body that assigns `g = || n` stores through it.
    mutate_params: HashSet<(FuncId, usize)>,
}

impl LentCells {
    fn build(fns: &[MirFunction], slots: HashSet<(FuncId, u32)>) -> Self {
        let mutate_params = fns
            .iter()
            .flat_map(|f| {
                f.param_modes
                    .iter()
                    .enumerate()
                    .filter(|(_, m)| **m == rask_ast::ty::ParamMode::Mutate)
                    .map(|(i, _)| (f.id, i))
            })
            .collect();
        LentCells { slots, mutate_params }
    }
}

/// The environment slots, as (closure body, offset), whose captured closure
/// variable has to hold heap closures: the body assigns a closure to it, or
/// hands the closure in it on.
///
/// Such a variable trades closures across two frames: the creating frame put
/// one in it, the body replaces it and the replaced one is released. So every
/// closure that lands in it is a heap one, the first included. Left on the
/// stack, the first one was freed by the body as if it had been allocated, or
/// pointed into the body's frame after it returned.
///
/// Handed on is the same trade the other way: `fs.push(g)` in a loop body
/// gives the vector a reference of its own to what `g` holds
/// (`retain_loads_handed_on`), and a stack closure has nothing to count with.
/// Any call counts, since which calls keep an argument isn't settled yet when
/// this is asked.
///
/// A body that hands the variable on to a body that does either counts too:
/// nested loops write the outer function's variable from the inner body, and
/// the outer body only passes the address along.
fn captures_holding_heap_closures(fns: &[MirFunction]) -> HashSet<(FuncId, u32)> {
    let mut out = HashSet::new();
    // (body, offset) the slot came in at, and (inner body, offset) it went to.
    let mut passed: Vec<((FuncId, u32), (FuncId, u32))> = Vec::new();
    for func in fns {
        let slots: HashMap<LocalId, u32> = func
            .blocks
            .iter()
            .flat_map(|b| b.statements.iter())
            .filter_map(|stmt| match &stmt.kind {
                MirStmtKind::LoadCapture { dst, offset, .. }
                    if matches!(func.local_ty(*dst), Some(crate::MirType::FuncPtr(_))) =>
                {
                    Some((*dst, *offset))
                }
                _ => None,
            })
            .collect();
        if slots.is_empty() {
            continue;
        }
        // Each slot's variable and the plain copies made of it.
        let mut holders: HashMap<LocalId, u32> = slots.clone();
        loop {
            let before = holders.len();
            for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
                if let MirStmtKind::Assign { dst, rvalue: crate::MirRValue::Use(MirOperand::Local(src)) } = &stmt.kind {
                    if let Some(offset) = holders.get(src).copied().filter(|_| !slots.contains_key(dst)) {
                        holders.entry(*dst).or_insert(offset);
                    }
                }
            }
            if holders.len() == before {
                break;
            }
        }
        // The address of one: handed to a call, the value may leave through
        // it. A loop body's `return f` takes the closure out of the frame's
        // variable through its address (`take_through_address`), and the
        // closure stayed on the stack of the frame it was handed out of.
        let addresses: HashMap<LocalId, u32> = func
            .blocks
            .iter()
            .flat_map(|b| b.statements.iter())
            .filter_map(|stmt| match &stmt.kind {
                MirStmtKind::Assign { dst, rvalue: crate::MirRValue::Ref(src) } => {
                    holders.get(src).map(|offset| (*dst, *offset))
                }
                _ => None,
            })
            .collect();
        let held = |op: &MirOperand| match op {
            MirOperand::Local(l) => holders.get(l).copied(),
            _ => None,
        };
        let held_or_address = |op: &MirOperand| match op {
            MirOperand::Local(l) => holders.get(l).or_else(|| addresses.get(l)).copied(),
            _ => None,
        };
        for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
            let handed: Vec<u32> = match &stmt.kind {
                MirStmtKind::Call { args, .. }
                | MirStmtKind::InterfaceCall { args, .. }
                | MirStmtKind::ClosureCall { args, .. } => args.iter().filter_map(held_or_address).collect(),
                MirStmtKind::Store { value, .. }
                | MirStmtKind::ArrayStore { value, .. }
                | MirStmtKind::InterfaceBox { value, .. } => held(value).into_iter().collect(),
                MirStmtKind::ClosureCreate { captures, .. } => captures
                    .iter()
                    .filter(|c| !c.by_ref)
                    .filter_map(|c| holders.get(&c.local_id).copied())
                    .collect(),
                _ => Vec::new(),
            };
            out.extend(handed.into_iter().map(|offset| (func.id, offset)));
            // `g = h` with both captured: `h`'s closure now sits in a variable
            // the body writes, so it has to be a heap one as well.
            if let MirStmtKind::Assign { dst, rvalue: crate::MirRValue::Use(op) } = &stmt.kind {
                if slots.contains_key(dst) {
                    out.extend(held(op).map(|offset| (func.id, offset)));
                }
            }
            if let MirStmtKind::ClosureCreate { func: body, captures, .. } = &stmt.kind {
                for c in captures.iter().filter(|c| c.by_ref) {
                    if let Some(offset) = slots.get(&c.local_id) {
                        passed.push(((func.id, *offset), (*body, c.offset)));
                    }
                }
            }
            if matches!(stmt.kind, MirStmtKind::LoadCapture { .. }) {
                continue;
            }
            if let Some(offset) = uses::stmt_def(stmt).and_then(|d| slots.get(&d)) {
                out.insert((func.id, *offset));
            }
        }
    }
    loop {
        let before = out.len();
        for (from, to) in &passed {
            if out.contains(to) {
                out.insert(from.clone());
            }
        }
        if out.len() == before {
            return out;
        }
    }
}

/// Which calls *through* a closure may keep a closure they are handed.
///
/// A yield lends its item, and a terminal that keeps one clones it (CV2),
/// which needs a block with a header. A closure literal yielded straight out of a sequence body —
///
/// ```text
/// func pair() -> Sequence<func(i64) -> i64> {
///     return |yield| { if !yield(|n| n + 5) { return } … }
/// }
/// pair().to_vec()
/// ```
///
/// — was given a stack environment, because a call through a closure never
/// counted as somewhere a closure could go. `to_vec` then retained a block with
/// no header and pushed a pointer into a frame that was about to be popped.
///
/// The bodies a call reaches say whether they keep the argument. A body
/// nobody can place might be one of the keepers, unless the program has no
/// closure body that keeps a closure parameter at all, which is nearly every
/// program: that is what keeps an ordinary `for x in seq` from allocating its
/// yield.
pub(crate) struct KeptThroughCalls {
    targets: crate::closure_targets::ClosureTargets,
    /// The plain walk, the one the free pass reads: a variable is only worth
    /// heap closures when the pass that releases them sees the same call
    /// targets.
    plain_targets: crate::closure_targets::ClosureTargets,
    routes: HashMap<FuncId, Vec<Route>>,
    any_keeper: bool,
}

impl KeptThroughCalls {
    pub(crate) fn build(fns: &[MirFunction]) -> Self {
        let targets = crate::closure_targets::ClosureTargets::build_following_returns(fns);
        let routes = build_param_routes(fns, &targets);
        let bodies: HashSet<FuncId> = fns
            .iter()
            .flat_map(|f| f.blocks.iter().flat_map(|b| b.statements.iter()))
            .filter_map(|stmt| match &stmt.kind {
                MirStmtKind::ClosureCreate { func, .. } => Some(*func),
                _ => None,
            })
            .collect();
        let any_keeper = fns.iter().filter(|f| bodies.contains(&f.id)).any(|f| {
            f.params.iter().enumerate().skip(1).any(|(i, p)| {
                matches!(p.ty, crate::MirType::FuncPtr(_))
                    && routes.get(&f.id).and_then(|r| r.get(i)) == Some(&Route::Away)
            })
        });
        Self {
            targets,
            plain_targets: crate::closure_targets::ClosureTargets::build(fns),
            routes,
            any_keeper,
        }
    }

    /// Might `closure(args)` in `func` hand argument `i` to a body's `mutate`
    /// parameter? Only bodies the call is known to reach count: through an
    /// unknown one, the caller's variable isn't taken as owning its closure,
    /// so nothing replaces it.
    fn lends_to_mutate(&self, func: FuncId, closure: LocalId, i: usize, lent: &LentCells) -> bool {
        self.plain_targets
            .known(func, closure)
            .is_some_and(|bodies| bodies.iter().any(|b| lent.mutate_params.contains(&(*b, i + 1))))
    }

    /// May `closure(args)` in `func` keep argument `i`?
    fn keeps(&self, func: FuncId, closure: LocalId, i: usize) -> bool {
        if !self.any_keeper {
            return false;
        }
        match self.targets.known(func, closure) {
            // Argument `i` is parameter `i + 1`, after the environment.
            Some(bodies) => bodies.iter().any(|b| {
                self.routes.get(b).and_then(|r| r.get(i + 1)).is_none_or(|r| *r == Route::Away)
            }),
            None => true,
        }
    }
}

/// A bodiless callee that is done with a closure it's handed before it
/// returns: one written down as using its callback up, or a runtime call
/// with no shape stated, which only reads what it's handed (#1555).
fn uses_up_callback(callee: &crate::FunctionRef) -> bool {
    callee.shape.map_or(callee.runtime, |s| s.effects().eager_callback)
}

/// Heap exactly when the closure outlives this frame.
///
/// This used to only downgrade. Lowering picks the initial answer from `own`,
/// so a scope-limited closure that escaped anyway — by being returned, which is
/// every sequence source and every adapter — kept a stack environment in a
/// frame that had already been popped. It read back whatever was left there:
/// the right answer in a small program, a wrong one or a segfault in a real
/// one (#1045).
fn decide_allocation(
    func: &mut MirFunction,
    callee_escapes: &HashMap<FuncId, Vec<bool>>,
    kept: &KeptThroughCalls,
    lent: &LentCells,
) {
    let created = created_closures(func);
    if created.is_empty() {
        return;
    }
    let escaping = find_escaping_closures(func, &created, callee_escapes, kept, lent);

    for block in &mut func.blocks {
        for stmt in &mut block.statements {
            if let MirStmtKind::ClosureCreate { dst, heap, .. } = &mut stmt.kind {
                *heap = escaping.contains(dst);
            }
        }
    }
}

/// The closure functions whose environment the frame stops being able to vouch
/// for — so their captures cannot be addresses into that frame.
///
/// Borrowing is what a scope-limited closure does (mem.closures/MC1), and it is
/// sound exactly while the frame the addresses point into is alive and the
/// compiler can see the closure's whole life inside it. Two things end that:
///
///   - the closure leaves by name — returned, stored through a pointer, put in
///     an array, boxed as an interface object, or captured by another closure that
///     leaves;
///   - the closure is handed to a call that *keeps* it. `fns.push(|x| …)` is
///     this one: the vector holds the closure, `fns[0]` reads it back out under
///     a name nothing connects to the create, and the frame's release for the
///     captured string had already run (#1160).
///
/// A call that only *calls* the closure is not either of those, and that
/// distinction is the whole point of asking the question this way rather than
/// off the heap flag. `upto(4).for_each(|x| { total = total + x })` puts its
/// environment on the heap because `for_each` holds the block for the duration
/// of the call — but it hands nothing on, so `total` stays a borrow and the
/// write lands in `main`'s variable. Copying there answered 0.
///
/// Keyed by the closure body, because the two flags that have to agree —
/// `by_ref` on the create and the access on each `LoadCapture` — live in two
/// separate `MirFunction`s that share nothing but the body. So a closure handed
/// on in one frame captures by value in all of them.
pub(crate) fn closures_handed_on(fns: &[MirFunction]) -> HashSet<FuncId> {
    let callee_escapes = declared_keeps(fns);
    let kept = KeptThroughCalls::build(fns);
    let routes = &kept.routes;
    let mut names = HashSet::new();

    for func in fns {
        let created = created_closures(func);
        if created.is_empty() {
            continue;
        }
        let aliases = closure_aliases_through_clones(func, &created);
        let leaving = leaves_the_frame(func, routes, &kept.targets);
        // Only a closure that actually borrows something has a borrow to
        // withdraw, so the map is built from those creates alone.
        let borrows: HashMap<LocalId, FuncId> = func
            .blocks
            .iter()
            .flat_map(|b| b.statements.iter())
            .filter_map(|stmt| match &stmt.kind {
                MirStmtKind::ClosureCreate { dst, func: body, captures, .. }
                    if captures.iter().any(|c| c.by_ref) =>
                {
                    Some((*dst, *body))
                }
                _ => None,
            })
            .collect();
        if borrows.is_empty() {
            continue;
        }
        let name_of = |id: LocalId| -> Vec<FuncId> {
            aliases
                .origins(&id)
                .iter()
                .filter_map(|origin| borrows.get(origin).copied())
                .collect()
        };

        for block in &func.blocks {
            for stmt in &block.statements {
                match &stmt.kind {
                    // A clone keeps nothing: it is another name for what
                    // its source points at, followed through the aliases.
                    MirStmtKind::Call { func: callee, .. } if callee.copies_closure() => {}
                    MirStmtKind::Call { dst, func: callee, args } => {
                        for (idx, arg) in args.iter().enumerate() {
                            let Some(id) = uses::operand_local(arg) else { continue };
                            // A callee nobody wrote down might keep it, and
                            // "might" has to mean "does": guessing borrow costs
                            // the buffer, guessing keep costs a copy.
                            let keeps = callee
                                .func_id()
                                .and_then(|id| callee_escapes.get(&id))
                                .and_then(|e| e.get(idx))
                                .copied()
                                .unwrap_or_else(|| {
                                    !uses_up_callback(callee)
                                });
                            // A callee that keeps it only inside what it hands
                            // back keeps it exactly as long as that result
                            // lives (mem.closures/SL4). `filter(pred)` returns
                            // an adapter holding `pred`; consumed by `count()`
                            // on the same line, the adapter dies in this frame
                            // and `pred` never left it, so its write to
                            // `total` has to land (#1279). Returned or stored,
                            // the adapter takes `pred` with it.
                            //
                            // A lent closure can go there too: SL4 lets the
                            // result hold what it borrowed. `s.map(|x| x + k)
                            // .map(…)` returned hands the first adapter, and
                            // the closure inside it, out of this frame though
                            // `map` only borrows `f`, so `k` can't stay an
                            // address into it.
                            let only_in_result = callee
                                .func_id()
                                .and_then(|id| routes.get(&id))
                                .and_then(|r| r.get(idx))
                                .is_some_and(|r| *r == Route::IntoResult);
                            let result_stays = dst.is_none_or(|d| !leaving.contains(&d));
                            let leaves = if only_in_result { !result_stays } else { keeps };
                            if leaves {
                                names.extend(name_of(id));
                            }
                        }
                    }
                    MirStmtKind::InterfaceCall { args, taken, .. } => {
                        for (arg, _) in args.iter().zip(taken).filter(|(_, t)| **t) {
                            if let Some(id) = uses::operand_local(arg) {
                                names.extend(name_of(id));
                            }
                        }
                    }
                    MirStmtKind::Store { value: MirOperand::Local(id), .. }
                    | MirStmtKind::ArrayStore { value: MirOperand::Local(id), .. }
                    | MirStmtKind::InterfaceBox { value: MirOperand::Local(id), .. } => {
                        names.extend(name_of(*id));
                    }
                    // Kept by a body a call through a closure reaches: it
                    // outlives the frame, so it can't point into it.
                    MirStmtKind::ClosureCall { closure, args, .. } => {
                        for (i, arg) in args.iter().enumerate() {
                            let Some(id) = uses::operand_local(arg) else { continue };
                            if kept.keeps(func.id, *closure, i) {
                                names.extend(name_of(id));
                            }
                        }
                    }
                    // An environment that goes with an escaping closure is as
                    // gone as the closure is.
                    MirStmtKind::ClosureCreate { captures, heap: true, .. } => {
                        for cap in captures {
                            names.extend(name_of(cap.local_id));
                        }
                    }
                    _ => {}
                }
            }
            match &block.terminator.kind {
                MirTerminatorKind::Return { value: Some(MirOperand::Local(id)) }
                | MirTerminatorKind::CleanupReturn { value: Some(MirOperand::Local(id)), .. } => {
                    names.extend(name_of(*id));
                }
                _ => {}
            }
        }
    }

    names
}

/// Where a parameter can go once the callee has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Route {
    /// Nowhere: the callee is done with it when it returns.
    Stays,
    /// Only into the value the callee returns — captured by a closure it hands
    /// back, or handed back itself. It lives as long as the caller keeps that
    /// result (mem.closures/SL4).
    IntoResult,
    /// Somewhere the caller can't follow: stored, boxed, or given to a callee
    /// that keeps it.
    Away,
}

/// `Route` for every parameter of every function, as a fixed point — a
/// parameter handed to another function goes wherever that one sends it,
/// called by name or through a closure (`targets`).
fn build_param_routes(
    fns: &[MirFunction],
    targets: &crate::closure_targets::ClosureTargets,
) -> HashMap<FuncId, Vec<Route>> {
    let mut routes: HashMap<FuncId, Vec<Route>> = fns
        .iter()
        .map(|f| (f.id, vec![Route::Stays; f.params.len()]))
        .collect();
    // Routes only rise, so this settles.
    loop {
        let mut changed = false;
        for func in fns {
            let (into_result, away) = frame_routes(func, &routes, targets);
            for (i, p) in func.params.iter().enumerate() {
                let r = if away.contains(&p.id) {
                    Route::Away
                } else if into_result.contains(&p.id) {
                    Route::IntoResult
                } else {
                    Route::Stays
                };
                let Some(slot) = routes.get_mut(&func.id).and_then(|r| r.get_mut(i)) else {
                    continue;
                };
                if r > *slot {
                    *slot = r;
                    changed = true;
                }
            }
        }
        if !changed {
            return routes;
        }
    }
}

/// The locals in `func` whose value may outlive it: returned, stored, or
/// handed on to something that keeps it.
fn leaves_the_frame(
    func: &MirFunction,
    routes: &HashMap<FuncId, Vec<Route>>,
    targets: &crate::closure_targets::ClosureTargets,
) -> HashSet<LocalId> {
    let (into_result, away) = frame_routes(func, routes, targets);
    into_result.union(&away).copied().collect()
}

/// Which locals of `func` reach its return value, and which go somewhere else
/// that outlives the call.
///
/// Walked backwards from where values leave: whatever is copied into, captured
/// by, or handed to a callee alongside a leaving value leaves with it. A
/// callee's `IntoResult` parameter leaves exactly the way the call's own result
/// does, which is the part a plain "does it escape" can't say.
fn frame_routes(
    func: &MirFunction,
    routes: &HashMap<FuncId, Vec<Route>>,
    targets: &crate::closure_targets::ClosureTargets,
) -> (HashSet<LocalId>, HashSet<LocalId>) {
    let mut into_result: HashSet<LocalId> = HashSet::new();
    let mut away: HashSet<LocalId> = HashSet::new();
    for block in &func.blocks {
        match &block.terminator.kind {
            MirTerminatorKind::Return { value: Some(MirOperand::Local(id)) }
            | MirTerminatorKind::CleanupReturn { value: Some(MirOperand::Local(id)), .. } => {
                into_result.insert(*id);
            }
            _ => {}
        }
    }
    // `src` leaves wherever `dst` does.
    fn follow(
        into_result: &mut HashSet<LocalId>,
        away: &mut HashSet<LocalId>,
        dst: LocalId,
        src: LocalId,
    ) -> bool {
        let mut grew = false;
        if into_result.contains(&dst) {
            grew |= into_result.insert(src);
        }
        if away.contains(&dst) {
            grew |= away.insert(src);
        }
        grew
    }
    let mut changed = true;
    while changed {
        changed = false;
        for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
            match &stmt.kind {
                MirStmtKind::Store { value: MirOperand::Local(id), .. }
                | MirStmtKind::ArrayStore { value: MirOperand::Local(id), .. }
                | MirStmtKind::InterfaceBox { value: MirOperand::Local(id), .. } => {
                    changed |= away.insert(*id);
                }
                MirStmtKind::Assign { dst, rvalue: crate::MirRValue::Use(MirOperand::Local(src)) } => {
                    changed |= follow(&mut into_result, &mut away, *dst, *src);
                }
                MirStmtKind::ClosureCreate { dst, captures, .. } => {
                    for cap in captures {
                        changed |= follow(&mut into_result, &mut away, *dst, cap.local_id);
                    }
                }
                MirStmtKind::Call { dst, func: callee, args } => {
                    for (i, arg) in args.iter().enumerate() {
                        let Some(id) = uses::operand_local(arg) else { continue };
                        let route = match callee.func_id().and_then(|id| routes.get(&id)) {
                            Some(r) => r.get(i).copied().unwrap_or(Route::Away),
                            None if uses_up_callback(callee) => {
                                Route::Stays
                            }
                            None => Route::Away,
                        };
                        match (route, dst) {
                            (Route::Stays, _) => {}
                            (Route::Away, _) => changed |= away.insert(id),
                            (Route::IntoResult, Some(d)) => {
                                changed |= follow(&mut into_result, &mut away, *d, id);
                            }
                            (Route::IntoResult, None) => {}
                        }
                    }
                }
                // Through a closure, argument `i` goes wherever parameter
                // `i + 1` of each body it reaches sends it, after the
                // environment. `let s = set_to; s(mutate g, h)` keeps `h` the
                // way `set_to(mutate g, h)` does; read as staying, the caller
                // built `h` on its stack and the frame that took it freed it.
                // A call nobody can place is left as staying, the same answer
                // `KeptThroughCalls::keeps` gives when no body keeps a closure.
                MirStmtKind::ClosureCall { dst, closure, args, .. } => {
                    let Some(bodies) = targets.known(func.id, *closure) else { continue };
                    for (i, arg) in args.iter().enumerate() {
                        let Some(id) = uses::operand_local(arg) else { continue };
                        let route = bodies
                            .iter()
                            .map(|b| routes.get(b).map_or(Route::Away, |r| r.get(i + 1).copied().unwrap_or(Route::Away)))
                            .max()
                            .unwrap_or(Route::Stays);
                        match (route, dst) {
                            (Route::Stays, _) => {}
                            (Route::Away, _) => changed |= away.insert(id),
                            (Route::IntoResult, Some(d)) => {
                                changed |= follow(&mut into_result, &mut away, *d, id);
                            }
                            (Route::IntoResult, None) => {}
                        }
                    }
                }
                _ => {}
            }
        }
    }
    (into_result, away)
}

/// A closure a heap environment points at goes where that environment goes.
///
/// `|x| f(x)` over a borrowed `f` points at the caller's closure (CM3), and the
/// caller's literal in `v.filter(|x| x > 1)` lives as long as the sequence
/// (SL4). Pointing works while the result stays in the frame that made the
/// literal. Returned, the frame freed the literal on its way out and the
/// sequence called into the freed block. So a heap environment owns its own:
/// a closure this frame made and reads nowhere else is carried in, anything
/// else (a parameter, a closure read again, one made on the stack or in a
/// loop that builds the environment more than once) is copied for it. The
/// copy points where the original points, so it keeps the same limit (CV2).
/// No `.clone()` was written, so the copy runs no clone the program wrote
/// (`rask_closure_copy`): a carried `Wrap` whose `clone` empties the copy
/// would otherwise change what the closure computes.
///
/// An environment with its own clone function (#2531) had that function
/// written at lowering, when these slots were only lent and needed nothing.
/// Owned now, a copy of the environment must take its own reference to each,
/// and with a clone function the runtime walks no slot itself. So this
/// returns each slot it made owned on such a closure, `(clone function,
/// offset, type)`, for the caller to add the reference to that function.
pub(crate) fn carry_closures_heap_environments_point_at(func: &mut MirFunction) -> Vec<(crate::FuncId, u32, crate::MirType)> {
    let is_closure = |func: &MirFunction, l: LocalId| matches!(func.local_ty(l), Some(crate::MirType::FuncPtr(_)));
    let mut sites: Vec<(usize, usize, usize)> = Vec::new();
    for (bi, block) in func.blocks.iter().enumerate() {
        for (si, stmt) in block.statements.iter().enumerate() {
            if let MirStmtKind::ClosureCreate { heap: true, captures, .. } = &stmt.kind {
                for (ci, c) in captures.iter().enumerate() {
                    if c.lent && !c.by_ref && is_closure(func, c.local_id) {
                        sites.push((bi, si, ci));
                    }
                }
            }
        }
    }
    let mut now_owned = Vec::new();
    if sites.is_empty() {
        return now_owned;
    }

    // Closures this frame made on the heap, and every name each goes by.
    let made: HashMap<LocalId, bool> = func
        .blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .filter_map(|s| match &s.kind {
            MirStmtKind::ClosureCreate { dst, heap: true, .. } => Some((*dst, true)),
            _ => None,
        })
        .collect();
    let aliases = closure_aliases(func, &made);
    let names_of = |o: LocalId| -> HashSet<LocalId> {
        let mut names: HashSet<LocalId> =
            func.locals.iter().map(|l| l.id).filter(|l| aliases.origins(l) == [o]).collect();
        names.insert(o);
        names
    };
    let in_loop = |bi: usize| {
        let here = func.blocks[bi].id;
        crate::analysis::cfg::successors(&func.blocks[bi].terminator)
            .into_iter()
            .any(|s| crate::analysis::cfg::reachable_from(func, s).contains(&here))
    };
    // A read other than renaming it, arming or disarming its unwind slot,
    // freeing it, or the capture at `at`.
    let read_elsewhere = |names: &HashSet<LocalId>, at: (usize, usize)| {
        func.blocks.iter().enumerate().any(|(bi, b)| {
            b.statements.iter().enumerate().any(|(si, s)| {
                if (bi, si) == at {
                    return false;
                }
                match &s.kind {
                    MirStmtKind::Assign { rvalue: crate::MirRValue::Use(MirOperand::Local(_)), .. }
                    | MirStmtKind::Phi { .. }
                    | MirStmtKind::UnwindArm { .. }
                    | MirStmtKind::UnwindDisarm { .. }
                    | MirStmtKind::ClosureDrop { .. } => false,
                    _ => names.iter().any(|n| uses::stmt_reads(s, *n)),
                }
            }) || names.iter().any(|n| uses::terminator_reads(&b.terminator, *n))
        })
    };

    let carry: Vec<bool> = sites
        .iter()
        .map(|&(bi, si, ci)| {
            let MirStmtKind::ClosureCreate { captures, .. } = &func.blocks[bi].statements[si].kind else {
                return false;
            };
            let [origin] = aliases.origins(&captures[ci].local_id) else { return false };
            let captured_once = sites
                .iter()
                .filter(|&&(b, s, c)| match &func.blocks[b].statements[s].kind {
                    MirStmtKind::ClosureCreate { captures, .. } => aliases.origins(&captures[c].local_id).contains(origin),
                    _ => false,
                })
                .count()
                == 1;
            captured_once && !in_loop(bi) && !read_elsewhere(&names_of(*origin), (bi, si))
        })
        .collect();

    let mut next = func.locals.iter().chain(func.params.iter()).map(|l| l.id.0).max().map_or(0, |m| m + 1);
    // Inserting a clone shifts the statements after it, so go back to front.
    for (&(bi, si, ci), carried) in sites.iter().zip(carry).rev() {
        let MirStmtKind::ClosureCreate { captures, .. } = &func.blocks[bi].statements[si].kind else { continue };
        let of = captures[ci].local_id;
        let ty = func.local_ty(of).cloned().unwrap_or(crate::MirType::Ptr);
        let keep = if carried {
            of
        } else {
            let copy = LocalId(next);
            next += 1;
            func.locals.push(crate::MirLocal { id: copy, name: None, ty: ty.clone(), is_param: false });
            func.blocks[bi].statements.insert(
                si,
                MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(copy),
                    func: crate::FunctionRef::copying("rask_closure_copy"),
                    args: vec![MirOperand::Local(of)],
                }),
            );
            copy
        };
        let at = if carried { si } else { si + 1 };
        if let MirStmtKind::ClosureCreate { captures, clone, .. } = &mut func.blocks[bi].statements[at].kind {
            let cap = &mut captures[ci];
            cap.local_id = keep;
            cap.lent = false;
            cap.owns = Some(ty.clone());
            if let Some(f) = clone {
                now_owned.push((*f, cap.offset, ty));
            }
        }
    }
    now_owned
}

/// Gives each closure clone function the reference its environment's copy
/// needs to a slot that became owned after lowering (see
/// `carry_closures_heap_environments_point_at`). An inlined literal brings
/// the same clone function to several frames, so each slot is added once.
pub(crate) fn retain_slots_owned_after_lowering(
    fns: &mut [MirFunction],
    slots: Vec<(crate::FuncId, u32, crate::MirType)>,
) {
    let mut seen = HashSet::new();
    for (f, offset, ty) in slots {
        if !seen.insert((f, offset)) {
            continue;
        }
        let Some(func) = fns.iter_mut().find(|g| g.id == f) else { continue };
        let Some(copy) = func.params.first().map(|p| p.id) else { continue };
        let retain = MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: crate::runtime_ops::closure_retain_slot(),
            args: vec![
                MirOperand::Local(copy),
                MirOperand::Constant(crate::MirConst::Int(i64::from(offset))),
                crate::elem_strs::capture_slot(ty),
            ],
        });
        for block in &mut func.blocks {
            if matches!(block.terminator.kind, crate::MirTerminatorKind::Return { .. }) {
                block.statements.push(retain.clone());
            }
        }
    }
}

/// The `ClosureCreate` destinations in a function.
fn created_closures(func: &MirFunction) -> HashMap<LocalId, bool> {
    let mut found = HashMap::new();
    for block in &func.blocks {
        for stmt in &block.statements {
            if let MirStmtKind::ClosureCreate { dst, heap, .. } = &stmt.kind {
                found.insert(*dst, *heap);
            }
        }
    }
    found
}

/// Which parameters each function keeps, by MIR symbol: the ones it declares
/// `take`. A borrowed parameter can't keep a closure, because a closure value
/// moves (mem.closures/CV1): the checker refuses storing one that was only lent
/// (E0835, E0902, E0862), so a call never has to look inside its callee.
///
/// Keyed by symbol because closure calls and interface calls reach bodies by
/// symbol; each symbol is one declaration at one set of type arguments.
fn declared_keeps(fns: &[MirFunction]) -> HashMap<FuncId, Vec<bool>> {
    fns.iter()
        .map(|f| {
            let keeps = (0..f.params.len())
                .map(|i| f.param_modes.get(i).is_none_or(|m| *m == rask_ast::ty::ParamMode::Take))
                .collect();
            (f.id, keeps)
        })
        .collect()
}

/// Scan all blocks to find closure locals that escape.
///
/// A closure escapes if it appears in:
/// - A Return/CleanupReturn terminator as the return value
/// - A Call arg where the callee is unknown or the param escapes from the callee
/// - A Store statement as the stored value
///
/// A closure passed to a known callee whose corresponding parameter doesn't
/// escape is NOT escaping — the callee merely borrows it.
/// Every local that names a closure, mapped to the closure it names.
///
/// `ClosureCreate` writes one local, and the analyses below matched on exactly
/// that one. A closure bound to a name and used later reaches its use through a
/// copy — `let f = own || …` lowers to `_12 = closure(…)` then `_13 = _12`, and
/// `spawn(_13)` was invisible to the escape check. The closure was downgraded to
/// a stack allocation and `spawn` then freed a stack address: `free(): invalid
/// pointer` (#1008).
///
/// Copies are followed to a fixpoint, so a chain of them resolves to the one
/// `ClosureCreate` at the root.
fn find_escaping_closures(
    func: &MirFunction,
    closure_locals: &HashMap<LocalId, bool>,
    callee_escapes: &HashMap<FuncId, Vec<bool>>,
    kept: &KeptThroughCalls,
    lent: &LentCells,
) -> HashSet<LocalId> {
    // Lowering routinely copies the `ClosureCreate` result on before returning
    // it, so reading only the original destination missed the escape. Every
    // alias answers for the closure it came from, and the answer is recorded
    // against that closure — `decide_allocation` looks up the `ClosureCreate`
    // destination, which is the origin, never a copy of it.
    let aliases = closure_aliases(func, closure_locals);
    let mut escaping: HashSet<LocalId> = HashSet::new();
    let addr_of: HashMap<LocalId, LocalId> = func
        .blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .filter_map(|st| match &st.kind {
            MirStmtKind::Assign { dst, rvalue: crate::MirRValue::Ref(src) } => Some((*dst, *src)),
            _ => None,
        })
        .collect();

    for block in &func.blocks {
        for stmt in &block.statements {
            match &stmt.kind {
                // A clone reads its source and copies the environment into a
                // block of its own (mem.closures/CV2); the source stays here.
                MirStmtKind::Call { func: callee, .. } if callee.copies_closure() => {}
                MirStmtKind::Call { func: callee, args, .. } => {
                    for (arg_idx, arg) in args.iter().enumerate() {
                        if let Some(id) = uses::operand_local(arg) {
                            for &origin in aliases.origins(&id) {
                                // A bodiless runtime helper has no escape map
                                // to read, and "unaccounted for" has to mean
                                // "might keep it". The ones that demonstrably
                                // don't are written down instead.
                                let is_borrow = callee.func_id().and_then(|id| callee_escapes.get(&id))
                                    .and_then(|e| e.get(arg_idx))
                                    .map(|escapes| !escapes)
                                    .unwrap_or_else(|| {
                                        uses_up_callback(callee)
                                    });

                                if !is_borrow {
                                    escaping.insert(origin);
                                }
                            }
                            // The variable itself lent to a `mutate` parameter:
                            // the callee may replace what it holds.
                            if let Some(var) = addr_of.get(&id) {
                                if callee.func_id().is_some_and(|id| lent.mutate_params.contains(&(id, arg_idx))) {
                                    escaping.extend(aliases.origins(var).iter().copied());
                                }
                            }
                        }
                    }
                }
                MirStmtKind::ClosureCall { closure, args, .. } => {
                    for (i, arg) in args.iter().enumerate() {
                        let Some(id) = uses::operand_local(arg) else { continue };
                        if aliases.holds_closure(&id) && kept.keeps(func.id, *closure, i) {
                            escaping.extend(aliases.origins(&id).iter().copied());
                        }
                        // The variable lent to a body's `mutate` parameter, as
                        // with a call by name above (#2017).
                        if let Some(var) = addr_of.get(&id) {
                            if kept.lends_to_mutate(func.id, *closure, i, lent) {
                                escaping.extend(aliases.origins(var).iter().copied());
                            }
                        }
                    }
                }
                // The interface's `take` parameters keep their arguments.
                MirStmtKind::InterfaceCall { args, mutated, taken, .. } => {
                    for (i, arg) in args.iter().enumerate() {
                        let Some(id) = uses::operand_local(arg) else { continue };
                        if taken.get(i).copied().unwrap_or(false) {
                            escaping.extend(aliases.origins(&id).iter().copied());
                        }
                        // The variable lent to the method's `mutate` parameter,
                        // as with a call by name above.
                        if let Some(var) = addr_of.get(&id) {
                            if mutated.get(i).copied().unwrap_or(false) {
                                escaping.extend(aliases.origins(var).iter().copied());
                            }
                        }
                    }
                }
                // Three ways to put a closure somewhere the frame does not
                // control: through a pointer, into a fixed-size array, or
                // inside an interface box.
                MirStmtKind::Store { value: MirOperand::Local(id), .. }
                | MirStmtKind::ArrayStore { value: MirOperand::Local(id), .. }
                | MirStmtKind::InterfaceBox { value: MirOperand::Local(id), .. } => {
                    escaping.extend(aliases.origins(id).iter().copied());
                }
                // A captured variable belongs to the frame that made the
                // environment, so a closure assigned to it outlives this one.
                // `f = || v[2]` in a `for` body over a sequence is this: the
                // body is its own function, and the write only becomes a store
                // once `addr_taken` runs, after this decision. Left on the
                // stack, `f` pointed into the body's frame after it returned.
                // A local bound to storage where it sits (`BindPlace`: a
                // collection element, a `with` block's payload) is the same:
                // `with sh.write() as g { g = || v }` puts the closure in the box.
                MirStmtKind::LoadCapture { dst, .. } | MirStmtKind::BindPlace { dst, .. } => {
                    escaping.extend(aliases.origins(dst).iter().copied());
                }
                // The other side of the same trade: what this frame puts in a
                // variable a body it creates assigns closures to or hands on
                // (`captures_holding_heap_closures`).
                MirStmtKind::ClosureCreate { func: body, captures, .. } => {
                    for c in captures.iter().filter(|c| c.by_ref && lent.slots.contains(&(*body, c.offset))) {
                        escaping.extend(aliases.origins(&c.local_id).iter().copied());
                    }
                }
                _ => {}
            }
        }

        match &block.terminator.kind {
            MirTerminatorKind::Return { value: Some(MirOperand::Local(id)) }
            | MirTerminatorKind::CleanupReturn { value: Some(MirOperand::Local(id)), .. } => {
                escaping.extend(aliases.origins(id).iter().copied());
            }
            _ => {}
        }
    }

    // An escaping closure takes its captures with it, so a capture that is
    // itself a closure has to outlive the frame too.
    //
    // Without this the outer closure went to the heap and the one it wraps
    // stayed on the stack, so what came back pointed into a dead frame. An
    // adapter chain returned from a function is the shape that finds it —
    //
    //     func chained(v: Vec<i32>) -> Sequence<i32> {
    //         let src: Sequence<i32> = v.as_sequence()
    //         return src.filter(|x| x > 1)
    //     }
    //
    // — where `src` is a local nothing else escapes, and calling the result
    // segfaulted (#1051). One level works and always did, which is why it went
    // unnoticed: a closure built directly over a parameter has no inner
    // environment to leave behind.
    //
    // A fixpoint rather than one pass: chains nest arbitrarily deep, and each
    // adapter captures the one before it.
    let captured_closures: Vec<(LocalId, Vec<LocalId>)> = func
        .blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .filter_map(|stmt| match &stmt.kind {
            MirStmtKind::ClosureCreate { dst, captures, .. } => Some((
                *dst,
                captures.iter().map(|c| c.local_id).collect::<Vec<_>>(),
            )),
            _ => None,
        })
        .collect();

    loop {
        let mut grew = false;
        for (dst, captures) in &captured_closures {
            if !escaping.contains(dst) {
                continue;
            }
            for cap in captures {
                for &inner in aliases.origins(cap) {
                    grew |= escaping.insert(inner);
                }
            }
        }
        if !grew {
            break;
        }
    }

    escaping
}

/// Every local that holds one of this function's closures, mapped to the
/// `ClosureCreate` destinations it may have come from — itself, for an
/// original.
///
/// A set, not one origin: a `mut` name reassigned from one closure to another
/// holds either, depending on where you are. With one origin per local the
/// fixed point below never settled — each pass moved the name from the first
/// closure to the second and back, and `rask compile` spun forever on
///
/// ```text
/// mut f = || { dropped += 1 }
/// f = || { seen += 1 }
/// spawn { f() }
/// ```
///
/// (#1335). The analyses that read this are all "might": a closure a local
/// might hold escapes if the local does, so each answers for every origin.
pub(crate) struct ClosureAliases {
    map: HashMap<LocalId, Vec<LocalId>>,
}

impl ClosureAliases {
    /// The closures `id` may hold; empty when it holds none.
    pub(crate) fn origins(&self, id: &LocalId) -> &[LocalId] {
        self.map.get(id).map(|v| v.as_slice()).unwrap_or(&[])
    }

    pub(crate) fn holds_closure(&self, id: &LocalId) -> bool {
        !self.origins(id).is_empty()
    }
}

fn closure_aliases(
    func: &MirFunction,
    closure_locals: &HashMap<LocalId, bool>,
) -> ClosureAliases {
    aliases_of(func, closure_locals, false)
}

/// The same, with a clone counted as one more name for its source. A clone is
/// a block of its own, so the drop pass mustn't read it that way, but it
/// points wherever the source points (mem.closures/CV2): when the clone
/// leaves the frame, what the source borrows has to be carried instead.
fn closure_aliases_through_clones(
    func: &MirFunction,
    closure_locals: &HashMap<LocalId, bool>,
) -> ClosureAliases {
    aliases_of(func, closure_locals, true)
}

fn aliases_of(
    func: &MirFunction,
    closure_locals: &HashMap<LocalId, bool>,
    through_clones: bool,
) -> ClosureAliases {
    let mut map: HashMap<LocalId, Vec<LocalId>> =
        closure_locals.keys().map(|id| (*id, vec![*id])).collect();
    // Sets only grow, so this settles.
    let mut changed = true;
    while changed {
        changed = false;
        for block in &func.blocks {
            for stmt in &block.statements {
                // A phi is a copy from whichever edge came in. Once SSA has
                // run, `f = || …` in a loop is `f = phi [first, made_here]`,
                // and skipping it lost track of what `f` holds: the drop pass
                // freed the new closure at the end of the turn and the first
                // one at the return, and handed back the freed one.
                let (dst, srcs): (&LocalId, Vec<LocalId>) = match &stmt.kind {
                    MirStmtKind::Assign { dst, rvalue: crate::MirRValue::Use(MirOperand::Local(src)) } => {
                        (dst, vec![*src])
                    }
                    MirStmtKind::Phi { dst, args } => (
                        dst,
                        args.iter()
                            .filter_map(|(_, op)| match op {
                                MirOperand::Local(l) => Some(*l),
                                _ => None,
                            })
                            .collect(),
                    ),
                    MirStmtKind::Call { dst: Some(dst), func: callee, args }
                        if through_clones && callee.copies_closure() =>
                    {
                        (dst, args.iter().filter_map(uses::operand_local).collect())
                    }
                    _ => continue,
                };
                let from: Vec<LocalId> =
                    srcs.iter().filter_map(|s| map.get(s)).flatten().copied().collect();
                if from.is_empty() {
                    continue;
                }
                let into = map.entry(*dst).or_default();
                for origin in from {
                    if !into.contains(&origin) {
                        into.push(origin);
                        changed = true;
                    }
                }
            }
        }
    }
    ClosureAliases { map }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BlockId, MirBlock, MirConst, MirLocal, MirTerminator, MirType};
    use crate::operand::FunctionRef;
    use crate::MirTerminatorKind;

    fn run_closure_passes(fns: &mut Vec<MirFunction>) {
        optimize_all_closures(fns);
    }

    fn temp(id: u32, ty: MirType) -> MirLocal { MirLocal { id: LocalId(id), name: None, ty, is_param: false } }

    fn param(id: u32, ty: MirType) -> MirLocal { MirLocal { id: LocalId(id), name: None, ty, is_param: true } }

    fn block(id: u32, stmts: Vec<MirStmt>, term: MirTerminator) -> MirBlock {
        MirBlock { id: BlockId(id), statements: stmts, terminator: term }
    }

    fn ret(val: Option<MirOperand>) -> MirTerminator {
        MirTerminator::dummy(MirTerminatorKind::Return { value: val })
    }

    fn get_heap(func: &MirFunction) -> bool {
        func.blocks[0].statements.iter().find_map(|s| {
            if let MirStmtKind::ClosureCreate { heap, .. } = &s.kind { Some(*heap) } else { None }
        }).unwrap()
    }

    fn has_drop(func: &MirFunction) -> bool {
        func.blocks[0].statements.iter().any(|s| matches!(s.kind, MirStmtKind::ClosureDrop { .. }))
    }

    #[test]
    fn local_only_closure_gets_stack() {
        // Closure used only in ClosureCall → stack, no drop
        let func = MirFunction {
            id: crate::fid("f"),
            name: "f".to_string(),
            moving_locals: Default::default(),
            unwind_glue: None,
            declared_params: Default::default(),
            inlined_params: Default::default(),
            borrowed_captures: Default::default(),
            cleanup_copies: Default::default(),
            linear_locals: Default::default(),
            empty_values: Default::default(),
            part_variants: Default::default(),
            views: Default::default(),
            with_values: Default::default(),
            holds: Default::default(),
            lent_entries: Default::default(),
            loop_items: Default::default(),
            part_addrs: Default::default(),
            field_addrs: Default::default(),
            array_views: Default::default(),
            writable_views: Default::default(),
            parts: Default::default(),
            frees: Default::default(),
            hand_drops: Default::default(),
            dropped_parts: Default::default(),
            mixed_joins: Default::default(),
            chain_bindings: Default::default(),
            taking_temps: Default::default(),
            handle_temps: Default::default(),
            branch_results: Default::default(),
            held_joins: Default::default(),
            moving_parts: Default::default(),
            linear_writes: Default::default(),
            stored_places: Default::default(),
            field_debts: Default::default(),
            instance: None,
            made_for: None,
            scopes: Default::default(),
            local_scopes: Default::default(),
            box_scopes: Default::default(),
            field_moves: Default::default(),
            mut_joins: Default::default(),
            const_locals: Default::default(),
            copies_in: Default::default(),
            lent_wraps: Default::default(),
            borrowing_tasks: Default::default(),
            local_boxes: Default::default(),
            rack_locals: Default::default(),
            graph_locals: Default::default(),
            let_locals: Default::default(),
            task_bound: Default::default(),
            refused_boxes: Default::default(),
            source_name: None,
            carrying_tasks: Default::default(),
            try_exits: Default::default(),
            windows: Default::default(),
            lends_from: None,
            params: vec![],
            ret_ty: MirType::I64,
            locals: vec![temp(0, MirType::Ptr), temp(1, MirType::I64)].into(),
            blocks: vec![
                block(0, vec![
                    MirStmt::dummy(MirStmtKind::ClosureCreate {
                        dst: LocalId(0),
                        func: crate::fid("f__closure_0"),
                        captures: vec![],
                        heap: true,
                        task_bound: false,
                        clone: None,
                    }),
                    MirStmt::dummy(MirStmtKind::ClosureCall {
                        dst: Some(LocalId(1)),
                        closure: LocalId(0),
                        args: vec![],
                        modes: vec![rask_ast::ty::ParamMode::Borrow; 0],
                    }),
                ], ret(Some(MirOperand::Local(LocalId(1))))),
            ],
            entry_block: BlockId(0),
            is_extern_c: false,
            is_entry: false,
            span: rask_ast::Span::new(0, 0),
            inline_hint: false,
            param_modes: Vec::new(),
            item_mode_from_body: false,
            seq_body: None,
            returns_frame_pointer: false,
        };

        let mut fns = vec![func];
        run_closure_passes(&mut fns);
        let func = &fns[0];

        assert!(!get_heap(func), "non-escaping closure should be stack-allocated");
        assert!(!has_drop(func), "stack closure should not have drop");
    }

    #[test]
    fn returned_closure_stays_heap() {
        let mut fns = vec![MirFunction {
            id: crate::fid("make"),
            name: "make".to_string(),
            moving_locals: Default::default(),
            unwind_glue: None,
            declared_params: Default::default(),
            inlined_params: Default::default(),
            borrowed_captures: Default::default(),
            cleanup_copies: Default::default(),
            linear_locals: Default::default(),
            empty_values: Default::default(),
            part_variants: Default::default(),
            views: Default::default(),
            with_values: Default::default(),
            holds: Default::default(),
            lent_entries: Default::default(),
            loop_items: Default::default(),
            part_addrs: Default::default(),
            field_addrs: Default::default(),
            array_views: Default::default(),
            writable_views: Default::default(),
            parts: Default::default(),
            frees: Default::default(),
            hand_drops: Default::default(),
            dropped_parts: Default::default(),
            mixed_joins: Default::default(),
            chain_bindings: Default::default(),
            taking_temps: Default::default(),
            handle_temps: Default::default(),
            branch_results: Default::default(),
            held_joins: Default::default(),
            moving_parts: Default::default(),
            linear_writes: Default::default(),
            stored_places: Default::default(),
            field_debts: Default::default(),
            instance: None,
            made_for: None,
            scopes: Default::default(),
            local_scopes: Default::default(),
            box_scopes: Default::default(),
            field_moves: Default::default(),
            mut_joins: Default::default(),
            const_locals: Default::default(),
            copies_in: Default::default(),
            lent_wraps: Default::default(),
            borrowing_tasks: Default::default(),
            local_boxes: Default::default(),
            rack_locals: Default::default(),
            graph_locals: Default::default(),
            let_locals: Default::default(),
            task_bound: Default::default(),
            refused_boxes: Default::default(),
            source_name: None,
            carrying_tasks: Default::default(),
            try_exits: Default::default(),
            windows: Default::default(),
            lends_from: None,
            params: vec![],
            ret_ty: MirType::Ptr,
            locals: vec![temp(0, MirType::Ptr)].into(),
            blocks: vec![
                block(0, vec![
                    MirStmt::dummy(MirStmtKind::ClosureCreate {
                        dst: LocalId(0),
                        func: crate::fid("make__closure_0"),
                        captures: vec![],
                        heap: true,
                        task_bound: false,
                        clone: None,
                    }),
                ], ret(Some(MirOperand::Local(LocalId(0))))),
            ],
            entry_block: BlockId(0),
            is_extern_c: false,
            is_entry: false,
            span: rask_ast::Span::new(0, 0),
            inline_hint: false,
            param_modes: Vec::new(),
            item_mode_from_body: false,
            seq_body: None,
            returns_frame_pointer: false,
        }];

        run_closure_passes(&mut fns);

        assert!(get_heap(&fns[0]), "returned closure must stay heap");
        assert!(!has_drop(&fns[0]), "returned closure should not be dropped");
    }

    #[test]
    fn unknown_callee_assumes_transfer() {
        // Closure passed to a callee not in the fn set → heap, no drop
        let mut fns = vec![MirFunction {
            id: crate::fid("f"),
            name: "f".to_string(),
            moving_locals: Default::default(),
            unwind_glue: None,
            declared_params: Default::default(),
            inlined_params: Default::default(),
            borrowed_captures: Default::default(),
            cleanup_copies: Default::default(),
            linear_locals: Default::default(),
            empty_values: Default::default(),
            part_variants: Default::default(),
            views: Default::default(),
            with_values: Default::default(),
            holds: Default::default(),
            lent_entries: Default::default(),
            loop_items: Default::default(),
            part_addrs: Default::default(),
            field_addrs: Default::default(),
            array_views: Default::default(),
            writable_views: Default::default(),
            parts: Default::default(),
            frees: Default::default(),
            hand_drops: Default::default(),
            dropped_parts: Default::default(),
            mixed_joins: Default::default(),
            chain_bindings: Default::default(),
            taking_temps: Default::default(),
            handle_temps: Default::default(),
            branch_results: Default::default(),
            held_joins: Default::default(),
            moving_parts: Default::default(),
            linear_writes: Default::default(),
            stored_places: Default::default(),
            field_debts: Default::default(),
            instance: None,
            made_for: None,
            scopes: Default::default(),
            local_scopes: Default::default(),
            box_scopes: Default::default(),
            field_moves: Default::default(),
            mut_joins: Default::default(),
            const_locals: Default::default(),
            copies_in: Default::default(),
            lent_wraps: Default::default(),
            borrowing_tasks: Default::default(),
            local_boxes: Default::default(),
            rack_locals: Default::default(),
            graph_locals: Default::default(),
            let_locals: Default::default(),
            task_bound: Default::default(),
            refused_boxes: Default::default(),
            source_name: None,
            carrying_tasks: Default::default(),
            try_exits: Default::default(),
            windows: Default::default(),
            lends_from: None,
            params: vec![],
            ret_ty: MirType::Void,
            locals: vec![temp(0, MirType::Ptr)].into(),
            blocks: vec![
                block(0, vec![
                    MirStmt::dummy(MirStmtKind::ClosureCreate {
                        dst: LocalId(0),
                        func: crate::fid("f__closure_0"),
                        captures: vec![],
                        heap: true,
                        task_bound: false,
                        clone: None,
                    }),
                    MirStmt::dummy(MirStmtKind::Call {
                        dst: None,
                        func: FunctionRef::func(crate::fid("keep_it")),
                        args: vec![MirOperand::Local(LocalId(0))],
                    }),
                ], ret(None)),
            ],
            entry_block: BlockId(0),
            is_extern_c: false,
            is_entry: false,
            span: rask_ast::Span::new(0, 0),
            inline_hint: false,
            param_modes: Vec::new(),
            item_mode_from_body: false,
            seq_body: None,
            returns_frame_pointer: false,
        }];

        run_closure_passes(&mut fns);

        assert!(get_heap(&fns[0]), "closure to unknown callee must be heap");
        assert!(!has_drop(&fns[0]), "ownership transferred to unknown callee");
    }

    #[test]
    fn borrow_callee_gets_stack_and_no_drop() {
        // apply() declares its parameter borrowed, so the closure stays here.
        // Closure doesn't escape, gets stack-allocated. No drop needed.
        let apply_fn = MirFunction {
            id: crate::fid("apply"),
            name: "apply".to_string(),
            moving_locals: Default::default(),
            unwind_glue: None,
            declared_params: Default::default(),
            inlined_params: Default::default(),
            borrowed_captures: Default::default(),
            cleanup_copies: Default::default(),
            linear_locals: Default::default(),
            empty_values: Default::default(),
            part_variants: Default::default(),
            views: Default::default(),
            with_values: Default::default(),
            holds: Default::default(),
            lent_entries: Default::default(),
            loop_items: Default::default(),
            part_addrs: Default::default(),
            field_addrs: Default::default(),
            array_views: Default::default(),
            writable_views: Default::default(),
            parts: Default::default(),
            frees: Default::default(),
            hand_drops: Default::default(),
            dropped_parts: Default::default(),
            mixed_joins: Default::default(),
            chain_bindings: Default::default(),
            taking_temps: Default::default(),
            handle_temps: Default::default(),
            branch_results: Default::default(),
            held_joins: Default::default(),
            moving_parts: Default::default(),
            linear_writes: Default::default(),
            stored_places: Default::default(),
            field_debts: Default::default(),
            instance: None,
            made_for: None,
            scopes: Default::default(),
            local_scopes: Default::default(),
            box_scopes: Default::default(),
            field_moves: Default::default(),
            mut_joins: Default::default(),
            const_locals: Default::default(),
            copies_in: Default::default(),
            lent_wraps: Default::default(),
            borrowing_tasks: Default::default(),
            local_boxes: Default::default(),
            rack_locals: Default::default(),
            graph_locals: Default::default(),
            let_locals: Default::default(),
            task_bound: Default::default(),
            refused_boxes: Default::default(),
            source_name: None,
            carrying_tasks: Default::default(),
            try_exits: Default::default(),
            windows: Default::default(),
            lends_from: None,
            params: vec![param(0, MirType::Ptr)],
            ret_ty: MirType::I64,
            locals: vec![param(0, MirType::Ptr), temp(1, MirType::I64)].into(),
            blocks: vec![
                block(0, vec![
                    MirStmt::dummy(MirStmtKind::ClosureCall {
                        dst: Some(LocalId(1)),
                        closure: LocalId(0),
                        args: vec![],
                        modes: vec![rask_ast::ty::ParamMode::Borrow; 0],
                    }),
                ], ret(Some(MirOperand::Local(LocalId(1))))),
            ],
            entry_block: BlockId(0),
            is_extern_c: false,
            is_entry: false,
            span: rask_ast::Span::new(0, 0),
            inline_hint: false,
            param_modes: vec![rask_ast::ty::ParamMode::Borrow],
            item_mode_from_body: false,
            seq_body: None,
            returns_frame_pointer: false,
        };

        let caller_fn = MirFunction {
            id: crate::fid("main"),
            name: "main".to_string(),
            moving_locals: Default::default(),
            unwind_glue: None,
            declared_params: Default::default(),
            inlined_params: Default::default(),
            borrowed_captures: Default::default(),
            cleanup_copies: Default::default(),
            linear_locals: Default::default(),
            empty_values: Default::default(),
            part_variants: Default::default(),
            views: Default::default(),
            with_values: Default::default(),
            holds: Default::default(),
            lent_entries: Default::default(),
            loop_items: Default::default(),
            part_addrs: Default::default(),
            field_addrs: Default::default(),
            array_views: Default::default(),
            writable_views: Default::default(),
            parts: Default::default(),
            frees: Default::default(),
            hand_drops: Default::default(),
            dropped_parts: Default::default(),
            mixed_joins: Default::default(),
            chain_bindings: Default::default(),
            taking_temps: Default::default(),
            handle_temps: Default::default(),
            branch_results: Default::default(),
            held_joins: Default::default(),
            moving_parts: Default::default(),
            linear_writes: Default::default(),
            stored_places: Default::default(),
            field_debts: Default::default(),
            instance: None,
            made_for: None,
            scopes: Default::default(),
            local_scopes: Default::default(),
            box_scopes: Default::default(),
            field_moves: Default::default(),
            mut_joins: Default::default(),
            const_locals: Default::default(),
            copies_in: Default::default(),
            lent_wraps: Default::default(),
            borrowing_tasks: Default::default(),
            local_boxes: Default::default(),
            rack_locals: Default::default(),
            graph_locals: Default::default(),
            let_locals: Default::default(),
            task_bound: Default::default(),
            refused_boxes: Default::default(),
            source_name: None,
            carrying_tasks: Default::default(),
            try_exits: Default::default(),
            windows: Default::default(),
            lends_from: None,
            params: vec![],
            ret_ty: MirType::I64,
            locals: vec![temp(0, MirType::Ptr), temp(1, MirType::I64)].into(),
            blocks: vec![
                block(0, vec![
                    MirStmt::dummy(MirStmtKind::ClosureCreate {
                        dst: LocalId(0),
                        func: crate::fid("main__closure_0"),
                        captures: vec![],
                        heap: true,
                        task_bound: false,
                        clone: None,
                    }),
                    MirStmt::dummy(MirStmtKind::Call {
                        dst: Some(LocalId(1)),
                        func: FunctionRef::func(crate::fid("apply")),
                        args: vec![MirOperand::Local(LocalId(0))],
                    }),
                ], ret(Some(MirOperand::Local(LocalId(1))))),
            ],
            entry_block: BlockId(0),
            is_extern_c: false,
            is_entry: true,
            span: rask_ast::Span::new(0, 0),
            inline_hint: false,
            param_modes: Vec::new(),
            item_mode_from_body: false,
            seq_body: None,
            returns_frame_pointer: false,
        };

        let mut fns = vec![apply_fn, caller_fn];
        run_closure_passes(&mut fns);
        let main = fns.iter().find(|f| f.name == "main").unwrap();

        assert!(!get_heap(main), "closure to borrow-only callee should be stack");
        assert!(!has_drop(main), "stack closure needs no drop");
    }

    #[test]
    fn escaping_callee_gets_heap_and_no_drop() {
        // store_it() stores the param → escapes. Heap, ownership transferred, no drop.
        let store_fn = MirFunction {
            id: crate::fid("store_it"),
            name: "store_it".to_string(),
            moving_locals: Default::default(),
            unwind_glue: None,
            declared_params: Default::default(),
            inlined_params: Default::default(),
            borrowed_captures: Default::default(),
            cleanup_copies: Default::default(),
            linear_locals: Default::default(),
            empty_values: Default::default(),
            part_variants: Default::default(),
            views: Default::default(),
            with_values: Default::default(),
            holds: Default::default(),
            lent_entries: Default::default(),
            loop_items: Default::default(),
            part_addrs: Default::default(),
            field_addrs: Default::default(),
            array_views: Default::default(),
            writable_views: Default::default(),
            parts: Default::default(),
            frees: Default::default(),
            hand_drops: Default::default(),
            dropped_parts: Default::default(),
            mixed_joins: Default::default(),
            chain_bindings: Default::default(),
            taking_temps: Default::default(),
            handle_temps: Default::default(),
            branch_results: Default::default(),
            held_joins: Default::default(),
            moving_parts: Default::default(),
            linear_writes: Default::default(),
            stored_places: Default::default(),
            field_debts: Default::default(),
            instance: None,
            made_for: None,
            scopes: Default::default(),
            local_scopes: Default::default(),
            box_scopes: Default::default(),
            field_moves: Default::default(),
            mut_joins: Default::default(),
            const_locals: Default::default(),
            copies_in: Default::default(),
            lent_wraps: Default::default(),
            borrowing_tasks: Default::default(),
            local_boxes: Default::default(),
            rack_locals: Default::default(),
            graph_locals: Default::default(),
            let_locals: Default::default(),
            task_bound: Default::default(),
            refused_boxes: Default::default(),
            source_name: None,
            carrying_tasks: Default::default(),
            try_exits: Default::default(),
            windows: Default::default(),
            lends_from: None,
            params: vec![param(0, MirType::Ptr)],
            ret_ty: MirType::Void,
            locals: vec![param(0, MirType::Ptr), temp(1, MirType::Ptr)].into(),
            blocks: vec![
                block(0, vec![
                    MirStmt::dummy(MirStmtKind::Store {
                        addr: LocalId(1),
                        offset: 0,
                        value: MirOperand::Local(LocalId(0)),
                        store_size: 8,
                        field: None,
                    }),
                ], ret(None)),
            ],
            entry_block: BlockId(0),
            is_extern_c: false,
            is_entry: false,
            span: rask_ast::Span::new(0, 0),
            inline_hint: false,
            param_modes: Vec::new(),
            item_mode_from_body: false,
            seq_body: None,
            returns_frame_pointer: false,
        };

        let caller_fn = MirFunction {
            id: crate::fid("main"),
            name: "main".to_string(),
            moving_locals: Default::default(),
            unwind_glue: None,
            declared_params: Default::default(),
            inlined_params: Default::default(),
            borrowed_captures: Default::default(),
            cleanup_copies: Default::default(),
            linear_locals: Default::default(),
            empty_values: Default::default(),
            part_variants: Default::default(),
            views: Default::default(),
            with_values: Default::default(),
            holds: Default::default(),
            lent_entries: Default::default(),
            loop_items: Default::default(),
            part_addrs: Default::default(),
            field_addrs: Default::default(),
            array_views: Default::default(),
            writable_views: Default::default(),
            parts: Default::default(),
            frees: Default::default(),
            hand_drops: Default::default(),
            dropped_parts: Default::default(),
            mixed_joins: Default::default(),
            chain_bindings: Default::default(),
            taking_temps: Default::default(),
            handle_temps: Default::default(),
            branch_results: Default::default(),
            held_joins: Default::default(),
            moving_parts: Default::default(),
            linear_writes: Default::default(),
            stored_places: Default::default(),
            field_debts: Default::default(),
            instance: None,
            made_for: None,
            scopes: Default::default(),
            local_scopes: Default::default(),
            box_scopes: Default::default(),
            field_moves: Default::default(),
            mut_joins: Default::default(),
            const_locals: Default::default(),
            copies_in: Default::default(),
            lent_wraps: Default::default(),
            borrowing_tasks: Default::default(),
            local_boxes: Default::default(),
            rack_locals: Default::default(),
            graph_locals: Default::default(),
            let_locals: Default::default(),
            task_bound: Default::default(),
            refused_boxes: Default::default(),
            source_name: None,
            carrying_tasks: Default::default(),
            try_exits: Default::default(),
            windows: Default::default(),
            lends_from: None,
            params: vec![],
            ret_ty: MirType::Void,
            locals: vec![temp(0, MirType::Ptr)].into(),
            blocks: vec![
                block(0, vec![
                    MirStmt::dummy(MirStmtKind::ClosureCreate {
                        dst: LocalId(0),
                        func: crate::fid("main__closure_0"),
                        captures: vec![],
                        heap: true,
                        task_bound: false,
                        clone: None,
                    }),
                    MirStmt::dummy(MirStmtKind::Call {
                        dst: None,
                        func: FunctionRef::func(crate::fid("store_it")),
                        args: vec![MirOperand::Local(LocalId(0))],
                    }),
                ], ret(None)),
            ],
            entry_block: BlockId(0),
            is_extern_c: false,
            is_entry: true,
            span: rask_ast::Span::new(0, 0),
            inline_hint: false,
            param_modes: Vec::new(),
            item_mode_from_body: false,
            seq_body: None,
            returns_frame_pointer: false,
        };

        let mut fns = vec![store_fn, caller_fn];
        run_closure_passes(&mut fns);
        let main = fns.iter().find(|f| f.name == "main").unwrap();

        assert!(get_heap(main), "closure to escaping callee must be heap");
        assert!(!has_drop(main), "ownership transferred — no drop");
    }

    // ═══════════════════════════════════════════════════════════
    // Edge cases: nested closures
    // ═══════════════════════════════════════════════════════════

    #[test]
    fn nested_closures_both_local_only() {
        // Outer closure and inner closure, both only used via ClosureCall.
        // Both should be downgraded to stack, no drops.
        //
        //   f__closure_0(env) -> i64 {
        //     _1 = ClosureCreate[heap] { func: "f__closure_1" }   // inner
        //     _2 = ClosureCall(_1)
        //     return _2
        //   }
        //   f() -> i64 {
        //     _0 = ClosureCreate[heap] { func: "f__closure_0" }   // outer
        //     _1 = ClosureCall(_0)
        //     return _1
        //   }

        let outer_closure = MirFunction {
            id: crate::fid("f__closure_0"),
            name: "f__closure_0".to_string(),
            moving_locals: Default::default(),
            unwind_glue: None,
            declared_params: Default::default(),
            inlined_params: Default::default(),
            borrowed_captures: Default::default(),
            cleanup_copies: Default::default(),
            linear_locals: Default::default(),
            empty_values: Default::default(),
            part_variants: Default::default(),
            views: Default::default(),
            with_values: Default::default(),
            holds: Default::default(),
            lent_entries: Default::default(),
            loop_items: Default::default(),
            part_addrs: Default::default(),
            field_addrs: Default::default(),
            array_views: Default::default(),
            writable_views: Default::default(),
            parts: Default::default(),
            frees: Default::default(),
            hand_drops: Default::default(),
            dropped_parts: Default::default(),
            mixed_joins: Default::default(),
            chain_bindings: Default::default(),
            taking_temps: Default::default(),
            handle_temps: Default::default(),
            branch_results: Default::default(),
            held_joins: Default::default(),
            moving_parts: Default::default(),
            linear_writes: Default::default(),
            stored_places: Default::default(),
            field_debts: Default::default(),
            instance: None,
            made_for: None,
            scopes: Default::default(),
            local_scopes: Default::default(),
            box_scopes: Default::default(),
            field_moves: Default::default(),
            mut_joins: Default::default(),
            const_locals: Default::default(),
            copies_in: Default::default(),
            lent_wraps: Default::default(),
            borrowing_tasks: Default::default(),
            local_boxes: Default::default(),
            rack_locals: Default::default(),
            graph_locals: Default::default(),
            let_locals: Default::default(),
            task_bound: Default::default(),
            refused_boxes: Default::default(),
            source_name: None,
            carrying_tasks: Default::default(),
            try_exits: Default::default(),
            windows: Default::default(),
            lends_from: None,
            params: vec![param(0, MirType::Ptr)],
            ret_ty: MirType::I64,
            locals: vec![
                param(0, MirType::Ptr),
                temp(1, MirType::Ptr),   // inner closure
                temp(2, MirType::I64),   // call result
            ].into(),
            blocks: vec![
                block(0, vec![
                    MirStmt::dummy(MirStmtKind::ClosureCreate {
                        dst: LocalId(1),
                        func: crate::fid("f__closure_1"),
                        captures: vec![],
                        heap: true,
                        task_bound: false,
                        clone: None,
                    }),
                    MirStmt::dummy(MirStmtKind::ClosureCall {
                        dst: Some(LocalId(2)),
                        closure: LocalId(1),
                        args: vec![],
                        modes: vec![rask_ast::ty::ParamMode::Borrow; 0],
                    }),
                ], ret(Some(MirOperand::Local(LocalId(2))))),
            ],
            entry_block: BlockId(0),
            is_extern_c: false,
            is_entry: false,
            span: rask_ast::Span::new(0, 0),
            inline_hint: false,
            param_modes: Vec::new(),
            item_mode_from_body: false,
            seq_body: None,
            returns_frame_pointer: false,
        };

        let f_fn = MirFunction {
            id: crate::fid("f"),
            name: "f".to_string(),
            moving_locals: Default::default(),
            unwind_glue: None,
            declared_params: Default::default(),
            inlined_params: Default::default(),
            borrowed_captures: Default::default(),
            cleanup_copies: Default::default(),
            linear_locals: Default::default(),
            empty_values: Default::default(),
            part_variants: Default::default(),
            views: Default::default(),
            with_values: Default::default(),
            holds: Default::default(),
            lent_entries: Default::default(),
            loop_items: Default::default(),
            part_addrs: Default::default(),
            field_addrs: Default::default(),
            array_views: Default::default(),
            writable_views: Default::default(),
            parts: Default::default(),
            frees: Default::default(),
            hand_drops: Default::default(),
            dropped_parts: Default::default(),
            mixed_joins: Default::default(),
            chain_bindings: Default::default(),
            taking_temps: Default::default(),
            handle_temps: Default::default(),
            branch_results: Default::default(),
            held_joins: Default::default(),
            moving_parts: Default::default(),
            linear_writes: Default::default(),
            stored_places: Default::default(),
            field_debts: Default::default(),
            instance: None,
            made_for: None,
            scopes: Default::default(),
            local_scopes: Default::default(),
            box_scopes: Default::default(),
            field_moves: Default::default(),
            mut_joins: Default::default(),
            const_locals: Default::default(),
            copies_in: Default::default(),
            lent_wraps: Default::default(),
            borrowing_tasks: Default::default(),
            local_boxes: Default::default(),
            rack_locals: Default::default(),
            graph_locals: Default::default(),
            let_locals: Default::default(),
            task_bound: Default::default(),
            refused_boxes: Default::default(),
            source_name: None,
            carrying_tasks: Default::default(),
            try_exits: Default::default(),
            windows: Default::default(),
            lends_from: None,
            params: vec![],
            ret_ty: MirType::I64,
            locals: vec![temp(0, MirType::Ptr), temp(1, MirType::I64)].into(),
            blocks: vec![
                block(0, vec![
                    MirStmt::dummy(MirStmtKind::ClosureCreate {
                        dst: LocalId(0),
                        func: crate::fid("f__closure_0"),
                        captures: vec![],
                        heap: true,
                        task_bound: false,
                        clone: None,
                    }),
                    MirStmt::dummy(MirStmtKind::ClosureCall {
                        dst: Some(LocalId(1)),
                        closure: LocalId(0),
                        args: vec![],
                        modes: vec![rask_ast::ty::ParamMode::Borrow; 0],
                    }),
                ], ret(Some(MirOperand::Local(LocalId(1))))),
            ],
            entry_block: BlockId(0),
            is_extern_c: false,
            is_entry: false,
            span: rask_ast::Span::new(0, 0),
            inline_hint: false,
            param_modes: Vec::new(),
            item_mode_from_body: false,
            seq_body: None,
            returns_frame_pointer: false,
        };

        let mut fns = vec![outer_closure, f_fn];
        run_closure_passes(&mut fns);

        let outer = &fns[0];
        let f = &fns[1];

        // Inner closure (in outer_closure body) → stack
        let inner_heap = outer.blocks[0].statements.iter().find_map(|s| {
            if let MirStmtKind::ClosureCreate { heap, .. } = &s.kind { Some(*heap) } else { None }
        }).unwrap();
        assert!(!inner_heap, "inner closure should be stack-allocated");

        // Outer closure (in f) → stack
        assert!(!get_heap(f), "outer closure should be stack-allocated");
    }

    #[test]
    fn nested_closure_inner_returned_from_outer() {
        // Inner closure returned from outer → inner must stay heap.
        // Outer only used via ClosureCall → stack.
        //
        //   f__closure_0(env) -> ptr {
        //     _1 = ClosureCreate[heap] { func: "f__closure_1" }
        //     return _1   // ← inner escapes
        //   }
        //   f() -> i64 {
        //     _0 = ClosureCreate[heap] { func: "f__closure_0" }
        //     _1 = ClosureCall(_0)   // returns ptr to inner
        //     _2 = ClosureCall(_1)   // call the inner
        //     return _2
        //   }

        let outer_closure = MirFunction {
            id: crate::fid("f__closure_0"),
            name: "f__closure_0".to_string(),
            moving_locals: Default::default(),
            unwind_glue: None,
            declared_params: Default::default(),
            inlined_params: Default::default(),
            borrowed_captures: Default::default(),
            cleanup_copies: Default::default(),
            linear_locals: Default::default(),
            empty_values: Default::default(),
            part_variants: Default::default(),
            views: Default::default(),
            with_values: Default::default(),
            holds: Default::default(),
            lent_entries: Default::default(),
            loop_items: Default::default(),
            part_addrs: Default::default(),
            field_addrs: Default::default(),
            array_views: Default::default(),
            writable_views: Default::default(),
            parts: Default::default(),
            frees: Default::default(),
            hand_drops: Default::default(),
            dropped_parts: Default::default(),
            mixed_joins: Default::default(),
            chain_bindings: Default::default(),
            taking_temps: Default::default(),
            handle_temps: Default::default(),
            branch_results: Default::default(),
            held_joins: Default::default(),
            moving_parts: Default::default(),
            linear_writes: Default::default(),
            stored_places: Default::default(),
            field_debts: Default::default(),
            instance: None,
            made_for: None,
            scopes: Default::default(),
            local_scopes: Default::default(),
            box_scopes: Default::default(),
            field_moves: Default::default(),
            mut_joins: Default::default(),
            const_locals: Default::default(),
            copies_in: Default::default(),
            lent_wraps: Default::default(),
            borrowing_tasks: Default::default(),
            local_boxes: Default::default(),
            rack_locals: Default::default(),
            graph_locals: Default::default(),
            let_locals: Default::default(),
            task_bound: Default::default(),
            refused_boxes: Default::default(),
            source_name: None,
            carrying_tasks: Default::default(),
            try_exits: Default::default(),
            windows: Default::default(),
            lends_from: None,
            params: vec![param(0, MirType::Ptr)],
            ret_ty: MirType::Ptr,
            locals: vec![
                param(0, MirType::Ptr),
                temp(1, MirType::Ptr),   // inner closure
            ].into(),
            blocks: vec![
                block(0, vec![
                    MirStmt::dummy(MirStmtKind::ClosureCreate {
                        dst: LocalId(1),
                        func: crate::fid("f__closure_1"),
                        captures: vec![],
                        heap: true,
                        task_bound: false,
                        clone: None,
                    }),
                ], ret(Some(MirOperand::Local(LocalId(1))))),  // return inner
            ],
            entry_block: BlockId(0),
            is_extern_c: false,
            is_entry: false,
            span: rask_ast::Span::new(0, 0),
            inline_hint: false,
            param_modes: Vec::new(),
            item_mode_from_body: false,
            seq_body: None,
            returns_frame_pointer: false,
        };

        let f_fn = MirFunction {
            id: crate::fid("f"),
            name: "f".to_string(),
            moving_locals: Default::default(),
            unwind_glue: None,
            declared_params: Default::default(),
            inlined_params: Default::default(),
            borrowed_captures: Default::default(),
            cleanup_copies: Default::default(),
            linear_locals: Default::default(),
            empty_values: Default::default(),
            part_variants: Default::default(),
            views: Default::default(),
            with_values: Default::default(),
            holds: Default::default(),
            lent_entries: Default::default(),
            loop_items: Default::default(),
            part_addrs: Default::default(),
            field_addrs: Default::default(),
            array_views: Default::default(),
            writable_views: Default::default(),
            parts: Default::default(),
            frees: Default::default(),
            hand_drops: Default::default(),
            dropped_parts: Default::default(),
            mixed_joins: Default::default(),
            chain_bindings: Default::default(),
            taking_temps: Default::default(),
            handle_temps: Default::default(),
            branch_results: Default::default(),
            held_joins: Default::default(),
            moving_parts: Default::default(),
            linear_writes: Default::default(),
            stored_places: Default::default(),
            field_debts: Default::default(),
            instance: None,
            made_for: None,
            scopes: Default::default(),
            local_scopes: Default::default(),
            box_scopes: Default::default(),
            field_moves: Default::default(),
            mut_joins: Default::default(),
            const_locals: Default::default(),
            copies_in: Default::default(),
            lent_wraps: Default::default(),
            borrowing_tasks: Default::default(),
            local_boxes: Default::default(),
            rack_locals: Default::default(),
            graph_locals: Default::default(),
            let_locals: Default::default(),
            task_bound: Default::default(),
            refused_boxes: Default::default(),
            source_name: None,
            carrying_tasks: Default::default(),
            try_exits: Default::default(),
            windows: Default::default(),
            lends_from: None,
            params: vec![],
            ret_ty: MirType::I64,
            locals: vec![
                temp(0, MirType::Ptr),  // outer closure
                temp(1, MirType::Ptr),  // inner (from ClosureCall)
                temp(2, MirType::I64),  // final result
            ].into(),
            blocks: vec![
                block(0, vec![
                    MirStmt::dummy(MirStmtKind::ClosureCreate {
                        dst: LocalId(0),
                        func: crate::fid("f__closure_0"),
                        captures: vec![],
                        heap: true,
                        task_bound: false,
                        clone: None,
                    }),
                    MirStmt::dummy(MirStmtKind::ClosureCall {
                        dst: Some(LocalId(1)),
                        closure: LocalId(0),
                        args: vec![],
                        modes: vec![rask_ast::ty::ParamMode::Borrow; 0],
                    }),
                    MirStmt::dummy(MirStmtKind::ClosureCall {
                        dst: Some(LocalId(2)),
                        closure: LocalId(1),
                        args: vec![],
                        modes: vec![rask_ast::ty::ParamMode::Borrow; 0],
                    }),
                ], ret(Some(MirOperand::Local(LocalId(2))))),
            ],
            entry_block: BlockId(0),
            is_extern_c: false,
            is_entry: false,
            span: rask_ast::Span::new(0, 0),
            inline_hint: false,
            param_modes: Vec::new(),
            item_mode_from_body: false,
            seq_body: None,
            returns_frame_pointer: false,
        };

        let mut fns = vec![outer_closure, f_fn];
        run_closure_passes(&mut fns);

        let outer = &fns[0];
        let f = &fns[1];

        // Inner closure returned from outer → must stay heap
        let inner_heap = outer.blocks[0].statements.iter().find_map(|s| {
            if let MirStmtKind::ClosureCreate { heap, .. } = &s.kind { Some(*heap) } else { None }
        }).unwrap();
        assert!(inner_heap, "inner closure returned from outer must stay heap");

        // Outer closure only used via ClosureCall → stack
        assert!(!get_heap(f), "outer closure (only ClosureCall) should be stack");
    }

    // ═══════════════════════════════════════════════════════════
    // Edge cases: closures in loops
    // ═══════════════════════════════════════════════════════════

    #[test]
    fn closure_in_loop_body_local_only() {
        // Closure created in a loop body, only used via ClosureCall.
        // Should be stack-allocated (no leak concern with stack).
        //
        //   f() -> i64 {
        //     block0: _0 = 0; goto block1
        //     block1: branch(_0 < 10, block2, block3)
        //     block2:
        //       _1 = ClosureCreate[heap] { captures: [] }
        //       _2 = ClosureCall(_1)
        //       _0 = _0 + 1
        //       goto block1
        //     block3: return _0
        //   }

        let mut fns = vec![MirFunction {
            id: crate::fid("f"),
            name: "f".to_string(),
            moving_locals: Default::default(),
            unwind_glue: None,
            declared_params: Default::default(),
            inlined_params: Default::default(),
            borrowed_captures: Default::default(),
            cleanup_copies: Default::default(),
            linear_locals: Default::default(),
            empty_values: Default::default(),
            part_variants: Default::default(),
            views: Default::default(),
            with_values: Default::default(),
            holds: Default::default(),
            lent_entries: Default::default(),
            loop_items: Default::default(),
            part_addrs: Default::default(),
            field_addrs: Default::default(),
            array_views: Default::default(),
            writable_views: Default::default(),
            parts: Default::default(),
            frees: Default::default(),
            hand_drops: Default::default(),
            dropped_parts: Default::default(),
            mixed_joins: Default::default(),
            chain_bindings: Default::default(),
            taking_temps: Default::default(),
            handle_temps: Default::default(),
            branch_results: Default::default(),
            held_joins: Default::default(),
            moving_parts: Default::default(),
            linear_writes: Default::default(),
            stored_places: Default::default(),
            field_debts: Default::default(),
            instance: None,
            made_for: None,
            scopes: Default::default(),
            local_scopes: Default::default(),
            box_scopes: Default::default(),
            field_moves: Default::default(),
            mut_joins: Default::default(),
            const_locals: Default::default(),
            copies_in: Default::default(),
            lent_wraps: Default::default(),
            borrowing_tasks: Default::default(),
            local_boxes: Default::default(),
            rack_locals: Default::default(),
            graph_locals: Default::default(),
            let_locals: Default::default(),
            task_bound: Default::default(),
            refused_boxes: Default::default(),
            source_name: None,
            carrying_tasks: Default::default(),
            try_exits: Default::default(),
            windows: Default::default(),
            lends_from: None,
            params: vec![],
            ret_ty: MirType::I64,
            locals: vec![
                temp(0, MirType::I64),  // counter
                temp(1, MirType::Ptr),  // closure
                temp(2, MirType::I64),  // call result
            ].into(),
            blocks: vec![
                block(0, vec![], MirTerminator::dummy(MirTerminatorKind::Goto { target: BlockId(1) })),
                block(1, vec![], MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: MirOperand::Local(LocalId(0)),
                    then_block: BlockId(2),
                    else_block: BlockId(3),
                })),
                block(2, vec![
                    MirStmt::dummy(MirStmtKind::ClosureCreate {
                        dst: LocalId(1),
                        func: crate::fid("f__closure_0"),
                        captures: vec![],
                        heap: true,
                        task_bound: false,
                        clone: None,
                    }),
                    MirStmt::dummy(MirStmtKind::ClosureCall {
                        dst: Some(LocalId(2)),
                        closure: LocalId(1),
                        args: vec![],
                        modes: vec![rask_ast::ty::ParamMode::Borrow; 0],
                    }),
                ], MirTerminator::dummy(MirTerminatorKind::Goto { target: BlockId(1) })),
                block(3, vec![], ret(Some(MirOperand::Local(LocalId(0))))),
            ],
            entry_block: BlockId(0),
            is_extern_c: false,
            is_entry: false,
            span: rask_ast::Span::new(0, 0),
            inline_hint: false,
            param_modes: Vec::new(),
            item_mode_from_body: false,
            seq_body: None,
            returns_frame_pointer: false,
        }];

        run_closure_passes(&mut fns);

        // Closure only used in ClosureCall → stack (safe even in loop)
        let loop_block = &fns[0].blocks[2];
        let heap = loop_block.statements.iter().find_map(|s| {
            if let MirStmtKind::ClosureCreate { heap, .. } = &s.kind { Some(*heap) } else { None }
        }).unwrap();
        assert!(!heap, "loop-body closure with only local use should be stack");
    }

    #[test]
    fn closures_in_different_match_arms_local_only() {
        // Two closures created in different match arms, both only used
        // via ClosureCall. Both should be stack-allocated.
        //
        //   block0: switch(x, [(0, block1), (1, block2)], block3)
        //   block1: _1 = ClosureCreate; _2 = ClosureCall(_1); goto block3
        //   block2: _3 = ClosureCreate; _4 = ClosureCall(_3); goto block3
        //   block3: return 0

        let mut fns = vec![MirFunction {
            id: crate::fid("f"),
            name: "f".to_string(),
            moving_locals: Default::default(),
            unwind_glue: None,
            declared_params: Default::default(),
            inlined_params: Default::default(),
            borrowed_captures: Default::default(),
            cleanup_copies: Default::default(),
            linear_locals: Default::default(),
            empty_values: Default::default(),
            part_variants: Default::default(),
            views: Default::default(),
            with_values: Default::default(),
            holds: Default::default(),
            lent_entries: Default::default(),
            loop_items: Default::default(),
            part_addrs: Default::default(),
            field_addrs: Default::default(),
            array_views: Default::default(),
            writable_views: Default::default(),
            parts: Default::default(),
            frees: Default::default(),
            hand_drops: Default::default(),
            dropped_parts: Default::default(),
            mixed_joins: Default::default(),
            chain_bindings: Default::default(),
            taking_temps: Default::default(),
            handle_temps: Default::default(),
            branch_results: Default::default(),
            held_joins: Default::default(),
            moving_parts: Default::default(),
            linear_writes: Default::default(),
            stored_places: Default::default(),
            field_debts: Default::default(),
            instance: None,
            made_for: None,
            scopes: Default::default(),
            local_scopes: Default::default(),
            box_scopes: Default::default(),
            field_moves: Default::default(),
            mut_joins: Default::default(),
            const_locals: Default::default(),
            copies_in: Default::default(),
            lent_wraps: Default::default(),
            borrowing_tasks: Default::default(),
            local_boxes: Default::default(),
            rack_locals: Default::default(),
            graph_locals: Default::default(),
            let_locals: Default::default(),
            task_bound: Default::default(),
            refused_boxes: Default::default(),
            source_name: None,
            carrying_tasks: Default::default(),
            try_exits: Default::default(),
            windows: Default::default(),
            lends_from: None,
            params: vec![param(0, MirType::I64)],
            ret_ty: MirType::I64,
            locals: vec![
                param(0, MirType::I64),
                temp(1, MirType::Ptr),   // closure in arm 1
                temp(2, MirType::I64),   // call result 1
                temp(3, MirType::Ptr),   // closure in arm 2
                temp(4, MirType::I64),   // call result 2
            ].into(),
            blocks: vec![
                block(0, vec![], MirTerminator::dummy(MirTerminatorKind::Switch {
                    value: MirOperand::Local(LocalId(0)),
                    cases: vec![(0, BlockId(1)), (1, BlockId(2))],
                    default: BlockId(3),
                })),
                block(1, vec![
                    MirStmt::dummy(MirStmtKind::ClosureCreate {
                        dst: LocalId(1),
                        func: crate::fid("f__closure_0"),
                        captures: vec![],
                        heap: true,
                        task_bound: false,
                        clone: None,
                    }),
                    MirStmt::dummy(MirStmtKind::ClosureCall {
                        dst: Some(LocalId(2)),
                        closure: LocalId(1),
                        args: vec![],
                        modes: vec![rask_ast::ty::ParamMode::Borrow; 0],
                    }),
                ], MirTerminator::dummy(MirTerminatorKind::Goto { target: BlockId(3) })),
                block(2, vec![
                    MirStmt::dummy(MirStmtKind::ClosureCreate {
                        dst: LocalId(3),
                        func: crate::fid("f__closure_1"),
                        captures: vec![],
                        heap: true,
                        task_bound: false,
                        clone: None,
                    }),
                    MirStmt::dummy(MirStmtKind::ClosureCall {
                        dst: Some(LocalId(4)),
                        closure: LocalId(3),
                        args: vec![],
                        modes: vec![rask_ast::ty::ParamMode::Borrow; 0],
                    }),
                ], MirTerminator::dummy(MirTerminatorKind::Goto { target: BlockId(3) })),
                block(3, vec![], ret(Some(MirOperand::Constant(MirConst::Int(0))))),
            ],
            entry_block: BlockId(0),
            is_extern_c: false,
            is_entry: false,
            span: rask_ast::Span::new(0, 0),
            inline_hint: false,
            param_modes: Vec::new(),
            item_mode_from_body: false,
            seq_body: None,
            returns_frame_pointer: false,
        }];

        run_closure_passes(&mut fns);

        // Both closures only used in ClosureCall → both stack
        let arm1_heap = fns[0].blocks[1].statements.iter().find_map(|s| {
            if let MirStmtKind::ClosureCreate { heap, .. } = &s.kind { Some(*heap) } else { None }
        }).unwrap();
        let arm2_heap = fns[0].blocks[2].statements.iter().find_map(|s| {
            if let MirStmtKind::ClosureCreate { heap, .. } = &s.kind { Some(*heap) } else { None }
        }).unwrap();

        assert!(!arm1_heap, "match arm 1 closure should be stack");
        assert!(!arm2_heap, "match arm 2 closure should be stack");
    }

    #[test]
    fn closure_in_match_arm_escaping() {
        // One match arm returns a closure, the other doesn't.
        // The returned closure must stay heap.
        //
        //   block0: branch(x, block1, block2)
        //   block1: _1 = ClosureCreate[heap]; return _1   ← escapes
        //   block2: return null_ptr

        let mut fns = vec![MirFunction {
            id: crate::fid("f"),
            name: "f".to_string(),
            moving_locals: Default::default(),
            unwind_glue: None,
            declared_params: Default::default(),
            inlined_params: Default::default(),
            borrowed_captures: Default::default(),
            cleanup_copies: Default::default(),
            linear_locals: Default::default(),
            empty_values: Default::default(),
            part_variants: Default::default(),
            views: Default::default(),
            with_values: Default::default(),
            holds: Default::default(),
            lent_entries: Default::default(),
            loop_items: Default::default(),
            part_addrs: Default::default(),
            field_addrs: Default::default(),
            array_views: Default::default(),
            writable_views: Default::default(),
            parts: Default::default(),
            frees: Default::default(),
            hand_drops: Default::default(),
            dropped_parts: Default::default(),
            mixed_joins: Default::default(),
            chain_bindings: Default::default(),
            taking_temps: Default::default(),
            handle_temps: Default::default(),
            branch_results: Default::default(),
            held_joins: Default::default(),
            moving_parts: Default::default(),
            linear_writes: Default::default(),
            stored_places: Default::default(),
            field_debts: Default::default(),
            instance: None,
            made_for: None,
            scopes: Default::default(),
            local_scopes: Default::default(),
            box_scopes: Default::default(),
            field_moves: Default::default(),
            mut_joins: Default::default(),
            const_locals: Default::default(),
            copies_in: Default::default(),
            lent_wraps: Default::default(),
            borrowing_tasks: Default::default(),
            local_boxes: Default::default(),
            rack_locals: Default::default(),
            graph_locals: Default::default(),
            let_locals: Default::default(),
            task_bound: Default::default(),
            refused_boxes: Default::default(),
            source_name: None,
            carrying_tasks: Default::default(),
            try_exits: Default::default(),
            windows: Default::default(),
            lends_from: None,
            params: vec![param(0, MirType::I64)],
            ret_ty: MirType::Ptr,
            locals: vec![
                param(0, MirType::I64),
                temp(1, MirType::Ptr),  // closure
            ].into(),
            blocks: vec![
                block(0, vec![], MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: MirOperand::Local(LocalId(0)),
                    then_block: BlockId(1),
                    else_block: BlockId(2),
                })),
                block(1, vec![
                    MirStmt::dummy(MirStmtKind::ClosureCreate {
                        dst: LocalId(1),
                        func: crate::fid("f__closure_0"),
                        captures: vec![],
                        heap: true,
                        task_bound: false,
                        clone: None,
                    }),
                ], ret(Some(MirOperand::Local(LocalId(1))))),
                block(2, vec![],
                    ret(Some(MirOperand::Constant(MirConst::Int(0))))),
            ],
            entry_block: BlockId(0),
            is_extern_c: false,
            is_entry: false,
            span: rask_ast::Span::new(0, 0),
            inline_hint: false,
            param_modes: Vec::new(),
            item_mode_from_body: false,
            seq_body: None,
            returns_frame_pointer: false,
        }];

        run_closure_passes(&mut fns);

        let heap = fns[0].blocks[1].statements.iter().find_map(|s| {
            if let MirStmtKind::ClosureCreate { heap, .. } = &s.kind { Some(*heap) } else { None }
        }).unwrap();
        assert!(heap, "closure returned from match arm must stay heap");
    }

    // ═══════════════════════════════════════════════════════════
    // Loop back-edge drops
    // ═══════════════════════════════════════════════════════════

}
