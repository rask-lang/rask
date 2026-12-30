// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Cranelift module setup and code generation orchestration.

use cranelift::prelude::*;
use cranelift_codegen::ir::GlobalValue;
use cranelift_module::{DataDescription, Linkage, Module};
use cranelift_object::{ObjectBuilder, ObjectModule};
use std::collections::{HashMap, HashSet};

use rask_ast::SourceMap;
use rask_mir::{MirConst, MirFunction, MirOperand, MirStmtKind};
use rask_layout::{EnumLayout, StructLayout};
use rask_mono::{MonoProgram};
use crate::builder::FunctionBuilder;
use crate::types::mir_to_cranelift_type;
use rask_mir::c_call::extern_mir_type;
use crate::{CodegenError, CodegenResult};
use rask_ast::{OptLevel, Profile};

/// Runtime symbols codegen calls itself rather than through a MIR call: a
/// string comparison operator lowers to compare/eq, a string temporary codegen
/// builds is released with free, an `RcInc` shares a string with clone, and `ensure` and unwinding frames push and pop.
const CODEGEN_RUNTIME_CALLS: &[&str] = &[
    "rask_string_compare", "rask_string_eq", "rask_string_free", "rask_string_clone",
    "rask_ensure_push", "rask_ensure_pop", "rask_unwind_push", "rask_unwind_pop",
];

pub struct CodeGenerator {
    pub(crate) module: ObjectModule,
    pub(crate) ctx: codegen::Context,
    /// Runtime and stdlib entries, by the name lowering calls them by
    /// (`Callee::Native`) or codegen asks for itself.
    pub(crate) func_ids: HashMap<String, cranelift_module::FuncId>,
    /// The program's own functions, by declaration id (`Callee::Func`).
    pub(crate) fn_ids: HashMap<rask_mir::FuncId, cranelift_module::FuncId>,
    /// `extern "C"` declarations, by declared name (`Callee::Extern`).
    pub(crate) extern_ids: HashMap<String, cranelift_module::FuncId>,
    /// C-convention thunks of program functions C calls with a struct by
    /// value. A `FuncAddr` of one hands C the thunk.
    pub(crate) c_entry_ids: HashMap<rask_mir::FuncId, cranelift_module::FuncId>,
    /// Struct layouts from monomorphization
    pub(crate) struct_layouts: Vec<StructLayout>,
    /// The checker's name for each type id, from monomorphization.
    type_names: HashMap<rask_types::TypeId, String>,
    /// What frees each declared handle, by its id; from mono.
    handle_releases: rask_mono::drop_names::HandleReleases,
    /// Enum layouts from monomorphization
    enum_layouts: Vec<EnumLayout>,
    /// String literal data (content → DataId in the object module)
    string_data: HashMap<String, cranelift_module::DataId>,
    /// Element string-offset lists, one data object per distinct list.
    ///
    /// A container's `free` is handed the map of where the strings sit inside
    /// one of its elements. The lists are tiny and repeat heavily — `[0]` for
    /// every `Vec<string>` in the program — so they're keyed by content.
    element_offset_data: HashMap<Vec<i32>, cranelift_module::DataId>,
    /// The same literals again, laid out as a `RaskStr` heap header:
    /// `[refcount: u32 = sentinel][capacity: u32][bytes][NUL]`.
    ///
    /// A literal used to be materialized by calling `rask_string_from` at every
    /// use, which allocates and sets the refcount to 1 — so every use of a
    /// literal longer than fifteen bytes was a fresh allocation that nothing
    /// ever freed, because `RE3` exempts literals from RC ops on the grounds
    /// that they carry a sentinel refcount. They didn't. Now they do, and the
    /// call goes away with the allocation.
    string_header_data: HashMap<Vec<u8>, cranelift_module::DataId>,
    /// Comptime global data (const name → DataId in the object module)
    pub comptime_data: HashMap<String, cranelift_module::DataId>,
    /// The runtime's `rask_preempt_requested`, which every function entry and
    /// loop back-edge checks (conc.runtime/P3).
    preempt_flag_data: Option<cranelift_module::DataId>,
    /// The runtime's thread-local `rask_stack_limit`, which every function
    /// entry compares its stack pointer against (ctrl.panics/S5). None on a
    /// target whose runtime has no stack bounds.
    stack_limit_data: Option<cranelift_module::DataId>,
    /// Whether the target can reach a thread-local, so functions check the
    /// stack limit. Set from the target when the generator is made.
    stack_checks: bool,
    /// MIR names of stdlib functions that can panic at runtime
    panicking_fns: HashSet<String>,
    /// What call sites need of each program function's declaration.
    program_fns: HashMap<rask_mir::FuncId, crate::builder::ProgramFn>,
    /// How each C function's arguments cross the C ABI, for the ones with a
    /// struct parameter. A call site can't read this off the declared signature
    /// — a struct in registers looks like any other `i64` there — so the plan
    /// is kept beside it (#948).
    c_abi_plans: HashMap<String, rask_mir::c_call::CallPlan>,
    /// Rask functions C calls with a struct by value, waiting for their
    /// C-convention thunks (`c_entry`).
    pub(crate) c_entries: Vec<crate::c_entry::CEntry>,
    /// Debug or Release — controls inlining of pool checks
    profile: Profile,
    /// VTable data sections for interface objects (vtable_name → DataId)
    vtable_data: HashMap<String, cranelift_module::DataId>,
    /// Vtable entries that load a by-value `self` out of the box.
    load_self_thunks: HashMap<rask_mir::FuncId, cranelift_module::FuncId>,
    /// Collected debug info per function (debug builds only)
    debug_srclocs: Vec<crate::debug_info::FunctionDebugInfo>,
    /// Every source file of the program, by `Span::file_id`: panic
    /// locations, error origins and DWARF read from it.
    sources: SourceMap,
    /// DI5: inline region metadata from the inlining pass, by caller.
    inline_regions: HashMap<rask_mir::FuncId, Vec<rask_mir::InlineRegion>>,
    inline_sites: rask_mir::InlineSites,
    /// Each layout's field types as MIR types, from lowering.
    field_types: rask_mir::FieldTypes,
    /// Set when the program runs in the interpreter: each body is kept as IR
    /// here instead of being compiled (`new_for_interp`).
    capture: Option<Capture>,
}

#[derive(Default)]
struct Capture {
    functions: HashMap<cranelift_module::FuncId, codegen::ir::Function>,
    places: HashMap<cranelift_module::FuncId, Vec<rask_ast::Span>>,
    inlined: HashMap<cranelift_module::FuncId, Vec<rask_mir::InlineRegion>>,
    data: HashMap<cranelift_module::DataId, DataDescription>,
}

impl CodeGenerator {
    pub fn new(profile: Profile) -> CodegenResult<Self> {
        let isa_builder = cranelift_native::builder()
            .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
        let mut flag_builder = settings::builder();
        let _ = flag_builder.set("opt_level", cranelift_opt_level(profile.opt));
        // Without this Cranelift refuses an `i128` in any signature, including
        // the runtime imports 128-bit arithmetic calls into. The extension is
        // LLVM's own convention — a register pair on SysV — which is what a C
        // compiler already does with `__int128`, so the two agree (#762).
        let _ = flag_builder.set("enable_llvm_abi_extensions", "true");
        // A frame over a page touches each page from the top down before it's
        // used. A stack overflow is caught by the entry check against the
        // stack limit (ctrl.panics/S5) before any frame gets near the guard;
        // the probes make anything that slips past that fault in the guard
        // rather than step over it into whatever is mapped below (#2066).
        let _ = flag_builder.set("enable_probestack", "true");
        let _ = flag_builder.set("probestack_strategy", "inline");
        // Darwin has no non-PIE option. Without this Cranelift reaches a string
        // constant by writing its absolute address into the instruction stream,
        // which is a relocation in __text — and ld64 refuses those outright
        // ("Illegal text-relocations"), so nothing links. Linux gets away with
        // it because link.rs passes -no-pie there.
        if cfg!(target_os = "macos") {
            let _ = flag_builder.set("is_pic", "true");
        }
        // How a thread-local is reached: the stack limit every function
        // checks is one (ctrl.panics/S5).
        let stack_checks = match stack_check_tls_model(
            cfg!(target_os = "linux"),
            cfg!(target_os = "macos"),
            cfg!(any(target_arch = "x86_64", target_arch = "aarch64")),
        ) {
            Some(model) => flag_builder.set("tls_model", model).is_ok(),
            None => false,
        };
        let isa = isa_builder.finish(settings::Flags::new(flag_builder))
            .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;

        let builder = ObjectBuilder::new(
            isa,
            "rask_module",
            cranelift_module::default_libcall_names(),
        ).map_err(|e| CodegenError::CraneliftError(e.to_string()))?;

        let module = ObjectModule::new(builder);

        Ok(CodeGenerator {
            module,
            ctx: codegen::Context::new(),
            func_ids: HashMap::new(),
            fn_ids: HashMap::new(),
            extern_ids: HashMap::new(),
            c_entry_ids: HashMap::new(),
            c_abi_plans: HashMap::new(),
            c_entries: Vec::new(),
            struct_layouts: Vec::new(),
            enum_layouts: Vec::new(),
            type_names: HashMap::new(),
            handle_releases: Default::default(),
            string_data: HashMap::new(),
            string_header_data: HashMap::new(),
            element_offset_data: HashMap::new(),
            comptime_data: HashMap::new(),
            preempt_flag_data: None,
            stack_limit_data: None,
            stack_checks,
            panicking_fns: crate::dispatch::panicking_functions(),
            program_fns: HashMap::new(),
            profile,
            vtable_data: HashMap::new(),
            load_self_thunks: HashMap::new(),
            debug_srclocs: Vec::new(),
            sources: SourceMap::default(),
            inline_regions: HashMap::new(),
            inline_sites: HashMap::new(),
            field_types: rask_mir::FieldTypes::default(),
            capture: None,
        })
    }

    /// Create a code generator targeting a specific platform (XT2).
    ///
    /// `name` is a Rask target name or a full triple; `crate::targets` turns
    /// one into the other. Going straight to `Triple::from_str` is what made
    /// `aarch64-macos` an ELF object — the parse is lenient and defaults every
    /// field the name doesn't spell (#1185).
    pub fn new_with_target(name: &str, profile: Profile) -> CodegenResult<Self> {
        use std::str::FromStr;
        if let Some(why) = crate::targets::no_backend(name) {
            return Err(CodegenError::UnknownTarget(why));
        }
        let triple = crate::targets::codegen_triple(name).map_err(CodegenError::UnknownTarget)?;
        let target = target_lexicon::Triple::from_str(triple)
            .map_err(|e| CodegenError::CraneliftError(format!("invalid target '{}': {}", triple, e)))?;

        let mut flag_builder = settings::builder();
        let _ = flag_builder.set("opt_level", cranelift_opt_level(profile.opt));
        // See `new` — 128-bit values in signatures need this (#762).
        let _ = flag_builder.set("enable_llvm_abi_extensions", "true");
        // See `new`: stack probes, so nothing steps over the guard (#2066).
        let _ = flag_builder.set("enable_probestack", "true");
        let _ = flag_builder.set("probestack_strategy", "inline");
        // Position-independent code. Linux wants it; Darwin *requires* it —
        // see `new` above: a non-PIC build puts an absolute address in __text
        // and ld64 rejects the object.
        if matches!(
            target.operating_system,
            target_lexicon::OperatingSystem::Linux
                | target_lexicon::OperatingSystem::Darwin
                | target_lexicon::OperatingSystem::MacOSX { .. }
        ) {
            let _ = flag_builder.set("is_pic", "true");
        }
        // See `new`: the stack limit is a thread-local.
        let darwin = matches!(
            target.operating_system,
            target_lexicon::OperatingSystem::Darwin | target_lexicon::OperatingSystem::MacOSX { .. }
        );
        let stack_checks = match stack_check_tls_model(
            matches!(target.operating_system, target_lexicon::OperatingSystem::Linux),
            darwin,
            matches!(
                target.architecture,
                target_lexicon::Architecture::X86_64 | target_lexicon::Architecture::Aarch64(_)
            ),
        ) {
            Some(model) => flag_builder.set("tls_model", model).is_ok(),
            None => false,
        };
        let flags = settings::Flags::new(flag_builder);

        let isa = isa::lookup(target)
            .map_err(|e| CodegenError::CraneliftError(format!("unsupported target '{}': {}", triple, e)))?
            .finish(flags)
            .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;

        let builder = ObjectBuilder::new(
            isa,
            "rask_module",
            cranelift_module::default_libcall_names(),
        ).map_err(|e| CodegenError::CraneliftError(e.to_string()))?;

        let module = ObjectModule::new(builder);

        Ok(CodeGenerator {
            module,
            ctx: codegen::Context::new(),
            func_ids: HashMap::new(),
            fn_ids: HashMap::new(),
            extern_ids: HashMap::new(),
            c_entry_ids: HashMap::new(),
            c_abi_plans: HashMap::new(),
            c_entries: Vec::new(),
            struct_layouts: Vec::new(),
            enum_layouts: Vec::new(),
            type_names: HashMap::new(),
            handle_releases: Default::default(),
            string_data: HashMap::new(),
            string_header_data: HashMap::new(),
            element_offset_data: HashMap::new(),
            comptime_data: HashMap::new(),
            preempt_flag_data: None,
            stack_limit_data: None,
            stack_checks,
            panicking_fns: crate::dispatch::panicking_functions(),
            program_fns: HashMap::new(),
            profile,
            vtable_data: HashMap::new(),
            load_self_thunks: HashMap::new(),
            debug_srclocs: Vec::new(),
            sources: SourceMap::default(),
            inline_regions: HashMap::new(),
            inline_sites: HashMap::new(),
            field_types: rask_mir::FieldTypes::default(),
            capture: None,
        })
    }

