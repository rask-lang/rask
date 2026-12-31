// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! What a function does with a rack a caller hands it by `take`: frees it,
//! keeps it somewhere that outlives the call, or hands it back.
//!
//! A caller's links into a rack die when the rack's nodes are freed. Handing
//! the rack to `close_all(take v)` frees it when `close_all` returns, so the
//! caller's links are dead after the call. Handing it to `Pool.new(take r)`,
//! which stores it in the `Pool` it returns, frees nothing: the links stay
//! good for as long as the pool lives.
//!
//! ```text
//! func close_all(take v: Vec<Rack<Conn>>) { … }       // frees: links die
//! func Pool.new(take r: Rack<Conn>) -> Pool { return Pool(r) }   // returns it
//! ```
//!
//! Each body is followed from the parameter through every local that may
//! hold the rack. A path frees it when it drops one of those locals, hands
//! it to a call that frees it, or ends with one still held and not returned.
//! A path that stores it where the caller can see it, or into a container
//! or callee that keeps it, gives it away. When it's unclear, the answer is
//! "frees": a link the caller can no longer read is the safe mistake.

use crate::FuncId;
use std::collections::{BTreeSet, HashMap};

use rask_ast::ty::ParamMode;

use crate::analysis::{cfg, uses};
use crate::check::{keeps_arg, Modes};
use crate::{BlockId, LocalId, MirFunction, MirRValue, MirStmt, MirStmtKind, MirTerminatorKind, MirType};

/// Per function, per parameter: what the body does with a rack handed to it.
#[derive(Default)]
pub struct RackFlow {
    /// The rack is, or may be, freed before the call returns.
    pub frees: HashMap<FuncId, Vec<bool>>,
    /// The rack may come back in the return value.
    pub returns: HashMap<FuncId, Vec<bool>>,
    /// Where in the return value it comes back.
    pub comes_back: HashMap<FuncId, Vec<Back>>,
}

/// Where in a function's return value a rack handed to it comes back.
/// Answers only widen, toward `Anywhere`, so a recursive function settles.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Back {
    /// Not yet seen to come back.
    #[default]
    Nowhere,
    /// Stored at these byte ranges: `return Pool(racks: w)` puts `w` at the
    /// field.
    At(BTreeSet<(u32, u32)>),
    /// The return value is the argument itself, unchanged: what it holds at
    /// each byte, the return value holds at the same byte.
    Itself,
    Anywhere,
}

impl Back {
    /// Past this many ranges a recursive builder may be nesting without
    /// end; the answer becomes `Anywhere`.
    const MAX_RANGES: usize = 16;

    fn join(&self, other: &Back) -> Back {
        match (self, other) {
            (Back::Nowhere, b) | (b, Back::Nowhere) => b.clone(),
            (Back::At(a), Back::At(b)) => {
                let all: BTreeSet<(u32, u32)> = a.union(b).copied().collect();
                if all.len() > Self::MAX_RANGES { Back::Anywhere } else { Back::At(all) }
            }
            (Back::Itself, Back::Itself) => Back::Itself,
            _ => Back::Anywhere,
        }
    }
}

impl RackFlow {
    /// Does `func` free the rack handed to it as argument `i`? `None` for a
    /// function with no body to follow.
    pub fn frees(&self, func: FuncId, i: usize) -> Option<bool> {
        self.frees.get(&func).map(|f| f.get(i).copied().unwrap_or(true))
    }

    /// May the rack handed to `func` as argument `i` come back in its
    /// return value?
    pub fn returns(&self, func: FuncId, i: usize) -> bool {
        self.returns.get(&func).is_some_and(|r| r.get(i) == Some(&true))
    }

    /// Where in `func`'s return value the rack handed to it as argument `i`
    /// comes back. `Anywhere` for a function with no body to follow.
    pub fn comes_back(&self, func: FuncId, i: usize) -> Back {
        self.comes_back.get(&func).and_then(|r| r.get(i)).cloned().unwrap_or(Back::Anywhere)
    }
}

