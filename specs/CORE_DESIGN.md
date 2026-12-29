# Rask Core Design

## The Struggle

I spent a long time trying to get this right: ergonomics without sacrificing transparency. Go feels great to write but gives you no safety guarantees. Rust is safe but you spend half your time fighting the borrow checker and annotating lifetimes. I wanted something in between.

The breakthrough was realizing that most of Rust's complexity comes from trying to allow storable references. If you eliminate those—make references impossible to store—you can skip lifetime annotations entirely. The cost is that a graph has to live somewhere the language knows about — a `Rack<T>` — but that's a cost I can see and reason about.

---

## Design Principles

The nine principles below are applications of one meta-principle: **safety through visibility.** Wherever other systems-languages trade safety against ceremony, Rask tries to make safety *visible in source* — as explicit calls, scoped blocks, and named keywords — rather than hide it in destructors, lifetime annotations, or effect types. Cleanup you can see (`ensure file.close()`), aliasing control you can scope (`with`, inline access), mutation you can mark (`mutate`), cost you can spot (`.clone()`, `Heap`, `spawn`). The compiler still guarantees the invariants; the source still shows the mechanism. This is the thread tying the specific choices together.

### 1. Safety Without Annotation

I enforce memory safety through the type system and scope rules without requiring lifetime markers, borrow annotations, or ownership syntax at call sites.

**What this means:**
- No lifetime parameters in function signatures
- No borrow checker annotations
- No `&`, `&mut`, or equivalent markers
- Safety is a property of well-typed programs, not extra work

### 2. Everything is a Value

Every type in Rask is a value — it has a single owner, it copies or moves on assignment, and it's freed when the owner goes out of scope. There is no user-facing "reference type" category to learn alongside it: no reference-typed field, no `Box<T>`/`Rc<T>` split at the type level. A few built-ins — `string`, `Shared<T, S>`, `Atomic<T>`, and that list is closed — obey the ownership rules but share their *insides*; the carve-out below spells that out.

**What this means:**
- Assigning or passing a value either copies it (for small types) or moves it (transfers ownership)
- No implicit sharing; aliasing is explicit and controlled
- Memory layout is predictable and cache-friendly

**This applies uniformly:**
- Primitives (`i32`, `bool`, `f64`) — values
- Structs — values (embed their fields)
- Enums — values (inline payloads)
- Collections (`Vec<T>`, `Map<K,V>`) — values that own heap buffers
- Strings (`string`) — immutable refcounted values (Copy)
- `any Interface` — values that own heap-allocated concrete data
- `Shared<T, S>` — one value several accessors reach; `S` says what synchronization it takes
- Closures — values that own their captured data

There's no `Box<T>` because there's no need to distinguish "heap-allocated value" from "value." Some values happen to own heap memory internally — that's an implementation detail, not a type-system concept. The allocation is visible at creation (`Vec.new()`, `Shared.new()`, `Heap(…)`), not in the type's behavior.

**Why this matters:** When everything is a value, the ownership rules apply everywhere identically. Move a `Vec` and the buffer moves. Move a `Heap` and the value it points at goes with it. Move an `any Widget` and the heap data moves. One model for owned data — the uniform rule.

**Honest carve-out: a small fixed set of language primitives with shared semantics.** `string` (with its substring view `StringView`), `Shared<T, S>`, and `Atomic<T>` are values in the ownership sense (single owner, move on assignment), but their internal semantics are refcounted or shared. `string.clone()` is a refcount bump, not a deep copy; `Shared<T>.clone()` shares access with other holders; moving a `Shared<T>` moves one reference to data that may have other references. These are not types users can define, and that set is closed on purpose — see [Shared, Rack and Heap](memory/shared-rack-heap.md) for the disciplines (`Shared`, `Rack`+`Link`, `Heap`, plus `Atomic` as adjacent) and for why I don't hand out a way to build more of them (`mem.shared-rack-heap/BX1`–`BX4`). Short version: those types don't use a secret type-system feature, they have permission to run code on assignment, on scope exit, and at borrow boundaries — three places I keep free of user code so cost stays readable and cleanup stays visible. The uniformity claim holds for user-defined types; the primitives are the exceptions you should know about.

