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
use super::{Frame, Program};
use crate::analysis::{cfg, uses};
use crate::check::{keeps_arg, Finding, LinkLoss, LinkReader, Modes};
use crate::{BlockId, ContainerKind, LocalId, MirOperand, MirRValue, MirStmt, MirStmtKind, MirType, NodesGone};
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

/// Why a local that isn't the link dies with it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Through {
    /// A closure that captured the link, or a view through it (`view`),
    /// or calls one that did.
    Captured { link: LocalId, view: Option<LocalId> },
    /// A view bound through the link, `let k = a.kids`: it sits in the
    /// node (#2297).
    Viewed(LocalId),
}

type State = HashMap<LocalId, Death>;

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
    let known = Links::of(frame);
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
    // The links into the racks a value handed away holds. A link into a
    // rack of another node type survives, as does one into a rack this
    // body owns under another name, and one this body didn't insert when
    // the rack given was made here.
    let gave = |g: LocalId| -> Vec<(LocalId, LinkLoss)> {
        let nodes = func.local_ty(g).map(|t| program.edges.rack_nodes(t)).unwrap_or_default();
        let gone = known.root(g);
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
                if known.rack_of(l).is_some() {
                    return false;
                }
                !(known.rack_home(l).is_none() && made_here(g))
            })
            .map(|l| (l, LinkLoss::Revoked))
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
        // Freeing a rack frees its nodes. Links traced to another rack
        // local survive; any other link may point into this one. What a
        // value holding racks holds isn't traced, so freeing one kills all.
        if let MirStmtKind::Drop { local } = &stmt.kind {
            if is_rack(*local) {
                let gone = known.root(*local);
                // The rack freed may itself be one reached inside a
                // container, which any untraced rack can be.
                return links
                    .iter()
                    .filter(|&&l| known.rack_of(l).is_none_or(|r| r == gone))
                    .map(|&l| (l, LinkLoss::RackFreed))
                    .collect();
            }
            if holds_rack(*local) {
                return every(LinkLoss::RackFreed);
            }
            // A vector's type doesn't say it holds racks, but a link into
            // a rack reached inside this value does.
            let gone = known.root(*local);
            return links
                .iter()
                .filter(|&&l| known.rack_home(l) == Some(gone))
                .map(|&l| (l, LinkLoss::RackFreed))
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
                .filter(|&(l, _)| known.rack_of(l).is_none_or(|r| !known.stays_home(r)))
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
        for stmt in &block.statements {
            // A closure holding a dead link may be released or copied;
            // only calling it, or handing it on, follows the link.
            let copied = match &stmt.kind {
                MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(s)) } => state
                    .get(s)
                    .filter(|d| matches!(d.through, Some(Through::Captured { .. })) || is_holder(*s))
                    .map(|&d| (*dst, d)),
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
            for (l, how) in kills(stmt) {
                let death = Death { at: stmt.span, maybe: false, how, through: None };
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
            };
            found.push(Finding::LinkDeleted { name, used, deleted_at: d.at, maybe: d.maybe, how: d.how, reader });
        });
    }
    found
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
    if f.shape.is_some_and(|s| s.empties()) {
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
pub(super) fn closure_kills(
    frame: &Frame,
    deleting: &HashMap<FuncId, Vec<bool>>,
    racks: &Racks,
    modes: &Modes,
    edges: &Edges,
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
