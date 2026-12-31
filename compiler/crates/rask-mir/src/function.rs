// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! MIR function representation - control-flow graph of basic blocks.

use crate::{MirStmt, MirTerminator, MirType};

/// A part moved out by a read (`MirFunction::field_moves`).
#[derive(Debug, Clone)]
pub struct FieldMove {
    /// The field as written: `p.names`.
    pub path: String,
    pub at: rask_ast::Span,
    /// A later statement of the same list puts a new value in
    /// (`let old = p.f; p.f = …`), so the slot is never left empty past it.
    /// A `take self` call on a handle field leaves it empty for good.
    pub refilled: bool,
    /// `mut body = req.body`: the field as the binding would have viewed it,
    /// named. Only a value the frame owns outright gives a part up this
    /// way; a refill pairing (`let old = p.f`, then `p.f = …`) leaves this
    /// `None`.
    pub bound: Option<crate::View>,
    /// `rest = *next`, `h.t = *n`: a box this frame doesn't own outright
    /// gives its payload up only to the assignment that writes over the
    /// box, which the ownership check confirms.
    pub walk: bool,
}

/// An `if`/`match` whose value is a part something else still holds on
/// one path (`c[0]`) and a value of its own on another (`mk(7)`): a name
/// for it would borrow on one path and own on the other.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MixedJoin {
    /// The part one arm reads, `c[0]`, and what holds it, `c`.
    pub part: String,
    pub holder: String,
    pub ty: String,
    pub part_at: rask_ast::Span,
    /// The whole `if`/`match`.
    pub at: rask_ast::Span,
}

/// A linear part a pattern matched without naming it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DroppedPart {
    pub position: DropPosition,
    /// The part's type, for messages.
    pub ty: String,
    pub at: rask_ast::Span,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DropPosition {
    /// `_` over the whole value, or over a tuple element.
    Whole,
    /// `_` in a variant's or struct's field, or a field a `..` leaves out.
    Field { constructor: String, field: Option<String>, index: Option<usize> },
    /// A variant tested by its bare name: `Open` against `Open(Conn)`.
    Unnamed { variant: String, index: usize, arity: usize },
    /// A type test with no binding on a `T or E`: `File => {}`.
    TypeTest { name: String },
}

/// A resource bound by a test that has another test after it in an `&&`
/// chain. Where the later test fails, the else can't see the name, so
/// nothing could consume what it holds.
#[derive(Debug, Clone)]
pub struct ChainBinding {
    pub local: LocalId,
    /// The binding's type, for messages.
    pub ty: String,
    /// The test that bound it.
    pub at: rask_ast::Span,
    /// The test right after it.
    pub next_test: rask_ast::Span,
}

/// Which generic body a function is a copy of, and at what types.
#[derive(Debug, Clone)]
pub struct InstanceOf {
    /// The declaration's name, as the user wrote it.
    pub generic: String,
    /// `T = Conn`, for messages.
    pub type_args: String,
    /// Some type argument holds a value that must be consumed. The body
    /// was checked for ordinary types; this copy can break it.
    pub linear: bool,
    /// Calls that drop or copy an element of a container whose elements
    /// must be consumed here (mem.resources/RC5). The checker allows them in
    /// the generic body, where `T` is no resource.
    pub element_losses: Vec<ElementLoss>,
    /// Type parameters that are not values consumed exactly once here, with
    /// what they are.
    pub plain_params: Vec<(String, String)>,
    /// `take` on a `Shared<T>` where `T` is one of `plain_params`
    /// (conc.sync/SH9): it empties a box other handles may still read.
    pub plain_takes: Vec<PlainTake>,
    /// `x = v` on a `mutate x: T` where `T` is an `any I` here
    /// (type.interfaces/TR18): the caller lent a value of its own type.
    pub lent_replacements: Vec<LentReplacement>,
    /// A copy of an `any I` box or a handle with no `clone`, where the type
    /// is one this copy chose (type.interfaces/TR11): the checker passed the
    /// generic body, where `T` clones.
    pub handle_copies: Vec<HandleCopy>,
}

/// `x.clone()` or `v.chunks(n)` that copies a value with no `clone` here.
#[derive(Debug, Clone)]
pub struct HandleCopy {
    /// `clone`, or the element-copying method.
    pub method: String,
    /// The receiver's type here.
    pub ty: String,
    /// The handle inside it, or the value itself.
    pub handle: String,
    pub kind: CopiedKind,
    pub at: rask_ast::Span,
}

/// Why the value a `HandleCopy` names can't be copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopiedKind {
    /// An `any I` box: a copy would share the boxed value.
    Boxed,
    /// A handle the runtime frees: both copies would free it.
    Freed,
    /// A value consumed exactly once, a `@resource` or something holding
    /// one: both copies would be consumed, so it would be closed twice
    /// (#2552).
    Linear,
}

#[derive(Debug, Clone)]
pub struct LentReplacement {
    pub param: String,
    /// `any Src`.
    pub ty: String,
    pub at: rask_ast::Span,
}

#[derive(Debug, Clone)]
pub struct PlainTake {
    pub param: String,
    pub type_arg: String,
    pub at: rask_ast::Span,
}

/// `v.clear()` (drops) or `v.get(i)` (copies) on a container of resources.
#[derive(Debug, Clone)]
pub struct ElementLoss {
    pub method: String,
    pub kind: rask_ast::decl::ElementLoss,
    /// What holds the lost value.
    pub holder: LossHolder,
    /// The type parameter, with what it is here, that put the lost value in.
    pub param: Option<(String, String)>,
    pub at: rask_ast::Span,
}

