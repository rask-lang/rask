// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Field views on MIR (mem.borrowing/S1, S3, S5).
//!
//! A field read that isn't Copy is a view: it reads storage the struct still
//! holds. Lowering lists the locals holding one (`MirFunction::views`).
//! A view goes wrong three ways:
//! - the field is written over or emptied with `take`, and the view is read
//!   after: it reads what the write freed;
//! - it is handed to something that keeps it: one value, two owners;
//! - a view into a borrowed parameter is returned.
//!
//! `let old = p.f` followed by a refill that always runs is a move, not a
//! view: lowering reads that field with `rask_field_take`, so it is never
//! listed here.

use crate::FuncId;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use rask_ast::ty::ParamMode;
use rask_ast::{Span, Target};

mod limits;
mod at_once;
mod graph;
pub use graph::Edges;
mod tasks;
mod exclusive;
mod deleting;
pub(crate) mod rack_flow;
mod dead_links;
mod node_writes;
mod pointers;
pub use at_once::AtOnce;

use super::error::KeptWhole;
use super::{keeps_arg, Finding, Modes};
use crate::analysis::{cfg, uses};
use crate::MirType;
use crate::operand::BinOp;
use crate::{
    BlockId, ClosureCapture, FieldAccess, LocalId, ViewKind, MirConst, MirFunction, MirOperand, MirRValue, MirStmt, MirStmtKind,
    MirTerminatorKind,
};

/// Bytes `[off, off + len)` of what `root` holds or points at. A `len` of
/// `u32::MAX` runs to the end.
///
/// `block` names the boxes followed to reach the bytes: the byte of the
/// pointer in `root`, then the byte of the next pointer in the block that
/// one leads to, and so on (a `Heap`'s payload, a box in a box's payload).
/// `off` counts from the start of the last block. Without it `(*hb).n` and
/// the box's own pointer both sat at offset 0 or 8 of `hb`, so a read of
/// the payload after `mut c = *hb` was caught only when the field happened
/// to share the pointer's offset (#2784); with one step only, a box inside
/// a box had nowhere to put its payload (#2888).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Region {
    root: LocalId,
    block: Blocks,
    off: u32,
    len: u32,
}

/// The pointers followed from a root, each a byte offset in the block the
/// one before it led to. Past `DEPTH` boxes the last block stands for
/// everything deeper (see `Frame::past`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Blocks {
    depth: u8,
    at: [u32; Blocks::DEPTH],
}

impl Blocks {
    const DEPTH: usize = 4;
    const NONE: Blocks = Blocks { depth: 0, at: [0; Blocks::DEPTH] };

    fn is_none(self) -> bool {
        self.depth == 0
    }

    fn steps(&self) -> &[u32] {
        &self.at[..self.depth as usize]
    }

    fn first(self) -> Option<u32> {
        self.steps().first().copied()
    }

    /// One box further, through the pointer at byte `s` of the last block;
    /// `None` when already `DEPTH` deep.
    fn then(self, s: u32) -> Option<Blocks> {
        let d = self.depth as usize;
        (d < Blocks::DEPTH).then(|| {
            let mut b = self;
            b.at[d] = s;
            b.depth += 1;
            b
        })
    }

    /// `self`, counted from a value that sits at byte `by` of the last
    /// block of `base`: what a callee reached through its parameter, seen
    /// from the caller. `None` when the two don't fit in `DEPTH`.
    fn after(self, base: Blocks, by: u32) -> Option<Blocks> {
        let mut out = base;
        for (i, &s) in self.steps().iter().enumerate() {
            out = out.then(if i == 0 { by.saturating_add(s) } else { s })?;
        }
        Some(out)
    }
}

impl Region {
    fn new(root: LocalId, off: u32, len: u32) -> Region {
        Region { root, block: Blocks::NONE, off, len }
    }

    /// Bytes `[off, off + len)` of `block` in a value whose own bytes are
    /// `self`: a capture's bytes as a sequence loop's body saw them, placed
    /// where the enclosing frame keeps that capture. Bytes in a box the
    /// value holds sit in the block of the box at that byte of `self`.
    fn inner(self, block: Blocks, off: u32, len: u32) -> Region {
        if block.is_none() {
            return Region {
                off: self.off.saturating_add(off),
                len: if self.len == u32::MAX || len == u32::MAX { len } else { len.min(self.len.saturating_sub(off)) },
                ..self
            };
        }
        match block.after(self.block, self.off).filter(|_| self.len != u32::MAX) {
            Some(block) => Region { block, off, len, ..self },
            None => Region { len: u32::MAX, ..self },
        }
    }

    fn holds_byte(self, at: u32) -> bool {
        self.off <= at && at < self.off.saturating_add(self.len)
    }

    /// Reaching the pointer a block hangs off reaches the block: giving
    /// `hb` away or writing a new box over it covers the payload too, and
    /// so does `*hh = …` over a box `**hh` follows.
    fn overlaps(self, other: Region) -> bool {
        let (a, b) = (self.block.steps(), other.block.steps());
        self.root == other.root
            && if a == b {
                self.off < other.off.saturating_add(other.len) && other.off < self.off.saturating_add(self.len)
            } else if b.starts_with(a) {
                self.holds_byte(b[a.len()])
            } else if a.starts_with(b) {
                other.holds_byte(a[b.len()])
            } else {
                false
            }
    }

    /// Every byte of `other` lies inside `self`.
    fn covers(self, other: Region) -> bool {
        let (a, b) = (self.block.steps(), other.block.steps());
        self.root == other.root
            && if a == b {
                self.off <= other.off && other.off.saturating_add(other.len) <= self.off.saturating_add(self.len)
            } else if b.starts_with(a) {
                self.holds_byte(b[a.len()])
            } else {
                false
            }
    }
}

/// Where a local points, or what part of a variable it holds: the root
/// variable, the byte offset in it, and whether an index moved it by an
/// amount only known at run time.
#[derive(Clone, Copy, Debug)]
struct Place {
    root: LocalId,
    off: u32,
    /// The bytes it covers, when it is a field read.
    len: u32,
    dynamic: bool,
    /// Where the bytes of a `dynamic` place must end: the end of the array
    /// the unknown index went into (`s.rows[i].y` stays inside `s.rows`).
    /// `u32::MAX` when nothing bounds it.
    end: u32,
    /// The local holds bytes copied out of the root (a pointer, a number),
    /// not an address into it.
    loaded: bool,
    /// Reached through these pointers (`w.h.body` with `h` a `Heap`): the
    /// bytes live in another block, and `off` counts from its start (see
    /// `Region`).
    block: Blocks,
    /// Went past a pointer without knowing which box it reached: one
    /// picked by an index only known at run time (`h.hs[i].v`), or one
    /// deeper than `Blocks` follows. It stands for the bytes of the
    /// pointers it may have gone through, which hold everything behind
    /// them, so a field or an index past it doesn't move it.
    opaque: bool,
}

impl Place {
    /// The bytes `[off, off + len)` from here, or here itself when
    /// `opaque`.
    fn at(self, off: u32, len: u32) -> Place {
        if self.opaque {
            return self;
        }
        Place { off: self.off.saturating_add(off), len, ..self }
    }

    /// Known to be these exact bytes: not past an index only known at run
    /// time, nor past a pointer it couldn't follow. Only such a place is
    /// ever surely filled, or taken or handed on whole.
    fn exact(&self) -> bool {
        !self.dynamic && !self.opaque
    }

    fn through(&self) -> bool {
        !self.block.is_none()
    }

    fn region(&self) -> Region {
        Region { root: self.root, block: self.block, off: self.off, len: self.extent() }
    }
}

impl Place {
    /// The bytes it may cover, from `off`.
    fn extent(self) -> u32 {
        match (self.dynamic, self.end) {
            (false, _) => self.len,
            (true, u32::MAX) => u32::MAX,
            (true, end) => end.saturating_sub(self.off),
        }
    }

    /// The same place moved by an amount only known at run time. It
    /// stays inside what it was already confined to, or inside its own
    /// bytes when their size is known.
    fn unknown_index(self) -> Place {
        if self.opaque {
            return self;
        }
        let end = match (self.dynamic, self.len) {
            (true, _) => self.end,
            (false, u32::MAX) => u32::MAX,
            (false, len) => self.off.saturating_add(len),
        };
        Place { len: u32::MAX, dynamic: true, end, ..self }
    }
}

/// What a write changes in the bytes it reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Wrote {
    /// The bytes themselves.
    Bytes,
    /// The elements of the container held there.
    Elements,
    /// The size or order of the container held there, with the word for it
    /// ("grow", "reorder").
    Size(&'static str),
    /// Bytes inside one of the elements of the container held there, which
    /// frees nothing (`with v[0] as e { e += 1 }`). Only code running at
    /// the same time cares (conc.async/B2).
    ElementBytes,
    /// Bytes surely given a new value, which puts back what was moved out
    /// of them. Every such write is also a `Bytes` one.
    Fills,
}

/// Whether a write is counted where it may land or only where it surely
/// does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reach {
    May,
    Sure,
}

/// What a function's write reaches the caller through.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Through {
    /// The parameter at this position.
    Param(usize),
    /// A closure body's by-reference capture, by its offset in the
    /// environment: a write there lands in the variable the closure was
    /// built over (`let wipe = || { self.log = Vec.new() }`).
    Capture(u32),
}

/// What each function writes over in what its parameters or captures point
/// at, by name: the way in, the bytes, and what the write changes there.
pub type Replaces = HashMap<FuncId, BTreeSet<(Through, Blocks, u32, u32, Wrote)>>;

/// What each function reads of what its parameters or captures point at:
/// the way in and the bytes.
pub type Reads = HashMap<FuncId, BTreeSet<(Through, Blocks, u32, u32)>>;

/// The call a resize happened inside.
pub enum Via {
    /// A function with a body here.
    Body(FuncId),
    /// An interface method, by name.
    Method(String),
}

impl Via {
    pub fn name(self, modes: &Modes) -> String {
        match self {
            Via::Body(id) => modes.name(id),
            Via::Method(m) => m,
        }
    }
}

/// What the view check knows of the functions a body calls.
pub struct Program {
    pub replaces: Replaces,
    pub reads: Reads,
    /// The functions with a body here. A call to anything else reads its
    /// arguments whole.
    pub bodies: HashSet<FuncId>,
    /// Methods: their first parameter is `self`. A `take self` method
    /// called on a field consumes that part of its owner, which is no
    /// second owner (`self.conn.close()`).
    pub receivers: HashSet<FuncId>,
    /// The function parameters each function may run at once.
    pub at_once: AtOnce,
    pub edges: Edges,
    /// How each function writes a rack's shared state, when it does.
    pub graph_writes: graph::GraphWrites,
    /// What each function with a body hands back.
    pub bodies_ret: HashMap<FuncId, MirType>,
    /// The functions that use a function value nothing here can read,
    /// made in their own body, and where (conc.async/B3).
    pub opaque_fn_use: HashMap<FuncId, Span>,
    /// The functions whose every answer is a closure they just built
    /// (`tasks::fresh_and_opaque`).
    pub fresh_closures: HashSet<FuncId>,
    /// The closure bodies that write a capture they hold by value and never
    /// read it back, by the capture's name.
    pub lost_writes: HashMap<FuncId, Vec<(String, Span)>>,
    /// Where each closure body first uses each capture, by its offset in
    /// the environment.
    pub capture_uses: HashMap<FuncId, HashMap<u32, Span>>,
    /// The parameters what each function returns can point into.
    pub pointer_returns: pointers::PointerReturns,
    /// Which parameters' pointers each function stores into another's.
    pub pointer_keeps: pointers::PointerKeeps,
    /// The parameters whose raw pointer each function writes a new one over.
    pub pointer_stores: pointers::PointerStores,
    /// Per function, which parameters are declared `deleting`.
    pub deleting: HashMap<FuncId, Vec<bool>>,
    /// Stdlib methods with a Rask body whose declaration says they drop
    /// elements (`remove_where`), and the helpers only they call. Each call
    /// carries that, so the caller answers for the racks dropped and the
    /// body doesn't (#2667).
    pub declared_drops: HashSet<FuncId>,
    /// What calling each closure body deletes of what its caller holds.
    pub link_kills: HashMap<FuncId, dead_links::Kill>,
    /// Per function, the `take` link parameters whose node it deletes.
    pub take_kills: dead_links::TakeKills,
    /// Functions whose every return is a link to a node they inserted.
    pub fresh_links: HashSet<FuncId>,
    pub capture_writes: deleting::CaptureWrites,
    /// Where each function sends the closures handed to it: back to its
    /// caller, or through a `mutate` parameter.
    pub call_flows: dead_links::CallFlows,
    /// Per function, which parameters' declared types hold a rack.
    pub rack_params: HashMap<FuncId, Vec<bool>>,
    /// What each function does with a rack handed to it by `take`.
    pub rack_flow: rack_flow::RackFlow,
    pub view_captures: node_writes::ViewCaptures,
    /// What each sequence loop's body does to the enclosing frame's
    /// variables (`SeqUse`).
    pub seq_uses: HashMap<FuncId, SeqUse>,
    /// Per sequence loop body, the captures the enclosing frame can't take
    /// apart (`Frame::seq_kept`).
    pub seq_kept: HashMap<FuncId, HashMap<u32, KeptWhole>>,
    /// Which types copy: handing on a value of one leaves the original.
    pub copy: crate::CopyLayouts,
}

impl Program {
    pub fn of(fns: &[MirFunction], target: Target, fields: crate::FieldTypes, copy: crate::CopyLayouts, modes: &Modes) -> Self {
        let bodies: HashSet<FuncId> = fns.iter().filter(|f| !f.blocks.is_empty()).map(|f| f.id).collect();
        let edges = Edges::new(fields);
        let mut frames: Vec<Frame> = fns.iter().filter(|f| !f.blocks.is_empty()).map(|f| Frame::new(f, target)).collect();
        let seq_kept = seq_kept_of(&mut frames);
        let replaces = replaces_of(fns, target);
        let (pointer_stores, pointer_returns, pointer_keeps) = {
            let none = (pointers::PointerStores::new(), pointers::PointerReturns::new(), pointers::PointerKeeps::new());
            let known = pointers::Known {
                replaces: &replaces,
                stores: &none.0,
                bodies: &bodies,
                returns: &none.1,
                keeps: &none.2,
                modes,
                fields: edges.fields(),
            };
            let stores = pointers::stores_of(&frames, &known);
            let (returns, keeps) = pointers::flows_of(&frames, &pointers::Known { stores: &stores, ..known });
            (stores, returns, keeps)
        };
        let rack_params: HashMap<FuncId, Vec<bool>> = fns
            .iter()
            .map(|f| {
                let holds = |id| f.declared_params.iter().any(|d| d.local == id && d.holds_rack);
                (f.id, f.params.iter().map(|p| holds(p.id)).collect())
            })
            .collect();
        let deleting: HashMap<FuncId, Vec<bool>> = fns
            .iter()
            .map(|f| {
                let declared = |id| f.declared_params.iter().any(|d| d.local == id && d.deleting);
                (f.id, f.params.iter().map(|p| declared(p.id)).collect())
            })
            .collect();
        let mut declared_drops: HashSet<FuncId> = fns
            .iter()
            .flat_map(|f| f.blocks.iter().flat_map(|b| &b.statements))
            .filter_map(|s| match &s.kind {
                MirStmtKind::Call { func: f, .. } if f.shape.is_none() && f.effects().loses_any() => f.func_id(),
                _ => None,
            })
            .collect();
        // A helper only those bodies call (`OrderedMap.remove` calls
        // `pack`) is part of them: what it drops, the declaration already
        // said.
        let mut callers: HashMap<FuncId, HashSet<FuncId>> = HashMap::new();
        for f in fns {
            for s in f.blocks.iter().flat_map(|b| &b.statements) {
                if let MirStmtKind::Call { func: g, .. } = &s.kind {
                    if let Some(g) = g.func_id().filter(|&g| g != f.id) {
                        callers.entry(g).or_default().insert(f.id);
                    }
                }
            }
        }
        loop {
            let more: Vec<FuncId> = callers
                .iter()
                .filter(|(g, from)| !declared_drops.contains(g) && from.iter().all(|c| declared_drops.contains(c)))
                .map(|(g, _)| *g)
                .collect();
            if more.is_empty() {
                break;
            }
            declared_drops.extend(more);
        }
        let rack_flow = rack_flow::rack_flow_of(fns, &rack_params, &deleting, modes);
        let take_kills = dead_links::take_kills_of(&frames, modes, &edges);
        let fresh_links = deleting::fresh_links_of(&frames);
        let racks = dead_links::Racks { params: &rack_params, flow: &rack_flow, took: &take_kills, fresh: &fresh_links };
        // A closure writes what a closure it makes writes: grow to a fixpoint.
        let mut capture_writes = deleting::CaptureWrites::new();
        loop {
            let next: deleting::CaptureWrites = fns
                .iter()
                .map(|f| (f.id, deleting::capture_writes(f, &capture_writes)))
                .filter(|(_, w)| !w.is_empty())
                .collect();
            if next == capture_writes {
                break;
            }
            capture_writes = next;
        }
        // A closure deletes what a closure it makes and calls deletes: grow
        // to a fixpoint. A closure can't call itself, so nesting depth bounds it.
        let mut link_kills: HashMap<FuncId, dead_links::Kill> = HashMap::new();
        loop {
            let next: HashMap<FuncId, dead_links::Kill> = frames
                .iter()
                .filter_map(|f| Some((f.func.id, dead_links::closure_kills(f, &deleting, &racks, modes, &edges, &capture_writes, &link_kills)?)))
                .collect();
            if next == link_kills {
                break;
            }
            link_kills = next;
        }
        let call_flows = dead_links::call_flows_of(&frames);
        let (fresh_closures, opaque_fn_use) = tasks::fresh_and_opaque(fns);
        let mut program = Program {
            copy,
            seq_uses: HashMap::new(),
            seq_kept,
            call_flows,
            view_captures: node_writes::view_captures_of(fns),
            deleting,
            declared_drops,
            rack_params,
            rack_flow,
            link_kills,
            take_kills,
            fresh_links,
            capture_writes,
            pointer_returns,
            pointer_keeps,
            pointer_stores,
            replaces,
            reads: reads_of(fns, target, &bodies),
            bodies,
            at_once: at_once::at_once_of(fns, target),
            graph_writes: graph::graph_writes_of(&frames, &edges),
            edges,
            bodies_ret: fns.iter().filter(|f| !f.blocks.is_empty()).map(|f| (f.id, f.ret_ty.clone())).collect(),
            lost_writes: fns
                .iter()
                .map(|f| (f.id, super::lost_writes::lost_writes(f)))
                .filter(|(_, w)| !w.is_empty())
                .collect(),
            capture_uses: fns.iter().map(|f| (f.id, tasks::capture_uses(f))).filter(|(_, u)| !u.is_empty()).collect(),
            opaque_fn_use,
            fresh_closures,
            receivers: fns
                .iter()
                .filter(|f| f.params.first().is_some_and(|p| p.name.as_deref() == Some("self")))
                .map(|f| f.id)
                .collect(),
        };
        // A body that runs a loop over a sequence does what that loop's
        // body does: settle innermost-out. A body not settled yet reads all
        // of each capture; nesting is shallow.
        for _ in 0..=frames.len() {
            let next: HashMap<FuncId, SeqUse> =
                frames.iter().filter(|f| f.func.seq_body.is_some()).map(|f| (f.func.id, part_flow(f, modes, &program).1)).collect();
            if next == program.seq_uses {
                break;
            }
            program.seq_uses = next;
        }
        program
    }

    fn consumes_receiver(&self, func: &crate::FunctionRef) -> bool {
        if func.shape.is_some() {
            return func.consumes_receiver();
        }
        func.func_id().is_some_and(|id| self.receivers.contains(&id))
    }
}

/// Which variant a payload belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Wrapper {
    Some,
    Ok,
    Err,
    /// A user enum's variant: its layout and the tag stored with it, when
    /// the tag is a constant.
    Variant { layout: u32, tag: Option<u64> },
}

/// What a view was handed to.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Owner {
    /// A variable: `v = src.items`.
    Variable(String),
    /// A struct's field, written into a variable's storage or into a literal
    /// being built: the variable when there is one, then the field.
    Field { variable: Option<String>, layout: u32, field: u32, place: Option<String> },
    /// A tuple or array element, or a slot lowering can't name.
    Element,
    /// A variant's payload.
    Payload(Wrapper),
    /// A `take` parameter.
    TakeArg(String),
    /// A closure that keeps its own copy.
    Closure,
    /// An `any I` box, which owns the value it is made from.
    Boxed(String),
    /// The value of a `with` block, which outlives this binding of it.
    WithValue(String),
    /// The function's caller.
    Returned,
}

