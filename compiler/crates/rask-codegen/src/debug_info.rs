// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! DWARF debug info — all debug concerns live here (DI1–DI5).
//!
//! Collects per-function debug data after Cranelift compilation, then emits
//! `.debug_info`, `.debug_abbrev`, `.debug_line`, and `.debug_str` sections.
//! Only active in debug builds — release builds skip this module entirely.
//!
//! ## Linking requirement
//!
//! The Rask .o must appear *before* the C runtime sources on the link
//! command so our DWARF sections land at offset 0 in each merged section.
//! See `link.rs` for the ordering.

use std::collections::HashMap;

use gimli::write::{
    Address, AttributeValue, DwarfUnit, Range, RangeList, EndianVec, LineProgram, LineString,
    Sections, UnitEntryId, Writer,
};
use gimli::{
    DW_AT_abstract_origin, DW_AT_byte_size, DW_AT_call_file, DW_AT_call_line,
    DW_AT_comp_dir, DW_AT_encoding, DW_AT_external, DW_AT_high_pc, DW_AT_inline,
    DW_AT_language, DW_AT_low_pc, DW_AT_name, DW_AT_producer, DW_AT_ranges, DW_AT_stmt_list,
    DW_AT_type,
    DW_ATE_address, DW_ATE_boolean, DW_ATE_float, DW_ATE_signed, DW_ATE_unsigned,
    DW_INL_inlined, DW_LANG_C99, DW_TAG_base_type, DW_TAG_formal_parameter,
    DW_TAG_inlined_subroutine, DW_TAG_subprogram, DW_TAG_variable,
    Encoding, Format, LineEncoding, RunTimeEndian, SectionId,
};
use object::write::{Object, Relocation, SymbolId};
use rask_layout::{EnumLayout, StructLayout};

use crate::CodegenError;

// ── Public types ─────────────────────────────────────────────────────────────

/// Source location entry mapping native code offset to a place in a source file.
#[derive(Debug, Clone)]
pub struct SrcLocEntry {
    /// Offset within the function's native code
    pub native_offset: u32,
    /// Past-the-end offset of the code this entry covers
    pub native_end: u32,
    /// Which file (`Span.file_id`) the offset is in
    pub file_id: u16,
    /// Byte offset in that file
    pub source_offset: u32,
    /// The inline region the instruction came from (`rask_mir::InlineRegion`)
    pub inlined: Option<u32>,
}

/// The places a function's instructions came from, behind Cranelift's
/// `SourceLoc`.
///
/// A `SourceLoc` is one 32-bit number, too small for a file and a byte offset
/// together, and it used to hold just the offset. In a package the same offset
/// is in every file, so the line table could not tell them apart and DWARF was
/// left out for anything but a single file (#2076). Now the number is an index
/// into this table, one per function, and the table keeps both halves.
///
/// A place also says which inlined call it sits in, so code inlined twice
/// from one function gets a place per call.
#[derive(Default)]
pub struct SrcLocTable {
    places: Vec<Place>,
    index: HashMap<(u16, usize, usize, Option<u32>), u32>,
}

/// Where an instruction came from.
#[derive(Clone, Copy, Debug)]
pub struct Place {
    pub span: rask_ast::Span,
    /// The inline region it sits in, an index into the function's
    /// `rask_mir::InlineRegion`s; `None` for the function's own code.
    pub inlined: Option<u32>,
}

impl SrcLocTable {
    /// The `SourceLoc` for where `span` starts, in inline region `inlined`.
    /// A span with no extent is synthesized code and gets none, so it is
    /// attributed to no line.
    pub fn loc(&mut self, span: rask_ast::Span, inlined: Option<u32>) -> cranelift_codegen::ir::SourceLoc {
        use cranelift_codegen::ir::SourceLoc;
        if span.end == 0 {
            return SourceLoc::default();
        }
        let places = &mut self.places;
        let i = *self.index.entry((span.file_id, span.start, span.end, inlined)).or_insert_with(|| {
            places.push(Place { span, inlined });
            (places.len() - 1) as u32
        });
        // +1: SourceLoc(0) is something Cranelift keeps for itself.
        SourceLoc::new(i + 1)
    }

