// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! A closure that writes a variable it captured by reference holds the only
//! name for that variable while it lives (mem.closures/MC2). Anything else
//! that reaches the variable then, a read, a write or a second closure over
//! it, is a second name for the same storage, and which one wins depends on
//! the order they run in.
//!
//! The hold ends at the closure's last use, not at the end of its block
//! (MC4): reading the variable after the last call is how the mutations are
//! seen. So "while it lives" is liveness of the local holding the closure,
//! or of any copy of it.
//!
//! A closure a call answers holds the same way whatever the call was lent
//! `mutate`: `c.upto(3)` returning a `Sequence` built over `mutate self`
//! writes `c` each time it runs, so `c` is held while that sequence lives
//! (#2400).

use std::collections::{HashMap, HashSet};

use super::{tasks, Frame, Program, Region};
use crate::analysis::{cfg, uses};
use super::limits::can_hold;
use crate::check::{keeps_arg, Finding, Modes};
use crate::{BlockId, LocalId, MirOperand, MirStmtKind};
use rask_ast::ty::ParamMode;

pub(super) fn check(frame: &Frame, program: &Program, modes: &Modes) -> Vec<Finding> {
    let func = frame.func;
    // Per field (mem.borrowing/F4): a closure writing `w.physics` holds
    // those bytes of `w`, and `w.meshes` stays free.
    let written = |closure: LocalId| -> Vec<Region> { tasks::footprint(frame, program, closure).0 };
    let whole = |root: LocalId| Region::new(root, 0, u32::MAX);
    let ty_of = |l: LocalId| func.local(l).map(|x| &x.ty);
    // The named variable a `mutate` argument lends.
    let lent = |a: &MirOperand| {
        let MirOperand::Local(a) = a else { return None };
        let r = frame.region(*a).map(|r| r.root).unwrap_or_else(|| frame.place(*a).root);
        frame.name_of(r).map(|_| r)
    };
    let creates: Vec<((BlockId, usize), LocalId, rask_ast::Span, Vec<Region>, bool)> = func
        .blocks
        .iter()
        .flat_map(|b| b.statements.iter().enumerate().map(move |(i, s)| ((b.id, i), s)))
        .filter_map(|(at, s)| match &s.kind {
            MirStmtKind::ClosureCreate { dst, .. } => Some((at, *dst, s.span, written(*dst), false)),
            MirStmtKind::Call { dst: Some(dst), func: callee, args }
                if callee.shape.is_none() && ty_of(*dst).and_then(can_hold) == Some(false) =>
            {
                let mutate = modes.of(callee)?;
                let held: Vec<Region> = args
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| mutate.get(*j) == Some(&ParamMode::Mutate))
                    .filter_map(|(_, a)| lent(a))
                    .map(whole)
                    .collect();
                Some((at, *dst, s.span, held, true))
            }
            _ => None,
        })
        .collect();
    let mut live_out: Option<HashMap<BlockId, HashSet<LocalId>>> = None;
    let mut found = Vec::new();
    for ((made_in, made_at), closure, captured_at, held, lent_by_call) in creates {
        if held.is_empty() {
            continue;
        }
        let holders = holders_of(frame, program, modes, closure);
        let live_out = live_out.get_or_insert_with(|| live_out_of(frame));
        // Which holder the message names: the one the code goes on to use
        // after the access, since that use is where the clash bites. Among
        // several, the latest declared, which wraps the earlier ones (`run`
        // capturing `s2`). By id, not set order, so every run names the
        // same one (#2606).
        let pick = |live: &HashSet<LocalId>, used: &[LocalId]| -> String {
            let named = |h: &&LocalId| frame.name_of(**h).is_some();
            let latest = |it: &mut dyn Iterator<Item = &LocalId>| it.copied().max_by_key(|h| h.0);
            latest(&mut holders.iter().filter(named).filter(|h| live.contains(h)))
                .or_else(|| latest(&mut holders.iter().filter(named).filter(|h| used.contains(h))))
                .or_else(|| latest(&mut holders.iter().filter(named)))
                .and_then(|h| frame.name_of(h))
                .unwrap_or_else(|| "the closure".to_string())
        };
        // A holder only holds once the closure exists. Liveness alone says
        // too much: a tuple built by stores into its slot is never defined,
        // so it reads as live from the function's start.
        let after = reached_from(func, made_in);
        'blocks: for block in &func.blocks {
            let from = if after.contains(&block.id) {
                0
            } else if block.id == made_in {
                made_at + 1
            } else {
                continue;
            };
            let mut live = live_out.get(&block.id).cloned().unwrap_or_default();
            live.extend(uses::terminator_uses(&block.terminator));
            // Backwards, so `live` is what is live after each statement.
            let mut hits = Vec::new();
            for (i, stmt) in block.statements.iter().enumerate().rev() {
                let def = uses::stmt_def(stmt);
                let used = uses::stmt_uses(stmt);
                let holding = i >= from
                    && def.map_or(true, |d| !holders.contains(&d))
                    && (holders.iter().any(|h| live.contains(h)) || used.iter().any(|u| holders.contains(u)));
                // What the lending call runs itself, such as handing back the
                // loan on `mutate v[1]`'s element, isn't a second name. Only
                // for a call: a closure literal shares the span of the call
                // it is passed to, and that call is a second name (#1755).
                let own = lent_by_call
                    && stmt.span.start >= captured_at.start && stmt.span.end <= captured_at.end;
                if holding && !own {
                    // A projection out of a held variable (`_t = _w.0`,
                    // then `_u = _t.1`) counts against that variable.
                    let touched = used.iter().copied().chain(def).map(|l| root_of(frame, l)).find(|&l| {
                        held.iter().any(|h| h.root == l) && reached(frame, program, stmt, l).iter().any(|a| held.iter().any(|h| h.overlaps(*a)))
                    });
                    if let Some(var) = touched {
                        let second_closure = match &stmt.kind {
                            MirStmtKind::ClosureCreate { dst, .. } => {
                                written(*dst).iter().any(|w| held.iter().any(|h| h.overlaps(*w)))
                            }
                            _ => false,
                        };
                        // The held bytes this statement reaches, to name the
                        // field in the message. Bytes inside a box are offsets
                        // in the box's payload, not in `var`'s own layout, so
                        // those name `var` alone.
                        let part = reached(frame, program, stmt, var)
                            .iter()
                            .find_map(|a| held.iter().find(|h| h.root == var && h.overlaps(*a)))
                            .filter(|h| h.len != u32::MAX && h.block.is_none())
                            .and_then(|h| match ty_of(var) {
                                Some(crate::MirType::Struct(sid)) => Some((*sid, h.off, h.len)),
                                _ => None,
                            });
                        hits.push((var, part, second_closure, stmt.span, pick(&live, &used)));
                    }
                }
                if let Some(d) = def {
                    live.remove(&d);
                }
                live.extend(used);
            }
            // The first in the block; one report per holder, since every
            // later access is the same mistake.
            if let Some((var, part, second_closure, at, holder)) = hits.pop() {
                let name = frame.name_of(var).unwrap_or_else(|| "a captured value".to_string());
                found.push(Finding::CaptureHeld { name, part, holder, captured_at, second_closure, lent_by_call, at });
                break 'blocks;
            }
        }
    }
    found
}

