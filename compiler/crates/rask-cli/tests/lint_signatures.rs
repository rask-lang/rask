// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! `rask lint`'s inferred-signature rule end to end (tool.lint/I4, FX1–FX4,
//! RS3): the warning, `--fix` for one copy and for several, a bound that
//! has to be the more demanding one, the import a written type needs, what
//! is left for a person, `@allow`, and `--strict`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn scratch() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rask_lint_sig_{}_{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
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

const SPDX: &str = "// SPDX-License-Identifier: (MIT OR Apache-2.0)\n";
const RULE: &str = "idiom/inferred-signature";

fn file(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("{SPDX}{body}")).unwrap();
    path
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn an_inferred_signature_is_a_warning_that_strict_fails_on() {
    let dir = scratch();
    file(&dir, "a.rk", "func greet(name) {\n    println(\"hi {name}\")\n}\n\nfunc main() {\n    greet(\"ada\")\n}\n");
    let r = rask(&dir, &["lint", "a.rk", "--rule", RULE]);
    assert_eq!(r.code, 0, "{}", r.out);
    assert!(r.out.contains("`greet` relies on an inferred signature"), "{}", r.out);
    assert!(r.out.contains("write `func greet(name: string)`"), "{}", r.out);
    let r = rask(&dir, &["lint", "a.rk", "--rule", RULE, "--strict"]);
    assert_eq!(r.code, 1, "{}", r.out);
}

#[test]
fn fix_writes_one_copy_and_the_self_mode() {
    let dir = scratch();
    let path = file(&dir, "a.rk", r#"struct Counter {
    n: i32
}

extend Counter {
    func bump(self, by: i32) {
        self.n = self.n + by
    }
}

func label(x) {
    return "n={x}"
}

func main() {
    mut c = Counter(n: 0)
    c.bump(2)
    println(label(c.n))
}
"#);
    let r = rask(&dir, &["lint", "a.rk", "--rule", RULE, "--fix"]);
    assert!(r.out.contains("2 fixed, 0 need a decision"), "{}", r.out);
    let text = read(&path);
    assert!(text.contains("func bump(mutate self, by: i32) {"), "{text}");
    assert!(text.contains("func label(x: i32) -> string {"), "{text}");
    let r = rask(&dir, &["check", "a.rk"]);
    assert_eq!(r.code, 0, "{}", r.out);
}

#[test]
fn fix_writes_an_inferred_take_self() {
    // A private method that gives its receiver away is `take self` (#2737).
    let dir = scratch();
    let path = file(&dir, "a.rk", r#"struct Builder {
    items: Vec<i32>
}

extend Builder {
    func finish(self) -> Vec<i32> {
        return self.items
    }
}

func main() {
    let b = Builder(items: [1])
    println(b.finish().len())
}
"#);
    let r = rask(&dir, &["lint", "a.rk", "--rule", RULE]);
    assert!(r.out.contains("take self"), "{}", r.out);
    let r = rask(&dir, &["lint", "a.rk", "--rule", RULE, "--fix"]);
    assert!(r.out.contains("1 fixed, 0 need a decision"), "{}", r.out);
    let text = read(&path);
    assert!(text.contains("func finish(take self) -> Vec<i32> {"), "{text}");
    let r = rask(&dir, &["check", "a.rk"]);
    assert_eq!(r.code, 0, "{}", r.out);
}

#[test]
fn several_copies_become_a_generic_with_the_least_bound_that_checks() {
    let dir = scratch();
    let path = file(&dir, "a.rk", r#"func total(a, b) {
    return a + b
}

func double(x) {
    return x * 2
}

func main() {
    println("{total(1, 2)} {total(1.5, 2.5)}")
    println("{double(3)} {double(1.5)}")
}
"#);
    let r = rask(&dir, &["lint", "a.rk", "--rule", RULE, "--fix"]);
    assert!(r.out.contains("2 fixed"), "{}", r.out);
    let text = read(&path);
    // `a + b` needs nothing past Add; `x * 2` needs a literal Add can't build.
    assert!(text.contains("func total<T: Add>(a: T, b: T) -> T {"), "{text}");
    assert!(text.contains("func double<T: Numeric>(x: T) -> T {"), "{text}");
    assert_eq!(rask(&dir, &["check", "a.rk"]).code, 0);
}

