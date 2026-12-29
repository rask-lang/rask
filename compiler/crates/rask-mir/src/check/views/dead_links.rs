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
//! ```text
//! let b = rack.insert(…)
//! rack.delete(b)
//! println("{b.name}")     // E0328: `b` names a deleted node
//! ```

use crate::FuncId;
use std::collections::{HashMap, HashSet};

use super::deleting::Links;
use super::graph::Edges;
use super::rack_flow::RackFlow;
use super::tasks::footprint_closures;
use super::{Frame, Program, Region};
use crate::analysis::{cfg, uses};
use crate::check::{keeps_arg, Finding, LinkLoss, LinkReader, Modes};
use crate::{BlockId, ContainerKind, LocalId, MirConst, MirOperand, MirRValue, MirStmt, MirStmtKind, MirType, NodesGone};
use rask_ast::ty::ParamMode;
use rask_ast::Span;

/// How a link died: where, whether on every path reaching here, and how.
/// What reads its node under another name dies with it; `through` says
/// which link and how.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Death {
    at: Span,
    maybe: bool,
    how: LinkLoss,
    through: Option<Through>,
}

/// Which vector or map a call works on: the bytes it fills in a
/// variable (`p.v` is 8 bytes of `p`, a plain `v` all of `v`). One kept
/// in another container's element (`outer[0]`) is known only as that
/// container: `nested`, since which element isn't known. So is one at
/// an index known only at run time (`vs[i]`): `dynamic`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Spot {
    at: Region,
    dynamic: bool,
    nested: bool,
}

impl Spot {
    /// May the two be the same vector or map?
    fn same(self, other: Spot) -> bool {
        self.at.root == other.at.root && (self.at.off == other.at.off || !self.exact() || !other.exact())
    }

    /// Known to the byte: what sits at an index in it can be followed.
    fn exact(self) -> bool {
        !self.dynamic && !self.nested
    }
}

/// Why a local that isn't the link dies with it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Through {
    /// A closure that captured the link, or a view through it (`view`),
    /// or calls one that did.
    Captured { link: LocalId, view: Option<LocalId> },
    /// A view bound through the link, `let k = a.kids`: it sits in the
    /// node (#2297).
    Viewed(LocalId),
    /// A value holding a closure that may have captured the link (#2325,
    /// #2333).
    Held(LocalId),
}

type State = HashMap<LocalId, Death>;

/// Which write gave a variable the value it holds: a statement,
/// `[block][statement]`, or `None` for a `take` parameter's value on entry.
type Def = Option<(usize, usize)>;

/// The writes over a variable still holding a rack, or a value with racks
/// in it, that it was given earlier (`w2 = Rack.new()` after
/// `mut w2 = pass(world)`): the release pass frees the old value there.
struct Overwrites {
    /// By statement: each variable written over, with the writes its old
    /// value may have come from. A closure call can write over several.
    at: HashMap<(usize, usize), Vec<(LocalId, HashSet<Def>)>>,
    /// Before each statement: the writes each held variable's value may
    /// have come from.
    held: HashMap<(usize, usize), HashMap<LocalId, HashSet<Def>>>,
}

/// A variable holds the value a write made it own until it is moved,
/// released or its scope ends. Only uses known to leave the value in place
/// keep it held: a borrowed receiver that takes nothing out, a lend the
/// callee keeps nothing of, a part read, a store into it, a capture by
/// reference. Anything else counts as a move, so an unknown use misses a
/// free rather than inventing one. A write that only reads a place (a
/// field, a rack reached in a struct, a view a call returns) owns nothing,
/// so writing over it frees nothing.
fn overwrites(frame: &Frame, known: &Links, modes: &Modes, edges: &Edges, tracked: &dyn Fn(LocalId) -> bool) -> Overwrites {
    let func = frame.func;
    let rack_free = |l: LocalId| func.local_ty(l).is_some_and(|t| edges.rack_free(t));
    let stays = |stmt: &MirStmt, l: LocalId| match &stmt.kind {
        MirStmtKind::Assign { rvalue: MirRValue::Ref(_), .. } => true,
        MirStmtKind::Assign { dst, rvalue: MirRValue::Field { .. } } => {
            func.local_ty(*dst).is_some_and(|t| t.is_plain_scalar() || t.as_link().is_some())
        }
        MirStmtKind::Store { value, .. } => uses::operand_local(value) != Some(l),
        MirStmtKind::ZeroAggregate { .. } => true,
        MirStmtKind::ClosureCreate { captures, .. } => captures.iter().filter(|c| c.local_id == l).all(|c| c.by_ref),
        MirStmtKind::Call { dst, func: f, args, .. } => {
            let takes_out = f.moves_out()
                && args.first().and_then(uses::operand_local) == Some(l)
                && !dst.is_some_and(|d| rack_free(d) || known.only_released(d));
            !takes_out
                && (f.shape.is_some() || modes.of(f).is_some())
                && args.iter().enumerate().all(|(i, a)| uses::operand_local(a) != Some(l) || !keeps_arg(modes, f, i))
        }
        _ => false,
    };
    // What only reads a place it doesn't own.
    let view_def = |stmt: &MirStmt| match &stmt.kind {
        MirStmtKind::Assign { rvalue, .. } => {
            matches!(rvalue, MirRValue::Field { .. } | MirRValue::Ref(_) | MirRValue::Deref(_) | MirRValue::ArrayIndex { .. })
        }
        MirStmtKind::LoadCapture { .. } | MirStmtKind::BindPlace { .. } | MirStmtKind::InterfaceLend { .. } => true,
        MirStmtKind::Call { func: f, .. } => f.returns_a_view(),
        _ => false,
    };
    let stmts = || func.blocks.iter().flat_map(|b| &b.statements);
    let mut views: HashSet<LocalId> = func
        .params
        .iter()
        .enumerate()
        .filter(|&(i, _)| func.param_modes.get(i) != Some(&ParamMode::Take))
        .map(|(_, p)| p.id)
        .collect();
    loop {
        let before = views.len();
        for l in func.locals.iter().map(|l| l.id) {
            let mut defs = stmts().filter(|s| uses::stmt_def(s) == Some(l)).peekable();
            let viewing = defs.peek().is_some()
                && defs.all(|s| {
                    view_def(s) || matches!(&s.kind, MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(v)), .. } if views.contains(v))
                });
            if viewing {
                views.insert(l);
            }
        }
        if views.len() == before {
            break;
        }
    }
    let owns = |stmt: &MirStmt| {
        !view_def(stmt) && !matches!(&stmt.kind, MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(v)), .. } if views.contains(v))
    };
    // The held variables a statement's closure values may write over.
    let closure_writes = |stmt: &MirStmt, held: &Held| -> Vec<LocalId> {
        // Copying or capturing a closure value runs nothing.
        if matches!(&stmt.kind, MirStmtKind::Assign { rvalue: MirRValue::Use(_), .. } | MirStmtKind::ClosureCreate { .. }) {
            return Vec::new();
        }
        let used = uses::stmt_uses(stmt);
        held.keys().copied().filter(|&l| used.iter().any(|&c| frame.closure_fn.contains_key(&c) && known.closure_writes(c, l))).collect()
    };
    let mut out = Overwrites { at: HashMap::new(), held: HashMap::new() };
    let step = |bi: usize, held: &mut Held, out: &mut Overwrites| {
        for (si, stmt) in func.blocks[bi].statements.iter().enumerate() {
            if !held.is_empty() {
                let seen = out.held.entry((bi, si)).or_default();
                for (l, defs) in held.iter() {
                    seen.entry(*l).or_default().extend(defs.iter().copied());
                }
            }
            let written = closure_writes(stmt, held);
            match &stmt.kind {
                MirStmtKind::ScopeEnd { locals } => locals.iter().for_each(|l| {
                    held.remove(l);
                }),
                MirStmtKind::Drop { local } => {
                    held.remove(local);
                }
                _ => {
                    for u in uses::stmt_uses(stmt) {
                        if held.contains_key(&u) && !stays(stmt, u) && !written.contains(&u) {
                            held.remove(&u);
                        }
                    }
                }
            }
            for l in written {
                if let Some(old) = held.insert(l, HashSet::from([Some((bi, si))])) {
                    merge_at(out, (bi, si), l, old);
                }
            }
            if let Some(d) = uses::stmt_def(stmt).filter(|&d| tracked(d)) {
                if let Some(old) = held.remove(&d) {
                    merge_at(out, (bi, si), d, old);
                }
                if owns(stmt) {
                    held.insert(d, HashSet::from([Some((bi, si))]));
                }
            }
        }
    };
    let index: HashMap<BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    let mut entry: Vec<Option<Held>> = vec![None; func.blocks.len()];
    let owned_params = func
        .params
        .iter()
        .enumerate()
        .filter(|&(i, p)| func.param_modes.get(i) == Some(&ParamMode::Take) && tracked(p.id))
        .map(|(_, p)| (p.id, HashSet::from([None])));
    entry[index[&func.entry_block]] = Some(owned_params.collect());
    let mut work = vec![func.entry_block];
    while let Some(b) = work.pop() {
        let bi = index[&b];
        let mut held = entry[bi].clone().unwrap_or_default();
        step(bi, &mut held, &mut out);
        for t in uses::terminator_uses(&func.blocks[bi].terminator) {
            held.remove(&t);
        }
        for s in cfg::successors(&func.blocks[bi].terminator) {
            let Some(&si) = index.get(&s) else { continue };
            let changed = match &mut entry[si] {
                Some(e) => {
                    let mut grew = false;
                    for (l, defs) in &held {
                        let have = e.entry(*l).or_default();
                        let n = have.len();
                        have.extend(defs.iter().copied());
                        grew |= have.len() != n;
                    }
                    grew
                }
                slot @ None => {
                    *slot = Some(held.clone());
                    true
                }
            };
            if changed && !work.contains(&s) {
                work.push(s);
            }
        }
    }
    out
}

