// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Who owns a value, edge by edge, and where it is released.
//!
//! A release pass has to answer three questions about every value the frame
//! makes: is it still ours here, is anything still going to read it, and which
//! name holds it. The answers differ by path. A value returned on one arm of a
//! `match` is the caller's on that arm and ours on the other; a vector copied
//! into a fused adapter's local after a loop is held by that local after the
//! loop and by the original name on a `return` inside it.
//!
//! So this tracks it forwards, per edge:
//!
//! - each name is bound to the values it might hold (`Bind`), or to something
//!   that isn't tracked;
//! - each value is owned or not on the path that got here;
//! - where paths meet and one name holds a different value on each, the name
//!   holds a new value from there on, and each incoming one is taken over by it
//!   on its own edge. That is a phi of two values, or `x = a` on one arm and
//!   `x = b` on the other, and a loop rebuilding a value from itself
//!   (`left = Expr.Add(left: left, …)`) is the same shape at its header.
//!
//! A value is released where it is owned and none of the names that might hold
//! it is live any more, under a name that certainly holds it there. Where no
//! name does, nothing is released: that is a leak, never a double free. A value
//! ours on some paths into a join and not on others, and still needed past it,
//! gets a drop flag there (`Guards`), and its releases run under the flag.
//!
//! The pass supplies the facts — which statement makes a value, copies a name,
//! reads into one, hands one over — because what counts as each is particular
//! to what the pass releases. Liveness is computed here from the pass's reads
//! and writes, because one of the questions only this analysis can answer
//! feeds back into it: whether a store into a slot that already holds a value
//! is the next field of that value or a new value written over it (`Fill`).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::rc::Rc;

use imbl::shared_ptr::RcK;

/// An ordered map whose copies share every node neither side has changed.
/// The solver keeps a state per block and copies it at each block, and a long
/// function has hundreds of names in it; copying those maps outright was most
/// of `rask compile`'s time on a 1,250-block `main` (#2733).
type Shared<K, V> = imbl::GenericOrdMap<K, V, RcK>;

use crate::analysis::cfg;
use crate::analysis::dominators::DominatorTree;
use crate::{
    BlockId, LocalId, MirBlock, MirFunction, MirOperand, MirStmt, MirStmtKind, MirTerminator,
    MirTerminatorKind,
};

/// A value: where it was made, and the name it was made under. A join's value
/// has `at == u32::MAX`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Value {
    block: u32,
    at: u32,
    name: LocalId,
}

impl Value {
    /// The name it was made under; a join's value wasn't made by one statement.
    fn made(self) -> Option<LocalId> {
        (self.at != u32::MAX).then_some(self.name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Bind {
    /// The name holds the value itself, and releasing under it releases it.
    Own(Value),
    /// The name holds part of the value: a payload read out of it, or a
    /// container handle out of one of its fields. Handing a part on hands the
    /// value on; releasing has to name the whole.
    Part(Value),
    /// The name reaches into storage the value owns, like an element read out
    /// of a vector it holds. It keeps the value needed, and handing it on
    /// doesn't give the value away.
    View(Value),
    /// Something this analysis doesn't track.
    Other,
}

impl Bind {
    fn value(self) -> Option<Value> {
        match self {
            Bind::Own(v) | Bind::Part(v) | Bind::View(v) => Some(v),
            Bind::Other => None,
        }
    }
}

/// What one statement does to the names the pass tracks, in order.
#[derive(Clone, Debug)]
pub enum Event {
    /// The name now holds a value made here, which is ours.
    Make(LocalId),
    /// `dst = src`: both name the same value.
    Alias { dst: LocalId, src: LocalId },
    /// `dst` is part of whatever `base` holds.
    Part { dst: LocalId, base: LocalId },
    /// `dst` reaches into whatever `base` holds. Several in one statement add
    /// up: a closure capturing two values reaches into both.
    View { dst: LocalId, base: LocalId },
    /// `dst` also reaches into whatever `base` holds, on top of what it
    /// reached already: a scratch slot filled field by field.
    ViewAlso { dst: LocalId, base: LocalId },
    /// `base` was stored into `dst`'s slot. When nothing `base` holds is
    /// ours, nothing `dst` holds is from here on: an option built around an
    /// element read where it sits is the element, not a value of its own.
    /// What `base` owned it hands over, which is the store's own event.
    StoredViews { dst: LocalId, base: LocalId },
    /// `base` was stored into `dst`, a wrapper that only lends it: `dst`
    /// owns nothing from here on and reaches into what `base` holds, which
    /// stays where it was.
    Lends { dst: LocalId, base: LocalId },
    /// `base`, a part of a variable, was stored as `dst`'s payload: `dst`
    /// is that part, wrapped. It owns nothing of its own from here on, and
    /// handing it on hands on the part.
    WrapsPart { dst: LocalId, base: LocalId },
    /// `dst` holds a new value, ours exactly when what every one of `srcs`
    /// held was ours here, and each is handed over either way. A call that
    /// gives back one of the containers it took, or one it built in their
    /// place: the caller owns what comes back if it owned everything that
    /// might. It may not be the same container as any of them, so it can't be
    /// an `Alias`.
    Remake { dst: LocalId, srcs: Vec<LocalId> },
    /// The name now holds something untracked.
    Other(LocalId),
    /// Whatever the name holds leaves the frame here, on this path.
    HandOver(LocalId),
    /// A whole-width store into the slot. The next field of the value already
    /// there, or a new value over one that lives on under another name; this
    /// analysis decides which.
    Fill(LocalId),
    /// Something may write into the slot in place: a call given its address.
    /// The slot is where the value is from here on; other names that copied it
    /// hold stale bytes.
    WriteThrough(LocalId),
    /// A field of the value in the slot is released and replaced in place.
    /// When the name holds a part read out of a struct the frame owns, the
    /// part stops sharing that struct's bytes here: it takes its field out
    /// of the struct, as a hand-over would, and holds a value of its own.
    Rewrite(LocalId),
    /// The name's scope ends here. When it holds a struct whose only names
    /// still read are fields read out of it, the struct ends now: those
    /// fields leave it as values of their own, and the rest is released.
    Leaves(LocalId),
}

/// Where a `Facts::moved_parts` name was read from: the struct's root name,
/// the field's offset in it, and whether the name holds bytes of its own (a
/// copy, or a field loaded out) rather than the address of the field in the
/// struct, which dies with the struct.
pub type PartSlot = (LocalId, u32, bool);

#[derive(Default)]
pub struct MovedParts {
    /// Every name that holds a field read out of a struct, tuple or enum.
    pub slots: BTreeMap<LocalId, PartSlot>,
    /// Every field (struct root and offset) a name may hold on some path,
    /// through options that wrap it and joins (`part_or_own`). In `slots` a
    /// payload is a part of its option, and a join of two different fields
    /// is no part at all.
    pub may_hold: BTreeMap<LocalId, Vec<(LocalId, u32)>>,
    /// Names whose value reaches a join that may hold two different fields.
    pub into_two_fields: BTreeSet<LocalId>,
}

impl Event {
    /// The name the event is about.
    fn name(&self) -> LocalId {
        match self {
            Event::Make(n)
            | Event::Other(n)
            | Event::HandOver(n)
            | Event::Fill(n)
            | Event::WriteThrough(n)
            | Event::Rewrite(n)
            | Event::Leaves(n) => *n,
            Event::Alias { dst, .. }
            | Event::Remake { dst, .. }
            | Event::Part { dst, .. }
            | Event::View { dst, .. }
            | Event::ViewAlso { dst, .. }
            | Event::StoredViews { dst, .. }
            | Event::Lends { dst, .. }
            | Event::WrapsPart { dst, .. } => *dst,
        }
    }
}

/// The pass's facts about one function, indexed `[block][statement]` in
/// `func.blocks` order.
pub struct Facts {
    /// Names liveness is computed for. Every name an event mentions.
    pub names: BTreeSet<LocalId>,
    pub events: Vec<Vec<Vec<Event>>>,
    pub terminator_events: Vec<Vec<Event>>,
    /// Names each statement reads. Not a phi's operands (those are read on
    /// their edge) and not the slot of a `Fill`.
    pub reads: Vec<Vec<Vec<LocalId>>>,
    /// Names each statement writes over. Not the slot of a `Fill`.
    pub kills: Vec<Vec<Vec<LocalId>>>,
    pub terminator_reads: Vec<Vec<LocalId>>,
    /// Names holding something that isn't ours on entry: the parameters.
    pub foreign: Vec<LocalId>,
    /// Parameters that are ours on entry, because the caller gave them up.
    pub owned: Vec<LocalId>,
    /// Owned names that are the caller's slot (a held `mutate` parameter).
    /// What one holds is the caller's to release if a panic unwinds past
    /// this frame, so the frame's unwind record never takes it.
    pub caller_slots: Vec<LocalId>,
    /// Names holding a container or `Heap` block read out of a field of a
    /// struct, where nothing else holds that struct's bytes. Handed on while
    /// the struct is the frame's, such a name takes the field with it and
    /// leaves the rest of the struct ours: the pass empties the field's slot
    /// at the hand-over (`Plan::moved_out`), and the struct is released
    /// where it normally would be, minus that field. Each name maps to the
    /// slot it was read from, so two names read out of one field are known
    /// to be the same value.
    pub moved_parts: MovedParts,
    /// Slots a closure or an `ensure` hook holds by reference. The body can
    /// write through one (a new value, or a part moved out and its bytes
    /// emptied), so a value one of them holds is released under it: under
    /// another name holding the same bytes, the release would free what the
    /// slot held before the body ran.
    pub by_reference: BTreeSet<LocalId>,
}

/// A release to insert, under `name`. `made` is the name the value was made
/// under, so a pass that has to act on what the value was built from (a
/// closure's captures) finds the statement that built it. `None` for a value
/// that is one of several, after a join. `guard` is the plan's flag the
/// release runs under (`Guards::wrap`), for a value that is ours only on
/// some of the paths here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Release {
    /// Before statement `at` of block `block` (an index into the original
    /// statements and blocks).
    At { block: usize, at: usize, name: LocalId, made: Option<LocalId>, guard: Option<usize> },
    /// On the edge between two blocks: the value is still needed on the way
    /// out of `from`, because another successor reads it, and not by `to`.
    OnEdge { from: BlockId, to: BlockId, name: LocalId, made: Option<LocalId>, guard: Option<usize> },
}

impl Release {
    pub fn guard(&self) -> Option<usize> {
        match self {
            Release::At { guard, .. } | Release::OnEdge { guard, .. } => *guard,
        }
    }
}

/// A drop flag: set on each way into `block`, from the predecessor's side.
#[derive(Clone, Debug)]
pub struct Guard {
    pub block: BlockId,
    pub ins: Vec<(BlockId, FlagIn)>,
}

/// What a flag is set to on the way in from one predecessor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlagIn {
    Yes,
    No,
    /// Whatever another of the plan's flags is.
    Same(usize),
}

/// The flags a plan's releases and arms name, numbered as they name them.
#[derive(Default)]
struct FlagIndex {
    index: BTreeMap<GuardKey, usize>,
    keys: Vec<GuardKey>,
}

impl FlagIndex {
    fn of(&mut self, key: Option<GuardKey>) -> Option<usize> {
        let key = key?;
        let next = self.keys.len();
        Some(*self.index.entry(key).or_insert_with(|| {
            self.keys.push(key);
            next
        }))
    }

    /// Every numbered flag's settings, numbering the flags they copy as it
    /// goes.
    fn guards(mut self, func: &MirFunction, defs: &GuardDefs) -> Vec<Guard> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.keys.len() {
            let key = self.keys[i];
            let ins = defs
                .get(&key)
                .map(|srcs| {
                    srcs.iter()
                        .map(|(p, src)| {
                            let flag = match src {
                                FlagSrc::Yes => FlagIn::Yes,
                                FlagSrc::No => FlagIn::No,
                                FlagSrc::Same(g) => FlagIn::Same(self.of(Some(*g)).unwrap()),
                            };
                            (func.blocks[*p].id, flag)
                        })
                        .collect()
                })
                .unwrap_or_default();
            out.push(Guard { block: func.blocks[key.block as usize].id, ins });
            i += 1;
        }
        out
    }
}

/// A drop flag: the join where a value became ours on some paths in and not
/// on others, and the value. One per join and value, so solving again names
/// the same flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct GuardKey {
    block: u32,
    value: Value,
}

/// What a flag is set to on the way in from one predecessor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum FlagSrc {
    /// The value is ours on this path.
    Yes,
    /// It isn't: never made on this path, handed on, or something else's.
    No,
    /// Ours exactly when this other flag says so.
    Same(GuardKey),
}

/// Each flag a join set up, and what it is on the way in from each
/// predecessor, by block index.
type GuardDefs = BTreeMap<GuardKey, Vec<(usize, FlagSrc)>>;

#[derive(Clone, Debug, Default, PartialEq)]
struct State {
    /// Each name's set is shared too, so a copy that changes one name's set
    /// doesn't copy the others'.
    bind: Binds,
    own: Shared<Value, bool>,
    /// Owned values that are ours only where a runtime flag says so.
    guard: Shared<Value, GuardKey>,
}

impl State {
    fn binds(&self, name: LocalId) -> BTreeSet<Bind> {
        (*self.shared_binds(name)).clone()
    }

    /// `binds`, without copying the set.
    fn shared_binds(&self, name: LocalId) -> Rc<BTreeSet<Bind>> {
        self.bind.get(&name).cloned().unwrap_or_else(|| Rc::new(BTreeSet::from([Bind::Other])))
    }

    fn owned(&self, v: Value) -> bool {
        self.own.get(&v).copied().unwrap_or(false)
    }

    /// Some name in `live` might hold `v`.
    fn needed(&self, v: Value, live: &BTreeSet<LocalId>) -> bool {
        live.iter().any(|n| self.mentions(*n, v))
    }

    fn mentions(&self, name: LocalId, v: Value) -> bool {
        self.bind.get(&name).is_some_and(|s| s.iter().any(|b| b.value() == Some(v)))
    }

    /// Names that certainly hold `v` itself. What else a holder views
    /// (`ViewAlso`) doesn't change what it holds: a box lent a struct holds
    /// the box, and its drop is the box's. A view of `v` itself does: on that
    /// path the name's bytes are stale (`written_through`).
    fn holders(&self, v: Value) -> Vec<LocalId> {
        self.bind.mentioning(v).filter(|n| self.holds(*n) == Some(v)).collect()
    }

    /// `holders` of every value at once, in one pass over the names.
    fn held(&self) -> BTreeMap<Value, Vec<LocalId>> {
        let mut out: BTreeMap<Value, Vec<LocalId>> = BTreeMap::new();
        for (n, set) in self.bind.iter() {
            if let Some(v) = held_by(set) {
                out.entry(v).or_default().push(*n);
            }
        }
        out
    }

    /// The value `name` certainly holds: `name` is one of its `holders`.
    fn holds(&self, name: LocalId) -> Option<Value> {
        self.bind.get(&name).and_then(|s| held_by(s))
    }
}

/// Each name's binds, with the names that mention each value kept beside
/// them, so finding a value's holders doesn't scan every name. Equality is
/// the binds': the index is a function of them.
#[derive(Clone, Debug, Default)]
struct Binds {
    by_name: Shared<LocalId, Rc<BTreeSet<Bind>>>,
    mentions: Shared<Value, Rc<BTreeSet<LocalId>>>,
}

impl PartialEq for Binds {
    fn eq(&self, other: &Self) -> bool {
        self.by_name == other.by_name
    }
}

impl Binds {
    fn get(&self, name: &LocalId) -> Option<&Rc<BTreeSet<Bind>>> {
        self.by_name.get(name)
    }

    fn contains_key(&self, name: &LocalId) -> bool {
        self.by_name.contains_key(name)
    }

    fn iter(&self) -> impl Iterator<Item = (&LocalId, &Rc<BTreeSet<Bind>>)> {
        self.by_name.iter()
    }

