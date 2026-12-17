// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! A link read after its node was, or may have been, deleted (E0328).
//!
//! `delete` frees a node, so every local name for it dies with it. A named
//! delete kills the links that trace back to the same `insert` or `take`
//! parameter as the one it names. It revokes every link this body can't
//! vouch for (one read out of an edge or out of iteration), since that one
//! may be a second name for the node. A delete of a link the body can't
//! vouch for, or a `clear`, revokes every local link. A rack handed to a
//! `deleting` parameter revokes every one but a `take` link parameter: the
//! callee picks its own nodes, and can reach any node in the rack, an
//! `insert` this body made included (mem.racks/RK9). The `take` link was
//! handed over, and stays this body's.
//!
//! A rack given away whole, to a `take` parameter or by `discard`, takes
//! its nodes with it: whoever has it now frees them when it's done, so
//! every local link into that rack's nodes dies there too (#2211). A link
//! from an `insert` dies with the rack it went into, followed through the
//! struct, enum, optional or container the rack was moved into, so a
//! second rack of the same node type given away leaves it alone. A link
//! whose rack the body can't name dies with any rack of its node type.
//!
//! ```text
//! let b = rack.insert(…)
//! rack.delete(b)
//! println("{b.name}")     // E0328: `b` names a deleted node
//! ```

use std::collections::HashMap;

use super::deleting::Links;
use super::{Frame, Program};
use crate::analysis::{cfg, uses};
use crate::check::{keeps_arg, Finding, Modes};
use crate::{BlockId, ContainerKind, LocalId, MirOperand, MirRValue, MirStmt, MirStmtKind, MirType};
use rask_ast::Span;

/// How a link died: where, whether on every path reaching here, and
/// whether the delete named it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Death {
    at: Span,
    maybe: bool,
    revoked: bool,
    /// The rack given away whole, and whether `discard` freed it.
    gone: Option<(LocalId, bool)>,
}

type State = HashMap<LocalId, Death>;

