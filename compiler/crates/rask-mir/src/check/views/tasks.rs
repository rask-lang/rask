// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! A task that borrows its frame runs beside the code between its spawn and
//! its join (conc.async/B2). A place one side writes, the other may not
//! touch: `count += 1` in the task and `println("{count}")` before the join
//! race.
//!
//! The task's side is its block's summary, what it reads and writes through
//! the variables it captured by reference. The other side is each statement
//! from the spawn up to the one that takes the handle.

use std::collections::{BTreeSet, HashMap, HashSet};

use super::{Frame, Program, Reach, Region, Through, Wrote};
use crate::analysis::uses;
use crate::check::{keeps_arg, Finding, Loaner, Modes};
use crate::{BlockId, Callee, FuncId, LocalId, MirFunction, MirTerminatorKind, MirOperand, MirRValue, MirStmt, MirStmtKind, MirType};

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
                .refills(stmt, &program.replaces, Reach::May)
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
            // `discard v` frees `v` in place, and `let a = v` (or `let a =
            // if c { v } else { w }`) hands it to a name the task doesn't
            // know: either ends it for the task as much as a write.
            if let MirStmtKind::Drop { local } = &stmt.kind {
                writes.push(frame.written(*local, 0, u32::MAX));
            }
            for v in frame.gives_whole(stmt, modes).into_iter().chain(frame.takes_out(stmt, modes)) {
                if func.moving_locals.contains_key(&v) {
                    writes.push(frame.written(v, 0, u32::MAX));
                }
            }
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
/// it captured, at any depth. A task handed `pulse` may call it. A name
/// that may hold one of several closures stands for all of them.
pub(super) fn footprint_closures(frame: &Frame, closure: LocalId) -> Vec<LocalId> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut work = vec![closure];
    while let Some(c) = work.pop() {
        if !seen.insert(c) {
            continue;
        }
        if let Some(choices) = frame.fn_choices.get(&c) {
            work.extend(choices.iter().copied());
            continue;
        }
        let Some(&(_, captures)) = frame.closure_fn.get(&c) else { continue };
        out.push(c);
        work.extend(captures.iter().map(|c| c.local_id).filter(|l| frame.closure_fn.contains_key(l) || frame.fn_choices.contains_key(l)));
    }
    out
}

/// What those closures write and read of the variables they captured by
/// reference.
pub(super) fn footprint(frame: &Frame, program: &Program, closure: LocalId) -> (Vec<Region>, Vec<Region>) {
    let mut reads = Vec::new();
    for c in footprint_closures(frame, closure) {
        let (body, captures) = frame.closure_fn[&c];
        reads.extend(
            program.reads.get(&body).into_iter().flatten().filter_map(|&(via, block, off, len)| by_ref(frame, captures, via, block, off, len)),
        );
        // A captured `[T]` is an address into what it was cut from, so the
        // body may read all of that.
        reads.extend(captures.iter().filter_map(|c| frame.view_target(c.local_id)));
    }
    (footprint_writes(frame, &program.replaces, closure), reads)
}

/// The writes half of `footprint`.
pub(super) fn footprint_writes(frame: &Frame, replaces: &super::Replaces, closure: LocalId) -> Vec<Region> {
    let mut writes = Vec::new();
    for c in footprint_closures(frame, closure) {
        let (body, captures) = frame.closure_fn[&c];
        writes.extend(
            replaces
                .get(&body)
                .into_iter()
                .flatten()
                .filter_map(|&(via, block, off, len, _)| by_ref(frame, captures, via, block, off, len)),
        );
    }
    writes
}

