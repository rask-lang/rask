// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! MIR operands and rvalues.

use crate::MirType;
use rask_stdlib::mir_metadata::{CallShape, Receiver};

pub use crate::function::LocalId;

/// MIR operand - value that can be used
#[derive(Debug, Clone)]
pub enum MirOperand {
    Local(LocalId),
    Constant(MirConst),
}

/// MIR constant value
#[derive(Debug, Clone)]
pub enum MirConst {
    Int(i64),
    /// A 128-bit constant, already widened correctly for its type: an `i128`
    /// sign-extends from the literal, a `u128` zero-extends. The distinction is
    /// only visible here, where the MIR type is still in hand — Cranelift's
    /// integer types carry no signedness (#762).
    Int128(i128),
    Float(f64),
    Bool(bool),
    Char(char),
    String(String),
    /// A `bytes` literal. Same 16-byte value and static buffer as a string
    /// literal, without the UTF-8 promise (std.bytes/BY3).
    Bytes(Vec<u8>),
    /// What one element of a container is, for the constructor that builds
    /// it: the element's type with its containers still named
    /// (`MirType::Container`). Codegen turns it into the offsets of what each
    /// element owns; it never becomes a runtime value itself.
    Elem(MirType),
    /// What a closure environment owns in one capture slot of this type:
    /// the slot's share of the environment's own entry list, which lists a
    /// captured `Link?` where an element's list doesn't. Expanded like
    /// `Elem`.
    CaptureSlot(MirType),
}

impl MirConst {
    /// A string or bytes literal's contents. Both compile to a static buffer
    /// whose count never changes, so neither needs refcounting.
    pub fn static_buffer(&self) -> Option<&[u8]> {
        match self {
            MirConst::String(s) => Some(s.as_bytes()),
            MirConst::Bytes(b) => Some(b),
            _ => None,
        }
    }
}

/// How a field read hands its value back.
///
/// This used to be a bare `Option<u32>` called `field_size`, carrying two
/// different facts depending on which branch of codegen read it: "how many
/// bytes" in one place, "MIR already decided this is an aggregate" in another.
/// The two only stayed apart because a byte-offset check happened to separate
/// them.
#[derive(Debug, Clone, PartialEq)]
pub enum FieldAccess {
    /// No layout info — read a word at `field_index * 8`.
    Word,
    /// The field is this many bytes. It comes back loaded if it fits a
    /// register, and as an address if it doesn't.
    Sized(u32),
    /// The field lives in place — hand back its address whatever its size.
    /// A `T? or E` payload is this: `ok` and `err` can disagree about being an
    /// aggregate, so the size alone can't decide it (#383/#389).
    InPlace(u32),
    /// The field comes back loaded whatever its size — the mirror of
    /// `InPlace`. Only a 128-bit integer needs it: it is sixteen bytes and
    /// still a scalar, held in a register pair, so `Sized`'s "bigger than a
    /// word means an address" read handed back the field's address and
    /// `ledger.balance` printed a stack address (#933).
    InRegister(u32),
}

impl FieldAccess {
    /// How a field of this type comes back. Aggregates live in their own
    /// storage, so the address is the answer even for the small ones — a
    /// fieldless enum is one byte, and loading that byte as a value handed
    /// codegen a tag where it expected a pointer (#561).
    pub fn for_field(ty: &MirType, size: u32) -> FieldAccess {
        // A niche option is one word — the link itself, or the null address
        // for `none` — so it comes back loaded like a link, not addressed like
        // the tagged option its type reads as. Handed back as an address, a
        // `next: Link<Node>?` holding `none` looked present (#1397's debug
        // rendering walked a stack address as a node).
        if ty.niche_none().is_some() {
            FieldAccess::InRegister(size.min(8))
        } else if ty.passed_by_address() {
            FieldAccess::InPlace(size)
        } else {
            // Anything else is a scalar, and a scalar comes back loaded — the
            // size doesn't get a vote. `Sized` reads a size over a word as
            // "aggregate", which is right for the sites that build one without
            // a type to consult and wrong for the one scalar wider than a word.
            FieldAccess::InRegister(size)
        }
    }

    /// Does reading this field yield an address rather than a loaded value?
    pub fn is_address(&self) -> bool {
        match self {
            FieldAccess::Word => false,
            FieldAccess::Sized(size) => *size > 8,
            FieldAccess::InPlace(_) => true,
            FieldAccess::InRegister(_) => false,
        }
    }

