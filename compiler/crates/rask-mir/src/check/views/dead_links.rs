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
use std::collections::{BTreeMap, HashMap, HashSet};

use super::deleting::Links;
use super::graph::Edges;
use super::rack_flow::{Back, RackFlow};
use super::tasks::{fn_values, footprint_closures};
use super::{Frame, Program, Region};
use crate::analysis::dominators::DominatorTree;
use crate::analysis::{cfg, uses};
use crate::check::{keeps_arg, Finding, LinkLoss, LinkReader, Modes, RevokedBy};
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

/// Where in one element of a container a pointer into it points
/// (`&ps[0].racks`): the container the element access read, the bytes
/// within the element, and the index the access named.
#[derive(Clone, Copy, Debug)]
struct Within<'a> {
    of: Region,
    off: u32,
    len: u32,
    index: Option<&'a MirOperand>,
}

impl PartialEq for Within<'_> {
    fn eq(&self, o: &Self) -> bool {
        self.of == o.of && self.off == o.off && self.len == o.len && match (self.index, o.index) {
            (Some(a), Some(b)) => std::ptr::eq(a, b),
            (a, b) => a.is_none() && b.is_none(),
        }
    }
}

impl Within<'_> {
    /// May the two be the same bytes of one element? Only pointers into
    /// elements of one container read the same way compare: a field of an
    /// element of a vector inside another element (`os[0].ps[0].racks`)
    /// isn't placed against the outer element's fields.
    fn overlaps(self, o: Self) -> bool {
        self.of != o.of || self.off < o.off.saturating_add(o.len) && o.off < self.off.saturating_add(self.len)
    }
}

/// A field take a value was read out of: where, and for a field of a
/// container's element, where in the element.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Take<'a> {
    at: (usize, usize),
    within: Option<Within<'a>>,
}