    /// Where a `SourceLoc` this table handed out points.
    fn place(&self, loc: cranelift_codegen::ir::SourceLoc) -> Option<Place> {
        if loc.is_default() || loc.bits() == 0 {
            return None;
        }
        self.places.get(loc.bits() as usize - 1).copied()
    }

    /// The place behind each `SourceLoc`, at `bits - 1`.
    pub fn into_places(self) -> Vec<Place> {
        self.places
    }
}

/// DWARF type category for a variable's type.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TypeKind {
    Signed,
    Unsigned,
    Float,
    Boolean,
    Address, // pointer / raw address
    Other,   // struct, enum, string — emitted as opaque structure
}

/// Debug info for a single variable or parameter.
#[derive(Debug, Clone)]
pub struct VarInfo {
    pub name: String,
    pub type_name: String,
    pub byte_size: u32,
    pub type_kind: TypeKind,
}

/// DI5: An inlined call with the native code that came from it.
#[derive(Debug, Clone)]
pub struct InlinedCalleeInfo {
    pub callee_name: String,
    pub call_site_file: u16,
    pub call_site_offset: u32,
    /// The inlined call this one sits in, an index into the same list;
    /// `None` when it sits directly in the function.
    pub parent: Option<usize>,
    /// Native `[start, end)` ranges, sorted and merged. Code inlined from
    /// one call need not be contiguous: the optimizer interleaves it with
    /// the caller's, and a nested call's code is inside its parent's.
    pub ranges: Vec<(u32, u32)>,
}

/// Per-function debug info collected after compilation.
#[derive(Debug, Clone)]
pub struct FunctionDebugInfo {
    pub func_id: cranelift_module::FuncId,
    pub name: String,
    pub srclocs: Vec<SrcLocEntry>,
    /// Native code byte length (for DW_AT_high_pc).
    pub code_size: u32,
    /// Formal parameters (DI3).
    pub params: Vec<VarInfo>,
    /// Named local variables (DI3).
    pub locals: Vec<VarInfo>,
    /// DI5: inlined callees with their native address ranges.
    pub inlined_callees: Vec<InlinedCalleeInfo>,
}

/// Per-function debug info with resolved object symbol ID (ready for DWARF emission).
pub struct ResolvedFunctionDebug {
    pub symbol_id: SymbolId,
    pub name: String,
    pub srclocs: Vec<SrcLocEntry>,
    pub code_size: u32,
    pub params: Vec<VarInfo>,
    pub locals: Vec<VarInfo>,
    pub inlined_callees: Vec<InlinedCalleeInfo>,
}

// ── Debug info collection (called from module.rs after each function compile) ─

/// Extract srcloc mappings and variable info from a compiled function.
///
/// Called by CodeGenerator::gen_function after Cranelift compilation.
/// Returns None if no srclocs were emitted.
pub fn collect_function_debug(
    compiled: &cranelift_codegen::CompiledCode,
    places: &SrcLocTable,
    func_id: cranelift_module::FuncId,
    mir_fn: &rask_mir::MirFunction,
    inline_regions: &[rask_mir::InlineRegion],
    struct_layouts: &[StructLayout],
    enum_layouts: &[EnumLayout],
    target: rask_ast::Target,
) -> Option<FunctionDebugInfo> {
    let all_srclocs = compiled.buffer.get_srclocs_sorted();
    let mut srclocs = Vec::new();
    for entry in all_srclocs {
        if let Some(p) = places.place(entry.loc) {
            srclocs.push(SrcLocEntry {
                native_offset: entry.start,
                native_end: entry.end,
                file_id: p.span.file_id,
                source_offset: p.span.start as u32,
                inlined: p.inlined,
            });
        }
    }

    if srclocs.is_empty() {
        return None;
    }

    let code_size = all_srclocs.last().map(|e| e.end).unwrap_or(0);
    let params: Vec<_> = mir_fn.params.iter()
        .map(|p| mir_type_to_var_info(
            p.name.as_deref().unwrap_or("_"),
            &p.ty, struct_layouts, enum_layouts, target,
        ))
        .collect();
    let locals: Vec<_> = mir_fn.locals.iter()
        .filter(|l| l.name.is_some() && !l.is_param)
        .map(|l| mir_type_to_var_info(
            l.name.as_deref().unwrap(),
            &l.ty, struct_layouts, enum_layouts, target,
        ))
        .collect();

    let inlined_callees = compute_inline_ranges(&srclocs, inline_regions);

    Some(FunctionDebugInfo {
        func_id,
        name: mir_fn.name.clone(),
        srclocs,
        code_size,
        params,
        locals,
        inlined_callees,
    })
}

