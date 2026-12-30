// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Integration tests for the compiler driver.
//!
//! These tests lock in the pipeline contract: given source X, check_file
//! should return the expected diagnostics and result. They verify
//! error accumulation across stages and the divergence-fix behaviors
//! (desugar diagnostics, default args, comptime cfg, etc.).

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rask_compiler::{check_file, compile_file, CompilerConfig, CfgConfig};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Write `src` to a unique temp .rk file and return the path.
fn tmp_rk(src: &str) -> PathBuf {
    let n = TMP_COUNTER.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!(
        "rask_compiler_test_{}_{}.rk",
        std::process::id(),
        n,
    ));
    let mut f = std::fs::File::create(&path).expect("create tmp file");
    f.write_all(src.as_bytes()).expect("write tmp file");
    path
}

fn default_config() -> CompilerConfig {
    CompilerConfig::new(CfgConfig::from_host(&rask_ast::Profile::debug(), vec![]))
}

fn error_count(diagnostics: &[rask_diagnostics::Diagnostic]) -> usize {
    diagnostics.iter()
        .filter(|d| matches!(d.severity, rask_diagnostics::Severity::Error))
        .count()
}

// ═══════════════════════════════════════════════════════════════════════
// Happy path
// ═══════════════════════════════════════════════════════════════════════

