// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Spec testing command.

use colored::Colorize;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;

use crate::output;

pub fn cmd_test_specs(path: Option<&str>) {
    use rask_spec_test::{extract_tests, has_rk_tests, run_test_with_config, run_rk_package, run_rk_test_file, extract_deps, check_staleness, RunConfig, TestSummary};

    let specs_dir = path.unwrap_or("specs");
    let specs_path = Path::new(specs_dir);

    if !specs_path.exists() {
        eprintln!("{}: specs directory not found: {}", output::error_label(), output::file_path(specs_dir));
        process::exit(1);
    }

    // Blocks and test files run through this binary, on both backends.
    let rask_binary = match std::env::current_exe() {
        Ok(path) => path,
        Err(e) => {
            eprintln!("{}: can't find the running rask binary to run spec tests with: {e}", output::error_label());
            process::exit(1);
        }
    };
    let config = RunConfig { rask_binary };

    let mut summary = TestSummary::default();
    let mut all_results = Vec::new();
    let mut all_deps = Vec::new();

    let all_files = collect_test_files(specs_path);
    let md_files: Vec<_> = all_files.iter().filter(|p| p.extension().map_or(false, |e| e == "md")).collect();
    let rk_files: Vec<_> = all_files.iter().filter(|p| p.extension().map_or(false, |e| e == "rk")).collect();
    summary.files = all_files.len();

    // Run markdown spec tests
    for md_path in &md_files {
        let content = match fs::read_to_string(md_path) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("{}: reading {}: {}", output::error_label(), output::file_path(&md_path.display().to_string()), e);
                continue;
            }
        };

        // Collect dependency headers
        let deps = extract_deps(md_path, &content);
        if !deps.depends.is_empty() || !deps.implemented_by.is_empty() {
            all_deps.push(deps);
        }

        let tests = extract_tests(&md_path, &content);
        if tests.is_empty() {
            continue;
        }

        println!("{}", output::file_path(&md_path.display().to_string()));

        for test in tests {
            let result = run_test_with_config(test, &config);
            print_result(&result, &mut summary, &mut all_results);
        }
        println!();
    }

    // Run .rk test files (files with `test "..." { ... }` blocks)
    let mut rk_results: Vec<rask_spec_test::RkTestResult> = Vec::new();
    let mut packages_run: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for rk_path in &rk_files {
        // A file in a package runs with the rest of it, once per package.
        if let Some(root) = package_root(rk_path) {
            if !packages_run.insert(root.clone())
                || !package_has_tests(&root)
                || package_skipped(&root)
            {
                continue;
            }
            println!("{}", output::file_path(&root.display().to_string()));
            let rk_result = run_rk_package(&root, &config.rask_binary);
            report_rk(&rk_result, &mut summary);
            if !rk_result.interp_ok() || !rk_result.native_ok() {
                rk_results.push(rk_result);
            }
            println!();
            continue;
        }
        let content = match fs::read_to_string(rk_path) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("{}: reading {}: {}", output::error_label(), output::file_path(&rk_path.display().to_string()), e);
                continue;
            }
        };

        if !has_rk_tests(&content) || rask_spec_test::skipped(&content).is_some() {
            continue;
        }

        println!("{}", output::file_path(&rk_path.display().to_string()));
        let rk_result = run_rk_test_file(rk_path, &content, &config);

        report_rk(&rk_result, &mut summary);
        if !rk_result.interp_ok() || !rk_result.native_ok() {
            rk_results.push(rk_result);
        }
        println!();
    }

    // Summary
    println!("{}", output::separator(60));
    println!(
        "{} files, {} tests, {}, {}",
        summary.files,
        summary.total,
        output::passed_count(summary.passed),
        output::failed_count(summary.failed)
    );
    if summary.native_total > 0 {
        let native_label = if summary.native_failed > 0 {
            format!("{}/{} native passed", summary.native_passed, summary.native_total).yellow()
        } else {
            format!("{}/{} native passed", summary.native_passed, summary.native_total).green()
        };
        println!("{}", native_label);
    }

    if !all_results.is_empty() {
        // Separate interp failures from native-only failures
        let interp_fails: Vec<_> = all_results.iter().filter(|r| !r.passed).collect();
        let native_only_fails: Vec<_> = all_results.iter()
            .filter(|r| r.passed && r.native_result.as_ref().map_or(false, |n| !n.passed))
            .collect();

        if !interp_fails.is_empty() {
            println!("\n{}", "Failed tests:".red().bold());
            for result in &interp_fails {
                println!(
                    "  {} {}:{} - {}",
                    output::status_fail(),
                    output::file_path(&result.test.path.display().to_string()),
                    result.test.line,
                    result.message
                );
            }
        }

        if !native_only_fails.is_empty() {
            println!("\n{}", "Native codegen failures (interp passed):".yellow().bold());
            for result in &native_only_fails {
                let nr = result.native_result.as_ref().unwrap();
                println!(
                    "  {} {}:{} - {}",
                    "!".yellow().bold(),
                    output::file_path(&result.test.path.display().to_string()),
                    result.test.line,
                    nr.message,
                );
            }
        }
    }

    // .rk file failures
    if !rk_results.is_empty() {
        let rk_interp_fails: Vec<_> = rk_results.iter().filter(|r| !r.interp_ok()).collect();
        let rk_native_fails: Vec<_> = rk_results.iter().filter(|r| r.interp_ok() && !r.native_ok()).collect();

        if !rk_interp_fails.is_empty() {
            println!("\n{}", "Failed .rk test files (interpreter):".red().bold());
            for r in &rk_interp_fails {
                println!("  {} {} ({}/{})", output::status_fail(), output::file_path(&r.path.display().to_string()), r.interp.passed, r.interp.total());
                for f in &r.interp.failures {
                    println!("       {}", f);
                }
            }
        }

        if !rk_native_fails.is_empty() {
            println!("\n{}", "Native codegen failures in .rk files (interp passed):".yellow().bold());
            for r in &rk_native_fails {
                println!(
                    "  {} {} (native: {}/{})",
                    "!".yellow().bold(),
                    output::file_path(&r.path.display().to_string()),
                    r.native.passed,
                    r.native.total(),
                );
                for f in &r.native.failures {
                    println!("       {}", f);
                }
            }
        }
    }

    // Staleness check — find project root (where .git lives)
    if !all_deps.is_empty() {
        let project_root = find_project_root(specs_path);
        if let Some(root) = project_root {
            let warnings = check_staleness(&all_deps, &root);
            if !warnings.is_empty() {
                println!("\n{}", "Staleness warnings:".yellow().bold());
                for w in &warnings {
                    println!(
                        "  {} {} may be stale",
                        "!".yellow().bold(),
                        output::file_path(&w.spec.display().to_string()),
                    );
                    println!(
                        "    {} {} (modified more recently: {})",
                        w.direction,
                        output::file_path(&w.dependency),
                        w.dep_commit.dimmed(),
                    );
                }
            }
        }
    }

    // Native is what ships, so a native failure fails the run as an
    // interpreter one does, unless the file says it may. A file can also
    // fail with no test failing: it didn't compile, ran no test, or died
    // after its summary.
    if summary.failed > 0 || summary.native_failed > 0 || !rk_results.is_empty() {
        process::exit(1);
    }
}