/// The frame's bytes a closure body reaches through a capture it holds by
/// reference.
fn by_ref(frame: &Frame, captures: &[crate::ClosureCapture], via: Through, block: super::Blocks, off: u32, len: u32) -> Option<Region> {
    match via {
        Through::Capture(k) => captures.iter().find(|c| c.by_ref && c.offset == k).map(|c| frame.handed(c.local_id, block, off, len)),
        Through::Param(_) => None,
    }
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

/// The function values in `func` nothing here can read: one from a field,
/// an element or a call's answer, or a copy of one. A closure literal, a
/// named function (lowered to one), a parameter and a capture are read
/// where they come from: a parameter at each call (B4), a capture in the
/// frame that made the closure.
///
/// A call of a `fresh` function that passes only numbers and strings is
/// read too: its answer is a closure that call just built, holding nothing
/// another thread could reach (`"ab".chars()`, #2813). Two such calls build
/// two closures, so only the one call's closure, or a copy of it, on both
/// sides is the same closure twice (#2926).
pub(super) struct FnValues {
    pub opaque: HashSet<LocalId>,
    /// A fresh call's answer and each copy of it, to that answer.
    pub fresh: HashMap<LocalId, LocalId>,
    /// A fresh call's answer whose arguments aren't all plain values but
    /// hold no function value bare (`m.keys()`), and each copy of it, to
    /// those arguments. The closure was built from them and runs nothing
    /// else, so it reaches what they reach and no more (#3034).
    pub made_of: HashMap<LocalId, Vec<LocalId>>,
}

impl FnValues {
    /// `l`, and what the fresh closure it holds was built from, at any depth.
    pub fn parts(&self, l: LocalId) -> Vec<LocalId> {
        let mut out = vec![l];
        let mut i = 0;
        while i < out.len() {
            for &a in self.made_of.get(&out[i]).into_iter().flatten() {
                if !out.contains(&a) {
                    out.push(a);
                }
            }
            i += 1;
        }
        out
    }
}

pub(super) fn fn_values(func: &MirFunction, fresh: &HashSet<FuncId>) -> FnValues {
    let is_fn = |l: LocalId| matches!(func.local_ty(l), Some(MirType::FuncPtr(_)));
    let plain = |a: &MirOperand| match a {
        MirOperand::Local(l) => !func.local_boxes.contains(l) && func.local_ty(*l).is_some_and(plain_value),
        _ => true,
    };
    let mut copies: Vec<(LocalId, LocalId)> = Vec::new();
    let mut opaque = HashSet::new();
    let mut made_here: Vec<LocalId> = Vec::new();
    let mut made_of: HashMap<LocalId, Vec<LocalId>> = HashMap::new();
    for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
        let Some(d) = uses::stmt_def(stmt).filter(|d| is_fn(*d)) else { continue };
        match &stmt.kind {
            MirStmtKind::ClosureCreate { .. } | MirStmtKind::LoadCapture { .. } => {}
            MirStmtKind::Call { func: f, args, .. }
                if matches!(f.callee, Callee::Func(id) if fresh.contains(&id)) && args.iter().all(plain) =>
            {
                made_here.push(d)
            }
            // A fresh body calls no function value it reads out of its
            // arguments, only ones passed bare, so those keep the answer
            // opaque (`twice(f)`). So does a `Local` box: the closure holds
            // it, and only one thread may.
            MirStmtKind::Call { func: f, args, .. }
                if matches!(f.callee, Callee::Func(id) if fresh.contains(&id))
                    && !args.iter().filter_map(uses::operand_local).any(|l| func.local_boxes.contains(&l) || is_fn(l)) =>
            {
                made_of.insert(d, args.iter().filter_map(uses::operand_local).collect());
            }
            MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(s)), .. } => copies.push((d, *s)),
            MirStmtKind::Call { func: f, args, .. } if f.shape.is_some_and(|sh| sh.copies_receiver()) => {
                match args.first() {
                    Some(MirOperand::Local(s)) => copies.push((d, *s)),
                    _ => {
                        opaque.insert(d);
                    }
                }
            }
            _ => {
                opaque.insert(d);
            }
        }
    }
    let mut fresh_of: HashMap<LocalId, LocalId> = made_here.iter().map(|&d| (d, d)).collect();
    loop {
        let before = (opaque.len(), fresh_of.len(), made_of.len());
        for &(d, s) in &copies {
            if opaque.contains(&s) {
                opaque.insert(d);
            }
            if let Some(&root) = fresh_of.get(&s) {
                fresh_of.entry(d).or_insert(root);
            }
            if let Some(parts) = made_of.get(&s).cloned() {
                made_of.entry(d).or_insert(parts);
            }
        }
        if (opaque.len(), fresh_of.len(), made_of.len()) == before {
            return FnValues { opaque, fresh: fresh_of, made_of };
        }
    }
}