pub(super) fn check(frame: &Frame, program: &Program, modes: &Modes) -> Vec<Finding> {
    let func = frame.func;
    let is_link = |l: LocalId| func.local_ty(l).is_some_and(|t| t.as_link().is_some());
    let links: Vec<LocalId> = func.locals.iter().map(|l| l.id).filter(|&l| is_link(l)).collect();
    if links.is_empty() || func.blocks.is_empty() {
        return Vec::new();
    }
    let known = Links::of(frame);
    let rack = |l: LocalId| match func.local_ty(l) {
        Some(MirType::Container(ContainerKind::Rack(node))) => Some(*node),
        _ => None,
    };

    // A delete naming `victim` kills the links with its origin and revokes
    // those this body can't vouch for.
    let named_delete = |victim: LocalId| -> Vec<(LocalId, bool)> {
        let named = known.origin(victim);
        links
            .iter()
            .filter_map(|&l| match (named, known.origin(l)) {
                (Some(x), Some(y)) if x == y => Some((l, false)),
                (Some(_), Some(_)) => None,
                _ => Some((l, l != victim)),
            })
            .collect()
    };
    let every = || links.iter().map(|&l| (l, true)).collect::<Vec<_>>();
    // `clear` on a rack of `T` deletes `T` nodes and no others: a link into
    // another rack's nodes survives it. A rack whose node layout isn't
    // known here may hold anything.
    let of_node = |node: Option<crate::StructLayoutId>| match node {
        Some(n) => links
            .iter()
            .filter(|&&l| func.local_ty(l).and_then(|t| t.as_link()).is_some_and(|sid| sid == n))
            .map(|&l| (l, true))
            .collect::<Vec<_>>(),
        None => every(),
    };
    // A `take` link parameter was handed over: the callee can't pick it.
    let handed = |o: LocalId| func.params.iter().any(|p| p.id == o);
    let unnamed = || {
        links
            .iter()
            .filter(|&&l| !known.origin(l).is_some_and(handed))
            .map(|&l| (l, true))
            .collect::<Vec<_>>()
    };
    // Which rack a link points into. A rack moves between locals by plain
    // copies (`copied_from`), by being stored into a struct, enum or tuple
    // being built, by `some(r)`, and by a container method that keeps its
    // argument (`rs.push(r)`): each of those leaves it owned by this body,
    // inside another local. `canon` undoes the copies; `kept_in` records the
    // rest, keyed by the moved value's canonical local.
    let canon = |mut l: LocalId| {
        for _ in 0..32 {
            match frame.copied_from.get(&l) {
                Some(&s) => l = s,
                None => break,
            }
        }
        l
    };
    let root = |l: LocalId| canon(frame.place(l).root);
    // A container method that keeps an argument keeps it inside the
    // container (`rs.push(r)`), which this body still owns.
    let into_container = |f: &crate::FunctionRef, args: &[MirOperand], i: usize| -> Option<LocalId> {
        let recv = frame.place(args.first().and_then(uses::operand_local)?).root;
        (i > 0
            && f.borrows_receiver()
            && keeps_arg(modes, f, i)
            && matches!(func.local_ty(recv), Some(MirType::Container(_))))
        .then_some(recv)
    };
    let mut placed_in: HashMap<LocalId, LocalId> = HashMap::new();
    let mut kept_in: HashMap<LocalId, LocalId> = HashMap::new();
    let mut defs: HashMap<LocalId, (usize, bool)> = HashMap::new();
    for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
        // A local this body knows the identity of holds one value from one
        // place: a call's result or an aggregate it builds.
        let fresh = matches!(stmt.kind, MirStmtKind::Call { .. } | MirStmtKind::ZeroAggregate { .. });
        let def = match &stmt.kind {
            MirStmtKind::ZeroAggregate { local } => Some(*local),
            _ => uses::stmt_def(stmt),
        };
        if let Some(d) = def {
            let e = defs.entry(d).or_insert((0, true));
            e.0 += 1;
            e.1 &= fresh || frame.copied_from.contains_key(&d);
        }
        match &stmt.kind {
            MirStmtKind::Call { dst, func: f, args } => {
                let Some(recv) = args.first().and_then(uses::operand_local) else { continue };
                if let (Some(d), true) = (dst, f.places_node()) {
                    placed_in.insert(*d, root(recv));
                }
                for (i, a) in args.iter().enumerate() {
                    if let (Some(into), Some(v)) = (into_container(f, args, i), uses::operand_local(a)) {
                        kept_in.insert(canon(v), canon(into));
                    }
                }
                // A result that points into an argument's storage
                // (`rs[0]`) lives inside it.
                if let (Some(d), Some(v)) = (dst, f.viewed_argument().and_then(|i| args.get(i)).and_then(uses::operand_local)) {
                    kept_in.insert(canon(*d), root(v));
                }
            }
            MirStmtKind::Store { addr, value: MirOperand::Local(v), .. } => {
                kept_in.insert(canon(*v), root(*addr));
            }
            MirStmtKind::Assign { dst, rvalue: MirRValue::WrapSome(MirOperand::Local(v)) } => {
                kept_in.insert(canon(*v), canon(*dst));
            }
            _ => {}
        }
    }
    let is_param = |l: LocalId| func.params.iter().any(|p| p.id == l);
    // A local whose one value this body made, or a parameter: two such
    // locals with different canonical names are different racks. Anything
    // else (a phi, a field read, a reassigned `mut`) may be any rack.
    let known_rack = |l: LocalId| is_param(l) || defs.get(&l).is_some_and(|&(n, fresh)| n == 1 && fresh);
    // The locals that own rack `r` in turn: itself, then whatever it was
    // moved into.
    let homes = |r: LocalId| {
        let mut h = vec![r];
        while let Some(&next) = kept_in.get(h.last().unwrap()) {
            let next = canon(next);
            if h.contains(&next) || h.len() > 32 {
                break;
            }
            h.push(next);
        }
        h
    };
    // A link this body was handed names a node of a rack that was there
    // before the call: never of one this body made, unless a parameter
    // rack was moved into it.
    let from_param = |l: LocalId| is_param(canon(l));
    let holds_param = |h: LocalId| {
        is_param(h) || kept_in.keys().any(|&k| is_param(k) && homes(k).contains(&h))
    };
    // A value holding racks given away whole: the links into their nodes.
    // A link from an `insert` whose rack is known dies when that rack, or
    // what it was moved into, goes. Any other link dies when a rack of its
    // node type goes.
    let into_racks = |held: LocalId| -> Vec<LocalId> {
        let Some(ty) = func.local_ty(held) else { return Vec::new() };
        let nodes = program.edges.rack_nodes(ty);
        let h = canon(held);
        let by_type = |l: LocalId| {
            nodes.contains(&None)
                || func.local_ty(l).and_then(|t| t.as_link()).is_some_and(|sid| nodes.contains(&Some(sid)))
        };
        links
            .iter()
            .copied()
            .filter(|&l| {
                let placed = known.origin(l).and_then(|o| placed_in.get(&o).copied());
                match placed {
                    Some(r) if known_rack(h) && known_rack(r) => homes(r).contains(&h),
                    _ if from_param(l) && known_rack(h) && !holds_param(h) => false,
                    _ => by_type(l),
                }
            })
            .collect()
    };
    let racks_gone = |stmt: &MirStmt| -> Vec<(LocalId, bool)> {
        match &stmt.kind {
            MirStmtKind::Drop { local } => vec![(*local, true)],
            MirStmtKind::Call { func: f, args, .. } => args
                .iter()
                .enumerate()
                .filter(|(i, _)| keeps_arg(modes, f, *i) && into_container(f, args, *i).is_none())
                .filter_map(|(_, a)| uses::operand_local(a))
                .map(|l| (l, false))
                .collect(),
            MirStmtKind::ClosureCall { args, modes: ms, .. } => args
                .iter()
                .zip(ms)
                .filter(|(_, m)| **m == rask_ast::ty::ParamMode::Take)
                .filter_map(|(a, _)| uses::operand_local(a))
                .map(|l| (l, false))
                .collect(),
            _ => Vec::new(),
        }
    };
    // The links a statement kills, after it has read its operands.
    let kills = |stmt: &MirStmt| -> Vec<(LocalId, bool)> {
        if let MirStmtKind::ClosureCall { closure, .. } = &stmt.kind {
            let Some((body, captures)) = frame.closure_fn.get(closure) else { return Vec::new() };
            return match program.link_kills.get(*body) {
                Some(Kill::Every) => every(),
                Some(Kill::Unnamed) => unnamed(),
                Some(Kill::Captures(offsets)) => captures
                    .iter()
                    .filter(|c| offsets.contains(&c.offset))
                    .flat_map(|c| named_delete(c.local_id))
                    .collect(),
                None => Vec::new(),
            };
        }
        match deletes(stmt, &program.deleting, modes, &is_link, &rack) {
            Some(Deletes::Named(victim)) => named_delete(victim),
            Some(Deletes::Every(node)) => of_node(node),
            Some(Deletes::Unnamed) => unnamed(),
            None => Vec::new(),
        }
    };

    // A closure that captured a link reads its node when called, or
    // wherever it's handed on to be called (#2269).
    let captured_links = |c: LocalId| -> Vec<LocalId> {
        frame
            .closure_fn
            .get(&c)
            .map(|(_, caps)| caps.iter().map(|k| k.local_id).filter(|&l| is_link(l)).collect())
            .unwrap_or_default()
    };

    // A view bound through a link (`let k = a.kids`) reads the node where
    // it sits, so it dies with the link (#2297).
    let viewed_link = |l: LocalId| -> Option<LocalId> {
        let v = frame.view_in(l)?;
        let root = frame.region(v)?.root;
        (root != l && is_link(root)).then_some(root)
    };

    let run = |bi: usize, state: &mut State, report: &mut dyn FnMut(LocalId, Span, Death, Option<Reader>)| {
        let block = &func.blocks[bi];
        for stmt in &block.statements {
            for l in uses::stmt_uses(stmt) {
                if let Some(&d) = state.get(&l) {
                    report(l, stmt.span, d, None);
                }
                if let Some(link) = viewed_link(l) {
                    if let Some(&d) = state.get(&link) {
                        report(link, stmt.span, d, Some(Reader::View(l)));
                    }
                }
                if matches!(stmt.kind, MirStmtKind::ClosureCreate { .. }) {
                    continue;
                }
                for link in captured_links(l) {
                    if let Some(&d) = state.get(&link) {
                        report(link, stmt.span, d, Some(Reader::Closure(l)));
                    }
                }
            }
            if let Some(d) = uses::stmt_def(stmt) {
                state.remove(&d);
            }
            for (l, revoked) in kills(stmt) {
                state.insert(l, Death { at: stmt.span, maybe: false, revoked, gone: None });
            }
            for (held, freed) in racks_gone(stmt) {
                for l in into_racks(held) {
                    state.insert(l, Death { at: stmt.span, maybe: false, revoked: false, gone: Some((held, freed)) });
                }
            }
        }
        for l in uses::terminator_uses(&block.terminator) {
            if let Some(&d) = state.get(&l) {
                report(l, block.terminator.span, d, None);
            }
            if let Some(link) = viewed_link(l) {
                if let Some(&d) = state.get(&link) {
                    report(link, block.terminator.span, d, Some(Reader::View(l)));
                }
            }
            for link in captured_links(l) {
                if let Some(&d) = state.get(&link) {
                    report(link, block.terminator.span, d, Some(Reader::Closure(l)));
                }
            }
        }
    };

    let index: HashMap<BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    let mut entry: Vec<Option<State>> = vec![None; func.blocks.len()];
    entry[index[&func.entry_block]] = Some(State::new());
    let mut work = vec![func.entry_block];
    while let Some(b) = work.pop() {
        let bi = index[&b];
        let mut state = entry[bi].clone().unwrap_or_default();
        run(bi, &mut state, &mut |_, _, _, _| {});
        for s in cfg::successors(&func.blocks[bi].terminator) {
            let Some(&si) = index.get(&s) else { continue };
            let changed = match &mut entry[si] {
                Some(e) => join(e, &state),
                slot @ None => {
                    *slot = Some(state.clone());
                    true
                }
            };
            if changed && !work.contains(&s) {
                work.push(s);
            }
        }
    }

    let mut found = Vec::new();
    let mut reported: Vec<(LocalId, Span, Option<super::super::Via>)> = Vec::new();
    for (bi, e) in entry.iter().enumerate() {
        let Some(e) = e else { continue };
        let mut state = e.clone();
        run(bi, &mut state, &mut |l, used, d, via| {
            // Only a variable the program named; a temporary copied out of
            // one is read through that name first. A closure or a view is
            // reported under its own name, once each.
            let Some(name) = frame.name_of(l) else { return };
            let via = match via {
                Some(Reader::Closure(c)) => match frame.name_of(c) {
                    Some(n) => Some(super::super::Via::Closure(n)),
                    None => return,
                },
                Some(Reader::View(v)) => {
                    let Some(n) = frame.name_of(v) else { return };
                    let path = frame.view_in(v).and_then(|w| func.views.get(&w)).map(|w| w.path.clone()).unwrap_or_else(|| n.clone());
                    Some(super::super::Via::View { name: n, path })
                }
                None => None,
            };
            if reported.iter().any(|(r, at, v)| *r == l && *at == d.at && *v == via) {
                return;
            }
            reported.push((l, d.at, via.clone()));
            let gone = d.gone.map(|(held, freed)| {
                let rack = frame.name_of(held).unwrap_or_else(|| "the rack".to_string());
                (rack, freed)
            });
            found.push(Finding::LinkDeleted { name, used, deleted_at: d.at, maybe: d.maybe, revoked: d.revoked, gone, via });
        });
    }
    found
}

