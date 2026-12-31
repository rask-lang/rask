// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! A plain struct that holds resources owes each one separately
//! (mem.linear/L1). `struct Pair { a: Conn, b: Conn }` gives `p` two debts:
//! `p.a.close()` pays one, giving `p` away whole pays both, and a return
//! with either still unpaid reports it by path.
//!
//! The main check settles the whole variable when any part of it goes on,
//! which is right for a variable that owes as one value. This runs beside
//! it for the variables lowering broke into field debts, and reports a part
//! paid twice: `p.a.close()` a second time closes it again.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use rask_ast::Span;

use super::{tags, Finding, Frame, Place};
use crate::analysis::{cfg, uses};
use crate::{BlockId, LocalId, MirOperand, MirRValue, MirStmt, MirStmtKind, MirTerminatorKind};

/// Debts owed along every path (`all`) and along some (`some`), and where
/// each debt already paid along some path was paid (`paid`).
#[derive(Clone, Default, PartialEq)]
struct Owed {
    all: BTreeSet<usize>,
    some: BTreeSet<usize>,
    paid: BTreeMap<usize, Span>,
}

impl Owed {
    fn owe(&mut self, d: usize) {
        self.all.insert(d);
        self.some.insert(d);
        self.paid.remove(&d);
    }

    /// Pay `d` at `at`; where it was paid before, when it already was
    /// along some path, and whether along every one.
    fn pay(&mut self, d: usize, at: Span) -> Option<(Span, bool)> {
        let before = self.paid.get(&d).map(|&s| (s, !self.some.contains(&d)));
        self.all.remove(&d);
        self.some.remove(&d);
        self.paid.insert(d, at);
        before
    }

    /// `d` holds nothing: nothing owed, nothing paid. A test found it
    /// empty, or `none` was stored in it.
    fn settle(&mut self, d: usize) {
        self.all.remove(&d);
        self.some.remove(&d);
        self.paid.remove(&d);
    }

    fn join(&mut self, other: &Owed) -> bool {
        let before = self.clone();
        self.all.retain(|d| other.all.contains(d));
        self.some.extend(other.some.iter().copied());
        for (&d, &at) in &other.paid {
            self.paid.entry(d).or_insert(at);
        }
        *self != before
    }
}