    /// The field's size in bytes, when it's known.
    pub fn size(&self) -> Option<u32> {
        match self {
            FieldAccess::Word => None,
            FieldAccess::Sized(size)
            | FieldAccess::InPlace(size)
            | FieldAccess::InRegister(size) => Some(*size),
        }
    }
}

/// MIR rvalue - right-hand side of assignment
#[derive(Debug, Clone)]
pub enum MirRValue {
    Use(MirOperand),
    Ref(LocalId),
    Deref(MirOperand),
    BinaryOp {
        op: BinOp,
        left: MirOperand,
        right: MirOperand,
    },
    UnaryOp {
        op: UnaryOp,
        operand: MirOperand,
    },
    Cast {
        value: MirOperand,
        target_ty: MirType,
    },
    /// The same bits as another scalar of the same width (`transmute`).
    /// Float↔int is a register move, int↔int of one width is nothing at all.
    /// Aggregates never come through here: they go through memory.
    Bitcast {
        value: MirOperand,
        source_ty: MirType,
        target_ty: MirType,
    },
    /// Explicit lossy conversion (type.primitives CV5–CV10). Carries the source
    /// type so codegen has signedness/width without re-deriving it.
    Convert {
        value: MirOperand,
        source_ty: MirType,
        target_ty: MirType,
        kind: rask_ast::expr::ConvertKind,
    },
    Field {
        base: MirOperand,
        field_index: u32,
        /// Pre-computed byte offset from struct layout, when available.
        byte_offset: Option<u32>,
        /// How the field comes back.
        access: FieldAccess,
    },
    EnumTag {
        value: MirOperand,
    },
    /// An element of a run laid out back to back (a fixed array, a `[T]`'s
    /// buffer, lane vector): base_ptr + index * elem_size.
    ArrayIndex {
        base: MirOperand,
        index: MirOperand,
        elem_size: u32,
        /// The element lives in its slot (`MirType::stored_inline_in_array`),
        /// so the answer is its address, not a load. Said here because the
        /// base of a `[T]` read is a bare pointer that names no element type.
        inline: bool,
    },
    /// The address of a function, as a bare C function pointer — for the
    /// runtime, which calls it with the C ABI. A closure is `ClosureCreate`.
    FuncAddr(Callee),
    /// A present optional around a plain value: the tag, then the value as
    /// the payload. Only `assign_shapes` writes it, after the passes, so an
    /// assignment into an optional says whether it wraps instead of leaving
    /// codegen to work that out from the two sides' types.
    WrapSome(MirOperand),
}

#[derive(Debug, Clone, Copy)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
    And,
    Or,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    /// std.bits B1 — rotation, distinct from Shl/Shr in that bits wrap around
    /// the receiver's width instead of falling off the end.
    RotateLeft,
    RotateRight,
    /// type.integer-overflow OV5/SH2 — the escape hatches from the checked
    /// default. Same arithmetic as Add/Sub/Mul, with the overflow guard
    /// replaced: `Wrapping*` keeps the low bits, `Saturating*` pins to the
    /// receiver type's min or max, and the shift forms mask the amount to the
    /// width instead of trapping on it.
    WrappingAdd,
    WrappingSub,
    WrappingMul,
    WrappingShl,
    WrappingShr,
    SaturatingAdd,
    SaturatingSub,
    SaturatingMul,
    /// Answer the overflow flag itself rather than a number, so `checked_*` and
    /// `overflowing_*` can build their `T?` and `(T, bool)` from it. `Div`'s
    /// flag covers both ways integer division fails: a zero divisor, and the
    /// one signed pair whose quotient doesn't exist (MIN / -1).
    OverflowAdd,
    OverflowSub,
    OverflowMul,
    OverflowDiv,
}

#[derive(Debug, Clone, Copy)]
pub enum UnaryOp {
    Neg,
    Not,
    BitNot,
    // std.bits B1. These map to single machine instructions, so they're MIR
    // ops rather than runtime calls — and because codegen carries the real
    // width per value, each one counts over the receiver's own type rather
    // than whatever register it happens to sit in.
    // `count_zeros`/`leading_ones`/`trailing_ones` compose from these with
    // BitNot instead of getting variants of their own.
    CountOnes,
    LeadingZeros,
    TrailingZeros,
    ReverseBits,
    SwapBytes,
}