/// Resolve FuncId → SymbolId and prepare for DWARF emission.
pub fn resolve_debug_info(
    debug_info: &[FunctionDebugInfo],
    product: &cranelift_object::ObjectProduct,
) -> Vec<ResolvedFunctionDebug> {
    debug_info.iter()
        .map(|f| {
            let sym = product.function_symbol(f.func_id);
            ResolvedFunctionDebug {
                symbol_id: sym,
                name: f.name.clone(),
                srclocs: f.srclocs.clone(),
                code_size: f.code_size,
                params: f.params.clone(),
                locals: f.locals.clone(),
                inlined_callees: f.inlined_callees.clone(),
            }
        })
        .collect()
}

// ── MIR type → VarInfo conversion ────────────────────────────────────────────

/// Convert a MIR local's type to the VarInfo needed for DWARF DI3/DI4. The
/// size is the layout's, like every other size the backend uses.
fn mir_type_to_var_info(
    name: &str,
    ty: &rask_mir::MirType,
    struct_layouts: &[StructLayout],
    enum_layouts: &[EnumLayout],
    target: rask_ast::Target,
) -> VarInfo {
    use rask_mir::{EnumLayoutId, StructLayoutId};

    let (type_name, type_kind): (String, TypeKind) = match ty {
        rask_mir::MirType::Void     => ("void".into(), TypeKind::Other),
        rask_mir::MirType::Bool     => ("bool".into(), TypeKind::Boolean),
        rask_mir::MirType::I8       => ("i8".into(), TypeKind::Signed),
        rask_mir::MirType::I16      => ("i16".into(), TypeKind::Signed),
        rask_mir::MirType::I32      => ("i32".into(), TypeKind::Signed),
        rask_mir::MirType::I64      => ("i64".into(), TypeKind::Signed),
        rask_mir::MirType::U8       => ("u8".into(), TypeKind::Unsigned),
        rask_mir::MirType::U16      => ("u16".into(), TypeKind::Unsigned),
        rask_mir::MirType::U32      => ("u32".into(), TypeKind::Unsigned),
        rask_mir::MirType::U64      => ("u64".into(), TypeKind::Unsigned),
        rask_mir::MirType::F32      => ("f32".into(), TypeKind::Float),
        rask_mir::MirType::F64      => ("f64".into(), TypeKind::Float),
        rask_mir::MirType::Char     => ("char".into(), TypeKind::Unsigned),
        rask_mir::MirType::Ptr | rask_mir::MirType::RawPtr | rask_mir::MirType::Container(_) => ("ptr".into(), TypeKind::Address),
        rask_mir::MirType::Buffer   => ("buffer".into(), TypeKind::Address),
        rask_mir::MirType::Struct(StructLayoutId { id, .. }) => {
            let sname = struct_layouts.get(*id as usize)
                .map(|s| s.name.clone())
                .unwrap_or_else(|| "struct".into());
            (sname, TypeKind::Other)
        }
        rask_mir::MirType::Enum(EnumLayoutId { id, .. }) => {
            let ename = enum_layouts.get(*id as usize)
                .map(|e| e.name.clone())
                .unwrap_or_else(|| "enum".into());
            (ename, TypeKind::Other)
        }
        rask_mir::MirType::Option(inner) => {
            let inner = mir_type_to_var_info("", inner, struct_layouts, enum_layouts, target);
            (format!("Option<{}>", inner.type_name), TypeKind::Other)
        }
        rask_mir::MirType::Tuple(_) => ("tuple".into(), TypeKind::Other),
        _ => ("unknown".into(), TypeKind::Other),
    };
    VarInfo { name: name.to_owned(), type_name, byte_size: rask_layout::size_of(ty, target), type_kind }
}

