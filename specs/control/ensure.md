<!-- id: ctrl.ensure -->
<!-- status: decided -->
<!-- summary: Block-scoped scope-exit cleanup with LIFO ordering -->
<!-- depends: memory/resource-types.md, memory/ownership.md -->
<!-- implemented-by: compiler/crates/rask-interp/ -->

# Ensure

Block-scoped `ensure` statement schedules an expression to run when the enclosing block exits, regardless of how it exits (normal flow, early return, `try` propagation). Multiple `ensure` statements run in LIFO order.

| Rule | Description |
|------|-------------|
| **EN1: Block-scoped** | Executes when enclosing block exits, not function |
| **EN2: LIFO ordering** | Multiple ensure statements run in reverse order (last scheduled runs first) |
| **EN3: Linear consumption commitment** | `ensure` on linear resource counts as consumption guarantee |
| **EN4: Errors ignored by default** | If ensure body returns `T or E` and fails, error silently ignored |
| **EN5: try forbidden in ensure** | Cannot use `try` inside an ensure body or its `catch` handler |
| **EN6: Explicit consumption cancels ensure** | If value is consumed before scope exit, ensure is void |

## Basic Usage

<!-- test: parse -->
```rask
func read_file(){
    mut file = try open("data.txt")
    ensure file.close()           // Scheduled, not executed yet

    let data = try file.read()       // If this fails...
    try process(data)                // ...or this...
}                                 // file.close() runs HERE
```

## Exit Triggers

| Trigger | Behavior |
|---------|----------|
| **EX1: Normal flow** | Block completes normally |
| **EX2: Early return** | `return` statement exits function |
| **EX3: Error propagation** | `try` propagates error up |
| **EX4: Loop control** | `break` or `continue` exits loop block |

## LIFO Ordering

Multiple `ensure` statements run in reverse order—resources acquired last are released first.

<!-- test: parse -->
```rask
func read_two_files(){
    let a = try open("a.txt")
    ensure a.close()              // Runs second (EN2)

    let b = try open("b.txt")
    ensure b.close()              // Runs first (EN2)

    // use a and b
}
// Order: b.close(), then a.close()
```

Registration order can't come out wrong, because `mem.linear/L7` doesn't leave
room for it: `let b = open("b")` is a statement in `a`'s commit window, so `a`'s
`ensure` has to be written before it. Acquire → ensure → acquire → ensure is the
only shape that compiles, and LIFO reverses it into the right teardown.

<!-- test: compile-fail: ownership -->
```rask
@resource
struct Handle {
    id: i32
}

extend Handle {
    func open(id: i32) -> Handle {
        return Handle(id: id)
    }

    func close(take self) -> void {
        return
    }
}

func both_at_once() -> void {
    let a = Handle.open(1)
    let b = Handle.open(2)    // ERROR: `a` has nothing scheduled to close it
    ensure b.close()
    ensure a.close()
    return
}
```

## Linear Resource Integration

`ensure` satisfies linear consumption requirements—once scheduled, the value is guaranteed to be consumed at scope exit.

<!-- test: parse -->
```rask
func process() -> void or Error {
    mut file = try open("data.txt")   // file is linear
    ensure file.close()              // EN3: file WILL be consumed

    let data = try file.read()        // Safe to use try now
    try transform(data)
    // implicit unit success at end
}
// Compiler accepts: file's consumption is guaranteed
```

| Rule | Description |
|------|-------------|
| **L1: After ensure, try is safe** | Linear resource with `ensure` allows `try` in same scope |
| **L2: Without ensure, standard rules apply** | Must consume before `try` or scope exit |
| **L3: Partial ensure** | Only ensured linears are safe; others require manual handling |

<!-- test: skip -->
```rask
func process(a: File, b: File) -> void or Error {
    ensure a.close()

    let data = try some_op()     // ✅ Safe: a is ensured (L1)
                              // ❌ Error: b may leak on early return (L2)
}
```

