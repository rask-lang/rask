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

use super::blocks::Blocks;
use super::{Finding, Frame};
use crate::analysis::{cfg, uses};
use crate::operand::BinOp;
use rask_ast::ty::ParamMode;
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
    let def_of = |l: LocalId| def.get(&l).copied().flatten();
    let copied_from = |l: LocalId| match def_of(l) {
        Some(MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(b)) }) if !frame.keeps(*dst) => Some(*b),
        _ => None,
    };
    let blocks = Blocks::new(func, &def_of, &copied_from);
    // The variable or heap block an address points into and the byte range
    // from `offset` on: through `t = a + 8` steps and temporary copies.
    let lands = |addr: LocalId, offset: u32, size: u32| -> (LocalId, u32, u32) {
        let (cur, start) = blocks.address(addr, offset);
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
                    // Taking the value out of an optional, a result or an
                    // enum empties the whole of it: a write puts back its
                    // tag too. That holds for a whole `mutate o: Conn?`
                    // as much as for a field.
                    if matches!(base_ty, MirType::Option(_) | MirType::Result { .. } | MirType::Enum(_)) {
                        start = 0;
                        size = rask_layout::size_of(base_ty, target);
                        below = true;
                    } else {
                        below |= !(frame.by_pointer(*b) && *o == 0);
                        start += *o;
                    }
                    cur = *b;
                    if let Some(block) = blocks.behind(cur) {
                        cur = block;
                        break;
                    }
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
    // Only the parts that hold something to consume have to be empty: the
    // plain `n` beside `c` in `w.h = Holder(n: 5, c: ..)` is just bytes.
    let parts_covered = |empty: &Empty, w: &LinearWrite, (v, lo, hi): (LocalId, u32, u32)| {
        if w.parts.is_empty() {
            return covered(empty, (v, lo, hi));
        }
        w.parts.iter().all(|&(a, b)| covered(empty, (v, lo.saturating_add(a), lo.saturating_add(b).min(hi))))
    };
    // Writing bytes refills them, and a pointer word among them now points
    // at another block, which holds whatever it was built with.
    let fill = |empty: &mut Empty, (v, lo, hi): (LocalId, u32, u32)| {
        let under = blocks.under(v, lo, hi);
        empty.retain(|&(r, a, b)| (r != v || b <= lo || hi <= a) && !under.contains(&r));
    };
    // The variable whose bytes an operand reaches: through copies, address
    // steps and field reads.
    let variable = |mut cur: LocalId| -> LocalId {
        for _ in 0..64 {
            match def_of(cur) {
                Some(MirStmtKind::Assign {
                    rvalue:
                        MirRValue::Field { base: MirOperand::Local(b), .. }
                        | MirRValue::Ref(b)
                        | MirRValue::BinaryOp { op: BinOp::Add, left: MirOperand::Local(b), .. },
                    ..
                }) => cur = *b,
                _ => match copied_from(cur) {
                    Some(b) => cur = b,
                    None => break,
                },
            }
        }
        blocks.behind(cur).unwrap_or(cur)
    };
    // Variables a closure reaches by address: calling it may write them.
    let captured_by_ref: Vec<LocalId> = func
        .blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|s| match &s.kind {
            MirStmtKind::ClosureCreate { captures, .. } => Some(captures),
            _ => None,
        })
        .flatten()
        .filter(|c| c.by_ref)
        .map(|c| c.local_id)
        .collect();
    // What a call may write into: a `mutate` argument, or for a closure,
    // what it captured by address. `put(mutate s)` can fill `s.c`, so what
    // was empty before it may not be after.
    let lent_mutably = |kind: &MirStmtKind| -> Vec<LocalId> {
        let mutating = |m: Option<&ParamMode>| matches!(m, Some(ParamMode::Mutate));
        match kind {
            MirStmtKind::Call { func: f, args, .. } => {
                let modes = frame.modes.get(&f.name);
                args.iter()
                    .enumerate()
                    .filter(|(i, _)| mutating(modes.and_then(|m| m.get(*i))))
                    .filter_map(|(_, a)| uses::operand_local(a))
                    .map(variable)
                    .collect()
            }
            MirStmtKind::ClosureCall { args, modes, .. } => args
                .iter()
                .zip(modes)
                .filter(|(_, m)| mutating(Some(m)))
                .filter_map(|(a, _)| uses::operand_local(a))
                .map(variable)
                .chain(captured_by_ref.iter().map(|&l| variable(l)))
                .collect(),
            _ => Vec::new(),
        }
    };
    let run = |bi: usize, empty: &mut Empty, report: &mut dyn FnMut(&LinearWrite)| {
        for stmt in &func.blocks[bi].statements {
            // `mut s = Spot(n: 0, c: none)` builds the value in a temp and
            // copies it over: what was empty in the temp is empty in `s`.
            // Read before this statement's moves empty the temp outright.
            let copied: Vec<(u32, u32)> = match &stmt.kind {
                MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(src)), .. } => {
                    empty.iter().filter(|&&(r, _, _)| r == *src).map(|&(_, a, b)| (a, b)).collect()
                }
                _ => Vec::new(),
            };
            if let MirStmtKind::Store { addr, offset, store_size, value, .. } = &stmt.kind {
                let place = lands(*addr, *offset, *store_size);
                if let Some(w) = write_of(stmt) {
                    if !parts_covered(empty, w, place) {
                        report(w);
                    }
                }
                // What the stored value holds nothing in, the place holds
                // nothing in: `Spot(n: 0, c: none)` stores a `none` built
                // in a temporary.
                let carried: Vec<(u32, u32)> = match value {
                    MirOperand::Local(src) => {
                        empty.iter().filter(|&&(r, _, _)| r == *src).map(|&(_, a, b)| (a, b)).collect()
                    }
                    _ => Vec::new(),
                };
                fill(empty, place);
                let (v, lo, hi) = place;
                for (a, b) in carried {
                    let (a, b) = (lo.saturating_add(a), lo.saturating_add(b).min(hi));
                    if a < b {
                        empty.insert((v, a, b));
                    }
                }
                // An optional whose tag says `none` holds nothing at all.
                if let MirOperand::Constant(MirConst::Int(k)) = value {
                    if lo == 0
                        && *k as u64 == crate::OPTION_NONE_TAG
                        && matches!(func.local_ty(v), Some(MirType::Option(_)))
                    {
                        empty.insert((v, 0, WHOLE));
                    }
                }
            }
            // Zeroed bytes are a value under construction, not an empty one:
            // `Conn(id: 2)` is built in them. A `mutate` parameter written
            // whole (`o = Conn(6)`) is zeroed first as part of that write,
            // which is checked and fills it itself.
            if let MirStmtKind::ZeroAggregate { local } = &stmt.kind {
                if !func.params.iter().any(|p| p.id == *local) {
                    fill(empty, (*local, 0, WHOLE));
                }
                continue;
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
            for v in lent_mutably(&stmt.kind) {
                fill(empty, (v, 0, WHOLE));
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
                empty.extend(copied.iter().map(|&(a, b)| (d, a, b)));
            }
        }
    };

    // Where each checked write lands, and the tags under which what is
    // there holds nothing: a path that tested `s.c == none`, or took the
    // `none` or `Ev.Idle` arm, may write `s.c` without moving anything out.
    let mut empty_under: HashMap<(LocalId, u32), (u32, &[u64])> = HashMap::new();
    for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
        let (Some(w), MirStmtKind::Store { addr, offset, store_size, .. }) = (write_of(stmt), &stmt.kind) else { continue };
        if w.empty_tags.is_empty() {
            continue;
        }
        let (v, lo, hi) = lands(*addr, *offset, *store_size);
        empty_under.insert((v, lo), (hi, &w.empty_tags));
    }
    // The place whose tag `t` was read from: `t = tag(x)`, `x` a field
    // read down to a variable.
    let tag_place = |t: LocalId| -> Option<(LocalId, u32)> {
        let Some(MirStmtKind::Assign { rvalue: MirRValue::EnumTag { value: MirOperand::Local(x) }, .. }) = def.get(&t).copied().flatten() else {
            return None;
        };
        let (mut cur, mut start) = (*x, 0u32);
        let mut seen = HashSet::new();
        while seen.insert(cur) {
            match def.get(&cur).copied().flatten() {
                Some(MirStmtKind::Assign {
                    rvalue: MirRValue::Field { base: MirOperand::Local(b), byte_offset: Some(o), .. },
                    ..
                }) => {
                    if func.local_ty(*b)?.as_link().is_some() {
                        return None;
                    }
                    start += *o;
                    cur = *b;
                    if let Some(block) = blocks.behind(cur) {
                        cur = block;
                        break;
                    }
                }
                Some(MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(b)) }) if !frame.keeps(*dst) => {
                    cur = *b;
                }
                _ => break,
            }
        }
        Some((cur, start))
    };
    // What holding tag `k` at a place adds to the empty ranges.
    let empty_for = |place: (LocalId, u32), k: u64| -> Option<(LocalId, u32, u32)> {
        let (hi, tags) = empty_under.get(&place)?;
        tags.contains(&k).then_some((place.0, place.1, *hi))
    };
    // The ranges a branch's edge to `succ` knows hold nothing.
    let edge_empty = |term: &crate::MirTerminatorKind, succ: BlockId| -> Option<(LocalId, u32, u32)> {
        match term {
            crate::MirTerminatorKind::Branch { cond: MirOperand::Local(c), then_block, else_block } => {
                // Back to `tag(x) == k` through copies, flipping on `!`:
                // `o != none` is `!(tag(o) == 1)`.
                let (mut cond, mut flipped) = (*c, false);
                let (op, t, k) = loop {
                    match def.get(&cond).copied().flatten()? {
                        MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(x)), .. } => cond = *x,
                        MirStmtKind::Assign {
                            rvalue: MirRValue::UnaryOp { op: crate::operand::UnaryOp::Not, operand: MirOperand::Local(x) },
                            ..
                        } => {
                            cond = *x;
                            flipped = !flipped;
                        }
                        // `tag(x) == k`, or `k == tag(x)` for `none == s.c`.
                        MirStmtKind::Assign {
                            rvalue:
                                MirRValue::BinaryOp { op, left: MirOperand::Local(t), right: MirOperand::Constant(MirConst::Int(k)) }
                                | MirRValue::BinaryOp { op, left: MirOperand::Constant(MirConst::Int(k)), right: MirOperand::Local(t) },
                            ..
                        } => break (*op, *t, *k as u64),
                        _ => return None,
                    }
                };
                let (yes, no) = if flipped { (else_block, then_block) } else { (then_block, else_block) };
                if yes == no {
                    return None;
                }
                let equal = match op {
                    BinOp::Eq => succ == *yes,
                    BinOp::Ne => succ == *no,
                    _ => return None,
                };
                // An optional has two tags, so not `some` is `none`:
                // `if s.c? { } else { here }`.
                let optional = matches!(
                    def.get(&t).copied().flatten(),
                    Some(MirStmtKind::Assign { rvalue: MirRValue::EnumTag { value: MirOperand::Local(x) }, .. })
                        if matches!(func.local_ty(*x), Some(MirType::Option(_)))
                );
                let tag = match (equal, optional) {
                    (true, _) => k,
                    (false, true) if k <= 1 => 1 - k,
                    (false, _) => return None,
                };
                empty_for(tag_place(t)?, tag)
            }
            crate::MirTerminatorKind::Switch { value: MirOperand::Local(t), cases, default } => {
                if succ == *default {
                    return None;
                }
                let mut ks = cases.iter().filter(|(_, b)| *b == succ).map(|(k, _)| *k);
                let k = ks.next()?;
                if ks.next().is_some() {
                    return None;
                }
                empty_for(tag_place(*t)?, k)
            }
            _ => None,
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
            let mut empty = empty.clone();
            if let Some(place) = edge_empty(&func.blocks[bi].terminator.kind, s) {
                fill(&mut empty, place);
                empty.insert(place);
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