    /// Hand over the program's source files. Call before gen_function():
    /// panic locations and error origins name the file a statement came from.
    pub fn set_sources(&mut self, sources: SourceMap) -> CodegenResult<()> {
        for (_, file) in sources.files() {
            self.register_string(&file.name)?;
        }
        self.sources = sources;
        Ok(())
    }

    /// `rask_origin_files`: each file's name at its `file_id`, null in the
    /// gaps, and `rask_origin_file_count` entries long. A `T or E` records
    /// the file it was raised in as `file_id + 1`; the runtime names it from
    /// here. Always defined, empty when there are no sources, so the runtime
    /// links against it unconditionally, as it does `rask_const_free`.
    fn define_origin_files(&mut self) -> CodegenResult<()> {
        let files: Vec<(u16, String)> = self
            .sources
            .files()
            .map(|(id, f)| (id, f.name.clone()))
            .collect();
        let count = files.iter().map(|(id, _)| *id as usize + 1).max().unwrap_or(0);

        let table_id = self.module
            .declare_data("rask_origin_files", Linkage::Export, false, false)
            .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
        let mut desc = DataDescription::new();
        // One word even when empty: a zero-sized symbol is not one every
        // object format can say.
        desc.define(vec![0u8; count.max(1) * 8].into_boxed_slice());
        desc.set_align(8);
        for (id, name) in &files {
            let data_id = self.string_data[name.as_str()];
            let gv = self.module.declare_data_in_data(data_id, &mut desc);
            desc.write_data_addr(*id as u32 * 8, gv, 0);
        }
        self.define_data_body(table_id, &desc)
            .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;

        let count_id = self.module
            .declare_data("rask_origin_file_count", Linkage::Export, false, false)
            .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
        let mut desc = DataDescription::new();
        desc.define((count as u64).to_le_bytes().to_vec().into_boxed_slice());
        desc.set_align(8);
        self.define_data_body(count_id, &desc)
            .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
        Ok(())
    }

    /// Set DI5 inline region metadata from the inlining pass.
    /// Call before gen_function() in debug builds.
    pub fn set_inline_regions(&mut self, regions: HashMap<rask_mir::FuncId, Vec<rask_mir::InlineRegion>>) {
        self.inline_regions = regions;
    }

    /// The calls each inlined block was copied for, so a panic in inlined
    /// stdlib code names the user's call.
    pub fn set_inline_sites(&mut self, sites: rask_mir::InlineSites) {
        self.inline_sites = sites;
    }

    /// Each layout's field types as MIR types (`MirContext::field_types`), for
    /// the walks over what a struct or a variant owns. Call before
    /// gen_function().
    ///
    /// The table also says what machine the program was laid out for. The
    /// backend only emits code for its own pointer width, so a program laid
    /// out for another is refused here rather than miscompiled.
    pub fn set_field_types(&mut self, field_types: rask_mir::FieldTypes) -> CodegenResult<()> {
        let backend = u32::from(self.module.isa().pointer_bits());
        if field_types.target.pointer_bits() != backend {
            return Err(CodegenError::UnsupportedFeature(format!(
                "the program is laid out for {}-bit pointers, and this backend emits {}-bit code",
                field_types.target.pointer_bits(),
                backend,
            )));
        }
        self.field_types = field_types;
        Ok(())
    }

    /// The machine the code is for: the one lowering laid the types out for.
    pub(crate) fn target(&self) -> rask_ast::Target {
        self.field_types.target
    }

