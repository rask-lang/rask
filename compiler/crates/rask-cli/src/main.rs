// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Rask CLI - REPL and file runner.

mod commands;
mod flags;
mod help;
mod output;

use colored::Colorize;
use rask_diagnostics::{formatter::DiagnosticFormatter, json, Diagnostic};
use std::env;
use std::fs;
use std::path::Path;
use std::process;

/// Output format for diagnostics.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Format {
    /// Rich terminal output with colors and underlines.
    Human,
    /// Structured JSON for IDEs and AI agents.
    Json,
}

/// Everything a diagnostic's `file_id` might point at: the files being
/// compiled at their own ids, plus the stdlib's stubs at their reserved ones.
///
/// The stdlib half matters because its bodies are type-checked with every
/// program. Without it a diagnostic raised inside one carried a stdlib byte
/// offset and got resolved against the user's file — `examples/19_unsafe.rk:152`
/// on a 151-line program, quoting a blank line.
fn sources_for(files: &[(String, &str)]) -> rask_ast::SourceMap {
    let mut map = rask_ast::SourceMap::new();
    for (i, (name, text)) in files.iter().enumerate() {
        map.insert_at(i as u16, name.clone(), *text);
    }
    for (name, text, id) in rask_stdlib::stubs::stub_sources() {
        map.insert_at(id, format!("stdlib/{}", name), text);
    }
    map
}

fn show_diagnostic(source: &str, file_name: &str, diagnostic: &Diagnostic) {
    let sources = sources_for(&[(file_name.to_string(), source)]);
    let formatter = DiagnosticFormatter::new(source)
        .with_file_name(file_name)
        .with_sources(&sources);
    eprintln!("{}", formatter.format(diagnostic));
}

/// Render a diagnostic against multiple source files, matching by span.
pub(crate) fn show_diagnostic_multi(
    diagnostic: &Diagnostic,
    source_files: &[(std::path::PathBuf, String)],
) {
    let named: Vec<(String, &str)> = source_files
        .iter()
        .map(|(path, text)| (path.to_string_lossy().into_owned(), text.as_str()))
        .collect();
    let sources = sources_for(&named);

    // The primary label picks which file heads the report; the formatter
    // resolves every label through the map, so a span from another file in the
    // package — or from a stdlib body — lands on its own text either way.
    let primary_label = diagnostic.labels.iter()
        .find(|l| l.style == rask_diagnostics::LabelStyle::Primary)
        .or_else(|| diagnostic.labels.first());
    match primary_label.and_then(|l| sources.get(l.span.file_id)) {
        Some(file) => {
            let fmt = DiagnosticFormatter::new(&file.text)
                .with_file_name(&file.name)
                .with_sources(&sources);
            eprintln!("{}", fmt.format(diagnostic));
        }
        // No span to head the report with — an error about the program as a
        // whole, like an instantiation that never ends. The formatter still
        // gives it its code, notes and help; only the snippet is missing.
        None => {
            let fmt = DiagnosticFormatter::new("").with_sources(&sources);
            eprintln!("{}", fmt.format(diagnostic));
        }
    }
}

/// Show multiple diagnostics. In JSON mode, emit a single structured report.
pub(crate) fn show_diagnostics(
    diagnostics: &[Diagnostic],
    source: &str,
    file: &str,
    phase: &str,
    format: Format,
) {
    match format {
        Format::Human => {
            for d in diagnostics {
                show_diagnostic(source, file, d);
            }
        }
        Format::Json => {
            let sources = sources_for(&[(file.to_string(), source)]);
            let report = json::to_json_report(diagnostics, &sources, file, phase);
            println!("{}", json::to_json_string(&report));
        }
    }
}

/// Display all diagnostics from a pipeline output and exit on errors.
///
/// Uses the source_files from CheckResult for multi-file diagnostic display,
/// or falls back to file_path for single-source display. Returns the result
/// if the pipeline succeeded, or exits with code 1 if there were errors.
pub(crate) fn display_pipeline_output<T>(
    output: &rask_compiler::PipelineOutput<T>,
    source_files: &[(std::path::PathBuf, String)],
    format: Format,
) {
    // Built once, and only when there's a JSON report to place spans in.
    let sources = (matches!(format, Format::Json) && !output.diagnostics.is_empty()).then(|| {
        let named: Vec<(String, &str)> = source_files
            .iter()
            .map(|(p, text)| (p.to_string_lossy().into_owned(), text.as_str()))
            .collect();
        sources_for(&named)
    });
    for d in &output.diagnostics {
        match format {
            Format::Human => {
                // By file id even for one file: a span may point into an
                // imported C header's translation, which isn't that file.
                if !source_files.is_empty() {
                    show_diagnostic_multi(d, source_files);
                } else {
                    eprintln!("{}: {}", self::output::severity_label(d.severity), d.message);
                }
            }
            Format::Json => {
                // For JSON, emit each diagnostic individually for now
                if let (Some((path, _)), Some(sources)) = (source_files.first(), &sources) {
                    let report = json::to_json_report(
                        std::slice::from_ref(d),
                        sources,
                        &path.to_string_lossy(),
                        "check",
                    );
                    println!("{}", json::to_json_string(&report));
                }
            }
        }
    }
}

/// Opt-in warnings from `--warn <name>`, for every command that compiles.
static OPT_IN_WARNINGS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

