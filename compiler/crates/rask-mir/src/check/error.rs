// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Ownership and borrowing errors the MIR check reports.

use rask_ast::Span;

/// An ownership or borrowing error.
#[derive(Debug, Clone)]
pub struct OwnershipError {
    pub kind: OwnershipErrorKind,
    pub span: Span,
}

/// What keeps a value converted to `any I` on its task.
#[derive(Debug, Clone)]
pub enum BoxedBound {
    /// A `Shared` with the `Local` strategy.
    LocalBox,
    /// A value whose type is declared `@local`, by that type's name.
    Marked(String),
    /// A link.
    Link,
}

/// Why a value was moved instead of copied.
#[derive(Debug, Clone)]
pub enum MoveReason {
    /// The type itself moves: no `@copies`, its size, heap memory, `@resource`.
    Type(rask_check::MoveCause),
    /// A `Link<T>` whose node was deleted. Not a move at all: the pointer stayed
    /// put and the thing it pointed at was freed, so every name for it is dead.
    /// The move checker is only the mechanism that proves it (analysis.fourth-option).
    LinkDeleted,
    /// A `Link<T>` killed by a delete that named no node: `clear`, or a call
    /// to something declared `deleting`. Its node may well be alive, but which
    /// nodes went can't be known from here, so every local link into the rack
    /// is dead (mem.parameters/PM9). Set when the use is itself a second
    /// delete, which `delete_all` replaces (mem.racks/RK25).
    LinkRevoked(Option<crate::check::RevokedBy>),
    /// A `Link<T>` into a rack that moved to another task. The node lives
    /// on over there, but this side can't reach it any more.
    LinkRackLeft,
    /// A `Link<T>` into a rack that was freed, with every node in it.
    LinkRackFreed,
    /// A `Link<T>` into a rack freed when the variable holding it went out
    /// of scope.
    LinkRackOutOfScope,
    /// A `Link<T>` into a rack moved into a container, which then freed an
    /// element taken out at an index or key that may be the rack's.
    LinkElementFreed,
    LinkOwnerDeleted,
    /// A `Link<T>` moved into another name the ordinary way. Nothing was deleted —
    /// links are affine among locals so that two names for one node can't drift
    /// apart, and this is that rule firing, not a use after free.
    LinkMoved,
    /// The binding holds an `Owned` box — `own` allocated it and something has
    /// already consumed it, so a second use is a second free (mem.linear/L3).
    Owned,
}

impl MoveReason {
    /// The value is a `Link<T>` that died without moving: E0328, not E0300.
    pub fn ends_link(&self) -> bool {
        matches!(self, Self::LinkDeleted | Self::LinkRevoked(_) | Self::LinkRackLeft | Self::LinkRackFreed | Self::LinkRackOutOfScope | Self::LinkElementFreed | Self::LinkOwnerDeleted)
    }
}

/// The kind of ownership error.
#[derive(Debug, Clone)]
pub enum OwnershipErrorKind {
    /// Value was moved and can no longer be used.
    UseAfterMove {
        name: String,
        moved_at: Span,
        reason: MoveReason,
    },

    /// Value was moved on some paths but not all (e.g. one `if` branch),
    /// then used after the paths merged. Maybe-moved is treated as moved (O3).
    UseAfterMaybeMove {
        name: String,
        /// One branch's move site.
        moved_at: Span,
        reason: MoveReason,
    },

    /// A closure called after a link it captured died (#2269).
    LinkReaderDead {
        reader: crate::check::LinkReader,
        link: String,
        deleted_at: Span,
        maybe: bool,
        reason: MoveReason,
    },

    /// conc.async/S5: a task that leaves its block names something it only
    /// borrows.
    TaskCapturesBorrow {
        name: String,
        lender: super::Loaner,
    },

    /// mem.closures/CV4: a carrying closure holds a value that can't be
    /// cloned, so the closure itself couldn't be.
    CarriesUncloneable {
        captured: String,
        ty: String,
    },

    /// mem.borrowing/S5: `mut x = value.field` on a non-Copy field — a second,
    /// writable name for storage the source still holds. With `kept`, the
    /// binding took the field out (mem.ownership/O12) of `root`, which can't
    /// give it up.
    MutableFieldView {
        binding: String,
        path: String,
        field_ty: String,
        root: String,
        kept: Option<KeptWhole>,
    },

    /// mem.heap/HP3: `h.u = *n`, with `n` a box `h` holds: the payload
    /// leaves the box only to a write over the place holding it.
    BoxTakenFromPart {
        path: String,
        root: String,
    },

    /// mem.heap/HP3: `drop(h)` with a resource still in the box. Freeing
    /// the box can't consume it; `mut c = *h` takes it out first.
    HeapDropLoses {
        ty: String,
    },

    /// mem.borrowing/S1, S3: a non-Copy field read handed to something that
    /// owns what it holds: `out.items = src.items`, `Bag(items: src.items)`,
    /// `v.push(src.items)`. The read is a view, so the two would be one value
    /// with two owners.
    FieldViewStored {
        into: Sink,
        path: String,
        /// `src` of `src.items`.
        root: String,
        field_ty: String,
        /// `let tmp = src.items` when the view reached the owner under a name
        /// of its own: the name and where it was bound.
        bound: Option<(String, Span)>,
        /// Why `root` can't lose the field, when it is a value a part
        /// could otherwise move out of.
        kept: Option<KeptWhole>,
        /// The view reads a `Heap` whose payload has to be consumed: the
        /// payload's type. Neither a copy nor a move-out is a way out.
        owed: Option<String>,
    },