/// What reads a dead link's node without naming the link.
#[derive(Clone, Copy)]
enum Reader {
    /// A closure that captured it.
    Closure(LocalId),
    /// A view bound through it.
    View(LocalId),
}

/// What a statement deletes.
enum Deletes {
    /// The node a link names.
    Named(LocalId),
    /// Every node of a rack: `clear`. The rack's node layout, when known.
    Every(Option<crate::StructLayoutId>),
    /// Nodes a call picks, through a `deleting` parameter: every link dies
    /// but a `take` link this body was handed.
    Unnamed,
}

fn deletes(
    stmt: &MirStmt,
    deleting: &HashMap<String, Vec<bool>>,
    modes: &Modes,
    is_link: &dyn Fn(LocalId) -> bool,
    rack: &dyn Fn(LocalId) -> Option<Option<crate::StructLayoutId>>,
) -> Option<Deletes> {
    let MirStmtKind::Call { func: f, args, .. } = &stmt.kind else { return None };
    let arg = |i: usize| args.get(i).and_then(uses::operand_local);
    if f.shape.is_some_and(|s| s.empties()) {
        if let Some(node) = arg(0).and_then(rack) {
            return Some(Deletes::Every(node));
        }
    }
    if deleting.get(&f.name).is_some_and(|d| d.iter().enumerate().any(|(i, &del)| del && arg(i).is_some())) {
        return Some(Deletes::Unnamed);
    }
    if !f.shape.is_some_and(|s| s.shrinks()) {
        return None;
    }
    (0..args.len()).filter_map(|i| arg(i).filter(|&l| is_link(l) && keeps_arg(modes, f, i))).next().map(Deletes::Named)
}