/// Follow every `take` rack parameter, until no answer changes. Every answer
/// starts at "keeps it" and only moves to "frees", so a recursive function
/// settles.
pub(super) fn rack_flow_of(
    fns: &[MirFunction],
    rack_params: &HashMap<FuncId, Vec<bool>>,
    deleting: &HashMap<FuncId, Vec<bool>>,
    modes: &Modes,
) -> RackFlow {
    let bodies: Vec<&MirFunction> = fns.iter().filter(|f| !f.blocks.is_empty()).collect();
    let mut flow = RackFlow::default();
    for f in &bodies {
        flow.frees.insert(f.id, vec![false; f.params.len()]);
        flow.returns.insert(f.id, vec![false; f.params.len()]);
        flow.comes_back.insert(f.id, vec![Back::Nowhere; f.params.len()]);
    }
    let followed = |f: &MirFunction, i: usize| {
        rack_params.get(&f.id).is_some_and(|p| p.get(i) == Some(&true))
            && f.param_modes.get(i) == Some(&ParamMode::Take)
    };
    loop {
        let mut changed = false;
        for f in &bodies {
            for i in (0..f.params.len()).filter(|&i| followed(f, i)) {
                let out = follow(f, f.params[i].id, &flow, deleting, modes);
                let back = &mut flow.comes_back.get_mut(&f.id).expect("every body has an entry")[i];
                let wider = back.join(&out.back);
                if wider != *back {
                    *back = wider;
                    changed = true;
                }
                for (table, now) in [(&mut flow.frees, out.frees), (&mut flow.returns, out.returns)] {
                    let slot = &mut table.get_mut(&f.id).expect("every body has an entry")[i];
                    if now && !*slot {
                        *slot = true;
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            return flow;
        }
    }
}

#[derive(Default)]
struct Out {
    frees: bool,
    returns: bool,
    /// Where in the return value the rack comes back, once `returns`.
    back: Back,
    /// The locals it reached by a store into them, at these byte ranges.
    stored: HashMap<LocalId, BTreeSet<(u32, u32)>>,
    /// The locals that took it whole: a copy, a container it went into.
    whole: BTreeSet<LocalId>,
    /// The parameter itself, and what a callee handed back unchanged.
    same: BTreeSet<LocalId>,
    returned: BTreeSet<LocalId>,
    /// Something wrote into one of `same`, so it may come back rearranged.
    same_written: bool,
    /// A `for` body's `return out` moved it out whole.
    moved_out: bool,
}

impl Out {
    /// Where the local `v` holds the rack.
    fn placed(&self, v: LocalId) -> Back {
        if self.whole.contains(&v) {
            return Back::Anywhere;
        }
        if self.same.contains(&v) {
            return if self.same_written || self.stored.contains_key(&v) { Back::Anywhere } else { Back::Itself };
        }
        self.stored.get(&v).map_or(Back::Anywhere, |r| Back::At(r.clone()))
    }
}

/// The locals that may hold the rack here, or `None` once it was given away.
type Held = Option<BTreeSet<LocalId>>;

fn follow(func: &MirFunction, param: LocalId, flow: &RackFlow, deleting: &HashMap<FuncId, Vec<bool>>, modes: &Modes) -> Out {
    let index: HashMap<BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    let mut entry: Vec<Option<Held>> = vec![None; func.blocks.len()];
    entry[index[&func.entry_block]] = Some(Some(BTreeSet::from([param])));
    let mut out = Out { same: BTreeSet::from([param]), ..Out::default() };
    let mut work = vec![func.entry_block];
    while let Some(b) = work.pop() {
        let bi = index[&b];
        let mut held = entry[bi].clone().flatten();
        let block = &func.blocks[bi];
        for stmt in &block.statements {
            step(func, stmt, &mut held, &mut out, flow, deleting, modes);
        }
        if let Some(h) = &held {
            match &block.terminator.kind {
                MirTerminatorKind::Return { value } | MirTerminatorKind::CleanupReturn { value, .. } => {
                    if let Some(v) = value.as_ref().and_then(uses::operand_local).filter(|v| h.contains(v)) {
                        out.returns = true;
                        out.returned.insert(v);
                    } else {
                        out.frees = true;
                    }
                }
                _ => {}
            }
        }
        for s in cfg::successors(&block.terminator) {
            let Some(&si) = index.get(&s) else { continue };
            let changed = match &mut entry[si] {
                slot @ None => {
                    *slot = Some(held.clone());
                    true
                }
                Some(e) => join(e, &held),
            };
            if changed && !work.contains(&s) {
                work.push(s);
            }
        }
    }
    out.same_written = func.blocks.iter().flat_map(|b| &b.statements).any(|s| writes_into(func, s, &out.same, modes));
    // A local that took it only by stores holds it at those ranges; the
    // parameter itself is the argument; one that took it any other way,
    // or a `for` body's move out, anywhere.
    let mut back = if out.moved_out { Back::Anywhere } else { Back::Nowhere };
    for v in &out.returned {
        back = back.join(&out.placed(*v));
    }
    out.back = back;
    out
}

/// Does `stmt` write into one of `locals`: a store into it, a pointer
/// derived from it, or a call that may change it in place?
fn writes_into(func: &MirFunction, stmt: &MirStmt, locals: &BTreeSet<LocalId>, modes: &Modes) -> bool {
    let named = |op: &crate::MirOperand| uses::operand_local(op).is_some_and(|l| locals.contains(&l));
    match &stmt.kind {
        MirStmtKind::Store { addr, .. } | MirStmtKind::ArrayStore { base: addr, .. } => locals.contains(addr),
        MirStmtKind::Assign { dst, rvalue } => {
            matches!(func.local_ty(*dst), Some(MirType::Ptr | MirType::RawPtr)) && locals.iter().any(|&l| uses::rvalue_reads(rvalue, l))
        }
        MirStmtKind::Call { func: f, args, .. } => args.iter().enumerate().any(|(i, a)| {
            named(a) && !keeps_arg(modes, f, i) && !(f.shape.is_none() && modes.of(f).is_some_and(|m| m.get(i) == Some(&ParamMode::Borrow)))
        }),
        MirStmtKind::ClosureCall { args, modes: arg_modes, .. } => {
            args.iter().zip(arg_modes).any(|(a, m)| named(a) && *m == ParamMode::Mutate)
        }
        MirStmtKind::InterfaceCall { interface_object, args, .. } => locals.contains(interface_object) || args.iter().any(named),
        // A closure holding the variable's address can write it whenever it
        // runs, here or in whatever it's handed to.
        MirStmtKind::ClosureCreate { captures, .. } => captures.iter().any(|c| c.by_ref && locals.contains(&c.local_id)),
        _ => false,
    }
}

/// A rack held along any edge into a block may be held there.
fn join(into: &mut Held, from: &Held) -> bool {
    match (into.as_mut(), from) {
        (_, None) => false,
        (None, Some(f)) => {
            *into = Some(f.clone());
            true
        }
        (Some(i), Some(f)) => {
            let before = i.len();
            i.extend(f.iter().copied());
            i.len() != before
        }
    }
}

/// Could a value of this type carry a rack? A field read that comes back a
/// number is not another name for the rack.
fn could_hold(ty: Option<&MirType>) -> bool {
    !matches!(
        ty,
        Some(
            MirType::Void
                | MirType::Bool
                | MirType::I8
                | MirType::I16
                | MirType::I32
                | MirType::I64
                | MirType::I128
                | MirType::U8
                | MirType::U16
                | MirType::U32
                | MirType::U64
                | MirType::U128
                | MirType::F32
                | MirType::F64
                | MirType::Char
                | MirType::Buffer
                | MirType::FuncPtr(_)
                | MirType::Link(_)
        )
    )
}

fn step(
    func: &MirFunction,
    stmt: &MirStmt,
    held: &mut Held,
    out: &mut Out,
    flow: &RackFlow,
    deleting: &HashMap<FuncId, Vec<bool>>,
    modes: &Modes,
) {
    let Some(h) = held.as_mut() else { return };
    let has = |h: &BTreeSet<LocalId>, op: &crate::MirOperand| uses::operand_local(op).is_some_and(|l| h.contains(&l));
    // Storage this frame owns: a local the body built or a parameter it
    // took (`take p: Pool`, then `p.spare = v`), not a borrowed parameter or
    // a pointer into somebody else's value.
    let owned_here = |l: LocalId| {
        let borrowed = func.params.iter().position(|p| p.id == l).is_some_and(|i| func.param_modes.get(i) != Some(&ParamMode::Take));
        !borrowed && !matches!(func.local_ty(l), Some(MirType::Ptr | MirType::RawPtr))
    };
    let carries = |from: bool, dst: LocalId, h: &mut BTreeSet<LocalId>, out: &mut Out| {
        if from {
            out.whole.insert(dst);
            h.insert(dst);
        } else {
            h.remove(&dst);
        }
    };
    match &stmt.kind {
        MirStmtKind::Assign { dst, rvalue } => {
            let from = match rvalue {
                MirRValue::Use(op) | MirRValue::Deref(op) | MirRValue::WrapSome(op) => has(h, op),
                MirRValue::Field { base, .. } => has(h, base) && could_hold(func.local_ty(*dst)),
                _ => false,
            };
            carries(from, *dst, h, out);
        }
        MirStmtKind::Phi { dst, args } => {
            let from = args.iter().any(|(_, op)| has(h, op));
            carries(from, *dst, h, out);
        }
        MirStmtKind::Store { addr, offset, value, store_size, .. } => {
            if has(h, value) {
                if owned_here(*addr) {
                    // A struct holding it at known bytes, stored in turn,
                    // holds it at those bytes past `offset`.
                    let inner = match uses::operand_local(value).map(|v| out.placed(v)) {
                        Some(Back::At(r)) => r.iter().map(|&(o, n)| (offset.saturating_add(o), n)).collect(),
                        _ => BTreeSet::from([(*offset, *store_size)]),
                    };
                    out.stored.entry(*addr).or_default().extend(inner);
                    h.insert(*addr);
                } else {
                    *held = None;
                }
            }
        }
        MirStmtKind::ArrayStore { base: addr, value, .. } => {
            if has(h, value) {
                if owned_here(*addr) {
                    out.whole.insert(*addr);
                    h.insert(*addr);
                } else {
                    *held = None;
                }
            }
        }
        MirStmtKind::InterfaceBox { dst, value, .. } => {
            let from = has(h, value);
            carries(from, *dst, h, out);
        }
        MirStmtKind::ClosureCreate { dst, captures, .. } => {
            let from = captures.iter().any(|c| !c.by_ref && h.contains(&c.local_id));
            carries(from, *dst, h, out);
        }
        MirStmtKind::Drop { local }
        | MirStmtKind::ClosureDrop { closure: local, .. }
        | MirStmtKind::InterfaceDrop { interface_object: local, .. } => {
            if h.contains(local) {
                out.frees = true;
                *held = None;
            }
        }
        // A `for` body's `return out` moved it to this frame's caller.
        MirStmtKind::MovedOut { local } => {
            if h.contains(local) {
                out.returns = true;
                out.moved_out = true;
                *held = None;
            }
        }
        MirStmtKind::ClosureCall { dst, args, modes: arg_modes, .. } => {
            if args.iter().zip(arg_modes).any(|(a, m)| *m == ParamMode::Take && has(h, a)) {
                // A body nothing here can see.
                out.frees = true;
                *held = None;
            } else if let Some(d) = dst {
                h.remove(d);
            }
        }
        MirStmtKind::InterfaceCall { dst, interface_object, args, .. } => {
            if h.contains(interface_object) || args.iter().any(|a| has(h, a)) {
                out.frees = true;
            }
            if let (Some(h), Some(d)) = (held.as_mut(), dst) {
                h.remove(d);
            }
        }
        MirStmtKind::Call { dst, func: f, args } => {
            let arg_held = |i: usize| args.get(i).is_some_and(|a| has(h, a));
            let any_held = (0..args.len()).any(arg_held);
            // Nodes go here whatever happens to the rack after: a `clear`, a
            // `delete`, a crossing to another task, a callee that deletes.
            let kills_nodes = f.nodes_gone.is_some()
                || (arg_held(0) && (f.effects().empties || f.effects().shrinks))
                || f.func_id().and_then(|id| deleting.get(&id)).is_some_and(|d| d.iter().enumerate().any(|(i, &del)| del && arg_held(i)));
            if any_held && kills_nodes {
                out.frees = true;
            }
            let Some(given) = (0..args.len()).find(|&i| arg_held(i) && keeps_arg(modes, f, i)) else {
                if let Some(d) = dst {
                    h.remove(d);
                }
                return;
            };
            if f.shape.is_some() {
                if given == 0 {
                    out.frees = true;
                    *held = None;
                } else {
                    // Into a container: still this frame's if the container is.
                    let into = args.first().and_then(uses::operand_local).filter(|&r| owned_here(r));
                    match into {
                        Some(r) => {
                            out.whole.insert(r);
                            h.insert(r);
                        }
                        None => *held = None,
                    }
                    if let (Some(h), Some(d)) = (held.as_mut(), dst) {
                        h.remove(d);
                    }
                }
                return;
            }
            match f.func_id().and_then(|id| flow.frees(id, given)) {
                Some(false) => {
                    let id = f.func_id().filter(|&id| flow.returns(id, given));
                    *held = match (dst, id) {
                        (Some(d), Some(id)) => {
                            let arg = args.get(given).and_then(uses::operand_local);
                            match (flow.comes_back(id, given), arg.map(|a| out.placed(a))) {
                                // Not seen to come back yet: a later pass
                                // of the fixpoint says where.
                                (Back::Nowhere, _) => Some(BTreeSet::new()),
                                (Back::At(r), _) => {
                                    out.stored.entry(*d).or_default().extend(r);
                                    Some(BTreeSet::from([*d]))
                                }
                                (Back::Itself, Some(Back::Itself)) => {
                                    out.same.insert(*d);
                                    Some(BTreeSet::from([*d]))
                                }
                                (Back::Itself, Some(Back::At(r))) => {
                                    out.stored.entry(*d).or_default().extend(r);
                                    Some(BTreeSet::from([*d]))
                                }
                                _ => {
                                    out.whole.insert(*d);
                                    Some(BTreeSet::from([*d]))
                                }
                            }
                        }
                        _ => None,
                    };
                }
                // Freed by the callee, or by a body nothing here can see.
                Some(true) | None => {
                    out.frees = true;
                    *held = None;
                }
            }
        }
        _ => {
            if let Some(d) = uses::stmt_def(stmt) {
                h.remove(&d);
            }
        }
    }
}