/// What spent a value by hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FreedBy {
    Discard,
    Drop,
}

/// What a generic copy frees along with the value it must consume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LossHolder {
    /// A container's elements: `v.clear()`, `discard v`.
    Container,
    /// A `Heap` block, freed by `drop(h)` or `discard h`. Nothing takes its
    /// value back out, so the fix differs from a container's.
    Heap,
    /// The value itself, thrown away by `discard t`.
    Itself,
}

/// One resource field a linear variable owes: `p.b` of a `Pair` holding
/// two connections.
#[derive(Debug, Clone)]
pub struct FieldDebt {
    pub owner: LocalId,
    /// Field indices from the variable down to the resource.
    pub path: Vec<u32>,
    /// The path as written, for messages: `p.b`.
    pub shown: String,
    /// The type owed at the end of the path, for messages.
    pub ty: String,
    /// The tags under which the part, an optional or an enum, holds
    /// nothing: the `none` arm of `match p.c` owes nothing.
    pub empty_tags: Vec<u64>,
    /// The one payload this debt is, when the part is an optional, a
    /// result or an enum: `p.c: Conn?` owes its `Conn`, and `Conn as c`
    /// in `match p.c` pays it. A variant holding two resources owes two
    /// debts, one per payload, and binding both pays the part. `None` for
    /// a part owed as one value.
    pub payload: Option<OwedPayload>,
}

/// A payload of an optional, result or enum that holds a resource.
#[derive(Debug, Clone)]
pub struct OwedPayload {
    /// The tag under which the part holds this payload; under any other
    /// tag the debt holds nothing.
    pub tag: u64,
    /// The payload's field index within its variant.
    pub at: u32,
    pub ty: crate::MirType,
    /// The payload's own tags under which it holds nothing, when it is an
    /// optional or an enum: `In.Y` in `Ev.P(a, In.Y)` leaves nothing of
    /// the `In` payload to pay.
    pub empty_tags: Vec<u64>,
}

/// `place = value` where `place` may still hold a value that must be
/// consumed (mem.linear/L1). The check finds the store by `value` and the
/// span, and refuses it unless the old value was moved out first.
#[derive(Debug, Clone)]
pub struct LinearWrite {
    /// What the store writes; `None` for a constant (`h.c = none`).
    pub value: Option<LocalId>,
    pub at: rask_ast::Span,
    /// The place as written: `h.c`.
    pub shown: String,
    /// The calls that consume the old value, as the fix should spell them.
    pub consume: Vec<String>,
    /// What the place is reached through, when the old value can't be
    /// moved out of it, so the write is always refused.
    pub through: Option<Through>,
    /// The byte ranges of the place, from its start, that hold something to
    /// consume. `w.h = Holder(n: 5, c: ..)` needs only `w.h.c` moved out,
    /// not the plain `n` beside it.
    pub parts: Vec<(u32, u32)>,
    /// The tags under which the place, an optional or an enum, holds nothing
    /// to consume: `none`, `Ev.Idle`. A path that tested for one may write.
    pub empty_tags: Vec<u64>,
    /// The store writes `none`: the place holds nothing to consume after
    /// it. `take self.link` ends this way, and the field it read out isn't
    /// owed again.
    pub holds_nothing: bool,
    /// The place is a box's payload (`*h = v`): `mut old = *h` empties it.
    pub payload: bool,
}

/// What a place is reached through, as written.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Through {
    /// The place is a whole `mutate` parameter: the caller owns the value,
    /// and this function can't hand it on to consume it.
    Caller,
    /// `a` in `a.conn`: a link, and the place is in its node.
    Link(String),
    /// `v[i]` in `v[i].conn`.
    Element(String),
}

/// A `Heap` freed by `drop`.
#[derive(Debug, Clone)]
pub struct HandDrop {
    pub block: LocalId,
    /// The argument as written, when it is a field path: `n.held.inner`.
    pub path: Option<String>,
    /// The argument's type, for messages.
    pub ty: String,
    /// The payload, when freeing it would lose a value that must be
    /// consumed: the box has to be emptied (`mut c = *h`) before the drop.
    pub loses: Option<String>,
    /// In a generic copy, the type parameter, with what it is here, that
    /// made the payload a value that must be consumed.
    pub loses_param: Option<(String, String)>,
    pub at: rask_ast::Span,
}

/// A value read in place that isn't Copy: storage something else still
/// holds, as the program wrote the read.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct View {
    /// `src.items`, `rows[…]`, `m.get(…)`.
    pub path: String,
    /// `src`, `rows`: the variable that holds it.
    pub root: String,
    /// The value's type, for messages.
    pub ty: String,
    /// The read.
    pub at: rask_ast::Span,
    /// `let tmp = src.items`: the name and where it was bound.
    pub bound: Option<(String, rask_ast::Span)>,
    /// Bound with `mut`.
    pub mutable: bool,
    pub kind: ViewKind,
    /// A payload a pattern bound (`Running(job)`): the place it was bound
    /// out of, `m.state`, which is what a write has to name to free it.
    pub bound_out_of: Option<String>,
    /// The generic body as written copies this value; only this copy of it,
    /// at the caller's type, lends it (type.generics/G1b).
    pub by_instance: bool,
    /// Read out of a `Heap` whose payload has to be consumed (a resource,
    /// or a value holding one): the payload's type. Nothing takes a value
    /// back out of a box, so a copy or a move-out is no way out.
    pub owed: Option<String>,
}

