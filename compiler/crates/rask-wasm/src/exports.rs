// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! The exports the page calls. Each one reads the source from `INPUT`, leaves
//! its answer in `RESULT` and returns a status.

use std::ffi::{c_char, c_int, CString};
use std::sync::Mutex;

use rask_compiler::emit::{BackEnd, BuildMode, Entry};
use rask_compiler::{CfgConfig, CompileResult, CompilerConfig};
use rask_diagnostics::{formatter::DiagnosticFormatter, json, Diagnostic};
use rask_runtime_sys::Written;

use crate::text::{ansi_to_html, bench_report, escape_html, test_report};

static INPUT: Mutex<Vec<u8>> = Mutex::new(Vec::new());
static RESULT: Mutex<Vec<u8>> = Mutex::new(Vec::new());

/// A buffer of `len` bytes for the page to write the source into.
#[no_mangle]
pub extern "C" fn rask_input(len: usize) -> *mut u8 {
    let mut input = INPUT.lock().unwrap();
    *input = vec![0; len];
    input.as_mut_ptr()
}

#[no_mangle]
pub extern "C" fn rask_result() -> *const u8 {
    RESULT.lock().unwrap().as_ptr()
}

#[no_mangle]
pub extern "C" fn rask_result_len() -> usize {
    RESULT.lock().unwrap().len()
}

fn source() -> String {
    String::from_utf8_lossy(&INPUT.lock().unwrap()).into_owned()
}

fn answer(text: String, status: c_int) -> c_int {
    *RESULT.lock().unwrap() = text.into_bytes();
    status
}

/// Run the program's `main`: 0 with its output, or 1 with the diagnostics or
/// the output of a run that exited non-zero. Every answer is HTML; colours a
/// program prints become spans.
#[no_mangle]
pub extern "C" fn rask_run() -> c_int {
    let source = source();
    let program = match compile(&source, |_, _| {}).and_then(|r| load(&source, &r, &Entry::Main)) {
        Ok(p) => p,
        Err(e) => return answer(e, 1),
    };
    let (code, output) = run(program);
    let html = output_html(&output);
    match code {
        0 => answer(html, 0),
        code => answer(format!("Program exited with code {code}\n{html}"), 1),
    }
}

/// Status bit `rask_test` sets when the program also has benchmarks, which
/// need a run of their own (`rask_bench`).
const HAS_BENCHMARKS: c_int = 4;

/// Run the program's tests: 0 when they pass, 1 when one fails or the program
/// doesn't compile, 2 when there is nothing to test; `HAS_BENCHMARKS` added
/// when there are benchmarks too.
#[no_mangle]
pub extern "C" fn rask_test() -> c_int {
    let source = source();
    let mut tests = Vec::new();
    let mut comptime = Vec::new();
    let mut has_benchmarks = false;
    let compiled = compile(&source, |decls, _| {
        comptime = decls
            .iter()
            .filter_map(|d| match &d.kind {
                rask_ast::decl::DeclKind::Test(t) if t.is_comptime => Some(t.name.clone()),
                _ => None,
            })
            .collect();
        has_benchmarks = decls.iter().any(|d| matches!(d.kind, rask_ast::decl::DeclKind::Benchmark(_)));
        tests = rask_compiler::runners::extract_tests(decls, None);
    });
    let result = match compiled {
        Ok(r) => r,
        Err(e) => return answer(e, 1),
    };
    let more = if has_benchmarks { HAS_BENCHMARKS } else { 0 };
    if tests.is_empty() {
        if comptime.is_empty() && !has_benchmarks {
            return answer(escape_html("No tests in this program. A test looks like `test \"name\" { … }`."), 2);
        }
        return answer(test_report("", "", &comptime, 0, 0).text, more);
    }
    let program = match load(&source, &result, &Entry::Tests(&tests)) {
        Ok(p) => p,
        Err(e) => return answer(e, 1),
    };
    let mark = record_mark();
    let name = CString::new("RASK_TEST_RECORD_MARK").unwrap();
    let value = CString::new(mark.as_str()).unwrap();
    // SAFETY: the runtime's own setenv, before the program starts.
    unsafe { setenv(name.as_ptr(), value.as_ptr(), 1) };
    let (code, output) = run(program);
    let report = test_report(&plain(&output), &mark, &comptime, tests.len(), code);
    answer(report.text, report.failed as c_int | more)
}

/// Run the program's benchmarks: 0 when they all finish, 1 otherwise.
#[no_mangle]
pub extern "C" fn rask_bench() -> c_int {
    let source = source();
    let mut benchmarks = Vec::new();
    let compiled = compile(&source, |decls, _| {
        benchmarks = rask_compiler::runners::extract_benchmarks(decls, None);
    });
    let program = match compiled.and_then(|r| load(&source, &r, &Entry::Benches(&benchmarks))) {
        Ok(p) => p,
        Err(e) => return answer(e, 1),
    };
    let (code, output) = run(program);
    let report = bench_report(&plain(&output), code);
    answer(report.text, report.failed as c_int)
}

/// After the run trapped (the engine's stack ran out, or a bug): what the
/// program wrote before that, as HTML, in `RESULT`.
#[no_mangle]
pub extern "C" fn rask_output_after_trap() -> c_int {
    answer(output_html(&rask_runtime_sys::take_output()), 1)
}

