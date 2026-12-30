// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Rask code the toolchain calls: a checked package built for `rask-miri`
//! and loaded into this process, so its functions can be called like
//! library functions. The manifest loader and build scripts run this way.
//!
//! The package is built the way a comptime program is (`Roots::Comptime`,
//! at the host's width), with the named functions as its entries instead of
//! a `main`. With no `main` to run them, `build` runs the module consts'
//! initializers itself, in declaration order and with a running program's
//! reach, as `main` would on entry. Some need it: the stdlib's terminal
//! colour mode is an atomic.

use rask_ast::decl::DeclKind;
use rask_miri::{Allowed, Limits, Stop};

use crate::emit::{BackEnd, Entry};
use crate::CheckResult;

/// Interpreted frames deep a call may go.
const MAX_DEPTH: usize = 1024;

/// What a call may do outside the program.
#[derive(Clone, Copy)]
pub enum Reach {
    /// What comptime code may: strings, collections, math. Printing does
    /// nothing; files, clocks, threads and the OS stop the call.
    Pure,
    /// Anything a running program may.
    World,
}

/// A package loaded for calls.
#[derive(Clone, Copy)]
pub struct Callable {
    program: &'static rask_miri::Program,
    reach: Reach,
}

impl Callable {
    /// Build `result` with `entries`, functions it declares, as the roots,
    /// to run with `reach`. The program stays loaded for the life of the
    /// process, and so do its consts.
    pub fn build(result: &CheckResult, entries: &[&str], reach: Reach) -> Result<Callable, String> {
        let mut decls = crate::program_decls(&result.decls, Some(&result.typed));
        decls.retain(|d| !matches!(d.kind, DeclKind::Test(_) | DeclKind::Benchmark(_)));
        for d in &mut decls {
            if let DeclKind::Fn(f) = &mut d.kind {
                f.attrs.retain(|a| !a.is(rask_mono::RUNNER_ENTRY));
                if entries.contains(&f.name.as_str()) {
                    f.attrs.push(crate::runners::entry_marker());
                }
            }
        }
        crate::write_back_inferred_params(&mut decls, &result.typed);
        let modules = crate::builtin_modules(&result.decls);
        let mono = rask_mono::monomorphize(&result.typed, &decls, modules.clone(), rask_mono::Roots::Comptime)
            .map_err(|e| crate::mono_error_diagnostic(&e, &result.typed).message)?;
        let folded = rask_mir::Folded::default();
        let sources = crate::source_map(&result.source_files);
        let input = BackEnd { mono: &mono, typed: &result.typed, decls: &decls, folded: &folded, package_modules: &modules, sources: &sources };
        let (interp, emitted) = crate::emit::emit_interp(&input, &Entry::Comptime, &rask_ast::Profile::debug());
        let mut errors: Vec<String> = emitted
            .diagnostics
            .iter()
            .filter(|d| d.severity == rask_diagnostics::Severity::Error)
            .map(|d| d.message.clone())
            .collect();
        errors.extend(emitted.errors);
        let interp = match interp {
            Some(i) if errors.is_empty() => i,
            _ => return Err(errors.join("; ")),
        };
        let program = rask_miri::load(interp.program, &[]).map_err(|e| e.to_string())?;
        let mut seen = std::collections::HashSet::new();
        for d in &decls {
            if let DeclKind::Const(c) = &d.kind {
                let key = rask_mir::lower::const_key(&result.typed.link_symbols, d, c);
                if interp.const_slots.contains_key(&key) && seen.insert(key.clone()) {
                    let init = rask_codegen::program_fn_symbol(&rask_mir::lower::const_init_fn_name(&key));
                    Callable { program, reach: Reach::World }
                        .with_limits(|limits| rask_miri::call_comptime(program, &init, limits))
                        .map_err(|e| format!("const `{}` {e}", c.name))?;
                }
            }
        }
        Ok(Callable { program, reach })
    }

    /// Call `name(args…)`, a function from strings to a string.
    pub fn call(&self, name: &str, args: &[&str]) -> Result<String, String> {
        let symbol = rask_codegen::program_fn_symbol(name);
        self.with_limits(|limits| rask_miri::call_strings(self.program, &symbol, args, limits))
    }

    fn with_limits<T>(&self, f: impl FnOnce(&Limits<'_>) -> Result<T, Stop>) -> Result<T, String> {
        let allow: &dyn Fn(&str) -> Allowed = match self.reach {
            Reach::Pure => &crate::comptime_miri::allowed,
            Reach::World => &|_| Allowed::Call,
        };
        f(&Limits { quota: usize::MAX, max_depth: MAX_DEPTH, allow }).map_err(|stop| match stop {
            Stop::Panic { message, trace, .. } => match trace.first() {
                Some(f) => format!("panicked in `{}`: {message}", f.function),
                None => format!("panicked: {message}"),
            },
            Stop::Quota(_) => "ran past its branch limit".to_string(),
            Stop::Depth(d) => format!("recursed deeper than {d} calls"),
            Stop::Forbidden(symbol) => format!("reached `{symbol}`, which it may not call"),
            Stop::Fault(what) => what,
        })
    }
}