struct Frame<'a> {
    func: &'a MirFunction,
    target: Target,
    places: HashMap<LocalId, Place>,
    /// An unnamed temporary copied from a view, mapped to the view.
    copy_of: HashMap<LocalId, LocalId>,
    /// A closure value, mapped to the function its calls run and what it
    /// captured.
    closure_fn: HashMap<LocalId, (FuncId, &'a [ClosureCapture])>,
    /// A name given a function value more than once (an `if` choosing
    /// between two closures, `mut f` reassigned), mapped to every closure
    /// it may hold, when each one assigned is known.
    fn_choices: HashMap<LocalId, Vec<LocalId>>,
    /// A closure body's by-reference capture, mapped to its offset in the
    /// environment.
    borrowed_captures: HashMap<LocalId, u32>,
    /// Where a `return` in a sequence loop's body puts the enclosing
    /// function's answer: a write there is a return, not a second owner.
    answer_slots: HashSet<LocalId>,
    /// An element view, mapped to the bytes of the container it reads from.
    containers: HashMap<LocalId, Region>,
    /// How many element steps an entry of `containers` sits below its
    /// container: `v[0]` is 1, `v[0][0]` on a `Vec<Vec<Vec<T>>>` is 2. A
    /// write into `v[1]`'s elements frees nothing a view of `v[0]` reads.
    depth: HashMap<LocalId, u32>,
    /// Locals bound to a place (`with v[0] as e`, `for mutate x in a`),
    /// with the place's address: assigning one writes the place.
    place_bound: HashMap<LocalId, LocalId>,
    /// An element address read out of a `[T]` or moved along from one, mapped
    /// to the view: a store at it writes the elements the view was cut from.
    view_ptr: HashMap<LocalId, LocalId>,
    /// A `[T]` copied from another (`_1 = xs`), mapped to it.
    view_copy: HashMap<LocalId, LocalId>,
    /// A local assigned once, from another local or a clone of one
    /// (`let g = f.clone()`).
    /// Also one assigned once from a variable given several values, when
    /// one plain copy is surely what that variable holds there: after
    /// `mut w = v`, `mut t = w`, `w = Vec.new()`, `t` is a copy of `v`
    /// (#2948).
    copied_from: HashMap<LocalId, LocalId>,
    /// For such a copy, where the variable it was followed back to was
    /// read (`w = v` above): what that variable is given after doesn't
    /// reach the copy.
    pub(super) copy_read: HashMap<LocalId, (usize, usize)>,
    pub(super) copied_through: HashMap<LocalId, LocalId>,
    /// A temporary assigned once from a variable's own slot (`_t = *v`,
    /// `v` a variable a closure borrows), mapped to that variable.
    slot_read: HashMap<LocalId, LocalId>,
    /// A temporary assigned on several paths, mapped to the variable whose
    /// storage it reads on one of them. Only who owns the value: the
    /// temporary's own bytes are written on the other paths.
    joined: HashMap<LocalId, LocalId>,
    /// A join temporary mapped to the view on its lent path: `h.v ?? g.v ??
    /// …` with only `g` lent is reported as `g.v`.
    lent_view: HashMap<LocalId, LocalId>,
    /// The views a join temporary holds on its other paths, past the one in
    /// `copy_of`: `if c { a.items } else { b.items }` is a view of both, and
    /// a write to either while it's read is a read of freed memory.
    other_views: HashMap<LocalId, Vec<LocalId>>,
    /// An `any I` lent to a call, mapped to the address it lends and the
    /// value's size. The callee writes through it by vtable, which
    /// `replaces` can't follow, so the call writes all of it.
    lends: HashMap<LocalId, (LocalId, u32)>,
    /// An optional or result built around a view, mapped to the view it
    /// wraps: a payload read out of it is that view, still where it was.
    /// `let o: Heap<Item>? = c[0]` then `v.push(o!)` hands on `c[0]`, which
    /// `c` still frees (#2489). Not an optional that is itself a view
    /// (`m.r` of a borrowed `m`): its payload is judged on its own type.
    wraps_view: HashMap<LocalId, LocalId>,
    /// A payload read, mapped to the optional or result it reads.
    payload_of: HashMap<LocalId, LocalId>,
    /// An optional built in place around a field read (`o?.tags`), mapped
    /// to the field's bytes: what its view reads. Kept apart from `places`
    /// because filling the optional writes its own bytes, not the field's.
    wraps_field: HashMap<LocalId, Place>,
    /// A temporary assigned on several paths, mapped to the bytes each
    /// path read it from. `(o.inner ?? mk()).o!.tags` reads `o.inner`'s
    /// storage on the path where `o.inner` is there, so `o.inner = none`
    /// writes over it there (#2692).
    join_places: HashMap<LocalId, Vec<Place>>,
    /// A join temporary also built in place (`o.inner?.o`, whose absent
    /// path stores its own `none`), mapped to the storage its other path
    /// read. Only reads through it use this: its own writes stay its own.
    in_place_read: HashMap<LocalId, Place>,
    /// As a sequence loop's body: the by-reference captures, by offset,
    /// that the enclosing frame can't take apart, and why
    /// (`Program::seq_kept`). The body may move a part out of any other.
    seq_kept: HashMap<u32, KeptWhole>,
    /// Every value each local is assigned, in statement order.
    assigns: HashMap<LocalId, Vec<&'a MirRValue>>,
}

