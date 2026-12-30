// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Function values a callee runs at the same time, checked where they're
//! passed (conc.async/B4).
//!
//! `func both(f: func(), g: func())` that runs `f` in a task and `g` beside
//! it is fine on its own. `both(tick, tick)` with a `tick` that writes what it
//! captured runs one closure on two threads, and `both(|| n += 1, || print(n))`
//! writes and reads `n` at once. Inside `both` nothing can tell, so each
//! function gets the pairs of parameters it may use at once, and each call
//! checks the two arguments of every pair as a task and the code beside it.
//!
//! A pair is a function-typed parameter one side names and any parameter the
//! other side names, itself included. A side is a borrowing task or the code
//! before its join, or an argument of a call that may run its pair at once,
//! so a function that hands its parameters on takes the pair on. A call
//! through a function parameter (`r(a, a)`) runs at once whatever the
//! function each caller passes for `r` does, so that is recorded too and
//! settled at the call. A call through a function value nothing here can
//! read may run its arguments at once.

use crate::FuncId;
use std::collections::{BTreeSet, HashMap, HashSet};

use rask_ast::Target;

use super::graph;
use super::tasks::{beside, closure_bound, footprint, fn_values, fresh_named, FnValues};
use super::{Frame, Program, Region};
use crate::analysis::uses;
use crate::check::Finding;
use crate::{LocalId, MirFunction, MirOperand, MirStmt, MirStmtKind, MirType};

/// What one function may run at the same time, by parameter index (a
/// closure body's environment is index 0).
#[derive(Clone, Default, PartialEq, Debug)]
pub struct ParallelUse {
    /// `(f, q)`: function parameter `f` may run while parameter `q` is used.
    pairs: BTreeSet<(usize, usize)>,
    /// `(r, args)`: function parameter `r` is called with these arguments,
    /// each the set of parameters it names.
    calls: BTreeSet<(usize, Vec<BTreeSet<usize>>)>,
}

pub type AtOnce = HashMap<FuncId, ParallelUse>;

/// What a statement may run at once, in the frame's own locals.
#[derive(Default)]
struct AtStmt {
    pairs: Vec<(LocalId, LocalId)>,
    /// A call through a function parameter, with its argument groups.
    through_param: Vec<(LocalId, Vec<Vec<LocalId>>)>,
}

pub(super) fn at_once_of(fns: &[MirFunction], target: Target) -> AtOnce {
    let mut out: AtOnce = HashMap::new();
    let mut frames: HashMap<usize, Frame> = HashMap::new();
    let has_fn_param = |f: &MirFunction| f.params.iter().any(|p| matches!(p.ty, MirType::FuncPtr(_)));
    // Each round can only add, and there are finitely many pairs.
    loop {
        let mut changed = false;
        for (fi, func) in fns.iter().enumerate() {
            if func.blocks.is_empty() || !has_fn_param(func) {
                continue;
            }
            let frame = frames.entry(fi).or_insert_with(|| Frame::new(func, target));
            let mut mine = ParallelUse::default();
            let fn_param = |i: usize| matches!(func.params[i].ty, MirType::FuncPtr(_));
            let mut add = |a: &BTreeSet<usize>, b: &BTreeSet<usize>| {
                for &x in a {
                    for &y in b {
                        if fn_param(x) {
                            mine.pairs.insert((x, y));
                        }
                        if fn_param(y) {
                            mine.pairs.insert((y, x));
                        }
                    }
                }
            };
            for task in &func.borrowing_tasks {
                let inside = params_named(frame, [task.closure]);
                let others = params_named(frame, beside(frame, task.handle).into_iter().flat_map(uses::stmt_uses));
                add(&inside, &others);
            }
            let mut calls = Vec::new();
            for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
                let at = at_stmt(frame, &out, stmt);
                for (a, b) in at.pairs {
                    add(&params_named(frame, [a]), &params_named(frame, [b]));
                }
                for (value, groups) in at.through_param {
                    let sets: Vec<BTreeSet<usize>> = groups.iter().map(|g| params_named(frame, g.iter().copied())).collect();
                    if sets.iter().all(|s| s.is_empty()) {
                        continue;
                    }
                    for r in params_named(frame, [value]) {
                        calls.push((r, sets.clone()));
                    }
                }
            }
            mine.calls.extend(calls);
            if mine == ParallelUse::default() {
                continue;
            }
            let known = out.entry(func.id).or_default();
            let before = (known.pairs.len(), known.calls.len());
            known.pairs.extend(mine.pairs);
            known.calls.extend(mine.calls);
            changed |= (known.pairs.len(), known.calls.len()) != before;
        }
        if !changed {
            return out;
        }
    }
}

