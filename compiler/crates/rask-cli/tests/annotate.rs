// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! `rask annotate` end to end (tool.annotate): the source report, `--all`,
//! JSON, refusing code that doesn't check, and the diff with its drift
//! section against a real git history.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn scratch() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rask_annotate_{}_{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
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
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
        .status
        .success();
    assert!(ok, "git {args:?}");
}

const SPDX: &str = "// SPDX-License-Identifier: (MIT OR Apache-2.0)\n";

const PROGRAM: &str = r#"struct User {
    name: string
    age: i32
}

func keep(take u: User) -> i32 {
    return u.age
}

func adder(n: i32) -> func(i32) -> i32 {
    return |x| x + n
}

func names(take v: Vec<string>) -> func() -> usize {
    return || v.len()
}

func count(x) {
    return x.len()
}

func main() {
    let u = User(name: "a", age: 3)
    let f = adder(keep(u))
    let g = names(["x"])
    println("{f(1)} {g()} {count("ab")} {count([1, 2])}")
}
"#;

fn write_program(dir: &Path) -> PathBuf {
    let file = dir.join("app.rk");
    std::fs::write(&file, format!("{SPDX}{PROGRAM}")).unwrap();
    file
}

/// The labels on the line holding `text`.
fn labels_on<'a>(report: &'a str, text: &str) -> &'a str {
    let line = report.lines().find(|l| l.contains(text)).unwrap_or_else(|| panic!("no line with {text:?}:\n{report}"));
    line.split_once(" « ").map(|(_, l)| l).unwrap_or("")
}

