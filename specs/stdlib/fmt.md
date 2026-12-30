<!-- id: std.fmt -->
<!-- status: decided -->
<!-- summary: String formatting via format(), Displayable/Debug interfaces, Error auto-bridge, println interpolation -->

# Formatting

`format(template, args...)` with `{}`, `{0}`, `{name}`, `{:spec}` placeholders. `Displayable` and `Debug` interfaces for type-to-string conversion. `println`/`print` do implicit `{name}` interpolation.

## format() Function

| Rule | Description |
|------|-------------|
| **F1: Signature** | `format(template: string, args...) -> string` |
| **F2: Positional** | `{}` uses next arg; `{0}`, `{1}` use explicit index. Cannot mix auto and explicit |
| **F3: Named** | `{name}` captures variable from scope. Cannot mix with positional |
| **F4: Escape** | `\{` and `\}` produce literal `{` and `}`. Raw strings (`r"…"`) don't interpolate, so their braces are text |

Arguments after the template are compiler support (CM1), so the declaration has the template alone.

<!-- surface -->
```rask
func format(template: string) -> string
```

## Format Specifiers

| Rule | Description |
|------|-------------|
| **S1: Grammar** | `{[arg_id][:[[fill]align][0][width][.precision][type]]}` |
| **S2: Align** | `<` left, `>` right, `^` center. Fill defaults to space; a lone `0` before the width fills with zeros and right-aligns. With no align given, numbers go right, text goes left |
| **S3: Types** | `debug`, `x`/`X` hex, `b` binary, `o` octal, `e` scientific. Hex, binary and octal show the bit pattern at the value's own width: an `i8` of -1 is `ff`, an `i32` of -255 is `ffffff01` |
| **S4: Width is columns** | Width counts **display columns**, not bytes and not scalars — `s.width()` (`std.strings/U2`). A CJK character is two columns, a combining mark is zero. This is what makes a padded table align |
| **S5: Precision truncates text** | On text, `.n` cuts to at most `n` display columns without splitting a grapheme — `s.truncate(n)`. On floats it's decimal places, as before; under `e` it's the mantissa's (`type.primitives/F6`) |
| **S6: Width and precision can be runtime** | Both slots take either a decimal literal or an identifier captured from scope: `{:<w}` pads to the value of `w`. Same capture rule as `{name}` (I1) — digits are a literal, a name is a variable |

| Specifier | Example | Result |
|-----------|---------|--------|
| `{}` | `format("{}", 42)` | `"42"` |
| `{:debug}` | `format("{:debug}", vec)` | `"[1, 2, 3]"` |
| `{:x}` | `format("{:x}", 255)` | `"ff"` |
| `{:X}` | `format("{:X}", 255)` | `"FF"` |
| `{:b}` | `format("{:b}", 10)` | `"1010"` |
| `{:>10}` | `format("{:>10}", "hi")` | `"        hi"` |
| `{:0>10}` | `format("{:0>10}", 42)` | `"0000000042"` |
| `{:.3}` | `format("{:.3}", 3.14159)` | `"3.142"` |
| `{:e}` | `format("{:e}", 1500.0)` | `"1.5e3"` — shortest digits, bare exponent (`type.primitives/F6`) |
| `{:.2e}` | `format("{:.2e}", 1.5)` | `"1.50e0"` |
| `{:.6}` | `format("{:.6}", "internationalization")` | `"intern"` |
| `{:<w}` | `format("{:<w}", name)` | pads to the runtime value of `w` |

<!-- test: parse -->
```rask
let hex = format("0x{:08X}", 0xDEAD)
let table = format("{:<10} {:>8}", "Name", "Score")
```

### Why columns (S4)

A width that counts bytes or scalars produces a table that only lines up for
ASCII, which is how most CLI tools end up with crooked output the moment a name
has an accent in it:

<!-- test: skip -->
```rask
// Both entries are 5 columns wide. Only a column-counting width knows that.
println(format("{:<8}|", "Tokyo"))   // "Tokyo   |"
println(format("{:<8}|", "東京"))     // "東京    |"  — 2 chars, 4 columns
```