/// Read every `--warn <name>` / `--warn=<name>`, refusing a name nothing answers
/// to: a misspelled one would turn nothing on, and look exactly like a program
/// that never trips the warning.
fn set_opt_in_warnings(cli_args: &[String]) {
    let mut names = Vec::new();
    let mut i = 0;
    while i < cli_args.len() {
        let a = cli_args[i].as_str();
        let name = if a == "--warn" {
            i += 1;
            match cli_args.get(i) {
                Some(n) => n.as_str(),
                None => {
                    eprintln!("{}: `--warn` needs a warning name", output::error_label());
                    process::exit(1);
                }
            }
        } else if let Some(n) = a.strip_prefix("--warn=") {
            n
        } else {
            i += 1;
            continue;
        };
        if !rask_ast::allow_names::is_known_opt_in(name) {
            let known = rask_ast::allow_names::OPT_IN_WARNINGS.join(", ");
            match rask_ast::allow_names::nearest_opt_in(name) {
                Some(s) => eprintln!("{}: `--warn {}` names nothing; did you mean `--warn {}`?", output::error_label(), name, s),
                None => eprintln!("{}: `--warn {}` names nothing. Known: {}", output::error_label(), name, known),
            }
            process::exit(1);
        }
        names.push(name.to_string());
        i += 1;
    }
    let _ = OPT_IN_WARNINGS.set(names);
}

/// The compiler config every command builds: the target, and the warnings
/// `--warn` turned on.
pub(crate) fn compiler_config(cfg: rask_compiler::CfgConfig) -> rask_compiler::CompilerConfig {
    let mut config = rask_compiler::CompilerConfig::new(cfg);
    config.warn = OPT_IN_WARNINGS.get().cloned().unwrap_or_default();
    config
}

/// Run check_file, display all diagnostics, exit on errors. Returns CheckResult on success.
pub(crate) fn run_check_or_exit(path: &str, format: Format) -> rask_compiler::CheckResult {
    match run_check(path, format) {
        Ok(result) => result,
        Err(err_count) => {
            if format == Format::Human {
                eprintln!("\n{}", self::output::banner_fail("Check", err_count));
            }
            process::exit(1);
        }
    }
}

/// Like `run_check_or_exit` but returns the error count instead of exiting.
/// Diagnostics are still displayed. Use this for multi-file iteration where
/// one file's failure shouldn't stop the rest.
pub(crate) fn run_check(
    path: &str,
    format: Format,
) -> Result<rask_compiler::CheckResult, usize> {
    let (output, source_files) = check_with_sources(path);
    display_pipeline_output(&output, &source_files, format);

    if output.has_errors() {
        let err_count = output.diagnostics.iter()
            .filter(|d| matches!(d.severity, rask_diagnostics::Severity::Error))
            .count();
        return Err(err_count);
    }

    Ok(output.result.unwrap())
}

/// Check `path` and return the output with the sources its diagnostics point
/// into, for a caller that decides itself how to show them.
pub(crate) fn check_with_sources(
    path: &str,
) -> (rask_compiler::PipelineOutput<rask_compiler::CheckResult>, Vec<(std::path::PathBuf, String)>) {
    let config = compiler_config(rask_compiler::CfgConfig::from_host(&rask_ast::Profile::debug(), vec![]));
    let output = rask_compiler::check_file(path, &config);

    let source_files: Vec<(std::path::PathBuf, String)> = if !output.source_files.is_empty() {
        output.source_files.clone()
    } else if let Some(ref r) = output.result {
        r.source_files.clone()
    } else {
        match fs::read_to_string(path) {
            Ok(s) => vec![(std::path::PathBuf::from(path), s)],
            Err(_) => vec![],
        }
    };
    (output, source_files)
}

