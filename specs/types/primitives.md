<!-- id: type.primitives -->
<!-- status: decided -->
<!-- summary: Fixed-size primitives, IEEE 754 floats, explicit conversions -->

# Primitives and Numeric Types

Fixed-size primitives, IEEE 754 floats, explicit conversions. Lossy casts need explicit methods (consistent with overflow philosophy).

## Primitive Types

| Rule | Type | Size | Range / Notes |
|------|------|------|---------------|
| **P1: Fixed-size integers** | `i8`/`u8` | 1 byte | -128..127 / 0..255 |
| | `i16`/`u16` | 2 bytes | -32768..32767 / 0..65535 |
| | `i32`/`u32` | 4 bytes | ±2³¹ / 0..2³² |
| | `i64`/`u64` | 8 bytes | ±2⁶³ / 0..2⁶⁴ |
| | `i128`/`u128` | 16 bytes | ±2¹²⁷ / 0..2¹²⁸ |
| **P2: Platform-sized** | `isize`/`usize` | pointer | Indices, sizes |
| **P3: IEEE 754 floats** | `f32` | 4 bytes | Single precision |
| | `f64` | 8 bytes | Double precision |
| **P4: Boolean** | `bool` | 1 byte | `true`/`false`, no implicit int↔bool |
| **P5: Unicode scalar** | `char` | 4 bytes | 0x0000–0xD7FF, 0xE000–0x10FFFF |
| **P6: Unit** | `void` | 0 bytes | Zero-sized. Keyword. Canonical value is `{}` (empty block); functions fall through or `return` bare |
| **P7: Absent** | `none` | 0 bytes | Zero-sized. Keyword. One inhabitant, also spelled `none`. Used as the absent variant of `T?` (sugar for `T or none`) — see [optionals.md](optionals.md) |
| **P8: Copy** | All primitives | ≤16 bytes | All primitives are Copy |

## Literals

| Rule | Form | Example | Default Type |
|------|------|---------|--------------|
| **L1: Integer default** | Decimal | `42`, `1_000` | `i64` |
| **L2: Alternate bases** | Hex/Bin/Oct | `0xFF`, `0b101`, `0o77` | `i64` |
| **L3: Suffixed** | Type suffix | `42u8`, `3.14f32` | As specified |
| **L4: Float default** | Decimal with `.` | `3.14` | `f64` |
| **L5: Char literal** | Quoted | `'a'`, `'\n'`, `'\u{1F600}'` | `char` |
| **L6: Default widens** | Decimal/hex too big for `i64` | `18446744073709551615` | `u64`, then `i128` |
| **L7: Must fit** | Any literal | `const b: u8 = 300` | Compile error |
| **L8: Literal ceiling** | Digits past `u128::MAX` | `340282366920938463463374607431768211456` | Compile error |
| **L9: Built by its type** | Unsuffixed literal in a slot of a type implementing `FromLiteral<i64>` or `FromLiteral<f64>` | `let half: Fixed = 0.5` | That type, built at compile time |

I made the default `i64` because `i32` is a trap for counters and totals. A
`mut count = 0` that runs to three billion overflows an `i32`, and the panic
shows up far from the `0` that picked the width. Both are fixed-width, so
neither choice changes behaviour between 32-bit and 64-bit targets; the cost of
`i64` is speed of 64-bit maths on 32-bit chips. Code that cares names its
width: `let n: i32 = 0`.

L6 only moves the *default*. Context still wins, all the way up: `const x: i64 = 5`
is an `i64`, and `const x: u128 = 100000000000000000000` is a `u128` even though the
same digits on their own would default to `i128`. Magnitude only rules types *out*.

L8 is where digits stop. `u128` is the widest integer type, so a literal above
`u128::MAX` names a value nothing can hold and gets said so plainly, rather than
reading as a typo. Going the other way, a negative literal has to land in a signed
type, so `i128::MIN` is the floor.

L7 is the reason L6 exists. A literal that doesn't fit its type has to wrap, and
nothing wraps silently here — `const b: u8 = 300` is an error, not `44`. Say
what you mean with `.to<T>()!`, `.wrap<T>()` or `.clamp<T>()` (CV11–CV16).