/// What calling a closure deletes, as its caller sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kill {
    /// The nodes the captures at these offsets name.
    Captures(Vec<u32>),
    /// Any node: the body clears a rack, or deletes a link it can't trace
    /// to one capture.
    Every,
    /// Nodes a call it makes picks, through a `deleting` parameter.
    Unnamed,
}

/// What a closure body deletes of what its caller can see: nothing for a
/// function with no captures, or one that deletes only nodes it inserted.
pub(super) fn closure_kills(frame: &Frame, deleting: &HashMap<String, Vec<bool>>, modes: &Modes) -> Option<Kill> {
    let func = frame.func;
    let captured: HashMap<LocalId, u32> = func
        .blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|s| match &s.kind {
            MirStmtKind::LoadCapture { dst, offset, .. } => Some((*dst, *offset)),
            _ => None,
        })
        .collect();
    if captured.is_empty() {
        return None;
    }
    let is_link = |l: LocalId| func.local_ty(l).is_some_and(|t| t.as_link().is_some());
    let rack = |l: LocalId| match func.local_ty(l) {
        Some(MirType::Container(ContainerKind::Rack(node))) => Some(*node),
        _ => None,
    };
    let known = Links::of(frame);
    let capture_of = |mut l: LocalId| {
        for _ in 0..16 {
            if let Some(&o) = captured.get(&l) {
                return Some(o);
            }
            l = *frame.copied_from.get(&l)?;
        }
        None
    };
    let mut offsets = Vec::new();
    let mut unnamed = false;
    for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
        match deletes(stmt, deleting, modes, &is_link, &rack) {
            Some(Deletes::Every(_)) => return Some(Kill::Every),
            Some(Deletes::Unnamed) => unnamed = true,
            Some(Deletes::Named(victim)) => match capture_of(victim) {
                Some(o) => offsets.push(o),
                None if known.origin(victim).is_some() => {}
                None => return Some(Kill::Every),
            },
            None => {}
        }
    }
    // A closure that both forwards a rack and deletes a capture is rare;
    // reading it as deleting anything is the safe side.
    match (unnamed, offsets.is_empty()) {
        (false, true) => None,
        (false, false) => Some(Kill::Captures(offsets)),
        (true, true) => Some(Kill::Unnamed),
        (true, false) => Some(Kill::Every),
    }
}

/// Merge what reaches a block along another edge. A link dead along one
/// path and alive along another may be dead.
fn join(into: &mut State, from: &State) -> bool {
    let mut changed = false;
    for (l, d) in from {
        match into.get_mut(l) {
            Some(e) if e == d => {}
            Some(e) => {
                let merged = Death { at: e.at, maybe: true, revoked: e.revoked || d.revoked, gone: e.gone.or(d.gone) };
                if *e != merged {
                    *e = merged;
                    changed = true;
                }
            }
            None => {
                into.insert(*l, Death { maybe: true, ..*d });
                changed = true;
            }
        }
    }
    for (_, e) in into.iter_mut().filter(|(l, _)| !from.contains_key(l)) {
        if !e.maybe {
            e.maybe = true;
            changed = true;
        }
    }
    changed
}