fn main() {
    // Rust ignores SIGPIPE, so `rask check x | head` turned the closed pipe
    // into a panic from `println!` (exit 101). A command-line tool should end
    // quietly when its reader goes away, like every other one in the pipe.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    output::init();
    rask_manifest::install();
    let args: Vec<String> = env::args().collect();

    if args.len() < 2 {
        help::print_usage();
        return;
    }

    // Parse --format json / --json flag
    let format = if args.iter().any(|a| a == "--format=json" || a == "--json") {
        Format::Json
    } else if let Some(pos) = args.iter().position(|a| a == "--format") {
        if args.get(pos + 1).map(|s| s.as_str()) == Some("json") {
            Format::Json
        } else {
            Format::Human
        }
    } else {
        Format::Human
    };

    // Split at -- delimiter
    let delimiter_pos = args.iter().position(|a| a == "--");
    let (cli_args, prog_args) = match delimiter_pos {
        Some(pos) => {
            let cli = &args[..pos];
            let prog = &args[pos + 1..];  // Skip the "--" itself
            (cli, prog)
        }
        None => (&args[..], &[] as &[String])
    };

    set_opt_in_warnings(cli_args);
    let claims_opts = claims_options(cli_args);
    commands::claims::set_options(claims_opts);

    // Filter out format and --warn flags for command dispatch
    let cmd_args: Vec<&str> = cli_args
        .iter()
        .enumerate()
        .filter(|(i, a)| {
            let s = a.as_str();
            if s == "--format=json" || s == "--json" || s.starts_with("--warn=") || s == "--claims=strict" {
                return false;
            }
            if s == "--format" || s == "--warn" || s == "--claim-seeds" {
                return false;
            }
            if *i > 0 && (cli_args[i - 1] == "--format" || cli_args[i - 1] == "--warn" || cli_args[i - 1] == "--claim-seeds") {
                return false;
            }
            true
        })
        .map(|(_, a)| a.as_str())
        .collect();

    if cmd_args.len() < 2 {
        help::print_usage();
        return;
    }

    flags::refuse_unknown_flags(&cmd_args);

    match cmd_args[1] {
        "lex" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_lex_help();
                return;
            }
            if cmd_args.len() < 3 {
                eprintln!("{}: missing file argument", output::error_label());
                eprintln!("{}: {} {} {}", "Usage".yellow(), output::command("rask"), output::command("lex"), output::arg("<file.rk>"));
                process::exit(1);
            }
            commands::phase::cmd_lex(cmd_args[2], format);
        }
        "parse" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_parse_help();
                return;
            }
            if cmd_args.len() < 3 {
                eprintln!("{}: missing file argument", output::error_label());
                eprintln!("{}: {} {} {}", "Usage".yellow(), output::command("rask"), output::command("parse"), output::arg("<file.rk>"));
                process::exit(1);
            }
            commands::phase::cmd_parse(cmd_args[2], format);
        }
        "resolve" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_resolve_help();
                return;
            }
            if cmd_args.len() < 3 {
                eprintln!("{}: missing file argument", output::error_label());
                eprintln!("{}: {} {} {}", "Usage".yellow(), output::command("rask"), output::command("resolve"), output::arg("<file.rk>"));
                process::exit(1);
            }
            commands::phase::cmd_resolve(cmd_args[2], format);
        }
        "typecheck" | "check" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_typecheck_help();
                return;
            }
            let verbose = cmd_args.contains(&"--verbose") || cmd_args.contains(&"-v");
            let claims = cmd_args.contains(&"--claims") || claims_opts.strict || claims_opts.extra_seeds > 0;
            // Like `run` and `build`: no path means the package you're in.
            let target = find_positional_arg(&cmd_args, 2, &[]).unwrap_or(".");
            let checked = commands::analysis::cmd_typecheck(target, format, verbose);
            if !commands::api_file::compare(&checked, format) {
                process::exit(1);
            }
            // `rask check` doesn't generate code, so it only type-checks the
            // claims; `--claims` builds and runs them (type.claims/R1).
            let mode = if claims {
                commands::claims::ClaimsMode::Run
            } else {
                commands::claims::ClaimsMode::Check
            };
            if std::path::Path::new(target).is_dir()
                && commands::claims::check_package_claims(target, format, mode)
                    == commands::claims::ClaimsOutcome::Failed
            {
                process::exit(1);
            }
        }
        "annotate" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_annotate_help();
                return;
            }
            let Some(path) = find_positional_arg(&cmd_args, 2, &["--diff"]) else {
                eprintln!("{}: missing file or directory argument", output::error_label());
                eprintln!("{}: {} {} {}", "Usage".yellow(), output::command("rask"), output::command("annotate"), output::arg("<file.rk | dir> [--diff <rev>] [--all] [--json]"));
                process::exit(1);
            };
            let opts = commands::annotate::Options {
                diff: extract_flag_value(&cmd_args, "--diff"),
                all: cmd_args.contains(&"--all"),
            };
            commands::annotate::cmd_annotate(path, opts, format);
        }
        "unsafe" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_unsafe_help();
                return;
            }
            if cmd_args.len() < 3 {
                eprintln!("{}: missing file or directory argument", output::error_label());
                eprintln!("{}: {} {} {}", "Usage".yellow(), output::command("rask"), output::command("unsafe"), output::arg("<file.rk | dir>"));
                process::exit(1);
            }
            commands::analysis::cmd_unsafe_report(cmd_args[2], format);
        }
        "run" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_run_help();
                return;
            }
            let verbose = cmd_args.contains(&"--verbose") || cmd_args.contains(&"-v");
            let link_libs = extract_repeated_flag(&cmd_args, "--link-lib");
            let link_objs = extract_repeated_flag(&cmd_args, "--link-obj");
            let link_opts = commands::link::LinkOptions { libs: link_libs, objects: link_objs, search_paths: vec![], keeps_binary: false, sim: false };
            let file = find_positional_arg(&cmd_args, 2, &["--link-lib", "--link-obj", "--profile", "--target"])
                .unwrap_or(".");

            // The interpreter loads a package directory the same way it loads
            // a file, so `--interp` decides first. Checking for a directory
            // first sent `rask run <dir> --interp` native without a word.
            let interp = cmd_args.contains(&"--interp");
            if interp && cmd_args.contains(&"--native") {
                eprintln!("{}: `--interp` and `--native` choose different backends; pass one", output::error_label());
                process::exit(1);
            }
            if interp {
                let mut program_args: Vec<String> = vec![file.to_string()];
                program_args.extend(prog_args.iter().map(|s| s.to_string()));
                let profile = if Path::new(file).is_dir() {
                    commands::build::resolve_profile(Path::new(file), &requested_profile(&cmd_args))
                } else {
                    single_file_profile(&cmd_args)
                };
                commands::codegen::cmd_run_interp(file, program_args, format, &profile);
            } else if Path::new(file).is_dir() {
                let target = extract_flag_value(&cmd_args, "--target");
                let opts = commands::build::BuildOptions {
                    profile: requested_profile(&cmd_args),
                    verbose,
                    target,
                    no_cache: false,
                    force: false,
                    no_default_features: cmd_args.contains(&"--no-default-features"),
                };
                let run_args: Vec<String> = prog_args.iter().map(|s| s.to_string()).collect();
                commands::run::cmd_run_project(file, run_args, opts);
            } else {
                let native_args: Vec<String> = prog_args.iter().map(|s| s.to_string()).collect();
                commands::run::cmd_run_native(file, native_args, format, &link_opts, &single_file_profile(&cmd_args));
            }
        }
        "compile" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_compile_help();
                return;
            }
            if cmd_args.len() < 3 {
                eprintln!("{}: missing file argument", output::error_label());
                eprintln!("{}: {} {} {}", "Usage".yellow(), output::command("rask"), output::command("compile"), output::arg("<file.rk>"));
                process::exit(1);
            }
            let profile = single_file_profile(&cmd_args);
            let output_path = extract_flag_value(&cmd_args, "-o");
            let target = extract_flag_value(&cmd_args, "--target");
            let link_libs = extract_repeated_flag(&cmd_args, "--link-lib");
            let link_objs = extract_repeated_flag(&cmd_args, "--link-obj");
            let link_opts = commands::link::LinkOptions { libs: link_libs, objects: link_objs, search_paths: vec![], keeps_binary: true, sim: false };
            let dump_mir = cmd_args.contains(&"--dump-mir");
            let file_arg = find_positional_arg(&cmd_args, 2, &["-o", "--link-lib", "--link-obj", "--target"]);
            let file = match file_arg {
                Some(f) => f,
                None => {
                    eprintln!("{}: missing file argument", output::error_label());
                    process::exit(1);
                }
            };
            if dump_mir {
                commands::codegen::cmd_dump_mir(file, format, &profile, target.as_deref());
            } else {
                commands::codegen::cmd_compile(file, output_path.as_deref(), format, false, &link_opts, &profile, target.as_deref());
            }
        }
        "test" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_test_help();
                return;
            }
            let filter = extract_filter(&cmd_args);
            let sim = cmd_args.contains(&"--sim");
            // These three were accepted and did nothing — `--verbose` had
            // nothing to add (every test name is printed already), and the
            // other two are switches for features that aren't built. A flag
            // that lies is worse than one that isn't there, and silently
            // ignoring it is worse still: `--seed 5` would have left `5` to be
            // read as the file. They come back with T7 and T8.
            for dead in ["--verbose", "--sequential", "--seed"] {
                // Under sim, `--seed` is the sim seed (sim/I2).
                if sim && dead == "--seed" {
                    continue;
                }
                if cmd_args.contains(&dead) {
                    let why = match dead {
                        "--verbose" => "every test name is printed already",
                        "--sequential" => "tests run sequentially; parallel execution isn't built (std.testing/T7)",
                        _ => "random test ordering isn't built (std.testing/T8); \
                              the seed of a sim run goes with `--sim`",
                    };
                    eprintln!(
                        "{}: `rask test` has no `{}` — {}",
                        output::error_label(),
                        dead,
                        why,
                    );
                    process::exit(1);
                }
            }
            if !sim {
                if cmd_args.contains(&"--trace") {
                    eprintln!(
                        "{}: `--trace` records a sim schedule — add `--sim` and the `--seed` to replay",
                        output::error_label(),
                    );
                    process::exit(1);
                }
                for flag in ["--seeds", "--keep-going", "--max-steps"] {
                    if cmd_args.contains(&flag) {
                        eprintln!(
                            "{}: `{}` searches seeds, which only sim mode has — add `--sim`",
                            output::error_label(),
                            flag,
                        );
                        process::exit(1);
                    }
                }
            }
            let file = find_positional_arg(&cmd_args, 2, &["-f", "--seed", "--seeds", "--max-steps", "--trace", "--target"])
                .unwrap_or(".");
            let interp = cmd_args.contains(&"--interp");
            let target = extract_flag_value(&cmd_args, "--target");
            if cmd_args.contains(&"--dump-mir") {
                if interp || sim {
                    eprintln!(
                        "{}: `--dump-mir` prints the MIR native tests compile from — drop `{}`",
                        output::error_label(),
                        if interp { "--interp" } else { "--sim" },
                    );
                    process::exit(1);
                }
                commands::codegen::cmd_test_dump_mir(file, filter.as_deref(), format, target.as_deref());
                return;
            }
            // A sim run repeats each test under many seeds; which run's text
            // would be written is no question worth an answer.
            if sim && cmd_args.contains(&"--update") {
                eprintln!(
                    "{}: `--update` writes `expect_text` results from a plain `rask test` run — drop `--sim`",
                    output::error_label(),
                );
                process::exit(1);
            }
            // Running needs a binary for this machine, so a target only means
            // something for the MIR dump.
            if target.is_some() {
                eprintln!(
                    "{}: `rask test` runs on this machine — `--target` only goes with `--dump-mir`",
                    output::error_label(),
                );
                process::exit(1);
            }
            // Native is what `test` already does, so `--native` reads as a
            // deliberate choice and changes nothing. Anyone reaching for it is
            // usually after the other backend — and silently getting native back
            // means a bug "reproduced on the interpreter" was native all along.
            if cmd_args.contains(&"--native") {
                eprintln!(
                    "{}: `rask test` already compiles and runs natively — `--native` does nothing. \
                     Use `--interp` for the interpreter.",
                    output::warning_label()
                );
            }
            let p = Path::new(file);
            if sim {
                if interp {
                    eprintln!(
                        "{}: `--sim` runs on the native runtime; the interpreter has no sim mode",
                        output::error_label(),
                    );
                    process::exit(1);
                }
                let parse_u64 = |flag: &str| -> Option<u64> {
                    let uses = cmd_args.iter().filter(|a| **a == flag).count();
                    if uses == 0 {
                        return None;
                    }
                    if uses > 1 {
                        eprintln!("{}: `{}` given {} times — pass it once", output::error_label(), flag, uses);
                        process::exit(1);
                    }
                    let Some(raw) = extract_flag_value(&cmd_args, flag) else {
                        eprintln!("{}: `{}` needs a number after it", output::error_label(), flag);
                        process::exit(1);
                    };
                    match raw.parse::<u64>() {
                        Ok(v) => Some(v),
                        Err(_) => {
                            eprintln!(
                                "{}: `{} {}` — expected a whole number",
                                output::error_label(),
                                flag,
                                raw,
                            );
                            process::exit(1);
                        }
                    }
                };
                let seeds = parse_u64("--seeds").unwrap_or(1);
                if seeds == 0 {
                    eprintln!("{}: `--seeds 0` would run nothing", output::error_label());
                    process::exit(1);
                }
                let max_steps = parse_u64("--max-steps");
                if max_steps == Some(0) {
                    eprintln!("{}: `--max-steps 0` would fail every test at its first step", output::error_label());
                    process::exit(1);
                }
                let trace = if cmd_args.contains(&"--trace") {
                    let Some(path) = extract_flag_value(&cmd_args, "--trace") else {
                        eprintln!("{}: `--trace` needs a file to write after it", output::error_label());
                        process::exit(1);
                    };
                    // A trace is one schedule: one test, one seed (sim/TR1).
                    if seeds > 1 {
                        eprintln!(
                            "{}: `--trace` records one schedule, and `--seeds {}` runs {} — \
                             find the failure first, then trace its replay line",
                            output::error_label(),
                            seeds,
                            seeds,
                        );
                        process::exit(1);
                    }
                    Some(path.to_string())
                } else {
                    None
                };
                let opts = commands::sim::SimOptions {
                    seed: parse_u64("--seed"),
                    seeds,
                    keep_going: cmd_args.contains(&"--keep-going"),
                    max_steps,
                    trace,
                };
                commands::sim::cmd_test_sim(file, filter, format, opts);
                return;
            }
            let target = if interp { commands::run::TestTarget::Interp } else { commands::run::TestTarget::Native };
            let update = cmd_args.contains(&"--update");
            if p.is_dir() {
                // A package directory → single project (all files share types).
                // Anything else → folder of standalone files; run each
                // independently so duplicate type names across files don't collide.
                if rask_resolve::package::is_package_root(p) {
                    commands::run::cmd_test_project(file, filter, format, target, update);
                } else {
                    commands::run::cmd_test_files(file, filter, format, target, update);
                }
            } else {
                commands::run::cmd_test_file(file, filter, format, target, update);
            }
        }
        "benchmark" | "bench" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_benchmark_help();
                return;
            }
            if cmd_args.len() < 3 {
                eprintln!("{}: missing file or directory argument", output::error_label());
                eprintln!("{}: {} {} {} {}", "Usage".yellow(), output::command("rask"), output::command("benchmark"), output::arg("<file.rk | dir/>"), output::arg("[-f pattern]"));
                process::exit(1);
            }
            let filter = extract_filter(&cmd_args);
            let save_path = extract_flag_value(&cmd_args, "--save");
            let compare_path = extract_flag_value(&cmd_args, "--compare");
            let baseline_o0 = cmd_args.contains(&"--baseline-O0");
            let file_arg = find_positional_arg(&cmd_args, 2, &["-f", "--save", "--compare"]);
            let path = match file_arg {
                Some(f) => f,
                None => {
                    eprintln!("{}: missing file or directory argument", output::error_label());
                    process::exit(1);
                }
            };
            if std::path::Path::new(path).is_dir() {
                let opts = commands::run::BenchSuiteOpts {
                    save_path,
                    compare_path,
                    baseline_o0,
                };
                commands::run::cmd_benchmark_dir(path, filter, format, opts);
            } else {
                commands::run::cmd_benchmark(path, filter, format, cmd_args.contains(&"--interp"));
            }
        }
        "stdlib-coverage" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_stdlib_coverage_help();
                return;
            }
            let flag = |name: &str| cmd_args.iter().position(|a| *a == name).and_then(|i| cmd_args.get(i + 1).copied());
            commands::coverage::cmd_stdlib_coverage(commands::coverage::CoverageOpts {
                specs_dir: flag("--specs").unwrap_or("specs/stdlib"),
                suite_dir: flag("--suite").unwrap_or("tests/suite"),
                gaps_only: cmd_args.contains(&"--gaps"),
            });
        }
        "test-specs" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_test_specs_help();
                return;
            }
            let path = cmd_args.get(2).copied();
            commands::specs::cmd_test_specs(path);
        }
        "mono" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_mono_help();
                return;
            }
            if cmd_args.len() < 3 {
                eprintln!("{}: missing file argument", output::error_label());
                eprintln!("{}: {} {} {}", "Usage".yellow(), output::command("rask"), output::command("mono"), output::arg("<file.rk>"));
                process::exit(1);
            }
            commands::codegen::cmd_mono(cmd_args[2], format);
        }
        "mir" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_mir_help();
                return;
            }
            if cmd_args.len() < 3 {
                eprintln!("{}: missing file argument", output::error_label());
                eprintln!("{}: {} {} {}", "Usage".yellow(), output::command("rask"), output::command("mir"), output::arg("<file.rk>"));
                process::exit(1);
            }
            let file = cmd_args[2..].iter().find(|a| !a.starts_with("--")).copied().unwrap_or(cmd_args[2]);
            commands::codegen::cmd_mir(file, format, cmd_args.contains(&"--before-passes"));
        }
        "build" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_build_help();
                return;
            }
            let verbose = cmd_args.contains(&"--verbose") || cmd_args.contains(&"-v");
            let profile = requested_profile(&cmd_args);
            let target = extract_flag_value(&cmd_args, "--target");
            let no_cache = cmd_args.contains(&"--no-cache");
            let force = cmd_args.contains(&"--force");
            let no_default_features = cmd_args.contains(&"--no-default-features");
            let path = find_positional_arg(&cmd_args, 2, &["--profile", "--target"]).unwrap_or(".");
            let opts = commands::build::BuildOptions { profile, verbose, target, no_cache, force, no_default_features };
            commands::build::cmd_build(path, opts);
        }
        "clean" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_clean_help();
                return;
            }
            let all = cmd_args.contains(&"--all");
            let path = find_positional_arg(&cmd_args, 2, &[]).unwrap_or(".");
            commands::build::cmd_clean(path, all);
        }
        "update" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                println!("Re-resolve dependencies and rewrite rask.lock.\n");
                println!("Usage: rask update [path]\n");
                println!("Every registry dependency moves to the newest version its range allows;");
                println!("`rask fetch` keeps the versions rask.lock already pins.");
                return;
            }
            let path = find_positional_arg(&cmd_args, 2, &[]).unwrap_or(".");
            commands::fetch::cmd_update(path);
        }
        "add" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_add_help();
                return;
            }
            commands::deps::cmd_add(&cmd_args[2..]);
        }
        "remove" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_remove_help();
                return;
            }
            if cmd_args.len() < 3 {
                eprintln!("{}: missing package name", output::error_label());
                eprintln!("{}: {} {} {}", "Usage".yellow(), output::command("rask"), output::command("remove"), output::arg("<package>"));
                process::exit(1);
            }
            commands::deps::cmd_remove(cmd_args[2]);
        }
        "targets" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_targets_help();
                return;
            }
            commands::build::cmd_targets();
        }
        "init" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_init_help();
                return;
            }
            let name = find_positional_arg(&cmd_args, 2, &[]);
            commands::init::cmd_init(name, cmd_args.contains(&"--agents"));
        }
        "fetch" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_fetch_help();
                return;
            }
            let verbose = cmd_args.contains(&"--verbose") || cmd_args.contains(&"-v");
            let path = find_positional_arg(&cmd_args, 2, &[]).unwrap_or(".");
            commands::fetch::cmd_fetch(path, verbose);
        }
        "manifest" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") || cmd_args.len() < 3 {
                help::print_manifest_help();
                return;
            }
            match cmd_args[2] {
                "check" => {
                    let dir = find_positional_arg(&cmd_args, 3, &[]).unwrap_or(".");
                    commands::manifest::cmd_check(dir);
                }
                "json-schema" => commands::manifest::cmd_json_schema(),
                other => {
                    eprintln!("{}: unknown `rask manifest` command `{}`", output::error_label(), other);
                    help::print_manifest_help();
                    process::exit(2);
                }
            }
        }
        "migrate" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_migrate_help();
                return;
            }
            let Some(to) = extract_flag_value(&cmd_args, "--to") else {
                eprintln!("{}: missing `--to <version>`", output::error_label());
                help::print_migrate_help();
                process::exit(2);
            };
            let Ok(to) = to.parse::<u32>() else {
                eprintln!("{}: `--to` takes a whole number, got `{}`", output::error_label(), to);
                process::exit(2);
            };
            let dir = find_positional_arg(&cmd_args, 2, &["--to"]).unwrap_or(".");
            commands::manifest::cmd_migrate(dir, to);
        }
        "vendor" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_vendor_help();
                return;
            }
            let verbose = cmd_args.contains(&"--verbose") || cmd_args.contains(&"-v");
            let path = find_positional_arg(&cmd_args, 2, &[]).unwrap_or(".");
            commands::vendor::cmd_vendor(path, verbose);
        }
        "publish" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_publish_help();
                return;
            }
            let dry_run = cmd_args.contains(&"--dry-run");
            let unsigned = cmd_args.contains(&"--unsigned");
            let verbose = cmd_args.contains(&"--verbose") || cmd_args.contains(&"-v");
            let path = find_positional_arg(&cmd_args, 2, &["--dry-run", "--unsigned"]).unwrap_or(".");
            commands::publish::cmd_publish(path, dry_run, unsigned, verbose);
        }
        "yank" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_yank_help();
                return;
            }
            if cmd_args.len() < 4 {
                eprintln!("{}: missing package name or version", output::error_label());
                eprintln!("{}: {} {} {}", "Usage".yellow(), output::command("rask"), output::command("yank"), output::arg("<package> <version>"));
                process::exit(1);
            }
            commands::publish::cmd_yank(cmd_args[2], cmd_args[3]);
        }
        "audit" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_audit_help();
                return;
            }
            let verbose = cmd_args.contains(&"--verbose") || cmd_args.contains(&"-v");
            let ignore = extract_repeated_flag(&cmd_args, "--ignore");
            let db_path = extract_flag_value(&cmd_args, "--db");
            let path = find_positional_arg(&cmd_args, 2, &["--ignore", "--db"]).unwrap_or(".");
            commands::audit::cmd_audit(path, ignore, db_path.as_deref(), verbose);
        }
        "watch" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_watch_help();
                return;
            }
            let subcommand = cmd_args.get(2).copied();
            let no_clear = cmd_args.contains(&"--no-clear");
            commands::watch::cmd_watch(subcommand, no_clear, prog_args);
        }
        "fmt" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_fmt_help();
                return;
            }
            let check_only = cmd_args.iter().any(|a| *a == "--check");
            let write_in_place = cmd_args.iter().any(|a| *a == "-w" || *a == "--write");
            let mut paths: Vec<&str> = cmd_args.iter().skip(2).copied().filter(|a| !a.starts_with('-')).collect();
            // `-w` and `--check` act on files, so with none named they act on
            // the package you're in. Plain `rask fmt` filters stdin, and at a
            // terminal that would sit waiting for input nobody means to type.
            if paths.is_empty() && (check_only || write_in_place) {
                paths.push(".");
            }
            if paths.is_empty() {
                use std::io::IsTerminal;
                if std::io::stdin().is_terminal() {
                    eprintln!("{}: `rask fmt` with no file formats stdin", output::error_label());
                    eprintln!("{}: {} to format this package in place", "Usage".yellow(), output::command("rask fmt -w"));
                    process::exit(1);
                }
                commands::tools::cmd_fmt_stdin();
            } else {
                commands::tools::cmd_fmt(&paths, check_only, write_in_place);
            }
        }
        "mcp" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_mcp_help();
                return;
            }
            commands::mcp::cmd_mcp();
        }
        "claims" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_claims_help();
                return;
            }
            let path = find_positional_arg(&cmd_args, 2, &["--since"]).unwrap_or(".");
            if cmd_args.contains(&"--since") {
                let Some(rev) = extract_flag_value(&cmd_args, "--since") else {
                    eprintln!("{}: `--since` needs a revision after it", output::error_label());
                    process::exit(1);
                };
                commands::claims_tools::cmd_since(path, &rev);
            } else if cmd_args.contains(&"--mutate") {
                commands::claims_tools::cmd_mutate(path);
            } else {
                commands::claims_tools::cmd_claims(path, format);
            }
        }
        "api" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_api_help();
                return;
            }
            let show_all = cmd_args.iter().any(|a| *a == "--all");
            let file = find_positional_arg(&cmd_args, 2, &[]).unwrap_or(".");
            if cmd_args.contains(&"--write") {
                if show_all {
                    eprintln!("{}: `--write` writes the public API only, so it can't take `--all`", output::error_label());
                    process::exit(1);
                }
                commands::api_file::cmd_write(file, format);
            } else {
                commands::tools::cmd_api(file, format, show_all);
            }
        }
        "def" | "refs" | "outline" | "rename" => {
            let cmd = cmd_args[1];
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_navigate_help(cmd);
                return;
            }
            let path = extract_flag_value(&cmd_args, "--path");
            let mut skip = false;
            let mut rest: Vec<&str> = Vec::new();
            for a in cmd_args.iter().skip(2) {
                if skip {
                    skip = false;
                    continue;
                }
                if *a == "--path" {
                    skip = true;
                } else if !a.starts_with("--") {
                    rest.push(a);
                }
            }
            let want = if cmd == "rename" { 2 } else { 1 };
            if rest.len() != want {
                let usage = match cmd {
                    "def" | "refs" => "SYMBOL [--path DIR] [--json]",
                    "outline" => "FILE [--json]",
                    _ => "SYMBOL NEW [--path DIR] [--write] [--keep-wire]",
                };
                eprintln!("{}: usage: rask {cmd} {usage}", output::error_label());
                process::exit(1);
            }
            match cmd {
                "def" => commands::navigate::cmd_def(rest[0], path.as_deref(), format),
                "refs" => commands::navigate::cmd_refs(rest[0], path.as_deref(), format),
                "outline" => commands::navigate::cmd_outline(rest[0], format),
                _ => commands::navigate::cmd_rename(
                    rest[0],
                    rest[1],
                    path.as_deref(),
                    cmd_args.contains(&"--write"),
                    cmd_args.contains(&"--keep-wire"),
                    format,
                ),
            }
        }
        "lint" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_lint_help();
                return;
            }
            let rules = extract_repeated_flag(&cmd_args, "--rule");
            let excludes = extract_repeated_flag(&cmd_args, "--exclude");
            let file = find_positional_arg(&cmd_args, 2, &["--rule", "--exclude"]).unwrap_or(".");
            commands::lint::cmd_lint(commands::lint::LintArgs {
                path: file.to_string(),
                format,
                rules,
                excludes,
                fix: cmd_args.contains(&"--fix"),
                strict: cmd_args.contains(&"--strict"),
            });
        }
        "explain" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                help::print_explain_help();
                return;
            }
            if cmd_args.len() < 3 {
                eprintln!("{}: missing error code argument", output::error_label());
                eprintln!("{}: {} {} {}", "Usage".yellow(), output::command("rask"), output::command("explain"), output::arg("<ERROR_CODE>"));
                process::exit(1);
            }
            commands::tools::cmd_explain(cmd_args[2]);
        }
        "bindc" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") || cmd_args.len() < 3 {
                println!("Write the Rask binding for a C header.\n");
                println!("Usage: rask bindc <header.h> [-o out.rk] [--check out.rk] [--hiding name,...]\n");
                println!("The output is what `import c \"header.h\"` compiles. Commit it, don't edit");
                println!("it: correct a declaration with an explicit `extern \"C\"` one elsewhere.");
                if cmd_args.len() < 3 {
                    process::exit(1);
                }
                return;
            }
            let flag = |name: &str| {
                cmd_args.iter().position(|a| *a == name).and_then(|i| cmd_args.get(i + 1).copied())
            };
            let hiding: Vec<String> = flag("--hiding")
                .map(|h| h.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
                .unwrap_or_default();
            commands::tools::cmd_bindc(cmd_args[2], flag("-o"), flag("--check"), &hiding);
        }
        "keys" => {
            if cmd_args.contains(&"--help") || cmd_args.contains(&"-h") {
                println!("Manage Ed25519 signing keys.\n");
                println!("Usage: rask keys <subcommand>\n");
                println!("Subcommands:");
                println!("  generate   Generate a new Ed25519 signing keypair");
                println!("  list       Show key fingerprint and public key");
                println!("  rotate     Rotate signing key (new key signed by old)");
                return;
            }
            match cmd_args.get(2).copied() {
                Some("generate") => commands::keys::cmd_keys_generate(),
                Some("list") => commands::keys::cmd_keys_list(),
                Some("rotate") => commands::keys::cmd_keys_rotate(),
                Some(sub) => {
                    eprintln!("{}: unknown keys subcommand '{}'", output::error_label(), sub);
                    eprintln!("{}: {} {} {}", "Usage".yellow(), output::command("rask"), output::command("keys"), output::arg("<generate|list|rotate>"));
                    process::exit(1);
                }
                None => {
                    eprintln!("{}: missing subcommand", output::error_label());
                    eprintln!("{}: {} {} {}", "Usage".yellow(), output::command("rask"), output::command("keys"), output::arg("<generate|list|rotate>"));
                    process::exit(1);
                }
            }
        }
        "help" | "--help" | "-h" => {
            if cmd_args.len() > 2 && (cmd_args[2] == "--help" || cmd_args[2] == "-h") {
                help::print_help_help();
                return;
            }
            // For people who work with coding agents: the language and how to
            // work in a Rask project, for an agent to read.
            if cmd_args.get(2) == Some(&"agents") {
                if cmd_args.contains(&"--snippet") {
                    print!("{}", commands::agents::SNIPPET);
                } else {
                    print!("{}", commands::agents::briefing());
                }
                return;
            }
            help::print_usage();
        }
        "version" | "--version" | "-V" => {
            println!("{} {}", output::title("rask"), output::version(env!("CARGO_PKG_VERSION")));
        }
        other => {
            eprintln!("{}: Unknown command '{}'", output::error_label(), other);
            help::print_usage();
            process::exit(1);
        }
    }
}