    /// Declare runtime functions as external imports.
    /// These are provided by the C runtime (compiler/runtime/runtime.c).
    pub fn declare_runtime_functions(&mut self) -> CodegenResult<()> {
        // rask_print_i64(val: i64) -> void
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_print_i64", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_print_i64".to_string(), id);
        }

        // rask_print_bool(val: i8) -> void
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I8));
            let id = self.module
                .declare_function("rask_print_bool", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_print_bool".to_string(), id);
        }

        // rask_print_newline() -> void
        {
            let sig = self.module.make_signature();
            let id = self.module
                .declare_function("rask_print_newline", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_print_newline".to_string(), id);
        }

        // Stream locks bracketing one print/println call, so its writes land
        // together instead of splicing into another thread's line; and the FFI
        // panic boundary bracketing an `extern "C"` export's body.
        for name in ["rask_print_lock", "rask_print_unlock",
                     "rask_eprint_lock", "rask_eprint_unlock",
                     "rask_ffi_boundary_enter", "rask_ffi_boundary_exit"] {
            let sig = self.module.make_signature();
            let id = self.module
                .declare_function(name, Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert(name.to_string(), id);
        }

        // rask_print_string(ptr: i64) -> void
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_print_string", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_print_string".to_string(), id);
        }

        // rask_print_f64(val: f64) -> void
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::F64));
            let id = self.module
                .declare_function("rask_print_f64", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_print_f64".to_string(), id);
        }

        // rask_print_f32(val: f32) -> void
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::F32));
            let id = self.module
                .declare_function("rask_print_f32", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_print_f32".to_string(), id);
        }

        // rask_print_char(codepoint: i32) -> void
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I32));
            let id = self.module
                .declare_function("rask_print_char", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_print_char".to_string(), id);
        }

        // rask_print_u64(val: i64) -> void
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_print_u64", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_print_u64".to_string(), id);
        }

        // The stderr half of the print family — same signatures, one per type,
        // so `eprint`/`eprintln` lower exactly like `print`/`println` with the
        // other set of symbols.
        for (name, param) in [
            ("rask_eprint_i64", Some(types::I64)),
            ("rask_eprint_bool", Some(types::I8)),
            ("rask_eprint_string", Some(types::I64)),
            ("rask_eprint_f64", Some(types::F64)),
            ("rask_eprint_f32", Some(types::F32)),
            ("rask_eprint_char", Some(types::I32)),
            ("rask_eprint_u64", Some(types::I64)),
            ("rask_eprint_i128", Some(types::I128)),
            ("rask_eprint_u128", Some(types::I128)),
            ("rask_eprint_newline", None),
        ] {
            let mut sig = self.module.make_signature();
            if let Some(p) = param {
                sig.params.push(AbiParam::new(p));
            }
            let id = self.module
                .declare_function(name, Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert(name.to_string(), id);
        }

        // rask_exit(code: i64) -> void
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_exit", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_exit".to_string(), id);
        }

        // panic_unwrap(was_error: i32) -> void (diverges, but declared as void return)
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I32)); // was_error
            let id = self.module
                .declare_function("rask_panic_unwrap", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("panic_unwrap".to_string(), id);
        }

        // assert_fail() -> void (diverges)
        {
            let sig = self.module.make_signature();
            let id = self.module
                .declare_function("rask_assert_fail", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("assert_fail".to_string(), id);
        }

        // panic_unwrap_at(file: ptr, line: i32, col: i32, was_error: i32) -> void
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // file ptr
            sig.params.push(AbiParam::new(types::I32)); // line
            sig.params.push(AbiParam::new(types::I32)); // col
            sig.params.push(AbiParam::new(types::I32)); // was_error
            let id = self.module
                .declare_function("rask_panic_unwrap_at", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("panic_unwrap_at".to_string(), id);
        }

        // panic_str(msg: RaskStr ptr) -> void (diverges), and the located
        // variant. `panic` takes a C string, so a message the program builds at
        // run time — a `try` in a test block reporting the error's own
        // `message()` — needs its own way in (std.testing/T20).
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // RaskStr ptr
            let id = self.module
                .declare_function("rask_panic_str", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("panic_str".to_string(), id);
        }
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // file ptr
            sig.params.push(AbiParam::new(types::I32)); // line
            sig.params.push(AbiParam::new(types::I32)); // col
            sig.params.push(AbiParam::new(types::I64)); // RaskStr ptr
            let id = self.module
                .declare_function("rask_panic_str_at", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("panic_str_at".to_string(), id);
        }

        // panic_forced_error(msg: RaskStr ptr) -> void (diverges), and the
        // located variant. `r!` on the error branch, with the error's own
        // `message()` already rendered (#1009).
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // RaskStr ptr
            let id = self.module
                .declare_function("rask_panic_forced_error", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("panic_forced_error".to_string(), id);
        }
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // file ptr
            sig.params.push(AbiParam::new(types::I32)); // line
            sig.params.push(AbiParam::new(types::I32)); // col
            sig.params.push(AbiParam::new(types::I64)); // RaskStr ptr
            let id = self.module
                .declare_function("rask_panic_forced_error_at", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("panic_forced_error_at".to_string(), id);
        }

        // assert_fail_at(file: ptr, line: i32, col: i32) -> void (diverges)
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // file ptr
            sig.params.push(AbiParam::new(types::I32)); // line
            sig.params.push(AbiParam::new(types::I32)); // col
            let id = self.module
                .declare_function("rask_assert_fail_at", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("assert_fail_at".to_string(), id);
        }

        // assert_fail_msg_at(msg: ptr, file: ptr, line: i32, col: i32) -> void
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // msg ptr
            sig.params.push(AbiParam::new(types::I64)); // file ptr
            sig.params.push(AbiParam::new(types::I32)); // line
            sig.params.push(AbiParam::new(types::I32)); // col
            let id = self.module
                .declare_function("rask_assert_fail_msg_at", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("assert_fail_msg_at".to_string(), id);
        }

        // assert_fail_cmp_i64(left: i64, right: i64, op: ptr, file: ptr, line: i32, col: i32)
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // left
            sig.params.push(AbiParam::new(types::I64)); // right
            sig.params.push(AbiParam::new(types::I64)); // op str ptr
            sig.params.push(AbiParam::new(types::I64)); // file ptr
            sig.params.push(AbiParam::new(types::I32)); // line
            sig.params.push(AbiParam::new(types::I32)); // col
            let id = self.module
                .declare_function("rask_assert_fail_cmp_i64", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("assert_fail_cmp_i64".to_string(), id);
        }

        // assert_fail_cmp_i128 / _u128 — same shape, 128-bit operands. The i64
        // helper can't stand in: narrowing to report the values would print
        // exactly the wrong ones, since a 128-bit assertion is about values
        // that don't fit 64 bits (#762).
        for (mir_name, c_name) in [
            ("assert_fail_cmp_i128", "rask_assert_fail_cmp_i128"),
            ("assert_fail_cmp_u128", "rask_assert_fail_cmp_u128"),
        ] {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I128)); // left
            sig.params.push(AbiParam::new(types::I128)); // right
            sig.params.push(AbiParam::new(types::I64));  // op str ptr
            sig.params.push(AbiParam::new(types::I64));  // file ptr
            sig.params.push(AbiParam::new(types::I32));  // line
            sig.params.push(AbiParam::new(types::I32));  // col
            let id = self.module
                .declare_function(c_name, Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert(mir_name.to_string(), id);
        }

        // assert_fail_cmp_char / _bool — both take their operands as i64 and
        // render them as what the reader wrote, not as the number underneath.
        for (internal, symbol) in [
            ("assert_fail_cmp_char", "rask_assert_fail_cmp_char"),
            ("assert_fail_cmp_bool", "rask_assert_fail_cmp_bool"),
        ] {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // left
            sig.params.push(AbiParam::new(types::I64)); // right
            sig.params.push(AbiParam::new(types::I64)); // op str ptr
            sig.params.push(AbiParam::new(types::I64)); // file ptr
            sig.params.push(AbiParam::new(types::I32)); // line
            sig.params.push(AbiParam::new(types::I32)); // col
            let id = self.module
                .declare_function(symbol, Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert(internal.to_string(), id);
        }

        // assert_fail_cmp_bool — same shape; the helper spells the two words.
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // left
            sig.params.push(AbiParam::new(types::I64)); // right
            sig.params.push(AbiParam::new(types::I64)); // op str ptr
            sig.params.push(AbiParam::new(types::I64)); // file ptr
            sig.params.push(AbiParam::new(types::I32)); // line
            sig.params.push(AbiParam::new(types::I32)); // col
            let id = self.module
                .declare_function("rask_assert_fail_cmp_bool", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("assert_fail_cmp_bool".to_string(), id);
        }

        // main_error_exit(msg: *RaskStr | null) — prints and exits 1 (EX4)
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // message str ptr (may be null)
            let id = self.module
                .declare_function("rask_main_error_exit", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("main_error_exit".to_string(), id);
        }

        // assert_fail_cmp_str / _debug (left: ptr, right: ptr, op: ptr, file: ptr, line: i32, col: i32)
        // `_debug` takes operands lowering has already rendered to text.
        for (internal, symbol) in [
            ("assert_fail_cmp_str", "rask_assert_fail_cmp_str"),
            ("assert_fail_cmp_debug", "rask_assert_fail_cmp_debug"),
        ] {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // left str ptr
            sig.params.push(AbiParam::new(types::I64)); // right str ptr
            sig.params.push(AbiParam::new(types::I64)); // op str ptr
            sig.params.push(AbiParam::new(types::I64)); // file ptr
            sig.params.push(AbiParam::new(types::I32)); // line
            sig.params.push(AbiParam::new(types::I32)); // col
            let id = self.module
                .declare_function(symbol, Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert(internal.to_string(), id);
        }

        // assert_fail_cmp_f64/_f32(left, right, op: ptr, file: ptr, line: i32, col: i32)
        // Two widths, not one: the shortest round-tripping decimal depends on
        // the width it's checked against, so an f32 widened to double reports
        // its exact binary expansion instead of what `println` shows.
        for (internal, symbol, value_ty) in [
            ("assert_fail_cmp_f64", "rask_assert_fail_cmp_f64", types::F64),
            ("assert_fail_cmp_f32", "rask_assert_fail_cmp_f32", types::F32),
        ] {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(value_ty)); // left
            sig.params.push(AbiParam::new(value_ty)); // right
            sig.params.push(AbiParam::new(types::I64)); // op str ptr
            sig.params.push(AbiParam::new(types::I64)); // file ptr
            sig.params.push(AbiParam::new(types::I32)); // line
            sig.params.push(AbiParam::new(types::I32)); // col
            let id = self.module
                .declare_function(symbol, Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert(internal.to_string(), id);
        }

        // check_fail_cmp_* — one per operand kind, mirroring the assert_ set
        // above. `check` records and carries on where `assert` unwinds, but the
        // call shape and the message are identical, so the signatures are too.
        // Without these, native `check` fell back to the operand-less
        // `check_fail` and reported the bare words "check failed" while the
        // interpreter reported the expression and both values.
        for (internal, symbol, value_ty) in [
            ("check_fail_cmp_i64",  "rask_check_fail_cmp_i64",  types::I64),
            ("check_fail_cmp_char", "rask_check_fail_cmp_char", types::I64),
            ("check_fail_cmp_bool", "rask_check_fail_cmp_bool", types::I64),
            ("check_fail_cmp_str",  "rask_check_fail_cmp_str",  types::I64),
            ("check_fail_cmp_debug", "rask_check_fail_cmp_debug", types::I64),
            ("check_fail_cmp_i128", "rask_check_fail_cmp_i128", types::I128),
            ("check_fail_cmp_u128", "rask_check_fail_cmp_u128", types::I128),
            ("check_fail_cmp_f64",  "rask_check_fail_cmp_f64",  types::F64),
            ("check_fail_cmp_f32",  "rask_check_fail_cmp_f32",  types::F32),
        ] {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(value_ty));   // left
            sig.params.push(AbiParam::new(value_ty));   // right
            sig.params.push(AbiParam::new(types::I64)); // op str ptr
            sig.params.push(AbiParam::new(types::I64)); // file ptr
            sig.params.push(AbiParam::new(types::I32)); // line
            sig.params.push(AbiParam::new(types::I32)); // col
            let id = self.module
                .declare_function(symbol, Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert(internal.to_string(), id);
        }

        // mem.unsafe/PT7: the bounds half of `ptr_check`, for a pointer whose
        // block lives in a `Vec` or a `string`.
        for (internal, symbol, params) in [
            ("ptr_in_vec", "rask_ptr_in_vec", 3),
            ("ptr_in_str", "rask_ptr_in_str", 4),
        ] {
            let mut sig = self.module.make_signature();
            for _ in 0..params {
                sig.params.push(AbiParam::new(types::I64));
            }
            sig.returns.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function(symbol, Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert(internal.to_string(), id);
        }

        // rask_panic_at(file: ptr, line: i32, col: i32, msg: ptr) -> noreturn
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // file ptr
            sig.params.push(AbiParam::new(types::I32)); // line
            sig.params.push(AbiParam::new(types::I32)); // col
            sig.params.push(AbiParam::new(types::I64)); // msg ptr
            let id = self.module
                .declare_function("rask_panic_at", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("panic_at".to_string(), id);
        }

        // The checked-arithmetic panics that name their operands (ctrl.panic/F3).
        // `tail` is the static "<type> range [min, max]" half codegen already
        // registered as a string global; the operands come from the live values
        // at the check.
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // file ptr
            sig.params.push(AbiParam::new(types::I32)); // line
            sig.params.push(AbiParam::new(types::I32)); // col
            sig.params.push(AbiParam::new(types::I64)); // op symbol ptr
            sig.params.push(AbiParam::new(types::I64)); // tail ptr
            sig.params.push(AbiParam::new(types::I64)); // lhs
            sig.params.push(AbiParam::new(types::I64)); // rhs
            sig.params.push(AbiParam::new(types::I32)); // is_unsigned
            let id = self.module
                .declare_function("rask_panic_overflow_binary", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("panic_overflow_binary".to_string(), id);
        }
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // file ptr
            sig.params.push(AbiParam::new(types::I32)); // line
            sig.params.push(AbiParam::new(types::I32)); // col
            sig.params.push(AbiParam::new(types::I64)); // tail ptr
            sig.params.push(AbiParam::new(types::I64)); // operand
            let id = self.module
                .declare_function("rask_panic_overflow_neg", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("panic_overflow_neg".to_string(), id);
        }
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // file ptr
            sig.params.push(AbiParam::new(types::I32)); // line
            sig.params.push(AbiParam::new(types::I32)); // col
            sig.params.push(AbiParam::new(types::I64)); // tail ptr
            sig.params.push(AbiParam::new(types::I64)); // amount
            let id = self.module
                .declare_function("rask_panic_shift_amount", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("panic_shift_amount".to_string(), id);
        }
        // The 128-bit forms: same messages, operands passed at their own width.
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));  // file ptr
            sig.params.push(AbiParam::new(types::I32));  // line
            sig.params.push(AbiParam::new(types::I32));  // col
            sig.params.push(AbiParam::new(types::I64));  // op symbol ptr
            sig.params.push(AbiParam::new(types::I64));  // tail ptr
            sig.params.push(AbiParam::new(types::I128)); // lhs
            sig.params.push(AbiParam::new(types::I128)); // rhs
            sig.params.push(AbiParam::new(types::I32));  // is_unsigned
            let id = self.module
                .declare_function("rask_panic_overflow_binary_i128", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("panic_overflow_binary_i128".to_string(), id);
        }
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));  // file ptr
            sig.params.push(AbiParam::new(types::I32));  // line
            sig.params.push(AbiParam::new(types::I32));  // col
            sig.params.push(AbiParam::new(types::I64));  // tail ptr
            sig.params.push(AbiParam::new(types::I128)); // operand
            let id = self.module
                .declare_function("rask_panic_overflow_neg_i128", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("panic_overflow_neg_i128".to_string(), id);
        }

        // rask_string_message(s: *RaskStr) -> *const char
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_string_message", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("string_message".to_string(), id);
        }

        // set_panic_location(file: ptr, line: i32, col: i32) -> void
        // Codegen calls this before any runtime function that can panic.
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // file ptr
            sig.params.push(AbiParam::new(types::I32)); // line
            sig.params.push(AbiParam::new(types::I32)); // col
            let id = self.module
                .declare_function("rask_set_panic_location", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("set_panic_location".to_string(), id);
        }

        // The user's call into a stdlib body, saved to and restored from a
        // slot in the caller's frame (#2880).
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // save slot
            sig.params.push(AbiParam::new(types::I64)); // file ptr
            sig.params.push(AbiParam::new(types::I32)); // line
            sig.params.push(AbiParam::new(types::I32)); // col
            let id = self.module
                .declare_function("rask_call_site_enter", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_call_site_enter".to_string(), id);
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // save slot
            let id = self.module
                .declare_function("rask_call_site_leave", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_call_site_leave".to_string(), id);
        }

        // ─── I/O functions ──────────────────────────────────────

        // rask_io_write(fd: i64, buf: i64, len: i64) -> i64
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_io_write", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_io_write".to_string(), id);
        }

        // rask_io_read(fd: i64, buf: i64, len: i64) -> i64
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_io_read", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_io_read".to_string(), id);
        }

        // rask_io_open(path: i64, flags: i64, mode: i64) -> i64
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_io_open", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_io_open".to_string(), id);
        }

        // rask_io_close(fd: i64) -> i64
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_io_close", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_io_close".to_string(), id);
        }

        // ─── Allocator (used by closure heap allocation) ─────────

        // rask_alloc(size: i64) -> i64 (pointer)
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_alloc", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_alloc".to_string(), id);
        }

        // rask_free(ptr: i64) -> void
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_free", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_free".to_string(), id);
        }

        // rask_closure_alloc(block_size: i64, entries: i64, count: i64,
        // flags: i64, env_align: i64, clone: i64) -> i64 (pointer past the
        // header words)
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_closure_alloc", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_closure_alloc".to_string(), id);
        }

        // Preemption safe points (conc.runtime/P3): the flag every function
        // entry and loop back-edge reads, and what they call when it's up.
        {
            let sig = self.module.make_signature();
            let id = self.module
                .declare_function("rask_preempt_point", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_preempt_point".to_string(), id);
            let flag = self.module
                .declare_data("rask_preempt_requested", Linkage::Import, true, false)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.preempt_flag_data = Some(flag);
        }

        // Stack overflow (ctrl.panics/S5): the limit every function entry
        // reads, and what it calls when the stack pointer is below it.
        if self.stack_checks {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I32));
            sig.params.push(AbiParam::new(types::I32));
            let id = self.module
                .declare_function("rask_stack_overflow_at", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_stack_overflow_at".to_string(), id);
            let limit = self.module
                .declare_data("rask_stack_limit", Linkage::Import, true, true)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.stack_limit_data = Some(limit);
        }

        // rask_closure_free(ptr: i64) -> void
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_closure_free", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_closure_free".to_string(), id);
        }

        // rask_closure_register_links(ptr: i64) -> void
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_closure_register_links", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_closure_register_links".to_string(), id);
        }

        // rask_closure_clone(ptr: i64) -> i64
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_closure_clone", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_closure_clone".to_string(), id);
        }

        // rask_closure_copy(ptr: i64) -> i64: the compiler's own copy, which
        // runs no clone the program wrote.
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_closure_copy", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_closure_copy".to_string(), id);
        }

        // rask_box_alloc(vtable: i64) -> ptr — an interface object's block,
        // sized and aligned from the vtable, with a reference count in the
        // word before the value it returns.
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            sig.returns.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_box_alloc", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_box_alloc".to_string(), id);
        }

        // rask_box_retain(value: i64) -> void
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_box_retain", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_box_retain".to_string(), id);
        }

        // rask_box_release(value: i64, vtable: i64, owns: i64) -> void —
        // `owns` is 0 for a borrowed box, whose contents are the frame's (#1144).
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_box_release", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_box_release".to_string(), id);
        }

        // rask_owned_release(slot: i64, entry: i32) -> void — one entry of the
        // element map, applied to a slot. The release walk uses it for an interface
        // object in a field, where the box was moved in and the value's
        // contents go with it: that logic already lives in the runtime and
        // needs the vtable's owned-entry list, which codegen would have to fetch by
        // hand otherwise.
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I32));
            let id = self.module
                .declare_function("rask_owned_release", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_owned_release".to_string(), id);
        }

        // rask_owned_release_all(slot: i64, entries: i64, count: i64) -> void —
        // the whole list rather than one entry, which a `Heap<T>` field needs:
        // its description is a `HEAP` entry followed by the block's own, and a
        // guard inside decides which of those apply (#1202).
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_owned_release_all", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_owned_release_all".to_string(), id);
        }

        // rask_owned_retain_all(slot: i64, entries: i64, count: i64) -> void —
        // the retain walk over the same list, for `RcIncContents`.
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_owned_retain_all", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_owned_retain_all".to_string(), id);
        }

        // rask_heap_field_release(slot: i64, entries: i64, count: i64) -> void
        // — a `Heap<T>` field: release what the block holds, then free it. The
        // entries describe a `T`, so a `SELF` inside them restarts against the
        // same list, which is what lets a recursive type be described (#1202).
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            sig.params.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_heap_field_release", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_heap_field_release".to_string(), id);
        }

        // rask_bench_run(fn_ptr: i64, name_ptr: i64) -> void
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // function pointer
            sig.params.push(AbiParam::new(types::I64)); // name (const char*)
            let id = self.module
                .declare_function("rask_bench_run", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_bench_run".to_string(), id);
        }

        // rask_test_run(fn_ptr: i64, name_ptr: i64) -> i32 (0=pass, 1=fail)
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // function pointer
            sig.params.push(AbiParam::new(types::I64)); // name (const char*)
            sig.returns.push(AbiParam::new(types::I32)); // 0=pass, 1=fail
            let id = self.module
                .declare_function("rask_test_run", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_test_run".to_string(), id);
        }

        // rask_claim_step() -> void: the step counter of a claim build
        {
            let sig = self.module.make_signature();
            let id = self.module
                .declare_function("rask_claim_step", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert(rask_mir::transform::claim_steps::CLAIM_STEP.to_string(), id);
        }

        // rask_claim_start() -> void and
        // rask_claim_run(fn, name, seed, budget) -> i64 (1 = a claim failed)
        {
            let sig = self.module.make_signature();
            let id = self.module
                .declare_function("rask_claim_start", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_claim_start".to_string(), id);
            let mut sig = self.module.make_signature();
            for _ in 0..4 {
                sig.params.push(AbiParam::new(types::I64));
            }
            sig.returns.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_claim_run", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_claim_run".to_string(), id);
        }

        // rask_test_start() -> void, ahead of the module constants
        {
            let sig = self.module.make_signature();
            let id = self.module
                .declare_function("rask_test_start", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_test_start".to_string(), id);
        }

        // rask_test_skip(reason: ptr) -> noreturn (unwinds via panic)
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_test_skip", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_test_skip".to_string(), id);
        }

        // rask_test_skip_flag() -> void (sets thread-local skip flag)
        {
            let sig = self.module.make_signature();
            let id = self.module
                .declare_function("rask_test_skip_flag", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_test_skip_flag".to_string(), id);
        }

        // rask_test_expect_fail() -> void (sets thread-local flag)
        {
            let sig = self.module.make_signature();
            let id = self.module
                .declare_function("rask_test_expect_fail", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_test_expect_fail".to_string(), id);
        }

        // rask_check_fail(msg: ptr) -> void (records failure, doesn't unwind)
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));
            let id = self.module
                .declare_function("rask_check_fail", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_check_fail".to_string(), id);
        }

        // rask_check_fail_msg_at(msg: ptr, file: ptr, line: i32, col: i32)
        // — the `check cond, "msg"` form, which gets the same `file:line:` an
        // `assert` with a message gets.
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // msg ptr
            sig.params.push(AbiParam::new(types::I64)); // file ptr
            sig.params.push(AbiParam::new(types::I32)); // line
            sig.params.push(AbiParam::new(types::I32)); // col
            let id = self.module
                .declare_function("rask_check_fail_msg_at", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_check_fail_msg_at".to_string(), id);
        }

        // rask_i64_to_string(out: *RaskStr, val: i64) -> void
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // out ptr
            sig.params.push(AbiParam::new(types::I64)); // val
            let id = self.module
                .declare_function("rask_i64_to_string", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_i64_to_string".to_string(), id);
        }

        // 128-bit helpers (#762). Cranelift lowers `iadd`/`isub` and their
        // overflow forms at `I128`, but not `smul_overflow`/`umul_overflow` and
        // not division or remainder at all — those come through the runtime,
        // returning a status the caller turns into the usual panic.
        for name in [
            "rask_i128_mul", "rask_u128_mul",
            "rask_i128_div", "rask_i128_rem",
            "rask_u128_div", "rask_u128_rem",
        ] {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I128)); // a
            sig.params.push(AbiParam::new(types::I128)); // b
            sig.params.push(AbiParam::new(types::I64));  // out ptr
            sig.returns.push(AbiParam::new(types::I32)); // 0 ok, 1 div-zero, 2 overflow
            let id = self.module
                .declare_function(name, Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert(name.to_string(), id);
        }

        // rask_i128_to_string / rask_u128_to_string(out: *RaskStr, val: i128)
        for name in ["rask_i128_to_string", "rask_u128_to_string"] {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64));  // out ptr
            sig.params.push(AbiParam::new(types::I128)); // val
            let id = self.module
                .declare_function(name, Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert(name.to_string(), id);
        }

        // rask_print_i128 / rask_print_u128(val: i128) -> void
        for name in ["rask_print_i128", "rask_print_u128"] {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I128));
            let id = self.module
                .declare_function(name, Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert(name.to_string(), id);
        }

        // rask_bool_to_string(out: *RaskStr, val: i64) -> void
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // out ptr
            sig.params.push(AbiParam::new(types::I64)); // val
            let id = self.module
                .declare_function("rask_bool_to_string", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_bool_to_string".to_string(), id);
        }

        // rask_f64_to_string(out: *RaskStr, val: f64) -> void
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // out ptr
            sig.params.push(AbiParam::new(types::F64)); // val
            let id = self.module
                .declare_function("rask_f64_to_string", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_f64_to_string".to_string(), id);
        }

        // rask_f32_to_string(out: *RaskStr, val: f32) -> void
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // out ptr
            sig.params.push(AbiParam::new(types::F32)); // val
            let id = self.module
                .declare_function("rask_f32_to_string", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_f32_to_string".to_string(), id);
        }

        // rask_char_to_string(out: *RaskStr, codepoint: i32) -> void
        {
            let mut sig = self.module.make_signature();
            sig.params.push(AbiParam::new(types::I64)); // out ptr
            sig.params.push(AbiParam::new(types::I32)); // codepoint
            let id = self.module
                .declare_function("rask_char_to_string", Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert("rask_char_to_string".to_string(), id);
        }

        Ok(())
    }

    /// Declare stdlib functions (Vec, Map, string, resource tracking, etc.).
    ///
    /// Call this after `declare_runtime_functions()` and before `declare_functions()`.
    /// User-defined functions declared later will shadow any matching stdlib names.
    /// The runtime functions lowering calls by symbol (`FunctionRef::runtime`)
    /// and the ones codegen calls on its own (`CODEGEN_RUNTIME_CALLS`),
    /// declared with the prototype `rask_runtime.h` gives them. The header owns
    /// the signature, so there is no dispatch row to keep in step.
    fn declare_runtime_calls(&mut self, mir_functions: &[MirFunction]) -> CodegenResult<()> {
        let mut names: Vec<&str> = mir_functions
            .iter()
            .flat_map(|f| f.blocks.iter())
            .flat_map(|b| b.statements.iter())
            .filter_map(|stmt| match &stmt.kind {
                MirStmtKind::Call { func, .. } if func.runtime => func.native_name(),
                _ => None,
            })
            .collect();
        // A handle lowering made has no declaration, so its release is
        // declared here: dropping one calls it (`rask_vec_free_view`).
        names.extend(mir_functions.iter().flat_map(|f| f.locals.iter()).filter_map(|l| match l.ty {
            rask_mir::MirType::Container(rask_mir::ContainerKind::Handle(release)) => Some(release),
            _ => None,
        }));
        names.extend(CODEGEN_RUNTIME_CALLS);
        names.sort_unstable();
        names.dedup();
        for name in names {
            if self.func_ids.contains_key(name) {
                continue;
            }
            let proto = crate::c_header::prototype(name).ok_or_else(|| {
                CodegenError::UnsupportedFeature(format!(
                    "runtime call `{name}`: `rask_runtime.h` has no prototype for it that codegen can read"
                ))
            })?;
            let mut sig = self.module.make_signature();
            sig.params.extend(proto.params.iter().map(|&t| AbiParam::new(t)));
            sig.returns.extend(proto.ret.map(AbiParam::new));
            let id = self
                .module
                .declare_function(name, Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.func_ids.insert(name.to_string(), id);
        }
        Ok(())
    }

    pub fn declare_stdlib_functions(&mut self) -> CodegenResult<()> {
        crate::dispatch::declare_stdlib(&mut self.module, &mut self.func_ids)
    }

    /// Declare extern "C" functions as imported symbols.
    ///
    /// Each extern decl becomes a Cranelift function import with the declared
    /// parameter and return types. The linker resolves these to actual symbols.
    /// Declare the C functions a header brought in.
    ///
    /// `layouts` are the program's struct layouts, needed because a C parameter
    /// declared as a struct doesn't cross the ABI as a pointer — see
    /// `rask_mir::c_call`, which decides how; this only spells its answer in
    /// Cranelift types.
    /// They arrive here rather than through `declare_functions` because the
    /// declarations come first.
    pub fn declare_extern_functions(
        &mut self,
        extern_decls: &[crate::ExternFuncSig],
        layouts: &[StructLayout],
    ) -> CodegenResult<()> {
        use rask_mir::c_call::{CArg, CRet, CallConv, CallPlan, Slot};
        use cranelift_codegen::ir::ArgumentPurpose;

        let conv: CallConv = self.c_call_conv();
        for decl in extern_decls {
            // The runtime may have declared the same C symbol already: one
            // symbol, one id.
            let link = decl.link_name.as_deref().unwrap_or(&decl.name);
            if let Some(cranelift_module::FuncOrDataId::Func(id)) = self.module.declarations().get_name(link) {
                self.extern_ids.insert(decl.name.clone(), id);
                continue;
            }
            let mut sig = self.module.make_signature();
            let mut plan: Vec<CArg> = decl
                .param_types
                .iter()
                .map(|t| rask_mir::c_call::classify(conv, t, layouts))
                .collect();
            let ret = match &decl.ret_ty {
                Some(ret) => rask_mir::c_call::classify_return(conv, ret, layouts),
                None => CRet::Scalar,
            };
            let indirect = matches!(ret, CRet::Indirect);
            let slots = rask_mir::c_call::arrange(conv, &mut plan, indirect);
            for slot in &slots {
                let i = match slot {
                    Slot::Arg(i) => *i,
                    Slot::Pad => {
                        sig.params.push(AbiParam::new(types::I64));
                        continue;
                    }
                    Slot::FloatPad => {
                        sig.params.push(AbiParam::new(types::F64));
                        continue;
                    }
                };
                match &plan[i] {
                    CArg::Scalar(_) => {
                        let mir_ty = extern_mir_type(&decl.param_types[i]);
                        sig.params.push(AbiParam::new(mir_to_cranelift_type(&mir_ty)?));
                    }
                    CArg::Registers(pieces) => {
                        for p in pieces {
                            sig.params.push(AbiParam::new(piece_type(p.kind)));
                        }
                    }
                    CArg::StackCopy(size) => sig.params.push(AbiParam::special(
                        types::I64,
                        ArgumentPurpose::StructArgument(*size),
                    )),
                    // The address of the caller's copy; a call through an
                    // unsupported plan is refused before it is made.
                    CArg::ByAddress(_) | CArg::Int128ByAddress | CArg::Unsupported => {
                        sig.params.push(AbiParam::new(types::I64))
                    }
                }
            }
            match (&ret, &decl.ret_ty) {
                (CRet::Registers(pieces), _) => {
                    for p in pieces {
                        sig.returns.push(AbiParam::new(piece_type(p.kind)));
                    }
                }
                // The caller's memory for the result. First, where every
                // convention here wants it, and Cranelift puts it in that
                // convention's register.
                (CRet::Indirect, _) => sig.params.insert(0, AbiParam::special(
                    types::I64,
                    ArgumentPurpose::StructReturn,
                )),
                (CRet::Int128InVector, _) => sig.returns.push(AbiParam::new(types::I64X2)),
                // Refused at the call, with the function's name.
                (CRet::Unsupported, _) => {}
                (CRet::Scalar, Some(ret)) => {
                    let mir_ty = extern_mir_type(ret);
                    if !matches!(mir_ty, rask_mir::MirType::Void) {
                        let cl_ty = mir_to_cranelift_type(&mir_ty)?;
                        sig.returns.push(AbiParam::new(cl_ty));
                    }
                }
                (CRet::Scalar, None) => {}
            }
            let call_plan = CallPlan { args: plan, ret, slots };
            if !call_plan.is_plain() {
                self.c_abi_plans.insert(decl.name.clone(), call_plan);
            }
            let func_id = self.module
                .declare_function(link, Linkage::Import, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.extern_ids.insert(decl.name.clone(), func_id);
        }
        Ok(())
    }

    /// Declare all functions first (for forward references).
    /// The Cranelift signature for a Rask function.
    ///
    /// Built in one place because it is used in two: the declaration, and the
    /// definition that has to match it exactly. They were two copies of the
    /// same twelve lines, kept in step by hand — and #1109's fix has to change
    /// both, which is the kind of edit that lands in one copy.
    ///
    /// `main` is called from C as `void rask_main(void)`, so it declares no
    /// return type even when the Rask source returns a `T or E`.
    fn rask_fn_signature(&mut self, mir_fn: &MirFunction) -> CodegenResult<Signature> {
        let mut sig = self.module.make_signature();
        let is_entry = mir_fn.is_entry;
        // The destination pointer goes first, so the ordinary arguments keep
        // the positions everything else counts on. Cranelift requires a
        // `StructReturn` signature to return nothing — the pointer the caller
        // passed *is* the answer, so there is nothing left to hand back (#1109).
        let through_dst = !is_entry
            && crate::builder::FunctionBuilder::returns_through_dst(&mir_fn.ret_ty, self.target());
        if through_dst {
            sig.params.push(AbiParam::special(
                cranelift_codegen::ir::types::I64,
                cranelift_codegen::ir::ArgumentPurpose::StructReturn,
            ));
        }
        for param in &mir_fn.params {
            sig.params.push(AbiParam::new(mir_to_cranelift_type(&param.ty)?));
        }
        if !matches!(mir_fn.ret_ty, rask_mir::MirType::Void) && !is_entry && !through_dst {
            sig.returns.push(AbiParam::new(mir_to_cranelift_type(&mir_fn.ret_ty)?));
        }
        Ok(sig)
    }

    pub fn declare_functions(&mut self, mono: &MonoProgram, mir_functions: &[MirFunction]) -> CodegenResult<()> {
        // Store layouts for use during code generation
        self.struct_layouts = mono.struct_layouts.clone();
        self.type_names = mono.type_names.clone();
        self.handle_releases = mono.handle_releases.clone();
        self.enum_layouts = mono.enum_layouts.clone();
        self.declare_runtime_calls(mir_functions)?;

        for mir_fn in mir_functions {
            let sig = self.rask_fn_signature(mir_fn)?;

            // Only what C reaches by name is global: `extern "C"` functions,
            // the entry point and the constants' release. Everything else is
            // local to the object. A global `write` or `read` in the program
            // was the one the linker handed the C runtime, so `sock_write`'s
            // call to libc's `write(2)` ran a Rask function instead.
            let exported = mir_fn.is_extern_c
                || mir_fn.is_entry
                || mir_fn.name == rask_mir::CONST_FREE_FN;
            let linkage = if exported { Linkage::Export } else { Linkage::Local };

            // `extern "C"` functions keep their exact name for C. `main` is
            // `rask_main`, since C's `main` is the runtime's. The rest get a
            // symbol no C function can have: the module holds the C imports
            // too, and a program's `floor(s: string)` under libc's `floor`
            // was a second, clashing declaration of one symbol (#2087).
            let export_name = if mir_fn.is_extern_c || mir_fn.name == rask_mir::CONST_FREE_FN {
                mir_fn.name.clone()
            } else if mir_fn.is_entry {
                "rask_main".to_string()
            } else {
                program_fn_symbol(&mir_fn.name)
            };

            // C calls it with a struct by value or a 128-bit integer it
            // places its own way: the exported name goes to a thunk that
            // follows C's rules, and the body keeps Rask's.
            let func_id = match self.c_entry_plan(mir_fn) {
                Some(plan) => self.declare_c_entry(mir_fn, &export_name, &sig, plan)?,
                None => self.module
                    .declare_function(&export_name, linkage, &sig)
                    .map_err(|e| CodegenError::CraneliftError(e.to_string()))?,
            };

            self.fn_ids.insert(mir_fn.id, func_id);
            self.program_fns.insert(mir_fn.id, crate::builder::ProgramFn {
                params: mir_fn.params.iter().map(|p| p.ty.clone()).collect(),
                ret: mir_fn.ret_ty.clone(),
                stdlib_body: mir_fn.span.file_id >= rask_stdlib::stubs::STDLIB_FILE_ID_BASE,
            });
        }
        self.gen_c_entries()
    }

    /// Scan MIR functions for string constants and create data objects for each unique string.
    /// Must be called after declare_functions and before gen_function.
    pub fn register_strings(&mut self, mir_functions: &[MirFunction]) -> CodegenResult<()> {
        let mut counter = 0usize;

        // Pre-register the separator string for multi-arg print/println calls
        let needs_separator = mir_functions.iter().any(|f| {
            f.blocks.iter().any(|b| {
                b.statements.iter().any(|s| {
                    matches!(&s.kind, rask_mir::MirStmtKind::Call { func, args, .. }
                        if matches!(func.native_name(),
                                    Some("print" | "println" | "eprint" | "eprintln"))
                            && args.len() > 1)
                })
            })
        });
        if needs_separator {
            self.register_operand_string(
                &MirOperand::Constant(MirConst::String(" ".to_string())),
                &mut counter,
            )?;
        }

        // Checked-arithmetic panic messages (type.overflow). Registered in all
        // builds so overflow panics print a message consistently (OV4).
        for &msg in crate::builder::OVERFLOW_MESSAGES {
            self.register_string(msg)?;
        }
        for &msg in crate::builder::OVERFLOW_FALLBACKS {
            self.register_string(msg)?;
        }
        for &sym in crate::builder::OVERFLOW_OP_SYMBOLS {
            self.register_string(sym)?;
        }

        for mir_fn in mir_functions {
            for block in &mir_fn.blocks {
                for stmt in &block.statements {
                    self.collect_string_constants(stmt, &mut counter)?;
                }
                // Also scan terminators for string constants (e.g. return "hello")
                self.collect_terminator_strings(&block.terminator, &mut counter)?;
            }
        }
        Ok(())
    }

    fn collect_string_constants(&mut self, stmt: &rask_mir::MirStmt, counter: &mut usize) -> CodegenResult<()> {
        let mut ops = Vec::new();
        rask_mir::analysis::uses::visit_stmt_operands(stmt, &mut |op| ops.push(op));
        ops.into_iter().try_for_each(|op| self.register_operand_string(op, counter))
    }

    fn collect_terminator_strings(&mut self, term: &rask_mir::MirTerminator, counter: &mut usize) -> CodegenResult<()> {
        let mut ops = Vec::new();
        rask_mir::analysis::uses::visit_terminator_operands(term, &mut |op| ops.push(op));
        ops.into_iter().try_for_each(|op| self.register_operand_string(op, counter))
    }

    fn register_operand_string(&mut self, op: &MirOperand, counter: &mut usize) -> CodegenResult<()> {
        if let MirOperand::Constant(MirConst::String(s)) = op {
            if !self.string_data.contains_key(s) {
                let name = format!(".str.{}", counter);
                *counter += 1;

                let data_id = self.module
                    .declare_data(&name, Linkage::Local, false, false)
                    .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;

                // Store null-terminated bytes
                let mut bytes = s.as_bytes().to_vec();
                bytes.push(0);

                let mut desc = DataDescription::new();
                desc.define(bytes.into_boxed_slice());

                self.define_data_body(data_id, &desc)
                    .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;

                self.string_data.insert(s.clone(), data_id);
                self.register_string_header(s.as_bytes())?;
            }
        }
        if let MirOperand::Constant(MirConst::Bytes(b)) = op {
            self.register_string_header(b)?;
        }
        Ok(())
    }

    /// Emit a literal in `RaskStr` heap-header form, with a sentinel refcount.
    ///
    /// Only for literals that don't fit SSO — a short one is built from two
    /// immediates at the use site and has no refcount at all.
    fn register_string_header(&mut self, s: &[u8]) -> CodegenResult<()> {
        const SSO_MAX: usize = 15;
        if s.len() <= SSO_MAX || self.string_header_data.contains_key(s) {
            return Ok(());
        }
        // Numbered from this map's own length — sharing the `.str.N` counter
        // let the two sequences collide once anything registered a string
        // outside the MIR walk.
        let name = format!(".strhdr.{}", self.string_header_data.len());

        let data_id = self
            .module
            .declare_data(&name, Linkage::Local, false, false)
            .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;

        let header_size = rask_mono::runtime_abi::RASK_STRING_HEADER_SIZE as usize;
        let mut bytes = Vec::with_capacity(header_size + s.len() + 1);
        bytes.extend_from_slice(&u32::MAX.to_le_bytes()); // refcount: never freed
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&(s.len() as u64).to_le_bytes()); // capacity
        debug_assert_eq!(bytes.len(), header_size);
        bytes.extend_from_slice(s);
        bytes.push(0);

        let mut desc = DataDescription::new();
        desc.define(bytes.into_boxed_slice());
        // The runtime reads the count and capacity straight out of the header.
        desc.set_align(8);

        self.define_data_body(data_id, &desc)
            .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;

        self.string_header_data.insert(s.to_vec(), data_id);
        Ok(())
    }

    /// Emit one offset list as read-only data.
    fn register_element_offsets(&mut self, offsets: &[i32]) -> CodegenResult<()> {
        if offsets.is_empty() || self.element_offset_data.contains_key(offsets) {
            return Ok(());
        }
        let name = format!(".elemoffs.{}", self.element_offset_data.len());
        let data_id = self
            .module
            .declare_data(&name, Linkage::Local, false, false)
            .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;

        let mut bytes = Vec::with_capacity(offsets.len() * 4);
        for off in offsets {
            bytes.extend_from_slice(&off.to_le_bytes());
        }
        let mut desc = DataDescription::new();
        desc.define(bytes.into_boxed_slice());
        desc.set_align(4);

        self.define_data_body(data_id, &desc)
            .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;

        self.element_offset_data.insert(offsets.to_vec(), data_id);
        Ok(())
    }

    /// Register a string as a data section (if not already registered).
    pub fn register_string(&mut self, s: &str) -> CodegenResult<()> {
        if self.string_data.contains_key(s) {
            return Ok(());
        }
        let name = format!(".str.srcfile.{}", self.string_data.len());
        let data_id = self.module
            .declare_data(&name, Linkage::Local, false, false)
            .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;

        let mut bytes = s.as_bytes().to_vec();
        bytes.push(0);
        let mut desc = DataDescription::new();
        desc.define(bytes.into_boxed_slice());

        self.define_data_body(data_id, &desc)
            .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;

        self.string_data.insert(s.to_string(), data_id);
        self.register_string_header(s.as_bytes())?;
        Ok(())
    }

    /// Register comptime-evaluated global constants as data sections.
    pub fn register_comptime_globals(
        &mut self,
        globals: &HashMap<String, rask_mir::ComptimeGlobalMeta>,
    ) -> CodegenResult<()> {
        for (name, meta) in globals {
            // A string element too long to sit inline is a pointer to a static
            // header, so the header has to exist before the blob that points at
            // it. Registering it here also shares one copy with every literal
            // of the same text elsewhere in the program.
            for (_, text) in &meta.string_relocs {
                self.register_string(text)?;
            }

            let data_name = format!(".comptime.{}", name);
            let data_id = self.module
                .declare_data(&data_name, Linkage::Local, false, false)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;

            let mut desc = DataDescription::new();
            desc.define(meta.bytes.clone().into_boxed_slice());
            // Elements are read as words and as `RaskStr` values, both of which
            // want the blob eight-byte aligned. An `@align(64)` element wants
            // its own alignment.
            let elem_align = meta
                .elem
                .iter()
                .chain(meta.map_types.iter().flat_map(|(k, v)| [k, v]))
                .map(|t| u64::from(rask_layout::align_of(t, self.target())))
                .max()
                .unwrap_or(8);
            desc.set_align(elem_align.max(8));

            for (offset, text) in &meta.string_relocs {
                let Some(&header_id) = self.string_header_data.get(text.as_bytes()) else {
                    return Err(CodegenError::CraneliftError(format!(
                        "comptime global `{name}` wants a string header for a {}-byte element that was never registered",
                        text.len()
                    )));
                };
                let gv = self.module.declare_data_in_data(header_id, &mut desc);
                desc.write_data_addr(*offset as u32, gv, 0);
            }

            self.define_data_body(data_id, &desc)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;

            self.comptime_data.insert(name.clone(), data_id);
        }
        Ok(())
    }

    /// Register a writable slot for each module-level const, found by scanning
    /// MIR for the slot names lowering emitted. A slot is as big as what the
    /// const's init thunk stores into it: the value for a scalar (an `i128`
    /// is 16 bytes), a heap pointer for an aggregate. The thunk fills it once
    /// before main; every reference loads from it (#470).
    pub fn register_const_slots(&mut self, mir_functions: &[MirFunction]) -> CodegenResult<()> {
        use rask_mir::MirStmtKind;
        let mut sizes: std::collections::BTreeMap<&str, u32> = std::collections::BTreeMap::new();
        for f in mir_functions {
            let mut slot_of: HashMap<rask_mir::LocalId, &str> = HashMap::new();
            for s in f.blocks.iter().flat_map(|b| b.statements.iter()) {
                match &s.kind {
                    MirStmtKind::GlobalRef { dst, name }
                        if name.starts_with(rask_mir::lower::CONST_SLOT_PREFIX) =>
                    {
                        slot_of.insert(*dst, name.as_str());
                        sizes.entry(name.as_str()).or_insert(0);
                    }
                    MirStmtKind::Store { addr, offset, store_size, .. } => {
                        if let Some(name) = slot_of.get(addr) {
                            let end = sizes.entry(name).or_insert(0);
                            *end = (*end).max(offset + store_size);
                        }
                    }
                    _ => {}
                }
            }
        }

        for (name, size) in sizes {
            if self.comptime_data.contains_key(name) {
                continue;
            }
            let data_id = self
                .module
                .declare_data(name, Linkage::Local, true, false)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            let mut desc = DataDescription::new();
            let size = size.max(1);
            desc.define_zeroinit(size as usize);
            // A scalar's natural alignment is its size; a pointer's is 8.
            desc.set_align(size.next_power_of_two().min(16) as u64);
            self.define_data_body(data_id, &desc)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
            self.comptime_data.insert(name.to_string(), data_id);
        }
        Ok(())
    }

    /// Register vtable data sections for interface objects.
    ///
    /// Each vtable is a static data section:
    /// `[size, align, owned_entries, owned_count, method_0, method_1, ...]`.
    /// Function pointers are emitted as relocations resolved by the linker.
    pub fn register_vtables(
        &mut self,
        vtables: &[crate::vtable::VTableInfo],
    ) -> CodegenResult<()> {
        for vt in vtables {
            let data_id = self.module
                .declare_data(&vt.data_name, Linkage::Local, false, false)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;

            let total_size = vt.byte_size() as usize;
            let mut bytes = vec![0u8; total_size];

            // Write size at offset 0
            bytes[0..8].copy_from_slice(&(vt.concrete_size as i64).to_le_bytes());
            // Write align at offset 8
            bytes[8..16].copy_from_slice(&(vt.concrete_align as i64).to_le_bytes());
            // What the boxed value owns, as an owned-entry list: a box that
            // owns its value (a moved-in one: a container element, a struct
            // field, a return) releases through it, and a channel send or a
            // spawn cuts the racks it names (#2291). `InterfaceDrop` is the
            // borrowed case and frees the block alone.
            let owned = vt.concrete_mir.as_ref().and_then(|ty| {
                crate::elem_offsets::box_owned_offsets(ty, crate::elem_offsets::Shapes {
                    layouts: &self.struct_layouts,
                    enums: &self.enum_layouts,
                    fields: &self.field_types,
                })
            });
            let count_at = crate::vtable::VTABLE_OWNED_COUNT_OFFSET as usize;
            let count = owned.as_ref().map_or(0, |o| o.len() as i64);
            bytes[count_at..count_at + 8].copy_from_slice(&count.to_le_bytes());
            let mut desc = DataDescription::new();
            desc.define(bytes.into_boxed_slice());
            if let Some(owned) = owned {
                self.register_element_offsets(&owned)?;
                let entries = self.module.declare_data_in_data(self.element_offset_data[&owned], &mut desc);
                desc.write_data_addr(crate::vtable::VTABLE_OWNED_ENTRIES_OFFSET, entries, 0);
            }

            // Write function pointer relocations for each method
            for method in &vt.methods {
                if let Some((id, &func_id)) = method.func.and_then(|id| Some((id, self.fn_ids.get(&id)?))) {
                    let func_id = if method.self_by_value {
                        self.get_or_create_load_self_thunk(id, func_id)?
                    } else {
                        func_id
                    };
                    let func_ref = self.module.declare_func_in_data(func_id, &mut desc);
                    desc.write_function_addr(method.vtable_offset, func_ref);
                } else {
                    return Err(CodegenError::FunctionNotFound(format!(
                        "vtable method {}.{}",
                        vt.concrete_type, method.name
                    )));
                }
            }

            self.define_data_body(data_id, &desc)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;

            self.vtable_data.insert(vt.data_name.clone(), data_id);
        }
        Ok(())
    }

    /// A vtable entry for a method whose `self` travels as a value (`i64`,
    /// `string`). The dispatch passes the box's data address, so this loads
    /// `self` from it and forwards everything else unchanged (#1778).
    fn get_or_create_load_self_thunk(
        &mut self,
        body: rask_mir::FuncId,
        callee: cranelift_module::FuncId,
    ) -> CodegenResult<cranelift_module::FuncId> {
        if let Some(&func_id) = self.load_self_thunks.get(&body) {
            return Ok(func_id);
        }
        let callee_sig = self.module.declarations().get_function_decl(callee).signature.clone();
        let self_index = callee_sig
            .params
            .iter()
            .position(|p| p.purpose == cranelift_codegen::ir::ArgumentPurpose::Normal)
            .ok_or_else(|| CodegenError::UnsupportedFeature(format!("vtable method {} takes no self", body)))?;
        let self_ty = callee_sig.params[self_index].value_type;
        let mut sig = callee_sig.clone();
        sig.params[self_index] = AbiParam::new(types::I64);

        let func_id = self
            .module
            .declare_function(&format!(".loadself.{}", body.0), Linkage::Local, &sig)
            .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;
        self.ctx.clear();
        self.ctx.func.signature = sig;
        let callee_ref = self.module.declare_func_in_func(callee, &mut self.ctx.func);

        let mut fn_builder_ctx = cranelift::prelude::FunctionBuilderContext::new();
        let mut fb = cranelift::prelude::FunctionBuilder::new(&mut self.ctx.func, &mut fn_builder_ctx);
        let entry = fb.create_block();
        fb.append_block_params_for_function_params(entry);
        fb.switch_to_block(entry);
        fb.seal_block(entry);

        let mut args: Vec<Value> = fb.block_params(entry).to_vec();
        args[self_index] = fb.ins().load(self_ty, MemFlags::trusted(), args[self_index], 0);
        let call = fb.ins().call(callee_ref, &args);
        let results = fb.inst_results(call).to_vec();
        fb.ins().return_(&results);
        fb.finalize();

        self.define_function_body(func_id)
            .map_err(|e| CodegenError::CraneliftError(format!("{:?}", e)))?;
        self.load_self_thunks.insert(body, func_id);
        Ok(func_id)
    }

    /// Import every declared function into the function being built.
    /// Runtime functions are statically linked, so all are colocated for
    /// direct calls. Has to happen before a `FunctionBuilder` borrows
    /// `ctx.func`.
    fn import_functions(&mut self) -> crate::builder::FuncRefs {
        let func = &mut self.ctx.func;
        let module = &mut self.module;
        let mut import = |fid: cranelift_module::FuncId| {
            let func_ref = module.declare_func_in_func(fid, func);
            func.stencil.dfg.ext_funcs[func_ref].colocated = true;
            func_ref
        };
        crate::builder::FuncRefs {
            natives: self.func_ids.iter().map(|(n, &f)| (n.clone(), import(f))).collect(),
            funcs: self.fn_ids.iter().map(|(&id, &f)| (id, import(f))).collect(),
            externs: self.extern_ids.iter().map(|(n, &f)| (n.clone(), import(f))).collect(),
            c_entries: self.c_entry_ids.iter().map(|(&id, &f)| (id, import(f))).collect(),
        }
    }

    /// Generate code for a single MIR function.
    pub fn gen_function(&mut self, mir_fn: &MirFunction) -> CodegenResult<()> {
        // Every offset list this function's container frees will ask for. Has
        // to happen before the borrow below, and before any body references one.
        //
        // And one per `Heap<T>` payload a field or a local holds: which frames
        // release which aggregate is the release walk's business. Registering
        // is idempotent and the set is tiny.
        let lists: Vec<Vec<i32>> = {
            let shapes = crate::elem_offsets::Shapes {
                layouts: &self.struct_layouts,
                enums: &self.enum_layouts,
                fields: &self.field_types,
            };
            let mut lists = collect_element_offsets(mir_fn, shapes);
            lists.extend(collect_heap_descriptors(mir_fn, shapes));
            lists
        };
        for offsets in lists {
            self.register_element_offsets(&offsets)?;
        }

        let func_id = *self.fn_ids.get(&mir_fn.id)
            .ok_or_else(|| CodegenError::FunctionNotFound(mir_fn.name.clone()))?;

        self.ctx.clear();

        let sig = self.rask_fn_signature(mir_fn)?;
        self.ctx.func.signature = sig;

        // Pre-import all declared functions into this function's namespace.
        // This must happen before FunctionBuilder borrows ctx.func.
        // Runtime functions are statically linked — mark colocated for direct calls.
        let func_refs = self.import_functions();

        // Import only the string data globals that this function actually uses
        let (needed_strings, needed_buffers) = collect_used_strings(mir_fn, &self.sources);
        let mut element_offset_globals: HashMap<Vec<i32>, GlobalValue> = HashMap::new();
        for (offsets, data_id) in &self.element_offset_data {
            let gv = self.module.declare_data_in_func(*data_id, &mut self.ctx.func);
            element_offset_globals.insert(offsets.clone(), gv);
        }

        let mut string_globals: HashMap<String, GlobalValue> = HashMap::new();
        let mut string_header_globals: HashMap<Vec<u8>, GlobalValue> = HashMap::new();
        for s in &needed_strings {
            if let Some(data_id) = self.string_data.get(s) {
                let gv = self.module.declare_data_in_func(*data_id, &mut self.ctx.func);
                string_globals.insert(s.clone(), gv);
            }
        }
        for b in &needed_buffers {
            if let Some(data_id) = self.string_header_data.get(b) {
                let gv = self.module.declare_data_in_func(*data_id, &mut self.ctx.func);
                string_header_globals.insert(b.clone(), gv);
            }
        }
        // The checked-arithmetic panic messages are emitted by codegen, not
        // referenced in MIR, so import them into every function that might
        // overflow (type.overflow). Unused imports are harmless.
        for &msg in crate::builder::OVERFLOW_MESSAGES
            .iter()
            .chain(crate::builder::OVERFLOW_OP_SYMBOLS)
        {
            if !string_globals.contains_key(msg) {
                if let Some(data_id) = self.string_data.get(msg) {
                    let gv = self.module.declare_data_in_func(*data_id, &mut self.ctx.func);
                    string_globals.insert(msg.to_string(), gv);
                }
            }
        }

        // Import only the comptime data globals that this function actually uses
        let mut comptime_globals: HashMap<String, GlobalValue> = HashMap::new();
        for (name, data_id) in &self.comptime_data {
            // Comptime globals are rare; import all for simplicity
            let gv = self.module.declare_data_in_func(*data_id, &mut self.ctx.func);
            comptime_globals.insert(name.clone(), gv);
        }

        // Import only the vtable data globals that this function actually uses
        let needed_vtables = collect_used_vtables(mir_fn);
        let mut vtable_globals: HashMap<String, GlobalValue> = HashMap::new();
        for name in &needed_vtables {
            if let Some(data_id) = self.vtable_data.get(name) {
                let gv = self.module.declare_data_in_func(*data_id, &mut self.ctx.func);
                vtable_globals.insert(name.clone(), gv);
            }
        }

        let preempt_flag = self
            .preempt_flag_data
            .map(|d| self.module.declare_data_in_func(d, &mut self.ctx.func));
        let stack_limit = self
            .stack_limit_data
            .map(|d| self.module.declare_data_in_func(d, &mut self.ctx.func));

        // Build the function
        let mut builder = FunctionBuilder::new(
            &mut self.ctx.func,
            mir_fn,
            &func_refs,
            &self.struct_layouts,
            &self.enum_layouts,
            &self.type_names,
            &self.handle_releases,
            &string_globals,
            &string_header_globals,
            &element_offset_globals,
            &comptime_globals,
            &vtable_globals,
            &self.panicking_fns,
            &self.program_fns,
        )?;
        builder.set_sources(&self.sources);
        if let Some(sites) = self.inline_sites.get(&mir_fn.id) {
            builder.set_inline_sites(sites);
        }
        builder.set_c_abi_plans(&self.c_abi_plans);
        builder.set_debug_checks(self.profile.checks);
        builder.set_inline_atomics(!self.profile.sim);
        // The interpreter runs scalar IR only, so a program kept for it takes
        // the scalar path; both give every lane the same bits.
        builder.set_vector_lanes(
            self.capture.is_none()
                && matches!(
                    self.module.isa().triple().architecture,
                    target_lexicon::Architecture::X86_64 | target_lexicon::Architecture::Aarch64(_)
                ),
        );
        builder.set_field_types(&self.field_types);
        if let Some(gv) = preempt_flag {
            builder.set_preempt_flag(gv);
        }
        if let Some(gv) = stack_limit {
            builder.set_stack_limit(gv);
        }
        builder.build()?;
        let srclocs = builder.take_srclocs();

        // Temporary: dump CLIF IR for debugging
        if std::env::var("RASK_DUMP_CLIF").is_ok() {
            eprintln!("=== CLIF IR for {} ===\n{}", mir_fn.name, self.ctx.func.display());
        }

        // A frame too big for the room under the stack limit would run its
        // probes into the guard before its entry check could run. Its body
        // goes under a name of its own, and the function itself becomes a
        // trampoline that checks for the whole frame first.
        let frame: i64 = self.ctx.func.sized_stack_slots.values()
            .map(|s| s.size as i64 + (1i64 << s.align_shift))
            .sum();
        let trampoline = self.stack_limit_data.is_some() && frame > rask_mir::FRAME_CHECKED_IN_PLACE as i64;
        let body_id = if trampoline {
            let sig = self.ctx.func.signature.clone();
            self.module
                .declare_function(&format!("{}$frame", mir_fn.name), Linkage::Local, &sig)
                .map_err(|e| CodegenError::CraneliftError(e.to_string()))?
        } else {
            func_id
        };

        // Define the function in the module
        self.define_function_body(body_id)
            .map_err(|e| CodegenError::CraneliftError(format!("{:?}", e)))?;

        // Collect debug info (srclocs, variables, inline regions)
        if self.profile.debug_info {
            if let Some(compiled) = self.ctx.compiled_code() {
                let inline_regions = self.inline_regions.get(&mir_fn.id)
                    .map(|v| v.as_slice()).unwrap_or(&[]);
                if let Some(info) = crate::debug_info::collect_function_debug(
                    compiled, &srclocs, body_id, mir_fn, inline_regions,
                    &self.struct_layouts, &self.enum_layouts, self.target(),
                ) {
                    self.debug_srclocs.push(info);
                }
            }
        }

        if let Some(capture) = &mut self.capture {
            capture.places.insert(body_id, srclocs.into_spans());
            if let Some(regions) = self.inline_regions.get(&mir_fn.id) {
                capture.inlined.insert(body_id, regions.clone());
            }
        }

        if trampoline {
            self.define_frame_trampoline(mir_fn, func_id, body_id, frame)?;
        }

        Ok(())
    }

    /// `func_id` as a call to `body_id`, its body, after checking that the
    /// stack has room for `frame` bytes more than its own.
    fn define_frame_trampoline(
        &mut self,
        mir_fn: &MirFunction,
        func_id: cranelift_module::FuncId,
        body_id: cranelift_module::FuncId,
        frame: i64,
    ) -> CodegenResult<()> {
        let (Some(limit_data), Some(&overflow_id)) =
            (self.stack_limit_data, self.func_ids.get("rask_stack_overflow_at"))
        else {
            return Ok(());
        };
        let sig = self.ctx.func.signature.clone();
        self.ctx.clear();
        self.ctx.func.signature = sig;
        let limit = self.module.declare_data_in_func(limit_data, &mut self.ctx.func);
        let overflow = self.module.declare_func_in_func(overflow_id, &mut self.ctx.func);
        self.ctx.func.stencil.dfg.ext_funcs[overflow].colocated = true;
        let body = self.module.declare_func_in_func(body_id, &mut self.ctx.func);
        let location = if mir_fn.span.end == 0 {
            None
        } else {
            self.sources.locate(mir_fn.span).and_then(|(file, line, col)| {
                let data = *self.string_data.get(file)?;
                Some((self.module.declare_data_in_func(data, &mut self.ctx.func), line, col))
            })
        };

        let mut fb_ctx = cranelift_frontend::FunctionBuilderContext::new();
        let mut b = cranelift_frontend::FunctionBuilder::new(&mut self.ctx.func, &mut fb_ctx);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        b.seal_block(entry);
        let args = b.block_params(entry).to_vec();
        FunctionBuilder::emit_stack_check(&mut b, limit, overflow, frame, location);
        let call = b.ins().call(body, &args);
        let results = b.inst_results(call).to_vec();
        b.ins().return_(&results);
        b.finalize();

        self.define_function_body(func_id)
            .map_err(|e| CodegenError::CraneliftError(format!("{:?}", e)))?;
        Ok(())
    }

}