impl View {
    /// What this read names stays where it was read, and what holds it
    /// there frees it: a name bound to it borrows it and owes nothing.
    /// An element, a field, a box's payload, a pointee.
    pub fn held_where_read(&self) -> bool {
        matches!(self.kind, ViewKind::Element { .. } | ViewKind::Field) || self.path.starts_with('*')
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ViewKind {
    /// A struct's field (mem.borrowing/S1).
    Field,
    /// An element a container lends (`rows[i]`, `m.get(k)`, mem.borrowing/S3).
    /// `holder` is the container as written, `lender` its type, for messages.
    Element { holder: String, lender: String },
    /// A box read back out of the aggregate that holds it (`s.next? as n`,
    /// `Cons(_, rest)`, mem.heap/HP3). The aggregate's release frees it, so
    /// the name borrows it until its block ends. `takeable` when the box
    /// sits in an optional that `take` can empty (`s.next`); a payload of
    /// an enum (`Cons(_, rest)`) has no empty state to leave behind.
    Box { takeable: bool },
    /// The payload of a box a variable holds (`let c = *hb`, mem.heap/HP3).
    /// Held to the same rules as a field; only the messages differ, since
    /// `mut c = *hb` moves the payload out.
    Payload,
    /// What a raw pointer points at, read through it (`unsafe *p`,
    /// mem.unsafe). Lent the way an element is: the value stays where the
    /// pointer found it, and its owner there frees it.
    Pointee,
}

/// `let found = with rows[0] as r { r.tags.get(0) }`: the local the block's
/// value lands in, the bindings it outlives, and the value as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithValue {
    pub value: LocalId,
    pub bindings: Vec<String>,
    pub at: rask_ast::Span,
}

/// `match s { Full(c) => … }`: `c` is read out of `s`'s storage. With `s`
/// only lent, `c` is on the same loan, and giving it away or returning it
/// would make a second owner (#1425).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub local: LocalId,
    /// The variable whose storage the pattern read: `s` for `s.val[0]`.
    pub root: LocalId,
    /// That variable as written, for messages.
    pub from: String,
    /// The pattern.
    pub at: rask_ast::Span,
    /// How the source writes a part with no name of its own (`r!`).
    pub shown: Option<String>,
    /// The pattern named the whole variable (`match state { s => … }`):
    /// `local` is that variable under a second name, not a piece of it.
    pub whole: bool,
}

/// `for x in v`, `for (k, b) in m`: a name bound to a copy of an element the
/// collection still owns, so the body may read it but not carry it off
/// (ctrl.loops/LP6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopItem {
    pub local: LocalId,
    /// The collection, or the local its value was read into.
    pub source: LocalId,
    /// The collection as written, for messages.
    pub collection: String,
    /// The loop header.
    pub at: rask_ast::Span,
}

/// What holds a place inside a collection's buffer for a stretch of code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HoldForm {
    /// `with v[i] as x { ... }`
    With,
    /// `for x in v { ... }`
    For,
    /// `for mutate x in v { ... }`
    ForMutate,
}

/// A task that borrows its frame: it runs beside the statements between its
/// spawn and the one statement that takes its handle, the join
/// (conc.async/B2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BorrowingTask {
    /// What the spawn returns. The join is the first statement after the
    /// spawn handed it, or a copy of it.
    pub handle: LocalId,
    /// The task's block, a closure that captures by reference.
    pub closure: LocalId,
    pub at: rask_ast::Span,
}

/// A point in a function being lowered: before statement `index` of
/// `block`, with `blocks` blocks made so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    pub block: BlockId,
    pub index: usize,
    pub blocks: u32,
}

/// The MIR one source statement became: from `start` up to `end`, plus
/// every block made in between.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StmtWindow {
    pub start: Position,
    pub end: Position,
    pub at: rask_ast::Span,
    pub kind: WindowKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowKind {
    Plain,
    /// An `ensure`, which registers a cleanup.
    Ensure,
    /// A `return`, `break` or `continue`, which leaves the scope.
    Leaves,
}

/// Why a captured variable may not go to another task.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TaskBoundVar {
    pub reason: rask_check::TaskBound,
    /// The checker's type, as written, for the message.
    pub ty: String,
    /// A link on its own, or an optional one.
    pub bare_link: bool,
    /// The `@local` type that keeps it here, by name.
    pub marked: Option<String>,
}

/// A conversion to `any I` the value's type rules out, found where the
/// concrete type is known: in a generic body, once per instance.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RefusedBox {
    pub at: rask_ast::Span,
    /// The interface, as the program names it.
    pub interface: String,
    pub why: BoxRefused,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum BoxRefused {
    /// It can't cross tasks, and a plain `any I` may (type.interfaces/TR17).
    TaskBound(TaskBoundVar),
    /// It has to be consumed, and the box's release would drop it
    /// unconsumed (type.interfaces/TR19). The type as written, and a `take
    /// self` method of the interface, which `@resource` would make the box's
    /// consumer (TR20).
    Linear { ty: String, consumer: Option<String> },
}

/// A task spawned with copies of its captures: its block outlives the
/// frame, so nothing it writes to a capture reaches the frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarryingTask {
    /// The task's block, a closure that carries its captures.
    pub closure: LocalId,
    pub at: rask_ast::Span,
    /// Each capture that isn't Copy, by its offset in the environment, and
    /// the local the frame named. A clone or a take out of a place may
    /// stand in for that local in the closure's captures.
    pub sources: Vec<(u32, LocalId)>,
}