type Held = HashMap<LocalId, HashSet<Def>>;

/// Locals still read after their `scope_end`. A block's value is copied out
/// after the block's `scope_end` (`let w = { mut v = ...; v }` lowers to
/// `scope_end(v); w = v`), so that end hands the value on instead of
/// freeing it.
fn read_after_scope(func: &crate::MirFunction) -> HashSet<LocalId> {
    let index: HashMap<BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    // Is `l` read on some path from statement `si` of block `bi` before a
    // write to it?
    let read_from = |l: LocalId, bi: usize, si: usize| {
        let mut seen = HashSet::new();
        let mut todo = vec![(bi, si)];
        while let Some((bi, si)) = todo.pop() {
            let block = &func.blocks[bi];
            let mut written = false;
            for stmt in &block.statements[si..] {
                if uses::stmt_reads(stmt, l) {
                    return true;
                }
                if uses::stmt_def(stmt) == Some(l) {
                    written = true;
                    break;
                }
            }
            if written {
                continue;
            }
            if uses::terminator_reads(&block.terminator, l) {
                return true;
            }
            for s in cfg::successors(&block.terminator) {
                if let Some(&next) = index.get(&s) {
                    if seen.insert(next) {
                        todo.push((next, 0));
                    }
                }
            }
        }
        false
    };
    let mut out = HashSet::new();
    for (bi, b) in func.blocks.iter().enumerate() {
        for (si, stmt) in b.statements.iter().enumerate() {
            if let MirStmtKind::ScopeEnd { locals } = &stmt.kind {
                out.extend(locals.iter().copied().filter(|&l| read_from(l, bi, si + 1)));
            }
        }
    }
    out
}

fn merge_at(out: &mut Overwrites, at: (usize, usize), l: LocalId, old: HashSet<Def>) {
    let here = out.at.entry(at).or_default();
    match here.iter_mut().find(|(x, _)| *x == l) {
        Some((_, defs)) => defs.extend(old),
        None => here.push((l, old)),
    }
}

