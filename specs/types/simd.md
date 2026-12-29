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
| **T2: Element types** | `i8`, `i16`, `i32`, `i64`, `u8`, `u16`, `u32`, `u64`, `f32`, `f64`, and `bool` for masks. A generic lane type is checked where a call fills it in, like a `comptime N` count: `Numeric` admits `i128` and a program's own types, and `splat<i128, 4>` is refused there |
| **T3: Lane count** | A power of two, known at compile time. Anything else is a compile error. A `comptime N` count is checked where a call fills it in: `splat<f32, 3>` is refused there. A generic lane type needs a number bound (`T: Numeric`), so the body can do arithmetic on lanes; T2 still decides which numbers |
| **T4** | Deleted. It was `native`, a lane count the compiler picked per target (4 `f32` lanes on SSE and NEON, 8 on AVX2, 16 on AVX-512). A loop that steps by the native width adds its floats in a different order on each machine, so the same program summed the same data to different bits. See DT2 |
| **T5: Any width runs everywhere** | A lane count wider than the hardware's registers is legal on every target. The compiler splits it into register-sized pieces (an `f32x16` is four `f32x4`s on NEON) and joins them back in lane order. Only speed differs |
| **T6: Copy follows size** | A `Lanes<T, N>` is Copy when it is 16 bytes or smaller (`f32x4`, `i64x2`) and moves otherwise (`f32x8`): the 16-byte cap of `mem.value/VS6`, applied to a builtin whose width is in its name. Reusing a wider one after a use needs `.clone()`. Inside a generic body whose lane type or count is a parameter (`Lanes<T, 4>`, `Lanes<f32, N>`), the vector copies as written and each call is checked at its own size (`type.generics/G1b`): a `func twice<comptime N: usize>()` that uses its `Lanes<f32, N>` twice compiles at `N = 2` and is an error at the `N = 8` call |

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
| **A3: Scalar broadcast** | A scalar operand is broadcast to every lane. So is a scalar passed as `.where()`'s `else:` (K1): `v.where(mask, else: 0)`. Other methods taking a vector take only a vector |
| **A4: Integer lanes check like scalars** | `+`, `-`, `*` and unary `-` on integer lanes panic if any lane overflows (`type.overflow/OV1`); `/` and `%` panic if any divisor lane is zero, or on `MIN / -1` (OV2, OV3). `.wrapping_add(b)`, `.wrapping_sub(b)`, `.wrapping_mul(b)`, `.saturating_add(b)`, `.saturating_sub(b)` and `.saturating_mul(b)` are the opt-outs, lane by lane. Every lane is computed, selected or not, so a division guarded by `.where()` guards the divisor, not the quotient: `(a / b.where(b != 0, else: 1)).where(b != 0, else: 0)` |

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
| **K1: Conditional select** | `a.where(mask, else: b)` picks lane by lane. `b` is a vector of `a`'s type, or a scalar that fills every lane (A3) |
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
| **MM1: Lane-wise min and max** | The prelude `min(a, b)` and `max(a, b)` (`std.math/G1`, G2) take two `Lanes<T, N>` and work lane by lane. Float lanes order by `compare()`, the total order (`type.generics/CO4`, `type.operators/ORD3`), not by `<`: `-0.0` is below `0.0`, and NaN is above everything, so `min` keeps the number and `max` keeps the NaN. Neither x86's `minps` nor ARM's `fmin` does this; both get it from an integer compare on the order key, a few instructions per op |

## Reductions

| Rule | Description |
|------|-------------|
| **R1: Collapse to scalar** | `.sum()`, `.product()`, `.min()`, `.max()`, `.reduce(op)` |
| **R2** | Deleted. It let float reductions reorder and offered `.reduce_ordered()` for left to right. Reordering a float sum changes its bits, so "may reorder" meant a different answer per machine. R3 fixes one order for every reduction |
| **R3: One tree, every target** | A reduction over N lanes combines the low half with the high half, lane by lane, then repeats on the result until one lane is left: `reduce(v) = v[0]` when N is 1, else `reduce(op(v[0..N/2], v[N/2..N]))`, with the low half as the left operand. For `[a, b, c, d]` that's `(a + c) + (b + d)`. It is the order a shuffle-and-add loop produces on any hardware, so it costs nothing |
| **R4: Integer reductions check the result** | An integer `.sum()` or `.product()` panics if the exact result doesn't fit `T`, and only then: `[i32.MAX, -1, 1, 0].sum()` is `i32.MAX`, though `MAX + 1` would overflow along the way. The compiler accumulates wide enough to know. The answer doesn't depend on the order, so integer reductions don't need R3 |
| **R5: Min and max are order-free** | `.min()` and `.max()` reduce by MM1's total order, which gives one answer in any order: `[1.0, 2.0, NaN, 3.0].min()` is `1.0`, as it is for the same values in a `Vec`. R3 matters only for float `.sum()`, `.product()` and `.reduce(op)` |