L9 is how a library number type (fixed point, units, money) takes literals. A
literal that lands in a slot of such a type is a call to the type's conversion,
run while compiling, so the binary holds the result and the conversion never runs:

<!-- test: compile -->
```rask
struct Fixed {
    raw: i64
}

Fixed implements FromLiteral<f64> {
    comptime func from_literal(value: f64) -> Fixed {
        return Fixed(raw: (value * 4294967296.0).to_int())
    }
}

func main() {
    let half: Fixed = 0.5        // Fixed(raw: 2147483648), no float at run time
    println("{half.raw}")
}
```

- The conversion is a `comptime func` (E0971 otherwise). One that panics is a
  compile error at the literal, the way L7 is for a primitive.
- An integer literal goes through `FromLiteral<i64>` (so it has to fit an
  `i64`), and through `FromLiteral<f64>` when the type has only that, the way
  `1` fills an `f64`. A float literal only through `FromLiteral<f64>`. A type
  may have both; the literal's kind picks the conformance (`type.generics/GT7`).
- A suffix wins: `3.5f64` is an `f64` in any slot, and an `f64` isn't a `Fixed`.
- A literal can't be a `match` pattern for such a type (E0974): a pattern
  compares bits, and the built value's aren't the literal's. A guard compares
  with `==`: `_ if x == 0 => …`.
- The slot is wherever the literal's type is decided: an annotation, a
  parameter or its default, a field or its default, a `const`, a collection
  element, either side of an operator, code run at compile time. Under an
  operator a primitive pair comes first: with `Fixed implements Mul<i64>` and
  `Fixed implements Mul`, `x * 3` is the `i64` one and `x * 2.5` the `Fixed` one.
- A generic type's instances take literals through its declaration's
  conformance: `let d: Quantity<Meters> = 2.5`.

## Type Conversions

One question decides everything: **can every value of the source be represented
in the target?** If yes the conversion is free — implicit, or `as` when you want
to say it out loud. If no, you have to say what happens to the values that don't
fit.

| Rule | Conversion | Allowed | Notes |
|------|------------|---------|-------|
| **CV1: Lossless** | `i8` → `i32`, `u8` → `i16`, `f32` → `f64`, `i32` → `f64` | `as` | Every source value has an exact representation in the target |
| **CV1a: Lossless int→int is implicit** | `u32` → `i64` with no cast | implicit | An int→int conversion needs no `as` when **every** value of the source fits the target. `as` is for saying it out loud |
| **CV2: Narrowing blocked** | `i32` → `i8` | ❌ via `as` | Name a policy (CV11–CV16) |
| **CV3: Sign reinterpret** | `i32` → `u32` (same width) | ❌ via `as` | Name a policy (CV11–CV16) |
| **CV4: Float→Int** | Any float→int | ❌ via `as` | Name a policy (CV11–CV16) |
| **CV4a: Non-numeric target** | `[1, 2, 3]` → `Vec<i64>`, `i64` → a struct | ❌ via `as` | `as` converts between numbers and erases a concrete type to an interface object (`as any Interface`). To anything else it reinterprets bits, so it needs `unsafe` |

```rask
let wide: i32 = narrow_val as i32   // CV1: OK, lossless
let x: i8 = big_val as i8           // CV2: ERROR, narrowing
let v = [1, 2, 3] as Vec<i64>       // CV4a: ERROR — `let v: Vec<i64> = [1, 2, 3]`
```

### CV1: which int→float casts are lossless

`as` promises nothing was lost, so it covers int→float only where the float holds
every source value exactly:

| Target | Sources |
|---|---|
| `f64` | `i8` `i16` `i32` `u8` `u16` `u32` |
| `f32` | `i8` `i16` `u8` `u16` |

`i64 as f32` is a compile error. Past 2^24 an `f32` can only land on multiples of
128, so a billion-scale count comes back wrong by hundreds — the same silent
precision loss the overflow rules exist to prevent, riding the one operator that
promises the opposite. Precision loss gets named like any other loss:
`total.round<f32>()`.

