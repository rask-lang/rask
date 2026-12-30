# Rask Language Specifications

Organized by what each category does.

## Reading Order

**New to Rask?** Start here. If you hit unfamiliar terms, check the [Glossary](GLOSSARY.md).

0. [DAY_ONE.md](DAY_ONE.md) — The reading set: the thirteen concepts on one page
1. [memory/ownership.md](memory/ownership.md) — Single ownership, move semantics
2. [memory/value-semantics.md](memory/value-semantics.md) — Copy vs move, `@copies`
3. [memory/borrowing.md](memory/borrowing.md) — One rule: views last as long as source is stable
4. [types/primitives.md](types/primitives.md) — Basic types
5. [control/control-flow.md](control/control-flow.md) — if, loops, expressions

**Building graphs/trees?**
- [memory/racks.md](memory/racks.md) — Nodes with stable identity and links you can store in a field

---

## Concept Index

Quick navigation by task or concept:

### Memory Management
| "How do I..." | See |
|---------------|-----|
| Store dynamic collections | [stdlib/collections.md](stdlib/collections.md) (Vec, Map) |
| Build graphs/trees with cycles | [memory/racks.md](memory/racks.md) (racks and links) |
| Pass data to functions | [memory/parameters.md](memory/parameters.md) (borrow vs take) |
| Ensure resources are cleaned up | [control/ensure.md](control/ensure.md) (deferred cleanup) |
| Work with files/connections | [memory/resource-types.md](memory/resource-types.md) (must-consume) |

### Error Handling
| "How do I..." | See |
|---------------|-----|
| Return errors from functions | [types/error-types.md](types/error-types.md) |
| Handle optional values | [types/optionals.md](types/optionals.md) (T?, ??) |
| Propagate errors automatically | [types/error-types.md](types/error-types.md) (try operator) |

### Concurrency
| "How do I..." | See |
|---------------|-----|
| Run tasks in parallel | [concurrency/async.md](concurrency/async.md) (spawn, join) |
| Share data between tasks | [concurrency/sync.md](concurrency/sync.md) (`Shared` and its strategies) |
| Wait on multiple channels | [concurrency/select.md](concurrency/select.md) |
| Use lock-free primitives | [memory/atomics.md](memory/atomics.md) |

### Type System
| "How do I..." | See |
|---------------|-----|
| Define custom types | [types/structs.md](types/structs.md), [types/enums.md](types/enums.md) |
| Write generic functions | [types/generics.md](types/generics.md) |
| Omit types in private functions (while sketching) | [types/gradual-constraints.md](types/gradual-constraints.md) |
| Define interfaces/contracts | [types/interfaces.md](types/interfaces.md) |
| Create a type alias | [types/type-aliases.md](types/type-aliases.md) |
| Work with tuples | [types/tuples.md](types/tuples.md) |
| Iterate over things | [types/sequence-protocol.md](types/sequence-protocol.md) |

### Low-Level
| "How do I..." | See |
|---------------|-----|
| Call C code | [structure/c-interop.md](structure/c-interop.md) |
| Call Rust code (via C ABI) | [structure/build.md](structure/build.md) (compile_rust) |
| Use raw pointers | [memory/unsafe.md](memory/unsafe.md) |
| Run code at compile time | [control/comptime.md](control/comptime.md) |
| Work with binary data | [types/binary.md](types/binary.md), [stdlib/bits.md](stdlib/bits.md) |

---

## Key Terms

| Term | Definition Location |
|------|---------------------|
| Linear | [memory/linear.md](memory/linear.md) — Value that must be consumed exactly once |
| Scoped access | [memory/shared-rack-heap.md](memory/shared-rack-heap.md) — A value held elsewhere, reached through `with` (`Shared<T, S>`, Rack+Link, Heap) |
| Link | [memory/racks.md](memory/racks.md) — A stored reference to a node in a Rack |
| Link | [memory/racks.md](memory/racks.md) — a reference into a `Rack<T>` that may live in a field |
| Borrow | [memory/borrowing.md](memory/borrowing.md) — Temporary read/write access |
| Take | [memory/parameters.md](memory/parameters.md) — Ownership transfer |
| Resource type | [memory/resource-types.md](memory/resource-types.md) — Struct marked linear with `@resource` |
| Instant view | [memory/borrowing.md](memory/borrowing.md) — View released at semicolon (growable sources) |
| Persistent view | [memory/borrowing.md](memory/borrowing.md) — View held until block ends (fixed sources) |
| ensure | [control/ensure.md](control/ensure.md) — Deferred cleanup at scope exit |
| comptime | [control/comptime.md](control/comptime.md) — Compile-time execution |
| Gradual constraints | [types/gradual-constraints.md](types/gradual-constraints.md) — Omitting types/bounds in non-public functions; a prototyping ergonomic, explicit is the steady state |

