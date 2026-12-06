// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Run extracted spec tests through the compiler and (optionally) native codegen.
//!
//! When a `rask_binary` path is provided, `Run` tests execute through both the
//! tree-walk interpreter and native compilation, comparing outputs. This
//! differential testing surfaces codegen/MIR bugs: if the interpreter produces
//! correct output but the native binary doesn't, the bug is in the backend.

use crate::extract::{Expectation, FailStage, SpecTest};
use std::path::PathBuf;

/// Result of running a single spec test.
#[derive(Debug)]
pub struct TestResult {
    /// The test that was run
    pub test: SpecTest,
    /// Whether the interpreter test passed
    pub passed: bool,
    /// Description of what happened (interpreter)
    pub message: String,
    /// Native compilation result (only for Run tests when binary is available)
    pub native_result: Option<NativeResult>,
}

/// Result of native (compiled) execution.
#[derive(Debug)]
pub struct NativeResult {
    /// Whether native output matched expected
    pub passed: bool,
    /// Description of what happened
    pub message: String,
    /// The actual stdout from native execution (for diffing)
    pub actual_output: Option<String>,
}

/// Configuration for the test runner.
#[derive(Debug, Clone, Default)]
pub struct RunConfig {
    /// Path to the `rask` binary for native compilation tests.
    /// When None, native tests are skipped.
    pub rask_binary: Option<PathBuf>,
}

/// Run a single spec test and return the result.
pub fn run_test(test: SpecTest) -> TestResult {
    run_test_with_config(test, &RunConfig::default())
}

/// Run a single spec test with configuration.
pub fn run_test_with_config(test: SpecTest, config: &RunConfig) -> TestResult {
    match test.expectation.clone() {
        Expectation::Compile => run_compile_test(test),
        Expectation::CompileFail(stage) => run_compile_fail_test(test, stage),
        Expectation::Parse => run_parse_test(test),
        Expectation::ParseFail => run_parse_fail_test(test),
        Expectation::Skip => TestResult {
            test,
            passed: true,
            message: "skipped".to_string(),
            native_result: None,
        },
        Expectation::Invalid(spec) => TestResult {
            test,
            passed: false,
            message: if spec.starts_with("compile-fail") {
                format!(
                    "`<!-- test: {spec} -->` needs the pass that does the rejecting: \
                     `compile-fail: lex|parse|resolve|typecheck|ownership`, or \
                     `compile-fail: unbuilt` when the rule is specified and the check \
                     isn't written yet. Without one, \"fails somewhere\" is satisfied by \
                     a fragment naming symbols that don't exist",
                )
            } else {
                format!(
                    "`<!-- test: {spec} -->` is not an annotation — the block is untested. \
                     Use one of: compile, compile-fail: <stage>, parse, parse-fail, skip, \
                     pending, `run | expected`, `run-interp | expected`",
                )
            },
            native_result: None,
        },
        Expectation::Pending => run_pending_test(test),
        Expectation::Run(expected) => run_run_test(test, &expected, config),
        Expectation::RunInterpOnly(expected) => run_run_test_interp_only(test, &expected),
    }
}

/// Canon syntax the compiler hasn't implemented yet. The block is correct as
/// written, so it must not be silently skipped — but it can't compile either.
/// Failing is the expected state; succeeding means the feature landed and the
/// annotation should be promoted to `compile`/`parse`.
fn run_pending_test(test: SpecTest) -> TestResult {
    let lex_result = rask_lexer::Lexer::new(&test.code).tokenize();
    if !lex_result.is_ok() {
        return TestResult {
            test,
            passed: true,
            message: "pending — not yet lexable".to_string(),
            native_result: None,
        };
    }

    let parse_result = rask_parser::Parser::new(lex_result.tokens).parse();
    if !parse_result.is_ok() {
        return TestResult {
            test,
            passed: true,
            message: "pending — not yet parseable".to_string(),
            native_result: None,
        };
    }

    TestResult {
        test,
        passed: false,
        message: "marked `pending` but the compiler accepts it now — promote to `test: parse`"
            .to_string(),
        native_result: None,
    }
}