### CV1: casts from a type parameter

A generic function is checked once, not per instance, so `x as U` on `x: T` has
to be lossless for every type `T`'s bound admits. `T: Float` into `f64` is.
`T: Integer` into anything isn't: `T` could be `u128`, which fits nowhere else,
or `i8`, which fits no unsigned type. Name the policy instead,
`x.to<i128>()!` or `x.clamp<u8>()`, which work on a bounded `T`. An unbounded
`T` may not be a number at all, so `as` has nothing to convert.

### CV1a: which conversions are implicit

The test is one question: **can every value of the source be represented in the
target?** If yes, the conversion is implicit — an `as` there would tell the
reader nothing, and ceremony that informs nobody is a design bug
(NORTH_STAR commitment 5). If no, it has to name a policy (CV11–CV16), because
choosing what to lose is a real decision.

| From → To | Implicit? | Why |
|---|---|---|
| `i32` → `i64` | yes | Same sign, wider |
| `u16` → `u64` | yes | Same sign, wider |
| `u32` → `i64` | yes | Every `u32` fits an `i64` |
| `u8` → `i16` | yes | Strictly wider, so the sign bit is free |
| `u8` → `i8` | **no** | 200 doesn't fit — the target loses a bit to the sign |
| `u64` → `i64` | **no** | A `u64` above `i64.MAX` doesn't fit |
| `i64` → `u64` | **no** | Negatives have nowhere to go |
| `i64` → `i16` | **no** | Narrowing |

Unsigned → signed needs the target *strictly* wider; same-signedness only needs
it no narrower; signed → unsigned never coerces.

**`usize` and `isize` are asked on every target.** They're 32 bits on a 32-bit
target and 64 on a 64-bit one, and a conversion is implicit only when it can't
fail on any of them. So `u32` → `usize` and `usize` → `u64` are implicit, and
`u64` → `usize` and `usize` → `u32` name a policy, even when the machine you're
on would have room. Otherwise the same source would compile on a 64-bit machine
and fail on a 32-bit one, which is VS7a's problem with the copy rule.

A literal is different: it's a value, so it's checked against the target being
built, like any constant that overflows. `let n: usize = 5_000_000_000`
compiles for 64-bit and is an error for 32-bit. Whether a conversion can lose
data depends only on the types, so that answer can't move between targets;
whether one constant fits does, and that's where the target is the honest
reference. Rust draws the same line.

| From → To | Implicit? | Why |
|---|---|---|
| `u32` → `usize` | yes | Fits a 32-bit `usize` |
| `usize` → `u64` | yes | A 64-bit `usize` fits |
| `u64` → `usize` | **no** | Doesn't fit a 32-bit `usize` |
| `usize` → `u32` | **no** | A 64-bit `usize` doesn't fit |

**Int→float is never implicit, even when it's exact.** `i32` → `f64` loses
nothing and `as` allows it, but it still needs the `as`. Nothing is lost and
something still changed: equality stops being reliable, `NaN` becomes reachable,
and every later operation on that value is float arithmetic. CV1a is about
conversions the reader can safely not think about, and a change of number kind
isn't one — the loss test says yes, the *did anything change* test says no.

**Arithmetic too, by the same test.** CV1a applies where a value fills a typed
slot (assignment, argument, return, struct field) and between the two sides of an
arithmetic or bitwise operator. When one integer type holds every value of the
other, the narrower side widens and the answer has the wider type: `u32 + u64` is
a `u64`, `u8 + i64` an `i64`. `x += y` then has to fit `x` like any assignment, so
`total += s.len()` works on a `u64` total and `small += big` on a `u32` doesn't.
When neither holds the other (`u64 + i64`, `i32 + u32`) there's no answer to pick,
and it's an error (E0371). That's the line C's "usual arithmetic conversions"
crossed: C picks a winner even then, which is why `-1 < 1u` is *true* in C.