/// The `tls_model` setting a target reaches the runtime's stack limit with,
/// or None where its runtime keeps no stack bounds (stack_guard.c).
fn stack_check_tls_model(linux: bool, darwin: bool, arch_ok: bool) -> Option<&'static str> {
    match (linux, darwin, arch_ok) {
        (true, _, true) => Some("elf_gd"),
        (_, true, true) => Some("macho"),
        _ => None,
    }
}

/// The string constants a single MIR function names, and the contents of
/// every string or bytes literal in it (whose static headers it needs).
fn collect_used_strings(mir_fn: &MirFunction, sources: &SourceMap) -> (HashSet<String>, HashSet<Vec<u8>>) {
    let mut used = UsedConstants::default();
    for block in &mir_fn.blocks {
        for stmt in &block.statements {
            rask_mir::analysis::uses::visit_stmt_operands(stmt, &mut |op| used.add(op));
        }
        rask_mir::analysis::uses::visit_terminator_operands(&block.terminator, &mut |op| used.add(op));
    }
    // Panic locations name the file each statement came from.
    for block in &mir_fn.blocks {
        let spans = block.statements.iter().map(|s| s.span).chain([block.terminator.span]);
        for span in spans {
            if let Some(file) = sources.get(span.file_id) {
                used.strings.insert(file.name.clone());
            }
        }
    }
    (used.strings, used.buffers)
}