    /// mem.borrowing/S3: a borrowed parameter, or a view into one, returned.
    BorrowedFieldEscapes {
        /// `self.value`, `p.items`, or just `b` for the whole parameter.
        path: String,
        /// The parameter the path starts at.
        root: String,
        /// The value's type, when the checker that found it knows it.
        field_ty: Option<String>,
        /// Where the parameter is declared, to point at and suggest `take` on.
        declared_at: Span,
        is_mutate: bool,
        /// A closure's parameter: the fix is spelled between the pipes.
        of_closure: bool,
    },

    /// mem.heap/HP3 with mem.linear/L5: `drop(x.field)` on an aggregate's field.
    ///
    /// Storing a box in a field moves it in and the aggregate's release gives it
    /// back. A hand-drop is a second owner, and both of them run.
    /// An `if`/`match` giving a part something else holds on one path and
    /// a value of its own on another (#2736).
    MixedJoin {
        part: String,
        holder: String,
        ty: String,
        part_at: Span,
    },

    DropOfAnOwnedField {
        /// `h.inner`, `direct.inner`.
        path: String,
        /// The aggregate holding it.
        root: String,
        field_ty: String,
    },

    /// mem.borrowing/S3 one level out: a value a container lent, given a
    /// second owner — returned, stored in a field, or built into a tuple,
    /// struct or variant.
    ///
    /// `return index.get(word) ?? Vec.new()` is fresh on one path and the map's
    /// own vector on the other. One name, two owners — freeing it corrupts the
    /// map, not freeing it leaks — so the shape is rejected and the copy is
    /// written down.
    LentValueEscapes {
        /// Where it was going.
        into: Sink,
        /// `index.get(…)`.
        call: String,
        /// The container the value belongs to. Not called `source`:
        /// `thiserror` reads that name as the error cause.
        holder: String,
        /// `Vec` or `Map`.
        lender: String,
        payload_ty: String,
        /// The copying twin, when the container has one (`get_clone`).
        clone_form: Option<String>,
        /// The lookup, which may be lines above the `return`.
        lent_at: Span,
    },

    /// A value that moves, read through a raw pointer (`unsafe *p`) and given
    /// an owner of its own: handed to a `take`, returned, stored, or bound
    /// `mut`. It still lives where `p` points and its owner there frees it,
    /// so the new owner would free it a second time (#2805).
    PointeeTaken {
        /// `pn`, as written.
        pointer: String,
        /// What moves: `*pn` itself, or a part of it (`(*pn).tags`, `m.tags`
        /// with `m` read from `*pn`).
        path: String,
        ty: String,
        into: Sink,
        /// The read, which may be lines above the use.
        read_at: Span,
    },

    /// mem.borrowing/S3 at a `take`: a value a container lent, handed to a
    /// `take self` method or a `take` parameter. `obj.get(k)!.as_array()` gave
    /// the method a value the map still holds, so two owners freed one buffer.
    LentValueGivenAway {
        /// `obj.get(…)`.
        call: String,
        /// The container the value belongs to.
        holder: String,
        /// `Vec` or `Map`.
        lender: String,
        payload_ty: String,
        /// The method or function whose `take` it reaches.
        method: String,
        /// The copying twin, when the container has one (`get_clone`).
        clone_form: Option<String>,
    },

    /// mem.borrowing/E4, S5: `mut x = collection[key]` (or a lookup or pick)
    /// on an element that isn't Copy. The binding would be a second writable
    /// name for storage the collection still owns.
    MutableElementView {
        binding: String,
        elem_ty: String,
        /// `rows[…]`, `rows.get(…)`: the read that lent the element.
        call: String,
    },

    /// mem.ownership/O11: a `const` can't be given away.
    ///
    /// Every function in the program reads the same const, so no one of them
    /// owns it. Tracking a consume as a move made the error land at the next
    /// read *in that function* and vanish entirely in a function that didn't
    /// read it again — the same line was an error in one body and fine in the
    /// next (#1079). A Copy const never reaches here: a scalar, a `string` or a
    /// small struct is copied into the `take`, under PM6b.
    ConsumeConst {
        name: String,
        /// What the value was being handed to, when it has a name.
        sink: Option<String>,
    },

