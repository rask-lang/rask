// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Emitting an object file through `rask_compiler::emit`, with its MIR
//! diagnostics printed.

use rask_ast::Profile;
use rask_compiler::emit::{BackEnd, Entry};
use rask_diagnostics::formatter::DiagnosticFormatter;

/// Compile to `obj_path`, printing the MIR analyses' diagnostics. On failure
/// the errors that aren't diagnostics come back for the caller to report.
pub fn emit_object(
    input: &BackEnd,
    entry: &Entry,
    target: Option<&str>,
    profile: &Profile,
    obj_path: &str,
) -> Result<(), Vec<String>> {
    let emitted = rask_compiler::emit::emit(input, entry, target, profile, obj_path);
    if !emitted.diagnostics.is_empty() {
        let fmt = DiagnosticFormatter::new("").with_sources(input.sources);
        for d in &emitted.diagnostics {
            eprintln!("{}", fmt.format(d));
        }
    }
    if emitted.succeeded() {
        return Ok(());
    }
    if emitted.errors.is_empty() {
        return Err(vec!["aborting due to MIR analysis errors".to_string()]);
    }
    Err(emitted.errors)
}

/// Lower to Cranelift IR and load it into the interpreter, printing the MIR
/// analyses' diagnostics. On failure the errors that aren't diagnostics come
/// back.
pub fn interp_program(input: &BackEnd, entry: &Entry, profile: &Profile) -> Result<&'static rask_miri::Program, Vec<String>> {
    let (program, emitted) = rask_compiler::emit::emit_interp(input, entry, profile);
    if !emitted.diagnostics.is_empty() {
        let fmt = DiagnosticFormatter::new("").with_sources(input.sources);
        for d in &emitted.diagnostics {
            eprintln!("{}", fmt.format(d));
        }
    }
    let program = match program {
        Some(p) if emitted.succeeded() => p,
        _ if emitted.errors.is_empty() => return Err(vec!["aborting due to MIR analysis errors".to_string()]),
        _ => return Err(emitted.errors),
    };
    let interp = |e: rask_miri::LoadError| vec![format!("interpreter: {e}")];
    if program.c_companions.is_empty() {
        return rask_miri::load(program.program, &[]).map_err(interp);
    }
    // The library is unlinked once loaded: the mapping outlives the file.
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let lib = std::env::temp_dir().join(format!("rask_miri_{}_{n}.so", std::process::id()));
    super::link::shared_companions(&program.c_companions, &lib).map_err(|e| vec![e])?;
    let loaded = rask_miri::load(program.program, &[lib.as_path()]).map_err(interp);
    let _ = std::fs::remove_file(&lib);
    loaded
}