Measure a column, then pad to it — that's the whole reason S6 exists:

<!-- test: skip -->
```rask
mut w = 0
for row in rows {
    w = max(w, row.name.width())
}
for row in rows {
    println(format("{:<w} {:>8}", row.name, row.score))
}
```

For ASCII text this costs a flag test — `width()` is `len()` when the string is
ASCII (`std.strings/U4`).

## Displayable Interface

| Rule | Description |
|------|-------------|
| **D1: Interface** | `interface Displayable { func to_string(self) -> string }`. `to_string()` renders any value; the one conversion to text that can fail, `cstring`'s, is `decode()` and isn't part of this interface |
| **D2: Primitives** | All primitive types implement `Displayable` by default |
| **D3: Structs opt-in** | Structs do NOT auto-implement `Displayable` — must add via `Type implements Displayable` |
| **D4: Required for {}** | `format("{}", x)` calls `to_string()`. Compile error if `Displayable` not implemented. `print(x)` and `println(x)` are the same rule with a different spelling — each argument is rendered through `to_string()`, so a value that can't render is rejected at the call and one that can uses its own impl. Two ways to reach the renderer, one renderer. In a generic body a type parameter renders only when one of its bounds does (`Displayable`, `Error`, `Integer`, `Float`): the body is checked once for every type it may be called with |
| **D5: Error bridge** | Types satisfying `Error` (have `message(self) -> string`) auto-satisfy `Displayable` — `to_string()` calls `message()`. No boilerplate needed for error types in `format("{}", err)` |

<!-- surface -->
```rask
interface Displayable {
    func to_string(self) -> string
}
```

<!-- test: parse -->
```rask
struct Point { x: f64, y: f64 }

Point implements Displayable {
    func to_string(self) -> string {
        return format("({}, {})", self.x, self.y)
    }
}
```

**Error types are automatically Displayable (D5):**

<!-- test: parse -->
```rask
enum AppError {
    NotFound(path: string),
    Timeout,
}

extend AppError {
    func message(self) -> string {
        match self {
            NotFound(path) => format("not found: {}", path),
            Timeout => "timed out",
        }
    }
}

// No extend with Displayable needed — Error types get it for free
// format("{}", AppError.Timeout) → "timed out"
```

## Debug Interface

| Rule | Description |
|------|-------------|
| **G1: Interface** | `interface Debug { func debug(self) -> string }` |
| **G2: Auto-derive** | All types auto-derive `Debug` by default. A struct or variant renders the way it's built: `Point(x: 1, y: 2)`, `Shape.Rect(w: 3, h: 4)`, `Shape.Circle(1.5)`. The whole value renders, however deep: a type that holds itself (`Expr.Call(string, Vec<Expr>)`) prints every level |
| **G3: Override** | A type's own `debug`, in `Type implements Debug` or an `extend` block, replaces the derived one. It has G1's shape, `func debug(self) -> string`: any other `debug` on a type is a compile error (E1009), in a block for any interface |
| **G4: Debug format** | `format("{:debug}", x)` calls `debug()` |
| **G5: Map order** | A `Map` renders its entries sorted by key. A key with no ordering falls back to sorting the rendered entries |
| **G6: Wrappers** | A wrapper renders as what it holds, in that value's own debug form, with no wrapper name around it. A present `T?` is its payload and an absent one is `none`. A `T or E` is whichever side it holds, so an error enum shows its type (`Oops.Bad`) and a success shows the value. A union error renders as the member it holds. A `Heap<T>` renders as the value in its block. A `Link<T>` renders as the node it names; a rack can link back to a node already printed, so after four links in a row the node renders as `…`. A struct that reads as a field (`type.reads-as`), such as a string slice or view, renders as that field, wherever it sits: `Line(text: "hi", n: 1)` |

<!-- surface -->
```rask
interface Debug {
    func debug(self) -> string
}
```

The verb matches the interface and the specifier — `Debug`, `{:debug}`, `debug()`.

G5 exists because a map has no order to report. Iteration order is unspecified
and seeded per process (`std.collections`, `determinism/D7`), so printing the
table's order would print something different on every run. The renderer picks
one instead, and sorted-by-key is the one a reader expects.