fn extract_filter(args: &[&str]) -> Option<String> {
    if let Some(pos) = args.iter().position(|a| *a == "-f") {
        args.get(pos + 1).map(|s| s.to_string())
    } else {
        None
    }
}

/// The profile `--release` or `--profile <name>` asks for; `debug` without
/// either.
fn requested_profile(args: &[&str]) -> String {
    let named = extract_flag_value(args, "--profile");
    match (args.contains(&"--release"), named) {
        (true, Some(name)) if name != "release" => {
            eprintln!("{}: `--release` and `--profile {}` ask for different profiles; pass one", output::error_label(), name);
            process::exit(1);
        }
        (true, _) => "release".to_string(),
        (false, Some(name)) => name,
        (false, None) => "debug".to_string(),
    }
}

/// The profile for a single file. A file has no manifest to declare one, so
/// only the built-ins exist (`struct.build/PR4`).
fn single_file_profile(args: &[&str]) -> rask_ast::Profile {
    let name = requested_profile(args);
    rask_ast::Profile::resolve(&name, &[]).unwrap_or_else(|_| {
        eprintln!(
            "{}: no profile `{}` for a single file; a file has only `debug` and `release`",
            output::error_label(), name
        );
        eprintln!("{}: a profile from `[profiles]` needs the package: pass its directory", "hint".cyan());
        process::exit(1);
    })
}

