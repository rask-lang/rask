// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Compiler driver — single source of truth for the compilation pipeline.
//!
//! Every CLI command, LSP analysis, and test should go through this crate
//! instead of calling rask-lexer/parser/resolve/types/ownership directly.
//! This eliminates pipeline duplication and the divergence bugs it causes.
//!
//! # Error accumulation
//!
//! The pipeline accumulates errors across stages rather than bailing at the
//! first failure:
//!
//! - **Lex errors** don't stop parsing (parser handles partial tokens).
//! - **Desugar errors** don't stop resolution.
//! - **Type errors** are collected via `rask_check::typecheck`, which
//!   returns a partial TypedProgram. Ownership + effect stages still run on
//!   that partial program so users see type errors, ownership errors, and
//!   effect warnings in a single pipeline pass.
//! - **Resolve errors** are currently blocking (no partial ResolvedProgram).
//!   Lenient resolve is future work.
//!
//! # Known divergence
//!
//! `rask build` (in rask-cli's `build.rs`) does NOT yet use this driver.
//! Converting it exposed a pre-existing stdlib dispatch issue (Option/Result
//! being registered both as resolver builtins and as stdlib enum decls)
//! that requires separate work in rask-resolve or rask-stdlib. Until then,
//! `build.rs` keeps its own inline pipeline with filtered stdlib decls.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rask_ast::decl::{Decl, DeclKind};
use rask_ast::Span;
use rask_diagnostics::{mark_stage, Diagnostic, Severity, ToDiagnostic};

pub mod emit;
pub mod c_import;
mod embed;
pub mod c_macros;
mod variadic;
pub mod package_scope;
pub mod runners;
#[cfg(target_arch = "wasm32")]
mod comptime_aggregate;
#[cfg(target_arch = "wasm32")]
mod comptime_ast;
mod comptime_eval;
#[cfg(not(target_arch = "wasm32"))]
mod callable;
#[cfg(not(target_arch = "wasm32"))]
pub use callable::{Callable, Reach};
#[cfg(not(target_arch = "wasm32"))]
mod comptime_miri;
#[cfg(not(target_arch = "wasm32"))]
mod comptime_read;

// Re-export key types so callers don't need direct deps on pipeline crates.
mod cfg;
pub use cfg::{apply_cfg, CfgConfig, CfgFolds};
pub use rask_effects::{EffectMap, EffectWarning};
pub use rask_mir::{ComptimeGlobalMeta, Folded};
pub use rask_mono::MonoProgram;
pub use rask_resolve::{PackageId, PackageRegistry};
pub use rask_check::TypedProgram;
pub use rask_diagnostics::Stage;

// ============================================================================
// Core types
// ============================================================================

/// Compiler configuration. Callers build this; the driver uses it.
pub struct CompilerConfig {
    pub cfg: CfgConfig,
    /// Opt-in warnings the command line turned on (`--warn blocking_print`).
    pub warn: Vec<String>,
    /// The root package is a claims package, so it may declare claims
    /// (type.claims/CL2). Nothing else may.
    pub claims: bool,
}

impl CompilerConfig {
    /// A config for `cfg` with no opt-in warnings turned on.
    pub fn new(cfg: CfgConfig) -> Self {
        Self { cfg, warn: Vec::new(), claims: false }
    }

    /// For compiling a package's claims (type.claims).
    pub fn with_claims(mut self) -> Self {
        self.claims = true;
        self
    }
}

/// E0951: a claim anywhere but a claims package (type.claims/CL2).
fn misplaced_claims(decls: &[Decl]) -> Vec<Diagnostic> {
    decls
        .iter()
        .filter_map(|d| match &d.kind {
            DeclKind::Fn(f) if f.attrs.iter().any(|a| a.is("claim")) => Some(
                Diagnostic::error(format!("claim `{}` is outside a claims file", f.name))
                    .with_code("E0951")
                    .with_primary(f.span, "a claim can only be declared in a claims source")
                    .with_help(
                        "move it to `claims.rk` beside the package's sources and import the package there, \
                         or to a file a package lists under `[claims]` in its rask.toml",
                    ),
            ),
            _ => None,
        })
        .collect()
}

/// The build module is a build script's (struct.build/BL4): `BuildContext` only
/// means something while `rask build` runs `build.rk`. Imported anywhere
/// else it type-checked, and then native codegen found no body for its
/// methods and the interpreter said it was used outside a build script.
fn build_module_outside_build_script(decls: &[Decl]) -> Vec<Diagnostic> {
    // `import build.{A, B}` is a declaration per name; one error per import.
    let mut seen = std::collections::HashSet::new();
    decls
        .iter()
        .filter(|d| seen.insert(d.span))
        .filter_map(|d| match &d.kind {
            DeclKind::Import(i) if i.path.first().is_some_and(|m| m == "build") => Some(
                Diagnostic::error("the `build` module is only for build scripts".to_string())
                    .with_code("E0955")
                    .with_primary(d.span, "imported outside `build.rk`")
                    .with_help(
                        "move the code that needs it into the package's `build.rk`; \
                         a build script has `BuildContext` in scope without importing it",
                    ),
            ),
            _ => None,
        })
        .collect()
}

/// A discovered package context for multi-file compilation.
pub struct PackageContext {
    pub registry: PackageRegistry,
    pub root_id: PackageId,
    /// The package whose manifest is the project's: its `allow` lists grant
    /// dependencies their capabilities, and it is restricted by none. The
    /// root, except under `--claims`, where the root is the claims package
    /// and this is the package under test.
    pub project: PackageId,
    /// All declarations from the root package (all files combined).
    pub all_decls: Vec<Decl>,
}

/// Result of the frontend pipeline (through ownership + effects).
pub struct CheckResult {
    pub typed: TypedProgram,
    pub decls: Vec<Decl>,
    /// Packages bound by name on the interpreter: the stdlib modules a single
    /// file imports, and a project's other packages, whose members are
    /// reached through references already rewritten to qualified names.
    pub package_names: Vec<String>,
    /// Each dependency's declarations, original name against the qualified one
    /// the rest of the pipeline uses. Kept so a diagnostic raised after the
    /// check can still say `libpkg.Cat` rather than `Cat_libpkg`.
    pub qualified_names: HashMap<String, HashMap<String, String>>,
    pub source_files: Vec<(PathBuf, String)>,
    pub effects: EffectMap,
    /// The direct calls effect inference followed.
    pub effect_calls: rask_effects::CallGraph,
    pub effect_warnings: Vec<EffectWarning>,
    /// Where `format(…)` was called. Desugar compiles each one into string
    /// building, so `decls` has no call left to find (std.fmt/CM5).
    pub format_calls: Vec<rask_ast::Span>,
    /// The target and features the program was checked for. Whatever runs it
    /// next has to agree, so it reads them from here.
    pub cfg: CfgConfig,
    /// The project's own packages, the root first and then its subpackages:
    /// what `rask.api` is written from (tool.describe/AF1). Empty for loose
    /// files.
    pub local_packages: Vec<LocalPackage>,
}

/// One of the project's own packages, as checked.
pub struct LocalPackage {
    pub id: rask_resolve::PackageId,
    /// How an importer outside the project names it: the root's name, then
    /// the subdirectories down to it (`parse.lexer`).
    pub path: Vec<String>,
    /// Its files, as indexes into `CheckResult::source_files`.
    pub file_ids: Vec<u16>,
    pub root_dir: PathBuf,
}