/// Where a vector read through copies may have come from: another
/// variable, or bytes of one a field take emptied (`mut old = p.racks`).
#[derive(Clone, Copy)]
enum Origin {
    Var(LocalId),
    Bytes(Region),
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
    /// Handed to a call together with a closure that may delete its node:
    /// the callee may run the closure while it holds the link (#3102).
    Handed,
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
    // A field read only as the receiver of container calls (`p.racks.push(r)`),
    // or only to read a field of it in turn (`o.inner.racks.push(r)`), is
    // lent, not moved out: `p` still holds it.
    fn only_lent(func: &crate::MirFunction, d: LocalId, depth: u32) -> bool {
        depth < 8
            && func.blocks.iter().flat_map(|b| &b.statements).all(|s| {
                !uses::stmt_uses(s).contains(&d)
                    || match &s.kind {
                        MirStmtKind::Call { func: f, args, .. } => {
                            f.shape.is_some()
                                && f.borrows_receiver()
                                && args.iter().enumerate().all(|(i, a)| (i == 0) == (uses::operand_local(a) == Some(d)))
                        }
                        MirStmtKind::Assign { dst, rvalue: MirRValue::Field { .. } } => {
                            func.local_ty(*dst).is_some_and(|t| t.is_plain_scalar() || t.as_link().is_some())
                                || only_lent(func, *dst, depth + 1)
                        }
                        _ => false,
                    }
            })
    }
    let only_lent = |d: LocalId| only_lent(func, d, 0);
    let stays = |stmt: &MirStmt, l: LocalId| match &stmt.kind {
        MirStmtKind::Assign { rvalue: MirRValue::Ref(_), .. } => true,
        MirStmtKind::Assign { dst, rvalue: MirRValue::Field { .. } } => {
            func.local_ty(*dst).is_some_and(|t| t.is_plain_scalar() || t.as_link().is_some()) || only_lent(*dst)
        }
        MirStmtKind::Store { value, .. } => uses::operand_local(value) != Some(l),
        // Releasing a field before it is written over (`o.p = p`) keeps
        // the rest of the value where it is.
        MirStmtKind::ZeroAggregate { .. } | MirStmtKind::ReleaseSlot { .. } => true,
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
    // What only reads a place it doesn't own. The payload read out of an
    // optional or result this body owns (`slot = v.pop()!`) is moved out
    // of it, not read in place.
    let view_def = |stmt: &MirStmt, views: &HashSet<LocalId>| match &stmt.kind {
        MirStmtKind::Assign { dst, rvalue: MirRValue::Field { base: MirOperand::Local(b), .. } }
            if frame.payload_of.get(dst) == Some(b) && !views.contains(b) =>
        {
            false
        }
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
                    view_def(s, &views) || matches!(&s.kind, MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(v)), .. } if views.contains(v))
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
        !view_def(stmt, &views) && !matches!(&stmt.kind, MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(v)), .. } if views.contains(v))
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
    let known = Links::of(frame, modes, &program.edges, &program.capture_writes, &program.rack_flow, &program.fresh_links);
    // Argument `i` of a call to `f` is lent for reading only.
    let lent = |f: &crate::FunctionRef, i: usize| match f.shape {
        Some(_) => i == 0 && f.borrows_receiver() && !f.moves_out() && !f.returns_a_view(),
        None => modes.of(f).and_then(|m| m.get(i)) == Some(&ParamMode::Borrow),
    };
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
    // those this body can't vouch for, unless they point into another rack
    // that never moves: that one can't hold the node a delete through
    // `through` took (#2894). A link to another node type is not spared:
    // the deleted node can own the rack it points into, and that rack dies
    // with the node. A link written over before `at` has no known origin.
    let named_delete = |victim: LocalId, through: Option<LocalId>, at: (usize, usize)| -> Vec<(LocalId, LinkLoss)> {
        let rewritten = known.rewritten_at(at);
        let named = known.origin_in(victim, &rewritten);
        let elsewhere = |l: LocalId| {
            through.is_some_and(|r| known.rack_of(l).is_some_and(|x| x != known.root(r)) && known.stays_put(l))
        };
        links
            .iter()
            .filter_map(|&l| match (named, known.origin_in(l, &rewritten)) {
                (Some(x), Some(y)) if x == y => Some((l, LinkLoss::Deleted)),
                (Some(_), Some(_)) => None,
                _ if l == victim => Some((l, LinkLoss::Deleted)),
                _ if elsewhere(l) => None,
                _ => Some((l, LinkLoss::Revoked)),
            })
            .collect()
    };
    let every = |how: LinkLoss| links.iter().map(|&l| (l, how)).collect::<Vec<_>>();
    // What each local's storage sits inside, as far as a node's delete
    // reaches: a field read through a link is part of that node, a value
    // handed to `insert` becomes the node it returns, a node taken out
    // becomes the value `take` returns, an element is part of its
    // container, and a value moved into a holder is part of the holder. Racks only; a link read out of a node names
    // another node, which the delete leaves alone.
    let read = read_locals(func);
    let mut inside: HashMap<LocalId, Vec<LocalId>> = HashMap::new();
    let mut placing: HashSet<(usize, usize)> = HashSet::new();
    for (bi, b) in func.blocks.iter().enumerate() {
        for (si, st) in b.statements.iter().enumerate() {
            match &st.kind {
                MirStmtKind::Assign { dst, rvalue: MirRValue::Field { base: MirOperand::Local(m), .. } } if is_link(*m) => {
                    inside.entry(*dst).or_default().push(*m);
                }
                MirStmtKind::Call { dst: Some(d), func: f, args } if f.moves_out() => {
                    if let Some(l) = args.iter().filter_map(uses::operand_local).find(|&l| is_link(l)) {
                        inside.entry(l).or_default().push(*d);
                    }
                }
                // An element of a vector in a node is in the node too.
                MirStmtKind::Call { dst: Some(d), func: f, args } if f.returns_a_view() => {
                    if let Some(v) = f.viewed_argument().and_then(|i| args.get(i)).and_then(uses::operand_local) {
                        inside.entry(*d).or_default().push(v);
                    }
                }
                MirStmtKind::Call { dst: Some(d), func: f, args } if f.places_node() => {
                    placing.insert((bi, si));
                    for v in args.iter().skip(1).filter_map(uses::operand_local) {
                        inside.entry(known.root(v)).or_default().push(*d);
                    }
                }
                _ => {}
            }
        }
    }
    // Does the rack `l` was inserted into live inside a node some link `hit`
    // picks names?
    let lives_under = |l: LocalId, hit: &dyn Fn(LocalId) -> bool| -> bool {
        let Some(rack) = known.inserted_into(l) else { return false };
        let mut todo = vec![rack];
        let mut seen = HashSet::new();
        while let Some(x) = todo.pop() {
            if !seen.insert(x) || seen.len() > 256 {
                continue;
            }
            if is_link(x) {
                if hit(x) {
                    return true;
                }
                if let Some(y) = known.origin(x) {
                    todo.extend(known.inserted_into(y).into_iter().chain(inside.get(&y).into_iter().flatten().copied()));
                }
            }
            todo.extend(inside.get(&x).into_iter().flatten().copied());
            todo.extend(known.kept_from(x).filter(|(at, _)| !placing.contains(at)).map(|(_, h)| h));
            let root = frame.place(x).root;
            todo.extend([root, known.root(x), known.root(root)].into_iter().filter(|&r| r != x));
        }
        false
    };
    // Does it live inside the node `o` (an origin)? A link whose node isn't
    // known may be `o`, unless `o` was inserted here and the link came in as
    // a parameter, from before.
    let lives_in = |l: LocalId, o: LocalId| -> bool {
        lives_under(l, &|x| match known.origin(x) {
            Some(y) => y == o,
            None => !(known.is_placed(o) && known.from_param(x)),
        })
    };
    // A delete of `victim` frees the racks its node holds, and every node
    // in them (#2848).
    let inner_of = |victim: LocalId| -> Vec<(LocalId, LinkLoss)> {
        let Some(o) = known.origin(victim) else { return Vec::new() };
        links
            .iter()
            .filter(|&&l| is_link(l) && known.origin(l) != Some(o) && lives_in(l, o))
            .map(|&l| (l, LinkLoss::OwnerDeleted))
            .collect()
    };
    // Nodes `clear` or a handed-over rack takes free their racks too.
    let with_inner = |mut killed: Vec<(LocalId, LinkLoss)>| -> Vec<(LocalId, LinkLoss)> {
        let gone: HashSet<LocalId> = killed.iter().map(|&(l, _)| l).collect();
        killed.extend(
            links
                .iter()
                .filter(|&&l| is_link(l) && !gone.contains(&l) && lives_under(l, &|x| gone.contains(&x)))
                .map(|&l| (l, LinkLoss::OwnerDeleted)),
        );
        killed
    };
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
    let unnamed = |at: (usize, usize)| {
        let rewritten = known.rewritten_at(at);
        links
            .iter()
            .filter(|&&l| !known.origin_in(l, &rewritten).is_some_and(handed))
            .map(|&l| (l, LinkLoss::Revoked))
            .collect::<Vec<_>>()
    };
    // The views bound through each link: they read the node where it sits.
    let mut views_of: HashMap<LocalId, Vec<LocalId>> = HashMap::new();
    for v in func.locals.iter().map(|l| l.id) {
        // An element view, or a `[T]` cut of a field in the node (`a.v[..]`).
        let root = match frame.view_in(v) {
            Some(w) => frame.region(w).map(|r| r.root),
            None if func.array_views.contains_key(&v) => frame.view_target(v).map(|r| r.root),
            None => None,
        };
        let Some(root) = root else { continue };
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
    // A container a field take moved out (`mut old = p.racks`), or a
    // variable given a copy of one, may hold the racks pushed into that
    // field; `held_in` works out which.
    let mut field_taken_into: HashSet<LocalId> = HashSet::new();
    loop {
        let before = field_taken_into.len();
        for s in func.blocks.iter().flat_map(|b| &b.statements) {
            match &s.kind {
                MirStmtKind::Call { dst: Some(d), func: f, .. } if f.is_native(crate::runtime_ops::FIELD_TAKE) => {
                    field_taken_into.insert(known.root(*d));
                }
                MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(u)) } if field_taken_into.contains(&known.root(*u)) => {
                    field_taken_into.insert(known.root(*dst));
                }
                _ => {}
            }
        }
        if field_taken_into.len() == before {
            break;
        }
    }
    // A rack, or a value holding racks, still this body's where its scope
    // ends, so `scope_end` frees it.
    // A vector's type doesn't say it holds racks; one a rack was pushed
    // into (`v.push(world)`) does.
    // So does a struct a vector of racks moved into (`Bag(racks: v)`), and one
    // holding a vector a field take moved out.
    let keeps_rack = |root: LocalId| known.keeps_rack(root, &|v| is_rack(v) || holds_rack(v) || field_taken_into.contains(&known.root(v)));
    let handed_on = read_after_scope(func);
    let racks_in = |l: LocalId| {
        let root = known.root(l);
        keeps_rack(root) || is_container(root) && container_racks(root).is_some()
    };
    let may_hold_racks = |l: LocalId| {
        let taken = is_container(known.root(l)) && field_taken_into.contains(&known.root(l));
        is_rack(l) || holds_rack(l) || racks_in(l) || taken
    };
    let ends_here = |l: LocalId| {
        if handed_on.contains(&l) {
            return false;
        }
        let root = known.own_root(l);
        may_hold_racks(l) && owned(root) && known.stays_home(root)
    };
    // A struct whose fields hold racks inside vectors (`racks:
    // Vec<Rack<T>>`) frees them when written over whole (#2909).
    let racks_in_fields = |l: LocalId| {
        func.local_ty(l).is_some_and(|t| matches!(t, MirType::Struct(_)) && program.edges.holds_rack_at(t, 0, u32::MAX) == Some(true))
    };
    let overwritten = overwrites(frame, &known, modes, &program.edges, &|l| may_hold_racks(l) || racks_in_fields(l));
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
    // May the statement at `a` run before the one at `b`, on some path?
    let reaches = |a: (usize, usize), b: (usize, usize)| {
        (a.0 == b.0 && a.1 < b.1) || after_entry[a.0].contains(&func.blocks[b.0].id)
    };
    // Does the statement at `a` run exactly once on every path to `b`, not
    // only before it on the paths it is on? A put or take under an `if`
    // that `b` is past may not have run, and one in a loop `b` is past may
    // have run many times.
    let dom = DominatorTree::build(func);
    let surely_before = |a: (usize, usize), b: (usize, usize)| {
        (a.0 == b.0 && a.1 < b.1)
            || comes_before(a, b) && !reaches(a, a) && dom.dominates(func.blocks[a.0].id, func.blocks[b.0].id)
    };
    // Order steps that each surely run before one point: they lie on one
    // chain, so each pair is ordered.
    let chain_order = |a: &(usize, usize), b: &(usize, usize)| {
        if a == b {
            std::cmp::Ordering::Equal
        } else if comes_before(*a, *b) {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Greater
        }
    };
    // Two calls on one variable's vector work on the same vector unless
    // the variable got a new one between them: after `mut w = v`,
    // `v = Vec.new()`, `v.push(x)` and `w.pop()` work on different
    // vectors though both read `v`. A call reads the variable at the call,
    // or, through a copy (`w`), where the copy was made. `Some(true)`:
    // surely a different vector; `Some(false)`: maybe.
    // Also whether the copies go further back than could be followed.
    let read_point = |at: (usize, usize)| -> Option<(LocalId, (usize, usize), bool)> {
        let MirStmtKind::Call { args, .. } = &func.blocks[at.0].statements[at.1].kind else { return None };
        let recv = args.first().and_then(uses::operand_local)?;
        let p = frame.place(recv);
        let (mut l, mut point) = (if p.dynamic { recv } else { p.root }, at);
        for _ in 0..16 {
            let Some(&s) = frame.copied_through.get(&l).or_else(|| frame.copied_from.get(&l)) else { break };
            let Some(&[d]) = defs_of.get(&l).map(Vec::as_slice) else { return Some((l, point, true)) };
            (l, point) = (s, frame.copy_read.get(&l).copied().unwrap_or(d));
        }
        Some((l, point, false))
    };
    let renewed_between = |a: (usize, usize), b: (usize, usize)| -> Option<bool> {
        let ((ra, pa, stuck_a), (rb, pb, stuck_b)) = (read_point(a)?, read_point(b)?);
        // The copies lead on through a variable given more than one value
        // (`t = w`, then `w = v`): which value each call saw isn't known.
        if ra != rb {
            return (stuck_a || stuck_b).then_some(false);
        }
        let defs = defs_of.get(&ra).map(Vec::as_slice).unwrap_or(&[]);
        let (x, y) = if comes_before(pb, pa) { (pb, pa) } else { (pa, pb) };
        // Only a vector made there is surely another one: `v = w`,
        // `v = pass(v)` or `v = if c { w } else { .. }` may give the same
        // vector back.
        let made_new = |d: (usize, usize)| {
            let mut at = d;
            for _ in 0..8 {
                match &func.blocks[at.0].statements[at.1].kind {
                    MirStmtKind::Call { func: f, .. } => return f.effects().starts_empty,
                    MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(u)), .. } => match defs_of.get(u).map(Vec::as_slice) {
                        Some(&[next]) => at = next,
                        _ => return false,
                    },
                    _ => return false,
                }
            }
            false
        };
        let on_way: Vec<_> = defs.iter().copied().filter(|&d| reaches(pa, d) && reaches(d, pb) || reaches(pb, d) && reaches(d, pa)).collect();
        // The later call sees the last value given: a vector made there,
        // with nothing given after it that may run before the call.
        let last_made = |d: (usize, usize)| {
            made_new(d) && surely_before(x, d) && surely_before(d, y) && !on_way.iter().any(|&e| e != d && reaches(d, e) && reaches(e, y))
        };
        if on_way.iter().any(|&d| last_made(d)) {
            return Some(true);
        }
        (!on_way.is_empty()).then_some(false)
    };

    // The variables whose vector the variable `l`, read at `at`, may hold
    // there, each with where it was read: copies followed back through
    // variables given more than one value. After `mut w = v`, `mut t = w`,
    // `w = Vec.new()`, `t` holds what `v` held when `w = v` ran (#2948);
    // after `if c { w = v }`, `w` may hold it. A write is what `l` holds at
    // `at` unless another surely comes between them. A vector moved out of
    // a field (`mut old = p.racks`) holds what the field's bytes held
    // there (#2931).
    // Bytes a value was read out of at `d`, and what was stored there
    // before (`q = Pool(racks: old)`, `p.spare = p.racks`): the value
    // read may be that one.
    let from_bytes = |r: Region, d: (usize, usize), out: &mut Vec<(Origin, (usize, usize))>, todo: &mut Vec<(LocalId, (usize, usize))>| {
        out.push((Origin::Bytes(r), d));
        let stores: Vec<((usize, usize), LocalId)> = func
            .blocks
            .iter()
            .enumerate()
            .flat_map(|(bi, b)| b.statements.iter().enumerate().map(move |(si, s)| ((bi, si), s)))
            .filter_map(|(at, s)| {
                let MirStmtKind::Store { addr, offset, value: MirOperand::Local(v), store_size, .. } = &s.kind else { return None };
                let p = frame.place(*addr);
                let here = Region::new(known.root(p.root), p.off.saturating_add(*offset), *store_size);
                (!p.dynamic && !p.through() && here.root == r.root && here.off == r.off && reaches(at, d)).then_some((at, *v))
            })
            .collect();
        for &(at, v) in &stores {
            if !stores.iter().any(|&(e, _)| e != at && comes_before(at, e) && surely_before(e, d)) {
                out.push((Origin::Var(v), at));
                todo.push((v, at));
            }
        }
    };
    let held_from = |l: LocalId, at: (usize, usize)| -> Vec<(Origin, (usize, usize))> {
        let mut out = Vec::new();
        let mut seen: HashSet<(LocalId, (usize, usize))> = HashSet::new();
        let mut todo = vec![(l, at)];
        while let Some((l, at)) = todo.pop() {
            if seen.len() > 64 || !seen.insert((l, at)) {
                continue;
            }
            let defs = defs_of.get(&l).map(Vec::as_slice).unwrap_or(&[]);
            for &d in defs {
                if !reaches(d, at) || defs.iter().any(|&e| e != d && comes_before(d, e) && surely_before(e, at)) {
                    continue;
                }
                match &func.blocks[d.0].statements[d.1].kind {
                    MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(u)), .. } => {
                        out.push((Origin::Var(*u), d));
                        todo.push((*u, d));
                    }
                    MirStmtKind::Call { func: f, args, .. } if f.is_native(crate::runtime_ops::FIELD_TAKE) => {
                        if let [MirOperand::Local(a), MirOperand::Constant(MirConst::Int(n))] = args.as_slice() {
                            let r = super::taken_from(frame, *a, *n);
                            from_bytes(Region { root: known.root(r.root), ..r }, d, &mut out, &mut todo);
                        }
                    }
                    // A field read by value (`old = p.racks` when `p` isn't
                    // used again) hands over the field's vector itself.
                    MirStmtKind::Assign { dst, rvalue: MirRValue::Field { .. } } => {
                        let p = frame.place(*dst);
                        if p.root != *dst && !p.dynamic && !p.through() {
                            from_bytes(Region { root: known.root(p.root), ..p.region() }, d, &mut out, &mut todo);
                        }
                    }
                    _ => {}
                }
            }
        }
        out
    };

    // The element a call took out of a container (`v[0] = r2` hands back
    // the old `v[0]`), with the index or key it was taken at, if the call
    // names one (`pop` doesn't), where, and for a container inside an
    // element, which element (`outer[1].pop()`). Freeing it kills links
    // into a rack read out at the same index or key, and into a rack moved
    // into that container before, unless it went in at an index or key
    // provably different.
    let mut taken_out: HashMap<LocalId, (Spot, Option<&MirOperand>, (usize, usize), Option<&MirOperand>)> = HashMap::new();
    let mut read_at: HashMap<LocalId, (Spot, Option<&MirOperand>)> = HashMap::new();
    // What a call moved into a container: the value's root, the
    // container's, where, the index or key when the call names one
    // (`v[0] = r`, `m.insert(1, r)`; a push names none), and the element
    // for a container inside one.
    let mut put_in: Vec<(LocalId, Spot, (usize, usize), Option<&MirOperand>, Option<&MirOperand>)> = Vec::new();
    // Every call on a vector, by the vector's root, with what it does to
    // where elements sit: one may move them to other indexes
    // (`insert(0, x)`, `remove(0)`, `swap`).
    let mut vec_calls: Vec<(Spot, (usize, usize), VecStep)> = Vec::new();
    // For a call on a vector inside an element, which element, if named.
    let mut nested_at: HashMap<(usize, usize), Option<&MirOperand>> = HashMap::new();
    // For a move into a container inside an element, where in the element
    // that container sits (`ps[0].racks.push(r)`).
    let mut put_within: HashMap<(usize, usize), Within> = HashMap::new();
    // A vector or map moved whole into a literal under construction, the
    // one value ever stored at those bytes (`Holder(v: v)`), lives there
    // from then on: `v.push(r)` and a later `s.v.pop()` work on one vector
    // (#3006). Only a literal's zeroed bytes: they held no vector before
    // the store, so no call on them can come before it. A store into a
    // struct that came from elsewhere (`s.v = v` after `s = mk()`) frees
    // the vector there first, which isn't `v`'s.
    let literal: HashSet<LocalId> = {
        let mut zeroed: HashMap<LocalId, u32> = HashMap::new();
        for s in func.blocks.iter().flat_map(|b| &b.statements) {
            if let MirStmtKind::ZeroAggregate { local } = &s.kind {
                *zeroed.entry(*local).or_default() += 1;
            }
        }
        zeroed
            .into_iter()
            .filter(|&(l, n)| {
                n == 1
                    && func.blocks.iter().flat_map(|b| &b.statements).all(|s| {
                        uses::stmt_def(s) != Some(l) || matches!(&s.kind, MirStmtKind::ZeroAggregate { .. })
                    })
            })
            .map(|(l, _)| l)
            .collect()
    };
    let moved_into: HashMap<LocalId, Region> = {
        let mut into_place: HashMap<(LocalId, u32), u32> = HashMap::new();
        let mut of_value: HashMap<LocalId, u32> = HashMap::new();
        let mut found: Vec<(LocalId, Region)> = Vec::new();
        for s in func.blocks.iter().flat_map(|b| &b.statements) {
            let MirStmtKind::Store { addr, offset, value, store_size, .. } = &s.kind else { continue };
            let p = frame.place(*addr);
            if p.dynamic || p.through() {
                continue;
            }
            let at = Region { root: known.root(p.root), off: p.off.saturating_add(*offset), len: *store_size, ..p.region() };
            *into_place.entry((at.root, at.off)).or_default() += 1;
            let Some(v) = uses::operand_local(value) else { continue };
            *of_value.entry(known.root(v)).or_default() += 1;
            if matches!(func.local_ty(v), Some(MirType::Container(_))) && literal.contains(&p.root) {
                found.push((known.root(v), at));
            }
        }
        found.into_iter().filter(|(v, at)| of_value[v] == 1 && into_place[&(at.root, at.off)] == 1).collect()
    };
    // Where the vector or map `l` is, or points at, sits. One reached
    // through an element (`ps[0].racks`) sits in the outer container.
    let spot = |l: LocalId| -> Spot {
        if let Some(r) = frame.containers.get(&l).or_else(|| frame.containers.get(&frame.place(l).root)) {
            return Spot { at: Region { root: known.root(r.root), ..*r }, dynamic: false, nested: true };
        }
        let p = frame.place(l);
        if let Some(&at) = moved_into.get(&known.root(p.root)).filter(|_| !p.dynamic && p.off == 0) {
            return Spot { at, dynamic: false, nested: false };
        }
        let len = if p.dynamic { u32::MAX } else { p.len };
        Spot { at: Region { root: known.root(p.root), len, ..p.region() }, dynamic: p.dynamic, nested: false }
    };
    // The index an element access named, for a pointer into an element:
    // `outer[1]` is `rask_vec_get(outer, 1)`.
    let elem_of = |l: LocalId| -> Option<&MirOperand> {
        [l, frame.place(l).root].into_iter().find_map(|mut l| {
            for _ in 0..8 {
                let Some(&[(bi, si)]) = defs_of.get(&l).map(Vec::as_slice) else { return None };
                match &func.blocks[bi].statements[si].kind {
                    MirStmtKind::Call { func: f, args, .. } if f.returns_a_view() && f.viewed_argument() == Some(0) => return args.get(1),
                    MirStmtKind::Assign {
                        rvalue: MirRValue::Use(MirOperand::Local(u)) | MirRValue::Field { base: MirOperand::Local(u), .. },
                        ..
                    }
                    | MirStmtKind::BindPlace { addr: u, .. } => l = *u,
                    _ => return None,
                }
            }
            None
        })
    };
    // Where `l` points inside the element an element access handed back:
    // `&ps[0].racks` is the `racks` bytes of element 0, `len` long. None
    // when `l` isn't placed on that access's answer itself.
    let within = |l: LocalId, len: u32| -> Option<Within> {
        let p = frame.place(l);
        let &[(bi, si)] = defs_of.get(&p.root)?.as_slice() else { return None };
        let MirStmtKind::Call { func: f, args, .. } = &func.blocks[bi].statements[si].kind else { return None };
        let Some(MirOperand::Local(c)) = args.first() else { return None };
        let view = f.returns_a_view() && f.viewed_argument() == Some(0);
        let of = frame.place(*c);
        (view && !p.dynamic && !p.through() && frame.containers.contains_key(&p.root))
            .then(|| Within { of: Region { root: known.root(of.root), ..of.region() }, off: p.off, len, index: elem_of(l) })
    };
    // The container an element pointer was read out of: `ps` for
    // `rask_vec_get(ps, 0)`.
    let element_of = |mut l: LocalId| -> Option<LocalId> {
        for _ in 0..8 {
            let Some(&[(bi, si)]) = defs_of.get(&l).map(Vec::as_slice) else { return None };
            match &func.blocks[bi].statements[si].kind {
                MirStmtKind::Call { func: f, args, .. } if f.returns_a_view() && f.viewed_argument() == Some(0) => {
                    return args.first().and_then(uses::operand_local);
                }
                MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(u)), .. } => l = *u,
                _ => return None,
            }
        }
        None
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
            let elem = if container.nested { elem_of(recv) } else { None };
            if is_vec_at(recv) {
                vec_calls.push((container, (bi, si), VecStep::of(f, args, modes)));
                if container.nested {
                    nested_at.insert((bi, si), elem);
                }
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
            let index = args.get(1);
            if fills_receiver && is_container_at(recv) {
                let index = index.filter(|_| f.moves_out());
                for (i, a) in args.iter().enumerate().skip(if index.is_some() { 2 } else { 1 }) {
                    if let (true, Some(v)) = (gives(i), uses::operand_local(a)) {
                        put_in.push((known.root(v), container, (bi, si), index, elem));
                        if let Some(w) = within(recv, 1).filter(|_| container.nested) {
                            put_within.insert((bi, si), w);
                        }
                    }
                }
            }
            let Some(d) = dst else { continue };
            if f.moves_out() {
                // A field take empties that field's bytes, not the rest of
                // the struct after it (`mut old = t.a` leaves `t.b`).
                let container = match args.as_slice() {
                    [MirOperand::Local(a), MirOperand::Constant(MirConst::Int(n))] if f.is_native(crate::runtime_ops::FIELD_TAKE) => {
                        let r = super::taken_from(frame, *a, *n);
                        Spot { at: Region { root: known.root(r.root), ..r }, ..container }
                    }
                    _ => container,
                };
                taken_out.insert(*d, (container, index, (bi, si), elem));
                continue;
            }
            // An element read with no index named (`first()`, `last()`)
            // is some element of the container.
            if f.returns_a_view() && f.viewed_argument() == Some(0) {
                read_at.insert(*d, (container, index));
            }
        }
        uses::visit_terminator_operands(&b.terminator, &mut |op| used.extend(uses::operand_local(op)));
    }
    // An element read out as an option (`rs.get(0)!`, `m.get(1)!`) is
    // the same element once unwrapped (#3101).
    for s in func.blocks.iter().flat_map(|b| &b.statements) {
        if let MirStmtKind::Assign { dst, rvalue: MirRValue::Field { base: MirOperand::Local(o), .. } } = &s.kind {
            if matches!(func.local_ty(*o), Some(MirType::Option(_))) {
                if let Some(&r) = read_at.get(o) {
                    read_at.insert(*dst, r);
                }
            }
        }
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

    // The calls that may run on the vector at `on` between `put` and
    // `taken`, with what each does there. A call on a container inside an
    // element (`outer[0].push(x)`) leaves the outer vector's order alone;
    // one on a vector that may or may not be this one (`vs[i]`) does
    // something unknown to it.
    let between = |on: Spot, put: (usize, usize), taken: (usize, usize)| -> Vec<((usize, usize), VecStep)> {
        vec_calls
            .iter()
            .filter(|&&(c, p, _)| !c.nested && c.same(on) && p != put && p != taken && !comes_before(p, put) && !comes_before(taken, p))
            .filter_map(|&(c, p, s)| match renewed_between(put, p) {
                Some(true) => None,
                Some(false) => Some((p, VecStep::Unknown)),
                None => Some((p, if c.exact() && on.exact() { s } else { VecStep::Unknown })),
            })
            .collect()
    };
    let step_at = |on: Spot, at: (usize, usize)| {
        vec_calls.iter().find(|&&(c, p, _)| c.exact() && c.same(on) && p == at).map_or(VecStep::Unknown, |&(_, _, s)| s)
    };
    // Does something other than the calls followed here reach the vector
    // at `on`: `grow(5, mutate v)`, a closure holding `&v`, a move of `v`?
    // Anything else that names the vector, or an address of it, means
    // where a rack sits in it isn't known. Only a vector: a map's keys
    // stay put whatever reaches it.
    let rack_free = |l: LocalId| func.local_ty(l).is_some_and(|t| program.edges.rack_free(t));
    // `moved`, when given, is a move of the whole vector that is followed
    // (`outer.push(inner)`), so it doesn't count.
    // Is every read of `w` that may see the value it was given at `given`
    // a copy into a name `rooted` holds, or its end? A read after a later
    // write surely replaced that value (`w = Vec.new()`, then `w.push(x)`)
    // works on the new one.
    let only_passed_on = |w: LocalId, given: (usize, usize), rooted: &dyn Fn(LocalId) -> bool| -> bool {
        let defs = defs_of.get(&w).map(Vec::as_slice).unwrap_or(&[]);
        let sees = |p: (usize, usize)| reaches(given, p) && !defs.iter().any(|&e| e != given && comes_before(given, e) && surely_before(e, p));
        func.blocks.iter().enumerate().all(|(bi, b)| {
            !(uses::terminator_uses(&b.terminator).contains(&w) && sees((bi, b.statements.len())))
                && b.statements.iter().enumerate().all(|(si, st)| {
                    !uses::stmt_uses(st).contains(&w)
                        || !sees((bi, si))
                        || match &st.kind {
                            MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(u)) } => *u == w && frame.copied_through.contains_key(dst) && rooted(*dst),
                            MirStmtKind::Drop { .. } | MirStmtKind::ScopeEnd { .. } => true,
                            _ => false,
                        }
                })
        })
    };
    // `after`, when given, is where the variable got the vector asked
    // about: what ran surely before it worked on the one it held before.
    let escaped_since = |on: Spot, moved: Option<(usize, usize)>, after: Option<(usize, usize)>| -> bool {
        let rooted = |l: LocalId| spot(l).at.overlaps(on.at);
        let is_vec = vec_calls.iter().any(|&(c, _, _)| c.same(on));
        is_vec
            && func.blocks.iter().enumerate().any(|(bi, b)| {
                b.statements.iter().enumerate().any(|(si, st)| {
                    if moved == Some((bi, si))
                        || after.is_some_and(|a| surely_before((bi, si), a))
                        || !uses::stmt_uses(st).into_iter().any(rooted)
                    {
                        return false;
                    }
                    match &st.kind {
                        // Freeing it (`p.racks = Vec.new()` releases the
                        // old one) moves nothing out.
                        MirStmtKind::Assign { rvalue: MirRValue::Ref(_), .. } | MirStmtKind::Drop { .. } | MirStmtKind::ReleaseSlot { .. } => false,
                        // Another name for the same vector (`v` bound from
                        // `Vec.new()`'s temporary, `p.v` read out of `p`).
                        MirStmtKind::Assign { dst, rvalue: MirRValue::Use(_) | MirRValue::Field { .. } | MirRValue::BinaryOp { .. } }
                            if rooted(*dst) =>
                        {
                            false
                        }
                        // A variable given several values that only passes
                        // this one on, into names followed back to it
                        // (`mut w = v`, `mut t = w`, `w = Vec.new()`):
                        // nothing reaches the vector through it (#2948).
                        MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(_)) } if only_passed_on(*dst, (bi, si), &rooted) => false,
                        // Reading another field of the struct (`p.n`, `p.spare`):
                        // the value read is placed at that field, or can't hold
                        // a rack at all. A field read that may be this vector
                        // is placed on it, and took the arm above.
                        MirStmtKind::Assign { dst, rvalue: MirRValue::Field { .. } } => {
                            frame.place(*dst).root == *dst && !rack_free(*dst)
                        }
                        // A vector stored into the field (`Pool(v: Vec.new())`)
                        // replaces it. Storing it into a variable's bytes
                        // moves it where `held_in` follows it (`Pool(racks: v)`);
                        // anywhere else it is lost track of.
                        MirStmtKind::Store { addr, value, .. } => {
                            let p = frame.place(*addr);
                            uses::operand_local(value).is_some_and(rooted) && (p.dynamic || p.through())
                        }
                        MirStmtKind::Call { func: f, args, .. } => {
                            if vec_calls.iter().any(|&(c, p, _)| c.same(on) && p == (bi, si)) {
                                args.iter().skip(1).filter_map(uses::operand_local).any(rooted)
                            } else {
                                // Lent for reading (`show(p)`), nothing can
                                // take the rack out.
                                args.iter().enumerate().any(|(i, a)| uses::operand_local(a).is_some_and(rooted) && !lent(f, i))
                            }
                        }
                        _ => true,
                    }
                })
            })
    };
    let escaped_but = |on: Spot, moved: Option<(usize, usize)>| escaped_since(on, moved, None);
    let escaped = |on: Spot| escaped_but(on, None);
    // A rack taken back out stays out only while what took it is left
    // alone until the take: `v.push(unwrap(back))` puts it back in.
    let kept_out = |at: (usize, usize), taken: (usize, usize)| -> bool {
        let MirStmtKind::Call { dst: Some(d), .. } = &func.blocks[at.0].statements[at.1].kind else { return false };
        let between = |p: (usize, usize)| p != at && p != taken && !comes_before(p, at) && !comes_before(taken, p);
        // The names it goes by: what took it, and what that is copied or
        // unwrapped into (`let mine = v.pop()!` reads the payload out).
        let mut names: HashSet<LocalId> = HashSet::from([known.root(*d)]);
        loop {
            let before = names.len();
            for b in &func.blocks {
                for st in &b.statements {
                    if let MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(u)) | MirRValue::Field { base: MirOperand::Local(u), .. } } = &st.kind {
                        if names.contains(&known.root(*u)) && !rack_free(*dst) {
                            names.insert(known.root(*dst));
                        }
                    }
                }
            }
            if names.len() == before {
                break;
            }
        }
        let held = |l: LocalId| names.contains(&known.root(l));
        !func.blocks.iter().enumerate().any(|(bi, b)| {
            b.statements.iter().enumerate().any(|(si, st)| {
                // Uses that can't put it back: another of its names, a read
                // into something that can't hold a rack (`tag`), a call lent
                // it for reading. Anything else may hand it back.
                let harmless = match &st.kind {
                    MirStmtKind::Assign { dst, rvalue: MirRValue::Use(_) | MirRValue::Field { .. } } if held(*dst) => true,
                    MirStmtKind::Assign { dst, .. } => rack_free(*dst),
                    MirStmtKind::Call { func: f, args, .. } => {
                        args.iter().enumerate().all(|(i, a)| !uses::operand_local(a).is_some_and(held) || lent(f, i))
                    }
                    _ => false,
                };
                between((bi, si)) && !harmless && uses::stmt_uses(st).into_iter().any(held)
            })
        })
    };
    // Where a fresh vector was stored into the bytes at `on`, a field of a
    // struct (`Pool(racks: Vec.new())`, #3111): known when that store is the
    // only write to those bytes, the struct is written nowhere else, and the
    // vector was empty and untouched until stored.
    let stored_empty = |on: Spot| -> Option<(usize, usize)> {
        if !defs_of.get(&on.at.root).into_iter().flatten().all(|&(bi, si)| matches!(func.blocks[bi].statements[si].kind, MirStmtKind::ZeroAggregate { .. })) {
            return None;
        }
        let mut writes = func.blocks.iter().enumerate().flat_map(|(bi, b)| b.statements.iter().enumerate().map(move |(si, s)| ((bi, si), s))).filter_map(|(at, s)| match &s.kind {
            MirStmtKind::Store { addr, offset, value, store_size, .. } => {
                let p = frame.place(*addr);
                let here = Region::new(known.root(p.root), p.off.saturating_add(*offset), *store_size);
                (known.root(p.root) == on.at.root && (p.dynamic || p.through() || here.overlaps(on.at))).then_some((at, here, p.dynamic || p.through(), uses::operand_local(value)))
            }
            MirStmtKind::ArrayStore { .. } if uses::stmt_uses(s).into_iter().any(|l| known.root(frame.place(l).root) == on.at.root) => {
                Some((at, on.at, true, None))
            }
            _ => None,
        });
        let (at, here, inexact, value) = writes.next()?;
        if inexact || writes.next().is_some() || here.off != on.at.off {
            return None;
        }
        let v = known.root(value?);
        let mut l = v;
        for _ in 0..8 {
            let Some(&[d]) = defs_of.get(&l).map(Vec::as_slice) else { return None };
            match &func.blocks[d.0].statements[d.1].kind {
                MirStmtKind::Call { func: f, .. } if f.effects().starts_empty => break,
                MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(u)), .. } => l = *u,
                _ => return None,
            }
        }
        let mine = |x: LocalId| known.root(x) == v;
        let untouched = func.blocks.iter().flat_map(|b| &b.statements).all(|st| {
            !uses::stmt_uses(st).into_iter().any(mine)
                || matches!(&st.kind, MirStmtKind::Assign { dst, rvalue: MirRValue::Use(_) } if mine(*dst))
                || matches!(&st.kind, MirStmtKind::Store { value: MirOperand::Local(x), .. } if mine(*x))
                || matches!(st.kind, MirStmtKind::UnwindArm { .. } | MirStmtKind::UnwindDisarm { .. })
        });
        untouched.then_some(at)
    };
    // How many elements the vector at `on` holds just before `put`: known
    // when it was made empty on every path to `put` and only pushes, pops
    // and reads that surely ran in between touched it since (`v.push(a)`,
    // `v.push(r)`: `r` is `v[1]`).
    let len_before = |on: Spot, put: (usize, usize)| -> Option<i64> {
        if !on.exact() {
            return None;
        }
        let mut l = on.at.root;
        let mut made = None;
        for _ in 0..8 {
            let Some(&[at]) = defs_of.get(&l).map(Vec::as_slice) else { break };
            match &func.blocks[at.0].statements[at.1].kind {
                MirStmtKind::Call { func: f, .. } if f.effects().starts_empty => {
                    made = Some(at);
                    break;
                }
                MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(u)), .. } => l = *u,
                _ => break,
            }
        }
        let made = made.filter(|_| on.at.off == 0).or_else(|| stored_empty(on)).filter(|&m| surely_before(m, put))?;
        let mut n = 0i64;
        let mut steps: Vec<_> = vec_calls.iter().filter(|&&(c, p, _)| !c.nested && c.same(on) && p != put && !comes_before(put, p)).collect();
        steps.sort_unstable_by(|a, b| chain_order(&a.1, &b.1));
        for &&(c, p, step) in &steps {
            match renewed_between(p, put) {
                Some(true) => continue,
                Some(false) => return None,
                None => {}
            }
            if !c.exact() || !surely_before(made, p) || !surely_before(p, put) {
                return None;
            }
            match step {
                VecStep::Push => n += 1,
                VecStep::Pop => n = (n - 1).max(0),
                VecStep::Read => {}
                _ => return None,
            }
        }
        Some(n)
    };
    // Where a rack moved into the vector at `on` by `put` sits just
    // before `until`. A push puts it last, and also at a known index when
    // the vector's length is known; both are followed. A take between
    // hands it out (`Out`).
    let slots_at = |on: Spot, put: (usize, usize), until: (usize, usize), moved: Option<(usize, usize)>| -> (Slot, Option<Slot>) {
        if escaped_but(on, moved) {
            return (Slot::Lost, None);
        }
        // A read moves nothing, wherever it runs.
        let steps: Vec<_> = between(on, put, until).into_iter().filter(|&(_, s)| !matches!(s, VecStep::Read)).collect();
        // A put or take an earlier pass of a loop may have run again
        // (`for i in 0..2 { v.pop() }`) isn't followed.
        let in_order = !reaches(put, put)
            && !reaches(until, until)
            && steps.iter().all(|&(p, _)| surely_before(put, p) && surely_before(p, until));
        let follow = |start: Slot| -> Slot {
            let mut pos = if in_order { start } else { Slot::Lost };
            let mut steps = steps.clone();
            steps.sort_unstable_by(|a, b| chain_order(&a.0, &b.0));
            for (p, step) in steps {
                pos = pos.after(step, &constant);
                if pos == Slot::Out {
                    if !kept_out(p, until) {
                        pos = Slot::Lost;
                    }
                    break;
                }
            }
            pos
        };
        let put_step = step_at(on, put);
        let from_front = match (put_step, len_before(on, put)) {
            (VecStep::Push, Some(n)) => Some(follow(Slot::Front(n))),
            _ => None,
        };
        (follow(Slot::put_by(put_step, &constant)), from_front)
    };
    // Whether the take at `taken` hands out a rack sitting at one of
    // `slots` (counted from the end, and from the front when known):
    // either proving it missed is enough.
    let taken_from = |(end, front): (Slot, Option<Slot>), take: VecStep| -> Option<LinkLoss> {
        let from_end = end.taken_by(take, &constant);
        let from_front = front.map(|f| f.taken_by(take, &constant));
        match (from_end, from_front) {
            (None, _) | (_, Some(None)) => None,
            (Some(LinkLoss::RackFreed), _) | (_, Some(Some(LinkLoss::RackFreed))) => Some(LinkLoss::RackFreed),
            (how, _) => how,
        }
    };
    // Is the take at `taken` surely, maybe, or not the call that hands out
    // the rack `put` moved into the vector at `on`?
    let followed = |on: Spot, put: (usize, usize), taken: (usize, usize), take: VecStep| -> Option<LinkLoss> {
        taken_from(slots_at(on, put, taken, None), take)
    };

    // The racks links point into, and the value a put moved: a payload
    // unwrapped from a `pop` is what the pop took.
    let racks: HashSet<LocalId> = links.iter().filter_map(|&l| known.inserted_into(l)).collect();
    let came_from = |v: LocalId| known.root(frame.payload_of.get(&v).copied().unwrap_or(v));
    // Does the take at `taken`, on the vector in element `j` of an outer
    // vector, hand out the rack `r` that was pushed into `inner` before
    // `inner` moved whole into that element at `put`? The rack's place in
    // `inner` is followed up to the move, then through the calls on
    // `outer[j]`: `inner.push(r)`, `outer.push(inner)`,
    // `outer[0].push(x)`, `outer[0].pop()` takes `x`, not `r` (#2715).
    // `None` when that can't be followed.
    // Did the outer vector at `outer` keep every element at its index from
    // `put` to `at`: nothing but reads and pushes on it, nothing else
    // reaching it? Then a constant index names the same element on both
    // sides (`outer[0].push(r)`, `outer.insert(0, x)` breaks it).
    let kept_order = |outer: Spot, put: (usize, usize), at: (usize, usize)| -> bool {
        let outer = Spot { nested: false, ..outer };
        !escaped(outer) && between(outer, put, at).iter().all(|&(_, s)| matches!(s, VecStep::Read | VecStep::Push))
    };
    let inner_take = |r: LocalId, inner: LocalId, outer: Spot, put: (usize, usize), j: &MirOperand, taken: (usize, usize)| -> Option<Option<LinkLoss>> {
        let inner = came_from(inner);
        let mut into = put_in.iter().filter(|&&(v, c, p, _, _)| c.exact() && c.at.root == inner && came_from(v) == r && comes_before(p, put));
        let (&(_, c, p, _, _), None) = (into.next()?, into.next()) else { return None };
        // The steps on `outer[j]` are matched by index, so every element
        // must keep its index across them, and each must run once.
        if reaches(put, put) || reaches(taken, taken) || !kept_order(outer, put, taken) {
            return None;
        }
        let (mut end, mut front) = slots_at(c, p, put, Some(put));
        let mut steps = Vec::new();
        for &(c, p, step) in &vec_calls {
            if !c.nested || c.at.root != outer.at.root || p == put || p == taken || comes_before(p, put) || comes_before(taken, p) || matches!(step, VecStep::Read) {
                continue;
            }
            match nested_at.get(&p).copied().flatten() {
                Some(e) if same_index(e, j) => steps.push((p, step)),
                Some(e) if differs(e, j) => {}
                _ => return None,
            }
        }
        if !steps.iter().all(|&(p, _)| surely_before(put, p) && surely_before(p, taken)) {
            return None;
        }
        steps.sort_unstable_by(|a, b| chain_order(&a.0, &b.0));
        for (p, step) in steps {
            for pos in std::iter::once(&mut end).chain(front.as_mut()) {
                *pos = pos.after(step, &constant);
                if *pos == Slot::Out && !kept_out(p, taken) {
                    *pos = Slot::Lost;
                }
            }
        }
        let take = vec_calls.iter().find(|&&(_, p, _)| p == taken).map_or(VecStep::Unknown, |&(_, _, s)| s);
        Some(taken_from((end, front), take))
    };
    // The bytes `c` were emptied or written over between `put` and the
    // take at `taken`: a field take of them (`mut keep = p.racks`) moved
    // out what was put in, and a store (`p.racks = Vec.new()`) put another
    // vector there. A take from those same bytes then can't hand out what
    // `put` moved in; one from where the field take moved it can.
    let emptied_between = |c: Spot, put: (usize, usize), taken: (usize, usize)| -> bool {
        let is_field_take = |(bi, si): (usize, usize)| {
            matches!(&func.blocks[bi].statements[si].kind, MirStmtKind::Call { func: f, .. } if f.is_native(crate::runtime_ops::FIELD_TAKE))
        };
        let between = |p: (usize, usize)| p != put && p != taken && surely_before(put, p) && surely_before(p, taken);
        // The vector `put` filled. Storing it into the field (`Holder(v: v)`)
        // moves it there rather than writing over it.
        let filled = match &func.blocks[put.0].statements[put.1].kind {
            MirStmtKind::Call { args, .. } => args.first().and_then(uses::operand_local).map(|l| known.root(l)),
            _ => None,
        };
        taken_out.values().any(|&(t, _, when, _)| is_field_take(when) && t.at.covers(c.at) && between(when))
            || func.blocks.iter().enumerate().any(|(bi, b)| {
                b.statements.iter().enumerate().any(|(si, st)| {
                    let MirStmtKind::Store { addr, offset, store_size, value, .. } = &st.kind else { return false };
                    if filled.is_some() && uses::operand_local(value).map(|l| known.root(l)) == filled {
                        return false;
                    }
                    let p = frame.place(*addr);
                    let at = Region::new(known.root(p.root), p.off.saturating_add(*offset), *store_size);
                    !p.dynamic && !p.through() && at.covers(c.at) && between((bi, si))
                })
            })
    };
    // Which racks the element `d` took out may be, and how surely, given
    // what the elements taken out so far may be (`took`, by root): an
    // element taken out of one vector and moved into another
    // (`w.push(v.remove(0))`) carries its rack with it (#2666).
    let took_by = |d: LocalId, took: &HashMap<LocalId, HashMap<LocalId, LinkLoss>>| -> HashMap<LocalId, LinkLoss> {
        let Some(&(recv, at, taken, elem)) = taken_out.get(&d) else { return HashMap::new() };
        let both_sure = |a: LinkLoss, b: LinkLoss| if a == LinkLoss::RackFreed { b } else { LinkLoss::ElementFreed };
        // The vectors the one taken from may be through copies the spot
        // doesn't follow: a rack put in one of them before it was copied
        // out may be the element taken.
        let recv_var = match &func.blocks[taken.0].statements[taken.1].kind {
            MirStmtKind::Call { args, .. } if recv.exact() => match args.first().and_then(uses::operand_local).map(|r| frame.place(r)) {
                Some(p) if !p.dynamic => Some(p.root),
                _ => None,
            },
            _ => None,
        };
        let copied: Vec<(Origin, (usize, usize))> = recv_var.map_or_else(Vec::new, |v| held_from(v, taken));
        // Where the receiver's own variable got the vector it holds, when
        // one write surely did: what ran on the variable before that ran
        // on another vector (`cur = spare`, then `spare = tmp`).
        let got_at = match recv_var.and_then(|v| defs_of.get(&v)).map(Vec::as_slice) {
            Some(defs) => {
                let mut own = copied.iter().filter(|&&(_, d)| defs.contains(&d));
                match (own.next(), own.next()) {
                    (Some(&(_, d)), None) if surely_before(d, taken) => Some(d),
                    _ => None,
                }
            }
            None => None,
        };
        // Where the copy a rack put at `put` reached the receiver through
        // was read, when there is one.
        let copy_read = |c: Spot, put: (usize, usize)| {
            if !c.exact() {
                return None;
            }
            copied
                .iter()
                .find(|&&(from, read)| {
                    let at = match from {
                        Origin::Var(u) => Region { root: known.root(u), ..recv.at },
                        Origin::Bytes(r) if recv.at.off == 0 => r,
                        Origin::Bytes(_) => return false,
                    };
                    c.same(Spot { at, ..recv }) && reaches(put, read)
                })
                .map(|&(_, read)| read)
        };
        let through_copy = |c: Spot, put: (usize, usize)| copy_read(c, put).is_some();
        // Does the pop at `taken` surely take a rack pushed under the
        // receiver's own name after the copy read at `read`? Pushes that
        // each surely run once outnumber every pop in between, and
        // nothing else reaches the vector: `mut w = v`, `w.push(x)`,
        // `w.pop()` takes `x`.
        let newer_on_top = |read: (usize, usize)| -> bool {
            if !matches!(step_at(recv, taken), VecStep::Pop) || reaches(taken, taken) || escaped_since(recv, None, got_at) {
                return false;
            }
            let (mut pushes, mut pops) = (0, 0);
            for (p, step) in between(recv, read, taken) {
                match step {
                    VecStep::Read => {}
                    VecStep::Push if surely_before(p, taken) && !reaches(p, p) && surely_before(read, p) => pushes += 1,
                    VecStep::Pop if !reaches(p, p) => pops += 1,
                    _ => return false,
                }
            }
            pushes > pops
        };
        // Does the take at `taken` hand out the rack put at `put` into
        // `c`, whose vector reached the receiver through the copy read at
        // `read`? The rack's place is followed through the calls on `c` up
        // to the copy, then through those on the receiver after it:
        // `v.push(r)`, `v.push(x)`, `mut old = v`, `old.pop()` takes `x`.
        let copied_taken = |c: Spot, put: (usize, usize), read: (usize, usize)| -> Option<LinkLoss> {
            let maybe = Some(LinkLoss::ElementFreed);
            if reaches(read, read) || reaches(taken, taken) || escaped_since(recv, None, got_at) {
                return maybe;
            }
            let steps: Vec<_> = between(recv, read, taken).into_iter().filter(|&(_, s)| !matches!(s, VecStep::Read)).collect();
            if !steps.iter().all(|&(p, _)| surely_before(read, p) && surely_before(p, taken)) {
                return maybe;
            }
            let (mut end, mut front) = slots_at(c, put, read, Some(read));
            let mut steps = steps;
            steps.sort_unstable_by(|a, b| chain_order(&a.0, &b.0));
            for (p, step) in steps {
                for pos in std::iter::once(&mut end).chain(front.as_mut()) {
                    *pos = pos.after(step, &constant);
                    if *pos == Slot::Out && !kept_out(p, taken) {
                        *pos = Slot::Lost;
                    }
                }
            }
            taken_from((end, front), step_at(recv, taken))
        };
        // How the rack `r` sits in `recv` while the element is taken: at
        // this index or key for sure, or maybe. Through what holds it too:
        // `inner.push(r)` then `outer.push(inner)`, or an element taken
        // out that may be it.
        let sits = |r: LocalId| -> Option<LinkLoss> {
            let mut holders: HashMap<LocalId, LinkLoss> = HashMap::from([(r, LinkLoss::RackFreed)]);
            holders.extend(took.iter().filter_map(|(&t, of)| of.get(&r).map(|&how| (t, how))));
            let mut todo: Vec<LocalId> = holders.keys().copied().collect();
            while let Some(v) = todo.pop() {
                let how = holders[&v];
                // An element taken out is unwrapped before it is kept
                // (`Box1(r: v.pop()!)` keeps the payload, not the pop's
                // result), so what keeps the payload holds it too.
                let payloads = frame.payload_of.iter().filter(|&(_, &w)| known.root(w) == v).map(|(&p, _)| p);
                for h in std::iter::once(v).chain(payloads.collect::<Vec<_>>()).flat_map(|u| known.kept_from(u).map(|(_, h)| h).collect::<Vec<_>>()) {
                    if holders.get(&h).map_or(true, |&had| had != LinkLoss::RackFreed && how == LinkLoss::RackFreed) {
                        holders.insert(h, how);
                        todo.push(h);
                    }
                }
            }
            put_in
                .iter()
                .filter(|&&(_, c, put, _, _)| {
                    (c.same(recv) || through_copy(c, put))
                        && comes_before(put, taken)
                        && renewed_between(put, taken) != Some(true)
                        && !(c.same(recv) && emptied_between(c, put, taken))
                })
                .filter_map(|&(v, c, put, index, put_elem)| {
                    let held = holders.get(&v).or_else(|| holders.get(&came_from(v))).copied()?;
                    // Which vector a copy holds isn't followed: the rack may be taken.
                    if !c.same(recv) {
                        let how = match copy_read(c, put) {
                            Some(read) if newer_on_top(read) || emptied_between(c, put, read) => None,
                            Some(read) => copied_taken(c, put, read),
                            None => Some(LinkLoss::ElementFreed),
                        }?;
                        return Some(both_sure(held, how));
                    }
                    let how = match (c.nested, recv.nested) {
                        // Into a container in one element, out of one in
                        // another (`outer[0].push(r)`, `outer[1].pop()`),
                        // while the outer vector kept its order.
                        (true, true) => {
                            let apart = matches!((put_elem, elem), (Some(i), Some(j)) if differs(i, j));
                            if apart && kept_order(c, put, taken) {
                                None
                            } else {
                                Some(LinkLoss::ElementFreed)
                            }
                        }
                        // Moved whole into the outer vector, then an element
                        // of one of its elements taken: only that element's.
                        (false, true) if c.exact() => match elem {
                            Some(j) => match followed(c, put, taken, VecStep::Replace(j)) {
                                Some(LinkLoss::RackFreed) if held == LinkLoss::RackFreed => {
                                    inner_take(r, v, c, put, j, taken).unwrap_or(Some(LinkLoss::ElementFreed))
                                }
                                how => how.map(|_| LinkLoss::ElementFreed),
                            },
                            None => Some(LinkLoss::ElementFreed),
                        },
                        _ if !c.exact() || !recv.exact() => Some(LinkLoss::ElementFreed),
                        _ => {
                            let alone = between(recv, put, taken).is_empty();
                            match (index, at) {
                                (Some(i), Some(at)) if alone && same_index(i, at) => Some(LinkLoss::RackFreed),
                                (Some(i), Some(at)) if alone && !escaped(recv) && differs(i, at) => None,
                                _ => followed(recv, put, taken, step_at(recv, taken)),
                            }
                        }
                    }?;
                    Some(both_sure(held, how))
                })
                .min_by_key(|how| *how != LinkLoss::RackFreed)
        };
        racks.iter().filter_map(|&r| sits(r).map(|how| (r, how))).collect()
    };
    // Followed until nothing more is learnt: each round lets an element
    // taken out in the last one carry its racks one move further.
    let mut took: HashMap<LocalId, HashMap<LocalId, LinkLoss>> = HashMap::new();
    for _ in 0..=taken_out.len() {
        let mut next: HashMap<LocalId, HashMap<LocalId, LinkLoss>> = HashMap::new();
        for &d in taken_out.keys() {
            for (r, how) in took_by(d, &took) {
                let had = next.entry(known.root(d)).or_default().entry(r).or_insert(how);
                if how == LinkLoss::RackFreed {
                    *had = how;
                }
            }
        }
        if next == took {
            break;
        }
        took = next;
    }
    let element_freed = |d: LocalId| -> Vec<(LocalId, LinkLoss)> {
        let Some(&(recv, at, _, _)) = taken_out.get(&d) else { return Vec::new() };
        let of = took.get(&known.root(d));
        links
            .iter()
            .filter_map(|&l| {
                let rack = known.inserted_into(l)?;
                if read_at.get(&rack).is_some_and(|&(c, i)| c.exact() && recv.exact() && c.same(recv) && i.zip(at).is_some_and(|(i, at)| same_index(i, at))) {
                    return Some((l, LinkLoss::RackFreed));
                }
                of.and_then(|of| of.get(&rack)).map(|&how| (l, how))
            })
            .collect()
    };

    // Freeing an element taken out of a vector made empty here, and
    // reached only by the calls followed, frees just the racks moved into
    // it at that index: `v.push(r)`, `v.push(Rack.new())`, then
    // `discard v.remove(1)` leaves `r` alone (#2714). Any other value
    // freed may hold any rack reached inside a container.
    let made_empty = |mut l: LocalId| -> bool {
        for _ in 0..8 {
            let Some(&[at]) = defs_of.get(&l).map(Vec::as_slice) else { return false };
            match &func.blocks[at.0].statements[at.1].kind {
                MirStmtKind::Call { func: f, .. } => return f.effects().starts_empty,
                MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(u)), .. } => l = *u,
                _ => return false,
            }
        }
        false
    };
    // A vector is followed whole when it was made empty here and nothing
    // reached it but the calls followed (and `moved`, the move that put it
    // in an outer vector). Inside an outer vector, that holds for the outer
    // one and for every vector moved into it: `inner.push(r)`,
    // `outer.push(inner)`, then `discard outer[0].remove(1)` (#2715).
    let followed_whole = |on: Spot, moved: Option<(usize, usize)>| on.exact() && on.at.off == 0 && made_empty(on.at.root) && !escaped_but(on, moved);
    let freed_value = |l: LocalId| -> Vec<(LocalId, LinkLoss)> {
        let from = came_from(l);
        let taken = taken_out.iter().find(|(&d, _)| known.root(d) == from || known.root(d) == known.root(l));
        let whole = |recv: Spot| {
            if !recv.nested {
                return followed_whole(recv, None);
            }
            let outer = Spot { nested: false, ..recv };
            followed_whole(outer, None)
                && put_in
                    .iter()
                    .filter(|&&(_, c, _, _, _)| !c.nested && c.same(outer))
                    .all(|&(v, _, put, _, _)| followed_whole(spot(came_from(v)), Some(put)))
        };
        match taken {
            Some((&d, &(recv, ..))) if whole(recv) => element_freed(d),
            _ => freed(l),
        }
    };

    // What a statement stored into a variable's bytes (`Pool(racks: w)`
    // stores `w` at the field): the value's root, the bytes written, where.
    // A store behind a pointer or at an index known only at run time isn't
    // placed.
    let stored: Vec<(LocalId, Region, (usize, usize))> = func
        .blocks
        .iter()
        .enumerate()
        .flat_map(|(bi, b)| b.statements.iter().enumerate().map(move |(si, s)| (bi, si, s)))
        .filter_map(|(bi, si, s)| {
            let MirStmtKind::Store { addr, offset, value: MirOperand::Local(v), store_size, .. } = &s.kind else { return None };
            let p = frame.place(*addr);
            if p.dynamic || p.through() || rack_free(*v) {
                return None;
            }
            let at = Region::new(known.root(p.root), p.off.saturating_add(*offset), *store_size);
            Some((known.root(*v), at, (bi, si)))
        })
        .collect();
    // A variable a value was stored into is followed only while nothing
    // reaches into it but copies of it, reads that can't hold a rack,
    // calls lent it for reading, more stores and its release: a call
    // handed it to change (`take_one(mutate p)`) may take the rack back
    // out.
    let left_alone = |root: LocalId| -> bool {
        let mine = |l: LocalId| known.root(l) == root;
        func.blocks.iter().flat_map(|b| &b.statements).all(|st| {
            if !uses::stmt_uses(st).into_iter().any(mine) {
                return true;
            }
            match &st.kind {
                MirStmtKind::Store { addr, value, .. } => mine(*addr) && !uses::operand_local(value).is_some_and(mine),
                MirStmtKind::Drop { .. } | MirStmtKind::ScopeEnd { .. } => true,
                MirStmtKind::Assign { dst, rvalue: MirRValue::Use(_) } => mine(*dst),
                MirStmtKind::Assign { dst, rvalue: MirRValue::Field { .. } } => mine(*dst) || rack_free(*dst),
                MirStmtKind::Call { func: f, args, .. } => {
                    args.iter().enumerate().all(|(i, a)| !uses::operand_local(a).is_some_and(mine) || lent(f, i))
                }
                _ => false,
            }
        })
    };

    // The bytes a `rask_field_take` answering `u` emptied: `p.racks =
    // p.spare` moves out what was stored at `p.spare`. With how surely what
    // was moved there is what the take got: a field of a container's
    // element (`ps[0].racks`) is placed only at the container, where any of
    // its elements' fields sit, so where in the element it was comes along
    // (#3175).
    let field_taken = |u: LocalId| -> Option<(Region, Take, LinkLoss)> {
        let &[(bi, si)] = defs_of.get(&u)?.as_slice() else { return None };
        let MirStmtKind::Call { func: f, args, .. } = &func.blocks[bi].statements[si].kind else { return None };
        let [MirOperand::Local(a), MirOperand::Constant(MirConst::Int(n))] = args.as_slice() else { return None };
        if !f.is_native(crate::runtime_ops::FIELD_TAKE) {
            return None;
        }
        let c = spot(*a);
        let r = super::taken_from(frame, *a, *n);
        if c.nested {
            return Some((c.at, Take { at: (bi, si), within: within(*a, r.len) }, LinkLoss::ElementFreed));
        }
        Some((Region { root: known.root(r.root), ..r }, Take { at: (bi, si), within: None }, LinkLoss::RackFreed))
    };
    // The racks the bytes `here` hold through what was moved into the
    // containers there, or stored there, when they are freed or written
    // over: racks pushed in, values holding racks, elements taken out of
    // another container (`w.push(v.remove(0))`), and containers holding
    // any of those (`w2.push(w)`, `Pool(racks: w)`). Only moves that
    // surely ran before (`put_before`) count, and none into a container
    // something may have taken from first (`may_take`), or that is reached
    // in ways not followed: that may have handed the rack back.
    // Starting from `seeds`: regions, how surely what reaches them is still
    // there, and the field take they were read out of, if any.
    let held_in_from = |seeds: Vec<(Region, LinkLoss, Option<Take>)>, put_before: &dyn Fn((usize, usize)) -> bool, may_take: &dyn Fn((usize, usize)) -> bool| {
        let mut held: HashMap<LocalId, LinkLoss> = HashMap::new();
        let keep = |held: &mut HashMap<LocalId, LinkLoss>, r: LocalId, how: LinkLoss| {
            let had = held.entry(r).or_insert(how);
            if how == LinkLoss::RackFreed {
                *had = how;
            }
        };
        // Moved in by a container call, with the container's spot, or
        // stored in place.
        let moves_in = put_in
            .iter()
            .map(|&(v, c, put, _, _)| (v, c.at, put, Some(c)))
            .chain(stored.iter().map(|&(v, at, put)| (v, at, put, None)));
        let moves_in: Vec<_> = moves_in.collect();
        // With how surely what reaches a region is still there: a value
        // moved into a struct that is then changed in ways not followed
        // (`p.racks = Vec.new()` after `Pool(racks: w)`) may still be.
        // Bytes a field take emptied (`p.racks = p.spare`) held what was
        // moved in before that take, and only takes before it count.
        let mut todo = seeds;
        let mut seen: Vec<(Region, LinkLoss, Option<Take>)> = Vec::new();
        while let Some((h, sure, take)) = todo.pop() {
            if seen.contains(&(h, sure, take)) || sure != LinkLoss::RackFreed && seen.contains(&(h, LinkLoss::RackFreed, take)) {
                continue;
            }
            seen.push((h, sure, take));
            let until = take.map(|t| t.at);
            let before_take = |p: (usize, usize)| until.map_or(true, |t| comes_before(p, t));
            for &(v, at, put, c) in &moves_in {
                if at.root != h.root || !at.overlaps(h) || !put_before(put) || !before_take(put) {
                    continue;
                }
                // `m.insert(k, v)` hands back the value it replaced, never `v`.
                // Only a take that can run after the move takes it back.
                let took_from = taken_out.values().any(|&(t, _, when, _)| {
                    t.at.root == at.root
                        && t.at.overlaps(at)
                        && when != put
                        && reaches(put, when)
                        && may_take(when)
                        && until.map_or(true, |t| when != t && reaches(when, t))
                });
                let lost = match c {
                    Some(c) => escaped(Spot { nested: false, ..c }),
                    None => !left_alone(at.root),
                };
                // A whole element taken out of the container (`ps.remove(0)`)
                // may be another one than where a rack went into a field
                // (`ps[1].racks.push(r)`): the rest shift, so the rack may
                // still be in there.
                let shifted = took_from && c.is_some_and(|c| c.nested);
                if took_from && !shifted {
                    continue;
                }
                let lost = lost || shifted;
                // A take of one field of one element (`ps[0].spare`) gets
                // what was moved into those bytes of that element only: not
                // a push into another field (`ps[0].racks.push(r)`), nor into
                // another element while the elements stay where they are.
                let within = take.and_then(|t| t.within);
                if let (Some(w), Some(c), Some(&p)) = (within, c, put_within.get(&put)) {
                    let outer = Spot { nested: false, ..c };
                    let other_element = w.of == p.of
                        && matches!((w.index, p.index), (Some(i), Some(j)) if differs(i, j))
                        && until.is_some_and(|t| between(outer, put, t).iter().all(|(_, s)| matches!(s, VecStep::Read)))
                        // The take judged doesn't count as reaching the vector.
                        && !escaped_but(outer, until);
                    if !w.overlaps(p) || other_element {
                        continue;
                    }
                }
                let sure = if lost { LinkLoss::ElementFreed } else { sure };
                let cap = |how: LinkLoss| if sure == LinkLoss::RackFreed { how } else { LinkLoss::ElementFreed };
                let v = came_from(v);
                // A literal moved in whole as an element (`ps.push(Pool(racks:
                // Vec.new(), spare: w))`) gives that take only what was stored
                // at the field's bytes in it, when every move into the literal
                // is a store followed there.
                let element = within.zip(c).filter(|&(w, c)| !c.nested && w.of.root == c.at.root && w.of.off == c.at.off);
                let placed = |p: (usize, usize)| stored.iter().any(|s| s.2 == p) || put_in.iter().any(|x| x.2 == p);
                if let Some((w, _)) = element.filter(|_| literal.contains(&v) && spot(v).exact() && known.kept_into(v).all(|(p, x)| rack_free(x) || placed(p))) {
                    let at = spot(v).at;
                    todo.push((Region { off: at.off.saturating_add(w.off), len: w.len, ..at }, sure, None));
                    continue;
                }
                let mut inside = vec![v];
                let mut i = 0;
                while i < inside.len() {
                    let u = inside[i];
                    i += 1;
                    for (_, w) in known.kept_into(u) {
                        if !inside.contains(&w) {
                            inside.push(w);
                        }
                    }
                }
                for u in inside {
                    if racks.contains(&u) {
                        keep(&mut held, u, cap(LinkLoss::RackFreed));
                    }
                    for (&r, &how) in took.get(&u).into_iter().flatten() {
                        keep(&mut held, r, cap(how));
                    }
                    todo.push((spot(u).at, sure, None));
                    todo.extend(field_taken(u).map(|(r, t, how)| (r, cap(how), Some(t))));
                }
            }
        }
        links.iter().filter_map(|&l| held.get(&known.inserted_into(l)?).map(|&how| (l, how))).collect::<Vec<_>>()
    };
    // A whole value a field take made (`mut old = p.racks`) also holds what
    // was moved into those bytes before the take.
    let held_in = |here: Region, put_before: &dyn Fn((usize, usize)) -> bool, may_take: &dyn Fn((usize, usize)) -> bool| {
        let mut seeds = vec![(here, LinkLoss::RackFreed, None)];
        if here.off == 0 && here.len == u32::MAX {
            seeds.extend(field_taken(here.root).map(|(r, t, how)| (r, how, Some(t))));
        }
        held_in_from(seeds, put_before, may_take)
    };
    let whole = |l: LocalId| Region::new(known.root(l), 0, u32::MAX);

    // What the values handed to `var`'s definitions `old` hold, as far
    // as it is traced, and the definitions its value may have come from.
    // A copy out of another name in the chain (`w = _7` after
    // `_7 = pass(r)`) carries that name's value, and one fed from the
    // variable itself (`w = pass(w)`) carries what it held there.
    let handed_to = |var: LocalId, old: &HashSet<Def>| -> (HashSet<Def>, HashSet<LocalId>) {
        let d = known.root(var);
        let mut handed: Vec<LocalId> = Vec::new();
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
                    // One given several values (`mut w = v`, later
                    // `w = Vec.new()`) carries what the definitions still
                    // held here were handed.
                    match defs_of.get(&u).map(Vec::as_slice) {
                        Some([only]) => todo.push(*only),
                        Some(_) => {
                            let live = overwritten.held.get(&(bi, si)).and_then(|h| h.get(&u));
                            todo.extend(live.into_iter().flatten().flatten().copied());
                        }
                        None => {}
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
                // An element taken out (`v.remove(1)`) holds the racks it
                // was taken with, not the container's: `took` has those.
                MirStmtKind::Call { func: f, .. } if f.moves_out() => {}
                MirStmtKind::Call { func: f, args, .. } => {
                    for (i, a) in args.iter().enumerate() {
                        let Some(u) = uses::operand_local(a) else { continue };
                        if !lent(f, i) && !func.local_ty(u).is_some_and(|t| program.edges.rack_free(t)) {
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
        (olds, inside)
    };
    // The links into racks among what `inside` holds: the racks
    // themselves, links read out of them, and the racks an element taken
    // out of a container was taken with (`slot = v.pop()!`, or pushed on:
    // `w.push(v.pop()!)`).
    let held_inside = |inside: &HashSet<LocalId>| -> Vec<(LocalId, LinkLoss)> {
        let out_of: HashSet<LocalId> = inside.iter().flat_map(|&r| known.read_out_of(r)).collect();
        let mut held: HashMap<LocalId, LinkLoss> = HashMap::new();
        for &h in inside {
            for (&r, &how) in took.get(&came_from(h)).into_iter().flatten() {
                let had = held.entry(r).or_insert(how);
                if how == LinkLoss::RackFreed {
                    *had = how;
                }
            }
        }
        links
            .iter()
            .filter_map(|&l| {
                let rack = known.inserted_into(l);
                if rack.is_some_and(|r| inside.contains(&r)) || known.rack_home(l).is_some_and(|h| inside.contains(&h)) || out_of.contains(&l) {
                    return Some((l, LinkLoss::RackFreed));
                }
                held.get(&rack?).map(|&how| (l, how))
            })
            .collect()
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
        let (olds, inside) = handed_to(var, old);
        let old = &olds;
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
                    // Pushed into a container in one of its fields
                    // (`p.racks.push(r)`): still there only if nothing may
                    // have taken it back out (`p.racks.pop()`).
                    let into_field = matches!(&func.blocks[at.0].statements[at.1].kind, MirStmtKind::Call { func: f, .. } if f.shape.is_some());
                    if h == d && held_then(at, var, old) && (!into_field || known.stays_whole(d)) {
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
        let mut freed = held_inside(&inside);
        // The old value came out of a field (`mut old = p.racks`, then
        // `old = Vec.new()`): what was moved into the field before goes.
        // Through copies too: `mut old = p.racks` is the take, then `old = _13`.
        for &(bi, si) in old.iter().flatten() {
            let mut u = match &func.blocks[bi].statements[si].kind {
                MirStmtKind::Call { dst: Some(u), .. } | MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(u)), .. } => *u,
                _ => continue,
            };
            for _ in 0..8 {
                if let Some((r, t, how)) = field_taken(u) {
                    freed.extend(held_in_from(vec![(r, how, Some(t))], &|_| true, &|_| true));
                    break;
                }
                let Some(&[(bj, sj)]) = defs_of.get(&u).map(Vec::as_slice) else { break };
                let MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(w)), .. } = &func.blocks[bj].statements[sj].kind else { break };
                u = *w;
            }
        }
        freed.extend(
            links
                .iter()
                .filter(|&&l| {
                    let rack = known.inserted_into(l);
                    match known.rack_home(l) {
                        _ if rack == Some(d) => made_then(l),
                        Some(h) if h == d => match rack {
                            Some(r) if r != d && known.kept_from(r).next().is_some() => moved_in(r),
                            _ => made_then(l),
                        },
                        Some(_) => false,
                        None => known.read_out_of(d).contains(&l) && made_then(l),
                    }
                })
                .map(|&l| (l, LinkLoss::RackFreed)),
        );
        freed
    };

    // Writing over part of an element (`ps[0].racks = Vec.new()`) frees
    // what that part held. Which part isn't followed, so a rack moved into
    // any part of an element that may be this one, or into a value pushed
    // whole where this element may be, may go with it.
    // The links into what the value `v`, moved into a container at `put`,
    // holds at `at` when it is the element freed: the rack itself, the
    // racks of an element taken out it is, and what was moved into it.
    let element_racks = |v: LocalId, put: (usize, usize), at: (usize, usize)| -> Vec<(LocalId, LinkLoss)> {
        let v = came_from(v);
        let held = |r: LocalId| r == v || took.get(&v).is_some_and(|of| of.contains_key(&r));
        let mut gone: Vec<(LocalId, LinkLoss)> =
            links.iter().filter(|&&l| known.inserted_into(l).is_some_and(held)).map(|&l| (l, LinkLoss::ElementFreed)).collect();
        let inside = held_in(whole(v), &|p| comes_before(p, put), &|p| comes_before(p, at));
        gone.extend(inside.into_iter().map(|(l, _)| (l, LinkLoss::ElementFreed)));
        gone
    };
    let in_element = |addr: LocalId, at: (usize, usize)| -> Vec<(LocalId, LinkLoss)> {
        let elem = elem_of(addr);
        // `addr` is a container inside an element, or the element itself
        // (`rask_vec_get(ps, 0)`, written at the field's offset).
        let outer = match spot(addr) {
            s if s.nested => s,
            _ => match element_of(addr) {
                Some(v) => spot(v),
                None => return Vec::new(),
            },
        };
        let outer = Spot { nested: false, ..outer };
        let mut gone = Vec::new();
        for &(v, c, put, _, put_elem) in &put_in {
            if c.at.root != outer.at.root || !reaches(put, at) {
                continue;
            }
            let may_be = if c.nested {
                !matches!((put_elem, elem), (Some(i), Some(j)) if differs(i, j)) || !kept_order(outer, put, at)
            } else if c.same(outer) {
                match elem {
                    Some(j) if c.exact() => followed(c, put, at, VecStep::Replace(j)).is_some(),
                    _ => true,
                }
            } else {
                false
            };
            if !may_be {
                continue;
            }
            gone.extend(element_racks(v, put, at));
        }
        gone
    };

    // Calling a closure that takes an element out of a container it
    // captured and frees it (`v.remove(0)` dropped in the body) frees the
    // racks that element held, which may be any moved in before, or read
    // out of it (#2713).
    // The closure values a statement may run: the one it calls, and any it
    // hands to a call (`ThreadPool.spawn { .. }`, `run_it(f)`) or stores,
    // which may run later, and every closure those captured, which they may
    // call. Copying, building or releasing one runs nothing.
    let values = fn_values(func, &program.fresh_closures);
    let unknown_fn = |l: LocalId| {
        matches!(func.local_ty(l), Some(MirType::FuncPtr(_)))
            && !frame.closure_fn.contains_key(&l)
            && !frame.fn_choices.contains_key(&l)
            && !values.fresh.contains_key(&l)
    };
    let closures_run = |stmt: &MirStmt| -> Vec<LocalId> {
        if matches!(
            stmt.kind,
            MirStmtKind::Assign { rvalue: MirRValue::Use(_), .. }
                | MirStmtKind::ClosureCreate { .. }
                | MirStmtKind::ClosureDrop { .. }
                | MirStmtKind::Drop { .. }
                | MirStmtKind::ScopeEnd { .. }
                | MirStmtKind::RcInc { .. }
                | MirStmtKind::RcDec { .. }
        ) {
            return Vec::new();
        }
        let mut run: Vec<LocalId> = uses::stmt_uses(stmt).into_iter().flat_map(|c| footprint_closures(frame, c)).collect();
        run.sort();
        run.dedup();
        run
    };
    let closure_emptied = |at: (usize, usize), closure: LocalId| -> Vec<(LocalId, LinkLoss)> {
        let Some((body, captures)) = frame.closure_fn.get(&closure) else { return Vec::new() };
        let Some(Kill::Captures { emptied, .. }) = program.link_kills.get(body) else { return Vec::new() };
        let mut gone = Vec::new();
        for &(o, off, len) in emptied {
            for c in captures.iter().filter(|c| c.offset == o) {
                let p = frame.place(c.local_id);
                let (off, len) = if p.dynamic { (0, u32::MAX) } else { (p.off.saturating_add(off), len) };
                let here = Region { root: known.root(p.root), block: p.block, off, len };
                for &(v, c, put, _, _) in &put_in {
                    if c.at.root == here.root && c.at.overlaps(here) && reaches(put, at) {
                        gone.extend(element_racks(v, put, at));
                    }
                }
                gone.extend(links.iter().filter_map(|&l| {
                    let (c, _) = read_at.get(&known.inserted_into(l)?)?;
                    (c.at.root == here.root && c.at.overlaps(here)).then_some((l, LinkLoss::ElementFreed))
                }));
            }
        }
        gone
    };

    // Overwriting a slot (`p.conns = Rack.new()`) frees the rack it held:
    // one stored there by a write that may come before, with whatever was
    // moved into that, or one read out of it. A slot in a container's
    // element is judged by what went into that element; one behind any
    // other pointer isn't traced.
    // The bytes of another variable `v` was read out of, and where: a
    // field read (`v = p.racks`) or a field moved out (`let Pool(_, racks,
    // _) = p`, a `rask_field_take`).
    let read_out = |v: LocalId| -> Option<(LocalId, u32, u32, (usize, usize))> {
        if let Some((r, t, how)) = field_taken(v) {
            return (how == LinkLoss::RackFreed && r.block.is_none() && r.len != u32::MAX).then(|| (r.root, r.off, r.off.saturating_add(r.len), t.at));
        }
        let &[at] = defs_of.get(&v)?.as_slice() else { return None };
        if !matches!(&func.blocks[at.0].statements[at.1].kind, MirStmtKind::Assign { rvalue: MirRValue::Field { .. }, .. }) {
            return None;
        }
        let p = frame.place(v);
        (p.root != v && !p.dynamic && !p.through()).then(|| (known.root(p.root), p.off, p.off.saturating_add(p.len), at))
    };
    // The links freed with what the bytes `lo..hi` of `holder` hold at
    // `at`: written over, or moved out and dropped. `addr` names those
    // bytes and is not itself a rack placed there.
    let bytes_freed = |holder: LocalId, lo: u32, hi: u32, at: (usize, usize), addr: LocalId| -> Vec<(LocalId, LinkLoss)> {
        let mut held: HashSet<LocalId> = HashSet::new();
        let mut returned: HashSet<LocalId> = HashSet::new();
        // The bytes `lo..hi` of `holder` before `at`, and whether what they
        // hold is surely there. A value read out of another variable's
        // field (`p.spare = p.racks`) holds what that field held then.
        let mut todo: Vec<(LocalId, u32, u32, (usize, usize), bool)> = vec![(holder, lo, hi, at, true)];
        let mut seen = HashSet::new();
        while let Some((holder, lo, hi, at, sure)) = todo.pop() {
            if !seen.insert((holder, lo, hi, at, sure)) || seen.len() > 64 {
                continue;
            }
            let overlaps = |off: u32, len: u32| off < hi && lo < off.saturating_add(len);
            let into = if sure { &mut held } else { &mut returned };
            let mut found: Vec<LocalId> = Vec::new();
            for (bi, b) in func.blocks.iter().enumerate() {
                for (si, s) in b.statements.iter().enumerate() {
                    let MirStmtKind::Store { addr: a, offset: o, value: MirOperand::Local(v), store_size, .. } = &s.kind else { continue };
                    let p = frame.place(*a);
                    if known.root(p.root) == holder && !p.dynamic && !p.through() && overlaps(p.off.saturating_add(*o), *store_size) && comes_before((bi, si), at) {
                        found.push(*v);
                    }
                }
            }
            for l in func.locals.iter().map(|l| l.id) {
                let p = frame.place(l);
                if l != addr && p.root != l && known.root(p.root) == holder && !p.dynamic && !p.through() && is_rack(l) && overlaps(p.off, p.len) {
                    into.insert(known.root(l));
                }
            }
            // A struct a call returned holds what the call was handed where
            // the call put it: `p = make(w)` then `p.racks = Vec.new()`
            // frees `w`'s racks when `make` may return `w` there (#2909).
            // `p = make(w)` lowers as `_9 = make(w); p = _9`: follow the
            // copies back to the call.
            let mut maybe: Vec<LocalId> = Vec::new();
            let mut defs: Vec<(usize, usize)> = defs_of.get(&holder).into_iter().flatten().copied().filter(|&d| comes_before(d, at)).collect();
            let mut copies = 0;
            while let &[d] = defs.as_slice() {
                let MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(src)), .. } = &func.blocks[d.0].statements[d.1].kind else { break };
                copies += 1;
                if copies > 8 {
                    break;
                }
                defs = defs_of.get(src).into_iter().flatten().copied().filter(|&e| comes_before(e, d)).collect();
            }
            for def in defs {
                let MirStmtKind::Call { func: f, args, .. } = &func.blocks[def.0].statements[def.1].kind else { continue };
                let Some(id) = f.func_id().filter(|_| f.shape.is_none()) else { continue };
                for (i, a) in args.iter().enumerate() {
                    let Some(u) = uses::operand_local(a) else { continue };
                    match program.rack_flow.comes_back(id, i) {
                        Back::Nowhere => {}
                        Back::At(r) => {
                            if r.iter().any(|&(o, n)| overlaps(o, n)) {
                                maybe.push(u);
                            }
                        }
                        // Handed back as it came: the bytes are where they
                        // were in the argument.
                        Back::Itself if func.local_ty(u).is_some_and(|t| matches!(t, MirType::Struct(_))) => {
                            todo.push((known.root(u), lo, hi, def, false));
                        }
                        Back::Itself | Back::Anywhere => maybe.push(u),
                    }
                }
            }
            for (vals, sure) in [(found, sure), (maybe, false)] {
                for v in vals {
                    if sure { held.insert(known.root(v)); } else { returned.insert(known.root(v)); }
                    if let Some((h, lo, hi, when)) = read_out(v) {
                        todo.push((h, lo, hi, when, sure));
                    }
                }
            }
        }
        for set in [&mut held, &mut returned] {
            let mut todo: Vec<LocalId> = set.iter().copied().collect();
            while let Some(h) = todo.pop() {
                for (_, v) in known.kept_into(h) {
                    if set.insert(v) {
                        todo.push(v);
                    }
                }
            }
        }
        let here = Region::new(holder, lo, hi - lo);
        let mut gone: Vec<(LocalId, LinkLoss)> = links
            .iter()
            .filter_map(|&l| {
                let r = known.inserted_into(l)?;
                if held.contains(&r) {
                    Some((l, LinkLoss::RackFreed))
                } else {
                    returned.contains(&r).then_some((l, LinkLoss::ElementFreed))
                }
            })
            .collect();
        // A link into a rack reached as an element of a container there
        // (`w.rs[0].insert(..)` then `w.rs = Vec.new()`), as `clear()`
        // would (#3033). The rack may have left the container since.
        gone.extend(
            links
                .iter()
                .filter(|&&l| known.inserted_into(l).and_then(|r| read_at.get(&r)).is_some_and(|(c, _)| c.at.overlaps(here)))
                .map(|&l| (l, LinkLoss::ElementFreed)),
        );
        // And what was moved into a container there (`p.racks.push(r)`
        // then `p.racks = Vec.new()`).
        // A move an earlier pass of a loop may have made counts as maybe.
        let maybe = held_in(here, &|p| reaches(p, at), &|p| !comes_before(at, p));
        gone.extend(maybe.into_iter().map(|(l, _)| (l, LinkLoss::ElementFreed)));
        gone.extend(held_in(here, &|p| comes_before(p, at), &|p| !comes_before(at, p)));
        gone
    };
    let slot_freed = |at: (usize, usize), addr: LocalId, offset: u32, ty: &MirType| -> Vec<(LocalId, LinkLoss)> {
        let place = frame.place(addr);
        if place.dynamic || place.through() || element_of(addr).is_some() {
            return in_element(addr, at);
        }
        let lo = place.off.saturating_add(offset);
        bytes_freed(known.root(place.root), lo, lo.saturating_add(rask_layout::size_of(ty, frame.target)), at, addr)
    };
    // A field moved out (`let Pool(racks, ..) = p`) and dropped frees what
    // the field held when it was read (#2909).
    let field_freed = |l: LocalId| -> Vec<(LocalId, LinkLoss)> {
        read_out(l).map_or_else(Vec::new, |(h, lo, hi, at)| bytes_freed(h, lo, hi, at, l))
    };

    // The links the closures a statement runs or hands on kill.
    let closures_kill = |stmt: &MirStmt, at: (usize, usize)| -> Vec<(LocalId, LinkLoss)> {
        let mut by_closures: Vec<(LocalId, LinkLoss)> = Vec::new();
        for closure in closures_run(stmt) {
            let Some((body, captures)) = frame.closure_fn.get(&closure) else { continue };
            // A function value it captured that nothing here can name may
            // be any closure, which may delete any node. One a fresh call
            // built from plain data reaches none of ours.
            if captures.iter().any(|c| unknown_fn(c.local_id)) {
                by_closures.extend(every(LinkLoss::Revoked));
                continue;
            }
            by_closures.extend(match program.link_kills.get(body) {
                Some(Kill::Every) => every(LinkLoss::Revoked),
                Some(Kill::Unnamed) => unnamed(at),
                Some(Kill::Captures { named, .. }) => captures
                    .iter()
                    .filter(|c| named.contains(&c.offset))
                    .flat_map(|c| named_delete(c.local_id, None, at))
                    .collect(),
                None => Vec::new(),
            });
        }
        by_closures
    };

    // The links a statement kills, after it has read its operands.
    let kills = |stmt: &MirStmt, at: (usize, usize)| -> Vec<(LocalId, LinkLoss)> {
        let by_closures = closures_kill(stmt, at);
        if matches!(stmt.kind, MirStmtKind::ClosureCall { .. }) {
            return by_closures;
        }
        // `discard v` frees what a container still holds, judged as at
        // its scope end: a rack it may have handed back (`v.remove(0)`)
        // isn't freed with it.
        if let MirStmtKind::Drop { local } = &stmt.kind {
            // A vector taken out of a container of vectors holding racks
            // holds racks of its own: `discard outer.pop()!` (#2909).
            let out_of_racks = !handed_on.contains(local)
                && taken_out.iter().any(|(&d, &(recv, ..))| {
                    (known.root(d) == came_from(*local) || known.root(d) == known.root(*local)) && racks_in(recv.at.root)
                });
            let from_field = field_freed(*local);
            if is_container(known.root(*local)) && !ends_here(*local) && !out_of_racks {
                return from_field;
            }
            let mut killed = from_field;
            killed.extend(freed_value(*local));
            killed.extend(element_freed(*local));
            killed.extend(held_in(whole(*local), &|_| true, &|_| true));
            // What it was made from goes with it (`discard make(w)`).
            let defs: HashSet<Def> = defs_of.get(local).into_iter().flatten().map(|&at| Some(at)).collect();
            killed.extend(held_inside(&handed_to(*local, &defs).1));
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
                    let defs: HashSet<Def> = defs_of.get(&l).into_iter().flatten().map(|&at| Some(at)).collect();
                    let gone = freed_value(l)
                        .into_iter()
                        .chain(element_freed(l))
                        .chain(held_in(whole(l), &|_| true, &|_| true))
                        .chain(held_inside(&handed_to(l, &defs).1));
                    gone.map(|(k, how)| (k, if how == LinkLoss::ElementFreed { how } else { LinkLoss::RackOutOfScope })).collect::<Vec<_>>()
                })
                .collect();
        }
        let racks = Racks { params: &program.rack_params, flow: &program.rack_flow, took: &program.take_kills, fresh: &program.fresh_links };
        let mut killed = match deletes(stmt, &program.deleting, &racks, modes, &is_link, &rack, &holds_rack) {
            // `take` moves the node out whole, racks and all, unless the
            // value it hands back is dropped on the spot.
            Some(Deletes::Named { victim, through }) => {
                let mut killed = named_delete(victim, through, at);
                let MirStmtKind::Call { func: f, .. } = &stmt.kind else { unreachable!() };
                if !f.moves_out() || take_dropped(stmt, &read) {
                    killed.extend(inner_of(victim));
                }
                killed
            }
            Some(Deletes::Every(node)) => with_inner(of_nodes(node.as_ref().map(std::slice::from_ref), LinkLoss::Revoked)),
            // A link survives only when its rack provably never moves in this
            // body: `world.snapshot()` crossing to a task leaves `world`'s
            // links alive. A rack that moves anywhere (`w2 = world`, out of an
            // `if`, through a call that returns it) may be what left.
            Some(Deletes::Left(nodes)) => of_nodes(nodes.as_deref(), LinkLoss::RackLeft)
                .into_iter()
                .filter(|&(l, _)| !known.stays_put(l))
                .collect(),
            Some(Deletes::Unnamed) => unnamed(at),
            Some(Deletes::Gave(given)) => with_inner(given.iter().flat_map(|&g| gave(g)).collect()),
            Some(Deletes::Took(victims)) => victims
                .iter()
                .flat_map(|&(v, frees)| named_delete(v, None, at).into_iter().chain(if frees { inner_of(v) } else { Vec::new() }))
                .collect(),
            None => Vec::new(),
        };
        killed.extend(by_closures);
        killed
    };

    // A holder built here dies with the first of its links a statement kills.
    let kills = |stmt: &MirStmt, at: (usize, usize)| -> Vec<(LocalId, LinkLoss)> {
        let mut killed = kills(stmt, at);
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

    // What `mutate x` hands a callee: `x`'s address.
    let ref_of: HashMap<LocalId, LocalId> = func
        .blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|s| match &s.kind {
            MirStmtKind::Assign { dst, rvalue: MirRValue::Ref(l) } => Some((*dst, *l)),
            _ => None,
        })
        .collect();
    // A link read out of a holder: `t.0`.
    let field_of: HashMap<LocalId, LocalId> = func
        .blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|s| match &s.kind {
            MirStmtKind::Assign { dst, rvalue: MirRValue::Field { base: MirOperand::Local(h), .. } } if is_link(*dst) && parts.contains_key(h) => {
                Some((*dst, *h))
            }
            _ => None,
        })
        .collect();

    // The links the closures a call is handed may kill when run: what they
    // delete, empty, or free by writing over a variable they captured (a
    // rack replaced, `rack = Rack.new()`), and the holders built from those
    // links (#3102).
    let handed_kills = |at: (usize, usize), stmt: &MirStmt| -> Vec<(LocalId, LinkLoss)> {
        let handed = closures_run(stmt);
        if handed.is_empty() {
            return Vec::new();
        }
        let mut killed = closures_kill(stmt, at);
        for &c in &handed {
            killed.extend(closure_emptied(at, c));
        }
        let captured: HashSet<LocalId> = handed
            .iter()
            .filter_map(|c| frame.closure_fn.get(c))
            .flat_map(|(_, caps)| caps.iter().map(|x| known.root(x.local_id)))
            .collect();
        for (d, old) in overwritten.at.get(&at).into_iter().flatten() {
            if captured.contains(&known.root(*d)) {
                killed.extend(freed_old(*d, old));
            }
        }
        for (&h, ps) in &parts {
            if let Some(&(_, how)) = killed.iter().find(|(l, _)| ps.contains(l)) {
                killed.push((h, how));
            }
        }
        killed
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
            // A callee handed a closure may run it while it holds the
            // other arguments: a link among them whose node the closure
            // may delete may be read after the delete (#3102).
            if let MirStmtKind::Call { args, .. } = &stmt.kind {
                let handed = handed_kills((bi, si), stmt);
                let how_of = |l: LocalId| handed.iter().find(|(k, _)| *k == l).map(|&(_, how)| how);
                for a in args.iter().filter_map(uses::operand_local) {
                    // `mutate a` hands the callee `a`'s address; `t.0` a
                    // link read out of the holder `t`.
                    let a = ref_of.get(&a).copied().unwrap_or(a);
                    let a = field_of.get(&a).copied().unwrap_or(a);
                    if state.contains_key(&a) {
                        continue;
                    }
                    let Some(how) = how_of(a) else { continue };
                    // A holder built on the spot has no name; its link does.
                    let shown = match frame.name_of(a) {
                        Some(_) => a,
                        None => parts.get(&a).and_then(|ps| ps.iter().copied().find(|&p| how_of(p).is_some())).unwrap_or(a),
                    };
                    report(shown, stmt.span, Death { at: stmt.span, maybe: true, how, through: Some(Through::Handed) }, None);
                }
            }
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
            let mut killed = kills(stmt, (bi, si));
            for (d, old) in overwritten.at.get(&(bi, si)).into_iter().flatten() {
                killed.extend(freed_old(*d, old));
                // What was moved into it while it held the old value
                // (`w.push(back)` then `w = Vec.new()`), unless, being a
                // container, a rack may have left it by a route not followed.
                // A move that may run before it without surely doing so
                // (an earlier pass of the loop both sit in) may have filled
                // it.
                let root = known.root(*d);
                if !is_container(root) || known.stays_whole(root) {
                    let here = (bi, si);
                    let may_take = |p: (usize, usize)| !comes_before(here, p);
                    let maybe = held_in(whole(*d), &|p| held_then(p, *d, old) && reaches(p, here), &may_take);
                    killed.extend(maybe.into_iter().map(|(l, how)| (l, if how == LinkLoss::RackFreed { LinkLoss::ElementFreed } else { how })));
                    killed.extend(held_in(whole(*d), &|p| held_then(p, *d, old) && comes_before(p, here), &may_take));
                }
            }
            if let MirStmtKind::ReleaseSlot { addr, offset, ty } = &stmt.kind {
                killed.extend(slot_freed((bi, si), *addr, *offset, ty));
            }
            for closure in closures_run(stmt) {
                killed.extend(closure_emptied((bi, si), closure));
            }
            // A taken-out element nothing reads is released right here.
            if let MirStmtKind::Call { dst: Some(d), func: f, .. } = &stmt.kind {
                if f.moves_out() && !used.contains(d) {
                    killed.extend(element_freed(*d));
                }
            }
            let at = if killed.is_empty() { stmt.span } else { shown_at(stmt) };
            // A `[T]` of the node handed to the same call keeps its address
            // and length while the callee deletes the node under it:
            // `fill_kill(mutate a.v[..], deleting w)`.
            if let MirStmtKind::Call { args, .. } = &stmt.kind {
                for &(l, how) in &killed {
                    let views = views_of.get(&l).map_or(&[][..], Vec::as_slice);
                    if args.iter().filter_map(uses::operand_local).any(|a| views.contains(&a)) {
                        report(l, stmt.span, Death { at, maybe: false, how, through: None }, None);
                    }
                }
            }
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

    // A `delete` at `span` (a `take` hands the node back, so it isn't one):
    // where its rack sits (variable, offset), and the link it names.
    let racks = Racks { params: &program.rack_params, flow: &program.rack_flow, took: &program.take_kills, fresh: &program.fresh_links };
    // The link a delete or `take` at `span` names, and where it runs.
    let victim_at = |span: Span| -> Option<(LocalId, (usize, usize))> {
        func.blocks.iter().enumerate().flat_map(|(bi, b)| b.statements.iter().enumerate().map(move |(si, s)| ((bi, si), s))).filter(|(_, s)| s.span == span).find_map(|(at, s)| {
            match deletes(s, &program.deleting, &racks, modes, &is_link, &rack, &holds_rack) {
                Some(Deletes::Named { victim, .. }) => Some((victim, at)),
                _ => None,
            }
        })
    };
    let named_delete_at = |span: Span| -> Option<((LocalId, u32), LocalId)> {
        func.blocks.iter().flat_map(|b| &b.statements).filter(|s| s.span == span).find_map(|s| {
            let Some(Deletes::Named { victim, .. }) = deletes(s, &program.deleting, &racks, modes, &is_link, &rack, &holds_rack) else {
                return None;
            };
            let MirStmtKind::Call { func: f, args, .. } = &s.kind else { return None };
            if f.moves_out() {
                return None;
            }
            let at = frame.place(args.first().and_then(uses::operand_local)?);
            (!at.dynamic).then(|| ((known.root(at.root), at.off), victim))
        })
    };
    // The variable the source wrote for `l`: the nearest named local it copies.
    let written_name = |mut l: LocalId| -> Option<String> {
        for _ in 0..16 {
            if let Some(n) = frame.name_of(l) {
                return Some(n);
            }
            l = *frame.copied_from.get(&l)?;
        }
        None
    };
    // A second delete into the rack the first surely deleted from: the link
    // it names was revoked as a possible second name for the first's node.
    // After a delete on only some paths, `delete_all` would delete both on
    // every path, so it isn't the fix.
    let both = |l: LocalId, used: Span, d: Death| -> Option<RevokedBy> {
        if d.how != LinkLoss::Revoked || d.through.is_some() || d.maybe {
            return None;
        }
        // The deleted link, or the one read, was written over before the
        // delete; the delete reads as unnamed then.
        if let Some((victim, at)) = victim_at(d.at) {
            let rewritten = known.rewritten_at(at);
            let pick = [(victim, true), (l, false)].into_iter().find_map(|(x, deleted)| Some((x, rewritten.get(&x)?, deleted)));
            if let Some((x, &(at, closure), deleted)) = pick {
                return Some(RevokedBy::Rewritten { link: written_name(x)?, at, closure, deleted });
            }
        }
        let (rack_a, first) = named_delete_at(d.at)?;
        let (rack_b, second) = named_delete_at(used)?;
        if rack_a != rack_b || known.root(first) == known.root(second) || known.root(second) != known.root(l) {
            return None;
        }
        Some(RevokedBy::SecondDelete { first: written_name(first)? })
    };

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
                Some(Through::Handed) => (name.clone(), Some(LinkReader::Callee { name })),
            };
            let why = if reader.is_none() { both(l, used, d) } else { None };
            found.push(Finding::LinkDeleted { name, used, deleted_at: d.at, maybe: d.maybe, how: d.how, reader, why });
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