fn extract_flag_value(args: &[&str], flag: &str) -> Option<String> {
    if let Some(pos) = args.iter().position(|a| *a == flag) {
        args.get(pos + 1).map(|s| s.to_string())
    } else {
        None
    }
}

/// `--claims=strict` and `--claim-seeds N`, which every command that runs
/// claims takes (type.claims/V6).
fn claims_options(args: &[String]) -> commands::claims::ClaimsOptions {
    let strict = args.iter().any(|a| a == "--claims=strict");
    let extra_seeds = match args.iter().position(|a| a == "--claim-seeds") {
        None => 0,
        Some(pos) => match args.get(pos + 1).and_then(|v| v.parse::<u64>().ok()) {
            Some(n) => n,
            None => {
                eprintln!("{}: `--claim-seeds` needs a whole number after it", output::error_label());
                process::exit(1);
            }
        },
    };
    if let Some(bad) = args.iter().find(|a| a.starts_with("--claims=") && *a != "--claims=strict") {
        eprintln!("{}: `{bad}`: the one claims mode is `--claims=strict`", output::error_label());
        process::exit(1);
    }
    commands::claims::ClaimsOptions { strict, extra_seeds }
}

/// Find the first positional (non-flag) argument after `skip_from`, skipping
/// flag-value pairs listed in `flags_with_values`.
fn find_positional_arg<'a>(args: &[&'a str], skip_from: usize, flags_with_values: &[&str]) -> Option<&'a str> {
    let mut skip_next = false;
    for arg in args.iter().skip(skip_from) {
        if skip_next {
            skip_next = false;
            continue;
        }
        if flags_with_values.contains(arg) {
            skip_next = true;
            continue;
        }
        if !arg.starts_with('-') {
            return Some(arg);
        }
    }
    None
}

/// Collect all .rk files in a directory recursively.
pub(crate) fn collect_rk_files(dir: &Path) -> Vec<String> {
    let mut files = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                files.extend(collect_rk_files(&path));
            } else if path.extension().map(|e| e == "rk").unwrap_or(false) {
                if let Some(s) = path.to_str() {
                    files.push(s.to_string());
                }
            }
        }
    }
    files.sort();
    files
}

/// Extract repeated flag values (e.g., --rule naming/* --rule style/*)
pub(crate) fn extract_repeated_flag(args: &[&str], flag: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag {
            if i + 1 < args.len() {
                values.push(args[i + 1].to_string());
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    values
}

/// Get the line number for a byte offset.
pub(crate) fn get_line_number(source: &str, pos: usize) -> usize {
    source[..pos.min(source.len())].chars().filter(|&c| c == '\n').count() + 1
}
