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

use rask_layout::StructLayout;

/// The calling conventions a struct argument is classified for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallConv {
    /// x86-64 Linux, macOS, BSD.
    SysV64,
    /// AArch64 Linux and macOS (AAPCS64; Apple's differs in ways that don't
    /// touch struct arguments).
    Aapcs64,
    /// x86-64 Windows.
    Win64,
    /// Anything else. A struct argument is refused rather than guessed.
    Unclassified,
}

impl CallConv {
    /// The convention for a target, from a triple's architecture and OS as
    /// `target_lexicon` spells them.
    pub fn for_target(arch: &str, os: &str) -> Self {
        match (arch, os) {
            ("x86_64", "windows") => CallConv::Win64,
            ("x86_64", _) => CallConv::SysV64,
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

/// How one argument is passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CArg {
    /// Not a struct: passed as its own type.
    Scalar,
    /// In registers, one per piece.
    Registers(Vec<Piece>),
    /// Copied onto the stack by the call itself (System V's large structs).
    /// The size is rounded up to whole words.
    StackCopy(u32),
    /// The caller makes a copy of this many bytes and passes its address
    /// (AArch64 and Win64 large structs). A copy, because the callee may
    /// write to its parameter.
    ByAddress(u32),
    /// A struct on a convention nothing here classifies.
    Unsupported,
}

/// How a struct comes back from a C function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CRet {
    /// Not a struct: returned as its own type.
    Scalar,
    /// In registers, one per piece, in the order the convention fills them.
    Registers(Vec<Piece>),
    /// The caller lends memory for the result and passes its address as a
    /// hidden argument; the callee writes the struct there.
    Indirect,
    /// A struct on a convention nothing here classifies.
    Unsupported,
}

/// How a call to one C function crosses the ABI: each argument, and the
/// result. Only kept for functions with a struct somewhere in the signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallPlan {
    pub args: Vec<CArg>,
    pub ret: CRet,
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
        None => CArg::Scalar,
    }
}

/// Classify an argument that is this struct.
pub fn classify_struct(conv: CallConv, layout: &StructLayout, layouts: &[StructLayout]) -> CArg {
    let mut fields = Vec::new();
    flatten_struct(layout, 0, layouts, &mut fields);
    classify_aggregate(conv, layout.size, &fields)
}

/// Classify a result that is this struct.
pub fn classify_struct_return(conv: CallConv, layout: &StructLayout, layouts: &[StructLayout]) -> CRet {
    let mut fields = Vec::new();
    flatten_struct(layout, 0, layouts, &mut fields);
    classify_aggregate_return(conv, layout.size, &fields)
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
        None => CRet::Scalar,
    }
}

/// Classify a struct result of `size` bytes with these fields.
pub fn classify_aggregate_return(conv: CallConv, size: u32, fields: &[AbiField]) -> CRet {
    match classify_aggregate(conv, size, fields) {
        CArg::Registers(pieces) => CRet::Registers(pieces),
        CArg::StackCopy(_) | CArg::ByAddress(_) => CRet::Indirect,
        CArg::Scalar => CRet::Scalar,
        CArg::Unsupported => CRet::Unsupported,
    }
}

/// Classify a struct of `size` bytes with these fields.
pub fn classify_aggregate(conv: CallConv, size: u32, fields: &[AbiField]) -> CArg {
    match conv {
        CallConv::SysV64 => sysv(size, fields),
        CallConv::Aapcs64 => aapcs64(size, fields),
        CallConv::Win64 => win64(size),
        CallConv::Unclassified => CArg::Unsupported,
    }
}

/// System V: sixteen bytes or less is cut into eight-byte pieces, each in a
/// vector register if everything in it is a float and an integer register
/// otherwise. Anything larger is copied onto the stack.
fn sysv(size: u32, fields: &[AbiField]) -> CArg {
    if size > 16 {
        return CArg::StackCopy(size.div_ceil(8) * 8);
    }
    let pieces = (0..size.div_ceil(8).max(1))
        .map(|i| {
            let offset = i * 8;
            let kind = if piece_is_all_float(fields, offset) { PieceKind::Vector } else { PieceKind::Int };
            Piece { offset, kind }
        })
        .collect();
    CArg::Registers(pieces)
}

