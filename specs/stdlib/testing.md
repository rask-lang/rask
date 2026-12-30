<!-- id: std.testing -->
<!-- status: decided -->
<!-- summary: Test blocks, assertions, table-driven tests, benchmarks, parallel execution -->

# Testing

Built-in test framework with `test` blocks, `@test` functions, assertions, parallel execution, and benchmarks.

## Test Declaration

| Rule | Description |
|------|-------------|
| **T1: Test blocks** | `test "name" { body }` — standalone, not exported, stripped in release builds before anything resolves, along with imports that only a test used. That is also what makes `[dev-dependencies]` mean something: with the tests gone, a release build has no honest reason to reach a dev dependency (`struct.build/D4a`) |
| **T1a: Unique names** | Two tests, or two benchmarks, in one file can't share a name. The name is how a test is picked: `-f`, the report, and sim's replay line all go by it |
| **T2: @test functions** | `@test` on a function makes it both a test and a callable function |
| **T3: Location** | Tests may appear inline in any `.rk` file or in separate `*_test.rk` files. `foo_test.rk` beside `foo.rk` is that module's companion and compiles with it, package or no package |
| **T4: Private access** | Inline and same-package `*_test.rk` tests can access private members; external test files see `public` only |

```rask
test "addition works" {
    assert 1 + 1 == 2
}
```

<!-- test: skip -->
```rask
@test
func config_defaults_are_valid() -> bool {
    let cfg = Config.defaults()
    assert cfg.port > 0
    return cfg.is_valid()
}
```

## Assertions

| Rule | Description |
|------|-------------|
| **A1: assert** | `assert expr` — test stops immediately on failure |
| **A2: check** | `check expr` — test continues, marked failed |
| **A3: Messages** | Both accept optional message: `assert expr, "message"` |
| **A5: Operands in the message** | A failed comparison names both sides — `assertion failed: 2 == 3 (left: 2, right: 3)`. Scalars print as `println` shows them, strings quoted. Everything else (a Vec, a struct, an optional, a tuple) prints in `{:debug}` form, which every type has (`std.fmt/G2`): `assertion failed: [1, 2] == [1, 3] (left: [1, 2], right: [1, 3])`. Both backends print the same text |

There is no `assert_eq`. A comparison is `==`, and `assert` reports the operands
itself:

```
assert count == 3
// assertion failed: 2 == 3 (left: 2, right: 3)
```

`assert_eq(got, expected)` was A4 until it was deleted. Two positional arguments
that mean different things, told apart only by remembering which is which, is
the kind of API this stdlib is supposed to avoid (`std.stdlib/api-design`) — and
the only thing it added over `==` was the failure message, which `assert` now
carries.

```rask
test "multiple checks" {
    check 1 + 1 == 2
    check 2 + 2 == 4
    assert initialized()
}
```

## Table-Driven Tests

| Rule | Description |
|------|-------------|
| **T5: Tuple iteration** | Loop over tuple arrays for table-driven tests |

```rask
test "add cases" {
    for (a, b, expected) in [(1,2,3), (0,0,0), (-1,1,0)] {
        check add(a, b) == expected
    }
}
```

## Test Execution

| Rule | Description |
|------|-------------|
| **T6: Isolation** | Each test gets its own locals and its own failure. One test's `assert` failing doesn't stop the next, and nothing a test binds is visible to another. Process-global state is not reset between tests: a module-level `Shared` written by one is read by the next, the same way it would be by any other code in the process. Sim mode is the exception: each test runs in a fresh process there (`sim/I7`) |
| **T7: Parallel** | Tests run in parallel by default; opt-out with `--sequential`. *Not built — tests run sequentially, and `--sequential` isn't a flag until it means something* |
| **T8: Seeded random** | Random uses per-test seed; reproduce with `--seed X`. *Not built, same as T7* |
| **T9: Cleanup** | Tests use `ensure` for cleanup (same semantics as regular code) |
| **T20: `try` propagates to the runner** | A test block is the error branch: `try` on a failing step ends that test as a failure, naming it and reporting the error, and later tests still run. Fallible setup needs no handler — use `catch` when you want to *test* the failure rather than be stopped by it |

<!-- test: skip -->
```rask
test "file processing" {
    mut file = try fs.open("test.txt")
    ensure file.close()
    assert file.read() == "expected"
}
```