/// The root package and the local packages under it, never a dependency.
fn local_packages(registry: &rask_resolve::PackageRegistry, root: rask_resolve::PackageId) -> Vec<LocalPackage> {
    let Some(root_pkg) = registry.get(root) else { return Vec::new() };
    let mut out: Vec<LocalPackage> = registry
        .packages()
        .iter()
        .filter(|p| p.id == root || !p.is_external && p.path.starts_with(&root_pkg.path))
        .map(|p| {
            let mut path = vec![root_pkg.name.clone()];
            path.extend(p.path[root_pkg.path.len()..].iter().cloned());
            LocalPackage {
                id: p.id,
                path,
                file_ids: p.files.iter().map(|f| f.file_id).collect(),
                root_dir: p.root_dir.clone(),
            }
        })
        .collect();
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// Result of the full compilation pipeline (through monomorphization).
pub struct CompileResult {
    pub typed: TypedProgram,
    pub mono: MonoProgram,
    pub decls: Vec<Decl>,
    /// Every value computed at compile time (ctrl.comptime/CT2).
    pub folded: Folded,
    pub package_modules: HashSet<String>,
    /// Every source file, by `Span::file_id`: where a panic or an error's
    /// origin says it happened.
    pub sources: rask_ast::SourceMap,
}

/// Output of any pipeline operation.
///
/// Always contains ALL diagnostics from every stage that ran, regardless
/// of whether the pipeline succeeded. This means callers see resolve errors,
/// type errors, and ownership errors in one shot — not one category at a time.
pub struct PipelineOutput<T> {
    /// The result, if the pipeline completed without blocking errors.
    pub result: Option<T>,
    /// All diagnostics (errors + warnings) from every stage that ran.
    pub diagnostics: Vec<Diagnostic>,
    /// Source files for diagnostic display. Available even when the
    /// pipeline fails — needed to map errors to the correct file.
    pub source_files: Vec<(PathBuf, String)>,
}

impl<T> PipelineOutput<T> {
    pub fn has_errors(&self) -> bool {
        self.diagnostics.iter().any(|d| matches!(d.severity, Severity::Error))
    }

    pub fn succeeded(&self) -> bool {
        self.result.is_some()
    }

    fn fail(diagnostics: Vec<Diagnostic>) -> Self {
        Self { result: None, diagnostics, source_files: Vec::new() }
    }

    fn fail_with_sources(diagnostics: Vec<Diagnostic>, source_files: Vec<(PathBuf, String)>) -> Self {
        Self { result: None, diagnostics, source_files }
    }

    fn ok(value: T, diagnostics: Vec<Diagnostic>) -> Self {
        Self { result: Some(value), diagnostics, source_files: Vec::new() }
    }

    fn ok_with_sources(value: T, diagnostics: Vec<Diagnostic>, source_files: Vec<(PathBuf, String)>) -> Self {
        Self { result: Some(value), diagnostics, source_files }
    }
}

/// The files a program was checked from, by the `file_id` each was parsed
/// with: its position in `source_files`.
pub fn source_map(source_files: &[(PathBuf, String)]) -> rask_ast::SourceMap {
    let mut map = rask_ast::SourceMap::new();
    for (path, text) in source_files {
        map.push(path.to_string_lossy(), text.as_str());
    }
    map
}

// ============================================================================
// Package detection (moved from pipeline.rs — single implementation)
// ============================================================================

/// Detect whether a .rk file belongs to a multi-file package.
///
/// Walks up from the file's directory looking for `rask.toml` or `build.rk`, stopping at
/// `.git` or filesystem root. Returns a `PackageContext` with all parsed
/// declarations if found, `Ok(None)` outside any package, and the loader's
/// error when the package is there but doesn't load.
///
/// The error used to be dropped, which made a package with a file that
/// doesn't parse look like no package at all: `rask check <dir>` then read
/// the directory as a file and said "Is a directory", and handed a file
/// inside the package it checked that file alone.
pub fn detect_package(file_path: &str) -> Result<Option<PackageContext>, rask_resolve::PackageError> {
    detect_package_with(file_path, &HashMap::new())
}

fn detect_package_with(
    file_path: &str,
    sources: &HashMap<PathBuf, String>,
) -> Result<Option<PackageContext>, rask_resolve::PackageError> {
    let path = Path::new(file_path);
    // A directory is the package itself, not a file inside one. Taking
    // `parent()` of `app/` looked one level too far up and found whatever
    // `build.rk` happened to be above it.
    if path.is_dir() {
        // A directory inside a package (`rask check` run from `app/pa`) is
        // that package. Outside any, the directory is a zero-dependency package
        // of its own, which needs no `rask.toml` (struct.build/PK4), the way
        // `rask build` takes it. Requiring a manifest checked the package
        // `rask build` compiles as loose files, failing its imports of its own
        // sub-packages.
        let root = find_project_root(path)
            .unwrap_or_else(|| path.canonicalize().unwrap_or_else(|_| path.to_path_buf()));
        return discover_package(&root, sources);
    }
    let Some(dir) = path.parent() else { return Ok(None) };
    let file_dir = if dir.as_os_str().is_empty() {
        let Ok(cwd) = std::env::current_dir() else { return Ok(None) };
        cwd
    } else {
        dir.to_path_buf()
    };

    let Some(project_root) = find_project_root(&file_dir) else { return Ok(None) };
    discover_package(&project_root, sources)
}

/// Find the project root from a file path (public for output directory logic).
pub fn find_project_root_from(file_path: &str) -> Option<PathBuf> {
    let path = Path::new(file_path);
    let file_dir = path.parent()?;
    let file_dir = if file_dir.as_os_str().is_empty() {
        std::env::current_dir().ok()?
    } else {
        file_dir.to_path_buf()
    };
    find_project_root(&file_dir)
}

fn find_project_root(start_dir: &Path) -> Option<PathBuf> {
    let mut dir = start_dir.canonicalize().unwrap_or_else(|_| start_dir.to_path_buf());
    loop {
        if rask_resolve::package::is_package_root(&dir) {
            return Some(dir);
        }
        if dir.join(".git").exists() {
            return None;
        }
        match dir.parent() {
            Some(parent) if parent != dir => dir = parent.to_path_buf(),
            _ => return None,
        }
    }
}

fn discover_package(
    root: &Path,
    sources: &HashMap<PathBuf, String>,
) -> Result<Option<PackageContext>, rask_resolve::PackageError> {
    let mut registry = PackageRegistry::new();
    registry.use_sources(sources.clone());
    // The check path keeps every `test` block — it never strips them, the way a
    // release build does — so it needs the same dev dependencies compiling them
    // requires (struct.build/D4). Without this, `rask check` and
    // `rask test --interp` on a package with a dev dependency reported
    // `E0216: this build doesn't link it` for an import the tests legitimately
    // make, while `rask build` on the same package was fine.
    registry.include_scope("dev");
    let root_id = registry.discover(root)?;
    let Some(root_pkg) = registry.get(root_id) else { return Ok(None) };
    let all_decls: Vec<Decl> = root_pkg.all_decls().cloned().collect();
    // A `src/` layout has nothing at the root and the program in a
    // sub-package; that's still a package. Only one with no code anywhere
    // isn't.
    if registry.packages().iter().all(|p| p.all_decls().next().is_none()) {
        return Ok(None);
    }
    Ok(Some(PackageContext { registry, root_id, project: root_id, all_decls }))
}

/// A package that didn't load, as pipeline diagnostics. Each failing file
/// becomes one entry in `source_files`, and its diagnostics' spans are
/// renumbered to that entry, since the display finds a span's file by index.
fn package_error_output<T>(e: &rask_resolve::PackageError) -> PipelineOutput<T> {
    let mut out = PipelineOutput { result: None, diagnostics: Vec::new(), source_files: Vec::new() };
    collect_package_error(e, &mut out);
    out
}

fn collect_package_error<T>(e: &rask_resolve::PackageError, out: &mut PipelineOutput<T>) {
    use rask_resolve::PackageError;
    let mut push_file = |out: &mut PipelineOutput<T>, file: &PathBuf, source: &str, stage: Stage, diags: Vec<Diagnostic>| {
        let id = out.source_files.len() as u16;
        out.source_files.push((file.clone(), source.to_string()));
        for mut d in diags {
            for label in &mut d.labels {
                label.span.file_id = id;
            }
            d.stage = Some(stage);
            out.diagnostics.push(d);
        }
    };
    match e {
        PackageError::Parse { file, source, errors } => {
            push_file(out, file, source, Stage::Parse, errors.iter().map(|err| err.to_diagnostic()).collect());
        }
        PackageError::Lex { file, source, errors } => {
            push_file(out, file, source, Stage::Lex, errors.iter().map(|err| err.to_diagnostic()).collect());
        }
        PackageError::Multiple(errors) => {
            for inner in errors {
                collect_package_error(inner, out);
            }
        }
        other => {
            let mut d = Diagnostic::error(other.to_string());
            d.stage = Some(Stage::Package);
            out.diagnostics.push(d);
        }
    }
}

// ============================================================================
// check — frontend pipeline with error accumulation
// ============================================================================

/// Was this span parsed out of `stdlib/*.rk` rather than the user's program?
///
/// Re-exported so callers that render diagnostics don't each need rask-mono.
pub use rask_stdlib::is_stdlib_span;

/// The declarations the interpreter runs: the program's, plus the stdlib modules
/// that are written in Rask.
///
/// Native compiles `stdlib/*.rk` including its bodies (`compilable_decls`); the
/// interpreter used to ignore that source entirely and run hand-written Rust
/// from `rask-interp/src/stdlib/` instead. So a module written in Rask still had
/// two implementations, one per backend, and they disagreed — `Path.parent()`
/// answered `none` natively (#688) while the interpreter got it right, and the
/// rest of the Path family segfaulted. Handing the same source to both backends
/// is what makes "written in Rask" mean one implementation.
///
/// The order doesn't matter: a program type or function that shares a stdlib
/// name has its own symbol by now (#1333, #1307), so nothing here collides.
///
/// The stdlib's bodies are a fresh copy, so they get what the checker decided
/// about their nodes here (`rewrite_checked_nodes`), the way the program's
/// declarations did when they were checked. `typed` is `None` only for a build
/// script, which nothing type-checks.
pub fn program_decls(decls: &[Decl], typed: Option<&TypedProgram>) -> Vec<Decl> {
    let mut all = rask_stdlib::StubRegistry::compilable_decls();
    if let Some(typed) = typed {
        typed.rewrite_checked_nodes(&mut all);
    }
    all.extend(decls.to_vec());
    all
}

/// Check a .rk file: lex → parse → desugar → resolve → typecheck → ownership → effects.
///
/// Auto-detects package context. Accumulates errors from all stages that run,
/// so callers see everything at once instead of one error category at a time.
pub fn check_file(path: &str, config: &CompilerConfig) -> PipelineOutput<CheckResult> {
    check_file_with_sources(path, config, &HashMap::new())
}

/// `check_file`, reading the files `sources` holds (by canonical path) from
/// there rather than from disk: what a candidate edit would give, checked
/// without writing it.
pub fn check_file_with_sources(
    path: &str,
    config: &CompilerConfig,
    sources: &HashMap<PathBuf, String>,
) -> PipelineOutput<CheckResult> {
    match detect_package_with(path, sources) {
        Ok(Some(mut pkg_ctx)) => check_package(&mut pkg_ctx, config),
        Ok(None) => check_sources(&companion_group(Path::new(path)), config, sources),
        Err(e) => package_error_output(&e),
    }
}

/// The files a single-file command compiles as one unit.
///
/// `foo_test.rk` beside `foo.rk` is a companion test file (std.testing/T3): the
/// two are the same module, so the tests see its private members (T4). Compiled
/// alone the companion sees nothing at all — every name in it is `E0200
/// undefined symbol`, which is what the convention promised not to happen.
///
/// Only for loose files. Inside a package the whole package already compiles
/// together, and `foo.rk` on its own is one file as it always was.
fn companion_group(path: &Path) -> Vec<PathBuf> {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return vec![path.to_path_buf()];
    };
    let Some(base) = stem.strip_suffix("_test") else {
        return vec![path.to_path_buf()];
    };
    let module = path.with_file_name(format!("{base}.rk"));
    if module.is_file() {
        // The module first, so its diagnostics come before the test file's.
        vec![module, path.to_path_buf()]
    } else {
        vec![path.to_path_buf()]
    }
}

/// Check a set of .rk files as one compilation unit (no package context).
fn check_sources(
    paths: &[PathBuf],
    config: &CompilerConfig,
    in_hand: &HashMap<PathBuf, String>,
) -> PipelineOutput<CheckResult> {
    let mut loaded: Vec<(PathBuf, String)> = Vec::new();
    for path in paths {
        if let Some(text) = path.canonicalize().ok().and_then(|c| in_hand.get(&c)) {
            loaded.push((path.clone(), text.clone()));
            continue;
        }
        match std::fs::read_to_string(path) {
            Ok(s) => loaded.push((path.clone(), s)),
            Err(e) => {
                let mut diags = vec![Diagnostic::error(format!("reading {}: {}", path.display(), e))];
                mark_stage(&mut diags, Stage::Package);
                return PipelineOutput::fail(diags);
            }
        }
    }
    check_loaded(&loaded, config)
}

/// Check source that is already in memory, as one compilation unit.
///
/// The browser playground has no filesystem, so it hands the editor's buffer
/// straight here. Everything after reading the file is the same work `rask
/// check` does — including compiling `stdlib/*.rk` alongside the program, which
/// the playground used to skip: without it `numbers.map(…).to_vec()` came back
/// as "no method `to_vec` found for type `Sequence<i32>`", because every
/// stdlib module written in Rask was simply absent (#1177).
pub fn check_source(name: &str, source: &str, config: &CompilerConfig) -> PipelineOutput<CheckResult> {
    check_loaded(&[(PathBuf::from(name), source.to_string())], config)
}

/// The compilation unit itself, once every file has been read.
///
/// Each file gets its own `file_id` so diagnostics render against the right
/// source, and node ids chain across them so combining the declarations can't
/// produce two nodes with the same id — the same rules `rask-resolve`'s package
/// loader follows, for the same reasons.
pub fn check_loaded(
    files: &[(PathBuf, String)],
    config: &CompilerConfig,
) -> PipelineOutput<CheckResult> {
    let mut exports: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut out = check_loaded_scoped(files, config, &mut exports, None);
    package_scope::unqualify_diagnostics(&mut out.diagnostics, &exports);
    out
}

/// What a build script has in scope without writing it (struct.build/BL4).
const BUILD_SCRIPT_PRELUDE: &str =
    "import build.{BuildContext, BuildError, ProfileInfo, Target, CompileOptions, RustCrateOptions}";

