// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! The ownership check on MIR (v0.8 part B, #2123).
//!
//! Runs on each function as lowering made it, before any pass: the locals
//! are still the program's variables and every statement still has the span
//! of the code it came from.
//!
//! The questions it answers so far:
//! - Is a variable read after its value was handed on? A value is handed on
//!   where it goes somewhere that keeps it: a `take` parameter, another
//!   variable, a field of an aggregate, the function's result. A value that
//!   is Copy never is; lowering lists the variables that aren't
//!   (`MirFunction::moving_locals`).
//! - Is a parameter the caller only lent handed on?
//! - Is a `mutate` parameter handed on and still empty when the function
//!   returns?

use std::collections::{BTreeMap, HashMap, HashSet};

use rask_ast::ty::ParamMode;
use rask_ast::Span;

use crate::analysis::{cfg, uses};
use crate::operand::BinOp;
mod blocks;
mod debts;
mod overwrites;
mod tags;
pub mod error;
pub mod lost_writes;
pub mod views;

use crate::{BlockId, LocalId, MirConst, MirFunction, MirOperand, MirRValue, MirStmtKind, MirTerminatorKind, MirType};

/// A variable read after its value was handed on.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UseAfterMove {
    pub name: String,
    /// Where it was read.
    pub used: Span,
    /// Where the value was handed on.
    pub moved: Span,
    /// Handed on along some paths into the read, not all.
    pub maybe: bool,
    /// Why its type moves rather than copies.
    pub cause: rask_check::MoveCause,
}

/// Who owns a value the frame only reads.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Lender {
    /// The caller, through a parameter without `take` declared at
    /// `declared_at`. `cloneable`: its declared type is Cloneable, so a
    /// copy could go where the value can't (false when not known).
    /// `captured`: a closure captured it from the function that declares
    /// it, so it can't be taken there either (mem.closures).
    Param { declared_at: Span, is_mutate: bool, of_closure: bool, cloneable: bool, captured: bool },
    /// The frame that built the closure at `closure_at`: the value is one
    /// of its captures.
    Capture { closure_at: Span, ty: String, linear: bool },
    /// No frame: the value is a module const's, which every function reads.
    Const,
    /// The loop at `loop_at`: the value is its item, an element
    /// `collection` still owns.
    LoopItem { collection: String, loop_at: Span },
    /// The sequence loop at `loop_at`: the value is its item, which
    /// `source` lends for one pass of the body.
    SequenceItem { source: String, loop_at: Span },
    /// The caller, through `from`, a parameter without `take`: the value is
    /// a part the pattern at `matched_at` read out of it. A `mutate`
    /// parameter lends its parts the same way: the caller gets `from` back
    /// when the call returns, payload included (#2241).
    Part { from: String, matched_at: Span, declared_at: Span, is_mutate: bool, of_closure: bool },
    /// The `with` at `with_at`: the value is the element it binds, which
    /// `collection` still holds. A sequence loop's body inside the block
    /// reaches the binding by address (#2946).
    With { collection: String, with_at: Span },
}

/// Whether code in block `b` can run more than once in one call of `func`:
/// the block sits on a loop, or `func` is a `for` loop's body that a
/// sequence calls once per item.
pub(crate) fn runs_again(func: &MirFunction, b: BlockId) -> bool {
    if func.item_mode_from_body {
        return true;
    }
    let Some(block) = func.blocks.iter().find(|x| x.id == b) else { return false };
    cfg::successors(&block.terminator)
        .into_iter()
        .any(|s| cfg::reachable_from(func, s).contains(&b))
}

/// Who owns `l` when `func` only reads it. See `Frame::lender`.
pub(crate) fn lender(func: &MirFunction, l: LocalId, handing_on: bool) -> Option<Lender> {
    if func.const_locals.contains(&l) {
        return Some(Lender::Const);
    }
    if let Some(c) = func.borrowed_captures.iter().find(|c| c.local == l) {
        if let Some(d) = c.param.clone() {
            if let Some((source, loop_at)) = d.lent_by {
                return func.moving_locals.contains_key(&l).then_some(Lender::SequenceItem { source, loop_at });
            }
            return Some(Lender::Param {
                declared_at: d.at,
                is_mutate: false,
                of_closure: d.of_closure,
                cloneable: d.cloneable,
                captured: true,
            });
        }
        return Some(Lender::Capture { closure_at: c.closure_at, ty: c.ty.clone(), linear: c.linear });
    }
    // A sequence loop's body reaches the enclosing frame's variables by
    // address. One the frame only borrows (a loop item, a closure's capture)
    // is as lent here; a `mutate` parameter may be taken whole and refilled,
    // as in the frame itself.
    if let Some((_, lent)) = func.seq_body.as_ref().and_then(|s| s.lenders.iter().find(|(c, _)| *c == l)) {
        let lent = match lent {
            Lender::Param { is_mutate: true, .. } if handing_on => None,
            other => Some(other.clone()),
        };
        return lent.filter(|_| func.moving_locals.contains_key(&l));
    }
    if let Some(h) = func.loop_items.iter().find(|h| h.local == l) {
        return func
            .moving_locals
            .contains_key(&l)
            .then(|| Lender::LoopItem { collection: h.collection.clone(), loop_at: h.at });
    }
    if let Some(p) = func.parts.iter().find(|p| p.local == l) {
        if !func.moving_locals.contains_key(&l) {
            return None;
        }
        // `let Msg(from, data) = m` in `for m in msgs`: the parts are as lent
        // as the item they came out of (#1594).
        if let Some(h) = func.loop_items.iter().find(|h| h.local == p.root) {
            return Some(Lender::LoopItem { collection: h.collection.clone(), loop_at: h.at });
        }
        // `o!` or `o ?? x` of a capture is the capture's: the frame that
        // built the closure still holds it (`|mutate w| w.push(o!)`). A task
        // that hands it on carries `o` instead, so its captures aren't here.
        if func.borrowed_captures.iter().any(|c| c.local == p.root) {
            return lender(func, p.root, handing_on);
        }
        // A resource bound out of a `mutate` parameter may be given away
        // if a new one is put back on every path; `lent_parts`
        // checks that (E0994). So may the whole value under a second name
        // (`s => state = advance(s)`), which moves out of `state` like
        // `state` itself would. Anything else the caller gets back emptied.
        let refillable = p.whole
            || matches!(
                func.moving_locals.get(&l),
                Some(rask_check::MoveCause::Resource { .. } | rask_check::MoveCause::HeapBox)
            );
        // A part a sequence loop's body binds out of a capture is as lent as
        // it is in the enclosing frame (`SeqBody::lenders`).
        if let Some((_, lent)) = func.seq_body.as_ref().and_then(|s| s.lenders.iter().find(|(c, _)| *c == p.root)) {
            return match lent {
                Lender::Param { declared_at, is_mutate, of_closure, .. } => (!*is_mutate || !refillable).then(|| Lender::Part {
                    from: p.from.clone(),
                    matched_at: p.at,
                    declared_at: *declared_at,
                    is_mutate: *is_mutate,
                    of_closure: *of_closure,
                }),
                other => Some(other.clone()),
            };
        }
        if let Some(q) = func.inlined_params.iter().find(|q| q.local == p.root) {
            let lent = q.mode == ParamMode::Borrow || (q.mode == ParamMode::Mutate && !refillable);
            return lent.then(|| Lender::Part {
                from: p.from.clone(),
                matched_at: p.at,
                declared_at: q.at,
                is_mutate: q.mode == ParamMode::Mutate,
                of_closure: true,
            });
        }
        let root = func.params.iter().position(|q| q.id == p.root);
        let mode = root.and_then(|i| func.param_modes.get(i)).copied();
        if !(mode == Some(ParamMode::Borrow) || (mode == Some(ParamMode::Mutate) && !refillable)) {
            return None;
        }
        let d = func.declared_params.iter().find(|d| d.local == p.root)?;
        return Some(Lender::Part {
            from: p.from.clone(),
            matched_at: p.at,
            declared_at: d.at,
            is_mutate: mode == Some(ParamMode::Mutate),
            of_closure: d.of_closure,
        });
    }
    // A closure lowered in place lends its parameters as one lowered on its
    // own does; only the type's Copy-ness is known here, not a declared `T`.
    if let Some(q) = func.inlined_params.iter().find(|q| q.local == l) {
        let lent = match q.mode {
            ParamMode::Borrow => true,
            ParamMode::Mutate => !handing_on,
            ParamMode::Take => false,
        };
        return (lent && func.moving_locals.contains_key(&l))
            .then_some(Lender::Param {
            declared_at: q.at,
            is_mutate: q.mode == ParamMode::Mutate,
            of_closure: true,
            cloneable: false,
            captured: false,
        });
    }
    let d = func.declared_params.iter().find(|d| d.local == l)?.clone();
    if let Some((source, loop_at)) = d.lent_by {
        return func.moving_locals.contains_key(&l).then_some(Lender::SequenceItem { source, loop_at });
    }
    // A borrowed param whose type isn't known to be Copy (a `T` with no Copy
    // bound counts, type.generics/G1a) can't be returned or handed to a
    // `take`: that would make a second owner (#2154). One the body declares
    // Copy still can't when this instance's type moves: a `Pair<T>` at
    // `T = i128` (type.generics/G1b).
    let moves_here = matches!(func.moving_locals.get(&l), Some(rask_check::MoveCause::AtInstance(_)));
    if !handing_on && d.declared == rask_check::CopyVerdict::Copy && !moves_here {
        return None;
    }
    let i = func.params.iter().position(|p| p.id == l)?;
    let mode = func.param_modes.get(i).copied().unwrap_or(ParamMode::Borrow);
    let lent = match mode {
        ParamMode::Borrow => true,
        ParamMode::Mutate => !handing_on || d.linear,
        ParamMode::Take => false,
    };
    lent.then_some(Lender::Param {
        declared_at: d.at,
        is_mutate: mode == ParamMode::Mutate,
        of_closure: d.of_closure,
        cloneable: d.cloneable,
        captured: false,
    })
}

/// Where a resource handed on out of a place still lives.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Holder {
    /// Inside `root`, which `lender` only lent this frame.
    Lent { root: String, lender: Lender },
    /// An element of `container`, which still holds it.
    Element { container: String, kind: crate::check::error::Holds },
    /// A node of a rack, reached through link `link`.
    Node { link: String },
}

/// Who a borrowed value belongs to, for a task that would carry it off.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Loaner {
    /// A parameter the caller lent.
    Caller,
    /// A part a pattern bound out of `from`, a parameter the caller lent.
    Part(String),
    /// A `for` item; the collection that still owns it, as written.
    Loop(String),
    /// A `with … as` binding; the collection it sits in.
    With(String),
}

/// What reads a dead link's node under a name of its own.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LinkReader {
    /// A closure that captured the link, or a view through it, called or
    /// handed on. The view's name and path when it captured one.
    Closure { name: String, view: Option<(String, String)> },
    /// A view bound through the link, `let k = a.kids`: it sits in the node.
    View { name: String, path: String },
    /// A value holding a closure that may have captured the link: a struct
    /// field or vector element it was stored in, or what a call the link
    /// went into handed back.
    Holder { name: String },
    /// A call handed the link together with a closure that may delete its
    /// node: the callee may run the closure, then read the link.
    Callee { name: String },
}

/// Why a delete that named one link revoked another, when it can be said.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RevokedBy {
    /// Two deletes into one rack: the first, naming `first`, revoked the
    /// link the second names.
    SecondDelete { first: String },
    /// `link` was lent to a call that may write it, or captured by a
    /// closure that assigns it, at `at`: it may name any node. `deleted`
    /// when it is the link deleted through; otherwise it is the one read.
    Rewritten { link: String, at: Span, closure: bool, deleted: bool },
}

/// What ended a local link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkLoss {
    /// Its node was deleted.
    Deleted,
    /// A delete that didn't name it: it may be a second name for the node
    /// deleted, or every node went.
    Revoked,
    /// Its rack moved to another task.
    RackLeft,
    /// Its rack was freed: `discard r`, or a value holding the rack.
    RackFreed,
    /// Its rack was freed when the variable holding it went out of scope.
    RackOutOfScope,
    /// Its rack was moved into a container, and an element taken out of
    /// that container at an index or key not provably another was freed.
    ElementFreed,
    /// Its rack lived inside a node that was deleted: a field of it, or a
    /// rack moved into the value that became the node.
    OwnerDeleted,
}

/// One thing the check found wrong.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Finding {
    UseAfterMove(UseAfterMove),
    /// Read after `discard` released it.
    UseAfterFree { name: String, used: Span, freed: Span, by: crate::FreedBy },
    /// A `Heap` freed by `drop` straight out of a field of `root`, which
    /// still releases it: freed twice.
    DropOfOwnedField { path: String, root: String, ty: String, at: Span },
    /// A pattern over a value this frame owns matched a linear part and
    /// named nothing for it.
    DroppedPart(crate::DroppedPart),
    MixedJoin(crate::MixedJoin),
    /// A resource bound by a test with another test after it in an `&&`
    /// chain: where that test fails, nothing can consume it.
    BoundMidChain { name: String, ty: String, at: Span, next_test: Span },
    /// A value the frame doesn't own handed on: a parameter without
    /// `take`, or a closure's capture.
    /// `to` is the callee's symbol when a call took it. `by_instance`: it
    /// moves only at this generic instance's type, which copies in the body
    /// as written (`MoveCause::AtInstance`).
    GaveAwayBorrowed { name: String, at: Span, owner: Lender, to: Option<String>, again: bool, by_instance: bool },
    /// A resource read out of a place the frame doesn't own (a field of a
    /// borrowed parameter, a container's element, a rack node's field)
    /// handed on: closed, given away or returned, while the owner still
    /// holds it and will close it again. `to` is the callee's symbol when a
    /// call took it, `returned` when a return did.
    GaveAwayPart { path: String, at: Span, holder: Holder, to: Option<String>, returned: bool },
    /// A value the frame doesn't own returned: its owner and the caller
    /// would both hold it. `by_instance` as for `GaveAwayBorrowed`.
    ReturnedBorrowed { name: String, at: Span, owner: Lender, by_instance: bool },
    /// A `mutate` parameter handed on and not given a new value before a
    /// return, so the caller gets its variable back empty.
    /// `early`: the `try` whose early return leaves it empty, when that's
    /// the exit at fault. `by_instance` as for `GaveAwayBorrowed`.
    MutateLeftEmpty { name: String, consumed_at: Span, declared_at: Span, maybe: bool, early: Option<Span>, by_instance: bool },
    /// A value that has to be consumed still held where the function ends,
    /// along every path (`maybe` false) or some. `heap` when it is a
    /// `Heap`, whose fix is `drop` rather than a consuming method.
    /// `on_try` when a failed `try` is what ends it, with where the value
    /// was acquired.
    /// `borrows` when it is a borrowing task's handle, which `ensure` can't
    /// commit (conc.async/B1).
    /// `opaque` says where the resource sits when no field path reached it.
    NotConsumed { name: String, at: Span, maybe: bool, heap: bool, on_try: Option<Span>, borrows: bool, consume: Vec<String>, opaque: Option<String> },
    /// A bare statement made a linear value and nothing named it.
    Discarded { ty: String, at: Span },
    /// A fresh linear value nothing names yet — an argument waiting for its
    /// call, a literal half built — still open where a failed `try` leaves
    /// the function: made at `made`, the `try` at `at`.
    /// An unnamed resource left behind by an early exit: a `try`, or a
    /// `return`/`break`/`continue` inside a later field or argument.
    /// `at` is the `try` when `on_try`, otherwise where it was made.
    UnnamedLeaksEarly { ty: String, made: Span, at: Span, on_try: bool },
    /// A statement that runs while `name` owes a consumption with no
    /// cleanup committed for it, and commits nothing itself: a panic in it
    /// would leak the value (mem.linear/L7). `ensure` when the statement is
    /// an `ensure` whose body consumes none of what is owed.
    CommitDeferred { name: String, at: Span, acquired_at: Span, ensure: bool, consume: Vec<String> },
    /// An `ensure` whose consumes were given away on some paths before the
    /// scope ends: it is cancelled on those and runs on the rest.
    EnsureMaybeConsumed { name: String, ensure_at: Span, consumed_at: Span },
    /// A closure that outlives its frame carries away `name`, which has to
    /// be consumed: its body can't give a capture away, so nothing could.
    CarriesLinear { name: String, ty: String, at: Span },
    /// A closure that outlives its frame carries `name`, which can't be
    /// cloned, so neither can the closure.
    CarriesUncloneable { name: String, ty: String, at: Span },
    /// A value that has to be consumed written over while still held.
    /// `through` is the link or element the place is reached through, which
    /// nothing can move the old value out of.
    Overwritten { name: String, at: Span, consume: Vec<String>, through: Option<crate::Through>, payload: bool },
    /// A field written over, or emptied, at `at` while a view of it is
    /// still read afterwards.
    ViewReplaced { view: crate::View, at: Span, read: Span, given: Option<views::Gone> },
    /// A field view handed to something that keeps it.
    ViewStored { view: crate::View, into: views::Owner, at: Span, kept: Option<error::KeptWhole> },
    /// What holds a box view's box given away or written over
    /// (`operation`) while the view's block runs: the variable, and the
    /// field written when a store names one (layout, field).
    BoxHolderChanged { view: crate::View, holder: String, field: Option<(u32, u32)>, operation: &'static str, at: Span },
    /// A variable an `ensure` still needs given away at `at` while the
    /// ensure is owed (ctrl.ensure/C6).
    EnsureNeedsMoved { name: String, needs: EnsureNeeds, ensure_at: Span, at: Span },
    /// A part moved out of a value (`keep.push(o.list)`, `let (n, list) =
    /// o`, `let old = p.f`) read at `at`, or the value used whole there,
    /// before the part was assigned again (mem.ownership/O12, O13).
    PartMissing {
        path: String,
        root: String,
        /// The read is a use of `root` whole, not of the part.
        whole: bool,
        moved_at: Span,
        into: Option<views::Owner>,
        /// `into` is a variable that still holds the part where it's read.
        kept: bool,
        /// A borrowing call handed `root` that reads the part (`size(r)`).
        reader: Option<String>,
        when: error::MovedWhen,
        /// The name a pattern bound the part to, when `path` is the field
        /// it reads: `a` in `match p { Pq(a, b) => … }`.
        named: Option<String>,
        /// The statement writes into the part, not reads it: `o.a.n = 5`.
        write: bool,
        at: Span,
        /// The part moves only at this generic instance's type.
        by_instance: bool,
    },
    /// `h.u = *n`: the payload taken out of a box `root` holds, into
    /// something other than the place holding the box (mem.heap/HP3).
    BoxTakenFromPart { path: String, root: String, at: Span },
    /// `drop(h)` with `h` still holding `ty`, a value that must be
    /// consumed, on some path (mem.heap/HP3).
    HeapDropLoses { ty: String, param: Option<(String, String)>, at: Span },
    /// A view into a parameter the caller still owns, returned.
    /// An element a container lends, handed to the caller.
    LentReturned { view: crate::View, at: Span },
    /// An element a container lends, bound with `mut`.
    /// `kept` says why the value can't give the field up, when the binding
    /// took it out (`FieldMove::bound`) rather than viewing it.
    ViewMutable { view: crate::View, kept: Option<error::KeptWhole> },
    ViewReturned { view: crate::View, at: Span, owner: Lender },
    /// A collection a `with` block or loop holds a place in, resized,
    /// reordered or replaced (`operation`) inside it, by the call `via`
    /// when its body does it.
    /// The element a `with` or `for mutate` binds where it sits, handed to
    /// something that keeps it: the collection still owns it.
    /// A value limited to `limit`'s life outlives it: returned, or stored
    /// `into` a variable that lives longer. The value is a closure or
    /// sequence pointing at it, or a link (`link`) into it as a rack;
    /// `carried`: the value holds links rather than being one.
    /// `caller`: `into` is a `mutate` parameter. `away`: the value leaves
    /// past every frame, to another task (`Task`) or a callee that takes it
    /// (`Taken`).
    OutlivesLimit {
        value: Option<String>,
        limit: String,
        limiter: error::Limiter,
        into: Option<String>,
        caller: bool,
        away: Option<error::ClosureEscape>,
        link: bool,
        carried: bool,
        at: Span,
    },
    /// `given` handed to a new owner (or freed, `freed`) while `holder`, a
    /// closure or sequence that points at it, is still used later.
    PointedAtGiven { given: String, freed: bool, holder: Option<String>, at: Span },
    /// `in_body`: the change is in a `for` body run by the sequence.
    PointedAtChanged { changed: String, holder: Option<String>, in_body: bool, at: Span },
    /// A task that borrows its frame and the code before its join touch
    /// one variable, and the side at `at` writes it; `other_writes`: the
    /// side at `other_at` writes it too.
    SideConflict { name: String, at: Span, other_writes: bool, other_at: Span },
    /// `name` reached at `at` while the closure `holder`, built at
    /// `captured_at`, still holds it for writing; `second_closure` when what
    /// reaches it is another closure that writes it too; `lent_by_call` when
    /// the holder is a closure a call answered after being lent it `mutate`.
    /// `part`: the bytes of `name` the closure writes, when it writes one
    /// field and not the whole struct, as layout, offset and length.
    CaptureHeld {
        name: String,
        part: Option<(crate::StructLayoutId, u32, u32)>,
        holder: String,
        captured_at: Span,
        second_closure: bool,
        lent_by_call: bool,
        at: Span,
    },
    /// A task and the code beside it both name something only one thread
    /// may use: a `Local` box, or a function value nothing here can read
    /// (`function_value`), which may be the same closure on both sides.
    SideBound { name: String, at: Span, other: String, other_at: Span, function_value: bool },
    /// A call hands a callee two arguments it runs at once, and they race.
    ArgsAtOnce { what: String, at: Span },
    /// A task writes its own copy of a capture and nothing reads it back.
    TaskWriteLost { name: String, at: Span, spawn_at: Span },
    /// A task that leaves its block carries `name`, which this frame only
    /// borrows from `lender` (conc.async/S5).
    /// `instance_ty`: the body names a `T` that may be Copy, and this copy
    /// of it makes `T` that type, which moves.
    TaskCarriesLoan { name: String, at: Span, lender: Loaner, instance_ty: Option<String> },
    /// A task and the code beside it share a rack, and one side writes it,
    /// or (`freed`) frees it.
    SharedGraphWrite { what: String, freed: bool, at: Span },
    /// A closure a `Staged` buffer keeps captured a link (E0963).
    StagedFnHoldsLink { at: Span },
    HeldGivenAway { item: String, collection: String, form: crate::HoldForm, held_at: Span, at: Span },
    HeldChanged {
        collection: String,
        form: crate::HoldForm,
        held_at: Span,
        operation: &'static str,
        via: Option<String>,
        at: Span,
    },
    /// A raw pointer used after what it points into changed (E0929).
    /// `view`: the pointer is a `[T]`'s (type.arrays/AR5).
    PointerDangles { name: String, pointee: String, loss: PointerLoss, lost_at: Span, view: bool, at: Span },
    /// A call writes `written` through a `mutate` `[T]` argument while
    /// another argument reads it: a `[T]` held in a value, or one a closure
    /// argument changes under (E0870).
    ArgReadsWritten { written: String, reader: Option<String>, closure: bool, at: Span },
    /// A raw pointer into this frame leaving for somewhere that outlives
    /// it (E0930).
    /// `view`: the pointer is a `[T]`'s (type.arrays/AR4).
    PointerEscapes { pointee: String, into: PointerSink, view: bool, at: Span },
    /// A write through a raw pointer into a place a block holds (E0931).
    PointerWriteUnderView { pointee: String, holder_span: Span, in_loop: bool, at: Span },
    /// `p.init(v)` with an owning `T` through a pointer made by `&x`: `x`
    /// holds a live value, and `init` drops nothing (E1011).
    InitOverLive { pointee: String, at: Span },
    /// A delete that picks its own victims in a rack the caller handed over
    /// without `deleting` (E0329).
    UndeclaredDelete { param: String, how: UnnamedDelete, at: Span },
    /// A delete that can free the node a block holds a place in (E0928).
    HeldNodeDeleted { collection: String, link: String, holder_span: Span, in_loop: bool, at: Span },
    /// A delete that can remove the container entry a block or a call holds
    /// in place, because the entry is a link or holds a plain one (E1000).
    HeldEntryRemoved { collection: String, binding: Option<String>, holder_span: Span, holder: EntryHolder, at: Span },
    /// A link read at `used` after a delete at `deleted_at` freed, or may
    /// have freed, its node (`maybe` when only some paths delete it).
    /// `reader`: what read the node at `used` without naming `name`.
    LinkDeleted {
        name: String,
        used: Span,
        deleted_at: Span,
        maybe: bool,
        how: LinkLoss,
        reader: Option<LinkReader>,
        /// Why a delete of another link revoked this one.
        why: Option<RevokedBy>,
    },
    /// A node written through `link` with no write granted: the rack it
    /// lives in is only readable here (`rack`), or the link arrived as a
    /// view with no writable rack beside it.
    NodeWriteNeedsWritableRack { link: String, rack: Option<String>, lent_as: Option<String>, of_closure: bool, at: Span },
    /// A task that carries its captures takes `name`, which holds a link or
    /// a `Local` box, with it; `at` is where its block, or a closure it
    /// calls, first uses it.
    TaskBoundSent { name: String, var: crate::TaskBoundVar, at: Span },
    /// A value that holds a link, a `Local` box or a `@local` value is
    /// converted to `any interface`, which may cross tasks.
    TaskBoundBoxed { interface: String, var: crate::TaskBoundVar, at: Span },
    /// A value that has to be consumed converted to an `any I`, whose
    /// release would drop it unconsumed.
    LinearBoxed { interface: String, ty: String, consumer: Option<String>, at: Span },
}