I used to stop at positions and make operators homogeneous. It cost more than it
protected: `total += s.len()` needed a conversion that can't fail, and the
mixed-sign trap it was guarding against is exactly the case this rule still
refuses. A widened product can still overflow at the narrow width before it
widens (`u32 * u32` added to a `u64`); overflow is checked, so that panics
rather than wrapping.

**Why implicit widening is safe here and isn't in some other languages.** Go,
Rust and Swift require a cast for every numeric conversion. That's the right call
*for them*, because their lossy conversions are quiet — Rust's `300u32 as u8` is
`44`, silently. When truncation is silent you can't let any conversion be
implicit, because the reader can't tell the safe ones from the dangerous ones.
Rask doesn't have that problem: the lossy directions are named verbs, and
unnamed arithmetic panics on overflow in all builds (`type.overflow/OV1`). A
value that doesn't fit can never quietly become a wrong number, so the only
question left is whether the conversion is worth writing down — and when it
cannot fail, it isn't.

### Conversions that can lose something

Six methods on every numeric primitive. The type argument is the target; the
name is the policy.

| Rule | Form | Yields | Behavior |
|------|------|--------|----------|
| **CV11: Convert** | `x.to<T>()` | `T or ConvertError` | Exact, or it fails |
| **CV12: Wrap** | `x.wrap<T>()` | `T` | **Integers only.** Keeps the low bits |
| **CV13: Clamp** | `x.clamp<T>()` | `T` | **Integers only.** Pins to the target's range |
| **CV14: Round** | `x.round<T>()` | `T` / `T or ConvertError` | Nearest representable, ties to even. Total to a float target, fallible to an integer one |
| **CV15: Floor** | `x.floor<T>()` | `T or ConvertError` | **Float source, integer target.** Toward negative infinity |
| **CV16: Ceil** | `x.ceil<T>()` | `T or ConvertError` | **Float source, integer target.** Toward positive infinity |

```rask
let count = rows.len().to<i32>()!           // I know it fits — panic if I'm wrong
self.data.push((value >> 8).wrap<u8>())     // serializing: the low byte
let level = raw.clamp<u8>()                 // out of range is expected
let ratio = total.round<f32>()              // accept the rounding
let cell = (pos / cell_size).floor<i32>()!  // grid index
```

CV5–CV10 are deleted. They were the phrase-verb family — `truncate to T`,
`saturate to T`, `convert to T?`, and the three `float to int` forms. The
methods above are new rules with new numbers, not renamed ones: an old
diagnostic or commit citing CV5 meant `truncate to`, and must not silently
resolve to `to`.

**`to` is the default, and it's the one most code wants.** Most conversions in
real code are a length or a count going into a smaller slot, where the author
knows it fits. `to<T>()!` says exactly that, and being wrong turns into a panic
instead of a wrong number. The other five are for when a value that doesn't fit
is expected rather than a bug — and reaching for one of them says so.

Each method is defined only where its policy means something. `wrap` and `clamp`
are integer→integer; `floor` and `ceil` are float→integer; `round` is int→float,
float→float, or float→integer — never int→int, where there is nothing to round.
Anywhere else is a compile error rather than a no-op, so a method that reads as
if it did something always did.

`to` yields a result (`type.errors/ER1`), so the whole error vocabulary works on
it without inventing anything: `!` panics with the reason (ER15), `try`
propagates it, `catch e =>` handles it, and `! "msg"` replaces the panic message.

```rask
let n = try text_len.to<u16>()              // propagate to the caller
let n = value.to<u8>() catch _ => 0         // fall back
let n = rows.to<i32>()! "row count exceeds i32"
```

### What "fails" means

Anything that can fail yields a result; anything total yields the value bare.
That's the only rule, and it's the same question CV1 asks — can this value be
represented in the target?

```rask
public enum ConvertError {
    OutOfRange   // doesn't fit the target type
    NotExact     // a float with a fraction, going to an integer
    NotFinite    // NaN or infinity
}
```

`OutOfRange` is spelled to match `ParseError.OutOfRange` (`stdlib/string.rk`),
which already means exactly this.