/// Check a package's `build.rk` on its own, as the separate unit it is
/// (struct.build/BL1): the package's code may need what the script
/// generates, so it can't be part of this check. The build module is in
/// scope without an import (BL4).
///
/// The script is checked with [`BUILD_SCRIPT_DRIVER`] beside it, which is
/// what `rask build` calls. The driver names the script's `build`, so a
/// script without one, or with another shape, fails there; that's reported
/// as what the script lacks, not as the driver's mistake.
pub fn check_build_script(path: &Path, source: &str, config: &CompilerConfig) -> PipelineOutput<CheckResult> {
    let mut exports: HashMap<String, HashMap<String, String>> = HashMap::new();
    let driver_path = path.with_file_name("<build driver>");
    let files = [(path.to_path_buf(), source.to_string()), (driver_path, BUILD_SCRIPT_DRIVER.to_string())];
    let mut out = check_loaded_scoped(&files, config, &mut exports, Some(BUILD_SCRIPT_PRELUDE));
    package_scope::unqualify_diagnostics(&mut out.diagnostics, &exports);
    let in_driver = |d: &Diagnostic| d.primary_span().is_some_and(|s| s.file_id == 1);
    if out.diagnostics.iter().any(|d| d.severity == rask_diagnostics::Severity::Error && in_driver(d)) {
        out.diagnostics.retain(|d| !in_driver(d));
        out.diagnostics.push(
            Diagnostic::error("`build.rk` has no `func build(ctx: BuildContext) -> void or Error`")
                .with_code("E0988")
                .with_help("`rask build` calls the script's `build` with the package's context; declare it with this signature"),
        );
        mark_stage(&mut out.diagnostics, Stage::Typecheck);
        out.result = None;
    }
    out
}

/// The function `rask build` calls, checked with the script: strings in, the
/// script's record out (`BuildContext.run_script`).
pub const BUILD_SCRIPT_ENTRY: &str = "rask_build_main";

/// What the driver's arguments are, in order: the package (name, version,
/// directory), the profile (name), the enabled features (comma-joined), the
/// target and then the host (arch, os, env, triple each), and the three
/// directories (generated source, output, step cache).
const BUILD_SCRIPT_DRIVER: &str = "\
func rask_build_main(package_name: string, package_version: string, package_dir: string, profile: string, features: string, target_arch: string, target_os: string, target_env: string, target_triple: string, host_arch: string, host_os: string, host_env: string, host_triple: string, gen_dir: string, out_dir: string, step_dir: string) -> string {
    let info = ProfileInfo(name: profile, release: profile == \"release\")
    let target = Target(arch: target_arch, os: target_os, env: target_env, triple: target_triple)
    let host = Target(arch: host_arch, os: host_os, env: host_env, triple: host_triple)
    return BuildContext.run_script(build, package_name, package_version, package_dir, info, target, host, features, gen_dir, out_dir, step_dir)
}
";

/// The warnings about the program as written: W1 (unused imports) and W4
/// (unreachable code). Each is the first template round's, since a later
/// round has every `comptime for` written out: the call it iterated over
/// (`reflect.fields<T>()`) is gone, and a `return` in one copy of the body
/// makes the next copy look dead. And each reads past the `comptime if cfg.*`
/// branches this target folded away, because the source holds every target's.
struct WrittenWarnings<F: Fn(u16) -> bool> {
    folds: CfgFolds,
    /// Whether a file is the program's own. A dependency's warnings are its
    /// author's to hear about.
    ours: F,
    unused_imports: Option<Vec<Diagnostic>>,
    unreachable: Option<Vec<Diagnostic>>,
}

impl<F: Fn(u16) -> bool> WrittenWarnings<F> {
    fn new(folds: CfgFolds, ours: F) -> Self {
        WrittenWarnings { folds, ours, unused_imports: None, unreachable: None }
    }

    /// W1. An import named only in a branch for another target is used.
    fn unused_imports(&mut self, resolved: &rask_resolve::ResolvedProgram) -> Vec<Diagnostic> {
        let (folds, ours) = (&self.folds, &self.ours);
        self.unused_imports
            .get_or_insert_with(|| {
                resolved
                    .unused_imports
                    .iter()
                    .filter(|u| {
                        !folds.dropped_names.iter().any(|(name, at)| ours(at.file_id) && &u.name == name)
                    })
                    .map(|u| u.to_diagnostic())
                    .collect()
            })
            .clone()
    }

    /// The checker's findings as diagnostics, W4 among them as described above.
    fn type_diagnostics(&mut self, type_errors: &[rask_check::TypeError]) -> Vec<Diagnostic> {
        use rask_check::TypeError::UnreachableCode;
        let (folds, ours) = (&self.folds, &self.ours);
        let mut out: Vec<Diagnostic> = type_errors
            .iter()
            .filter(|e| !matches!(e, UnreachableCode { .. }))
            .map(|e| e.to_diagnostic())
            .collect();
        let unreachable = self.unreachable.get_or_insert_with(|| {
            type_errors
                .iter()
                .filter(|e| match e {
                    UnreachableCode { span, after, .. } => {
                        ours(span.file_id) && !folds.taken_without(*after, *span)
                    }
                    _ => false,
                })
                .map(|e| e.to_diagnostic())
                .collect()
        });
        out.extend(unreachable.iter().cloned());
        out
    }
}

fn check_loaded_scoped(
    files: &[(PathBuf, String)],
    config: &CompilerConfig,
    exports: &mut HashMap<String, HashMap<String, String>>,
    prelude: Option<&str>,
) -> PipelineOutput<CheckResult> {
    let mut diags: Vec<Diagnostic> = Vec::new();
    let mut source_files: Vec<(PathBuf, String)> = Vec::new();
    let mut decls: Vec<Decl> = Vec::new();
    let mut next_id: u32 = 0;

    let paths: Vec<PathBuf> = files.iter().map(|(p, _)| p.clone()).collect();

    for (idx, (path, source)) in files.iter().enumerate() {
        let source = source.clone();
        let path = path.clone();
        let file_id = idx as u16;

        // Imports the file gets without writing them, in its own scope.
        if let Some(prelude) = prelude {
            let tokens = rask_lexer::Lexer::new_with_file_id(prelude, file_id).tokenize().tokens;
            let mut parser = rask_parser::Parser::new_with_file_id(tokens, next_id, file_id);
            let parsed = parser.parse();
            next_id = parser.next_node_id();
            debug_assert!(parsed.is_ok(), "the prelude is fixed text");
            decls.extend(parsed.decls.into_iter().map(|mut d| {
                if let DeclKind::Import(import) = &mut d.kind {
                    import.implicit = true;
                }
                d
            }));
        }

        // --- Lex ---
        let mut lexer = rask_lexer::Lexer::new_with_file_id(&source, file_id);
        let lex_result = lexer.tokenize();
        for e in &lex_result.errors {
            diags.push(e.to_diagnostic());
        }
        mark_stage(&mut diags, Stage::Lex);

        // --- Parse (continue even with lex errors — parser handles partial tokens) ---
        let mut parser =
            rask_parser::Parser::new_with_file_id(lex_result.tokens, next_id, file_id);
        let parse_result = parser.parse();
        next_id = parser.next_node_id();
        for e in &parse_result.errors {
            diags.push(e.to_diagnostic());
        }
        mark_stage(&mut diags, Stage::Parse);
        source_files.push((path.clone(), source));
        // Tokens the lexer dropped leave a tree that isn't what was written,
        // and checking it would report mistakes that aren't there.
        if !parse_result.is_ok() || !lex_result.errors.is_empty() {
            return PipelineOutput::fail_with_sources(diags, source_files);
        }
        decls.extend(parse_result.decls);
    }

    let mut misplaced = misplaced_claims(&decls);
    if prelude.is_none() {
        misplaced.extend(build_module_outside_build_script(&decls));
    }
    if !misplaced.is_empty() {
        diags.extend(misplaced);
        mark_stage(&mut diags, Stage::Package);
        return PipelineOutput::fail_with_sources(diags, source_files);
    }

    // `import c "x.h"` looks beside the file that imports it, so resolution has
    // to know where each file came from (#1096). `file_id` is the index above.
    let source_dirs: HashMap<u16, PathBuf> = paths
        .iter()
        .enumerate()
        .filter_map(|(idx, p)| Some((idx as u16, p.parent()?.to_path_buf())))
        .collect();

    // A file compiled on its own is its own package, so its folder is the root.
    embed::fill(&mut decls, &source_dirs);

    // --- C headers, translated and merged as packages (struct.c-interop/CI1) ---
    let c = c_import::expand(
        &mut [c_import::Unit { decls: &mut decls, package: None }],
        &mut source_files,
        &mut next_id,
        &c_import::Context { source_dirs: &source_dirs, arch: &config.cfg.arch, os: &config.cfg.os },
    );
    exports.extend(c.exports);
    diags.extend(c.diagnostics);
    mark_stage(&mut diags, Stage::CHeaders);
    if diags.iter().any(|d| d.severity == Severity::Error) {
        return PipelineOutput::fail_with_sources(diags, source_files);
    }

    let mut parse_result = rask_parser::ParseResult { decls, errors: Vec::new() };

    // PC4: a declared type parameter against the file's own types.
    diags.extend(package_scope::type_params_named_like_types(
        &parse_result.decls,
        &package_scope::declared_type_names(&parse_result.decls),
    ));
    mark_stage(&mut diags, Stage::Resolve);

    package_scope::expand_stdlib_globs(&mut parse_result.decls);

    // --- Build configuration into `comptime` code (CC1) ---
    let folds = apply_cfg(&mut parse_result.decls, &config.cfg);

    // --- Desugar (accumulate errors, continue) ---
    let desugared = rask_desugar::desugar(
        &mut parse_result.decls,
        rask_desugar::Desugaring::Program {
            stdlib: rask_stdlib::StubRegistry::desugar_declarations(),
            packages: &Default::default(),
        },
    );
    for e in &desugared.errors {
        diags.push(
            Diagnostic::error(e.message.clone())
                .with_code(e.code)
                .with_primary(e.span, e.label.clone()),
        );
    }
    mark_stage(&mut diags, Stage::Desugar);

    // Templates (ctrl.comptime/CT50): a generic function with comptime control
    // is checked as written once, then written out as a plain function per
    // instance the program reaches, and the program checked again with the
    // copies in, until a round adds none (`rask-template`). A program with no
    // template goes round once.
    let mut rounds = rask_template::Rounds::new(&parse_result.decls, desugared.operator_calls.clone());
    let round_start = diags.len();
    let stdlib_decls = rask_stdlib::StubRegistry::typecheck_decls();
    let mut written = WrittenWarnings::new(folds, |_| true);
    let mut typed = loop {
        diags.truncate(round_start);
        parse_result.decls = rounds.program();
        // --- Resolve (blocking — need ResolvedProgram) ---
        // Resolved alongside the program: the stdlib's own bodies are compiled
        // into every program, so their names have to bind for anything downstream
        // to know what a call inside them refers to (#425). A copy of a stdlib
        // template is one of those bodies.
        let mut stdlib_bodies = rask_stdlib::StubRegistry::compilable_decls();
        stdlib_bodies.extend(rounds.library_copies().iter().cloned());
        let resolved = match rask_resolve::resolve(rask_resolve::ResolveInput {
            decls: &parse_result.decls,
            stdlib: &stdlib_bodies,
            package: None,
            copies: &rounds.copy_ids(),
        }) {
            Ok(r) => r,
            Err(errors) => {
                for e in &errors {
                    diags.push(e.to_diagnostic());
                }
                mark_stage(&mut diags, Stage::Resolve);
                return PipelineOutput::fail_with_sources(diags, source_files);
            }
    };
    diags.extend(resolved.unused_locals.iter().map(|u| u.to_diagnostic()));
    diags.extend(resolved.glob_imports.iter().map(|g| g.to_diagnostic()));
    diags.extend(written.unused_imports(&resolved));
    mark_stage(&mut diags, Stage::Resolve);
    parse_result.decls.extend(rounds.library_copies().iter().cloned());
    let calls = settle_call_conditions(
        &resolved,
        &parse_result.decls,
        &rounds.operator_calls,
        config.cfg.target(),
        &source_files,
    );

    // --- Typecheck (lenient — always returns TypedProgram + errors, so
    //     ownership/effects can still run and show accumulated diagnostics) ---
    let (typed, type_errors) =
        rask_check::typecheck(
            resolved,
            &mut parse_result.decls,
            &rounds.operator_calls,
            config.cfg.target(),
            &calls,
        );
    diags.extend(written.type_diagnostics(&type_errors));
    mark_stage(&mut diags, Stage::Typecheck);
    if diags[round_start..].iter().any(|d| matches!(d.severity, Severity::Error)) {
        break typed;
    }
    match expand_templates(&mut rounds, &parse_result.decls, &typed) {
        Ok(true) => {}
        Ok(false) => break typed,
        Err(errors) => {
            diags.extend(errors);
            mark_stage(&mut diags, Stage::Typecheck);
            break typed;
        }
    }
    };
    name_template_instances(&mut diags, round_start, &rounds.instances);
    typed.template_copies =
        rounds.copies_of.iter().map(|(copy, of)| (*copy, (of.template, of.type_args.clone()))).collect();

    // --- Effects (non-blocking metadata) ---
    let call_targets = typed.call_targets();
    let rask_effects::EffectReport { effects, warnings: effect_warnings, calls: effect_calls } =
        rask_effects::infer_effects(&parse_result.decls, &stdlib_decls, &call_targets, &typed.c_macro_bodies, &config.warn);
    for w in &effect_warnings {
        diags.push(effect_warning_to_diagnostic(w));
    }

    // --- CT60: a `comptime func` keeps its promise where it is written ---
    for e in rask_effects::comptime_purity::check(&parse_result.decls, &effects, &call_targets) {
        diags.push(comptime_purity_to_diagnostic(&e));
    }
    for e in rask_effects::comptime_purity::check_compile_time_values(&parse_result.decls, &effects, &call_targets) {
        diags.push(compile_time_value_to_diagnostic(&e));
    }
    mark_stage(&mut diags, Stage::Effects);

    let package_names = collect_builtin_imports(&parse_result.decls);

    // --- Comptime folds (CT1) and comptime tests (T11) ---
    if !diags.iter().any(|d| matches!(d.severity, Severity::Error)) {
        diags.extend(comptime_diagnostics_for(&parse_result.decls, &typed, builtin_modules(&parse_result.decls), &source_files));
    }
    mark_stage(&mut diags, Stage::Comptime);

    // --- Ownership verdict, on MIR ---
    if !diags.iter().any(|d| matches!(d.severity, Severity::Error)) {
        diags.extend(ownership_diagnostics(&parse_result.decls, &typed, builtin_modules(&parse_result.decls), &source_files));
    }
    mark_stage(&mut diags, Stage::Ownership);

    drop_stdlib_cascade(&mut diags);
    if diags.iter().any(|d| matches!(d.severity, Severity::Error)) {
        return PipelineOutput::fail_with_sources(diags, source_files);
    }

    PipelineOutput::ok_with_sources(
        CheckResult {
            typed,
            decls: parse_result.decls,
            package_names,
            qualified_names: exports.clone(),
            source_files: source_files.clone(),
            effects,
            effect_calls,
            effect_warnings,
            format_calls: desugared.format_calls.clone(),
            cfg: config.cfg.clone(),
            local_packages: Vec::new(),
        },
        diags,
        source_files,
    )
}