/// How a body deletes rack nodes its caller never named.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum UnnamedDelete {
    /// A `delete` of a link this body can't vouch for.
    Delete,
    /// A call that drops nodes or racks without naming them, by the name
    /// the program wrote (`clear`, `remove_where`).
    Dropped(String),
    /// A link this body derived, handed to a call that consumes it.
    Consumed(String),
    /// The rack handed to a `deleting` parameter.
    Forwarded(String),
    /// A rack in this parameter overwritten, which frees it.
    Replaced(String),
    /// A rack taken out of a parameter's field, freed under this name.
    Freed(String),
    /// A rack taken out of a parameter's field, sent to another task.
    Sent(String),
}

/// How what a raw pointer points into went away (mem.unsafe/PT3).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PointerLoss {
    /// It changed size, so its buffer may have moved: `push`, or a call that
    /// resizes it through a `mutate` parameter (`via` names that call).
    Resized { operation: &'static str, via: Option<String> },
    Moved,
    /// An assignment replaced it, freeing what it held.
    Replaced,
    OutOfScope,
    /// Its elements were written under a `[T]` (type.arrays/AR5).
    Written,
}

/// Where a raw pointer into this frame was going (mem.unsafe/PT2).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PointerSink {
    Return,
    /// A place the caller can see, through this parameter.
    Place(String),
    /// A task, as this capture.
    Task(String),
    /// Another task, through a channel.
    Sent,
}

/// What keeps a container entry in place while a delete could remove it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EntryHolder {
    With,
    ForMutate,
    /// A call given the entry as `mutate v[i]`, and with it something
    /// that can delete.
    Call,
}

/// Whether a call to `func` keeps argument `i`.
pub(crate) fn keeps_arg(modes: &Modes, func: &crate::FunctionRef, i: usize) -> bool {
    if func.shape.is_some() {
        if i == 0 && func.consumes_receiver() {
            return true;
        }
        if i == 0 && func.borrows_receiver() {
            return false;
        }
        return func.gives(i);
    }
    modes.of(func).is_some_and(|m| m.get(i) == Some(&ParamMode::Take))
}

/// What the checks need of the functions a body calls: each one's declared
/// parameter modes (what a call hands on) and the name messages give it.
pub struct Modes {
    modes: HashMap<crate::FuncId, Vec<ParamMode>>,
    /// Which of each function's parameters are declared `Sequence`s, by
    /// position (`DeclaredParam::sequence`).
    sequences: HashMap<crate::FuncId, Vec<bool>>,
    /// Per parameter: can its declared type hold what points into a frame.
    frame_holders: HashMap<crate::FuncId, Vec<bool>>,
    names: HashMap<crate::FuncId, String>,
    /// Each sequence loop's body (`MirFunction::seq_body`): the captures it
    /// may give away, by their offset in its environment, and where. The
    /// enclosing frame has them back only maybe.
    seq_gives: HashMap<crate::FuncId, Exits<u32>>,
    /// Each sequence loop body's flag (`SeqBody::flag`), by its offset in
    /// the body's environment.
    seq_flags: HashMap<crate::FuncId, u32>,
}

/// What a sequence loop's body has given away of the enclosing frame's by
/// the time the loop ends, by how it ended: after the sequence ran out or a
/// `break`, a `return`, or each labelled exit to a loop further out, by the
/// flag value it raises (`crate::SeqBody`). Each variable with how it's
/// gone along the paths that end that way.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Exits<V> {
    done: Vec<(V, Gone)>,
    returns: Vec<(V, Gone)>,
    outer: Vec<(u64, Vec<(V, Gone)>)>,
}

impl<V> Default for Exits<V> {
    fn default() -> Self {
        Exits { done: Vec::new(), returns: Vec::new(), outer: Vec::new() }
    }
}

impl Modes {
    /// The declared parameter modes of the program function `func` calls.
    pub fn of(&self, func: &crate::FunctionRef) -> Option<&Vec<ParamMode>> {
        self.modes.get(&func.func_id()?)
    }

    /// Is parameter `j` of the program function `func` calls a declared
    /// `Sequence`.
    pub fn sequence(&self, func: &crate::FunctionRef, j: usize) -> bool {
        func.func_id().and_then(|id| self.sequences.get(&id)).is_some_and(|s| s.get(j) == Some(&true))
    }

    /// Can parameter `j` of the function `func` calls hold something that
    /// points into a frame. Yes when the callee isn't the program's.
    pub fn holds_frame_pointer(&self, func: &crate::FunctionRef, j: usize) -> bool {
        func.func_id().and_then(|id| self.frame_holders.get(&id)).is_none_or(|s| s.get(j) != Some(&false))
    }

    /// How a message names the program function `id`: as the program
    /// declared it (`close`), or by its symbol when lowering made it.
    /// The enclosing frame's variable that sequence loop body `body`,
    /// built with `captures`, raises to say how it left; the frame tests
    /// it right after the call (`switch flag [1: …, k: …, default: …]`).
    /// A user's `match n` on another captured variable can sit in that
    /// same place, so the flag is known by which capture it is.
    pub fn seq_flag(&self, body: crate::FuncId, captures: &[crate::ClosureCapture]) -> Option<LocalId> {
        let offset = self.seq_flags.get(&body)?;
        captures.iter().find(|c| c.offset == *offset).map(|c| c.local_id)
    }

    pub fn name(&self, id: crate::FuncId) -> String {
        self.names.get(&id).cloned().unwrap_or_else(|| id.to_string())
    }

    /// How a message names the callee, as `name` does; a stdlib native by
    /// the name the program wrote (`push`).
    pub fn written(&self, func: &crate::FunctionRef) -> String {
        if let Some(w) = func.written {
            return w.to_string();
        }
        match &func.callee {
            crate::Callee::Func(id) => self.name(*id),
            // What `drop` of a `Heap` lowers to.
            crate::Callee::Native(n) if n == "rask_free" => "drop".to_string(),
            crate::Callee::Native(n) => rask_stdlib::mir_metadata::lookup(n).map_or_else(|| n.clone(), |m| m.written.clone()),
            crate::Callee::Extern(n) => n.clone(),
        }
    }
}