    fn values(&self) -> impl Iterator<Item = &Rc<BTreeSet<Bind>>> {
        self.by_name.values()
    }

    fn map(&self) -> &Shared<LocalId, Rc<BTreeSet<Bind>>> {
        &self.by_name
    }

    /// Names whose binds mention `v` in any way.
    fn mentioning(&self, v: Value) -> impl Iterator<Item = LocalId> + '_ {
        self.mentions.get(&v).into_iter().flat_map(|s| s.iter().copied())
    }

    fn insert(&mut self, name: LocalId, set: Rc<BTreeSet<Bind>>) {
        let old = self.by_name.insert(name, set.clone());
        if old.as_ref().is_some_and(|o| Rc::ptr_eq(o, &set)) {
            return;
        }
        for v in old.iter().flat_map(|o| o.iter()).filter_map(|b| b.value()) {
            if let Some(names) = self.mentions.get_mut(&v) {
                Rc::make_mut(names).remove(&name);
                if names.is_empty() {
                    self.mentions.remove(&v);
                }
            }
        }
        for v in set.iter().filter_map(|b| b.value()) {
            Rc::make_mut(self.mentions.entry(v).or_default()).insert(name);
        }
    }

    /// Edit `name`'s binds in place; an unbound name starts from none.
    fn update(&mut self, name: LocalId, f: impl FnOnce(&mut BTreeSet<Bind>)) {
        let mut set = self.by_name.get(&name).map(|s| (**s).clone()).unwrap_or_default();
        f(&mut set);
        self.insert(name, Rc::new(set));
    }
}

/// The value a name bound to `set` certainly holds: exactly one value of its
/// own, and no view of that same value.
fn held_by(set: &BTreeSet<Bind>) -> Option<Value> {
    let mut not_views = set.iter().filter(|b| !matches!(b, Bind::View(_)));
    match (not_views.next(), not_views.next()) {
        (Some(Bind::Own(v)), None) if !set.contains(&Bind::View(*v)) => Some(*v),
        _ => None,
    }
}

/// Per block, per name: live before each statement, then before the
/// terminator, then on the way out. `[block][position]`.
struct Live {
    at: Vec<Vec<BTreeSet<LocalId>>>,
    out: Vec<BTreeSet<LocalId>>,
}

struct Shape {
    preds: Vec<Vec<usize>>,
    succs: Vec<Vec<usize>>,
    rpo: Vec<usize>,
    /// `(dst, [(pred index, operand local)])` per block.
    phis: Vec<Vec<(LocalId, Vec<(usize, Option<LocalId>)>)>>,
    /// Phi operands each block hands its successors on the way out.
    phi_out: Vec<BTreeSet<LocalId>>,
}

fn shape(func: &MirFunction, names: &BTreeSet<LocalId>) -> Shape {
    let index_of: std::collections::HashMap<BlockId, usize> =
        func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    let n = func.blocks.len();
    let mut succs = vec![Vec::new(); n];
    let mut preds = vec![Vec::new(); n];
    let mut edge = |from: usize, to: BlockId| {
        if let Some(&si) = index_of.get(&to) {
            if !succs[from].contains(&si) {
                succs[from].push(si);
                preds[si].push(from);
            }
        }
    };
    for (bi, b) in func.blocks.iter().enumerate() {
        match &b.terminator.kind {
            MirTerminatorKind::CleanupReturn { cleanup_chain, .. } if !cleanup_chain.is_empty() => {
                edge(bi, cleanup_chain[0]);
            }
            _ => {
                for s in cfg::successors(&b.terminator) {
                    edge(bi, s);
                }
            }
        }
    }
    // A cleanup return runs its `ensure` bodies one after another: into the
    // first, and from the end of each (its `Unreachable`) into the next. As
    // alternatives, every body was a path of its own, so each released what
    // the bodies read and the next one read it freed. The last body's end is
    // where the function leaves (`exit_points`).
    for b in &func.blocks {
        let MirTerminatorKind::CleanupReturn { cleanup_chain, .. } = &b.terminator.kind else {
            continue;
        };
        for pair in cleanup_chain.windows(2) {
            for end in ensure_body_ends(func, &index_of, pair[0]) {
                edge(end, pair[1]);
            }
        }
    }
    let dom = DominatorTree::build(func);
    let mut rpo: Vec<usize> =
        dom.rpo_order().iter().filter_map(|b| index_of.get(b).copied()).collect();
    for bi in 0..n {
        if !rpo.contains(&bi) {
            rpo.push(bi);
        }
    }
    let mut phis = vec![Vec::new(); n];
    let mut phi_out = vec![BTreeSet::new(); n];
    for (bi, b) in func.blocks.iter().enumerate() {
        for st in &b.statements {
            let MirStmtKind::Phi { dst, args } = &st.kind else { continue };
            let mut ops = Vec::new();
            for (from, op) in args {
                let Some(&pi) = index_of.get(from) else { continue };
                let local = match op {
                    MirOperand::Local(l) => Some(*l),
                    _ => None,
                };
                if let Some(l) = local.filter(|l| names.contains(l)) {
                    phi_out[pi].insert(l);
                }
                ops.push((pi, local));
            }
            phis[bi].push((*dst, ops));
        }
    }
    Shape { preds, succs, rpo, phis, phi_out }
}

fn is_phi(func: &MirFunction, bi: usize, si: usize) -> bool {
    matches!(func.blocks[bi].statements[si].kind, MirStmtKind::Phi { .. })
}

/// The blocks where the `ensure` body starting at `head` ends: those its
/// sub-CFG reaches that end in `Unreachable`, which codegen turns into a jump
/// to the next body or the function's return.
fn ensure_body_ends(
    func: &MirFunction,
    index_of: &std::collections::HashMap<BlockId, usize>,
    head: BlockId,
) -> Vec<usize> {
    ensure_body(func, index_of, head).1
}

/// Where the last `ensure` body a cleanup return runs ends: there the function
/// leaves.
pub(crate) fn chain_exits(func: &MirFunction) -> std::collections::HashSet<BlockId> {
    let index_of: std::collections::HashMap<BlockId, usize> =
        func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    func.blocks
        .iter()
        .filter_map(|b| match &b.terminator.kind {
            MirTerminatorKind::CleanupReturn { cleanup_chain, .. } => cleanup_chain.last().copied(),
            _ => None,
        })
        .flat_map(|head| ensure_body_ends(func, &index_of, head))
        .map(|bi| func.blocks[bi].id)
        .collect()
}

/// The blocks of the `ensure` body starting at `head`, and the ones it ends in.
fn ensure_body(
    func: &MirFunction,
    index_of: &std::collections::HashMap<BlockId, usize>,
    head: BlockId,
) -> (BTreeSet<usize>, Vec<usize>) {
    let mut ends = Vec::new();
    let mut seen = BTreeSet::new();
    let mut stack = vec![head];
    while let Some(id) = stack.pop() {
        let Some(&bi) = index_of.get(&id) else { continue };
        if !seen.insert(bi) {
            continue;
        }
        let term = &func.blocks[bi].terminator;
        match term.kind {
            MirTerminatorKind::Unreachable => ends.push(bi),
            MirTerminatorKind::CleanupReturn { .. } | MirTerminatorKind::Return { .. } => {}
            _ => stack.extend(cfg::successors(term)),
        }
    }
    (seen, ends)
}

