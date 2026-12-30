// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! MIR statements and terminators.

use crate::{BinOp, BlockId, FunctionRef, LocalId, MirOperand, MirRValue, MirType, UnaryOp};

pub use rask_ast::Span;

/// One field of one struct layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FieldSlot {
    /// Index into the program's struct layouts.
    pub layout: u32,
    /// Index into that layout's fields.
    pub field: u32,
}

/// What dropping an interface object's box does about the value inside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxRelease {
    /// The value was moved into the box, so the box's release gives it back
    /// through the vtable's `owned_release`, and the block with it.
    Owns,
    /// The box only borrowed the value, which the frame keeps and releases
    /// itself. The block alone is freed.
    Borrows,
    /// A `take self` call consumed the value: the method released it. The block
    /// alone is freed.
    Taken,
}

/// The operation of a [`MirStmtKind::LaneOp`].
#[derive(Debug, Clone, Copy)]
pub enum LaneOp {
    Binary(BinOp),
    Unary(UnaryOp),
}

/// The right operand of a binary [`MirStmtKind::LaneOp`].
#[derive(Debug, Clone)]
pub enum LaneRight {
    /// Another vector of the same type, read lane by lane.
    Vector(MirOperand),
    /// A scalar of the lane type, the same in every lane (type.simd/A3).
    Scalar(MirOperand),
}

impl LaneOp {
    /// Whether a vector instruction gives every lane the bits the scalar
    /// instruction gives and can't trap, so `op` on whole vectors may be
    /// one `LaneOp` (type.simd/DT1): float `+ - * /` and negation (IEEE,
    /// correctly rounded, lane by lane on every target), integer `& | ^ ~`,
    /// and wrapping `+ - *`. A checked integer operation panics on one
    /// lane's overflow, a shift on an amount at the bit width, and `min`,
    /// `max` and comparisons differ between the hardware's vector forms and
    /// the scalar ones, so those stay one scalar operation per lane.
    pub fn takes_whole_vectors(self, elem: &MirType) -> bool {
        let float = elem.is_float();
        let int = elem.is_int_like() && !matches!(elem, MirType::I128 | MirType::U128);
        match self {
            LaneOp::Binary(BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div) => float,
            LaneOp::Binary(BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor) => int || matches!(elem, MirType::Bool),
            LaneOp::Binary(BinOp::WrappingAdd | BinOp::WrappingSub | BinOp::WrappingMul) => int,
            LaneOp::Unary(UnaryOp::Neg) => float,
            LaneOp::Unary(UnaryOp::BitNot) => int,
            _ => false,
        }
    }
}