#[test]
fn parts_get_separate_parameters_copy_when_returned_and_callee_bounds_carry() {
    let dir = scratch();
    let path = file(&dir, "a.rk", r#"func show_pair(label, value) {
    println("{label}: {value}")
}

func largest(a, b) {
    if a > b {
        return a
    }
    return b
}

func add(x, y) {
    return x + y
}

func sum_pair(a, b) {
    return add(a, b)
}

func main() {
    show_pair("a", "b")
    show_pair(1, 2)
    println("{largest(1, 2)} {largest(1.5, 2.5)}")
    println("{sum_pair(1, 2)} {sum_pair(1.5, 2.5)}")
}
"#);
    let r = rask(&dir, &["lint", "a.rk", "--rule", RULE, "--fix"]);
    assert!(r.out.contains("4 fixed, 0 need"), "{}", r.out);
    let text = read(&path);
    // Two parameters that vary together in today's callers aren't one type.
    assert!(text.contains("func show_pair<T: Displayable, U: Displayable>(label: T, value: U) {"), "{text}");
    // Returning a parameter it also compared needs the value to copy.
    assert!(text.contains("func largest<T: Comparable + Copy>(a: T, b: T) -> T {"), "{text}");
    // `add` became generic in the same run; its bound is what `sum_pair` needs.
    assert!(text.contains("func sum_pair<T: Add>(a: T, b: T) -> T {"), "{text}");
    assert_eq!(rask(&dir, &["check", "a.rk"]).code, 0);
}

#[test]
fn a_copy_made_at_a_generic_callers_type_keeps_its_bound() {
    let dir = scratch();
    let path = file(&dir, "a.rk", r#"func sum(xs) {
    mut t = xs[0]
    for x in xs {
        t = t + x
    }
    return t
}

func report<T: Numeric>(xs: Vec<T>) -> T {
    return sum(xs)
}

func main() {
    println("{report([1, 2, 3])}")
}
"#);
    let r = rask(&dir, &["lint", "a.rk", "--rule", RULE, "--fix"]);
    assert!(r.out.contains("1 fixed"), "{}", r.out);
    let text = read(&path);
    assert!(text.contains("func sum<T: Numeric>(xs: Vec<T>) -> T {"), "{text}");
    assert_eq!(rask(&dir, &["check", "a.rk"]).code, 0);
}