/// An error inside a template is an error in the copies written out from it
/// (CT50): say which instances those are, since the template's text is what
/// the error points at. The copies keep the template's spans, so a mistake
/// every instance makes comes once per copy, word for word: it's reported
/// once.
fn name_template_instances(diags: &mut Vec<Diagnostic>, from: usize, instances: &[(Span, String)]) {
    let in_template = |d: &Diagnostic| {
        d.labels.first().is_some_and(|l| {
            instances.iter().any(|(t, _)| t.file_id == l.span.file_id && t.start <= l.span.start && l.span.end <= t.end)
        })
    };
    let mut kept: Vec<Diagnostic> = Vec::new();
    for d in diags.drain(from..).collect::<Vec<_>>() {
        if in_template(&d) && kept.contains(&d) {
            continue;
        }
        kept.push(d);
    }
    diags.extend(kept);
    for d in diags[from..].iter_mut().filter(|d| matches!(d.severity, Severity::Error)) {
        let Some(at) = d.labels.first().map(|l| l.span) else { continue };
        let names: Vec<&str> = instances
            .iter()
            .filter(|(t, _)| t.file_id == at.file_id && t.start <= at.start && at.end <= t.end)
            .map(|(_, n)| n.as_str())
            .collect();
        if !names.is_empty() {
            let list = names.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ");
            *d = d.clone().with_note(format!("in this template written out as {list} (ctrl.comptime/CT50)"));
        }
    }
}

/// What a failed monomorphization tells the programmer. `typed` names the
/// program's own types in the message.
/// A failure building a generic's instances. Tagged `Mono` here, since
/// comptime or ownership may be what asked for the instances first, and
/// the error is the same either way.
pub(crate) fn mono_error_diagnostic(e: &rask_mono::MonomorphizeError, typed: &TypedProgram) -> Diagnostic {
    let mut d = mono_error_text(e, typed);
    d.stage = Some(Stage::Mono);
    d
}

fn mono_error_text(e: &rask_mono::MonomorphizeError, typed: &TypedProgram) -> Diagnostic {
    let checker_error = |err: rask_check::TypeError| typed.types.resolve_error_types(err).to_diagnostic();
    match e {
        rask_mono::MonomorphizeError::InstantiationTooDeep { .. } => Diagnostic::error(e.to_string())
            .with_code("E0927")
            .with_fix(
                "give the recursion a type that stops changing: recurse at the same \
                 `T`, or move the varying part into a value (a `Vec<T>` you pass along) \
                 instead of a type argument",
            )
            .with_why(
                "a generic is built and checked as one copy per set of type \
                 arguments, and here every copy calls one with a bigger type, so \
                 there is no finite set of copies [ctrl.comptime/CT68]",
            ),
        rask_mono::MonomorphizeError::ValueTooLarge { ty, bytes, span } => {
            checker_error(rask_check::TypeError::ValueTooLarge { ty: ty.clone(), bytes: Some(*bytes), span: *span })
        }
        rask_mono::MonomorphizeError::LaneCountInvalid { ty, lanes, span } => {
            checker_error(rask_check::TypeError::LaneCountInvalid { ty: ty.clone(), lanes: *lanes, span: *span })
        }
        rask_mono::MonomorphizeError::LaneTypeInvalid { ty, elem, span } => {
            checker_error(rask_check::TypeError::LaneTypeInvalid { ty: ty.clone(), elem: elem.clone(), span: *span })
        }
        rask_mono::MonomorphizeError::NotDisplayableInInstance(u) => {
            checker_error(rask_check::TypeError::NotDisplayableInInstance {
                ty: u.ty.clone(),
                chain: u.chain.clone(),
                at: u.at,
                call: u.call,
            })
        }
        _ => Diagnostic::error(e.to_string()),
    }
}

/// One round of template expansion: the instances of a template this checked
/// program reaches and hasn't written out yet, as plain functions. `None`
/// when the program declares no template, so it pays nothing.
fn expand_templates(
    rounds: &mut rask_template::Rounds,
    decls: &[Decl],
    typed: &rask_check::TypedProgram,
) -> Result<bool, Vec<Diagnostic>> {
    let mut stdlib = rask_stdlib::StubRegistry::compilable_decls();
    typed.rewrite_checked_nodes(&mut stdlib);
    if !rounds.templates().iter().chain(&stdlib).any(rask_template::has_comptime_control) {
        return Ok(false);
    }
    // A `test` or `benchmark` block reaches instances as much as `main` does,
    // so all of them are roots.
    let mut layout_decls = runners::with_every_entry(decls);
    layout_decls.extend(stdlib.iter().cloned());
    let Ok(mono) = rask_mono::monomorphize(typed, &layout_decls, Default::default(), rask_mono::Roots::Analysis) else {
        // Monomorphization reports its own failures where the program is built.
        return Ok(false);
    };
    rounds.expand(&stdlib, typed, &mono).map_err(|errors| {
        errors
            .into_iter()
            .map(|e| {
                Diagnostic::error(e.message)
                    .with_code("E0969")
                    .with_primary(e.span, "while writing out this template for an instance")
            })
            .collect()
    })
}

/// CT1: a comptime initializer that overflows or divides by zero is a compile
/// error, so `rask check` has to run the fold to answer "does this compile".
///
/// It didn't, and the two paths that go through it disagreed with the one that
/// doesn't: `rask check` said OK to a program `rask run` refused, and the
/// interpreter reported the same overflow at *runtime* under its own code
/// (R0017) instead of as the compile error it is (#325).
///
/// Monomorphization is what `fold_comptime` needs and nothing else
/// here does, so it's built and thrown away. A program with no comptime const
/// pays for it and gets nothing; that's the price of check and run agreeing.
/// Identity of a diagnostic for de-duplication: its code and message. Two
/// passes reporting the same unfoldable const produce byte-identical text.
fn diag_key(d: &Diagnostic) -> (Option<String>, String) {
    (d.code.as_ref().map(|c| c.0.clone()), d.message.clone())
}

/// Does anything declare a `comptime N` length? Its instances are where a
/// value can turn out too large, so check has to build them.
fn has_comptime_length(decls: &[Decl]) -> bool {
    let fn_has = |f: &rask_ast::decl::FnDecl| f.type_params.iter().any(|p| p.is_comptime);
    decls.iter().any(|d| match &d.kind {
        DeclKind::Fn(f) => fn_has(f),
        DeclKind::Struct(s) => s.type_params.iter().any(|p| p.is_comptime),
        DeclKind::Impl(i) => i.methods.iter().any(fn_has),
        _ => false,
    })
}

