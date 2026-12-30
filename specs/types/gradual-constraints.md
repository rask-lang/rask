<!-- id: type.gradual -->
<!-- status: decided -->
<!-- summary: Non-public functions may omit types while sketching; each set of argument types gets its own checked copy, explicit signatures are the steady state -->
<!-- depends: types/interfaces.md, types/generics.md -->

# Gradual Constraints

Non-public functions may omit parameter types, return types, and bounds. A parameter with no type takes whatever its caller passes, and the function is checked once for each set of types it's called with. Public functions require full explicit signatures.

**This is a prototyping ergonomic, not a pillar.** Written-out signatures are the steady state; omitting them is for code you're still sketching. The three-level ladder below runs *toward* explicit, and the destination is Level 3 — a module you consider finished has its signatures written down, even the private ones.

The model is a template, not a solved signature. `func count(items) { return items.len() }` doesn't have one type that the compiler works out from the body. It has a copy per type that reaches it — `count` at `Vec<i32>`, `count` at `Vec<string>` — and each copy is an ordinary concrete function, checked like one. Nothing about it needs to be predicted: if the body makes sense for what you passed, it compiles.

The tradeoff is the one templates always make. A private function's behaviour depends on what its callers pass, so an error can sit inside a body and be caused by a call somewhere else, and editing the body can break a caller. That's a fine price while you're exploring, when the "callers" are three functions you wrote ten minutes ago and the compiler names the one that broke. It's a bad price in code you're maintaining, which is why the ladder ends in written signatures.

Two things bound the damage in the meantime. Copies never cross a package (GC12), and the compiler names every caller a body edit breaks. `duck interface` (`type.generics/DT1–DT4`) is the same story with the same enforcement line: a hard error where the looseness could reach someone else's code (`public duck interface`), a warning where it can only affect you (GC11, DT2, DT3).

## Core Rules

| Rule | Description |
|------|-------------|
| **GC1: A parameter takes the caller's type** | A parameter with no written type takes the type of the argument at each call. Each distinct set of argument types gets its own copy of the function, checked as if those types had been written in the signature. Calls with the same types share one copy |
| **GC2: Return type per copy** | Each copy's return type is the unified type of its return expressions. Incompatible returns are a compile error in that copy. Two copies may return different types: `first(ints)` is an `i32`, `first(strs)` a `string` |
| **GC14: Literals take the copy's types** | An unsuffixed literal is typed in the copy it sits in, by whatever it meets there. In `func double(x) { return x * 2 }`, the `2` is an `f64` in the `f64` copy and an `i32` in the `i32` copy. In `func fact(n) { if n <= 1 { return 1 } return n * fact(n - 1) }` the returned `1` meets the other return and takes `n`'s type. A literal that meets nothing takes its usual default (`func get_port() { return 8080 }` is `-> i64`) |
| **GC4: Additive annotations** | A written type applies to every copy. `func scale(xs, k: f64)` makes one copy per type of `xs`, all with `k: f64`. A body that contradicts a written type is an error at the function, not at a caller |
| **GC5: Public enforcement** | `public` functions must have full type annotations and interface bounds |
| **GC6: Reads the body and the call** | A copy is checked from the function's body and the call that made it: the argument types, and for an argument whose type is still open, what the call's surroundings settle it to (GC22). Never the caller's other statements, never whole-program analysis, and never past the package (GC12) |
| **GC11: Explicit is the steady state** | Inferred signatures are a sketching affordance. `rask lint` flags them (`tool.lint/I4`) and `rask publish` reports a count (`struct.build/PB9`). Never a hard error — every copy is fully checked, and a package may legitimately ship with inferred internals |
| **GC12: Copies stop at the package** | A non-public function is only called from its own package (`struct.modules/CM3`), so every copy of it is made for a caller in that package. A body edit re-checks each copy, and a copy that no longer checks names the caller that made it. No external consumer can be affected, ever |
| **GC15: Errors name the call that made the copy** | An error inside a copy is reported at the call that made it, with the line in the body as the cause: "`count(ages)` doesn't check: inside `count`, `Map<string, i32>` has no method `first`". If every copy fails at the same line, it's reported once, at that line |
| **GC16: Recursion must close** | A recursive call may make a copy at another type: `count_digits(s)` at `string` calling `count_digits(s[1..])` makes one copy at `StringSlice`, which calls itself at `StringSlice` and stops. It's an error only when the types keep growing — a copy made inside a recursion whose parameter type contains that parameter's type in a copy above it on the chain (`f(x)` calling `f([x])`: `i64`, `Vec<i64>`, `Vec<Vec<i64>>`, …). The error asks for the parameter's type to be written. Mutual recursion follows the same rule around the cycle |
| **GC17: An uncalled function is checked where it can be** | With no callers there are no copies. The body's names still resolve, and anything that doesn't depend on an untyped parameter is checked. What depends on one waits for a call. The function is reported as unused, like any other |