/// The locals some statement or terminator of `func` reads.
fn read_locals(func: &crate::MirFunction) -> HashSet<LocalId> {
    func.blocks
        .iter()
        .flat_map(|b| b.statements.iter().flat_map(uses::stmt_uses).chain(uses::terminator_uses(&b.terminator)))
        .collect()
}

/// Does a `take` hand its node to nobody? A result nothing reads is
/// dropped where it lands, racks and all (#3012).
fn take_dropped(stmt: &MirStmt, read: &HashSet<LocalId>) -> bool {
    match &stmt.kind {
        MirStmtKind::Call { dst, .. } => dst.is_none_or(|d| !read.contains(&d)),
        _ => false,
    }
}

/// What a statement deletes.
enum Deletes {
    /// The node a link names, deleted through the rack `through` when the
    /// call names one.
    Named { victim: LocalId, through: Option<LocalId> },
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
    /// The nodes of links handed by `take` to a function that deletes or
    /// takes them, and whether the racks in each go too.
    Took(Vec<(LocalId, bool)>),
}

/// What this program's functions do with a rack handed to them.
pub(super) struct Racks<'a> {
    /// Which parameters' declared types hold a rack.
    pub params: &'a HashMap<FuncId, Vec<bool>>,
    pub flow: &'a RackFlow,
    pub took: &'a TakeKills,
    pub fresh: &'a HashSet<FuncId>,
}