#[test]
fn the_source_report_labels_what_the_source_leaves_unsaid() {
    let dir = scratch();
    write_program(&dir);
    let run = rask(&dir, &["annotate", "app.rk"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let out = &run.stdout;
    assert_eq!(labels_on(out, "let f = adder(keep(u))"), "moves u");
    assert_eq!(labels_on(out, "return |x| x + n"), "[copies: n (i32)]");
    assert_eq!(labels_on(out, "return || v.len()"), "[moves: v (Vec<string>)]");
    assert_eq!(labels_on(out, "func count(x)"), "count: ([i64; 2]) -> usize, (string) -> usize");
    assert_eq!(labels_on(out, "func main()"), "[blocks]", "a unit function isn't a sketch, and blocking shows");
    assert_eq!(labels_on(out, "func keep("), "", "`[pure]` is a reading aid, left to --all");
}

#[test]
fn all_adds_the_reading_aids() {
    let dir = scratch();
    write_program(&dir);
    let run = rask(&dir, &["annotate", "app.rk", "--all"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(labels_on(&run.stdout, "func keep("), "[pure]");
    assert_eq!(labels_on(&run.stdout, "func count(x)"), "count: ([i64; 2]) -> usize, (string) -> usize · [pure]");
}

#[test]
fn the_report_is_the_same_every_time() {
    let dir = scratch();
    write_program(&dir);
    let first = rask(&dir, &["annotate", "app.rk", "--all"]).stdout;
    for _ in 0..3 {
        assert_eq!(rask(&dir, &["annotate", "app.rk", "--all"]).stdout, first);
    }
}

#[test]
fn code_that_does_not_check_gets_no_annotations() {
    let dir = scratch();
    std::fs::write(dir.join("bad.rk"), format!("{SPDX}func main() {{\n    let x: i32 = \"no\"\n}}\n")).unwrap();
    let run = rask(&dir, &["annotate", "bad.rk"]);
    assert_ne!(run.code, 0);
    assert!(run.stderr.contains("mismatched types"), "{}", run.stderr);
    assert!(run.stderr.contains("can't annotate bad.rk: 1 error above"), "{}", run.stderr);
    assert!(!run.stdout.contains(" « "), "{}", run.stdout);
}

#[test]
fn json_has_one_record_per_label() {
    let dir = scratch();
    write_program(&dir);
    let run = rask(&dir, &["annotate", "app.rk", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let doc: serde_json::Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(doc["version"], 1);
    let annotations = doc["files"][0]["annotations"].as_array().unwrap();
    let moves = annotations.iter().find(|a| a["text"] == "moves u").expect("moves u");
    assert_eq!(moves["kind"], "param_mode");
    assert_eq!(moves["tier"], "review");
    let span = moves["span"].as_array().unwrap();
    let source = std::fs::read_to_string(dir.join("app.rk")).unwrap();
    let (s, e) = (span[0].as_u64().unwrap() as usize, span[1].as_u64().unwrap() as usize);
    assert_eq!(&source[s..e], "u");
    assert!(annotations.iter().all(|a| a["tier"] == "review"), "full tier only with --all");
    assert_eq!(doc["drift"], serde_json::json!([]), "drift is a diff's, and the array is always there");
}

/// A helper that starts printing makes every caller block. The caller's
/// line isn't in the diff, so the drift section is the only place it shows.
#[test]
fn a_diff_reports_drift_on_lines_it_does_not_show() {
    let dir = scratch();
    let before = format!(
        "{SPDX}func helper(x: i32) -> i32 {{\n    return x * 2\n}}\n\n\n\n\n\nfunc caller(y: i32) -> i32 {{\n    return helper(y) + 1\n}}\n\nfunc main() {{\n    println(\"{{caller(3)}}\")\n}}\n"
    );
    std::fs::write(dir.join("a.rk"), &before).unwrap();
    git(&dir, &["init", "-q"]);
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-qm", "one"]);
    std::fs::write(dir.join("a.rk"), before.replace("    return x * 2", "    println(\"doubling\")\n    return x * 2")).unwrap();

    let run = rask(&dir, &["annotate", "a.rk", "--diff", "HEAD"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let out = &run.stdout;
    assert_eq!(labels_on(out, "func helper("), "[pure] → [blocks]");
    assert!(out.contains(" +3   |     println(\"doubling\")"), "{out}");
    assert!(!out.contains("func caller(y: i32) -> i32 {"), "the caller is outside the hunk:\n{out}");
    assert!(out.contains("a.rk:11  caller — [pure] → [blocks]  (via helper)"), "{out}");

    let run = rask(&dir, &["annotate", "a.rk", "--diff", "HEAD", "--json"]);
    let doc: serde_json::Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(
        doc["drift"],
        serde_json::json!([{
            "file": "a.rk", "line": 11, "function": "caller", "kind": "effects",
            "before": "[pure]", "after": "[blocks]", "via": ["helper"],
        }])
    );
}

/// An edit far below the `func` line changes the function itself: the
/// change goes on the hunk's header, not in the drift section, which is for
/// lines nobody edited.
#[test]
fn an_edited_function_shows_its_change_at_the_hunk() {
    let dir = scratch();
    let before = format!(
        "{SPDX}func total(xs: Vec<i32>) -> i32 {{\n    mut s = 0\n    for x in xs {{\n        s += x\n    }}\n    s += 1\n    s += 2\n    return s\n}}\n\nfunc main() {{\n    println(\"{{total([1])}}\")\n}}\n"
    );
    std::fs::write(dir.join("t.rk"), &before).unwrap();
    git(&dir, &["init", "-q"]);
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-qm", "one"]);
    std::fs::write(dir.join("t.rk"), before.replace("    return s\n", "    println(\"{s}\")\n    return s\n")).unwrap();

    let run = rask(&dir, &["annotate", "t.rk", "--diff", "HEAD"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let out = &run.stdout;
    assert_eq!(labels_on(out, "t.rk @@"), "total: [pure] → [blocks]", "{out}");
    assert!(!out.contains("drift:"), "{out}");
}

/// `self` written bare in a method that writes through it takes
/// `mutate self`, and the call `p.damage(3)` doesn't say so.
#[test]
fn an_inferred_receiver_mode_is_labelled() {
    let dir = scratch();
    let src = "struct Player {\n    hp: i32\n}\n\nextend Player {\n    func damage(self, amount: i32) {\n        self.hp -= amount\n    }\n\n    func health(self) -> i32 {\n        return self.hp\n    }\n}\n\nfunc main() {\n    mut p = Player(hp: 10)\n    p.damage(3)\n    println(\"{p.health()}\")\n}\n";
    std::fs::write(dir.join("p.rk"), format!("{SPDX}{src}")).unwrap();
    let run = rask(&dir, &["annotate", "p.rk"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(labels_on(&run.stdout, "func damage("), "damage: (mutate self, i32)");
    assert_eq!(labels_on(&run.stdout, "func health("), "", "a read-only receiver is what bare `self` says");
}

#[test]
fn a_diff_against_code_that_did_not_check_says_so() {
    let dir = scratch();
    std::fs::write(dir.join("a.rk"), format!("{SPDX}func main() {{\n    let x: i32 = \"no\"\n}}\n")).unwrap();
    git(&dir, &["init", "-q"]);
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-qm", "broken"]);
    std::fs::write(dir.join("a.rk"), format!("{SPDX}func main() {{\n    let x: i32 = 1\n}}\n")).unwrap();
    let run = rask(&dir, &["annotate", "a.rk", "--diff", "HEAD"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(run.stdout.contains("drift, api, reach: not computed: the code at HEAD doesn't check"), "{}", run.stdout);
}

#[test]
fn a_diff_needs_a_revision_git_knows() {
    let dir = scratch();
    write_program(&dir);
    git(&dir, &["init", "-q"]);
    let run = rask(&dir, &["annotate", "app.rk", "--diff", "nope"]);
    assert_ne!(run.code, 0);
    assert!(run.stderr.contains("`nope` isn't a git revision"), "{}", run.stderr);
}

/// Warnings go to stderr, so `--json` stdout is one document.
#[test]
fn json_stays_one_document_when_the_check_warns() {
    let dir = scratch();
    std::fs::write(dir.join("w.rk"), format!("{SPDX}func main() {{\n    let unused = 3\n    println(\"hi\")\n}}\n")).unwrap();
    let run = rask(&dir, &["annotate", "w.rk", "--json"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(run.stderr.contains("unused variable"), "{}", run.stderr);
    let doc: serde_json::Value = serde_json::from_str(&run.stdout).expect("one JSON document");
    assert_eq!(doc["files"][0]["annotations"][0]["text"], "[blocks]");
}

/// The label shows the type of the variable the closure captured, not an
/// earlier variable with the same name.
#[test]
fn a_capture_has_the_type_of_the_variable_it_names() {
    let dir = scratch();
    let src = "struct Pl {\n    hp: i32\n}\n\nfunc make() -> func() -> i32 {\n    let p = 3\n    println(\"{p}\")\n    let p = Pl(hp: 4)\n    return || p.hp\n}\n\nfunc main() {\n    let f = make()\n    println(\"{f()}\")\n}\n";
    std::fs::write(dir.join("c.rk"), format!("{SPDX}{src}")).unwrap();
    let run = rask(&dir, &["annotate", "c.rk"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(labels_on(&run.stdout, "return || p.hp"), "[moves: p (Pl)]");
}

/// `Shape.Dot` builds a fresh value; there is no variable to move.
#[test]
fn a_unit_variant_argument_moves_nothing() {
    let dir = scratch();
    let src = "enum Shape {\n    Dot\n    Box(w: i32)\n}\n\nfunc consume(take s: Shape) -> i32 {\n    return match s {\n        Shape.Dot => 0,\n        Shape.Box(w) => w,\n    }\n}\n\nfunc main() {\n    println(\"{consume(Shape.Dot)}\")\n}\n";
    std::fs::write(dir.join("s.rk"), format!("{SPDX}{src}")).unwrap();
    let run = rask(&dir, &["annotate", "s.rk"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(labels_on(&run.stdout, "println(\"{consume(Shape.Dot)}\")"), "");
}

/// A move inside a test block is labelled like one in a function.
#[test]
fn a_move_in_a_test_block_is_labelled() {
    let dir = scratch();
    let src = "struct Box {\n    v: i32\n}\n\nfunc open(take b: Box) -> i32 {\n    return b.v\n}\n\ntest \"opens\" {\n    let b = Box(v: 2)\n    assert open(b) == 2\n}\n";
    std::fs::write(dir.join("t.rk"), format!("{SPDX}{src}")).unwrap();
    let run = rask(&dir, &["annotate", "t.rk"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(labels_on(&run.stdout, "assert open(b) == 2"), "moves b");
}

/// `or _` leaves the error type to inference, so it is a sketch; a method
/// that conforms to an interface takes the interface's types and isn't.
#[test]
fn an_inferred_error_type_is_labelled_and_a_conformance_method_is_not() {
    let dir = scratch();
    let src = "interface Named {\n    func name(self) -> string\n}\n\nstruct Dog {\n    n: string\n}\n\nDog implements Named {\n    func name(self) -> string {\n        return self.n\n    }\n}\n\nstruct Empty {\n}\n\nEmpty implements Displayable {\n    func to_string(self) -> string {\n        return \"empty\"\n    }\n}\n\nfunc parse(s: string) -> i32 or _ {\n    if s == \"\" {\n        return Empty()\n    }\n    return 1\n}\n\nfunc main() {\n    let d = Dog(n: \"rex\")\n    println(\"{d.name()}\")\n    let v = parse(\"x\") catch e => 0\n    println(\"{v}\")\n}\n";
    std::fs::write(dir.join("e.rk"), format!("{SPDX}{src}")).unwrap();
    let run = rask(&dir, &["annotate", "e.rk"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(labels_on(&run.stdout, "func parse(").starts_with("parse: "), "{}", run.stdout);
    assert_eq!(labels_on(&run.stdout, "    func name(self) -> string {"), "", "{}", run.stdout);
}

fn twice_program(calls: &str) -> String {
    format!("{SPDX}func twice(x) {{\n    return x\n}}\n\nfunc spare(x) {{\n    return x\n}}\n\nfunc main() {{\n{calls}}}\n")
}

/// Copies are listed in a fixed order, so swapping two calls isn't drift.
#[test]
fn reordering_calls_is_not_drift() {
    let dir = scratch();
    std::fs::write(dir.join("g.rk"), twice_program("    let a = twice(1)\n    let b = twice(\"a\")\n    println(\"{a} {b}\")\n")).unwrap();
    git(&dir, &["init", "-q"]);
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-qm", "one"]);
    let report = rask(&dir, &["annotate", "g.rk"]).stdout;
    assert_eq!(labels_on(&report, "func spare(x)"), "spare: no callers", "{report}");
    std::fs::write(dir.join("g.rk"), twice_program("    let b = twice(\"a\")\n    let a = twice(1)\n    println(\"{a} {b}\")\n")).unwrap();
    let run = rask(&dir, &["annotate", "g.rk", "--diff", "HEAD"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(!run.stdout.contains("drift:"), "{}", run.stdout);
}

/// An uncalled sketch that gains a caller gains a copy: that is drift.
#[test]
fn a_first_caller_is_drift() {
    let dir = scratch();
    std::fs::write(dir.join("g.rk"), twice_program("    println(\"{twice(1)}\")\n")).unwrap();
    git(&dir, &["init", "-q"]);
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-qm", "one"]);
    std::fs::write(dir.join("g.rk"), twice_program("    println(\"{twice(1)} {spare(2)}\")\n")).unwrap();
    let run = rask(&dir, &["annotate", "g.rk", "--diff", "HEAD"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let drift = run.stdout.split_once("drift:").map(|(_, d)| d).unwrap_or_else(|| panic!("no drift:\n{}", run.stdout));
    assert!(drift.contains("spare") && drift.contains("no callers"), "{}", run.stdout);
}

/// A diff of one directory still checks the whole package at the old
/// revision, so drift in a file outside the hunk shows.
#[test]
fn a_diff_of_a_subdirectory_checks_the_whole_package() {
    let dir = scratch();
    std::fs::create_dir_all(dir.join("a")).unwrap();
    let helper = format!("{SPDX}public func go(x: i32) -> i32 {{\n    return x\n}}\n");
    std::fs::write(dir.join("a/h.rk"), &helper).unwrap();
    std::fs::write(dir.join("a/w.rk"), format!("{SPDX}public func wrap(x: i32) -> i32 {{\n    return go(x) + 1\n}}\n")).unwrap();
    std::fs::write(dir.join("main.rk"), format!("{SPDX}func main() {{\n    println(\"{{wrap(1)}}\")\n}}\n")).unwrap();
    git(&dir, &["init", "-q"]);
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-qm", "one"]);
    std::fs::write(dir.join("a/h.rk"), helper.replace("    return x\n", "    println(\"go\")\n    return x\n")).unwrap();
    let run = rask(&dir, &["annotate", "a", "--diff", "HEAD"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(run.stdout.contains("wrap — [pure] → [blocks]  (via go)"), "{}", run.stdout);
}

/// An untyped private method is checked per call like a function; each
/// copy after the first is filed under a name of its own, and the label
/// still shows the method's name with every copy.
#[test]
fn an_untyped_method_shows_its_copies() {
    let dir = scratch();
    let src = "struct Box {\n    v: i32\n}\n\nextend Box {\n    func label(self, x) {\n        return \"{x}\"\n    }\n\n    func unused(self, y) {\n        return y\n    }\n}\n\nfunc main() {\n    let b = Box(v: 2)\n    let n = b.label(1)\n    let s = b.label(\"a\")\n    println(\"{n} {s}\")\n}\n";
    std::fs::write(dir.join("m.rk"), format!("{SPDX}{src}")).unwrap();
    let run = rask(&dir, &["annotate", "m.rk"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(labels_on(&run.stdout, "func label("), "label: (i64) -> string, (string) -> string");
    assert_eq!(labels_on(&run.stdout, "func unused("), "unused: no callers");
}

/// A call that can pause while a `with` block holds a lock is review tier;
/// a `Local` box takes no lock, and a closure written in the block runs
/// whenever it is called, so neither counts. Other pauses are reading aids.
#[test]
fn a_pause_with_a_lock_held_is_labelled() {
    let dir = scratch();
    let src = "import sync.Shared\n\nstruct Cache {\n    hits: i32\n}\n\nfunc audit(k: i32) {\n    println(\"audit {k}\")\n}\n\nfunc bump(k: i32) -> i32 {\n    return k + 1\n}\n\nfunc main() {\n    let cache = Shared.new(Cache(hits: 0))\n    with cache.write() as c {\n        c.hits = bump(c.hits)\n        audit(c.hits)\n        let later = || audit(1)\n        later()\n    }\n    let mine = Shared.local(Cache(hits: 0))\n    with mine.write() as m {\n        audit(m.hits + 7)\n    }\n    audit(2)\n}\n";
    std::fs::write(dir.join("p.rk"), format!("{SPDX}{src}")).unwrap();
    let run = rask(&dir, &["annotate", "p.rk"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let out = &run.stdout;
    assert_eq!(labels_on(out, "audit(c.hits)"), "⟨pauses⟩");
    assert_eq!(labels_on(out, "c.hits = bump(c.hits)"), "", "a pure call doesn't pause");
    assert_eq!(labels_on(out, "let later = || audit(1)"), "");
    assert_eq!(labels_on(out, "audit(m.hits + 7)"), "", "a `Local` box holds no lock");
    assert_eq!(labels_on(out, "audit(2)"), "");
    let all = rask(&dir, &["annotate", "p.rk", "--all"]).stdout;
    assert_eq!(labels_on(&all, "audit(2)"), "⟨pauses⟩");
    assert_eq!(labels_on(&all, "audit(m.hits + 7)"), "⟨pauses⟩");
    let doc: serde_json::Value = serde_json::from_str(&rask(&dir, &["annotate", "p.rk", "--json"]).stdout).unwrap();
    let pauses: Vec<_> = doc["files"][0]["annotations"].as_array().unwrap().iter().filter(|a| a["kind"] == "pause").collect();
    assert_eq!(pauses.len(), 1, "{pauses:?}");
    assert_eq!(pauses[0]["tier"], "review");
}

/// A `match` that hands its scrutinee, or a payload binding, to a new owner
/// takes it; one that only reads, or matches a fresh value, doesn't.
#[test]
fn a_match_that_takes_its_scrutinee_is_labelled() {
    let dir = scratch();
    let src = "struct Payload {\n    text: string\n}\n\nenum Msg {\n    Data(Payload)\n    Quiet\n}\n\nfunc consume(take p: Payload) -> i64 {\n    return 1\n}\n\nfunc show(p: Payload) {\n    println(p.text)\n}\n\nfunc look(msg: Msg) {\n    match msg {\n        Msg.Data(value) => show(value),\n        Msg.Quiet => {}\n    }\n}\n\nfunc keep(take msg: Msg) -> i64 {\n    match msg {\n        Msg.Data(value) => return consume(value),\n        Msg.Quiet => {}\n    }\n    return 0\n}\n\nfunc whole(take msg: Msg, mutate out: Vec<Msg>) {\n    match msg {\n        Msg.Quiet => {}\n        other => out.push(other),\n    }\n}\n\nfunc fresh() -> Msg {\n    return Msg.Quiet\n}\n\nextend Msg {\n    func force(take self) -> Payload {\n        match self {\n            Msg.Data(v) => return v,\n            Msg.Quiet => panic(\"quiet\"),\n        }\n    }\n}\n\nfunc main() {\n    look(Msg.Quiet)\n    println(\"{keep(Msg.Quiet)}\")\n    mut v: Vec<Msg> = []\n    whole(Msg.Quiet, mutate v)\n    match fresh() {\n        Msg.Data(value) => println(\"{consume(value)}\"),\n        _ => {}\n    }\n}\n";
    std::fs::write(dir.join("m.rk"), format!("{SPDX}{src}")).unwrap();
    let run = rask(&dir, &["annotate", "m.rk"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let lines: Vec<&str> = run.stdout.lines().filter(|l| l.contains("match ")).collect();
    let labels: Vec<&str> = lines.iter().map(|l| l.split_once(" « ").map(|(_, r)| r).unwrap_or("")).collect();
    assert_eq!(labels, ["", "[takes]", "[takes]", "[takes]", ""], "look, keep, whole, force, fresh:\n{}", run.stdout);
    let doc: serde_json::Value = serde_json::from_str(&rask(&dir, &["annotate", "m.rk", "--json"]).stdout).unwrap();
    let takes = doc["files"][0]["annotations"].as_array().unwrap().iter().find(|a| a["text"] == "[takes]").unwrap().clone();
    assert_eq!(takes["kind"], "match_mode");
    assert_eq!(takes["tier"], "review");
}

#[test]
fn copies_of_an_untyped_function_keep_their_labels() {
    // The copy that holds a lock is the second; the label still shows at
    // review tier. The other copy's match takes its scrutinee.
    let dir = scratch();
    let src = "import sync.Shared\n\nstruct Cache {\n    hits: i32\n}\n\nstruct Payload {\n    text: string\n}\n\nenum Msg {\n    Data(Payload)\n    Quiet\n}\n\nfunc audit(k: i32) {\n    println(\"audit {k}\")\n}\n\nfunc consume(take p: Payload) -> i64 {\n    return 1\n}\n\nfunc both(s, k) {\n    with s.write() as c {\n        audit(k)\n    }\n}\n\nfunc untyped(take m) -> i64 {\n    match m {\n        Msg.Data(v) => return consume(v),\n        _ => {}\n    }\n    return 0\n}\n\nfunc main() {\n    both(Shared.local(Cache(hits: 0)), 1)\n    both(Shared.new(Cache(hits: 0)), 1)\n    println(\"{untyped(Msg.Quiet)}\")\n}\n";
    std::fs::write(dir.join("u.rk"), format!("{SPDX}{src}")).unwrap();
    let run = rask(&dir, &["annotate", "u.rk"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(run.stdout.lines().any(|l| l.contains("audit(k)") && l.contains("⟨pauses⟩")), "{}", run.stdout);
    assert!(run.stdout.lines().any(|l| l.contains("match m {") && l.contains("[takes]")), "{}", run.stdout);
}

#[test]
fn a_match_takes_through_a_closure_or_a_nested_match() {
    let dir = scratch();
    let src = "struct Payload {\n    items: Vec<i64>\n}\n\nenum Msg {\n    Data(Payload)\n    Quiet\n}\n\nfunc consume(take p: Payload) -> i64 {\n    return 1\n}\n\nfunc carried(take msg: Msg) -> func() -> usize {\n    match msg {\n        Msg.Data(v) => return || v.items.len(),\n        _ => {}\n    }\n    return || 0\n}\n\nfunc nested(take o: Msg?) -> i64 {\n    match o {\n        Msg as m => {\n            match m {\n                Msg.Data(v) => return consume(v),\n                _ => {}\n            }\n        }\n        none => {}\n    }\n    return 0\n}\n\nfunc main() {\n    let f = carried(Msg.Quiet)\n    println(\"{f()}\")\n    println(\"{nested(none)}\")\n}\n";
    std::fs::write(dir.join("c.rk"), format!("{SPDX}{src}")).unwrap();
    let run = rask(&dir, &["annotate", "c.rk"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let labels: Vec<&str> = run
        .stdout
        .lines()
        .filter(|l| l.contains("match "))
        .map(|l| l.split_once(" « ").map(|(_, r)| r).unwrap_or(""))
        .collect();
    assert_eq!(labels, ["[takes]", "[takes]", "[takes]"], "carried, nested outer, nested inner:\n{}", run.stdout);
}

#[test]
fn a_blocking_function_handed_on_under_a_lock_pauses() {
    let dir = scratch();
    let src = "import sync.Shared\n\nstruct Cache {\n    hits: i32\n}\n\nfunc audit(k: i32) {\n    println(\"audit {k}\")\n}\n\nfunc apply(f: func(i32), k: i32) {\n    f(k)\n}\n\nfunc main() {\n    let cache = Shared.new(Cache(hits: 0))\n    with cache.write() as c {\n        apply(audit, c.hits)\n    }\n}\n";
    std::fs::write(dir.join("h.rk"), format!("{SPDX}{src}")).unwrap();
    let run = rask(&dir, &["annotate", "h.rk"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(run.stdout.lines().any(|l| l.contains("apply(audit") && l.contains("⟨pauses⟩")), "{}", run.stdout);
}

// ── Report sections (DS1–DS6) ─────────────────────────────────────────

const LIB_BEFORE: &str = "public func port(s: string) -> u16 {\n    return s.parse<u16>() catch _ => 8080\n}\n\npublic func double(x: i64) -> i64 {\n    return x * 2\n}\n";
const CLAIMS_BEFORE: &str = "import app\n\nfunc small(x: i64) -> bool {\n    return x < 1000 && x > -1000\n}\n\nclaim doubles(x: i64) {\n    if !small(x) { return }\n    check app.double(x) == x + x\n}\n";

/// A package `app` committed with `LIB_BEFORE` and `CLAIMS_BEFORE`.
fn committed_package() -> PathBuf {
    let dir = scratch();
    std::fs::write(dir.join("rask.toml"), "schema = \"rask-package@3\"\n\n[package]\nname = \"app\"\nversion = \"0.1.0\"\n").unwrap();
    std::fs::write(dir.join("main.rk"), format!("{SPDX}func main() {{\n    println(\"{{port(\"1\")}} {{double(2)}}\")\n}}\n")).unwrap();
    std::fs::write(dir.join("lib.rk"), format!("{SPDX}{LIB_BEFORE}")).unwrap();
    std::fs::write(dir.join("claims.rk"), format!("{SPDX}{CLAIMS_BEFORE}")).unwrap();
    git(&dir, &["init", "-q"]);
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-qm", "one"]);
    dir
}

/// The text of one report section, up to the blank line after it.
fn section<'a>(report: &'a str, title: &str) -> &'a str {
    let Some(at) = report.find(&format!("\n{title}: ")) else { return "" };
    let rest = &report[at + 1..];
    &rest[..rest.find("\n\n").unwrap_or(rest.len())]
}

#[test]
fn a_diff_lists_api_panics_reach_and_claims() {
    let dir = committed_package();
    let lib = "import fs\n\npublic func port(s: string) -> u16 {\n    return s.parse<u16>()!\n}\n\npublic func double(x: i64) -> i64 {\n    if x > 100 { todo() }\n    return x * 2\n}\n\npublic func load() -> string or Error {\n    return try fs.read_text(\"x\")\n}\n";
    std::fs::write(dir.join("lib.rk"), format!("{SPDX}{lib}")).unwrap();
    let claims = CLAIMS_BEFORE.replace("x < 1000 && x > -1000", "x < 100 && x > -100");
    std::fs::write(dir.join("claims.rk"), format!("{SPDX}{claims}")).unwrap();
    let run = rask(&dir, &["annotate", ".", "--diff", "HEAD"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let out = &run.stdout;
    assert!(section(out, "api").contains("+ app: func load() -> string or Error"), "{out}");
    let panics = section(out, "panics");
    assert!(panics.contains("lib.rk:5  port — s.parse<u16>()!"), "{out}");
    assert!(panics.contains("lib.rk:9  double — todo()"), "{out}");
    assert!(section(out, "reach").contains("lib.rk:2  disk — import fs"), "{out}");
    assert!(section(out, "claims").contains("claims.rk:4  helper small — edited"), "{out}");
    assert!(!section(out, "claims").contains("doubles"), "the claim itself is unchanged: {out}");

    let run = rask(&dir, &["annotate", ".", "--diff", "HEAD", "--json"]);
    let doc: serde_json::Value = serde_json::from_str(&run.stdout).expect("one JSON document");
    assert_eq!(doc["compared"], true);
    assert_eq!(doc["api"][0]["change"], "added");
    assert_eq!(doc["panics"].as_array().map(Vec::len), Some(2), "{}", run.stdout);
    assert_eq!(doc["panics"][0]["kind"], "force");
    assert_eq!(doc["reach"][0]["kind"], "disk");
    assert_eq!(doc["reach"][0]["package"], "app");
    assert_eq!(doc["claims"][0]["kind"], "helper");
    assert_eq!(doc["claims"][0]["change"], "edited");
}

/// Sites are matched on their text, so moving, re-indenting or renaming
/// a function brings none.
#[test]
fn a_renamed_or_moved_function_brings_no_new_panic_sites() {
    let dir = committed_package();
    std::fs::write(
        dir.join("lib.rk"),
        format!("{SPDX}public func double(x: i64) -> i64 {{\n    return x * 2\n}}\n\npublic func port_of(s: string) -> u16 {{\n    if s == \"\" {{ return 1 }}\n    return s.parse<u16>() catch _ => 8080\n}}\n"),
    )
    .unwrap();
    std::fs::write(dir.join("main.rk"), format!("{SPDX}func main() {{\n    println(\"{{port_of(\"1\")}} {{double(2)}}\")\n}}\n")).unwrap();
    let run = rask(&dir, &["annotate", ".", "--diff", "HEAD"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(!run.stdout.contains("panics:"), "{}", run.stdout);
    assert!(section(&run.stdout, "api").contains("- app: func port(s: string) -> u16"), "{}", run.stdout);
}

#[test]
fn a_removed_claim_is_listed_when_the_code_changes_too() {
    let dir = committed_package();
    std::fs::write(dir.join("claims.rk"), format!("{SPDX}import app\n\nfunc small(x: i64) -> bool {{\n    return x < 1000 && x > -1000\n}}\n")).unwrap();
    let run = rask(&dir, &["annotate", ".", "--diff", "HEAD"]);
    assert!(!run.stdout.contains("claims:"), "no code changed: {}", run.stdout);
    std::fs::write(dir.join("lib.rk"), format!("{SPDX}{}", LIB_BEFORE.replace("x * 2", "x + x"))).unwrap();
    let run = rask(&dir, &["annotate", ".", "--diff", "HEAD"]);
    assert!(section(&run.stdout, "claims").contains("claims.rk:8  doubles — removed"), "{}", run.stdout);
}

#[test]
fn an_added_unsafe_operation_and_subprocess_are_listed() {
    let dir = scratch();
    let before = "func first(nums: Vec<i64>) -> i64 {\n    return nums[0]\n}\n\nfunc main() {\n    println(\"{first(Vec.from([1]))}\")\n}\n";
    std::fs::write(dir.join("u.rk"), format!("{SPDX}{before}")).unwrap();
    git(&dir, &["init", "-q"]);
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-qm", "one"]);
    let after = "import os\n\nfunc first(nums: Vec<i64>) -> i64 {\n    return unsafe { *nums.as_ptr() }\n}\n\nfunc main() {\n    let _ = os.Command.new(\"true\").run()\n    println(\"{first(Vec.from([1]))}\")\n}\n";
    std::fs::write(dir.join("u.rk"), format!("{SPDX}{after}")).unwrap();
    let run = rask(&dir, &["annotate", "u.rk", "--diff", "HEAD"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(section(&run.stdout, "unsafe").contains("u.rk:5  first — pointer dereference: *nums.as_ptr()"), "{}", run.stdout);
    assert!(section(&run.stdout, "reach").contains("u.rk:9  process — os.Command"), "{}", run.stdout);
    assert!(!run.stdout.contains("api:"), "a loose file has no API: {}", run.stdout);
}

/// `os` under another name still names `Command`.
#[test]
fn a_subprocess_through_an_aliased_os_is_listed() {
    let dir = scratch();
    std::fs::write(dir.join("a.rk"), format!("{SPDX}func main() {{\n    println(\"hi\")\n}}\n")).unwrap();
    git(&dir, &["init", "-q"]);
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-qm", "one"]);
    let after = "import os as o\n\nfunc main() {\n    let _ = o.Command.new(\"true\").run()\n    println(\"hi\")\n}\n";
    std::fs::write(dir.join("a.rk"), format!("{SPDX}{after}")).unwrap();
    let run = rask(&dir, &["annotate", "a.rk", "--diff", "HEAD"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(section(&run.stdout, "reach").contains("a.rk:5  process — o.Command"), "{}", run.stdout);
}

/// A generator is a method in an `implements claims.Generate` block, and
/// weakening one loosens every claim that takes the type.
#[test]
fn an_edited_generator_is_listed() {
    let dir = committed_package();
    let generator = "\nstruct Small {\n    n: i64\n}\n\nSmall implements claims.Generate {\n    func generate(from: claims.Choices) -> Small {\n        return Small(n: from.below(100))\n    }\n}\n";
    let claims = format!("{SPDX}import claims\n{CLAIMS_BEFORE}{generator}");
    std::fs::write(dir.join("claims.rk"), &claims).unwrap();
    git(&dir, &["commit", "-qam", "two"]);
    std::fs::write(dir.join("claims.rk"), claims.replace("from.below(100)", "1")).unwrap();
    std::fs::write(dir.join("lib.rk"), format!("{SPDX}{}", LIB_BEFORE.replace("x * 2", "x + x"))).unwrap();
    let run = rask(&dir, &["annotate", ".", "--diff", "HEAD"]);
    assert!(section(&run.stdout, "claims").contains("helper Small.generate — edited"), "{}", run.stdout);
}

/// Without `--diff` there's nothing compared, so the diff keys are absent.
#[test]
fn json_without_a_diff_has_no_sections() {
    let dir = scratch();
    let path = write_program(&dir);
    let run = rask(&dir, &["annotate", path.file_name().unwrap().to_str().unwrap(), "--json"]);
    let doc: serde_json::Value = serde_json::from_str(&run.stdout).expect("one JSON document");
    assert!(doc.get("compared").is_none() && doc.get("panics").is_none(), "{}", run.stdout);
}