// ── DI5: inline range computation ────────────────────────────────────────────

/// For each inline region that has code, the native ranges of the
/// instructions inside it, its nested regions' included, and the region it
/// is nested in.
fn compute_inline_ranges(
    srclocs: &[SrcLocEntry],
    inline_regions: &[rask_mir::InlineRegion],
) -> Vec<InlinedCalleeInfo> {
    let within = |mut r: Option<u32>, region: u32| {
        while let Some(i) = r {
            if i == region {
                return true;
            }
            r = inline_regions.get(i as usize).and_then(|x| x.parent);
        }
        false
    };
    let mut result = Vec::new();
    let mut slot = vec![None; inline_regions.len()];
    for (i, region) in inline_regions.iter().enumerate() {
        let mut ranges: Vec<(u32, u32)> = Vec::new();
        for e in srclocs.iter().filter(|e| within(e.inlined, i as u32) && e.native_end > e.native_offset) {
            match ranges.last_mut() {
                Some(last) if last.1 >= e.native_offset => last.1 = last.1.max(e.native_end),
                _ => ranges.push((e.native_offset, e.native_end)),
            }
        }
        if !ranges.is_empty() {
            slot[i] = Some(result.len());
            result.push(InlinedCalleeInfo {
                callee_name: region.callee_name.clone(),
                call_site_file: region.call_site.file_id,
                call_site_offset: region.call_site.start as u32,
                parent: None,
                ranges,
            });
        }
    }
    // A region with code has a parent with code: the parent's ranges
    // include it.
    for (i, region) in inline_regions.iter().enumerate() {
        if let (Some(me), Some(p)) = (slot[i], region.parent) {
            result[me].parent = slot[p as usize];
        }
    }
    result
}

/// The DIE of inlined call `i`, made under its parent's DIE (made first).
fn inlined_die(
    unit: &mut gimli::write::Unit,
    calls: &[InlinedCalleeInfo],
    dies: &mut [Option<UnitEntryId>],
    function: UnitEntryId,
    i: usize,
) -> UnitEntryId {
    if let Some(d) = dies[i] {
        return d;
    }
    let parent = match calls[i].parent {
        Some(p) => inlined_die(unit, calls, dies, function, p),
        None => function,
    };
    let d = unit.add(parent, DW_TAG_inlined_subroutine);
    dies[i] = Some(d);
    d
}

// ── Internal writer with relocation tracking ─────────────────────────────────

#[derive(Clone)]
struct PendingReloc {
    offset: usize,
    size: u8,
    symbol: SymbolId,
    addend: i64,
}

#[derive(Clone)]
struct RelocWriter {
    inner: EndianVec<RunTimeEndian>,
    relocs: Vec<PendingReloc>,
    symbol_map: Vec<SymbolId>,
}

impl RelocWriter {
    fn new(symbol_map: Vec<SymbolId>) -> Self {
        Self {
            inner: EndianVec::new(RunTimeEndian::Little),
            relocs: Vec::new(),
            symbol_map,
        }
    }
}

impl Writer for RelocWriter {
    type Endian = RunTimeEndian;

    fn endian(&self) -> RunTimeEndian {
        self.inner.endian()
    }

    fn len(&self) -> usize {
        self.inner.len()
    }

    fn write(&mut self, bytes: &[u8]) -> gimli::write::Result<()> {
        self.inner.write(bytes)
    }

    fn write_at(&mut self, offset: usize, bytes: &[u8]) -> gimli::write::Result<()> {
        self.inner.write_at(offset, bytes)
    }

