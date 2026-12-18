<!-- id: type.operators -->
<!-- status: decided -->
<!-- summary: Operator precedence, Equal/Comparable interfaces, operator interface list -->
<!-- depends: types/primitives.md, types/interfaces.md -->

# Operators

Operators follow standard precedence. Equality and ordering are interface-based. Comparison chaining disallowed.

## Precedence

| Rule | Description |
|------|-------------|
| **P1: Left-to-right** | All operators associate left-to-right unless noted |
| **P2: No chaining comparisons** | Two comparisons in a row are a parse error — `<` `>` `<=` `>=` `==` `!=` are non-associative. Say `a < b && b < c`, or parenthesize when the bool really is the operand: `(a < b) == flag` |
| **P3: Newline continuation** | A line starting with an unambiguous infix or postfix operator continues the expression above it. `+` `-` `*` `<` `>` are excluded — see below |
| **P4: Conversions bind tight** | `as` and the lossy conversion suffixes bind tighter than every binary operator, looser than unary and postfix. A cast takes one operand, never the expression around it |
| **P5: Bitwise doesn't mix** | A bitwise operator (`&` `\|` `^` `<<` `>>`) written directly beside an arithmetic one or a different bitwise one is a parse error: `1 << n - 1` and `a \| b & m` need parentheses. The same operator repeated is fine (`a \| b \| c`), arithmetic keeps its school precedence (`a + b * c`), and comparison isn't part of it (`x & MASK == 0` is `(x & MASK) == 0`) |

| Prec | Operators | Description | Assoc |
|------|-----------|-------------|-------|
| 16 | `()` `[]` `.` `?` `?.` `!` (postfix) | Grouping, indexing, field, absence, force | Left |
| 15 | `!` `~` `-` (unary) | NOT, bitwise NOT, negate | Right |
| 14 | `as` `truncate` `saturate` `float` | Conversions (`type.conversions`) | Left |
| 13 | `*` `/` `%` | Mul, div, remainder | Left |
| 12 | `+` `-` | Add, subtract | Left |
| 8 | `<<` `>>` `&` `^` `\|` | Bitwise; mixing two kinds, or one with arithmetic, needs parentheses (P5) | Left, only with itself |
| 7 | `??` `catch` | Fallbacks — `??` for absence (`type.optionals/OPT11`), `catch <binder> =>` for failure (`type.errors/ER14`) | Left |
| 6 | `==` `!=` `<` `>` `<=` `>=` | Comparison | None |
| 5 | `&&` | Logical AND | Left |
| 4 | `\|\|` | Logical OR | Left |
| 3 | `..` `..=` | Range | None |
| 1 | `=` `+=` `-=` `*=` `/=` `%=` `&=` `\|=` `^=` `<<=` `>>=` | Assignment | Right |

Postfix `?`, `?.` and `!` bind with field access and calls at 16 — tighter than everything below. `x! == y` is `(x!) == y`; `x?.f + 1` is `(x?.f) + 1`. Note the two `!`s: postfix force at 16, prefix boolean NOT at 15.

**P4 (conversions):** `as` and the lossy suffixes bind tighter than every binary operator and looser than unary and postfix, so a cast takes exactly one operand and never the expression around it. `a + b as f64` and `a / b as f64` group the same way — `a OP (b as f64)` — and `-x as f64` is `(-x) as f64`, `v.len() as f64` is `(v.len()) as f64`. To cast a whole expression, parenthesise it: `(a * b) as f64`.

