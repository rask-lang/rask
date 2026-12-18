// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! `rask run --interp` keeps books on every block the program allocates, so a
//! double free, a use after free and a leak are each named with the Rask lines
//! that allocated, freed and touched the block.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn run(fixture: &str, leak_check: bool) -> Output {
    // Run from the fixtures folder so the report names the file as written.
    let dir: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rask"));
    cmd.current_dir(dir).args(["run", "--interp", fixture]);
    if leak_check {
        cmd.env("RASK_LEAK_CHECK", "1");
    }
    cmd.output().expect("failed to run rask run --interp")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[cfg(unix)]
fn aborted(out: &Output) -> bool {
    use std::os::unix::process::ExitStatusExt;
    out.status.signal() == Some(6)
}

#[cfg(unix)]
#[test]
fn double_free_names_all_three_lines() {
    let out = run("track_double_free.rk", false);
    let err = stderr(&out);
    assert!(aborted(&out), "expected abort, got {:?}: {err}", out.status);
    assert!(
        err.contains(
            "rask: double free of a 24-byte block\n  \
             allocated at track_double_free.rk:6\n  \
             freed at track_double_free.rk:7\n  \
             freed again at track_double_free.rk:8"
        ),
        "{err}"
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains("done"));
}

#[cfg(unix)]
#[test]
fn use_after_free_names_the_read() {
    let out = run("track_use_after_free.rk", false);
    let err = stderr(&out);
    assert!(aborted(&out), "expected abort, got {:?}: {err}", out.status);
    assert!(
        err.contains(
            "rask: use after free: a 1-byte read 0 bytes into a freed 24-byte block\n  \
             allocated at track_use_after_free.rk:6\n  \
             freed at track_use_after_free.rk:8\n  \
             read at track_use_after_free.rk:9"
        ),
        "{err}"
    );
}

#[test]
fn leak_counts_only_the_programs_blocks() {
    let out = run("track_leak.rk", true);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(97), "{err}");
    assert!(
        err.contains(
            "rask: 3 allocations never released (120 bytes)\n  \
             still held, by the line that allocated it:\n    \
             3 allocations, 120 bytes — track_leak.rk:5"
        ),
        "{err}"
    );
}

#[test]
fn leak_report_skips_the_process_wide_string_count() {
    // Comptime's own strings live in the compiler process; only the program's
    // block is the program's leak.
    let out = run("track_leak_comptime_strings.rk", true);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(97), "{err}");
    assert!(err.contains("1 allocation never released (40 bytes)"), "{err}");
    assert!(!err.contains("heap string"), "{err}");
}

#[test]
fn interpreted_recursion_goes_as_deep_as_native() {
    // An interpreted call takes about 1 KiB of real stack, so every stack
    // under `--interp` is scaled to match native's depth.
    let out = run("interp_deep_recursion.rk", false);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "main 50000\ntask 1500\nthread 1500\n");
}