impl<'a> Frame<'a> {
    fn new(func: &'a MirFunction, target: Target) -> Self {
        let mut defs: HashMap<LocalId, usize> = HashMap::new();
        let mut assigns: HashMap<LocalId, Vec<&'a MirRValue>> = HashMap::new();
        for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
            if let MirStmtKind::Assign { dst, rvalue } = &stmt.kind {
                assigns.entry(*dst).or_default().push(rvalue);
            }
            if let Some(d) = uses::stmt_def(stmt) {
                *defs.entry(d).or_default() += 1;
            }
            // `o.h?.v` builds its `none` in place, a store into the
            // optional itself: it is assigned on that path too.
            if let MirStmtKind::Store { addr, offset: 0, .. } = &stmt.kind {
                if matches!(func.local_ty(*addr), Some(MirType::Option(_) | MirType::Result { .. })) {
                    *defs.entry(*addr).or_default() += 1;
                }
            }
        }
        let once = |l: LocalId| defs.get(&l) == Some(&1);
        let named = |l: LocalId| func.locals.get(l).is_some_and(|x| x.name.is_some());
        let wraps = |l: LocalId| matches!(func.local_ty(l), Some(MirType::Option(_) | MirType::Result { .. }));
        let mut frame = Frame { func, target, places: HashMap::new(), copy_of: HashMap::new(), closure_fn: HashMap::new(), fn_choices: HashMap::new(), borrowed_captures: HashMap::new(), answer_slots: HashSet::new(), containers: HashMap::new(), depth: HashMap::new(), place_bound: HashMap::new(), view_ptr: HashMap::new(), view_copy: HashMap::new(), copied_from: HashMap::new(), copy_read: HashMap::new(), copied_through: HashMap::new(), slot_read: HashMap::new(), joined: HashMap::new(), lent_view: HashMap::new(), other_views: HashMap::new(), lends: HashMap::new(), wraps_view: HashMap::new(), payload_of: HashMap::new(), wraps_field: HashMap::new(), join_places: HashMap::new(), in_place_read: HashMap::new(), seq_kept: HashMap::new(), assigns };
        // Locals read out of a struct field, as opposed to an element.
        let mut field_reads: HashSet<LocalId> = HashSet::new();
        for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
            match &stmt.kind {
                MirStmtKind::InterfaceLend { dst, addr: MirOperand::Local(a), concrete_size, .. } => {
                    frame.lends.insert(*dst, (*a, *concrete_size));
                }
                MirStmtKind::LoadCapture { dst, access: crate::CaptureAccess::Out, .. } => {
                    frame.answer_slots.insert(*dst);
                }
                MirStmtKind::LoadCapture { dst, offset, access: crate::CaptureAccess::Borrowed, .. } => {
                    frame.borrowed_captures.insert(*dst, *offset);
                }
                MirStmtKind::BindPlace { dst, addr } => {
                    frame.place_bound.insert(*dst, *addr);
                    // `for mutate e in xs` binds each element's place.
                    if let Some(&v) = frame.view_ptr.get(addr) {
                        frame.view_ptr.insert(*dst, v);
                    }
                }
                MirStmtKind::Assign { dst, rvalue: MirRValue::Field { base: MirOperand::Local(v), field_index: 0, .. } }
                    if func.local_ty(*v) == Some(&MirType::array_view(target)) =>
                {
                    frame.view_ptr.insert(*dst, *v);
                }
                MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(s)) }
                    if func.local_ty(*s) == Some(&MirType::array_view(target)) =>
                {
                    frame.view_copy.insert(*dst, *s);
                }
                // An element's address: the view's address moved along.
                MirStmtKind::Assign {
                    dst,
                    rvalue: MirRValue::BinaryOp { op: crate::BinOp::Add, left: MirOperand::Local(b), .. },
                } if frame.view_ptr.contains_key(b) => {
                    let v = frame.view_ptr[b];
                    frame.view_ptr.insert(*dst, v);
                }
                MirStmtKind::Store { addr, value: MirOperand::Local(x), .. }
                    if wraps(*addr) && func.views.contains_key(addr) && func.views.contains_key(x) =>
                {
                    frame.wraps_view.insert(*addr, *x);
                }
                MirStmtKind::Assign { dst, rvalue: MirRValue::Field { base: MirOperand::Local(s), .. } } if wraps(*s) => {
                    frame.payload_of.insert(*dst, *s);
                }
                _ => {}
            }
        }
        // A copy of a payload read is that payload (`if o? as h { let h2 = h }`).
        for _ in 0..2 {
            for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
                if let MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(s)) } = &stmt.kind {
                    if let Some(w) = frame.payload_of.get(s).copied() {
                        frame.payload_of.entry(*dst).or_insert(w);
                    }
                }
            }
        }
        // What each unnamed temporary assigned on several paths is given.
        // One also built in place (`o?.inner` storing its `none`) has a path
        // that writes its own bytes, which mustn't count as writing the
        // storage another path read.
        let built_in_place: HashSet<LocalId> = func
            .blocks
            .iter()
            .flat_map(|b| &b.statements)
            .filter_map(|s| match &s.kind {
                MirStmtKind::ZeroAggregate { local } => Some(*local),
                MirStmtKind::Store { addr, .. } => Some(*addr),
                _ => None,
            })
            .collect();
        let mut arms: HashMap<LocalId, Vec<&MirStmtKind>> = HashMap::new();
        let mut in_place_arms: HashMap<LocalId, Vec<&MirStmtKind>> = HashMap::new();
        for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
            if let Some(d) = uses::stmt_def(stmt).filter(|d| !once(*d) && !named(*d)) {
                if built_in_place.contains(&d) {
                    if matches!(stmt.kind, MirStmtKind::Assign { .. }) {
                        in_place_arms.entry(d).or_default().push(&stmt.kind);
                    }
                } else {
                    arms.entry(d).or_default().push(&stmt.kind);
                }
            }
        }
        // Sweep until nothing new is learned, at least three times. Blocks
        // aren't laid out in program order: a `match` inside a match arm
        // puts the outer join's `_4 = _7` ahead of the inner arms that fill
        // `_7`, and each level of nesting needs one more sweep (#2398). A
        // join is placed from the second sweep on, once every arm's source
        // is: placed at the first arm, `o ?? p!` saw only `o`'s read (`p!`
        // sits in a later block) and called the result `o`'s, so handing it
        // on hid the move out of `p`.
        let learned = |f: &Frame| {
            (
                f.copy_of.len(),
                f.other_views.values().map(Vec::len).sum::<usize>(),
                f.joined.len(),
                f.lent_view.len(),
                f.places.len(),
                f.wraps_field.len(),
                f.slot_read.len(),
                f.copied_from.len(),
                f.closure_fn.len(),
                f.in_place_read.len(),
            )
        };
        let mut before = None;
        for sweep in 0..func.blocks.len() + 3 {
            let now = learned(&frame);
            if sweep >= 3 && before == Some(now) {
                break;
            }
            before = Some(now);
            for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
                match &stmt.kind {
                    // A temporary assigned on several paths joins them:
                    // `h.v ?? Vec.new()`, `if c { h.v! } else { … }`,
                    // `o.h?.v`. On the path that reads storage, it is
                    // that storage, and it views what that path viewed.
                    MirStmtKind::Assign { dst, rvalue } if !once(*dst) && !named(*dst) => {
                        // `(w ?? fresh()).tags`: where one path reads
                        // storage and every other makes a new value, the
                        // result sits where that path read, so its field is
                        // that storage's field. Rooted at the temporary,
                        // `eat((w ?? fresh()).tags)` was refused as taking
                        // from a value nobody owns, and a later `w!.tags`
                        // read the moved field (#2599).
                        if sweep > 0 && !frame.places.contains_key(dst) {
                            if let Some(p) = arms.get(dst).and_then(|a| frame.join_place(a, &named)) {
                                frame.places.insert(*dst, p);
                            }
                        }
                        // `o.inner?.o?.tags`: the payload of `o.inner?.o` is
                        // `o`'s storage on the path that read it, so the
                        // second `?.` reads `o` too (#2665).
                        if !frame.in_place_read.contains_key(dst) {
                            if let Some(p) = in_place_arms.get(dst).and_then(|a| frame.join_place(a, &named)) {
                                frame.in_place_read.insert(*dst, p);
                            }
                        }
                        let from = match rvalue {
                            MirRValue::Use(MirOperand::Local(s)) | MirRValue::Field { base: MirOperand::Local(s), .. } => Some(*s),
                            _ => None,
                        };
                        if let Some(root) = from.map(|s| frame.owner_root(s)).filter(|r| super::lender(func, *r, false).is_some()) {
                            frame.joined.entry(*dst).or_insert(root);
                        }
                        // `(h.v ?? g.v) ?? …`: the payload read keeps the
                        // lent path's view.
                        if let Some(v) = from.and_then(|s| frame.lent_view.get(&s).copied()) {
                            frame.lent_view.entry(*dst).or_insert(v);
                        }
                        // A path that yields a field yields a view of it,
                        // whoever owns the variable: the same as `let x =
                        // b.items`. Taken as a move out of an owned variable,
                        // `keep.push(if c { b.items } else { … })` twice
                        // freed the field twice (#2249).
                        // A copy (`let c = *v[0]` on a `@copies` payload) is
                        // its own value, not a view of what it was read from.
                        if let MirRValue::Use(MirOperand::Local(s)) = rvalue {
                            if let Some(v) = frame.view_in(*s).filter(|_| !func.copies_in.contains(dst)) {
                                match frame.copy_of.get(dst) {
                                    Some(first) if *first != v => {
                                        let more = frame.other_views.entry(*dst).or_default();
                                        if !more.contains(&v) {
                                            more.push(v);
                                        }
                                    }
                                    Some(_) => {}
                                    None => {
                                        frame.copy_of.insert(*dst, v);
                                    }
                                }
                                if frame.owner_of(*s).is_some() {
                                    frame.lent_view.entry(*dst).or_insert(v);
                                }
                            }
                        }
                    }
                    MirStmtKind::Assign { dst, rvalue } if once(*dst) => {
                        if let Some(p) = frame.place_of_rvalue(rvalue, named(*dst) && !func.views.contains_key(dst)) {
                            frame.places.insert(*dst, p);
                        }
                        // `_b = *a` with `a` the address of a box (`mutate
                        // h: Heap<T>`, or `&w.h` for `(*w.h).v = …`) loads
                        // the box pointer: `_b` is the word at `a`, and what
                        // goes through it is that box's block. Without a
                        // place, those writes reached no view of the block.
                        // With `a` itself a box (`**hh`), `_b` is the word
                        // in `a`'s payload, one block further on (#2888).
                        if let MirRValue::Deref(MirOperand::Local(s)) = rvalue {
                            if matches!(func.local_ty(*dst), Some(MirType::Heap(_) | MirType::Ptr)) && matches!(frame.ty_of(*s), Some(MirType::Ptr | MirType::Heap(_))) {
                                let p = frame.past(*s, frame.place(*s));
                                if !frame.places.contains_key(dst) {
                                    frame.places.insert(*dst, Place { len: 8, loaded: true, ..p });
                                }
                            }
                            // `_v = *hv` of a `Heap<Vec<T>>` is the box's
                            // payload, read once per use: `hv[0]` and
                            // `(*hv).clear()` each load their own copy. Both
                            // are the same bytes of the block, so the clear
                            // reaches the view the first one gave.
                            else if matches!(frame.ty_of(*s), Some(MirType::Heap(_))) && !frame.places.contains_key(dst) {
                                let p = frame.past(*s, frame.place(*s));
                                frame.places.insert(*dst, Place { loaded: true, ..p });
                            }
                        }
                        if matches!(rvalue, MirRValue::Field { .. }) {
                            field_reads.insert(*dst);
                        }
                        if let MirRValue::Use(MirOperand::Local(s)) = rvalue {
                            if let Some(p) = frame.wraps_field.get(s).copied().filter(|_| func.views.contains_key(dst)) {
                                frame.wraps_field.insert(*dst, p);
                            }
                        }
                        // A name given a view once, by a block or `if` that
                        // yields it (`let x = with … { t.kids.get(0) }`),
                        // views the same element; and a field an `if` yields
                        // on one path (`let x = if c { h.v } else { … }`)
                        // the way `let x = h.v` does.
                        if let MirRValue::Use(MirOperand::Local(s)) = rvalue {
                            if let Some(v) = frame.view_in(*s).filter(|_| !func.copies_in.contains(dst)) {
                                // So does a name given a borrowed value's part
                                // (`let x = match b { Bag(items, n) => items }`):
                                // nothing can move out of `b` (#2314).
                                if !named(*dst)
                                    || !once(*s)
                                    || matches!(func.views[&v].kind, ViewKind::Element { .. } | ViewKind::Pointee)
                                    || frame.owner_of(v).is_some()
                                {
                                    frame.copy_of.insert(*dst, v);
                                    if let Some(more) = frame.other_views.get(s).cloned() {
                                        frame.other_views.insert(*dst, more);
                                    }
                                }
                            }
                        }
                    }
                    MirStmtKind::ClosureCreate { dst, func, captures, .. } => {
                        frame.closure_fn.insert(*dst, (*func, captures.as_slice()));
                        // A closure holding a view (`let f = || c[0]` with
                        // `c = (*hb).v`) reads it at every call: a write
                        // between the capture and a call is a write under
                        // the view.
                        let held: Vec<LocalId> = captures.iter().flat_map(|c| frame.views_in(c.local_id)).collect();
                        if !held.is_empty() {
                            let more = frame.other_views.entry(*dst).or_default();
                            for v in held {
                                if !more.contains(&v) {
                                    more.push(v);
                                }
                            }
                        }
                    }
                    // `o?.tags` fills its present arm by storing the field
                    // into the payload: on that path the optional holds
                    // `o`'s storage, as an `Assign` of the field would.
                    // Missed, `return o?.tags` from a borrowed `o` handed
                    // out the caller's field (#2578).
                    MirStmtKind::Store { addr, offset, value: MirOperand::Local(s), .. }
                        if !named(*addr)
                            && func.local_ty(*addr).is_some_and(|t| {
                                matches!(t, MirType::Option(_)) && rask_layout::payload_offset_of(t, target) == *offset
                            }) =>
                    {
                        if let Some(root) = Some(frame.owner_root(*s)).filter(|r| super::lender(func, *r, false).is_some()) {
                            frame.joined.entry(*addr).or_insert(root);
                        }
                        // As a view it reads the field's bytes: `let t =
                        // h.o?.tags; h.o = none` writes over what `t`
                        // still reads, as with `h.o!.tags`.
                        // Only a field read: an element a pick answers
                        // (`arr.find(…)? as b`) is no field, and its
                        // optional's own writes aren't writes to `arr`.
                        if func.views.contains_key(addr) && field_reads.contains(s) {
                            if let Some(p) = frame.places.get(s).copied() {
                                frame.wraps_field.entry(*addr).or_insert(p);
                            }
                        }
                    }
                    _ => {}
                }
            }
            for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
                if let MirStmtKind::Assign { dst, rvalue: MirRValue::Deref(MirOperand::Local(s)) } = &stmt.kind {
                    if once(*dst) && !named(*dst) && named(*s) && !matches!(func.local_ty(*s), Some(MirType::Ptr)) {
                        frame.slot_read.insert(*dst, *s);
                    }
                }
            }
            // A name given a function value twice (`mut pick = both`, then
            // `pick = in_turn`) runs whichever it holds: neither is known.
            let sources = CopySources::new(func);
            for (at, stmt) in func.blocks.iter().enumerate().flat_map(|(bi, b)| b.statements.iter().enumerate().map(move |(si, s)| ((bi, si), s))) {
                if let MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(s)) } = &stmt.kind {
                    if !once(*dst) {
                        continue;
                    }
                    let (mut from, mut read) = (*s, None);
                    for _ in 0..8 {
                        if once(from) {
                            break;
                        }
                        // Only into another variable: a vector built for
                        // this one (`v = Vec.new()` through a temporary)
                        // goes by the variable's name.
                        let Some((u, d)) = sources.copied_into(from, read.unwrap_or(at)).filter(|&(u, _)| named(u)) else { break };
                        (from, read) = (u, Some(d));
                    }
                    frame.copied_from.insert(*dst, *s);
                    if let Some(d) = read {
                        frame.copied_through.insert(*dst, from);
                        frame.copy_read.insert(*dst, d);
                    }
                    if let Some(c) = frame.closure_fn.get(s).copied() {
                        frame.closure_fn.insert(*dst, c);
                        if let Some(more) = frame.other_views.get(s).cloned() {
                            frame.other_views.entry(*dst).or_default().extend(more);
                        }
                    }
                }
                // A clone of a closure runs the same body over the same
                // captures (mem.closures/CV2).
                if let MirStmtKind::Call { dst: Some(dst), func: f, args } = &stmt.kind {
                    let Some(MirOperand::Local(s)) = args.first() else { continue };
                    if once(*dst) && f.shape.is_some_and(|sh| sh.copies_receiver()) {
                        frame.copied_from.insert(*dst, *s);
                        if let Some(c) = frame.closure_fn.get(s).copied() {
                            frame.closure_fn.insert(*dst, c);
                        }
                    }
                }
            }
        }
        // A name given a function value more than once may hold any of
        // them, and so may a copy of it (`let f = if c { g } else { h }`
        // joins in a temporary). It is known only when every one is a
        // known closure or such a name itself.
        let mut sources: HashMap<LocalId, Vec<Option<LocalId>>> = HashMap::new();
        for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
            let Some(d) = uses::stmt_def(stmt) else { continue };
            if frame.closure_fn.contains_key(&d) || !matches!(func.local_ty(d), Some(MirType::FuncPtr(_))) {
                continue;
            }
            let from = match &stmt.kind {
                MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(s)), .. } => Some(*s),
                _ => None,
            };
            sources.entry(d).or_default().push(from);
        }
        loop {
            let mut changed = false;
            for (&d, from) in &sources {
                if frame.fn_choices.contains_key(&d) {
                    continue;
                }
                let mut choices = Vec::new();
                let known = from.iter().all(|s| match s {
                    Some(s) if *s == d => false,
                    Some(s) if frame.closure_fn.contains_key(s) => {
                        choices.push(*s);
                        true
                    }
                    Some(s) => match frame.fn_choices.get(s) {
                        Some(more) => {
                            choices.extend(more.iter().copied());
                            true
                        }
                        None => false,
                    },
                    None => false,
                });
                if known {
                    frame.fn_choices.insert(d, choices);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        // A payload read out of `o?.tags` is the field it wraps: `let t =
        // h.o?.tags ?? Vec.new()` views `h.o?.tags` on its present path.
        let built: Vec<LocalId> = frame.wraps_field.keys().copied().collect();
        for addr in built {
            frame.wraps_view.entry(addr).or_insert(addr);
        }
        // A pointer an element access returned points into the container
        // its call was handed; one unwrapped, copied or into a field of it
        // points into the same one.
        for _ in 0..2 {
            for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
                let (dst, from) = match &stmt.kind {
                    MirStmtKind::Call { dst: Some(d), func: f, args } => {
                        let Some(MirOperand::Local(c)) = f.shape.and_then(|s| s.viewed_argument()).and_then(|i| args.get(i))
                        else { continue };
                        let p = frame.place(*c);
                        // A container kept inside an element belongs to the
                        // outer container: which element it sits in isn't known.
                        let from = frame.containers.get(&p.root).copied().unwrap_or(p.region());
                        let below = frame.depth.get(&p.root).copied().unwrap_or(0);
                        frame.depth.entry(*d).or_insert(below + 1);
                        (*d, from)
                    }
                    // An element of a fixed array that is itself an element
                    // (`v[0][0]` on a `Vec<[Vec<i64>; 2]>`), and the address
                    // of one (`base + i * 8`), sit in the same container:
                    // without this the view and the write that replaces it
                    // named no container, and nothing tied them (#3201).
                    MirStmtKind::Assign {
                        dst,
                        rvalue:
                            MirRValue::Use(MirOperand::Local(u))
                            | MirRValue::Field { base: MirOperand::Local(u), .. }
                            | MirRValue::ArrayIndex { base: MirOperand::Local(u), .. }
                            | MirRValue::BinaryOp { op: crate::operand::BinOp::Add, left: MirOperand::Local(u), .. },
                    }
                    | MirStmtKind::BindPlace { dst, addr: u } => match frame.containers.get(u) {
                        Some(r) => {
                            let at = frame.depth.get(u).copied().unwrap_or(1);
                            frame.depth.entry(*dst).or_insert(at);
                            (*dst, *r)
                        }
                        None => continue,
                    },
                    // A box loaded out of an element (`*vs[0]` of a
                    // `Vec<Heap<Heap<T>>>`) points into a block the element
                    // owns: a store through it writes inside that element.
                    MirStmtKind::Assign { dst, rvalue: MirRValue::Deref(MirOperand::Local(u)) }
                        if matches!(func.local_ty(*dst), Some(MirType::Heap(_) | MirType::Ptr)) =>
                    {
                        match frame.containers.get(u) {
                            Some(r) => {
                                let at = frame.depth.get(u).copied().unwrap_or(1);
                                frame.depth.entry(*dst).or_insert(at);
                                (*dst, *r)
                            }
                            None => continue,
                        }
                    }
                    // `hs[0].o?.tags` stores the element's field into the
                    // optional's payload: the optional reads the same
                    // container (#2664).
                    MirStmtKind::Store { addr, offset, value: MirOperand::Local(u), .. }
                        if func.views.contains_key(addr)
                            && func.local_ty(*addr).is_some_and(|t| {
                                matches!(t, MirType::Option(_)) && rask_layout::payload_offset_of(t, target) == *offset
                            }) =>
                    {
                        match frame.containers.get(u) {
                            Some(r) => {
                                let at = frame.depth.get(u).copied().unwrap_or(1);
                                frame.depth.entry(*addr).or_insert(at);
                                (*addr, *r)
                            }
                            None => continue,
                        }
                    }
                    _ => continue,
                };
                frame.containers.entry(dst).or_insert(from);
            }
        }
        for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
            if let MirStmtKind::Assign { dst, rvalue: rvalue @ (MirRValue::Use(MirOperand::Local(_)) | MirRValue::Field { .. }) } = &stmt.kind {
                if !once(*dst) && !named(*dst) {
                    if let Some(p) = frame.place_of_rvalue(rvalue, false) {
                        frame.join_places.entry(*dst).or_default().push(p);
                    }
                }
            }
        }
        frame
    }

    /// The bytes `v` reads on each path of a temporary its place is rooted
    /// in, when that temporary joins paths: `(o.inner ?? mk()).o!.tags`
    /// reads `o.inner`'s bytes on one of them.
    fn joined_regions(&self, v: LocalId) -> Vec<Region> {
        let mut out = Vec::new();
        let mut todo: Vec<Region> = [self.region(v), self.slot_region(v)].into_iter().flatten().collect();
        let mut seen = HashSet::new();
        while let Some(r) = todo.pop() {
            let Some(paths) = self.join_places.get(&r.root) else { continue };
            if !seen.insert(r.root) {
                continue;
            }
            for p in paths {
                let len = match (p.dynamic, r.len) {
                    (true, _) => u32::MAX,
                    (false, u32::MAX) => p.len,
                    (false, n) => n,
                };
                let off = if p.dynamic { p.off } else { p.off.saturating_add(r.off) };
                // Bytes in a box the temporary holds sit in the block of
                // the box at that byte of `p`, as `handed` maps them.
                let joined = if r.block.is_none() {
                    Region { root: p.root, block: p.block, off, len }
                } else {
                    match r.block.after(p.block, p.off).filter(|_| !p.dynamic) {
                        Some(block) => Region { root: p.root, block, off: r.off, len: r.len },
                        None => Region { root: p.root, block: p.block, off: p.off, len: u32::MAX },
                    }
                };
                out.push(joined);
                todo.push(joined);
            }
        }
        out
    }

    fn is_element(&self, v: LocalId) -> bool {
        matches!(self.func.views[&v].kind, ViewKind::Element { .. })
    }

    /// Where `l` points, or which bytes of a variable it holds.
    fn place(&self, l: LocalId) -> Place {
        self.places.get(&l).copied().unwrap_or(Place { root: l, off: 0, len: u32::MAX, dynamic: false, end: u32::MAX, loaded: false, block: Blocks::NONE, opaque: false })
    }

    /// Where going past `b`, which sits at `p`, leads. When `b` holds a
    /// pointer the root keeps (`b` is a `Heap`, or a pointer read out of
    /// the root), into the block it points at; otherwise `p` itself.
    fn past(&self, b: LocalId, p: Place) -> Place {
        let pointer = matches!(self.ty_of(b), Some(MirType::Heap(_))) || (p.loaded && matches!(self.ty_of(b), Some(MirType::Ptr)));
        if !pointer {
            return p;
        }
        match p.block.then(p.off) {
            Some(block) if !p.dynamic && !p.opaque => Place { block, off: 0, len: u32::MAX, end: u32::MAX, loaded: false, ..p },
            // Which pointer isn't known, or it is deeper than `Blocks`
            // follows: the pointer bytes it may be, here.
            _ => Place { loaded: false, opaque: true, ..p },
        }
    }

    /// The storage a join temporary sits in: the one arm that reads
    /// storage (a payload or field of a variable), when every other arm
    /// makes a new value.
    fn join_place(&self, arms: &[&MirStmtKind], named: &impl Fn(LocalId) -> bool) -> Option<Place> {
        let mut found = None;
        for arm in arms {
            let read = match arm {
                MirStmtKind::Assign { rvalue: rv @ MirRValue::Field { base: MirOperand::Local(b), .. }, .. }
                    if self.places.contains_key(b) || named(*b) || self.func.params.iter().any(|p| p.id == *b) =>
                {
                    self.place_of_rvalue(rv, false)
                }
                MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(s)), .. } => self.places.get(s).copied(),
                _ => None,
            };
            if let Some(p) = read {
                if found.replace(p).is_some() {
                    return None;
                }
            }
        }
        found
    }

    fn place_of_rvalue(&self, rvalue: &MirRValue, fresh: bool) -> Option<Place> {
        match rvalue {
            MirRValue::Field { base: MirOperand::Local(b), byte_offset, access, .. } => {
                let base = self.places.get(b).or_else(|| self.in_place_read.get(b)).copied();
                let p = self.past(*b, base.unwrap_or_else(|| self.place(*b)));
                let len = match access {
                    FieldAccess::Word => 8,
                    FieldAccess::Sized(n) | FieldAccess::InPlace(n) | FieldAccess::InRegister(n) => *n,
                };
                let loaded = match access {
                    FieldAccess::Word | FieldAccess::InRegister(_) => true,
                    FieldAccess::Sized(n) => *n <= 8,
                    FieldAccess::InPlace(_) => false,
                };
                Some(match byte_offset {
                    Some(o) => Place { loaded, ..p.at(*o, len) },
                    None => Place { loaded, ..p.unknown_index() },
                })
            }
            // `c[i]` of a fixed array: the element's bytes, at a known offset
            // when `i` is a constant. Without this a write to `c` never
            // reached a view of its element.
            MirRValue::ArrayIndex { base: MirOperand::Local(b), index, elem_size, .. } => {
                let p = self.past(*b, self.place(*b));
                let loaded = *elem_size <= 8;
                Some(match index {
                    MirOperand::Constant(MirConst::Int(k)) if *k >= 0 => {
                        Place { loaded, ..p.at(*k as u32 * elem_size, *elem_size) }
                    }
                    _ => Place { loaded, ..p.unknown_index() },
                })
            }
            // A number plus a number is a number: `p.x + 1` copies the
            // field out first, and the sum points nowhere. Addresses are
            // never number-typed.
            MirRValue::BinaryOp { op: BinOp::Add, left: MirOperand::Local(b), .. }
                if self.ty_of(*b).is_some_and(|t| t.is_int_like() || t.is_float()) =>
            {
                None
            }
            MirRValue::BinaryOp { op: BinOp::Add, left: MirOperand::Local(b), right } => {
                let p = Place { loaded: false, ..self.past(*b, self.place(*b)) };
                Some(match right {
                    MirOperand::Constant(MirConst::Int(k)) if *k >= 0 => {
                        p.at(*k as u32, u32::MAX)
                    }
                    // An element of a fixed array in a field: lowering
                    // noted the field's size, which bounds the element.
                    _ => match self.func.field_addrs.get(b) {
                        _ if p.opaque => p,
                        Some(n) if !p.dynamic => Place { len: *n, ..p }.unknown_index(),
                        _ => Place { len: u32::MAX, dynamic: true, ..p },
                    },
                })
            }
            // A named variable given a copy holds a value of its own.
            MirRValue::Use(MirOperand::Local(s)) | MirRValue::Ref(s) if !fresh => Some(self.place(*s)),
            // A link copied from a named link names the same node:
            // `let b = a`, then `b.next = none` writes what `a.next` reads.
            MirRValue::Use(MirOperand::Local(s))
                if matches!(self.ty_of(*s), Some(MirType::Link(_))) && self.name_of(*s).is_some() =>
            {
                Some(self.place(*s))
            }
            _ => None,
        }
    }

    /// The view `l` holds, directly or as a temporary copied from one.
    fn view_in(&self, l: LocalId) -> Option<LocalId> {
        if let Some(x) = self.payload_of.get(&l).and_then(|s| self.wrapped_view(*s)) {
            return self.view_in(x);
        }
        if let Some(v) = self.lent_view.get(&l) {
            return Some(*v);
        }
        if self.func.views.contains_key(&l) {
            return Some(l);
        }
        self.copy_of.get(&l).copied()
    }

    /// The view an optional or result wraps, through any copies of it
    /// (`let o: Heap<Item>? = c[0]; let o2 = o`).
    fn wrapped_view(&self, mut s: LocalId) -> Option<LocalId> {
        let mut seen = HashSet::new();
        while seen.insert(s) {
            if let Some(x) = self.wraps_view.get(&s) {
                return Some(*x);
            }
            s = *self.copied_from.get(&s).or_else(|| self.copy_of.get(&s))?;
        }
        None
    }

    /// Every view `l` may hold: `view_in`'s, and a join's other paths'.
    fn views_in(&self, l: LocalId) -> Vec<LocalId> {
        let mut all: Vec<LocalId> = self.view_in(l).into_iter().collect();
        if let Some(more) = self.other_views.get(&l) {
            all.extend(more.iter().copied());
        }
        all
    }

    fn view_op(&self, op: &MirOperand) -> Option<LocalId> {
        uses::operand_local(op).and_then(|l| self.view_in(l))
    }

    fn region(&self, l: LocalId) -> Option<Region> {
        if let Some(r) = self.containers.get(&l) {
            return Some(*r);
        }
        self.slot_region(l)
    }

    /// The bytes `l` was read from, even when it also belongs to a
    /// container. A field of a `for mutate` item is written through the
    /// item, not the container: `let list = item.1; item.1 = …` must see
    /// the store over `list`'s bytes (#2248).
    fn slot_region(&self, l: LocalId) -> Option<Region> {
        let p = self.wraps_field.get(&l).or_else(|| self.places.get(&l))?;
        Some(p.region())
    }

    /// `len` bytes at `off` past where `addr` points. "All of it" through
    /// a field is all of that field: a callee handed `g.xs` can't reach
    /// `g.width`. Past an index only known at run time, anywhere in the
    /// array it went into.
    fn written(&self, addr: LocalId, off: u32, len: u32) -> Region {
        self.bytes_at(addr, self.place(addr), off, len)
    }

    /// As `written`, for a statement that goes through `addr` to the
    /// bytes it points at (a store, a slot release, a take): through a
    /// `Heap`, those are its block's, not the box's own pointer.
    fn pointee(&self, addr: LocalId, off: u32, len: u32) -> Region {
        self.bytes_at(addr, self.past(addr, self.place(addr)), off, len)
    }

    fn bytes_at(&self, addr: LocalId, p: Place, off: u32, len: u32) -> Region {
        if p.dynamic || p.opaque {
            return p.region();
        }
        let len = match (off, len, p.root != addr && p.block == self.place(addr).block) {
            (0, u32::MAX, true) => self.func.field_addrs.get(&addr).copied().filter(|_| p.len == u32::MAX).unwrap_or(p.len),
            _ => len,
        };
        Region { root: p.root, block: p.block, off: p.off.saturating_add(off), len }
    }

    /// Bytes `[off, off + len)` of `block` in what a callee's parameter
    /// or capture holds, seen from the caller handing it `a`: the
    /// parameter's own bytes are `a`'s.
    fn handed(&self, a: LocalId, block: Blocks, off: u32, len: u32) -> Region {
        let p = self.place(a);
        if block.is_none() {
            return self.bytes_at(a, p, off, len);
        }
        match block.after(p.block, p.off).filter(|_| p.exact()) {
            Some(block) => Region { root: p.root, block, off, len },
            None => Region { root: p.root, block: p.block, off: p.off, len: u32::MAX },
        }
    }

    /// `r` as bytes of what its root is bound to, when the root is a name
    /// bound to a place: `with arr[1] as e` and `for mutate e in arr` on a
    /// fixed array bind `e` to the element where it sits, so `e.v = …`
    /// writes `arr`'s bytes and a view of `arr[1].v` taken before the block
    /// sees it (#3049). The place can be inside another binding (`with
    /// arr[1] as o { with o.bs[0] as e { … } }`), so this follows each
    /// binding out to a root that isn't one. Anything else is `r` itself.
    fn unbound(&self, r: Region) -> Region {
        let mut r = r;
        let mut seen = HashSet::new();
        while let Some(&a) = self.place_bound.get(&r.root).filter(|a| self.places.contains_key(a)) {
            if !seen.insert(r.root) {
                break;
            }
            r = self.handed(a, r.block, r.off, r.len);
        }
        r
    }

    /// `pointee`, when `reach` allows it, as `written_if`.
    fn pointee_if(&self, reach: Reach, addr: LocalId, off: u32, len: u32) -> Option<Region> {
        let p = self.past(addr, self.place(addr));
        (reach == Reach::May || p.exact()).then(|| self.bytes_at(addr, p, off, len))
    }

    /// `written`, when `reach` allows it: a write through a place not known
    /// exactly (`Place::exact`) never surely lands on given bytes.
    fn written_if(&self, reach: Reach, addr: LocalId, off: u32, len: u32) -> Option<Region> {
        (reach == Reach::May || self.place(addr).exact()).then(|| self.written(addr, off, len))
    }

    /// What one statement writes over: a slot released before a new value
    /// goes in, a field emptied with `take`, what a callee writes over
    /// through an argument, and a variable given a whole new value.
    fn writes(&self, stmt: &MirStmt, replaces: &Replaces, reach: Reach) -> Vec<Region> {
        let mut out = Vec::new();
        match &stmt.kind {
            MirStmtKind::ReleaseSlot { addr, offset, ty } => {
                out.extend(self.pointee_if(reach, *addr, *offset, rask_layout::size_of(ty, self.target)));
            }
            MirStmtKind::Call { func, args, .. } if func.is_native(crate::runtime_ops::FIELD_TAKE) => {
                if let Some(MirOperand::Local(a)) = args.first() {
                    let len = match args.get(1) {
                        Some(MirOperand::Constant(MirConst::Int(n))) => *n as u32,
                        _ => u32::MAX,
                    };
                    out.extend(self.pointee_if(reach, *a, 0, len));
                }
            }
            MirStmtKind::Call { args, .. } | MirStmtKind::ClosureCall { args, .. } | MirStmtKind::InterfaceCall { args, .. } => {
                let wrote = match reach {
                    Reach::May => Wrote::Bytes,
                    Reach::Sure => Wrote::Fills,
                };
                out.extend(self.through_call(replaces, stmt).filter(|(_, w, _)| *w == wrote).map(|(r, ..)| r));
                // A function value whose body can't be seen (a parameter
                // `f: |mutate i64|`) may write whatever its type takes
                // `mutate`. Nothing says it surely fills it.
                if let MirStmtKind::ClosureCall { closure, modes, .. } = &stmt.kind {
                    if reach == Reach::May && !self.closure_fn.contains_key(closure) {
                        for (a, _) in args.iter().zip(modes).filter(|(_, m)| **m == ParamMode::Mutate) {
                            if let MirOperand::Local(a) = a {
                                out.push(self.written(*a, 0, u32::MAX));
                            }
                        }
                    }
                }
                for a in args.iter().filter_map(uses::operand_local) {
                    if let Some(&(addr, size)) = self.lends.get(&a) {
                        out.extend(self.written_if(reach, addr, 0, size));
                    }
                }
            }
            MirStmtKind::ZeroAggregate { local } => out.push(Region::new(*local, 0, u32::MAX)),
            MirStmtKind::Assign { dst, .. } if !self.places.contains_key(dst) => {
                out.push(Region::new(*dst, 0, u32::MAX));
            }
            _ => {}
        }
        out
    }

    /// The variables one statement gives away or frees whole: `discard b`,
    /// `keep.push(b)`, `let c = b`. Their storage goes with them, so a view
    /// of one of their fields reads what the new owner may free (#2257).
    fn gives_whole(&self, stmt: &MirStmt, modes: &Modes) -> Vec<LocalId> {
        match &stmt.kind {
            MirStmtKind::Drop { local } => self.whole(*local).into_iter().collect(),
            // `eat(v)` with `v` a `mutate` parameter takes the caller's value
            // out whole through the pointer.
            MirStmtKind::Call { dst, func, args } if func.is_native(crate::runtime_ops::FIELD_TAKE) => {
                let Some(addr) = args.first().and_then(uses::operand_local) else { return Vec::new() };
                let p = self.place(addr);
                let param = self.func.declared_params.iter().any(|d| d.local == p.root)
                    && self.func.params.iter().position(|x| x.id == p.root).and_then(|i| self.func.param_modes.get(i)) == Some(&ParamMode::Mutate);
                if param && p.off == 0 && p.exact() && crate::check::takes_all_of(self.func, p.root, *dst) {
                    vec![p.root]
                } else {
                    Vec::new()
                }
            }
            // Moved into a closure's environment (`spawn { eat(v) }`, a
            // closure handed to a `take` parameter): the closure owns it now.
            MirStmtKind::ClosureCreate { captures, .. } => {
                captures
                    .iter()
                    .filter(|c| !c.by_ref && !c.copy && !c.lent)
                    .filter_map(|c| self.whole(self.slot_read.get(&c.local_id).copied().unwrap_or(c.local_id)))
                    .collect()
            }
            _ => self.hands_on(stmt, modes).into_iter().filter_map(|l| self.whole(l)).collect(),
        }
    }

    /// The locals whose values one statement hands on to a new owner: a
    /// `take` argument, a named variable bound to it, or a struct, tuple,
    /// optional, field or array element it's stored into. As read, before
    /// asking what they hold (`takes_out`, `whole`).
    fn hands_on(&self, stmt: &MirStmt, modes: &Modes) -> Vec<LocalId> {
        let ops: Vec<&MirOperand> = match &stmt.kind {
            MirStmtKind::Call { func, args, .. } => {
                args.iter().enumerate().filter(|(i, _)| keeps_arg(modes, func, *i)).map(|(_, a)| a).collect()
            }
            MirStmtKind::ClosureCall { args, modes: m, .. } => {
                args.iter().zip(m).filter(|(_, m)| **m == ParamMode::Take).map(|(a, _)| a).collect()
            }
            MirStmtKind::Assign { dst, rvalue: MirRValue::Use(op) }
                if self.func.locals.get(*dst).is_some_and(|x| x.name.is_some()) && !self.places.contains_key(dst) =>
            {
                vec![op]
            }
            // Moved into a struct, tuple or optional being built, or into a
            // field or an array element: the new value owns it, and frees it
            // when it goes.
            MirStmtKind::Store { value, .. } | MirStmtKind::ArrayStore { value, .. } => vec![value],
            _ => Vec::new(),
        };
        ops.into_iter().filter_map(uses::operand_local).collect()
    }

    /// The variables one statement takes an owning value out of, however
    /// it got there: handed on (`hands_on`) or freed (`drop`), whole or a
    /// part, directly or through the unnamed temporaries an `if`, `match`,
    /// `??` or `!` passes its result along in. `let o = if c { v } else
    /// { w }` takes `v` out on one path, which is enough.
    fn takes_out(&self, stmt: &MirStmt, modes: &Modes) -> Vec<LocalId> {
        let mut todo = self.hands_on(stmt, modes);
        if let MirStmtKind::Drop { local } = &stmt.kind {
            todo.push(*local);
        }
        let owning = |l: LocalId| {
            matches!(
                self.ty_of(l),
                Some(
                    MirType::Struct(_)
                        | MirType::Enum(_)
                        | MirType::Tuple(_)
                        | MirType::Array { .. }
                        | MirType::Option(_)
                        | MirType::Result { .. }
                        | MirType::Heap(_)
                        | MirType::Container(_)
                )
            )
        };
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        while let Some(l) = todo.pop() {
            if !seen.insert(l) || !owning(l) {
                continue;
            }
            let p = self.place(l);
            if p.root != l {
                out.push(p.root);
                continue;
            }
            if self.func.locals.get(l).is_some_and(|x| x.name.is_some()) {
                out.push(l);
                continue;
            }
            for s in self.func.blocks.iter().flat_map(|b| &b.statements) {
                if let MirStmtKind::Assign { dst, rvalue } = &s.kind {
                    if *dst != l {
                        continue;
                    }
                    match rvalue {
                        MirRValue::Use(MirOperand::Local(u)) => todo.push(*u),
                        rv @ MirRValue::Field { .. } => {
                            if let Some(p) = self.place_of_rvalue(rv, false) {
                                out.push(p.root);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        out
    }

    /// The variables one statement changes where they live: a new value
    /// (`n = 5`, a store over a part), elements written or removed, a
    /// resize, or a `mutate` loan to a call. A closure call's writes come
    /// from its footprint (`limits::check`).
    fn changes(&self, stmt: &MirStmt, replaces: &Replaces, modes: &Modes) -> Vec<Region> {
        let mut out: Vec<Region> = Vec::new();
        // The bytes `l` names: a field of its root, or all of it. A field's
        // address (`mutate g.xs`) carries its size from lowering.
        let part = |l: LocalId| {
            let p = self.place(l);
            let len = match self.func.field_addrs.get(&l) {
                Some(n) if p.len == u32::MAX => *n,
                _ => p.len,
            };
            if !p.exact() {
                return p.region();
            }
            let whole = len == 0 || p.root == l;
            if whole { Region::new(p.root, 0, u32::MAX) } else { Region { len, ..p.region() } }
        };
        match &stmt.kind {
            MirStmtKind::ClosureCall { .. } => return out,
            MirStmtKind::ArrayStore { base, .. } => out.push(part(*base)),
            // Opening `with v[a..b] as part` lends those elements out for
            // writing, as `mutate v[a..b]` does: a closure still reading `v`
            // would see the block's writes. Inside, writes go through `part`,
            // a place of its own (AR9), so the change is counted here.
            MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(v)) } if self.func.writable_views.contains(dst) => {
                out.push(Region::new(*dst, 0, u32::MAX));
                out.extend(self.view_target(*v));
            }
            MirStmtKind::Assign { dst, .. }
                if self.place_bound.contains_key(dst) || self.func.locals.get(*dst).is_some_and(|x| x.name.is_some()) =>
            {
                out.push(Region::new(*dst, 0, u32::MAX));
            }
            MirStmtKind::Call { func, args, .. } => {
                if let Some(m) = modes.of(func) {
                    // A `mutate` cut changes the elements it was cut from.
                    for (a, _) in args.iter().zip(m).filter(|(_, m)| **m == ParamMode::Mutate) {
                        out.extend(uses::operand_local(a).map(|a| self.view_target(a).unwrap_or_else(|| part(a))));
                    }
                }
            }
            _ => {}
        }
        out.extend(self.resizes(stmt, replaces).into_iter().map(|(r, ..)| r));
        out.extend(self.element_writes(stmt, replaces));
        out.extend(self.refills(stmt, replaces, Reach::May));
        // A write to an element, or through a name bound to a place
        // (`for mutate x in v`), changes what holds it. Assigning any other
        // name rebinds it: `g = ...` changes `g`, not the container `g` was
        // read out of.
        let rebinds = match &stmt.kind {
            MirStmtKind::Assign { dst, .. } if !self.place_bound.contains_key(dst) => Some(*dst),
            _ => None,
        };
        out.into_iter()
            .map(|r| match self.containers.get(&r.root).filter(|_| rebinds != Some(r.root)) {
                Some(c) => *c,
                None => match self.place_bound.get(&r.root) {
                    Some(a) => self.containers.get(a).copied().unwrap_or_else(|| part(*a)),
                    None => r,
                },
            })
            .collect()
    }

    /// The variables whose storage view `v` reads.
    fn roots(&self, v: LocalId) -> Vec<LocalId> {
        [self.region(v), self.slot_region(v)].into_iter().flatten().map(|r| r.root).collect()
    }

    /// The variable `l` holds all of, when it owns what a view of it reads:
    /// its fields live in it, or it owns the buffer behind a container
    /// handle (`discard rows` frees the elements a view of `rows[0]`
    /// reads). A `Link` handed on is a copy of the handle: the node stays put.
    fn whole(&self, l: LocalId) -> Option<LocalId> {
        let p = self.place(l);
        let owns = matches!(
            self.ty_of(p.root),
            Some(
                MirType::Struct(_)
                    | MirType::Enum(_)
                    | MirType::Tuple(_)
                    | MirType::Array { .. }
                    | MirType::Option(_)
                    | MirType::Result { .. }
                    | MirType::Heap(_)
                    | MirType::Container(_)
            )
        );
        (owns && p.exact() && p.off == 0 && p.len == u32::MAX).then_some(p.root)
    }

    /// Where one statement puts a new value: what it writes over, plus
    /// a plain store, which releases nothing because the old value was
    /// moved out first (`s.chain = Link(v, Heap(s.chain))`), and a store
    /// into an array element: the one element at a known index, the whole
    /// array at one only known when it runs. With `Reach::Sure`, only the
    /// bytes it surely fills, and an element store fills none: lowering
    /// doesn't put back an element moved out (`arr[1] = id(arr[1])` left
    /// `arr` partly moved and never dropped), so that move stays refused.
    fn refills(&self, stmt: &MirStmt, replaces: &Replaces, reach: Reach) -> Vec<Region> {
        let mut out = self.writes(stmt, replaces, reach);
        match &stmt.kind {
            MirStmtKind::Store { addr, offset, store_size, .. } => {
                out.extend(self.pointee_if(reach, *addr, *offset, *store_size));
            }
            MirStmtKind::ArrayStore { base, index, elem_size, .. } if reach == Reach::May => {
                let at = match index {
                    MirOperand::Constant(MirConst::Int(i)) => u32::try_from(*i).ok().and_then(|i| i.checked_mul(*elem_size)),
                    _ => None,
                };
                // Through a `Heap` the elements are in its block, where a
                // read of `hb[i]` placed them (#3143).
                out.push(match at {
                    Some(at) => self.pointee(*base, at, *elem_size),
                    None => self.pointee(*base, 0, u32::MAX),
                });
            }
            _ => {}
        }
        out
    }

    /// The variant a fresh enum slot is being built as.
    fn payload_of(&self, root: LocalId) -> Option<Wrapper> {
        let ty = &self.func.locals.get(root)?.ty;
        Some(match ty {
            MirType::Option(_) => Wrapper::Some,
            // The tag's first byte: 0 is Ok.
            MirType::Result { .. } => match self.tag_stored(root) {
                Some(0) | None => Wrapper::Ok,
                Some(_) => Wrapper::Err,
            },
            MirType::Enum(e) => Wrapper::Variant { layout: e.id, tag: self.tag_stored(root) },
            _ => return None,
        })
    }

    /// The constant stored at offset 0 of `root`, which is where an enum's
    /// tag goes.
    fn tag_stored(&self, root: LocalId) -> Option<u64> {
        self.func.blocks.iter().flat_map(|b| &b.statements).find_map(|s| match &s.kind {
            MirStmtKind::Store { addr, offset: 0, value: MirOperand::Constant(MirConst::Int(n)), .. }
                if *addr == root =>
            {
                Some(*n as u64)
            }
            _ => None,
        })
    }

    /// What `replaces` says the function a call runs writes over, what it
    /// changes there, and the function's name. A closure's first parameter
    /// is its environment; a write through one of its by-reference captures
    /// lands in the variable captured. A closure handed to the call as an
    /// argument may be run by the callee (`run(|| s.a = …)` with `run`
    /// calling its `f: func()`), so its writes count too, except that
    /// nothing says it surely runs: it fills nothing.
    fn through_call<'s>(&'s self, replaces: &'s Replaces, stmt: &'s MirStmt) -> impl Iterator<Item = (Region, Wrote, FuncId)> + 's {
        let (body, args, first, captures): (Option<FuncId>, &[MirOperand], usize, &[ClosureCapture]) = match &stmt.kind {
            MirStmtKind::Call { func, args, .. } => (func.func_id(), args, 0, &[]),
            MirStmtKind::ClosureCall { closure, args, .. } => match self.closure_fn.get(closure) {
                Some((f, caps)) => (Some(*f), args, 1, caps),
                None => (None, args, 0, &[]),
            },
            // `r.run(|| …)` on an `any Runner`: which body runs isn't known,
            // but the closure handed to it may run there.
            MirStmtKind::InterfaceCall { args, .. } => (None, args, 0, &[]),
            _ => (None, &[], 0, &[]),
        };
        let handed = self.handed_closures(args).flat_map(move |(f, caps)| {
            self.through_body(replaces, f, &[], 1, caps).filter(|(_, w, _)| *w != Wrote::Fills)
        });
        body.into_iter().flat_map(move |b| self.through_body(replaces, b, args, first, captures)).chain(handed)
    }

    /// The closures with a body this frame knows among `args`.
    fn handed_closures<'s>(&'s self, args: &'s [MirOperand]) -> impl Iterator<Item = (FuncId, &'a [ClosureCapture])> + 's {
        args.iter().filter_map(uses::operand_local).filter_map(|a| self.closure_fn.get(&a).copied())
    }

    /// `through_call` for one body `b` run with `args`, the first
    /// `first` of its parameters not among them.
    fn through_body<'s>(&'s self, replaces: &'s Replaces, b: FuncId, args: &'s [MirOperand], first: usize, captures: &'s [ClosureCapture]) -> impl Iterator<Item = (Region, Wrote, FuncId)> + 's {
        replaces.get(&b).into_iter().flatten().filter_map(move |&(via, block, off, len, w)| {
            let a = match via {
                Through::Param(i) => match i.checked_sub(first).and_then(|j| args.get(j)) {
                    Some(MirOperand::Local(a)) => *a,
                    _ => return None,
                },
                Through::Capture(k) => captures.iter().find(|c| c.by_ref && c.offset == k)?.local_id,
            };
            // Filled through an address not known exactly (past an unknown
            // index or an unfollowed pointer): nothing in particular is
            // surely filled.
            if w == Wrote::Fills && !self.place(a).exact() {
                return None;
            }
            // Bytes the callee writes through a `[T]` are the source's
            // elements, wherever in the view they fall.
            Some((self.view_target(a).unwrap_or_else(|| self.handed(a, block, off, len)), w, b))
        })
    }

    /// The storage a `[T]`, or an element address read out of one, points
    /// into: what lowering recorded it was cut from, through copies of
    /// views, down to a variable, parameter or capture. A `with` binding is
    /// a place of its own (type.arrays/AR9): its source is out of reach
    /// for the block, so two bindings never share a target.
    fn view_target(&self, l: LocalId) -> Option<Region> {
        let mut at = *self.view_ptr.get(&l).unwrap_or(&l);
        if self.func.local_ty(at) != Some(&MirType::array_view(self.target)) {
            return None;
        }
        let mut seen = HashSet::new();
        while seen.insert(at) && !self.func.writable_views.contains(&at) {
            match self.func.array_views.get(&at).copied().flatten().or_else(|| self.view_copy.get(&at).copied()) {
                Some(s) => at = *self.view_ptr.get(&s).unwrap_or(&s),
                None => break,
            }
        }
        Some(self.place(at).region())
    }

    /// The containers whose elements one statement frees or writes over:
    /// a call that declares it takes elements (`remove`, `clear`), a store
    /// over an element's owned part (`v[i].names = …`, which may be the
    /// element a view reads), or a call whose body does either.
    fn element_writes(&self, stmt: &MirStmt, replaces: &Replaces) -> Vec<Region> {
        self.element_writes_at(stmt, replaces).into_iter().map(|(r, _)| r).collect()
    }

    /// `element_writes`, each with how many element steps below its
    /// container the written elements sit: only a view that deep or
    /// deeper can read what was freed.
    fn element_writes_at(&self, stmt: &MirStmt, replaces: &Replaces) -> Vec<(Region, u32)> {
        let mut out = Vec::new();
        let region = |p: Place| p.region();
        match &stmt.kind {
            MirStmtKind::Call { func, args, .. } => {
                if func.effects().takes_elements() {
                    if let Some(MirOperand::Local(c)) = args.first() {
                        // A container that is itself an element (`v[0][0] = x`
                        // on a `Vec<Vec<Vec<i64>>>`) belongs to the outer one,
                        // as views cut from it do.
                        let p = self.place(*c);
                        let below = self.depth.get(&p.root).copied().unwrap_or(0);
                        out.push((self.containers.get(&p.root).copied().unwrap_or_else(|| region(p)), below + 1));
                    }
                }
                out.extend(self.through_call(replaces, stmt).filter(|(_, w, _)| *w == Wrote::Elements).map(|(r, ..)| (r, 1)));
            }
            MirStmtKind::ClosureCall { .. } => {
                out.extend(self.through_call(replaces, stmt).filter(|(_, w, _)| *w == Wrote::Elements).map(|(r, ..)| (r, 1)));
            }
            MirStmtKind::ReleaseSlot { addr, .. } => {
                let at = if self.containers.contains_key(addr) { *addr } else { self.place(*addr).root };
                if let Some(c) = self.containers.get(&at) {
                    out.push((*c, self.depth.get(&at).copied().unwrap_or(1)));
                }
            }
            _ => {}
        }
        out
    }

    /// The containers one statement writes inside an element of without
    /// freeing anything: a store through an element's address, an
    /// assignment to a name bound to one, or a store through a `[T]`.
    fn element_stores(&self, stmt: &MirStmt) -> Vec<Region> {
        // Only through an element address: a store into a view's own words
        // builds the view.
        if let MirStmtKind::ArrayStore { base, .. } = &stmt.kind {
            return self.view_ptr.contains_key(base).then(|| self.view_target(*base)).flatten().into_iter().collect();
        }
        let through = match &stmt.kind {
            MirStmtKind::Store { addr, .. } => Some(*addr),
            // `e += 1` on a `for mutate e in xs` item bound in place.
            MirStmtKind::Assign { dst, .. } => self.place_bound.get(dst).copied(),
            _ => None,
        };
        if let Some(r) = through.filter(|a| self.view_ptr.contains_key(a)).and_then(|a| self.view_target(a)) {
            return vec![r];
        }
        let at = match &stmt.kind {
            MirStmtKind::Store { addr, .. } => *addr,
            MirStmtKind::Assign { dst, .. } if self.place_bound.contains_key(dst) => *dst,
            _ => return Vec::new(),
        };
        self.containers.get(&at).or_else(|| self.containers.get(&self.place(at).root)).copied().into_iter().collect()
    }

    /// The containers one statement may change the size or order of, the
    /// word for the change, and the function whose body does it when it
    /// isn't the call itself: a stdlib method declared to (`push`, `sort`),
    /// a call whose body does, and an interface method handed a `mutate`
    /// argument, whose body can't be seen.
    fn resizes(&self, stmt: &MirStmt, replaces: &Replaces) -> Vec<(Region, &'static str, Option<Via>)> {
        let mut out = Vec::new();
        let region = |p: Place| p.region();
        let through = |out: &mut Vec<(Region, &'static str, Option<Via>)>| {
            for (r, w, name) in self.through_call(replaces, stmt) {
                if let Wrote::Size(word) = w {
                    out.push((r, word, Some(Via::Body(name))));
                }
            }
        };
        match &stmt.kind {
            MirStmtKind::Call { func, args, .. } => {
                if let Some(word) = func.effects().resizes() {
                    if let Some(MirOperand::Local(c)) = args.first() {
                        out.push((region(self.place(*c)), word, None));
                    }
                }
                through(&mut out);
            }
            MirStmtKind::ClosureCall { .. } => through(&mut out),
            MirStmtKind::InterfaceCall { args, mutated, method_name, .. } => {
                for (a, _) in args.iter().zip(mutated).filter(|(_, m)| **m) {
                    if let MirOperand::Local(a) = a {
                        out.push((self.written(*a, 0, u32::MAX), "resize", Some(Via::Method(method_name.clone()))));
                    }
                }
            }
            _ => {}
        }
        out
    }

    /// What one statement reads: a value used, stored or captured by value,
    /// and what a callee reads of the arguments it's handed. Naming a place
    /// (`_4 = _3 + 8`, a field read that stays a view) reads nothing yet,
    /// and neither do the address of a store or a release.
    fn reads(&self, stmt: &MirStmt, reads: &Reads, bodies: &HashSet<FuncId>) -> Vec<Region> {
        let whole = |a: LocalId| self.view_target(a).or_else(|| self.region(a)).unwrap_or(Region::new(a, 0, u32::MAX));
        let locals = |ops: &[MirOperand]| ops.iter().filter_map(uses::operand_local).map(whole).collect::<Vec<_>>();
        match &stmt.kind {
            MirStmtKind::Call { func, .. } if func.is_native(crate::runtime_ops::FIELD_TAKE) => Vec::new(),
            MirStmtKind::Call { func, args, .. } if func.func_id().is_some_and(|id| bodies.contains(&id)) => {
                self.read_through(reads, func.func_id().expect("checked above"), args, 0, &[])
            }
            // Calling a function value reads it, even one this frame knows:
            // a task may replace `c` and free the closure being called.
            MirStmtKind::ClosureCall { closure, args, .. } => {
                let through = match self.closure_fn.get(closure) {
                    Some((f, caps)) if bodies.contains(f) => self.read_through(reads, *f, args, 1, caps),
                    _ => locals(args),
                };
                through.into_iter().chain([whole(*closure)]).collect()
            }
            MirStmtKind::Store { value, .. } => locals(std::slice::from_ref(value)),
            MirStmtKind::Assign { dst, .. } if self.places.contains_key(dst) => Vec::new(),
            // Asking whether `h.o` is present reads its tag, not the
            // payload: after `size(h.o!.bag)`, `h.o!.extra` was refused as
            // reading the moved `bag`. A niche option's tag is its payload.
            MirStmtKind::Assign { rvalue: MirRValue::EnumTag { value: MirOperand::Local(b) }, .. }
                if self.ty_of(*b).is_some_and(|t| rask_layout::payload_offset_of(t, self.target) > 0) =>
            {
                let r = whole(*b);
                let tag = rask_layout::payload_offset_of(self.ty_of(*b).expect("checked above"), self.target);
                vec![Region { len: tag.min(r.len), ..r }]
            }
            // Copying a field out reads that field, not its neighbours:
            // `p.x += 1` beside `p.y += 1` touch separate bytes.
            MirStmtKind::Assign { rvalue: rv @ MirRValue::Field { base: MirOperand::Local(b), .. }, .. }
                if !self.containers.contains_key(b) =>
            {
                match self.place_of_rvalue(rv, true) {
                    Some(p) => vec![p.region()],
                    None => vec![whole(*b)],
                }
            }
            MirStmtKind::ClosureCreate { captures, .. } => {
                captures.iter().filter(|c| !c.by_ref).map(|c| whole(c.local_id)).collect()
            }
            MirStmtKind::ReleaseSlot { .. }
            | MirStmtKind::ZeroAggregate { .. }
            | MirStmtKind::BindPlace { .. }
            | MirStmtKind::LoadCapture { .. } => Vec::new(),
            _ => uses::stmt_uses(stmt).into_iter().map(whole).collect(),
        }
    }

    /// What `reads` says the function `name` reads through the arguments
    /// it's handed (`first` and `captures` as for `through_call`).
    fn read_through(&self, reads: &Reads, body: FuncId, args: &[MirOperand], first: usize, captures: &[ClosureCapture]) -> Vec<Region> {
        reads
            .get(&body)
            .into_iter()
            .flatten()
            .filter_map(|&(via, block, off, len)| {
                let a = match via {
                    Through::Param(i) => uses::operand_local(args.get(i.checked_sub(first)?)?)?,
                    Through::Capture(k) => captures.iter().find(|c| c.by_ref && c.offset == k)?.local_id,
                };
                Some(self.handed(a, block, off, len))
            })
            .collect()
    }

    fn terminator_reads(&self, term: &crate::MirTerminator) -> Vec<Region> {
        uses::terminator_uses(term)
            .into_iter()
            .map(|a| self.region(a).unwrap_or(Region::new(a, 0, u32::MAX)))
            .collect()
    }

    /// Where `r` comes in from the caller: a parameter or a by-reference
    /// capture.
    fn way_in(&self, r: &Region) -> Option<Through> {
        if let Some(i) = self.func.params.iter().position(|p| p.id == r.root) {
            // A `take` parameter is this function's own: freeing or
            // writing it changes nothing the caller still holds. Counted,
            // `eat(c[0])` with `eat` dropping its `h` read as `eat` putting
            // a new value in `c[0]`, which hid the give-away.
            if self.func.param_modes.get(i) == Some(&ParamMode::Take) {
                return None;
            }
            return Some(Through::Param(i));
        }
        self.borrowed_captures.get(&r.root).map(|&k| Through::Capture(k))
    }

    fn ty_of(&self, l: LocalId) -> Option<&MirType> {
        self.func.local(l).map(|x| &x.ty)
    }

    fn name_of(&self, l: LocalId) -> Option<String> {
        self.func.locals.get(l).and_then(|x| x.name.clone())
    }

    /// The views one statement hands to something that keeps them.
    fn stored(&self, stmt: &MirStmt, modes: &Modes, program: &Program) -> Vec<(LocalId, Owner)> {
        let mut out = Vec::new();
        match &stmt.kind {
            MirStmtKind::Call { func, args, .. } => {
                for (i, a) in args.iter().enumerate() {
                    if let Some(v) = self.view_op(a).filter(|_| keeps_arg(modes, func, i)) {
                        out.push((v, Owner::TakeArg(modes.written(func))));
                    }
                }
            }
            // `drop(c.v)` frees what `c` still holds, as a `take` argument
            // would keep it.
            MirStmtKind::Drop { local } if self.func.frees.iter().any(|(at, _)| *at == stmt.span) => {
                if let Some(v) = self.view_op(&MirOperand::Local(*local)) {
                    out.push((v, Owner::TakeArg("drop".to_string())));
                }
            }
            // A method called through a box keeps the box if it takes
            // `self` (#2858), and each argument of a `take` parameter.
            MirStmtKind::InterfaceCall { interface_object, method_name, args, taken, takes_receiver, .. } => {
                if *takes_receiver {
                    if let Some(v) = self.view_op(&MirOperand::Local(*interface_object)) {
                        out.push((v, Owner::TakeArg(method_name.clone())));
                    }
                }
                for (a, _) in args.iter().zip(taken).filter(|(_, t)| **t) {
                    if let Some(v) = self.view_op(a) {
                        out.push((v, Owner::TakeArg(method_name.clone())));
                    }
                }
            }
            MirStmtKind::ClosureCall { closure, args, modes, .. } => {
                let callee = self.name_of(*closure).unwrap_or_else(|| "the closure".to_string());
                for (a, m) in args.iter().zip(modes) {
                    if let Some(v) = self.view_op(a).filter(|_| *m == ParamMode::Take) {
                        out.push((v, Owner::TakeArg(callee.clone())));
                    }
                }
            }
            MirStmtKind::Store { addr, offset, value, store_size, field } => {
                let Some(v) = self.view_op(value) else { return out };
                // Into the slot of an answer, or a wrapper that carries the
                // view on (`Some(q.b)` made for a `T?` return).
                let root = self.place(*addr).root;
                if self.answer_slots.contains(&root) || self.func.views.contains_key(&root) {
                    return out;
                }
                // Built out of the place it replaces: what was read moves
                // into the new value.
                if self.region(v).is_some_and(|r| r.overlaps(self.pointee(*addr, *offset, *store_size))) {
                    return out;
                }
                let variable = self.name_of(root);
                out.push((
                    v,
                    match field {
                        Some(f) => Owner::Field {
                            variable,
                            layout: f.layout,
                            field: f.field,
                            place: self.func.stored_places.get(&stmt.span).cloned(),
                        },
                        // The written place as lowering recorded it: `*hv`
                        // writes the payload, and naming the box suggested
                        // `hv = ….clone()`, which overwrites the box.
                        None => match variable {
                            Some(name) => Owner::Variable(self.func.stored_places.get(&stmt.span).cloned().unwrap_or(name)),
                            None => self.payload_of(root).map_or(Owner::Element, Owner::Payload),
                        },
                    },
                ));
            }
            // `d[0] = c[0]` gives `d` what `c` still holds, as `push(c[0])`
            // would (#2478). An element store takes no part of a value
            // apart, so unlike a field store nothing read can be the slot
            // being replaced: `c[1] = c[0]` leaves `c` holding it twice.
            MirStmtKind::ArrayStore { base, value, .. } => {
                let Some(v) = self.view_op(value) else { return out };
                let root = self.place(*base).root;
                if self.answer_slots.contains(&root) || self.func.views.contains_key(&root) {
                    return out;
                }
                out.push((v, Owner::Element));
            }
            MirStmtKind::Assign { dst, rvalue: MirRValue::Use(op) } => {
                if let (Some(v), Some(name)) = (self.view_op(op), self.name_of(*dst)) {
                    if !self.func.views.contains_key(dst) && !self.answer_slots.contains(dst) && !self.copy_of.contains_key(dst) {
                        out.push((v, Owner::Variable(name)));
                    }
                }
            }
            MirStmtKind::Assign { rvalue: MirRValue::WrapSome(op), .. } => {
                if let Some(v) = self.view_op(op) {
                    out.push((v, Owner::Payload(Wrapper::Some)));
                }
            }
            MirStmtKind::ClosureCreate { captures, .. } => {
                for c in captures.iter().filter(|c| !c.by_ref && c.owns.is_some() && !c.lent) {
                    if let Some(v) = self.view_in(c.local_id) {
                        out.push((v, Owner::Closure));
                    }
                }
            }
            MirStmtKind::InterfaceBox { value, interface_name, owns_value: true, .. } => {
                if let Some(v) = self.view_op(value) {
                    out.push((v, Owner::Boxed(interface_name.clone())));
                }
            }
            _ => {}
        }
        out
    }

    /// Who owns the storage `l` is in, when this frame only reads it.
    fn owner_of(&self, l: LocalId) -> Option<super::Lender> {
        super::lender(self.func, self.owner_root(l), false)
    }

    /// The variable whose storage `l`'s value is in, through joins.
    fn owner_root(&self, l: LocalId) -> LocalId {
        let r = self.place(l).root;
        self.joined.get(&r).copied().unwrap_or(r)
    }
}

