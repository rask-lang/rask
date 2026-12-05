// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! A task that borrows its frame runs beside the code between its spawn and
//! its join (conc.async/B2). A place one side writes, the other may not
//! touch: `count += 1` in the task and `println("{count}")` before the join
//! race.
//!
//! The task's side is its block's summary, what it reads and writes through
//! the variables it captured by reference. The other side is each statement
//! from the spawn up to the one that takes the handle.

use std::collections::{BTreeSet, HashSet};

use super::{Frame, Program, Region, Through, Wrote};
use crate::analysis::uses;
use crate::check::{keeps_arg, Finding, Modes};
use crate::{BlockId, LocalId, MirOperand, MirRValue, MirStmt, MirStmtKind};

pub(super) fn check(frame: &Frame, program: &Program, modes: &Modes) -> Vec<Finding> {
    let func = frame.func;
    let mut found = Vec::new();
    for task in &func.borrowing_tasks {
        let (task_writes, task_reads) = footprint(frame, program, task.closure);
        if task_writes.is_empty() && task_reads.is_empty() {
            continue;
        }
        let mut reported: BTreeSet<LocalId> = BTreeSet::new();
        for stmt in beside(frame, task.handle) {
            let mut writes: Vec<Region> = frame
                .refills(stmt, &program.replaces)
                .into_iter()
                .chain(frame.element_writes(stmt, &program.replaces))
                .chain(frame.resizes(stmt, &program.replaces).into_iter().map(|(r, ..)| r))
                .chain(frame.element_stores(stmt))
                .chain(
                    frame
                        .through_call(&program.replaces, stmt)
                        .filter(|(_, w, _)| *w == Wrote::ElementBytes)
                        .map(|(r, ..)| r)
                        .collect::<Vec<_>>(),
                )
                .collect();
            let mut reads = frame.reads(stmt, &program.reads, &program.bodies);
            if let MirStmtKind::Call { dst, func: callee, args } = &stmt.kind {
                // Handing a value on ends it for the task as much as a write.
                for (j, a) in args.iter().enumerate() {
                    if let (MirOperand::Local(a), true) = (a, keeps_arg(modes, callee, j)) {
                        writes.push(frame.written(*a, 0, u32::MAX));
                    }
                }
                // A second task spawned here runs beside this one too.
                if let Some(other) = func.borrowing_tasks.iter().find(|t| Some(t.handle) == *dst) {
                    let (w, r) = footprint(frame, program, other.closure);
                    writes.extend(w);
                    reads.extend(r);
                }
                // A closure handed to a call may run there (B4).
                for a in args {
                    if let MirOperand::Local(a) = a {
                        if frame.closure_fn.contains_key(a) && func.borrowing_tasks.iter().all(|t| t.closure != *a) {
                            let (w, r) = footprint(frame, program, *a);
                            writes.extend(w);
                            reads.extend(r);
                        }
                    }
                }
            }
            let mut conflict = None;
            for w in &writes {
                if let Some(t) = task_writes.iter().find(|t| t.overlaps(*w)) {
                    conflict = Some((t.root, stmt.span, true, task.at));
                    break;
                }
                if let Some(t) = task_reads.iter().find(|t| t.overlaps(*w)) {
                    conflict = Some((t.root, stmt.span, false, task.at));
                    break;
                }
            }
            if conflict.is_none() {
                if let Some(t) = task_writes.iter().find(|t| reads.iter().any(|r| r.overlaps(**t))) {
                    conflict = Some((t.root, task.at, false, stmt.span));
                }
            }
            let Some((root, at, other_writes, other_at)) = conflict else { continue };
            if reported.insert(root) {
                let name = frame.name_of(root).unwrap_or_else(|| "a captured value".to_string());
                found.push(Finding::SideConflict { name, at, other_writes, other_at });
            }
        }
    }
    found
}

/// The closures that may run when `closure` does: itself, and every closure
/// it captured, at any depth. A task handed `pulse` may call it.
pub(super) fn footprint_closures(frame: &Frame, closure: LocalId) -> Vec<LocalId> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut work = vec![closure];
    while let Some(c) = work.pop() {
        if !seen.insert(c) {
            continue;
        }
        let Some(&(_, captures)) = frame.closure_fn.get(&c) else { continue };
        out.push(c);
        work.extend(captures.iter().map(|c| c.local_id).filter(|l| frame.closure_fn.contains_key(l)));
    }
    out
}

/// What those closures write and read of the variables they captured by
/// reference.
pub(super) fn footprint(frame: &Frame, program: &Program, closure: LocalId) -> (Vec<Region>, Vec<Region>) {
    let mut writes = Vec::new();
    let mut reads = Vec::new();
    for c in footprint_closures(frame, closure) {
        let (body, captures) = frame.closure_fn[&c];
        let through = |via: Through, off: u32, len: u32| match via {
            Through::Capture(k) => {
                captures.iter().find(|c| c.by_ref && c.offset == k).map(|c| frame.written(c.local_id, off, len))
            }
            Through::Param(_) => None,
        };
        writes.extend(program.replaces.get(body).into_iter().flatten().filter_map(|&(via, off, len, _)| through(via, off, len)));
        reads.extend(program.reads.get(body).into_iter().flatten().filter_map(|&(via, off, len)| through(via, off, len)));
    }
    (writes, reads)
}

/// The statements that run beside the task whose spawn answered `handle`:
/// everything reached from the spawn before a statement uses the handle, or
/// a copy of it, for anything but another copy. That statement is the join.
pub(super) fn beside<'f>(frame: &Frame<'f>, handle: LocalId) -> Vec<&'f MirStmt> {
    let func = frame.func;
    let Some((start, at)) = func.blocks.iter().enumerate().find_map(|(bi, b)| {
        b.statements
            .iter()
            .position(|s| matches!(&s.kind, MirStmtKind::Call { dst: Some(d), .. } if *d == handle))
            .map(|si| (bi, si + 1))
    }) else {
        return Vec::new();
    };
    let index: std::collections::HashMap<BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    let mut handles: HashSet<LocalId> = HashSet::from([handle]);
    let mut out = Vec::new();
    let mut seen: HashSet<usize> = HashSet::new();
    let mut work = vec![(start, at)];
    'blocks: while let Some((bi, from)) = work.pop() {
        let block = &func.blocks[bi];
        for stmt in &block.statements[from..] {
            if let MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(s)) } = &stmt.kind {
                if handles.contains(s) {
                    handles.insert(*dst);
                    continue;
                }
            }
            if uses::stmt_uses(stmt).iter().any(|u| handles.contains(u)) {
                continue 'blocks;
            }
            out.push(stmt);
        }
        if uses::terminator_uses(&block.terminator).iter().any(|u| handles.contains(u)) {
            continue;
        }
        for s in crate::analysis::cfg::successors(&block.terminator) {
            if let Some(&si) = index.get(&s) {
                if seen.insert(si) {
                    work.push((si, 0));
                }
            }
        }
    }
    out
}
