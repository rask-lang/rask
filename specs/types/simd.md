<!-- id: type.simd -->
<!-- status: decided -->
<!-- summary: Explicit SIMD vectors `Lanes<T, N>` with a fixed lane count the program picks; every operation gives the same bits on every machine; auto-broadcast, method-style masking -->
<!-- depends: types/primitives.md, types/integer-overflow.md, types/operators.md, types/generics.md, determinism.md -->

# SIMD Types

Explicit vector types: `Lanes<T, N>`, written `f32x8` and the like. The program picks the lane count; there is no "whatever this CPU has" width. Operators broadcast scalars. Masking is `.where()`. Reductions are methods.

Every operation gives the same bits on every machine (`determinism/D12`). A wider machine runs it faster; it never runs it differently.

## Vector Type

| Rule | Description |
|------|-------------|
| **T1: Type form** | `Lanes<T, N>`. T is a primitive numeric type or `bool`, N a power of two from 2 to 64 |
| **T2: Element types** | `i8`, `i16`, `i32`, `i64`, `u8`, `u16`, `u32`, `u64`, `f32`, `f64`, and `bool` for masks |
| **T3: Lane count** | A power of two, known at compile time. Anything else is a compile error |
| **T4** | Deleted. It was `native`, a lane count the compiler picked per target (4 `f32` lanes on SSE and NEON, 8 on AVX2, 16 on AVX-512). A loop that steps by the native width adds its floats in a different order on each machine, so the same program summed the same data to different bits. See DT2 |
| **T5: Any width runs everywhere** | A lane count wider than the hardware's registers is legal on every target. The compiler splits it into register-sized pieces (an `f32x16` is four `f32x4`s on NEON) and joins them back in lane order. Only speed differs |

**Shorthand aliases:** `f32x4 = Lanes<f32, 4>`, `i32x8 = Lanes<i32, 8>`, `boolx4 = Lanes<bool, 4>`. Pattern: `{type}x{lanes}`.

**Picking a width.** Pick the width the hot machine wants and accept the split elsewhere: `f32x8` is right for AVX2 and costs two instructions per op on NEON. If the code must be fast on both, write the loop with `f32x8`; four-lane hardware runs it as two `f32x4`s with nothing lost but the loop overhead.

## Construction

| Rule | Description |
|------|-------------|
| **C1: Literal** | `[a, b, c, d]`. The lane count must match the type |
| **C2: Repeat** | `[x; N]` repeats x in every lane |
| **C3: Splat** | `splat<T, N>(x)` broadcasts explicitly |
| **C4: Default** | `default` is all zero |
| **C5: Load** | `Lanes<T, N>.load(src)` loads N lanes from a `Vec<T>` or slice |

<!-- test: skip -->
```rask
let v1: f32x4 = [1.0, 2.0, 3.0, 4.0]   // literal
let v2: f32x4 = [0.0; 4]                // repeat
let v3: f32x4 = default                 // zero
let v4 = splat<f32, 4>(x)               // broadcast a scalar
```

## Arithmetic and Broadcasting

| Rule | Description |
|------|-------------|
| **A1: Element-wise** | All arithmetic operators (`+`, `-`, `*`, `/`, `%`, unary `-`) work lane by lane, each lane exactly as the scalar operator would (DT1) |
| **A2: Same type required** | Both operands have the same T and N, or one is a scalar T |
| **A3: Scalar broadcast** | A scalar operand is broadcast to every lane |
| **A4: Integer lanes check like scalars** | `+`, `-`, `*` and unary `-` on integer lanes panic if any lane overflows (`type.overflow/OV1`); `/` and `%` panic if any divisor lane is zero, or on `MIN / -1` (OV2, OV3). `.wrapping_add(b)`, `.wrapping_sub(b)`, `.wrapping_mul(b)`, `.saturating_add(b)` and `.saturating_sub(b)` are the opt-outs, lane by lane |

<!-- test: skip -->
```rask
let v: f32x8 = [1, 2, 3, 4, 5, 6, 7, 8]
v * 2.0           // [2, 4, 6, 8, 10, 12, 14, 16]
v * 2.0 + 0.5     // two roundings per lane, never fused (DT1)
```

## Comparisons