pub(super) fn check(frame: &Frame, program: &Program, modes: &Modes) -> Vec<Finding> {
    let func = frame.func;
    let is_link = |l: LocalId| func.local_ty(l).is_some_and(|t| t.as_link().is_some());
    // A tuple or array holding a required link (`let t = (a, 5)`) holds a
    // local link: the rack can't null it, so it dies as the link does.
    let held_nodes = |l: LocalId| func.local_ty(l).map(|t| program.edges.required_links(t)).unwrap_or_default();
    let is_holder = |l: LocalId| !held_nodes(l).is_empty();
    let nodes_of = |l: LocalId| match func.local_ty(l).and_then(|t| t.as_link()) {
        Some(node) => vec![node],
        None => held_nodes(l),
    };
    if func.blocks.is_empty() || !func.locals.iter().any(|l| is_link(l.id) || is_holder(l.id)) {
        return Vec::new();
    }
    let known = Links::of(frame, modes, &program.edges, &program.capture_writes, &program.rack_flow);
    // A holder built here dies with the links stored into it. One whose
    // links came some other way (a call's result, a parameter, a holder
    // stored inside it) is a link this body can't vouch for.
    let parts = holder_parts(frame, &known, &is_link, &is_holder);
    let links: Vec<LocalId> = func
        .locals
        .iter()
        .map(|l| l.id)
        .filter(|&l| is_link(l) || (is_holder(l) && !parts.contains_key(&l)))
        .collect();
    let rack = |l: LocalId| match func.local_ty(l) {
        Some(MirType::Container(ContainerKind::Rack(node))) => Some(*node),
        _ => None,
    };
    let is_rack = |l: LocalId| rack(l).is_some();
    // An `any I` box's type doesn't say what it holds, but one built here
    // from a value holding racks holds them (#2317).
    let boxed_racks: HashSet<LocalId> = func
        .blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|s| match &s.kind {
            MirStmtKind::InterfaceBox { dst, value, .. } => uses::operand_local(value)
                .filter(|&v| func.local_ty(v).is_some_and(|t| program.edges.holds_rack(t)))
                .map(|_| *dst),
            _ => None,
        })
        .collect();
    let holds_rack = |l: LocalId| {
        func.local_ty(l).is_some_and(|t| program.edges.holds_rack(t)) || boxed_racks.contains(&known.root(l))
    };

    // A delete naming `victim` kills the links with its origin and revokes
    // those this body can't vouch for.
    let named_delete = |victim: LocalId| -> Vec<(LocalId, LinkLoss)> {
        let named = known.origin(victim);
        links
            .iter()
            .filter_map(|&l| match (named, known.origin(l)) {
                (Some(x), Some(y)) if x == y => Some((l, LinkLoss::Deleted)),
                (Some(_), Some(_)) => None,
                _ => Some((l, if l == victim { LinkLoss::Deleted } else { LinkLoss::Revoked })),
            })
            .collect()
    };
    let every = |how: LinkLoss| links.iter().map(|&l| (l, how)).collect::<Vec<_>>();
    // `clear` on a rack of `T` deletes `T` nodes and no others: a link into
    // another rack's nodes survives it. A rack whose node layout isn't
    // known here may hold anything.
    // A send kills links into the racks it hands over in the same way, by
    // their node layouts.
    let of_nodes = |nodes: Option<&[crate::StructLayoutId]>, how: LinkLoss| match nodes {
        Some(ns) => links
            .iter()
            .filter(|&&l| nodes_of(l).iter().any(|n| ns.contains(n)))
            .map(|&l| (l, how))
            .collect::<Vec<_>>(),
        None => every(how),
    };
    // A `take` link parameter was handed over: the callee can't pick it.
    let handed = |o: LocalId| func.params.iter().any(|p| p.id == o);
    let unnamed = || {
        links
            .iter()
            .filter(|&&l| !known.origin(l).is_some_and(handed))
            .map(|&l| (l, LinkLoss::Revoked))
            .collect::<Vec<_>>()
    };
    // The views bound through each link: they read the node where it sits.
    let mut views_of: HashMap<LocalId, Vec<LocalId>> = HashMap::new();
    for v in func.locals.iter().map(|l| l.id) {
        let Some(w) = frame.view_in(v) else { continue };
        let Some(root) = frame.region(w).map(|r| r.root) else { continue };
        if root != v && is_link(root) {
            views_of.entry(root).or_default().push(v);
        }
    }

    // The runtime nulls a captured `Link<T>?` (#1821); only a plain link
    // stays behind in what holds the closure.
    let is_plain_link = |l: LocalId| matches!(func.local_ty(l), Some(MirType::Link(_)));
    let held_by = held_by(frame, &is_plain_link, &program.call_flows);

    // A rack made here from nothing (`Rack.new()`), with nothing moved
    // into it: it holds only nodes this body inserted.
    let made_here = |g: LocalId| {
        let g = known.root(g);
        let built = func.blocks.iter().flat_map(|b| &b.statements).any(|s| {
            matches!(&s.kind, MirStmtKind::Call { dst: Some(d), args, .. } if *d == g && args.is_empty())
        });
        // A vector's or enum's MIR type doesn't say whether it holds racks.
        let may_be_rack = |v: LocalId| match func.local_ty(v) {
            Some(MirType::Container(ContainerKind::Vec | ContainerKind::Map) | MirType::Enum(_) | MirType::Tuple(_)) => true,
            Some(MirType::Array { .. }) => true,
            _ => holds_rack(v),
        };
        built && !known.holds_moved(g, &may_be_rack)
    };
    // The racks whose nodes a rack, or a value built here holding racks
    // (`Holder(r: Rack.new())`), can hold, when each holds only nodes
    // inserted into it here (#2388, #2394). A link into a rack kept in
    // such a value is homed at the value, so its root counts too.
    let rack_sources = |r: LocalId| known.sources(r).or_else(|| known.fresh(r).then(|| vec![r]));
    // A vector or map whose racks all came from such racks
    // (`v.push(pass(world))`, `v = wrapv(world)`). Its MIR type doesn't
    // say what it holds, so one that got no rack holds none.
    let is_container = |l: LocalId| matches!(func.local_ty(l), Some(MirType::Container(ContainerKind::Vec | ContainerKind::Map)));
    let container_racks = |root: LocalId| known.sources(root).filter(|racks| racks.len() > 1);
    let own_nodes = |l: LocalId| -> Option<Vec<LocalId>> {
        let root = known.root(l);
        if is_rack(l) {
            return rack_sources(root);
        }
        if is_container(l) {
            return container_racks(root);
        }
        if !holds_rack(l) {
            return None;
        }
        let mut all = vec![root];
        for r in known.filled_with(root)? {
            all.extend(rack_sources(r)?);
        }
        Some(all)
    };
    // The links such a value takes with it: those inserted into one of its
    // racks, and untraced ones read out of one.
    let of_new = |racks: &[LocalId], how: LinkLoss| -> Vec<(LocalId, LinkLoss)> {
        let out: HashSet<LocalId> = racks.iter().flat_map(|&r| known.read_out_of(r)).collect();
        links
            .iter()
            .filter(|&&l| match known.rack_home(l) {
                Some(h) => racks.contains(&h),
                None => out.contains(&l),
            })
            .map(|&l| (l, how))
            .collect()
    };
    // The links into the racks a value handed away holds. A link into a
    // rack of another node type survives, as does one into a rack this
    // body keeps under another name, and one this body didn't insert when
    // the rack given was made here. A rack that moved on under a new name
    // (`w2 = pass(world)` then `eat(w2)`) may be what is given (#2394).
    let gave = |g: LocalId| -> Vec<(LocalId, LinkLoss)> {
        let nodes = func.local_ty(g).map(|t| program.edges.rack_nodes(t)).unwrap_or_default();
        let gone = known.root(g);
        if let Some(racks) = own_nodes(g) {
            return of_new(&racks, LinkLoss::Revoked);
        }
        links
            .iter()
            .copied()
            .filter(|&l| {
                if !nodes.is_empty() && !nodes.contains(&None) && !nodes_of(l).iter().any(|&n| nodes.contains(&Some(n))) {
                    return false;
                }
                if known.rack_home(l) == Some(gone) {
                    return true;
                }
                if made_here(g) {
                    return known.rack_home(l).is_none() && known.read_out_of(gone).contains(&l);
                }
                !known.stays_put(l)
            })
            .map(|l| (l, LinkLoss::Revoked))
            .collect()
    };

    // A local this frame releases: not a parameter it borrows.
    let owned = |l: LocalId| match func.params.iter().position(|p| p.id == l) {
        Some(i) => func.param_modes.get(i) == Some(&ParamMode::Take),
        None => true,
    };
    // A rack, or a value holding racks, still this body's where its scope
    // ends, so `scope_end` frees it.
    // A vector's type doesn't say it holds racks; one a rack was pushed
    // into (`v.push(world)`) does.
    // So does a struct a vector of racks moved into (`Bag(racks: v)`).
    let keeps_rack = |root: LocalId| known.keeps_rack(root, &|v| is_rack(v) || holds_rack(v));
    let handed_on = read_after_scope(func);
    let racks_in = |l: LocalId| {
        let root = known.root(l);
        keeps_rack(root) || is_container(root) && container_racks(root).is_some()
    };
    let ends_here = |l: LocalId| {
        if handed_on.contains(&l) {
            return false;
        }
        let root = known.root(l);
        (is_rack(l) || holds_rack(l) || racks_in(l)) && owned(root) && known.stays_home(root)
    };
    let overwritten = overwrites(frame, &known, modes, &program.edges, &|l| is_rack(l) || holds_rack(l) || racks_in(l));
    let mut defs_of: HashMap<LocalId, Vec<(usize, usize)>> = HashMap::new();
    for (bi, b) in func.blocks.iter().enumerate() {
        for (si, s) in b.statements.iter().enumerate() {
            if let Some(l) = uses::stmt_def(s) {
                defs_of.entry(l).or_default().push((bi, si));
            }
        }
    }
    let def_at = |l: LocalId| defs_of.get(&l).and_then(|v| v.first()).copied();
    // Did `d` hold a value from one of `old` just before statement `at`?
    let held_then = |at: (usize, usize), d: LocalId, old: &HashSet<Def>| {
        overwritten.held.get(&at).and_then(|h| h.get(&d)).is_some_and(|defs| !defs.is_disjoint(old))
    };
    // The links freed with the old value of `d`, written over at a point
    // where it may hold a value from one of `old`. Racks handed to those
    // writes go with it, and so do links into `d` itself, and racks moved
    // into it, made while it held that value. A link made while it held
    // another value points into that one.
    let freed_old = |var: LocalId, old: &HashSet<Def>| -> Vec<(LocalId, LinkLoss)> {
        let d = known.root(var);
        // A container a rack may have left by any route (`v.remove(0)` in a
        // loop, a `mutate` helper) frees what it holds no more surely here
        // than at its scope end or `discard`.
        if is_container(d) && !known.stays_whole(d) {
            return Vec::new();
        }
        let mut handed: Vec<LocalId> = Vec::new();
        // The definitions the old value came from. A copy out of another
        // name in the chain (`w = _7` after `_7 = pass(r)`) carries that
        // name's value, and one fed from the variable itself (`w = pass(w)`)
        // carries what it held there.
        let mut olds: HashSet<Def> = old.clone();
        let mut todo: Vec<(usize, usize)> = old.iter().flatten().copied().collect();
        let mut seen_defs = HashSet::new();
        while let Some((bi, si)) = todo.pop() {
            if !seen_defs.insert((bi, si)) {
                continue;
            }
            let mut feed = |u: LocalId, handed: &mut Vec<LocalId>, todo: &mut Vec<(usize, usize)>| {
                if known.root(u) != d {
                    handed.push(known.root(u));
                    // A name defined once (`_9 = pass(w)`) carries what that
                    // one definition was handed, the variable itself included.
                    if let Some([only]) = defs_of.get(&u).map(Vec::as_slice) {
                        todo.push(*only);
                    }
                } else if u == var {
                    let before = overwritten.held.get(&(bi, si)).and_then(|h| h.get(&var));
                    for def in before.into_iter().flatten() {
                        olds.insert(*def);
                        todo.extend(*def);
                    }
                } else {
                    todo.extend(defs_of.get(&u).into_iter().flatten().copied());
                }
            };
            let stmt = &func.blocks[bi].statements[si];
            match &stmt.kind {
                MirStmtKind::Call { func: f, args, .. } => {
                    for (i, a) in args.iter().enumerate() {
                        let Some(u) = uses::operand_local(a) else { continue };
                        let borrowed = match f.shape {
                            Some(_) => i == 0 && f.borrows_receiver() && !f.moves_out() && !f.returns_a_view(),
                            None => modes.of(f).and_then(|m| m.get(i)) == Some(&ParamMode::Borrow),
                        };
                        if !borrowed && !func.local_ty(u).is_some_and(|t| program.edges.rack_free(t)) {
                            feed(u, &mut handed, &mut todo);
                        }
                    }
                }
                MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(u)) | MirRValue::WrapSome(MirOperand::Local(u)), .. } => {
                    feed(*u, &mut handed, &mut todo)
                }
                _ => {}
            }
        }
        let old = &olds;
        // What a handed value holds, as far as it is traced.
        let mut inside: HashSet<LocalId> = HashSet::new();
        while let Some(h) = handed.pop() {
            if h == d || !inside.insert(h) {
                continue;
            }
            handed.extend(known.sources(h).into_iter().flatten());
            handed.extend(known.filled_with(h).into_iter().flatten());
            handed.extend(known.kept_into(h).map(|(_, v)| v));
        }
        let out_of: HashSet<LocalId> = inside.iter().flat_map(|&r| known.read_out_of(r)).collect();
        // Was the rack `r` moved into `d`, directly or through holders,
        // while it held the old value?
        let moved_in = |r: LocalId| {
            let mut todo = vec![r];
            let mut seen = HashSet::new();
            while let Some(v) = todo.pop() {
                if !seen.insert(v) {
                    continue;
                }
                for (at, h) in known.kept_from(v) {
                    if h == d && held_then(at, var, old) {
                        return true;
                    }
                    todo.push(h);
                }
            }
            false
        };
        let made_then = |l: LocalId| {
            let made = known.origin(l).unwrap_or(l);
            def_at(made).is_some_and(|at| held_then(at, var, old))
        };
        links
            .iter()
            .filter(|&&l| {
                let rack = known.inserted_into(l);
                match known.rack_home(l) {
                    _ if rack.is_some_and(|r| inside.contains(&r)) => true,
                    _ if rack == Some(d) => made_then(l),
                    Some(h) if inside.contains(&h) => true,
                    Some(h) if h == d => match rack {
                        Some(r) if r != d && known.kept_from(r).next().is_some() => moved_in(r),
                        _ => made_then(l),
                    },
                    Some(_) => false,
                    None => out_of.contains(&l) || known.read_out_of(d).contains(&l) && made_then(l),
                }
            })
            .map(|&l| (l, LinkLoss::RackFreed))
            .collect()
    };
    // Where a death is shown. `scope_end` has no place in the source; the
    // variable's `let` stands in for it.
    let shown_at = |stmt: &MirStmt| match &stmt.kind {
        MirStmtKind::ScopeEnd { locals } => locals
            .iter()
            .find(|&&l| ends_here(l))
            .and_then(|&l| func.blocks.iter().flat_map(|b| &b.statements).find(|s| uses::stmt_def(s) == Some(l)))
            .map_or(stmt.span, |s| s.span),
        _ => stmt.span,
    };
    // Freeing a rack frees its nodes. Links traced to another rack
    // local survive; any other link may point into this one. What a
    // value holding racks holds isn't traced, so freeing one kills all.
    let freed = |local: LocalId| -> Vec<(LocalId, LinkLoss)> {
        if let Some(racks) = own_nodes(local) {
            return of_new(&racks, LinkLoss::RackFreed);
        }
        if is_rack(local) {
            let gone = known.root(local);
            // The rack freed may itself be one reached inside a
            // container, which any untraced rack can be. Or it is a rack
            // that moved here under a new name: `w2 = pass(world)` then
            // `discard w2` frees `world`'s nodes (#2335), so a link into
            // a rack that doesn't provably stay home dies too.
            return links
                .iter()
                .filter(|&&l| known.rack_of(l) == Some(gone) || !known.stays_put(l))
                .map(|&l| (l, LinkLoss::RackFreed))
                .collect();
        }
        if holds_rack(local) {
            return every(LinkLoss::RackFreed);
        }
        // A vector's type doesn't say it holds racks, but a link into
        // a rack reached inside this value does.
        let gone = known.root(local);
        links
            .iter()
            .filter(|&&l| known.rack_home(l) == Some(gone))
            .map(|&l| (l, LinkLoss::RackFreed))
            .collect()
    };

    // Which blocks each block reaches after leaving it.
    let after_entry: Vec<HashSet<BlockId>> = func
        .blocks
        .iter()
        .map(|b| cfg::successors(&b.terminator).into_iter().flat_map(|s| cfg::reachable_from(func, s)).collect())
        .collect();
    // Does the statement at `a` run before the one at `b`, and never again
    // after it? A statement both reach again (both in one loop) may come
    // next, not before.
    let comes_before = |a: (usize, usize), b: (usize, usize)| {
        (a.0 == b.0 && a.1 < b.1)
            || a.0 != b.0 && after_entry[a.0].contains(&func.blocks[b.0].id) && !after_entry[b.0].contains(&func.blocks[a.0].id)
    };

    // The element a call took out of a container (`v[0] = r2` hands back
    // the old `v[0]`), with the index or key it was taken at, if the call
    // names one (`pop` doesn't), and where. Freeing it kills links into a
    // rack read out at the same index or key, and into a rack moved into
    // that container before, unless it went in at an index or key provably
    // different.
    let mut taken_out: HashMap<LocalId, (Spot, Option<&MirOperand>, (usize, usize))> = HashMap::new();
    let mut read_at: HashMap<LocalId, (Spot, &MirOperand)> = HashMap::new();
    // What a call moved into a container: the value's root, the
    // container's, where, and the index or key when the call names one
    // (`v[0] = r`, `m.insert(1, r)`; a push names none).
    let mut put_in: Vec<(LocalId, Spot, (usize, usize), Option<&MirOperand>)> = Vec::new();
    // Every call on a vector, by the vector's root, with what it does to
    // where elements sit: one may move them to other indexes
    // (`insert(0, x)`, `remove(0)`, `swap`).
    let mut vec_calls: Vec<(Spot, (usize, usize), VecStep)> = Vec::new();
    // Where the vector or map `l` is, or points at, sits.
    let spot = |l: LocalId| -> Spot {
        if let Some(r) = frame.containers.get(&l) {
            return Spot { at: Region { root: known.root(r.root), ..*r }, dynamic: false, nested: true };
        }
        let p = frame.place(l);
        let len = if p.dynamic { u32::MAX } else { p.len };
        Spot { at: Region { root: known.root(p.root), off: p.off, len }, dynamic: p.dynamic, nested: false }
    };
    // A call's receiver is a container when it is one, or points at one:
    // a variable, or a field of one (`&p.racks` for a method with a Rask
    // body).
    let typed = |l: LocalId, want: &dyn Fn(&MirType) -> bool| {
        let p = frame.place(l);
        func.local_ty(l).is_some_and(want)
            || !p.dynamic && func.local_ty(p.root).and_then(|t| program.edges.fields().type_at(t, p.off)).is_some_and(want)
    };
    let is_vec_at = |l: LocalId| typed(l, &|t| matches!(t, MirType::Container(ContainerKind::Vec)));
    let is_container_at = |l: LocalId| typed(l, &|t| matches!(t, MirType::Container(_)));
    let mut used: HashSet<LocalId> = HashSet::new();
    for (bi, b) in func.blocks.iter().enumerate() {
        for (si, s) in b.statements.iter().enumerate() {
            used.extend(uses::stmt_uses(s));
            let MirStmtKind::Call { dst, func: f, args } = &s.kind else { continue };
            let Some(recv) = args.first().and_then(uses::operand_local) else { continue };
            // The container the call works on. A method with a Rask body
            // takes `mutate self` as `&v`, a native one takes `v` itself;
            // both are `v` here (#2519). One in a field (`p.v.push(r)`)
            // is the field's bytes (#2666).
            let container = spot(recv);
            if is_vec_at(recv) {
                let step = if container.nested { VecStep::Unknown } else { VecStep::of(f, args, modes) };
                vec_calls.push((container, (bi, si), step));
            }
            // A call with a Rask body (`try_push`) has no shape; its
            // parameter modes say the same: `mutate self`, `take` value.
            let mode = |i: usize| modes.of(f).and_then(|m| m.get(i).copied());
            let fills_receiver = match f.shape {
                Some(_) => f.borrows_receiver(),
                None => mode(0) == Some(ParamMode::Mutate),
            };
            let gives = |i: usize| match f.shape {
                Some(_) => f.gives(i),
                None => mode(i) == Some(ParamMode::Take),
            };
            // An index into an element's container isn't one into the
            // outer container.
            let index = args.get(1).filter(|_| !container.nested);
            if fills_receiver && is_container_at(recv) {
                let index = index.filter(|_| f.moves_out());
                for (i, a) in args.iter().enumerate().skip(if index.is_some() { 2 } else { 1 }) {
                    if let (true, Some(v)) = (gives(i), uses::operand_local(a)) {
                        put_in.push((known.root(v), container, (bi, si), index));
                    }
                }
            }
            let Some(d) = dst else { continue };
            if f.moves_out() {
                taken_out.insert(*d, (container, index, (bi, si)));
                continue;
            }
            let Some(at) = index else { continue };
            if f.returns_a_view() && f.viewed_argument() == Some(0) {
                read_at.insert(*d, (container, at));
            }
        }
        uses::visit_terminator_operands(&b.terminator, &mut |op| used.extend(uses::operand_local(op)));
    }
    // The constant an index is: written in place, or held by a local
    // written once (`m.insert(1, r)` passes `1` through one).
    // A local whose address is taken (`down(mutate i)`, a closure
    // capturing it) can be written through that address, which isn't a
    // definition, so it holds no known constant.
    let addressed: HashSet<LocalId> = func
        .blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|st| match &st.kind {
            MirStmtKind::Assign { rvalue: MirRValue::Ref(l), .. } => Some(known.root(*l)),
            _ => None,
        })
        .collect();
    let constant = |op: &MirOperand| -> Option<MirConst> {
        match op {
            MirOperand::Constant(c) => Some(c.clone()),
            MirOperand::Local(l) if addressed.contains(&known.root(*l)) => None,
            MirOperand::Local(l) => match defs_of.get(l).map(Vec::as_slice) {
                Some(&[(bi, si)]) => match &func.blocks[bi].statements[si].kind {
                    MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Constant(c)), .. } => Some(c.clone()),
                    _ => None,
                },
                _ => None,
            },
        }
    };
    let same_constant = |x: &MirConst, y: &MirConst| match (x, y) {
        (MirConst::Int(x), MirConst::Int(y)) => Some(x == y),
        (MirConst::Bool(x), MirConst::Bool(y)) => Some(x == y),
        (MirConst::Char(x), MirConst::Char(y)) => Some(x == y),
        (MirConst::String(x), MirConst::String(y)) => Some(x == y),
        _ => None,
    };
    let same_index = |a: &MirOperand, b: &MirOperand| match (a, b) {
        // One index variable is one index only when nothing writes it again
        // (`mut i`; `i = 1` between the read and the write).
        (MirOperand::Local(x), MirOperand::Local(y)) if known.root(*x) == known.root(*y) => {
            let once = |l: LocalId| defs_of.get(&l).map_or(0, Vec::len) <= 1;
            [*x, *y, known.root(*x)].into_iter().all(once)
        }
        _ => matches!((constant(a), constant(b)), (Some(x), Some(y)) if same_constant(&x, &y) == Some(true)),
    };
    let differs = |a: &MirOperand, b: &MirOperand| {
        matches!((constant(a), constant(b)), (Some(x), Some(y)) if same_constant(&x, &y) == Some(false))
    };
    let element_freed = |d: LocalId| -> Vec<(LocalId, LinkLoss)> {
        let Some(&(recv, at, taken)) = taken_out.get(&d) else { return Vec::new() };
        // How the rack `r` sits in `recv` while the element is taken: at
        // this index or key for sure, or maybe. Through holders too:
        // `inner.push(r)` then `outer.push(inner)`.
        let sits = |r: LocalId| -> Option<LinkLoss> {
            let mut holders = vec![r];
            let mut todo = vec![r];
            while let Some(v) = todo.pop() {
                for (_, h) in known.kept_from(v) {
                    if !holders.contains(&h) {
                        holders.push(h);
                        todo.push(h);
                    }
                }
            }
            // A key never moves. An index does, when another call on the
            // vector runs between the put and the take; those calls are
            // followed when they all run, in order, right after the put in
            // its block (`v.push(r)`, `let back = v.pop()`: the pop hands
            // `r` back, so a later write can't free it; #2520).
            let step_at = |at: (usize, usize)| {
                vec_calls.iter().find(|&&(c, p, _)| c.same(recv) && p == at).map_or(VecStep::Unknown, |&(_, _, s)| s)
            };
            // The vector can change only through the calls followed here
            // while nothing else reaches it: not `grow(5, mutate v)`, not a
            // closure holding `&v`, not a move of `v`. Anything else that
            // names the vector, or an address of it, means where the rack
            // sits isn't known.
            let rooted = |l: LocalId| spot(l).at.overlaps(recv.at);
            // Only a vector: a map's keys stay put whatever reaches it.
            let is_vec = vec_calls.iter().any(|&(c, _, _)| c.same(recv));
            let escaped = is_vec && func.blocks.iter().enumerate().any(|(bi, b)| {
                b.statements.iter().enumerate().any(|(si, st)| {
                    if !uses::stmt_uses(st).into_iter().any(rooted) {
                        return false;
                    }
                    match &st.kind {
                        MirStmtKind::Assign { rvalue: MirRValue::Ref(_), .. } | MirStmtKind::Drop { .. } => false,
                        // Another name for the same vector (`v` bound from
                        // `Vec.new()`'s temporary, `p.v` read out of `p`).
                        MirStmtKind::Assign { dst, rvalue: MirRValue::Use(_) | MirRValue::Field { .. } | MirRValue::BinaryOp { .. } }
                            if rooted(*dst) => false,
                        // A vector stored into the field (`Pool(v: Vec.new())`)
                        // replaces it; storing it elsewhere moves it.
                        MirStmtKind::Store { value, .. } => uses::operand_local(value).is_some_and(rooted),
                        MirStmtKind::Call { args, .. } => {
                            !vec_calls.iter().any(|&(c, p, _)| c.same(recv) && p == (bi, si))
                                || args.iter().skip(1).filter_map(uses::operand_local).any(rooted)
                        }
                        _ => true,
                    }
                })
            });
            // A rack taken back out stays out only while what took it is
            // left alone until the take: `v.push(unwrap(back))` puts it
            // back in.
            let kept_out = |at: (usize, usize)| -> bool {
                let MirStmtKind::Call { dst: Some(d), .. } = &func.blocks[at.0].statements[at.1].kind else { return false };
                !func.blocks.iter().enumerate().any(|(bi, b)| {
                    b.statements.iter().enumerate().any(|(si, st)| {
                        let p = (bi, si);
                        let held = |l: LocalId| known.root(l) == known.root(*d);
                        let rename = matches!(&st.kind, MirStmtKind::Assign { dst, rvalue: MirRValue::Use(_) } if held(*dst));
                        p != at && p != taken && !comes_before(p, at) && !comes_before(taken, p) && !rename
                            && uses::stmt_uses(st).into_iter().any(held)
                    })
                })
            };
            let followed = |put: (usize, usize)| -> Option<LinkLoss> {
                if escaped {
                    return Some(LinkLoss::ElementFreed);
                }
                let between: Vec<(usize, usize)> = vec_calls
                    .iter()
                    .filter(|&&(c, p, _)| c.same(recv) && p != put && p != taken && !comes_before(p, put) && !comes_before(taken, p))
                    .map(|&(_, p, _)| p)
                    .collect();
                let in_order = between.iter().all(|p| p.0 == put.0 && p.1 > put.1 && (taken.0 != put.0 || p.1 < taken.1));
                let mut pos = if in_order { Slot::put_by(step_at(put), &constant) } else { Slot::Lost };
                let mut steps: Vec<usize> = between.iter().map(|p| p.1).collect();
                steps.sort_unstable();
                for si in steps {
                    pos = pos.after(step_at((put.0, si)), &constant);
                    if pos == Slot::Out {
                        if !kept_out((put.0, si)) {
                            pos = Slot::Lost;
                        }
                        break;
                    }
                }
                pos.taken_by(step_at(taken), &constant)
            };
            put_in
                .iter()
                .filter(|&&(v, c, put, _)| c.same(recv) && holders.contains(&v) && comes_before(put, taken))
                .filter_map(|&(_, c, put, index)| {
                    // Not the same vector for sure, or not the same element
                    // of the outer one (`outer[0].push(r)`, `outer[1].pop()`).
                    if !c.exact() || !recv.exact() {
                        return Some(LinkLoss::ElementFreed);
                    }
                    let alone = !vec_calls.iter().any(|&(c, p, _)| {
                        c.same(recv) && p != put && p != taken && !comes_before(p, put) && !comes_before(taken, p)
                    });
                    match (index, at) {
                        (Some(i), Some(at)) if alone && same_index(i, at) => Some(LinkLoss::RackFreed),
                        (Some(i), Some(at)) if alone && !escaped && differs(i, at) => None,
                        _ => followed(put),
                    }
                })
                .min_by_key(|how| *how != LinkLoss::RackFreed)
        };
        links
            .iter()
            .filter_map(|&l| {
                let rack = known.inserted_into(l)?;
                if read_at.get(&rack).is_some_and(|&(c, i)| c.exact() && recv.exact() && c.same(recv) && at.is_some_and(|at| same_index(i, at))) {
                    return Some((l, LinkLoss::RackFreed));
                }
                sits(rack).map(|how| (l, how))
            })
            .collect()
    };

    // A container frees with it the elements taken out of another one
    // and moved in (`w.push(v.remove(0))`), as surely as the take had
    // them (#2666). A payload unwrapped from a `pop` is what it took.
    let moved_in_freed = |l: LocalId| -> Vec<(LocalId, LinkLoss)> {
        let here = spot(l);
        let came_from = |v: LocalId| known.root(frame.payload_of.get(&v).copied().unwrap_or(v));
        let moved_in: HashSet<LocalId> =
            put_in.iter().filter(|&&(_, c, _, _)| c.exact() && here.exact() && c.same(here)).map(|&(v, ..)| came_from(v)).collect();
        taken_out.keys().filter(|&&d| moved_in.contains(&known.root(d))).flat_map(|&d| element_freed(d)).collect()
    };

    // Overwriting a slot (`p.conns = Rack.new()`) frees the rack it held:
    // one stored there by a write that may come before, with whatever was
    // moved into that, or one read out of it. A slot behind a pointer or
    // at an index known only at run time isn't traced.
    let slot_freed = |at: (usize, usize), addr: LocalId, offset: u32, ty: &MirType| -> Vec<(LocalId, LinkLoss)> {
        let place = frame.place(addr);
        if place.dynamic || place.through {
            return Vec::new();
        }
        let holder = known.root(place.root);
        let lo = place.off.saturating_add(offset);
        let hi = lo.saturating_add(rask_layout::size_of(ty, frame.target));
        let overlaps = |off: u32, len: u32| off < hi && lo < off.saturating_add(len);
        let mut held: HashSet<LocalId> = HashSet::new();
        for (bi, b) in func.blocks.iter().enumerate() {
            for (si, s) in b.statements.iter().enumerate() {
                let MirStmtKind::Store { addr: a, offset: o, value: MirOperand::Local(v), store_size, .. } = &s.kind else { continue };
                let p = frame.place(*a);
                if known.root(p.root) == holder && !p.dynamic && !p.through && overlaps(p.off.saturating_add(*o), *store_size) && comes_before((bi, si), at) {
                    held.insert(known.root(*v));
                }
            }
        }
        for l in func.locals.iter().map(|l| l.id) {
            let p = frame.place(l);
            if l != addr && p.root != l && known.root(p.root) == holder && !p.dynamic && is_rack(l) && overlaps(p.off, p.len) {
                held.insert(known.root(l));
            }
        }
        let mut todo: Vec<LocalId> = held.iter().copied().collect();
        while let Some(h) = todo.pop() {
            for (_, v) in known.kept_into(h) {
                if held.insert(v) {
                    todo.push(v);
                }
            }
        }
        links
            .iter()
            .filter(|&&l| known.inserted_into(l).is_some_and(|r| held.contains(&r)))
            .map(|&l| (l, LinkLoss::RackFreed))
            .collect()
    };

    // The links a statement kills, after it has read its operands.
    let kills = |stmt: &MirStmt| -> Vec<(LocalId, LinkLoss)> {
        if let MirStmtKind::ClosureCall { closure, .. } = &stmt.kind {
            let Some((body, captures)) = frame.closure_fn.get(closure) else { return Vec::new() };
            return match program.link_kills.get(body) {
                Some(Kill::Every) => every(LinkLoss::Revoked),
                Some(Kill::Unnamed) => unnamed(),
                Some(Kill::Captures(offsets)) => captures
                    .iter()
                    .filter(|c| offsets.contains(&c.offset))
                    .flat_map(|c| named_delete(c.local_id))
                    .collect(),
                None => Vec::new(),
            };
        }
        // `discard v` frees what a container still holds, judged as at
        // its scope end: a rack it may have handed back (`v.remove(0)`)
        // isn't freed with it.
        if let MirStmtKind::Drop { local } = &stmt.kind {
            if is_container(known.root(*local)) && !ends_here(*local) {
                return Vec::new();
            }
            let mut killed = freed(*local);
            killed.extend(element_freed(*local));
            killed.extend(moved_in_freed(*local));
            return killed;
        }
        // Before the release pass a value's end is `scope_end`, which frees
        // it when it is still this body's there. A rack that never leaves
        // (`w2 = pass(world)` read in place) is; one handed on anywhere may
        // not be, and a miss is safer than a false refusal.
        if let MirStmtKind::ScopeEnd { locals } = &stmt.kind {
            return locals
                .iter()
                .filter(|&&l| ends_here(l))
                .flat_map(|&l| {
                    let gone = freed(l).into_iter().chain(element_freed(l)).chain(moved_in_freed(l));
                    gone.map(|(k, how)| (k, if how == LinkLoss::ElementFreed { how } else { LinkLoss::RackOutOfScope })).collect::<Vec<_>>()
                })
                .collect();
        }
        let racks = Racks { params: &program.rack_params, flow: &program.rack_flow };
        match deletes(stmt, &program.deleting, &racks, modes, &is_link, &rack, &holds_rack) {
            Some(Deletes::Named(victim)) => named_delete(victim),
            Some(Deletes::Every(node)) => of_nodes(node.as_ref().map(std::slice::from_ref), LinkLoss::Revoked),
            // A link survives only when its rack provably never moves in this
            // body: `world.snapshot()` crossing to a task leaves `world`'s
            // links alive. A rack that moves anywhere (`w2 = world`, out of an
            // `if`, through a call that returns it) may be what left.
            Some(Deletes::Left(nodes)) => of_nodes(nodes.as_deref(), LinkLoss::RackLeft)
                .into_iter()
                .filter(|&(l, _)| !known.stays_put(l))
                .collect(),
            Some(Deletes::Unnamed) => unnamed(),
            Some(Deletes::Gave(given)) => given.iter().flat_map(|&g| gave(g)).collect(),
            None => Vec::new(),
        }
    };

    // A holder built here dies with the first of its links a statement kills.
    let kills = |stmt: &MirStmt| -> Vec<(LocalId, LinkLoss)> {
        let mut killed = kills(stmt);
        for (&h, ps) in &parts {
            if let Some(&(_, how)) = killed.iter().find(|(l, _)| ps.contains(l)) {
                killed.push((h, how));
            }
        }
        killed
    };

    // A dead holder is read when a link comes out of it, or when it goes,
    // whole, where that may happen. Copying it copies its death; releasing
    // it or reading its other parts follows no link.
    let read_through = |stmt: &MirStmt, h: LocalId| -> Option<Option<u32>> {
        match &stmt.kind {
            MirStmtKind::Assign { dst, rvalue: MirRValue::Field { base: MirOperand::Local(b), field_index, .. } } if *b == h => {
                (is_link(*dst) || is_holder(*dst)).then_some(Some(*field_index))
            }
            MirStmtKind::Assign { dst, rvalue: MirRValue::ArrayIndex { base: MirOperand::Local(b), .. } } if *b == h => {
                (is_link(*dst) || is_holder(*dst)).then_some(None)
            }
            MirStmtKind::Call { func: f, .. } if !f.runtime => Some(None),
            MirStmtKind::ClosureCall { .. } | MirStmtKind::InterfaceCall { .. } => Some(None),
            _ => None,
        }
    };

    let run = |bi: usize, state: &mut State, report: &mut dyn FnMut(LocalId, Span, Death, Option<u32>)| {
        let block = &func.blocks[bi];
        for (si, stmt) in block.statements.iter().enumerate() {
            // A closure holding a dead link may be released or copied, or
            // read back out of what holds it; only calling it, or handing it
            // on, follows the link.
            let copied = match &stmt.kind {
                MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(s)) } => state
                    .get(s)
                    .filter(|d| matches!(d.through, Some(Through::Captured { .. } | Through::Held(_))) || is_holder(*s))
                    .map(|&d| (*dst, d)),
                MirStmtKind::Assign { dst, .. } | MirStmtKind::Call { dst: Some(dst), func: crate::FunctionRef { runtime: true, .. }, .. }
                    if may_hold_closure(func.local_ty(*dst)) =>
                {
                    uses::stmt_uses(stmt)
                        .into_iter()
                        .filter_map(|u| state.get(&u))
                        .find(|d| matches!(d.through, Some(Through::Captured { .. } | Through::Held(_))))
                        .map(|&d| (*dst, d))
                }
                _ => None,
            };
            let releases = matches!(
                stmt.kind,
                MirStmtKind::ClosureDrop { .. } | MirStmtKind::Drop { .. } | MirStmtKind::RcInc { .. } | MirStmtKind::RcDec { .. }
            );
            for l in uses::stmt_uses(stmt) {
                if let Some(&d) = state.get(&l) {
                    if d.through.is_some() && (copied.is_some() || releases) {
                        continue;
                    }
                    if is_holder(l) {
                        if let Some(part) = read_through(stmt, l) {
                            report(l, stmt.span, d, part);
                        }
                        continue;
                    }
                    report(l, stmt.span, d, None);
                }
            }
            if let Some(d) = uses::stmt_def(stmt) {
                state.remove(&d);
            }
            if let Some((dst, d)) = copied {
                state.insert(dst, d);
            }
            let mut killed = kills(stmt);
            for (d, old) in overwritten.at.get(&(bi, si)).into_iter().flatten() {
                killed.extend(freed_old(*d, old));
            }
            if let MirStmtKind::ReleaseSlot { addr, offset, ty } = &stmt.kind {
                killed.extend(slot_freed((bi, si), *addr, *offset, ty));
            }
            // A taken-out element nothing reads is released right here.
            if let MirStmtKind::Call { dst: Some(d), func: f, .. } = &stmt.kind {
                if f.moves_out() && !used.contains(d) {
                    killed.extend(element_freed(*d));
                }
            }
            let at = if killed.is_empty() { stmt.span } else { shown_at(stmt) };
            for (l, how) in killed {
                let death = Death { at, maybe: false, how, through: None };
                state.insert(l, death);
                for &v in views_of.get(&l).into_iter().flatten() {
                    state.insert(v, Death { through: Some(Through::Viewed(l)), ..death });
                }
                // Also a closure that captured it or a view through it, or
                // calls one that did.
                let views = views_of.get(&l).map_or(&[][..], Vec::as_slice);
                for &c in frame.closure_fn.keys() {
                    let captured = footprint_closures(frame, c).into_iter().find_map(|inner| {
                        frame.closure_fn[&inner].1.iter().find_map(|x| match x.local_id {
                            x if x == l => Some(None),
                            x if views.contains(&x) => Some(Some(x)),
                            _ => None,
                        })
                    });
                    if let Some(view) = captured {
                        state.insert(c, Death { through: Some(Through::Captured { link: l, view }), ..death });
                    }
                }
                for &h in held_by.get(&l).into_iter().flatten() {
                    state.entry(h).or_insert(Death { through: Some(Through::Held(l)), ..death });
                }
            }
        }
        for l in uses::terminator_uses(&block.terminator) {
            if let Some(&d) = state.get(&l) {
                report(l, block.terminator.span, d, None);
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
    let mut reported: Vec<(LocalId, Span)> = Vec::new();
    for (bi, e) in entry.iter().enumerate() {
        let Some(e) = e else { continue };
        let mut state = e.clone();
        run(bi, &mut state, &mut |l, used, d, part| {
            // Only a variable the program named; a temporary copied out of
            // one is read through that name first.
            let Some(name) = frame.name_of(l) else { return };
            let name = match (part, func.local_ty(l)) {
                (Some(i), Some(MirType::Tuple(_))) => format!("{name}.{i}"),
                _ => name,
            };
            if reported.contains(&(l, d.at)) {
                return;
            }
            reported.push((l, d.at));
            let link_name = |link: LocalId| frame.name_of(link).unwrap_or_else(|| "a link".to_string());
            let view_path = |v: LocalId, name: &str| {
                frame.view_in(v).and_then(|w| func.views.get(&w)).map_or_else(|| name.to_string(), |w| w.path.clone())
            };
            let (name, reader) = match d.through {
                None => (name, None),
                Some(Through::Captured { link, view }) => {
                    let view = view.map(|v| {
                        let n = frame.name_of(v).unwrap_or_default();
                        let path = view_path(v, &n);
                        (n, path)
                    });
                    (link_name(link), Some(LinkReader::Closure { name, view }))
                }
                Some(Through::Viewed(link)) => {
                    let path = view_path(l, &name);
                    (link_name(link), Some(LinkReader::View { name, path }))
                }
                Some(Through::Held(link)) => (link_name(link), Some(LinkReader::Holder { name })),
            };
            found.push(Finding::LinkDeleted { name, used, deleted_at: d.at, maybe: d.maybe, how: d.how, reader });
        });
    }
    found
}

/// Whether a value of this type can hold a closure. A closure is a
/// function value; anything built of parts may hold one, and a vector's or
/// map's MIR type doesn't say what it holds. A string, a scalar, a link or
/// a rack can't.
fn may_hold_closure(ty: Option<&MirType>) -> bool {
    matches!(
        ty,
        Some(
            MirType::FuncPtr(_)
                | MirType::Ptr
                | MirType::Container(ContainerKind::Vec | ContainerKind::Map)
                | MirType::Struct(_)
                | MirType::Enum(_)
                | MirType::Tuple(_)
                | MirType::Array { .. }
                | MirType::Option(_)
                | MirType::Result { .. }
                | MirType::Union(_)
                | MirType::Heap(_)
                | MirType::InterfaceObject { .. }
        )
    )
}

/// What a function in this program does with the closures handed to it, and
/// with the plain links a closure inside it captured, by parameter position.
/// A `Link<T>?` isn't one: the rack nulls a captured optional link (#1821).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Flow {
    /// Parameters whose closure, or a closure over whose link, may come back
    /// in the result.
    pub returns: Vec<usize>,
    /// `(from, to)`: what `from` hands in may be stored through the `mutate`
    /// parameter `to`.
    pub into: Vec<(usize, usize)>,
}