    /// mem.linear/L1–L6 with mem.parameters/PM1: a parameter the caller only
    /// lent out can't be given away.
    ///
    /// A parameter without `take` is a borrow — the caller keeps the value and
    /// goes on using it. The body used to treat it as owned, so it could be fed
    /// straight to a `take` parameter or a `take self` method with nothing said.
    /// For a `@resource` that's a double-close the caller can't see; for a plain
    /// value it's a use of something already given away.
    ConsumeBorrowedParam {
        name: String,
        /// The parameter's declaration, to point at and to suggest `take` on.
        declared_at: Span,
        /// `mutate` reads differently from a plain borrow: it's exclusive access,
        /// which is still not ownership.
        is_mutate: bool,
        /// What the value was being handed to, when it has a name.
        sink: Option<String>,
        /// A closure's parameter: the fix is spelled between the pipes.
        of_closure: bool,
        /// Its declared type is Cloneable: handing on a copy is the fix.
        cloneable: bool,
        /// `take` on the declaration wouldn't fix it: the give-away runs
        /// again in one call (a loop), so the second pass would find the
        /// value gone, or it sits in a closure, which can't give away what
        /// it captured.
        only_a_copy: bool,
    },

    /// mem.parameters/PM2 with PM6: a `mutate` parameter consumed and not
    /// replaced.
    ///
    /// `mutate` is exclusive access, so taking the value out and writing a
    /// replacement back is the point of the mode — `out.push(b.build()); b =
    /// StringBuilder.new()`. What it isn't is a way to give the value away: PM2
    /// promises the caller their value is still there when the call returns, and
    /// nothing checked that anything was put back.
    MutateParamLeftEmpty {
        name: String,
        /// Where it was consumed.
        consumed_at: Span,
        /// The parameter's declaration.
        declared_at: Span,
        /// True when only *some* paths consumed it — the message differs, and so
        /// does the fix.
        maybe: bool,
        /// The `try` whose early return is the exit that leaves it empty.
        early: Option<Span>,
    },

    /// S1, S5: `p.f` written over while `name`, a view of it, is read again
    /// afterwards.
    ViewOutlivedReplace {
        name: String,
        path: String,
        /// Where the view was bound.
        viewed_at: Span,
        /// The read of the view after the write: what makes the write wrong.
        read_at: Span,
        /// The view is a payload: one a pattern bound out of `path`
        /// (`Running(job)`), or a box's (`let c = *hb`). There's no field of
        /// its own to read out and refill.
        payload: bool,
        /// The view is of an element (`rows[i]`, `rows.get(i)!`, a pick),
        /// and the write reaches some element of the same collection.
        element: bool,
        /// The variable holding `path` freed or given away whole
        /// (`discard b`, `keep.push(b)`) rather than `path` written over.
        given: Option<crate::check::views::Gone>,
    },

    /// mem.ownership/O12, O13: a part moved out of a value read, or the
    /// value used whole, before the part is assigned again.
    PartMissing {
        path: String,
        root: String,
        whole: bool,
        moved_at: Span,
        into: Option<Sink>,
        kept: bool,
        reader: Option<String>,
        when: MovedWhen,
        /// The pattern's name for `path` (`a` for `p.a`).
        named: Option<String>,
        /// Written into, not read: `o.a.n = 5` with `o.a` moved out.
        write: bool,
    },

    /// conc.sync/SH7: a task-local `Shared` captured by a task block.
    LocalSharedSent {
        name: String,
    },

    /// mem.resources/RL1: a value whose type, or a type inside it, is
    /// declared `@local`, captured by a task block.
    LocalValueSent {
        name: String,
        /// The variable's type as written.
        ty: String,
        /// The `@local` type.
        marked: String,
    },

    /// type.interfaces/TR17: a value that can't cross tasks converted to a
    /// plain `any I`, which can.
    TaskBoundBoxed {
        /// The interface, as the program names it.
        interface: String,
        /// The value's type as written.
        ty: String,
        why: BoxedBound,
    },

    /// type.interfaces/TR19: a value that has to be consumed converted to an
    /// `any I`, whose release would drop it unconsumed.
    LinearBoxed {
        /// The interface, as the program names it.
        interface: String,
        /// The value's type as written.
        ty: String,
        /// A `take self` method of the interface: declared `@resource`, the
        /// box would be consumed by it (TR20).
        consumer: Option<String>,
    },

    /// conc.async/B4: two arguments a callee may use at the same time conflict.
    ParallelArgsConflict {
        what: String,
        other_span: Span,
    },

    /// mem.racks/RK16: a borrowing task, or the code beside it, shares a rack
    /// with the other side and writes through a link or a rack, or stores a link.
    SharedGraphWrite {
        what: String,
        /// The code beside the task frees the rack.
        freed: bool,
    },

    /// mem.racks/RK20: a function a `Staged` buffer keeps captured a link or a
    /// `Local` box.
    StagedFnHoldsLink,

    /// conc.async/B2: a borrowing task, or the code before its join, writes a
    /// place the other side touches.
    SideConflict {
        name: String,
        /// The other side writes it too, rather than only reading.
        other_writes: bool,
        other_span: Span,
    },

    /// conc.async/B3: a borrowing task and the code beside it each name
    /// something that has to stay on one thread.
    SideTaskBound {
        name: String,
        other: String,
        other_span: Span,
        /// One of them is a function value the checker can't see into.
        function_value: bool,
    },

    /// mem.ownership/T2: a value carrying a `Link` captured by a task block.
    /// A link is a node's address; two tasks holding it would both write the
    /// node.
    LinkSent {
        name: String,
        /// The captured value's type, for the message.
        ty: String,
        /// The value is a link itself rather than something holding one.
        bare_link: bool,
    },

