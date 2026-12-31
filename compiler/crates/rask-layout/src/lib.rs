// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Memory layout: sizes, alignments and field offsets. The one size model;
//! the checker's copy rule, monomorphization and the backends all read it.

use rask_types::{GenericArg, Type, LangItem, TypeDef, TypeId};
use std::collections::HashMap;

mod shape;
pub use shape::{
    align_of, array_layout, MAX_VALUE_SIZE, fat_pointer, payload_offset_of, simd_layout, size_align_of, size_of, tuple_layout,
    tuple_offsets, widest, wrapper_of, Shape, Shaped, BUFFER_SIZE_ALIGN,
};
use shape::align_up;

/// What a layout is keyed by: the type's declaration and, for one instance of
/// a generic type, its arguments. No arguments is the declaration's own
/// layout, the shared one for a generic type.
///
/// By identity, never by name. Two types can share a name (a program's
/// `interface Parser` and the stdlib's `cli.Parser` struct), and one type can
/// be spelled two ways.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LayoutKey {
    pub id: TypeId,
    pub args: Vec<Type>,
}

impl LayoutKey {
    /// The declaration's own layout.
    pub fn of(id: TypeId) -> Self {
        Self { id, args: Vec::new() }
    }

    /// One instance of a generic declaration.
    pub fn instance(id: TypeId, args: Vec<Type>) -> Self {
        Self { id, args }
    }

    /// The checked type this key lays out.
    pub fn ty(&self) -> Type {
        if self.args.is_empty() {
            return Type::Named(self.id);
        }
        Type::Generic {
            base: self.id,
            args: self.args.iter().map(|t| GenericArg::Type(Box::new(t.clone()))).collect(),
        }
    }
}

/// What `settle` does with a part of a type that has no layout: a type
/// parameter, an inference variable nobody solved, a projection, an error.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Unsolved {
    /// No answer: the type has no layout yet.
    Refuse,
    /// A word, the size the shared layout gives a parameter. For a question
    /// that has to be answered inside a generic body (the copy rule).
    Word,
    /// Keep parameter names, so a declaration's field types can have the
    /// arguments written in (pass `no_params`). Anything else unsolved is a
    /// word.
    KeepParams,
}

/// Which spelled names are type parameters where a type is being asked about.
/// The caller knows its scope: the checker tracks it, the ownership pass knows
/// the function it walks, and a concrete type has none.
pub type IsParam<'a> = &'a dyn Fn(&str) -> bool;

/// No type parameters in scope: a concrete type.
pub fn no_params(_: &str) -> bool {
    false
}

/// A checked type with its unsolved parts settled, ready to size. `None` only
/// under `Unsolved::Refuse`, for a type with no layout.
pub fn settle(ty: &Type, unsolved: Unsolved, is_param: IsParam) -> Option<Type> {
    let go = |t: &Type| settle(t, unsolved, is_param);
    let each = |tys: &[Type]| tys.iter().map(go).collect::<Option<Vec<_>>>();
    let args_of = |args: &[GenericArg]| {
        args.iter()
            .map(|a| match a {
                GenericArg::Type(t) => Some(GenericArg::Type(Box::new(go(t)?))),
            })
            .collect::<Option<Vec<_>>>()
    };
    let word = || match unsolved {
        Unsolved::Refuse => None,
        Unsolved::Word | Unsolved::KeepParams => Some(Type::I64),
    };
    Some(match ty {
        Type::Var(_) | Type::Assoc { .. } | Type::Error => return word(),
        Type::UnresolvedNamed(name) if is_param(name) => return word(),
        Type::Generic { base, args } => Type::Generic { base: *base, args: args_of(args)? },
        Type::UnresolvedGeneric { name, args } => Type::UnresolvedGeneric { name: name.clone(), args: args_of(args)? },
        Type::Heap(inner) => Type::Heap(Box::new(go(inner)?)),
        Type::Tuple(elems) => Type::Tuple(each(elems)?),
        Type::Union(members) => Type::Union(each(members)?),
        Type::Array { elem, len } => Type::Array { elem: Box::new(go(elem)?), len: len.map_opt(|t| go(t))? },
        Type::Result { ok, err } => Type::Result { ok: Box::new(go(ok)?), err: Box::new(go(err)?) },
        Type::RawPtr(inner) => Type::RawPtr(Box::new(go(inner)?)),
        t @ Type::InterfaceObject { .. } => t.try_map_interface_args(|a| go(a))?,
        Type::SimdVector { elem, lanes } => Type::SimdVector { elem: Box::new(go(elem)?), lanes: lanes.map_opt(|t| go(t))? },
        other => other.clone(),
    })
}

/// A declaration's field type as layout reads it: parameters kept, anything
/// else the checker left open a word.
fn declared(ty: &Type) -> Type {
    settle(ty, Unsolved::KeepParams, &no_params).expect("keeping parameters always answers")
}

/// Already-computed type layouts, by `LayoutKey`, for one target.
///
/// The target is the cache's because every layout in it was computed for it: a
/// struct holding a `Vec` is 8 bytes bigger on a 64-bit target than on a 32-bit
/// one, and so is everything holding that struct. Real layouts are for the
/// target being compiled for (`LayoutCache::new`). The copy rule measures with
/// 8-byte pointers on every target (`mem.value/VS7a`), so a type copies
/// everywhere or nowhere (`LayoutCache::for_copy_rule`).
#[derive(Debug, Clone)]
pub struct LayoutCache {
    sizes: HashMap<LayoutKey, (u32, u32)>,
    /// Handles whose `T?` is the address with null for `none`
    /// (`@handle(niche)`): `Link`.
    niches: std::collections::HashSet<TypeId>,
    /// Nominal types that wrap a float, so a field of one is a float to the C
    /// ABI (`FieldLayout::is_float`).
    float_nominals: std::collections::HashSet<TypeId>,
    target: rask_ast::Target,
    /// Whether a size that has to be guessed is worth a warning. Codegen's
    /// is: the guess is in the binary. The copy rule's isn't: it sizes
    /// generic bodies on purpose, where a `comptime N` length has no number
    /// and counts as a word just as a type parameter does (`mem.value/VS7a`).
    /// It warned "array length `i64` is not known yet" on every program
    /// that moved a `Buf<N>` inside `extend Buf<N>`.
    warns: bool,
}

impl LayoutCache {
    /// For the target being compiled for.
    pub fn new(target: rask_ast::Target) -> Self {
        Self { sizes: HashMap::new(), niches: Default::default(), float_nominals: Default::default(), target, warns: true }
    }

    /// For the copy rule and `@copies`: 64-bit pointers whatever the target,
    /// and a guessed size counted as a word without a warning.
    pub fn for_copy_rule() -> Self {
        Self { warns: false, ..Self::new(rask_ast::Target::LP64) }
    }

    /// Bytes in a pointer, and its alignment.
    pub fn word(&self) -> u32 {
        self.target.word()
    }

    pub fn target(&self) -> rask_ast::Target {
        self.target
    }

    pub fn get(&self, key: &LayoutKey) -> Option<(u32, u32)> {
        self.sizes.get(key).copied()
    }

    pub fn contains(&self, key: &LayoutKey) -> bool {
        self.sizes.contains_key(key)
    }

    pub fn insert(&mut self, key: LayoutKey, size_align: (u32, u32)) {
        self.sizes.insert(key, size_align);
    }

    /// Record a type whose size its declaration states rather than its fields:
    /// a runtime handle is a word (`@handle`), a runtime scalar is that scalar
    /// (`@runtime_scalar(i64)`). Returns whether `def` was one, in which case
    /// there is nothing to lay out.
    pub fn note_declared_size(&mut self, id: TypeId, def: &TypeDef) -> bool {
        let TypeDef::Struct { .. } = def else { return false };
        if let Some(handle) = def.runtime_handle() {
            if handle.niche {
                self.niches.insert(id);
            }
            let w = self.word();
            self.insert(LayoutKey::of(id), (w, w));
            return true;
        }
        // A sequence is nominal in the checker and a closure at run time:
        // one code pointer, as MIR's `FuncPtr` for it says.
        if matches!(def.lang_item(), Some(LangItem::Sequence | LangItem::SequenceMut)) {
            let w = self.word();
            self.insert(LayoutKey::of(id), (w, w));
            return true;
        }
        match def.runtime_scalar().and_then(|t| t.scalar_bytes()) {
            Some(n) => {
                self.insert(LayoutKey::of(id), (n, n));
                true
            }
            None => false,
        }
    }

    /// Record that nominal type `id` is a float underneath, when `underlying`
    /// (what it's declared over) is one.
    pub fn note_nominal(&mut self, id: TypeId, underlying: &Type) {
        if self.is_float(underlying) {
            self.float_nominals.insert(id);
        }
    }

    /// Whether `ty` is a float to the C ABI: `f32`, `f64`, a nominal type over
    /// one, or an array of them.
    pub fn is_float(&self, ty: &Type) -> bool {
        match ty {
            Type::F32 | Type::F64 => true,
            Type::UnresolvedNamed(n) => matches!(n.as_str(), "f32" | "f64"),
            Type::Named(id) => self.float_nominals.contains(id),
            Type::Array { elem, .. } => self.is_float(elem),
            _ => false,
        }
    }

    fn is_niche(&self, id: TypeId) -> bool {
        self.niches.contains(&id)
    }
}

/// The struct layout a checked type is laid out by: an instance's own when one
/// was made, else the declaration's. Found by identity only: a type that is
/// still a spelled name has no layout here, because the same name can mean two
/// types and one type can be spelled two ways.
pub fn struct_for<'a>(ty: &Type, layouts: &'a [StructLayout]) -> Option<&'a StructLayout> {
    struct_index_for(ty, layouts).map(|i| &layouts[i])
}

/// `struct_for` for enums.
pub fn enum_for<'a>(ty: &Type, layouts: &'a [EnumLayout]) -> Option<&'a EnumLayout> {
    enum_index_for(ty, layouts).map(|i| &layouts[i])
}

/// `struct_for`, giving the layout's position: what MIR's layout ids are.
pub fn struct_index_for(ty: &Type, layouts: &[StructLayout]) -> Option<usize> {
    index_for(ty, layouts, |l| l.key.as_ref())
}

/// `struct_index_for` for enums.
pub fn enum_index_for(ty: &Type, layouts: &[EnumLayout]) -> Option<usize> {
    index_for(ty, layouts, |l| l.key.as_ref())
}