| Principle | Rule |
|-----------|------|
| Public = explicit | `public` functions MUST have full type annotations and interface bounds |
| Private = flexible *while sketching* | Non-public functions MAY omit parameter types, return types, and/or bounds. Writing them out is what "done" looks like (GC11) |
| Annotations are additive | Written types apply to every copy; the rest follows the caller |
| One copy per type | Copies are monomorphization done before checking instead of after. Codegen sees ordinary concrete functions |

## Inference Levels

Level 3 is where a module ends up. Levels 1 and 2 are the road there — deliberately temporary, and useful exactly as long as the code is still moving.

**Level 1 — Fully inferred (sketching; temporary by design):**

<!-- test: skip -->
```rask
func find_best(items, score_fn) {
    mut best = items[0]
    for i in 1..items.len() {
        if score_fn(items[i]) > score_fn(best) {
            best = items[i]
        }
    }
    return best
}
// One copy per (items, score_fn) pair it's called with.
```

**Level 2 — Partially annotated (solidifying; still in motion):**

<!-- test: skip -->
```rask
func find_best(items: Vec<Record>, score_fn) -> Record {
    mut best = items[0]
    for i in 1..items.len() {
        if score_fn(items[i]) > score_fn(best) {
            best = items[i]
        }
    }
    return best
}
```

**Level 3 — Fully explicit (the steady state):**

<!-- test: parse -->
```rask
public func find_best<T: Copy, U: Comparable>(items: Vec<T>, score_fn: |T| -> U) -> T {
    mut best = items[0]
    for i in 1..items.len() {
        if score_fn(items[i]) > score_fn(best) {
            best = items[i]
        }
    }
    return best
}
```

`public` forces Level 3 (GC5). Nothing forces it on a private function — but that's where a hardened module lands, and the "Make signature explicit" quick action gets you there in one keystroke per function. Once the signature is written, the body is checked once against it, and editing the body can no longer break a caller: a body change that contradicts the signature is an error at the function.

## Copies

| Rule | Description |
|------|-------------|
| **GC18: Keyed by argument types** | A copy is identified by the function and the settled types of its untyped parameters (GC22). `count(a)` and `count(b)` with `a`, `b` both `Vec<i32>` are one copy. A generic function with an untyped parameter is copied per call too, keyed also by what the call binds its type parameters to, and the copy is checked with each type parameter meaning that type: `func put<T>(take a: T, mutate xs) { xs.push(a) }` called with an `i64` and a `Vec<i64>` checks `xs.push(a)` with `T` as `i64`. A method's own type parameters work the same way, beside its block's, which come with the receiver. The body is also checked once with `T` as written, so it still uses only what `T`'s bounds give (GC23): `a.x` on an unbounded `T` is an error whatever the calls pass |
| **GC19: A copy is a concrete function** | Inside a copy every untyped parameter has the type the call gave it. Method calls, operators, field access and indexing resolve exactly as in a function written with those types |
| **GC20: Order doesn't matter** | Which call is checked first never changes the result. A copy's return type can feed another call's argument, so the compiler keeps making copies until no call needs a new one; GC16 is what makes that end |
| **GC21: A closure is its function type** | A closure argument contributes its function type, `func(i32) -> i32` (`type.functions`). Function types are structural, so two closures with the same parameter and return types share a copy and two with different ones make two |
| **GC22: The call and the copy settle each other** | An argument whose type is still open at the call — an unsuffixed literal, `Vec.new()`, `[]`, `none`, a closure with unwritten parameter types — is settled together with the copy, as if the body's uses of that parameter were written at the call. `clamp(temp, 0, 1)` with `temp: f64` and a body comparing `x < lo` makes the copy at `(f64, f64, f64)`. `let n: u16 = double(4000)` makes the copy at `u16`, because the result has to be a `u16` and `double` returns `x`'s type. `apply(\|v\| v + 1, 3)` gives `v` the type of the `3`. What nothing settles takes its usual default. Only open types are settled this way: an argument whose type is already known picks the copy, and the result is then checked against what the call expects, as for any function |
| **GC23: A type parameter makes one copy** | Inside a generic function, passing a `T` to an untyped parameter makes a copy at `T`, checked with `T`'s bounds like the generic itself. `func total<T: Numeric>(xs: Vec<T>) { return sum(xs) }` makes `sum` at `Vec<T>`; the body of `sum` may use what `Numeric` gives `T` and nothing else. Each instantiation of `total` reuses that one copy |
| **GC24: A conformance method takes the interface's types** | A method written inside a `T implements I` block that leaves a parameter or return type out takes the type the interface declares for it. It's one method, not a template: dynamic dispatch through `any I` needs a single signature. Only the type is filled, never the mode: an interface's `take v: Vec<i64>` is answered by `take v`. A method in the type's body or `extend` block keeps what it wrote, so an empty `T implements I {}` claiming an untyped one is refused (E0888) and the fix is to write the type there: a claim on another line mustn't change a method's type. A method whose parameter count differs from the interface's gets nothing filled in, and the conformance is refused. A duck interface has no block to fill from, so an untyped method never matches one |

