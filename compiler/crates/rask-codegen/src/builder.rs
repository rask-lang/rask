// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Function builder — lowers MIR to Cranelift IR.

use cranelift::prelude::*;
use cranelift_codegen::ir::{AtomicRmwOp, FuncRef, Function, GlobalValue, InstBuilder, MemFlags, StackSlotData, StackSlotKind};
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_frontend::{FunctionBuilder as ClifFunctionBuilder, FunctionBuilderContext};
use std::collections::{HashMap, HashSet};

use rask_mir::FieldAccess;
use rask_mir::{BinOp, BlockId, ContainerKind, LocalId, MirConst, MirFunction, MirOperand, MirRValue, MirStmt, MirStmtKind, MirTerminator, MirTerminatorKind, MirType, UnaryOp};
use rask_layout::{StructLayout, EnumLayout};
use rask_types::Type as RaskType;
use crate::dispatch::{ArgAdapt, RetAdapt};
use crate::slot::LocalSlot;
use crate::types::mir_to_cranelift_type;
use crate::{CodegenError, CodegenResult};

/// Copy `size` bytes from `src_ptr + src_off` to `dst_ptr + dst_off`.
///
/// The one canonical aggregate byte-copy in the backend. It emits the full
/// 8→4→2→1 ladder, so every trailing size is covered. A hand-inlined copy that
/// skipped the 2-byte step silently dropped a byte for any size ≡ 2,3,6,7
/// (mod 8) (#365) — which is exactly the kind of bug that stays invisible
/// until someone adds a struct with an odd layout.
///
/// Route ALL aggregate copies through this. Do not re-inline the ladder.
pub(crate) fn copy_bytes(
    builder: &mut ClifFunctionBuilder,
    src_ptr: Value,
    src_off: i32,
    dst_ptr: Value,
    dst_off: i32,
    size: u32,
) {
    let size = size as i32;
    let mut off = 0i32;
    for (chunk, ty) in [(8, types::I64), (4, types::I32), (2, types::I16), (1, types::I8)] {
        while size - off >= chunk {
            let val = builder.ins().load(ty, MemFlags::new(), src_ptr, src_off + off);
            builder.ins().store(MemFlags::new(), val, dst_ptr, dst_off + off);
            off += chunk;
        }
    }
}

// Checked-arithmetic panic messages (type.overflow). Registered as string
// globals unconditionally (see `register_strings`) so the message prints in
// both debug and release builds — OV4 requires consistent behavior.
//
// Each names the type that overflowed and the range it holds. Native used to
// print "integer overflow in addition" and nothing else, where the interpreter
// printed "integer overflow: 200 + 100 exceeds u8 range [0, 255]" for the same
// event — a user who hit one natively had no way to tell which of the
// expression's widths ran out. The operand values can't be in a static message,
// but the type and its range can, and those are what the reader needs.
pub(crate) const OV_DIV_ZERO: &str = "division by zero";
/// How every overflow message starts, codegen's own and the runtime's
/// operand-carrying ones (`rask_panic_overflow_*` in runtime.c, int128.c).
const OV_PREFIX: &str = "integer overflow: ";
/// `rask_panic_shift_amount`.
const OV_SHIFT_PREFIX: &str = "shift amount ";

/// Which arithmetic check a panic message came from, if any. Comptime reports
/// these under their own codes (type.overflow/CT1); the messages are written
/// here and in the runtime, so this is where they're read back.
pub fn arithmetic_fault(message: &str) -> Option<crate::ArithmeticFault> {
    if message == OV_DIV_ZERO {
        Some(crate::ArithmeticFault::DivisionByZero)
    } else if message.starts_with(OV_PREFIX) || message.starts_with(OV_SHIFT_PREFIX) {
        Some(crate::ArithmeticFault::Overflow)
    } else {
        None
    }
}
/// mem.unsafe, debug-mode safety: a raw-pointer access through null. Worded
/// as the interpreter words it.
pub(crate) const PTR_NULL_READ: &str = "null pointer read";
pub(crate) const PTR_NULL_WRITE: &str = "null pointer write";
/// mem.unsafe/PT7: an access through a pointer outside the block it came from.
pub(crate) const PTR_OOB_READ: &str = "raw pointer read outside the storage it points into";
pub(crate) const PTR_OOB_WRITE: &str = "raw pointer write outside the storage it points into";

/// Which check fired, for picking the message.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum OvKind {
    Add,
    Sub,
    Mul,
    Neg,
    DivMinByNegOne,
    Shift,
}

/// The operator symbols the runtime formatter splices between the operands.
/// Registered as string globals alongside the messages below.
pub(crate) const OVERFLOW_OP_SYMBOLS: &[&str] = &["+", "-", "*", "/"];

/// Build the seven messages for one integer type, and the accessor over them.
macro_rules! overflow_messages {
    ($($ty:literal, $bits:literal, $unsigned:literal, $range:literal;)*) => {
        /// Every overflow message codegen can emit, registered up front.
        ///
        /// The full sentences are what the 128-bit helper path and the
        /// unknown-width fallback still emit whole. Everything else emits a
        /// `tail` (below) and lets the runtime splice the operands in front.
        pub(crate) const OVERFLOW_MESSAGES: &[&str] = &[
            OV_DIV_ZERO,
            PTR_NULL_READ,
            PTR_NULL_WRITE,
            PTR_OOB_READ,
            PTR_OOB_WRITE,
            $(
                concat!("integer overflow: addition exceeds ", $ty, " range ", $range),
                concat!("integer overflow: subtraction exceeds ", $ty, " range ", $range),
                concat!("integer overflow: multiplication exceeds ", $ty, " range ", $range),
                concat!("integer overflow: negation exceeds ", $ty, " range ", $range),
                concat!("integer overflow: dividing ", $ty, " MIN by -1 exceeds ", $ty, " range ", $range),
                concat!("shift amount exceeds ", $ty, " bit width (", stringify!($bits), ")"),
                // F3 tails: the static half of an operand-carrying message.
                concat!($ty, " range ", $range),
                concat!($ty, " bit width (", stringify!($bits), ")"),
            )*
        ];

        /// The "<type> range [min, max]" half of an overflow message, for the
        /// runtime formatter to put the operands in front of.
        ///
        /// Every width has one; the guards pick the i64 or the i128 formatter
        /// from the operand's own Cranelift type.
        pub(crate) fn overflow_range_tail(bits: u32, unsigned: bool) -> Option<&'static str> {
            match (bits, unsigned) {
                $( ($bits, $unsigned) => Some(concat!($ty, " range ", $range)), )*
                _ => None,
            }
        }

        /// The "<type> bit width (n)" half of a shift-amount message. Capped at
        /// 64 bits: a 128-bit shift amount is itself an i128, and the formatter
        /// for that case would have no caller worth its weight.
        pub(crate) fn shift_width_tail(bits: u32, unsigned: bool) -> Option<&'static str> {
            if bits > 64 {
                return None;
            }
            match (bits, unsigned) {
                $( ($bits, $unsigned) => Some(concat!($ty, " bit width (", stringify!($bits), ")")), )*
                _ => None,
            }
        }

        /// The message for one check on one integer type.
        ///
        /// `bits` and `unsigned` come from the reconciled operand type at the
        /// operation, so they name the width that actually ran out rather than
        /// the widest one in the expression.
        pub(crate) fn overflow_message(kind: OvKind, bits: u32, unsigned: bool) -> &'static str {
            match (bits, unsigned) {
                $(
                    ($bits, $unsigned) => match kind {
                        OvKind::Add => concat!("integer overflow: addition exceeds ", $ty, " range ", $range),
                        OvKind::Sub => concat!("integer overflow: subtraction exceeds ", $ty, " range ", $range),
                        OvKind::Mul => concat!("integer overflow: multiplication exceeds ", $ty, " range ", $range),
                        OvKind::Neg => concat!("integer overflow: negation exceeds ", $ty, " range ", $range),
                        OvKind::DivMinByNegOne => concat!("integer overflow: dividing ", $ty, " MIN by -1 exceeds ", $ty, " range ", $range),
                        OvKind::Shift => concat!("shift amount exceeds ", $ty, " bit width (", stringify!($bits), ")"),
                    },
                )*
                // Not a width the language has. Falling back to the i64 wording
                // beats printing a range that isn't this type's.
                _ => match kind {
                    OvKind::Add => "integer overflow in addition",
                    OvKind::Sub => "integer overflow in subtraction",
                    OvKind::Mul => "integer overflow in multiplication",
                    OvKind::Neg => "integer overflow in negation",
                    OvKind::DivMinByNegOne => "integer overflow in division (MIN / -1)",
                    OvKind::Shift => "shift amount exceeds bit width",
                },
            }
        }
    };
}

overflow_messages! {
    "i8",   8,   false, "[-128, 127]";
    "i16",  16,  false, "[-32768, 32767]";
    "i32",  32,  false, "[-2147483648, 2147483647]";
    "i64",  64,  false, "[-9223372036854775808, 9223372036854775807]";
    "i128", 128, false, "[-170141183460469231731687303715884105728, 170141183460469231731687303715884105727]";
    "u8",   8,   true,  "[0, 255]";
    "u16",  16,  true,  "[0, 65535]";
    "u32",  32,  true,  "[0, 4294967295]";
    "u64",  64,  true,  "[0, 18446744073709551615]";
    "u128", 128, true,  "[0, 340282366920938463463374607431768211455]";
}

/// The fallbacks, also registered so an unexpected width still finds a global.
pub(crate) const OVERFLOW_FALLBACKS: &[&str] = &[
    "integer overflow in addition",
    "integer overflow in subtraction",
    "integer overflow in multiplication",
    "integer overflow in negation",
    "integer overflow in division (MIN / -1)",
    "shift amount exceeds bit width",
];

/// What a call site needs of a program function's declaration: it passes
/// aggregates by pointer even when the caller's own local is a scalar, and
/// the caller of a function that answers through a destination pointer
/// needs the result's size before the call (#1109).
pub(crate) struct ProgramFn {
    pub params: Vec<MirType>,
    pub ret: MirType,
    /// Lowered from a stdlib function written in Rask. Its source has no
    /// file to name, so a panic in it is reported at the user's call into
    /// it (#2880).
    pub stdlib_body: bool,
}

/// Every declared function, imported into the function being built: one
/// table per kind of callee (`rask_mir::Callee`), so a program function
/// never shares a namespace with a runtime entry or a C import.
pub(crate) struct FuncRefs {
    /// Runtime and stdlib entries, by the name lowering or codegen calls
    /// them by.
    pub natives: HashMap<String, FuncRef>,
    pub funcs: HashMap<rask_mir::FuncId, FuncRef>,
    pub externs: HashMap<String, FuncRef>,
    /// C-convention thunks, by the program function they enter.
    pub c_entries: HashMap<rask_mir::FuncId, FuncRef>,
}

impl FuncRefs {
    /// The runtime or stdlib entry `name`.
    pub fn get(&self, name: &str) -> Option<&FuncRef> {
        self.natives.get(name)
    }

    /// What a call to `callee` calls.
    pub fn callee(&self, callee: &rask_mir::Callee) -> Option<FuncRef> {
        match callee {
            rask_mir::Callee::Func(id) => self.funcs.get(id),
            rask_mir::Callee::Native(name) => self.natives.get(name),
            rask_mir::Callee::Extern(name) => self.externs.get(name),
        }
        .copied()
    }
}

/// Read-only context bundling parameters for lowering functions.
struct CodegenCtx<'a> {
    var_map: &'a HashMap<LocalId, Variable>,
    locals: &'a [rask_mir::MirLocal],
    /// Parameters live in their own list, so `locals` alone never resolves one.
    params: &'a [rask_mir::MirLocal],
    program_fns: &'a HashMap<rask_mir::FuncId, ProgramFn>,
    func_refs: &'a FuncRefs,
    struct_layouts: &'a [StructLayout],
    enum_layouts: &'a [EnumLayout],
    /// The checker's name for each type id, so a resolved type's head can be
    /// read off it rather than off its rendering.
    type_names: &'a HashMap<rask_types::TypeId, String>,
    /// What frees each declared handle, by its id (`rask_mono::drop_names`).
    handle_releases: &'a rask_mono::drop_names::HandleReleases,
    string_globals: &'a HashMap<String, GlobalValue>,
    string_header_globals: &'a HashMap<Vec<u8>, GlobalValue>,
    element_offset_globals: &'a HashMap<Vec<i32>, GlobalValue>,
    comptime_globals: &'a HashMap<String, GlobalValue>,
    vtable_globals: &'a HashMap<String, GlobalValue>,
    panicking_fns: &'a HashSet<String>,
    stack_slot_map: &'a HashMap<LocalId, (LocalSlot, u32)>,
    /// Locals that hold an address rather than a value — see
    /// `rask_mir::transform::addr_taken`.
    addr_taken: &'a rask_mir::transform::addr_taken::AddrTaken,
    block_map: &'a HashMap<BlockId, Block>,
    /// The file the statement being lowered came from, for panic locations.
    source_file: Option<&'a str>,
    sources: Option<&'a rask_ast::SourceMap>,
    current_line: u32,
    current_col: u32,
    /// The block's inlined-for call (`FunctionBuilder::inlined_site`): where
    /// a statement with no file of its own is reported.
    site: Option<(&'a str, u32, u32)>,
    /// Where this frame keeps the outer call site while it calls a stdlib
    /// body; present when it makes such a call.
    site_save: Option<LocalSlot>,
    /// The function is a stdlib body written in Rask: nothing in it has a
    /// source line, so its panics report the user's call into it.
    in_stdlib_body: bool,
    ret_ty: &'a MirType,
    /// The caller's destination for an aggregate return, when the return goes
    /// through one. Block param zero of the entry block (#1109).
    dst_param: Option<Value>,
    is_entry: bool,
    /// An `extern "C"` export: its body is bracketed with the FFI panic
    /// boundary, so a panic inside aborts rather than unwinding into C frames.
    is_extern_c: bool,
    /// A debug build: raw-pointer null checks are on (mem.unsafe).
    debug_checks: bool,
    /// See `FunctionBuilder::inline_atomics`.
    inline_atomics: bool,
    /// 128-bit vector instructions are there to use (`FunctionBuilder`).
    vector_lanes: bool,
    adapt_table: &'a HashMap<String, (ArgAdapt, RetAdapt)>,
    /// How a call to a C function crosses the C ABI, for the ones with a
    /// struct parameter or result. Absent means a plain scalar signature (#948).
    c_abi_plans: &'a HashMap<String, rask_mir::c_call::CallPlan>,
    /// Each layout's field types as MIR types (`MirContext::field_types`).
    field_types: &'a rask_mir::FieldTypes,
    /// The frame's unwind record (ctrl.panic/U6), when it owns anything a
    /// panic would have to release: `[next | run | slot…]`, pushed on entry
    /// and popped before every return.
    unwind_rec: Option<LocalSlot>,
}

/// Result of adapting a stdlib call for the typed runtime API.
enum CallAdapt {
    /// No special post-call handling needed
    None,
    /// Result is void* — load the i64 value from the returned pointer
    DerefResult,
    /// compare-exchange: the call returned the value it observed, and wrote
    /// whether the swap happened into this slot. Build the `T or T` the
    /// signature promises — Ok(old) when it swapped, Err(actual) when it
    /// didn't. `PopOutParam` was standing in here and handed back the success
    /// flag as the value, so `compare_exchange(5, 9, …)` reported that it had
    /// found 1.
    CasResult(LocalSlot),
    /// An atomic handed back its payload's bits in a word: a float or a
    /// struct (mem.atomics/GA2) as its raw bytes, an integer extended. Turn
    /// them into the destination's value.
    AtomicBits,
    /// Result is void* — wrap as Option: NULL→None(tag=1), non-NULL→Some(tag=0, deref)
    DerefOption,
    /// Pop-style: value written to this stack slot by callee
    PopOutParam(LocalSlot),
    /// The callee copied an element straight into the destination `T?`'s
    /// payload and returned 1 (wrote) or 0 (nothing). Only the tag is left.
    OptionOutParam(LocalSlot),
    /// String out-param: callee wrote 16-byte RaskStr to this slot.
    /// Result is the slot address (pointer), not a loaded value.
    StringOutParam(LocalSlot),
    /// Result is void* pointing to 16-byte string element in Vec.
    /// Copy to dst's stack slot.
    DerefStringElement,
    /// The return points at a sync box's payload (or its staged working copy).
    /// A payload with its own storage binds the destination to the pointer, so
    /// the block's writes land in the box; a word-sized one takes a load.
    BoxPayloadPtr,
    /// A receive: call returned a channel status; the payload was written
    /// into the given slot. Build a `T or E` Result in dst — status==OK →
    /// Ok(payload), else Err of the variant the status
    /// names. A bare tag once reported a drained closed channel as "channel is
    /// empty" (#1067).
    TryRecvResult(LocalSlot),
    /// The call returned a status (RetAdapt::Status). Build a `void or E`
    /// from it: a send, a sleep.
    Status,
    /// parse: the call returned 0/1; the value was written into the given slot.
    /// Build a `T or ParseError` — status==0 → Ok(value), else Err.
    /// Carries the slot and the type the runtime wrote there.
    ParseResult(LocalSlot, Type),
    /// Same idea for a string out-param: the call returned 0/1 and wrote a
    /// 16-byte RaskStr into the given slot. Build a `string or E` — status==0
    /// → Ok(string), else Err. Used by `io.read_line`, where the error case is
    /// end of input. The second slot carries the failure message, so a real
    /// `IoError.Other(msg)` can be built instead of a guessed variant.
    StringResult(LocalSlot, LocalSlot),
    /// join/cancel: the call returned how the task ended and wrote its value
    /// into the first slot and any panic message into the second (a 16-byte
    /// RaskStr). Build a `T or JoinError` in dst.
    JoinOutcome(LocalSlot, LocalSlot),
    /// try_send: the call returned the channel's status and, on a refusal,
    /// left the value where it was (the address passed in, and its size).
    /// Build a
    /// `void or TrySendError<T>`: Ok, or the variant the status names carrying
    /// the value back.
    TrySend(Option<(Value, u32)>),
}

/// A runtime call whose arguments are adapted by code written for it
/// (`FunctionBuilder::adapt_by_hand`) instead of from its dispatch entry.
#[derive(Clone, Copy)]
enum HandAdapt {
    LinkRegisterStruct,
    LinkGuarded,
    OwnedSever,
    RackInsert,
    Send,
    TrySend,
    Receive,
    Parse,
    JoinOutcome,
}

/// Which calls are adapted by hand, by MIR name. One list: it decides both
/// that a call is adapted here and how.
fn hand_adaptation(name: &str) -> Option<HandAdapt> {
    if rask_stdlib::mir_metadata::lookup(name).is_some_and(|m| m.effects.places_node) {
        return Some(HandAdapt::RackInsert);
    }
    Some(match name {
        "rask_link_register_struct" | "rask_link_forget_struct" => HandAdapt::LinkRegisterStruct,
        "rask_link_guarded" => HandAdapt::LinkGuarded,
        "rask_owned_sever" => HandAdapt::OwnedSever,
        "Sender_send" => HandAdapt::Send,
        "Sender_try_send" => HandAdapt::TrySend,
        "Receiver_receive" | "Receiver_try_receive" => HandAdapt::Receive,
        n if rask_mir::parse_runtime::writes(n).is_some() => HandAdapt::Parse,
        "Handle_join" | "Handle_cancel" => HandAdapt::JoinOutcome,
        _ => return None,
    })
}

/// Whether `name`'s call is adapted by hand rather than from its entry.
pub(crate) fn hand_adapted(name: &str) -> bool {
    hand_adaptation(name).is_some()
}

/// An atomic operation codegen emits as the instruction (`atomic_inline`).
struct InlineAtomic {
    verb: AtomicVerb,
    /// The payload's width as an integer.
    ty: Type,
    /// The payload is a signed integer, so its bits widen by sign.
    signed: bool,
}

#[derive(Clone, Copy)]
enum AtomicVerb {
    Load,
    Store,
    Rmw(AtomicRmwOp),
    Cas,
}

use rask_mono::runtime_abi::{
    RASK_MEMORY_ORDER_ACQUIRE, RASK_MEMORY_ORDER_ACQ_REL, RASK_MEMORY_ORDER_RELEASE,
    RASK_CHAN_CANCELLED, RASK_CHAN_EMPTY, RASK_CHAN_FULL, RASK_CHAN_OK, RASK_JOIN_OK, RASK_JOIN_PANICKED, RASK_STROUT_EOF,
};

pub struct FunctionBuilder<'a> {
    func: &'a mut Function,
    builder_ctx: FunctionBuilderContext,
    mir_fn: &'a MirFunction,
    /// Where each instruction's `SourceLoc` points: a file and an offset in it.
    srclocs: crate::debug_info::SrcLocTable,
    func_refs: &'a FuncRefs,
    /// Struct layouts from monomorphization
    struct_layouts: &'a [StructLayout],
    /// Enum layouts from monomorphization
    enum_layouts: &'a [EnumLayout],
    type_names: &'a HashMap<rask_types::TypeId, String>,
    handle_releases: &'a rask_mono::drop_names::HandleReleases,
    /// String literal data (content → GlobalValue for the data address)
    string_globals: &'a HashMap<String, GlobalValue>,
    string_header_globals: &'a HashMap<Vec<u8>, GlobalValue>,
    element_offset_globals: &'a HashMap<Vec<i32>, GlobalValue>,
    /// Comptime global data (const name → GlobalValue for the data address)
    comptime_globals: &'a HashMap<String, GlobalValue>,
    /// VTable data globals (vtable name → GlobalValue for the vtable address)
    vtable_globals: &'a HashMap<String, GlobalValue>,
    /// MIR names of stdlib functions that can panic at runtime
    panicking_fns: &'a HashSet<String>,
    program_fns: &'a HashMap<rask_mir::FuncId, ProgramFn>,

    /// Map MIR block IDs to Cranelift blocks
    block_map: HashMap<BlockId, Block>,
    /// Map MIR locals to Cranelift variables
    var_map: HashMap<LocalId, Variable>,

    /// Stack slots allocated for aggregate locals (struct, enum, result, etc.)
    /// Maps LocalId → (LocalSlot, byte_size) so calls returning aggregates can
    /// memcpy into the caller's slot instead of storing a dangling callee pointer.
    stack_slot_map: HashMap<LocalId, (LocalSlot, u32)>,

    /// Current source location tracked from SourceLocation statements
    current_line: u32,
    current_col: u32,

    /// The program's source files, for panic locations
    sources: Option<&'a rask_ast::SourceMap>,
    /// The calls each inlined block was copied for (`rask_mir::InlineSites`).
    inline_sites: Option<&'a HashMap<BlockId, Vec<rask_ast::Span>>>,

    /// Table-driven call adaptation (populated from dispatch::stdlib_entries)
    adapt_table: HashMap<String, (ArgAdapt, RetAdapt)>,

    /// C functions taking or returning a struct by value, and how each goes.
    c_abi_plans: &'a HashMap<String, rask_mir::c_call::CallPlan>,

    /// Each layout's field types as MIR types, for the ownership walks.
    field_types: &'a rask_mir::FieldTypes,

    /// `rask_preempt_requested`, when the runtime provides it. Every function
    /// entry and loop back-edge checks it (conc.runtime/P3).
    preempt_flag: Option<GlobalValue>,
    /// The runtime's thread-local `rask_stack_limit`, on a target whose
    /// runtime keeps one. Every function entry checks it (ctrl.panics/S5).
    stack_limit: Option<GlobalValue>,
    /// A debug build: `ptr_check` is emitted (mem.unsafe).
    debug_checks: bool,
    /// An integer atomic's load, store, swap, fetch or compare-exchange is
    /// the instruction itself rather than a call into atomic.c (#1639). Off
    /// in a sim build, where each of those calls is a point the seed may
    /// switch tasks at, and a task spinning on an inlined flag would never
    /// let the task that sets it run.
    inline_atomics: bool,
    /// The target has 128-bit vector registers every build of it can use
    /// (SSE2 on x86_64, NEON on aarch64), so a `LaneOp` becomes vector
    /// instructions there (type.simd/DT1).
    vector_lanes: bool,
}

/// No C function in this program takes or returns a struct by value.
static NO_C_ABI_PLANS: std::sync::LazyLock<HashMap<String, rask_mir::c_call::CallPlan>> =
    std::sync::LazyLock::new(HashMap::new);

impl<'a> CodegenCtx<'a> {
    /// Point panic locations at `span`, in whichever file it is from. A span
    /// with no file (synthesized, or stdlib) falls back to the call the block
    /// was inlined for, else clears the location rather than reading its
    /// offset against some other file's lines.
    fn locate(&mut self, span: rask_ast::Span) {
        let own = self.sources.and_then(|s| s.locate(span));
        match own.or(self.site) {
            Some((file, line, col)) => {
                self.source_file = Some(file);
                self.current_line = line;
                self.current_col = col;
            }
            None => {
                self.source_file = None;
                self.current_line = 0;
                self.current_col = 0;
            }
        }
    }

    /// The machine the code is for: the one lowering laid the types out for.
    fn target(&self) -> rask_ast::Target {
        self.field_types.target
    }

    /// The layouts and their field types, for `elem_offsets`.
    fn shapes(&self) -> crate::elem_offsets::Shapes<'a> {
        crate::elem_offsets::Shapes {
            layouts: self.struct_layouts,
            enums: self.enum_layouts,
            fields: self.field_types,
        }
    }
}

/// No field types: a builder that wasn't handed lowering's table.
static NO_FIELD_TYPES: rask_mir::FieldTypes =
    rask_mir::FieldTypes { target: rask_ast::Target::LP64, structs: Vec::new(), variants: Vec::new(), struct_links: Vec::new(), struct_racks: Vec::new(), struct_offsets: Vec::new() };

impl<'a> FunctionBuilder<'a> {
    /// The machine the code is for: the one lowering laid the types out for.
    fn target(&self) -> rask_ast::Target {
        self.field_types.target
    }

    pub fn new(
        func: &'a mut Function,
        mir_fn: &'a MirFunction,
        func_refs: &'a FuncRefs,
        struct_layouts: &'a [StructLayout],
        enum_layouts: &'a [EnumLayout],
        type_names: &'a HashMap<rask_types::TypeId, String>,
        handle_releases: &'a rask_mono::drop_names::HandleReleases,
        string_globals: &'a HashMap<String, GlobalValue>,
    string_header_globals: &'a HashMap<Vec<u8>, GlobalValue>,
    element_offset_globals: &'a HashMap<Vec<i32>, GlobalValue>,
        comptime_globals: &'a HashMap<String, GlobalValue>,
        vtable_globals: &'a HashMap<String, GlobalValue>,
        panicking_fns: &'a HashSet<String>,
        program_fns: &'a HashMap<rask_mir::FuncId, ProgramFn>,
    ) -> CodegenResult<Self> {
        Ok(FunctionBuilder {
            func,
            builder_ctx: FunctionBuilderContext::new(),
            srclocs: Default::default(),
            mir_fn,
            func_refs,
            struct_layouts,
            enum_layouts,
            type_names,
            handle_releases,
            string_globals,
            string_header_globals,
            element_offset_globals,
            comptime_globals,
            vtable_globals,
            panicking_fns,
            program_fns,
            block_map: HashMap::new(),
            var_map: HashMap::new(),
            stack_slot_map: HashMap::new(),
            current_line: 0,
            current_col: 0,
            sources: None,
            inline_sites: None,
            adapt_table: crate::dispatch::build_adapt_table(),
            c_abi_plans: &NO_C_ABI_PLANS,
            field_types: &NO_FIELD_TYPES,
            preempt_flag: None,
            stack_limit: None,
            debug_checks: false,
            inline_atomics: true,
            vector_lanes: false,
        })
    }

    /// Each layout's field types as MIR types (`MirContext::field_types`).
    pub fn set_field_types(&mut self, field_types: &'a rask_mir::FieldTypes) {
        self.field_types = field_types;
    }

    /// Check for preemption at function entry and on loop back-edges.
    pub fn set_debug_checks(&mut self, on: bool) {
        self.debug_checks = on;
    }

    /// See the `inline_atomics` field.
    pub fn set_inline_atomics(&mut self, on: bool) {
        self.inline_atomics = on;
    }

    /// See the `vector_lanes` field.
    pub fn set_vector_lanes(&mut self, on: bool) {
        self.vector_lanes = on;
    }

    pub fn set_preempt_flag(&mut self, flag: GlobalValue) {
        self.preempt_flag = Some(flag);
    }

    pub fn set_stack_limit(&mut self, limit: GlobalValue) {
        self.stack_limit = Some(limit);
    }

    /// `if sp - below < rask_stack_limit { rask_stack_overflow_at(..) }`,
    /// leaving the builder in the block after it. `below` is how far under
    /// the stack pointer the code that follows will reach before it checks
    /// again: zero in a function's own entry, where the frame is already
    /// pushed, and the frame's size in the trampoline of one too big to push
    /// unchecked. The location is the function's declaration, the same one
    /// the interpreter names when it runs out of stacks.
    pub(crate) fn emit_stack_check(
        builder: &mut ClifFunctionBuilder,
        limit: GlobalValue,
        overflow: FuncRef,
        below: i64,
        location: Option<(GlobalValue, u32, u32)>,
    ) {
        let addr = builder.ins().tls_value(types::I64, limit);
        let limit_val = builder.ins().load(types::I64, MemFlags::trusted(), addr, 0);
        let sp = builder.ins().get_stack_pointer(types::I64);
        let reach = if below > 0 { builder.ins().iadd_imm(sp, -below) } else { sp };
        let low = builder.ins().icmp(IntCC::UnsignedLessThan, reach, limit_val);
        let slow = builder.create_block();
        let cont = builder.create_block();
        builder.set_cold_block(slow);
        builder.ins().brif(low, slow, &[], cont, &[]);
        builder.switch_to_block(slow);
        builder.seal_block(slow);
        let (file, line, col) = match location {
            Some((gv, line, col)) => (builder.ins().global_value(types::I64, gv), line, col),
            None => (builder.ins().iconst(types::I64, 0), 0, 0),
        };
        let line = builder.ins().iconst(types::I32, line as i64);
        let col = builder.ins().iconst(types::I32, col as i64);
        builder.ins().call(overflow, &[file, line, col]);
        builder.ins().trap(TrapCode::user(1).unwrap());
        builder.switch_to_block(cont);
        builder.seal_block(cont);
    }

    /// Where a stack overflow in this function is reported: its declaration.
    fn declaration_location(&self) -> Option<(GlobalValue, u32, u32)> {
        let span = self.mir_fn.span;
        if span.end == 0 {
            return None;
        }
        let (file, line, col) = self.sources?.locate(span)?;
        Some((*self.string_globals.get(file)?, line, col))
    }

    /// The C-ABI call plans, when the program imports a header whose
    /// functions take or return a struct by value.
    pub fn set_c_abi_plans(&mut self, plans: &'a HashMap<String, rask_mir::c_call::CallPlan>) {
        self.c_abi_plans = plans;
    }

    /// `if rask_preempt_requested { rask_preempt_point() }`, leaving the builder
    /// in the block after it. The flag is zero unless a fiber has run past its
    /// budget, so this is a load and a branch not taken.
    fn emit_preempt_check(builder: &mut ClifFunctionBuilder, flag: GlobalValue, point: FuncRef) {
        let addr = builder.ins().global_value(types::I64, flag);
        let up = builder.ins().load(types::I32, MemFlags::trusted(), addr, 0);
        let slow = builder.create_block();
        let cont = builder.create_block();
        builder.set_cold_block(slow);
        builder.ins().brif(up, slow, &[], cont, &[]);
        builder.switch_to_block(slow);
        builder.seal_block(slow);
        builder.ins().call(point, &[]);
        builder.ins().jump(cont, &[]);
        builder.switch_to_block(cont);
        builder.seal_block(cont);
    }

    pub fn set_sources(&mut self, sources: &'a rask_ast::SourceMap) {
        self.sources = Some(sources);
    }

    pub fn set_inline_sites(&mut self, sites: &'a HashMap<BlockId, Vec<rask_ast::Span>>) {
        self.inline_sites = Some(sites);
    }

    /// `rask_call_site_enter` at the location being lowered, when it has one.
    /// Returns the save slot's address, for the `rask_call_site_leave` after.
    fn enter_call_site(builder: &mut ClifFunctionBuilder, ctx: &CodegenCtx) -> Option<Value> {
        let gv = ctx.string_globals.get(ctx.source_file?)?;
        let slot = ctx.site_save?;
        let enter = ctx.func_refs.get("rask_call_site_enter")?;
        let save = slot.addr(builder, 0);
        let file_ptr = builder.ins().global_value(types::I64, *gv);
        let line_val = builder.ins().iconst(types::I32, ctx.current_line as i64);
        let col_val = builder.ins().iconst(types::I32, ctx.current_col as i64);
        builder.ins().call(*enter, &[save, file_ptr, line_val, col_val]);
        Some(save)
    }

    /// Where a statement of `block` with no source file of its own is
    /// reported: the innermost call it was inlined for that is in the
    /// program's own sources.
    fn inlined_site(
        sources: Option<&'a rask_ast::SourceMap>,
        sites: Option<&'a HashMap<BlockId, Vec<rask_ast::Span>>>,
        block: BlockId,
    ) -> Option<(&'a str, u32, u32)> {
        let sources = sources?;
        sites?.get(&block)?.iter().find_map(|span| sources.locate(*span))
    }

    /// Build the Cranelift IR from MIR.
    /// The places this function's `SourceLoc`s name, for the line table.
    pub fn take_srclocs(&mut self) -> crate::debug_info::SrcLocTable {
        std::mem::take(&mut self.srclocs)
    }

    pub fn build(&mut self) -> CodegenResult<()> {
        let target = self.target();
        // A scalar whose address a closure environment holds lives in memory,
        // not in an SSA value — `transform::addr_taken` has already rewritten
        // its reads to loads and its writes to stores, so all that is left here
        // is to give it the storage those refer to. `analyze` is the same
        // function the rewrite used, so the two cannot disagree about which
        // locals hold a value and which hold an address (#1038).
        let addr_taken = rask_mir::transform::addr_taken::analyze(self.mir_fn);
        // A by-ref capture the rewrite never prepared has no correct lowering —
        // the environment would hold the scalar's value while the closure body
        // loads through it as a pointer. Say so here rather than emit it.
        if let Some(id) = rask_mir::transform::addr_taken::unprepared_capture(self.mir_fn) {
            return Err(CodegenError::UnsupportedFeature(format!(
                "closure in `{}` captures {:?} by reference, but that local is \
                 still written as a value — `transform::addr_taken` did not see \
                 this `ClosureCreate`, so a pass moved it here after the rewrite",
                self.mir_fn.name, id,
            )));
        }

        // Pre-compute stack allocation sizes before builder borrows self.func.
        // Entries: (local_id, byte size, alignment) for each aggregate local.
        // A local nothing in the body names gets no slot. SSA leaves each
        // original local behind once it has renamed it into versions, and a
        // slot apiece tripled the frame of a function holding a 32K array.
        let mentioned = rask_mir::analysis::uses::mentioned_locals(self.mir_fn);
        let mut stack_allocs: Vec<(LocalId, u32, u32)> = self.mir_fn.locals.iter()
            .filter(|l| !l.is_param)
            .filter(|l| mentioned.contains(&l.id))
            // A borrowed local's storage is the frame that built the closure,
            // so it gets no slot here. Leaving it one puts a slot address in
            // `stack_slot_map` while the variable points at the caller's data,
            // and each site reads whichever of the two it happens to consult.
            .filter(|l| !addr_taken.borrowed.contains(&l.id))
            .filter_map(|l| {
                let size = l.ty.needs_slot().then(|| rask_layout::size_of(&l.ty, target));
                size.filter(|&s| s > 0).map(|s| (l.id, s, rask_layout::align_of(&l.ty, target)))
            })
            .collect();
        // An owned address-taken scalar needs a slot of its own — that is the
        // storage the rewritten loads and stores refer to. `params` is a subset
        // of `locals`, so iterating only `locals` covers both without listing
        // a parameter twice.
        for local in self.mir_fn.locals.iter() {
            if addr_taken.owned.contains(&local.id) {
                stack_allocs.push((local.id, rask_layout::size_of(&local.ty, target).max(1), rask_layout::align_of(&local.ty, target)));
            }
        }

        // Collect cleanup-only blocks (appear in CleanupReturn chains)
        // and their transitive sub-blocks (handler/done blocks reachable
        // from cleanup blocks). These are excluded from normal codegen
        // and processed as part of shared cleanup blocks instead.
        //
        // A block is cleanup-only IFF every path reaching it goes through a
        // CleanupReturn terminator. Blocks reachable from both cleanup and
        // normal paths (e.g. post-cleanup continuation points listed in a
        // chain) must stay in the normal block_map so non-cleanup Gotos can
        // still target them.
        let chain_members: HashSet<BlockId> = self.mir_fn.blocks.iter()
            .filter_map(|b| {
                if let MirTerminatorKind::CleanupReturn { cleanup_chain, .. } = &b.terminator.kind {
                    Some(cleanup_chain.iter().copied())
                } else {
                    None
                }
            })
            .flatten()
            .collect();
        // Walk forward from the entry over ordinary edges. Anything found this
        // way is on a normal path and keeps its place in the main block map.
        let mut normal_reachable: HashSet<BlockId> = HashSet::new();
        {
            let mut queue = vec![self.mir_fn.entry_block];
            while let Some(bid) = queue.pop() {
                if !normal_reachable.insert(bid) {
                    continue;
                }
                if let Some(b) = self.mir_fn.blocks.iter().find(|b| b.id == bid) {
                    // A CleanupReturn's chain is the cleanup path, not a normal
                    // successor — that's the whole distinction being drawn here.
                    if !matches!(b.terminator.kind, MirTerminatorKind::CleanupReturn { .. }) {
                        queue.extend(rask_mir::analysis::cfg::successors(&b.terminator));
                    }
                }
            }
        }

        // Then forward from each cleanup chain member. Everything reachable
        // that isn't also on a normal path belongs to the cleanup sub-CFG.
        //
        // This used to run backwards — a block joined the set once *all* its
        // predecessors were in it. A loop inside the cleanup path defeats that:
        // the loop header's back edge comes from a block that can't be admitted
        // until the header is, so neither ever is. The body stayed in the main
        // block map while its entry moved to the cleanup map, and the jump
        // between them was emitted into nothing — leaving a block with no
        // terminator for Cranelift to reject (#538).
        let mut cleanup_only: HashSet<BlockId> = HashSet::new();
        {
            let mut queue: Vec<BlockId> = chain_members.iter().copied().collect();
            while let Some(bid) = queue.pop() {
                if normal_reachable.contains(&bid) || !cleanup_only.insert(bid) {
                    continue;
                }
                if let Some(b) = self.mir_fn.blocks.iter().find(|b| b.id == bid) {
                    queue.extend(rask_mir::analysis::cfg::successors(&b.terminator));
                }
            }
        }

        // Deduplicate cleanup chains: map each unique chain to a shared block.
        let mut cleanup_chain_blocks: HashMap<Vec<BlockId>, cranelift_codegen::ir::Block> =
            HashMap::new();

        let declared_at = self.declaration_location();
        let mut builder = ClifFunctionBuilder::new(self.func, &mut self.builder_ctx);

        // Create blocks (skip cleanup-only blocks — handled via shared cleanup blocks)
        for mir_block in &self.mir_fn.blocks {
            if cleanup_only.contains(&mir_block.id) {
                continue;
            }
            let block = builder.create_block();
            self.block_map.insert(mir_block.id, block);
        }

        // Create shared cleanup blocks for each unique chain.
        for mir_block in &self.mir_fn.blocks {
            if let MirTerminatorKind::CleanupReturn { cleanup_chain, .. } = &mir_block.terminator.kind {
                if !cleanup_chain.is_empty() && !cleanup_chain_blocks.contains_key(cleanup_chain) {
                    let shared_block = builder.create_block();
                    cleanup_chain_blocks.insert(cleanup_chain.clone(), shared_block);
                }
            }
        }

        // Declare all variables (locals)
        for (idx, local) in self.mir_fn.locals.iter().enumerate() {
            let var = Variable::new(idx);
            // An address-taken scalar's variable holds the address of its slot,
            // not the value — same convention an aggregate local already uses.
            let ty = if addr_taken.contains(local.id) {
                types::I64
            } else {
                mir_to_cranelift_type(&local.ty)?
            };
            builder.declare_var(var, ty);
            self.var_map.insert(local.id, var);
        }

        // Entry block - add parameters as block params
        let entry_block = self.block_map.get(&self.mir_fn.entry_block)
            .ok_or_else(|| CodegenError::UnsupportedFeature("Entry block not found".to_string()))?;
        builder.switch_to_block(*entry_block);

        // Append parameters to the entry block. Binding them is a separate step
        // below: an address-taken parameter has to be stored into its slot, and
        // the slot doesn't exist until the loop after this one has run.
        // The destination pointer, when the caller supplies one, is block param
        // zero — the same position the signature puts it in (#1109).
        let dst_param = if !self.mir_fn.is_entry
            && Self::returns_through_dst(&self.mir_fn.ret_ty, target)
        {
            Some(builder.append_block_param(*entry_block, types::I64))
        } else {
            None
        };

        let mut incoming: Vec<(LocalId, Value)> = Vec::with_capacity(self.mir_fn.params.len());
        for param in &self.mir_fn.params {
            let param_ty = mir_to_cranelift_type(&param.ty)?;
            let block_param = builder.append_block_param(*entry_block, param_ty);
            incoming.push((param.id, block_param));
        }

        // Allocate stack slots for aggregate locals (structs, enums, arrays)
        // and for address-taken scalars. These are represented as pointers
        // (i64) — the variable holds the address of the storage.
        // Cranelift aligns every slot to at least a word; a SIMD local asks
        // for more, and an `@align(64)` one more than the frame has
        // (`LocalSlot`).
        for (local_id, size, align) in &stack_allocs {
            let slot = LocalSlot::new(&mut builder, *size, *align);
            self.stack_slot_map.insert(*local_id, (slot, *size));
            let addr = slot.addr(&mut builder, 0);
            let var = self.var_map[local_id];
            builder.def_var(var, addr);
        }

        // One slot keeps the outer call site across every call this frame
        // makes into a stdlib body or a closure (`rask_call_site_enter`). The calls don't
        // nest within a frame, so they share it.
        let in_stdlib_body = self.mir_fn.span.file_id >= rask_stdlib::stubs::STDLIB_FILE_ID_BASE;
        let enters_stdlib = !in_stdlib_body && self.mir_fn.blocks.iter()
            .flat_map(|b| b.statements.iter())
            .any(|s| match &s.kind {
                MirStmtKind::Call { func, .. } => func.func_id()
                    .and_then(|id| self.program_fns.get(&id))
                    .is_some_and(|f| f.stdlib_body),
                MirStmtKind::ClosureCall { .. } => true,
                _ => false,
            });
        let site_save = enters_stdlib.then(|| LocalSlot::new(&mut builder, 16, 8));

        // Bind parameters.
        for (param_id, block_param) in incoming {
            let var = *self.var_map.get(&param_id)
                .ok_or_else(|| CodegenError::UnsupportedFeature("Parameter variable not found".to_string()))?;
            if let Some((ss, _)) = self.stack_slot_map.get(&param_id) {
                if addr_taken.owned.contains(&param_id) {
                    // The variable holds the slot address, so the argument goes
                    // *into* the slot — `func f(n: i32) { let c = || { n = 1 } }`
                    // has to start from the value the caller passed.
                    ss.store(&mut builder, block_param, 0);
                    continue;
                }
            }
            builder.def_var(var, block_param);
        }

        let mut ctx = CodegenCtx {
            var_map: &self.var_map,
            locals: &self.mir_fn.locals,
            params: &self.mir_fn.params,
            program_fns: self.program_fns,
            func_refs: self.func_refs,
            struct_layouts: self.struct_layouts,
            enum_layouts: self.enum_layouts,
            type_names: self.type_names,
            handle_releases: self.handle_releases,
            string_globals: self.string_globals,
            string_header_globals: self.string_header_globals,
            element_offset_globals: self.element_offset_globals,
            comptime_globals: self.comptime_globals,
            vtable_globals: self.vtable_globals,
            panicking_fns: self.panicking_fns,
            stack_slot_map: &self.stack_slot_map,
            addr_taken: &addr_taken,
            block_map: &self.block_map,
            source_file: None,
            sources: self.sources,
            current_line: self.current_line,
            current_col: self.current_col,
            site: None,
            site_save,
            in_stdlib_body,
            ret_ty: &self.mir_fn.ret_ty,
            dst_param,
            is_entry: self.mir_fn.is_entry,
            is_extern_c: self.mir_fn.is_extern_c,
            debug_checks: self.debug_checks,
            inline_atomics: self.inline_atomics,
            vector_lanes: self.vector_lanes,
            adapt_table: &self.adapt_table,
            c_abi_plans: self.c_abi_plans,
            field_types: self.field_types,
            unwind_rec: None,
        };
        // ctrl.panics/S5: the frame is pushed; is there room under it?
        if let (Some(limit), Some(overflow)) = (self.stack_limit, ctx.func_refs.get("rask_stack_overflow_at").copied()) {
            Self::emit_stack_check(&mut builder, limit, overflow, 0, declared_at);
        }

        // ctrl.panic/U6: before anything else, so the frame's ensures, pushed
        // later, run ahead of it on a panic and still see what it owns.
        ctx.unwind_rec = Self::push_unwind_record(&mut builder, self.mir_fn, &ctx);

        // ctrl.panic/A1: an exported symbol is entered from C, so the frames
        // between here and any panic handler belong to the C caller. Mark the
        // boundary on the way in — `rask_panic` aborts instead of longjmping
        // over them. `lower_terminator` clears it on every normal return.
        if ctx.is_extern_c {
            if let Some(fr) = ctx.func_refs.get("rask_ffi_boundary_enter") {
                builder.ins().call(*fr, &[]);
            }
        }

        // Preemption safe points (conc.runtime/P3). One at entry, so a task
        // that keeps calling is caught at its next call. One on every edge
        // back to a block already laid out, which is every loop's back edge,
        // so a loop that calls nothing is caught at its next iteration.
        let preempt = self.preempt_flag.zip(self.func_refs.get("rask_preempt_point").copied());
        let position: HashMap<BlockId, usize> = self.mir_fn.blocks.iter()
            .enumerate()
            .map(|(i, b)| (b.id, i))
            .collect();
        if let Some((flag, point)) = preempt {
            Self::emit_preempt_check(&mut builder, flag, point);
        }

        // Lower each block (skip cleanup-only blocks)
        for (here, mir_block) in self.mir_fn.blocks.iter().enumerate() {
            if cleanup_only.contains(&mir_block.id) {
                continue;
            }

            let cl_block = self.block_map[&mir_block.id];

            if mir_block.id != self.mir_fn.entry_block {
                builder.switch_to_block(cl_block);
            }

            // Lower statements
            ctx.site = Self::inlined_site(self.sources, self.inline_sites, mir_block.id);
            for stmt in &mir_block.statements {
                builder.set_srcloc(self.srclocs.loc(stmt.span));
                ctx.locate(stmt.span);
                Self::lower_stmt(&mut builder, stmt, &ctx)?;
            }

            // Lower terminator
            builder.set_srcloc(self.srclocs.loc(mir_block.terminator.span));
            if let Some((flag, point)) = preempt {
                let loops_back = rask_mir::analysis::cfg::successors(&mir_block.terminator)
                    .into_iter()
                    .any(|s| position.get(&s).is_some_and(|&p| p <= here));
                if loops_back {
                    Self::emit_preempt_check(&mut builder, flag, point);
                }
            }
            Self::lower_terminator(&mut builder, &mir_block.terminator, &ctx, &cleanup_chain_blocks)?;
        }

        // Emit shared cleanup blocks. Each unique cleanup chain gets one
        // entry Cranelift block. Cleanup blocks may contain sub-CFGs
        // (e.g. else handler branching for ER2), which get their own
        // Cranelift blocks.
        //
        // Create Cranelift blocks for all cleanup sub-blocks first so
        // Branch terminators can reference them.
        //
        // Per chain, not once for the whole function. The same `ensure` shows
        // up in several chains — an inner `with` puts its own release in front
        // of the outer one — and with one Cranelift block per MIR block the
        // second chain lowered its statements and its `return` on top of the
        // first chain's, right after that block's terminator (#836).
        let mut all_cleanup_blocks: Vec<cranelift_codegen::ir::Block> = Vec::new();

        for (chain, &shared_block) in &cleanup_chain_blocks {
            // What this chain can reach: its own members, plus the sub-blocks
            // (handler and done blocks) hanging off them.
            let mut used: HashSet<BlockId> = HashSet::new();
            {
                let mut queue: Vec<BlockId> = chain.clone();
                while let Some(bid) = queue.pop() {
                    if !used.insert(bid) {
                        continue;
                    }
                    if let Some(b) = self.mir_fn.blocks.iter().find(|b| b.id == bid) {
                        for succ in rask_mir::analysis::cfg::successors(&b.terminator) {
                            if cleanup_only.contains(&succ) {
                                queue.push(succ);
                            }
                        }
                    }
                }
            }
            let mut cleanup_block_map: HashMap<BlockId, cranelift_codegen::ir::Block> =
                HashMap::new();
            for &bid in &used {
                let cl_block = builder.create_block();
                all_cleanup_blocks.push(cl_block);
                cleanup_block_map.insert(bid, cl_block);
            }

            builder.switch_to_block(shared_block);

            // Add return value as block parameter if function returns a value
            // (main is called from C as void — never returns a value)
            let is_entry = self.mir_fn.is_entry;
            let through_dst = !is_entry
                && Self::returns_through_dst(&self.mir_fn.ret_ty, target);
            let ret_param = if !matches!(self.mir_fn.ret_ty, MirType::Void)
                && !is_entry
                && !through_dst
            {
                let ret_cl_ty = mir_to_cranelift_type(&self.mir_fn.ret_ty)?;
                Some(builder.append_block_param(shared_block, ret_cl_ty))
            } else {
                None
            };

            // Targets resolve to this chain's copies first. A cleanup block's
            // terminator goes through the same lowering as any other block's,
            // so a `switch` in an inlined `match` is a switch here too.
            let mut cleanup_targets = self.block_map.clone();
            cleanup_targets.extend(cleanup_block_map.iter().map(|(k, v)| (*k, *v)));
            // The sources stay: a panic in a function an `ensure`
            // calls is reported where it happens, whichever path ran the
            // body (#1950). Dropping them here printed `panic: not yet
            // implemented` with no location for every panic in a cleanup.
            let mut cleanup_ctx = CodegenCtx {
                current_line: 0,
                current_col: 0,
                block_map: &cleanup_targets,
                ..ctx
            };

            // Jump from shared entry to the first cleanup block in the chain
            if let Some(&first_block) = chain.first().and_then(|bid| cleanup_block_map.get(bid)) {
                builder.ins().jump(first_block, &[]);
            } else {
                // Empty chain — just return
                Self::emit_unwind_pop(&mut builder, &cleanup_ctx);
                if let Some(val) = ret_param {
                    builder.ins().return_(&[val]);
                } else {
                    builder.ins().return_(&[]);
                }
                continue;
            }

            // Which chain member each used block hangs off: the member itself,
            // or the first one it's reachable from. An `Unreachable` ends that
            // member's sub-CFG and continues with the next member.
            let owner_of = |bid: BlockId| -> Option<usize> {
                chain.iter().position(|cid| {
                    let mut visited = HashSet::new();
                    let mut queue = vec![*cid];
                    while let Some(qid) = queue.pop() {
                        if qid == bid {
                            return true;
                        }
                        if !visited.insert(qid) {
                            continue;
                        }
                        if let Some(qb) = self.mir_fn.blocks.iter().find(|b| b.id == qid) {
                            for succ in rask_mir::analysis::cfg::successors(&qb.terminator) {
                                if cleanup_only.contains(&succ) {
                                    queue.push(succ);
                                }
                            }
                        }
                    }
                    false
                })
            };

            // Chain members in order, then the sub-blocks hanging off them.
            let chain_set: HashSet<BlockId> = chain.iter().copied().collect();
            let mut order: Vec<BlockId> = chain.clone();
            let mut rest: Vec<BlockId> =
                used.iter().copied().filter(|b| !chain_set.contains(b)).collect();
            rest.sort_by_key(|b| b.0);
            order.extend(rest);

            for bid in order {
                let Some(mir_block) = self.mir_fn.blocks.iter().find(|b| b.id == bid) else {
                    continue;
                };
                let Some(&cl_block) = cleanup_block_map.get(&bid) else {
                    continue;
                };
                let owner = match chain.iter().position(|c| *c == bid) {
                    Some(i) => i,
                    None => match owner_of(bid) {
                        Some(i) => i,
                        None => continue,
                    },
                };

                builder.switch_to_block(cl_block);
                cleanup_ctx.site = Self::inlined_site(self.sources, self.inline_sites, mir_block.id);
                for stmt in &mir_block.statements {
                    builder.set_srcloc(self.srclocs.loc(stmt.span));
                    cleanup_ctx.locate(stmt.span);
                    Self::lower_stmt(&mut builder, stmt, &cleanup_ctx)?;
                }

                match &mir_block.terminator.kind {
                    // End of this ensure's sub-CFG: the next chain member, or
                    // the function's own return once the chain is done.
                    MirTerminatorKind::Unreachable => {
                        match chain.get(owner + 1).and_then(|n| cleanup_block_map.get(n)) {
                            Some(&next_cl) => {
                                builder.ins().jump(next_cl, &[]);
                            }
                            None => match ret_param {
                                Some(val) => {
                                    Self::emit_unwind_pop(&mut builder, &cleanup_ctx);
                                    builder.ins().return_(&[val]);
                                }
                                None => {
                                    Self::emit_unwind_pop(&mut builder, &cleanup_ctx);
                                    builder.ins().return_(&[]);
                                }
                            },
                        }
                    }
                    // Leaving from inside a cleanup returns what the function
                    // was already returning.
                    MirTerminatorKind::Return { .. } | MirTerminatorKind::CleanupReturn { .. } => {
                        Self::emit_unwind_pop(&mut builder, &cleanup_ctx);
                        match ret_param {
                            Some(val) => {
                                builder.ins().return_(&[val]);
                            }
                            None => {
                                builder.ins().return_(&[]);
                            }
                        }
                    }
                    _ => {
                        Self::lower_terminator(
                            &mut builder, &mir_block.terminator, &cleanup_ctx, &cleanup_chain_blocks,
                        )?;
                    }
                }
            }
        }

        // Now seal all blocks (all predecessors are known)
        for mir_block in &self.mir_fn.blocks {
            if let Some(&cl_block) = self.block_map.get(&mir_block.id) {
                builder.seal_block(cl_block);
            }
        }
        for &shared_block in cleanup_chain_blocks.values() {
            builder.seal_block(shared_block);
        }
        for &cl_block in &all_cleanup_blocks {
            builder.seal_block(cl_block);
        }

        builder.finalize();
        Ok(())
    }

    fn lower_stmt(
        builder: &mut ClifFunctionBuilder,
        stmt: &MirStmt,
        ctx: &CodegenCtx,
    ) -> CodegenResult<()> {
        match &stmt.kind {
            MirStmtKind::Assign { dst, rvalue } => Self::lower_assign(builder, dst, rvalue, ctx)?,

            MirStmtKind::Store { addr, offset, value, store_size, .. } => Self::lower_store(builder, addr, offset, value, *store_size, ctx)?,

            // Array element store: base_ptr[index * elem_size] = value
            MirStmtKind::ArrayStore { base, index, elem_size, inline, value } => {
                let base_val = builder.use_var(*ctx.var_map.get(base)
                    .ok_or_else(|| CodegenError::UnsupportedFeature("ArrayStore: base not found".to_string()))?);
                let idx_val = Self::lower_operand_typed(builder, index, Some(types::I64), ctx)?;
                let val = Self::lower_operand(builder, value, ctx)?;
                let elem_sz = builder.ins().iconst(types::I64, *elem_size as i64);
                let offset = builder.ins().imul(idx_val, elem_sz);
                let addr = builder.ins().iadd(base_val, offset);
                // An element that lives *in* its slot is a value, and the operand
                // is its address — copy the bytes. Storing the pointer put the
                // constructing slot's address where the element belongs, so
                // `a[1] = 5` on a `[i64?; 3]` read back as an address (#783).
                if *inline {
                    Self::copy_bytes(builder, val, 0, addr, 0, *elem_size);
                } else if let 1 | 2 | 4 = *elem_size {
                    // The address above already accounts for `elem_size`; the
                    // store has to as well. A full-word store into a 4-byte
                    // element wrote over the next one, so `a[1] = 9` on a
                    // `[i32; 4]` blanked `a[2]` (#902).
                    Self::store_narrow(builder, val, addr, 0, *elem_size);
                } else {
                    let flags = MemFlags::new();
                    builder.ins().store(flags, val, addr, 0);
                }
            }

            MirStmtKind::LaneOp { dst, op, left, right, elem, lanes } => {
                Self::lower_lane_op(builder, *dst, *op, left, right.as_ref(), elem, *lanes, ctx)?;
            }

            MirStmtKind::Call { dst, func, args } => {
                Self::lower_call(builder, dst.as_ref(), func, args, ctx)?;
            }

            // ── Resource tracking ──────────────────────────────────────
            // Whether an `ensure`'s value was consumed on the way out. The flag
            // lives in the frame that owns the value: the token is the address
            // of an 8-byte slot, and the ensure thunk captures that address, so
            // a panic unwinding the frame reads the live flag. It used to be an
            // index into one process-wide 256-entry table that never recycled
            // an index, so from the 256th `ensure` on every value read as "not
            // consumed" and its cleanup ran a second time (a `detach` after
            // `join`, a `close` after `close`).

            MirStmtKind::ResourceRegister { dst, .. } => {
                let slot = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    8,
                    3,
                )));
                let zero = builder.ins().iconst(types::I64, 0);
                slot.store(builder, zero, 0);
                let addr = slot.addr(builder, 0);
                let var = ctx.var_map.get(dst)
                    .ok_or_else(|| CodegenError::UnsupportedFeature(
                        "Resource register destination not found".to_string()
                    ))?;
                builder.def_var(*var, addr);
            }

            MirStmtKind::ResourceConsume { resource_id } => {
                let addr = builder.use_var(*ctx.var_map.get(resource_id)
                    .ok_or_else(|| CodegenError::UnsupportedFeature(
                        "Resource ID variable not found".to_string()
                    ))?);
                let one = builder.ins().iconst(types::I64, 1);
                builder.ins().store(MemFlags::trusted(), one, addr, 0);
            }

            // ── Cleanup stack ──────────────────────────────────────────
            // EnsurePush/Pop track the cleanup scope during MIR construction.
            // At codegen time, the cleanup chain is already materialized in
            // CleanupReturn terminators, so these are no-ops.
            MirStmtKind::EnsurePush { .. } | MirStmtKind::EnsurePop => {}

            // ── Runtime ensure hooks (panic unwind) ────────────────────
            // Register a hook so the cleanup runs if the scope unwinds on a
            // panic (ctrl.panic/U1). The env is a frame-local block laid out
            // the way MIR's `lay_out_captures` says: each capture's value
            // (aggregate → address) at its offset and width.
            MirStmtKind::EnsureHookRegister { thunk, captures } => {
                let env_size = captures.iter().map(|c| c.offset + c.size).max().unwrap_or(0).max(8);
                let env_ss = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    env_size,
                    3, // 8-byte alignment
                )));
                for c in captures {
                    let var = ctx.var_map.get(&c.local_id).ok_or_else(|| {
                        CodegenError::UnsupportedFeature("EnsureHookRegister capture not found".to_string())
                    })?;
                    let val = builder.use_var(*var);
                    env_ss.store(builder, val, c.offset as i32);
                }
                let env_addr = env_ss.addr(builder, 0);
                let thunk_ref = ctx.func_refs.funcs.get(thunk)
                    .ok_or_else(|| CodegenError::FunctionNotFound(thunk.to_string()))?;
                let thunk_ptr = builder.ins().func_addr(types::I64, *thunk_ref);
                let push_ref = ctx.func_refs.get("rask_ensure_push")
                    .ok_or_else(|| CodegenError::FunctionNotFound("rask_ensure_push".to_string()))?;
                builder.ins().call(*push_ref, &[thunk_ptr, env_addr]);
            }

            // ctrl.panic/U6: one store each into the frame's record.
            MirStmtKind::UnwindArm { slot, value, .. } => {
                if let Some(rec) = ctx.unwind_rec {
                    let var = ctx.var_map.get(value).ok_or_else(|| {
                        CodegenError::UnsupportedFeature("UnwindArm value not found".to_string())
                    })?;
                    let val = builder.use_var(*var);
                    let vty = builder.func.dfg.value_type(val);
                    let val64 = if vty == types::I64 {
                        val
                    } else if vty.is_int() && vty.bytes() < 8 {
                        builder.ins().uextend(types::I64, val)
                    } else {
                        return Err(CodegenError::UnsupportedFeature(format!(
                            "UnwindArm of a {} value: a record slot holds one word", vty
                        )));
                    };
                    let off = rask_mir::transform::unwind::slot_offset(*slot, ctx.target());
                    rec.store(builder, val64, off as i32);
                }
            }
            MirStmtKind::UnwindDisarm { slot } => {
                if let Some(rec) = ctx.unwind_rec {
                    let zero = builder.ins().iconst(types::I64, 0);
                    let off = rask_mir::transform::unwind::slot_offset(*slot, ctx.target());
                    rec.store(builder, zero, off as i32);
                }
            }
            // Only the unwind glue reads these zeroes: none without a record,
            // and nothing to read in an aggregate that holds nothing.
            // Only the ownership passes read it.
            MirStmtKind::MovedOut { .. } => {}
            MirStmtKind::Guarded { .. } => {
                return Err(CodegenError::UnsupportedFeature(
                    "a guarded release reached codegen; its pass should have split the block".to_string(),
                ));
            }
            MirStmtKind::ZeroAggregate { local } => {
                if ctx.unwind_rec.is_none() {
                    return Ok(());
                }
                let Some(entry) = ctx.locals.iter().find(|l| l.id == *local) else {
                    return Ok(());
                };
                let ty = entry.ty.clone();
                if !Self::holds_string_mir(&ty, ctx, 0) {
                    return Ok(());
                }
                let base = Self::lower_operand(builder, &MirOperand::Local(*local), ctx)?;
                let size = rask_layout::size_of(&entry.ty, ctx.target()) as i32;
                let zero = builder.ins().iconst(types::I64, 0);
                let mut off = 0;
                while off + 8 <= size {
                    builder.ins().store(MemFlags::new(), zero, base, off);
                    off += 8;
                }
                let byte = builder.ins().iconst(types::I8, 0);
                while off < size {
                    builder.ins().store(MemFlags::new(), byte, base, off);
                    off += 1;
                }
            }

            // Deregister the most recent hook (normal exit runs the inline path).
            MirStmtKind::EnsureHookPop { .. } => {
                let pop_ref = ctx.func_refs.get("rask_ensure_pop")
                    .ok_or_else(|| CodegenError::FunctionNotFound("rask_ensure_pop".to_string()))?;
                builder.ins().call(*pop_ref, &[]);
            }

            // ── Closure support ──────────────────────────────────────────

            MirStmtKind::ClosureCreate { dst, func, captures, heap, task_bound, clone } => Self::lower_closure_create(builder, dst, *func, captures, *heap, *task_bound, *clone, ctx)?,

            MirStmtKind::ClosureCall { dst, closure, args, .. } => {
                // The closure may be one the stdlib built, whose body has no
                // lines of its own: its panics name this call, or the user's
                // call that inlined stdlib code was inlined for. Without the
                // bracket they would name whatever stdlib call this frame is
                // a callback of.
                let entered = if ctx.in_stdlib_body { None } else { Self::enter_call_site(builder, ctx) };
                Self::lower_closure_call(builder, dst, closure, args, ctx)?;
                if let Some(save) = entered {
                    if let Some(leave) = ctx.func_refs.get("rask_call_site_leave") {
                        builder.ins().call(*leave, &[save]);
                    }
                }
            }

            MirStmtKind::LoadCapture { dst, env_ptr, offset, access } => {
                let env_val = builder.use_var(*ctx.var_map.get(env_ptr)
                    .ok_or_else(|| CodegenError::UnsupportedFeature(
                        "LoadCapture env_ptr not found".to_string()
                    ))?);
                let dst_local = ctx.locals.iter().find(|l| l.id == *dst)
                    .ok_or_else(|| CodegenError::UnsupportedFeature(
                        "LoadCapture destination not found".to_string()
                    ))?;
                let var = ctx.var_map.get(dst)
                    .ok_or_else(|| CodegenError::UnsupportedFeature(
                        "LoadCapture destination variable not found".to_string()
                    ))?;

                if matches!(access, rask_mir::CaptureAccess::Borrowed | rask_mir::CaptureAccess::Out) {
                    // The env slot holds an 8-byte pointer to the original
                    // value. Point the local's variable straight at it (for
                    // aggregates the variable already IS the address), so a
                    // write inside the closure lands on the creating frame's
                    // variable and an ensure hook runs against the live
                    // resource rather than a copy.
                    let val = crate::closures::load_capture(builder, env_val, *offset, types::I64);
                    builder.def_var(*var, val);
                } else if *access == rask_mir::CaptureAccess::Owned {
                    // The slot *is* the variable. Hand the body the slot's
                    // address so reads and writes both land in the environment
                    // and survive to the next call — `addr_taken` has already
                    // turned a scalar's reads into loads and its writes into
                    // stores through this pointer.
                    let addr = builder.ins().iadd_imm(env_val, *offset as i64);
                    builder.def_var(*var, addr);
                } else if let Some((ss, size)) = ctx.stack_slot_map.get(dst) {
                    // Aggregate types (String, Struct, etc.) were deep-copied into
                    // the closure environment. Copy into the local stack slot and
                    // set the variable to the local slot address.
                    let env_addr = builder.ins().iadd_imm(env_val, *offset as i64);
                    Self::copy_aggregate(builder, env_addr, *ss, *size);
                    let local_addr = ss.addr(builder, 0);
                    builder.def_var(*var, local_addr);
                } else {
                    // Scalar: load the value directly
                    let load_ty = mir_to_cranelift_type(&dst_local.ty)?;
                    let val = crate::closures::load_capture(builder, env_val, *offset, load_ty);
                    builder.def_var(*var, val);
                }
            }

            // The variable holds the slot's address, as a borrowed capture's
            // does: `addr_taken` has made every read and write of the local go
            // through it, and the local has no slot of its own.
            MirStmtKind::BindPlace { dst, addr } => {
                let addr_val = builder.use_var(*ctx.var_map.get(addr)
                    .ok_or_else(|| CodegenError::UnsupportedFeature(
                        "BindPlace address variable not found".to_string()
                    ))?);
                let var = ctx.var_map.get(dst)
                    .ok_or_else(|| CodegenError::UnsupportedFeature(
                        "BindPlace destination variable not found".to_string()
                    ))?;
                builder.def_var(*var, addr_val);
            }

            MirStmtKind::ClosureDrop { closure, .. } => {
                let closure_val = builder.use_var(*ctx.var_map.get(closure)
                    .ok_or_else(|| CodegenError::UnsupportedFeature(
                        "ClosureDrop closure variable not found".to_string()
                    ))?);
                let free_ref = ctx.func_refs.get("rask_closure_free")
                    .ok_or_else(|| CodegenError::FunctionNotFound("rask_closure_free".to_string()))?;
                crate::closures::free_closure(builder, closure_val, *free_ref);
            }

            MirStmtKind::GlobalRef { dst, name } => {
                let gv = ctx.comptime_globals.get(name.as_str())
                    .ok_or_else(|| CodegenError::UnsupportedFeature(
                        format!("GlobalRef: comptime global '{}' not found", name)
                    ))?;
                let addr = builder.ins().global_value(types::I64, *gv);
                let var = ctx.var_map.get(dst)
                    .ok_or_else(|| CodegenError::UnsupportedFeature(
                        "GlobalRef destination not found".to_string()
                    ))?;
                builder.def_var(*var, addr);
            }

            // ── Interface object support ──────────────────────────────────

            MirStmtKind::InterfaceBox { dst, value, vtable_name, concrete_size, .. } => Self::lower_interface_box(builder, dst, value, vtable_name, concrete_size, ctx)?,
            MirStmtKind::InterfaceLend { dst, addr, vtable_name, .. } => {
                Self::lower_interface_lend(builder, dst, addr, vtable_name, ctx)?
            }
            MirStmtKind::InterfaceCall { dst, interface_object, method_name, vtable_offset, args, .. } => Self::lower_interface_call(builder, dst, interface_object, method_name, vtable_offset, args, ctx)?,

            // A *borrowed* box — one built for a call while the frame keeps
            // the value — frees the block and nothing inside it: the value's
            // strings and containers are the frame's, and the box holds the
            // same buffer and the same handle (mem.shared-rack-heap, #1144).
            // The free pass puts the frame's own release after this statement.
            // Hence the null hook.
            //
            // A box the value was *moved* into owns its contents (`Owns`), and
            // its release goes through the vtable's `owned_release`, which is
            // what a container element's release does. One a `take self` call
            // consumed (`Taken`) gave the contents to the method, so it frees
            // the block alone, as a borrowed one does.
            MirStmtKind::InterfaceDrop { interface_object, release } => {
                let obj_val = builder.use_var(*ctx.var_map.get(interface_object)
                    .ok_or_else(|| CodegenError::UnsupportedFeature(
                        "InterfaceDrop: interface object variable not found".to_string()
                    ))?);
                if *release == rask_mir::BoxRelease::Owns {
                    // The variable holds the fat pointer's address, which is
                    // the slot shape a boxed field's release takes.
                    Self::emit_boxed_field_release(builder, obj_val, 0, ctx)?;
                } else {
                    let data_ptr = builder.ins().load(types::I64, MemFlags::new(), obj_val, crate::layouts::FAT_PTR_DATA_OFFSET);
                    let vtable_ptr = builder.ins().load(types::I64, MemFlags::new(), obj_val, crate::layouts::FAT_PTR_VTABLE_OFFSET);
                    let borrowed = builder.ins().iconst(types::I64, 0);
                    let release_ref = ctx.func_refs.get("rask_box_release")
                        .ok_or_else(|| CodegenError::FunctionNotFound("rask_box_release".to_string()))?;
                    builder.ins().call(*release_ref, &[data_ptr, vtable_ptr, borrowed]);
                }
            }

            MirStmtKind::Phi { .. } => {
                panic!("Phi nodes must be lowered by de-SSA before codegen");
            }

            MirStmtKind::RcInc { local } => {
                // Increment string refcount: rask_string_clone(local)
                let val = builder.use_var(*ctx.var_map.get(local)
                    .ok_or_else(|| CodegenError::UnsupportedFeature(
                        "RcInc local variable not found".to_string()
                    ))?);
                let clone_ref = ctx.func_refs.get("rask_string_clone")
                    .ok_or_else(|| CodegenError::FunctionNotFound("rask_string_clone".to_string()))?;
                builder.ins().call(*clone_ref, &[val]);
            }

            MirStmtKind::RcDec { local } => {
                // Decrement string refcount: rask_string_free(local)
                let val = builder.use_var(*ctx.var_map.get(local)
                    .ok_or_else(|| CodegenError::UnsupportedFeature(
                        "RcDec local variable not found".to_string()
                    ))?);
                let free_ref = ctx.func_refs.get("rask_string_free")
                    .ok_or_else(|| CodegenError::FunctionNotFound("rask_string_free".to_string()))?;
                builder.ins().call(*free_ref, &[val]);
            }

            // The free pass removes these once it has placed their releases.
            MirStmtKind::ScopeEnd { .. } => {}

            MirStmtKind::Drop { local } => {
                // The type says what the value owns and where. The walk reads
                // a value out of a slot, so a word-sized one (a container
                // handle, a `Heap` block, a closure) goes into one first; an
                // addressed one already is its slot, and so is a variable a
                // closure reaches by address (`addr_taken`), whose local
                // holds its cell.
                let Some(entry) = ctx.locals.iter().find(|l| l.id == *local) else {
                    return Ok(());
                };
                let ty = entry.ty.clone();
                if !Self::holds_string_mir(&ty, ctx, 0) {
                    return Ok(());
                }
                let value = Self::lower_operand(builder, &MirOperand::Local(*local), ctx)?;
                let base = if ty.passed_by_address() || ctx.addr_taken.contains(*local) {
                    value
                } else {
                    let slot = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                        StackSlotKind::ExplicitSlot,
                        8,
                        3,
                    )));
                    slot.store(builder, value, 0);
                    slot.addr(builder, 0)
                };
                Self::release_strings_mir(builder, base, 0, &ty, ctx, 0)?;
            }

            // A copy of an aggregate handed to a keeper takes a reference to
            // what it holds. The element map is the one a container of this
            // type would carry, so this retains exactly what a cloned vector
            // would retain per element; `collect_element_offsets` registered it.
            MirStmtKind::RcIncContents { local, .. } => {
                let Some(entry) = ctx.locals.iter().find(|l| l.id == *local) else {
                    return Ok(());
                };
                let ty = entry.ty.clone();
                let Some(offs) = Self::element_owned_offsets(Some(&ty), ctx).filter(|o| !o.is_empty()) else {
                    return Ok(());
                };
                let Some(entries) = Self::element_offsets_global(builder, &offs, ctx) else {
                    return Ok(());
                };
                let base = Self::lower_operand(builder, &MirOperand::Local(*local), ctx)?;
                let count = builder.ins().iconst(types::I64, offs.len() as i64);
                let retain_ref = ctx.func_refs.get("rask_owned_retain_all")
                    .ok_or_else(|| CodegenError::FunctionNotFound("rask_owned_retain_all".to_string()))?;
                builder.ins().call(*retain_ref, &[base, entries, count]);
            }

            // One slot of an aggregate, about to be written over. The same walk
            // `Drop` does, told where to start and what it will find
            // there instead of reading it off a local's type.
            MirStmtKind::ReleaseSlot { addr, offset, ty } => {
                if !Self::holds_string_mir(ty, ctx, 0) {
                    return Ok(());
                }
                let base = Self::lower_operand(builder, &MirOperand::Local(*addr), ctx)?;
                Self::release_strings_mir(builder, base, *offset as i32, ty, ctx, 0)?;
            }
        }
        Ok(())
    }

    /// Lower a `MirStmtKind::Call` — dispatches builtins, extern calls, and regular calls.
    fn lower_call(
        builder: &mut ClifFunctionBuilder,
        dst: Option<&LocalId>,
        func: &rask_mir::FunctionRef,
        args: &[MirOperand],
        ctx: &CodegenCtx,
    ) -> CodegenResult<()> {
        if Self::try_lower_builtin_call(builder, dst, func, args, ctx)? {
            return Ok(());
        }
        if func.is_extern() {
            Self::lower_extern_call(builder, dst, func, args, ctx)
        } else {
            Self::lower_ordinary_call(builder, dst, func, args, ctx)
        }
    }

    /// Convert a value between Cranelift types (integer widening/narrowing, float conversion).
    /// `from_mir` is the source's MIR type where the caller has it. A Cranelift
    /// type carries no signedness, so without it every widening sign-extends,
    /// and `x as u64` on a `u16` holding 60000 came out as 2^64 - 5536 (#326).
    /// Callers used to patch that themselves; two did, the rest didn't.
    fn convert_value(
        builder: &mut ClifFunctionBuilder,
        val: Value,
        from_ty: Type,
        to_ty: Type,
        from_mir: Option<&MirType>,
    ) -> Value {
        if from_ty == to_ty {
            return val;
        }

        if from_ty.is_int() && to_ty.is_int() {
            let from_bits = from_ty.bits();
            let to_bits = to_ty.bits();
            if from_bits == 1 {
                builder.ins().uextend(to_ty, val)
            } else if to_bits == 1 {
                builder.ins().icmp_imm(IntCC::NotEqual, val, 0)
            } else if from_bits > to_bits {
                builder.ins().ireduce(to_ty, val)
            } else if from_mir.is_some_and(|t| t.is_unsigned()) {
                builder.ins().uextend(to_ty, val)
            } else {
                builder.ins().sextend(to_ty, val)
            }
        } else if from_ty.is_float() && to_ty.is_float() {
            if from_ty.bits() > to_ty.bits() {
                builder.ins().fdemote(to_ty, val)
            } else {
                builder.ins().fpromote(to_ty, val)
            }
        } else if from_ty.is_int() && to_ty.is_float() {
            // Signedness decides this the same way it decides the widening
            // above — and for the same reason, since Cranelift's integer types
            // carry a width and not a sign. Converting unsigned bits as signed
            // read `u8 255` as -1 and `u32 4000000000` as -294967296 (#907).
            // `lower_convert` has always asked; this one didn't.
            if from_mir.is_some_and(|t| t.is_unsigned()) {
                builder.ins().fcvt_from_uint(to_ty, val)
            } else {
                builder.ins().fcvt_from_sint(to_ty, val)
            }
        } else if from_ty.is_float() && to_ty.is_int() {
            // At 64 bits then cut down: Cranelift's saturating conversions
            // lower through the 32-bit sequence for i8 and i16 and the answer
            // only reads correctly as an i32 (#974).
            let wide = builder.ins().fcvt_to_sint_sat(types::I64, val);
            if to_ty.bits() < 64 {
                builder.ins().ireduce(to_ty, wide)
            } else {
                wide
            }
        } else {
            builder.ins().bitcast(to_ty, MemFlags::new(), val)
        }
    }

    /// Lower an explicit conversion form (type.primitives CV5–CV10).
    fn lower_convert(
        builder: &mut ClifFunctionBuilder,
        value: &MirOperand,
        source_ty: &MirType,
        target_ty: &MirType,
        kind: rask_ast::expr::ConvertKind,
        ctx: &CodegenCtx,
    ) -> CodegenResult<Value> {
        use rask_ast::expr::ConvertKind::*;

        // Normalize the operand to the source type's Cranelift width.
        let src_clif = mir_to_cranelift_type(source_ty)?;
        let raw = Self::lower_operand(builder, value, ctx)?;
        let raw_ty = builder.func.dfg.value_type(raw);
        let val = if raw_ty != src_clif {
            Self::convert_value(builder, raw, raw_ty, src_clif, None)
        } else {
            raw
        };
        let tgt_clif = mir_to_cranelift_type(target_ty)?;

        match kind {
            // CV12: bit-preserving resize.
            Wrap => Ok(Self::resize_int(builder, val, source_ty, target_ty)),
            // CV13: clamp to target range.
            Clamp => Ok(Self::saturate_int(builder, val, source_ty, target_ty)),
            // Compiler-internal: build Option<T> in a stack slot, branchlessly.
            CheckedOption => {
                // char.from_u32 lowers here with a Char target — validity is
                // "valid Unicode scalar", not a contiguous integer range.
                if matches!(target_ty, MirType::Char) {
                    let valid = Self::char_is_valid(builder, val);
                    return Ok(Self::build_option(builder, val, valid, target_ty, ctx.target()));
                }
                let payload = Self::resize_int(builder, val, source_ty, target_ty);
                let in_range = Self::int_in_range(builder, val, source_ty, target_ty);
                Ok(Self::build_option(builder, payload, in_range, target_ty, ctx.target()))
            }
            // CV14 to a float target is the one method form that can't fail:
            // there's always a nearest representable float, and an out-of-range
            // `f64` → `f32` gives ±infinity, which is IEEE's answer rather than
            // an error.
            Round if matches!(target_ty, MirType::F32 | MirType::F64) => {
                Ok(Self::to_float(builder, val, source_ty, tgt_clif))
            }
            To | Round | Floor | Ceil => Ok(Self::lower_convert_result(
                builder, val, source_ty, target_ty, tgt_clif, kind, ctx.target(),
            )),
        }
    }

    /// `ConvertError`'s variants, in declaration order — `stdlib/builtins.rk`.
    /// Stored as the error payload of the result, which is how every fieldless
    /// error enum travels.
    const CONVERT_OK: i64 = 0;
    const CONVERT_OUT_OF_RANGE: i64 = 1;
    const CONVERT_NOT_EXACT: i64 = 2;
    const CONVERT_NOT_FINITE: i64 = 3;

    /// A numeric value at a float width, whatever it started as.
    fn to_float(
        builder: &mut ClifFunctionBuilder,
        val: Value,
        source_ty: &MirType,
        tgt_clif: Type,
    ) -> Value {
        let src_clif = builder.func.dfg.value_type(val);
        if src_clif.is_float() {
            return match (src_clif.bits(), tgt_clif.bits()) {
                (a, b) if a == b => val,
                (64, _) => builder.ins().fdemote(tgt_clif, val),
                _ => builder.ins().fpromote(tgt_clif, val),
            };
        }
        if source_ty.is_unsigned() {
            builder.ins().fcvt_from_uint(tgt_clif, val)
        } else {
            builder.ins().fcvt_from_sint(tgt_clif, val)
        }
    }

    /// CV11/CV14–CV16: the conversion that can fail, as `T or ConvertError`.
    ///
    /// One shape for all four: work out the converted value and a failure code
    /// side by side, then branch once to write either `Ok(value)` or
    /// `Err(variant)` into a result slot. The codes are applied in priority
    /// order — a `NaN` is `NotFinite` rather than `OutOfRange`, even though it
    /// fails the range test too — which is the order the interpreter uses.
    fn lower_convert_result(
        builder: &mut ClifFunctionBuilder,
        val: Value,
        source_ty: &MirType,
        target_ty: &MirType,
        tgt_clif: Type,
        kind: rask_ast::expr::ConvertKind,
        target: rask_ast::Target,
    ) -> Value {
        use rask_ast::expr::ConvertKind::*;
        let src_clif = builder.func.dfg.value_type(val);
        let zero = builder.ins().iconst(types::I64, Self::CONVERT_OK);

        let (payload, err_code) = if tgt_clif.is_float() {
            // → float, and only `to` gets here: exact or it fails. An integer
            // source is exact when the round trip survives; a float source is
            // exact when narrowing loses nothing. NaN is neither — it converts
            // fine, it just isn't equal to itself, so it's excused explicitly.
            let converted = Self::to_float(builder, val, source_ty, tgt_clif);
            let exact = if src_clif.is_float() && src_clif.bits() < tgt_clif.bits() {
                // Widening a float is always exact.
                builder.ins().iconst(types::I8, 1)
            } else if src_clif.is_float() {
                let back = if src_clif.bits() > tgt_clif.bits() {
                    builder.ins().fpromote(src_clif, converted)
                } else {
                    converted
                };
                let same = builder.ins().fcmp(FloatCC::Equal, back, val);
                let is_nan = builder.ins().fcmp(FloatCC::Unordered, val, val);
                builder.ins().bor(same, is_nan)
            } else {
                // The round trip goes through 64 bits even when the source is
                // narrower. Cranelift's `fcvt_to_uint_sat` at i8 lowers to the
                // 32-bit sequence — pivot at 128.0, fix up by 2^31 — and the
                // result only makes sense read as an i32, so comparing its low
                // byte against the source said `u8 200` didn't survive its own
                // conversion (#974). The value already fits the source type, so
                // widening it is free of consequence.
                let wide = Self::convert_value(builder, val, src_clif, types::I64, Some(source_ty));
                let back = if source_ty.is_unsigned() {
                    builder.ins().fcvt_to_uint_sat(types::I64, converted)
                } else {
                    builder.ins().fcvt_to_sint_sat(types::I64, converted)
                };
                builder.ins().icmp(IntCC::Equal, back, wide)
            };
            let not_exact = builder.ins().iconst(types::I64, Self::CONVERT_NOT_EXACT);
            (converted, builder.ins().select(exact, zero, not_exact))
        } else if src_clif.is_float() {
            // float → int. The fraction is handled by the verb; what's left is
            // whether the result is finite and whether it fits.
            let rounded = match kind {
                Floor => builder.ins().floor(val),
                Ceil => builder.ins().ceil(val),
                Round => builder.ins().nearest(val),
                // `to` doesn't round — a fraction is a failure, checked below.
                _ => val,
            };
            // Same narrow-width hazard as the int→float round trip above, in
            // the other direction: at i8 and i16 Cranelift's saturating
            // conversions lower to the 32-bit sequence, so `200.0.to<u8>()`
            // came back 72 and `40000.0.to<u16>()` came back 7232. Convert at
            // 64 bits and cut the value down afterwards; `float_in_range` below
            // is what decides whether it belonged in the target at all.
            let wide = if target_ty.is_unsigned() {
                builder.ins().fcvt_to_uint_sat(types::I64, rounded)
            } else {
                builder.ins().fcvt_to_sint_sat(types::I64, rounded)
            };
            let converted = if tgt_clif.bits() < 64 {
                builder.ins().ireduce(tgt_clif, wide)
            } else {
                wide
            };

            let in_range = Self::float_in_range(builder, rounded, target_ty);
            let out_of_range = builder.ins().iconst(types::I64, Self::CONVERT_OUT_OF_RANGE);
            let mut code = builder.ins().select(in_range, zero, out_of_range);

            if matches!(kind, To) {
                // A fraction can't survive into an integer, so `to` fails on it
                // rather than picking a rounding mode nobody asked for.
                let truncated = builder.ins().trunc(val);
                let whole = builder.ins().fcmp(FloatCC::Equal, truncated, val);
                let not_exact = builder.ins().iconst(types::I64, Self::CONVERT_NOT_EXACT);
                let fract_code = builder.ins().select(whole, code, not_exact);
                code = fract_code;
            }

            // NaN and infinity outrank both: they're not a value that missed
            // the range, they're not a value at all.
            let is_nan = builder.ins().fcmp(FloatCC::Unordered, val, val);
            let magnitude = builder.ins().fabs(val);
            let inf = if src_clif == types::F32 {
                let d = builder.ins().f64const(f64::INFINITY);
                builder.ins().fdemote(types::F32, d)
            } else {
                builder.ins().f64const(f64::INFINITY)
            };
            let is_inf = builder.ins().fcmp(FloatCC::Equal, magnitude, inf);
            let not_finite_cond = builder.ins().bor(is_nan, is_inf);
            let not_finite = builder.ins().iconst(types::I64, Self::CONVERT_NOT_FINITE);
            (converted, builder.ins().select(not_finite_cond, not_finite, code))
        } else {
            // int → int: the only way to lose the value is for it not to fit.
            let converted = Self::resize_int(builder, val, source_ty, target_ty);
            let in_range = Self::int_in_range(builder, val, source_ty, target_ty);
            let out_of_range = builder.ins().iconst(types::I64, Self::CONVERT_OUT_OF_RANGE);
            (converted, builder.ins().select(in_range, zero, out_of_range))
        };

        Self::build_convert_result(builder, payload, err_code, target_ty, target)
    }

    /// Write `Ok(payload)` or `Err(variant)` into a result slot and hand back
    /// its address, which is how every aggregate travels here.
    fn build_convert_result(
        builder: &mut ClifFunctionBuilder,
        payload: Value,
        err_code: Value,
        target_ty: &MirType,
        target: rask_ast::Target,
    ) -> Value {
        // The error side is `ConvertError`, a fieldless enum: one byte.
        let wrapper = MirType::Result {
            ok: Box::new(target_ty.clone()),
            err: Box::new(MirType::U8),
        };
        let slot = Self::wrapper_slot(builder, &wrapper, target);
        let ok_block = builder.create_block();
        let err_block = builder.create_block();
        let merge = builder.create_block();
        builder.ins().brif(err_code, err_block, &[], ok_block, &[]);

        builder.switch_to_block(ok_block);
        builder.seal_block(ok_block);
        Self::build_ok(builder, slot, &wrapper, payload, target);
        builder.ins().jump(merge, &[]);

        builder.switch_to_block(err_block);
        builder.seal_block(err_block);
        // The code is the variant index plus one, so that zero can mean "no
        // failure" — take the one back off before storing it.
        let variant = builder.ins().iadd_imm(err_code, -1);
        Self::build_err(builder, slot, &wrapper, variant, target);
        builder.ins().jump(merge, &[]);

        builder.switch_to_block(merge);
        builder.seal_block(merge);
        slot.addr(builder, 0)
    }

    /// Bit-preserving integer resize. Widening extends by the source's signedness.
    fn resize_int(
        builder: &mut ClifFunctionBuilder,
        val: Value,
        source_ty: &MirType,
        target_ty: &MirType,
    ) -> Value {
        let from = mir_to_cranelift_type(source_ty).unwrap_or(types::I64);
        let to = mir_to_cranelift_type(target_ty).unwrap_or(types::I64);
        if from == to {
            return val;
        }
        if from.bits() > to.bits() {
            builder.ins().ireduce(to, val)
        } else if source_ty.is_unsigned() {
            builder.ins().uextend(to, val)
        } else {
            builder.ins().sextend(to, val)
        }
    }

    /// Widen an integer value to a width both sides of a range check survive:
    /// at least I64, at least as wide as the value, and at least as wide as
    /// the target whose bounds it is about to be compared against.
    ///
    /// Each of those three came from a bug. Extending anything that wasn't
    /// already I64 meant narrowing *out* of 128 bits emitted `sextend.i64`
    /// against an i128 — a widening instruction on a value wider than its
    /// target — and the verifier rejected the function. Truncating to i64
    /// instead would be worse: the check that decides whether `to<i64>()`
    /// answers an error would be comparing the value against bounds it has
    /// already been forced inside of. And comparing an i64 at 64 bits against
    /// `i128`'s bounds truncated `i128::MIN` to zero, so `(-5).to<i128>()`
    /// reported out of range for a conversion that cannot fail (#933).
    fn widen_for_compare(
        builder: &mut ClifFunctionBuilder,
        val: Value,
        source_ty: &MirType,
        target_ty: &MirType,
    ) -> Value {
        let have = builder.func.dfg.value_type(val);
        let target_bits = mir_to_cranelift_type(target_ty)
            .map(|t| t.bits())
            .unwrap_or(64);
        let want = have.bits().max(64).max(target_bits);
        if have.bits() >= want {
            return val;
        }
        let to = if want >= 128 { types::I128 } else { types::I64 };
        if source_ty.is_unsigned() {
            builder.ins().uextend(to, val)
        } else {
            builder.ins().sextend(to, val)
        }
    }


    /// Clamp `val` (interpreted per source signedness) to the target range.
    fn saturate_int(
        builder: &mut ClifFunctionBuilder,
        val: Value,
        source_ty: &MirType,
        target_ty: &MirType,
    ) -> Value {
        let (min, max) = Self::int_bounds(target_ty);
        // Compare at at least I64. An i128 source stays at its own width —
        // see `widen_for_compare`.
        let wide = Self::widen_for_compare(builder, val, source_ty, target_ty);
        let cmp_ty = builder.func.dfg.value_type(wide);
        let to = mir_to_cranelift_type(target_ty).unwrap_or(types::I64);
        let (cmp_signed_max, cmp_unsigned_max) = Self::compare_ceilings(cmp_ty);

        // Source and target don't have to share a signedness, and one
        // comparison mode for both is wrong whenever they don't. Clamping
        // `u64` to `i64` compared unsigned against `i64::MIN`, which reads as
        // 2^63 unsigned — so every value below it, meaning every ordinary
        // value, "underflowed" and came out as `i64::MIN`. `42 saturate to
        // i64` was -9223372036854775808 (#495).
        //
        // Nothing unsigned is below a target minimum, so only the ceiling can
        // bite there. A ceiling the comparison width can't represent is out of
        // the source's reach anyway, so there's nothing to clamp against.
        let too_small = if source_ty.is_unsigned() {
            None
        } else {
            let minc = Self::iconst_at(builder, cmp_ty, min);
            Some(builder.ins().icmp(IntCC::SignedLessThan, wide, minc))
        };
        let too_big = if source_ty.is_unsigned() {
            (max < cmp_unsigned_max).then(|| {
                let maxc = Self::iconst_at(builder, cmp_ty, max);
                builder.ins().icmp(IntCC::UnsignedGreaterThan, wide, maxc)
            })
        } else {
            (max <= cmp_signed_max).then(|| {
                let maxc = Self::iconst_at(builder, cmp_ty, max);
                builder.ins().icmp(IntCC::SignedGreaterThan, wide, maxc)
            })
        };

        // Narrow first, then substitute the limit — both at the target's
        // width. Selecting between two i128s instead left Cranelift's egraph
        // free to rewrite `icmp` + `select` into `smin.i128`, which the x64
        // backend has no lowering for, so `big.clamp<i64>()` panicked the
        // compiler rather than producing code (#933). Narrowing against the
        // comparison width rather than a hardcoded 64 is the other half: a
        // clamped i128 is still 128 bits until it's reduced.
        let mut out = if to.bits() < cmp_ty.bits() {
            builder.ins().ireduce(to, wide)
        } else {
            wide
        };
        if let Some(cond) = too_small {
            let lim = Self::iconst_at(builder, to, min);
            out = builder.ins().select(cond, lim, out);
        }
        if let Some(cond) = too_big {
            let lim = Self::iconst_at(builder, to, max);
            out = builder.ins().select(cond, lim, out);
        }
        out
    }

    /// The largest signed and unsigned values a comparison at `ty` can carry
    /// as a constant. Guards that used to name `i64::MAX`/`u64::MAX` directly
    /// were reading "the comparison happens in 64 bits", which stopped being
    /// true once an i128 source compared at its own width: converting one to
    /// `u64` then skipped the ceiling check and called every value in range.
    fn compare_ceilings(ty: Type) -> (i128, i128) {
        if ty.bits() >= 128 {
            (i128::MAX, i128::MAX)
        } else {
            (i64::MAX as i128, u64::MAX as i128)
        }
    }

    /// True when `val` fits in the target integer range (for `try convert`).
    fn int_in_range(
        builder: &mut ClifFunctionBuilder,
        val: Value,
        source_ty: &MirType,
        target_ty: &MirType,
    ) -> Value {
        let (min, max) = Self::int_bounds(target_ty);
        let v64 = Self::widen_for_compare(builder, val, source_ty, target_ty);
        let t = builder.func.dfg.value_type(v64);
        let (cmp_signed_max, cmp_unsigned_max) = Self::compare_ceilings(t);
        let always = |b: &mut ClifFunctionBuilder| b.ins().iconst(types::I8, 1);

        // Same asymmetry as the saturating form: which comparison is right
        // depends on the *source*'s signedness, and which bound can bite at
        // all depends on the target's.
        let (ge_min, le_max) = if source_ty.is_unsigned() {
            let ge_min = always(builder); // never below a target minimum
            let le_max = if max < cmp_unsigned_max {
                let maxc = Self::iconst_at(builder, t, max);
                builder.ins().icmp(IntCC::UnsignedLessThanOrEqual, v64, maxc)
            } else {
                always(builder)
            };
            (ge_min, le_max)
        } else {
            let minc = Self::iconst_at(builder, t, min);
            let ge_min = builder.ins().icmp(IntCC::SignedGreaterThanOrEqual, v64, minc);
            let le_max = if max <= cmp_signed_max {
                let maxc = Self::iconst_at(builder, t, max);
                builder.ins().icmp(IntCC::SignedLessThanOrEqual, v64, maxc)
            } else {
                always(builder)
            };
            (ge_min, le_max)
        };
        builder.ins().band(ge_min, le_max)
    }

    /// True when the float is finite and its truncation fits the target range.
    fn float_in_range(
        builder: &mut ClifFunctionBuilder,
        val: Value,
        target_ty: &MirType,
    ) -> Value {
        let (min, max) = Self::int_bounds_i64(target_ty);
        let ft = builder.func.dfg.value_type(val);
        let minf = builder.ins().f64const(min as f64);
        let maxf = builder.ins().f64const(max as f64);
        let (minf, maxf) = if ft == types::F32 {
            (builder.ins().fdemote(types::F32, minf), builder.ins().fdemote(types::F32, maxf))
        } else {
            (minf, maxf)
        };
        // NaN fails both comparisons (ordered), so `ge_min & le_max` is false.
        let ge_min = builder.ins().fcmp(FloatCC::GreaterThanOrEqual, val, minf);
        let le_max = builder.ins().fcmp(FloatCC::LessThanOrEqual, val, maxf);
        builder.ins().band(ge_min, le_max)
    }

    /// True (I64 0/1) when `val` is a valid Unicode scalar (≤ 0x10FFFF, not a
    /// surrogate 0xD800..=0xDFFF).
    fn char_is_valid(builder: &mut ClifFunctionBuilder, val: Value) -> Value {
        let vt = builder.func.dfg.value_type(val);
        let n64 = if vt == types::I64 { val } else { builder.ins().uextend(types::I64, val) };
        let max = builder.ins().iconst(types::I64, 0x10FFFF);
        let sur_lo = builder.ins().iconst(types::I64, 0xD800);
        let sur_hi = builder.ins().iconst(types::I64, 0xDFFF);
        let le_max = builder.ins().icmp(IntCC::UnsignedLessThanOrEqual, n64, max);
        let ge_lo = builder.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, n64, sur_lo);
        let le_hi = builder.ins().icmp(IntCC::UnsignedLessThanOrEqual, n64, sur_hi);
        let le_max = builder.ins().uextend(types::I64, le_max);
        let ge_lo = builder.ins().uextend(types::I64, ge_lo);
        let le_hi = builder.ins().uextend(types::I64, le_hi);
        let in_sur = builder.ins().band(ge_lo, le_hi);
        let not_sur = builder.ins().bxor_imm(in_sur, 1);
        builder.ins().band(le_max, not_sur)
    }

    /// Build a `T?` in a stack slot, present when `present` is set, and
    /// hand back its address.
    fn build_option(
        builder: &mut ClifFunctionBuilder,
        payload: Value,
        present: Value,
        payload_ty: &MirType,
        target: rask_ast::Target,
    ) -> Value {
        let wrapper = MirType::Option(Box::new(payload_ty.clone()));
        let ss = Self::wrapper_slot(builder, &wrapper, target);
        let some_tag = Self::tag_const(builder, crate::layouts::TAG_PRESENT);
        let none_tag = Self::tag_const(builder, crate::layouts::TAG_ABSENT);
        let tag = builder.ins().select(present, some_tag, none_tag);
        Self::store_tag(builder, ss, tag);
        Self::store_payload(builder, ss, &wrapper, payload_ty, payload, target);
        ss.addr(builder, 0)
    }

    /// A stack slot sized and aligned for a `T?` or `T or E`.
    fn wrapper_slot(builder: &mut ClifFunctionBuilder, wrapper: &MirType, target: rask_ast::Target) -> LocalSlot {
        LocalSlot::new(builder, rask_layout::size_of(wrapper, target), rask_layout::align_of(wrapper, target))
    }

    /// Target integer range as i64 constants. 64-bit unsigned upper bound is
    /// approximated by i64::MAX (saturate/try to u64 from ≤64-bit rarely overflows).
    fn int_bounds_i64(t: &MirType) -> (i64, i64) {
        let (lo, hi) = Self::int_bounds(t);
        (lo as i64, hi.min(i64::MAX as i128) as i64)
    }

    /// A target integer type's true range. `u64`'s maximum doesn't fit in an
    /// `i64`, so the i64-shaped version above reported `i64::MAX` for it —
    /// which is a real clamp point rather than the type's actual ceiling.
    fn int_bounds(t: &MirType) -> (i128, i128) {
        match t {
            MirType::I8 => (i8::MIN as i128, i8::MAX as i128),
            MirType::I16 => (i16::MIN as i128, i16::MAX as i128),
            MirType::I32 => (i32::MIN as i128, i32::MAX as i128),
            MirType::I64 => (i64::MIN as i128, i64::MAX as i128),
            MirType::U8 => (0, u8::MAX as i128),
            MirType::U16 => (0, u16::MAX as i128),
            MirType::U32 => (0, u32::MAX as i128),
            MirType::U64 => (0, u64::MAX as i128),
            MirType::I128 => (i128::MIN, i128::MAX),
            // `u128::MAX` doesn't fit the `i128` this returns. Nothing narrows
            // *into* a `u128` today — the only conversions that reach here are
            // widening, which can't clamp — so the ceiling stands in rather
            // than widening the whole bounds API for one unreachable case.
            MirType::U128 => (0, i128::MAX),
            _ => (i64::MIN as i128, i64::MAX as i128),
        }
    }

    /// Pick the runtime print function based on the MIR operand.
    fn runtime_print_for_operand(op: &MirOperand, locals: &[rask_mir::MirLocal]) -> &'static str {
        match op {
            MirOperand::Constant(c) => match c {
                MirConst::String(_) => "rask_print_string",
                MirConst::Bool(_) => "rask_print_bool",
                MirConst::Float(_) => "rask_print_f64",
                MirConst::Int128(_) => "rask_print_i128",
                _ => "rask_print_i64",
            },
            MirOperand::Local(id) => {
                if let Some(local) = locals.iter().find(|l| l.id == *id) {
                    match &local.ty {
                        MirType::Bool => "rask_print_bool",
                        MirType::F32 => "rask_print_f32",
                        MirType::F64 => "rask_print_f64",
                        MirType::Char => "rask_print_char",
                        MirType::Buffer => "rask_print_string",
                        MirType::U8 | MirType::U16 | MirType::U32 | MirType::U64 => "rask_print_u64",
                        // The 64-bit printers take the low half and print a
                        // different number (#762).
                        MirType::I128 => "rask_print_i128",
                        MirType::U128 => "rask_print_u128",
                        _ => "rask_print_i64",
                    }
                } else {
                    "rask_print_i64"
                }
            }
        }
    }

    /// If the operand is a constant integer that's a power of 2, return the exponent.
    fn const_power_of_two(operand: &MirOperand) -> Option<u32> {
        if let MirOperand::Constant(MirConst::Int(n)) = operand {
            let n = *n;
            if n > 0 && (n & (n - 1)) == 0 {
                return Some(n.trailing_zeros());
            }
        }
        None
    }

    /// Look up the MirType of an operand from the locals table.
    /// Is this operand 128-bit — the one scalar width that doesn't fit a word?
    fn operand_is_wide(operand: &MirOperand, locals: &[rask_mir::MirLocal]) -> bool {
        match operand {
            MirOperand::Constant(MirConst::Int128(_)) => true,
            _ => matches!(
                Self::operand_mir_type(operand, locals),
                Some(MirType::I128 | MirType::U128)
            ),
        }
    }

    /// The type of parameter `index` of an imported function, as its
    /// signature was declared.
    fn declared_param_type(builder: &ClifFunctionBuilder, func_ref: FuncRef, index: usize) -> types::Type {
        let sig = builder.func.dfg.ext_funcs[func_ref].signature;
        builder.func.dfg.signatures[sig].params[index].value_type
    }

    fn operand_mir_type(operand: &MirOperand, locals: &[rask_mir::MirLocal]) -> Option<MirType> {
        match operand {
            MirOperand::Local(id) => locals.iter().find(|l| l.id == *id).map(|l| l.ty.clone()),
            MirOperand::Constant(_) => None,
        }
    }

    fn lower_rvalue(
        builder: &mut ClifFunctionBuilder,
        rvalue: &MirRValue,
        expected_ty: Option<Type>,
        dst_mir_ty: Option<&MirType>,
        ctx: &CodegenCtx,
    ) -> CodegenResult<Value> {
        match rvalue {
            MirRValue::Use(op) => {
                // A 64-bit constant going into an unsigned 128-bit slot is a
                // bit pattern, not a number — `u64::MAX` is carried as -1 —
                // and the generic constant path sign-extends, which would make
                // it `u128::MAX`. The destination's MIR type is the only place
                // the signedness is still visible at this point (#762).
                if let (Some(MirType::U128), MirOperand::Constant(MirConst::Int(n))) =
                    (dst_mir_ty, op)
                {
                    return Ok(Self::iconst_i128(builder, *n as u64 as i128));
                }
                Self::lower_operand_typed(builder, op, expected_ty, ctx)
            }

            // The payload; `lower_assign` writes the tag around it.
            MirRValue::WrapSome(op) => {
                let payload = match dst_mir_ty {
                    Some(MirType::Option(inner)) => Some(inner.as_ref()),
                    _ => None,
                };
                Self::lower_rvalue(builder, &MirRValue::Use(op.clone()), expected_ty, payload, ctx)
            }

            MirRValue::BinaryOp { op, left, right } => Self::lower_binary_op(builder, op, left, right, expected_ty, dst_mir_ty, ctx),

            MirRValue::UnaryOp { op, operand } => {
                let val = Self::lower_operand_typed(builder, operand, expected_ty, ctx)?;
                let val_ty = builder.func.dfg.value_type(val);

                let result = match op {
                    UnaryOp::Neg if val_ty.is_float() => builder.ins().fneg(val),
                    // A negated integer literal (e.g. `-2147483648`) is a valid
                    // constant, not a runtime negation — fold it so the literal
                    // form of a type's MIN doesn't trip the overflow guard.
                    UnaryOp::Neg if matches!(operand, MirOperand::Constant(MirConst::Int(_))) => {
                        let n = match operand {
                            MirOperand::Constant(MirConst::Int(n)) => *n,
                            _ => unreachable!(),
                        };
                        Self::iconst_at(builder, val_ty, (n as i128).wrapping_neg())
                    }
                    UnaryOp::Neg => {
                        // OV1: negation overflows at signed MIN (and for any
                        // nonzero unsigned value).
                        let unsigned = Self::operand_mir_type(operand, ctx.locals)
                            .map(|t| t.is_unsigned())
                            .unwrap_or(false);
                        let overflowed = if unsigned {
                            let zero = Self::iconst_at(builder, val_ty, 0);
                            builder.ins().icmp(IntCC::NotEqual, val, zero)
                        } else {
                            let min = Self::emit_type_min(builder, val_ty);
                            builder.ins().icmp(IntCC::Equal, val, min)
                        };
                        Self::guard_overflow_unary(
                            builder, ctx, overflowed, OvKind::Neg,
                            val_ty.bits(), unsigned, val,
                        );
                        builder.ins().ineg(val)
                    }
                    // Logical NOT: XOR with 1 to flip the boolean bit.
                    // bnot flips all bits which is wrong for booleans
                    // (e.g. bnot(1) = 0xFE, not 0).
                    UnaryOp::Not => {
                        let val_ty = builder.func.dfg.value_type(val);
                        let one = builder.ins().iconst(val_ty, 1);
                        builder.ins().bxor(val, one)
                    }
                    UnaryOp::BitNot => builder.ins().bnot(val),
                    // Counts come back as the operand's own type, so a
                    // `count_ones()` on an i32 answers in i32 — matching the
                    // checker, which gives these the receiver's type.
                    UnaryOp::CountOnes => builder.ins().popcnt(val),
                    UnaryOp::LeadingZeros => builder.ins().clz(val),
                    UnaryOp::TrailingZeros => builder.ins().ctz(val),
                    UnaryOp::ReverseBits => builder.ins().bitrev(val),
                    // One byte has no order to swap, and Cranelift's bswap
                    // refuses an i8.
                    UnaryOp::SwapBytes if builder.func.dfg.value_type(val) == types::I8 => val,
                    UnaryOp::SwapBytes => builder.ins().bswap(val),
                };
                Ok(result)
            }

            MirRValue::Cast { value, target_ty } => {
                if target_ty == &MirType::Buffer {
                    // Casting to string requires a runtime call that writes 16-byte
                    // RaskStr into an out-param. A plain type-cast (convert_value)
                    // would return a scalar, which copy_aggregate would dereference
                    // as a pointer — causing a segfault.
                    let src_mir_ty = Self::operand_mir_type(value, ctx.locals);
                    let (fn_name, arg_ty) = match src_mir_ty.as_ref() {
                        Some(MirType::Bool) => ("rask_bool_to_string", types::I64),
                        Some(MirType::F64) => ("rask_f64_to_string", types::F64),
                        Some(MirType::F32) => ("rask_f32_to_string", types::F32),
                        Some(MirType::Char) => ("rask_char_to_string", types::I32),
                        _ => match value {
                            MirOperand::Constant(MirConst::Bool(_)) => ("rask_bool_to_string", types::I64),
                            MirOperand::Constant(MirConst::Float(_)) => ("rask_f64_to_string", types::F64),
                            MirOperand::Constant(MirConst::Char(_)) => ("rask_char_to_string", types::I32),
                            _ => ("rask_i64_to_string", types::I64),
                        }
                    };

                    let fr = ctx.func_refs.get(fn_name)
                        .ok_or_else(|| CodegenError::FunctionNotFound(fn_name.to_string()))?;

                    let out_ss = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                        StackSlotKind::ExplicitSlot, 16, 0,
                    )));
                    let out_ptr = out_ss.addr(builder, 0);

                    let mut val = Self::lower_operand_typed(builder, value, Some(arg_ty), ctx)?;
                    let val_ty = builder.func.dfg.value_type(val);
                    if val_ty != arg_ty {
                        let src_mir = Self::operand_mir_type(value, ctx.locals);
                        val = Self::convert_value(builder, val, val_ty, arg_ty, src_mir.as_ref());
                    }

                    builder.ins().call(*fr, &[out_ptr, val]);
                    return Ok(out_ptr);
                }

                let val = Self::lower_operand(builder, value, ctx)?;
                let target = mir_to_cranelift_type(target_ty)?;
                let val_ty = builder.func.dfg.value_type(val);
                let src_mir = Self::operand_mir_type(value, ctx.locals);
                Ok(Self::convert_value(builder, val, val_ty, target, src_mir.as_ref()))
            }

            MirRValue::Convert { value, source_ty, target_ty, kind } => {
                Self::lower_convert(builder, value, source_ty, target_ty, *kind, ctx)
            }

            MirRValue::Bitcast { value, source_ty, target_ty } => {
                let from = mir_to_cranelift_type(source_ty)?;
                let to = mir_to_cranelift_type(target_ty)?;
                let val = Self::lower_operand_typed(builder, value, Some(from), ctx)?;
                let val_ty = builder.func.dfg.value_type(val);
                if val_ty == to {
                    return Ok(val);
                }
                if val_ty.bits() != to.bits() {
                    return Err(CodegenError::UnsupportedFeature(format!(
                        "bitcast from {val_ty} to {to}: the widths differ"
                    )));
                }
                Ok(builder.ins().bitcast(to, MemFlags::new(), val))
            }

            // Struct/enum field access: load from base pointer + field offset
            MirRValue::Field { base, field_index, byte_offset, access } => Self::field_address_and_load(builder, base, field_index, byte_offset, access, expected_ty, ctx),

            // Enum discriminant extraction: load tag byte from base pointer
            MirRValue::EnumTag { value } => {
                let ptr_val = Self::lower_operand(builder, value, ctx)?;
                let base_ty = Self::operand_mir_type(value, ctx.locals);

                let (tag_offset, tag_cranelift_ty) = match &base_ty {
                    Some(MirType::Enum(id)) => {
                        if let Some(layout) = ctx.enum_layouts.get(id.id as usize) {
                            let offset = layout.tag_offset as i32;
                            // Derive Cranelift type from tag type's size
                            let tag_size = layout.tag_bytes();
                            let ty = match tag_size {
                                2 => types::I16,
                                4 => types::I32,
                                8 => types::I64,
                                _ => types::I8,
                            };
                            (offset, ty)
                        } else {
                            (0, types::I8)
                        }
                    }
                    _ => (0, types::I8),
                };

                let flags = MemFlags::new();
                Ok(builder.ins().load(tag_cranelift_ty, flags, ptr_val, tag_offset))
            }

            // Address-of: return the pointer that the local already holds (for aggregates
            // and address-taken scalars) or spill a scalar to a stack slot and return
            // its address.
            MirRValue::FuncAddr(callee) => {
                // A function C will call: its C-convention entry when it has
                // one, since the body expects Rask's (struct.c-interop/SR2).
                let c_entry = callee.func().and_then(|id| ctx.func_refs.c_entries.get(&id).copied());
                let func_ref = c_entry
                    .or_else(|| ctx.func_refs.callee(callee))
                    .ok_or_else(|| CodegenError::FunctionNotFound(callee.to_string()))?;
                Ok(builder.ins().func_addr(types::I64, func_ref))
            }
            MirRValue::Ref(local_id) => {
                let var = ctx.var_map.get(local_id)
                    .ok_or_else(|| CodegenError::UnsupportedFeature("Ref: local not found".to_string()))?;
                let val = builder.use_var(*var);

                // A value held by address: the variable already IS the pointer.
                let local_ty = ctx.locals.iter().find(|l| l.id == *local_id).map(|l| &l.ty);
                let is_aggregate = local_ty.is_some_and(|t| t.passed_by_address());

                // A scalar that lives in a slot is addressed the same way. The
                // spill below is a *copy*, so handing back its address is only
                // right for a local nothing writes through — which is why a
                // captured scalar's writes used to vanish (#1038). A borrowed
                // one (a by-reference capture, a `with` element) holds the
                // address of storage elsewhere: `bump(mutate x)` on it has to
                // write there, not into a spilled copy of the pointer.
                if is_aggregate
                    || ctx.stack_slot_map.contains_key(local_id)
                    || ctx.addr_taken.borrowed.contains(local_id)
                {
                    Ok(val)
                } else {
                    // Scalar: spill to a stack slot, return the address
                    let val_ty = builder.func.dfg.value_type(val);
                    let size = val_ty.bytes();
                    let ss = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                        StackSlotKind::ExplicitSlot,
                        size,
                        0, // Cranelift word-aligns every slot
                    )));
                    let addr = ss.addr(builder, 0);
                    builder.ins().store(MemFlags::new(), val, addr, 0);
                    Ok(addr)
                }
            }

            // Pointer dereference: load the value pointed to by the operand
            MirRValue::Deref(operand) => {
                let ptr_val = Self::lower_operand(builder, operand, ctx)?;
                let load_ty = expected_ty.unwrap_or(types::I64);
                let flags = MemFlags::new();
                Ok(builder.ins().load(load_ty, flags, ptr_val, 0))
            }

            // Array element access: base_ptr + index * elem_size → load
            MirRValue::ArrayIndex { base, index, elem_size } => {
                let base_val = Self::lower_operand(builder, base, ctx)?;
                let idx_val = Self::lower_operand_typed(builder, index, Some(types::I64), ctx)?;
                let elem_sz = builder.ins().iconst(types::I64, *elem_size as i64);
                let offset = builder.ins().imul(idx_val, elem_sz);
                let addr = builder.ins().iadd(base_val, offset);
                // An element that lives *in* its slot comes back as an address —
                // everything downstream (field reads, tag reads, method
                // receivers) wants that. Loading eight bytes and treating them as
                // the value's pointer is what made every element read of
                // `[Pt { x: 1, y: 2 }, …]` segfault. The rule is
                // `MirType::stored_inline_in_array`, shared with the store in MIR
                // lowering, because the two only work as a pair.
                let elem_is_inline = Self::operand_mir_type(base, ctx.locals)
                    .and_then(|t| match t {
                        MirType::Array { elem, .. } => Some(elem.stored_inline_in_array()),
                        _ => None,
                    })
                    .unwrap_or(false);
                if elem_is_inline {
                    return Ok(addr);
                }
                let load_ty = expected_ty.unwrap_or(types::I64);
                let flags = MemFlags::new();
                Ok(builder.ins().load(load_ty, flags, addr, 0))
            }
        }
    }

    /// How deep a wrapper gets is not decided here.
    ///
    /// MIR lowering builds the layers, at every position listed in
    /// `rask_ast::coercion::CoercionSite`, so an assignment that reaches codegen
    /// should already agree with its destination's depth. The multi-layer
    /// widener that used to live here is gone — it was the only thing that could
    /// add a second layer, and it typed the payload by peeling exactly one,
    /// which is what made `f32??` read back as 0 (#493, #637, #701).
    ///
    /// The single-layer wrap below stays as a net for MIR that still builds its
    /// own slots rather than going through the shared coercion. To re-measure
    /// what still needs it, put an `eprintln!` in each wrap branch and compile
    /// `tests/suite/*.rk examples/*.rk benchmarks/*.rk projects/*/*.rk`; as of
    /// this change only the aggregate branch and the return terminator's Ok/Err
    /// fire at all, and only from `tiered_store`, `text_editor`,
    /// `18_resource_types` and `t_try_error_wrap`.
    fn lower_assign(
        builder: &mut ClifFunctionBuilder,
        dst: &LocalId,
        rvalue: &MirRValue,
        ctx: &CodegenCtx,
    ) -> CodegenResult<()> {
        let dst_local = ctx.locals.iter().find(|l| l.id == *dst)
            .ok_or_else(|| CodegenError::UnsupportedFeature("Destination variable not found".to_string()))?;
        let container_ty = mir_to_cranelift_type(&dst_local.ty)?;

        // Which shape this assignment takes is decided by the destination type
        // and the rvalue alone — never by the lowered value — so it's settled
        // first. The value's type depends on it: a scalar being wrapped as a
        // payload is typed by the payload, not by the container. MIR says when
        // an optional is built around a plain value (`WrapSome`, #1555), so
        // every other assignment into an optional copies one.

        // A destination that lives in memory takes a copy of the source's
        // bytes; one that's a word takes the word. MIR says when an optional
        // is built around a plain value (`WrapSome`), and `assign_shapes`
        // rejects any other assignment whose two sides differ in shape, so
        // the destination's type alone decides.
        //
        // Deciding from the pair of types instead left gaps, each one a bug:
        // an interface object read out of a `T?` lost its vtable half (#552),
        // `a[0] ?? d` handed back an address (#783), and a box assigned in a
        // loop aliased the temporary the next iteration overwrote.
        let needs_copy = dst_local.ty.passed_by_address() && !matches!(rvalue, MirRValue::WrapSome(_));

        // Option(T) assigned from a non-Option source: wrap as Some
        // in the stack slot. Scalars need this so `const x: i32? = 42`
        // doesn't overwrite x's slot-address with the scalar 42 (later
        // tag loads would dereference 42 as a pointer and SIGSEGV).
        // Aggregates (Struct/Enum/Tuple/String) need it so the bytes
        // land at PAYLOAD_OFFSET of the Option slot, not just the
        // pointer in the first 8 bytes — otherwise field reads
        // through the Option's payload return garbage.
        // A borrowed aggregate's variable points into the frame that built the
        // closure, so every write has to go through that pointer. Replacing the
        // variable would only retarget this frame's copy of it, which is how
        // `mut best: T? = none` written from inside a closure stayed `none` and
        // took `find`, `reduce`, `min_by` and `max_by` with it (#1038).
        let borrowed_addr: Option<Value> = if ctx.addr_taken.borrowed.contains(dst)
            && dst_local.ty.passed_by_address()
        {
            ctx.var_map.get(dst).map(|v| builder.use_var(*v))
        } else {
            None
        };

        let wrap_as_some = matches!(rvalue, MirRValue::WrapSome(_))
            && (ctx.stack_slot_map.contains_key(dst) || borrowed_addr.is_some());
        // If the source is an aggregate and dst is Option<aggregate>,
        // we need full-aggregate wrap (tag + memcpy payload), not the
        // scalar wrap.
        // A string constant lowers to the address of its 16 bytes, same as a
        // string local — so it takes the aggregate wrap too. Treated as a
        // scalar, `let a: string? = "hello"` stored the *pointer* at the
        // payload offset and reading the payload back handed out that slot's
        // address instead of the string (#613).
        let src_is_addressed = match rvalue {
            MirRValue::WrapSome(MirOperand::Local(_)) => true,
            MirRValue::WrapSome(MirOperand::Constant(c)) => c.static_buffer().is_some(),
            _ => false,
        };
        let wrap_as_some_aggregate = wrap_as_some
            && src_is_addressed
            && if let MirType::Option(inner) = &dst_local.ty {
                matches!(inner.as_ref(),
                    MirType::Struct(_) | MirType::Enum(_) |
                    MirType::Tuple(_) | MirType::Buffer)
            } else { false };

        // On the scalar-wrap path the value becomes the Option's payload, so it
        // is typed by the payload — not by the container, which maps to I64
        // because an Option is addressed by pointer. Coercing to the container's
        // type ran a float through `fcvt_to_sint_sat`: `let x: f64? = 2.5`
        // stored the integer 2, and the payload read (a plain float load) turned
        // those bits back into 1e-323 (#608).
        let dst_ty = if wrap_as_some && !wrap_as_some_aggregate {
            match &dst_local.ty {
                MirType::Option(inner) if !inner.passed_by_address() => {
                    mir_to_cranelift_type(inner)?
                }
                _ => container_ty,
            }
        } else {
            container_ty
        };

        let mut val = Self::lower_rvalue(builder, rvalue, Some(dst_ty), Some(&dst_local.ty), ctx)?;

        let val_ty = builder.func.dfg.value_type(val);
        if val_ty != dst_ty {
            // The source's MIR type carries the signedness a Cranelift integer
            // doesn't. Without it every widening sign-extends, so an implicit
            // `u32` → `i64` (CV1a) would turn 3000000000 into a negative
            // (#326's family, reached by a new route).
            let src_mir = match rvalue {
                MirRValue::Use(op) | MirRValue::WrapSome(op) => Self::operand_mir_type(op, ctx.locals),
                _ => None,
            };
            val = Self::convert_value(builder, val, val_ty, dst_ty, src_mir.as_ref());
        }

        if needs_copy {
            if let Some((dst_ss, dst_size)) = ctx.stack_slot_map.get(dst) {
                Self::copy_aggregate(builder, val, *dst_ss, *dst_size);
            } else if borrowed_addr.is_some()
                || matches!(&dst_local.ty,
                    MirType::Struct(_) | MirType::Enum(_) | MirType::Tuple(_))
            {
                // Dst variable holds an external pointer — a `mutate` param, or
                // an aggregate a closure captured by reference. Copy the bytes
                // through it; assigning the variable would replace the pointer
                // and the write would land nowhere the caller looks.
                //
                // The type list alone wasn't enough once captures started
                // borrowing (#1038): `mut best: T? = none` written from inside
                // a closure is an `Option`, which isn't on it, so `find`,
                // `reduce`, `min_by` and `max_by` all answered `none`.
                let size = if dst_local.ty.needs_slot() { rask_layout::size_of(&dst_local.ty, ctx.target()) } else { 0 };
                if size > 0 {
                    let var = ctx.var_map.get(dst)
                        .ok_or_else(|| CodegenError::UnsupportedFeature("Variable not found".to_string()))?;
                    let dst_ptr = builder.use_var(*var);
                    Self::copy_aggregate_to_ptr(builder, val, dst_ptr, size);
                } else {
                    let var = ctx.var_map.get(dst)
                        .ok_or_else(|| CodegenError::UnsupportedFeature("Variable not found".to_string()))?;
                    builder.def_var(*var, val);
                }
            } else {
                let var = ctx.var_map.get(dst)
                    .ok_or_else(|| CodegenError::UnsupportedFeature("Variable not found".to_string()))?;
                builder.def_var(*var, val);
            }
        } else if wrap_as_some {
            // Some(value): the tag, then the value as the payload — copied
            // whole when it's an aggregate.
            match (ctx.stack_slot_map.get(dst), borrowed_addr) {
                (Some((dst_ss, _)), _) => Self::build_some(builder, *dst_ss, &dst_local.ty, val, ctx.target()),
                (None, Some(addr)) => {
                    let tag = Self::tag_const(builder, crate::layouts::TAG_PRESENT);
                    builder.ins().store(MemFlags::new(), tag, addr, crate::layouts::TAG_OFFSET);
                    let offset = rask_layout::payload_offset_of(&dst_local.ty, ctx.target()) as i32;
                    let inner = Self::wrapper_arm(&dst_local.ty, false);
                    if wrap_as_some_aggregate {
                        Self::copy_bytes(builder, val, 0, addr, offset, rask_layout::size_of(inner, ctx.target()));
                    } else {
                        builder.ins().store(MemFlags::new(), val, addr, offset);
                    }
                }
                (None, None) => {}
            }
        } else {
            let var = ctx.var_map.get(dst)
                .ok_or_else(|| CodegenError::UnsupportedFeature("Variable not found".to_string()))?;
            builder.def_var(*var, val);
        }
        Ok(())
    }

    /// Store a scalar into a slot narrower than a word.
    ///
    /// A slot the layout packed into 1, 2 or 4 bytes gets a store that wide. An
    /// 8-byte store into a 4-byte slot walks into whatever follows: as a struct
    /// field it took the return address with it (#548), and as an array element
    /// it silently overwrote the next element (#902). Both callers share this so
    /// the two can't drift apart again.
    fn store_narrow(
        builder: &mut ClifFunctionBuilder,
        val: Value,
        addr: Value,
        offset: i32,
        size: u32,
    ) {
        let narrow = match size {
            1 => types::I8,
            2 => types::I16,
            _ => types::I32,
        };
        let val_ty = builder.func.dfg.value_type(val);
        let val = if val_ty.is_float() {
            // A float narrower than a word is an f32. The value can arrive as
            // an f64 all the same, so bring it to the slot's width first.
            let val = if val_ty.bits() > 32 {
                builder.ins().fdemote(types::F32, val)
            } else {
                val
            };
            builder.ins().bitcast(types::I32, MemFlags::new(), val)
        } else if val_ty.bits() > narrow.bits() {
            builder.ins().ireduce(narrow, val)
        } else if val_ty.bits() < narrow.bits() {
            builder.ins().uextend(narrow, val)
        } else {
            val
        };
        builder.ins().store(MemFlags::new(), val, addr, offset);
    }

    fn lower_store(
        builder: &mut ClifFunctionBuilder,
        addr: &LocalId,
        offset: &u32,
        value: &MirOperand,
        store_size: u32,
        ctx: &CodegenCtx,
    ) -> CodegenResult<()> {
        // A zero-sized value has nothing to write.
        if store_size == 0 {
            return Ok(());
        }
        let addr_val = builder.use_var(*ctx.var_map.get(addr)
            .ok_or_else(|| CodegenError::UnsupportedFeature("Address variable not found".to_string()))?);

        // If the value is a stack-allocated aggregate (struct/enum), copy its
        // data instead of storing the pointer. This handles Ok(struct_val) where
        // the struct data must be embedded in the Result's payload area.
        // Use the variable's current value (not the stack_slot address) because
        // the variable may alias another slot (e.g., p = struct_literal result).
        let is_aggregate = if let MirOperand::Local(src_id) = value {
            if let Some((_src_slot, src_size)) = ctx.stack_slot_map.get(src_id) {
                let effective_size = store_size.min(*src_size);
                // Copy the bytes even when the aggregate fits in 8 bytes.
                // Storing the pointer instead left the field aimed at the
                // constructing function's frame; it read back fine until
                // something reused that frame, which is how `Request.method`
                // arrived at the middleware with an out-of-range tag (#474).
                // Fields larger than 8 bytes were always copied — this makes
                // the small ones behave the same.
                let src_var = ctx.var_map.get(src_id)
                    .ok_or_else(|| CodegenError::UnsupportedFeature("Aggregate source not found".to_string()))?;
                let src_addr = builder.use_var(*src_var);
                Self::copy_bytes(builder, src_addr, 0, addr_val, *offset as i32, effective_size);
                true
            } else { false }
        } else { false };

        // An aggregate-typed *parameter* is a pointer to the caller's data.
        // Params get no stack slot of their own, so they miss the copy above and
        // the pointer itself would land in the field — `create_task(priority:
        // Priority)` stored the caller's stack address where the enum tag
        // belongs, and reading it back trapped on an out-of-range tag. Copy the
        // pointee, same as a slot-backed aggregate.
        let is_aggregate = is_aggregate || Self::copy_from_aggregate_param(
            builder, addr_val, *offset, value, store_size, ctx,
        );

        if !is_aggregate {
            let val = Self::lower_operand(builder, value, ctx)?;

            let val_ty = builder.func.dfg.value_type(val);

            // store_size > 8: the lowered value is a pointer to aggregate data
            // (e.g., string constant → 16-byte SSO). Copy word-by-word from
            // the source pointer instead of storing the pointer itself.
            //
            // Only when it really is a pointer, though, and an address is
            // always a word. An i128 is the one scalar wider than that:
            // Cranelift keeps it in a register pair, so the value *is* the
            // data. Copying from it emitted `load.i64` against an i128 and the
            // verifier rejected the function before anything ran — every
            // `struct S { balance: i128 }` and `Vec<i128>` failed to build
            // (#933). A plain store handles it, the same as any other scalar.
            if store_size > 8 && val_ty == types::I64 {
                Self::copy_bytes(builder, val, 0, addr_val, *offset as i32, store_size);
            } else {
                let flags = MemFlags::new();

                // A slot narrower than a word gets a store that wide. An
                // 8-byte store into a 4-byte slot walks into whatever follows:
                // a two-i32 tuple wrote its second element across the frame's
                // edge and took the return address with it, so the test
                // binary jumped into nowhere (#548).
                if matches!(store_size, 1 | 2 | 4) {
                    Self::store_narrow(builder, val, addr_val, *offset as i32, store_size);
                    return Ok(());
                }

                // Otherwise the slot is a full word (or an i128's two). Widen
                // a narrower value to fill it, so no stale bytes sit above it.
                let val = if val_ty == types::F32 {
                    builder.ins().fpromote(types::F64, val)
                } else if val_ty.is_int() && val_ty.bits() < 64 {
                    let src_mir = Self::operand_mir_type(value, ctx.locals);
                    Self::convert_value(builder, val, val_ty, types::I64, src_mir.as_ref())
                } else {
                    val
                };

                builder.ins().store(flags, val, addr_val, *offset as i32);
            }
        }
        Ok(())
    }

    /// Aggregate params are passed by pointer. Where the callee declares a
    /// struct/enum/tuple but the caller's own local is a scalar, spill the value
    /// into a stack slot and pass its address, so the callee's "this is a
    /// pointer" assumption always holds.
    ///
    /// MIR sometimes types an 8-byte struct as a bare `i64` — a payload
    /// extraction that had no checker type to read falls back to it — and then a
    /// value reaches a by-pointer param. Fixing every such fallback is the real
    /// cure; this makes the boundary safe either way.
    fn spill_scalars_for_aggregate_params(
        builder: &mut ClifFunctionBuilder,
        callee: &crate::builder::ProgramFn,
        arg_vals: &mut [Value],
        mir_args: &[MirOperand],
        ctx: &CodegenCtx,
    ) {
        let param_tys = &callee.params;
        for (i, param_ty) in param_tys.iter().enumerate() {
            if i >= arg_vals.len() {
                break;
            }
            if !matches!(
                param_ty,
                MirType::Struct(_) | MirType::Enum(_) | MirType::Tuple(_) | MirType::Array { .. }
            ) {
                continue;
            }
            // The operand's own type decides. Aggregate-typed operands already
            // hold a pointer; a scalar-typed one holds the value itself.
            let arg_is_aggregate = Self::operand_arg_type(&mir_args[i], ctx).is_none_or(|ty| {
                matches!(
                    ty,
                    MirType::Struct(_)
                        | MirType::Enum(_)
                        | MirType::Tuple(_)
                        | MirType::Array { .. }
                        | MirType::Ptr
                        | MirType::RawPtr
                        | MirType::Container(_)
                        // A `Heap<T>` standing where a `T` is expected (HP5):
                        // the block's address is the aggregate's address, so
                        // there is nothing to spill. Spilling it passed the
                        // address of a slot holding the pointer, and the callee
                        // read the pointer's bytes as the enum's tag —
                        // `sum(rest)` on a `Cons(i64, Heap<List>)` trapped on
                        // the second node.
                        | MirType::Heap(_)
                        // A link is the node's address (mem.racks/RK2), so it
                        // already is the pointer a `self: Task` takes. Spilled,
                        // `a.has_tag(t)` on a `Link<Task>` handed the method the
                        // address of the slot holding the link (#1285).
                        | MirType::Link(_)
                )
            });
            if arg_is_aggregate {
                continue;
            }
            // As big as the aggregate the callee reads, and as the value
            // stored into it.
            let (size, _) = (rask_layout::size_of(param_ty, ctx.target()), rask_layout::align_of(param_ty, ctx.target()));
            let have = builder.func.dfg.value_type(arg_vals[i]).bytes();
            let ss = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                size.max(have),
                0,
            )));
            ss.store(builder, arg_vals[i], 0);
            arg_vals[i] = ss.addr(builder, 0);
        }
    }

    /// MIR type of a call argument, looking in both locals and params.
    fn operand_arg_type(operand: &MirOperand, ctx: &CodegenCtx) -> Option<MirType> {
        match operand {
            MirOperand::Local(id) => ctx
                .locals
                .iter()
                .chain(ctx.params.iter())
                .find(|l| l.id == *id)
                .map(|l| l.ty.clone()),
            MirOperand::Constant(_) => None,
        }
    }

    /// Copy a struct/enum/tuple parameter's bytes into a field. Returns false
    /// when `value` isn't such a parameter and the caller should store a scalar.
    ///
    /// Only parameters qualify: every other aggregate local is slot-backed, and
    /// one that isn't means the MIR type doesn't match the representation —
    /// dereferencing it would turn a wrong value into a crash.
    fn copy_from_aggregate_param(
        builder: &mut ClifFunctionBuilder,
        addr_val: Value,
        offset: u32,
        value: &MirOperand,
        store_size: u32,
        ctx: &CodegenCtx,
    ) -> bool {
        let MirOperand::Local(src_id) = value else { return false };
        if ctx.stack_slot_map.contains_key(src_id) {
            return false;
        }
        let Some(local) = ctx.params.iter().find(|l| l.id == *src_id) else { return false };
        if !matches!(
            local.ty,
            MirType::Struct(_) | MirType::Enum(_) | MirType::Tuple(_) | MirType::Array { .. } | MirType::SimdVector { .. }
        ) {
            return false;
        }
        let (real_size, _) = (rask_layout::size_of(&local.ty, ctx.target()), rask_layout::align_of(&local.ty, ctx.target()));
        // Copy only what the value actually has.
        let size = store_size.min(real_size);
        if size == 0 {
            return false;
        }
        let Some(src_var) = ctx.var_map.get(src_id) else { return false };
        let src_addr = builder.use_var(*src_var);
        Self::copy_bytes(builder, src_addr, 0, addr_val, offset as i32, size);
        true
    }

    fn lower_closure_create(
        builder: &mut ClifFunctionBuilder,
        dst: &LocalId,
        body: rask_mir::FuncId,
        captures: &[rask_mir::ClosureCapture],
        heap: bool,
        task_bound: bool,
        clone: Option<rask_mir::FuncId>,
        ctx: &CodegenCtx,
    ) -> CodegenResult<()> {
        // The environment is laid out by MIR, which is also where the
        // closure body's `LoadCapture`s read it. An aggregate captured by
        // value is copied in whole, so it survives the parent's stack slot
        // being reused.
        let mut env_layout = crate::closures::ClosureEnvLayout::new();
        for c in captures {
            let local = ctx.locals.iter().chain(ctx.params.iter()).find(|l| l.id == c.local_id);
            let alloc_size = local.and_then(|l| {
                l.ty.needs_slot().then(|| rask_layout::size_of(&l.ty, ctx.target()))
            });
            let is_aggregate = !c.by_ref && alloc_size.is_some();
            if let Some(size) = alloc_size.filter(|_| is_aggregate) {
                if size != c.size {
                    return Err(CodegenError::UnsupportedFeature(format!(
                        "capture {:?} in `{body}` is {size} bytes, but MIR laid out {}",
                        c.local_id, c.size
                    )));
                }
            }
            env_layout.add_capture(c.local_id, c.offset, c.size, is_aggregate, c.by_ref);
            if !c.by_ref {
                if let Some(l) = local {
                    env_layout.align = env_layout.align.max(rask_layout::align_of(&l.ty, ctx.target()));
                }
            }
        }

        // Get function pointer for the closure function
        let func_ref = ctx.func_refs.funcs.get(&body)
            .ok_or_else(|| CodegenError::FunctionNotFound(body.to_string()))?;
        let func_ptr = builder.ins().func_addr(types::I64, *func_ref);

        // What the environment owns, as the header's entry list: the closure
        // is dropped and cloned by whoever holds it, which is usually not this
        // frame, so the block says it itself.
        let env_offsets = crate::elem_offsets::env_owned_offsets(captures, ctx.shapes());
        let holds_links = env_offsets.as_ref().is_some_and(|offs| crate::elem_offsets::names_links(offs));
        let (entries, count) = match env_offsets {
            Some(offs) => {
                let list = Self::element_offsets_global(builder, &offs, ctx).ok_or_else(|| {
                    CodegenError::UnsupportedFeature(format!(
                        "the owned-entry list of `{body}`'s environment was never registered"
                    ))
                })?;
                (list, builder.ins().iconst(types::I64, offs.len() as i64))
            }
            None => {
                let zero = builder.ins().iconst(types::I64, 0);
                (zero, zero)
            }
        };
        let clone = match clone {
            Some(f) => {
                let r = ctx.func_refs.funcs.get(&f)
                    .ok_or_else(|| CodegenError::FunctionNotFound(f.to_string()))?;
                builder.ins().func_addr(types::I64, *r)
            }
            None => builder.ins().iconst(types::I64, 0),
        };
        let closure_ptr = if heap {
            let alloc_ref = ctx.func_refs.get("rask_closure_alloc")
                .ok_or_else(|| CodegenError::FunctionNotFound("rask_closure_alloc".to_string()))?;
            crate::closures::allocate_closure_heap(
                builder, func_ptr, &env_layout, ctx.var_map, *alloc_ref, entries, count, clone,
                task_bound,
            )?
        } else {
            crate::closures::allocate_closure_stack(
                builder, func_ptr, &env_layout, ctx.var_map, entries, count, clone, task_bound,
            )?
        };
        // The environment's copies of captured links are slots the rack must
        // null on delete, like a struct field's (#1821).
        if holds_links {
            let reg = ctx.func_refs.get("rask_closure_register_links")
                .ok_or_else(|| CodegenError::FunctionNotFound("rask_closure_register_links".to_string()))?;
            builder.ins().call(*reg, &[closure_ptr]);
        }

        let var = ctx.var_map.get(dst)
            .ok_or_else(|| CodegenError::UnsupportedFeature(
                "ClosureCreate destination not found".to_string()
            ))?;
        builder.def_var(*var, closure_ptr);
        Ok(())
    }

    fn lower_closure_call(
        builder: &mut ClifFunctionBuilder,
        dst: &Option<LocalId>,
        closure: &LocalId,
        args: &[MirOperand],
        ctx: &CodegenCtx,
    ) -> CodegenResult<()> {
        let closure_val = builder.use_var(*ctx.var_map.get(closure)
            .ok_or_else(|| CodegenError::UnsupportedFeature(
                "Closure variable not found".to_string()
            ))?);

        // Lower arg values
        let mut arg_vals = Vec::new();
        for a in args {
            let val = Self::lower_operand(builder, a, ctx)?;
            arg_vals.push(val);
        }

        // Build signature: (args...) -> ret
        // call_closure will prepend env_ptr automatically
        let mut sig = builder.func.signature.clone();
        sig.params.clear();
        sig.returns.clear();

        for val in &arg_vals {
            let ty = builder.func.dfg.value_type(*val);
            sig.params.push(AbiParam::new(ty));
        }

        let mut dst_ptr = None;
        if let Some(dst_id) = dst {
            let dst_local = ctx.locals.iter().find(|l| l.id == *dst_id);
            if let Some(local) = dst_local {
                let cl_ret_ty = mir_to_cranelift_type(&local.ty)?;
                sig.returns.push(AbiParam::new(cl_ret_ty));
                // The closure body was declared with a destination parameter if
                // its answer is wider than a word, so the call has to supply one
                // (#1109). The destination's type is the closure's return type.
                if Self::returns_through_dst(&local.ty, ctx.target()) {
                    dst_ptr = Some(Self::call_dst_ptr(builder, Some(dst_id), &local.ty, ctx));
                }
            }
        }

        let call_inst = crate::closures::call_closure(
            builder, closure_val, sig, &arg_vals, dst_ptr,
        );

        if let Some(dst_id) = dst {
            let result = dst_ptr.or_else(|| builder.inst_results(call_inst).first().copied());
            if let Some(result) = result {
                let var = ctx.var_map.get(dst_id)
                    .ok_or_else(|| CodegenError::UnsupportedFeature(
                        "ClosureCall destination not found".to_string()
                    ))?;
                // A closure body is an ordinary Rask function, so it returns an
                // aggregate the way the Return terminator does: the bare value
                // when it fits in a word, otherwise a pointer into its own frame.
                // Neither survives being parked in the destination variable —
                // the word gets dereferenced as an address (#633) and the
                // pointer is overwritten by the next call's frame (#611). Copy
                // into the destination's own slot here, like every other call
                // site does.
                if let Some((ss, size)) = ctx.stack_slot_map.get(dst_id) {
                    Self::land_aggregate_result(builder, result, *ss, *size, dst_ptr.is_some());
                    let addr = ss.addr(builder, 0);
                    builder.def_var(*var, addr);
                } else {
                    builder.def_var(*var, result);
                }
            }
        }
        Ok(())
    }

    /// A scalar into an `any` box exactly `size` bytes big.
    fn store_box_scalar(builder: &mut ClifFunctionBuilder, val: Value, data_ptr: Value, size: u32) {
        if size == 0 {
            return;
        }
        if matches!(size, 1 | 2 | 4) {
            Self::store_narrow(builder, val, data_ptr, 0, size);
        } else {
            builder.ins().store(MemFlags::new(), val, data_ptr, 0);
        }
    }

    /// A lent `any I`: the fat pointer's data is the caller's own storage.
    /// Nothing is allocated, so nothing is released.
    fn lower_interface_lend(
        builder: &mut ClifFunctionBuilder,
        dst: &LocalId,
        addr: &MirOperand,
        vtable_name: &str,
        ctx: &CodegenCtx,
    ) -> CodegenResult<()> {
        let gv = ctx.vtable_globals.get(vtable_name).ok_or_else(|| {
            CodegenError::UnsupportedFeature(format!("InterfaceLend: vtable '{}' not found", vtable_name))
        })?;
        let vtable_ptr = builder.ins().global_value(types::I64, *gv);
        // A by-address local's var holds its address, as a pointer's does.
        let data_ptr = Self::lower_operand(builder, addr, ctx)?;
        let (ss, _) = ctx.stack_slot_map.get(dst).ok_or_else(|| {
            CodegenError::UnsupportedFeature("InterfaceLend destination stack slot not found".to_string())
        })?;
        let slot = ss.addr(builder, 0);
        builder.ins().store(MemFlags::new(), data_ptr, slot, crate::layouts::FAT_PTR_DATA_OFFSET);
        builder.ins().store(MemFlags::new(), vtable_ptr, slot, crate::layouts::FAT_PTR_VTABLE_OFFSET);
        let var = ctx.var_map.get(dst).ok_or_else(|| {
            CodegenError::UnsupportedFeature("InterfaceLend destination variable not found".to_string())
        })?;
        builder.def_var(*var, slot);
        Ok(())
    }

    fn lower_interface_box(
        builder: &mut ClifFunctionBuilder,
        dst: &LocalId,
        value: &MirOperand,
        vtable_name: &String,
        concrete_size: &u32,
        ctx: &CodegenCtx,
    ) -> CodegenResult<()> {
        let alloc_ref = ctx.func_refs.get("rask_box_alloc")
            .ok_or_else(|| CodegenError::FunctionNotFound("rask_box_alloc".to_string()))?;

        let gv = ctx.vtable_globals.get(vtable_name.as_str())
            .ok_or_else(|| CodegenError::UnsupportedFeature(
                format!("InterfaceBox: vtable '{}' not found", vtable_name)
            ))?;
        let vtable_ptr = builder.ins().global_value(types::I64, *gv);

        // The block carries a reference count in the word before the value, so
        // a derived container can share it — see `rask_box_alloc`, which sizes
        // and aligns the block from the vtable. The pointer that comes back is
        // the value's, so nothing downstream changes.
        let call_inst = builder.ins().call(*alloc_ref, &[vtable_ptr]);
        let data_ptr = builder.inst_results(call_inst)[0];

        // Copy concrete value to heap
        if let MirOperand::Local(src_id) = value {
            // A struct parameter has no slot of its own, only the pointer it
            // arrived as, so the slot map alone took it for a scalar and boxed
            // the pointer's bytes: `|d| show(d)` printed garbage for `d.name`.
            let by_address = ctx
                .locals
                .iter()
                .chain(ctx.params.iter())
                .find(|l| l.id == *src_id)
                .is_some_and(|l| l.ty.passed_by_address());
            if by_address || ctx.stack_slot_map.contains_key(src_id) {
                // Aggregate: memcpy from the source pointer the var holds —
                // not the local's own slot, which may be uninitialized when
                // the var aliases another slot (e.g. `_1 = _0`).
                let src_var = ctx.var_map.get(src_id)
                    .ok_or_else(|| CodegenError::UnsupportedFeature(
                        "InterfaceBox: source variable not found".to_string()
                    ))?;
                let src_ptr = builder.use_var(*src_var);
                // Exactly the value's bytes. Whole words with a whole-word
                // tail read past the source and wrote past the box.
                copy_bytes(builder, src_ptr, 0, data_ptr, 0, *concrete_size);
            } else {
                // Scalar: load from variable, store to heap
                let src_val = builder.use_var(*ctx.var_map.get(src_id)
                    .ok_or_else(|| CodegenError::UnsupportedFeature(
                        "InterfaceBox: source variable not found".to_string()
                    ))?);
                Self::store_box_scalar(builder, src_val, data_ptr, *concrete_size);
            }
        } else if let MirOperand::Constant(MirConst::String(_) | MirConst::Bytes(_)) = value {
            // A string literal lowers to the address of its 16-byte value,
            // like a string local does, so the box gets those bytes. Storing
            // the address itself left the box holding a pointer to a string
            // where every string method expects the string (#1778).
            let src_ptr = Self::lower_operand(builder, value, ctx)?;
            copy_bytes(builder, src_ptr, 0, data_ptr, 0, *concrete_size);
        } else {
            let src_val = Self::lower_operand(builder, value, ctx)?;
            Self::store_box_scalar(builder, src_val, data_ptr, *concrete_size);
        }


        // Store fat pointer into destination stack slot: [data_ptr, vtable_ptr]
        let (ss, _) = ctx.stack_slot_map.get(dst)
            .ok_or_else(|| CodegenError::UnsupportedFeature(
                "InterfaceBox destination stack slot not found".to_string()
            ))?;
        let dst_addr = ss.addr(builder, 0);
        builder.ins().store(MemFlags::new(), data_ptr, dst_addr, crate::layouts::FAT_PTR_DATA_OFFSET);
        builder.ins().store(MemFlags::new(), vtable_ptr, dst_addr, crate::layouts::FAT_PTR_VTABLE_OFFSET);

        // Set the variable to point to the stack slot
        let var = ctx.var_map.get(dst)
            .ok_or_else(|| CodegenError::UnsupportedFeature(
                "InterfaceBox destination variable not found".to_string()
            ))?;
        builder.def_var(*var, dst_addr);
        Ok(())
    }

    fn lower_interface_call(
        builder: &mut ClifFunctionBuilder,
        dst: &Option<LocalId>,
        interface_object: &LocalId,
        method_name: &String,
        vtable_offset: &u32,
        args: &[MirOperand],
        ctx: &CodegenCtx,
    ) -> CodegenResult<()> {
        // Load fat pointer components from interface object stack slot
        let obj_val = builder.use_var(*ctx.var_map.get(interface_object)
            .ok_or_else(|| CodegenError::UnsupportedFeature(
                "InterfaceCall: interface object variable not found".to_string()
            ))?);
        let data_ptr = builder.ins().load(types::I64, MemFlags::new(), obj_val, crate::layouts::FAT_PTR_DATA_OFFSET);
        let vtable_ptr = builder.ins().load(types::I64, MemFlags::new(), obj_val, crate::layouts::FAT_PTR_VTABLE_OFFSET);

        // Load function pointer from vtable
        let func_ptr = builder.ins().load(
            types::I64, MemFlags::new(), vtable_ptr, *vtable_offset as i32,
        );

        // Build signature: (data_ptr, args...) -> ret.
        //
        // From the operands' own types, not I64 for everything. An aggregate
        // travels as a pointer, but a float travels in a float register — an
        // `f64`-returning interface method declared as returning I64 put the ABI
        // and the callee on different registers entirely.
        let abi_ty = |ty: Option<&MirType>| -> Type {
            match ty {
                Some(
                    MirType::Struct(_)
                    | MirType::Enum(_)
                    | MirType::Tuple(_)
                    | MirType::Array { .. }
                    | MirType::Result { .. }
                    | MirType::Option(_)
                    | MirType::Buffer
                    | MirType::InterfaceObject { .. },
                ) => types::I64,
                Some(t) => mir_to_cranelift_type(t).unwrap_or(types::I64),
                None => types::I64,
            }
        };

        let ret_mir = dst
            .as_ref()
            .and_then(|id| ctx.locals.iter().find(|l| l.id == *id))
            .map(|l| l.ty.clone());
        // The implementing method was declared with a destination parameter if
        // its answer is wider than a word, so the dispatch has to supply one —
        // ahead of `self`, which is the order the declaration puts it in.
        // Getting this wrong is not a wrong value, it is the callee writing
        // through a pointer nobody passed (#1109).
        let dst_ptr = match &ret_mir {
            Some(ty)
                if Self::returns_through_dst(ty, ctx.target()) =>
            {
                Some(Self::call_dst_ptr(builder, dst.as_ref(), ty, ctx))
            }
            _ => None,
        };

        let mut sig = Signature::new(isa::CallConv::SystemV);
        if dst_ptr.is_some() {
            sig.params.push(AbiParam::special(
                types::I64,
                cranelift_codegen::ir::ArgumentPurpose::StructReturn,
            ));
        }
        sig.params.push(AbiParam::new(types::I64)); // data_ptr (self)
        let arg_tys: Vec<MirType> = args
            .iter()
            .map(|a| Self::operand_mir_type(a, ctx.locals).unwrap_or(MirType::I64))
            .collect();
        for ty in &arg_tys {
            sig.params.push(AbiParam::new(abi_ty(Some(ty))));
        }
        if !matches!(ret_mir, Some(MirType::Void)) && dst_ptr.is_none() {
            sig.returns.push(AbiParam::new(abi_ty(ret_mir.as_ref())));
        }

        // Build argument values
        let mut call_args = Vec::with_capacity(2 + args.len());
        if let Some(addr) = dst_ptr {
            call_args.push(addr);
        }
        call_args.push(data_ptr);
        for (arg, want) in args.iter().zip(arg_tys.iter()) {
            let want_cl = abi_ty(Some(want));
            let val = Self::lower_operand_typed(builder, arg, Some(want_cl), ctx)?;
            let val_ty = builder.func.dfg.value_type(val);
            let val = if val_ty != want_cl {
                Self::convert_value(builder, val, val_ty, want_cl, Some(want))
            } else {
                val
            };
            call_args.push(val);
        }

        let sig_ref = builder.import_signature(sig);
        let call_inst = builder.ins().call_indirect(sig_ref, func_ptr, &call_args);

        // A method that returns nothing has no result to land: the call
        // gave back no value, and nothing reads the void destination.
        let answers = !matches!(ret_mir, Some(MirType::Void));
        if let Some(dst_id) = dst.as_ref().filter(|_| answers) {
            let result = match dst_ptr {
                Some(addr) => addr,
                None => builder.inst_results(call_inst)[0],
            };
            let var = ctx.var_map.get(dst_id)
                .ok_or_else(|| CodegenError::UnsupportedFeature(
                    format!("InterfaceCall destination for '{}' not found", method_name)
                ))?;
            // Aggregate-returning methods hand back a pointer to data in the
            // callee frame, so copy into the dst's slot before that frame goes
            // away — except when the aggregate fits in a word, where a Rask
            // function returns the value itself (see the Return terminator).
            // Dereferencing that was the crash: a fieldless enum through a
            // vtable read address 1 (#474).
            if let Some((dst_ss, dst_size)) = ctx.stack_slot_map.get(dst_id) {
                Self::land_aggregate_result(builder, result, *dst_ss, *dst_size, dst_ptr.is_some());
                let addr = dst_ss.addr(builder, 0);
                builder.def_var(*var, addr);
            } else {
                builder.def_var(*var, result);
            }
        }
        Ok(())
    }

    /// A lane-wise operation on whole vectors (type.simd/DT1). Each 16-byte
    /// piece of the lanes is one vector instruction where the target has
    /// them and the instruction exists for the lane type; the lanes past the
    /// last whole piece, and every lane otherwise, are one scalar
    /// instruction each. MIR only sends the operations whose vector form
    /// gives every lane the scalar form's bits
    /// (`LaneOp::takes_whole_vectors`), so the two paths agree.
    #[allow(clippy::too_many_arguments)]
    fn lower_lane_op(
        builder: &mut ClifFunctionBuilder,
        dst: LocalId,
        op: rask_mir::LaneOp,
        left: &MirOperand,
        right: Option<&rask_mir::LaneRight>,
        elem: &MirType,
        lanes: u32,
        ctx: &CodegenCtx,
    ) -> CodegenResult<()> {
        let lane_ty = mir_to_cranelift_type(elem)?;
        let size = lane_ty.bytes();
        let float = lane_ty.is_float();
        let dst_addr = Self::lower_operand(builder, &MirOperand::Local(dst), ctx)?;
        let left_addr = Self::lower_operand(builder, left, ctx)?;
        enum Right {
            None,
            Vector(Value),
            Scalar(Value),
        }
        let right = match right {
            None => Right::None,
            Some(rask_mir::LaneRight::Vector(v)) => Right::Vector(Self::lower_operand(builder, v, ctx)?),
            Some(rask_mir::LaneRight::Scalar(s)) => {
                let v = Self::lower_operand_typed(builder, s, Some(lane_ty), ctx)?;
                let got = builder.func.dfg.value_type(v);
                Right::Scalar(if got == lane_ty { v } else { Self::convert_value(builder, v, got, lane_ty, None) })
            }
        };
        let apply = |builder: &mut ClifFunctionBuilder, a: Value, b: Option<Value>| -> CodegenResult<Value> {
            use rask_mir::LaneOp as L;
            let b = || b.ok_or_else(|| CodegenError::UnsupportedFeature("lane op: binary op with no right operand".into()));
            Ok(match op {
                L::Binary(BinOp::Add) if float => builder.ins().fadd(a, b()?),
                L::Binary(BinOp::Sub) if float => builder.ins().fsub(a, b()?),
                L::Binary(BinOp::Mul) if float => builder.ins().fmul(a, b()?),
                L::Binary(BinOp::Div) if float => builder.ins().fdiv(a, b()?),
                L::Unary(UnaryOp::Neg) if float => builder.ins().fneg(a),
                L::Binary(BinOp::BitAnd) if !float => builder.ins().band(a, b()?),
                L::Binary(BinOp::BitOr) if !float => builder.ins().bor(a, b()?),
                L::Binary(BinOp::BitXor) if !float => builder.ins().bxor(a, b()?),
                L::Binary(BinOp::WrappingAdd) if !float => builder.ins().iadd(a, b()?),
                L::Binary(BinOp::WrappingSub) if !float => builder.ins().isub(a, b()?),
                L::Binary(BinOp::WrappingMul) if !float => builder.ins().imul(a, b()?),
                L::Unary(UnaryOp::BitNot) if !float => builder.ins().bnot(a),
                _ => {
                    return Err(CodegenError::UnsupportedFeature(format!(
                        "internal compiler error: `{op:?}` on `{elem:?}` lanes isn't a whole-vector operation"
                    )))
                }
            })
        };
        let flags = MemFlags::new();
        let per_piece = 16 / size;
        // Neither x86_64 nor aarch64 has every vector form: x86_64 has no
        // 8-bit lane multiply. Those stay scalar.
        let has_form = !matches!(op, rask_mir::LaneOp::Binary(BinOp::WrappingMul) if size == 1);
        let mut i = 0;
        if ctx.vector_lanes && has_form && per_piece >= 2 {
            let vec_ty = lane_ty.by(per_piece).ok_or_else(|| {
                CodegenError::UnsupportedFeature(format!("no {per_piece}-lane vector of {lane_ty}"))
            })?;
            let splat = match right {
                Right::Scalar(s) => Some(builder.ins().splat(vec_ty, s)),
                _ => None,
            };
            while i + per_piece <= lanes {
                let off = (i * size) as i32;
                let a = builder.ins().load(vec_ty, flags, left_addr, off);
                let b = match right {
                    Right::None => None,
                    Right::Vector(addr) => Some(builder.ins().load(vec_ty, flags, addr, off)),
                    Right::Scalar(_) => splat,
                };
                let r = apply(builder, a, b)?;
                builder.ins().store(flags, r, dst_addr, off);
                i += per_piece;
            }
        }
        while i < lanes {
            let off = (i * size) as i32;
            let a = builder.ins().load(lane_ty, flags, left_addr, off);
            let b = match right {
                Right::None => None,
                Right::Vector(addr) => Some(builder.ins().load(lane_ty, flags, addr, off)),
                Right::Scalar(s) => Some(s),
            };
            let r = apply(builder, a, b)?;
            builder.ins().store(flags, r, dst_addr, off);
            i += 1;
        }
        Ok(())
    }

    fn lower_binary_op(
        builder: &mut ClifFunctionBuilder,
        op: &BinOp,
        left: &MirOperand,
        right: &MirOperand,
        expected_ty: Option<Type>,
        dst_mir_ty: Option<&MirType>,
        ctx: &CodegenCtx,
    ) -> CodegenResult<Value> {
        let is_comparison = matches!(op,
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
        );
        // Ops that answer a bool from operands of their own width. The
        // destination type can't set the operand width for these: an
        // `OverflowAdd` writing into a Bool slot would truncate both operands to
        // one byte, and `(2147483647 as i32).checked_add(1)` then asked whether
        // -1 + 0 overflows an i8 — no — so the overflow went unnoticed.
        let answers_bool = is_comparison || matches!(op,
            BinOp::OverflowAdd | BinOp::OverflowSub
            | BinOp::OverflowMul | BinOp::OverflowDiv
        );

        // Enums, structs, tuples and unions are held in stack slots and passed
        // around by pointer. A plain `icmp` on the two operands would compare
        // the slot addresses — always unequal for distinct values — so `==`
        // and `!=` must walk the contents instead (#399). This matches the
        // interpreter's `value_eq`: tags then payloads for enums, every field
        // for structs/tuples, and content (not pointer) equality for strings.
        if matches!(op, BinOp::Eq | BinOp::Ne) {
            let agg_ty = Self::operand_mir_type(left, ctx.locals)
                .filter(|t| Self::is_structural_eq_type(t))
                .or_else(|| Self::operand_mir_type(right, ctx.locals)
                    .filter(|t| Self::is_structural_eq_type(t)));
            if let Some(ty) = agg_ty {
                let lhs_ptr = Self::lower_operand(builder, left, ctx)?;
                let rhs_ptr = Self::lower_operand(builder, right, ctx)?;
                let eq = Self::emit_aggregate_eq(builder, ctx, lhs_ptr, rhs_ptr, &ty)?;
                return Ok(if matches!(op, BinOp::Ne) {
                    builder.ins().bxor_imm(eq, 1)
                } else {
                    eq
                });
            }
        }

        // Same reasoning for `<`/`<=`/`>`/`>=`: comparing the two slot
        // addresses answered from allocation order, so `a < b` on a struct was
        // whichever local was declared first. Walk the contents instead —
        // fields in declaration order, enum variant first then payload.
        if matches!(op, BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge) {
            let agg_ty = Self::operand_mir_type(left, ctx.locals)
                .filter(|t| Self::is_structural_ord_type(t))
                .or_else(|| Self::operand_mir_type(right, ctx.locals)
                    .filter(|t| Self::is_structural_ord_type(t)));
            if let Some(ty) = agg_ty {
                let lhs_ptr = Self::lower_operand(builder, left, ctx)?;
                let rhs_ptr = Self::lower_operand(builder, right, ctx)?;
                let cmp = Self::emit_aggregate_cmp(builder, ctx, lhs_ptr, rhs_ptr, &ty)?;
                let cc = match op {
                    BinOp::Lt => IntCC::SignedLessThan,
                    BinOp::Le => IntCC::SignedLessThanOrEqual,
                    BinOp::Gt => IntCC::SignedGreaterThan,
                    _ => IntCC::SignedGreaterThanOrEqual,
                };
                return Ok(builder.ins().icmp_imm(cc, cmp, 0));
            }
        }

        // A signed and an unsigned operand of a compare are each read at
        // their own width (#2419). Read at the left's, a wider right was cut
        // down first, so `1u8 == 257i16` answered true.
        let mixed_sign = is_comparison && matches!(
            (Self::operand_mir_type(left, ctx.locals), Self::operand_mir_type(right, ctx.locals)),
            (Some(l), Some(r)) if l.is_int_like() && r.is_int_like() && l.is_unsigned() != r.is_unsigned()
        );
        let operand_ty = if answers_bool { None } else { expected_ty };
        let lhs_val = Self::lower_operand_typed(builder, left, operand_ty, ctx)?;
        let lhs_ty = builder.func.dfg.value_type(lhs_val);
        let rhs_hint = if mixed_sign { None } else { Some(lhs_ty) };
        let rhs_val = Self::lower_operand_typed(builder, right, rhs_hint, ctx)?;
        let rhs_ty = builder.func.dfg.value_type(rhs_val);

        let is_float = lhs_ty.is_float() || rhs_ty.is_float();

        // A mixed-signedness comparison is answered by *value* (#308). Both
        // operands widen to one width, but they don't read the same way there: the
        // unsigned side is a bit pattern and the signed side a number, so one
        // `icmp` can only be right for one of them. Native compared as unsigned
        // and said `5 > -1` was false; the interpreter compared as signed and
        // said `u64::MAX > 1` was false. Each got the other's case wrong.
        //
        // A negative signed operand is below every unsigned one, and once it
        // isn't negative both sides are non-negative and unsigned order is
        // right — a sign check and a compare, which is what the design predicted.
        if is_comparison {
            let lt = Self::operand_mir_type(left, ctx.locals);
            let rt = Self::operand_mir_type(right, ctx.locals);
            if let (Some(lty), Some(rty)) = (&lt, &rt) {
                let mixed = lty.is_int_like() && rty.is_int_like()
                    && lty.is_unsigned() != rty.is_unsigned();
                if mixed {
                    let signed_on_left = !lty.is_unsigned();
                    // Widen each side the way its own type reads — zero-extend an
                    // unsigned operand, sign-extend a signed one — to i64, or to
                    // i128 when either side is 128-bit, so the unsigned side's
                    // every bit pattern and the signed side's every value both
                    // fit. Branch on the value's *actual* Cranelift type: a
                    // local's declared MIR width and the width it's held at
                    // don't always agree, and extending to its own width is a
                    // verifier error.
                    let wide = if lhs_ty == types::I128 || rhs_ty == types::I128 {
                        types::I128
                    } else {
                        types::I64
                    };
                    let widen = |b: &mut ClifFunctionBuilder, v: Value, ty: &MirType| -> Value {
                        let have = b.func.dfg.value_type(v);
                        if have == wide || !have.is_int() {
                            v
                        } else if ty.is_unsigned() {
                            b.ins().uextend(wide, v)
                        } else {
                            b.ins().sextend(wide, v)
                        }
                    };
                    let lw = widen(builder, lhs_val, lty);
                    let rw = widen(builder, rhs_val, rty);
                    let neg = if signed_on_left {
                        builder.ins().icmp_imm(IntCC::SignedLessThan, lw, 0)
                    } else {
                        builder.ins().icmp_imm(IntCC::SignedLessThan, rw, 0)
                    };
                    let ucc = match op {
                        BinOp::Eq => IntCC::Equal,
                        BinOp::Ne => IntCC::NotEqual,
                        BinOp::Lt => IntCC::UnsignedLessThan,
                        BinOp::Le => IntCC::UnsignedLessThanOrEqual,
                        BinOp::Gt => IntCC::UnsignedGreaterThan,
                        BinOp::Ge => IntCC::UnsignedGreaterThanOrEqual,
                        _ => unreachable!("checked by is_comparison"),
                    };
                    let ucmp = builder.ins().icmp(ucc, lw, rw);
                    // What the answer is when the signed side *is* negative.
                    let when_neg = match (op, signed_on_left) {
                        (BinOp::Eq, _) => false,
                        (BinOp::Ne, _) => true,
                        (BinOp::Lt, true) | (BinOp::Le, true) => true,
                        (BinOp::Gt, true) | (BinOp::Ge, true) => false,
                        (BinOp::Lt, false) | (BinOp::Le, false) => false,
                        (BinOp::Gt, false) | (BinOp::Ge, false) => true,
                        _ => unreachable!("checked by is_comparison"),
                    };
                    let fixed = builder.ins().iconst(types::I8, i64::from(when_neg));
                    return Ok(builder.ins().select(neg, fixed, ucmp));
                }
            }
        }

        // Signedness lives in the MIR type — a Cranelift integer carries none.
        // A constant operand has no type to read, so take it from whichever side
        // does; both operands of an arithmetic operator share a type anyway.
        // Reading only the left meant `200 / b` on a `u8` divided signed, and
        // 200 in an i8 is -56, so it answered 0 (#630).
        // When *both* operands are constants (e.g. `200 + 100`), neither has a
        // local to read a type from — fall back to the destination's MIR type,
        // which for arithmetic ops is the same type as the operands. That
        // fallback doesn't hold for comparisons (destination is always Bool),
        // so it's skipped there; a bare `200 < 100` has no width-dependent
        // signedness to get wrong anyway (#328).
        let is_unsigned = Self::operand_mir_type(left, ctx.locals)
            .or_else(|| Self::operand_mir_type(right, ctx.locals))
            .map(|t| t.is_unsigned())
            .unwrap_or_else(|| {
                if answers_bool { false } else { dst_mir_ty.is_some_and(|t| t.is_unsigned()) }
            });

        // Reconcile operand types
        let (lhs_val, rhs_val) = if lhs_ty == rhs_ty {
            (lhs_val, rhs_val)
        } else if lhs_ty.is_int() && rhs_ty.is_int() {
            // Widen narrower integer
            if lhs_ty.bits() < rhs_ty.bits() {
                (Self::convert_value(builder, lhs_val, lhs_ty, rhs_ty, None), rhs_val)
            } else {
                (lhs_val, Self::convert_value(builder, rhs_val, rhs_ty, lhs_ty, None))
            }
        } else if lhs_ty.is_float() && rhs_ty.is_float() {
            // Promote narrower float
            if lhs_ty.bits() < rhs_ty.bits() {
                (builder.ins().fpromote(rhs_ty, lhs_val), rhs_val)
            } else {
                (lhs_val, builder.ins().fpromote(lhs_ty, rhs_val))
            }
        } else if lhs_ty.is_int() && rhs_ty.is_float() {
            // Convert int to float to match rhs
            (builder.ins().fcvt_from_sint(rhs_ty, lhs_val), rhs_val)
        } else if lhs_ty.is_float() && rhs_ty.is_int() {
            // Convert int to float to match lhs
            (lhs_val, builder.ins().fcvt_from_sint(lhs_ty, rhs_val))
        } else {
            (lhs_val, rhs_val)
        };

        let result = if is_float {
            match op {
                BinOp::Add => builder.ins().fadd(lhs_val, rhs_val),
                BinOp::Sub => builder.ins().fsub(lhs_val, rhs_val),
                BinOp::Mul => builder.ins().fmul(lhs_val, rhs_val),
                BinOp::Div => builder.ins().fdiv(lhs_val, rhs_val),
                BinOp::Mod => {
                    // fmod: a - trunc(a/b) * b
                    let div = builder.ins().fdiv(lhs_val, rhs_val);
                    let trunc = builder.ins().trunc(div);
                    let prod = builder.ins().fmul(trunc, rhs_val);
                    builder.ins().fsub(lhs_val, prod)
                }
                BinOp::Eq => builder.ins().fcmp(FloatCC::Equal, lhs_val, rhs_val),
                BinOp::Ne => builder.ins().fcmp(FloatCC::NotEqual, lhs_val, rhs_val),
                BinOp::Lt => builder.ins().fcmp(FloatCC::LessThan, lhs_val, rhs_val),
                BinOp::Le => builder.ins().fcmp(FloatCC::LessThanOrEqual, lhs_val, rhs_val),
                BinOp::Gt => builder.ins().fcmp(FloatCC::GreaterThan, lhs_val, rhs_val),
                BinOp::Ge => builder.ins().fcmp(FloatCC::GreaterThanOrEqual, lhs_val, rhs_val),
                BinOp::And => builder.ins().band(lhs_val, rhs_val),
                BinOp::Or => builder.ins().bor(lhs_val, rhs_val),
                _ => return Err(CodegenError::UnsupportedFeature(format!("Bitwise op {:?} not valid on floats", op))),
            }
        } else {
            // Checked integer arithmetic (type.overflow OV1–OV4, SH1).
            // The *_overflow instructions give a result + overflow flag;
            // div/shift guards branch to a panic block. Type is the
            // reconciled operand type, so checks are width-correct.
            let int_ty = builder.func.dfg.value_type(lhs_val);
            // Cranelift lowers `iadd`/`isub` and their overflow forms at 128
            // bits, so checked `+` and `-` need nothing special. `imul`'s
            // overflow forms have no rule — the verifier rejects them outright —
            // and division and remainder have no rule at all, so those three go
            // through the runtime and come back with a status (#762).
            if int_ty == types::I128 && matches!(op, BinOp::Mul | BinOp::Div | BinOp::Mod) {
                let (name, kind, symbol) = match (op, is_unsigned) {
                    (BinOp::Mul, false) => ("rask_i128_mul", OvKind::Mul, "*"),
                    (BinOp::Mul, true) => ("rask_u128_mul", OvKind::Mul, "*"),
                    (BinOp::Div, false) => ("rask_i128_div", OvKind::DivMinByNegOne, "/"),
                    (BinOp::Div, true) => ("rask_u128_div", OvKind::DivMinByNegOne, "/"),
                    (BinOp::Mod, false) => ("rask_i128_rem", OvKind::DivMinByNegOne, "/"),
                    _ => ("rask_u128_rem", OvKind::DivMinByNegOne, "/"),
                };
                return Self::emit_i128_helper(
                    builder, ctx, name, lhs_val, rhs_val, kind, symbol, is_unsigned,
                );
            }
            match op {
                BinOp::Add => {
                    let (res, of) = if is_unsigned {
                        builder.ins().uadd_overflow(lhs_val, rhs_val)
                    } else {
                        builder.ins().sadd_overflow(lhs_val, rhs_val)
                    };
                    Self::guard_overflow_binary(
                        builder, ctx, of, OvKind::Add, "+",
                        int_ty.bits(), is_unsigned, lhs_val, rhs_val,
                    );
                    res
                }
                BinOp::Sub => {
                    let (res, of) = if is_unsigned {
                        builder.ins().usub_overflow(lhs_val, rhs_val)
                    } else {
                        builder.ins().ssub_overflow(lhs_val, rhs_val)
                    };
                    Self::guard_overflow_binary(
                        builder, ctx, of, OvKind::Sub, "-",
                        int_ty.bits(), is_unsigned, lhs_val, rhs_val,
                    );
                    res
                }
                BinOp::Mul => {
                    let (res, of) = if is_unsigned {
                        builder.ins().umul_overflow(lhs_val, rhs_val)
                    } else {
                        builder.ins().smul_overflow(lhs_val, rhs_val)
                    };
                    Self::guard_overflow_binary(
                        builder, ctx, of, OvKind::Mul, "*",
                        int_ty.bits(), is_unsigned, lhs_val, rhs_val,
                    );
                    res
                }
                BinOp::Div if is_unsigned => {
                    if let Some(k) = Self::const_power_of_two(right) {
                        builder.ins().ushr_imm(lhs_val, k as i64)
                    } else {
                        Self::guard_div_zero(builder, ctx, rhs_val, int_ty);
                        builder.ins().udiv(lhs_val, rhs_val)
                    }
                }
                BinOp::Div => {
                    if let Some(k) = Self::const_power_of_two(right) {
                        // Signed div by 2^k: (value + ((value >> 63) >>> (64-k))) >> k
                        let bits = builder.func.dfg.value_type(lhs_val).bits() as i64;
                        let sign = builder.ins().sshr_imm(lhs_val, bits - 1);
                        let correction = builder.ins().ushr_imm(sign, bits - k as i64);
                        let adjusted = builder.ins().iadd(lhs_val, correction);
                        builder.ins().sshr_imm(adjusted, k as i64)
                    } else {
                        Self::guard_div_zero(builder, ctx, rhs_val, int_ty);
                        Self::guard_div_overflow(builder, ctx, lhs_val, rhs_val, int_ty);
                        builder.ins().sdiv(lhs_val, rhs_val)
                    }
                }
                BinOp::Mod if is_unsigned => {
                    if let Some(k) = Self::const_power_of_two(right) {
                        let ty = builder.func.dfg.value_type(lhs_val);
                        let mask = Self::iconst_at(builder, ty, (1i128 << k) - 1);
                        builder.ins().band(lhs_val, mask)
                    } else {
                        Self::guard_div_zero(builder, ctx, rhs_val, int_ty);
                        builder.ins().urem(lhs_val, rhs_val)
                    }
                }
                BinOp::Mod => {
                    Self::guard_div_zero(builder, ctx, rhs_val, int_ty);
                    Self::guard_div_overflow(builder, ctx, lhs_val, rhs_val, int_ty);
                    builder.ins().srem(lhs_val, rhs_val)
                }
                BinOp::BitAnd => builder.ins().band(lhs_val, rhs_val),
                BinOp::BitOr => builder.ins().bor(lhs_val, rhs_val),
                BinOp::BitXor => builder.ins().bxor(lhs_val, rhs_val),
                BinOp::Shl => {
                    Self::guard_shift(builder, ctx, rhs_val, int_ty, is_unsigned);
                    builder.ins().ishl(lhs_val, rhs_val)
                }
                BinOp::Shr if is_unsigned => {
                    Self::guard_shift(builder, ctx, rhs_val, int_ty, is_unsigned);
                    builder.ins().ushr(lhs_val, rhs_val)
                }
                BinOp::Shr => {
                    Self::guard_shift(builder, ctx, rhs_val, int_ty, is_unsigned);
                    builder.ins().sshr(lhs_val, rhs_val)
                }
                // Rotation wraps within the width, so it needs no shift guard:
                // any amount is well-defined.
                BinOp::RotateLeft => builder.ins().rotl(lhs_val, rhs_val),
                BinOp::RotateRight => builder.ins().rotr(lhs_val, rhs_val),
                // OV5 — the checked forms above with the guard taken off. The
                // machine already wraps; the panic was the extra part.
                BinOp::WrappingAdd => builder.ins().iadd(lhs_val, rhs_val),
                BinOp::WrappingSub => builder.ins().isub(lhs_val, rhs_val),
                BinOp::WrappingMul => builder.ins().imul(lhs_val, rhs_val),
                // SH2 — the amount is masked to the width instead of trapping,
                // so every amount means something. `x.wrapping_shl(9)` on a
                // `u8` shifts by 1.
                BinOp::WrappingShl => {
                    let amount = Self::mask_shift_amount(builder, rhs_val, int_ty);
                    builder.ins().ishl(lhs_val, amount)
                }
                BinOp::WrappingShr => {
                    let amount = Self::mask_shift_amount(builder, rhs_val, int_ty);
                    if is_unsigned {
                        builder.ins().ushr(lhs_val, amount)
                    } else {
                        builder.ins().sshr(lhs_val, amount)
                    }
                }
                BinOp::SaturatingAdd | BinOp::SaturatingSub | BinOp::SaturatingMul => {
                    Self::emit_saturating(builder, *op, lhs_val, rhs_val, int_ty, is_unsigned)
                }
                // The flag on its own, for the lowering that builds a `T?` or a
                // `(T, bool)` around it.
                BinOp::OverflowAdd => {
                    let (_, of) = if is_unsigned {
                        builder.ins().uadd_overflow(lhs_val, rhs_val)
                    } else {
                        builder.ins().sadd_overflow(lhs_val, rhs_val)
                    };
                    of
                }
                BinOp::OverflowSub => {
                    let (_, of) = if is_unsigned {
                        builder.ins().usub_overflow(lhs_val, rhs_val)
                    } else {
                        builder.ins().ssub_overflow(lhs_val, rhs_val)
                    };
                    of
                }
                BinOp::OverflowMul => {
                    let (_, of) = if is_unsigned {
                        builder.ins().umul_overflow(lhs_val, rhs_val)
                    } else {
                        builder.ins().smul_overflow(lhs_val, rhs_val)
                    };
                    of
                }
                // Division fails two ways: a zero divisor, and the one signed
                // pair whose quotient isn't representable.
                BinOp::OverflowDiv => {
                    let zero = Self::iconst_at(builder, int_ty, 0);
                    let by_zero = builder.ins().icmp(IntCC::Equal, rhs_val, zero);
                    if is_unsigned {
                        by_zero
                    } else {
                        let min = Self::emit_type_min(builder, int_ty);
                        let neg_one = Self::iconst_at(builder, int_ty, -1);
                        let lhs_is_min = builder.ins().icmp(IntCC::Equal, lhs_val, min);
                        let rhs_is_neg_one = builder.ins().icmp(IntCC::Equal, rhs_val, neg_one);
                        let no_quotient = builder.ins().band(lhs_is_min, rhs_is_neg_one);
                        builder.ins().bor(by_zero, no_quotient)
                    }
                }
                BinOp::Eq => builder.ins().icmp(IntCC::Equal, lhs_val, rhs_val),
                BinOp::Ne => builder.ins().icmp(IntCC::NotEqual, lhs_val, rhs_val),
                BinOp::Lt if is_unsigned => builder.ins().icmp(IntCC::UnsignedLessThan, lhs_val, rhs_val),
                BinOp::Lt => builder.ins().icmp(IntCC::SignedLessThan, lhs_val, rhs_val),
                BinOp::Le if is_unsigned => builder.ins().icmp(IntCC::UnsignedLessThanOrEqual, lhs_val, rhs_val),
                BinOp::Le => builder.ins().icmp(IntCC::SignedLessThanOrEqual, lhs_val, rhs_val),
                BinOp::Gt if is_unsigned => builder.ins().icmp(IntCC::UnsignedGreaterThan, lhs_val, rhs_val),
                BinOp::Gt => builder.ins().icmp(IntCC::SignedGreaterThan, lhs_val, rhs_val),
                BinOp::Ge if is_unsigned => builder.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, lhs_val, rhs_val),
                BinOp::Ge => builder.ins().icmp(IntCC::SignedGreaterThanOrEqual, lhs_val, rhs_val),
                BinOp::And => builder.ins().band(lhs_val, rhs_val),
                BinOp::Or => builder.ins().bor(lhs_val, rhs_val),
            }
        };
        Ok(result)
    }

    // ─── Structural equality for aggregates (#399) ──────────────────────
    // `==`/`!=` on an aggregate compares contents, not the slot address.
    // Every comparison returns an i8 (0/1). Scalars load at their storage
    // width and `icmp`/`fcmp`; strings and other heap values go through the
    // runtime content comparison; nested aggregates recurse.

    /// Aggregate types whose `==`/`!=` needs a structural (not pointer)
    /// comparison. Strings are already broken into `string_eq` calls during
    /// MIR lowering, so they never reach here as a top-level operand.
    fn is_structural_eq_type(ty: &MirType) -> bool {
        match ty {
            MirType::Struct(_) | MirType::Enum(_) | MirType::Tuple(_)
            | MirType::Union(_) | MirType::Array { .. } => true,
            // A niche option — `Handle<T>?` or `Link<T>?` — is one word: the
            // value itself, with a reserved word for `none`. There's no slot to
            // walk, and comparing the two words directly is already right.
            // Walking one loaded a tag byte through the value, and for a `none`
            // link that value is the null address (#959).
            MirType::Option(inner) => !inner.is_niche_payload(),
            _ => false,
        }
    }

    /// Compare two aggregates (pointed to by `lhs`/`rhs`) for structural
    /// equality. Returns an i8 (1 = equal).
    fn emit_aggregate_eq(
        builder: &mut ClifFunctionBuilder,
        ctx: &CodegenCtx,
        lhs: Value,
        rhs: Value,
        ty: &MirType,
    ) -> CodegenResult<Value> {
        match ty {
            MirType::Struct(id) => Self::emit_struct_eq(builder, ctx, lhs, rhs, id.id as usize),
            MirType::Enum(id) => Self::emit_enum_eq(builder, ctx, lhs, rhs, id.id as usize),
            MirType::Option(inner) if rask_layout::wrapper_of(ty, ctx.target()).is_some() => {
                let arms = vec![
                    (crate::layouts::TAG_PRESENT, Some((**inner).clone())),
                    (crate::layouts::TAG_ABSENT, None),
                ];
                Self::emit_tagged_eq(builder, ctx, lhs, rhs, rask_layout::payload_offset_of(ty, ctx.target()), &arms)
            }
            MirType::Result { ok, err } => {
                let arms = vec![
                    (crate::layouts::TAG_PRESENT, Some((**ok).clone())),
                    (crate::layouts::TAG_ABSENT, Some((**err).clone())),
                ];
                Self::emit_tagged_eq(builder, ctx, lhs, rhs, rask_layout::payload_offset_of(ty, ctx.target()), &arms)
            }
            MirType::Tuple(elems) => {
                // Tuple elements are packed at their natural offsets (see the
                // tuple-literal lowering); mirror that packing here.
                let elems = elems.clone();
                let mut acc = builder.ins().iconst(types::I8, 1);
                for (e, offset) in elems.iter().zip(rask_layout::tuple_offsets(&elems, ctx.target())) {
                    let l = builder.ins().iadd_imm(lhs, offset as i64);
                    let r = builder.ins().iadd_imm(rhs, offset as i64);
                    let eeq = Self::emit_field_eq_mir(builder, ctx, l, r, e)?;
                    acc = builder.ins().band(acc, eeq);
                }
                Ok(acc)
            }
            MirType::Array { elem, len } => {
                let stride = rask_layout::size_of(elem.as_ref(), ctx.target());
                let mut acc = builder.ins().iconst(types::I8, 1);
                for i in 0..*len {
                    let off = (i * stride) as i64;
                    let l = builder.ins().iadd_imm(lhs, off);
                    let r = builder.ins().iadd_imm(rhs, off);
                    let eeq = Self::emit_field_eq_mir(builder, ctx, l, r, elem)?;
                    acc = builder.ins().band(acc, eeq);
                }
                Ok(acc)
            }
            MirType::Union(members) => {
                let arms: Vec<_> = members
                    .iter()
                    .enumerate()
                    .map(|(i, m)| (i as i64, Some(m.clone())))
                    .collect();
                Self::emit_tagged_eq(builder, ctx, lhs, rhs, rask_layout::payload_offset_of(ty, ctx.target()), &arms)
            }
            _ => Ok(Self::emit_bytes_eq(builder, lhs, rhs, rask_layout::size_of(ty, ctx.target()))),
        }
    }

    /// Compare two tagged slots — a `T?`, a `T or E`, a union. Equal when the
    /// tags agree and the payloads of that arm compare equal; an arm with no
    /// payload (`none`) is equal on the tag alone.
    ///
    /// The payload has to be read as the arm the tag names, and only then.
    /// A `none` slot's payload is never written, and the bytes between the tag
    /// and the payload are padding, so comparing the slots byte by byte
    /// answered whatever the stack held. Before `T?` compared at all, `a == b`
    /// on two `f32?` compared the two slot addresses (#638).
    fn emit_tagged_eq(
        builder: &mut ClifFunctionBuilder,
        ctx: &CodegenCtx,
        lhs: Value,
        rhs: Value,
        payload_offset: u32,
        arms: &[(i64, Option<MirType>)],
    ) -> CodegenResult<Value> {
        let tag_off = crate::layouts::TAG_OFFSET;
        let tag_l = builder.ins().load(types::I8, MemFlags::new(), lhs, tag_off);
        let tag_r = builder.ins().load(types::I8, MemFlags::new(), rhs, tag_off);
        let same_tag = builder.ins().icmp(IntCC::Equal, tag_l, tag_r);

        let merge = builder.create_block();
        builder.append_block_param(merge, types::I8);
        let dispatch = builder.create_block();
        let false_v = builder.ins().iconst(types::I8, 0);
        builder.ins().brif(same_tag, dispatch, &[], merge, &[false_v.into()]);
        builder.switch_to_block(dispatch);
        builder.seal_block(dispatch);

        // A chain of tag tests; the last arm takes whatever is left.
        for (i, (tag, payload)) in arms.iter().enumerate() {
            let arm_block = builder.create_block();
            let next = (i + 1 < arms.len()).then(|| builder.create_block());
            match next {
                Some(next) => {
                    let is_arm = builder.ins().icmp_imm(IntCC::Equal, tag_l, *tag);
                    builder.ins().brif(is_arm, arm_block, &[], next, &[]);
                }
                None => {
                    builder.ins().jump(arm_block, &[]);
                }
            }
            builder.switch_to_block(arm_block);
            builder.seal_block(arm_block);
            let eq = match payload {
                Some(ty) => {
                    let l = builder.ins().iadd_imm(lhs, payload_offset as i64);
                    let r = builder.ins().iadd_imm(rhs, payload_offset as i64);
                    Self::emit_field_eq_mir(builder, ctx, l, r, ty)?
                }
                None => builder.ins().iconst(types::I8, 1),
            };
            builder.ins().jump(merge, &[eq.into()]);
            if let Some(next) = next {
                builder.switch_to_block(next);
                builder.seal_block(next);
            }
        }

        builder.switch_to_block(merge);
        builder.seal_block(merge);
        Ok(builder.block_params(merge)[0])
    }

    /// Compare every field of the struct at layout index `idx`.
    fn emit_struct_eq(
        builder: &mut ClifFunctionBuilder,
        ctx: &CodegenCtx,
        lhs: Value,
        rhs: Value,
        idx: usize,
    ) -> CodegenResult<Value> {
        // Snapshot field descriptors so no borrow of `ctx` is held across the
        // recursive field comparisons (which also read `ctx`).
        let fields: Vec<(u32, MirType)> = {
            let layout = ctx.struct_layouts.get(idx).ok_or_else(|| {
                CodegenError::UnsupportedFeature("struct layout missing for equality".into())
            })?;
            layout
                .fields
                .iter()
                .zip(ctx.field_types.struct_fields(idx as u32))
                .map(|(f, ty)| (f.offset, ty.clone()))
                .collect()
        };
        let mut acc = builder.ins().iconst(types::I8, 1);
        for (off, fty) in fields {
            let l = builder.ins().iadd_imm(lhs, off as i64);
            let r = builder.ins().iadd_imm(rhs, off as i64);
            let feq = Self::emit_field_eq_mir(builder, ctx, l, r, &fty)?;
            acc = builder.ins().band(acc, feq);
        }
        Ok(acc)
    }

    /// Compare two enums: tags first, then the payload of the shared variant.
    /// Different tags short-circuit to "not equal".
    /// Load an enum's variant tag at the width the layout gives it.
    ///
    /// An `I64` load here reads past the end of a fieldless enum — its whole
    /// storage is the tag, one byte of it — so `a == b` answered from whatever
    /// sat next to the slot. It agreed with itself often enough to look right
    /// and flipped under `RASK_POISON_STACK=1`: `cmp(a, b) == Ordering.Greater`
    /// inside a generic body was simply false. `EnumTag` and `emit_tagged_eq`
    /// already read the declared width; this is the third place that has to.
    fn load_enum_tag(
        builder: &mut ClifFunctionBuilder,
        ctx: &CodegenCtx,
        ptr: Value,
        idx: usize,
    ) -> Value {
        let (offset, ty) = match ctx.enum_layouts.get(idx) {
            Some(layout) => {
                let tag_size = layout.tag_bytes();
                let ty = match tag_size {
                    8 => types::I64,
                    4 => types::I32,
                    2 => types::I16,
                    _ => types::I8,
                };
                (layout.tag_offset as i32, ty)
            }
            None => (0, types::I8),
        };
        let raw = builder.ins().load(ty, MemFlags::new(), ptr, offset);
        if ty == types::I64 {
            raw
        } else {
            builder.ins().uextend(types::I64, raw)
        }
    }

    fn emit_enum_eq(
        builder: &mut ClifFunctionBuilder,
        ctx: &CodegenCtx,
        lhs: Value,
        rhs: Value,
        idx: usize,
    ) -> CodegenResult<Value> {
        // (tag value, payload offset, [(field offset, field type)])
        let variants: Vec<(u64, u32, Vec<(u32, MirType)>)> = {
            let layout = ctx.enum_layouts.get(idx).ok_or_else(|| {
                CodegenError::UnsupportedFeature("enum layout missing for equality".into())
            })?;
            layout.variants.iter().enumerate().map(|(i, v)| {
                let fields = v.fields.iter()
                    .zip(ctx.field_types.variant_fields(idx as u32, i))
                    .map(|(f, ty)| (f.offset, ty.clone()))
                    .collect::<Vec<_>>();
                (v.tag, v.payload_offset, fields)
            }).collect()
        };

        let tag_l = Self::load_enum_tag(builder, ctx, lhs, idx);
        let tag_r = Self::load_enum_tag(builder, ctx, rhs, idx);
        let tags_eq = builder.ins().icmp(IntCC::Equal, tag_l, tag_r);

        // Fieldless enum (plain tag union): equality is just tag equality.
        if variants.iter().all(|(_, _, f)| f.is_empty()) {
            return Ok(tags_eq);
        }

        // result = tags_eq && payload matches for the (now shared) variant.
        let merge = builder.create_block();
        builder.append_block_param(merge, types::I8);
        let cmp_payload = builder.create_block();
        let false_v = builder.ins().iconst(types::I8, 0);
        builder.ins().brif(tags_eq, cmp_payload, &[], merge, &[false_v]);

        builder.switch_to_block(cmp_payload);
        builder.seal_block(cmp_payload);
        // `equal_v` dominates the whole chain below (all reached only through
        // cmp_payload), so it is valid to reuse in the trailing jump.
        let equal_v = builder.ins().iconst(types::I8, 1);
        let mut chain_blocks = Vec::new();
        for (tag_val, poff, fields) in variants.iter().filter(|(_, _, f)| !f.is_empty()) {
            let var_block = builder.create_block();
            let next_block = builder.create_block();
            let tv = builder.ins().iconst(types::I64, *tag_val as i64);
            let is_this = builder.ins().icmp(IntCC::Equal, tag_l, tv);
            builder.ins().brif(is_this, var_block, &[], next_block, &[]);

            builder.switch_to_block(var_block);
            builder.seal_block(var_block);
            let mut acc = builder.ins().iconst(types::I8, 1);
            for (foff, fty) in fields {
                let field_off = (*poff + *foff) as i64;
                let l = builder.ins().iadd_imm(lhs, field_off);
                let r = builder.ins().iadd_imm(rhs, field_off);
                let feq = Self::emit_field_eq_mir(builder, ctx, l, r, fty)?;
                acc = builder.ins().band(acc, feq);
            }
            builder.ins().jump(merge, &[acc]);

            builder.switch_to_block(next_block);
            chain_blocks.push(next_block);
        }
        // Tags matched but the variant carries no payload → equal.
        builder.ins().jump(merge, &[equal_v]);
        for b in chain_blocks {
            builder.seal_block(b);
        }

        builder.switch_to_block(merge);
        builder.seal_block(merge);
        Ok(builder.block_params(merge)[0])
    }

    /// Compare a value of MIR type `ty` held at `lhs`/`rhs`.
    fn emit_field_eq_mir(
        builder: &mut ClifFunctionBuilder,
        ctx: &CodegenCtx,
        lhs: Value,
        rhs: Value,
        ty: &MirType,
    ) -> CodegenResult<Value> {
        match ty {
            MirType::F32 | MirType::F64 => {
                let lty = mir_to_cranelift_type(ty)?;
                let a = builder.ins().load(lty, MemFlags::new(), lhs, 0);
                let b = builder.ins().load(lty, MemFlags::new(), rhs, 0);
                Ok(builder.ins().fcmp(FloatCC::Equal, a, b))
            }
            MirType::Buffer => Self::emit_string_eq(builder, ctx, lhs, rhs),
            MirType::Struct(_) | MirType::Enum(_) | MirType::Tuple(_)
            | MirType::Union(_) | MirType::Array { .. } | MirType::Result { .. } => {
                Self::emit_aggregate_eq(builder, ctx, lhs, rhs, ty)
            }
            MirType::Option(_) if rask_layout::wrapper_of(ty, ctx.target()).is_some() => {
                Self::emit_aggregate_eq(builder, ctx, lhs, rhs, ty)
            }
            MirType::Bool | MirType::I8 | MirType::I16 | MirType::I32 | MirType::I64
            | MirType::U8 | MirType::U16 | MirType::U32 | MirType::U64
            | MirType::Char | MirType::Ptr | MirType::RawPtr | MirType::Container(_) => {
                let lty = mir_to_cranelift_type(ty)?;
                let a = builder.ins().load(lty, MemFlags::new(), lhs, 0);
                let b = builder.ins().load(lty, MemFlags::new(), rhs, 0);
                Ok(builder.ins().icmp(IntCC::Equal, a, b))
            }
            // Option/Result and friends as a nested element: compare the
            // raw slot bytes. Correct for POD payloads; heap payloads nested
            // this deep aren't content-compared yet.
            _ => Ok(Self::emit_bytes_eq(builder, lhs, rhs, rask_layout::size_of(ty, ctx.target()))),
        }
    }

    /// The Cranelift type of a scalar `size` bytes wide. Every value holds its
    /// own width, so the width is the type: reading eight bytes out of a
    /// four-byte field takes its neighbour with it, which is how two equal
    /// `Vec2 { x: i32, y: i32 }` compared unequal (#1083).
    fn field_scalar_type(is_float: bool, size: u32) -> Type {
        if is_float {
            if size >= 8 { types::F64 } else { types::F32 }
        } else {
            match size {
                0 | 1 => types::I8,
                2 => types::I16,
                3 | 4 => types::I32,
                16 => types::I128,
                _ => types::I64,
            }
        }
    }

    /// Aggregate types with a defined ordering: structs lexicographically by
    /// declaration order (CO3), enums by variant order then payload (CO1),
    /// tuples and arrays elementwise. Unions have no active-variant tag, so
    /// there's nothing to order them by.
    fn is_structural_ord_type(ty: &MirType) -> bool {
        matches!(ty,
            MirType::Struct(_) | MirType::Enum(_) | MirType::Tuple(_) | MirType::Array { .. })
    }

    /// A field with no ordering stops the whole comparison. Returning "equal"
    /// instead would let `<` on the containing struct quietly skip that field
    /// and answer from the next one — a wrong sort with nothing to notice.
    fn unorderable_field(what: &str) -> CodegenError {
        CodegenError::UnsupportedFeature(format!(
            "ordering comparison on a field of type {what} — there is no order \
             defined for it, so the struct can't be ordered either"
        ))
    }

    /// Three-way compare of two aggregates behind `lhs`/`rhs`. Returns i64:
    /// negative, zero, positive. Without this, `<` on a struct compared the two
    /// stack-slot addresses, so the answer depended on allocation order.
    fn emit_aggregate_cmp(
        builder: &mut ClifFunctionBuilder,
        ctx: &CodegenCtx,
        lhs: Value,
        rhs: Value,
        ty: &MirType,
    ) -> CodegenResult<Value> {
        match ty {
            MirType::Struct(id) => Self::emit_struct_cmp(builder, ctx, lhs, rhs, id.id as usize),
            MirType::Tuple(elems) => {
                let elems = elems.clone();
                let parts: Vec<(i64, MirType)> = rask_layout::tuple_offsets(&elems, ctx.target())
                    .into_iter()
                    .zip(&elems)
                    .map(|(offset, e)| (offset as i64, e.clone()))
                    .collect();
                Self::emit_lexicographic_cmp(builder, ctx, lhs, rhs, &parts)
            }
            MirType::Array { elem, len } => {
                let stride = rask_layout::size_of(elem.as_ref(), ctx.target());
                let parts = (0..*len)
                    .map(|i| ((i * stride) as i64, (**elem).clone()))
                    .collect::<Vec<_>>();
                Self::emit_lexicographic_cmp(builder, ctx, lhs, rhs, &parts)
            }
            MirType::Enum(id) => Self::emit_enum_cmp(builder, ctx, lhs, rhs, id.id as usize),
            _ => Err(CodegenError::UnsupportedFeature(
                "ordering comparison on this aggregate type".into(),
            )),
        }
    }

    /// Compare every field of the struct at layout index `idx`, in declaration
    /// order, stopping at the first that differs (CO3).
    fn emit_struct_cmp(
        builder: &mut ClifFunctionBuilder,
        ctx: &CodegenCtx,
        lhs: Value,
        rhs: Value,
        idx: usize,
    ) -> CodegenResult<Value> {
        let parts: Vec<(i64, MirType)> = {
            let layout = ctx.struct_layouts.get(idx).ok_or_else(|| {
                CodegenError::UnsupportedFeature("struct layout missing for ordering".into())
            })?;
            // `layout.fields` is in memory order, which the layout sorts by
            // alignment; `struct_fields` follows it. The comparison has to go
            // in declaration order, or `{temp: f32, count: u64}` compared
            // `count` first and `<` disagreed with `compare` and `sort()`.
            let tys = ctx.field_types.struct_fields(idx as u32);
            layout.fields_in_declaration_order().into_iter()
                .filter_map(|(slot, f)| tys.get(slot).map(|ty| (f.offset as i64, ty.clone())))
                .collect()
        };
        Self::emit_lexicographic_cmp(builder, ctx, lhs, rhs, &parts)
    }

    /// Walk `parts` in order, stopping at the first that differs. Each entry is
    /// a byte offset from the aggregate base plus how to compare what's there.
    fn emit_lexicographic_cmp(
        builder: &mut ClifFunctionBuilder,
        ctx: &CodegenCtx,
        lhs: Value,
        rhs: Value,
        parts: &[(i64, MirType)],
    ) -> CodegenResult<Value> {
        let merge = builder.create_block();
        builder.append_block_param(merge, types::I64);

        let mut pending = Vec::new();
        for (off, ty) in parts {
            let l = builder.ins().iadd_imm(lhs, *off);
            let r = builder.ins().iadd_imm(rhs, *off);
            let c = Self::emit_field_cmp_mir(builder, ctx, l, r, ty)?;
            let next = builder.create_block();
            let is_eq = builder.ins().icmp_imm(IntCC::Equal, c, 0);
            builder.ins().brif(is_eq, next, &[], merge, &[c]);
            builder.switch_to_block(next);
            pending.push(next);
        }

        let equal = builder.ins().iconst(types::I64, 0);
        builder.ins().jump(merge, &[equal]);
        for b in pending {
            builder.seal_block(b);
        }
        builder.switch_to_block(merge);
        builder.seal_block(merge);
        Ok(builder.block_params(merge)[0])
    }

    /// Enums order by variant first, then by the shared variant's payload (CO1).
    fn emit_enum_cmp(
        builder: &mut ClifFunctionBuilder,
        ctx: &CodegenCtx,
        lhs: Value,
        rhs: Value,
        idx: usize,
    ) -> CodegenResult<Value> {
        let variants: Vec<(u64, u32, Vec<(u32, MirType)>)> = {
            let layout = ctx.enum_layouts.get(idx).ok_or_else(|| {
                CodegenError::UnsupportedFeature("enum layout missing for ordering".into())
            })?;
            layout.variants.iter().enumerate().map(|(i, v)| {
                let fields = v.fields.iter()
                    .zip(ctx.field_types.variant_fields(idx as u32, i))
                    .map(|(f, ty)| (f.offset, ty.clone()))
                    .collect::<Vec<_>>();
                (v.tag, v.payload_offset, fields)
            }).collect()
        };

        let tag_l = Self::load_enum_tag(builder, ctx, lhs, idx);
        let tag_r = Self::load_enum_tag(builder, ctx, rhs, idx);
        let tag_cmp = Self::emit_signed_three_way(builder, tag_l, tag_r);

        if variants.iter().all(|(_, _, f)| f.is_empty()) {
            return Ok(tag_cmp);
        }

        let merge = builder.create_block();
        builder.append_block_param(merge, types::I64);
        let same_tag = builder.create_block();
        let tags_eq = builder.ins().icmp_imm(IntCC::Equal, tag_cmp, 0);
        builder.ins().brif(tags_eq, same_tag, &[], merge, &[tag_cmp]);

        builder.switch_to_block(same_tag);
        builder.seal_block(same_tag);
        let mut chain_blocks = Vec::new();
        for (tag_val, poff, fields) in variants.iter().filter(|(_, _, f)| !f.is_empty()) {
            let var_block = builder.create_block();
            let next_block = builder.create_block();
            let tv = builder.ins().iconst(types::I64, *tag_val as i64);
            let is_this = builder.ins().icmp(IntCC::Equal, tag_l, tv);
            builder.ins().brif(is_this, var_block, &[], next_block, &[]);

            builder.switch_to_block(var_block);
            builder.seal_block(var_block);
            let parts = fields
                .iter()
                .map(|(foff, fty)| ((*poff + *foff) as i64, fty.clone()))
                .collect::<Vec<_>>();
            let c = Self::emit_lexicographic_cmp(builder, ctx, lhs, rhs, &parts)?;
            builder.ins().jump(merge, &[c]);

            builder.switch_to_block(next_block);
            chain_blocks.push(next_block);
        }
        // Same tag, and that variant has no payload → equal.
        let equal = builder.ins().iconst(types::I64, 0);
        builder.ins().jump(merge, &[equal]);
        for b in chain_blocks {
            builder.seal_block(b);
        }

        builder.switch_to_block(merge);
        builder.seal_block(merge);
        Ok(builder.block_params(merge)[0])
    }

    /// The float total order as an unsigned i64 key, the same key as the
    /// runtime's `rask_f64_order_key`: -0 below +0, every NaN equal and above
    /// +inf. An f32 widens first; widening keeps the order.
    fn emit_float_order_key(builder: &mut ClifFunctionBuilder, v: Value, lty: types::Type) -> Value {
        let v = if lty == types::F32 { builder.ins().fpromote(types::F64, v) } else { v };
        let bits = builder.ins().bitcast(types::I64, MemFlags::new(), v);
        let negative = builder.ins().icmp_imm(IntCC::SignedLessThan, bits, 0);
        let flipped = builder.ins().bnot(bits);
        let raised = builder.ins().bor_imm(bits, i64::MIN);
        let key = builder.ins().select(negative, flipped, raised);
        let is_nan = builder.ins().fcmp(FloatCC::Unordered, v, v);
        let nan_key = builder.ins().iconst(types::I64, 0xfff8_0000_0000_0000u64 as i64);
        builder.ins().select(is_nan, nan_key, key)
    }

    /// `(a > b) - (a < b)` as an i64.
    fn emit_signed_three_way(builder: &mut ClifFunctionBuilder, a: Value, b: Value) -> Value {
        let gt = builder.ins().icmp(IntCC::SignedGreaterThan, a, b);
        let lt = builder.ins().icmp(IntCC::SignedLessThan, a, b);
        let gt = builder.ins().uextend(types::I64, gt);
        let lt = builder.ins().uextend(types::I64, lt);
        builder.ins().isub(gt, lt)
    }

    /// Three-way compare of a value of MIR type `ty` at `lhs`/`rhs`.
    fn emit_field_cmp_mir(
        builder: &mut ClifFunctionBuilder,
        ctx: &CodegenCtx,
        lhs: Value,
        rhs: Value,
        ty: &MirType,
    ) -> CodegenResult<Value> {
        match ty {
            // `<` on a struct is its `compare` (ORD1), and `compare` on a float
            // field is the total order (ORD3), not IEEE `<`. IEEE answered
            // "neither" for a NaN field and called the structs equal, so
            // `Circle(NaN) > Circle(1.0)` was false here and true everywhere
            // else.
            MirType::F32 | MirType::F64 => {
                let lty = mir_to_cranelift_type(ty)?;
                let a = builder.ins().load(lty, MemFlags::new(), lhs, 0);
                let b = builder.ins().load(lty, MemFlags::new(), rhs, 0);
                let ka = Self::emit_float_order_key(builder, a, lty);
                let kb = Self::emit_float_order_key(builder, b, lty);
                let gt = builder.ins().icmp(IntCC::UnsignedGreaterThan, ka, kb);
                let lt = builder.ins().icmp(IntCC::UnsignedLessThan, ka, kb);
                let gt = builder.ins().uextend(types::I64, gt);
                let lt = builder.ins().uextend(types::I64, lt);
                Ok(builder.ins().isub(gt, lt))
            }
            MirType::Buffer => Self::emit_string_cmp(builder, ctx, lhs, rhs),
            t if Self::is_structural_ord_type(t) => {
                Self::emit_aggregate_cmp(builder, ctx, lhs, rhs, t)
            }
            MirType::U8 | MirType::U16 | MirType::U32 | MirType::U64 => {
                let lty = mir_to_cranelift_type(ty)?;
                let a = builder.ins().load(lty, MemFlags::new(), lhs, 0);
                let b = builder.ins().load(lty, MemFlags::new(), rhs, 0);
                // `uextend` from i64 to i64 isn't an instruction: the verifier
                // rejected every function ordering a struct with a u64 field.
                let (a, b) = if lty == types::I64 {
                    (a, b)
                } else {
                    (builder.ins().uextend(types::I64, a), builder.ins().uextend(types::I64, b))
                };
                let gt = builder.ins().icmp(IntCC::UnsignedGreaterThan, a, b);
                let lt = builder.ins().icmp(IntCC::UnsignedLessThan, a, b);
                let gt = builder.ins().uextend(types::I64, gt);
                let lt = builder.ins().uextend(types::I64, lt);
                Ok(builder.ins().isub(gt, lt))
            }
            // The 128-bit pair can't take the extend-to-i64 route the others
            // do — they widen so one comparison shape covers every width, and
            // there is nothing wider to widen into. Compare at the value's own
            // width instead; only the two booleans need to reach i64. Without
            // this arm a struct holding an i128 had no derivable `compare` at
            // all, so sorting one failed to build (#933).
            MirType::I128 | MirType::U128 => {
                let lty = mir_to_cranelift_type(ty)?;
                let a = builder.ins().load(lty, MemFlags::new(), lhs, 0);
                let b = builder.ins().load(lty, MemFlags::new(), rhs, 0);
                let (gt_cc, lt_cc) = if matches!(ty, MirType::U128) {
                    (IntCC::UnsignedGreaterThan, IntCC::UnsignedLessThan)
                } else {
                    (IntCC::SignedGreaterThan, IntCC::SignedLessThan)
                };
                let gt = builder.ins().icmp(gt_cc, a, b);
                let lt = builder.ins().icmp(lt_cc, a, b);
                let gt = builder.ins().uextend(types::I64, gt);
                let lt = builder.ins().uextend(types::I64, lt);
                Ok(builder.ins().isub(gt, lt))
            }
            MirType::Bool | MirType::I8 | MirType::I16 | MirType::I32 | MirType::I64
            | MirType::Char => {
                let lty = mir_to_cranelift_type(ty)?;
                let a = builder.ins().load(lty, MemFlags::new(), lhs, 0);
                let b = builder.ins().load(lty, MemFlags::new(), rhs, 0);
                // Only a narrower field needs widening. `sextend` from i64 to
                // i64 is not an instruction, and the Cranelift verifier rejected
                // the whole function over it — so a struct holding a tuple of
                // i64 couldn't be compiled at all, derive or no derive, and it
                // took `Metadata` and `SystemTime` down with it (#1237). The
                // declared-type arm next to this one has always guarded it.
                let (a, b) = if lty == types::I64 {
                    (a, b)
                } else {
                    (
                        builder.ins().sextend(types::I64, a),
                        builder.ins().sextend(types::I64, b),
                    )
                };
                Ok(Self::emit_signed_three_way(builder, a, b))
            }
            other => Err(Self::unorderable_field(&format!("`{:?}`", other))),
        }
    }

    /// Lexicographic string compare via the runtime. Returns i64 (-1/0/1).
    fn emit_string_cmp(
        builder: &mut ClifFunctionBuilder,
        ctx: &CodegenCtx,
        lhs: Value,
        rhs: Value,
    ) -> CodegenResult<Value> {
        let fr = ctx.func_refs.get("rask_string_compare")
            .ok_or_else(|| CodegenError::FunctionNotFound("rask_string_compare".into()))?;
        let call = builder.ins().call(*fr, &[lhs, rhs]);
        Ok(builder.inst_results(call)[0])
    }

    /// Content equality of two strings via the runtime. Returns i8 (1 = equal).
    fn emit_string_eq(
        builder: &mut ClifFunctionBuilder,
        ctx: &CodegenCtx,
        lhs: Value,
        rhs: Value,
    ) -> CodegenResult<Value> {
        let fr = ctx.func_refs.get("rask_string_eq")
            .ok_or_else(|| CodegenError::FunctionNotFound("rask_string_eq".into()))?;
        let call = builder.ins().call(*fr, &[lhs, rhs]);
        let res = builder.inst_results(call)[0];
        Ok(builder.ins().icmp_imm(IntCC::NotEqual, res, 0))
    }

    /// Byte-wise equality of `size` bytes at `lhs`/`rhs`. Returns i8 (1 = equal).
    fn emit_bytes_eq(
        builder: &mut ClifFunctionBuilder,
        lhs: Value,
        rhs: Value,
        size: u32,
    ) -> Value {
        let mut acc = builder.ins().iconst(types::I8, 1);
        let size = size as i32;
        let mut off = 0i32;
        for (chunk, ty) in [(8, types::I64), (4, types::I32), (2, types::I16), (1, types::I8)] {
            while size - off >= chunk {
                let a = builder.ins().load(ty, MemFlags::new(), lhs, off);
                let b = builder.ins().load(ty, MemFlags::new(), rhs, off);
                let e = builder.ins().icmp(IntCC::Equal, a, b);
                acc = builder.ins().band(acc, e);
                off += chunk;
            }
        }
        acc
    }

    /// A `@bits` storage unit of `n` bytes at `at` inside an aggregate,
    /// read as the scalar it is.
    fn load_bits_unit(
        builder: &mut ClifFunctionBuilder,
        base_val: Value,
        n: u32,
        at: u32,
        expected_ty: Option<Type>,
    ) -> Value {
        let ty = Self::field_scalar_type(false, n);
        let loaded = builder.ins().load(ty, MemFlags::new(), base_val, at as i32);
        match expected_ty {
            Some(exp) if exp != ty => Self::convert_value(builder, loaded, ty, exp, None),
            _ => loaded,
        }
    }

    fn field_address_and_load(
        builder: &mut ClifFunctionBuilder,
        base: &MirOperand,
        field_index: &u32,
        byte_offset: &Option<u32>,
        access: &FieldAccess,
        expected_ty: Option<Type>,
        ctx: &CodegenCtx,
    ) -> CodegenResult<Value> {
        let base_val = Self::lower_operand(builder, base, ctx)?;
        let base_ty = Self::operand_mir_type(base, ctx.locals);
        let mut load_ty = expected_ty.unwrap_or(types::I64);
        // The field's own declared type, where the layout says. Only the
        // struct arm below fills it in, and only the widening at the end reads
        // it — an unsigned field loaded narrow has to zero-extend.
        let mut from_mir: Option<MirType> = None;
        let offset = match &base_ty {
            Some(MirType::Struct(id)) => {
                if let Some(layout) = ctx.struct_layouts.get(id.id as usize) {
                    if let Some(field) = layout.fields.get(*field_index as usize) {
                        // The field's own MIR type, as lowering converted it.
                        // It, and not the checker's spelling of the field,
                        // says whether the field lives in place.
                        let field_mir = ctx.field_types.struct_fields(id.id).get(*field_index as usize);
                        // An aggregate field never comes back in a register,
                        // so `InRegister` on one names a scalar inside it, at
                        // `byte_offset`. A `@bits` write reads its storage unit
                        // this way when the bitfield sits in a nested struct:
                        // lowering flattens `m.h.kind` into one offset from
                        // `m` (#411), and the unit read mirrors that store.
                        if let (FieldAccess::InRegister(n), Some(at)) = (access, byte_offset) {
                            if field_mir.is_some_and(|t| t.passed_by_address()) {
                                return Ok(Self::load_bits_unit(builder, base_val, *n, *at, expected_ty));
                            }
                        }
                        // Aggregate field: return pointer into parent struct.
                        // Covers both >8-byte structs and ≤8-byte enums/structs
                        // that use stack-slot representation in codegen.
                        //
                        // MIR says so in `access` where it built the read from
                        // the field's type. Where it only had a size, the
                        // field's type decides: "wider than a word" is the usual
                        // sign of an aggregate, but a 128-bit integer is sixteen
                        // bytes and still a scalar Cranelift keeps in a register
                        // pair, and answering from the size alone handed back
                        // the address and `ledger.balance` printed a stack
                        // address (#933).
                        let in_place = match access {
                            FieldAccess::InPlace(_) => true,
                            FieldAccess::InRegister(_) => false,
                            FieldAccess::Word | FieldAccess::Sized(_) => {
                                field_mir.map_or(field.size > 8, |t| t.passed_by_address())
                            }
                        };
                        if in_place {
                            let addr = builder.ins().iadd_imm(base_val, field.offset as i64);
                            return Ok(addr);
                        }
                        // Scalar field: read at its own width. A field
                        // declared with a type parameter — `value: T` — says
                        // nothing about the register class, so the caller's
                        // type decides that: reading `Box<f64>`'s field as an
                        // integer printed `wrap(3.14).value` as
                        // 4614253070214988800 (#820).
                        let field_is_float = field_mir.is_some_and(|t| t.is_float())
                            || (field.is_type_param && load_ty.is_float());
                        load_ty = Self::field_scalar_type(field_is_float, field.size);
                        // Only the widening at the end reads this, and only to
                        // ask whether the field is unsigned. A bool is 0 or 1
                        // and a char a Unicode scalar, so neither ever has its
                        // top bit set — but saying so beats relying on it.
                        from_mir = field_mir.map(|t| match t {
                            MirType::Bool => MirType::U8,
                            MirType::Char => MirType::U32,
                            other => other.clone(),
                        });
                        field.offset as i32
                    } else {
                        0
                    }
                } else {
                    0
                }
            }
            Some(MirType::Enum(id)) => {
                // Prefer the exact payload offset match_lower computed for this
                // arm's variant. Guessing "first variant with enough fields"
                // picks the wrong payload shape when variants differ at the same
                // field index (e.g. Pos(Pt) vs Scalar(i32)). An aggregate payload
                // returns a pointer via the field_size > 8 check below (#347).
                let layout = ctx.enum_layouts.get(id.id as usize);
                // A payload field holds its declared width, the same as a
                // struct's (#1083), and MIR says how wide in `access`: read
                // that much. Reading at the binding's width took the bytes of
                // whatever field followed. The width can't come from the
                // layout here: without the variant, a field index or an
                // offset names a field in several of them.
                if let Some(size) = access.size().filter(|s| *s <= 8) {
                    load_ty = if load_ty.is_float() {
                        if size == 4 { types::F32 } else { types::F64 }
                    } else {
                        match size {
                            0 | 1 => types::I8,
                            2 => types::I16,
                            3 | 4 => types::I32,
                            _ => types::I64,
                        }
                    };
                }
                if let Some(off) = byte_offset {
                    *off as i32
                } else if let Some(layout) = layout {
                    let variant = layout.variants.iter()
                        .find(|v| v.fields.len() > *field_index as usize);
                    match variant {
                        Some(v) => (v.payload_offset + v.fields[*field_index as usize].offset) as i32,
                        None => layout.variants.first()
                            .map(|v| v.payload_offset as i32)
                            .unwrap_or(0),
                    }
                } else {
                    0
                }
            }
            // Tuple: each element at its own offset in the layout.
            Some(MirType::Tuple(fields)) => {
                let idx = *field_index as usize;
                let off = *rask_layout::tuple_offsets(fields, ctx.target()).get(idx).ok_or_else(|| {
                    CodegenError::UnsupportedFeature(format!(
                        "field {idx} of a {}-element tuple", fields.len()
                    ))
                })?;
                let f = &fields[idx];
                // A `@bits` unit inside an aggregate element (`t.1.kind = 2`),
                // read as the struct arm reads one inside a field.
                if let (FieldAccess::InRegister(n), Some(at)) = (access, byte_offset) {
                    if f.passed_by_address() {
                        return Ok(Self::load_bits_unit(builder, base_val, *n, *at, expected_ty));
                    }
                }
                // Aggregate element: return pointer, don't load scalar.
                // `passed_by_address` is the type's own answer and
                // already covers the struct/enum/tuple cases; the size
                // test only has to catch what it can't see. An i128 is
                // sixteen bytes and still a scalar, so it has to be
                // exempt from that test — the same exception a struct
                // field needs, and without it `(big, n).0` came back as
                // the tuple's address (#933).
                if f.passed_by_address()
                    || (rask_layout::size_of(f, ctx.target()) > 8
                        && !matches!(f, MirType::I128 | MirType::U128))
                {
                    let addr = builder.ins().iadd_imm(base_val, off as i64);
                    return Ok(addr);
                }
                off as i32
            }
            // A `T?`, `T or E` or union. MIR names the offset of every read —
            // a payload, the origin line — and its width; an aggregate payload
            // comes back as its address (`access` says `InPlace`).
            Some(w @ (MirType::Option(_) | MirType::Result { .. } | MirType::Union(_)))
                if rask_layout::wrapper_of(w, ctx.target()).is_some() =>
            {
                let offset = byte_offset.unwrap_or_else(|| rask_layout::payload_offset_of(w, ctx.target())) as i32;
                if let Some(size) = access.size().filter(|_| !access.is_address()) {
                    load_ty = Self::field_scalar_type(load_ty.is_float(), size);
                }
                // A read that names no width or offset is a payload read whose
                // site didn't say how. An aggregate is all its arms could be
                // only when no arm is a scalar.
                if matches!(access, FieldAccess::Word) && byte_offset.is_none() {
                    let all_aggregate = match w {
                        MirType::Option(inner) => inner.passed_by_address(),
                        MirType::Result { ok, err } => {
                            ok.passed_by_address() && err.passed_by_address()
                        }
                        MirType::Union(members) => members.iter().all(MirType::passed_by_address),
                        _ => false,
                    };
                    if all_aggregate {
                        return Ok(builder.ins().iadd_imm(base_val, offset as i64));
                    }
                }
                offset
            }
            // Fallback: use pre-computed byte offset from MIR when available
            _ => byte_offset.map(|o| o as i32).unwrap_or((*field_index * 8) as i32)
        };

        // A field that lives in place hands back its address, not a load.
        if access.is_address() {
            let addr = builder.ins().iadd_imm(base_val, offset as i64);
            return Ok(addr);
        }

        let flags = MemFlags::new();
        let loaded = builder.ins().load(load_ty, flags, base_val, offset);

        // Narrow from storage type to declared type when needed.
        // E.g., f32 field stored as f64 in 8-byte slot → fdemote.
        //
        // The other direction matters now that a narrow field is loaded at its
        // own width: widening an unsigned one has to zero-extend, or a `u8`
        // holding 200 comes back as -56 (#326's shape, one load down). The
        // field's own declared type is what says which, so hand it over rather
        // than letting the default sign-extend.
        let result = if let Some(exp) = expected_ty {
            let loaded_ty = builder.func.dfg.value_type(loaded);
            if loaded_ty != exp {
                Self::convert_value(builder, loaded, loaded_ty, exp, from_mir.as_ref())
            } else {
                loaded
            }
        } else {
            loaded
        };
        Ok(result)
    }

    /// Builtin/intrinsic call dispatch (print, panic, assert_*, Ptr_*, ...).
    /// Returns Ok(true) when the call was a recognized builtin, Ok(false)
    /// otherwise so the caller falls through to extern/ordinary emission.
    fn try_lower_builtin_call(
        builder: &mut ClifFunctionBuilder,
        dst: Option<&LocalId>,
        func: &rask_mir::FunctionRef,
        args: &[MirOperand],
        ctx: &CodegenCtx,
    ) -> CodegenResult<bool> {
        let Some(name) = func.native_name() else { return Ok(false) };
        // Builtin print/println/eprint/eprintln — dispatch per-arg to typed
        // runtime functions. The stderr pair differs only in symbol prefix.
        if matches!(name, "print" | "println" | "eprint" | "eprintln") {
            let to_stderr = name.starts_with('e');
            let sep_fn = if to_stderr { "rask_eprint_string" } else { "rask_print_string" };
            // One call emits several writes — a separator per extra argument,
            // one per argument, and the newline. Bracket the lot so two threads
            // can't splice mid-line ("line 0 from thread 2line 194 from
            // thread 1"). The runtime's lock is recursive, so the individual
            // writes inside just re-take it.
            let lock_fn = if to_stderr { "rask_eprint_lock" } else { "rask_print_lock" };
            let unlock_fn = if to_stderr { "rask_eprint_unlock" } else { "rask_print_unlock" };
            if let Some(fr) = ctx.func_refs.get(lock_fn) {
                builder.ins().call(*fr, &[]);
            }
            for (i, a) in args.iter().enumerate() {
                if i > 0 {
                    let sp = Self::lower_operand_typed(
                        builder, &MirOperand::Constant(MirConst::String(" ".to_string())),
                        Some(types::I64), ctx,
                    )?;
                    let print_str = ctx.func_refs.get(sep_fn)
                        .ok_or_else(|| CodegenError::FunctionNotFound(sep_fn.into()))?;
                    builder.ins().call(*print_str, &[sp]);
                }
                let base_fn = Self::runtime_print_for_operand(a, ctx.locals);
                let owned_fn;
                let runtime_fn: &str = if to_stderr {
                    owned_fn = base_fn.replacen("rask_print_", "rask_eprint_", 1);
                    &owned_fn
                } else {
                    base_fn
                };
                let fr = ctx.func_refs.get(runtime_fn)
                    .ok_or_else(|| CodegenError::FunctionNotFound(runtime_fn.into()))?;
                // Get the expected param type from the runtime function's signature
                let ext_func = &builder.func.dfg.ext_funcs[*fr];
                let sig = &builder.func.dfg.signatures[ext_func.signature];
                let expected_ty = sig.params.first().map(|p| p.value_type);
                let mut val = Self::lower_operand_typed(builder, a, expected_ty, ctx)?;
                if let Some(expected) = expected_ty {
                    let actual = builder.func.dfg.value_type(val);
                    if actual != expected {
                        val = Self::convert_value(builder, val, actual, expected, None);
                    }
                }
                builder.ins().call(*fr, &[val]);
            }
            if name == "println" || name == "eprintln" {
                let nl_fn = if to_stderr { "rask_eprint_newline" } else { "rask_print_newline" };
                let nl = ctx.func_refs.get(nl_fn)
                    .ok_or_else(|| CodegenError::FunctionNotFound(nl_fn.into()))?;
                builder.ins().call(*nl, &[]);
            }
            if let Some(fr) = ctx.func_refs.get(unlock_fn) {
                builder.ins().call(*fr, &[]);
            }
            // print/println return void — define dest as zero if needed
            if let Some(dst_id) = dst {
                if let Some(var) = ctx.var_map.get(dst_id) {
                    let zero = builder.ins().iconst(types::I64, 0);
                    builder.def_var(*var, zero);
                }
            }
        } else if name == "ptr_check" {
            // mem.unsafe: a debug build checks every raw-pointer access for
            // null; `@checked_unsafe` asks for it in release too.
            let flag = |i: usize| matches!(args.get(i), Some(MirOperand::Constant(MirConst::Bool(true))));
            if ctx.debug_checks || flag(1) {
                let ptr = Self::lower_operand_typed(builder, &args[0], Some(types::I64), ctx)?;
                let is_null = builder.ins().icmp_imm(IntCC::Equal, ptr, 0);
                let msg = if flag(2) { PTR_NULL_WRITE } else { PTR_NULL_READ };
                Self::guard_overflow(builder, ctx, is_null, msg);
                // PT7: `ptr_check(p, always, write, access, kind, root, bytes)`
                // when lowering knows the block: 1 a `Vec`, 2 a `string`, 3 an
                // array of `bytes` at `root`.
                if args.len() == 7 {
                    let int = |i: usize| match args.get(i) {
                        Some(MirOperand::Constant(MirConst::Int(n))) => *n,
                        _ => 0,
                    };
                    let access = builder.ins().iconst(types::I64, int(3).max(1));
                    let root = Self::lower_operand_typed(builder, &args[5], Some(types::I64), ctx)?;
                    let inside = match int(4) {
                        1 => {
                            let f = ctx.func_refs.get("ptr_in_vec")
                                .ok_or_else(|| CodegenError::FunctionNotFound("ptr_in_vec".into()))?;
                            let call = builder.ins().call(*f, &[ptr, root, access]);
                            builder.inst_results(call)[0]
                        }
                        2 => {
                            let f = ctx.func_refs.get("ptr_in_str")
                                .ok_or_else(|| CodegenError::FunctionNotFound("ptr_in_str".into()))?;
                            let write = builder.ins().iconst(types::I64, flag(2) as i64);
                            let call = builder.ins().call(*f, &[ptr, root, access, write]);
                            builder.inst_results(call)[0]
                        }
                        _ => {
                            let off = builder.ins().isub(ptr, root);
                            let end = builder.ins().iadd(off, access);
                            let lo = builder.ins().icmp_imm(IntCC::SignedGreaterThanOrEqual, off, 0);
                            let hi = builder.ins().icmp_imm(IntCC::SignedLessThanOrEqual, end, int(6));
                            let ok = builder.ins().band(lo, hi);
                            builder.ins().uextend(types::I64, ok)
                        }
                    };
                    let outside = builder.ins().icmp_imm(IntCC::Equal, inside, 0);
                    let msg = if flag(2) { PTR_OOB_WRITE } else { PTR_OOB_READ };
                    Self::guard_overflow(builder, ctx, outside, msg);
                }
            }
            return Ok(true);
        } else if name == "panic" || name == "todo" || name == "unreachable" {
            // User-level diverging builtin: emit rask_panic_at with the
            // message string and trap. todo/unreachable map to fixed
            // messages when called without args.
            let msg_ptr = if let Some(arg) = args.first() {
                Self::lower_operand_as_cstr(builder, arg, ctx)?
            } else {
                let label = match name {
                    "todo" => rask_mir::TODO_PANIC,
                    "unreachable" => rask_mir::UNREACHABLE_PANIC,
                    _ => "panic",
                };
                ctx.string_globals.get(label)
                    .map(|gv| builder.ins().global_value(types::I64, *gv))
                    .unwrap_or_else(|| builder.ins().iconst(types::I64, 0))
            };
            if let Some(panic_ref) = ctx.func_refs.get("panic_at") {
                let file_ptr = ctx.source_file.and_then(|f| ctx.string_globals.get(f))
                    .map(|gv| builder.ins().global_value(types::I64, *gv))
                    .unwrap_or_else(|| builder.ins().iconst(types::I64, 0));
                let line_val = builder.ins().iconst(types::I32, ctx.current_line as i64);
                let col_val = builder.ins().iconst(types::I32, ctx.current_col as i64);
                builder.ins().call(*panic_ref, &[file_ptr, line_val, col_val, msg_ptr]);
            }
            builder.ins().trap(cranelift_codegen::ir::TrapCode::unwrap_user(1));
            // After a trap, codegen needs to enter an unreachable block
            // so subsequent Cranelift instructions are still well-formed.
            let unreach_block = builder.create_block();
            builder.switch_to_block(unreach_block);
            builder.seal_block(unreach_block);
            return Ok(true);
        } else if name == "assert_fail" {
            // MIR already handled branching; this is the fail path.
            // If a message arg is provided, pass it as raw C string pointer.
            if !args.is_empty() {
                let msg_val = Self::lower_operand_as_cstr(builder, &args[0], ctx)?;
                if let Some(file_str) = ctx.source_file {
                    if let (Some(func_ref), Some(gv)) = (
                        ctx.func_refs.get("assert_fail_msg_at"),
                        ctx.string_globals.get(file_str),
                    ) {
                        let file_ptr = builder.ins().global_value(types::I64, *gv);
                        let line_val = builder.ins().iconst(types::I32, ctx.current_line as i64);
                        let col_val = builder.ins().iconst(types::I32, ctx.current_col as i64);
                        builder.ins().call(*func_ref, &[msg_val, file_ptr, line_val, col_val]);
                    } else {
                        let assert_fn = ctx.func_refs.get("assert_fail")
                            .ok_or_else(|| CodegenError::FunctionNotFound("assert_fail".into()))?;
                        builder.ins().call(*assert_fn, &[]);
                    }
                } else {
                    let assert_fn = ctx.func_refs.get("assert_fail")
                        .ok_or_else(|| CodegenError::FunctionNotFound("assert_fail".into()))?;
                    builder.ins().call(*assert_fn, &[]);
                }
            } else if let Some(file_str) = ctx.source_file {
                if let (Some(func_ref), Some(gv)) = (
                    ctx.func_refs.get("assert_fail_at"),
                    ctx.string_globals.get(file_str),
                ) {
                    let file_ptr = builder.ins().global_value(types::I64, *gv);
                    let line_val = builder.ins().iconst(types::I32, ctx.current_line as i64);
                    let col_val = builder.ins().iconst(types::I32, ctx.current_col as i64);
                    builder.ins().call(*func_ref, &[file_ptr, line_val, col_val]);
                } else {
                    let assert_fn = ctx.func_refs.get("assert_fail")
                        .ok_or_else(|| CodegenError::FunctionNotFound("assert_fail".into()))?;
                    builder.ins().call(*assert_fn, &[]);
                }
            } else {
                let assert_fn = ctx.func_refs.get("assert_fail")
                    .ok_or_else(|| CodegenError::FunctionNotFound("assert_fail".into()))?;
                builder.ins().call(*assert_fn, &[]);
            }
        } else if matches!(name,
            "assert_fail_cmp_i64" | "assert_fail_cmp_char" | "assert_fail_cmp_bool"
            | "assert_fail_cmp_i128" | "assert_fail_cmp_u128"
            | "check_fail_cmp_i64" | "check_fail_cmp_char" | "check_fail_cmp_bool"
            | "check_fail_cmp_i128" | "check_fail_cmp_u128") {
            // Comparison assert/check failure with scalar values: args = [left, right, op_str].
            // The two prefixes share this lowering — same operands, same
            // signature; only the runtime symbol differs, and that comes from
            // `name`. `check` records instead of unwinding.
            // Same shape for all of them; the char helper formats the codepoints
            // as characters, and the 128-bit pair takes its operands at their
            // own width so the reported numbers are the real ones.
            if args.len() >= 3 {
                let func_ref = ctx.func_refs.get(name)
                    .ok_or_else(|| CodegenError::FunctionNotFound(name.to_string()))?;
                // The operands go over at the width the helper was declared
                // with in `module.rs`.
                let arg_ty = Self::declared_param_type(builder, *func_ref, 0);
                let left_val = Self::lower_operand_typed(builder, &args[0], Some(arg_ty), ctx)?;
                let right_val = Self::lower_operand_typed(builder, &args[1], Some(arg_ty), ctx)?;
                let op_val = Self::lower_operand_as_cstr(builder, &args[2], ctx)?;
                let [file_ptr, line_val, col_val] = Self::location_args(builder, ctx);
                builder.ins().call(*func_ref, &[left_val, right_val, op_val, file_ptr, line_val, col_val]);
            }
        } else if matches!(name,
            "assert_fail_cmp_str" | "check_fail_cmp_str"
            | "assert_fail_cmp_debug" | "check_fail_cmp_debug") {
            // Comparison assert/check failure with string values: args = [left, right, op_str].
            // The two sides go over as Rask strings; only the operator is a C one.
            // `_debug` is the same call with each side already rendered to text
            // by lowering, for operands that aren't scalars.
            if args.len() >= 3 {
                let left_val = Self::lower_operand(builder, &args[0], ctx)?;
                let right_val = Self::lower_operand(builder, &args[1], ctx)?;
                let op_val = Self::lower_operand_as_cstr(builder, &args[2], ctx)?;
                let func_ref = ctx.func_refs.get(name)
                    .ok_or_else(|| CodegenError::FunctionNotFound(name.to_string()))?;
                let [file_ptr, line_val, col_val] = Self::location_args(builder, ctx);
                builder.ins().call(*func_ref, &[left_val, right_val, op_val, file_ptr, line_val, col_val]);
            }
        } else if matches!(name,
            "assert_fail_cmp_f64" | "assert_fail_cmp_f32"
            | "check_fail_cmp_f64" | "check_fail_cmp_f32") {
            // Comparison assert/check failure with float values: args = [left, right, op_str].
            // The operands stay at their own width — an f32 formatted as a
            // double round-trips against the wrong width and prints its exact
            // binary expansion rather than the digits `println` shows.
            if args.len() >= 3 {
                let func_ref = ctx.func_refs.get(name)
                    .ok_or_else(|| CodegenError::FunctionNotFound(name.to_string()))?;
                // The operands go over at the width the helper was declared
                // with in `module.rs`.
                let arg_ty = Self::declared_param_type(builder, *func_ref, 0);
                let left_val = Self::lower_operand_typed(builder, &args[0], Some(arg_ty), ctx)?;
                let right_val = Self::lower_operand_typed(builder, &args[1], Some(arg_ty), ctx)?;
                let op_val = Self::lower_operand_as_cstr(builder, &args[2], ctx)?;
                let [file_ptr, line_val, col_val] = Self::location_args(builder, ctx);
                builder.ins().call(*func_ref, &[left_val, right_val, op_val, file_ptr, line_val, col_val]);
            }
        } else if name == "check_fail" {
            // check failed — record failure, don't unwind.
            //
            // With a message, through `_msg_at` so the recorded text carries
            // `file:line:` — the same shape `assert cond, "msg"` produces.
            // Without one it goes in bare, because the comparison reporters
            // have already built the whole "check failed: a == b (…)" line.
            if !args.is_empty() {
                let msg = Self::lower_operand_as_cstr(builder, &args[0], ctx)?;
                if let (Some(file_str), Some(func_ref)) =
                    (ctx.source_file, ctx.func_refs.get("rask_check_fail_msg_at"))
                {
                    if let Some(gv) = ctx.string_globals.get(file_str) {
                        let file_ptr = builder.ins().global_value(types::I64, *gv);
                        let line_val = builder.ins().iconst(types::I32, ctx.current_line as i64);
                        let col_val = builder.ins().iconst(types::I32, ctx.current_col as i64);
                        builder.ins().call(*func_ref, &[msg, file_ptr, line_val, col_val]);
                        return Ok(true);
                    }
                }
                let func_ref = ctx.func_refs.get("rask_check_fail")
                    .ok_or_else(|| CodegenError::FunctionNotFound("rask_check_fail".into()))?;
                builder.ins().call(*func_ref, &[msg]);
            } else {
                let msg = if let Some(gv) = ctx.string_globals.get("check failed") {
                    builder.ins().global_value(types::I64, *gv)
                } else {
                    builder.ins().iconst(types::I64, 0)
                };
                let func_ref = ctx.func_refs.get("rask_check_fail")
                    .ok_or_else(|| CodegenError::FunctionNotFound("rask_check_fail".into()))?;
                builder.ins().call(*func_ref, &[msg]);
            }
        } else if name == "rask_test_skip" {
            // skip("reason") — pass reason as C string, calls rask_test_skip
            let reason = if !args.is_empty() {
                Self::lower_operand_as_cstr(builder, &args[0], ctx)?
            } else {
                builder.ins().iconst(types::I64, 0)
            };
            let func_ref = ctx.func_refs.get("rask_test_skip")
                .ok_or_else(|| CodegenError::FunctionNotFound("rask_test_skip".into()))?;
            builder.ins().call(*func_ref, &[reason]);
        } else if name == "rask_test_expect_fail" {
            // expect_fail() — set thread-local flag
            let func_ref = ctx.func_refs.get("rask_test_expect_fail")
                .ok_or_else(|| CodegenError::FunctionNotFound("rask_test_expect_fail".into()))?;
            builder.ins().call(*func_ref, &[]);
            if let Some(dst_id) = dst {
                if let Some(var) = ctx.var_map.get(dst_id) {
                    let zero = builder.ins().iconst(types::I64, 0);
                    builder.def_var(*var, zero);
                }
            }
        } else if name == "panic_str" {
            // A message the program built at run time, so it arrives as a Rask
            // string rather than a C literal — `panic` takes the latter, which
            // is why a `try` reporting an error's `message()` printed the
            // pointer's bytes until this existed (std.testing/T20).
            let msg = match args.first() {
                Some(op) => Self::lower_operand(builder, op, ctx)?,
                None => return Err(CodegenError::UnsupportedFeature(
                    "panic_str with no message operand".into(),
                )),
            };
            let located = ctx.source_file.and_then(|file_str| {
                let f = ctx.func_refs.get("panic_str_at")?;
                let gv = ctx.string_globals.get(file_str)?;
                Some((*f, *gv))
            });
            if let Some((func_ref, gv)) = located {
                let file_ptr = builder.ins().global_value(types::I64, gv);
                let line_val = builder.ins().iconst(types::I32, ctx.current_line as i64);
                let col_val = builder.ins().iconst(types::I32, ctx.current_col as i64);
                builder.ins().call(func_ref, &[file_ptr, line_val, col_val, msg]);
            } else {
                let plain = ctx.func_refs.get("panic_str")
                    .ok_or_else(|| CodegenError::FunctionNotFound("panic_str".into()))?;
                builder.ins().call(*plain, &[msg]);
            }
        } else if name == "panic_forced_error" {
            // `r!` on the error branch, with the error's `message()` already
            // rendered into the one argument (#1009). Same shape as
            // `panic_unwrap` below, including the `_at` variant that carries
            // the source location — without it the panic still says what went
            // wrong and stops saying where.
            let msg = match args.first() {
                Some(op) => Self::lower_operand(builder, op, ctx)?,
                None => return Err(CodegenError::UnsupportedFeature(
                    "panic_forced_error with no message operand".into(),
                )),
            };
            let located = ctx.source_file.and_then(|file_str| {
                let f = ctx.func_refs.get("panic_forced_error_at")?;
                let gv = ctx.string_globals.get(file_str)?;
                Some((*f, *gv))
            });
            if let Some((func_ref, gv)) = located {
                let file_ptr = builder.ins().global_value(types::I64, gv);
                let line_val = builder.ins().iconst(types::I32, ctx.current_line as i64);
                let col_val = builder.ins().iconst(types::I32, ctx.current_col as i64);
                builder.ins().call(func_ref, &[file_ptr, line_val, col_val, msg]);
            } else {
                let plain = ctx.func_refs.get("panic_forced_error").ok_or_else(|| {
                    CodegenError::FunctionNotFound("panic_forced_error".into())
                })?;
                builder.ins().call(*plain, &[msg]);
            }
        } else if name == "panic_unwrap" {
            // MIR already handled branching; this is the panic path. The single
            // argument says which mistake it was — an absent optional or a
            // thrown-away error — since only the `!`'s operand type knows.
            let was_error = match args.first() {
                Some(op) => Self::lower_operand_typed(builder, op, Some(types::I32), ctx)?,
                None => builder.ins().iconst(types::I32, 0),
            };
            if let Some(file_str) = ctx.source_file {
                if let (Some(func_ref), Some(gv)) = (
                    ctx.func_refs.get("panic_unwrap_at"),
                    ctx.string_globals.get(file_str),
                ) {
                    let file_ptr = builder.ins().global_value(types::I64, *gv);
                    let line_val = builder.ins().iconst(types::I32, ctx.current_line as i64);
                    let col_val = builder.ins().iconst(types::I32, ctx.current_col as i64);
                    builder.ins().call(*func_ref, &[file_ptr, line_val, col_val, was_error]);
                } else {
                    let unwrap_fn = ctx.func_refs.get("panic_unwrap")
                        .ok_or_else(|| CodegenError::FunctionNotFound("panic_unwrap".into()))?;
                    builder.ins().call(*unwrap_fn, &[was_error]);
                }
            } else {
                let unwrap_fn = ctx.func_refs.get("panic_unwrap")
                    .ok_or_else(|| CodegenError::FunctionNotFound("panic_unwrap".into()))?;
                builder.ins().call(*unwrap_fn, &[was_error]);
            }
        } else if name == "Ptr_add" || name == "Ptr_sub" || name == "Ptr_offset" {
            // Pointer arithmetic: ptr.add(n) → ptr + n*elem_size
            // Element size is passed as the third arg by MIR lowering.
            let ptr_val = Self::lower_operand(builder, &args[0], ctx)?;
            let n_val = Self::lower_operand_typed(builder, &args[1], Some(types::I64), ctx)?;
            let elem_size = if args.len() > 2 {
                Self::lower_operand_typed(builder, &args[2], Some(types::I64), ctx)?
            } else {
                builder.ins().iconst(types::I64, 8)
            };
            let byte_offset = builder.ins().imul(n_val, elem_size);
            let result = if name == "Ptr_sub" {
                builder.ins().isub(ptr_val, byte_offset)
            } else {
                builder.ins().iadd(ptr_val, byte_offset)
            };
            if let Some(dst_id) = dst {
                if let Some(var) = ctx.var_map.get(dst_id) {
                    builder.def_var(*var, result);
                }
            }
        } else if name == "Ptr_cast" {
            // ptr.cast<U>() → identity (pointer is always i64)
            let ptr_val = Self::lower_operand(builder, &args[0], ctx)?;
            if let Some(dst_id) = dst {
                if let Some(var) = ctx.var_map.get(dst_id) {
                    builder.def_var(*var, ptr_val);
                }
            }
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    /// Extern "C" call — declared signature drives arg types; handles the
    /// string out-param ABI.
    fn lower_extern_call(
        builder: &mut ClifFunctionBuilder,
        dst: Option<&LocalId>,
        func: &rask_mir::FunctionRef,
        args: &[MirOperand],
        ctx: &CodegenCtx,
    ) -> CodegenResult<()> {
        // Extern "C" call — use declared signature directly, no stdlib adaptation
        // EXCEPT for string-out-param functions where the C ABI uses an out-param
        // that the Rask source doesn't expose.
        // A declared extern, else a runtime symbol MIR calls the C way.
        let name = func.callee.symbol().unwrap_or_default();
        let func_ref = ctx.func_refs.externs.get(name)
            .or_else(|| ctx.func_refs.get(name))
            .ok_or_else(|| CodegenError::FunctionNotFound(name.to_string()))?;

        // Read declared signature to get expected param types
        let ext_func = &builder.func.dfg.ext_funcs[*func_ref];
        let sig = &builder.func.dfg.signatures[ext_func.signature];
        let param_types: Vec<Type> = sig.params.iter().map(|p| p.value_type).collect();

        // A string out-param function is declared with one more parameter than
        // it's called with, and the extra one goes in *front*. Matching arg `i`
        // against param `i` therefore reads every argument's type one slot too
        // early. That was invisible while every such signature was all-`i64`;
        // `i128_to_string(out: ptr, val: i128)` made it visible by truncating
        // the value to the out pointer's width (#762).
        let injects_out_param = param_types.len() == args.len() + 1
            && Self::call_abi(func, ctx).is_some_and(|(a, _)| a == ArgAdapt::StringOutParam);
        // A struct passed by value doesn't reach C as a pointer: it goes in
        // registers, a copy on the stack, or the address of a copy, as
        // `rask_mir::c_call` decided for the target. The declared signature
        // can't say which, so the plan is looked up by name (#948). A struct
        // coming back is planned the same way.
        let call_plan = ctx.c_abi_plans.get(name);
        let abi_plan = call_plan.map(|p| &p.args);
        let ret_plan = call_plan.map(|p| &p.ret);
        if let Some(rask_mir::c_call::CRet::Unsupported) = ret_plan {
            return Err(CodegenError::UnsupportedFeature(format!(
                "`{}` returns a C struct by value, and how one comes back isn't \
                 worked out for this target yet",
                name,
            )));
        }
        // Where the struct the call returns ends up: the destination's own
        // slot, or scratch when the result is dropped.
        let ret_ty = dst
            .and_then(|d| ctx.locals.iter().find(|l| l.id == *d))
            .map(|l| l.ty.clone());
        let ret_addr = match (ret_plan, &ret_ty) {
            (Some(rask_mir::c_call::CRet::Indirect | rask_mir::c_call::CRet::Registers(_)), Some(ty)) => {
                Some(Self::call_dst_ptr(builder, dst, ty, ctx))
            }
            _ => None,
        };
        let indirect = matches!(ret_plan, Some(rask_mir::c_call::CRet::Indirect));
        let param_offset = usize::from(injects_out_param) + usize::from(indirect);

        // Where each argument's parameters start in the declared signature:
        // C may read them in another order than the source lists them, with
        // pads between (`rask_mir::c_call::arrange`).
        let identity: Vec<rask_mir::c_call::Slot> = (0..args.len()).map(rask_mir::c_call::Slot::Arg).collect();
        let slots = call_plan.map_or(&identity[..], |p| &p.slots[..]);
        let params_of = |i: usize| match abi_plan.and_then(|p| p.get(i)) {
            Some(rask_mir::c_call::CArg::Registers(pieces)) => pieces.len(),
            _ => 1,
        };
        let mut first_param = vec![0; args.len()];
        let mut at = param_offset;
        for s in slots {
            match s {
                rask_mir::c_call::Slot::Arg(i) => {
                    first_param[*i] = at;
                    at += params_of(*i);
                }
                rask_mir::c_call::Slot::Pad | rask_mir::c_call::Slot::FloatPad => at += 1,
            }
        }

        let mut lowered: Vec<Vec<Value>> = Vec::with_capacity(args.len());
        for (i, a) in args.iter().enumerate() {
            match abi_plan.and_then(|p| p.get(i)) {
                Some(rask_mir::c_call::CArg::Registers(pieces)) => {
                    let addr = Self::lower_operand_typed(builder, a, Some(types::I64), ctx)?;
                    lowered.push(
                        pieces
                            .iter()
                            .map(|p| {
                                let ty = crate::module::piece_type(p.kind);
                                builder.ins().load(ty, MemFlags::new(), addr, p.offset as i32)
                            })
                            .collect(),
                    );
                    continue;
                }
                Some(rask_mir::c_call::CArg::ByAddress(size)) => {
                    // The callee may write to its parameter, so it gets a copy.
                    let src = Self::lower_operand_typed(builder, a, Some(types::I64), ctx)?;
                    let copy = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                        StackSlotKind::ExplicitSlot, *size, 3,
                    )));
                    Self::copy_aggregate(builder, src, copy, *size);
                    lowered.push(vec![copy.addr(builder, 0)]);
                    continue;
                }
                Some(rask_mir::c_call::CArg::Int128ByAddress) => {
                    let val = Self::lower_operand_typed(builder, a, Some(types::I128), ctx)?;
                    let actual = builder.func.dfg.value_type(val);
                    let val = if actual != types::I128 {
                        Self::convert_value(builder, val, actual, types::I128, None)
                    } else {
                        val
                    };
                    let copy = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                        StackSlotKind::ExplicitSlot, 16, 4,
                    )));
                    let addr = copy.addr(builder, 0);
                    builder.ins().store(MemFlags::trusted(), val, addr, 0);
                    lowered.push(vec![addr]);
                    continue;
                }
                Some(rask_mir::c_call::CArg::Unsupported) => {
                    return Err(CodegenError::UnsupportedFeature(format!(
                        "`{}` takes a C struct by value, and how one is passed isn't \
                         worked out for this target yet",
                        name,
                    )));
                }
                Some(rask_mir::c_call::CArg::StackCopy(_)) => {
                    // Cranelift copies it onto the stack from this address.
                    lowered.push(vec![Self::lower_operand_typed(builder, a, Some(types::I64), ctx)?]);
                    continue;
                }
                _ => {}
            }
            let expected = param_types.get(first_param[i]).copied();
            let val = Self::lower_operand_typed(builder, a, expected, ctx)?;
            let actual = builder.func.dfg.value_type(val);
            let val = match expected {
                Some(exp) if actual != exp => Self::convert_value(builder, val, actual, exp, None),
                _ => val,
            };
            lowered.push(vec![val]);
        }
        let mut arg_vals = Vec::with_capacity(at);
        for s in slots {
            match s {
                rask_mir::c_call::Slot::Arg(i) => arg_vals.extend_from_slice(&lowered[*i]),
                rask_mir::c_call::Slot::Pad => arg_vals.push(builder.ins().iconst(types::I64, 0)),
                rask_mir::c_call::Slot::FloatPad => arg_vals.push(builder.ins().f64const(0.0)),
            }
        }

        // Inject string out-param for extern C functions that use the
        // out-param ABI (declared with N+1 params, called with N args)
        let out_param_slot = if injects_out_param {
            let ss = dst
                .and_then(|id| ctx.stack_slot_map.get(id))
                .map(|(ss, _)| *ss)
                .unwrap_or_else(|| LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot, 16, 0,
                ))));
            let addr = ss.addr(builder, 0);
            arg_vals.insert(0, addr);
            Some(ss)
        } else {
            None
        };

        if indirect {
            // The memory C writes the struct into, as the hidden first
            // argument. A dropped result still needs somewhere to land.
            let addr = match ret_addr {
                Some(a) => a,
                None => {
                    let size = ret_ty.as_ref().map_or(0, |t| rask_layout::size_of(t, ctx.target())).max(64);
                    LocalSlot::new(builder, size, 16).addr(builder, 0)
                }
            };
            arg_vals.insert(0, addr);
        }

        let call_inst = builder.ins().call(*func_ref, &arg_vals);

        if let (Some(rask_mir::c_call::CRet::Int128InVector), Some(var)) =
            (ret_plan, dst.and_then(|d| ctx.var_map.get(d)))
        {
            let v = builder.inst_results(call_inst)[0];
            let lo = builder.ins().extractlane(v, 0);
            let hi = builder.ins().extractlane(v, 1);
            let val = builder.ins().iconcat(lo, hi);
            builder.def_var(*var, val);
            return Ok(());
        }
        if let (Some(rask_mir::c_call::CRet::Registers(pieces)), Some(addr), Some(ty)) =
            (ret_plan, ret_addr, ret_ty.as_ref())
        {
            let results: Vec<Value> = builder.inst_results(call_inst).to_vec();
            Self::store_returned_pieces(builder, &results, pieces, addr, rask_layout::size_of(ty, ctx.target()));
        }
        if ret_addr.is_some() {
            // The struct is in the destination's slot now; the local is its
            // address, as every aggregate's is.
            if let Some(var) = dst.and_then(|d| ctx.var_map.get(d)) {
                builder.def_var(*var, ret_addr.expect("checked"));
            }
            return Ok(());
        }

        if let Some(ss) = out_param_slot {
            // String out-param: result is in the stack slot, define dst var as pointer
            if let Some(dst_id) = dst {
                if let Some(var) = ctx.var_map.get(dst_id) {
                    let addr = ss.addr(builder, 0);
                    builder.def_var(*var, addr);
                }
            }
        } else if let Some(dst_id) = dst {
            let dst_local = ctx.locals.iter().find(|l| l.id == *dst_id);
            let is_void = matches!(dst_local.map(|l| &l.ty), Some(MirType::Void));
            if !is_void {
                let var = ctx.var_map.get(dst_id)
                    .ok_or_else(|| CodegenError::UnsupportedFeature(
                        "Call destination variable not found".to_string()
                    ))?;
                let results = builder.inst_results(call_inst);
                let result = match results.first() {
                    Some(r) => *r,
                    None => builder.ins().iconst(types::I64, 0),
                };
                let wrapper = dst_local
                    .map(|l| &l.ty)
                    .filter(|t| matches!(t, MirType::Option(_) | MirType::Result { .. }));
                match (ctx.stack_slot_map.get(dst_id), wrapper) {
                    // The callee answered the payload; the wrap is built here,
                    // and the payload is converted to its own type on the way in.
                    (Some((ss, _)), Some(wrapper @ MirType::Option(_))) => {
                        Self::build_some(builder, *ss, wrapper, result, ctx.target());
                    }
                    (Some((ss, _)), Some(wrapper)) => {
                        Self::build_ok(builder, *ss, wrapper, result, ctx.target());
                    }
                    _ => {
                        let val = match dst_local {
                            Some(local) => {
                                let dst_ty = mir_to_cranelift_type(&local.ty)?;
                                let val_ty = builder.func.dfg.value_type(result);
                                if val_ty != dst_ty {
                                    Self::convert_value(builder, result, val_ty, dst_ty, None)
                                } else {
                                    result
                                }
                            }
                            None => result,
                        };
                        builder.def_var(*var, val);
                    }
                }
            }
        }
        Ok(())
    }

    /// Ordinary Rask call — lowers args, applies stdlib arg/return adaptation.
    /// The address of element `index` of the vector `vec`.
    fn vec_elem_addr(builder: &mut ClifFunctionBuilder, vec: Value, index: Value) -> Value {
        use rask_mono::runtime_abi::{RASK_VEC_DATA_OFFSET, RASK_VEC_ELEM_SIZE_OFFSET};
        let flags = MemFlags::trusted();
        let data = builder.ins().load(types::I64, flags, vec, RASK_VEC_DATA_OFFSET as i32);
        let elem_size = builder.ins().load(types::I64, flags, vec, RASK_VEC_ELEM_SIZE_OFFSET as i32);
        let offset = builder.ins().imul(index, elem_size);
        builder.ins().iadd(data, offset)
    }

    fn lower_ordinary_call(
        builder: &mut ClifFunctionBuilder,
        dst: Option<&LocalId>,
        func: &rask_mir::FunctionRef,
        args: &[MirOperand],
        ctx: &CodegenCtx,
    ) -> CodegenResult<()> {
        let func_ref = ctx.func_refs.callee(&func.callee)
            .ok_or_else(|| CodegenError::FunctionNotFound(func.callee.to_string()))?;
        let func_ref = &func_ref;
        let native = func.native_name();
        let program_fn = func.func_id().and_then(|id| ctx.program_fns.get(&id));

        // Lower MIR args to Cranelift values
        let mut arg_vals = Vec::with_capacity(args.len());
        for (arg_idx, a) in args.iter().enumerate() {
            // rask_string_append_cstr: second arg is raw char*, skip RaskString wrapping
            // Everything reaches a runtime call as a word unless it's 128-bit,
            // which is the one scalar width that doesn't fit one. Forcing that
            // to `i64` here truncated the value before the signature loop below
            // ever saw it (#762).
            let want = if Self::operand_is_wide(a, ctx.locals) {
                types::I128
            } else {
                types::I64
            };
            let val = if native == Some("rask_string_append_cstr") && arg_idx == 1 {
                Self::lower_string_const_as_cstr(builder, a, ctx)?
            } else {
                Self::lower_operand_typed(builder, a, Some(want), ctx)?
            };
            let actual = builder.func.dfg.value_type(val);
            let converted = if actual != want && actual.is_int() {
                Self::convert_value(builder, val, actual, want, None)
            } else {
                val
            };
            arg_vals.push(converted);
        }

        if let Some(callee) = program_fn {
            Self::spill_scalars_for_aggregate_params(builder, callee, &mut arg_vals, args, ctx);
        }

        // Adapt args for typed runtime API
        let adapt = Self::adapt_stdlib_call(builder, func, &mut arg_vals, args, dst, ctx);

        // Re-read signature after adaptation (arg count may have changed)
        let ext_func = &builder.func.dfg.ext_funcs[*func_ref];
        let sig = &builder.func.dfg.signatures[ext_func.signature];
        let param_types: Vec<Type> = sig.params.iter().map(|p| p.value_type).collect();
        // #1109: the callee's own signature says whether it writes its answer
        // through a pointer we supply. Asking it rather than re-deriving the
        // size rule here is what keeps the two sides from ever disagreeing.
        let wants_dst = sig
            .params
            .first()
            .is_some_and(|p| p.purpose == cranelift_codegen::ir::ArgumentPurpose::StructReturn);
        let dst_ptr = if wants_dst {
            let ret_ty = program_fn.map_or(MirType::Void, |f| f.ret.clone());
            let addr = Self::call_dst_ptr(builder, dst, &ret_ty, ctx);
            arg_vals.insert(0, addr);
            Some(addr)
        } else {
            None
        };

        // Convert arg types to match the declared signature
        for (i, val) in arg_vals.iter_mut().enumerate() {
            if let Some(&expected) = param_types.get(i) {
                let actual = builder.func.dfg.value_type(*val);
                if actual != expected {
                    *val = Self::convert_value(builder, *val, actual, expected, None);
                }
            }
        }

        // A runtime entry that can panic reports the line stored before it.
        // Inside a stdlib body there is none to store, so the stored line is
        // cleared and the panic reports the user's call into the body: what
        // a callback left there is a line of the callback's (#2880).
        // An inlined atomic stores it only on the path that calls.
        let inline_atomic = native.and_then(|n| Self::atomic_inline(n, args, dst, ctx));
        if inline_atomic.is_none() && native.is_some_and(|n| ctx.panicking_fns.contains(n)) {
            Self::store_panic_location(builder, ctx);
        }

        // A stdlib body has no lines of its own to report, so a call into it
        // from located code makes that call the site its panics name, and
        // puts the outer one back after.
        let site_entered = if program_fn.is_some_and(|f| f.stdlib_body) {
            Self::enter_call_site(builder, ctx)
        } else {
            None
        };

        // An index the bounds pass already proved in range needs no call:
        // the element is `data + index * elem_size`, read straight off the
        // vector's header.
        let call_results: Vec<Value> = if native == Some(rask_mir::runtime_ops::VEC_GET_UNCHECKED) {
            vec![Self::vec_elem_addr(builder, arg_vals[0], arg_vals[1])]
        } else if let Some(atomic) = &inline_atomic {
            Self::emit_inline_atomic(builder, atomic, &arg_vals, *func_ref, ctx)
        } else {
            let call_inst = builder.ins().call(*func_ref, &arg_vals);
            builder.inst_results(call_inst).to_vec()
        };
        if let Some(save) = site_entered {
            if let Some(leave) = ctx.func_refs.get("rask_call_site_leave") {
                builder.ins().call(*leave, &[save]);
            }
        }

        if let Some(dst_id) = dst {
            // Skip void-typed destinations — nothing to store
            let dst_local = ctx.locals.iter().find(|l| l.id == *dst_id);
            let is_void = matches!(dst_local.map(|l| &l.ty), Some(MirType::Void));

            if !is_void {
            let var = ctx.var_map.get(dst_id)
                .ok_or_else(|| CodegenError::UnsupportedFeature(
                    "Call destination variable not found".to_string()
                ))?;

            // Lock-acquire calls return a pointer to the box's inner value.
            // For a struct payload, bind the dst straight to that pointer — a
            // pointer-alias, exactly like a pool access — so the following
            // method/field access hits the real value and a `mutate` lands in
            // the box rather than a copied slot.
            //
            // Any other payload is stored indirectly: each box constructor takes
            // an address to memcpy from, so a non-struct value gets spilled to a
            // slot first and the box ends up holding the value itself. Binding
            // the pointer there handed `self.counters.lock()` a pointer to the
            // map pointer, and rask_map_get crashed on it (#477) — that payload
            // needs one load. The struct test mirrors the constructor's, so
            // the two sides agree on which payloads are indirect.
            if matches!(adapt, CallAdapt::BoxPayloadPtr) {
                let results = &call_results[..];
                let ptr = if !results.is_empty() {
                    results[0]
                } else {
                    builder.ins().iconst(types::I64, 0)
                };
                let payload_by_address =
                    dst_local.is_some_and(|l| l.ty.passed_by_address());
                let bound = if payload_by_address {
                    ptr
                } else {
                    let load_ty = dst_local
                        .and_then(|l| mir_to_cranelift_type(&l.ty).ok())
                        .unwrap_or(types::I64);
                    Self::load_scalar_slot(builder, ptr, load_ty)
                };
                builder.def_var(*var, bound);
                return Ok(());
            }

            // Post-call result handling
            let mut slot_already_written = false;
            let val = match adapt {
                CallAdapt::DerefResult => {
                    // Result is void* — load the value from it.
                    // Use the destination type so f64 elements load as f64,
                    // not as i64 bit patterns that need conversion.
                    let load_ty = dst_local
                        .and_then(|l| mir_to_cranelift_type(&l.ty).ok())
                        .unwrap_or(types::I64);
                    let results = &call_results[..];
                    if !results.is_empty() {
                        let ptr = results[0];
                        Self::load_scalar_slot(builder, ptr, load_ty)
                    } else {
                        builder.ins().iconst(types::I64, 0)
                    }
                }
                CallAdapt::DerefOption => {
                    // Result is void*: NULL → None, non-NULL → Some(deref).
                    // Write tag+payload into the destination stack slot.
                    let results = &call_results[..];
                    let ptr = if !results.is_empty() { results[0] } else {
                        builder.ins().iconst(types::I64, 0)
                    };
                    if let (Some((ss, _)), Some(wrapper)) =
                        (ctx.stack_slot_map.get(dst_id), Self::dst_wrapper(ctx, dst_id))
                    {
                        slot_already_written = true;
                        let zero = builder.ins().iconst(types::I64, 0);
                        let is_null = builder.ins().icmp(IntCC::Equal, ptr, zero);
                        let then_block = builder.create_block();
                        let else_block = builder.create_block();
                        let merge_block = builder.create_block();
                        builder.ins().brif(is_null, then_block, &[], else_block, &[]);

                        // NULL path: none
                        builder.switch_to_block(then_block);
                        builder.seal_block(then_block);
                        Self::build_none(builder, *ss);
                        builder.ins().jump(merge_block, &[]);

                        // non-NULL path: Some(the element `ptr` points at),
                        // copied as it is — the container holds it in the
                        // payload's own layout.
                        builder.switch_to_block(else_block);
                        builder.seal_block(else_block);
                        Self::build_wrapped_aggregate(builder, *ss, &wrapper, false, ptr, ctx.target());
                        builder.ins().jump(merge_block, &[]);

                        builder.switch_to_block(merge_block);
                        builder.seal_block(merge_block);
                        // Return dummy value — real data is in the stack slot
                        builder.ins().iconst(types::I64, 0)
                    } else {
                        // No slot means a niche `Link<T>?`: the value itself is
                        // the option. A miss still comes back NULL, so answer
                        // with that type's `none` instead of loading through it
                        // — `Map<K, Link<T>>` segfaulted on every lookup that
                        // found nothing (#561).
                        let none_word = ctx.locals.iter()
                            .find(|l| l.id == *dst_id)
                            .and_then(|l| l.ty.niche_none())
                            .unwrap_or(rask_types::abi::LINK_NONE_SENTINEL);
                        let miss_block = builder.create_block();
                        let hit_block = builder.create_block();
                        let merge_block = builder.create_block();
                        builder.append_block_param(merge_block, types::I64);

                        let is_null = builder.ins().icmp_imm(IntCC::Equal, ptr, 0);
                        builder.ins().brif(is_null, miss_block, &[], hit_block, &[]);

                        builder.switch_to_block(miss_block);
                        builder.seal_block(miss_block);
                        let sentinel = builder.ins().iconst(types::I64, none_word);
                        builder.ins().jump(merge_block, &[sentinel]);

                        builder.switch_to_block(hit_block);
                        builder.seal_block(hit_block);
                        let loaded = builder.ins().load(types::I64, MemFlags::new(), ptr, 0);
                        builder.ins().jump(merge_block, &[loaded]);

                        builder.switch_to_block(merge_block);
                        builder.seal_block(merge_block);
                        builder.block_params(merge_block)[0]
                    }
                }
                CallAdapt::PopOutParam(ss) => {
                    // The callee copied the element out at its own width, and
                    // the destination is that element. A float has to be
                    // loaded as one: read as an integer and converted, a double
                    // came out as its bit pattern —
                    // `Shared<f64>.local(1.5).replace(2.5)` answered
                    // 4609434218613702700.
                    let want = dst_local
                        .and_then(|l| mir_to_cranelift_type(&l.ty).ok())
                        .unwrap_or(types::I64);
                    ss.load(builder, want, 0)
                }
                CallAdapt::OptionOutParam(ss) => {
                    // 1 means the element is there (present), 0 that there
                    // was nothing (absent).
                    let results = &call_results[..];
                    let wrote = if !results.is_empty() {
                        results[0]
                    } else {
                        builder.ins().iconst(types::I64, 0)
                    };
                    let some_tag = Self::tag_const(builder, crate::layouts::TAG_PRESENT);
                    let none_tag = Self::tag_const(builder, crate::layouts::TAG_ABSENT);
                    let tag = builder.ins().select(wrote, some_tag, none_tag);
                    Self::store_tag(builder, ss, tag);
                    if let Some((dst_ss, _)) = ctx.stack_slot_map.get(dst_id) {
                        if *dst_ss == ss {
                            slot_already_written = true;
                        }
                    }
                    builder.ins().iconst(types::I64, 0)
                }
                CallAdapt::StringOutParam(ss) => {
                    // 16-byte RaskStr written to stack slot — return slot address.
                    // If this slot is the dst's own slot, mark as already written.
                    if let Some((dst_ss, _)) = ctx.stack_slot_map.get(dst_id) {
                        if *dst_ss == ss {
                            slot_already_written = true;
                        }
                    }
                    ss.addr(builder, 0)
                }
                CallAdapt::CasResult(ok_ss) => {
                    let results = &call_results[..];
                    let observed = if !results.is_empty() {
                        results[0]
                    } else {
                        builder.ins().iconst(types::I64, 0)
                    };
                    let swapped = ok_ss.load(builder, types::I64, 0);
                    if let (Some((dst_ss, _)), Some(wrapper)) =
                        (ctx.stack_slot_map.get(dst_id), Self::dst_wrapper(ctx, dst_id))
                    {
                        let ok_tag = Self::tag_const(builder, crate::layouts::TAG_PRESENT);
                        let err_tag = Self::tag_const(builder, crate::layouts::TAG_ABSENT);
                        let tag = builder.ins().select(swapped, ok_tag, err_tag);
                        Self::store_tag(builder, *dst_ss, tag);
                        Self::zero_result_origin(builder, *dst_ss);
                        // `T or CasFailed<T>`: either side is the value it
                        // observed, as bits at the payload's width.
                        let arm = Self::wrapper_arm(&wrapper, false).clone();
                        let offset = rask_layout::payload_offset_of(&wrapper, ctx.target()) as i32;
                        Self::store_atomic_bits(builder, *dst_ss, offset, &arm, observed, ctx.target());
                        slot_already_written = true;
                    }
                    observed
                }
                CallAdapt::AtomicBits => {
                    let results = &call_results[..];
                    let bits = if !results.is_empty() {
                        results[0]
                    } else {
                        builder.ins().iconst(types::I64, 0)
                    };
                    let dst_ty = dst_local.map(|l| l.ty.clone()).unwrap_or(MirType::I64);
                    if let Some((ss, _)) = ctx.stack_slot_map.get(dst_id) {
                        Self::store_atomic_bits(builder, *ss, 0, &dst_ty, bits, ctx.target());
                        slot_already_written = true;
                        bits
                    } else {
                        Self::from_atomic_bits(builder, bits, &dst_ty)
                    }
                }
                CallAdapt::DerefStringElement => {
                    // void* pointing to aggregate data in collection.
                    // Copy `slot_size` bytes into the dst's own slot.
                    let results = &call_results[..];
                    let ptr = if !results.is_empty() { results[0] } else {
                        builder.ins().iconst(types::I64, 0)
                    };
                    if let Some((ss, slot_size)) = ctx.stack_slot_map.get(dst_id) {
                        Self::copy_aggregate(builder, ptr, *ss, *slot_size);
                        slot_already_written = true;
                    }
                    ptr
                }
                CallAdapt::TryRecvResult(payload_ss) => {
                    // Channel status → `T or E` Result. status==OK(0) →
                    // Ok(payload); anything else → Err.
                    let results = &call_results[..];
                    let status = if !results.is_empty() { results[0] } else {
                        builder.ins().iconst(types::I64, RASK_CHAN_OK)
                    };
                    let dst = ctx.stack_slot_map.get(dst_id).copied().zip(Self::dst_wrapper(ctx, dst_id));
                    if let Some(((dst_ss, _), wrapper)) = dst {
                        slot_already_written = true;
                        let zero = builder.ins().iconst(types::I64, 0);
                        let is_ok = builder.ins().icmp(IntCC::Equal, status, zero);
                        let ok_block = builder.create_block();
                        let err_block = builder.create_block();
                        let merge_block = builder.create_block();
                        builder.ins().brif(is_ok, ok_block, &[], err_block, &[]);

                        // Ok(payload), copied from where the channel wrote it.
                        builder.switch_to_block(ok_block);
                        builder.seal_block(ok_block);
                        let payload_addr = payload_ss.addr(builder, 0);
                        Self::build_wrapped_aggregate(
                            builder, dst_ss, &wrapper, false, payload_addr, ctx.target(),
                        );
                        builder.ins().jump(merge_block, &[]);

                        builder.switch_to_block(err_block);
                        builder.seal_block(err_block);
                        let variant = Self::chan_error_variant(builder, status, dst_id, ctx);
                        Self::build_err_variant(builder, ctx, dst_ss, &wrapper, variant);
                        builder.ins().jump(merge_block, &[]);

                        builder.switch_to_block(merge_block);
                        builder.seal_block(merge_block);
                    }
                    builder.ins().iconst(types::I64, 0)
                }
                CallAdapt::Status => {
                    let results = &call_results[..];
                    let status = if !results.is_empty() { results[0] } else {
                        builder.ins().iconst(types::I64, 0)
                    };
                    let dst = ctx.stack_slot_map.get(dst_id).copied().zip(Self::dst_wrapper(ctx, dst_id));
                    if let Some(((dst_ss, _), wrapper)) = dst {
                        slot_already_written = true;
                        let zero = builder.ins().iconst(types::I64, 0);
                        let is_ok = builder.ins().icmp(IntCC::Equal, status, zero);
                        let ok_block = builder.create_block();
                        let err_block = builder.create_block();
                        let merge_block = builder.create_block();
                        builder.ins().brif(is_ok, ok_block, &[], err_block, &[]);

                        builder.switch_to_block(ok_block);
                        builder.seal_block(ok_block);
                        Self::build_ok(builder, dst_ss, &wrapper, zero, ctx.target());
                        builder.ins().jump(merge_block, &[]);

                        builder.switch_to_block(err_block);
                        builder.seal_block(err_block);
                        let variant = Self::chan_error_variant(builder, status, dst_id, ctx);
                        Self::build_err_variant(builder, ctx, dst_ss, &wrapper, variant);
                        builder.ins().jump(merge_block, &[]);

                        builder.switch_to_block(merge_block);
                        builder.seal_block(merge_block);
                    }
                    builder.ins().iconst(types::I64, 0)
                }
                CallAdapt::TrySend(value_addr) => {
                    let results = &call_results[..];
                    let status = if !results.is_empty() { results[0] } else {
                        builder.ins().iconst(types::I64, 0)
                    };
                    let dst = ctx.stack_slot_map.get(dst_id).copied().zip(Self::dst_wrapper(ctx, dst_id));
                    if let Some(((dst_ss, _), wrapper)) = dst {
                        slot_already_written = true;
                        let zero = builder.ins().iconst(types::I64, 0);
                        let is_ok = builder.ins().icmp(IntCC::Equal, status, zero);
                        let ok_block = builder.create_block();
                        let err_block = builder.create_block();
                        let merge_block = builder.create_block();
                        builder.ins().brif(is_ok, ok_block, &[], err_block, &[]);

                        builder.switch_to_block(ok_block);
                        builder.seal_block(ok_block);
                        Self::build_ok(builder, dst_ss, &wrapper, zero, ctx.target());
                        builder.ins().jump(merge_block, &[]);

                        // Full says so; anything else the channel reported is
                        // closed. Both variants carry the value at the same
                        // place, since both hold a `T`.
                        builder.switch_to_block(err_block);
                        builder.seal_block(err_block);
                        let full = Self::err_variant_payload(&wrapper, "Full", ctx);
                        let closed = Self::err_variant_payload(&wrapper, "Closed", ctx);
                        let tag_of = |v: &Option<(i64, u32, u32)>| v.map(|(t, _, _)| t).unwrap_or(0);
                        let is_full = builder.ins().icmp_imm(IntCC::Equal, status, RASK_CHAN_FULL);
                        let full_tag = builder.ins().iconst(types::I64, tag_of(&full));
                        let closed_tag = builder.ins().iconst(types::I64, tag_of(&closed));
                        let variant = builder.ins().select(is_full, full_tag, closed_tag);
                        Self::build_err_variant(builder, ctx, dst_ss, &wrapper, variant);
                        // The size is the value's own: the error enum's layout
                        // is shared by every `T` and holds a one-word
                        // placeholder where the payload goes.
                        if let (Some((src, size)), Some((_, offset, _))) = (value_addr, full.or(closed)) {
                            let dst_addr = dst_ss.addr(builder, 0);
                            Self::copy_bytes(builder, src, 0, dst_addr, offset as i32, size);
                        }
                        builder.ins().jump(merge_block, &[]);

                        builder.switch_to_block(merge_block);
                        builder.seal_block(merge_block);
                    }
                    builder.ins().iconst(types::I64, 0)
                }
                CallAdapt::ParseResult(value_ss, writer_ty) => {
                    // parse status → `T or ParseError`. 0 → Ok(value read from
                    // the out-param slot), 1 → Err. The old entry points
                    // returned the value itself with no way to fail, so garbage
                    // input came back as Ok(0) (#472).
                    let results = &call_results[..];
                    let status = if !results.is_empty() {
                        results[0]
                    } else {
                        builder.ins().iconst(types::I64, 1)
                    };
                    let dst = ctx.stack_slot_map.get(dst_id).copied().zip(Self::dst_wrapper(ctx, dst_id));
                    if let Some(((dst_ss, _), wrapper)) = dst {
                        slot_already_written = true;
                        let zero = builder.ins().iconst(types::I64, 0);
                        let is_ok = builder.ins().icmp(IntCC::Equal, status, zero);
                        let ok_block = builder.create_block();
                        let err_block = builder.create_block();
                        let merge_block = builder.create_block();
                        builder.ins().brif(is_ok, ok_block, &[], err_block, &[]);

                        // The runtime wrote an i64 or an f64; the payload takes
                        // it at its own type.
                        builder.switch_to_block(ok_block);
                        builder.seal_block(ok_block);
                        let raw = value_ss.load(builder, writer_ty, 0);
                        Self::build_ok(builder, dst_ss, &wrapper, raw, ctx.target());
                        builder.ins().jump(merge_block, &[]);

                        // `ParseError` is fieldless, but it still has three
                        // variants — and the payload slot is where the program
                        // reads which one. Writing only the Result's Err tag left
                        // that slot holding whatever was on the stack: usually
                        // `Empty` whatever the real failure was, and on a stack
                        // that had been used, a tag no variant has, which reached
                        // the match's `unreachable` and killed the process with
                        // SIGILL. The runtime reports the variant as `1 + tag`,
                        // so the tag is the status minus one.
                        builder.switch_to_block(err_block);
                        builder.seal_block(err_block);
                        let variant = builder.ins().iadd_imm(status, -1);
                        Self::build_err_variant(builder, ctx, dst_ss, &wrapper, variant);
                        builder.ins().jump(merge_block, &[]);

                        builder.switch_to_block(merge_block);
                        builder.seal_block(merge_block);
                    }
                    builder.ins().iconst(types::I64, 0)
                }
                CallAdapt::StringResult(value_ss, err_ss) => {
                    // status → `string or E`. 0 → Ok(the 16-byte RaskStr the
                    // callee wrote), 1 → Err. Before this the runtime returned
                    // the string alone and nothing wrote the tag, so the caller
                    // read whatever was in that slot — `io.read_line()` failed
                    // on its first call with a bogus error.
                    let results = &call_results[..];
                    let status = if !results.is_empty() {
                        results[0]
                    } else {
                        builder.ins().iconst(types::I64, 1)
                    };
                    let dst = ctx.stack_slot_map.get(dst_id).copied().zip(Self::dst_wrapper(ctx, dst_id));
                    if let Some(((dst_ss, _), wrapper)) = dst {
                        slot_already_written = true;
                        let zero = builder.ins().iconst(types::I64, 0);
                        let is_ok = builder.ins().icmp(IntCC::Equal, status, zero);
                        let ok_block = builder.create_block();
                        let err_block = builder.create_block();
                        let merge_block = builder.create_block();
                        builder.ins().brif(is_ok, ok_block, &[], err_block, &[]);

                        builder.switch_to_block(ok_block);
                        builder.seal_block(ok_block);
                        let src = value_ss.addr(builder, 0);
                        Self::build_wrapped_aggregate(builder, dst_ss, &wrapper, false, src, ctx.target());
                        builder.ins().jump(merge_block, &[]);

                        // The failure the runtime actually reported. It says
                        // which kind, and hands back the OS text for the one
                        // that carries a message — so a read on a write-only
                        // descriptor says "Bad file descriptor (os error 9)"
                        // like the interpreter does, instead of the fixed
                        // "unexpected end of file" every failure used to get.
                        builder.switch_to_block(err_block);
                        builder.seal_block(err_block);
                        let tag = Self::tag_const(builder, crate::layouts::TAG_ABSENT);
                        Self::store_tag(builder, dst_ss, tag);
                        Self::zero_result_origin(builder, dst_ss);
                        Self::build_io_error_payload(
                            builder, dst_ss, &wrapper, status, err_ss, ctx,
                        );
                        builder.ins().jump(merge_block, &[]);

                        builder.switch_to_block(merge_block);
                        builder.seal_block(merge_block);
                    }
                    builder.ins().iconst(types::I64, 0)
                }
                CallAdapt::JoinOutcome(value_ss, msg_ss) => {
                    // outcome → `T or JoinError`. The call already wrote the
                    // task's value and any panic message into the two slots;
                    // all that's left is deciding which variant to build.
                    //
                    // What this replaces: the old entry point folded value and
                    // outcome into one int64_t, so `-1` meant "panicked" and the
                    // Err payload was that same `-1` — matching on it read -1 as
                    // a JoinError address and segfaulted, and every successful
                    // join reported 0 because the value was never captured.
                    let results = &call_results[..];
                    let outcome = if !results.is_empty() {
                        results[0]
                    } else {
                        builder.ins().iconst(types::I64, RASK_JOIN_PANICKED)
                    };
                    if let Some((dst_ss, _)) = ctx.stack_slot_map.get(dst_id).copied() {
                        slot_already_written = true;
                        Self::build_join_result(
                            builder, dst_ss, outcome, value_ss, msg_ss, dst_id, ctx,
                        );
                    }
                    builder.ins().iconst(types::I64, 0)
                }
                _ => {
                    // A call that answered through the pointer we passed has no
                    // result register — the destination we supplied is where
                    // the value already is (#1109).
                    if let Some(addr) = dst_ptr {
                        addr
                    } else {
                        let results = &call_results[..];
                        if !results.is_empty() {
                            results[0]
                        } else {
                            builder.ins().iconst(types::I64, 0)
                        }
                    }
                }
            };

            let dst_local = ctx.locals.iter().find(|l| l.id == *dst_id);
            let final_val = if let Some(local) = dst_local {
                let dst_ty = mir_to_cranelift_type(&local.ty)?;
                let val_ty = builder.func.dfg.value_type(val);
                if val_ty != dst_ty {
                    Self::convert_value(builder, val, val_ty, dst_ty, None)
                } else {
                    val
                }
            } else {
                val
            };
            // If destination has a stack slot (aggregate type), handle differently
            // for internal Rask functions vs C stdlib functions.
            // DerefOption already wrote directly to the stack slot.
            if slot_already_written {
                // Nothing to do — DerefOption already populated the slot
            } else if let Some((ss, size)) = ctx.stack_slot_map.get(dst_id) {
                if func.func_id().is_some() {
                    // Internal function returns aggregate data loaded from its stack.
                    // Store directly into our stack slot (value, not pointer).
                    Self::land_aggregate_result(builder, final_val, *ss, *size, dst_ptr.is_some());
                } else if let Some(wrapper) = Self::dst_wrapper(ctx, dst_id) {
                    let ret = Self::call_abi(func, ctx).map(|(_, r)| r);
                    match (ret, &wrapper) {
                        // C function uses negative return = error convention
                        // (declared as RetAdapt::NegErr on the dispatch entry).
                        (Some(RetAdapt::NegErr), _) => {
                            Self::wrap_result_into_slot(builder, final_val, *ss, &wrapper, ctx.target())
                        }
                        // Negative return = `none` (find/rfind's -1).
                        (Some(RetAdapt::NegNone), _) => {
                            Self::wrap_option_into_slot(builder, final_val, *ss, &wrapper, ctx.target())
                        }
                        // A plain value, not a pointer to an aggregate: it's
                        // the payload, and the wrap is built here.
                        (_, MirType::Option(_)) => Self::build_some(builder, *ss, &wrapper, final_val, ctx.target()),
                        _ => Self::build_ok(builder, *ss, &wrapper, final_val, ctx.target()),
                    }
                } else {
                    ss.store(builder, final_val, 0);
                }
            } else {
                builder.def_var(*var, final_val);
            }
            } // !is_void
        }
        Ok(())
    }

    fn lower_terminator(
        builder: &mut ClifFunctionBuilder,
        term: &MirTerminator,
        ctx: &CodegenCtx,
        cleanup_chain_blocks: &HashMap<Vec<BlockId>, cranelift_codegen::ir::Block>,
    ) -> CodegenResult<()> {
        match &term.kind {
            MirTerminatorKind::Return { value } => {
                // Leaving an exported symbol the normal way — one level of the
                // FFI boundary comes back off. A panic never gets here; it
                // aborts at the boundary instead (ctrl.panic/A1).
                if ctx.is_extern_c {
                    if let Some(fr) = ctx.func_refs.get("rask_ffi_boundary_exit") {
                        builder.ins().call(*fr, &[]);
                    }
                }
                // main is called from C as void rask_main(void) — always return
                // void. A `main` that can fail reports its error from the
                // wrapper MIR builds around it (`MirLowerer::entry_wrapper`).
                if ctx.is_entry {
                    Self::emit_unwind_pop(builder, ctx);
                    builder.ins().return_(&[]);
                } else if let Some(val) = Self::exit_value(builder, value.as_ref(), ctx)? {
                    Self::emit_unwind_pop(builder, ctx);
                    builder.ins().return_(&[val]);
                } else {
                    Self::emit_unwind_pop(builder, ctx);
                    builder.ins().return_(&[]);
                }
            }

            MirTerminatorKind::Goto { target } => {
                let target_block = ctx.block_map.get(target)
                    .ok_or_else(|| CodegenError::UnsupportedFeature("Target block not found".to_string()))?;
                builder.ins().jump(*target_block, &[]);
            }

            MirTerminatorKind::Branch { cond, then_block, else_block } => {
                let mut cond_val = Self::lower_operand(builder, cond, ctx)?;

                let cond_ty = builder.func.dfg.value_type(cond_val);
                if cond_ty == types::I8 {
                    cond_val = builder.ins().icmp_imm(IntCC::NotEqual, cond_val, 0);
                }

                let then_cl = ctx.block_map.get(then_block)
                    .ok_or_else(|| CodegenError::UnsupportedFeature("Then block not found".to_string()))?;
                let else_cl = ctx.block_map.get(else_block)
                    .ok_or_else(|| CodegenError::UnsupportedFeature("Else block not found".to_string()))?;
                builder.ins().brif(cond_val, *then_cl, &[], *else_cl, &[]);
            }

            MirTerminatorKind::Switch { value, cases, default } => {
                let raw_scrutinee = Self::lower_operand(builder, value, ctx)?;
                // Cases are i64, so a narrower scrutinee widens the way its
                // type reads. A signed one sign-extends: an `i8` tag of -5 is
                // 0xFB in its byte, and zero-extended it matched no case, so
                // `enum Code: i8 { Neg = -5 }` fell through every match.
                let scrutinee_val = {
                    let val_ty = builder.func.dfg.value_type(raw_scrutinee);
                    let signed = matches!(
                        Self::operand_mir_type(value, ctx.locals),
                        Some(MirType::I8 | MirType::I16 | MirType::I32)
                    );
                    if val_ty != types::I64 && val_ty.is_int() && signed {
                        builder.ins().sextend(types::I64, raw_scrutinee)
                    } else if val_ty != types::I64 && val_ty.is_int() {
                        builder.ins().uextend(types::I64, raw_scrutinee)
                    } else {
                        raw_scrutinee
                    }
                };

                // Create comparison chain: each case gets a brif, falling through to next
                // Don't seal MIR blocks here — the final seal-all loop handles them
                let mut comparison_blocks = Vec::new();

                for (value, target_id) in cases {
                    let target_block = ctx.block_map.get(target_id)
                        .ok_or_else(|| CodegenError::UnsupportedFeature("Switch target block not found".to_string()))?;

                    let cmp_val = builder.ins().iconst(types::I64, *value as i64);
                    let cond = builder.ins().icmp(IntCC::Equal, scrutinee_val, cmp_val);

                    let next_block = builder.create_block();
                    comparison_blocks.push(next_block);

                    builder.ins().brif(cond, *target_block, &[], next_block, &[]);
                    builder.switch_to_block(next_block);
                }

                let default_block = ctx.block_map.get(default)
                    .ok_or_else(|| CodegenError::UnsupportedFeature("Switch default block not found".to_string()))?;
                builder.ins().jump(*default_block, &[]);

                // Seal comparison chain blocks (these aren't MIR blocks)
                for block in comparison_blocks {
                    builder.seal_block(block);
                }
            }

            MirTerminatorKind::Unreachable => {
                builder.ins().trap(TrapCode::user(1).unwrap());
            }

            MirTerminatorKind::CleanupReturn { value, cleanup_chain } => {
                if !cleanup_chain.is_empty() {
                    if let Some(&shared_block) = cleanup_chain_blocks.get(cleanup_chain) {
                        // The shared cleanup block takes the return value as a
                        // block parameter, so this jump supplies exactly what a
                        // plain `return` would have returned — wrapping and all.
                        // main is void, so it passes nothing.
                        //
                        // `return ()` out of a `void or E` function arrives here
                        // as a *void-typed local*, not as `None`, so it takes the
                        // no-value path deliberately: lowered as a value it
                        // becomes a plain zero, and the caller reads a Result tag
                        // out of address 0.
                        let value = value.as_ref().filter(|op| !Self::is_void_operand(op, ctx));
                        if ctx.is_entry {
                            builder.ins().jump(shared_block, &[]);
                        } else if let Some(val) = Self::exit_value(builder, value, ctx)? {
                            builder.ins().jump(shared_block, &[val]);
                        } else if matches!(ctx.ret_ty, MirType::Void) || ctx.dst_param.is_some() {
                            // A function answering through the caller's pointer
                            // has already written it, so the shared block takes
                            // no value and there is none to pass (#1109).
                            builder.ins().jump(shared_block, &[]);
                        } else {
                            // A bare `return` in a value-returning function, e.g.
                            // the success exit of a `void or E`. Several
                            // cleanup_returns share one block and the ones
                            // carrying an error do pass a value, so jumping with
                            // no argument left the block signature unsatisfied and
                            // Cranelift's verifier rejected the function (#463).
                            let placeholder = Self::empty_return_value(builder, ctx)?;
                            builder.ins().jump(shared_block, &[placeholder]);
                        }
                    } else {
                        // Fallback: inline (shouldn't happen with the setup above)
                        Self::emit_plain_return(builder, value.as_ref(), ctx)?;
                    }
                } else {
                    // Empty cleanup chain — just return directly
                    Self::emit_plain_return(builder, value.as_ref(), ctx)?;
                }
            }
        }
        Ok(())
    }

    /// Branch to a cold panic block when `overflowed` is nonzero, then continue
    /// in a fresh block. Used for the checked-arithmetic guards (type.overflow).
    fn guard_overflow(
        builder: &mut ClifFunctionBuilder,
        ctx: &CodegenCtx,
        overflowed: Value,
        msg: &str,
    ) {
        let panic_block = builder.create_block();
        let cont_block = builder.create_block();
        builder.ins().brif(overflowed, panic_block, &[], cont_block, &[]);
        Self::emit_panic_block(builder, panic_block, msg, ctx);
        builder.switch_to_block(cont_block);
        builder.seal_block(cont_block);
    }

    /// Widen a checked-arithmetic operand to the i64 the runtime formatter takes.
    /// Sign or zero extension by the operand's own signedness, so the printed
    /// number is the value the program saw.
    fn operand_as_i64(builder: &mut ClifFunctionBuilder, val: Value, unsigned: bool) -> Value {
        let ty = builder.func.dfg.value_type(val);
        if ty == types::I64 || !ty.is_int() || ty.bits() > 64 {
            return val;
        }
        if unsigned {
            builder.ins().uextend(types::I64, val)
        } else {
            builder.ins().sextend(types::I64, val)
        }
    }

    /// F3: panic naming both operands. Falls back to the static sentence when
    /// the width has no tail registered (a width the language doesn't have, and
    /// i128, whose operands don't fit the formatter's words).
    fn guard_overflow_binary(
        builder: &mut ClifFunctionBuilder,
        ctx: &CodegenCtx,
        overflowed: Value,
        kind: OvKind,
        op_symbol: &str,
        bits: u32,
        unsigned: bool,
        lhs: Value,
        rhs: Value,
    ) {
        // Which formatter takes these operands. The operands' own Cranelift type
        // decides, not `bits` — `bits` comes from the MIR type, and it's the call
        // that has to type-check.
        let lty = builder.func.dfg.value_type(lhs);
        let rty = builder.func.dfg.value_type(rhs);
        let wide = lty == types::I128 && rty == types::I128;
        let usable = wide || ([lty, rty].iter().all(|t| t.is_int() && t.bits() <= 64));
        let tail = if usable { overflow_range_tail(bits, unsigned) } else { None };
        let Some(tail) = tail else {
            return Self::guard_overflow(builder, ctx, overflowed, overflow_message(kind, bits, unsigned));
        };
        let (helper, lhs_arg, rhs_arg) = if wide {
            ("panic_overflow_binary_i128", lhs, rhs)
        } else {
            (
                "panic_overflow_binary",
                Self::operand_as_i64(builder, lhs, unsigned),
                Self::operand_as_i64(builder, rhs, unsigned),
            )
        };

        let panic_block = builder.create_block();
        let cont_block = builder.create_block();
        builder.ins().brif(overflowed, panic_block, &[], cont_block, &[]);

        builder.switch_to_block(panic_block);
        builder.seal_block(panic_block);
        builder.set_cold_block(panic_block);
        let emitted = (|| {
            let panic_ref = ctx.func_refs.get(helper)?;
            let tail_gv = ctx.string_globals.get(tail)?;
            let op_gv = ctx.string_globals.get(op_symbol)?;
            let (file_ptr, line_val, col_val) = Self::panic_site(builder, ctx);
            let tail_ptr = builder.ins().global_value(types::I64, *tail_gv);
            let op_ptr = builder.ins().global_value(types::I64, *op_gv);
            let uns = builder.ins().iconst(types::I32, unsigned as i64);
            builder.ins().call(
                *panic_ref,
                &[file_ptr, line_val, col_val, op_ptr, tail_ptr, lhs_arg, rhs_arg, uns],
            );
            Some(())
        })();
        if emitted.is_none() {
            Self::emit_panic_call(builder, overflow_message(kind, bits, unsigned), ctx);
        }
        builder.ins().trap(cranelift_codegen::ir::TrapCode::unwrap_user(1));

        builder.switch_to_block(cont_block);
        builder.seal_block(cont_block);
    }

    /// F3 for the one-operand forms: negation, and a shift amount past the width.
    fn guard_overflow_unary(
        builder: &mut ClifFunctionBuilder,
        ctx: &CodegenCtx,
        overflowed: Value,
        kind: OvKind,
        bits: u32,
        unsigned: bool,
        operand: Value,
    ) {
        let operand_ty = builder.func.dfg.value_type(operand);
        let wide = operand_ty == types::I128;
        // A 128-bit shift amount has no formatter — the count is an i128 there,
        // and only the negation form takes one at that width.
        let usable = (wide && kind != OvKind::Shift)
            || (operand_ty.is_int() && operand_ty.bits() <= 64);
        let (helper, tail) = match (kind, wide) {
            (OvKind::Shift, _) => ("panic_shift_amount", shift_width_tail(bits, unsigned)),
            (_, true) => ("panic_overflow_neg_i128", overflow_range_tail(bits, unsigned)),
            (_, false) => ("panic_overflow_neg", overflow_range_tail(bits, unsigned)),
        };
        let tail = if usable { tail } else { None };
        let Some(tail) = tail else {
            return Self::guard_overflow(builder, ctx, overflowed, overflow_message(kind, bits, unsigned));
        };
        // A shift amount is a count, never negative in meaning; a negated value
        // is signed. Either way the printed number is the operand's own reading.
        let operand_arg = if wide {
            operand
        } else {
            Self::operand_as_i64(builder, operand, unsigned && kind == OvKind::Shift)
        };

        let panic_block = builder.create_block();
        let cont_block = builder.create_block();
        builder.ins().brif(overflowed, panic_block, &[], cont_block, &[]);

        builder.switch_to_block(panic_block);
        builder.seal_block(panic_block);
        builder.set_cold_block(panic_block);
        let emitted = (|| {
            let panic_ref = ctx.func_refs.get(helper)?;
            let tail_gv = ctx.string_globals.get(tail)?;
            let (file_ptr, line_val, col_val) = Self::panic_site(builder, ctx);
            let tail_ptr = builder.ins().global_value(types::I64, *tail_gv);
            builder.ins().call(*panic_ref, &[file_ptr, line_val, col_val, tail_ptr, operand_arg]);
            Some(())
        })();
        if emitted.is_none() {
            Self::emit_panic_call(builder, overflow_message(kind, bits, unsigned), ctx);
        }
        builder.ins().trap(cranelift_codegen::ir::TrapCode::unwrap_user(1));

        builder.switch_to_block(cont_block);
        builder.seal_block(cont_block);
    }

    /// The file/line/col triple every panic call site passes.
    fn panic_site(
        builder: &mut ClifFunctionBuilder,
        ctx: &CodegenCtx,
    ) -> (Value, Value, Value) {
        let file_ptr = match ctx.source_file.and_then(|f| ctx.string_globals.get(f)) {
            Some(gv) => builder.ins().global_value(types::I64, *gv),
            None => builder.ins().iconst(types::I64, 0),
        };
        let line_val = builder.ins().iconst(types::I32, ctx.current_line as i64);
        let col_val = builder.ins().iconst(types::I32, ctx.current_col as i64);
        (file_ptr, line_val, col_val)
    }

    /// `rask_panic_at(file, line, col, msg)` with a static message, in the block
    /// the caller has already switched to.
    fn emit_panic_call(builder: &mut ClifFunctionBuilder, msg: &str, ctx: &CodegenCtx) {
        if let (Some(panic_ref), Some(msg_gv)) =
            (ctx.func_refs.get("panic_at"), ctx.string_globals.get(msg))
        {
            let (file_ptr, line_val, col_val) = Self::panic_site(builder, ctx);
            let msg_ptr = builder.ins().global_value(types::I64, *msg_gv);
            builder.ins().call(*panic_ref, &[file_ptr, line_val, col_val, msg_ptr]);
        }
    }

    /// OV2: panic (with a message) when the divisor is zero.
    fn guard_div_zero(builder: &mut ClifFunctionBuilder, ctx: &CodegenCtx, rhs: Value, ty: Type) {
        let zero = Self::iconst_at(builder, ty, 0);
        let is_zero = builder.ins().icmp(IntCC::Equal, rhs, zero);
        Self::guard_overflow(builder, ctx, is_zero, OV_DIV_ZERO);
    }

    /// OV3: panic when a signed division would overflow (`MIN / -1`).
    fn guard_div_overflow(builder: &mut ClifFunctionBuilder, ctx: &CodegenCtx, lhs: Value, rhs: Value, ty: Type) {
        let min = Self::emit_type_min(builder, ty);
        let neg1 = Self::iconst_at(builder, ty, -1);
        let l_is_min = builder.ins().icmp(IntCC::Equal, lhs, min);
        let r_is_neg1 = builder.ins().icmp(IntCC::Equal, rhs, neg1);
        let both = builder.ins().band(l_is_min, r_is_neg1);
        Self::guard_overflow_binary(
            builder, ctx, both, OvKind::DivMinByNegOne, "/",
            ty.bits(), false, lhs, rhs,
        );
    }

    /// Call a 128-bit runtime helper and turn its status into the usual panic.
    ///
    /// The helper writes its result through an out pointer and returns 0, 1
    /// (divide by zero) or 2 (overflow) rather than trapping, so the panic
    /// happens here where the span is — the same messages the narrower widths
    /// use (type.overflow OV1–OV4).
    fn emit_i128_helper(
        builder: &mut ClifFunctionBuilder,
        ctx: &CodegenCtx,
        name: &str,
        lhs: Value,
        rhs: Value,
        kind: OvKind,
        symbol: &str,
        unsigned: bool,
    ) -> CodegenResult<Value> {
        let func_ref = *ctx.func_refs.get(name)
            .ok_or_else(|| CodegenError::FunctionNotFound(name.to_string()))?;
        let slot = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot, 16, 4,
        )));
        let out_ptr = slot.addr(builder, 0);
        let call = builder.ins().call(func_ref, &[lhs, rhs, out_ptr]);
        let status = builder.inst_results(call)[0];

        let one = builder.ins().iconst(types::I32, 1);
        let div_zero = builder.ins().icmp(IntCC::Equal, status, one);
        Self::guard_overflow(builder, ctx, div_zero, OV_DIV_ZERO);
        let two = builder.ins().iconst(types::I32, 2);
        let overflowed = builder.ins().icmp(IntCC::Equal, status, two);
        Self::guard_overflow_binary(
            builder, ctx, overflowed, kind, symbol, 128, unsigned, lhs, rhs,
        );

        Ok(slot.load(builder, types::I128, 0))
    }

    /// SH1: panic when the shift amount is >= the operand's bit width.
    /// Unsigned comparison also catches negative amounts.
    fn guard_shift(
        builder: &mut ClifFunctionBuilder,
        ctx: &CodegenCtx,
        amount: Value,
        ty: Type,
        unsigned: bool,
    ) {
        // `iconst` stops at 64 bits, so a 128-bit width is built from halves.
        // A 128-bit amount also doesn't fit the runtime formatter's word, so
        // that width keeps the static message.
        if ty == types::I128 {
            let bits = Self::iconst_i128(builder, ty.bits() as i128);
            let bad = builder.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, amount, bits);
            Self::guard_overflow(builder, ctx, bad, overflow_message(OvKind::Shift, ty.bits(), unsigned));
            return;
        }
        let bits = builder.ins().iconst(ty, ty.bits() as i64);
        let bad = builder.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, amount, bits);
        Self::guard_overflow_unary(builder, ctx, bad, OvKind::Shift, ty.bits(), unsigned, amount);
    }

    /// Emit a cold panic block: call rask_panic_at with the given message, then trap.
    /// The block is sealed immediately (single predecessor expected).
    fn emit_panic_block(
        builder: &mut ClifFunctionBuilder,
        block: cranelift_codegen::ir::Block,
        msg: &str,
        ctx: &CodegenCtx,
    ) {
        builder.switch_to_block(block);
        builder.seal_block(block);
        builder.set_cold_block(block);
        Self::emit_panic_call(builder, msg, ctx);
        builder.ins().trap(cranelift_codegen::ir::TrapCode::unwrap_user(1));
    }

    /// Emit a return instruction.
    /// The value a bare `return` yields in a function that returns something.
    ///
    /// For `T or E` that's Ok with a zero payload — the success exit of a
    /// `void or E`. For `T?` it's `none`: a bare `return` carries no value, so
    /// building a `Some` around a zero would invent a payload the source never
    /// wrote. Either way it's handed back as the address of the result slot.
    /// Anything else gets a zero of the return type.
    ///
    /// The Option side is unreachable today — the checker rejects `return` with
    /// no value in a `-> T?` function (E0308) — but the inline pass spells out
    /// the same two cases, and the two have to agree.
    /// True for an operand that carries no value — a local the lowering typed
    /// `void`. `return ()` and a bare `return` produce the same thing at the
    /// source level but different MIR, and a return path has to treat them alike.
    fn is_void_operand(op: &MirOperand, ctx: &CodegenCtx) -> bool {
        match op {
            MirOperand::Local(id) => ctx.locals.iter()
                .find(|l| l.id == *id)
                .is_some_and(|l| matches!(l.ty, MirType::Void)),
            _ => false,
        }
    }

    fn empty_return_value(
        builder: &mut ClifFunctionBuilder,
        ctx: &CodegenCtx,
    ) -> CodegenResult<Value> {
        if rask_layout::wrapper_of(ctx.ret_ty, ctx.target()).is_some() {
            let ss = Self::wrapper_slot(builder, ctx.ret_ty, ctx.target());
            if matches!(ctx.ret_ty, MirType::Option(_)) {
                Self::build_none(builder, ss);
            } else {
                // A bare `return` from a `void or E`: Ok, with nothing in it.
                let tag = Self::tag_const(builder, crate::layouts::TAG_PRESENT);
                Self::store_tag(builder, ss, tag);
                Self::zero_result_origin(builder, ss);
            }
            return Ok(ss.addr(builder, 0));
        }
        let ret_cl_ty = mir_to_cranelift_type(ctx.ret_ty)?;
        Ok(if ret_cl_ty.is_float() {
            builder.ins().f64const(0.0)
        } else {
            builder.ins().iconst(ret_cl_ty, 0)
        })
    }

    /// The Cranelift value a non-`main` function hands back for `return v`.
    ///
    /// `None` means it returns nothing. Everything about *wrapping* lives here:
    /// a `T or E` function whose MIR returns a bare ok or err component has to
    /// build the tagged slot, and which side it is comes from the operand's MIR
    /// type. Shared by both exits — a plain `return` and a `return` that
    /// chains through `ensure` cleanup produce the same value, and only the
    /// last instruction differs (`return_` vs `jump` to the cleanup block).
    /// Split out because `CleanupReturn` used to skip all of this and pass the
    /// raw operand: `return content` from a `string or IoError` function with
    /// an `ensure` in scope handed the caller the bare string pointer, and the
    /// caller read a Result tag out of the first bytes of the text.
    /// The value a `return` hands back, with the destination pointer honoured.
    ///
    /// `exit_value_in_frame` builds the answer in this frame and gives back its
    /// address, which is what every caller read — after `ret`, out of a frame
    /// that no longer existed (#1109). When the caller supplied a destination,
    /// the bytes are copied into it here, before the return, and that pointer
    /// is what goes back.
    fn exit_value(
        builder: &mut ClifFunctionBuilder,
        value: Option<&MirOperand>,
        ctx: &CodegenCtx,
    ) -> CodegenResult<Option<Value>> {
        let produced = Self::exit_value_in_frame(builder, value, ctx)?;
        let Some(dst) = ctx.dst_param else {
            return Ok(produced);
        };
        // Lowering builds the whole answer, an Ok for a bare `return` out of
        // a `void or E` function included, so there is always a value to copy
        // when the caller supplied a destination.
        if let Some(src) = produced {
            let size = rask_layout::size_of(ctx.ret_ty, ctx.target());
            Self::copy_aggregate_to_ptr(builder, src, dst, size);
        }
        // Nothing goes back in a register: the answer is already where the
        // caller asked for it, and Cranelift rejects a `StructReturn` signature
        // that also returns a value.
        Ok(None)
    }

    fn exit_value_in_frame(
        builder: &mut ClifFunctionBuilder,
        value: Option<&MirOperand>,
        ctx: &CodegenCtx,
    ) -> CodegenResult<Option<Value>> {
        // A borrowed aggregate has no slot here — its storage is the frame that
        // built the closure — so the load goes through whatever address the
        // variable holds. Without this `|| { return s }` on a word-sized struct
        // returned the pointer and the caller read it as the value.
        if let Some((addr, size)) = Self::borrowed_aggregate_return(builder, value, ctx) {
            if size <= 8 && rask_layout::wrapper_of(ctx.ret_ty, ctx.target()).is_none() {
                return Ok(Some(builder.ins().load(types::I64, MemFlags::new(), addr, 0)));
            }
            // Wider than a word, or a component that needs wrapping: hand back
            // the address and let the caller copy, exactly as the slot path does.
            return Ok(Some(addr));
        }

        // A `T?` / `T or E` function's returns all hand back the wrapper:
        // lowering builds it, and `assign_shapes` reports any return that
        // doesn't (#1555).
        if rask_layout::wrapper_of(ctx.ret_ty, ctx.target()).is_some() {
            return Self::plain_exit_value(builder, value, ctx);
        }

        // A small aggregate goes back in a register, loaded; a wider one as its
        // address, which `exit_value` copies into the destination.
        //
        // Loaded through the address the local holds now, not from its own
        // slot: `out_v1 = out` points `out_v1` at `out`'s storage and leaves
        // its slot unwritten, so a `[u8; 8]` built in `out` and returned as
        // `out_v1` read back whatever the slot held before.
        if let Some(MirOperand::Local(id)) = value {
            let held = Self::operand_mir_type(&MirOperand::Local(*id), ctx.locals)
                .filter(|t| t.passed_by_address())
                .and_then(|t| t.needs_slot().then(|| rask_layout::size_of(&t, ctx.target())));
            if let Some(size) = held.filter(|s| *s <= 8) {
                let addr = Self::lower_operand(builder, &MirOperand::Local(*id), ctx)?;
                let word = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 8, 3)));
                Self::copy_aggregate(builder, addr, word, size);
                return Ok(Some(word.load(builder, types::I64, 0)));
            }
        }
        Self::plain_exit_value(builder, value, ctx)
    }

    /// No wrapping to do — convert the operand to the return type, or nothing.
    fn plain_exit_value(
        builder: &mut ClifFunctionBuilder,
        value: Option<&MirOperand>,
        ctx: &CodegenCtx,
    ) -> CodegenResult<Option<Value>> {
        let Some(val_op) = value else { return Ok(None) };
        let expected_ty = mir_to_cranelift_type(ctx.ret_ty)?;
        let val = Self::lower_operand_typed(builder, val_op, Some(expected_ty), ctx)?;
        let actual_ty = builder.func.dfg.value_type(val);
        Ok(Some(if actual_ty != expected_ty {
            Self::convert_value(builder, val, actual_ty, expected_ty, None)
        } else {
            val
        }))
    }

    /// Emit the return instruction for a CleanupReturn that has no cleanup
    /// block to chain through. `main` returns void to C whatever its Rask
    /// signature says.
    fn emit_plain_return(
        builder: &mut ClifFunctionBuilder,
        value: Option<&MirOperand>,
        ctx: &CodegenCtx,
    ) -> CodegenResult<()> {
        if ctx.is_entry {
            Self::emit_unwind_pop(builder, ctx);
            builder.ins().return_(&[]);
            return Ok(());
        }
        let val = Self::exit_value(builder, value, ctx)?;
        Self::emit_unwind_pop(builder, ctx);
        match val {
            Some(val) => builder.ins().return_(&[val]),
            None => builder.ins().return_(&[]),
        };
        Ok(())
    }

    /// Take the frame's unwind record off the thread's stack: the frame is
    /// leaving normally, and released what it owned on the way.
    fn emit_unwind_pop(builder: &mut ClifFunctionBuilder, ctx: &CodegenCtx) {
        let (Some(rec), Some(pop)) = (ctx.unwind_rec, ctx.func_refs.get("rask_unwind_pop")) else {
            return;
        };
        let addr = rec.addr(builder, 0);
        builder.ins().call(*pop, &[addr]);
    }

    /// The frame's unwind record, pushed: zeroed slots, the glue as its
    /// `run`, linked onto the thread's unwind stack. `None` for a frame that
    /// arms nothing (most of them), which pays nothing.
    ///
    /// A frame whose every arm releases an aggregate holding nothing (a
    /// `Point`, an `i64?`) arms nothing either: MIR has no layouts and arms
    /// every aggregate, and only here is it known that the release is empty.
    fn push_unwind_record(
        builder: &mut ClifFunctionBuilder,
        mir_fn: &MirFunction,
        ctx: &CodegenCtx,
    ) -> Option<LocalSlot> {
        let arms = || {
            mir_fn.blocks.iter().flat_map(|b| b.statements.iter()).filter_map(|s| match &s.kind {
                MirStmtKind::UnwindArm { release, .. } => Some(release),
                _ => None,
            })
        };
        let empty = |release: &rask_mir::UnwindRelease| {
            release.stmts.iter().all(|s| match &s.kind {
                MirStmtKind::Drop { local } => ctx
                    .locals
                    .iter()
                    .find(|l| l.id == *local)
                    .map(|l| l.ty.clone())
                    .is_none_or(|ty| !Self::holds_string_mir(&ty, ctx, 0)),
                _ => false,
            })
        };
        if arms().all(empty) {
            return None;
        }
        let func_refs = ctx.func_refs;
        let slots = mir_fn
            .blocks
            .iter()
            .flat_map(|b| b.statements.iter())
            .filter_map(|s| match &s.kind {
                MirStmtKind::UnwindArm { slot, .. } | MirStmtKind::UnwindDisarm { slot } => Some(*slot + 1),
                _ => None,
            })
            .max()?;
        let run = func_refs.funcs.get(&mir_fn.unwind_glue?)?;
        let push = func_refs.get("rask_unwind_push")?;
        let size = rask_mir::transform::unwind::slot_offset(slots, ctx.target());
        let rec = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, size, 3)));
        // Zeroed, not assumed zero: a slot nothing armed yet reads as empty
        // only if something wrote it (RASK_POISON_STACK).
        let zero = builder.ins().iconst(types::I64, 0);
        for off in (rask_mir::transform::unwind::record_header(ctx.target())..size).step_by(8) {
            rec.store(builder, zero, off as i32);
        }
        let run_ptr = builder.ins().func_addr(types::I64, *run);
        rec.store(builder, run_ptr, 8);
        let addr = rec.addr(builder, 0);
        builder.ins().call(*push, &[addr]);
        Some(rec)
    }

    /// The address and size of a returned aggregate whose storage this frame
    /// doesn't own — a by-ref closure capture, or a parameter. `None` for
    /// anything else.
    ///
    /// A parameter holding an aggregate arrives as the caller's address and
    /// gets no slot here, so returning it handed back that address. For
    /// anything wider than a word the caller copies out of it and the answer is
    /// right; for a word-sized one the caller stores the word it was given, and
    /// that word was the address. `|p: Pay| { return p }` came back as a stack
    /// address where the field should be, and the same closure over an enum
    /// landed on a tag that isn't one of the variants (#1235). An ordinary
    /// function was right only because it got inlined first.
    fn borrowed_aggregate_return(
        builder: &mut ClifFunctionBuilder,
        value: Option<&MirOperand>,
        ctx: &CodegenCtx,
    ) -> Option<(Value, u32)> {
        let Some(MirOperand::Local(id)) = value else { return None };
        let local = ctx.locals.iter().find(|l| l.id == *id)?;
        let storage_is_the_callers =
            ctx.addr_taken.borrowed.contains(id) || (local.is_param && local.ty.passed_by_address());
        if !storage_is_the_callers {
            return None;
        }
        let size = local.ty.needs_slot().then(|| rask_layout::size_of(&local.ty, ctx.target()))?;
        let var = ctx.var_map.get(id)?;
        Some((builder.use_var(*var), size))
    }

    /// Put a call's aggregate answer into the destination's slot.
    ///
    /// Through a destination pointer the callee already wrote it there, and
    /// there is nothing to do — whatever its size. A `u8?` is two bytes and
    /// still comes back that way; storing the call's result word over it
    /// replaced the answer with the slot's own address.
    ///
    /// Otherwise a word or less came back as the value, and anything wider as
    /// an address to copy from. The callee loads a whole word for anything up
    /// to 8 bytes, so a narrower slot takes only its own bytes of it: storing
    /// all 8 ran off the end of a 2-byte slot (#611/#633).
    fn land_aggregate_result(
        builder: &mut ClifFunctionBuilder,
        result: Value,
        ss: LocalSlot,
        size: u32,
        through_dst: bool,
    ) {
        if through_dst {
            return;
        }
        match size {
            8 => {
                ss.store(builder, result, 0);
            }
            n if n < 8 => {
                let scratch = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 8, 3), ));
                scratch.store(builder, result, 0);
                let scratch_ptr = scratch.addr(builder, 0);
                Self::copy_aggregate(builder, scratch_ptr, ss, n);
            }
            n => Self::copy_aggregate(builder, result, ss, n),
        }
    }

    /// Write a struct C returned in registers into the `size` bytes at `addr`.
    ///
    /// Each piece goes back at the offset it was classified from. The last
    /// one may cover less than its register: a twelve-byte struct on System V
    /// comes back as two eight-byte pieces, and storing the second whole
    /// would write four bytes past the struct. Those go through a scratch
    /// word and only the bytes that belong to the struct are copied.
    fn store_returned_pieces(
        builder: &mut ClifFunctionBuilder,
        results: &[Value],
        pieces: &[rask_mir::c_call::Piece],
        addr: Value,
        size: u32,
    ) {
        for (piece, &val) in pieces.iter().zip(results) {
            let width = builder.func.dfg.value_type(val).bytes();
            if piece.offset + width <= size {
                builder.ins().store(MemFlags::new(), val, addr, piece.offset as i32);
                continue;
            }
            let scratch = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot, 8, 3,
            )));
            scratch.store(builder, val, 0);
            let from = scratch.addr(builder, 0);
            Self::copy_bytes(builder, from, 0, addr, piece.offset as i32, size.saturating_sub(piece.offset));
        }
    }

    /// The address a call's aggregate answer should be written into.
    ///
    /// The destination local's own slot when it has one, so the copy that used
    /// to follow the call becomes nothing; a scratch slot otherwise. Both sides
    /// of the call decide with `returns_through_dst`, so a caller can never
    /// supply a pointer the callee doesn't expect or leave one out that it does
    /// (#1109).
    fn call_dst_ptr(
        builder: &mut ClifFunctionBuilder,
        dst: Option<&LocalId>,
        ret_ty: &MirType,
        ctx: &CodegenCtx,
    ) -> Value {
        if let Some((ss, _)) = dst.and_then(|d| ctx.stack_slot_map.get(d)) {
            return ss.addr(builder, 0);
        }
        LocalSlot::new(builder, rask_layout::size_of(ret_ty, ctx.target()), rask_layout::align_of(ret_ty, ctx.target()).max(8)).addr(builder, 0)
    }

    /// Does a function returning `ret_ty` hand its answer back through a
    /// destination pointer the caller supplies?
    ///
    /// Anything wider than a machine word used to be returned as *the address
    /// of the callee's own stack slot*, and the caller copied out of it after
    /// `ret`. Nothing normally writes below the stack pointer in that window,
    /// so the bytes were usually still intact and the program was right by
    /// luck; a signal delivered there lands its frame exactly on them, which is
    /// why `t19b_union_method_dispatch.rk` died in about two CI runs in five
    /// and never once locally (#1109).
    ///
    /// The rule lives here and nowhere else. Six places build a signature for a
    /// Rask function — the declaration, the definition, the entry block, the
    /// cleanup block, the call, and the by-hand ones for closures and interface
    /// dispatch — and a caller that disagrees with its callee writes through a
    /// pointer the other side never passed.
    ///
    /// A `T?`, `T or E` or union always is, whatever its size. A wrapper
    /// lives in memory on both sides of the call, so handing it back through
    /// the caller's slot is one copy, where a register would be a load in the
    /// callee and a store in the caller for every small one.
    pub(crate) fn returns_through_dst(ret_ty: &MirType, target: rask_ast::Target) -> bool {
        if matches!(ret_ty, MirType::Void) {
            return false;
        }
        if rask_layout::wrapper_of(ret_ty, target).is_some() {
            return true;
        }
        ret_ty.needs_slot() && rask_layout::size_of(ret_ty, target) > 8
    }

    /// Copy `size` bytes from `src_ptr + src_off` to `dst_ptr + dst_off`.
    /// Delegates to the crate-wide [`copy_bytes`] — see it for why there's
    /// exactly one of these.
    fn copy_bytes(
        builder: &mut ClifFunctionBuilder,
        src_ptr: Value,
        src_off: i32,
        dst_ptr: Value,
        dst_off: i32,
        size: u32,
    ) {
        copy_bytes(builder, src_ptr, src_off, dst_ptr, dst_off, size);
    }

    /// Copy aggregate data from a source pointer into a caller-owned stack slot.
    /// Used after calls that return aggregate types (struct, enum, Result, etc.)
    /// to avoid dangling pointers to callee stack frames.
    fn copy_aggregate(builder: &mut ClifFunctionBuilder, src_ptr: Value, dst_slot: LocalSlot, size: u32) {
        Self::copy_aggregate_at(builder, src_ptr, dst_slot, 0, size);
    }

    /// Copy `size` bytes from `src_ptr` into `dst_slot` starting at `dst_off`.
    fn copy_aggregate_at(
        builder: &mut ClifFunctionBuilder,
        src_ptr: Value,
        dst_slot: LocalSlot,
        dst_off: i32,
        size: u32,
    ) {
        let dst_ptr = dst_slot.addr(builder, 0);
        Self::copy_bytes(builder, src_ptr, 0, dst_ptr, dst_off, size);
    }

    /// Copy `size` bytes from `src_ptr` to `dst_ptr`. Mirror of `copy_aggregate`
    /// but for through-pointer destinations (mutate-params, where the dst's
    /// variable holds an external pointer instead of a stack-slot address).
    fn copy_aggregate_to_ptr(builder: &mut ClifFunctionBuilder, src_ptr: Value, dst_ptr: Value, size: u32) {
        Self::copy_bytes(builder, src_ptr, 0, dst_ptr, 0, size);
    }

    // ─── Option/Result slot constructors ────────────────────────
    // `rask_types::abi` lays the slots out; these write them, and every wrapping
    // site goes through here instead of emitting the stores inline. A tag is
    // one byte at offset 0. A payload sits at the wrapper's own offset, as the
    // side it fills: a scalar at that side's width, an aggregate copied whole.

    /// A wrapper's tag, from a value of any integer width.
    fn store_tag(builder: &mut ClifFunctionBuilder, slot: LocalSlot, tag: Value) {
        let tag = Self::to_tag_width(builder, tag);
        slot.store(builder, tag, crate::layouts::TAG_OFFSET);
    }

    fn tag_const(builder: &mut ClifFunctionBuilder, tag: i64) -> Value {
        builder.ins().iconst(types::I8, tag)
    }

    fn to_tag_width(builder: &mut ClifFunctionBuilder, tag: Value) -> Value {
        match builder.func.dfg.value_type(tag) {
            types::I8 => tag,
            _ => builder.ins().ireduce(types::I8, tag),
        }
    }

    /// Zero a `T or E`'s origin. Ok and C-FFI errors have no Rask origin; a
    /// real one is filled in where the error is built.
    fn zero_result_origin(builder: &mut ClifFunctionBuilder, slot: LocalSlot) {
        let line = builder.ins().iconst(types::I32, 0);
        slot.store(builder, line, crate::layouts::ORIGIN_LINE_OFFSET);
        let file = builder.ins().iconst(types::I64, 0);
        slot.store(builder, file, crate::layouts::ORIGIN_FILE_OFFSET);
    }

    /// The side of `wrapper` a payload fills: `T?`'s `T`, or `T or E`'s `T`
    /// or `E`.
    fn wrapper_arm(wrapper: &MirType, err: bool) -> &MirType {
        match wrapper {
            MirType::Option(inner) => inner,
            MirType::Result { ok, err: e } => if err { e } else { ok },
            other => other,
        }
    }

    /// The `T?` / `T or E` a call's destination holds, if it is one.
    fn dst_wrapper(ctx: &CodegenCtx, dst_id: &LocalId) -> Option<MirType> {
        ctx.locals
            .iter()
            .find(|l| l.id == *dst_id)
            .map(|l| l.ty.clone())
            .filter(|t| rask_layout::wrapper_of(t, ctx.target()).is_some())
    }

    /// Write `payload` into `wrapper`'s payload as `arm`. A scalar is
    /// converted to `arm`'s own type and stored at its width; an aggregate
    /// arrives as its address and is copied whole.
    fn store_payload(
        builder: &mut ClifFunctionBuilder,
        slot: LocalSlot,
        wrapper: &MirType,
        arm: &MirType,
        payload: Value,
        target: rask_ast::Target,
    ) {
        if rask_layout::size_of(arm, target) == 0 {
            return;
        }
        let offset = rask_layout::payload_offset_of(wrapper, target) as i32;
        match mir_to_cranelift_type(arm) {
            Ok(want) if !arm.passed_by_address() => {
                let have = builder.func.dfg.value_type(payload);
                let v = if have == want {
                    payload
                } else {
                    Self::convert_value(builder, payload, have, want, None)
                };
                slot.store(builder, v, offset);
            }
            _ => Self::copy_aggregate_at(builder, payload, slot, offset, rask_layout::size_of(arm, target)),
        }
    }

    /// Ok(payload) into a Result slot.
    fn build_ok(builder: &mut ClifFunctionBuilder, slot: LocalSlot, wrapper: &MirType, payload: Value, target: rask_ast::Target) {
        let tag = Self::tag_const(builder, crate::layouts::TAG_PRESENT);
        Self::store_tag(builder, slot, tag);
        Self::zero_result_origin(builder, slot);
        Self::store_payload(builder, slot, wrapper, Self::wrapper_arm(wrapper, false), payload, target);
    }

    /// Err(scalar) into a Result slot (origin zeroed — no source location here).
    /// A variant's tag in the error enum `dst` carries, found by name so the
    /// order the stdlib declares them in doesn't matter.
    fn err_variant_tag(dst_id: &LocalId, name: &str, ctx: &CodegenCtx) -> Option<i64> {
        let local = ctx.locals.iter().find(|l| l.id == *dst_id)?;
        let MirType::Result { err, .. } = &local.ty else { return None };
        let MirType::Enum(id) = err.as_ref() else { return None };
        let layout = ctx.enum_layouts.get(id.id as usize)?;
        layout.variants.iter().find(|v| v.name == name).map(|v| v.tag as i64)
    }

    /// Which error variant a failed channel status is: EMPTY, CLOSED or
    /// CANCELLED (runtime/rask_runtime.h), each looked up by name.
    fn chan_error_variant(
        builder: &mut ClifFunctionBuilder,
        status: Value,
        dst_id: &LocalId,
        ctx: &CodegenCtx,
    ) -> Value {
        let tag = |name: &str| Self::err_variant_tag(dst_id, name, ctx).unwrap_or(0);
        let mut variant = builder.ins().iconst(types::I64, tag("Closed"));
        for (code, name) in [(RASK_CHAN_EMPTY, "Empty"), (RASK_CHAN_CANCELLED, "Cancelled")] {
            if Self::err_variant_tag(dst_id, name, ctx).is_none() {
                continue;
            }
            let is = builder.ins().icmp_imm(IntCC::Equal, status, code);
            let this = builder.ins().iconst(types::I64, tag(name));
            variant = builder.ins().select(is, this, variant);
        }
        variant
    }

    /// A variant of the error enum on `wrapper`'s err side that carries one
    /// field: its tag, and where that field sits from the start of the wrapper.
    fn err_variant_payload(wrapper: &MirType, name: &str, ctx: &CodegenCtx) -> Option<(i64, u32, u32)> {
        let MirType::Enum(id) = Self::wrapper_arm(wrapper, true) else { return None };
        let layout = ctx.enum_layouts.get(id.id as usize)?;
        let variant = layout.variants.iter().find(|v| v.name == name)?;
        let field = variant.fields.first()?;
        Some((
            variant.tag as i64,
            rask_layout::payload_offset_of(wrapper, ctx.target()) + variant.payload_offset + field.offset,
            field.size,
        ))
    }

    /// Err(payload) into a Result slot, with no origin.
    fn build_err(builder: &mut ClifFunctionBuilder, slot: LocalSlot, wrapper: &MirType, payload: Value, target: rask_ast::Target) {
        let tag = Self::tag_const(builder, crate::layouts::TAG_ABSENT);
        Self::store_tag(builder, slot, tag);
        Self::zero_result_origin(builder, slot);
        Self::store_payload(builder, slot, wrapper, Self::wrapper_arm(wrapper, true), payload, target);
    }

    /// Err(a variant of a fieldless error enum) into a Result slot: the error
    /// is its tag, written at the enum's own tag offset and width.
    fn build_err_variant(
        builder: &mut ClifFunctionBuilder,
        ctx: &CodegenCtx,
        slot: LocalSlot,
        wrapper: &MirType,
        variant: Value,
    ) {
        let tag = Self::tag_const(builder, crate::layouts::TAG_ABSENT);
        Self::store_tag(builder, slot, tag);
        Self::zero_result_origin(builder, slot);
        let (tag_offset, tag_bytes) = match Self::wrapper_arm(wrapper, true) {
            MirType::Enum(id) => ctx
                .enum_layouts
                .get(id.id as usize)
                .map(|l| (l.tag_offset, l.tag_bytes()))
                .unwrap_or((0, 1)),
            _ => (0, 1),
        };
        let width = Self::field_scalar_type(false, tag_bytes);
        let have = builder.func.dfg.value_type(variant);
        let v = if have.bits() > width.bits() {
            builder.ins().ireduce(width, variant)
        } else if have.bits() < width.bits() {
            builder.ins().uextend(width, variant)
        } else {
            variant
        };
        slot.store(builder, v, (rask_layout::payload_offset_of(wrapper, ctx.target()) + tag_offset) as i32);
    }

    /// Some(payload) into an Option slot. An option has no origin fields.
    fn build_some(builder: &mut ClifFunctionBuilder, slot: LocalSlot, wrapper: &MirType, payload: Value, target: rask_ast::Target) {
        let tag = Self::tag_const(builder, crate::layouts::TAG_PRESENT);
        Self::store_tag(builder, slot, tag);
        Self::store_payload(builder, slot, wrapper, Self::wrapper_arm(wrapper, false), payload, target);
    }

    /// none into an Option slot: the tag alone, the payload is dead.
    fn build_none(builder: &mut ClifFunctionBuilder, slot: LocalSlot) {
        let tag = Self::tag_const(builder, crate::layouts::TAG_ABSENT);
        Self::store_tag(builder, slot, tag);
    }

    /// Write the `IoError` payload for a failed string-out-param call.
    ///
    /// `status` is the runtime's `RASK_STROUT_*`: 2 means the input ran out,
    /// anything else non-zero means a real error whose message the runtime put
    /// in `err_ss`. Those become `IoError.UnexpectedEof` and
    /// `IoError.Other(msg)` — the two shapes the interpreter produces.
    ///
    /// Variant tags and the message field's offset come from the destination's
    /// own error layout, so reordering `enum IoError` in stdlib/io.rk can't
    /// silently change what gets built.
    fn build_io_error_payload(
        builder: &mut ClifFunctionBuilder,
        dst_ss: LocalSlot,
        wrapper: &MirType,
        status: Value,
        err_ss: LocalSlot,
        ctx: &CodegenCtx,
    ) {
        let err_layout = match Self::wrapper_arm(wrapper, true) {
            MirType::Enum(id) => ctx.enum_layouts.get(id.id as usize),
            _ => None,
        };
        let (tag_offset, tag_width) = err_layout
            .map(|l| (l.tag_offset, Self::field_scalar_type(false, l.tag_bytes())))
            .unwrap_or((0, types::I8));
        let variant = |name: &str, fallback: i64| -> (i64, u32) {
            err_layout
                .and_then(|l| l.variants.iter().find(|v| v.name == name))
                .map(|v| {
                    let field_off = v.fields.first().map(|f| f.offset).unwrap_or(0);
                    (v.tag as i64, v.payload_offset + field_off)
                })
                .unwrap_or((fallback, 8))
        };
        let (other_tag, msg_offset) = variant("Other", 7);
        let (eof_tag, _) = variant("UnexpectedEof", io_error_unexpected_eof());
        let payload = rask_layout::payload_offset_of(wrapper, ctx.target());
        let tag_at = (payload + tag_offset) as i32;

        let eof_block = builder.create_block();
        let other_block = builder.create_block();
        let done_block = builder.create_block();

        let eof_code = builder.ins().iconst(types::I64, RASK_STROUT_EOF);
        let is_eof = builder.ins().icmp(IntCC::Equal, status, eof_code);
        builder.ins().brif(is_eof, eof_block, &[], other_block, &[]);

        builder.switch_to_block(eof_block);
        builder.seal_block(eof_block);
        let v = builder.ins().iconst(tag_width, eof_tag);
        dst_ss.store(builder, v, tag_at);
        builder.ins().jump(done_block, &[]);

        builder.switch_to_block(other_block);
        builder.seal_block(other_block);
        let v = builder.ins().iconst(tag_width, other_tag);
        dst_ss.store(builder, v, tag_at);
        let src = err_ss.addr(builder, 0);
        let dst_addr = dst_ss.addr(builder, 0);
        Self::copy_bytes(
            builder, src, 0, dst_addr,
            (payload + msg_offset) as i32,
            crate::layouts::STRING_SIZE as u32,
        );
        builder.ins().jump(done_block, &[]);

        builder.switch_to_block(done_block);
        builder.seal_block(done_block);
    }

    /// Assemble a `T or JoinError` from what the runtime reported.
    ///
    /// `outcome` is RASK_JOIN_OK / _PANICKED; `value_ss` holds the
    /// task's return value and `msg_ss` a 16-byte RaskStr (empty unless it
    /// panicked). The JoinError variant tags and its message field's offset come
    /// from the destination's own error layout, so renaming or reordering the
    /// enum in stdlib/async.rk doesn't silently change what gets built.
    /// What one container element owns, and where. `None` means "leave the
    /// elements alone".
    fn element_owned_offsets(elem: Option<&MirType>, ctx: &CodegenCtx) -> Option<Vec<i32>> {
        crate::elem_offsets::owned_offsets(elem?, ctx.shapes())
    }

    /// The offsets as read-only data, one object per distinct list.
    fn element_offsets_global(
        builder: &mut ClifFunctionBuilder,
        offsets: &[i32],
        ctx: &CodegenCtx,
    ) -> Option<Value> {
        // `None` when nothing declared this list. The caller hands over the
        // null map then, count and all: a null pointer with a count of two
        // is what made a decoded `Vec` of structs keep everything its elements
        // held (#1528).
        let gv = ctx.element_offset_globals.get(offsets)?;
        Some(builder.ins().global_value(types::I64, *gv))
    }

    /// How deep to look for a string inside a type before giving up.
    ///
    /// A recursive type reaches MIR through a pointer, which this walk doesn't
    /// follow, so the bound is only there so a pathological nesting can't turn
    /// a compile into a hang.
    const RC_WALK_DEPTH: u32 = 8;

    /// Does this type hold a string anywhere inside it?
    ///
    /// Asked first so the common aggregate — no strings at all — costs nothing
    /// and doesn't grow blocks for a tag branch that would release nothing.
    fn holds_string_mir(ty: &MirType, ctx: &CodegenCtx, depth: u32) -> bool {
        if depth > Self::RC_WALK_DEPTH {
            return false;
        }
        match ty {
            MirType::Buffer => true,
            // A container owns its byte store whatever the elements are.
            MirType::Container(_) => true,
            // A block is the slot's whatever is in it. Storing one in an aggregate
            // moves it in (mem.heap/HP4), so the aggregate gives it back.
            MirType::Heap(_) => true,
            // A box moved into a field is the aggregate's: the block, and the
            // value's own contents through the vtable. Left out, a struct whose
            // only owning field was an `any Interface` was skipped by the whole
            // walk and the box leaked (#1149's field case).
            MirType::InterfaceObject { .. } => true,
            // A closure in a slot is the aggregate's too. The frame frees one
            // it holds by name (`ClosureDrop`) and a container frees one it
            // holds as an element (#1149); behind a tag, at a tuple offset or
            // inside a box it was neither, so it leaked (#1253).
            MirType::FuncPtr(_) => true,
            MirType::Option(inner) => Self::holds_string_mir(inner, ctx, depth + 1),
            MirType::Result { ok, err } => {
                Self::holds_string_mir(ok, ctx, depth + 1)
                    || Self::holds_string_mir(err, ctx, depth + 1)
            }
            MirType::Union(members) => members.iter().any(|m| Self::holds_string_mir(m, ctx, depth + 1)),
            MirType::Struct(id) => ctx.struct_layouts.get(id.id as usize).is_some_and(|l| {
                l.fields
                    .iter()
                    .zip(ctx.field_types.struct_fields(id.id))
                    .any(|(f, ty)| Self::field_owns(&f.ty, ty, ctx, depth + 1))
            }),
            MirType::Enum(id) => ctx.enum_layouts.get(id.id as usize).is_some_and(|l| {
                l.variants.iter().enumerate().any(|(i, v)| {
                    v.fields
                        .iter()
                        .zip(ctx.field_types.variant_fields(id.id, i))
                        .any(|(f, ty)| Self::field_owns(&f.ty, ty, ctx, depth + 1))
                })
            }),
            MirType::Tuple(elems) => {
                elems.iter().any(|e| Self::holds_string_mir(e, ctx, depth + 1))
            }
            MirType::Array { elem, .. } => Self::holds_string_mir(elem, ctx, depth + 1),
            _ => false,
        }
    }

    /// What frees a container MIR named as one. The type-name route
    /// (`container_free_for`) reads a field's declared type; this one reads a
    /// local's full type, where the kind travels in the MIR type instead.
    fn container_free_for_kind(kind: ContainerKind) -> &'static str {
        match kind {
            ContainerKind::Vec => "rask_vec_free",
            ContainerKind::Map => "rask_map_free",
            ContainerKind::Rack(_) => "rask_rack_free",
            ContainerKind::Handle(release) => release,
        }
    }

    /// Emit `rask_string_free` for every string `ty` holds at `base + offset`.
    fn release_strings_mir(
        builder: &mut ClifFunctionBuilder,
        base: Value,
        offset: i32,
        ty: &MirType,
        ctx: &CodegenCtx,
        depth: u32,
    ) -> CodegenResult<()> {
        if depth > Self::RC_WALK_DEPTH || !Self::holds_string_mir(ty, ctx, 0) {
            return Ok(());
        }
        match ty {
            MirType::Buffer => Self::emit_string_release(builder, base, offset, ctx),
            // The slot holds the handle; the release loads it and frees what it
            // points at, elements and all.
            MirType::Container(kind) => Self::emit_container_release(
                builder, base, offset, Self::container_free_for_kind(*kind), ctx,
            ),
            // The runtime walks the block with the descriptor of its payload:
            // a recursive payload restarts the list against each block, where
            // an inline walk stops at its depth bound and leaks the rest of a
            // long list (#1202, #2227). It frees the block, and a null slot
            // (an aggregate a panic caught half built) is a no-op there.
            MirType::Heap(payload) => Self::emit_heap_release(builder, base, offset, payload, ctx),
            // The slot *is* the `[data, vtable]` fat pointer. The runtime's own
            // entry walker reads both words and the vtable's release hook, so
            // hand it the slot rather than repeating that here — and the hook
            // is what makes this different from `InterfaceDrop`, which frees the
            // block and leaves the contents to the frame (#1144).
            MirType::InterfaceObject { .. } => Self::emit_boxed_field_release(builder, base, offset, ctx),
            // The slot holds the block's address and the block describes
            // itself — `rask_closure_free` reads its size and its
            // environment-drop glue out of the header words, so releasing one
            // needs nothing type-specific. Null is a no-op there, which is what
            // a niche `none` reads as.
            //
            // Only a *heap* closure ever reaches a slot: the escape analysis
            // makes a store to memory heap-allocate the environment
            // (`closures::find_escaping_closures`), so there is no stack
            // address to hand the runtime here.
            MirType::FuncPtr(_) => {
                Self::emit_container_release(builder, base, offset, "rask_closure_free", ctx)
            }
            MirType::Option(inner) => Self::release_tagged(
                builder, base, offset, rask_layout::payload_offset_of(ty, ctx.target()) as i32, ctx,
                |b, p, ctx| Self::release_strings_mir(b, p, 0, inner, ctx, depth + 1),
            ),
            // Tag 0 is the good side for both shapes; 1 is `none` / the error.
            MirType::Result { ok, err } => {
                let ok = ok.clone();
                let err = err.clone();
                Self::release_either(
                    builder, base, offset, rask_layout::payload_offset_of(ty, ctx.target()) as i32, ctx,
                    |b, p, ctx| Self::release_strings_mir(b, p, 0, &ok, ctx, depth + 1),
                    |b, p, ctx| Self::release_strings_mir(b, p, 0, &err, ctx, depth + 1),
                )
            }
            MirType::Union(members) => {
                let payload = rask_layout::payload_offset_of(ty, ctx.target()) as i32;
                Self::release_union(builder, base, offset, payload, members, ctx, depth)
            }
            MirType::Struct(id) => {
                let Some(layout) = ctx.struct_layouts.get(id.id as usize) else { return Ok(()) };
                let fields: Vec<_> = layout
                    .fields
                    .iter()
                    .zip(ctx.field_types.struct_fields(id.id))
                    .map(|(f, ty)| (f.offset as i32, ty.clone(), f.ty.clone()))
                    .collect();
                for (field_offset, field_ty, declared) in fields {
                    Self::release_field(
                        builder, base, offset + field_offset, &field_ty, &declared, ctx, depth + 1,
                    )?;
                }
                Ok(())
            }
            MirType::Enum(id) => Self::release_enum_variants(builder, base, offset, *id, ctx, depth),
            // Elements at their natural offsets, the same packing the tuple
            // literal lowering and `emit_field_eq_mir` use.
            MirType::Tuple(elems) => {
                let elems = elems.clone();
                for (e, at) in elems.iter().zip(rask_layout::tuple_offsets(&elems, ctx.target())) {
                    Self::release_strings_mir(
                        builder, base, offset + at as i32, e, ctx, depth + 1,
                    )?;
                }
                Ok(())
            }
            MirType::Array { elem, len } => {
                let (elem, len) = ((**elem).clone(), *len);
                let stride = rask_layout::size_of(&elem, ctx.target()) as i32;
                for i in 0..len as i32 {
                    Self::release_strings_mir(
                        builder, base, offset + i * stride, &elem, ctx, depth + 1,
                    )?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn emit_string_release(
        builder: &mut ClifFunctionBuilder,
        base: Value,
        offset: i32,
        ctx: &CodegenCtx,
    ) -> CodegenResult<()> {
        let free_ref = ctx
            .func_refs
            .get("rask_string_free")
            .ok_or_else(|| CodegenError::FunctionNotFound("rask_string_free".to_string()))?;
        let addr = if offset == 0 {
            base
        } else {
            builder.ins().iadd_imm(base, offset as i64)
        };
        builder.ins().call(*free_ref, &[addr]);
        Ok(())
    }

    /// Free the container whose handle sits at `base + offset`.
    ///
    /// The slot holds the handle, so this loads it and passes the pointer —
    /// where a string's slot *is* the header and its release takes the address.
    /// Release the box a slot holds: the block, and the value's own contents
    /// through the vtable's hook.
    ///
    /// That hook is what separates this from `InterfaceDrop`, which frees the block
    /// and leaves the contents to the frame — a box built for a *call* borrows
    /// its value, and one moved into a field or an element owns it (#1144).
    /// A `Heap<T>` field: hand the slot and the type's descriptor to the
    /// runtime walker, which releases what the block holds and then frees it.
    ///
    /// Through the runtime rather than inline, because the block holds a `T`
    /// and `T` may be the type that holds the block — `Cons(i64, Heap<List>)`.
    /// An inline walk can't express "and now do this again", which is why this
    /// one stops at pointers and carries a depth cap; the descriptor says
    /// `SELF` and the runtime starts its list over (#1202).
    ///
    /// Nothing emitted when the descriptor won't build or wasn't registered as
    /// data. That leaks, which is this file's answer everywhere it can't
    /// describe something exactly.
    fn emit_heap_release(
        builder: &mut ClifFunctionBuilder,
        base: Value,
        offset: i32,
        payload: &MirType,
        ctx: &CodegenCtx,
    ) -> CodegenResult<()> {
        let desc = crate::elem_offsets::heap_block_descriptor(payload, ctx.shapes()).ok_or_else(|| {
            CodegenError::UnsupportedFeature(format!("releasing a `Heap` of {payload:?}: its payload nests too deep to describe"))
        })?;
        let release = ctx
            .func_refs
            .get("rask_heap_field_release")
            .ok_or_else(|| CodegenError::FunctionNotFound("rask_heap_field_release".to_string()))?;
        let slot = builder.ins().iadd_imm(base, offset as i64);
        // A scalar payload describes nothing inside the block. The block is
        // still the slot's, so the call still happens, with no list.
        let (entries, count) = match ctx.element_offset_globals.get(&desc) {
            Some(gv) => (
                builder.ins().global_value(types::I64, *gv),
                builder.ins().iconst(types::I64, desc.len() as i64),
            ),
            None if desc.is_empty() => (builder.ins().iconst(types::I64, 0), builder.ins().iconst(types::I64, 0)),
            None => {
                return Err(CodegenError::UnsupportedFeature(format!(
                    "no descriptor registered for a `Heap` of {payload:?}"
                )))
            }
        };
        builder.ins().call(*release, &[slot, entries, count]);
        Ok(())
    }

    fn emit_boxed_field_release(
        builder: &mut ClifFunctionBuilder,
        base: Value,
        offset: i32,
        ctx: &CodegenCtx,
    ) -> CodegenResult<()> {
        let slot = builder.ins().iadd_imm(base, offset as i64);
        let entry = builder
            .ins()
            .iconst(types::I32, crate::elem_offsets::TRAITBOX_AT_ZERO as i64);
        let release = ctx
            .func_refs
            .get("rask_owned_release")
            .ok_or_else(|| CodegenError::FunctionNotFound("rask_owned_release".to_string()))?;
        builder.ins().call(*release, &[slot, entry]);
        Ok(())
    }

    fn emit_container_release(
        builder: &mut ClifFunctionBuilder,
        base: Value,
        offset: i32,
        free_fn: &str,
        ctx: &CodegenCtx,
    ) -> CodegenResult<()> {
        let free_ref = ctx
            .func_refs
            .get(free_fn)
            .ok_or_else(|| CodegenError::FunctionNotFound(free_fn.to_string()))?;
        let handle = builder.ins().load(
            cranelift_codegen::ir::types::I64,
            cranelift_codegen::ir::MemFlags::new(),
            base,
            offset,
        );
        builder.ins().call(*free_ref, &[handle]);
        Ok(())
    }

    /// Run `body` on the payload only when the tag says the payload is there.
    fn release_tagged(
        builder: &mut ClifFunctionBuilder,
        base: Value,
        offset: i32,
        payload_offset: i32,
        ctx: &CodegenCtx,
        body: impl FnOnce(&mut ClifFunctionBuilder, Value, &CodegenCtx) -> CodegenResult<()>,
    ) -> CodegenResult<()> {
        let tag = builder.ins().load(
            types::I8,
            MemFlags::new(),
            base,
            offset + crate::layouts::TAG_OFFSET,
        );
        let present = builder.create_block();
        let done = builder.create_block();
        let is_present = builder.ins().icmp_imm(IntCC::Equal, tag, crate::layouts::TAG_PRESENT);
        builder.ins().brif(is_present, present, &[], done, &[]);

        builder.switch_to_block(present);
        builder.seal_block(present);
        let payload = builder.ins().iadd_imm(base, (offset + payload_offset) as i64);
        body(builder, payload, ctx)?;
        builder.ins().jump(done, &[]);

        builder.switch_to_block(done);
        builder.seal_block(done);
        Ok(())
    }

    /// A union: the tag is the member's index, and every member shares the
    /// payload offset. One comparison per member that holds something.
    fn release_union(
        builder: &mut ClifFunctionBuilder,
        base: Value,
        offset: i32,
        payload_offset: i32,
        members: &[MirType],
        ctx: &CodegenCtx,
        depth: u32,
    ) -> CodegenResult<()> {
        let owning: Vec<(i64, MirType)> = members
            .iter()
            .enumerate()
            .filter(|(_, m)| Self::holds_string_mir(m, ctx, depth + 1))
            .map(|(i, m)| (i as i64, m.clone()))
            .collect();
        if owning.is_empty() {
            return Ok(());
        }
        let tag = builder.ins().load(types::I8, MemFlags::new(), base, offset + crate::layouts::TAG_OFFSET);
        let done = builder.create_block();
        for (index, member) in owning {
            let hit = builder.create_block();
            let next = builder.create_block();
            let is = builder.ins().icmp_imm(IntCC::Equal, tag, index);
            builder.ins().brif(is, hit, &[], next, &[]);

            builder.switch_to_block(hit);
            builder.seal_block(hit);
            let payload = builder.ins().iadd_imm(base, (offset + payload_offset) as i64);
            Self::release_strings_mir(builder, payload, 0, &member, ctx, depth + 1)?;
            builder.ins().jump(done, &[]);

            builder.switch_to_block(next);
            builder.seal_block(next);
        }
        builder.ins().jump(done, &[]);
        builder.switch_to_block(done);
        builder.seal_block(done);
        Ok(())
    }

    /// The same, for a shape where both sides can hold a string.
    fn release_either(
        builder: &mut ClifFunctionBuilder,
        base: Value,
        offset: i32,
        payload_offset: i32,
        ctx: &CodegenCtx,
        on_ok: impl FnOnce(&mut ClifFunctionBuilder, Value, &CodegenCtx) -> CodegenResult<()>,
        on_err: impl FnOnce(&mut ClifFunctionBuilder, Value, &CodegenCtx) -> CodegenResult<()>,
    ) -> CodegenResult<()> {
        let tag = builder.ins().load(
            types::I8,
            MemFlags::new(),
            base,
            offset + crate::layouts::TAG_OFFSET,
        );
        let ok_block = builder.create_block();
        let err_block = builder.create_block();
        let done = builder.create_block();
        let is_ok = builder.ins().icmp_imm(IntCC::Equal, tag, crate::layouts::TAG_PRESENT);
        builder.ins().brif(is_ok, ok_block, &[], err_block, &[]);

        builder.switch_to_block(ok_block);
        builder.seal_block(ok_block);
        let payload = builder.ins().iadd_imm(base, (offset + payload_offset) as i64);
        on_ok(builder, payload, ctx)?;
        builder.ins().jump(done, &[]);

        builder.switch_to_block(err_block);
        builder.seal_block(err_block);
        let payload = builder.ins().iadd_imm(base, (offset + payload_offset) as i64);
        on_err(builder, payload, ctx)?;
        builder.ins().jump(done, &[]);

        builder.switch_to_block(done);
        builder.seal_block(done);
        Ok(())
    }

    /// One tag comparison per variant that actually holds a string.
    /// Does a field of declared type `declared` and MIR type `ty` own
    /// anything? A runtime handle — a `Shared`, an `Atomic`, a `File` — is a
    /// bare pointer to MIR, and only its declared type says it has a free.
    fn field_owns(declared: &RaskType, ty: &MirType, ctx: &CodegenCtx, depth: u32) -> bool {
        crate::drop_fields::container_free_for(declared, ctx.type_names, ctx.handle_releases).is_some()
            || Self::holds_string_mir(ty, ctx, depth)
    }

    /// Release what one field of a struct or a variant holds.
    ///
    /// A runtime handle is freed by what its declared type names: MIR sees a
    /// bare pointer there.
    ///
    fn release_field(
        builder: &mut ClifFunctionBuilder,
        base: Value,
        offset: i32,
        ty: &MirType,
        declared: &RaskType,
        ctx: &CodegenCtx,
        depth: u32,
    ) -> CodegenResult<()> {
        if let Some(free_fn) = crate::drop_fields::container_free_for(declared, ctx.type_names, ctx.handle_releases) {
            return Self::emit_container_release(builder, base, offset, free_fn, ctx);
        }
        Self::release_strings_mir(builder, base, offset, ty, ctx, depth)
    }

    fn release_enum_variants(
        builder: &mut ClifFunctionBuilder,
        base: Value,
        offset: i32,
        id: rask_mir::EnumLayoutId,
        ctx: &CodegenCtx,
        depth: u32,
    ) -> CodegenResult<()> {
        let Some(layout) = ctx.enum_layouts.get(id.id as usize) else { return Ok(()) };
        let tag_offset = layout.tag_offset as i32;
        let tag_size = layout.tag_bytes();
        let tag_ty = match tag_size {
            2 => types::I16,
            4 => types::I32,
            8 => types::I64,
            _ => types::I8,
        };
        // Snapshot first: emitting reborrows the builder, and the layout lives
        // in `ctx`.
        let arms: Vec<(u64, Vec<(i32, MirType, RaskType)>)> = layout
            .variants
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let tys = ctx.field_types.variant_fields(id.id, i);
                (
                    v.tag,
                    v.fields
                        .iter()
                        .zip(tys)
                        .map(|(f, ty)| ((v.payload_offset + f.offset) as i32, ty.clone(), f.ty.clone()))
                        .collect::<Vec<_>>(),
                )
            })
            .filter(|(_, fields)| fields.iter().any(|(_, ty, declared)| Self::field_owns(declared, ty, ctx, 0)))
            .collect();
        if arms.is_empty() {
            return Ok(());
        }

        let tag = builder
            .ins()
            .load(tag_ty, MemFlags::new(), base, offset + tag_offset);
        let tag = if tag_ty == types::I64 {
            tag
        } else {
            builder.ins().uextend(types::I64, tag)
        };

        for (want, fields) in arms {
            let hit = builder.create_block();
            let next = builder.create_block();
            let want_v = builder.ins().iconst(types::I64, want as i64);
            let is_hit = builder.ins().icmp(IntCC::Equal, tag, want_v);
            builder.ins().brif(is_hit, hit, &[], next, &[]);

            builder.switch_to_block(hit);
            builder.seal_block(hit);
            for (field_offset, field_ty, declared) in fields {
                Self::release_field(
                    builder, base, offset + field_offset, &field_ty, &declared, ctx, depth + 1,
                )?;
            }
            builder.ins().jump(next, &[]);

            builder.switch_to_block(next);
            builder.seal_block(next);
        }
        Ok(())
    }

    fn build_join_result(
        builder: &mut ClifFunctionBuilder,
        dst_ss: LocalSlot,
        outcome: Value,
        value_ss: LocalSlot,
        msg_ss: LocalSlot,
        dst_id: &LocalId,
        ctx: &CodegenCtx,
    ) {
        let Some(wrapper) = Self::dst_wrapper(ctx, dst_id) else { return };
        let ok_ty = Self::wrapper_arm(&wrapper, false).clone();
        let err_layout = match Self::wrapper_arm(&wrapper, true) {
            MirType::Enum(id) => ctx.enum_layouts.get(id.id as usize),
            _ => None,
        };
        let (tag_offset, tag_width) = err_layout
            .map(|l| (l.tag_offset, Self::field_scalar_type(false, l.tag_bytes())))
            .unwrap_or((0, types::I8));
        let variant = |name: &str, fallback: i64| -> (i64, u32) {
            err_layout
                .and_then(|l| l.variants.iter().find(|v| v.name == name))
                .map(|v| {
                    let field_off = v.fields.first().map(|f| f.offset).unwrap_or(0);
                    (v.tag as i64, v.payload_offset + field_off)
                })
                .unwrap_or((fallback, 8))
        };
        let (panicked_tag, msg_offset) = variant("Panicked", 0);
        let payload = rask_layout::payload_offset_of(&wrapper, ctx.target());

        let ok_block = builder.create_block();
        let fail_block = builder.create_block();
        let merge_block = builder.create_block();

        let ok_code = builder.ins().iconst(types::I64, RASK_JOIN_OK);
        let is_ok = builder.ins().icmp(IntCC::Equal, outcome, ok_code);
        builder.ins().brif(is_ok, ok_block, &[], fail_block, &[]);

        builder.switch_to_block(ok_block);
        builder.seal_block(ok_block);
        // Whether the task boxed its answer. The same question the task side
        // asks when it decides to box — one predicate, so the two can't drift.
        // A float is boxed even though it fits a word: it comes back in a float
        // register, and the runtime's result slot is an `int64_t` (#963).
        if rask_mir::spawn_payload_is_boxed(&ok_ty, ctx.target()) {
            // The task handed back an address. Copy through it — nothing in the
            // slot survives the callee otherwise — and then free it: joining
            // takes ownership of the box, which `rask_handle_join` transfers by
            // clearing the task's own reference. Without the free this leaked
            // one allocation per task, about 80 bytes, which no assertion can
            // see (#963).
            let src = value_ss.load(builder, types::I64, 0);
            if ok_ty.passed_by_address() || rask_layout::size_of(&ok_ty, ctx.target()) == 0 {
                Self::build_wrapped_aggregate(builder, dst_ss, &wrapper, false, src, ctx.target());
            } else {
                let want = mir_to_cranelift_type(&ok_ty).unwrap_or(types::I64);
                let v = builder.ins().load(want, MemFlags::new(), src, 0);
                Self::build_ok(builder, dst_ss, &wrapper, v, ctx.target());
            }
            if let Some(free_ref) = ctx.func_refs.get("rask_free") {
                builder.ins().call(*free_ref, &[src]);
            }
        } else {
            let load_ty = mir_to_cranelift_type(&ok_ty).unwrap_or(types::I64);
            let value = value_ss.load(builder, load_ty, 0);
            Self::build_ok(builder, dst_ss, &wrapper, value, ctx.target());
        }
        builder.ins().jump(merge_block, &[]);

        // The only way a join fails is a panic: JoinError.Panicked(msg).
        builder.switch_to_block(fail_block);
        builder.seal_block(fail_block);
        let tag = Self::tag_const(builder, crate::layouts::TAG_ABSENT);
        Self::store_tag(builder, dst_ss, tag);
        Self::zero_result_origin(builder, dst_ss);
        let v = builder.ins().iconst(tag_width, panicked_tag);
        dst_ss.store(builder, v, (payload + tag_offset) as i32);
        let src = msg_ss.addr(builder, 0);
        let dst_addr = dst_ss.addr(builder, 0);
        Self::copy_bytes(
            builder, src, 0, dst_addr,
            (payload + msg_offset) as i32,
            crate::layouts::STRING_SIZE as u32,
        );
        builder.ins().jump(merge_block, &[]);

        builder.switch_to_block(merge_block);
        builder.seal_block(merge_block);
    }

    /// Wrap an aggregate payload, copied from `src_ptr`, into a `T?` or
    /// `T or E` slot. `absent` picks the Err/none tag over the Ok/Some one.
    fn build_wrapped_aggregate(
        builder: &mut ClifFunctionBuilder,
        slot: LocalSlot,
        wrapper: &MirType,
        absent: bool,
        src_ptr: Value,
        target: rask_ast::Target,
    ) {
        let tag = if absent { crate::layouts::TAG_ABSENT } else { crate::layouts::TAG_PRESENT };
        let tag = Self::tag_const(builder, tag);
        Self::store_tag(builder, slot, tag);
        if matches!(wrapper, MirType::Result { .. }) {
            Self::zero_result_origin(builder, slot);
        }
        let arm = Self::wrapper_arm(wrapper, absent);
        Self::copy_aggregate_at(builder, src_ptr, slot, rask_layout::payload_offset_of(wrapper, target) as i32, rask_layout::size_of(arm, target));
    }

    /// For C functions that return a negative number to fail: negative →
    /// `none`, otherwise `some(value)`. fs_open/fs_create return NULL (0) for
    /// errors instead, and are handled separately.
    fn wrap_option_into_slot(
        builder: &mut ClifFunctionBuilder,
        value: Value,
        dst_slot: LocalSlot,
        wrapper: &MirType,
        target: rask_ast::Target,
    ) {
        let zero = builder.ins().iconst(types::I64, 0);
        let is_none = builder.ins().icmp(IntCC::SignedLessThan, value, zero);
        Self::store_tag(builder, dst_slot, is_none);
        Self::store_payload(builder, dst_slot, wrapper, Self::wrapper_arm(wrapper, false), value, target);
    }

    /// Negative scalar → Err carrying it, otherwise Ok. Both sides of these
    /// results are the same integer.
    fn wrap_result_into_slot(
        builder: &mut ClifFunctionBuilder,
        value: Value,
        dst_slot: LocalSlot,
        wrapper: &MirType,
        target: rask_ast::Target,
    ) {
        let zero = builder.ins().iconst(types::I64, 0);
        let is_err = builder.ins().icmp(IntCC::SignedLessThan, value, zero);
        Self::store_tag(builder, dst_slot, is_err);
        Self::zero_result_origin(builder, dst_slot);
        Self::store_payload(builder, dst_slot, wrapper, Self::wrapper_arm(wrapper, false), value, target);
    }

    /// Spill a scalar the runtime takes by address into a slot of its own,
    /// at `want`'s type and width — the argument's MIR type, which MIR has
    /// already made the container slot's (`as_slot_value`). The register
    /// value can be wider: every runtime-call argument is widened to a word
    /// on the way in, and storing that word would hand an f32 slot a double
    /// and a one-byte slot eight bytes.
    fn value_to_ptr(builder: &mut ClifFunctionBuilder, val: Value, want: Option<Type>) -> Value {
        let have = builder.func.dfg.value_type(val);
        let want = want.unwrap_or(have);
        let stored = if have == want {
            val
        } else {
            Self::convert_value(builder, val, have, want, None)
        };
        let ss = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot, want.bytes(), 4,
        )));
        ss.store(builder, stored, 0);
        ss.addr(builder, 0)
    }

    /// Spill argument `index` with `value_to_ptr`, at the argument's own type.
    /// Append a type's owned-entry map as two arguments: how many entries,
    /// then the address of a stack copy of them (null when there are none).
    fn push_owned_map(builder: &mut ClifFunctionBuilder, args: &mut Vec<Value>, ty: Option<MirType>, ctx: &CodegenCtx) {
        let owned = ty
            .and_then(|t| crate::elem_offsets::owned_offsets(&t, ctx.shapes()))
            .unwrap_or_default();
        args.push(builder.ins().iconst(types::I64, owned.len() as i64));
        if owned.is_empty() {
            args.push(builder.ins().iconst(types::I64, 0));
            return;
        }
        let ss = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot, (owned.len() * 4) as u32, 0,
        )));
        for (i, entry) in owned.iter().enumerate() {
            let e = builder.ins().iconst(types::I32, *entry as i64);
            ss.store(builder, e, (i * 4) as i32);
        }
        args.push(ss.addr(builder, 0));
    }

    fn spill_arg(
        builder: &mut ClifFunctionBuilder,
        args: &mut [Value],
        mir_args: &[MirOperand],
        index: usize,
        locals: &[rask_mir::MirLocal],
    ) {
        let want = mir_args
            .get(index)
            .and_then(|op| Self::operand_mir_type(op, locals))
            .and_then(|ty| mir_to_cranelift_type(&ty).ok());
        args[index] = Self::value_to_ptr(builder, args[index], want);
    }

    /// Read a scalar out of a runtime container's slot, which holds it at its
    /// own type.
    fn load_scalar_slot(builder: &mut ClifFunctionBuilder, ptr: Value, want: Type) -> Value {
        builder.ins().load(want, MemFlags::new(), ptr, 0)
    }

    /// Check if MIR arg at `index` is a string type.
    fn is_string_arg(mir_args: &[MirOperand], index: usize, locals: &[rask_mir::MirLocal]) -> bool {
        match mir_args.get(index) {
            Some(MirOperand::Local(id)) => locals
                .iter()
                .find(|l| l.id == *id)
                .map(|l| l.ty == MirType::Buffer)
                .unwrap_or(false),
            Some(MirOperand::Constant(c)) => c.static_buffer().is_some(),
            _ => false,
        }
    }

    /// MIR arg already lives behind a pointer — its i64 value is a pointer to
    /// the data, not the data itself (`MirType::passed_by_address`). This and
    /// the two destination checks below spelled out their own lists, which
    /// left fixed arrays out: `v.push([3, 4])` handed the runtime the array's
    /// bytes as an address and `v[0]` loaded a word where the array belonged
    /// (#1450).
    fn is_by_ptr_arg(mir_args: &[MirOperand], index: usize, locals: &[rask_mir::MirLocal]) -> bool {
        match mir_args.get(index) {
            Some(MirOperand::Local(id)) => locals
                .iter()
                .find(|l| l.id == *id)
                .map(|l| l.ty.passed_by_address())
                .unwrap_or(false),
            Some(MirOperand::Constant(c)) => c.static_buffer().is_some(),
            _ => false,
        }
    }

    /// Destination that owns storage the callee should write into directly —
    /// anything wider than a word, or with its own layout.
    fn is_aggregate_dst(dst: Option<&LocalId>, ctx: &CodegenCtx) -> bool {
        dst.and_then(|id| ctx.locals.iter().find(|l| l.id == *id))
            .map(|l| l.ty.passed_by_address())
            .unwrap_or(false)
    }

    /// Wrap args[index] as a pointer unless it's already a pointer to data
    /// (string, struct, enum, tuple, option, result, etc.).
    fn wrap_arg_as_ptr(
        builder: &mut ClifFunctionBuilder,
        args: &mut Vec<Value>,
        mir_args: &[MirOperand],
        index: usize,
        locals: &[rask_mir::MirLocal],
    ) {
        if args.len() > index && !Self::is_by_ptr_arg(mir_args, index, locals) {
            Self::spill_arg(builder, args, mir_args, index, locals);
        }
    }

    /// Add out-param for pop/remove-style calls. Returns StringOutParam for string
    /// destinations, PopOutParam otherwise.
    fn append_out_param(
        builder: &mut ClifFunctionBuilder,
        args: &mut Vec<Value>,
        dst: Option<&LocalId>,
        ctx: &CodegenCtx,
    ) -> CallAdapt {
        // Any aggregate destination, not just a string: `Vec.remove` on a
        // `Vec<Pair>` was handed an 8-byte scratch slot, so the struct came back
        // with only its first word and every field after that read as zero.
        // The destination's own slot is the right target — it's already the
        // right size, and writing into it directly skips a copy.
        if Self::is_aggregate_dst(dst, ctx) {
            let fallback_size = dst
                .and_then(|id| ctx.locals.iter().find(|l| l.id == *id))
                .map(|l| rask_layout::size_of(&l.ty, ctx.target()).max(16))
                .unwrap_or(16);
            let ss = dst
                .and_then(|id| ctx.stack_slot_map.get(id))
                .map(|(ss, _)| *ss)
                .unwrap_or_else(|| LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot, fallback_size, 0,
                ))));
            let addr = ss.addr(builder, 0);
            args.push(addr);
            CallAdapt::StringOutParam(ss)
        } else {
            // A scalar, as wide as the destination it becomes.
            let size = dst
                .and_then(|id| ctx.locals.iter().find(|l| l.id == *id))
                .map(|l| rask_layout::size_of(&l.ty, ctx.target()).max(1))
                .unwrap_or(8);
            let ss = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot, size, 4,
            )));
            let addr = ss.addr(builder, 0);
            args.push(addr);
            CallAdapt::PopOutParam(ss)
        }
    }

    /// Deref result, but copy through dst's slot for aggregate destinations
    /// (string, struct, tuple, ...). The collection holds the data inline; the
    /// runtime returns a pointer into that storage which we must copy into the
    /// caller's slot before the collection moves.
    fn deref_or_string(dst: Option<&LocalId>, ctx: &CodegenCtx) -> CallAdapt {
        let is_aggregate = dst
            .and_then(|id| ctx.locals.iter().find(|l| l.id == *id))
            .map(|l| l.ty.passed_by_address())
            .unwrap_or(false);
        if is_aggregate { CallAdapt::DerefStringElement } else { CallAdapt::DerefResult }
    }

    /// Where the argument's value holds edges, as (kind, byte offset) pairs.
    ///
    /// This is the whole descriptor the rack needs: `insert` walks it to record
    /// the edges a node literal already carries, `delete` walks it to drop the
    /// edges the dying node holds, and `snapshot` walks it to re-point them at
    /// the copy. Lowering decides what counts (`rask_mir::link_slots`); this
    /// only reads it off.
    fn link_field_descriptor(
        mir_args: &[MirOperand],
        arg_index: usize,
        ctx: &CodegenCtx,
    ) -> Vec<(i32, u32)> {
        let Some(MirOperand::Local(arg_id)) = mir_args.get(arg_index) else { return Vec::new() };
        let Some(local) = ctx.locals.iter().find(|l| l.id == *arg_id) else { return Vec::new() };
        rask_mir::link_slots(&local.ty, ctx.field_types)
            .into_iter()
            .map(|s| (s.kind, s.offset))
            .collect()
    }

    /// What one node payload owns, and where: the `offset | (kind << 28)`
    /// entries `rask_owned_release` reads.
    ///
    /// The same walk a container's struct elements get — a node in a rack and a
    /// struct in a vector own their fields the same way — so it comes off the
    /// same function rather than a second copy of the rules.
    ///
    fn node_owned_descriptor(
        mir_args: &[MirOperand],
        arg_index: usize,
        ctx: &CodegenCtx,
    ) -> Vec<i32> {
        let Some(MirOperand::Local(arg_id)) = mir_args.get(arg_index) else { return Vec::new() };
        let Some(local) = ctx.locals.iter().find(|l| l.id == *arg_id) else { return Vec::new() };
        if !matches!(local.ty, MirType::Struct(_)) {
            return Vec::new();
        }
        crate::elem_offsets::owned_offsets(&local.ty, ctx.shapes())
            .unwrap_or_default()
    }


    /// The slot an argument the runtime takes by address fills: its size,
    /// and whether the operand already is an address (an aggregate, a string)
    /// rather than a scalar that has to be spilled first. Every value is its
    /// own size; an untyped constant is an `i64`.
    fn runtime_arg_slot(mir_args: &[MirOperand], arg_index: usize, ctx: &CodegenCtx) -> (i64, bool) {
        match mir_args.get(arg_index) {
            Some(MirOperand::Local(arg_id)) => {
                match ctx.locals.iter().find(|l| l.id == *arg_id).map(|l| &l.ty) {
                    Some(ty) => {
                        let size = rask_layout::size_of(ty, ctx.target());
                        (size as i64, ty.passed_by_address())
                    }
                    None => (8, false),
                }
            }
            // A string constant is already the address of its 16 bytes — same
            // shape as a string local. Reading only the operand kind, it looked
            // like a scalar and `Mutex.new("hello")` copied 8 of them.
            Some(MirOperand::Constant(c)) if c.static_buffer().is_some() => (rask_layout::BUFFER_SIZE_ALIGN.0 as i64, true),
            _ => (8, false),
        }
    }

    /// An atomic payload as the bits the runtime's cell takes: an integer
    /// extended by its sign, a float or an aggregate as its raw bytes.
    fn atomic_bits(builder: &mut ClifFunctionBuilder, val: Value, ty: Option<&MirType>, target: rask_ast::Target) -> Value {
        let have = builder.func.dfg.value_type(val);
        match ty {
            Some(t) if t.passed_by_address() => {
                let int = Self::int_of_width(rask_layout::size_of(t, target));
                let word = builder.ins().load(int, MemFlags::new(), val, 0);
                if int == types::I64 { word } else { builder.ins().uextend(types::I64, word) }
            }
            _ if have == types::F32 => {
                let b = builder.ins().bitcast(types::I32, MemFlags::new(), val);
                builder.ins().uextend(types::I64, b)
            }
            _ if have == types::F64 => builder.ins().bitcast(types::I64, MemFlags::new(), val),
            _ if have.is_int() && have.bits() < 64 => {
                Self::convert_value(builder, val, have, types::I64, ty)
            }
            _ => val,
        }
    }

    /// The call's line, for a runtime entry that may panic to report.
    /// Inside a stdlib body there is none to store, so the stored line is
    /// cleared and the panic reports the user's call into the body: what a
    /// callback left there is a line of the callback's (#2880).
    fn store_panic_location(builder: &mut ClifFunctionBuilder, ctx: &CodegenCtx) {
        let Some(set_loc_fn) = ctx.func_refs.get("set_panic_location") else { return };
        match ctx.source_file.and_then(|f| ctx.string_globals.get(f)) {
            Some(gv) => {
                let file_ptr = builder.ins().global_value(types::I64, *gv);
                let line_val = builder.ins().iconst(types::I32, ctx.current_line as i64);
                let col_val = builder.ins().iconst(types::I32, ctx.current_col as i64);
                builder.ins().call(*set_loc_fn, &[file_ptr, line_val, col_val]);
            }
            None if ctx.in_stdlib_body => {
                let null = builder.ins().iconst(types::I64, 0);
                let zero = builder.ins().iconst(types::I32, 0);
                builder.ins().call(*set_loc_fn, &[null, zero, zero]);
            }
            None => {}
        }
    }

    /// Whether an atomic call becomes the instruction itself, and which one
    /// (#1639). Load, store, swap and compare-exchange move bits, so any
    /// payload one, two, four or eight bytes wide takes them. A fetch
    /// operation does arithmetic, which only an integer payload gets right as
    /// an instruction: a float adds as a float, and stays a call.
    fn atomic_inline(native: &str, args: &[MirOperand], dst: Option<&LocalId>, ctx: &CodegenCtx) -> Option<InlineAtomic> {
        if !ctx.inline_atomics {
            return None;
        }
        let verb = native.strip_prefix("rask_atomic_")?;
        // A load's payload is what it returns; every other operation's
        // second operand is one.
        let payload = if verb == "load" {
            let id = dst?;
            ctx.locals.iter().find(|l| l.id == *id).map(|l| l.ty.clone())?
        } else {
            Self::operand_mir_type(args.get(1)?, ctx.locals)?
        };
        let integer = matches!(
            payload,
            MirType::I8 | MirType::I16 | MirType::I32 | MirType::I64 | MirType::U8 | MirType::U16 | MirType::U32 | MirType::U64
        );
        let signed = matches!(payload, MirType::I8 | MirType::I16 | MirType::I32 | MirType::I64);
        let ty = match rask_layout::size_of(&payload, ctx.target()) {
            1 => types::I8,
            2 => types::I16,
            4 => types::I32,
            8 => types::I64,
            _ => return None,
        };
        let op = |op: AtomicRmwOp| integer.then_some(AtomicVerb::Rmw(op));
        let verb = match verb {
            "load" => AtomicVerb::Load,
            "store" => AtomicVerb::Store,
            "swap" => AtomicVerb::Rmw(AtomicRmwOp::Xchg),
            "compare_exchange" | "compare_exchange_weak" => AtomicVerb::Cas,
            "fetch_add" => op(AtomicRmwOp::Add)?,
            "fetch_sub" => op(AtomicRmwOp::Sub)?,
            "fetch_and" => op(AtomicRmwOp::And)?,
            "fetch_or" => op(AtomicRmwOp::Or)?,
            "fetch_xor" => op(AtomicRmwOp::Xor)?,
            "fetch_nand" => op(AtomicRmwOp::Nand)?,
            "fetch_max" => op(if signed { AtomicRmwOp::Smax } else { AtomicRmwOp::Umax })?,
            "fetch_min" => op(if signed { AtomicRmwOp::Smin } else { AtomicRmwOp::Umin })?,
            _ => return None,
        };
        Some(InlineAtomic { verb, ty, signed })
    }

    /// An atomic operation as instructions on the cell, standing in for the
    /// atomic.c call `args` were adapted for: the same arguments, the same
    /// result (the payload's bits, extended to a word by its kind), and for
    /// a compare-exchange the same word written through the last argument.
    /// The payload sits at the cell's start, at its own width. Cranelift's
    /// atomics are all sequentially consistent, at least as strong as any
    /// order asked for.
    fn emit_inline_atomic(
        builder: &mut ClifFunctionBuilder,
        atomic: &InlineAtomic,
        args: &[Value],
        call: FuncRef,
        ctx: &CodegenCtx,
    ) -> Vec<Value> {
        let flags = MemFlags::trusted();
        let ty = atomic.ty;
        let cell = args[0];
        let narrow = |b: &mut ClifFunctionBuilder, v: Value| if ty == types::I64 { v } else { b.ins().ireduce(ty, v) };
        let widen = |b: &mut ClifFunctionBuilder, v: Value| match (ty == types::I64, atomic.signed) {
            (true, _) => v,
            (false, true) => b.ins().sextend(types::I64, v),
            (false, false) => b.ins().uextend(types::I64, v),
        };
        match atomic.verb {
            AtomicVerb::Load => {
                let bad = Self::order_is_either(builder, args[1], RASK_MEMORY_ORDER_RELEASE, RASK_MEMORY_ORDER_ACQ_REL);
                Self::unless_bad_order(builder, bad, call, args, ctx, true, |b| {
                    let v = b.ins().atomic_load(ty, flags, cell);
                    vec![widen(b, v)]
                })
            }
            AtomicVerb::Store => {
                let bad = Self::order_is_either(builder, args[2], RASK_MEMORY_ORDER_ACQUIRE, RASK_MEMORY_ORDER_ACQ_REL);
                Self::unless_bad_order(builder, bad, call, args, ctx, false, |b| {
                    let v = narrow(b, args[1]);
                    b.ins().atomic_store(flags, v, cell);
                    vec![]
                })
            }
            AtomicVerb::Rmw(op) => {
                let x = narrow(builder, args[1]);
                let old = builder.ins().atomic_rmw(ty, flags, op, cell, x);
                vec![widen(builder, old)]
            }
            AtomicVerb::Cas => {
                let expected = narrow(builder, args[1]);
                let desired = narrow(builder, args[2]);
                let old = builder.ins().atomic_cas(flags, cell, expected, desired);
                let ok = builder.ins().icmp(IntCC::Equal, old, expected);
                let ok = builder.ins().uextend(types::I64, ok);
                builder.ins().store(flags, ok, args[4], 0);
                vec![widen(builder, old)]
            }
        }
    }

    /// Whether a `MemoryOrder` tag is either of two.
    fn order_is_either(builder: &mut ClifFunctionBuilder, tag: Value, a: i64, b: i64) -> Value {
        let is_a = builder.ins().icmp_imm(IntCC::Equal, tag, a);
        let is_b = builder.ins().icmp_imm(IntCC::Equal, tag, b);
        builder.ins().bor(is_a, is_b)
    }

    /// `fast`, unless the order is one the operation can't take. That order
    /// came in a variable (the checker refuses one written at the call), and
    /// the runtime call panics on it with the reason, so the rare path makes
    /// the call.
    fn unless_bad_order(
        builder: &mut ClifFunctionBuilder,
        bad: Value,
        call: FuncRef,
        args: &[Value],
        ctx: &CodegenCtx,
        returns: bool,
        fast: impl FnOnce(&mut ClifFunctionBuilder) -> Vec<Value>,
    ) -> Vec<Value> {
        let slow = builder.create_block();
        let fast_block = builder.create_block();
        let done = builder.create_block();
        if returns {
            builder.append_block_param(done, types::I64);
        }
        builder.set_cold_block(slow);
        builder.ins().brif(bad, slow, &[], fast_block, &[]);

        builder.switch_to_block(slow);
        builder.seal_block(slow);
        Self::store_panic_location(builder, ctx);
        let inst = builder.ins().call(call, args);
        let results = builder.inst_results(inst).to_vec();
        builder.ins().jump(done, &results);

        builder.switch_to_block(fast_block);
        builder.seal_block(fast_block);
        let values = fast(builder);
        builder.ins().jump(done, &values);

        builder.switch_to_block(done);
        builder.seal_block(done);
        builder.block_params(done).to_vec()
    }

    /// The bits an atomic handed back, as a value of `ty`.
    fn from_atomic_bits(builder: &mut ClifFunctionBuilder, bits: Value, ty: &MirType) -> Value {
        match mir_to_cranelift_type(ty) {
            Ok(types::F32) => {
                let b = builder.ins().ireduce(types::I32, bits);
                builder.ins().bitcast(types::F32, MemFlags::new(), b)
            }
            Ok(types::F64) => builder.ins().bitcast(types::F64, MemFlags::new(), bits),
            Ok(t) if t.is_int() && t.bits() < 64 => builder.ins().ireduce(t, bits),
            _ => bits,
        }
    }

    /// Store an atomic's bits into a slot as a `ty`, at the payload's width.
    fn store_atomic_bits(builder: &mut ClifFunctionBuilder, slot: LocalSlot, offset: i32, ty: &MirType, bits: Value, target: rask_ast::Target) {
        if ty.passed_by_address() {
            let int = Self::int_of_width(rask_layout::size_of(ty, target));
            let v = if int == types::I64 { bits } else { builder.ins().ireduce(int, bits) };
            slot.store(builder, v, offset);
        } else {
            let v = Self::from_atomic_bits(builder, bits, ty);
            slot.store(builder, v, offset);
        }
    }

    /// The integer type exactly `size` bytes wide (an atomic payload is 1, 2,
    /// 4 or 8).
    fn int_of_width(size: u32) -> Type {
        match size {
            1 => types::I8,
            2 => types::I16,
            4 => types::I32,
            _ => types::I64,
        }
    }

    /// Each element description (`MirConst::Elem`) becomes the three
    /// arguments the runtime takes for it: the offsets of what one element
    /// owns, how many there are, and the element's alignment. No owned parts
    /// is the null map, which frees nothing.
    ///
    /// The descriptions come last, after everything the program and lowering
    /// put first, so expanding them moves no other argument.
    fn expand_elem_descs(
        builder: &mut ClifFunctionBuilder,
        func_name: &str,
        args: &mut Vec<Value>,
        mir_args: &[MirOperand],
        ctx: &CodegenCtx,
    ) {
        let is_desc =
            |a: &MirOperand| matches!(a, MirOperand::Constant(MirConst::Elem(_) | MirConst::CaptureSlot(_)));
        let Some(first) = mir_args.iter().position(is_desc) else { return };
        assert!(
            mir_args[first..].iter().all(is_desc),
            "`{func_name}`: element descriptions come after every other argument",
        );
        assert_eq!(args.len(), mir_args.len(), "`{func_name}`: one value per MIR argument");
        args.truncate(first);
        for a in &mir_args[first..] {
            let (ty, offsets) = match a {
                MirOperand::Constant(MirConst::Elem(ty)) => (ty, crate::elem_offsets::container_elem_offsets(ty, ctx.shapes())),
                MirOperand::Constant(MirConst::CaptureSlot(ty)) => {
                    (ty, crate::elem_offsets::capture_slot_offsets(ty, ctx.shapes()))
                }
                _ => unreachable!(),
            };
            let map = offsets
                .filter(|offs| !offs.is_empty())
                .and_then(|offs| {
                    let at = Self::element_offsets_global(builder, &offs, ctx)?;
                    Some((at, offs.len() as i64))
                });
            let (at, n) = match map {
                Some((at, n)) => (at, builder.ins().iconst(types::I64, n)),
                None => (builder.ins().iconst(types::I64, 0), builder.ins().iconst(types::I64, 0)),
            };
            let align = builder.ins().iconst(types::I64, rask_layout::align_of(ty, ctx.target()) as i64);
            args.extend([at, n, align]);
        }
    }

    /// How the call's C arguments and result line up with its MIR operands:
    /// a runtime call says so itself, a stdlib method's comes from its
    /// declaration.
    fn call_abi(func: &rask_mir::FunctionRef, ctx: &CodegenCtx) -> Option<(ArgAdapt, RetAdapt)> {
        if func.runtime {
            return Some((func.abi.args, func.abi.ret));
        }
        ctx.adapt_table.get(func.callee.symbol()?).copied()
    }

    /// Adapt stdlib call args for the typed runtime API.
    /// Looks up adaptation from the dispatch table, applies mechanically.
    /// Custom entries fall through to hand-written code.
    fn adapt_stdlib_call(
        builder: &mut ClifFunctionBuilder,
        func: &rask_mir::FunctionRef,
        args: &mut Vec<Value>,
        mir_args: &[MirOperand],
        dst: Option<&LocalId>,
        ctx: &CodegenCtx,
    ) -> CallAdapt {
        // A program function takes its arguments as declared.
        let Some(func_name) = func.callee.symbol() else { return CallAdapt::None };
        Self::expand_elem_descs(builder, func_name, args, mir_args, ctx);
        if let Some(how) = hand_adaptation(func_name) {
            return Self::adapt_by_hand(builder, how, func_name, args, mir_args, dst, ctx);
        }
        let (arg_adapt, ret_adapt) = Self::call_abi(func, ctx).unwrap_or((ArgAdapt::None, RetAdapt::None));

        // Apply arg adaptation
        let call_adapt = match arg_adapt {
            ArgAdapt::None => CallAdapt::None,

            ArgAdapt::EnumTags(mask) => {
                Self::enum_tags(builder, mask, args, mir_args, ctx);
                CallAdapt::None
            }

            ArgAdapt::ShareIntoDst => {
                let Some((dst_ss, _)) = dst.and_then(|id| ctx.stack_slot_map.get(id)) else {
                    return CallAdapt::None;
                };
                if !args.is_empty() {
                    Self::copy_aggregate(builder, args[0], *dst_ss, 16);
                }
                args[0] = dst_ss.addr(builder, 0);
                CallAdapt::StringOutParam(*dst_ss)
            }

            ArgAdapt::WrapArg0 => {
                Self::wrap_arg_as_ptr(builder, args, mir_args, 0, ctx.locals);
                CallAdapt::None
            }

            ArgAdapt::WrapArg1 => {
                Self::wrap_arg_as_ptr(builder, args, mir_args, 1, ctx.locals);
                CallAdapt::None
            }

            ArgAdapt::WrapArg2 => {
                Self::wrap_arg_as_ptr(builder, args, mir_args, 2, ctx.locals);
                CallAdapt::None
            }

            ArgAdapt::WrapArg1And2 => {
                Self::wrap_arg_as_ptr(builder, args, mir_args, 1, ctx.locals);
                Self::wrap_arg_as_ptr(builder, args, mir_args, 2, ctx.locals);
                CallAdapt::None
            }

            ArgAdapt::StringOutParam => {
                let ss = dst
                    .and_then(|id| ctx.stack_slot_map.get(id))
                    .map(|(ss, _)| *ss)
                    .unwrap_or_else(|| LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                        StackSlotKind::ExplicitSlot, 16, 0,
                    ))));
                let addr = ss.addr(builder, 0);
                args.insert(0, addr);
                CallAdapt::StringOutParam(ss)
            }

            // Same shape as StringOutParam — 16 bytes into the destination's
            // own slot — but the bytes are a `(usize, usize)` pair rather than
            // a RaskStr.
            ArgAdapt::PairOutParam => {
                let ss = dst
                    .and_then(|id| ctx.stack_slot_map.get(id))
                    .map(|(ss, _)| *ss)
                    .unwrap_or_else(|| LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                        StackSlotKind::ExplicitSlot, 16, 0,
                    ))));
                let addr = ss.addr(builder, 0);
                args.insert(0, addr);
                CallAdapt::StringOutParam(ss)
            }

            ArgAdapt::StringResultOutParam => {
                let ss = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot, crate::layouts::STRING_SIZE as u32, 3,
                )));
                let addr = ss.addr(builder, 0);
                args.insert(0, addr);
                // A second out-param for *why* it failed. Without it the call
                // reported only that it failed, and codegen had to invent a
                // variant — every failure became `IoError.UnexpectedEof`,
                // including a read on a write-only descriptor (#682).
                let err_ss = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot, crate::layouts::STRING_SIZE as u32, 3,
                )));
                args.push(err_ss.addr(builder, 0));
                CallAdapt::StringResult(ss, err_ss)
            }

            ArgAdapt::AppendOutParam => {
                return Self::append_out_param(builder, args, dst, ctx);
            }

            ArgAdapt::WrapArg1AppendOutParam => {
                Self::wrap_arg_as_ptr(builder, args, mir_args, 1, ctx.locals);
                return Self::append_out_param(builder, args, dst, ctx);
            }

            ArgAdapt::WrapArg2AppendOutParam => {
                Self::wrap_arg_as_ptr(builder, args, mir_args, 2, ctx.locals);
                return Self::append_out_param(builder, args, dst, ctx);
            }


            ArgAdapt::AtomicPayload(payload) => {
                Self::atomic_args(builder, payload, args, mir_args, ctx);
                CallAdapt::None
            }

            ArgAdapt::AtomicCas(payload) => {
                Self::atomic_args(builder, payload, args, mir_args, ctx);
                // The observed value is the call's result; whether it swapped
                // comes back through this slot.
                let ss = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot, 8, 0,
                )));
                args.push(ss.addr(builder, 0));
                CallAdapt::CasResult(ss)
            }

            ArgAdapt::OptionOutParam => {
                // Hand the callee the destination's payload address so it can
                // copy the element out while it's still live. The old shape —
                // return a pointer and have codegen copy afterwards — meant the
                // pointer named storage the pool had already put on its free
                // list by the time anyone read it.
                let wrapper = dst
                    .and_then(|id| ctx.locals.iter().find(|l| l.id == *id))
                    .map(|l| l.ty.clone())
                    .filter(|t| matches!(t, MirType::Option(_)))
                    .unwrap_or_else(|| MirType::Option(Box::new(MirType::I64)));
                let ss = dst
                    .and_then(|id| ctx.stack_slot_map.get(id))
                    .map(|(ss, _)| *ss)
                    .unwrap_or_else(|| Self::wrapper_slot(builder, &wrapper, ctx.target()));
                // A container holds the element in the payload's own layout,
                // so the callee copies it straight in.
                let offset = rask_layout::payload_offset_of(&wrapper, ctx.target()) as i32;
                args.push(ss.addr(builder, offset));
                CallAdapt::OptionOutParam(ss)
            }

        };

        // Apply return adaptation (override if ret_adapt specifies something)
        match ret_adapt {
            RetAdapt::None => call_adapt,
            RetAdapt::DerefOrString => Self::deref_or_string(dst, ctx),
            RetAdapt::DerefOption => CallAdapt::DerefOption,
            RetAdapt::FromArgAdapt => call_adapt,
            // Negative-return=Err wrapping happens in the result-store path,
            // keyed off the entry's RetAdapt::NegErr — arg handling is untouched.
            RetAdapt::NegErr | RetAdapt::NegNone => call_adapt,
            RetAdapt::BoxPayloadPtr => CallAdapt::BoxPayloadPtr,
            RetAdapt::Status => CallAdapt::Status,
            RetAdapt::AtomicBits => CallAdapt::AtomicBits,
        }
    }

    /// The arguments `EnumTags` marks, as their tags. Which ones is the
    /// declaration's say: an argument whose value happens to be an enum can
    /// be something else to the callee (`claims.fill` takes the input's
    /// address as an `i64`).
    fn enum_tags(
        builder: &mut ClifFunctionBuilder,
        mask: u8,
        args: &mut [Value],
        mir_args: &[MirOperand],
        ctx: &CodegenCtx,
    ) {
        for i in (0..args.len()).filter(|&i| i < 8 && mask & (1 << i) != 0) {
            let ty = mir_args.get(i).and_then(|op| Self::operand_mir_type(op, ctx.locals));
            if let Some(MirType::Enum(id)) = ty {
                args[i] = Self::load_enum_tag(builder, ctx, args[i], id.id as usize);
            }
        }
    }

    /// An atomic call's payload arguments as their bits, and a trailing
    /// `MemoryOrder` as its tag. Passed as the enum, the order was the address
    /// of a slot, which the runtime read as no order it knew and ran SeqCst:
    /// every `Relaxed` was ignored.
    fn atomic_args(
        builder: &mut ClifFunctionBuilder,
        payload: u8,
        args: &mut [Value],
        mir_args: &[MirOperand],
        ctx: &CodegenCtx,
    ) {
        for i in (0..args.len()).filter(|&i| i < 8 && payload & (1 << i) != 0) {
            let ty = mir_args.get(i).and_then(|op| Self::operand_mir_type(op, ctx.locals));
            args[i] = Self::atomic_bits(builder, args[i], ty.as_ref(), ctx.target());
        }
        if let Some(last) = args.len().checked_sub(1) {
            let ty = mir_args.get(last).and_then(|op| Self::operand_mir_type(op, ctx.locals));
            if let Some(MirType::Enum(id)) = &ty {
                args[last] = Self::load_enum_tag(builder, ctx, args[last], id.id as usize);
            }
        }
    }

    /// The adaptations `hand_adaptation` names: each needs what the call
    /// site's operands are, which no dispatch entry can say ahead of time.
    fn adapt_by_hand(
        builder: &mut ClifFunctionBuilder,
        how: HandAdapt,
        func_name: &str,
        args: &mut Vec<Value>,
        mir_args: &[MirOperand],
        dst: Option<&LocalId>,
        ctx: &CodegenCtx,
    ) -> CallAdapt {
        match how {
            // The descriptor for a struct that already sits in its storage —
            // same (kind, offset) pairs `Rack_insert` passes, read off the same
            // layout. Emitting the pairs at the call site keeps the runtime from
            // needing to know anything about Rask types.
            HandAdapt::LinkRegisterStruct => {
                let fields = Self::link_field_descriptor(mir_args, 0, ctx);
                args.push(builder.ins().iconst(types::I64, fields.len() as i64));
                if fields.is_empty() {
                    args.push(builder.ins().iconst(types::I64, 0));
                } else {
                    let ss = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                        StackSlotKind::ExplicitSlot, (fields.len() * 8) as u32, 0,
                    )));
                    for (i, (kind, off)) in fields.iter().enumerate() {
                        let k = builder.ins().iconst(types::I32, *kind as i64);
                        let o = builder.ins().iconst(types::I32, *off as i64);
                        ss.store(builder, k, (i * 8) as i32);
                        ss.store(builder, o, (i * 8 + 4) as i32);
                    }
                    args.push(ss.addr(builder, 0));
                }
                CallAdapt::None
            }

            // `rask_link_guarded(addr, value, reg)`: the value's element map, read off
            // the second operand's type, replaces that operand. The map's
            // guarded `RASK_OWNED_LINK` entries are links behind a tag (#1801).
            HandAdapt::LinkGuarded => {
                let ty = mir_args
                    .get(1)
                    .and_then(|op| Self::operand_mir_type(op, ctx.locals))
                    .map(|t| match t {
                        MirType::Link(sid) => MirType::Struct(sid),
                        other => other,
                    });
                if args.len() >= 2 {
                    args.remove(1);
                }
                Self::push_owned_map(builder, args, ty, ctx);
                CallAdapt::None
            }

            // `rask_owned_sever(value)`: the value by address, then its element
            // map, so the runtime can find each rack it reaches (mem.racks/RK24).
            // A copy of a value held directly serves as well as the original:
            // the cut writes what the value points at, never its own bytes.
            HandAdapt::OwnedSever => {
                let (_, by_addr) = Self::runtime_arg_slot(mir_args, 0, ctx);
                if !by_addr && !args.is_empty() {
                    Self::spill_arg(builder, args, mir_args, 0, ctx.locals);
                }
                let ty = mir_args.first().and_then(|op| Self::operand_mir_type(op, ctx.locals));
                Self::push_owned_map(builder, args, ty, ctx);
                CallAdapt::None
            }

            // Rack insert: the node's bytes by address, then the shape of `T` —
            // its size, and the byte offsets of its link fields. `Rack.new()`
            // had no argument to read `T` off, so this is where the runtime
            // learns what it is holding (mem.racks).
            HandAdapt::RackInsert => {
                // The node is the last argument: `Rack.insert(node)`,
                // `Staged.insert(key, node)`.
                let at = mir_args.len().saturating_sub(1);
                let (elem_size, is_struct) = Self::runtime_arg_slot(mir_args, at, ctx);
                if args.len() > at && at > 0 && !is_struct {
                    Self::spill_arg(builder, args, mir_args, at, ctx.locals);
                }
                let fields = Self::link_field_descriptor(mir_args, at, ctx);
                args.push(builder.ins().iconst(types::I64, elem_size));
                args.push(builder.ins().iconst(types::I64, fields.len() as i64));
                if fields.is_empty() {
                    args.push(builder.ins().iconst(types::I64, 0));
                } else {
                    let ss = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                        StackSlotKind::ExplicitSlot, (fields.len() * 8) as u32, 0,
                    )));
                    for (i, (kind, off)) in fields.iter().enumerate() {
                        let k = builder.ins().iconst(types::I32, *kind as i64);
                        let o = builder.ins().iconst(types::I32, *off as i64);
                        ss.store(builder, k, (i * 8) as i32);
                        ss.store(builder, o, (i * 8 + 4) as i32);
                    }
                    args.push(ss.addr(builder, 0));
                }
                // And what the payload *owns* — the same entries a container's
                // elements carry, off the same layout. `fields` above is the
                // other question: it lists what holds links, so the fixup can
                // find a node's edges, and a `name: string` or a
                // `tags: Vec<string>` never appeared in it.
                //
                // The runtime copies both on the first insert, so a stack slot
                // is enough to hand them over.
                let owned = Self::node_owned_descriptor(mir_args, at, ctx);
                args.push(builder.ins().iconst(types::I64, owned.len() as i64));
                if owned.is_empty() {
                    args.push(builder.ins().iconst(types::I64, 0));
                } else {
                    let ss = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                        StackSlotKind::ExplicitSlot, (owned.len() * 4) as u32, 0,
                    )));
                    for (i, entry) in owned.iter().enumerate() {
                        let e = builder.ins().iconst(types::I32, *entry as i64);
                        ss.store(builder, e, (i * 4) as i32);
                    }
                    args.push(ss.addr(builder, 0));
                }
                // And its alignment, which an `@align(64)` node needs from the
                // chunk it lands in.
                let align = mir_args
                    .get(at)
                    .and_then(|op| Self::operand_mir_type(op, ctx.locals))
                    .map_or(0, |ty| rask_layout::align_of(&ty, ctx.target()) as i64);
                args.push(builder.ins().iconst(types::I64, align));
                CallAdapt::None
            }

            // An atomic's payload crosses the call as its bits in a word: an
            // integer extended by its sign, a float or a word-sized struct
            // (GA2) as its raw bytes. A numeric conversion would hand the
            // runtime 1 for 1.5, and a struct is held by address.
            // Sender_send: wrap value as pointer (structs already are)
            HandAdapt::Send => {
                if args.len() >= 2 {
                    let (_, is_struct) = Self::runtime_arg_slot(mir_args, 1, ctx);
                    if !is_struct {
                        Self::spill_arg(builder, args, mir_args, 1, ctx.locals);
                    }
                }
                // Custom entries return before `ret_adapt` is read.
                CallAdapt::Status
            }

            // try_send hands the value over the same way `send` does. A
            // refusal leaves it with us, and it goes back inside the error.
            HandAdapt::TrySend => {
                let mut value = None;
                if args.len() >= 2 {
                    let (size, is_struct) = Self::runtime_arg_slot(mir_args, 1, ctx);
                    if !is_struct {
                        Self::spill_arg(builder, args, mir_args, 1, ctx.locals);
                    }
                    value = Some((args[1], size as u32));
                }
                CallAdapt::TrySend(value)
            }

            // Both receives take the value through a buffer of the element's
            // real size; the C call returns the channel status. Args in:
            // [rx, elem_size]. Args out: [rx, out_ptr]. Post-call builds the
            // `T or E` Result the signature promises — the blocking one used to
            // return the payload and panic on a closed channel (#1067).
            HandAdapt::Receive => {
                let elem_size = match mir_args.get(1) {
                    Some(MirOperand::Constant(MirConst::Int(size))) => *size as u32,
                    _ => 8,
                };
                let ss = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot, elem_size.max(1), 4,
                )));
                let addr = ss.addr(builder, 0);
                if args.len() >= 2 { args[1] = addr; } else { args.push(addr); }
                CallAdapt::TryRecvResult(ss)
            }

            // The value comes back through an out-param so the return value
            // can carry the 0/1 status.
            //
            // Load it with the type the runtime actually wrote — the float
            // entry points store a double, the integer ones an i64 — then
            // convert to what the destination wants. Loading with the
            // destination type instead read a double's bits as an integer,
            // so "42".parse() came out as 4631107791820423168.
            HandAdapt::Parse => {
                let writer_ty = match rask_mir::parse_runtime::writes(func_name) {
                    Some(rask_mir::parse_runtime::ParseWrites::Float) => types::F64,
                    Some(rask_mir::parse_runtime::ParseWrites::Int128) => types::I128,
                    _ => types::I64,
                };
                let bytes = writer_ty.bytes();
                let ss = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot, bytes, bytes.trailing_zeros() as u8,
                )));
                args.push(ss.addr(builder, 0));
                CallAdapt::ParseResult(ss, writer_ty)
            }

            // join/cancel: the task's value and a 16-byte message string come
            // back through two out-params, and the call returns how the task
            // ended (ok/panicked), which becomes the `T or JoinError` tag.
            HandAdapt::JoinOutcome => {
                let value_ss = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot, 8, 0,
                )));
                let msg_ss = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot, crate::layouts::STRING_SIZE as u32, 3,
                )));
                args.push(value_ss.addr(builder, 0));
                args.push(msg_ss.addr(builder, 0));
                CallAdapt::JoinOutcome(value_ss, msg_ss)
            }
        }
    }

    fn lower_operand(
        builder: &mut ClifFunctionBuilder,
        op: &MirOperand,
        ctx: &CodegenCtx,
    ) -> CodegenResult<Value> {
        Self::lower_operand_typed(builder, op, None, ctx)
    }

    /// Lower a string constant as a raw `const char*` pointer (no RaskString wrapping).
    /// Used by `rask_string_append_cstr` to avoid allocating a temporary RaskString.
    fn lower_string_const_as_cstr(
        builder: &mut ClifFunctionBuilder,
        op: &MirOperand,
        ctx: &CodegenCtx,
    ) -> CodegenResult<Value> {
        if let MirOperand::Constant(MirConst::String(s)) = op {
            if let Some(gv) = ctx.string_globals.get(s.as_str()) {
                return Ok(builder.ins().global_value(types::I64, *gv));
            }
        }
        // Shouldn't reach here — transform only emits cstr variant for constants
        Ok(builder.ins().iconst(types::I64, 0))
    }

    /// Lower a MIR operand to a raw C string pointer (for runtime functions
    /// that take `const char*`). For MirConst::String, returns the data section
    /// pointer directly instead of constructing a Rask string object.
    /// `file, line, col` for a runtime call that reports where it was made.
    /// A package build has no source file for the back end yet (#1568), so
    /// the file goes as null there and the runtime prints the message alone.
    /// Leaving the call out instead turned a failed comparison `assert` in a
    /// package into a trap, and a failed `check` into nothing at all.
    fn location_args(builder: &mut ClifFunctionBuilder, ctx: &CodegenCtx) -> [Value; 3] {
        let file = ctx.source_file.and_then(|f| ctx.string_globals.get(f));
        let file_ptr = match file {
            Some(gv) => builder.ins().global_value(types::I64, *gv),
            None => builder.ins().iconst(types::I64, 0),
        };
        let line_val = builder.ins().iconst(types::I32, ctx.current_line as i64);
        let col_val = builder.ins().iconst(types::I32, ctx.current_col as i64);
        [file_ptr, line_val, col_val]
    }

    fn lower_operand_as_cstr(
        builder: &mut ClifFunctionBuilder,
        op: &MirOperand,
        ctx: &CodegenCtx,
    ) -> CodegenResult<Value> {
        if let MirOperand::Constant(MirConst::String(s)) = op {
            if let Some(gv) = ctx.string_globals.get(s.as_str()) {
                return Ok(builder.ins().global_value(types::I64, *gv));
            }
        }
        // A string built at run time is a Rask string, not a C one. Passed as
        // is, the runtime printed its header's bytes (#1517).
        if Self::operand_mir_type(op, ctx.locals) == Some(MirType::Buffer) {
            let s = Self::lower_operand(builder, op, ctx)?;
            let f = ctx.func_refs.get("string_message")
                .ok_or_else(|| CodegenError::FunctionNotFound("string_message".into()))?;
            let call = builder.ins().call(*f, &[s]);
            return Ok(builder.inst_results(call)[0]);
        }
        Self::lower_operand_typed(builder, op, Some(types::I64), ctx)
    }

    /// Materialize a 128-bit constant.
    ///
    /// Cranelift's `iconst` only takes up to 64 bits, so a 128-bit value is
    /// built as two halves joined with `iconcat` — low word first, which is
    /// the order `iconcat` takes them in.
    fn iconst_i128(builder: &mut ClifFunctionBuilder, n: i128) -> Value {
        let lo = builder.ins().iconst(types::I64, n as u64 as i64);
        let hi = builder.ins().iconst(types::I64, (n >> 64) as u64 as i64);
        builder.ins().iconcat(lo, hi)
    }

    /// An integer constant at any width, including 128 bits.
    ///
    /// `iconst` has no I128 rule — Cranelift builds a 128-bit constant by
    /// concatenating two 64-bit halves. Emitting `iconst.i128` doesn't fail at
    /// the builder; it fails in the *verifier*, as a bare `unreachable!()` with
    /// no message, so the compiler panics rather than reporting anything. Every
    /// guard that builds a constant at the operand's own type has to come
    /// through here (#832).
    fn iconst_at(builder: &mut ClifFunctionBuilder, ty: Type, n: i128) -> Value {
        if ty == types::I128 {
            return Self::iconst_i128(builder, n);
        }
        builder.ins().iconst(ty, n as i64)
    }

    /// SH2: mask a shift amount to the receiver's width, so every amount is
    /// meaningful instead of a trap. `u8` masks to 0-7, `i64` to 0-63.
    fn mask_shift_amount(builder: &mut ClifFunctionBuilder, amount: Value, ty: Type) -> Value {
        let mask = Self::iconst_at(builder, ty, (ty.bits() as i128) - 1);
        builder.ins().band(amount, mask)
    }

    /// OV5 saturating arithmetic: compute it wrapping, ask whether it
    /// overflowed, and on overflow answer the limit it ran into rather than
    /// the wrapped bits.
    ///
    /// Which limit depends on where the true answer went. Unsigned add and mul
    /// can only run off the top, unsigned sub only off the bottom. Signed add
    /// and sub overflow in the direction of the left operand's sign — the two
    /// operands have to agree in sign for add to overflow at all, and disagree
    /// for sub — and a signed product runs off the end its own sign points to.
    fn emit_saturating(
        builder: &mut ClifFunctionBuilder,
        op: BinOp,
        lhs: Value,
        rhs: Value,
        ty: Type,
        is_unsigned: bool,
    ) -> Value {
        let (wrapped, overflowed) = match (op, is_unsigned) {
            (BinOp::SaturatingAdd, true) => builder.ins().uadd_overflow(lhs, rhs),
            (BinOp::SaturatingAdd, false) => builder.ins().sadd_overflow(lhs, rhs),
            (BinOp::SaturatingSub, true) => builder.ins().usub_overflow(lhs, rhs),
            (BinOp::SaturatingSub, false) => builder.ins().ssub_overflow(lhs, rhs),
            (_, true) => builder.ins().umul_overflow(lhs, rhs),
            (_, false) => builder.ins().smul_overflow(lhs, rhs),
        };

        let limit = if is_unsigned {
            match op {
                BinOp::SaturatingSub => Self::iconst_at(builder, ty, 0),
                _ => Self::emit_type_max(builder, ty, true),
            }
        } else {
            let max = Self::emit_type_max(builder, ty, false);
            let min = Self::emit_type_min(builder, ty);
            let zero = Self::iconst_at(builder, ty, 0);
            let negative = match op {
                BinOp::SaturatingMul => {
                    // The product's sign is the operands' signs XORed.
                    let l = builder.ins().icmp(IntCC::SignedLessThan, lhs, zero);
                    let r = builder.ins().icmp(IntCC::SignedLessThan, rhs, zero);
                    builder.ins().bxor(l, r)
                }
                // Add overflows away from zero, sub away from the right
                // operand — either way the left operand's sign says which end.
                _ => builder.ins().icmp(IntCC::SignedLessThan, lhs, zero),
            };
            builder.ins().select(negative, min, max)
        };

        builder.ins().select(overflowed, limit, wrapped)
    }

    /// The maximum of an integer type, at that type's own width. Unsigned
    /// maxima are all-ones, which `iconst` takes as the same bit pattern as -1
    /// at that width.
    fn emit_type_max(builder: &mut ClifFunctionBuilder, ty: Type, unsigned: bool) -> Value {
        if unsigned {
            return Self::iconst_at(builder, ty, -1);
        }
        let n: i128 = match ty.bits() {
            8 => i8::MAX as i128,
            16 => i16::MAX as i128,
            32 => i32::MAX as i128,
            64 => i64::MAX as i128,
            _ => i128::MAX,
        };
        Self::iconst_at(builder, ty, n)
    }

    /// The signed minimum of an integer type, at that type's own width.
    ///
    /// The old version capped at `i64::MIN`, which is both the wrong number for
    /// a 128-bit type and — through `iconst` — an instruction Cranelift has no
    /// rule for. `let a: i128 = 5` and then `-a` was enough to panic the
    /// compiler (#832).
    fn emit_type_min(builder: &mut ClifFunctionBuilder, ty: Type) -> Value {
        let n: i128 = match ty.bits() {
            8 => i8::MIN as i128,
            16 => i16::MIN as i128,
            32 => i32::MIN as i128,
            64 => i64::MIN as i128,
            _ => i128::MIN,
        };
        Self::iconst_at(builder, ty, n)
    }

    fn lower_operand_typed(
        builder: &mut ClifFunctionBuilder,
        op: &MirOperand,
        expected_ty: Option<Type>,
        ctx: &CodegenCtx,
    ) -> CodegenResult<Value> {
        match op {
            MirOperand::Local(local_id) => {
                let var = ctx.var_map.get(local_id)
                    .ok_or_else(|| CodegenError::UnsupportedFeature("Local not found".to_string()))?;
                let val = builder.use_var(*var);
                // Widen to expected type if needed (e.g., i32 local used where i64 expected)
                if let Some(exp_ty) = expected_ty {
                    let actual_ty = builder.func.dfg.value_type(val);
                    if actual_ty != exp_ty && actual_ty.is_int() && exp_ty.is_int() {
                        // Cranelift's integer types carry no signedness, so
                        // `convert_value` widens by sign-extending. An unsigned
                        // value has to zero-extend or its top bit reads as a
                        // sign — `u8` 200 arrived as -56 (#326).
                        let is_unsigned = ctx.locals.iter()
                            .find(|l| l.id == *local_id)
                            .map_or(false, |l| matches!(l.ty,
                                MirType::U8 | MirType::U16 | MirType::U32 | MirType::U64));
                        if is_unsigned && exp_ty.bits() > actual_ty.bits() {
                            return Ok(builder.ins().uextend(exp_ty, val));
                        }
                        return Ok(Self::convert_value(builder, val, actual_ty, exp_ty, None));
                    }
                }
                Ok(val)
            }

            MirOperand::Constant(const_val) => {
                match const_val {
                    MirConst::Int(n) => {
                        let ty = expected_ty.unwrap_or(types::I64);
                        if ty == types::I128 {
                            // `iconst` has no I128 form. A constant that got
                            // here as a 64-bit one is in a 128-bit slot because
                            // something widened it, and only a signed operand
                            // reaches this path — MIR emits `Int128` where the
                            // signedness mattered.
                            return Ok(Self::iconst_i128(builder, *n as i128));
                        }
                        Ok(builder.ins().iconst(ty, *n))
                    }
                    MirConst::Int128(n) => Ok(Self::iconst_i128(builder, *n)),
                    MirConst::Float(f) => {
                        // Only use expected_ty if it's a float type; ignore int expected types
                        let ty = match expected_ty {
                            Some(t) if t.is_float() => t,
                            _ => types::F64,
                        };
                        if ty == types::F32 {
                            Ok(builder.ins().f32const(*f as f32))
                        } else {
                            Ok(builder.ins().f64const(*f))
                        }
                    }
                    MirConst::Bool(b) => {
                        let ty = if matches!(expected_ty, Some(t) if t.is_int() && t != types::I8) {
                            expected_ty.unwrap()
                        } else {
                            types::I8
                        };
                        Ok(builder.ins().iconst(ty, if *b { 1 } else { 0 }))
                    }
                    MirConst::Char(c) => {
                        Ok(builder.ins().iconst(types::I32, *c as i64))
                    }
                    // Only ever a stdlib call's argument, which the call
                    // adapter replaces with an offsets pointer, count and
                    // alignment (`expand_elem_descs`). The placeholder is dead.
                    MirConst::Elem(_) | MirConst::CaptureSlot(_) => Ok(builder.ins().iconst(types::I64, 0)),
                    MirConst::String(_) | MirConst::Bytes(_) => {
                        let s = const_val.static_buffer().expect("a string or bytes literal");
                        // Build the 16-byte `RaskStr` in a stack slot directly.
                        //
                        // This used to call `rask_string_from`, which allocates
                        // and sets the refcount to 1 — so every evaluation of a
                        // literal too long for SSO was a fresh allocation, and
                        // nothing ever released it: RE3 skips RC ops on literals
                        // because they're supposed to carry a sentinel refcount.
                        // They didn't, so `"…{i}…"` in a loop leaked its trailing
                        // literal every turn, ~37 bytes each (#1024). Now the
                        // header is static data with the sentinel already in it,
                        // the premise is true, and the call and the allocation
                        // are both gone.
                        if let Some((lo, hi)) = sso_words(s) {
                            let tmp_slot = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                                StackSlotKind::ExplicitSlot, 16, 0,
                            )));
                            let lo_v = builder.ins().iconst(types::I64, lo);
                            tmp_slot.store(builder, lo_v, 0);
                            let hi_v = builder.ins().iconst(types::I64, hi);
                            tmp_slot.store(builder, hi_v, 8);
                            return Ok(tmp_slot.addr(builder, 0));
                        }
                        if let Some(gv) = ctx.string_header_globals.get(s) {
                            let header = builder.ins().global_value(types::I64, *gv);
                            let tagged = (s.len() as u64) | crate::layouts::STRING_HEAP_FLAG;
                            let tmp_slot = LocalSlot::plain(builder.create_sized_stack_slot(StackSlotData::new(
                                StackSlotKind::ExplicitSlot, 16, 0,
                            )));
                            tmp_slot.store(builder, header, 0);
                            let tagged_v = builder.ins().iconst(types::I64, tagged as i64);
                            tmp_slot.store(builder, tagged_v, 8);
                            return Ok(tmp_slot.addr(builder, 0));
                        }
                        // Every literal a function names is registered before
                        // its body is built (`collect_string_constants`, over
                        // MIR's exhaustive operand visitor). One that wasn't is
                        // a walk that skipped a statement kind, and the value
                        // it would get here is wrong: this used to build `""`,
                        // and a literal passed to an interface method printed
                        // as nothing (#1558).
                        Err(CodegenError::UnsupportedFeature(format!(
                            "literal {s:?} reached codegen without being registered"
                        )))
                    }
                }
            }
        }
    }
}

/// A literal short enough for SSO, as the two little-endian words of a
/// `RaskStr`: fifteen bytes of data then `15 - len`. `None` if it needs the
/// heap form.
fn sso_words(s: &[u8]) -> Option<(i64, i64)> {
    const SSO_MAX: usize = 15;
    if s.len() > SSO_MAX {
        return None;
    }
    let mut raw = [0u8; 16];
    raw[..s.len()].copy_from_slice(s);
    raw[15] = (SSO_MAX - s.len()) as u8;
    Some((
        i64::from_le_bytes(raw[0..8].try_into().unwrap()),
        i64::from_le_bytes(raw[8..16].try_into().unwrap()),
    ))
}

/// `IoError.UnexpectedEof`'s tag, from its declaration in stdlib/io.rk.
fn io_error_unexpected_eof() -> i64 {
    rask_stdlib::modules::variant_tag("IoError", "UnexpectedEof")
        .expect("stdlib/io.rk declares IoError.UnexpectedEof") as i64
}