    /// analysis.fourth-option: a link that would outlive the rack it points into.
    ///
    /// A link is a pointer to a node, and the nodes live in the rack. When the
    /// rack dies the node goes with it, so a link that escapes the rack's scope
    /// is dangling — with nothing deleted, so the use-after-delete rule never
    /// looks at it. A link is Copy and escapes freely, which is the point of a
    /// link and also exactly what block-scoped borrowing exists to stop.
    LinkOutlivesRack {
        link: String,
        /// The rack, when this body declared it.
        rack: String,
        /// How it escapes — a return, or an assignment into a longer-lived name.
        via: LinkEscape,
        /// The escaping name is a *container* holding links rather than a link:
        /// `v.push(n)` then `return v`. Same dangle, different sentence.
        carried: bool,
    },

    /// analysis.fourth-option: a node written through a link whose rack this
    /// body may only read.
    ///
    /// A link is an access path into a rack, not a permission of its own, so the
    /// write is checked against the rack — the same rule `Handle` has, where
    /// `scene.nodes[h].f = x` needs `mutate scene`. Exempting links let
    /// `func combat_round(world: Rack<Entity>) { t.health -= e.damage }` mutate
    /// every node behind a signature promising the rack was only read.
    NodeWriteNeedsWritableRack {
        link: String,
        /// The rack, when this body can name it. `None` when the link came in as
        /// a parameter and no writable rack parameter came with it.
        rack: Option<String>,
        /// The link is a closure's parameter, which `for_each` and friends
        /// can't hand over as `mutate`.
        of_closure: bool,
        /// The parameter the view was lent as, when `link` is a copy of it
        /// (`let p = o`).
        lent_as: Option<String>,
    },

    /// analysis.fourth-option: an unnamed delete through a parameter that didn't
    /// declare `deleting`. The caller was never told its links could die here.
    UndeclaredDelete {
        param: String,
        operation: String,
    },

    /// A binding that holds a resource the field walk could not name — inside a
    /// `Vec`, a `Map`, an optional, a tuple, an enum payload. The obligation falls
    /// back to the whole binding, and `where_` says which shape forced that so the
    /// root-named error doesn't read like a bug.
    ResourceNotConsumedOpaque {
        name: String,
        where_: String,
    },

    /// mem.linear/L1: assigning over a linear binding that still holds a
    /// value nobody consumed.
    LinearOverwritten {
        name: String,
        /// As in `ResourceNotConsumed`.
        consume: Vec<String>,
        /// The link or element `name` is reached through: the old value
        /// can't be moved out of it, so no order of statements fixes this.
        through: Option<crate::Through>,
        /// `name` is a box's payload: `mut old = *h` moves it out.
        payload: bool,
    },

    /// Resource type not consumed before scope exit.
    ResourceNotConsumed {
        name: String,
        /// The calls that consume it, as the fix should spell them
        /// (`file.close()`, `drop(frame)`). Empty when nothing does.
        consume: Vec<String>,
        /// Owed on some paths only: a branch consumed it and another didn't.
        maybe: bool,
    },

    /// H1: a resource-typed value produced by an expression statement is
    /// never bound to anything, so it's dropped unconsumed the instant it's
    /// produced (e.g. `spawn { ... }` with no `let`).
    ResourceDiscardedAsStatement {
        type_name: String,
    },

    /// mem.linear/L1 for an `Owned<T>` local: `own` allocated and nothing
    /// consumed it. Kept apart from `ResourceNotConsumed` because the fix is
    /// `drop(name)`, not `.close()`.
    OwnedNotConsumed {
        name: String,
    },

    /// mem.linear/L1 on the error path: a `try` after a resource is acquired
    /// and before it is committed. If the call fails, the error leaves the
    /// function and the resource is never consumed.
    ResourceLeaksOnTry {
        name: String,
        /// Where the resource was acquired.
        acquired_at: Span,
        consume: Vec<String>,
        /// A borrowing task's handle: `ensure` would make the task carry
        /// what it borrows, so the fix is to join before anything can exit.
        borrows: bool,
    },

    /// mem.linear/L1 on an early exit for a value nothing names yet: a
    /// resource argument made before a later argument's `try`, or a literal
    /// holding a resource with a `try`, `return` or `break` in a field after it.
    UnnamedLeaksEarly {
        type_name: String,
        /// Where the value was made.
        made_at: Span,
        /// Left by a failing `try`; otherwise by `return`/`break`/`continue`.
        on_try: bool,
    },

    /// mem.linear/L7: a statement stands between acquiring a linear value and
    /// committing its cleanup. Every `try` in that window was already an error
    /// (ResourceLeaksOnTry); a panic is the exit nothing in the source marks,
    /// and there is no destructor behind it, so the window has to be empty.
    ResourceCommitDeferred {
        name: String,
        /// Where the resource was acquired.
        acquired_at: Span,
        consume: Vec<String>,
    },

    /// mem.linear/L4: an `ensure` in the commit window whose body doesn't
    /// consume the resource — `ensure c.peek()` reads it and commits nothing.
    EnsureConsumesNothing {
        name: String,
        /// Where the resource was acquired.
        acquired_at: Span,
        consume: Vec<String>,
    },