/// A `Flow` for every function in the program. A call to anything else
/// (the runtime, an extern) is taken to keep every closure handed to it.
pub type CallFlows = HashMap<crate::FuncId, Flow>;

pub(super) fn call_flows_of(frames: &[Frame]) -> CallFlows {
    // From nothing upward: each round can only find more, so it settles.
    let mut out: CallFlows = frames.iter().map(|f| (f.func.id, Flow::default())).collect();
    for _ in 0..8 {
        let mut next = CallFlows::new();
        for frame in frames {
            let func = frame.func;
            let is_plain_link = |l: LocalId| matches!(func.local_ty(l), Some(MirType::Link(_)));
            // Each parameter that may hold a closure stands for itself. A
            // link, optional or not, holds none.
            let seeds: Vec<LocalId> = func
                .params
                .iter()
                .map(|p| p.id)
                .filter(|&p| {
                    func.local_ty(p).is_some_and(|t| t.as_link().is_none()) && may_hold_closure(func.local_ty(p))
                })
                .collect();
            let carries = carriers(frame, &is_plain_link, &out, &seeds);
            let param = |l: &LocalId| func.params.iter().position(|p| p.id == *l);
            let mut returns: Vec<usize> = func
                .blocks
                .iter()
                .filter_map(|b| match &b.terminator.kind {
                    crate::MirTerminatorKind::Return { value: Some(op) }
                    | crate::MirTerminatorKind::CleanupReturn { value: Some(op), .. } => uses::operand_local(op),
                    _ => None,
                })
                .filter_map(|r| carries.get(&r))
                .flatten()
                .filter_map(param)
                .collect();
            returns.sort_unstable();
            returns.dedup();
            let mut into: Vec<(usize, usize)> = Vec::new();
            for (to, p) in func.params.iter().enumerate() {
                if func.param_modes.get(to) != Some(&rask_ast::ty::ParamMode::Mutate) {
                    continue;
                }
                for from in carries.get(&p.id).into_iter().flatten().filter_map(param) {
                    if from != to {
                        into.push((from, to));
                    }
                }
            }
            into.sort_unstable();
            into.dedup();
            next.insert(func.id, Flow { returns, into });
        }
        if next == out {
            break;
        }
        out = next;
    }
    out
}