/// Where the function leaves, and which of the values still ours are released
/// there.
///
/// A return releases everything. A cleanup return releases what its `ensure`
/// bodies don't read. The end of each body (its `Unreachable`) releases what
/// the body made, and each value from before the cleanup return that this
/// body is the last in the chain to read.
///
/// Released at the cleanup return, a value the bodies read was freed before
/// they read it. Carried to the end of the chain, it was lost where that end
/// is shared with an earlier cleanup return's chain, from before the value
/// existed: there the value is only ours on some paths, and nothing is
/// released. A body end can't release whatever is still ours there: the
/// dataflow doesn't see the releases placed at an earlier body's end, so a
/// value one body made and released still reads as ours at the next end.
fn exit_points(func: &MirFunction, live: &Live) -> Vec<(usize, Exit)> {
    let index_of: std::collections::HashMap<BlockId, usize> =
        func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    let mut out = Vec::new();
    type Heads = BTreeSet<(usize, Vec<usize>)>;
    let mut at_end: std::collections::BTreeMap<usize, (BTreeSet<LocalId>, BTreeSet<usize>, Heads)> = Default::default();
    for (bi, b) in func.blocks.iter().enumerate() {
        match &b.terminator.kind {
            MirTerminatorKind::Return { .. } => out.push((bi, Exit::All)),
            MirTerminatorKind::CleanupReturn { cleanup_chain, .. } if cleanup_chain.is_empty() => {
                out.push((bi, Exit::All));
            }
            MirTerminatorKind::CleanupReturn { cleanup_chain, .. } => {
                out.push((bi, Exit::Except(live.out[bi].clone())));
                for (k, &head) in cleanup_chain.iter().enumerate() {
                    let (blocks, ends) = ensure_body(func, &index_of, head);
                    let later: Vec<usize> =
                        cleanup_chain[k + 1..].iter().filter_map(|h| index_of.get(h).copied()).collect();
                    // Live into a body means read there or in a later one, so
                    // the last body a name is live into is the last that reads it.
                    let last_read: Vec<LocalId> = live.out[bi]
                        .iter()
                        .copied()
                        .filter(|name| {
                            let reads = |h: &BlockId| {
                                index_of.get(h).is_some_and(|&hi| live.at[hi].first().is_some_and(|l| l.contains(name)))
                            };
                            cleanup_chain.iter().rev().find(|h| reads(h)) == Some(&head)
                        })
                        .collect();
                    for end in ends {
                        let entry = at_end.entry(end).or_default();
                        entry.0.extend(last_read.iter().copied());
                        entry.1.extend(blocks.iter().copied());
                        if let Some(&hi) = index_of.get(&head) {
                            entry.2.insert((hi, later.clone()));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out.extend(at_end.into_iter().map(|(bi, (read, made_in, heads))| (bi, Exit::BodyEnd { read, made_in, heads })));
    out
}

/// Which values an exit point releases.
enum Exit {
    All,
    /// Those held under none of these names.
    Except(BTreeSet<LocalId>),
    /// Those held under one of `read`, and those made in one of `made_in`
    /// that no later body reads.
    /// And a value the body took in that nothing after it reads, whatever it
    /// holds it under by now: a body that writes a new value over the one it
    /// read leaves the old one held by no name that was live into the chain.
    /// `heads` is each chain this end belongs to, as the body's block and the
    /// bodies that run after it.
    BodyEnd { read: BTreeSet<LocalId>, made_in: BTreeSet<usize>, heads: BTreeSet<(usize, Vec<usize>)> },
}

/// What the `ensure` hooks still registered hold by reference where a path
/// ends in `Unreachable` without reaching the hook's pop: a `panic()`, or the
/// end of any path the program doesn't come back from.
///
/// A hook runs on a panic anywhere between its registration and its pop, and
/// the pop reads what the hook holds (`EnsureHookPop`), which keeps the value
/// owned on every path that gets there. A path that panics never gets there, so
/// nothing kept the value, and it was released on the way into the branch with
/// the panic in it, before the hook ran and wrote over it (#1895).
///
/// Paths a cleanup chain runs aren't followed: the chain's own pops are the
/// reads there, and a body's end is a jump, not a path that ends.
fn hooks_pending_at_ends(func: &MirFunction) -> Vec<Vec<LocalId>> {
    use std::collections::HashMap;
    let n = func.blocks.len();
    let mut out: Vec<Vec<LocalId>> = vec![Vec::new(); n];
    if !func.blocks.iter().flat_map(|b| &b.statements).any(|s| matches!(s.kind, MirStmtKind::EnsureHookRegister { .. })) {
        return out;
    }
    let index_of: HashMap<BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    let cleanup_only = cfg::cleanup_only_blocks(func);
    // Per block, how many hooks hold each local at its start. The most any
    // way in says, capped so a loop can't count up for ever.
    let mut at_start: Vec<Option<BTreeMap<LocalId, u32>>> = vec![None; n];
    let Some(&entry) = index_of.get(&func.entry_block) else { return out };
    at_start[entry] = Some(BTreeMap::new());
    let mut work = vec![entry];
    while let Some(bi) = work.pop() {
        let Some(mut held) = at_start[bi].clone() else { continue };
        for st in &func.blocks[bi].statements {
            match &st.kind {
                MirStmtKind::EnsureHookRegister { captures, .. } => {
                    for c in captures.iter().filter(|c| c.by_ref) {
                        let k = held.entry(c.local_id).or_insert(0);
                        *k = (*k + 1).min(4);
                    }
                }
                MirStmtKind::EnsureHookPop { kept } => {
                    for l in kept {
                        if let Some(k) = held.get_mut(l) {
                            *k = k.saturating_sub(1);
                        }
                    }
                    held.retain(|_, k| *k > 0);
                }
                _ => {}
            }
        }
        let term = &func.blocks[bi].terminator;
        if matches!(term.kind, MirTerminatorKind::Unreachable) && !cleanup_only.contains(&func.blocks[bi].id) {
            out[bi] = held.keys().copied().collect();
        }
        if matches!(term.kind, MirTerminatorKind::CleanupReturn { .. }) {
            continue;
        }
        for succ in cfg::successors(term) {
            let Some(&si) = index_of.get(&succ) else { continue };
            let merged = match &at_start[si] {
                None => held.clone(),
                Some(prev) => {
                    let mut m = prev.clone();
                    for (l, k) in &held {
                        let e = m.entry(*l).or_insert(0);
                        *e = (*e).max(*k);
                    }
                    m
                }
            };
            if at_start[si].as_ref() != Some(&merged) {
                at_start[si] = Some(merged);
                work.push(si);
            }
        }
    }
    out
}

fn liveness(func: &MirFunction, facts: &Facts, sh: &Shape, updates: &HashSet<(usize, usize)>) -> Live {
    let n = func.blocks.len();
    let pending = hooks_pending_at_ends(func);
    let phi_dsts: Vec<BTreeSet<LocalId>> =
        sh.phis.iter().map(|ps| ps.iter().map(|(d, _)| *d).collect()).collect();

    // Walk one block backwards from what is live on the way out.
    let walk = |bi: usize, out: &BTreeSet<LocalId>| -> Vec<BTreeSet<LocalId>> {
        let len = func.blocks[bi].statements.len();
        let mut at = vec![BTreeSet::new(); len + 2];
        let mut live = out.clone();
        at[len + 1] = live.clone();
        for r in &facts.terminator_reads[bi] {
            live.insert(*r);
        }
        live.extend(pending[bi].iter().copied());
        at[len] = live.clone();
        for si in (0..len).rev() {
            if !is_phi(func, bi, si) {
                for k in &facts.kills[bi][si] {
                    live.remove(k);
                }
                for ev in &facts.events[bi][si] {
                    if let Event::Fill(slot) = ev {
                        if !updates.contains(&(bi, si)) {
                            live.remove(slot);
                        }
                    }
                }
                for r in &facts.reads[bi][si] {
                    live.insert(*r);
                }
                for ev in &facts.events[bi][si] {
                    if let Event::Fill(slot) = ev {
                        if updates.contains(&(bi, si)) {
                            live.insert(*slot);
                        }
                    }
                }
            }
            at[si] = live.clone();
        }
        at
    };

    let mut live_in: Vec<BTreeSet<LocalId>> = vec![BTreeSet::new(); n];
    let mut changed = true;
    let mut rounds = 0;
    while changed && rounds < 200 {
        changed = false;
        rounds += 1;
        for &bi in sh.rpo.iter().rev() {
            let mut out = sh.phi_out[bi].clone();
            for &s in &sh.succs[bi] {
                out.extend(live_in[s].iter().copied());
            }
            let at = walk(bi, &out);
            let mut inn = at[0].clone();
            for d in &phi_dsts[bi] {
                inn.remove(d);
            }
            if inn != live_in[bi] {
                live_in[bi] = inn;
                changed = true;
            }
        }
    }
    let mut at = Vec::with_capacity(n);
    let mut outs = Vec::with_capacity(n);
    for bi in 0..n {
        let mut out = sh.phi_out[bi].clone();
        for &s in &sh.succs[bi] {
            out.extend(live_in[s].iter().copied());
        }
        at.push(walk(bi, &out));
        outs.push(out);
    }
    Live { at, out: outs }
}

/// Apply one statement's events. `updates` collects the `Fill`s that turned
/// out to be the next field of the value already in the slot.
fn apply(
    st: &mut State,
    moved: &MovedParts,
    events: &[Event],
    bi: usize,
    si: usize,
    live_after: &BTreeSet<LocalId>,
    updates: &mut HashSet<(usize, usize)>,
) {
    let mut viewed: BTreeSet<LocalId> = BTreeSet::new();
    for ev in events {
        match ev {
            Event::Make(n) => make(st, *n, bi, si),
            Event::Alias { dst, src } => {
                let b = st.shared_binds(*src);
                st.bind.insert(*dst, b);
            }
            Event::Part { dst, base } => {
                let seen: BTreeSet<Bind> = st
                    .binds(*base)
                    .into_iter()
                    .map(|b| match b {
                        Bind::Own(v) | Bind::Part(v) => Bind::Part(v),
                        Bind::View(v) => Bind::View(v),
                        Bind::Other => Bind::Other,
                    })
                    .collect();
                st.bind.insert(*dst, Rc::new(seen));
            }
            Event::View { dst, base } => {
                let seen: BTreeSet<Bind> = st
                    .binds(*base)
                    .into_iter()
                    .map(|b| match b {
                        Bind::Own(v) | Bind::Part(v) | Bind::View(v) => Bind::View(v),
                        Bind::Other => Bind::Other,
                    })
                    .collect();
                if viewed.insert(*dst) {
                    st.bind.insert(*dst, Rc::new(seen));
                } else {
                    st.bind.update(*dst, |cur| {
                        cur.extend(seen);
                        if cur.len() > 1 {
                            cur.remove(&Bind::Other);
                        }
                    });
                }
            }
            Event::ViewAlso { dst, base } => {
                let seen: Vec<Bind> = st
                    .binds(*base)
                    .into_iter()
                    .filter_map(|b| b.value())
                    .map(Bind::View)
                    .collect();
                st.bind.update(*dst, |cur| cur.extend(seen));
            }
            Event::StoredViews { dst, base } => {
                let held = st.binds(*base);
                if !held.is_empty() && held.iter().all(|b| matches!(b, Bind::View(_) | Bind::Other)) {
                    for b in st.binds(*dst) {
                        if let Bind::Own(v) = b {
                            st.own.insert(v, false);
                        }
                    }
                    st.bind.insert(*dst, Rc::new(held));
                }
            }
            Event::Lends { dst, base } => {
                for b in st.binds(*dst) {
                    if let Bind::Own(v) = b {
                        st.own.insert(v, false);
                    }
                }
                let mut seen: BTreeSet<Bind> =
                    st.binds(*base).into_iter().filter_map(|b| b.value()).map(Bind::View).collect();
                if seen.is_empty() {
                    seen.insert(Bind::Other);
                }
                st.bind.insert(*dst, Rc::new(seen));
            }
            Event::WrapsPart { dst, base } => {
                for b in st.binds(*dst) {
                    if let Bind::Own(v) = b {
                        st.own.insert(v, false);
                    }
                }
                let seen: BTreeSet<Bind> = st
                    .binds(*base)
                    .into_iter()
                    .map(|b| match b {
                        Bind::Own(v) | Bind::Part(v) => Bind::Part(v),
                        Bind::View(v) => Bind::View(v),
                        Bind::Other => Bind::Other,
                    })
                    .collect();
                st.bind.insert(*dst, Rc::new(seen));
            }
            // A field joined with other values on its way into a join
            // (`frees.rs` pushes these): when the name holds the field on
            // some paths and a value of its own on others (`if k == 0 {
            // h.tags } else { make() }` wrapped in an option, then
            // unwrapped by `??`), taking the field here would take it on
            // every path, and handing the whole name on gave away all of
            // `h` with it: `h` was never released (#2639). Left as it is,
            // the name keeps holding the field where it sits on those paths
            // and its own value, under that value's flag, on the others;
            // handing it on later empties the field only where it holds it
            // (`part_or_own`). Only when that can: a name that may hold two
            // fields, now or in a join it reaches (`x ?? g.tags`), or a field
            // it doesn't track, is taken here as before.
            Event::Remake { dst, srcs } if srcs == std::slice::from_ref(dst) && part_or_own(st, moved, *dst).is_some() => {}
            Event::Remake { dst, srcs } => {
                let ours = !srcs.is_empty()
                    && srcs.iter().all(|src| {
                        let held = st.binds(*src);
                        !held.is_empty()
                            && held.iter().all(|b| matches!(b, Bind::Own(v) | Bind::Part(v) if st.owned(*v)))
                    });
                // What comes back is ours where everything that went in was:
                // under the one flag the inputs share, if any. Two different
                // flags would need both, which no single flag says.
                let flags: BTreeSet<GuardKey> = srcs
                    .iter()
                    .flat_map(|src| st.binds(*src))
                    .filter_map(|b| b.value().and_then(|v| st.guard.get(&v).copied()))
                    .collect();
                for src in srcs {
                    hand_over(st, moved, *src);
                }
                if ours && flags.len() <= 1 {
                    make(st, *dst, bi, si);
                    if let Some(g) = flags.into_iter().next() {
                        st.guard.insert(Value { block: bi as u32, at: si as u32, name: *dst }, g);
                    }
                } else {
                    st.bind.insert(*dst, Rc::new(BTreeSet::from([Bind::Other])));
                }
            }
            Event::Other(n) => {
                st.bind.insert(*n, Rc::new(BTreeSet::from([Bind::Other])));
            }
            Event::HandOver(n) => hand_over(st, moved, *n),
            Event::Fill(n) => {
                let held = st.binds(*n);
                let only = (held.len() == 1).then(|| *held.iter().next().unwrap());
                match only {
                    // Writing into something that isn't ours is a field of it.
                    Some(Bind::Other) if st.bind.contains_key(n) => {}
                    Some(Bind::Own(v))
                        if st.owned(v)
                            && !live_after.iter().any(|m| {
                                m != n && st.bind.get(m).is_some_and(|s| s.contains(&Bind::Own(v)))
                            }) =>
                    {
                        updates.insert((bi, si));
                        written_through(st, *n);
                    }
                    _ => make(st, *n, bi, si),
                }
            }
            Event::WriteThrough(n) => written_through(st, *n),
            Event::Rewrite(n) => {
                if field_taken_from(st, moved, *n).is_some() {
                    hand_over(st, moved, *n);
                    make(st, *n, bi, si);
                }
            }
            Event::Leaves(n) => {
                for (taken, alias) in fields_left(st, moved, *n, live_after) {
                    match alias {
                        None => {
                            hand_over(st, moved, taken);
                            make(st, taken, bi, si);
                        }
                        Some(first) => {
                            let b = st.shared_binds(first);
                            st.bind.insert(taken, b);
                        }
                    }
                }
            }
        }
    }
}

/// `n`'s slot was written in place, so it alone holds the value now. A copy
/// made earlier shares the value's storage for as long as it is read, which
/// keeps the value needed, but its own bytes may be out of date and it is
/// never what the value is released under: `swap_out(mutate bag)` replaced
/// the vector in the copy it was handed, and releasing the original freed the
/// old vector a second time.
fn written_through(st: &mut State, n: LocalId) {
    let mine: Vec<Value> = st
        .binds(n)
        .into_iter()
        .filter_map(|b| match b {
            Bind::Own(v) => Some(v),
            _ => None,
        })
        .collect();
    for v in mine {
        let holders: Vec<LocalId> = st
            .bind
            .mentioning(v)
            .filter(|m| *m != n && st.bind.get(m).is_some_and(|set| set.contains(&Bind::Own(v))))
            .collect();
        for m in holders {
            st.bind.update(m, |set| {
                set.remove(&Bind::Own(v));
                set.insert(Bind::View(v));
            });
        }
    }
}

/// The struct a `moved_parts` name takes a field out of when handed on, if
/// the frame owns it outright here. Only then is it the field that leaves:
/// where the struct is ours only under a flag, or may be somebody else's, the
/// pass has no single place to empty the slot, and the whole goes with it.
/// The struct value `n` takes a field out of, and the flag it is ours under
/// when it is ours on only some paths. A join only narrows a name to one
/// part of a flagged value when it holds that part wherever the flag is set
/// (`join`), so the field leaves under the same flag.
fn field_taken_from(st: &State, moved: &MovedParts, n: LocalId) -> Option<(Value, Option<GuardKey>)> {
    if !moved.slots.contains_key(&n) {
        return None;
    }
    let held = st.binds(n);
    let Some(Bind::Part(v)) = (held.len() == 1).then(|| *held.iter().next().unwrap()) else {
        return None;
    };
    st.owned(v).then(|| (v, st.guard.get(&v).copied()))
}

/// The fields that leave the struct `n` holds when `n`'s scope ends: every
/// name read later holds the struct only as a field read out of it, so the
/// struct itself is dead and each field becomes a value of its own. Released
/// whole at the function's end instead, the rest of the struct kept a channel
/// end open past the scope that made it (#2331).
///
/// Each name holding a field comes back with the earlier name holding the
/// same field, if any, so the two share one value rather than each owning a
/// copy. Empty when the struct is ours only under a flag, or any name read
/// later holds the struct whole, a view of it, or a field's address in it.
fn fields_left(
    st: &State,
    moved: &MovedParts,
    n: LocalId,
    live_after: &BTreeSet<LocalId>,
) -> Vec<(LocalId, Option<LocalId>)> {
    let Some(v) = st.holds(n) else { return Vec::new() };
    if !st.owned(v) || st.guard.contains_key(&v) {
        return Vec::new();
    }
    let mut taken = Vec::new();
    for m in live_after.iter().copied().filter(|m| st.mentions(*m, v)) {
        match field_taken_from(st, moved, m) {
            Some((w, None)) if w == v && moved.slots[&m].2 => taken.push(m),
            _ => return Vec::new(),
        }
    }
    let mut first: BTreeMap<(LocalId, u32), LocalId> = BTreeMap::new();
    taken
        .into_iter()
        .map(|m| {
            let (root, offset, _) = moved.slots[&m];
            let slot = (root, offset);
            match first.get(&slot) {
                Some(f) => (m, Some(*f)),
                None => {
                    first.insert(slot, m);
                    (m, None)
                }
            }
        })
        .collect()
}

/// A `moved_parts` name that holds a field of a struct the frame owns
/// outright on some paths, and a value of its own on each of the others
/// (`let y = if k == 0 { h.tags } else { make() }`), or a field of a value
/// ours only under a flag (the payload of `made()` wrapped in an option): the
/// struct, the field, and the flag of each of those values. Each value is
/// ours only under its flag, and the name holds the field exactly where none
/// of them is set. So handing the name on hands on whichever value is
/// flagged and takes the field out of the struct where none is
/// (`Plan::moved_out`'s `unless`). Handed on whole, the struct went with it
/// and was never released (#2639).
///
/// A path that holds nothing of ours counts too. Read out as a payload, a
/// `none`'s is never handed on: `??` takes another path there. Handed on as
/// the option itself, its `none` path holds no field either, so `frees.rs`
/// empties the field only where the option is `some`.
///
/// Not a name whose value reaches a join that may hold two different
/// fields (`x ?? g.tags`): which field such a join holds no flag says.
fn part_or_own(st: &State, moved: &MovedParts, n: LocalId) -> Option<HeldField> {
    if moved.into_two_fields.contains(&n) {
        return None;
    }
    let held = moved.may_hold.get(&n)?;
    let mut part = None;
    let mut flags = Vec::new();
    for b in st.binds(n) {
        match b {
            // The struct the field sits in. It may be ours only under a flag
            // itself: released early on a path where a later join doesn't
            // hold the field (`let z = if n > 5 { made() } else { y }`).
            Bind::Part(v) if st.owned(v) && part.is_none() && held.iter().any(|(root, _)| *root == v.name) => {
                part = Some(v)
            }
            Bind::Own(v) | Bind::Part(v) if st.owned(v) => match st.guard.get(&v) {
                Some(g) => flags.push(*g),
                None => return None,
            },
            Bind::Other => {}
            _ => return None,
        }
    }
    // The slot `frees.rs` empties is the one field of that struct the name
    // may hold. Its own slot can be another: a payload's is in its option,
    // and emptying that left the field in the struct to be freed with it as
    // well as handed on.
    let part = part?;
    let mut fields = held.iter().filter(|(root, _)| *root == part.name);
    let (Some(&field), None) = (fields.next(), fields.next()) else { return None };
    (!flags.is_empty()).then(|| HeldField { part, field, owns: flags, part_guard: st.guard.get(&part).copied() })
}

/// What `part_or_own` finds a name holds.
struct HeldField {
    /// The struct the field sits in.
    part: Value,
    /// The field, as struct root and offset.
    field: (LocalId, u32),
    /// Flags of the values the name holds instead of the field.
    owns: Vec<GuardKey>,
    /// The flag the struct itself is ours under, if only on some paths.
    part_guard: Option<GuardKey>,
}

fn hand_over(st: &mut State, moved: &MovedParts, n: LocalId) {
    if let Some(held) = part_or_own(st, moved, n) {
        for b in st.binds(n) {
            if let Bind::Own(v) | Bind::Part(v) = b {
                // The struct stays ours, under its own flag if it has one.
                if v != held.part && st.guard.remove(&v).is_some() {
                    st.own.insert(v, false);
                }
            }
        }
        st.bind.insert(n, Rc::new(BTreeSet::from([Bind::Other])));
        return;
    }
    // A field moved out of a struct the frame owns leaves the rest of it
    // ours: released where the struct would have been, field slot emptied.
    // The name stops standing for the struct, so that what it was handed to
    // doesn't keep the rest of it needed.
    if field_taken_from(st, moved, n).is_some() {
        st.bind.insert(n, Rc::new(BTreeSet::from([Bind::Other])));
        return;
    }
    for b in st.binds(n) {
        if let Bind::Own(v) | Bind::Part(v) = b {
            if st.own.contains_key(&v) {
                st.own.insert(v, false);
                st.guard.remove(&v);
            }
        }
    }
}

fn make(st: &mut State, n: LocalId, bi: usize, si: usize) {
    let v = Value { block: bi as u32, at: si as u32, name: n };
    // A loop runs this statement again while the last run's value is still
    // held: `rest = *next` takes the next cell out of the one `rest` holds,
    // which dies only once the take has read it. Both runs would be one value
    // here, and the old one was never released. The old one moves to a value
    // of its own, named for a name still holding it, and is released when
    // that name dies.
    if st.owned(v) {
        let holder = st
            .bind
            .mentioning(v)
            .find(|k| *k != n && st.bind.get(k).is_some_and(|b| b.contains(&Bind::Own(v))));
        if let Some(holder) = holder {
            let old = Value { block: bi as u32, at: si as u32, name: holder };
            let naming: Vec<LocalId> = st.bind.mentioning(v).collect();
            for k in naming {
                let moved: BTreeSet<Bind> = st
                    .shared_binds(k)
                    .iter()
                    .map(|b| match *b {
                        Bind::Own(x) if x == v => Bind::Own(old),
                        Bind::Part(x) if x == v => Bind::Part(old),
                        Bind::View(x) if x == v => Bind::View(old),
                        b => b,
                    })
                    .collect();
                st.bind.insert(k, Rc::new(moved));
            }
            st.own.insert(old, true);
            if let Some(g) = st.guard.remove(&v) {
                st.guard.insert(old, g);
            }
        }
    }
    st.bind.insert(n, Rc::new(BTreeSet::from([Bind::Own(v)])));
    st.own.insert(v, true);
    st.guard.remove(&v);
}

/// The state on entry to `bi`, from its predecessors' exits.
/// Releases already decided, fed back so nothing is released twice: a value
/// released after a statement, or on an edge, is gone from there on.
#[derive(Default)]
struct Kills {
    /// By `(block, statement)`: every statement of every pass looks here.
    at: BTreeMap<(usize, usize), BTreeSet<Value>>,
    /// By `(from, to)`.
    edges: BTreeMap<(usize, usize), BTreeSet<Value>>,
    /// Owned from entry and released before the first statement.
    entry: HashSet<Value>,
    /// The releases in `at` and in `edges` that run under a drop flag. A
    /// flagged release covers only the paths that set the flag.
    guarded_at: HashSet<(usize, usize, Value)>,
    guarded_edges: HashSet<(usize, usize, Value)>,
}

fn join(
    bi: usize,
    sh: &Shape,
    exits: &[Option<State>],
    entry_live: &BTreeSet<LocalId>,
    kills: &Kills,
    defs: &mut GuardDefs,
) -> Option<State> {
    let preds: Vec<usize> = sh.preds[bi].iter().copied().filter(|p| exits[*p].is_some()).collect();
    if preds.is_empty() {
        return None;
    }
    // Each predecessor's state as this block sees it: what was released on
    // the edge is gone, and a phi's destination holds what its operand from
    // that predecessor holds.
    let mut seen: Vec<State> = preds.iter().map(|&p| edge_view(bi, p, sh, exits[p].as_ref().unwrap(), kills)).collect();
    // One way in: what the general join below gives, without comparing every
    // name with itself. A flag only outlives the join on a value still ours.
    if let [_] = seen[..] {
        let mut out = seen.pop().unwrap();
        let own = &out.own;
        let gone: Vec<Value> = out.guard.keys().filter(|v| !own.get(*v).copied().unwrap_or(false)).copied().collect();
        for v in gone {
            out.guard.remove(&v);
        }
        return Some(out);
    }

    // Start from the first way in. A name or value that comes in the same way
    // on every path keeps what it has there; only the ones that differ are
    // worked out below, and the maps say which those are without visiting
    // the rest.
    let mut out = seen[0].clone();
    let mut absorbed: BTreeSet<(usize, Value)> = BTreeSet::new();
    let mut joined: Vec<Value> = Vec::new();
    // What a value's flag is on the way in along path `k`: set, or whatever
    // flag it already had there.
    let flag_of = |k: usize, v: Value| -> FlagSrc {
        match seen[k].guard.get(&v) {
            Some(g) => FlagSrc::Same(*g),
            None => FlagSrc::Yes,
        }
    };

    let mut names: BTreeSet<LocalId> = BTreeSet::new();
    for st in &seen[1..] {
        names.extend(seen[0].bind.map().diff(st.bind.map()).map(|d| *diff_key(d)));
    }
    for n in names {
        let sets: Vec<Rc<BTreeSet<Bind>>> = seen.iter().map(|st| st.shared_binds(n)).collect();
        if sets.iter().all(|s| *s == sets[0]) {
            // Never bound on any path stays unbound, so a later store makes a
            // value rather than writing a field of something foreign.
            if seen.iter().any(|st| st.bind.contains_key(&n)) {
                out.bind.insert(n, sets[0].clone());
            }
            continue;
        }
        // A different value on each path. Taken over by a value of its own
        // when every path brings one that's ours and nothing else needs.
        if entry_live.contains(&n) {
            let mut takes = Vec::new();
            // Paths that bring nothing of ours: a literal before a loop that
            // builds the next value each turn (`mut s = ""`, then `s =
            // "{s}x"`). The join's value is ours only under a flag then, but
            // it is still a new one each turn. Bound to the value the body
            // makes instead, last turn's string and this turn's shared one
            // identity, and making this turn's forgot last turn's unreleased.
            // Only at a loop head, the value coming round the back edge: an
            // `if c { h.label } else { Tag(…) }` joins a field moved out of
            // `h` on one arm, which the old passes see as nothing of ours,
            // and taking the join over dropped `h.name` on that path.
            let mut none = Vec::new();
            // What the name views on any path stays viewed by the joined value.
            let mut views: BTreeSet<Bind> = BTreeSet::new();
            let rpo_at = |b: usize| sh.rpo.iter().position(|x| *x == b);
            let back_edge = |k: usize| matches!((rpo_at(preds[k]), rpo_at(bi)), (Some(p), Some(b)) if p >= b);
            for (k, st) in seen.iter().enumerate() {
                if *sets[k] == BTreeSet::from([Bind::Other]) && !back_edge(k) {
                    none.push(k);
                    continue;
                }
                // A view never holds what it reaches into, so it can't take
                // it over. `let r = if … { A{…} as any R } else { B{…} as any
                // R }` joined two boxes that only view their structs into one
                // value owned by `r`, and released the structs through the
                // box — the box freed twice and its contents leaked. A box
                // that views its struct is held as the box plus the view: the
                // box is taken over and the view kept, so the struct stays
                // needed while the joined value lives.
                let (seen_views, held): (Vec<Bind>, Vec<Bind>) =
                    sets[k].iter().partition(|b| matches!(b, Bind::View(_)));
                let one = (held.len() == 1).then(|| held[0]);
                let Some(v) = one.and_then(Bind::value) else {
                    break;
                };
                views.extend(seen_views);
                if !st.owned(v) || absorbed.iter().any(|(p, w)| *p == k && *w == v) {
                    break;
                }
                let elsewhere = entry_live.iter().any(|m| *m != n && st.mentions(*m, v));
                if elsewhere {
                    break;
                }
                takes.push((k, v));
            }
            if !takes.is_empty()
                && takes.len() + none.len() == seen.len()
                && (none.is_empty() || takes.iter().all(|(k, _)| back_edge(*k)))
            {
                let j = Value { block: bi as u32, at: u32::MAX, name: n };
                // Last turn's `j`, come round the back edge, doesn't bring its
                // flag: this turn's is settled here.
                out.guard.remove(&j);
                // A value that came in under a flag is taken over under it.
                let mut srcs: Vec<(usize, FlagSrc)> =
                    takes.iter().map(|(k, v)| (preds[*k], flag_of(*k, *v))).collect();
                srcs.extend(none.iter().map(|k| (preds[*k], FlagSrc::No)));
                if srcs.iter().any(|(_, s)| *s != FlagSrc::Yes) {
                    let key = GuardKey { block: bi as u32, value: j };
                    out.guard.insert(j, key);
                    defs.insert(key, srcs);
                }
                absorbed.extend(takes);
                joined.push(j);
                let mut held = views;
                held.insert(Bind::Own(j));
                out.bind.insert(n, Rc::new(held));
                continue;
            }
        }
        let mut u: BTreeSet<Bind> = BTreeSet::new();
        for s in sets {
            u.extend(s.iter().copied());
        }
        out.bind.insert(n, Rc::new(u));
    }

    // A value ours on every way in stays ours. One ours on some ways in and
    // not on others, that something still needs, is ours from here exactly
    // when it was on the way in: a flag set on each edge says which, and its
    // release runs under the flag. Unneeded, it was released on the way in
    // where it was ours, and is nobody's here.
    let mut values: BTreeSet<Value> = absorbed.iter().map(|(_, v)| *v).collect();
    for st in &seen[1..] {
        values.extend(seen[0].own.diff(&st.own).map(|d| *diff_key(d)));
        values.extend(seen[0].guard.diff(&st.guard).map(|d| *diff_key(d)));
    }
    let mut flagged: Vec<(Value, Vec<bool>)> = Vec::new();
    // A join's own value arriving along a back edge is the last turn's: the
    // name takes over a new one here, settled below.
    for v in values.into_iter().filter(|v| !joined.contains(v)) {
        out.guard.remove(&v);
        let ours: Vec<bool> =
            seen.iter().enumerate().map(|(k, st)| st.owned(v) && !absorbed.contains(&(k, v))).collect();
        if ours.iter().all(|o| *o) {
            out.own.insert(v, true);
            let flags: BTreeSet<Option<GuardKey>> = seen.iter().map(|st| st.guard.get(&v).copied()).collect();
            if flags.len() > 1 {
                let key = GuardKey { block: bi as u32, value: v };
                out.guard.insert(v, key);
                defs.insert(key, (0..seen.len()).map(|k| (preds[k], flag_of(k, v))).collect());
            } else if let Some(Some(g)) = flags.into_iter().next() {
                out.guard.insert(v, g);
            }
        } else if ours.iter().any(|o| *o) && out.needed(v, entry_live) {
            out.own.insert(v, true);
            let key = GuardKey { block: bi as u32, value: v };
            out.guard.insert(v, key);
            let srcs = (0..seen.len())
                .map(|k| (preds[k], if ours[k] { flag_of(k, v) } else { FlagSrc::No }))
                .collect();
            defs.insert(key, srcs);
            flagged.push((v, ours));
        } else {
            out.own.insert(v, false);
        }
    }
    for j in joined {
        out.own.insert(j, true);
    }
    // A flag only outlives the join on a value still ours, the ones that came
    // in the same on every path included.
    let unowned: Vec<Value> = out.guard.keys().filter(|v| !out.owned(**v)).copied().collect();
    for v in unowned {
        out.guard.remove(&v);
    }
    // A name holding the flagged value on every path where it is ours, and
    // nothing ours on the rest, certainly holds it whenever the flag is set,
    // which is the only time it is released. "Nothing ours" counts a value
    // already released on that path: a `return` from inside a match arm
    // jumps past the arm's end, where the other arm released the same name's
    // value, and requiring an untracked name there left the value with no
    // name to be released under at the return (#2038).
    for (v, ours) in &flagged {
        let mut narrowed: Vec<(LocalId, Bind)> = Vec::new();
        for (n, set) in out.bind.iter() {
            if set.len() < 2 {
                continue;
            }
            let mut held: Option<Bind> = None;
            let fits = seen.iter().enumerate().all(|(k, st)| {
                let s = st.binds(*n);
                if !ours[k] {
                    return s.iter().all(|b| b.value().is_none_or(|w| !st.owned(w)));
                }
                let one = (s.len() == 1).then(|| *s.iter().next().unwrap());
                match one {
                    Some(b) if b.value() == Some(*v) && held.is_none_or(|h| h == b) => {
                        held = Some(b);
                        true
                    }
                    _ => false,
                }
            });
            if let (true, Some(b)) = (fits, held) {
                narrowed.push((*n, b));
            }
        }
        for (n, b) in narrowed {
            out.bind.insert(n, Rc::new(BTreeSet::from([b])));
        }
    }
    Some(out)
}

/// The key a difference between two maps is at.
fn diff_key<'a, K, V>(d: imbl::ordmap::DiffItem<'a, 'a, K, V>) -> &'a K {
    match d {
        imbl::ordmap::DiffItem::Add(k, _) | imbl::ordmap::DiffItem::Remove(k, _) => k,
        imbl::ordmap::DiffItem::Update { new: (k, _), .. } => k,
    }
}

/// `p`'s exit state as `bi` sees it along the edge between them.
fn edge_view(bi: usize, p: usize, sh: &Shape, exit: &State, kills: &Kills) -> State {
    let mut st = exit.clone();
    for v in kills.edges.get(&(p, bi)).into_iter().flatten() {
        st.own.insert(*v, false);
        st.guard.remove(v);
    }
    for (dst, ops) in &sh.phis[bi] {
        let b = ops
            .iter()
            .find(|(from, _)| *from == p)
            .and_then(|(_, l)| *l)
            .map(|l| exit.shared_binds(l))
            .unwrap_or_else(|| Rc::new(BTreeSet::from([Bind::Other])));
        st.bind.insert(*dst, b);
    }
    st
}

fn transfer(
    func: &MirFunction,
    facts: &Facts,
    live: &Live,
    bi: usize,
    entry: &State,
    kills: &Kills,
    updates: &mut HashSet<(usize, usize)>,
) -> State {
    let mut st = entry.clone();
    for si in 0..func.blocks[bi].statements.len() {
        if is_phi(func, bi, si) {
            continue;
        }
        apply(&mut st, &facts.moved_parts, &facts.events[bi][si], bi, si, &live.at[bi][si + 1], updates);
        killed_at(&mut st, kills, bi, si);
    }
    let len = func.blocks[bi].statements.len();
    apply(&mut st, &facts.moved_parts, &facts.terminator_events[bi], bi, len, &live.out[bi], updates);
    st
}

/// The statement index `after_last_use` gives a release before block 0's
/// first statement.
const ENTRY: usize = usize::MAX;

fn killed_at(st: &mut State, kills: &Kills, bi: usize, si: usize) {
    for v in kills.at.get(&(bi, si)).into_iter().flatten() {
        st.own.insert(*v, false);
        st.guard.remove(v);
    }
}

fn entry_state(facts: &Facts, kills: &Kills) -> State {
    let mut st = State::default();
    for n in &facts.foreign {
        st.bind.insert(*n, Rc::new(BTreeSet::from([Bind::Other])));
    }
    // Made before the first statement. `u32::MAX` is a join's, so one short.
    for n in &facts.owned {
        let v = Value { block: 0, at: u32::MAX - 1, name: *n };
        st.bind.insert(*n, Rc::new(BTreeSet::from([Bind::Own(v)])));
        st.own.insert(v, !kills.entry.contains(&v));
    }
    st
}

fn solve(
    func: &MirFunction,
    facts: &Facts,
    sh: &Shape,
    live: &Live,
    kills: &Kills,
    updates: &mut HashSet<(usize, usize)>,
) -> (Vec<Option<State>>, Vec<Option<State>>, GuardDefs) {
    // Sweeps in reverse postorder that redo a block only when a predecessor's
    // exit changed since its last pass, so each block's last pass saw the
    // settled exits. What a pass records (`updates`, flags) is kept per block
    // and replaced when the block is redone.
    let n = func.blocks.len();
    let mut entries: Vec<Option<State>> = vec![None; n];
    let mut exits: Vec<Option<State>> = vec![None; n];
    let mut block_defs: Vec<GuardDefs> = vec![GuardDefs::new(); n];
    let mut block_updates: Vec<HashSet<(usize, usize)>> = vec![HashSet::new(); n];
    let mut dirty = vec![true; n];
    let mut rounds = 0;
    while dirty.iter().any(|d| *d) && rounds < 100 {
        rounds += 1;
        for &bi in &sh.rpo {
            if !std::mem::take(&mut dirty[bi]) {
                continue;
            }
            let mut defs = GuardDefs::new();
            let entry = if bi == 0 {
                Some(entry_state(facts, kills))
            } else {
                join(bi, sh, &exits, &live.at[bi][0], kills, &mut defs)
            };
            let Some(entry) = entry else { continue };
            let mut found = HashSet::new();
            let exit = transfer(func, facts, live, bi, &entry, kills, &mut found);
            block_defs[bi] = defs;
            block_updates[bi] = found;
            if exits[bi].as_ref() != Some(&exit) {
                exits[bi] = Some(exit);
                for &s in &sh.succs[bi] {
                    dirty[s] = true;
                }
            }
            entries[bi] = Some(entry);
        }
    }
    updates.clear();
    let mut defs = GuardDefs::new();
    for &bi in &sh.rpo {
        updates.extend(block_updates[bi].iter().copied());
        defs.extend(std::mem::take(&mut block_defs[bi]));
    }
    (entries, exits, defs)
}

/// Where each value this frame owns is released and under which name, and
/// where its unwind slot is armed and disarmed.
pub struct Plan {
    pub releases: Vec<Release>,
    pub unwind: Vec<Mark>,
    /// The drop flags `releases` and `unwind` name by index.
    pub guards: Vec<Guard>,
    /// Hand-overs of a `Facts::moved_parts` name that took a field out of a
    /// struct the frame owns (`MovedOut`), by index.
    /// The statement index is the block's length for the terminator. The
    /// holders are every name that holds the struct's bytes there: copies of an
    /// aggregate are copies of its bytes, so the field is emptied in each, and
    /// whichever one the struct is released under later skips it.
    pub moved_out: Vec<MovedOut>,
}

/// One entry of `Plan::moved_out`.
#[derive(Clone, Debug)]
pub struct MovedOut {
    pub block: usize,
    pub at: usize,
    pub name: LocalId,
    pub holders: Vec<LocalId>,
    /// The flag the struct is ours under, when it is ours on only some of
    /// the paths there.
    pub guard: Option<usize>,
    /// Flags of values the name holds instead of the field on some paths
    /// (`part_or_own`): the field leaves only where none of them is set.
    pub unless: Vec<usize>,
    /// The field that leaves, as struct root and offset, when it isn't the
    /// name's own part (`part_or_own`).
    pub field: Option<(LocalId, u32)>,
}

/// Where each value this frame owns is released, and under which name.
pub fn plan(func: &MirFunction, facts: &Facts) -> Plan {
    if func.blocks.is_empty() {
        return Plan { releases: Vec::new(), unwind: Vec::new(), guards: Vec::new(), moved_out: Vec::new() };
    }
    let mut flags = FlagIndex::default();
    let sh = shape(func, &facts.names);
    let ids: Vec<BlockId> = func.blocks.iter().map(|b| b.id).collect();

    // Liveness and the `Fill` verdicts feed each other: a store that is the
    // next field of a value is a use of its slot, and one that writes a new
    // value over it ends the old one there. Settle them together.
    let mut kills = Kills::default();
    let mut updates: HashSet<(usize, usize)> = HashSet::new();
    let mut live = liveness(func, facts, &sh, &updates);
    for _ in 0..6 {
        let mut found = HashSet::new();
        solve(func, facts, &sh, &live, &kills, &mut found);
        if found == updates {
            break;
        }
        updates = found;
        live = liveness(func, facts, &sh, &updates);
    }

    // Place, feed what was placed back in, solve again. A release on an edge
    // ends the value for everything after it, and only a fresh solve knows
    // that; without it a later statement that touches one of the value's old
    // names would release it a second time. Each round only adds.
    let mut out: Vec<Release> = Vec::new();
    // Releases at a statement placed with no flag: `(index in out, block,
    // statement, value)`. See the fix-up after the last solve.
    let mut unguarded_at: Vec<(usize, usize, usize, Value)> = Vec::new();
    let order: Vec<usize> = {
        let mut o = vec![usize::MAX; func.blocks.len()];
        for (k, &bi) in sh.rpo.iter().enumerate() {
            o[bi] = k;
        }
        o
    };
    let edges: usize = sh.succs.iter().map(|s| s.len()).sum();
    for _ in 0..(4 * edges + 64) {
        let (entries, exits, _) = solve(func, facts, &sh, &live, &kills, &mut HashSet::new());
        {
            let mut found = before_overwrite(func, facts, &live, &entries, &kills);
            found.extend(at_scope_ends(func, facts, &live, &entries, &kills));
            // One release per value per solve, the earliest in program order.
            // Each block was read against entries that don't know about the
            // others' releases yet, so a value whose last use is in one block
            // could also read as dying further down the same path (where a
            // name that held it is written over), and was released twice.
            // Another release of it that is still due comes out of the next
            // solve.
            found.sort_by_key(|(block, _, at, ..)| (order[*block], *at));
            let mut first_of: HashSet<Value> = HashSet::new();
            found.retain(|(_, _, _, _, v, _)| first_of.insert(*v));
            if !found.is_empty() {
                for (block, si, at, name, v, g) in found {
                    if g.is_none() && si != ENTRY {
                        unguarded_at.push((out.len(), block, si, v));
                    }
                    out.push(Release::At { block, at, name, made: v.made(), guard: flags.of(g) });
                    if si == ENTRY {
                        kills.entry.insert(v);
                    } else {
                        kills.at.entry((block, si)).or_default().insert(v);
                        if g.is_some() {
                            kills.guarded_at.insert((block, si, v));
                        }
                    }
                }
                continue;
            }
        }
        let found = on_edges(func, facts, &sh, &live, &entries, &exits, &kills);
        if found.is_empty() {
            before_returns(func, facts, &live, &entries, &kills, &mut flags, &mut out);
            break;
        }
        // A release on an edge changes what reaches everything after it, a
        // loop's own back edge included. So in program order, take each edge
        // neither of whose ends lies past one already taken: what this solve
        // said about it still holds. The rest wait for the next solve.
        let mut candidates: Vec<(usize, usize)> = found.iter().map(|(pi, bi, ..)| (*pi, *bi)).collect();
        candidates.sort_by_key(|(pi, bi)| (order[*bi], order[*pi]));
        candidates.dedup();
        let mut reached = vec![false; func.blocks.len()];
        let mut take: HashSet<(usize, usize)> = HashSet::new();
        for (pi, bi) in candidates {
            if reached[pi] || reached[bi] {
                continue;
            }
            take.insert((pi, bi));
            let mut stack = vec![bi];
            while let Some(b) = stack.pop() {
                if !std::mem::replace(&mut reached[b], true) {
                    stack.extend(sh.succs[b].iter().copied());
                }
            }
        }
        for (pi, bi, name, v, g) in found {
            if !take.contains(&(pi, bi)) {
                continue;
            }
            out.push(Release::OnEdge { from: ids[pi], to: ids[bi], name, made: v.made(), guard: flags.of(g) });
            kills.edges.entry((pi, bi)).or_default().insert(v);
            if g.is_some() {
                kills.guarded_edges.insert((pi, bi, v));
            }
        }
    }
    let (entries, exits, defs) = solve(func, facts, &sh, &live, &kills, &mut HashSet::new());
    // A release on an edge reads its flag off the round that placed it, and a
    // later round can find the value flagged there: one released on a loop's
    // back edge comes round again already released, so the second turn's
    // state at the same edge has it ours only under a flag. Unwrapped, the
    // release ran every turn and freed the value again (`last = l` in a loop).
    for (&(pi, bi), v) in kills.edges.iter().flat_map(|(e, vs)| vs.iter().map(move |v| (e, *v))) {
        if kills.guarded_edges.contains(&(pi, bi, v)) {
            continue;
        }
        let Some(g) = exits[pi].as_ref().and_then(|x| x.guard.get(&v)).copied() else { continue };
        for r in out.iter_mut() {
            if let Release::OnEdge { from, to, made, guard: guard @ None, .. } = r {
                if *from == ids[pi] && *to == ids[bi] && *made == v.made() {
                    *guard = flags.of(Some(g));
                }
            }
        }
    }
    // The same for a release at a statement, and one of a value that by the
    // last solve isn't ours there at all is dropped. A `mutate o` written
    // over after `let t = o?.tags ?? []`: the first round released `o`
    // before the write. Once later rounds released `o` early on the `none`
    // path, the join after `??` took `o` over as `t`'s, and `o` was freed
    // before the write and again with `t`.
    let mut stale: HashSet<usize> = HashSet::new();
    for (k, bi, si, v) in unguarded_at {
        let Some(entry) = entries[bi].as_ref().filter(|_| si < facts.events[bi].len()) else { continue };
        let mut st = entry.clone();
        for at in 0..=si {
            if is_phi(func, bi, at) {
                continue;
            }
            apply(&mut st, &facts.moved_parts, &facts.events[bi][at], bi, at, &live.at[bi][at + 1], &mut HashSet::new());
            if at < si {
                killed_at(&mut st, &kills, bi, at);
            }
        }
        if !st.owned(v) {
            stale.insert(k);
        } else if let (Some(g), Release::At { guard: guard @ None, .. }) = (st.guard.get(&v).copied(), &mut out[k]) {
            *guard = flags.of(Some(g));
        }
    }
    let mut k = 0;
    out.retain(|_| {
        k += 1;
        !stale.contains(&(k - 1))
    });
    out.sort();
    out.dedup();
    if std::env::var("RASK_OWNERSHIP_TRACE").is_ok_and(|v| v == func.name) {
        for bi in 0..func.blocks.len() {
            eprintln!("bb{} entry {:?}", ids[bi].0, entries[bi]);
            eprintln!("    live in {:?} out {:?}", live.at[bi][0], live.out[bi]);
            for (si, ev) in facts.events[bi].iter().enumerate().filter(|(_, e)| !e.is_empty()) {
                eprintln!("    {si}: {ev:?}");
            }
            eprintln!("    term: {:?}", facts.terminator_events[bi]);
            eprintln!("    exit own {:?}", exits[bi].as_ref().map(|e| &e.own));
        }
        eprintln!("fill updates {:?}", updates);
        eprintln!("releases {:?}", out);
        eprintln!("flags {:?}", defs);
    }
    let unwind = unwind_marks(func, facts, &sh, &live, &entries, &exits, &kills, &mut flags);
    let moved_out = if facts.moved_parts.slots.is_empty() {
        Vec::new()
    } else {
        fields_moved_out(func, facts, &live, &entries, &kills, &mut flags)
    };
    let guards = flags.guards(func, &defs);
    Plan { releases: out, unwind, guards, moved_out }
}

/// The hand-overs that take a field out of a struct the frame owns, against
/// the settled state: `(block, statement, name)`.
fn fields_moved_out(
    func: &MirFunction,
    facts: &Facts,
    live: &Live,
    entries: &[Option<State>],
    kills: &Kills,
    flags: &mut FlagIndex,
) -> Vec<MovedOut> {
    let mut note = |st: &State, events: &[Event], bi: usize, si: usize, out: &mut Vec<MovedOut>| {
        for ev in events {
            let names: Vec<LocalId> = match ev {
                Event::HandOver(n) | Event::Rewrite(n) => vec![*n],
                Event::Remake { srcs, .. } => srcs.clone(),
                Event::Leaves(n) => fields_left(st, &facts.moved_parts, *n, &live.at[bi][si + 1])
                    .into_iter()
                    .filter(|(_, alias)| alias.is_none())
                    .map(|(m, _)| m)
                    .collect(),
                _ => continue,
            };
            for n in names {
                if out.iter().any(|m| (m.block, m.at, m.name) == (bi, si, n)) {
                    continue;
                }
                if let Some((v, g)) = field_taken_from(st, &facts.moved_parts, n) {
                    out.push(MovedOut { block: bi, at: si, name: n, holders: st.holders(v), guard: flags.of(g), unless: Vec::new(), field: None });
                } else if let (Event::HandOver(_), Some(held)) = (ev, part_or_own(st, &facts.moved_parts, n)) {
                    let unless = held.owns.into_iter().filter_map(|g| flags.of(Some(g))).collect();
                    out.push(MovedOut {
                        block: bi,
                        at: si,
                        name: n,
                        holders: st.holders(held.part),
                        guard: flags.of(held.part_guard),
                        unless,
                        field: Some(held.field),
                    });
                }
            }
        }
    };
    let mut out = Vec::new();
    for bi in 0..func.blocks.len() {
        let Some(entry) = &entries[bi] else { continue };
        let mut st = entry.clone();
        let len = func.blocks[bi].statements.len();
        for si in 0..len {
            if is_phi(func, bi, si) {
                continue;
            }
            let events = &facts.events[bi][si];
            note(&st, events, bi, si, &mut out);
            apply(&mut st, &facts.moved_parts, events, bi, si, &live.at[bi][si + 1], &mut HashSet::new());
            killed_at(&mut st, kills, bi, si);
        }
        note(&st, &facts.terminator_events[bi], bi, len, &mut out);
    }
    out
}

/// Releases of a value whose last holder is a slot a store writes over,
/// placed before the store: `(block, statement, name, value)`.
///
/// A variable a closure captures by reference lives in a slot, and assigning
/// it again stores over the value it held. Nothing names that value after the
/// store, so no scope end can release it: `v = Vec.new()` after `let f = ||
/// v.len()` leaked the vector it replaced (#2034). No reader can still see it
/// either, since the checker refuses a write to a variable something borrows.
fn before_overwrite(
    func: &MirFunction,
    facts: &Facts,
    live: &Live,
    entries: &[Option<State>],
    kills: &Kills,
) -> Vec<(usize, usize, usize, LocalId, Value, Option<GuardKey>)> {
    let mut out = Vec::new();
    for bi in 0..func.blocks.len() {
        let Some(entry) = &entries[bi] else { continue };
        let mut st = entry.clone();
        for si in 0..func.blocks[bi].statements.len() {
            if is_phi(func, bi, si) {
                continue;
            }
            // A store over the whole slot, or zeroing it for a new value.
            let overwritten = match &func.blocks[bi].statements[si].kind {
                MirStmtKind::Store { addr: slot, .. } | MirStmtKind::ZeroAggregate { local: slot }
                    if facts.kills[bi][si].contains(slot) && !facts.reads[bi][si].contains(slot) =>
                {
                    Some(*slot)
                }
                _ => None,
            };
            let before = overwritten.map(|_| st.clone());
            apply(&mut st, &facts.moved_parts, &facts.events[bi][si], bi, si, &live.at[bi][si + 1], &mut HashSet::new());
            killed_at(&mut st, kills, bi, si);
            let (Some(slot), Some(before)) = (overwritten, before) else { continue };
            let Some(v) = before.holds(slot) else { continue };
            if !before.owned(v) || !st.owned(v) || st.needed(v, &live.at[bi][si + 1]) {
                continue;
            }
            out.push((bi, si, si, slot, v, st.guard.remove(&v)));
            st.own.insert(v, false);
        }
    }
    out
}

/// Releases where a scope ends (`ScopeEnd`): a value one of the scope's own
/// variables holds whole, that nothing read later might hold. Released at
/// the function's end instead, a channel end let go of in a block stayed
/// open after its brace, and a callee inlined into its caller closed its
/// receiver only when the caller returned (#1527).
///
/// A name outside the scope that holds the value as well keeps it when the
/// value went out to that name from inside the scope (`guard = g` in an
/// `if`), even if nothing reads it again: that name's scope is the one that
/// ends it. One the scope's variable took it from (`let s = tx`) gave it
/// away and doesn't.
fn at_scope_ends(
    func: &MirFunction,
    facts: &Facts,
    live: &Live,
    entries: &[Option<State>],
    kills: &Kills,
) -> Vec<(usize, usize, usize, LocalId, Value, Option<GuardKey>)> {
    let ends: Vec<(usize, usize)> = func
        .blocks
        .iter()
        .enumerate()
        .flat_map(|(bi, b)| {
            b.statements
                .iter()
                .enumerate()
                .filter(|(_, s)| matches!(s.kind, MirStmtKind::ScopeEnd { .. }))
                .map(move |(si, _)| (bi, si))
        })
        .collect();
    if ends.is_empty() {
        return Vec::new();
    }
    let dom = DominatorTree::build(func);
    let mut defs: std::collections::HashMap<LocalId, Vec<(usize, usize)>> = std::collections::HashMap::new();
    for (bi, b) in func.blocks.iter().enumerate() {
        for (si, s) in b.statements.iter().enumerate() {
            if let Some(d) = crate::analysis::uses::stmt_def(s) {
                defs.entry(d).or_default().push((bi, si));
            }
        }
    }
    // A definition of `a` runs before every one of `b`'s, on every path.
    let before = |a: (usize, usize), b: (usize, usize)| {
        if a.0 == b.0 {
            a.1 < b.1
        } else {
            dom.dominates(func.blocks[a.0].id, func.blocks[b.0].id)
        }
    };
    let flowed_out = |inner: &[LocalId], outer: LocalId| {
        let Some(outer_defs) = defs.get(&outer) else { return false };
        inner.iter().filter_map(|n| defs.get(n)).flatten().any(|&i| outer_defs.iter().any(|&o| before(i, o)))
    };

    let mut out = Vec::new();
    for bi in 0..func.blocks.len() {
        if !ends.iter().any(|(b, _)| *b == bi) {
            continue;
        }
        let Some(entry) = &entries[bi] else { continue };
        let mut st = entry.clone();
        for si in 0..func.blocks[bi].statements.len() {
            if is_phi(func, bi, si) {
                continue;
            }
            apply(&mut st, &facts.moved_parts, &facts.events[bi][si], bi, si, &live.at[bi][si + 1], &mut HashSet::new());
            killed_at(&mut st, kills, bi, si);
            let MirStmtKind::ScopeEnd { locals } = &func.blocks[bi].statements[si].kind else { continue };
            // Each value ours that one of the ending names holds, under the
            // first such name, in value order. Asking every value ours which
            // names hold it scanned all names once per value (#2733).
            let mut ending: BTreeMap<Value, LocalId> = BTreeMap::new();
            let rank = |n: LocalId| (!facts.by_reference.contains(&n), n);
            for &n in locals {
                if let Some(v) = st.holds(n).filter(|v| st.owned(*v)) {
                    ending.entry(v).and_modify(|m| *m = if rank(n) < rank(*m) { n } else { *m }).or_insert(n);
                }
            }
            // A value no name certainly holds, held by a name that holds a
            // field on the other paths (`mixed_holder`).
            for &n in locals {
                for v in mixed_held(&st, &facts.moved_parts, n) {
                    ending.entry(v).and_modify(|m| *m = (*m).min(n)).or_insert(n);
                }
            }
            for (v, name) in ending {
                if st.needed(v, &live.at[bi][si + 1]) {
                    continue;
                }
                let inner: Vec<LocalId> = locals.iter().copied().filter(|n| st.mentions(*n, v)).collect();
                // A field read out of the struct doesn't keep the struct:
                // read later, it is `needed` above; dead, it holds bytes
                // nothing releases but the struct (`let f = h.b` in a block
                // reads `h.b` into a temporary outside the block's names).
                let kept = st
                    .bind
                    .iter()
                    .filter(|(n, b)| !locals.contains(n) && b.iter().any(|b| matches!(b, Bind::Own(x) | Bind::View(x) if *x == v)))
                    .any(|(n, _)| flowed_out(&inner, *n));
                if kept {
                    continue;
                }
                out.push((bi, si, si, name, v, st.guard.remove(&v)));
                st.own.insert(v, false);
            }
        }
    }
    out
}

/// Releases on edges: `(from, to, name, value)` by block index.
#[allow(clippy::too_many_arguments)]
fn on_edges(
    func: &MirFunction,
    facts: &Facts,
    sh: &Shape,
    live: &Live,
    entries: &[Option<State>],
    exits: &[Option<State>],
    kills: &Kills,
) -> Vec<(usize, usize, LocalId, Value, Option<GuardKey>)> {
    let mut out = Vec::new();
    // Per block, the values some name certainly holds on the way in, worked
    // out the first time an edge into it asks.
    let mut named_at: Vec<Option<BTreeSet<Value>>> = vec![None; func.blocks.len()];
    for pi in 0..func.blocks.len() {
        let Some(px) = &exits[pi] else { continue };
        // A cleanup return's successors are the `ensure` blocks it runs on the
        // way out; what it returns flows through them to the caller. And the
        // end of one body leads to the next by codegen's jump, not a branch
        // an edge's release can be put on: `exit_points` places those.
        if matches!(
            func.blocks[pi].terminator.kind,
            MirTerminatorKind::CleanupReturn { .. } | MirTerminatorKind::Unreachable
        ) {
            continue;
        }
        let mut p_out = live.out[pi].clone();
        p_out.extend(facts.terminator_reads[pi].iter().copied());
        let values: Vec<Value> = px.own.iter().filter(|(_, o)| **o).map(|(v, _)| *v).collect();
        for &bi in &sh.succs[pi] {
            let seen = edge_view(bi, pi, sh, px, kills);
            let first = func.blocks[bi]
                .statements
                .iter()
                .take_while(|s| matches!(s.kind, MirStmtKind::Phi { .. }))
                .count();
            for &v in &values {
                if !seen.owned(v) || seen.needed(v, &live.at[bi][first]) {
                    continue;
                }
                // The last chance: past this edge the value isn't
                // certainly ours any more, because another way in
                // doesn't bring it — a back edge, the edge out of the arm
                // that made it, a join where another path handed it on.
                // Anywhere else it is still ours further on, and waits.
                // A join value made at `bi` is a new one on every way
                // in, so the one arriving here is always the last turn's.
                //
                // And a name live past the join that holds it only as
                // another way in brings it was written over on this one:
                // `last = l` in a loop. Its scope ended at the write. Left
                // for the function's end, the name there held this value
                // or a later turn's, and neither was released.
                let site = {
                        let remade = v.block as usize == bi && v.at == u32::MAX;
                        let written_over = entries[bi]
                            .as_ref()
                            .is_some_and(|e| e.needed(v, &live.at[bi][first]));
                        // Dead here, and past the join no name certainly
                        // holds it: the slot it sits in holds another turn's
                        // value on the other way in, so no later release
                        // could name it.
                        let mut unnamed = || {
                            entries[bi].as_ref().is_some_and(|e| {
                                !named_at[bi]
                                    .get_or_insert_with(|| e.bind.values().filter_map(|s| held_by(s)).collect())
                                    .contains(&v)
                            })
                        };
                        remade || written_over || !entries[bi].as_ref().is_some_and(|e| e.owned(v)) || unnamed()
                };
                if !site {
                    continue;
                }
                if let Some(name) = pick_release(px, facts, v) {
                    out.push((pi, bi, name, v, px.guard.get(&v).copied()));
                }
            }
        }
    }
    out
}

/// Whatever is still ours before a return.
fn before_returns(
    func: &MirFunction,
    facts: &Facts,
    live: &Live,
    entries: &[Option<State>],
    kills: &Kills,
    flags: &mut FlagIndex,
    out: &mut Vec<Release>,
) {
    for (bi, exit) in exit_points(func, live) {
        let Some(e) = &entries[bi] else { continue };
        let st = transfer(func, facts, live, bi, e, kills, &mut HashSet::new());
        let len = func.blocks[bi].statements.len();
        for (v, owned) in &st.own {
            let here = match &exit {
                Exit::All => true,
                Exit::Except(read) => !st.needed(*v, read),
                Exit::BodyEnd { read, made_in, heads } => {
                    st.needed(*v, read)
                        // Made here, unless a later body reads it: one that
                        // writes a new value over a slot the next body reads
                        // hands that body the new value.
                        || (made_in.contains(&(v.block as usize))
                            && !heads.iter().any(|(_, later)| later.iter().any(|l| st.needed(*v, &live.at[*l][0]))))
                        || heads.iter().any(|(h, later)| {
                            entries[*h].as_ref().is_some_and(|eh| {
                                eh.owned(*v)
                                    && eh.needed(*v, &live.at[*h][0])
                                    && !later.iter().any(|l| eh.needed(*v, &live.at[*l][0]))
                            })
                        })
                }
            };
            if *owned && here {
                if let Some(name) = pick_release(&st, facts, *v) {
                    let guard = flags.of(st.guard.get(v).copied());
                    out.push(Release::At { block: bi, at: len, name, made: v.made(), guard });
                }
            }
        }
    }
}

/// The name to release `v` under: one that certainly holds it, else a
/// `mixed_holder`.
fn pick_release(st: &State, facts: &Facts, v: Value) -> Option<LocalId> {
    pick(st, v, facts).or_else(|| mixed_holder(st, &facts.moved_parts, v))
}

/// A name that holds `v` on the paths that made it and a field of a struct
/// the frame owns on the others: `let y = x ?? Vec.new()` where `x` may
/// wrap `h.tags` (`part_or_own`). Nothing certainly holds `v`, but `v`'s
/// flag is set exactly on the paths where it was made, so releasing the
/// name under that flag frees `v` there and leaves the field to its struct
/// on the rest. Left unreleased, the new vector leaked (#2639).
fn mixed_holder(st: &State, moved: &MovedParts, v: Value) -> Option<LocalId> {
    if !st.guard.contains_key(&v) {
        return None;
    }
    st.bind
        .iter()
        .filter(|(_, s)| s.contains(&Bind::Own(v)))
        .map(|(n, _)| *n)
        .filter(|n| part_or_own(st, moved, *n).is_some())
        .min()
}

/// The values ours that nothing certainly holds and whose `mixed_holder` is
/// `n`: what `n` releases when it ends besides the value it holds.
fn mixed_held(st: &State, moved: &MovedParts, n: LocalId) -> Vec<Value> {
    if st.holds(n).is_some() {
        return Vec::new();
    }
    st.shared_binds(n)
        .iter()
        .filter_map(|b| match b {
            Bind::Own(v) if st.owned(*v) && st.holders(*v).is_empty() => Some(*v),
            _ => None,
        })
        .filter(|v| mixed_holder(st, moved, *v) == Some(n))
        .collect()
}

/// The name to release `v` under: one that certainly holds it, preferring a
/// slot a closure holds by reference (`Facts::by_reference`).
fn pick(st: &State, v: Value, facts: &Facts) -> Option<LocalId> {
    st.holders(v).into_iter().min_by_key(|n| (!facts.by_reference.contains(n), *n))
}

// ─── Unwind marks (ctrl.panic/U6) ──────────────────────────
//
// A panic longjmps past every release the plan placed, so each value the frame
// owns also sits in a slot of the frame's unwind record while it is ours. The
// slot is armed where the value becomes ours under a name that certainly holds
// it, and disarmed where it stops being ours: handed over, released, or no
// longer held by that name. Read off the same settled state the releases were,
// so the two never disagree about whose a value is.
//
// A value made by a `Fill` is a field store whose siblings may not be written
// yet. Armed while code that can panic runs before the rest are stored, a
// panic would release whatever the unwritten fields held. So it is armed at
// once only when its stores run with nothing that can panic between them
// (`stored_quietly`), and otherwise waits until something reads it, which
// nothing does to a value still being built. A struct literal evaluates each
// field between stores and isn't made that way: lowering starts it with a
// `ZeroAggregate`, and it is armed from there.

/// Where an unwind mark goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkAt {
    /// Before statement `at` of block `block`, by index into the blocks as
    /// planned. `late` marks belong to statement `at` itself (a hand-over in
    /// it); the others to the statement before it (a value it made), and go
    /// first.
    In { block: usize, at: usize, late: bool },
    /// On the edge between two blocks.
    Edge { from: BlockId, to: BlockId },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkKind {
    /// `slot` holds what `name` holds from here on. `made` is the name the
    /// value was made under, and `guard` the flag it is ours under, as
    /// `Release` carries them.
    Arm { slot: u32, name: LocalId, made: Option<LocalId>, guard: Option<usize> },
    Disarm { slot: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mark {
    pub at: MarkAt,
    pub kind: MarkKind,
}

/// The keys whose entries differ between two versions of a map. Cheap when
/// `b` is `a` with a few edits, because the versions share every untouched
/// node.
fn changed_keys<K: Ord + Clone, V: PartialEq + Clone>(a: &Shared<K, V>, b: &Shared<K, V>) -> Vec<K> {
    a.diff(b)
        .map(|d| match d {
            imbl::ordmap::DiffItem::Add(k, _) | imbl::ordmap::DiffItem::Remove(k, _) => k.clone(),
            imbl::ordmap::DiffItem::Update { new: (k, _), .. } => k.clone(),
        })
        .collect()
}

/// The values armed in a block so far, by value and by the name each is armed
/// under.
struct Armed {
    by_value: BTreeMap<Value, LocalId>,
    by_name: BTreeMap<LocalId, BTreeSet<Value>>,
}

impl Armed {
    fn new(by_value: BTreeMap<Value, LocalId>) -> Self {
        let mut by_name: BTreeMap<LocalId, BTreeSet<Value>> = BTreeMap::new();
        for (v, n) in &by_value {
            by_name.entry(*n).or_default().insert(*v);
        }
        Armed { by_value, by_name }
    }

    fn has(&self, v: Value) -> bool {
        self.by_value.contains_key(&v)
    }

    fn name(&self, v: Value) -> Option<LocalId> {
        self.by_value.get(&v).copied()
    }

    fn values(&self) -> impl Iterator<Item = Value> + '_ {
        self.by_value.keys().copied()
    }

    fn under(&self, name: LocalId) -> impl Iterator<Item = Value> + '_ {
        self.by_name.get(&name).into_iter().flatten().copied()
    }

    /// The armed values statement `si` of block `bi` made.
    fn made_at(&self, bi: usize, si: usize) -> BTreeSet<Value> {
        let (block, at) = (bi as u32, si as u32);
        let lo = Value { block, at, name: LocalId(0) };
        let hi = Value { block, at, name: LocalId(u32::MAX) };
        self.by_value.range(lo..=hi).map(|(v, _)| *v).collect()
    }

    fn insert(&mut self, v: Value, name: LocalId) {
        if let Some(old) = self.by_value.insert(v, name) {
            self.unlink(v, old);
        }
        self.by_name.entry(name).or_default().insert(v);
    }

    fn remove(&mut self, v: Value) {
        if let Some(old) = self.by_value.remove(&v) {
            self.unlink(v, old);
        }
    }

    fn unlink(&mut self, v: Value, name: LocalId) {
        if let Some(set) = self.by_name.get_mut(&name) {
            set.remove(&v);
            if set.is_empty() {
                self.by_name.remove(&name);
            }
        }
    }

    fn into_map(self) -> BTreeMap<Value, LocalId> {
        self.by_value
    }
}

#[allow(clippy::too_many_arguments)]
fn unwind_marks(
    func: &MirFunction,
    facts: &Facts,
    sh: &Shape,
    live: &Live,
    entries: &[Option<State>],
    exits: &[Option<State>],
    kills: &Kills,
    flags: &mut FlagIndex,
) -> Vec<Mark> {
    let n = func.blocks.len();
    let ids: Vec<BlockId> = func.blocks.iter().map(|b| b.id).collect();
    // Nothing is armed in an `ensure` body a cleanup return runs: the values
    // reaching it were released at the cleanup return.
    let cleanup_ids = cfg::cleanup_only_blocks(func);
    let cleanup: Vec<bool> = ids.iter().map(|id| cleanup_ids.contains(id)).collect();
    let mut slots: BTreeMap<(Value, LocalId), u32> = BTreeMap::new();
    let mut slot = |v: Value, name: LocalId| -> u32 {
        let next = slots.len() as u32;
        *slots.entry((v, name)).or_insert(next)
    };
    let mut marks: Vec<Mark> = Vec::new();
    let mut entry_arm: Vec<Option<BTreeMap<Value, LocalId>>> = vec![None; n];
    let mut exit_arm: Vec<BTreeMap<Value, LocalId>> = vec![BTreeMap::new(); n];
    let read_in = read_since_made(func, facts, sh, live, entries, kills);
    // Slots an `ensure` hook holds by reference. The hook can write a new value
    // into one while the frame is unwinding, so the frame's record has to name
    // the slot, whose contents the release reads when it runs, and not the
    // value it held when it was armed (#1895).
    let hooked: BTreeSet<LocalId> = func
        .blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .filter_map(|s| match &s.kind {
            MirStmtKind::EnsureHookRegister { captures, .. } => Some(captures),
            _ => None,
        })
        .flatten()
        .filter(|c| c.by_ref)
        .map(|c| c.local_id)
        .collect();
    let pick_arm = |st: &State, v: Value| -> Option<LocalId> {
        let holders = st.holders(v);
        holders.iter().copied().filter(|h| hooked.contains(h)).min().or_else(|| pick(st, v, facts))
    };
    let mut half_built: BTreeSet<Value> = BTreeSet::new();
    for (bi, block) in facts.events.iter().enumerate() {
        for (si, evs) in block.iter().enumerate() {
            for e in evs {
                if let Event::Fill(m) = e {
                    let v = Value { block: bi as u32, at: si as u32, name: *m };
                    if !stored_quietly(func, facts, sh, v) {
                        half_built.insert(v);
                    }
                }
            }
        }
    }

    for &bi in &sh.rpo {
        let Some(entry) = &entries[bi] else { continue };
        if cleanup[bi] || exits[bi].is_none() {
            entry_arm[bi] = Some(BTreeMap::new());
            continue;
        }
        let mut read = read_in[bi].clone();
        let armable = |v: Value, read: &BTreeSet<Value>| !half_built.contains(&v) || read.contains(&v);
        // Keep the name the way in armed it under, when every way in seen so
        // far agrees and it still holds the value; otherwise the usual pick.
        let mut arm: BTreeMap<Value, LocalId> = BTreeMap::new();
        for (v, owned) in &entry.own {
            if !*owned || !armable(*v, &read) {
                continue;
            }
            let holders = entry.holders(*v);
            if holders.is_empty() || holders.iter().any(|h| facts.caller_slots.contains(h)) {
                continue;
            }
            let mut agreed: Option<Option<LocalId>> = None;
            for &p in &sh.preds[bi] {
                if entry_arm[p].is_none() {
                    continue;
                }
                let m = exit_arm[p].get(v).copied();
                agreed = match agreed {
                    None => Some(m),
                    Some(x) if x == m => Some(x),
                    _ => Some(None),
                };
            }
            let hooked_holder = holders.iter().any(|h| hooked.contains(h));
            let kept = agreed
                .flatten()
                .filter(|m| holders.contains(m) && (!hooked_holder || hooked.contains(m)));
            if let Some(name) = kept.or_else(|| pick_arm(entry, *v)) {
                arm.insert(*v, name);
            }
        }
        entry_arm[bi] = Some(arm.clone());

        // Each statement looks only at the values it can have changed: armed
        // ones it made, handed over, released or moved off their armed name,
        // and the owned ones not armed yet. Scanning every armed value per
        // statement made a long function quadratic (#2934).
        let mut armed = Armed::new(arm);
        let mut unarmed: BTreeSet<Value> =
            entry.own.iter().filter(|(v, o)| **o && !armed.has(**v)).map(|(v, _)| *v).collect();
        let mut st = entry.clone();
        let len = func.blocks[bi].statements.len();
        for si in 0..len {
            if is_phi(func, bi, si) {
                continue;
            }
            note_reads(&st, &mut read, &facts.reads[bi][si]);
            // The maps are persistent, so these copies are cheap, and so is
            // diffing them against what the statement left.
            let before = st.clone();
            apply(&mut st, &facts.moved_parts, &facts.events[bi][si], bi, si, &live.at[bi][si + 1], &mut HashSet::new());
            forget_made(&mut read, &facts.events[bi][si], bi, si);
            let applied = st.clone();
            let mut touched: BTreeSet<Value> = changed_keys(&before.own, &st.own).into_iter().collect();
            let renamed = changed_keys(before.bind.map(), st.bind.map());
            let mut check: BTreeSet<Value> = armed.made_at(bi, si);
            if hooked.is_empty() {
                check.extend(touched.iter().copied().filter(|v| armed.has(*v)));
                for n in &renamed {
                    check.extend(armed.under(*n));
                }
            } else {
                check.extend(armed.values());
            }
            // Handed over, or no longer held by the name it was armed under:
            // gone before the statement runs, because a callee that panics
            // with it is the one that owns it. A value made again here (a
            // loop's next turn) is a new one and is armed afresh below.
            //
            // Still ours but held by another name from here, one that already
            // held it: re-armed under that one before the statement. A call
            // given the address of a copy writes through the copy, so the copy
            // is the value from the call on (`WriteThrough`), and leaving the
            // slot empty for the call left a panic in the callee nothing to
            // release.
            for v in check {
                let Some(name) = armed.name(v) else { continue };
                let made_here = v.block as usize == bi && v.at as usize == si;
                // Now held by a slot a hook holds: armed under that slot from
                // here, by the arm below, rather than under a name the hook
                // can't see written.
                let moved_to_hooked_slot = st.owned(v)
                    && !hooked.contains(&name)
                    && hooked.iter().any(|h| st.holds(*h) == Some(v));
                if moved_to_hooked_slot {
                    marks.push(Mark {
                        at: MarkAt::In { block: bi, at: si, late: true },
                        kind: MarkKind::Disarm { slot: slot(v, name) },
                    });
                    armed.remove(v);
                    touched.insert(v);
                    continue;
                }
                if made_here || !st.owned(v) || st.holds(name) != Some(v) {
                    marks.push(Mark {
                        at: MarkAt::In { block: bi, at: si, late: true },
                        kind: MarkKind::Disarm { slot: slot(v, name) },
                    });
                    armed.remove(v);
                    touched.insert(v);
                    if made_here || !st.owned(v) {
                        continue;
                    }
                    let Some(next) = before.holders(v).into_iter().filter(|m| st.holds(*m) == Some(v)).min() else {
                        continue;
                    };
                    let guard = flags.of(st.guard.get(&v).copied());
                    marks.push(Mark {
                        at: MarkAt::In { block: bi, at: si, late: true },
                        kind: MarkKind::Arm { slot: slot(v, next), name: next, made: v.made(), guard },
                    });
                    armed.insert(v, next);
                }
            }
            // Released right after it.
            killed_at(&mut st, kills, bi, si);
            for v in changed_keys(&applied.own, &st.own) {
                touched.insert(v);
                let Some(name) = armed.name(v) else { continue };
                if !st.owned(v) {
                    marks.push(Mark {
                        at: MarkAt::In { block: bi, at: si + 1, late: false },
                        kind: MarkKind::Disarm { slot: slot(v, name) },
                    });
                    armed.remove(v);
                }
            }
            for v in touched {
                if st.owned(v) && !armed.has(v) {
                    unarmed.insert(v);
                } else {
                    unarmed.remove(&v);
                }
            }
            for v in unarmed.clone() {
                if !armable(v, &read) || facts.caller_slots.iter().any(|h| st.holds(*h) == Some(v)) {
                    continue;
                }
                if let Some(name) = pick_arm(&st, v) {
                    let guard = flags.of(st.guard.get(&v).copied());
                    marks.push(Mark {
                        at: MarkAt::In { block: bi, at: si + 1, late: false },
                        kind: MarkKind::Arm { slot: slot(v, name), name, made: v.made(), guard },
                    });
                    armed.insert(v, name);
                    unarmed.remove(&v);
                }
            }
        }
        let mut arm = armed.into_map();
        // A cleanup return released everything still ours just before it; the
        // `ensure` bodies it runs next can still panic.
        apply(&mut st, &facts.moved_parts, &facts.terminator_events[bi], bi, len, &live.out[bi], &mut HashSet::new());
        let chain: &[BlockId] = match &func.blocks[bi].terminator.kind {
            MirTerminatorKind::CleanupReturn { cleanup_chain, .. } => cleanup_chain,
            _ => &[],
        };
        let cleanup_return = matches!(func.blocks[bi].terminator.kind, MirTerminatorKind::CleanupReturn { .. });
        for (v, name) in arm.clone() {
            if cleanup_return || !st.owned(v) || st.holds(name) != Some(v) {
                // A value an `ensure` body reads stays armed while the bodies
                // run: one that panics must not drop what the bodies after it
                // would read (#1895). It comes off at the end of the last body
                // that reads it, where `exit_points` releases it.
                let mut disarm_at: Vec<usize> = Vec::new();
                let holders = st.holders(v);
                if cleanup_return && st.owned(v) && holders.contains(&name) && holders.iter().any(|h| live.out[bi].contains(h)) {
                    let index_of: std::collections::HashMap<BlockId, usize> =
                        func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
                    // The bodies read it under any name that holds it, a lent
                    // slot included, not only the one it was armed under.
                    let reads = |h: &BlockId| {
                        index_of.get(h).is_some_and(|&hi| {
                            live.at[hi].first().is_some_and(|l| holders.iter().any(|n| l.contains(n)))
                        })
                    };
                    if let Some(head) = chain.iter().rev().find(|h| reads(h)) {
                        disarm_at = ensure_body_ends(func, &index_of, *head);
                    }
                }
                if disarm_at.is_empty() {
                    marks.push(Mark {
                        at: MarkAt::In { block: bi, at: len, late: true },
                        kind: MarkKind::Disarm { slot: slot(v, name) },
                    });
                } else {
                    for end in disarm_at {
                        let mark = Mark {
                            at: MarkAt::In { block: end, at: func.blocks[end].statements.len(), late: true },
                            kind: MarkKind::Disarm { slot: slot(v, name) },
                        };
                        if !marks.contains(&mark) {
                            marks.push(mark);
                        }
                    }
                }
                arm.remove(&v);
            }
        }
        exit_arm[bi] = arm;
    }

    // Each edge hands the successor what it armed. A slot the successor
    // doesn't keep is disarmed on the edge; one it keeps under a name some way
    // in didn't arm is armed on entry.
    let mut need: Vec<BTreeSet<Value>> = vec![BTreeSet::new(); n];
    for p in 0..n {
        if entry_arm[p].is_none() || cleanup[p] {
            continue;
        }
        for &b in &sh.succs[p] {
            if cleanup[b] {
                continue;
            }
            let Some(earm) = &entry_arm[b] else { continue };
            for (v, name) in &exit_arm[p] {
                if earm.get(v) != Some(name) {
                    marks.push(Mark {
                        at: MarkAt::Edge { from: ids[p], to: ids[b] },
                        kind: MarkKind::Disarm { slot: slot(*v, *name) },
                    });
                }
            }
            for (v, name) in earm {
                if exit_arm[p].get(v) != Some(name) {
                    need[b].insert(*v);
                }
            }
        }
    }
    for b in 0..n {
        let Some(earm) = &entry_arm[b] else { continue };
        let first = func.blocks[b]
            .statements
            .iter()
            .take_while(|s| matches!(s.kind, MirStmtKind::Phi { .. }))
            .count();
        for (v, name) in earm {
            if b == 0 || need[b].contains(v) {
                let guard = flags.of(entries[b].as_ref().and_then(|e| e.guard.get(v).copied()));
                marks.push(Mark {
                    at: MarkAt::In { block: b, at: first, late: false },
                    kind: MarkKind::Arm { slot: slot(*v, *name), name: *name, made: v.made(), guard },
                });
            }
        }
    }
    marks
}

/// The `Fill`-made values something has read since they were made, on every
/// path into each block. Read means finished: nothing reads a value still
/// being built.
fn read_since_made(
    func: &MirFunction,
    facts: &Facts,
    sh: &Shape,
    live: &Live,
    entries: &[Option<State>],
    kills: &Kills,
) -> Vec<BTreeSet<Value>> {
    let n = func.blocks.len();
    if !facts.events.iter().flatten().flatten().any(|e| matches!(e, Event::Fill(_))) {
        return vec![BTreeSet::new(); n];
    }
    // `None` until a way in is seen: the meet is an intersection.
    let mut read_in: Vec<Option<BTreeSet<Value>>> = vec![None; n];
    let mut read_out: Vec<Option<BTreeSet<Value>>> = vec![None; n];
    if n > 0 {
        read_in[sh.rpo[0]] = Some(BTreeSet::new());
    }
    let mut changed = true;
    let mut rounds = 0;
    while changed && rounds < 200 {
        changed = false;
        rounds += 1;
        for &bi in &sh.rpo {
            let Some(entry) = &entries[bi] else { continue };
            let mut meet: Option<BTreeSet<Value>> = read_in[bi].clone().filter(|_| bi == sh.rpo[0]);
            for &p in &sh.preds[bi] {
                if let Some(out) = &read_out[p] {
                    meet = Some(match meet {
                        None => out.clone(),
                        Some(m) => m.intersection(out).copied().collect(),
                    });
                }
            }
            let Some(start) = meet else { continue };
            read_in[bi] = Some(start.clone());
            let mut read = start;
            let mut st = entry.clone();
            let len = func.blocks[bi].statements.len();
            for si in 0..len {
                if is_phi(func, bi, si) {
                    continue;
                }
                note_reads(&st, &mut read, &facts.reads[bi][si]);
                apply(&mut st, &facts.moved_parts, &facts.events[bi][si], bi, si, &live.at[bi][si + 1], &mut HashSet::new());
                forget_made(&mut read, &facts.events[bi][si], bi, si);
                killed_at(&mut st, kills, bi, si);
            }
            note_reads(&st, &mut read, &facts.terminator_reads[bi]);
            if read_out[bi].as_ref() != Some(&read) {
                read_out[bi] = Some(read);
                changed = true;
            }
        }
    }
    // Unsettled, the sets may still claim reads some path lacks: claim none.
    if changed {
        return vec![BTreeSet::new(); n];
    }
    read_in.into_iter().map(Option::unwrap_or_default).collect()
}

/// Whether the value a `Fill` made gets the rest of its fields stored with
/// nothing that can panic in between: a wrapper's tag and payload, a tuple
/// whose elements were evaluated first. Followed through straight-line
/// blocks until something reads the value; a branch or a join first and the
/// answer is no.
fn stored_quietly(func: &MirFunction, facts: &Facts, sh: &Shape, v: Value) -> bool {
    let name = v.name;
    let (mut bi, mut from) = (v.block as usize, v.at as usize + 1);
    let mut loud = false;
    let mut seen: BTreeSet<usize> = BTreeSet::new();
    loop {
        let block = &func.blocks[bi];
        for si in from..block.statements.len() {
            if facts.reads[bi][si].contains(&name) {
                return true;
            }
            if facts.events[bi][si].iter().any(|e| matches!(e, Event::Fill(m) if *m == name)) {
                if loud {
                    return false;
                }
                continue;
            }
            loud |= !quiet(&block.statements[si]);
        }
        if facts.terminator_reads[bi].contains(&name) {
            return true;
        }
        match block.terminator.kind {
            MirTerminatorKind::Return { .. } | MirTerminatorKind::CleanupReturn { .. } => return true,
            MirTerminatorKind::Goto { .. }
                if sh.succs[bi].len() == 1 && sh.preds[sh.succs[bi][0]].len() == 1 && seen.insert(bi) =>
            {
                bi = sh.succs[bi][0];
                from = 0;
            }
            _ => return false,
        }
    }
}

/// A statement that can't panic.
fn quiet(stmt: &MirStmt) -> bool {
    use crate::MirRValue;
    match &stmt.kind {
        MirStmtKind::Assign { rvalue, .. } => matches!(
            rvalue,
            MirRValue::Use(_) | MirRValue::Ref(_) | MirRValue::Field { .. } | MirRValue::EnumTag { .. }
        ),
        MirStmtKind::Store { .. }
        | MirStmtKind::RcInc { .. }
        | MirStmtKind::RcIncContents { .. }
        | MirStmtKind::Phi { .. }
        | MirStmtKind::ZeroAggregate { .. }
        | MirStmtKind::UnwindArm { .. }
        | MirStmtKind::UnwindDisarm { .. } => true,
        _ => false,
    }
}

/// Every value the names a statement reads might hold.
fn note_reads(st: &State, read: &mut BTreeSet<Value>, names: &[LocalId]) {
    for name in names {
        read.extend(st.binds(*name).into_iter().filter_map(Bind::value));
    }
}

/// A value made again (a loop's next turn) starts over unread.
fn forget_made(read: &mut BTreeSet<Value>, events: &[Event], bi: usize, si: usize) {
    for e in events {
        read.remove(&Value { block: bi as u32, at: si as u32, name: e.name() });
    }
}

/// Where each statement a pass planned against now sits, once unwind marks
/// went in ahead of it.
pub struct Shifted {
    at: Vec<Vec<usize>>,
}

impl Shifted {
    /// The index that is "before statement `at`" in the planned blocks, after
    /// any marks placed there.
    pub fn at(&self, block: usize, at: usize) -> usize {
        self.at[block].get(at).copied().unwrap_or(at)
    }

    /// Put each in-block release's statements where the plan placed it:
    /// `(block, at, statements)`, in the order they should run when several
    /// share a spot. One after the block's last statement goes at its end,
    /// after every mark.
    pub fn insert_releases(&self, func: &mut MirFunction, releases: Vec<(usize, usize, Vec<MirStmt>)>) {
        let (ends, inside): (Vec<_>, Vec<_>) =
            releases.into_iter().partition(|(block, at, _)| *at + 1 >= self.at[*block].len());
        for (block, _, stmts) in ends {
            func.blocks[block].statements.extend(stmts);
        }
        // Back to front, so every index still means what the plan said, and
        // releases sharing a spot keep their order.
        let mut inside: Vec<(usize, (usize, usize, Vec<MirStmt>))> = inside.into_iter().enumerate().collect();
        inside.sort_by_key(|(i, (block, at, _))| (*block, *at, *i));
        for (_, (block, at, stmts)) in inside.into_iter().rev() {
            let at = self.at(block, at);
            func.blocks[block].statements.splice(at..at, stmts);
        }
    }
}

/// The first unwind slot no statement in `func` uses yet.
pub fn next_unwind_slot(func: &MirFunction) -> u32 {
    func.blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .filter_map(|s| match &s.kind {
            MirStmtKind::UnwindArm { slot, .. } | MirStmtKind::UnwindDisarm { slot } => Some(*slot + 1),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

/// An edge and the statements that go on it.
pub type EdgeStmts = Vec<(BlockId, BlockId, Vec<MirStmt>)>;

/// Turn a plan's unwind marks into statements and put the in-block ones in.
///
/// `release(func, name, made)` is the pass's own release of what `name` holds,
/// the statements it would place at a release under that name. Run against the
/// blocks as planned, before the pass inserts anything of its own; the pass
/// then places its in-block releases through the returned `Shifted`, and hands
/// the returned edge marks to `insert_on_edges` together with its own edge
/// releases, so one edge gets one block.
pub fn place_unwind(
    func: &mut MirFunction,
    marks: Vec<Mark>,
    guards: &Guards,
    release: &mut dyn FnMut(&mut MirFunction, LocalId, Option<LocalId>) -> Vec<MirStmt>,
) -> (Shifted, EdgeStmts) {
    let base = next_unwind_slot(func);
    let mut templates: BTreeMap<u32, crate::UnwindRelease> = BTreeMap::new();
    let mut in_block: Vec<Vec<(usize, bool, MirStmt)>> = vec![Vec::new(); func.blocks.len()];
    let mut edges: EdgeStmts = Vec::new();
    for m in marks {
        let stmt = match m.kind {
            MarkKind::Arm { slot, name, made, guard } => {
                let slot = base + slot;
                let release = match templates.get(&slot) {
                    Some(t) => t.clone(),
                    None => {
                        let t = crate::UnwindRelease { placeholder: name, stmts: release(func, name, made) };
                        templates.insert(slot, t.clone());
                        t
                    }
                };
                let arm = MirStmt::dummy(MirStmtKind::UnwindArm { slot, value: name, release });
                guards.wrap(guard, vec![arm]).pop().unwrap()
            }
            MarkKind::Disarm { slot } => MirStmt::dummy(MirStmtKind::UnwindDisarm { slot: base + slot }),
        };
        match m.at {
            MarkAt::In { block, at, late } => in_block[block].push((at, late, stmt)),
            MarkAt::Edge { from, to } => match edges.iter_mut().find(|(f, t, _)| *f == from && *t == to) {
                Some((_, _, all)) => all.push(stmt),
                None => edges.push((from, to, vec![stmt])),
            },
        }
    }
    let mut shifted = Vec::with_capacity(func.blocks.len());
    for (bi, mut here) in in_block.into_iter().enumerate() {
        let block = &mut func.blocks[bi];
        let len = block.statements.len();
        if here.is_empty() {
            shifted.push((0..=len).collect());
            continue;
        }
        here.sort_by_key(|(at, late, _)| (*at, *late));
        let mut here = here.into_iter().peekable();
        let mut old = std::mem::take(&mut block.statements).into_iter();
        let mut index = Vec::with_capacity(len + 1);
        let mut out: Vec<MirStmt> = Vec::with_capacity(len);
        for _ in 0..=len {
            let i = index.len();
            while let Some((_, _, st)) = here.next_if(|(at, _, _)| *at == i) {
                out.push(st);
            }
            index.push(out.len());
            if let Some(st) = old.next() {
                out.push(st);
            }
        }
        block.statements = out;
        shifted.push(index);
    }
    (Shifted { at: shifted }, edges)
}

/// Merge two lists of edge statements, one entry per edge, `first`'s
/// statements ahead.
pub fn merge_edges(first: EdgeStmts, then: EdgeStmts) -> EdgeStmts {
    let mut out = first;
    for (from, to, stmts) in then {
        match out.iter_mut().find(|(f, t, _)| *f == from && *t == to) {
            Some((_, _, all)) => all.extend(stmts),
            None => out.push((from, to, stmts)),
        }
    }
    out
}

/// Put each edge's releases on its edge: at the top of the successor when this
/// is the only way into it, and otherwise in a new block between the two, so
/// the release runs on this edge and no other.
pub fn insert_on_edges(func: &mut MirFunction, edges: Vec<(BlockId, BlockId, Vec<MirStmt>)>) {
    if edges.is_empty() {
        return;
    }
    let preds = cfg::predecessors(func);
    let mut next_id = func.blocks.iter().map(|b| b.id.0).max().unwrap_or(0) + 1;
    // One edge can carry several releases; they go in one block.
    let mut merged: Vec<(BlockId, BlockId, Vec<MirStmt>)> = Vec::new();
    for (from, to, stmts) in edges {
        match merged.iter_mut().find(|(f, t, _)| *f == from && *t == to) {
            Some((_, _, all)) => all.extend(stmts),
            None => merged.push((from, to, stmts)),
        }
    }
    for (from, to, releases) in merged {
        let only_way_in = preds
            .get(&to)
            .is_some_and(|ps| ps.iter().all(|p| *p == from));
        let span = func
            .blocks
            .iter()
            .find(|b| b.id == from)
            .map(|b| b.terminator.span)
            .unwrap_or(crate::Span::new(0, 0));
        // The only way out of `from`: its end is this edge. A `goto` reads
        // nothing, so the release can sit right before it.
        let only_way_out = func.blocks.iter().find(|b| b.id == from).is_some_and(|b| {
            matches!(b.terminator.kind, MirTerminatorKind::Goto { .. })
        });
        if only_way_out {
            let Some(block) = func.blocks.iter_mut().find(|b| b.id == from) else { continue };
            block.statements.extend(releases);
            continue;
        }
        if only_way_in {
            let Some(block) = func.blocks.iter_mut().find(|b| b.id == to) else { continue };
            let at = block.statements.iter().take_while(|s| matches!(s.kind, MirStmtKind::Phi { .. })).count();
            block.statements.splice(at..at, releases);
            continue;
        }
        let between = BlockId(next_id);
        next_id += 1;
        if let Some(block) = func.blocks.iter_mut().find(|b| b.id == from) {
            retarget(&mut block.terminator, to, between);
        }
        if let Some(block) = func.blocks.iter_mut().find(|b| b.id == to) {
            for stmt in &mut block.statements {
                if let MirStmtKind::Phi { args, .. } = &mut stmt.kind {
                    for (pred, _) in args.iter_mut() {
                        if *pred == from {
                            *pred = between;
                        }
                    }
                }
            }
        }
        func.blocks.push(MirBlock {
            id: between,
            statements: releases,
            terminator: MirTerminator::new(MirTerminatorKind::Goto { target: to }, span),
        });
    }
}

// ─── Drop flags ────────────────────────────────────────────
//
// A value that is ours on some paths into a join and not on others, and still
// needed past it, can't be released by a statement that runs on every path.
// `f() catch e => Vec.new()` holds the result's vector on one side, which the
// result frees, and a fresh vector on the other, which nothing did (#1636). The
// plan gives each such join a flag: set on each way in to whether the value is
// ours there, and every release or unwind arm of it from there on runs under
// it. A pass places them like any other release, through `Guards::wrap`, and
// calls `Guards::finish` last, which turns each guarded group into a branch.

/// One bool local per flag of a plan.
pub struct Guards {
    flags: Vec<LocalId>,
    plan: Vec<Guard>,
}

impl Guards {
    /// A local for each of the plan's flags.
    pub fn new(func: &mut MirFunction, plan: &Plan) -> Guards {
        let mut next = func.locals.iter().map(|l| l.id.0).max().map_or(0, |m| m + 1);
        let flags = plan
            .guards
            .iter()
            .map(|_| {
                let id = LocalId(next);
                next += 1;
                func.locals.push(crate::MirLocal { id, name: None, ty: crate::MirType::Bool, is_param: false });
                id
            })
            .collect();
        Guards { flags, plan: plan.guards.clone() }
    }

    /// `stmts` as they run under `guard`.
    /// `stmts` run only where none of the flags in `unless` is set: a fresh
    /// local takes `!(f1 | f2 | ...)` just ahead of them.
    pub fn wrap_unless(&self, func: &mut MirFunction, unless: &[usize], stmts: Vec<MirStmt>) -> Vec<MirStmt> {
        let Some((&first, rest)) = unless.split_first() else { return stmts };
        if stmts.is_empty() {
            return stmts;
        }
        let none = LocalId(func.locals.iter().map(|l| l.id.0).max().map_or(0, |m| m + 1));
        func.locals.push(crate::MirLocal { id: none, name: None, ty: crate::MirType::Bool, is_param: false });
        let set = |rvalue| MirStmt::dummy(MirStmtKind::Assign { dst: none, rvalue });
        let mut out = vec![set(crate::MirRValue::Use(crate::MirOperand::Local(self.flags[first])))];
        out.extend(rest.iter().map(|&g| {
            set(crate::MirRValue::BinaryOp {
                op: crate::BinOp::Or,
                left: crate::MirOperand::Local(none),
                right: crate::MirOperand::Local(self.flags[g]),
            })
        }));
        out.push(set(crate::MirRValue::UnaryOp { op: crate::UnaryOp::Not, operand: crate::MirOperand::Local(none) }));
        out.push(MirStmt::dummy(MirStmtKind::Guarded { flag: none, body: stmts }));
        out
    }

    pub fn wrap(&self, guard: Option<usize>, stmts: Vec<MirStmt>) -> Vec<MirStmt> {
        match guard {
            Some(g) if !stmts.is_empty() => {
                vec![MirStmt::dummy(MirStmtKind::Guarded { flag: self.flags[g], body: stmts })]
            }
            _ => stmts,
        }
    }

    /// Each flag's setting on each way into its join, to go on the edges after
    /// everything else there: a release on a loop's back edge reads the turn
    /// that is ending. A flag copied from another flag set on the same edge
    /// reads it before either changes.
    pub fn edges(&self, func: &mut MirFunction) -> EdgeStmts {
        let mut by_edge: BTreeMap<(BlockId, BlockId), Vec<(LocalId, FlagIn)>> = BTreeMap::new();
        for (g, guard) in self.plan.iter().enumerate() {
            for (from, src) in &guard.ins {
                by_edge.entry((*from, guard.block)).or_default().push((self.flags[g], *src));
            }
        }
        let mut next = func.locals.iter().map(|l| l.id.0).max().map_or(0, |m| m + 1);
        let mut out = EdgeStmts::new();
        for ((from, to), sets) in by_edge {
            let written: BTreeSet<LocalId> = sets.iter().map(|(f, _)| *f).collect();
            let mut stmts = Vec::new();
            let mut sources: Vec<MirOperand> = Vec::new();
            for (_, src) in &sets {
                sources.push(match *src {
                    FlagIn::Yes => MirOperand::Constant(crate::MirConst::Bool(true)),
                    FlagIn::No => MirOperand::Constant(crate::MirConst::Bool(false)),
                    FlagIn::Same(h) if !written.contains(&self.flags[h]) => MirOperand::Local(self.flags[h]),
                    FlagIn::Same(h) => {
                        let tmp = LocalId(next);
                        next += 1;
                        func.locals.push(crate::MirLocal {
                            id: tmp,
                            name: None,
                            ty: crate::MirType::Bool,
                            is_param: false,
                        });
                        stmts.push(MirStmt::dummy(MirStmtKind::Assign {
                            dst: tmp,
                            rvalue: crate::MirRValue::Use(MirOperand::Local(self.flags[h])),
                        }));
                        MirOperand::Local(tmp)
                    }
                });
            }
            for ((f, _), src) in sets.iter().zip(sources) {
                stmts.push(MirStmt::dummy(MirStmtKind::Assign { dst: *f, rvalue: crate::MirRValue::Use(src) }));
            }
            out.push((from, to, stmts));
        }
        out
    }

    /// Start every flag unset, then split each block around its guarded
    /// groups. Run after the pass placed everything, edges included.
    pub fn finish(&self, func: &mut MirFunction) {
        if self.flags.is_empty() || func.blocks.is_empty() {
            return;
        }
        let init = self.flags.iter().map(|f| {
            MirStmt::dummy(MirStmtKind::Assign {
                dst: *f,
                rvalue: crate::MirRValue::Use(MirOperand::Constant(crate::MirConst::Bool(false))),
            })
        });
        func.blocks[0].statements.splice(0..0, init);
        split_guarded(func);
    }
}

/// `head; if flag { body }; tail` becomes three blocks: the head branches on
/// the flag to the body, and both reach the tail, which ends the way the
/// block did.
fn split_guarded(func: &mut MirFunction) {
    let mut next_id = func.blocks.iter().map(|b| b.id.0).max().unwrap_or(0) + 1;
    let mut bi = 0;
    while bi < func.blocks.len() {
        let Some(at) =
            func.blocks[bi].statements.iter().position(|s| matches!(s.kind, MirStmtKind::Guarded { .. }))
        else {
            bi += 1;
            continue;
        };
        let tail = func.blocks[bi].statements.split_off(at + 1);
        let Some(MirStmt { kind: MirStmtKind::Guarded { flag, body }, .. }) = func.blocks[bi].statements.pop()
        else {
            unreachable!()
        };
        let (run, rest) = (BlockId(next_id), BlockId(next_id + 1));
        next_id += 2;
        let head = func.blocks[bi].id;
        let span = func.blocks[bi].terminator.span;
        let term = std::mem::replace(
            &mut func.blocks[bi].terminator,
            MirTerminator::new(
                MirTerminatorKind::Branch { cond: MirOperand::Local(flag), then_block: run, else_block: rest },
                span,
            ),
        );
        // The tail is where the block's successors are reached from now.
        for succ in cfg::successors(&term) {
            if let Some(block) = func.blocks.iter_mut().find(|b| b.id == succ) {
                for stmt in &mut block.statements {
                    if let MirStmtKind::Phi { args, .. } = &mut stmt.kind {
                        for (pred, _) in args.iter_mut() {
                            if *pred == head {
                                *pred = rest;
                            }
                        }
                    }
                }
            }
        }
        func.blocks.push(MirBlock {
            id: run,
            statements: body,
            terminator: MirTerminator::new(MirTerminatorKind::Goto { target: rest }, span),
        });
        func.blocks.push(MirBlock { id: rest, statements: tail, terminator: term });
        bi += 1;
    }
}

/// Point every arm of `term` that goes to `old` at `new`.
fn retarget(term: &mut MirTerminator, old: BlockId, new: BlockId) {
    let swap = |b: &mut BlockId| {
        if *b == old {
            *b = new;
        }
    };
    match &mut term.kind {
        MirTerminatorKind::Goto { target } => swap(target),
        MirTerminatorKind::Branch { then_block, else_block, .. } => {
            swap(then_block);
            swap(else_block);
        }
        MirTerminatorKind::Switch { cases, default, .. } => {
            cases.iter_mut().for_each(|(_, b)| swap(b));
            swap(default);
        }
        MirTerminatorKind::CleanupReturn { cleanup_chain, .. } => cleanup_chain.iter_mut().for_each(swap),
        MirTerminatorKind::Return { .. } | MirTerminatorKind::Unreachable => {}
    }
}