A `try` that does propagate reads like any other failed test:

```
✗ file processing
    main.rk:2: try propagated an error out of a test block
✓ the next test still runs
```

This rule used to say the opposite — bare `try` was an `ER47` compile error,
on the grounds that a test block had nowhere to propagate to, so the failure
would be uninformative ("an assertion that swallows the error reports
'assertion failed' and nothing else"). [#1057](https://github.com/rask-lang/rask/pull/1057)
gave it somewhere to go and made the message say what happened, which retired
the argument. The `catch` spelling above cost four lines per fallible step and
a hand-written message at each one.

## Concurrency in Tests

Tests are application code. `conc.async/C6` says application code opens the runtime — so a test that spawns opens the block itself, exactly like `main` does. No harness-provided runtime, no annotation, no magic.

| Rule | Description |
|------|-------------|
| **T17: Tests open their own runtime** | A test whose body reaches `spawn` (directly or transitively) contains a `using Multitasking { }` block. Forgetting it is the standard compile error: `conc.async/CC2` at the call, naming the function that spawns, or `CC1` at the `spawn` itself when the test body spawns directly — a test block is a root, so there is no caller to blame. The ceremony is one line, and the error teaches it |
| **T18: Runner respects C1** | At most one runtime per process (`conc.async/C1`), so the runner never executes two runtime-holding tests concurrently in-process: tests containing a `using Multitasking` block are serialized with respect to each other, while runtime-free tests keep running in parallel around them (T7). The runner knows which tests qualify lexically — no new analysis |
| **T19: Drain bounds the test** | Block exit waits for the test's tasks (`conc.async/C4`), so a leaked or hung task fails *that* test by timeout, under that test's name — it can't pollute later tests. Same rule for `using ThreadPool` |

<!-- test: skip -->
```rask
test "concurrent fetch joins all workers" {
    using Multitasking {
        let ha = spawn { fetch(url_a) }
        let hb = spawn { fetch(url_b) }
        let a = try ha.join()
        let b = try hb.join()
        assert a? && b?
    }
}
```

## Subtests

There are none. `test` blocks don't nest — a `test` inside a `test` is a parse
error, and grouping is what the name is for: `test "parser — numbers"` and
`test "parser — invalid"` sort together, filter together under `-f parser`, and
each fails on its own.

T10 said they nested and printed `PASS: parent > child`. Nothing ever built it,
nothing in the tree wanted it, and it would need its own reporting, its own
filtering and its own answer to what a failed parent means for its children —
for grouping a naming convention already gives.

## Comptime Tests

| Rule | Description |
|------|-------------|
| **T11: Comptime** | `comptime test` runs during compilation; failure is a compile error |
| **T11a: Not run twice** | A `comptime test` doesn't reach either backend's runner. It ran at compile time; `rask test` reports the result it already has |

Everything the body needs has to be reachable from the comptime subset
(`ctrl.comptime/CT6`–`CT8`). A test that can't be evaluated there is the same
compile error as one that fails — the compiler has no files, no sockets and no
scheduler to lend it.

<!-- test: compile -->
```rask
comptime func factorial(n: i64) -> i64 {
    if n <= 1 { return 1 }
    return n * factorial(n - 1)
}

comptime test "factorial" {
    assert factorial(5) == 120
}
```

## Skipping and Expected Failures

| Rule | Description |
|------|-------------|
| **T12: Skip** | `skip("reason")` skips the rest of the test |
| **T13: Expected failure** | `expect_fail()` inverts pass/fail — passing is a failure |

<!-- surface -->
```rask
@noreturn
func skip(reason: string)
func expect_fail()
```

<!-- test: skip -->
```rask
test "platform specific" {
    if !platform.is_linux() { skip("linux only") }
}

test "known issue #123" {
    expect_fail()
    assert buggy_function() == correct
}
```

## Expected Text

A parse tree, a formatted message or a diagnostic is easy to check and hard to type out before the code runs. `expect_text` lets the runner write the expected text.

| Rule | Description |
|------|-------------|
| **T21: Expect text** | `expect_text(text, "…")` fails the test when `text` isn't exactly the literal. The test carries on after a mismatch, the way it does after a failed `check` (A2), and the report shows the expected and actual text as removed and added lines. The first argument is a `string`; for any other value, convert at the call site, usually `format("{:debug}", v)` (`std.fmt/G4`) |
| **T22: Unwritten** | Leaving out the literal, `expect_text(text)`, marks the expectation unwritten. `rask test` reports every unwritten call in the tests it compiled as a failure, whether or not the run reached it, and in a test that skipped too. `expect_text(text, "")` is a written expectation of empty text |
| **T23: Written by the runner** | `rask test --update` writes each mismatched or unwritten call's actual text into the call as its literal and counts it as passing. It prints each rewrite as a diff. Nothing else in the file changes. Text on one line with no `"`, `{`, `}` or `\` becomes `"…"`; anything else becomes a raw `r#"…"#` with enough `#` that the text can't close it, so it reads back as exactly that text. Text holding a control character other than a newline or tab becomes an escaped `"…"` instead (`\r`, `\0`, `\u{…}`), so no invisible byte lands in the source. An unwritten call the run never reached, one in a test that called `expect_fail()`, and text that isn't valid UTF-8 (no literal can hold it) are reported and left alone, and the last still fails |
| **T24: A literal** | The second argument is a string literal with no `{…}` holes (`"…"`, `"""…"""`, `r"…"` or `r#"…"#`), so the runner can rewrite it. Anything else is a compile error, and so is using `expect_text` as a function value |
| **T25: Directly in a test** | A call sits in a `test` block's own body: not inside a loop or a closure, not in a helper function, a `comptime test` or a doc test. Anything else is a compile error. So a call runs at most once per run, and its literal has one text to hold. For table-driven cases (T5), join the texts with `"\n"` and check them with one call |

<!-- surface -->
```rask
func expect_text(text: string, expected: string)    // expected: a literal, may be left out (T22, T24)
```

<!-- test: skip -->
```rask
test "parse a call" {
    expect_text(format("{:debug}", parse("f(1, 2)")))
}
```

After `rask test --update`:

<!-- test: skip -->
```rask
test "parse a call" {
    expect_text(format("{:debug}", parse("f(1, 2)")), "Call(f, [Int(1), Int(2)])")
}
```

A failed check without `--update`:

```
✗ parse a call
    expected text differs (`rask test --update` accepts the new text)
    - Call(f, [Int(1), Int(2)])
    + Call(f, [Int(1), Int(2), Int(3)])
```

Checking an answer is easier than producing one, and that's the point of the feature, for a person and for an agent reviewing a change that moves 40 outputs at once.

I named it `expect_text`. It sits beside `expect_fail()` and reads as the check it is. `snapshot` was the first draft, but `Rack.snapshot()` already means a deep copy of the world in a game loop, and `check` is a keyword.

The argument is text, not any value with a debug form. When the call picked the rendering from the value's type, `render(d)` gave a readable block and `try_render(d)`, forgotten `try` and all, gave one quoted line full of `\n`, with nothing in the line saying why. Writing `format("{:debug}", …)` costs a few characters and every call follows one rule you can see.

Two positional arguments that mean different things is what got `assert_eq` deleted (see Assertions). The second argument here is the runner's to write, and it has to be a literal (T24), so a swapped pair is a compile error rather than a confusing failure.

Unwritten is decided from the source, not from an empty string, because the commonest good change to a lint or diagnostic test is the output becoming empty. That has to be writable, and an unwritten call the run skipped mustn't pass.

Expectations live inline only. A long one sits in a raw literal; a separate file is a later choice if they turn out unwieldy.

## Doc Tests

| Rule | Description |
|------|-------------|
| **T14: Doc extraction** | Code blocks in doc comments are extracted and run as tests |
| **T15: Block tags** | ` ``` ` or ` ```rask ` = compiled and run; ` ```no_run ` = compiled only; ` ```ignore ` = skipped |

<!-- test: parse -->
```rask
/// Adds two numbers.
///
/// ```
/// assert add(2, 3) == 5
/// ```
public func add(a: i32, b: i32) -> i32 { return a + b }
```

## Benchmarks

| Rule | Description |
|------|-------------|
| **B1: Benchmark blocks** | `benchmark "name" { body }` — stripped unless `rask benchmark` |
| **B2: Auto-calibrated** | Runner handles warmup, iteration count, and statistics (min, median, mean, max, ops/sec) |

```rask
benchmark "vec push" {
    let vec = Vec.new()
    for _ in 0..1000 {
        vec.push(42)
    }
}
```

## Mocking

| Rule | Description |
|------|-------------|
| **T16: Interface injection** | Mocking via interface-based dependency injection — no magic frameworks |

<!-- test: skip -->
```rask
interface Clock { func now() -> Timestamp }

test "schedule" {
    let fake = FakeClock(current: Timestamp(1000))
    assert schedule(fake, Duration.seconds(5)) == Timestamp(1005)
}
```

## CLI

```
rask test              # all tests
rask test math         # module filter
rask test -f "parser"  # pattern filter
rask test --interp     # run on the interpreter instead of compiling
rask test --json       # machine-readable output
rask test --update     # write expect_text calls' actual text into the source (T23)
rask benchmark         # all benchmarks
rask benchmark -f "vec"    # filter benchmarks
rask benchmark --json      # machine-readable output
```

## Error Messages

```
ERROR [std.testing/A1]: assertion failed
   |
5  |      assert count == 3
   |             ^^^^^^^^^^ left: 2, right: 3

WHY: assert stops the test immediately when the expression is false.
```

```
ERROR [std.testing/T11]: comptime test failed
   |
2  |      assert factorial(5) == 120
   |             ^^^^^^^^^^^^^^^^^^^^ left: 0, right: 120

WHY: Comptime tests run during compilation; failures are compile errors.
```

## Edge Cases

| Case | Behavior | Rule |
|------|----------|------|
| `test` block in release build | Stripped entirely | T1 |
| `@test` function in release build | Function compiled; not invoked by runner | T2 |
| Nested `test` inside a `test` or `@test` function | Parse error — see Subtests |
| `check` failure in table loop | All iterations run; test marked failed | A2 |
| `assert` failure in table loop | Test stops at failing iteration | A1 |
| `comptime test` uses I/O | Compile error (comptime subset only) | T11 |
| `benchmark` in debug build | Stripped | B1 |
| `spawn` in a test with no `using Multitasking` block | Compile error — `conc.async/CC1` at the `spawn`, or `CC2` at the call when it's a helper that spawns | T17 |
| Two runtime-holding tests under parallel execution | Serialized by the runner — never concurrent in-process | T18 |
| Detached task still running at test's block exit | Block exit waits; hang is reported as that test's timeout | T19 |
| `comptime test` reaches `spawn` | Compile error (comptime subset has no concurrency) | T11 |

---

## Appendix (non-normative)

### Rationale

**T1 vs T2:** `test` blocks are for standalone assertions. `@test` functions let you write validation helpers that double as tests — useful for self-checking config defaults or parser invariants.

**A1 vs A2:** `assert` for invariants that make the rest of the test meaningless. `check` for collecting multiple failures in one run (especially table-driven tests).

**T16 (interface injection):** No runtime mocking or monkey-patching. Dependency injection through interfaces keeps tests explicit and avoids hidden magic.

**T17–T19 (no harness runtime):** Two alternatives were considered and rejected ([#519](https://github.com/rask-lang/rask/issues/519)). A harness-provided per-test runtime (wrap every spawning test in an implicit block) fails the same test as auto-installing a runtime in binaries: a runtime you didn't write is a cost you didn't see, and the explicit block is precisely how you find out that your code — or a dependency you just added — wants a scheduler. Banning tasks in tests outright fails harder: the concurrency model's own semantics (join, cancel, panic-in-task) need test coverage more than most code. The explicit block costs one line, gives each test its own drain point (T19) and config site (`using Multitasking(workers: 1)` for deterministic scheduling), and keeps the reading rule uniform: anywhere you see a runtime, someone wrote it.

### Open Issues

- **Fuzzing** — Property-based checking is proposed as claims (`type.claims`), run by every build under sim and failing it, rather than run as tests. Fuzzing beyond that is open
- **Coverage** — Code coverage reporting approach?
- **Fixtures** — Setup/teardown beyond `ensure`?

### See Also

- `ctrl.comptime` — Compile-time execution model
- `mem.resource-types` — `ensure` cleanup semantics