fn index_for<L>(ty: &Type, layouts: &[L], key_of: impl Fn(&L) -> Option<&LayoutKey>) -> Option<usize> {
    let by_key = |key: &LayoutKey| layouts.iter().position(|l| key_of(l) == Some(key));
    let type_args = |args: &[GenericArg]| -> Vec<Type> {
        args.iter()
            .filter_map(|a| match a {
                GenericArg::Type(t) => Some((**t).clone()),
            })
            .collect()
    };
    match ty {
        Type::Named(id) => by_key(&LayoutKey::of(*id)),
        Type::Generic { base, args } => {
            by_key(&LayoutKey::instance(*base, type_args(args))).or_else(|| by_key(&LayoutKey::of(*base)))
        }
        _ => None,
    }
}

/// Struct memory layout
#[derive(Debug, Clone)]
pub struct StructLayout {
    /// Which type and arguments this lays out, when it lays out a declared
    /// type: what a reader holding a checked type finds it by (`struct_for`).
    pub key: Option<LayoutKey>,
    pub name: String,
    pub size: u32,
    pub align: u32,
    pub fields: Vec<FieldLayout>,
    /// Declared `@resource`, so its values must be consumed exactly once
    /// (mem.linear/L1).
    ///
    /// The compiler enforces that for named bindings; no container may hold a
    /// linear value at all (`mem.resource-types/RC1`-RC3).
    pub is_resource: bool,
}

impl StructLayout {
    /// The fields in the order the struct declares them, each with its index
    /// in `fields` (its layout slot). `@layout(Rask)` reorders by alignment,
    /// and anything a reader sees field by field (a serializer's keys,
    /// `reflect.fields<T>()`) follows the declaration (#1083, #1961).
    pub fn fields_in_declaration_order(&self) -> Vec<(usize, &FieldLayout)> {
        let mut ordered: Vec<(usize, &FieldLayout)> = self.fields.iter().enumerate().collect();
        ordered.sort_by_key(|(_, f)| f.decl_index);
        ordered
    }
}

/// Field layout within struct
#[derive(Debug, Clone)]
pub struct FieldLayout {
    pub name: String,
    pub ty: Type,
    pub offset: u32,
    pub size: u32,
    pub align: u32,
    /// Field annotations, verbatim (`rename("user_name")`, `no_serialize`, …).
    /// Serialization reads these — see `rask_ast::decl::field_attrs`.
    pub attrs: Vec<rask_ast::attr::Attr>,
    /// Whether the field has a declared default value (`x: T = v`). Separate
    /// from `@default(...)` in `attrs`, which is a decode-only override
    /// (`type.structs/FD6`) — `reflect.fields<T>()`'s `has_default` is true
    /// for either.
    pub has_declared_default: bool,
    /// V5 visibility. Carried because `reflect.fields<T>()` reports it: without
    /// it the native side had nothing to read and answered `true` for every
    /// field, so a `private` one looked public there and not on the
    /// interpreter (std.encoding/E13).
    pub is_public: bool,
    /// Part of the wire form: not `private`, not `@no_serialize`
    /// (std.encoding/E13, E19). Encoders, decoders and `reflect.fields<T>()`
    /// read this rather than working it out again.
    pub serialized: bool,
    /// Where the field sits in the *declaration*, which is not where it sits in
    /// memory: `@layout(Rask)` reorders by alignment (S1/L4).
    ///
    /// `reflect.fields<T>()` reports declaration order, because that is what the
    /// author wrote and what a serializer's key order follows. It used to walk
    /// the layout, and matched by accident: every field had the same alignment
    /// while every scalar was a machine word, so the stable sort never moved
    /// anything. Real field widths made the sort real, and native started
    /// reporting `role` before `login_count` while the interpreter — the
    /// reference — reported the declaration (#1083).
    pub decl_index: u32,
    /// The field was declared with one of the type's parameters — `value: T` —
    /// so `ty` here is whatever got substituted in, not what the source said.
    ///
    /// The *shared* layout for a generic type substitutes `i64` for every
    /// parameter, which is the right size for anything that fits a word. It is
    /// not the right register class: `Box<f64>` reading its field through the
    /// shared layout loaded the double's bits into an integer register, and the
    /// conversion on the way out printed `wrap(3.14).value` as
    /// 4614253070214988800 (#820). Codegen has the field's real MIR type at the
    /// read; this says when to prefer it.
    pub is_type_param: bool,
    /// A `@bits(n)` field: where in its storage unit it sits. `offset`,
    /// `size` and `align` are the unit's, shared with the bitfields packed
    /// beside it (struct.c-interop/TM7).
    pub bits: Option<BitSlot>,
    /// The field's bytes are a float (or an array of them) to the C ABI: an
    /// `f32`, an `f64`, or a nominal type over one (`type Meters = f64`).
    /// System V and AAPCS64 pass a struct's floats in vector registers, and
    /// `ty` alone can't say so for a nominal type, since only the type table
    /// knows what it wraps.
    pub is_float: bool,
}

/// A bitfield inside its storage unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitSlot {
    /// Bits below it in the unit.
    pub shift: u32,
    pub width: u32,
    /// Read back sign-extended.
    pub signed: bool,
}

impl BitSlot {
    /// The field's bits, before the shift.
    pub fn mask(&self) -> u64 {
        if self.width >= 64 { u64::MAX } else { (1u64 << self.width) - 1 }
    }
}

/// The width a `@bits(n)` attribute asks for.
pub fn bit_width(attrs: &[rask_ast::attr::Attr]) -> Option<u32> {
    let a = attrs.iter().find(|a| a.is("bits"))?;
    match a.positional()?.literal()? {
        rask_ast::expr::Literal::Int(n) if n >= 0 => u32::try_from(n).ok(),
        _ => None,
    }
}

/// Enum memory layout
#[derive(Debug, Clone)]
pub struct EnumLayout {
    /// As on `StructLayout`.
    pub key: Option<LayoutKey>,
    pub name: String,
    pub size: u32,
    pub align: u32,
    pub tag_ty: Type,
    pub tag_offset: u32,
    pub variants: Vec<VariantLayout>,
    /// Enum-level annotations, verbatim (`tag("type")`, …). JSON encoding
    /// reads these for internal tagging (std.encoding/E24) — see
    /// `rask_ast::decl::field_attrs`.
    pub attrs: Vec<rask_ast::attr::Attr>,
}

impl EnumLayout {
    /// How many bytes the tag occupies: its declared width, never a word.
    pub fn tag_bytes(&self) -> u32 {
        self.tag_ty.scalar_bytes().unwrap_or(1)
    }
}

/// Variant layout within enum
#[derive(Debug, Clone)]
pub struct VariantLayout {
    pub name: String,
    pub tag: u64,
    pub payload_offset: u32,
    pub payload_size: u32,
    pub fields: Vec<FieldLayout>,
    /// Variant-level annotations, verbatim (`rename("...")`, …). JSON
    /// encoding reads these for variant rename (std.encoding/E25).
    pub attrs: Vec<rask_ast::attr::Attr>,
}

/// The size and alignment of a scalar, by its type. Panics on anything else.
fn scalar_by_name(ty: &Type) -> (u32, u32) {
    let n = ty.scalar_bytes().expect("a scalar knows its width");
    (n, n)
}

/// A generic's size: its instance layout when one was made, else the shared
/// one. Both are in the cache by the time a type holding one is laid out,
/// since declarations go in dependency order.
///
/// Not a zero. A stdlib generic like `Sequence<T>` is an empty struct standing
/// in for a runtime value, so the cache says it's nothing at all, and taking
/// that gave `Holder { inner: Sequence<i64> }` a field with no room in it.
fn cached_generic_layout(base: TypeId, args: &[GenericArg], cache: &LayoutCache) -> Option<(u32, u32)> {
    let arg_tys: Vec<Type> = args
        .iter()
        .filter_map(|a| match a {
            GenericArg::Type(t) => Some((**t).clone()),
        })
        .collect();
    cache
        .get(&LayoutKey::instance(base, arg_tys))
        .or_else(|| cache.get(&LayoutKey::of(base)))
        .filter(|(size, _)| *size > 0)
}

/// A payload whose `T?` is one word with no tag: a link, or a raw pointer,
/// each with null for `none`.
fn is_niche_word(ty: &Type, cache: &LayoutCache) -> bool {
    match ty {
        Type::RawPtr(_) => true,
        Type::Named(id) | Type::Generic { base: id, .. } => cache.is_niche(*id),
        // The compiler-provided spelling, before the name resolves.
        Type::UnresolvedGeneric { name, .. } => rask_stdlib::spelled_handle(name).is_some_and(|h| h.niche),
        _ => false,
    }
}

/// Where a `T?`, `T or E` or error union keeps its payload, and its size, by
/// `rask_types::abi`'s rules. `None` for anything else and for a niche `Link<T>?`,
/// which is its payload.
///
/// An error union is `[member:1][payload]`: the members are nominally distinct
/// types with nothing in their bytes to tell them apart, so the index is
/// stored (#776).
pub fn wrapper_layout(ty: &Type, cache: &LayoutCache) -> Option<rask_types::abi::WrapperLayout> {
    wrapper_layout_in(ty, cache, &mut Lenient { warns: cache.warns })
}

fn wrapper_layout_in(ty: &Type, cache: &LayoutCache, on_unknown: &mut dyn Unknown) -> Option<rask_types::abi::WrapperLayout> {
    let mut widest = |types: &[&Type]| {
        let (mut size, mut align) = (0u32, 1u32);
        for t in types {
            let (s, a) = size_align_in(t, cache, on_unknown)?;
            size = size.max(s);
            align = align.max(a);
        }
        Some((size, align))
    };
    match ty {
        Type::Result { ok, err } if !ty.is_option() => {
            let (size, align) = widest(&[ok.as_ref(), err.as_ref()])?;
            Some(rask_types::abi::result_layout(size, align))
        }
        Type::Union(members) => {
            let (size, align) = widest(&members.iter().collect::<Vec<_>>())?;
            Some(rask_types::abi::union_layout(size, align))
        }
        _ => {
            let inner = ty.as_option().filter(|inner| !is_niche_word(inner, cache))?;
            let (size, align) = size_align_in(inner, cache, on_unknown)?;
            Some(rask_types::abi::option_layout(size, align))
        }
    }
}

/// What to do about a type the layout can't place: an unresolved generic, an
/// inference variable, a name nothing declares.
trait Unknown {
    /// The size to use instead, or `None` to give up on the whole question.
    fn unknown(&mut self, what: std::fmt::Arguments, word: u32) -> Option<(u32, u32)>;
}