/// The fresh calls' closures these locals are, or that closures among
/// them captured at any depth.
pub(super) fn fresh_named(frame: &Frame, values: &FnValues, locals: impl IntoIterator<Item = LocalId>) -> HashSet<LocalId> {
    let mut out = HashSet::new();
    for l in locals {
        let reached = if frame.closure_fn.contains_key(&l) {
            footprint_closures(frame, l).into_iter().flat_map(|c| frame.closure_fn[&c].1.iter().map(|cap| cap.local_id)).collect()
        } else {
            vec![l]
        };
        out.extend(reached.into_iter().filter_map(|r| values.fresh.get(&r).copied()));
    }
    out
}

/// A value with no function value or box anywhere in it: a number or a
/// string. A closure built from these holds nothing another thread shares.
fn plain_value(ty: &MirType) -> bool {
    matches!(
        ty,
        MirType::Bool
            | MirType::I8
            | MirType::I16
            | MirType::I32
            | MirType::I64
            | MirType::I128
            | MirType::U8
            | MirType::U16
            | MirType::U32
            | MirType::U64
            | MirType::U128
            | MirType::F32
            | MirType::F64
            | MirType::Char
            | MirType::Buffer
    )
}

/// The functions that answer only closures they build themselves, from
/// their parameters, with bodies that use no function value nothing here
/// can read; and, per function, the first statement that uses one
/// (`Program::opaque_fn_use`). The two feed each other, so both grow from
/// nothing until neither changes.
pub(super) fn fresh_and_opaque(fns: &[MirFunction]) -> (HashSet<FuncId>, HashMap<FuncId, crate::Span>) {
    let mut fresh = HashSet::new();
    loop {
        let opaque_use: HashMap<FuncId, crate::Span> = fns
            .iter()
            .filter_map(|f| {
                let opaque = fn_values(f, &fresh).opaque;
                let at = f.blocks.iter().flat_map(|b| &b.statements).find(|s| uses::stmt_uses(s).iter().any(|u| opaque.contains(u)))?.span;
                Some((f.id, at))
            })
            .collect();
        let next: HashSet<FuncId> = fns
            .iter()
            .filter(|f| !opaque_use.contains_key(&f.id) && builds_what_it_answers(f, &opaque_use))
            .map(|f| f.id)
            .collect();
        if next == fresh {
            return (fresh, opaque_use);
        }
        fresh = next;
    }
}

/// Every `return` hands back a closure made in this body (or a copy of
/// one), capturing no box, whose own body uses no unreadable function value,
/// from a function that takes no `mutate` parameter.
fn builds_what_it_answers(f: &MirFunction, opaque_use: &HashMap<FuncId, crate::Span>) -> bool {
    // A `mutate` parameter is the caller's slot: a closure capturing it
    // writes the caller's value, so two closures from two calls share it.
    if !matches!(f.ret_ty, MirType::FuncPtr(_)) || f.blocks.is_empty() || f.param_modes.contains(&rask_ast::ty::ParamMode::Mutate) {
        return false;
    }
    let mut defs: HashMap<LocalId, Vec<&MirStmtKind>> = HashMap::new();
    for stmt in f.blocks.iter().flat_map(|b| &b.statements) {
        if let Some(d) = uses::stmt_def(stmt) {
            defs.entry(d).or_default().push(&stmt.kind);
        }
    }
    let mut seen = HashSet::new();
    let mut built = |start: LocalId| {
        let mut work = vec![start];
        while let Some(l) = work.pop() {
            if !seen.insert(l) {
                continue;
            }
            if f.params.iter().any(|p| p.id == l) {
                return false;
            }
            let Some(kinds) = defs.get(&l) else { return false };
            for kind in kinds {
                match kind {
                    MirStmtKind::ClosureCreate { func, captures, .. } => {
                        if opaque_use.contains_key(func) || captures.iter().any(|c| f.local_boxes.contains(&c.local_id)) {
                            return false;
                        }
                    }
                    MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(s)), .. } => work.push(*s),
                    _ => return false,
                }
            }
        }
        true
    };
    let mut any = false;
    for block in &f.blocks {
        match &block.terminator.kind {
            MirTerminatorKind::Return { value } | MirTerminatorKind::CleanupReturn { value, .. } => match value {
                Some(MirOperand::Local(r)) if built(*r) => any = true,
                _ => return false,
            },
            _ => {}
        }
    }
    any
}