/// Test that code compiles successfully.
fn run_compile_test(test: SpecTest) -> TestResult {
    match check_front_end(&test.code) {
        Ok(()) => TestResult {
            test,
            passed: true,
            message: "compiled".to_string(),
            native_result: None,
        },
        Err((stage, detail)) => TestResult {
            test,
            passed: false,
            message: format!("{} failed: {}", stage.name(), detail),
            native_result: None,
        },
    }
}

/// Test that code fails to compile at some stage.
fn run_compile_fail_test(test: SpecTest, want: FailStage) -> TestResult {
    let got = first_failing_stage(&test.code);

    // `unbuilt` inverts the test: the rule is specified, the check isn't
    // written, so being accepted is the expected state and a rejection is the
    // news. Same shape as an entry in `tests/pending_features.txt`.
    if want == FailStage::Unbuilt {
        return match got {
            None => TestResult {
                test,
                passed: true,
                message: "unbuilt — compiles today, as recorded".to_string(),
                native_result: None,
            },
            Some(stage) => TestResult {
                test,
                passed: false,
                message: format!(
                    "marked `compile-fail: unbuilt` but it is rejected now, at {} — \
                     the check landed, so name the stage",
                    stage.name(),
                ),
                native_result: None,
            },
        };
    }

    match got {
        Some(stage) if stage == want => TestResult {
            test,
            passed: true,
            message: format!("failed at {} (expected)", stage.name()),
            native_result: None,
        },
        Some(stage) => TestResult {
            test,
            passed: false,
            message: format!(
                "expected the {} pass to reject this, but {} did — a block that \
                 fails earlier than its rule isn't testing the rule",
                want.name(), stage.name(),
            ),
            native_result: None,
        },
        None => TestResult {
            test,
            passed: false,
            message: format!("expected rejection at {}, but it compiled", want.name()),
            native_result: None,
        },
    }
}

/// Run the front end and report the first pass that rejects the code.
fn first_failing_stage(code: &str) -> Option<FailStage> {
    check_front_end(code).err().map(|(stage, _)| stage)
}

/// Lex, parse, desugar, resolve, typecheck, ownership — with the stdlib, the
/// way `rask check` runs them.
///
/// The stdlib is the whole point. Without it these blocks died wherever the
/// missing `Pool`, `Vec` or `File` took them rather than where their own rule
/// is: `with pool[h] as e { pool.remove(h) }` is an ownership rejection, and
/// the runner reported "unknown type `Pool`" from the typechecker. Six spec
/// blocks were marked `skip` for that, which recorded the runner's limit as if
/// it were the language's.
///
/// It stays staged rather than calling `rask_compiler::check_file`: that
/// accumulates every pass's diagnostics into one list, and `compile-fail`
/// blocks name the pass that has to do the rejecting.
fn check_front_end(code: &str) -> Result<(), (FailStage, String)> {
    let lex_result = rask_lexer::Lexer::new(code).tokenize();
    if !lex_result.is_ok() {
        return Err((FailStage::Lex, format!("{:?}", lex_result.errors)));
    }
    let mut parse_result = rask_parser::Parser::new(lex_result.tokens).parse();
    if !parse_result.is_ok() {
        return Err((FailStage::Parse, format!("{:?}", parse_result.errors)));
    }
    let desugared = rask_desugar::desugar(
        &mut parse_result.decls,
        rask_desugar::Desugaring::Program { stdlib: rask_stdlib::StubRegistry::desugar_declarations() },
    );

    let stdlib_bodies = rask_stdlib::StubRegistry::compilable_decls();
    let resolved = match rask_resolve::resolve(rask_resolve::ResolveInput {
        decls: &parse_result.decls,
        stdlib: &stdlib_bodies,
        package: None,
    }) {
        Ok(r) => r,
        Err(errors) => return Err((FailStage::Resolve, format!("{:?}", errors))),
    };

    let stdlib_decls = rask_stdlib::StubRegistry::typecheck_decls();
    let cfg = rask_compiler::CfgConfig::from_host("debug", vec![]);
    let (typed, type_errors) =
        rask_check::typecheck(
            resolved,
            &mut parse_result.decls,
            &stdlib_decls,
            &desugared.operator_calls,
            cfg.target(),
        );
    if !type_errors.is_empty() {
        return Err((FailStage::Typecheck, format!("{:?}", type_errors)));
    }

    let mut typed = typed;
    rask_compiler::attach_ownership_facts(&mut typed, &parse_result.decls, &stdlib_decls);
    let modules = rask_compiler::builtin_modules(&parse_result.decls);
    let found: Vec<_> = rask_compiler::ownership_diagnostics(&parse_result.decls, &typed, modules, &cfg, &[])
        .into_iter()
        .filter(|d| matches!(d.severity, rask_diagnostics::Severity::Error))
        .collect();
    if !found.is_empty() {
        let messages: Vec<&str> = found.iter().map(|d| d.message.as_str()).collect();
        return Err((FailStage::Ownership, messages.join("; ")));
    }
    Ok(())
}