/// Per function, the `take` link parameters whose node it may delete or
/// take out, and whether the racks in that node may go with it: false when
/// the only way out is a `take` whose node the function can hand back.
pub type TakeKills = HashMap<FuncId, BTreeMap<usize, bool>>;

/// Which `take` link parameters each function deletes the node of, itself
/// or through a callee it hands the link to. The caller's copies of that
/// link die at the call (`kill(mutate r, a)` with `a2 = a` before).
pub(super) fn take_kills_of(frames: &[Frame], modes: &Modes, edges: &Edges) -> TakeKills {
    let mut out = TakeKills::new();
    loop {
        let mut grew = false;
        for frame in frames {
            let func = frame.func;
            let is_link = |l: LocalId| func.local_ty(l).is_some_and(|t| t.as_link().is_some());
            // The `take` link parameter `l` is a copy of.
            let param_of = |mut l: LocalId| {
                for _ in 0..16 {
                    if let Some(i) = func.params.iter().position(|p| p.id == l) {
                        return (func.param_modes.get(i) == Some(&ParamMode::Take) && is_link(l)).then_some(i);
                    }
                    l = *frame.copied_from.get(&l)?;
                }
                None
            };
            let hands_back = edges.holds_rack(&func.ret_ty);
            let read = read_locals(func);
            let mut found: Vec<(usize, bool)> = Vec::new();
            for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
                let MirStmtKind::Call { func: f, args, .. } = &stmt.kind else { continue };
                let arg = |i: usize| args.get(i).and_then(uses::operand_local);
                let victims: Vec<(LocalId, bool)> = match f.func_id().and_then(|id| out.get(&id)) {
                    Some(took) => took.iter().filter_map(|(&i, &frees)| Some((arg(i)?, frees))).collect(),
                    None if f.effects().shrinks => (0..args.len())
                        .filter_map(|i| arg(i).filter(|&l| is_link(l) && keeps_arg(modes, f, i)))
                        .take(1)
                        .map(|l| (l, !(f.moves_out() && hands_back) || take_dropped(stmt, &read)))
                        .collect(),
                    None => Vec::new(),
                };
                found.extend(victims.into_iter().filter_map(|(l, frees)| Some((param_of(l)?, frees))));
            }
            let had = out.entry(func.id).or_default();
            for (i, frees) in found {
                let was = had.get(&i).copied();
                if was != Some(true) && was != Some(frees) {
                    had.insert(i, frees || was == Some(true));
                    grew = true;
                }
            }
        }
        if !grew {
            return out;
        }
    }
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
    if let Some(took) = f.func_id().and_then(|id| racks.took.get(&id)) {
        let victims: Vec<(LocalId, bool)> = took.iter().filter_map(|(&i, &frees)| Some((arg(i).filter(|&l| is_link(l))?, frees))).collect();
        if !victims.is_empty() {
            return Some(Deletes::Took(victims));
        }
    }
    if !f.effects().shrinks {
        return None;
    }
    let (i, victim) = (0..args.len()).find_map(|i| arg(i).filter(|&l| is_link(l) && keeps_arg(modes, f, i)).map(|l| (i, l)))?;
    let through = arg(0).filter(|&r| i != 0 && rack(r).is_some());
    Some(Deletes::Named { victim, through })
}