| Rule | Description |
|------|-------------|
| **CMP1: Mask result** | Comparisons (`==`, `!=`, `<`, `<=`, `>`, `>=`) produce `Lanes<bool, N>` |
| **CMP2: Broadcast applies** | Scalar comparison operands broadcast |
| **CMP3: NaN compares like a scalar** | A lane holding NaN compares false to everything, itself included, and `!=` true (`type.primitives/F2`) |

<!-- test: skip -->
```rask
let a: f32x4 = [1, 2, 3, 4]
let b: f32x4 = [2, 2, 2, 2]
let mask: boolx4 = a > b   // [false, false, true, true]
```

## Bitwise Operations (Integer Lanes)

| Rule | Description |
|------|-------------|
| **BW1: Element-wise** | `&`, `\|`, `^`, `~` work lane by lane |
| **BW2: Shift** | `<<`, `>>` work lane by lane with a scalar shift amount. An amount at or past the lane's bit width panics (`type.overflow/SH1`); `.wrapping_shl(n)` and `.wrapping_shr(n)` mask it (SH2). x86 gives 0 for an oversized shift and ARM does not, so neither is allowed to answer |

## Masking and Selection

| Rule | Description |
|------|-------------|
| **K1: Conditional select** | `a.where(mask, else: b)` picks lane by lane |
| **K2: Mask operations** | `&`, `\|`, `!` on masks; `.any()`, `.all()`, `.none()`, `.count()` queries |

<!-- test: skip -->
```rask
let a: f32x4 = [1, 2, 3, 4]
let b: f32x4 = [10, 20, 30, 40]
let mask: boolx4 = [true, false, true, false]
let result = a.where(mask, else: b)  // [1, 20, 3, 40]
```

## Min and Max

| Rule | Description |
|------|-------------|
| **MM1: Lane-wise min and max** | `a.min(b)` is, in each lane, `a < b ? a : b`, and `a.max(b)` is `a > b ? a : b`: the scalar `min` and `max` (`std.math/G1`, G2), lane by lane. So a NaN in either lane gives `b`'s lane, and `min(-0.0, 0.0)` gives `0.0`. This is x86's `minps` rule; ARM's `fmin` returns NaN instead, so on ARM the compiler emits a compare and a select |

## Reductions

| Rule | Description |
|------|-------------|
| **R1: Collapse to scalar** | `.sum()`, `.product()`, `.min()`, `.max()`, `.reduce(op)` |
| **R2** | Deleted. It let float reductions reorder and offered `.reduce_ordered()` for left to right. Reordering a float sum changes its bits, so "may reorder" meant a different answer per machine. R3 fixes one order for every reduction |
| **R3: One tree, every target** | A reduction over N lanes combines the low half with the high half, lane by lane, then repeats on the result until one lane is left: `reduce(v) = v[0]` when N is 1, else `reduce(op(v[0..N/2], v[N/2..N]))`, with the low half as the left operand. For `[a, b, c, d]` that's `(a + c) + (b + d)`. It is the order a shuffle-and-add loop produces on any hardware, so it costs nothing |
| **R4: Reductions check like arithmetic** | An integer `.sum()` or `.product()` panics if any step of the R3 tree overflows, even where another order would have fit. `.min()` and `.max()` use MM1 at each step, so where NaN lands in the tree decides which lane wins, and the tree is fixed |

<!-- test: skip -->
```rask
let v: f32x8 = [1, 2, 3, 4, 5, 6, 7, 8]
v.sum()      // ((1+5) + (3+7)) + ((2+6) + (4+8)) = 36.0
v.min()      // 1.0
v.reduce(+)  // 36.0
```

A program that wants a different order writes it: `v[0] + v[1] + v[2] + v[3]` is left to right.

## Lane Access

| Rule | Description |
|------|-------------|
| **LA1: Indexing** | `v[i]` reads or writes lane i. Out of bounds is a compile error when i is known at compile time, a panic otherwise |
| **LA2: Slicing** | `v[0..4]` extracts contiguous lanes; the bounds must be known at compile time |

## Shuffles

| Rule | Description |
|------|-------------|
| **SH1: Single-vector** | `v.shuffle([indices])`, indices known at compile time |
| **SH2: Two-vector** | `shuffle(a, b, [indices])`: indices 0..N pick from a, N..2N from b |
| **SH3: Convenience methods** | `.reverse()`, `.rotate_left(n)`, `.rotate_right(n)`, `.interleave_low(other)`, `.interleave_high(other)` |