    /// A closure that outlives its frame would carry a linear value into an
    /// environment that can never consume it: the body may not give a
    /// capture away (mem.closures/CM4), and nothing else ever will.
    LinearCaptureCarried {
        name: String,
        ty: Option<String>,
    },

    /// A `Heap` read out of an aggregate this frame owns was given away. The
    /// aggregate's release frees it too: `if (*first).next? as n { drop(n) }`
    /// freed the block twice.
    GiveAwayHeldPart {
        name: String,
        /// The place `name` reads, rendered: `(*first).next`.
        from: String,
        /// The `? as` or pattern that bound it.
        bound_at: Span,
        sink: Option<String>,
        /// `from` is an optional slot that `take` can empty.
        takeable: bool,
    },

    /// The place a held part reads was given away, moved, replaced or
    /// resized while the part was still live: `if (*first).next? as n {
    /// drop(first); use(n) }` read a freed box.
    PartOwnerChanged {
        /// The place being changed, rendered: `first`, `s.next`.
        owner: String,
        /// "give away", "move", "replace", or the resizing method.
        operation: String,
        part: String,
        /// What `part` reads, rendered: `(*first).next`.
        from: String,
        part_at: Span,
    },

    /// A part matched out of a borrowed value was given away. `match s {
    /// Full(c) => close(c) }` with `s` only lent: `c` is the caller's too,
    /// so consuming it closes a handle they still hold.
    ConsumeBorrowedPart {
        name: String,
        /// The borrowed value the pattern took `name` out of.
        from: String,
        /// The scrutinee of the match that bound it.
        matched_at: Span,
        /// `from` is a `mutate` parameter rather than a borrowed one.
        is_mutate: bool,
        sink: Option<String>,
    },

    /// A resource read out of a place the frame doesn't own and handed on:
    /// `s.c.close()` with `s` borrowed, `v[0].close()`, `link.c.close()`,
    /// `return s.c`. Whoever owns the place still holds the resource and
    /// closes it again (#2217).
    ConsumeLentPart {
        /// The place as written: `s.c`, `v[0]`.
        path: String,
        place: LentPlace,
        /// The callee that took it, when it has a name.
        sink: Option<String>,
        returned: bool,
    },

    /// ctrl.loops/LP6: a value-mode loop's element given away. The loop lends
    /// each element; the collection still holds it.
    ConsumeLoopItem {
        name: String,
        /// The collection or sequence the loop walks.
        from: String,
        /// `from` is a sequence: its yield lends the item for one call.
        by_sequence: bool,
        /// The `for` statement.
        loop_at: Span,
        sink: Option<String>,
    },

    /// A `with` binding given away. The block reaches into its source; the
    /// source still holds the value when the block ends.
    ConsumeWithBinding {
        name: String,
        /// What the `with` reads: `s` for `s.write()`.
        from: String,
        /// The `with` source expression.
        with_at: Span,
        sink: Option<String>,
    },

    /// A closure body gave away something it captured (mem.closures/CM4).
    ///
    /// The parameter version of this is `ConsumeBorrowedParam` (#804). What
    /// makes the closure version worse is that nothing bounds how many times
    /// a closure runs, so one consume in the body is any number of consumes
    /// at runtime.
    ConsumeBorrowedCapture {
        name: String,
        /// Where the closure literal is.
        closure_at: Span,
        /// The capture's type, for the fix.
        ty: Option<String>,
        /// Linear, so a copy is no way out.
        linear: bool,
    },

    /// A closure returns a non-Copy capture, or a part of one. The body may
    /// not give a capture away (`mem.closures/CM4`): every call would hand
    /// out the same value again.
    BorrowedCaptureEscapes {
        /// `b`, `b.items`.
        path: String,
        /// The captured variable the path starts at.
        root: String,
        ty: String,
        /// Where the closure is.
        closure_at: Span,
    },

    /// A place an `ensure` still needs was given away while the ensure was
    /// scheduled to run (ctrl.ensure/C6).
    EnsureReadsMoved {
        name: String,
        why: EnsureHold,
        ensure_at: Span,
    },

    /// C4: an ensured resource is consumed on some paths but not all, and the
    /// paths merge before scope exit. Which cleanup runs would depend on hidden
    /// runtime state, so it's a compile error (ctrl.ensure/C3–C4).
    EnsureMaybeConsumed {
        name: String,
        /// Where the ensure was scheduled.
        ensure_at: Span,
        /// One branch's consumption site.
        consumed_at: Span,
    },


    /// Structural mutation inside `with` block on non-pool collection (W2).
    WithBlockStructuralMutation {
        collection: String,
        operation: String,
        /// The callee that would do it, when the change is a parameter the
        /// callee resizes rather than a method on the held name itself.
        via: Option<String>,
        binding_span: Span,
    },

    /// RK1 with W2/LP14: the rack node a `with` or `for mutate` holds a
    /// place in, deleted while it does.
    HeldNodeDeleted {
        /// The held source as written: `a.items`.
        collection: String,
        /// The link that names the node: `a`.
        link: String,
        /// The `with` binding or the loop.
        holder_span: Span,
        in_loop: bool,
    },