    fn write_address(&mut self, address: Address, size: u8) -> gimli::write::Result<()> {
        let offset = self.inner.len();
        match address {
            Address::Constant(val) => self.inner.write_udata(val, size),
            Address::Symbol { symbol, addend } => {
                self.inner.write_udata(0, size)?;
                if let Some(&sym_id) = self.symbol_map.get(symbol) {
                    self.relocs.push(PendingReloc {
                        offset,
                        size,
                        symbol: sym_id,
                        addend: addend as i64,
                    });
                }
                Ok(())
            }
        }
    }
}

// ── DWARF type deduplication ──────────────────────────────────────────────────

fn get_or_create_type(
    unit: &mut gimli::write::Unit,
    root: UnitEntryId,
    type_map: &mut HashMap<(String, u32), UnitEntryId>,
    var: &VarInfo,
) -> UnitEntryId {
    let key = (var.type_name.clone(), var.byte_size);
    if let Some(&id) = type_map.get(&key) {
        return id;
    }

    let entry_id = match var.type_kind {
        TypeKind::Signed | TypeKind::Unsigned | TypeKind::Float
        | TypeKind::Boolean | TypeKind::Address => {
            let id = unit.add(root, DW_TAG_base_type);
            let encoding = match var.type_kind {
                TypeKind::Signed => DW_ATE_signed,
                TypeKind::Unsigned => DW_ATE_unsigned,
                TypeKind::Float => DW_ATE_float,
                TypeKind::Boolean => DW_ATE_boolean,
                TypeKind::Address => DW_ATE_address,
                TypeKind::Other => unreachable!(),
            };
            unit.get_mut(id).set(
                DW_AT_name,
                AttributeValue::String(var.type_name.as_bytes().to_vec()),
            );
            if var.byte_size > 0 {
                unit.get_mut(id).set(DW_AT_byte_size, AttributeValue::Udata(var.byte_size as u64));
            }
            unit.get_mut(id).set(DW_AT_encoding, AttributeValue::Encoding(encoding));
            id
        }
        TypeKind::Other => {
            let id = unit.add(root, gimli::DW_TAG_structure_type);
            unit.get_mut(id).set(
                DW_AT_name,
                AttributeValue::String(var.type_name.as_bytes().to_vec()),
            );
            if var.byte_size > 0 {
                unit.get_mut(id).set(DW_AT_byte_size, AttributeValue::Udata(var.byte_size as u64));
            }
            id
        }
    };

    type_map.insert(key, entry_id);
    entry_id
}

// ── DWARF emission ───────────────────────────────────────────────────────────