`round` breaks ties to even, at every target. That's IEEE's own "nearest", and
it's the only nearest a float narrowing has — `x.round<f32>()` from an `f64` has
no other meaning. Making the integer target round half-away-from-zero instead
would be one name with two mechanics, which is the thing CV12 rejected for
`wrap`.

`to` from a float is therefore exact-or-fail: `3.0.to<i32>()` gives `3`, and
`3.7.to<i32>()` fails with `NotExact`. That's the honest reading of "convert if
it fits", and it replaces the hand-rolled round-trip test — `json.rk` currently
writes `if i as f64 == n && n >= -9007199254740992.0 && …` to ask the same
question.

### Float→int

Getting an integer out of a float answers two questions: what happens to the
fraction, and what happens if the result doesn't fit. The verb answers the first,
the return type answers the second — every float→int conversion can fail, so
every one of them yields a result and nothing is decided quietly.

| | fraction | doesn't fit, NaN, infinity |
|---|---|---|
| `x.to<i32>()` | must be none — else `NotExact` | fails |
| `x.round<i32>()` | nearest | fails |
| `x.floor<i32>()` | toward −∞ | fails |
| `x.ceil<i32>()` | toward +∞ | fails |

These are the same names `f64` already carries for its float→float versions
(`.floor()`, `.ceil()`, `.round()`). The type argument is what makes it a
conversion: `x.floor()` is an `f64`, `x.floor<i32>()` is an `i32` that can fail.

There is no toward-zero member. That mode — C's `(int)` cast, Rust's `as` — is
`floor` for positives and `ceil` for negatives, so it only differs from `floor`
below zero, and "truncate" is the word people mis-predict: most read it as floor
and get `-2` from `-2.7`. Anyone who genuinely wants magnitude-shrinking can say
which direction they mean for their sign.

`wrap` and `clamp` are integers-only, because on a float neither one means
anything you'd want. Bit-truncating an IEEE pattern into an integer is a
reinterpretation nobody asks for, and toward-zero isn't wrapping at all — it's a
rounding mode wearing the wrong word. `clamp` could be defined, but it would have
to pick a fraction policy silently to stay total, and it's the one member whose
name couldn't say which it picked.

## `char` Type

`char` is a 4-byte Unicode scalar value — guaranteed valid by construction.

| Rule | Description |
|------|-------------|
| **CH1: Valid range** | Code point in 0x0000–0xD7FF or 0xE000–0x10FFFF; surrogates excluded |
| **CH2: Literal validation** | `'a'`, `'\n'`, `'\u{1F600}'` — compile-time validated |
| **CH3: Runtime construction** | `char.from_u32(n)` returns `char?` — `none` if invalid |
| **CH4: Lossless to u32** | `c as u32` always succeeds |
| **CH5: No direct cast from u32** | `n as char` is a compile error — use `char.from_u32(n)` |

```rask
let c = 'a'                              // CH2: compile-time validated
let n: u32 = c as u32                    // CH4: lossless
let maybe = char.from_u32(0x1F600)       // CH3: runtime validation
```

**Methods:**

| Category | Method | Return |
|----------|--------|--------|
| Properties | `c.len_utf8()` | `usize` (1–4) |
| | `c.is_ascii()` | `bool` |
| Unicode | `c.is_alphabetic()` | `bool` |
| | `c.is_numeric()` | `bool` |
| | `c.is_alphanumeric()` | `bool` |
| | `c.is_whitespace()` | `bool` |
| | `c.is_control()` | `bool` |
| Case | `c.to_lowercase()` | `char` (simple 1:1 mapping) |
| | `c.to_uppercase()` | `char` (simple 1:1 mapping) |
| | `c.is_lowercase()` | `bool` |
| | `c.is_uppercase()` | `bool` |
| ASCII | `c.to_ascii_lowercase()` | `char` (fast, ASCII-only) |
| | `c.to_ascii_uppercase()` | `char` (fast, ASCII-only) |
| | `c.is_ascii_alphabetic()` | `bool` |
| | `c.is_ascii_digit()` | `bool` |
| | `c.is_ascii_hexdigit()` | `bool` |
| | `c.is_ascii_punctuation()` | `bool` |