/// Test that code parses successfully (lex + parse only).
fn run_parse_test(test: SpecTest) -> TestResult {
    // Lex
    let lex_result = rask_lexer::Lexer::new(&test.code).tokenize();
    if !lex_result.is_ok() {
        return TestResult {
            test,
            passed: false,
            message: format!("lex failed: {:?}", lex_result.errors),
            native_result: None,
        };
    }

    // Parse
    let parse_result = rask_parser::Parser::new(lex_result.tokens).parse();
    if !parse_result.is_ok() {
        return TestResult {
            test,
            passed: false,
            message: format!("parse failed: {:?}", parse_result.errors),
            native_result: None,
        };
    }

    TestResult {
        test,
        passed: true,
        message: "parsed".to_string(),
        native_result: None,
    }
}

/// Test that code fails to parse.
fn run_parse_fail_test(test: SpecTest) -> TestResult {
    // Lex
    let lex_result = rask_lexer::Lexer::new(&test.code).tokenize();
    if !lex_result.is_ok() {
        return TestResult {
            test,
            passed: true,
            message: "failed at lex (expected)".to_string(),
            native_result: None,
        };
    }

    // Parse
    let parse_result = rask_parser::Parser::new(lex_result.tokens).parse();
    if !parse_result.is_ok() {
        return TestResult {
            test,
            passed: true,
            message: "failed at parse (expected)".to_string(),
            native_result: None,
        };
    }

    TestResult {
        test,
        passed: false,
        message: "expected parse failure, but parsed successfully".to_string(),
        native_result: None,
    }
}

/// Wrap code in a main function, keeping declarations at top level.
///
/// Detects enum, struct, func, extend, interface declarations and keeps them
/// outside main. Remaining statements go inside main.
fn wrap_in_main(code: &str) -> String {
    // Already has main or @entry - use as-is
    if code.contains("func main") || code.contains("@entry") {
        return code.to_string();
    }

    let decl_keywords = [
        "enum ", "struct ", "func ", "extend ", "interface ", "type ",
        "import ", "export ", "public enum ", "public struct ",
        "public func ", "public interface ", "public type ",
    ];

    let mut decls = String::new();
    let mut stmts = String::new();
    let mut in_decl = false;
    let mut brace_depth: i32 = 0;

    for line in code.lines() {
        let trimmed = line.trim();

        // Skip empty lines - add to current section
        if trimmed.is_empty() {
            if in_decl {
                decls.push('\n');
            } else {
                stmts.push('\n');
            }
            continue;
        }

        // At top level (brace_depth == 0), check if this starts a declaration
        if brace_depth == 0 && !in_decl {
            let is_decl = decl_keywords.iter().any(|kw| trimmed.starts_with(kw));
            if is_decl {
                in_decl = true;
            }
        }

        // Track braces
        for c in trimmed.chars() {
            match c {
                '{' => brace_depth += 1,
                '}' => brace_depth -= 1,
                _ => {}
            }
        }

        if in_decl {
            decls.push_str(line);
            decls.push('\n');
            // Declaration ends when braces balance back to 0
            if brace_depth == 0 {
                in_decl = false;
            }
        } else {
            stmts.push_str(line);
            stmts.push('\n');
        }
    }

    // Combine: declarations at top level, statements in main
    let decls = decls.trim_end();
    let stmts = stmts.trim_end();

    if stmts.is_empty() && decls.is_empty() {
        "func main() {}".to_string()
    } else if stmts.is_empty() {
        format!("{}\n\nfunc main() {{}}", decls)
    } else if decls.is_empty() {
        format!("func main() {{\n{}\n}}", stmts)
    } else {
        format!("{}\n\nfunc main() {{\n{}\n}}", decls, stmts)
    }
}