## Error Handling in Ensure

Cleanup actions may fail. Errors are ignored by default; opt-in handling with a `catch` clause.

| Rule | Description |
|------|-------------|
| **ER1: Default ignore** | If ensure body returns an error, error silently ignored. This is a deliberate exception to the family rule that a discarded error is always marked (`type.errors/ER14`): scope exit has nowhere to send an error mid-unwind, and requiring `catch _ =>` on every ensure would tax all cleanup to mark the rare interesting case. The drop lives here, in ensure's documented semantics — not in an innocent-looking expression |
| **ER2: Opt-in catch clause** | `ensure expr catch e => handler` passes error to handler. The error is that of the body's value: a block body's last expression (an `if` or `match` there included), or what its closing `let`, `mut` or plain assignment stores. An `ensure` nested in the body runs as the body ends, before the handler (EN1) |
| **ER3: Infallible handler** | The `catch` handler must not use `try`—nowhere to propagate |
| **ER4: try forbidden** | Cannot use `try` inside ensure body |
| **ER5: Multi-failure independent** | When multiple ensures run (LIFO), each runs regardless of whether previous ensures failed. Errors are independent — each is ignored (ER1) or handled by its own `catch` clause (ER2). The function's return value is unaffected by ensure failures |

<!-- test: skip -->
```rask
ensure file.close()                        // ER1: errors silently ignored

ensure file.close() catch e => log(e)       // ER2: handle the error

ensure file.close() catch _ => panic("!")   // ER2: panic on error

ensure { try file.close() }                     // ❌ Error: ER4
ensure file.close() catch e => { try fallible() }   // ❌ Error: ER3
```

**Multiple ensure failures (ER5):**

<!-- test: skip -->
```rask
func process() -> void or Error {
    let a = try open("a.txt")
    ensure a.close() catch e => log("a close failed: {e}")

    let b = try open("b.txt")
    ensure b.close() catch e => log("b close failed: {e}")

    let c = try open("c.txt")
    ensure c.close() catch e => log("c close failed: {e}")

    try do_work()
    return
}
// If do_work() fails with WorkError:
//   1. c.close() runs — if it fails, logs and continues
//   2. b.close() runs — if it fails, logs and continues
//   3. a.close() runs — if it fails, logs and continues
//   4. WorkError is returned to the caller
// Ensure failures never replace the function's own error.
```

**When cleanup errors matter, use explicit handling instead:**

<!-- test: parse -->
```rask
// When cleanup errors actually matter (rare), don't use ensure:
func write_important(data: Data) -> void or Error {
    mut file = try create("important.txt")
    try file.write(data)
    try file.close()                 // Explicit: propagate close error
    return
}
```

## Nested Scopes

`ensure` is block-scoped, enabling precise lifetime control.

<!-- test: parse -->
```rask
func process() -> void or Error {
    let config = try load_config()

    {
        let file = try open(config.path)
        ensure file.close()

        try process_file(file)
    }  // file.close() runs here (EN1)

    // file is already closed, config still available
    log(config.summary)
    return
}
```

## Loop Iteration Scoping

`ensure` inside a loop body runs at the end of **each iteration**, not at loop exit. The loop body `{ ... }` is the enclosing block per EN1.

| Rule | Description |
|------|-------------|
| **EN7: Per-iteration** | `ensure` in a loop body runs when that iteration's block exits — on every iteration, not once at loop end |

<!-- test: skip -->
```rask
for path in paths {
    let file = try open(path)
    ensure file.close()         // Runs at end of THIS iteration

    try process(file)
}
// After each iteration: file.close() runs
// NOT: all files accumulate and close at loop exit
```

This is the correct behavior — accumulating resources until loop exit would be a resource leak for long-running loops. Each iteration acquires, uses, and releases its resources independently.

