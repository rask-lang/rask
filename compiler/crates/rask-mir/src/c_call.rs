// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! How a C struct argument crosses a call, per calling convention.
//!
//! A Rask aggregate travels as a pointer, and C doesn't take one: `int
//! area(Rect r)` reads its argument out of registers, or out of a copy, by
//! rules each ABI writes differently. No backend decides this for its
//! frontend (clang classifies for LLVM), so it lives here, in terms of the
//! layout, and a backend only maps the answer onto its own types.
//!
//! Both sides of a call: a struct handed to C as an argument, and one C hands
//! back as its result. The two follow the same classification on every
//! convention here, except for what happens to one too big for registers. Both
//! directions use it: Rask calling C (the call site), and C calling Rask (the
//! thunk `rask-codegen/src/c_entry.rs` puts in front of the body).
//!
//! A 128-bit integer is planned here too. Backends pass one as a register
//! pair, but C has its own rules for when the pair runs out (see `arrange`),
//! and Win64 passes one by address.

use rask_layout::StructLayout;

/// The calling conventions a struct argument is classified for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallConv {
    /// x86-64 Linux, macOS, BSD.
    SysV64,
    /// AArch64 Linux, Windows and the BSDs (AAPCS64).
    Aapcs64,
    /// AArch64 macOS and iOS. Structs cross as on AAPCS64; a 128-bit integer
    /// doesn't start at an even register.
    AppleArm64,
    /// x86-64 Windows.
    Win64,
    /// Anything else. A struct argument is refused rather than guessed.
    Unclassified,
}

impl CallConv {
    /// The convention for a target, from a triple's architecture and OS as
    /// `target_lexicon` spells them.
    /// `os` is "windows", "apple" or anything else.
    pub fn for_target(arch: &str, os: &str) -> Self {
        match (arch, os) {
            ("x86_64", "windows") => CallConv::Win64,
            ("x86_64", _) => CallConv::SysV64,
            ("aarch64", "apple") => CallConv::AppleArm64,
            ("aarch64", _) => CallConv::Aapcs64,
            _ => CallConv::Unclassified,
        }
    }
}

/// One register's worth of a struct argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Piece {
    /// Where in the struct it is read from.
    pub offset: u32,
    pub kind: PieceKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PieceKind {
    /// Eight bytes in an integer register.
    Int,
    /// Eight bytes in a vector register, as one double's worth: System V
    /// packs two floats into one.
    Vector,
    /// One `f32` in a float register of its own.
    F32,
    /// One `f64` in a float register of its own.
    F64,
}

/// What a non-struct argument is, as far as register assignment cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScalarKind {
    /// An integer or pointer of a word or less: one integer register. On the
    /// stack it takes `bytes` where Apple packs arguments, a word elsewhere.
    Int { bytes: u8 },
    /// A float of `bytes` bytes: one float register.
    Float { bytes: u8 },
    /// `i128` or `u128`: two integer registers at once, or the stack.
    Int128,
}

impl ScalarKind {
    /// A parameter or result of checked type `ty` in an extern's signature.
    pub fn of(ty: &rask_types::Type) -> Self {
        Self::of_mir(&extern_mir_type(ty))
    }

    /// A value of MIR type `ty` as it crosses a call: an aggregate crosses
    /// as its address.
    pub fn of_mir(ty: &crate::MirType) -> Self {
        use crate::MirType as M;
        match ty {
            M::F32 => ScalarKind::Float { bytes: 4 },
            M::F64 => ScalarKind::Float { bytes: 8 },
            M::I128 | M::U128 => ScalarKind::Int128,
            M::Bool | M::I8 | M::U8 => ScalarKind::Int { bytes: 1 },
            M::I16 | M::U16 => ScalarKind::Int { bytes: 2 },
            M::I32 | M::U32 | M::Char => ScalarKind::Int { bytes: 4 },
            _ => ScalarKind::Int { bytes: 8 },
        }
    }

    /// Bytes it takes on the stack, and their alignment, where arguments
    /// are packed by their own size (Apple arm64).
    fn packed_bytes(self) -> u32 {
        match self {
            ScalarKind::Int { bytes } | ScalarKind::Float { bytes } => u32::from(bytes),
            ScalarKind::Int128 => 16,
        }
    }
}

/// The MIR type of a checked type in an extern function signature.
///
/// Handles primitive types and raw pointers used in FFI declarations. A C
/// scalar name (`c_int`) and a nominal newtype over one have been resolved to
/// the primitive before the signature gets here (`c_abi_type` in rask-compiler).
/// Anything else crosses as a word.
pub fn extern_mir_type(ty: &rask_types::Type) -> crate::MirType {
    use crate::MirType as M;
    use rask_types::Type as T;
    match ty {
        T::RawPtr(_) => M::RawPtr,
        T::Unit | T::Never => M::Void,
        T::I8 => M::I8,
        T::I16 => M::I16,
        T::I32 => M::I32,
        T::I64 => M::I64,
        T::I128 => M::I128,
        T::U8 => M::U8,
        T::U16 => M::U16,
        T::U32 => M::U32,
        T::U64 => M::U64,
        T::U128 => M::U128,
        T::F32 => M::F32,
        T::F64 => M::F64,
        T::Bool => M::Bool,
        _ => M::I64,
    }
}

/// How one argument is passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CArg {
    /// Passed as its own type.
    Scalar(ScalarKind),
    /// In registers, one per piece. `align` is the struct's own alignment,
    /// which places it when it goes on the stack instead.
    Registers { pieces: Vec<Piece>, align: u32 },
    /// Copied onto the stack by the call itself (System V's large structs).
    /// `bytes` is rounded up to whole words; `align` is the struct's own.
    StackCopy { bytes: u32, align: u32 },
    /// The caller makes a copy of this many bytes and passes its address
    /// (AArch64 and Win64 large structs). A copy, because the callee may
    /// write to its parameter.
    ByAddress(u32),
    /// A 128-bit integer passed by the address of a copy (Win64).
    Int128ByAddress,
    /// A struct on a convention nothing here classifies.
    Unsupported,
}