/// `never` holds the edges the move check found never taken (block index,
/// successor); debts aren't carried along them. `partly` holds the edges
/// from an exit into a cleanup whose flag is set along only some paths.
/// Also gives the exits where an unnamed temp is owed whole, for `held`.
pub(super) fn unpaid(
    frame: &Frame,
    index: &HashMap<BlockId, usize>,
    never: &std::collections::HashSet<(usize, BlockId)>,
    partly: &std::collections::HashSet<(usize, BlockId)>,
) -> (Vec<Finding>, HashSet<(BlockId, LocalId)>) {
    let func = frame.func;
    let debts = &func.field_debts;
    if debts.is_empty() {
        return (Vec::new(), HashSet::new());
    }
    let params: BTreeSet<LocalId> = func.params.iter().map(|p| p.id).collect();
    let mut start = Owed::default();
    for (d, debt) in debts.iter().enumerate() {
        if params.contains(&debt.owner) {
            start.owe(d);
        }
    }
    // Giving a place away pays every debt under it. Taking a payload pays
    // the debt it is: `Conn as c` in `match p.c`, or `a` in `Ev.Both(a, b)`.
    let covers = |debt: &crate::FieldDebt, path: &[u32]| {
        debt.path.starts_with(path)
            || debt.payload.as_ref().is_some_and(|p| {
                path.len() == debt.path.len() + 1 && path.starts_with(&debt.path) && path[debt.path.len()] == p.at
            })
    };
    let pay = |owed: &mut Owed, (v, path): &Place, at: Span, twice: &mut Vec<Finding>| {
        // A part owed per payload is reported once, not once per payload.
        let mut told: BTreeSet<&str> = BTreeSet::new();
        for (d, debt) in debts.iter().enumerate() {
            if debt.owner == *v && covers(debt, path) {
                if let Some((moved, every)) = owed.pay(d, at).filter(|_| told.insert(&debt.shown)) {
                    twice.push(Finding::UseAfterMove(super::UseAfterMove {
                        name: debt.shown.clone(),
                        used: at,
                        moved,
                        maybe: !every,
                        cause: rask_check::MoveCause::Resource { type_name: debt.ty.clone() },
                    }));
                }
            }
        }
    };
    let run = |bi: usize, owed: &mut Owed, twice: &mut Vec<Finding>| {
        let block = &func.blocks[bi];
        for stmt in &block.statements {
            for place in paid(frame, stmt) {
                pay(owed, &place, stmt.span, twice);
            }
            // Written whole: `h = Holder(…)` assigns, or clears and fills
            // an `h` an `ensure` reaches by address. An unnamed tuple
            // literal starts owing where its storage is cleared.
            let whole = match &stmt.kind {
                MirStmtKind::ZeroAggregate { local } => frame.variable(*local).or_else(|| frame.linear(*local)),
                _ => uses::stmt_def(stmt),
            };
            if let Some(def) = whole {
                for (d, debt) in debts.iter().enumerate() {
                    if debt.owner == def {
                        owed.owe(d);
                    }
                }
            }
            if let Some((write, ds)) = refilled(func, stmt) {
                for d in ds {
                    if write.holds_nothing {
                        owed.settle(d);
                    } else {
                        owed.owe(d);
                    }
                }
            }
        }
        match &block.terminator.kind {
            MirTerminatorKind::Return { value } | MirTerminatorKind::CleanupReturn { value, .. } => {
                if let Some(place) = value.as_ref().and_then(|op| place_of(frame, op)) {
                    pay(owed, &place, block.terminator.span, twice);
                }
            }
            _ => {}
        }
        // What the cleanups on the way out give away is paid too. Never
        // twice: an `ensure` whose value already went stands down at run
        // time (ctrl.ensure/C1), so its call only pays what is still owed.
        if let MirTerminatorKind::CleanupReturn { cleanup_chain, .. } = &block.terminator.kind {
            for &body in cleanup_chain {
                // Cancelled: its flag was set before the exit (ctrl.ensure/C7).
                if never.contains(&(bi, body)) {
                    continue;
                }
                let before = owed.all.clone();
                for b in frame.reach(index, body) {
                    let Some(&ci) = index.get(&b) else { continue };
                    for stmt in &func.blocks[ci].statements {
                        for place in paid(frame, stmt) {
                            pay(owed, &place, stmt.span, &mut Vec::new());
                        }
                    }
                }
                // Owed along every path, the flag set along some: there the
                // part was written again after the consume, and the cleanup
                // doesn't run to pay it.
                if partly.contains(&(bi, body)) {
                    for d in before.into_iter().filter(|d| !owed.all.contains(d)) {
                        owed.some.insert(d);
                    }
                }
            }
        }
    };

    // An edge taken only under a tag that holds nothing settles the
    // debt whose tag it read: the `none` arm of `match p.c`, or the
    // branch after `if p.c == none`. So does a tag other than a payload
    // debt's own: the `Ev.Idle` arm owes nothing of `Ev.Both(a, b)`.
    let mut def: HashMap<LocalId, Option<&MirStmtKind>> = HashMap::new();
    for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
        if let Some(d) = uses::stmt_def(stmt) {
            def.entry(d).and_modify(|k| *k = None).or_insert(Some(&stmt.kind));
        }
    }
    let def_of = |l: LocalId| def.get(&l).copied().flatten();
    let settled = |term: &MirTerminatorKind, succ: BlockId| -> Vec<usize> {
        let Some((t, k)) = tags::edge_tag(func, &def_of, term, succ) else { return Vec::new() };
        let Some((v, path)) = tags::tagged(&def_of, t).and_then(|x| place_of(frame, &MirOperand::Local(x))) else {
            return Vec::new();
        };
        // A tag read one level further down, on the payload itself, settles
        // that payload when the tag holds nothing: the `In.Y` row of
        // `Ev.P(a, In.Y)` leaves nothing of the `In` to pay (#2397).
        let in_payload = |debt: &crate::FieldDebt| {
            path.len() == debt.path.len() + 1
                && path.starts_with(&debt.path)
                && debt.payload.as_ref().is_some_and(|p| p.at == path[debt.path.len()] && p.empty_tags.contains(&k))
        };
        (0..debts.len())
            .filter(|&d| {
                let debt = &debts[d];
                debt.owner == v
                    && ((debt.path == path
                        && (debt.empty_tags.contains(&k) || debt.payload.as_ref().is_some_and(|p| p.tag != k)))
                        || in_payload(debt))
            })
            .collect()
    };

    let mut entry: Vec<Option<Owed>> = vec![None; func.blocks.len()];
    entry[index[&func.entry_block]] = Some(start);
    let mut work = vec![index[&func.entry_block]];
    while let Some(bi) = work.pop() {
        let mut owed = entry[bi].clone().unwrap_or_default();
        run(bi, &mut owed, &mut Vec::new());
        // A cleanup return's chain is paid by `run` on the way out, not
        // walked: an `ensure` body already given away stands down at run
        // time, so walking it would pay twice.
        if matches!(func.blocks[bi].terminator.kind, MirTerminatorKind::CleanupReturn { .. }) {
            continue;
        }
        for s in cfg::successors(&func.blocks[bi].terminator) {
            let Some(&si) = index.get(&s) else { continue };
            if never.contains(&(bi, s)) {
                continue;
            }
            let mut owed = owed.clone();
            for d in settled(&func.blocks[bi].terminator.kind, s) {
                owed.settle(d);
            }
            let changed = match &mut entry[si] {
                Some(e) => e.join(&owed),
                slot @ None => {
                    *slot = Some(owed);
                    true
                }
            };
            if changed && !work.contains(&si) {
                work.push(si);
            }
        }
    }

    let mut found = Vec::new();
    let mut owed_whole = HashSet::new();
    for (bi, block) in func.blocks.iter().enumerate() {
        let Some(mut owed) = entry[bi].clone() else { continue };
        run(bi, &mut owed, &mut found);
        if !matches!(block.terminator.kind, MirTerminatorKind::Return { .. } | MirTerminatorKind::CleanupReturn { .. }) {
            continue;
        }
        let at: Span = block.terminator.span;
        // An unnamed temp whose parts are all owed alike here is owed whole,
        // and the move check (`held`) reports it: dropped, or left half-built
        // by an early exit. A literal owes every part from the moment its
        // storage is cleared, so this is also what tells a `try` or `break`
        // in a later field from a part that was taken and is maybe owed.
        let alike = |owner: LocalId| {
            let state = |d: usize| (owed.some.contains(&d), owed.all.contains(&d));
            let mut mine = (0..debts.len()).filter(|&d| debts[d].owner == owner).map(state);
            let first = mine.next();
            first.is_some_and(|f| f.0 && mine.all(|x| x == f))
        };
        for (d, debt) in debts.iter().enumerate() {
            let unnamed = func.linear_locals.get(&debt.owner).is_some_and(|o| o.discarded.is_some());
            if unnamed && owed.some.contains(&d) && alike(debt.owner) {
                owed_whole.insert((block.id, debt.owner));
            }
        }
        // One report per part, owed for sure if any of its payloads is.
        let mut parts: BTreeMap<&str, bool> = BTreeMap::new();
        for &d in owed.some.iter().filter(|&&d| !owed_whole.contains(&(block.id, debts[d].owner))) {
            *parts.entry(&debts[d].shown).or_default() |= owed.all.contains(&d);
        }
        for (name, every) in parts {
            found.push(Finding::NotConsumed {
                name: name.to_string(),
                at,
                maybe: !every,
                heap: false,
                on_try: None,
                borrows: false,
                consume: Vec::new(),
                opaque: None,
            });
        }
    }
    (found, owed_whole)
}

