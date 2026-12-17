// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! A value a comptime run left in memory, written out as constant data.
//!
//! The run built the value at its type's layout, so most of it is copied as
//! it stands: every scalar, every field at its offset, an optional's tag and
//! the payload the tag says is there. What it can't copy is an address. A
//! string's header points at its characters, so the characters are read and
//! written out as a constant string. A top-level `Vec` or `Map` becomes its
//! elements, which lowering builds a fresh collection from at each use. Any
//! other pointer is memory a constant can't hold, and an error at the
//! `comptime` that made it (ctrl.comptime/CT58, CT69).
//!
//! Padding stays zero: only the bytes a type gives meaning are copied, so the
//! same program folds to the same data every time.

use rask_comptime::{ComptimeValue, SerializedConst};
use rask_layout::FieldLayout;
use rask_mir::lower::MirContext;
use rask_mir::{ComptimeGlobalMeta, ContainerKind, FoldedForm, MirType};
use rask_mono::runtime_abi::{RASK_TAG_ABSENT, RASK_TAG_PRESENT};
use rask_mono::MonoProgram;
use rask_types::abi::{TAG_BYTES, TAG_OFFSET};

/// One side of the copy: the run's layouts, on the compiler's machine, or the
/// program's, on the machine it's built for. They differ in pointer width
/// when the build is for another machine, so a `usize` field moves and
/// narrows on its way across.
#[derive(Clone, Copy)]
pub(crate) struct Side<'a, 'c> {
    pub ctx: &'a MirContext<'c>,
    pub mono: &'a MonoProgram,
}

/// A value's type on each side: what the run stored, and what the program
/// gets.
pub(crate) struct Typed<'t> {
    pub ran: &'t MirType,
    pub out: &'t MirType,
}

/// The constant data for the value of type `ty` that a run left in the const
/// slot at `slot`. `elems` are the checked type's arguments on each side,
/// which say what a collection holds.
///
/// # Safety
/// `slot` is the slot of a const whose init thunk just ran to completion, and
/// `ty.ran` is the type that thunk stored there.
pub(crate) unsafe fn read_slot(
    slot: usize,
    ty: Typed,
    elems: (&[MirType], &[MirType]),
    run: Side,
    prog: Side,
) -> Result<ComptimeGlobalMeta, String> {
    let meta = |form, out: Reader, elem_count, elem, map_types| ComptimeGlobalMeta {
        form,
        bytes: out.bytes,
        elem_count,
        elem,
        map_types,
        string_relocs: out.relocs,
    };
    // The slot holds an aggregate's address, or a scalar itself.
    let at = if ty.ran.passed_by_address() { *(slot as *const usize) } else { slot };
    match (ty.ran, ty.out) {
        (MirType::Buffer, MirType::Buffer) => {
            let text = rask_miri::memory::string_bytes(at).to_vec();
            Ok(ComptimeGlobalMeta { form: FoldedForm::Text, bytes: text, elem_count: 0, elem: None, map_types: None, string_relocs: Vec::new() })
        }
        (MirType::Container(ContainerKind::Vec), MirType::Container(ContainerKind::Vec)) => {
            let (Some(ran), Some(out_elem)) = (elems.0.first(), elems.1.first()) else {
                return Err("a list whose element type isn't known".into());
            };
            let (ptr, len) = rask_miri::memory::vec_parts(*(at as *const usize));
            let (from, to) = (rask_layout::size_of(ran, run.ctx.target()) as usize, rask_layout::size_of(out_elem, prog.ctx.target()) as usize);
            let mut out = Reader::new(run, prog, to * len);
            for i in 0..len {
                out.read(ptr + i * from, Typed { ran, out: out_elem }, i * to)?;
            }
            Ok(meta(FoldedForm::List, out, len, Some(out_elem.clone()), None))
        }
        (MirType::Container(ContainerKind::Map), MirType::Container(ContainerKind::Map)) => {
            let ([rk, rv], [ok, ov]) = (elems.0, elems.1) else {
                return Err("a map whose key and value types aren't known".into());
            };
            let entry = |side: Side, k: &MirType, v: &MirType| {
                let parts = [k.clone(), v.clone()];
                (rask_layout::tuple_offsets(&parts, side.ctx.target())[1] as usize, rask_layout::size_of(&MirType::Tuple(parts.to_vec()), side.ctx.target()) as usize)
            };
            let (rvoff, rstride) = entry(run, rk, rv);
            let (ovoff, ostride) = entry(prog, ok, ov);
            rask_miri::memory::with_map_entries(*(at as *const usize), rvoff, rstride, |ptr, len| {
                let mut out = Reader::new(run, prog, ostride * len);
                for i in 0..len {
                    out.read(ptr + i * rstride, Typed { ran: rk, out: ok }, i * ostride)?;
                    out.read(ptr + i * rstride + rvoff, Typed { ran: rv, out: ov }, i * ostride + ovoff)?;
                }
                Ok(meta(FoldedForm::Map, out, len, None, Some((ok.clone(), ov.clone()))))
            })
        }
        _ => {
            let mut out = Reader::new(run, prog, rask_layout::size_of(ty.out, prog.ctx.target()) as usize);
            out.read(at, Typed { ran: ty.ran, out: ty.out }, 0)?;
            Ok(meta(FoldedForm::Value, out, 0, None, None))
        }
    }
}

