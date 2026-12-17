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
//! every local link into that rack's nodes dies there too (#2211).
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
use crate::{BlockId, ContainerKind, LocalId, MirStmt, MirStmtKind, MirType};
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
    // A value holding racks given away whole: the links into their nodes.
    let into_racks = |held: LocalId| -> Vec<LocalId> {
        let Some(ty) = func.local_ty(held) else { return Vec::new() };
        let nodes = program.edges.rack_nodes(ty);
        if nodes.contains(&None) {
            return links.clone();
        }
        links
            .iter()
            .copied()
            .filter(|&l| func.local_ty(l).and_then(|t| t.as_link()).is_some_and(|sid| nodes.contains(&Some(sid))))
            .collect()
    };
    let racks_gone = |stmt: &MirStmt| -> Vec<(LocalId, bool)> {
        match &stmt.kind {
            MirStmtKind::Drop { local } => vec![(*local, true)],
            MirStmtKind::Call { func: f, args, .. } => args
                .iter()
                .enumerate()
                .filter(|(i, _)| keeps_arg(modes, f, *i))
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

    let run = |bi: usize, state: &mut State, report: &mut dyn FnMut(LocalId, Span, Death)| {
        let block = &func.blocks[bi];
        for stmt in &block.statements {
            for l in uses::stmt_uses(stmt) {
                if let Some(&d) = state.get(&l) {
                    report(l, stmt.span, d);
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
                report(l, block.terminator.span, d);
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
        run(bi, &mut state, &mut |_, _, _| {});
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
    let mut reported: Vec<(LocalId, Span)> = Vec::new();
    for (bi, e) in entry.iter().enumerate() {
        let Some(e) = e else { continue };
        let mut state = e.clone();
        run(bi, &mut state, &mut |l, used, d| {
            // Only a variable the program named; a temporary copied out of
            // one is read through that name first.
            let Some(name) = frame.name_of(l) else { return };
            if reported.contains(&(l, d.at)) {
                return;
            }
            reported.push((l, d.at));
            let gone = d.gone.map(|(held, freed)| {
                let rack = frame.name_of(held).unwrap_or_else(|| "the rack".to_string());
                (rack, freed)
            });
            found.push(Finding::LinkDeleted { name, used, deleted_at: d.at, maybe: d.maybe, revoked: d.revoked, gone });
        });
    }
    found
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