/// A `with` block or a loop that holds a place inside a collection, so the
/// collection may not be resized or replaced until it ends (mem.borrowing/W2,
/// ctrl.loops/LP8, LP14).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    /// The collection, or the local its address or value was read into.
    pub source: LocalId,
    /// The bytes of `source` the collection sits in, when it is a field of
    /// it: offset and length.
    pub part: Option<(u32, u32)>,
    /// The collection as written, for messages.
    pub collection: String,
    pub form: HoldForm,
    /// The binding (`with`) or the loop header.
    pub at: rask_ast::Span,
    /// The names bound to the element, or its parts, where they sit
    /// (`with v[0] as x`, `for mutate x in v`, `for mutate (a, b) in v`):
    /// the collection still owns them.
    pub bindings: Vec<(LocalId, String)>,
    /// The statements of the body, by block and position.
    pub body: Vec<(BlockId, usize)>,
}

/// An entry of a collection passed to a call as `mutate v[i]`: the call
/// writes it where it sits, so nothing else the call is given may remove
/// it (mem.racks/RK5).
#[derive(Debug, Clone, PartialEq)]
pub struct LentEntry {
    /// The argument the call receives: the entry's address, or a part's.
    pub arg: LocalId,
    /// The whole entry's type, whichever part `arg` points at.
    pub entry: MirType,
    /// The collection as written, for messages.
    pub collection: String,
    /// The argument as written.
    pub at: rask_ast::Span,
}

/// A block scope: the variables declared in it end with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scope {
    /// The enclosing scope.
    pub parent: u32,
    /// Where the scope's normal path ends: the block and the number of its
    /// statements before the end. A `break` or `return` out of it leaves
    /// elsewhere.
    pub end: Option<(BlockId, usize)>,
}

/// What a linear variable owes, for the message when it isn't paid.
#[derive(Debug, Clone, Default)]
pub struct Owed {
    /// The calls that would consume it, spelled for the fix
    /// (`conn.close()`, `drop(frame)`); empty when the type names none.
    pub consume: Vec<String>,
    /// Where the resource sits when no field path reaches it ("a tuple"),
    /// so the whole variable is owed.
    pub opaque: Option<String>,
    /// The type, when a bare statement produced the value and nothing ever
    /// named it: `spawn { ... }` with no `let`.
    pub discarded: Option<String>,
    /// For an optional or an enum: each variant's tag, and whether what it
    /// carries is owed. A test that proves the value is a variant carrying
    /// nothing owed (`none`, a payload-free variant) settles it on that
    /// branch; reading the tag alone settles nothing.
    pub variants: Vec<(u64, bool)>,
}

/// How a sequence loop's body leaves each pass. The sequence calls the body
/// again after `next`, so whatever of the enclosing frame's the body gave
/// away on the way there is gone on the next pass, as round a loop's back
/// edge. `returns` leaves the enclosing function (`return`), `outer` a loop
/// further out (`break outer`); the enclosing frame tells them apart by the
/// flag the body raised. A `break` or the sequence running out lands it
/// after the loop like `next` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeqBody {
    pub next: BlockId,
    pub returns: BlockId,
    pub outer: BlockId,
    /// The body's view of the flag it raises to say how it left: 1 for
    /// `return`, `OUTER_EXIT_BASE + i` for the `i`th labelled exit.
    pub flag: Option<LocalId>,
    /// The captures of what the enclosing frame itself only borrows, with
    /// who lends it there: a `mutate` parameter, a loop item, a capture of
    /// its own. The body may give one away whole, as that frame could
    /// (#2624), but a part bound out of one stays the lender's, as it does
    /// there. A parameter the caller lent is a `BorrowedCapture` instead.
    pub lenders: Vec<(LocalId, crate::check::Lender)>,
}