<!-- test: skip -->
```rask
let v: f32x8 = [1, 2, 3, 4, 5, 6, 7, 8]
v.sum()      // ((1+5) + (3+7)) + ((2+6) + (4+8)) = 36.0
v.min()      // 1.0
v.reduce(|a, b| { return a + b })  // 36.0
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
| **MEM1: Load/store** | `.load(v)` and `.store(v)` on a `Vec<T>` or slice, bounds-checked. The compiler emits an aligned load where it can prove the alignment |
| **MEM2** | Deleted. It was `.load_aligned()` / `.store_aligned()`, which required `N * sizeof(T)` alignment. Whether a slice is aligned depends on where the allocator put the buffer, so the same program on the same input would panic on one machine and not another (`determinism/D11`). On current hardware an unaligned load of aligned data costs the same as an aligned one |
| **MEM3: Masked load/store** | `.load_masked(v, mask, default:)` / `.store_masked(v, mask)`. Lanes outside the mask are neither read nor written, so they are not bounds-checked |
| **MEM4: Gather/scatter** | `data.gather(indices)` / `data.scatter(indices, values)`, every index bounds-checked. Non-contiguous, roughly 10–20x slower than a load |
| **MEM5: Scatter indices are distinct** | A scatter whose indices repeat panics, naming the index. Letting one lane's write silently replace another's loses a value; a program that means to combine colliding writes does it before the scatter, as `Wide`'s `scatter_with` makes it say (`conc.data-parallel/P8`) |

## Type Conversions

| Rule | Description |
|------|-------------|
| **CV1: Widen** | `.widen_low()` / `.widen_high()`: to a larger type, half the lanes |
| **CV2** | Deleted. It was `.narrow_saturate()` / `.narrow_truncate()`, which duplicated CV4: `v.clamp<i16>()` and `v.wrap<i16>()` on an `i32x8` give an `i16x8`. Packing two of those into one register is the compiler's business |
| **CV3: Bitcast** | `.bitcast<U>()` reinterprets the bits; total size must match. A float lane holding NaN reads as the canonical NaN, `0x7fc00000` for `f32` and `0x7ff8000000000000` for `f64`, the same bits `to_bits` gives (`std.bits`). x86 and ARM leave different payloads in a NaN, and this is the one place a program could see them |
| **CV4: Numeric** | The scalar conversions (`type.primitives`: `to`, `round`, `floor`, `ceil`, `wrap`, `clamp`) apply lane by lane, under the same name and type argument: `v.floor<i32>()` on an `f32x8` gives an `i32x8`. One that can fail fails if any lane fails, with the lowest failing lane's error. Nothing converts by the hardware's rule, so an out-of-range lane is an error on every target, not `0x80000000` on x86 and a saturated value on ARM |

## Determinism

The rules above already pin each operation. This section says what holds for them together, and what the compiler must not do.

| Rule | Description |
|------|-------------|
| **DT1: A lane is a scalar** | Every lane-wise operation gives, in each lane, the bits the scalar operation gives on those operands: correctly rounded IEEE arithmetic and `sqrt`, round to nearest, subnormals kept, no fused multiply-add (`determinism/D12`). No approximate reciprocal or reciprocal square root is ever emitted for `/` or `sqrt` |
| **DT2: Same bits on every target** | For the same inputs, every operation in this spec gives the same bits on every target and both backends, with one exception: which NaN comes out. x86 makes `0.0 / 0.0` negative and ARM positive, and payloads differ too. Everywhere a program can tell NaNs apart treats every NaN as the canonical one: `bitcast` (CV3), `to_bits` (`std.bits`) and `compare()` (`type.operators/ORD3`, so MM1 and R5) |
| **DT3: The optimizer keeps the order** | The compiler may vectorize, split (T5) or schedule as it likes, but may not reassociate float operations, contract `a * b + c`, or replace a reduction's tree with another. A scalar loop the compiler auto-vectorizes is held to the same rule: its float results are the scalar loop's |

`tests/float_gate.sh` holds the implementation to DT2 on x86-64 and aarch64 once SIMD values run on a backend.

## Edge Cases

| Case | Rule | Behavior |
|------|------|----------|
| Lane count mismatch in operation | A2 | Compile error |
| Element type mismatch | A2 | Compile error |
| Lane count not a power of two, or above 64 | T3 | Compile error |
| Lane type outside T2, a generic call's included (`splat<i128, 4>`) | T2 | Compile error |
| `native` as a lane count | T4 | Compile error: there is no per-target width |
| `f32x16` on a four-lane target | T5 | Runs as four `f32x4`s, same bits |
| Integer lane overflow | A4 | Panic |
| Shift amount at or past the bit width | BW2 | Panic |
| NaN in `min`/`max` | MM1 | `min` keeps the number, `max` the NaN |
| `min(-0.0, 0.0)` | MM1 | `-0.0` |
| Integer `.sum()` whose exact total fits | R4 | No panic, whatever overflowed along the way |
| Out-of-bounds index (compile time) | LA1 | Compile error |
| Out-of-bounds index (run time) | LA1 | Panic |
| Scatter with a repeated index | MEM5 | Panic |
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

**What determinism costs.** No fused multiply-add (already given up for scalars by D12): up to about 2x on FMA-bound kernels like matrix multiply. No approximate `rsqrt`. A total-order compare per `min`/`max`. A canonicalizing select per `bitcast` of floats. Range checks on float-to-int lanes and overflow checks on integer lanes, where the hardware has no flag for them. Float reductions cost nothing extra: R3 is the order a hand-written shuffle loop already uses. A conflict check per scatter.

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