For full case mapping (e.g., 'ß' → "SS"), use string methods.

## Floating-Point Semantics

| Rule | Description |
|------|-------------|
| **F1: IEEE 754** | Full compliance. Special values: `INFINITY`, `NEG_INFINITY`, `NAN` |
| **F2: NaN equality** | `NaN == NaN` → `false` (IEEE semantics) |
| **F3: NaN propagation** | `NaN` propagates through arithmetic |
| **F4: NaN checking** | Use `.is_nan()` to check, `.total_cmp()` for sorting |
| **F5: Text form** | `{}` and `to_string()` print the shortest decimal that reads back as the same value, always positional: `0.1 + 0.2` is `0.30000000000000004`, `1e21` is `1000000000000000000000`, `1e-7` is `0.0000001`. A whole number has no fraction: `1.0` is `1`. `-0.0` is `-0`; the specials are `inf`, `-inf` and `NaN`. An `f32` rounds at its own width, so an `f32` holding 0.1 prints `0.1`, not the double's `0.10000000149011612` |
| **F6: Scientific form** | `{:e}` is the same shortest digits as a mantissa with a bare integer exponent: `1.5e0`, `1.23456789e5`, `-1.2e-4`, `0e0`. A precision fixes the mantissa's decimals instead: `{:.2e}` of 1.5 is `1.50e0`. An integer under `{:e}` converts first, so `1500` is `1.5e3` (`std.fmt/S3`) |

**Methods:** `.is_nan()`, `.is_finite()`, `.abs()`, `.ceil()`, `.floor()`, `.round()`, `.sqrt()`, `.total_cmp()`

## Boolean

| Rule | Description |
|------|-------------|
| **BL1: Short-circuit** | `&&`, `\|\|` short-circuit evaluation |
| **BL2: Negation** | `!` negates |
| **BL3: No implicit conversion** | No implicit int↔bool conversion |

## Endian-Explicit Types

For binary data (`type.binary`), endian-explicit aliases specify byte order. Runtime values stored in native byte order — endian suffix only affects parsing and building.

| Rule | Description |
|------|-------------|
| **E1: Endian aliases** | `u16be`, `u16le`, `i32be`, `i32le`, etc. — specify byte order |
| **E2: Runtime type** | Stored as native type (`u16be` → `u16` at runtime) |
| **E3: No single-byte variants** | `u8`/`i8` have no endian variants — byte order irrelevant |

| Type | Size | Byte Order | Runtime Type |
|------|------|------------|--------------|
| `u16be`, `i16be` | 2 bytes | Big-endian | u16, i16 |
| `u16le`, `i16le` | 2 bytes | Little-endian | u16, i16 |
| `u32be`, `i32be` | 4 bytes | Big-endian | u32, i32 |
| `u32le`, `i32le` | 4 bytes | Little-endian | u32, i32 |
| `u64be`, `i64be` | 8 bytes | Big-endian | u64, i64 |
| `u64le`, `i64le` | 8 bytes | Little-endian | u64, i64 |
| `f32be`, `f32le` | 4 bytes | Big/Little | f32 |
| `f64be`, `f64le` | 8 bytes | Big/Little | f64 |

```rask
@binary
struct NetworkHeader {
    port: u16be      // Parsed/built as big-endian, stored as native u16
    addr: u32be
}

let header = try NetworkHeader.parse(bytes)
mut port: u16 = header.port   // Native u16
```

## Numeric Interfaces

| Rule | Description |
|------|-------------|
| **NT1: Common constants** | All numeric types provide `ZERO`, `ONE`, `MIN`, `MAX` |
| **NT2: Integer interface** | `interface Integer: Numeric { const MIN, MAX, BITS; }` |
| **NT3: Float interface** | `interface Float: Numeric { const INFINITY, NAN, EPSILON; func is_nan(); }` |

## Edge Cases

