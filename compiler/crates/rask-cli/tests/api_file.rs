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

/// Assert `rask check` fails, naming `old` as removed and `new` as added.
fn stale(dir: &Path, old: &str, new: &str) {
    let r = rask(dir, &["check", "."]);
    assert_eq!(r.code, 1, "{}", r.out);
    assert!(r.out.contains(&format!("- parse: {old}")) && r.out.contains(&format!("+ parse: {new}")), "{}", r.out);
}

#[test]
fn unsafe_comptime_enum_values_field_annotations_and_constant_types_are_api() {
    let dir = package();
    write(
        &dir,
        "more.rk",
        "public unsafe func danger() -> i64 {\n    return 1\n}\n\npublic enum Flag: u8 {\n    A = 1\n    B = 2\n}\n\npublic struct Cfg {\n    @rename(\"port_number\")\n    public port: i64\n}\n\npublic const C = 1 + 1\n",
    );
    write_api(&dir);
    let text = api(&dir);
    for line in ["parse: unsafe func danger() -> i64", "parse: enum Flag: u8", "parse: Flag.B = 2", "parse: @rename(\"port_number\") Cfg.port: i64", "parse: const C: i64"] {
        assert!(text.contains(&format!("{line}\n")), "no `{line}` in\n{text}");
    }
    let edits = [
        ("public unsafe func", "public func", "unsafe func danger() -> i64", "func danger() -> i64"),
        ("B = 2", "B = 4", "Flag.B = 2", "Flag.B = 4"),
        ("Flag: u8", "Flag: u32", "enum Flag: u8", "enum Flag: u32"),
        ("\"port_number\"", "\"p\"", "@rename(\"port_number\") Cfg.port", "@rename(\"p\") Cfg.port"),
        ("1 + 1", "1.5 + 1.0", "const C: i64", "const C: f64"),
    ];
    for (from, to, old, new) in edits {
        edit(&dir, "more.rk", from, to);
        stale(&dir, old, new);
        edit(&dir, "more.rk", to, from);
    }
}

/// Reformatting, reordering annotations and moving a conformance to another
/// file change no API line.
#[test]
fn reformatting_and_moving_a_conformance_is_no_change() {
    let dir = package();
    write(
        &dir,
        "more.rk",
        "import std.cmp\n\n@copies\n@layout(C)\npublic struct Key {\n    public a: i32\n}\n\npublic Key implements cmp.Equal {\n    public func eq(self, other: Key) -> bool {\n        return self.a == other.a\n    }\n}\n\npublic func f(x: i64 = 1+2, y: (i64, i64) = (1,2)) -> i64 {\n    return x\n}\n",
    );
    write_api(&dir);
    let text = api(&dir);
    assert!(text.contains("parse: func f(x: i64 = 1 + 2, y: (i64, i64) = (1, 2)) -> i64\n"), "{text}");
    assert!(text.contains("parse: Key implements cmp.Equal\n") && !text.contains("Key derives Equal"), "{text}");

    edit(&dir, "more.rk", "@copies\n@layout(C)\n", "@layout(C)\n@copies\n");
    let r = rask(&dir, &["fmt", "-w", "more.rk"]);
    assert_eq!(r.code, 0, "{}", r.out);
    let src = std::fs::read_to_string(dir.join("more.rk")).unwrap();
    let block = &src[src.find("public Key implements").unwrap()..src.find("public func f").unwrap()];
    write(&dir, "eq.rk", &format!("import std.cmp\n\n{block}"));
    edit(&dir, "more.rk", block, "");
    let r = rask(&dir, &["check", "."]);
    assert_eq!(r.code, 0, "{}", r.out);
}

/// A folder with its own rask.toml is a dependency, not a subpackage.
#[test]
fn a_path_dependency_inside_the_folder_is_not_listed() {
    let dir = package();
    std::fs::create_dir_all(dir.join("util")).unwrap();
    std::fs::write(dir.join("util/rask.toml"), "schema = \"rask-package@1\"\n\n[package]\nname = \"util\"\nversion = \"0.1.0\"\n").unwrap();
    write(&dir, "util/u.rk", "public func helper() -> i64 {\n    return 2\n}\n");
    let toml = std::fs::read_to_string(dir.join("rask.toml")).unwrap();
    std::fs::write(dir.join("rask.toml"), format!("{toml}\n[dependencies]\nutil = {{ path = \"util\" }}\n")).unwrap();
    edit(&dir, "main.rk", "import lexer\n", "import lexer\nimport util\n");
    edit(&dir, "main.rk", "{lexer.count()}", "{lexer.count() + util.helper()}");
    write_api(&dir);
    let text = api(&dir);
    assert!(!text.contains("helper"), "{text}");
}