<!-- test: skip -->
```rask
let v: f32x4 = [1, 2, 3, 4]
v.shuffle([3, 2, 1, 0])   // [4, 3, 2, 1]
v.shuffle([0, 0, 0, 0])   // [1, 1, 1, 1]
```

## Memory Operations

| Rule | Description |
|------|-------------|
| **MEM1: Load/store** | `.load(v)` and `.store(v)` on a `Vec<T>` or slice, bounds-checked |
| **MEM2: Aligned variants** | `.load_aligned()` / `.store_aligned()` require `N * sizeof(T)` alignment. A misaligned address panics, in every build |
| **MEM3: Masked load/store** | `.load_masked(v, mask, default:)` / `.store_masked(v, mask)`. Lanes outside the mask are neither read nor written, so they are not bounds-checked |
| **MEM4: Gather/scatter** | `data.gather(indices)` / `data.scatter(indices, values)`, every index bounds-checked. Non-contiguous, roughly 10–20x slower than a load |
| **MEM5: Scatter writes in lane order** | When two lanes of a scatter name the same index, the higher lane's value is the one left there, as if the lanes were stored one at a time from lane 0 up |

## Type Conversions

| Rule | Description |
|------|-------------|
| **CV1: Widen** | `.widen_low()` / `.widen_high()`: to a larger type, half the lanes |
| **CV2: Narrow** | `.narrow_saturate()` / `.narrow_truncate()`: to a smaller type, twice the lanes, clamping or wrapping each lane |
| **CV3: Bitcast** | `.bitcast<U>()` reinterprets the bits; total size must match. A float lane holding NaN reads as the canonical NaN, `0x7fc00000` for `f32` and `0x7ff8000000000000` for `f64`, the same bits `to_bits` gives (`std.bits`). x86 and ARM leave different payloads in a NaN, and this is the one place a program could see them |
| **CV4: Numeric** | The scalar conversions (`type.primitives`: `to`, `round`, `floor`, `ceil`, `wrap`, `clamp`) apply lane by lane, under the same name and type argument: `v.floor<i32>()` on an `f32x8` gives an `i32x8`. One that can fail fails if any lane fails, with the lowest failing lane's error. Nothing converts by the hardware's rule, so an out-of-range lane is an error on every target, not `0x80000000` on x86 and a saturated value on ARM |

## Determinism

The rules above already pin each operation. This section says what holds for them together, and what the compiler must not do.

| Rule | Description |
|------|-------------|
| **DT1: A lane is a scalar** | Every lane-wise operation gives, in each lane, the bits the scalar operation gives on those operands: correctly rounded IEEE arithmetic and `sqrt`, round to nearest, subnormals kept, no fused multiply-add (`determinism/D12`). No approximate reciprocal or reciprocal square root is ever emitted for `/` or `sqrt` |
| **DT2: Same bits on every target** | For the same inputs, every operation in this spec gives the same bits on every target and both backends, NaN payloads aside, and those can only be seen through CV3, which canonicalizes them |
| **DT3: The optimizer keeps the order** | The compiler may vectorize, split (T5) or schedule as it likes, but may not reassociate float operations, contract `a * b + c`, or replace a reduction's tree with another. A scalar loop the compiler auto-vectorizes is held to the same rule: its float results are the scalar loop's |

`tests/float_gate.sh` holds the implementation to DT2 on x86-64 and aarch64 once SIMD values run on a backend.

## Edge Cases

| Case | Rule | Behavior |
|------|------|----------|
| Lane count mismatch in operation | A2 | Compile error |
| Element type mismatch | A2 | Compile error |
| Lane count not a power of two, or above 64 | T3 | Compile error |
| `native` as a lane count | T4 | Compile error: there is no per-target width |
| `f32x16` on a four-lane target | T5 | Runs as four `f32x4`s, same bits |
| Integer lane overflow | A4 | Panic |
| Shift amount at or past the bit width | BW2 | Panic |
| NaN in `min`/`max` | MM1 | `b`'s lane |
| Out-of-bounds index (compile time) | LA1 | Compile error |
| Out-of-bounds index (run time) | LA1 | Panic |
| Misaligned `load_aligned` | MEM2 | Panic |
| Scatter with a repeated index | MEM5 | Highest lane wins |
| Float lane out of range in `to<i32>()` | CV4 | Fails |
| Shuffle with run-time indices | SH1 | Compile error |

