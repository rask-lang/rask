// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! `expect_text` (testing T21–T25): a written text is compared, an unwritten
//! or different one fails with a diff, and `rask test --update` writes the
//! actual text back into the call.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

const SPDX: &str = "// SPDX-License-Identifier: (MIT OR Apache-2.0)\n";

fn scratch() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rask_expect_text_{}_{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(dir: &Path, name: &str, body: &str) {
    std::fs::write(dir.join(name), format!("{SPDX}{body}")).unwrap();
}

fn read(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name)).unwrap().strip_prefix(SPDX).unwrap().to_string()
}

struct Run {
    code: i32,
    out: String,
}

fn rask(dir: &Path, args: &[&str]) -> Run {
    let out = Command::new(env!("CARGO_BIN_EXE_rask"))
        .args(args)
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .env_remove("RASK_TEST_UPDATE")
        .output()
        .unwrap();
    Run {
        code: out.status.code().unwrap_or(-1),
        out: format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)),
    }
}

const THREE: &str = r#"test "written" {
    expect_text("same", "same")
}

test "different" {
    expect_text("got\nshared", "want\nshared")
}

test "unwritten" {
    expect_text("fresh")
}
"#;

#[test]
fn a_written_text_passes_and_a_different_or_unwritten_one_fails_with_a_diff() {
    let dir = scratch();
    write(&dir, "t.rk", THREE);
    for backend in [&[][..], &["--interp"][..]] {
        let mut args = vec!["test", "t.rk"];
        args.extend_from_slice(backend);
        let run = rask(&dir, &args);
        assert_eq!(run.code, 1, "{backend:?}\n{}", run.out);
        assert!(run.out.contains("✓ written"), "{backend:?}\n{}", run.out);
        assert!(run.out.contains("✗ different"), "{backend:?}\n{}", run.out);
        assert!(run.out.contains("✗ unwritten"), "{backend:?}\n{}", run.out);
        assert!(run.out.contains("at t.rk:7"), "{backend:?}\n{}", run.out);
        assert!(run.out.contains("- want\n") && run.out.contains("+ got\n"), "{backend:?}\n{}", run.out);
        assert!(run.out.contains("  shared"), "the common line is shown as kept\n{}", run.out);
        assert!(run.out.contains("at t.rk:11") && run.out.contains("+ fresh"), "{backend:?}\n{}", run.out);
        assert!(run.out.contains("3 tests, 1 passed, 2 failed"), "{backend:?}\n{}", run.out);
    }
}

