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

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use rask_ast::ty::ParamMode;
use rask_ast::{Span, Target};

mod limits;

use super::{keeps_arg, Finding, Modes};
use crate::analysis::{cfg, uses};
use crate::MirType;
use crate::operand::BinOp;
use crate::{
    BlockId, FieldAccess, LocalId, ViewKind, MirConst, MirFunction, MirOperand, MirRValue, MirStmt, MirStmtKind,
    MirTerminatorKind,
};

/// Bytes `[off, off + len)` of what `root` holds or points at. A `len` of
/// `u32::MAX` runs to the end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Region {
    root: LocalId,
    off: u32,
    len: u32,
}

impl Region {
    fn overlaps(self, other: Region) -> bool {
        self.root == other.root
            && self.off < other.off.saturating_add(other.len)
            && other.off < self.off.saturating_add(self.len)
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
}

/// What each function writes over in what its parameters point at, by name:
/// the parameter's position, the bytes, and what the write changes there.
pub type Replaces = HashMap<String, BTreeSet<(usize, u32, u32, Wrote)>>;

/// What the view check knows of the functions a body calls.
pub struct Program {
    pub replaces: Replaces,
    /// Methods: their first parameter is `self`. A `take self` method
    /// called on a field consumes that part of its owner, which is no
    /// second owner (`self.conn.close()`).
    pub receivers: HashSet<String>,
}

impl Program {
    pub fn of(fns: &[MirFunction], target: Target) -> Self {
        Program {
            replaces: replaces_of(fns, target),
            receivers: fns
                .iter()
                .filter(|f| f.params.first().is_some_and(|p| p.name.as_deref() == Some("self")))
                .map(|f| f.name.clone())
                .collect(),
        }
    }