## C Interop

| Rask | C (x86) | C (ARM) |
|------|---------|---------|
| `f32x4` | `__m128` | `float32x4_t` |
| `f32x8` | `__m256` | none: compile error in an `extern` signature on ARM |
| `f64x2` | `__m128d` | `float64x2_t` |
| `i32x4` | `__m128i` | `int32x4_t` |
| `i32x8` | `__m256i` | none: compile error in an `extern` signature on ARM |

A C function is outside the determinism contract (`determinism/D14`); what it does with the lanes is its own business.

---

## Appendix (non-normative)

### Rationale

**T1 (explicit vectors):** Transparent cost: users know when SIMD happens. Auto-vectorization is unreliable.

**`Lanes`, not `Vec`.** The type was `Vec[T, N]`, which put two different types under one name: `Vec[f32, 8].load(v)` loaded a SIMD register from a `Vec<f32>`. Angle brackets match every other generic in Rask.

**T4 deleted (no `native`).** A native width gives portable *code* and non-portable *results*. Rask promises results, so the program names a width and the compiler makes it run everywhere (T5). WebAssembly's SIMD made the same call with a fixed 128 bits, and is deterministic for it; its later "relaxed SIMD" opt-in, with results that vary by machine, shows what people trade away. If Rask ever adds that, it is a separately named opt-out that sim mode rejects, the way `determinism/D13` treats raw threads.

**What determinism costs.** No fused multiply-add (already given up for scalars by D12): up to about 2x on FMA-bound kernels like matrix multiply. No approximate `rsqrt`. A compare and a select per `min`/`max` on ARM. A canonicalizing select per `bitcast` of floats. Range checks on float-to-int lanes and overflow checks on integer lanes, where the hardware has no flag for them. Reductions cost nothing extra: R3 is the order a hand-written shuffle loop already uses.

**A4 (integer lanes panic on overflow):** `type.overflow/OV4` makes overflow behave the same in every build; a SIMD exception would make the same arithmetic wrap in one spelling and panic in another. Code that wants wrapping (hashes, checksums) says `.wrapping_add`, which is also the fast one.

**A3 (scalar broadcast):** A splat costs about a cycle, within the threshold for implicit small costs (like bounds checks).

**K1 (method-style masking):** `.where(mask, else: b)` reads left to right, matching Rask's expression-oriented style. Avoids a separate `select` function.

### Patterns & Guidance

**Vectorized loop:**

<!-- test: skip -->
```rask
func process(mutate data: Vec<f32>, scale: f32) {
    let main_end = (data.len() / 8) * 8

    for i in (0..main_end).step_by(8) {
        let v = f32x8.load(data[i..])
        (v * scale).store(data[i..])
    }

    for i in main_end..data.len() {     // scalar remainder
        data[i] *= scale
    }
}
```

**Vectorized sum.** The accumulator's width is part of the answer: summing with `f32x8` and summing with `f32x4` add in different orders and can differ in the last bit. Both are the same on every machine.

<!-- test: skip -->
```rask
func sum_array(data: Vec<f32>) -> f32 {
    mut acc: f32x8 = [0.0; 8]
    let main_end = (data.len() / 8) * 8

    for i in (0..main_end).step_by(8) {
        acc = acc + f32x8.load(data[i..])
    }

    mut total = acc.sum()
    for i in main_end..data.len() {
        total += data[i]
    }
    return total
}
```

**Generic width and type:**

<!-- test: skip -->
```rask
func dot_product<T: Numeric, comptime N: usize>(a: Lanes<T, N>, b: Lanes<T, N>) -> T {
    return (a * b).sum()
}
```

**Deferred features:** Letter swizzles (`v.xyzw`), run-time width dispatch, fused multiply-add as an explicit method, platform-specific intrinsics.

### See Also

- `type.primitives`: Scalar numeric types and conversions
- `type.overflow`: Integer overflow and shifts
- `determinism`: D12, the float promise this spec extends
- `type.generics`: Parameterized types
- `struct.c-interop`: C FFI