/// The pairs of locals a statement may run at once.
fn at_stmt(frame: &Frame, at_once: &AtOnce, stmt: &MirStmt) -> AtStmt {
    let mut out = AtStmt::default();
    let one = |op: &MirOperand| uses::operand_local(op).into_iter().collect::<Vec<_>>();
    match &stmt.kind {
        MirStmtKind::Call { func, args, .. } => {
            let groups: Vec<Vec<LocalId>> = args.iter().map(one).collect();
            run(frame, at_once, func.func_id(), 0, &groups, None, &mut out, 0);
        }
        MirStmtKind::ClosureCall { closure, args, .. } => {
            let groups: Vec<Vec<LocalId>> = args.iter().map(one).collect();
            let body = frame.closure_fn.get(closure).map(|(f, _)| *f);
            run(frame, at_once, body, 1, &groups, Some(*closure), &mut out, 0);
        }
        _ => {}
    }
    out
}

/// What running `body` (or the function value `value`, when the body isn't
/// known) with these argument groups runs at once. `first` is the index of
/// the first argument among the body's parameters.
#[allow(clippy::too_many_arguments)]
fn run(
    frame: &Frame,
    at_once: &AtOnce,
    body: Option<FuncId>,
    first: usize,
    groups: &[Vec<LocalId>],
    value: Option<LocalId>,
    out: &mut AtStmt,
    depth: usize,
) {
    let group = |i: usize| i.checked_sub(first).and_then(|k| groups.get(k)).cloned().unwrap_or_default();
    let Some(body) = body else {
        let Some(value) = value else { return };
        if !params_named(frame, [value]).is_empty() {
            out.through_param.push((value, groups.to_vec()));
        } else {
            // Nothing says what this value runs: any two arguments may
            // run at once.
            out.pairs.extend(any_two(groups));
        }
        return;
    };
    let Some(uses) = at_once.get(&body) else { return };
    for &(i, j) in &uses.pairs {
        for a in group(i) {
            for b in group(j) {
                out.pairs.push((a, b));
            }
        }
    }
    if depth > 4 {
        return;
    }
    for (r, sets) in &uses.calls {
        let inner: Vec<Vec<LocalId>> = sets.iter().map(|s| s.iter().flat_map(|&p| group(p)).collect()).collect();
        for v in group(*r) {
            let inner_body = frame.closure_fn.get(&v).map(|(f, _)| *f);
            run(frame, at_once, inner_body, 1, &inner, Some(v), out, depth + 1);
        }
    }
}

/// What two different arguments name, each way round. One argument alone
/// runs once: a `for` over a sequence hands its body to a function value.
fn any_two(groups: &[Vec<LocalId>]) -> Vec<(LocalId, LocalId)> {
    let mut out = Vec::new();
    for (i, x) in groups.iter().enumerate() {
        for (j, y) in groups.iter().enumerate() {
            if i != j {
                out.extend(x.iter().flat_map(|&a| y.iter().map(move |&b| (a, b))));
            }
        }
    }
    out
}

/// The parameters these locals are, copy, or a closure among them
/// captured, at any depth.
fn params_named(frame: &Frame, locals: impl IntoIterator<Item = LocalId>) -> BTreeSet<usize> {
    let params = &frame.func.params;
    let mut out = BTreeSet::new();
    let mut seen = HashSet::new();
    let mut work: Vec<LocalId> = locals.into_iter().collect();
    while let Some(l) = work.pop() {
        if !seen.insert(l) {
            continue;
        }
        let root = frame.place(l).root;
        if let Some(i) = params.iter().position(|p| p.id == l || p.id == root) {
            out.insert(i);
        }
        work.extend(frame.copied_from.get(&l));
        if let Some((_, caps)) = frame.closure_fn.get(&l) {
            work.extend(caps.iter().map(|c| c.local_id));
        }
    }
    out
}

