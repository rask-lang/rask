<!-- id: type.tuples -->
<!-- status: decided -->
<!-- summary: Anonymous product types with positional access, destructuring, and structural equality -->
<!-- depends: memory/value-semantics.md, types/structs.md -->
<!-- implemented-by: compiler/crates/rask-parser/, compiler/crates/rask-check/ -->

# Tuple Types

Anonymous product types. Use when naming fields adds nothing — function returns, table-driven tests, temporary grouping. For anything with meaning, or anything you store and reuse, use a struct.

## Tuple Syntax

| Rule | Description |
|------|-------------|
| **TU1: Type syntax** | `(T1, T2, ..., Tn)` denotes a tuple type (arity ≥ 2) |
| **TU2: Literal syntax** | `(v1, v2, ..., vn)` constructs a tuple value (arity ≥ 2) |
| **TU3: No empty or 1-tuples** | `()` is not a tuple — it's call syntax. For the zero-sized type, use `void` (`type.primitives/P6`). `(T)` is a parenthesized expression, not a 1-tuple |

<!-- test: parse -->
```rask
let pair: (i32, string) = (42, "hello")
let nested: ((i32, i32), string) = ((1, 2), "point")
```

## Element Access

| Rule | Description |
|------|-------------|
| **TU5: Positional access** | `.0`, `.1`, `.2`, etc. access tuple elements by position |
| **TU6: Bounds checked** | Accessing beyond tuple length is a compile error |

<!-- test: parse -->
```rask
let point = (10, 20)
let x = point.0
let y = point.1
```

Destructuring also works:

<!-- test: parse -->
```rask
let point = (10, 20)
let (x, y) = point
```

## Value Semantics

| Rule | Description |
|------|-------------|
| **TU7: Tuples move** | A tuple is never Copy, whatever it holds (`mem.value/VS5c`). Reading `.0` or destructuring copies an element that copies. A pair that should copy as a whole is a `@copies` struct |
| **TU8: Cloneable** | Tuples are Cloneable when all elements are Cloneable |
| **TU9: Equality** | `==` and `!=` work when all elements support equality |
| **TU10: Layout** | Struct layout rules apply: elements in order, padded for alignment (see `comp.mem-layout`) |
| **TU11: Hashable** | Tuples are Hashable when all elements are Hashable, hashing element by element — so a tuple keys a `Map`. Same rule structs get from `type.generics/HA1`, which TU10 makes the same thing |

## Edge Cases

| Case | Rule | Handling |
|------|------|----------|
| `()` in type position | TU3 | Error: use `void` for the zero-sized type |
| Single without comma `(x)` | TU3 | Parenthesized expression, not a tuple |
| Named field access on tuple `.name` | TU5 | Error: tuples use positional access |
| Index out of range `.3` on 2-tuple | TU6 | Compile error |

## Error Messages

**Positional access out of bounds [TU6]:**
```
ERROR [type.tuples/TU6]: tuple index out of bounds
   |
3  |  let z = pair.2
   |                 ^ index 2 out of range for (i32, i32) (length 2)

FIX: Valid indices are .0 and .1.
```

---

## Appendix (non-normative)

### Rationale

**TU1–TU3 (syntax):** Parenthesized, comma-separated — same convention as Python, Rust, Swift. Tuples are arity ≥ 2 only: 0-tuples and 1-tuples are degenerate and confuse `()` (call syntax) and `(x)` (grouping). The zero-sized type is `void`, a keyword (`type.primitives/P6`), not an empty tuple — I don't need the ML-style empty-product unification to cover a case users never write.

**TU5 (positional access):** `.0`, `.1` instead of named fields. If you need names, use a struct — `type.structs/S1` requires named fields precisely because tuples fill the anonymous gap. Two tools, clear boundary.

**TU7 (tuples move):** A tuple has no declaration to put `@copies` on, and I don't want its size deciding instead: `(f64, f64)` copying while `(f64, f64, f64)` moves is the rule structs just got rid of. A tuple is for values taken apart on the spot (`let (q, r) = divmod(a, b)`), and there it never needs to copy. The reasoning and the measured cost are in `mem.value`.

### Patterns & Guidance

#### When to use tuples vs structs

| Use case | Choice | Why |
|----------|--------|-----|
| Function returning two values | Tuple | Short-lived, callers destructure immediately |
| Table-driven test data | Tuple | `for (input, expected) in [...]` is clean |
| Map iteration | Tuple | `for (key, value) in map` |
| Anything stored in a struct field | Struct | Named fields document intent |
| More than 3 elements | Struct | Positional access gets confusing |

#### Table-driven tests (see `std.testing/T5`)

<!-- test: parse -->
```rask
test "add cases" {
    for (a, b, expected) in [(1, 2, 3), (0, 0, 0), (-1, 1, 0)] {
        check a + b == expected
    }
}
```

### See Also

- `type.structs/S1` — structs require named fields (tuples are the anonymous counterpart)
- `comp.mem-layout` — tuple memory layout details
- `std.testing/T5` — tuple iteration in tests
- `ctrl.flow` — destructuring syntax for tuples