/// For each sequence loop body, the by-reference captures the frame that
/// creates it can't take apart (`kept_whole` there), by offset. A body
/// nested in another body asks that body, so settle outermost-in; nesting
/// is shallow. Leaves each body's frame holding its answer.
fn seq_kept_of(frames: &mut [Frame]) -> HashMap<FuncId, HashMap<u32, KeptWhole>> {
    let bodies: HashSet<FuncId> = frames.iter().filter(|f| f.func.seq_body.is_some()).map(|f| f.func.id).collect();
    let mut out: HashMap<FuncId, HashMap<u32, KeptWhole>> = HashMap::new();
    for _ in 0..=frames.len() {
        let mut next: HashMap<FuncId, HashMap<u32, KeptWhole>> = HashMap::new();
        for frame in frames.iter() {
            for stmt in frame.func.blocks.iter().flat_map(|b| &b.statements) {
                let MirStmtKind::ClosureCreate { func: body, captures, .. } = &stmt.kind else { continue };
                if !bodies.contains(body) {
                    continue;
                }
                let kept = next.entry(*body).or_default();
                for c in captures.iter().filter(|c| c.by_ref) {
                    // A loop item is kept whole even where its collection
                    // is the frame's own, so ask about the variable first.
                    let root = frame.region(c.local_id).map_or(c.local_id, |r| r.root);
                    if let Some(k) = kept_whole(frame, c.local_id).or_else(|| kept_whole(frame, root)) {
                        kept.insert(c.offset, k);
                    }
                }
            }
        }
        for frame in frames.iter_mut() {
            frame.seq_kept = next.get(&frame.func.id).cloned().unwrap_or_default();
        }
        if next == out {
            break;
        }
        out = next;
    }
    out
}