/// Run a test through interpreter only (escape hatch for unimplemented codegen).
fn run_run_test_interp_only(test: SpecTest, expected: &str) -> TestResult {
    let (passed, message) = run_interpreter(&test.code, expected);
    TestResult {
        test,
        passed,
        message,
        native_result: None,
    }
}

/// Run a test through both interpreter and native compilation.
fn run_run_test(test: SpecTest, expected: &str, config: &RunConfig) -> TestResult {
    let (interp_passed, interp_message) = run_interpreter(&test.code, expected);

    let native_result = config.rask_binary.as_ref().map(|binary| {
        run_native(&test.code, expected, binary)
    });

    TestResult {
        test,
        passed: interp_passed,
        message: interp_message,
        native_result,
    }
}

/// Check a block the way `rask check` would, as one file. The message is the
/// first few errors when it doesn't check.
fn check(code: &str) -> Result<rask_compiler::CheckResult, String> {
    let config = rask_compiler::CompilerConfig::new(rask_compiler::CfgConfig::from_host("debug", vec![]));
    let output = rask_compiler::check_source("spec.rk", code, &config);
    if output.has_errors() {
        let errors: Vec<String> = output
            .diagnostics
            .iter()
            .filter(|d| matches!(d.severity, rask_diagnostics::Severity::Error))
            .take(3)
            .map(|d| d.message.clone())
            .collect();
        return Err(format!("check failed: {}", errors.join("; ")));
    }
    output.result.ok_or_else(|| "check failed".to_string())
}

/// Run code through the tree-walk interpreter and compare output.
fn run_interpreter(code: &str, expected: &str) -> (bool, String) {
    let code = wrap_in_main(code);
    let checked = match check(&code) {
        Ok(checked) => checked,
        Err(message) => return (false, message),
    };

    // Run with captured output, on what the checker resolved, as
    // `rask run --interp` does.
    let (mut interp, output_buffer) = rask_interp::Interpreter::with_captured_output();
    rask_compiler::prepare_interpreter(&mut interp, &checked);
    let decls = rask_compiler::program_decls(&checked.decls, Some(&checked.typed));

    match interp.run(&decls) {
        Ok(_) => {
            let actual = output_buffer.lock().unwrap();
            let actual_trimmed = actual.trim_end();
            let expected_trimmed = expected.trim_end();

            if actual_trimmed == expected_trimmed {
                (true, "output matched".to_string())
            } else {
                (false, format!(
                    "output mismatch:\n  expected: {:?}\n  actual:   {:?}",
                    expected_trimmed, actual_trimmed
                ))
            }
        }
        Err(e) => (false, format!("runtime error: {}", e)),
    }
}

/// Run code through native compilation and compare output.
///
/// Writes code to a temp file, invokes `rask run <file>` (which defaults to
/// native compilation), captures stdout.
fn run_native(code: &str, expected: &str, rask_binary: &std::path::Path) -> NativeResult {
    let code = wrap_in_main(code);

    // Write to temp file
    let tmp_dir = std::env::temp_dir();
    let id = std::process::id();
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_file = tmp_dir.join(format!("rask_spec_{}_{}.rk", id, ts));

    if let Err(e) = std::fs::write(&tmp_file, &code) {
        return NativeResult {
            passed: false,
            message: format!("failed to write temp file: {}", e),
            actual_output: None,
        };
    }

    // Run native compilation (rask run defaults to native)
    let result = std::process::Command::new(rask_binary)
        .arg("run")
        .arg(&tmp_file)
        .output();

    // Clean up temp file
    let _ = std::fs::remove_file(&tmp_file);

    match result {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout).to_string();
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            let actual_trimmed = stdout.trim_end();
            let expected_trimmed = expected.trim_end();

            if !output.status.success() {
                NativeResult {
                    passed: false,
                    message: format!(
                        "native exited with {}: {}",
                        output.status.code().unwrap_or(-1),
                        stderr.lines().take(3).collect::<Vec<_>>().join("; "),
                    ),
                    actual_output: Some(stdout),
                }
            } else if actual_trimmed == expected_trimmed {
                NativeResult {
                    passed: true,
                    message: "native matched".to_string(),
                    actual_output: Some(stdout),
                }
            } else {
                NativeResult {
                    passed: false,
                    message: format!(
                        "native output mismatch:\n  expected: {:?}\n  actual:   {:?}",
                        expected_trimmed, actual_trimmed,
                    ),
                    actual_output: Some(stdout),
                }
            }
        }
        Err(e) => NativeResult {
            passed: false,
            message: format!("failed to run rask binary: {}", e),
            actual_output: None,
        },
    }
}

