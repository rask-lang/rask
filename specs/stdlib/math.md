<!-- id: std.math -->
<!-- status: decided -->
<!-- summary: Mathematical functions (trig, log, multi-arg) and constants in the math module -->

# Math

Dedicated `math` module for functions that don't attach to a single value (trig, logarithms, multi-argument). Common single-value operations (`abs`, `sqrt`, `pow`, `floor`, `ceil`, `round`, `min`, `max`) are methods on `f64`/`i64`.

## Constants

| Rule | Description |
|------|-------------|
| **C1: Float constants** | `math.PI`, `math.E`, `math.TAU`, `math.INF`, `math.NEG_INF`, `math.NAN` are `f64` |

| Constant | Value |
|----------|-------|
| `math.PI` | 3.14159265358979... |
| `math.E` | 2.71828182845904... |
| `math.TAU` | 6.28318530717958... (2 * PI) |
| `math.INF` | +infinity |
| `math.NEG_INF` | -infinity |
| `math.NAN` | Not a number |

## Trigonometric Functions

| Rule | Description |
|------|-------------|
| **T1: Trig** | `math.sin`, `math.cos`, `math.tan` take `f64` radians, return `f64` |
| **T2: Inverse trig** | `math.asin`, `math.acos`, `math.atan` return radians |
| **T3: atan2** | `math.atan2(y, x)` — two-argument arc tangent |

<!-- surface -->
```rask
extend math {
    func sin(x: f64) -> f64
    func cos(x: f64) -> f64
    func tan(x: f64) -> f64
    func asin(x: f64) -> f64
    func acos(x: f64) -> f64
    func atan(x: f64) -> f64
    func atan2(y: f64, x: f64) -> f64
}
```

## Exponential and Logarithmic Functions

| Rule | Description |
|------|-------------|
| **L1: exp** | `math.exp(x)` computes e^x |
| **L2: ln** | `math.ln(x)` is natural log (not `log` — avoids base ambiguity) |
| **L3: Explicit base** | `math.log2(x)` and `math.log10(x)` for base-2 and base-10 |

<!-- surface -->
```rask
extend math {
    func exp(x: f64) -> f64
    func ln(x: f64) -> f64
    func log2(x: f64) -> f64
    func log10(x: f64) -> f64
}
```

## Multi-Argument Functions

| Rule | Description |
|------|-------------|
| **M1: hypot** | `math.hypot(x, y)` computes sqrt(x^2 + y^2) without overflow |

<!-- surface -->
```rask
extend math {
    func hypot(x: f64, y: f64) -> f64
}
```

## Generic Comparison Functions (Prelude)

These are always available — no import needed. They work on any `Comparable` type, not just numbers.

| Rule | Description |
|------|-------------|
| **G1: min** | `min(a, b)` returns the smaller of two values. `T: Comparable`. It takes both arguments and hands one back, so a value that moves is moved in; a number or a `string` is copied in as usual |
| **G2: max** | `max(a, b)` returns the larger of two values. Same as G1 |
| **G3: clamp** | `clamp(value, lo, hi)` restricts value to [lo, hi]. `T: Comparable`. Takes all three |

<!-- surface -->
```rask
func min<T: Comparable>(take a: T, take b: T) -> T
func max<T: Comparable>(take a: T, take b: T) -> T
func clamp<T: Comparable>(take value: T, take lo: T, take hi: T) -> T
```

<!-- test: skip -->
```rask
// Work on any Comparable type — prelude, no import needed
let smaller = min(a, b)
let larger = max(a, b)
let bounded = clamp(score, 0, 100)

// Also work on strings (lexicographic), custom types, etc.
let first_name = min(name_a, name_b)
let newest = max(version_a, version_b)
```

There is no `math.min`/`math.max`/`math.clamp` and no `.min()`/`.max()` methods — the prelude functions are the one way.

## Conversion

| Rule | Description |
|------|-------------|
| **V1: Angle conversion** | `math.to_radians(degrees)` and `math.to_degrees(radians)` |

<!-- surface -->
```rask
extend math {
    func to_radians(degrees: f64) -> f64
    func to_degrees(radians: f64) -> f64
}
```

<!-- test: skip -->
```rask
import math

let angle = math.PI / 4.0
let result = math.sin(angle)
let dist = math.hypot(3.0, 4.0)   // 5.0
let clamped = clamp(150.0, 0.0, 100.0)  // 100.0 (prelude)
```

## Value Methods (not in math module)

| Rule | Description |
|------|-------------|
| **N1: f64 methods** | `abs`, `sqrt`, `pow`, `floor`, `ceil`, `round`, `is_nan`, `is_inf`, `is_finite` are methods on `f64` |
| **N2: i64 methods** | `abs` is a method on `i64` |

| Method | Available on | Example |
|--------|-------------|---------|
| `abs()` | f64, i64 | `x.abs()` |
| `sqrt()` | f64 | `x.sqrt()` |
| `pow(n)` | f64 | `x.pow(2.0)` |
| `floor()` | f64 | `x.floor()` |
| `ceil()` | f64 | `x.ceil()` |
| `round()` | f64 | `x.round()` |
| `is_nan()` | f64 | `x.is_nan()` |
| `is_inf()` | f64 | `x.is_inf()` |
| `is_finite()` | f64 | `x.is_finite()` |

<!-- surface -->
```rask
extend f64 {
    func abs(self) -> f64
    func sqrt(self) -> f64
    func pow(self, n: f64) -> f64
    func floor(self) -> f64
    func ceil(self) -> f64
    func round(self) -> f64
    func is_nan(self) -> bool
    func is_inf(self) -> bool
    func is_finite(self) -> bool
}

extend i64 {
    func abs(self) -> i64
}
```

## Error Messages

```
ERROR [std.math/N1]: no method `sin` on type f64
   |
5  |  let r = x.sin()
   |              ^^^ f64 does not have a sin method

WHY: Trig functions are in the math module, not on f64.

FIX: Use math.sin(x) instead.
```

## Edge Cases

| Case | Rule | Handling |
|------|------|----------|
| `math.ln(0.0)` | L2 | Returns `NEG_INF` |
| `math.ln(-1.0)` | L2 | Returns `NAN` |
| `math.sqrt(-1.0)` | N1 | Returns `NAN` |
| `math.sin(NAN)` | T1 | Returns `NAN` (NaN propagates) |
| `clamp(NAN, 0.0, 1.0)` | G3 | Returns `NAN` |
| `math.INF + math.NEG_INF` | C1 | Returns `NAN` |
| `math.NAN.is_nan()` | N1 | Returns `true` |

---

## Appendix (non-normative)

### Rationale

**L2 (ln not log):** `log` is ambiguous — base-e, base-2, or base-10? `ln` is unambiguous. `log2` and `log10` are explicit.

**N1 (methods vs module):** Single-value operations (`x.abs()`, `x.sqrt()`) read naturally as methods. Multi-argument or transcendental functions (`math.atan2(y, x)`, `math.sin(x)`) don't attach to one value, so they live in the module.

### Patterns & Guidance

**Distance and angle:**

<!-- test: parse -->
```rask
import math

func distance(x1: f64, y1: f64, x2: f64, y2: f64) -> f64 {
    return math.hypot(x2 - x1, y2 - y1)
}

func angle_between(x1: f64, y1: f64, x2: f64, y2: f64) -> f64 {
    return math.atan2(y2 - y1, x2 - x1)
}
```

### Implementation

All functions map directly to platform `libm` or hardware FPU instructions. No allocation, no error returns -- pure numeric operations following IEEE 754 semantics.

### See Also

- `std.time` — Duration arithmetic