#[derive(Default)]
struct UsedConstants {
    strings: HashSet<String>,
    buffers: HashSet<Vec<u8>>,
}

impl UsedConstants {
    fn add(&mut self, op: &MirOperand) {
        let MirOperand::Constant(c) = op else { return };
        if let MirConst::String(s) = c {
            self.strings.insert(s.clone());
        }
        if let Some(b) = c.static_buffer() {
            self.buffers.insert(b.to_vec());
        }
    }
}

/// Collect vtable names used by a single MIR function.
fn collect_used_vtables(mir_fn: &MirFunction) -> HashSet<String> {
    let mut vtables = HashSet::new();
    for block in &mir_fn.blocks {
        for stmt in &block.statements {
            if let rask_mir::MirStmtKind::InterfaceBox { vtable_name, .. }
            | rask_mir::MirStmtKind::InterfaceLend { vtable_name, .. } = &stmt.kind
            {
                vtables.insert(vtable_name.clone());
            }
        }
    }
    vtables
}

impl CodeGenerator {
    /// Generate a benchmark runner entry point (`main`) that calls `rask_bench_run`
    /// for each benchmark function.
    ///
    /// `benchmarks` is a list of (display_name, function_name) pairs.
    /// Each function_name must already be declared via `declare_functions`.
    /// Run each module-level constant's init thunk, in declaration order.
    ///
    /// A normal program does this at the top of `main`. The test and benchmark
    /// runners replace `main`, so without this a `const store = Mutex.new(…)`
    /// stayed a zero slot and the first `with store as s` dereferenced null.
    /// Names without a thunk (plain literals, folded at compile time) are
    /// skipped.
    fn emit_const_inits(
        fn_builder: &mut cranelift::prelude::FunctionBuilder,
        func_refs: &crate::builder::FuncRefs,
        const_inits: &[rask_mir::FuncId],
    ) {
        for id in const_inits {
            if let Some(func_ref) = func_refs.funcs.get(id) {
                fn_builder.ins().call(*func_ref, &[]);
            }
        }
    }