**Design space:** This approach is called *mutable value semantics* (MVS). The core idea: ban aliasing instead of banning mutation, then provide controlled mutation through parameter modes (`mutate`) and scoped access (`with`). [Hylo](https://www.hylo-lang.org/) (formerly Val, from Google Research) pioneered this as a formal model. [Rue](https://github.com/steveklabnik/rue) (by Steve Klabnik, author of *The Rust Programming Language*) explores the same tradeoff with `inout` parameters. Swift's value types are a partial version. Where Rask differs: `with` blocks for multi-statement collection access, `Rack`+`Link` for graphs, and disjoint field borrowing for partial borrows — solutions to problems that pure MVS hits once you go beyond simple value passing. Pure MVS answers "these things point at each other" with projections, or with an index into an array that the programmer maintains by hand; the rack is that index, owned by the language and checked by it.

### 3. No Storable References

References cannot outlive their lexical scope. You can borrow a value temporarily (for the duration of a function call or expression), but you cannot store that borrow in a struct, return it, or let it escape.

**What this means:**
- No user-defined type holds a pointer to another value
- Graphs, trees with parent pointers, and self-referential structures go through a `Rack<T>`
- Dangling pointers can't happen — there's no reference to outlive anything
- Iterator invalidation is caught at the access

**The one storable reference is `Link<T>`, and the rack is why it's safe.** A link may live in a struct field, which no other reference may. It isn't an exception to the rule so much as the rule paid for differently: `rack.delete(n)` nulls every `Link<T>?` pointing at `n` before it returns, so a link to a dead node never exists to be followed (`mem.racks/RK3`). A *local* link, which the rack can't reach, is a compile error to use after the delete (RK5).

**The tradeoff:** Some patterns require explicit indirection. **The gain:** No lifetime annotations, no borrow checker fights, no runtime tracking.

**Why I chose this:** Rust's borrow checker is technically brilliant but ergonomically exhausting. After writing enough Rust, I realized that most of the complexity comes from allowing references to escape. Eliminate that, and the whole lifetime system becomes unnecessary. The indirection cost is explicit and measurable—much better than hidden complexity.

### 4. Transparent Costs

Major costs are visible in code. Small safety checks can be implicit.

**Visible (explicit in code):**
- Allocations and reallocations
- Large copies and clones
- Locks, I/O, system calls
- Cross-task communication

**Implicit (no ceremony required):**
- Bounds checks
- Following a link (it's a load — the rack keeps links valid, so nothing is checked)
- Small copies of primitive types

**The balancing act:** I want allocations visible (they're expensive), but I don't want ceremony on every array access. The rule is: if it's O(1) and cheap (a bounds check, an edge-record write), it can be implicit. If it's potentially expensive (allocation, I/O, locking), it must be explicit in the code.

### 5. Local Analysis Only

Every check the compiler runs looks at one function body at a time. No whole-program inference, no cross-function lifetime tracking, no escape analysis. What this buys is the cost of *checking*, not zero ripple: editing a private body can shift its inferred signature and force its callers to re-check. That propagation is bounded and stops at the package — the detail is in the list below.

**What this means:**
- Public function signatures fully describe their interface (explicit types required)
- Private function signatures may omit types; the function is then checked once per set of argument types its callers in the package pass — it reads their types, never their bodies
- Changing a public function's implementation cannot break external callers
- Changing a private function's body may break an internal caller whose types no longer fit it (the diagnostic names the call and the line in the body)
- Incremental compilation is *bounded propagation*, not whole-program: a private body change re-checks that function's copies, one per set of argument types it's called with, and the callers whose results changed type.
- The propagation stops at the package. Non-public items aren't visible externally, so no inferred signature can ever reach a consumer of the package (`type.gradual/GC12`).
- Compilation speed scales linearly with code size

**Clarification:** An untyped private function is the one place a caller reaches into a body: its argument types do, and nothing else of it. Each copy is still one body checked at a time, at concrete types, and the copies never leave the package. See [Gradual Constraints](types/gradual-constraints.md).

**Inference is a sketching tool, not a pillar.** Checking a private function at its callers' types means a body edit can break a caller — real action at a distance, bounded to the package but real. That's a good trade while you're exploring and a bad one in code you're maintaining, so the destination is written-out signatures, private ones included; `rask lint` flags every inferred signature and `rask lint --fix` writes the ones with a single answer (`type.gradual/GC11`). `duck interface` is the same story with the same enforcement line: a hard error where it could break someone else (`public duck interface`, `type.generics/DT1`), a warning where it can only affect you.

**Why this matters:** Rust's borrow checker does global analysis. Change one function and the ripple effects are unpredictable. I want compilation to scale linearly—doubling your codebase should double compile time, not quadruple it. Local checking plus bounded invalidation makes this possible. The bound matters: "one function = one check" is true, but "one function = one invalidation" is not — we don't claim it. What we do claim is the ceiling: the package.

### 6. Resource Types

I/O handles and system resources are resource types (linear resources): they must be consumed exactly once. You cannot forget to close a file or leak a socket.

**What this means:**
- Resource values can be read (borrowed) for inspection
- Resource values must eventually be consumed (closed, transferred, etc.)
- Forgetting to consume a resource value is a compile error

See [Resource Types](memory/resource-types.md) for full specification.

### 7. Compiler Knowledge is Visible

Information the compiler can infer should be displayed by tooling, not required in source code. Code stays minimal; the IDE shows the full picture.

**What this means:**
- Type annotations are optional when inferrable; IDE shows inferred types as ghost text
- Interface conformance is declared; inferred private bounds and duck interfaces match by shape while sketching, and the IDE shows inferred bounds and matching types as ghost text
- Ownership transfers are tracked; IDE shows move/copy decisions at use sites
- Closure captures are implicit; IDE shows capture list as ghost annotation
- Parameter modes are in signatures; `mutate` arguments are marked at call sites too (`mem.parameters/PM4`); the IDE ghosts the move on a `take` argument

**The principle:** Write intent, not mechanics. The compiler knows the mechanics—let tooling reveal them.

**Tooling contract:** IDEs SHOULD display compiler-inferred information as unobtrusive ghost annotations. This is not optional polish—it's how the language achieves clarity without ceremony.

**Honest carve-out: most code review happens where there are no ghosts.** Diffs, PR review, pastebins, grep output. Ghost text covers writing and reading in an editor; it does nothing for a reviewer staring at a unified diff — and the whole design bets on the machine-writes/human-reviews world ([design-horizon.md](design-horizon.md)), so the reviewer is the reader that matters most. The answer is that the ghost layer must be *materializable*: `rask annotate` renders any file or diff with the same information set beside each line — a read-only report, computed on demand and stored nowhere, so nothing can be committed or go stale — and its JSON output lets CI decorate a PR the way the IDE decorates a buffer ([tooling/annotate.md](tooling/annotate.md)). The contract extends: compiler knowledge may be IDE-displayed, but never IDE-locked.

Three visibility bands make the claim checkable:

| Band | What lives there | Where you can read it |
|------|------------------|----------------------|
| Source | Parameter modes on signatures **and** `mutate` at call sites (`mem.parameters/PM4`), `take`, `try`, `.clone()`, `spawn`, `ensure`, `using` on public functions | Anywhere text renders |
| Materialized metadata | moves at take call sites, closure capture mode, effects, pauses while a lock is held, capture lists, consuming match arms, inferred private signatures, receiver modes and `using` clauses | IDE ghosts; `rask annotate` everywhere else |
| IDE comfort | Inferred local types, borrow scopes, optimizer decisions, other pause points | IDE; `rask annotate --all` |

The rule that keeps the bands honest: anything that mutates, consumes, or performs I/O sits in the top two bands — never IDE-only — and so does a pause while a lock is held. Other pauses don't: a task can be preempted at any safe point anyway (`conc.runtime/P1`), so a pause marker on every I/O call tells a reviewer nothing the function's `[blocks]` doesn't.

### 8. Machine-Readable Code

Code should be analyzable by tools — linters, refactoring engines, IDE plugins — without whole-program analysis. This falls naturally out of the other principles but I'm making it explicit because it should guide future decisions.

**What this means:**
- Function signatures are self-describing specifications (parameter modes, error types, context clauses)
- Keywords carry unambiguous meaning (`try`, `take`, `mutate`, `ensure`)
- One idiomatic pattern per operation (one error model, one cleanup model, one concurrency model)
- Naming conventions encode semantics (`is_*` returns bool, `into_*` takes ownership, `to_*` allocates)

**Why it matters:** Tools that analyze code benefit from the same properties that help developers read it. Local reasoning, explicit intent, consistent patterns — these make static analysis tractable and refactoring safe.

See [Canonical Patterns](canonical-patterns.md) for conventions, naming patterns, and tooling specs.

### 9. Information Without Enforcement

The compiler tracks information the language deliberately keeps out of the type system. That information surfaces through tooling — ghost text, lints, generated docs, warnings — but never becomes a constraint that splits the ecosystem or colors function signatures.

**What this means:**
- I/O, async, and mutation effects are tracked transitively (`comp.effects`) but don't appear in function signatures and don't color call syntax. A caller of a function that does I/O writes the call the same way as a caller of a pure one.
- Purity is inferred and shown, never declared. There's no `pure` qualifier, so a pure function can call an impure one and simply stops being pure.
- IDE ghost annotations show closure captures, inferred types, pause points, and moves at take call sites — the compiler knows, the source doesn't say. (Mutation is not on this list: `mutate` is written at the call site, `mem.parameters/PM4` — a wrong reading of mutation is legal code, so it isn't left to tooling.) Outside an IDE, `rask annotate` materializes the same layer into diffs and terminals ([tooling/annotate.md](tooling/annotate.md)), so "tooling shows" doesn't quietly mean "only the IDE shows."

**There is no carve-out any more.** One used to sit here: `using Pool<T>` was declared in signatures and propagated up the call graph, because a pool is a value callees dereference and something had to thread it in. That was scope-level coloring, and it was the only coloring left in the language. Pools are gone (rask-lang/rask#908), and nothing replaced the clause — a `Rack<T>` needs no ambient context, because a `Link<T>` *is* the node rather than a ticket you redeem at a container. Nothing in a Rask signature colors it today.

**Multitasking and ThreadPool do NOT color signatures.** `using Multitasking { ... }` is a block that installs a process-global runtime; it never appears on a function signature. The compiler infers which functions transitively reach `spawn` (as internal metadata, invisible in source) and checks the caller's lexical scope; cases that static analysis can't prove fall through to a runtime panic. See [concurrency/runtime.md](concurrency/runtime.md) and [concurrency/async.md](concurrency/async.md).

**Why I chose this:** Effect systems and async/await color every call site. Rask keeps effects as metadata, so no call site is colored, and no signature is either. Runtime capabilities are a single process-level resource and don't need threading through every signature.

This principle is what makes the async model (no `async`/`await` at call sites), the purity story (no effect types), and the IDE experience (ghost annotations everywhere) coherent rather than a list of compromises. The common rule: the compiler knows, tooling shows, call syntax stays clean.

---

## The Ceremony Test

Every "should X be explicit in source?" debate has the same answer. A mark earns its place in the syntax only when **all three** hold:

1. **A wrong reading is legal code.** The compiler doesn't backstop the misreading — both interpretations compile, so a reviewer's wrong belief survives. (If the checker catches misuse anyway, the mark is redundant with the checker.)
2. **The mark is non-viral.** It attaches to one site and never propagates through signatures. The moment a mark is forced on callers because a *callee's implementation* changed, it's function coloring with different spelling.
3. **The marked case is the minority.** A mark on the common case is noise that trains readers to skip it.

Fail 1 → the checker guards it and no marker is written (a move at a `take` argument). Fail 2 → it stays metadata, with lints at the dangerous overlaps (suspension points, transitive lock acquisition). Fail 3 → opt-in warning for the teams that care (`@warn(implicit_copy)`).

The one candidate that passed all three after the fact: `mutate` at call sites — a legal wrong reading, one non-viral word, on the minority case — which is why `mem.parameters/PM4` flipped from the original design. Run future candidates through the same three questions before adding syntax *or* before assuming tooling can carry something it can't.

The ceremony test guards syntax; [DAY_ONE.md](DAY_ONE.md) guards concept count — the reading set is a one-page budget, and additions to it get the same scrutiny (`spec.metrics` RS tracks it against the validation programs).

---

## Why Not X?

### Why Not Garbage Collection?

GC languages (Go, Java, C#) are ergonomic but give you no control over when cleanup happens. You can't predict when the GC will run or how long it will pause. For games, real-time systems, or anything with latency requirements, this is a non-starter.

I want deterministic cleanup. When a value goes out of scope, it's freed immediately. No pauses, no tuning GC parameters, no wondering why your 99th percentile latency spikes.

### Why Not Reference Counting?

Ref counting (Swift, Python) solves the GC pause problem but introduces overhead on every assignment and has the cycle problem. You end up with weak references and manual cycle breaking, which brings back the same cognitive load you were trying to avoid.

I'd rather have explicit `.clone()` calls than hidden overhead on every pointer operation.

`string` — and `StringView`, its zero-copy substring — is the deliberate exception: immutable data where refcounting is safe and the ergonomic payoff is highest. The compiler aggressively elides the atomic ops (`comp.string-refcount-elision`). For mutable types, the argument stands: move semantics over hidden refcount overhead.

### Why Not Rust's Borrow Checker?

Rust's borrow checker is technically sound, but ergonomically expensive. Lifetime annotations leak into function signatures. The complexity is front-loaded—you pay for it whether you need it or not.

I took a different approach: instead of tracking reference lifetimes, make references non-storable. This eliminates the need for lifetime tracking entirely. The one reference you can store is a `Link<T>`, and it is safe because the rack that owns the node fixes up every edge at delete time rather than because a checker proved something about it. I think that's a better tradeoff.

### Why Not Manual Memory Management?

C and C++ give you full control but no safety. Use-after-free, double-free, and dangling pointers are all possible. I wanted safety without the annotation burden, which rules out manual management.

The goal was to find a sweet spot: safer than C, more ergonomic than Rust, more predictable than GC languages. You can have unsafe and assembly if you want, just like in Rust (although not as good compile time safety).

For rejected features from other languages (async/await, algebraic effects, lifetimes, supervision, scope functions), see [rejected-features.md](rejected-features.md).

### Why Not Chase the Frontier?

Higher-kinded types, dependent types, algebraic effects — the features that read as "advanced" are 1990s research, and each raises the read-time cost Rask exists to lower. The way to build for the future isn't to collect the era's buzzwords; it's to bet on who reads the code (increasingly: a machine writes, a human reviews) and hold a coherent thesis. Full argument in [design-horizon.md](design-horizon.md).

---

## Core Mechanisms

Each mechanism has its own spec with full details. This section gives the shape of the language — enough to understand how the pieces fit together.

**Bindings and syntax.** `let x = 0` for immutable, `let x = 0` for mutable. Newlines terminate statements. Functions use `func`, methods live in `extend` blocks. See [SYNTAX.md](SYNTAX.md).

**Ownership.** Every value has exactly one owner. Assignment transfers ownership (move) for non-copy types. After a move, the source binding is invalid. To keep access while passing, explicitly `.clone()`. `discard` explicitly drops a value and invalidates its binding. See [ownership.md](memory/ownership.md).

**Value semantics.** Builtin values (numbers, `string`, links) and payload-free enums copy implicitly. A struct, or an enum with payloads, moves unless its declaration says `@copies`, which is allowed only at 16 bytes or less with fields that are plain data. Tuples and fixed arrays move. An optional copies when its inside does. The cap is fixed (not configurable) for semantic stability across platforms. `@resource` requires exactly-once consumption. See [value-semantics.md](memory/value-semantics.md).

**Borrowing.** A `let` of a field or an element is a view that holds its source until its last use. A view of a struct field or array element can be read alongside anything; a view of a `Vec` or `Map` element stops that collection's elements from being written or removed until then, so writes go inline or through `with...as` blocks. Cannot be stored in structs, returned, or sent cross-task. See [borrowing.md](memory/borrowing.md).

**Parameters.** Three modes declared in the signature: borrow (default, read-only), `mutate` (mutable access, caller keeps ownership), and `take` (ownership transfer). Mutation is marked at both ends — `f(mutate x)` at the call site, receivers exempt (`mem.parameters/PM4`). Passing `mutate value.field` borrows only that field — disjoint fields don't conflict. See [parameters.md](memory/parameters.md), [borrowing.md](memory/borrowing.md).

**Collections.** `Vec<T>` for sequences, `Map<K,V>` for key-value lookup, `Rack<T>` for nodes with stable identity that reference each other (graphs, entities, scene trees). Growth operations panic on allocation failure; `try_` variants (`try_push`, `try_insert`) return the rejected value for OOM-aware code (`std.collections/C2`). `with vec[i] as entity { ... }` for multi-statement element access on a growable collection. A rack node needs no `with`: it never moves, so `n.health -= 1` is an ordinary field write. See [collections.md](stdlib/collections.md), [racks.md](memory/racks.md).

**Context blocks.** `using Multitasking { ... }` and `using ThreadPool { ... }` install a process-global slot for their lexical extent and propagate to nothing. That is the only form `using` has. There was a second one — a signature clause naming a `Pool<T>` the compiler threaded in as a hidden parameter — and it went with pools (rask-lang/rask#908), which is why no signature carries ambient context today (Principle 9). See [concurrency/runtime.md](concurrency/runtime.md).

**Error handling.** Errors are values: `T or E` is a builtin sum type with type-based branch disambiguation (no `Ok`/`Err` wrappers), `try` for propagation, two shape-specific fallbacks (`??` for absence, `catch e =>` for failure — a dropped error is always spelled `catch _ =>`), `x!` force-unwrap. `T?` is sugar for `T or none` — the optional shape — sharing the same machinery. Error types compose with `A | B` union syntax. `E` must implement `Error` (`message() -> string`, auto-derived for enums); `none` is exempt as the absent sentinel. Disjointness rule (T ≠ E) makes construction unambiguous; newtype is the escape hatch. No exceptions, no hidden control flow. See [error-types.md](types/error-types.md), [optionals.md](types/optionals.md).

**Resource cleanup.** `ensure` guarantees cleanup runs when a block exits (normal, early return, `try`). LIFO order, explicit consumption cancels it (transaction pattern). Linear resources must be consumed exactly once — compiler enforces this. See [ensure.md](control/ensure.md), [resource-types.md](memory/resource-types.md).

**Pattern matching.** `match` for multiple branches, `if x is Pattern` for single checks. Compiler infers binding modes (borrow vs take) from usage. See [enums.md](types/enums.md), [control-flow.md](control/control-flow.md).

**Closures.** Closures capture what they use. If captured data is owned, the closure can go anywhere. If captured data is borrowed, the closure is limited to that scope. Mutable captures use explicit `mutate` annotation. The compiler optimizes inline closures (iterator chains) to access the outer scope directly. IDE shows capture list as ghost annotation. `Shared<T>` provides a single-value mutable container for sharing across closures without arena ceremony — accessed via `with shared.write() as v { ... }`. See [closures.md](memory/closures.md), [sync.md](concurrency/sync.md).

**Interfaces.** Nominal by default — conformance is declared with `Type implements Interface` (one interface per block, so each block is one contract), because conformance is a semantic claim, not just a shape. `duck interface` opts into shape-matching for scratchpad work, and it stops at the package: `public duck interface` is a compile error, because a shape-matched contract crossing a package boundary is a versioning trap — your type could start or stop satisfying a stranger's interface with neither author touching a line they'd notice. Inside a package there's no stranger to protect, so staying sketched is your call: lint and `rask publish` report duck interfaces, neither blocks. Delete the keyword to harden; the compiler lists the types that already match and generates the conformance declarations. Runtime polymorphism via `any Interface` for heterogeneous collections; conversion is explicit (`value as any Interface`) — it allocates, and the cast marks where. Conformance and generic constraints are in [generics.md](types/generics.md); `any Interface` runtime dispatch is in [interfaces.md](types/interfaces.md).

**Concurrency.** `spawn {}` for green tasks (requires `using Multitasking`), `ThreadPool.spawn {}` for CPU-bound work (requires `using ThreadPool`), `Thread.spawn {}` for raw OS threads. Call sites are uncolored — no `async`/`await` — and I/O pauses the task automatically. The cost of invisible suspension: a function reading from a socket may pause mid-call, including with locks held. Lint rules and IDE `[io]` annotations partially recover that visibility; the type system does not. Pausing never breaks a lock's guarantee — a parked task still holds it, and only a panic can end a task mid-update (`ctrl.panic/LK4`); `staged()` plus a default-on warning cover the sites where that matters. `using Multitasking { ... }` is a block in the caller's scope, not a clause on a signature — the runtime is one process-level resource, so nothing has to be threaded through (Principle 9). Task handles must be joined or detached (compile error if forgotten). Channels transfer ownership: no copies, no locks. Cooperative cancellation via cancel flag checked by I/O operations. See [concurrency/](concurrency/).

**Compile-time execution.** `comptime` runs a restricted subset of Rask in the compiler's interpreter — pure computation without I/O, racks, or concurrency. Build scripts (`build.rk`) handle full-language code generation. See [comptime.md](control/comptime.md).

**Strings.** `string` (UTF-8, immutable, refcounted, Copy) plus `StringView`, its storable zero-copy substring — a view shares the source's buffer and holds a refcount on it, so parsers store views in tokens and structs without copying and without dangling. `StringBuilder` for construction (UTF-8 by construction — zero-copy `build()`). Slicing is inline; escaping the expression is an explicit conversion: `.view()` (zero-copy, pins source) or `.to_string()` (independent copy). See [strings.md](stdlib/strings.md).

**Modules.** Package = directory. Two visibility levels: default (package-internal) and `public`. Imports are qualified by default; `using` for selective unqualified access. See [modules.md](structure/modules.md), [packages.md](structure/packages.md).

**C interop.** C calls in `unsafe` blocks. Raw pointers exist only in unsafe code. At boundaries, convert between safe Rask values and C pointers. See [unsafe.md](memory/unsafe.md), [c-interop.md](structure/c-interop.md).

---

## Design Tradeoffs

I'm not pretending there aren't costs to these choices. Every design has tradeoffs—mine are intentional.

### Clone Ergonomics

**Decision:** No storable references. A view lasts until its last use, inline access for the expression. Multi-statement writes via `with`.

**Cost:** Collections (`Vec`, `Map`) and custom types that need sharing require explicit `.clone()` calls. Strings copy freely — `string` is immutable, refcounted, and Copy (16 bytes). The remaining clones concentrate at API boundaries for collections, not strings.

**Benefit:** No lifetime annotations, no borrow checker complexity, no "fighting the borrow checker" experience. The mental model is simple: values are owned, borrows are temporary.

**Comparison:**
- **Go:** Copies strings freely (implicit, GC handles memory)
- **Rust:** Requires lifetime annotations or `.clone()` to avoid moves
- **Rask:** Strings copy freely like Go. Collections use explicit `.clone()` (visible cost, no annotations)

**When this hurts:** Collection cloning in error handlers that capture context, shared configuration passed to multiple subsystems.

**When this is fine:** Most code. String-heavy code (CLI parsing, HTTP routing) has near-zero ceremony now that strings are Copy. The remaining clone calls are localized to API boundaries for collections.

### Graphs cost an edge write, not a read

**Decision:** Graph structures use `Rack<T>` + `Link<T>` (`mem.racks`). `Pool<T>` + `Handle<T>` used to do this job; both are deleted (rask-lang/rask#908).

**Cost:** Reads are free — a link is the node's address, so `node.health` is the same base+offset load any field gets. Writes are not: assigning a link into an edge writes the *target* too, because the rack records the incoming edge so delete can find it later. Measured at ~2.6 ns against ~2.9 ns for a raw pointer store.

**Benefit:** No dangling links, by construction rather than by checking. `rack.delete(n)` sets every `Link<T>?` field pointing at `n` to `none` before it returns, so the invalid state doesn't exist and a read needs no test for it (`mem.racks/RK3`, RK4). A *local* link the rack can't reach is a compile error to use after the delete (RK5), not a runtime panic.

**When to reach for a rack:** Many instances of one type that point at each other — scene trees, ECS entities, anything with cycles or parent pointers. A single value shared by several names is `Shared<T, S>`; one owner behind an indirection is `Heap<T>`.

### One Storable Reference

**Decision:** A reference cannot be stored in a struct or returned from a function, with exactly one exception: `Link<T>`, which names a node in a rack that owns it (`mem.racks/RK2`). That exception is what makes the rule payable — a graph needs stored references, and confining them to one type with one owner is what keeps the rest of the language free of lifetimes.

**Cost:** Some patterns require restructuring:
- Parent pointers → a `Link<Parent>?` field, in a rack that owns both
- String slices in structs → `StringView` (zero-copy, refcounted) or `Span` indices
- Caches holding references → own the values, hand out links

**Benefit:** Removes entire categories of bugs, by construction:
- Dangling pointers — impossible; references can't escape their scope, so there's nothing to leave behind
- Use-after-free through a link — the rack nulls every stored edge at delete (`mem.racks/RK3`), and a local link the rack can't reach is a compile error to use afterwards (RK5). There's no stale state to observe
- Iterator invalidation — same story: the rack nulls the edges it can reach, and a local link is a compile error to use
- Memory leaks — a safe program can't make one. Each value has one owner and is released with it, a linear value is consumed on every path including unwinding, nothing stores a reference, there is no `forget`, and a `Shared` can't hold its own holder (`conc.sync/SH10`), so every allocation has a release point the program's structure fixes. Rust chose not to promise this (`mem::forget` is safe there, and an `Rc` cycle leaks in safe code). The implementation is held to it by `tests/leak_gate.sh`, and `tests/known_leaks.txt` is the list of where it still falls short. The argument in full is `analysis.forest`, section 5

No lifetime annotations needed. Function signatures are simple. Reasoning about ownership is local.

**Concrete benefit — relocatable state:** Because a container preserves its slot layout, graph state can be serialized and sent across processes: every reference is written as the slot number it names and resolved back on arrival. The graph survives; a reference held across the boundary does not, so name a node with an id field if it has to be found again. See `mem.relocatable` for the full specification.

**Concrete benefit — no Pin in async:** State machines from spawn closures only hold owned values (closures can't capture borrows cross-task — mem.closures/MC3), and a link can't cross a task boundary at all (mem.ownership/T2), so nothing a task holds points into a frame that could move. `Pin` is unnecessary and tasks are plain movable values. See conc.runtime/T1.

**The fundamental choice:** I trade "hold a reference to data owned elsewhere" for "hold a reference into a container that owns it." The former requires tracking lifetimes; the latter requires naming the container. I think the explicitness is worth it.

### Comptime Limitations

**Decision:** Compile-time execution runs a restricted subset of Rask.

**Cost:** At comptime, you cannot:
- Do I/O (except `@embed_file`)
- Use racks
- Use concurrency
- Call unsafe code
- Exceed iteration/memory limits

**Benefit:** Comptime is predictable—it always terminates, never has side effects, produces the same result on every compilation.

**When this hurts:** Complex code generation that would benefit from full language features. Use build scripts (`build.rk`) for those cases.

### When to Use Rask

**Good fit:**
- Web services and APIs
- CLI tools and utilities
- Game logic (not engine internals)
- Data processing pipelines
- Embedded systems with known memory patterns

**Consider alternatives:**
- OS kernels, drivers → Need unsafe pointer manipulation (Rust, C)
- Soft real-time with nanosecond budgets → the edge-write cost on graph mutation may matter (C++, Rust)
- Scripting/prototyping → GC languages are faster to write (Python, Go)
- Maximum raw performance → Manual memory control needed (C++, Rust, Zig)

I'm targeting the "90% of code" that doesn't need pointer-level control but benefits from memory safety and low ceremony. If you're writing an OS kernel or a real-time audio engine with nanosecond budgets, Rask might not be the right tool. But for most applications—web services, CLI tools, games, data pipelines—I think the tradeoffs make sense.

---

## Limitations

I'm upfront about what Rask doesn't do well:

1. **Explicit cloning:** Collections and large values require explicit cloning to share access (strings are Copy — no cloning needed)
2. **Graphs need a container:** self-referential structures live in a `Rack<T>` and reference each other by `Link<T>`, not by bare pointers
3. **No shared mutable references:** Cross-task data sharing uses channels (ownership transfer), `Shared<T, S>` (`with`-based scoped access), or explicit synchronization
4. **Unsafe for low-level code:** OS/kernel work requires unsafe blocks with raw pointers

These aren't accidents—they're deliberate tradeoffs to achieve safety without annotations.