struct Reader<'a, 'c> {
    run: Side<'a, 'c>,
    prog: Side<'a, 'c>,
    bytes: Vec<u8>,
    relocs: Vec<(usize, String)>,
}

fn gap(what: impl Into<String>) -> String {
    what.into()
}

/// Each field as laid out on the machine comptime ran on, beside the same
/// field on the machine the program is for. Layout orders fields by size, so
/// once a `usize` narrows the two orders differ and position says nothing:
/// `{ b: usize, c: u64 }` puts `b` first on a 32-bit machine and `c` first on
/// a 64-bit one.
fn same_fields<'f>(ran: &'f [FieldLayout], out: &'f [FieldLayout], owner: &str) -> Result<Vec<(&'f FieldLayout, &'f FieldLayout)>, String> {
    out.iter()
        .map(|of| {
            ran.iter()
                .find(|rf| rf.name == of.name)
                .map(|rf| (rf, of))
                .ok_or_else(|| gap(format!("a `{owner}` whose field `{}` comptime's build doesn't have", of.name)))
        })
        .collect()
}

impl<'a, 'c> Reader<'a, 'c> {
    fn new(run: Side<'a, 'c>, prog: Side<'a, 'c>, len: usize) -> Self {
        Reader { run, prog, bytes: vec![0; len], relocs: Vec::new() }
    }

    /// The value of type `ty.ran` at address `src`, into the output at `at`
    /// as a `ty.out`.
    unsafe fn read(&mut self, src: usize, ty: Typed, at: usize) -> Result<(), String> {
        let (rt, ot) = (self.run.ctx.target(), self.prog.ctx.target());
        match (ty.ran, ty.out) {
            (
                MirType::Bool | MirType::Char
                | MirType::I8 | MirType::I16 | MirType::I32 | MirType::I64 | MirType::I128
                | MirType::U8 | MirType::U16 | MirType::U32 | MirType::U64 | MirType::U128
                | MirType::F32 | MirType::F64 | MirType::SimdVector { .. },
                _,
            ) if ty.ran == ty.out => {
                self.copy(src, at, rask_layout::size_of(ty.out, self.prog.ctx.target()) as usize);
            }
            // A `usize` or `isize` on a machine of another width.
            (
                MirType::I64 | MirType::U64,
                MirType::I32 | MirType::U32,
            ) => {
                let wide = self.load(src, 8);
                let signed = matches!(ty.out, MirType::I32);
                let fits = if signed {
                    i32::try_from(wide as i64).is_ok()
                } else {
                    u32::try_from(wide).is_ok()
                };
                if !fits {
                    let shown = if signed { (wide as i64).to_string() } else { wide.to_string() };
                    return Err(gap(format!(
                        "{shown}, which doesn't fit in the {}-bit `{}` of the machine the program is for",
                        ot.pointer_bits(),
                        if signed { ot.isize_spelling() } else { ot.usize_spelling() },
                    )));
                }
                self.put(at, &(wide as u32).to_le_bytes());
            }
            (MirType::Buffer, MirType::Buffer) => {
                let text = rask_miri::memory::string_bytes(src);
                let text = std::str::from_utf8(text).map_err(|_| gap("bytes that aren't text"))?;
                let mut slot = SerializedConst::default();
                ComptimeValue::String(text.to_string()).write_element(&mut slot).ok_or_else(|| gap("a string"))?;
                self.put(at, &slot.bytes);
                self.relocs.extend(slot.string_relocs.into_iter().map(|(o, t)| (at + o, t)));
            }
            (MirType::Struct(r), MirType::Struct(o)) => {
                let (from, to) = (&self.run.mono.struct_layouts[r.id as usize], &self.prog.mono.struct_layouts[o.id as usize]);
                for (rf, of) in same_fields(&from.fields, &to.fields, &to.name)? {
                    self.field(rf, of, src + rf.offset as usize, at + of.offset as usize, &to.name)?;
                }
            }
            (MirType::Enum(r), MirType::Enum(o)) => {
                let (from, to) = (&self.run.mono.enum_layouts[r.id as usize], &self.prog.mono.enum_layouts[o.id as usize]);
                let width = to.tag_ty.scalar_bytes().ok_or_else(|| gap("an enum tag"))? as usize;
                let tag = self.load(src + from.tag_offset as usize, width);
                let (Some(rv), Some(ov)) = (from.variants.iter().find(|v| v.tag == tag), to.variants.iter().find(|v| v.tag == tag)) else {
                    return Err(gap(format!("a `{}` with no variant tagged {tag}", to.name)));
                };
                self.copy(src + from.tag_offset as usize, at + to.tag_offset as usize, width);
                for (rf, of) in same_fields(&rv.fields, &ov.fields, &to.name)? {
                    let (roff, ooff) = ((rv.payload_offset + rf.offset) as usize, (ov.payload_offset + of.offset) as usize);
                    self.field(rf, of, src + roff, at + ooff, &to.name)?;
                }
            }
            (MirType::Option(ri), MirType::Option(oi)) => {
                if matches!(**oi, MirType::Link(_)) {
                    return Err(gap("a link"));
                }
                let (rp, op) = (rask_layout::payload_offset_of(ty.ran, rt) as usize, rask_layout::payload_offset_of(ty.out, ot) as usize);
                if self.tag(src, at) == RASK_TAG_PRESENT as u64 {
                    self.read(src + rp, Typed { ran: ri, out: oi }, at + op)?;
                }
            }
            (MirType::Result { ok: rok, err: rerr }, MirType::Result { ok: ook, err: oerr }) => {
                let (rp, op) = (rask_layout::payload_offset_of(ty.ran, rt) as usize, rask_layout::payload_offset_of(ty.out, ot) as usize);
                let side = if self.tag(src, at) == RASK_TAG_ABSENT as u64 { Typed { ran: rerr, out: oerr } } else { Typed { ran: rok, out: ook } };
                self.read(src + rp, side, at + op)?;
            }
            (MirType::Tuple(rparts), MirType::Tuple(oparts)) if rparts.len() == oparts.len() => {
                let offsets = rask_layout::tuple_offsets(rparts, rt).into_iter().zip(rask_layout::tuple_offsets(oparts, ot));
                for ((rpart, opart), (roff, ooff)) in rparts.iter().zip(oparts).zip(offsets) {
                    self.read(src + roff as usize, Typed { ran: rpart, out: opart }, at + ooff as usize)?;
                }
            }
            (MirType::Array { elem: re, len }, MirType::Array { elem: oe, len: olen }) if len == olen => {
                let (rs, os) = (rask_layout::size_of(&**re, self.run.ctx.target()) as usize, rask_layout::size_of(&**oe, self.prog.ctx.target()) as usize);
                for i in 0..*len as usize {
                    self.read(src + i * rs, Typed { ran: re, out: oe }, at + i * os)?;
                }
            }
            (_, MirType::InterfaceObject { .. }) => return Err(gap("an `any` value, which points at a box")),
            (_, MirType::Union(_)) => return Err(gap("an error union")),
            (_, MirType::Container(kind)) => {
                let what = match kind {
                    ContainerKind::Vec => "a list".to_string(),
                    ContainerKind::Map => "a map".to_string(),
                    other => format!("a `{other:?}`"),
                };
                return Err(gap(format!("{what}, which owns memory a constant can't hold")));
            }
            (_, MirType::Heap(_) | MirType::Ptr | MirType::RawPtr | MirType::FuncPtr(_) | MirType::Link(_)) => {
                return Err(gap(format!("a `{}`, which points at memory a constant can't hold", ty.out)));
            }
            (MirType::Void, MirType::Void) => {}
            (ran, out) => return Err(gap(format!("a value that ran as a `{ran}` and goes into the program as a `{out}`"))),
        }
        Ok(())
    }