/// AAPCS64: one to four floats of one type (a homogeneous floating-point
/// aggregate) go one per float register. Otherwise sixteen bytes or less go
/// in integer registers, eight bytes each, whatever is in them, and anything
/// larger is passed by the address of a copy.
fn aapcs64(size: u32, fields: &[AbiField]) -> CArg {
    let all_float = !fields.is_empty() && fields.iter().all(|f| f.is_float);
    let one_width = fields.windows(2).all(|w| w[0].size == w[1].size);
    if all_float && one_width && fields.len() <= 4 {
        let kind = if fields[0].size == 4 { PieceKind::F32 } else { PieceKind::F64 };
        return CArg::Registers(fields.iter().map(|f| Piece { offset: f.offset, kind }).collect());
    }
    if size > 16 {
        return CArg::ByAddress(size);
    }
    CArg::Registers((0..size.div_ceil(8).max(1)).map(|i| Piece { offset: i * 8, kind: PieceKind::Int }).collect())
}

/// Win64: a struct of exactly 1, 2, 4 or 8 bytes goes in one integer
/// register, floats or not. Every other size is passed by the address of a
/// copy.
fn win64(size: u32) -> CArg {
    match size {
        1 | 2 | 4 | 8 => CArg::Registers(vec![Piece { offset: 0, kind: PieceKind::Int }]),
        _ => CArg::ByAddress(size),
    }
}