/// What a closure names that only one thread may use, at any depth of
/// the closures it captured: a `Local` box it captured, or a function value
/// nothing here can read. The flag says it's a function value.
pub(super) fn closure_bound(frame: &Frame, program: &Program, opaque: &HashSet<LocalId>, closure: LocalId) -> Option<(String, bool)> {
    let func = frame.func;
    for c in footprint_closures(frame, closure) {
        let (body, captures) = frame.closure_fn[&c];
        for cap in captures.iter() {
            let l = cap.local_id;
            if func.local_boxes.contains(&l) {
                return Some((frame.name_of(l).unwrap_or_default(), false));
            }
            if opaque.contains(&l) {
                return Some((frame.name_of(l).unwrap_or_default(), true));
            }
        }
        if program.opaque_fn_use.contains_key(&body) {
            return Some((String::new(), true));
        }
    }
    None
}

/// A borrowing task and the code beside it may not both name a `Local`
/// box, which takes no lock, or a function value nothing here can read,
/// which may be the same closure on both sides, or one fresh call's
/// closure, which is; nor may one side name one while the other reaches a
/// rack (conc.async/B3). Two sides that only reach a rack are
/// `graph::check`'s.
pub(super) fn bound_sides(frame: &Frame, program: &Program) -> Vec<Finding> {
    let func = frame.func;
    let values = fn_values(func, &program.fresh_closures);
    let opaque = &values.opaque;
    let reaches = |l: LocalId| func.graph_locals.contains(&l) || func.rack_locals.contains(&l) || func.local_ty(l).is_some_and(|t| program.edges.reaches(t));
    let mut found = Vec::new();
    for task in &func.borrowing_tasks {
        if !frame.closure_fn.contains_key(&task.closure) {
            continue;
        }
        let mine = closure_bound(frame, program, opaque, task.closure);
        let mine_fresh = fresh_named(frame, &values, [task.closure]);
        let task_graph = footprint_closures(frame, task.closure)
            .into_iter()
            .flat_map(|c| frame.closure_fn[&c].1.iter().map(|cap| cap.local_id))
            .flat_map(|l| values.parts(l))
            .find(|l| reaches(*l));
        if mine.is_none() && task_graph.is_none() && mine_fresh.is_empty() {
            continue;
        }
        for stmt in beside(frame, task.handle) {
            let used: Vec<LocalId> = uses::stmt_uses(stmt).into_iter().flat_map(|l| values.parts(l)).collect();
            // Releasing a closure runs none of it; calling it or handing it
            // on reaches what it captured (#2220).
            let releases = matches!(
                stmt.kind,
                MirStmtKind::ClosureDrop { .. } | MirStmtKind::Drop { .. } | MirStmtKind::RcInc { .. } | MirStmtKind::RcDec { .. }
            );
            let shared_fresh = if releases { None } else { fresh_named(frame, &values, used.iter().copied()).into_iter().find(|f| mine_fresh.contains(f)) };
            if let Some(f) = shared_fresh {
                let name = frame.name_of(f).unwrap_or_default();
                found.push(Finding::SideBound { name: name.clone(), at: stmt.span, other: name, other_at: task.at, function_value: true });
                break;
            }
            let theirs = used.iter().find_map(|&l| {
                if func.local_boxes.contains(&l) {
                    Some((frame.name_of(l).unwrap_or_default(), false))
                } else if opaque.contains(&l) {
                    Some((frame.name_of(l).unwrap_or_default(), true))
                } else if frame.closure_fn.contains_key(&l) && !releases {
                    closure_bound(frame, program, opaque, l)
                } else {
                    None
                }
            });
            let their_graph = used.iter().copied().find(|l| reaches(*l));
            let graph_name = |l: LocalId| (frame.name_of(l).unwrap_or_default(), false);
            let pair = match (&mine, &theirs) {
                (Some(m), Some(t)) => Some((t.clone(), m.clone())),
                (Some(m), None) => their_graph.map(|g| (graph_name(g), m.clone())),
                (None, Some(t)) => task_graph.map(|g| (t.clone(), graph_name(g))),
                (None, None) => None,
            };
            if let Some(((name, f1), (other, f2))) = pair {
                found.push(Finding::SideBound { name, at: stmt.span, other, other_at: task.at, function_value: f1 || f2 });
                break;
            }
        }
    }
    found
}