---

## Types — What values can be

| Spec | Description |
|------|-------------|
| [primitives.md](types/primitives.md) | Integers, floats, bool, char, unit, `none` |
| [simd.md](types/simd.md) | SIMD vectors, masking, reductions, shuffles |
| [structs.md](types/structs.md) | Struct definition, methods, visibility |
| [enums.md](types/enums.md) | Sum types, pattern matching |
| [optionals.md](types/optionals.md) | `T?` (sugar for `T or none`), `?`-family operators |
| [error-types.md](types/error-types.md) | `T or E`, `Error` interface, union composition |
| [generics.md](types/generics.md) | Parametric polymorphism, constraints |
| [gradual-constraints.md](types/gradual-constraints.md) | Type/bound inference for private functions — sketching only |
| [associated-types.md](types/associated-types.md) | `type Out` on an interface, `Self.Out`/`T.Out` projections |
| [operator-resolution.md](types/operator-resolution.md) | `a OP b` resolved on the ordered pair of operand types |
| [interfaces.md](types/interfaces.md) | Interface objects, dynamic dispatch |
| [sequence-protocol.md](types/sequence-protocol.md) | Sequence<T> type, adapters, terminals |
| [integer-overflow.md](types/integer-overflow.md) | Overflow semantics |
| [binary.md](types/binary.md) | Binary structs, bit-level layouts |
| [tuples.md](types/tuples.md) | Anonymous product types, destructuring |
| [arrays.md](types/arrays.md) | `[T]`: a borrowed run of elements that can't grow, made by `v[a..b]` (proposed) |
| [functions.md](types/functions.md) | Function types carry parameter modes |
| [claims.md](types/claims.md) | Hand-written statements of what code must do, run under sim by every build (proposed) |
| [type-aliases.md](types/type-aliases.md) | Transparent type aliases |

## Memory — How values are owned

| Spec | Description |
|------|-------------|
| [ownership.md](memory/ownership.md) | Core ownership rules, cross-task transfer |
| [value-semantics.md](memory/value-semantics.md) | Copy vs move, `@copies`, the 16-byte cap |
| [linear.md](memory/linear.md) | Consume-exactly-once rules (L1–L8) — shared by `@resource` and `Heap<T>` |
| [shared-rack-heap.md](memory/shared-rack-heap.md) | `with`-scoped access across `Shared<T, S>`, Rack+Link, Heap — and why the set is closed |
| [borrowing.md](memory/borrowing.md) | Views last as long as source is stable |
| [parameters.md](memory/parameters.md) | Parameter modes: borrow (default), `mutate`, `take` |
| [resource-types.md](memory/resource-types.md) | `@resource` annotation — linear struct types |
| [heap.md](memory/heap.md) | `Heap<T>` — linear heap pointer for recursive types |
| [closures.md](memory/closures.md) | Capture rules, scope constraints, `Shared` capture patterns |
| [racks.md](memory/racks.md) | Racks and links, delete-time edge fixup, link lifetime |
| [cell.md](memory/cell.md) | Retired — folded into `Shared<T, Local>` |
| [unsafe.md](memory/unsafe.md) | Unsafe blocks, raw pointers, FFI |
| [memory-model.md](memory/memory-model.md) | The complete list of undefined behaviour, C11 atomics, lent values, debug checks |
| [atomics.md](memory/atomics.md) | Atomic types, memory orderings, lock-free primitives |

## Control — How execution flows

| Spec | Description |
|------|-------------|
| [control-flow.md](control/control-flow.md) | if/else, match, break/continue |
| [loops.md](control/loops.md) | for-in syntax, desugaring |
| [ranges.md](control/ranges.md) | Range types, reverse iteration |
| [ensure.md](control/ensure.md) | Deferred cleanup |
| [panics.md](control/panics.md) | Panic semantics — task-kill, unwind, lock release |
| [comptime.md](control/comptime.md) | Compile-time execution |

## Concurrency — How tasks run in parallel

See [concurrency/README.md](concurrency/README.md) for the layered design.