/// MIR function
#[derive(Debug, Clone)]
pub struct MirFunction {
    /// What calls, closures and function addresses name this function by.
    pub id: crate::FuncId,
    /// The symbol it is linked under, and how messages name it.
    pub name: String,
    /// The variables whose values move rather than copy: their type isn't
    /// Copy, so handing one on leaves the name empty. Filled where lowering
    /// reads a variable by name, so a variable nothing reads isn't listed.
    /// The ownership check reads it (v0.8 part B), with why each type
    /// moves for the message.
    pub moving_locals: std::collections::BTreeMap<LocalId, rask_check::MoveCause>,
    /// The function that runs this one's armed cleanups when a panic unwinds
    /// through it; set by `build_unwind_records`.
    pub unwind_glue: Option<crate::FuncId>,
    /// The parameters written in the source, with where each is declared.
    /// A parameter lowering adds itself (a closure's environment, a
    /// wrapper's forwarded argument) isn't listed; the ownership check
    /// judges only these.
    pub declared_params: Vec<DeclaredParam>,
    /// The parameters of closures lowered in place (a fused chain's
    /// callback): plain locals of this function, which the ownership check
    /// judges as the closure's parameters.
    pub inlined_params: Vec<InlinedParam>,
    /// A closure body's captures that the frame which built the closure
    /// still owns: everything but a task block's. The body may read them
    /// but not give them away (mem.closures/CM4).
    pub borrowed_captures: Vec<BorrowedCapture>,
    /// Blocks that are a copy of a cleanup's body, run inline where a block
    /// or a loop body ends, each mapped to the block it copies. The cleanup's
    /// own blocks are found from its `ensure_push`; these can't be, so
    /// lowering lists them. A copy of a copy maps to the first original.
    pub cleanup_copies: std::collections::BTreeMap<BlockId, BlockId>,
    /// The variables whose value has to be consumed exactly once (a
    /// resource, a `Heap`, a container of them), from the checker's type.
    /// The ownership check reports one still held where the function ends.
    pub linear_locals: std::collections::BTreeMap<LocalId, Owed>,
    /// Temporaries holding `none`: a linear variable given one owes nothing.
    pub empty_values: std::collections::BTreeSet<LocalId>,
    /// A temporary holding the only payload of the variant its variable was
    /// tested to hold, `Holder` in `Outer.In(Holder)`, with that payload's
    /// own variant debts. Testing it for a variant that owes nothing
    /// (`Outer.In(Holder.Empty)`) proves the variable empty, the way testing
    /// the variable's own tag does.
    pub part_variants: std::collections::BTreeMap<LocalId, Vec<(u64, bool)>>,
    /// Locals holding a field read that isn't Copy: a view of storage the
    /// struct still holds (mem.borrowing/S1). The temporary the read lands
    /// in, and a `let` bound straight to one.
    pub views: std::collections::BTreeMap<LocalId, View>,
    /// The values `with` blocks end in, which outlive the block's bindings.
    pub with_values: Vec<WithValue>,
    /// The `with` blocks and loops holding a place in a collection.
    pub holds: Vec<Hold>,
    /// Collection entries passed to a call as `mutate v[i]`.
    pub lent_entries: Vec<LentEntry>,
    /// The names `for` loops bind to elements their collection keeps.
    pub loop_items: Vec<LoopItem>,
    /// Addresses of a part, `a = t + 8`, mapped to the variable holding it
    /// and the field indices down to it: `let ((x, y), n) = t` takes each
    /// part out through one, which pays that part's debt (`field_debts`).
    pub part_addrs: std::collections::BTreeMap<LocalId, (LocalId, Vec<u32>)>,
    /// Addresses of a field, `a = g + 8`, with the field's size in bytes. A
    /// call handed `mutate g.xs` writes those bytes and no others.
    pub field_addrs: std::collections::BTreeMap<LocalId, u32>,
    /// Locals holding a `[T]` (type.arrays/AR3): a raw pointer and a length.
    /// The pointer check follows its pointer like any other and words what
    /// it finds about the array, not a pointer the program never wrote.
    /// A view cut here maps to the local it was cut from (the `Vec`, the
    /// fixed array's address, another view), so a write through it is a
    /// write to that source.
    pub array_views: std::collections::BTreeMap<LocalId, Option<LocalId>>,
    /// `[T]` locals bound by `with v[a..b] as part` (type.arrays/AR7): writable
    /// like a `mutate` parameter, so a write through one doesn't end the
    /// others the same `with` cut from that source.
    pub writable_views: std::collections::BTreeSet<LocalId>,
    /// Names a pattern bound out of another variable's storage.
    pub parts: Vec<Part>,
    /// Where `discard x` or `drop(x)` released a value: the span of the
    /// `Drop` lowering emitted for it. The value is spent there, so reading
    /// it after is an error, and so is releasing one only lent.
    pub frees: Vec<(rask_ast::Span, FreedBy)>,
    /// Where `drop(x)` freed a `Heap` by hand: the block it freed, and the
    /// argument as written when it is a field path (`h.inner`), for messages.
    pub hand_drops: Vec<HandDrop>,
    /// Where a pattern over a value this frame owns matched a linear part
    /// and named nothing for it: the part is dropped.
    pub dropped_parts: Vec<DroppedPart>,
    pub mixed_joins: Vec<MixedJoin>,
    /// Resources bound mid-chain; each leaks where a later test fails.
    pub chain_bindings: Vec<ChainBinding>,
    /// Temporaries that take a variable's value where they are assigned,
    /// like a named variable would: a tuple or list element moved in as it
    /// is read, ahead of the store that builds the literal, or the field
    /// `take self.link` reads before it leaves `none` behind.
    pub taking_temps: std::collections::BTreeSet<LocalId>,
    /// Temporaries holding a `@handle` resource read out of a value (the
    /// `File` of `File or IoError`, bound by `File as f`). A handle lowers
    /// to a bare `ptr`, so the type alone says it holds nothing; this says
    /// it may. Unlike `taking_temps`, assigning one takes nothing yet: the
    /// binding it goes on to does, after any guard.
    pub handle_temps: std::collections::BTreeSet<LocalId>,
    /// An `if`'s, `match`'s or `if`-pattern's result local. Each branch that
    /// reaches the end hands its value into it, even when only one does:
    /// `let t = if c { mk(1) } else { return }` moves `mk(1)` into it.
    pub branch_results: std::collections::BTreeSet<LocalId>,
    /// Joins whose every value is held where it was read
    /// ([`View::held_where_read`]): `if k == 1 { v[0] } else { v[1] }`. Such
    /// a join is a view of its arms, owing nothing, and a value moved into
    /// it is not handed on.
    pub held_joins: std::collections::BTreeSet<LocalId>,
    /// Temporaries holding a linear field read, with the path as written
    /// (`p.a`, for messages). Handing one on gives that part of the
    /// variable away; handing on a Copy field's value gives nothing.
    pub moving_parts: std::collections::BTreeMap<LocalId, String>,
    /// Linear variables that owe field by field: each resource inside a
    /// plain struct is its own debt, paid when that field is given away.
    pub field_debts: Vec<FieldDebt>,
    /// Writes over a place that may still hold a value to consume and that
    /// isn't a plain variable: `h.c = v`, `c = v` on a `mutate` parameter,
    /// `link.c = v`.
    pub linear_writes: Vec<LinearWrite>,
    /// The place each assignment into a part writes, as written (`h.u.v`,
    /// `*hv`), by the assignment's span. A store names the last field only.
    pub stored_places: std::collections::HashMap<rask_ast::Span, String>,
    /// The generic declaration and type arguments this function is a copy
    /// of. A mistake found in a copy whose type arguments must be consumed
    /// is reported at the call that chose them.
    pub instance: Option<InstanceOf>,
    /// A function lowering made up inside a declaration (a closure, a
    /// `spawn` body, a thunk): that declaration's function. What a closure
    /// in a generic copy does is that copy's doing, and the call that chose
    /// its types answers for it.
    pub made_for: Option<crate::FuncId>,
    /// Block scopes, by id. Scope 0 is the body.
    pub scopes: Vec<Scope>,
    /// The scope each named variable was declared in. A variable ends with
    /// its scope; one missing here lives as long as the body.
    pub local_scopes: std::collections::BTreeMap<LocalId, u32>,
    /// For each box view (`ViewKind::Box`), the statements its block runs
    /// after the binding, by block and position: while they run, what holds
    /// the box may not be given away or written over.
    pub box_scopes: std::collections::BTreeMap<LocalId, Vec<(BlockId, usize)>>,
    /// Parts moved out of a value by a read, by the local the take lands
    /// in: `let old = p.f` before `p.f = …` (mem.parameters/PM7), and each
    /// part `let (n, list) = t` binds. Until the part is assigned again it
    /// is empty: nothing may read it (mem.ownership/O13).
    pub field_moves: std::collections::BTreeMap<LocalId, FieldMove>,
    /// `mut x = if c { b.items } else { … }`: a `mut` name bound to a value
    /// that may be a view, with where it was bound. The view check refuses
    /// one that is, as it does `mut x = b.items`.
    pub mut_joins: Vec<(LocalId, String, rask_ast::Span)>,
    /// Locals holding a module const's value. Every function reads the
    /// same const, so none owns it: giving one away is refused
    /// (mem.ownership/O11).
    pub const_locals: std::collections::BTreeSet<LocalId>,
    /// Temporaries whose building hands nothing on: an enum `.clone()`'s
    /// shallow copy, whose references are taken right after.
    pub copies_in: std::collections::BTreeSet<LocalId>,
    /// Wrappers built around a value only to be read: the `T?` a borrowed
    /// parameter declares, around `ada` in `greet(ada)` for `p: Profile?`,
    /// and the bare side of `a == b` with `a: Big?`. The wrapper is a view
    /// of what it holds, never its owner: owning it, the frame freed `ada`
    /// again after `eat(ada)` took it (#2147). Read by the free pass, so
    /// inlining carries it over.
    pub lent_wraps: std::collections::BTreeSet<LocalId>,
    /// Tasks that borrow this frame (conc.async/S5), each with the code
    /// that runs beside it up to its join.
    pub borrowing_tasks: Vec<BorrowingTask>,
    /// Locals holding a `Local` box, or a value with one inside. MIR types
    /// erase the strategy, so lowering says which (conc.async/B3: a task
    /// and the code beside it may not both name one).
    pub local_boxes: std::collections::BTreeSet<LocalId>,
    /// Locals whose checked type holds a rack. A collection's MIR type
    /// doesn't say what it holds, so a `Vec<Rack<T>>` is a bare `vec`;
    /// this is how the task check knows that emptying one frees racks
    /// (#3009).
    pub rack_locals: std::collections::BTreeSet<LocalId>,
    /// Locals whose checked type is or holds a link or a rack, so a task and
    /// the code beside it may not both reach one (`side_bound`). A
    /// `Map<string, Link<T>>` is a bare `map` in MIR; this says it reaches
    /// nodes.
    pub graph_locals: std::collections::BTreeSet<LocalId>,
    /// Variables declared `let`. A rack held by one is read-only: writing
    /// one of its nodes through a link needs `mut` (mem.racks).
    pub let_locals: std::collections::BTreeSet<LocalId>,
    /// Variables a closure captures that may not go to another task: a
    /// link or a `Local` box, however deep (mem.ownership/T2,
    /// conc.sync/SH7). MIR types erase what a `Vec` holds, so lowering
    /// asks the checker's type.
    pub task_bound: std::collections::BTreeMap<LocalId, TaskBoundVar>,
    /// Conversions to `any I` the value's type rules out.
    pub refused_boxes: Vec<RefusedBox>,
    /// The name the program declared: `close` for `Conn_close`. None for
    /// a function lowering made itself. Messages name a callee by it.
    pub source_name: Option<String>,
    /// The tasks spawned here that carry their captures: each works on its
    /// own copy of what it captured (conc.async/S4).
    pub carrying_tasks: Vec<CarryingTask>,
    /// Blocks that return because a `try` failed and no handler caught it:
    /// the error leaves the function there.
    pub try_exits: std::collections::BTreeSet<BlockId>,
    /// Each source statement's stretch of MIR, outside `ensure` bodies, in
    /// the order lowering finished them.
    pub windows: Vec<StmtWindow>,
    /// The parameter a stdlib method's declaration says its result points
    /// into (`Vec.max_by_key` hands back an element of `self`).
    pub lends_from: Option<usize>,
    pub params: Vec<MirLocal>,
    pub ret_ty: MirType,
    pub locals: Locals,
    pub blocks: Vec<MirBlock>,
    pub entry_block: BlockId,
    /// If true, export with C ABI (no name mangling)
    pub is_extern_c: bool,
    /// The program's entry point (`main`, or the function marked `@entry`):
    /// C calls it as `void rask_main(void)`, so it takes no destination
    /// pointer and returns nothing whatever its source return type.
    pub is_entry: bool,
    /// Written `@inline`: the inliner takes it whatever its size.
    pub inline_hint: bool,
    /// How each parameter was declared, by position. A `take` one the
    /// caller gave up: it is the frame's, and handing it to a keeper moves
    /// it. A borrowed one stays the caller's, so a keeper given it gets a
    /// copy (`callee_keeps::retains_what_it_hands_on`). A `mutate` one is the caller's slot, which the
    /// frame holds for the call and hands back full. Empty for a function
    /// lowering didn't build from a declaration.
    pub param_modes: Vec<rask_ast::ty::ParamMode>,
    /// A `for` loop's body lowered as the callback a sequence yields to. Its
    /// item parameter (index 1) is lowered as Borrow, and whether the body
    /// keeps the item is settled from the body once the program is lowered
    /// (`callee_keeps::settle_loop_item_modes`).
    pub item_mode_from_body: bool,
    /// A `for` loop's body lowered as a sequence's callback: the blocks it
    /// leaves by.
    pub seq_body: Option<SeqBody>,
    /// Can the declared return type hold what points into a frame (a
    /// closure, a `Vec<func>`, a type parameter). A call to it answers
    /// something limited to what it was lent (mem.borrowing/SL4), even when
    /// MIR's type of the result (`Vec`) can't say so.
    pub returns_frame_pointer: bool,
    /// The declaration this was lowered from, where a stack overflow in it
    /// is reported. `Span::new(0, 0)` for one lowering made up.
    pub span: rask_ast::Span,
}