/// A task that carries its captures, and every closure value it captured,
/// runs on copies: a write to one that the closure never reads back is
/// lost when the task ends (conc.async/S4).
pub(super) fn lost_writes(frame: &Frame, program: &Program) -> Vec<Finding> {
    let mut found = Vec::new();
    for task in &frame.func.carrying_tasks {
        for c in footprint_closures(frame, task.closure) {
            let body = frame.closure_fn[&c].0;
            for (name, at) in program.lost_writes.get(&body).into_iter().flatten() {
                found.push(Finding::TaskWriteLost { name: name.clone(), at: *at, spawn_at: task.at });
            }
        }
    }
    found
}

/// A task that leaves its block may not take a link or a `Local` box with
/// it, however deep, nor call a closure that captured one: a link writes
/// its node and a `Local` box takes no lock, so two tasks would race
/// (mem.ownership/T2, conc.sync/SH7). A joined task borrows its frame, and
/// `bound_sides` judges what it names.
pub(super) fn task_bound(frame: &Frame, program: &Program) -> Vec<Finding> {
    let func = frame.func;
    let mut found = Vec::new();
    for task in &func.carrying_tasks {
        if !frame.closure_fn.contains_key(&task.closure) {
            continue;
        }
        for c in footprint_closures(frame, task.closure) {
            let (body, captures) = frame.closure_fn[&c];
            for cap in captures.iter() {
                let Some(var) = func.task_bound.get(&cap.local_id) else { continue };
                let Some(name) = frame.name_of(cap.local_id) else { continue };
                let at = program.capture_uses.get(&body).and_then(|u| u.get(&cap.offset)).copied().unwrap_or(task.at);
                let finding = Finding::TaskBoundSent { name, var: var.clone(), at };
                if !found.contains(&finding) {
                    found.push(finding);
                }
            }
        }
    }
    found
}

/// Conversions to `any I` the value's type rules out: a plain `any I` may
/// cross tasks (type.interfaces/TR17), and its release consumes nothing
/// (TR19).
pub(super) fn refused_boxes(frame: &Frame) -> Vec<Finding> {
    frame
        .func
        .refused_boxes
        .iter()
        .map(|b| match &b.why {
            crate::BoxRefused::TaskBound(var) => Finding::TaskBoundBoxed { interface: b.interface.clone(), var: var.clone(), at: b.at },
            crate::BoxRefused::Linear { ty, consumer } => Finding::LinearBoxed {
                interface: b.interface.clone(),
                ty: ty.clone(),
                consumer: consumer.clone(),
                at: b.at,
            },
        })
        .collect()
}