/// Whether every field touching the eight bytes at `start` is a float.
///
/// That is the whole System V vector test: a piece with one integer anywhere
/// in it goes in an integer register, however many floats sit beside it.
fn piece_is_all_float(fields: &[AbiField], start: u32) -> bool {
    let end = start + 8;
    let mut touched = false;
    for f in fields {
        if f.offset >= end || f.offset + f.size <= start {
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
        CArg::Registers(pieces.iter().map(|&(offset, kind)| Piece { offset, kind }).collect())
    }

    use PieceKind::*;

    #[test]
    fn a_small_struct_comes_back_in_the_registers_it_goes_out_in() {
        let stamp = [f(0, 8, true), f(8, 8, false)];
        assert_eq!(
            classify_aggregate_return(CallConv::SysV64, 16, &stamp),
            CRet::Registers(vec![Piece { offset: 0, kind: Vector }, Piece { offset: 8, kind: Int }])
        );
        let tri = [f(0, 4, true), f(4, 4, true), f(8, 4, true)];
        assert_eq!(
            classify_aggregate_return(CallConv::Aapcs64, 12, &tri),
            CRet::Registers(tri.iter().map(|x| Piece { offset: x.offset, kind: F32 }).collect())
        );
        assert_eq!(
            classify_aggregate_return(CallConv::Win64, 8, &[f(0, 4, false), f(4, 4, false)]),
            CRet::Registers(vec![Piece { offset: 0, kind: Int }])
        );
    }

    #[test]
    fn a_large_struct_comes_back_through_memory_the_caller_lends() {
        let triple = [f(0, 8, false), f(8, 8, false), f(16, 8, false)];
        assert_eq!(classify_aggregate_return(CallConv::SysV64, 24, &triple), CRet::Indirect);
        assert_eq!(classify_aggregate_return(CallConv::Aapcs64, 24, &triple), CRet::Indirect);
        // Win64 has no two-register case: twelve bytes is already memory.
        assert_eq!(classify_aggregate_return(CallConv::Win64, 12, &triple[..2]), CRet::Indirect);
    }

    // The fixture shapes of c_struct.h, per convention.
    const RECT: (u32, [AbiField; 2]) = (8, [AbiField { offset: 0, size: 4, is_float: false }, AbiField { offset: 4, size: 4, is_float: false }]);

    #[test]
    fn sysv_two_ints_share_one_integer_piece() {
        assert_eq!(classify_aggregate(CallConv::SysV64, RECT.0, &RECT.1), regs(&[(0, Int)]));
    }

    #[test]
    fn sysv_packs_two_floats_into_one_vector_piece() {
        let v = [f(0, 4, true), f(4, 4, true)];
        assert_eq!(classify_aggregate(CallConv::SysV64, 8, &v), regs(&[(0, Vector)]));
    }

    #[test]
    fn sysv_an_int_beside_a_float_makes_the_piece_integer() {
        let v = [f(0, 4, false), f(4, 4, true)];
        assert_eq!(classify_aggregate(CallConv::SysV64, 8, &v), regs(&[(0, Int)]));
    }

    #[test]
    fn sysv_sixteen_bytes_are_two_pieces_classified_apart() {
        let stamp = [f(0, 8, true), f(8, 8, false)];
        assert_eq!(classify_aggregate(CallConv::SysV64, 16, &stamp), regs(&[(0, Vector), (8, Int)]));
    }

    #[test]
    fn sysv_copies_anything_larger_onto_the_stack_in_whole_words() {
        let fields = [f(0, 8, false), f(8, 8, false), f(16, 4, false)];
        assert_eq!(classify_aggregate(CallConv::SysV64, 20, &fields), CArg::StackCopy(24));
    }

    #[test]
    fn aapcs64_gives_each_float_of_a_float_struct_its_own_register() {
        let v = [f(0, 4, true), f(4, 4, true)];
        assert_eq!(classify_aggregate(CallConv::Aapcs64, 8, &v), regs(&[(0, F32), (4, F32)]));
        let four = [f(0, 8, true), f(8, 8, true), f(16, 8, true), f(24, 8, true)];
        assert_eq!(
            classify_aggregate(CallConv::Aapcs64, 32, &four),
            regs(&[(0, F64), (8, F64), (16, F64), (24, F64)])
        );
    }

    #[test]
    fn aapcs64_puts_a_mixed_struct_in_integer_registers() {
        let stamp = [f(0, 8, true), f(8, 8, false)];
        assert_eq!(classify_aggregate(CallConv::Aapcs64, 16, &stamp), regs(&[(0, Int), (8, Int)]));
        // Floats of two widths aren't homogeneous.
        let mixed = [f(0, 4, true), f(8, 8, true)];
        assert_eq!(classify_aggregate(CallConv::Aapcs64, 16, &mixed), regs(&[(0, Int), (8, Int)]));
    }

    #[test]
    fn aapcs64_passes_a_large_struct_by_the_address_of_a_copy() {
        let triple = [f(0, 8, false), f(8, 8, false), f(16, 8, false)];
        assert_eq!(classify_aggregate(CallConv::Aapcs64, 24, &triple), CArg::ByAddress(24));
    }

    #[test]
    fn win64_registers_only_power_of_two_sizes_up_to_eight() {
        assert_eq!(classify_aggregate(CallConv::Win64, 8, &[f(0, 4, true), f(4, 4, true)]), regs(&[(0, Int)]));
        assert_eq!(classify_aggregate(CallConv::Win64, 4, &[f(0, 4, false)]), regs(&[(0, Int)]));
        assert_eq!(classify_aggregate(CallConv::Win64, 16, &[f(0, 8, true), f(8, 8, true)]), CArg::ByAddress(16));
        assert_eq!(classify_aggregate(CallConv::Win64, 12, &[f(0, 4, false), f(4, 4, false), f(8, 4, false)]), CArg::ByAddress(12));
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
            align: 4,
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
        assert_eq!(classify(CallConv::SysV64, &rask_types::Type::I32, &[]), CArg::Scalar);
    }

    #[test]
    fn a_pointer_to_a_struct_is_still_a_pointer() {
        let ptr = rask_types::Type::RawPtr(Box::new(named("Rect")));
        assert_eq!(classify(CallConv::Aapcs64, &ptr, &[]), CArg::Scalar);
    }

    #[test]
    fn an_unclassified_convention_refuses_a_struct() {
        assert_eq!(classify_aggregate(CallConv::Unclassified, RECT.0, &RECT.1), CArg::Unsupported);
    }
}