/// How a struct comes back from a C function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CRet {
    /// Not a struct: returned as its own type.
    Scalar,
    /// A 128-bit integer in one vector register (Win64's `xmm0`).
    Int128InVector,
    /// In registers, one per piece, in the order the convention fills them.
    Registers(Vec<Piece>),
    /// The caller lends memory for the result and passes its address as a
    /// hidden argument; the callee writes the struct there.
    Indirect,
    /// A struct on a convention nothing here classifies.
    Unsupported,
}

/// How a call to one C function crosses the ABI: each argument, the result,
/// and the order the backend declares the arguments in. Only kept when that
/// isn't each argument as its own type, one after another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallPlan {
    pub args: Vec<CArg>,
    pub ret: CRet,
    pub slots: Vec<Slot>,
}

impl CallPlan {
    /// Whether every argument and the result cross as their own types, in
    /// order, so the backend's plain signature is already C's.
    pub fn is_plain(&self) -> bool {
        self.args.iter().all(|a| matches!(a, CArg::Scalar(_)))
            && matches!(self.ret, CRet::Scalar)
            && self.slots.iter().enumerate().all(|(i, s)| *s == Slot::Arg(i))
    }
}

/// One entry of the argument list as the backend declares it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// Argument `i`, in as many parameters as its plan takes.
    Arg(usize),
    /// A word nobody reads, filling an integer register C leaves empty.
    Pad,
    /// A double nobody reads, filling a float register C leaves empty.
    FloatPad,
}

/// One field, as classification sees it.
#[derive(Debug, Clone, Copy)]
pub struct AbiField {
    pub offset: u32,
    pub size: u32,
    pub is_float: bool,
}

/// Classify a parameter of checked type `ty`, given the program's struct
/// layouts. A type with no struct layout is a scalar.
pub fn classify(conv: CallConv, ty: &rask_types::Type, layouts: &[StructLayout]) -> CArg {
    match rask_layout::struct_for(ty, layouts) {
        Some(layout) => classify_struct(conv, layout, layouts),
        None => classify_scalar(conv, ScalarKind::of(ty)),
    }
}

/// Classify a non-struct argument.
pub fn classify_scalar(conv: CallConv, kind: ScalarKind) -> CArg {
    match (conv, kind) {
        // clang and gcc both pass `__int128` by address on Windows.
        (CallConv::Win64, ScalarKind::Int128) => CArg::Int128ByAddress,
        _ => CArg::Scalar(kind),
    }
}

/// Classify a non-struct result.
pub fn classify_scalar_return(conv: CallConv, kind: ScalarKind) -> CRet {
    match (conv, kind) {
        // And return it in `xmm0`, not `rax:rdx`.
        (CallConv::Win64, ScalarKind::Int128) => CRet::Int128InVector,
        _ => CRet::Scalar,
    }
}

/// The order a backend declares the arguments in, so each lands where C
/// reads it. `sret` says a struct-return address goes first. May rewrite an
/// argument's plan, see below.
///
/// C decides for a whole argument whether it goes in registers: when it
/// needs more of a class than are left (a 128-bit integer or a two-word
/// struct with one integer register left, a mixed struct with no float
/// register left), all of it goes on the stack. Cranelift decides per
/// parameter and would put the first half in the last register. So the
/// arguments C puts in registers are declared first, in source order, then
/// pads for the registers C leaves empty, then the arguments C puts on the
/// stack, in source order. A struct headed for the stack is declared as
/// plain words, which lay its bytes out as C does.
///
/// The conventions differ in what a register left over is for:
///
/// - System V gives it to a later argument that fits. For a 128-bit integer
///   that is gcc's reading of the psABI; clang 18 leaves it empty.
/// - AAPCS64 retires it (rules C.11 and C.13): every later argument of that
///   class goes on the stack. AAPCS64 also starts a 128-bit integer at an
///   even register, padding the odd one; Apple's convention doesn't.
///
/// Win64 passes each argument in one register or by address, so its order
/// never changes.
pub fn arrange(conv: CallConv, args: &mut [CArg], sret: bool) -> Vec<Slot> {
    let (int_total, sret_ints, retires) = match conv {
        CallConv::SysV64 => (6, u32::from(sret), false),
        // The struct-return address goes in `x8`, outside the eight.
        CallConv::Aapcs64 | CallConv::AppleArm64 => (8, 0, true),
        _ => return (0..args.len()).map(Slot::Arg).collect(),
    };
    let float_total = 8;
    // The next free register of each class, as C counts them.
    let (mut ints, mut floats) = (sret_ints, 0);
    // How many the declared parameters take, as Cranelift counts them.
    let (mut declared_ints, mut declared_floats) = (sret_ints, 0);
    let mut in_regs = Vec::with_capacity(args.len());
    let mut on_stack = Vec::new();
    for (i, arg) in args.iter_mut().enumerate() {
        let (g, f) = (gprs(arg), fprs(arg));
        if g == 0 && f == 0 {
            on_stack.push(Slot::Arg(i));
            continue;
        }
        let odd = conv == CallConv::Aapcs64 && g > 0 && aligned16(arg) && ints % 2 == 1;
        if odd && ints < int_total {
            in_regs.push(Slot::Pad);
            ints += 1;
            declared_ints += 1;
        }
        if ints + g <= int_total && floats + f <= float_total {
            in_regs.push(Slot::Arg(i));
            ints += g;
            floats += f;
            declared_ints += g;
            declared_floats += f;
            continue;
        }
        if retires {
            if g > 0 {
                ints = int_total;
            }
            if f > 0 {
                floats = float_total;
            }
        }
        if let CArg::Registers { pieces, align } = arg {
            *arg = CArg::Registers { pieces: words(pieces, *align), align: *align };
        }
        on_stack.push(Slot::Arg(i));
    }
    let stack_uses = |class: fn(&CArg) -> u32| {
        on_stack.iter().any(|s| matches!(s, Slot::Arg(i) if class(&args[*i]) > 0))
    };
    let mut slots = in_regs;
    // A struct System V sends through memory though it would fit in two
    // registers (a packed one, whose fields aren't aligned) reaches libffi
    // as two words, which it puts in integer registers while any are free.
    // Filling them leaves it only the stack, where C reads it.
    let small_copy = on_stack
        .iter()
        .any(|s| matches!(s, Slot::Arg(i) if matches!(args[*i], CArg::StackCopy { bytes, .. } if bytes <= 16)));
    if stack_uses(gprs) || small_copy {
        slots.extend((declared_ints..int_total).map(|_| Slot::Pad));
    }
    if stack_uses(fprs) {
        slots.extend((declared_floats..float_total).map(|_| Slot::FloatPad));
    }
    // An argument aligned to 16 (`__int128`, or a struct holding one or
    // declared `aligned(16)`) sits at a 16-byte offset on the stack. Neither
    // backend knows: Cranelift places a struct argument at the next word,
    // and the interpreter hands an I128 to libffi as a struct of two words,
    // which it aligns to 8 (#2303). A pad word where the next free offset is
    // an odd word puts it where C reads it. System V and AAPCS64 give every
    // argument whole words; Apple packs scalars by their own size and
    // alignment, so the offset is counted in bytes.
    let packed = conv == CallConv::AppleArm64;
    let mut offset = 0;
    for slot in on_stack {
        let Slot::Arg(i) = slot else { unreachable!("only arguments go on the stack") };
        let bytes = match &args[i] {
            CArg::Scalar(ScalarKind::Int128) => 16,
            CArg::Scalar(kind) if packed => kind.packed_bytes(),
            CArg::Registers { pieces, .. } => 8 * pieces.len() as u32,
            CArg::StackCopy { bytes, .. } => bytes.div_ceil(8) * 8,
            _ => 8,
        };
        let align = match &args[i] {
            _ if aligned16(&args[i]) => {
                if align_up(offset, 8) % 16 == 8 {
                    slots.push(Slot::Pad);
                    offset = align_up(offset, 8) + 8;
                }
                16
            }
            CArg::Scalar(kind) if packed => kind.packed_bytes(),
            _ => 8,
        };
        offset = align_up(offset, align) + bytes;
        slots.push(slot);
    }
    slots
}

