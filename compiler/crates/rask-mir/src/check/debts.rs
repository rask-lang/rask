// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! A plain struct that holds resources owes each one separately
//! (mem.linear/L1). `struct Pair { a: Conn, b: Conn }` gives `p` two debts:
//! `p.a.close()` pays one, giving `p` away whole pays both, and a return
//! with either still unpaid reports it by path.
//!
//! The main check settles the whole variable when any part of it goes on,
//! which is right for a variable that owes as one value. This runs beside
//! it for the variables lowering broke into field debts.

use std::collections::{BTreeSet, HashMap};

use rask_ast::Span;

use super::{Finding, Frame, Place};
use crate::analysis::{cfg, uses};
use crate::{BlockId, LocalId, MirOperand, MirRValue, MirStmt, MirStmtKind, MirTerminatorKind};

/// Debts owed along every path (`all`) and along some (`some`).
#[derive(Clone, Default, PartialEq)]
struct Owed {
    all: BTreeSet<usize>,
    some: BTreeSet<usize>,
}

impl Owed {
    fn owe(&mut self, d: usize) {
        self.all.insert(d);
        self.some.insert(d);
    }

    fn pay(&mut self, d: usize) {
        self.all.remove(&d);
        self.some.remove(&d);
    }

    fn join(&mut self, other: &Owed) -> bool {
        let before = self.clone();
        self.all.retain(|d| other.all.contains(d));
        self.some.extend(other.some.iter().copied());
        *self != before
    }
}

pub(super) fn unpaid(frame: &Frame, index: &HashMap<BlockId, usize>) -> Vec<Finding> {
    let func = frame.func;
    let debts = &func.field_debts;
    if debts.is_empty() {
        return Vec::new();
    }
    let params: BTreeSet<LocalId> = func.params.iter().map(|p| p.id).collect();
    let mut start = Owed::default();
    for (d, debt) in debts.iter().enumerate() {
        if params.contains(&debt.owner) {
            start.owe(d);
        }
    }
    let pay = |owed: &mut Owed, (v, path): &Place| {
        for (d, debt) in debts.iter().enumerate() {
            if debt.owner == *v && debt.path.starts_with(path) {
                owed.pay(d);
            }
        }
    };
    let run = |bi: usize, owed: &mut Owed| {
        let block = &func.blocks[bi];
        for stmt in &block.statements {
            for place in paid(frame, stmt) {
                pay(owed, &place);
            }
            if let Some(def) = uses::stmt_def(stmt) {
                for (d, debt) in debts.iter().enumerate() {
                    if debt.owner == def {
                        owed.owe(d);
                    }
                }
            }
        }
        match &block.terminator.kind {
            MirTerminatorKind::Return { value } | MirTerminatorKind::CleanupReturn { value, .. } => {
                if let Some(place) = value.as_ref().and_then(|op| place_of(frame, op)) {
                    pay(owed, &place);
                }
            }
            _ => {}
        }
        // What the cleanups on the way out give away is paid too.
        if let MirTerminatorKind::CleanupReturn { cleanup_chain, .. } = &block.terminator.kind {
            for &body in cleanup_chain {
                for b in frame.reach(index, body) {
                    let Some(&ci) = index.get(&b) else { continue };
                    for stmt in &func.blocks[ci].statements {
                        for place in paid(frame, stmt) {
                            pay(owed, &place);
                        }
                    }
                }
            }
        }
    };

    let mut entry: Vec<Option<Owed>> = vec![None; func.blocks.len()];
    entry[index[&func.entry_block]] = Some(start);
    let mut work = vec![index[&func.entry_block]];
    while let Some(bi) = work.pop() {
        let mut owed = entry[bi].clone().unwrap_or_default();
        run(bi, &mut owed);
        for s in cfg::successors(&func.blocks[bi].terminator) {
            let Some(&si) = index.get(&s) else { continue };
            let changed = match &mut entry[si] {
                Some(e) => e.join(&owed),
                slot @ None => {
                    *slot = Some(owed.clone());
                    true
                }
            };
            if changed && !work.contains(&si) {
                work.push(si);
            }
        }
    }

    let mut found = Vec::new();
    for (bi, block) in func.blocks.iter().enumerate() {
        if !matches!(block.terminator.kind, MirTerminatorKind::Return { .. } | MirTerminatorKind::CleanupReturn { .. }) {
            continue;
        }
        let Some(mut owed) = entry[bi].clone() else { continue };
        run(bi, &mut owed);
        let at: Span = block.terminator.span;
        for &d in &owed.some {
            found.push(Finding::NotConsumed {
                name: debts[d].shown.clone(),
                at,
                maybe: !owed.all.contains(&d),
                heap: false,
                on_try: None,
                consume: Vec::new(),
                opaque: None,
            });
        }
    }
    found
}

/// The variable, or the part of one, that `op` holds.
fn place_of(frame: &Frame, op: &MirOperand) -> Option<Place> {
    let l = uses::operand_local(op)?;
    frame
        .path_of
        .get(&l)
        .cloned()
        .or_else(|| frame.variable(l).or_else(|| frame.linear(l)).map(|v| (v, Vec::new())))
}

/// What one statement gives away: whole variables, or parts of them.
fn paid(frame: &Frame, stmt: &MirStmt) -> Vec<Place> {
    let mut out: Vec<Place> = frame.moves(&stmt.kind).into_iter().map(|v| (v, Vec::new())).collect();
    let part = |op: &MirOperand| uses::operand_local(op).and_then(|l| frame.path_of.get(&l).cloned());
    match &stmt.kind {
        MirStmtKind::Call { func, args, .. } => {
            out.extend(args.iter().enumerate().filter(|(i, _)| frame.gives(func, *i)).filter_map(|(_, a)| part(a)));
        }
        MirStmtKind::ClosureCall { args, modes, .. } => {
            out.extend(
                args.iter().zip(modes).filter(|(_, m)| **m == rask_ast::ty::ParamMode::Take).filter_map(|(a, _)| part(a)),
            );
        }
        MirStmtKind::Assign { dst, rvalue: MirRValue::Use(op) } if frame.keeps(*dst) => out.extend(part(op)),
        MirStmtKind::Assign { dst, rvalue: MirRValue::Field { base, field_index, .. } } if frame.keeps(*dst) => {
            if let Some((v, mut path)) = place_of(frame, base) {
                path.push(*field_index);
                out.push((v, path));
            }
        }
        MirStmtKind::Store { value, .. } => out.extend(part(value)),
        _ => {}
    }
    out
}