    pub fn gen_benchmark_runner(
        &mut self,
        benchmarks: &[(String, rask_mir::FuncId)],
        const_inits: &[rask_mir::FuncId],
    ) -> CodegenResult<()> {
        use cranelift::prelude::*;

        // Register benchmark name strings as data
        for (name, _) in benchmarks {
            self.register_string(name)?;
        }

        // Declare rask_main (the entry point)
        let sig = self.module.make_signature(); // void -> void
        let main_id = self.module
            .declare_function("rask_main", Linkage::Export, &sig)
            .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;

        self.ctx.clear();
        self.ctx.func.signature = sig.clone();

        // Import all functions into this function's namespace
        let func_refs = self.import_functions();

        // Import string data globals
        let mut string_globals: HashMap<String, GlobalValue> = HashMap::new();
        for (content, data_id) in &self.string_data {
            let gv = self.module.declare_data_in_func(*data_id, &mut self.ctx.func);
            string_globals.insert(content.clone(), gv);
        }

        // Build the runner function body
        let mut fn_builder_ctx = cranelift::prelude::FunctionBuilderContext::new();
        let mut fn_builder = cranelift::prelude::FunctionBuilder::new(
            &mut self.ctx.func, &mut fn_builder_ctx,
        );

        let entry_block = fn_builder.create_block();
        fn_builder.switch_to_block(entry_block);
        fn_builder.seal_block(entry_block);

        Self::emit_const_inits(&mut fn_builder, &func_refs, const_inits);

        let bench_run_ref = func_refs.get("rask_bench_run")
            .ok_or_else(|| CodegenError::FunctionNotFound("rask_bench_run".to_string()))?;

        for (name, func) in benchmarks {
            let bench_fn_ref = func_refs.funcs.get(func)
                .ok_or_else(|| CodegenError::FunctionNotFound(name.clone()))?;
            let fn_addr = fn_builder.ins().func_addr(types::I64, *bench_fn_ref);

            // Get name string pointer (raw char*)
            let name_gv = string_globals.get(name)
                .ok_or_else(|| CodegenError::FunctionNotFound(
                    format!("string global for benchmark name '{}'", name)
                ))?;
            let name_ptr = fn_builder.ins().global_value(types::I64, *name_gv);

            // Call rask_bench_run(fn_addr, name_ptr)
            fn_builder.ins().call(*bench_run_ref, &[fn_addr, name_ptr]);
        }

        fn_builder.ins().return_(&[]);
        fn_builder.finalize();

        self.define_function_body(main_id)
            .map_err(|e| CodegenError::CraneliftError(format!("{:?}", e)))?;

        Ok(())
    }