/// Whether C aligns this argument to 16 bytes, where it goes by value.
fn aligned16(arg: &CArg) -> bool {
    match arg {
        CArg::Scalar(ScalarKind::Int128) => true,
        CArg::Registers { align, .. } | CArg::StackCopy { align, .. } => *align >= 16,
        _ => false,
    }
}

fn align_up(n: u32, align: u32) -> u32 {
    n.div_ceil(align) * align
}

/// A struct as the eight-byte words it occupies on the stack: all of it,
/// including a tail no register took. A struct's size is a multiple of its
/// alignment, so that tail only exists past 8, as in `{ long a }` aligned
/// to 16.
fn words(pieces: &[Piece], align: u32) -> Vec<Piece> {
    let end = align_up(pieces.last().map_or(0, |p| p.offset) + 8, align.max(8));
    (0..end / 8).map(|w| Piece { offset: w * 8, kind: PieceKind::Int }).collect()
}

/// Integer registers an argument takes when enough are free.
fn gprs(arg: &CArg) -> u32 {
    match arg {
        CArg::Scalar(ScalarKind::Int { .. }) | CArg::ByAddress(_) | CArg::Int128ByAddress | CArg::Unsupported => 1,
        CArg::Scalar(ScalarKind::Int128) => 2,
        CArg::Scalar(ScalarKind::Float { .. }) | CArg::StackCopy { .. } => 0,
        CArg::Registers { pieces, .. } => pieces.iter().filter(|p| p.kind == PieceKind::Int).count() as u32,
    }
}

/// Float registers an argument takes.
fn fprs(arg: &CArg) -> u32 {
    match arg {
        CArg::Scalar(ScalarKind::Float { .. }) => 1,
        CArg::Registers { pieces, .. } => pieces.iter().filter(|p| p.kind != PieceKind::Int).count() as u32,
        _ => 0,
    }
}

/// Classify an argument that is this struct.
pub fn classify_struct(conv: CallConv, layout: &StructLayout, layouts: &[StructLayout]) -> CArg {
    let mut fields = Vec::new();
    flatten_struct(layout, 0, layouts, &mut fields);
    classify_aggregate(conv, layout.size, layout.align, &fields)
}

/// Classify a result that is this struct.
pub fn classify_struct_return(conv: CallConv, layout: &StructLayout, layouts: &[StructLayout]) -> CRet {
    let mut fields = Vec::new();
    flatten_struct(layout, 0, layouts, &mut fields);
    classify_aggregate_return(conv, layout.size, layout.align, &fields)
}

/// Every scalar in the struct, at its absolute offset.
///
/// Both conventions look through nesting: `{Vec2 a; Vec2 b}` is four floats
/// to the ABI, and so is `{float v[2]; float w}` minus one. Reading only the
/// top-level fields counted a nested struct as "not a float", which put a
/// struct of float structs in integer registers everywhere (#1655).
fn flatten_struct(layout: &StructLayout, base: u32, layouts: &[StructLayout], out: &mut Vec<AbiField>) {
    for f in &layout.fields {
        flatten_field(&f.ty, f.is_float, base + f.offset, f.size, layouts, out);
    }
}

/// `is_float` is the layout's word on whether the scalars here are floats
/// (`FieldLayout::is_float`): it has seen through a nominal `type Meters =
/// f64`, which `ty` can't.
fn flatten_field(
    ty: &rask_types::Type,
    is_float: bool,
    offset: u32,
    size: u32,
    layouts: &[StructLayout],
    out: &mut Vec<AbiField>,
) {
    use rask_types::Type as T;
    match ty {
        T::Array { len: rask_types::ArrayLen::Known(0), .. } => {}
        T::Array { elem, len } => {
            let len = len.known().expect("a C struct field has a numbered length") as u32;
            let stride = size / len;
            for i in 0..len {
                flatten_field(elem, is_float, offset + i * stride, stride, layouts, out);
            }
        }
        // A generic's instance, found by its arguments: `Two<f64>` inside
        // another struct is two doubles, not one field of an unknown type.
        T::Named(_) | T::Generic { .. } | T::UnresolvedNamed(_) => match rask_layout::struct_for(ty, layouts) {
            Some(inner) => flatten_struct(inner, offset, layouts, out),
            None => out.push(AbiField { offset, size, is_float }),
        },
        _ => out.push(AbiField { offset, size, is_float }),
    }
}