/// MIR statement kind — no control flow
#[derive(Debug, Clone)]
pub enum MirStmtKind {
    /// `dst = left op right` lane by lane, on whole SIMD vectors
    /// (type.simd/A1–A3), for an operation [`LaneOp::takes_whole_vectors`]
    /// allows. `dst` is a vector local of `lanes` lanes of `elem`, written
    /// in full; `left` (and a vector `right`) are vector locals of the same
    /// type, only read. Codegen emits 128-bit vector instructions where the
    /// target has them, splitting a wider vector into 128-bit pieces and
    /// any leftover lanes into scalar instructions (T5), and one scalar
    /// instruction per lane where it has none; the bits are the same.
    LaneOp {
        dst: LocalId,
        op: LaneOp,
        left: MirOperand,
        right: Option<LaneRight>,
        elem: MirType,
        lanes: u32,
    },
    Assign {
        dst: LocalId,
        rvalue: MirRValue,
    },
    Store {
        addr: LocalId,
        offset: u32,
        value: MirOperand,
        /// How many bytes the store writes: the size of the type the slot
        /// holds (4 for an f32, 1 for a bool, 16 for a string).
        store_size: u32,
        /// The struct field this writes, when lowering wrote one: a struct
        /// literal's field, or the last step of `a.b.c = v`. The offset alone
        /// can't say — `o.inner.run = f` is a store at `Outer`'s byte 16, and
        /// the field is `Inner.run`.
        field: Option<FieldSlot>,
    },
    Call {
        dst: Option<LocalId>,
        func: FunctionRef,
        args: Vec<MirOperand>,
    },
    ResourceRegister {
        dst: LocalId,
        type_name: String,
        /// The local the registration is about, when lowering knew one.
        ///
        /// `dst` is the runtime token; this is the variable the `ensure` names.
        /// Without it a pass reading `rask_resource_is_consumed(dst)` can tell
        /// that *something* was handed away on this path but not what, which is
        /// the difference between standing one release down and standing every
        /// release in the function down (#1224's first cut did the latter).
        slot: Option<LocalId>,
    },
    ResourceConsume {
        resource_id: LocalId,
    },
    EnsurePush {
        cleanup_block: BlockId,
    },
    EnsurePop,
    /// Register a runtime ensure hook so the body runs if the scope unwinds on
    /// panic (ctrl.panic/U1). `thunk` is a synthesized `fn(env_ptr)`; each
    /// capture occupies an 8-byte env slot holding the local's value — for an
    /// aggregate that value is its address, so the hook sees the live resource.
    EnsureHookRegister {
        thunk: crate::FuncId,
        captures: Vec<ClosureCapture>,
    },
    /// Deregister the most recent ensure hook. Emitted at the top of the inline
    /// cleanup block, so a normal scope exit removes the hook (the inline path
    /// runs the body) and only a panic reaches it through `rask_ensure_run_all`.
    ///
    /// `kept` are the locals the hook holds by reference. The pop reads them,
    /// which is what keeps each one owned from where the hook was registered
    /// to here: a panic anywhere in between runs the hook, and a body that
    /// writes one of them releases what it replaces, so the value has to
    /// still be there to release.
    EnsureHookPop { kept: Vec<LocalId> },
    /// From here on this frame owns what `value` holds: store it in slot
    /// `slot` of the frame's unwind record, so a panic that abandons the frame
    /// releases it (ctrl.panic/U6).
    ///
    /// `release` is how: the statements the normal path would run to release
    /// it, written against `release.placeholder`. A label, not a read: the
    /// record pass builds `<fn>__unwind` from it, and nothing else looks inside.
    UnwindArm {
        slot: u32,
        value: LocalId,
        release: UnwindRelease,
    },
    /// The value in `slot` stopped being this frame's: handed over, or about to
    /// be released on the normal path.
    UnwindDisarm {
        slot: u32,
    },
    /// Create a closure value: heap-allocated `[func_ptr | captures...]`.
    /// `captures` lists the locals whose values are stored into the environment.
    /// `heap` controls allocation strategy: true = heap (escaping), false = stack (local-only).
    ClosureCreate {
        dst: LocalId,
        func: crate::FuncId,
        captures: Vec<ClosureCapture>,
        heap: bool,
        /// It captured a link or a `Local` box, so it may not reach another
        /// task. Stored on a heap closure, where `spawn` checks it (#1356).
        task_bound: bool,
        /// The closure's own clone function, `(copy_env, src_env) -> ()`,
        /// when it carries a value whose clone runs Rask code (#2531): a
        /// byte copy with retains would skip that code. Its address goes in
        /// the header, where `rask_closure_clone` finds it.
        clone: Option<crate::FuncId>,
    },
    /// Call through a closure value (indirect call with env_ptr prepended).
    ClosureCall {
        dst: Option<LocalId>,
        closure: LocalId,
        args: Vec<MirOperand>,
        /// How the closure's type takes each argument, one per `args` entry.
        /// Only a `take` parameter can keep what it's handed (`mem.closures/CP1`);
        /// the body behind the call is often unknown (a sequence's callback).
        modes: Vec<rask_ast::ty::ParamMode>,
    },
    /// Get at a captured variable through the closure environment pointer.
    LoadCapture {
        dst: LocalId,
        env_ptr: LocalId,
        offset: u32,
        access: CaptureAccess,
    },
    /// `dst` names the storage at `addr`, which this frame doesn't own: a
    /// collection element bound by `with v[i] as x` or `for mutate`. Reads and
    /// writes of `dst` go through the address, the way a by-reference
    /// capture's do, and nothing here frees it. Binding a copy instead and
    /// writing it back at the end lost every write a panic interrupted (#1922).
    BindPlace {
        dst: LocalId,
        addr: LocalId,
    },
    /// Free a heap-allocated closure. `made` is the `ClosureCreate` that built
    /// it, when one did: the closure is freed under whichever name still holds
    /// it, and passes that free what it captured need the create. A label, not
    /// a read.
    ClosureDrop {
        closure: LocalId,
        made: Option<LocalId>,
    },
    /// Store into a fixed-size array element: base_ptr[index * elem_size] = value.
    /// `base` holds the array's address: the array local itself, or a `Ptr`
    /// to an array inside an aggregate (`self.buf[i] = b`).
    ArrayStore {
        base: LocalId,
        index: MirOperand,
        elem_size: u32,
        /// The element lives in its slot (`stored_inline_in_array`), so
        /// `value` is its address and the store copies `elem_size` bytes.
        inline: bool,
        value: MirOperand,
    },
    /// Load the address of a comptime global data section.
    GlobalRef {
        dst: LocalId,
        name: String,
    },
    /// Box a concrete value into an interface object: heap-allocate, copy data, build fat pointer.
    InterfaceBox {
        dst: LocalId,
        value: MirOperand,
        concrete_type: String,
        interface_name: String,
        concrete_size: u32,
        /// The box's block is aligned to this; the vtable carries it to the
        /// runtime, which reads it back on release.
        concrete_align: u32,
        /// The vtable's name in monomorphization's table, which says what
        /// its slots hold.
        vtable_name: String,
        /// The box owns the value and releases what is inside: it moved in
        /// (type.interfaces/TR10, TR11). False only for a box made for a
        /// borrowing `any I` argument, which lends the value for the call
        /// and leaves it with its name.
        owns_value: bool,
    },
    /// Lend a value the caller holds as an interface object: the fat
    /// pointer's data is `addr`, the caller's own storage, so a `mutate`
    /// callee's writes land there. Nothing is allocated, and nothing is
    /// released when the object goes: the value stays the caller's.
    InterfaceLend {
        dst: LocalId,
        /// The value's address: a by-address variable itself, or a pointer
        /// into a variable, field or borrowed element.
        addr: MirOperand,
        /// The value's type, size and align, which describe the vtable.
        /// The size is also what a call given the object may write over.
        concrete: MirType,
        concrete_size: u32,
        concrete_align: u32,
        concrete_type: String,
        interface_name: String,
        vtable_name: String,
    },
    /// Call a method through an interface object's vtable.
    ///
    /// `takes_receiver` is the interface's own word on the method: it is
    /// declared `take self`. The box is the call's from there on. The method
    /// releases the value inside like any `take` parameter, and the box's block
    /// is freed by the caller (`BoxRelease::Taken`).
    InterfaceCall {
        dst: Option<LocalId>,
        interface_object: LocalId,
        method_name: String,
        vtable_offset: u32,
        args: Vec<MirOperand>,
        takes_receiver: bool,
        /// Which arguments were handed over `mutate`, by position. The
        /// method's body can't be seen, so it may resize or replace them.
        mutated: Vec<bool>,
        /// Which arguments the interface declares `take`, by position (not
        /// counting `self`). Every implementation declares the same modes,
        /// so the callee owns these from the call on and the caller neither
        /// drops them nor uses them again.
        taken: Vec<bool>,
    },
    /// Drop an interface object's box. What happens to the value inside is
    /// `release`'s.
    InterfaceDrop {
        interface_object: LocalId,
        release: BoxRelease,
    },
    /// SSA phi node — selects a value based on which predecessor block was executed.
    /// Always appears at the start of a block; removed by de-SSA before codegen.
    Phi {
        dst: LocalId,
        args: Vec<(BlockId, MirOperand)>,
    },
    /// Increment refcount on a string value. Inserted by the RC insertion pass
    /// for string-typed copies. Codegen lowers to `rask_string_clone`.
    RcInc {
        local: LocalId,
    },
    /// Decrement refcount on a string value. Inserted by the RC insertion pass
    /// at last-use points. Codegen lowers to `rask_string_free`.
    RcDec {
        local: LocalId,
    },
    /// Release everything the value in `local` owns: a string's reference, a
    /// container and its elements, a `Heap` block and what is in it, a box and
    /// its value, a closure; an aggregate releases each of its parts, behind
    /// its tag where it has one. What each type owns is its layout's to say,
    /// so codegen walks the type; the pass that places this needs neither.
    ///
    /// A no-op for a value that owns nothing (a `Point`, an `i64?`).
    Drop {
        local: LocalId,
    },
    /// The variables of a block scope end here: the closing brace of a
    /// block, or where an inlined callee returned. Not a read of them. The
    /// free pass releases what only these held, then removes the marker, so
    /// nothing after it sees one.
    ScopeEnd {
        locals: Vec<LocalId>,
    },
    /// Take a reference to everything an aggregate holds, for a copy of it
    /// that is about to be handed to a keeper.
    ///
    /// The counterpart of `Drop`. A copy of a struct read out of
    /// storage somebody else owns — an element of a vector, say — shares that
    /// storage's strings. Handing the copy to `out.push(t)` gives `out` a second
    /// owner of each, and both release them (#1414). `RcInc` can't do it for
    /// the same reason `RcDec` can't release one: it takes a value, and where
    /// the strings sit is the layout's business.
    ///
    /// Codegen walks the same element map a container's own retain uses, so
    /// a copy of an aggregate is retained exactly the way a cloned vector
    /// retains its elements.
    RcIncContents {
        local: LocalId,
        /// Taken by the release pass for one hand-off: the keeper gets
        /// these references. Without it, the binding owns its copy for
        /// life (lowering's retain of a value copied out of a place).
        for_hand_off: bool,
    },
    /// Release what a slot holds, just before something else is written over it.
    ///
    /// `h.list = fresh` replaces a container the struct owned, and the struct's
    /// own release can't give the old one back: it runs where the struct dies
    /// and frees whatever is in the slot *then*, which is the new value. So the
    /// replacement is where the old value ends, and this is what says so.
    ///
    /// Neither of the other two fits. `RcDec` takes a value; `Drop`
    /// takes a whole local and walks all of it. This one names a slot, and the
    /// type is the field's own — carried here because a MIR local's type says
    /// nothing about what sits at a byte offset inside it, and a container
    /// field needs its kind or the walk steps over it.
    ReleaseSlot {
        addr: LocalId,
        offset: u32,
        ty: MirType,
    },
    /// A new aggregate starts here in `local`'s storage, every byte zero; the
    /// field stores that follow fill it in (ctrl.panic/U6).
    ///
    /// A struct literal stores each field right after evaluating it, so the
    /// next field's expression runs while the value is half built. The value
    /// is the frame's from here and armed from here, and a panic in that
    /// expression releases it: the fields not stored yet read as empty
    /// instead of whatever the stack held, or what the slot held on a loop's
    /// last turn, already freed.
    ///
    /// Only the unwind glue reads the zeroes, so codegen leaves them out where
    /// none can: a frame with no unwind record, or an aggregate that holds
    /// nothing to release.
    ZeroAggregate {
        local: LocalId,
    },
    /// The value in `local` left the frame here, moved by something the frame
    /// doesn't see do it: the body of a `for` over a sequence is a closure,
    /// and its `return out` moves the frame's `out` from inside that closure.
    /// The frame takes the early exit right after, and from the passes' side
    /// this is where `out` was handed over. Emits nothing.
    MovedOut {
        local: LocalId,
    },
    /// `body` runs only when `flag` is true: a release of a value that is the
    /// frame's on some paths into a join and not on others (a drop flag).
    /// Lives only inside a release pass: `ownership::Guards::finish` splits
    /// the block around it before the pass returns, so no other pass and no
    /// backend ever sees one.
    Guarded {
        flag: LocalId,
        body: Vec<MirStmt>,
    },
}

