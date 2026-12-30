# Holy Grail Language Metrics V2.0

**Goal:** A language that eliminates abstraction tax while covering 80%+ of real-world use cases.

These metrics are how I measure whether the design actually works. If Rask doesn't hit these targets, it's just another language—not worth building.

---

## Core Metrics

### 1. Transparency Coefficient (TC)
```
TC = (Apparent Operations) / (Actual Operations)
Target: TC ≥ 0.90
```

I want major costs visible in the code. Small O(1) safety checks can be implicit—I'm not going to make you write ceremony for bounds checks.

**Visible (require explicit syntax):**
- Allocations, reallocations
- Locks, I/O, syscalls
- Large copies

**Implicit OK (don't require ceremony):**
- Bounds checks
- Null/generation checks
- Small safety validations

**Examples:**
- ✅ `arena.users[42]` - clearly base + offset
- ✅ `vec.push(x)` - bounded vec, no realloc possible, check is implicit
- ✅ `entity.target.health` - generation check implicit, not in your face
- ❌ `vec.push(x)` on unbounded vec - hides possible allocation

---

### 2. Mechanical Correctness (MC)
```
MC = (Impossible Bug Classes) / (10 Common Bug Classes)
Target: MC ≥ 0.90

Bug Classes: use-after-free, double-free, data races, null deref,
buffer overflow, memory leaks, stale references, type confusion,
uninitialized reads, integer overflow
```

Bugs must be impossible by construction, not just caught at runtime. That's the whole point.

---

### 3. Use Case Coverage (UCC)
```
UCC = Σ (weight × expressibility_score)
Target: UCC ≥ 0.80

Weights:
- Web services:    30%
- CLI tools:       20%
- Data processing: 15%
- Desktop apps:    15%
- Embedded:        10%
- Game engines:     5%
- OS kernels:       5%

Expressibility:
- 1.0 = Natural and idiomatic
- 0.7 = Possible but verbose
- 0.4 = Requires workarounds
- 0.0 = Cannot express
```

**Test: 10 Canonical Programs**
1. HTTP JSON API server
2. grep clone
3. Log aggregation pipeline
4. Text editor
5. Sensor data processor
6. 3D renderer
7. Network packet router
8. Compiler
9. Database
10. Real-time game loop

---

### 4. Predictability Index (PI)
```
PI = % of code where programmers can predict:
  - Memory layout (±20%)
  - Execution time (±1 order of magnitude)
  - Resource usage
  - Failure modes

Target: PI ≥ 0.85
```

**Measure:** User studies with intermediate programmers.

---

### 5. Ergonomic Delta (ED)
```
ED = (Effort in Rask) / (Effort in Best-in-Class)

Compare against WHICHEVER language is simplest for that task:
- Web services: Go, Kotlin, TypeScript
- CLI tools: Python, Ruby, Go
- Data processing: Python, Julia, Elixir
- Systems: Zig, Odin, C3
- Games: Jai, Odin, C#
- Embedded: Zig, C, Forth

Target: ED ≤ 1.2 vs the simplest alternative for that use case
```

**Critical:** I want Rask to feel natural. I compare against whatever language solves each problem most elegantly—not just Rust/Go. If Python is simpler for a CLI tool, that's the bar.

**Measure via:**
- Lines of code for equivalent functionality
- Number of error handling sites
- Nesting depth for common patterns
- Annotations/declarations required

**Inspiration welcome from:** Swift (optionals), Zig (comptime), Odin (context), Jai (metaprogramming), Vale (regions), Koka (effects), OCaml (inference), Elixir (pipes), Nim (macros)

---

### 6. Syntactic Noise (SN) - NEW
```
SN = (Ceremony tokens) / (Logic tokens)
Target: SN ≤ 0.3 (at most 30% overhead)

Ceremony: error handling, type annotations, lifetime markers,
          capacity declarations, explicit unwrapping
Logic: actual computation, data transformation, control flow
```

**Examples:**
- ✅ `users.get(id)?.name` — minimal ceremony
- ❌ `users.get(id) or { return none }.name or { return none }` — ceremony dominates
- ✅ `for user in users { ... }` — clean iteration
- ❌ `users.lock(ref) { |user| ... } or continue` — nested callback noise

I target SN ≤ 0.3 because error handling shouldn't dominate the actual logic.

**Red flags (auto-fail if common patterns require):**
- `or` clause on >50% of lines
- Nesting depth >2 for single operations
- Error handling longer than happy path

---

### 7. Reading-Set Size (RS)

```
RS = distinct language concepts required to READ the five validation programs
Target: every concept used is on DAY_ONE.md, and DAY_ONE.md stays one page (~13 concepts)
```

SN measures noise per line; RS measures how much language lives in your head. They fail independently: a language can be token-quiet and still demand twenty concepts to read a web handler.

What counts is the *reading* set — concepts a reader must already know to not misread the code. Opt-in machinery (`comptime`, `unsafe`) and rules that arrive as a self-explaining compile error (linearity, a stale link) don't count against RS. Concepts that appear in ordinary code do.

**Appearing in a type is not an exemption.** This paragraph used to grant one — "concepts that announce themselves in types (`Rack<T>`, `Shared<T>`) don't count" — and that made RS unfailable, because a container is exactly the thing that appears in a type. It also contradicts the sentence above it: a type name tells a *writer* what they chose, and tells a reader who has never met `Link<T>` nothing. Someone reading `game_loop` without item 13 will assume a deleted node leaves a dangling reference, which is the misreading RS exists to count.

**Measurement:** audit the five validation programs against [DAY_ONE.md](DAY_ONE.md). Every construct in them must be on the page.

**Last run:** 2026-09-21, and it was the first. Three of five failed — `http_api_server` on `Shared`, `game_loop` on `Rack`/`Link`/`deleting`, `text_editor` on `Pool`/`Handle`. Neither program could be rewritten out of it, so the page grew by one concept (item 13, containers you reach through). `grep_clone` and `sensor_processor` were already clean. Re-run this when a validation program changes or `DAY_ONE.md` does.

**Red flags:**
- A validation program uses a concept not on DAY_ONE.md → either the page grows (a budget decision, Ceremony-Test scrutiny) or the program gets rewritten — the same discipline as the Go-length litmus
- DAY_ONE.md exceeds one page
- A new feature's docs say "commonly used" and it isn't on the page — those two claims conflict

---

### Bookkeeping Lines (BL)

BL = lines in a validation program that exist only to satisfy the language: flags that defer a death, staging vectors, a struct that copies another to get it out of a borrow, a counter standing in for "the channel is closed". Lines that do the program's work don't count, and neither does a missing helper the program could write itself.

**Measurement:** read each of the five programs and list the lines. The method is the one [fourth-option-in-practice.md](analysis/fourth-option-in-practice.md) used for `game_loop`. A line that stays gets an issue, or the cost gets written into the spec as owned. Advice to avoid a feature is never the answer.

**Last run:** 2026-12-29, the first (#1188). Before is the count when the audit started, after is what survived it.

| Program | Before | After | What's left |
|---|---|---|---|
| grep_clone | 0 | 0 | |
| http_api_server | 12 | 0 | `UserResponse` copied `User` field by field out of each `with` block; `.clone()` does it |
| text_editor | 9 | 5 | explicit `i32`→`i64` conversions at `Vec` indexing, because the program counts lines in `i32`. Rask has no implicit widening, on purpose |
| game_loop | 25 | 2 | an `else` repeating the shot's delete: the enemy and shot go together in one `delete_all`, the shot alone in a `delete` (#2730) |
| sensor_processor | 14 | 0 | a count-based drain loop where the channel closing ends the loop, and push loops filling ring buffers a repeat literal builds |

### 7. Innovation Factor (IF)

**Qualitative:** Must enable patterns impossible or 10× harder in existing languages.

---

### 8. Runtime Overhead (RO)
```
RO = (Rask runtime cost) / (Equivalent C/Rust cost)
Target: RO ≤ 1.10 for hot paths
        RO ≤ 1.50 for cold paths
```

Zero-cost abstractions preferred. Runtime costs must be **opt-in**.

**Acceptable (implicit):** bounds checks, null checks, generation checks

**Must be opt-in:** GC, RC, deep copies, runtime capability checks

**Red flags (auto-fail):**
- Mandatory GC/RC for all allocations
- No zero-copy path for message passing
- Hidden allocations in basic operations

---

### 9. Compilation Speed (CS)
```
CS = (Rust compile time) / (Rask compile time)
Target: CS ≥ 5× faster than Rust
```

No whole-program analysis. Module-local inference only. I've waited too long for Rust to compile—I want build times that scale linearly.

**Red flags (auto-fail):**
- Whole-program escape/borrow analysis
- Compile time growing superlinearly with codebase size

---

## Success Criteria

```
TC ≥ 0.90 AND MC ≥ 0.90 AND UCC ≥ 0.80 AND PI ≥ 0.85 AND ED ≤ 1.2 AND SN ≤ 0.3 AND RO ≤ 1.10 (hot) AND CS ≥ 5× Rust AND IF is HIGH
```

**Hard requirement:** Must feel lighter than the status quo for systems programming. If it doesn't, what's the point?

**The goal:** A language where safety is the default but doesn't feel like a tax. I draw inspiration from anywhere—the best ideas often come from unexpected sources (Erlang's supervision, Forth's simplicity, APL's notation, Lisp's macros, ML's types).

**Not bound to:** Rust's borrow checker, Go's simplicity, C's model. These are data points, not constraints. I'm trying to find a better tradeoff.

**The holy grail:** Memory safety that doesn't feel like memory safety. The programmer thinks about their problem, not the language.

---