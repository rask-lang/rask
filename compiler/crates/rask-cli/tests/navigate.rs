// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! `rask def`, `refs`, `outline` and `rename` on a small project, and the
//! same four through `rask mcp`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

fn rask() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_rask"));
    c.env("RASK_RUNTIME_DIR", Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime"));
    c.env("NO_COLOR", "1");
    c
}

/// A fresh copy of the walker project, so `--write` edits nothing in the repo.
fn project(tag: &str) -> PathBuf {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/navigate/walker");
    let dir = std::env::temp_dir().join(format!("rask_navigate_{}_{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for entry in std::fs::read_dir(src).unwrap().flatten() {
        std::fs::copy(entry.path(), dir.join(entry.file_name())).unwrap();
    }
    dir
}

/// A one-file project holding `main`, for cases the walker doesn't have.
fn scratch(tag: &str, main: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rask_navigate_{}_{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("rask.toml"), "schema = \"rask-package@1\"\n[package]\nname = \"nav\"\nversion = \"0.1.0\"\n").unwrap();
    std::fs::write(dir.join("main.rk"), format!("// SPDX-License-Identifier: (MIT OR Apache-2.0)\n{main}")).unwrap();
    dir
}

/// Exit code, stdout, stderr of `rask <args>` in `dir`.
fn run(dir: &Path, args: &[&str]) -> (i32, String, String) {
    let out = rask().args(args).current_dir(dir).output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn ok(dir: &Path, args: &[&str]) -> String {
    let (code, out, err) = run(dir, args);
    assert_eq!(code, 0, "rask {args:?}\n{out}{err}");
    out
}

fn columns(out: &str) -> Vec<&str> {
    out.lines().map(|l| l.split_whitespace().next().unwrap()).collect()
}

#[test]
fn def_prints_the_declaration_with_its_doc() {
    let dir = project("def");
    let out = ok(&dir, &["def", "Walker"]);
    assert!(out.starts_with("main.rk:4:15\n/// A walker on a line.\npublic struct Walker {"), "{out}");
    let json: Value = serde_json::from_str(&ok(&dir, &["def", "Walker.advance", "--json"])).unwrap();
    assert_eq!(json["version"], 1);
    let (code, out, _) = run(&dir, &["def", "println"]);
    assert_eq!(code, 0);
    assert!(out.contains("outside this project"), "{out}");
}

#[test]
fn refs_finds_field_uses_but_not_the_local_of_the_same_name() {
    let dir = project("refs");
    // The field: its declaration, the advance body, both shorthands and `w.step`.
    let out = ok(&dir, &["refs", "Walker.step"]);
    assert_eq!(columns(&out), ["main.rk:5:12", "main.rk:15:32", "main.rk:26:19", "main.rk:30:20", "main.rk:42:15"], "{out}");
    // The pattern's binding, by position: its use in the string, not the field.
    let out = ok(&dir, &["refs", "main.rk:31:23"]);
    assert_eq!(columns(&out), ["main.rk:30:20", "main.rk:31:23"], "{out}");
    // A test use is marked.
    let out = ok(&dir, &["refs", "make"]);
    assert!(out.lines().last().unwrap().ends_with("[test]"), "{out}");
}

#[test]
fn refs_on_an_implementing_method_lists_the_interface_group() {
    let dir = project("group");
    let out = ok(&dir, &["refs", "Walker.advance"]);
    let lines: Vec<&str> = out.lines().collect();
    assert!(lines[0].starts_with("main.rk:14:10"), "the declaration asked for comes first: {out}");
    assert!(lines[1].starts_with("main.rk:10:10") && lines[1].ends_with("[via Mover]"), "{out}");
    let out = ok(&dir, &["refs", "Mover"]);
    assert_eq!(columns(&out), ["main.rk:9:11", "main.rk:13:19"], "the implements header is a use: {out}");
}

#[test]
fn a_shorthand_position_is_ambiguous() {
    let dir = project("ambiguous");
    let (code, _, err) = run(&dir, &["refs", "main.rk:26:19"]);
    assert_eq!(code, 1);
    assert!(err.contains("Walker.step") && err.contains("main.rk:25:11"), "{err}");
}

#[test]
fn outline_lists_items_and_methods() {
    let dir = project("outline");
    let out = ok(&dir, &["outline", "main.rk"]);
    let first: Vec<&str> = out.lines().map(|l| l.trim()).collect();
    assert!(first.iter().any(|l| l.contains("interface Mover")), "{out}");
    assert!(first.iter().any(|l| l.contains("func reset(mutate self)")), "{out}");
    assert!(first.iter().any(|l| l.contains("test \"walks\"")), "{out}");
    // Nothing the compiler made up: derived impls, template copies.
    assert_eq!(out.lines().count(), 11, "{out}");
}

#[test]
fn rename_expands_shorthands_and_the_result_checks() {
    let dir = project("rename");
    let before = std::fs::read_to_string(dir.join("main.rk")).unwrap();
    let diff = ok(&dir, &["rename", "Walker.step", "stride"]);
    assert!(diff.contains("+    return Walker(stride: step, pos: 0)"), "{diff}");
    assert!(diff.contains("+    if w is Walker(stride as step, pos: _) {"), "{diff}");
    assert_eq!(std::fs::read_to_string(dir.join("main.rk")).unwrap(), before, "the diff alone writes nothing");

    ok(&dir, &["rename", "Walker.step", "stride", "--write"]);
    ok(&dir, &["rename", "Mover", "Stepper", "--write"]);
    ok(&dir, &["rename", "main.rk:25:11", "n", "--write"]);
    let after = std::fs::read_to_string(dir.join("main.rk")).unwrap();
    assert!(after.contains("func make(n: i32) -> Walker {\n    return Walker(stride: n, pos: 0)"), "{after}");
    assert!(after.contains("Walker implements Stepper {"), "{after}");
    assert!(after.contains("let w = make(n: 3)"), "{after}");
    ok(&dir, &["check", "main.rk"]);
}

#[test]
fn rename_refuses_a_collision_and_writes_nothing() {
    let dir = project("collide");
    let before = std::fs::read_to_string(dir.join("main.rk")).unwrap();
    let (code, _, err) = run(&dir, &["rename", "Walker.step", "pos", "--write"]);
    assert_eq!(code, 1);
    assert!(err.contains("nothing was changed"), "{err}");
    let (code, _, _) = run(&dir, &["rename", "Walker.step", "func"]);
    assert_eq!(code, 1);
    assert_eq!(std::fs::read_to_string(dir.join("main.rk")).unwrap(), before);
}

#[test]
fn keep_wire_keeps_the_old_key() {
    let dir = project("wire");
    let (_, diff, err) = run(&dir, &["rename", "Walker.step", "stride"]);
    assert!(format!("{diff}{err}").contains("encoded key"), "{diff}{err}");
    let diff = ok(&dir, &["rename", "Walker.step", "stride", "--keep-wire"]);
    assert!(diff.contains("+    @rename(\"step\")"), "{diff}");
}

#[test]
fn the_mcp_tools_answer_as_the_commands_do() {
    let dir = project("mcp");
    let calls = [
        ("def", json!({ "symbol": "Walker" }), vec!["def", "--json", "Walker"]),
        ("refs", json!({ "symbol": "Walker.step", "path": "." }), vec!["refs", "--json", "Walker.step", "--path", "."]),
        ("outline", json!({ "file": "main.rk" }), vec!["outline", "--json", "main.rk"]),
        ("rename", json!({ "symbol": "Walker.step", "new_name": "stride", "keep_wire": true }), vec!["rename", "Walker.step", "stride", "--keep-wire"]),
    ];
    let mut child = rask().arg("mcp").current_dir(&dir).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        for (i, (name, args, _)) in calls.iter().enumerate() {
            let msg = json!({ "jsonrpc": "2.0", "id": i, "method": "tools/call", "params": { "name": name, "arguments": args } });
            writeln!(stdin, "{msg}").unwrap();
        }
    }
    let out = child.wait_with_output().unwrap();
    let replies: Vec<Value> = String::from_utf8_lossy(&out.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(replies.len(), calls.len());
    for (reply, (name, _, cli)) in replies.iter().zip(&calls) {
        let (_, stdout, stderr) = run(&dir, cli);
        let mut expected = stdout;
        if !stderr.trim().is_empty() {
            if !expected.is_empty() && !expected.ends_with('\n') {
                expected.push('\n');
            }
            expected.push_str(&stderr);
        }
        assert_eq!(reply["result"]["content"][0]["text"].as_str().unwrap(), expected, "{name}");
    }
    // The rename tool returned a diff and wrote nothing.
    assert!(!std::fs::read_to_string(dir.join("main.rk")).unwrap().contains("stride"));
}

#[test]
fn an_extend_method_joins_the_interface_group_and_bound_calls_count() {
    let dir = scratch("extend", r#"
interface Greet {
    func hello(self) -> string {
        return "default"
    }
}

struct Bot {
    n: i32
}

extend Bot {
    func hello(self) -> string {
        return "custom {self.n}"
    }
}

Bot implements Greet {}

func greet<T: Greet>(x: T) -> string {
    return x.hello()
}

func main() {
    let a = Bot(n: 1)
    println(a.hello())
    println(greet(a))
}
"#);
    let out = ok(&dir, &["refs", "Bot.hello"]);
    assert_eq!(columns(&out), ["main.rk:14:10", "main.rk:4:10", "main.rk:22:14", "main.rk:27:15"], "{out}");
    ok(&dir, &["rename", "Bot.hello", "greet_me", "--write"]);
    let text = std::fs::read_to_string(dir.join("main.rk")).unwrap();
    assert_eq!(text.matches("greet_me").count(), 4, "{text}");
    ok(&dir, &["check"]);
}

#[test]
fn json_answers_are_one_object_when_the_project_warns() {
    let dir = scratch("warn", r#"
func main() {
    let unused = 1
    println("hi")
}
"#);
    let (code, out, err) = run(&dir, &["refs", "main", "--json"]);
    assert_eq!(code, 0, "{out}{err}");
    let json: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}\n{out}"));
    assert_eq!(json["version"], 1);
    assert!(err.contains("unused"), "the warning still shows, on stderr: {err}");
    let (code, out, _) = run(&dir, &["outline", "main.rk", "--json"]);
    assert_eq!(code, 0);
    serde_json::from_str::<Value>(&out).unwrap_or_else(|e| panic!("{e}\n{out}"));
}

#[test]
fn payload_fields_are_found_at_construction_pattern_and_let() {
    let dir = scratch("payload", r#"
enum Shape {
    Circle(radius: i32)
    Rect(w: i32, h: i32)
}

func main() {
    let s = Shape.Rect(w: 2, h: 3)
    match s {
        Shape.Circle(radius as r) => println(r),
        Shape.Rect(h, w) => println(w - h),
    }
    let Shape.Rect(w as width, h: _) = s else { return }
    println(width)
}
"#);
    let out = ok(&dir, &["refs", "Shape.Rect.w"]);
    assert_eq!(columns(&out), ["main.rk:5:10", "main.rk:9:24", "main.rk:12:23", "main.rk:14:20"]);
    let out = ok(&dir, &["refs", "Shape"]);
    assert_eq!(columns(&out), ["main.rk:3:6", "main.rk:9:13", "main.rk:11:9", "main.rk:12:9", "main.rk:14:9"]);
    // The shorthand `w` in the pattern keeps binding `w`.
    ok(&dir, &["rename", "Shape.Rect.w", "width", "--write"]);
    let src = std::fs::read_to_string(dir.join("main.rk")).unwrap();
    assert!(src.contains("Rect(width: i32, h: i32)"), "{src}");
    assert!(src.contains("Shape.Rect(width: 2, h: 3)"), "{src}");
    assert!(src.contains("Shape.Rect(h, width as w) =>"), "{src}");
    assert!(src.contains("let Shape.Rect(width as width, h: _)"), "{src}");
    ok(&dir, &["check", "."]);
}

#[test]
fn an_interface_default_is_listed_once_and_renames() {
    let dir = scratch("default", r#"
interface Area {
    func area(self) -> i32
    func describe(self) -> string {
        return "area {self.area()}"
    }
}

struct Sq {
    side: i32
}

Sq implements Area {
    func area(self) -> i32 {
        return self.side * self.side
    }
}

func main() {
    let s = Sq(side: 2)
    println(s.describe())
}
"#);
    // Each implementer gets a copy of `describe`; none of them is written.
    let out = ok(&dir, &["refs", "Area.describe"]);
    assert_eq!(columns(&out), ["main.rk:5:10", "main.rk:22:15"]);
    let outline = ok(&dir, &["outline", "main.rk"]);
    assert_eq!(outline.matches("describe").count(), 1, "{outline}");
    ok(&dir, &["rename", "Area.describe", "explain", "--write"]);
    let src = std::fs::read_to_string(dir.join("main.rk")).unwrap();
    assert!(src.contains("func explain(self)") && src.contains("s.explain()"), "{src}");
    ok(&dir, &["check", "."]);
}

#[test]
fn a_package_function_is_found_through_the_package_and_the_import() {
    let dir = scratch("package", r#"
import lexer
import lexer.{make}

func main() {
    let a = lexer.make(1)
    let b = make(2)
    let f = lexer.make
    println("{a.kind} {b.kind} {f(3).kind}")
}
"#);
    std::fs::create_dir_all(dir.join("lexer")).unwrap();
    std::fs::write(
        dir.join("lexer/token.rk"),
        "// SPDX-License-Identifier: (MIT OR Apache-2.0)\npublic struct Token {\n    public kind: i32\n}\n\npublic func make(k: i32) -> Token {\n    return Token(kind: k)\n}\n",
    )
    .unwrap();
    let out = ok(&dir, &["refs", "lexer.make"]);
    assert_eq!(columns(&out), ["lexer/token.rk:6:13", "main.rk:4:15", "main.rk:7:19", "main.rk:8:13", "main.rk:9:19"]);
    ok(&dir, &["rename", "lexer.make", "build", "--write"]);
    let src = std::fs::read_to_string(dir.join("main.rk")).unwrap();
    assert!(src.contains("import lexer.{build}") && src.contains("lexer.build(1)") && src.contains("let f = lexer.build"), "{src}");
    ok(&dir, &["check", "."]);
}

#[test]
fn renaming_a_public_parameter_updates_the_api_file() {
    let dir = scratch("api", r#"
public func area(width: i32, height: i32) -> i32 {
    return width * height
}

func main() {
    println(area(width: 2, height: 3))
}
"#);
    ok(&dir, &["api", ".", "--write"]);
    ok(&dir, &["rename", "main.rk:3:18", "wide", "--write"]);
    let api = std::fs::read_to_string(dir.join("rask.api")).unwrap();
    assert!(api.contains("func area(wide: i32, height: i32)"), "{api}");
    ok(&dir, &["check", "."]);
}