    /// RK15 with W2/LP14: a delete that removes the container entry a
    /// `with`, a `for mutate` or a call holds in place.
    HeldEntryRemoved {
        /// The held collection as written: `v`.
        collection: String,
        /// The name bound to the entry, when there is one.
        binding: Option<String>,
        /// The `with` binding, the loop, or the `mutate v[i]` argument.
        holder_span: Span,
        holder: crate::check::EntryHolder,
    },

    /// mem.unsafe/PT3: a pointer used after what it points into changed
    /// size, moved, was replaced, or went out of scope.
    PointerDangles {
        name: String,
        pointee: String,
        loss: PointerLoss,
        lost_at: Span,
        /// A `[T]`'s pointer, not one the program took (type.arrays/AR5).
        view: bool,
    },

    /// mem.unsafe/PT2: a pointer into this frame going somewhere that
    /// outlives what it points into.
    PointerEscapes {
        pointee: String,
        into: PointerSink,
        /// A `[T]`'s pointer, not one the program took (type.arrays/AR4).
        view: bool,
    },

    /// mem.unsafe/PT4: a write through a pointer into something a `with` or
    /// `for mutate` holds a place in.
    PointerWriteUnderView {
        pointee: String,
        holder_span: Span,
        in_loop: bool,
    },

    /// mem.unsafe/PT8: `init` of a value that owns something, through a
    /// pointer to a variable that holds a live one.
    InitOverLive {
        pointee: String,
    },

    /// arrays/AR8: a call writes an array through a `mutate` argument while
    /// another argument views it from inside a struct or tuple, or a closure
    /// argument may change it.
    ArgReadsWritten {
        written: String,
        reader: Option<String>,
        closure: bool,
    },

    /// LP14: structural mutation during `for mutate`
    ForMutateStructuralMutation {
        collection: String,
        operation: String,
        /// As in `WithBlockStructuralMutation`.
        via: Option<String>,
        loop_span: Span,
        /// `for` or `for mutate`, as written.
        loop_form: &'static str,
    },

    /// LP16: passing `for mutate` item to `take` parameter
    ForMutateTakeItem {
        item: String,
        collection: String,
        loop_span: Span,
    },

    /// A value read after `discard x` or `drop(x)` spent it.
    UseAfterFree {
        name: String,
        freed_at: Span,
        by: crate::FreedBy,
    },

    /// SL2 / MC3: a closure that points at what it captured outlives one of
    /// those. `points_at` is the local it points at, when a local's block is
    /// what limits it; otherwise the limit is a borrow it captured.
    ScopeLimitedClosureEscapes {
        name: String,
        points_at: Option<String>,
        via: ClosureEscape,
        limiter: Limiter,
    },

    /// MC1 / S5: `changed` written, resized or lent `mutate` while `holder`,
    /// a closure or sequence that reads it where it lives, is still used.
    /// `in_body`: the change is in a `for` loop's body, which the sequence
    /// runs once per item.
    PointedAtChanged {
        changed: String,
        holder: Option<String>,
        in_body: bool,
    },

    /// MC1 / MC3: `given` handed to a new owner, or freed (`freed`), while
    /// `holder`, a closure or sequence that reads it where it lives, is
    /// still used.
    PointedAtGiven {
        given: String,
        freed: bool,
        holder: Option<String>,
    },

    /// A spawned task writes a capture nothing reads back. The task works on a
    /// copy that dies with it, so the write goes nowhere.
    TaskWriteLost {
        name: String,
        /// The task block.
        spawn_span: Span,
    },

    /// MC2: a variable a live closure captures mutably, touched by something
    /// else. `holder` is the closure's binding, `second_closure` says whether
    /// the thing touching it is another closure capturing the same variable.
    MutableCaptureConflict {
        name: String,
        holder: String,
        /// Where the capturing closure was written.
        captured_at: Span,
        second_closure: bool,
        /// The holder is what a call lent the variable `mutate` answered.
        lent_by_call: bool,
    },

    /// ER43: a wildcard pattern would silently drop a transitively-linear value.
    /// Either the whole scrutinee is linear and `_` discards it, or a pattern
    /// position inside a destructure (variant payload, struct field, tuple
    /// element) is linear and the user wrote `_` there.
    LinearWildcardDiscard {
        /// Where the discard happens (whole scrutinee vs nested field).
        position: LinearDiscardPosition,
        /// The transitively-linear type that would be dropped.
        type_name: String,
    },

    /// ctrl.flow/CF37: a resource bound by a test with another test after it
    /// in the `&&` chain; when that test fails, nothing can consume it.
    ResourceBoundMidChain {
        name: String,
        type_name: String,
        /// The test right after the binding.
        next_test: Span,
    },

    /// conc.sync/SH9: a generic body `take`s a `Shared<T>`, and this call
    /// fixes `T` to a value that isn't consumed exactly once.
    TakeInGenericInstance {
        /// Generic functions from the call down to the one that takes.
        chain: Vec<String>,
        param: String,
        type_arg: String,
        take_at: Span,
    },

    /// type.interfaces/TR18 per instantiation: a generic body assigns a whole
    /// `mutate x: T`, and this call makes `T` an `any I` the caller lent.
    ReplaceLentInGenericInstance {
        chain: Vec<String>,
        param: String,
        /// `any Src`.
        ty: String,
        at: Span,
    },

