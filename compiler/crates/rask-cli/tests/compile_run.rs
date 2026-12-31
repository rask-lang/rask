// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Integration tests for `rask compile` and `rask run --native`.
//! Each test compiles a .rk fixture to a native executable, runs it,
//! and checks stdout against expected output.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

/// Global counter for temp file names. Local per-function counters collide
/// across helper functions (each starts at 0), producing identical paths
/// like `rask_ctest_<pid>_1.rk` from different threads — one thread deletes
/// the file before another's rask subprocess can read it. Sharing one counter
/// guarantees unique IDs across the test binary.
///
/// The counter is unique *within* a binary, which isn't enough on its own:
/// two of them run at once whenever the debug and release suites overlap, and
/// a path built from the counter alone collides across them. `rask_cmp_msg_9`
/// did, and the failure read as "reading /tmp/rask_cmp_msg_9/cmp.rk: No such
/// file or directory" — one run's cleanup deleting the other run's input. So
/// every path here carries the pid as well; most already did.
///
/// Mixing the pid *into* this number instead doesn't work: it makes the
/// filename big enough that `string_assertion_message_shows_the_strings_not_addresses`
/// reads the path in an assertion message as a pointer.
static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(0);

fn next_tmp_id() -> u64 {
    NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed)
}

fn rask_binary() -> PathBuf {
    // Cargo says where it built the binary; the test's own location doesn't,
    // since cargo's build directory layout moves between versions.
    PathBuf::from(env!("CARGO_BIN_EXE_rask"))
}

fn runtime_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("runtime")
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

/// Compile a .rk file and run the resulting binary, returning stdout.
fn compile_and_run(fixture_name: &str) -> (String, i32) {
    let rask = rask_binary();
    let tmp = std::env::temp_dir();
    let stem = fixture_name.trim_end_matches(".rk");
    let bin_path = tmp.join(format!("rask_test_{}_{}", stem, std::process::id()));

    // Compile
    let compile_out = Command::new(&rask)
        .arg("compile")
        .arg(fixture(fixture_name))
        .arg("-o")
        .arg(&bin_path)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask compile");

    assert!(
        compile_out.status.success(),
        "rask compile {} failed:\nstdout: {}\nstderr: {}",
        fixture_name,
        String::from_utf8_lossy(&compile_out.stdout),
        String::from_utf8_lossy(&compile_out.stderr),
    );

    // Run the compiled binary
    let run_out = Command::new(&bin_path)
        .output()
        .expect("failed to run compiled binary");

    // Clean up
    let _ = std::fs::remove_file(&bin_path);

    let stdout = String::from_utf8_lossy(&run_out.stdout).to_string();
    let code = run_out.status.code().unwrap_or(-1);
    (stdout, code)
}

/// Compile a .rk fixture together with a C driver and run it, returning
/// (stdout, stderr, exit code). The only way to exercise an `extern "C"` export
/// — the symbol has to be called from actual C frames for the boundary rules to
/// mean anything.
fn compile_with_c_and_run(fixture_name: &str, c_driver: &str) -> (String, String, i32) {
    let rask = rask_binary();
    let tmp = std::env::temp_dir();
    let stem = fixture_name.trim_end_matches(".rk");
    let bin_path = tmp.join(format!("rask_ffi_{}_{}", stem, std::process::id()));

    let compile_out = Command::new(&rask)
        .arg("compile")
        .arg(fixture(fixture_name))
        .arg("--link-obj")
        .arg(fixture(c_driver))
        .arg("-o")
        .arg(&bin_path)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask compile");

    assert!(
        compile_out.status.success(),
        "rask compile {} + {} failed:\nstdout: {}\nstderr: {}",
        fixture_name, c_driver,
        String::from_utf8_lossy(&compile_out.stdout),
        String::from_utf8_lossy(&compile_out.stderr),
    );

    let run_out = Command::new(&bin_path).output().expect("failed to run compiled binary");
    let _ = std::fs::remove_file(&bin_path);
    // A process killed by a signal has no exit code, so report it the way a
    // shell does — 128 + signal. Otherwise an abort and a clean exit both read
    // as "no code" and the test can't tell them apart.
    let code = run_out.status.code().unwrap_or_else(|| {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            run_out.status.signal().map(|s| 128 + s).unwrap_or(-1)
        }
        #[cfg(not(unix))]
        { -1 }
    });
    (
        String::from_utf8_lossy(&run_out.stdout).to_string(),
        String::from_utf8_lossy(&run_out.stderr).to_string(),
        code,
    )
}

/// A nested `join` runs on one worker (#1130).
///
/// A worker that joins blocks on the target's condvar and stops taking work,
/// so once every worker is blocked in a join there was nothing left to run the
/// tasks they wait for. `using Multitasking(workers: 1)` plus one nested
/// spawn+join reached that on every run, and the program hung with no output
/// and no exit — the worst way for a scheduling bug to present.
///
/// A blocked worker isn't running anything, so the scope starts a replacement
/// for as long as the join lasts: the worker count is a count of runnable
/// workers, not a cap on threads. Suspending the joining task and reusing its
/// thread is still the real fix and needs the fiber switch that isn't built.
#[test]
fn a_nested_join_runs_with_one_worker() {
    let rask = rask_binary();
    let tmp = std::env::temp_dir();
    let bin_path = tmp.join(format!("rask_test_nested_join_{}", std::process::id()));

    let compile_out = Command::new(&rask)
        .arg("compile")
        .arg(fixture("nested_join_starves_workers.rk"))
        .arg("-o")
        .arg(&bin_path)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask compile");
    assert!(
        compile_out.status.success(),
        "compile failed: {}",
        String::from_utf8_lossy(&compile_out.stderr),
    );

    // Ten runs: the old failure was deterministic, and the fix is a race
    // between a blocking worker and the replacement it starts. One green run
    // proves less than it looks.
    for run in 0..10 {
        let out = Command::new(&bin_path).output().expect("failed to run binary");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stdout.contains("got 7"),
            "run {}: the inner task has to run and its value reach the outer join\n\
             stdout: {:?}\nstderr: {:?}",
            run,
            stdout,
            stderr,
        );
        assert!(
            out.status.success(),
            "run {}: exited {:?}: {:?}",
            run,
            out.status.code(),
            stderr,
        );
    }
    let _ = std::fs::remove_file(&bin_path);
}

/// Interface type parameters and associated types, on both backends.
///
/// `interface Mul<Rhs> { type Out … }` is what operator resolution is built on and
/// neither half worked: the parameter was parsed and dropped, so every
/// conformance failed claiming a missing method the block plainly had, and
/// `type Out` in an interface body hung the parser outright (#1164, #1165).
#[test]
fn generic_interfaces_and_associated_types_run() {
    let expected = "6\n12\n6\n8\n15\n10\n";
    let (native, code) = run_native("interface_generic_and_assoc.rk");
    assert_eq!(code, 0, "native: {native}");
    assert_eq!(native, expected, "native");

    let (interp, code) = run_interp("interface_generic_and_assoc.rk");
    assert_eq!(code, 0, "interp: {interp}");
    assert_eq!(interp, expected, "interp");
}

#[test]
fn extern_c_export_returns_through_c_frames() {
    // The export form (`public extern "C" func name() { ... }`) had no working
    // path through the compiler at all: reachability starts at main, nothing in
    // Rask calls an exported symbol, so it was dropped as dead code and a C
    // driver linking against it got "undefined reference".
    let (stdout, stderr, code) =
        compile_with_c_and_run("ffi_boundary_ok.rk", "ffi_boundary_driver.c");
    assert_eq!(code, 0, "normal returns through the boundary: {}", stderr);
    assert_eq!(stdout, "C: got 42\nC: got 42\nmain still alive\n", "{:?}", stdout);
}

#[test]
fn panic_in_extern_c_export_aborts_at_the_boundary() {
    // ctrl.panic/A1. The panic happens inside a spawned task, so the task's
    // setjmp is live and the normal unwind would longjmp straight over the C
    // frame between them — skipping whatever the C caller had on the stack.
    // It must abort at the boundary instead.
    let (stdout, stderr, code) =
        compile_with_c_and_run("ffi_boundary_panic.rk", "ffi_boundary_driver.c");
    assert!(stdout.contains("C: before callback"), "the C frame ran: {:?}", stdout);
    assert!(
        !stdout.contains("C: after callback"),
        "the C frame must not resume past a panicking callback: {:?}", stdout,
    );
    assert!(
        !stdout.contains("must not be reached"),
        "the panic must not unwind back into Rask: {:?}", stdout,
    );
    assert!(
        stderr.contains("panic crossed an FFI boundary"),
        "the abort names the boundary: {:?}", stderr,
    );
    // SIGABRT, not exit(101) — P4's exit code is for a panic escaping main.
    assert_eq!(code, 134, "abort, not exit: stderr {}", stderr);
}

/// Compile a .rk fixture and assert codegen produces no errors.
/// Use when the emitted binary may segfault for unrelated reasons
/// (e.g. runtime layout issues) but the specific codegen bug must
/// not return.
fn compile_only_succeeds(fixture_name: &str) -> (bool, String) {
    let rask = rask_binary();
    let tmp = std::env::temp_dir();
    let stem = fixture_name.trim_end_matches(".rk");
    let bin_path = tmp.join(format!("rask_test_{}_{}", stem, std::process::id()));

    let compile_out = Command::new(&rask)
        .arg("compile")
        .arg(fixture(fixture_name))
        .arg("-o")
        .arg(&bin_path)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask compile");

    let _ = std::fs::remove_file(&bin_path);

    let combined = format!(
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&compile_out.stdout),
        String::from_utf8_lossy(&compile_out.stderr),
    );
    (compile_out.status.success(), combined)
}

/// `rask check` on a fixture file, returning (succeeded, combined output).
///
/// Distinct from `compile_error_output`, which expects failure, and from
/// `check_output` further down, which takes inline source: a warning is reported
/// *and* the check succeeds, and the full diagnostic — code, labels, fix — only
/// comes out of `check`. `compile` prints the one-line form.
fn check_fixture(fixture_name: &str) -> (bool, String) {
    let rask = rask_binary();
    let out = Command::new(&rask)
        .arg("check")
        .arg(fixture(fixture_name))
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask check");
    let combined = format!(
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    (out.status.success(), combined)
}

/// Run a .rk fixture via `rask run --interp`, returning stdout.
fn run_interp(fixture_name: &str) -> (String, i32) {
    let rask = rask_binary();
    let out = Command::new(&rask)
        .args(["run", "--interp"])
        .arg(fixture(fixture_name))
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask run --interp");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let code = out.status.code().unwrap_or(-1);
    (stdout, code)
}

/// Compile via `rask run --native`, returning stdout.
fn run_native(fixture_name: &str) -> (String, i32) {
    let rask = rask_binary();

    let out = Command::new(&rask)
        .args(["run", "--native"])
        .arg(fixture(fixture_name))
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask run --native");

    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let code = out.status.code().unwrap_or(-1);
    (stdout, code)
}

/// Run a fixture on one backend, returning (stdout, stderr, exit code).
/// `mode` is the `rask run` flag, e.g. "--interp" or "--native".
fn run_capture(mode: &str, fixture_name: &str) -> (String, String, i32) {
    let rask = rask_binary();
    let out = Command::new(&rask)
        .args(["run", mode])
        .arg(fixture(fixture_name))
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask");
    (
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
        out.status.code().unwrap_or(-1),
    )
}

/// Like `run_capture`, but with stdin closed — a fixture that reads a line
/// gets a deterministic EOF instead of whatever the test runner was attached to.
fn run_capture_no_stdin(mode: &str, fixture_name: &str) -> (String, String, i32) {
    let rask = rask_binary();
    let out = Command::new(&rask)
        .args(["run", mode])
        .arg(fixture(fixture_name))
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .stdin(std::process::Stdio::null())
        .output()
        .expect("failed to run rask");
    (
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
        out.status.code().unwrap_or(-1),
    )
}

// ─── Wide<T> data-parallel tests ─────────────────────────────

const WIDE_EXPECTED: &str = "10\n20\n300\n2, 4, 6, 8\n1\n4\n24\n";

#[test]
fn wide_basic_interp() {
    let (stdout, code) = run_interp("wide_basic.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, WIDE_EXPECTED);
}

// Closure-free Wide path runs natively; the CPU result is the reference
// semantics a device backend must match (conc.data-parallel/W3). Assert
// native and interp agree, and both are correct.
#[test]
fn wide_native_sum_matches_interp() {
    let (interp_out, interp_code) = run_interp("wide_native_sum.rk");
    let (native_out, native_code) = run_native("wide_native_sum.rk");
    assert_eq!(interp_code, 0, "interp failed");
    assert_eq!(native_code, 0, "native failed");
    assert_eq!(interp_out, "sum=10\n");
    assert_eq!(native_out, interp_out, "native != interp (W3 oracle)");
}

// ─── rask compile tests ──────────────────────────────────────

#[test]
fn compile_hello() {
    let (stdout, code) = compile_and_run("hello.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "Hello, World!\n");
}

#[test]
fn compile_arithmetic() {
    let (stdout, code) = compile_and_run("arithmetic.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "42\n");
}

#[test]
fn compile_print_types() {
    let (stdout, code) = compile_and_run("print_types.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "42 true hello\n");
}

#[test]
fn compile_multi_func() {
    let (stdout, code) = compile_and_run("multi_func.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "25\n");
}

#[test]
fn compile_exit_zero() {
    let (stdout, code) = compile_and_run("exit_zero.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "");
}

// ─── rask run --native tests ────────────────────────────────

#[test]
fn run_native_hello() {
    let (stdout, code) = run_native("hello.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "Hello, World!\n");
}

#[test]
fn run_native_arithmetic() {
    let (stdout, code) = run_native("arithmetic.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "42\n");
}

#[test]
fn run_native_multi_func() {
    let (stdout, code) = run_native("multi_func.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "25\n");
}

// ─── Copy semantics tests ─────────────────────────────────

#[test]
fn compile_copy_rebind() {
    let (stdout, code) = compile_and_run("copy_rebind.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "42 42\n");
}

#[test]
fn run_native_copy_rebind() {
    let (stdout, code) = run_native("copy_rebind.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "42 42\n");
}

// ─── Native codegen: structs, enums, closures, strings ──────

#[test]
fn compile_structs() {
    let (stdout, code) = compile_and_run("structs.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "42\n");
}

#[test]
fn compile_enums() {
    let (stdout, code) = compile_and_run("enums.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "75\n24\n");
}

#[test]
fn compile_closures() {
    let (stdout, code) = compile_and_run("closures.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "42\n");
}

// ─── Field defaults (FD1-FD5) ───────────────────────────────
// Omitted fields fill from declared defaults. Both backends construct
// structs by name, so filling defaults at desugar time covers both.

const FIELD_DEFAULTS_EXPECTED: &str =
    "localhost 8080 false\nexample.com 3000 true\n640 480 untitled\n800 480 copy\n";

#[test]
fn compile_field_defaults() {
    let (stdout, code) = compile_and_run("field_defaults.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, FIELD_DEFAULTS_EXPECTED);
}

#[test]
fn native_field_defaults() {
    let (stdout, code) = run_native("field_defaults.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, FIELD_DEFAULTS_EXPECTED);
}

#[test]
fn interp_field_defaults() {
    let (stdout, code) = run_interp("field_defaults.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, FIELD_DEFAULTS_EXPECTED);
}

// Field annotations (@rename/@no_serialize/@default) and privacy surface
// through reflect (#317: `comptime for` over `reflect.fields<T>()` now unrolls
// on native too). `serialized` is false for `@no_serialize` and `private`.
const FIELD_ANNOTATIONS_EXPECTED: &str =
    "name user_name true false\n\
     cache_key cache_key false false\n\
     login_count login_count true true\n\
     role role true true\n\
     token token false true\n";

#[test]
fn native_field_annotations() {
    let (stdout, code) = run_native("field_annotations.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, FIELD_ANNOTATIONS_EXPECTED);
}

#[test]
fn interp_field_annotations() {
    let (stdout, code) = run_interp("field_annotations.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, FIELD_ANNOTATIONS_EXPECTED);
}

// CT49: value.(field.name) inside the same unrolled loop, reading the actual
// field value back rather than just its FieldInfo metadata.
const DYNAMIC_FIELD_ACCESS_EXPECTED: &str = "x (x) = 1.5\ny (Y) = 2.5\n";

#[test]
fn native_dynamic_field_access() {
    let (stdout, code) = run_native("dynamic_field_access.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, DYNAMIC_FIELD_ACCESS_EXPECTED);
}

#[test]
fn interp_dynamic_field_access() {
    let (stdout, code) = run_interp("dynamic_field_access.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, DYNAMIC_FIELD_ACCESS_EXPECTED);
}

// #370 (field-position error type accepted) + #364 (Result field sized to match
// codegen so `tag` isn't clobbered).
#[test]
fn compile_result_struct_field() {
    let (stdout, code) = compile_and_run("result_struct_field.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "5\n999\n");
}

#[test]
fn native_result_struct_field() {
    let (stdout, code) = run_native("result_struct_field.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "5\n999\n");
}

// #347 — enum variant carrying a struct payload (Pos(Pt)) segfaulted natively;
// a scalar variant (Scalar(i32)) of the same enum must keep working.
#[test]
fn compile_enum_struct_payload() {
    let (stdout, code) = compile_and_run("enum_struct_payload.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "7\n9\n");
}

#[test]
fn native_enum_struct_payload() {
    let (stdout, code) = run_native("enum_struct_payload.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "7\n9\n");
}

// #347 family — returning/matching a struct ok-payload through a `T or E`.
#[test]
fn compile_result_struct_ok() {
    let (stdout, code) = compile_and_run("result_struct_ok.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "111 222 333\n");
}

#[test]
fn native_result_struct_ok() {
    let (stdout, code) = run_native("result_struct_ok.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "111 222 333\n");
}

// #365 family — one aggregate byte-copy helper. A struct payload copied
// through an Option slot must land byte-identical on both backends.
#[test]
fn compile_agg_copy_paths() {
    let (stdout, code) = compile_and_run("agg_copy_paths.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "1 2 3\nnone\n");
}

#[test]
fn native_agg_copy_paths() {
    let (stdout, code) = run_native("agg_copy_paths.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "1 2 3\nnone\n");
}

// Option/Result slot constructors — scalar Ok/Err/Some/none round-trip
// identically on both backends after routing through one constructor set.
#[test]
fn compile_wrap_constructors() {
    let (stdout, code) = compile_and_run("wrap_constructors.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "ok 5\nerr\neven 4\nno even\n");
}

#[test]
fn native_wrap_constructors() {
    let (stdout, code) = run_native("wrap_constructors.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "ok 5\nerr\neven 4\nno even\n");
}

// #259 family — ok/err arm routing by type identity, not capitalization.
// A lowercase-named err type used to be sent to the ok side on native (the
// err arm never ran); an uppercase ok struct is the mirror case. Both must
// route identically to the interpreter now.
const ERR_ROUTING_OUT: &str = "cfg 8080\ncfg err\nnum 7\nnum err\n";

#[test]
fn compile_err_routing() {
    let (stdout, code) = compile_and_run("err_routing.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, ERR_ROUTING_OUT);
}

#[test]
fn native_err_routing() {
    let (stdout, code) = run_native("err_routing.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, ERR_ROUTING_OUT);
}

#[test]
fn err_routing_native_matches_interp() {
    let (native, ncode) = run_native("err_routing.rk");
    let (interp, icode) = run_interp("err_routing.rk");
    assert_eq!(ncode, 0);
    assert_eq!(icode, 0);
    assert_eq!(native, interp, "native and interp must agree on ok/err routing");
}

// One element-size query — collections must allocate correctly-sized slots for
// i32 (4 bytes, no truncation), string (16), and struct (layout) elements,
// with Map keys/values sized independently. Native must equal interp.
const COLLECTION_SIZES_OUT: &str = "100\n200000\nalpha\nbeta\n1 2 3\n2\n";

#[test]
fn compile_collection_elem_sizes() {
    let (stdout, code) = compile_and_run("collection_elem_sizes.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, COLLECTION_SIZES_OUT);
}

#[test]
fn native_collection_elem_sizes() {
    let (stdout, code) = run_native("collection_elem_sizes.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, COLLECTION_SIZES_OUT);
}

#[test]
fn collection_elem_sizes_native_matches_interp() {
    let (native, ncode) = run_native("collection_elem_sizes.rk");
    let (interp, icode) = run_interp("collection_elem_sizes.rk");
    assert_eq!(ncode, 0);
    assert_eq!(icode, 0);
    assert_eq!(native, interp, "native and interp must agree on element sizes");
}

// while-let with an ok-side, uppercase-named type pattern must enter the loop.
// The capitalization heuristic previously routed `Reading` to the err side.
#[test]
fn compile_whilelet_ok_typepat() {
    let (stdout, code) = compile_and_run("whilelet_ok_typepat.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "0\n10\n20\ndone\n");
}

#[test]
fn native_whilelet_ok_typepat() {
    let (stdout, code) = run_native("whilelet_ok_typepat.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "0\n10\n20\ndone\n");
}

// ─── Stdlib method dispatch (T0.2) ───────────────────────────
// Dispatch is driven by the resolved receiver type + stub metadata, so
// native and interp must agree. Each fixture exercises one type family;
// the assertion pins native == interp == expected.

/// Assert a fixture's native and interpreter stdout match each other and
/// the expected output, and both exit 0.
fn assert_native_eq_interp(fixture_name: &str, expected: &str) {
    let (native, ncode) = run_native(fixture_name);
    let (interp, icode) = run_interp(fixture_name);
    assert_eq!(ncode, 0, "native exit for {}", fixture_name);
    assert_eq!(icode, 0, "interp exit for {}", fixture_name);
    assert_eq!(
        native, interp,
        "native != interp for {}\nnative: {:?}\ninterp: {:?}",
        fixture_name, native, interp
    );
    assert_eq!(native, expected, "unexpected output for {}", fixture_name);
}

#[test]
fn dispatch_vec_native_eq_interp() {
    assert_native_eq_interp("dispatch_vec.rk", "3\nfalse\n20\n30\n2\n");
}

// #399: `==`/`!=` on enums and structs compares contents on native, not the
// address of the operands' stack slots. Covers unit-variant enums, an enum with
// a payload, a struct with a string field, inequality, and an `if x == Variant`
// branch — all must match the interpreter.
#[test]
fn struct_enum_eq_native_eq_interp() {
    assert_native_eq_interp(
        "struct_enum_eq.rk",
        "true\nfalse\ntrue\ntrue\nfalse\nfalse\ntrue\ntrue\nfalse\nfalse\ntrue\nbranch-green\n",
    );
}

// #380: `T` widens to `T?` at an assignment lvalue (reassignment + field store)
// and the value is wrapped to `Some` on both backends.
#[test]
fn optional_widen_assign_native_eq_interp() {
    assert_native_eq_interp("optional_widen_assign.rk", "1042");
}

// #270: scalar `mutate` params write back through field/index projections
// (`swap_fields(mutate p.x, mutate p.y)`, `boost(mutate p.x)`). Since #899 a
// whole Copy variable writes back too — `modify_int(mutate z)` leaves `z` at
// 999, not 42 — because mem.parameters/PM2 says the caller keeps the value and
// gets the write, and that never depended on the argument's size. Native ==
// interp, before and after.
#[test]
fn scalar_mutate_writeback_native_eq_interp() {
    assert_native_eq_interp("scalar_mutate_writeback.rk", "2112999");
}

/// mem.linear/L4 (#882): `ensure` runs during unwind for a `Heap` box, not
/// only for a `@resource`.
///
/// Two bugs met here. `ensure drop(p)` marked the box moved at the `ensure`
/// rather than at scope exit, so any later read was a use-after-move and the
/// form `mem.heap` documents was unwritable. And the cleanup the unwinder runs
/// is a synthesized thunk whose copy of `p` was typed as the payload rather
/// than as the pointer cell the frame holds, so it freed the cell's address
/// instead of the block — `free(): invalid pointer`, SIGABRT on top of the
/// panic. The inline cleanup on the ordinary exit path had the load the thunk
/// was missing, which is why it only showed when something panicked.
///
/// Both ensures have to run, inner frame first, and the program has to die of
/// its own panic rather than of an allocator abort.
#[test]
fn ensure_runs_on_unwind_for_a_box_and_a_resource() {
    let rask = rask_binary();
    let run = |mode: &[&str]| -> (String, i32) {
        let out = Command::new(&rask)
            .args(mode)
            .arg(fixture("ensure_drop_on_unwind.rk"))
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .output()
            .expect("failed to run rask");
        (
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
            out.status.code().unwrap_or(-1),
        )
    };
    let modes: [(&str, &[&str]); 2] =
        [("native", &["run", "--native"]), ("interp", &["run", "--interp"])];
    for (mode, args) in modes {
        let (out, code) = run(args);
        assert_eq!(code, 101, "{mode}: a panic exits 101, not an allocator abort: {out}");
        assert!(out.contains("holding 1"), "{mode}: the box is readable after the ensure: {out}");
        assert!(out.contains("closed 9"), "{mode}: the outer frame's ensure runs too: {out}");
        assert!(out.contains("boom"), "{mode}: the panic is the program's own: {out}");
        assert!(
            !out.contains("invalid pointer") && !out.contains("free()"),
            "{mode}: the box's cleanup frees the block, not the cell: {out}"
        );
        assert!(!out.contains("MUST-NOT-PRINT"), "{mode}: nothing past the panic runs: {out}");
    }
}

// #411: nested struct-field assignment (`ln.a.x = v`) persists on native — the
// projected place stores into the base local instead of a value copy.
#[test]
fn nested_field_store_native_eq_interp() {
    assert_native_eq_interp("nested_field_store.rk", "50604");
}

// #411: field store into a Vec element (`v[i].hp = v`, `+=`) persists on native
// via read-modify-writeback.
#[test]
fn vec_elem_field_store_native_eq_interp() {
    assert_native_eq_interp("vec_elem_field_store.rk", "9925");
}

#[test]
fn dispatch_map_native_eq_interp() {
    assert_native_eq_interp("dispatch_map.rk", "3\ntrue\n2\nfalse\n2\n");
}

#[test]
fn dispatch_string_native_eq_interp() {
    assert_native_eq_interp(
        "dispatch_string.rk",
        "11\ntrue\ntrue\nHELLO, RASK\nhello, rask\nHello, World\n",
    );
}

#[test]
fn compile_strings() {
    let (stdout, code) = compile_and_run("strings.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "hello world\n5\n");
}

#[test]
fn compile_control_flow() {
    let (stdout, code) = compile_and_run("control_flow.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "55\n10\n");
}

#[test]
fn compile_range_patterns() {
    let (stdout, code) = compile_and_run("range_patterns.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "digit\nletter\nunderscore\nother\nF\nB\nA\n");
}

#[test]
fn compile_vec_basic() {
    let (stdout, code) = compile_and_run("vec_basic.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "3\n");
}

// ─── Interface-object vtable dispatch (task 1.4, issue #194) ─────
//
// `Shape` declares an incompatible method (returns Self, TR2) before the
// compatible ones, so the vtable holds compatible slots at 0/1 while the naive
// offset would be 1/2. Native codegen goes through the real vtable — the
// interpreter's by-name dispatch can't catch a wrong-slot miscompile, so this
// has to run the compiled binary.
#[test]
fn compile_interface_object_dispatch() {
    let (stdout, code) = compile_and_run("interface_object_dispatch.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "square=16\ncircle=75\n");
}

// XC2/XC3: a program overriding a non-core interface the stdlib hand-wrote for one
// of its own types. E0407 first shipped guarding on the *current* pass's stdlib
// mode, which says nothing about where the already-kept registration came from
// — so every stdlib type with a hand-written conformance became un-overridable.
// Runs rather than just checks: the point is that the program's block is the
// one that supplies the method, so the output has to be the program's spelling.
#[test]
fn a_program_may_override_a_stdlib_conformance() {
    let (stdout, code) = compile_and_run("conformance_overrides_stdlib.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "method\n");
}

// ─── Compile-error tests (should fail to compile) ────────────

fn compile_error(name: &str) -> bool {
    let rask = rask_binary();
    let error_fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .join("tests")
        .join("compile_errors")
        .join(name);

    let out = Command::new(&rask)
        .arg("check")
        .arg(&error_fixture)
        .output()
        .expect("failed to run rask check");

    // Should NOT succeed — return true if it correctly fails
    !out.status.success()
}

/// Like `compile_error`, but returns combined stdout+stderr so a test can
/// assert the failure is for the RIGHT reason (error code / message), not just
/// a non-zero exit on some unrelated error.
fn compile_error_output(name: &str) -> (bool, String) {
    let rask = rask_binary();
    let error_fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .join("tests")
        .join("compile_errors")
        .join(name);

    let out = Command::new(&rask)
        .arg("check")
        .arg(&error_fixture)
        .output()
        .expect("failed to run rask check");

    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    (!out.status.success(), combined)
}

/// A rejected literal stays in the token stream as an empty one of its kind,
/// so the escape error is the only error on the line (#1644).
#[test]
fn a_bad_escape_is_the_only_error() {
    let (failed, out) = compile_error_output("bad_escape_alone.rk");
    assert!(failed, "{out}");
    assert_eq!(out.matches("error[").count(), 1, "{out}");
    assert!(out.contains("error[E0003]"), "{out}");
}

/// Under `comptime`, `!` on an error or `none` says what it met and points at
/// the `!`, even inside a function the call reaches; a plain panic whose text
/// looks the same is still a panic, and a `!` in an `ensure` running after
/// another panic doesn't take over the report (#309).
#[test]
fn a_comptime_bang_says_what_it_met() {
    let cases: &[(&str, &[&str], &[&str])] = &[
        (
            "comptime_parse_rejects_literal.rk",
            &["the value computed here is an error: URL scheme \"ht!tp\"", "`!` found an error here"],
            &[],
        ),
        (
            "comptime_forced_error_in_callee.rk",
            &["the value computed here is an error: URL scheme", "8 |     let u = url.parse", "`!` found an error here"],
            &[],
        ),
        ("comptime_forced_none.rk", &["the value computed here is `none`", "`!` found `none` here"], &[]),
        (
            "comptime_panic_reads_like_forced.rk",
            &["can't compute this at compile time: ! on a value that was an error: fake"],
            &["the value computed here is an error", "`!` found"],
        ),
        (
            "comptime_bang_in_ensure_is_secondary.rk",
            &["error[R0001]"],
            &["is `none`", "`!` found", "is called here"],
        ),
    ];
    for (fixture, says, not) in cases {
        let (failed, out) = compile_error_output(fixture);
        assert!(failed, "{fixture}: {out}");
        assert_eq!(out.matches("error[").count(), 1, "{fixture}: {out}");
        for s in *says {
            assert!(out.contains(s), "{fixture}: should say `{s}`: {out}");
        }
        for s in *not {
            assert!(!out.contains(s), "{fixture}: shouldn't say `{s}`: {out}");
        }
    }
}

/// A name bound inside `unsafe p.q? as q` ends with the `unsafe`, so the
/// branch's `q` is the parameter: one unused-binding error, no mismatch
/// (#2932).
#[test]
fn an_unsafe_binding_ends_with_the_unsafe() {
    let (failed, out) = compile_error_output("unsafe_binding_ends_with_block.rk");
    assert!(failed, "{out}");
    assert_eq!(out.matches("error[").count(), 1, "{out}");
    assert!(out.contains("error[E0220]"), "{out}");
}

/// A refused hand-on of a borrowed part is one error: the value went on,
/// wrongly, so the leak checks don't also ask for the drop (#2542).
#[test]
fn a_refused_hand_on_is_not_also_a_leak() {
    let (failed, out) = compile_error_output("refused_hand_on_not_leaked.rk");
    assert!(failed, "{out}");
    assert_eq!(out.matches("error[").count(), 2, "{out}");
    assert!(out.contains("error[E0899]") && out.contains("error[E0835]"), "{out}");
}

/// The capture clash names the holder the code goes on to use, the same one
/// every run: it was picked in hash order, so `run` and `s2` alternated
/// (#2606). Hash order changes per process, so check several runs.
#[test]
fn a_capture_clash_names_the_holder_used_later() {
    for _ in 0..6 {
        let (failed, out) = compile_error_output("sequence_holds_mutate_receiver.rk");
        assert!(failed, "{out}");
        assert!(out.contains("captured for writing by `run`"), "{out}");
        assert!(!out.contains("captured for writing by `s2`"), "{out}");
    }
}

/// A generic written out per instance reports a mistake every instance
/// makes once, naming the instances (#2812).
#[test]
fn a_template_error_is_reported_once() {
    let (failed, out) = compile_error_output("template_error_reported_once.rk");
    assert!(failed, "{out}");
    assert_eq!(out.matches("error[").count(), 1, "{out}");
    assert!(out.contains("`used<Pt>`, `used<i64>`, `used<bool>`"), "{out}");
}

/// A keyword where a name goes says so, spelled as written (#1582).
#[test]
fn a_keyword_as_a_name_says_it_is_a_keyword() {
    let (failed, out) = compile_error_output("keyword_as_name.rk");
    assert!(failed, "{out}");
    assert!(out.contains("expected a name, found the keyword `none`"), "{out}");
    assert!(!out.contains("'None'"), "the lexer's token name, not the source:\n{out}");
}

/// `i32(x)` gets a fix that fits the two types: nothing when the value fits
/// on its own, `as` when every value fits, a named policy otherwise (#1577).
#[test]
fn a_primitive_type_called_names_the_conversion() {
    let (failed, out) = compile_error_output("primitive_type_called.rk");
    assert!(failed, "{out}");
    assert_eq!(out.matches("error[E0347]").count(), 3, "{out}");
    assert!(out.contains("`x.to<i32>()` fails"), "narrowing names a policy:\n{out}");
    assert!(out.contains("`f as f64` is the whole conversion"), "lossless is `as`:\n{out}");
    assert!(out.contains("drop the call: an `i32` becomes an `i64`"), "widening is implicit:\n{out}");
}

/// A newtype's wrap and unwrap hints name its own wrapped type, and only show
/// up when the other side is that type. `Money` (over `i64`) against `Board`
/// used to suggest `.value`, which gives an `i64`, not a `Board`.
#[test]
fn nominal_hint_only_for_wrapped_type() {
    let (failed, out) = compile_error_output("nominal_hint_only_for_wrapped_type.rk");
    assert!(failed, "{out}");
    assert!(!out.contains("underlying `Board`"), "{out}");
    assert!(!out.contains("wrap with `Meters(...)`"), "{out}");
    assert!(!out.contains("wrap with `Wrapped(...)`"), "{out}");
    assert!(out.contains("use `.value` to extract the underlying `i64` from `Money`"), "{out}");
    assert!(out.contains("wrap with `Money(...)`"), "{out}");
    assert!(out.contains("wrap with `Names(...)`"), "{out}");
    assert!(out.contains("wrap with `Ahead(...)`"), "{out}");
    assert!(out.contains("use `.value` to extract the underlying `i64?` from `Opt`"), "{out}");
}

/// `Payment.Cash(amount: i32)` is E0423 on the type, once per mistake, and the
/// arm body still sees `amount`.
///
/// `field: name` renames the field, so `i32` after the colon used to rename
/// `amount` to `i32`; the arm body then failed with "undefined symbol:
/// amount", which blames the wrong thing. A type after the colon is a type
/// test, so on a field that holds that type and others (`result: IoError` on
/// `i64 or IoError`) it is a real question and compiles. Only a field of
/// exactly that type makes the test empty.
/// E0868 in a `for` loop over a sequence that reads the changed variable says
/// to find the items first; the same change read by anything else is the
/// plain "changed while `f` still reads it".
#[test]
fn e0868_says_loop_only_when_the_walked_sequence_reads_it() {
    let (failed, out) = compile_error_output("sequence_loop_change_wording.rk");
    assert!(failed, "the fixture has to fail to check:\n{out}");
    assert!(out.contains("error[E0868]: `seen` changed in a loop over the sequence, which reads it"), "{out}");
    assert!(out.contains(".to_vec()"), "the loop wording names the fix:\n{out}");
    assert!(out.contains("error[E0868]: `v` changed while `f` still reads it"), "no loop at all:\n{out}");
    assert!(out.contains("error[E0868]: `u` changed while `g` still reads it"), "the reader isn't the sequence:\n{out}");
    assert_eq!(out.matches("in a loop over").count(), 1, "{out}");
}

#[test]
fn a_type_that_tests_nothing_in_a_field_pattern_is_its_own_error() {
    let (failed, out) = compile_error_output("pattern_field_type.rk");
    assert!(failed, "the fixture has to fail to check:\n{out}");
    assert_eq!(out.matches("error[E0423]").count(), 2, "one per written type, no more:\n{out}");
    assert!(
        out.contains("`amount: i32` tests a type the field always has, and binds nothing"),
        "the message says the test is empty:\n{out}"
    );
    assert!(out.contains("write `Payment.Cash(amount)` to bind it"), "the fix is the bare field:\n{out}");
    assert!(
        !out.contains("undefined symbol"),
        "the field is still bound, so nothing cascades:\n{out}"
    );
    // The same words on a union field are a test that binds nothing: using the
    // name says so, and a type the field can't hold is the ordinary mismatch.
    assert!(
        out.contains("error[E0424]: `result` is not bound: `result: i64` tests the field's type and binds nothing"),
        "a use of a name no pattern bound:\n{out}"
    );
    assert!(out.contains("`Money` is not a branch of `i64 or IoError`"), "an impossible type:\n{out}");
    // A struct matched by position: E0416, and its fix isn't what E0423 rejects.
    assert!(
        out.contains("Write `n`, since the field there is already of type `i64`"),
        "the positional fix binds the field:\n{out}"
    );
    assert!(!out.contains("`n: i64`"), "never the form E0423 rejects:\n{out}");
    // A bare name that isn't a type is a binding: the fix renames, since
    // `c: l` is E0100 (#2141).
    assert!(
        out.contains("Write `c as l` to bind it, or just `c`"),
        "a binding's fix is a rename:\n{out}"
    );
    assert!(!out.contains("`c: l`"), "never the form E0100 rejects:\n{out}");
}

/// mem.unsafe, debug-mode safety: a raw-pointer access through null panics in
/// a debug build and not in release, `@checked_unsafe` panics in both, and
/// `@unchecked_unsafe` in neither. Both attributes used to be read by nothing,
/// and nothing checked at all.
#[test]
fn raw_pointer_null_checks_follow_build_mode_and_attributes() {
    let rask = rask_binary();
    let run = |release: bool, args: &[&str]| {
        let bin = std::env::temp_dir().join(format!(
            "rask_ptrcheck_{}_{}_{}",
            release,
            std::process::id(),
            next_tmp_id()
        ));
        let mut cmd = Command::new(&rask);
        cmd.arg("compile");
        if release {
            cmd.arg("--release");
        }
        let out = cmd
            .arg(fixture("pointer_checks.rk"))
            .arg("-o")
            .arg(&bin)
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .output()
            .expect("rask compile");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let ran = Command::new(&bin).args(args).output().expect("run");
        let _ = std::fs::remove_file(&bin);
        (String::from_utf8_lossy(&ran.stderr).to_string(), ran.status.code())
    };
    let panicked = |r: &(String, Option<i32>), msg: &str| r.1 == Some(101) && r.0.contains(msg);

    let debug_plain = run(false, &[]);
    assert!(panicked(&debug_plain, "null pointer read"), "{debug_plain:?}");
    let debug_write = run(false, &["a", "b"]);
    assert!(panicked(&debug_write, "null pointer write"), "{debug_write:?}");
    let release_checked = run(true, &["a"]);
    assert!(panicked(&release_checked, "null pointer read"), "{release_checked:?}");
    // No check: the read faults rather than panicking.
    let release_plain = run(true, &[]);
    assert!(!panicked(&release_plain, "null pointer"), "{release_plain:?}");
    let debug_unchecked = run(false, &["a", "b", "c"]);
    assert!(!panicked(&debug_unchecked, "null pointer"), "{debug_unchecked:?}");
    // Through a field of the pointee: the address read is past null (#2785).
    let field_method = run(false, &["a", "b", "c", "d"]);
    assert!(panicked(&field_method, "null pointer read"), "{field_method:?}");
    let field_write = run(false, &["a", "b", "c", "d", "e"]);
    assert!(panicked(&field_write, "null pointer write"), "{field_write:?}");
}

/// struct.build/PR1-PR4: a profile from the root's `[profiles]` builds into
/// `build/<name>/` with its own keys over its parent's. `release-safe` keeps
/// the pointer checks a release drops; `tiny` inherits that and strips the
/// binary. `cfg.debug` follows the base, `cfg.profile` the name.
#[test]
fn declared_profiles_build_with_their_settings() {
    let rask = rask_binary();
    let dir = std::env::temp_dir()
        .join(format!("rask_profiles_{}_{}", std::process::id(), next_tmp_id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("rask.toml"),
        "schema = \"rask-package@3\"\n\n[package]\nname = \"prof\"\nversion = \"0.1.0\"\n\
         description = \"profiles\"\nlicense = \"MIT\"\n\n\
         [profiles.release-safe]\ninherits = \"release\"\nchecks = true\n\n\
         [profiles.tiny]\ninherits = \"release-safe\"\nopt-level = \"size\"\nstrip = true\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("main.rk"),
        "func read(p: *i64) -> i64 {\n    return unsafe { *p }\n}\n\n\
         func main() {\n\
         \x20   comptime if cfg.debug {\n        println(\"debug base\")\n    } else {\n        println(\"release base\")\n    }\n\
         \x20   comptime if cfg.profile == \"tiny\" {\n        println(\"named tiny\")\n    }\n\
         \x20   let zero: i64 = 0\n\
         \x20   let null: *i64 = unsafe transmute(zero)\n\
         \x20   println(\"{read(null)}\")\n}\n",
    )
    .unwrap();

    let build = |profile: &str| {
        let out = Command::new(&rask)
            .args(["build", "--profile", profile])
            .arg(&dir)
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .output()
            .expect("rask build");
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        (out.status.success(), text)
    };
    let run = |profile: &str| {
        let ran = Command::new(dir.join("build").join(profile).join("prof")).output().expect("run");
        format!("{}{}", String::from_utf8_lossy(&ran.stdout), String::from_utf8_lossy(&ran.stderr))
    };
    // Section names, from the ELF section header string table. Enough to
    // tell whether the link kept `.symtab` and `.debug_info`.
    #[cfg(target_os = "linux")]
    let sections = |profile: &str| {
        let bytes = std::fs::read(dir.join("build").join(profile).join("prof")).unwrap();
        let has = |name: &[u8]| bytes.windows(name.len()).any(|w| w == name);
        (has(b"\0.symtab\0"), has(b"\0.debug_info\0"))
    };

    for profile in ["release", "release-safe", "tiny"] {
        let (ok, text) = build(profile);
        assert!(ok, "--profile {profile} failed:\n{text}");
    }
    let safe = run("release-safe");
    assert!(safe.contains("release base"), "{safe}");
    assert!(safe.contains("null pointer read"), "checks = true keeps the check:\n{safe}");
    assert!(!run("release").contains("null pointer read"), "release drops it");
    let tiny = run("tiny");
    assert!(tiny.contains("named tiny"), "{tiny}");
    assert!(tiny.contains("null pointer read"), "inherited from release-safe:\n{tiny}");
    #[cfg(target_os = "linux")]
    {
        assert_eq!(sections("release-safe"), (true, false), "symbols kept, no DWARF");
        assert_eq!(sections("tiny"), (false, false), "strip = true");
    }

    let (ok, text) = build("ghost");
    assert!(!ok);
    assert!(text.contains("no profile `ghost`; pick one of `debug`, `release`, `release-safe`, `tiny`"), "{text}");

    // A broken profile fails every build, used or not.
    std::fs::write(
        dir.join("rask.toml"),
        "schema = \"rask-package@3\"\n\n[package]\nname = \"prof\"\nversion = \"0.1.0\"\n\
         description = \"profiles\"\nlicense = \"MIT\"\n\n\
         [profiles.a]\ninherits = \"b\"\n\n[profiles.b]\ninherits = \"a\"\n\n\
         [profiles.release]\ninherits = \"debug\"\n",
    )
    .unwrap();
    let (ok, text) = build("debug");
    assert!(!ok);
    assert!(text.contains("profiles inherit from each other in a circle"), "{text}");
    assert!(text.contains("`release` is built in and inherits from nothing"), "{text}");

    // A single file has no manifest, so only the built-ins.
    let single = Command::new(&rask)
        .args(["run", "--profile", "tiny"])
        .arg(dir.join("main.rk"))
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("rask run");
    let text = String::from_utf8_lossy(&single.stderr);
    assert!(!single.status.success());
    assert!(text.contains("no profile `tiny` for a single file"), "{text}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A release build drops `test` blocks (`std.testing/T1`), including after a
/// build script writes `.rk-gen/` and the packages are discovered again, on
/// the script's first run and when its cached result is reused (#2905).
#[test]
fn release_build_with_a_build_script_drops_test_blocks() {
    let rask = rask_binary();
    let dir = std::env::temp_dir()
        .join(format!("rask_gen_release_{}_{}", std::process::id(), next_tmp_id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("rask.toml"),
        "schema = \"rask-package@3\"\n\n[package]\nname = \"gen\"\nversion = \"0.1.0\"\n\
         description = \"generated source\"\nlicense = \"MIT\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("build.rk"),
        "func build(ctx: BuildContext) -> void or Error {\n\
         \x20   try ctx.write_source(\"answer.rk\", \"func answer() -> i64 \\{ return 42 \\}\\n\")\n\
         \x20   return\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("main.rk"),
        "func main() {\n    println(\"{answer()}\")\n}\n\n\
         test \"only a debug build compiles this\" {\n    let wrong: i64 = \"text\"\n}\n",
    )
    .unwrap();

    for pass in ["first", "cached"] {
        let out = Command::new(&rask)
            .args(["build", "--release"])
            .arg(&dir)
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .output()
            .expect("rask build");
        assert!(
            out.status.success(),
            "{pass} release build:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let ran = Command::new(dir.join("build").join("release").join("gen")).output().expect("run");
        assert_eq!(String::from_utf8_lossy(&ran.stdout), "42\n", "{pass}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// `rask run --interp` builds under the same profile a native run does: a
/// package's declared profiles, the built-ins for a single file (#2906).
#[test]
fn interp_run_follows_the_profile() {
    let rask = rask_binary();
    let dir = std::env::temp_dir()
        .join(format!("rask_interp_profile_{}_{}", std::process::id(), next_tmp_id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("rask.toml"),
        "schema = \"rask-package@3\"\n\n[package]\nname = \"ip\"\nversion = \"0.1.0\"\n\
         description = \"interp profile\"\nlicense = \"MIT\"\n\n\
         [profiles.fast]\ninherits = \"release\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("main.rk"),
        "func main() {\n\
         \x20   comptime if cfg.debug {\n        println(\"debug\")\n    } else {\n        println(\"release\")\n    }\n\
         \x20   comptime if cfg.profile == \"fast\" {\n        println(\"named fast\")\n    }\n}\n",
    )
    .unwrap();

    let run = |target: &std::path::Path, args: &[&str]| {
        let out = Command::new(&rask)
            .args(["run", "--interp"])
            .args(args)
            .arg(target)
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .output()
            .expect("rask run --interp");
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        (out.status.success(), text)
    };

    let (ok, text) = run(&dir.join("main.rk"), &["--release"]);
    assert!(ok && text.contains("release") && !text.contains("debug"), "single file, --release:\n{text}");
    let (ok, text) = run(&dir.join("main.rk"), &[]);
    assert!(ok && text.contains("debug"), "single file:\n{text}");
    let (ok, text) = run(&dir, &["--profile", "fast"]);
    assert!(ok && text.contains("release\nnamed fast"), "package, --profile fast:\n{text}");
    let (ok, text) = run(&dir, &["--profile", "ghost"]);
    assert!(!ok && text.contains("no profile `ghost`"), "package, unknown profile:\n{text}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// mem.unsafe/PT7: a pointer from `as_ptr()` on a local `Vec`, `string` or
/// array is checked against that local's storage in a debug build: in-bounds
/// accesses (a string's terminator included) run, one past the end panics
/// with the access named. Release doesn't check.
#[test]
fn raw_pointer_bounds_checks_use_where_the_pointer_came_from() {
    let rask = rask_binary();
    let run = |release: bool, args: &[&str]| {
        let bin = std::env::temp_dir().join(format!(
            "rask_ptrbounds_{}_{}_{}",
            release,
            std::process::id(),
            next_tmp_id()
        ));
        let mut cmd = Command::new(&rask);
        cmd.arg("compile");
        if release {
            cmd.arg("--release");
        }
        let out = cmd
            .arg(fixture("pointer_bounds.rk"))
            .arg("-o")
            .arg(&bin)
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .output()
            .expect("rask compile");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let ran = Command::new(&bin).args(args).output().expect("run");
        let _ = std::fs::remove_file(&bin);
        (
            String::from_utf8_lossy(&ran.stdout).to_string(),
            String::from_utf8_lossy(&ran.stderr).to_string(),
            ran.status.code(),
        )
    };
    let panicked = |r: &(String, String, Option<i32>), msg: &str| r.2 == Some(101) && r.1.contains(msg);

    let fine = run(false, &["a", "b", "c", "d"]);
    assert_eq!(fine.2, Some(0), "{fine:?}");
    assert!(fine.0.contains("20\nfine"), "{fine:?}");
    let vec_read = run(false, &[]);
    assert!(panicked(&vec_read, "raw pointer read outside"), "{vec_read:?}");
    let str_write = run(false, &["a"]);
    assert!(panicked(&str_write, "raw pointer write outside"), "{str_write:?}");
    let array_read = run(false, &["a", "b"]);
    assert!(panicked(&array_read, "raw pointer read outside"), "{array_read:?}");
    let walked = run(false, &["a", "b", "c"]);
    assert!(panicked(&walked, "raw pointer read outside"), "{walked:?}");
    let release = run(true, &["a", "b", "c", "d"]);
    assert!(release.0.contains("20\nfine"), "{release:?}");
}

/// `@packed` and `@align` were read by nothing; a malformed one is now an
/// error where it's written.
#[test]
fn malformed_layout_attributes_are_rejected() {
    let (failed, out) = compile_error_output("layout_attributes.rk");
    assert!(failed, "{out}");
    assert_eq!(out.matches("error[E0923]").count(), 6, "{out}");
}

/// #1637: `@align(N)` past 16 is honoured wherever the value lives, not only
/// in the layout. `malloc` gives 16, so without the aligned allocator a rack
/// of `@align(4096)` pages landed 16 bytes off and a Vec of them 688.
///
/// Native only: the interpreter's pointers are a buffer and an index, and the
/// address it reports for one is synthetic. Both backends check the values in
/// `tests/suite/t_align_above_16.rk`. A frame slot isn't checked here because
/// a program can't take a local's address yet (#1597).
#[test]
fn over_aligned_values_sit_on_their_alignment() {
    let (stdout, stderr, code) = run_capture("--native", "align_above_16_addresses.rk");
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(
        stdout,
        "vec 0\npages 0\nfield 0\nheap 0\nrack 0 0\nmap 0\nbox 0\nhuge 0\n",
        "each line is an address modulo its alignment"
    );
}

/// #1634: `transmute` needs both sides the same size, by the layout, and a
/// written target.
#[test]
fn transmute_sizes_and_targets_are_checked() {
    let (failed, out) = compile_error_output("transmute_size_mismatch.rk");
    assert!(failed, "{out}");
    assert_eq!(out.matches("error[E0921]").count(), 2, "{out}");
    assert!(out.contains("`Tagged` (8 bytes)"), "padding must count: {out}");
    let (failed, out) = compile_error_output("transmute_no_target.rk");
    assert!(failed, "{out}");
    assert_eq!(out.matches("error[E0922]").count(), 1, "{out}");
}

/// #1537: a field default is a compile-time constant (type.structs/FD1). One
/// that reaches I/O, declared or `@default`, is rejected where it's written,
/// named by its field rather than by the method desugar wrote for it.
#[test]
fn a_field_default_that_does_io_is_rejected() {
    let (failed, out) = compile_error_output("field_default_not_constant.rk");
    assert!(failed, "a default calling `println` must not compile: {out}");
    assert_eq!(out.matches("error[E0875]").count(), 2, "one error per default: {out}");
    assert!(out.contains("the default for field `retries`"), "{out}");
    assert!(out.contains("the default for field `tries`"), "{out}");
    assert!(!out.contains("__decode_default"), "the generated name leaked into the message: {out}");
}

/// #2801: a generic copy with two resource parameters blames each lost value
/// on the parameter that put it there, not on the first linear one.
#[test]
fn a_lost_resource_names_the_type_parameter_it_came_from() {
    let (failed, out) = compile_error_output("generic_frees_resource.rk");
    assert!(failed, "{out}");
    assert!(out.contains("`pair_kill` frees a `Heap`, and this call puts `B` = `Tok` in it"), "{out}");
    assert!(out.contains("`pair_kill` frees a `Heap`, and this call puts `A` = `Tik` in it"), "{out}");
    assert!(out.contains("`pair_toss` drops elements with `discard`, and this call gives it `B` = `Tok`"), "{out}");
    assert!(out.contains("`pair_toss` drops elements with `discard`, and this call gives it `A` = `Tik`"), "{out}");
}

/// A compile-time call reading a run-time variable names it. It used to say
/// the code "can't be built to run on its own", with no hint which name.
#[test]
fn a_comptime_value_reading_a_runtime_variable_names_it() {
    let (failed, out) = compile_error_output("comptime_reads_runtime_value.rk");
    assert!(failed, "{out}");
    assert_eq!(out.matches("`x` only has a value at run time").count(), 2, "{out}");
    assert!(out.contains("`base` only has a value at run time"), "{out}");
    assert!(out.contains("`base` is declared here"), "{out}");
    assert!(!out.contains("`y`"), "a `let` inside the block is known while compiling: {out}");
    // #2693: a local named like a module const is the local, not the const.
    assert_eq!(out.matches("`DEBUG` only has a value at run time").count(), 3, "{out}");
    assert!(out.contains("`N` only has a value at run time"), "{out}");
}

/// #1552: a compile-time value is computed while compiling or the program
/// doesn't compile. A const with no constant form used to run at startup with
/// a warning, and a field default that couldn't be computed was built where it
/// was used without a word.
#[test]
fn a_comptime_value_with_no_constant_form_is_rejected() {
    let (failed, out) = compile_error_output("comptime_no_constant_form.rk");
    assert!(failed, "an `any` const and a struct holding a Vec must not compile: {out}");
    assert_eq!(out.matches("error[E0383]").count(), 3, "one error per value, the default once: {out}");
    assert!(out.contains("as any Opaque"), "{out}");
    assert!(out.contains("field `items` of `Holder`"), "{out}");
    assert!(!out.contains("W0303"), "no fallback warning any more: {out}");
}

/// #1537: a default argument is held to the same rule as a field's default.
#[test]
fn a_default_argument_that_does_io_is_rejected() {
    let (failed, out) = compile_error_output("param_default_not_constant.rk");
    assert!(failed, "a default argument calling `println` must not compile: {out}");
    assert_eq!(out.matches("error[E0875]").count(), 2, "one error per default: {out}");
    assert!(out.contains("parameter `times` of `retry`"), "{out}");
    assert!(out.contains("parameter `attempts` of `send`"), "{out}");
    assert!(!out.contains("E0341"), "the method default's name has to resolve: {out}");
}

/// A default is folded at the width of its field, so overflowing it is a
/// compile error (type.overflow/CT1), not a panic on the first decode that
/// leaves the field out.
#[test]
fn a_field_default_that_overflows_is_rejected() {
    let (failed, out) = compile_error_output("field_default_overflows.rk");
    assert!(failed, "`@default(200 + 100)` on a u8 must not compile: {out}");
    assert!(out.contains("this arithmetic overflows `u8`: it comes to 300"), "{out}");
}

/// #1034: `some_u8 == 'h'` type-checked, then native compared the char as its
/// underlying scalar and answered `true` because 104 is both a byte and `'h'`,
/// while the interpreter refused at runtime. The comparison arms unify the
/// operand with the receiver and discard the result on purpose — mixed
/// signedness is allowed (ORD4) and would fail that unification — and
/// discarding it discarded every real mismatch with it.
/// #978: a primitive on the left of an operator accepted *any* right operand.
/// `f64 * Meters` type-checked and natively multiplied the struct's address —
/// `2.0 * Meters { v: 3.0 }` printed 281465035398656 — while `f < d` failed the
/// Cranelift verifier and `i == d` segfaulted. Same discarded unify as #1034,
/// across the float and arithmetic arms.
#[test]
fn primitive_operator_rejects_a_wrong_operand() {
    let (failed, out) = compile_error_output("primitive_operator_wrong_operand.rk");
    assert!(failed, "a primitive operator on a struct must not compile: {out}");
    // Seven bad operators, seven errors — and no follow-on "couldn't work out
    // the type", which is what pinning the result before reporting buys.
    assert_eq!(
        out.matches("error[E0382]").count(),
        7,
        "one error per bad operator, no more and no fewer: {out}"
    );
    // The operator is named as written, not as the desugared method.
    for op in ["`*`", "`+`", "`<`", "`==`", "`-`", "`<<`"] {
        assert!(out.contains(op), "message should name {op} as written: {out}");
    }
    assert!(
        !out.contains("E0361"),
        "a bad operand should not also report an un-inferrable binding: {out}"
    );
}

#[test]
fn integer_compared_to_char_is_rejected() {
    let (failed, out) = compile_error_output("char_int_comparison.rk");
    assert!(failed, "an integer compared to a char must not compile: {out}");
    assert!(
        out.contains("E0382"),
        "should be the incomparable-operands error, got: {out}"
    );
    assert!(
        out.contains("char"),
        "the message should name the char side: {out}"
    );
}

#[test]
fn error_annotation_against_a_container_initializer() {
    // #730: `unify` defers whenever either side is an unresolved generic, since
    // the name may still resolve — and a deferred `Equal` that never resolved
    // was dropped in silence. So `let probe: string = m` on a sync box passed.
    // Reported for a primitive against a stdlib container only: two *named*
    // types legitimately unify across names (union members, enum variants,
    // interface objects, nominal aliases) and judging those reported the stdlib's
    // own source as broken.
    let (failed, out) = compile_error_output("annotation_vs_container.rk");
    assert!(failed, "an annotation must be checked against a container init: {}", out);
    assert!(
        out.contains("expected `string`, found `Shared"),
        "should name both sides for the sync-box case: {}", out,
    );
    assert!(
        out.contains("expected `i64`, found `Sender"),
        "and for the tuple-destructured Sender: {}", out,
    );
}

#[test]
fn error_try_in_a_function_that_returns_nothing() {
    // Caught in review on #1057. `try` hands the error to the caller, so the
    // enclosing function has to declare somewhere for it to go — and a function
    // with no return type has nowhere. Only the concrete `T or E` operand
    // leaked: written where the operand's type isn't resolved yet, this has
    // always been reported.
    //
    // The cost of the leak was a new divergence. A test body is lowered as a
    // void function too, so "does this return void?" was standing in for "is
    // this a test?" — native panicked in ordinary helpers with a message about
    // test blocks, while the interpreter dropped the error and carried on to
    // exit 0. Both halves are gone: the checker rejects this, and MIR asks
    // whether the body really is a test's.
    let (failed, out) = compile_error_output("try_in_void_function.rk");
    assert!(failed, "`try` with no error branch to return through must be rejected: {}", out);
    assert!(
        out.contains("E0316"),
        "should be the non-propagating-context error: {}", out,
    );
    assert!(
        out.contains("found `void`"),
        "should name the return type that has nowhere to put the error: {}", out,
    );
    // Both sites, not just the first — `main` is the one people write.
    assert!(
        out.matches("error[E0316]").count() >= 2,
        "should report the helper and main, not stop at the first: {}", out,
    );
}

#[test]
fn error_union_narrowing_is_rejected() {
    // #1520: `T or A | B` went where `T or A` was wanted, at a `let`, a push
    // and an argument, and the backends then disagreed about the stored error.
    let (failed, out) = compile_error_output("error_union_narrowing.rk");
    assert!(failed, "a wider error union into a narrower slot must be rejected: {}", out);
    assert_eq!(out.matches("error[E0415]").count(), 3, "one error per narrowing site: {}", out);
    assert!(out.contains("can fail with `Other`"), "should name the error that doesn't fit: {}", out);
}

#[test]
fn try_without_an_error_branch_is_rejected() {
    // #1251: the same rule one step wider. The check asked "does this return
    // void?" when the question is "does this return type have a branch to
    // carry the error?" — and `i64` has one no more than `void` does.
    //
    // What the hole cost: `rask check` said OK, then native printed the result
    // word as if it were the payload (a stack address) and the interpreter
    // died at run time saying a method was missing on `Result`. Neither named
    // the program as the problem.
    let (failed, out) = compile_error_output("try_without_an_error_branch.rk");
    assert!(failed, "`try` into a return with no error branch must be rejected: {}", out);
    assert!(
        out.contains("found `i64`") && out.contains("found `string`")
            && out.contains("found `Config`"),
        "should name each return type that has nowhere to put the error: {}", out,
    );
    assert!(
        out.matches("error[E0316]").count() >= 3,
        "should report all three sites, not stop at the first: {}", out,
    );
}

#[test]
fn a_type_that_contains_itself_is_rejected() {
    // #1280: the frontend accepted a type it can never lay out. Layout then
    // guessed pointer size and printed a warning, and what happened next was
    // luck — an enum ran with an 8-byte layout any real payload would have
    // written past, and a struct through `T?` reached MIR and died there
    // blaming itself for a compiler bug.
    //
    // The message also has to name the door: `Heap<T>` for a single owner,
    // `Rack` + `Link<T>?` for nodes that point at each other.
    let (failed, out) = compile_error_output("recursive_type_has_no_size.rk");
    assert!(failed, "a type containing itself inline must be rejected: {}", out);
    assert!(
        out.matches("error[E0890]").count() >= 4,
        "the struct, the enum, the tuple and the two-type cycle: {}", out,
    );
    assert!(
        out.contains("Heap<Node>") && out.contains("Rack") && out.contains("Link<Node>"),
        "should name both containers that break the cycle: {}", out,
    );
    // The cycle through a second type names the path, since the field's own
    // type looks innocent.
    assert!(
        out.contains("Vertex -> Edge"),
        "should spell the chain for an indirect cycle: {}", out,
    );
    // Layout and the copy rule leave a rejected type alone: `Grow<T>` drew a
    // stream of "unresolved generic type in layout" warnings first (#1973).
    assert!(!out.contains("warning"), "only the rejection, no layout warnings: {}", out);
}

#[test]
fn benchmarks_build_natively_with_boxes_consts_and_collections() {
    // #1563: benchmarks had their own copy of the back end. It registered no
    // vtables and left module consts out of lowering, so boxing to `any I` or
    // reading a const failed to compile, and the command quietly re-ran
    // everything on the interpreter. It also freed each benchmark's
    // collections a second time, so a body that owned a Vec died on a signal.
    let rask = rask_binary();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("benchmark_boxes_and_consts.rk");
    let out = Command::new(&rask)
        .arg("benchmark")
        .arg(&fixture)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask benchmark");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(out.status.success(), "benchmarks should run: {}", combined);
    assert!(combined.contains("(native)"), "should run natively: {}", combined);
    assert!(!combined.contains("interpreter"), "no interpreter run: {}", combined);
    assert_eq!(combined.matches("ops/sec").count(), 3, "all three timed: {}", combined);
}

#[test]
fn a_failing_benchmark_body_is_reported_not_timed() {
    // #1182: every pass discarded its result, so a body that panicked still
    // produced min/max/mean/median — timings for how long it took to fail,
    // printed beside the benchmarks that worked. Worse, native *did* notice the
    // non-zero exit and then fell back to the interpreter, which re-ran the
    // body and timed it: a divide-by-zero benchmark came out at 1.7M ops/sec
    // and `rask benchmark` exited 0.
    let rask = rask_binary();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("benchmark_body_fails.rk");
    let out = Command::new(&rask)
        .arg("benchmark")
        .arg(&fixture)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask benchmark");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(
        !out.status.success(),
        "a benchmark whose body fails must not exit 0: {}", combined,
    );
    assert!(
        combined.contains("division by zero"),
        "should say what went wrong: {}", combined,
    );
    // The tell for the old behaviour: a timings line for the failing benchmark.
    assert!(
        !combined.contains("ops/sec"),
        "no timings once a body failed — they measure the failure: {}", combined,
    );
    assert!(
        !combined.contains("falling back to interpreter"),
        "a failed body is not a reason to re-run it on the interpreter: {}", combined,
    );
}

#[test]
fn error_catch_void_body_blames_itself_not_a_later_use() {
    // #876: `catch e => { println(...) }` supplies a void fallback, which is
    // only legal when the value's success type is actually void. When that
    // type was still open, the checker used to *decide* it from this catch's
    // own void body — so a later, correctly-typed use of the same value
    // (`a catch _ => -1`, a real `i64` fallback) got blamed for the mismatch
    // instead of the void-bodied catch that's actually wrong.
    let (failed, out) = compile_error_output("catch_void_body_blame.rk");
    assert!(failed, "a void catch on a non-void success type must be rejected: {}", out);
    assert!(
        out.contains("expected `i64`, found `void`"),
        "should name the real success type, not void: {}", out,
    );
    assert!(
        out.contains("catch_void_body_blame.rk:12:5"),
        "should blame the void-bodied catch's own line, not the later use: {}", out,
    );
}

#[test]
fn error_module_used_without_import() {
    // #723: the stdlib's source is resolved alongside the program and declares
    // each module as a plain type (`struct math { }`), so the name was in scope
    // whether or not it was imported. `math.sin(x)` with no import passed
    // `rask check`, compiled, and ran natively — and died on the interpreter,
    // which binds a module only when it sees the import declaration.
    let (failed, out) = compile_error_output("module_without_import.rk");
    assert!(failed, "a module used without importing it must be rejected: {}", out);
    for module in ["math", "fs"] {
        assert!(
            out.contains(&format!("`{module}` is not in scope")),
            "should name `{module}`: {out}",
        );
        assert!(
            out.contains(&format!("import {module}")),
            "should show the import as the fix for `{module}`: {out}",
        );
    }
}

// #977: the four namespace rules of `struct.modules`, all four of which were
// specified and none enforced. IM1 leaked twice over — the stdlib's source is
// resolved into the program's scope, so every module and type it declares was
// visible unasked, and a type *annotation* wasn't looked at at all. BI3 leaked on
// exactly the names the stdlib also declares, because the check asked what the
// scope held and `collections.rk`'s own `struct Vec<T>` had replaced the builtin
// binding. BF3 wasn't implemented.
#[test]
fn error_namespace_rules() {
    let (failed, out) = compile_error_output("namespace_rules.rk");
    assert!(failed, "the namespace rules must be enforced: {}", out);

    // IM1, in expression position and in an annotation.
    assert!(
        out.contains("`Instant` is not in scope"),
        "IM1: a stdlib type needs its import: {}", out,
    );
    assert!(
        out.contains("`StringBuilder` is not in scope"),
        "IM1: including in a type annotation: {}", out,
    );
    // A local's annotation. The check began as a pass over declarations, so it
    // never looked inside a function body — the most ordinary way to write the
    // thing the rule rejects was the one way it didn't catch.
    assert!(
        out.contains("`Metadata` is not in scope"),
        "IM1: including on a `let`: {}", out,
    );
    // The module-import half (#999). `import http` binds `http`; it does not
    // hand over the nine type names http exports. Registering them made
    // `import http` and `import http.Request` mean the same thing, so naming the
    // type bought nothing — and no language with both import forms has them
    // agree.
    assert!(
        out.contains("`Request` is not in scope"),
        "IM1: a module import does not bring its types in bare: {}", out,
    );
    // IM4 is what makes the fix applicable — the code is written against the
    // bare name, so `import time.Instant` keeps it working where plain
    // `import time` would mean rewriting the use.
    assert!(
        out.contains("import time.Instant"),
        "the fix should name the module and the type: {}", out,
    );

    // IM8, naming the module the collision is with.
    assert!(
        out.contains("`Duration` is already in scope from `time`"),
        "IM8: a declaration may not take an imported name: {}", out,
    );

    // BI3, on a name the stdlib also declares — the case that leaked.
    assert!(
        out.contains("`Vec` is a built-in type") && out.contains("`Option` is a built-in type"),
        "BI3: builtin names are reserved even where the stdlib declares them too: {}", out,
    );

    // BF3.
    assert!(
        out.contains("`println` is a built-in function"),
        "BF3: BF1's functions are reserved: {}", out,
    );

    // And what stays legal: a name of one's own, a builtin function outside
    // BF1's set, a stdlib type this file hasn't imported, and — the one that
    // regressed — a generic type parameter named after a real stdlib type.
    // `Output`, `Response` and `Input` collide with `os.Output`, `http.Response`
    // and nothing; the annotation check read type strings by name and reported
    // all of them as missing imports, which is the collision #915 exists to
    // make the parameter win.
    // `Method` is the other side of the module-import rule: `import http` is in
    // the file and http exports a `Method`, so binding only `http` is what
    // leaves the name free for the program's own enum.
    for legal in [
        "Budget9", "`max`", "`Handle`", "`Output`", "`Response`", "`Input`",
        "`Method`",
    ] {
        assert!(
            !out.contains(legal),
            "{} should not be reported: {}", legal, out,
        );
    }
    assert_eq!(
        out.matches("error[").count(), 9,
        "nine errors, no more: {}", out,
    );
}

// #500: a free function named with a keyword can be declared but never called,
// so the declaration is rejected — and the message says why, instead of the
// backwards type error the call site used to produce.
#[test]
fn error_keyword_fn_name() {
    let (failed, out) = compile_error_output("keyword_fn_name.rk");
    assert!(failed, "`func check(...)` must be rejected: {}", out);
    assert!(
        out.contains("`check` is a keyword"),
        "should name the keyword: {}", out,
    );
}

// #713: one error variant covers four different interface requirements, and it
// used to give all four the same advice — "implement `Interface` for `Type`",
// explained in terms of interface objects. That is not advice anyone can take on a
// numeric bound (`Integer` is a set of primitive types, not a list of methods),
// and at a call site it points at the wrong file. A bound naming an interface that
// doesn't exist had no type to blame at all and reported `_`.
#[test]
fn error_interface_bound_messages() {
    let (failed, out) = compile_error_output("interface_bound_messages.rk");
    assert!(failed, "unsatisfied interface requirements must be rejected: {}", out);
    assert!(
        !out.contains("`_` does not implement"),
        "an unknown interface is a name problem, not a mystery type: {}", out,
    );
    assert!(
        out.contains("did you mean `Integer`?"),
        "a misspelt interface should suggest the real one: {}", out,
    );
    // The numeric bound explains membership and lists the members.
    assert!(
        out.contains("is not one of the types `Integer` covers"),
        "a numeric bound is membership, not missing methods: {}", out,
    );
    assert!(
        !out.contains("implement `Integer` for"),
        "nothing can implement a numeric interface, so that must not be the fix: {}", out,
    );
    // The other three keep their own advice, each naming what to do where.
    // The conformance header names the method that is absent and the signature
    // to write: "missing methods" on a block one method short is a hunt.
    for expected in [
        "`Silent` has no `greet`, which `Greeter` requires",
        "func greet(self) -> string",
        "pass a type that implements `Greeter`",
        "implement the interface before boxing",
    ] {
        assert!(out.contains(expected), "missing advice {:?}: {}", expected, out);
    }
    assert!(
        !out.contains("casting to an interface object requires"),
        "the interface-object wording belongs to the cast alone: {}", out,
    );
}

// OPT3/OPT11/OPT13/OPT32: the optional operator family needs an absent branch
// to work on. All three used to be rejected only as a side effect of the shape
// they were rewritten into, and reported it that way — `n ?? -1` said "expected
// `i64`, found `i32 or _`" and advised changing the type to the one already
// written (#645). Pins the message, the `.get(k)` advice for the index case,
// and the count: eight mistakes, eight errors, nothing extra from the cascade and
// nothing for the legal shapes in the same file. Two of the `??`s have an
// operand whose type settles late; those used to blame `m.insert` (#1290).
#[test]
fn error_optional_operators_need_optionals() {
    let (failed, out) = compile_error_output("optional_operators_need_optionals.rk");
    assert!(failed, "`??`/`!`/`take` on a non-optional must be rejected: {}", out);
    assert_eq!(
        out.matches("error[E0831]").count(), 6,
        "one per `??`: a local, a string, a map index, a struct field, a call \
         whose closure settles last, a generic handing back a number: {}", out,
    );
    assert!(!out.contains("E0308"), "no mismatch blamed on another line: {}", out);
    assert_eq!(
        out.matches("error[E0832]").count(), 1,
        "one `!` on a non-optional: {}", out,
    );
    assert_eq!(
        out.matches("error[E0365]").count(), 1,
        "one `take` on a non-optional place: {}", out,
    );
    assert!(
        out.contains("m.get(k) ?? fallback"),
        "the index case should point at `.get`, not at the `??`: {}", out,
    );
    assert!(
        !out.contains("E0361"),
        "a rejected operator poisons its result, so no follow-on \"couldn\'t work \
         out the type\": {}", out,
    );
}

// ER11: a bare `T` becomes a `T or E` at `return` and nowhere else. The rule was
// always enforced; the message wasn't — the generic mismatch answered, and its
// "change this to type `i64 or LoadError`" was what the author had already
// written (#550, #641, #701). Pins the message and the count: four rejected
// positions, and the legitimate uses in the same file stay clean.
//
// The method argument is the fourth. It only started giving this message once
// the checker routed method arguments through the same coercion decision as
// every other position — before that it plain-unified and the generic mismatch
// answered there (#701).
#[test]
fn error_no_auto_wrap_outside_return() {
    let (failed, out) = compile_error_output("no_auto_wrap_outside_return.rk");
    assert!(failed, "a bare value at a non-return position must be rejected: {}", out);
    assert!(
        out.contains("auto-wrap only fires at `return`"),
        "should name the rule, not report a bare mismatch: {}", out,
    );
    assert!(
        out.contains("i64 or LoadError"),
        "should name the error type rather than printing `<type#N>`: {}", out,
    );
    assert_eq!(
        out.matches("error[E0828]").count(), 4,
        "one per coercion position — binding, argument, method argument, field — \
         and nothing for the wrapped-by-a-call forms or the optional: {}", out,
    );
}

// #559: a `with` block's guard binding is access to the box's payload for the
// block's duration, not a value of its own — returning it raw let a caller
// keep reading through the mutex after the lock released. Struct payloads
// are rejected; a field read, a method call, and a scalar payload (the
// flagship example's `with counter.write() as c { c }`) all still compile.
#[test]
fn error_with_guard_escapes() {
    let (failed, out) = compile_error_output("with_guard_escapes.rk");
    assert!(failed, "returning a struct `with` guard raw must be rejected: {}", out);
    assert!(
        out.contains("can't leave its block"),
        "should name the with-guard-escape rule: {}", out,
    );
    assert_eq!(
        out.matches("error[E0829]").count(), 1,
        "only the bare-identifier case should fire — the field read, method \
         call, and scalar payload in the same file are all legitimate: {}", out,
    );
}

// #646: the error side of a `T or E` printed as `<type#N>` instead of the name.
// The pass that fills type names in was a hand-written match with a catch-all
// covering 17 of the 33 type-carrying variants, so anything added later fell
// through. Three different codes in one file, because the original bug was
// invisible to any single message — `Mismatch` was always correct.
#[test]
fn error_type_named_in_diagnostics() {
    let (failed, out) = compile_error_output("error_type_named_in_diagnostics.rk");
    assert!(failed, "wrapper-method and flat-try misuse must be rejected: {}", out);
    assert!(
        !out.contains("<type#"),
        "no diagnostic may leak an internal type id: {}", out,
    );
    for expected in ["no method `ok` on `i64 or IoError`",
                     "no method `unwrap_or_else` on `i64 or IoError`",
                     "`i64? or IoError`"] {
        assert!(out.contains(expected), "missing {:?} in: {}", expected, out);
    }
}

// A struct or enum name in call position used to type-check silently and then
// die in MIR lowering as "method `next` on receiver of unresolved type".
// `Name(value)` is the nominal-type constructor (T7); a struct names its
// fields (S1), and an enum is one of its variants.
#[test]
fn error_type_called_as_function() {
    let (failed, out) = compile_error_output("type_called_as_function.rk");
    assert!(failed, "`TaskId(1)` on a struct must be rejected: {}", out);
    assert!(
        out.contains("E0416") && out.contains("value: …")
            && out.contains("E0345") && out.contains("Color.Variant"),
        "should name both cases with their fix: {}", out,
    );
}

// #341, ER31a: `try` wraps a propagated error into the caller's error enum, but
// only when one variant fits. Two that fit is a question for the author, and the
// answer changes behaviour — so the compiler asks instead of picking.
#[test]
fn error_ambiguous_error_wrap() {
    let (failed, out) = compile_error_output("ambiguous_error_wrap.rk");
    assert!(failed, "two variants wrapping the same error must be rejected: {}", out);
    assert!(
        out.contains("E0359") && out.contains("`Store` and `Fatal`")
            && out.contains("catch e => return ApiError.Store(e)"),
        "should name both candidates and how to choose: {}", out,
    );
}

// #506: a `{...}` in a string that isn't a single expression (plus an optional
// format spec) is rejected, instead of parsing whatever fits and dropping the
// rest — which is how a JSON body reached json.decode as the string "x".
#[test]
fn error_bad_interpolation() {
    let (failed, out) = compile_error_output("bad_interpolation.rk");
    assert!(failed, "a malformed interpolation must be rejected: {}", out);
    assert!(
        out.contains("is not a valid interpolation"),
        "should name the interpolation as the problem: {}", out,
    );
}

// #551, T10: honouring a nominal newtype's `implements` list means the list has
// to stay a list — an unlisted interface is still not inherited.
#[test]
fn error_nominal_interface_not_listed() {
    let (failed, out) = compile_error_output("nominal_interface_not_listed.rk");
    assert!(failed, "an unlisted interface must not be inherited: {}", out);
    // The arithmetic is named by its operator rather than by the method
    // desugaring produced: `+` resolves against a declared `Add`, and the
    // newtype's `implements` list doesn't have one.
    assert!(
        out.contains("no method `lt`") && out.contains("no `+` between `OnlyEq`"),
        "should reject both the unlisted ordering and the arithmetic: {}", out,
    );
}

// A stdlib module function's declared type-param bound is checked against the
// written type argument. `decode<T: Decode>` had the bound dropped during stub
// loading, so `json.decode<WithPtr>` type-checked and blew up later — in MIR
// lowering on native, as a bogus "missing field" on interp.
#[test]
fn error_decode_bound_not_satisfied() {
    let (failed, out) = compile_error_output("decode_bound_not_satisfied.rk");
    assert!(failed, "a non-Decode type argument must be rejected: {}", out);
    assert!(
        out.contains("E0388") && out.contains("cannot be decoded"),
        "should say the type can't be decoded, not that it's missing methods: {}", out,
    );
}

// std.encoding/E12b: the `decode` in a `Decode` block has one shape a decoder
// can call. Each way to break it is reported once, at the method.
#[test]
fn error_decode_malformed() {
    let (failed, out) = compile_error_output("decode_malformed.rk");
    assert!(failed, "a `decode` a decoder can't call must be rejected: {}", out);
    assert_eq!(out.matches("error[E0425]").count(), 9, "nine shapes are E0425: {}", out);
    for want in [
        "`WithSelf`'s `decode` can't be used by a decoder",
        "`decode` is written with `self`",
        "`decode` takes 2 parameters, it needs one",
        "the parameter is `mutate` or `take`",
        "write the parameter plain, `func decode(raw: i64)",
        "`decode` returns `NoReject`, it needs to return `NoReject or SomeError`",
        "`Opaque` can't be decoded, so nothing can read it from the input",
        "`Boxed<T>` is generic",
        "`Loop` goes through itself",
        "`LoopOpt` goes through itself",
        "`Ping` goes through itself",
    ] {
        assert!(out.contains(want), "missing `{want}` in:\n{out}");
    }
    // A rejection with no `message()` has its own error, and the adapter the
    // compiler writes beside `decode` adds none of its own.
    assert_eq!(out.matches("error[E0344]").count(), 1, "{}", out);
    assert!(
        !out.contains("E0308") && !out.contains("E0313") && !out.contains("E0361") && !out.contains("E0893"),
        "no second error out of code the author never wrote: {}", out,
    );
}

// std.encoding/E12b: a type that reads itself through its own `decode` isn't
// auto-`Encode`, because the fields it would write aren't what `decode` reads.
// Reached directly, through a `Vec` field and through a `Map` value; one that
// writes its own `encode` is fine, and an empty `Encode` block is not.
#[test]
fn error_encode_skips_decode() {
    let (failed, out) = compile_error_output("encode_skips_decode.rk");
    assert!(failed, "writing a type that decodes through its own decode must be rejected: {}", out);
    assert_eq!(
        out.matches("error[E0426]").count(), 5,
        "`Port`, the `Listener` that holds a `Vec<Port>`, the `Routes` that holds a `Map`, and the `Flag` \
         with an empty `Encode` block, at the block and where it is written: {}", out,
    );
    assert!(
        !out.contains("E0333"),
        "an empty `Encode` block isn't missing a method, it is the wrong block: {}", out,
    );
    assert!(
        out.contains("`Port` is read as a `u16` and would be written as its fields")
            && out.contains("`Listener` holds a `Port`"),
        "should name the type, what it is read as, and the type it was reached through: {}", out,
    );
    assert!(
        out.contains("Port implements Encode") && out.contains("func encode(self) -> u16") && out.contains("@no_encode"),
        "should show the `encode` and the opt-out: {}", out,
    );
    assert!(
        !out.contains("fields really are what gets written"),
        "the empty block is the mistake, not a fix to offer: {}", out,
    );
}

// std.encoding/E12b: the `encode` in an `Encode` block has one shape an encoder
// can call. Each way to break it is reported once, at the method.
#[test]
fn error_encode_malformed() {
    let (failed, out) = compile_error_output("encode_malformed.rk");
    assert!(failed, "an `encode` an encoder can't call must be rejected: {}", out);
    assert_eq!(out.matches("error[E0425]").count(), 9, "nine shapes: {}", out);
    for want in [
        "`NoSelf`'s `encode` can't be used by an encoder",
        "`encode` has no `self`",
        "`encode` takes 1 parameter besides `self`, it needs none",
        "`self` is `mutate` or `take`",
        "`encode` returns `i64 or Why`",
        "`encode` returns `void`",
        "`Opaque` can't be encoded, so nothing can write it",
        "`Boxed<T>` is generic",
        "`Loop` goes through itself",
        "`LoopOpt` goes through itself",
    ] {
        assert!(out.contains(want), "missing `{want}` in:\n{out}");
    }
    assert!(
        !out.contains("E0893") && !out.contains("E0308") && !out.contains("E0313"),
        "no second error out of code the author never wrote: {}", out,
    );
}

// A bound on a type the checker doesn't know yet when it checks the call.
// `Port.new(n)` on a program's own type answers through a constraint the solver
// settles later, and `json.decode(text)` takes its target from the binding, so
// both reach the bound as an open variable. The bound used to be dropped there
// and the call compiled: the encoder wrote fields a `decode` can't read, the
// decoder had no value for a private field. It is kept, and checked once the
// type has settled.
#[test]
fn error_bound_on_unsettled_type() {
    let (failed, out) = compile_error_output("bound_on_unsettled_type.rk");
    assert!(failed, "a bound on a type settled after the call must still be checked: {}", out);
    for (code, what) in [
        ("E0426", "`Port` cannot be encoded"),
        ("E0377", "`Gate` cannot be decoded"),
        ("E0388", "`RawBuf` cannot be encoded"),
    ] {
        assert_eq!(out.matches(code).count(), 1, "{code} ({what}) once: {out}");
        assert!(out.contains(what), "missing `{what}` in:\n{out}");
    }
    // The fix shows the block as a block: the body sits deeper than the header.
    let depth = |needle: &str| {
        out.lines().find(|l| l.contains(needle)).map(|l| l.len() - l.trim_start().len())
    };
    let header = depth("Port implements Encode {").expect("the fix shows the block");
    let body = depth("func encode(self) -> u16 {").expect("the fix shows the method");
    assert!(body > header, "the fix keeps its indentation ({header} vs {body}): {out}");
}

// #1957: a type with a part the checker hasn't settled is printed with `_` for
// that part. The message used to say `Vec<Self>`, a name nobody wrote.
#[test]
fn error_unencodable_open_type_says_underscore() {
    let (failed, out) = compile_error_output("json_unencodable_unsettled.rk");
    assert!(failed, "{}", out);
    assert!(out.contains("`(i64, Vec<_>)` cannot be encoded"), "open part is `_`: {}", out);
    assert!(!out.contains("Self"), "no `Self` in a free-standing type: {}", out);
}

// #506: an @unimplemented stdlib *module* function is caught at the call, the
// way a method on a receiver already was. `json.decode` used to type-check and
// then segfault; it's implemented now, so `json.to_value` stands in.
#[test]
fn error_unimplemented_module_fn() {
    let (failed, out) = compile_error_output("unimplemented_module_fn.rk");
    assert!(failed, "an unimplemented module function must be rejected: {}", out);
    assert!(
        out.contains("E0349") && out.contains("json.to_value"),
        "should name the function and the unimplemented code: {}", out,
    );
}

// #539: `{}` needs Displayable (std.fmt/D4). Before this, printing a struct
// failed in codegen with "Function not found: Point_to_string" and printing an
// optional printed its address on native and blew up at runtime on interp.
#[test]
fn error_not_displayable() {
    let (failed, out) = compile_error_output("not_displayable.rk");
    assert!(failed, "printing a non-Displayable type must be rejected: {}", out);
    assert!(
        out.contains("E0826") && out.contains("Point"),
        "should name the struct and the Displayable rule: {}", out,
    );
    assert!(
        out.contains("i64?"),
        "should catch the optional too, and name it as the user wrote it: {}", out,
    );
}

/// std.fmt/D1: a `cstring` isn't Displayable — its text can fail to come back
/// — so rendering one is E0826, and the fix names `decode()` instead of a
/// conformance nobody can add to a stdlib type.
#[test]
fn error_cstring_points_at_decode() {
    let (failed, out) = compile_error_output("cstring_not_displayable.rk");
    assert!(failed, "rendering a cstring must be rejected: {out}");
    assert_eq!(out.matches("error[E0826]").count(), 2, "the call and the placeholder: {out}");
    assert!(out.contains("decode()"), "the fix names decode(): {out}");
    assert!(!out.contains("implements Displayable {"), "no conformance suggestion: {out}");
}

// A bare literal used to bind to whatever type it met first, so
// `func f() -> string { return 1 }` type-checked. Found chasing #383, where a
// `T? or E` return silently accepted anything numeric.
#[test]
fn error_literal_wrong_type() {
    let (failed, out) = compile_error_output("literal_wrong_type.rk");
    assert!(failed, "an int literal is not a string: {}", out);
    assert!(
        out.contains("expected `string`"),
        "should name the expected type: {}", out,
    );
}

// #778: `5u64 + (-10i32)` used to type-check and print 18446744073709551611 on
// both backends. `resolve_integer_method` unified the operand with the receiver
// and discarded the failure, so the signed side's bits got reinterpreted.
// Comparison keeps crossing signedness (ORD4) — that half is the exception, and
// the test below pins it so the fix doesn't take it out too.
#[test]
fn error_mixed_signedness_arithmetic() {
    let (failed, out) = compile_error_output("mixed_signedness_arithmetic.rk");
    assert!(failed, "mixed-signedness arithmetic must not compile: {}", out);
    for op in ["`+`", "`-`", "`*`", "`/`", "`%`", "`&`", "`|`", "`^`", "`<<`", "`>>`"] {
        assert!(
            out.contains(&format!("{} between", op)),
            "should reject {}: {}", op, out,
        );
    }
    // One error per site — a mixed-sign operator pins its result to the
    // receiver on the way out, so no "couldn't work out the type" behind it.
    assert!(
        !out.contains("E0361"),
        "the rejection shouldn't drag a second error along: {}", out,
    );
}

// #812: `resolve_named` resolved a generic type's *base* and left its arguments
// alone, so `Map<TaskId, string>` held `UnresolvedNamed("TaskId")` for a type
// declared in the same file. An unresolved name is treated as "fits anything" —
// which is right for an open type parameter and wrong for a declared type — so the
// key position accepted anything at all. Only the form that writes the arguments
// on the constructor was affected; annotating the binding took a path that
// resolved them.
#[test]
fn error_generic_arg_keeps_its_identity() {
    let (failed, out) = compile_error_output("generic_arg_identity.rk");
    assert!(failed, "a wrong key or value type must not compile: {}", out);
    // The nominal case gets T9's message, the struct case the ordinary mismatch.
    assert!(
        out.contains("expected `TaskId`"),
        "should name the nominal key type: {}", out,
    );
    assert!(
        out.contains("expected `Key`"),
        "should name the struct key and value type: {}", out,
    );
}

// #304: newline continuation is decided by the first token of the next line, and
// `+` `-` `*` `<` `>` are excluded because each has a second meaning there. `+` has
// no prefix reading at all, so a line starting with one isn't a continuation *or* a
// statement — the parse error is the good outcome, and it's the one excluded
// operator that gets to say so.
#[test]
fn error_newline_continuation_excludes_plus() {
    let (failed, out) = compile_error_output("newline_continuation.rk");
    assert!(failed, "a line starting with `+` must not compile: {}", out);
    assert!(
        out.contains("found '+'"),
        "the error should point at the `+`: {}", out,
    );
}

// #809 (found via #425): three bindings carried a fresh unconstrained type
// variable rather than the type they hold, so a wrong annotation on any of them
// unified happily and type-checked. The programs still ran correctly, which is
// why nothing noticed — what gave it away was MIR having no receiver type to
// dispatch a method call on.
#[test]
fn error_untyped_bindings() {
    let (failed, out) = compile_error_output("untyped_bindings.rk");
    assert!(failed, "a wrong annotation on these bindings must not compile: {}", out);
    for (binding, ty) in [
        ("`kind`", "`Inner`"),
        ("`code`", "`i64`"),
        ("`t`", "`string`"),
        ("`name`", "`string`"),
    ] {
        let _ = binding;
        assert!(
            out.contains(&format!("found {}", ty)),
            "should name what {} actually holds ({}): {}", binding, ty, out,
        );
    }
}

// #800: a token carries an `i128`, so the question moved from "does this parse"
// to "does the slot hold it". Each band has to name its own range — landing all
// three on one generic "invalid literal" is what sent people hunting for a typo
// that wasn't there.
#[test]
fn error_int_literal_out_of_range() {
    let (failed, out) = compile_error_output("int_literal_range.rk");
    assert!(failed, "a literal past its slot must not compile: {}", out);
    for ty in ["`i64`", "`i128`", "`u128`"] {
        assert!(
            out.contains(&format!("out of range for {}", ty)),
            "should name {} as the range that was missed: {}", ty, out,
        );
    }
    // The `u128` case is negative, so the message has to keep the sign rather
    // than print the magnitude it would wrap to.
    assert!(
        out.contains("`-170141183460469231731687303715884105728` doesn't fit in `u128`"),
        "a negative literal keeps its sign in the message: {}", out,
    );
}

// The two ends nothing can hold: digits past `u128::MAX` stop in the lexer, and
// a negative below `i128::MIN` stops in the parser's sign fold.
#[test]
fn error_int_literal_unwritable() {
    let (failed, out) = compile_error_output("int_literal_unwritable.rk");
    assert!(failed, "an unwritable literal must not compile: {}", out);
    assert!(
        out.contains("too large for any integer type"),
        "past u128::MAX names no type at all: {}", out,
    );
    assert!(
        out.contains("too small for `i128`"),
        "below i128::MIN names the widest signed type: {}", out,
    );
    // "unexpected character" is the wrong frame for digits that read fine.
    assert!(
        !out.contains("unexpected character"),
        "the digits aren't the problem: {}", out,
    );
}

// The other half of ORD4: comparison across signedness stays legal and answers
// by value. Enforcing the arithmetic half must not touch it.
#[test]
fn mixed_signedness_comparison_still_compiles() {
    let (stdout, stderr, code) = run_capture("--interp", "mixed_signedness_compare.rk");
    assert_eq!(code, 0, "comparison across signedness is legal: {stdout}{stderr}");
    assert_eq!(stdout, "true true false\n", "{stdout}");
}

// #788: `as v` and a `for` element name a value a test or a pattern produced,
// not a slot. Only the optional bind was checked; the other two forms compiled
// and the backends then disagreed about what the write meant —
// `for c in xs { c.n += 1 }` gave 2 on interp and 1 natively, and a match arm
// wrote straight through a `let` scrutinee on interp (3) while native dropped
// it (2). All three are rejected now.
#[test]
fn error_mutate_through_a_binding() {
    let (failed, out) = compile_error_output("mutate_through_binding.rk");
    assert!(failed, "a write through a bind must not compile: {}", out);
    for name in ["`t`", "`t2`", "`c`", "`r`", "`item`"] {
        assert!(
            out.contains(&format!("cannot mutate {} — it's a binding", name)),
            "should reject the write to {}: {}", name, out,
        );
    }
    // The old message suggested a fix that isn't writable at any of these
    // sites: there is no `let t`, and `if opt? as mut t` doesn't parse.
    assert!(
        !out.contains("with `mut "),
        "must not suggest `mut`, which none of these forms accept: {}", out,
    );
    // A `for` element gets the remedy it actually has.
    assert!(
        out.contains("for mutate c in"),
        "a read-only element should point at `for mutate`: {}", out,
    );
}

// The read side of the same rule, and the two write-back forms that stay legal:
// `for mutate`, and a `mutate self` method on the original. Both backends.
#[test]
fn binding_read_and_write_back_forms_agree() {
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "binding_read_write_forms.rk");
        assert_eq!(code, 0, "{mode}: {stdout}{stderr}");
        assert_eq!(
            stdout,
            "read 5 call 10\nwritten back 7\nfor mutate 2\nread-only walk 4\n\
             arm 7\nshadowed 3\noriginal 11\n",
            "{mode}: {stdout}",
        );
    }
}

// #772: `print(x)` renders x, so it takes the same Displayable check `{x}` does.
// It was a builtin whose arguments nothing looked at, so it accepted anything —
// and the two backends then rendered whatever they liked.
#[test]
fn error_print_of_a_non_displayable_type() {
    let (failed, out) = compile_error_output("not_displayable.rk");
    assert!(failed, "print of a non-Displayable type must not compile: {}", out);
    // Two spellings, same rule: `{p}` and `print(p)`.
    assert!(
        out.matches("`Point` does not implement `Displayable`").count() >= 2,
        "both the placeholder and the call should be caught: {}", out,
    );
    assert!(
        out.matches("`i64?` does not implement `Displayable`").count() >= 2,
        "an optional is rejected at a call as well as in a placeholder: {}", out,
    );
    // The message names which spelling reached the renderer.
    assert!(
        out.contains("`print` renders this value"),
        "the call form should say `print`, not `{{}}`: {}", out,
    );
}

// The other half of #772, and the more surprising one: `print(p)` on a type that
// *had* opted into Displayable didn't call its `to_string` either. Native printed
// the address of the aggregate's storage and a char's code point; the interpreter
// printed a debug form that ignored the impl. `{p}` was right on both, so
// desugaring `print(x)` to `x.to_string()` is what makes the two spellings agree.
#[test]
fn print_renders_through_displayable_on_both_backends() {
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "print_accepts_displayable.rk");
        assert_eq!(code, 0, "{mode}: {stdout}{stderr}");
        assert_eq!(
            stdout,
            "1 2.5 true c\n42\n(1, 2)\nparse failed: loose wire\npayload 7\n3\n\
             multi  1   true \n",
            "{mode}: {stdout}",
        );
        // The two that were wrong natively: an aggregate printed its address and
        // a char printed its code point.
        assert!(!stdout.contains("140"), "{mode}: an address leaked out: {stdout}");
        assert!(!stdout.contains("99"), "{mode}: a char printed as a number: {stdout}");
    }
}

// #780: `json` and `net` worked with no import and the other modules didn't.
// Not a prelude decision — `stdlib/http.rk` imports them, and stdlib decls share
// one scope with user code, so that import satisfied every program's.
#[test]
fn error_module_used_without_its_import() {
    let (failed, out) = compile_error_output("module_needs_import.rk");
    assert!(failed, "a module needs its own import: {}", out);
    for m in ["`json`", "`net`", "`fs`"] {
        assert!(
            out.contains(&format!("{} is not in scope", m)),
            "{} should need an import like every other module: {}", m, out,
        );
    }
}

// The other half: the two leaked names were also *reserved*, so `let net = 1`
// was rejected as shadowing a built-in while `let fs = 1` was fine.
#[test]
fn module_names_can_be_bound_as_locals() {
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "module_names_are_bindable.rk");
        assert_eq!(code, 0, "{mode}: {stdout}{stderr}");
        assert_eq!(stdout, "1 2 3 4 5 6 7 8 9 10\n", "{mode}: {stdout}");
    }
}

// #2483: the fix on a refused `discard` names the calls that consume that
// type, the list the leak errors use. It used to say `.close()` for every
// resource, so following it on a type without one was a "no method" error.
#[test]
fn discard_fix_names_the_types_consuming_calls() {
    let (failed, out) = compile_error_output("resource_discard_fix.rk");
    assert!(failed, "discard on a resource is refused: {}", out);
    assert!(out.contains("fix: replace `discard c` with `c.close()` or `c.finish()`"), "{}", out);
    assert!(out.contains("fix: replace `discard l` with `l.release()`"), "{}", out);
    assert!(!out.contains("l.close()") && !out.contains("b.close()"), "no made-up `close`: {}", out);
    assert!(out.contains("fix: `Boxed` has no consuming method"), "{}", out);
}

// #530 / PM4: an argument going into a `mutate` parameter is written
// `mutate arg`. The asymmetry is the point — a misread *move* is caught by the
// use-after-move check, a misread mutation isn't, so the uncatchable one gets
// written down.
#[test]
fn error_missing_call_site_mutate_marker() {
    let (failed, out) = compile_error_output("mutate_marker_required.rk");
    assert!(failed, "a `mutate` argument needs its marker: {}", out);
    assert!(
        out.contains("`apply_damage` mutates `player` — mark it at the call site"),
        "should name callee and argument: {}", out,
    );
    assert!(out.contains("fix: apply_damage(mutate player, 10)"), "the fix is the call: {}", out);
    // PM5: the marker follows the signature, not the argument's size.
    assert!(
        out.contains("`bump_scalar` mutates `count`"),
        "a Copy argument is no exception: {}", out,
    );
    // A field path is a legal `mutate` argument, and the message quotes it whole.
    assert!(
        out.contains("`bump_scalar` mutates `c.n`"),
        "a field path should be named as written: {}", out,
    );
    // The receiver is exempt — `c.bump()` must not be flagged.
    assert!(
        !out.contains("mutates `c` —"),
        "a method receiver takes no marker: {}", out,
    );
}

// #1514 / PM4: a call through a `func(mutate T)` value is marked like any
// other. A `SequenceMut` yield takes its type from the return slot, so a bare
// `yield(c)` is reported at the argument with the call as the fix, not as a
// function-type mismatch at the closure header.
#[test]
fn error_missing_mutate_marker_through_function_value() {
    let (failed, out) = compile_error_output("mutate_marker_function_value.rk");
    assert!(failed, "a `mutate` argument through a function value needs its marker: {}", out);
    assert!(out.contains("`yield` mutates `c` — mark it at the call site"), "the yield call: {}", out);
    assert!(out.contains("fix: yield(mutate c)"), "the yield fix is the call: {}", out);
    assert!(out.contains("`f` mutates `c` — mark it at the call site"), "the plain value call: {}", out);
    assert!(out.contains("fix: f(mutate c)"), "the plain value fix is the call: {}", out);
    assert!(!out.contains("E0912"), "no function-type mismatch at the closure: {}", out);
}

// ER47 (#598): bare `try` sends the operand's other branch out unchanged, so
// that branch has to fit the return. The two ways to get it wrong have different
// fixes — an absence isn't an error, and an error isn't an absence.
#[test]
fn error_try_shape_rule() {
    let (failed, out) = compile_error_output("try_shape_rule.rk");
    assert!(failed, "a mismatched `try` shape must not compile: {}", out);
    assert!(
        out.contains("would propagate `none`, and this function has no absent branch"),
        "an optional operand in a `T or E` function: {}", out,
    );
    assert!(
        out.contains("would propagate an error, and this function only returns absence"),
        "a result operand in a `T?` function: {}", out,
    );
    // Each names the fix that belongs to its direction.
    assert!(out.contains("x ?? return"), "the absence side's fix: {}", out);
    assert!(out.contains("catch _ => return none"), "the error side's fix: {}", out);
}

// mem.linear/L7: `ensure` bodies run LIFO, so a resource derived from another
// needs its cleanup registered *second* — source order reads backwards from run
// order. That used to be a warning (W10) about the inverted order; L7 makes the
// inverted order unwritable, because deriving from a resource is a statement in
// that resource's commit window. The rejection is covered by
// tests/compile_errors/linearity_commit_window.rk; this is the behaviour the
// forced order produces.
#[test]
fn forced_ensure_order_tears_down_lifo() {
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "ensure_order_lifo.rk");
        assert_eq!(code, 0, "{mode}: {stdout}{stderr}");
        // derived(): the body goes first, while the world it needs is alive.
        let derived = stdout.split("independent body").next().unwrap_or_default();
        let body = derived.find("body gone");
        let world = derived.find("world gone");
        assert!(
            body < world,
            "{mode}: the derived resource must be torn down first: {stdout}",
        );
        // And its cleanup saw a live world, not a destroyed one.
        assert!(
            derived.contains("body gone, world 1"),
            "{mode}: the dependency must still be alive in the dependent's cleanup: {stdout}",
        );
    }
}

// EX4 (#325): an uncaught panic exits 101, an error returned from main exits 1.
// The interpreter only counted an explicit `panic()` as a panic, so an
// overflow, a divide by zero, a shift past the width and a forced `x!` on
// `none` exited 1 there while native exited 101 for all of them. Anything
// branching on the exit code got a different answer per backend.
#[test]
fn every_panic_kind_exits_101_on_both_backends() {
    let rask = rask_binary();
    let fixture = fixture("panic_exit_codes.rk");
    for case in ["overflow", "divzero", "shift", "unwrap", "explicit"] {
        for mode in ["--interp", "--native"] {
            let out = Command::new(&rask)
                .args(["run", mode])
                .arg(&fixture)
                .arg(case)
                .env("RASK_RUNTIME_DIR", runtime_dir())
                .output()
                .expect("failed to run rask");
            assert_eq!(
                out.status.code(),
                Some(101),
                "{mode} {case}: a panic exits 101 (EX4)\n{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
        }
    }
}

// std.cli reading the real argv. `--help` and `--version` print and exit 0,
// and a rejected argument comes back out of main as exit 1 — none of which a
// test block can do, so the suite tests stop at `parse_from`.
#[test]
fn cli_parse_reads_argv_on_both_backends() {
    let rask = rask_binary();
    let fixture = fixture("cli_parse.rk");
    let help = "demo 2.1\nShows what it was given\n\nUsage: demo [options] <file>\n\n\
                Arguments:\n  <file>              Input\n\n\
                Options:\n  -v, --verbose       Talk more\n  -n, --name <value>  Who to greet\n  \
                -h, --help          Show this help\n      --version       Show version\n";
    let cases: [(&[&str], i32, String, &str); 7] = [
        (&["-v", "in.txt", "--name=ann"], 0, "verbose=true name=ann file=in.txt rest=1\n".to_string(), ""),
        // The schema says `--name` takes a value, so `bob` isn't the file.
        (&["--name", "bob", "a.txt"], 0, "verbose=false name=bob file=a.txt rest=1\n".to_string(), ""),
        (&["-vn", "cy", "a", "b"], 0, "verbose=true name=cy file=a rest=2\n".to_string(), ""),
        (&["--help"], 0, help.to_string(), ""),
        (&["--version"], 0, "demo 2.1\n".to_string(), ""),
        (&["--bogus", "x"], 1, String::new(), "unknown flag: --bogus"),
        (&[], 1, String::new(), "missing required argument: <file>"),
    ];
    for (argv, want_code, want_out, want_err) in &cases {
        for mode in ["--interp", "--native"] {
            let out = Command::new(&rask)
                .args(["run", mode])
                .arg(&fixture)
                .arg("--")
                .args(*argv)
                .env("RASK_RUNTIME_DIR", runtime_dir())
                .output()
                .expect("failed to run rask");
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(*want_code), "{mode} {argv:?}\n{stdout}{stderr}");
            assert_eq!(stdout, *want_out, "{mode} {argv:?}\n{stderr}");
            assert!(stderr.contains(want_err), "{mode} {argv:?}: {stderr}");
        }
    }
}

// The other half of EX4, and the reason the two codes exist: an error returned
// from main is the program saying no, not the program hitting a bug.
#[test]
fn a_returned_error_still_exits_1_on_both_backends() {
    for mode in ["--interp", "--native"] {
        let (_stdout, _stderr, code) = run_capture(mode, "main_returns_error.rk");
        assert_eq!(code, 1, "{mode}: a returned error is exit 1, not 101");
    }
}

// #345: `func main() -> void or E` that ends up on the error branch exits 1,
// not 0. Both backends: the interpreter treated the error as an ordinary
// return value, and native's main always returned void.
#[test]
fn main_error_return_exits_1() {
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "main_returns_error.rk");
        assert_eq!(code, 1, "{mode}: expected exit 1, got {code}\n{stdout}{stderr}");
        assert!(stdout.contains("starting"), "{mode}: should run up to the error: {stdout}");
        assert!(
            !stdout.contains("unreachable"),
            "{mode}: must stop at the propagated error: {stdout}",
        );
        assert!(
            stderr.contains("the thing failed"),
            "{mode}: should report the error's message: {stderr}",
        );
    }
}

// #2081: an error leaving main past a `using` block or an `ensure` runs the
// cleanup first, then exits 1 with the message. Native jumped into the shared
// cleanup without the value and returned 0.
#[test]
fn main_error_through_cleanup_exits_1() {
    for (fixture, says) in [
        ("main_error_through_using.rk", "boom"),
        ("main_error_through_ensure.rk", "the thing failed"),
    ] {
        for mode in ["--interp", "--native"] {
            let (stdout, stderr, code) = run_capture(mode, fixture);
            assert_eq!(code, 1, "{mode} {fixture}: expected exit 1, got {code}\n{stdout}{stderr}");
            assert!(!stdout.contains("unreachable"), "{mode} {fixture}: {stdout}");
            assert!(stderr.contains(says), "{mode} {fixture}: should report `{says}`: {stderr}");
        }
    }
    for mode in ["--interp", "--native"] {
        let (stdout, _, _) = run_capture(mode, "main_error_through_ensure.rk");
        let order: Vec<&str> = stdout.lines().filter(|l| *l == "cleaned up" || *l == "message asked").collect();
        assert_eq!(order, ["cleaned up", "message asked"], "{mode}: the ensure runs before the message is asked for: {stdout}");
    }
}

/// An error out of main whose type is a union reports the message of the
/// member it holds. Natively the union had no type name to look `message()`
/// up by, so the run said only "main returned an error".
#[test]
fn main_union_error_reports_its_members_message() {
    for (fixture, says) in [("main_error_union_first.rk", "afail 1"), ("main_error_union_second.rk", "bfail two")] {
        for mode in ["--interp", "--native"] {
            let (stdout, stderr, code) = run_capture(mode, fixture);
            assert_eq!(code, 1, "{mode} {fixture}: expected exit 1, got {code}\n{stdout}{stderr}");
            assert!(stderr.contains(says), "{mode} {fixture}: should report `{says}`: {stderr}");
        }
    }
}

/// A generic error type's `message()` is found natively, and an `ensure`
/// still runs before it. Native looked the message up by the type's name,
/// which a generic instance doesn't have.
#[test]
fn main_generic_error_reports_its_message() {
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "main_error_generic.rk");
        assert_eq!(code, 1, "{mode}: expected exit 1, got {code}\n{stdout}{stderr}");
        assert!(stdout.contains("cleaned up"), "{mode}: the ensure runs: {stdout}");
        assert!(stderr.contains("gen 7"), "{mode}: should report `gen 7`: {stderr}");
    }
}

/// `try` on a stdlib call whose error is one member of a union error keeps
/// which member it is. Natively the value came out as the union's first
/// member.
#[test]
fn stdlib_error_into_union_keeps_its_member() {
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "main_error_union_from_stdlib.rk");
        assert_eq!(code, 1, "{mode}: expected exit 1, got {code}\n{stdout}{stderr}");
        assert!(stdout.contains("is IoError"), "{mode}: the error is the IoError member: {stdout}");
        assert!(!stdout.contains("is Sfail"), "{mode}: {stdout}");
        assert!(!stderr.contains("sfail"), "{mode}: reported the wrong member's message: {stderr}");
    }
}

#[test]
fn try_generic_error_into_union_finds_its_member() {
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "try_generic_error_into_union.rk");
        assert_eq!(code, 0, "{mode}: expected exit 0, got {code}\n{stdout}{stderr}");
        assert!(stdout.contains("is Gen"), "{mode}: the error is the Gen<i64> member: {stdout}");
        assert!(!stdout.contains("is Afail"), "{mode}: {stdout}");
        assert!(stdout.contains("uni: gen 5"), "{mode}: {stdout}");
    }
}

/// An `any Error` out of main reports the boxed value's message, asked through
/// its vtable once the `ensure` has run (#2097).
#[test]
fn main_any_error_reports_its_message() {
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "main_error_any.rk");
        assert_eq!(code, 1, "{mode}: expected exit 1, got {code}\n{stdout}{stderr}");
        assert!(stderr.contains("main returned an error: bfail two"), "{mode}: {stderr}");
        let order: Vec<&str> = stdout.lines().filter(|l| *l == "cleaned up" || *l == "message asked").collect();
        assert_eq!(order, ["cleaned up", "message asked"], "{mode}: {stdout}");
    }
}

#[test]
fn main_error_whose_message_panics_exits_101() {
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "main_error_message_panics.rk");
        assert_eq!(code, 101, "{mode}: a panic in message() is a panic\n{stdout}{stderr}");
        assert!(stderr.contains("message blew up"), "{mode}: {stderr}");
    }
}

#[test]
fn main_ok_return_exits_0() {
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "main_returns_ok.rk");
        assert_eq!(code, 0, "{mode}: expected exit 0, got {code}\n{stdout}{stderr}");
        assert!(stdout.contains("v=7"), "{mode}: {stdout}");
    }
}

#[test]
fn error_stdlib_renames() {
    // task-2b (#302): the old stdlib names are HARD errors, not aliases. Each
    // old name must be rejected, not silently resolved: a method as an unknown
    // method (E0313), a module function as one the module doesn't have (E0411).
    // Witnesses recv/try_recv, as_secs*, getpid, os.vars,
    // fs.read_file/write_file/append_file, and the removed File.lines().
    let (failed, out) = compile_error_output("stdlib_renames.rk");
    assert!(failed, "old stdlib names must be rejected: {}", out);
    for old in ["recv", "try_recv", "as_secs", "lines"] {
        assert!(
            out.contains(&format!("no method `{}`", old)),
            "old name `{}` should be rejected as unknown method: {}", old, out,
        );
    }
    for (module, old) in [("os", "getpid"), ("os", "vars"), ("fs", "read_file")] {
        assert!(
            out.contains(&format!("`{}` has no function `{}`", module, old)),
            "old name `{}.{}` should be rejected as not in the module: {}", module, old, out,
        );
    }
    assert!(out.contains("fix: os.pid(…)"), "the renamed one is named: {}", out);
}

// `json.parse` is declared without `public` — it's the body behind
// `json.decode<JsonValue>` — and programs could call it anyway (#1410). A
// selective import of it is refused the same way.
#[test]
fn error_private_stdlib_function() {
    let (failed, out) = compile_error_output("private_stdlib_function.rk");
    assert!(failed, "{}", out);
    assert_eq!(out.matches("error[E0412]").count(), 2, "two private calls, the public one fine: {}", out);
    assert!(out.contains("`json.parse` is not public"), "{}", out);
    assert!(out.contains("use what `json` makes public: encode, decode"), "{}", out);
    assert!(!out.contains("to_value"), "an unimplemented function is no suggestion: {}", out);

    let import = check_output("import json.parse\nfunc main() {}\n");
    assert!(import.contains("`json` has no `parse` to import"), "{}", import);
}

// `async` has no namespace struct, so `async.join_all(5)` was a method lookup
// on the module's placeholder type, dropped unreported: the only error was
// "couldn't work out the type of `y`", and with the result used, a crash in
// MIR lowering (#1404). `time.nosuch` was caught, by a different path.
#[test]
fn error_unknown_module_function() {
    let (failed, out) = compile_error_output("unknown_module_function.rk");
    assert!(failed, "{}", out);
    assert!(out.contains("`async` has no function `join_all`"), "{}", out);
    assert!(out.contains("`time` has no function `nosuch`"), "{}", out);
    assert!(out.contains("call it on a `Handles`: `handles.join_all()`"), "{}", out);
    assert!(!out.contains("couldn't work out the type"), "the call is the error, not its result: {}", out);
}

/// Run a .rk file given by repo-relative path via `rask run --interp`.
///
/// For the comparison programs in `specs/analysis/prototype/`: the documented
/// programs are the tested ones, so the write-up can't drift from what runs.
fn run_interp_repo_path(rel: &str) -> (String, i32) {
    let rask = rask_binary();
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .join(rel);
    let out = Command::new(&rask)
        .args(["run", "--interp"])
        .arg(&path)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask run --interp");
    (
        String::from_utf8_lossy(&out.stdout).to_string(),
        out.status.code().unwrap_or(-1),
    )
}

// analysis.fourth-option: the cascade hole, closed by the `deleting` parameter
// mode. A function that takes the rack mutably and picks its own nodes to delete
// has to say so, and the call then revokes every link local into that rack.
//
// Asserts the rejection, and that the call site needed no new marker — the mark is
// on the declaration, because this very error backstops the misread while a misread
// mutation has nothing to catch it (the rule E0373 already applies).
// analysis.fourth-option: which deletes need `deleting` and which don't. The line
// is whether the caller can see it: a link consumed at the call site is visible, a
// node the callee picked is not.
#[test]
fn error_rack_delete_undeclared() {
    let (failed, out) = compile_error_output("rack_delete_undeclared.rk");
    assert!(failed, "an undeclared unnamed delete must be rejected: {}", out);
    // Four ways to pick your own victim: walk the rack, clear it, hand a link
    // you derived to something that consumes it, or hand the rack itself to a
    // `deleting` parameter (#1664) — plus the two-rack blame case below.
    assert_eq!(
        out.matches("error[E0329]").count(),
        9,
        "each unnamed delete is reported once: {}",
        out
    );
    // With two racks of the same node type, blame follows the rack the consuming
    // call receives — not a guess about where the link came from. So `left` is
    // named and `right`, which nothing deletes from, is left out of it.
    assert!(
        out.contains("declare `deleting left`") && !out.contains("declare `deleting right`"),
        "blame must land on the rack the call hands over, and only that one: {}",
        out
    );
    assert!(
        out.contains("declare `deleting g`"),
        "the fix names the parameter: {}",
        out
    );
    // A rack inside a `Vec` or a generic struct is still a rack the callee
    // can delete from.
    assert!(
        out.contains("declare `deleting h`"),
        "a rack in a Vec or a Wrap<T> field is handed over too: {}",
        out
    );
    // And the one that deletes only what it was handed needs nothing — a `take`
    // parameter is already visible at the call site.
    assert!(
        !out.contains("drop_one(mutate g, a)"),
        "deleting a `take` parameter must not need the annotation: {}",
        out
    );
}

#[test]
fn rack_second_delete_suggests_delete_all() {
    let (failed, out) = compile_error_output("rack_second_delete.rk");
    assert!(failed, "a second delete of a revoked link must be refused: {out}");
    assert!(
        out.contains("`a` may name the same node as `b`") && out.contains("`delete_all([a, b])`"),
        "the error names the first delete's link and offers `delete_all`: {out}"
    );
    // Only a second `delete` after a sure first `delete` gets it: not a
    // plain read, a `take`, or a first delete on one path.
    assert_eq!(out.matches("delete_all([a, b])").count(), 1, "{out}");
    assert!(out.contains("`delete_all([a2, b])`"), "names the variable the delete was given: {out}");
    assert_eq!(out.matches("delete both with one call").count(), 2, "{out}");
}

#[test]
fn generic_delete_all_of_resources_is_one_error() {
    let (failed, out) = compile_error_output("generic_delete_all_resource.rk");
    assert!(failed, "{out}");
    assert_eq!(out.matches("E0849").count(), 1, "the stdlib's inner `delete` is the same mistake: {out}");
    assert!(!out.contains("stdlib/memory.rk"), "{out}");
}

#[test]
fn rack_link_cascade_delete_is_rejected() {
    let rask = rask_binary();
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .join("specs/analysis/prototype/cascade_hole_links.rk");
    let out = Command::new(&rask)
        .args(["check"])
        .arg(&path)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask check");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success(),
        "reading a link after a `deleting` call must be rejected: {}",
        text
    );
    assert!(
        text.contains("E0328") && text.contains("`kid` may name a deleted node"),
        "the caller's *other* link is what dies, not just the one passed in: {}",
        text
    );
    // The call picked its own victims, so `kid` may be alive: the error says
    // the call can delete anything, not that it deleted `kid`'s node.
    assert!(
        text.contains("this can delete the node `kid` names") && !text.contains("the node `kid` names was deleted"),
        "a revoked link must not be reported as a named delete: {}",
        text
    );
    // PM5: the marker follows the signature, so a `deleting` parameter takes
    // `deleting` at the call site. Two different contracts, two different words.
    assert!(
        text.contains("cascade(deleting scene, parent)"),
        "the call site names the mode the signature declares: {}",
        text
    );
    assert!(
        !text.contains("E0329"),
        "the declaration is correct, so no undeclared-delete error: {}",
        text
    );
}

// The litmus programs from the write-up, run so the prose can't drift from what
// they do. The handle versions they were once compared against went with
// `Pool` (rask-lang/rask#908), so what is asserted now is that each link
// version runs and reaches the state the write-up describes.
#[test]
fn rack_link_litmus_programs_run() {
    for name in ["l1_list_links.rk", "l3_scene_links.rk"] {
        let (out, code) = run_interp_repo_path(&format!("specs/analysis/prototype/{name}"));
        assert_eq!(code, 0, "{name} should run: {out}");
        assert!(!out.trim().is_empty(), "{name} printed nothing");
    }

    // L2 is the flagship: by round 2 the dead target's edges are cleared, with
    // nothing in the program asking whether the node is still there.
    let (out, code) = run_interp_repo_path("specs/analysis/prototype/l2_targeting_links.rk");
    assert_eq!(code, 0, "l2_targeting_links.rk should run: {out}");
    assert!(out.contains("-- round 2"), "should reach round 2: {out}");
    assert!(
        out.contains("a: health=100 target=none"),
        "a's edge to the dead target should be cleared by round 2: {out}"
    );
}

// ─── Rack<T> + Link<T> (analysis.fourth-option prototype) ───
//
// The *semantics* live in tests/suite/p11_rack_link.rk and
// p12_rack_link_churn.rk as self-asserting `test` blocks, so the differential
// harness runs them on both backends and reports the day native support lands.
// What's left here is what a single self-asserting program can't express:
// stderr instrumentation, and comparing two programs against each other.

// The delete cost the analysis flags as the model's one regression: linear in
// in-degree, and independent of rack size. `RASK_RACK_STATS=1` reports the
// fixup work on stderr.
// Both backends are checked: the numbers are what says the native fixup follows
// incoming edges rather than scanning, and a native regression to a scan would
// otherwise only show up as "it got slower".
#[test]
fn rack_link_delete_cost_follows_in_degree() {
    let rask = rask_binary();
    let run_on = |name: &str, interp: bool| -> String {
        let mut cmd = Command::new(&rask);
        cmd.arg("run");
        if interp {
            cmd.arg("--interp");
        }
        let out = cmd
            .arg(fixture(name))
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .env("RASK_RACK_STATS", "1")
            .output()
            .expect("failed to run rask");
        assert!(out.status.success(), "{} should run ({})", name,
                if interp { "interp" } else { "native" });
        String::from_utf8_lossy(&out.stderr).to_string()
    };
    let run = |name: &str| -> String {
        let interp = run_on(name, true);
        let native = run_on(name, false);
        let line = |s: &str| s.lines()
            .find(|l| l.starts_with("rack stats:"))
            .unwrap_or("<no stats>")
            .to_string();
        assert_eq!(
            line(&interp), line(&native),
            "{name}: the two backends must do the same fixup work"
        );
        interp
    };

    // 200 nodes all pointing at one hub: 200 edges to fix.
    let fanin = run("rack_link_fanin.rk");
    assert!(
        fanin.contains("deletes=1 edges_fixed=200 holders_visited=200"),
        "fan-in delete should walk its 200 incoming edges: {}",
        fanin
    );

    // In-degree 1 in a 500-node rack: one holder, not 499. This is the
    // assertion that a scan would fail.
    let sparse = run("rack_link_sparse_delete.rk");
    assert!(
        sparse.contains("deletes=1 edges_fixed=1 holders_visited=1"),
        "a low-degree delete must not scale with rack size: {}",
        sparse
    );

    // A field rewritten 50 times leaves one backlink, not 50 stale ones, and
    // deleting a target it was re-pointed away from visits nobody.
    let unlink = run("rack_link_unlink_on_overwrite.rk");
    assert!(
        unlink.contains("deletes=2 edges_fixed=1 holders_visited=1"),
        "overwriting an edge should unlink the old backlink: {}",
        unlink
    );
}

// Using a link after its node is deleted is a compile error. The move checker is
// the mechanism, but the report has to say what actually happened: `delete` freed
// the node, so this is a use after free, proven rather than checked. Reporting it
// as a move would be wrong — nothing moved — and the generic move advice
// ("add `.clone()`") would hand back a second dead pointer.
// mem.linear/L1 has to hold in a `test` body too. Test and benchmark bodies were
// walked without the scope-exit check, so a resource left open inside one compiled
// clean while the identical code in a function was rejected — and a test body is
// exactly where you exercise a resource.
// mem.linear/L1 is owed per resource *field*, not per binding. A struct holding
// two resources owes both; closing one used to discharge the holder outright, so
// the other was dropped in silence. The path in the message is the point — naming
// the root can't tell you which one you missed.
// Where a field path exists the obligation is per field; where one doesn't, the
// whole binding is owed. That fallback is sound but it names the root, which reads
// like a compiler bug unless the message says which shape stopped the walk.
// A read-only link is a parameter mode, not a type. `n: Link<T>` is a view;
// `mutate n: Link<T>` writes. That's what a `LinkView<T>` type was reaching for,
// and the mode delivers it without a second type, without `mut` in a type
// position, and without threading the rack — links are the thing you pass around.
#[test]
fn error_a_link_view_cannot_write() {
    let (failed, out) = compile_error_output("link_view_writes.rk");
    assert!(failed, "a view must not be able to write: {}", out);
    // Writing directly, and one edge along: the view has to survive following
    // an edge, or it guarantees nothing.
    assert_eq!(
        out.matches("error[E0378]").count(),
        2,
        "a view can't write its node or a node it reaches: {}",
        out
    );
    assert!(
        out.contains("is a view") && out.contains("was lent for reading"),
        "the message names the mode, not a missing rack: {}",
        out
    );
    // And the fix is the mode on the declaration, not a rack parameter.
    assert!(
        out.contains("mutate n: Link<…>") && !out.contains("add a `mutate rack"),
        "the fix is the parameter mode: {}",
        out
    );
}

#[test]
fn error_a_link_view_cannot_become_a_writer() {
    let (failed, out) = compile_error_output("link_view_cannot_write.rk");
    assert!(failed, "a view must not be passable as `mutate`: {}", out);
    // Laundering a view into a writer is rejected, directly and via an edge.
    assert!(
        out.contains("cannot mutate parameter `n`") && out.contains("cannot mutate `c`"),
        "a view must not be passable as `mutate`: {}",
        out
    );
}

// A link may not outlive the rack it points into. Nothing else caught this: no
// `delete` happened, so the use-after-delete rule never looked, and a link is
// Copy so it escapes the scope that produced it — opting out of the one
// mechanism (block-scoped borrowing) built to stop exactly this.
#[test]
fn error_link_outlives_its_rack() {
    let (failed, out) = compile_error_output("link_outlives_rack.rk");
    assert!(failed, "a link escaping its rack's scope must be rejected: {}", out);
    // Bare return, inside a struct, inside a tuple, and out through an
    // assignment to a longer-lived name.
    assert_eq!(
        out.matches("error[E0379]").count(),
        4,
        "every way out: bare, wrapped, tupled, assigned: {}",
        out
    );
    // The two legitimate shapes must not be caught: a link into the caller's
    // rack, and a link used in the scope that made it.
    assert!(
        !out.contains("from_a_parameter") && !out.contains("same_scope"),
        "a link into a parameter rack is an ordinary accessor: {}",
        out
    );
    assert!(
        out.contains("dies when this function returns")
            && out.contains("outlives `s`"),
        "the message says which name outlives which: {}",
        out
    );
}

// A link says which node; the rack says whether you may write it. Links were
// exempt from the rule `Handle` has always had — `scene.nodes[h].f = x` needs
// `mutate scene` — so a plain borrow of a rack could rewrite every node in it.
// The showcase program did exactly that, with a comment calling it the win over
// handles.
#[test]
fn error_node_write_needs_a_writable_rack() {
    let (failed, out) = compile_error_output("node_write_needs_rack.rk");
    assert!(failed, "writing a node through a readable rack must be rejected: {}", out);
    // Named rack, rack in a field, and no rack at all.
    assert_eq!(
        out.matches("error[E0378]").count(),
        15,
        "every way of writing a node without permission: {}",
        out
    );
    assert!(
        out.contains("`world` is only readable here") && out.contains("`scene` is only readable here"),
        "the rack is named, since that's what has to change: {}",
        out
    );
    // A link that arrived alone grants nothing — and it reports as a view, with
    // the parameter mode as the fix. Naming a rack there would be the wrong
    // advice: links are what you pass around, so the permission belongs on the
    // link's own declaration rather than on a rack threaded in beside it.
    assert!(
        out.contains("`e` is a view") && out.contains("was lent for reading"),
        "a link that arrived alone is a view: {}",
        out
    );
    // A copy's fix names the parameter it copied, the declaration to change.
    assert!(
        out.contains("`p` is a copy of `other`") && out.contains("mutate other: Link<…>"),
        "a copied view points back at its parameter: {}",
        out
    );
    assert!(
        out.contains("mutate e: Link<…>") || out.contains("mutate scene"),
        "the fix names what to change: {}",
        out
    );
}

#[test]
fn error_resource_in_optional_or_tuple_named_by_path() {
    let (failed, out) = compile_error_output("resource_in_optional_or_tuple.rk");
    assert!(failed, "a resource in an optional or a tuple must still be owed: {}", out);
    assert!(
        out.contains("resource `h.c` must be consumed"),
        "a resource behind an optional field is named by its path: {}",
        out
    );
    assert!(
        out.contains("resource `t.0` must be consumed") && !out.contains("resource `t` must"),
        "a resource in a tuple element is named by its element: {}",
        out
    );
}

#[test]
fn error_resource_field_partially_consumed() {
    let (failed, out) = compile_error_output("resource_field_partially_consumed.rk");
    assert!(failed, "a half-consumed holder must be rejected: {}", out);
    assert!(
        out.contains("resource `p.b` must be consumed"),
        "the unconsumed field is named by path, not by root: {}",
        out
    );
    assert!(
        out.contains("resource `n.inner.b` must be consumed"),
        "and the path reaches through nesting: {}",
        out
    );
    // The consumed halves must not be reported — over-reporting here would make
    // the correct two-resource program uncompilable, which is the bug this
    // replaced running in the other direction.
    assert!(
        !out.contains("`p.a`") && !out.contains("`n.inner.a`"),
        "a consumed field must not still be owed: {}",
        out
    );
    assert_eq!(
        out.matches("error[E0805]").count(),
        2,
        "exactly the two outstanding fields: {}",
        out
    );
}

// #804: mem.linear/L1 across a call boundary. A parameter without `take` is a
// borrow, so consuming it consumes one value twice — and for a `@resource` that
// ran the cleanup twice, caught only by the interpreter's runtime flag while
// native had none. `mutate` is the exception, and only half of one: consuming an
// exclusive borrow is fine if something is put back.
// mem.linear/L1 has to hold at every exit. The consumption check ran at the end of
// the body only, so an early `return` that skipped a `.close()` compiled clean —
// pre-existing, and the same mechanism as a `mutate` parameter left empty on one
// path.
#[test]
fn error_resource_leaked_on_early_return() {
    let (failed, out) = compile_error_output("resource_leaked_on_early_return.rk");
    assert!(failed, "an early return that skips the close must be rejected: {}", out);
    assert!(
        out.contains("E0805") && out.contains("must be consumed"),
        "the ordinary linearity error, reported at the return: {}",
        out
    );
    // One report, not one per exit.
    assert_eq!(
        out.matches("error[E0805]").count(),
        1,
        "a body with several exits reports each name once: {}",
        out
    );
}

#[test]
fn error_consumed_borrow_param() {
    let (failed, out) = compile_error_output("consumed_borrow_param.rk");
    assert!(failed, "consuming a borrowed parameter must be rejected: {}", out);
    // The resource case and the plain-value case are the same bug; a resource is
    // just where it hurts.
    assert!(
        out.contains("cannot give away `c`"),
        "the @resource double-close must be caught: {}",
        out
    );
    // Plain twice, a call-site `own` that doesn't buy the permission, and a
    // resource behind `mutate` — which stays banned even with a replacement put
    // back, because mem.parameters says only `take` may consume a resource.
    assert_eq!(
        out.matches("error[E0835]").count(),
        4,
        "every way of giving away a borrow: {}",
        out
    );
    // `mutate` on an ordinary move-only value consumes legally but owes a
    // replacement — a different error, and owed at every exit, not just the last.
    assert_eq!(
        out.matches("error[E0836]").count(),
        2,
        "one with no replacement at all, one where an early return skips it: {}",
        out
    );
    // Refilling a `mutate` slot is what the mode is for, so the replacement must
    // not itself read as a leak — the caller is about to get that value back.
    assert!(
        !out.contains("error[E0805]"),
        "a replacement assigned into a `mutate` parameter isn't this body's to consume: {}",
        out
    );
    assert!(
        out.contains("take b: ") && out.contains("take c: "),
        "the fix names the declaration to change: {}",
        out
    );
}

#[test]
fn error_resource_unconsumed_in_test_body() {
    let (failed, out) = compile_error_output("resource_unconsumed_in_test_body.rk");
    assert!(failed, "an unconsumed resource in a test body must be rejected: {}", out);
    assert!(
        out.contains("E0805") && out.contains("must be consumed"),
        "should be the ordinary linearity error, not something test-specific: {}",
        out
    );
}

// A `??` whose fallback settles only in the retry of deferred calls (#2817).
#[test]
fn run_coalesce_late_fallback() {
    let (out, code) = compile_and_run("coalesce_late_fallback.rk");
    assert_eq!(code, 0);
    assert_eq!(out.trim(), "2");
}

// A call that builds a new closure from a string, like `chars()`, gives
// each side of a task its own (#2813).
#[test]
fn run_task_beside_fresh_sequences() {
    let (out, code) = compile_and_run("task_fresh_sequences.rk");
    assert_eq!(code, 0);
    assert_eq!(out.trim(), "2 2");
}

#[test]
fn run_tasks_on_separate_counters() {
    let (out, code) = compile_and_run("task_separate_counters.rk");
    assert_eq!(code, 0);
    assert_eq!(out.trim(), "3 3");
}

// `return apply(f)` in a void function, `f` writing a capture: lowering
// returned the call's void local and Cranelift refused the function (#2924).
#[test]
fn run_return_of_void_call_with_writing_closure() {
    let (out, code) = compile_and_run("return_void_call_writing_closure.rk");
    assert_eq!(code, 0);
    assert_eq!(out.trim(), "3\n2");
}

// A closure that borrows a small `@copies` struct holds its address. Putting
// it in a tuple, array, vector or enum payload stored that address as the
// struct's bytes (#2840).
#[test]
fn run_borrowed_copies_struct_into_aggregate() {
    let (out, code) = compile_and_run("closure_borrowed_copies_into_aggregate.rk");
    assert_eq!(code, 0);
    assert_eq!(out.trim(), "240 241 242\n5");
}

// conc.sync/SH7. `Shared.local` is the opt-out — no lock at all — and this rule
// is what makes it safe to reach for: taking one to a second task doesn't
// compile. The default and both explicit locks pass, so the test also pins down
// that the error is about `Local` and not about `spawn`.
// A `@local` value moved to another task (mem.resources/RL1, E0993), and a
// `@local` family named on both sides of a joined task (RL3, E0961).
#[test]
fn error_a_local_value_cannot_be_sent() {
    let (failed, out) = compile_error_output("local_value_sent.rk");
    assert!(failed, "sending a `@local` value must be rejected: {}", out);
    assert_eq!(out.matches("error[E0993]").count(), 11, "one per carrying task: {}", out);
    assert_eq!(out.matches("error[E0961]").count(), 3, "the two split families, and a closure carrying one: {}", out);
    assert!(
        out.contains("a `Rack<Cursor>` holds a `Cursor`, which is declared `@local`"),
        "the message has to name the marked type and what holds it: {}",
        out
    );
    assert!(!out.contains("made_inside") && !out.contains("lent_whole"), "the legal shapes compile: {}", out);
}

#[test]
fn error_a_task_local_shared_cannot_be_sent() {
    let (failed, out) = compile_error_output("local_shared_sent.rk");
    assert!(failed, "sending a `Local` box must be rejected: {}", out);
    // The bare `Shared.local` capture, the one a struct field down (#1669)
    // and the one in a rack node (#2207); neither the default nor the `mutex`
    // box is reported.
    assert_eq!(
        out.matches("error[E0346]").count(),
        3,
        "exactly the three `Shared.local` captures, not the default or the `mutex` one: {}",
        out
    );
    assert!(
        out.contains("uses the `Local` strategy"),
        "the message has to name the strategy, since that's what the fix changes: {}",
        out
    );
    assert!(
        out.contains("Shared.new") && out.contains("Shared.mutex"),
        "and it has to name the ways out: {}",
        out
    );
}

// ctrl.comptime/CT68: a generic that recurses at a bigger type stops at the
// depth limit with the chain, instead of hanging the compiler (#1663). Both
// backends: the ownership check runs on the built copies, so the interpreter
// has no verdict for it either.
#[test]
fn polymorphic_recursion_stops_at_the_depth_limit() {
    for backend in ["--native", "--interp"] {
        let (_stdout, stderr, code) = run_capture(backend, "polymorphic_recursion.rk");
        assert_ne!(code, 0, "{backend}: there is no finite set of copies to build: {stderr}");
        assert!(stderr.contains("E0927"), "{backend}: {stderr}");
        assert!(stderr.contains("`nest<i64>` needs `nest<Vec<i64>>`"), "{backend}: the chain starts readable: {stderr}");
    }
}

// The same limit for a derived `eq`: `Grow<i64>` compares a
// `Vec<Grow<(i64, i64)>>`, whose `eq` needs a bigger `Grow` again. The type
// doubles each level, so building copies hung `rask check` before the
// size limit caught it (#2471 review).
// The same limit for json: encoding a `Gx<i64>` encodes a `Gx<Vec<i64>>`,
// and decoding a `Nest<i64>` decodes a `Nest<Vec<i64>>`, each a bigger type
// again. Building their encoders and decoders overflowed the compiler's
// stack (#3121).
#[test]
fn json_on_a_growing_type_stops_at_the_limit() {
    for (file, chain) in [
        ("json_type_grows.rk", "`Gx<i64>` needs `Vec<Gx<Vec<i64>>>`"),
        ("json_decode_type_grows.rk", "`Nest<i64>` needs `Vec<Nest<Vec<i64>>>`"),
    ] {
        for backend in ["--native", "--interp"] {
            let (_stdout, stderr, code) = run_capture(backend, file);
            assert_ne!(code, 0, "{file} {backend}: {stderr}");
            assert!(stderr.contains("E0927"), "{file} {backend}: {stderr}");
            assert!(stderr.contains(chain), "{file} {backend}: {stderr}");
        }
    }
}

#[test]
fn derived_eq_on_a_growing_type_stops_at_the_limit() {
    for backend in ["--native", "--interp"] {
        let (_stdout, stderr, code) = run_capture(backend, "derived_eq_type_grows.rk");
        assert_ne!(code, 0, "{backend}: {stderr}");
        assert!(stderr.contains("E0927"), "{backend}: {stderr}");
    }
}

#[test]
fn derived_clone_through_a_newtype_stops_at_the_limit() {
    for backend in ["--native", "--interp"] {
        let (_stdout, stderr, code) = run_capture(backend, "derived_clone_through_newtype_grows.rk");
        assert_ne!(code, 0, "{backend}: {stderr}");
        assert!(stderr.contains("E0927"), "{backend}: {stderr}");
    }
}

#[test]
fn error_rack_delete_while_held() {
    let (failed, out) = compile_error_output("rack_delete_while_held.rk");
    assert!(failed, "a delete of a held node, or through a closure, must be rejected: {}", out);
    // The held node deleted, cleared, and taken by a `deleting` call (#1666);
    // a link read after a closure deleted or cleared its node (#1665).
    // Deleting a different node, directly or in a closure, reports nothing.
    assert_eq!(out.matches("error[E0928]").count(), 3, "held node: {}", out);
    // A delete that can remove a held container entry, because the entry
    // links to the node (RK15): in a `with`, a `for mutate`, a `with` over a
    // node's vector, and a call given the entry beside a rack it can delete
    // from. The same call with the rack only read reports nothing.
    assert_eq!(out.matches("error[E1000]").count(), 4, "held entry: {}", out);
    assert_eq!(out.matches("error[E0328]").count(), 2, "through a closure: {}", out);
}

#[test]
fn error_held_source_resized() {
    let (failed, out) = compile_error_output("held_source_resized.rk");
    assert!(failed, "resizing what a with/for mutate holds must be rejected: {}", out);
    // Through a helper (two levels), a reassignment, a held field cleared or
    // reset through its owner's method: E0808. Through a helper and on a held
    // field during `for mutate`: E0814. The allowed shapes report nothing.
    assert_eq!(out.matches("error[E0808]").count(), 4, "with: {}", out);
    // ... plus one through an interface object, taken to resize.
    assert_eq!(out.matches("error[E0814]").count(), 3, "for mutate: {}", out);
    assert!(
        out.contains("`wipe_twice` can resize or reorder `v`") && out.contains("`reset` can resize or reorder `h.items`"),
        "the message names the callee that would resize it: {}",
        out
    );
}

#[test]
fn error_flow_through_shapes() {
    let (failed, out) = compile_error_output("flow_through_shapes.rk");
    assert!(failed, "restricted values reaching a destination must be rejected: {}", out);
    // A lookup stored in a field and returned in a tuple; a link returned
    // through an `if` (two arms, two links) and a `match` (two arms, one link).
    assert_eq!(out.matches("error[E0879]").count(), 2, "lookup escapes: {}", out);
    assert_eq!(out.matches("error[E0379]").count(), 3, "link escapes, one per link: {}", out);
    // A closure over a dying local: through an `if`, inside a tuple literal,
    // carried in a bound tuple then returned whole, destructured, or read
    // out of a struct field, and a closure over a closure that reads a dying
    // local (#2133). Kept local, it compiles.
    assert_eq!(out.matches("error[E0862]").count(), 6, "frame-bound closures: {}", out);
    assert!(
        out.contains("storing it in `h.items`") && out.contains("a tuple or array holding it"),
        "the lookup message names where it was going: {}",
        out
    );
}

#[test]
fn error_shared_cycle() {
    let (failed, out) = compile_error_output("shared_cycle.rk");
    assert!(failed, "a box that can hold its own holder must be rejected: {}", out);
    // Direct, two mutual, through a Vec, and by value: five fields close a
    // cycle. The box over a config and the box over a rack of linked nodes
    // are the shapes that must stay legal.
    assert_eq!(
        out.matches("error[E0925]").count(),
        5,
        "one error per field that closes a box cycle, none for the rack or the config: {}",
        out
    );
    assert!(
        out.contains("Inner.back") && out.contains("Outer"),
        "the by-value case names the holder the payload reaches: {}",
        out
    );
    assert!(
        out.contains("Shared<Rack<"),
        "the fix has to point at the rack: {}",
        out
    );
}

#[test]
fn error_rack_link_use_after_delete() {
    let (failed, out) = compile_error_output("rack_link_use_after_delete.rk");
    assert!(failed, "using a link after its delete must be rejected: {}", out);
    assert!(
        out.contains("E0328") && out.contains("use after free"),
        "should be reported as a use after free, not a move: {}",
        out
    );
    assert!(
        !out.contains("clone()"),
        "must not suggest cloning — that would be a second dead pointer: {}",
        out
    );
    // Eight: a read, a write, `contains`, a read after `clear`, a read after a
    // bulk-delete loop, a read through a *derived* alias of the deleted node,
    // and a lent link parameter read after a delete the body picked itself,
    // in the body and one call away (#2161).
    // `contains` is correct too — a non-optional link's type already asserts the
    // node is alive, so asking is a question with no meaning.
    assert_eq!(
        out.matches("error[E0328]").count(),
        8,
        "exactly the eight uses after delete rejected: {}",
        out
    );
    assert!(
        out.contains("rack.clear()"),
        "the `clear` case must be one of them: {}",
        out
    );
    assert!(
        out.contains("may name a deleted node"),
        "the loop case is path-dependent, so it must hedge: {}",
        out
    );
    // The intra-function sibling of the cascade hole: `t` came out of an edge, so
    // it may be a second name for whatever the delete named.
    // It may name a different, living node, so the error says "may".
    assert!(
        out.contains("`t` may name a deleted node"),
        "a derived alias must not survive a named delete: {}",
        out
    );
    // And the other half — precision. `a` has its own `insert` behind it, so it
    // cannot be a second name for `b`, and a blanket kill would flag it.
    assert!(
        !out.contains("`a` names a deleted node") && !out.contains("`a` may name"),
        "a link with its own insert must survive an unrelated named delete: {}",
        out
    );
    // Nothing here is an ordinary move, so no E0800 should leak into this fixture.
    assert!(
        !out.contains("E0800"),
        "delete invalidation must not report as a move: {}",
        out
    );
}

// analysis.fourth-option: a required edge (`Link<T>`, no `?`) is unsupported for
// now — it needs a batch to construct and a cascade/restrict delete policy to
// destroy, and neither is built. A bare link inside a Vec/Map stays legal,
// because delete drops the entry instead of nulling it.
#[test]
fn error_non_optional_link() {
    let (failed, out) = compile_error_output("non_optional_link.rk");
    assert!(failed, "a required `Link<T>` edge must be rejected for now: {}", out);
    assert!(out.contains("E0327"), "should be a non-optional-link error (E0327): {}", out);
    // The struct field and the enum payload, and nothing else: the `Link<T>?`
    // field and the Vec/Map-of-link fields in the same file must pass.
    assert_eq!(
        out.matches("error[E0327]").count(),
        2,
        "exactly the two required edges rejected: {}",
        out
    );
}

#[test]
fn error_type_mismatch_arg() {
    assert!(compile_error("type_mismatch_arg.rk"), "should reject type mismatch in argument");
}

#[test]
fn error_type_mismatch_return() {
    assert!(compile_error("type_mismatch_return.rk"), "should reject return type mismatch");
}

#[test]
fn error_undefined_variable() {
    assert!(compile_error("undefined_variable.rk"), "should reject undefined variable");
}

#[test]
fn error_wrong_arg_count() {
    assert!(compile_error("wrong_arg_count.rk"), "should reject wrong argument count");
}

#[test]
fn error_let_reassign() {
    assert!(compile_error("let_reassign.rk"), "should reject let reassignment");
}

// A shared read lock never hands out mutable access (conc.sync/R1) —
// mutation through a `.read()` binding used to type-check and write back
// through the read lock, racing concurrent readers.
#[test]
fn error_read_lock_mutate() {
    let (failed, out) = compile_error_output("read_lock_mutate.rk");
    assert!(failed, "mutation through a read-lock binding must be rejected: {}", out);
    assert!(out.contains("E0360"), "should flag the read-lock mutation: {}", out);
}

#[test]
fn error_nonexhaustive_match() {
    assert!(compile_error("nonexhaustive_match.rk"), "should reject non-exhaustive match");
}

#[test]
fn error_interface_bound_unsatisfied() {
    assert!(compile_error("interface_bound_unsatisfied.rk"), "should reject a type that doesn't implement the bound's interface (#314)");
}

#[test]
fn error_interface_bound_missing_method() {
    assert!(compile_error("interface_bound_missing_method.rk"), "should reject a method the bounds don't provide (#314)");
}

#[test]
fn error_nominal_conformance_required() {
    assert!(compile_error("nominal_conformance_required.rk"), "should reject a structural match with no declared conformance (G1/#283)");
}

// type.generics/MN1: an interface's methods run on a value, never on the
// interface's own name. `Labeled.label(d)` used to die in MIR lowering.
#[test]
fn a_method_called_on_an_interface_name_is_rejected() {
    let (failed, out) = compile_error_output("interface_static_call.rk");
    assert!(failed, "{}", out);
    assert!(out.contains("E0897"), "{}", out);
    assert!(out.contains("`Labeled` is an interface"), "{}", out);
    assert!(out.contains("`value.label(…)`"), "the fix shows the call on a value: {}", out);
}

// type.generics/MN2: one definition per name. The block read last used to win
// without a word, so reordering two files changed what a program did.
#[test]
fn two_blocks_defining_one_method_are_rejected() {
    let (failed, out) = compile_error_output("method_name_clash.rk");
    assert!(failed, "{}", out);
    assert_eq!(out.matches("error[E0898]").count(), 2, "one per second definition: {}", out);
    assert!(out.contains("`Doc` already defines `label`"), "{}", out);
    assert!(out.contains("`Counter` already defines `bump`"), "{}", out);
    assert!(out.contains("rename the method in the interface you own"), "the fix offers the rename: {}", out);
    assert!(out.contains("`type … = Doc`"), "the fix offers the newtype without inventing a name: {}", out);
}

// type.generics/CD2: an `implements` block is the contract. A method the
// interface never asked for is a plain method and belongs in `extend T { }`.
#[test]
fn a_plain_method_inside_an_interface_block_is_rejected() {
    let (failed, out) = compile_error_output("method_outside_interface.rk");
    assert!(failed, "a helper inside a conformance block must be rejected: {}", out);
    assert!(out.contains("E0893"), "{}", out);
    assert!(out.contains("`rewind` is not part of `Reader`"), "{}", out);
    assert!(out.contains("extend LogSource { func rewind(…) }"), "the fix names the block it belongs in: {}", out);
}

#[test]
fn error_conformance_missing_method() {
    assert!(compile_error("conformance_missing_method.rk"), "should reject `T implements Interface` when the type lacks the interface's method (G1)");
}

#[test]
fn error_conditional_conformance_unmet() {
    assert!(compile_error("conditional_conformance_unmet.rk"), "should reject Ring<Blob> when the CC condition `T: Show` isn't met (CC1)");
}

/// `Pair<Vec<T>> implements Marker where T: Show` checks the element type,
/// not the whole vector (#2575).
#[test]
fn error_conditional_conformance_header_unmet() {
    let (failed, out) = compile_error_output("conditional_conformance_header_unmet.rk");
    assert!(failed, "{out}");
    assert!(out.contains("error[E0333]: `i64` does not implement `Show`"), "{out}");
    assert_eq!(out.matches("error[").count(), 1, "{out}");
}

/// conc.sync/R4: bare `with shared as v` names no lock. Nothing enforced it —
/// the interpreter reached a runtime error whose message contradicted itself and
/// native compiled it and read the wrong bytes (#880). Checks the code as well as
/// the failure, since "some error" would also be satisfied by an unrelated one.
#[test]
fn error_bare_shared_with() {
    let (failed, out) = compile_error_output("bare_shared_with.rk");
    assert!(failed, "should reject `with shared as v` — the lock has to be named (R4)");
    assert!(
        out.contains("E0839"),
        "should be the named-lock error, not something else: {}",
        out,
    );
    assert!(
        out.contains(".read()"),
        "should show the fix as code: {}",
        out,
    );
}

/// mem.borrowing/W1: `with c.write() as v` over a user type's own `write`
/// (#1658). The call returns a value, so `v` was a copy and every write to it
/// was dropped at block exit — both backends compiled it and printed the old
/// value. Checks the code and that the fix is shown as code, not prose.
#[test]
fn error_with_over_a_call() {
    let (failed, out) = compile_error_output("with_over_a_call.rk");
    assert!(failed, "should reject `with c.write() as v` on a type that isn't a Shared");
    assert!(
        out.contains("E0926"),
        "should be the call-source error, not something else: {}",
        out,
    );
    assert!(
        out.contains("let v = c.write()"),
        "should show the fix as code: {}",
        out,
    );
    assert!(
        !out.contains("E0874"),
        "a call is its own case, not the plain-place one: {}",
        out,
    );
}

#[test]
fn error_missing_return() {
    assert!(compile_error("missing_return.rk"), "should reject missing return");
}

#[test]
fn error_unknown_type_name() {
    assert!(compile_error("unknown_type_name.rk"), "should reject unknown PascalCase type in signature (PC2)");
}

/// #1484: the unknown-name check ran per signature position, so a cast or a
/// closure parameter naming nothing type-checked. Once per written type, and a
/// declared parameter (`Holder<Thing>`) still passes.
#[test]
fn error_unknown_type_in_body() {
    let (failed, out) = compile_error_output("unknown_type_in_body.rk");
    assert!(failed, "{out}");
    for name in ["Nowhere", "Nope", "Nada", "Missing", "Elsewhere"] {
        assert_eq!(out.matches(&format!("unknown type `{name}`")).count(), 1, "{name}:\n{out}");
    }
    assert_eq!(out.matches("unknown type `Nonexistent`").count(), 2, "{out}");
    assert!(!out.contains("`Thing`"), "a declared parameter was reported:\n{out}");
    assert_eq!(out.matches("error[").count(), 7, "{out}");
}

/// #1485: a result read off an error is an error, so the binding holding it
/// isn't reported again as un-inferrable.
#[test]
fn error_type_absorbs_follow_on_errors() {
    let (failed, out) = compile_error_output("error_type_no_cascade.rk");
    assert!(failed, "{out}");
    assert!(!out.contains("E0361"), "{out}");
    assert_eq!(out.matches("error[").count(), 3, "{out}");
}

/// #1486: a default on anything but an interface's parameter was parsed and
/// ignored.
#[test]
fn error_type_param_default_outside_interface() {
    let (failed, out) = compile_error_output("type_param_default_outside_interface.rk");
    assert!(failed, "{out}");
    for owner in ["a struct's", "an enum's", "a function's", "a type alias's"] {
        assert!(out.contains(&format!("{owner} type parameter `T` can't have a default")), "{owner}:\n{out}");
    }
    assert_eq!(out.matches("error[").count(), 4, "{out}");
}

#[test]
fn error_single_letter_type_name() {
    assert!(compile_error("single_letter_type_name.rk"), "should reject single-letter concrete type names (PC3)");
}

/// #966: the unknown-type check required a leading capital, so a lowercase
/// name that named nothing was accepted at the signature and only failed at
/// the use site, on a type that was never real. Asserts the error names each
/// one — a bare non-zero exit would also pass if the file broke some other way.
#[test]
fn error_unknown_lowercase_type() {
    let (failed, out) = compile_error_output("unknown_lowercase_type.rk");
    assert!(failed, "should reject unknown lowercase type names (#966)");
    for name in ["str", "uszie", "zqzq"] {
        assert!(
            out.contains(&format!("unknown type `{}`", name)),
            "expected `{}` to be reported as unknown, got:\n{}",
            name,
            out
        );
    }
    // The real primitives are lowercase too and must not be swept up.
    for prim in ["i64", "f64", "bool", "string", "char", "usize"] {
        assert!(
            !out.contains(&format!("unknown type `{}`", prim)),
            "primitive `{}` was reported unknown, got:\n{}",
            prim,
            out
        );
    }
    // `str` is an abbreviation of the real name, so the suggestion has to be
    // `string`. Pure edit distance answered `std` — one character away, and a
    // module rather than a type, so useless where a type belongs.
    assert!(
        out.contains("did you mean `string`?"),
        "expected `str` to suggest `string`, got:\n{}",
        out
    );
}

#[test]
fn error_comparison_chaining_p2() {
    // type.operators/P2. Unenforced until the harness audit: `a == b == c`
    // compiled and ran, because Rask's `bool` is orderable so `(a == b) == c`
    // is a legal bool-vs-bool comparison and no later pass had a complaint.
    // The check lives in the parser, which is also what made the long-dead
    // marker in syntax_rejected.rk start firing — it sat below parse errors
    // that stopped the pipeline before the checker ran.
    let (failed, out) = compile_error_output("comparison_chaining.rk");
    assert!(failed, "a comparison chain must be rejected: {}", out);

    for op in ["`<` follows a comparison", "`==` follows a comparison",
               "`!=` follows a comparison", "`<=` follows a comparison"] {
        assert!(
            out.contains(&format!("comparisons don't chain — {}", op)),
            "should reject a chain ending in {}: {}", op, out,
        );
    }
    // Five chains, five diagnostics — one per function, so none is hiding
    // behind an earlier one.
    assert_eq!(
        out.matches("comparisons don't chain").count(), 5,
        "every chain in the file should be reported: {}", out,
    );
    // The fix names both ways out, and the rule is cited.
    assert!(out.contains("&& b"), "should suggest the `&&` form: {}", out);
    assert!(out.contains("parenthesize"), "should offer the parenthesized form: {}", out);
    assert!(out.contains("type.operators/P2"), "should cite P2: {}", out);
}

#[test]
fn error_cast_rules() {
    // This used to check only that the file failed to compile, which any one of
    // its twelve markers satisfied — so CV1 went unenforced under a green test
    // for as long as it took someone to count the diagnostics by hand. Assert
    // each class by its own message instead.
    let (failed, out) = compile_error_output("cast_rules.rk");
    assert!(failed, "should reject invalid `as` casts and misused conversion forms: {}", out);

    // CV1: int→float only where every source value lands exactly. An f64 keeps
    // integers to 2^53 and an f32 to 2^24, so the wide sources are out — and an
    // i32 is legal into an f64 and not into an f32, which is the rule doing
    // something a blanket ban wouldn't.
    for pair in ["`i64` to `f64`", "`i64` to `f32`", "`u64` to `f64`",
                 "`i32` to `f32`", "`u32` to `f32`"] {
        assert!(
            out.contains(&format!("cannot convert {} with `as`", pair)),
            "CV1 should reject {}: {}", pair, out,
        );
    }
    assert!(
        out.contains("x.round<f64>()"),
        "CV1 should point at the conversion that names its rounding: {}", out,
    );

    // CV2/CV3/CV4, CH5, BL3 — one per class, by message.
    assert!(out.contains("cannot narrow `i32` to `i8` with `as`"), "CV2: {}", out);
    assert!(out.contains("cannot reinterpret sign converting `i32` to `u32`"), "CV3: {}", out);
    assert!(out.contains("cannot convert float `f64` to integer `i32`"), "CV4: {}", out);
    assert!(out.contains("cannot convert `u32` to `char` with `as`"), "CH5: {}", out);
    assert!(out.contains("no conversion between `bool` and numeric types"), "BL3: {}", out);

    // E0818: a conversion form used where its policy means nothing.
    assert!(out.contains("`floor` rounds a float to an integer"), "CV15 misuse: {}", out);
    assert!(out.contains("`wrap` produces an integer"), "CV12 misuse: {}", out);
    assert!(out.contains("`round` has nothing to round"), "CV14 misuse: {}", out);
    assert!(out.contains("`clamp` works between integer types"), "CV13 misuse: {}", out);

    // E0838: `as` to a non-numeric target reinterprets bits (#862).
    assert!(out.contains("`as Vec<i64>` reinterprets the bits"), "E0838 collection: {}", out);
    assert!(out.contains("`as Point` reinterprets the bits"), "E0838 struct: {}", out);
}

#[test]
fn error_index_types() {
    // #310: index expression types are checked — integer for Vec/slice/string,
    // K for Map; range slicing only on sequences.
    assert!(compile_error("index_types.rk"),
        "should reject wrong index types across container classes (E0819)");
}

#[test]
fn error_comptime_field_name_that_is_not_a_field() {
    // #930: `p.("nope")` is a field access with the name in quotes, so an
    // unknown name is E0312 at check time, same as `p.nope`. It has to be
    // caught here: field lowering answers "field 0" for a name it can't find,
    // so while this went unchecked `p.("nope")` printed the first field.
    let (failed, out) = compile_error_output("comptime_field_name.rk");
    assert!(failed, "should reject a comptime field name that names no field");
    assert!(
        out.contains("E0312") && out.contains("nope"),
        "should fail on the unknown field, not something else:\n{}",
        out
    );
}

#[test]
fn error_linear_containers() {
    // RC1-RC5: a Vec, Map or Rack of linear values is owed itself, and nothing
    // may drop or copy an element. The marker gate checks each line; this only
    // checks the file fails.
    assert!(compile_error("linear_containers.rk"),
        "should reject losing a linear element of a Vec, Map or Rack");
}

#[test]
fn error_resource_array() {
    // RC6: a fixed array of values that must be consumed is refused wherever
    // the type turns up. The marker gate checks each line.
    assert!(compile_error("resource_array.rk"),
        "should reject a fixed array of resources");
}

#[test]
fn error_refused_written_type_reports_once() {
    // #2500: a written type the checker refuses for its shape (RC6, VS12)
    // is reported once. The initializer still fills that shape, so it isn't
    // blamed again with a mismatch (RC6) or a second size error (VS12).
    let out = check_output(
        "import memory.Heap\n@resource\nstruct Conn { id: i32 }\n\
         func main() {\n    let a: [Heap<Conn>?; 2] = [Heap(Conn(id: 1)), none]\n}\n",
    );
    assert!(out.contains("E0860"), "{out}");
    assert!(!out.contains("E0308"), "no mismatch on the same line: {out}");

    // The same for a module constant and a return type: one E0860 each.
    let out = check_output(
        "import memory.Heap\n@resource\nstruct Conn { id: i32 }\n\
         const A: [Heap<Conn>?; 2] = [Heap(Conn(id: 1)), none]\n\
         func mk() -> [Heap<Conn>?; 2] {\n    return [Heap(Conn(id: 2)), none]\n}\n\
         func main() {\n}\n",
    );
    assert_eq!(out.matches("E0860").count(), 2, "{out}");
    assert!(!out.contains("E0308"), "no mismatch on the same line: {out}");

    let out = check_output(
        "func main() {\n    let big: [i64?; 100000000] = [none; 100000000]\n}\n",
    );
    assert_eq!(out.matches("E0980").count(), 1, "one size error: {out}");

    // Only the value filling the refused slot is let off: an oversized
    // value elsewhere of the same type is its own mistake.
    let out = check_output(
        "func eat(p: [i64; 100000000]) {\n}\n\
         func main() {\n    let other = [0; 100000000]\n}\n",
    );
    assert_eq!(out.matches("E0980").count(), 2, "both size errors: {out}");
}

#[test]
fn error_cross_task_ownership() {
    // T1–T3 / #296: sending a value over a channel transfers ownership (use
    // after send is use-after-move), a `take` parameter consumes its argument
    // without a call-site `own`, and a scope-limited closure captured into a
    // spawned task is rejected (E0800, E0813).
    assert!(compile_error("cross_task_ownership.rk"),
        "should reject use-after-send, use-after-take, and borrow-capturing spawn (T1–T3, #296)");
}

#[test]
fn error_interface_object_generic() {
    // TR3: a generic interface method has no vtable slot; calling it through
    // `any Interface` must be rejected at the call site.
    assert!(compile_error("interface_object_generic.rk"),
        "should reject calling a generic method through `any Interface` (TR3)");
}

#[test]
fn error_ensure_cancellation() {
    // C3/C4 (#293): a resource with a pending `ensure` consumed on some paths
    // but not all — where the paths then merge — has no statically-definite
    // consumption state at scope exit. Maybe-consumed is a compile error
    // (E0821), across if-without-else, single match arm, and nested blocks.
    assert!(compile_error("ensure_cancellation.rk"),
        "should reject ensure receiver consumed on only some merging paths (C4, E0821)");
}

#[test]
fn compile_auto_generic_single_letter() {
    let (stdout, code) = compile_and_run("auto_generic_single_letter.rk");
    assert_eq!(code, 0);
    assert_eq!(stdout, "2 1\nhello\n");
}

// ─── Ownership branch-merge soundness (task 1.1, issue #294) ──
//
// A value moved (or a linear resource consumed) on some paths but not all
// must be treated as unavailable after the paths join. The stricter merge
// rejects the negative forms; the legal forms live in tests/suite/.

#[test]
fn error_branch_merge_fixture() {
    assert!(compile_error("branch_merge.rk"),
        "should reject the branch-merge soundness violations");
}

#[test]
fn error_move_in_one_branch() {
    let output = check_output(
        "func main() {\n    let v = Vec<i32>.new()\n    if true {\n        let moved = v\n    } else {\n        let x = 1\n    }\n    v.len()\n}"
    );
    assert!(output.contains("E0813"),
        "move in one if/else branch then use should be E0813 (O3): {}", output);
}

#[test]
fn error_move_in_if_without_else() {
    // #294: the implicit empty else must merge like a real branch.
    let output = check_output(
        "func main() {\n    let v = Vec<i32>.new()\n    if true {\n        let moved = v\n    }\n    v.len()\n}"
    );
    assert!(output.contains("E0813"),
        "move in an if-without-else then use should be E0813 (O3): {}", output);
}

#[test]
fn error_linear_consumed_one_branch_ifelse() {
    let output = check_output(
        "@resource\nstruct Conn { fd: i32 }\nextend Conn { func close(take self) {} }\nfunc main() {\n    let c = Conn(fd: 3)\n    if true {\n        c.close()\n    } else {\n        let x = 1\n    }\n}"
    );
    assert!(output.contains("E0805"),
        "resource consumed in only one if/else branch should be E0805 (L1): {}", output);
}

#[test]
fn error_linear_consumed_if_without_else() {
    // #294: consuming a linear resource in an if-without-else leaks on the
    // false path.
    let output = check_output(
        "@resource\nstruct Conn { fd: i32 }\nextend Conn { func close(take self) {} }\nfunc main() {\n    let c = Conn(fd: 3)\n    if true {\n        c.close()\n    }\n}"
    );
    assert!(output.contains("E0805"),
        "resource consumed in an if-without-else should be E0805 (L1): {}", output);
}

// ─── Handle must be consumed (issue #797, conc.async/H1) ──
//
// `Handle<T>` is `@resource` (stdlib/async.rk): `spawn(...)` must be
// joined, detached, or cancelled — never silently dropped.

#[test]
fn error_task_handle_bound_but_never_consumed() {
    let output = check_output(
        "import async.Handle\n\nfunc leaky() -> i64 {\n    let h: Handle<i64> = spawn { return 1 }\n    return 7\n}\nfunc main() {\n    using Multitasking {\n        let _ = leaky()\n    }\n}"
    );
    assert!(output.contains("E0805"),
        "a Handle bound but never joined/detached should be E0805 (H1): {}", output);
}

#[test]
fn error_task_handle_dropped_as_bare_statement() {
    // The exact form specs/concurrency/async.md's H1 example rejects: nothing
    // even binds the handle, so it's dropped the instant it's produced.
    let output = check_output(
        "func main() {\n    using Multitasking {\n        spawn { return 1 }\n    }\n}"
    );
    assert!(output.contains("E0840"),
        "an unbound spawn used as a statement should be E0840 (H1): {}", output);
}

#[test]
fn ok_task_handle_joined_or_detached_or_cancelled() {
    for method in ["let _ = h.join()", "h.detach()", "let _ = h.cancel()"] {
        let output = check_output(&format!(
            "func main() {{\n    using Multitasking {{\n        let h = spawn {{ return 1 }}\n        {}\n    }}\n}}",
            method
        ));
        assert!(output.contains("Typecheck OK"),
            "consuming the handle via `{}` should type-check clean: {}", method, output);
    }
}

#[test]
fn error_move_in_loop_body() {
    let output = check_output(
        "func take_vec(take v: Vec<i32>) {}\nfunc main() {\n    let v = Vec<i32>.new()\n    loop {\n        take_vec(v)\n    }\n}"
    );
    assert!(output.contains("E0813"),
        "moving a value inside a loop body is a next-iteration use-after-move (O3): {}", output);
}

#[test]
fn ok_move_into_return_inside_loop() {
    // The move happens on the way out, so no later iteration sees it (#1613).
    assert!(check_succeeds(
        "func take_vec(take v: Vec<i32>) -> i64 { return 0 }\nfunc f(n: i64) -> i64 {\n    let v = Vec<i32>.new()\n    mut i = 0\n    loop {\n        i = i + 1\n        if i < n {\n            continue\n        }\n        return take_vec(v)\n    }\n}\nfunc main() {\n    let x = f(3)\n}"
    ), "a move right before `return` in a loop body never reaches the next iteration");
}

#[test]
fn error_move_before_continue() {
    let output = check_output(
        "func take_vec(take v: Vec<i32>) {}\nfunc main() {\n    let v = Vec<i32>.new()\n    loop {\n        if true {\n            take_vec(v)\n            continue\n        }\n        return\n    }\n}"
    );
    assert!(output.contains("E0813"),
        "a move followed by `continue` reaches the next iteration: {}", output);
}

#[test]
fn ok_move_in_both_branches() {
    assert!(check_succeeds(
        "func take_vec(take v: Vec<i32>) {}\nfunc main() {\n    let v = Vec<i32>.new()\n    if true {\n        take_vec(v)\n    } else {\n        take_vec(v)\n    }\n}"
    ), "moving on both branches is a definite move — should type-check");
}

#[test]
fn ok_conditional_move_then_reassign() {
    assert!(check_succeeds(
        "func main() {\n    mut v = Vec<i32>.new()\n    if true {\n        let moved = v\n    }\n    v = Vec<i32>.new()\n    v.push(1)\n}"
    ), "reassigning after a conditional move should type-check");
}

// ─── Error message quality ──────────────────────────────────

/// Run `rask check` and return combined stdout+stderr.
fn check_output(source: &str) -> String {
    check_output_with(source, &[])
}

/// `check_output` with extra command-line flags after the file.
fn check_output_with(source: &str, flags: &[&str]) -> String {
    let rask = rask_binary();
    let id = next_tmp_id();
    let tmp = std::env::temp_dir().join(format!("rask_errtest_{}_{}.rk", std::process::id(), id));
    std::fs::write(&tmp, source).unwrap();

    let out = Command::new(&rask)
        .arg("check")
        .arg(&tmp)
        .args(flags)
        .output()
        .expect("failed to run rask check");

    let _ = std::fs::remove_file(&tmp);

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    format!("{}{}", stdout, stderr)
}

// A mistake elsewhere in the program used to stop the branch a `comptime
// func` call drops from being dropped, so its errors were reported on top
// of the real one (#2766). Now only the real one is.
#[test]
fn comptime_call_drops_branch_despite_other_error() {
    let out = check_output(
        "comptime func small() -> bool {\n    return true\n}\n\n\
         func other() -> i64 {\n    return \"oops\"\n}\n\n\
         func main() {\n    comptime if small() {\n        println(\"small\")\n    } else {\n        let s: string = 1\n    }\n}\n",
    );
    assert!(out.contains("Check FAILED: 1 error"), "{out}");
    assert!(out.contains(":6:5"), "the error is the one in `other`: {out}");
}

// E1015 names where an instance was made (#2567). A function value makes
// one with no call: the label goes on the name, not on whatever call came
// before it. A call inside a generic body that renders the same type
// whatever the body's `T` is that body's mistake, not its caller's.
#[test]
fn a_render_no_block_covers_is_blamed_where_the_instance_was_made() {
    let pair = "struct Pair<T> { a: T }\n\
                extend Pair<string> {\n    func to_string(self) -> string { return self.a }\n}\n\
                func show<T>(p: Pair<T>) -> string { return \"{p}\" }\n";
    let by_value = check_output(&format!(
        "{pair}func main() {{\n    println(\"unrelated\")\n    \
         let f: func(Pair<i64>) -> string = show\n    println(f(Pair(a: 3i64)))\n}}\n"
    ));
    assert!(by_value.contains("E1015"), "{by_value}");
    assert!(by_value.contains(":8:40"), "label on `show`, line 8: {by_value}");
    assert!(!by_value.contains(":7:"), "not on `println(\"unrelated\")`: {by_value}");

    let inner = check_output(&format!(
        "{pair}func outer<T>(x: T) -> string {{\n    return show(Pair(a: 3i64))\n}}\n\
         func main() {{\n    println(outer(true))\n}}\n"
    ));
    assert!(inner.contains("E1015"), "{inner}");
    assert!(inner.contains(":7:12"), "label on the call inside `outer`: {inner}");
    assert!(inner.contains("this makes `show<i64>`"), "{inner}");
    assert!(!inner.contains("outer<bool>"), "the caller chose no types here: {inner}");
}

// A boxed value has no single `Self`, so an interface `clone(self) -> Self`
// can't be called through `any` (TR2). The fix is the interface clone that
// returns the box itself, so the error has to name it, not only say no (#2550).
#[test]
fn a_self_clone_through_a_box_points_at_the_boxed_clone() {
    let out = check_output(
        "interface Named {\n    func name(self) -> string\n    func clone(self) -> Self\n}\n\
         struct Dog { n: i64 }\n\
         Dog implements Named {\n    func name(self) -> string { return \"dog\" }\n    func clone(self) -> Dog { return Dog(n: self.n) }\n}\n\
         func main() {\n    let d: any Named = Dog(n: 1)\n    let e = d.clone()\n}\n",
    );
    assert!(out.contains("E0332"), "expected E0332, got:\n{out}");
    assert!(
        out.contains("func clone(self) -> any Named"),
        "the fix should name the boxed clone, got:\n{out}"
    );
}

// Starting a thread or handing work to a pool returns at once, but `spawn` was
// classed as blocking, so every spawn loop got CW2's "blocks thread on each
// iteration" and an advice to wrap it in `using Multitasking`, which doesn't
// change what `Thread.spawn` does (#1362). Real I/O in a loop of the same
// concurrent program still warns. Printing doesn't, unless `@warn(blocking_print)`
// asks for it.
#[test]
fn spawn_in_a_loop_is_not_blocking_io() {
    let output = check_output(
        "import fs\nimport thread.Thread\nimport async.Handles\n\
         func main() {\n\
         \x20   mut hs = Handles<i64>.new()\n\
         \x20   ensure hs.detach()\n\
         \x20   mut i = 0\n\
         \x20   while i < 4 {\n\
         \x20       let k = i\n\
         \x20       hs.add(Thread.spawn { return k })\n\
         \x20       i += 1\n\
         \x20   }\n\
         \x20   for j in 0..2 {\n\
         \x20       println(\"{j}\")\n\
         \x20       let _ = fs.exists(\"x\")\n\
         \x20   }\n\
         }\n",
    );
    assert!(output.contains("Typecheck OK"), "{}", output);
    assert!(!output.contains("`spawn` can block"), "a spawn doesn't block: {}", output);
    assert!(output.contains("`fs.exists` can block, in a loop"), "real I/O still warns: {}", output);
    assert!(!output.contains("`println` can block"), "printing is opt-in: {}", output);
}

// Printing counts for CW2 when the build asks: `--warn blocking_print` is a
// flag because whether stdout is a terminal is a fact about how the whole
// program runs. A misspelled name is refused, not ignored.
#[test]
fn warn_blocking_print_is_a_flag() {
    let src = "func main() {\n\
               \x20   using Multitasking {\n\
               \x20       spawn { println(\"x\") }.detach()\n\
               \x20   }\n\
               \x20   for j in 0..2 {\n\
               \x20       println(\"{j}\")\n\
               \x20   }\n\
               }\n";
    assert!(!check_output(src).contains("`println` can block"));
    let on = check_output_with(src, &["--warn", "blocking_print"]);
    assert!(on.contains("`println` can block, in a loop"), "{}", on);
    let typo = check_output_with(src, &["--warn", "blocking_prnt"]);
    assert!(typo.contains("did you mean `--warn blocking_print`"), "{}", typo);
}

// A method call is classed by the receiver's type, not by how the variable is
// spelled. `t.join()` only matched the `Handle.join` source when the variable
// itself was named `Handle`, so a join in a loop carried no I/O and CW2 never
// fired (#1418). A `join` on a `Vec<string>` blocks on nothing.
#[test]
fn join_through_a_variable_is_io() {
    let output = check_output(
        "import thread.Thread\n\
         func main() {\n\
         \x20   mut j = 0\n\
         \x20   while j < 3 {\n\
         \x20       let t = Thread.spawn { return 1 }\n\
         \x20       let _ = t.join()\n\
         \x20       let parts: Vec<string> = [\"a\", \"b\"]\n\
         \x20       let _ = parts.join(\",\")\n\
         \x20       j += 1\n\
         \x20   }\n\
         }\n",
    );
    assert!(output.contains("Typecheck OK"), "{}", output);
    assert!(output.contains("`Handle.join` can block, in a loop"), "a join waits: {}", output);
    assert_eq!(output.matches("in a loop with no").count(), 1, "only the handle's join: {}", output);
}

// `let t = line.trim()` is the first thing everyone writes, and the errors
// for it named the rule without the reason: "`StringSlice` is declared
// `@temporary`", "Rask is statically typed". Now they say what a slice is and
// what each way of keeping one costs, in the words of the doc comments on the
// type and on its methods. The view's doc has a second paragraph, which stays
// out.
#[test]
fn a_kept_slice_says_what_it_is_and_what_each_fix_costs() {
    let out = check_output(
        "func main() {\n\
         \x20   let line = \"  hi  \"\n\
         \x20   mut rows: Vec<string> = Vec.new()\n\
         \x20   let t = line.trim()\n\
         \x20   rows.push(line.trim())\n\
         \x20   println(\"{rows.len()}\")\n\
         }\n",
    );
    let flat = out.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(flat.contains("E0303") && flat.contains("E0308"), "{out}");
    assert!(flat.contains("`StringSlice`: A piece of a string that reads the string's own bytes"), "what it is: {out}");
    assert!(flat.contains("`.view()` keeps it as a `StringView`. No copy, and the whole source string stays alive as long as the view does `.to_string()`"), "the view's cost: {out}");
    assert!(flat.contains("`.to_string()` keeps it as a `string`. Copies the slice's bytes"), "the copy's cost: {out}");
    assert!(flat.contains("convert it: `x.to_string()`. Copies the slice's bytes"), "the mismatch says it too: {out}");
    assert!(!flat.contains("statically typed"), "{out}");
}

// Nothing above names a string slice: a program's own `@temporary` type gets
// its doc comments quoted the same way: the first paragraph, wrapped lines
// joined, as written (lowering the first letter to fit it into a sentence made
// `I/O` into `i/O`). One without doc comments gets the plain wording.
#[test]
fn a_programs_own_temporary_type_is_described_from_its_doc_comments() {
    let program = |docs: bool| {
        let d = |line: &str| if docs { format!("{line}\n") } else { String::new() };
        format!(
            "{}@temporary(keep: [owned])\n\
             struct Window {{\n\
             \x20   rows: Vec<i64>\n\
             }}\n\
             extend Window {{\n\
             {}\
             \x20   public func owned(self) -> Vec<i64> {{\n\
             \x20       return self.rows.clone()\n\
             \x20   }}\n\
             }}\n\
             func window(rows: Vec<i64>) -> Window {{\n\
             \x20   return Window(rows: rows.clone())\n\
             }}\n\
             func total(rows: Vec<i64>) -> usize {{\n\
             \x20   return rows.len()\n\
             }}\n\
             func main() {{\n\
             \x20   let rows: Vec<i64> = [1, 2, 3]\n\
             \x20   let w = window(rows)\n\
             \x20   println(\"{{total(window(rows))}}\")\n\
             }}\n",
            d("/// A run of rows looked\n/// at in place.\n///\n/// More about windows that an error shouldn't quote."),
            d("    /// I/O free: clones\n    /// every row."),
        )
    };
    let flat = |s: String| s.split_whitespace().collect::<Vec<_>>().join(" ");

    let with = flat(check_output(&program(true)));
    assert!(with.contains("`Window`: A run of rows looked at in place. It lives for the expression"), "{with}");
    assert!(with.contains("`.owned()` keeps it as a `Vec<i64>`. I/O free: clones every row ="), "{with}");
    assert!(with.contains("convert it: `x.owned()`. I/O free: clones every row ="), "{with}");
    assert!(!with.contains("shouldn't quote"), "first paragraph only: {with}");

    let without = flat(check_output(&program(false)));
    assert!(without.contains("`Window` is declared `@temporary`: a value lives for the expression"), "{without}");
    assert!(without.contains("`.owned()` keeps it as a `Vec<i64>` = why"), "{without}");
    assert!(without.contains("convert it: `x.owned()` = why: Rask is statically typed"), "{without}");
}

/// A generic struct offers its conversion methods too, with its arguments put
/// into the method's return type: `Box2<i64>.first() -> Item` is an `i64`
/// (#2149). Only a plain named struct used to.
#[test]
fn a_generic_struct_offers_its_conversion() {
    let out = check_output(
        "struct Box2<Item> {\n\
         \x20   item: Item\n\
         }\n\
         extend Box2<Item> {\n\
         \x20   public func label(self) -> string {\n\
         \x20       return \"box\"\n\
         \x20   }\n\
         \x20   public func first(self) -> Item {\n\
         \x20       return self.item\n\
         \x20   }\n\
         }\n\
         func make() -> Box2<i64> {\n\
         \x20   return Box2(item: 1)\n\
         }\n\
         func main() {\n\
         \x20   let s: string = make()\n\
         \x20   let n: i64 = make()\n\
         \x20   println(\"{s} {n}\")\n\
         }\n",
    );
    assert!(out.contains("convert it: `x.label()`"), "{out}");
    assert!(out.contains("convert it: `x.first()`"), "{out}");
}

/// A message names a type as the program wrote it, never with its internal id
/// (`Fault`, not `Fault#190`) (#2166).
#[test]
fn messages_name_types_without_ids() {
    let out = check_output(
        "enum Fault {\n\
         \x20   Slow(i64)\n\
         \x20   Lost\n\
         }\n\
         func f(r: i64 or Fault) -> i64 {\n\
         \x20   match r {\n\
         \x20       i64 as v => { return v },\n\
         \x20   }\n\
         }\n\
         func main() {\n\
         \x20   println(\"{f(1)}\")\n\
         }\n",
    );
    assert!(out.contains("missing Fault"), "{out}");
    assert!(!out.contains('#'), "no internal ids: {out}");
    let (_, mismatch) = compile_error_output("error_mismatch.rk");
    assert!(!mismatch.contains("Error#"), "no internal ids: {mismatch}");
}

#[test]
fn error_message_includes_line_number() {
    let output = check_output("func main() {\n    let x: i32 = \"hello\"\n}");
    assert!(output.contains("E0308"), "should include error code");
    assert!(output.contains(":2:"), "should include line number");
}

#[test]
fn error_message_shows_mismatched_types() {
    let output = check_output("func add(a: i32, b: i32) -> i32 { return a + b }\nfunc main() { add(1, \"x\") }");
    assert!(output.contains("mismatched"), "should mention mismatched types: {}", output);
}

#[test]
fn error_message_shows_undefined_symbol() {
    let output = check_output("func main() { println(x.to_string()) }");
    assert!(output.contains("undefined"), "should mention undefined: {}", output);
    assert!(output.contains("x"), "should mention the symbol name: {}", output);
}

#[test]
fn error_message_includes_fix_hint() {
    let output = check_output("func main() {\n    let x: i32 = \"hello\"\n}");
    assert!(output.contains("fix:"), "should include fix suggestion: {}", output);
}

/// A consuming method that hands back another resource only moves the
/// obligation, so the E0882 fix chains it to what consumes that value, and
/// never offers the bare call (#2462).
#[test]
fn cleanup_fix_chains_through_a_returned_resource() {
    let wrapper = "@resource\nstruct Conn {\n    id: i64\n}\n\n\
        @resource\nstruct Reader<R> {\n    inner: R\n}\n\n\
        extend Reader<R> {\n    public func take(take self) -> R {\n        return self.inner\n    }\n}\n\n";
    let main = "func main() {\n    let reader = Reader(inner: Conn(id: 1))\n    println(\"working\")\n    let _ = reader.take()\n}\n";

    let closable = format!(
        "{wrapper}extend Conn {{\n    public func close(take self) {{\n    }}\n}}\n\n{main}"
    );
    let out = check_output(&closable);
    assert!(out.contains("ensure reader.take().close()"), "should chain to close: {}", out);

    // Nothing consumes the inner `Conn`: no concrete call is safe to offer.
    let out = check_output(&format!("{wrapper}{main}"));
    assert!(out.contains("E0882"), "should still report the leak: {}", out);
    assert!(!out.contains("ensure reader.take()`"), "must not offer the bare take: {}", out);

    // The `extend` header names the parameter its own way.
    let renamed = closable.replace("extend Reader<R> {\n    public func take(take self) -> R", "extend Reader<T> {\n    public func take(take self) -> T");
    assert_ne!(renamed, closable);
    let out = check_output(&renamed);
    assert!(out.contains("ensure reader.take().close()"), "header names its own parameter: {}", out);
}

/// A method that returns the type it was called on gets no closer to
/// consuming it, and freeing a `Heap` that holds a resource loses it: neither
/// is offered as the cleanup (#2462).
#[test]
fn cleanup_fix_skips_loops_and_boxed_resources() {
    let out = check_output("@resource\nstruct Conn {\n    id: i64\n}\n\n\
        extend Conn {\n    public func close(take self) {\n    }\n\n    \
        public func bumped(take self) -> Conn {\n        return Conn(id: self.id + 1)\n    }\n}\n\n\
        func main() {\n    let c = Conn(id: 1)\n    println(\"working\")\n    c.close()\n}\n");
    assert!(out.contains("add `ensure c.close()` on"), "only close: {}", out);
    assert!(!out.contains("bumped"), "a self-returning method is no cleanup: {}", out);

    let out = check_output("import memory.Heap\n\n@resource\nstruct Conn {\n    id: i64\n}\n\n\
        extend Conn {\n    public func close(take self) {\n    }\n}\n\n\
        @resource\nstruct Boxed {\n    c: Conn\n}\n\n\
        extend Boxed {\n    public func into_heap(take self) -> Heap<Conn> {\n        return Heap(self.c)\n    }\n}\n\n\
        func main() {\n    let b = Boxed(c: Conn(id: 1))\n    println(\"working\")\n    let h = b.into_heap()\n}\n");
    assert!(out.contains("E0882"), "should still report the leak: {}", out);
    assert!(!out.contains("drop(b.into_heap())"), "dropping the box loses the Conn: {}", out);
}

// ─── rask fmt integration ───────────────────────────────────

#[test]
fn fmt_normalizes_spacing() {
    let rask = rask_binary();
    let tmp = std::env::temp_dir().join(format!("rask_fmttest_{}.rk", std::process::id()));
    std::fs::write(&tmp, "func    main(   ) {\nlet x=42\n}").unwrap();

    let _ = Command::new(&rask)
        .arg("fmt")
        .arg("-w")
        .arg(&tmp)
        .output()
        .expect("failed to run rask fmt");

    let formatted = std::fs::read_to_string(&tmp).unwrap();
    let _ = std::fs::remove_file(&tmp);

    assert!(formatted.contains("func main()"), "should normalize func spacing: {}", formatted);
    assert!(formatted.contains("let x = 42"), "should add spaces: {}", formatted);
}

// #801: a file the parser rejects used to come back out unchanged with exit 0,
// so `fmt --check` reported it as formatted. That made `--check` useless as a
// gate — the one case you most want it to speak up about was the one it passed.
#[test]
fn fmt_check_fails_on_a_file_that_does_not_parse() {
    let rask = rask_binary();
    let id = next_tmp_id();
    let tmp = std::env::temp_dir()
        .join(format!("rask_fmtbroken_{}_{}.rk", std::process::id(), id));
    std::fs::write(&tmp, "func main( {\n  let x =\n}\n").unwrap();

    let out = Command::new(&rask)
        .arg("fmt")
        .arg("--check")
        .arg(&tmp)
        .output()
        .expect("failed to run rask fmt");
    let _ = std::fs::remove_file(&tmp);

    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(!out.status.success(), "a syntax error must fail --check: {}", combined);
    assert!(
        !combined.contains('\u{2713}'),
        "and must not report the file as formatted: {}", combined,
    );
    assert!(
        combined.contains("error["),
        "it should say what's wrong, the way `rask check` does: {}", combined,
    );
}

// Writing mode matters more than preview: it used to rewrite the file with its
// own echoed copy, harmless only because the copy was byte-identical.
#[test]
fn fmt_write_leaves_an_unparseable_file_alone() {
    let rask = rask_binary();
    let id = next_tmp_id();
    let tmp = std::env::temp_dir()
        .join(format!("rask_fmtbrokenw_{}_{}.rk", std::process::id(), id));
    let original = "func main( {\n  let x =\n}\n";
    std::fs::write(&tmp, original).unwrap();

    let out = Command::new(&rask)
        .arg("fmt")
        .arg("-w")
        .arg(&tmp)
        .output()
        .expect("failed to run rask fmt");
    let after = std::fs::read_to_string(&tmp).unwrap();
    let _ = std::fs::remove_file(&tmp);

    assert!(!out.status.success(), "writing mode fails too");
    assert_eq!(after, original, "the file is left exactly as it was");
}

// A trailing comment is part of ordinary annotated code, and the formatter used
// to move every one of them onto a line of its own — which would have made
// `--check` fail across the whole tree once it started working (#801).
#[test]
fn fmt_check_passes_code_with_trailing_comments() {
    let rask = rask_binary();
    let id = next_tmp_id();
    let tmp = std::env::temp_dir()
        .join(format!("rask_fmttrailing_{}_{}.rk", std::process::id(), id));
    std::fs::write(
        &tmp,
        "func main() {\n    let a = 4  // one\n    let b = 5  // another\n    println(\"{a} {b}\")\n}\n",
    )
    .unwrap();

    let out = Command::new(&rask)
        .arg("fmt")
        .arg("--check")
        .arg(&tmp)
        .output()
        .expect("failed to run rask fmt");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let _ = std::fs::remove_file(&tmp);

    assert!(out.status.success(), "trailing comments are already formatted: {}", combined);
}

// ─── rask lint integration ──────────────────────────────────

fn lint_output(source: &str) -> String {
    let rask = rask_binary();
    let id = next_tmp_id();
    let tmp = std::env::temp_dir().join(format!("rask_linttest_{}_{}.rk", std::process::id(), id));
    std::fs::write(&tmp, source).unwrap();

    let out = Command::new(&rask)
        .arg("lint")
        .arg(&tmp)
        .output()
        .expect("failed to run rask lint");

    let _ = std::fs::remove_file(&tmp);

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    format!("{}{}", stdout, stderr)
}

#[test]
fn lint_flags_camel_case_function() {
    let output = lint_output("func getData() -> i32 { return 1 }\nfunc main() {}");
    assert!(output.contains("snake_case") || output.contains("getData"),
        "should flag camelCase function: {}", output);
}

#[test]
fn lint_clean_code_passes() {
    let output = lint_output("func get_data() -> i32 { return 1 }\nfunc main() {}");
    assert!(output.contains("No lint issues") || !output.contains("warning"),
        "clean code should pass lint: {}", output);
}

// #305 / AR2: `%` takes the dividend's sign, so `(i - 1) % n` indexes out of
// range instead of wrapping when `i` is 0. Narrow on purpose — only where the
// remainder *is* an index, and only when the left operand could be negative.
#[test]
fn lint_flags_truncating_remainder_as_an_index() {
    let output = lint_output(
        "func main() {\n\
         \x20   mut ring: Vec<i64> = Vec.new()\n\
         \x20   ring.push(1)\n\
         \x20   let n: i64 = 3\n\
         \x20   mut i: i64 = 0\n\
         \x20   let bad = ring[(i - 1) % n]\n\
         \x20   println(\"{bad}\")\n\
         }\n",
    );
    assert!(
        output.contains("mod-for-index"),
        "should flag a truncating remainder used as an index: {}", output,
    );
    // The fix has to be code that parses: `i - 1.mod(n)` would regroup as
    // `i - (1.mod(n))`, so the compound operand keeps its parens.
    assert!(
        output.contains("ring[(i - 1).mod(n)]"),
        "the fix must be valid code, parens included: {}", output,
    );
}

#[test]
fn lint_leaves_correct_remainder_indexing_alone() {
    // `.mod()` already, a length (never negative), a literal, and a `%` whose
    // result is a value rather than an index. Flagging any of these would
    // drown the one case that is a bug.
    let output = lint_output(
        "func main() {\n\
         \x20   mut ring: Vec<i64> = Vec.new()\n\
         \x20   ring.push(1)\n\
         \x20   let n: i64 = 3\n\
         \x20   mut i: i64 = 0\n\
         \x20   let a = ring[(i - 1).mod(n)]\n\
         \x20   let b = ring[ring.len() % n]\n\
         \x20   let c = ring[2 % n]\n\
         \x20   let d = (i - 1) % 2\n\
         \x20   println(\"{a} {b} {c} {d}\")\n\
         }\n",
    );
    assert!(
        !output.contains("mod-for-index"),
        "none of these are the footgun: {}", output,
    );
}

// ─── rask api integration ───────────────────────────────────

#[test]
fn api_shows_vec_methods() {
    let rask = rask_binary();
    let stdlib = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .join("stdlib")
        .join("collections.rk");

    let out = Command::new(&rask)
        .arg("api")
        .arg(&stdlib)
        .output()
        .expect("failed to run rask api");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Vec"), "should show Vec type: {}", stdout);
    assert!(stdout.contains("push"), "should show push method: {}", stdout);
    assert!(stdout.contains("pop"), "should show pop method: {}", stdout);
    assert!(stdout.contains("len"), "should show len method: {}", stdout);
}

#[test]
fn api_shows_map_methods() {
    let rask = rask_binary();
    let stdlib = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .join("stdlib")
        .join("collections.rk");

    let out = Command::new(&rask)
        .arg("api")
        .arg(&stdlib)
        .output()
        .expect("failed to run rask api");

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Map"), "should show Map type: {}", stdout);
    assert!(stdout.contains("insert"), "should show insert method: {}", stdout);
    assert!(stdout.contains("contains"), "should show contains method: {}", stdout);
}

// ─── Stdlib method discoverability via type checker ─────────
// Verify that calling stdlib methods actually passes type checking.
// This catches stubs that exist but aren't wired into the resolver.

fn check_succeeds(source: &str) -> bool {
    let rask = rask_binary();
    let id = next_tmp_id();
    let tmp = std::env::temp_dir().join(format!("rask_disctest_{}_{}.rk", std::process::id(), id));
    std::fs::write(&tmp, source).unwrap();

    let out = Command::new(&rask)
        .arg("check")
        .arg(&tmp)
        .output()
        .expect("failed to run rask check");

    let _ = std::fs::remove_file(&tmp);
    out.status.success()
}

#[test]
fn discover_vec_push_len() {
    assert!(check_succeeds(
        "func main() {\n    mut v = Vec<i32>.new()\n    v.push(1)\n    println(v.len().to_string())\n}"
    ), "Vec.new/push/len should pass type check");
}

#[test]
fn discover_vec_pop() {
    assert!(check_succeeds(
        "func main() {\n    mut v = Vec<i32>.new()\n    v.push(1)\n    v.pop()\n}"
    ), "Vec.pop should pass type check");
}

#[test]
fn discover_string_len_contains() {
    assert!(check_succeeds(
        "func main() {\n    let s = \"hello\"\n    println(s.len().to_string())\n    s.contains(\"ell\")\n}"
    ), "string.len/contains should pass type check");
}

#[test]
fn discover_string_trim() {
    // string.trim() returns a slice — can't store it (S2), but can use inline
    assert!(check_succeeds(
        "func main() {\n    let s = \"  hello  \"\n    println(s.trim())\n}"
    ), "string.trim should pass type check");
}

#[test]
fn discover_map_insert_len() {
    assert!(check_succeeds(
        "func main() {\n    mut m = Map<string, i32>.new()\n    m.insert(\"a\", 1)\n    println(m.len().to_string())\n}"
    ), "Map.new/insert/len should pass type check");
}

#[test]
fn discover_map_contains() {
    assert!(check_succeeds(
        "func main() {\n    mut m = Map<string, i32>.new()\n    m.insert(\"a\", 1)\n    m.contains(\"a\")\n}"
    ), "Map.contains should pass type check");
}

#[test]
fn discover_println_print() {
    assert!(check_succeeds(
        "func main() {\n    println(\"hello\")\n    print(\"world\")\n}"
    ), "println/print should pass type check");
}

#[test]
fn discover_to_string() {
    assert!(check_succeeds(
        "func main() {\n    let s = 42.to_string()\n    println(s)\n    let c = 'x'\n    println(c.to_string())\n    println(\"ab\"[0..1].to_string())\n}"
    ), "i32, char and slice to_string should pass type check");
}

// ─── C import tests (CI1–CI5) ──────────────────────────────
// End-to-end: parse C header → translate → resolve → type-check.

fn c_header_fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("c_headers")
        .join(name)
}

/// Run `rask check` and return stderr+stdout for assertion.
fn check_c_import_output(header: &str, rask_body: &str) -> (bool, String) {
    check_c_import_output_as(header, "c", rask_body)
}

fn check_c_import_output_as(header: &str, alias: &str, rask_body: &str) -> (bool, String) {
    let rask = rask_binary();
    let id = next_tmp_id();
    let header_path = c_header_fixture(header);
    let tmp = std::env::temp_dir().join(format!("rask_ctest_{}_{}.rk", std::process::id(), id));
    let source = format!(
        "import c \"{}\"{}\n\n{}",
        header_path.display(),
        if alias == "c" { String::new() } else { format!(" as {}", alias) },
        rask_body,
    );
    std::fs::write(&tmp, &source).unwrap();

    let out = Command::new(&rask)
        .arg("check")
        .arg(&tmp)
        .output()
        .expect("failed to run rask check");

    let _ = std::fs::remove_file(&tmp);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    (out.status.success(), combined)
}

// CI1: the header's functions, structs, enumerators, macros and opaque types
// are reachable through the namespace, as ordinary declarations.
#[test]
fn c_import_names_reach_through_the_namespace() {
    let (ok, out) = check_c_import_output("mylib.h", r#"
func main() {
    let p = c.Mylib_point(x: 1, y: 2)
    let alias: c.Mylib_point_t = p
    let s: c.Mylib_status = c.MYLIB_TIMEOUT
    let v: i32 = c.MYLIB_VERSION
    let name: string = c.MYLIB_NAME
    let ctx: *c.Mylib_ctx? = none
    unsafe {
        c.mylib_noop()
        let n = c.mylib_add(alias.x, v)
        let r = c.mylib_init(ctx, name.to_cstring()!.as_ptr())
    }
    println("{s} {name}")
}
"#);
    assert!(ok, "should type-check: {}", out);
}

// A libc header's declarations are the header's, whatever else is in the
// build. fs.rk used to declare `strlen -> usize` and `fclose(*u8)` itself, and
// those replaced the header's when fs was imported: `c.strlen` changed type
// and `c.fclose(fp)` refused the header's own `FILE *` (#2984).
#[test]
fn c_import_type_does_not_depend_on_stdlib_imports() {
    for prelude in ["", "import fs\n"] {
        let rask = rask_binary();
        let tmp = std::env::temp_dir().join(format!("rask_cstrlen_{}_{}.rk", std::process::id(), next_tmp_id()));
        let source = format!(
            "import c \"stdio.h\"\nimport c \"string.h\"\n{prelude}\n\
             func main() {{\n\
             \x20   let s = \"hello\".to_cstring()!\n\
             \x20   let n: c_size = unsafe c.strlen(s.as_ptr())\n\
             \x20   let m: usize = n.wrap<usize>()\n\
             \x20   let back: c_size = m.wrap<c_size>()\n\
             \x20   let fp = unsafe c.fopen(s.as_ptr(), \"r\".to_cstring()!.as_ptr())\n\
             \x20   if fp != none {{\n\
             \x20       unsafe c.fclose(fp)\n\
             \x20   }}\n\
             \x20   println(\"{{m}} {{back}}\")\n\
             }}\n"
        );
        std::fs::write(&tmp, &source).unwrap();
        let out = Command::new(&rask).arg("run").arg(&tmp).output().expect("failed to run rask run");
        let _ = std::fs::remove_file(&tmp);
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "with {prelude:?}: {text}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "5 5", "with {prelude:?}: {text}");
    }
}

// CI3: a C call needs `unsafe`, reached through the namespace or not.
#[test]
fn c_import_call_needs_unsafe() {
    let (ok, out) = check_c_import_output("mylib.h", "func main() {\n    c.mylib_noop()\n}");
    assert!(!ok, "a C call outside unsafe should fail");
    assert!(out.contains("unsafe"), "should say why: {}", out);
}

// CI5: a hidden name isn't there, and the error says so.
#[test]
fn c_import_hiding() {
    let rask = rask_binary();
    let id = next_tmp_id();
    let header_path = c_header_fixture("mylib.h");
    let tmp = std::env::temp_dir().join(format!("rask_chidetest_{}_{}.rk", std::process::id(), id));
    let source = format!(
        "import c \"{}\" hiding {{ mylib_add }}\n\nfunc main() {{\n    unsafe {{\n        c.mylib_noop()\n        c.mylib_add(1, 2)\n    }}\n}}\n",
        header_path.display(),
    );
    std::fs::write(&tmp, &source).unwrap();
    let out = Command::new(&rask).arg("check").arg(&tmp).output().expect("failed to run rask check");
    let _ = std::fs::remove_file(&tmp);
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(!out.status.success(), "a hidden function shouldn't be callable");
    assert!(text.contains("`c.mylib_add` isn't in the imported header"), "{}", text);
    assert!(!text.contains("mylib_noop"), "the visible one is fine: {}", text);
}

// CI1: Aliased import: import c "header.h" as mylib
#[test]
fn c_import_alias() {
    let (ok, out) = check_c_import_output_as("mylib.h", "mylib",
        "func main() {\n    unsafe {\n        mylib.mylib_noop()\n    }\n    let p = mylib.Mylib_point(x: 1, y: 2)\n}\n");
    assert!(ok, "aliased import should type-check: {}", out);
}

// Error: header not found should produce clear error
#[test]
fn c_import_missing_header() {
    let (ok, output) = check_c_import_output("nonexistent.h", "func main() {}");
    assert!(!ok, "missing header should fail");
    assert!(output.contains("not found"), "should mention header not found: {}", output);
}

// BI5: a global variable and a static function aren't translated, and using
// one says which and why. A function-like macro is callable (PP4).
#[test]
fn c_import_skipped_names_say_why() {
    let (ok, out) = check_c_import_output("mylib.h", "func main() {\n    let m: i32 = c.MYLIB_MAX(1, 2)\n}");
    assert!(ok, "an arithmetic macro is callable: {}", out);
    let (ok, out) = check_c_import_output("mylib.h", "func main() {\n    let e = c.mylib_errno\n}");
    assert!(!ok);
    assert!(out.contains("C global variable"), "{}", out);
    let (ok, _) = check_c_import_output("mylib.h", "func main() {\n    unsafe {\n        c.mylib_internal_helper()\n    }\n}");
    assert!(!ok, "a static function has no symbol to call");
}

// BI1, BI4: `rask bindc` writes the translation, and `--check` compares.
#[test]
fn bindc_writes_and_checks() {
    let rask = rask_binary();
    let header_path = c_header_fixture("mylib.h");
    let out = Command::new(&rask).arg("bindc").arg(&header_path).output().expect("failed to run rask bindc");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(out.status.success(), "bindc should succeed: {}", String::from_utf8_lossy(&out.stderr));
    for want in [
        "func mylib_add(a: c_int, b: c_int) -> c_int",
        "func mylib_hash(data: *u8?, len: c_size) -> u32",
        "public struct Mylib_point {",
        "public union Mylib_value {",
        "extern \"C\" struct Mylib_ctx",
        "public const MYLIB_VERSION: c_int = 42",
        "public const MYLIB_ERR: Mylib_status = -1",
        "@c_macro(\"((a > b) ? a : b)\", header: ",
        "extern \"C\" func MYLIB_MAX(a: _, b: _) -> _",
    ] {
        assert!(stdout.contains(want), "missing `{}` in:\n{}", want, stdout);
    }

    // Written with `-o`: a header is named from where the file is, so the
    // file `--check` compares is the one `-o` writes there.
    let tmp = std::env::temp_dir().join(format!("rask_bindc_{}_{}.rk", std::process::id(), next_tmp_id()));
    let wrote = Command::new(&rask).arg("bindc").arg(&header_path).arg("-o").arg(&tmp).output().unwrap();
    assert!(wrote.status.success(), "{}", String::from_utf8_lossy(&wrote.stderr));
    let same = Command::new(&rask).arg("bindc").arg(&header_path).arg("--check").arg(&tmp).output().unwrap();
    assert!(same.status.success(), "{}", String::from_utf8_lossy(&same.stderr));
    let written = std::fs::read_to_string(&tmp).unwrap();
    std::fs::write(&tmp, written.replace("42", "43")).unwrap();
    let stale = Command::new(&rask).arg("bindc").arg(&header_path).arg("--check").arg(&tmp).output().unwrap();
    let _ = std::fs::remove_file(&tmp);
    assert!(!stale.status.success(), "a stale binding should fail --check");
}

// ─── Codegen regression tests ────────────────────────────────
//
// These pin down specific bugs exposed by `rask build projects/tiwaz`:
//
// - mutex_field_lock: `with self.field.lock() as v { ... }` on a Mutex
//   field must lower to a 2-arg Mutex_lock call. Before the fix, the
//   method-call form wasn't detected and Mutex_lock was emitted with
//   one arg, failing Cranelift verification.
//
// - ensure_continuation: cleanup_chain continuation blocks that are
//   also reached from normal Goto/Branch paths must stay in the
//   normal block_map. Before the fix, transitive closure of
//   cleanup_only swallowed shared blocks → "Target block not found".
//
// Both tests assert `rask compile` succeeds (no codegen error).
// Runtime execution is exercised via --interp; native execution is
// skipped when it segfaults for unrelated runtime-layout reasons.

#[test]
fn codegen_mutex_field_lock() {
    let (ok, output) = compile_only_succeeds("mutex_field_lock.rk");
    assert!(ok, "mutex field .lock() in with-block should codegen cleanly:\n{}", output);
}

#[test]
fn interp_mutex_field_lock() {
    let (stdout, code) = run_interp("mutex_field_lock.rk");
    assert_eq!(code, 0, "stdout: {}", stdout);
    assert_eq!(stdout, "42\n");
}

#[test]
fn codegen_ensure_continuation() {
    let (ok, output) = compile_only_succeeds("ensure_continuation.rk");
    assert!(ok, "ensure handler continuation should codegen cleanly:\n{}", output);
}

#[test]
fn interp_ensure_continuation() {
    let (stdout, code) = run_interp("ensure_continuation.rk");
    assert_eq!(code, 0, "stdout: {}", stdout);
    // run(true) hits `return counter` before ensure runs for cleanup → 0
    // run(false) increments counter to 1, ensure adds 10 → 11
    // Order of output may depend on ensure timing semantics; accept
    // either (0, 11) or (10, 11) depending on ensure-before-return rules.
    assert!(
        stdout == "0\n1\n" || stdout == "10\n11\n" || stdout == "0\n11\n",
        "unexpected output: {:?}", stdout
    );
}

// ─── Integer overflow semantics (type.overflow, issue #325) ──────
//
// Panic on overflow in all builds (OV1–OV4, SH1), identical on both
// backends. Panic fixtures must fail (nonzero exit) with a message; the
// boundary fixture must run cleanly with identical output on interp+native.

/// Boundary arithmetic that must NOT panic — same output on both backends.
const OVERFLOW_BOUNDARY_OUT: &str =
    "2147483646\n-2147483647\n2147395600\n1073741824\n9223372036854775807\n";

#[test]
fn overflow_boundary_interp() {
    let (stdout, _stderr, code) = run_capture("--interp", "overflow_boundary.rk");
    assert_eq!(code, 0, "boundary arithmetic must not panic on interp");
    assert_eq!(stdout, OVERFLOW_BOUNDARY_OUT);
}

#[test]
fn overflow_boundary_native() {
    let (stdout, _stderr, code) = run_capture("--native", "overflow_boundary.rk");
    assert_eq!(code, 0, "boundary arithmetic must not panic on native");
    assert_eq!(stdout, OVERFLOW_BOUNDARY_OUT);
}

/// Assert a fixture panics (nonzero exit) with `needle` in its output on both
/// backends — the core "panic on overflow in all builds" guarantee.
fn assert_panics_both(fixture: &str, needle: &str) {
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, fixture);
        assert_ne!(code, 0, "{} on {} should panic, got exit 0", fixture, mode);
        let combined = format!("{}{}", stdout, stderr);
        assert!(
            combined.contains(needle),
            "{} on {}: expected `{}` in output, got:\n{}",
            fixture, mode, needle, combined,
        );
    }
}

#[test]
fn rack_delete_lent_entry_panics() {
    assert_panics_both("rack_delete_lent_entry_panics.rk", "still borrowed in place");
}

#[test]
fn overflow_add_panics() {
    assert_panics_both("overflow_add.rk", "overflow");
}

#[test]
fn overflow_mul_panics() {
    assert_panics_both("overflow_mul.rk", "overflow");
}

#[test]
fn overflow_sub_panics() {
    // Unsigned subtraction below zero (OV1).
    assert_panics_both("overflow_sub.rk", "overflow");
}

#[test]
fn overflow_neg_panics() {
    // Negating signed MIN (OV1).
    assert_panics_both("overflow_neg.rk", "overflow");
}

#[test]
fn overflow_div_zero_panics() {
    // OV2: both backends now agree (native previously had no check).
    assert_panics_both("overflow_div_zero.rk", "by zero");
}

#[test]
fn overflow_div_min_panics() {
    // OV3: signed MIN / -1.
    assert_panics_both("overflow_div_min.rk", "overflow");
}

#[test]
fn overflow_shift_panics() {
    // SH1: shift amount exceeds bit width.
    assert_panics_both("overflow_shift.rk", "shift amount");
}

#[test]
fn overflow_roundtrip_panics() {
    // The u8's width survives storage in a Vec and retrieval — arithmetic on
    // the pulled-out value still overflows. Locks in self-describing IntKind.
    assert_panics_both("overflow_roundtrip.rk", "overflow");
}

#[test]
fn overflow_narrow_literal_is_compile_error() {
    // Both operands are bare literals, so the sum is known at the declared u8
    // width (#328) before anything runs: a compile error (type.overflow/CT1),
    // not a panic on first use.
    let (ok, out) = compile_only_succeeds("overflow_narrow_literal.rk");
    assert!(!ok, "`let x: u8 = 200 + 100` must not compile: {out}");
    assert!(out.contains("this arithmetic overflows `u8`: it comes to 300"), "{out}");
    assert!(out.contains("`u8` holds 0 through 255"), "{out}");
}

// The message names the type that overflowed and the range it holds, on both
// backends. Native used to print "integer overflow in addition" and nothing
// else, where the interpreter printed "integer overflow: 2147483647 + 1 exceeds
// i32 range [-2147483648, 2147483647]" for the same event — so a user who hit
// one natively had no way to tell which of the expression's widths ran out.
//
// The operand values stay interpreter-only: native's message is a static string
// picked at codegen, and the values aren't known until it runs. The type and its
// range are, and those are what the reader needs.
fn assert_names_type_and_range(fixture: &str, ty: &str, range: &str) {
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, _) = run_capture(mode, fixture);
        let combined = format!("{}{}", stdout, stderr);
        assert!(
            combined.contains(ty),
            "{} on {}: message should name `{}`, got:\n{}", fixture, mode, ty, combined,
        );
        assert!(
            combined.contains(range),
            "{} on {}: message should carry the range `{}`, got:\n{}",
            fixture, mode, range, combined,
        );
    }
}

#[test]
fn overflow_messages_name_the_type_and_its_range() {
    let i32_range = "[-2147483648, 2147483647]";
    assert_names_type_and_range("overflow_add.rk", "i32", i32_range);
    assert_names_type_and_range("overflow_mul.rk", "i32", i32_range);
    assert_names_type_and_range("overflow_neg.rk", "i32", i32_range);
    assert_names_type_and_range("overflow_div_min.rk", "i32", i32_range);
    // A narrower width, so a message hard-coded at i32 wouldn't pass.
    assert_names_type_and_range("overflow_sub.rk", "u8", "[0, 255]");
}

#[test]
fn a_shift_past_the_width_names_the_width() {
    // SH1's message is the bit width rather than a range.
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, _) = run_capture(mode, "overflow_shift.rk");
        let combined = format!("{}{}", stdout, stderr);
        assert!(
            combined.contains("i32 bit width (32)"),
            "{}: shift message should name the width, got:\n{}", mode, combined,
        );
    }
}

#[test]
fn comptime_overflow_is_compile_error() {
    // CT1: overflow during comptime evaluation fails compilation with a
    // diagnostic (routed through the normal diagnostic path, not swallowed).
    let (ok, output) = compile_only_succeeds("comptime_overflow.rk");
    assert!(!ok, "comptime overflow must fail compilation: {}", output);
    assert!(output.contains("overflow"), "should report overflow: {}", output);
}

#[test]
fn comptime_overflow_narrow_is_compile_error() {
    // Same CT1 guarantee, but at a width narrower than miri's old i64
    // fallback (u8's 200 + 100 fits fine at i64, so the old constant loader
    // never tripped the overflow check at all — #328).
    let (ok, output) = compile_only_succeeds("comptime_overflow_narrow.rk");
    assert!(!ok, "narrow-width comptime overflow must fail compilation: {}", output);
    assert!(output.contains("overflow"), "should report overflow: {}", output);
}

#[test]
fn comptime_div_zero_is_compile_error() {
    let (ok, output) = compile_only_succeeds("comptime_div_zero.rk");
    assert!(!ok, "comptime divide-by-zero must fail compilation: {}", output);
    assert!(output.contains("by zero"), "should report divide by zero: {}", output);
}

// ─── A comptime const that can't fold (#1072) ────────────────────
//
// `const X = comptime { … }` says the value is computed while compiling (CT2).
// When the block panics or runs past its budget there is no value and nothing
// to retry on, so it's a compile error — it used to run the block at startup
// instead and say nothing, which turned a compile error into a crash in the
// field. Overflow and divide-by-zero above were the only two that stopped the
// build; the rest of the spec's list (CT35, CT46, CT7, CT31, CT33) didn't.

#[test]
fn comptime_panic_is_compile_error() {
    let (ok, output) = compile_only_succeeds("comptime_panic.rk");
    assert!(!ok, "a comptime panic must fail compilation: {}", output);
    assert!(
        output.contains("seven is not allowed"),
        "the panic's own message is the thing worth printing: {}",
        output
    );
}

#[test]
fn comptime_branch_quota_is_compile_error() {
    let (ok, output) = compile_only_succeeds("comptime_quota.rk");
    assert!(!ok, "running past the branch quota must fail compilation: {}", output);
    assert!(
        output.contains("@comptime_quota"),
        "the message has to name the way out: {}",
        output
    );
}

#[test]
fn comptime_quota_annotation_raises_the_limit() {
    // The same 5,000-iteration loop, with `@comptime_quota(6000)` on the const.
    // The annotation existed only in the error message until now — nothing
    // parsed it, so the advice it gave was impossible to follow.
    let (output, code) = compile_and_run("comptime_quota_raised.rk");
    assert_eq!(code, 0, "should compile and run: {}", output);
    assert_eq!(output.trim(), "12497500", "got: {}", output);
}

/// An inline atomic load still says where it panicked. A load given a
/// release order in a variable goes to the runtime to panic, and the panic
/// names the load's line, not the last runtime call's (#1639).
#[test]
fn an_atomic_order_panic_names_its_own_line() {
    for mode in ["--native", "--interp"] {
        let (stdout, stderr, code) = run_capture(mode, "atomic_bad_order_line.rk");
        assert_eq!(code, 101, "{mode}: {stderr}");
        assert_eq!(stdout, "3\n", "{mode}");
        assert!(stderr.contains("atomic_bad_order_line.rk:10: a load can't be Release"), "{mode}: {stderr}");
    }
}

#[test]
fn atomic_payload_wider_than_a_word_is_rejected() {
    // GA2. Three `i32` fields are twelve bytes — there is no single instruction
    // behind that, and an atomic that silently took a lock would be the one
    // thing `Atomic` promises not to be.
    let (ok, output) = compile_only_succeeds("atomic_wide_payload.rk");
    assert!(!ok, "a payload wider than a word must be rejected: {}", output);
    assert!(
        output.contains("one machine word"),
        "the message has to say what the rule is: {}",
        output
    );
}

#[test]
fn a_two_word_sized_payload_fits_an_atomic() {
    // The other half of GA2, and the case the rule used to get wrong: two `i32`
    // fields are eight bytes, which is one machine word. `Atomic<Slot>` over
    // `{ index, generation }` is mem.atomics' own example and it was a compile
    // error, because the rule counted fields times eight rather than reading
    // the width (#1083).
    let (output, code) = compile_and_run("atomic_word_payload.rk");
    assert_eq!(code, 0, "should compile and run: {}", output);
    assert_eq!(output.trim(), "1 2\n7 9", "got: {}", output);
}

#[test]
fn a_padded_atomic_payload_is_rejected() {
    // GA2 excludes padding and GA4 says why: `compare_exchange` compares raw
    // bytes, so two logically equal values whose padding differs would fail CAS
    // for no reason the author can see. `{ a: i8, b: i32 }` is five bytes of
    // data in an eight-byte layout.
    let (ok, output) = compile_only_succeeds("atomic_padded_payload.rk");
    assert!(!ok, "a padded payload must be rejected: {}", output);
    assert!(
        output.contains("padding"),
        "the message has to name padding as the reason: {}",
        output
    );
}

#[test]
fn comptime_todo_is_a_compile_error() {
    // A `comptime` value is computed while compiling or not at all (CT69), and
    // `todo()` has no value to give. It used to fall back to run time (#1552).
    let (ok, output) = compile_only_succeeds("comptime_todo.rk");
    assert!(!ok, "a comptime `todo()` must fail compilation: {}", output);
    assert!(output.contains("E0383") && output.contains("write the table"), "{}", output);
    assert!(output.contains("the `comptime` block reached `todo(\"write the table\")`"), "{}", output);
}

#[test]
fn comptime_todo_in_a_function_names_it_and_points_at_it() {
    // #1970: "not yet implemented at comptime: no message", with the arrow on
    // the `comptime` block and nothing about the function that holds the
    // `todo()`.
    let (ok, output) = compile_only_succeeds("comptime_todo_in_function.rk");
    assert!(!ok, "{}", output);
    assert!(output.contains("`is_prime` reached `todo(\"write is_prime\")`"), "{}", output);
    assert!(!output.contains("no message"), "{}", output);
    // The `todo()` itself, and the call inside `count_primes` that got there.
    assert!(output.contains("6 |     todo(\"write is_prime\")"), "{}", output);
    assert!(output.contains("is_prime(n)") && output.contains("`is_prime` is called here"), "{}", output);
    assert!(output.contains("computed here"), "{}", output);
}

// ─── Panic semantics: ensure × panic (ctrl.panic, issue #299) ────
//
// Step 1 of task 1.5 covers the interpreter (issues #289/#290/#291). Native
// codegen still doesn't run ensures on panic, so these assert `--interp` only;
// the native side lands with step 2.

#[test]
fn panic_ensure_e2_runs_remaining() {
    // E2: a panic in one ensure doesn't skip the others. LIFO gives C, then the
    // panicking ensure, then A — A must still print despite the panic. Both
    // backends now run ensures on panic (native via the reified hook).
    for mode in ["--interp", "--native"] {
        let (stdout, _stderr, code) = run_capture(mode, "panic_ensure_e2.rk");
        assert_eq!(code, 101, "{}: panic should exit 101 (P4)", mode);
        // stdout carries body + the two non-panicking ensures (C then A). "boom"
        // itself goes to stderr as the task panic.
        assert!(stdout.contains("body") && stdout.contains("C") && stdout.contains("A"),
            "{}: remaining ensures must run after a panicking one (E2): {:?}", mode, stdout);
    }
}

#[test]
fn panic_ensure_e3_first_panic_wins() {
    // E3: the body's "primary" panic wins; the ensure's "secondary" panic during
    // unwind is contained + reported to stderr; the other ensure still runs.
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "panic_ensure_e3.rk");
        assert_eq!(code, 101, "{}: panic should exit 101 (P4)", mode);
        assert!(stdout.contains("cleanup"), "{}: the non-panicking ensure must still run (E2): {:?}", mode, stdout);
        assert!(stderr.contains("primary"), "{}: primary panic wins: {}", mode, stderr);
        assert!(stderr.contains("secondary panic during unwind"),
            "{}: secondary panic should be reported to stderr: {}", mode, stderr);
    }
}

// E3 used to cover a runtime guard tripping at scope exit mid-unwind too. Its
// last trigger was a pool still holding a resource; with pools gone, every
// unconsumed linear value is a compile error, so the guard and that half of
// the rule were deleted (rask-lang/rask#1296). A guard that comes back needs
// its unwind behaviour specified and tested here. The interpreter's
// RASK_RUNTIME_CHECKS leak check isn't one: it skips a scope a panic is
// unwinding (rask-interp `resource::tests`).

#[test]
fn panic_detached_task_reports_to_stderr() {
    // O4, issue #298: detach() doesn't hide a panic — it prints to stderr and
    // the process keeps running. Interp only; the compiled runtime's O4 fix
    // is covered separately in the C runtime (thread.c/green.c).
    let (stdout, stderr, code) = run_capture("--interp", "panic_detached_task_stderr.rk");
    assert_eq!(code, 0, "a detached task's panic must not kill the process: {}", stderr);
    assert_eq!(stdout, "done\n");
    assert!(stderr.contains("boom"), "the detached panic must reach stderr: {}", stderr);
}

#[test]
fn deref_of_a_heap_box_is_a_safe_borrow() {
    // #737: `*x` was classified as a raw-pointer dereference by syntax alone,
    // so `(*p).x` on a heap box needed an `unsafe` block — which made heap.md's
    // own examples uncompilable. mem.heap/HP3 says it's an ordinary borrow.
    // Neither backend could evaluate it either: the interpreter had no Deref
    // arm, and native emitted a real load and segfaulted.
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "heap_deref.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(
            stdout,
            "read 1 2\nafter write 10\nstill owned 10 2\n",
            "{}: read, write, and still-owned all through `*p`: {:?}", mode, stdout,
        );
    }
}

#[test]
fn channel_element_type_reaches_the_receiving_end() {
    // #717: a channel created without an explicit element type gave its Sender
    // and Receiver empty type-argument lists, so nothing linked the two ends.
    // Every method call on either end then invented its own fresh variable, and
    // what `send` learned could never reach `receive` — the result stayed an
    // unresolved `T or string` and lowering had no enum to match on.
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "channel_elem_inferred.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, "done hello\nfailed 7\n", "{}: {:?}", mode, stdout);
    }
}

#[test]
fn unqualified_variant_takes_its_own_enums_tag() {
    // #752: an unqualified arm resolved its tag by scanning every declared enum
    // for the name, so a user enum with an `Io` variant picked up IoError's tag
    // 6. The switch keyed an arm the enum has no tag for, nothing matched, and
    // the match fell through to `unreachable` — SIGILL.
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "variant_name_shared_with_stdlib.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(
            stdout,
            "caught: inner\ncaught: not found\ncaught: I/O error: inner\n",
            "{}: every arm reaches its own variant: {:?}", mode, stdout,
        );
    }
}

#[test]
fn threadpool_runs_every_job_exactly_once() {
    // #686: ThreadPool.spawn was pthread_create per job — `workers: 4` was
    // accepted and ignored, so 800 jobs meant 800 threads. With a real pool the
    // observable guarantee is that every job still runs exactly once: 800 joins
    // and the sum 0+1+...+799.
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "threadpool_bounded.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert!(stdout.contains("count 800"), "{}: every job joined: {:?}", mode, stdout);
        assert!(stdout.contains("total 319600"), "{}: each job ran once: {:?}", mode, stdout);
    }
}

#[test]
fn one_println_call_lands_whole_on_both_backends() {
    // #704: a print/println call is several writes — the text, then the newline
    // — so two threads used to splice mid-line ("line 0 from thread 2line 194
    // from thread 1"). Both backends now emit one call as one unit.
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "print_line_atomic.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(lines.len(), 1200, "{}: every line accounted for", mode);
        let torn: Vec<&&str> = lines.iter()
            .filter(|l| {
                let mut parts = l.split(' ');
                parts.next() != Some("line")
                    || parts.next().is_none_or(|n| n.parse::<u32>().is_err())
                    || parts.next() != Some("from")
                    || parts.next() != Some("thread")
                    || parts.next().is_none_or(|n| !matches!(n, "1" | "2" | "3" | "4"))
                    || parts.next().is_some()
            })
            .collect();
        assert!(torn.is_empty(), "{}: {} torn lines, first: {:?}", mode, torn.len(), torn.first());
    }
}

#[test]
fn thread_join_reports_value_and_panic_on_both_backends() {
    // #677/#683: native join() used to fold the value and the outcome into one
    // number — every success reported 0, a task returning -1 looked like a
    // panic, and a real panic came back as an Err whose payload was the -1
    // itself, so matching JoinError.Panicked dereferenced it.
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "thread_join_outcome.rk");
        assert_eq!(code, 0, "{}: joining a panicked task must not kill the joiner: {}", mode, stderr);
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(lines.first(), Some(&"value 42"), "{}: join hands back the task's value: {:?}", mode, stdout);
        assert_eq!(lines.get(1), Some(&"value -1"), "{}: -1 is a value, not a failure: {:?}", mode, stdout);
        // Both backends word it the same now (#748): the stored message is
        // `file:line: msg`, with no reporter prefix baked in — `panic: ` belongs
        // at print time, not in a string user code prints itself. The path is
        // relative to the runner's cwd, so match the tail.
        let panicked = lines.get(2).copied().unwrap_or_default();
        assert!(panicked.starts_with("panicked ") && panicked.ends_with("thread_join_outcome.rk:24: boom"),
            "{}: a panicked task joins as JoinError.Panicked carrying file:line and its message: {:?}", mode, stdout);
        assert_eq!(lines.get(3), Some(&"still alive"), "{}: execution continues: {:?}", mode, stdout);
    }
}

#[test]
fn string_hash_is_the_same_number_every_run_on_both_backends() {
    // #744: native mixed the Map's per-process seed into the FNV accumulator,
    // and `string.hash()` is built on that same function — so the public method
    // answered a different number every run, and a different one again from the
    // interpreter. `.hash()` on a value should be as stable as `==` on it.
    let (interp, stderr, code) = run_capture("--interp", "string_hash_stable.rk");
    assert_eq!(code, 0, "interp: {}", stderr);

    for attempt in 0..3 {
        let (native, stderr, code) = run_capture("--native", "string_hash_stable.rk");
        assert_eq!(code, 0, "native: {}", stderr);
        assert_eq!(
            native, interp,
            "run {attempt}: native must agree with the interpreter, and with itself",
        );
    }
    assert_eq!(interp.lines().count(), 3, "three hashes: {:?}", interp);
}

#[test]
fn map_iteration_order_still_varies_between_runs() {
    // determinism/D7. The seed moved out of the hash function and into bucket
    // placement for #744 — this is the property that move must not cost. Eight
    // keys is 8! orders, so runs agreeing by chance isn't a real risk.
    for mode in ["--interp", "--native"] {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..5 {
            let (stdout, stderr, code) = run_capture(mode, "map_order_varies.rk");
            assert_eq!(code, 0, "{}: {}", mode, stderr);
            assert_eq!(
                stdout.split_whitespace().count(), 8,
                "{}: every entry is iterated exactly once: {:?}", mode, stdout,
            );
            seen.insert(stdout);
        }
        assert!(
            seen.len() > 1,
            "{}: five runs gave one order — the seed stopped reaching iteration order", mode,
        );
    }
}

#[test]
fn panic_ensure_runs_on_native_with_captured_receiver() {
    // U1 on native: an ensure calling a method on a captured receiver runs during
    // unwind, and the by-reference capture sees the pre-panic mutation (42, not 1).
    for mode in ["--interp", "--native"] {
        let (stdout, _stderr, code) = run_capture(mode, "panic_ensure_capture.rk");
        assert_eq!(code, 101, "{}: panic should exit 101", mode);
        assert_eq!(stdout, "42\n", "{}: ensure runs on panic and sees the live receiver", mode);
    }
}

// ctrl.panic/U1 — the three body shapes native used to skip entirely (#299).
//
// The panic hook is a reified thunk over the ensure body. Anything the thunk
// couldn't be built for stayed inline-only, and inline cleanup is exactly what
// a panic jumps past — so the ensure silently didn't run. All three build now.

#[test]
fn panic_ensure_multi_statement_body_runs() {
    // A body of more than one statement, lowered into the thunk the same way the
    // inline cleanup lowers it. The captured receiver still shows the pre-panic
    // write (42, not 1).
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "panic_ensure_multi_stmt.rk");
        assert_eq!(code, 101, "{}: panic should exit 101; stderr: {}", mode, stderr);
        assert_eq!(
            stdout, "closing\n42\nclosed\n",
            "{}: every statement of the ensure body runs on unwind", mode,
        );
    }
}

#[test]
fn panic_ensure_catch_handler_runs() {
    // ER2 × U1: the cleanup fails during unwind and its `catch` handler runs,
    // naming the error. `e.message()` is the part that needed the binding to have
    // a type at all — the handler param used to reach MIR as a free variable.
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "panic_ensure_catch_handler.rk");
        assert_eq!(code, 101, "{}: panic should exit 101; stderr: {}", mode, stderr);
        assert_eq!(
            stdout, "closing\ndevice gone\n",
            "{}: the ensure and its error handler both run on unwind", mode,
        );
    }
}

#[test]
fn panic_ensure_scalar_snapshot_runs() {
    // A scalar read by the cleanup. `let` binds once, so the value the hook
    // captured when the ensure was scheduled is the value the cleanup would read
    // during unwind — snapshotting it is exact, not approximate.
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "panic_ensure_scalar_snapshot.rk");
        assert_eq!(code, 101, "{}: panic should exit 101; stderr: {}", mode, stderr);
        assert_eq!(
            stdout, "body\n7\n",
            "{}: an ensure reading a `let` scalar runs on unwind", mode,
        );
    }
}

/// #1011: an ensure reading a scalar the function writes *again* runs on unwind,
/// and reads the value at the moment of the panic.
///
/// The `let` case above is exact by construction — the value never changes, so a
/// snapshot taken when the ensure was scheduled is the live one. A `mut` has no
/// such guarantee, and native used to leave the ensure inline-only rather than
/// print a stale number, which meant it didn't run on a panic at all.
///
/// A name like that gets a one-word stack cell now, so there is an address for
/// the hook to capture. The float is here because a cell is eight bytes whatever
/// it holds, and the load has to come back in the right register class.
#[test]
fn panic_ensure_reassigned_scalar_reads_the_live_value() {
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "panic_ensure_scalar_cell.rk");
        assert_eq!(code, 101, "{}: panic should exit 101; stderr: {}", mode, stderr);
        assert_eq!(
            stdout, "body\nn=42 total=1.25\n",
            "{}: the cleanup reads the values as they were when it panicked", mode,
        );
    }
}

#[test]
fn try_inside_ensure_is_rejected() {
    // ctrl.ensure/ER4 + ER3: cleanup has no caller, so `try` has nowhere to
    // propagate. Both positions are rejected at check time (E0847) instead of
    // type-checking clean and then failing native MIR lowering with an internal
    // message about a type it couldn't work out.
    let (failed, output) = compile_error_output("ensure_try_rejected.rk");
    assert!(failed, "`try` in an ensure body must be a compile error:\n{}", output);
    assert!(output.contains("E0847"), "expected E0847, got:\n{}", output);
    assert!(
        output.contains("inside an `ensure` body"),
        "ER4 position should be named:\n{}", output,
    );
    assert!(
        output.contains("in an `ensure` error handler"),
        "ER3 position should be named:\n{}", output,
    );
    // Four `try`s, four diagnostics. Counting rather than just checking for the
    // code: the scan reached the plain body and the handler but had no arm for
    // `break` and never looked at a match guard, so two of these compiled clean
    // and blew up in codegen. A `contains` still passes with that hole in it.
    assert_eq!(
        output.matches("error[E0847]").count(), 4,
        "every `try` in cleanup should be reported, including in `break` and in a match guard:\n{}",
        output,
    );
}

#[test]
fn ensure_handler_binds_a_binding_bodys_error() {
    // ctrl.ensure/ER2: the handler's parameter takes its type from what the
    // body's last statement produced, and only bare expressions counted — so a
    // body ending in `let n = close()` left `e` untyped and died in MIR
    // lowering. The interpreter skipped the handler outright for the same shape.
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "panic_ensure_binding_handler.rk");
        assert_eq!(code, 0, "{}: stderr: {}", mode, stderr);
        assert_eq!(
            stdout, "body done\nmut: device gone\nlet: device gone\n",
            "{}: both binding forms should reach the handler, LIFO", mode,
        );
    }
}

#[test]
fn panic_in_a_lock_closure_releases_the_lock() {
    // ctrl.panic/U3–U4 + LK1: `try_write(|v| …)` takes the lock, calls the
    // closure, then unlocks — and a panic longjmps over that unlock. Nothing
    // had registered the lock, so the unwind had nothing to release and the
    // next acquirer blocked forever. The `with` case beside it is the blocking
    // form, which the closure spelling used to stand in for (E0900).
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "panic_closure_releases_lock.rk");
        assert_eq!(code, 0, "{}: the survivor keeps running; stderr: {}", mode, stderr);
        assert_eq!(
            stdout,
            "write panicked\ntry_write panicked\nblocking lock free\nnon-blocking lock free\n",
            "{}: both the with block and the closure hand the lock back", mode,
        );
    }
}

// A link or a `Local` box can't reach another task, however the task block
// gets hold of it (#1356). Named in the block, the checker rejects it. Inside
// a closure value the block captures — one returned from a function, or read
// out of a field — the block shows nothing, so the closure carries a flag and
// the spawn refuses a flagged capture when it starts the task.
#[test]
fn a_task_bound_closure_is_refused_at_spawn() {
    // The report names the spawn's own line. Natively `spawn` didn't record a
    // location, so the report named whatever line last had: none at all, or
    // an earlier spawn that succeeded.
    for (fixture, line) in [
        ("spawn_returned_closure_with_link.rk", 23),
        ("spawn_field_closure_with_local_box.rk", 20),
        ("spawn_field_closure_with_local_value.rk", 25),
    ] {
        for mode in ["--interp", "--native"] {
            let (stdout, stderr, code) = run_capture(mode, fixture);
            assert_ne!(code, 0, "{mode} {fixture}: the spawn has to fail; stdout: {stdout}");
            assert!(stdout.starts_with("before"), "{mode} {fixture}: {stdout}");
            assert!(
                stderr.contains("this task would hold a link, a `Local` box or a `@local` value"),
                "{mode} {fixture}: {stderr}",
            );
            assert!(stderr.contains(&format!("{fixture}:{line}:")), "{mode} {fixture}: {stderr}");
        }
    }
    // And one that captured only plain values still crosses.
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "spawn_returned_closure_that_may_cross.rk");
        assert_eq!(code, 0, "{mode}: {stderr}");
        assert_eq!(stdout, "15\n", "{mode}");
    }
    // A closure in a generic body captures a `T`, so it's decided per
    // instantiation: `keep<i64>`'s crosses, `keep<Link<Node>>`'s doesn't.
    for (fixture, line) in [("spawn_generic_closure_with_link.rk", 27)] {
        for mode in ["--interp", "--native"] {
            let (stdout, stderr, code) = run_capture(mode, fixture);
            assert_ne!(code, 0, "{mode} {fixture}: the link spawn has to fail; stdout: {stdout}");
            assert_eq!(stdout, "1\nbefore\n", "{mode} {fixture}");
            assert!(
                stderr.contains("this task would hold a link, a `Local` box or a `@local` value"),
                "{mode} {fixture}: {stderr}",
            );
            assert!(stderr.contains(&format!("{fixture}:{line}:")), "{mode} {fixture}: {stderr}");
        }
    }
    // A task block written in the generic body itself is checked in each
    // built copy, so `keep<Link<Node>>`'s is refused before anything runs.
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "spawn_generic_block_with_link.rk");
        assert_ne!(code, 0, "{mode}: the link spawn has to be refused; stdout: {stdout}");
        assert!(stderr.contains("E0901") && stderr.contains("`x` holds a link"), "{mode}: {stderr}");
        assert!(stderr.contains("spawn_generic_block_with_link.rk:14:"), "{mode}: {stderr}");
    }
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "spawn_generic_closure_that_may_cross.rk");
        assert_eq!(code, 0, "{mode}: {stderr}");
        assert_eq!(stdout, "1\n", "{mode}");
    }
    // The type decides, not the value: an empty `Vec<Link<Node>>` and a `none`
    // `Link<Node>?` hold no link and still may not cross. The interpreter used
    // to look at the value and let both through (#1382). `none_link` reaches
    // `keep` through another generic function, and `method_closure` binds `T`
    // from the receiver's type. The two `header` fixtures bind it from an
    // `extend` header that takes the receiver's argument apart, and the two
    // `fn_value` ones pass a generic function as a value, so its type arguments
    // come from where it was named, not from the call that runs it.
    for (file, line) in [
        ("spawn_generic_closure_empty_vec.rk", 25),
        ("spawn_generic_closure_none_link.rk", 31),
        ("spawn_generic_method_closure.rk", 36),
        ("spawn_generic_tuple_header_closure.rk", 36),
        ("spawn_generic_nested_header_closure.rk", 35),
        ("spawn_generic_fn_value_apply.rk", 31),
    ] {
        for mode in ["--interp", "--native"] {
            let (stdout, stderr, code) = run_capture(mode, file);
            assert_ne!(code, 0, "{mode} {file}: the spawn has to fail; stdout: {stdout}");
            assert_eq!(stdout, "1\nbefore\n", "{mode} {file}");
            assert!(
                stderr.contains("this task would hold a link, a `Local` box or a `@local` value"),
                "{mode} {file}: {stderr}",
            );
            assert!(stderr.contains(&format!("{file}:{line}:")), "{mode} {file}: {stderr}");
        }
    }
    // `Vec.map` runs `launch` at `Vec<Link<Node>>`, an instance the compiler
    // checks like any other, so the closure carrying `x` is refused before
    // anything runs.
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "spawn_generic_fn_value_map.rk");
        assert_ne!(code, 0, "{mode}: stdout: {stdout}");
        assert!(stderr.contains("E0901") && stderr.contains("`x` holds a link"), "{mode}: {stderr}");
        assert!(stderr.contains("spawn_generic_fn_value_map.rk:13:"), "{mode}: {stderr}");
    }
}

// A real deadlock is reported instead of hanging (#1354). Every task is parked
// and the scope's thread is waiting in `join`, so nothing can move again; the
// scheduler says which task waits on what and ends the process. Native only:
// the interpreter runs a task per OS thread and has no scheduler to ask.
#[test]
fn a_deadlock_is_reported() {
    let rask = rask_binary();
    let out = Command::new("timeout")
        .arg("60")
        .arg(&rask)
        .args(["run", "--native"])
        .arg(fixture("deadlock_is_reported.rk"))
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(101), "should exit 101, not hang (124); stderr: {}", stderr);
    assert!(
        stderr.contains("deadlock: every task is waiting and nothing can wake one"),
        "stderr: {}", stderr,
    );
    assert_eq!(
        stderr.matches("waiting on channel receive").count(), 2,
        "both tasks named with their wait; stderr: {}", stderr,
    );
    assert!(stderr.contains("waiting on join"), "the scope's thread too; stderr: {}", stderr);
}

// A panic between a borrowing task's spawn and its join cancels the task before
// waiting for it (conc.async/B5, CN3). The task is parked on a receive the dying
// frame never sends to; the unwind used to wait on it forever, which the
// scheduler then reported as a deadlock (#2410).
#[test]
fn a_panic_cancels_the_borrowing_task_it_waits_for() {
    for mode in ["--interp", "--native"] {
        let out = Command::new("timeout")
            .arg("60")
            .arg(rask_binary())
            .args(["run", mode])
            .arg(fixture("panic_cancels_borrowing_task.rk"))
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .output()
            .expect("failed to run rask");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(101), "{mode}: the panic's exit, not a hang; stderr: {stderr}");
        assert!(!stderr.contains("deadlock"), "{mode}: stderr: {stderr}");
        assert!(stderr.contains("before the send"), "{mode}: stderr: {stderr}");
        assert_eq!(stdout, "unwound\n", "{mode}: the unwind reaches the ensure");
    }
}

// A cancelled task's join hands the cancel on to the task it joins, and so on
// down (conc.async/CN6). The outer task below is parked joining an inner one
// that waits on a receive nobody sends to. The cancel used to stop at the
// outer task's join, and the scheduler reported a deadlock (#2414).
#[test]
fn a_cancel_reaches_the_task_being_joined() {
    for mode in ["--interp", "--native"] {
        let out = Command::new("timeout")
            .arg("60")
            .arg(rask_binary())
            .args(["run", mode])
            .arg(fixture("panic_cancels_nested_borrowing_task.rk"))
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .output()
            .expect("failed to run rask");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(101), "{mode}: the panic's exit, not a hang; stderr: {stderr}");
        assert!(!stderr.contains("deadlock"), "{mode}: stderr: {stderr}");
        assert!(stderr.contains("before the send"), "{mode}: stderr: {stderr}");
        assert_eq!(stdout, "unwound\n", "{mode}: the unwind reaches the ensure");

        let out = Command::new("timeout")
            .arg("60")
            .arg(rask_binary())
            .args(["run", mode])
            .arg(fixture("cancel_reaches_nested_borrowing_task.rk"))
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .output()
            .expect("failed to run rask");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{mode}: stderr: {stderr}");
        assert_eq!(stdout, "-1\n", "{mode}: the inner receive was cancelled; stderr: {stderr}");

        let out = Command::new("timeout")
            .arg("60")
            .arg(rask_binary())
            .args(["run", mode])
            .arg(fixture("cancel_reaches_joined_handles.rk"))
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .output()
            .expect("failed to run rask");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{mode}: stderr: {stderr}");
        assert_eq!(stdout, "-3\n", "{mode}: every joined task's sleep was cancelled; stderr: {stderr}");
    }
}

// ctrl.panic/U3, U4, LK1–LK3: the locks a dying task holds get released.
//
// Codegen emits the acquire and the release around a `with` block, but only the
// release is inline — so a panic in the middle jumped past it and the lock stayed
// held for the rest of the process. Each acquire registers its release with the
// runtime now, and the panic path drains what's left before running any ensure.
// Both of these hung with no output on native before that.

#[test]
fn panic_inside_with_releases_the_lock() {
    // The ensure running during unwind reads the same box. It has to be able to
    // take the lock (U3), and it sees the pre-panic write (U2).
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "panic_releases_lock.rk");
        assert_eq!(code, 101, "{}: panic should exit 101; stderr: {}", mode, stderr);
        assert_eq!(
            stdout, "90\n0\n",
            "{}: the ensure must acquire the released lock and see the write", mode,
        );
    }
}

#[test]
fn panicked_task_hands_on_its_lock() {
    // LK1/LK2/O3: the next acquirer gets the lock and the last-written state —
    // no poisoning, no rollback. O1: the death arrives as JoinError.Panicked.
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "panic_task_releases_lock.rk");
        assert_eq!(code, 0, "{}: the survivor keeps running; stderr: {}", mode, stderr);
        assert_eq!(
            stdout, "panicked\n99\n",
            "{}: join reports the panic and the lock is free with the last write", mode,
        );
    }
}

#[test]
fn exit_skips_every_ensure() {
    // P5/EX3: exit is not a panic. No unwind, no cleanup, at any depth.
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "exit_skips_ensures.rk");
        assert_eq!(code, 5, "{}: os.exit(5) sets the status; stderr: {}", mode, stderr);
        assert_eq!(
            stdout, "start\n",
            "{}: no ensure may run on the exit path", mode,
        );
    }
}

// ─── Panic messages agree across backends (ctrl.panic/F1, F3, PD3) ───
//
// F3: a panic message is a deterministic function of the failing operation's
// operands. PD3 makes it part of the replay contract, and #748 made both
// backends store the same string for `JoinError.Panicked(msg)` — so a program
// that reads the message reads the same one either way.
//
// Nothing compared them until this test. Eight of sixteen sources disagreed:
// native's checked-arithmetic messages named the operation and dropped the
// operands ("addition exceeds i32 range" where the interpreter said
// "2147483647 + 1 exceeds i32 range"), and two messages named `unwrap`, a
// method Rask doesn't have.

/// Every panic source worth pinning, with the message both backends must print.
const PANIC_MESSAGES: &[(&str, &str)] = &[
    ("add.rk", "integer overflow: 2147483647 + 1 exceeds i32 range [-2147483648, 2147483647]"),
    ("sub_unsigned.rk", "integer overflow: 0 - 1 exceeds u8 range [0, 255]"),
    ("mul.rk", "integer overflow: 300 * 300 exceeds i16 range [-32768, 32767]"),
    ("div_zero.rk", "division by zero"),
    ("div_min_by_neg_one.rk",
     "integer overflow: -2147483648 / -1 exceeds i32 range [-2147483648, 2147483647]"),
    ("shift_past_width.rk", "shift amount 40 exceeds i32 bit width (32)"),
    ("wide_add.rk",
     "integer overflow: 170141183460469231731687303715884105727 + 1 exceeds i128 range \
[-170141183460469231731687303715884105728, 170141183460469231731687303715884105727]"),
    ("wide_mul.rk",
     "integer overflow: 170141183460469231731687303715884105727 * 2 exceeds i128 range \
[-170141183460469231731687303715884105728, 170141183460469231731687303715884105727]"),
    ("wide_unsigned_sub.rk",
     "integer overflow: 0 - 1 exceeds u128 range [0, 340282366920938463463374607431768211455]"),
    ("index_past_end.rk", "index out of bounds: index is 5 but length is 1"),
    ("wide_index_vec.rk", "index out of bounds: index is 18446744073709551617, past any length"),
    ("wide_index_array.rk", "index out of bounds: index is 9223372036854775808, past any length"),
    ("view_index_past_end.rk", "index out of bounds: index is 5 but length is 2"),
    ("view_cut_past_end.rk", "range out of bounds: 1..7 of length 3"),
    ("view_cut_through_past_end.rk", "index out of bounds: index is 3 but length is 3"),
    ("view_mutate_args_overlap.rk", "an array passed as `mutate` overlaps another array in the same call: they share 2 elements"),
    ("view_mutate_read_overlap.rk", "an array passed as `mutate` overlaps another array in the same call: they share 4 elements"),
    ("view_mutate_bound_changes.rk", "an array passed as `mutate` overlaps another array in the same call: they share 2 elements"),
    ("view_with_cuts_overlap.rk", "two `with` bindings reach overlapping parts of one array: they share 2 elements"),
    ("view_with_shadowed_bound.rk", "two `with` bindings reach overlapping parts of one array: they share 3 elements"),
    ("view_with_element_in_cut.rk", "two `with` bindings reach overlapping parts of one array: they share 1 element"),
    ("rack_delete_all_foreign_link.rk", "delete_all: a link doesn't name a node in this rack [mem.racks/RK25]"),
    ("map_key_missing.rk", "key not found in map"),
    ("map_key_missing_mutate.rk", "key not found in map"),
    ("force_absent.rk", "! on a value that was absent"),
    // ER15: `!` panics *using* the error's `message()`. Both backends reach
    // for it now — the pinned text changed together, which is the point of
    // this test (#1009).
    ("force_error.rk", "! on a value that was an error: no route"),
    // ER15's other half: an explicit message replaces both of the above. Native
    // dropped the string at parse and printed neither it nor the error's own
    // `message()` (#1257).
    ("force_with_message.rk", "could not reach the service"),
    ("force_with_interpolated_message.rk", "PORT for billing must be a number, got 'eighty'"),
    ("explicit.rk", "hand written"),
    ("not_implemented.rk", "not yet implemented"),
    ("unreachable_reached.rk", "entered unreachable code"),
];

/// The message out of a panicking run, with each backend's framing stripped.
///
/// Native prints `panic at <file>:<line>: <message>`; the interpreter prints a
/// full diagnostic whose header is `error[R00xx]: <message>` (with `panic: ` in
/// front for an explicit `panic()`). What has to match is what's left.
fn panic_message(mode: &str, fixture: &str) -> String {
    let (stdout, stderr, code) = run_capture(mode, &format!("panic_msgs/{}", fixture));
    assert_eq!(
        code, 101,
        "{} {}: a panic exits 101 (P4); stdout: {:?} stderr: {:?}",
        mode, fixture, stdout, stderr
    );
    for line in stderr.lines() {
        let line = line.trim_end();
        if let Some(rest) = line.strip_prefix("panic at ") {
            // `<file>:<line>: <message>` — the message is after the second colon.
            if let Some(pos) = rest.find(": ") {
                return rest[pos + 2..].to_string();
            }
        }
        // No location: the panic came from a stdlib body, which has no file
        // to name (#2880).
        if let Some(rest) = line.strip_prefix("panic: ") {
            return rest.to_string();
        }
        if let Some(rest) = line.strip_prefix("error[R") {
            if let Some(pos) = rest.find("]: ") {
                let msg = &rest[pos + 3..];
                return msg.strip_prefix("panic: ").unwrap_or(msg).to_string();
            }
        }
    }
    panic!("{} {}: no panic line in stderr: {:?}", mode, fixture, stderr);
}

#[test]
fn panic_messages_are_the_same_on_both_backends() {
    let mut wrong: Vec<String> = Vec::new();
    for (fixture, expected) in PANIC_MESSAGES {
        for mode in ["--interp", "--native"] {
            let got = panic_message(mode, fixture);
            if got != *expected {
                wrong.push(format!(
                    "  {} {}\n    expected: {}\n    got:      {}",
                    mode, fixture, expected, got
                ));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} panic message(s) don't match what the spec pins (ctrl.panic/F3):\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

// ─── Staged access (conc.sync/ST1–ST4) ───────────────────────────
//
// `with box.staged() as v { … }` binds a working copy under the exclusive lock,
// commits it as one move on any non-panic exit, and discards it on unwind. The
// commit half is `tests/suite/t_month_staged.rk`, where the differential harness
// gates it on both backends; the discard needs a program that panics, so it
// lives here.

#[test]
fn staged_discards_its_copy_on_panic() {
    // ST3: a panic between the two writes commits nothing. The ensure runs
    // during unwind, takes the same lock, and must see the last committed state.
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "staged_discards_on_panic.rk");
        assert_eq!(code, 101, "{}: panic should exit 101; stderr: {}", mode, stderr);
        assert_eq!(
            stdout, "100 0\n",
            "{}: nothing may commit out of a staged block that panicked", mode,
        );
    }
}

#[test]
fn plain_write_keeps_the_partial_update_on_panic() {
    // The contrast conc.sync draws, and the reason staged exists: without it the
    // survivor sees the torn state (LK3, U2). One word apart from the fixture
    // above — if these two ever agree, one of them is broken.
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "unstaged_keeps_partial_write.rk");
        assert_eq!(code, 101, "{}: panic should exit 101; stderr: {}", mode, stderr);
        assert_eq!(
            stdout, "90 0\n",
            "{}: a plain `write` keeps whatever landed before the panic", mode,
        );
    }
}

/// mem.ownership/D2: `discard` on a Copy type frees nothing.
///
/// The variant, the message and the code W0303 were all written and nothing
/// ever constructed them — a dead error path holding a live number (#992).
///
/// The check waits for literal defaulting: `let n = 7` is an open type
/// variable while the body is walked, and that is the commonest spelling of
/// the case, so asking at the statement would have missed it.
#[test]
fn discard_on_a_copy_type_warns() {
    let (checked, output) = check_fixture("discard_copy.rk");
    assert!(checked, "D2 is a warning — the program still type-checks:\n{output}");
    assert_eq!(
        output.matches("W0303").count(),
        3,
        "the three primitives warn and the two owners don't:\n{output}"
    );
    assert!(
        output.contains("`i64` is a Copy type"),
        "an unsuffixed literal still has a type by the time this runs:\n{output}"
    );
}

#[test]
fn torn_lock_update_warns_once_and_only_where_it_should() {
    // W9 (tool.warnings, W0907): two fields of a locked value written in one
    // `with` block without staging. A warning, not an error — the program still
    // builds and runs. The fixture has five blocks of the same shape and exactly
    // one may warn: `@allow` says the tear is harmless — on a function and on a
    // `test` block (#1010) — `Local` has nobody to observe one (and `staged()`
    // is refused there, ST3a), and staging is the fix.
    let (built, build_output) = compile_only_succeeds("torn_lock_update.rk");
    assert!(built, "W9 is a warning — the program must still build:\n{}", build_output);

    let (checked, output) = check_fixture("torn_lock_update.rk");
    assert!(checked, "a warning must not fail the check:\n{}", output);
    let hits = output.matches("W0907").count();
    assert_eq!(
        hits, 1,
        "expected exactly one W0907, got {}:\n{}", hits, output,
    );
    assert!(
        output.contains("`checking` written first"),
        "the warning should name the fields and point at the first:\n{}", output,
    );
    assert!(
        output.contains("staged()"),
        "the fix is `staged()` and the warning has to say so:\n{}", output,
    );
}

/// A tuple match is covered when a part that's a struct or a nested tuple
/// is only taken apart: `(Pt(x, y), true)` / `(Pt(x, y), false)`. Counting
/// the destructure as a test reported `(_, true)` missing. Check only: native
/// lowering of these matches is broken on its own (#1726).
#[test]
fn tuple_match_with_a_destructured_part_is_exhaustive() {
    let src = r#"
struct Pt { x: i32, y: i32 }
func f(p: Pt, z: bool) -> i32 {
    return match (p, z) {
        (Pt(x, y), true) => x,
        (Pt(x, y), false) => y,
    }
}
func g(t: ((bool, bool), bool)) -> i32 {
    return match t {
        ((true, _), _) => 1,
        ((false, _), _) => 2,
    }
}
func h(t: ((i32, i32), bool)) -> i32 {
    return match t {
        ((a, b), true) => a,
        ((a, b), false) => b,
    }
}
func main() {
    println("{f(Pt(x: 2, y: 3), true)} {g(((true, true), true))} {h(((1, 2), false))}")
}
"#;
    let output = check_output(src);
    assert!(output.contains("Typecheck OK"), "every combination is covered:\n{output}");
}

/// #996: `value.(expr)` is a compile-time rewrite (CT53), so the name has to be
/// one the compiler can read. Native said so as a MIR lowering failure and the
/// interpreter looked the field up by name at run time and carried on — the
/// same program ran on one backend and wouldn't build on the other, which is
/// the reverse of the usual direction. Both stop at the check now.
#[test]
fn dynamic_field_name_must_be_comptime() {
    let (failed, output) = compile_error_output("dynamic_field_name.rk");
    assert!(failed, "a runtime field name must be a compile error:\n{output}");
    assert_eq!(
        output.matches("error[E0385]").count(),
        2,
        "both the call-derived name and the `mut` must be rejected:\n{output}"
    );
}

/// #1085: an `@allow` that matches nothing is silent, and silence is what a
/// correctly-suppressed warning looks like — so a typo hid itself forever. The
/// two name registries (compiler warnings, lint rule ids) live in one place now
/// and a name in neither is an error.
#[test]
fn an_allow_that_names_nothing_is_rejected() {
    let (failed, output) = compile_error_output("unknown_allow_name.rk");
    assert!(failed, "a misspelled @allow name must be a compile error:\n{output}");
    assert!(output.contains("E0855"), "expected E0855, got:\n{output}");
    assert!(
        output.contains("torn_lock_update"),
        "the nearest name is the fix and has to be shown:\n{output}"
    );
}

/// The names that do exist stay accepted, from both registries.
#[test]
fn a_real_allow_name_still_compiles() {
    let (built, output) = check_fixture("allow_names_accepted.rk");
    assert!(built, "every listed @allow name must type-check:\n{output}");
}

/// #936: the ownership checker's size table had no arm for `i128`/`u128`, so
/// both counted as 8 bytes and a struct holding one never crossed the 16-byte
/// Copy threshold. #1092 rides along: the same move used to be reported twice,
/// once by the expression walk and once by the assignment.
#[test]
fn a_wide_scalar_field_counts_its_real_width() {
    let (failed, output) = compile_error_output("wide_scalar_copy_threshold.rk");
    assert!(failed, "32 bytes is over the threshold and has to move:\n{output}");
    assert_eq!(
        output.matches("error[E0800]").count(),
        1,
        "one move, one error:\n{output}"
    );
    // 16 for the i128, 8 for the i64, padded to the i128's 16-byte alignment.
    assert!(
        output.contains("32 bytes"),
        "the note has to name the real size:\n{output}"
    );
}

/// #922: a variant payload's declared type is what the reader has to match, and
/// the message named it as "found" — telling them to write the type they had
/// just written. The literal it fired on is legal now (C4: the slot picks the
/// shape), so this checks the remaining genuine mismatch reads the right way.
#[test]
fn an_enum_payload_mismatch_names_the_declared_type() {
    let (failed, output) = compile_error_output("enum_payload_mismatch.rk");
    assert!(failed, "a string is not an i32 payload:\n{output}");
    assert!(
        output.contains("expected `i32`, found `string`"),
        "the declared payload is the expectation:\n{output}"
    );
    assert!(
        output.contains("expected `Vec<i32>`, found `string`"),
        "same for a collection payload:\n{output}"
    );
}

/// #2405: an open integer literal is the slot `v.push("x")` fills, so it is
/// the expectation.
#[test]
fn a_literal_slot_is_the_expectation() {
    let (failed, output) = compile_error_output("literal_slot_mismatch_direction.rk");
    assert!(failed, "a string is not an integer:\n{output}");
    assert!(output.contains("expected `i64`, found `string`"), "the vector's element is the expectation:\n{output}");
}

/// #950: `catch e =>` bound a value that type-checked against anything, so
/// `examples/grep_clone.rk` handed an `IoError` to a `FileError(string)` variant
/// and printed nothing where the reason belonged. The binder always carried the
/// right type; unification deferred a name it could have resolved, and nothing
/// discharged the deferred constraint.
#[test]
fn a_catch_binding_has_a_type() {
    let (failed, output) = compile_error_output("catch_binding_type.rk");
    assert!(failed, "an IoError is not an i64:\n{output}");
    assert!(
        output.contains("expected `i64`, found `IoError`"),
        "and the message has to name both:\n{output}"
    );
}

/// #958: `cfg.read() + 1` slipped past R5 because desugaring makes it
/// `cfg.read().add(1)`, which looked like a chain. Native then called the
/// closure-taking runtime entry point with an element size where the closure
/// belongs — a function pointer built out of the integer 8 — and printed 49 for
/// a box holding 41 while the interpreter printed 42.
#[test]
fn an_unchained_inline_sync_read_is_rejected() {
    let (failed, output) = compile_error_output("inline_sync_unchained.rk");
    assert!(failed, "an operand position is not a chain:\n{output}");
    assert!(output.contains("E0339"), "expected E0339, got:\n{output}");
    assert!(
        output.contains("get()"),
        "copying the value out is the fix and has to be named:\n{output}"
    );
}

/// #944: PS2 puts package-level mutable state behind a sync box, and nothing
/// checked it. A bare `const Vec` took mutating methods from any number of
/// tasks: five runs of the hammer program gave 9855, 7298, two
/// `realloc(): invalid old size`, and 7729 — a data race out of safe code.
#[test]
fn bare_package_state_cannot_be_written() {
    let (failed, output) = compile_error_output("package_state_unsynchronized.rk");
    assert!(failed, "an unsynchronized const collection must be rejected:\n{output}");
    assert_eq!(
        output.matches("error[E0856]").count(),
        2,
        "both the Vec and the Map are writes:\n{output}"
    );
    assert!(
        output.contains("Shared.new"),
        "the sanctioned shape is the fix and has to be named:\n{output}"
    );
}

/// #941: E0379 caught a link leaving through a return, an assignment or an
/// aggregate literal, and missed one leaving inside a collection — the check
/// walks expressions, and `return v` is neither a link nor where the link went
/// in. The rack rides on the container name now.
#[test]
fn a_link_cannot_escape_inside_a_collection() {
    let (failed, output) = compile_error_output("link_escapes_in_collection.rk");
    assert!(failed, "the links in `v` dangle at the return:\n{output}");
    assert_eq!(
        output.matches("error[E0379]").count(),
        2,
        "the push and the literal are both escapes:\n{output}"
    );
    assert!(
        output.contains("holds links"),
        "a container isn't a link, and the message has to say which it is:\n{output}"
    );
}

#[test]
fn staged_misuse_is_rejected_at_check_time() {
    // ST1 (no block to commit at) and ST3a (nothing to protect under `Local`).
    // Both are decidable from the source, which ctrl.panic/S7 makes a diagnostic
    // rather than a later failure.
    let (failed, output) = compile_error_output("staged_misuse.rk");
    assert!(failed, "both staged misuses must be compile errors:\n{}", output);
    assert!(output.contains("E0846"), "expected ST1 as E0846, got:\n{}", output);
    assert!(output.contains("E0845"), "expected ST3a as E0845, got:\n{}", output);
}

#[test]
fn panic_exits_101_both_backends() {
    // P4/EX4: a panic escaping main exits 101 on interp and native alike.
    // Native previously abort()ed (SIGABRT / 134); step 2's runtime plumbing
    // switches it to exit(101).
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "panic_exit_code.rk");
        assert_eq!(code, 101, "{}: panic should exit 101, stderr: {}", mode, stderr);
        assert_eq!(stdout, "before\n", "{}: pre-panic output should flush", mode);
        assert!(
            format!("{}{}", stdout, stderr).contains("boom"),
            "{}: panic message should appear", mode,
        );
    }
}

#[test]
fn panic_with_keeps_writes_u2() {
    // U2: a mutation made inside a `with` block before a panic is kept, not
    // rolled back. The ensure observes v[0] == 99. Interp-only: on native the
    // `with` write-back is emitted after the panic point (and Vec is an i64
    // pointer, not a ref-capturable aggregate), so native with-block U2 is a
    // separate codegen gap tracked on #290/#299, not covered by the ensure hook.
    let (stdout, stderr, code) = run_capture("--interp", "panic_with_u2.rk");
    assert_eq!(code, 101, "panic should exit 101 (P4); stderr: {}", stderr);
    assert_eq!(stdout, "99\n", "with-block write must survive the panic (U2)");
}

// ─── Ensure cancellation: static definiteness (ctrl.ensure C1–C5, #293) ──
//
// Every accepted path has a definite consumption state, so both backends must
// agree on which cleanups run. Covers: no-consume-runs, definite-consume-
// cancels, the transfer pattern (path-dependent but definite), and the #295
// nested-block case (consume inside a nested block that then exits).
#[test]
fn ensure_cancellation_both_backends() {
    let expected = "\
[no_consume]
no_consume body
rollback
[definite_consume]
definite_consume body
commit
[transfer true]
rollback
[transfer false]
commit
[nested_consume]
commit
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "ensure_cancellation.rk");
        assert_eq!(code, 0, "{}: should exit 0, stderr: {}", mode, stderr);
        assert_eq!(stdout, expected,
            "{}: ensure cancellation must match static definiteness", mode);
    }
}

// ─── Regression: issue #236 ─────────────────────────────────
//
// `rask test <dir>` on a directory of standalone files (no manifest)
// must run each file in isolation. Without isolation, identically named
// types in different files collide ("expected `Point`, found `Point`"
// with different TypeIds) — type checking regresses vs single-file mode.

#[test]
fn test_dir_runs_files_independently() {
    let rask = rask_binary();
    let dir = std::env::temp_dir().join(format!("rask_test_dir_indep_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Two files each defining their own `Point` — cannot share a TypeId.
    std::fs::write(dir.join("a.rk"), r#"
struct Point { x: i32, y: i32 }
test "a uses its own Point" {
    let p = Point(x: 1, y: 2)
    assert p.x == 1
}
"#).unwrap();

    std::fs::write(dir.join("b.rk"), r#"
struct Point { x: i32, y: i32, z: i32 }
test "b uses its own Point" {
    let p = Point(x: 1, y: 2, z: 3)
    assert p.z == 3
}
"#).unwrap();

    let out = Command::new(&rask)
        .arg("test")
        .arg(&dir)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask test");

    let _ = std::fs::remove_dir_all(&dir);

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let combined = format!("{}{}", stdout, stderr);

    assert!(
        out.status.success(),
        "rask test <dir> should succeed when files have independent types\nstdout: {}\nstderr: {}",
        stdout, stderr,
    );

    // Per-file processing prevents the spurious "expected `Point`, found `Point`"
    // error that issue #236 was about.
    assert!(
        !combined.contains("expected `Point`, found `Point`"),
        "must not produce cross-file Point/Point mismatch: {}", combined,
    );
    assert!(
        combined.contains("a uses its own Point") && combined.contains("b uses its own Point"),
        "both files' tests should run: {}", combined,
    );
}

// ─── Regression: issue #549 ─────────────────────────────────
//
// `rask test <pkg>` used to run only the operator half of the desugar phase,
// so struct field defaults and default arguments were never filled in and
// `Config {}` failed with E0822 "missing fields" — code `rask build` accepts.

#[test]
fn test_package_applies_field_defaults() {
    let rask = rask_binary();
    let dir = std::env::temp_dir().join(format!("rask_test_pkg_defaults_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    std::fs::write(dir.join("rask.toml"), r#"schema = "rask-package@1"

[package]
name = "fd"
version = "0.1.0"
description = "field defaults under rask test"
"#).unwrap();

    std::fs::write(dir.join("main.rk"), r#"
struct Config {
    public port: u16 = 8080
    public host: string = "localhost"
}

func scaled(n: i32, by: i32 = 3) -> i32 {
    return n * by
}

func main() {
    let c = Config()
    println("{c.port}")
}

test "all fields defaulted" {
    let c = Config()
    assert c.port == 8080
    assert c.host == "localhost"
}

test "explicit value wins over the default" {
    let c = Config(port: 9090)
    assert c.port == 9090
    assert c.host == "localhost"
}

test "default argument fills in" {
    assert scaled(2) == 6
    assert scaled(2, 5) == 10
}
"#).unwrap();

    let out = Command::new(&rask)
        .arg("test")
        .arg(&dir)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask test");

    let _ = std::fs::remove_dir_all(&dir);

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let combined = format!("{}{}", stdout, stderr);

    assert!(
        !combined.contains("E0822"),
        "field defaults must be filled in before type checking: {}", combined,
    );
    assert!(
        out.status.success() && combined.contains("3 passed"),
        "rask test must honor field defaults and default args\nstdout: {}\nstderr: {}",
        stdout, stderr,
    );
}

// ─── a comparison in an `assert` ────────────────────────────
//
// `assert_eq` used to live here (std.testing/A4). Its lowering handed both
// sides to a runtime function typed (i64, i64): two strings arrived as their
// addresses and never matched, and a float or a char didn't fit the signature
// at all, so Cranelift rejected the whole test function. The rule is gone and
// `assert a == b` carries what it was for, so these test that instead.

fn rask_test_output(args: &[&str]) -> (bool, String) {
    let rask = rask_binary();
    let out = Command::new(&rask)
        .arg("test")
        .args(args)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask test");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    (out.status.success(), combined)
}

#[test]
fn assert_compares_by_value_on_both_backends() {
    let path = fixture("assert_compares_by_value.rk");
    let path = path.to_str().unwrap();

    for args in [vec![path], vec!["--interp", path]] {
        let (ok, combined) = rask_test_output(&args);
        assert!(
            ok && combined.contains("8 passed"),
            "`==` must compare by value ({:?}): {}", args, combined,
        );
    }
}

/// A failed comparison reads the same on both backends, whatever the operands.
///
/// The two disagreed on everything without a one-line rendering. Native prints
/// the *address* of an aggregate, so a struct comparison came out as
/// `140737253693408 == 140737253693424`; the interpreter has the whole value
/// and printed `Point { x: 1, y: 2 }`. Both were "right" and they were not the
/// same line, which is the one thing the two backends may not be — and no suite
/// file asserted a *failing* comparison, so nothing compared them.
///
/// Anything that isn't a scalar goes through the debug renderer on both sides,
/// the one `{:debug}` uses, so `[1, 2] == [1, 3]` reads as written. A Vec used to
/// print its two buffer addresses on native and nothing at all on the
/// interpreter.
#[test]
fn a_failed_comparison_reads_the_same_on_both_backends() {
    let cases: &[(&str, &str)] = &[
        ("ints", "assert 2 + 2 == 5"),
        ("strings", "assert \"got\" == \"want\""),
        ("chars", "assert 'a' == 'b'"),
        ("floats", "assert 1.5 == 2.5"),
        ("optionals", "assert maybe(1) == maybe(2)"),
        ("structs", "assert Point(x: 1, y: 2) == Point(x: 1, y: 3)"),
        ("tuples", "assert (1, 2) == (1, 3)"),
        ("optional against a scalar", "assert maybe(3) == 2"),
        ("vecs", "assert Vec.from([1, 2]) == Vec.from([1, 3])"),
        ("vecs of structs", "assert Vec.from([Point(x: 1, y: 2)]) == Vec.from([Point(x: 1, y: 3)])"),
        ("vecs of strings", "assert Vec.from([\"a\"]) == Vec.from([\"b\"])"),
        ("nested", "assert (Vec.from([1]), maybe(3)) == (Vec.from([1]), maybe(1))"),
    ];

    for (name, assertion) in cases {
        let src = format!(
            "struct Point {{ x: i64, y: i64 }}\n\
             func maybe(n: i64) -> i64? {{\n    if n > 1 {{ return n }}\n    return none\n}}\n\
             func main() {{ println(\"x\") }}\n\
             test \"t\" {{ {assertion} }}\n"
        );
        let dir = std::env::temp_dir()
            .join(format!("rask_cmp_msg_{}_{}", std::process::id(), next_tmp_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cmp.rk");
        std::fs::write(&file, &src).unwrap();
        let path = file.to_str().unwrap();

        let (native_ok, native) = rask_test_output(&[path]);
        let (interp_ok, interp) = rask_test_output(&["--interp", path]);
        let _ = std::fs::remove_dir_all(&dir);

        assert!(!native_ok && !interp_ok, "{name}: the assertion has to fail");
        let strip = |s: &str| {
            s.lines()
                .filter(|l| l.contains("assertion failed"))
                .map(|l| l.trim().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            strip(&native), strip(&interp),
            "{name}: the two backends print different failure lines\n             native:\n{native}\ninterp:\n{interp}"
        );
        assert!(
            !strip(&native).is_empty(),
            "{name}: no failure line at all:\n{native}"
        );
    }
}

/// `assert vec_a == vec_b` shows the elements, not buffer addresses or nothing.
#[test]
fn a_failed_vec_comparison_shows_the_elements() {
    const SRC: &str = "test \"v\" {\n    assert Vec.from([1, 2]) == Vec.from([1, 3])\n}\n\
                       test \"c\" {\n    check Vec.from([\"a\"]) != Vec.from([\"a\"])\n}\n";
    let dir = std::env::temp_dir()
        .join(format!("rask_vec_cmp_msg_{}_{}", std::process::id(), next_tmp_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("vec_cmp.rk");
    std::fs::write(&file, SRC).unwrap();
    let path = file.to_str().unwrap();
    for args in [vec![path], vec!["--interp", path]] {
        let (ok, out) = rask_test_output(&args);
        assert!(!ok, "the assertions have to fail ({args:?}):\n{out}");
        assert!(
            out.contains("assertion failed: [1, 2] == [1, 3] (left: [1, 2], right: [1, 3])"),
            "assert on Vecs ({args:?}):\n{out}"
        );
        assert!(
            out.contains("check failed: [\"a\"] != [\"a\"] (left: [\"a\"], right: [\"a\"])"),
            "check on Vecs ({args:?}):\n{out}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// ─── Regression: issues #566, #569 ──────────────────────────
//
// A module-level `const` without a type annotation was typed in the same pass
// as function bodies, so a body in an earlier-sorting file was checked while the
// let was still an inference variable. `store.lock()` then had no receiver
// type to dispatch on, and the type of whatever the guard's method returned was
// lost: reading a newtype's `.value` segfaulted (#566) and inspecting the error
// side of a `T or E` trapped (#569). Both need the const's file to sort *after*
// the file that reads it, which is what `main.rk` / `store.rk` gives.

/// Build a package from (filename, source) pairs, run it, return (ok, output).
fn build_and_run_package(tag: &str, files: &[(&str, &str)]) -> (bool, String) {
    let rask = rask_binary();
    let dir = std::env::temp_dir()
        .join(format!("rask_{}_{}_{}", tag, std::process::id(), next_tmp_id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (name, src) in files {
        std::fs::write(dir.join(name), src).unwrap();
    }

    let build = Command::new(&rask)
        .arg("build")
        .arg(&dir)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask build");
    let build_out = format!(
        "{}{}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr),
    );
    if !build.status.success() {
        let _ = std::fs::remove_dir_all(&dir);
        return (false, format!("build failed: {}", build_out));
    }

    let run = Command::new(dir.join("build").join("debug").join(tag))
        .output()
        .expect("failed to run built binary");
    let run_out = format!(
        "{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr),
    );
    let ok = run.status.success();
    let _ = std::fs::remove_dir_all(&dir);
    (ok, format!("{}\n{}", build_out, run_out))
}

const PANIC_IN_A_CALLEE_SRC: &str = r#"
func inner() -> i64 {
    let v: i64? = none
    return v!
}

func middle() -> i64 {
    return inner()
}

func main() {
    println("{middle()}")
    return
}
"#;

const PANIC_IN_A_METHOD_SRC: &str = r#"
struct Box9 {
    n: i64
}

extend Box9 {
    func boom(self) -> i64 {
        let v: i64? = none
        return v!
    }
}

func main() {
    let b = Box9(n: 1)
    println("{b.boom()}")
    return
}
"#;

const PANIC_IN_A_CLOSURE_SRC: &str = r#"
func main() {
    let f = |x: i64| -> i64 {
        assert x > 100
        return x
    }
    println("{f(3)}")
    return
}
"#;

/// A panic several frames down names the line it happened on.
///
/// Every `call_*` helper below `call_function` hands back a bare
/// `RuntimeError`, so the callee's span was dropped and each frame re-attached
/// its own on the way out — the surviving one being whichever was outermost.
/// A `v!` on line 4 was reported at the `println` on line 12, two frames away,
/// while native named line 4 (#1110).
///
/// Three spellings: a plain call, a method call and a closure call, which go
/// through different helpers and lost the span in different places. The
/// closure call kept the line inside the body and then dropped it at the call
/// site.
#[test]
fn panic_reports_the_line_it_happened_on() {
    // The line each source panics on, and the line its `main` calls from.
    for (src, want, not_want) in [
        (PANIC_IN_A_CALLEE_SRC, 4, 12),
        (PANIC_IN_A_METHOD_SRC, 9, 14),
        (PANIC_IN_A_CLOSURE_SRC, 4, 7),
    ] {
        for interp in [false, true] {
            let backend = if interp { "interp" } else { "native" };
            let out = run_rask_run_source(src, interp);
            assert!(
                out.contains(&format!(":{want}:")) || out.contains(&format!(":{want}\n")),
                "{backend}: expected the panic at line {want}:\n{out}"
            );
            assert!(
                !out.contains(&format!(":{not_want}:")),
                "{backend}: line {not_want} is the call site, not where it failed:\n{out}"
            );
        }
    }
}

const PANIC_IN_A_STDLIB_BODY_SRC: &str = r#"func main() {
    mut v: Vec<i64> = Vec.new()
    v.push(1)
    v.push(2)
    let fine = v.modify_many([0, 1], |mutate parts: Vec<i64>| parts.len())
    let r = v.modify_many([0, 0], |mutate parts: Vec<i64>| parts.len())
    print("{fine ?? 0} {r ?? 0}")
}
"#;

/// A panic inside a stdlib function written in Rask names the user's call
/// into it. The stdlib source has no file to name, so it printed a bare
/// `panic: modify_many: index 0 appears twice` (#2880). The earlier call at
/// line 5 returns normally and must not be the line reported.
#[test]
fn panic_in_a_stdlib_body_names_the_users_call() {
    for interp in [false, true] {
        let backend = if interp { "interp" } else { "native" };
        let out = run_rask_run_source(PANIC_IN_A_STDLIB_BODY_SRC, interp);
        assert!(
            out.contains("panic at") && out.contains(":6: modify_many: index 0 appears twice"),
            "{backend}: expected the panic at line 6, the second modify_many:\n{out}"
        );
    }
}

/// Each program panics inside the stdlib at the line named, after an earlier
/// stdlib call on another line stored a location of its own.
const STDLIB_PANICS_AFTER_ANOTHER_CALL: &[(&str, &str, &str)] = &[
    // `to_vec` is inlined into `main` and runs the closure `zip_with` built;
    // the panic is in that closure. It reported line 8, the `modify_many`
    // before it, because nothing at line 10 stored a location.
    ("inlined stdlib code running a stdlib closure", r#"func main() {
    mut a: Vec<i64> = Vec.new()
    a.push(1)
    a.push(2)
    mut b: Vec<i64> = Vec.new()
    b.push(1)
    let w = a.wide().zip_with(b.wide(), |x: i64, y: i64| x + y)
    let fine = a.modify_many([0, 1], |mutate parts: Vec<i64>| parts.len())
    print("{fine ?? 0}\n")
    let out = w.to_vec()
    print("{out.len()}\n")
}
"#, ":10: zip_with: lane counts differ"),
    // The callback calls the stdlib at line 6 and returns; `modify_many`
    // then panics. Line 6 was reported, the callback's call.
    ("a callback calling the stdlib", r#"func main() {
    mut v: Vec<i64> = Vec.new()
    v.push(1)
    v.push(2)
    let r = v.modify_many([0, 1], |mutate parts: Vec<i64>| {
        let w = parts.wide()
        parts.push(9)
        return 0
    })
    print("{r ?? 0}\n")
}
"#, ":5: modify_many: the callback resized its Vec from 2 to 3"),
    // The same with a runtime call in the callback, which stores its line
    // for its own panics.
    ("a callback calling the runtime", r#"func main() {
    mut v: Vec<i64> = Vec.new()
    v.push(1)
    v.push(2)
    let r = v.modify_many([0, 1], |mutate parts: Vec<i64>| {
        parts.push(3)
        let x = parts[0]
        return x
    })
    print("{r ?? 0}\n")
}
"#, ":5: modify_many: the callback resized its Vec from 2 to 3"),
    // A task run in place panics inside a stdlib callback of its own and
    // is caught at the join. The panic skipped that call's restore, so the
    // outer `modify_many` named line 12, inside the finished task.
    ("a caught panic in a task run in place", r#"import thread.ThreadPool
import async.JoinError
func main() {
    mut outer: Vec<i64> = Vec.new()
    outer.push(1)
    outer.push(2)
    let r = outer.modify_many([0, 1], |mutate parts: Vec<i64>| {
        let h = ThreadPool.spawn(requires_pool: false) {
            mut v: Vec<i64> = Vec.new()
            v.push(1)
            v.push(2)
            let q = v.modify_many([0, 1], |mutate p: Vec<i64>| {
                panic("inner")
                return 0
            })
            print("{q ?? 0}\n")
        }
        if h.join() is JoinError as e {
            print("task failed: {e}\n")
        }
        parts.push(3)
        return 0
    })
    print("{r ?? 0}\n")
}
"#, ":7: modify_many: the callback resized its Vec from 2 to 3"),
    // A loop in a callback runs a sequence the stdlib built, whose closure
    // divides by zero. It named line 7, the `modify_many` the loop is a
    // callback of, not the loop.
    ("a stdlib closure called from a callback", r#"func main() {
    mut zs: Vec<i64> = Vec.new()
    zs.push(0)
    zs.push(1)
    let z = zs[0]
    let r = (0..10).step(z - z)
    let s = zs.modify_many([0, 1], |mutate parts: Vec<i64>| {
        mut n = 0
        for x in r.map(|x: i64| x + 1) {
            n = n + x
        }
        return n
    })
    print("{s ?? 0}\n")
}
"#, ":9: division by zero"),
];

#[test]
fn a_stdlib_panic_names_the_call_it_came_from() {
    for (what, src, want) in STDLIB_PANICS_AFTER_ANOTHER_CALL {
        for interp in [false, true] {
            let backend = if interp { "interp" } else { "native" };
            let out = run_rask_run_source(src, interp);
            assert!(out.contains("panic at") && out.contains(want), "{backend}, {what}: expected `{want}`:\n{out}");
        }
    }
}

/// A call into a stdlib body that returned leaves no line behind. Line 7
/// made one and returned; the full `push` at line 9 stores no location of
/// its own and reported line 7.
const STDLIB_CALL_THAT_RETURNED_SRC: &str = r#"func main() {
    mut v: Vec<i64> = Vec.fixed(1)
    v.push(1)
    mut w: Vec<i64> = Vec.new()
    w.push(1)
    w.push(2)
    let r = w.contains(3)
    print("{r}\n")
    v.push(2)
}
"#;

/// A test whose stdlib callback panicked left its call as the site, and the
/// next test's division by zero in a stdlib closure named line 5 of the
/// first test.
const STDLIB_PANIC_IN_AN_EARLIER_TEST_SRC: &str = r#"test "a callback panics" {
    mut v: Vec<i64> = Vec.new()
    v.push(1)
    v.push(2)
    let r = v.modify_many([0, 1], |mutate parts: Vec<i64>| {
        panic("callback")
        return 0
    })
    check (r ?? 0) == 0
}

test "a range with step zero" {
    mut zs: Vec<i64> = Vec.new()
    zs.push(0)
    let z = zs[0]
    let r = (0..10).step(z - z)
    mut n = 0
    for x in r.map(|x: i64| x + 1) {
        n = n + x
    }
    check n == 0
}
"#;

#[test]
fn a_finished_stdlib_call_is_not_named_later() {
    for interp in [false, true] {
        let backend = if interp { "interp" } else { "native" };
        let out = run_rask_run_source(STDLIB_CALL_THAT_RETURNED_SRC, interp);
        assert!(out.contains("push failed") && !out.contains(":7:"), "{backend}: line 7 returned:\n{out}");
        let out = run_rask_test_source(STDLIB_PANIC_IN_AN_EARLIER_TEST_SRC, interp);
        assert!(out.contains(":18: division by zero") && !out.contains(":5: division"), "{backend}: expected the second test's loop:\n{out}");
    }
}

const PANIC_IN_A_FUNCTION_AN_ENSURE_CALLS_SRC: &str = r#"import io.IoError

func save() -> void or IoError {
    todo()
}

func main() {
    ensure save() catch e => println(e.message())
    println("hi")
}
"#;

/// A panic in a function only an `ensure` calls names its line.
///
/// The chain of cleanup bodies was compiled with no file and no line map, so a
/// `todo()` there printed `panic: not yet implemented` while the same call
/// anywhere else said where it was (#1950).
#[test]
fn panic_in_a_function_an_ensure_calls_names_its_line() {
    for interp in [false, true] {
        let backend = if interp { "interp" } else { "native" };
        let out = run_rask_run_source(PANIC_IN_A_FUNCTION_AN_ENSURE_CALLS_SRC, interp);
        assert!(
            out.contains(":4:") || out.contains(":4\n"),
            "{backend}: expected the panic at line 4, the `todo()`:\n{out}"
        );
    }
}

const BANG_ON_A_MULTI_LINE_CALL_SRC: &str = r#"import builtins.ConvertError

func fails(a: i64, b: i64) -> i64 or ConvertError {
    return ConvertError.OutOfRange
}

func main() {
    let x = fails(
        1,
        2,
    )!
    println("{x}")
}
"#;

const BANG_ON_A_MULTI_LINE_SELECT_SRC: &str = r#"import async.Channel

func main() {
    let (tx, rx) = Channel<i64>.buffered(1)
    tx.close()!
    let got = select {
        rx -> v => v,
    }!
    println("{got}")
}
"#;

/// A `!` on an expression spanning several lines panics at the `!`'s line
/// (ctrl.panic/S6: the failing operation is the `!`). The interpreter named
/// the line the operand started on; native named the last line it lowered
/// before the panic — the last argument, or the arm above `}!` (#1372).
#[test]
fn bang_panic_names_the_line_of_the_bang() {
    for (src, want) in [
        (BANG_ON_A_MULTI_LINE_CALL_SRC, 11),
        (BANG_ON_A_MULTI_LINE_SELECT_SRC, 8),
    ] {
        for interp in [false, true] {
            let backend = if interp { "interp" } else { "native" };
            let out = run_rask_run_source(src, interp);
            assert!(
                out.contains(&format!(":{want}:")),
                "{backend}: expected the panic at line {want}, the `!`:\n{out}"
            );
        }
    }
}

/// AN6: inside a `comptime for`, only a `comptime if` removes a branch. A
/// plain `if f.has<label>()` leaves `f.get<label>()` in the iteration for the
/// field without one, and there is nothing there to read. Native rejected it
/// at unroll time; the interpreter never reached the read and ran the program
/// (#1291). Both reject it now, before printing anything, and both still run
/// the `comptime if` form.
#[test]
fn a_runtime_if_does_not_guard_an_annotation_read() {
    const SRC: &str = r#"import std.reflect

annotation @label { name: string }

struct Row {
    @label(name: "id")
    public id: i64
    public value: string
}

func main() {
    comptime for f in reflect.fields<Row>() {
        println("field={f.name}")
        GUARD f.has<label>() {
            println("  label={f.get<label>().name}")
        }
    }
}
"#;
    for interp in [false, true] {
        let backend = if interp { "interp" } else { "native" };
        let out = run_rask_run_source(&SRC.replace("GUARD", "if"), interp);
        assert!(
            out.contains("`value` has no `@label` to read `name` from"),
            "{backend}: a plain `if` should leave the read in and be rejected:\n{out}"
        );
        assert!(
            !out.contains("field="),
            "{backend}: rejected before any of the loop runs:\n{out}"
        );
        let out = run_rask_run_source(&SRC.replace("GUARD", "comptime if"), interp);
        assert_eq!(
            out, "field=id\n  label=id\nfield=value\n",
            "{backend}: `comptime if` drops the read for `value`"
        );
    }
}

/// Editing a file in a sub-package rebuilds the binary.
///
/// The compilation cache keyed on the *root* package's files alone, and a
/// subdirectory is a package of its own (structure.modules/PO1). So changing
/// code under it left the key untouched: `rask build` printed "Finished" and
/// the previous binary stayed in place, still running the old answer. A
/// package root holding no `.rk` files at all hashed nothing, which made every
/// build of a `src/`-shaped layout a cache hit forever (#1100).
#[test]
fn editing_a_sub_package_invalidates_the_build_cache() {
    let rask = rask_binary();
    let dir = std::env::temp_dir()
        .join(format!("rask_subpkg_{}_{}", std::process::id(), next_tmp_id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("helpers")).unwrap();

    std::fs::write(
        dir.join("rask.toml"),
        "schema = \"rask-package@1\"\n\n[package]\nname = \"subpkg\"\nversion = \"0.1.0\"\ndescription = \"cache keying\"\nlicense = \"MIT OR Apache-2.0\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("main.rk"),
        "import helpers\n\nfunc main() {\n    println(\"value {helpers.answer()}\")\n    return\n}\n",
    )
    .unwrap();

    let build_and_run = |expected: &str| {
        let build = Command::new(&rask)
            .arg("build")
            .arg(&dir)
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .output()
            .expect("failed to run rask build");
        let build_out = format!(
            "{}{}",
            String::from_utf8_lossy(&build.stdout),
            String::from_utf8_lossy(&build.stderr),
        );
        assert!(build.status.success(), "build failed:\n{build_out}");
        let run = Command::new(dir.join("build").join("debug").join("subpkg"))
            .output()
            .expect("failed to run built binary");
        let out = String::from_utf8_lossy(&run.stdout).to_string();
        assert!(
            out.contains(expected),
            "expected `{expected}` in the output, got:\n{out}\nbuild said:\n{build_out}"
        );
    };

    std::fs::write(
        dir.join("helpers").join("lib.rk"),
        "public func answer() -> i64 {\n    return 42\n}\n",
    )
    .unwrap();
    build_and_run("value 42");

    // Same root files, different sub-package. The key has to move.
    std::fs::write(
        dir.join("helpers").join("lib.rk"),
        "public func answer() -> i64 {\n    return 7\n}\n",
    )
    .unwrap();
    build_and_run("value 7");

    let _ = std::fs::remove_dir_all(&dir);
}

/// An error on a field's type points into the file that declares the field.
///
/// The parser built that span without a file id, so it landed in the first
/// file of the package: an error in a sub-package, or in an imported C
/// header's translation, named `main.rk` at a line and column it doesn't have
/// (#1710).
#[test]
fn a_field_type_error_names_the_file_it_is_in() {
    let rask = rask_binary();
    let dir = std::env::temp_dir()
        .join(format!("rask_fieldspan_{}_{}", std::process::id(), next_tmp_id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("helpers")).unwrap();
    std::fs::write(
        dir.join("rask.toml"),
        "schema = \"rask-package@1\"\n\n[package]\nname = \"fieldspan\"\nversion = \"0.1.0\"\ndescription = \"spans\"\nlicense = \"MIT OR Apache-2.0\"\n",
    )
    .unwrap();
    std::fs::write(dir.join("main.rk"), "import helpers\n\nfunc main() {\n    println(\"x\")\n}\n").unwrap();
    std::fs::write(
        dir.join("helpers").join("lib.rk"),
        "public union Cell {\n    public s: string\n    public n: u64\n}\n",
    )
    .unwrap();
    let build = Command::new(&rask)
        .arg("build")
        .arg(&dir)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask build");
    let out = format!("{}{}", String::from_utf8_lossy(&build.stdout), String::from_utf8_lossy(&build.stderr));
    assert!(!build.status.success(), "a string in a union should be refused:\n{out}");
    let at = std::path::Path::new("helpers").join("lib.rk").display().to_string();
    assert!(out.contains(&format!("{at}:2:15")), "expected the error at {at}:2:15:\n{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A sub-package that binds a header by hand, macros and all: `pa.F(n)` is
/// a macro call from the importing package too, and a macro that reads
/// memory finds its header beside the file that names it, not beside
/// `main.rk`.
#[test]
fn a_c_macro_declared_in_a_sub_package_is_callable() {
    let rask = rask_binary();
    let dir = std::env::temp_dir().join(format!("rask_subpkg_macro_{}_{}", std::process::id(), next_tmp_id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("pa")).unwrap();
    std::fs::write(
        dir.join("rask.toml"),
        "schema = \"rask-package@1\"\n\n[package]\nname = \"submacro\"\nversion = \"0.1.0\"\ndescription = \"macros\"\nlicense = \"MIT OR Apache-2.0\"\n",
    )
    .unwrap();
    std::fs::write(dir.join("pa").join("a.h"), "struct pt { int v; };\n#define F(X) ((X) + 1)\n#define PV(P) ((P)->v)\n").unwrap();
    std::fs::write(
        dir.join("pa").join("a.rk"),
        "@c_macro(\"(X + 1)\", header: \"a.h\")\npublic extern \"C\" func F(X: _) -> _\n\n\
         @layout(C)\n@c_name(\"struct pt\")\npublic struct Pt {\n    public v: c_int\n}\n\n\
         @c_macro(\"(P->v)\", header: \"a.h\")\npublic extern \"C\" func PV(P: _) -> _\n\n\
         public func make(v: i32) -> Pt {\n    return Pt(v: v)\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("main.rk"),
        "import pa\n\nfunc main() {\n    let n: i32 = 4\n    mut p = pa.make(9)\n    println(\"{pa.F(n)} {unsafe pa.PV(&p)}\")\n}\n",
    )
    .unwrap();
    let run = Command::new(&rask)
        .arg("run")
        .arg(&dir)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask run");
    let out = format!("{}{}", String::from_utf8_lossy(&run.stdout), String::from_utf8_lossy(&run.stderr));
    assert!(run.status.success(), "{out}");
    assert!(out.contains("5 9"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Editing a C header, or a file it includes, rebuilds the binary.
///
/// `import c` compiles the header's constants and struct layouts in, but the
/// cache keyed on the Rask files alone, so the old object came back and a
/// changed `#define` printed its old value (#1705).
#[test]
fn editing_an_imported_c_header_invalidates_the_build_cache() {
    let rask = rask_binary();
    let dir = std::env::temp_dir()
        .join(format!("rask_cheader_{}_{}", std::process::id(), next_tmp_id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    std::fs::write(
        dir.join("rask.toml"),
        "schema = \"rask-package@1\"\n\n[package]\nname = \"cheader\"\nversion = \"0.1.0\"\ndescription = \"cache keying\"\nlicense = \"MIT OR Apache-2.0\"\n",
    )
    .unwrap();
    std::fs::write(dir.join("lib.h"), "#include \"inner.h\"\n#define LIB_VERSION INNER\n").unwrap();
    std::fs::write(
        dir.join("main.rk"),
        "import c \"lib.h\"\n\nfunc main() {\n    println(\"version {c.LIB_VERSION}\")\n}\n",
    )
    .unwrap();

    let build_and_run = |expected: &str| {
        let build = Command::new(&rask)
            .arg("build")
            .arg(&dir)
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .output()
            .expect("failed to run rask build");
        let build_out = format!(
            "{}{}",
            String::from_utf8_lossy(&build.stdout),
            String::from_utf8_lossy(&build.stderr),
        );
        assert!(build.status.success(), "build failed:\n{build_out}");
        let run = Command::new(dir.join("build").join("debug").join("cheader"))
            .output()
            .expect("failed to run built binary");
        let out = String::from_utf8_lossy(&run.stdout).to_string();
        assert!(
            out.contains(expected),
            "expected `{expected}` in the output, got:\n{out}\nbuild said:\n{build_out}"
        );
    };

    std::fs::write(dir.join("inner.h"), "#define INNER 3\n").unwrap();
    build_and_run("version 3");

    // Same Rask source and the same `lib.h`; only the file it includes moved.
    std::fs::write(dir.join("inner.h"), "#define INNER 4\n").unwrap();
    build_and_run("version 4");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn newtype_value_survives_cross_module_mutex_method() {
    let (ok, out) = build_and_run_package("nt", &[
        ("rask.toml", r#"schema = "rask-package@1"

[package]
name = "nt"
version = "0.1.0"
description = "newtype through a mutex global"
"#),
        ("ids.rk", r#"
type UserId = u64 implements Equal, Hashable, Comparable, Debug
"#),
        // `main.rk` sorts before `store.rk`, so the body is reached first.
        ("main.rk", r#"
func run() -> string or StoreError {
    let id = try store.write().make()
    return "value={id.value}"
}

func main() {
    let s = run() catch _e => { println("recovered"); return }
    println(s)
}
"#),
        ("store.rk", r#"
import sync.Shared

@message
enum StoreError { Boom }

struct Store { next: UserId }

extend Store {
    func new() -> Store { return Store(next: UserId(7)) }
    func make(self) -> UserId or StoreError { return self.next }
}

const store = Shared.mutex(Store.new())
"#),
    ]);

    assert!(ok, "reading `.value` off a mutex guard's result must not crash: {}", out);
    assert!(
        !out.contains("unresolved field"),
        "the field's type must resolve, not fall back to i64: {}", out,
    );
    assert!(out.contains("value=7"), "expected `value=7`: {}", out);
}

#[test]
fn error_payload_survives_cross_module_mutex_method() {
    let (ok, out) = build_and_run_package("ep", &[
        ("rask.toml", r#"schema = "rask-package@1"

[package]
name = "ep"
version = "0.1.0"
description = "T or E error side through a mutex global"
"#),
        ("errs.rk", r#"
@message
enum StoreError {
    @message("nf {id}") NotFound(id: u64)
    @message("cap {limit}") Cap(limit: u64)
}

@message
enum ApiError {
    Store(StoreError)
    @message("bad {reason}") Bad(reason: string)
}

func code(e: ApiError) -> string {
    match e { Store(inner) => return store_code(inner), Bad(..) => return "b" }
}

func store_code(e: StoreError) -> string {
    match e { NotFound(..) => return "nf", Cap(..) => return "cap" }
}
"#),
        ("main.rk", r#"
struct View { public id: u64 }

func handle(id: u64) -> View or ApiError {
    let v = try store.write().view(id)
    return v
}

func main() {
    // Error side: a deep read of the wrapped payload used to trap.
    let bad = handle(999) catch e => {
        println("code={code(e)}")
        println("message={e.message()}")
        ok_side()
        return
    }
    println("unexpected ok {bad.id}")
}

func ok_side() {
    let v = handle(3) catch _e => { println("unexpected error"); return }
    println("ok={v.id}")
}
"#),
        ("store.rk", r#"
import sync.Shared

struct Store { n: u64 }

extend Store {
    func new() -> Store { return Store(n: 0) }
    func view(self, id: u64) -> View or StoreError {
        if id > 100 { return StoreError.NotFound(id) }
        return View(id: id)
    }
}

const store = Shared.mutex(Store.new())
"#),
    ]);

    assert!(ok, "inspecting the error from a mutex guard's method must not trap: {}", out);
    // The outer tag always survived; the inner payload is what was corrupt.
    assert!(out.contains("code=nf"), "inner error variant must match: {}", out);
    assert!(
        out.contains("message=nf 999"),
        "the payload must reach `message()` intact: {}", out,
    );
    assert!(out.contains("ok=3"), "the happy path must still work: {}", out);
}

// ─── Regression: issue #570 ─────────────────────────────────
//
// The interpreter kept three separate lists of which types each stdlib module
// exports: one for `import m.*`, one for `import m.Type`, and one per module in
// the qualified-field path. They disagreed — `http`'s types were only in the
// glob list — so `http.Response.ok(…)` failed with "cannot access field on
// module" while a bare `Response.ok(…)` worked. One table now serves all three.

fn interp_output(src: &str) -> String {
    let rask = rask_binary();
    let dir = std::env::temp_dir()
        .join(format!("rask_interp_{}_{}", std::process::id(), next_tmp_id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("m.rk");
    std::fs::write(&file, src).unwrap();
    let out = Command::new(&rask)
        .arg("run")
        .arg("--interp")
        .arg(&file)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask run --interp");
    let _ = std::fs::remove_dir_all(&dir);
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    )
}

#[test]
fn interp_resolves_qualified_module_types() {
    // `http.Response` is the case from #570; the others went through
    // per-module tables that the shared one replaced.
    let out = interp_output(r#"
import http
import time
import json

func main() {
    let r = http.Response.ok("body")
    println("status={r.status}")

    let d = time.Duration.millis(5)
    println("ms={d.as_millis()}")

    println("json={json.encode(true)}")
}
"#);

    assert!(
        !out.contains("cannot access field on module") && !out.contains("has no member"),
        "qualified module types must resolve: {}", out,
    );
    assert!(out.contains("status=200"), "http.Response.ok must build a 200: {}", out);
    assert!(out.contains("ms=5"), "time.Duration must still resolve: {}", out);
    assert!(out.contains("json=true"), "json module must still work: {}", out);
}

#[test]
fn interp_qualified_and_bare_module_types_agree() {
    // The two spellings name the same type, so they must behave the same.
    //
    // The bare one needs its own import to exist at all: `import http` binds
    // `http` and nothing inside it (structure.modules/IM1, #999). This test used
    // to write only `import http` and reach for a bare `Response`, which is the
    // reading that made naming the type in an import buy nothing.
    let out = interp_output(r#"
import http
import http.Response

func main() {
    let viaModule = http.Response.ok("x")
    let viaBare = Response.ok("x")
    println("same={viaModule.status == viaBare.status}")
}
"#);
    assert!(out.contains("same=true"), "both spellings must agree: {}", out);
}

#[test]
fn interp_a_module_import_does_not_bring_its_types_in_bare() {
    // The other half of the same rule. Registering a module's types unqualified
    // also reserved them: `import http` took all nine of http's names, so a
    // program with its own `Response` was told "already in scope from `http`"
    // for a name it never asked for — and adding a type to a stdlib module broke
    // every program that had one by that name.
    let out = interp_output(r#"
import http

func main() {
    let r = Response.ok("x")
    println("status={r.status}")
}
"#);
    assert!(
        out.contains("`Response` is not in scope"),
        "a module import must not hand over its type names: {}", out,
    );
    assert!(
        out.contains("import http.Response"),
        "and the fix should name the import that would: {}", out,
    );
}

#[test]
fn interp_single_member_import_covers_every_exported_type() {
    // `import http.Response` used to be silently ignored — the single-member
    // table only knew about time/path/random.
    let out = interp_output(r#"
import http.Response

func main() {
    let r = Response.ok("x")
    println("status={r.status}")
}
"#);
    assert!(out.contains("status=200"), "a single-member import must bind the type: {}", out);
}

#[test]
fn interp_reports_an_unknown_module_member() {
    let out = interp_output(r#"
import http

func main() {
    println("{http.Nonexistent}")
}
"#);
    assert!(
        out.contains("Nonexistent"),
        "an unknown member must still be reported by name: {}", out,
    );
}

// ── Multi-file span attribution ────────────────────────────────────────────

/// A diagnostic in a package must name the file it came from.
///
/// Nothing used to build a multi-file package in a test — every fixture was a
/// single file checked on its own, where `file_id: 0` is right by construction,
/// so the bug this guards was invisible. The lexer stamped every token span with
/// file 0 because it had no idea which file it was reading, and the parser lifts
/// spans straight off tokens for `let` names, fields and parameters. Roughly
/// half of all spans claimed the first file, and errors rendered against it at
/// offsets that were meaningless there.
///
/// The fixture puts the error in the alphabetically *later* file so a lost
/// file_id lands it on the first one.
#[test]
fn package_diagnostic_names_the_right_file() {
    let rask = rask_binary();
    let pkg = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("multifile_spans");

    let out = Command::new(&rask)
        .arg("build")
        .arg(&pkg)
        .output()
        .expect("failed to run rask build");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );

    assert!(
        combined.contains("E0361"),
        "expected the unresolved-type error from the fixture, got:\n{combined}"
    );
    assert!(
        combined.contains("zzz_second.rk:12:9"),
        "diagnostic should point at zzz_second.rk:12:9 — the binding's real home.\n\
         Reporting aaa_first.rk means token spans lost their file_id again.\n\
         Got:\n{combined}"
    );
    assert!(
        !combined.contains("aaa_first.rk:"),
        "no diagnostic should be attributed to the first file here:\n{combined}"
    );
    // The rendered source line must be the real one, not whatever sits at that
    // offset in another file.
    assert!(
        combined.contains("let unconstrained = Vec.new()"),
        "the snippet should show the actual offending line:\n{combined}"
    );
    // A second error, this one inside a string interpolation — desugar re-lexes
    // the placeholder body, so those tokens need the file stamped too.
    assert!(
        combined.contains("zzz_second.rk:14:"),
        "the interpolation error should also name the second file:\n{combined}"
    );
}

// ─── Regression: issue #687 ─────────────────────────────────
//
// The f64 method set lived in four hand-maintained lists — checker, interpreter,
// codegen dispatch, drift registry — and they disagreed. `x.floor()` passed the
// checker, ran on the interpreter, and failed native codegen with "Function not
// found: f64_floor". They all read the declarations in stdlib/float.rk now; this test
// runs the whole primitive surface through both backends and compares.
#[test]
fn primitive_methods_agree_on_both_backends() {
    let (interp_out, interp_err, interp_code) = run_capture("--interp", "primitive_methods.rk");
    assert_eq!(interp_code, 0, "interp failed: {}", interp_err);
    let (native_out, native_err, native_code) = run_capture("--native", "primitive_methods.rk");
    assert_eq!(native_code, 0, "native failed: {}", native_err);
    assert_eq!(
        interp_out, native_out,
        "primitive method results diverge between backends"
    );
    // Spot-check a few values so a backend that agrees by both being wrong
    // still fails.
    assert!(native_out.contains("floor 3\n"), "got: {}", native_out);
    assert!(native_out.contains("int abs 42\n"), "got: {}", native_out);
    assert!(native_out.contains("to_int 3\n"), "got: {}", native_out);
}

// ─── Regression: issue #677 ─────────────────────────────────
//
// `match r { i64 as v => …, MyErr.Bad(m) => …, MyErr.Worse => … }` on a
// `i64 or MyErr` keyed every arm off the outer Ok/Err tag, so `Bad`'s variant
// tag 0 collided with the Ok arm and `Worse`'s tag 1 collided with Err — the
// error side always ran whichever arm the jump table kept last. The error
// variants get their own switch inside the Err branch now.
#[test]
fn match_over_result_with_enum_error_picks_the_right_variant() {
    let expected = "\
describe(0) = ok 42
describe(1) = bad oops
describe(2) = other
describe(3) = coded 7 seven
catchall(0) = fine 42
catchall(1) = some error
catchall(2) = worse!
catchall(3) = some error
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "match_result_enum_variants.rk");
        assert_eq!(code, 0, "{}: should exit 0, stderr: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}: wrong match arm ran", mode);
    }
}

// ─── Regression: a `mutate` write reaches the caller's storage ──────
//
// #702 fixed method receivers reached through a field. Two doors were left
// open: a field passed to a *free* function (`bump(mutate h.c)`) still handed
// over a copy, and a Vec element handed to anything that writes through it got
// a copy with no write-back. On top of that, a Vec reached through a field, an
// index, or a rebinding wasn't recognized as a Vec at all — the check compared
// the checker's `Vec<T>` spelling against the string "Vec" — so even
// `b.items[0].n += 1` wrote into a copy and read back 0.
#[test]
fn a_mutate_write_reaches_fields_and_collection_elements() {
    let expected = concat!(
        "field=2 (expect 2)\n",
        "elem=2 (expect 2)\n",
        "peek=2 (expect 2)\n",
        "field elem=2 (expect 2)\n",
        "nested elem=2 (expect 2)\n",
        "looped=10 (expect 10)\n",
        "map=2 (expect 2)\n",
        "grew after=41 (expect 41)\n",
        "renamed=second (expect second)\n",
    );
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "mutate_collection_element.rk");
        assert_eq!(code, 0, "{}: should exit 0, stderr: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}: a mutate write went to a copy", mode);
    }
}

// ─── Regression: an element borrow can't be left dangling ──────────
//
// The element pointer handed to a `mutate` callee points into the Vec's own
// buffer, so a callee that reaches the same Vec and grows it would be writing
// through freed memory. mem.borrowing/W2 already forbids structurally mutating
// a collection while one of its elements is borrowed — `with v[0] as item { v
// .push(3) }` is a compile error — but the checker can't see that through a
// call into a global, so the runtime holds the line instead.
//
// Native only: the interpreter works on values rather than a pointer into a
// buffer, so it has nothing to invalidate and runs the program to completion.
#[test]
fn growing_a_vec_while_an_element_is_borrowed_panics() {
    let (stdout, stderr, code) = run_capture("--native", "mutate_elem_realloc_guard.rk");
    assert_ne!(code, 0, "should have panicked, stdout: {}", stdout);
    let out = format!("{}{}", stdout, stderr);
    assert!(
        out.contains("elements was being modified"),
        "expected the dangling-element panic, got: {}", out
    );
    assert!(
        !out.contains("UNREACHABLE"),
        "the push should have panicked before this line: {}", out
    );
}

// ─── Regression: issue #698 ─────────────────────────────────
//
// `self.last = title` in a `mutate self` method freed the caller's string. The
// RC pass walked `locals` chained with `params`, and a parameter lives in both
// lists, so every string parameter got two RcDecs for one RcInc. The field kept
// pointing at the freed buffer, and the next allocation — the println
// interpolation — wrote over it: the read-back string contained the format
// string's own prefix.
#[test]
fn a_string_stored_into_a_field_outlives_the_call() {
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "string_field_store_lifetime.rk");
        assert_eq!(code, 0, "{}: should exit 0, stderr: {}", mode, stderr);
        assert_eq!(
            stdout, "id=1 back=[verify the milestone] len=20\n",
            "{}: stored string did not survive the call", mode
        );
    }
}

// ─── Regression: a negative literal takes its type from context ─────
//
// `-2.5` is `(2.5).neg()` after desugaring, so the expected type reached the
// call and not the literal inside it. With nothing else to go on the literal
// defaulted to f64, and `let x: f32 = -2.5` was a type error while `2.5` was
// fine. The `neg` constraint deferred on the literal receiver and used to be
// dropped in silence, which is why this surfaced only once deferred method
// calls started being retried and reported (#425).
#[test]
fn a_negative_literal_takes_its_type_from_context() {
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "negative_literal_context.rk");
        assert_eq!(code, 0, "{}: should exit 0, stderr: {}", mode, stderr);
        assert_eq!(stdout, "1 -1 -5 -2.5\n", "{}", mode);
    }
}

// ─── Regression: float total order (type.operators/ORD3) ────────────
//
// `rask_vec_sort` compared every element as int64_t whatever the Vec held. A
// negative float's bit pattern orders backwards against another negative, so
// `[-1.5, -2.5]` sorted to `[-1.5, -2.5]` natively and `[-2.5, -1.5]` on the
// interpreter. Positive floats order correctly as integers, which is why a Vec
// of positives sorted fine and hid this.
#[test]
fn floats_sort_by_the_total_order() {
    let expected = "\
sorted -2.5 -1.5 0 3
nan<1 false
nan>1 false
nan==nan false
plain 1 2 3
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "float_total_order.rk");
        assert_eq!(code, 0, "{}: should exit 0, stderr: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// ─── IEEE 754 conformance (type.primitives/F1) ──────────────────────
//
// The expected values here are what IEEE 754-2019 requires, not what the
// compiler happened to print when this was written. Clause references are in
// the fixture. Two bugs were live when it was first run: `Vec<f64>.sort()`
// compared bit patterns as integers, and `f64.compare()` answered Equal for
// every unordered or signed-zero pair natively.
#[test]
fn ieee754_requirements_hold_on_both_backends() {
    // 5.11 — every NaN compares unordered with everything, itself included, so
    // all four ordered predicates are false and `!=` is true.
    let unordered = "\
nan_lt false
nan_gt false
nan_le false
nan_ge false
nan_eq_self false
nan_ne_self true
nan_is_nan true
negzero_eq_zero true
";
    // 5.10 — totalOrder separates -0 from +0 by sign and places NaN at an end,
    // where 5.11 leaves it unordered. This is what `compare()` implements.
    let total_order = "\
totalorder_negzero Less
totalorder_zero_negzero Greater
totalorder_nan_vs_one Greater
totalorder_one_vs_nan Less
";
    // 6.1 — infinity arithmetic is exact; 7.1 makes inf-inf and 0*inf invalid.
    let infinities = "\
inf_is_inf true
inf_plus_inf inf
inf_minus_inf_is_nan true
zero_times_inf_is_nan true
one_over_zero inf
one_over_negzero -inf
one_over_inf 0
inf_is_not_finite false
";
    // 6.2 — a NaN operand delivers a NaN.
    // 6.3 — (-0)+(-0) = -0, (-0)+(+0) = +0, (-0)*(+0) = -0, sqrt(-0) = -0.
    //       Observed through 1/x, which is the only way to see a zero's sign.
    let signs = "\
nan_plus_one_is_nan true
nan_times_zero_is_nan true
negzero_plus_negzero -inf
negzero_plus_zero inf
negzero_times_zero -inf
sqrt_negzero -inf
sqrt_neg_one_is_nan true
sqrt_inf inf
";
    // 5.9 — roundToIntegral passes NaN and infinity through unchanged.
    let round_to_integral = "\
floor_nan_is_nan true
ceil_nan_is_nan true
trunc_nan_is_nan true
floor_inf inf
ceil_inf inf
trunc_inf inf
";
    // 5.10 applied: sorting keeps every element and puts the NaN at the end.
    let sorting = "sorted -2.5 1 3 NaN\n";

    let expected = format!(
        "{unordered}{total_order}{infinities}{signs}{round_to_integral}{sorting}"
    );

    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "ieee754_conformance.rk");
        assert_eq!(code, 0, "{}: should exit 0, stderr: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}: IEEE 754 conformance", mode);
    }
}

// ─── #425: dispatch comes from the checker, not from guessing ────────
//
// MIR mangles a method call to `{Type}_{method}`, and the receiver's type used
// to come from an eleven-step chain: the checker's recorded answer, then eight
// steps of guessing — a struct field's layout, the sole stdlib type declaring
// the method, a name-to-type policy table ("a two-argument `join` means Vec"),
// the MIR type, a layout name. Seven are deleted. Two remain, both authoritative:
//
//   0_checker_recorded  what dispatch resolved to
//   1_synthetic_local   a local MIR itself invented — a `store.lock().put(x)`
//                       guard has no checker node at all, so lowering writes
//                       its type down where it creates the local
//
// This test is what makes the deletion safe to keep: if a receiver starts
// reaching a step that no longer exists, it fails lowering instead, and if
// someone adds a guessing step back, the assert names it.
#[test]
fn method_dispatch_never_falls_back_to_guessing() {
    const ALLOWED: &[&str] = &["0_checker_recorded", "1_synthetic_local", "2_type_param_bound"];
    // Between them: primitives and floats, enums behind a `T or E`, a `.lock()`
    // guard receiver, a multi-parameter generic with an interface bound, a comptime
    // block, a slice receiver, and collections.
    let files: &[&str] = &[
        "primitive_methods.rk",
        "ieee754_conformance.rk",
        "float_total_order.rk",
        "match_result_enum_variants.rk",
        "string_field_store_lifetime.rk",
        "negative_literal_context.rk",
    ];

    let rask = rask_binary();
    let mut seen: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for name in files {
        let bin = std::env::temp_dir()
            .join(format!("rask_disp_{}_{}", std::process::id(), next_tmp_id()));
        let out = Command::new(&rask)
            .arg("compile")
            .arg(fixture(name))
            .arg("-o")
            .arg(&bin)
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .env("RASK_TRACE_DISPATCH", "1")
            .output()
            .expect("failed to run rask compile");
        let _ = std::fs::remove_file(&bin);
        let stderr = String::from_utf8_lossy(&out.stderr);
        for line in stderr.lines() {
            let Some(rest) = line.strip_prefix("[dispatch]   ") else { continue };
            let Some((step, tail)) = rest.split_once(": ") else { continue };
            seen.entry(step.to_string())
                .or_default()
                .push(format!("{name}: {tail}"));
        }
    }

    assert!(
        !seen.is_empty(),
        "no dispatch steps recorded at all — the tally or the trace flag broke, \
         which would make this test pass for the wrong reason"
    );
    let unexpected: Vec<_> = seen
        .iter()
        .filter(|(step, _)| !ALLOWED.contains(&step.as_str()))
        .collect();
    assert!(
        unexpected.is_empty(),
        "a method call resolved its receiver by guessing: {unexpected:#?}"
    );
}

// ─── Regression: a channel pair's bindings have types ────────────────
//
// `Channel.buffered(n)` without an explicit `<T>` was claimed by the
// stub-registry route to resolve_runtime_method, which has no constructor for
// it, so the call got no return type. `mut (tx, rx) = Channel.buffered(4)` left
// both bindings as free type variables, and `tx.clone().send(x)` failed lowering
// outright: "method `send` on receiver of unresolved type".
#[test]
fn a_channel_pair_gets_its_types_from_the_constructor() {
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "channel_pair_types.rk");
        assert_eq!(code, 0, "{}: should exit 0, stderr: {}", mode, stderr);
        assert_eq!(stdout, "first 7\nsecond 9\n", "{}", mode);
    }
}

// ─── Regression: issue #688, and Path as one implementation ─────────
//
// Path's methods live in stdlib/path.rk as ordinary Rask. Native compiles that
// source; the interpreter is now handed the same declarations instead of running
// its own Rust copy. There is one implementation, so the backends can't disagree
// — which they did: `parent()` always answered none natively, and a path with an
// extension segfaulted.
#[test]
fn path_behaves_the_same_on_both_backends() {
    let expected = "\
[/usr/local/lib/thing.txt] parent=/usr/local/lib name=thing.txt stem=thing ext=txt abs=true n=4
[relative/path.tar.gz] parent=relative name=path.tar.gz stem=path.tar ext=gz abs=false n=2
[bare] parent=- name=bare stem=bare ext=- abs=false n=1
[/] parent=- name=- stem=- ext=- abs=true n=0
[/etc] parent=/ name=etc stem=etc ext=- abs=true n=1
[] parent=- name=- stem=- ext=- abs=false n=0
[.bashrc] parent=- name=.bashrc stem=.bashrc ext=- abs=false n=1
[/a/b/] parent=/a/b name=b stem=b ext=- abs=true n=2
[a.] parent=- name=a. stem=a ext=- abs=false n=1
with_ext: /x/y.md
with_ext none: /x/y.md
with_name: /x/z.md
div abs: /abs
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "path_one_implementation.rk");
        assert_eq!(code, 0, "{}: should exit 0, stderr: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// ─── Regression: issue #689 ─────────────────────────────────
//
// `json.encode(v)` on a JsonValue printed `140728691896880` natively — the
// enum's address, because MIR sent anything that wasn't a struct, a Vec or a
// string to `json_encode_i64`. stdlib/json.rk had a complete Rask encoder that
// nothing called. `JsonValue` implements `Displayable` through it now, and
// `json.encode` routes a JsonValue there, so both backends run the same code.
#[test]
fn json_value_encodes_the_same_on_both_backends() {
    // Raw string: the JSON text itself contains quotes and a backslash escape.
    let expected = concat!(
        r#"str: "he\"llo""#, "\n",
        "num: 42.5\n",
        "arr: [1,true,null]\n",
        r#"interp: "he\"llo""#, "\n",
    );
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "json_value_encoding.rk");
        assert_eq!(code, 0, "{}: should exit 0, stderr: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// One encoder, with no help from the call site.
//
// The fixture above calls `v.to_string()` itself, which is what made the
// encoder reachable — so it passed while `json.encode` on its own was broken.
// Two bugs hid behind that:
//
//   native — `Function not found: JsonValue_to_string`. Lowering named the
//   body; reachability, the pass that decides what gets compiled, never heard
//   the name. Reachability names it now and lowering reads the answer.
//
//   interp — right output, wrong code. `json.encode` ran a Rust encoder inside
//   rask-interp, a second implementation of this same output, and the two
//   disagreed on Map key order: the Rust one walks the insertion-ordered
//   backing store while native walks seeded order (determinism/D7).
// `json.encode_pretty` exists at all, and runs the Rask printer on both backends.
//
// It's in specs/stdlib/json.md and both backends had a pretty printer, but nothing
// declared it in `extend json`, so no program could call it (#736). Routed the way
// `encode` is: reachability names the Rask body, lowering reads the name, and the
// interpreter calls the same body instead of its own Rust copy.
#[test]
fn json_encode_pretty_indents_the_same_on_both_backends() {
    let expected = concat!(
        "[\n",
        "  {\n",
        "    \"list\": [\n",
        "      1,\n",
        "      \"two\"\n",
        "    ]\n",
        "  },\n",
        "  null,\n",
        "  true\n",
        "]\n",
        "[]\n",
        "2.5\n",
    );
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "json_encode_pretty.rk");
        assert_eq!(code, 0, "{}: should exit 0, stderr: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// `Owned<T>` actually allocates, so a recursive type works.
//
// `own` was a no-op — the keyword left no trace in the AST outside closures, and
// nothing downstream boxed anything. Layout gives an `Owned<T>` slot 8 bytes, so a
// 16-byte enum stored into a payload declared `Owned<Tree>` wrote across the next
// payload, and the recursive read used the first child's tag as an address (#705).
#[test]
fn a_recursive_type_can_be_built_with_owned() {
    let expected = concat!(
        "total=15 (expect 15)\n",
        "depth=3 (expect 3)\n",
        "wrapped=5 (expect 5)\n",
    );
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "heap_recursive_enum.rk");
        assert_eq!(code, 0, "{}: should exit 0, stderr: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// `for mutate` writes back however the body ends.
//
// `continue` and `break` reached the writeback through dedicated blocks; leaving
// by returning didn't go through anything, so that iteration's write was dropped
// — `return item` handed back the new value and left the collection untouched.
// `try` propagating out of the body is a return too (#650).
#[test]
fn a_return_out_of_for_mutate_still_writes_back() {
    let expected = concat!(
        "return: 101 101 2\n",
        "break: 101 101 2\n",
        "try: nope 101 2\n",
    );
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "for_mutate_return_writeback.rk");
        assert_eq!(code, 0, "{}: should exit 0, stderr: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// A program type reusing a stdlib type's name keeps its own method.
//
// rask#258 was this on native. It came back on the interpreter once the
// interpreter started running `stdlib/*.rk` as well: registration is
// last-writer-wins and the stdlib was going in last, so the stdlib enum's
// `message` overwrote the user struct's and ran `match self` against it.
// tests/suite/t56_shadowed_type_names.rk covers it too, but only
// tests/differential.sh runs that, and this needs to fail under `cargo test`.
#[test]
fn a_program_type_may_reuse_a_stdlib_name() {
    let expected = "user: boom\nio: /tmp/x\n";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "program_shadows_stdlib_name.rk");
        assert_eq!(code, 0, "{}: should exit 0, stderr: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// `.clone()` where the receiver's type isn't known yet.
//
// The checker's `clone` arm short-circuits: a clone returns its receiver's type,
// so unifying the two settles inference and it answers there. That's before the
// code that files a deferred constraint for a still-unresolved receiver, so an
// unresolved one got no dispatch target and nothing came back to give it one.
// A closure parameter in a fused iterator chain is exactly that case — its type
// comes from the chain's element type — and lowering failed with `method `clone`
// on receiver of unresolved type`. Every other method works, because every other
// method goes through the deferred path.
#[test]
fn clone_dispatches_when_the_receiver_type_arrives_late() {
    let expected = "2 one 2\n";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "clone_in_fused_chain.rk");
        assert_eq!(code, 0, "{}: should exit 0, stderr: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

#[test]
fn json_encode_uses_the_rask_encoder_on_both_backends() {
    let expected = concat!(r#"["a\"b",1,2.5,false,null,[7]]"#, "\n");
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "json_encode_one_encoder.rk");
        assert_eq!(code, 0, "{}: should exit 0, stderr: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// std.collections/C2 (#666): `try_push` was declared to return
// `void or PushError<T>` and `PushError` was never declared anywhere, so the
// rejected value it promised to hand back could not be named, matched or read.
// The family is now `GrowError<T>`, and a generic error type survives being the
// error branch of `T or E` on both backends.
#[test]
fn grow_error_carries_the_rejected_value_on_both_backends() {
    assert_native_eq_interp("grow_error_family.rk", "4217ok");
}

// type.errors/ER16a (#647): `try` attaches to the fallible step of a postfix
// chain, not to the whole chain. `try read_file(p).len()` used to be read as
// `try (read_file(p).len())` and failed with "no method `len` on
// `string or IoError`"; it means `(try read_file(p)).len()`.
#[test]
fn try_attaches_to_the_fallible_step_of_a_chain() {
    assert_native_eq_interp("try_chain_placement.rk", "808080031608080");
}

// type.primitives/CV1a, CV2 (#649): narrowing never happens implicitly. A
// method argument is a directional position like any other, and an array
// literal's element type is the one every element fits — `[small_u8, big_u64]`
// used to take `u8` and store 300 as 44 natively while the interpreter kept 300.
#[test]
fn no_implicit_narrowing_in_arguments_or_joins() {
    assert_native_eq_interp("no_silent_narrowing.rk", "7,300,7,7,300");
}

// std.collections/CP1-CP3, C2 (#666): a bounded vector refuses to grow past its
// bound, and `try_push` hands the rejected value back rather than panicking —
// which is what the growth error carries a payload for. A capacity hint
// (`with_capacity`) is not a bound.
#[test]
fn a_bounded_vec_hands_back_what_it_wont_take() {
    assert_native_eq_interp("bounded_vec.rk", "true22true0302false3417");
}

// std.collections/C2: `push` past the bound panics on both backends, and
// nothing after it runs.
#[test]
fn push_past_the_bound_panics_on_both_backends() {
    let (nout, ncode) = run_native("bounded_vec_push_full.rk");
    let (iout, icode) = run_interp("bounded_vec_push_full.rk");
    assert_eq!(ncode, 101, "native should panic at the bound: {}", nout);
    assert_eq!(icode, 101, "interp should panic at the bound: {}", iout);
    assert!(!nout.contains("99"), "native ran past the panic: {}", nout);
    assert!(!iout.contains("99"), "interp ran past the panic: {}", iout);
}

// #659 family: `r is MyErr.Bad` names a variant of the error enum, which lives
// one layer below the value's own ok/err tag. Native compared the variant tag
// against the outer tag, so `Bad` (variant 0) matched the *ok* tag 0 and the
// answer was wrong for every case — `match` had the same mixup in #677 and got
// a two-level switch; the three `is` sites never did.
#[test]
fn is_on_an_error_variant_reads_the_inner_tag_on_both_backends() {
    let expected = "\
bad is Bad:      true
bad is Worse:    false
worse is Bad:    false
worse is Worse:  true
ok is Bad:       false
ok is Worse:     false
if: ok skipped the Bad arm
if: bad took the Bad arm
bad is MyErr:    true
ok is MyErr:     false
eof is Eof:      true
eof is NotFound: false
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture_no_stdin(mode, "is_error_variant.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// structure.modules/IM2: a dotted import binds its last segment, so
// `import std.math` names the math module. The interpreter special-cased
// `std.reflect` alone and read every other `std.*` form as a member of `std`,
// binding nothing — the program compiled natively and died at runtime on the
// interpreter with "type math has no method 'ln'".
#[test]
fn a_dotted_stdlib_import_binds_the_module_on_both_backends() {
    let expected = "\
ln(16) = 2.772588722239781
to_degrees = 0
read at eof is Eof: true
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture_no_stdin(mode, "import_std_module.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// A value going into a container's element slot widens like any other argument
// position, and reading one back uses the *declared* element type. Three bugs
// stacked here: `v.push(1)` on a `Vec<i32?>` stored a bare int (builtin
// collection methods have no declared parameter to coerce against); the element
// type was then tracked from whichever push came last, so `push(1)`,
// `push(none)`, `push(3)` recorded `i32`; and the payload rebind from
// `if x? { … }` outlived its block, so the next `x` read a tag out of a bare
// slot. Native segfaulted on three elements but not two.
#[test]
fn a_vec_of_optionals_reads_back_what_went_in_on_both_backends() {
    let expected = "\
len=3
present 1
absent
present 3
[0]=1 [1]=-1 [2]=3
after set [1]=9
map a present=true
chain=8
chain all none=99
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "vec_of_optionals.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// The payload rebind `if x?` installs is scoped to the branch. It used to leak
// past the closing brace, so a second `if x?` on the same variable tested a tag
// that wasn't there.
#[test]
fn a_presence_rebind_does_not_outlive_its_block() {
    let expected = "first block\nsecond block\nas option: 5\nbound: 5\ndone\n";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "presence_rebind_scope.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// #699: `reflect.fields<T>()` inside a generic function needs to know what `T`
// became at the call. Native monomorphizes, so `T` is already concrete by the
// time MIR unrolls the loop; the interpreter doesn't, and the name reached
// reflect as the literal "T" — "not a struct type". It records per-call type
// bindings now, read off the arguments, with PC1's implicit `value: T` counting
// as a declaration.
#[test]
fn reflect_through_a_generic_function_agrees_on_both_backends() {
    let expected = "x y \ntext \ndirect:x direct:y \n";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "reflect_through_generic.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// An `if` expression handed to a call is in value position, whatever position
// the call is in. `in_stmt_expr` — the flag that makes a statement's trailing
// `if` answer void — reached the arguments, so `out.push(if b { "1" } else { "0" })`
// as a bare expression statement was "expected `string`, found `void`" while
// `let s = out.push(…)` compiled. Found in examples/lsm_database.
#[test]
fn an_if_expression_can_be_a_call_argument_on_both_backends() {
    let expected = "one\nzero\nbuilder: 10\nvec: yes\nstmt then\n";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "if_expr_as_argument.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// ctrl.panic/O4 + F1: a detached task's panic reaches stderr and names the task.
// Native prefixed `task N panic at`; the interpreter printed the bare message
// with no task id, and (before #748) its own `panic: ` in place of the location.
#[test]
fn a_detached_panic_is_reported_the_same_on_both_backends() {
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "detached_panic_report.rk");
        assert_eq!(code, 0, "{}: a detached task's panic doesn't kill main: {}", mode, stderr);
        assert_eq!(stdout, "main still running\n", "{}", mode);
        let report = stderr.trim_end();
        assert!(report.starts_with("task 1 panic at ")
                && report.ends_with("detached_panic_report.rk:13: detached boom"),
            "{}: stderr should name the task, the line, and the message: {:?}", mode, stderr);
    }
}

// type.generics/HA1: the Map key bound is a real `Hashable` check, not a
// hand-written float test. Each rejected kind gets the way out that fits it —
// there is no `extend` block you can write for a tuple, and no field to fix on a
// newtype (#812).
#[test]
fn a_map_key_that_is_not_hashable_is_rejected_per_kind() {
    let (failed, out) = compile_error_output("map_key_hashable.rk");
    assert!(failed, "an unhashable Map key must be rejected: {}", out);
    assert_eq!(out.matches("error[E0834]").count(), 3, "three bad keys, no more: {}", out);
    // The newtype is told about its clause, the float about its bits, the struct
    // about a declared conformance.
    assert!(out.contains("`Id` is not Hashable"), "{}", out);
    assert!(out.contains("implements Equal, Hashable"), "{}", out);
    assert!(out.contains("`f64` is not Hashable"), "{}", out);
    assert!(out.contains("`x.to_bits()`"), "{}", out);
    assert!(out.contains("`Floaty` is not Hashable"), "{}", out);
    assert!(out.contains("Floaty implements Hashable"), "{}", out);
    // The two good keys stay good.
    assert!(!out.contains("`Plain`"), "an all-Hashable struct is a key: {}", out);
    assert!(!out.contains("`Tag`"), "a newtype that lists Hashable is a key: {}", out);
}

// type.generics/HA4: floats aren't Hashable, so `to_bits()` is how a float
// becomes a Map key — the caller decides what "the same key" means rather than
// inheriting `NaN != NaN`. `Map<f64, V>` itself is rejected
// (tests/compile_errors/float_map_key.rk); this is the way through.
#[test]
fn a_float_keys_a_map_through_its_bits_on_both_backends() {
    let expected = "\
len=2
1.5 -> one-point-five
-2.25 -> minus-two-and-a-quarter
same key: true
different: false
bits(1.5)=4609434218613702656
nan -> nan
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "float_key_by_bits.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// std.bits P3: a reader walks its buffer in linear time. A million reads
// finish in milliseconds; the old copy-the-rest reads would take hours.
#[test]
fn a_million_bits_reads_are_linear() {
    let (stdout, stderr, code) = run_capture("--native", "bits_reader_million.rk");
    assert_eq!(code, 0, "{}", stderr);
    // 142857 runs of 0..7 sum to 21 each; the millionth byte is 0.
    assert_eq!(stdout, "total=2999997 fast=true\n");
}

// type.sequence SEQ28–SEQ31: a materializing terminal names what it builds.
// `collect()` is gone; `to_vec()`, `to_map()` and `join(sep)` are the three
// targets, and `to_map`/`join` were missing from the Iterator surface entirely —
// only `Vec` had a `join`, and nothing had `to_map`.
#[test]
fn sequence_terminals_build_what_they_name_on_both_backends() {
    let expected = "\
to_vec: 3 alice carol
to_map: 3
  1 -> alice
  3 -> carol
collide: 1
  0 -> carol
join: alice, bob, carol
filtered to_map: 2
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "sequence_terminals.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// type.sequence SEQ48: a collection filling a `Sequence<T>` struct field, array
// element or variant payload becomes a sequence, the same as an argument does.
// Fields and elements skipped the coercion and were refused with E0308 (#2427).
/// A value filling a tuple element, a repeat array or a generic struct's
/// field gains its optional layer, widens or starts a sequence there, as it
/// does in a listed array element (#2429).
#[test]
fn a_value_fills_tuple_repeat_and_generic_slots_on_both_backends() {
    let expected = "\
optional sequence: 6
tuple sequence: 6 4
boxed sequence: 6
tuple optional: 5 3
repeat optional: 7
repeat widened: 400
tuple widened: 200 7
boxed optional: 9
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "values_fill_tuple_and_repeat_slots.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

#[test]
fn a_collection_fills_a_sequence_field_element_or_payload_on_both_backends() {
    let expected = "\
field: 6
elements: 36
payload: 30
over a parameter: 6
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "sequence_in_a_slot.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// type.structs FD1/FD2: a field default is an expression, so what gets
// substituted needs the defaults pass run over it too. `inner: Inner = Inner {}`
// was rejected as missing Inner's field — the defaults table is snapshotted
// before the walk, so the copy handed to the call site was un-desugared. The
// same literal in a function body always worked (#311).
#[test]
fn a_field_default_gets_its_own_defaults_filled_on_both_backends() {
    let expected = "\
o: 7 middle 8080 tags=0
p: 7 middle 1
q: 7 given 8080
direct: 7
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "nested_field_defaults.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// #308: a comparison between integers of different signedness is answered by
// value. Both operands widen to a 64-bit slot but don't read the same way there,
// so one instruction can only be right for one case: native compared as unsigned
// and said `5 > -1` was false, the interpreter compared as signed and said
// `u64::MAX > 1` was false.
#[test]
fn a_mixed_signedness_comparison_is_answered_by_value_on_both_backends() {
    let expected = "\
u64 5  >  i32 -1 : true
u64 5  <  i32 -1 : false
i32 -1 <  u64 5  : true
i32 -1 >  u64 5  : false
u64 5  == i32 -1 : false
u64 5  != i32 -1 : true
u64 max >  i32 1 : true
u64 max <  i32 1 : false
i32 1   <  u64 max: true
u64 5  == i32 5  : true
u64 5  >= i32 5  : true
u64 5  <= i32 5  : true
u64 3  <  u64 7  : true
i32 -5 <  i32 -2 : true
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "mixed_sign_compare.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// A `char` is a Unicode scalar, which `len()` (bytes) and `char_at(i)` (scalars)
// already agree on. Native's `chars()` walked bytes, so `"aöb".chars()` yielded
// four items and printed the halves of `ö` as Latin-1 — `[a][Ã][¶][b]`. Silent
// mojibake for any non-ASCII text.
#[test]
fn string_chars_yields_scalars_on_both_backends() {
    let expected = "\
ascii:      len=3 chars=3
two-byte:   len=4 chars=3
three-byte: len=5 chars=3
four-byte:  len=6 chars=3
round-trip: [a][ö][b]
code points: 97 246 98 
char_at(1)=ö
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "string_chars_scalars.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// `min`/`max` were the only iterator terminals with no native lowering, so
// `v.iter().min()` reached codegen as a call to `Vec_iter` — "Function not
// found". The fused loop keeps the running extreme, which has to start empty
// rather than at zero, or an all-negative sequence answers 0.
#[test]
fn iter_min_and_max_are_fused_on_both_backends() {
    let expected = "\
min=-3 max=11
empty min=999 max=999
one min=7 max=7
mapped max=3
filtered min=5
neg min=-9 max=-2
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "iter_min_max.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// An array literal of by-value aggregates segfaulted on any element read. The
// slots are elem_size apart, so the value belongs *in* the slot, but the store
// wrote one word (the source pointer) and the read loaded a word and treated it
// as a pointer. A `string` element really is a pointer, so it keeps the word
// store — hence struct/enum/tuple rather than "is an aggregate".
#[test]
fn an_array_of_aggregates_reads_back_on_both_backends() {
    let expected = "\
ps[0]=(1,2) ps[2]=(5,6)
total=21
area=12
area=15
area=0
indexed area=15
pairs[1]=(3,4)
names[0]=alice names[2]=carol
joined=alice,bob,carol,
nums[1]=20
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "array_of_aggregates.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// `let fs = Vec.from(…)` then `fs.len()` failed with "no method `len` found for
// type `fs`". The method-call checker tried its namespace routes without asking
// whether a local of that name existed, so an unimported module name beat the
// variable. Imported module names can't be shadowed at all (IM8, E0911), so a local
// always means "no module here".
#[test]
fn a_variable_named_after_a_module_wins_on_both_backends() {
    let expected = "\
fs=3
time=4
cli=0
param=2
http=1
v=1
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "module_name_as_variable.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// `func lenof<T>(items: Vec<T>)` called with two element types died in codegen
// with DuplicateDefinition("lenof$_"): `T` never bound, so both instantiations
// mangled to the same name. Unify had no case for a container that's resolved on
// one side and spelled by name on the other, which is exactly how a call's
// argument meets its signature.
#[test]
fn a_type_param_inside_a_container_binds_on_both_backends() {
    let expected = "\
len=2 1
len=2 2
first=3
first word=pear
biggest=9
biggest word=pear
maps=0 0
annotated=3
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "generic_through_container.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// `One<i64> { only: 9 }` segfaulted natively: a generic type's layout is stored
// under its base name, so the literal found none, its temp was typed `ptr`
// instead of the struct, and the field store wrote through an uninitialised
// pointer. The retry is only for names in literal position — a stripped
// `Vec<Ctr>` in a type string matches anything else called `Vec`.
#[test]
fn a_generic_struct_literal_with_type_args_works_on_both_backends() {
    let expected = "\
turbofish=9
annotated=5 bare=7
pair=1 one
swapped=one 1
string=hi
holder=4
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "generic_struct_turbofish.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// `r is ParseError` on a `T or (ParseError | DivError)` used to be answered by
// the Result's own tag — first member read as Ok, second as Err — so every error
// claimed to be whichever member was listed second, silently. And `e.message()`
// on the union failed to lower at all. The union now carries its member index
// alongside the payload: `is Member` tests both layers, and dispatch switches on
// the index. Three members, so "the second one" can't accidentally be right.
#[test]
fn a_union_error_names_its_member_on_both_backends() {
    let expected = "\
parse: true false
div:   false true
ok:    true false false
value=21
a: true false false
b: false true false
c: false false true
d: true
plain: true
msg: parse error: not a number
msg: division by zero
msg: ok(21)
msg3: parse error: not a number
msg3: division by zero
msg3: over 10
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "union_error_member.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// Three native `any Interface` bugs in one program (#764 and neighbours):
// `let a: (any Shape)? = c as any Shape` read back as `none` because MIR's type
// resolver made an interface object named "Shape?" instead of an Option; `return none`
// from a `-> (any Shape)?` (and `return Nope {}` from a `-> (any Shape) or Nope`)
// asked for a vtable on a value that doesn't implement the interface; and an interface
// object declared after a loop was dropped on the loop's back-edge, so the second
// iteration double-freed.
#[test]
fn a_interface_object_in_an_optional_survives_on_both_backends() {
    let expected = "\
a = circle 12.56
b = none
pick(0) = circle 12.56
pick(1) = square 9
pick(2) = none
c = square 16
d = nope
e = shape
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "interface_object_optional.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// An `own` closure capturing a Copy *parameter* inside a branch reported the
// parameter maybe-moved at the next use (#768). The Copy check read
// `binding_types`, which holds only let/mut bindings, so a parameter looked
// non-Copy. `Link<T>` needed one more step: resolving a parameter's type string
// gave up on any generic spelling, so it never reached the rule that makes a
// link Copy.
#[test]
fn a_closure_capturing_a_copy_param_on_both_backends() {
    let expected = "\
scalar=kept=2 n=2
scalar no branch=kept=0 n=2
kept=1 id=20
kept=0 id=10
nocopy=1
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "closure_capture_of_param.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// The interpreter died at ~245 nested calls by overflowing the host stack —
// SIGABRT, nothing printed, no exit code — where native manages millions (#759).
// It now moves onto a fresh stack instead of stopping at the end of one, so the
// depth is bounded by memory rather than by a single thread's stack. 1,000 is
// past the old cliff and inside what a debug build reaches too.
#[test]
fn deep_recursion_runs_on_both_backends() {
    let expected = "\
down=1000
even=true odd=true
sum=500500
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "deep_recursion.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// Unbounded recursion is a panic naming where it ran out of stack, exit 101,
// not a vanished process (#759). Both backends run the same code and hit the
// same stack guard, so they report it the same way.
#[test]
fn runaway_recursion_is_reported_not_aborted() {
    for mode in ["--native", "--interp"] {
        let (stdout, stderr, code) = run_capture(mode, "runaway_recursion.rk");
        let out = format!("{}{}", stdout, stderr);
        assert_eq!(code, 101, "{mode}: should exit 101, not abort: {out}");
        assert!(out.contains("runaway_recursion.rk:6: stack overflow"), "{mode}: {out}");
    }
}

// `r is MyErr.Worse as w` was rejected as "not a branch of `i64 or MyErr` — this
// test can never be true", while the bare `is MyErr.Worse` right next to it
// worked. The two spellings take different paths: the bare one is a constructor
// pattern and skips the branch check, the bound one is a type pattern and was
// compared against the scrutinee's own branches, which never include a variant
// name. `match` has always dispatched at variant granularity on a `T or E`
// (#766). Three halves: the checker accepts it and types the binder as the
// variant's payload, the interpreter matches the inner variant instead of
// descending past it, and MIR reads at the variant's offset inside the err payload
// rather than binding the whole error.
#[test]
fn is_on_an_error_variant_binds_its_payload_on_both_backends() {
    let expected = "\
0: ok(7)
1: bad
2: worse(disk)
3: code(42)
4: pair(sector,9)
whole: worse: disk
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "is_error_variant_payload.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// Case conversion was ASCII-only natively: `"aöb".to_uppercase()` came back
// `AöB`, and Greek was left untouched entirely (#779). The native tables are now
// generated from Rust's own Unicode data — the same source the interpreter uses —
// so the one-to-many mappings come along too: `ß` uppercases to `SS`, and `İ`
// lowercases to `i` plus a combining dot, growing in both bytes and scalars.
#[test]
fn unicode_case_conversion_agrees_on_both_backends() {
    let expected = "\
AÖB aöb
αβγδεζ ΑΒΓΔΕΖ
ПРИВЕТ привет
STRASSE len 7->7
dotted len 2->3 chars 2
AÑO-ΔΕΛΤΑ-ТЕСТ-ABC
año-δελτα-тест-abc
HELLO, WORLD! 123 / hello, world! 123
empty [][]
ß up S lo ß
ö up Ö lo ö
Α up Α lo α
a up A lo a
1 up 1 lo 1
";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "unicode_case.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, expected, "{}", mode);
    }
}

// A method on a generic type gets one body per receiver instantiation, so an
// aggregate type argument reads back whole through it — `extend One<A>` used to be
// a single body that couldn't serve both an 8-byte and a 24-byte `self`, and the
// aggregate was refused (#781, #814).
#[test]
fn generic_struct_with_an_aggregate_type_arg_and_methods() {
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "generic_aggregate_type_arg.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert_eq!(stdout, "5\n1\n", "{}", mode);
    }
}

// type.primitives/CV1a: int→float is never implicit, and nothing enforced it for
// arithmetic. `i64 + f64` type-checked; native took the left operand's type and
// dropped the float, so `5 + 0.5` answered `5`, while the interpreter refused the
// same program at runtime (#816).
#[test]
fn error_int_float_arithmetic() {
    let (failed, out) = compile_error_output("int_float_arithmetic.rk");
    assert!(failed, "mixing an integer and a float must be rejected: {}", out);
    assert_eq!(out.matches("error[E0401]").count(), 4, "one per operator: {}", out);
    assert!(
        out.contains("one is an integer, the other a float"),
        "should say which is which: {}", out,
    );
    assert!(
        out.contains("x.round<f64>()"),
        "should suggest the conversion: {}", out,
    );
}

// mem.ownership/O12: handing on part of a value this frame owns moves that
// part out and leaves the rest usable; assigning it back makes the value whole.
// Each case used to be E0909, and `if o? as t { keep.push(t) }` compiled and
// read an emptied vector afterwards (#2251).
#[test]
fn parts_move_out_of_owned_values() {
    assert_native_eq_interp(
        "parts_move_out.rk",
        "1 h1 h1\n2:1\n3:1\n1 0 7\n2 4\n5 true\n6:2\n10 10 pb 11\n12 2\nh13\n14\n1 15 1 15 1\n17 1\nh8 2 2 15\n20 2 0 21 17\n",
    );
}

// mem.ownership/O13: a part read after it moved out, or its value used whole,
// one site per way of saying it.
#[test]
fn error_part_moved_out() {
    let (failed, out) = compile_error_output("part_moved_out.rk");
    assert!(failed, "a read of a moved-out part must be rejected: {}", out);
    assert_eq!(out.matches("error[E0959]").count(), 23, "twenty-three sites, no more: {}", out);
    for said in [
        "`r.body` was moved out, so there's nothing to read",
        "`r` is used whole, but `r.body` was moved out of it",
        "`size` reads `r.body`, which is empty here",
        "may have been moved out on the way here",
        "was moved out on the loop's previous pass",
        "`pair.1` moved into `list` here",
        "part of `o` may have been moved out",
        "`v` is bound to `o`'s value",
        "`finish` took `j.bag` here",
        "the closure gets `r.body` and `r` whole at once",
        "`t.0.0` moved into `x` here",
        "read `x` instead",
        "`r.body` moved into `body` here",
        "the pattern bound `body` to `r.body`",
        "`push` took `x` here",
        "assign `t.0` a new value before this line",
        "can't write into `t.req`: it was moved out",
        "the pattern bound `b` to `t.0.1`",
    ] {
        assert!(out.contains(said), "should say {:?}: {}", said, out);
    }
}

// mem.borrowing/S5: writing over a field frees what a view of it reads. A
// `let old = p.f` the refill doesn't always follow stays a view, and reading it
// after the refill read freed storage natively (#1838).
#[test]
fn error_field_view_outlives_replace() {
    let (failed, out) = compile_error_output("field_view_outlives_replace.rk");
    assert!(failed, "a view read after its field was replaced must be rejected: {}", out);
    assert_eq!(out.matches("error[E0958]").count(), 16, "sixteen sites, no more: {}", out);
    assert_eq!(out.matches("error[E0959]").count(), 2, "two reads of an emptied field: {}", out);
    assert!(out.contains("written over while"), "should say what happened: {}", out);
}

// mem.parameters/PM2: a `mutate` parameter is still there when the call returns,
// so one that was consumed has to have been replaced. Consuming it *is* allowed —
// that's the difference from a plain borrow — and nothing checked that anything
// went back, so `drain(mutate b)` handed the caller a hole (#815).
#[test]
fn error_mutate_param_left_empty() {
    let (failed, out) = compile_error_output("mutate_param_left_empty.rk");
    assert!(failed, "a consumed `mutate` parameter must be replaced: {}", out);
    assert_eq!(out.matches("error[E0836]").count(), 3, "three sites, no more: {}", out);
    assert!(
        out.contains("this `try` can return early, before `b` is put back"),
        "a refill after a `try` names the `try` (#2155): {}", out,
    );
    assert!(!out.contains("`refill_before_try`"), "refilling before the `try` is fine: {}", out);
    assert!(
        out.contains("didn't put anything back"),
        "should say what's missing: {}", out,
    );
    assert!(
        out.contains("on some paths"),
        "the one-path case reads differently: {}", out,
    );
    assert!(
        out.contains("is declared `mutate`"),
        "should point at the declaration: {}", out,
    );
    // Consume-and-replace is the legitimate pattern and must not be flagged.
    assert!(!out.contains("`flush_into`"), "replace is fine: {}", out);
    assert!(!out.contains("`consume`"), "and so is `take`: {}", out);
}

// A closure can't give away what it captured (mem.closures/CM4, #1318). The
// fix names both ways out, as code: a `take` parameter, and a task block for
// work that runs once. E0891's fix line once said `own ||`, which no longer
// parses (#1361).
// The fixture's legal case takes its `Conn` as a parameter and must stay clean.
#[test]
fn error_closure_consumes_borrowed_capture() {
    let (failed, out) = compile_error_output("linearity_exits.rk");
    assert!(failed, "{}", out);
    assert_eq!(out.matches("error[E0891]").count(), 1, "the `take` parameter must compile: {}", out);
    assert!(!out.contains("own ||") && !out.contains("`own`"), "still suggests `own`: {}", out);
    assert!(out.contains("|take c: Conn| { … }"), "the fix should show a `take` parameter: {}", out);
    assert!(out.contains("spawn { … }"), "the fix should show a task block: {}", out);
    assert!(!out.contains("spawn_with"), "`spawn_with` is gone: {}", out);
    assert!(!out.contains("c.clone()"), "a resource has no copy to offer: {}", out);
}

// The carrying side of the same rule: a returned closure and one a `take`
// keeps (#1318), and one that gives away a variant's payload (#2396). Each
// consumption is one E0891 or E0907, and the legal shapes
// beside them stay clean.
#[test]
fn error_carrying_closure_consumes_capture() {
    let (failed, out) = compile_error_output("closure_consumes_capture.rk");
    assert!(failed, "{}", out);
    assert_eq!(out.matches("error[E0891]").count(), 4, "{}", out);
    assert_eq!(out.matches("error[E0907]").count(), 1, "{}", out);
    assert!(out.contains("`b.clone()`"), "a non-linear capture can offer a copy: {}", out);
}

// A task block isn't a closure: it runs once, so it may consume what it
// captures, and a resource it captures is its to consume on every path
// (conc.async/S6, #1318). One that only reads it is one error, not a leak at
// the `return` and another at the block's end; the task that closes its
// resource and the one that gives a `Vec` away compile.
#[test]
fn error_task_leaves_capture_unconsumed() {
    let (failed, out) = compile_error_output("task_leaves_capture_unconsumed.rk");
    assert!(failed, "{}", out);
    let errors = out.matches("error[").count();
    assert_eq!(errors, 1, "one mistake, one error: {}", out);
    assert!(out.contains("`c`"), "{}", out);
    assert!(!out.contains("E0891"), "a task block may consume its captures: {}", out);
}

// The closure spellings of a task are gone (E0915). Each one names the block
// form as its fix, with the value `spawn_with` was handed named in it.
#[test]
fn error_spawn_closure_form() {
    let (failed, out) = compile_error_output("spawn_closure_form.rk");
    assert!(failed, "{}", out);
    assert_eq!(out.matches("error[E0915]").count(), 4, "{}", out);
    assert!(out.contains("spawn { … }"), "{}", out);
    assert!(out.contains("Thread.spawn { … }"), "{}", out);
    assert!(out.contains("ThreadPool.spawn { … }"), "{}", out);
    assert!(out.contains("spawn { … n … }"), "the handed value is named: {}", out);
}

// A linear value can't be carried at all: nothing in the closure could ever
// consume it (E0913). The message points at a `take` parameter, with the
// value's type filled in, and at a task block for work that runs once.
#[test]
fn error_closure_carries_linear_capture() {
    let (failed, out) = compile_error_output("closure_carries_linear_capture.rk");
    assert!(failed, "{}", out);
    assert_eq!(out.matches("error[E0913]").count(), 2, "{}", out);
    assert!(out.contains("|take c: Conn| { … }"), "{}", out);
    assert!(out.contains("|take h: Heap<i64>| { … }"), "{}", out);
    assert!(out.contains("spawn {"), "{}", out);
    assert!(!out.contains("error[E0805]"), "a refused capture is one error, not a leak too: {}", out);
}

// A closure that stays borrows its non-Copy captures, so it can't hand one
// back or give one to a `take` (#1449). Three returns and one consume, and the
// legal shapes below them stay clean.
#[test]
fn error_closure_returns_borrowed_capture() {
    let (failed, out) = compile_error_output("closure_returns_borrowed_capture.rk");
    assert!(failed, "{}", out);
    assert_eq!(out.matches("error[E0907]").count(), 3, "{}", out);
    assert_eq!(out.matches("error[E0891]").count(), 1, "{}", out);
    assert!(out.contains("`b.clone()`"), "the fix should be a copy: {}", out);
}

// mem.parameters/PM1 with mem.linear/L1: a parameter the caller only lent out
// can't be given away. This made "consumed exactly once" false in the shipped
// compiler — the interpreter caught the double-consume with a runtime flag, and
// native, which has no flag, closed a live `@resource` twice (#804).
//
// A `mutate` parameter is deliberately still allowed to be consumed: exclusive
// access means taking the value out and writing a replacement back is the point.
#[test]
fn error_consume_borrowed_param() {
    let (failed, out) = compile_error_output("consume_borrowed_param.rk");
    assert!(failed, "giving away a borrowed parameter must be rejected: {}", out);
    assert_eq!(out.matches("error[E0835]").count(), 3, "three sites, no more: {}", out);
    assert!(
        out.contains("borrowed, not owned"),
        "should say the parameter isn't owned: {}", out,
    );
    assert!(
        out.contains("`close` takes ownership") && out.contains("`eat` takes ownership"),
        "should name what the value was handed to: {}", out,
    );
    assert!(
        out.contains("is declared as a borrowed parameter"),
        "should point at the declaration: {}", out,
    );
    assert!(
        out.contains("take c: "),
        "should suggest `take` on the declaration: {}", out,
    );
    // `take` on the declaration is the fix, so that function must not be flagged.
    assert!(!out.contains("`proper`"), "a take parameter is fine: {}", out);
    // #818: storing a borrowed parameter into a field is the same give-away, and
    // used to be reported as a borrow conflict about a mutation that wasn't there.
    assert!(
        out.contains("cannot give away `next`") && !out.contains("E0802"),
        "storing into a field is a give-away, not a borrow conflict: {}", out,
    );
}

// A resource read out of a place the function doesn't own, then closed, handed
// to a `take` parameter or returned: a field of a borrowed parameter at any
// depth, a vector element, a loop item, a rack node's field through a link.
// `rask check` passed all of these, native closed the `Conn` twice and the
// interpreter panicked "resource already consumed" (#2217).
// `eat(h.r!)` with `h` borrowed was reported twice, as a field view handed
// to `eat` (E0909) and as a borrowed part given away (E0899).
#[test]
fn error_field_view_given_away_once() {
    let (failed, out) = compile_error_output("field_view_stored.rk");
    assert!(failed, "{out}");
    let line = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tests/compile_errors/field_view_stored.rk"))
        .unwrap()
        .lines()
        .position(|l| l.contains("return eat(h.r!)"))
        .unwrap()
        + 1;
    let at: Vec<_> = error_sites(&out).into_iter().filter(|(l, _)| *l == line).collect();
    assert_eq!(at, vec![(line, Some("E0909".to_string()))], "{out}");
}

// mem.ownership/O14, O15: a value that can't lose a part says why, and the fix
// fits the reason: a swap for a `mutate` parameter, `take` for a borrowed one.
#[test]
fn error_field_view_stored_says_why_it_stays() {
    let (failed, out) = compile_error_output("field_view_stored.rk");
    assert!(failed, "{out}");
    for said in [
        "`src` is a `mutate` parameter: the caller gets it back whole",
        "swap a replacement in: `let items = src.items`, then `src.items = …`",
        "`src` is borrowed: the caller still owns it",
        "A `take src` parameter could give `src.items` away",
        "`h` is a `Heap`: its payload moves out only by `mut x = *h`",
        "`c` is a `@resource` `Conn`: it moves whole",
        "`push` takes `src.items`, which `src` still holds",
        "`push` takes `t.0`, which `t` still holds",
        "`push` takes `bags[0].items`, which `bags` still holds",
        "`push` takes `items`, which `h` still holds",
        "hand on a copy: `items.clone()`",
        // #2658: the whole written place, not the first field on its path.
        "`h.u.v` and `n.v` would be the same `Vec<i64>`",
        "`h.u.v = n.v.clone()`",
        "`*hv` and `src.v` would be the same `Vec<i64>`",
        "`*hv = src.v.clone()`",
    ] {
        assert!(out.contains(said), "should say {said:?}: {out}");
    }
}

#[test]
fn error_consume_lent_part() {
    let (failed, out) = compile_error_output("consume_lent_part.rk");
    assert!(failed, "{out}");
    let mut sites = error_sites(&out);
    sites.retain(|(_, c)| c.is_some());
    let e = |line| (line, Some("E0994".to_string()));
    assert_eq!(sites, vec![e(34), e(39), e(44), e(49), e(54), e(56), e(59), e(65), e(68), e(84), e(89), e(97), e(103), e(120), e(126), (148, Some("E0899".to_string())), e(155), e(172), e(179), e(186), (194, Some("E0899".to_string())), e(218), e(226), e(250), e(256)], "{out}");
    assert!(out.contains("put a new value back before returning: `s.c = …`"), "a `mutate` part's fix is refilling it: {out}");
    assert!(out.contains("`take s: …` in the signature"), "a borrowed parameter's fix is `take`: {out}");
    assert!(out.contains("`let e = v.remove(i)`"), "an element's fix is taking it out: {out}");
    assert!(out.contains("`let n = rack.take(a)`"), "a node's fix is taking it out of the rack: {out}");
    assert!(out.contains("`v.consume(|take s| …)`"), "a loop item's fix is a consuming walk: {out}");
    assert!(out.contains("`let v = m.take()`"), "a `Shared` payload's fix is taking it out of the box: {out}");
    assert!(out.contains("`let e = m.remove(key)`"), "a map entry's fix is removing it: {out}");
}

// mem.linear/L1 and L3 for an `Owned` local. `own` allocates and there is exactly
// one owner who consumes it exactly once; nothing checked that, which stopped
// mattering only because `drop` didn't exist. It does now (#739), so leaking a box
// left the allocation unfreed and dropping one twice compiled and then aborted the
// process with a double free (#819).
//
// `Owned<T>` erases to `T` in the checker so OW5's transparency works, so there's
// no type to look at — the `own` in the source is the signal, and the box is linear
// however small its payload.
#[test]
fn error_heap_not_consumed() {
    let (failed, out) = compile_error_output("heap_not_consumed.rk");
    assert!(failed, "an unconsumed `own` value must be rejected: {}", out);
    assert_eq!(out.matches("error[E0837]").count(), 2, "two leaks: {}", out);
    assert_eq!(out.matches("error[E0800]").count(), 2, "two second-consumes: {}", out);
    assert!(
        out.contains("allocated with `Heap(…)` and never dropped"),
        "should say what wasn't done: {}", out,
    );
    assert!(
        out.contains("fix: drop(p)"),
        "should suggest drop, not .close(): {}", out,
    );
    assert!(
        out.contains("is a Heap box — it was consumed there"),
        "the second consume should blame the box, not the copy threshold: {}", out,
    );
    assert!(
        !out.contains("copy threshold"),
        "a Heap box is linear whatever its payload's size: {}", out,
    );
}

// #827: a `@resource` inside an optional carried no obligation at all.
// `is_resource_type_name` looks the annotation up in the type table and `"Conn?"`
// isn't a name in it, and the annotated path never fell through to what the
// checker already knew about the initializer — so `mut c: Conn? = Conn { … }`
// compiled clean and leaked.
//
// The `? as` binding was the other half. OPT19 calls it "the payload read out of
// the scrutinee", which for a linear payload can only mean moved — so the binding
// holds the resource inside the branch and the optional doesn't hold it after.
// Both ends are tracked now, which is what makes the *closing* version compile:
// consuming the binding is what discharges the optional.
#[test]
fn error_optional_resource_not_consumed() {
    let (failed, out) = compile_error_output("optional_resource.rk");
    assert!(failed, "an unconsumed optional resource must be rejected: {}", out);
    assert_eq!(out.matches("error[E0805]").count(), 3, "exactly three leaks: {}", out);
    assert!(
        out.contains("resource `maybe` must be consumed"),
        "the optional binding itself: {}", out,
    );
    assert!(
        out.contains("resource `conn` must be consumed"),
        "the `? as` payload binding: {}", out,
    );
    assert!(
        out.contains("resource `c` must be consumed"),
        "a `none` binding that gets filled: {}", out,
    );
}

// #828: the obligation used to live on the binding alone, which can only be
// all-or-nothing. A holder owes each resource field separately now, so
// `p.a.close()` pays one debt and the other is still reported — by field path,
// which is also a better message than one naming a binding with no `close()`.
//
// The `is_copy` half is the same family: a `@resource` is never Copy, and
// `Conn { id: i64 }` is eight bytes of Copy field so it read as Copy. A Copy
// argument isn't consumed, so passing a connection to a `take` parameter
// consumed nothing and the caller was told it leaked what it had handed away.
#[test]
fn error_resource_field_debts() {
    let (failed, out) = compile_error_output("resource_field_debts.rk");
    assert!(failed, "an unpaid resource field must be rejected: {}", out);
    assert_eq!(out.matches("error[E0805]").count(), 3, "exactly three unpaid fields: {}", out);
    assert!(
        out.contains("resource `p.b` must be consumed"),
        "one of two fields closed leaves the other: {}", out,
    );
    assert!(
        out.contains("resource `w.conn` must be consumed"),
        "a single resource field is named by path: {}", out,
    );
    assert!(
        out.contains("resource `o.inner.conn` must be consumed"),
        "a nested path is named in full: {}", out,
    );
    assert!(
        !out.contains("resource `p` must"),
        "the holder isn't the thing that leaked: {}", out,
    );
}

// mem.value/CP2–CP6: a `@copies` declaration that can't copy fails on the
// declaration, naming the field and the size. Left to the use sites, a type
// that grew past 16 bytes would just start moving, and the errors would land
// in code nobody touched.
#[test]
fn error_copies_declarations() {
    let (failed, out) = compile_error_output("copies_declarations.rk");
    assert!(failed, "a `@copies` type that can't copy must not compile: {}", out);
    assert!(
        out.contains("`TooBig` is over the 16-byte cap") && out.contains("TooBig is 24 bytes"),
        "should name the type and its size: {}", out,
    );
    assert!(out.contains("WideNames is 32 bytes"), "two strings are 32 bytes: {}", out);
    assert!(
        out.contains("`Plain` has no `@copies`"),
        "a small unannotated field still moves: {}", out,
    );
    assert!(out.contains("`Vec<string>` owns heap memory"), "{}", out);
    assert!(out.contains("Wide's fixed fields alone are"), "a generic that can never fit: {}", out);
    assert!(out.contains("`Conn` is also a `@resource`"), "{}", out);
}

// What copies: `@copies` types, a generic one where the instantiation fits
// (CP5), payload-free enums and `string?`. Each value is used after being
// handed off, so the program only compiles if each hand-off copied.
#[test]
fn copies_rule_copies_on_both_backends() {
    for backend in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(backend, "copies_rule.rk");
        assert_eq!(code, 0, "{backend}: {stdout}{stderr}");
        assert_eq!(stdout, "1 2\n30 10\n4 4\nnorth north\n3 3\n", "{backend}: {stdout}");
    }
}

// #762: 128-bit arithmetic is checked like every other width, and the mechanism
// is different enough to pin on its own. Cranelift has no `umul_overflow` rule
// at `I128` and no division lowering at all, so multiply, divide and remainder
// are runtime calls handing back a status the caller branches on — a helper that
// quietly returned a wrapped result would look identical to a correct one in
// every test that doesn't overflow.
#[test]
fn i128_overflow_and_div_zero_panic_on_both_backends() {
    for (fixture, needle) in [
        ("i128_overflow_panics.rk", "overflow"),
        ("i128_div_zero_panics.rk", "division by zero"),
    ] {
        for backend in ["--interp", "--native"] {
            let (stdout, stderr, code) = run_capture(backend, fixture);
            let out = format!("{}{}", stdout, stderr);
            assert_ne!(code, 0, "{backend} {fixture} should not succeed: {out}");
            assert!(
                out.contains(needle),
                "{backend} {fixture} should say what went wrong: {out}",
            );
            assert!(
                !out.contains("unreachable"),
                "{backend} {fixture} must stop at the bad operation: {out}",
            );
        }
    }
}

// ctrl.panic/S7: both malformed `@tag` shapes used to compile and then fail at
// runtime — native wrote a duplicate JSON key, the interpreter dropped the tag.
// Neither needs a value to decide, so both are rejected at the declaration.
#[test]
fn error_tag_shape() {
    let (failed, out) = compile_error_output("tag_shape.rk");
    assert!(failed, "malformed `@tag` must not compile: {}", out);
    assert_eq!(
        out.matches("error[E0841]").count(), 1,
        "one `@tag` on a variant whose payload is unnamed: {}", out,
    );
    assert_eq!(
        out.matches("error[E0842]").count(), 2,
        "two tag/field collisions — `Event.Click` and `Mixed.Bad`: {}", out,
    );
    // The collision is per-variant, not per-enum: `Mixed.Fine` doesn't use the
    // tag's name and must not be reported.
    assert!(
        !out.contains("Mixed.Fine") && !out.contains("`Fine`"),
        "a sibling variant that doesn't collide should be left alone: {}", out,
    );
    // Both messages have to name a way out, or they just restate the check.
    assert!(
        out.contains("name the field") || out.contains("{ value:"),
        "E0841 should show the named-payload fix: {}", out,
    );
    assert!(
        out.contains("rename the field"),
        "E0842 should show the rename fix: {}", out,
    );
}

// #603: an annotation the compiler silently ignores is worse than one it
// rejects — the wire format then differs from what the source says, and nothing
// at the declaration or the encode site tells you. `@skip` in particular reads
// as "excluded" and serialized the field anyway.
#[test]
fn error_field_annotation_forms() {
    let (failed, out) = compile_error_output("field_annotation_forms.rk");
    assert!(failed, "unusable annotations must not compile: {}", out);
    assert!(
        out.contains("E0376") && out.contains("`@skip`") && out.contains("@no_serialize"),
        "should name the replacement for `@skip`: {}", out,
    );
    assert!(
        out.matches("the serialized key has to be a string literal").count() == 2,
        "both bad `@rename` forms should be rejected: {}", out,
    );
    // E13a: a decode has to build the whole struct, and an excluded field never
    // appears in the input — so its value comes from a default or from nowhere.
    assert!(
        out.contains("E0377") && out.contains("`Config` cannot be decoded")
            && out.contains("`token`"),
        "an excluded field with no default should block Decode by name: {}", out,
    );
}

// ─── Regression: issues #897, #898 ──────────────────────────
//
// Assertion failure *messages*, which nothing gated before. Both issues
// observed that a Rask test can't assert on its own failure message — true
// from inside the language, but a test that runs the compiler can read what
// the message said. Both bugs printed a confidently wrong number:
//
//   #897  `assert a == b` on two string variables reported the addresses of the
//         two RaskStr slots, because the string/i64 choice was made from the
//         source shape (was either side written as a literal?) rather than from
//         the operand types.
//   #898  a failed float assertion formatted with `%g`, so anything past the
//         6th significant digit was dropped and 1.000000001 vs 1.000000002
//         printed as "1 == 1".

/// Run `rask test` on `src` and return stdout. Failing tests are the point
/// here, so a non-zero exit is expected rather than asserted against.
fn run_rask_test_source(src: &str, interp: bool) -> String {
    let rask = rask_binary();
    let path = std::env::temp_dir().join(format!(
        "rask_assertmsg_{}_{}.rk",
        std::process::id(),
        next_tmp_id(),
    ));
    std::fs::write(&path, src).expect("write fixture");

    let mut cmd = Command::new(&rask);
    cmd.arg("test");
    if interp {
        cmd.arg("--interp");
    }
    let out = cmd
        .arg(&path)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask test");

    let _ = std::fs::remove_file(&path);
    String::from_utf8_lossy(&out.stdout).to_string()
}

/// Bytes written through an `io.stdout()` handle under `rask test` belong
/// under that test in the report, the way `println` does. The interpreter
/// wrote them straight to the terminal, above the report (#1605).
#[test]
fn test_report_captures_stdout_handle_writes() {
    let src = r#"
import io

test "handle" {
    mut out = io.stdout()
    ensure out.close()
    let _ = out.write_text("via handle\n")
    out.close()
}

func main() {}
"#;
    for interp in [false, true] {
        let report = run_rask_test_source(src, interp);
        assert!(
            report.contains("│ via handle"),
            "interp={interp}: the handle's write isn't under its test:\n{report}"
        );
    }
}

const TRY_IN_TEST_SRC: &str = r#"
enum OpenErr { Denied }
OpenErr implements Error {
    func message(self) -> string { return "denied" }
}
func might_fail(ok: bool) -> i64 or OpenErr {
    if !ok { return OpenErr.Denied }
    return 7
}

test "try that succeeds" {
    let v = try might_fail(true)
    assert v == 7
}

test "try that propagates" {
    let v = try might_fail(false)
    assert v == 7
}

test "a later test still runs" {
    assert true
}

func main() {}
"#;

// std.testing/T20: a test block is the error branch for `try`.
//
// The suite can't hold this half — a failing test fails the file — so the
// error path lives here, where a program's output is the assertion. Without
// it the only thing pinned is `try` succeeding, which is the half that was
// already fine.
//
// T20 replaced a rule saying the opposite: bare `try` in a test body was an
// ER47 compile error, because a test block supposedly had nowhere to
// propagate to and the failure would say nothing useful. It has somewhere to
// go and it says what happened, so the rule went.
#[test]
fn try_in_a_test_block_fails_that_test_and_names_the_error() {
    for interp in [true, false] {
        let out = run_rask_test_source(TRY_IN_TEST_SRC, interp);
        let backend = if interp { "interp" } else { "native" };

        assert!(
            out.contains("try propagated an error out of a test block"),
            "{backend}: a propagating `try` should say so: {out}",
        );
        // The failure is that test's, not the file's: the one before it passed
        // and the one after it still ran.
        assert!(
            out.contains("try that succeeds"), "{backend}: {out}",
        );
        assert!(
            out.contains("a later test still runs"), "{backend}: {out}",
        );
        assert!(
            out.contains("3 tests, 2 passed, 1 failed"),
            "{backend}: exactly one test should fail: {out}",
        );
        // T20 asks for the error to be *reported*, not only for the test to
        // end. Both backends call the error's own `message()` and append it, so
        // a failing setup step says which step and why rather than leaving the
        // reader to bisect the body (#976).
        assert!(
            out.contains("try propagated an error out of a test block: denied"),
            "{backend}: the error's own message should follow: {out}",
        );
    }
}

const STRING_ASSERT_SRC: &str = r#"
test "two string variables" {
    let a = "abc"
    let b = "abd"
    assert a == b
}

test "a string past the inline capacity" {
    let a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1"
    let b = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa2"
    assert a == b
}

test "a string field against a string variable" {
    let h = Holder9(name: "left")
    let other = "right"
    assert h.name == other
}

test "strings that came back from a call" {
    assert pick9(1) == pick9(2)
}

struct Holder9 { public name: string }

func pick9(n: i64) -> string {
    if n == 1 {
        return "one"
    }
    return "two"
}

func main() {}
"#;

#[test]
fn string_assertion_message_shows_the_strings_not_addresses() {
    // Every shape here has variables on BOTH sides — the one case the old
    // literal-spotting check got wrong. A literal on either side always worked,
    // which is why the suite never caught this.
    for interp in [false, true] {
        let out = run_rask_test_source(STRING_ASSERT_SRC, interp);
        let backend = if interp { "interp" } else { "native" };
        for want in ["abc", "abd", "left", "right", "one", "two"] {
            assert!(
                out.contains(want),
                "{backend}: assertion message should contain the string `{want}`:\n{out}"
            );
        }
        assert!(
            out.contains("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1"),
            "{backend}: a heap string should report in full:\n{out}"
        );
        // The addresses this used to print were 12+ digit decimals. Nothing in
        // these messages is a number, so any long run of digits is a slot
        // address leaking through again.
        for line in out.lines().filter(|l| l.contains("assertion failed")) {
            let longest = line
                .split(|c: char| !c.is_ascii_digit())
                .map(str::len)
                .max()
                .unwrap_or(0);
            assert!(
                longest < 8,
                "{backend}: this looks like a pointer, not a string:\n{line}"
            );
        }
    }
}

const FLOAT_ASSERT_SRC: &str = r#"
test "floats differing in the 9th digit" {
    let a: f64 = 1.000000001
    let b: f64 = 1.000000002
    assert a == b
}

test "a repeating quotient" {
    let a: f64 = 4.0 / 1.5
    let b: f64 = 2.0
    assert a == b
}

test "f32 operands" {
    let a: f32 = 1.1
    let b: f32 = 2.2
    assert a == b
}

func main() {}
"#;

/// Every operand shape whose assertion message the two backends used to spell
/// differently (#994). Floats and integers already agreed; a string, a char and
/// a bool did not.
const SCALAR_ASSERT_SRC: &str = r#"
test "a string operand" {
    let a = "abc"
    assert a == "abd"
}

test "an empty string against a space" {
    let a = ""
    assert a == " "
}

test "a char operand" {
    let a = 'a'
    assert a == 'b'
}

test "a bool operand" {
    let a = true
    assert a == false
}

test "an integer operand" {
    let a = 1
    assert a == 2
}

func main() {}
"#;

/// The assertion message reads the same however the test was run.
///
/// A string was quoted natively and bare on the interpreter, and native left
/// out the `(left:, right:)` half every other type carries. Probing that turned
/// up two more of the same shape: a char was quoted on one side only, and a
/// bool went through the integer helper and reported `1 == 0` where the
/// interpreter — the reference — says `true == false`.
///
/// Quoting is what makes an empty string and a trailing space visible at all,
/// so it stays and the interpreter gained it, rather than the other way round.
#[test]
fn scalar_assertion_messages_agree_across_backends() {
    let strip = |out: String| -> Vec<String> {
        out.lines()
            .filter(|l| l.contains("assertion failed"))
            .map(|l| match l.find("assertion failed") {
                Some(i) => l[i..].to_string(),
                None => l.to_string(),
            })
            .collect()
    };
    let native = strip(run_rask_test_source(SCALAR_ASSERT_SRC, false));
    let interp = strip(run_rask_test_source(SCALAR_ASSERT_SRC, true));
    assert_eq!(interp.len(), 5, "expected all five asserts to report:\n{interp:#?}");
    assert_eq!(
        native, interp,
        "native and interpreter must render the same assertion message"
    );
    let joined = interp.join("\n");
    // An empty string and a trailing space are invisible unquoted.
    assert!(
        joined.contains("\"\" == \" \""),
        "a string operand is quoted on both backends:\n{joined}"
    );
    assert!(
        joined.contains("'a' == 'b'"),
        "a char operand is quoted on both backends:\n{joined}"
    );
    assert!(
        joined.contains("true == false"),
        "a bool reports as the two words, not as 1 and 0:\n{joined}"
    );
}

const OPTIONAL_STRING_ASSERT_SRC: &str = r#"
test "a string optional holding a string" {
    let a: string? = "y"
    assert a == "x"
}

test "a string optional holding none" {
    let a: string? = none
    assert a == "x"
}

test "a check on a string optional" {
    let a: string? = "y"
    check a == "x"
}

func main() {}
"#;

/// A `string?` against a string reads the same on both backends.
///
/// The interpreter's string case fired when *either* side was a string, so it
/// printed the optional as a bare quoted word with no `(left:, right:)` half;
/// native chooses by the two sides' types and the optional sent it down the
/// debug route. The string form is for two strings.
#[test]
fn an_optional_string_assertion_reads_the_same_on_both_backends() {
    let strip = |out: String| -> Vec<String> {
        out.lines()
            .filter(|l| l.contains("assertion failed") || l.contains("check failed"))
            .map(|l| {
                let i = l.find("assertion failed").or_else(|| l.find("check failed")).unwrap();
                l[i..].to_string()
            })
            .collect()
    };
    let native = strip(run_rask_test_source(OPTIONAL_STRING_ASSERT_SRC, false));
    let interp = strip(run_rask_test_source(OPTIONAL_STRING_ASSERT_SRC, true));
    assert_eq!(interp.len(), 3, "all three report:\n{interp:#?}");
    assert_eq!(native, interp, "the two backends spell the same failure the same way");
    assert!(
        interp[0].contains("\"y\" == \"x\" (left: \"y\", right: \"x\")"),
        "the optional renders as what it holds (fmt/G6):\n{}",
        interp[0]
    );
}

/// Run a source string through `rask run` and give back stdout + stderr.
fn run_rask_run_source(src: &str, interp: bool) -> String {
    let rask = rask_binary();
    let path = std::env::temp_dir().join(format!(
        "rask_runassert_{}_{}.rk",
        std::process::id(),
        next_tmp_id(),
    ));
    std::fs::write(&path, src).expect("write fixture");

    let mut cmd = Command::new(&rask);
    cmd.arg("run");
    if interp {
        cmd.arg("--interp");
    }
    let out = cmd
        .arg(&path)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask run");

    let _ = std::fs::remove_file(&path);
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

const RUN_ASSERT_COMPARISON_SRC: &str = r#"
func main() {
    assert 1 == 2
}
"#;

const RUN_ASSERT_MESSAGE_SRC: &str = r#"
func main() {
    assert 1 == 2, "the widget was not frobnicated"
}
"#;

const RUN_ASSERT_STRUCT_SRC: &str = r#"
struct Pt { x: i64, y: i64 }

func main() {
    let a = Pt(x: 1, y: 2)
    let b = Pt(x: 3, y: 4)
    assert a == b
}
"#;

/// A failed `assert` outside a `test` block says it failed exactly once.
///
/// The payload used to be one `String` for both forms of `assert`, so nothing
/// downstream could tell the compiler's rendering of a comparison — which
/// already reads "assertion failed: 1 == 2 (…)" — from a message the program
/// wrote. The `run` path prefixed both: the comparison form printed the words
/// twice and a hand-written message gained a prefix native never uses (#1098).
///
/// The `test` path was right and stays that way; `differential.sh` compares it
/// byte for byte.
#[test]
fn a_failed_assert_outside_a_test_says_it_once() {
    for interp in [false, true] {
        let backend = if interp { "interp" } else { "native" };

        let out = run_rask_run_source(RUN_ASSERT_COMPARISON_SRC, interp);
        assert!(
            out.contains("assertion failed: 1 == 2 (left: 1, right: 2)"),
            "{backend}: the comparison form reports its operands:\n{out}"
        );
        // Counting bare occurrences would count the caret label
        // ("assertion failed here") the interpreter draws under the source
        // line, which is annotation and not a second report. The prefix is
        // what was doubled.
        assert!(
            !out.contains("assertion failed: assertion failed"),
            "{backend}: the words appear once, not twice:\n{out}"
        );

        // The author already said what went wrong. Native prints the message
        // alone, and so does this.
        let out = run_rask_run_source(RUN_ASSERT_MESSAGE_SRC, interp);
        assert!(
            out.contains("the widget was not frobnicated"),
            "{backend}: the message survives:\n{out}"
        );
        assert!(
            !out.contains("assertion failed: the widget"),
            "{backend}: a hand-written message gets no prefix:\n{out}"
        );

        // A struct is shown field by field, in debug form.
        let out = run_rask_run_source(RUN_ASSERT_STRUCT_SRC, interp);
        assert!(
            out.contains(
                "assertion failed: Pt(x: 1, y: 2) == Pt(x: 3, y: 4) \
                 (left: Pt(x: 1, y: 2), right: Pt(x: 3, y: 4))"
            ),
            "{backend}: struct operands render in debug form:\n{out}"
        );
    }
}

/// Each way a failure message is built from the program's own text, with a
/// tail that no fixed buffer reaches: 6000 bytes of filler, then `END`.
const LONG_FAILURE_PROGRAMS: &[(&str, &str)] = &[
    (
        "assert on two long strings",
        r#"func main() {
    let fa = "a".repeat(6000)
    let fb = "b".repeat(6000)
    let a = "{fa}END"
    let b = "{fb}END"
    assert a == b
}"#,
    ),
    (
        "assert on two long Vecs",
        r#"func main() {
    mut a: Vec<i64> = Vec.new()
    mut b: Vec<i64> = Vec.new()
    for i in 0..1500 {
        a.push(i)
        b.push(i)
    }
    b.push(0)
    assert a == b
}"#,
    ),
    (
        "assert with a long message",
        r#"func main() {
    let f = "m".repeat(6000)
    assert false, "{f}END"
}"#,
    ),
    (
        "panic with a long message",
        r#"func main() {
    let f = "p".repeat(6000)
    panic("{f}END")
}"#,
    ),
    (
        "! on an error with a long message",
        r#"enum Bad { Long }
Bad implements Error {
    func message(self) -> string {
        let f = "e".repeat(6000)
        return "{f}END"
    }
}
func fail() -> i64 or Bad {
    return Bad.Long
}
func main() {
    let x = fail()!
    println("{x}")
}"#,
    ),
];

const LONG_FAILURE_TESTS: &[(&str, &str)] = &[
    (
        "check on two long strings",
        r#"test "long" {
    let fa = "a".repeat(6000)
    let fb = "b".repeat(6000)
    let a = "{fa}END"
    let b = "{fb}END"
    check a == b
}

func main() {}"#,
    ),
    (
        "two failed checks, each long",
        r#"test "long" {
    let one = "1".repeat(3000)
    let two = "2".repeat(3000)
    check false, "one {one}"
    check false, "two {two}END"
}

func main() {}"#,
    ),
    (
        "a long skip reason",
        r#"test "long" {
    let f = "s".repeat(6000)
    skip("{f}END")
}

func main() {}"#,
    ),
];

/// A failure message is printed whole, however long the text in it.
///
/// Native built every one of these in a 512- or 2048-byte buffer and cut the
/// rest off, where the interpreter printed all of it. They are now built to
/// the size they need.
#[test]
fn a_long_failure_message_is_not_cut_off() {
    for interp in [false, true] {
        let backend = if interp { "interp" } else { "native" };
        for (what, src) in LONG_FAILURE_PROGRAMS {
            let out = run_rask_run_source(src, interp);
            // The Vecs end `…, 1499, 0]` on both sides of the message.
            let tail = if what.contains("Vecs") { "1498, 1499, 0]" } else { "END" };
            assert!(
                out.contains(tail),
                "{backend}: {what} lost its tail:\n{}",
                &out[out.len().saturating_sub(300)..]
            );
        }
        for (what, src) in LONG_FAILURE_TESTS {
            let out = run_rask_test_source(src, interp);
            assert!(
                out.contains("END"),
                "{backend}: {what} lost its tail:\n{}",
                &out[out.len().saturating_sub(300)..]
            );
        }
        // Both checks are kept, joined, whole.
        let out = run_rask_test_source(LONG_FAILURE_TESTS[1].1, interp);
        assert!(
            out.contains(&"1".repeat(3000)) && out.contains(&"2".repeat(3000)),
            "{backend}: the first of two long failed checks was cut:\n{}",
            &out[out.len().saturating_sub(300)..]
        );
    }
}

#[test]
fn float_assertion_message_keeps_every_digit() {
    for interp in [false, true] {
        let out = run_rask_test_source(FLOAT_ASSERT_SRC, interp);
        let backend = if interp { "interp" } else { "native" };
        // %g rounded both of these to "1", so the message read "1 == 1".
        assert!(
            out.contains("1.000000001") && out.contains("1.000000002"),
            "{backend}: digits past the 6th must survive:\n{out}"
        );
        assert!(
            out.contains("2.6666666666666665"),
            "{backend}: a repeating quotient reports every digit that round-trips:\n{out}"
        );
        // An f32 has to be formatted at f32 width. Checking the round-trip
        // against a double instead spells out the f32's exact binary value, so
        // 1.1 reports as 1.100000023841858 — a number no `println` of the same
        // value ever shows.
        assert!(
            out.contains("1.1") && out.contains("2.2"),
            "{backend}: f32 operands report at f32 width:\n{out}"
        );
        assert!(
            !out.contains("1.100000023841858"),
            "{backend}: f32 was widened to double before formatting:\n{out}"
        );
    }
}

#[test]
fn float_assertion_message_agrees_across_backends() {
    // The interpreter is the reference for what these should say. Native adds a
    // `file:line:` prefix the interpreter doesn't; past that the two must match
    // character for character, or the same failing test reads differently
    // depending on how it was run.
    let strip = |out: String| -> Vec<String> {
        out.lines()
            .filter(|l| l.contains("assertion failed"))
            .map(|l| match l.find("assertion failed") {
                Some(i) => l[i..].to_string(),
                None => l.to_string(),
            })
            .collect()
    };
    let native = strip(run_rask_test_source(FLOAT_ASSERT_SRC, false));
    let interp = strip(run_rask_test_source(FLOAT_ASSERT_SRC, true));
    assert!(!interp.is_empty(), "expected failing assertions to report");
    assert_eq!(
        native, interp,
        "native and interpreter must render the same float assertion message"
    );
}

/// Every node this program types must come out with a real type — no inference
/// variable left over.
///
/// The census (`RASK_TRACE_OPEN_NODES`) is the only way to see this. A leftover
/// variable is invisible in a compiled program: MIR falls back to a machine word
/// and an `i64` payload comes out right by coincidence, so the ordinary tests
/// pass either way. They also passed before the two pattern fixes this guards.
///
/// What it guards. A generic enum reaches the constructor pattern as
/// `Holder<f64>`, not as a plain named type, and only the plain shape used to be
/// handled — every binding in the arm fell through to a fresh variable. A tuple
/// pattern made a variable per element and left the "this is a (Value, Value)"
/// constraint for the solver, which runs after the sub-patterns are checked, so
/// they saw nothing either. And `none` has no payload type of its own: neither
/// `x == none` nor `catch _ => none` tied it to the type it was standing in
/// for.
#[test]
fn open_nodes_pattern_bindings() {
    let rask = rask_binary();
    let out = Command::new(&rask)
        .arg("check")
        .arg(fixture("pattern_bindings_typed.rk"))
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .env("RASK_TRACE_OPEN_NODES", "1")
        .output()
        .expect("failed to run rask check");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "check failed:\n{stderr}");

    let census = stderr
        .lines()
        .find(|l| l.contains("recorded types still hold an inference variable"))
        .unwrap_or_else(|| panic!("no open-node census in:\n{stderr}"));
    let count: u32 = census
        .split_whitespace()
        .nth(1)
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("could not read the count from: {census}"));
    assert_eq!(
        count, 0,
        "{count} node(s) left holding an inference variable:\n{stderr}"
    );
}

/// A loop that builds and drops heap strings must not grow.
///
/// This is a memory test, so it reads peak RSS out of `/proc/<pid>/status`
/// rather than believing the program. Two hundred thousand turns, five heap
/// strings each: leaking any one of them is several MB of growth, and the
/// threshold below is far enough above the flat case (~2.2 MB) that it doesn't
/// care about allocator behaviour.
///
/// What it guards, all of it #1024:
///
/// - `comp.string-refcount-elision/RE2` says a string that never escapes
///   should "skip all *atomic* ops — refcount stays at 1, free on drop". The
///   pass dropped the free along with the atomics.
/// - A literal too long for SSO was materialized by a call that allocates, so
///   every evaluation of one leaked it — while RE3 skipped its RC ops on the
///   grounds that literals carry a sentinel refcount and are never freed.
/// - An aggregate owns the strings it holds, and nothing released them when
///   the aggregate died: a struct field, a `T?` payload, a `T or E` payload.
///
/// Nothing else in the suite can see any of it. The values are all correct;
/// there's just no memory coming back.
#[test]
#[cfg(target_os = "linux")]
fn string_release_loop_does_not_grow() {
    use std::io::Read;

    let rask = rask_binary();
    let tmp = std::env::temp_dir();
    let bin = tmp.join(format!("rask_rss_{}_{}", std::process::id(), next_tmp_id()));

    let compile = Command::new(&rask)
        .arg("compile")
        .arg(fixture("string_release_loop.rk"))
        .arg("-o")
        .arg(&bin)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask compile");
    assert!(
        compile.status.success(),
        "compile failed:\n{}",
        String::from_utf8_lossy(&compile.stderr)
    );

    let mut child = Command::new(&bin)
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("failed to start the compiled binary");

    // Poll while it runs; VmHWM is gone once the process is reaped.
    let mut peak_kb: u64 = 0;
    loop {
        match child.try_wait().expect("wait failed") {
            Some(status) => {
                assert!(status.success(), "the compiled binary exited {status}");
                break;
            }
            None => {
                if let Ok(mut f) = std::fs::File::open(format!("/proc/{}/status", child.id())) {
                    let mut s = String::new();
                    if f.read_to_string(&mut s).is_ok() {
                        for line in s.lines() {
                            if let Some(rest) = line.strip_prefix("VmHWM:") {
                                if let Some(n) = rest.split_whitespace().next() {
                                    if let Ok(kb) = n.parse::<u64>() {
                                        peak_kb = peak_kb.max(kb);
                                    }
                                }
                            }
                        }
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    }

    assert!(peak_kb > 0, "never managed to read VmHWM — the poll lost the race");
    assert!(
        peak_kb < 6_000,
        "peak RSS {peak_kb} kB over 200k turns — flat is ~2200 kB and leaking one \
         string per turn is ~17500 kB, so this is a leak"
    );
}

/// A program that builds every shape which owns memory must end owning none.
///
/// `RASK_LEAK_CHECK=1` makes the runtime report anything it allocated and never
/// gave back and exit 97. A clean program ends at exactly zero — the runtime
/// itself holds nothing at exit — so this is a gate rather than a threshold.
///
/// What it guards, #1024 and #1027: a heap string built and dropped in one
/// frame, one handed over by a callee, one held by a struct field, a `T?`
/// payload, a `T or E` payload, a tuple element, and a `Vec` and a `Map` —
/// their handles, their data arrays, and their elements. Every one of those
/// leaked, and none of them had a symptom: the answers were all correct.
#[test]
fn nothing_leaks_at_exit() {
    let rask = rask_binary();
    let tmp = std::env::temp_dir();
    let bin = tmp.join(format!("rask_leak_{}_{}", std::process::id(), next_tmp_id()));

    let compile = Command::new(&rask)
        .arg("compile")
        .arg(fixture("leak_free_shapes.rk"))
        .arg("-o")
        .arg(&bin)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask compile");
    assert!(
        compile.status.success(),
        "compile failed:\n{}",
        String::from_utf8_lossy(&compile.stderr)
    );

    let run = Command::new(&bin)
        .env("RASK_LEAK_CHECK", "1")
        .output()
        .expect("failed to run the compiled binary");
    assert!(
        run.status.success(),
        "the program leaked:\n{}",
        String::from_utf8_lossy(&run.stderr)
    );
}

/// What `import c` makes of a header.
///
/// Nothing tested this surface at all, which is how three things stayed broken
/// at once. A `c.f(…)` call's return type never reached the checker, so every
/// call had to be annotated at its binding or MIR gave up on it. CI3 — a C call
/// needs `unsafe` — was enforced only for a bare `extern "C" func` call, never
/// for one reached through the namespace, so the spec's own error message had
/// never fired. And a header's `int` becomes the name `c_int`, which wasn't a
/// type: `*i64` passed for a `const int *` and the C side read the 64-bit
/// buffer as 32-bit ints, which is arithmetic that looks fine (#947).
///
/// Checked, not run: the point is the signatures, and linking a C object is the
/// build system's business. Run from the repository root rather than the
/// fixture directory — a header is found next to the file that imports it, so
/// where the compiler is invoked from doesn't come into it (#1096).
fn check_in_fixtures(name: &str) -> (String, bool) {
    let rask = rask_binary();
    let out = Command::new(&rask)
        .arg("check")
        .arg(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests")
                .join("fixtures")
                .join(name),
        )
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask check");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (text, out.status.success())
}

#[test]
fn c_header_signatures_reach_the_checker() {
    let (text, ok) = check_in_fixtures("c_interop.rk");
    assert!(ok, "c_interop.rk should type-check:\n{text}");
}

#[test]
fn a_c_call_requires_unsafe() {
    let (text, ok) = check_in_fixtures("c_interop_unsafe.rk");
    assert!(!ok, "a C call outside `unsafe` must be rejected:\n{text}");
    assert!(
        text.contains("E0386") && text.contains("extern function call"),
        "expected CI3's unsafe error, got:\n{text}"
    );
}

#[test]
fn a_c_pointer_parameter_checks_its_element_type() {
    let (text, ok) = check_in_fixtures("c_interop_width.rk");
    assert!(!ok, "`*i64` for a `const int *` must be rejected:\n{text}");
    assert!(
        text.contains("E0857") && text.contains("`*i64`") && text.contains("`*i32`"),
        "expected the pointee-mismatch error naming both widths, got:\n{text}"
    );
}

/// Run a fixture that calls into a C object built from the matching `.c` file.
///
/// The linker takes its extra inputs from `RASK_EXTRA_CFLAGS` — the same door
/// a sanitizer goes through. `rask build`'s `compile_c()` is the real answer,
/// and an `import c` doesn't survive a package build yet (#1100), so a single
/// file linked by hand is what can be tested today.
fn run_with_c_object(stem: &str) -> (String, bool) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures");
    let obj = std::env::temp_dir().join(format!("rask_{}_{}.o", stem, std::process::id()));
    let cc = Command::new("cc")
        .arg("-c")
        .arg(dir.join(format!("{}.c", stem)))
        .arg("-o")
        .arg(&obj)
        .output()
        .expect("failed to run cc");
    assert!(
        cc.status.success(),
        "cc failed on {}.c:\n{}",
        stem,
        String::from_utf8_lossy(&cc.stderr)
    );

    let out = Command::new(rask_binary())
        .arg("run")
        .arg(dir.join(format!("{}.rk", stem)))
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .env("RASK_EXTRA_CFLAGS", &obj)
        .output()
        .expect("failed to run rask run");
    let _ = std::fs::remove_file(&obj);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (text, out.status.success())
}

/// One line per System V argument class, both ways and in both directions:
/// Rask calling C, and C calling Rask. A struct passed as a pointer, cut into
/// the wrong register class, or read back from where it wasn't returned, gives
/// a different number here.
#[test]
fn a_c_struct_goes_by_value() {
    let (text, ok) = run_with_c_object("c_struct");
    assert!(ok, "c_struct.rk should run:\n{text}");
    for expected in [
        "fields 6 7 4",
        "area 42",
        "vec2 3.75",
        "vec2d 3.75",
        "stamp 41.5",
        "triple 321",
        "rgba 4321",
        "mixed 50",
        "seg 4321",
        "tri 321",
        "pair after five 4391",
        "pair after seven 4504",
        "pair last 4355",
        "pair last back 30 3 4",
        "stamp no ints 79141",
        "stamp no floats 329058",
        "back rect 3 4",
        "back vec2 1.5 2.5",
        "back vec2d 1.25 2.5",
        "back stamp 0.5 7",
        "back triple 1 2 3",
        "back rgba 10 11 12 13",
        "back seg 1 2 3 4",
        "back tri 5 6 7",
        "round trip 42",
        "called area 42",
        "called vec2 3.75",
        "called stamp 41.5",
        "called triple 321",
        "called seg 4321",
        "called make 34",
        "called make vec2 26.5",
        "called make stamp 70.5",
        "called make triple 321",
        "called make tri 765",
        "called pair after five 4391",
        "called pair after seven 4504",
        "called pair last 4355",
        "called closure 45",
    ] {
        assert!(text.contains(expected), "expected `{expected}` in:\n{text}");
    }
}

/// 128-bit integers to and from C. Each call sits where the System V and
/// AArch64 register rules bend: an i128 with one register left goes on the
/// stack and a later small argument takes that register (System V), or the
/// register is skipped and every later argument follows it onto the stack
/// (AArch64). Before #2392 the argument was cut to 64 bits.
#[test]
fn a_c_i128_crosses_both_ways() {
    let (text, ok) = run_with_c_object("c_i128");
    assert!(ok, "c_i128.rk should run:\n{text}");
    for expected in [
        "after one 1512366075204170930115394234220888866",
        "after five 1512366075204170930115394234220888956",
        "after seven 1512366075204170930115394234220889069",
        "swap 36893488147419103233",
        "called 3024732150408341860230788468441777733",
    ] {
        assert!(text.contains(expected), "expected `{expected}` in:\n{text}");
    }
}

/// Every construct a header translates to, used against the C it describes.
#[test]
fn every_header_construct_reaches_c() {
    let (text, ok) = run_with_c_object("c_constructs");
    assert!(ok, "c_constructs.rk should run:\n{text}");
    for expected in [
        "consts 3 constructs 3 2147483648",
        "enum 4 5 via C 5",
        "nested 21",
        "by value 42",
        "opaque 9",
        "union 1065353216 size 4 C 4",
        "array field 13",
        "bool true",
        "bitfields to C 5 -3 size 4 C 4",
        "bitfields from C 1 6 -7 77",
        "inline 42 20 30",
    ] {
        assert!(text.contains(expected), "expected `{expected}` in:\n{text}");
    }
}

/// Callbacks of every kind, and variadic calls, against the C that makes them.
#[test]
fn callbacks_and_variadics_reach_c() {
    let (text, ok) = run_with_c_object("c_callbacks");
    assert!(ok, "c_callbacks.rk should run:\n{text}");
    for expected in [
        "pointers 5 42",
        "SEEN 3",
        "SEEN 5",
        "fold 312",
        "variadic 42 12 1.5",
        "consts 3004",
        "stored 17 7",
        "slots 9 8 7 6",
    ] {
        assert!(text.contains(expected), "expected `{expected}` in:\n{text}");
    }
}

/// What a type holds decides how it crosses to C, not what it's called: a
/// generic `@layout(C)` struct nested in another, or given a newtype over
/// `f64` as its argument, goes in the float registers; a newtype over `f64`
/// comes back in xmm0 (#1858).
#[test]
fn c_boundary_types_cross_by_what_they_hold() {
    let (text, ok) = run_with_c_object("c_boundary");
    assert!(ok, "c_boundary.rk should run:\n{text}");
    for expected in [
        "pt 35\n",
        "ptf 35\n",
        "pti 30\n",
        "back 0.25 4\n",
        "wrap 35\n",
        "wrap of 35\n",
        "pt metres 35\n",
        "metres 21.5\n",
        "doubled 3\n",
    ] {
        assert!(text.contains(expected), "expected `{expected}` in:\n{text}");
    }
}

/// A `*u8` passes through C's `...` beside an `i32`, an `i64`, an `f64` and a
/// `usize`. The pointer used to be refused as a value `...` can't take (#1860).
#[test]
fn a_pointer_goes_through_c_variadic() {
    let (text, ok) = run_with_c_object("c_variadic_pointer");
    assert!(ok, "c_variadic_pointer.rk should run:\n{text}");
    assert!(text.contains("printf 15 1\n"), "expected the formatted text to match in:\n{text}");
}

/// A header's function-like macros, called with constants and with run-time
/// values of several widths, give C's answers on both backends (PP4).
#[test]
fn c_macros_compute_what_c_would() {
    let expected = "ms 2\nmask 4 1\nmask runtime 64\nfourcc 1263747410\nfourcc runtime 1263747410\nhalf 2.5\nbyte 44\nbelow 0\n";
    for mode in ["--native", "--interp"] {
        let (stdout, stderr, code) = run_capture(mode, "c_macros.rk");
        assert_eq!(code, 0, "{mode}: {stderr}");
        assert_eq!(stdout, expected, "{mode}");
    }
}

/// Macros that read a field through a pointer, follow two pointers, read a
/// union, call a header function or a compiler builtin. Native code calls
/// each through a wrapper compiled with the header (PP4).
#[test]
fn c_macros_that_read_memory_run_through_their_header() {
    let (text, ok) = run_with_c_object("c_macro_memory");
    assert!(ok, "c_macro_memory.rk should run:\n{text}");
    for expected in ["locked 1 width 640", "locked 0", "next 42", "union 7", "nested 9", "handle 11", "call 41", "swap 13330"] {
        assert!(text.contains(expected), "missing `{expected}`:\n{text}");
    }
}

/// A macro whose body its arguments can't type, or that's handed something
/// other than a number or a pointer, is refused at the call with the reason
/// (E0940).
#[test]
fn a_c_macro_call_that_cant_be_made_says_why() {
    let (text, ok) = check_in_fixtures("c_macro_misuse.rk");
    assert!(!ok, "the misuse should be refused:\n{text}");
    assert!(text.contains("E0940"), "{text}");
    assert!(text.contains("`MUSTLOCK`") && text.contains("`->flags` on something that isn't a pointer"), "names the macro and what's in it:\n{text}");
    assert!(text.contains("`BUTTON_MASK`") && text.contains("a `string`"), "names the argument:\n{text}");
}

/// Two headers with macros of the same name: each import calls its own,
/// whether computed at run time, folded, or compiled with its header.
#[test]
fn same_named_macros_from_two_headers_stay_apart() {
    let (stdout, stderr, code) = run_capture("--native", "c_macro_two.rk");
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(stdout, "run 6 500\nconst 6 500\nread 3 400\ncross 300\nmine -995\n");
}

/// A pointer to a struct C has no name for, or a call in the body handed
/// the wrong type, is a diagnostic, not a C compiler error.
#[test]
fn a_macro_call_c_would_reject_is_refused_first() {
    let (text, ok) = check_in_fixtures("c_macro_refused.rk");
    assert!(!ok, "{text}");
    assert!(text.contains("`Mine` is declared in Rask, so C has no name for it"), "{text}");
    assert!(text.contains("a call to `twice` handing its argument 1 a `Surf *` where it takes a `int`"), "{text}");
}

/// A macro that reads memory is refused outside `unsafe`.
#[test]
fn a_c_macro_that_reads_memory_needs_unsafe() {
    let (text, ok) = check_in_fixtures("c_macro_needs_unsafe.rk");
    assert!(!ok, "the call outside `unsafe` should be refused:\n{text}");
    assert!(text.contains("a C macro that reads memory or calls C"), "{text}");
}

/// A header is found next to the file that imports it, not next to wherever the
/// compiler happens to be run from.
///
/// The quoted path used to be resolved against the process's current directory,
/// so `rask check tests/fixtures/c_interop.rk` failed with "header not found"
/// while `cd tests/fixtures && rask check c_interop.rk` worked — on the same
/// two files (#1096). Every other quoted path in the language means "relative
/// to this file", and `#include "…"` means it in C.
#[test]
fn a_c_header_is_found_beside_the_file_that_imports_it() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("c_interop.rk");
    // A directory with nothing of ours in it, so nothing can be found by luck.
    let out = Command::new(rask_binary())
        .arg("check")
        .arg(&fixture)
        .current_dir(std::env::temp_dir())
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask check");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success(),
        "the header sits beside the file that imports it:\n{text}"
    );
}

/// A header anywhere else is reached the way the C compiler reaches one: the
/// search list comes from `CPATH`/`C_INCLUDE_PATH` and then from `cc` itself,
/// rather than from four hardcoded Linux paths (#1102). The hardcoded list
/// never had `/usr/lib/gcc/.../include`, so `<stdbool.h>` and friends were only
/// findable by luck of distribution layout.
#[test]
fn a_c_header_is_found_through_cpath() {
    let dir = std::env::temp_dir().join("rask_cpath_header_test");
    let _ = std::fs::create_dir_all(&dir);
    std::fs::write(dir.join("vendored_widget.h"), "int widget_area(int w, int h);\n")
        .expect("write header");

    let src_dir = std::env::temp_dir().join("rask_cpath_header_src");
    let _ = std::fs::create_dir_all(&src_dir);
    let src = src_dir.join("uses_widget.rk");
    std::fs::write(
        &src,
        "import c \"vendored_widget.h\"\n\nfunc main() {\n    return\n}\n",
    )
    .expect("write source");

    let run = |cpath: Option<&std::path::Path>| {
        let mut cmd = Command::new(rask_binary());
        cmd.arg("check").arg(&src).env("RASK_RUNTIME_DIR", runtime_dir());
        match cpath {
            Some(p) => { cmd.env("CPATH", p); }
            None => { cmd.env_remove("CPATH"); }
        }
        let out = cmd.output().expect("failed to run rask check");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (text, out.status.success())
    };

    let (missing, ok) = run(None);
    assert!(!ok, "the header is nowhere on the default list:\n{missing}");
    // The failure says where it looked, so "not found" is actionable.
    assert!(
        missing.contains("looked in:"),
        "the error should list the directories searched:\n{missing}"
    );

    let (found, ok) = run(Some(&dir));
    assert!(ok, "CPATH should put the header in reach:\n{found}");

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&src_dir);
}

/// A cross build reads the target's system headers or none, never the host's
/// (#1102). A struct laid out from the host's `/usr/include` and passed by value
/// to code built for another machine is wrong in a way nothing else catches.
///
/// `CC` pointing nowhere makes "no compiler answered" deterministic: the host
/// build still falls back to the usual places, the cross build refuses.
#[test]
fn a_cross_build_never_reads_the_hosts_system_headers() {
    let src_dir = std::env::temp_dir().join("rask_cross_header_src");
    let _ = std::fs::create_dir_all(&src_dir);
    let src = src_dir.join("uses_stdint.rk");
    std::fs::write(&src, "import c \"stdint.h\" as cstd\n\nfunc main() {\n    return\n}\n")
        .expect("write source");

    let run = |target: Option<&str>| {
        let mut cmd = Command::new(rask_binary());
        cmd.arg("compile").arg(&src).arg("-o").arg(src_dir.join("out"));
        if let Some(t) = target {
            cmd.arg("--target").arg(t);
        }
        cmd.env("RASK_RUNTIME_DIR", runtime_dir())
            .env("CC", "/nonexistent/cc")
            .env_remove("CPATH")
            .env_remove("C_INCLUDE_PATH");
        let out = cmd.output().expect("failed to run rask compile");
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
    };

    let host = run(None);
    assert!(
        !host.contains("C header not found"),
        "the host build should still find <stdint.h>:\n{host}"
    );

    let cross = run(Some("aarch64-macos"));
    assert!(
        cross.contains("C header not found") && cross.contains("cross-compiling to aarch64-macos"),
        "the cross build should refuse the host's headers and say why:\n{cross}"
    );

    let _ = std::fs::remove_dir_all(&src_dir);
}

#[test]
fn a_name_a_c_header_never_declared_is_not_a_type() {
    let (text, ok) = check_in_fixtures("c_struct_unknown.rk");
    assert!(!ok, "`c.Nonexistent` must be rejected:\n{text}");
    assert!(
        text.contains("c.Nonexistent"),
        "expected the unknown-type error naming it, got:\n{text}"
    );
}

// ─── The compile_errors/ marker gate ─────────────────────────

/// One `// ERROR` marker: the line it's anchored to, and the codes it names.
/// A marker that names a code claims that rejection, not just any.
struct Marker {
    line: usize,
    codes: Vec<String>,
}

/// Diagnostic codes written in `text`: `E`, `W` or `R` and four digits,
/// standing alone.
fn codes_in(text: &str) -> Vec<String> {
    let b = text.as_bytes();
    let mut codes = Vec::new();
    for i in 0..b.len() {
        let starts = matches!(b[i], b'E' | b'W' | b'R') && (i == 0 || !b[i - 1].is_ascii_alphanumeric());
        let digits = i + 5 <= b.len() && b[i + 1..i + 5].iter().all(u8::is_ascii_digit);
        if starts && digits && (i + 5 == b.len() || !b[i + 5].is_ascii_alphanumeric()) {
            codes.push(text[i..i + 5].to_string());
        }
    }
    codes
}

/// A file's `// ERROR` markers, one entry per marker. A run of consecutive
/// comment-only markers is one marker: several lines often describe a single
/// rejection.
fn markers(source: &str) -> Vec<Marker> {
    let mut found: Vec<Marker> = Vec::new();
    let mut in_standalone_run = false;
    for (idx, raw) in source.lines().enumerate() {
        let trimmed = raw.trim_start();
        let standalone = trimmed.starts_with("//");
        let is_marker = if standalone {
            trimmed.starts_with("// ERROR")
        } else {
            // Trailing marker on a line of code: `x = y  // ERROR: ...`
            raw.split("//")
                .skip(1)
                .any(|c| c.trim_start().starts_with("ERROR"))
        };
        if !is_marker {
            in_standalone_run = false;
            continue;
        }
        let codes = codes_in(raw);
        if standalone && in_standalone_run {
            found.last_mut().unwrap().codes.extend(codes);
            continue;
        }
        found.push(Marker { line: idx + 1, codes });
        in_standalone_run = standalone;
    }
    found
}

/// Where `rask check` pointed, from the `--> file.rk:LINE:COL` line of each
/// error, with the error's code. A warning says the code compiles, so it
/// answers no marker: an unused import on a line below `// ERROR` would
/// otherwise pass for the rejection.
fn error_sites(output: &str) -> Vec<(usize, Option<String>)> {
    let mut code: Option<Option<String>> = None;
    let mut sites: Vec<(usize, Option<String>)> = output
        .lines()
        .filter_map(|l| {
            if let Some(rest) = l.strip_prefix("error") {
                code = Some(rest.strip_prefix('[').and_then(|r| r.split(']').next()).map(str::to_string));
            } else if l.starts_with("warning") {
                code = None;
            }
            let loc = l.trim().strip_prefix("--> ")?;
            let mut parts = loc.rsplitn(3, ':');
            parts.next()?; // column
            let line = parts.next()?.parse().ok()?;
            Some((line, code.clone()?))
        })
        .collect();
    sites.sort_unstable();
    sites.dedup();
    sites
}

fn compile_errors_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .join("tests")
        .join("compile_errors")
}

/// `<file> <count>` lines, `#` comments ignored.
fn read_dead_marker_registry(dir: &Path) -> std::collections::BTreeMap<String, usize> {
    let text = std::fs::read_to_string(dir.join("DEAD_MARKERS.txt"))
        .expect("tests/compile_errors/DEAD_MARKERS.txt is missing");
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| {
            let (name, count) = l
                .rsplit_once(char::is_whitespace)
                .unwrap_or_else(|| panic!("DEAD_MARKERS.txt: expected `<file> <count>`, got `{l}`"));
            let count = count
                .parse()
                .unwrap_or_else(|_| panic!("DEAD_MARKERS.txt: `{count}` is not a number"));
            (name.trim().to_string(), count)
        })
        .collect()
}

/// Every `// ERROR` marker must have a diagnostic under it.
///
/// `compile_error()` only ever asked whether a file failed *somewhere*, so a
/// file with twelve markers passed on the strength of one parse error at the
/// top — the other eleven rules could be unimplemented and nothing would say
/// so. Three of the language's rules turned out to be exactly that (audit 1.1,
/// 1.3). This test anchors each marker to a line instead: the compiler must
/// point at something between this marker and the next one.
///
/// It walks the directory, so a new fixture is covered the moment it lands —
/// 28 files had no test calling them at all.
///
/// Every marker names the code it expects, and must get that code. Without it
/// a file passed when an earlier error stopped the check before the rule ran: the
/// `@memory_only` fixture was rejected for a clash with the stdlib's `strlen`,
/// and hid that `@memory_only` was refused on an extern too.
///
/// Markers still unanswered are listed in DEAD_MARKERS.txt with a count per
/// file. That count may only go down: a new dead marker fails the test, and so
/// does a count that's too high, so a fix can't be quietly left unrecorded.
#[test]
fn every_compile_error_marker_is_answered_by_a_diagnostic() {
    let dir = compile_errors_dir();
    let rask = rask_binary();
    let registry = read_dead_marker_registry(&dir);

    let mut fixtures: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("cannot read tests/compile_errors")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "rk"))
        .collect();
    fixtures.sort();
    assert!(
        fixtures.len() > 100,
        "only {} fixtures found — is the path right?",
        fixtures.len()
    );

    let mut new_dead = Vec::new();
    let mut wrong_code = Vec::new();
    let mut no_code = Vec::new();
    let mut stale_registry = Vec::new();
    let mut seen = std::collections::BTreeSet::new();

    for path in &fixtures {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let source = std::fs::read_to_string(path).unwrap();
        let anchors = markers(&source);
        if anchors.is_empty() {
            continue;
        }
        seen.insert(name.clone());

        let out = Command::new(&rask)
            .arg("check")
            .arg(path)
            .output()
            .expect("failed to run rask check");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        let sites = error_sites(&combined);

        let mut dead = Vec::new();
        for (i, marker) in anchors.iter().enumerate() {
            let next = anchors.get(i + 1).map_or(usize::MAX, |m| m.line);
            let under: Vec<&Option<String>> = sites
                .iter()
                .filter(|(l, _)| *l >= marker.line && *l < next)
                .map(|(_, c)| c)
                .collect();
            if marker.codes.is_empty() {
                no_code.push(format!("  {name}:{}", marker.line));
            }
            if under.is_empty() {
                dead.push(marker.line);
            } else if !marker.codes.is_empty()
                && !under.iter().any(|c| c.as_ref().is_some_and(|c| marker.codes.contains(c)))
            {
                let got: Vec<&str> = under.iter().filter_map(|c| c.as_deref()).collect();
                wrong_code.push(format!(
                    "  {name}:{} names {:?}, the compiler said {:?}",
                    marker.line, marker.codes, got
                ));
            }
        }

        let allowed = registry.get(&name).copied().unwrap_or(0);
        if dead.len() > allowed {
            new_dead.push(format!(
                "  {name}: {} markers unanswered, DEAD_MARKERS.txt allows {allowed}\n    \
                 unanswered at lines {:?}",
                dead.len(),
                dead
            ));
        } else if dead.len() < allowed {
            stale_registry.push(format!(
                "  {name}: {} markers unanswered, DEAD_MARKERS.txt still says {allowed}",
                dead.len()
            ));
        }
    }

    let mut problems = String::new();
    if !new_dead.is_empty() {
        problems.push_str(
            "\nMarkers with no diagnostic under them. Either the rule stopped firing, or\n\
             the marker sits below something that halts the pipeline before its pass runs:\n",
        );
        problems.push_str(&new_dead.join("\n"));
        problems.push('\n');
    }
    if !no_code.is_empty() {
        problems.push_str(
            "\nMarkers that name no code. Put the code the compiler answers with in\n\
             brackets on the marker, `// ERROR: what's wrong [E0308]`, so a rejection\n\
             for some other reason can't pass for this one:\n",
        );
        problems.push_str(&no_code.join("\n"));
        problems.push('\n');
    }
    if !wrong_code.is_empty() {
        problems.push_str(
            "\nMarkers rejected for a different reason than the code they name. The file\n\
             fails, but not for the rule it claims to test:\n",
        );
        problems.push_str(&wrong_code.join("\n"));
        problems.push('\n');
    }
    if !stale_registry.is_empty() {
        problems.push_str(
            "\nFixed markers still listed as dead. Lower the count in\n\
             tests/compile_errors/DEAD_MARKERS.txt:\n",
        );
        problems.push_str(&stale_registry.join("\n"));
        problems.push('\n');
    }
    let unknown: Vec<&String> = registry.keys().filter(|k| !seen.contains(*k)).collect();
    if !unknown.is_empty() {
        problems.push_str(&format!(
            "\nDEAD_MARKERS.txt lists files that are gone or have no markers: {unknown:?}\n"
        ));
    }
    assert!(problems.is_empty(), "{problems}");
}

/// A `comptime test` runs during compilation, so `rask check` has to answer for
/// it (std.testing/T11).
///
/// `is_comptime` was parsed and then ignored: the runner collected the block
/// like any other test and ran it at run time, so `rask check` on a failing one
/// exited 0 and `rask test` reported it as a red line rather than a compile
/// error.
#[test]
fn error_comptime_test_failure() {
    let (failed, out) = compile_error_output("comptime_test_failure.rk");
    assert!(failed, "a failing comptime test must fail the compile:\n{out}");

    assert!(
        out.contains("comptime test \"factorial is off by one\" failed"),
        "the message should name the test that failed:\n{out}"
    );
    assert!(
        out.contains("left: 120, right: 121"),
        "the caret should carry the operands — the diagnostic already prints \
         the source line, so it doesn't repeat the operator:\n{out}"
    );
    assert!(
        out.contains("comptime test \"touches the filesystem\" can't run at compile time"),
        "a body the comptime subset can't evaluate is the same error, worded \
         for what actually went wrong:\n{out}"
    );
    assert!(out.contains("std.testing/T11"), "should cite the rule:\n{out}");
    assert!(out.contains("E0848"), "should carry the code:\n{out}");
}

/// The other half: a comptime test that passes is reported once, by the runner,
/// on both backends — not run a second time as a runtime test (T11a).
#[test]
fn comptime_test_is_reported_but_not_run_twice() {
    let src = "\
comptime func twice(n: i64) -> i64 {
    return n * 2
}

comptime test \"doubles\" {
    assert twice(21) == 42
}

test \"runtime one\" {
    assert 1 + 1 == 2
}
";
    let file = std::env::temp_dir().join(format!(
        "rask_ct_test_{}_{}.rk",
        std::process::id(),
        next_tmp_id()
    ));
    std::fs::write(&file, src).unwrap();

    for args in [vec!["test"], vec!["test", "--interp"]] {
        let out = Command::new(rask_binary())
            .args(&args)
            .arg(&file)
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .output()
            .expect("failed to run rask test");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert!(out.status.success(), "{args:?} should pass:\n{combined}");
        assert!(
            combined.contains("2 tests, 2 passed"),
            "{args:?}: the comptime test counts once, beside the runtime one:\n{combined}"
        );
        assert_eq!(
            combined.matches("doubles").count(),
            1,
            "{args:?}: reported twice — it ran in the runner as well as at \
             compile time:\n{combined}"
        );
    }
    let _ = std::fs::remove_file(&file);
}

/// `spawn` needs a `using Multitasking { }` scope, and that's a compile error
/// rather than a panic on the first task (conc.async/CC1, CC2, std.testing/T17).
///
/// CC1 was written but keyed off `BuiltinFunctionKind::Spawn`, which is only
/// minted for the qualified `async.spawn` spelling — so a bare `spawn(|| { … })`
/// was never checked. CC2 worked, but the walk never entered `test` blocks, so a
/// test body was exempt from both.
#[test]
fn error_spawn_needs_multitasking_scope() {
    let (failed, out) = compile_error_output("spawn_needs_multitasking.rk");
    assert!(failed, "spawn with no scope must not compile:\n{out}");

    assert_eq!(
        out.matches("error[E0352]").count(),
        2,
        "CC1 fires at the entry point and in a test body, and nowhere else:\n{out}"
    );
    assert_eq!(
        out.matches("error[E0353]").count(),
        3,
        "CC2 fires at each call that reaches a spawn: a function, a method, \
         a stdlib function:\n{out}"
    );
    assert!(
        out.contains("`launch_worker` reaches `spawn`"),
        "CC2 names the function that spawns, since nothing in its signature says so:\n{out}"
    );
    assert!(out.contains("conc.async/CC1"), "should cite CC1:\n{out}");
    assert!(out.contains("conc.async/CC2"), "should cite CC2:\n{out}");
    assert!(
        !out.contains("launch_worker() {"),
        "the definition that spawns is not the error — a library function may \
         spawn and leave the scope to its caller:\n{out}"
    );
}

/// A `*_test.rk` file compiles with the module beside it, so it sees that
/// module's private members (std.testing/T3, T4).
///
/// Loose files were compiled one at a time, so a companion test file saw
/// nothing at all — every name in it was `E0200 undefined symbol`. It worked
/// inside a package, where the whole package compiles together, which is why
/// nothing noticed.
#[test]
fn companion_test_file_sees_the_module_it_tests() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .join("tests")
        .join("fixtures")
        .join("companion_tests");
    let test_file = dir.join("counter_test.rk");

    for args in [vec!["test"], vec!["test", "--interp"]] {
        let out = Command::new(rask_binary())
            .args(&args)
            .arg(&test_file)
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .output()
            .expect("failed to run rask test");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert!(out.status.success(), "{args:?} should pass:\n{combined}");
        assert!(
            combined.contains("3 tests, 3 passed"),
            "{args:?}: a private function, a private method and the public \
             surface:\n{combined}"
        );
    }

    // Walking the directory must not run the module's own tests twice — the
    // companion already pulled it in.
    let out = Command::new(rask_binary())
        .arg("test")
        .arg(&dir)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask test on the directory");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(out.status.success(), "directory run should pass:\n{combined}");
    assert!(
        combined.contains("(1 files)"),
        "counter.rk is compiled as part of counter_test.rk, not again on its \
         own:\n{combined}"
    );
}

/// `s as i64` hands out the address of a string's buffer, and the string has to
/// stay alive until the address is done with.
///
/// The RC pass read the cast as the string's last use — nothing after it names
/// the string, only the integer holding its address — and put the release
/// directly after. The buffer was freed, the allocator wrote its free-list link
/// into the first eight bytes, and the callee wrote those out. `write_raw` in
/// `stdlib/http.rk` is exactly this shape, so the flagship HTTP server answered
/// every request with eight bytes of garbage where `HTTP/1.1` should be —
/// caught by nothing, because `tests/http_api_harness.sh` runs in no CI job.
#[test]
fn a_string_cast_to_an_address_outlives_the_cast() {
    let src = "\
import string.StringBuilder

extern \"C\" {
    func rask_io_write_string(fd: i64, str_ptr: i64) -> i64
}

func write_raw(fd: i64, data: string) {
    unsafe {
        rask_io_write_string(fd, data as i64)
    }
}

func build() -> string {
    mut out = StringBuilder.new()
    out.push(\"HTTP/1.1 200 OK\")
    out.push(\"\\r\\n\")
    return out.build()
}

func main() {
    let built = build()
    write_raw(1, built)

    let n = 7
    let interpolated = \"interpolated {n}, and long enough to be on the heap\\n\"
    write_raw(1, interpolated)
}
";
    let id = next_tmp_id();
    let tmp = std::env::temp_dir();
    let src_path = tmp.join(format!("rask_cast_{}_{}.rk", std::process::id(), id));
    let bin_path = tmp.join(format!("rask_cast_{}_{}", std::process::id(), id));
    std::fs::write(&src_path, src).unwrap();

    let compile = Command::new(rask_binary())
        .arg("compile")
        .arg(&src_path)
        .arg("-o")
        .arg(&bin_path)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask compile");
    assert!(
        compile.status.success(),
        "compile failed:\n{}",
        String::from_utf8_lossy(&compile.stderr)
    );

    let out = Command::new(&bin_path).output().expect("failed to run the binary");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let _ = std::fs::remove_file(&src_path);
    let _ = std::fs::remove_file(&bin_path);

    assert_eq!(
        stdout,
        "HTTP/1.1 200 OK\r\ninterpolated 7, and long enough to be on the heap\n",
        "the first bytes of each string were freed before the write read them"
    );
}

/// `assert` and `check` name `bool` as what they need, not as what you wrote.
///
/// The two constraints had their arguments the wrong way round — expected type
/// second instead of first, unlike every other site — so `assert opt()` said
/// "expected `i32?`, found `bool`": the code's own type presented as the
/// requirement, and `assert`'s requirement as the mistake. `assert 1` read
/// correctly by luck, because an unsolved literal is filled in from the other
/// side and lands in the second slot anyway.
#[test]
fn assert_says_which_side_wanted_a_bool() {
    let cases = [
        ("func opt() -> i32? { return 42 }\nfunc main() { assert opt() }", "found `i32?`"),
        ("func main() { assert \"nonempty\" }", "found `string`"),
        // An unsuffixed `1` is an `i64` (type.primitives/L1); the message
        // used to say `i64` while the literal became an `i32` (#1523).
        ("func main() { assert 1 }", "found `i64`"),
        ("func opt() -> i32? { return 42 }\nfunc main() { check opt() }", "found `i32?`"),
    ];
    for (src, found) in cases {
        let out = check_output(src);
        assert!(
            out.contains("expected `bool`"),
            "`bool` is what assert needs, so it is the expected side:\n{out}"
        );
        assert!(out.contains(found), "should name what it got ({found}):\n{out}");
    }

    // The message argument had the same inversion.
    let out = check_output("func main() { assert 1 == 1, 42 }");
    assert!(
        out.contains("expected `string`") && out.contains("found `i64`"),
        "the message has to be a string, and 42 isn't one:\n{out}"
    );
}

/// Every user-facing code is an E-number, so `rask explain` can be asked about
/// any of them.
///
/// Three diagnostics once carried a spec rule id instead of a code. Two schemes
/// in one compiler means anything grepping for `E0` misses a family, and
/// `rask explain` was never going to answer for the other one. They were given
/// E-numbers, with the rule id where it belongs: in the `why`, which is what
/// says the rule in words. (All three were pool diagnostics and went out with
/// the pool, rask-lang/rask#908 — the invariant is what this test keeps.)
#[test]
fn every_diagnostic_code_is_an_e_number() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut offenders = Vec::new();
    for entry in walk_rs_files(&root) {
        let text = std::fs::read_to_string(&entry).unwrap_or_default();
        for (n, line) in text.lines().enumerate() {
            let Some(rest) = line.split_once(".with_code(\"") else { continue };
            let code = rest.1.split('"').next().unwrap_or("");
            if code.starts_with('E') || code.starts_with('W') || code.starts_with('R') {
                continue;
            }
            offenders.push(format!("{}:{}: {code}", entry.display(), n + 1));
        }
    }
    assert!(
        offenders.is_empty(),
        "these emit a spec rule id as the diagnostic code — give them an \
         E-number and cite the rule in the `why` instead:\n{offenders:#?}"
    );
}

fn walk_rs_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else { return out };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n == "target" || n == ".git") {
                continue;
            }
            out.extend(walk_rs_files(&path));
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
    out
}

/// An error in the user's program doesn't produce a pile of errors in the
/// stdlib's.
///
/// `struct T` is rejected by PC3 — single uppercase letters are type
/// parameters, so a concrete type with that name is unusable. That is the right
/// error. What followed was six more, in `stdlib/num.rk`, about `Wrapping<T>`
/// having no `wrapping_add`: the user's `T` had displaced that declaration's own
/// type parameter. None of it is actionable, and it buried the diagnostics that
/// were — with `struct T` present, the `?`-on-a-result error stopped being
/// reported at all.
#[test]
fn a_user_error_does_not_drag_the_stdlib_in_with_it() {
    let out = check_output(
        "struct T { n: i32 }\n\
         func main() {\n\
             let t = T(n: 1)\n\
             println(\"{t.n}\")\n\
         }\n",
    );
    assert!(out.contains("E0357"), "PC3 is the error here:\n{out}");
    assert!(
        !out.contains("stdlib/"),
        "nothing in stdlib/ is the user's to fix:\n{out}"
    );

    // And the user's other errors survive, which they didn't before.
    let out = check_output(
        "struct ParseError { detail: string }\n\
         extend ParseError {\n\
             public func message(self) -> string { return self.detail }\n\
         }\n\
         struct T { n: i32 }\n\
         func might_fail() -> i32 or ParseError { return 42 }\n\
         func main() {\n\
             let x = might_fail()?\n\
             println(\"{x}\")\n\
         }\n",
    );
    assert!(out.contains("E0357"), "the single-letter name:\n{out}");
    assert!(
        out.contains("E0368"),
        "and `?` on a result, which the stdlib cascade used to displace:\n{out}"
    );
}

// `--target aarch64-macos` used to emit a Linux ELF object and say nothing
// (#1185). `target_lexicon` parses a short name leniently — architecture from
// the name, everything else defaulted — so the format came out ELF for a name
// that says macOS. Only the artifact catches that, which is what this reads.
//
// Whichever of the two the run leaves behind is checked: cross-compiling from
// here fails at the link step for want of a cross-linker, so the object stays;
// with one installed the link succeeds and the executable is the stronger
// check. The host target is left out — it links, and a linked host binary says
// nothing about the mapping.
#[test]
fn a_target_name_emits_the_object_format_it_names() {
    let host = format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS);
    let cases = [
        ("x86_64-macos", &b"\xcf\xfa\xed\xfe"[..]),
        ("aarch64-macos", &b"\xcf\xfa\xed\xfe"[..]),
        ("x86_64-linux", &b"\x7fELF"[..]),
        ("aarch64-linux", &b"\x7fELF"[..]),
    ];
    for (target, magic) in cases {
        if target == host {
            continue;
        }
        let tmp = std::env::temp_dir();
        let out = tmp.join(format!("rask_target_{}_{}", target, std::process::id()));
        let obj = tmp.join(format!("rask_target_{}_{}.o", target, std::process::id()));
        let _ = std::fs::remove_file(&out);
        let _ = std::fs::remove_file(&obj);

        Command::new(rask_binary())
            .arg("compile")
            .arg("--target")
            .arg(target)
            .arg(fixture("arithmetic.rk"))
            .arg("-o")
            .arg(&out)
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .output()
            .expect("failed to run rask");

        let artifact = if obj.exists() { &obj } else { &out };
        let bytes = std::fs::read(artifact)
            .unwrap_or_else(|e| panic!("{}: no artifact at {}: {}", target, artifact.display(), e));
        assert!(
            bytes.starts_with(magic),
            "{}: object starts {:x?}, wanted {:x?}",
            target,
            &bytes[..4.min(bytes.len())],
            magic,
        );
        let _ = std::fs::remove_file(&out);
        let _ = std::fs::remove_file(&obj);
    }
}

// A comptime struct went into a 32-bit program with its fields crossed: the
// copy paired fields by position in each machine's layout, and layout orders
// fields by size, so `{ b: usize, c: u64 }` has `c` first on the 64-bit host
// and `b` first on the target. `c`'s 5000000000 landed in the 32-bit `b` and
// was rejected as too big for it; a `string` beside a `usize` was rejected as
// a u64 going into a buffer.
#[test]
fn comptime_struct_fields_keep_their_names_on_a_narrower_target() {
    let dir = std::env::temp_dir().join(format!("rask_ct_narrow_{}_{}", std::process::id(), next_tmp_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("narrow.rk");
    std::fs::write(
        &src,
        "struct Duo { b: usize, c: u64 }\n\
         struct Named { n: usize, s: string }\n\
         func duo() -> Duo { return Duo(b: 2, c: 5000000000) }\n\
         func named() -> Named { return Named(n: 1, s: \"x\") }\n\
         const DUO = comptime { duo() }\n\
         const NAMED = comptime { named() }\n\
         func main() { println(\"{DUO.b} {DUO.c} {NAMED.n} {NAMED.s}\") }\n",
    )
    .unwrap();
    let out = Command::new(rask_binary())
        .args(["compile", "--dump-mir", "--target", "arm-none"])
        .arg(&src)
        .arg("-o")
        .arg(dir.join("narrow"))
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

// `comptime if cfg.os` answered for the host on every `--target`: the
// single-file path ran the front end with the host's cfg and built the
// target's afterwards, for codegen only. And a full triple split on '-' gave
// `cfg.os == "apple"` for `aarch64-apple-darwin` (#1315). Read off the MIR,
// which is where the branch has already been chosen — no cross-linker needed.
#[test]
fn comptime_cfg_answers_for_the_target_not_the_host() {
    let dir = std::env::temp_dir().join(format!("rask_cfg_target_{}_{}", std::process::id(), next_tmp_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("cfg.rk");
    std::fs::write(
        &src,
        "func main() {\n\
         \x20   comptime if cfg.os == \"macos\" { println(\"os=macos\") }\n\
         \x20   comptime if cfg.os == \"linux\" { println(\"os=linux\") }\n\
         \x20   comptime if cfg.os == \"windows\" { println(\"os=windows\") }\n\
         \x20   comptime if cfg.os == \"apple\" { println(\"os=apple\") }\n\
         \x20   comptime if cfg.arch == \"aarch64\" { println(\"arch=aarch64\") }\n\
         \x20   comptime if cfg.arch == \"x86_64\" { println(\"arch=x86_64\") }\n\
         \x20   comptime if cfg.env == \"musl\" { println(\"env=musl\") }\n\
         \x20   comptime if cfg.env == \"gnu\" { println(\"env=gnu\") }\n\
         \x20   comptime if cfg.env == \"msvc\" { println(\"env=msvc\") }\n\
         \x20   comptime if cfg.debug { println(\"debug\") } else { println(\"release\") }\n\
         }\n",
    )
    .unwrap();
    let branches = |target: &str, release: bool| -> Vec<String> {
        let mut cmd = Command::new(rask_binary());
        cmd.arg("compile").arg("--dump-mir").arg("--target").arg(target);
        if release {
            cmd.arg("--release");
        }
        let out = cmd
            .arg(&src)
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .output()
            .expect("failed to run rask");
        let text = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(out.status.success(), "{target}: dump failed:\n{text}");
        let mut seen: Vec<String> = text
            .lines()
            .filter_map(|l| l.split("println(\"").nth(1))
            .filter_map(|rest| rest.split('"').next())
            .map(str::to_string)
            .collect();
        seen.sort();
        seen.dedup();
        seen
    };
    let want = |xs: &[&str]| -> Vec<String> {
        let mut v: Vec<String> = xs.iter().map(|s| s.to_string()).collect();
        v.sort();
        v
    };
    assert_eq!(branches("aarch64-macos", false), want(&["arch=aarch64", "debug", "os=macos"]));
    assert_eq!(branches("aarch64-apple-darwin", false), want(&["arch=aarch64", "debug", "os=macos"]));
    assert_eq!(branches("x86_64-linux-musl", false), want(&["arch=x86_64", "debug", "env=musl", "os=linux"]));
    assert_eq!(branches("aarch64-linux", true), want(&["arch=aarch64", "env=gnu", "os=linux", "release"]));
    assert_eq!(
        branches("x86_64-windows-msvc", false),
        want(&["arch=x86_64", "debug", "env=msvc", "os=windows"]),
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// `usize.MAX` and `isize.MIN` are the target's pointer width, not the
// compiler's: lowering answered with the 64-bit numbers for every `--target`,
// so a 32-bit program's `usize.MAX` was 18446744073709551615. Read off the MIR,
// which needs no 32-bit backend.
#[test]
fn pointer_sized_limits_are_the_targets_in_mir() {
    let dir = std::env::temp_dir().join(format!("rask_limits_target_{}_{}", std::process::id(), next_tmp_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("limits.rk");
    std::fs::write(
        &src,
        "func main() {\n\
         \x20   let hi: usize = usize.MAX\n\
         \x20   let lo: isize = isize.MIN\n\
         \x20   println(\"{hi} {lo}\")\n\
         }\n",
    )
    .unwrap();
    let dump = |target: &str| -> String {
        let out = Command::new(rask_binary())
            .arg("compile")
            .arg("--dump-mir")
            .arg("--target")
            .arg(target)
            .arg(&src)
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .output()
            .expect("failed to run rask");
        let text = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(out.status.success(), "{target}: dump failed:\n{text}");
        text
    };
    let narrow = dump("arm-none");
    assert!(narrow.contains("4294967295"), "usize.MAX on a 32-bit target:\n{narrow}");
    assert!(narrow.contains("-2147483648"), "isize.MIN on a 32-bit target:\n{narrow}");
    let wide = dump("x86_64-linux");
    assert!(wide.contains("-9223372036854775808"), "isize.MIN on a 64-bit target:\n{wide}");
    assert!(!wide.contains("4294967295"), "a 64-bit target has no 32-bit limit:\n{wide}");
    let _ = std::fs::remove_dir_all(&dir);
}

// The other half: a name nobody declared is an error, not a guess at what was
// meant. It used to be accepted by anything shaped like `arch-os`.
#[test]
fn a_misspelled_target_is_rejected() {
    let out = Command::new(rask_binary())
        .arg("compile")
        .arg("--target")
        .arg("aarch64-mac")
        .arg(fixture("arithmetic.rk"))
        .arg("-o")
        .arg(std::env::temp_dir().join(format!("rask_badtarget_{}", std::process::id())))
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(
        text.contains("unknown target 'aarch64-mac'") && text.contains("rask targets"),
        "the message should name the mistake and where the list is:\n{text}"
    );
}

// Mach-O keeps debug info in a `__DWARF` segment under `__debug_*`. Emitted
// with ELF's `.debug_*` names and no segment — which is what happened — ld64
// doesn't recognise them as debug sections, treats them as data, and applies
// DWARF's 8-byte absolute relocations at whatever offset the encoder picked:
// "pointer not aligned in 'anon-185'+0x23", and no macOS program linked. DWARF
// was skipped on Mach-O entirely to get the link back, which cost macOS its
// line numbers (#1184).
//
// The section table is read out of the object's own bytes: the names appear
// verbatim in the Mach-O headers, and looking for the wrong spelling is what
// catches a regression here.
#[test]
fn macho_debug_sections_use_the_macho_spelling() {
    let tmp = std::env::temp_dir();
    let out = tmp.join(format!("rask_dwarf_{}", std::process::id()));
    let obj = tmp.join(format!("rask_dwarf_{}.o", std::process::id()));
    let _ = std::fs::remove_file(&out);
    let _ = std::fs::remove_file(&obj);

    Command::new(rask_binary())
        .arg("compile")
        .arg("--target")
        .arg("x86_64-macos")
        .arg(fixture("arithmetic.rk"))
        .arg("-o")
        .arg(&out)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask");

    let artifact = if obj.exists() { &obj } else { &out };
    let bytes = std::fs::read(artifact).expect("no Mach-O artifact");
    let has = |needle: &str| {
        bytes
            .windows(needle.len())
            .any(|w| w == needle.as_bytes())
    };
    assert!(has("__DWARF"), "debug info should be in a __DWARF segment");
    assert!(has("__debug_info"), "and named __debug_info");
    assert!(has("__debug_line"), "line table too — that's what a debugger reads");
    assert!(
        !has(".debug_info"),
        "the ELF spelling is what ld64 mistook for data",
    );
    // And the object says which platform it is for. Without the load command
    // ld64 guesses — correctly, and out loud, on every macOS compile. The
    // command is cmd=0x32 followed by cmdsize=24, which is specific enough to
    // look for as bytes.
    let build_version: [u8; 8] = [0x32, 0, 0, 0, 24, 0, 0, 0];
    assert!(
        bytes.windows(8).any(|w| w == build_version),
        "LC_BUILD_VERSION should be among the load commands",
    );

    let _ = std::fs::remove_file(&out);
    let _ = std::fs::remove_file(&obj);
}

// A package's debug build had no line table for its own code. A source
// location reached the DWARF writer as a bare byte offset, and offset 120 is in
// every file of a package, so with more than one file the writer left DWARF out
// (#2076). `gdb` on the binary showed addresses and nothing else.
//
// `util.rk` is longer than `main.rk`, so a line number past the end of `main.rk`
// can only be right if it was read against `util.rk`.
#[cfg(target_os = "linux")]
#[test]
fn a_package_debug_build_has_a_line_table_naming_every_file() {
    let dir = std::env::temp_dir()
        .join(format!("rask_pkgdwarf_{}_{}", std::process::id(), next_tmp_id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("rask.toml"), r#"schema = "rask-package@1"

[package]
name = "pkgdwarf"
version = "0.1.0"
description = "line table across two files"
"#).unwrap();
    std::fs::write(dir.join("main.rk"), "func main() {\n    let a = double(21)\n    println(\"{a}\")\n    let b = triple(a)\n    println(\"{b}\")\n}\n").unwrap();
    std::fs::write(dir.join("util.rk"), "func double(n: i64) -> i64 {\n    let r = n * 2\n    return r\n}\n\nfunc triple(n: i64) -> i64 {\n    let r = n * 3\n    println(\"tripling\")\n    return r\n}\n").unwrap();

    let build = Command::new(rask_binary())
        .arg("build")
        .arg(&dir)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask build");
    assert!(build.status.success(), "build failed: {}", String::from_utf8_lossy(&build.stderr));
    let exe = dir.join("build").join("debug").join("pkgdwarf");

    let dump = match Command::new("objdump").arg("--dwarf=decodedline").arg(&exe).output() {
        Ok(o) => String::from_utf8_lossy(&o.stdout).into_owned(),
        Err(_) => {
            eprintln!("no objdump here; skipping");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
    };
    // Rows read `<file> <line> <address> ...`; the C runtime's rows are there too.
    let lines_in = |file: &str| -> Vec<u32> {
        dump.lines()
            .filter_map(|l| {
                let mut it = l.split_whitespace();
                if it.next()? != file {
                    return None;
                }
                it.next()?.parse().ok()
            })
            .collect()
    };
    let main_lines = lines_in("main.rk");
    let util_lines = lines_in("util.rk");
    assert!(!main_lines.is_empty(), "the line table should name main.rk:\n{dump}");
    assert!(!util_lines.is_empty(), "the line table should name util.rk:\n{dump}");
    assert!(
        main_lines.iter().all(|&n| (1..=6).contains(&n)),
        "main.rk has 6 lines; a row past that was read against the wrong file: {main_lines:?}"
    );
    assert!(
        util_lines.iter().any(|&n| n >= 7),
        "triple's body is on util.rk lines 7-9: {util_lines:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

const BUILT_MESSAGE_SRC: &str = r#"
func label(n: i64) -> string {
    return "label number {n} of many"
}

func skip_at(depth: i64) -> i64 {
    let w: Vec<i64> = [depth]
    if depth > 2 {
        skip("deep enough")
    }
    return skip_at(depth + 1) + w.len().to<i64>()!
}

test "deep skip" {
    let k = skip_at(0)
}

test "built skip" {
    let s = label(4)
    skip("built {s}")
}

test "built assert" {
    let s = label(7)
    assert s.len() == 0, "msg {s}"
}

test "built check" {
    let s = label(8)
    check s.len() == 0, "chk {s}"
}

test "built panic" {
    let s = label(3)
    panic("deep {s}")
}

func main() {}
"#;

// A message the program builds at run time is a Rask string, not a C string.
// Native handed it to the C side as `char *`, so a built panic, assert or
// check message printed the string's header bytes, and a built skip reason
// was dropped for "skipped" (#1517). A skip deep in a call also picked up a
// `file:line:` left over from an earlier call (#1519).
#[test]
fn built_failure_messages_print_on_both_backends() {
    for interp in [true, false] {
        let mode = if interp { "interp" } else { "native" };
        let out = run_rask_test_source(BUILT_MESSAGE_SRC, interp);
        for want in [
            "SKIP deep skip (deep enough)",
            "SKIP built skip (built label number 4 of many)",
            "msg label number 7 of many",
            "chk label number 8 of many",
            "deep label number 3 of many",
        ] {
            assert!(out.contains(want), "{mode}: missing {want:?} in:\n{out}");
        }
    }
}

// `rask run <dir> --interp` checked for a directory before it looked at the
// flag, so a package always ran native and nothing said so. A native run
// leaves `build/` behind; the interpreter writes nothing.
#[test]
fn run_interp_on_a_package_directory_uses_the_interpreter() {
    let dir = std::env::temp_dir().join(format!("rask_interp_pkg_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("rask.toml"),
        "schema = \"rask-package@1\"\n\n[package]\nname = \"interp-pkg\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("main.rk"),
        "import os\n\nfunc main() {\n    println(\"args {os.args().len()}\")\n}\n",
    )
    .unwrap();

    let out = Command::new(rask_binary())
        .arg("run")
        .arg(&dir)
        .args(["--interp", "--", "a", "b"])
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask run --interp");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let built = dir.join("build").exists();
    let _ = std::fs::remove_dir_all(&dir);

    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(stdout.trim(), "args 3");
    assert!(!built, "`--interp` compiled the package natively");
}

// `rask check <dir>` checked the package's first file on its own
// and printed OK over errors in every other file. And a file that didn't
// parse made the package look like no package at all.
#[test]
fn check_on_a_package_directory_checks_every_file() {
    let dir = std::env::temp_dir().join(format!("rask_check_pkg_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("rask.toml"), "schema = \"rask-package@1\"\n\n[package]\nname = \"check-pkg\"\nversion = \"0.1.0\"\n").unwrap();
    std::fs::write(dir.join("main.rk"), "func main() {\n    println(\"hi\")\n}\n").unwrap();
    let check = |dir: &std::path::Path| {
        let out = Command::new(rask_binary())
            .arg("check")
            .arg(dir)
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .output()
            .expect("failed to run rask check");
        (out.status.success(), String::from_utf8_lossy(&out.stderr).to_string())
    };

    std::fs::write(dir.join("other.rk"), "func broken() {\n    let x: i32 = \"nope\"\n}\n").unwrap();
    let (ok_type, err_type) = check(&dir);

    std::fs::write(dir.join("other.rk"), "func broken() {\n    let x = (\n}\n").unwrap();
    let (ok_parse, err_parse) = check(&dir);
    let _ = std::fs::remove_dir_all(&dir);

    assert!(!ok_type, "a type error in other.rk passed the check");
    assert!(err_type.contains("E0308"), "stderr: {err_type}");
    assert!(!ok_parse, "a parse error in other.rk passed the check");
    assert!(err_parse.contains("other.rk"), "the parse error should name its file: {err_parse}");
    assert!(!err_parse.contains("Is a directory"), "stderr: {err_parse}");
}

/// A project directory: `rask.toml` and the given files, by path.
fn temp_project(tag: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("rask_{}_{}_{}", tag, std::process::id(), next_tmp_id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("rask.toml"),
        "schema = \"rask-package@2\"\n\n[package]\nname = \"proj\"\nversion = \"0.1.0\"\ndescription = \"test\"\nlicense = \"MIT OR Apache-2.0\"\n",
    )
    .unwrap();
    for (path, text) in files {
        let p = dir.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    dir
}

/// `rask run <mode> <dir>`: stdout and stderr together, and whether it worked.
fn run_project(mode: &str, dir: &std::path::Path) -> (String, bool) {
    let out = Command::new(rask_binary())
        .args(["run", mode])
        .arg(dir)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask run");
    (format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)), out.status.success())
}

/// A sub-package's function and struct literal, from the root, on both
/// backends: the interpreter couldn't find `pa.via_a` (#1730) and native
/// lowering had no layout for `pa.Pt(v: 9)` (#1728).
#[test]
fn a_sub_packages_functions_and_structs_work_on_both_backends() {
    let dir = temp_project(
        "subpkg_both",
        &[
            ("pa/a.rk", "public func via_a(x: i32) -> i32 {\n    return x + 1\n}\n\npublic struct Pt {\n    public v: i32\n}\n"),
            ("main.rk", "import pa\n\nfunc main() {\n    let p = pa.Pt(v: 9)\n    println(\"{pa.via_a(4)} {p.v}\")\n}\n"),
        ],
    );
    for mode in ["--native", "--interp"] {
        let (out, ok) = run_project(mode, &dir);
        assert!(ok && out.contains("5 9"), "{mode}:\n{out}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Two packages import different headers as `c`. Each `c` means its own
/// package's header: macros, folded or not, and structs (#1729).
#[test]
fn a_c_import_alias_means_its_own_packages_header() {
    let dir = temp_project(
        "calias",
        &[
            ("pa/a.h", "#ifndef A_H\n#define A_H\nstruct pt { int x; };\n#define F(X) ((X) + 1)\n#endif\n"),
            ("b.h", "#ifndef B_H\n#define B_H\nstruct pt { long y; long z; };\n#define F(X) ((X) * 100)\n#endif\n"),
            (
                "pa/a.rk",
                "import c \"a.h\" as c\n\npublic func via_a(x: i32) -> i32 {\n    return c.F(x) + c.F(1)\n}\n\n\
                 public func pt_x() -> i32 {\n    let p = c.Pt(x: 7)\n    return p.x\n}\n",
            ),
            (
                "main.rk",
                "import pa\nimport c \"b.h\" as c\n\nfunc main() {\n    let n = 4\n    let q = c.Pt(y: 7, z: 8)\n\
                 \x20   println(\"{c.F(n)} {c.F(4)} {pa.via_a(n)} {q.z} {pa.pt_x()}\")\n}\n",
            ),
        ],
    );
    for mode in ["--native", "--interp"] {
        let (out, ok) = run_project(mode, &dir);
        assert!(ok && out.contains("400 400 7 8 7"), "{mode}:\n{out}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A C macro is no link symbol, so it belongs to its package like a
/// function: `pa`'s macro `F` and the root's `func F` are two things, each
/// reached by its own name (#1729, #1744). Within one package a function and
/// a macro of one name are a duplicate.
#[test]
fn a_c_macro_belongs_to_its_package() {
    let dir = temp_project(
        "macro_pkg",
        &[
            ("pa/a.rk", "@c_macro(\"(X + 1)\")\npublic extern \"C\" func F(X: _) -> _\n\npublic func twice(x: i32) -> i32 {\n    return F(F(x))\n}\n"),
            ("main.rk", "import pa\n\nfunc F(x: i32) -> i32 {\n    return x * 100\n}\n\nfunc main() {\n    let n: i32 = 4\n    println(\"{F(4)} {pa.F(n)} {pa.twice(n)} {comptime pa.F(1)}\")\n}\n"),
        ],
    );
    for mode in ["--native", "--interp"] {
        let (out, ok) = run_project(mode, &dir);
        assert!(ok && out.contains("400 5 6 2"), "{mode}:\n{out}");
    }
    let _ = std::fs::remove_dir_all(&dir);

    let dir = temp_project(
        "macro_dup",
        &[(
            "main.rk",
            "@c_macro(\"(X + 1)\")\nextern \"C\" func F(X: _) -> _\n\nfunc F(x: i32) -> i32 {\n    return x\n}\n\nfunc main() {\n    println(\"{F(4)}\")\n}\n",
        )],
    );
    let (out, ok) = run_project("--native", &dir);
    assert!(!ok && out.contains("E0201") && out.contains("`F`"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A sub-package's names are reached only through it (modules/IM1), and a
/// root declaration may share one (#1744). Nested packages bind their last
/// segment (IM2), and a `src/` layout's `main` is still the entry point.
#[test]
fn a_sub_package_is_its_own_namespace() {
    let dir = temp_project(
        "subpkg_ns",
        &[
            ("pa/a.rk", "import pa.sub\n\npublic func f(x: i32) -> i32 {\n    return sub.f(x) + 1\n}\n"),
            ("pa/sub/s.rk", "public func f(x: i32) -> i32 {\n    return x * 10\n}\n"),
            ("main.rk", "import pa\n\nfunc f(x: i32) -> i32 {\n    return x\n}\n\nfunc main() {\n    println(\"{f(2)} {pa.f(2)}\")\n}\n"),
        ],
    );
    for mode in ["--native", "--interp"] {
        let (out, ok) = run_project(mode, &dir);
        assert!(ok && out.contains("2 21"), "{mode}:\n{out}");
    }
    std::fs::write(dir.join("main.rk"), "import pa\n\nfunc main() {\n    println(\"{sub.f(2)}\")\n}\n").unwrap();
    let (out, ok) = run_project("--native", &dir);
    assert!(!ok && out.contains("sub"), "a package's names aren't reachable without importing it:\n{out}");
    let _ = std::fs::remove_dir_all(&dir);

    let dir = temp_project(
        "subpkg_src",
        &[("src/main.rk", "func helper() -> i32 {\n    return 7\n}\n\nfunc main() {\n    println(\"{helper()}\")\n}\n")],
    );
    for mode in ["--native", "--interp"] {
        let (out, ok) = run_project(mode, &dir);
        assert!(ok && out.contains('7'), "{mode}:\n{out}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A struct `bindc` wrote, handed to a macro from another header whose
/// header includes the struct's own one, with no include guard anywhere.
/// The macro's C needs the struct's header, and must not include it twice
/// (#1729).
#[test]
fn a_bindc_struct_reaches_another_headers_macro() {
    let dir = temp_project(
        "bindc_struct",
        &[
            ("pa/s.h", "struct pt { int v; };\n"),
            ("m.h", "#include \"pa/s.h\"\n#define PV(P) ((P)->v)\n"),
            ("other.h", "#define PW(P) ((P)->v * 2)\n"),
            ("main.rk", "import pa\nimport c \"m.h\" as m\nimport c \"other.h\" as o\n\nfunc main() {\n    mut p = pa.make(9)\n    println(\"{unsafe m.PV(&p)} {unsafe o.PW(&p)}\")\n}\n"),
        ],
    );
    let bindc = Command::new(rask_binary())
        .current_dir(&dir)
        .args(["bindc", "pa/s.h", "-o", "pa/s.rk"])
        .output()
        .expect("failed to run rask bindc");
    assert!(bindc.status.success(), "{}", String::from_utf8_lossy(&bindc.stderr));
    let mut bound = std::fs::read_to_string(dir.join("pa").join("s.rk")).unwrap();
    assert!(bound.contains("header: \"s.h\""), "bindc writes the struct's header:\n{bound}");
    bound.push_str("\npublic func make(v: i32) -> Pt {\n    return Pt(v: v)\n}\n");
    std::fs::write(dir.join("pa").join("s.rk"), bound).unwrap();
    let (out, ok) = run_project("--native", &dir);
    assert!(ok && out.contains("9 18"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A struct defined in a function's return type is both: `bindc` writes the
/// struct and the function, and the function hands one back. It used to
/// write `func () -> Mkpair`, which doesn't parse (#1751).
#[test]
fn bindc_a_struct_defined_in_a_return_type() {
    let dir = temp_project(
        "bindc_ret_struct",
        &[
            (
                "pa/s.h",
                "struct pair { int a; } mkpair(void);\n\
                 static inline struct pair mk(int a) { struct pair p = { a }; return p; }\n",
            ),
            ("main.rk", "import pa\n\nfunc main() {\n    let p = unsafe pa.mk(7)\n    println(\"{p.a}\")\n}\n"),
        ],
    );
    let bindc = Command::new(rask_binary())
        .current_dir(&dir)
        .args(["bindc", "pa/s.h", "-o", "pa/s.rk"])
        .output()
        .expect("failed to run rask bindc");
    assert!(bindc.status.success(), "{}", String::from_utf8_lossy(&bindc.stderr));
    let bound = std::fs::read_to_string(dir.join("pa").join("s.rk")).unwrap();
    assert!(bound.contains("func mkpair() -> Pair"), "{bound}");
    let (out, ok) = run_project("--native", &dir);
    assert!(ok && out.contains('7'), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A C struct over sixteen bytes travels by value copied onto the stack, both
/// into C and into a Rask function C calls. The interpreter used to hand C a
/// pointer where the copy belonged, so C read the pointer's bytes as fields
/// (#3070).
#[test]
fn a_large_c_struct_goes_by_value_on_both_backends() {
    let dir = temp_project(
        "large_c_struct",
        &[
            (
                "pa/s.h",
                "struct quad { long a; long b; long c; long d; };\n\
                 static inline struct quad mk(long a) { struct quad q = { a, a + 1, a + 2, a + 3 }; return q; }\n\
                 static inline long mix(struct quad q) { return q.a + q.b * 10 + q.c * 100 + q.d * 1000; }\n\
                 static inline long call_with(long (*f)(struct quad), long a) {\n\
                 \x20   struct quad q = { a, a + 1, a + 2, a + 3 }; return f(q);\n\
                 }\n",
            ),
            (
                "main.rk",
                "import c \"pa/s.h\"\n\n\
                 extern \"C\" func mix_back(q: c.Quad) -> c_long {\n\
                 \x20   return q.a + q.b * 10 + q.c * 100 + q.d * 1000\n\
                 }\n\n\
                 func main() {\n\
                 \x20   let q = unsafe c.mk(1)\n\
                 \x20   println(\"there {unsafe c.mix(q)}\")\n\
                 \x20   println(\"back {unsafe c.call_with(mix_back, 1)}\")\n\
                 }\n",
            ),
        ],
    );
    for mode in ["--native", "--interp"] {
        let (out, ok) = run_project(mode, &dir);
        assert!(ok && out.contains("there 4321") && out.contains("back 4321"), "{mode}: {out}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// C's `aligned(16)` and `packed` reach Rask's layout, so a struct with
/// either crosses by value where C puts it: an aligned one at a 16-byte
/// stack offset, both ways, and a packed one through memory (#3085). An
/// aligned member becomes an aligned field, packed struct or not.
#[test]
fn c_layout_attributes_cross_by_value_on_both_backends() {
    let dir = temp_project(
        "c_layout_attrs",
        &[
            (
                "pa/s.h",
                "struct al16 { long a; long b; long c; } __attribute__((aligned(16)));\n\
                 static inline struct al16 mk(long a) { struct al16 s = { a, a + 1, a + 2 }; return s; }\n\
                 static inline long mix(long p1, long p2, long p3, long p4, long p5, long p6, long p7, struct al16 s) {\n\
                 \x20   return p7 + s.a + s.b * 10 + s.c * 100;\n\
                 }\n\
                 static inline long call_with(long (*f)(long, long, long, long, long, long, long, struct al16), long a) {\n\
                 \x20   struct al16 s = { a, a + 1, a + 2 }; return f(1, 2, 3, 4, 5, 6, 7, s);\n\
                 }\n\
                 struct __attribute__((packed)) pk { char c; long x; };\n\
                 static inline struct pk mkpk(long x) { struct pk p = { 'a', x }; return p; }\n\
                 static inline long pkx(struct pk p) { return p.x; }\n\
                 static inline long pksize(void) { return sizeof(struct pk); }\n\
                 struct fa { char c; _Alignas(16) long x; };\n\
                 static inline struct fa mkfa(long x) { struct fa f = { 'a', x }; return f; }\n\
                 static inline long fax(struct fa f) { return f.x; }\n\
                 static inline long fasize(void) { return sizeof(struct fa); }\n\
                 struct __attribute__((packed)) pa { char c; int i __attribute__((aligned(2))); long z; };\n\
                 static inline struct pa mkpa(int i) { struct pa p = { 'a', i, 7 }; return p; }\n\
                 static inline long paz(struct pa p) { return p.i + p.z; }\n\
                 static inline long pasize(void) { return sizeof(struct pa); }\n",
            ),
            (
                "main.rk",
                "import c \"pa/s.h\"\nimport reflect\n\n\
                 extern \"C\" func mix_back(p1: c_long, p2: c_long, p3: c_long, p4: c_long, p5: c_long, p6: c_long, p7: c_long, s: c.Al16) -> c_long {\n\
                 \x20   return p7 + s.a + s.b * 10 + s.c * 100\n\
                 }\n\n\
                 func main() {\n\
                 \x20   let s = unsafe c.mk(1)\n\
                 \x20   println(\"there {unsafe c.mix(1, 2, 3, 4, 5, 6, 7, s)}\")\n\
                 \x20   println(\"back {unsafe c.call_with(mix_back, 1)}\")\n\
                 \x20   let p = unsafe c.mkpk(42)\n\
                 \x20   println(\"packed {p.x} {unsafe c.pkx(p)} {unsafe c.pksize()}\")\n\
                 \x20   let f = unsafe c.mkfa(9)\n\
                 \x20   println(\"field {f.x} {unsafe c.fax(f)} {unsafe c.fasize()} {reflect.size_of<c.Fa>()}\")\n\
                 \x20   let q = unsafe c.mkpa(5)\n\
                 \x20   println(\"packed field {q.i} {q.z} {unsafe c.paz(q)} {unsafe c.pasize()} {reflect.size_of<c.Pa>()}\")\n\
                 }\n",
            ),
        ],
    );
    for mode in ["--native", "--interp"] {
        let (out, ok) = run_project(mode, &dir);
        assert!(ok, "{mode}: {out}");
        for want in ["there 328", "back 328", "packed 42 42 9", "field 9 9 32 32", "packed field 5 7 12 14 14"] {
            assert!(out.contains(want), "{mode}: no `{want}` in {out}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// C's `__int128` binds as `i128`/`u128`, in a struct field, a parameter and a
/// result, and both backends agree with C on the values (#3086).
#[test]
fn a_c_int128_crosses_as_i128() {
    let dir = temp_project(
        "c_int128",
        &[
            (
                "pa/s.h",
                "struct wide { __int128 a; long b; long c; };\n\
                 static inline struct wide mkw(long a) { struct wide s = { a, a + 1, a + 2 }; return s; }\n\
                 static inline __int128 dbl(__int128 x) { return x * 2; }\n\
                 static inline unsigned __int128 udbl(unsigned __int128 x) { return x * 2; }\n",
            ),
            (
                "main.rk",
                "import c \"pa/s.h\"\n\n\
                 func main() {\n\
                 \x20   let s = unsafe c.mkw(1)\n\
                 \x20   println(\"made {s.b} {s.c} {s.a}\")\n\
                 \x20   let big: i128 = 1 << 100\n\
                 \x20   println(\"dbl {unsafe c.dbl(big) == big * 2} {unsafe c.dbl(-3)}\")\n\
                 \x20   let ub: u128 = 1 << 127\n\
                 \x20   println(\"udbl {unsafe c.udbl(ub)} {unsafe c.udbl(5)}\")\n\
                 }\n",
            ),
        ],
    );
    for mode in ["--native", "--interp"] {
        let (out, ok) = run_project(mode, &dir);
        assert!(ok, "{mode}: {out}");
        for want in ["made 2 3 1", "dbl true -6", "udbl 0 10"] {
            assert!(out.contains(want), "{mode}: no `{want}` in {out}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// An arithmetic C macro in `comptime` is computed while compiling (#1731).
#[test]
fn an_arithmetic_c_macro_runs_in_comptime() {
    for mode in ["--native", "--interp"] {
        let (stdout, stderr, code) = run_capture(mode, "c_macro_comptime.rk");
        assert_eq!(code, 0, "{mode}: {stderr}");
        assert_eq!(stdout, "16 8 40\n", "{mode}");
    }
}

/// C in `comptime` is refused for what it is. A macro has its body's
/// effects, so one that calls a C function is that function's: `abs` is
/// assumed to block (INF5). A `@memory_only` one blocks nothing and is still
/// C (#1731).
#[test]
fn c_in_comptime_is_refused_for_what_it_does() {
    let dir = temp_project(
        "macro_ct_c",
        &[(
            "main.rk",
            "extern \"C\" func abs(x: c_int) -> c_int\n@memory_only\nextern \"C\" func labs(x: c_long) -> c_long\n\n\
             @c_macro(\"abs(X)\", header: \"stdlib.h\")\nextern \"C\" func G(X: _) -> _\n\n\
             func main() {\n    let c = comptime G(2)\n    let d = comptime labs(2)\n    println(\"{c} {d}\")\n}\n",
        )],
    );
    let (out, ok) = run_project("--native", &dir);
    assert!(!ok, "{out}");
    assert!(out.contains("reaches a call that blocks at compile time — `G` does"), "{out}");
    assert!(out.contains("reaches C code at compile time — `labs` does"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `@memory_only` belongs on an `extern`, and there it's accepted. The table of
/// compiler annotations said anyone could write it, while an extern only lets
/// through the ones marked for externs, so the one place it goes rejected it.
#[test]
fn memory_only_on_an_extern_compiles() {
    let dir = temp_project(
        "memory_only_extern",
        &[(
            "main.rk",
            "@memory_only\nextern \"C\" func labs(x: c_long) -> c_long\n\n\
             func main() {\n    unsafe {\n        println(\"{labs(-3)}\")\n    }\n}\n",
        )],
    );
    let (out, ok) = run_project("--native", &dir);
    assert!(ok, "{out}");
    assert!(out.contains('3'), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// One header imported by the root and by a sub-package is one set of types:
/// a `c.Pt` the root builds is the `c.Pt` the package takes.
#[test]
fn one_header_imported_by_two_packages_is_one_set_of_types() {
    let dir = temp_project(
        "cshared",
        &[
            ("shared.h", "#ifndef S_H\n#define S_H\nstruct pt { int v; };\n#endif\n"),
            ("pa/a.rk", "import c \"../shared.h\" as c\n\npublic func get(p: c.Pt) -> i32 {\n    return p.v\n}\n"),
            ("main.rk", "import pa\nimport c \"shared.h\" as c\n\nfunc main() {\n    let p = c.Pt(v: 6)\n    println(\"{pa.get(p)}\")\n}\n"),
        ],
    );
    for mode in ["--native", "--interp"] {
        let (out, ok) = run_project(mode, &dir);
        assert!(ok && out.contains('6'), "{mode}:\n{out}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Imports whose package and alias names run together still get names of
/// their own: two packages both called `sub`, and a root alias `c_pa` beside
/// `pa`'s `c`.
#[test]
fn c_imports_never_share_names_by_spelling() {
    let header = |n: i32| format!("struct pt {{ int v; }};\n#define F(X) ((X) + {n})\n");
    let dir = temp_project(
        "cnames",
        &[
            ("pa/sub/s.h", &header(1)),
            ("pb/sub/s.h", &header(2)),
            ("pa/a.h", &header(3)),
            ("b.h", &header(4)),
            ("pa/sub/s.rk", "import c \"s.h\" as c\n\npublic func f(x: i32) -> i32 {\n    let p = c.Pt(v: x)\n    return c.F(p.v)\n}\n"),
            ("pb/sub/s.rk", "import c \"s.h\" as c\n\npublic func g(x: i32) -> i32 {\n    let p = c.Pt(v: x)\n    return c.F(p.v)\n}\n"),
            ("pa/a.rk", "import pa.sub\nimport c \"a.h\" as c\n\npublic func h(x: i32) -> i32 {\n    let y: i32 = sub.f(x)\n    return c.F(y)\n}\n"),
            ("pb/b.rk", "import pb.sub\n\npublic func k(x: i32) -> i32 {\n    return sub.g(x)\n}\n"),
            ("main.rk", "import pa\nimport pb\nimport c \"b.h\" as c_pa\n\nfunc main() {\n    let p = c_pa.Pt(v: 0)\n    println(\"{pa.h(0)} {pb.k(0)} {c_pa.F(p.v)}\")\n}\n"),
        ],
    );
    for mode in ["--native", "--interp"] {
        let (out, ok) = run_project(mode, &dir);
        assert!(ok && out.contains("4 2 4"), "{mode}:\n{out}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `rask bindc include/s.h -o src/s.rk` names the header as `src/s.rk`
/// reaches it, and the result builds.
#[test]
fn bindc_output_names_its_header_from_where_it_is_written() {
    let dir = temp_project(
        "bindc_where",
        &[
            ("include/s.h", "struct pt { int v; };\n#define PV(P) ((P)->v)\n"),
            ("main.rk", "func main() {\n    mut p = Pt(v: 3)\n    println(\"{unsafe PV(&p)}\")\n}\n"),
        ],
    );
    let bindc = Command::new(rask_binary())
        .current_dir(&dir)
        .args(["bindc", "include/s.h", "-o", "s.rk"])
        .output()
        .expect("failed to run rask bindc");
    assert!(bindc.status.success(), "{}", String::from_utf8_lossy(&bindc.stderr));
    let bound = std::fs::read_to_string(dir.join("s.rk")).unwrap();
    assert!(bound.contains("header: \"include/s.h\""), "{bound}");
    let (out, ok) = run_project("--native", &dir);
    assert!(ok && out.contains('3'), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The interpreter builds `pa.Pt { … }` as the package's `Pt`, so its
/// methods are found, and matches `pa.Shape.Circle(r)` patterns.
#[test]
fn the_interpreter_reads_package_qualified_types_and_patterns() {
    let dir = temp_project(
        "interp_pkg_types",
        &[
            (
                "pa/a.rk",
                "public struct Pt {\n    public v: i32\n}\n\nextend Pt {\n    public func get(self) -> i32 {\n        return self.v\n    }\n}\n\n\
                 public enum Shape {\n    Circle(i32)\n    Dot\n}\n",
            ),
            (
                "main.rk",
                "import pa\n\nfunc main() {\n    let p = pa.Pt(v: 7)\n    let s = pa.Shape.Circle(3)\n    match s {\n\
                 \x20       pa.Shape.Circle(r) => println(\"{p.get()} circle {r}\"),\n        pa.Shape.Dot => println(\"dot\"),\n    }\n}\n",
            ),
        ],
    );
    for mode in ["--native", "--interp"] {
        let (out, ok) = run_project(mode, &dir);
        assert!(ok && out.contains("7 circle 3"), "{mode}:\n{out}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every spelling of a sub-package import the resolver accepts reaches the
/// package's qualified names: the root's name in front, a nested package by
/// its short name, and `import pa.*` (#1744).
#[test]
fn sub_package_imports_in_every_spelling() {
    let dir = temp_project(
        "subpkg_spellings",
        &[
            ("pa/a.rk", "import sub\n\npublic struct Pt {\n    public x: i32\n}\n\npublic func make(x: i32) -> Pt {\n    return Pt(x: sub.f(x))\n}\n\npublic const LIMIT: i32 = 5\n"),
            ("pa/sub/s.rk", "public func f(x: i32) -> i32 {\n    return x + 1\n}\n"),
            ("pb/b.rk", "public func g() -> i32 {\n    return 30\n}\n"),
            ("main.rk", "import pa.*\nimport proj.pb\n\nfunc main() {\n    let q = make(3)\n    println(\"{q.x} {LIMIT} {pb.g()}\")\n}\n"),
        ],
    );
    for mode in ["--native", "--interp"] {
        let (out, ok) = run_project(mode, &dir);
        assert!(ok && out.contains("4 5 30"), "{mode}:\n{out}");
    }
    // From the root, `pa/sub` is `pa.sub`: its last segment alone names
    // nothing, wherever it sits.
    std::fs::write(dir.join("main.rk"), "import sub\n\nfunc main() {\n    println(\"{sub.f(1)}\")\n}\n").unwrap();
    let (out, ok) = run_project("--native", &dir);
    assert!(!ok && out.contains("sub"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Packages whose paths spell the same once joined (`pa/sub`, `pa_sub/`)
/// are still two, a sub-package's `main` beside the root's is an ordinary
/// function, and a private one is refused through its package too.
#[test]
fn sub_packages_keep_apart_and_keep_their_private_names() {
    let dir = temp_project(
        "subpkg_apart",
        &[
            ("pa/sub/s.rk", "public func f() -> i32 {\n    return 1\n}\n"),
            ("pa_sub/s.rk", "public func f() -> i32 {\n    return 2\n}\n"),
            ("pc/c.rk", "public func main() -> i32 {\n    return 3\n}\n\nfunc hidden() -> i32 {\n    return 4\n}\n"),
            ("main.rk", "import pa.sub\nimport pa_sub\nimport pc\n\nfunc main() {\n    println(\"{sub.f()} {pa_sub.f()} {pc.main()}\")\n}\n"),
        ],
    );
    for mode in ["--native", "--interp"] {
        let (out, ok) = run_project(mode, &dir);
        assert!(ok && out.contains("1 2 3"), "{mode}:\n{out}");
    }
    std::fs::write(dir.join("main.rk"), "import pc\n\nfunc main() {\n    println(\"{pc.hidden()}\")\n}\n").unwrap();
    let (out, ok) = run_project("--native", &dir);
    assert!(!ok && out.contains("E0877") && out.contains("private to `pc`"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A method's inferred `self` mode (GC9) belongs to the type its block
/// declares, as that block's package names it. Inference looked the type up
/// by bare name, so a sub-package's `Bag.add` that pushes made the program's
/// own reading `Bag.add` a `mutate self`, refused on a `let`; and a program
/// `Bag` hid the sub-package's from it, so the sub-package's `let` was
/// written through (#2949's fix, found by review).
#[test]
fn inferred_self_modes_keep_to_their_own_package() {
    let pa = "public struct Bag {\n    public items: Vec<string>\n\n    func add(self) {\n        self.items.push(\"x\")\n    }\n}\n\npublic func run() -> usize {\n    mut b = Bag(items: Vec.new())\n    b.add()\n    b.add()\n    return b.items.len()\n}\n";
    let dir = temp_project(
        "self_mode_namesake",
        &[
            ("pa/a.rk", pa),
            ("main.rk", "import pa\n\nstruct Bag {\n    items: Vec<string>\n\n    func add(self) -> usize {\n        return self.items.len()\n    }\n}\n\nfunc main() {\n    let b = Bag(items: Vec.new())\n    println(\"{b.add()} {pa.run()}\")\n}\n"),
        ],
    );
    for mode in ["--native", "--interp"] {
        let (out, ok) = run_project(mode, &dir);
        assert!(ok && out.contains("0 2"), "{mode}:\n{out}");
    }
    std::fs::write(dir.join("pa/a.rk"), pa.replace("mut b", "let b")).unwrap();
    std::fs::write(dir.join("main.rk"), "import pa\n\nstruct Bag {\n    n: i64\n}\n\nfunc main() {\n    println(\"{pa.run()}\")\n}\n").unwrap();
    let (out, ok) = run_project("--native", &dir);
    assert!(!ok && out.matches("E0302").count() == 2, "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A name a package doesn't export is refused where it's written, naming
/// the package and the nearest export. It used to fall through to method
/// lookup and surface as "couldn't work out the type", or name the internal
/// `__module_pa` (#1745).
#[test]
fn package_member_that_does_not_exist_is_named_at_the_use() {
    let dir = temp_project(
        "pkg_no_member",
        &[
            ("pa/a.rk", "public func fetch() -> i32 {\n    return 1\n}\n\npublic struct Point {\n    public x: i32\n}\n"),
            ("main.rk", "import pa\n\nfunc main() {\n    let a = pa.fech()\n    let b = pa.Nope(v: 9)\n    let c = pa.Pointt(x: 1)\n    let d = pa.fetchh\n    println(\"{a} {b} {c.x} {d}\")\n}\n"),
        ],
    );
    let (out, ok) = run_project("--native", &dir);
    assert!(!ok, "{out}");
    assert_eq!(out.matches("error[E0227]").count(), 4, "{out}");
    for member in ["fech", "Nope", "Pointt", "fetchh"] {
        assert!(out.contains(&format!("package `pa` has no public `{member}`")), "{member}:\n{out}");
    }
    assert!(out.contains("pa.fetch") && out.contains("pa.Point"), "{out}");
    assert!(!out.contains("__module") && !out.contains("E0361"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A sub-package's extern is the package's own name for its C function: the
/// root's `func labs` stays the root's, `pa.labs` is C's, two packages may
/// both declare it if they agree on its signature, and nothing declares it
/// bare for the root (#1754).
#[test]
fn a_sub_packages_extern_is_its_own() {
    let dir = temp_project(
        "subpkg_extern",
        &[
            ("pa/a.rk", "public extern \"C\" func labs(x: i64) -> i64\n"),
            ("pb/b.rk", "public extern \"C\" func labs(x: i64) -> i64\n\npublic func pos(x: i64) -> i64 {\n    return unsafe labs(x)\n}\n"),
            (
                "main.rk",
                "import pa\nimport pb\n\nfunc labs(x: i64) -> i64 {\n    return 0\n}\n\n\
                 func main() {\n    println(\"{labs(-3)} {unsafe pa.labs(-4)} {pb.pos(-5)}\")\n}\n",
            ),
        ],
    );
    let (out, ok) = run_project("--native", &dir);
    assert!(ok && out.contains("0 4 5"), "{out}");

    std::fs::write(dir.join("main.rk"), "import pa\n\nfunc main() {\n    println(\"{unsafe labs(-3)}\")\n}\n").unwrap();
    let (out, ok) = run_project("--native", &dir);
    assert!(!ok && out.contains("`labs`"), "a package's extern isn't the root's:\n{out}");

    std::fs::write(dir.join("pb/b.rk"), "public extern \"C\" func labs(x: i32) -> i64\n").unwrap();
    std::fs::write(dir.join("main.rk"), "import pa\nimport pb\n\nfunc main() {\n    println(\"{unsafe pa.labs(-3)}\")\n}\n").unwrap();
    let (out, ok) = run_project("--native", &dir);
    assert!(!ok && out.contains("E0213"), "one C function, two signatures:\n{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A variant of `T` on a flat `T? or E` is three steps down: the success side,
/// the option holding a value, then the variant. Testing only the first read
/// the option's tag word as `Light`'s, so `Light.Green` answered true to `is
/// Light.Red`, and `Shape.Circle(x)` bound `x` out of the wrong bytes. Native
/// only: the interpreter matches none of these yet.
#[test]
fn a_variant_inside_a_flat_option_result_tests_every_step() {
    let expected = "0: Red=true Green=false\n1: Red=false Green=true\n\
                    2: Red=false Green=false\n3: Red=false Green=false\n\
                    circle 1.5\nnone\nis label q2\nlabel q2\nerr\n";
    let (native, code) = run_native("flat_option_variant_path.rk");
    assert_eq!(code, 0, "native: {native}");
    assert_eq!(native, expected, "native");
}

// ctrl.comptime/CT50: a template's copies are told apart by their instance's
// types. The interpreter matched them by the types' printed names, which drop
// the module, so `Item` and `helpers.Item` shared one copy.
#[test]
fn template_copies_for_types_sharing_a_name_stay_apart_on_both_backends() {
    let expected = "a,b,c,\nid,tag,\n";
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "template_package");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        assert!(stdout.ends_with(expected), "{}: {}", mode, stdout);
    }
}

// ctrl.comptime/CT50: `rask run` on a file with a `test` block. Finding the
// instances to write out swapped `main` for the test runner's, so nothing
// `main` called was written out and the backends met a `comptime for`.
#[test]
fn a_template_reached_from_main_beside_a_test_block() {
    const SRC: &str = r#"import std.reflect

struct Reading {
    id: i64
    temp: f64
}

func show<T>(v: T) -> string {
    mut out = ""
    comptime for f in reflect.fields<T>() {
        out = "{out}{f.name};"
    }
    return out
}

func main() {
    println(show(Reading(id: 1, temp: 2.5)))
}

test "t" {
    assert true
}
"#;
    for interp in [false, true] {
        let out = run_rask_run_source(SRC, interp);
        assert!(out.contains("id;temp;"), "interp={interp}:\n{out}");
    }
}

// A `mutate` parameter is the caller's slot: when a panic unwinds out of the
// callee, the caller's unwinding releases what's in it. The callee released
// it too, once just before the panic and once more from its own unwind
// record, so the test runner died of a double free and the tests after the
// panicking one never ran.
#[test]
fn a_panic_in_a_callee_leaves_its_mutate_argument_to_the_caller() {
    const SRC: &str = r#"enum Direction {
    North
    South
}

func boom() -> i64 {
    todo()
}

struct Room {
    exits: Map<Direction, usize>
}

struct World {
    rooms: Vec<Room>
}

func connect(mutate w: World, d: Direction) {
    w.rooms[0].exits[d] = 1
    let q = boom()
}

test "panics in the callee" {
    mut w = World(rooms: Vec.new())
    w.rooms.push(Room(exits: Map.new()))
    connect(mutate w, Direction.North)
}

test "runs after it" {
    assert 1 == 1
}
"#;
    for interp in [false, true] {
        let out = run_rask_test_source(SRC, interp);
        assert!(out.contains("2 tests, 1 passed, 1 failed"), "interp={interp}:\n{out}");
    }
}

// std.reflect: a field typed by a type parameter reports what the instance put
// there. `Row<Flag>.x` is a `Flag`, read from a cell as a `bool`; the wire kind
// and the codec facts were worked out from the bare `T` and said "other" with no
// `decode`, so csv refused a valid cell. Native only: the interpreter's
// `json.decode` doesn't build a generic struct at all.
#[test]
fn csv_reads_a_generic_structs_custom_field_as_its_wire_type() {
    let (stdout, code) = run_native("csv_generic_custom.rk");
    assert_eq!(code, 0, "{stdout}");
    assert_eq!(
        stdout,
        "2 true false\nCSV row 2, column \"x\": \"maybe\" is not true or false\n",
    );
}

// A stack overflow inside an ensure that runs while a panic unwinds is a
// secondary panic: reported, contained, and the first panic is the task's.
// The interpreter used to treat its overflow as an interpreter failure rather
// than a panic, so it swallowed it with no report while native printed one.
// The two backends word the overflow differently, so this checks what both
// report instead of comparing their output byte for byte.
#[test]
fn an_overflow_in_an_unwinding_ensure_is_a_reported_secondary_panic() {
    for mode in ["--interp", "--native"] {
        let (stdout, stderr, code) = run_capture(mode, "overflow_in_ensure.rk");
        assert_eq!(code, 0, "{}: {}", mode, stderr);
        let lines: Vec<&str> = stdout.lines().collect();
        assert_eq!(lines.len(), 2, "{}: {}{}", mode, stdout, stderr);
        assert!(
            lines[0].starts_with("panicked: ") && lines[0].ends_with("overflow_in_ensure.rk:13: plain"),
            "{}: the first panic should be the task's: {}", mode, stdout,
        );
        assert_eq!(lines[1], "after: 10", "{}", mode);
        let reports: Vec<&str> = stderr
            .lines()
            .filter(|l| l.contains("secondary panic during unwind") && l.contains("overflow_in_ensure.rk:4"))
            .collect();
        assert_eq!(reports.len(), 2, "{}: both ensures should report: {}", mode, stderr);
    }
}

// Dropping a deep value frees what it owns level by level, in the C runtime,
// which has no stack limit check of its own. Done by plain recursion, an
// 8000-link chain dropped in a task ran past its 1 MiB stack and aborted in
// the stack guard. The runtime now queues a nested free near the limit
// instead of recursing. Native only: the interpreter's own drop of a value
// this deep overflows the Rust stack (#2077), and at depths it
// survives it takes minutes.
#[test]
fn a_value_too_deep_to_free_recursively_is_freed() {
    let (stdout, stderr, code) = run_capture("--native", "deep_drop.rk");
    assert_eq!(code, 0, "{}", stderr);
    assert_eq!(
        stdout,
        "chain 199999\ntree 199999\ntask chain 49999\ntask tree 49999\n",
        "{}", stderr,
    );
}

// A stack overflow is reported at the function whose entry caught it. A
// closure's compiled function carried no source position, so an overflow
// caught at a closure's entry panicked with no file or line (ctrl.panics/S6).
#[test]
fn an_overflow_caught_in_a_closure_says_where() {
    let (_, stderr, code) = run_capture("--native", "overflow_in_closure.rk");
    assert_eq!(code, 101, "{}", stderr);
    assert!(
        stderr.contains("overflow_in_closure.rk:2:") || stderr.contains("overflow_in_closure.rk:3:"),
        "should name `go` or its closure: {}", stderr,
    );
}

// A recursive function's frame is paid at every level. Inlining a helper's
// 4.8K array into it, though the helper only runs at the bottom, made each
// level that much bigger and `rec(3000)` overflowed natively; the interpreter
// finished it.
#[test]
fn a_helper_with_an_array_is_not_inlined_into_recursion() {
    let (stdout, stderr, code) = run_capture("--native", "inlined_into_recursion.rk");
    assert_eq!(code, 0, "{}", stderr);
    assert_eq!(stdout, "start\n3007\n");
}

/// The value cap counts pointers as 8 bytes on every target (#2066),
/// so a type over it on x86_64 is over it on wasm32 too. Measured with the
/// target's own pointers, `[Vec<i64>; 8193]` fit in 32 KiB there and the same
/// program compiled on one machine and not the other.
#[test]
fn the_value_cap_counts_the_same_on_a_32_bit_target() {
    let out = Command::new(rask_binary())
        .arg("compile")
        .arg("--dump-mir")
        .arg("--target")
        .arg("wasm32-none")
        .arg(fixture("value_cap_any_target.rk"))
        .output()
        .expect("failed to run rask compile");
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("E0980"), "wasm32 accepted a value over 64 KiB:\n{text}");
}

/// A value that only a generic instance makes too large is refused by both
/// backends. The interpreter used to run it and print 40000 (#2092).
#[test]
fn a_value_over_the_cap_that_only_an_instance_makes_is_refused() {
    for backend in ["--native", "--interp"] {
        let (stdout, stderr, code) = run_capture(backend, "value_too_large_generic_instance.rk");
        assert_ne!(code, 0, "{backend}: ran it and printed {stdout:?}");
        assert!(stderr.contains("E0980"), "{backend}: {stderr}");
    }
}

/// A test that panics inside `using ThreadPool` leaves the next test with the
/// pool closed, on every backend.
#[test]
fn pool_block_is_closed_after_a_test_panics_in_it() {
    let file = fixture("pool_block_closed_after_test_panic.rk");
    for args in [vec!["test"], vec!["test", "--interp"], vec!["test", "--sim", "--seed", "1"]] {
        let out = Command::new(rask_binary())
            .args(&args)
            .arg(&file)
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .output()
            .expect("failed to run rask test");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert!(
            combined.contains("3 tests, 1 passed, 2 failed"),
            "{args:?}: only the fresh block should pass:\n{combined}"
        );
        assert!(
            combined.contains("ThreadPool.spawn requires `using ThreadPool` context"),
            "{args:?}: the stored call should panic:\n{combined}"
        );
        assert!(!combined.contains("without a pool"), "{args:?}: ran on a leftover pool:\n{combined}");
    }
}

/// A spawn reached through an `any` call panics with no block open
/// (conc.async/CC3), on every backend. The interpreter ran a task that borrows
/// its frame without asking for a runtime, so both spawns here printed their
/// answers there.
#[test]
fn spawn_through_any_panics_without_its_block() {
    let file = fixture("spawn_through_any_needs_runtime.rk");
    for args in [vec!["test"], vec!["test", "--interp"]] {
        let out = Command::new(rask_binary())
            .args(&args)
            .arg(&file)
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .output()
            .expect("failed to run rask test");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert!(
            combined.contains("3 tests, 1 passed, 2 failed"),
            "{args:?}: only the test with its blocks open should pass:\n{combined}"
        );
        assert!(
            combined.contains("ThreadPool.spawn requires `using ThreadPool` context"),
            "{args:?}: the pool spawn should panic:\n{combined}"
        );
        assert!(combined.contains("using Multitasking"), "{args:?}: the green spawn should panic:\n{combined}");
    }
}

#[test]
fn ownership_on_mir_finds_reads_after_a_move() {
    let out = Command::new(rask_binary())
        .arg("check")
        .arg(fixture("moves_on_mir.rk"))
        .output()
        .expect("failed to run rask check");
    let combined = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let mut sites = error_sites(&combined);
    sites.retain(|(_, c)| c.is_some());
    assert_eq!(
        sites,
        vec![
            (21, Some("E0800".into())),
            (31, Some("E0813".into())),
            (37, Some("E0800".into())),
            (53, Some("E0813".into())),
            (87, Some("E0800".into())),
            (96, Some("E0813".into())),
            (103, Some("E0800".into())),
        ],
        "{combined}"
    );
    assert!(!out.status.success());
}

#[test]
fn ownership_on_mir_keeps_parameters_the_callers() {
    let out = Command::new(rask_binary())
        .arg("check")
        .arg(fixture("params_on_mir.rk"))
        .output()
        .expect("failed to run rask check");
    let combined = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let mut sites = error_sites(&combined);
    sites.retain(|(_, c)| c.is_some());
    assert_eq!(
        sites,
        vec![
            (15, Some("E0835".into())),
            (20, Some("E0872".into())),
            (31, Some("E0836".into())),
            (42, Some("E0835".into())),
        ],
        "{combined}"
    );
    assert!(!out.status.success());
}

#[test]
fn ownership_on_mir_follows_fields_moved_out() {
    let out = Command::new(rask_binary())
        .arg("check")
        .arg(fixture("fields_on_mir.rk"))
        .output()
        .expect("failed to run rask check");
    let combined = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let mut sites = error_sites(&combined);
    sites.retain(|(_, c)| c.is_some());
    sites.sort();
    assert_eq!(sites, vec![(31, Some("E0805".into())), (44, Some("E0959".into()))], "{combined}");
    assert!(!out.status.success());
}

/// Error lines `rask check` prints for a fixture.
fn check_error_count(name: &str) -> usize {
    let out = Command::new(rask_binary())
        .arg("check")
        .arg(fixture(name))
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask check");
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    text.lines().filter(|l| l.starts_with("error[")).count()
}

/// A mistake in a generic body is one error however many instances repeat
/// it, though each instance's message names its own types (`Vec<i64>`,
/// `Vec<string>`). Keyed on the message, this printed three.
#[test]
fn generic_instances_repeating_one_mistake_report_it_once() {
    assert_eq!(check_error_count("instance_errors_one_per_mistake.rk"), 1);
}

/// Two different mistakes a `Conn` makes in one generic body are two errors
/// at the call, even though both headlines read the same: each points at its
/// own line in the body.
#[test]
fn generic_instance_with_two_mistakes_reports_both() {
    assert_eq!(check_error_count("instance_errors_two_mistakes_one_call.rk"), 2);
}

// #1818: popping a link out of a vector takes back its share of the
// container's record on the node, so `delete` doesn't rescan the vector for
// an entry that left. Only the time shows it: left in place, the record made
// popping and deleting 100 000 nodes take about two minutes (each delete
// scanned what was left); taken back, a fraction of a second. The bound
// leaves room for a slow machine and still fails the quadratic version.
#[test]
fn pop_then_delete_stays_linear() {
    let src = r#"
import memory.Link
import memory.Rack

struct Nd {
    id: i64
}

func main() {
    mut g: Rack<Nd> = Rack.new()
    mut hs: Vec<Link<Nd>> = Vec.new()
    for i in 0..100000 {
        hs.push(g.insert(Nd(id: i)))
    }
    mut total = 0
    while hs.pop() is Link<Nd> as h {
        total += h.id
        g.delete(h)
    }
    println("total {total} left {g.len()}")
}
"#;
    let start = std::time::Instant::now();
    let out = run_rask_run_source(src, false);
    let took = start.elapsed();
    assert!(out.contains("total 4999950000 left 0"), "wrong answer: {}", out);
    assert!(
        took < std::time::Duration::from_secs(30),
        "popping then deleting 100 000 nodes took {:?}: delete is rescanning the vector",
        took,
    );
}

// #2411: `take v[0].next` empties the slot and hands the box over, so the
// E0956 fix offers it for an element's field too, but not through a
// borrowed collection.
#[test]
fn take_hint_offers_element_fields() {
    let (failed, out) = compile_error_output("take_hint_offers_element_fields.rk");
    assert!(failed, "giving away a box its field still holds fails: {}", out);
    assert!(out.contains("the slot first: `take v[0].next`"), "an element of a `mutate` Vec gets the hint: {}", out);
    assert!(out.contains("the slot first: `take s.next`"), "a loop or `with` binding gets the hint: {}", out);
    assert_eq!(
        out.matches("the slot first: `take ").count(),
        5,
        "every writable place is offered `take`; a borrowed `v`, a `with` over it and an index the hint can't spell aren't: {}",
        out
    );
}

// A `test` block becomes a function the runner calls. It used to be named
// `__test_0`, which a program can write too: its own `__test_0` was then
// dropped as a duplicate of the runner's, and every call to it failed to
// lower, in `rask run` as well as `rask test`.
#[test]
fn a_program_function_named_like_a_test_body_is_kept() {
    let src = "\
func __test_0() -> i64 {
    return 41
}

test \"calls it\" {
    assert __test_0() == 41
}

func main() {
    println(\"{__test_0() + 1}\")
}
";
    let file = std::env::temp_dir().join(format!("rask_test_name_{}_{}.rk", std::process::id(), next_tmp_id()));
    std::fs::write(&file, src).unwrap();
    for args in [vec!["test"], vec!["test", "--interp"], vec!["run"]] {
        let out = Command::new(rask_binary())
            .args(&args)
            .arg(&file)
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .output()
            .expect("failed to run rask");
        let combined = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "{args:?}:\n{combined}");
        let expected = if args[0] == "run" { "42" } else { "1 passed" };
        assert!(combined.contains(expected), "{args:?}:\n{combined}");
    }
}

// A program's own empty `func drop` shares its name with a body-less stdlib
// native. Whether a function is compiled was decided by that name, so the
// program's was skipped and the call failed in codegen.
#[test]
fn a_program_function_named_like_a_stdlib_native_is_compiled() {
    let src = "\
func drop(x: i64) {}

func main() {
    drop(3)
    println(\"done\")
}
";
    let file = std::env::temp_dir().join(format!("rask_native_name_{}_{}.rk", std::process::id(), next_tmp_id()));
    std::fs::write(&file, src).unwrap();
    for args in [vec!["run"], vec!["run", "--interp"]] {
        let out = Command::new(rask_binary())
            .args(&args)
            .arg(&file)
            .env("RASK_RUNTIME_DIR", runtime_dir())
            .output()
            .expect("failed to run rask");
        let combined = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && combined.contains("done"), "{args:?}:\n{combined}");
    }
}

/// A crash on a bad read says where it landed (#2339). Under valgrind a fault
/// on a mapped-but-protected page is otherwise silent, so this line is the
/// only record. A wild pointer has no reported address, and must not read as
/// a null dereference ("at 0x0").
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn a_bad_read_names_its_address() {
    let rask = rask_binary();
    let bin_path = std::env::temp_dir()
        .join(format!("rask_fatal_fault_{}_{}", std::process::id(), next_tmp_id()));
    let compile_out = Command::new(&rask)
        .arg("compile")
        .arg(fixture("fatal_fault.rk"))
        .arg("-o")
        .arg(&bin_path)
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask compile");
    assert!(
        compile_out.status.success(),
        "rask compile failed:\n{}",
        String::from_utf8_lossy(&compile_out.stderr)
    );
    let run = |which: &str| {
        use std::os::unix::process::ExitStatusExt;
        let out = Command::new(&bin_path).arg(which).output().expect("run");
        (String::from_utf8_lossy(&out.stderr).to_string(), out.status.signal())
    };
    let (unmapped, sig) = run("unmapped");
    let protected = run("protected").0;
    let wild = run("wild").0;
    let _ = std::fs::remove_file(&bin_path);

    assert_eq!(sig, Some(11), "still dies of SIGSEGV: {unmapped}");
    assert!(unmapped.contains("fatal: SIGSEGV at 0x10 (unmapped)"), "{unmapped}");
    assert!(protected.contains("(mapped, access not permitted)"), "{protected}");
    assert!(!protected.contains("at 0x0 "), "{protected}");
    assert!(wild.contains("fatal: SIGSEGV (address not reported"), "{wild}");
}

// E0835 always said `take p: …`. Inside a loop that only moves the error to
// the second pass, and for a Cloneable type a copy is the simpler fix (#2517).
// In a loop it now offers only `.clone()`; outside one, `.clone()` with `take`
// as the alternative; for a type that can't be cloned, `take` as before.
#[test]
fn borrowed_param_given_away_suggests_clone() {
    let looped = check_output(
        "struct Pet { name: string }\n\
         func keep(p: Pet, ps: Vec<Pet>) -> Vec<Pet> {\n    mut out: Vec<Pet> = Vec.new()\n    for q in ps {\n        out.push(p)\n    }\n    return out\n}\n\
         func main() {}\n",
    );
    assert!(looped.contains("E0835") && looped.contains("`p.clone()`"), "{looped}");
    assert!(looped.contains("taking `p` wouldn't help here"), "{looped}");
    assert!(!looped.contains("this function should own it"), "{looped}");

    let once = check_output(
        "struct Pet { name: string }\n\
         func once(p: Pet) -> Vec<Pet> {\n    mut out: Vec<Pet> = Vec.new()\n    out.push(p)\n    return out\n}\n\
         func main() {}\n",
    );
    assert!(once.contains("E0835") && once.contains("`p.clone()`"), "{once}");
    assert!(once.contains("this function should own it"), "{once}");

    let resource = check_output(
        "@resource\nstruct Conn { id: i32 }\n\
         extend Conn {\n    public func close(take self) {}\n}\n\
         func handle(c: Conn) {\n    c.close()\n}\n\
         func main() {}\n",
    );
    assert!(resource.contains("E0835") && resource.contains("take it"), "{resource}");
    assert!(!resource.contains(".clone()"), "{resource}");

    // `Box<T>` is Cloneable only when its `T` is: with a bare `T` the
    // caller's `Box<Conn>` would be closed twice through the copy.
    let open = check_output(
        "struct Holder<T> { v: T }\n\
         func keep<T>(b: Holder<T>) -> Vec<Holder<T>> {\n    mut out: Vec<Holder<T>> = Vec.new()\n    out.push(b)\n    return out\n}\n\
         func main() {}\n",
    );
    assert!(open.contains("E0835") && !open.contains(".clone()"), "{open}");

    // A closure can't take what it captured either, so only the copy is offered.
    let captured = check_output(
        "struct Pet { name: string }\n\
         func twice(f: func()) {\n    f()\n    f()\n}\n\
         func keep(p: Pet) {\n    mut out: Vec<Pet> = Vec.new()\n    twice(|| {\n        out.push(p)\n    })\n}\n\
         func main() {}\n",
    );
    assert!(captured.contains("`p.clone()`") && captured.contains("wouldn't help here"), "{captured}");

    // A field's own type decides, not the parameter's: `Owner` is Cloneable
    // by hand, `Bag` isn't.
    let field = check_output(
        "interface Speak {\n    func say(self) -> string\n}\n\
         struct Bag { s: any Speak }\n\
         extend Bag {\n    public func finish(take self) -> string { return self.s.say() }\n}\n\
         struct Owner { bag: Bag, n: i64 }\n\
         Owner implements Cloneable {\n    func clone(self) -> Owner { panic(\"no\") }\n}\n\
         func handle(o: Owner) -> string {\n    return o.bag.finish()\n}\n\
         func main() {}\n",
    );
    assert!(field.contains("E0835") && !field.contains(".clone()"), "{field}");
}

/// Cloning `any Sub` when `Sub` inherits `clone` names the parent it comes
/// from and says to declare one in `Sub`, spelled as `Sub`'s declaration
/// reads. An inherited `clone -> Self` is E0332, like a declared one (#2596).
#[test]
fn an_inherited_clone_says_where_it_comes_from() {
    let (failed, out) = compile_error_output("sub_interface_inherited_clone.rk");
    assert!(failed, "{out}");
    assert_eq!(out.matches("error[E0965]").count(), 2, "{out}");
    assert!(out.contains("declare `func clone(self) -> any Sub` in `Sub`"), "{out}");
    assert!(out.contains("declare `func clone(self) -> any GSub<U>` in `GSub`"), "{out}");
    assert!(out.contains("error[E0332]: `clone` can't be called through `any Tagged`"), "{out}");
    assert!(out.contains("declare it in `Tagged` as `func clone(self) -> any Tagged`"), "{out}");
}

/// A generic or comptime-sized enum's variant is named as the program writes
/// it, not by its compiled instance (`Gg$arr8$i64.Two`) (#2557).
#[test]
fn a_generic_variant_is_named_as_written() {
    let (failed, out) = compile_error_output("generic_variant_payload_shared.rk");
    assert!(failed, "{out}");
    assert!(out.contains("`Gg.Two` would share its payload"), "{out}");
    assert!(out.contains("`Shape.Two` would share its payload"), "{out}");
    assert!(out.contains("`ParseError.Two` would share its payload"), "{out}");
    assert!(out.contains("the new `Duration<Vec<i64>>` would share"), "{out}");
    assert!(!out.contains('$') && !out.contains('#'), "{out}");
}

/// A match binding's E0958 names the place it was bound out of (#2164).
#[test]
fn a_payload_view_names_its_place() {
    let (failed, out) = compile_error_output("payload_view_outlives_replace.rk");
    assert!(failed, "{out}");
    assert!(out.contains("`m.state` written over while `job`"), "{out}");
    assert!(!out.contains("let job = job"), "{out}");
}

/// A closure that writes one field holds that field, and E0878 names it (#583).
#[test]
fn a_field_capture_names_its_field() {
    let (failed, out) = compile_error_output("mutable_capture_is_exclusive.rk");
    assert!(failed, "{out}");
    assert!(out.contains("`w.physics` is already captured for writing by `a`"), "{out}");
    assert_eq!(out.matches("error[E0878]").count(), 7, "{out}");
}

#[test]
fn cloned_channel_ends_free_once() {
    for mode in ["--native", "--interp"] {
        let (out, err, code) = run_capture(mode, "cloned_channel_ends.rk");
        assert_eq!((out.as_str(), code), ("a1 b1\n", 0), "{mode}: {err}");
    }
}

#[test]
fn a_field_capture_leaves_sibling_fields_free() {
    let (out, err, code) = run_capture("--native", "field_capture_beside_writes.rk");
    assert_eq!((out.as_str(), code), ("2\n2 3\n", 0), "{err}");
}

/// A `try` before a borrowing task's join suggests keeping the result, not
/// `ensure`, which would make the task carry what it borrows (#2295).
#[test]
fn a_try_before_a_borrowing_join_suggests_joining_first() {
    let (failed, out) = compile_error_output("try_before_borrowing_join.rk");
    assert!(failed, "{out}");
    assert!(out.contains("error[E0881]"), "{out}");
    assert!(out.contains("keep this call's result and `try` it after the join"), "{out}");
    assert!(!out.contains("ensure t.join()"), "{out}");
}

/// type.simd/DT1: float arithmetic and integer bit operations on whole
/// vectors stay one `LaneOp` for codegen to emit as vector instructions;
/// a checked integer `+` stays one scalar op per lane. Every SIMD result
/// test passes either way, since both give the same bits, so only the MIR
/// shows that the vector path is taken (#2198).
#[test]
fn whole_vector_ops_reach_codegen_whole() {
    let out = Command::new(rask_binary())
        .arg("mir")
        .arg(fixture("simd_whole_vector_mir.rk"))
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask mir");
    let mir = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{mir}{}", String::from_utf8_lossy(&out.stderr));
    assert!(mir.contains("lanes<F32 x 8>(Binary(Mul)"), "{mir}");
    assert!(mir.contains("lanes<I32 x 4>(Binary(BitAnd)"), "{mir}");
    assert!(!mir.contains("Binary(Add)"), "a checked `+` became a LaneOp:\n{mir}");
}

/// mem.racks/RK16: a `for n in rack` whose body can't delete walks the
/// rack's links without registering the snapshot with the rack. Registering
/// writes to the rack, so two tasks reading one rack corrupted it, and a
/// read-only loop cost seven times as much (#2871). The race doesn't show up
/// reliably in a test; the MIR does.
#[test]
fn a_read_only_rack_loop_registers_nothing() {
    let out = Command::new(rask_binary())
        .arg("mir")
        .arg(fixture("read_only_rack_loop_mir.rk"))
        .env("RASK_RUNTIME_DIR", runtime_dir())
        .output()
        .expect("failed to run rask mir");
    let mir = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{mir}{}", String::from_utf8_lossy(&out.stderr));
    let body = |name: &str| {
        let start = mir.find(&format!(" {name}(")).unwrap_or_else(|| panic!("no `{name}` in:\n{mir}"));
        let rest = &mir[start..];
        rest[..rest[1..].find("\nfunc ").map_or(rest.len(), |i| i + 1)].to_string()
    };
    assert!(!body("walk").contains("rask_link_register_vec"), "{}", body("walk"));
    // `prune`'s loop may be inlined into `main`; it registers wherever it is.
    assert!(mir.contains("rask_link_register_vec"), "the deleting loop registered nothing:\n{mir}");
}

/// A `with` alias joined with an element of its Vec. Giving the alias away is
/// the error; the join of a held part with a fresh box (E1030) is not, and
/// main reported both, the second naming a "new Heap" that isn't there
/// (#2930). A compile_errors marker can only ask for E0919, not that E1030
/// stays away.
#[test]
fn with_alias_join_reports_only_the_give_away() {
    let (checked, output) = check_fixture("with_alias_join.rk");
    assert!(!checked, "giving away a `with` alias is refused:\n{output}");
    assert!(output.contains("E0919"), "the give-away of `a` is the error:\n{output}");
    assert!(!output.contains("E1030"), "neither arm is a new box:\n{output}");
}

/// A script's const read from a function is a module const; one read only
/// by the script's statements runs in source order (#2820).
#[test]
fn a_script_const_is_visible_to_functions() {
    for mode in ["--interp", "--native"] {
        let (out, err, code) = run_capture(mode, "script_const_read_by_function.rk");
        assert_eq!((out.as_str(), code), ("3 6 5\n", 0), "{mode}: {err}");
    }
}

#[test]
fn a_name_like_a_script_const_reads_nothing() {
    for mode in ["--interp", "--native"] {
        let (out, err, code) = run_capture(mode, "script_const_names_that_read_nothing.rk");
        assert_eq!(
            (out.as_str(), code),
            ("first\ninit\n1 6 5 9 3 2 0 5\nlimit 3\n", 0),
            "{mode}: {err}"
        );
    }
}

/// A delete that can't say which node it took (`r.delete(v[0])`) took one
/// from `r`: links into other racks still name live nodes (#2894).
#[test]
fn an_unvouched_delete_spares_other_racks() {
    let expected = "7 8 0\n";
    assert_eq!(run_native("unvouched_delete_spares_other_racks.rk"), (expected.to_string(), 0), "native");
    assert_eq!(run_interp("unvouched_delete_spares_other_racks.rk"), (expected.to_string(), 0), "interp");
}

// A failed `check` on a thread or task the test started fails the test. The
// failure count was per thread, so the worker counted it and the runner, which
// reads its own count, passed the test (#2898). The last test shows the count
// starts again at zero.
#[test]
fn a_check_failing_on_another_thread_fails_the_test() {
    const SRC: &str = r#"import thread.Thread

test "check fails on a thread" {
    let h = Thread.spawn {
        check 1 == 2
        return 1
    }
    let r = try h.join()
    check r == 1
}

test "check fails in a task" {
    using Multitasking {
        let h = spawn {
            check 3 == 4
            return 1
        }
        let r = try h.join()
        check r == 1
    }
}

test "runs clean after them" {
    check 1 == 1
}
"#;
    for interp in [false, true] {
        let out = run_rask_test_source(SRC, interp);
        assert!(out.contains("3 tests, 1 passed, 2 failed"), "interp={interp}:\n{out}");
        assert!(out.contains("left: 1, right: 2"), "interp={interp}:\n{out}");
        assert!(out.contains("left: 3, right: 4"), "interp={interp}:\n{out}");
    }
}

// A detached thread that fails a check after its test ended doesn't fail
// the test running then. The check failure count is shared by every thread,
// so without telling the tests apart the bystander took the blame.
#[test]
fn a_detached_thread_does_not_fail_a_later_test() {
    const SRC: &str = r#"import thread.Thread
import time
import time.Duration

test "leaves a thread behind" {
    let h = Thread.spawn {
        let _ = time.sleep(Duration.millis(100))
        check 1 == 2
        return 1
    }
    h.detach()
}

test "bystander" {
    let _ = time.sleep(Duration.millis(400))
    check true
}
"#;
    for interp in [false, true] {
        let out = run_rask_test_source(SRC, interp);
        assert!(out.contains("2 tests, 2 passed, 0 failed"), "interp={interp}:\n{out}");
    }
}

// `{:debug}` of a type that holds itself goes as deep as the value. The
// rendering was expanded inline and cut at four levels, so these two trees,
// which differ at the bottom, printed the same text (#2897). Covers a type
// that holds itself through a Vec, two that hold each other, one through a
// Heap, and a generic one; a rack cycle through links still stops, and a
// recursive value inside a rack node renders whole. A Vec of boxes renders
// what they hold.
#[test]
fn debug_renders_a_recursive_value_whole() {
    const SRC: &str = r#"import memory.Heap
import memory.Rack
import memory.Link

enum Expr { Int(i64), Call(string, Vec<Expr>) }

struct Dept { name: string, teams: Vec<Team> }
struct Team { n: i64, depts: Vec<Dept> }

enum List { Cons(i64, Heap<List>), Nil }

struct Tree<T> {
    v: T
    kids: Vec<Tree<T>>
}

struct Node {
    v: i64
    next: Link<Node>?
}

struct Step {
    e: Expr
    next: Link<Step>?
}

func deep(n: i64) -> Expr {
    if n == 0 {
        return Expr.Int(99)
    }
    return Expr.Call("f{n}", Vec.from([deep(n - 1)]))
}

func main() {
    println("{deep(5):debug}")
    let d = Dept(name: "a", teams: Vec.from([Team(n: 1, depts: Vec.from([Dept(name: "b", teams: Vec.from([Team(n: 2, depts: Vec.new())]))]))]))
    println("{d:debug}")
    let l = List.Cons(1, Heap(List.Cons(2, Heap(List.Cons(3, Heap(List.Cons(4, Heap(List.Nil))))))))
    println("{l:debug}")
    let t = Tree(v: "x", kids: Vec.from([Tree(v: "y", kids: Vec.from([Tree(v: "z", kids: Vec.from([Tree(v: "w", kids: Vec.new())]))]))]))
    println("{t:debug}")
    mut r: Rack<Node> = Rack.new()
    let a = r.insert(Node(v: 1, next: none))
    let b = r.insert(Node(v: 2, next: a))
    a.next = b
    println("{a:debug}")
    mut s: Rack<Step> = Rack.new()
    let p = s.insert(Step(e: deep(2), next: none))
    let q = s.insert(Step(e: deep(1), next: p))
    println("{q:debug}")
    mut hv: Vec<Heap<i64>> = Vec.new()
    ensure hv.consume(|take h| drop(h))
    hv.push(Heap(5))
    hv.push(Heap(6))
    println("{hv:debug}")
    mut ht: Vec<Heap<Team>> = Vec.new()
    ensure ht.consume(|take h| drop(h))
    ht.push(Heap(Team(n: 3, depts: Vec.new())))
    println("{ht:debug}")
    mut ol: Vec<Link<Node>?> = Vec.new()
    ol.push(r.insert(Node(v: 7, next: none)))
    ol.push(none)
    println("{ol:debug}")
}
"#;
    let want = r#"Expr.Call("f5", [Expr.Call("f4", [Expr.Call("f3", [Expr.Call("f2", [Expr.Call("f1", [Expr.Int(99)])])])])])
Dept(name: "a", teams: [Team(n: 1, depts: [Dept(name: "b", teams: [Team(n: 2, depts: [])])])])
List.Cons(1, List.Cons(2, List.Cons(3, List.Cons(4, List.Nil))))
Tree(v: "x", kids: [Tree(v: "y", kids: [Tree(v: "z", kids: [Tree(v: "w", kids: [])])])])
Node(v: 1, next: Node(v: 2, next: Node(v: 1, next: …)))
Step(e: Expr.Call("f1", [Expr.Int(99)]), next: Step(e: Expr.Call("f2", [Expr.Call("f1", [Expr.Int(99)])]), next: none))
[5, 6]
[Team(n: 3, depts: [])]
[Node(v: 7, next: none), none]
"#;
    for interp in [false, true] {
        let out = run_rask_run_source(SRC, interp);
        assert!(out.contains(want), "interp={interp}:\n{out}");
    }
}

/// The same program lowers to the same MIR every time (#3084). The free
/// planner settled loop-carried copies by walking a hash map, deciding each
/// name from the ones decided before it, so which field moves where — and
/// with it the unwind slot numbering — changed between runs of
/// `examples/package_manager.rk`. Three variants showed up in ten runs, so
/// six identical ones say little by chance.
#[test]
fn mir_is_the_same_on_every_run() {
    let example = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .join("examples")
        .join("package_manager.rk");
    let mir = || {
        let out = Command::new(rask_binary())
            .arg("mir")
            .arg(&example)
            .output()
            .expect("failed to run rask");
        assert!(out.status.success(), "rask mir failed: {}", String::from_utf8_lossy(&out.stderr));
        out.stdout
    };
    let first = mir();
    for run in 1..6 {
        assert!(mir() == first, "run {run} lowered package_manager.rk differently from run 0");
    }
}