/// What each function writes over through its parameters, followed through
/// the calls it makes until nothing changes.
fn replaces_of(fns: &[MirFunction], target: Target) -> Replaces {
    let frames: Vec<Frame> = fns.iter().map(|f| Frame::new(f, target)).collect();
    let mut out: Replaces = HashMap::new();
    // A recursive call that hands on an address further into its parameter
    // could grow offsets forever; a few rounds settle any real program.
    for _ in 0..8 {
        let mut changed = false;
        for frame in &frames {
            let mut mine = BTreeSet::new();
            for stmt in frame.func.blocks.iter().flat_map(|b| &b.statements) {
                let bytes = frame.refills(stmt, &out, Reach::May).into_iter().map(|r| (r, Wrote::Bytes));
                let fills = frame.refills(stmt, &out, Reach::Sure).into_iter().map(|r| (r, Wrote::Fills));
                let elements = frame.element_writes(stmt, &out).into_iter().map(|r| (r, Wrote::Elements));
                let sizes = frame.resizes(stmt, &out).into_iter().map(|(r, word, _)| (r, Wrote::Size(word)));
                let inside = frame.element_stores(stmt).into_iter().map(|r| (r, Wrote::ElementBytes));
                // `a[i] = x` on a fixed array reached through a parameter or
                // a by-reference capture writes the caller's array bytes.
                let slots = match &stmt.kind {
                    MirStmtKind::ArrayStore { base, .. } if !frame.view_ptr.contains_key(base) => {
                        Some((frame.pointee(*base, 0, u32::MAX), Wrote::Bytes))
                    }
                    _ => None,
                };
                let inside_callee = frame
                    .through_call(&out, stmt)
                    .filter(|(_, w, _)| *w == Wrote::ElementBytes)
                    .map(|(r, ..)| (r, Wrote::ElementBytes))
                    .collect::<Vec<_>>();
                for (r, e) in bytes.chain(fills).chain(elements).chain(sizes).chain(inside).chain(inside_callee).chain(slots) {
                    if let Some(via) = frame.way_in(&r) {
                        mine.insert((via, r.block, r.off, r.len, e));
                    }
                }
            }
            if mine.is_empty() {
                continue;
            }
            let entry = out.entry(frame.func.id).or_default();
            if *entry != mine {
                *entry = mine;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    out
}

/// What each function reads through its parameters and captures, followed
/// through the calls it makes until nothing changes.
fn reads_of(fns: &[MirFunction], target: Target, bodies: &HashSet<FuncId>) -> Reads {
    let frames: Vec<Frame> = fns.iter().filter(|f| !f.blocks.is_empty()).map(|f| Frame::new(f, target)).collect();
    let mut out: Reads = HashMap::new();
    for _ in 0..8 {
        let mut changed = false;
        for frame in &frames {
            let mut mine = BTreeSet::new();
            for b in &frame.func.blocks {
                let read = b.statements.iter().flat_map(|s| frame.reads(s, &out, bodies)).chain(frame.terminator_reads(&b.terminator));
                for r in read {
                    if let Some(via) = frame.way_in(&r) {
                        mine.insert((via, r.block, r.off, r.len));
                    }
                }
            }
            let entry = out.entry(frame.func.id).or_default();
            if *entry != mine {
                *entry = mine;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    out
}

/// A value this frame owns outright, whose parts can move out one at a time
/// (mem.ownership/O12, O14): a local or a `take` parameter. Not a value the
/// frame was lent, an element a container holds, a `mutate` parameter (the
/// caller would see the hole if a panic came before the part went back), a
/// closure's capture, what a `Heap` holds, or a resource (O15) other
/// than the receiver of one of its own `take self` methods.
fn owns_parts(frame: &Frame, root: LocalId) -> bool {
    kept_whole(frame, root).is_none()
}

/// Why `root` can't lose a part, or `None` when it can (see `owns_parts`).
fn kept_whole(frame: &Frame, root: LocalId) -> Option<KeptWhole> {
    let func = frame.func;
    let param = func.params.iter().position(|p| p.id == root);
    // An unnamed root is a call's result held for a pattern
    // (`if maybe()? as r`): the frame's own, as a variable would be.
    let call_result = || {
        func.blocks.iter().flat_map(|b| &b.statements).any(|s| matches!(&s.kind, MirStmtKind::Call { dst: Some(d), .. } if *d == root))
    };
    if param.is_none() && frame.name_of(root).is_none() && !call_result() {
        return Some(KeptWhole::Other);
    }
    if let Some(lender) = super::lender(func, root, true) {
        return Some(match lender {
            super::Lender::Param { is_mutate: true, .. } => KeptWhole::Mutate,
            super::Lender::Param { .. } => KeptWhole::Borrowed,
            super::Lender::Part { from, .. } => KeptWhole::PartOf { from },
            super::Lender::LoopItem { collection, .. } => KeptWhole::LoopItem { collection },
            super::Lender::With { collection, .. } => KeptWhole::WithItem { collection },
            super::Lender::Capture { .. } => KeptWhole::Capture,
            super::Lender::Const | super::Lender::SequenceItem { .. } => KeptWhole::Other,
        });
    }
    let mode = param
        .and_then(|i| func.param_modes.get(i).copied())
        .or_else(|| func.inlined_params.iter().find(|q| q.local == root).map(|q| q.mode));
    match mode {
        Some(ParamMode::Mutate) => return Some(KeptWhole::Mutate),
        Some(ParamMode::Borrow) => return Some(KeptWhole::Borrowed),
        _ => {}
    }
    // `self` is only ever a method's receiver, so a `take self` one is a
    // method of the resource's own type.
    let own_take_self = param == Some(0) && func.params[0].name.as_deref() == Some("self");
    // An optional's or result's payload is all it holds, so handing it on
    // is handing on the value, which the frame may do with its own
    // (`eat(o!)` with `o: Heap<T>?`); a second read finds it gone.
    let wrapper = matches!(frame.ty_of(root), Some(MirType::Option(_) | MirType::Result { .. }));
    if let Some(rask_check::MoveCause::Resource { type_name }) = func.moving_locals.get(&root) {
        if !own_take_self && !wrapper {
            return Some(KeptWhole::Resource { ty: type_name.clone() });
        }
    }
    if matches!(frame.ty_of(root), Some(MirType::Heap(_))) {
        return Some(KeptWhole::Heap);
    }
    // `l.field` is the node's field, read in place (mem.racks/RK2): the
    // rack still holds the node, and frees the field with it.
    if matches!(frame.ty_of(root), Some(MirType::Link(_))) {
        return Some(KeptWhole::Node);
    }
    if param.is_none() && matches!(frame.ty_of(root), Some(MirType::Ptr)) {
        return Some(KeptWhole::Other);
    }
    // A task block's capture is the block's own (it runs once, and the
    // environment frees only what the block never loaded), so the block may
    // take it apart like a local (#2265). So may a sequence loop's body take
    // apart a variable of the enclosing frame, where the frame could
    // itself (`seq_kept` holds why not: a `mutate` parameter, a loop item,
    // a capture of its own): it is the loop's body as written, so a part
    // moved out is moved out of the frame's variable, a second pass finds
    // the hole (`part_moves` carries what's moved back to the body's
    // entry), and the frame sees what the body moved once the loop is done
    // (`SeqUse`). Any other closure's capture is read again by the next
    // call, which would find the hole.
    let captured = func.blocks.iter().flat_map(|b| &b.statements).find_map(|s| match &s.kind {
        MirStmtKind::LoadCapture { dst, access, offset, .. } if *dst == root && *access != crate::CaptureAccess::Taken => Some(*offset),
        _ => None,
    });
    match captured {
        Some(offset) if func.seq_body.is_some() && func.moving_locals.contains_key(&root) => frame.seq_kept.get(&offset).cloned(),
        Some(_) => Some(KeptWhole::Capture),
        None => None,
    }
}

/// `mut body = req.body` took the field out of `req`: refused where `req`
/// isn't the frame's to take apart (`kept_whole`), since the caller or the
/// container would see the hole. `part_moves` checks the owned case.
fn bound_takes(frame: &Frame) -> Vec<Finding> {
    let func = frame.func;
    let mut out = Vec::new();
    for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
        let MirStmtKind::Call { dst: Some(d), func: callee, args } = &stmt.kind else { continue };
        if !callee.is_native(crate::runtime_ops::FIELD_TAKE) {
            continue;
        }
        let Some(view) = func.field_moves.get(d).and_then(|m| m.bound.as_ref()) else { continue };
        let (Some(MirOperand::Local(a)), Some(MirOperand::Constant(MirConst::Int(n)))) = (args.first(), args.get(1)) else { continue };
        let kept = if frame.place(*a).through() { Some(KeptWhole::Other) } else { kept_whole(frame, frame.written(*a, 0, *n as u32).root) };
        if let Some(kept) = kept {
            out.push(Finding::ViewMutable { view: view.clone(), kept: Some(kept) });
        }
    }
    out
}

/// A field view whose hand-off moves the field out of a value this frame
/// owns, leaving the rest of the value where it is (mem.ownership/O12).
fn moves_a_part(frame: &Frame, v: LocalId) -> bool {
    !moved_parts(frame, v).is_empty()
}

/// What handing on the field view `v` moves out of values the frame owns:
/// nothing when it reads something that can't lose a part.
fn moved_parts(frame: &Frame, v: LocalId) -> Vec<Region> {
    if !matches!(frame.func.views[&v].kind, ViewKind::Field | ViewKind::Payload) || frame.containers.contains_key(&v) || frame.place(v).through() {
        return Vec::new();
    }
    // `(o ?? p!).tags` reads a temporary that joins `o`'s payload and
    // `p`'s: it moves that field out of whichever went in, so both must
    // be the frame's to lose (#2691). So does a field of an `if` or a
    // `match`, or of a name one was bound to (#2873).
    let joined = handed_parts(frame, v);
    if joined.is_empty() {
        return frame.region(v).filter(|r| owns_parts(frame, r.root)).into_iter().collect();
    }
    let parts: Vec<Region> = joined
        .iter()
        .filter(|(_, r, through)| !through && owns_parts(frame, r.root))
        .map(|(_, r, _)| *r)
        .collect();
    if parts.len() != joined.len() {
        return Vec::new();
    }
    // The join leaves the value where it was, so the field goes out of
    // each side, and out of the view's own place too: after `let x = if k
    // { h.b } else { h.c }`, taking `x.items` empties `h.b.items` for a
    // later read of `h`, and `x.items` for a second take through `x`.
    parts.into_iter().chain(frame.region(v)).collect()
}

/// `s.chain = Link(v, Heap(s.chain))`: the value built out of the read
/// goes back where it was read from, so the read moves into it.
/// A write ahead of the read in its own block filled the place before
/// the view was taken (the pair `enumerate` builds each pass), not after.
fn refilled_by_its_statement(frame: &Frame, replaces: &Replaces, v: LocalId) -> bool {
    let func = frame.func;
    let (Some(r), at) = (frame.region(v), func.views[&v].at) else { return false };
    let read = func.blocks.iter().find_map(|b| {
        b.statements.iter().position(|s| uses::stmt_def(s) == Some(v)).map(|i| (b.id, i))
    });
    func.blocks.iter().any(|b| {
        b.statements.iter().enumerate().any(|(i, s)| {
            s.span.start <= at.start
                && at.end <= s.span.end
                && s.span != at
                && read.is_none_or(|(rb, ri)| rb != b.id || i > ri)
                // Freeing the old value puts nothing back: `drop(c[0]!)`
                // releases the box it reads, and is a give-away.
                && !matches!(s.kind, MirStmtKind::ReleaseSlot { .. })
                // The read must be the whole of what's refilled: `s.chain =
                // Link(v, Heap(s.chain))` moves all of the old value into
                // the new one. `v = [v[1], v[0]]` reads one element of what
                // it replaces, and the old array's release frees it.
                && r.len != u32::MAX
                && frame.refills(s, replaces, Reach::Sure).iter().any(|w| w.covers(r) && r.covers(*w))
        })
    })
}

/// Whether the variable called `name` is handed on anywhere in the
/// function, so "read it instead" would point at an empty name.
fn moved_on(frame: &Frame, modes: &Modes, program: &Program, name: &str) -> bool {
    let named: Vec<LocalId> = frame.func.locals.iter().filter(|l| l.name.as_deref() == Some(name)).map(|l| l.id).collect();
    frame.func.blocks.iter().flat_map(|b| &b.statements).any(|s| {
        handed_on(frame, s, modes).iter().any(|(l, _)| named.contains(l))
            || frame.stored(s, modes, program).iter().any(|(v, _)| named.contains(v))
    }) || frame.func.blocks.iter().any(|b| matches!(&b.terminator.kind, MirTerminatorKind::Return { value: Some(MirOperand::Local(l)) } if named.contains(l)))
}

/// Locals that aren't views, handed to something that keeps them: a
/// `take` argument, a store into another place, a new name.
fn handed_on(frame: &Frame, stmt: &MirStmt, modes: &Modes) -> Vec<(LocalId, Owner)> {
    let plain = |op: &MirOperand| uses::operand_local(op).filter(|l| frame.view_in(*l).is_none());
    let mut out = Vec::new();
    match &stmt.kind {
        MirStmtKind::Call { func, args, .. } => {
            for (i, a) in args.iter().enumerate() {
                if let Some(l) = plain(a).filter(|_| keeps_arg(modes, func, i)) {
                    out.push((l, Owner::TakeArg(modes.written(func))));
                }
            }
        }
        MirStmtKind::InterfaceCall { interface_object, method_name, args, taken, takes_receiver, .. } => {
            if *takes_receiver {
                if let Some(l) = plain(&MirOperand::Local(*interface_object)) {
                    out.push((l, Owner::TakeArg(method_name.clone())));
                }
            }
            for (a, _) in args.iter().zip(taken).filter(|(_, t)| **t) {
                if let Some(l) = plain(a) {
                    out.push((l, Owner::TakeArg(method_name.clone())));
                }
            }
        }
        MirStmtKind::ClosureCall { closure, args, modes: ms, .. } => {
            let callee = frame.name_of(*closure).unwrap_or_else(|| "the closure".to_string());
            for (a, m) in args.iter().zip(ms) {
                if let Some(l) = plain(a).filter(|_| *m == ParamMode::Take) {
                    out.push((l, Owner::TakeArg(callee.clone())));
                }
            }
        }
        MirStmtKind::Store { addr, value, field, .. } => {
            if let Some(l) = plain(value) {
                let variable = frame.name_of(frame.place(*addr).root);
                out.push((
                    l,
                    match (field, variable) {
                        (Some(f), variable) => Owner::Field {
                            variable,
                            layout: f.layout,
                            field: f.field,
                            place: frame.func.stored_places.get(&stmt.span).cloned(),
                        },
                        (None, Some(name)) => Owner::Variable(name),
                        (None, None) => Owner::Element,
                    },
                ));
            }
        }
        MirStmtKind::Assign { dst, rvalue: MirRValue::Use(op) } => {
            if let (Some(l), Some(name)) = (plain(op), frame.name_of(*dst)) {
                out.push((l, Owner::Variable(name)));
            }
        }
        MirStmtKind::InterfaceBox { value, interface_name, owns_value: true, .. } => {
            if let Some(l) = plain(value) {
                out.push((l, Owner::Boxed(interface_name.clone())));
            }
        }
        _ => {}
    }
    out
}

/// A value freed or given away whole while a view of its storage lives.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Gone {
    /// The variable, as written.
    pub what: String,
    /// `discard` freed it; otherwise something now owns it.
    pub freed: bool,
}

/// A part moved out of a value: what it was, and where it went.
#[derive(Clone, PartialEq)]
pub struct Take {
    region: Region,
    path: String,
    at: Span,
    into: Option<Owner>,
    /// The pattern's name for `path` (`a` for `p.a`).
    named: Option<String>,
    /// The part moves only at this generic instance's type: a view the
    /// body as written copies (`View::by_instance`).
    by_instance: bool,
    /// The part is gone only on some paths through the statement: a
    /// sequence loop's body moved it on a pass that left the loop.
    maybe: bool,
}

/// A part a sequence loop's body moves out of a variable of the enclosing
/// frame and leaves moved on a way out of the loop: the capture's offset in
/// the environment, and the take, its region relative to the capture.
#[derive(Clone, PartialEq)]
pub struct SeqPart {
    offset: u32,
    take: Take,
}

/// What a sequence loop's body does to the enclosing frame's variables it
/// holds by reference.
#[derive(Clone, PartialEq, Default)]
pub struct SeqUse {
    /// What it leaves moved when the loop is done (`break`, or a last pass).
    done: Vec<SeqPart>,
    /// What it leaves moved by each labelled exit to a loop further out
    /// (`break outer`), by the flag value it raises (`crate::SeqBody`). The
    /// enclosing frame's flag test sends each down its own path, so a part
    /// the body moved just before `break outer` isn't moved again on the
    /// next pass of a loop that never comes. A take on every path to the
    /// exit is certain there: the body ran.
    outer: Vec<(u64, Vec<SeqPart>)>,
    /// What it leaves moved by a `return`, which raises the flag to 1. The
    /// enclosing frame runs its cleanups on the way out, and an `ensure`
    /// there must not read what the body moved (#2947).
    returned: Vec<SeqPart>,
    /// What it reads, moves included: the capture's offset and the bytes,
    /// relative to the capture.
    reads: BTreeSet<(u32, Blocks, u32, u32)>,
}

/// What took the part a read moved out (`field_moves`): the name it was
/// bound to, or the call it was handed to.
fn taker(frame: &Frame, modes: &Modes, t: LocalId) -> Option<Owner> {
    if let Some(n) = frame.name_of(t) {
        return Some(Owner::Variable(n));
    }
    frame.func.blocks.iter().flat_map(|b| &b.statements).find_map(|s| match &s.kind {
        MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(u)) } if *u == t => {
            frame.name_of(*dst).map(Owner::Variable)
        }
        MirStmtKind::Call { func, args, .. } if args.iter().any(|a| uses::operand_local(a) == Some(t)) => {
            Some(Owner::TakeArg(modes.written(func)))
        }
        MirStmtKind::InterfaceCall { method_name, args, taken, .. }
            if args.iter().zip(taken).any(|(a, k)| *k && uses::operand_local(a) == Some(t)) =>
        {
            Some(Owner::TakeArg(method_name.clone()))
        }
        _ => None,
    })
}

/// The parts a variable `l` holds as it's handed on, and the bytes each was
/// read from. A temporary assigned on several paths holds what each path
/// assigns it: `eat(o ?? mk(0))` hands on `o`'s payload when `o` is
/// present, `eat(if c { o! } else { p! })` hands on `o`'s or `p`'s. Missing
/// one let a second `o ?? …` or `p!` read what the first had given away.
fn handed_parts<'f>(frame: &Frame<'f>, l: LocalId) -> Vec<(Option<&'f crate::Part>, Region, bool)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    collect_handed_parts(frame, l, &mut seen, &mut out);
    out
}

fn collect_handed_parts<'f>(frame: &Frame<'f>, l: LocalId, seen: &mut HashSet<LocalId>, out: &mut Vec<(Option<&'f crate::Part>, Region, bool)>) {
    if !seen.insert(l) {
        return;
    }
    let func = frame.func;
    let region_of = |p: Place| p.region();
    let part = func.parts.iter().find(|p| p.local == l).filter(|_| func.moving_locals.contains_key(&l));
    let defs: &[&MirRValue] = frame.assigns.get(&l).map_or(&[], |v| v);
    let named = !func.locals.get(l).is_some_and(|x| x.name.is_none());
    // A temporary joining several values (`o ?? (q ?? h.b)`) holds
    // whichever one came in, not just the one its region names.
    if let Some(part) = part.filter(|_| named || defs.len() < 2) {
        // `match t { (x, n) => … }` reads `t.0` into a temporary and gives
        // `x` a copy of it: `x` holds what the temporary read.
        let held = if frame.region(l).is_some() { l } else { frame.copied_from.get(&l).copied().unwrap_or(l) };
        if let Some(region) = frame.region(held) {
            out.push((Some(part), region, frame.place(held).through()));
            return;
        }
    }
    // A name given a new value later (`mut x = o!`, then `x = mk(0)`) holds
    // whichever it was given last, so only a temporary joins its paths. A
    // name given one value holds what that value holds: `let x = o ?? h.b`
    // holds `o`'s payload or `h.b` (#2873).
    if named {
        if let [MirRValue::Use(MirOperand::Local(s))] = defs[..] {
            if func.locals.get(*s).is_some_and(|x| x.name.is_none()) {
                collect_handed_parts(frame, *s, seen, out);
            }
        }
        return;
    }
    // `(o ?? p!).tags`: a field of a temporary that joins parts is that
    // field of each of them. Without this the take was of a temporary, and
    // `o!.tags` read what had been handed on (#2691).
    if let [MirRValue::Field { base: MirOperand::Local(b), byte_offset, access, .. }] = defs[..] {
        let before = out.len();
        collect_handed_parts(frame, *b, seen, out);
        let len = match access {
            FieldAccess::Word => 8,
            FieldAccess::Sized(n) | FieldAccess::InPlace(n) | FieldAccess::InRegister(n) => *n,
        };
        // A part of unknown size stays whole: the field is somewhere in it.
        if let Some(o) = byte_offset {
            for (_, r, _) in out[before..].iter_mut().filter(|(_, r, _)| r.len != u32::MAX) {
                r.off = r.off.saturating_add(*o);
                r.len = len;
            }
        }
        return;
    }
    // A copy of a join (`_68 = _67` where `(o ?? (q ?? h.b))` nests one
    // `??` in another) holds what the join holds.
    if let [MirRValue::Use(MirOperand::Local(s))] = defs[..] {
        collect_handed_parts(frame, *s, seen, out);
        return;
    }
    if defs.len() < 2 {
        return;
    }
    for &rvalue in defs {
        match rvalue {
            MirRValue::Field { base: MirOperand::Local(b), field_index, byte_offset, access } => {
                // `(o ?? p ?? fresh()).tags`: the payload is read out of a
                // temporary that joins `o` and `p` whole, so the field is
                // that field of each of them, not of the temporary.
                let sources = join_sources(frame, *b, &mut HashSet::new()).unwrap_or_else(|| vec![*b]);
                for src in sources {
                    let field = MirRValue::Field { base: MirOperand::Local(src), field_index: *field_index, byte_offset: *byte_offset, access: access.clone() };
                    if let Some(p) = frame.place_of_rvalue(&field, false) {
                        out.push((part, region_of(p), p.through()));
                    }
                }
            }
            MirRValue::Use(MirOperand::Local(s)) => {
                let before = out.len();
                collect_handed_parts(frame, *s, seen, out);
                // A `Heap<T>?` keeps `none` in the pointer, so its payload is
                // the whole optional. A side that reads other storage
                // (`o ?? h.b`) is a side too: without it, the field of
                // `h.b` read as `o`'s alone, and handing it on freed what
                // a borrowed `h` still held. So is one that reads a field
                // when the join is an `if` or a `match`, which no pattern
                // made a part (#2873).
                if out.len() == before && (frame.region(*s).is_some() || part.is_some_and(|p| frame.place(*s).root == p.root)) {
                    let p = frame.place(*s);
                    out.push((part, region_of(p), p.through()));
                }
            }
            _ => {}
        }
    }
}

/// The values a temporary joins whole, when every path assigns it one
/// (`_18 = o` or `_18 = p` for `o ?? p`), through joins of joins. `None`
/// for anything else.
fn join_sources(frame: &Frame, l: LocalId, seen: &mut HashSet<LocalId>) -> Option<Vec<LocalId>> {
    let func = frame.func;
    if !seen.insert(l) || !func.locals.get(l).is_some_and(|x| x.name.is_none()) {
        return None;
    }
    let defs: &[&MirRValue] = frame.assigns.get(&l).map_or(&[], |v| v);
    if defs.len() < 2 {
        return None;
    }
    let mut out = Vec::new();
    for &d in defs {
        let MirRValue::Use(MirOperand::Local(s)) = d else { return None };
        match join_sources(frame, *s, seen) {
            Some(more) => out.extend(more),
            None => out.push(*s),
        }
    }
    Some(out)
}

/// Parts moved out of a value and then read, or the value used whole,
/// before the part is assigned again (mem.ownership/O12, O13,
/// mem.parameters/PM7). The part holds nothing in between.
///
/// A part moves out where it's handed to an owner (`keep.push(o.list)`),
/// where `let (n, list) = t` binds it, and where `let old = p.f` reads it
/// ahead of `p.f = …`.
fn part_moves(frame: &Frame, modes: &Modes, program: &Program) -> Vec<Finding> {
    part_flow(frame, modes, program).0
}

/// The parts moved out of values this frame owns that a later read finds
/// gone; and, for a sequence loop's body, what it leaves moved of the
/// enclosing frame's variables (`SeqUse`).
fn part_flow(frame: &Frame, modes: &Modes, program: &Program) -> (Vec<Finding>, SeqUse) {
    let func = frame.func;
    let replaces = &program.replaces;
    let mut takes: Vec<Take> = Vec::new();
    let mut made: HashMap<(usize, usize), Vec<usize>> = HashMap::new();
    let mut walks_astray = Vec::new();
    // The sequence loop bodies this frame makes, by the closure's local.
    let seq_bodies: HashMap<LocalId, (&SeqUse, &Vec<ClosureCapture>, Option<LocalId>)> = func
        .blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|s| match &s.kind {
            MirStmtKind::ClosureCreate { dst, func: body, captures, .. } => {
                Some((*dst, (program.seq_uses.get(body)?, captures, modes.seq_flag(*body, captures))))
            }
            _ => None,
        })
        .collect();
    // The captures this frame holds by reference, as a sequence loop's
    // body: their locals, by offset.
    let offsets: HashMap<LocalId, u32> = match func.seq_body {
        Some(_) => func
            .blocks
            .iter()
            .flat_map(|b| &b.statements)
            .filter_map(|s| match &s.kind {
                MirStmtKind::LoadCapture { dst, offset, access, .. } if *access != crate::CaptureAccess::Taken => Some((*dst, *offset)),
                _ => None,
            })
            .collect(),
        None => HashMap::new(),
    };
    // Takes that happen on the way from a block to the next: what a
    // sequence loop's body left moved, by the way out it took.
    let mut edge: HashMap<(usize, BlockId), Vec<usize>> = HashMap::new();
    for (bi, b) in func.blocks.iter().enumerate() {
        for (si, stmt) in b.statements.iter().enumerate() {
            let mut here = Vec::new();
            // `for c in s.chars() { out.push(t.a); break }`: running the
            // loop may move what its body moves of `t`.
            let args = match &stmt.kind {
                MirStmtKind::Call { args, .. } | MirStmtKind::ClosureCall { args, .. } => args.as_slice(),
                _ => &[],
            };
            for (body, captures, flag) in args.iter().filter_map(uses::operand_local).filter_map(|a| seq_bodies.get(&a)) {
                let take_of = |part: &SeqPart, maybe: bool| {
                    let c = captures.iter().find(|c| c.offset == part.offset)?;
                    let at = frame.region(c.local_id).unwrap_or(Region::new(c.local_id, 0, u32::MAX));
                    let region = at.inner(part.take.region.block, part.take.region.off, part.take.region.len);
                    Some(Take { region, maybe, ..part.take.clone() })
                };
                // `switch flag [1: …, k: …, default: …]` right after: the
                // flag the body raised says how it left, and each way out
                // leaves moved what the body moved on its way there. The
                // sequence may have been empty unless the body raised it.
                let test = match &b.terminator.kind {
                    MirTerminatorKind::Switch { value: MirOperand::Local(f), cases, .. } if Some(*f) == *flag => {
                        Some(cases)
                    }
                    _ => None,
                };
                let Some(cases) = test else {
                    here.extend(body.done.iter().filter_map(|p| take_of(p, true)));
                    continue;
                };
                for to in cfg::successors(&b.terminator) {
                    let new: Vec<Take> = match cases.iter().find(|(_, t)| *t == to).map(|(k, _)| *k) {
                        // A `return` leaves the enclosing function too,
                        // through its cleanups.
                        Some(1) => body.returned.iter().filter_map(|p| take_of(p, p.take.maybe)).collect(),
                        Some(k) => body.outer.iter().filter(|(o, _)| *o == k).flat_map(|(_, parts)| parts).filter_map(|p| take_of(p, p.take.maybe)).collect(),
                        None => body.done.iter().filter_map(|p| take_of(p, true)).collect(),
                    };
                    let ids = edge.entry((bi, to)).or_default();
                    ids.extend(takes.len()..takes.len() + new.len());
                    takes.extend(new);
                }
            }
            if let MirStmtKind::Call { dst: Some(d), func: callee, args } = &stmt.kind {
                if callee.is_native(crate::runtime_ops::FIELD_TAKE) {
                    if let (Some(m), Some(MirOperand::Local(a)), Some(MirOperand::Constant(MirConst::Int(n)))) =
                        (func.field_moves.get(d), args.first(), args.get(1))
                    {
                        let region = taken_from(frame, *a, *n);
                        if m.walk && !walk_lands(frame, replaces, region, m.at) {
                            walks_astray.push(Finding::BoxTakenFromPart {
                                path: m.path.clone(),
                                root: frame.name_of(region.root).unwrap_or_else(|| m.path.clone()),
                                at: m.at,
                            });
                            continue;
                        }
                        here.push(Take { region, path: m.path.clone(), at: m.at, into: taker(frame, modes, *d), named: None, by_instance: false, maybe: false });
                    }
                }
                // `o.bag.finish()` with `finish(take self)`: the call takes
                // the field.
                let receiver = args.first().and_then(|a| frame.view_op(a));
                if let Some(v) = receiver.filter(|&v| program.consumes_receiver(callee) && keeps_arg(modes, callee, 0)) {
                    let written = modes.written(callee);
                    for region in moved_parts(frame, v) {
                        here.push(Take {
                            region,
                            path: func.views[&v].path.clone(),
                            at: stmt.span,
                            into: Some(Owner::TakeArg(written.clone())),
                            named: None,
                            by_instance: func.views[&v].by_instance,
                            maybe: false,
                        });
                    }
                }
            }
            // `if o? as t { keep.push(t) }`: a name a pattern bound out of
            // a value this frame owns, handed on.
            for (l, into) in handed_on(frame, stmt, modes) {
                // A part that copies (`let l = t.at!`, a link) leaves the
                // original where it was, so `handed_parts` skips it. So does
                // a copied field of a part (`newest_seq = found.seq`), which
                // `handed_parts` narrows to without asking its type (#3030).
                if func.local_ty(l).is_some_and(|ty| program.copy.is_copy(ty)) {
                    continue;
                }
                for (part, region, through) in handed_parts(frame, l) {
                    let Some(part) = part else { continue };
                    if region.root != part.root || !owns_parts(frame, region.root) || through {
                        continue;
                    }
                    let path = part.shown.clone().or_else(|| frame.name_of(l)).unwrap_or_else(|| part.from.clone());
                    let named = frame.name_of(l).filter(|n| part.shown.is_some() && *n != path);
                    here.push(Take { region, path, at: stmt.span, into: Some(into.clone()), named, by_instance: false, maybe: false });
                }
            }
            for (v, into) in frame.stored(stmt, modes, program) {
                if refilled_by_its_statement(frame, replaces, v) {
                    continue;
                }
                for region in moved_parts(frame, v) {
                    here.push(Take { region, path: func.views[&v].path.clone(), at: stmt.span, into: Some(into.clone()), named: None, by_instance: func.views[&v].by_instance, maybe: false });
                }
            }
            if !here.is_empty() {
                let ids = (takes.len()..takes.len() + here.len()).collect();
                takes.extend(here);
                made.insert((bi, si), ids);
            }
        }
    }
    // `drop(h)` of a box that holds a resource: freeing it would lose the
    // resource, unless every path got here having moved it out.
    let losing = |l: LocalId| func.hand_drops.iter().position(|d| d.block == l && d.loses.is_some());
    // What a statement reads, with every argument of a call read whole: a
    // value handed to a call is used whole, whatever the callee then reads.
    // A temporary that holds a part on one path (`o ?? mk(0)`) reads that
    // part when it's used.
    let whole = |l: LocalId| -> Vec<Region> {
        if let Some(r) = frame.region(l) {
            return vec![r];
        }
        let held: Vec<Region> = handed_parts(frame, l).into_iter().map(|(_, r, _)| r).collect();
        if held.is_empty() { vec![Region::new(l, 0, u32::MAX)] } else { held }
    };
    let reads_of = |stmt: &MirStmt| -> Vec<Region> {
        // `discard t` releases what `t` still holds; nothing reads it.
        if matches!(stmt.kind, MirStmtKind::Drop { .. }) {
            return Vec::new();
        }
        let mut out = frame.reads(stmt, &program.reads, &program.bodies);
        match &stmt.kind {
            MirStmtKind::Call { func: callee, args, .. } if callee.is_native(crate::runtime_ops::FIELD_TAKE) => {
                if let (Some(MirOperand::Local(a)), Some(MirOperand::Constant(MirConst::Int(n)))) = (args.first(), args.get(1)) {
                    out.push(taken_from(frame, *a, *n));
                }
            }
            // Handing a value on uses all of it. A borrowed argument reads
            // what the callee's summary says, which `reads` already has.
            MirStmtKind::Call { func: callee, args, .. } => {
                let taken = args.iter().enumerate().filter(|(i, _)| keeps_arg(modes, callee, *i));
                out.extend(taken.filter_map(|(_, a)| uses::operand_local(a)).flat_map(whole));
            }
            MirStmtKind::ClosureCall { args, .. } => {
                out.extend(args.iter().filter_map(uses::operand_local).flat_map(whole));
            }
            // A sequence loop's body reads what its summary says of each
            // capture it holds by reference. What any other closure's body
            // reads of a capture isn't known here, so a capture counts as
            // reading all of it.
            MirStmtKind::ClosureCreate { dst, captures, .. } => match seq_bodies.get(dst) {
                Some((body, _, _)) => {
                    for c in captures.iter() {
                        if !c.by_ref {
                            out.extend(whole(c.local_id));
                            continue;
                        }
                        let at = frame.region(c.local_id).unwrap_or(Region::new(c.local_id, 0, u32::MAX));
                        out.extend(body.reads.iter().filter(|(k, ..)| *k == c.offset).map(|&(_, block, off, len)| at.inner(block, off, len)));
                    }
                }
                None => out.extend(captures.iter().flat_map(|c| whole(c.local_id))),
            },
            _ => {}
        }
        out
    };
    let mut summary = SeqUse::default();
    for b in &func.blocks {
        let read = b.statements.iter().flat_map(|s| reads_of(s)).chain(frame.terminator_reads(&b.terminator));
        summary.reads.extend(read.filter_map(|r| Some((*offsets.get(&r.root)?, r.block, r.off, r.len))));
    }
    if takes.is_empty() {
        let mut found = walks_astray;
        found.extend(func.hand_drops.iter().filter_map(|d| {
            Some(Finding::HeapDropLoses { ty: d.loses.clone()?, param: d.loses_param.clone(), at: d.at })
        }));
        return (found, summary);
    }
    // `size(r)`: a borrowing call handed the whole value, which reads
    // the part through its summary.
    let readers_of = |stmt: &MirStmt| -> Vec<(LocalId, String)> {
        let MirStmtKind::Call { func: callee, args, .. } = &stmt.kind else { return Vec::new() };
        let written = modes.written(callee);
        args.iter()
            .enumerate()
            .filter(|(i, _)| !keeps_arg(modes, callee, *i))
            .filter_map(|(_, a)| uses::operand_local(a))
            .filter(|l| frame.view_in(*l).is_none())
            .map(|l| (l, written.clone()))
            .collect()
    };
    // Where a read is shown: a destructure's statements carry no span of
    // their own.
    let site = |stmt: &MirStmt| match &stmt.kind {
        MirStmtKind::Call { dst: Some(d), .. } => func.field_moves.get(d).map_or(stmt.span, |m| m.at),
        _ => stmt.span,
    };

    // Which takes may have run, and which must have, at a block's start.
    #[derive(Clone, PartialEq)]
    struct Live {
        may: BTreeSet<usize>,
        must: BTreeSet<usize>,
    }
    let run = |bi: usize,
               live: &mut Live,
               report: &mut dyn FnMut(usize, &Region, Span, bool, Option<String>, bool),
               lost: &mut dyn FnMut(usize)| {
        let block = &func.blocks[bi];
        let mut check = |reads: Vec<Region>, at: Span, readers: &[(LocalId, String)], live: &Live, write: bool| {
            // One report per read: of the whole value when any of its
            // reads covers it, else of the part.
            let hits = reads.iter().flat_map(|r| live.may.iter().filter(|t| r.overlaps(takes[**t].region)).map(move |t| (*t, r)));
            if let Some((t, r)) = hits.max_by_key(|(t, r)| (r.off == 0 && r.len == u32::MAX, live.must.contains(t))) {
                let reader = readers.iter().find(|(l, _)| *l == r.root).map(|(_, n)| n.clone());
                report(t, r, at, live.must.contains(&t), reader, write);
            }
        };
        for (si, stmt) in block.statements.iter().enumerate() {
            // `drop(hv)` of a box holding a handle reads the handle out only
            // to free it (`_h = *hv; rask_vec_free(_h)`). That pair is the
            // box's `ReleaseSlot`: it reads nothing and leaves the slot
            // empty, which after a move out it already was.
            let frees_slot = match (&stmt.kind, block.statements.get(si + 1).map(|n| &n.kind)) {
                (
                    MirStmtKind::Assign { dst, rvalue: MirRValue::Deref(MirOperand::Local(b)) },
                    Some(MirStmtKind::Call { dst: None, func: f, args }),
                ) if f.consumes_receiver() && matches!(args.as_slice(), [MirOperand::Local(h)] if h == dst) => {
                    func.local_ty(*b).filter(|t| matches!(t, MirType::Heap(_))).map(|_| taken_from(frame, *b, 0))
                }
                _ => None,
            };
            // The box's release: a resource still in it is lost. A move out
            // empties the box's whole slot (`taken_from`).
            let released = match &stmt.kind {
                // A payload write releases the old payload too; whether that
                // loses it is the write's question (`overwrites`).
                MirStmtKind::ReleaseSlot { addr, offset: 0, .. } if !func.linear_writes.iter().any(|w| w.at == stmt.span) => {
                    losing(*addr).map(|d| (d, *addr))
                }
                MirStmtKind::Assign { rvalue: MirRValue::Deref(MirOperand::Local(b)), .. } if frees_slot.is_some() => {
                    losing(*b).map(|d| (d, *b))
                }
                _ => None,
            };
            if let Some((d, b)) = released {
                let slot = taken_from(frame, b, 0);
                if !live.must.iter().any(|t| takes[*t].region.covers(slot)) {
                    lost(d);
                }
            }
            if let Some(slot) = frees_slot {
                live.may.retain(|t| !slot.covers(takes[*t].region));
                live.must.retain(|t| !slot.covers(takes[*t].region));
            } else {
                check(reads_of(stmt), site(stmt), &readers_of(stmt), live, false);
            }
            let is_take = matches!(&stmt.kind, MirStmtKind::Call { func: f, .. } if f.is_native(crate::runtime_ops::FIELD_TAKE));
            if !is_take {
                let refills = frame.refills(stmt, replaces, Reach::May);
                // `o.a.n = 5` with `o.a` moved out: a write into the hole
                // that doesn't fill all of it.
                let into: Vec<Region> = refills
                    .iter()
                    .filter(|w| live.may.iter().any(|t| w.overlaps(takes[*t].region) && !w.covers(takes[*t].region)))
                    .copied()
                    .collect();
                check(into, site(stmt), &[], live, true);
                let fills = frame.refills(stmt, replaces, Reach::Sure);
                let filled = |t: &usize| fills.iter().any(|w| w.covers(takes[*t].region));
                live.may.retain(|t| !filled(t));
                live.must.retain(|t| !filled(t));
            }
            // A variable given a whole new value is full again: `slot` in
            // `for slot in xs.take_all()` is fresh on every pass.
            let defined = match &stmt.kind {
                MirStmtKind::Assign { dst, .. } => Some(*dst),
                MirStmtKind::Call { dst, .. } | MirStmtKind::ClosureCall { dst, .. } => *dst,
                _ => None,
            };
            if let Some(d) = defined {
                live.may.retain(|t| takes[*t].region.root != d);
                live.must.retain(|t| takes[*t].region.root != d);
            }
            // `f(a.items, a)`, or a closure carrying both `tmp` and `a`: the
            // same statement hands the part on and uses the whole.
            let new: BTreeSet<usize> = made.get(&(bi, si)).into_iter().flatten().copied().collect();
            if !new.is_empty() {
                // The callee reading the part it's handed is not a second use.
                let is_part = |op: &MirOperand| uses::operand_local(op).is_some_and(|l| { let w = whole(l); new.iter().any(|t| w.contains(&takes[*t].region)) });
                let rest = match &stmt.kind {
                    MirStmtKind::Call { dst, func: callee, args } => {
                        let args = args.iter().map(|a| if is_part(a) { MirOperand::Constant(MirConst::Int(0)) } else { a.clone() }).collect();
                        MirStmt { kind: MirStmtKind::Call { dst: *dst, func: callee.clone(), args }, ..stmt.clone() }
                    }
                    _ => stmt.clone(),
                };
                let others: Vec<Region> =
                    reads_of(&rest).into_iter().filter(|r| !new.iter().any(|t| takes[*t].region == *r)).collect();
                check(others, site(stmt), &[], &Live { may: new.clone(), must: new.clone() }, false);
            }
            for t in new {
                live.may.insert(t);
                if !takes[t].maybe {
                    live.must.insert(t);
                }
            }
        }
        check(frame.terminator_reads(&block.terminator), block.terminator.span, &[], live, false);
    };
    let index: HashMap<BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    // Carry what's live at each block's start forward from `work`.
    let settle = |entry: &mut Vec<Option<Live>>, mut work: Vec<BlockId>| {
        while let Some(b) = work.pop() {
            let bi = index[&b];
            let Some(mut live) = entry[bi].clone() else { continue };
            run(bi, &mut live, &mut |_, _, _, _, _, _| {}, &mut |_| {});
            // A sequence loop's body that goes on to the next item runs again
            // from its entry, with what this pass moved still gone.
            let again = func.seq_body.as_ref().filter(|seq| func.blocks[bi].id == seq.next).map(|_| func.entry_block);
            for s in cfg::successors(&func.blocks[bi].terminator).into_iter().chain(again) {
                let Some(&si) = index.get(&s) else { continue };
                let mut live = live.clone();
                for &t in edge.get(&(bi, s)).into_iter().flatten() {
                    live.may.insert(t);
                    if !takes[t].maybe {
                        live.must.insert(t);
                    }
                }
                let next = match &entry[si] {
                    Some(e) => Live {
                        may: e.may.union(&live.may).copied().collect(),
                        must: e.must.intersection(&live.must).copied().collect(),
                    },
                    None => live,
                };
                if entry[si].as_ref() != Some(&next) {
                    entry[si] = Some(next);
                    if !work.contains(&s) {
                        work.push(s);
                    }
                }
            }
        }
    };
    let mut entry: Vec<Option<Live>> = vec![None; func.blocks.len()];
    entry[index[&func.entry_block]] = Some(Live { may: BTreeSet::new(), must: BTreeSet::new() });
    settle(&mut entry, vec![func.entry_block]);

    // What a sequence loop's body may leave moved of the enclosing frame's
    // variables: the takes out of a capture live where the body hands back
    // to the loop, by the way out. A `return` out of the enclosing function
    // still runs that function's cleanups, which may read what it moved.
    if let Some(seq) = &func.seq_body {
        let after = |bi: usize, e: &Live| {
            let mut live = e.clone();
            run(bi, &mut live, &mut |_, _, _, _, _, _| {}, &mut |_| {});
            live
        };
        let part = |t: usize, maybe: bool| {
            let &offset = offsets.get(&takes[t].region.root)?;
            Some(SeqPart { offset, take: Take { maybe, ..takes[t].clone() } })
        };
        let mut left = BTreeSet::new();
        for (bi, e) in entry.iter().enumerate() {
            let block = &func.blocks[bi];
            let (Some(e), MirTerminatorKind::Return { .. }) = (e, &block.terminator.kind) else { continue };
            if block.id != seq.returns && block.id != seq.outer {
                left.extend(after(bi, e).may);
            }
        }
        summary.done = left.into_iter().filter_map(|t| part(t, true)).collect();
        if let Some(&ri) = index.get(&seq.returns) {
            if let Some(e) = &entry[ri] {
                let live = after(ri, e);
                summary.returned = live.may.iter().filter_map(|t| part(*t, !live.must.contains(t))).collect();
            }
        }
        // A labelled exit raises the flag to its own value and then heads
        // for `seq.outer`, where they all meet: follow each from where it
        // raises the flag, so `break a` and `continue a` keep apart.
        let mut outer: BTreeMap<u64, Live> = BTreeMap::new();
        if let (Some(flag), Some(&oi)) = (seq.flag, index.get(&seq.outer)) {
            for (bi, e) in entry.iter().enumerate() {
                let Some(e) = e else { continue };
                let block = &func.blocks[bi];
                let raised = block.statements.iter().find_map(|s| match &s.kind {
                    MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(k))) }
                        if *dst == flag && *k >= crate::lower::OUTER_EXIT_BASE =>
                    {
                        Some(*k as u64)
                    }
                    _ => None,
                });
                let Some(k) = raised else { continue };
                let mut from: Vec<Option<Live>> = vec![None; func.blocks.len()];
                from[bi] = Some(e.clone());
                settle(&mut from, vec![block.id]);
                let Some(there) = &from[oi] else { continue };
                let live = after(oi, there);
                let met = match outer.remove(&k) {
                    Some(o) => Live { may: o.may.union(&live.may).copied().collect(), must: o.must.intersection(&live.must).copied().collect() },
                    None => live,
                };
                outer.insert(k, met);
            }
        }
        summary.outer = outer
            .into_iter()
            .map(|(k, live)| (k, live.may.iter().filter_map(|t| part(*t, !live.must.contains(t))).collect::<Vec<_>>()))
            .filter(|(_, parts)| !parts.is_empty())
            .collect();
    }

    let root_name = |root: LocalId, path: &str| {
        frame
            .name_of(root)
            .or_else(|| func.params.iter().find(|p| p.id == root).and_then(|p| p.name.clone()))
            .unwrap_or_else(|| path.split('.').next().unwrap_or(path).to_string())
    };
    let mut seen = BTreeSet::new();
    let mut found = Vec::new();
    let mut lost_at = BTreeSet::new();
    for (bi, e) in entry.iter().enumerate() {
        let Some(e) = e else { continue };
        let mut live = e.clone();
        let mut lost = |d: usize| {
            lost_at.insert(d);
        };
        run(bi, &mut live, &mut |t, read, at, must, reader, write| {
            if !seen.insert((at.start, at.end)) {
                return;
            }
            let take = &takes[t];
            let when = if must {
                super::error::MovedWhen::Always
            } else if take.at.start >= at.start && super::runs_again(func, func.blocks[bi].id) {
                // A read written before the move reaches it only by coming
                // round again, unless it runs on the way out: an `ensure`
                // sits above what it reads.
                super::error::MovedWhen::EarlierPass
            } else {
                super::error::MovedWhen::OnePath
            };
            found.push(Finding::PartMissing {
                path: take.path.clone(),
                root: root_name(take.region.root, &take.path),
                whole: read.off == 0 && read.len == u32::MAX,
                moved_at: take.at,
                into: take.into.clone(),
                kept: match &take.into {
                    Some(Owner::Variable(name)) => !moved_on(frame, modes, program, name),
                    _ => false,
                },
                reader,
                when,
                named: take.named.clone(),
                write,
                at,
                by_instance: take.by_instance,
            });
        }, &mut lost);
    }
    // `o!.1.len()` reads `o` to unwrap it, then `.1`: one read as written,
    // reported once, at the outermost.
    let span_of = |f: &Finding| match f {
        Finding::PartMissing { at, moved_at, .. } => (*at, *moved_at),
        _ => unreachable!("part_moves reports PartMissing only"),
    };
    let inner: Vec<bool> = found
        .iter()
        .map(|f| {
            let (at, moved) = span_of(f);
            found.iter().any(|g| {
                let (outer, m) = span_of(g);
                m == moved && outer != at && outer.start <= at.start && at.end <= outer.end
            })
        })
        .collect();
    let mut keep = inner.into_iter().map(|i| !i);
    found.retain(|_| keep.next().unwrap_or(true));
    found.extend(walks_astray);
    found.extend(lost_at.into_iter().filter_map(|d| {
        let d = &func.hand_drops[d];
        Some(Finding::HeapDropLoses { ty: d.loses.clone()?, param: d.loses_param.clone(), at: d.at })
    }));
    (found, summary)
}