/// The bytes of `var` that `stmt` reaches. Reading a field out of it
/// (`_t = w.meshes`) reaches that field, and so does storing into one or
/// using a value read out of one; a closure built over it reaches what its
/// body reads and writes there, or all of it when it copies `var` in;
/// anything else reaches the whole variable.
fn reached(frame: &Frame, program: &Program, stmt: &crate::MirStmt, var: LocalId) -> Vec<Region> {
    let whole = vec![Region::new(var, 0, u32::MAX)];
    match &stmt.kind {
        MirStmtKind::ClosureCreate { dst, captures, .. } => {
            if captures.iter().any(|c| c.local_id == var && !c.by_ref) {
                return whole;
            }
            let (w, r) = tasks::footprint(frame, program, *dst);
            w.into_iter().chain(r).filter(|x| x.root == var).collect()
        }
        // A store into a field (`w.count = 3`) reaches that field.
        // The stored value is read where it was made.
        MirStmtKind::Store { addr, offset, store_size, .. } if root_of(frame, *addr) == var => {
            vec![frame.pointee(*addr, *offset, *store_size)]
        }
        _ => match uses::stmt_def(stmt) {
            Some(d) if d != var => {
                let p = frame.place(d);
                if p.root == var && !p.dynamic {
                    // Read only to project further (`w.p` on the way to
                    // `w.p.y`): judged where the narrower read happens.
                    if only_projected(frame, d, var) {
                        return Vec::new();
                    }
                    vec![frame.written(d, 0, u32::MAX)]
                } else {
                    parts_used(frame, stmt, var).unwrap_or(whole)
                }
            }
            _ => parts_used(frame, stmt, var).unwrap_or(whole),
        },
    }
}

/// The parts of `var` that `stmt` reads through projections of it
/// (`to_string(_y)` with `_y = w.p.y`), or `None` when it names `var` itself.
fn parts_used(frame: &Frame, stmt: &crate::MirStmt, var: LocalId) -> Option<Vec<Region>> {
    let used = uses::stmt_uses(stmt);
    if used.contains(&var) {
        return None;
    }
    let parts: Vec<Region> = used
        .iter()
        .filter(|&&l| root_of(frame, l) == var)
        .map(|&l| frame.written(l, 0, u32::MAX))
        .collect();
    (!parts.is_empty()).then_some(parts)
}

/// The variable `l` is a fixed part of, or `l` itself.
fn root_of(frame: &Frame, l: LocalId) -> LocalId {
    let p = frame.place(l);
    if p.dynamic { l } else { p.root }
}