    /// type.interfaces/TR11 per instantiation: a generic body clones a `T`,
    /// or copies a container's elements, and this call makes them hold an
    /// `any I` box or a handle with no `clone`.
    CopyHandleInGenericInstance {
        chain: Vec<String>,
        /// `clone`, or the element-copying method.
        method: String,
        /// What gets copied, here.
        ty: String,
        handle: String,
        kind: crate::CopiedKind,
        at: Span,
    },

    /// conc.async/S5 per instantiation: a leaving task in a generic body reads
    /// a borrowed `x: T`, and this call makes `T` a type that moves.
    TaskBorrowInGenericInstance {
        chain: Vec<String>,
        name: String,
        lender: super::Loaner,
        type_arg: String,
        read_at: Span,
    },

    /// mem.resources/RC5 per instantiation: a generic body calls a method that
    /// drops or copies elements of a `Vec<T>`/`Map`, and this call makes `T`
    /// linear.
    ElementLostInGenericInstance {
        chain: Vec<String>,
        param: String,
        type_arg: String,
        method: String,
        kind: rask_ast::decl::ElementLoss,
        holder: crate::LossHolder,
        at: Span,
    },

    /// mem.linear/L1–L2 per instantiation (#1366): a generic body that is fine
    /// for an ordinary `T` drops or reuses one, and this call makes `T` linear.
    /// Reported at the call, since the call is what made it wrong.
    LinearInGenericInstance {
        /// Generic functions from the call down to the one with the problem.
        chain: Vec<String>,
        /// `T = Conn`.
        type_args: String,
        /// What re-checking the body found, and where in the body.
        inner: Box<OwnershipErrorKind>,
        inner_span: Span,
    },

    /// mem.value/CP5 per instantiation (#2518): a generic body uses a value
    /// again after handing it on, fine where its type copies (`Pair<T>` at
    /// `T = i32`), and this call makes it one over 16 bytes, which moves.
    /// Reported at the call, since the call is what made it wrong.
    MovesInGenericInstance {
        /// Generic functions from the call down to the one with the problem.
        chain: Vec<String>,
        /// `T = i128`.
        type_args: String,
        /// What re-checking the body found, and where in the body.
        inner: Box<OwnershipErrorKind>,
        inner_span: Span,
    },
}

/// Where a resource handed on by `ConsumeLentPart` still lives.
#[derive(Debug, Clone)]
pub enum LentPlace {
    /// Inside parameter `root`, which isn't declared `take`.
    Param { root: String, declared_at: Span, is_mutate: bool, of_closure: bool },
    /// Inside `root`, a capture of the closure built at `closure_at`.
    Capture { root: String, closure_at: Span },
    /// Inside module const `root`.
    Const { root: String },
    /// Inside loop item `root`, which `collection` still holds.
    LoopItem { root: String, collection: String, loop_at: Span },
    /// Inside `root`, the element a `with` at `with_at` binds, which
    /// `collection` still holds.
    With { root: String, collection: String, with_at: Span },
    /// Inside `root`, a part matched out of borrowed `from`.
    Part { root: String, from: String, matched_at: Span, is_mutate: bool },
    /// An element of `container`, or inside one.
    Element { container: String, kind: Holds },
    /// Inside the rack node `link` points at.
    Node { link: String },
}

/// What kind of thing holds an element, which decides how it comes out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Holds {
    Vec,
    Map,
    Rack,
    Shared,
    /// A fixed array, which frees each element whole and can't give one up.
    Array,
    /// Not known from the container's type.
    Other,
}

impl Holds {
    pub fn of(ty: Option<&crate::MirType>) -> Holds {
        use crate::types::ContainerKind as K;
        match ty {
            Some(crate::MirType::Container(K::Vec)) => Holds::Vec,
            Some(crate::MirType::Container(K::Map)) => Holds::Map,
            Some(crate::MirType::Container(K::Rack(_))) => Holds::Rack,
            Some(crate::MirType::Container(K::Handle(r))) if rask_stdlib::handles::SHARED_RELEASES.contains(r) => {
                Holds::Shared
            }
            Some(crate::MirType::Array { .. }) => Holds::Array,
            _ => Holds::Other,
        }
    }
}

/// Where a value is handed: every place it gets a new holder. The ownership
/// pass asks one question at each (`check_flow`), and the messages name the
/// destination from this.
#[derive(Debug, Clone)]
pub enum Sink {
    /// `return …`, or a closure's result.
    Return,
    /// `out.items = …`, `v = …`: the place rendered, and the binding it
    /// belongs to.
    Place { place: String, root: String },
    /// `Bag(items: …)`.
    StructField { ty: String, field: String },
    /// `(…, 1)` or `[…]`.
    Element,
    /// `Shape.One(…)`.
    Payload { variant: String },
    /// `Heap(…)`.
    Heap,
    /// A `take` parameter: `eat(…)`, `out.push(…)`, a channel send.
    TakeArg { callee: String },
    /// A closure that outlives its frame, carrying the value (mem.closures/CM2).
    Closure,
    /// An `any I` box, which owns what it is made from (type.interfaces/TR10).
    Boxed { interface: String },
    /// The value of a `with` block, which outlives the binding it reads.
    WithValue { binding: String },
}