/// Classify a result of checked type `ty`.
///
/// What fits in registers comes back in the same registers it would go out in
/// as an argument: System V's eight-byte pieces by class, AAPCS64's
/// homogeneous floats and integer pairs, Win64's one register for 1, 2, 4 or 8
/// bytes. What doesn't comes back through memory the caller lends, whose
/// address travels in the convention's own place (`rdi` on System V, `rcx` on
/// Win64, `x8` on AAPCS64) — the backend's struct-return argument.
pub fn classify_return(conv: CallConv, ty: &rask_types::Type, layouts: &[StructLayout]) -> CRet {
    match rask_layout::struct_for(ty, layouts) {
        Some(layout) => classify_struct_return(conv, layout, layouts),
        None => classify_scalar_return(conv, ScalarKind::of(ty)),
    }
}

/// Classify a struct result of `size` bytes, aligned to `align`, with these
/// fields.
pub fn classify_aggregate_return(conv: CallConv, size: u32, align: u32, fields: &[AbiField]) -> CRet {
    // Alignment only places an argument on the stack; a large result goes
    // in memory the caller lends, at any alignment.
    match classify_aggregate(conv, size, align.min(16), fields) {
        CArg::Registers { pieces, .. } => CRet::Registers(pieces),
        CArg::StackCopy { .. } | CArg::ByAddress(_) => CRet::Indirect,
        CArg::Scalar(_) => CRet::Scalar,
        CArg::Int128ByAddress => CRet::Int128InVector,
        CArg::Unsupported => CRet::Unsupported,
    }
}

/// Classify a struct of `size` bytes with these fields.
pub fn classify_aggregate(conv: CallConv, size: u32, align: u32, fields: &[AbiField]) -> CArg {
    match conv {
        CallConv::SysV64 => sysv(size, align, fields),
        CallConv::Aapcs64 | CallConv::AppleArm64 => aapcs64(size, align, fields),
        CallConv::Win64 => win64(size, align),
        CallConv::Unclassified => CArg::Unsupported,
    }
}

/// System V: sixteen bytes or less is cut into eight-byte pieces, each in a
/// vector register if everything in it is a float and an integer register
/// otherwise. Anything larger, or holding a field at an offset its own size
/// doesn't divide (a packed struct's), is copied onto the stack, at a
/// 16-byte offset when the struct is aligned to 16.
///
/// A struct aligned to more than 16 is refused: the compilers disagree on
/// where it goes on the stack, which itself is only aligned to 16.
fn sysv(size: u32, align: u32, fields: &[AbiField]) -> CArg {
    if align > 16 {
        return CArg::Unsupported;
    }
    let misaligned = fields.iter().any(|f| f.size.is_power_of_two() && f.offset % f.size != 0);
    if size > 16 || misaligned {
        return CArg::StackCopy { bytes: size.div_ceil(8) * 8, align };
    }
    // An eightbyte no field reaches, the tail of `{ long a }` aligned to
    // 16, has no class and takes no register.
    let pieces = (0..size.div_ceil(8).max(1))
        .map(|i| i * 8)
        .filter(|&offset| offset == 0 || fields.is_empty() || fields.iter().any(|f| overlaps(f, offset)))
        .map(|offset| {
            let kind = if piece_is_all_float(fields, offset) { PieceKind::Vector } else { PieceKind::Int };
            Piece { offset, kind }
        })
        .collect();
    CArg::Registers { pieces, align }
}

/// Whether `f` has bytes in the eightbyte starting at `start`.
fn overlaps(f: &AbiField, start: u32) -> bool {
    f.offset < start + 8 && f.offset + f.size > start
}

/// AAPCS64: one to four floats of one type (a homogeneous floating-point
/// aggregate) go one per float register. Otherwise sixteen bytes or less go
/// in integer registers, eight bytes each, whatever is in them, and anything
/// larger is passed by the address of a copy.
fn aapcs64(size: u32, align: u32, fields: &[AbiField]) -> CArg {
    let all_float = !fields.is_empty() && fields.iter().all(|f| f.is_float);
    let one_width = fields.windows(2).all(|w| w[0].size == w[1].size);
    if all_float && one_width && fields.len() <= 4 {
        let kind = if fields[0].size == 4 { PieceKind::F32 } else { PieceKind::F64 };
        let pieces = fields.iter().map(|f| Piece { offset: f.offset, kind }).collect();
        return CArg::Registers { pieces, align };
    }
    if size > 16 {
        return CArg::ByAddress(size);
    }
    let pieces = (0..size.div_ceil(8).max(1)).map(|i| Piece { offset: i * 8, kind: PieceKind::Int }).collect();
    CArg::Registers { pieces, align }
}

/// Win64: a struct of exactly 1, 2, 4 or 8 bytes goes in one integer
/// register, floats or not. Every other size is passed by the address of a
/// copy.
fn win64(size: u32, align: u32) -> CArg {
    match size {
        1 | 2 | 4 | 8 => CArg::Registers { pieces: vec![Piece { offset: 0, kind: PieceKind::Int }], align },
        _ => CArg::ByAddress(size),
    }
}