/// Run a `.rk` file's test blocks through the interpreter.
///
/// Returns (passed, total, failures) where failures is a list of test names.
fn run_rk_tests_interp(source: &str) -> (usize, usize, Vec<String>) {
    let checked = match check(source) {
        Ok(checked) => checked,
        Err(message) => return (0, 1, vec![message]),
    };

    let mut interp = rask_interp::Interpreter::new();
    rask_compiler::prepare_interpreter(&mut interp, &checked);
    let decls = rask_compiler::program_decls(&checked.decls, Some(&checked.typed));
    let results = interp.run_tests(&decls, None);

    let total = results.len();
    let mut passed = 0;
    let mut failures = Vec::new();
    for r in &results {
        if r.passed {
            passed += 1;
        } else {
            let err_msg = r.errors.first().map(|e| e.as_str()).unwrap_or("failed");
            failures.push(format!("{}: {}", r.name, err_msg));
        }
    }
    (passed, total, failures)
}

/// Run a `.rk` file's test blocks natively via `rask test <file>`.
///
/// Returns (passed, total, failures).
fn run_rk_tests_native(path: &std::path::Path, rask_binary: &std::path::Path) -> (usize, usize, Vec<String>) {
    let result = std::process::Command::new(rask_binary)
        .arg("test")
        .arg(path)
        .output();

    match result {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);

            // Parse test results from output
            // Native test output format: "  ✓ test name" or "  ✗ test name"
            let mut passed = 0;
            let mut total = 0;
            let mut failures = Vec::new();

            for line in stderr.lines().chain(stdout.lines()) {
                let trimmed = line.trim();
                if trimmed.contains("✓") && trimmed.contains("test ") {
                    total += 1;
                    passed += 1;
                } else if trimmed.contains("✗") && trimmed.contains("test ") {
                    total += 1;
                    failures.push(trimmed.to_string());
                }
            }

            // If we couldn't parse output, check exit code
            if total == 0 {
                if output.status.success() {
                    // Probably compiled and tests passed but we couldn't parse
                    (1, 1, vec![])
                } else {
                    let err_preview: String = stderr.lines()
                        .filter(|l| !l.contains("warning:"))
                        .take(3)
                        .collect::<Vec<_>>()
                        .join("; ");
                    (0, 1, vec![format!("native test failed (exit {}): {}", output.status.code().unwrap_or(-1), err_preview)])
                }
            } else {
                (passed, total, failures)
            }
        }
        Err(e) => (0, 1, vec![format!("failed to run rask binary: {}", e)]),
    }
}

/// Result of running a `.rk` test file through both backends.
#[derive(Debug)]
pub struct RkTestResult {
    /// Path to the .rk file
    pub path: std::path::PathBuf,
    /// Interpreter: (passed, total)
    pub interp_passed: usize,
    pub interp_total: usize,
    pub interp_failures: Vec<String>,
    /// Native: (passed, total) — None if binary unavailable
    pub native_passed: Option<usize>,
    pub native_total: Option<usize>,
    pub native_failures: Vec<String>,
    /// Why the file's native run is allowed to fail, from its
    /// `// test-specs: native may fail …` line.
    pub native_may_fail: Option<String>,
}

impl RkTestResult {
    pub fn interp_ok(&self) -> bool {
        self.interp_passed == self.interp_total && self.interp_total > 0
    }
    pub fn native_ok(&self) -> bool {
        if self.native_may_fail.is_some() {
            return true;
        }
        match (self.native_passed, self.native_total) {
            (Some(p), Some(t)) => p == t && t > 0,
            _ => true, // Not run
        }
    }
}