/// Codegen's answer: a word, with a warning where the cache wants one
/// (`LayoutCache::warns`). Laying out has to finish.
struct Lenient {
    warns: bool,
}
impl Unknown for Lenient {
    fn unknown(&mut self, what: std::fmt::Arguments, word: u32) -> Option<(u32, u32)> {
        if self.warns {
            eprintln!("warning: {what}, defaulting to a word ({word} bytes)");
        }
        Some((word, word))
    }
}

/// A question about the language's size of a type — `reflect.size_of`, the
/// `transmute` test — gets no answer rather than a guess.
struct Strict;
impl Unknown for Strict {
    fn unknown(&mut self, _: std::fmt::Arguments, _: u32) -> Option<(u32, u32)> {
        None
    }
}

/// Get size and alignment for a type (after monomorphization).
/// `cache` maps type names to already-computed (size, align) for user-defined types.
pub fn type_size_align(ty: &Type, cache: &LayoutCache) -> (u32, u32) {
    size_align_in(ty, cache, &mut Lenient { warns: cache.warns }).expect("the lenient layout always answers")
}

/// `type_size_align`, or `None` where it would have had to guess.
pub fn known_size_align(ty: &Type, cache: &LayoutCache) -> Option<(u32, u32)> {
    size_align_in(ty, cache, &mut Strict)
}

fn size_align_in(ty: &Type, cache: &LayoutCache, on_unknown: &mut dyn Unknown) -> Option<(u32, u32)> {
    let w = cache.word();
    Some(match ty {
        // Every value holds its own width, wherever it sits: a struct field,
        // an enum tag or payload field, a wrapper's payload. Nothing is padded
        // out to a word.
        Type::Unit => (0, 1),
        // Widths live on the type (`Type::scalar_bytes`), so this pass and the
        // atomic-payload rule read the same numbers. Natural alignment.
        Type::Bool | Type::I8 | Type::U8 | Type::I16 | Type::U16
        | Type::I32 | Type::U32 | Type::F32
        | Type::I64 | Type::U64 | Type::F64 | Type::Char
        | Type::I128 | Type::U128 => {
            let n = ty.scalar_bytes().expect("a scalar knows its width");
            (n, n)
        }
        // Pointer-sized: the cache's word, which is the target's pointer for
        // a real layout and 8 for the copy rule.
        Type::Usize | Type::Isize => (w, w),
        // The runtime's `RaskStr`: 16 bytes on every target, since its heap
        // form holds a 64-bit length beside the pointer.
        Type::String | Type::Bytes => BUFFER_SIZE_ALIGN,
        // Niche optimization: `Link<T>?` is the node's address and `*T?` the
        // pointer, each with null for `none` — one word, no tag.
        ty if ty.as_option().is_some_and(|inner| is_niche_word(inner, cache)) => (w, w),
        Type::Result { .. } => {
            let l = wrapper_layout_in(ty, cache, on_unknown)?;
            (l.size, l.align)
        }
        Type::Tuple(types) => {
            let parts = types
                .iter()
                .map(|ty| size_align_in(ty, cache, on_unknown))
                .collect::<Option<Vec<_>>>()?;
            let (_, size, align) = tuple_layout(parts);
            (size, align)
        }
        Type::Array { elem, len } => match len.known() {
            Some(n) => array_layout(size_align_in(elem, cache, on_unknown)?, n),
            // A `comptime N` length, which only an instance has a number for.
            None => return on_unknown.unknown(format_args!("array length `{len}` is not known yet"), w),
        },
        Type::Fn { .. } => (w, w), // Function pointer
        // type.arrays/AR3: the first element's address and the count.
        Type::ArrayView(_) => (2 * w, w),
        Type::Named(id) => match cache.get(&LayoutKey::of(*id)) {
            Some(found) => found,
            None => return on_unknown.unknown(format_args!("no layout for type #{}", id.0), w),
        },
        Type::Generic { base, args } => match cached_generic_layout(*base, args, cache) {
            Some(found) => found,
            None => {
                return on_unknown.unknown(format_args!("no layout for type #{}<{} arg(s)>", base.0, args.len()), w)
            }
        },
        // A `Heap<T>` is the block's address.
        Type::Heap(_) => (w, w),
        // What the checker leaves spelled is compiler-provided (`Channel`):
        // a handle, one word.
        Type::UnresolvedGeneric { name, .. } if generic_is_one_word(name) => (w, w),
        Type::UnresolvedGeneric { name, args } => {
            return on_unknown.unknown(format_args!(
                "unresolved generic type in layout: {}<{} arg(s)>",
                name,
                args.len()
            ), w);
        }
        Type::Var(id) => {
            return on_unknown.unknown(format_args!("type variable ?{} in layout computation", id.0), w);
        }
        // AT6: projections resolve during type checking. One that got here
        // named a conformance that doesn't exist, and the error for that is
        // already reported — lay it out as a word rather than panicking on top.
        Type::Assoc { .. } => (w, w),
        // A raw pointer field written `*u8` arrives as a name too. It's a
        // pointer, so the fallback size was right — but it went through the
        // unknown-type branch and warned about a program with nothing wrong
        // with it.
        Type::UnresolvedNamed(name) if name.starts_with('*') => (w, w),
        // A `c_int` field out of an `import c` header is an `i32` — the widths
        // live in one table (`c_type_spelling`) so the checker and the layout
        // can't drift. Without this an imported C struct sized every field at a
        // pointer and the offsets missed what C put there.
        Type::UnresolvedNamed(name) if cache.target().c_type_spelling(name).is_some() => {
            let spelling = cache.target().c_type_spelling(name).unwrap();
            return size_align_in(&Type::UnresolvedNamed(spelling.to_string()), cache, on_unknown);
        }
        Type::UnresolvedNamed(name) => {
            match name.as_str() {
                "string" => size_align_in(&Type::String, cache, on_unknown)?,
                // A scalar written as a name is the same scalar. `char` used
                // to answer 4 here and 8 through the typed arm above; one
                // source now.
                "bool" => scalar_by_name(&Type::Bool),
                "i8" => scalar_by_name(&Type::I8),
                "u8" => scalar_by_name(&Type::U8),
                "i16" => scalar_by_name(&Type::I16),
                "u16" => scalar_by_name(&Type::U16),
                "i32" => scalar_by_name(&Type::I32),
                "u32" => scalar_by_name(&Type::U32),
                "f32" => scalar_by_name(&Type::F32),
                "i64" => scalar_by_name(&Type::I64),
                "u64" => scalar_by_name(&Type::U64),
                "f64" => scalar_by_name(&Type::F64),
                "char" => scalar_by_name(&Type::Char),
                // One word: the address of storage the runtime made, in the
                // compiler-provided spelling.
                name if rask_stdlib::spelled_handle(name).is_some() => (w, w),
                // Treat as opaque pointer-sized. If this is a user type,
                // it should have been caught by the type checker.
                _ => return on_unknown.unknown(format_args!("unknown type '{}' in layout", name), w),
            }
        }
        Type::Union(_) => {
            let l = wrapper_layout_in(ty, cache, on_unknown)?;
            (l.size, l.align)
        }
        Type::SimdVector { elem, lanes } => match lanes.known() {
            Some(n) => simd_layout(size_align_in(elem, cache, on_unknown)?.0, n),
            None => return on_unknown.unknown(format_args!("lane count `{lanes}` is not known yet"), w),
        },
        Type::Never => (0, 1),
        Type::None => (0, 1),
        Type::InterfaceObject { .. } => fat_pointer(w),
        Type::RawPtr(_) => (w, w),
        Type::Error => return on_unknown.unknown(format_args!("Error type in layout computation"), w),
        // A length is a type argument, never a value's type.
        Type::Len(_) => return on_unknown.unknown(format_args!("a length has no layout"), w),
    })
}

/// A byte count as a size, held at `u32::MAX` past it (see `align_up`).
fn saturate(bytes: u64) -> u32 {
    u32::try_from(bytes).unwrap_or(u32::MAX)
}

fn align_up_u64(val: u64, align: u64) -> u64 {
    val.div_ceil(align) * align
}



/// Build a substitution map from type param names to concrete types.
///
/// Names come from PC1, not from the explicit `<T>` list: a single letter in a
/// field or payload type is a parameter whether or not it was declared, and the
/// type arguments are ordered by that same list. Reading only the explicit list
/// left an implicit-param struct with an empty map, so its fields kept their
/// placeholder types and the layout came out wrong (#913).
fn build_subst<'a>(
    param_names: &'a [String],
    type_args: &'a [Type],
) -> std::collections::HashMap<&'a str, &'a Type> {
    let mut subst = std::collections::HashMap::new();
    for (name, arg) in param_names.iter().zip(type_args.iter()) {
        subst.insert(name.as_str(), arg);
    }
    subst
}

/// A field's type with generic substitution applied.
/// If the parsed type is an unresolved name that matches a type parameter,
/// replace it with the concrete type from type_args.
///
/// The flag says the field was declared with one of the type's parameters, so the
/// returned type is a substitution rather than what the source wrote — see
/// `FieldLayout::is_type_param`.
fn resolve_field_type(field_ty: &Type, subst: &std::collections::HashMap<&str, &Type>) -> (Type, bool) {
    let field_ty = &declared(field_ty);
    match field_ty {
        Type::UnresolvedNamed(name) => match subst.get(name.as_str()) {
            Some(concrete) => ((*concrete).clone(), true),
            None => (field_ty.clone(), false),
        },
        _ => (field_ty.clone(), false),
    }
}

