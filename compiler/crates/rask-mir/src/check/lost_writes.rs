// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! A task that carries its captures works on its own copy of each, and the
//! copy dies with the task (conc.async/S4). A write to one that nothing in
//! the task reads back goes nowhere: `spawn { count += 1 }` and a
//! `println("{count}")` after it prints what `count` started as.
//!
//! "Reads back" means a use that does something. In
//! `for i in 0..10 { total += i }` every write is read by the next
//! iteration, but only to make another write nothing reads, so the whole
//! chain is lost. That is faint-variable analysis rather than plain
//! liveness: a local is live after a pure assignment's operands only when
//! the assigned local is live itself.

use std::collections::{HashMap, HashSet};

use rask_ast::Span;

use crate::analysis::{cfg, uses};
use crate::{BlockId, CaptureAccess, LocalId, MirFunction, MirStmtKind};

/// The writes in a closure body to a capture it holds by value that nothing
/// after them reads, by the capture's name.
pub fn lost_writes(func: &MirFunction) -> Vec<(String, Span)> {
    let copies: HashSet<LocalId> = func
        .blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|s| match &s.kind {
            MirStmtKind::LoadCapture { dst, access: CaptureAccess::Taken | CaptureAccess::Owned, .. } => Some(*dst),
            _ => None,
        })
        .collect();
    if copies.is_empty() {
        return Vec::new();
    }
    let live_out = faint_live_out(func);
    let mut out = Vec::new();
    for block in &func.blocks {
        let mut live = live_out.get(&block.id).cloned().unwrap_or_default();
        uses::terminator_uses(&block.terminator).into_iter().for_each(|u| {
            live.insert(u);
        });
        for stmt in block.statements.iter().rev() {
            if let MirStmtKind::Assign { dst, .. } = &stmt.kind {
                if copies.contains(dst) && !live.contains(dst) {
                    if let Some(name) = func.locals.iter().find(|l| l.id == *dst).and_then(|l| l.name.clone()) {
                        out.push((name, stmt.span));
                    }
                }
            }
            step(stmt, &mut live);
        }
    }
    out.sort_by_key(|(_, at)| (at.start, at.end));
    out.dedup();
    out
}

/// One statement, backwards. A pure assignment to a dead local reads
/// nothing that matters; anything else reads all it uses.
fn step(stmt: &crate::MirStmt, live: &mut HashSet<LocalId>) {
    if let MirStmtKind::Assign { dst, .. } = &stmt.kind {
        if live.remove(dst) {
            live.extend(uses::stmt_uses(stmt));
        }
        return;
    }
    if let Some(d) = uses::stmt_def(stmt) {
        live.remove(&d);
    }
    live.extend(uses::stmt_uses(stmt));
}

fn faint_live_out(func: &MirFunction) -> HashMap<BlockId, HashSet<LocalId>> {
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
                step(stmt, &mut live);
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