    fn consumes_receiver(&self, func: &crate::FunctionRef) -> bool {
        if func.shape.is_some() {
            return func.consumes_receiver();
        }
        self.receivers.contains(&func.name)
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
    Field { variable: Option<String>, layout: u32, field: u32 },
    /// A tuple or array element, or a slot lowering can't name.
    Element,
    /// A variant's payload.
    Payload(Wrapper),
    /// A `take` parameter.
    TakeArg(String),
    /// A closure that keeps its own copy.
    Closure,
    /// The value of a `with` block, which outlives this binding of it.
    WithValue(String),
}

struct Frame<'a> {
    func: &'a MirFunction,
    target: Target,
    places: HashMap<LocalId, Place>,
    /// An unnamed temporary copied from a view, mapped to the view.
    copy_of: HashMap<LocalId, LocalId>,
    /// A closure value, mapped to the function its calls run.
    closure_fn: HashMap<LocalId, &'a str>,
    /// Where a `return` in a sequence loop's body puts the enclosing
    /// function's answer: a write there is a return, not a second owner.
    answer_slots: HashSet<LocalId>,
    /// An element view, mapped to the bytes of the container it reads from.
    containers: HashMap<LocalId, Region>,
}

impl<'a> Frame<'a> {
    fn new(func: &'a MirFunction, target: Target) -> Self {
        let mut defs: HashMap<LocalId, usize> = HashMap::new();
        for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
            if let Some(d) = uses::stmt_def(stmt) {
                *defs.entry(d).or_default() += 1;
            }
        }
        let once = |l: LocalId| defs.get(&l) == Some(&1);
        let named = |l: LocalId| func.locals.iter().any(|x| x.id == l && x.name.is_some());
        let mut frame = Frame { func, target, places: HashMap::new(), copy_of: HashMap::new(), closure_fn: HashMap::new(), answer_slots: HashSet::new(), containers: HashMap::new() };
        for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
            if let MirStmtKind::LoadCapture { dst, access: crate::CaptureAccess::Out, .. } = &stmt.kind {
                frame.answer_slots.insert(*dst);
            }
        }
        // Statements come in program order within a block, and a temporary
        // is defined before it's used, so one sweep in block order settles
        // nearly everything; a second picks up blocks laid out out of order.
        for _ in 0..2 {
            for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
                match &stmt.kind {
                    MirStmtKind::Assign { dst, rvalue } if once(*dst) => {
                        if let Some(p) = frame.place_of_rvalue(rvalue, named(*dst) && !func.views.contains_key(dst)) {
                            frame.places.insert(*dst, p);
                        }
                        // A name given a view once, by a block or `if` that
                        // yields it (`let x = with … { t.kids.get(0) }`),
                        // views the same element.
                        if let MirRValue::Use(MirOperand::Local(s)) = rvalue {
                            if let Some(v) = frame.view_in(*s) {
                                if !named(*dst) || matches!(func.views[&v].kind, ViewKind::Element { .. }) {
                                    frame.copy_of.insert(*dst, v);
                                }
                            }
                        }
                    }
                    MirStmtKind::ClosureCreate { dst, func_name, .. } => {
                        frame.closure_fn.insert(*dst, func_name.as_str());
                    }
                    _ => {}
                }
            }
            for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
                if let MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(s)) } = &stmt.kind {
                    if let Some(c) = frame.closure_fn.get(s).copied() {
                        frame.closure_fn.insert(*dst, c);
                    }
                }
            }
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
                        let from = frame.containers.get(&p.root).copied().unwrap_or(Region {
                            root: p.root,
                            off: p.off,
                            len: if p.dynamic { u32::MAX } else { p.len },
                        });
                        (*d, from)
                    }
                    MirStmtKind::Assign {
                        dst,
                        rvalue: MirRValue::Use(MirOperand::Local(u)) | MirRValue::Field { base: MirOperand::Local(u), .. },
                    }
                    | MirStmtKind::BindPlace { dst, addr: u } => match frame.containers.get(u) {
                        Some(r) => (*dst, *r),
                        None => continue,
                    },
                    _ => continue,
                };
                frame.containers.entry(dst).or_insert(from);
            }
        }
        frame
    }

    fn is_element(&self, v: LocalId) -> bool {
        matches!(self.func.views[&v].kind, ViewKind::Element { .. })
    }

    /// Where `l` points, or which bytes of a variable it holds.
    fn place(&self, l: LocalId) -> Place {
        self.places.get(&l).copied().unwrap_or(Place { root: l, off: 0, len: u32::MAX, dynamic: false })
    }

    fn place_of_rvalue(&self, rvalue: &MirRValue, fresh: bool) -> Option<Place> {
        match rvalue {
            MirRValue::Field { base: MirOperand::Local(b), byte_offset, access, .. } => {
                let p = self.place(*b);
                let len = match access {
                    FieldAccess::Word => 8,
                    FieldAccess::Sized(n) | FieldAccess::InPlace(n) | FieldAccess::InRegister(n) => *n,
                };
                Some(match byte_offset {
                    Some(o) => Place { off: p.off.saturating_add(*o), len, ..p },
                    None => Place { len: u32::MAX, dynamic: true, ..p },
                })
            }
            MirRValue::BinaryOp { op: BinOp::Add, left: MirOperand::Local(b), right } => {
                let p = self.place(*b);
                Some(match right {
                    MirOperand::Constant(MirConst::Int(k)) if *k >= 0 => {
                        Place { off: p.off.saturating_add(*k as u32), len: u32::MAX, ..p }
                    }
                    _ => Place { len: u32::MAX, dynamic: true, ..p },
                })
            }
            // A named variable given a copy holds a value of its own.
            MirRValue::Use(MirOperand::Local(s)) | MirRValue::Ref(s) if !fresh => Some(self.place(*s)),
            _ => None,
        }
    }

    /// The view `l` holds, directly or as a temporary copied from one.
    fn view_in(&self, l: LocalId) -> Option<LocalId> {
        if self.func.views.contains_key(&l) {
            return Some(l);
        }
        self.copy_of.get(&l).copied()
    }

    fn view_op(&self, op: &MirOperand) -> Option<LocalId> {
        uses::operand_local(op).and_then(|l| self.view_in(l))
    }

    fn region(&self, l: LocalId) -> Option<Region> {
        if let Some(r) = self.containers.get(&l) {
            return Some(*r);
        }
        let p = self.places.get(&l)?;
        Some(Region { root: p.root, off: p.off, len: if p.dynamic { u32::MAX } else { p.len } })
    }

    /// `len` bytes at `off` past where `addr` points.
    fn written(&self, addr: LocalId, off: u32, len: u32) -> Region {
        let p = self.place(addr);
        if p.dynamic {
            return Region { root: p.root, off: p.off, len: u32::MAX };
        }
        Region { root: p.root, off: p.off.saturating_add(off), len }
    }

    /// What one statement writes over: a slot released before a new value
    /// goes in, a field emptied with `take`, what a callee writes over
    /// through an argument, and a variable given a whole new value.
    fn writes(&self, stmt: &MirStmt, replaces: &Replaces) -> Vec<Region> {
        let mut out = Vec::new();
        let through_call = |name: &str, args: &[MirOperand], first: usize, out: &mut Vec<Region>| {
            self.through_call(replaces, |w| w == Wrote::Bytes, name, args, first, out)
        };
        match &stmt.kind {
            MirStmtKind::ReleaseSlot { addr, offset, ty } => {
                out.push(self.written(*addr, *offset, rask_layout::size_of(ty, self.target)));
            }
            MirStmtKind::Call { func, args, .. } if func.name == crate::runtime_ops::FIELD_TAKE => {
                if let Some(MirOperand::Local(a)) = args.first() {
                    let len = match args.get(1) {
                        Some(MirOperand::Constant(MirConst::Int(n))) => *n as u32,
                        _ => u32::MAX,
                    };
                    out.push(self.written(*a, 0, len));
                }
            }
            MirStmtKind::Call { func, args, .. } => through_call(&func.name, args, 0, &mut out),
            // A closure's first parameter is its environment.
            MirStmtKind::ClosureCall { closure, args, .. } => {
                if let Some(f) = self.closure_fn.get(closure) {
                    through_call(f, args, 1, &mut out);
                }
            }
            MirStmtKind::ZeroAggregate { local } => out.push(Region { root: *local, off: 0, len: u32::MAX }),
            MirStmtKind::Assign { dst, .. } if !self.places.contains_key(dst) => {
                out.push(Region { root: *dst, off: 0, len: u32::MAX });
            }
            _ => {}
        }
        out
    }

    /// Where one statement puts a new value: what it writes over, plus
    /// a plain store, which releases nothing because the old value was
    /// moved out first (`s.chain = Link(v, Heap(s.chain))`).
    fn refills(&self, stmt: &MirStmt, replaces: &Replaces) -> Vec<Region> {
        let mut out = self.writes(stmt, replaces);
        if let MirStmtKind::Store { addr, offset, store_size, .. } = &stmt.kind {
            out.push(self.written(*addr, *offset, *store_size));
        }
        out
    }

    /// The variant a fresh enum slot is being built as.
    fn payload_of(&self, root: LocalId) -> Option<Wrapper> {
        let ty = &self.func.locals.iter().find(|x| x.id == root)?.ty;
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

    /// The container a call takes elements away from: what `remove`,
    /// `clear` or `Map.insert` is called on.
    /// The regions `replaces` says a call to `name` writes over, or writes
    /// the elements of when `elements`.
    fn through_call(&self, replaces: &Replaces, kind: impl Fn(Wrote) -> bool, name: &str, args: &[MirOperand], first: usize, out: &mut Vec<Region>) {
        for &(i, off, len, w) in replaces.get(name).into_iter().flatten() {
            if !kind(w) {
                continue;
            }
            let Some(MirOperand::Local(a)) = i.checked_sub(first).and_then(|j| args.get(j)) else { continue };
            out.push(self.written(*a, off, len));
        }
    }

    /// The containers whose elements one statement frees or writes over:
    /// a call that declares it takes elements (`remove`, `clear`), a store
    /// over an element's owned part (`v[i].names = …`, which may be the
    /// element a view reads), or a call whose body does either.
    fn element_writes(&self, stmt: &MirStmt, replaces: &Replaces) -> Vec<Region> {
        let mut out = Vec::new();
        let region = |p: Place| Region { root: p.root, off: p.off, len: if p.dynamic { u32::MAX } else { p.len } };
        match &stmt.kind {
            MirStmtKind::Call { func, args, .. } => {
                if func.shape.is_some_and(|s| s.takes_elements()) {
                    if let Some(MirOperand::Local(c)) = args.first() {
                        out.push(region(self.place(*c)));
                    }
                }
                self.through_call(replaces, |w| w == Wrote::Elements, &func.name, args, 0, &mut out);
            }
            MirStmtKind::ClosureCall { closure, args, .. } => {
                if let Some(f) = self.closure_fn.get(closure) {
                    self.through_call(replaces, |w| w == Wrote::Elements, f, args, 1, &mut out);
                }
            }
            MirStmtKind::ReleaseSlot { addr, .. } => {
                if let Some(c) = self.containers.get(addr).or_else(|| self.containers.get(&self.place(*addr).root)) {
                    out.push(*c);
                }
            }
            _ => {}
        }
        out
    }

    /// The containers one statement may change the size or order of, the
    /// word for the change, and the function whose body does it when it
    /// isn't the call itself: a stdlib method declared to (`push`, `sort`),
    /// a call whose body does, and an interface method handed a `mutate`
    /// argument, whose body can't be seen.
    fn resizes(&self, stmt: &MirStmt, replaces: &Replaces) -> Vec<(Region, &'static str, Option<String>)> {
        let mut out = Vec::new();
        let region = |p: Place| Region { root: p.root, off: p.off, len: if p.dynamic { u32::MAX } else { p.len } };
        let mut through = |name: &str, args: &[MirOperand], first: usize, out: &mut Vec<(Region, &'static str, Option<String>)>| {
            for &(i, off, len, w) in replaces.get(name).into_iter().flatten() {
                let Wrote::Size(word) = w else { continue };
                let Some(MirOperand::Local(a)) = i.checked_sub(first).and_then(|j| args.get(j)) else { continue };
                out.push((self.written(*a, off, len), word, Some(name.to_string())));
            }
        };
        match &stmt.kind {
            MirStmtKind::Call { func, args, .. } => {
                if let Some(word) = func.shape.and_then(|s| s.resizes()) {
                    if let Some(MirOperand::Local(c)) = args.first() {
                        out.push((region(self.place(*c)), word, None));
                    }
                }
                through(&func.name, args, 0, &mut out);
            }
            MirStmtKind::ClosureCall { closure, args, .. } => {
                if let Some(f) = self.closure_fn.get(closure) {
                    through(f, args, 1, &mut out);
                }
            }
            MirStmtKind::InterfaceCall { args, mutated, method_name, .. } => {
                for (a, _) in args.iter().zip(mutated).filter(|(_, m)| **m) {
                    if let MirOperand::Local(a) = a {
                        out.push((self.written(*a, 0, u32::MAX), "resize", Some(method_name.clone())));
                    }
                }
            }
            _ => {}
        }
        out
    }

    fn name_of(&self, l: LocalId) -> Option<String> {
        self.func.locals.iter().find(|x| x.id == l).and_then(|x| x.name.clone())
    }

    /// The views one statement hands to something that keeps them.
    fn stored(&self, stmt: &MirStmt, modes: &Modes, program: &Program) -> Vec<(LocalId, Owner)> {
        let mut out = Vec::new();
        match &stmt.kind {
            MirStmtKind::Call { func, args, .. } => {
                for (i, a) in args.iter().enumerate() {
                    // A field view taken whole is the receiver's own move; an
                    // element the container still holds can't be given away.
                    if i == 0 && program.consumes_receiver(func) && !self.view_op(a).is_some_and(|v| self.is_element(v)) {
                        continue;
                    }
                    if let Some(v) = self.view_op(a).filter(|_| keeps_arg(modes, func, i)) {
                        let written = rask_stdlib::mir_metadata::lookup(&func.name).map_or(&func.name, |m| &m.written);
                        out.push((v, Owner::TakeArg(written.clone())));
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
                if self.region(v).is_some_and(|r| r.overlaps(self.written(*addr, *offset, *store_size))) {
                    return out;
                }
                let variable = self.name_of(root);
                out.push((
                    v,
                    match field {
                        Some(f) => Owner::Field { variable, layout: f.layout, field: f.field },
                        None => match variable {
                            Some(name) => Owner::Variable(name),
                            None => self.payload_of(root).map_or(Owner::Element, Owner::Payload),
                        },
                    },
                ));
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
            _ => {}
        }
        out
    }

    /// The parameter the program wrote that `l`'s storage belongs to, with its mode.
    fn param_of(&self, l: LocalId) -> Option<(crate::DeclaredParam, ParamMode)> {
        let root = self.place(l).root;
        let d = *self.func.declared_params.iter().find(|d| d.local == root)?;
        let i = self.func.params.iter().position(|p| p.id == root)?;
        Some((d, self.func.param_modes.get(i).copied().unwrap_or(ParamMode::Borrow)))
    }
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
                let bytes = frame.writes(stmt, &out).into_iter().map(|r| (r, Wrote::Bytes));
                let elements = frame.element_writes(stmt, &out).into_iter().map(|r| (r, Wrote::Elements));
                let sizes = frame.resizes(stmt, &out).into_iter().map(|(r, word, _)| (r, Wrote::Size(word)));
                for (r, e) in bytes.chain(elements).chain(sizes) {
                    if let Some(i) = frame.func.params.iter().position(|p| p.id == r.root) {
                        mine.insert((i, r.off, r.len, e));
                    }
                }
            }
            if mine.is_empty() {
                continue;
            }
            let entry = out.entry(frame.func.name.clone()).or_default();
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

/// What changes the size, order or whole value of a collection inside a
/// `with` block or loop holding a place in it (mem.borrowing/W2,
/// ctrl.loops/LP8, LP14).
fn held_changes(frame: &Frame, replaces: &Replaces, modes: &Modes) -> Vec<Finding> {
    let func = frame.func;
    let index: HashMap<BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    let mut found = Vec::new();
    for hold in &func.holds {
        let held = match hold.part {
            Some((off, len)) => frame.written(hold.source, off, len),
            None => frame.region(hold.source).unwrap_or(Region { root: hold.source, off: 0, len: u32::MAX }),
        };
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
            if let (Some((item, name)), MirStmtKind::Call { func: callee, args, .. }) = (&hold.binding, &stmt.kind) {
                let root = frame.place(*item).root;
                // Handed on whole, or moved out of where it sits
                // (`consume(row)` takes the element out of its slot).
                let given = if callee.name == crate::runtime_ops::FIELD_TAKE {
                    matches!(args.first(), Some(MirOperand::Local(a)) if frame.place(*a).root == root)
                } else {
                    args.iter().enumerate().any(|(j, a)| {
                        matches!(a, MirOperand::Local(l) if l == item) && super::keeps_arg(modes, callee, j)
                    })
                };
                if given {
                    found.push(Finding::HeldGivenAway {
                        item: name.clone(),
                        collection: hold.collection.clone(),
                        form: hold.form,
                        held_at: hold.at,
                        at: stmt.span,
                    });
                }
            }
            if let Some((_, word, via)) = frame.resizes(stmt, replaces).into_iter().find(|(r, ..)| r.overlaps(held)) {
                found.push(report(word, via, stmt.span));
            } else if frame.writes(stmt, replaces).iter().any(|w| w.overlaps(held)) {
                let via = match &stmt.kind {
                    MirStmtKind::Call { func, .. } if func.shape.is_none() => Some(func.name.clone()),
                    _ => None,
                };
                found.push(report("replace", via, stmt.span));
            }
        }
    }
    found
}

/// Which views are read after a write over what they view, at each point:
/// the view and the write.
type State = BTreeMap<LocalId, Span>;

/// What is wrong with the field views in one function.
pub fn check(func: &MirFunction, modes: &Modes, program: &Program, target: Target) -> Vec<Finding> {
    let replaces = &program.replaces;
    if func.blocks.is_empty() {
        return Vec::new();
    }
    let frame = Frame::new(func, target);
    let mut found = held_changes(&frame, replaces, modes);
    found.extend(limits::check(&frame, modes));
    if func.views.is_empty() {
        return found;
    }
    let view = |v: LocalId| func.views[&v].clone();

    // `s.chain = Link(v, Heap(s.chain))`: the value built out of the read
    // goes back where it was read from, so the read moves into it.
    let refilled_by_its_statement = |v: LocalId| {
        let (Some(r), at) = (frame.region(v), func.views[&v].at) else { return false };
        func.blocks.iter().flat_map(|b| &b.statements).any(|s| {
            s.span.start <= at.start
                && at.end <= s.span.end
                && s.span != at
                && frame.refills(s, replaces).iter().any(|w| w.overlaps(r))
        })
    };
    for (v, view) in &func.views {
        if view.mutable && frame.is_element(*v) {
            found.push(Finding::ViewMutable { view: view.clone() });
        }
    }
    // `with rows[0] as r { r.tags.get(0) }`: the block's value would go on
    // reading what `r` holds after `r` ends.
    for w in &func.with_values {
        let Some(v) = frame.view_in(w.value).filter(|v| frame.is_element(*v)) else { continue };
        if let Some(b) = w.bindings.iter().find(|b| **b == func.views[&v].root) {
            found.push(Finding::ViewStored { view: view(v), into: Owner::WithValue(b.clone()), at: w.at });
        }
    }
    for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
        for (v, into) in frame.stored(stmt, modes, program) {
            if !refilled_by_its_statement(v) {
                found.push(Finding::ViewStored { view: view(v), into, at: stmt.span });
            }
        }
    }
    // A stdlib method declared to hand back a view of an argument
    // (`Vec.max_by_key` forwarding to its sequence) lends what it returns.
    let lends_from = func.lends_from.and_then(|i| func.params.get(i)).map(|p| p.id);
    for b in &func.blocks {
        let MirTerminatorKind::Return { value: Some(op) } = &b.terminator.kind else { continue };
        let Some(v) = frame.view_op(op) else { continue };
        if lends_from.is_some_and(|p| frame.region(v).is_some_and(|r| r.root == p)) {
            continue;
        }
        // A container's element is its own, whoever owns the container.
        if frame.is_element(v) {
            found.push(Finding::LentReturned { view: view(v), at: b.terminator.span });
            continue;
        }
        if let Some((d, mode @ (ParamMode::Borrow | ParamMode::Mutate))) = frame.param_of(v) {
            found.push(Finding::ViewReturned {
                view: view(v),
                at: b.terminator.span,
                declared_at: d.at,
                is_mutate: mode == ParamMode::Mutate,
                of_closure: d.of_closure,
            });
        }
    }

    let index: HashMap<BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    let mut entry: Vec<Option<State>> = vec![None; func.blocks.len()];
    entry[index[&func.entry_block]] = Some(State::new());
    let mut work = vec![func.entry_block];
    while let Some(b) = work.pop() {
        let bi = index[&b];
        let mut state = entry[bi].clone().unwrap_or_default();
        run_block(&frame, replaces, bi, &mut state, &mut |_, _, _| {});
        for s in cfg::successors(&func.blocks[bi].terminator) {
            let Some(&si) = index.get(&s) else { continue };
            let changed = match &mut entry[si] {
                Some(e) => {
                    let before = e.len();
                    for (k, v) in &state {
                        e.entry(*k).or_insert(*v);
                    }
                    e.len() != before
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
    let mut seen = BTreeSet::new();
    for (bi, e) in entry.iter().enumerate() {
        let Some(e) = e else { continue };
        let mut state = e.clone();
        run_block(&frame, replaces, bi, &mut state, &mut |v, write, _read| {
            if seen.insert((v, write.start, write.end)) {
                found.push(Finding::ViewReplaced { view: view(v), at: write });
            }
        });
    }
    // Resizing what a loop walks also replaces the element it is on: one
    // mistake, said once.
    let held: HashSet<Span> = found
        .iter()
        .filter_map(|f| match f {
            Finding::HeldChanged { at, .. } => Some(*at),
            _ => None,
        })
        .collect();
    found.retain(|f| !matches!(f, Finding::ViewReplaced { at, .. } if held.contains(at)));
    found
}

fn run_block(
    frame: &Frame,
    replaces: &Replaces,
    bi: usize,
    state: &mut State,
    report: &mut impl FnMut(LocalId, Span, Span),
) {
    let block = &frame.func.blocks[bi];
    let read = |l: LocalId, at: Span, state: &State, report: &mut dyn FnMut(LocalId, Span, Span)| {
        if let Some(v) = frame.view_in(l) {
            if let Some(w) = state.get(&v) {
                report(v, *w, at);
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
        for w in frame.writes(stmt, replaces) {
            for &v in frame.func.views.keys() {
                if frame.region(v).is_some_and(|r| r.overlaps(w)) {
                    state.insert(v, stmt.span);
                }
            }
        }
        for c in frame.element_writes(stmt, replaces) {
            for &v in frame.func.views.keys().filter(|v| frame.is_element(**v)) {
                if frame.region(v).is_some_and(|r| r.overlaps(c)) {
                    state.insert(v, stmt.span);
                }
            }
        }
        if let Some(d) = uses::stmt_def(stmt) {
            if let Some(v) = frame.view_in(d) {
                state.remove(&v);
            }
        }
    }
    for l in uses::terminator_uses(&block.terminator) {
        read(l, block.terminator.span, state, report);
    }
}