/// The parameters inside a field type replaced, for sizing it: `Tasks<T>` in
/// a `Group<string>` is `Tasks<string>`, whose instance layout is wider than
/// the shared one. The recorded type keeps its `T` — reflection substitutes
/// the real argument itself, and the shared layout's stand-in `i64` would
/// read as the answer.
pub fn substitute_inside(ty: &Type, subst: &std::collections::HashMap<&str, &Type>) -> Type {
    use GenericArg;
    let go = |t: &Type| substitute_inside(t, subst);
    match ty {
        Type::UnresolvedNamed(name) => match subst.get(name.as_str()) {
            Some(concrete) => (*concrete).clone(),
            None => ty.clone(),
        },
        Type::UnresolvedGeneric { name, args } => Type::UnresolvedGeneric {
            name: name.clone(),
            args: args
                .iter()
                .map(|a| match a {
                    GenericArg::Type(t) => GenericArg::Type(Box::new(go(t))),
                })
                .collect(),
        },
        Type::Heap(inner) => Type::Heap(Box::new(go(inner))),
        Type::Generic { base, args } => Type::Generic {
            base: *base,
            args: args
                .iter()
                .map(|a| match a {
                    GenericArg::Type(t) => GenericArg::Type(Box::new(go(t))),
                })
                .collect(),
        },
        t if t.is_option() => Type::option(go(t.as_option().unwrap())),
        Type::Result { ok, err } => Type::Result { ok: Box::new(go(ok)), err: Box::new(go(err)) },
        Type::Tuple(elems) => Type::Tuple(elems.iter().map(go).collect()),
        Type::Union(members) => Type::Union(members.iter().map(go).collect()),
        Type::Array { elem, len } => Type::Array { elem: Box::new(go(elem)), len: len.map(go) },
        Type::SimdVector { elem, lanes } => Type::SimdVector { elem: Box::new(go(elem)), lanes: lanes.map(go) },
        t @ Type::InterfaceObject { .. } => t.map_interface_args(go),
        // `Two<*T, string>` inside `Wrap<T>` is `Two<*i64, string>` in
        // `Wrap<i64>`; left as `*T` it named no instance (#2444).
        Type::RawPtr(inner) => Type::RawPtr(Box::new(go(inner))),
        Type::ArrayView(elem) => Type::ArrayView(Box::new(go(elem))),
        Type::Fn { params, ret } => Type::Fn {
            params: params.iter().map(|p| rask_types::FnParam { mode: p.mode, ty: go(&p.ty) }).collect(),
            ret: Box::new(go(ret)),
        },
        Type::Assoc { base, name } => Type::Assoc { base: Box::new(go(base)), name: name.clone() },
        Type::Unit | Type::Bool | Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
        | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize | Type::F32 | Type::F64
        | Type::Char | Type::String | Type::Bytes | Type::Named(_) | Type::Var(_) | Type::Len(_)
        | Type::Never | Type::None | Type::Error => ty.clone(),
    }
}

/// A spelled generic that is one pointer whatever its arguments are: a
/// runtime handle with no declaration to ask (`rask_stdlib::spelled_handle`).
/// A declared one is a handle by its id.
///
/// Laying out a type that holds one never needs its arguments' layouts, so
/// `Shared<Expr>` inside `Wrapped` doesn't make `Wrapped` wait for `Expr`.
pub fn generic_is_one_word(name: &str) -> bool {
    rask_stdlib::spelled_handle(name).is_some()
}

/// A type argument that owns storage of its own.
///
/// The shared layout a generic type gets puts `i64` in every parameter slot,
/// which is the right *size* for a handle and the wrong type: the release walk
/// reads the layout, sees a scalar, and frees nothing — so `Pair<i64,
/// Vec<i64>>`'s vector field belonged to nobody. An instance layout is what
/// puts the real type back, and this is what asks for one.
///
/// Deliberately wider than the set anything actually frees. An extra instance
/// layout costs a little compile time; a missing one costs the value. A
/// `string` argument is not here and doesn't need to be — a string is
/// refcounted, so the frame's own name gives it back.
///
/// Spelled types only, like `generic_is_one_word`; a declared argument is
/// asked about by its id.
pub fn arg_owns_storage(name: &str) -> bool {
    rask_stdlib::spelled_handle(name).is_some()
}

/// Check whether a struct has `@layout(C)` attribute.
fn has_c_layout(attrs: &[rask_ast::attr::Attr]) -> bool {
    attrs.iter().any(|a| a.is("layout") && a.positional().and_then(|v| v.ident()) == Some("C"))
}

/// Compute struct layout with field offsets (spec rules S1-S4, L4)
pub fn compute_struct_layout(def: &TypeDef, type_args: &[Type], cache: &LayoutCache) -> StructLayout {
    struct_layout(def, type_args, cache, true)
}

/// A generic struct's shared layout: a word standing in for each type
/// parameter. The stand-in sizes the fields and isn't recorded in them —
/// `Vec<T>` stays `Vec<T>`, or reflection on `Ring<string>` read `Vec<i64>`.
pub fn compute_shared_struct_layout(def: &TypeDef, cache: &LayoutCache) -> StructLayout {
    struct_layout(def, &stand_ins(def), cache, false)
}

/// The enum version of `compute_shared_struct_layout`.
pub fn compute_shared_enum_layout(def: &TypeDef, cache: &LayoutCache) -> EnumLayout {
    enum_layout(def, &stand_ins(def), cache, false)
}

/// A word per type parameter, and an empty length per `comptime` length
/// parameter. A length-generic type has no one size: every value of it is an
/// instance with a layout of its own, and a store through this one is refused
/// for its zero-length slot instead of laid out with a word for a length.
///
/// Which parameters are lengths is the declaration's to say. Guessing from
/// where a name stands missed one used only as another type's length:
/// `struct Holder<comptime N: usize> { b: Buf<N> }` sized its field as a
/// `Buf<i64>`, which has no layout (#2556).
fn stand_ins(def: &TypeDef) -> Vec<Type> {
    let (params, lengths) = match def {
        TypeDef::Struct { type_params, comptime_params, .. } | TypeDef::Enum { type_params, comptime_params, .. } => {
            (type_params, comptime_params)
        }
        _ => return Vec::new(),
    };
    params.iter().map(|p| if lengths.contains(p) { Type::Len(0) } else { Type::I64 }).collect()
}

/// Whether the layout of `def` at `record_arguments` is a stand-in no value
/// ever has: the shared layout of a length-generic type. A field there that
/// is another length-generic type at the stand-in length has no layout of
/// its own (`Buf<0>` is never instantiated), and the word it gets is no
/// guess in the binary, so it isn't worth a warning.
fn is_length_stand_in(def: &TypeDef, record_arguments: bool) -> bool {
    !record_arguments
        && matches!(def, TypeDef::Struct { comptime_params, .. } | TypeDef::Enum { comptime_params, .. } if !comptime_params.is_empty())
}

/// `ty` with only its array-length parameters substituted.
fn with_lengths(ty: &Type, subst: &HashMap<&str, &Type>) -> Type {
    let go = |t: &Type| with_lengths(t, subst);
    let length = |t: &Type| match t {
        Type::UnresolvedNamed(name) => match subst.get(name.as_str()) {
            Some(n @ Type::Len(_)) => (*n).clone(),
            _ => t.clone(),
        },
        other => other.clone(),
    };
    match ty {
        Type::Array { elem, len } => Type::Array { elem: Box::new(go(elem)), len: len.map(length) },
        Type::SimdVector { elem, lanes } => Type::SimdVector { elem: Box::new(go(elem)), lanes: lanes.map(length) },
        Type::Tuple(elems) => Type::Tuple(elems.iter().map(go).collect()),
        Type::Union(members) => Type::Union(members.iter().map(go).collect()),
        Type::Result { ok, err } => Type::Result { ok: Box::new(go(ok)), err: Box::new(go(err)) },
        Type::Generic { base, args } => Type::Generic {
            base: *base,
            args: args.iter().map(|GenericArg::Type(t)| GenericArg::Type(Box::new(go(t)))).collect(),
        },
        Type::UnresolvedGeneric { name, args } => Type::UnresolvedGeneric {
            name: name.clone(),
            args: args.iter().map(|GenericArg::Type(t)| GenericArg::Type(Box::new(go(t)))).collect(),
        },
        Type::Heap(inner) => Type::Heap(Box::new(go(inner))),
        other => other.clone(),
    }
}

/// `record_arguments`: write the arguments into field types nested inside
/// others (`Tasks<T>` → `Tasks<string>`), which an instance layout needs so
/// the field's own instance is found. A bare `T` field is substituted either
/// way and marked as coming from a parameter.
fn struct_layout(
    def: &TypeDef,
    type_args: &[Type],
    cache: &LayoutCache,
    record_arguments: bool,
) -> StructLayout {
    let TypeDef::Struct { name, type_params, fields, is_resource, attrs, field_decls, .. } = def else {
        panic!("struct layout of a non-struct: {def:?}");
    };

    assert_eq!(fields.len(), field_decls.len(), "`{name}`: a field without its declaration");
    let subst = build_subst(type_params, type_args);
    let c_layout = has_c_layout(attrs);
    let stand_in = is_length_stand_in(def, record_arguments);

    // Resolve types and compute sizes for all fields first. A `@binary`
    // struct's fields are already the runtime types its wire specifiers hold.
    let mut resolved: Vec<(String, Type, u32, u32, &rask_types::MemberDecl, bool, u32)> = fields.iter()
        .zip(field_decls)
        .enumerate()
        .map(|(decl_index, ((field_name, field_ty), member))| {
            let (field_ty, from_param) = resolve_field_type(field_ty, &subst);
            let sized = substitute_inside(&field_ty, &subst);
            let (field_size, field_align) = size_align_in(&sized, cache, &mut Lenient { warns: cache.warns && !stand_in })
                .expect("the lenient layout always answers");
            // A shared layout keeps its parameters in the field types, but a
            // length has to be a number for the field to have a shape at all.
            let field_ty = if record_arguments { sized } else { with_lengths(&field_ty, &subst) };
            (
                field_name.clone(),
                field_ty,
                field_size,
                field_align,
                member,
                from_param,
                decl_index as u32,
            )
        })
        .collect();

    // type.structs: `@packed` puts every field at alignment 1, in the order
    // written — with no padding to save there is nothing to reorder for.
    // `@align(N)` raises the struct's own alignment and so its tail padding.
    // A malformed request is the checker's error; here it reads as none.
    let request = rask_ast::attr::layout_request(attrs).unwrap_or_default();
    if request.packed {
        for field in &mut resolved {
            field.3 = 1;
        }
    }
    // A field's `@align(N)` starts it at a multiple of N, packed or not, as
    // C's `aligned(N)` on a member does. Only `@layout(C)` takes it.
    if c_layout {
        for field in &mut resolved {
            if let Ok(Some(n)) = rask_ast::attr::field_align(&field.4.attrs) {
                field.3 = field.3.max(n);
            }
        }
    }

    // S1/L4: Default @layout(Rask) reorders by alignment (largest first).
    // Stable sort preserves source order for fields with equal alignment.
    // S2: @layout(C) preserves source order for FFI.
    if !c_layout && !request.packed {
        resolved.sort_by(|a, b| b.3.cmp(&a.3));
    }

    let mut field_layouts = Vec::new();
    // In bits, so consecutive bitfields can share a unit.
    let mut bit_offset = 0u64;
    let mut max_align = 1u32;

    for (name, ty, size, align, member, is_type_param, decl_index) in resolved {
        let attrs = member.attrs.clone();
        let has_declared_default = member.has_default;
        let is_public = member.is_public;
        let serialized = member.serialized;
        max_align = max_align.max(align);
        // TM7: a bitfield shares its declared type's storage unit with the
        // ones before it while it fits, low bits first; one that would cross
        // the unit's boundary starts the next unit. What the System V and
        // AAPCS ABIs do, and every target Rask builds for uses one of them.
        if let (Some(width), true) = (bit_width(&attrs), c_layout && size > 0) {
            let unit_bits = size as u64 * 8;
            if bit_offset % unit_bits + width as u64 > unit_bits {
                bit_offset = align_up_u64(bit_offset, unit_bits);
            }
            let unit_start = bit_offset / unit_bits * unit_bits;
            let signed = match &ty {
                Type::I8 | Type::I16 | Type::I32 | Type::I64 => true,
                Type::UnresolvedNamed(n) => {
                    cache.target().c_type_spelling(n).is_some_and(|s| s.starts_with('i'))
                }
                _ => false,
            };
            let is_float = cache.is_float(&ty);
            field_layouts.push(FieldLayout {
                name,
                ty,
                offset: (unit_start / 8) as u32,
                size,
                align,
                attrs,
                has_declared_default,
                is_public,
                serialized,
                decl_index,
                is_type_param,
                is_float,
                bits: Some(BitSlot { shift: (bit_offset - unit_start) as u32, width, signed }),
            });
            bit_offset += width as u64;
            continue;
        }

        // S3: Align offset for this field
        let offset = align_up(saturate(bit_offset.div_ceil(8)), align);

        let is_float = cache.is_float(&ty);
        field_layouts.push(FieldLayout {
            name,
            ty,
            offset,
            size,
            align,
            attrs,
            has_declared_default,
            is_public,
            serialized,
            decl_index,
            is_type_param,
            is_float,
            bits: None,
        });

        bit_offset = (u64::from(offset) + u64::from(size)) * 8;
    }
    let offset = saturate(bit_offset.div_ceil(8));

    if let Some(n) = request.align {
        max_align = max_align.max(n);
    }

    // S4: Total size with tail padding to struct alignment
    let total_size = align_up(offset, max_align);

    StructLayout {
        key: None,
        name: name.clone(),
        size: total_size,
        align: max_align,
        fields: field_layouts,
        is_resource: *is_resource,
    }
}