pub fn modes_of(fns: &[MirFunction]) -> Modes {
    let mut modes = Modes {
        modes: fns.iter().map(|f| (f.id, f.param_modes.clone())).collect(),
        sequences: fns
            .iter()
            .map(|f| {
                let seq = |p: &crate::MirLocal| f.declared_params.iter().any(|d| d.local == p.id && d.sequence);
                (f.id, f.params.iter().map(seq).collect())
            })
            .collect(),
        frame_holders: fns
            .iter()
            .map(|f| {
                let holds = |p: &crate::MirLocal| {
                    f.declared_params.iter().find(|d| d.local == p.id).is_none_or(|d| d.holds_frame_pointer)
                };
                (f.id, f.params.iter().map(holds).collect())
            })
            .collect(),
        names: fns.iter().map(|f| (f.id, f.source_name.clone().unwrap_or_else(|| f.name.clone()))).collect(),
        seq_gives: HashMap::new(),
        seq_flags: fns
            .iter()
            .filter_map(|f| {
                let flag = f.seq_body.as_ref()?.flag?;
                let offset = f.blocks.iter().flat_map(|b| &b.statements).find_map(|s| match &s.kind {
                    MirStmtKind::LoadCapture { dst, offset, .. } if *dst == flag => Some(*offset),
                    _ => None,
                })?;
                Some((f.id, offset))
            })
            .collect(),
    };
    // A body that gives away a capture inside a nested sequence loop gives
    // it away too, once the nested one's answer is in: settle innermost out.
    let bodies: Vec<&MirFunction> = fns.iter().filter(|f| f.seq_body.is_some()).collect();
    loop {
        let mut changed = false;
        for f in &bodies {
            let gives = body_gives(f, &modes);
            if modes.seq_gives.get(&f.id) != Some(&gives) {
                modes.seq_gives.insert(f.id, gives);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    modes
}

/// The captures sequence loop body `func` may have given away by the time
/// it returns, by offset in its environment, by the way it returns.
fn body_gives(func: &MirFunction, modes: &Modes) -> Exits<u32> {
    let (Some(seq), false) = (&func.seq_body, func.blocks.is_empty()) else { return Exits::default() };
    let captures: BTreeMap<LocalId, u32> = func
        .blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|s| match &s.kind {
            MirStmtKind::LoadCapture { dst, offset, .. } if func.moving_locals.contains_key(dst) => Some((*dst, *offset)),
            _ => None,
        })
        .collect();
    if captures.is_empty() {
        return Exits::default();
    }
    let frame = move_frame(func, modes);
    let index: HashMap<BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    let entry = settle_entries(&frame, &index);
    // How each capture is gone over the states a way out ends in.
    let gone_over = |states: &[State]| -> Vec<(u32, Gone)> {
        let mut out = Vec::new();
        for (l, off) in &captures {
            let Some(first) = states.first() else { break };
            let g = states[1..].iter().fold(first.get(l).copied(), |g, s| meet(g, s.get(l).copied()));
            if let Some(g) = g.filter(|g| g.moved_at().is_some()) {
                out.push((*off, g));
            }
        }
        out
    };
    let after = |bi: usize, mut state: State| {
        run_block(&frame, bi, &mut state, &mut |_| {});
        state
    };
    let (mut done, mut returns) = (Vec::new(), Vec::new());
    for (bi, e) in entry.iter().enumerate() {
        let Some(e) = e else { continue };
        // A panic leaves the enclosing frame too, by its own cleanup.
        let block = &func.blocks[bi];
        if !matches!(block.terminator.kind, MirTerminatorKind::Return { .. }) || block.id == seq.outer {
            continue;
        }
        let state = after(bi, e.clone());
        if block.id == seq.returns { returns.push(state) } else { done.push(state) }
    }
    // A labelled exit raises the flag to its own value and then heads for
    // `seq.outer`, where they all meet: follow each from where it raises
    // the flag, so `break a` and `continue a` keep apart.
    let mut outer: BTreeMap<u64, Vec<State>> = BTreeMap::new();
    let outer_bi = index.get(&seq.outer).copied();
    for (bi, e) in entry.iter().enumerate() {
        let (Some(e), Some(flag), Some(oi)) = (e, seq.flag, outer_bi) else { continue };
        let block = &func.blocks[bi];
        let raised = block.statements.iter().find_map(|s| match &s.kind {
            MirStmtKind::Assign {
                dst,
                rvalue: MirRValue::Use(MirOperand::Constant(crate::operand::MirConst::Int(k))),
            } if *dst == flag && *k >= crate::lower::OUTER_EXIT_BASE => Some(*k as u64),
            _ => None,
        });
        let Some(k) = raised else { continue };
        let mut from: Vec<Option<State>> = vec![None; func.blocks.len()];
        from[bi] = Some(e.clone());
        flow(&frame, &index, &mut from, vec![block.id]);
        if let Some(s) = from[oi].take() {
            outer.entry(k).or_default().push(after(oi, s));
        }
    }
    Exits {
        done: gone_over(&done),
        returns: gone_over(&returns),
        outer: outer.iter().map(|(k, states)| (*k, gone_over(states))).filter(|(_, g)| !g.is_empty()).collect(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gone {
    /// Handed on along every path here.
    Moved(Span),
    /// Handed on along some paths here, holding its value along others.
    Maybe(Span),
    /// Handed on along some paths here and owing nothing along the rest:
    /// reading it is wrong, but nothing is left to consume.
    MaybePaid(Span),
    /// Owes nothing along every path here, and reading it is fine: its
    /// `let` is still ahead, or a part of it went on (`close(w.conn)`), or
    /// its variant was tested (`match s`, `maybe? as c`), which hands the
    /// payload to the arm.
    Settled,
    /// Settled along some paths here, holding its value along the rest.
    MaybeSettled,
    /// Holds nothing: `o = none` stored by address. It owes nothing, and
    /// whatever another path says of it holds here too, so where paths meet
    /// it takes the other path's state, and so do the flags of the
    /// `ensure`s on it (`Frame::join`): one runs or stands down to the same
    /// effect (ctrl.ensure/C7).
    Empty,
    /// An `ensure` flag set only along paths where its variable holds
    /// nothing. The cleanup has nothing to do there, so the flag reads as
    /// not set; once the variable is written again it is `MaybeSettled`,
    /// since along those paths the cleanup still stands down.
    MootSet,
}

/// Whether a variable still owes its value along the paths reaching a point.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Owes {
    No,
    Some,
    All,
}

impl Gone {
    /// Where the value was handed on, for one that was.
    fn moved_at(self) -> Option<Span> {
        match self {
            Gone::Moved(s) | Gone::Maybe(s) | Gone::MaybePaid(s) => Some(s),
            Gone::Settled | Gone::MaybeSettled | Gone::Empty | Gone::MootSet => None,
        }
    }

    /// Whether it was handed on along only some paths.
    fn maybe_moved(self) -> bool {
        matches!(self, Gone::Maybe(_) | Gone::MaybePaid(_))
    }

    /// The state from where it went (span, along every path?) and what it owes.
    fn from_parts(moved: Option<(Span, bool)>, owes: Owes) -> Option<Gone> {
        match (moved, owes) {
            (None, Owes::All) => None,
            (None, Owes::No) => Some(Gone::Settled),
            (None, Owes::Some) => Some(Gone::MaybeSettled),
            (Some((s, true)), _) => Some(Gone::Moved(s)),
            (Some((s, false)), Owes::No) => Some(Gone::MaybePaid(s)),
            (Some((s, false)), _) => Some(Gone::Maybe(s)),
        }
    }
}

fn parts(g: Option<Gone>) -> (Option<(Span, bool)>, Owes) {
    match g {
        None => (None, Owes::All),
        Some(Gone::Moved(s)) => (Some((s, true)), Owes::No),
        Some(Gone::Maybe(s)) => (Some((s, false)), Owes::Some),
        Some(Gone::MaybePaid(s)) => (Some((s, false)), Owes::No),
        Some(Gone::Settled | Gone::Empty) => (None, Owes::No),
        Some(Gone::MaybeSettled) => (None, Owes::Some),
        Some(Gone::MootSet) => (None, Owes::All),
    }
}

fn owes(g: Option<Gone>) -> Owes {
    parts(g).1
}

/// Which variables are empty at a point. A variable not listed holds its value.
type State = BTreeMap<LocalId, Gone>;

/// A variable and the field indices down to a part of it.
type Place = (LocalId, Vec<u32>);

/// A variable's state where two paths meet; `None` holds its value. Where
/// it went and what it owes meet separately, so a value consumed on one
/// path and not yet declared on the other owes nothing.
fn meet(a: Option<Gone>, b: Option<Gone>) -> Option<Gone> {
    match (a, b) {
        (Some(Gone::Empty), other) | (other, Some(Gone::Empty)) => {
            return match other {
                Some(Gone::Moved(s)) => Some(Gone::MaybePaid(s)),
                other => other,
            };
        }
        (Some(Gone::MootSet), other) | (other, Some(Gone::MootSet)) => {
            return match other {
                None | Some(Gone::MootSet) => Some(Gone::MootSet),
                _ => Some(Gone::MaybeSettled),
            };
        }
        _ => {}
    }
    let (ma, oa) = parts(a);
    let (mb, ob) = parts(b);
    let moved = match (ma, mb) {
        (None, None) => None,
        (Some((s, x)), Some((_, y))) => Some((s, x && y)),
        (Some((s, _)), None) | (None, Some((s, _))) => Some((s, false)),
    };
    let owes = if oa == ob { oa } else { Owes::Some };
    Gone::from_parts(moved, owes)
}

struct Frame<'a> {
    func: &'a MirFunction,
    modes: &'a Modes,
    /// A temporary lowering made to hold a variable's value or address,
    /// mapped to that variable.
    root: HashMap<LocalId, LocalId>,
    /// The temporaries in `root` that hold the variable's address (`&s`).
    /// Copying one copies the address, which moves nothing out of `s`
    /// (`let sp = &s`); a take through it (`rask_field_take(t, …)`) does.
    addresses: std::collections::HashSet<LocalId>,
    /// Temporaries assigned more than once: an `if` or `match` result.
    joins: std::collections::HashSet<LocalId>,
    /// `a = p + 0` on a parameter reached by pointer: `a` is its slot.
    slot_of: HashMap<LocalId, LocalId>,
    /// `t = v.k`, a field or payload read out of a linear variable `v`,
    /// mapped to `v`; a part of a part maps to the same `v`.
    part_of: HashMap<LocalId, LocalId>,
    /// The address of a part of a linear variable (`a = v + 8`), mapped to
    /// that variable: taking the part out through it (`let (a, b) = t`)
    /// hands the part on.
    part_at: HashMap<LocalId, LocalId>,
    /// A temporary read out of a variable by field projections, mapped to
    /// that variable and the field indices down to it, so giving away
    /// `p.a` is told apart from `p.b`.
    path_of: HashMap<LocalId, Place>,
    /// Unnamed temporaries whose value the function returns: the returned local,
    /// what is copied or wrapped into it, and the payload stored into a
    /// returned `T or E` built in place. Handing a value into one is returning it.
    returned: std::collections::HashSet<LocalId>,
    /// A name or branch result a lent part is copied into (`let y = items`,
    /// `match v[0] { Bag(items, n) => items }`), mapped to that part: the
    /// part under another name, which copying into it doesn't hand on
    /// (#2314). Handing it on later or returning it is reported by the
    /// views check when the part is a view (E0906, E0879, as for
    /// `let y = v[0].items`), and by `lender` here when it isn't.
    rebound: HashMap<LocalId, LocalId>,
    /// A sequence loop's body built as a closure, mapped to the variables of
    /// this frame it may give away and where (`Modes::seq_gives`): calling
    /// it leaves them maybe gone. With them, the flag it raises to say how
    /// it left (`Modes::seq_flag`).
    body_gives: HashMap<LocalId, (Exits<LocalId>, Option<LocalId>)>,
    /// The variables a closure names out of its environment.
    captures: std::collections::HashSet<LocalId>,
    /// An `ensure` flag on a variable reached by address, mapped to that
    /// variable (`join`).
    flag_of: HashMap<LocalId, LocalId>,
    /// The exits at which an unnamed temp is owed whole rather than part
    /// by part, as `debts::unpaid` found them: `held` reports it there.
    owed_whole: std::collections::HashSet<(BlockId, LocalId)>,
}

impl Frame<'_> {
    /// Meet the state of another path into `into`. An `ensure` flag on a
    /// variable that holds nothing (`o = none`) along one path takes the
    /// other path's flag, as the variable takes the other path's state:
    /// whether the cleanup runs there is moot. Set along the empty path, it
    /// is `MootSet`, so a value written into the variable later still finds
    /// the `ensure` cancelled there (ctrl.ensure/C7).
    fn join(&self, into: &mut State, from: &State) -> bool {
        let keys: std::collections::BTreeSet<LocalId> = into.keys().chain(from.keys()).copied().collect();
        let empty = |st: &State, l: LocalId| {
            self.flag_of.get(&l).is_some_and(|v| st.get(v) == Some(&Gone::Empty))
        };
        // Along the empty path the flag's own state only matters once the
        // variable is written again.
        let moot = |mine: Option<Gone>, theirs: Option<Gone>| match (mine, theirs) {
            (Some(_), None) => Some(Gone::MootSet),
            _ => theirs,
        };
        let before = into.clone();
        let mut changed = false;
        for l in keys {
            let was = into.get(&l).copied();
            let other = from.get(&l).copied();
            let now = match (empty(&before, l), empty(from, l)) {
                (true, false) => moot(was, other),
                (false, true) => moot(other, was),
                _ => meet(was, other),
            };
            if now != was {
                changed = true;
                match now {
                    Some(g) => into.insert(l, g),
                    None => into.remove(&l),
                };
            }
        }
        changed
    }

    /// `v` takes a new value: it holds it, and an `ensure` flag set where `v`
    /// was empty counts again (`Gone::MootSet`).
    fn written(&self, v: LocalId, state: &mut State) {
        state.remove(&v);
        for (flag, _) in self.flag_of.iter().filter(|(_, x)| **x == v) {
            if state.get(flag) == Some(&Gone::MootSet) {
                state.insert(*flag, Gone::MaybeSettled);
            }
        }
    }

    /// Who owns `l` when this frame only reads it: a parameter without
    /// `take` (behind `mutate`, only a linear one can't be handed on, and
    /// `handing_on` says which use this is), or a closure's capture.
    fn lender(&self, l: LocalId, handing_on: bool) -> Option<Lender> {
        // A rebound part the views check doesn't follow (a resource, which
        // lowering never takes a view of) is lent here, under its new name.
        match self.rebound.get(&l) {
            Some(p) if !self.func.views.contains_key(p) => lender(self.func, *p, handing_on),
            _ => lender(self.func, l, handing_on),
        }
    }

    /// `l` is a variable the program wrote.
    fn named(&self, l: LocalId) -> bool {
        self.func.locals.get(l).is_some_and(|x| x.name.is_some())
    }

    /// `op` holds a part a pattern read out of a value this frame only
    /// borrows, directly or under a name it was rebound to.
    fn lent_part(&self, op: &MirOperand) -> Option<LocalId> {
        let l = uses::operand_local(op)?;
        let l = self.root.get(&l).copied().unwrap_or(l);
        let part = self.rebound.get(&l).copied().unwrap_or(l);
        // A capture's payload read inside the closure (`let x = o!`, `let x
        // = o ?? d`) is the capture's under a new name, as `let x = h.v` is
        // a view of `h`: reading it hands nothing on, handing `x` on later
        // is reported as handing on `o`. `mut w = o!` isn't rebound
        // (`mut_joins`), so it still hands the payload on. Not a resource:
        // `x` would be one the closure must consume, and `let x = o ?? Conn(…)`
        // is the capture's on one path and a fresh one on the other.
        let resource = matches!(self.func.moving_locals.get(&part), Some(rask_check::MoveCause::Resource { .. }));
        let of_capture = !resource
            && self.func.parts.iter().any(|p| p.local == part && self.func.borrowed_captures.iter().any(|c| c.local == p.root));
        if of_capture {
            return lender(self.func, part, true).is_some().then_some(part);
        }
        // Otherwise only a part a pattern named (`Bag(items, n)`). What `r!`
        // or `s.c!` of a loop item or parameter reads out is handed on where
        // it is bound: `mut w = r!` would be a writable copy sharing the
        // caller's heap fields (#2150).
        if !self.named(part) {
            return None;
        }
        matches!(lender(self.func, part, true), Some(Lender::Part { .. })).then_some(part)
    }

    /// `l` as a parameter the program wrote, with its mode.
    fn declared(&self, l: LocalId) -> Option<(crate::DeclaredParam, ParamMode)> {
        let d = self.func.declared_params.iter().find(|d| d.local == l)?.clone();
        let i = self.func.params.iter().position(|p| p.id == l)?;
        Some((d, self.func.param_modes.get(i).copied().unwrap_or(ParamMode::Borrow)))
    }

    /// A `mutate` parameter that is passed as a pointer to the caller's
    /// slot (one that isn't an aggregate): reading it loads through the
    /// pointer, and giving it a new value stores through it.
    fn by_pointer(&self, l: LocalId) -> bool {
        by_pointer(self.func, l)
    }

    /// The parameter whose slot `l` addresses, when it is one.
    fn slot(&self, l: LocalId) -> Option<LocalId> {
        if self.by_pointer(l) {
            return Some(l);
        }
        self.slot_of.get(&l).copied()
    }

    /// Block `bi` calls a sequence loop's body and then tests the flag it
    /// raised (`return` or `break outer` in the body): what each way out
    /// gave away, the flag test's `return` target and the rest.
    fn flag_test(&self, bi: usize) -> Option<(&Exits<LocalId>, &[(u64, BlockId)])> {
        let block = &self.func.blocks[bi];
        let MirTerminatorKind::Switch { value: MirOperand::Local(flag), cases, .. } = &block.terminator.kind else {
            return None;
        };
        block.statements.iter().rev().find_map(|s| {
            let MirStmtKind::ClosureCall { args, .. } = &s.kind else { return None };
            args.iter()
                .filter_map(uses::operand_local)
                .filter_map(|a| self.body_gives.get(&a))
                .find(|(_, raised)| *raised == Some(*flag))
                .map(|(exits, _)| (exits, cases.as_slice()))
        })
    }

    /// What the sequence loop body called in block `bi` gave away on the
    /// way out that leads to `to`.
    fn left_by(&self, bi: usize, to: BlockId, state: &mut State) {
        let Some((exits, cases)) = self.flag_test(bi) else { return };
        match cases.iter().find(|(_, b)| *b == to).map(|(k, _)| *k) {
            Some(1) => self.gone_after(&exits.returns, true, state),
            Some(k) => {
                if let Some((_, gives)) = exits.outer.iter().find(|(o, _)| *o == k) {
                    self.gone_after(gives, true, state);
                }
            }
            None => self.gone_after(&exits.done, false, state),
        }
    }

    /// The body gave these variables away along the paths here. `ran`: the
    /// way out says the body ran (a `return` or labelled exit in it), so a
    /// variable it gave away on every path to that exit is gone. Otherwise
    /// the sequence may have been empty, and it's gone only maybe.
    fn gone_after(&self, gives: &[(LocalId, Gone)], ran: bool, state: &mut State) {
        for &(l, g) in gives {
            let (Some(v), Some(at)) = (self.variable(l), g.moved_at()) else { continue };
            let now = match g {
                Gone::Moved(_) if ran => Some(g),
                _ => meet(state.get(&v).copied(), Some(Gone::Moved(at))),
            };
            match now {
                Some(g) => state.insert(v, g),
                None => state.remove(&v),
            };
        }
    }

    /// A by-pointer parameter the statement takes the value out of: the
    /// slot handed to `rask_field_take`, which leaves it empty.
    fn takes_slot(&self, kind: &MirStmtKind) -> Option<LocalId> {
        match kind {
            MirStmtKind::Call { func, args, dst } if func.is_native(crate::runtime_ops::FIELD_TAKE) => {
                // A closure reaches a capture it borrows through its
                // address, so taking the whole value out of that address
                // gives the capture away. A sequence loop's body reaches
                // every capture so (`settle_entries`).
                let a = args.first().and_then(uses::operand_local)?;
                let p = self.slot(a).or_else(|| {
                    self.variable(a).filter(|v| {
                        self.func.borrowed_captures.iter().any(|c| c.local == *v)
                            || (self.func.seq_body.is_some() && self.captures.contains(v))
                    })
                })?;
                if !takes_all_of(self.func, p, *dst) {
                    return None;
                }
                self.variable(p)
            }
            _ => None,
        }
    }

    /// A by-pointer parameter the statement writes a whole new value into,
    /// or releases what its slot holds just before that write.
    fn writes_slot(&self, kind: &MirStmtKind) -> Option<LocalId> {
        match kind {
            // `p = Pet(…)` in a sequence loop's body, `p` the enclosing
            // frame's: the body writes the whole value through the capture.
            MirStmtKind::Store { addr, offset: 0, field: None, .. } | MirStmtKind::ReleaseSlot { addr, offset: 0, .. }
                if self.func.seq_body.is_some() && self.captures.contains(addr) =>
            {
                self.variable(*addr)
            }
            MirStmtKind::Store { addr, offset: 0, .. } | MirStmtKind::ReleaseSlot { addr, offset: 0, .. } => {
                self.slot(*addr)
            }
            _ => None,
        }
    }

    fn name_of(&self, l: LocalId) -> String {
        self.func
            .locals
            .iter()
            .find(|x| x.id == l)
            .and_then(|x| x.name.clone())
            .or_else(|| self.func.parts.iter().find(|p| p.local == l).and_then(|p| p.shown.clone()))
            .unwrap_or_default()
    }

    fn consume_of(&self, l: LocalId) -> Vec<String> {
        self.func.linear_locals.get(&l).map(|o| o.consume.clone()).unwrap_or_default()
    }

    fn cause_of(&self, l: LocalId) -> rask_check::MoveCause {
        self.func.moving_locals.get(&l).cloned().unwrap_or(rask_check::MoveCause::Unknown)
    }

    /// Does `l` move only because of this generic instance's type?
    fn by_instance(&self, l: LocalId) -> bool {
        matches!(self.func.moving_locals.get(&l), Some(rask_check::MoveCause::AtInstance(_)))
    }

    /// A temporary that is built, handed to closure calls and dropped, never
    /// kept: what it holds is passed on, not given away.
    fn only_passed_on(&self, t: LocalId) -> bool {
        if self.func.locals.get(t).is_some_and(|x| x.name.is_some()) {
            return false;
        }
        self.func.blocks.iter().all(|b| {
            !uses::terminator_uses(&b.terminator).contains(&t)
                && b.statements.iter().all(|s| match &s.kind {
                    MirStmtKind::ClosureCall { .. }
                    | MirStmtKind::Drop { .. }
                    | MirStmtKind::ZeroAggregate { .. }
                    | MirStmtKind::UnwindArm { .. } => true,
                    MirStmtKind::Store { addr, .. } if *addr == t => true,
                    _ => !uses::stmt_uses(s).contains(&t),
                })
        })
    }

    /// Hand `v` on at `at`. A parameter the caller only lent can't be; that
    /// is reported, and the value is taken as still there so its later reads
    /// aren't reported too, and as owing nothing, so the leak checks don't
    /// ask for the hand-on that was just refused.
    /// `bi` is the block it happens in.
    fn give(&self, v: LocalId, at: Span, to: Option<&str>, bi: usize, state: &mut State, report: &mut impl FnMut(Finding)) {
        if let Some(owner) = self.lender(v, true) {
            let again = runs_again(self.func, self.func.blocks[bi].id);
            report(Finding::GaveAwayBorrowed {
                name: self.name_of(v),
                at,
                owner,
                to: to.map(str::to_string),
                again,
                by_instance: self.by_instance(v),
            });
            self.settle(v, state);
            return;
        }
        state.insert(v, Gone::Moved(at));
    }

    /// A store into `addr` hands the value back to the caller: `addr` is a
    /// returned `T?` or `T or E` built in place. A struct literal holding
    /// the value is giving it away into the struct instead.
    fn returns_payload(&self, addr: LocalId) -> bool {
        self.returned.contains(&addr)
            && self
                .func
                .locals
                .iter()
                .any(|x| x.id == addr && matches!(x.ty, MirType::Option(_) | MirType::Result { .. }))
    }

    /// Return `v`. A parameter the caller still owns can't be returned.
    fn give_back(&self, v: LocalId, at: Span, state: &mut State, report: &mut impl FnMut(Finding)) {
        if let Some(owner) = self.lender(v, false) {
            report(Finding::ReturnedBorrowed { name: self.name_of(v), at, owner, by_instance: self.by_instance(v) });
            return;
        }
        state.insert(v, Gone::Moved(at));
    }

    /// A new value written into linear variable `l` while it may still
    /// hold the old one, which would be thrown away unconsumed.
    fn overwrite(&self, l: LocalId, at: Span, state: &State, report: &mut impl FnMut(Finding)) {
        // An unnamed value left owing was dropped where it was made; `held`
        // reports it there.
        let unnamed = self.func.linear_locals.get(&l).is_some_and(|o| o.discarded.is_some());
        if !unnamed && owes(state.get(&l).copied()) != Owes::No {
            report(Finding::Overwritten { name: self.name_of(l), at, consume: self.consume_of(l), through: None, payload: false });
        }
    }

    /// At a return: each linear variable still holding its value.
    fn held(&self, block: BlockId, at: Span, state: &State, report: &mut impl FnMut(Finding)) {
        let on_try = self.func.try_exits.contains(&block);
        let borrowing = if on_try { borrowing_handles(self.func) } else { HashSet::new() };

        for &l in self.func.linear_locals.keys() {
            // Reported once, where it was bound.
            if self.func.chain_bindings.iter().any(|b| b.local == l) {
                continue;
            }
            // Owed field by field: `debts::unpaid` reports each one, unless
            // at this exit its parts are all owed alike. Then it is reported
            // here, whole: dropped, or left half-built by an early exit.
            if self.func.field_debts.iter().any(|d| d.owner == l) && !self.owed_whole.contains(&(block, l)) {
                continue;
            }
            let maybe = match owes(state.get(&l).copied()) {
                Owes::All => false,
                Owes::Some => true,
                Owes::No => continue,
            };
            if let Some(ty) = self.func.linear_locals.get(&l).and_then(|o| o.discarded.clone()) {
                if let Some(made) = self.acquired_at(l) {
                    report(if on_try {
                        Finding::UnnamedLeaksEarly { ty, made, at, on_try: true }
                    } else if self.consumed_somewhere(l) {
                        // Taken on the normal path, so this exit left early:
                        // `Holds(c: Conn(id: 1), n: match k { 0 => return -5 … })`.
                        Finding::UnnamedLeaksEarly { ty, made, at: made, on_try: false }
                    } else {
                        Finding::Discarded { ty, at: made }
                    });
                }
                continue;
            }
            let heap = self.func.locals.get(l).is_some_and(|x| matches!(x.ty, MirType::Heap(_)));
            let on_try = on_try.then(|| self.acquired_at(l)).flatten();
            let opaque = self.func.linear_locals.get(&l).and_then(|o| o.opaque.clone());
            let borrows = borrowing.contains(&l);
            report(Finding::NotConsumed { name: self.name_of(l), at, maybe, heap, on_try, borrows, consume: self.consume_of(l), opaque });
        }
    }

    /// Whether some statement hands `l` on (the moves `run_block` counts)
    /// or a return gives it back: the path through there pays for the temp.
    /// Lending it to a call that borrows, or reading a field, pays nothing.
    fn consumed_somewhere(&self, l: LocalId) -> bool {
        self.func.blocks.iter().any(|b| {
            b.statements.iter().any(|s| self.moves(&s.kind).contains(&l))
                || matches!(&b.terminator.kind, MirTerminatorKind::Return { value: Some(MirOperand::Local(v)) } if *v == l)
        }) || debts::part_given(self, l)
    }

    /// Where linear variable `l` first gets its value: a statement that
    /// assigns it, or the clearing of its storage that starts a struct
    /// literal built in place (`run_block`).
    fn acquired_at(&self, l: LocalId) -> Option<Span> {
        self.func
            .blocks
            .iter()
            .flat_map(|b| &b.statements)
            .find(|s| uses::stmt_def(s) == Some(l) || matches!(&s.kind, MirStmtKind::ZeroAggregate { local } if *local == l))
            .map(|s| s.span)
    }

    /// At a return: each `mutate` parameter that is still empty.
    fn left_empty(&self, block: BlockId, at: Span, state: &State, report: &mut impl FnMut(Finding)) {
        let early = self.func.try_exits.contains(&block).then_some(at);
        for d in &self.func.declared_params {
            if !matches!(self.declared(d.local), Some((_, ParamMode::Mutate))) {
                continue;
            }
            if let Some(g) = state.get(&d.local) {
                let Some(consumed_at) = g.moved_at() else { continue };
                report(Finding::MutateLeftEmpty {
                    name: self.name_of(d.local),
                    consumed_at,
                    declared_at: d.at,
                    maybe: g.maybe_moved(),
                    early,
                    by_instance: self.by_instance(d.local),
                });
            }
        }
    }

    /// The resource variable `stmt` empties: `o = none` on an `o` an
    /// `ensure` reaches by address is cleared, then `none` stored over the
    /// whole of it.
    pub(super) fn stores_empty(&self, stmt: &crate::MirStmt) -> Option<LocalId> {
        let MirStmtKind::Store { addr, offset: 0, value: MirOperand::Local(t), .. } = &stmt.kind else {
            return None;
        };
        let v = self.variable(*addr)?;
        let ty = |l: LocalId| self.func.locals.get(l).map(|x| &x.ty);
        let whole = ty(*t).is_some() && ty(*t) == ty(v);
        (whole && self.func.empty_values.contains(t) && self.func.linear_locals.contains_key(&v)).then_some(v)
    }

    fn variable(&self, l: LocalId) -> Option<LocalId> {
        let r = self.root.get(&l).copied().unwrap_or(l);
        self.func.moving_locals.contains_key(&r).then_some(r)
    }

    /// `l` as a linear variable, through the temporaries that hold it.
    fn linear(&self, l: LocalId) -> Option<LocalId> {
        let r = self.root.get(&l).copied().unwrap_or(l);
        self.func.linear_locals.contains_key(&r).then_some(r)
    }

    /// A part of a linear variable went on, or its variant was tested: it
    /// owes nothing more along this path.
    fn settle(&self, v: LocalId, state: &mut State) {
        let (moved, _) = parts(state.get(&v).copied());
        if let Some(g) = Gone::from_parts(moved, Owes::No) {
            state.insert(v, g);
        }
    }

    /// Whether `op` holds an optional, a `T or E` or an enum: a value whose
    /// fields are some variant's payload.
    fn is_variant_value(&self, op: &MirOperand) -> bool {
        let Some(l) = uses::operand_local(op) else { return false };
        self.func.local(l).is_some_and(|x| {
            matches!(x.ty, MirType::Option(_) | MirType::Result { .. } | MirType::Enum(_))
        })
    }

    /// Settle the linear variable `op` is a part of, if it is one.
    fn settle_part(&self, op: &MirOperand, state: &mut State) {
        if let Some(v) = uses::operand_local(op).and_then(|l| self.part_of.get(&l)) {
            self.settle(*v, state);
        }
    }

    /// Whether `l`'s bytes could hold a value that must be consumed. A
    /// number or a string can't, so reading one out of a resource hands
    /// nothing on.
    fn can_hold_linear(&self, l: LocalId) -> bool {
        // A `@handle` resource lowers to a bare `ptr`, so its MIR type
        // alone says nothing: the variable being linear, or lowering
        // marking the temp as holding one or taking a value, does.
        let marked = self.func.handle_temps.contains(&l) || self.func.taking_temps.contains(&l);
        if self.func.linear_locals.contains_key(&l) || marked {
            return true;
        }
        self.func.locals.get(l).is_some_and(|x| {
            !matches!(
                x.ty,
                MirType::Bool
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
                    | MirType::Void
                    | MirType::Buffer
                    | MirType::Ptr
                    | MirType::RawPtr
                    | MirType::FuncPtr(_)
            )
        })
    }

    /// What handing `op` on pays: a variable, or a fresh linear value
    /// nothing names yet, which owes a consume where it was made
    /// (`note_unnamed_linear`).
    fn op_owed(&self, op: &MirOperand) -> Option<LocalId> {
        self.op_variable(op).or_else(|| uses::operand_local(op).and_then(|l| self.linear(l)))
    }

    fn op_variable(&self, op: &MirOperand) -> Option<LocalId> {
        uses::operand_local(op).and_then(|l| self.variable(l))
    }

    /// Whether assigning a variable to `l` hands it on: `l` is a program
    /// variable, an `if`/`match` result, or a literal part moved in place.
    fn keeps(&self, l: LocalId) -> bool {
        self.joins.contains(&l)
            || self.func.taking_temps.contains(&l)
            || self.func.locals.get(l).is_some_and(|x| x.name.is_some())
    }

    /// Whether the call takes the value of argument `i`, `arg`. A call
    /// that keeps a variable's address (`ptrs.push(&s)`, `take p: *Big`)
    /// keeps the pointer and leaves `s` where it is (#2225). The one call
    /// that takes the value out through an address is `rask_field_take`,
    /// which is how a closure or loop body takes a frame variable
    /// (`take_through_address`).
    fn gives(&self, func: &crate::FunctionRef, i: usize, arg: &MirOperand) -> bool {
        keeps_arg(self.modes, func, i) && (func.is_native(crate::runtime_ops::FIELD_TAKE) || !self.is_address(arg))
    }

    /// `gives`, for a closure call: a `take` parameter handed `&s` keeps the
    /// address, not `s` (#2225).
    fn gives_to_closure(&self, mode: ParamMode, arg: &MirOperand) -> bool {
        mode == ParamMode::Take && !self.is_address(arg)
    }

    /// The linear variables a call hands a part of on: `w.conn.close()`,
    /// or `w.inner.close()` through an `any Closer` part.
    fn parts_given(&self, kind: &MirStmtKind) -> Vec<LocalId> {
        let part = |l: LocalId| self.part_of.get(&l).copied();
        match kind {
            MirStmtKind::Call { func, args, .. } => args
                .iter()
                .enumerate()
                .filter(|(i, a)| self.gives(func, *i, a))
                .filter_map(|(_, a)| uses::operand_local(a).and_then(part))
                .collect(),
            MirStmtKind::InterfaceCall { interface_object, takes_receiver, args, taken, .. } => takes_receiver
                .then_some(*interface_object)
                .into_iter()
                .chain(
                    args.iter()
                        .zip(taken)
                        .filter(|(a, t)| **t && !self.is_address(a))
                        .filter_map(|(a, _)| uses::operand_local(a)),
                )
                .filter_map(part)
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The operands one statement hands to a new owner: arguments a call
    /// keeps, the value assigned to a variable, a store's value. Storing or
    /// copying a variable's address (`let sp = &s`) hands on the pointer
    /// and leaves `s` where it is; a call's arguments are sorted by `gives`.
    fn handed_on<'k>(&self, kind: &'k MirStmtKind) -> Vec<&'k MirOperand> {
        let ops = self.handed_on_any(kind);
        match kind {
            MirStmtKind::Assign { .. } | MirStmtKind::Store { .. } | MirStmtKind::ArrayStore { .. } => {
                ops.into_iter().filter(|op| !self.is_address(op)).collect()
            }
            _ => ops,
        }
    }

    /// `op` is a temporary holding a variable's address (`&s`).
    fn is_address(&self, op: &MirOperand) -> bool {
        uses::operand_local(op).is_some_and(|l| self.addresses.contains(&l))
    }

    fn handed_on_any<'k>(&self, kind: &'k MirStmtKind) -> Vec<&'k MirOperand> {
        match kind {
            MirStmtKind::Call { func, args, .. } => {
                args.iter().enumerate().filter(|(i, a)| self.gives(func, *i, a)).map(|(_, a)| a).collect()
            }
            MirStmtKind::Assign { dst, .. } if self.func.held_joins.contains(dst) => Vec::new(),
            // Rebinding a lent part hands nothing on (`rebound`).
            MirStmtKind::Assign { dst, rvalue: MirRValue::Use(op) } if self.keeps(*dst) => {
                if self.rebound.contains_key(dst) && self.lent_part(op).is_some() {
                    Vec::new()
                } else {
                    vec![op]
                }
            }
            MirStmtKind::ClosureCall { args, modes, .. } => {
                args.iter().zip(modes).filter(|(a, m)| self.gives_to_closure(**m, a)).map(|(a, _)| a).collect()
            }
            // A `take` parameter of a method called through a box.
            MirStmtKind::InterfaceCall { args, taken, .. } => {
                args.iter().zip(taken).filter(|(a, t)| **t && !self.is_address(a)).map(|(a, _)| a).collect()
            }
            MirStmtKind::Assign { dst, .. } | MirStmtKind::Store { addr: dst, .. } if self.func.copies_in.contains(dst) || self.func.lent_wraps.contains(dst) =>
            {
                Vec::new()
            }
            MirStmtKind::Assign { rvalue: MirRValue::WrapSome(op), .. } => vec![op],
            // An array element is another owner, as a field is: `a[0] = s`
            // hands `s` to `a`. Left out, `s` read on as if it were still
            // there, and a `Heap` stored that way was still owed (#2478).
            MirStmtKind::Store { value, .. } | MirStmtKind::ArrayStore { value, .. } => vec![value],
            // A box that owns its value took it; one that lends it (a
            // borrowing `any` argument) left it with its name.
            MirStmtKind::InterfaceBox { value, owns_value: true, .. } => vec![value],
            _ => Vec::new(),
        }
    }

    /// The variables one statement hands on.
    fn moves(&self, kind: &MirStmtKind) -> Vec<LocalId> {
        match kind {
            // A `take self` method through a box takes the box, and its
            // `take` parameters what they're given.
            MirStmtKind::InterfaceCall { interface_object, takes_receiver: true, .. } => self
                .variable(*interface_object)
                .into_iter()
                .chain(self.handed_on(kind).into_iter().filter_map(|op| self.op_owed(op)))
                .collect(),
            // A closure that keeps its own copy of a capture (`own`, `spawn`,
            // one that escapes) takes it; the free pass reads the same flags.
            // A task carrying off what this frame only borrows is reported
            // as that (`views::tasks::carried_loans`).
            MirStmtKind::ClosureCreate { dst, captures, .. } => {
                let task = self.func.carrying_tasks.iter().any(|t| t.closure == *dst);
                captures
                    .iter()
                    .filter(|c| !c.by_ref && c.owns.is_some() && !c.lent)
                    .filter(|c| !(task && self.lender(c.local_id, true).is_some()))
                    .filter_map(|c| self.variable(c.local_id))
                    .collect()
            }
            // `x = x` hands nothing on. A fresh linear value nothing names
            // yet (a block's last value, an arm's, an `if`'s or a `match`'s)
            // owes a consume where it was made, and handing it on pays it:
            // `let t = if c { mk(1) } else { mk(2) }` moves each arm's value
            // into the `if`'s, and that into `t`. Read in place, it stays
            // owed: `(if c { mk(1) } else { mk(2) }).id` drops one.
            _ => {
                let dst = match kind {
                    MirStmtKind::Assign { dst, .. } => Some(*dst),
                    _ => None,
                };
                self.handed_on(kind)
                    .into_iter()
                    .filter_map(|op| self.op_owed(op))
                    .filter(|v| Some(*v) != dst)
                    .collect()
            }
        }
    }
}