<!-- test: skip -->
```rask
func count(items) {
    return items.len()
}

func is_empty(items) {
    return items.len() == 0
}

func double(x) {
    return x * 2
}

func main() {
    let ints: Vec<i32> = [1, 2, 3]
    let names: Vec<string> = ["a", "b"]
    let ages: Map<string, i32> = Map.new()
    count(ints)      // copy: (Vec<i32>) -> usize
    count(names)     // copy: (Vec<string>) -> usize
    count(ages)      // copy: (Map<string, i32>) -> usize
    count("hello")   // copy: (string) -> usize
    is_empty(names)  // copy: (Vec<string>) -> bool; the `0` is a usize
    double(21)       // copy: (i64) -> i64
    double(1.5)      // copy: (f64) -> f64
}
```

## Hardening a Module

Nothing about hardening is manual archaeology — the compiler knows every copy, so writing the signature down is a tooling operation.

| Step | What it does |
|------|--------------|
| "Make signature explicit" (per function) | One copy: writes its types. Several: writes a type parameter wherever the copies differ and the bound the body needs of it (IS2), plus the return type, error union and self mode |
| `rask lint --rule idiom/inferred-signature` | Lists every non-public function still relying on inference |
| `rask publish` | Reports the remaining count (`struct.build/PB9`) — informational, never blocking |

Hardening is where the sketch gets pinned down, and it can surface a decision you'd been deferring: what the copies have in common becomes a named interface only when exactly one visible interface covers it, otherwise you pick or define one (IS2). That's the point. The interface name is the contract; the copies were carrying a set of examples instead.

### Blast radius (GC12)

An inferred private signature is not an unbounded hazard, and the spec shouldn't be read as claiming otherwise:

- **Never crosses a package.** Non-public items aren't visible externally, so every copy belongs to a caller in the same package. A private body change recompiles the package and nothing beyond it (`struct.modules/CM3`).
- **Bounded by what's called.** A body edit re-checks the copies that exist — one per distinct set of argument types in the package, the same set codegen instantiates anyway.
- **Always named.** When an edit breaks a copy, the diagnostic names the call that made it and the line that changed (GC15). Nothing fails silently.
- **Bounded by choice.** Write the signature out and the body is checked once, against it, permanently.

`CORE_DESIGN.md` principle 5 states the same bound from the language side — local checking plus *bounded* propagation, not "one function = one invalidation."

## Error Messages

```
ERROR [type.gradual/GC5]: public function requires explicit type annotations
   |
1  |  public func process(data, handler) {
   |                       ^^^^  ^^^^^^^ add type annotations

   Called in this package as:
     process(Vec<Record>, |Vec<Record>| -> Record) -> Record

   hint: apply suggested signature? (IDE quick action)
```

```
ERROR [type.gradual/GC15]: `count(ages)` doesn't check
   |
14 |      count(ages)
   |      ^^^^^^^^^^^ makes a copy of `count` with `items: Map<string, i32>`
   |
 3 |      return items.first()
   |                   ^^^^^ `Map<string, i32>` has no method `first`

   note: `count` also works with `Vec<i32>` (line 12) and `Vec<string>` (line 13).
FIX: pass a type with `first()`, or write `items`' type to say what `count` takes.
```