/// Emit DWARF debug sections into the object file.
///
/// Assumes the Rask .o is linked before the C runtime (see module-level docs).
pub fn emit_dwarf(
    object: &mut Object<'_>,
    functions: &[ResolvedFunctionDebug],
    sources: &rask_ast::SourceMap,
) -> Result<(), CodegenError> {
    // The first file names the compilation unit; every file gets a line
    // program entry, and each row says which one it is in.
    let Some((_, primary)) = sources.files().next() else {
        return Ok(());
    };
    let source_file = primary.name.as_str();
    if functions.is_empty() {
        return Ok(());
    }

    let symbol_map: Vec<SymbolId> = functions.iter().map(|f| f.symbol_id).collect();

    let encoding = Encoding {
        format: Format::Dwarf32,
        version: 4,
        address_size: 8,
    };

    let line_encoding = LineEncoding {
        minimum_instruction_length: 1,
        maximum_operations_per_instruction: 1,
        default_is_stmt: true,
        line_base: -5,
        line_range: 14,
    };

    let (comp_dir, primary_base) = split_path(source_file);

    // ── Line program (DI2) ──────────────────────────────────────────────
    let dir = LineString::String(comp_dir.as_bytes().to_vec());
    let file_name = LineString::String(primary_base.as_bytes().to_vec());
    let mut program = LineProgram::new(encoding, line_encoding, dir, file_name, None);

    // One entry per source file, by `file_id`. A file in the compilation
    // unit's own directory shares its directory entry; the rest get their own.
    let mut line_files: HashMap<u16, gimli::write::FileId> = HashMap::new();
    for (id, f) in sources.files() {
        let (dir, base) = split_path(&f.name);
        let dir_id = if dir == comp_dir {
            program.default_directory()
        } else {
            program.add_directory(LineString::String(dir.into_bytes()))
        };
        let fid = program.add_file(LineString::String(base.into_bytes()), dir_id, None);
        line_files.insert(id, fid);
    }

    for (idx, func) in functions.iter().enumerate() {
        // A span from a file the map doesn't hold (the stdlib's) has no
        // line to name, so no row. Reading its offset against one of ours
        // would invent one.
        let mut rows: Vec<(gimli::write::FileId, u32, u32, u32)> = Vec::new();
        let mut prev: Option<(u16, u32)> = None;
        for entry in &func.srclocs {
            let Some(f) = sources.get(entry.file_id) else { continue };
            let (line, col) = f.line_map.offset_to_line_col(&f.text, entry.source_offset as usize);
            if prev == Some((entry.file_id, line)) {
                continue;
            }
            prev = Some((entry.file_id, line));
            rows.push((line_files[&entry.file_id], line, col, entry.native_offset));
        }
        if rows.is_empty() {
            continue;
        }
        program.begin_sequence(Some(Address::Symbol { symbol: idx, addend: 0 }));
        for (file_id, line, col, native_offset) in rows {
            program.row().file = file_id;
            program.row().line = line as u64;
            program.row().column = col as u64;
            program.row().address_offset = native_offset as u64;
            program.generate_row();
        }
        program.end_sequence(
            func.srclocs.last().map_or(0, |e| e.native_offset as u64 + 1),
        );
    }

    // ── Compilation unit (DI1) ──────────────────────────────────────────
    let mut dwarf = DwarfUnit::new(encoding);
    dwarf.unit.line_program = program;

    let root_id = dwarf.unit.root();
    {
        let root = dwarf.unit.get_mut(root_id);
        // From Cargo, not a literal. A hand-written copy of the version drifts:
        // this said "rask 0.1.0" in a 0.3.0 compiler, so every debug binary
        // told a debugger it came out of something two minor versions old
        // (#1322).
        let producer = format!("rask {}", env!("CARGO_PKG_VERSION"));
        root.set(DW_AT_producer, AttributeValue::StringRef(dwarf.strings.add(producer.as_bytes())));
        root.set(DW_AT_language, AttributeValue::Language(DW_LANG_C99));
        root.set(DW_AT_name, AttributeValue::StringRef(dwarf.strings.add(source_file)));
        root.set(DW_AT_comp_dir, AttributeValue::StringRef(dwarf.strings.add(comp_dir.as_bytes())));
        root.set(DW_AT_stmt_list, AttributeValue::LineProgramRef);
    }

    // ── DI4: Type entries ───────────────────────────────────────────────
    let mut type_map: HashMap<(String, u32), UnitEntryId> = HashMap::new();

    for func in functions {
        for var in func.params.iter().chain(func.locals.iter()) {
            if var.byte_size > 0 {
                get_or_create_type(&mut dwarf.unit, root_id, &mut type_map, var);
            }
        }
    }

    // ── DI3: Subprogram + variable DIEs ─────────────────────────────────
    let mut subprogram_map: HashMap<String, UnitEntryId> = HashMap::new();

    for (idx, func) in functions.iter().enumerate() {
        let sp = dwarf.unit.add(root_id, DW_TAG_subprogram);
        subprogram_map.insert(func.name.clone(), sp);
        dwarf.unit.get_mut(sp).set(
            DW_AT_name,
            AttributeValue::StringRef(dwarf.strings.add(func.name.as_str())),
        );
        dwarf.unit.get_mut(sp).set(DW_AT_external, AttributeValue::Flag(true));
        dwarf.unit.get_mut(sp).set(
            DW_AT_low_pc,
            AttributeValue::Address(Address::Symbol { symbol: idx, addend: 0 }),
        );
        if func.code_size > 0 {
            dwarf.unit.get_mut(sp).set(
                DW_AT_high_pc,
                AttributeValue::Udata(func.code_size as u64),
            );
        }

        for param in &func.params {
            let p = dwarf.unit.add(sp, DW_TAG_formal_parameter);
            dwarf.unit.get_mut(p).set(
                DW_AT_name,
                AttributeValue::String(param.name.as_bytes().to_vec()),
            );
            if param.byte_size > 0 {
                if let Some(&type_id) = type_map.get(&(param.type_name.clone(), param.byte_size)) {
                    dwarf.unit.get_mut(p).set(DW_AT_type, AttributeValue::UnitRef(type_id));
                }
            }
        }

        for local in &func.locals {
            let v = dwarf.unit.add(sp, DW_TAG_variable);
            dwarf.unit.get_mut(v).set(
                DW_AT_name,
                AttributeValue::String(local.name.as_bytes().to_vec()),
            );
            if local.byte_size > 0 {
                if let Some(&type_id) = type_map.get(&(local.type_name.clone(), local.byte_size)) {
                    dwarf.unit.get_mut(v).set(DW_AT_type, AttributeValue::UnitRef(type_id));
                }
            }
        }
    }

    // ── DI5: Abstract instances + inlined subroutine DIEs ───────────────
    for func in functions {
        for ic in &func.inlined_callees {
            if !subprogram_map.contains_key(&ic.callee_name) {
                let abs = dwarf.unit.add(root_id, DW_TAG_subprogram);
                dwarf.unit.get_mut(abs).set(
                    DW_AT_name,
                    AttributeValue::StringRef(dwarf.strings.add(ic.callee_name.as_str())),
                );
                dwarf.unit.get_mut(abs).set(
                    DW_AT_inline,
                    AttributeValue::Inline(DW_INL_inlined),
                );
                subprogram_map.insert(ic.callee_name.clone(), abs);
            }
        }
    }

    for (idx, func) in functions.iter().enumerate() {
        if func.inlined_callees.is_empty() {
            continue;
        }
        let caller_sp = match subprogram_map.get(&func.name) {
            Some(&sp) => sp,
            None => continue,
        };

        // Each inlined call's DIE goes under the DIE of the call it was
        // inlined into, so a debugger can walk from the innermost frame out.
        let mut dies: Vec<Option<UnitEntryId>> = vec![None; func.inlined_callees.len()];
        for i in 0..func.inlined_callees.len() {
            inlined_die(&mut dwarf.unit, &func.inlined_callees, &mut dies, caller_sp, i);
        }
        for (ic, is) in func.inlined_callees.iter().zip(&dies) {
            let is = is.expect("every inlined call has a DIE");
            if let Some(&callee_sp) = subprogram_map.get(&ic.callee_name) {
                dwarf.unit.get_mut(is).set(
                    DW_AT_abstract_origin,
                    AttributeValue::UnitRef(callee_sp),
                );
            }
            let at = |off: u32| Address::Symbol { symbol: idx, addend: off as i64 };
            if let [(start, end)] = ic.ranges[..] {
                dwarf.unit.get_mut(is).set(DW_AT_low_pc, AttributeValue::Address(at(start)));
                dwarf.unit.get_mut(is).set(DW_AT_high_pc, AttributeValue::Udata((end - start) as u64));
            } else {
                let list = ic.ranges.iter()
                    .map(|&(start, end)| Range::StartLength { begin: at(start), length: (end - start) as u64 })
                    .collect();
                let id = dwarf.unit.ranges.add(RangeList(list));
                dwarf.unit.get_mut(is).set(DW_AT_ranges, AttributeValue::RangeListRef(id));
            }
            if let (Some(f), Some(&fid)) = (sources.get(ic.call_site_file), line_files.get(&ic.call_site_file)) {
                let call_line = f.line_map.line_of(ic.call_site_offset as usize);
                dwarf.unit.get_mut(is).set(DW_AT_call_file, AttributeValue::FileIndex(Some(fid)));
                dwarf.unit.get_mut(is).set(DW_AT_call_line, AttributeValue::Udata(call_line as u64));
            }
        }
    }

    // ── Write sections ──────────────────────────────────────────────────
    let mut sections = Sections::new(RelocWriter::new(symbol_map));
    dwarf.write(&mut sections)
        .map_err(|e| CodegenError::CraneliftError(format!("DWARF write: {}", e)))?;

    let mut section_data: Vec<(SectionId, Vec<u8>, Vec<PendingReloc>)> = Vec::new();
    sections.for_each_mut(|id, writer| {
        if !writer.inner.slice().is_empty() {
            section_data.push((id, writer.inner.slice().to_vec(), writer.relocs.clone()));
        }
        Ok(())
    }).map_err(|e: gimli::write::Error| {
        CodegenError::CraneliftError(format!("DWARF section: {}", e))
    })?;

    // Mach-O keeps debug info in a `__DWARF` segment under `__debug_*`; ELF
    // has no segment and spells them `.debug_*`. Named the ELF way in a
    // Mach-O object, ld64 doesn't see them as debug sections, treats them as
    // data, and applies DWARF's 8-byte absolute relocations at whatever
    // offset the encoder picked — "pointer not aligned in 'anon-185'+0x23",
    // and no macOS program linked at all (#1184).
    let macho = object.format() == object::BinaryFormat::MachO;
    let mut obj_sections: HashMap<SectionId, object::write::SectionId> = HashMap::new();
    for (id, bytes, _) in &section_data {
        let name = dwarf_section_name(*id, macho);
        if name.is_empty() {
            continue;
        }
        let segment = if macho { &b"__DWARF"[..] } else { &[][..] };
        let sec_id = object.add_section(
            segment.to_vec(),
            name.as_bytes().to_vec(),
            object::SectionKind::Debug,
        );
        object.append_section_data(sec_id, bytes, 1);
        obj_sections.insert(*id, sec_id);
    }

    for (id, _, relocs) in &section_data {
        if let Some(&sec_id) = obj_sections.get(id) {
            for reloc in relocs {
                let (kind, encoding, size) = match reloc.size {
                    8 => (object::RelocationKind::Absolute, object::RelocationEncoding::Generic, 64),
                    4 => (object::RelocationKind::Absolute, object::RelocationEncoding::Generic, 32),
                    _ => continue,
                };
                let _ = object.add_relocation(sec_id, Relocation {
                    offset: reloc.offset as u64,
                    symbol: reloc.symbol,
                    addend: reloc.addend,
                    flags: object::RelocationFlags::Generic { kind, encoding, size },
                });
            }
        }
    }

    Ok(())
}