/// How a call takes rack nodes away from the code that made it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodesGone {
    /// Freed with the container element holding their rack:
    /// `spares.clear()` on a `Vec<Rack<T>>`.
    Freed,
    /// Their rack moves to another task, which cuts its links to and from
    /// everything left behind. The node layouts of the racks that left;
    /// `None` when one of them isn't a struct known here, so any may have.
    Left(Option<Vec<crate::StructLayoutId>>),
}

pub use rask_mono::FuncId;

/// What a call runs.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Callee {
    /// A function the program compiles: a monomorphized instance, or one
    /// lowering made. Facts about it are found by this id, never by a name.
    Func(FuncId),
    /// An operation nothing compiles from Rask: a native stdlib declaration
    /// (`Vec_push`), a builtin codegen expands (`print`), or a C runtime
    /// entry lowering calls by its own symbol (`rask_vec_get`). These names
    /// are one closed namespace the compiler owns, so a program function
    /// never lands here and can never be mistaken for one.
    Native(String),
    /// An `extern "C"` function, by its C symbol. Bypasses stdlib dispatch
    /// adaptation.
    Extern(String),
}

impl Callee {
    /// The program function called, if that's what this is.
    pub fn func(&self) -> Option<FuncId> {
        match self {
            Callee::Func(id) => Some(*id),
            _ => None,
        }
    }

    /// The native operation called, if that's what this is.
    pub fn native(&self) -> Option<&str> {
        match self {
            Callee::Native(name) => Some(name),
            _ => None,
        }
    }

    /// Is this the native operation `name`?
    pub fn is_native(&self, name: &str) -> bool {
        self.native() == Some(name)
    }

    /// The name a native or an `extern "C"` callee is called by. A program
    /// function has none: its link symbol is the backend's business.
    pub fn symbol(&self) -> Option<&str> {
        match self {
            Callee::Func(_) => None,
            Callee::Native(name) | Callee::Extern(name) => Some(name),
        }
    }
}

impl std::fmt::Display for Callee {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Callee::Func(id) => write!(f, "{id}"),
            Callee::Native(name) => write!(f, "{name}"),
            Callee::Extern(name) => write!(f, "extern {name}"),
        }
    }
}

/// Function reference for calls
#[derive(Debug, Clone)]
pub struct FunctionRef {
    pub callee: Callee,
    /// A `.clone()` that runs no code the program wrote, so clone elision may
    /// turn it into a move (comp.clone-elision CE3). Lowering says so from
    /// the receiver's checked type; nothing else may decide it from the name.
    pub elidable_clone: bool,
    /// The call answers a raw pointer, which points into the storage of its
    /// arguments (mem.unsafe/PT1). Lowering says so from the call's checked
    /// type, so liveness keeps those arguments alive while the pointer is.
    pub points_into_args: bool,
    /// The call takes rack nodes away from this side. MIR's own types don't
    /// say what a container's elements are, so lowering says so.
    pub nodes_gone: Option<NodesGone>,
    /// A call of a C function-like macro (struct.c-interop/PP4), as the
    /// checker typed it. Not a symbol: a pass after lowering folds it to a
    /// constant or calls a C function made for these argument types.
    pub c_macro: Option<Box<rask_c_parse::cexpr::MacroCall>>,
    /// A C runtime function called by its own symbol, a call lowering makes
    /// for itself (#1555). Set when `rask_runtime.h` declares the name;
    /// codegen declares it from that prototype, so it needs no dispatch row.
    pub runtime: bool,
    /// What the call does with its arguments and result, for the ownership
    /// passes. A stdlib method's is read off its declaration when the call is
    /// made; an operation lowering makes up states its own where it emits it
    /// (`borrowing`, `releasing`, `reading`, `like`). `None` is an ordinary function: it
    /// reads its arguments and the passes ask its body, if there is one.
    pub shape: Option<CallShape>,
    /// What a stdlib declaration with a Rask body says the call does that
    /// the body can't show (`@moves_out` on `Vec.remove_unordered`). The
    /// passes ask such a call's body everything else, so it has no shape; a
    /// call with a shape carries its effects there. Read both through
    /// `effects`.
    pub body_effects: rask_ast::decl::DeclaredEffects,
    /// How the C arguments and result line up with this call's operands and
    /// destination, for a runtime call (`crate::call_abi`).
    pub abi: crate::call_abi::CallAbi,
    /// What the program wrote for a runtime call lowering made from a
    /// method (`replace` for `rask_ptr_replace`), for messages.
    pub written: Option<&'static str>,
    /// The result is the address of a sync box's payload, which every handle
    /// to the box reaches. A box verb that loads a value out (`get`) is not.
    pub payload: bool,
}