/// For each link, the values that may hold a closure which captured it,
/// other than the closure itself (#2325, #2333). Calling any of them may
/// follow the link, so each dies with it.
fn held_by(frame: &Frame, is_link: &dyn Fn(LocalId) -> bool, flows: &CallFlows) -> HashMap<LocalId, Vec<LocalId>> {
    let mut held_by: HashMap<LocalId, Vec<LocalId>> = HashMap::new();
    for (h, links) in carriers(frame, is_link, flows, &[]) {
        // A closure's own captures are followed where it's made.
        let own: HashSet<LocalId> = frame
            .closure_fn
            .get(&h)
            .map(|(_, caps)| caps.iter().map(|x| x.local_id).collect())
            .unwrap_or_default();
        for l in links.into_iter().filter(|l| !own.contains(l)) {
            held_by.entry(l).or_default().push(h);
        }
    }
    held_by
}

/// The links each value may hold a closure over: a closure that captured
/// one, another closure that captured that one, a struct, tuple or array
/// it was stored into, a vector or map it went into, a value read back out
/// of any of these, and what a call hands back or stores through a `mutate`
/// argument as `flows` says. `seeds` stand for themselves: `call_flows_of`
/// tracks a function's parameters this way. Worked out over the whole body
/// regardless of order: a value that holds the closure on some path is
/// taken to hold it on every one.
fn carriers(
    frame: &Frame,
    is_link: &dyn Fn(LocalId) -> bool,
    flows: &CallFlows,
    seeds: &[LocalId],
) -> HashMap<LocalId, HashSet<LocalId>> {
    let func = frame.func;
    let may_hold = |l: LocalId| may_hold_closure(func.local_ty(l));
    let mut carries: HashMap<LocalId, HashSet<LocalId>> = HashMap::new();
    let add = |carries: &mut HashMap<LocalId, HashSet<LocalId>>, into: LocalId, from: &[LocalId]| -> bool {
        let mut got: HashSet<LocalId> = HashSet::new();
        for f in from {
            if is_link(*f) {
                continue;
            }
            if let Some(c) = carries.get(f) {
                got.extend(c.iter().copied());
            }
        }
        if got.is_empty() {
            return false;
        }
        let e = carries.entry(into).or_default();
        let before = e.len();
        e.extend(got);
        e.len() != before
    };
    for &p in seeds {
        carries.entry(p).or_default().insert(p);
    }
    for (&c, (_, captures)) in &frame.closure_fn {
        let links: HashSet<LocalId> = captures.iter().map(|x| x.local_id).filter(|&x| is_link(x)).collect();
        if !links.is_empty() {
            carries.entry(c).or_default().extend(links);
        }
    }
    let stmts = || func.blocks.iter().flat_map(|b| &b.statements);
    let mut changed = true;
    let mut rounds = 0;
    while changed && rounds < 64 {
        changed = false;
        rounds += 1;
        for (&c, (_, captures)) in &frame.closure_fn {
            let caught: Vec<LocalId> = captures.iter().map(|x| x.local_id).collect();
            changed |= add(&mut carries, c, &caught);
        }
        for s in stmts() {
            match &s.kind {
                MirStmtKind::Store { addr, value, .. } => {
                    if let Some(v) = uses::operand_local(value) {
                        changed |= add(&mut carries, frame.place(*addr).root, &[v]);
                    }
                }
                MirStmtKind::ArrayStore { base, value, .. } => {
                    if let Some(v) = uses::operand_local(value) {
                        changed |= add(&mut carries, frame.place(*base).root, &[v]);
                    }
                }
                MirStmtKind::Call { func: f, args: operands, dst } => {
                    let args: Vec<LocalId> = operands.iter().filter_map(uses::operand_local).collect();
                    let arg = |i: usize| operands.get(i).and_then(uses::operand_local);
                    // `from` handed in goes into `into`: a closure brings what
                    // it carries, a link itself where the callee's closure
                    // captured it.
                    let pass = |carries: &mut HashMap<LocalId, HashSet<LocalId>>, into: LocalId, from: &[LocalId]| {
                        let mut changed = add(carries, into, from);
                        let links: Vec<LocalId> = from.iter().copied().filter(|&a| is_link(a)).collect();
                        if !links.is_empty() {
                            let e = carries.entry(into).or_default();
                            let before = e.len();
                            e.extend(links);
                            changed |= e.len() != before;
                        }
                        changed
                    };
                    let Some(flow) = f.func_id().and_then(|id| flows.get(&id)) else {
                        // Not this program's: it may keep or hand back
                        // anything it is given.
                        if let Some(d) = dst.filter(|&d| may_hold(d)) {
                            changed |= add(&mut carries, d, &args);
                        }
                        // `fs.push(f)`: the vector holds the closure from here.
                        for &h in &args {
                            if matches!(func.local_ty(h), Some(MirType::Container(ContainerKind::Vec | ContainerKind::Map))) {
                                let others: Vec<LocalId> = args.iter().copied().filter(|&a| a != h).collect();
                                changed |= add(&mut carries, h, &others);
                            }
                        }
                        continue;
                    };
                    if let Some(d) = dst.filter(|&d| may_hold(d)) {
                        let from: Vec<LocalId> = flow.returns.iter().filter_map(|&i| arg(i)).collect();
                        changed |= pass(&mut carries, d, &from);
                    }
                    for &(i, j) in &flow.into {
                        if let (Some(a), Some(t)) = (arg(i), arg(j)) {
                            changed |= pass(&mut carries, frame.place(t).root, &[a]);
                        }
                    }
                }
                _ => {
                    if let Some(d) = uses::stmt_def(s).filter(|&d| may_hold(d)) {
                        changed |= add(&mut carries, d, &uses::stmt_uses(s));
                    }
                }
            }
        }
    }
    carries
}