| Spec | Description |
|------|-------------|
| [sync.md](concurrency/sync.md) | OS threads, channels, synchronization |
| [async.md](concurrency/async.md) | Green tasks, Multitasking |
| [select.md](concurrency/select.md) | Select statement, multiplexing |

## Structure — How code is organized

| Spec | Description |
|------|-------------|
| [modules.md](structure/modules.md) | Modules, imports, visibility |
| [packages.md](structure/packages.md) | Dependencies, versioning |
| [manifest.md](structure/manifest.md) | `rask.toml`, versioned schema, migration |
| [build.md](structure/build.md) | What the manifest holds, build scripts, CLI |
| [targets.md](structure/targets.md) | Library vs binary |

## Stdlib — Standard library

| Spec | Description |
|------|-------------|
| [README.md](stdlib/README.md) | **Overview**: module inventory, batteries-included philosophy |
| [api-design.md](stdlib/api-design.md) | **API rules**: one screen per module, guess test, no Rust legacy (SD1–SD5) |
| [collections.md](stdlib/collections.md) | Vec, Map (indexed and keyed collections) |
| [strings.md](stdlib/strings.md) | String types; bytes to index, graphemes to display (U1–U5) |
| [bytes.md](stdlib/bytes.md) | Immutable refcounted byte buffer, the string design without UTF-8. A frozen `Vec<u8>`. Proposed |
| [iteration.md](stdlib/iteration.md) | Collection iteration patterns |
| [bits.md](stdlib/bits.md) | Bit manipulation, binary parsing |
| [url.md](stdlib/url.md) | URL parsing, percent-encoding |
| [base64.md](stdlib/base64.md) | Base64 encoding |
| [hex.md](stdlib/hex.md) | Hex encoding |
| [csv.md](stdlib/csv.md) | CSV — typed decode into structs, raw rows, streaming |
| [digest.md](stdlib/digest.md) | SHA-256, SHA-1, MD5, CRC32 |
| [terminal.md](stdlib/terminal.md) | ANSI styling as a value, terminal detection |
| [tls.md](packages/tls.md) | TLS client and server, as a package (not the stdlib) |
| [testing.md](stdlib/testing.md) | Test conventions |

## Tooling — Developer tools

| Spec | Description |
|------|-------------|
| [RULINGS.md](RULINGS.md) | The eight tests that decide a question the specs don't answer yet |
| [canonical-patterns.md](canonical-patterns.md) | One obvious way: canonical patterns for every common operation |
| [rejected-features.md](rejected-features.md) | Why I didn't add: async/await, algebraic effects, lifetimes, supervision |
| [tooling/describe-schema.md](tooling/describe-schema.md) | `rask describe` JSON schema for module API summaries |
| [tooling/lint.md](tooling/lint.md) | `rask lint` naming convention and pattern enforcement |
| [tooling/annotate.md](tooling/annotate.md) | `rask annotate` — ghost text materialized for diffs and review |
| [tooling/debugging.md](tooling/debugging.md) | Debugging strategy: DWARF, time-travel, pool inspectors |

## Independent Projects

These live in [`projects/`](../projects/) — not part of Rask, but in this repo for now.

| Project | Description |
|---------|-------------|
| [Raido](../projects/raido/) | Deterministic scripting VM. Rask-flavored syntax, no Rask dependency. |
| [Leden](../projects/leden/) | Standalone networking/IPC protocol with built-in gossip discovery. |
| [Midgard](../projects/midgard/) | Virtual world example — uses all three together. |

## Compiler — Compiler internals

| Spec | Description |
|------|-------------|
| [architecture.md](compiler/architecture.md) | Target compiler architecture — IR layers, analysis framework, pass pipeline |
| [codegen.md](compiler/codegen.md) | MIR-based compilation pipeline with Cranelift backend |
| [advanced-analyses.md](compiler/advanced-analyses.md) | Handle typestate, interval analysis, bounds check elimination |
| [clone-elision.md](compiler/clone-elision.md) | Last-use clone-to-move optimization |
| [string-refcount-elision.md](compiler/string-refcount-elision.md) | Atomic refcount elision for strings |
| [effects.md](compiler/effects.md) | Effect tracking: IO, async, pool mutation |
| [incremental.md](compiler/incremental.md) | Function-level incremental compilation |
| [semantic-hash-caching.md](compiler/semantic-hash-caching.md) | Semantic hashing for generics |

---

## Status

Most language specs are **Decided**. Compiler architecture specs (phases A-G) are implemented. See [TODO.md](../TODO.md) for remaining open items.