/// One argument as a side: what it writes and reads, and whether it
/// reaches a rack and how it writes one.
struct Side {
    closure: Option<LocalId>,
    writes: Vec<Region>,
    reads: Vec<Region>,
    graph: (bool, Option<&'static str>),
    /// A `Local` box or a function value nothing here can read, which only
    /// one thread may use (conc.async/B3); the flag says a function value.
    bound: Option<(String, bool)>,
    /// The fresh calls' closures it runs (`tasks::fresh_named`).
    fresh: HashSet<LocalId>,
}

fn side(frame: &Frame, program: &Program, values: &FnValues, a: LocalId) -> Side {
    let fresh = fresh_named(frame, values, [a]);
    if frame.closure_fn.contains_key(&a) {
        let (writes, reads) = footprint(frame, program, a);
        let graph = { let (t, w) = graph::closure_side(frame, program, a); (t, w.map(|w| w.0)) };
        return Side { closure: Some(a), writes, reads, graph, bound: closure_bound(frame, program, &values.opaque, a), fresh };
    }
    let func = frame.func;
    let reaches = values.parts(a).into_iter().any(|l| func.graph_locals.contains(&l) || func.rack_locals.contains(&l) || func.local_ty(l).is_some_and(|t| program.edges.reaches(t)));
    let name = || frame.name_of(a).unwrap_or_default();
    let bound = if frame.func.local_boxes.contains(&a) {
        Some((name(), false))
    } else {
        values.opaque.contains(&a).then(|| (name(), true))
    };
    Side { closure: None, writes: Vec::new(), reads: vec![frame.written(a, 0, u32::MAX)], graph: (reaches, None), bound, fresh }
}

/// Each call that hands a callee two arguments it runs at once, where the
/// closures or function values passed conflict. A parameter passed on is the callers' to check,
/// except through a call whose function is a parameter: a closure made here
/// exists only here, so it is checked here, against every other argument.
pub(super) fn check(frame: &Frame, program: &Program) -> Vec<Finding> {
    let func = frame.func;
    let values = fn_values(func, &program.fresh_closures);
    let mut found = Vec::new();
    for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
        let at = at_stmt(frame, &program.at_once, stmt);
        let mut pairs = at.pairs;
        for (_, groups) in &at.through_param {
            pairs.extend(any_two(groups));
        }
        let passed_in = |l: LocalId| !params_named(frame, [l]).is_empty();
        let fn_value = |l: LocalId| matches!(func.local_ty(l), Some(MirType::FuncPtr(_)));
        let made_here = |l: LocalId| !passed_in(l) && (frame.closure_fn.contains_key(&l) || fn_value(l));
        let conflict = pairs.iter().filter(|(a, _)| made_here(*a)).find_map(|&(a, b)| {
            if passed_in(b) && !frame.closure_fn.contains_key(&b) {
                return None;
            }
            let (x, y) = (side(frame, program, &values, a), side(frame, program, &values, b));
            let name = |r: &Region| frame.name_of(r.root).unwrap_or_else(|| "a captured value".to_string());
            let twice = a == b || frame.copied_from.get(&a) == Some(&b) || frame.copied_from.get(&b) == Some(&a);
            let what = if let Some(f) = x.fresh.iter().find(|f| y.fresh.contains(f)) {
                // One call's closure on both sides: nothing here reads its
                // body, so it may write what it captured.
                let n = frame.name_of(*f).map(|n| format!("`{n}`")).unwrap_or_else(|| "one closure".to_string());
                format!("both run {n}, which may write what it captured, on two threads at once")
            } else if let Some(w) = x.writes.iter().find(|w| y.writes.iter().chain(&y.reads).any(|o| o.overlaps(**w))) {
                match (x.closure.and_then(|c| frame.name_of(c)), twice) {
                    (Some(c), true) => format!("`{c}` writes `{}` and may run twice at once", name(w)),
                    (None, true) => format!("this closure writes `{}` and may run twice at once", name(w)),
                    _ => format!("this writes `{}` while the other argument uses it", name(w)),
                }
            } else if let Some(w) = y.writes.iter().find(|w| x.reads.iter().any(|o| o.overlaps(**w))) {
                format!("this reads `{}` while the other argument writes it", name(w))
            } else if let Some((n, f)) = x.bound.as_ref().filter(|_| y.bound.is_some() || y.graph.0) {
                let what = match (*f, n.as_str()) {
                    (true, "") => "calls a function value that may be the same closure as the other's,".to_string(),
                    (true, _) => format!("calls `{n}`, which may be the same closure as the other's,"),
                    (false, "") => "uses a `Local` box".to_string(),
                    (false, _) => format!("uses the `Local` box `{n}`"),
                };
                match (x.closure.and_then(|c| frame.name_of(c)), twice) {
                    (Some(c), true) => format!("`{c}` {what} and may run on two threads at once"),
                    (None, true) => format!("this closure {what} and may run on two threads at once"),
                    _ => format!("this {what} while the other argument runs on another thread"),
                }
            } else if y.bound.is_some() && x.graph.0 {
                "this reaches a rack while the other argument uses what only one thread may".to_string()
            } else if x.graph.0 && y.graph.0 {
                match (x.graph.1, y.graph.1) {
                    (Some(w), _) | (None, Some(w)) => format!("{w} while the other argument reads the rack"),
                    (None, None) => return None,
                }
            } else {
                return None;
            };
            Some(what)
        });
        if let Some(what) = conflict {
            found.push(Finding::ArgsAtOnce { what, at: stmt.span });
        }
    }
    found
}