/// Check without running: the diagnostics as JSON for the editor. Always 0.
#[no_mangle]
pub extern "C" fn rask_check() -> c_int {
    let source = source();
    let output = rask_compiler::check_source(PLAYGROUND, &source, &config());
    let mut sources = rask_ast::SourceMap::new();
    sources.insert_at(0, PLAYGROUND, &source);
    let report = json::to_json_report(&output.diagnostics, &sources, PLAYGROUND, "check");
    answer(serde_json::to_string(&report).unwrap_or_default(), 0)
}

#[no_mangle]
pub extern "C" fn rask_version() -> c_int {
    answer(env!("CARGO_PKG_VERSION").to_string(), 0)
}

extern "C" {
    fn setenv(name: *const c_char, value: *const c_char, overwrite: c_int) -> c_int;
}

#[link(wasm_import_module = "rask")]
extern "C" {
    #[link_name = "now"]
    fn host_now(realtime: c_int) -> f64;
}

/// The mark test records start with, so nothing a test prints can pass for a
/// record. Unguessable enough for a page that runs the reader's own code.
fn record_mark() -> String {
    // SAFETY: a host import with no preconditions.
    let (a, b) = unsafe { (host_now(0), host_now(1)) };
    format!("\x1erask-test-{:016x}:", a.to_bits() ^ b.to_bits().rotate_left(17))
}

/// The file name diagnostics are rendered against. There is no file.
const PLAYGROUND: &str = "<playground>";

/// The machine the playground compiles for.
///
/// Not the host, whose OS is "unknown": `cfg.os` would eliminate every stdlib
/// `comptime if` branch guarded on an OS. The playground is a 64-bit Linux
/// build, interpreted, against a runtime whose OS calls answer "unsupported".
fn cfg() -> CfgConfig {
    CfgConfig::for_target("x86_64", "linux", "gnu", "debug", vec![])
}

fn config() -> CompilerConfig {
    CompilerConfig::new(cfg())
}

/// The frontend through monomorphization, with `transform` given the
/// declarations first (how a test or benchmark runner replaces `main`).
fn compile(
    source: &str,
    transform: impl FnOnce(&mut Vec<rask_ast::decl::Decl>, &rask_compiler::TypedProgram),
) -> Result<CompileResult, String> {
    let output = rask_compiler::compile_source_with(PLAYGROUND, source, &config(), transform);
    if output.has_errors() {
        return Err(render(source, &output.diagnostics));
    }
    output.result.ok_or_else(|| render(source, &output.diagnostics))
}

/// Lower to Cranelift IR and load it into the interpreter, as `rask run
/// --interp` does.
fn load(source: &str, result: &CompileResult, entry: &Entry) -> Result<&'static rask_miri::Program, String> {
    let (program, emitted) = rask_compiler::emit::emit_interp(&BackEnd::of(result), entry, BuildMode::Debug);
    let program = match program {
        Some(p) if emitted.succeeded() => p,
        _ => {
            let mut text = render(source, &emitted.diagnostics);
            for e in &emitted.errors {
                text.push_str(&escape_html(&format!("\nerror: {e}")));
            }
            return Err(text);
        }
    };
    if !program.c_companions.is_empty() {
        return Err(escape_html("C companion files need a native build; the playground can't compile C."));
    }
    rask_miri::load(program.program, &[]).map_err(|e| escape_html(&format!("interpreter: {e}")))
}

/// Run `main` and collect what it printed.
fn run(program: &'static rask_miri::Program) -> (i32, Vec<Written>) {
    let code = rask_miri::run_main(program, &[PLAYGROUND.to_string()]);
    (code, rask_runtime_sys::take_output())
}

/// stdout and stderr together, as a terminal shows them. The test and
/// benchmark runners read their records out of this.
fn plain(output: &[Written]) -> String {
    let bytes: Vec<u8> = output.iter().flat_map(|w| w.bytes.iter().copied()).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// A program's output as HTML, with what went to stderr in its own span.
fn output_html(output: &[Written]) -> String {
    let mut html = String::new();
    for w in output {
        let text = ansi_to_html(&String::from_utf8_lossy(&w.bytes));
        if w.stderr {
            html.push_str(&format!("<span class=\"stderr\">{text}</span>"));
        } else {
            html.push_str(&text);
        }
    }
    html
}

/// Render diagnostics against the editor's buffer.
///
/// A stdlib diagnostic's span indexes its own file: drawn against this source
/// it would point at whatever happens to be at that offset. A stdlib error is
/// a compiler bug rather than the reader's, so it is reported as one.
fn render(source: &str, diagnostics: &[Diagnostic]) -> String {
    // `colored` looks for a terminal, finds none, and writes no colours unless
    // told to; `ansi_to_html` turns them into spans.
    rask_diagnostics::set_color(true);

    let formatter = DiagnosticFormatter::new(source).with_file_name(PLAYGROUND);
    let in_stdlib = |d: &Diagnostic| d.primary_span().is_some_and(rask_compiler::is_stdlib_span);
    let mut report: Vec<String> = diagnostics
        .iter()
        .filter(|d| !in_stdlib(d))
        .map(|d| ansi_to_html(&formatter.format(d)))
        .collect();
    let stdlib: Vec<&Diagnostic> = diagnostics
        .iter()
        .filter(|d| in_stdlib(d) && d.severity == rask_diagnostics::Severity::Error)
        .collect();
    if !stdlib.is_empty() {
        let mut note = String::from(
            "The standard library failed to compile, which is a bug in Rask rather \
             than in this program.\nPlease report it at \
             https://github.com/rask-lang/rask/issues\n\n",
        );
        for d in stdlib {
            note.push_str(&format!("  {}\n", escape_html(&d.message)));
        }
        report.push(note);
    }
    report.join("\n")
}