impl Frame<'_> {
    /// `p = v + offset` on an aggregate variable: the address of a slot in
    /// it. Lowering takes one to keep a link's edge records in step with a
    /// store into the slot, `t = Tree(at: a, …)` after `t` was given away
    /// among them; taking an address reads nothing of the value.
    fn takes_address(&self, kind: &MirStmtKind) -> bool {
        let MirStmtKind::Assign {
            rvalue: MirRValue::BinaryOp { op: BinOp::Add, left: MirOperand::Local(v), .. },
            ..
        } = kind
        else {
            return false;
        };
        self.func.locals.iter().any(|x| {
            x.id == *v
                && matches!(
                    x.ty,
                    MirType::Struct(_) | MirType::Tuple(_) | MirType::Array { .. } | MirType::Enum(_)
                        | MirType::Option(_) | MirType::Result { .. }
                )
        })
    }

    fn reach(&self, index: &HashMap<BlockId, usize>, from: BlockId) -> std::collections::HashSet<BlockId> {
        self.reach_short_of(index, from, None)
    }

    /// `reach`, not going on past `stop`: inside a loop, everything after a
    /// branch leads back round to it.
    fn reach_short_of(
        &self,
        index: &HashMap<BlockId, usize>,
        from: BlockId,
        stop: Option<BlockId>,
    ) -> std::collections::HashSet<BlockId> {
        let mut seen = std::collections::HashSet::from([from]);
        let mut stack = vec![from];
        while let Some(b) = stack.pop() {
            if Some(b) == stop {
                continue;
            }
            let Some(&bi) = index.get(&b) else { continue };
            for s in cfg::successors(&self.func.blocks[bi].terminator) {
                if seen.insert(s) {
                    stack.push(s);
                }
            }
        }
        seen
    }

    /// The state once a `cleanup_return` has run its `ensure` bodies, in
    /// chain order. Each body ends in `unreachable`, the code generator
    /// running the next one after it, so the walk over the graph sees each
    /// body on its own; whether anything is left owed at the return depends
    /// on all of them having run. A body whose consumes are already gone
    /// was cancelled and doesn't run.
    ///
    /// A body whose consumes are gone on some paths only is cancelled on
    /// those and runs on the rest, so whether the value is consumed twice
    /// depends on the path (ctrl.ensure/C4).
    fn after_cleanups(&self, chain: &[BlockId], state: &State, report: &mut dyn FnMut(Finding)) -> State {
        let index: HashMap<BlockId, usize> = self.func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
        let mut now = state.clone();
        for &body in chain {
            if !index.contains_key(&body) {
                continue;
            }
            let blocks = self.reach(&index, body);
            let consumed: Vec<LocalId> = blocks
                .iter()
                .filter_map(|b| index.get(b))
                .flat_map(|&bi| self.func.blocks[bi].statements.iter().flat_map(|s| self.hands_on_any_of(&s.kind)))
                .collect();
            let partly: Vec<(LocalId, Span)> = consumed
                .iter()
                .filter_map(|v| match now.get(v) {
                    Some(Gone::Maybe(at) | Gone::MaybePaid(at)) => Some((*v, *at)),
                    _ => None,
                })
                .collect();
            // Its flag says consumed: the cleanup stands down, even when the
            // variable was written again since (ctrl.ensure/C7).
            if self.ensure_flag_set(index[&body], &now) {
                continue;
            }
            if !partly.is_empty() {
                let ensure_at = self.ensure_push_at(body);
                for (v, consumed_at) in partly {
                    report(Finding::EnsureMaybeConsumed { name: self.name_of(v), ensure_at, consumed_at });
                }
                for v in consumed {
                    now.insert(v, Gone::Settled);
                }
                continue;
            }
            if self.consumes_gone(&index, &blocks, &now) {
                continue;
            }
            // Its flag is set along some paths here, yet what it consumes is
            // held along all of them: where the flag is set, the variable was
            // written again after the consume. The cleanup doesn't run there,
            // so it pays the new value only along the other paths (C7).
            let flag_maybe =
                self.ensure_flag(index[&body]).is_some_and(|f| matches!(now.get(&f), Some(Gone::MaybeSettled)));
            let refilled: Vec<LocalId> = if flag_maybe {
                consumed.iter().copied().filter(|v| !now.contains_key(v)).collect()
            } else {
                Vec::new()
            };
            let mut entry: HashMap<BlockId, State> = HashMap::from([(body, now.clone())]);
            let mut work = vec![body];
            let mut end: Option<State> = None;
            while let Some(b) = work.pop() {
                let Some(&bi) = index.get(&b) else { continue };
                let mut st = entry[&b].clone();
                let quiet: &mut dyn FnMut(Finding) = &mut |_| {};
                run_block(self, bi, &mut st, &mut { quiet });
                // Here the body's consumes are known held, so its question
                // whether they were already consumed answers no.
                let next = match self.asks_consumed(bi) {
                    Some((_, held)) => vec![held],
                    None => cfg::successors(&self.func.blocks[bi].terminator),
                };
                if next.is_empty() {
                    match &mut end {
                        Some(e) => {
                            self.join(e, &st);
                        }
                        None => end = Some(st.clone()),
                    }
                }
                for n in next {
                    // The body's own tests count as they do anywhere else:
                    // `if o? as h { drop(h) }` settles `o` on its `none`
                    // side (#2560).
                    let mut out = st.clone();
                    if let Some(v) = self.proves_empty(bi, n) {
                        self.settle(v, &mut out);
                    }
                    let changed = match entry.get_mut(&n) {
                        Some(e) => self.join(e, &out),
                        None => {
                            entry.insert(n, out);
                            true
                        }
                    };
                    if changed && !work.contains(&n) {
                        work.push(n);
                    }
                }
            }
            if let Some(e) = end {
                now = e;
            }
            for v in refilled {
                if owes(now.get(&v).copied()) == Owes::No {
                    now.insert(v, Gone::MaybeSettled);
                }
            }
        }
        now
    }

    /// A block ending in `if rask_resource_is_consumed(flag)`, the question
    /// an `ensure` body asks before it runs: the side taken when the value
    /// was already consumed, and the side that runs the body.
    fn asks_consumed(&self, bi: usize) -> Option<(BlockId, BlockId)> {
        let block = &self.func.blocks[bi];
        let MirTerminatorKind::Branch { cond: MirOperand::Local(c), then_block, else_block } = &block.terminator.kind else {
            return None;
        };
        block
            .statements
            .iter()
            .any(|s| {
                matches!(&s.kind, MirStmtKind::Call { dst: Some(d), func, .. }
                    if d == c && func.is_native(crate::RESOURCE_IS_CONSUMED))
            })
            .then_some((*then_block, *else_block))
    }

    /// Whether block `bi` asks `rask_resource_is_consumed(flag)` of a flag
    /// set along every path here. The runtime then skips the body, so a
    /// value written into the variable after the consume is owed like any
    /// fresh one: `ensure c.close(); eat(c); c = Conn(2)` leaks `Conn(2)`
    /// unless something consumes it (ctrl.ensure/C7, #2802).
    fn ensure_flag_set(&self, bi: usize, state: &State) -> bool {
        self.ensure_flag(bi).is_some_and(|f| matches!(state.get(&f), Some(Gone::Settled)))
    }

    /// Whether block `bi` asks `rask_resource_is_consumed(flag)` of a flag
    /// set along some paths here and not along others.
    fn ensure_flag_partly_set(&self, bi: usize, state: &State) -> bool {
        self.ensure_flag(bi).is_some_and(|f| matches!(state.get(&f), Some(Gone::MaybeSettled)))
    }

    /// The flag block `bi` asks `rask_resource_is_consumed` of.
    fn ensure_flag(&self, bi: usize) -> Option<LocalId> {
        let block = &self.func.blocks[bi];
        let MirTerminatorKind::Branch { cond: MirOperand::Local(c), .. } = &block.terminator.kind else {
            return None;
        };
        block.statements.iter().find_map(|s| match &s.kind {
            MirStmtKind::Call { dst: Some(d), func, args } if d == c && func.is_native(crate::RESOURCE_IS_CONSUMED) => {
                args.first().and_then(uses::operand_local)
            }
            _ => None,
        })
    }

    /// Where the `ensure` whose body starts at `body` was written.
    fn ensure_push_at(&self, body: BlockId) -> Span {
        self.func
            .blocks
            .iter()
            .flat_map(|b| &b.statements)
            .find(|s| matches!(s.kind, MirStmtKind::EnsurePush { cleanup_block } if cleanup_block == body))
            .map_or(Span::new(0, 0), |s| s.span)
    }

    /// The variables one statement hands on whole, then those it hands on
    /// a part of: `p` for `eat(p)`, and `p` for `p.a.close()`.
    fn hands_on(&self, kind: &MirStmtKind) -> (Vec<LocalId>, Vec<LocalId>) {
        let whole = self.moves(kind);
        let root = |a: &MirOperand| uses::operand_local(a).and_then(|l| self.path_of.get(&l)).map(|p| p.0);
        let part = match kind {
            MirStmtKind::Call { func, args, .. } => {
                args.iter().enumerate().filter(|(i, a)| self.gives(func, *i, a)).filter_map(|(_, a)| root(a)).collect()
            }
            MirStmtKind::ClosureCall { args, modes, .. } => {
                args.iter().zip(modes).filter(|(a, m)| self.gives_to_closure(**m, a)).filter_map(|(a, _)| root(a)).collect()
            }
            _ => Vec::new(),
        };
        (whole, part)
    }

    fn hands_on_any_of(&self, kind: &MirStmtKind) -> Vec<LocalId> {
        let (mut whole, part) = self.hands_on(kind);
        whole.extend(part);
        whole
    }

    /// Whether anything the `blocks` hand on is already gone, which cancels
    /// the cleanup they make up. A part counts as gone only once its whole
    /// variable went: `ensure p.a.close()` stands down after `eat_pair(p)`
    /// (#2189) and still runs after `eat(p.b)`, which leaves `p` settled.
    ///
    /// A name the body binds itself (`h` in `if o? as h { drop(h) }`) was
    /// never there to give away before it ran; the variable whose payload it
    /// binds is what the body consumes (#2560).
    fn consumes_gone(&self, index: &HashMap<BlockId, usize>, blocks: &std::collections::HashSet<BlockId>, state: &State) -> bool {
        let stmts = || blocks.iter().filter_map(|b| index.get(b)).flat_map(|&bi| self.func.blocks[bi].statements.iter());
        let bound: std::collections::HashSet<LocalId> = stmts().filter_map(uses::stmt_def).collect();
        stmts().any(|s| {
            let (whole, part) = self.hands_on(&s.kind);
            whole
                .iter()
                .chain(self.binds_payload(&s.kind).iter())
                .any(|v| !bound.contains(v) && state.get(v).is_some_and(|g| *g != Gone::Empty))
                || part.iter().any(|v| matches!(state.get(v), Some(Gone::Moved(_) | Gone::Maybe(_) | Gone::MaybePaid(_))))
        })
    }

    /// The linear variable whose variant payload `kind` binds to a name,
    /// as a match arm or `if o? as h` does: what it owed is the name's now.
    fn binds_payload(&self, kind: &MirStmtKind) -> Option<LocalId> {
        match kind {
            MirStmtKind::Assign { dst, rvalue: MirRValue::Field { base, .. } }
                if self.keeps(*dst) && self.can_hold_linear(*dst) && self.is_variant_value(base) =>
            {
                uses::operand_local(base).and_then(|b| self.linear(b))
            }
            _ => None,
        }
    }

    /// Whether the edge from block `bi` to `to` is never taken because of
    /// what an `ensure` body consumes. Into the body: what it consumes was
    /// already given away, which cancels it (`ctrl.ensure/C6`). Consumed on
    /// only some paths is `C4`'s error, not a read after a move, so that edge
    /// isn't followed either. Past the body: what it consumes is all still
    /// held, so the runtime flag can only say "not consumed yet".
    ///
    /// A body is entered two ways. An early exit's `cleanup_return` jumps to
    /// it, and the body ends in `unreachable`. The end of the scope runs a
    /// copy of it in line, behind `if rask_resource_is_consumed(flag)` when
    /// lowering gave the ensure a flag: the body is what the `else` side
    /// reaches and the `then` side doesn't.
    ///
    /// Without the second rule, `continue` past `ensure client.detach()` in
    /// a loop whose other path joins `client` followed the "already
    /// consumed" side too, where nothing detaches, and reported `client`
    /// still owed when the next round's `let client` wrote over it.
    fn never_taken(&self, index: &HashMap<BlockId, usize>, bi: usize, to: BlockId, state: &State) -> bool {
        let block = &self.func.blocks[bi];
        match &block.terminator.kind {
            MirTerminatorKind::CleanupReturn { .. } => {
                index.get(&to).is_some_and(|&ti| self.ensure_flag_set(ti, state))
                    || self.consumes_gone(index, &self.reach(index, to), state)
            }
            MirTerminatorKind::Branch { .. } => {
                let Some((then_block, else_block)) = self.asks_consumed(bi) else { return false };
                if self.ensure_flag_set(bi, state) {
                    return to == else_block;
                }
                let here = Some(block.id);
                let skip = self.reach_short_of(index, then_block, here);
                let body: std::collections::HashSet<BlockId> =
                    self.reach_short_of(index, else_block, here).into_iter().filter(|b| !skip.contains(b)).collect();
                if to == else_block {
                    self.consumes_gone(index, &body, state)
                } else if to == then_block {
                    // With the flag set along some paths, what the body
                    // consumes is held there only because it was written
                    // again after the consume: the body is skipped and the
                    // new value is still owed (C7).
                    self.consumes_any(index, &body)
                        && !self.consumes_gone(index, &body, state)
                        && !self.ensure_flag_partly_set(bi, state)
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    /// The edge from block `bi` to `to` follows a test of a linear
    /// variable's variant: the variable it tested, when every variant the
    /// edge allows carries nothing owed (`none`, a payload-free variant).
    /// Reading the tag settles nothing by itself; `o == none` with no branch
    /// leaves `o` owed (#2244).
    fn proves_empty(&self, bi: usize, to: BlockId) -> Option<LocalId> {
        let block = &self.func.blocks[bi];
        // The tag read and the variants it chooses between: the variable's
        // own, or those of the variable's only payload (`part_variants`).
        // Usually read in this block; a guarded arm whose guard failed
        // switches again on the tag read before the guard (#2711), so a tag
        // read anywhere counts when the function reads it only once.
        let tag_of = |t: LocalId| -> Option<(LocalId, &Vec<(u64, bool)>)> {
            let read = |s: &crate::MirStmt| match &s.kind {
                MirStmtKind::Assign { dst, rvalue: MirRValue::EnumTag { value: MirOperand::Local(l) } } if *dst == t => {
                    Some(*l)
                }
                _ => None,
            };
            let l = block.statements.iter().rev().find_map(read).or_else(|| {
                let mut reads = self.func.blocks.iter().flat_map(|b| b.statements.iter()).filter(|s| {
                    matches!(&s.kind, MirStmtKind::Assign { dst, .. } if *dst == t)
                });
                let only = reads.next()?;
                reads.next().is_none().then_some(only).and_then(read)
            })?;
            // A part with no variants of its own (`s.c` of a struct owed
            // field by field) has none to read here: `proves_part_empty`
            // looks the field up instead.
            const NONE: &Vec<(u64, bool)> = &Vec::new();
            match self.linear(l) {
                Some(v) => Some((v, &self.func.linear_locals.get(&v)?.variants)),
                None => Some((*self.part_of.get(&l)?, self.func.part_variants.get(&l).unwrap_or(NONE))),
            }
        };
        // The tags the edge allows, as (tested variable, allowed?).
        let (v, allowed): ((LocalId, &Vec<(u64, bool)>), Box<dyn Fn(u64) -> bool>) = match &block.terminator.kind {
            MirTerminatorKind::Switch { value: MirOperand::Local(t), cases, default } => {
                let v = tag_of(*t)?;
                let listed: Vec<u64> = cases.iter().map(|(k, _)| *k).collect();
                let here: Vec<u64> = cases.iter().filter(|(_, b)| *b == to).map(|(k, _)| *k).collect();
                let through_default = *default == to;
                (v, Box::new(move |k| here.contains(&k) || (through_default && !listed.contains(&k))))
            }
            MirTerminatorKind::Branch { cond: MirOperand::Local(c), then_block, else_block } if then_block != else_block => {
                // `r != none` reaches the branch as `!(tag == 1)`, sometimes
                // through a copy: walk back to the comparison, flipping on `!`.
                let assigned = |x: LocalId| {
                    block.statements.iter().rev().find_map(|s| match &s.kind {
                        MirStmtKind::Assign { dst, rvalue } if *dst == x => Some(rvalue),
                        _ => None,
                    })
                };
                let mut cond = *c;
                let mut flipped = false;
                let (t, k, eq) = loop {
                    match assigned(cond)? {
                        MirRValue::Use(MirOperand::Local(x)) => cond = *x,
                        MirRValue::UnaryOp { op: crate::operand::UnaryOp::Not, operand: MirOperand::Local(x) } => {
                            cond = *x;
                            flipped = !flipped;
                        }
                        MirRValue::BinaryOp { op: op @ (BinOp::Eq | BinOp::Ne), left, right } => {
                            break match (left, right) {
                                (MirOperand::Local(t), MirOperand::Constant(MirConst::Int(k)))
                                | (MirOperand::Constant(MirConst::Int(k)), MirOperand::Local(t)) => {
                                    (*t, *k as u64, matches!(op, BinOp::Eq) != flipped)
                                }
                                _ => return None,
                            };
                        }
                        _ => return None,
                    }
                };
                let v = tag_of(t)?;
                let is_k = (to == *then_block) == eq;
                (v, Box::new(move |tag| (tag == k) == is_k))
            }
            _ => return None,
        };
        let (v, variants) = v;
        if variants.is_empty() {
            return self.proves_part_empty(bi, to);
        }
        let mut reach = variants.iter().filter(|(tag, _)| allowed(*tag)).peekable();
        reach.peek()?;
        reach.all(|(_, owes)| !owes).then_some(v)
    }

    /// The edge tests a part a variable owes on its own, `s.c` of a
    /// `Spot { n: i64, c: Conn? }`, and allows only a tag under which the
    /// part holds nothing. Settles the variable, the way giving the part
    /// away does; `debts::unpaid` keeps the account part by part.
    fn proves_part_empty(&self, bi: usize, to: BlockId) -> Option<LocalId> {
        let block = &self.func.blocks[bi];
        let def_of = |x: LocalId| {
            block.statements.iter().rev().find_map(|s| match &s.kind {
                MirStmtKind::Assign { dst, .. } if *dst == x => Some(&s.kind),
                _ => None,
            })
        };
        let (t, k) = tags::edge_tag(self.func, &def_of, &block.terminator.kind, to)?;
        let (v, path) = self.path_of.get(&tags::tagged(&def_of, t)?)?;
        self.func
            .field_debts
            .iter()
            .any(|d| d.owner == *v && d.path == *path && d.empty_tags.contains(&k))
            .then_some(*v)
    }

    /// Whether the `blocks` hand on any variable at all.
    fn consumes_any(&self, index: &HashMap<BlockId, usize>, blocks: &std::collections::HashSet<BlockId>) -> bool {
        blocks.iter().filter_map(|b| index.get(b)).any(|&bi| {
            self.func.blocks[bi].statements.iter().any(|s| !self.hands_on_any_of(&s.kind).is_empty())
        })
    }
}

/// Why an `ensure` still needs a variable given away while it's owed.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EnsureNeeds {
    /// The cleanup reads or writes it.
    Reads,
    /// It is part of this variable, which the cleanup consumes.
    PartOf(String),
    /// The cleanup also consumes this other variable, which cancelling
    /// would leave alone.
    AlsoCleans(String),
    /// Another cleanup consumes it too. That one runs first and gives it
    /// away, so this one would find it gone.
    CleanedTwice,
}

/// Variables given away while an `ensure` that needs them is owed. Giving
/// away what the cleanup consumes cancels it (ctrl.ensure/C6); anything
/// else it reads has to be there when it runs, and cancelling a cleanup
/// that consumes two things would leave the other one unclosed.
///
/// An ensure is owed from its `ensure_push` to the `ensure_hook_pop` that
/// opens its body, inline at the scope's end or behind a `cleanup_return`.
fn ensure_needs(frame: &Frame, index: &HashMap<BlockId, usize>) -> Vec<Finding> {
    let func = frame.func;
    let opens_body = |b: BlockId| {
        index.get(&b).is_some_and(|&bi| {
            matches!(func.blocks[bi].statements.first().map(|s| &s.kind), Some(MirStmtKind::EnsureHookPop { .. }))
        })
    };
    let var = |l: LocalId| frame.variable(l).or_else(|| frame.linear(l));
    let path_of = &frame.path_of;
    let place = |l: LocalId| path_of.get(&l).cloned().or_else(|| var(l).map(|v| (v, Vec::new())));
    // What a statement gives away.
    // Parts whose value moves: linear field reads lowering marked, names a
    // pattern bound out of a variable whose type isn't Copy (`Slot.Has(c)`),
    // and plain copies of either on the way to where they go.
    let mut moving_parts: std::collections::BTreeSet<LocalId> = func.moving_parts.keys().copied().collect();
    moving_parts.extend(
        path_of.keys().filter(|l| func.moving_locals.contains_key(l) || func.linear_locals.contains_key(l)).copied(),
    );
    loop {
        let mut grew = false;
        for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
            if let MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(b)) } = &stmt.kind {
                if moving_parts.contains(b) && !frame.keeps(*dst) {
                    grew |= moving_parts.insert(*dst);
                }
            }
        }
        if !grew {
            break;
        }
    }
    let given = |stmt: &crate::MirStmt| -> Vec<Place> {
        // A part handed on (`eat(p.a)`, `let x = p.a`, `Wrap(c: p.a)`) is
        // that part, not the whole it was read out of. A Copy field's value
        // hands nothing on.
        let parts: Vec<Place> = frame
            .handed_on(&stmt.kind)
            .into_iter()
            .filter_map(uses::operand_local)
            .filter(|l| moving_parts.contains(l))
            .filter_map(|l| path_of.get(&l).cloned())
            .collect();
        let mut out: Vec<Place> = frame
            .moves(&stmt.kind)
            .into_iter()
            .filter(|v| !parts.iter().any(|p| p.0 == *v))
            .map(|v| (v, Vec::new()))
            .collect();
        out.extend(parts);
        out.dedup();
        out
    };
    struct Ensure {
        at: Span,
        used: std::collections::BTreeSet<Place>,
        consumed: std::collections::BTreeSet<Place>,
    }
    let mut ensures: Vec<Ensure> = Vec::new();
    let mut id_of: HashMap<(usize, usize), usize> = HashMap::new();
    // The ensure whose body each cleanup block is part of.
    let mut body_of: HashMap<usize, usize> = HashMap::new();
    for (bi, b) in func.blocks.iter().enumerate() {
        for (si, stmt) in b.statements.iter().enumerate() {
            let MirStmtKind::EnsurePush { cleanup_block } = &stmt.kind else { continue };
            // The body, not the outer bodies a `cleanup_return` chains on to.
            let mut body = std::collections::HashSet::from([*cleanup_block]);
            let mut stack = vec![*cleanup_block];
            while let Some(c) = stack.pop() {
                let Some(&ci) = index.get(&c) else { continue };
                for s in cfg::successors(&func.blocks[ci].terminator) {
                    if !opens_body(s) && body.insert(s) {
                        stack.push(s);
                    }
                }
            }
            let mut e = Ensure { at: stmt.span, used: Default::default(), consumed: Default::default() };
            for c in body.iter().filter_map(|c| index.get(c)) {
                body_of.insert(*c, ensures.len());
                let block = &func.blocks[*c];
                for s in &block.statements {
                    e.consumed.extend(given(s));
                    // Reading a part out names the part, which its later
                    // uses stand for; it doesn't read the whole. The hook
                    // pop's `kept` only says what the cleanup may touch.
                    if matches!(&s.kind, MirStmtKind::Assign { dst, .. } if path_of.contains_key(dst))
                        || matches!(s.kind, MirStmtKind::EnsureHookPop { .. })
                    {
                        continue;
                    }
                    e.used.extend(uses::stmt_uses(s).into_iter().chain(uses::stmt_def(s)).filter_map(place));
                }
                e.used.extend(uses::terminator_uses(&block.terminator).into_iter().filter_map(place));
            }
            id_of.insert((bi, si), ensures.len());
            ensures.push(e);
        }
    }
    if ensures.is_empty() {
        return Vec::new();
    }
    // Variables a cleanup body declares itself: `ensure { let x = c; x.close() }`
    // consumes `x`, but `x` is the body's own, so giving `c` away leaves
    // nothing else uncleaned. Every definition is inside a body or one of its
    // inlined copies.
    let in_body = |bi: usize| {
        body_of.contains_key(&bi)
            || func.cleanup_copies.get(&func.blocks[bi].id).and_then(|orig| index.get(orig)).is_some_and(|oi| body_of.contains_key(oi))
    };
    let mut inside = std::collections::HashSet::new();
    let mut outside = std::collections::HashSet::new();
    for (bi, b) in func.blocks.iter().enumerate() {
        for s in &b.statements {
            let Some(d) = uses::stmt_def(s) else { continue };
            let set = if in_body(bi) { &mut inside } else { &mut outside };
            set.insert(d);
            set.extend(var(d));
        }
    }
    let own = |l: LocalId| inside.contains(&l) && !outside.contains(&l) && !func.params.iter().any(|p| p.id == l);
    let name = |l: LocalId| func.locals.get(l).and_then(|x| x.name.clone()).unwrap_or_default();
    let within = |outer: &[u32], inner: &[u32]| inner.starts_with(outer);
    let overlap = |a: &Place, b: &Place| a.0 == b.0 && (within(&a.1, &b.1) || within(&b.1, &a.1));
    // A part as written, for messages: `p.a`, not `p`, or the name a
    // pattern bound for it: `c` of `Slot.Has(c)`.
    let mut shown: HashMap<&Place, String> =
        func.moving_parts.iter().filter_map(|(l, text)| path_of.get(l).map(|p| (p, text.clone()))).collect();
    for l in &moving_parts {
        if let (Some(p), Some(n)) = (path_of.get(l), func.locals.get(*l).and_then(|x| x.name.clone())) {
            shown.entry(p).or_insert(n);
        }
    }
    let place_name = |g: &Place| shown.get(g).cloned().unwrap_or_else(|| name(g.0));
    let judge = |e: &Ensure, g: &Place| -> Option<EnsureNeeds> {
        // Part of something the cleanup consumes whole.
        if e.consumed.iter().any(|c| c.0 == g.0 && within(&c.1, &g.1) && c.1 != g.1) {
            return Some(EnsureNeeds::PartOf(name(g.0)));
        }
        // What the cleanup consumes: giving it away cancels the cleanup,
        // unless that would leave something else it consumes alone.
        if e.consumed.iter().any(|c| c.0 == g.0 && within(&g.1, &c.1)) {
            return e.consumed.iter().find(|o| !overlap(o, g) && !own(o.0)).map(|o| EnsureNeeds::AlsoCleans(name(o.0)));
        }
        e.used.iter().any(|u| overlap(u, g)).then_some(EnsureNeeds::Reads)
    };
    // Giving `g` away cancels `e`: it is what the cleanup consumes, or holds it.
    let cancels = |e: &Ensure, g: &Place| e.consumed.iter().any(|c| c.0 == g.0 && within(&g.1, &c.1));
    // The ensures registered when each one was: by the time its body runs,
    // it and every later one have run, and these are what's left (LIFO).
    let earlier: std::cell::RefCell<HashMap<usize, std::collections::BTreeSet<usize>>> = Default::default();
    let run = |bi: usize, state: &mut std::collections::BTreeSet<usize>, report: &mut dyn FnMut(usize, &Place, EnsureNeeds, Span)| {
        let block = &func.blocks[bi];
        // A cleanup's body at the function's exits; entering it leaves only
        // the ensures registered before it owed.
        let template = body_of.get(&bi);
        // The ensure whose body this block is, as a template or a copy.
        let owner = template.copied().or_else(|| {
            func.cleanup_copies.get(&block.id).and_then(|orig| index.get(orig)).and_then(|oi| body_of.get(oi)).copied()
        });
        let in_cleanup = owner.is_some();
        if let Some(e) = template {
            let earlier = earlier.borrow();
            state.retain(|x| earlier.get(e).is_some_and(|b| b.contains(x)));
        }
        for (si, stmt) in block.statements.iter().enumerate() {
            match &stmt.kind {
                MirStmtKind::EnsurePush { .. } => {
                    let e = id_of[&(bi, si)];
                    earlier.borrow_mut().entry(e).or_default().extend(state.iter().copied());
                    state.insert(e);
                    continue;
                }
                // The pop opens a cleanup body: its ensure is running, so no
                // longer owed. A template body already left it behind on
                // entry; a copy inlined at a block's or loop body's end
                // leaves it here. Not "the last one owed": that one may
                // have been cancelled already, leaving an outer ensure last.
                MirStmtKind::EnsureHookPop { .. } => {
                    if let Some(e) = owner {
                        state.remove(&e);
                    }
                    continue;
                }
                _ => {}
            }
            let mut cancelled = Vec::new();
            for g in given(stmt) {
                for &e in state.iter() {
                    // Giving away what an owed ensure consumes cancels it,
                    // but not from inside another cleanup: that is the
                    // same value cleaned up twice.
                    let n = judge(&ensures[e], &g).or_else(|| {
                        (in_cleanup && ensures[e].consumed.iter().any(|c| overlap(c, &g)))
                            .then_some(EnsureNeeds::CleanedTwice)
                    });
                    match n {
                        Some(n) => report(e, &g, n, stmt.span),
                        None if cancels(&ensures[e], &g) => cancelled.push(e),
                        None => {}
                    }
                }
            }
            for e in cancelled {
                state.remove(&e);
            }
        }
        if let MirTerminatorKind::Return { value: Some(op) } | MirTerminatorKind::CleanupReturn { value: Some(op), .. } =
            &block.terminator.kind
        {
            let g = uses::operand_local(op)
                .filter(|l| moving_parts.contains(l))
                .and_then(|l| path_of.get(&l).cloned())
                .or_else(|| frame.op_variable(op).map(|v| (v, Vec::new())));
            if let Some(g) = g {
                for &e in state.iter() {
                    if let Some(n) = judge(&ensures[e], &g) {
                        report(e, &g, n, block.terminator.span);
                    }
                }
            }
        }
    };
    let mut entry: Vec<Option<std::collections::BTreeSet<usize>>> = vec![None; func.blocks.len()];
    entry[index[&func.entry_block]] = Some(Default::default());
    let mut work = vec![func.entry_block];
    while let Some(b) = work.pop() {
        let bi = index[&b];
        let mut state = entry[bi].clone().unwrap_or_default();
        run(bi, &mut state, &mut |_, _, _, _| {});
        for s in cfg::successors(&func.blocks[bi].terminator) {
            let Some(&si) = index.get(&s) else { continue };
            let changed = match &mut entry[si] {
                Some(e) => {
                    let before = e.len();
                    e.extend(state.iter().copied());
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
    let mut found = Vec::new();
    for (bi, e) in entry.iter().enumerate() {
        let Some(e) = e else { continue };
        let mut state = e.clone();
        run(bi, &mut state, &mut |e, v, needs, at| {
            let f = Finding::EnsureNeedsMoved { name: place_name(v), needs, ensure_at: ensures[e].at, at };
            if !found.contains(&f) {
                found.push(f);
            }
        });
    }
    found
}

/// What the check finds wrong in one function.
pub fn check(func: &MirFunction, modes: &Modes, target: rask_ast::Target) -> Vec<Finding> {
    let name = |l: LocalId| func.locals.get(l).and_then(|x| x.name.clone()).unwrap_or_default();
    let carried: Vec<Finding> = func
        .borrowed_captures
        .iter()
        .filter(|c| c.carried)
        .filter_map(|c| {
            let (name, ty, at) = (name(c.local), c.ty.clone(), c.closure_at);
            if c.linear {
                Some(Finding::CarriesLinear { name, ty, at })
            } else if !c.cloneable {
                Some(Finding::CarriesUncloneable { name, ty, at })
            } else {
                None
            }
        })
        .collect();
    let mut found: Vec<Finding> = check_moves(func, modes, target)
        .into_iter()
        .map(|f| match f {
            Finding::UseAfterMove(u) if !u.maybe && func.frees.iter().any(|(at, _)| *at == u.moved) => {
                let by = func.frees.iter().find(|(at, _)| *at == u.moved).map(|(_, by)| *by).unwrap_or(crate::FreedBy::Discard);
                Finding::UseAfterFree { name: u.name, used: u.used, freed: u.moved, by }
            }
            f => f,
        })
        .collect();
    found.extend(carried);
    // A lent root's part given away is reported once, as the part of the
    // root (`s.c!` with `s` lent): the unwrapped value is a part too, and
    // the move check would otherwise report it a second time.
    let parts = lent_parts(func, modes);
    found.retain(|f| {
        !matches!(f, Finding::GaveAwayBorrowed { owner: Lender::Part { .. }, at, .. }
            if parts.iter().any(|p| matches!(p, Finding::GaveAwayPart { at: pa, .. } if pa == at)))
    });
    found.extend(parts);
    found.extend(owned_field_drops(func));
    found.extend(func.dropped_parts.iter().cloned().map(Finding::DroppedPart));
    found.extend(func.mixed_joins.iter().cloned().map(Finding::MixedJoin));
    found.extend(func.chain_bindings.iter().map(|b| Finding::BoundMidChain {
        name: name(b.local),
        ty: b.ty.clone(),
        at: b.at,
        next_test: b.next_test,
    }));
    found
}

/// `drop` given a block read straight out of a field (`drop(h.inner)`):
/// the aggregate around it still releases it. A field moved into a
/// variable first (`let p = h.inner`) is the variable's to drop.
fn owned_field_drops(func: &MirFunction) -> Vec<Finding> {
    if func.hand_drops.is_empty() {
        return Vec::new();
    }
    let named = |l: LocalId| func.locals.get(l).and_then(|x| x.name.clone());
    let def = |l: LocalId| {
        func.blocks.iter().flat_map(|b| &b.statements).find_map(|s| match &s.kind {
            MirStmtKind::Assign { dst, rvalue } if *dst == l => Some(rvalue),
            _ => None,
        })
    };
    // The variable a temporary's value was read out of, and whether a
    // field projection was on the way. A name bound to a field (`let x =
    // p.a`) is that field still in `p`, so `drop(x)` is `drop(p.a)`: the
    // walk reports the field it names.
    // A join of fields (`if k == 1 { p.a } else { p.b }`) is a field on
    // every path; the first arm's is the one named.
    fn field_view<'f>(func: &'f MirFunction, l: LocalId, seen: &mut Vec<LocalId>) -> Option<&'f crate::View> {
        if let Some(v) = func.views.get(&l).filter(|v| v.kind == crate::ViewKind::Field) {
            return Some(v);
        }
        if !func.held_joins.contains(&l) || seen.contains(&l) {
            return None;
        }
        seen.push(l);
        func.blocks.iter().flat_map(|b| &b.statements).find_map(|s| match &s.kind {
            MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(v)) } if *dst == l => {
                field_view(func, *v, seen)
            }
            _ => None,
        })
    }
    let source = |mut l: LocalId| -> Option<(String, bool, Option<String>)> {
        let mut projected = false;
        loop {
            if let Some(v) = field_view(func, l, &mut Vec::new()) {
                return Some((v.root.clone(), true, Some(v.path.clone())));
            }
            if let Some(n) = named(l) {
                // Bound in place (a taken-over temporary) or copied from one.
                if let Some(MirRValue::Use(MirOperand::Local(t))) = def(l) {
                    if let Some(v) = field_view(func, *t, &mut Vec::new()) {
                        return Some((v.root.clone(), true, Some(v.path.clone())));
                    }
                }
                return Some((n, projected, None));
            }
            match def(l)? {
                MirRValue::Use(MirOperand::Local(x)) => l = *x,
                MirRValue::Field { base: MirOperand::Local(b), .. } => {
                    projected = true;
                    l = *b;
                }
                _ => return None,
            }
        }
    };
    func.hand_drops
        .iter()
        .filter_map(|d| {
            let (root, true, field) = source(d.block)? else { return None };
            Some(Finding::DropOfOwnedField {
                path: field.or_else(|| d.path.clone()).unwrap_or_else(|| root.clone()),
                root,
                ty: d.ty.clone(),
                at: d.at,
            })
        })
        .collect()
}