/// Why a field can't move out of the value it was read from, so the read
/// stays a view (mem.ownership/O14, O15).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum KeptWhole {
    /// A parameter without a mode: the caller still owns it.
    Borrowed,
    /// A `mutate` parameter: the caller gets it back whole.
    Mutate,
    /// A part a pattern read out of `from`, a borrowed parameter.
    PartOf { from: String },
    /// A loop's item, an element `collection` still holds.
    LoopItem { collection: String },
    /// The element a `with` binds, which `collection` still holds.
    WithItem { collection: String },
    /// A closure's capture.
    Capture,
    /// A `@resource`, outside its own `take self` methods.
    Resource { ty: String },
    /// What a `Heap` holds.
    Heap,
    /// What a `Heap` holds, a value that has to be consumed: `ty` names it.
    /// Nothing takes it back out of the box (mem.heap), so it can't be used up.
    HeapResource { ty: String },
    /// A node a link reaches: the rack owns it for its whole life.
    Node,
    /// Anything else this frame doesn't own outright.
    Other,
}

/// What happened to the value a pointer points into (mem.unsafe/PT3).
#[derive(Debug, Clone, PartialEq)]
pub enum PointerLoss {
    /// It changed size, so its buffer may have moved: `push`, or a call that
    /// resizes it through a `mutate` parameter (`via` names that call).
    Resized { operation: String, via: Option<String> },
    /// It was moved or consumed.
    Moved,
    /// An assignment replaced it, freeing what it held.
    Replaced,
    /// Its block ended.
    OutOfScope,
    /// Its elements were written under a `[T]` (type.arrays/AR5).
    Written,
}

/// Where a pointer into this frame was going (mem.unsafe/PT2).
#[derive(Debug, Clone)]
pub enum PointerSink {
    /// Out of the function.
    Return,
    /// Into a place the caller can see: a field of a parameter, a `mutate`
    /// parameter.
    Place(String),
    /// Into a task, as this capture.
    Task(String),
    /// To another task, through a channel.
    Sent,
}

/// How a link escapes its rack's scope. Drives the E0379 copy.
#[derive(Debug, Clone)]
pub enum LinkEscape {
    /// `return n` where the rack is a local of this function.
    Return,
    /// Assigned into a name declared in an outer scope.
    Assignment { target: String },
}

/// Where a linear-wildcard discard occurred. Drives the ER43 diagnostic copy.
#[derive(Debug, Clone)]
pub enum LinearDiscardPosition {
    /// Top-level wildcard arm: `match r { _ => ... }` where `r` is linear.
    Scrutinee,
    /// Field inside a destructured variant or struct pattern.
    Field {
        /// Constructor or struct name (e.g. `FileError.ReadFailed`, `Wrapper`).
        constructor: String,
        /// Field name when known (struct patterns, named variant fields).
        /// Constructor patterns use the positional index instead.
        field: Option<String>,
        /// Positional index for tuple-style payloads.
        index: Option<usize>,
    },
    /// A variant tested by its bare name, which leaves its payload unnamed:
    /// `Open` against an `Open(Conn)`.
    Unnamed {
        variant: String,
        /// Which payload field is linear, of how many.
        index: usize,
        arity: usize,
    },
    /// A type test with no binding on a `T or E`: `File => {}`.
    TypeTest { name: String },
}

/// Why a place an `ensure` holds on to can't be given away (ctrl.ensure/C6).
#[derive(Debug, Clone, PartialEq)]
pub enum EnsureHold {
    /// The cleanup reads it.
    Reads,
    /// It is part of what the cleanup consumes, named here.
    PartOf(String),
    /// The cleanup also consumes this other binding, which cancelling would
    /// leave alone.
    AlsoCleans(String),
    /// Another cleanup, which runs first, consumes it too.
    CleanedTwice,
}

/// When a part was moved out, as seen from a read that finds it missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MovedWhen {
    /// On every path to the read.
    Always,
    /// On some path to the read, not all.
    OnePath,
    /// Later in a loop's body: on the pass before this one.
    EarlierPass,
}

/// How a closure limited to a variable gets past it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClosureEscape {
    /// A `return`, past every variable of the frame.
    Return,
    /// Stored in a variable that outlives the block it points into.
    Block,
    /// Stored in a `mutate` parameter: the caller's variable, which outlives
    /// the call.
    Caller,
    /// Carried by a task whose handle leaves its block, or sent on a channel:
    /// another task may run it after this frame is gone (CV3, conc.async/S5).
    Task,
    /// Passed to a parameter declared `take`: the callee keeps it and may
    /// send it anywhere, past this frame.
    Taken,
    /// Stored in a sync box's payload: every handle to the box reaches it,
    /// past this frame.
    Boxed,
}

/// What the variable limiting a closure is to this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Limiter {
    /// One of its own, freed by it.
    Own,
    /// A parameter lent for the call.
    Lent,
    /// A closure parameter lent for the call: the value is its clone, which
    /// points wherever it does, maybe into the caller's frame (CV2).
    LentClosure,
}
