// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! The checked-in public API file (tool.describe AF1–AF7): `rask api
//! --write` writes it, `rask check` fails when it's stale, and `rask publish`
//! refuses a package without a current one.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

const SPDX: &str = "// SPDX-License-Identifier: (MIT OR Apache-2.0)\n";

/// A package `parse` with a subpackage `lexer`.
fn package() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rask_api_file_{}_{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("lexer")).unwrap();
    std::fs::write(dir.join("rask.toml"), "schema = \"rask-package@1\"\n\n[package]\nname = \"parse\"\nversion = \"0.1.0\"\n").unwrap();
    write(
        &dir,
        "main.rk",
        "import lexer\n\npublic struct Span {\n    public start: usize\n    public end: usize\n}\n\npublic func parse(src: string) -> i64 {\n    return 1\n}\n\nfunc main() {\n    println(\"{lexer.count()}\")\n}\n",
    );
    write(&dir, "lexer/lex.rk", "public func count() -> i64 {\n    return 1\n}\n");
    dir
}

fn write(dir: &Path, name: &str, body: &str) {
    std::fs::write(dir.join(name), format!("{SPDX}{body}")).unwrap();
}

fn edit(dir: &Path, name: &str, from: &str, to: &str) {
    let path = dir.join(name);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains(from), "{name} has no `{from}`");
    std::fs::write(&path, text.replace(from, to)).unwrap();
}

fn api(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("rask.api")).unwrap()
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
        .output()
        .unwrap();
    Run {
        code: out.status.code().unwrap_or(-1),
        out: format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)),
    }
}

fn write_api(dir: &Path) {
    let r = rask(dir, &["api", "--write", "."]);
    assert_eq!(r.code, 0, "{}", r.out);
}

#[test]
fn a_written_file_checks_and_lists_subpackages_with_their_path() {
    let dir = package();
    write_api(&dir);
    let text = api(&dir);
    assert!(text.contains("parse: struct Span\n"), "{text}");
    assert!(text.contains("parse: Span.start: usize\n"), "{text}");
    assert!(text.contains("parse: func parse(src: string) -> i64\n"), "{text}");
    assert!(text.contains("parse.lexer: func count() -> i64\n"), "{text}");
    assert!(!text.contains("main"), "a private function is listed:\n{text}");
    let r = rask(&dir, &["check", "."]);
    assert_eq!(r.code, 0, "{}", r.out);
    // Writing again changes nothing.
    let r = rask(&dir, &["api", "--write", "."]);
    assert!(r.out.contains("unchanged"), "{}", r.out);
}

#[test]
fn a_changed_signature_fails_check_with_the_old_and_new_line() {
    let dir = package();
    write_api(&dir);
    edit(&dir, "lexer/lex.rk", "count() -> i64", "count(n: i64) -> i64");
    edit(&dir, "main.rk", "lexer.count()", "lexer.count(1)");
    let r = rask(&dir, &["check", "."]);
    assert_eq!(r.code, 1, "{}", r.out);
    assert!(r.out.contains("the public API changed"), "{}", r.out);
    assert!(r.out.contains("- parse.lexer: func count() -> i64"), "{}", r.out);
    assert!(r.out.contains("+ parse.lexer: func count(n: i64) -> i64"), "{}", r.out);
    assert!(r.out.contains("rask api --write"), "{}", r.out);
    write_api(&dir);
    assert_eq!(rask(&dir, &["check", "."]).code, 0);
}

#[test]
fn moving_a_function_to_another_file_is_no_change() {
    let dir = package();
    write_api(&dir);
    edit(&dir, "main.rk", "public func parse(src: string) -> i64 {\n    return 1\n}\n", "");
    write(&dir, "parse.rk", "public func parse(src: string) -> i64 {\n    return 1\n}\n");
    let r = rask(&dir, &["check", "."]);
    assert_eq!(r.code, 0, "{}", r.out);
}

#[test]
fn a_private_field_shows_as_hidden_fields_and_can_change_a_fact() {
    let dir = package();
    write(&dir, "key.rk", "public struct Key {\n    public id: i64\n}\n");
    write_api(&dir);
    let text = api(&dir);
    assert!(text.contains("parse: struct Key\n"), "{text}");
    assert!(text.contains("parse: Key derives Hashable\n"), "{text}");
    // A private float: callers see only `Key { .. }`, but it can no longer be hashed.
    write(&dir, "key.rk", "public struct Key {\n    public id: i64\n    weight: f64\n}\n");
    let r = rask(&dir, &["check", "."]);
    assert_eq!(r.code, 1, "{}", r.out);
    assert!(r.out.contains("- parse: Key derives Hashable"), "{}", r.out);
    assert!(r.out.contains("+ parse: struct Key { .. }"), "{}", r.out);
    assert!(!r.out.contains("weight"), "a private field is named:\n{}", r.out);
}

#[test]
fn a_package_without_the_file_is_not_compared() {
    let dir = package();
    let r = rask(&dir, &["check", "."]);
    assert_eq!(r.code, 0, "{}", r.out);
    assert!(!dir.join("rask.api").exists());
}

#[test]
fn a_single_file_and_all_are_refused() {
    let dir = package();
    let r = rask(&dir, &["api", "--write", "main.rk"]);
    assert_eq!(r.code, 1, "{}", r.out);
    assert!(r.out.contains("takes a package directory"), "{}", r.out);
    let r = rask(&dir, &["api", "--write", "--all", "."]);
    assert_eq!(r.code, 1, "{}", r.out);
    assert!(!dir.join("rask.api").exists());
}

#[test]
fn publish_needs_a_current_file() {
    let dir = package();
    let r = rask(&dir, &["publish", "--dry-run", "."]);
    assert_eq!(r.code, 1, "{}", r.out);
    assert!(r.out.contains("no rask.api"), "{}", r.out);
    write_api(&dir);
    edit(&dir, "main.rk", "parse(src: string)", "parse(text: string)");
    let r = rask(&dir, &["publish", "--dry-run", "."]);
    assert_eq!(r.code, 1, "{}", r.out);
    assert!(r.out.contains("+ parse: func parse(text: string) -> i64"), "{}", r.out);
}