/// MIR statement — wraps a kind with source span.
#[derive(Debug, Clone)]
pub struct MirStmt {
    pub kind: MirStmtKind,
    pub span: Span,
}

impl MirStmt {
    pub fn new(kind: MirStmtKind, span: Span) -> Self {
        Self { kind, span }
    }

    /// Dummy span (0..0) for tests and synthetic transforms.
    pub fn dummy(kind: MirStmtKind) -> Self {
        Self { kind, span: Span::new(0, 0) }
    }
}

/// How an unwind releases what one record slot holds.
///
/// `stmts` read `placeholder` for the slot's value. Any other local they read
/// has to be one they define first; a release that needs more of the frame than
/// the one value isn't armed at all.
#[derive(Debug, Clone)]
pub struct UnwindRelease {
    pub placeholder: LocalId,
    pub stmts: Vec<MirStmt>,
}

/// A captured variable in a closure environment.
#[derive(Debug, Clone)]
pub struct ClosureCapture {
    pub local_id: LocalId,
    pub offset: u32,
    pub size: u32,
    /// The env slot holds the variable's *address*, not a copy of it.
    ///
    /// This is what makes a scope-limited closure borrow rather than copy: the
    /// body reads and writes through the pointer, so a write inside the closure
    /// is a write to the enclosing variable (#1038). `own` and `spawn` captures
    /// are by value — neither may alias the definer.
    ///
    /// A by-ref slot is 8 bytes whatever the variable's type.
    pub by_ref: bool,
    /// The checker says the captured value's type is Copy. Capturing one by
    /// value copies it and the frame keeps its own (`mem.closures/CM2`), so a
    /// heap environment's copy needs references of its own to the strings in
    /// it, the way a captured string does.
    pub copy: bool,
    /// The captured value is a lent parameter of the frame that built the
    /// closure: the caller's, held across the call (mem.closures/CM3). A
    /// closure that outlives that frame holds the caller's handle and points
    /// at the caller's value, so its environment must never free it. Once
    /// the frame is inlined into its caller the capture looks like the
    /// caller's own local, and freeing it freed the caller's Vec (#1679).
    pub lent: bool,
    /// What the environment owns in this slot, as a type with its containers
    /// named, or `None` when it owns nothing there. A carried capture was
    /// moved in (mem.closures/CM2), so the environment gives it back when the
    /// closure dies and copies it when the closure is cloned (CV2). Codegen
    /// turns it into the owned-entry list the closure's header carries; the
    /// runtime walks that list, the same one a `Vec` element type gets.
    pub owns: Option<crate::MirType>,
}