impl FunctionRef {
    fn with_callee(callee: Callee, shape: Option<CallShape>, runtime: bool) -> Self {
        Self {
            callee,
            elidable_clone: false,
            points_into_args: false,
            nodes_gone: None,
            c_macro: None,
            runtime,
            shape,
            body_effects: rask_ast::decl::DeclaredEffects::NONE,
            abi: Default::default(),
            written: None,
            payload: false,
        }
    }

    /// Name the call in messages by what the program wrote.
    pub fn written_as(mut self, name: &'static str) -> Self {
        self.written = Some(name);
        self
    }

    /// A call of a function the program compiles that has no declaration
    /// to state its shape: one lowering made. The ownership passes ask its
    /// body what it does with its arguments.
    pub fn func(id: FuncId) -> Self {
        Self::with_callee(Callee::Func(id), None, false)
    }

    /// A call the checker bound to a function with a body in Rask, compiled
    /// as `id` from the declaration named `symbol` (the name before any type
    /// arguments, `Vec_remove_unordered` for every copy of it). The passes
    /// ask the body what the call does with its arguments and result: a
    /// declared shape can't say that `OrderedMap.remove`'s `mutate self`
    /// rewrites the map's fields, or that `get_clone` hands back a copy
    /// rather than the element. What a body can't show, its declaration's
    /// effects, the call carries for every copy. A bodiless stdlib
    /// declaration under the same symbol is a builtin whose name the program
    /// reused (`drop`, `skip`), and says nothing about this function.
    pub fn body(id: FuncId, symbol: &str) -> Self {
        let mut f = Self::with_callee(Callee::Func(id), None, false);
        if let Some(m) = rask_stdlib::mir_metadata::lookup(symbol).filter(|m| !m.bodiless) {
            f.body_effects = m.effects;
        }
        f
    }

    /// A native operation by name. A stdlib declaration's takes the shape
    /// the declaration gives; a runtime symbol (one `rask_runtime.h`
    /// declares) is called directly.
    pub fn native(name: impl Into<String>) -> Self {
        let name = name.into();
        let shape = rask_stdlib::mir_metadata::declared_shape(&name);
        let runtime = rask_stdlib::runtime_header::declares(&name);
        Self::with_callee(Callee::Native(name), shape, runtime)
    }

    /// Extern "C" call.
    pub fn extern_c(name: String) -> Self {
        Self::with_callee(Callee::Extern(name), None, false)
    }

    /// A runtime function by its C symbol, which `rask_runtime.h` declares.
    pub fn runtime(name: impl Into<String>) -> Self {
        let f = Self::native(name);
        debug_assert!(f.runtime, "`{}` isn't declared in rask_runtime.h", f.callee);
        f
    }

    /// The program function called, if that's what this is.
    pub fn func_id(&self) -> Option<FuncId> {
        self.callee.func()
    }

    /// Is this a call of the native operation `name`?
    pub fn is_native(&self, name: &str) -> bool {
        self.callee.is_native(name)
    }

    /// A copy of a closure: a written `.clone()` (`rask_closure_clone`) or
    /// the compiler's own, which runs no clone the program wrote
    /// (`rask_closure_copy`). Either is a second environment running the
    /// same body.
    pub fn copies_closure(&self) -> bool {
        self.is_native("rask_closure_clone") || self.is_native("rask_closure_copy")
    }

    /// The native operation called, if that's what this is.
    pub fn native_name(&self) -> Option<&str> {
        self.callee.native()
    }

    pub fn is_extern(&self) -> bool {
        matches!(self.callee, Callee::Extern(_))
    }