impl MirFunction {
    /// Every local of this type, each one once.
    ///
    /// `params` is a *subset* of `locals` — `BlockBuilder::add_param` pushes a
    /// parameter into both. Code that iterated `locals` chained with `params`
    /// therefore saw every parameter twice, which is how a string parameter
    /// ended up with two RcDecs for one RcInc: the buffer was freed while the
    /// caller still held it (#698).
    pub fn locals_of_type(&self, ty: &MirType) -> Vec<LocalId> {
        let mut seen = std::collections::HashSet::new();
        self.locals
            .iter()
            .chain(self.params.iter())
            .filter(|l| l.ty == *ty)
            .filter(|l| seen.insert(l.id))
            .map(|l| l.id)
            .collect()
    }

    /// One local, parameter or not.
    pub fn local(&self, id: LocalId) -> Option<&MirLocal> {
        self.locals.get(id).or_else(|| self.params.iter().find(|l| l.id == id))
    }

    /// The declared type of one local, parameter or not.
    pub fn local_ty(&self, id: LocalId) -> Option<&MirType> {
        self.local(id).map(|l| &l.ty)
    }
}

/// Basic block in CFG
#[derive(Debug, Clone)]
pub struct MirBlock {
    pub id: BlockId,
    pub statements: Vec<MirStmt>,
    pub terminator: MirTerminator,
}