/// The links stored into each holder built here (`zero_aggregate`, then
/// stores), by every local that is a copy of it. A holder missing here got
/// its links some other way.
fn holder_parts(
    frame: &Frame,
    known: &Links,
    is_link: &dyn Fn(LocalId) -> bool,
    is_holder: &dyn Fn(LocalId) -> bool,
) -> HashMap<LocalId, Vec<LocalId>> {
    let func = frame.func;
    let stmts = || func.blocks.iter().flat_map(|b| &b.statements);
    let mut built: HashMap<LocalId, Option<Vec<LocalId>>> = stmts()
        .filter_map(|s| match &s.kind {
            MirStmtKind::ZeroAggregate { local } if is_holder(*local) => Some((known.root(*local), Some(Vec::new()))),
            _ => None,
        })
        .collect();
    for s in stmts() {
        let (into, value) = match &s.kind {
            MirStmtKind::Store { addr, value, .. } => (known.root(frame.place(*addr).root), value),
            MirStmtKind::ArrayStore { base, value, .. } => (known.root(frame.place(*base).root), value),
            _ => {
                // Defined other than by copying: its links aren't the ones stored.
                if let Some(d) = uses::stmt_def(s) {
                    let copy = matches!(&s.kind, MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(_)), .. })
                        && frame.copied_from.contains_key(&d);
                    if !copy {
                        if let Some(entry) = built.get_mut(&d) {
                            *entry = None;
                        }
                    }
                }
                continue;
            }
        };
        let Some(entry @ Some(_)) = built.get_mut(&into) else { continue };
        match uses::operand_local(value) {
            Some(v) if is_link(v) => entry.iter_mut().for_each(|parts| parts.push(v)),
            Some(v) if is_holder(v) => *entry = None,
            _ => {}
        }
    }
    func.locals
        .iter()
        .filter(|l| is_holder(l.id))
        .filter_map(|l| Some((l.id, built.get(&known.root(l.id))?.clone()?)))
        .collect()
}