/// Compute union layout — all fields at offset 0, size = max field size (spec rules UN1-UN3).
/// Returns a StructLayout since unions reuse the same representation.
pub fn compute_union_layout(def: &TypeDef, cache: &LayoutCache) -> StructLayout {
    let TypeDef::Union { name, fields, field_decls } = def else {
        panic!("union layout of a non-union: {def:?}");
    };
    assert_eq!(fields.len(), field_decls.len(), "`{name}`: a field without its declaration");

    let mut field_layouts = Vec::new();
    let mut max_size = 0u32;
    let mut max_align = 1u32;

    for (decl_index, ((field_name, field_ty), member)) in fields.iter().zip(field_decls).enumerate() {
        let field_ty = declared(field_ty);
        let (field_size, field_align) = type_size_align(&field_ty, cache);
        max_size = max_size.max(field_size);
        max_align = max_align.max(field_align);

        // All union fields at offset 0
        let is_float = cache.is_float(&field_ty);
        field_layouts.push(FieldLayout {
            name: field_name.clone(),
            ty: field_ty,
            offset: 0,
            size: field_size,
            align: field_align,
            attrs: member.attrs.clone(),
            has_declared_default: member.has_default,
            is_public: member.is_public,
            serialized: member.serialized,
            decl_index: decl_index as u32,
            is_type_param: false,
            is_float,
            bits: None,
        });
    }

    let total_size = align_up(max_size, max_align);

    StructLayout {
        key: None,
        name: name.clone(),
        size: total_size,
        align: max_align,
        fields: field_layouts,
        is_resource: false,
    }
}

/// The layout for `Ordering`.
///
/// `Ordering` is registered by the compiler rather than declared in source, so
/// no decl reaches `compute_enum_layout` for it. Without a layout the backends
/// had no variant tags to read, every stage carried its own
/// `enum_name == "Ordering"` branch, and `compare` gave up and handed back a
/// bare integer (#729).
///
/// Built from `ORDERING_VARIANTS` so the variant list stays in one place, and
/// sized like any other fieldless enum: a one-byte tag. Every store of its tag
/// has to be one byte too. When stores were a word and this slot one byte,
/// `Ordering.Less` wrote eight bytes into it and `==` read eight back, so two
/// equal values compared equal or not depending on what was next to them on
/// the stack.
pub fn ordering_layout() -> EnumLayout {
    let tag_size = Type::U8.scalar_bytes().expect("a byte has a width");
    let tag_align = tag_size;
    EnumLayout {
        key: None,
        name: "Ordering".to_string(),
        size: tag_size,
        align: tag_align,
        tag_ty: Type::U8,
        tag_offset: 0,
        variants: rask_stdlib::ORDERING_VARIANTS
            .iter()
            .enumerate()
            .map(|(tag, name)| VariantLayout {
                name: (*name).to_string(),
                tag: tag as u64,
                payload_offset: tag_size,
                payload_size: 0,
                fields: Vec::new(),
                attrs: Vec::new(),
            })
            .collect(),
        attrs: Vec::new(),
    }
}

/// Compute enum layout with tag and variant payloads (spec rules E1-E6)
pub fn compute_enum_layout(def: &TypeDef, type_args: &[Type], cache: &LayoutCache) -> EnumLayout {
    enum_layout(def, type_args, cache, true)
}

fn enum_layout(
    def: &TypeDef,
    type_args: &[Type],
    cache: &LayoutCache,
    record_arguments: bool,
) -> EnumLayout {
    let TypeDef::Enum { name, type_params, variants, attrs, backing, variant_decls, .. } = def else {
        panic!("enum layout of a non-enum: {def:?}");
    };

    assert_eq!(variants.len(), variant_decls.len(), "`{name}`: a variant without its declaration");
    let subst = build_subst(type_params, type_args);
    let stand_in = is_length_stand_in(def, record_arguments);

    let variant_count = variants.len();

    // E2/E14: Determine discriminant type
    let tag_ty = if let Some(bt) = backing {
        match bt {
            Type::U8 | Type::U16 | Type::U32 | Type::I8 | Type::I16 | Type::I32 | Type::I64 => bt.clone(),
            _ => if variant_count <= 256 { Type::U8 } else { Type::U16 },
        }
    } else if variant_count <= 256 {
        Type::U8
    } else {
        Type::U16
    };
    // The tag and every payload field hold their real widths, the same as a
    // struct's fields (#1083).
    let (tag_size, tag_align) = type_size_align(&tag_ty, cache);

    // Compute size and alignment of each variant payload
    let mut max_payload_size = 0u32;
    let mut max_payload_align = 1u32;
    let mut variant_layouts = Vec::new();

    for (tag, ((variant_name, payload), variant)) in variants.iter().zip(variant_decls).enumerate() {
        // Compute payload size for this variant
        let mut payload_size = 0u32;
        let mut payload_align = 1u32;

        let mut variant_fields = Vec::new();

        if !payload.is_empty() {
            let mut field_offset = 0u32;
            for (decl_index, (field_ty, (field_name, member))) in
                payload.iter().zip(variant.field_names.iter().zip(&variant.fields)).enumerate()
            {
                let (field_ty, from_param) = resolve_field_type(field_ty, &subst);
                let sized = substitute_inside(&field_ty, &subst);
                let (size, align) = size_align_in(&sized, cache, &mut Lenient { warns: cache.warns && !stand_in })
                    .expect("the lenient layout always answers");
                // As for a struct: a length must be a number for the field to
                // have a shape, so the shared layout of `Shape<comptime N>`
                // panicked lowering `Full([f32; N])` (#2498).
                let field_ty = if record_arguments { sized } else { with_lengths(&field_ty, &subst) };

                payload_align = payload_align.max(align);
                field_offset = align_up(field_offset, align);

                let is_float = cache.is_float(&field_ty);
                variant_fields.push(FieldLayout {
                    name: field_name.clone(),
                    ty: field_ty,
                    offset: field_offset,
                    size,
                    align,
                    attrs: Vec::new(),
                    has_declared_default: member.has_default,
                    // A variant's payload has no visibility of its own.
                    is_public: true,
                    serialized: true,
                    decl_index: decl_index as u32,
                    is_type_param: from_param,
                    is_float,
                    bits: None,
                });

                field_offset = field_offset.saturating_add(size);
            }
            payload_size = align_up(field_offset, payload_align);
        }

        max_payload_size = max_payload_size.max(payload_size);
        max_payload_align = max_payload_align.max(payload_align);

        variant_layouts.push(VariantLayout {
            name: variant_name.clone(),
            tag: variant.discriminant.unwrap_or(tag as i128) as u64,
            payload_offset: 0, // Will be computed from tag
            payload_size,
            fields: variant_fields,
            attrs: variant.attrs.clone(),
        });
    }

    // E5: Enum alignment = max(tag_align, max_payload_align)
    let enum_align = tag_align.max(max_payload_align);

    // E6: Padding after tag to align payload
    let payload_offset = align_up(tag_size, max_payload_align);

    // Update variant payload offsets
    for variant in &mut variant_layouts {
        variant.payload_offset = payload_offset;
    }

    // E4: Total size = tag + padding + max(all variant payloads)
    let total_size = align_up(payload_offset.saturating_add(max_payload_size), enum_align);

    EnumLayout {
        key: None,
        name: name.clone(),
        size: total_size,
        align: enum_align,
        tag_ty,
        tag_offset: 0, // E1: Tag is first
        variants: variant_layouts,
        attrs: attrs.clone(),
    }
}

/// A checked type respelled the way the layout cache is keyed — by name, not
/// by `TypeId` — or `None` when it has no layout: a type parameter (a single
/// capital, PC3), an open variable, a projection.
pub fn generic_instance_name(
    base: &str,
    args: &[Type],
    type_names: &HashMap<TypeId, String>,
) -> Option<String> {
    if args.is_empty() {
        return None;
    }
    let mut parts = Vec::with_capacity(args.len());
    for arg in args {
        parts.push(type_arg_key(arg, type_names)?);
    }
    Some(format!("{}${}", base, parts.join("$")))
}