<!-- test: skip -->
```rask
// LIFO within an iteration
for item in items {
    let a = try acquire_a(item)
    ensure a.release()

    let b = try acquire_b(item)
    ensure b.release()

    try process(a, b)
}
// Each iteration: b.release(), then a.release() (LIFO within iteration)
```

## Explicit Consumption Cancellation

If a value is consumed explicitly before scope exit, the ensure is cancelled.

| Rule | Description |
|------|-------------|
| **C1: Explicit consumption wins** | If value consumed before scope exit, ensure doesn't run |
| **C2: Cancellation tracked** | Compiler tracks consumption and voids the ensure |
| **C3: Definite at every exit** | At every scope-exit point, the consumption state of an ensured value must be statically definite — consumed on all paths reaching that exit, or on none. Which cleanups run is decided at compile time, never by hidden runtime state |
| **C4: Maybe-consumed is a compile error** | If any exit point is reachable with the value both consumed and unconsumed (consumed on one branch, then paths merge), compile error. Restructure: exit inside the consuming branch, or consume on every path |
| **C5: All consumption is one analysis** | Sending on a channel, passing to a `take` parameter, and `take self` methods are the same consumption for C3 — no special channel rule |
| **C6: What the cleanup consumes cancels it** | An ensure cleans up what its body consumes (`mem.linear/L4`): `latch` in `ensure log.record(latch.release())`, `c` in `ensure close_with(c, why)`. Giving that away before scope exit — a `take` argument, a `take self` call, a send, a task or closure capture, `return v`, `break v` — cancels the ensure. Anything else the body reads must still be there when it runs, so giving it away while the ensure is owed is a compile error (`E0977`), and an ensure that consumes nothing (`ensure println(v.len())`) is never cancelled. Giving away a field cancels an ensure on that field; giving away a part of what an ensure consumes (`p.a` under `ensure p.close()`), or one of two values one ensure consumes, is `E0977`. A `let` that shadows a name is a different value and touches neither. A cleanup counts as giving away too, for the ensures registered before it, which run after it: two ensures that consume one value, or `ensure c.close()` written after an ensure that reads `c`, are `E0977` |
| **C7: A cancelled ensure stays cancelled** | Writing a new value into the variable after its ensure was cancelled doesn't bring the ensure back. The new value is owed like any fresh one: consume it, or give it an ensure of its own, or it is `E0805` at the exit. `ensure c.close(); eat(c); c = Conn(2); return` leaks `Conn(2)`; adding `ensure c.close()` after the write, or `c.close()` before the return, fixes it. The same holds for an optional emptied and refilled under `ensure if o? as h { h.close() }`, for a field under `ensure h.c.close()` (writing `h.c` or the whole `h`), and for a write on only some paths: the cleanup then pays only where it wasn't cancelled. Writing `none` holds nothing, so it owes nothing |

<!-- test: skip -->
```rask
let tx = try db.begin()
ensure tx.rollback()    // Scheduled

// ... operations ...

tx.commit()             // Consumes tx, cancels ensure (C1)
return
```

Path-*dependent* cancellation is fine — the transfer example below exits early with `tx` unconsumed (rollback runs) or falls through after `commit()` (cancelled). Each exit is definite. What C3/C4 forbid is path-dependent *uncertainty*: consuming in a branch and then merging back before the exit.

<!-- test: skip -->
```rask
let tx = try db.begin()
ensure tx.rollback()

if fast_path {
    tx.commit()         // consumed on this branch only...
}

log("done")             // ❌ C4: paths merge — at scope exit, consumption
                        //    depends on which path ran
```

**Transaction pattern:** Ensure the unhappy path (rollback), explicitly handle the happy path (commit).

<!-- test: parse -->
```rask
func transfer(db: Database, from: AccountId, to: AccountId, amount: i64) -> void or Error {
    let tx = try db.begin()
    ensure tx.rollback()      // Rollback if we don't commit

    let from_balance = try tx.get_balance(from)
    if from_balance < amount {
        return InsufficientFunds  // ensure runs: rollback
    }

    try tx.set_balance(from, from_balance - amount)
    let to_balance = try tx.get_balance(to)
    try tx.set_balance(to, to_balance + amount)

    tx.commit()               // Consumes tx, cancels ensure (C1)
    return
}
```