    /// Generate a test runner entry point (`rask_main`).
    ///
    /// For each test, calls `rask_test_run(fn_addr, name_ptr)` which returns
    /// 0 on pass, 1 on fail. Accumulates failures and calls `rask_exit(1)` if
    /// any test failed.
    pub fn gen_test_runner(
        &mut self,
        tests: &[(String, rask_mir::FuncId)],
        const_inits: &[rask_mir::FuncId],
    ) -> CodegenResult<()> {
        use cranelift::prelude::*;

        // Register test name strings as data
        for (name, _) in tests {
            self.register_string(name)?;
        }

        // Declare rask_main (the entry point)
        let sig = self.module.make_signature(); // void -> void
        let main_id = self.module
            .declare_function("rask_main", Linkage::Export, &sig)
            .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;

        self.ctx.clear();
        self.ctx.func.signature = sig.clone();

        // Import all functions into this function's namespace
        let func_refs = self.import_functions();

        // Import string data globals
        let mut string_globals: HashMap<String, GlobalValue> = HashMap::new();
        for (content, data_id) in &self.string_data {
            let gv = self.module.declare_data_in_func(*data_id, &mut self.ctx.func);
            string_globals.insert(content.clone(), gv);
        }

        // Build the runner function body
        let mut fn_builder_ctx = cranelift::prelude::FunctionBuilderContext::new();
        let mut fn_builder = cranelift::prelude::FunctionBuilder::new(
            &mut self.ctx.func, &mut fn_builder_ctx,
        );

        let entry_block = fn_builder.create_block();
        fn_builder.switch_to_block(entry_block);
        fn_builder.seal_block(entry_block);

        // Sim starts here, so the constants below are built inside it.
        let start_ref = func_refs.get("rask_test_start")
            .ok_or_else(|| CodegenError::FunctionNotFound("rask_test_start".to_string()))?;
        fn_builder.ins().call(*start_ref, &[]);

        Self::emit_const_inits(&mut fn_builder, &func_refs, const_inits);

        let test_run_ref = func_refs.get("rask_test_run")
            .ok_or_else(|| CodegenError::FunctionNotFound("rask_test_run".to_string()))?;
        let exit_ref = func_refs.get("rask_exit")
            .ok_or_else(|| CodegenError::FunctionNotFound("rask_exit".to_string()))?;

        // Track total failures
        let mut failures = fn_builder.ins().iconst(types::I64, 0);

        for (name, func) in tests {
            let test_fn_ref = func_refs.funcs.get(func)
                .ok_or_else(|| CodegenError::FunctionNotFound(name.clone()))?;
            let fn_addr = fn_builder.ins().func_addr(types::I64, *test_fn_ref);

            let name_gv = string_globals.get(name)
                .ok_or_else(|| CodegenError::FunctionNotFound(
                    format!("string global for test name '{}'", name)
                ))?;
            let name_ptr = fn_builder.ins().global_value(types::I64, *name_gv);

            // rask_test_run returns i32: 0=pass, 1=fail
            let call = fn_builder.ins().call(*test_run_ref, &[fn_addr, name_ptr]);
            let result = fn_builder.inst_results(call)[0];
            let result_i64 = fn_builder.ins().sextend(types::I64, result);
            failures = fn_builder.ins().iadd(failures, result_i64);
        }

        // If failures > 0, exit(1)
        let zero = fn_builder.ins().iconst(types::I64, 0);
        let has_failures = fn_builder.ins().icmp(IntCC::NotEqual, failures, zero);

        let fail_block = fn_builder.create_block();
        let ok_block = fn_builder.create_block();

        fn_builder.ins().brif(has_failures, fail_block, &[], ok_block, &[]);

        fn_builder.switch_to_block(fail_block);
        fn_builder.seal_block(fail_block);
        let one = fn_builder.ins().iconst(types::I64, 1);
        fn_builder.ins().call(*exit_ref, &[one]);
        fn_builder.ins().return_(&[]);

        fn_builder.switch_to_block(ok_block);
        fn_builder.seal_block(ok_block);
        fn_builder.ins().return_(&[]);

        fn_builder.finalize();

        self.define_function_body(main_id)
            .map_err(|e| CodegenError::CraneliftError(format!("{:?}", e)))?;

        Ok(())
    }