<!-- test: run | Point(x: 1, y: 2) -->
```rask
struct Point { x: f64, y: f64 }

let p = Point(x: 1.0, y: 2.0)
println(format("{:debug}", p))    // Point(x: 1, y: 2)
```

## println / print Interpolation

| Rule | Description |
|------|-------------|
| **I1: Variable capture** | `println("Hello, {name}!")` interpolates `name` from scope |
| **I2: Field access** | `{point.x}` works for dotted field access |
| **I3: Expressions** | A hole holds any expression: `{x + y}`, `{items.len()}`, `{m.get("k") ?? 0}`. The hole is code, so a string inside it uses plain quotes |
| **I4: No constants** | `{0}`, `{true}`, `{"x"}` are errors. A constant goes in the text as written; a hole is for a value only known when the string is built. `{0}` is a positional placeholder, in `format` (F2) and in a variant's `@message` (`type.errors/ER36`), and means nothing anywhere else |

<!-- surface -->
```rask
func println(msg: string)
func print(msg: string)
```

<!-- test: skip -->
```rask
let name = "world"
println("Hello, {name}!")              // Hello, world!

let point = Point(x: 1.0, y: 2.0)
println("Position: {point.x}, {point.y}")
```

## Error Messages

```
ERROR [std.fmt/D4]: type does not implement Displayable
   |
5  |  println(format("{}", my_struct))
   |                       ^^^^^^^^^ `MyStruct` does not implement Displayable

WHY: {} calls to_string(), which requires the Displayable interface.

FIX 1: Add Displayable implementation:

  MyStruct implements Displayable {
      func to_string(self) -> string { ... }
  }

FIX 2: If this is an error type, add message() instead (auto-bridges to Displayable):

  extend MyStruct {
      func message(self) -> string { ... }
  }
```

```
ERROR [std.fmt/F2]: cannot mix auto and explicit positional args
   |
3  |  format("{} {0}", a, b)
   |          ^^ ^^^ mixed auto ({}) and explicit ({0})

WHY: Mixing auto-index and explicit index is ambiguous.

FIX: Use all auto ({}, {}) or all explicit ({0}, {1}).
```

## Edge Cases

| Case | Rule | Handling |
|------|------|----------|
| Missing arg for `{2}` | F2 | Compile-time error (when possible) or runtime panic |
| Type without Displayable in `{}` | D4 | Compile-time error |
| Error type in `{}` | D5 | Auto-bridges — calls `message()` |
| Lone `{` or `}` in a string | F4 | Compile error: a brace that opens or closes no hole is a typo or text, and text is escaped |
| `{{` in a string or template | F4 | Compile error: write `\{` |
| Empty template | F1 | Returns empty string |
| `format("{:debug}", x)` on auto-derived type | G2 | Shows struct fields / enum variants |
| Text already wider than the width | S4 | Printed in full — width pads, it never truncates. Use `.n` to cut |
| `{:<x}` where `x` is a variable | S6 | Reads as hex type, not width. A runtime width can't be named `x`, `X`, `b`, `o`, `e` or `debug`; the error says so and suggests renaming |
| `{:.n}` on a value that isn't text or float | S5 | Compile error — precision means columns or decimals, nothing else |
| Runtime width naming an undefined variable | S6 | Compile error, same as `{name}` capture (I1) |

## Implementation Notes

`Debug`'s verb is `debug()` and `Displayable`'s is `to_string()`, on both
backends. `{x}` and `print(x)` desugar to `x.to_string()`.