/// Print a single test result and update summary/failure tracking.
fn print_result(
    result: &rask_spec_test::TestResult,
    summary: &mut rask_spec_test::TestSummary,
    all_results: &mut Vec<rask_spec_test::TestResult>,
) {
    summary.add(result);

    let status = if result.passed {
        output::status_pass()
    } else {
        output::status_fail()
    };

    let native_suffix = match &result.native_result {
        Some(nr) if nr.passed => format!("  native:{}", "ok".green()),
        Some(_nr) => format!("  native:{}", "FAIL".red().bold()),
        None => String::new(),
    };

    println!(
        "  {} line {}: {:?} - {}{}",
        status,
        result.test.line.to_string().dimmed(),
        result.test.expectation,
        result.message,
        native_suffix,
    );

    if let Some(nr) = &result.native_result {
        if !nr.passed {
            println!("       {} {}", "native:".red(), nr.message);
        }
    }

    if !result.passed || result.native_result.as_ref().map_or(false, |n| !n.passed) {
        // Clone the test result for failure tracking
        all_results.push(rask_spec_test::TestResult {
            test: result.test.clone(),
            passed: result.passed,
            message: result.message.clone(),
            native_result: result.native_result.as_ref().map(|n| rask_spec_test::NativeResult {
                passed: n.passed,
                message: n.message.clone(),
                actual_output: n.actual_output.clone(),
            }),
        });
    }
}