/// What a `rask_field_take` of `n` bytes from `a` empties. Out of a box
/// (`mut b = *hb`) the hole is the box's payload, which releasing the
/// payload or writing a new box over the slot fills: `h.t = *n` with `n`
/// the box at `h.t.a`.
fn taken_from(frame: &Frame, a: LocalId, n: i64) -> Region {
    let len = match frame.func.local_ty(a) {
        Some(MirType::Heap(t)) => rask_layout::size_of(t.as_ref(), frame.target),
        _ => n as u32,
    };
    frame.pointee(a, 0, len)
}

/// Whether the assignment around the read at `at` writes over all of the
/// box the read takes from (`region`): `h.t = *n` with `n` the box at
/// `h.t.a` does, `h.u = *n` doesn't. The take itself writes through the
/// box, so it doesn't count.
fn walk_lands(frame: &Frame, replaces: &Replaces, region: Region, at: Span) -> bool {
    frame.func.blocks.iter().flat_map(|b| &b.statements).any(|s| {
        !matches!(&s.kind, MirStmtKind::Call { func, .. } if func.is_native(crate::runtime_ops::FIELD_TAKE))
            && s.span.start <= at.start
            && at.end <= s.span.end
            && (matches!(&s.kind, MirStmtKind::Assign { dst, .. } if *dst == region.root)
                || frame.refills(s, replaces, Reach::Sure).iter().any(|w| w.covers(region)))
    })
}

