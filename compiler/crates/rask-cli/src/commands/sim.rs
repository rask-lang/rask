// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! `rask test --sim` — the runner half of sim mode (specs/sim.md).
//!
//! The binary is built once against the sim runtime and started once per test
//! and seed, with the test's name and seed in its environment. One test per
//! process is what keeps tests from seeing each other (sim/I3, I6): nothing a
//! test leaves behind survives into the next.

use std::collections::BTreeMap;
use std::hash::{BuildHasher, Hasher};
use std::path::Path;
use std::process;

use colored::Colorize;

use super::run::{
    build_test_binary, death_description, parse_json_i64, parse_json_str, split_record,
    test_binary_command, unescape_json_str, TestOutcome, RASK_LEAK_EXIT,
};
use crate::{output, Format};

pub struct SimOptions {
    /// `--seed N`. Drawn from entropy when absent and printed in the header.
    pub seed: Option<u64>,
    /// `--seeds N`: how many seeds each test runs under.
    pub seeds: u64,
    /// `--keep-going`: run every seed even after a test has failed.
    pub keep_going: bool,
    /// `--max-steps N`: the scheduling-step budget (sim/S5a). The runtime
    /// holds the default.
    pub max_steps: Option<u64>,
    /// `--trace FILE`: where the one test's schedule is written (sim/TR1).
    pub trace: Option<String>,
}

// ─── Seeds ──────────────────────────────────────────────────

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e3779b97f4a7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// The seed of the `i`th sweep. A single run uses the run seed itself, so
/// the header seed is the one a replay line passes back.
fn sweep_seed(run_seed: u64, i: u64, sweeps: u64) -> u64 {
    if sweeps == 1 {
        run_seed
    } else {
        splitmix64(run_seed ^ splitmix64(i))
    }
}

/// A test's seed depends on the sweep seed and the test's own name, and on
/// nothing else, so it replays the same whichever other tests ran (sim/I3).
fn test_seed(sweep: u64, full_name: &str) -> u64 {
    splitmix64(sweep ^ fnv1a(full_name))
}

fn entropy_seed() -> u64 {
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    h.write_u32(process::id());
    h.finish()
}

// ─── Running ────────────────────────────────────────────────

struct Run {
    passed: bool,
    skipped: Option<String>,
    error: Option<String>,
    step: Option<i64>,
    time_ns: Option<i64>,
    /// Resources the seed made sick, and the faults injected into them (F4).
    sick: Option<String>,
    faults: Option<String>,
    output: Vec<String>,
    stderr: String,
    /// What the test's failed `expect_text` calls were given.
    texts: Vec<super::expect_text::Text>,
}

/// Past the step budget a test fails on its own (sim/S5a). A binary still
/// running this long isn't taking steps: a loop with no scheduling point in
/// it, or a block somewhere sim doesn't schedule.
const WALL_CLOCK_LIMIT: std::time::Duration = std::time::Duration::from_secs(300);

/// Where a traced run writes its schedule, and the replay line that goes in
/// it so the file says how to get it back.
struct TraceTo<'a> {
    path: &'a str,
    replay: String,
}

