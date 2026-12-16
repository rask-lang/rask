<!-- id: mem.ownership -->
<!-- status: decided -->
<!-- summary: Single owner, value transfer for large types, handle-based indirection -->
<!-- depends: memory/value-semantics.md -->
<!-- implemented-by: compiler/crates/rask-mir/, compiler/crates/rask-interp/ -->

# Ownership

Value semantics with single ownership, scoped borrowing, and handle-based indirection. Safety emerges from structure, not annotations.

## Ownership Rules

| Rule | Description |
|------|-------------|
| **O1: Single owner** | Every value has exactly one owner at any time |
| **O2: Move on assignment** | For a type that doesn't copy (`mem.value/VS1`), assignment transfers the value — the original variable becomes unusable |
| **O3: Invalid after move** | Using the original variable after a move is a compile error. A value an `if`, `if let` or `match` branch ends with is moved at the end of that branch, so after `let r = if c { a } else { b }` both `a` and `b` are maybe-moved |
| **O4: Explicit clone** | To keep access while transferring, clone explicitly |
| **O11: A const can't be given away** | A module-level `const` is one value the whole program reads, so no function owns it. Handing a non-Copy const to a `take` parameter, or storing it into an aggregate, is a compile error at that line; `.clone()` is the fix. A Copy const — a scalar, a `string`, a `@copies` struct — is copied into the `take` and needs nothing written (`mem.parameters/PM6b`) |

O11 is PM6 one step out: a borrowed parameter can't be given away because the
caller keeps it, and a const can't because *everyone* keeps it. The error has
to land at the consume rather than at the next read — tracked as a move it was
per function, so the same line was rejected in a body that read the const again
and accepted in one that didn't.

The clone is written for the same reason every other one is. Producing a second
`Vec` allocates, and an allocation is visible in the source.

```rask
const NAMES: Vec<string> = ["a", "b"]

take_it(NAMES)            // error: NAMES isn't yours to give
take_it(NAMES.clone())    // the allocation is written
```


> **Note:** `string` is Copy (immutable, refcounted, 16 bytes) — assignment copies the header and bumps the refcount. No `.clone()` needed. O2/O4 apply to collections (`Vec`, `Map`), other heap-owning types, and any struct or data-carrying enum not declared `@copies`.

<!-- test: parse -->
```rask
let a = Vec.new()
let b = a              // a moved to b
a.push(1)              // ERROR: a is invalid after move

let c = b.clone()      // Explicit clone - visible allocation
c.push(1)              // OK: c is independent copy
b.push(2)              // OK: b still valid
```

## Cross-Task Ownership

Tasks are isolated. No shared mutable memory.

| Rule | Description |
|------|-------------|
| **T1: Send transfers** | Sending on channel transfers ownership |
| **T2: No shared mut** | Cannot share mutable references across tasks |
| **T2.1: Scoped access OK** | `Shared<T, S>` provides cross-task mutable access through a scope — an inline expression or a `with` block (`conc.sync/WS1`) |
| **T3: Borrows don't cross** | Block-scoped views cannot be sent to other tasks |

Rule T2.1 clarification: `Shared<T, S>` doesn't violate T2 because access is *scoped*, not storable — the inner value is reachable only inside the `with` block or inline expression, and access is released when the scope ends. `Mutex<T>` is not a separate type for this; it's one of `S`'s strategies (`mem.shared-rack-heap`). See `conc.sync`.

<!-- test: skip -->
```rask
let data = load_data()
channel.send(data)!        // Ownership transferred
data.process()            // ERROR: data was sent

// Receiving:
let received = channel.receive()   // Ownership acquired
received.process()              // OK: we own it now
```

## Explicit Drop: `discard`

`discard` explicitly drops a value and invalidates its binding.

| Rule | Description |
|------|-------------|
| **D1: Invalidates binding** | Using the binding after `discard` is a compile error |
| **D2: Non-Copy only** | `discard` on Copy types is a warning (they're trivially cleaned up) |
| **D3: Not for resources** | `@resource` types must be consumed properly — `discard` on them is a compile error. Use the type's consuming method (`.close()`, `.release()`, etc.). The same holds for a value that holds one: a `Heap<Tok>`, a `Vec<Tok>`, a struct with a `Tok` field. Freeing the holder can't consume what it holds. In a generic body, `discard t` is checked again for each type it's called with |

<!-- test: skip -->
```rask
let data = load_data()
process(data.clone())
discard data   // Explicit: data freed here, not at end of scope
```

`drop(x)` does the same for an owned value of any type: it frees `x` where it's written and spends the binding, so D1 and D3 apply to it too. It takes `x` the way a `take` parameter does, so a borrowed value or a field its struct still holds can't be dropped. On a `Heap<T>` it is the consume HP3 asks for.

| Scenario | Example |
|----------|---------|
| Resource not needed | `let _ = acquire(); discard _` — prefer `ensure` instead |
| Clarity in long functions | Drop early to signal intent |
| Consuming move-only types | When no consuming function exists |

## Edge Cases

| Case | Rule | Handling |
|------|------|----------|
| Borrow from temporary | S4 | Temporary duration extended to match borrow |
| Move in one branch | O3 | Value invalid in all subsequent code |
| Clone of borrowed | — | Allowed (creates independent copy) |
| Resource in error path | R1 | Must be consumed or in `ensure`; compiler tracks |

---

## Appendix (non-normative)

### Rationale

**O1–O4 (single ownership):** I wanted "safety without annotation." Strict ownership plus scoped borrowing that can't escape eliminates use-after-free, dangling pointers, and data races — no scope parameters in function signatures.

**D1–D3 (discard):** `_ = value` moves into a wildcard but doesn't communicate intent. `discard` says "I know this has value and I'm deliberately dropping it." It's the ownership equivalent of `// intentionally unused`.

### Patterns & Guidance

**Integration with other systems:**

| System | Integration |
|--------|-------------|
| Type System | Borrow types are compiler-internal; user sees owned types and parameter modes |
| Generics | Bounds can require Copy, which affects move/copy behavior |
| Pattern Matching | Match arms share borrow mode; highest mode wins |
| Concurrency | Channels transfer ownership; `Shared<T>` and `Mutex<T>` provide safe cross-task shared state via closures (`conc.sync`) |
| C Interop | Raw pointers in unsafe blocks; convert to/from safe types at boundaries |

### IDE Integration

IDE shows move/copy at each use site and borrow scopes.

### See Also

- [Value Semantics](value-semantics.md) — Copy threshold, move-only types (`mem.value`)
- [Borrowing](borrowing.md) — Scoped borrowing rules (`mem.borrowing`)
- [Linearity](linear.md) — Consume-exactly-once rules for `@resource` and `Heap<T>` (`mem.linear`)
- [Resource Types](resource-types.md) — `@resource` annotation (`mem.resources`)
- [Closures](closures.md) — Capture semantics (`mem.closures`)
- [Racks and Links](racks.md) — nodes with stable identity (`mem.racks`)