/// What calling a closure deletes, as its caller sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kill {
    /// The nodes the captures at `named` offsets name, and the racks held
    /// in the bytes of a capture an element is taken out of and freed
    /// (`v.remove(0)` dropped in the body): capture offset, then the bytes
    /// within it.
    Captures { named: Vec<u32>, emptied: Vec<(u32, u32, u32)> },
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
    made_kills: &HashMap<FuncId, Kill>,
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
    let known = Links::of(frame, modes, edges, capture_writes, racks.flow, racks.fresh);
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
    let mut emptied = Vec::new();
    let mut unnamed = false;
    let def_of: HashMap<LocalId, &MirStmtKind> = func
        .blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|st| uses::stmt_def(st).map(|d| (d, &st.kind)))
        .collect();
    // The capture, and the bytes in it, that `l` points into: the capture
    // itself, a field of it, or an element of a container in it
    // (`outer[0]`, the whole capture then).
    let captured_at = |l: LocalId| -> Option<(u32, u32, u32)> {
        let mut l = l;
        let mut whole = false;
        for _ in 0..16 {
            let p = frame.place(l);
            if let Some(o) = capture_of(p.root) {
                return Some(match whole || p.dynamic {
                    true => (o, 0, u32::MAX),
                    false => (o, p.off, p.len),
                });
            }
            match def_of.get(&p.root) {
                Some(MirStmtKind::Call { func: f, args, .. }) if f.returns_a_view() => {
                    l = args.first().and_then(uses::operand_local)?;
                    whole = true;
                }
                _ => return None,
            }
        }
        None
    };
    for (at, stmt) in func.blocks.iter().enumerate().flat_map(|(bi, b)| b.statements.iter().enumerate().map(move |(si, s)| ((bi, si), s))) {
        // An element taken out of a captured container may free the racks
        // it held, which the caller sees as an element of its container
        // freed (#2713). Whether the body frees it, keeps it, or moves it
        // into another capture that frees it later isn't followed, so any
        // take counts. So does writing over a captured slot holding racks
        // (`v = Vec.new()`).
        match &stmt.kind {
            MirStmtKind::Call { dst: Some(d), func: f, args } if f.moves_out() && holds_rack(*d) => {
                if let Some(at) = args.first().and_then(uses::operand_local).and_then(captured_at) {
                    emptied.push(at);
                }
            }
            MirStmtKind::ReleaseSlot { addr, ty, .. } if !edges.rack_free(ty) => {
                if let Some(at) = captured_at(*addr) {
                    emptied.push((at.0, 0, u32::MAX));
                }
            }
            // So does dropping a captured container's elements (`v.clear()`,
            // `v.truncate(1)`), which frees the racks among them (#3032).
            MirStmtKind::Call { func: f, args, .. } if f.effects().drops_elements => {
                if let Some(at) = args.first().and_then(uses::operand_local).and_then(captured_at) {
                    emptied.push((at.0, 0, u32::MAX));
                }
            }
            // A closure it captured is counted where this one runs, as a
            // closure that may run with it (`spawn { plain() }`); the caller
            // reads one it can't name as deleting anything.
            MirStmtKind::ClosureCall { closure, .. } if capture_of(*closure).is_some() => {}
            // One made in this body deletes what its own body deletes, read
            // through the captures it was made with, and so does every
            // closure it may run in turn: one it captured, or one of the
            // closures a choice may be (#3075). A function value among them
            // that this body can't name, and didn't capture, may delete
            // anything.
            MirStmtKind::ClosureCall { closure, .. } => {
                let mut seen = HashSet::new();
                let mut work = vec![*closure];
                while let Some(c) = work.pop() {
                    if !seen.insert(c) || capture_of(c).is_some() {
                        continue;
                    }
                    if let Some(choices) = frame.fn_choices.get(&c) {
                        work.extend(choices.iter().copied());
                        continue;
                    }
                    let Some(&(body, captures)) = frame.closure_fn.get(&c) else { return Some(Kill::Every) };
                    work.extend(captures.iter().map(|k| k.local_id).filter(|&l| matches!(func.local_ty(l), Some(MirType::FuncPtr(_)))));
                    match made_kills.get(&body) {
                        None => {}
                        Some(Kill::Every) => return Some(Kill::Every),
                        Some(Kill::Unnamed) => unnamed = true,
                        Some(Kill::Captures { named, emptied: inner }) => {
                            for k in captures.iter().filter(|k| named.contains(&k.offset)) {
                                match capture_of(k.local_id) {
                                    Some(o) => offsets.push(o),
                                    None if known.origin_in(k.local_id, &known.rewritten_at(at)).is_some() => {}
                                    None => return Some(Kill::Every),
                                }
                            }
                            for &(o, off, len) in inner {
                                for k in captures.iter().filter(|k| k.offset == o) {
                                    if let Some((co, coff, clen)) = captured_at(k.local_id) {
                                        emptied.push(match clen == u32::MAX || len == u32::MAX {
                                            true => (co, 0, u32::MAX),
                                            false => (co, coff.saturating_add(off), len),
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        match deletes(stmt, deleting, racks, modes, &is_link, &rack, &holds_rack) {
            Some(Deletes::Every(_) | Deletes::Left(..) | Deletes::Gave(_)) => return Some(Kill::Every),
            Some(Deletes::Unnamed) => unnamed = true,
            Some(Deletes::Named { victim, .. }) => match capture_of(victim) {
                Some(o) => offsets.push(o),
                None if known.origin_in(victim, &known.rewritten_at(at)).is_some() => {}
                None => return Some(Kill::Every),
            },
            Some(Deletes::Took(victims)) => {
                for (victim, _) in victims {
                    match capture_of(victim) {
                        Some(o) => offsets.push(o),
                        None if known.origin_in(victim, &known.rewritten_at(at)).is_some() => {}
                        None => return Some(Kill::Every),
                    }
                }
            }
            None => {}
        }
    }
    // A closure that both forwards a rack and deletes a capture is rare;
    // reading it as deleting anything is the safe side.
    match (unnamed, offsets.is_empty() && emptied.is_empty()) {
        (false, true) => None,
        (false, false) => Some(Kill::Captures { named: offsets, emptied }),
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
        // An element access (`v[1]`, `rask_vec_get(v, 1)`) hands back a
        // view into the vector, so it can't move what the view points at.
        if f.returns_a_view() && f.viewed_argument() == Some(0) {
            return VecStep::Read;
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