    /// This call, writing a link and recording the edge with its rack.
    pub fn storing_link(self) -> Self {
        let shape = self.shape.unwrap_or_else(CallShape::no_receiver).storing_link();
        Self { shape: Some(shape), ..self }
    }

    /// This call, writing through the raw pointer it is handed first.
    pub fn writing_pointee(self) -> Self {
        let shape = self.shape.unwrap_or_else(CallShape::no_receiver).writing_pointee();
        Self { shape: Some(shape), ..self }
    }

    /// This call, overwriting argument `i`'s storage in place.
    pub fn writing_into(self, i: u8) -> Self {
        let shape = self.shape.unwrap_or_else(CallShape::no_receiver).writing_into(i);
        Self { shape: Some(shape), ..self }
    }

    /// The argument whose storage this call overwrites in place, if any.
    pub fn writes_into(&self) -> Option<usize> {
        self.shape.and_then(|s| s.writes_into())
    }

    /// Does this call write through the raw pointer it is handed first?
    pub fn writes_pointee(&self) -> bool {
        self.shape.is_some_and(|s| s.writes_pointee())
    }

    /// This call, putting an owning value at its first pointer over storage
    /// that must hold nothing yet (`p.init(v)` with a `string` `T`).
    pub fn filling_pointee(self) -> Self {
        let shape = self.shape.unwrap_or_else(CallShape::no_receiver).filling_pointee();
        Self { shape: Some(shape), ..self }
    }

    /// Does this call put an owning value at its first pointer, dropping
    /// nothing there?
    pub fn fills_pointee(&self) -> bool {
        self.shape.is_some_and(|s| s.fills_pointee())
    }

    /// A runtime check reading its arguments' bytes, using none of them.
    pub fn probing(name: impl Into<String>) -> Self {
        Self::shaped(name, CallShape::no_receiver().probing())
    }

    /// Does this call put a node into a rack and hand back its link?
    pub fn places_node(&self) -> bool {
        self.effects().places_node
    }

    /// Does this call hand back a link to a node already in its receiver?
    pub fn finds_node(&self) -> bool {
        self.effects().finds_node
    }

    /// Does this call only look at its arguments' bytes?
    pub fn probes(&self) -> bool {
        self.shape.is_some_and(|s| s.probes())
    }

    /// This call, handing back a view into its receiver.
    pub fn viewing(self) -> Self {
        let shape = self.shape.unwrap_or_else(CallShape::borrows_receiver).viewing();
        Self { shape: Some(shape), ..self }
    }

    /// This call, with its C arguments and result lined up as `abi` says.
    pub fn with_abi(self, abi: crate::call_abi::CallAbi) -> Self {
        Self { abi, ..self }
    }

    /// This runtime call, which writes the string it makes through a
    /// `RaskStr *out` in front of its arguments.
    pub fn writing_string(self) -> Self {
        debug_assert!(self.runtime, "`{}` isn't declared in rask_runtime.h", self.callee);
        self.with_abi(crate::call_abi::CallAbi::STRING_OUT)
    }

    /// A call whose shape lowering states, because no declaration answers for it.
    pub fn shaped(name: impl Into<String>, shape: CallShape) -> Self {
        Self { shape: Some(shape), ..Self::native(name) }
    }

    /// A spelling lowering makes up for the stdlib operation `declared_as`
    /// (`rask_vec_get` for `Vec.get`, a `Shared<T, Local>`'s `rask_cell_set` for
    /// `Shared.set`): the same operation, so the same shape.
    pub fn like(name: impl Into<String>, declared_as: &str) -> Self {
        let shape = rask_stdlib::mir_metadata::declared_shape(declared_as)
            .unwrap_or_else(|| panic!("`{declared_as}` is declared nowhere in stdlib/*.rk"));
        Self::shaped(name, shape)
    }

    /// This call, with `shape` stated where it is emitted.
    pub fn with_shape(mut self, shape: CallShape) -> Self {
        self.shape = Some(shape);
        self
    }

    /// An operation that borrows its receiver, keeps nothing and hands back
    /// something fresh.
    pub fn borrowing(name: impl Into<String>) -> Self {
        Self::shaped(name, CallShape::borrows_receiver())
    }

    /// A copy of the receiver that points wherever the receiver did
    /// (a closure's clone shares its limits, mem.closures/CV2).
    pub fn copying(name: impl Into<String>) -> Self {
        Self::shaped(name, CallShape::copying())
    }