/// One type argument, spelled so it can key a layout. `None` for anything whose
/// identity isn't settled — an inference variable, an unresolved parameter name,
/// a shape with one of those inside.
fn type_arg_key(
    ty: &Type,
    type_names: &HashMap<TypeId, String>,
) -> Option<String> {
    use GenericArg;
    Some(match ty {
        Type::Bool | Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
        | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
        | Type::F32 | Type::F64 | Type::Char | Type::String | Type::Bytes | Type::Unit => format!("{}", ty),
        Type::Named(id) => type_names.get(id)?.to_string(),
        // An argument substituted into an instantiated copy is named, not
        // interned — the copy's types were built by rewriting strings, not by
        // going back through the checker's table (#814).
        Type::UnresolvedNamed(name) => name.to_string(),
        Type::Heap(inner) => format!("Heap${}", type_arg_key(inner, type_names)?),
        Type::UnresolvedGeneric { name, args } => {
            let base = name.to_string();
            let mut parts = Vec::with_capacity(args.len());
            for arg in args {
                let GenericArg::Type(inner) = arg;
                parts.push(type_arg_key(inner, type_names)?);
            }
            format!("{}${}", base, parts.join("$"))
        }
        Type::Generic { base, args } => {
            let base = type_names.get(base)?.to_string();
            let mut parts = Vec::with_capacity(args.len());
            for arg in args {
                let GenericArg::Type(inner) = arg;
                parts.push(type_arg_key(inner, type_names)?);
            }
            format!("{}${}", base, parts.join("$"))
        }
        Type::Tuple(elems) => {
            let mut parts = Vec::with_capacity(elems.len());
            for elem in elems {
                parts.push(type_arg_key(elem, type_names)?);
            }
            format!("tup{}", parts.join("$"))
        }
        // `[i64; 3]` and `[i64; 4]` are different instantiations, so the
        // length is part of the key.
        Type::Array { elem, len } => format!("arr{}${}", len, type_arg_key(elem, type_names)?),
        Type::SimdVector { elem, lanes } => format!("simd{}${}", lanes, type_arg_key(elem, type_names)?),
        Type::ArrayView(elem) => format!("view${}", type_arg_key(elem, type_names)?),
        // A `comptime N` argument: `Buf<4>` and `Buf<2>` are different instances.
        Type::Len(n) => format!("len{n}"),
        // A closure argument. The arity goes in the key because the parameters
        // and the return run together otherwise, and `func(i64, i64) -> void`
        // would key the same as `func(i64) -> func(i64) -> void`.
        Type::Fn { params, ret } => {
            let mut parts = Vec::with_capacity(params.len() + 1);
            // The mode is part of the type (FT1): `func(take T)` and
            // `func(T)` are two instantiations, not one.
            for p in params {
                let key = type_arg_key(&p.ty, type_names)?;
                parts.push(match p.mode.keyword() {
                    Some(kw) => format!("{}_{}", kw, key),
                    None => key,
                });
            }
            parts.push(type_arg_key(ret, type_names)?);
            format!("fn{}${}", params.len(), parts.join("$"))
        }
        // Spelled exactly as the source writes it, because MIR reaches the same
        // layout from a type *string* — `Wrap<i64?>` there splits into the
        // argument `i64?`, and the two have to agree on the key (#872).
        Type::Result { ok, err } if **err == Type::None => {
            format!("{}?", type_arg_key(ok, type_names)?)
        }
        Type::Result { ok, err } => format!(
            "{} or {}",
            type_arg_key(ok, type_names)?,
            type_arg_key(err, type_names)?,
        ),
        // `any Shape`: keyed by the interface's declaration, since a program's
        // interface and the stdlib's can share a name (#1426). Without a key
        // `Wrap<any Shape>` got no instance and its 16-byte object went into
        // the shared layout's one-word slot (#1993).
        // Its arguments too: a `Wrap<any Render<Html>>` method boxing a value
        // takes the `Html` conformance's vtable, so it can't share an instance
        // with `Wrap<any Render<Text>>` (#1759).
        Type::InterfaceObject { decl, interface_name, args } => {
            let mut key = match decl {
                Some(id) => format!("any_{}", type_names.get(id)?),
                None => format!("any_{}", interface_name),
            };
            for arg in args {
                key.push('$');
                key.push_str(&type_arg_key(arg, type_names)?);
            }
            key
        }
        // `Two<*c_int, string>` is its own instance: without a key it fell
        // back to the shared layout, one word per parameter, and its string
        // was stored as an integer (#2444).
        Type::RawPtr(inner) => format!("ptr_{}", type_arg_key(inner, type_names)?),
        Type::Union(members) => {
            let mut parts = Vec::with_capacity(members.len());
            for m in members {
                parts.push(type_arg_key(m, type_names)?);
            }
            format!("union{}${}", members.len(), parts.join("$"))
        }
        Type::None => "none".to_string(),
        Type::Never => "never".to_string(),
        // Not settled: no identity to key a layout by.
        Type::Var(_) | Type::Assoc { .. } | Type::Error => return None,
    })
}

/// The one size model: what a type occupies in memory, laid out by the rules
/// above. The copy rule (mem.value/VS1), `@copies`, `reflect.size_of` and the
/// `transmute` size test all read it, and codegen lays values out by the same
/// functions, so a type has one size everywhere.

