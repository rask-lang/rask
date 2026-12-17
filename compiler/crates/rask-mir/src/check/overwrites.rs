// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! A write over a place that may still hold a value to consume, where the
//! place isn't a plain variable (mem.linear/L1, #2222): `h.c = Conn(2)`,
//! `c = Conn(2)` on a `mutate` parameter, `link.c = Conn(2)`. The old value
//! would be thrown away unconsumed. The move check follows plain variables;
//! this follows the bytes of each variable that were moved out.
//!
//! A write is fine when what it lands on was moved out on every path to
//! it: `let old = h.c` then `h.c = new`. A node's field reached through a
//! link, or an element's, can't be moved out, so a write there always
//! loses the old value.

use std::collections::{BTreeSet, HashMap, HashSet};

use super::{Finding, Frame};
use crate::analysis::{cfg, uses};
use crate::operand::BinOp;
use crate::{BlockId, LinearWrite, LocalId, MirConst, MirOperand, MirRValue, MirStmt, MirStmtKind, MirType};

/// Byte ranges moved out of a variable along every path: `(v, lo, hi)`.
type Empty = BTreeSet<(LocalId, u32, u32)>;

const WHOLE: u32 = u32::MAX;

pub(super) fn written_over(
    frame: &Frame,
    index: &HashMap<BlockId, usize>,
    never: &HashSet<(usize, BlockId)>,
    target: rask_ast::Target,
) -> Vec<Finding> {
    let func = frame.func;
    if func.linear_writes.is_empty() {
        return Vec::new();
    }
    let mut found = Vec::new();
    for w in func.linear_writes.iter().filter(|w| w.through.is_some()) {
        found.push(finding(w));
    }
    let checked: Vec<&LinearWrite> = func.linear_writes.iter().filter(|w| w.through.is_none()).collect();
    if checked.is_empty() || func.blocks.is_empty() {
        return found;
    }

    let mut def: HashMap<LocalId, Option<&MirStmtKind>> = HashMap::new();
    for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
        if let Some(d) = uses::stmt_def(stmt) {
            def.entry(d).and_modify(|k| *k = None).or_insert(Some(&stmt.kind));
        }
    }
    // The variable an address points into and the byte range from `offset`
    // on: through `t = a + 8` steps and temporary copies.
    let lands = |addr: LocalId, offset: u32, size: u32| -> (LocalId, u32, u32) {
        let (mut cur, mut start) = (addr, offset);
        let mut seen = HashSet::new();
        while seen.insert(cur) {
            match def.get(&cur).copied().flatten() {
                Some(MirStmtKind::Assign {
                    rvalue:
                        MirRValue::BinaryOp {
                            op: BinOp::Add,
                            left: MirOperand::Local(b),
                            right: MirOperand::Constant(MirConst::Int(n)),
                        },
                    ..
                }) => {
                    start += *n as u32;
                    cur = *b;
                }
                Some(MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(b)) }) if !frame.keeps(*dst) => {
                    cur = *b;
                }
                _ => break,
            }
        }
        (cur, start, start.saturating_add(size))
    };
    // A linear field read out and handed on (`h.c.close()` reads `h.c` into
    // a temporary and gives that away) empties the field's bytes: through
    // copies to `t = b.k`, down a chain of field reads to the variable.
    // Loading a by-pointer `mutate` parameter at offset 0 reads its whole
    // value, which is the parameter itself.
    let field_moved = |moved: LocalId| -> Option<(LocalId, u32, u32)> {
        let mut size = rask_layout::size_of(func.local_ty(moved)?, target);
        let (mut cur, mut start, mut below) = (moved, 0u32, false);
        let mut seen = HashSet::new();
        while seen.insert(cur) {
            match def.get(&cur).copied().flatten() {
                Some(MirStmtKind::Assign {
                    rvalue: MirRValue::Field { base: MirOperand::Local(b), byte_offset: Some(o), .. },
                    ..
                }) => {
                    // The value handed on is a linear part (`h.c`, or `c` in
                    // `h.c is Conn as c`), not a plain value read out of one
                    // (`h.c.id`).
                    let part = func.moving_parts.contains_key(&cur) || func.parts.iter().any(|p| p.local == cur);
                    if start == 0 && !below && !part {
                        return None;
                    }
                    let base_ty = func.local_ty(*b)?;
                    if base_ty.as_link().is_some() {
                        return None;
                    }
                    // Taking the value out of an optional or result empties
                    // the whole of it: a write puts back its tag too.
                    if matches!(base_ty, MirType::Option(_) | MirType::Result { .. }) {
                        start = 0;
                        size = rask_layout::size_of(base_ty, target);
                    } else {
                        below |= !(frame.by_pointer(*b) && *o == 0);
                        start += *o;
                    }
                    cur = *b;
                }
                Some(MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(b)) }) if !frame.keeps(*dst) => {
                    cur = *b;
                }
                _ => break,
            }
        }
        below.then(|| (cur, start, start.saturating_add(size)))
    };
    let write_of = |stmt: &MirStmt| -> Option<&LinearWrite> {
        let MirStmtKind::Store { value, .. } = &stmt.kind else { return None };
        checked.iter().copied().find(|w| {
            w.at == stmt.span
                && match (value, w.value) {
                    (MirOperand::Local(v), Some(l)) => *v == l,
                    (MirOperand::Constant(_), None) => true,
                    _ => false,
                }
        })
    };
    let covered = |empty: &Empty, (v, lo, hi): (LocalId, u32, u32)| {
        // Ranges moved out don't overlap one another, so walking them in
        // order from `lo` finds whether they leave a gap before `hi`.
        let mut at = lo;
        for &(_, a, b) in empty.iter().filter(|(r, _, _)| *r == v) {
            if a <= at && at < b {
                at = b;
            }
        }
        at >= hi
    };
    let fill = |empty: &mut Empty, (v, lo, hi): (LocalId, u32, u32)| {
        empty.retain(|&(r, a, b)| r != v || b <= lo || hi <= a);
    };
    let run = |bi: usize, empty: &mut Empty, report: &mut dyn FnMut(&LinearWrite)| {
        for stmt in &func.blocks[bi].statements {
            if let MirStmtKind::Store { addr, offset, store_size, .. } = &stmt.kind {
                let place = lands(*addr, *offset, *store_size);
                if let Some(w) = write_of(stmt) {
                    if !covered(empty, place) {
                        report(w);
                    }
                }
                fill(empty, place);
            }
            if let MirStmtKind::Call { func: callee, args, .. } = &stmt.kind {
                if callee.name == crate::runtime_ops::FIELD_TAKE {
                    let addr = args.first().and_then(uses::operand_local);
                    let size = match args.get(1) {
                        Some(MirOperand::Constant(MirConst::Int(n))) => Some(*n as u32),
                        _ => None,
                    };
                    if let (Some(addr), Some(size)) = (addr, size) {
                        let (v, lo, hi) = lands(addr, 0, size);
                        fill(empty, (v, lo, hi));
                        empty.insert((v, lo, hi));
                    }
                }
            }
            for v in frame.moves(&stmt.kind) {
                fill(empty, (v, 0, WHOLE));
                empty.insert((v, 0, WHOLE));
            }
            for v in frame.handed_on(&stmt.kind).into_iter().filter_map(uses::operand_local) {
                if let Some(part) = field_moved(v) {
                    fill(empty, part);
                    empty.insert(part);
                }
            }
            if let Some(d) = uses::stmt_def(stmt) {
                fill(empty, (d, 0, WHOLE));
            }
        }
    };

    let mut entry: Vec<Option<Empty>> = vec![None; func.blocks.len()];
    let start = index[&func.entry_block];
    entry[start] = Some(Empty::new());
    let mut work = vec![start];
    while let Some(bi) = work.pop() {
        let mut empty = entry[bi].clone().unwrap_or_default();
        run(bi, &mut empty, &mut |_| {});
        for s in cfg::successors(&func.blocks[bi].terminator) {
            let Some(&si) = index.get(&s) else { continue };
            if never.contains(&(bi, s)) {
                continue;
            }
            let changed = match &mut entry[si] {
                Some(e) => {
                    let before = e.len();
                    e.retain(|r| empty.contains(r));
                    e.len() != before
                }
                slot @ None => {
                    *slot = Some(empty.clone());
                    true
                }
            };
            if changed && !work.contains(&si) {
                work.push(si);
            }
        }
    }

    let mut reported: Vec<rask_ast::Span> = Vec::new();
    for (bi, e) in entry.iter().enumerate() {
        let Some(e) = e else { continue };
        let mut empty = e.clone();
        run(bi, &mut empty, &mut |w| {
            if !reported.contains(&w.at) {
                reported.push(w.at);
                found.push(finding(w));
            }
        });
    }
    found
}

fn finding(w: &LinearWrite) -> Finding {
    Finding::Overwritten { name: w.shown.clone(), at: w.at, consume: w.consume.clone(), through: w.through.clone() }
}