/// Local variable or temporary
#[derive(Debug, Clone)]
pub struct MirLocal {
    pub id: LocalId,
    pub name: Option<String>,
    pub ty: MirType,
    pub is_param: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BlockId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LocalId(pub u32);

/// A function's locals, in the order they were added, findable by id.
///
/// Looking one up by walking the list made every pass that asks per
/// statement quadratic in the function's length (#2982). The index is kept
/// by the methods that change the list, and the list can't be changed any
/// other way: reading goes through `Deref` to a slice, and nothing hands out
/// a `&mut MirLocal` that could change its id.
#[derive(Debug, Clone, Default)]
pub struct Locals {
    list: Vec<MirLocal>,
    /// Position in `list` plus one, by id; zero for an id not here.
    at: Vec<u32>,
}

impl Locals {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, id: LocalId) -> Option<&MirLocal> {
        let pos = *self.at.get(id.0 as usize)?;
        (pos > 0).then(|| &self.list[pos as usize - 1])
    }

    pub fn contains(&self, id: LocalId) -> bool {
        self.get(id).is_some()
    }

    /// Adds `local`. An id already here keeps its first entry for lookups,
    /// as the linear search did.
    pub fn push(&mut self, local: MirLocal) {
        let i = local.id.0 as usize;
        if self.at.len() <= i {
            self.at.resize(i + 1, 0);
        }
        if self.at[i] == 0 {
            self.at[i] = self.list.len() as u32 + 1;
        }
        self.list.push(local);
    }

    /// Sets the type of `id`, if it is here.
    pub fn set_ty(&mut self, id: LocalId, ty: MirType) {
        if let Some(pos) = self.at.get(id.0 as usize).copied().filter(|&p| p > 0) {
            self.list[pos as usize - 1].ty = ty;
        }
    }

    /// Sets the name of `id`, if it is here.
    pub fn set_name(&mut self, id: LocalId, name: Option<String>) {
        if let Some(pos) = self.at.get(id.0 as usize).copied().filter(|&p| p > 0) {
            self.list[pos as usize - 1].name = name;
        }
    }

    pub fn retain(&mut self, keep: impl FnMut(&MirLocal) -> bool) {
        self.list.retain(keep);
        self.reindex();
    }

    fn reindex(&mut self) {
        self.at.clear();
        let list = std::mem::take(&mut self.list);
        for l in list {
            self.push(l);
        }
    }
}

impl std::ops::Deref for Locals {
    type Target = [MirLocal];
    fn deref(&self) -> &[MirLocal] {
        &self.list
    }
}