/// What the move check knows of one function: which temporaries stand for
/// which variables, and which assignments hand a value on.
fn move_frame<'a>(func: &'a MirFunction, modes: &'a Modes) -> Frame<'a> {
    // How often each local is assigned. A temporary assigned once holds
    // the value it was given; one assigned on each branch of an `if` or
    // `match` is where the branches leave the expression's value, so what
    // goes into it is handed on.
    //
    // A cleanup body copied to a block's end (`MirFunction::cleanup_copies`)
    // is the same assignment as its original, not a second one: counting it
    // twice made `p.b` read into a temporary for `p.b.peek()` look like a
    // branch's result, so the read moved it (#2180).
    let mut defs: HashMap<LocalId, usize> = HashMap::new();
    let mut counted: std::collections::HashSet<(BlockId, usize)> = std::collections::HashSet::new();
    for b in &func.blocks {
        let orig = func.cleanup_copies.get(&b.id).copied().unwrap_or(b.id);
        for (i, stmt) in b.statements.iter().enumerate() {
            if let Some(d) = uses::stmt_def(stmt) {
                if counted.insert((orig, i)) {
                    *defs.entry(d).or_default() += 1;
                }
            }
        }
    }
    // A branching expression's result local, and an inlined closure's, is
    // where a value leaves its branch or body: what goes in is handed on,
    // even when only one branch reaches it (`if c { mk(1) } else { return }`).
    let joins: std::collections::HashSet<LocalId> = defs
        .iter()
        .filter(|(_, n)| **n > 1)
        .map(|(l, _)| *l)
        .chain(func.branch_results.iter().copied())
        .chain(func.inlined_params.iter().map(|q| q.result))
        .collect();
    let mut root = HashMap::new();
    let mut addresses = std::collections::HashSet::new();
    let named = |l: LocalId| {
        func.locals.get(l).is_some_and(|x| x.name.is_some()) || joins.contains(&l) || func.taking_temps.contains(&l)
    };
    loop {
        let mut grew = false;
        for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
            let MirStmtKind::Assign { dst, rvalue } = &stmt.kind else { continue };
            // A copy is its own value, not another name for its source:
            // `let c = *hb` on a `Heap<i64?>` reads the box and leaves it.
            if named(*dst) || root.contains_key(dst) || func.copies_in.contains(dst) {
                continue;
            }
            let (src, by_address) = match rvalue {
                MirRValue::Use(MirOperand::Local(s)) => (*s, addresses.contains(s)),
                MirRValue::Ref(s) => (*s, true),
                _ => continue,
            };
            let r = root.get(&src).copied().unwrap_or(src);
            if func.moving_locals.contains_key(&r) {
                root.insert(*dst, r);
                if by_address {
                    addresses.insert(*dst);
                }
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    let mut frame = Frame {
        func,
        modes,
        root,
        addresses,
        joins,
        slot_of: HashMap::new(),
        part_of: HashMap::new(),
        part_at: HashMap::new(),
        path_of: HashMap::new(),
        returned: Default::default(),
        rebound: HashMap::new(),
        body_gives: HashMap::new(),
        captures: func
            .blocks
            .iter()
            .flat_map(|b| &b.statements)
            .filter_map(|s| match &s.kind {
                MirStmtKind::LoadCapture { dst, .. } => Some(*dst),
                _ => None,
            })
            .collect(),
        flag_of: HashMap::new(),
        owed_whole: std::collections::HashSet::new(),
    };
    for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
        let MirStmtKind::ClosureCreate { dst, func: body, captures, .. } = &stmt.kind else { continue };
        let Some(gives) = modes.seq_gives.get(body) else { continue };
        let vars = |g: &[(u32, Gone)]| -> Vec<(LocalId, Gone)> {
            g.iter()
                .filter_map(|(off, gone)| captures.iter().find(|c| c.offset == *off).map(|c| (c.local_id, *gone)))
                .collect()
        };
        let exits = Exits {
            done: vars(&gives.done),
            returns: vars(&gives.returns),
            outer: gives.outer.iter().map(|(k, g)| (*k, vars(g))).collect(),
        };
        if exits != Exits::default() {
            frame.body_gives.insert(*dst, (exits, modes.seq_flag(*body, captures)));
        }
    }
    let mut_joins: std::collections::HashSet<LocalId> = func.mut_joins.iter().map(|(l, ..)| *l).collect();
    loop {
        let mut grew = false;
        for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
            let MirStmtKind::Assign { dst, rvalue: MirRValue::Use(op) } = &stmt.kind else { continue };
            // `mut x = match p { Full(items) => items … }`: a writable name
            // for the part would let the caller's value change under it.
            // A sequence loop's body writing a part into a capture (`r = v`)
            // hands it to the enclosing frame's variable, which outlives
            // the match: that is giving it away, not a new name for it.
            let enclosing = func.seq_body.is_some() && frame.captures.contains(dst);
            if !frame.keeps(*dst) || frame.rebound.contains_key(dst) || mut_joins.contains(dst) || enclosing {
                continue;
            }
            if let Some(part) = frame.lent_part(op) {
                frame.rebound.insert(*dst, part);
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    // `let es = match v { T(es) => es, … }; return es`: once the value has
    // a name, the `let` is where it changes hands, not the return.
    let has_name = |l: &LocalId| func.locals.get(*l).is_some_and(|x| x.name.is_some());
    // An inlined closure's result local is where its `return` goes.
    frame.returned.extend(func.inlined_params.iter().map(|q| q.result));
    for b in &func.blocks {
        if let MirTerminatorKind::Return { value: Some(MirOperand::Local(l)) } = &b.terminator.kind {
            if !has_name(l) {
                frame.returned.insert(*l);
            }
        }
    }
    // A `match` value never named is the part only while nothing hands it
    // on: `return match p { Full(items) => items … }` and `eat(match p { … })`
    // give `p`'s part away where the arm copies it in, as they did before
    // rebinding (the views check only follows names the program wrote).
    let mut given: std::collections::HashSet<LocalId> = func
        .blocks
        .iter()
        .flat_map(|b| b.statements.iter())
        .flat_map(|s| frame.handed_on(&s.kind))
        .filter_map(uses::operand_local)
        .chain(frame.returned.iter().copied())
        .collect();
    // `eat(if c { match p { Full(items) => items … } } else { … })`: the
    // inner value is copied into the outer one, so handing that on hands
    // on both.
    loop {
        let mut grew = false;
        for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
            let MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(src)) } = &stmt.kind else {
                continue;
            };
            if given.contains(dst) && !has_name(dst) && frame.rebound.contains_key(src) && given.insert(*src) {
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    frame.rebound.retain(|l, _| has_name(l) || !given.contains(l));
    // A resource is one value with one consumer. A name holding the part on
    // one path and a fresh one on another (`let g = match s { Held(guard)
    // => guard  Free => make(7) }`) has neither: it isn't the part, and
    // handing the part into it is giving it away.
    loop {
        let mixed: Vec<LocalId> = frame
            .rebound
            .keys()
            .copied()
            .filter(|l| func.linear_locals.contains_key(l))
            .filter(|l| {
                func.blocks.iter().flat_map(|b| b.statements.iter()).any(|s| match &s.kind {
                    MirStmtKind::Assign { dst, rvalue } if dst == l => match rvalue {
                        MirRValue::Use(op) => frame.lent_part(op).is_none(),
                        _ => true,
                    },
                    k => uses::stmt_def(s).is_some_and(|d| d == *l) && !matches!(k, MirStmtKind::Assign { .. }),
                })
            })
            .collect();
        if mixed.is_empty() {
            break;
        }
        for l in mixed {
            frame.rebound.remove(&l);
        }
    }
    loop {
        let mut grew = false;
        for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
            let src = match &stmt.kind {
                MirStmtKind::Assign {
                    dst,
                    rvalue: MirRValue::Use(MirOperand::Local(s)) | MirRValue::WrapSome(MirOperand::Local(s)),
                } if frame.returned.contains(dst) => *s,
                MirStmtKind::Store { addr, value: MirOperand::Local(s), .. }
                    if frame.returns_payload(*addr) =>
                {
                    *s
                }
                _ => continue,
            };
            if (!frame.keeps(src) || frame.joins.contains(&src)) && !has_name(&src) {
                grew |= frame.returned.insert(src);
            }
        }
        if !grew {
            break;
        }
    }
    // A load through a by-pointer parameter (`t = p.0`) is that parameter's
    // value, and `a = p + 0` is its slot.
    for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
        let MirStmtKind::Assign { dst, rvalue } = &stmt.kind else { continue };
        match rvalue {
            MirRValue::Field { base: MirOperand::Local(p), byte_offset: Some(0), .. } if frame.by_pointer(*p) => {
                frame.root.insert(*dst, *p);
            }
            MirRValue::BinaryOp {
                op: BinOp::Add,
                left: MirOperand::Local(p),
                right: MirOperand::Constant(crate::MirConst::Int(0)),
            } if matches!(frame.declared(*p), Some((_, ParamMode::Mutate))) => {
                frame.slot_of.insert(*dst, *p);
            }
            _ => {}
        }
    }
    loop {
        let mut grew = false;
        for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
            // A temporary copy of a part (`_3 = _2` ahead of `return _3`) is
            // that part still; a named one settles where it's bound.
            let (dst, b) = match &stmt.kind {
                // What a box holds is read in place (mem.heap/HP3): naming
                // it (`let c = *hb`) leaves the box owing its `drop`. So does
                // reading through a temporary that is another name for the
                // box: `(*he)? as e` on a `Heap<Ev?>` reads the optional
                // through one, and `match e` then paid `he`'s drop (#2524).
                MirStmtKind::Assign { rvalue: MirRValue::Field { base: MirOperand::Local(b), .. }, .. }
                    if {
                        let r = frame.root.get(b).copied().unwrap_or(*b);
                        func.locals.get(r).is_some_and(|x| matches!(x.ty, MirType::Heap(_)))
                    } =>
                {
                    continue;
                }
                MirStmtKind::Assign { dst, rvalue: MirRValue::Field { base: MirOperand::Local(b), .. } } => (dst, b),
                MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(b)) }
                    if frame.part_of.contains_key(b) && !frame.keeps(*dst) =>
                {
                    (dst, b)
                }
                _ => continue,
            };
            if frame.part_of.contains_key(dst) {
                continue;
            }
            let whole = frame.part_of.get(b).copied().or_else(|| frame.linear(*b));
            if let Some(v) = whole.filter(|_| frame.can_hold_linear(*dst)) {
                frame.part_of.insert(*dst, v);
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }

    for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
        if let MirStmtKind::Assign {
            dst,
            rvalue: MirRValue::BinaryOp { op: crate::operand::BinOp::Add, left: MirOperand::Local(b), .. },
        } = &stmt.kind
        {
            if let Some(v) = frame.part_of.get(b).copied().or_else(|| frame.linear(*b)) {
                frame.part_at.insert(*dst, v);
            }
        }
    }

    let var = |frame: &Frame, l: LocalId| frame.variable(l).or_else(|| frame.linear(l));
    loop {
        let mut grew = false;
        for stmt in func.blocks.iter().flat_map(|b| b.statements.iter()) {
            let MirStmtKind::Assign { dst, rvalue } = &stmt.kind else { continue };
            if frame.path_of.contains_key(dst) {
                continue;
            }
            let place = match rvalue {
                // What `take s.c` took belongs to its temporary: the payload
                // read back out of it is no longer a part of `s`, and paying
                // `s.c` for it paid twice.
                MirRValue::Field { base: MirOperand::Local(b), .. } if func.taking_temps.contains(b) => None,
                MirRValue::Field { base: MirOperand::Local(b), field_index, .. } => {
                    frame.path_of.get(b).cloned().or_else(|| var(&frame, *b).map(|v| (v, Vec::new()))).map(
                        |(v, mut path)| {
                            path.push(*field_index);
                            (v, path)
                        },
                    )
                }
                // `return self.item` reads the field into one temporary and
                // copies it to another: both hold the same part.
                MirRValue::Use(MirOperand::Local(b)) if !frame.keeps(*dst) => frame.path_of.get(b).cloned(),
                _ => None,
            };
            if let Some(place) = place {
                frame.path_of.insert(*dst, place);
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    frame.flag_of = func
        .blocks
        .iter()
        .flat_map(|b| &b.statements)
        .filter_map(|s| match &s.kind {
            MirStmtKind::ResourceRegister { dst, slot: Some(l), .. } => {
                let v = frame.variable(*l).unwrap_or(*l);
                Some((*dst, v))
            }
            _ => None,
        })
        .collect();
    frame
}

/// A resource handed on out of a place this frame doesn't own: `s.c.close()`
/// with `s` borrowed, `v[0].close()`, `link.c.close()`, `return s.c`. The
/// owner still holds the resource and closes it again (#2217). Handing on a
/// whole borrowed variable is `Frame::give`'s; this is every part below one,
/// at any depth, traced back through the field reads to where it lives.
fn lent_parts(func: &MirFunction, modes: &Modes) -> Vec<Finding> {
    // A `mutate` parameter's payload (`o!` of `mutate o: Conn?`) is a part
    // with no field read in between, so it isn't among `moving_parts`.
    let mutate_params = func.param_modes.contains(&ParamMode::Mutate);
    if (func.moving_parts.is_empty() && func.linear_writes.is_empty() && !mutate_params) || func.blocks.is_empty() {
        return Vec::new();
    }
    let frame = move_frame(func, modes);
    let mut def: HashMap<LocalId, Option<&MirStmtKind>> = HashMap::new();
    for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
        if let Some(d) = uses::stmt_def(stmt) {
            def.entry(d).and_modify(|k| *k = None).or_insert(Some(&stmt.kind));
        }
    }
    let def_of = |l: LocalId| def.get(&l).copied().flatten();
    let mut defs: HashMap<LocalId, Vec<&MirStmtKind>> = HashMap::new();
    for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
        if let Some(d) = uses::stmt_def(stmt) {
            defs.entry(d).or_default().push(&stmt.kind);
        }
    }
    // `dst = b.0` reading the value an optional or result holds, which is
    // still `b`'s. A result's error payload is read the same way, but it
    // isn't the part.
    let payload_of = |dst: LocalId, rvalue: &MirRValue| -> Option<LocalId> {
        let MirRValue::Field { base: MirOperand::Local(b), .. } = rvalue else { return None };
        // `take v[0].next` leaves `none` in the slot, so the payload it read
        // belongs to this frame, whoever holds the slot (OPT32).
        if func.taking_temps.contains(b) {
            return None;
        }
        match func.local_ty(*b) {
            Some(MirType::Option(_)) => Some(*b),
            Some(MirType::Result { ok, .. }) if func.local_ty(dst) == Some(&**ok) => Some(*b),
            _ => None,
        }
    };
    // A temporary copy of a value is that value, unless it was built as a
    // copy: `let c = *v[0]` on a `@copies` payload reads the box and leaves
    // it in `v`.
    let copied_from = |l: LocalId| match def_of(l) {
        Some(MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(b)), .. })
            if !frame.keeps(l) && !func.copies_in.contains(&l) =>
        {
            Some(*b)
        }
        _ => None,
    };
    let blocks = blocks::Blocks::new(func, &def_of, &copied_from);
    // `Some(byte offset)` of a part below a variable, when every step down
    // to it has a known offset.
    let holder = |start: LocalId| -> Option<(String, Holder, LocalId, Option<u32>)> {
        // Walk back to the part through temporary copies. Unwrapping an
        // optional or result part (`s.c!`, `s.c? as c`, `try s.c`) reads its
        // payload, which is still the part. An `if`/`??` result may be the payload of one
        // (`s.c ?? Conn(7)`); a part copied into it whole is reported where
        // it's copied in, since that assignment hands it on.
        // `unwrapped`: reached through a payload, which sits below even a
        // whole `mutate` parameter (`o!` of `mutate o: Conn?`).
        let mut seen = HashSet::new();
        let mut work = vec![(start, false)];
        let (part, unwrapped) = loop {
            let (l, unwrapped) = work.pop()?;
            if func.moving_parts.contains_key(&l)
                || (unwrapped && matches!(frame.declared(l), Some((_, ParamMode::Mutate))))
            {
                break (l, unwrapped);
            }
            let join = frame.joins.contains(&l);
            // A pattern's binding of a part (`Conn as c`) is that part.
            let bound = func.parts.iter().any(|p| p.local == l) && lender(func, l, false).is_none();
            if !seen.insert(l) || (frame.keeps(l) && !join && !bound) || func.copies_in.contains(&l) {
                continue;
            }
            for d in defs.get(&l).into_iter().flatten() {
                match d {
                    MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(b)), .. } if !join => work.push((*b, unwrapped)),
                    MirStmtKind::Assign { dst, rvalue } => work.extend(payload_of(*dst, rvalue).into_iter().map(|p| (p, true))),
                    _ => {}
                }
            }
        };
        let path = func.moving_parts.get(&part).cloned().unwrap_or_else(|| frame.name_of(part));
        let mut cur = part;
        let mut below = unwrapped;
        let mut at = Some(0u32);
        let mut block: Option<(LocalId, Option<u32>)> = None;
        let mut placed: Option<String> = None;
        loop {
            match def_of(cur) {
                Some(MirStmtKind::Assign { rvalue: MirRValue::Field { base: MirOperand::Local(b), byte_offset, .. }, .. }) => {
                    if func.local_ty(*b).is_some_and(|t| t.as_link().is_some()) {
                        let link = frame.name_of(frame.root.get(b).copied().unwrap_or(*b));
                        return Some((path, Holder::Node { link }, cur, None));
                    }
                    // Loading a by-pointer `mutate` parameter reads the
                    // whole value, not a field of it.
                    below |= !(frame.by_pointer(*b) && *byte_offset == Some(0));
                    at = at.zip(*byte_offset).map(|(a, o)| a + o);
                    cur = *b;
                    // `h.b.c` with `b` a `Heap`: the part sits in the block,
                    // which is where a refill lands. `h` still lends it.
                    if block.is_none() {
                        block = blocks.behind(cur).map(|k| (k, at));
                    }
                }
                // `v[i].c` borrowed in place: the element's address plus the
                // field's offset.
                Some(MirStmtKind::Assign {
                    rvalue: MirRValue::BinaryOp { op: BinOp::Add, left: MirOperand::Local(b), right },
                    ..
                }) => {
                    below = true;
                    at = match right {
                        MirOperand::Constant(MirConst::Int(n)) => at.map(|a| a + *n as u32),
                        _ => None,
                    };
                    cur = *b;
                }
                // `with v[i] as s`, `for mutate s in v`: `s` is the element
                // where it sits.
                Some(MirStmtKind::BindPlace { addr, .. }) => {
                    below = true;
                    // Held by the array's own bytes: an element of a fixed
                    // array, not a copy of one being walked.
                    if let Some(h) = func.holds.iter().find(|h| h.part.is_some() && h.bindings.iter().any(|(b, _)| *b == cur)) {
                        placed = Some(h.collection.clone());
                    }
                    at = None;
                    cur = *addr;
                }
                Some(MirStmtKind::Call { func: callee, args, .. }) if callee.returns_a_view() => {
                    let held = callee.viewed_argument().and_then(|i| args.get(i)).and_then(uses::operand_local);
                    let root = held.map(|c| frame.root.get(&c).copied().unwrap_or(c));
                    let container = root.map(|c| frame.name_of(c)).unwrap_or_default();
                    let kind = crate::check::error::Holds::of(root.and_then(|c| func.local_ty(c)));
                    return Some((path, Holder::Element { container, kind }, cur, None));
                }
                _ => match copied_from(cur) {
                    Some(b) => cur = b,
                    None => break,
                },
            }
        }
        if !below {
            return None;
        }
        // `with c[0] as s`, `for mutate s in c` over a fixed array `c` this
        // frame owns: `s` is the element where it sits. The array frees each
        // element whole when it goes, so a part handed on out of `s` would
        // be freed again (#2527). A lent array is the lender's case below.
        let lender = match frame.lender(cur, true) {
            Some(lender) => lender,
            None if placed.is_some() => {
                let container = placed.unwrap_or_default();
                return Some((path, Holder::Element { container, kind: crate::check::error::Holds::Array }, cur, None));
            }
            None => return None,
        };
        let (place, at) = block.unwrap_or((cur, at));
        Some((path, Holder::Lent { root: frame.name_of(cur), lender }, place, at))
    };
    // Where a store lands: the variable or heap block whose bytes it
    // writes and the range.
    let lands = |addr: LocalId, offset: u32, size: u32| -> (LocalId, u32, u32) {
        let (cur, start) = blocks.address(addr, offset);
        (cur, start, start + size)
    };
    // mem.parameters/PM7 for a part: a `mutate` parameter's part handed on
    // at statement `si` of block `bi` is replaced on every path to a return.
    let refilled = |bi: usize, si: usize, root: LocalId, at: u32| -> bool {
        let index: HashMap<BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
        let mut seen = std::collections::HashSet::new();
        let mut work = vec![(bi, si + 1)];
        while let Some((b, from)) = work.pop() {
            let block = &func.blocks[b];
            let fills = block.statements.iter().skip(from).any(|s| match &s.kind {
                MirStmtKind::Store { addr, offset, store_size, .. } => {
                    let (r, lo, hi) = lands(*addr, *offset, *store_size);
                    r == root && lo <= at && at < hi
                }
                _ => false,
            });
            if fills {
                continue;
            }
            if matches!(block.terminator.kind, MirTerminatorKind::Return { .. }) {
                return false;
            }
            for s in cfg::successors(&block.terminator) {
                if let Some(&n) = index.get(&s) {
                    if seen.insert(n) {
                        work.push((n, 0));
                    }
                }
            }
        }
        true
    };
    let replaced = |bi: usize, si: usize, holder: &Holder, root: LocalId, at: Option<u32>| {
        matches!(holder, Holder::Lent { lender: Lender::Param { is_mutate: true, .. }, .. })
            && at.is_some_and(|at| refilled(bi, si, root, at))
    };
    let mut found = Vec::new();
    // Parts handed on, `(block, statement, root, offset)`: each empties
    // that place until something is stored there again.
    let mut takes: Vec<(usize, usize, LocalId, u32)> = Vec::new();
    for (bi, b) in func.blocks.iter().enumerate() {
        for (si, stmt) in b.statements.iter().enumerate() {
            let (handed, to): (Vec<&MirOperand>, Option<String>) = match &stmt.kind {
                MirStmtKind::Call { func: callee, .. } => (frame.handed_on(&stmt.kind), Some(frame.modes.written(callee))),
                MirStmtKind::InterfaceCall { interface_object, takes_receiver: true, .. } => {
                    if let Some((path, holder, root, at)) = holder(*interface_object) {
                        takes.extend(at.map(|at| (bi, si, root, at)));
                        if !replaced(bi, si, &holder, root, at) {
                            found.push(Finding::GaveAwayPart { path, at: stmt.span, holder, to: None, returned: false });
                        }
                    }
                    (frame.handed_on(&stmt.kind), None)
                }
                // `if d.c is Conn as c` binds a part where it sits. What `c`
                // is later handed to is traced back to it: as a borrowed
                // `d`'s part (E0899), or by `holder` for any other root.
                MirStmtKind::Assign { dst, .. } if func.parts.iter().any(|p| p.local == *dst) => continue,
                _ => (frame.handed_on(&stmt.kind), None),
            };
            let returned = match &stmt.kind {
                MirStmtKind::Assign { dst, .. } => frame.returned.contains(dst),
                MirStmtKind::Store { addr, .. } => frame.returns_payload(*addr),
                _ => false,
            };
            for l in handed.into_iter().filter_map(uses::operand_local) {
                if let Some((path, holder, root, at)) = holder(l) {
                    takes.extend(at.map(|at| (bi, si, root, at)));
                    if !returned && replaced(bi, si, &holder, root, at) {
                        continue;
                    }
                    found.push(Finding::GaveAwayPart { path, at: stmt.span, holder, to: to.clone(), returned });
                }
            }
        }
        if let MirTerminatorKind::Return { value: Some(MirOperand::Local(l)) } = &b.terminator.kind {
            if let Some((path, holder, ..)) = holder(*l) {
                found.push(Finding::GaveAwayPart { path, at: b.terminator.span, holder, to: None, returned: true });
            }
        }
    }
    found.dedup();
    found
}