```
ERROR [type.gradual/GC4]: explicit annotation conflicts with body usage
   |
3  |  func transform(x: i32) {
   |                     ^^^ annotated as i32
5  |      x.display()
   |        ^^^^^^^^^ i32 does not have method 'display'

FIX: Change parameter type, or remove the .display() call.
```

```
ERROR [type.gradual/GC16]: `nest` calls itself at a growing type
   |
2  |  func nest(x) {
4  |      return nest([x])
   |             ^^^^^^^^^ `x` is an `i64` here, so this makes a copy with
   |                       `Vec<i64>`, which makes one with `Vec<Vec<i64>>`, ...

FIX: write the type of `x`.
```

```
WARNING [tool.lint/I4]: `scan` relies on an inferred signature
   |
34 |  func scan(input, pos) {
   |            ^^^^^  ^^^ called as: (string, usize) -> Token?
   |
WHY: inference is fine while code is moving; once it's reviewed, a body
     edit here can change what a caller elsewhere in the package means.

FIX: "Make signature explicit", or @allow(idiom/inferred-signature).
```

## Auto-Generics: Single Letters Only

| Rule | Description |
|------|-------------|
| **PC1: Single letters are type params** | A single uppercase letter in a signature type position (`T`, `U`, `K`, `V`, …) is always a type parameter — resolved without scope lookup, so imports can never change a signature's meaning. Explicit `<T>` stays optional |
| **PC2: Other names must resolve** | Any name longer than one letter in a signature must name a declared type. Unknown name is an immediate error with a "did you mean" suggestion — a typo never silently becomes a generic, and never silently becomes nothing |
| **PC3: Single letters reserved** | Declaring a struct, enum, interface, union, or type alias with a single-letter name is a compile error |
| **PC4: A declared parameter has a name of its own** | A type parameter written in `<…>` can't reuse the name of a type in scope where it's written: one its package declares, or one it imports from another package. `func f<Meters>(m: Meters)` next to a `struct Meters` is a compile error; which of the two `Meters` means would otherwise depend on what else is declared. A dependency answers to its own names, never the app's. A stdlib type's name is fine (`func first<Output>(…)`): the program never wrote that type, and the parameter wins |

Signature positions: function parameters, return types, struct fields, enum payloads.

<!-- test: skip -->
```rask
// Single letter: type parameter, no <T> declaration needed
func swap(take a: T, take b: T) -> (T, T) { return (b, a) }

// Longer unknown names error where the typo is...
func load(c: Confg) -> i32 { }
// ERROR [type.gradual/PC2]: unknown type `Confg` — did you mean `Config`?

// ...whatever their case. `str` isn't a Rask type; the string type is `string`.
func label(s: str) -> i32 { }
// ERROR [type.gradual/PC2]: unknown type `str` — did you mean `string`?

// ...descriptive type parameters use an explicit list
func map<Item, Output>(items: Vec<Item>, f: |Item| -> Output) -> Vec<Output> { }

// Gradual: omit the type entirely, each call makes a copy
func identity(x) { return x }
// identity(3) checks a copy (i64) -> i64; identity("a") one (string) -> string
```

## Error Union Inference

Error return types are inferred like any other return type — the compiler collects error types from all `try` calls and bare error-typed returns in the body. Three annotation levels from least to most explicit:

| Rule | Description |
|------|-------------|
| **GC7: Error union from body** | `try` calls and bare error-typed return expressions contribute to the inferred error union |
| **GC8: Public errors explicit** | Public functions must declare error types explicitly (same as GC5) |

<!-- test: skip -->
```rask
// Fully omitted — both success and error types inferred
func load_config(path: string) {
    let text = try read_file(path)     // contributes IoError
    let config = try parse(text)       // contributes ParseError
    return config
}
// Inferred: -> Config or (IoError | ParseError)

// Partial: `or _` — success type explicit, error union inferred
func load_config(path: string) -> Config or _ {
    let text = try read_file(path)     // contributes IoError
    let config = try parse(text)       // contributes ParseError
    return config
}
// LSP ghost text: -> Config or (IoError | ParseError)

// Public: must be fully explicit
public func load_config(path: string) -> Config or (IoError | ParseError) {
    let text = try read_file(path)
    return try parse(text)
}
```