/// Lay out a closure environment: each capture at its own alignment, in
/// order. A by-ref capture is an address, so a word. This is the one layout:
/// codegen stores captures at these offsets and `LoadCapture` reads them back.
///
/// `items` is (local, type, by_ref, copy) per capture.
pub fn lay_out_captures(
    items: impl IntoIterator<Item = (LocalId, crate::MirType, bool, bool)>,
    target: rask_ast::Target,
) -> Vec<ClosureCapture> {
    let items: Vec<_> = items.into_iter().collect();
    let parts: Vec<(u32, u32)> = items
        .iter()
        .map(|(_, ty, by_ref, _)| {
            if *by_ref {
                (target.word(), target.word())
            } else {
                rask_layout::size_align_of(ty, target)
            }
        })
        .collect();
    let (offsets, _, _) = rask_layout::tuple_layout(parts.iter().copied());
    items
        .into_iter()
        .zip(parts)
        .zip(offsets)
        .map(|(((local_id, _, by_ref, copy), (size, _)), offset)| {
            ClosureCapture { local_id, offset, size, by_ref, copy, lent: false, owns: None }
        })
        .collect()
}

/// How a closure body reaches one of its captures.
///
/// The answers differ in what the environment slot holds and therefore
/// in where a write inside the body lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureAccess {
    /// The slot holds the value and the body only reads it.
    Value,
    /// A task block's capture (`spawn { … }`). The slot holds the value, as
    /// for `Value`, and the block owns it: it runs once, so it may give the
    /// value away, and the environment's drop glue frees only what it didn't.
    Taken,
    /// The slot holds a pointer into the frame that built the closure, so a
    /// write through it is a write to that frame's variable (mem.closures/MC1).
    Borrowed,
    /// The slot *is* the variable: an `own` closure moved the value in, so the
    /// environment is its home for as long as the closure lives. Loading the
    /// value out instead threw every write away, and a counter closure answered
    /// 1 forever however many times it was called.
    Owned,
    /// A pointer to a sequence loop's return-value slot, as for `Borrowed`,
    /// except the slot is empty until a `return` in the body fills it. A
    /// `Borrowed` slot always holds the variable's value, so the body holds
    /// it for the call; this one holds nothing the body could release.
    Out,
}