| Case | Rule | Handling |
|------|------|----------|
| Integer literal out of range | L1/L3/L7 | Compile error |
| Integer literal past `u128::MAX` | L8 | Compile error |
| Unsuffixed literal ambiguous | L1/L4 | Defaults to `i64` or `f64` |
| `n as char` | CH5 | Compile error — use `char.from_u32(n)` |
| Surrogate code point via `char.from_u32` | CH1/CH3 | Returns `none` |
| `char.from_u32_unchecked` with invalid | CH1 | Unsafe — undefined behavior |
| NaN in comparison | F2 | `NaN == NaN` is `false`, `NaN < x` is `false` |
| Float-to-int with NaN | CV11/CV14 | `.to<T>()` and `.round<T>()` fail with `NotFinite` |
| Float with a fraction → int | CV11 | `.to<T>()` fails with `NotExact` — use `.round<T>()` |
| `x.wrap<T>()` or `x.clamp<T>()` on a float | CV12/CV13 | Compile error — both are integers-only |
| `x.round<T>()` int→int | CV14 | Compile error — nothing to round; use `to`/`wrap`/`clamp` |
| `f64` → `f32` overflowing the range | CV14 | `.round<f32>()` gives ±infinity (IEEE), no failure |
| `let x: f64 = my_i32` | CV1a | Compile error — int→float is never implicit; write `my_i32 as f64` |
| `my_f64 + my_i64` | CV1a | Compile error (E0401) — same rule under an operator, either way round. An unsuffixed literal is not affected: it takes the slot's type, so `my_f64 + 1` is `my_f64 + 1.0` |
| Narrowing via `as` | CV2 | Compile error |
| `i64 as f32`, `i64 as f64` | CV1 | Compile error — inexact past 2^24 / 2^53. Use `.round<f32>()` |
| `true as i32` or `1 as bool` | BL3 | Compile error |

## Error Messages

**Narrowing cast via `as` [CV2]:**
```
ERROR [type.primitives/CV2]: cannot narrow i32 to i8 with `as`
   |
5  |  let x: i8 = big_val as i8
   |              ^^^^^^^^^^^^^ an i32 doesn't always fit in an i8

WHY: `as` is for conversions that can't lose anything. This one can, so it has
     to say what happens to a value that doesn't fit.

FIX: If it always fits, say so — being wrong becomes a panic, not a wrong number:

  let x = big_val.to<i8>()!

     If it might not fit, pick what to do about it:

  let x = big_val.wrap<i8>()          // keep the low bits
  let x = big_val.clamp<i8>()         // pin to -128..=127
  let x = big_val.to<i8>() catch _ => 0
```

The order matters. `to<T>()!` goes first because it's what most narrowing code
means, and a suggestion list that opens with `wrap` teaches people to reach for
bit-truncation when what they meant was "this fits" — silently wrong at the one
moment they were asserting couldn't happen.

**Inexact int→float via `as` [CV1]:**
```
ERROR [type.primitives/CV1]: cannot convert i64 to f32 with `as`
   |
7  |  let ratio = total as f32
   |              ^^^^^^^^^^^^ an f32 can't hold every i64 exactly

WHY: past 2^24 an f32 only lands on multiples of 128, so a billion-scale count
     comes back wrong by hundreds. `as` promises nothing was lost.

FIX: let ratio = total.round<f32>()   // nearest f32, rounding accepted
```

**Direct u32-to-char cast [CH5]:**
```
ERROR [type.primitives/CH5]: cannot cast u32 to char with `as`
   |
3  |  let c = n as char
   |            ^^^^^^^^^ not all u32 values are valid Unicode scalars

WHY: char must be a valid Unicode scalar value. Use runtime validation.

FIX: let c = char.from_u32(n)   // returns char?
```

**Implicit int↔bool [BL3]:**
```
ERROR [type.primitives/BL3]: no implicit conversion between bool and integer
   |
4  |  let flag: bool = 1
   |                      ^ expected bool, found i32

FIX: let flag: bool = n != 0
```

---

## Appendix (non-normative)

### Rationale

**P5 (char as dedicated type):** A dedicated `char` type guarantees validity at the type level. Without it, every function taking a "character" would need runtime validation. The compiler knows the value is always a valid Unicode scalar, enabling better optimization and clearer APIs (`c.is_alphabetic()` makes sense on a char, not on an arbitrary `u32`).

