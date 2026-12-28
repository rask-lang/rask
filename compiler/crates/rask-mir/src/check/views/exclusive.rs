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

use super::{tasks, Frame, Program};
use crate::analysis::{cfg, uses};
use super::limits::can_hold;
use crate::check::{keeps_arg, Finding, Modes};
use crate::{BlockId, LocalId, MirOperand, MirRValue, MirStmtKind};
use rask_ast::ty::ParamMode;

pub(super) fn check(frame: &Frame, program: &Program, modes: &Modes) -> Vec<Finding> {
    let func = frame.func;
    let written = |closure: LocalId| -> HashSet<LocalId> {
        tasks::footprint(frame, program, closure).0.into_iter().map(|r| r.root).collect()
    };
    let ty_of = |l: LocalId| func.locals.iter().chain(&func.params).find(|x| x.id == l).map(|x| &x.ty);
    // The named variable a `mutate` argument lends.
    let lent = |a: &MirOperand| {
        let MirOperand::Local(a) = a else { return None };
        let r = frame.region(*a).map(|r| r.root).unwrap_or_else(|| frame.place(*a).root);
        frame.name_of(r).map(|_| r)
    };
    let creates: Vec<(LocalId, rask_ast::Span, HashSet<LocalId>, bool)> = func
        .blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|s| match &s.kind {
            MirStmtKind::ClosureCreate { dst, .. } => Some((*dst, s.span, written(*dst), false)),
            MirStmtKind::Call { dst: Some(dst), func: callee, args }
                if callee.shape.is_none() && ty_of(*dst).and_then(can_hold) == Some(false) =>
            {
                let mutate = modes.get(&callee.name)?;
                let held: HashSet<LocalId> = args
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| mutate.get(*j) == Some(&ParamMode::Mutate))
                    .filter_map(|(_, a)| lent(a))
                    .collect();
                Some((*dst, s.span, held, true))
            }
            _ => None,
        })
        .collect();
    let mut live_out: Option<HashMap<BlockId, HashSet<LocalId>>> = None;
    let mut found = Vec::new();
    for (closure, captured_at, held, lent_by_call) in creates {
        if held.is_empty() {
            continue;
        }
        let holders = copies_of(frame, modes, closure);
        let live_out = live_out.get_or_insert_with(|| live_out_of(frame));
        let holder = holders
            .iter()
            .filter_map(|h| frame.name_of(*h))
            .next()
            .unwrap_or_else(|| "the closure".to_string());
        'blocks: for block in &func.blocks {
            let mut live = live_out.get(&block.id).cloned().unwrap_or_default();
            live.extend(uses::terminator_uses(&block.terminator));
            // Backwards, so `live` is what is live after each statement.
            let mut hits = Vec::new();
            for stmt in block.statements.iter().rev() {
                let def = uses::stmt_def(stmt);
                let used = uses::stmt_uses(stmt);
                let holding = def.map_or(true, |d| !holders.contains(&d))
                    && (holders.iter().any(|h| live.contains(h)) || used.iter().any(|u| holders.contains(u)));
                // What the lending call runs itself, such as handing back the
                // loan on `mutate v[1]`'s element, isn't a second name.
                let own = stmt.span.start >= captured_at.start && stmt.span.end <= captured_at.end;
                if holding && !own {
                    let touched = used.iter().copied().chain(def).find(|l| held.contains(l));
                    if let Some(var) = touched {
                        let second_closure = match &stmt.kind {
                            MirStmtKind::ClosureCreate { dst, .. } => written(*dst).contains(&var),
                            _ => false,
                        };
                        hits.push((var, second_closure, stmt.span));
                    }
                }
                if let Some(d) = def {
                    live.remove(&d);
                }
                live.extend(used);
            }
            // The first in the block; one report per holder, since every
            // later access is the same mistake.
            if let Some((var, second_closure, at)) = hits.pop() {
                let name = frame.name_of(var).unwrap_or_else(|| "a captured value".to_string());
                found.push(Finding::CaptureHeld { name, holder: holder.clone(), captured_at, second_closure, lent_by_call, at });
                break 'blocks;
            }
        }
    }
    found
}

/// `closure` and every local a plain copy of it reaches, and every closure
/// a call built keeping one of those: `upto(mutate c).filter(…)` runs the
/// sequence it kept each time it runs.
fn copies_of(frame: &Frame, modes: &Modes, closure: LocalId) -> HashSet<LocalId> {
    let func = frame.func;
    let ty_of = |l: LocalId| func.locals.iter().chain(&func.params).find(|x| x.id == l).map(|x| &x.ty);
    let mut out = HashSet::from([closure]);
    loop {
        let before = out.len();
        for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
            match &stmt.kind {
                MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(s)) } if out.contains(s) => {
                    out.insert(*dst);
                }
                MirStmtKind::Call { dst: Some(dst), func: callee, args }
                    if ty_of(*dst).and_then(can_hold) == Some(false)
                        && args.iter().enumerate().any(|(j, a)| {
                            matches!(a, MirOperand::Local(l) if out.contains(l)) && keeps_arg(modes, callee, j)
                        }) =>
                {
                    out.insert(*dst);
                }
                _ => {}
            }
        }
        if out.len() == before {
            return out;
        }
    }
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