/// Where a closure body first uses each capture, by environment offset.
pub(super) fn capture_uses(func: &MirFunction) -> std::collections::HashMap<u32, rask_ast::Span> {
    let stmts = || func.blocks.iter().flat_map(|b| &b.statements);
    let mut out = std::collections::HashMap::new();
    for s in stmts() {
        let MirStmtKind::LoadCapture { dst, offset, .. } = &s.kind else { continue };
        let first = stmts()
            .filter(|u| u.span.end > u.span.start && uses::stmt_uses(u).contains(dst))
            .map(|u| u.span)
            .min_by_key(|at| (at.start, at.end));
        if let Some(at) = first {
            out.entry(*offset).or_insert(at);
        }
    }
    out
}

/// A task that leaves its block carries what it names, and a value this
/// frame only borrows isn't its to carry: the task would read it after its
/// owner freed it (conc.async/S5).
pub(super) fn carried_loans(frame: &Frame, program: &Program) -> Vec<Finding> {
    let func = frame.func;
    let mut found = Vec::new();
    for task in &func.carrying_tasks {
        let body = frame.closure_fn.get(&task.closure).map(|c| c.0);
        for &(offset, src) in &task.sources {
            let instance_ty = func
                .declared_params
                .iter()
                .find(|d| d.local == src && d.declared != rask_check::CopyVerdict::Move && !taken(func, src))
                .and_then(|d| d.moves_here.clone());
            let Some(lender) = loaner(func, src).or(instance_ty.as_ref().map(|_| Loaner::Caller)) else { continue };
            let Some(name) = func.locals.get(src).and_then(|l| l.name.clone()) else { continue };
            let at = body
                .and_then(|b| program.capture_uses.get(&b))
                .and_then(|u| u.get(&offset))
                .copied()
                .unwrap_or(task.at);
            found.push(Finding::TaskCarriesLoan { name, at, lender, instance_ty });
        }
    }
    found
}

/// `l` is a parameter declared `take`.
fn taken(func: &MirFunction, l: LocalId) -> bool {
    let i = func.params.iter().position(|p| p.id == l);
    i.and_then(|i| func.param_modes.get(i)).is_some_and(|m| *m == rask_ast::ty::ParamMode::Take)
}

fn loaner(func: &MirFunction, l: LocalId) -> Option<Loaner> {
    if let Some(d) = func.declared_params.iter().find(|d| d.local == l) {
        // A `T` is Copy for some instances and not others: the call that
        // fixes `T` decides, not this body.
        if d.declared == rask_check::CopyVerdict::Unknown {
            return None;
        }
        let i = func.params.iter().position(|p| p.id == l)?;
        let mode = func.param_modes.get(i).copied().unwrap_or(rask_ast::ty::ParamMode::Borrow);
        return (mode != rask_ast::ty::ParamMode::Take).then_some(Loaner::Caller);
    }
    if let Some(h) = func.loop_items.iter().find(|h| h.local == l) {
        return Some(Loaner::Loop(h.collection.clone()));
    }
    // A capture of what the enclosing frame was lent: a sequence loop's body
    // and a closure are functions of their own, so a lent parameter or loop
    // item reaches them as a capture (#2549).
    if let Some(d) = func.borrowed_captures.iter().find(|c| c.local == l).and_then(|c| c.param.as_ref()) {
        if d.declared == rask_check::CopyVerdict::Unknown {
            return None;
        }
        return Some(match &d.lent_by {
            Some((seq, _)) => Loaner::Loop(seq.clone()),
            None => Loaner::Caller,
        });
    }
    // `if s.c? as c` with `s` lent: `c` is as lent as `s` is (#2238).
    if func.parts.iter().any(|p| p.local == l) {
        return match crate::check::lender(func, l, true)? {
            crate::check::Lender::Part { from, .. } => Some(Loaner::Part(from)),
            crate::check::Lender::LoopItem { collection, .. } => Some(Loaner::Loop(collection)),
            crate::check::Lender::With { collection, .. } => Some(Loaner::With(collection)),
            _ => None,
        };
    }
    func.holds.iter().find(|h| h.bindings.iter().any(|(b, _)| *b == l)).map(|h| match h.form {
        crate::HoldForm::With => Loaner::With(h.collection.clone()),
        _ => Loaner::Loop(h.collection.clone()),
    })
}