/// The branch each `comptime if` takes whose condition calls a `comptime
/// func`, so the check skips the one it drops, as it does for a condition on
/// a const (ctrl.comptime/CT59, #2676).
///
/// The condition runs in the interpreter, and the interpreter runs checked
/// code. So: check a copy of the program with those `comptime if`s' branches
/// emptied, fold it, and read which branch each took. A `comptime if` inside
/// a branch is only reached once the one around it is settled, so this goes
/// again until a round settles nothing new. A condition that doesn't fold
/// (it failed, or a generic's `comptime` parameter decides it) stays
/// unsettled, and both its branches are checked, as before.
pub fn settle_call_conditions(
    resolved: &rask_resolve::ResolvedProgram,
    decls: &[Decl],
    operator_calls: &HashSet<rask_ast::NodeId>,
    target: rask_ast::Target,
    source_files: &[(PathBuf, String)],
) -> rask_check::CallConditions {
    let mut calls = rask_check::CallConditions::default();
    if !rask_check::CallConditions::any_to_run(decls, resolved) {
        return calls;
    }
    let sources = source_map(source_files);
    let mut failed_at: Vec<rask_ast::Span> = Vec::new();
    loop {
        let mut first = decls.to_vec();
        let pass = rask_check::CallConditions {
            settled: calls.settled.clone(),
            blank_rest: true,
            failed_at: failed_at.clone(),
        };
        let (typed, errors) = rask_check::typecheck(resolved.clone(), &mut first, operator_calls, target, &pass);
        // Something outside those branches failed: a type only the kept
        // branch decides, or an unrelated mistake. Go again with the bodies
        // it failed in cut down to their conditions, so it can't stop the
        // fold; the real check reports whatever is still wrong (#2766). An
        // error where it failed before is one cutting doesn't remove.
        let spans: Vec<Option<rask_ast::Span>> = errors
            .iter()
            .map(|e| e.to_diagnostic())
            .filter(|d| d.severity == Severity::Error)
            .map(|d| d.primary_span())
            .collect();
        if !spans.is_empty() {
            let before = failed_at.len();
            for at in spans.iter().flatten() {
                if !failed_at.contains(at) {
                    failed_at.push(*at);
                }
            }
            // One with nowhere to point at can't be cut away.
            if spans.iter().all(Option::is_some) && failed_at.len() > before {
                continue;
            }
            break;
        }
        let modules = builtin_modules(&first);
        let mut stdlib = rask_stdlib::StubRegistry::compilable_decls();
        typed.rewrite_checked_nodes(&mut stdlib);
        first.extend(stdlib);
        let Ok(mono) = rask_mono::monomorphize(&typed, &first, Default::default(), rask_mono::Roots::Analysis) else {
            break;
        };
        let (folded, _) = fold_comptime(&first, &typed, &mono, &modules, &sources, false);
        let before = calls.settled.len();
        for (id, stmt) in &folded.statements {
            // Only the ones this pass blanked: the fold settles every
            // `comptime if` it can run, generic ones too, and those answer
            // per instance (`const_branches::settleable`).
            if let rask_mir::FoldedStmt::Branch(taken) = stmt {
                if typed.blanked_comptime_ifs.contains(id) {
                    calls.settled.entry(*id).or_insert(*taken);
                }
            }
        }
        if calls.settled.len() == before {
            break;
        }
    }
    calls
}

fn comptime_diagnostics_for(
    decls: &[Decl],
    typed: &rask_check::TypedProgram,
    package_modules: HashSet<String>,
    source_files: &[(PathBuf, String)],
) -> Vec<Diagnostic> {
    let mut diags = Vec::new();
    let has_comptime_test = decls.iter().any(|d| matches!(&d.kind, DeclKind::Test(t) if t.is_comptime));
    if !comptime_eval::has_comptime(decls, typed) && !has_comptime_length(decls) && !has_comptime_test {
        return diags;
    }
    // `Roots::Analysis`, not `Roots::Main`: a file of `test` blocks
    // has no `main`, and `Main` calls that a fatal error — so check said
    // nothing at all about the comptime consts in every test file we have,
    // including ones that would fail to compile.
    //
    // Laid out over the stdlib too, as the compile path does: a value folded
    // here can have a stdlib type, and with only the program's declarations
    // that type had no layout, so a default like `MemoryOrder.SeqCst` failed
    // on `check` and not on `run`.
    let mut layout_decls = decls.to_vec();
    let mut stdlib = rask_stdlib::StubRegistry::compilable_decls();
    typed.rewrite_checked_nodes(&mut stdlib);
    layout_decls.extend(stdlib);
    let mono = match rask_mono::monomorphize(typed, &layout_decls, Default::default(), rask_mono::Roots::Analysis) {
        Ok(mono) => mono,
        // A value too large, or a vector lane count or lane type wrong at
        // an instance, is a compile error the checker can't see, so check and
        // the interpreter report it here.
        Err(
            e @ (rask_mono::MonomorphizeError::ValueTooLarge { .. }
            | rask_mono::MonomorphizeError::LaneCountInvalid { .. }
            | rask_mono::MonomorphizeError::LaneTypeInvalid { .. }
            | rask_mono::MonomorphizeError::NotDisplayableInInstance(_)),
        ) => {
            diags.push(mono_error_diagnostic(&e, typed));
            return diags;
        }
        // The rest have their own diagnostics on the compile path; check
        // stays quiet about them rather than reporting them twice.
        Err(_) => return diags,
    };
    diags.extend(fold_comptime(&layout_decls, typed, &mono, &package_modules, &source_map(source_files), true).1);
    diags
}

/// The ownership check, run on MIR for every function the program declares:
/// `main` and what it reaches, each function nothing calls, each `test` and
/// `benchmark` block, and each generic body at its own type parameters
/// (`Roots::Every`). A mistake in code nothing runs yet is still a mistake.
///
/// The program built for codegen is monomorphized from its real roots
/// (`finalize_compile`), so nothing checked here only for the check's sake
/// reaches the binary. Building this second one costs a few tenths of a
/// second on the largest example.
pub fn ownership_diagnostics(
    decls: &[Decl],
    typed: &TypedProgram,
    package_modules: HashSet<String>,
    source_files: &[(PathBuf, String)],
) -> Vec<Diagnostic> {
    let mut decls = runners::with_every_entry(decls);
    write_back_inferred_params(&mut decls, typed);
    let mut stdlib = rask_stdlib::StubRegistry::compilable_decls();
    typed.rewrite_checked_nodes(&mut stdlib);
    decls.extend(stdlib);
    // The verdict needs the program built; one that can't be built has no
    // verdict, and saying nothing would pass it.
    let mono = match rask_mono::monomorphize(typed, &decls, package_modules.clone(), rask_mono::Roots::Every) {
        Ok(mono) => mono,
        Err(e) => return vec![mono_error_diagnostic(&e, typed)],
    };
    let sources = source_map(source_files);
    let (folded, _) = fold_comptime(&decls, typed, &mono, &package_modules, &sources, false);
    let input = emit::BackEnd {
        mono: &mono,
        typed,
        decls: &decls,
        folded: &folded,
        package_modules: &package_modules,
        sources: &sources,
    };
    match emit::check_ownership(&input) {
        Ok(found) => found,
        Err(errors) => errors
            .into_iter()
            .map(|e| Diagnostic::error(format!("internal compiler error: {e}")))
            .collect(),
    }
}

/// The stdlib modules `decls` import. Another package's members are reached
/// through names already qualified, never through it.
pub fn builtin_modules(decls: &[Decl]) -> HashSet<String> {
    let mut modules = HashSet::new();
    for decl in decls {
        if let DeclKind::Import(import) = &decl.kind {
            if let Some(first) = import.path.first() {
                if rask_resolve::is_builtin_module(first) {
                    modules.insert(first.clone());
                }
            }
        }
    }
    modules
}

/// Check a multi-file package.
pub fn check_package(
    pkg_ctx: &mut PackageContext,
    config: &CompilerConfig,
) -> PipelineOutput<CheckResult> {
    let mut exports: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut out = check_package_scoped(pkg_ctx, config, &mut exports);
    // Every diagnostic, including the ones raised before the check got far
    // enough to produce a result — those are the ones most likely to name a
    // dependency's type.
    package_scope::unqualify_diagnostics(&mut out.diagnostics, &exports);
    out
}