    /// A field of a struct or an enum variant, at the type its layout gives it
    /// on each side.
    unsafe fn field(&mut self, rf: &FieldLayout, of: &FieldLayout, src: usize, at: usize, owner: &str) -> Result<(), String> {
        let (ran, out) = (self.run.ctx.type_to_mir(&rf.ty), self.prog.ctx.type_to_mir(&of.ty));
        self.read(src, Typed { ran: &ran, out: &out }, at).map_err(|why| format!("{why} (field `{}` of `{owner}`)", of.name))
    }

    /// A wrapper's tag, copied; the origin of a `T or E` stays zero, since a
    /// constant has no `try` site.
    unsafe fn tag(&mut self, src: usize, at: usize) -> u64 {
        let width = TAG_BYTES as usize;
        self.copy(src + TAG_OFFSET as usize, at + TAG_OFFSET as usize, width);
        self.load(src + TAG_OFFSET as usize, width)
    }

    /// A little-endian unsigned integer of `width` bytes at `src`.
    unsafe fn load(&self, src: usize, width: usize) -> u64 {
        let mut raw = [0u8; 8];
        raw[..width].copy_from_slice(std::slice::from_raw_parts(src as *const u8, width));
        u64::from_le_bytes(raw)
    }

    unsafe fn copy(&mut self, src: usize, at: usize, len: usize) {
        let raw = std::slice::from_raw_parts(src as *const u8, len).to_vec();
        self.put(at, &raw);
    }

    fn put(&mut self, at: usize, raw: &[u8]) {
        if self.bytes.len() < at + raw.len() {
            self.bytes.resize(at + raw.len(), 0);
        }
        self.bytes[at..at + raw.len()].copy_from_slice(raw);
    }
}