/// A path's directory and file name, the way a line program wants them.
fn split_path(name: &str) -> (String, String) {
    let path = std::path::Path::new(name);
    // `Path::parent` of a bare "a.rk" is "", which a line program won't take
    // as a directory name; it means the working directory.
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_string_lossy().into_owned(),
        _ => ".".to_string(),
    };
    let base = path.file_name().unwrap_or(std::ffi::OsStr::new(name)).to_string_lossy().into_owned();
    (dir, base)
}

/// The section name for a DWARF piece, in the spelling the binary format uses.
///
/// Empty means "we don't emit this one".
fn dwarf_section_name(id: SectionId, macho: bool) -> &'static str {
    match (id, macho) {
        (SectionId::DebugInfo, false) => ".debug_info",
        (SectionId::DebugAbbrev, false) => ".debug_abbrev",
        (SectionId::DebugLine, false) => ".debug_line",
        (SectionId::DebugStr, false) => ".debug_str",
        (SectionId::DebugRanges, false) => ".debug_ranges",
        (SectionId::DebugStrOffsets, false) => ".debug_str_offsets",
        (SectionId::DebugLineStr, false) => ".debug_line_str",
        (SectionId::DebugInfo, true) => "__debug_info",
        (SectionId::DebugAbbrev, true) => "__debug_abbrev",
        (SectionId::DebugLine, true) => "__debug_line",
        (SectionId::DebugStr, true) => "__debug_str",
        (SectionId::DebugRanges, true) => "__debug_ranges",
        (SectionId::DebugStrOffsets, true) => "__debug_str_offs",
        (SectionId::DebugLineStr, true) => "__debug_line_str",
        _ => "",
    }
}