fn check_package_scoped(
    pkg_ctx: &mut PackageContext,
    config: &CompilerConfig,
    exports: &mut HashMap<String, HashMap<String, String>>,
) -> PipelineOutput<CheckResult> {
    let mut diags: Vec<Diagnostic> = Vec::new();

    // Every package's files, placed at the slot its spans name. The list used
    // to hold only the root's, so a diagnostic about a dependency's
    // declaration was rendered against whichever of the consumer's files sat
    // in that slot — `Colour is a built-in type` pointed at a line of main.rk
    // that doesn't exist (#1126).
    let mut source_files: Vec<(PathBuf, String)> = Vec::new();
    for pkg in pkg_ctx.registry.packages() {
        for f in &pkg.files {
            let slot = f.file_id as usize;
            if source_files.len() <= slot {
                source_files.resize(slot + 1, (PathBuf::new(), String::new()));
            }
            source_files[slot] = (f.path.clone(), f.source.clone());
        }
    }

    // --- Merge external package declarations ---
    //
    // Before desugaring, not after. A dependency's bodies are ordinary Rask and
    // need the same rewrites the root's do — merged afterwards, `Dog { age: 7 }`
    // in a library reached the checker as a call and came back "`Dog` is a
    // struct, so calling it doesn't construct one", in a file the consumer
    // never wrote (#1112).
    let mut package_names = Vec::new();

    // Names another package declared but did not make public, and where. A
    // package's own declarations are all merged now (#1100), so nothing stops
    // the program naming a dependency's internals — checked after resolve,
    // where the use sites are. Keyed by the name as the dependency's author
    // wrote it, which is the name a program would try.
    //
    // Several packages may each keep a declaration of one name, so a name maps
    // to all of them; a use is matched to one by where its symbol was declared.
    let mut private_elsewhere: HashMap<String, Vec<PrivateDecl>> =
        HashMap::new();

    // Every dependency's declarations are merged into one program, under the
    // names their author wrote: the resolver gives each package a scope of its
    // own and the checker looks a name up in the package the code is in, so
    // two packages' `Cat` stay two types (modules/RE2, #1129, #2282).
    //
    // Every declaration is merged, not just the public ones. A package's own
    // bodies call its private helpers by their bare names, so leaving those
    // out means the package can't be resolved at all. A subdirectory is a
    // package (modules/PO1), so this is what made the ordinary `src/` layout
    // fail: `func main()` in `src/main.rk` is a private declaration by this
    // rule (#1100).
    diags.extend(
        rask_resolve::capabilities::unallowed(&pkg_ctx.registry, pkg_ctx.project)
            .iter()
            .map(unallowed_capability_diagnostic),
    );
    mark_stage(&mut diags, Stage::Package);
    let index = rask_resolve::ImportIndex::new(&pkg_ctx.registry, pkg_ctx.root_id);
    // PC4 against the root package's own types.
    diags.extend(package_scope::type_params_named_like_types(
        &pkg_ctx.all_decls,
        &package_scope::declared_type_names(&pkg_ctx.all_decls),
    ));
    // Per package, by how the program's imports name it: the names it keeps
    // to itself, which `import pa.*` leaves out, and the types it declares.
    let mut private: HashMap<String, std::collections::HashSet<String>> = HashMap::new();
    let mut dependency_types: HashMap<String, std::collections::HashSet<String>> = HashMap::new();
    let mut merged: Vec<(rask_resolve::PackageId, Vec<Decl>)> = Vec::new();
    for pkg in pkg_ctx.registry.packages() {
        if pkg.id == pkg_ctx.root_id {
            continue;
        }
        let import_name = index.key(pkg.id).unwrap_or(&pkg.name).to_string();
        package_names.push(import_name.clone());
        let decls: Vec<Decl> = pkg.all_decls().map(|d| d.clone()).collect();
        let types = package_scope::declared_type_names(&decls);
        diags.extend(package_scope::type_params_named_like_types(&decls, &types));
        let mut hidden = std::collections::HashSet::new();
        for d in decls.iter().filter(|d| !is_public_decl(d)) {
            let Some(name) = d.name() else { continue };
            hidden.insert(name.to_string());
            private_elsewhere.entry(name.to_string()).or_default().push(PrivateDecl {
                owner: pkg.id,
                owner_name: import_name.clone(),
                span: d.span,
                name: name.to_string(),
            });
        }
        let names = decls.iter().filter_map(|d| d.name()).map(|n| (n.to_string(), n.to_string())).collect();
        exports.insert(import_name.clone(), names);
        private.insert(import_name.clone(), hidden);
        dependency_types.insert(import_name, types);
        merged.push((pkg.id, decls));
    }

    // What each package's unqualified imports bring in: the types among them
    // are in its scope for PC4, and one it also declares is IM8.
    if !exports.is_empty() {
        let imported_types = |imported: &[package_scope::Imported]| -> std::collections::HashSet<String> {
            imported
                .iter()
                .filter(|i| dependency_types.get(&i.package).is_some_and(|t| t.contains(&i.original)))
                .map(|i| i.local.clone())
                .collect()
        };
        let mut scoped: Vec<(Option<rask_resolve::PackageId>, &[Decl])> = vec![(None, pkg_ctx.all_decls.as_slice())];
        scoped.extend(merged.iter().map(|(id, decls)| (Some(*id), decls.as_slice())));
        for (importer, decls) in scoped {
            let scope = package_scope::ImportScope { exports, index: &index, importer, private: &private };
            let (imported, shadowed) = package_scope::unqualified_imports(decls, &scope);
            diags.extend(package_scope::type_params_named_like_types(decls, &imported_types(&imported)));
            diags.extend(shadowed.iter().map(shadowed_import_diagnostic));
        }
    }
    mark_stage(&mut diags, Stage::Resolve);
    if !config.claims {
        diags.extend(misplaced_claims(&pkg_ctx.all_decls));
        diags.extend(build_module_outside_build_script(&pkg_ctx.all_decls));
    }
    for (_, decls) in &merged {
        diags.extend(misplaced_claims(decls));
        diags.extend(build_module_outside_build_script(decls));
    }
    mark_stage(&mut diags, Stage::Package);

    // --- C headers, translated and merged as packages (struct.c-interop/CI1) ---
    // Before the merge: an alias means the header its own package imported.
    {
        let source_dirs: HashMap<u16, PathBuf> = pkg_ctx
            .registry
            .packages()
            .iter()
            .flat_map(|p| p.files.iter())
            .filter_map(|f| Some((f.file_id, f.path.parent()?.to_path_buf())))
            .collect();
        let roots: HashMap<u16, PathBuf> = pkg_ctx
            .registry
            .packages()
            .iter()
            .flat_map(|p| p.files.iter().map(|f| (f.file_id, p.root_dir.clone())))
            .collect();
        embed::fill(&mut pkg_ctx.all_decls, &roots);
        for (_, decls) in merged.iter_mut() {
            embed::fill(decls, &roots);
        }
        let names: HashMap<rask_resolve::PackageId, String> =
            pkg_ctx.registry.packages().iter().map(|p| (p.id, p.name.clone())).collect();
        let mut units = vec![c_import::Unit { decls: &mut pkg_ctx.all_decls, package: None }];
        units.extend(merged.iter_mut().map(|(id, decls)| c_import::Unit { decls, package: Some(names[id].as_str()) }));
        let c = c_import::expand(
            &mut units,
            &mut source_files,
            pkg_ctx.registry.next_node_id_mut(),
            &c_import::Context { source_dirs: &source_dirs, arch: &config.cfg.arch, os: &config.cfg.os },
        );
        for file_id in c.headers {
            pkg_ctx.registry.record_translated_header(file_id);
        }
        exports.extend(c.exports);
        diags.extend(c.diagnostics);
        mark_stage(&mut diags, Stage::CHeaders);
    }
    // Per package: what one package declares or imports says nothing about
    // another's globs.
    package_scope::expand_stdlib_globs(&mut pkg_ctx.all_decls);
    for (_, mut decls) in merged {
        package_scope::expand_stdlib_globs(&mut decls);
        pkg_ctx.all_decls.extend(decls);
    }

    // --- Build configuration into `comptime` code (CC1) ---
    // After the merge, so a dependency's `comptime if` is settled too.
    let folds = apply_cfg(&mut pkg_ctx.all_decls, &config.cfg);
    if diags.iter().any(|d| d.severity == Severity::Error) {
        return PipelineOutput::fail_with_sources(diags, source_files);
    }

    // --- Desugar ---
    // After the merge: each attachment is resolved to the annotation it
    // names from the package it is written in (type.annotations/AN3, AN5).
    let packages = pkg_ctx.registry.scopes(&index);
    let desugared = rask_desugar::desugar(
        &mut pkg_ctx.all_decls,
        rask_desugar::Desugaring::Program {
            stdlib: rask_stdlib::StubRegistry::desugar_declarations(),
            packages: &packages,
        },
    );
    for e in &desugared.errors {
        diags.push(
            Diagnostic::error(e.message.clone())
                .with_code(e.code)
                .with_primary(e.span, e.label.clone()),
        );
    }
    mark_stage(&mut diags, Stage::Desugar);

    // Templates (ctrl.comptime/CT50), as in the single-file path: check, write
    // out the template instances reached, check again until none are new.
    let root_files: HashSet<u16> = pkg_ctx
        .registry
        .get(pkg_ctx.root_id)
        .map(|pkg| pkg.files.iter().map(|f| f.file_id).collect())
        .unwrap_or_default();
    let mut rounds = rask_template::Rounds::new(&pkg_ctx.all_decls, desugared.operator_calls.clone());
    let round_start = diags.len();
    let stdlib_decls = rask_stdlib::StubRegistry::typecheck_decls();
    let mut written = WrittenWarnings::new(folds, |file| root_files.contains(&file));
    let mut typed = loop {
        diags.truncate(round_start);
        pkg_ctx.all_decls = rounds.program();
        // --- Resolve ---
        // With the stdlib's own bodies, same as the single-file path. The type
        // check below always includes them, so leaving them out here meant every
        // name inside them arrived unresolved: a package — any package, even an
        // empty one — reported 161 "undefined name" errors for the stdlib's
        // internals (`fopen`, `rask_alloc`, …), pinned to spans in the user's file
        // (#203).
        let mut stdlib_bodies = rask_stdlib::StubRegistry::compilable_decls();
        stdlib_bodies.extend(rounds.library_copies().iter().cloned());
        let resolved = match rask_resolve::resolve(rask_resolve::ResolveInput {
            decls: &pkg_ctx.all_decls,
            stdlib: &stdlib_bodies,
            package: Some(rask_resolve::PackageBuild { registry: &pkg_ctx.registry, id: pkg_ctx.root_id, }),
            copies: &rounds.copy_ids(),
        }) {
            Ok(r) => r,
            Err(errors) => {
                for e in &errors {
                    // A dependency's private helper is no longer in the program's
                    // namespace at all, so resolve reports it as a name that
                    // doesn't exist. It does exist — the package just kept it —
                    // and saying so is the difference between "check the spelling"
                    // and "this isn't part of that library's surface".
                    match private_declaration_named(e, &private_elsewhere) {
                        Some(d) => diags.push(d),
                        None => diags.push(e.to_diagnostic()),
                    }
                }
                mark_stage(&mut diags, Stage::Resolve);
                return PipelineOutput::fail_with_sources(diags, source_files);
            }
        };
        diags.extend(resolved.unused_locals.iter().map(|u| u.to_diagnostic()));
        diags.extend(resolved.glob_imports.iter().map(|g| g.to_diagnostic()));
    diags.extend(written.unused_imports(&resolved));

        // --- A dependency's internals are not the program's to name ---
        //
        // Merging every declaration is what lets a package call its own private
        // helpers (#1100); it also puts those helpers in the program's namespace,
        // where nothing else would object. The use sites are here, so the check is
        // here: a resolution that reaches a name another package kept to itself,
        // from a file that isn't that package's.
        if !private_elsewhere.is_empty() {
            let mut file_owner: HashMap<u16, rask_resolve::PackageId> = HashMap::new();
            for pkg in pkg_ctx.registry.packages() {
                for f in &pkg.files {
                    file_owner.insert(f.file_id, pkg.id);
                }
            }
            let mut where_used: HashMap<rask_ast::NodeId, Span> = HashMap::new();
            rask_ast::visit::walk_decls(&pkg_ctx.all_decls, &mut |e| {
                where_used.insert(e.id, e.span);
            });

            for (node, sym_id) in &resolved.resolutions {
                let Some(sym) = resolved.symbols.get(*sym_id) else { continue };
                let base = &sym.name;
                // The symbol has to *be* one of those private declarations. Matching
                // the name alone flagged a program's own `helper` the moment some
                // dependency also had a private `helper`.
                let Some(PrivateDecl { owner, owner_name, span: decl_span, name: bare }) = private_elsewhere
                    .get(base)
                    .and_then(|kept| kept.iter().find(|d| span_within(sym.span, d.span)))
                else {
                    continue;
                };
                let Some(use_span) = where_used.get(node) else { continue };
                if file_owner.get(&use_span.file_id) == Some(owner) {
                    continue;
                }
                diags.push(
                    Diagnostic::error(format!("`{}` is private to `{}`", base, owner_name))
                        .with_code("E0877")
                        .with_primary(*use_span, format!("`{}` can't be named from here", base))
                        .with_secondary(*decl_span, format!("declared here, without `public`"))
                        .with_help(format!(
                            "write `public` on `{}`'s declaration in `{}`, if it's meant to be \
                             part of that package's API",
                            bare, owner_name
                        )),
                );
            }
        }
        mark_stage(&mut diags, Stage::Resolve);
        if !private_elsewhere.is_empty() && diags.iter().any(|d| d.severity == Severity::Error) {
            return PipelineOutput::fail_with_sources(diags, source_files);
        }

        pkg_ctx.all_decls.extend(rounds.library_copies().iter().cloned());
        let calls = settle_call_conditions(
            &resolved,
            &pkg_ctx.all_decls,
            &rounds.operator_calls,
            config.cfg.target(),
            &source_files,
        );

        // --- Typecheck (lenient — always returns TypedProgram + errors) ---
        let (mut typed, type_errors) =
            rask_check::typecheck(
                resolved,
                &mut pkg_ctx.all_decls,
                &rounds.operator_calls,
                config.cfg.target(),
                &calls,
            );
        // The names a dependency's types were declared with, before a
        // template copy spells one for reflection (`Cat`, not `Cat_libpkg`).
        typed.types.record_declared_names(
            exports.values().flat_map(|m| m.iter().map(|(declared, merged)| (merged.clone(), declared.clone()))),
        );
        diags.extend(written.type_diagnostics(&type_errors));
        mark_stage(&mut diags, Stage::Typecheck);
        if diags[round_start..].iter().any(|d| matches!(d.severity, Severity::Error)) {
            break typed;
        }
        match expand_templates(&mut rounds, &pkg_ctx.all_decls, &typed) {
            Ok(true) => {}
            Ok(false) => break typed,
            Err(errors) => {
                diags.extend(errors);
                mark_stage(&mut diags, Stage::Typecheck);
                break typed;
            }
        }
    };
    name_template_instances(&mut diags, round_start, &rounds.instances);
    typed.template_copies =
        rounds.copies_of.iter().map(|(copy, of)| (*copy, (of.template, of.type_args.clone()))).collect();

    // --- Effects ---
    let call_targets = typed.call_targets();
    let rask_effects::EffectReport { effects, warnings: effect_warnings, calls: effect_calls } =
        rask_effects::infer_effects(&pkg_ctx.all_decls, &stdlib_decls, &call_targets, &typed.c_macro_bodies, &config.warn);
    for w in &effect_warnings {
        diags.push(effect_warning_to_diagnostic(w));
    }

    // --- CT60: a `comptime func` keeps its promise where it is written ---
    for e in rask_effects::comptime_purity::check(&pkg_ctx.all_decls, &effects, &call_targets) {
        diags.push(comptime_purity_to_diagnostic(&e));
    }
    for e in rask_effects::comptime_purity::check_compile_time_values(&pkg_ctx.all_decls, &effects, &call_targets) {
        diags.push(compile_time_value_to_diagnostic(&e));
    }
    mark_stage(&mut diags, Stage::Effects);

    // --- Comptime folds (CT1) and comptime tests (T11) ---
    if !diags.iter().any(|d| matches!(d.severity, Severity::Error)) {
        diags.extend(comptime_diagnostics_for(&pkg_ctx.all_decls, &typed, builtin_modules(&pkg_ctx.all_decls), &source_files));
    }
    mark_stage(&mut diags, Stage::Comptime);

    // --- Ownership verdict, on MIR ---
    if !diags.iter().any(|d| matches!(d.severity, Severity::Error)) {
        let modules = builtin_modules(&pkg_ctx.all_decls);
        diags.extend(ownership_diagnostics(&pkg_ctx.all_decls, &typed, modules, &source_files));
    }
    mark_stage(&mut diags, Stage::Ownership);

    drop_stdlib_cascade(&mut diags);
    if diags.iter().any(|d| matches!(d.severity, Severity::Error)) {
        return PipelineOutput::fail_with_sources(diags, source_files);
    }

    PipelineOutput::ok_with_sources(
        CheckResult {
            typed,
            decls: std::mem::take(&mut pkg_ctx.all_decls),
            package_names,
            qualified_names: exports.clone(),
            source_files: source_files.clone(),
            effects,
            effect_calls,
            effect_warnings,
            format_calls: desugared.format_calls.clone(),
            cfg: config.cfg.clone(),
            local_packages: local_packages(&pkg_ctx.registry, pkg_ctx.root_id),
        },
        diags,
        source_files,
    )
}

