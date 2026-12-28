// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Rask code generator — MIR → native code via Cranelift.

mod c_entry;
mod c_header;
mod types;
mod builder;
mod slot;
pub mod closures;
mod debug_info;
pub mod dispatch;
pub mod drop_fields;
mod elem_offsets;
pub mod layouts;
mod module;
pub mod targets;
mod tests;
pub mod vtable;

pub use builder::arithmetic_fault;
pub use module::{program_fn_name, program_fn_symbol, CodeGenerator};

/// An arithmetic check that fired (`arithmetic_fault`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArithmeticFault {
    Overflow,
    DivisionByZero,
}

use std::collections::HashMap;
use std::error::Error;
use std::fmt;

use rask_mir::MirFunction;
use rask_mono::MonoProgram;

/// Controls safety checks and optimization level.
/// Debug: all runtime checks (null, pool_id, occupied, bounds, generation).
/// Release: only bounds + generation checks, inlined in codegen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildMode {
    Debug,
    Release,
}

/// Extern function signature for codegen declaration.
/// Decoupled from AST — callers convert from their own representation.
#[derive(Debug, Clone)]
pub struct ExternFuncSig {
    pub name: String,
    /// The symbol to link to, when it isn't `name`: a header's inline
    /// function is reached through a wrapper (struct.c-interop/IN2).
    pub link_name: Option<String>,
    /// The checker's types for the parameters and the result: what the
    /// C ABI classifier lays a struct argument out by.
    pub param_types: Vec<rask_types::Type>,
    pub ret_ty: Option<rask_types::Type>,
}

/// A program as Cranelift IR, for the interpreter (`rask-miri`): what native
/// compiles, kept uncompiled. Indexed by `FuncId` and `DataId`, whose
/// numbers are what the IR's external names refer to.
pub struct ClifProgram {
    pub functions: Vec<ClifFunction>,
    pub data: Vec<ClifData>,
    /// The user's source files, so a place can be named by file and line.
    pub sources: rask_ast::SourceMap,
}

pub struct ClifFunction {
    pub name: String,
    pub linkage: cranelift_module::Linkage,
    pub signature: cranelift_codegen::ir::Signature,
    /// None for an import: a runtime or C function.
    pub body: Option<cranelift_codegen::ir::Function>,
    /// Where the body's instructions came from: `SourceLoc` `n` is
    /// `places[n - 1]`, and 0 is no place.
    pub places: Vec<rask_ast::Span>,
    /// The calls the inliner spliced into the body, so a place inside one
    /// can name the function it came from.
    pub inlined: Vec<rask_mir::InlineRegion>,
}

pub struct ClifData {
    pub name: String,
    pub linkage: cranelift_module::Linkage,
    pub writable: bool,
    pub tls: bool,
    pub body: Option<cranelift_module::DataDescription>,
}

#[derive(Debug, Clone)]
pub enum CodegenError {
    UnsupportedFeature(String),
    TypeConversionFailed(String),
    FunctionNotFound(String),
    CraneliftError(String),
    /// A `--target` name that isn't one of ours and isn't a full triple. Its
    /// own variant because the message is the whole diagnostic — wrapping it
    /// as a Cranelift error made it read like a backend failure (#1185).
    UnknownTarget(String),
}

impl fmt::Display for CodegenError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            CodegenError::UnsupportedFeature(msg) => write!(f, "Unsupported feature: {}", msg),
            CodegenError::TypeConversionFailed(msg) => write!(f, "Type conversion failed: {}", msg),
            CodegenError::FunctionNotFound(name) => write!(f, "Function not found: {}", name),
            CodegenError::CraneliftError(msg) => write!(f, "Cranelift error: {}", msg),
            CodegenError::UnknownTarget(msg) => write!(f, "{}", msg),
        }
    }
}

impl Error for CodegenError {}

pub type CodegenResult<T> = Result<T, CodegenError>;

/// Backend abstraction — implemented by Cranelift today, LLVM in the future.
///
/// Covers the full lifecycle: declare functions/data → generate IR → emit object.
/// Constructors are backend-specific (different config), so not part of the interface.
/// One claim for the claim runner (type.claims): its name, the generated case
/// function that builds an input and calls it, the seed its inputs come from,
/// and its per-input step budget.
#[derive(Debug, Clone)]
pub struct ClaimRun {
    pub name: String,
    pub fn_name: String,
    pub seed: u64,
    pub budget: i64,
}

pub trait Backend {
    /// Declare C runtime functions (rask_alloc, rask_free, print helpers, etc.).
    fn declare_runtime_functions(&mut self) -> CodegenResult<()>;

    /// Declare stdlib dispatch functions (Vec_push, Map_get, etc.).
    fn declare_stdlib_functions(&mut self) -> CodegenResult<()>;

    /// Declare extern "C" functions from user code.
    fn declare_extern_functions(
        &mut self,
        extern_decls: &[ExternFuncSig],
        layouts: &[rask_layout::StructLayout],
    ) -> CodegenResult<()>;

    /// Declare all MIR functions (signatures only — no codegen yet).
    fn declare_functions(&mut self, mono: &MonoProgram, mir_functions: &[MirFunction]) -> CodegenResult<()>;

    /// Register string literals for data sections.
    fn register_strings(&mut self, mir_functions: &[MirFunction]) -> CodegenResult<()>;

    /// Register compile-time evaluated globals.
    fn register_comptime_globals(
        &mut self,
        globals: &HashMap<String, rask_mir::ComptimeGlobalMeta>,
    ) -> CodegenResult<()>;

    /// Register writable slots for module-level consts.
    fn register_const_slots(&mut self, mir_functions: &[MirFunction]) -> CodegenResult<()>;

    /// Register vtable data for interface objects.
    fn register_vtables(&mut self, vtables: &[vtable::VTableInfo]) -> CodegenResult<()>;

    /// Generate native code for one MIR function.
    fn gen_function(&mut self, mir_fn: &MirFunction) -> CodegenResult<()>;

    /// Generate benchmark runner entry point.
    ///
    /// `const_inits` are the module-level constants' init thunks in
    /// declaration order; the runner runs each before the first benchmark,
    /// the same as a normal `main`.
    fn gen_benchmark_runner(
        &mut self,
        benchmarks: &[(String, rask_mir::FuncId)],
        const_inits: &[rask_mir::FuncId],
    ) -> CodegenResult<()>;

    /// Generate test runner entry point. See `gen_benchmark_runner` for
    /// `const_inits`.
    fn gen_test_runner(
        &mut self,
        tests: &[(String, rask_mir::FuncId)],
        const_inits: &[rask_mir::FuncId],
    ) -> CodegenResult<()>;

    /// Generate the claim runner entry point (type.claims).
    fn gen_claim_runner(
        &mut self,
        claims: &[(&ClaimRun, rask_mir::FuncId)],
        const_inits: &[rask_mir::FuncId],
    ) -> CodegenResult<()>;

    /// Emit the compiled code as an object file.
    fn emit_object(self: Box<Self>, path: &str) -> CodegenResult<()>;
}