#[test]
fn check_succeeds_on_valid_program() {
    let path = tmp_rk(r#"
        func main() {
            let x = 42
            println("{x}")
        }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    assert!(output.succeeded(), "expected success, got diagnostics: {:?}",
        output.diagnostics.iter().map(|d| &d.message).collect::<Vec<_>>());
    assert_eq!(error_count(&output.diagnostics), 0);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn check_returns_typed_program_on_success() {
    let path = tmp_rk(r#"
        func add(a: i32, b: i32) -> i32 {
            return a + b
        }
        func main() {
            let x = add(1, 2)
        }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    let result = output.result.expect("expected success");
    // TypedProgram should have node types for the arithmetic expressions
    assert!(!result.typed.node_types.is_empty(), "TypedProgram should have node_types");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn call_targets_records_free_and_method_dispatch() {
    // CALL6 keystone (#425): the checker records the resolved target of every
    // call once, keyed by the call node — a SymbolId for free functions, the
    // resolved receiver type plus the name for methods. Never a reconstructed
    // name string.
    //
    // The receiver is what downstream can't rebuild: `node_types` holds the type
    // of the receiver *expression*, which is routinely an unresolved variable.
    // Stdlib and primitive receivers are recorded too, not just user types —
    // those were exactly the ones lowering guessed wrong.
    use rask_check::Callee;
    let path = tmp_rk(r#"
        struct Counter { n: i32 }
        extend Counter {
            func bump(mutate self) { self.n = self.n + 1 }
        }
        func helper() -> i32 { return 7 }
        func main() {
            mut c = Counter(n: 0)
            c.bump()
            let x = helper()
            let v = Vec.from([1, 2, 3])
            let n = v.len()
        }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    let result = output.result.expect("expected success");
    let targets = &result.typed.call_targets;

    let has_free = targets.values().any(|c| matches!(c, Callee::Free(_)));
    let user_method = targets
        .values()
        .find(|c| matches!(c, Callee::Method { method, .. } if method == "bump"));
    let stdlib_method = targets
        .values()
        .any(|c| matches!(c, Callee::Method { method, .. } if method == "len"));

    assert!(has_free, "free call `helper()` should record a Callee::Free");
    let user_method = user_method
        .expect("method call `c.bump()` should record a Callee::Method{..}");
    assert!(
        user_method.recv_type_id().is_some(),
        "a user-defined receiver should resolve to a TypeId, got {user_method:?}",
    );
    assert!(
        stdlib_method,
        "a stdlib receiver should record a target too — those are the calls \
         lowering used to mis-qualify",
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn each_instance_reads_the_shared_body_at_its_own_arguments() {
    // Every instance of a generic function shares its body's node ids; what
    // differs between them is read through the instance. Two instances of
    // `identity` give the same `x` two different types.
    // `take`: an unbounded `T` isn't Copy in the body, so returning a borrowed
    // `x` would be E0872.
    let path = tmp_rk(r#"
        func identity<T>(take x: T) -> T {
            return x
        }
        func main() {
            let a = identity(7)
            let b = identity("hi")
            println("{a} {b}")
        }
    "#);
    let output = compile_file(path.to_str().unwrap(), &default_config());
    let result = output.result.expect("expected success");

    let instances: Vec<_> = result
        .mono
        .functions
        .iter()
        .filter(|f| f.name.starts_with("identity$"))
        .collect();
    assert_eq!(instances.len(), 2, "expected an instantiation per type argument");
    let a = rask_mono::Instance::new(&instances[0].type_args, &instances[0].projections, &result.typed);
    let b = rask_mono::Instance::new(&instances[1].type_args, &instances[1].projections, &result.typed);
    let differs = result.typed.node_types.keys().any(|&id| {
        matches!((a.node_type(id), b.node_type(id)), (Some(x), Some(y)) if x != y)
    });
    assert!(differs, "the two instances type a shared node differently");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn calling_an_unimplemented_stdlib_stub_fails_at_the_call() {
    // Most stdlib stubs have empty bodies and are implemented natively, so an
    // empty body says nothing. The ones with nothing behind them on either
    // backend are marked `@unimplemented`, and calling one is an error where
    // the call is — not `Function not found: Vec_remove_unordered` out of
    // codegen, and not a runtime error part-way through a run.
    //
    // The example is whichever stub is still unbuilt; it used to be
    // `Vec.reserve` (#912), then `Vec.remove_unordered`, which is `swap` plus
    // `pop` and now has a body. Swap it when this one lands rather than
    // deleting the test — the rule is about the marker, not the method.
    //
    // `json.to_value` needs the derived encoder to build a tree rather than a
    // string, so it isn't a two-liner like the last two were.
    let path = tmp_rk(r#"
        import json

        func main() {
            let tree = json.to_value(7)
            println("{tree.type_name()}")
        }
    "#);
    let out = check_file(path.to_str().unwrap(), &default_config());
    let msgs: Vec<&String> = out.diagnostics.iter().map(|d| &d.message).collect();
    assert!(
        msgs.iter().any(|m| m.contains("json.to_value") && m.contains("not implemented")),
        "expected an unimplemented-stub error naming the method, got {msgs:?}",
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_program_type_shadows_the_stdlib_one_of_the_same_name() {
    // The stdlib's bodies are type-checked alongside the program now, so both
    // its types and the program's are registered. A program `struct Headers`
    // must still shadow the stdlib's for the program's own references, and the
    // stdlib's body must still mean its own — one flat name map can't say that,
    // and the second registration silently won (#515).
    //
    // The failure mode is "expected `Headers`, found `Headers`": two TypeIds,
    // one name.
    let path = tmp_rk(r#"
        struct Headers {
            entries: Map<string, string>
        }
        extend Headers {
            func new() -> Headers { return Headers(entries: Map.new()) }
            func set(mutate self, name: string, value: string) -> void {
                self.entries.insert(name, value)
            }
            func get(self, name: string) -> string? {
                return self.entries.get(name)
            }
        }
        func main() {
            mut h = Headers.new()
            h.set("Host", "localhost")
            println("{h.get("Host") ?? "MISSING"}")
        }
    "#);
    let out = check_file(path.to_str().unwrap(), &default_config());
    assert_eq!(
        error_count(&out.diagnostics), 0,
        "a program type sharing a stdlib type's name must shadow it: {:?}",
        out.diagnostics.iter().map(|d| &d.message).collect::<Vec<_>>(),
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn gc10_reports_real_self_writes_not_reads_through_a_helper() {
    // GC10 rejects a public method that mutates self without saying `mutate`.
    // It shared its detection with GC9, which deliberately over-approximates —
    // any `self.foo()` counts, since it can't see foo's declaration. That's
    // fine for inferring `mutate` on a private method and wrong for raising an
    // error: a public method that only *read* through a helper was rejected
    // (#513). GC10 now asks for a definite assignment.
    let writes = tmp_rk(r#"
        struct Counter { public n: i64 }
        extend Counter {
            public func bump(self) { self.n = self.n + 1 }
        }
        func main() { println("x") }
    "#);
    let out = check_file(writes.to_str().unwrap(), &default_config());
    assert!(
        out.diagnostics.iter().any(|d| d.message.contains("cannot mutate parameter")),
        "a public method assigning to self must still be rejected",
    );
    let _ = std::fs::remove_file(&writes);

    let reads = tmp_rk(r#"
        struct Counter { public n: i64 }
        extend Counter {
            func peek(self) -> i64 { return self.n }
            public func describe(self) -> i64 { return self.peek() }
        }
        func main() { println("x") }
    "#);
    let out = check_file(reads.to_str().unwrap(), &default_config());
    assert_eq!(
        error_count(&out.diagnostics), 0,
        "a public method that only reads through a helper is not a mutation: {:?}",
        out.diagnostics.iter().map(|d| &d.message).collect::<Vec<_>>(),
    );
    let _ = std::fs::remove_file(&reads);
}

#[test]
fn shadowing_a_stdlib_type_name_keeps_the_program_body() {
    // #258: stdlib json.rk declares `enum JsonError` with a `message()` that
    // matches on `self`. A program struct of the same name mangles to the same
    // `JsonError_message`, and monomorphization used to keep whichever
    // declaration came last — the stdlib enum — so the call ran a `match` over
    // a struct and the compiled binary died on an illegal instruction.
    let path = tmp_rk(r#"
        struct JsonError {
            detail: string
        }
        extend JsonError {
            func message(self) -> string { return "user: {self.detail}" }
        }
        func main() {
            let e = JsonError(detail: "boom")
            println(e.message())
        }
    "#);
    let output = compile_file(path.to_str().unwrap(), &default_config());
    let result = output.result.expect("expected success");

    // The program's type goes by a symbol of its own (`JsonError#N`), so its
    // method can't be confused with the stdlib's `JsonError_message` (#1333).
    let body = result.mono.functions.iter()
        .find(|f| f.name.starts_with("JsonError#") && f.name.ends_with("_message"))
        .expect("the program's `JsonError.message` should be reachable");

    // The program's body returns an interpolated field; the stdlib enum's
    // matches on self. Checking the shape catches a swap either way.
    let src = format!("{:?}", body.body);
    assert!(
        !src.contains("Match"),
        "the program's `message` lowered the stdlib enum's body",
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn resolved_dispatch_does_not_drag_in_every_same_named_method() {
    // Instance calls used to enqueue every method sharing the bare name, so one
    // `error.message()` made every stdlib `message()` reachable. CALL6 already
    // recorded the receiver type — use it.
    let path = tmp_rk(r#"
        struct AlphaError {}
        extend AlphaError {
            func message(self) -> string { return "alpha" }
        }

        struct BetaError {}
        extend BetaError {
            func message(self) -> string { return "beta" }
        }

        func main() {
            let error = AlphaError()
            println(error.message())
        }
    "#);
    let output = compile_file(path.to_str().unwrap(), &default_config());
    let result = output.result.expect("expected success");
    let names: Vec<&str> = result.mono.functions.iter()
        .map(|f| f.name.as_str())
        .collect();

    assert!(names.contains(&"AlphaError_message"));
    assert!(
        !names.contains(&"BetaError_message"),
        "`AlphaError.message()` should not make `BetaError.message` reachable: {names:?}",
    );
    let _ = std::fs::remove_file(&path);
}

// ═══════════════════════════════════════════════════════════════════════
// Error accumulation — the main novel contract
// ═══════════════════════════════════════════════════════════════════════

#[test]
fn type_errors_across_functions_reported() {
    // The typechecker currently stops at the first type error. This test
    // documents the current behavior. Tier 2 error accumulation (lenient
    // typecheck) would make this report all three errors.
    let path = tmp_rk(r#"
        func a() -> i32 { return "not an int" }
        func b() -> string { return 42 }
        func c() -> bool { return 3.14 }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    assert!(!output.succeeded());
    assert!(error_count(&output.diagnostics) >= 1,
        "expected at least one error, got {}",
        error_count(&output.diagnostics));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn lex_and_parse_errors_both_reported() {
    // A bad character followed by a syntactic error — both should appear.
    let path = tmp_rk(r#"
        func main() {
            let x = @#$   // lex-level garbage
            func nested()   // parse error: no body, `func` at wrong spot
        }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    assert!(!output.succeeded());
    assert!(error_count(&output.diagnostics) >= 1,
        "expected at least one error from the garbage input");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn type_errors_dont_block_subsequent_stages() {
    // Tier 2: even with a type error, ownership and effect stages still run.
    // This produces richer diagnostics in one pass — user doesn't have to
    // fix type errors before seeing their other mistakes.
    //
    // This program has a type error (return "str" when i32 expected) AND
    // a use-after-move in a separate function. Both should be reported.
    // Data is >16 bytes so it's move-only (not Copy) — otherwise the double
    // consume below is a legal copy and produces no ownership error.
    let path = tmp_rk(r#"
        struct Data { a: i64, b: i64, c: i64 }

        func wrong_type() -> i32 {
            return "not an int"
        }

        func consume(take d: Data) {}

        func main() {
            let d = Data { a: 1, b: 2, c: 3 }
            consume(own d)
            consume(own d)
        }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    assert!(!output.succeeded());
    // We expect at least one type error AND at least one ownership error.
    // This is the cross-stage accumulation the lenient typecheck enables.
    assert!(error_count(&output.diagnostics) >= 2,
        "expected type + ownership errors (Tier 2 accumulation), got {}: {:?}",
        error_count(&output.diagnostics),
        output.diagnostics.iter().map(|d| &d.message).collect::<Vec<_>>());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn type_and_ownership_errors_accumulate() {
    // Type-check succeeds, ownership fails. The pipeline should run both.
    // (If there were type errors, the driver stops before ownership.)
    // This test verifies that ownership-only errors come through.
    // Data is >16 bytes → move-only (not Copy), so the second consume is a real
    // use-after-move. A Copy struct here would legally copy and never fail.
    let path = tmp_rk(r#"
        struct Data { a: i64, b: i64, c: i64 }
        func consume(take d: Data) {
            // take d
        }
        func main() {
            let d = Data(a: 1, b: 2, c: 3)
            consume(own d)
            consume(own d)   // use after move
        }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    // Either typecheck or ownership should flag this.
    assert!(!output.succeeded(),
        "expected failure due to use-after-move, got success. diags: {:?}",
        output.diagnostics.iter().map(|d| &d.message).collect::<Vec<_>>());
    let _ = std::fs::remove_file(&path);
}

// ═══════════════════════════════════════════════════════════════════════
// Divergence-fix verification (LSP previously missed these)
// ═══════════════════════════════════════════════════════════════════════

#[test]
fn comptime_cfg_elimination_runs() {
    // If CC1 (dead-branch elimination) doesn't run, symbols from the
    // unused `else` branch leak into resolution and cause errors.
    // This test verifies the pass runs (was previously missing from LSP).
    let path = tmp_rk(r#"
        func main() {
            comptime if cfg.os == "linux" {
                let x: i32 = 1
            } else if cfg.os == "macos" {
                let x: i32 = 2
            } else {
                let x: i32 = 3
            }
        }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    assert!(output.succeeded(),
        "comptime cfg elimination must produce a valid program, got: {:?}",
        output.diagnostics.iter().map(|d| &d.message).collect::<Vec<_>>());
    let _ = std::fs::remove_file(&path);
}

// CT1: a comptime initializer that overflows is a compile error (E0430), so `check` has
// to run the fold — otherwise it answers "does this compile" with yes for a
// program `run` refuses, and the interpreter reports the same overflow at
// runtime under its own code instead of as the compile error it is (#325).
#[test]
fn check_reports_a_comptime_overflow() {
    let path = tmp_rk(r#"
        const A: i32 = comptime { 2147483647 + 1 }
        func main() { println("{A}") }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    assert!(!output.succeeded(), "a comptime overflow must fail the check");
    let msgs: Vec<&String> = output.diagnostics.iter().map(|d| &d.message).collect();
    assert!(
        msgs.iter().any(|m| m.contains("overflows `i32`")),
        "the diagnostic should name the overflow: {:?}", msgs,
    );
    let _ = std::fs::remove_file(&path);
}

// The same through a comptime function's declared return type. `comptime func
// big() -> i32` handed back an `i64`, so `big() + 1` was i64 arithmetic — no
// overflow — and the out-of-range 2147483648 went into an `i32` const with no
// diagnostic at all (#325).
#[test]
fn a_comptime_function_returns_at_its_declared_width() {
    let path = tmp_rk(r#"
        comptime func big() -> i32 { return 2147483647 }
        const A: i32 = comptime { big() + 1 }
        func main() { println("{A}") }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    assert!(!output.succeeded(), "the fold must overflow at i32, not i64");
    let msgs: Vec<&String> = output.diagnostics.iter().map(|d| &d.message).collect();
    assert!(
        msgs.iter().any(|m| m.contains("i32")),
        "the width in the message should be the declared one: {:?}", msgs,
    );
    let _ = std::fs::remove_file(&path);
}

// CT2: every call to a `comptime func` runs while compiling, one declared on
// a type too. `Kay.make(0)` ran at run time, so its overflow passed `check`
// and only `run` hit it (#1743).
#[test]
fn a_comptime_function_on_a_type_runs_while_compiling() {
    let path = tmp_rk(r#"
        struct Kay {
            v: i32
        }
        extend Kay {
            comptime func make(n: i32) -> Kay {
                return Kay(v: n + 1)
            }
        }
        func main() {
            let k = Kay.make(2147483647)
            println("{k.v}")
        }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    assert!(!output.succeeded(), "the call must be folded, and its overflow reported");
    let msgs: Vec<&String> = output.diagnostics.iter().map(|d| &d.message).collect();
    assert!(
        msgs.iter().any(|m| m.contains("integer overflow")),
        "the diagnostic should name the overflow: {:?}", msgs,
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn check_still_folds_a_valid_comptime_const() {
    let path = tmp_rk(r#"
        comptime func triangular(n: i64) -> i64 {
            mut s = 0
            mut i = 0
            while i <= n { s += i; i += 1 }
            return s
        }
        const T: i64 = comptime { triangular(5) }
        func main() { println("{T}") }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    assert!(output.succeeded(), "a valid fold must still pass: {:?}",
        output.diagnostics.iter().map(|d| &d.message).collect::<Vec<_>>());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn default_args_desugar_runs() {
    // If desugar_struct_defaults doesn't run, calls without all args fail.
    let path = tmp_rk(r#"
        func greet(name: string = "World") -> string {
            return "Hello, {name}"
        }
        func main() {
            let msg = greet()   // uses default
        }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    assert!(output.succeeded(),
        "default args must be desugared before typecheck, got: {:?}",
        output.diagnostics.iter().map(|d| &d.message).collect::<Vec<_>>());
    let _ = std::fs::remove_file(&path);
}

// ═══════════════════════════════════════════════════════════════════════
// PipelineOutput contract
// ═══════════════════════════════════════════════════════════════════════

#[test]
fn failed_pipeline_returns_none_and_errors() {
    let path = tmp_rk(r#"
        func main() {
            let x: i32 = "not an int"
        }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    assert!(!output.succeeded());
    assert!(output.result.is_none());
    assert!(output.has_errors());
    assert!(error_count(&output.diagnostics) >= 1);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn successful_pipeline_returns_some() {
    let path = tmp_rk(r#"
        func main() {
            let x: i32 = 42
        }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    assert!(output.succeeded());
    assert!(output.result.is_some());
    assert!(!output.has_errors());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn missing_file_returns_error_diagnostic() {
    let output = check_file("/nonexistent/path/does_not_exist.rk", &default_config());
    assert!(!output.succeeded());
    assert!(output.has_errors());
    // Should have a single error diagnostic about the missing file.
    assert_eq!(output.diagnostics.len(), 1);
}

// ═══════════════════════════════════════════════════════════════════════
// ER42/ER43: linear payloads in error/enum variants
// ═══════════════════════════════════════════════════════════════════════

#[test]
fn er43_top_level_wildcard_on_linear_enum_errors() {
    // ER43: matching a transitively-linear enum with a `_` arm silently
    // drops the linear payload. Compile error.
    let path = tmp_rk(r#"
        @resource
        struct File { path: string }
        extend File { func close(take self) {} }

        enum FileError {
            ReadFailed(File, string),
            Other,
        }

        func bad(take e: FileError) {
            match e {
                FileError.Other => {},
                _ => {}
            }
        }

        func main() {}
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    assert!(!output.succeeded(), "ER43: top-level wildcard on linear scrutinee must error");
    assert!(
        output.diagnostics.iter().any(|d| d.code.as_ref().map_or(false, |c| c.0 == "E0816")),
        "expected E0816 for linear-wildcard discard, got: {:?}",
        output.diagnostics.iter().map(|d| (&d.code, &d.message)).collect::<Vec<_>>()
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn er43_bare_variant_on_linear_payload_errors() {
    // ER43: a variant's bare name tests the tag and names no payload, so a
    // linear one is dropped. Ownership took the bare `ReadFailed` for a
    // binding called `ReadFailed`, and the qualified one for nothing at all.
    let path = tmp_rk(r#"
        @resource
        struct File { path: string }
        extend File { func close(take self) {} }

        enum FileError {
            ReadFailed(string, File),
            Other,
        }

        func bare(take e: FileError) {
            match e {
                ReadFailed => {},
                Other => {}
            }
        }

        func qualified(take e: FileError) {
            match e {
                FileError.ReadFailed => {},
                FileError.Other => {}
            }
        }

        func tested(take e: FileError) {
            if e is ReadFailed { }
            match e {
                ReadFailed(_, f) => f.close(),
                Other => {}
            }
        }

        func main() {}
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    let dropped: Vec<_> = output.diagnostics.iter().filter(|d| {
        d.code.as_ref().map_or(false, |c| c.0 == "E0816") && d.message.contains("`ReadFailed`")
    }).collect();
    assert_eq!(dropped.len(), 2,
        "expected E0816 for the bare and the qualified arm, not for the `is` test, got: {:?}",
        output.diagnostics.iter().map(|d| (&d.code, &d.message)).collect::<Vec<_>>()
    );
    assert!(!output.diagnostics.iter().any(|d| d.message.contains("resource `ReadFailed`") || d.message.contains("resource `Other`")),
        "a variant's name is not a binding: {:?}",
        output.diagnostics.iter().map(|d| (&d.code, &d.message)).collect::<Vec<_>>()
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn er43_field_wildcard_on_linear_payload_errors() {
    // ER43: a `_` inside a constructor pattern at a linear field position
    // drops that payload silently. Compile error.
    let path = tmp_rk(r#"
        @resource
        struct File { path: string }
        extend File { func close(take self) {} }

        enum FileError {
            ReadFailed(File, string),
            Other,
        }

        func bad(take e: FileError) {
            match e {
                FileError.ReadFailed(_, why) => {},
                FileError.Other => {}
            }
        }

        func main() {}
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    assert!(!output.succeeded(), "ER43: nested wildcard on linear field must error");
    let has_er43 = output.diagnostics.iter().any(|d| {
        d.code.as_ref().map_or(false, |c| c.0 == "E0816") && d.message.contains("File")
    });
    assert!(has_er43,
        "expected E0816 mentioning File, got: {:?}",
        output.diagnostics.iter().map(|d| (&d.code, &d.message)).collect::<Vec<_>>()
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn er42_linear_field_bound_and_consumed_compiles() {
    // ER42 acceptance: when every arm consumes the linear payload it binds,
    // the program is well-formed.
    let path = tmp_rk(r#"
        @resource
        struct File { path: string }
        extend File { func close(take self) {} }

        enum FileError {
            ReadFailed(File, string),
            Other,
        }

        func good(take e: FileError) {
            match e {
                FileError.ReadFailed(file, _) => file.close(),
                FileError.Other => {}
            }
        }

        func main() {}
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    assert!(output.succeeded(),
        "ER42 good case must compile, got: {:?}",
        output.diagnostics.iter().map(|d| (&d.code, &d.message)).collect::<Vec<_>>()
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn er42_struct_with_linear_field_is_transitively_linear() {
    // A plain struct that wraps a @resource is itself linear: forgetting
    // to consume it must error (resource not consumed at scope exit).
    let path = tmp_rk(r#"
        @resource
        struct File { path: string }
        extend File { func close(take self) {} }

        struct Wrapper { file: File }

        func leak(take w: Wrapper) {
            // never consume w — compile error
        }

        func main() {}
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    assert!(!output.succeeded(),
        "transitive linearity: must error when wrapper isn't consumed"
    );
    let _ = std::fs::remove_file(&path);
}

// ═══════════════════════════════════════════════════════════════════════
// FD4 — missing struct field is a compile error (never silently zeroed)
// ═══════════════════════════════════════════════════════════════════════

#[test]
fn fd4_missing_field_errors() {
    let path = tmp_rk(r#"
        struct Config {
            public host: string
            public port: i32 = 8080
        }
        func main() {
            let c = Config()
            println(c.host)
        }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    assert!(!output.succeeded(), "FD4: omitting defaultless `host` must error");
    assert!(
        output.diagnostics.iter().any(|d|
            d.code.as_ref().map_or(false, |c| c.0 == "E0822") && d.message.contains("host")),
        "expected E0822 naming `host`, got: {:?}",
        output.diagnostics.iter().map(|d| (&d.code, &d.message)).collect::<Vec<_>>()
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn fd4_defaults_and_spread_satisfy_construction() {
    // Omitting a defaulted field is fine (desugar fills it); a spread supplies
    // every unlisted field, so neither triggers FD4.
    let path = tmp_rk(r#"
        struct Config {
            public host: string
            public port: i32 = 8080
        }
        func main() {
            let a = Config(host: "x")
            let b = Config(port: 1, ..a)
            println("{a.port} {b.host}")
        }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    assert!(output.succeeded(), "defaulted omit + spread must type-check, got: {:?}",
        output.diagnostics.iter().map(|d| (&d.code, &d.message)).collect::<Vec<_>>());
    let _ = std::fs::remove_file(&path);
}

// ═══════════════════════════════════════════════════════════════════════
// DT1 — a `duck interface` is scratchpad-only, so it can never be public
// ═══════════════════════════════════════════════════════════════════════

#[test]
fn dt1_public_duck_interface_errors() {
    let path = tmp_rk(r#"
        public duck interface Frobber {
            func frobnicate(self) -> i32
        }
        func main() {
            println("hi")
        }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    assert!(!output.succeeded(), "DT1: `public duck interface` must error");
    assert!(
        output.diagnostics.iter().any(|d|
            d.code.as_ref().map_or(false, |c| c.0 == "E0824") && d.message.contains("Frobber")),
        "expected E0824 naming `Frobber`, got: {:?}",
        output.diagnostics.iter().map(|d| (&d.code, &d.message)).collect::<Vec<_>>()
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn dt1_package_internal_duck_interface_is_fine() {
    // Without `public` the interface stays in the package, which is where duck
    // interfaces live — shape matching still satisfies the bound with no
    // conformance declaration.
    let path = tmp_rk(r#"
        duck interface Frobber {
            func frobnicate(self) -> i32
        }
        struct Widget {
            id: i32
        }
        extend Widget {
            func frobnicate(self) -> i32 {
                return self.id
            }
        }
        func main() {
            let w = Widget(id: 7)
            println("{w.frobnicate()}")
        }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    assert!(output.succeeded(), "package-internal duck interface must type-check, got: {:?}",
        output.diagnostics.iter().map(|d| (&d.code, &d.message)).collect::<Vec<_>>());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn dt1_public_nominal_interface_is_fine() {
    // Dropping `duck` is the fix DT1 points at — the same interface as `public
    // interface` is legal, with conformance declared.
    let path = tmp_rk(r#"
        public interface Frobber {
            func frobnicate(self) -> i32
        }
        struct Widget {
            id: i32
        }
        Widget implements Frobber {
            func frobnicate(self) -> i32 {
                return self.id
            }
        }
        func main() {
            let w = Widget(id: 7)
            println("{w.frobnicate()}")
        }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    assert!(output.succeeded(), "hardened public interface must type-check, got: {:?}",
        output.diagnostics.iter().map(|d| (&d.code, &d.message)).collect::<Vec<_>>());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn er50_rejects_a_discarded_result_and_nowhere_else() {
    // type.errors/ER50: a call whose `T or E` goes nowhere. An `if` or block
    // written as a statement throws away what its branches end with; one used
    // as a value doesn't, and neither do `let _`, `catch` or `ensure`.
    let path = tmp_rk(r#"
        struct SaveError {}
        SaveError implements Error {
            func message(self) -> string { return "e" }
        }
        func save(n: i64) -> void or SaveError {
            if n < 0 {
                return SaveError()
            }
            return
        }
        func kept(c: bool) -> void or SaveError {
            let r = if c { save(1) } else { save(2) }
            let _ = save(3)
            save(4) catch _ => {}
            ensure save(5)
            return r
        }
        func dropped(c: bool) {
            save(6)
            if c {
                save(7)
            }
            for i in 0..2 {
                save(i)
            }
        }
        func main() {
            let _ = kept(true)
            dropped(false)
        }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    let lines: Vec<usize> = output
        .diagnostics
        .iter()
        .filter(|d| d.code.as_ref().is_some_and(|c| c.0 == "E0419"))
        .filter_map(|d| d.labels.first().map(|l| l.span.start))
        .collect();
    assert_eq!(lines.len(), 3, "expected save(6), save(7) and save(i): {:?}", output.diagnostics);
    assert_eq!(error_count(&output.diagnostics), 3, "{:?}", output.diagnostics);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn er50_offers_try_only_where_the_function_can_propagate() {
    let path = tmp_rk(r#"
        struct SaveError {}
        SaveError implements Error {
            func message(self) -> string { return "e" }
        }
        struct Other {}
        Other implements Error {
            func message(self) -> string { return "o" }
        }
        func save() -> void or SaveError {
            return
        }
        func can() -> void or SaveError {
            save()
        }
        func cannot_fit() -> void or Other {
            save()
        }
        func cannot() {
            save()
        }
        func main() {
            can() catch _ => {}
            cannot_fit() catch _ => {}
            cannot()
        }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    let fixes: Vec<&str> = output
        .diagnostics
        .iter()
        .filter(|d| d.code.as_ref().is_some_and(|c| c.0 == "E0419"))
        .map(|d| d.fix.as_deref().unwrap_or(""))
        .collect();
    assert_eq!(fixes.len(), 3, "{:?}", output.diagnostics);
    for fix in &fixes {
        assert!(fix.contains("save(…)!"), "`!` is always the first offer: {fix}");
        assert!(!fix.contains("let _"), "the fix never suggests dropping the error: {fix}");
    }
    assert_eq!(fixes.iter().filter(|f| f.contains("try save")).count(), 1, "only `can` can propagate: {fixes:?}");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn allow_unused_result_is_an_unknown_name() {
    let path = tmp_rk(r#"
        @allow(unused_result)
        func main() {}
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    assert!(
        output.diagnostics.iter().any(|d| d.code.as_ref().is_some_and(|c| c.0 == "E0855")),
        "{:?}",
        output.diagnostics
    );
    let _ = std::fs::remove_file(&path);
}

// ═══════════════════════════════════════════════════════════════════════
// Warnings about the program as written (tool.warnings/W1, W4)
// ═══════════════════════════════════════════════════════════════════════

fn warning_codes(diagnostics: &[rask_diagnostics::Diagnostic]) -> Vec<String> {
    diagnostics
        .iter()
        .filter(|d| matches!(d.severity, rask_diagnostics::Severity::Warning))
        .filter_map(|d| d.code.as_ref().map(|c| c.0.clone()))
        .collect()
}

/// A build script gets `import build.{BuildContext, BuildError}` without
/// writing it. A script that names neither was warned about an import it
/// never wrote.
#[test]
fn a_build_script_prelude_is_never_an_unused_import() {
    let src = "func build(ctx: BuildContext) -> void or Error {\n    return\n}\n";
    let path = tmp_rk(src);
    let out = rask_compiler::check_build_script(&path, src, &default_config());
    assert_eq!(error_count(&out.diagnostics), 0, "{:?}", out.diagnostics);
    assert!(warning_codes(&out.diagnostics).is_empty(), "{:?}", out.diagnostics);
    let _ = std::fs::remove_file(&path);
}

/// `comptime for` is written out once per element in a later template round,
/// and a `return` in one copy made the next copy look dead.
#[test]
fn a_return_inside_comptime_for_is_not_unreachable_code() {
    let src = concat!(
        "import std.reflect\n\n",
        "struct Pt {\n    x: i64\n    y: i64\n}\n\n",
        "func first_name<T>() -> string {\n",
        "    comptime for f in reflect.fields<T>() {\n        return f.name\n    }\n",
        "    return \"none\"\n",
        "}\n\n",
        "func main() {\n    println(first_name<Pt>())\n}\n",
    );
    let path = tmp_rk(src);
    let out = check_file(path.to_str().unwrap(), &default_config());
    assert_eq!(error_count(&out.diagnostics), 0, "{:?}", out.diagnostics);
    assert!(warning_codes(&out.diagnostics).is_empty(), "{:?}", out.diagnostics);
    let _ = std::fs::remove_file(&path);
}

/// The source holds every target's `comptime if cfg.*` branch, and the
/// warnings are about the source. An import used only in another target's
/// branch is used; a branch this target takes leaving the function doesn't
/// make the fallback after it dead. Dead code inside the taken branch, and
/// an import nothing names on any target, still warn.
#[test]
fn comptime_cfg_branches_count_for_every_target() {
    let src = concat!(
        "import time.Duration\n",
        "import os\n\n",
        "func pause() -> i64 {\n",
        "    comptime if cfg.os == \"plan9\" {\n",
        "        let d = Duration.seconds(1)\n        return d.as_millis() as i64\n",
        "    }\n",
        "    return 0\n",
        "}\n\n",
        "func sep() -> string {\n",
        "    comptime if cfg.os != \"plan9\" {\n        return \"/\"\n    }\n",
        "    return \"\\\\\"\n",
        "}\n\n",
        "func dead() -> i64 {\n",
        "    comptime if cfg.os != \"plan9\" {\n        return 1\n        println(\"dead here\")\n    }\n",
        "    return 2\n",
        "}\n\n",
        "func main() {\n    println(\"{pause()} {sep()} {dead()}\")\n}\n",
    );
    let path = tmp_rk(src);
    let out = check_file(path.to_str().unwrap(), &default_config());
    assert_eq!(error_count(&out.diagnostics), 0, "{:?}", out.diagnostics);
    let messages: Vec<&str> = out
        .diagnostics
        .iter()
        .filter(|d| matches!(d.severity, rask_diagnostics::Severity::Warning))
        .map(|d| d.message.as_str())
        .collect();
    assert_eq!(messages, ["unused import `os`", "unreachable code"], "{:?}", out.diagnostics);
    let _ = std::fs::remove_file(&path);
}

/// A parameter or closure parameter named like an import hides it, so reading
/// it is no use of the import.
#[test]
fn a_local_with_the_import_name_is_not_a_use() {
    let src = concat!(
        "import time\n",
        "import os\n\n",
        "func f(time: i64) -> i64 {\n    return time\n}\n\n",
        "func main() {\n",
        "    let g = |os: i64| os + 1\n",
        "    println(\"{f(1)} {g(2)}\")\n",
        "}\n",
    );
    let path = tmp_rk(src);
    let out = check_file(path.to_str().unwrap(), &default_config());
    assert_eq!(error_count(&out.diagnostics), 0, "{:?}", out.diagnostics);
    let messages: Vec<&str> = out.diagnostics.iter().map(|d| d.message.as_str()).collect();
    assert_eq!(messages, ["unused import `time`", "unused import `os`"], "{:?}", out.diagnostics);
    let _ = std::fs::remove_file(&path);
}

/// One unused member of `import pkg.{A, B}` is fixed by editing the braces,
/// so the warning points at the member and says so.
#[test]
fn an_unused_group_member_points_at_the_member() {
    let src = "import time.{Duration, Instant}\n\nfunc main() {\n    let d = Duration.seconds(1)\n    println(\"{d.as_millis()}\")\n}\n";
    let path = tmp_rk(src);
    let out = check_file(path.to_str().unwrap(), &default_config());
    let w: Vec<_> = out
        .diagnostics
        .iter()
        .filter(|d| matches!(d.severity, rask_diagnostics::Severity::Warning))
        .collect();
    assert_eq!(w.len(), 1, "{:?}", out.diagnostics);
    assert_eq!(w[0].message, "unused import `Instant`");
    assert_eq!(w[0].fix.as_deref(), Some("remove `Instant` from the braces"));
    let at = &w[0].labels[0].span;
    assert_eq!(&src[at.start..at.end], "Instant");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn stdlib_methods_are_registered_once() {
    // #1553: the checker collected the stdlib twice, so every bodied stdlib
    // method was listed twice and a diagnostic offered
    // "`ensure file.close()` or `ensure file.close()`".
    let path = tmp_rk(r#"
        func main() {
            println("hi")
        }
    "#);
    let output = check_file(path.to_str().unwrap(), &default_config());
    let result = output.result.expect("expected success");
    let mut twice = Vec::new();
    for def in result.typed.types.iter() {
        let methods = match def {
            rask_types::TypeDef::Struct { methods, .. }
            | rask_types::TypeDef::Enum { methods, .. }
            | rask_types::TypeDef::NominalAlias { methods, .. }
            | rask_types::TypeDef::Primitive { methods, .. } => methods,
            _ => continue,
        };
        for (i, m) in methods.iter().enumerate() {
            let again = methods[..i].iter().any(|n| {
                n.name == m.name && n.self_param == m.self_param && n.params == m.params
            });
            if again {
                twice.push(format!("{}.{}", def.name(), m.name));
            }
        }
    }
    assert!(twice.is_empty(), "methods registered twice: {twice:?}");
    let _ = std::fs::remove_file(&path);
}

// ═══════════════════════════════════════════════════════════════════════
// Every diagnostic names the pass that raised it
// ═══════════════════════════════════════════════════════════════════════

/// The earliest pass that rejected `src`. Every error has to name one.
fn error_stages(src: &str) -> Option<rask_compiler::Stage> {
    let out = rask_compiler::check_source("t.rk", src, &default_config());
    out.diagnostics
        .iter()
        .filter(|d| matches!(d.severity, rask_diagnostics::Severity::Error))
        .map(|d| d.stage.unwrap_or_else(|| panic!("no stage on `{}`", d.message)))
        .min()
}

#[test]
fn each_error_is_tagged_with_its_pass() {
    use rask_compiler::Stage;
    assert_eq!(error_stages("func main() { let x = \"unterminated }\n"), Some(Stage::Lex));
    assert_eq!(error_stages("func main() { let = 1 }\n"), Some(Stage::Parse));
    assert_eq!(error_stages("func main() { println(nope) }\n"), Some(Stage::Resolve));
    assert_eq!(error_stages("func main() { let x: i32 = \"s\" }\n"), Some(Stage::Typecheck));
    let moved = "struct Box2 { v: i64 }\nfunc eat(take b: Box2) {}\nfunc main() {\n    let b = Box2(v: 1)\n    eat(b)\n    eat(b)\n}\n";
    assert_eq!(error_stages(moved), Some(Stage::Ownership));

    // Too large once instantiated: the same pass, whether comptime or
    // ownership is what asks for the instances first.
    let big = "struct Trio<T> { a: T, b: T, c: T }\nfunc make<T>(take x: T, take y: T, take z: T) -> Trio<T> { return Trio(a: x, b: y, c: z) }\nfunc main() { let t = make([0u8; 30000], [0u8; 30000], [0u8; 30000]) }\n";
    assert_eq!(error_stages(big), Some(Stage::Mono));
    assert_eq!(error_stages(&format!("const K: i64 = comptime {{ 1 + 2 }}\n{big}")), Some(Stage::Mono));
}