/// Walk up from a path to find the project root (directory containing .git).
fn find_project_root(start: &Path) -> Option<PathBuf> {
    let mut dir = if start.is_file() {
        start.parent()?.to_path_buf()
    } else {
        start.to_path_buf()
    };
    loop {
        if dir.join(".git").exists() {
            return Some(dir);
        }
        if !dir.pop() {
            return None;
        }
    }
}

/// Recursively collect all .md and .rk files in a directory.
fn collect_test_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();

    if dir.is_file() {
        let ext = dir.extension().and_then(|e| e.to_str());
        if matches!(ext, Some("md") | Some("rk")) {
            files.push(dir.to_path_buf());
        }
        return files;
    }

    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                files.extend(collect_test_files(&path));
            } else {
                let ext = path.extension().and_then(|e| e.to_str());
                if matches!(ext, Some("md") | Some("rk")) {
                    files.push(path);
                }
            }
        }
    }

    files.sort();
    files
}

/// One leg's line: `interp: 2/3 FAIL`.
fn leg_status(name: &str, leg: &rask_spec_test::LegRun, ok: bool, may_fail: bool) -> String {
    let skipped = if leg.skipped > 0 { format!(", {} skipped", leg.skipped) } else { String::new() };
    let verdict = if !ok {
        "FAIL".red().bold().to_string()
    } else if may_fail && (leg.failed > 0 || !leg.exit_ok) {
        "allowed to fail".yellow().to_string()
    } else {
        "ok".green().to_string()
    };
    format!("{name}: {}/{}{skipped} {verdict}", leg.passed, leg.total())
}

/// Print one `.rk` result and add it to the summary.
fn report_rk(rk_result: &rask_spec_test::RkTestResult, summary: &mut rask_spec_test::TestSummary) {
    let may_fail = rk_result.may_fail.is_some();
    let (interp, native) = (&rk_result.interp, &rk_result.native);
    println!(
        "  {} {}  {}",
        if rk_result.interp_ok() && rk_result.native_ok() { output::status_pass() } else { output::status_fail() },
        leg_status("interp", interp, rk_result.interp_ok(), may_fail),
        leg_status("native", native, rk_result.native_ok(), may_fail),
    );
    for f in &interp.failures {
        println!("       {} {}", "interp:".red(), f);
    }
    for f in &native.failures {
        println!("       {} {}", "native:".red(), f);
    }

    summary.total += interp.total();
    summary.passed += interp.passed;
    summary.native_total += native.total();
    summary.native_passed += native.passed;
    match &rk_result.may_fail {
        None => {
            summary.failed += interp.failed;
            summary.native_failed += native.failed;
        }
        Some(reason) if interp.failed + native.failed > 0 || !interp.exit_ok || !native.exit_ok => {
            println!("       {} may fail here: {}", "note:".yellow(), reason);
        }
        Some(_) => {}
    }
}

/// The package `path` belongs to: the nearest directory above it holding a
/// `rask.toml`.
fn package_root(path: &Path) -> Option<PathBuf> {
    path.ancestors().skip(1).find(|d| d.join("rask.toml").is_file()).map(Path::to_path_buf)
}

/// Whether any file of the package at `root` has a `test` block, in the
/// files `rask test` runs: the directory and those below it, short of a
/// directory that is a package of its own. A package with none is skipped,
/// as a lone file with none is.
fn package_has_tests(root: &Path) -> bool {
    package_files_any(root, &|c| rask_spec_test::has_rk_tests(c))
}

/// Whether any file of the package at `root` carries a `test-specs: skip`
/// marker. A package's tests run together, so one file opting out takes the
/// package with it: a tour step ships with a failing test on purpose.
fn package_skipped(root: &Path) -> bool {
    package_files_any(root, &|c| rask_spec_test::skipped(c).is_some())
}

/// Whether `pred` holds for the source of any `.rk` file `rask test` runs
/// for the package at `root`: the directory and those below it, short of a
/// directory that is a package of its own.
fn package_files_any(root: &Path, pred: &dyn Fn(&str) -> bool) -> bool {
    let Ok(entries) = fs::read_dir(root) else { return false };
    entries.flatten().map(|e| e.path()).any(|p| {
        if p.is_dir() {
            !p.join("rask.toml").is_file() && package_files_any(&p, pred)
        } else {
            p.extension().is_some_and(|e| e == "rk")
                && fs::read_to_string(&p).is_ok_and(|c| pred(&c))
        }
    })
}