// ============================================================================
// compile — full pipeline through monomorphization
// ============================================================================

/// Compile a .rk file: check + stdlib + monomorphize.
///
/// Returns everything codegen needs. Does NOT emit object files.
pub fn compile_file(
    path: &str,
    config: &CompilerConfig,
) -> PipelineOutput<CompileResult> {
    compile_file_rooted(path, config, |_, _| {}, rask_mono::Roots::Main)
}

/// `compile_file` for a runner build: `transform` adds the functions a test,
/// bench or claim runner calls, and those are the roots instead of `main`.
///
/// `transform` runs after the frontend and the stdlib/dependency merge,
/// and before monomorphization — the one point where the decl list is complete
/// and nothing has been laid out yet.
///
/// Those two used to open-code the whole frontend to get that one edit in, so a
/// fix to resolve, typecheck, ownership or mono had to be made twice — and one
/// of the copies used the plain typecheck, which left every stdlib body untyped
/// and only showed up as 17 failures in `rask test examples/validation` (#330,
/// #697).
pub fn compile_file_with(
    path: &str,
    config: &CompilerConfig,
    transform: impl FnOnce(&mut Vec<Decl>, &TypedProgram),
) -> PipelineOutput<CompileResult> {
    compile_file_rooted(path, config, transform, rask_mono::Roots::Runner)
}

fn compile_file_rooted(
    path: &str,
    config: &CompilerConfig,
    transform: impl FnOnce(&mut Vec<Decl>, &TypedProgram),
    roots: rask_mono::Roots,
) -> PipelineOutput<CompileResult> {
    match detect_package(path) {
        Ok(Some(mut pkg_ctx)) => compile_package_rooted(&mut pkg_ctx, config, transform, roots),
        Ok(None) => finalize_compile(check_sources(&companion_group(Path::new(path)), config, &HashMap::new()), HashSet::new(), transform, roots),
        Err(e) => package_error_output(&e),
    }
}

pub fn compile_package(
    pkg_ctx: &mut PackageContext,
    config: &CompilerConfig,
) -> PipelineOutput<CompileResult> {
    compile_package_rooted(pkg_ctx, config, |_, _| {}, rask_mono::Roots::Main)
}

/// `compile_package`, with the same runner hook as `compile_file_with`.
pub fn compile_package_with(
    pkg_ctx: &mut PackageContext,
    config: &CompilerConfig,
    transform: impl FnOnce(&mut Vec<Decl>, &TypedProgram),
) -> PipelineOutput<CompileResult> {
    compile_package_rooted(pkg_ctx, config, transform, rask_mono::Roots::Runner)
}

fn compile_package_rooted(
    pkg_ctx: &mut PackageContext,
    config: &CompilerConfig,
    transform: impl FnOnce(&mut Vec<Decl>, &TypedProgram),
    roots: rask_mono::Roots,
) -> PipelineOutput<CompileResult> {
    let package_modules = builtin_modules(&pkg_ctx.all_decls);
    let check_output = check_package(pkg_ctx, config);
    finalize_compile(check_output, package_modules, transform, roots)
}

/// Fill in the parameter types `type.gradual` let the author leave out.
///
/// `func greet(name) { … }` parses with no parameter type, and every pass
/// after the checker reads the declared one. The body's `"Hi, {name}"` used to
/// interpolate an address instead of the string (#905). The checker already
/// solved it; this copies the answer in, so the declaration says what the
/// function actually takes.
pub(crate) fn write_back_inferred_params(decls: &mut [Decl], typed: &TypedProgram) {
    fn fill(f: &mut rask_ast::decl::FnDecl, typed: &TypedProgram) {
        let Some(solved) = typed.inferred_fn_params.get(&f.id) else {
            return;
        };
        for p in f.params.iter_mut().filter(|p| p.ty.is_none()) {
            if let Some((_, ty)) = solved.iter().find(|(n, _)| *n == p.name) {
                p.ty = Some(typed.types.written(ty));
            }
        }
    }
    for decl in decls.iter_mut() {
        match &mut decl.kind {
            DeclKind::Fn(f) => fill(f, typed),
            DeclKind::Struct(s) => s.methods.iter_mut().for_each(|m| fill(m, typed)),
            DeclKind::Enum(e) => e.methods.iter_mut().for_each(|m| fill(m, typed)),
            _ => {}
        }
    }
}

/// Shared post-check compilation: hidden params, stdlib, mono, comptime.
fn finalize_compile(
    check_output: PipelineOutput<CheckResult>,
    package_modules: HashSet<String>,
    transform: impl FnOnce(&mut Vec<Decl>, &TypedProgram),
    roots: rask_mono::Roots,
) -> PipelineOutput<CompileResult> {
    let diags = check_output.diagnostics;
    let pkg_source_files = check_output.source_files;
    let check = match check_output.result {
        Some(c) => c,
        None => return PipelineOutput::fail_with_sources(diags, pkg_source_files),
    };
    // Where the check's diagnostics were rewritten already; from here on the
    // back half of the pipeline adds its own, and mono in particular names
    // types.
    let qualified = check.qualified_names.clone();
    let mut out = finalize_compile_inner(check, package_modules, transform, roots, diags, pkg_source_files);
    package_scope::unqualify_diagnostics(&mut out.diagnostics, &qualified);
    return out;
}

fn finalize_compile_inner(
    mut check: CheckResult,
    package_modules: HashSet<String>,
    transform: impl FnOnce(&mut Vec<Decl>, &TypedProgram),
    roots: rask_mono::Roots,
    mut diags: Vec<Diagnostic>,
    pkg_source_files: Vec<(PathBuf, String)>,
) -> PipelineOutput<CompileResult> {

    // --- Write inferred parameter types back into the declarations ---
    // Everything after this point reads a parameter's type off its declaration
    // string, and an omitted one is empty, which reads as `void`. The checker
    // solved it; put the answer where the rest of the pipeline looks (#905).
    write_back_inferred_params(&mut check.decls, &check.typed);

    // --- Inject compiled stdlib functions and the types they use ---
    let mut stdlib_fn_decls = rask_stdlib::StubRegistry::compilable_decls();
    check.typed.rewrite_checked_nodes(&mut stdlib_fn_decls);
    check.decls.extend(stdlib_fn_decls);

    // A second copy of every dependency declaration used to be merged here,
    // after the check. It existed because `check_package` merged only the
    // *public* ones, so the private helpers had to reach MIR some other way —
    // and they arrived having never been in a resolve scope, which is why a
    // package with a subdirectory couldn't call its own helpers (#1100).
    // `check_package` merges all of them now, before resolve, so this list was
    // the same declarations a second time.

    // --- Caller's decl rewrite (test/bench runners) ---
    transform(&mut check.decls, &check.typed);

    // --- Monomorphize ---
    let mono = rask_mono::monomorphize(&check.typed, &check.decls, package_modules.clone(), roots);
    let mono = match mono {
        Ok(m) => m,
        Err(e) => {
            diags.push(mono_error_diagnostic(&e, &check.typed));
            return PipelineOutput::fail_with_sources(diags, pkg_source_files);
        }
    };

    // --- Fold every compile-time value (single source of truth) ---
    // Anything that can't be computed — a panic, the branch quota, overflow,
    // something the evaluator can't do, a value with no constant form — is a
    // pipeline error and fails the build like any other pass.
    //
    // Comptime *tests* are not run here: `check_sources` / `check_package`
    // already ran them, and every path into this function comes through one of
    // those. Running them again was free only in the sense that a comptime test
    // has no side effects — it still interpreted every body twice on `rask run`
    // and `rask build`.
    let (folded, ct_diags) = fold_comptime(&check.decls, &check.typed, &mono, &package_modules, &source_map(&pkg_source_files), false);
    // Check folded these same consts a moment ago, so anything it already
    // reported is in `diags` and would print twice. Both passes fold by
    // design — check has to answer "does this compile" without building the
    // program — but check gives up when there's no entry point to monomorphize
    // from, and a test-only file has none. So drop the repeats rather than the
    // warnings, or a `rask test` on such a file would say nothing at all.
    let ct_failed = ct_diags.iter().any(|d| matches!(d.severity, Severity::Error));
    let seen: Vec<(Option<String>, String)> = diags.iter().map(diag_key).collect();
    diags.extend(ct_diags.into_iter().filter(|d| !seen.contains(&diag_key(d))));
    mark_stage(&mut diags, Stage::Comptime);
    if ct_failed {
        return PipelineOutput::fail_with_sources(diags, pkg_source_files);
    }

    PipelineOutput::ok_with_sources(
        CompileResult {
            typed: check.typed,
            mono,
            decls: check.decls,
            folded,
            package_modules,
            sources: source_map(&pkg_source_files),
        },
        diags,
        pkg_source_files,
    )
}

// ============================================================================
// Comptime global evaluation
// ============================================================================

// The comptime-global evaluator lives in `comptime_eval` — the single source
// of truth used by both the pipeline (below) and the CLI's test/bench paths.
pub use crate::comptime_eval::fold_comptime;