#[test]
fn update_writes_the_actual_text_and_the_next_run_passes() {
    let dir = scratch();
    write(&dir, "t.rk", THREE);
    let run = rask(&dir, &["test", "t.rk", "--update"]);
    assert_eq!(run.code, 0, "{}", run.out);
    assert!(run.out.contains("updated t.rk:7") && run.out.contains("updated t.rk:11"), "{}", run.out);
    assert_eq!(
        read(&dir, "t.rk"),
        THREE
            .replace(r#""want\nshared")"#, "r#\"got\nshared\"#)")
            .replace(r#"expect_text("fresh")"#, r#"expect_text("fresh", "fresh")"#),
    );
    let again = rask(&dir, &["test", "t.rk"]);
    assert_eq!(again.code, 0, "{}", again.out);
    assert!(again.out.contains("3 tests, 3 passed"), "{}", again.out);
}

#[test]
fn update_quotes_so_the_literal_reads_back_as_the_text() {
    let dir = scratch();
    let src = r###"test "quoting" {
    expect_text("\nlead and trail\n",)
    expect_text("quote \"# inside")
    expect_text("brace \{x\}")
    expect_text("cr\rhere")
    expect_text("")
}
"###;
    write(&dir, "t.rk", src);
    let run = rask(&dir, &["test", "t.rk", "--update"]);
    assert_eq!(run.code, 0, "{}", run.out);
    let want = r###"test "quoting" {
    expect_text("\nlead and trail\n", r#"
lead and trail
"#,)
    expect_text("quote \"# inside", r##"quote "# inside"##)
    expect_text("brace \{x\}", r#"brace {x}"#)
    expect_text("cr\rhere", "cr\rhere")
    expect_text("", "")
}
"###;
    assert_eq!(read(&dir, "t.rk"), want);
    let again = rask(&dir, &["test", "t.rk"]);
    assert_eq!(again.code, 0, "{}", again.out);
}

#[test]
fn an_unwritten_call_the_run_never_reached_fails_and_update_leaves_it() {
    let dir = scratch();
    let src = r#"test "early return" {
    if true {
        return
    }
    expect_text("never")
}

test "expected failure" {
    expect_fail()
    expect_text("got", "want")
}
"#;
    write(&dir, "t.rk", src);
    let run = rask(&dir, &["test", "t.rk"]);
    assert_eq!(run.code, 1, "{}", run.out);
    assert!(run.out.contains("✗ early return"), "{}", run.out);
    assert!(run.out.contains("expected text not written at t.rk:6"), "{}", run.out);
    assert!(run.out.contains("✓ expected failure"), "a mismatch is the failure expect_fail() wants\n{}", run.out);

    let update = rask(&dir, &["test", "t.rk", "--update"]);
    assert_eq!(update.code, 1, "an unreached unwritten call still fails\n{}", update.out);
    assert!(update.out.contains("left alone t.rk:6"), "{}", update.out);
    assert!(update.out.contains("left alone t.rk:11"), "{}", update.out);
    assert_eq!(read(&dir, "t.rk"), src);
}

#[test]
fn update_writes_into_each_file_of_a_package() {
    let dir = scratch();
    std::fs::write(dir.join("rask.toml"), "schema = \"rask-package@1\"\n\n[package]\nname = \"pkg\"\nversion = \"0.1.0\"\n").unwrap();
    write(&dir, "main.rk", "func main() {\n}\n\ntest \"in main\" {\n    expect_text(\"one\")\n}\n");
    write(&dir, "other.rk", "func helper() -> string {\n    return \"two\"\n}\n\ntest \"in other\" {\n    expect_text(helper(), \"old\")\n}\n");
    let run = rask(&dir, &["test", "--update"]);
    assert_eq!(run.code, 0, "{}", run.out);
    assert!(read(&dir, "main.rk").contains("expect_text(\"one\", \"one\")"), "{}", read(&dir, "main.rk"));
    assert!(read(&dir, "other.rk").contains("expect_text(helper(), \"two\")"), "{}", read(&dir, "other.rk"));
    let again = rask(&dir, &["test"]);
    assert_eq!(again.code, 0, "{}", again.out);
}

#[test]
fn update_refuses_to_run_under_sim() {
    let dir = scratch();
    write(&dir, "t.rk", THREE);
    let run = rask(&dir, &["test", "t.rk", "--sim", "--update"]);
    assert_ne!(run.code, 0, "{}", run.out);
    assert!(run.out.contains("--update"), "{}", run.out);
    assert_eq!(read(&dir, "t.rk"), THREE);
}

#[test]
fn a_call_outside_a_test_body_is_a_compile_error() {
    let dir = scratch();
    let src = r#"func helper() {
    expect_text("x", "x")
}

test "loop" {
    for i in 0..2 {
        expect_text("x", "x")
    }
}

test "closure" {
    let f = || expect_text("x", "x")
    f()
}

test "not literal" {
    let s = "x"
    expect_text("x", s)
}
"#;
    write(&dir, "t.rk", src);
    let run = rask(&dir, &["test", "t.rk"]);
    assert_eq!(run.code, 1, "{}", run.out);
    for line in [3, 8, 13, 19] {
        assert!(run.out.contains(&format!("t.rk:{line}:")), "no error at line {line}\n{}", run.out);
    }
    assert_eq!(run.out.matches("error[E1026]").count(), 4, "{}", run.out);
}

#[test]
fn update_keeps_an_expected_failure_passing_and_its_file_alone() {
    let dir = scratch();
    let src = "test \"wants failure\" {\n    expect_fail()\n    expect_text(\"actual\", \"different\")\n}\n";
    write(&dir, "t.rk", src);
    let run = rask(&dir, &["test", "t.rk", "--update"]);
    assert_eq!(run.code, 0, "{}", run.out);
    assert!(run.out.contains("✓ wants failure"), "{}", run.out);
    assert!(run.out.contains("left alone t.rk:4"), "{}", run.out);
    assert_eq!(read(&dir, "t.rk"), src);
}

#[test]
fn an_unwritten_literal_goes_after_the_first_argument_not_into_a_comment() {
    let dir = scratch();
    write(&dir, "t.rk", "test \"comment\" {\n    expect_text(\"abc\", // the header\n    )\n    expect_text(id(\"q\") // c\n    )\n}\n\nfunc id(s: string) -> string {\n    return s\n}\n");
    let run = rask(&dir, &["test", "t.rk", "--update"]);
    assert_eq!(run.code, 0, "{}", run.out);
    let text = read(&dir, "t.rk");
    assert!(text.contains("expect_text(\"abc\", \"abc\", // the header\n"), "{text}");
    assert!(text.contains("expect_text(id(\"q\"), \"q\" // c\n"), "{text}");
    assert_eq!(rask(&dir, &["test", "t.rk"]).code, 0);
}

#[test]
fn a_skipped_test_with_an_unwritten_call_fails_and_says_why() {
    let dir = scratch();
    write(&dir, "t.rk", "test \"skipped\" {\n    skip(\"not today\")\n    expect_text(\"x\")\n}\n");
    let run = rask(&dir, &["test", "t.rk"]);
    assert_eq!(run.code, 1, "{}", run.out);
    assert!(run.out.contains("✗ skipped"), "{}", run.out);
    assert!(run.out.contains("expected text not written at t.rk:4"), "{}", run.out);
    assert!(run.out.contains("1 failed"), "{}", run.out);
}

#[test]
fn sim_fails_an_unwritten_call_no_seed_reached() {
    let dir = scratch();
    write(&dir, "t.rk", "test \"unreached\" {\n    if false {\n        expect_text(\"never\")\n    }\n}\n");
    let run = rask(&dir, &["test", "t.rk", "--sim"]);
    assert_eq!(run.code, 1, "{}", run.out);
    assert!(run.out.contains("expected text not written at t.rk:4"), "{}", run.out);
}

#[test]
fn text_that_isnt_utf8_fails_and_update_leaves_it() {
    let dir = scratch();
    std::fs::write(dir.join("bad.bin"), b"ab\xff\xfecd").unwrap();
    let src = "import fs\n\ntest \"bytes\" {\n    let raw = try fs.read_bytes(\"bad.bin\")\n    let s = unsafe string.from_raw(raw.as_ptr(), raw.len())\n    expect_text(s)\n}\n";
    write(&dir, "t.rk", src);
    let run = rask(&dir, &["test", "t.rk", "--update"]);
    assert_eq!(run.code, 1, "{}", run.out);
    assert!(run.out.contains("isn't valid UTF-8"), "{}", run.out);
    assert!(run.out.contains("left alone t.rk:7"), "{}", run.out);
    assert_eq!(read(&dir, "t.rk"), src);
}