## Many resources, one at a time

"Process a hundred files" is usually a hundred acquisitions, each consumed on its
own path. When they have to be open at once, a `Vec` holds them and is owed
itself (`mem.resources/RC1`), committed with `ensure files.consume(…)`:

<!-- test: parse -->
```rask
func process_many_files(paths: Vec<string>) -> void or Error {
    for path in paths {
        let file = try File.open(path)
        ensure file.close()
        try handle(file)
    }
    return
}
```

The `ensure` is inside the loop, so it runs at the end of each iteration — the
file is closed before the next one opens, and an error on iteration seven still
closes iteration seven's file on the way out.

Errors during cleanup (e.g., `close()` fails) are ignored by default (ER1). If a
close error matters, consume the resource explicitly instead of ensuring it:

<!-- test: parse -->
```rask
func process_many_files_careful(paths: Vec<string>) -> void or Error {
    for path in paths {
        let file = try File.open(path)
        try handle(file)
        try file.close()
    }
    return
}
```

## Edge Cases

| Case | Rule | Handling |
|------|------|----------|
| Multiple ensures | EN2 | Run in LIFO order (last scheduled runs first) |
| Multiple ensures all fail | ER5 | Each runs independently, errors handled per-ensure |
| Ensure on already-consumed value | — | Compile error: value not available |
| Ensure in nested blocks | EN1 | Each ensure runs when its enclosing block exits |
| Ensure in loop body | EN7 | Runs at end of each iteration, not loop exit |
| Ensure + explicit consumption | C1 | Explicit consumption cancels ensure |
| Consumed on some branches, paths merge before exit | C4 | Compile error — exit inside the consuming branch, or consume on every path |
| Consumption in some match arms only | C4 | Same — every arm consumes, or consuming arms exit |
| Consumption inside a loop body | C3 | Compile error — the loop may run zero times, so the state after it is indefinite |
| Send on channel with active ensure | C5, C1 | Send is consumption — cancels the ensure, same definiteness rules |
| Ensure body panics | — | Task panics; remaining ensures still run — see `ctrl.panic/E1–E3` |
| Ensure body returns value | — | Value discarded (ensure is statement, not expression) |
| Nested ensures (ensure inside ensure) | — | Forbidden—ensure is statement, not block |

## Error Messages

**Using `try` inside ensure body [ER4]:**
```
ERROR [ctrl.ensure/ER4]: cannot use try inside ensure
   |
5  |  ensure { try file.close() }
   |           ^^^ try forbidden in ensure body

WHY: Ensure handlers run during scope exit—there's nowhere to propagate errors.

FIX: Remove try and optionally handle errors with a catch clause:

  // Ignore errors (default)
  ensure file.close()

  // Handle errors
  ensure file.close() catch e => log(e)
```

**Using `try` in a `catch` handler [ER3]:**
```
ERROR [ctrl.ensure/ER3]: cannot use try in a catch handler
   |
5  |  ensure file.close() catch e => { try log(e) }
   |                                      ^^^ try forbidden in a catch handler

WHY: Handlers run during scope exit—there's nowhere to propagate errors.

FIX: Use infallible operations in the catch handler:

  ensure file.close() catch e => println("Failed: {e}")
```

**Linear resource not consumed [L2]:**
```
ERROR [ctrl.ensure/L2]: linear resource may leak on error propagation
   |
3  |  let file = try open("data.txt")
   |        ^^^^ linear resource created
4  |  let data = try file.read()
   |               ^^^ try may exit early, leaving file unconsumed

WHY: Linear resources must be consumed on all paths. try can exit early,
     skipping normal consumption.

FIX: Use ensure to guarantee cleanup:

  mut file = try open("data.txt")
  ensure file.close()         // Now safe
  let data = try file.read()
```