fn check_moves(func: &MirFunction, modes: &Modes, target: rask_ast::Target) -> Vec<Finding> {
    // A write over a `mutate` parameter's resource is checked in a function
    // with no linear variable of its own.
    // Nor is a `mutate` parameter that only a sequence loop's body gives away.
    let gives_in_body = || {
        func.blocks.iter().flat_map(|b| &b.statements).any(|s| {
            matches!(&s.kind, MirStmtKind::ClosureCreate { func: body, .. }
                if modes.seq_gives.get(body).is_some_and(|g| *g != Exits::default()))
        })
    };
    let nothing_linear = func.moving_locals.is_empty()
        && func.linear_locals.is_empty()
        && func.linear_writes.is_empty()
        && !gives_in_body();
    if nothing_linear || func.blocks.is_empty() {
        return Vec::new();
    }
    let mut frame = move_frame(func, modes);
    let index: HashMap<BlockId, usize> = func.blocks.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    let entry = settle_entries(&frame, &index);

    // The edges the walk below finds never taken, so the part-by-part
    // debts follow the same paths: a block's copy of `ensure p.a.close()`
    // after `p` went whole isn't run, and paying `p.a` there was a false
    // second close (#2189).
    // A cleanup whose flag is set along only some paths to an exit runs
    // along the rest; what it pays there stays owed where it doesn't run.
    let mut never: std::collections::HashSet<(usize, BlockId)> = std::collections::HashSet::new();
    let mut partly: std::collections::HashSet<(usize, BlockId)> = std::collections::HashSet::new();
    for (bi, e) in entry.iter().enumerate() {
        let Some(e) = e else { continue };
        let mut state = e.clone();
        run_block(&frame, bi, &mut state, &mut |_| {});
        let exit = matches!(func.blocks[bi].terminator.kind, MirTerminatorKind::CleanupReturn { .. });
        for s in cfg::successors(&func.blocks[bi].terminator) {
            if frame.never_taken(&index, bi, s, &state) {
                never.insert((bi, s));
            } else if exit && frame.ensure_flag_partly_set(index[&s], &state) {
                partly.insert((bi, s));
            }
        }
    }
    let (debt_findings, owed_whole) = debts::unpaid(&frame, &index, &never, &partly);
    frame.owed_whole = owed_whole;
    let mut found: Vec<Finding> = ensure_needs(&frame, &index);
    for (bi, e) in entry.iter().enumerate() {
        let Some(e) = e else { continue };
        let mut state = e.clone();
        run_block(&frame, bi, &mut state, &mut |f| {
            let dup = found.iter().any(|g| match (g, &f) {
                (Finding::UseAfterMove(a), Finding::UseAfterMove(b)) => a.name == b.name && a.moved == b.moved,
                (Finding::MutateLeftEmpty { consumed_at: a, .. }, Finding::MutateLeftEmpty { consumed_at: b, .. }) => a == b,
                _ => *g == f,
            });
            if !dup {
                found.push(f);
            }
        });
    }
    found.extend(commit_windows(&frame, &index, &entry));
    found.extend(debt_findings);
    found.extend(overwrites::written_over(&frame, &index, &never, target));
    // `let b = make_body(w)` before `ensure w.destroy()` puts `w`'s cleanup
    // after `b`'s, so it runs first and `b`'s reads a destroyed `w`. That is
    // the window's mistake, said there once.
    let deferred: Vec<String> = found
        .iter()
        .filter_map(|f| match f {
            Finding::CommitDeferred { name, .. } => Some(name.clone()),
            _ => None,
        })
        .collect();
    found.retain(|f| !matches!(f, Finding::EnsureNeedsMoved { name, .. } if deferred.contains(name)));
    // The cleanup reading what was given away under it is the same mistake
    // as the give-away, said once.
    let under_ensure: Vec<(String, Span)> = found
        .iter()
        .filter_map(|f| match f {
            Finding::EnsureNeedsMoved { name, at, .. } => Some((name.clone(), *at)),
            _ => None,
        })
        .collect();
    found.retain(|f| !matches!(f, Finding::UseAfterMove(u) if under_ensure.iter().any(|(n, at)| *n == u.name && *at == u.moved)));
    // A name read after it was handed on is a use after move, said once:
    // not also as a read of the part it was bound to.
    let used_after_move: Vec<Span> = found
        .iter()
        .filter_map(|f| match f {
            Finding::UseAfterMove(u) => Some(u.used),
            _ => None,
        })
        .collect();
    found.retain(|f| {
        !matches!(f, Finding::PartMissing { at, .. }
            if used_after_move.iter().any(|u| u.start <= at.start && at.end <= u.end || at.start <= u.start && u.end <= at.end))
    });
    found.sort_by_key(|f| match f {
        Finding::UseAfterMove(u) => (u.used.start, u.moved.start),
        Finding::UseAfterFree { used, freed, .. } => (used.start, freed.start),
        Finding::DropOfOwnedField { at, .. } => (at.start, at.end),
        Finding::DroppedPart(p) => (p.at.start, p.at.end),
        Finding::MixedJoin(j) => (j.at.start, j.at.end),
        Finding::BoundMidChain { at, .. } => (at.start, at.end),
        Finding::GaveAwayBorrowed { at, .. }
        | Finding::ReturnedBorrowed { at, .. }
        | Finding::GaveAwayPart { at, .. } => (at.start, 0),
        Finding::MutateLeftEmpty { consumed_at, .. } => (consumed_at.start, 0),
        Finding::EnsureMaybeConsumed { ensure_at: at, .. }
        | Finding::CommitDeferred { at, .. }
        | Finding::NotConsumed { at, .. }
        | Finding::Discarded { at, .. }
        | Finding::UnnamedLeaksEarly { at, .. }
        | Finding::Overwritten { at, .. }
        | Finding::CarriesLinear { at, .. }
        | Finding::CarriesUncloneable { at, .. }
        | Finding::ViewReplaced { at, .. }
        | Finding::ViewStored { at, .. }
        | Finding::BoxHolderChanged { at, .. }
        | Finding::PartMissing { at, .. }
        | Finding::BoxTakenFromPart { at, .. }
        | Finding::HeapDropLoses { at, .. }
        | Finding::EnsureNeedsMoved { at, .. }
        | Finding::ViewReturned { at, .. }
        | Finding::LentReturned { at, .. }
        | Finding::HeldChanged { at, .. }
        | Finding::HeldGivenAway { at, .. }
        | Finding::SideConflict { at, .. }
        | Finding::CaptureHeld { at, .. }
        | Finding::SideBound { at, .. }
        | Finding::TaskWriteLost { at, .. }
        | Finding::TaskCarriesLoan { at, .. }
        | Finding::ArgsAtOnce { at, .. }
        | Finding::SharedGraphWrite { at, .. }
        | Finding::StagedFnHoldsLink { at }
        | Finding::PointerDangles { at, .. }
        | Finding::ArgReadsWritten { at, .. }
        | Finding::PointerEscapes { at, .. }
        | Finding::PointerWriteUnderView { at, .. }
        | Finding::InitOverLive { at, .. }
        | Finding::UndeclaredDelete { at, .. }
        | Finding::HeldNodeDeleted { at, .. }
        | Finding::HeldEntryRemoved { at, .. }
        | Finding::LinkDeleted { used: at, .. }
        | Finding::NodeWriteNeedsWritableRack { at, .. }
        | Finding::TaskBoundSent { at, .. }
        | Finding::TaskBoundBoxed { at, .. }
        | Finding::LinearBoxed { at, .. }
        | Finding::PointedAtGiven { at, .. }
        | Finding::PointedAtChanged { at, .. }
        | Finding::OutlivesLimit { at, .. } => (at.start, 0),
        Finding::ViewMutable { view, .. } => (view.bound.as_ref().map_or(view.at, |b| b.1).start, 0),
    });
    found
}