See `type.errors/ER23–ER25` for full rules.

## Self Mode Inference

Private methods can omit the `self` mode modifier. The compiler infers it from how `self` is used in the body.

| Rule | Description |
|------|-------------|
| **GC9: Self mode from body** | `self` only read → borrow (default). `self` fields written → `mutate self`. `self` moved/consumed → `take self` |
| **GC10: Public self explicit** | Public methods must declare self mode explicitly (API contract) |

<!-- test: skip -->
```rask
extend Player {
    // Private: self mode inferred as mutate (writes to self.health)
    func damage(self, amount: i32) {
        self.health -= amount
    }
    // Ghost label (tool.annotate): damage: (mutate self, i32)

    // Private: self mode inferred as take (the inventory moves into Stats)
    func into_stats(self) -> Stats {
        return Stats(health: self.health, items: self.inventory)
    }
    // IDE ghost text: func into_stats(take self) -> Stats

    // Public: must be explicit
    public func heal(mutate self, amount: i32) {
        self.health += amount
    }
}
```

Inference rules:
- Read-only access to any `self` field → borrow (unchanged from default)
- Write to any `self` field → `mutate self`
- Move of `self` or a non-Copy field (returned, directly, through a local bound to it or as a branch of a returned `if` or `match`; or put in a struct, tuple, array or enum variant), or a call to a `take self` method on `self` or on such a field → `take self`. A `@resource` receiver is inferred the same way
- Conflict (read in one branch, write in another) → `mutate self` (conservative)

## Edge Cases

| Case | Rule | Handling |
|------|------|----------|
| Recursive functions | GC16 | A recursive call may make copies at other types; an error only when the types keep growing |
| Mutual recursion | GC16 | Same rule, around the cycle |
| Closures | GC21, GC22 | A closure argument contributes its function type; closures with the same type share a copy. Unwritten closure parameter types are settled with the copy |
| Generic function calls an untyped helper | GC23 | One copy at the type parameter, checked with its bounds |
| Method in a `T implements I` block | GC24 | Untyped parts take the interface's declared types |
| Open arguments (`[]`, `Vec.new()`, literals) | GC22 | Settled together with the copy; what nothing settles takes its default |
| `any Interface` | GC1 | An `any Interface` argument makes a copy at `any Interface`. Dynamic dispatch is never introduced by inference |
| `comptime` parameters | GC5 | Must be explicit — compilation requires them upfront |
| Empty function body | GC1 | Every copy trivially checks; return type is `()` |
| No callers | GC17 | Names resolve; what depends on an untyped parameter waits for a call |
| Multiple return types | GC2 | Incompatible branch types produce compile error |
| `extern` functions | GC5 | Must have full explicit signatures (C ABI requires it) |
| Private function with `try` | GC7 | Error union inferred from body |
| Private method writing to `self` | GC9 | `mutate self` inferred |
| Private method consuming `self` | GC9 | `take self` inferred |
| Public method omitting self mode | GC10 | Compile error — must be explicit |
| Inferred non-public signature | GC11 | Lint warning (`tool.lint/I4`), reported again by `rask publish` — never blocking |
| Body edit breaks a copy | GC12, GC15 | The call that made the copy is named; nothing outside the package can be affected |
| Inferred helper called by another inferred helper | GC20 | The outer copy's types make the inner copy; an error deep in the chain names the outermost call in the package |

---

## Appendix (non-normative)

### Rationale

**GC1 (copies, not a solved signature):** When sketching, focus is logic, not types. The earlier design solved one signature per function from its body: an operator gave a bound (`x * 2` meant `T: Numeric`), a method call with no interface behind it pinned the parameter to the first caller's type, and literals picked defaults. Each rule was defensible and together they were unpredictable — `count(ints)` then `count(names)` failed with "expected `i32`, found `string`" in a program that reads fine, and the fix (#1141) needed the body to know what `len` returns before it knew what `items` was. A body checked once, before any caller says what its parameter is, can't know that, so the ladder of rules was answering a question that has no answer from the body alone.