/// Whether every field touching the eight bytes at `start` is a float.
///
/// That is the whole System V vector test: a piece with one integer anywhere
/// in it goes in an integer register, however many floats sit beside it.
fn piece_is_all_float(fields: &[AbiField], start: u32) -> bool {
    let mut touched = false;
    for f in fields {
        if !overlaps(f, start) {
            continue;
        }
        touched = true;
        if !f.is_float {
            return false;
        }
    }
    touched
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(offset: u32, size: u32, is_float: bool) -> AbiField {
        AbiField { offset, size, is_float }
    }

    fn regs(pieces: &[(u32, PieceKind)]) -> CArg {
        CArg::Registers { pieces: pieces.iter().map(|&(offset, kind)| Piece { offset, kind }).collect(), align: 8 }
    }

    use PieceKind::*;

    const INT: CArg = CArg::Scalar(ScalarKind::Int { bytes: 8 });
    const WIDE: CArg = CArg::Scalar(ScalarKind::Int128);
    const FLOAT: CArg = CArg::Scalar(ScalarKind::Float { bytes: 8 });

    fn order(conv: CallConv, args: &[CArg]) -> Vec<Slot> {
        arrange(conv, &mut args.to_vec(), false)
    }

    /// `Some(i)` is argument `i`, `None` an integer pad, `Some(99)` a float pad.
    fn ids(ids: &[Option<usize>]) -> Vec<Slot> {
        ids.iter()
            .map(|i| match i {
                None => Slot::Pad,
                Some(99) => Slot::FloatPad,
                Some(i) => Slot::Arg(*i),
            })
            .collect()
    }

    #[test]
    fn a_word_after_an_i128_takes_the_last_sysv_register() {
        // Five words leave r9; the i128 goes on the stack and the word after it
        // takes r9, so it is declared ahead.
        let args = [INT, INT, INT, INT, INT, WIDE, INT];
        assert_eq!(
            order(CallConv::SysV64, &args),
            ids(&[Some(0), Some(1), Some(2), Some(3), Some(4), Some(6), Some(5)])
        );
        // The struct-return address counts as the first word.
        assert_eq!(
            arrange(CallConv::SysV64, &mut [INT, INT, INT, INT, WIDE, INT], true),
            ids(&[Some(0), Some(1), Some(2), Some(3), Some(5), Some(4)])
        );
        // With two registers left nothing moves.
        let args = [INT, INT, INT, INT, WIDE, INT];
        assert_eq!(order(CallConv::SysV64, &args), ids(&[Some(0), Some(1), Some(2), Some(3), Some(4), Some(5)]));
        // Floats keep their place among floats.
        let args = [INT, INT, INT, INT, INT, WIDE, FLOAT, INT];
        assert_eq!(
            order(CallConv::SysV64, &args),
            ids(&[Some(0), Some(1), Some(2), Some(3), Some(4), Some(6), Some(7), Some(5)])
        );
    }

    #[test]
    fn a_sysv_register_nobody_takes_is_padded() {
        // No later word: r9 stays empty, and a pad keeps the struct's first
        // word out of it.
        let mut args = [INT, INT, INT, INT, INT, regs(&[(0, Int), (8, Int)])];
        assert_eq!(
            arrange(CallConv::SysV64, &mut args, false),
            ids(&[Some(0), Some(1), Some(2), Some(3), Some(4), None, Some(5)])
        );
        // A mixed struct with no integer register left goes on the stack
        // whole, as words, and its float half doesn't take xmm0.
        let mut args = [INT, INT, INT, INT, INT, INT, regs(&[(0, Vector), (8, Int)]), INT];
        assert_eq!(
            arrange(CallConv::SysV64, &mut args, false),
            ids(&[Some(0), Some(1), Some(2), Some(3), Some(4), Some(5), Some(6), Some(7)])
        );
        assert_eq!(args[6], regs(&[(0, Int), (8, Int)]));
        // No float register left: the struct's integer half must not take one,
        // and a later float on the stack doesn't take what's left either.
        let mut args = [FLOAT, FLOAT, FLOAT, FLOAT, FLOAT, FLOAT, FLOAT, FLOAT, regs(&[(0, Vector), (8, Int)]), FLOAT, INT];
        let got = arrange(CallConv::SysV64, &mut args, false);
        let mut want: Vec<Option<usize>> = (0..8).map(Some).collect();
        want.push(Some(10));
        want.extend([None, None, None, None, None, Some(8), Some(9)]);
        assert_eq!(got, ids(&want));
    }

    #[test]
    fn a_mixed_struct_that_fits_keeps_its_place() {
        let stamp = regs(&[(0, Vector), (8, Int)]);
        let args = [INT, INT, INT, INT, INT, WIDE, FLOAT, stamp];
        assert_eq!(
            order(CallConv::SysV64, &args),
            ids(&[Some(0), Some(1), Some(2), Some(3), Some(4), Some(6), Some(7), Some(5)])
        );
    }

    #[test]
    fn a_two_word_struct_follows_the_same_rule() {
        let two = regs(&[(0, Int), (8, Int)]);
        let args = [INT, INT, INT, INT, INT, two.clone(), INT];
        assert_eq!(
            order(CallConv::SysV64, &args),
            ids(&[Some(0), Some(1), Some(2), Some(3), Some(4), Some(6), Some(5)])
        );
        let args = [INT, INT, INT, INT, INT, INT, INT, two.clone(), INT];
        assert_eq!(
            order(CallConv::Aapcs64, &args),
            ids(&[Some(0), Some(1), Some(2), Some(3), Some(4), Some(5), Some(6), None, Some(7), Some(8)])
        );
        // A struct doesn't start at an even register.
        assert_eq!(order(CallConv::Aapcs64, &[INT, two]), ids(&[Some(0), Some(1)]));
    }

    #[test]
    fn an_aapcs_float_struct_that_misses_retires_the_float_registers() {
        // Six doubles leave two float registers; a three-float struct needs
        // three, so it and the double after it go on the stack, the struct
        // as words.
        let tri = regs(&[(0, F32), (4, F32), (8, F32)]);
        let mut args = [FLOAT, FLOAT, FLOAT, FLOAT, FLOAT, FLOAT, tri, FLOAT];
        let got = arrange(CallConv::Aapcs64, &mut args, false);
        let want = ids(&[Some(0), Some(1), Some(2), Some(3), Some(4), Some(5), None, None, None, None, None, None, None, None, Some(99), Some(99), Some(6), Some(7)]);
        assert_eq!(got, want);
        assert_eq!(args[6], regs(&[(0, Int), (8, Int)]));
    }

    #[test]
    fn an_aapcs_i128_starts_at_an_even_register() {
        assert_eq!(order(CallConv::Aapcs64, &[INT, WIDE]), ids(&[Some(0), None, Some(1)]));
        assert_eq!(order(CallConv::Aapcs64, &[INT, INT, WIDE]), ids(&[Some(0), Some(1), Some(2)]));
        // Apple doesn't skip.
        assert_eq!(order(CallConv::AppleArm64, &[INT, WIDE]), ids(&[Some(0), Some(1)]));
    }

    #[test]
    fn an_i128_that_misses_x7_leaves_it_empty() {
        // Seven words leave x7; the i128 goes on the stack and so does every
        // word after it, on both AArch64 conventions.
        let args = [INT, INT, INT, INT, INT, INT, INT, WIDE, INT];
        let want = ids(&[Some(0), Some(1), Some(2), Some(3), Some(4), Some(5), Some(6), None, Some(7), Some(8)]);
        assert_eq!(order(CallConv::Aapcs64, &args), want);
        assert_eq!(order(CallConv::AppleArm64, &args), want);
    }

    #[test]
    fn an_i128_on_the_stack_starts_at_sixteen_bytes() {
        // One word on the stack ahead of it: a pad keeps the i128 off offset 8.
        let args = [INT, INT, INT, INT, INT, INT, INT, INT, INT, WIDE];
        let mut want: Vec<_> = (0..9).map(Some).collect();
        want.extend([None, Some(9)]);
        assert_eq!(order(CallConv::Aapcs64, &args), ids(&want));
        let args = [INT, INT, INT, INT, INT, INT, INT, WIDE];
        let mut want: Vec<_> = (0..7).map(Some).collect();
        want.extend([None, Some(7)]);
        assert_eq!(order(CallConv::SysV64, &args), ids(&want));
        // Two words ahead of it: already aligned.
        let args = [INT, INT, INT, INT, INT, INT, INT, INT, WIDE];
        assert_eq!(order(CallConv::SysV64, &args), (0..9).map(Slot::Arg).collect::<Vec<_>>());
    }

    #[test]
    fn a_struct_aligned_to_sixteen_starts_at_sixteen_bytes_on_the_stack() {
        // C's `struct { long a, b, c; } __attribute__((aligned(16)))` after
        // seven words: the seventh sits at offset 0, so a pad keeps the
        // struct off offset 8 (#3085).
        let al16 = CArg::StackCopy { bytes: 32, align: 16 };
        let mut args = vec![INT; 7];
        args.push(al16.clone());
        let mut want: Vec<_> = (0..7).map(Some).collect();
        want.extend([None, Some(7)]);
        assert_eq!(order(CallConv::SysV64, &args), ids(&want));
        // A struct only aligned to 8 goes straight after.
        args[7] = CArg::StackCopy { bytes: 32, align: 8 };
        assert_eq!(order(CallConv::SysV64, &args), (0..8).map(Slot::Arg).collect::<Vec<_>>());
        // So does a register struct aligned to 16 that missed the registers.
        let pair = CArg::Registers { pieces: vec![Piece { offset: 0, kind: Int }, Piece { offset: 8, kind: Int }], align: 16 };
        let args = [INT, INT, INT, INT, INT, INT, INT, pair];
        let mut want: Vec<_> = (0..7).map(Some).collect();
        want.extend([None, Some(7)]);
        assert_eq!(order(CallConv::SysV64, &args), ids(&want));
    }

    #[test]
    fn sysv_gives_an_all_padding_eightbyte_no_register() {
        // `struct { long a; } __attribute__((aligned(16)))`: 16 bytes, the
        // second eightbyte padding. C passes it in one register; on the
        // stack it still takes 16 bytes.
        let a = [AbiField { offset: 0, size: 8, is_float: false }];
        let one = CArg::Registers { pieces: vec![Piece { offset: 0, kind: Int }], align: 16 };
        assert_eq!(classify_aggregate(CallConv::SysV64, 16, 16, &a), one);
        let mut args = vec![INT; 6];
        args.extend([one, INT]);
        let mut want: Vec<_> = (0..6).map(Some).collect();
        want.extend([Some(6), Some(7)]);
        assert_eq!(order(CallConv::SysV64, &args), ids(&want));
        let mut args = vec![INT; 7];
        args.push(CArg::Registers { pieces: vec![Piece { offset: 0, kind: Int }], align: 16 });
        args.push(INT);
        let mut want: Vec<_> = (0..7).map(Some).collect();
        want.extend([None, Some(7), Some(8)]);
        assert_eq!(order(CallConv::SysV64, &args), ids(&want));
    }

    #[test]
    fn an_aapcs_struct_aligned_to_sixteen_starts_at_an_even_register() {
        let pair = CArg::Registers { pieces: vec![Piece { offset: 0, kind: Int }, Piece { offset: 8, kind: Int }], align: 16 };
        assert_eq!(order(CallConv::Aapcs64, &[INT, pair.clone()]), ids(&[Some(0), None, Some(1)]));
        assert_eq!(order(CallConv::Aapcs64, &[INT, INT, pair]), ids(&[Some(0), Some(1), Some(2)]));
    }

    #[test]
    fn sysv_sends_a_packed_struct_through_memory() {
        // `struct __attribute__((packed)) { char c; long x; }`: the long at
        // offset 1 is unaligned, which makes the whole struct MEMORY class,
        // small as it is.
        let pk = [f(0, 1, false), f(1, 8, false)];
        assert_eq!(classify_aggregate(CallConv::SysV64, 9, 1, &pk), CArg::StackCopy { bytes: 16, align: 1 });
        assert_eq!(classify_aggregate_return(CallConv::SysV64, 9, 1, &pk), CRet::Indirect);
        // Pads fill the integer registers C leaves empty, so libffi, which
        // sees two words, can't put it in them; the word after it still
        // goes in the first.
        let copy = CArg::StackCopy { bytes: 16, align: 1 };
        assert_eq!(order(CallConv::SysV64, &[copy, INT]), ids(&[Some(1), None, None, None, None, None, Some(0)]));
    }

    #[test]
    fn sysv_refuses_an_argument_aligned_past_sixteen_but_returns_it() {
        let one = [f(0, 8, false)];
        assert_eq!(classify_aggregate(CallConv::SysV64, 32, 32, &one), CArg::Unsupported);
        assert_eq!(classify_aggregate_return(CallConv::SysV64, 32, 32, &one), CRet::Indirect);
    }

    #[test]
    fn apple_counts_the_stack_in_bytes_before_an_i128() {
        // Eight words fill x0-x7; the i32s after them go on the stack.
        let int32 = CArg::Scalar(ScalarKind::Int { bytes: 4 });
        let mut args = vec![INT; 8];
        // Two i32s: eight bytes on Apple, two words elsewhere.
        args.extend([int32.clone(), int32.clone(), WIDE]);
        let plain: Vec<_> = (0..11).map(Slot::Arg).collect();
        let mut padded: Vec<_> = (0..10).map(Slot::Arg).collect();
        padded.extend([Slot::Pad, Slot::Arg(10)]);
        assert_eq!(order(CallConv::AppleArm64, &args), padded);
        assert_eq!(order(CallConv::Aapcs64, &args), plain);
        // Three: twelve bytes, which round up to sixteen, against three words.
        args.insert(10, int32);
        let plain: Vec<_> = (0..12).map(Slot::Arg).collect();
        let mut padded: Vec<_> = (0..11).map(Slot::Arg).collect();
        padded.extend([Slot::Pad, Slot::Arg(11)]);
        assert_eq!(order(CallConv::AppleArm64, &args), plain);
        assert_eq!(order(CallConv::Aapcs64, &args), padded);
    }

    #[test]
    fn win64_passes_an_i128_by_address_and_returns_it_in_xmm0() {
        assert_eq!(classify_scalar(CallConv::Win64, ScalarKind::Int128), CArg::Int128ByAddress);
        assert_eq!(classify_scalar_return(CallConv::Win64, ScalarKind::Int128), CRet::Int128InVector);
        assert_eq!(order(CallConv::Win64, &[INT, CArg::Int128ByAddress]), ids(&[Some(0), Some(1)]));
    }

    #[test]
    fn a_small_struct_comes_back_in_the_registers_it_goes_out_in() {
        let stamp = [f(0, 8, true), f(8, 8, false)];
        assert_eq!(
            classify_aggregate_return(CallConv::SysV64, 16, 8, &stamp),
            CRet::Registers(vec![Piece { offset: 0, kind: Vector }, Piece { offset: 8, kind: Int }])
        );
        let tri = [f(0, 4, true), f(4, 4, true), f(8, 4, true)];
        assert_eq!(
            classify_aggregate_return(CallConv::Aapcs64, 12, 8, &tri),
            CRet::Registers(tri.iter().map(|x| Piece { offset: x.offset, kind: F32 }).collect())
        );
        assert_eq!(
            classify_aggregate_return(CallConv::Win64, 8, 8, &[f(0, 4, false), f(4, 4, false)]),
            CRet::Registers(vec![Piece { offset: 0, kind: Int }])
        );
    }

    #[test]
    fn a_large_struct_comes_back_through_memory_the_caller_lends() {
        let triple = [f(0, 8, false), f(8, 8, false), f(16, 8, false)];
        assert_eq!(classify_aggregate_return(CallConv::SysV64, 24, 8, &triple), CRet::Indirect);
        assert_eq!(classify_aggregate_return(CallConv::Aapcs64, 24, 8, &triple), CRet::Indirect);
        // Win64 has no two-register case: twelve bytes is already memory.
        assert_eq!(classify_aggregate_return(CallConv::Win64, 12, 8, &triple[..2]), CRet::Indirect);
    }

    // The fixture shapes of c_struct.h, per convention.
    const RECT: (u32, [AbiField; 2]) = (8, [AbiField { offset: 0, size: 4, is_float: false }, AbiField { offset: 4, size: 4, is_float: false }]);

    #[test]
    fn sysv_two_ints_share_one_integer_piece() {
        assert_eq!(classify_aggregate(CallConv::SysV64, RECT.0, 8, &RECT.1), regs(&[(0, Int)]));
    }

    #[test]
    fn sysv_packs_two_floats_into_one_vector_piece() {
        let v = [f(0, 4, true), f(4, 4, true)];
        assert_eq!(classify_aggregate(CallConv::SysV64, 8, 8, &v), regs(&[(0, Vector)]));
    }

    #[test]
    fn sysv_an_int_beside_a_float_makes_the_piece_integer() {
        let v = [f(0, 4, false), f(4, 4, true)];
        assert_eq!(classify_aggregate(CallConv::SysV64, 8, 8, &v), regs(&[(0, Int)]));
    }

    #[test]
    fn sysv_sixteen_bytes_are_two_pieces_classified_apart() {
        let stamp = [f(0, 8, true), f(8, 8, false)];
        assert_eq!(classify_aggregate(CallConv::SysV64, 16, 8, &stamp), regs(&[(0, Vector), (8, Int)]));
    }

    #[test]
    fn sysv_copies_anything_larger_onto_the_stack_in_whole_words() {
        let fields = [f(0, 8, false), f(8, 8, false), f(16, 4, false)];
        assert_eq!(classify_aggregate(CallConv::SysV64, 20, 8, &fields), CArg::StackCopy { bytes: 24, align: 8 });
    }

    #[test]
    fn aapcs64_gives_each_float_of_a_float_struct_its_own_register() {
        let v = [f(0, 4, true), f(4, 4, true)];
        assert_eq!(classify_aggregate(CallConv::Aapcs64, 8, 8, &v), regs(&[(0, F32), (4, F32)]));
        let four = [f(0, 8, true), f(8, 8, true), f(16, 8, true), f(24, 8, true)];
        assert_eq!(
            classify_aggregate(CallConv::Aapcs64, 32, 8, &four),
            regs(&[(0, F64), (8, F64), (16, F64), (24, F64)])
        );
    }

    #[test]
    fn aapcs64_puts_a_mixed_struct_in_integer_registers() {
        let stamp = [f(0, 8, true), f(8, 8, false)];
        assert_eq!(classify_aggregate(CallConv::Aapcs64, 16, 8, &stamp), regs(&[(0, Int), (8, Int)]));
        // Floats of two widths aren't homogeneous.
        let mixed = [f(0, 4, true), f(8, 8, true)];
        assert_eq!(classify_aggregate(CallConv::Aapcs64, 16, 8, &mixed), regs(&[(0, Int), (8, Int)]));
    }

    #[test]
    fn aapcs64_passes_a_large_struct_by_the_address_of_a_copy() {
        let triple = [f(0, 8, false), f(8, 8, false), f(16, 8, false)];
        assert_eq!(classify_aggregate(CallConv::Aapcs64, 24, 8, &triple), CArg::ByAddress(24));
    }

    #[test]
    fn win64_registers_only_power_of_two_sizes_up_to_eight() {
        assert_eq!(classify_aggregate(CallConv::Win64, 8, 8, &[f(0, 4, true), f(4, 4, true)]), regs(&[(0, Int)]));
        assert_eq!(classify_aggregate(CallConv::Win64, 4, 8, &[f(0, 4, false)]), regs(&[(0, Int)]));
        assert_eq!(classify_aggregate(CallConv::Win64, 16, 8, &[f(0, 8, true), f(8, 8, true)]), CArg::ByAddress(16));
        assert_eq!(classify_aggregate(CallConv::Win64, 12, 8, &[f(0, 4, false), f(4, 4, false), f(8, 4, false)]), CArg::ByAddress(12));
    }

    /// The declaration a fixture's struct name stands for. Layouts are found
    /// by identity, so each name gets an id.
    fn id_of(name: &str) -> rask_types::TypeId {
        rask_types::TypeId(match name {
            "Vec2" => 1,
            "Seg" => 2,
            "Tri" => 3,
            "Rect" => 4,
            "Box" => 5,
            other => panic!("no id for fixture struct {other}"),
        })
    }

    /// What the layout pass records as `FieldLayout::is_float` for a plain
    /// type: a float, or an array of them.
    fn floats(ty: &rask_types::Type) -> bool {
        match ty {
            rask_types::Type::F32 | rask_types::Type::F64 => true,
            rask_types::Type::Array { elem, .. } => floats(elem),
            _ => false,
        }
    }

    fn layout(name: &str, size: u32, fields: &[(&str, rask_types::Type, u32, u32)]) -> StructLayout {
        use rask_layout::FieldLayout;
        StructLayout {
            key: Some(rask_layout::LayoutKey::of(id_of(name))),
            name: name.to_string(),
            size,
            align: 8,
            is_resource: false,
            fields: fields
                .iter()
                .enumerate()
                .map(|(i, (n, ty, offset, size))| FieldLayout {
                    name: n.to_string(),
                    ty: ty.clone(),
                    offset: *offset,
                    size: *size,
                    align: 4,
                    attrs: vec![],
                    has_declared_default: false,
                    is_public: true,
                    serialized: true,
                    decl_index: i as u32,
                    is_type_param: false,
                    is_float: floats(ty),
                    bits: None,
                })
                .collect(),
        }
    }

    fn named(n: &str) -> rask_types::Type {
        rask_types::Type::Named(id_of(n))
    }

    #[test]
    fn floats_behind_a_nested_struct_are_still_floats() {
        use rask_types::Type as T;
        let layouts = [
            layout("Vec2", 8, &[("x", T::F32, 0, 4), ("y", T::F32, 4, 4)]),
            layout("Seg", 16, &[("a", named("Vec2"), 0, 8), ("b", named("Vec2"), 8, 8)]),
        ];
        let seg = named("Seg");
        assert_eq!(classify(CallConv::SysV64, &seg, &layouts), regs(&[(0, Vector), (8, Vector)]));
        assert_eq!(
            classify(CallConv::Aapcs64, &seg, &layouts),
            regs(&[(0, F32), (4, F32), (8, F32), (12, F32)])
        );
    }

    #[test]
    fn floats_behind_an_array_are_still_floats() {
        use rask_types::Type as T;
        let arr = T::Array { elem: Box::new(T::F32), len: 2.into() };
        let layouts = [layout("Tri", 12, &[("v", arr, 0, 8), ("w", T::F32, 8, 4)])];
        let tri = named("Tri");
        assert_eq!(classify(CallConv::SysV64, &tri, &layouts), regs(&[(0, Vector), (8, Vector)]));
        assert_eq!(classify(CallConv::Aapcs64, &tri, &layouts), regs(&[(0, F32), (4, F32), (8, F32)]));
    }

    /// A generic struct nested in another is found by its arguments, and a
    /// float behind a nominal type is the layout's word (`is_float`), not
    /// something the field's type says (#1858).
    #[test]
    fn a_generic_field_is_read_by_its_arguments() {
        use rask_types::{GenericArg, Type as T};
        let two = rask_types::TypeId(7);
        let args = vec![GenericArg::Type(Box::new(T::F64))];
        let mut inner = layout("Vec2", 16, &[("x", T::F64, 0, 8), ("y", T::F64, 8, 8)]);
        inner.key = Some(rask_layout::LayoutKey::instance(two, vec![T::F64]));
        let mut outer = layout("Box", 16, &[("a", T::Generic { base: two, args }, 0, 16)]);
        outer.key = Some(rask_layout::LayoutKey::of(id_of("Box")));
        let layouts = [inner, outer];
        assert_eq!(
            classify(CallConv::SysV64, &named("Box"), &layouts),
            regs(&[(0, Vector), (8, Vector)])
        );

        // A nominal over `f64`: `ty` is a name, the flag says float.
        let mut meters = layout("Rect", 8, &[("w", T::Named(rask_types::TypeId(9)), 0, 8)]);
        meters.fields[0].is_float = true;
        assert_eq!(classify(CallConv::SysV64, &named("Rect"), &[meters]), regs(&[(0, Vector)]));
    }

    #[test]
    fn an_int_inside_a_nested_struct_makes_its_piece_integer() {
        use rask_types::Type as T;
        let layouts = [
            layout("Rect", 8, &[("w", T::I32, 0, 4), ("h", T::I32, 4, 4)]),
            layout("Box", 16, &[("origin", named("Vec2"), 0, 8), ("extent", named("Rect"), 8, 8)]),
            layout("Vec2", 8, &[("x", T::F32, 0, 4), ("y", T::F32, 4, 4)]),
        ];
        let b = named("Box");
        assert_eq!(classify(CallConv::SysV64, &b, &layouts), regs(&[(0, Vector), (8, Int)]));
        assert_eq!(classify(CallConv::Aapcs64, &b, &layouts), regs(&[(0, Int), (8, Int)]));
    }

    #[test]
    fn a_scalar_parameter_is_left_alone() {
        assert_eq!(classify(CallConv::SysV64, &rask_types::Type::I32, &[]), CArg::Scalar(ScalarKind::Int { bytes: 4 }));
    }

    #[test]
    fn a_pointer_to_a_struct_is_still_a_pointer() {
        let ptr = rask_types::Type::RawPtr(Box::new(named("Rect")));
        assert_eq!(classify(CallConv::Aapcs64, &ptr, &[]), CArg::Scalar(ScalarKind::Int { bytes: 8 }));
    }

    #[test]
    fn an_unclassified_convention_refuses_a_struct() {
        assert_eq!(classify_aggregate(CallConv::Unclassified, RECT.0, 8, &RECT.1), CArg::Unsupported);
    }
}