/// Whether some statement gives a part of `owner` away on its own, as
/// `eat(One(a: mk(1), n: 2).a)` gives `a`.
pub(super) fn part_given(frame: &Frame, owner: LocalId) -> bool {
    frame.func.field_debts.iter().any(|d| d.owner == owner)
        && frame.func.blocks.iter().flat_map(|b| &b.statements).any(|stmt| {
            paid(frame, stmt).iter().any(|(v, path)| *v == owner && !path.is_empty())
        })
}

/// The debts a store writes over. `s.c = Conn(id: 9)` after `s.c` was
/// paid, or after the `none` arm found it empty, owes `s.c` again. Storing
/// `none` (`s.c = none`, or what `take s.c` leaves behind) makes it hold
/// nothing: neither owed nor paid, so handing `s` on after it is fine.
fn refilled<'f>(func: &'f crate::MirFunction, stmt: &MirStmt) -> Option<(&'f crate::LinearWrite, Vec<usize>)> {
    let MirStmtKind::Store { value: MirOperand::Local(v), .. } = &stmt.kind else { return None };
    let write = func.linear_writes.iter().find(|w| w.value == Some(*v) && w.at == stmt.span)?;
    let under = format!("{}.", write.shown);
    let ds = func
        .field_debts
        .iter()
        .enumerate()
        .filter(|(_, d)| d.shown == write.shown || d.shown.starts_with(&under))
        .map(|(d, _)| d)
        .collect();
    Some((write, ds))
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
    // A temporary holding a part, handed on as it was read: `eat(p.a)`. A
    // variable that holds one, `Conn as c`, already paid it when it took it.
    let part = |op: &MirOperand| {
        uses::operand_local(op).filter(|&l| !frame.keeps(l)).and_then(|l| frame.path_of.get(&l).cloned())
    };
    match &stmt.kind {
        MirStmtKind::Call { func, args, .. } => {
            out.extend(args.iter().enumerate().filter(|(i, a)| frame.gives(func, *i, a)).filter_map(|(_, a)| part(a)));
        }
        MirStmtKind::ClosureCall { args, modes, .. } => {
            out.extend(
                args.iter().zip(modes).filter(|(a, m)| frame.gives_to_closure(**m, a)).filter_map(|(a, _)| part(a)),
            );
        }
        MirStmtKind::Assign { dst, rvalue: MirRValue::Use(op) } if frame.keeps(*dst) => out.extend(part(op)),
        MirStmtKind::Assign { dst, rvalue: MirRValue::Field { base, field_index, .. } } if frame.keeps(*dst) => {
            if let Some((v, mut path)) = place_of(frame, base) {
                path.push(*field_index);
                // A payload that holds nothing owed pays nothing: `n` in
                // `Ev.Open(n, c)` is a copied number, and `c` is the payment.
                let ty = frame.func.locals.get(*dst).map(|l| &l.ty);
                let under = |d: &&crate::FieldDebt| {
                    d.owner == v && path.len() == d.path.len() + 1 && path.starts_with(&d.path) && d.payload.is_some()
                };
                let debts: Vec<_> = frame.func.field_debts.iter().filter(under).collect();
                let plain = !debts.is_empty()
                    && !debts.iter().any(|d| {
                        d.payload.as_ref().is_some_and(|p| p.at == *field_index && ty == Some(&p.ty))
                    });
                if !plain {
                    out.push((v, path.clone()));
                }
                // A resource bound further inside a payload takes what that
                // payload owes: `c` in `Ev.P(a, In.X(c))` is bound only once
                // every tag on the way down has passed, and a part the
                // pattern leaves unnamed is refused where it is dropped
                // (#2397). Read through a name, `In.X(c)` on a bound `i`,
                // the payload was paid when `i` took it.
                let through_temp = uses::operand_local(base).is_some_and(|l| !frame.keeps(l));
                if through_temp && frame.func.linear_locals.contains_key(dst) {
                    for d in frame.func.field_debts.iter().filter(|d| {
                        d.owner == v
                            && path.len() > d.path.len() + 1
                            && path.starts_with(&d.path)
                            && d.payload.as_ref().is_some_and(|p| p.at == path[d.path.len()])
                    }) {
                        out.push((v, path[..=d.path.len()].to_vec()));
                    }
                }
            }
        }
        MirStmtKind::Store { value, .. } | MirStmtKind::ArrayStore { value, .. } => out.extend(part(value)),
        // `self.inner.close()` on an `any Closer` part: the method takes the box.
        MirStmtKind::InterfaceCall { interface_object, takes_receiver, args, taken, .. } => {
            if *takes_receiver {
                out.extend(part(&MirOperand::Local(*interface_object)));
            }
            out.extend(args.iter().zip(taken).filter(|(a, t)| **t && !frame.is_address(a)).filter_map(|(a, _)| part(a)));
        }
        _ => {}
    }
    // `let (a, b) = t` takes each part out through its address.
    if let MirStmtKind::Call { dst: Some(d), func, args } = &stmt.kind {
        if func.is_native(crate::runtime_ops::FIELD_TAKE) && frame.keeps(*d) {
            let at = args.first().and_then(uses::operand_local).and_then(|a| frame.func.part_addrs.get(&a));
            if let Some((root, down)) = at {
                if let Some((v, mut path)) = place_of(frame, &MirOperand::Local(*root)) {
                    path.extend(down);
                    out.push((v, path));
                }
            }
        }
    }
    out
}