/// What changes the size, order or whole value of a collection inside a
/// `with` block or loop holding a place in it (mem.borrowing/W2,
/// ctrl.loops/LP8, LP14).
fn held_changes(frame: &Frame, replaces: &Replaces, modes: &Modes) -> Vec<Finding> {
    let func = frame.func;
    let index: HashMap<BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    let mut found = Vec::new();
    for hold in &func.holds {
        // An array walked where it sits inside a vector's or map's element
        // (`for mutate c in v[0].cells`) moves when that container grows:
        // the hold covers the container, as a walk over a vector field does.
        let inside = frame.containers.get(&frame.place(hold.source).root).copied();
        let held = match (inside, hold.part) {
            (Some(container), _) => container,
            (None, Some((off, len))) => frame.written(hold.source, off, len),
            (None, None) => frame.region(hold.source).unwrap_or(Region::new(hold.source, 0, u32::MAX)),
        };
        // A plain `for` may not write what it walks (ctrl.loops/LP8). A walk
        // over links is a walk over handles: writing a node through one
        // writes the rack, not the list of links (mem.racks/RK12).
        let read_only = hold.form == crate::HoldForm::For
            && !func.loop_items.iter().any(|li| {
                li.at == hold.at && link_like(frame.ty_of(li.local))
            });
        let mut reported = HashSet::new();
        let report = |operation, via, at| Finding::HeldChanged {
            collection: hold.collection.clone(),
            form: hold.form,
            held_at: hold.at,
            operation,
            via,
            at,
        };
        for &(b, i) in &hold.body {
            let Some(stmt) = index.get(&b).and_then(|&bi| func.blocks[bi].statements.get(i)) else { continue };
            let bound = if matches!(stmt.kind, MirStmtKind::Call { .. }) { hold.bindings.as_slice() } else { &[] };
            for (item, name) in bound {
                let MirStmtKind::Call { func: callee, args, .. } = &stmt.kind else { break };
                let root = frame.place(*item).root;
                // Handed on whole, or moved out of where it sits
                // (`consume(row)` takes the element out of its slot).
                // A field moved out and refilled straight after leaves the
                // element whole (`let old = row.f; row.f = …`).
                let given = if callee.is_native(crate::runtime_ops::FIELD_TAKE) {
                    let refilled = matches!(&stmt.kind, MirStmtKind::Call { dst: Some(d), .. }
                        if func.field_moves.get(d).is_some_and(|m| m.refilled));
                    !refilled && matches!(args.first(), Some(MirOperand::Local(a)) if frame.place(*a).root == root)
                } else {
                    args.iter().enumerate().any(|(j, a)| {
                        matches!(a, MirOperand::Local(l) if l == item) && super::keeps_arg(modes, callee, j)
                    })
                };
                // A copy of a Copy value leaves the slot as it was
                // (`with m.write() as n { tx.send(n) }` with an `i64`).
                let given = given && func.moving_locals.contains_key(item);
                // A task carrying it off is reported as that, closer to
                // the mistake: one mistake, one error.
                let carried = func.carrying_tasks.iter().any(|t| t.sources.iter().any(|(_, s)| s == item));
                if given && !carried {
                    found.push(Finding::HeldGivenAway {
                        item: name.clone(),
                        collection: hold.collection.clone(),
                        form: hold.form,
                        held_at: hold.at,
                        at: stmt.span,
                    });
                    break;
                }
            }
            // The walked collection handed on whole (`keep.push(rows)`): the
            // binding is left pointing into what the new owner may free.
            if let MirStmtKind::Call { func: callee, args, .. } = &stmt.kind {
                let gives_held = args.iter().enumerate().any(|(j, a)| {
                    let MirOperand::Local(l) = a else { return false };
                    // The variable whole, not a part or an element read out of it.
                    let p = frame.place(*l);
                    let whole = p.off == 0 && p.exact() && p.len == u32::MAX && !frame.containers.contains_key(l);
                    whole
                        && p.root == held.root
                        && super::keeps_arg(modes, callee, j)
                        && func.moving_locals.contains_key(l)
                });
                if gives_held {
                    found.push(report("give away", None, stmt.span));
                    continue;
                }
            }
            // One source statement lowers to several (`arr[0] = v` releases
            // the old element, then stores): one mistake, one error.
            let key = (stmt.span.start, stmt.span.end);
            if reported.contains(&key) {
                continue;
            }
            let before = found.len();
            if let Some((_, word, via)) = frame.resizes(stmt, replaces).into_iter().find(|(r, ..)| r.overlaps(held)) {
                found.push(report(word, via.map(|v| v.name(modes)), stmt.span));
            } else if frame.writes(stmt, replaces, Reach::May).iter().any(|w| w.overlaps(held)) {
                let via = match &stmt.kind {
                    MirStmtKind::Call { func, .. } if func.shape.is_none() => Some(modes.written(func)),
                    _ => None,
                };
                found.push(report("replace", via, stmt.span));
            } else if read_only && value_loop_writes(frame, replaces, modes, stmt).iter().any(|w| w.overlaps(held)) {
                // A value loop lends each item where it sits, so any write
                // to the collection may free or change the item it reads.
                let via = match &stmt.kind {
                    MirStmtKind::Call { func, .. } if func.shape.is_none() => Some(modes.written(func)),
                    _ => None,
                };
                found.push(report("write into", via, stmt.span));
            }
            if found.len() > before {
                reported.insert(key);
            }
        }
    }
    found
}

/// A `Link<T>` or `Link<T>?`.
fn link_like(ty: Option<&MirType>) -> bool {
    match ty {
        Some(MirType::Link(_)) => true,
        Some(MirType::Option(inner)) => matches!(inner.as_ref(), MirType::Link(_)),
        _ => false,
    }
}

/// Everything one statement writes in place, for a plain `for` that may
/// write nothing it walks (ctrl.loops/LP8): what `changes` sees (stores,
/// element writes, resizes, `mutate` loans, each lifted from an element to
/// its container), stores through an address into the walked storage
/// (`arr[0].x = 7`, `rows[0].n = 5`), and a callee's writes into the
/// elements of what it's handed.
///
/// An element read out of a container stands for the whole container: which
/// element it is isn't known, so walking `g[0]` while writing `g[1]` is
/// refused along with `g[0][0] = …`, which frees the item being read.
fn value_loop_writes(frame: &Frame, replaces: &Replaces, modes: &Modes, stmt: &MirStmt) -> Vec<Region> {
    let mut out = frame.changes(stmt, replaces, modes);
    out.extend(frame.element_stores(stmt));
    if let MirStmtKind::Store { addr, offset, store_size, .. } = &stmt.kind {
        out.push(frame.pointee(*addr, *offset, *store_size));
    }
    let lift = |r: Region| frame.containers.get(&r.root).copied().unwrap_or(r);
    out.extend(frame.through_call(replaces, stmt).filter(|(_, w, _)| *w != Wrote::Bytes).map(|(r, ..)| lift(r)));
    out.extend(frame.through_call(replaces, stmt).filter(|(_, w, _)| *w == Wrote::Bytes).filter_map(|(r, ..)| frame.containers.get(&r.root).copied()));
    out
}