/// Run the binary's `index`th test under `seed`.
fn run_one(bin: &Path, index: usize, seed: u64, max_steps: Option<u64>, trace: Option<&TraceTo>) -> Run {
    let mut cmd = test_binary_command(bin);
    cmd.env("RASK_SIM_TEST", index.to_string())
        .env("RASK_SIM_SEED", seed.to_string())
        .stdin(process::Stdio::null())
        .stdout(process::Stdio::piped())
        .stderr(process::Stdio::piped());
    if let Some(n) = max_steps {
        cmd.env("RASK_SIM_MAX_STEPS", n.to_string());
    }
    if let Some(t) = trace {
        cmd.env("RASK_SIM_TRACE", t.path).env("RASK_SIM_TRACE_REPLAY", &t.replay);
    }
    let failed = |error: String| Run {
        passed: false,
        skipped: None,
        error: Some(error),
        step: None,
        time_ns: None,
        sick: None,
        faults: None,
        output: vec![],
        stderr: String::new(),
        texts: vec![],
    };
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => return failed(format!("could not start the test binary: {e}")),
    };

    // Both pipes drain while we wait, or a chatty test fills one and blocks.
    let mut stdout_pipe = child.stdout.take().expect("piped stdout");
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");
    let stdout_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stdout_pipe, &mut buf);
        buf
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stderr_pipe, &mut buf);
        buf
    });
    let started = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() > WALL_CLOCK_LIMIT => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(5)),
            Err(e) => return failed(format!("waiting for the test binary: {e}")),
        }
    };
    let out = process::Output {
        status: match status {
            Some(s) => s,
            None => {
                return failed(format!(
                    "killed after {} minutes of real time, still inside the step budget: \
                     a loop that never reaches a scheduling point (pure computation, no \
                     atomics, channels, locks or clock), or something blocked outside sim's \
                     scheduler, which is a sim bug worth filing",
                    WALL_CLOCK_LIMIT.as_secs() / 60,
                ))
            }
        },
        stdout: stdout_reader.join().unwrap_or_default(),
        stderr: stderr_reader.join().unwrap_or_default(),
    };

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let mut output = Vec::new();
    let mut record = None;
    let mut texts = Vec::new();
    for line in stdout.lines() {
        let (printed, rec) = split_record(line);
        if rec.is_none() || !printed.is_empty() {
            output.push(printed.to_string());
        }
        // A kept `expect_text` text follows the result it belongs to.
        match rec.map(|r| (r, super::expect_text::parse_text_record(r))) {
            Some((_, Some(text))) => texts.push(text),
            Some((r, None)) => record = Some(r.to_string()),
            None => {}
        }
    }

    let Some(rec) = record else {
        return Run {
            passed: false,
            skipped: None,
            error: Some(format!("the test binary {}", death_description(&out.status))),
            step: None,
            time_ns: None,
            sick: None,
            faults: None,
            output,
            stderr,
            texts,
        };
    };
    // RASK_LEAK_CHECK's verdict comes after the record, as the exit status:
    // the test passed and left allocations behind. The runtime's report of
    // what they are is on stderr.
    let leaked = out.status.code() == Some(RASK_LEAK_EXIT);
    Run {
        passed: rec.contains("\"passed\":true") && !leaked,
        skipped: parse_json_str(&rec, "skipped").map(unescape_json_str),
        error: if leaked {
            Some("passed, but left allocations unreleased (RASK_LEAK_CHECK)".to_string())
        } else {
            parse_json_str(&rec, "error").map(unescape_json_str)
        },
        step: parse_json_i64(&rec, "sim_step"),
        time_ns: parse_json_i64(&rec, "sim_time_ns"),
        sick: parse_json_str(&rec, "sim_sick").map(unescape_json_str),
        faults: parse_json_str(&rec, "sim_faults").map(unescape_json_str),
        output,
        stderr,
        texts,
    }
}

/// What makes two failures the same bug, for grouping a seed search (sim/R3):
/// where it happened and what kind of failure it was, not the values. One
/// lost update fails `12 == 20` on one seed and `13 == 20` on the next, and
/// keying on the whole message printed it eleven times over 200 seeds.
///
/// `race.rk:20: assertion failed: 12 == 20 (…)` groups as `race.rk:20:
/// assertion failed`. A message with no location (a deadlock, a spent
/// budget) is its own signature.
fn failure_signature(error: &str) -> String {
    let first = error.lines().next().unwrap_or("");
    let mut parts = first.splitn(3, ": ");
    let (Some(loc), Some(kind)) = (parts.next(), parts.next()) else {
        return first.to_string();
    };
    let located = loc
        .rsplit_once(':')
        .is_some_and(|(file, line)| !file.is_empty() && !line.is_empty() && line.bytes().all(|b| b.is_ascii_digit()));
    if located {
        format!("{loc}: {kind}")
    } else {
        first.to_string()
    }
}

/// `HH:MM:SS.uuuuuu`. Microseconds, because the clock ticks 1 µs per step
/// (sim/C3) and a short test's whole run fits inside one millisecond.
fn format_virtual_time(ns: i64) -> String {
    let us = ns / 1000;
    format!(
        "{:02}:{:02}:{:02}.{:06}",
        us / 3_600_000_000,
        us / 60_000_000 % 60,
        us / 1_000_000 % 60,
        us % 1_000_000
    )
}