#[test]
fn fix_adds_the_import_a_written_type_needs() {
    let dir = scratch();
    std::fs::write(dir.join("rask.toml"), "schema = \"rask-package@1\"\n\n[package]\nname = \"pk\"\nversion = \"0.1.0\"\n").unwrap();
    file(&dir, "main.rk", r#"import memory.Rack

struct Player {
    hp: i32
}

func main() {
    let r = Rack<Player>.new()
    count_them(r)
}
"#);
    let util = file(&dir, "util.rk", "// Helpers.\n\nfunc count_them(r) {\n    println(\"{r.len()}\")\n}\n");
    let r = rask(&dir, &["lint", ".", "--rule", RULE, "--fix"]);
    assert!(r.out.contains("1 fixed"), "{}", r.out);
    let text = read(&util);
    assert!(text.contains("// Helpers.\n\nimport memory.Rack\n\nfunc count_them(r: Rack<Player>) {"), "{text}");
    assert_eq!(rask(&dir, &["check", "main.rk"]).code, 0);
}

#[test]
fn what_needs_a_person_is_listed_and_allow_silences_it() {
    let dir = scratch();
    let path = file(&dir, "a.rk", r#"func unused(x) {
    return x
}

@allow(idiom/inferred-signature)
func quiet(x) {
    return x
}

func main() {
    println("{quiet(1)}")
}
"#);
    let before = read(&path);
    let r = rask(&dir, &["lint", "a.rk", "--rule", RULE, "--fix"]);
    assert!(r.out.contains("`unused` needs a decision: nothing calls it"), "{}", r.out);
    assert!(!r.out.contains("`quiet`"), "{}", r.out);
    assert!(r.out.contains("0 fixed, 1 needs a decision"), "{}", r.out);
    assert_eq!(read(&path), before);
}

#[test]
fn an_added_import_goes_under_the_last_one_and_an_aliased_one_counts() {
    let dir = scratch();
    // `memory.Link as Link` already names Link; Rack is new and goes under
    // the imports, not into the doc comment or the `"""` string below them.
    let path = file(&dir, "a.rk", r#"import memory
import memory.Link as Link

/// The banner.
const BANNER = """
== players ==
"""

struct Player {
    hp: i32
}

func count_them(r) {
    println("{r.len()}")
}

func heal(p) {
    println("{p.hp}")
}

func main() {
    mut r = memory.Rack<Player>.new()
    let a = r.insert(Player(hp: 3))
    count_them(r)
    heal(a)
    println(BANNER)
}
"#);
    let r = rask(&dir, &["lint", "a.rk", "--rule", RULE, "--fix"]);
    assert_eq!(r.code, 0, "{}", r.out);
    let text = read(&path);
    assert!(text.contains("import memory.Link as Link\nimport memory.Rack\n\n/// The banner.\n"), "{text}");
    assert!(!text.contains("import memory.Link\n"), "{text}");
    assert!(text.contains("func count_them(r: Rack<Player>)"), "{text}");
    assert!(text.contains("func heal(p: Link<Player>)"), "{text}");
    // The reported line is where the function is now, under the import.
    assert!(r.out.contains("a.rk:15  func count_them"), "{}", r.out);
    assert_eq!(rask(&dir, &["check", "a.rk"]).code, 0);
}

#[test]
fn a_method_in_a_generic_block_writes_the_blocks_parameter() {
    let dir = scratch();
    let path = file(&dir, "a.rk", r#"struct Stack<T> {
    items: Vec<T>
}

extend Stack<T> {
    func swap_in(mutate self, i, take x) {
        self.items[i] = x
    }
}

func main() {
    mut t = Stack<i64>(items: Vec.new())
    t.items.push(1)
    t.swap_in(0, 5)
    println("{t.items[0]}")
}
"#);
    let r = rask(&dir, &["lint", "a.rk", "--rule", RULE, "--fix"]);
    assert_eq!(r.code, 0, "{}", r.out);
    // `i` was i64 like T happened to be; only `x` has to be T. No new `<…>`.
    assert!(read(&path).contains("func swap_in(mutate self, i: i64, take x: T)"), "{}", read(&path));
    assert_eq!(rask(&dir, &["check", "a.rk"]).code, 0);
}

/// The same with `-> T` written. Naming the block's `T` made the method
/// look generic, so it got no copies and lint said nothing called it (#2778).
#[test]
fn a_method_returning_the_blocks_parameter_gets_copies() {
    let dir = scratch();
    let path = file(&dir, "a.rk", r#"struct Stack<T> {
    items: Vec<T>
}

extend Stack<T> {
    func swap_in(mutate self, i, take x) -> T {
        return self.items.replace(i, x)
    }
}

func main() {
    mut t = Stack<i64>(items: Vec.new())
    t.items.push(1)
    let old = t.swap_in(0, 5)
    println("{old}")
}
"#);
    let r = rask(&dir, &["lint", "a.rk", "--rule", RULE, "--fix"]);
    assert_eq!(r.code, 0, "{}", r.out);
    assert!(r.out.contains("func swap_in(mutate self, i: i64, take x: T) -> T"), "the written `-> T` is shown as written:\n{}", r.out);
    assert!(read(&path).contains("func swap_in(mutate self, i: i64, take x: T) -> T {"), "{}", read(&path));
    assert_eq!(rask(&dir, &["check", "a.rk"]).code, 0);
}

#[test]
fn a_method_inferring_its_error_keeps_the_written_ok_type() {
    let dir = scratch();
    let path = file(&dir, "a.rk", r#"enum Bad {
    Oops
}

struct Stack<T> {
    items: Vec<T>
}

extend Stack<T> {
    func pick(self, i, take x) -> T or _ {
        if i > 5 {
            return Bad.Oops
        }
        return x
    }
}

func main() {
    let t = Stack<i64>(items: Vec.new())
    let a = t.pick(1, 4) catch e => -1
    println("{a}")
}
"#);
    let r = rask(&dir, &["lint", "a.rk", "--rule", RULE, "--fix"]);
    assert_eq!(r.code, 0, "{}", r.out);
    assert!(r.out.contains("func pick(self, i: i64, take x: T) -> T or Bad"), "the written `T` is shown as written:\n{}", r.out);
    assert!(read(&path).contains("func pick(self, i: i64, take x: T) -> T or Bad {"), "{}", read(&path));
    assert_eq!(rask(&dir, &["check", "a.rk"]).code, 0);
}

#[test]
fn fix_with_json_keeps_stdout_to_the_report() {
    let dir = scratch();
    file(&dir, "a.rk", "func greet(name) {\n    println(\"hi {name}\")\n}\n\nfunc main() {\n    greet(\"ada\")\n}\n");
    let out = Command::new(env!("CARGO_BIN_EXE_rask"))
        .args(["lint", "a.rk", "--rule", RULE, "--fix", "--format", "json"])
        .current_dir(&dir)
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.trim_start().starts_with('{'), "{stdout}");
    assert!(!stdout.contains("fixed"), "{stdout}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("fixed"));
}

#[test]
fn a_module_with_a_test_file_is_reported_once() {
    let dir = scratch();
    file(&dir, "calc.rk", "func twice(x) {\n    return x + x\n}\n\nfunc main() {\n    println(\"{twice(2)}\")\n}\n");
    file(&dir, "calc_test.rk", "test \"twice\" {\n    assert twice(3) == 6\n}\n");
    let r = rask(&dir, &["lint", ".", "--rule", RULE]);
    assert_eq!(r.out.matches("`twice` relies on an inferred signature").count(), 1, "{}", r.out);
}

#[test]
fn a_unit_that_doesnt_check_is_named_and_fails_strict() {
    let dir = scratch();
    file(&dir, "a.rk", "func main() {\n    let x: i32 = \"no\"\n}\n");
    let r = rask(&dir, &["lint", "a.rk", "--rule", RULE]);
    assert!(r.out.contains("1 unit(s) didn't check"), "{}", r.out);
    assert_eq!(r.code, 0, "{}", r.out);
    assert_eq!(rask(&dir, &["lint", "a.rk", "--rule", RULE, "--strict"]).code, 1);
}