`as` used to sit between `+ -` and `* / %`, which made those two lines group differently. Nothing chooses that placement on purpose, and it only ever showed up as a bug: `examples/sensor_processor.rk` read 2200.02 °C instead of 22.02, because `(base + noise) as f64 / 100.0` with the parens dropped reparsed as `base + ((noise as f64) / 100.0)` ([#817](https://github.com/rask-lang/rask/issues/817)).

`rask fmt` writes the parentheses in anyway when a cast is a binary operand, so the grouping is visible at every site rather than only in the table.

The fallbacks bind tighter than comparison, looser than the bitwise operators, so `port ?? 8080 == want` is `(port ?? 8080) == want` — the reading you want, without parens. `??` is **left**-associative, which is the correct grouping for a chain: the right side sets the result type, so `a ?? b ?? fallback` stays wrapped through `b` and collapses at `fallback` (`type.errors/ER14a`). The compiler doesn't implement the still-wrapped case yet — [#578](https://github.com/rask-lang/rask/issues/578).

`catch` needs one more ruling than `??`, because it has two sides with different behavior:

- **Left of `catch`, level 7, left-associative** — same as `??`. Mixed chains group left on their left operands: `x ?? y catch e => z` is `(x ?? y) catch e => z` — which parses fine and then rarely type-checks, since `??` produced an optional or a `T` and `catch` needs a result; the mistake surfaces as a type error naming the shapes.
- **Right of `=>`, the body is greedy** — a full expression extending as far right as it can, exactly like a match-arm body. `a catch _ => b ?? c` is `a catch _ => (b ?? c)`; `a catch _ => b catch _ => c` right-nests, which is the wanted chain; and `r catch _ => a == b` is `r catch _ => (a == b)`. The body ends at a comma, a closing bracket, or the statement end — parenthesize the `catch` expression to end it earlier.

So the two rules a parser needs: the *operand* chain is level-7-left, and everything after `=>` belongs to the body until a list or statement boundary.

`try` is a prefix keyword and sits outside the numeric table — its placement follows two rules. **It binds tighter than `??`** (`type.errors/ER16b`), so `try f() ?? v` is `(try f()) ?? v` with no parens — `try` peels the error, `??` handles the absence. That order is the common composite (Zig's stdlib has ~160 of it against ~4 reversed, and Zig's reversed precedence forces parens on it — their issue #5436).

The `??` right side and the `catch` body may be a value or any divergence — `return`, `break`, `continue`, `panic(…)` — written where it happens (`type.optionals/OPT11`, `type.errors/ER14`). `catch`'s binder (`e =>` or `_ =>`) is mandatory. Inside a comma list a diverging right side needs parens (`type.errors/ER45a`).

`try` attaches to the fallible step of the postfix chain rather than to the whole of it (`type.errors/ER16a`): `try store.get(id)` is `try (store.get(id))`, while `try read_file(p).len()` is `(try read_file(p)).len()`. The wrappers have no methods or fields at all, so exactly one placement type-checks — the compiler finds it, and no parens are ever needed.

## Newline Continuation (P3)

Newlines terminate statements (`SYNTAX.md`), so an expression that spans lines has
to say so. Rask decides it from the *first token of the next line* — nothing about
the previous line matters, which is what keeps the rule to one token of lookahead.

These continue: `.` `?.` `?` `[` `&&` `||` `==` `!=` `<=` `>=` `&` `|` `^` `<<`
`>>` `/` `%` `??` `catch` `..` `..=`, and `else`.

<!-- test: parse -->
```rask
func all_clear(ready: bool, connected: bool, paused: bool) -> bool {
    return ready
        && connected
        && !paused
}
```

**Excluded: `+` `-` `*` `<` `>`.** Each has a second meaning at the start of a
line, so a line beginning with one is a new statement:

| Operator | The other reading |
|---|---|
| `-` | prefix negation — `-x` on its own line is a negation |
| `*` | prefix dereference |
| `<` `>` | generic argument brackets |
| `+` | none, so a line starting with `+` is a parse error rather than a separate statement |

<!-- test: parse -->
```rask
func gap(a: i64) -> i64 {
    let b = a
    - a          // a negation on its own, discarded: `b` is `a`
    return b
}
```

`a - b` written on one line is subtraction as usual; only the line-leading position
is affected. Where a multi-line arithmetic expression is wanted, the operator goes
at the end of the line above, or the whole expression in parentheses.

The exclusion list is normative. Extending continuation to any of the five requires
resolving the ambiguity rather than picking a winner — the failure mode to avoid is
JavaScript's automatic semicolon insertion, which guesses from the previous line.

## Indexing

`c[i]` is type-checked against what the container accepts. The index type is not inferred and discarded — a wrong index type is a compile error (`E0819`).

| Rule | Description |
|------|-------------|
| **IX1: Sequence index** | Vec, arrays, and strings take **any integer type** as index — no `as usize` ceremony. The value is range-checked at access (a negative or too-large index panics, `std.collections/V1`); there is no wraparound and no negative-from-end indexing |
| **IX2: Map index** | `Map<K, V>` is indexed by `K`. An unsuffixed integer literal adapts to an integer key type |
| **IX3: A rack is not indexed** | There is no `rack[n]`. A `Link<T>` is the node's address, so `n.field` reads it directly — there is nothing to look up and nothing to key on (`mem.racks/RK2`, RK4) |
| **IX4: A range index is the `Slice` operator** | `x[a..b]`, `x[a..]`, `x[..b]` and `x[a..=b]` call the `Slice` conformance of `x`'s type (`stdlib/ops.rk`), the way `a + b` calls `Add`'s: `x.slice(a, b, false)`, with `none` for a missing end and `true` for `..=`. Any type can conform. The three string types do, and a slice is a `StringSlice` (`std.strings/S2`). A `Vec<T>`, a `[T; N]` and a `[T]` don't conform: their range index is built in and gives a `[T]`, a borrowed view of those elements (`type.arrays/AR1`), because the result borrows the receiver and no conformance can return a borrow. A Map is keyed and has no positions to read at all; its error says so instead of the operator's own |

## Bitwise Operators

| Rule | Description |
|------|-------------|
| **BW1: Integer only** | `&`, `\|`, `^`, `~`, `<<`, `>>` apply to integer types only |
| **BW2: Shift bounds** | Shift exceeding bit width panics |
| **BW3: Shift semantics** | `>>` is arithmetic on signed types, logical on unsigned |

## Compound Assignment

| Rule | Description |
|------|-------------|
| **CA1: Evaluates to void** | `+=`, `-=`, `*=`, `/=`, `%=`, `&=`, `\|=`, `^=`, `<<=`, `>>=` evaluate to `void` |

## Evaluation Order

What runs first when one line has several things to run. Written down because
nothing shared decides it: the interpreter walks the tree and native lowers it,
and `tests/suite/t_eval_order.rk` holds both to these.

| Rule | Description |
|------|-------------|
| **EO1: Left to right, as written** | The operands of a binary operator, the arguments of a call, the elements of an array or tuple literal and the fields of a struct literal run in source order. Precedence decides what an operand *is*, not when it runs: in `a() + b() * c()`, `a` runs first. A struct literal's fields run in the order written, not the order declared |
| **EO2: Receiver first** | In `a.m(b)`, `a` runs before `b`. In `c[i]`, `c` before `i` |
| **EO3: Short-circuit** | `&&` and `\|\|` run the right operand only when the left leaves the answer open (`type.primitives/BL1`) |
| **EO4: A compound assignment's place runs once** | In `v[i()] += x()`, `i()` runs once, then `x()`, then the read and the write. Indices run left to right: `g[a()][b()] += 1` runs `a` before `b` |

## Equality Interface

| Rule | Description |
|------|-------------|
| **EQ1: Equal interface** | `==` calls `eq()`; `!=` is `!eq()` |
| **EQ2: Derivable** | Structs and enums can derive if all fields implement `Equal` |
| **EQ3: Float semantics** | `f32`/`f64` use IEEE 754: `NaN == NaN` is `false`; use `.total_eq()` for reflexive equality |

<!-- test: skip -->
```rask
interface Equal {
    func eq(self, other: Self) -> bool
}
```

**Programmer must ensure:** reflexive (`a == a`), symmetric (`a == b` implies `b == a`), transitive.

## Comparable Interface

| Rule | Description |
|------|-------------|
| **ORD1: Comparable interface** | `<`, `>`, `<=`, `>=` derived from `compare()` returning `Ordering` |
| **ORD2: Derivable** | Structs and enums auto-derive lexicographic ordering (first field, then second, etc.). Override with explicit `Type implements Comparable` |
| **ORD4: Mixed-signedness comparison** | `==`, `!=`, `<`, `<=`, `>`, `>=` work between any two integer primitives, answered by **value** — a negative signed operand is below every unsigned one, so `5u64 > -1i32` is true and `u64::MAX > 1i32` is true. Arithmetic and the bitwise operators cross signedness only where one type holds every value of the other (`type.primitives/CV1a`): `u32 + i64` is an `i64`, but `u64 + i32` has no type that holds both, while the comparison has an obviously-correct answer. Shifts keep the value's type and can't cross signedness. Integer primitives only — not floats, not user types — and `Comparable` itself is unchanged and stays same-type |
| **ORD3: Float ordering** | `f32`/`f64` implement `Comparable`. `compare()` is a **total** order so sorting is well-defined: `-0.0` below `0.0`, and every NaN, whatever its sign or payload, equal to every other and above `+inf`. IEEE's totalOrder would put a negative NaN first, and x86 makes `0.0 / 0.0` negative where ARM makes it positive, so the same sort would differ by machine (`determinism/D12`). The operators `<`, `>`, `<=`, `>=` stay IEEE, so every comparison against `NaN` is `false` |

<!-- test: skip -->
```rask
interface Comparable: Equal {
    func compare(self, other: Self) -> Ordering
}

enum Ordering { Less, Equal, Greater }
```

**Programmer must ensure:** total (exactly one of `<`, `==`, `>` true), transitive, antisymmetric.

## Type Support Summary

| Type | `Equal` | `Comparable` | Notes |
|------|---------|--------------|-------|
| Integers | Yes | Yes | Natural ordering |
| `bool` | Yes | Yes | `false < true` |
| `char` | Yes | Yes | Unicode scalar order |
| `f32`, `f64` | Yes* | Yes** | *NaN breaks reflexivity for `==`. **`compare()` is total (NaN sorts last); the operators stay IEEE |
| Structs | Derive | Derive | All fields must implement |
| Enums | Derive | Derive | Variant order, then payload |

## Arithmetic Interfaces

Operator interfaces: `Add`, `Sub`, `Mul`, `Div`, `Rem`, `Neg`, `BitAnd`, `BitOr`, `BitXor`, `BitNot`, `Shl`, `Shr`, and `Slice` for a range index (IX4). They are declared in [`stdlib/ops.rk`](../../stdlib/ops.rk), the binary ones `<Rhs = Self>` with a `type Out = Self`:

<!-- test: skip -->
```rask
public interface Mul<Rhs = Self> {
    type Out = Self

    func mul(self, rhs: Rhs) -> Self.Out
}
```

`a * b` resolves on the ordered pair `(typeof a, typeof b)` against those interfaces, not as a method lookup on `a` — so `2.0 * meters` is writable, and so is a `Meters * Meters` that answers in `SquareMeters`. The rules are `type.operator-resolution`; this table is just the roster.

The line above used to describe nothing: no such interface existed anywhere, and operators were duck-typed on the method name.

## Division and Remainder

| Rule | Description |
|------|-------------|
| **AR1: Truncated division** | `/` on integers truncates toward zero: `-7 / 3` is `-2`, not `-3` |
| **AR2: Remainder follows the dividend** | `%` takes the sign of its *left* operand, so `a % b` and `a` agree in sign: `-7 % 3` is `-1` and `7 % -3` is `1`. `(a / b) * b + (a % b) == a` holds |
| **AR3: Euclidean `mod`** | `a.mod(b)` is the floored answer, always in `[0, b)` for positive `b`: `(-1).mod(10)` is `9`. Defined for every integer type; `b` of zero panics like `%` does |
| **AR4: Zero divisor panics** | `a / 0` and `a % 0` panic (`type.overflow/OV2`), and so does `a.mod(0)` |

`%` truncates because every C-family language does, and code carried over from C, Go or Rust would otherwise change meaning on negative inputs with nothing to notice. That's a worse trap than the one it would fix.

The one it doesn't fix is real, though: ring buffers, wraparound indexing and calendar math all want the floored answer, and `((i % n) + n) % n` is what people write instead. `mod` is that expression with a name — an addition to the language, not a change to `%`.

<!-- test: skip -->
```rask
let i: i64 = -1
let n: i64 = 10

i % n          // -1  — the remainder, sign of the dividend (AR2)
i.mod(n)       //  9  — the index you wanted (AR3)
```

## Edge Cases

| Case | Rule | Behavior |
|------|------|----------|
| `NaN == NaN` | EQ3 | `false` (IEEE 754) |
| `NaN < 1.0` | ORD3 | `false` — the operator is IEEE |
| `NaN > 1.0` | ORD3 | `false` — IEEE, *not* derived from `compare()` |
| `NaN.compare(1.0)` | ORD3 | `Greater` — the total order puts a positive NaN last |
| `[3.0, NaN, 1.0].sort()` | ORD3 | `[1.0, 3.0, NaN]` — total order, no lost elements. A negative NaN sorts last too, equal to every other NaN |
| `5u64 > -1i32` | ORD4 | `true` — by value, not by reinterpreting either operand |
| `u64::MAX > 1i32` | ORD4 | `true` — the bit pattern is not read as a negative number |
| `5u64 + 1i32` | ORD4 | Compile error (E0371) — no type holds both a `u64` and an `i32` |
| `5u32 + 1i64` | CV1a | `6i64` — an `i64` holds every `u32` |
| `small += big` (`u32`, `u64`) | CV1a | Compile error (E0370) — the `u64` result doesn't fit the `u32` |
| `5u64 << 1i32` | ORD4 | Compile error (E0371) — a shift count's signedness isn't decoration; a negative one is a bug |
| `-7 / 3` | AR1 | `-2` — truncates toward zero |
| `-7 % 3` | AR2 | `-1` — the remainder takes the dividend's sign |
| `7 % -3` | AR2 | `1` — likewise; the divisor's sign doesn't reach the result |
| `(-1).mod(10)` | AR3 | `9` — the floored answer, always in range |
| `a % 0`, `a.mod(0)` | AR4 | Panic |
| Shift exceeding bit width | BW2 | Panic |
| Comparison chaining | P2 | Compile error |
| Struct with float field | ORD2 | Auto-derives — the float field compares by the total order |

---

## Appendix (non-normative)

### Rationale

**EQ3 (float semantics):** IEEE 754 compliance means `NaN == NaN` is false, breaking reflexivity. Rather than silently deviating from IEEE or forbidding equality on floats, we provide `.total_eq()` and `.total_cmp()` as explicit opt-ins for total ordering.

**ORD3 (float ordering):** Floats were originally excluded from `Comparable` on the grounds that NaN breaks totality, with a `.total_cmp()` opt-in for sorting. That reading traded one subtle bug for a louder one: `Vec<f64>.sort()`, `min`, `max` and every `T: Comparable` helper stopped working on the most numeric type in the language, and the workaround was a method name nobody would guess.

Splitting the two questions costs nothing and answers both. The **operators** are IEEE — `NaN < 1.0` and `NaN > 1.0` are both `false`, which is what `F1` promises and what anyone reading `a < b` expects of floats. **`compare()` is a total order**: -0 below 0, and every NaN equal and last, whatever its sign. That is what a sort needs to terminate with every element still present. This is the one place where ORD1's "operators derive from `compare()`" doesn't hold, and it's deliberate: the alternative is a `>` that answers `true` for NaN, which no float user wants.

`==` stays IEEE per `EQ3`, so `NaN.compare(NaN)` is `Equal` while `NaN == NaN` is `false`. That inconsistency is inherent to IEEE, not to this rule — it's the reason `total_cmp` exists in other languages as a separate method. Rask puts it in `compare()` because `compare()` has exactly one job here: order things for a sort.

**P2 (no chaining):** Chained comparisons (`a < b < c`) are ambiguous in most languages. Requiring `&&` is explicit and matches user expectation.

Rask needs the rule more than most languages do, and for a reason that took a while to surface. Elsewhere `a < b < c` compares a bool against `c` and the type checker stops it — the program is wrong but nobody is fooled. Here `bool` is orderable (`false < true`, ORD2), so when the trailing operand is a bool the chain type-checks, runs, and quietly answers a different question:

```
let a = 1; let b = 1; let c = true
let x: bool = a == b == c     // was: compiles, prints true
```

So P2 is checked in the **parser**, not the checker, and it's a non-associativity rule rather than a special case: after one comparison, another is a parse error. That placement is what lets the message name the chain instead of talking about types, and it makes the rule hold in files that never reach the checker.

One idiom loses its short spelling. `if a < 0 != b < 0` — "do these differ in sign" — groups the way its author meant, because `<` binds tighter than `!=`. It's still a chain, and still needs the reader to know the precedence table to be sure, so it now says `(a < 0) != (b < 0)`.

**P5 (bitwise doesn't mix):** `let mask = 1 << bits - 1` is `1 << (bits - 1)`, and `a | b & MASK` is `a | (b & MASK)`. Both read fine, both are easy to read the other way, and getting it wrong gives no error, only a wrong number. Where shifts rank against `+` isn't even agreed on: C puts `<<` below `+`, Swift above `*`. GCC and Clang warn on exactly these mixes; I made it an error, like Carbon, because a warning on a wrong number is still a wrong number. Our own formatter got the table wrong twice (#1559, #896).

Arithmetic keeps its precedence. Everyone learned `a + b * c` in school, and parentheses on every formula would cost more than they save. Comparison stays out of it too: `x & MASK == 0` groups the way it's always meant, and the formatter writes the parentheses in anyway. The error shows both groupings, so the fix is a copy.

### See Also

- `type.operator-resolution` — how `a OP b` picks a conformance from both operand types
- `type.overflow` — Integer overflow behavior
- `type.primitives` — Primitive types
- `type.interfaces` — Interface system