/// A box view's holder given away or written over while the view's block
/// runs (mem.heap/HP3): the view would go on reading a freed box. Whether
/// the view is read again doesn't matter; it borrows until its block ends.
///
/// `cur = *n` inside `if cur.next? as n` is the walk down a chain: the box's
/// value moves into the new `cur`, so nothing dangles, and from there on `n`
/// is empty: reading it is a use after a move, and changing `cur` again is
/// no longer this view's business.
fn box_holder_changes(frame: &Frame, replaces: &Replaces, modes: &Modes) -> Vec<Finding> {
    let func = frame.func;
    let index: HashMap<BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    // `rask_field_take(n, …)` with `n` a box view: what it answers is `*n`.
    let taken_from: HashMap<LocalId, LocalId> = func
        .blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|s| match &s.kind {
            MirStmtKind::Call { dst: Some(d), func: callee, args } if callee.is_native(crate::runtime_ops::FIELD_TAKE) => {
                let a = uses::operand_local(args.first()?)?;
                Some((*d, frame.view_in(a)?))
            }
            _ => None,
        })
        .collect();
    let mut found = Vec::new();
    for (v, body) in &func.box_scopes {
        let Some(held) = frame.region(*v) else { continue };
        let view = &func.views[v];
        let holder = |l: LocalId| {
            if let (None, Some(c)) = (frame.name_of(l), frame.containers.get(&l)) {
                return format!("{}[…]", frame.name_of(c.root).unwrap_or_default());
            }
            let p = frame.place(l);
            let root = frame.name_of(p.root).unwrap_or_default();
            match frame.name_of(l) {
                Some(n) if l != p.root => n,
                _ if p.dynamic => format!("{root}[…]"),
                _ => root,
            }
        };
        // A box view, this one or one it was read from: its own storage,
        // not what holds it.
        let is_part = |l: LocalId| frame.view_in(l).is_some_and(|w| func.box_scopes.contains_key(&w));
        // `cur = *n`: the box's contents move into the new value. Only into
        // a place known exactly: `xs[0] = *n` with `n` read out of `xs[1]`
        // puts the box somewhere else and frees the old one.
        let walks = |stmt: &crate::MirStmt| match &stmt.kind {
            MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(x)) } => {
                taken_from.get(x) == Some(v) && frame.place(*dst).exact() && !frame.containers.contains_key(dst)
            }
            MirStmtKind::Store { addr, value: MirOperand::Local(x), .. } => {
                taken_from.get(x) == Some(v) && frame.place(*addr).exact() && !frame.containers.contains_key(addr)
            }
            _ => false,
        };
        // A walk into a field (`self.items = *next`) frees the old value
        // first, on the same line. The contents were already taken out of
        // the box, so that free gives back only the empty box: part of the
        // walk, not a change under `n`.
        let walk_lines: Vec<Span> = body
            .iter()
            .filter_map(|&(b, i)| index.get(&b).and_then(|&bi| func.blocks[bi].statements.get(i)))
            .filter(|s| walks(s))
            .map(|s| s.span)
            .collect();
        let mut walked: Option<Span> = None;
        for &(b, i) in body {
            let Some(stmt) = index.get(&b).and_then(|&bi| func.blocks[bi].statements.get(i)) else { continue };
            if let Some(moved) = walked {
                if uses::stmt_uses(stmt).into_iter().any(|l| frame.view_in(l) == Some(*v)) {
                    found.push(Finding::UseAfterMove(super::UseAfterMove {
                        name: view.bound.as_ref().map_or_else(|| view.path.clone(), |(n, _)| n.clone()),
                        used: stmt.span,
                        moved,
                        maybe: false,
                        // A box's contents: the box is what moved.
                        cause: rask_check::MoveCause::Unknown,
                    }));
                    break;
                }
                continue;
            }
            if walks(stmt) {
                walked = Some(stmt.span);
                continue;
            }
            let change = match &stmt.kind {
                MirStmtKind::Call { func: callee, args, .. } => args.iter().enumerate().find_map(|(j, a)| match a {
                    MirOperand::Local(a)
                        if !is_part(*a)
                            && frame.place(*a).root == held.root
                            && frame.region(*a).is_none_or(|r| r.overlaps(held))
                            && keeps_arg(modes, callee, j) =>
                    {
                        Some((holder(*a), "give away"))
                    }
                    _ => None,
                }),
                MirStmtKind::ClosureCreate { captures, .. } => captures
                    .iter()
                    .find(|c| {
                        !c.by_ref && c.owns.is_some() && !c.lent && !is_part(c.local_id) && frame.place(c.local_id).root == held.root
                    })
                    .map(|c| (holder(c.local_id), "move")),
                _ => None,
            };
            let change = change.or_else(|| {
                if matches!(stmt.kind, MirStmtKind::ReleaseSlot { .. }) && walk_lines.contains(&stmt.span) {
                    return None;
                }
                let at = match &stmt.kind {
                    MirStmtKind::ReleaseSlot { addr, .. } => Some(*addr),
                    MirStmtKind::Call { func: callee, args, .. } if callee.is_native(crate::runtime_ops::FIELD_TAKE) => {
                        args.first().and_then(uses::operand_local)
                    }
                    _ => None,
                };
                if at.is_some_and(is_part) {
                    return None;
                }
                let w = frame
                    .refills(stmt, replaces, Reach::May)
                    .into_iter()
                    .chain(frame.element_writes(stmt, replaces))
                    .find(|w| w.overlaps(held))?;
                let at = match &stmt.kind {
                    MirStmtKind::Store { addr, .. } => *addr,
                    _ => at.unwrap_or(w.root),
                };
                // Releasing the whole of a box is dropping it.
                let whole = w.off == 0 && matches!(frame.ty_of(w.root), Some(MirType::Heap(_)));
                Some((holder(at), if whole { "give away" } else { "replace" }))
            });
            if let Some((holder, operation)) = change {
                // `s.next = …`: the field written, for the message.
                let field = match &stmt.kind {
                    MirStmtKind::Store { field: Some(f), .. } => Some((f.layout, f.field)),
                    _ => None,
                };
                // `a.next = none` frees the old box and then stores: one
                // line, one report, the one that names the field.
                let finding = Finding::BoxHolderChanged { view: view.clone(), holder, field, operation, at: stmt.span };
                let earlier = found.iter().position(|f| {
                    matches!(f, Finding::BoxHolderChanged { view: w, at, .. } if w.at == view.at && *at == stmt.span)
                });
                match earlier {
                    Some(i) if field.is_some() => found[i] = finding,
                    Some(_) => {}
                    None => found.push(finding),
                }
            }
        }
    }
    found
}

/// The first write over what each view views that may have run by each
/// point. The first, not the latest: a refill on one path frees what the
/// view reads, and a call after it doesn't make that right.
type State = BTreeMap<LocalId, Span>;

/// Keep the earlier of two writes.
fn note_write(state: &mut State, v: LocalId, at: Span) -> bool {
    match state.get(&v) {
        Some(w) if w.start <= at.start => false,
        _ => {
            state.insert(v, at);
            true
        }
    }
}

/// What is wrong with the field views in one function.
pub fn check(func: &MirFunction, modes: &Modes, program: &Program, target: Target) -> Vec<Finding> {
    let replaces = &program.replaces;
    if func.blocks.is_empty() {
        return Vec::new();
    }
    let mut frame = Frame::new(func, target);
    frame.seq_kept = program.seq_kept.get(&func.id).cloned().unwrap_or_default();
    let mut found = held_changes(&frame, replaces, modes);
    found.extend(box_holder_changes(&frame, replaces, modes));
    found.extend(part_moves(&frame, modes, program));
    found.extend(limits::check(&frame, program, replaces, modes));
    found.extend(tasks::check(&frame, program, modes));
    found.extend(tasks::bound_sides(&frame, program));
    found.extend(tasks::lost_writes(&frame, program));
    found.extend(tasks::carried_loans(&frame, program));
    found.extend(tasks::task_bound(&frame, program));
    found.extend(tasks::refused_boxes(&frame));
    let held = exclusive::check(&frame, program, modes);
    // A closure that writes `n` holds it outright: changing `n` while it
    // lives is MC2's report, not a second one about reading.
    found.retain(|f| match f {
        Finding::PointedAtChanged { changed, holder: Some(h), .. } => !held.iter().any(
            |c| matches!(c, Finding::CaptureHeld { name, holder, .. } if name == changed && holder == h),
        ),
        _ => true,
    });
    found.extend(held);
    found.extend(at_once::check(&frame, program));
    found.extend(graph::check(&frame, program, modes));
    found.extend(graph::deferred_holds_link(&frame));
    let known = pointers::Known {
        replaces,
        stores: &program.pointer_stores,
        bodies: &program.bodies,
        returns: &program.pointer_returns,
        keeps: &program.pointer_keeps,
        modes,
        fields: program.edges.fields(),
    };
    found.extend(pointers::check(&frame, &known, program));
    found.extend(deleting::check(&frame, program, modes));
    found.extend(deleting::held_nodes(&frame, program, modes));
    found.extend(deleting::lent_entries_removed(&frame, program, modes));
    found.extend(dead_links::check(&frame, program, modes));
    found.extend(node_writes::check(&frame, program, modes));
    found.extend(bound_takes(&frame));
    if func.views.is_empty() {
        return found;
    }
    let view = |v: LocalId| func.views[&v].clone();

    for view in func.views.values() {
        if view.mutable && matches!(view.kind, ViewKind::Element { .. } | ViewKind::Field | ViewKind::Payload | ViewKind::Pointee) {
            found.push(Finding::ViewMutable { view: view.clone(), kept: None });
        }
    }
    for (l, name, at) in &func.mut_joins {
        let Some(v) = frame.views_in(*l).into_iter().find(|v| matches!(func.views[v].kind, ViewKind::Element { .. } | ViewKind::Field | ViewKind::Payload | ViewKind::Pointee)) else { continue };
        let mut view = view(v);
        view.bound = Some((name.clone(), *at));
        view.mutable = true;
        found.push(Finding::ViewMutable { view, kept: None });
    }
    // `with rows[0] as r { r.tags.get(0) }`: the block's value would go on
    // reading what `r` holds after `r` ends.
    for w in &func.with_values {
        let Some(v) = frame.view_in(w.value).filter(|v| frame.is_element(*v)) else { continue };
        if let Some(b) = w.bindings.iter().find(|b| **b == func.views[&v].root) {
            found.push(Finding::ViewStored { view: view(v), into: Owner::WithValue(b.clone()), at: w.at, kept: None });
        }
    }
    for (block, stmt) in func.blocks.iter().flat_map(|b| b.statements.iter().map(move |s| (b.id, s))) {
        // `o.bag.finish()` with `finish(take self)` and `o` only lent: the
        // call takes a field the caller still owns.
        let mut gave_away = None;
        if let MirStmtKind::Call { func: f, args, .. } = &stmt.kind {
            let field = args.first().and_then(|a| frame.view_op(a)).filter(|&v| !frame.is_element(v));
            if let Some(v) = field.filter(|_| program.consumes_receiver(f) && keeps_arg(modes, f, 0)) {
                let owner = frame.region(v).and_then(|r| super::lender(func, r.root, true)).map(|o| match o {
                    // What's given away is a field: whether the parameter as a
                    // whole can be cloned says nothing about it.
                    super::Lender::Param { declared_at, is_mutate, of_closure, captured, .. } => {
                        super::Lender::Param { declared_at, is_mutate, of_closure, cloneable: false, captured }
                    }
                    other => other,
                });
                if let Some(owner) = owner {
                    found.push(Finding::GaveAwayBorrowed {
                        name: func.views[&v].path.clone(),
                        at: stmt.span,
                        owner,
                        to: Some(modes.written(f)),
                        again: super::runs_again(func, block),
                        by_instance: false,
                    });
                    gave_away = Some(v);
                }
            }
        }
        for (v, into) in frame.stored(stmt, modes, program) {
            // Handing on a field of a value this frame owns moves the field
            // out; `part_moves` checks what reads it after.
            if moves_a_part(&frame, v) || gave_away == Some(v) {
                continue;
            }
            if !refilled_by_its_statement(&frame, replaces, v) {
                let kept = frame.region(v).filter(|_| matches!(func.views[&v].kind, ViewKind::Field | ViewKind::Payload)).and_then(|r| kept_whole(&frame, r.root));
                // A field of a join (`(o ?? h.b).items`) is named after its
                // first side; blame the side that can't lose it.
                let mut view = view(v);
                if let Some(r) = handed_parts(&frame, v).iter().map(|(_, r, _)| r).find(|r| !owns_parts(&frame, r.root)) {
                    if let Some(name) = frame.name_of(r.root).filter(|n| *n != view.root) {
                        view.root = name;
                    }
                }
                found.push(Finding::ViewStored { view, into, at: stmt.span, kept });
            }
        }
    }
    // A stdlib method declared to hand back a view of an argument
    // (`Vec.max_by_key` forwarding to its sequence) lends what it returns.
    let lends_from = func.lends_from.and_then(|i| func.params.get(i)).map(|p| p.id);
    for b in &func.blocks {
        // A `return` under an `ensure` runs the cleanups, then returns.
        let (MirTerminatorKind::Return { value: Some(op) } | MirTerminatorKind::CleanupReturn { value: Some(op), .. }) =
            &b.terminator.kind
        else {
            continue;
        };
        let Some(v) = frame.view_op(op) else { continue };
        if matches!(func.views[&v].kind, ViewKind::Box { .. }) {
            found.push(Finding::ViewStored { view: view(v), into: Owner::Returned, at: b.terminator.span, kept: None });
            continue;
        }
        if lends_from.is_some_and(|p| frame.region(v).is_some_and(|r| r.root == p)) {
            continue;
        }
        // A part a pattern read out of a borrowed value: the move check
        // reports returning it, against the pattern.
        let returned = uses::operand_local(op);
        if returned.is_some_and(|l| func.parts.iter().any(|p| p.local == l) && super::lender(func, l, false).is_some()) {
            continue;
        }
        // A container's element is its own, whoever owns the container, and
        // a pointee is whoever's it is where the pointer points.
        if frame.is_element(v) || func.views[&v].kind == ViewKind::Pointee {
            found.push(Finding::LentReturned { view: view(v), at: b.terminator.span });
            continue;
        }
        if let Some(owner) = frame.owner_of(v) {
            found.push(Finding::ViewReturned { view: view(v), at: b.terminator.span, owner });
            continue;
        }
        // A field read out of something that can't lose a part (what a `Heap`
        // holds, a resource) is still the owner's when the frame frees it,
        // returned as it is or wrapped (`return c` from a `-> Big?`).
        let read = frame.wrapped_view(v).unwrap_or(v);
        if matches!(func.views[&read].kind, ViewKind::Field | ViewKind::Payload) && !moves_a_part(&frame, read) {
            if let Some(kept) = frame.region(read).and_then(|r| kept_whole(&frame, r.root)) {
                found.push(Finding::ViewStored { view: view(read), into: Owner::Returned, at: b.terminator.span, kept: Some(kept) });
            }
        }
    }

    let index: HashMap<BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    let mut entry: Vec<Option<State>> = vec![None; func.blocks.len()];
    entry[index[&func.entry_block]] = Some(State::new());
    let mut work = vec![func.entry_block];
    while let Some(b) = work.pop() {
        let bi = index[&b];
        let mut state = entry[bi].clone().unwrap_or_default();
        run_block(&frame, replaces, modes, bi, &mut state, &mut |_, _, _, _| {});
        for s in cfg::successors(&func.blocks[bi].terminator) {
            let Some(&si) = index.get(&s) else { continue };
            let changed = match &mut entry[si] {
                Some(e) => {
                    let mut changed = false;
                    for (k, v) in &state {
                        changed |= note_write(e, *k, *v);
                    }
                    changed
                }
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
    // Where a variable is given away whole, so the finding can say so.
    // One line can lower to several statements (`let o: Vec? = rows` builds
    // the optional, then names it), so every statement at a span counts.
    let mut given_at: HashMap<Span, (Vec<LocalId>, bool)> = HashMap::new();
    for s in func.blocks.iter().flat_map(|b| &b.statements) {
        let g = frame.gives_whole(s, modes);
        if !g.is_empty() {
            let e = given_at.entry(s.span).or_default();
            e.0.extend(g);
            e.1 |= matches!(s.kind, MirStmtKind::Drop { .. });
        }
    }
    let mut seen: BTreeMap<(LocalId, usize, usize), usize> = BTreeMap::new();
    for (bi, e) in entry.iter().enumerate() {
        let Some(e) = e else { continue };
        let mut state = e.clone();
        run_block(&frame, replaces, modes, bi, &mut state, &mut |v, write, read, reader| {
            if matches!(func.views[&v].kind, ViewKind::Box { .. }) {
                return;
            }
            // The earliest read after the write is the one to name.
            if let Some(&i) = seen.get(&(v, write.start, write.end)) {
                if let Finding::ViewReplaced { read: r, .. } = &mut found[i] {
                    if read.start < r.start {
                        *r = read;
                    }
                }
                return;
            }
            {
                seen.insert((v, write.start, write.end), found.len());
                // A path of a join (`let x = if c { a.items } else { b.items }`)
                // is unnamed: the name that reads it is the one to report.
                let mut view = view(v);
                if view.bound.is_none() {
                    view.bound = frame.name_of(reader).map(|n| (n, view.at));
                }
                let given = given_at.get(&write).and_then(|(g, freed)| {
                    let g = g.iter().find(|g| frame.roots(v).contains(g))?;
                    Some(Gone { what: frame.name_of(*g)?, freed: *freed })
                });
                found.push(Finding::ViewReplaced { view, at: write, read, given });
            }
        });
    }
    // Resizing what a loop walks also replaces the element it is on, and
    // `drop(h)` of an element's box frees what it holds before it hands the
    // box on: one mistake, said once.
    let held: HashSet<Span> = found
        .iter()
        .filter_map(|f| match f {
            Finding::HeldChanged { at, .. } | Finding::ViewStored { at, .. } => Some(*at),
            _ => None,
        })
        .collect();
    found.retain(|f| !matches!(f, Finding::ViewReplaced { at, .. } if held.contains(at)));
    found
}

fn run_block(
    frame: &Frame,
    replaces: &Replaces,
    modes: &Modes,
    bi: usize,
    state: &mut State,
    report: &mut impl FnMut(LocalId, Span, Span, LocalId),
) {
    let block = &frame.func.blocks[bi];
    let read = |l: LocalId, at: Span, state: &State, report: &mut dyn FnMut(LocalId, Span, Span, LocalId)| {
        for v in frame.views_in(l) {
            if let Some(w) = state.get(&v) {
                report(v, *w, at, l);
            }
        }
    };
    for stmt in &block.statements {
        let mut used = uses::stmt_uses(stmt);
        if let MirStmtKind::Assign { rvalue: MirRValue::Ref(l), .. } = &stmt.kind {
            used.push(*l);
        }
        for l in used {
            read(l, stmt.span, state, report);
        }
        for w in frame.refills(stmt, replaces, Reach::May).into_iter().map(|w| frame.unbound(w)) {
            for &v in frame.func.views.keys() {
                if frame.region(v).is_some_and(|r| r.overlaps(w))
                    || frame.slot_region(v).is_some_and(|r| r.overlaps(w))
                    || frame.joined_regions(v).iter().any(|r| r.overlaps(w))
                {
                    note_write(state, v, stmt.span);
                }
            }
        }
        for g in frame.gives_whole(stmt, modes) {
            for &v in frame.func.views.keys() {
                if frame.roots(v).contains(&g) || frame.joined_regions(v).iter().any(|r| r.root == g) {
                    note_write(state, v, stmt.span);
                }
            }
        }
        for (c, at) in frame.element_writes_at(stmt, replaces) {
            for &v in frame.func.views.keys().filter(|v| frame.is_element(**v)) {
                if frame.region(v).is_some_and(|r| r.overlaps(c)) && frame.depth.get(&v).copied().unwrap_or(1) >= at {
                    note_write(state, v, stmt.span);
                }
            }
        }
        // `o?.tags` builds its optional in place: zeroed, then filled. Its
        // view starts there, not at an assignment.
        let built = match &stmt.kind {
            MirStmtKind::ZeroAggregate { local } => Some(*local),
            _ => uses::stmt_def(stmt),
        };
        if let Some(d) = built {
            for v in frame.views_in(d) {
                state.remove(&v);
            }
        }
    }
    for l in uses::terminator_uses(&block.terminator) {
        read(l, block.terminator.span, state, report);
    }
}

/// Where a variable given several values got the one it holds at a
/// statement, when that is surely one plain copy (`w = v`) (#2948).
struct CopySources<'a> {
    func: &'a MirFunction,
    defs: HashMap<LocalId, Vec<(usize, usize)>>,
    after_entry: Vec<HashSet<crate::BlockId>>,
    dom: crate::analysis::dominators::DominatorTree,
    /// Variables whose address is taken or that a closure captures: they
    /// can be written without a definition.
    reached: HashSet<LocalId>,
}

impl<'a> CopySources<'a> {
    fn new(func: &'a MirFunction) -> Self {
        let mut defs: HashMap<LocalId, Vec<(usize, usize)>> = HashMap::new();
        let mut reached = HashSet::new();
        for (bi, b) in func.blocks.iter().enumerate() {
            for (si, s) in b.statements.iter().enumerate() {
                if let Some(l) = uses::stmt_def(s) {
                    defs.entry(l).or_default().push((bi, si));
                }
                match &s.kind {
                    MirStmtKind::Assign { rvalue: MirRValue::Ref(l), .. } => {
                        reached.insert(*l);
                    }
                    MirStmtKind::ClosureCreate { captures, .. } => reached.extend(captures.iter().map(|c| c.local_id)),
                    _ => {}
                }
            }
        }
        let after_entry = func
            .blocks
            .iter()
            .map(|b| cfg::successors(&b.terminator).into_iter().flat_map(|s| cfg::reachable_from(func, s)).collect())
            .collect();
        CopySources { func, defs, after_entry, dom: crate::analysis::dominators::DominatorTree::build(func), reached }
    }

    /// May the statement at `a` run before the one at `b`, on some path?
    fn reaches(&self, a: (usize, usize), b: (usize, usize)) -> bool {
        (a.0 == b.0 && a.1 < b.1) || self.after_entry[a.0].contains(&self.func.blocks[b.0].id)
    }

    /// Does the statement at `a` run exactly once on every path to `b`?
    fn surely_before(&self, a: (usize, usize), b: (usize, usize)) -> bool {
        (a.0 == b.0 && a.1 < b.1)
            || a.0 != b.0
                && !self.reaches(a, a)
                && !self.reaches(b, a)
                && self.dom.dominates(self.func.blocks[a.0].id, self.func.blocks[b.0].id)
    }

    /// The variable `l` was copied from, and where, when that copy is
    /// surely the value `l` holds at `at`: no other write to `l` may reach
    /// `at` after it, and nothing but a look (`w.len()`) touches `l` in
    /// between. A use in between (`w.push(x)`, `reset(mutate w)`) would act
    /// on the vector under `l`'s name, which isn't followed as the source's.
    fn copied_into(&self, l: LocalId, at: (usize, usize)) -> Option<(LocalId, (usize, usize))> {
        if self.reached.contains(&l) {
            return None;
        }
        let defs = self.defs.get(&l)?;
        let mut live = defs
            .iter()
            .copied()
            .filter(|&d| self.reaches(d, at) && !defs.iter().any(|&e| e != d && self.reaches(d, e) && self.surely_before(e, at)));
        let d = live.next()?;
        if live.next().is_some() || !self.surely_before(d, at) {
            return None;
        }
        let MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(u)), .. } = &self.func.blocks[d.0].statements[d.1].kind else {
            return None;
        };
        let touched = self.func.blocks.iter().enumerate().any(|(bi, b)| {
            b.statements.iter().enumerate().any(|(si, s)| {
                let p = (bi, si);
                p != d && p != at && self.reaches(d, p) && self.reaches(p, at) && uses::stmt_uses(s).contains(&l) && !Self::only_looks(s, l)
            })
        }) || self.func.blocks.iter().enumerate().any(|(bi, b)| {
            let mut hit = false;
            uses::visit_terminator_operands(&b.terminator, &mut |op| hit |= uses::operand_local(op) == Some(l));
            hit && self.reaches(d, (bi, b.statements.len())) && self.reaches((bi, b.statements.len()), at)
        });
        (!touched).then_some((*u, d))
    }

    /// Does the statement only look at the vector under `l`: a call that
    /// borrows it as the receiver and neither changes what it holds nor
    /// hands out a view into it (`w.len()`)?
    fn only_looks(s: &crate::MirStmt, l: LocalId) -> bool {
        let MirStmtKind::Call { func: f, args, .. } = &s.kind else { return false };
        let e = f.effects();
        args.first().and_then(uses::operand_local) == Some(l)
            && args.iter().skip(1).all(|a| uses::operand_local(a) != Some(l))
            && f.borrows_receiver()
            && !f.returns_a_view()
            && !(e.grows || e.shrinks || e.reorders || e.drops_elements || e.empties || e.moves_out || e.stages_elements || e.eager_callback || e.deferred_callback || e.crosses_task)
    }
}