/// Whether every use of `d` defines a further fixed part of `var`.
fn only_projected(frame: &Frame, d: LocalId, var: LocalId) -> bool {
    let mut any = false;
    for stmt in frame.func.blocks.iter().flat_map(|b| &b.statements) {
        if !uses::stmt_uses(stmt).contains(&d) {
            continue;
        }
        any = true;
        let projects = matches!(stmt.kind, MirStmtKind::Assign { .. })
            && uses::stmt_def(stmt).is_some_and(|e| {
                let p = frame.place(e);
                p.root == var && !p.dynamic
            });
        if !projects {
            return false;
        }
    }
    any && !frame.func.blocks.iter().any(|b| uses::terminator_uses(&b.terminator).contains(&d))
}

/// `closure` and every value that may carry it on: a copy, a struct, tuple
/// or optional built from it, a closure capturing it, a closure a call
/// built from it (`upto(mutate c).filter(…)` runs the sequence each time it
/// runs), and a collection it was stored in (`v.push(s)`).
pub(super) fn holders_of(frame: &Frame, program: &Program, modes: &Modes, closure: LocalId) -> HashSet<LocalId> {
    let func = frame.func;
    let ty_of = |l: LocalId| func.local(l).map(|x| &x.ty);
    let holds = |l: LocalId| ty_of(l).is_some_and(|t| program.edges.holds_fn(t));
    let mut out = HashSet::from([closure]);
    loop {
        let before = out.len();
        for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
            let from_holder = || uses::stmt_uses(stmt).iter().any(|u| out.contains(u));
            match &stmt.kind {
                MirStmtKind::Call { func: callee, args, .. } => {
                    // A closure a call answers from a holder may run it, even
                    // when the call only borrows it: `lines.filter(f)` answers
                    // a sequence built on a clone of `f` (#2487).
                    if from_holder() {
                        if let Some(d) = uses::stmt_def(stmt).filter(|d| holds(*d)) {
                            out.insert(d);
                        }
                    }
                    let kept = |j: usize, a: &MirOperand| {
                        matches!(a, MirOperand::Local(l) if out.contains(l)) && keeps_arg(modes, callee, j)
                    };
                    if !args.iter().enumerate().any(|(j, a)| kept(j, a)) {
                        continue;
                    }
                    // Where the call may keep it: a stdlib receiver it
                    // doesn't take (`v.push(s)`), or a `mutate` argument.
                    let into = |j: usize| {
                        if callee.shape.is_some() {
                            j == 0 && !keeps_arg(modes, callee, 0)
                        } else {
                            modes.of(callee).is_some_and(|m| m.get(j) == Some(&ParamMode::Mutate))
                        }
                    };
                    let mut add: Vec<LocalId> = args
                        .iter()
                        .enumerate()
                        .filter(|(j, _)| into(*j))
                        .filter_map(|(_, a)| uses::operand_local(a))
                        .map(|a| frame.place(a).root)
                        .collect();
                    add.extend(uses::stmt_def(stmt).filter(|d| holds(*d)));
                    out.extend(add);
                }
                MirStmtKind::Store { addr, value: MirOperand::Local(v), .. } if out.contains(v) => {
                    out.insert(frame.place(*addr).root);
                }
                _ => {
                    if let Some(d) = uses::stmt_def(stmt).filter(|d| !out.contains(d) && holds(*d)) {
                        if from_holder() {
                            out.insert(d);
                        }
                    }
                }
            }
        }
        if out.len() == before {
            return out;
        }
    }
}

/// The blocks a path leaving `start` reaches, `start` itself only through a
/// loop.
fn reached_from(func: &crate::MirFunction, start: BlockId) -> HashSet<BlockId> {
    let mut seen = HashSet::new();
    let block = |id: BlockId| func.blocks.iter().find(|b| b.id == id);
    let mut work: Vec<BlockId> = block(start).map(|b| cfg::successors(&b.terminator)).unwrap_or_default();
    while let Some(id) = work.pop() {
        if seen.insert(id) {
            work.extend(block(id).map(|b| cfg::successors(&b.terminator)).unwrap_or_default());
        }
    }
    seen
}

/// What is live where each block ends.
fn live_out_of(frame: &Frame) -> HashMap<BlockId, HashSet<LocalId>> {
    let func = frame.func;
    let mut live_in: HashMap<BlockId, HashSet<LocalId>> = HashMap::new();
    let mut live_out: HashMap<BlockId, HashSet<LocalId>> = HashMap::new();
    loop {
        let mut changed = false;
        for block in func.blocks.iter().rev() {
            let mut out: HashSet<LocalId> = HashSet::new();
            for s in cfg::successors(&block.terminator) {
                out.extend(live_in.get(&s).into_iter().flatten().copied());
            }
            let mut live = out.clone();
            live.extend(uses::terminator_uses(&block.terminator));
            for stmt in block.statements.iter().rev() {
                if let Some(d) = uses::stmt_def(stmt) {
                    live.remove(&d);
                }
                live.extend(uses::stmt_uses(stmt));
            }
            if live_in.get(&block.id) != Some(&live) {
                live_in.insert(block.id, live);
                changed = true;
            }
            live_out.insert(block.id, out);
        }
        if !changed {
            return live_out;
        }
    }
}