**Maybe-consumed value [C4]:**
```
ERROR [ctrl.ensure/C4]: consumption of `tx` depends on which path ran
   |
3  |  ensure tx.rollback()
   |         ^^^^^^^^^^^^^ cleanup scheduled here
5  |  if fast_path {
6  |      tx.commit()
   |      ^^^^^^^^^^^ consumed only on this branch
7  |  }
9  |  }
   |  ^ scope exits with `tx` maybe-consumed

WHY: Which cleanups run is decided at compile time. A value consumed on some
     paths but not others has no definite answer at this exit.

FIX: Exit inside the consuming branch:

  if fast_path {
      tx.commit()
      return
  }

Or consume on every path:

  if fast_path { tx.commit() } else { tx.rollback() }
```

**Ensure on non-linear without a `catch` clause [ER1]:**
```
NOTE [ctrl.ensure/ER1]: ensure result ignored
   |
5  |  ensure file.close()
   |         ^^^^^^^^^^^^ returns `() or Error`, error will be ignored

WHY: Ensure errors are silently ignored by default.

FIX: Add a catch clause to handle errors:

  ensure file.close() catch e => log("Close failed: {e}")

  // Or explicitly handle errors without ensure
  try file.close()
```

---

## Appendix (non-normative)

### Rationale