    /// Does the call hand back a copy of its receiver?
    pub fn copies_receiver(&self) -> bool {
        self.shape.is_some_and(|s| s.copies_receiver())
    }

    /// A free or a release: the call is the receiver's last use.
    pub fn releasing(name: impl Into<String>) -> Self {
        Self::shaped(name, CallShape::consumes_receiver())
    }

    /// A constructor or other call with no receiver that only reads its
    /// arguments.
    pub fn reading(name: impl Into<String>) -> Self {
        Self::shaped(name, CallShape::no_receiver())
    }

    /// A call with no receiver that keeps or frees the arguments at these
    /// positions and only reads the rest.
    pub fn keeping(name: impl Into<String>, positions: &[usize]) -> Self {
        Self::shaped(name, CallShape::giving(positions))
    }

    /// This call, handing back something made for it that `release` frees.
    pub fn handing_back(self, release: &'static str) -> Self {
        let shape = self.shape.unwrap_or_else(CallShape::no_receiver).handing_back(release);
        Self { shape: Some(shape), ..self }
    }

    /// Does the call keep the argument at `index`, as far as its shape says?
    pub fn gives(&self, index: usize) -> bool {
        self.shape.is_some_and(|s| s.gives(index))
    }

    /// Does the call borrow its receiver rather than consume it?
    pub fn borrows_receiver(&self) -> bool {
        self.shape.is_some_and(|s| s.receiver() == Receiver::Borrowed)
    }

    /// Does the call take its receiver away: `take self`, or a free?
    pub fn consumes_receiver(&self) -> bool {
        self.shape.is_some_and(|s| s.receiver() == Receiver::Consumed)
    }

    /// Does the call hand back an element it took out of its receiver?
    pub fn moves_out(&self) -> bool {
        self.effects().moves_out
    }

    /// What the call's declaration says it does, whether the passes trust
    /// its shape or ask its body.
    pub fn effects(&self) -> rask_ast::decl::DeclaredEffects {
        self.shape.map_or(self.body_effects, |s| s.effects())
    }

    /// Does the result point into storage an argument keeps owning?
    pub fn returns_a_view(&self) -> bool {
        self.shape.is_some_and(|s| s.returns_a_view())
    }

    /// Which argument the result points into, receiver first.
    pub fn viewed_argument(&self) -> Option<usize> {
        self.shape.and_then(|s| s.viewed_argument())
    }
}

/// A spelling lowering makes up, held in a table until the call is emitted,
/// with what the call it names does. The name and the fact are written side by
/// side where the table is, so neither can be read from the other.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Mint {
    name: &'static str,
    what: MintWhat,
    abi: crate::call_abi::CallAbi,
    /// The result is an address into argument 0's payload, which keeps
    /// owning it.
    payload: bool,
}

#[derive(Clone, Copy, Debug)]
enum MintWhat {
    /// The stdlib operation it realises.
    Like(&'static str),
    Borrowing,
}

impl Mint {
    pub(crate) const fn like(name: &'static str, declared_as: &'static str) -> Self {
        Self { name, what: MintWhat::Like(declared_as), abi: crate::call_abi::CallAbi::DIRECT, payload: false }
    }

    pub(crate) const fn borrowing(name: &'static str) -> Self {
        Self { name, what: MintWhat::Borrowing, abi: crate::call_abi::CallAbi::DIRECT, payload: false }
    }

    /// The access a sync box's acquire hands back: the payload's address.
    pub(crate) const fn box_payload(self) -> Self {
        Self { abi: crate::call_abi::CallAbi::BOX_PAYLOAD, payload: true, ..self }
    }

    /// A sync box's payload address, as a plain pointer: a word-sized
    /// payload's slot.
    pub(crate) const fn payload_address(self) -> Self {
        Self { payload: true, ..self }
    }

    pub(crate) fn call(self) -> FunctionRef {
        let f = match self.what {
            MintWhat::Like(declared_as) => FunctionRef::like(self.name, declared_as),
            MintWhat::Borrowing => FunctionRef::borrowing(self.name),
        };
        // A payload's address points into the box, which keeps owning it.
        let f = if self.payload { FunctionRef { payload: true, ..f.viewing() } } else { f };
        f.with_abi(self.abi)
    }
}