/// Each block's state on entry, settled over every path that reaches it.
fn settle_entries(frame: &Frame, index: &HashMap<BlockId, usize>) -> Vec<Option<State>> {
    let func = frame.func;
    let mut entry: Vec<Option<State>> = vec![None; func.blocks.len()];
    // A linear variable is empty until its `let`, so a path that never
    // reaches the `let` owes nothing.
    let params: std::collections::HashSet<LocalId> = func.params.iter().map(|p| p.id).collect();
    let start: State = func.linear_locals.keys().filter(|l| !params.contains(l)).map(|l| (*l, Gone::Settled)).collect();
    let ei = index[&func.entry_block];
    entry[ei] = Some(start.clone());
    // A sequence loop's body is called again after it asks for the next
    // item: what it gave away of the enclosing frame's by then is gone at
    // the top of the next pass, as round a loop's back edge (#2624). Its
    // own locals start afresh each call, empty until their `let` again.
    let mut work = vec![func.entry_block];
    loop {
        flow(frame, index, &mut entry, work);
        let Some(next) = func.seq_body.as_ref().and_then(|b| index.get(&b.next)).and_then(|&ci| entry[ci].as_ref()) else {
            break;
        };
        let mut again = start.clone();
        again.extend(next.iter().filter(|(l, _)| frame.captures.contains(l)).map(|(l, g)| (*l, *g)));
        if !frame.join(entry[ei].get_or_insert_with(State::new), &again) {
            break;
        }
        work = vec![func.entry_block];
    }
    entry
}

/// Carry the states in `entry` forward from the blocks in `work` until
/// nothing changes.
fn flow(frame: &Frame, index: &HashMap<BlockId, usize>, entry: &mut [Option<State>], mut work: Vec<BlockId>) {
    let func = frame.func;
    while let Some(b) = work.pop() {
        let bi = index[&b];
        let mut state = entry[bi].clone().unwrap_or_default();
        run_block(frame, bi, &mut state, &mut |_| {});
        for s in cfg::successors(&func.blocks[bi].terminator) {
            let Some(&si) = index.get(&s) else { continue };
            if frame.never_taken(index, bi, s, &state) {
                continue;
            }
            let mut out = state.clone();
            if let Some(v) = frame.proves_empty(bi, s) {
                frame.settle(v, &mut out);
            }
            frame.left_by(bi, s, &mut out);
            let changed = match &mut entry[si] {
                Some(e) => frame.join(e, &out),
                slot @ None => {
                    *slot = Some(out);
                    true
                }
            };
            if changed && !work.contains(&s) {
                work.push(s);
            }
        }
    }
}