**CV1–CV4 (as = lossless only):** `as` being lossless-only means you can read `x as i64` and know nothing was lost. Lossy conversions name what they give up. Consistent with the overflow philosophy in `type.integer-overflow`.

**CV11–CV16 (methods, not syntax).** These were once phrase verbs — `x truncate to u8`, `x saturate to u8`, and a separate `x float to int T (saturating)` for floats, with a parenthesized modifier that existed nowhere else in the language. Methods replace all of it, for a reason that isn't token count: **the policy set is open and grammar can't be.** Float→int alone wants a rounding mode crossed with an out-of-range behaviour. Every combination is a name in a namespace and a line in a table; as syntax, each is a parse rule. Adding `floor` and `ceil` cost one row each, which is the argument working.

The float sub-family disappears in the move. There was never a second set of policies for floats — converting means the same thing there, on values that happen to have a fraction.

**CV12/CV13 (`wrap` and `clamp` are integers-only).** An earlier draft had `wrap` mean bit-truncation on integers and toward-zero on floats — one name, two mechanics, defended as both being the domain-standard reading of "throw away what doesn't fit". It doesn't survive the question *what would a float actually wrap?* Bit-truncating an IEEE pattern into an integer is a reinterpretation nobody wants, and toward-zero isn't wrapping at all — it's a rounding mode wearing the wrong word.

`clamp` went the same way for a different reason. It could be defined on floats, but to stay total it would have to pick a fraction policy silently, and it's the one member whose name can't say which — `(pos / cell).clamp<i32>()` gives 3 from 2.99 under nearest and 2 under toward-zero, with nothing at the site to tell you. The case that justified keeping it was colour quantization, `(channel * 255.0).clamp<u8>()`, and no such code exists in the tree: the single float→int site is `json.rk` asking whether a float is a whole number, which is `to`. A member kept for a hypothetical is a member the reader still has to learn. It comes back as one line the day something needs it.

Both restrictions leave float→int with exactly two entries, `to` and `round`, both fallible, each naming its fraction policy. Nothing about a float conversion is decided quietly.

**CV11 (`to` yields a result).** The common case by a wide margin is a length or a count moving into a smaller slot where the author knows it fits. That deserves the shortest name, and `to` is it. Yielding `T or ConvertError` rather than panicking directly is what lets one method serve every downstream: `!` to assert, `try` to propagate, `catch` to handle. The panic is spelled — one character, at the site, in the marker the language already uses for it — instead of being something you have to know about `to`.

It also removes the need for a separate optional-shaped member. An earlier draft had `check<T>() -> T?` alongside; once `to` fails rather than panics, `x.to<u8>() catch _ => 0` covers it, and a second spelling of the same test is a member the reader has to disambiguate for nothing.

That settles a question the old design couldn't answer. `truncate to` was the only form that read like "just do it", so it collected every "I know this fits" site in the tree and quietly wrapped them. The policy names now describe cases that are genuinely expected, and the assertion has its own word.

**CH3 (runtime construction returns `T?`):** `char.from_u32(n)` returning `char?` forces handling of invalid code points. The unsafe `char.from_u32_unchecked(n)` exists for performance-critical paths where validity is known.

**E1–E3 (endian types):** Endian-explicit types make byte order visible in struct definitions without runtime overhead. The type system handles conversion at parse/build boundaries, so application code works with native types.

### Patterns & Guidance

**Case conversion:** `to_lowercase()`/`to_uppercase()` use simple (1:1) Unicode mappings. For full case mapping (e.g., 'ß' → "SS"), use string methods. ASCII shortcuts (`to_ascii_lowercase()`) are faster when you know input is ASCII.

### See Also

- [Integer Overflow](integer-overflow.md) — Overflow behavior (`type.integer-overflow`)
- [Binary Structs](binary.md) — Endian-explicit types in binary parsing (`type.binary`)
- [SIMD Types](simd.md) — `Lanes<T, N>` and shorthand `f32x4` etc. (`type.simd`)
- C interop: primitives have C-compatible layout (`struct.c-interop`)