/// Run a `.rk` file through both interpreter and native test runners.
pub fn run_rk_test_file(path: &std::path::Path, source: &str, config: &RunConfig) -> RkTestResult {
    let native_may_fail = crate::extract::native_may_fail(source);
    let (ip, it, ifails) = run_rk_tests_interp(source);

    let (np, nt, nfails) = if let Some(binary) = &config.rask_binary {
        let (p, t, f) = run_rk_tests_native(path, binary);
        (Some(p), Some(t), f)
    } else {
        (None, None, vec![])
    };

    RkTestResult {
        path: path.to_path_buf(),
        interp_passed: ip,
        interp_total: it,
        interp_failures: ifails,
        native_passed: np,
        native_total: nt,
        native_failures: nfails,
        native_may_fail,
    }
}

/// A package's tests, run once as the package on both backends.
///
/// A file in a package isn't a program on its own: it uses what its sibling
/// files declare. Run file by file, the interpreter couldn't find those
/// names, and the native runner reported a fifteen-test package as one
/// passing test. Both runs go through the `rask` binary, which loads the
/// whole package.
pub fn run_rk_package(root: &std::path::Path, rask_binary: &std::path::Path) -> RkTestResult {
    let (ip, it, ifails) = run_package_tests(root, rask_binary, true);
    let (np, nt, nfails) = run_package_tests(root, rask_binary, false);
    RkTestResult {
        path: root.to_path_buf(),
        interp_passed: ip,
        interp_total: it,
        interp_failures: ifails,
        native_passed: Some(np),
        native_total: Some(nt),
        native_failures: nfails,
        native_may_fail: None,
    }
}

/// `(passed, total, failures)` from `rask test [--interp] <root>`, read off
/// its summary line (`15 tests, 14 passed, 0 failed, 1 skipped`). A skipped
/// test counts as neither. A run that exits non-zero passed nothing, whatever
/// its summary says.
fn run_package_tests(
    root: &std::path::Path,
    rask_binary: &std::path::Path,
    interp: bool,
) -> (usize, usize, Vec<String>) {
    let mut cmd = std::process::Command::new(rask_binary);
    cmd.arg("test");
    if interp {
        cmd.arg("--interp");
    }
    let output = match cmd.arg(root).output() {
        Ok(o) => o,
        Err(e) => return (0, 1, vec![format!("failed to run rask binary: {}", e)]),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines: Vec<&str> = stdout.lines().chain(stderr.lines()).collect();
    let count = |line: &str, word: &str| -> Option<usize> {
        let words: Vec<&str> = line.split(|c: char| c == ',' || c.is_whitespace()).filter(|w| !w.is_empty()).collect();
        words.windows(2).find(|w| w[1] == word).and_then(|w| w[0].parse().ok())
    };
    let summary = lines.iter().rev().find(|l| l.contains(" tests,") && l.contains(" passed"));
    let failures: Vec<String> = lines
        .iter()
        .map(|l| l.trim())
        .filter(|l| l.starts_with('\u{2717}'))
        .map(|l| l.to_string())
        .collect();
    match summary {
        // A run can print a clean summary and still fail after it: a false
        // claim, a leak check, a crash on the way out. The exit code decides.
        Some(_) if !output.status.success() => {
            let mut failures = failures;
            failures.push(format!("rask test exited {} after its summary", output.status.code().unwrap_or(-1)));
            let total = summary.and_then(|l| count(l, "tests")).unwrap_or(1).max(1);
            (0, total, failures)
        }
        Some(line) => {
            let passed = count(line, "passed").unwrap_or(0);
            let failed = count(line, "failed").unwrap_or(0);
            (passed, passed + failed, failures)
        }
        None => {
            let preview: String = stderr
                .lines()
                .filter(|l| l.starts_with("error"))
                .take(3)
                .collect::<Vec<_>>()
                .join("; ");
            (0, 1, vec![format!("package test run failed (exit {}): {}", output.status.code().unwrap_or(-1), preview)])
        }
    }
}

/// Summary statistics for a test run.
#[derive(Debug, Default)]
pub struct TestSummary {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub files: usize,
    /// Native tests attempted
    pub native_total: usize,
    /// Native tests passed
    pub native_passed: usize,
    /// Native tests failed
    pub native_failed: usize,
}

impl TestSummary {
    pub fn add(&mut self, result: &TestResult) {
        self.total += 1;
        if result.passed {
            self.passed += 1;
        } else {
            self.failed += 1;
        }
        if let Some(native) = &result.native_result {
            self.native_total += 1;
            if native.passed {
                self.native_passed += 1;
            } else {
                self.native_failed += 1;
            }
        }
    }
}