/// A `mutate` parameter passed as a pointer to the caller's slot (one
/// that isn't an aggregate): reading it loads through the pointer, and
/// giving it a new value stores through it.
pub(crate) fn by_pointer(func: &MirFunction, l: LocalId) -> bool {
    func.params.iter().position(|p| p.id == l && p.ty == MirType::Ptr).is_some_and(|i| {
        func.declared_params.iter().any(|d| d.local == l) && func.param_modes.get(i) == Some(&ParamMode::Mutate)
    })
}

/// Whether `rask_field_take` out of `p`'s slot, answering `dst`, takes all
/// of `p`. An aggregate's slot is its first field too, so that take is of
/// the whole only when it comes back as `p`'s own type.
pub(crate) fn takes_all_of(func: &MirFunction, p: LocalId, dst: Option<LocalId>) -> bool {
    let ty = |l: LocalId| func.local(l).map(|x| &x.ty);
    by_pointer(func, p) || dst.is_some_and(|d| ty(d) == ty(p))
}

/// The locals holding a borrowing task's handle (conc.async/B1).
/// `let h = spawn { … }` copies the spawn's result into `h`, so the handle a
/// borrowing task is noted on is the temporary; follow copies.
fn borrowing_handles(func: &MirFunction) -> HashSet<LocalId> {
    let mut borrowing: HashSet<LocalId> = func.borrowing_tasks.iter().map(|t| t.handle).collect();
    loop {
        let before = borrowing.len();
        for stmt in func.blocks.iter().flat_map(|b| &b.statements) {
            if let MirStmtKind::Assign { dst, rvalue: MirRValue::Use(MirOperand::Local(src)) } = &stmt.kind {
                if borrowing.contains(src) {
                    borrowing.insert(*dst);
                }
            }
        }
        if borrowing.len() == before {
            return borrowing;
        }
    }
}

/// mem.linear/L7: nothing may stand between acquiring a linear value and
/// committing its cleanup.
///
/// ```text
/// let file = try File.open(path)
/// let limit = config.read_limit()   // panics here and `file` is gone
/// ensure file.close()
/// ```
///
/// A panic runs no destructor, so the statement after an acquisition has
/// to commit it: consume it, refill it, or `ensure` a body that consumes
/// it. One commitment per statement is enough, which lets `let (a, b) =
/// pair()` take two statements to ensure both.
///
/// Leaving the scope isn't standing in the window; the leak check owns
/// those paths, and a failing `try` in the statement is its exit too.
fn commit_windows(frame: &Frame, index: &HashMap<BlockId, usize>, entry: &[Option<State>]) -> Vec<Finding> {
    let func = frame.func;
    if func.windows.is_empty() || func.linear_locals.is_empty() {
        return Vec::new();
    }
    let borrowing = borrowing_handles(func);
    // What each `ensure` commits: the variables its body consumes. Binding
    // a variable's variant payload, `if o? as h { drop(h) }`, takes what it
    // owes the way a match arm does; the binding then owes it (#2560).
    let mut commits: HashMap<(usize, usize), Vec<LocalId>> = HashMap::new();
    for (bi, b) in func.blocks.iter().enumerate() {
        for (si, stmt) in b.statements.iter().enumerate() {
            let MirStmtKind::EnsurePush { cleanup_block } = &stmt.kind else { continue };
            let consumed = frame
                .reach(index, *cleanup_block)
                .iter()
                .filter_map(|c| index.get(c))
                .flat_map(|&ci| {
                    func.blocks[ci].statements.iter().flat_map(|s| {
                        let mut gone = frame.moves(&s.kind);
                        gone.extend(frame.parts_given(&s.kind));
                        gone.extend(frame.binds_payload(&s.kind));
                        // `ensure drop(o)`: the hand-written release, as the
                        // walk counts it (`frees`).
                        if let MirStmtKind::Drop { local } = &s.kind {
                            if func.frees.iter().any(|(at, _)| *at == s.span) {
                                gone.extend(frame.variable(*local));
                            }
                        }
                        gone
                    })
                })
                .collect();
            commits.insert((bi, si), consumed);
        }
    }
    // Which variables have a committed cleanup on every path to a block.
    type Covered = std::collections::BTreeSet<LocalId>;
    let gen = |bi: usize, upto: usize, into: &mut Covered| {
        for si in 0..upto.min(func.blocks[bi].statements.len()) {
            if let Some(vs) = commits.get(&(bi, si)) {
                into.extend(vs.iter().copied());
            }
        }
    };
    let mut cover: Vec<Option<Covered>> = vec![None; func.blocks.len()];
    cover[index[&func.entry_block]] = Some(Covered::new());
    let mut work = vec![index[&func.entry_block]];
    while let Some(bi) = work.pop() {
        let mut out = cover[bi].clone().unwrap_or_default();
        gen(bi, usize::MAX, &mut out);
        for s in cfg::successors(&func.blocks[bi].terminator) {
            let Some(&si) = index.get(&s) else { continue };
            let changed = match &mut cover[si] {
                Some(c) => {
                    let before = c.len();
                    c.retain(|v| out.contains(v));
                    c.len() != before
                }
                slot @ None => {
                    *slot = Some(out.clone());
                    true
                }
            };
            if changed && !work.contains(&si) {
                work.push(si);
            }
        }
    }
    // What is owed and uncommitted at a point; `None` where nothing reaches.
    let pending = |at: &crate::Position| -> Option<Vec<LocalId>> {
        let bi = *index.get(&at.block)?;
        let mut state = entry[bi].clone()?;
        run_block_upto(frame, bi, Some(at.index), &mut state, &mut |_| {});
        let mut covered = cover[bi].clone().unwrap_or_default();
        gen(bi, at.index, &mut covered);
        Some(
            func.linear_locals
                .keys()
                .copied()
                .filter(|l| owes(state.get(l).copied()) != Owes::No && !covered.contains(l))
                .filter(|l| func.local(*l).is_some_and(|x| x.name.is_some()))
                .collect(),
        )
    };
    let mut reported = std::collections::HashSet::new();
    let mut found = Vec::new();
    for w in &func.windows {
        if w.kind == crate::WindowKind::Leaves {
            continue;
        }
        let Some(before) = pending(&w.start) else { continue };
        if before.is_empty() {
            continue;
        }
        // The blocks the statement made, beside the one it started in.
        let made: Vec<usize> = (w.start.blocks..w.end.blocks)
            .filter_map(|id| index.get(&BlockId(id)).copied())
            .collect();
        // A `try` in the statement that leaves with one of them still open
        // already said it, with the better message. One that leaves after
        // it was consumed (`try responder.respond(…)` inside an `if`) says
        // nothing about the other paths.
        let leaks_on_try = made.iter().filter(|&&bi| func.try_exits.contains(&func.blocks[bi].id)).any(|&bi| {
            entry[bi].clone().is_some_and(|mut state| {
                run_block(frame, bi, &mut state, &mut |_| {});
                before.iter().any(|l| owes(state.get(l).copied()) != Owes::No)
            })
        });
        if leaks_on_try {
            continue;
        }
        let Some(after) = pending(&w.end) else { continue };
        let start_bi = index[&w.start.block];
        let end_bi = index.get(&w.end.block).copied();
        let tail = |bi: usize| {
            let b = &func.blocks[bi];
            let from = if bi == start_bi { w.start.index } else { 0 };
            let to = if Some(bi) == end_bi { w.end.index } else { b.statements.len() };
            b.statements.get(from..to.max(from)).unwrap_or(&[])
        };
        let refilled = std::iter::once(start_bi)
            .chain(made.iter().copied())
            .flat_map(tail)
            .filter_map(uses::stmt_def)
            .any(|d| before.contains(&d));
        if refilled || before.iter().any(|l| !after.contains(l)) {
            continue;
        }
        for &l in &before {
            let name = frame.name_of(l);
            // A `take self` method is where its receiver is consumed, so it
            // has no window to commit in; the leak check covers the end.
            if name == "self" {
                continue;
            }
            // A task borrowing this frame needs no `ensure`: a panic before
            // its join waits for it already (conc.async/S5).
            if borrowing.contains(&l) {
                continue;
            }
            if !reported.insert(l) {
                continue;
            }
            let acquired_at = frame.acquired_at(l).unwrap_or(w.at);
            let consume = frame.consume_of(l);
            found.push(Finding::CommitDeferred { name, at: w.at, acquired_at, ensure: w.kind == crate::WindowKind::Ensure, consume });
        }
    }
    found
}

fn run_block(frame: &Frame, bi: usize, state: &mut State, report: &mut impl FnMut(Finding)) {
    run_block_upto(frame, bi, None, state, report)
}

/// `run_block`, stopping before statement `upto` when given one.
fn run_block_upto(frame: &Frame, bi: usize, upto: Option<usize>, state: &mut State, report: &mut impl FnMut(Finding)) {
    let block = &frame.func.blocks[bi];
    let read = |l: LocalId, at: Span, state: &State, report: &mut dyn FnMut(Finding)| {
        if let Some(v) = frame.variable(l) {
            if let Some(moved) = state.get(&v).and_then(|g| g.moved_at()) {
                report(Finding::UseAfterMove(UseAfterMove {
                    name: frame.name_of(v),
                    used: at,
                    moved,
                    maybe: state.get(&v).is_some_and(|g| g.maybe_moved()),
                    cause: frame.cause_of(v),
                }));
            }
        }
    };
    for stmt in block.statements.iter().take(upto.unwrap_or(usize::MAX)) {
        // Clearing a variable's storage starts writing a whole new value
        // into it (`a = b` on an aggregate): a fresh definition, not a read.
        if let MirStmtKind::ZeroAggregate { local } = &stmt.kind {
            if let Some(v) = frame.variable(*local) {
                // Written in place over an old value still held: `c = Conn(2)`
                // on a `c` an `ensure` or a closure reaches by address. A
                // `mutate` parameter's write is checked by `overwrites`.
                if frame.func.linear_locals.contains_key(&v) && !frame.by_pointer(v) {
                    frame.overwrite(v, stmt.span, state, report);
                }
                frame.written(v, state);
                continue;
            }
            // A struct literal is built the same way, in a temp nothing
            // names: no statement assigns the temp whole, so a linear one
            // counted as never made, and a resource literal dropped as a
            // statement (`Conn(id: 1)`) went unreported (#2425).
            if frame.func.linear_locals.contains_key(local) {
                state.remove(local);
                continue;
            }
        }
        // Dropping the panic hook only forgets the addresses it held; a
        // probe looks at bytes without using them.
        if frame.takes_address(&stmt.kind)
            || matches!(&stmt.kind, MirStmtKind::EnsureHookPop { .. })
            || matches!(&stmt.kind, MirStmtKind::Call { func, .. } if func.probes())
        {
            continue;
        }
        // Writing a new value into a by-pointer parameter's slot fills it.
        if let Some(p) = frame.writes_slot(&stmt.kind) {
            if let MirStmtKind::Store { value, .. } = &stmt.kind {
                if let Some(l) = uses::operand_local(value) {
                    read(l, stmt.span, state, report);
                }
                if let Some(v) = frame.op_variable(value) {
                    frame.give(v, stmt.span, None, bi, state, report);
                }
            }
            if frame.variable(p).is_some() && matches!(stmt.kind, MirStmtKind::Store { .. }) {
                state.remove(&p);
            }
            continue;
        }
        if let Some(p) = frame.takes_slot(&stmt.kind) {
            read(p, stmt.span, state, report);
            if uses::stmt_def(stmt).is_some_and(|d| frame.returned.contains(&d)) {
                frame.give_back(p, stmt.span, state, report);
            } else {
                frame.give(p, stmt.span, None, bi, state, report);
            }
            if let Some(d) = uses::stmt_def(stmt) {
                state.remove(&d);
            }
            continue;
        }
        // Arguments go left to right, so `both(v, v)` reads `v` after the
        // first position took it.
        if let MirStmtKind::Call { func, args, .. } = &stmt.kind {
            for (i, a) in args.iter().enumerate() {
                if let Some(l) = uses::operand_local(a) {
                    read(l, stmt.span, state, report);
                }
                if let Some(v) = frame.op_owed(a).filter(|_| frame.gives(func, i, a)) {
                    frame.give(v, stmt.span, Some(&frame.modes.written(func)), bi, state, report);
                }
            }
        } else {
            for l in uses::stmt_uses(stmt) {
                read(l, stmt.span, state, report);
            }
        }
        if let MirStmtKind::Assign { rvalue: MirRValue::Ref(l), .. } = &stmt.kind {
            read(*l, stmt.span, state, report);
        }
        let into_return = match &stmt.kind {
            MirStmtKind::Assign { dst, rvalue: MirRValue::Use(_) | MirRValue::WrapSome(_) } => {
                frame.returned.contains(dst)
            }
            MirStmtKind::Store { addr, .. } => frame.returns_payload(*addr),
            _ => false,
        };
        // A call's arguments were handed on above, in order and naming the
        // callee; handing them on again here reported a borrowed one twice.
        let mut moved =
            if matches!(stmt.kind, MirStmtKind::Call { .. }) { Vec::new() } else { frame.moves(&stmt.kind) };
        if let MirStmtKind::Drop { local } = &stmt.kind {
            if frame.func.frees.iter().any(|(at, _)| *at == stmt.span) {
                moved.extend(frame.variable(*local));
            }
        }
        for (i, &v) in moved.iter().enumerate() {
            // Handed on twice by one statement, `both(v, v)`: the second
            // gets a value the first already took.
            if moved[..i].contains(&v) && frame.declared(v).is_none_or(|(_, m)| m == ParamMode::Take) {
                report(Finding::UseAfterMove(UseAfterMove {
                    name: frame.name_of(v),
                    used: stmt.span,
                    moved: stmt.span,
                    maybe: false,
                    cause: frame.cause_of(v),
                }));
                continue;
            }
            // A yield lends what it's handed for one call, and a closure may
            // own a sequence item (the body then takes it, `callee_keeps`):
            // neither keeps an item the sequence only lent.
            let passes_on = match &stmt.kind {
                MirStmtKind::ClosureCall { .. } | MirStmtKind::ClosureCreate { .. } => true,
                // `yield((i, x))`: the tuple holding the item only goes to calls.
                MirStmtKind::Store { addr, .. } => frame.only_passed_on(*addr),
                _ => false,
            };
            if passes_on && matches!(frame.lender(v, true), Some(Lender::SequenceItem { .. })) {
                state.insert(v, Gone::Moved(stmt.span));
            } else if into_return {
                frame.give_back(v, stmt.span, state, report);
            } else {
                frame.give(v, stmt.span, None, bi, state, report);
            }
        }
        match &stmt.kind {
            MirStmtKind::Assign { dst, rvalue: MirRValue::Field { base, .. } } if frame.keeps(*dst) => {
                frame.settle_part(base, state);
                // A match arm binding a variant's payload: what was owed is
                // the binding's now (`More(h, next) => …` owes `h`, not the
                // list it came from). Reading the tag alone settles nothing.
                // Nor does binding the payload of a box's optional: `(*hb)?
                // as g` reads through `hb`, which still owes its `drop`.
                if frame.can_hold_linear(*dst) && frame.is_variant_value(base) {
                    if let Some(v) = uses::operand_local(base).and_then(|b| frame.linear(b)) {
                        if frame.is_variant_value(&MirOperand::Local(v)) {
                            frame.settle(v, state);
                        }
                    }
                }
            }
            MirStmtKind::Assign { dst, rvalue: MirRValue::Use(op) } if frame.keeps(*dst) => frame.settle_part(op, state),
            MirStmtKind::Call { func, args, dst: Some(d) }
                if func.is_native(crate::runtime_ops::FIELD_TAKE) && frame.can_hold_linear(*d) =>
            {
                let at = args.first().and_then(uses::operand_local);
                if let Some(v) = at.and_then(|a| frame.part_at.get(&a)) {
                    frame.settle(*v, state);
                }
            }
            MirStmtKind::Call { func, args, .. } => {
                for (i, a) in args.iter().enumerate() {
                    if frame.gives(func, i, a) {
                        frame.settle_part(a, state);
                    }
                }
            }
            MirStmtKind::ClosureCall { args, modes, .. } => {
                for (a, m) in args.iter().zip(modes) {
                    if frame.gives_to_closure(*m, a) {
                        frame.settle_part(a, state);
                    }
                }
                // A sequence loop's body may have given these away on the
                // pass it stopped on, or on none. When the block goes on to
                // test how the body left, each way out has its own
                // (`left_by`).
                if frame.flag_test(bi).is_none() {
                    let bodies = args.iter().filter_map(uses::operand_local).filter_map(|a| frame.body_gives.get(&a));
                    for (exits, _) in bodies {
                        frame.gone_after(&exits.done, false, state);
                    }
                }
            }
            MirStmtKind::Store { value, .. } | MirStmtKind::ArrayStore { value, .. } => frame.settle_part(value, state),
            MirStmtKind::InterfaceCall { interface_object, takes_receiver, .. } => {
                if *takes_receiver {
                    frame.settle_part(&MirOperand::Local(*interface_object), state);
                }
                for a in frame.handed_on(&stmt.kind) {
                    frame.settle_part(a, state);
                }
            }
            // An `ensure`'s flag: set once what it cleans up was consumed,
            // and fresh again when the `ensure` runs another time. A set
            // flag stands the cleanup down whatever the variable holds by
            // then (`ensure_flag_set`).
            MirStmtKind::ResourceConsume { resource_id } => {
                state.insert(*resource_id, Gone::Settled);
            }
            MirStmtKind::ResourceRegister { dst, .. } => {
                state.remove(dst);
            }
            _ => {}
        }
        // `o = none` by address: `o` holds nothing, and every `ensure` on it
        // finds nothing to do whether it runs or stands down. Where it meets
        // a path that never gave `o` away, `o` counts as held and cleaned
        // up; where it meets one that did, as given away and cancelled:
        // `if b { give(o); o = none }` (ctrl.ensure/C7). The flags keep
        // their state, so a value stored after this is owed as usual.
        if let Some(v) = frame.stores_empty(stmt) {
            state.insert(v, Gone::Empty);
        }
        if let Some(d) = uses::stmt_def(stmt) {
            if frame.func.linear_locals.contains_key(&d) {
                frame.overwrite(d, stmt.span, state, report);
            }
            // Naming a capture again at the top of a sequence loop's body
            // is the same variable the last pass left (`settle_entries`).
            // Other closures own what they capture from the first statement.
            let recapture =
                frame.func.seq_body.is_some() && matches!(stmt.kind, MirStmtKind::LoadCapture { .. });
            if !recapture && (frame.func.moving_locals.contains_key(&d) || frame.func.linear_locals.contains_key(&d)) {
                frame.written(d, state);
            }
            // `none`, or a niche optional's sentinel, holds nothing to consume.
            let empty = match &stmt.kind {
                MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Local(t)), .. } => {
                    frame.func.empty_values.contains(t)
                }
                MirStmtKind::Assign { rvalue: MirRValue::Use(MirOperand::Constant(_)), .. } => true,
                _ => false,
            };
            // Nor does a lent part under another name: the lender consumes it.
            let lent = match &stmt.kind {
                MirStmtKind::Assign { rvalue: MirRValue::Use(op), .. } => {
                    frame.rebound.contains_key(&d) && frame.lent_part(op).is_some()
                }
                _ => false,
            };
            if (empty || lent) && frame.func.linear_locals.contains_key(&d) {
                state.insert(d, Gone::Settled);
            }
        }
    }
    if upto.is_some() {
        return;
    }
    for l in uses::terminator_uses(&block.terminator) {
        read(l, block.terminator.span, state, report);
    }
    if let MirTerminatorKind::Return { value } | MirTerminatorKind::CleanupReturn { value, .. } = &block.terminator.kind {
        // A fresh linear value returned (`return if c { mk(1) } else { mk(2) }`)
        // goes to the caller, debt and all.
        let returned = value.as_ref().and_then(|op| frame.op_owed(op));
        if let Some(v) = returned {
            frame.give_back(v, block.terminator.span, state, report);
        }
        if let Some(op) = value {
            frame.settle_part(op, state);
        }
        frame.left_empty(block.id, block.terminator.span, state, report);
    }
    match &block.terminator.kind {
        MirTerminatorKind::Return { .. } => frame.held(block.id, block.terminator.span, state, report),
        MirTerminatorKind::CleanupReturn { cleanup_chain, .. } => {
            let after = frame.after_cleanups(cleanup_chain, state, report);
            frame.held(block.id, block.terminator.span, &after, report);
        }
        _ => {}
    }
}