impl From<Vec<MirLocal>> for Locals {
    fn from(list: Vec<MirLocal>) -> Self {
        let mut l = Locals { list, at: Vec::new() };
        l.reindex();
        l
    }
}

impl FromIterator<MirLocal> for Locals {
    fn from_iter<I: IntoIterator<Item = MirLocal>>(iter: I) -> Self {
        let mut l = Locals::new();
        l.extend(iter);
        l
    }
}

impl Extend<MirLocal> for Locals {
    fn extend<I: IntoIterator<Item = MirLocal>>(&mut self, iter: I) {
        for local in iter {
            self.push(local);
        }
    }
}

impl IntoIterator for Locals {
    type Item = MirLocal;
    type IntoIter = std::vec::IntoIter<MirLocal>;
    fn into_iter(self) -> Self::IntoIter {
        self.list.into_iter()
    }
}

impl<'a> IntoIterator for &'a Locals {
    type Item = &'a MirLocal;
    type IntoIter = std::slice::Iter<'a, MirLocal>;
    fn into_iter(self) -> Self::IntoIter {
        self.list.iter()
    }
}

/// A capture a closure body reads but doesn't own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BorrowedCapture {
    pub local: LocalId,
    /// Where the closure is.
    pub closure_at: rask_ast::Span,
    /// Its type as written, for messages.
    pub ty: String,
    /// Its value has to be consumed exactly once, so a copy is no way out.
    pub linear: bool,
    /// The closure outlives its frame, so the value moved into its
    /// environment (mem.closures/CM2).
    pub carried: bool,
    /// A clone of the closure can clone it: a carried capture that can't
    /// be cloned makes the closure value uncloneable (mem.closures/CV4).
    /// True for a lent parameter's, which the environment only points at.
    pub cloneable: bool,
    /// The enclosing function's parameter without `take`, when that is
    /// what was captured: its caller owns it, whoever runs the closure.
    pub param: Option<DeclaredParam>,
    /// The enclosing function's `mutate` parameter, or a capture of one:
    /// the caller's own variable, which outlives every call of the closure,
    /// so what the body stores there does too (#3057).
    pub callers: bool,
}

/// A parameter of a closure lowered in place. `xs.take_all().reduce(|a, b|
/// a)` returns `a`, which the closure only borrows: written as its own
/// function that is E0872, and inlined it has to be the same.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlinedParam {
    pub local: LocalId,
    /// Where its name is written.
    pub at: rask_ast::Span,
    /// The mode the closure's checked type gives it.
    pub mode: rask_ast::ty::ParamMode,
    /// The local the closure's result goes to: assigning to it is the
    /// closure's `return`.
    pub result: LocalId,
}

/// A parameter the program wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredParam {
    pub local: LocalId,
    /// Where its name is written.
    pub at: rask_ast::Span,
    /// A closure's parameter, written between the pipes.
    pub of_closure: bool,
    /// Its value has to be consumed exactly once. Behind `mutate` that
    /// makes it a loan: nothing could be put back that the caller could
    /// consume, so it can't be handed on.
    pub linear: bool,
    /// Whether its type as the function declares it is Copy. `Unknown` for
    /// a type parameter without a `Copy` bound: the generic body is judged,
    /// not the instance, so whether it moves depends on the caller (see
    /// `check::lender`).
    pub declared: rask_check::CopyVerdict,
    /// Its type is Cloneable, so a copy can be handed on where the value
    /// itself can't. False when that isn't known (a sequence loop's item).
    pub cloneable: bool,
    /// Declared `deleting`: the function may delete rack nodes through it
    /// that the caller never named (analysis.fourth-option).
    pub deleting: bool,
    /// Its declared type is or holds a rack, however deep: in a field, a
    /// `Vec`'s elements or a type argument. MIR's `Vec` doesn't say what it
    /// holds, so the checker's answer rides here.
    pub holds_rack: bool,
    /// Its declared type is or holds a `[T]`, however deep: what the caller
    /// handed in points into the caller's variables (type.arrays/AR4).
    pub holds_view: bool,
    /// Its declared type is a `Sequence`, optional or not: taken, it's the chain the function
    /// drives, limited to what it walks (type.sequence/SEQ12), not a closure
    /// it may keep anywhere. MIR types the two alike, so the checker's answer
    /// rides here.
    pub sequence: bool,
    /// Its declared type can hold something that points into a frame (a
    /// closure, a sequence, a link): a `mutate` one is somewhere the callee
    /// may store such a thing. `mutate out: Vec<i64>` is not.
    pub holds_frame_pointer: bool,
    /// Its declared type can hold a closure (`fs: Vec<func()>`), which its
    /// MIR type may not say: a lent one is limited to the call (#3071).
    pub holds_closure: bool,
    /// What a `mutate` parameter passed by pointer points at: its local is
    /// a `Ptr`, and this is the type the program wrote (`mutate s: Rack<T>`).
    pub pointee: Option<MirType>,
    /// A sequence loop's item, as its body's parameter: the sequence, as
    /// written, lends it for one pass of the loop at the span, and takes it
    /// back after (type.sequence/SEQ34).
    pub lent_by: Option<(String, rask_ast::Span)>,
    /// When `declared` is `Unknown`, or `Copy` in a copy of the body whose type
    /// moves (type.generics/G1b): the type this copy of the body gives it,
    /// if that type moves. Something the body may do with any `T` can be
    /// wrong for this one, and the call that chose it is told.
    pub moves_here: Option<String>,
}