/// The runtime type a `@binary` field specifier holds.
pub fn held_type(spec: &rask_ast::binary::FieldSpec) -> Type {
    use rask_ast::binary::Held;
    match spec.held {
        Held::Bytes(len) => Type::Array { elem: Box::new(Type::U8), len: len.into() },
        Held::Int(name) | Held::Float(name) => match name {
            "u8" => Type::U8,
            "i8" => Type::I8,
            "u16" => Type::U16,
            "i16" => Type::I16,
            "u32" => Type::U32,
            "i32" => Type::I32,
            "u64" => Type::U64,
            "i64" => Type::I64,
            "f32" => Type::F32,
            _ => Type::F64,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rask_ast::ty::TypeExpr;
    use rask_types::FnParam;

    fn primitive_or_named(name: &str) -> Type {
        match name {
            "bool" => Type::Bool,
            "i8" => Type::I8,
            "i16" => Type::I16,
            "i32" => Type::I32,
            "i64" => Type::I64,
            "isize" => Type::Isize,
            "i128" => Type::I128,
            "u8" => Type::U8,
            "u16" => Type::U16,
            "u32" => Type::U32,
            "u64" => Type::U64,
            "usize" => Type::Usize,
            "u128" => Type::U128,
            "f32" => Type::F32,
            "f64" => Type::F64,
            "char" => Type::Char,
            "string" => Type::String,
            "bytes" => Type::Bytes,
            name => Type::UnresolvedNamed(name.to_string()),
        }
    }

    /// The user types these tests declare, each with a fixed id, as the
    /// checker would hand them over.
    const USER_TYPES: &[&str] = &["Wide", "Color", "Inner", "Small", "Medium", "Large", "Big"];

    fn id_of(name: &str) -> TypeId {
        TypeId(USER_TYPES.iter().position(|n| *n == name).expect("a test type") as u32)
    }

    /// A test's written field type as the `Type` layout works with. Layout
    /// itself gets the checker's types; only these tests start from text.
    fn field_type(ty: &TypeExpr) -> Type {
        match ty {
            TypeExpr::Unit => Type::Unit,
            TypeExpr::NoReturn => Type::Never,
            TypeExpr::Optional(inner) => Type::option(field_type(inner)),
            TypeExpr::Result { ok, err } => Type::Result {
                ok: Box::new(field_type(ok)),
                err: Box::new(field_type(err)),
            },
            // A symbolic length (`[T; SIZE]`) has no value here — there is no const
            // table in this pass. Keeping it a name keeps its warning rather than
            // sizing the field at zero (#906).
            TypeExpr::Array { elem, len } => match len.parse::<usize>() {
                Ok(len) => Type::Array { elem: Box::new(field_type(elem)), len: len.into() },
                Err(_) => Type::UnresolvedNamed(ty.to_string()),
            },
            TypeExpr::Tuple(elems) => Type::Tuple(elems.iter().map(field_type).collect()),
            // An error union, `T or A | B`. It fell to the catch-all below and was
            // sized as a name spelled `A#133|B`, one word, so a struct holding one
            // got a slot too small for the value MIR stored in it (#1521).
            TypeExpr::Union(members) => Type::Union(members.iter().map(field_type).collect()),
            TypeExpr::Func { params, ret } => Type::Fn {
                params: params
                    .iter()
                    .map(|p| FnParam { mode: p.mode, ty: field_type(&p.ty) })
                    .collect(),
                ret: Box::new(field_type(ret)),
            },
            TypeExpr::RawPtr(inner) => Type::RawPtr(Box::new(field_type(inner))),
            TypeExpr::ArrayView(elem) => Type::ArrayView(Box::new(field_type(elem))),
            // A fat pointer. Left as the name "any Shape" it sized right only by a
            // spelling check, and `any Shape?` became an option of a one-word
            // name: eight bytes short of the fat pointer stored in it (#1308).
            // The written name is the interface's symbol by now (#1426), and a
            // size is all this needs.
            TypeExpr::Any(interface) => Type::InterfaceObject { interface_name: interface.to_string(), decl: None, args: Vec::new() },
            // Whatever a field's type is reached *through* says nothing about its
            // size, so the last segment is the whole question: `time.Duration` and
            // an aliased import's `h.Response` both size as the type they name.
            TypeExpr::Named { path, args, .. } => {
                let name = path.last().map(String::as_str).unwrap_or_default();
                match (name, args.as_slice()) {
                    (_, []) => primitive_or_named(name),
                    ("Option", [inner]) => Type::option(field_type(inner)),
                    ("Result", [ok, err]) => Type::Result {
                        ok: Box::new(field_type(ok)),
                        err: Box::new(field_type(err)),
                    },
                    _ => Type::UnresolvedGeneric {
                        name: name.to_string(),
                        args: args
                            .iter()
                            .map(|a| GenericArg::Type(Box::new(field_type(a))))
                            .collect(),
                    },
                }
            }
            _ => Type::UnresolvedNamed(ty.to_string()),
        }
    }

    /// A written type, with the test's user types as ids.
    fn written(ty: &str) -> Type {
        with_ids(field_type(&rask_parser::parse_type(ty).unwrap()))
    }

    fn with_ids(ty: Type) -> Type {
        match ty {
            Type::UnresolvedNamed(name) if USER_TYPES.contains(&name.as_str()) => Type::Named(id_of(&name)),
            Type::Result { ok, err } => Type::Result { ok: Box::new(with_ids(*ok)), err: Box::new(with_ids(*err)) },
            Type::Tuple(elems) => Type::Tuple(elems.into_iter().map(with_ids).collect()),
            Type::Array { elem, len } => Type::Array { elem: Box::new(with_ids(*elem)), len },
            other => other,
        }
    }

    fn make_struct(name: &str, fields: Vec<(&str, &str)>) -> TypeDef {
        make_struct_with_attrs(name, fields, vec![])
    }

    fn make_enum(name: &str, variants: Vec<(&str, Vec<&str>)>) -> TypeDef {
        TypeDef::Enum {
            name: name.to_string(),
            type_params: vec![],
            comptime_params: Vec::new(),
            variant_decls: variants
                .iter()
                .map(|(_, tys)| rask_types::VariantDecl {
                    field_names: (0..tys.len()).map(|i| format!("f{i}")).collect(),
                    ..rask_types::VariantDecl::synthesized(tys.len())
                })
                .collect(),
            variants: variants
                .into_iter()
                .map(|(vname, tys)| (vname.to_string(), tys.into_iter().map(written).collect()))
                .collect(),
            methods: vec![],
            is_transitive_resource: false,
            copies: false,
            no_encode: false,
            no_decode: false,
            attrs: vec![],
            backing: None,
        }
    }

    // ── align_up ────────────────────────────────────────────────

    #[test]
    fn align_up_works() {
        // Already aligned
        assert_eq!(align_up(8, 4), 8);
        assert_eq!(align_up(0, 4), 0);
        // Needs padding
        assert_eq!(align_up(1, 4), 4);
        assert_eq!(align_up(5, 4), 8);
        assert_eq!(align_up(6, 8), 8);
        assert_eq!(align_up(9, 8), 16);
        // Past a u32, held at the top rather than wrapped (#2061).
        assert_eq!(align_up(u32::MAX - 2, 8), u32::MAX);
        let three_gb = crate::shape::array_layout((1, 1), 3_000_000_000);
        assert_eq!(crate::shape::tuple_layout([three_gb, three_gb]).1, u32::MAX);
    }

    // ── type_size_align ─────────────────────────────────────────

    fn empty_cache() -> LayoutCache {
        LayoutCache::new(rask_ast::Target::LP64)
    }

    /// Shorthand: type_size_align with empty cache (for primitive tests)
    fn tsa(ty: &Type) -> (u32, u32) {
        type_size_align(ty, &empty_cache())
    }

    /// A pointer is the target's word; the copy rule's cache measures 8
    /// whatever the target (`mem.value/VS7a`), so `Three` is 24 there and 16
    /// in a 32-bit layout.
    #[test]
    fn pointers_follow_the_cache_word() {
        let three = make_struct("Three", vec![("x", "i64"), ("p", "*u8"), ("q", "*u8")]);
        let narrow = LayoutCache::new(rask_ast::Target::for_arch("arm"));
        assert_eq!(compute_struct_layout(&three, &[], &narrow).size, 16);
        assert_eq!(compute_struct_layout(&three, &[], &LayoutCache::for_copy_rule()).size, 24);

        let holder = make_struct("Holder", vec![("v", "Vec<i64>"), ("tag", "u8")]);
        assert_eq!(compute_struct_layout(&holder, &[], &narrow).size, 8);
        // The runtime's string is 16 bytes on every target.
        assert_eq!(type_size_align(&Type::String, &narrow), (16, 8));
        assert_eq!(type_size_align(&Type::RawPtr(Box::new(Type::U8)), &narrow), (4, 4));
    }

    #[test]
    fn bare_generic_container_name_is_pointer_sized() {
        // `type Counts = Map` stores the alias target as the raw string "Map",
        // so it reaches type_size_align as UnresolvedNamed rather than
        // UnresolvedGeneric. It must resolve like the generic form does (#545),
        // not fall into the unknown-type warning path.
        assert_eq!(tsa(&Type::UnresolvedNamed("Map".to_string())), (8, 8));
        assert_eq!(tsa(&Type::UnresolvedNamed("Vec".to_string())), (8, 8));
        assert_eq!(tsa(&Type::UnresolvedNamed("Mutex".to_string())), (8, 8));
    }

    #[test]
    fn user_type_named_like_a_builtin_container_uses_its_own_cached_size() {
        // A user struct can share a name with a builtin container (e.g. `Wide`,
        // also the name of the SIMD-vector generic). It's its own id, so its
        // layout is the one found.
        let mut cache = LayoutCache::new(rask_ast::Target::LP64);
        cache.insert(LayoutKey::of(id_of("Wide")), (24, 8));
        assert_eq!(type_size_align(&Type::Named(id_of("Wide")), &cache), (24, 8));
    }

    #[test]
    fn an_instance_is_found_by_its_arguments_and_falls_back_to_the_shared_layout() {
        let pair = id_of("Big");
        let mut cache = LayoutCache::new(rask_ast::Target::LP64);
        cache.insert(LayoutKey::of(pair), (16, 8));
        cache.insert(LayoutKey::instance(pair, vec![Type::String]), (32, 8));
        let at = |arg: Type| Type::Generic { base: pair, args: vec![GenericArg::Type(Box::new(arg))] };
        assert_eq!(type_size_align(&at(Type::String), &cache), (32, 8));
        assert_eq!(type_size_align(&at(Type::I32), &cache), (16, 8));
    }

    #[test]
    fn primitive_sizes() {
        // A scalar is as wide as it says it is — the same answer
        // MIR gave (#1083).
        assert_eq!(tsa(&Type::Bool), (1, 1));
        assert_eq!(tsa(&Type::I8), (1, 1));
        assert_eq!(tsa(&Type::U8), (1, 1));
        assert_eq!(tsa(&Type::I16), (2, 2));
        assert_eq!(tsa(&Type::U16), (2, 2));
        assert_eq!(tsa(&Type::I32), (4, 4));
        assert_eq!(tsa(&Type::U32), (4, 4));
        assert_eq!(tsa(&Type::F32), (4, 4));
        assert_eq!(tsa(&Type::I64), (8, 8));
        assert_eq!(tsa(&Type::U64), (8, 8));
        assert_eq!(tsa(&Type::F64), (8, 8));
        assert_eq!(tsa(&Type::Char), (4, 4));
    }

    #[test]
    fn string_is_sso_inline() {
        let (size, align) = tsa(&Type::String);
        assert_eq!(size, 16); // 16-byte SSO inline (RaskStr union)
        assert_eq!(align, 8);
    }

    #[test]
    fn unit_is_zero_size() {
        assert_eq!(tsa(&Type::Unit), (0, 1));
    }

    #[test]
    fn never_is_zero_size() {
        assert_eq!(tsa(&Type::Never), (0, 1));
    }

    #[test]
    fn option_i32_layout() {
        // [tag:1][pad:3][i32:4]
        let (size, align) = tsa(&Type::option(Type::I32));
        assert_eq!(align, 4);
        assert_eq!(size, 8);
    }

    #[test]
    fn option_i8_layout() {
        // [tag:1][i8:1]
        let (size, align) = tsa(&Type::option(Type::I8));
        assert_eq!(align, 1);
        assert_eq!(size, 2);
    }

    /// The C scalar names are the cache's target's, whatever another
    /// compilation in the same process is for: `long` and `size_t` are as wide
    /// as a pointer on 32-bit ARM and 64-bit x86, and a plain `char` is
    /// unsigned on one and signed on the other.
    #[test]
    fn c_scalars_follow_the_cache_target() {
        let c = make_struct("C", vec![("a", "c_long"), ("b", "c_size"), ("c", "c_char")]);
        let arm = LayoutCache::new(rask_ast::Target::for_arch("arm"));
        let x86 = LayoutCache::new(rask_ast::Target::for_arch("x86_64"));
        assert_eq!(compute_struct_layout(&c, &[], &arm).size, 12);
        assert_eq!(compute_struct_layout(&c, &[], &x86).size, 24);
    }

    /// A cache that knows `Link` as the stdlib declares it, `@handle(niche)`,
    /// under a test id, and the `Link<i32>` that names it.
    fn declared_link() -> (LayoutCache, Type) {
        let id = TypeId(100);
        let niche = rask_ast::attr::AttrArg { label: None, value: rask_ast::attr::AttrValue::synthetic_name("niche") };
        let link = make_struct_with_attrs("Link", vec![], vec![rask_ast::attr::Attr::synthetic("handle", Some(vec![niche]))]);
        let mut cache = LayoutCache::new(rask_ast::Target::LP64);
        assert!(cache.note_declared_size(id, &link));
        (cache, Type::Generic { base: id, args: vec![GenericArg::Type(Box::new(Type::I32))] })
    }

    /// A sequence is a closure at run time, so a `Sequence<T>` field is one
    /// word by its declaration, not a guess (#2417).
    #[test]
    fn sequence_is_one_word() {
        for item in ["sequence", "sequence_mut"] {
            let lang = rask_ast::attr::AttrArg { label: None, value: rask_ast::attr::AttrValue::synthetic_name(item) };
            let seq = make_struct_with_attrs("Sequence", vec![], vec![rask_ast::attr::Attr::synthetic("lang", Some(vec![lang]))]);
            let mut cache = LayoutCache::new(rask_ast::Target::LP64);
            assert!(cache.note_declared_size(TypeId(100), &seq));
            let ty = Type::Generic { base: TypeId(100), args: vec![GenericArg::Type(Box::new(Type::I64))] };
            assert_eq!(type_size_align(&ty, &cache), (8, 8));
        }
    }

    #[test]
    fn option_link_niche_optimized() {
        // `Link<T>?` uses null for `none` — same size as a link, no tag
        let (cache, link_ty) = declared_link();
        assert_eq!(type_size_align(&Type::option(link_ty), &cache), (8, 8));
    }

    #[test]
    fn link_size() {
        // `Link<T>` is the node's address — 8 bytes, nothing else
        let (cache, link_ty) = declared_link();
        assert_eq!(type_size_align(&link_ty, &cache), (8, 8));
    }

    #[test]
    fn result_i32_i64_layout() {
        // [tag:1][pad:3][origin_line:4][origin_file:8][payload:8]
        let (size, align) = tsa(&Type::Result {
            ok: Box::new(Type::I32),
            err: Box::new(Type::I64),
        });
        assert_eq!(align, 8);
        assert_eq!(size, 24);
    }

    #[test]
    fn result_same_types() {
        let (size, align) = tsa(&Type::Result {
            ok: Box::new(Type::I32),
            err: Box::new(Type::I32),
        });
        // The 4-byte payload at 16, rounded up to the origin pointer's 8.
        assert_eq!(align, 8);
        assert_eq!(size, 24);
    }

    #[test]
    fn tuple_layout() {
        // (i32, i64) → offset 0: i32(4), pad to 8, offset 8: i64(8) → total 16
        let (size, align) = tsa(&Type::Tuple(vec![Type::I32, Type::I64]));
        assert_eq!(align, 8);
        assert_eq!(size, 16);
    }

    #[test]
    fn tuple_i8_i8() {
        let (size, align) = tsa(&Type::Tuple(vec![Type::I8, Type::I8]));
        assert_eq!(align, 1);
        assert_eq!(size, 2);
    }

    #[test]
    fn array_layout() {
        // [i32; 5] → 4 * 5
        let (size, align) = tsa(&Type::Array {
            elem: Box::new(Type::I32),
            len: 5.into(),
        });
        assert_eq!(size, 20);
        assert_eq!(align, 4);
    }

    #[test]
    fn fn_pointer_size() {
        let (size, align) = tsa(&Type::Fn {
            params: vec![FnParam::borrowed(Type::I32)],
            ret: Box::new(Type::I32),
        });
        assert_eq!(size, 8);
        assert_eq!(align, 8);
    }

    #[test]
    fn cache_resolves_user_defined_type() {
        let mut cache = LayoutCache::new(rask_ast::Target::LP64);
        cache.insert(LayoutKey::of(id_of("Color")), (1, 1));
        let (size, align) = type_size_align(&Type::Named(id_of("Color")), &cache);
        assert_eq!(size, 1);
        assert_eq!(align, 1);
    }

    #[test]
    fn struct_field_uses_cache() {
        // Struct Inner { x: i32, y: i32 } → size 16, align 8 (i32 stored as i64)
        // Struct Outer { inner: Inner, z: i32 }
        let mut cache = LayoutCache::new(rask_ast::Target::LP64);
        cache.insert(LayoutKey::of(id_of("Inner")), (16, 8));
        let decl = make_struct("Outer", vec![("inner", "Inner"), ("z", "i32")]);
        let layout = compute_struct_layout(&decl, &[], &cache);
        assert_eq!(layout.fields[0].size, 16); // Inner
        assert_eq!(layout.fields[0].align, 8);
        assert_eq!(layout.fields[1].offset, 16); // z at offset 16
        assert_eq!(layout.size, 24); // 16 + 8 = 24
        assert_eq!(layout.align, 8);
    }

    // ── compute_struct_layout ───────────────────────────────────

    #[test]
    fn empty_struct() {
        let decl = make_struct("Empty", vec![]);
        let layout = compute_struct_layout(&decl, &[], &empty_cache());
        assert_eq!(layout.name, "Empty");
        assert_eq!(layout.size, 0);
        assert_eq!(layout.align, 1);
        assert!(layout.fields.is_empty());
    }

    #[test]
    fn single_field_struct() {
        let decl = make_struct("Point", vec![("x", "i32")]);
        let layout = compute_struct_layout(&decl, &[], &empty_cache());
        assert_eq!(layout.name, "Point");
        assert_eq!(layout.size, 4);
        assert_eq!(layout.align, 4);
        assert_eq!(layout.fields.len(), 1);
        assert_eq!(layout.fields[0].name, "x");
        assert_eq!(layout.fields[0].offset, 0);
        assert_eq!(layout.fields[0].size, 4);
    }

    #[test]
    fn two_field_struct() {
        let decl = make_struct("Point", vec![("x", "i32"), ("y", "i32")]);
        let layout = compute_struct_layout(&decl, &[], &empty_cache());
        assert_eq!(layout.size, 8);
        assert_eq!(layout.align, 4);
        assert_eq!(layout.fields[0].offset, 0);
        assert_eq!(layout.fields[1].offset, 4);
    }

    // ── compute_enum_layout ─────────────────────────────────────

    #[test]
    fn fieldless_enum() {
        // enum Color { Red, Green, Blue } → tag only, no payload
        let decl = make_enum(
            "Color",
            vec![("Red", vec![]), ("Green", vec![]), ("Blue", vec![])],
        );
        let layout = compute_enum_layout(&decl, &[], &empty_cache());
        assert_eq!(layout.name, "Color");
        assert_eq!(layout.tag_offset, 0); // E1: tag first
        assert_eq!(layout.variants.len(), 3);
        assert_eq!(layout.variants[0].tag, 0);
        assert_eq!(layout.variants[1].tag, 1);
        assert_eq!(layout.variants[2].tag, 2);
        // No payload: the one-byte tag is the whole value.
        assert_eq!(layout.size, 1);
    }

    #[test]
    fn enum_with_payload() {
        // enum Shape { Circle(i32), Rect(i32, i32) }
        let decl = make_enum(
            "Shape",
            vec![("Circle", vec!["i32"]), ("Rect", vec!["i32", "i32"])],
        );
        let layout = compute_enum_layout(&decl, &[], &empty_cache());
        assert_eq!(layout.tag_offset, 0);
        assert!(matches!(layout.tag_ty, Type::U8)); // <=256 variants

        // Each field at its own width.
        assert_eq!(layout.variants[0].payload_size, 4);
        assert_eq!(layout.variants[1].payload_size, 8);

        // All variants share the same payload_offset, aligned for an i32.
        assert_eq!(layout.variants[0].payload_offset, layout.variants[1].payload_offset);
        assert_eq!(layout.variants[0].payload_offset, 4);

        // Tag (1) + padding (3) + max payload (8).
        assert_eq!(layout.size, 12);
        assert_eq!(layout.align, 4);
    }

    #[test]
    fn enum_mixed_payload_sizes() {
        // enum Msg { Empty, Single(i32), Pair(i32, i32) }
        let decl = make_enum(
            "Msg",
            vec![
                ("Empty", vec![]),
                ("Single", vec!["i32"]),
                ("Pair", vec!["i32", "i32"]),
            ],
        );
        let layout = compute_enum_layout(&decl, &[], &empty_cache());

        assert_eq!(layout.variants[0].payload_size, 0);
        assert_eq!(layout.variants[1].payload_size, 4);
        assert_eq!(layout.variants[2].payload_size, 8);

        // Tag (1) + padding (3) + max payload (8).
        assert_eq!(layout.size, 12);
    }

    // ── Field reordering (S1/L4) ──────────────────────────────────

    fn make_struct_with_attrs(name: &str, fields: Vec<(&str, &str)>, attrs: Vec<rask_ast::attr::Attr>) -> TypeDef {
        TypeDef::Struct {
            name: name.to_string(),
            type_params: vec![],
            comptime_params: Vec::new(),
            field_decls: vec![rask_types::MemberDecl::default(); fields.len()],
            fields: fields.into_iter().map(|(n, ty)| (n.to_string(), written(ty))).collect(),
            methods: vec![],
            is_resource: false,
            copies: false,
            is_binary: false,
            private_fields: vec![],
            undecodable_fields: vec![],
            is_transitive_resource: false,
            no_encode: false,
            no_decode: false,
            reads_as: None,
            temporary: None,
            doc: None,
            attrs,
        }
    }

    #[test]
    fn field_reorder_largest_alignment_first() {
        // Source: a: u8, b: u64, c: u16. S1/L4 sorts by alignment, largest
        // first, so the word comes before the halfword before the byte. This
        // used to assert source order, because every scalar had the same
        // alignment and the stable sort never moved anything (#1083).
        let decl = make_struct("Mixed", vec![("a", "u8"), ("b", "u64"), ("c", "u16")]);
        let layout = compute_struct_layout(&decl, &[], &empty_cache());
        assert_eq!(layout.fields[0].name, "b");
        assert_eq!(layout.fields[1].name, "c");
        assert_eq!(layout.fields[2].name, "a");
        // Declaration order is still recorded — `reflect.fields<T>()` reports it.
        assert_eq!(layout.fields[0].decl_index, 1);
        assert_eq!(layout.fields[1].decl_index, 2);
        assert_eq!(layout.fields[2].decl_index, 0);
        // 8 + 2 + 1, padded to the struct's alignment.
        assert_eq!(layout.size, 16);
        assert_eq!(layout.align, 8);
    }

    #[test]
    fn field_reorder_with_different_alignments() {
        // Use cache to give types different alignments
        let mut cache = LayoutCache::new(rask_ast::Target::LP64);
        cache.insert(LayoutKey::of(id_of("Small")), (1, 1));   // 1-byte align
        cache.insert(LayoutKey::of(id_of("Medium")), (4, 4));   // 4-byte align
        cache.insert(LayoutKey::of(id_of("Large")), (16, 8));    // 8-byte align

        let decl = make_struct("Ordered", vec![
            ("s", "Small"), ("m", "Medium"), ("l", "Large"),
        ]);
        let layout = compute_struct_layout(&decl, &[], &cache);

        // Reordered: Large (align 8), Medium (align 4), Small (align 1)
        assert_eq!(layout.fields[0].name, "l");
        assert_eq!(layout.fields[1].name, "m");
        assert_eq!(layout.fields[2].name, "s");
    }

    #[test]
    fn field_reorder_reduces_padding() {
        let mut cache = LayoutCache::new(rask_ast::Target::LP64);
        cache.insert(LayoutKey::of(id_of("Small")), (1, 1));
        cache.insert(LayoutKey::of(id_of("Big")), (8, 8));

        // Source order: Small, Big, Small → 1 + 7pad + 8 + 1 + 7pad = 24
        // Reordered:   Big, Small, Small → 8 + 1 + 1 + 6pad = 16 (if true sizes)
        // With current codegen (all 8-byte), reordering still sorts by alignment desc
        let decl = make_struct("Padded", vec![
            ("s1", "Small"), ("b", "Big"), ("s2", "Small"),
        ]);
        let layout = compute_struct_layout(&decl, &[], &cache);
        assert_eq!(layout.fields[0].name, "b");
        // s1, s2 have equal alignment — stable sort preserves relative order
        assert_eq!(layout.fields[1].name, "s1");
        assert_eq!(layout.fields[2].name, "s2");
    }

    #[test]
    fn c_layout_preserves_source_order() {
        let mut cache = LayoutCache::new(rask_ast::Target::LP64);
        cache.insert(LayoutKey::of(id_of("Small")), (1, 1));
        cache.insert(LayoutKey::of(id_of("Big")), (8, 8));

        let decl = make_struct_with_attrs(
            "CStruct",
            vec![("s", "Small"), ("b", "Big")],
            vec![rask_ast::attr::Attr::synthetic(
                "layout",
                Some(vec![rask_ast::attr::AttrArg {
                    label: None,
                    value: rask_ast::attr::AttrValue::synthetic_name("C"),
                }]),
            )],
        );
        let layout = compute_struct_layout(&decl, &[], &cache);

        // @layout(C): source order preserved
        assert_eq!(layout.fields[0].name, "s");
        assert_eq!(layout.fields[1].name, "b");
    }

    #[test]
    fn empty_struct_reorder_noop() {
        let decl = make_struct("Empty", vec![]);
        let layout = compute_struct_layout(&decl, &[], &empty_cache());
        assert_eq!(layout.size, 0);
        assert_eq!(layout.fields.len(), 0);
    }

}