**EN1 (block-scoped):** Block-scoped gives precise control over resource lifetime. Function-scoped (Go's `defer`) is less precise—you might want to release a resource mid-function. Block scoping matches Rask's lexical scoping model.

**EN2 (LIFO ordering):** Resources acquired last should be released first—matches acquisition order. If you open file A, then file B, you should close B before A (B might depend on A). LIFO is the natural order.

**EN3 (linear consumption commitment):** Linear resources must be consumed exactly once. `ensure` commits to consumption at scope exit, allowing the compiler to accept `try` after the ensure. Without this, every `try` after acquiring a linear resource would be an error.

**EN4 (errors ignored by default):** Most cleanup errors are unrecoverable. What do you do when `close()` fails? The OS has already released the resource. Silent ignore keeps simple cases simple (no ceremony). The `catch` clause provides opt-in visibility for the rare cases where cleanup errors matter.

**EN5 (try forbidden in ensure):** Ensure runs during scope exit—there's nowhere to propagate errors. Forbidding `try` makes this explicit. If you need fallible cleanup, use explicit handling (not ensure).

**EN6 (explicit consumption cancels ensure):** Transaction pattern: ensure rollback, explicitly commit. If commit succeeds, rollback shouldn't run. Explicit consumption cancels the ensure—compiler tracks this.

**C3/C4 (definite at every exit, no drop flags):** Rust solves the maybe-consumed case with hidden runtime flags — a boolean per value, checked at scope exit to decide whether the drop runs. Rust needs that because drops are implicit everywhere; Rask's cleanup is explicit, so the language can demand definiteness instead. The flag itself would be cheap — what it hides is *semantics*: which cleanup runs would depend on invisible runtime state instead of readable control flow. It would also make ensure the one place in the language where linearity goes flow-blurry — plain linear values already require consumption on all paths. The cost is restructuring the occasional maybe-consumed function; the diagnostic shows both fixes as code.

Name choice: "ensure" reads naturally—"ensure this happens before we leave this scope." Considered `defer` (Go), `finally` (Java), `scope(exit)` (D). "Ensure" emphasizes the guarantee, not the timing.

### Patterns & Guidance

**Pattern 1: File I/O**

<!-- test: parse -->
```rask
func copy_file(src: string, dst: string) -> void or Error {
    mut input = try open(src)
    ensure input.close()

    mut output = try create(dst)
    ensure output.close()

    let data = try input.read_bytes()
    try output.write_bytes(data)
    return
}
```

Both files guaranteed to close on any exit path.

**Pattern 2: Transaction (ensure + explicit consumption)**

<!-- test: parse -->
```rask
func modify_database(db: Database) -> void or Error {
    let tx = try db.begin()
    ensure tx.rollback()    // Ensures unhappy path

    try tx.execute("UPDATE ...")
    try tx.execute("INSERT ...")

    tx.commit()             // Happy path: consumes tx, cancels ensure
    return
}
```

**Pattern 3: one resource per iteration**

<!-- test: skip -->
```rask
func process_many(paths: Vec<string>) -> void or Error {
    for path in paths {
        let r = try Resource.open(path)
        ensure r.cleanup()
        try process(r)
    }
    return
}
```

**When NOT to use ensure:**

1. **Cleanup errors matter:** Use explicit `try file.close()` to propagate errors
2. **Conditional cleanup:** Use `if` + explicit consumption
3. **Cross-task cleanup:** Ensure runs on the owning task—use channels for cross-task coordination

### IDE Integration

IDE shows ensure execution points as ghost annotations at block end.

<!-- test: skip -->
```rask
{
    let a = try open("a.txt")
    ensure a.close()
    let b = try open("b.txt")
    ensure b.close()

    try do_work()
}                           // IDE ghost: [ensures: b.close(), a.close()]
```

Hover information shows:
- Which ensures will run at this block exit
- LIFO order
- Cancellation status (if value consumed explicitly)
- Whether errors are handled (`catch` clause present)

### Concurrency Integration

Ensure runs on the task that owns the resource. If a resource is sent to another task, the ensure is cancelled (ownership transferred).

<!-- test: skip -->
```rask
func process() {
    let file = try open("data.txt")
    ensure file.close()

    try channel.send(file)      // Transfers ownership, cancels ensure (C5, C1)
}
```

Send is consumption like any other (C5) — it cancels the ensure and falls under the same C3/C4 definiteness rules. (An earlier draft made send-with-active-ensure an outright error; C5 replaces that.)

### Implementation status (C3–C6)

Static definiteness (C3/C4) is enforced for any value an ensure names, resource or not: at scope exit it must be *definitely* consumed (ensure cancelled) or *definitely* not (ensure runs), and a maybe-consumed merge is `E0821` (the MIR ownership check, `EnsureMaybeConsumed`). The checker also records which expressions consume a value an ensure names (`TypedProgram::ensure_cancels`, from `rask-check/src/ensure_cancels.rs`). Both backends act on that record and nothing else: native sets the ensure's flag at those expressions (`ResourceConsume`), and the interpreter marks the ensure cancelled when it evaluates one. A spelling of consumption therefore can't be missed by one backend and seen by the other (#1978, #1989, #1992). Tracked:

- [#293](https://github.com/rask-lang/rask/issues/293) — *done*: static definiteness analysis (C4, `E0821`). A tree-walking interpreter still observes which path ran, so the runtime flag can't be fully removed — but it's no longer load-bearing for correctness, since the accepted set is exactly the definite programs.
- [#294](https://github.com/rask-lang/rask/issues/294) — *fixed*: the branch merge now treats a value moved/consumed on some paths but not all as maybe-moved, so if-without-else and single-arm consumption are rejected (`mem.ownership/O3`, `mem.linear/L1`)
- [#295](https://github.com/rask-lang/rask/issues/295) — *mooted by #293*: the double-run repros are now `E0821` compile errors. The definite cases (including nested-block consume-then-exit) run correctly on both backends.
- [#296](https://github.com/rask-lang/rask/issues/296) — *done*: take-param/send consumption is recognized at the bare argument (C5 holds)

### See Also

- [Resource Types](../memory/resource-types.md) — Linear resources (`mem.resources`)
- [Ownership Rules](../memory/ownership.md) — Single-owner model (`mem.ownership`)
- [Error Handling](../types/error-types.md) — Result types and `try` (`type.errors`)