impl CaptureAccess {
    /// True when the body works through an address rather than a loaded value.
    pub fn is_addressed(self) -> bool {
        matches!(self, CaptureAccess::Borrowed | CaptureAccess::Owned | CaptureAccess::Out)
    }
}

/// MIR terminator kind — ends a basic block
#[derive(Debug, Clone)]
pub enum MirTerminatorKind {
    Return {
        value: Option<MirOperand>,
    },
    Goto {
        target: BlockId,
    },
    Branch {
        cond: MirOperand,
        then_block: BlockId,
        else_block: BlockId,
    },
    Switch {
        value: MirOperand,
        cases: Vec<(u64, BlockId)>,
        default: BlockId,
    },
    Unreachable,
    CleanupReturn {
        value: Option<MirOperand>,
        cleanup_chain: Vec<BlockId>,
    },
}

/// MIR terminator — wraps a kind with source span.
#[derive(Debug, Clone)]
pub struct MirTerminator {
    pub kind: MirTerminatorKind,
    pub span: Span,
}

impl MirTerminator {
    pub fn new(kind: MirTerminatorKind, span: Span) -> Self {
        Self { kind, span }
    }

    /// Dummy span (0..0) for tests and synthetic transforms.
    pub fn dummy(kind: MirTerminatorKind) -> Self {
        Self { kind, span: Span::new(0, 0) }
    }
}