/// Quoted for a POSIX shell: the replay line has to paste as-is. Single
/// quotes, because inside double quotes an interactive shell still expands
/// `!`. Words that need nothing stay bare.
fn shell_quote(s: &str) -> String {
    let plain = !s.is_empty()
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '+' | ','));
    if plain {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The budget decides where a spinning test fails, so a replay passes it on.
fn replay_line(seed: u64, max_steps: Option<u64>, name: &str, path: &str) -> String {
    let budget = max_steps.map(|n| format!(" --max-steps {n}")).unwrap_or_default();
    format!("rask test --sim --seed {seed}{budget} -f {} {}", shell_quote(name), shell_quote(path))
}

fn print_failure(name: &str, run: &Run, seed: u64, max_steps: Option<u64>, path: &str, sites: &super::expect_text::Sites) {
    println!("{}: {}", "FAIL".red().bold(), name);
    if let Some(err) = &run.error {
        for line in err.lines() {
            println!("  {}", line.red());
        }
    }
    for text in &run.texts {
        sites.print_mismatch(text);
    }
    if let (Some(step), Some(t)) = (run.step, run.time_ns) {
        println!("  step {step}, virtual time {}", format_virtual_time(t));
    }
    if let Some(sick) = &run.sick {
        println!("  sick this seed: {sick}");
    }
    if let Some(faults) = &run.faults {
        println!("  faults: {faults}");
    }
    if !run.output.is_empty() {
        println!("  {}", "output:".dimmed());
        for l in &run.output {
            println!("  {} {}", "│".dimmed(), l);
        }
    }
    let stderr = run.stderr.trim_end();
    if !stderr.is_empty() {
        println!("  {}", "stderr:".dimmed());
        for l in stderr.lines() {
            println!("  {} {}", "│".dimmed(), l);
        }
    }
    println!("  replay: {}", replay_line(seed, max_steps, name, path));
}

#[derive(Default)]
struct Tally {
    passed: usize,
    failed: usize,
    skipped: usize,
    runs: u64,
}

pub fn cmd_test_sim(path: &str, filter: Option<String>, format: Format, opts: SimOptions) {
    if format != Format::Human {
        eprintln!("{}: `rask test --sim` has no JSON output yet", output::error_label());
        process::exit(1);
    }
    let p = Path::new(path);
    // A package builds as one program, with what its `build.rk` links, so
    // linked C runs under sim too (sim/B7).
    let package = p.is_dir() && rask_resolve::package::is_package_root(p);
    let (files, single) = if package {
        (vec![path.to_string()], true)
    } else if p.is_dir() {
        (super::run::without_companion_modules(crate::collect_rk_files(p)), false)
    } else {
        (vec![path.to_string()], true)
    };

    if opts.trace.is_some() && !single {
        eprintln!("{}: `--trace` records one test — pass its file, not a directory", output::error_label());
        process::exit(1);
    }
    let run_seed = opts.seed.unwrap_or_else(entropy_seed);
    if opts.seeds == 1 {
        println!("sim: seed {run_seed}\n");
    } else {
        println!("sim: seed {run_seed}, {} seeds per test\n", opts.seeds);
    }

    let mut tally = Tally::default();
    let mut broken = 0usize;
    for file in &files {
        // A file named on its own must have tests; in a directory, a module
        // with none is ordinary.
        let built = if package {
            super::run::build_package_test_binary(file, filter.as_deref(), format, super::run::TestTarget::Sim)
        } else {
            build_test_binary(file, filter.as_deref(), format, single, super::run::TestTarget::Sim)
        };
        match built {
            Ok(bin) => {
                if !single {
                    println!("{} {} {}", "===".dimmed(), output::file_path(file), "===".dimmed());
                }
                // Comptime tests ran while the file compiled (std.testing/T11a),
                // the same under sim as anywhere: there's no schedule in them.
                for line in bin.comptime_records.lines() {
                    if let (_, Some(record)) = split_record(line) {
                        let name = parse_json_str(record, "name").map(unescape_json_str).unwrap_or_default();
                        println!("  {} {} {}", output::status_pass(), name, "(comptime)".dimmed());
                        tally.passed += 1;
                    }
                }
                run_file(&bin, file, run_seed, &opts, &mut tally);
            }
            Err(TestOutcome::Failed) => broken += 1,
            Err(_) => {}
        }
    }

    println!();
    println!("{}", output::separator(50));
    let mut summary = format!(
        "{} tests, {}, {}",
        tally.passed + tally.failed + tally.skipped,
        output::passed_count(tally.passed),
        output::failed_count(tally.failed),
    );
    if tally.skipped > 0 {
        summary.push_str(&format!(", {} skipped", tally.skipped));
    }
    if opts.seeds > 1 {
        summary.push_str(&format!(" ({} runs)", tally.runs));
    }
    if broken > 0 {
        summary.push_str(&format!(", {broken} file{} didn't compile", if broken == 1 { "" } else { "s" }));
    }
    println!("{summary}");

    if tally.failed > 0 || broken > 0 {
        process::exit(1);
    }
}

/// Every test in one binary, each under the requested seeds.
///
/// Seeds for one test run in parallel, one process each, in batches the size
/// of the machine (sim/I6: parallelism belongs across processes). Results are
/// read back in seed order, so what gets printed doesn't depend on which
/// process finished first.
fn run_file(bin: &super::run::TestBinary, path: &str, run_seed: u64, opts: &SimOptions, tally: &mut Tally) {
    let stem = Path::new(path)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let batch = std::thread::available_parallelism().map(|n| n.get() as u64).unwrap_or(4);

    if opts.trace.is_some() && bin.tests.len() != 1 {
        eprintln!(
            "{}: `--trace` records one test, and {} matched here — pick it with `-f`",
            output::error_label(),
            bin.tests.len(),
        );
        process::exit(1);
    }
    for (index, (name, _)) in bin.tests.iter().enumerate() {
        let full_name = format!("{stem}::{name}");
        let trace = opts.trace.as_deref().map(|p| TraceTo {
            path: p,
            replay: replay_line(sweep_seed(run_seed, 0, 1), opts.max_steps, name, path),
        });
        // Distinct failures by message, each with the first seed that hit it
        // (sim/R3).
        let mut distinct: BTreeMap<String, (u64, Run)> = BTreeMap::new();
        let mut skipped = None;
        let mut next = 0u64;

        'seeds: while next < opts.seeds {
            let end = (next + batch).min(opts.seeds);
            let runs: Vec<(u64, Run)> = std::thread::scope(|scope| {
                let handles: Vec<_> = (next..end)
                    .map(|i| {
                        let sweep = sweep_seed(run_seed, i, opts.seeds);
                        let seed = test_seed(sweep, &full_name);
                        let super::run::TestExec::Binary(bin_path) = &bin.exec else {
                            unreachable!("a sim build is a binary")
                        };
                        let trace = trace.as_ref();
                        scope.spawn(move || (sweep, run_one(bin_path, index, seed, opts.max_steps, trace)))
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().expect("sim run thread")).collect()
            });
            next = end;
            for (sweep, mut run) in runs {
                tally.runs += 1;
                // An unwritten call fails its test even when this seed never
                // reached it (T22), skipped or not.
                let unreached: Vec<String> = bin
                    .expect_texts
                    .unreached_unwritten(&run.texts)
                    .into_iter()
                    .filter(|site| &site.test == name)
                    .map(|site| bin.expect_texts.place(site))
                    .collect();
                if !unreached.is_empty() {
                    let mut error = run.error.take().map(|e| e + "\n").unwrap_or_default();
                    for place in &unreached {
                        error.push_str(&format!("expected text not written at {place} (this seed never reached it)\n"));
                    }
                    run.error = Some(error.trim_end().to_string());
                    run.passed = false;
                    run.skipped = None;
                }
                if let Some(reason) = run.skipped.clone() {
                    skipped = Some(reason);
                    break 'seeds;
                }
                if !run.passed {
                    let key = failure_signature(run.error.as_deref().unwrap_or(""));
                    distinct.entry(key).or_insert((sweep, run));
                    if !opts.keep_going {
                        break 'seeds;
                    }
                }
            }
        }

        if let Some(reason) = skipped {
            tally.skipped += 1;
            println!("  {} {} {}", "SKIP".yellow(), name, format!("({reason})").dimmed());
        } else if distinct.is_empty() {
            tally.passed += 1;
            println!("  {} {}", output::status_pass(), name);
        } else {
            tally.failed += 1;
            println!();
            for (sweep, run) in distinct.values() {
                print_failure(name, run, *sweep, opts.max_steps, path, &bin.expect_texts);
                println!();
            }
        }
        if let Some(t) = &trace {
            println!("  trace written to {}", output::file_path(t.path));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_single_run_replays_from_the_header_seed() {
        assert_eq!(sweep_seed(42, 0, 1), 42);
    }

    #[test]
    fn test_seeds_depend_on_the_name_only() {
        let a = test_seed(7, "f::alpha");
        assert_eq!(a, test_seed(7, "f::alpha"));
        assert_ne!(a, test_seed(7, "g::alpha"));
    }

    #[test]
    fn one_bug_is_one_failure_whatever_values_it_saw() {
        let a = failure_signature("race.rk:20: assertion failed: 12 == 20 (left: 12, right: 20)");
        let b = failure_signature("race.rk:20: assertion failed: 13 == 20 (left: 13, right: 20)");
        assert_eq!(a, b);
        assert_eq!(a, "race.rk:20: assertion failed");
        assert_ne!(a, failure_signature("race.rk:21: assertion failed: 1 == 2"));
        let dead = "deadlock: no task can make progress\n  task 0 (main) waiting on join(task 1)";
        assert_eq!(failure_signature(dead), "deadlock: no task can make progress");
    }

    #[test]
    fn virtual_time_keeps_microseconds() {
        assert_eq!(format_virtual_time(48_000), "00:00:00.000048");
        assert_eq!(format_virtual_time(3_723_400_000_000), "01:02:03.400000");
    }

    #[test]
    fn replay_names_survive_a_shell() {
        assert_eq!(shell_quote(r#"a "b" $c it!s"#), r#"'a "b" $c it!s'"#);
        assert_eq!(shell_quote("it's"), r#"'it'\''s'"#);
        assert_eq!(shell_quote("tests/race.rk"), "tests/race.rk");
        assert_eq!(shell_quote("sp ace/race.rk"), "'sp ace/race.rk'");
    }
}