/// What a statement deletes.
enum Deletes {
    /// The node a link names.
    Named(LocalId),
    /// Every node of a rack: `clear`. The rack's node layout, when known.
    Every(Option<crate::StructLayoutId>),
    /// Every node of the racks that moved to another task, by their node
    /// layouts when known.
    Left(Option<Vec<crate::StructLayoutId>>),
    /// Nodes a call picks, through a `deleting` parameter: every link dies
    /// but a `take` link this body was handed.
    Unnamed,
    /// Every node of the racks these values hold, handed to a function
    /// that frees them, or may.
    Gave(Vec<LocalId>),
}

/// What this program's functions do with a rack handed to them.
pub(super) struct Racks<'a> {
    /// Which parameters' declared types hold a rack.
    pub params: &'a HashMap<FuncId, Vec<bool>>,
    pub flow: &'a RackFlow,
}

fn deletes(
    stmt: &MirStmt,
    deleting: &HashMap<FuncId, Vec<bool>>,
    racks: &Racks,
    modes: &Modes,
    is_link: &dyn Fn(LocalId) -> bool,
    rack: &dyn Fn(LocalId) -> Option<Option<crate::StructLayoutId>>,
    holds_rack: &dyn Fn(LocalId) -> bool,
) -> Option<Deletes> {
    let MirStmtKind::Call { func: f, args, .. } = &stmt.kind else { return None };
    let arg = |i: usize| args.get(i).and_then(uses::operand_local);
    if let Some(NodesGone::Left(nodes)) = &f.nodes_gone {
        return Some(Deletes::Left(nodes.clone()));
    }
    if f.nodes_gone.is_some() {
        return Some(Deletes::Every(None));
    }
    if f.effects().empties {
        if let Some(node) = arg(0).and_then(rack) {
            return Some(Deletes::Every(node));
        }
    }
    // A rack given to a function that frees it, or may, frees its nodes
    // before the caller's links die. One the callee stores or hands back
    // lives on. Storing one in a container only moves it, so a stdlib call
    // kills links only when it consumes its receiver.
    let rack_param = |i: usize| f.func_id().and_then(|id| racks.params.get(&id)).is_some_and(|p| p.get(i) == Some(&true));
    let gives_rack = |i: usize| {
        arg(i).is_some_and(|l| holds_rack(l) || rack_param(i))
            && keeps_arg(modes, f, i)
            && match f.shape {
                Some(_) => i == 0,
                None => f.func_id().and_then(|id| racks.flow.frees(id, i)).unwrap_or(true),
            }
    };
    let given: Vec<LocalId> = (0..args.len()).filter(|&i| gives_rack(i)).filter_map(arg).collect();
    if !given.is_empty() {
        return Some(Deletes::Gave(given));
    }
    if f.func_id().and_then(|id| deleting.get(&id)).is_some_and(|d| d.iter().enumerate().any(|(i, &del)| del && arg(i).is_some())) {
        return Some(Deletes::Unnamed);
    }
    if !f.effects().shrinks {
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
pub(super) fn closure_kills(
    frame: &Frame,
    deleting: &HashMap<FuncId, Vec<bool>>,
    racks: &Racks,
    modes: &Modes,
    edges: &Edges,
    capture_writes: &super::deleting::CaptureWrites,
) -> Option<Kill> {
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
    let holds_rack = |l: LocalId| func.local_ty(l).is_some_and(|t| edges.holds_rack(t));
    let known = Links::of(frame, modes, edges, capture_writes, racks.flow);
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
        match deletes(stmt, deleting, racks, modes, &is_link, &rack, &holds_rack) {
            Some(Deletes::Every(_) | Deletes::Left(..) | Deletes::Gave(_)) => return Some(Kill::Every),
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
                // A link named on one path and revoked on another keeps the
                // weaker claim: its node may still be alive.
                let how = if e.how == LinkLoss::Deleted { d.how } else { e.how };
                let merged = Death { at: e.at, maybe: true, how, through: e.through.or(d.through) };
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

/// What a call on a vector does to where its elements sit, for following a
/// rack moved into one (#2520). Calls this doesn't know are `Unknown`.
#[derive(Clone, Copy)]
enum VecStep<'a> {
    /// Reads the vector and leaves every element where it is.
    Read,
    Push,
    Pop,
    Insert(&'a MirOperand),
    Remove(&'a MirOperand),
    /// `v[i] = x`: puts `x` at `i`, handing back what was there.
    Replace(&'a MirOperand),
    Unknown,
}

impl<'a> VecStep<'a> {
    fn of(f: &crate::FunctionRef, args: &'a [MirOperand], modes: &Modes) -> Self {
        let index = || args.get(1);
        match f.native_name() {
            Some("Vec_push") => return VecStep::Push,
            Some("Vec_pop") => return VecStep::Pop,
            Some("Vec_insert") => return index().map_or(VecStep::Unknown, VecStep::Insert),
            Some("Vec_remove") => return index().map_or(VecStep::Unknown, VecStep::Remove),
            Some("Vec_replace") => return index().map_or(VecStep::Unknown, VecStep::Replace),
            _ => {}
        }
        // The mutate/take flags describe only a declared `self`: a free
        // function such as `random.shuffle(mutate v)` has neither set, so
        // only a method on the vector can count as a read.
        let reads = match f.native_name() {
            Some(name) => rask_stdlib::mir_metadata::lookup(name).is_some_and(|m| m.takes_self && !m.mutate_self && !m.take_self),
            None => f.shape.is_none() && modes.of(f).is_some_and(|m| m.first() == Some(&ParamMode::Borrow)),
        };
        if reads {
            VecStep::Read
        } else {
            VecStep::Unknown
        }
    }
}

/// The integer constant an index operand is, if it is one.
fn int_of(op: &MirOperand, constant: &dyn Fn(&MirOperand) -> Option<MirConst>) -> Option<i64> {
    match constant(op) {
        Some(MirConst::Int(i)) => Some(i),
        _ => None,
    }
}

/// Where a rack moved into a vector sits, followed call by call.
#[derive(Clone, Copy, PartialEq)]
enum Slot {
    /// At this index from the front.
    Front(i64),
    /// This many elements before the last one: `End(0)` is the last.
    End(i64),
    /// Taken back out: the call that took it owns it now.
    Out,
    /// Somewhere not followed.
    Lost,
}

impl Slot {
    /// Where the call that moved the rack in put it.
    fn put_by(step: VecStep, constant: &dyn Fn(&MirOperand) -> Option<MirConst>) -> Slot {
        let int = |op: &MirOperand| int_of(op, constant);
        match step {
            VecStep::Push => Slot::End(0),
            VecStep::Insert(i) | VecStep::Replace(i) => int(i).map_or(Slot::Lost, Slot::Front),
            _ => Slot::Lost,
        }
    }

    /// Where the rack sits after a later call on the vector.
    fn after(self, step: VecStep, constant: &dyn Fn(&MirOperand) -> Option<MirConst>) -> Slot {
        let int = |op: &MirOperand| int_of(op, constant);
        match (self, step) {
            (Slot::Out | Slot::Lost, _) | (_, VecStep::Read) => self,
            (Slot::End(k), VecStep::Push) => Slot::End(k + 1),
            (Slot::Front(_), VecStep::Push) => self,
            (Slot::End(0), VecStep::Pop) => Slot::Out,
            (Slot::End(k), VecStep::Pop) => Slot::End(k - 1),
            (Slot::Front(k), VecStep::Insert(i)) => match int(i) {
                Some(i) if i <= k => Slot::Front(k + 1),
                Some(_) => self,
                None => Slot::Lost,
            },
            (Slot::Front(k), VecStep::Remove(i)) => match int(i) {
                Some(i) if i < k => Slot::Front(k - 1),
                Some(i) if i == k => Slot::Out,
                Some(_) => self,
                None => Slot::Lost,
            },
            (Slot::Front(k), VecStep::Replace(i)) => match int(i) {
                Some(i) if i == k => Slot::Out,
                Some(_) => self,
                None => Slot::Lost,
            },
            _ => Slot::Lost,
        }
    }

    /// Whether the take frees the rack: surely, maybe, or not.
    fn taken_by(self, step: VecStep, constant: &dyn Fn(&MirOperand) -> Option<MirConst>) -> Option<LinkLoss> {
        let int = |op: &MirOperand| int_of(op, constant);
        match (self, step) {
            (Slot::Out, _) => None,
            (Slot::End(0), VecStep::Pop) => Some(LinkLoss::RackFreed),
            (Slot::End(_), VecStep::Pop) => None,
            (Slot::Front(k), VecStep::Remove(i) | VecStep::Replace(i)) => match int(i) {
                Some(i) if i == k => Some(LinkLoss::RackFreed),
                Some(_) => None,
                None => Some(LinkLoss::ElementFreed),
            },
            _ => Some(LinkLoss::ElementFreed),
        }
    }
}