    /// Generate the claim runner entry point (`rask_main`, type.claims).
    ///
    /// Each claim's case function builds one input and calls the claim;
    /// `rask_claim_run` calls it once per input. Exits 1 if any claim failed.
    pub fn gen_claim_runner(
        &mut self,
        claims: &[(&crate::ClaimRun, rask_mir::FuncId)],
        const_inits: &[rask_mir::FuncId],
    ) -> CodegenResult<()> {
        use cranelift::prelude::*;

        for (c, _) in claims {
            self.register_string(&c.name)?;
        }

        let sig = self.module.make_signature();
        let main_id = self.module
            .declare_function("rask_main", Linkage::Export, &sig)
            .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;

        self.ctx.clear();
        self.ctx.func.signature = sig.clone();

        let func_refs = self.import_functions();
        let mut string_globals: HashMap<String, GlobalValue> = HashMap::new();
        for (content, data_id) in &self.string_data {
            let gv = self.module.declare_data_in_func(*data_id, &mut self.ctx.func);
            string_globals.insert(content.clone(), gv);
        }

        let mut fn_builder_ctx = cranelift::prelude::FunctionBuilderContext::new();
        let mut fn_builder = cranelift::prelude::FunctionBuilder::new(
            &mut self.ctx.func, &mut fn_builder_ctx,
        );
        let entry_block = fn_builder.create_block();
        fn_builder.switch_to_block(entry_block);
        fn_builder.seal_block(entry_block);

        let lookup = |name: &str| {
            func_refs.get(name).copied().ok_or_else(|| CodegenError::FunctionNotFound(name.to_string()))
        };
        // Sim starts first, so the constants are built in the world the claims run in.
        fn_builder.ins().call(lookup("rask_claim_start")?, &[]);
        Self::emit_const_inits(&mut fn_builder, &func_refs, const_inits);

        let run_ref = lookup("rask_claim_run")?;
        let exit_ref = lookup("rask_exit")?;
        let mut failures = fn_builder.ins().iconst(types::I64, 0);
        for (c, func) in claims {
            let claim_ref = func_refs.funcs.get(func).copied()
                .ok_or_else(|| CodegenError::FunctionNotFound(c.name.clone()))?;
            let fn_addr = fn_builder.ins().func_addr(types::I64, claim_ref);
            let name_gv = string_globals.get(&c.name).ok_or_else(|| {
                CodegenError::FunctionNotFound(format!("string global for claim '{}'", c.name))
            })?;
            let name_ptr = fn_builder.ins().global_value(types::I64, *name_gv);
            let seed = fn_builder.ins().iconst(types::I64, c.seed as i64);
            let budget = fn_builder.ins().iconst(types::I64, c.budget);
            let call = fn_builder.ins().call(run_ref, &[fn_addr, name_ptr, seed, budget]);
            let failed = fn_builder.inst_results(call)[0];
            failures = fn_builder.ins().iadd(failures, failed);
        }

        let zero = fn_builder.ins().iconst(types::I64, 0);
        let any_failed = fn_builder.ins().icmp(IntCC::NotEqual, failures, zero);
        let fail_block = fn_builder.create_block();
        let ok_block = fn_builder.create_block();
        fn_builder.ins().brif(any_failed, fail_block, &[], ok_block, &[]);
        fn_builder.switch_to_block(fail_block);
        fn_builder.seal_block(fail_block);
        let one = fn_builder.ins().iconst(types::I64, 1);
        fn_builder.ins().call(exit_ref, &[one]);
        fn_builder.ins().return_(&[]);
        fn_builder.switch_to_block(ok_block);
        fn_builder.seal_block(ok_block);
        fn_builder.ins().return_(&[]);
        fn_builder.finalize();

        self.define_function_body(main_id)
            .map_err(|e| CodegenError::CraneliftError(format!("{:?}", e)))?;
        Ok(())
    }

    /// A generator that keeps each function's IR rather than compiling it,
    /// for `finish_interp`.
    pub fn new_for_interp(profile: Profile) -> CodegenResult<Self> {
        let mut gen = Self::new(profile)?;
        gen.capture = Some(Capture::default());
        Ok(gen)
    }

    pub(crate) fn define_function_body(
        &mut self,
        id: cranelift_module::FuncId,
    ) -> cranelift_module::ModuleResult<()> {
        if let Some(capture) = &mut self.capture {
            capture.functions.insert(id, self.ctx.func.clone());
            return Ok(());
        }
        self.module.define_function(id, &mut self.ctx).map(|_| ())
    }

    fn define_data_body(
        &mut self,
        id: cranelift_module::DataId,
        desc: &DataDescription,
    ) -> cranelift_module::ModuleResult<()> {
        if let Some(capture) = &mut self.capture {
            capture.data.insert(id, desc.clone());
            return Ok(());
        }
        self.module.define_data(id, desc)
    }

    /// Every declared function and data object, with the IR or bytes of the
    /// ones this program defines. Only for a generator from `new_for_interp`.
    pub fn finish_interp(mut self) -> CodegenResult<crate::ClifProgram> {
        self.define_origin_files()?;
        let mut capture = self.capture.take().ok_or_else(|| {
            CodegenError::CraneliftError("finish_interp on a compiling generator".to_string())
        })?;
        let decls = self.module.declarations();
        let functions = decls
            .get_functions()
            .map(|(id, decl)| crate::ClifFunction {
                name: decl.linkage_name(id).into_owned(),
                linkage: decl.linkage,
                signature: decl.signature.clone(),
                body: capture.functions.remove(&id),
                places: capture.places.remove(&id).unwrap_or_default(),
                inlined: capture.inlined.remove(&id).unwrap_or_default(),
            })
            .collect();
        let data = decls
            .get_data_objects()
            .map(|(id, decl)| crate::ClifData {
                name: decl.linkage_name(id).into_owned(),
                linkage: decl.linkage,
                writable: decl.writable,
                tls: decl.tls,
                body: capture.data.remove(&id),
            })
            .collect();
        Ok(crate::ClifProgram { functions, data, sources: std::mem::take(&mut self.sources) })
    }

    /// Emit the final object file. Consumes self because finish() takes ownership.
    pub fn emit_object(mut self, path: &str) -> CodegenResult<()> {
        self.define_origin_files()?;
        let mut product = self.module.finish();

        // Mach-O objects say which platform they were built for, in an
        // LC_BUILD_VERSION load command. Ours carried none, so ld64 guessed on
        // every single macOS compile:
        //
        //   ld: warning: no platform load command found in 'rask_hello.o',
        //       assuming: macOS
        //
        // It guessed right, and a warning on every build is still a warning on
        // every build. arm64 macOS starts at 11.0; x86_64 goes back further,
        // and picking 11.0 there would refuse to run on a Mac that works.
        if product.object.format() == object::BinaryFormat::MachO {
            let minos = match product.object.architecture() {
                object::Architecture::Aarch64 => 11 << 16, // 11.0.0
                _ => (10 << 16) | (12 << 8),               // 10.12.0
            };
            let mut version = object::write::MachOBuildVersion::default();
            version.platform = object::macho::PLATFORM_MACOS;
            version.minos = minos;
            version.sdk = minos;
            product.object.set_macho_build_version(version);
        }

        if self.profile.debug_info {
            let resolved = crate::debug_info::resolve_debug_info(
                &self.debug_srclocs, &product,
            );
            crate::debug_info::emit_dwarf(&mut product.object, &resolved, &self.sources)?;
        }

        let bytes = product.emit()
            .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;

        std::fs::write(path, bytes)
            .map_err(|e| CodegenError::CraneliftError(e.to_string()))?;

        Ok(())
    }
}

impl crate::Backend for CodeGenerator {
    fn declare_runtime_functions(&mut self) -> CodegenResult<()> {
        self.declare_runtime_functions()
    }

    fn declare_stdlib_functions(&mut self) -> CodegenResult<()> {
        self.declare_stdlib_functions()
    }

    fn declare_extern_functions(
        &mut self,
        extern_decls: &[crate::ExternFuncSig],
        layouts: &[StructLayout],
    ) -> CodegenResult<()> {
        self.declare_extern_functions(extern_decls, layouts)
    }

    fn declare_functions(&mut self, mono: &MonoProgram, mir_functions: &[MirFunction]) -> CodegenResult<()> {
        self.declare_functions(mono, mir_functions)
    }

    fn register_strings(&mut self, mir_functions: &[MirFunction]) -> CodegenResult<()> {
        self.register_strings(mir_functions)
    }

    fn register_comptime_globals(
        &mut self,
        globals: &std::collections::HashMap<String, rask_mir::ComptimeGlobalMeta>,
    ) -> CodegenResult<()> {
        self.register_comptime_globals(globals)
    }

    fn register_const_slots(&mut self, mir_functions: &[MirFunction]) -> CodegenResult<()> {
        self.register_const_slots(mir_functions)
    }

    fn register_vtables(&mut self, vtables: &[crate::vtable::VTableInfo]) -> CodegenResult<()> {
        self.register_vtables(vtables)
    }

    fn gen_function(&mut self, mir_fn: &MirFunction) -> CodegenResult<()> {
        self.gen_function(mir_fn)
    }

    fn gen_benchmark_runner(
        &mut self,
        benchmarks: &[(String, rask_mir::FuncId)],
        const_inits: &[rask_mir::FuncId],
    ) -> CodegenResult<()> {
        self.gen_benchmark_runner(benchmarks, const_inits)
    }

    fn gen_test_runner(
        &mut self,
        tests: &[(String, rask_mir::FuncId)],
        const_inits: &[rask_mir::FuncId],
    ) -> CodegenResult<()> {
        self.gen_test_runner(tests, const_inits)
    }

    fn gen_claim_runner(
        &mut self,
        claims: &[(&crate::ClaimRun, rask_mir::FuncId)],
        const_inits: &[rask_mir::FuncId],
    ) -> CodegenResult<()> {
        self.gen_claim_runner(claims, const_inits)
    }

    fn emit_object(self: Box<Self>, path: &str) -> CodegenResult<()> {
        // Unbox to call the owned-self method
        (*self).emit_object(path)
    }
}

/// One descriptor per distinct `Heap<T>` payload a release can meet: every
/// one a struct or variant field holds, at any wrapping (`Heap<Node>?`), and
/// every one a local of `mir_fn` holds. The release walk asks for the list by
/// its contents, so it has to already be data.
fn collect_heap_descriptors(mir_fn: &MirFunction, shapes: crate::elem_offsets::Shapes<'_>) -> Vec<Vec<i32>> {
    let fields = shapes.fields;
    let mut payloads = Vec::new();
    let all = fields
        .structs
        .iter()
        .flatten()
        .chain(fields.variants.iter().flatten().flatten())
        .chain(mir_fn.locals.iter().chain(mir_fn.params.iter()).map(|l| &l.ty));
    for ty in all {
        crate::elem_offsets::heap_payloads(ty, &mut payloads);
    }
    let mut out: Vec<Vec<i32>> = Vec::new();
    for payload in payloads {
        if let Some(d) = crate::elem_offsets::heap_block_descriptor(payload, shapes) {
            if !d.is_empty() && !out.contains(&d) {
                out.push(d);
            }
        }
    }
    out
}

/// The offset lists this function's container constructors will ask for, from
/// the element types lowering wrote on them. Collected up front because the
/// data objects have to exist before any function body references one.
fn collect_element_offsets(
    mir_fn: &MirFunction,
    shapes: crate::elem_offsets::Shapes<'_>,
) -> Vec<Vec<i32>> {
    let mut lists = Vec::new();
    for block in &mir_fn.blocks {
        for stmt in &block.statements {
            // A retained aggregate walks the list its type would describe a
            // container element by.
            if let rask_mir::MirStmtKind::RcIncContents { local, .. } = &stmt.kind {
                let ty = mir_fn
                    .locals
                    .iter()
                    .chain(mir_fn.params.iter())
                    .find(|l| l.id == *local)
                    .map(|l| l.ty.clone());
                if let Some(offs) = ty.and_then(|t| crate::elem_offsets::owned_offsets(&t, shapes)) {
                    lists.push(offs);
                }
                continue;
            }
            if let rask_mir::MirStmtKind::ClosureCreate { captures, .. } = &stmt.kind {
                if let Some(offs) = crate::elem_offsets::env_owned_offsets(captures, shapes) {
                    lists.push(offs);
                }
                continue;
            }
            let rask_mir::MirStmtKind::Call { args, .. } = &stmt.kind else { continue };
            for arg in args {
                let offsets = match arg {
                    rask_mir::MirOperand::Constant(rask_mir::MirConst::Elem(ty)) => {
                        crate::elem_offsets::container_elem_offsets(ty, shapes)
                    }
                    rask_mir::MirOperand::Constant(rask_mir::MirConst::CaptureSlot(ty)) => {
                        crate::elem_offsets::capture_slot_offsets(ty, shapes)
                    }
                    _ => continue,
                };
                if let Some(offs) = offsets {
                    lists.push(offs);
                }
            }
        }
    }
    lists
}

/// The Cranelift type one register's worth of a C struct argument travels as.
pub(crate) fn piece_type(kind: rask_mir::c_call::PieceKind) -> cranelift_codegen::ir::Type {
    use rask_mir::c_call::PieceKind;
    match kind {
        PieceKind::Int => types::I64,
        PieceKind::Vector | PieceKind::F64 => types::F64,
        PieceKind::F32 => types::F32,
    }
}

/// The object symbol of a program function C doesn't call by name. The `.`
/// keeps it out of C's namespace.
pub fn program_fn_symbol(name: &str) -> String {
    format!("rask_fn.{name}")
}

/// The program function behind an object symbol: `program_fn_symbol`
/// undone, or the symbol itself for one C calls by name.
pub fn program_fn_name(symbol: &str) -> &str {
    symbol.strip_prefix("rask_fn.").unwrap_or(symbol)
}

fn cranelift_opt_level(opt: OptLevel) -> &'static str {
    match opt {
        OptLevel::None => "none",
        OptLevel::Speed => "speed",
        OptLevel::Size => "speed_and_size",
    }
}