Checking a copy per type asks the question where it has one. The rule a sketcher has to hold is one sentence — the parameter is whatever you passed, and the body has to make sense for it — and every case the old rules split (operators, methods, literals, comparisons on a method's result) falls out of it. The cost is GC6 and GC15: callers' types reach the body, and an error can be caused by a call elsewhere. Both stay inside the package (GC12), and both end when the signature is written.

**GC5 (public enforcement):** `public` means "visible to external consumers." Explicit types at this boundary are natural — API contracts should be spelled out. Private functions are implementation details where inference reduces noise.

**GC6 (what reaches a body):** A copy is checked from one body and a list of argument types. It never reads a caller's body, never does whole-program analysis, never crosses a package. The work is one check per copy, and the copies are the instances codegen would make anyway, so checking cost grows with what's called, not with the call graph's shape.

**GC11 (why a lint and not a rule):** The honest objection to gradual constraints is that a private function's signature living in its body means a body edit is an API edit — action at a distance, in a language whose fifth principle is local analysis. The answer isn't that the objection is wrong; it's that inference is scoped to where the tradeoff is worth taking. While you're sketching, "the signature follows the code" is the feature. Once the code stops moving, it's a liability, so hardening means writing the signatures down, and the ladder's endpoint (Level 3) is the framing rather than a footnote on a progression.

Why a warning rather than a gate: an inferred private signature cannot break anyone outside the package (GC12), so there's nothing for a publish check to protect. Gating it would be ceremony without a victim, and would forbid a legitimate shape — a small published package whose internals are genuinely still in flux. The same test applied to `duck interface` puts the hard error at `public` (`type.generics/DT1`), where a stranger's code is genuinely at risk, and leaves package-internal duck interfaces reported rather than blocked (`type.generics/DT2`). One rule for both: enforce where it protects someone else, inform where it doesn't.

The lint has no package scope. A lint only runs when asked, so a scratch directory is quiet without a knob; a scope keyed on publish metadata would also have kept it quiet in every application, which is most reviewed code. A project gates on it by running `rask lint` in CI.

**GC12 (bounded invalidation):** Named as its own rule because "a copy reads one body" (GC6) and "an edit only affects one function" are different claims, and only the first is true. A body edit re-checks every copy, and a copy can fail because of a type its caller passed. The package boundary is a hard ceiling on it: every copy was made for a caller the same author owns.

**GC16 (recursion must close):** Without it, `f(x)` calling `f([x])` makes copies forever. A depth cap would end it at an arbitrary number with an arbitrary error. Requiring every recursive call to land on its own copy would be simpler to state, but it rejects ordinary code: a function on a `string` that recurses on `s[1..]` reaches itself at `StringSlice`. "The types keep growing" is the case that never ends, it's what a person sees when they read the error, and the fix is the same as everywhere else: write the type.

**GC22 (settling both ways):** Without it, copies need every argument's type known at the call, and sketch code is full of arguments that aren't: `clamp(t, 0, 1)` on a float, `fill(Vec.new())`, a closure with `|v|`. The alternative was suffixes at call sites (`0.0`, `Vec<i64>.new()`), which is the ceremony the feature exists to remove. Settling stays local: it reads the one call and the one body, the same information a written signature would have carried, and an argument with a known type is never re-typed by the body.

**GC23 (a type parameter is one copy):** A generic function is checked once, against its bounds, so it can't know which concrete type a helper will see. Making the helper's copy at `T` keeps that: the helper gets checked once against the same bounds, and the generic's promise (its body works for every `T` that meets them) still holds.

**PC1–PC3 (single letters only):** The original rule made *any* unknown PascalCase name a type parameter. Two failure modes: a typo'd type name (`Confg`) silently became a generic and surfaced later as a confusing constraint failure at some call site, and adding or importing a type could silently flip an existing signature from generic to concrete — action at a distance from an import. Single letters close both. Typos are multi-letter, so they error early with a suggestion; single letters never consult scope, so a signature means the same thing no matter what's imported. The `swap(a: T, b: T)` idiom — linking two parameters without ceremony — survives, and descriptive names are one `<Item, Output>` away. Gradual constraints already cover the "just let me sketch" case by omitting types entirely.

**PC2 covers lowercase names too.** It used to say "PascalCase", because the rule
was written against the generics confusion, where case is exactly what separates a
type parameter from a type. But a lowercase name that names nothing isn't a
generics question at all — it was simply unchecked, so `func f(x: uszie)`
type-checked and failed later at the use site, on a type that was never real.
`str` got into two proposed specs that way (#966). The rule's own reason — a typo
never silently becoming something else — applies whatever the case, so the case
requirement is gone. Length is still the test: a single uppercase letter is a
type parameter (PC1), anything longer must resolve.

**Ergonomic Delta:** Without gradual constraints, Rask private code needs more annotation than Go or Kotlin. With them, private code matches or beats ceremony of dynamically-typed languages while keeping full static checking.

### Patterns & Guidance

**Prototype-to-production pipeline:**

1. **Sketch:** `func process(data, handler) { ... }` — all inferred
2. **Solidify:** `func process(data: Vec<Record>, handler) { ... }` — partial
3. **Harden:** `public func process<T: Comparable>(data: Vec<T>, handler: Handler<T>) -> T` — explicit

Fully statically checked at every stage — not dynamic typing. Step 3 isn't only about going public; it's what a private function in finished code looks like too.

**Interaction with nominal interfaces:** A copy uses whatever methods its type has; no interface is involved while sketching. The moment the signature is written out (and always at `public`), bounds are named interfaces and nominal conformance applies (`type.generics/G1`). The seam has two rules:

| Rule | Description |
|------|-------------|
| **IS2: Promotion is exact** | "Make explicit"/"make public" on a function with several copies collects the methods and operators the body uses on each parameter whose type differs between copies, plus the bounds of each generic function the body passes it to. Parts that differ get separate type parameters unless the return type ties them or separate ones don't check. An interface covers them when it requires each one, counting what it extends, and every copy's type conforms. Covering interfaces are tried from the one that claims least, by how many methods it requires; the first that makes the body check is named, so `a + b` names `Add` and `x * 2`, whose literal `Add` can't build, names `Numeric`. Each is tried again with `Copy` added when every copy's type copies, after the plain ones, so `largest` returning `a` or `b` names `Comparable + Copy`. When two that claim equally little both check, they're listed. Zero matches: report the methods and offer to generate an interface definition plus conformance declarations, or a `duck interface`. Two or more: list candidates, the user picks — never auto-pick a semantic claim |
| **IS3: Honest ghost text** | Display shows the copies that exist — `count: (Vec<i32>) -> usize, (string) -> usize` — not a signature nobody wrote. Never show an interface name that was merely guessed from shape |

**Gotcha (by design):** writing the signature of a working private function can make a working call fail. A copy at a type that had the methods but never declared conformance checked fine, and fails the written bound. This is the hardening step doing its job: naming the contract.

**Prototyping with interfaces:** interfaces belong to the hardening phase; the sketching phase needs none (copies carry concrete types). When an interface is wanted while sketching, `duck interface` is the scratchpad form — no conformance declarations, methods move freely. Harden by deleting the `duck` keyword: the compiler lists every shape-matching type and quick-fixes insert the declarations (`type.generics/DT4`). The one place duck interfaces are gated harder than inferred signatures: a duck interface may never be `public` (`type.generics/DT1`), because shape-matching that crosses a package boundary can break code its author never sees. Neither is gated inside a package — GC12 and DT1 both mean the looseness stays with the author who wrote it.

**Monomorphization:** Copies are monomorphization moved in front of checking. Each copy is a concrete function by the time anything after the checker sees it, so ownership, MIR and codegen handle it like any other.

### IDE Integration

Ghost text shows the copies that exist:

<!-- test: skip -->
```rask
func process(data, handler) {           // ghost: (Vec<Record>, |Vec<Record>| -> Record) -> Record
    let result = handler(data)
    result.validate()
    return result
}
```

With several copies the ghost text lists them, most-called first, and hover shows all of them with the call that made each.

Quick actions:
- **"Make signature explicit"** — fills in all inferred types, bounds, error unions, and self modes
- **"Make error type explicit"** — fills in only the inferred error union
- **"Make public"** — adds `public` and fills in the full explicit signature

Hover on a parameter shows its type in each copy.

**Rename and find-references.** A method call on an untyped parameter can mean a different method in each copy: `items.len()` is `Vec.len` in one and `string.len` in another. Find-references on `Vec.len` lists the call with a note naming the copy. Renaming a method that only some copies reach warns that the call site serves other types too, and offers "Make signature explicit" first. This is the cost of a template, and it ends when the signature is written.

### See Also

- `type.interfaces` — Interface definitions and structural matching
- `type.generics` — Generic type parameters and bounds
- `ctrl.comptime` — Compile-time parameters