pub(crate) fn is_comptime_init(init: &rask_ast::expr::Expr, comptime_fns: &HashSet<rask_ast::NodeId>, typed: &rask_check::TypedProgram) -> bool {
    use rask_ast::expr::ExprKind;

    matches!(&init.kind, ExprKind::Comptime { .. }) || calls_comptime_fn(init, comptime_fns, typed)
}

/// Is `e` a call the checker bound to a `comptime func`, free or declared on
/// a type? Read off the call's resolved callee, not its spelling:
/// `Kay.make(21)` with `make` a `comptime func` in `extend Kay` is one too
/// (ctrl.comptime/CT2), and used to run at run time (#1743).
pub(crate) fn calls_comptime_fn(
    e: &rask_ast::expr::Expr,
    comptime_fns: &HashSet<rask_ast::NodeId>,
    typed: &rask_check::TypedProgram,
) -> bool {
    use rask_ast::expr::ExprKind;
    if !matches!(e.kind, ExprKind::Call { .. } | ExprKind::MethodCall { .. }) {
        return false;
    }
    let decl = match typed.call_targets.get(&e.id) {
        Some(rask_check::Callee::Free(sym)) => match typed.symbols.get(*sym).map(|s| &s.kind) {
            Some(rask_resolve::SymbolKind::Function { decl, .. }) => Some(*decl),
            _ => None,
        },
        Some(rask_check::Callee::Method { body, .. }) => *body,
        None => None,
    };
    decl.is_some_and(|d| comptime_fns.contains(&d))
}

/// Every `comptime func` the program declares, free or in a type's block,
/// by declaration.
pub(crate) fn comptime_fn_decls(decls: &[Decl]) -> HashSet<rask_ast::NodeId> {
    let mut out = HashSet::new();
    for decl in decls {
        let methods: &[rask_ast::decl::FnDecl] = match &decl.kind {
            DeclKind::Fn(f) => std::slice::from_ref(f),
            DeclKind::Struct(s) => &s.methods,
            DeclKind::Enum(e) => &e.methods,
            DeclKind::Impl(i) => &i.methods,
            _ => &[],
        };
        out.extend(methods.iter().filter(|f| f.is_comptime).map(|f| f.id));
    }
    out
}

// ============================================================================
// Helpers
// ============================================================================

fn collect_builtin_imports(decls: &[Decl]) -> Vec<String> {
    let mut names = Vec::new();
    for decl in decls {
        if let DeclKind::Import(import) = &decl.kind {
            if let Some(first) = import.path.first() {
                if rask_resolve::is_builtin_module(first)
                    && !names.contains(first)
                {
                    names.push(first.clone());
                }
            }
        }
    }
    names
}

/// Is `inner` inside `outer`, in the same file?
fn span_within(inner: Span, outer: Span) -> bool {
    inner.file_id == outer.file_id && outer.start <= inner.start && inner.end <= outer.end
}

/// Does this declaration say `public`?
///
/// `extend` blocks carry their own visibility through the methods in them, so
/// they are treated as public here and the methods are checked by the type
/// their receiver names.
fn is_public_decl(decl: &Decl) -> bool {
    match &decl.kind {
        DeclKind::Fn(f) => f.is_pub,
        DeclKind::Struct(s) => s.is_pub,
        DeclKind::Enum(e) => e.is_pub,
        DeclKind::Interface(t) => t.is_pub,
        DeclKind::Const(c) => c.is_pub,
        DeclKind::TypeAlias(a) => a.is_pub,
        DeclKind::Annotation(a) => a.is_pub,
        DeclKind::Impl(_) => true,
        _ => true,
    }
}

/// The name a declaration puts in scope, if it puts one there.
///
/// `extend` blocks have none — they attach to a type that is named elsewhere —
/// and neither do imports, exports or the package block itself.
/// A dependency's declaration without `public`: the package that keeps it,
/// what the program imports that package as, where it is, and its name as
/// written there. The map it sits in is keyed by the compiler's qualified
/// name, which is not something a reader writes.
#[derive(Clone)]
struct PrivateDecl {
    owner: rask_resolve::PackageId,
    owner_name: String,
    span: Span,
    name: String,
}

/// E0877 for a resolve failure that is really a dependency's own declaration.
fn private_declaration_named(
    e: &rask_resolve::ResolveError,
    private_elsewhere: &HashMap<String, Vec<PrivateDecl>>,
) -> Option<Diagnostic> {
    let name = match &e.kind {
        rask_resolve::ResolveErrorKind::UndefinedSymbol { name, .. } => name,
        rask_resolve::ResolveErrorKind::NoSuchPackageMember { member, .. } => member,
        _ => return None,
    };
    let base = name.as_str();
    let PrivateDecl { owner_name, span: decl_span, .. } = private_elsewhere.get(base)?.first()?;
    Some(
        Diagnostic::error(format!("`{}` is private to `{}`", base, owner_name))
            .with_code("E0877")
            .with_primary(e.span, format!("`{}` can't be named from here", base))
            .with_secondary(*decl_span, "declared here, without `public`")
            .with_help(format!(
                "`{}` keeps this one to itself — mark it `public` there if it \
                 belongs in the API, or reach for something that is",
                owner_name
            )),
    )
}

/// A dependency uses a capability the package depending on it doesn't allow.
fn unallowed_capability_diagnostic(u: &rask_resolve::capabilities::Unallowed) -> Diagnostic {
    Diagnostic::error(format!(
        "dependency `{}` uses {} but isn't allowed to",
        u.package,
        rask_resolve::capabilities::capability_description(&u.capability)
    ))
    .with_code("E0230")
    .with_primary(u.span, format!("this needs `{}`", u.capability))
    .with_fix(format!("add `allow = [\"{}\"]` to `{}`'s entry in rask.toml", u.capability, u.package))
    .with_why("a dependency gets a capability only when the package depending on it allows it [struct.build/PM3]")
}

/// modules/IM8: an unqualified import and a local declaration want one name.
fn shadowed_import_diagnostic(s: &package_scope::ShadowedImport) -> Diagnostic {
    let qualified = format!("{}.{}", s.package, s.original);
    // `libpkg` + `Cat` → `LibpkgCat`, so the alias reads as the type it is.
    let mut alias = String::new();
    let mut head = s.package.chars();
    if let Some(c) = head.next() {
        alias.extend(c.to_uppercase());
        alias.push_str(head.as_str());
    }
    alias.push_str(&s.original);
    Diagnostic::error(format!(
        "importing `{}` collides with the `{}` declared here",
        qualified, s.name
    ))
    .with_code("E0876")
    .with_primary(s.import_at, format!("this brings `{}` in as `{}`", qualified, s.name))
    .with_secondary(s.declared_at, format!("and `{}` is declared here", s.name))
    .with_fix(format!("import {}.{} as {}", s.package, s.original, alias))
    .with_help(format!(
        "or drop the unqualified import and write `{}` where you need it — \
         depending on `{}` is fine either way, the two are different types \
         (modules/RE2)",
        qualified, s.package
    ))
}

/// Drop diagnostics that land in stdlib source, when the user's own code has
/// errors of its own.
///
/// A program that declares `struct T` is rejected by PC3 (E0357) — single
/// uppercase letters are type parameters, so a concrete type with that name is
/// unusable. That is the right error. What followed it was six more, in
/// `stdlib/num.rk`, about `Wrapping<T>` having no `wrapping_add`: the user's
/// `T` had taken the place of that declaration's own type parameter. Nothing
/// there is actionable — the file isn't theirs, and it compiles fine on its own
/// — so it is noise on top of the one error that matters.
///
/// Only when there is a user error to keep. A program whose *only* errors are
/// in the stdlib has found a real stdlib bug, and hiding it would leave whoever
/// is working on the stdlib with a failure and no message.
fn drop_stdlib_cascade(diags: &mut Vec<Diagnostic>) {
    let user_error = diags.iter().any(|d| {
        matches!(d.severity, Severity::Error)
            && d.primary_span().is_some_and(|s| !rask_stdlib::is_stdlib_span(s))
    });
    if !user_error {
        return;
    }
    diags.retain(|d| {
        !matches!(d.severity, Severity::Error)
            || d.primary_span().is_none_or(|s| !rask_stdlib::is_stdlib_span(s))
    });
}

fn effect_warning_to_diagnostic(w: &EffectWarning) -> Diagnostic {
    let mut diag = if w.is_error {
        Diagnostic::error(&w.message)
    } else {
        Diagnostic::warning(&w.message)
    };
    diag = diag.with_code(w.code).with_primary(w.span, &w.label);
    if let Some(fix) = &w.fix {
        diag = diag.with_fix(fix);
    }
    if let Some(why) = &w.why {
        diag = diag.with_why(why);
    }
    diag
}

/// CT60: the promise `comptime func` makes, checked at the definition.
/// A default argument that isn't a compile-time constant (#1537).
fn compile_time_value_to_diagnostic(e: &rask_effects::comptime_purity::CompileTimeValueError) -> Diagnostic {
    use rask_effects::comptime_purity::CompileTimeValue;
    let (what, fix, why) = match &e.what {
        CompileTimeValue::Param { func, param } => (
            format!("the default for parameter `{param}` of `{func}`"),
            format!("write the value itself, or drop the default and pass `{param}` at each call"),
            "a default argument is a compile-time constant, the same rule as a \
             field's default, so it can't do anything that needs the program \
             running [type.structs/FD1, ctrl.comptime/CT7]",
        ),
        CompileTimeValue::Field { field } => (
            format!("the default for field `{field}`"),
            format!("write the value itself, or drop the default and set `{field}` where the struct is built"),
            "a field's default is a compile-time constant, worked out once while \
             compiling, so it can't do anything that needs the program running \
             [type.structs/FD1, std.encoding/E21, ctrl.comptime/CT7]",
        ),
        CompileTimeValue::Block => (
            "this `comptime` block".to_string(),
            format!("drop `comptime` and compute this at run time, or move the {} out", e.effect),
            "a `comptime` block is computed while compiling, so it can't do \
             anything that needs the program running [ctrl.comptime/CT7]",
        ),
    };
    Diagnostic::error(format!("{what} reaches {} at compile time — `{}` does", e.effect, e.via))
        .with_code("E0875")
        .with_primary(e.span, format!("{} isn't available while compiling", e.effect))
        .with_fix(fix)
        .with_why(why.to_string())
}

fn comptime_purity_to_diagnostic(e: &rask_effects::comptime_purity::ComptimePurityError) -> Diagnostic {
    let via = match &e.via {
        Some(call) => format!(" — `{}` does", call),
        None => String::new(),
    };
    let diag = Diagnostic::error(format!(
        "`comptime func {}` reaches {} at compile time{}",
        e.func, e.effect, via
    ))
    .with_code("E0875")
    .with_primary(e.span, format!("{} isn't available while compiling", e.effect))
    .with_fix(format!(
        "drop `comptime` from `{}` and let its callers decide, or do that \
         part at run time and pass the result in",
        e.func
    ))
    .with_why(
        "`comptime func` asserts at the definition what CT6 otherwise checks at \
         each call: that the body stays inside the compile-time subset, \
         transitively. Without the check the keyword bought nothing — the \
         failure surfaced later and elsewhere, as the evaluator not finding a \
         function it had never registered [ctrl.comptime/CT7, CT60]"
            .to_string(),
    );
    if e.via.is_some() && e.span != e.decl_span {
        diag.with_secondary(e.decl_span, "declared `comptime` here")
    } else {
        diag
    }
}