Two more gaps in this spec, both filed: `{:debug}` is checked against
`Displayable` instead of `Debug`, so a plain struct is rejected and the two
backends disagree about what `{:debug}` renders (#1032); and runtime width (S6)
isn't implemented.

## Compiler Mechanism

| Rule | Description |
|------|-------------|
| **CM1: Compiler-known** | `format()` is a compiler-known function, not a regular function. It accepts variable arguments through compiler support (`struct.modules/BF4`), not through a general variadic mechanism |
| **CM2: Template parsing** | The compiler parses the template string at compile time, extracting placeholder positions, names, and format specifiers |
| **CM3: Per-arg type check** | Each argument is type-checked against its placeholder: `{}` requires `Displayable`, `{:debug}` requires `Debug`, `{:x}` requires integer type |
| **CM7: Width lowering** | A literal width on an argument the compiler knows is ASCII (a literal, or a value whose ASCII flag is statically true) lowers to byte padding with no column measurement. Otherwise it calls `width()`, which itself branches on the flag (`std.strings/U4`) |
| **CM4: Compile-time errors** | Missing arguments, type mismatches, and malformed specifiers are compile-time errors. No runtime formatting failures for static templates |
| **CM5: Codegen** | The compiler generates specialized string-building code per call site. No runtime template parsing for static templates |
| **CM6: Comptime folding** | When all arguments are comptime-known, the result is a static string |

`println` and `print` use the same mechanism for interpolation: the compiler rewrites `println("Hello, {name}!")` into string-building code at compile time.

---

## Appendix (non-normative)

### Rationale

**D3 (structs opt-in):** Auto-deriving Displayable would produce output that looks intentional but isn't. Debug auto-derives because it's for developers. Displayable is for users, so you write it.

**D5 (Error bridge):** Every error type already has `message()` — requiring a separate `to_string()` that just calls `message()` is pure boilerplate. The compiler auto-bridges: if a type has `message(self) -> string`, it satisfies `Displayable` with `to_string()` delegating to `message()`. If you want different Displayable output than the error message, override with an explicit `Type implements Displayable`.

**I3 (expressions):** Without `+` on strings, interpolation is how text and values combine, so a hole that took only names would push every `items.len()` into a temporary first. A hole is parsed as ordinary code, so it reads the way the same expression reads anywhere else.

**S4–S6 (columns, truncation, runtime width):** The grammar shipped with a `width` slot that never said what it counted, and the spec's own tabular example was the thing that breaks when you guess wrong. Bytes and scalars both give a table that lines up until someone's name has an accent in it — which is the failure mode of most CLI tools in most languages, because their format width counts the wrong unit and nobody notices until a bug report arrives from Japan.

Columns is the only answer that makes the example true. It costs a flag test for ASCII text (`std.strings/U4`) and a table lookup otherwise, and CM7 removes even the flag test when the compiler can see the argument is ASCII.

S6 exists because the actual table-formatting task is two passes — measure the widest cell, then pad every row to it — and a format string with only literal widths can't express the second pass. Padding to a name from scope reuses the `{name}` capture rule rather than inventing `{:width$}`.

**D1/G1 (`to_string` and `debug` as verbs):** `to_string()` renders any value, and a slice or a `StringView` rendering as its own text is the same operation, so there is no second verb. The one conversion that can fail, `cstring`'s, is `decode()`, which is why `cstring` isn't `Displayable`. `debug()` is the developer-facing twin, matching `{:debug}`.

### Patterns & Guidance

**Tabular output:**

<!-- test: parse -->
```rask
println(format("{:<20} {:>10} {:>10}", "Item", "Qty", "Price"))
println(format("{:<20} {:>10} {:>10.2}", "Widget", 5, 9.99))
```

**Custom Displayable with hex:**

<!-- test: parse -->
```rask
struct Color { r: u8, g: u8, b: u8 }

Color implements Displayable {
    func to_string(self) -> string {
        return format("#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
    }
}
```

**StringBuilder for loops:** `format()` allocates a new string each call. For repeated formatting, use `StringBuilder`:

<!-- test: skip -->
```rask
mut b = StringBuilder.with_capacity(1024)
for item in items {
    b.push("{item.name}: {item.value}\n")
}
let report = b.build()
```

### Integration

- `format()` does not return errors. Missing args or type mismatches are compile-time errors or runtime panics.
- `format()` on comptime-known args produces a static string.
- `format()` is pure -- no shared state, safe from any thread.

### See Also

- `std.strings` — `format()` returns a `string`, uses `StringBuilder` internally
- `type.interfaces` — Displayable and Debug are standard interfaces
- `type.errors` — Error types auto-bridge to Displayable (D5)
