<!-- id: mem.value -->
<!-- status: decided -->
<!-- summary: All types are values; builtin values and payload-free enums copy, a struct or data-carrying enum moves unless declared @copies (16 bytes at most), tuples and arrays move, an optional follows its inside -->
<!-- depends: memory/ownership.md -->
<!-- implemented-by: compiler/crates/rask-check/, compiler/crates/rask-interp/ -->

# Value Semantics

All types are values with single ownership. Builtin values copy: numbers, `bool`, `char`, `string`, links. So does an enum that is only a set of names. A struct, or an enum that carries data, moves unless its declaration says `@copies`, and `@copies` is only allowed on a type made of copying parts, within 16 bytes. Tuples and fixed arrays have no declaration, so they move. An optional copies when its inside does.

## Copy vs Move

| Operation | Types that copy | Everything else |
|-----------|-----------------|-----------------|
| Assignment `let y = x` | Copies | Moves (x invalid after) |
| Parameter passing | Copies | Borrows by default, moves with `take` |
| Return | Copies | Moves |

| Rule | Description |
|------|-------------|
| **VS1: What copies** | Four kinds of type copy: the copying builtins (VS2), a payload-free enum (VS5a), a struct or enum declared `@copies` (CP1), and a `T?` whose `T` copies (VS5b). Everything else moves, including every tuple, every fixed array, every `T or E` and every union |
| **VS2: Copying builtins** | Numbers, `bool`, `char`, the unit value, `string`, `bytes`, `Link<T>` and raw pointers always copy. So does a `Lanes<T, N>` of 16 bytes or less (`type.simd/T6`) |
| **VS3: Collections never Copy** | Vec, Rack, Map are never Copy (heap memory, mutable). `string` is not a collection: it's a language primitive with compiler-special refcount semantics. No user-defined type can replicate string's refcounted Copy behavior. This is a deliberate exception, not a pattern |
| **VS3.1: Interface objects never Copy** | `any Interface` is never Copy (owns heap data; copying would create two owners) |
| **VS3.2: Function values never Copy** | A `func(…) -> R` value owns its environment, so it moves and copies by `.clone()` (`mem.closures/CV1`, `CV2`). An optional holding one moves, and a struct holding one can't be `@copies` |
| **VS4: Sync types never Copy** | Shared, Mutex, Atomic are never Copy |
| **VS5: Declared, not derived** | A struct, or an enum with a payload, copies only if its declaration says so. Its size and fields never make it copy on their own |
| **VS5a: A payload-free enum copies** | An enum none of whose variants carries data is a set of named numbers, and copies like one. No annotation |
| **VS5b: An optional follows its inside** | `T?` copies exactly when `T` does, whatever its size: `i32?` and `string?` copy, `Vec<i32>?` and `(i32, i32)?` move. Each `?` adds its tag to the copy |
| **VS5c: Tuples and fixed arrays move** | `(i32, i32)` and `[u8; 4]` move, like a struct with no `@copies`. They have no declaration to say otherwise. A pair or a small array that should copy gets a name: a `@copies` struct holding it |
| **VS5d: Plain data** | A type is plain data if it copies, or is a tuple, fixed array or optional whose parts are plain data, or a `Lanes<T, N>` of any width. It is what a `@copies` type may hold (CP2) and what `[x; n]` may repeat, where a `@copies` type over the size cap also counts (VS11) |

<!-- test: skip -->
```rask
struct Account {
    id: u64
}

let a = Account(id: 7)
let b = a                  // Moves: Account has no @copies
let c = b.clone()          // An independent second value, asked for

@copies
struct Point {
    x: i32
    y: i32
}

let p = Point(x: 1, y: 2)
let q = p                  // Copies. Both usable
```

Reading, passing and comparing a struct never run into this. A parameter borrows by default, and `let pos = entity.pos` is a read-only view of the field, so the original stays where it was. The move shows up when one value is stored in two places, stored and then used again, or stored from something borrowed: `Task(owner: email)` where `email` is a parameter. That is where `@copies` or `.clone()` comes in.

## Copying Types (`@copies`)

| Rule | Description |
|------|-------------|
| **CP1: Opt-in at the declaration** | `@copies` on a struct, or on an enum with payloads, makes its values copy on assignment, on passing and on return |
| **CP2: Every field is plain data** | Each field, and each payload of each variant, must be plain data (VS5d): a type that copies, or a tuple, fixed array or optional of such. A field of an unannotated struct type doesn't qualify, however small it is |
| **CP3: 16 bytes at most** | The type's size is ≤16 bytes (VS6), padding and tags included (`compiler.layout`): a `u8` and an `i64` make 16. `@copies` can't lift the cap: a larger type moves and duplicates by `.clone()` |
| **CP4: Fails at the definition** | A `@copies` type that breaks CP2 or CP3 is an error on the declaration, naming the field and the sizes. Use sites never see it |
| **CP5: Generic types copy where the instantiation qualifies** | A `@copies` generic type copies at an instantiation whose fields are all plain data within 16 bytes, and moves at one that doesn't. No instantiation is an error. A body that copies one is checked per call (`type.generics/G1b`), so an instantiation that moves can still be refused at a call into such a body. CP4 still rejects a declaration that can't qualify at any type argument: a field of a fixed type that moves, or fixed fields that are already over 16 bytes |
| **CP6: Not with `@resource`** | A `@resource` type is never copied (`mem.linear/L1`), so the pair is an error |

<!-- test: parse -->
```rask
@copies
struct Point3D {
    x: f32
    y: f32
    z: f32
}

enum Direction { North, East, South, West }   // payload-free: copies, nothing to write

@copies
enum Shape {
    Circle(f32),
    Rect(f32, f32),
}
```

`Shape` carries data, so it follows the struct rule and would move without the annotation.

The standard library's small value types (`Duration`, `Instant`, `SystemTime`, `StringView`, `BytesView`) are ordinary `@copies` declarations. Nothing about them is special.

A nominal type copies when its underlying type does (`type.aliases/T3`): `type UserId = u64` copies, and the `u64` is on the same line to say why.

A move-only type needs nothing. An ID, a token or a capability that must not be duplicated by accident is a plain struct:

<!-- test: skip -->
```rask
struct SessionToken {
    id: u64
}

let t1 = SessionToken(id: 42)
let t2 = t1                    // Moves, t1 invalid
let t3 = t2.clone()            // OK: explicit clone
```

| Annotate | Leave alone |
|----------|-------------|
| Math and geometry values: points, vectors, colors | IDs, tokens, capabilities |
| A one-field wrapper that should act like what it wraps | Anything that might grow past 16 bytes |
| A two-word value an interpreter passes around everywhere | Types that are only built, passed and read |

**`@copies` on a public type is API.** Adding it breaks no caller. Removing it, or growing the type past the cap, breaks every caller that relied on the copy, and CP4 makes the author meet that error first, on the declaration. For a generic `@copies` type, a public body (or method, `type.generics/G6a`) that copies a value of it serves only the instantiations that copy. Callers at one that moves meet the error first, so test the body at one that moves.

## The 16-Byte Cap

| Rule | Description |
|------|-------------|
| **VS6: Fixed cap** | 16 bytes. Not configurable. No struct or enum over it copies. The one copy that goes over is an optional of a 16-byte type, which adds a tag per `?` (VS5b): 24 bytes for `Point?` |
| **VS7: Semantic boundary** | Determines what may copy. Platform ABI differences are hidden |
| **VS7a: Same on every target** | The size is measured with 64-bit pointers on every target, so a type copies everywhere or nowhere. Its real layout still follows the target |

| Value | What happens | Cost |
|-------|-------------|------|
| Copying type | Implicit copy | Negligible (no allocation) |
| Anything else | Move (ownership transfer) | Zero |
| `.clone()` | Deep duplicate | Explicit, visible |

**What fits:** `Point3D{x, y, z: f32}`, `RGBA{r, g, b, a: u8}`, `Uuid{bytes: [u8; 16]}`, a one-field wrapper of a `string`, an enum with small payloads.

## Copy Interface and Generics

| Rule | Description |
|------|-------------|
| **VS8: Copy is never implemented** | There is no `extend Copy`. A user type gets it from `@copies` and nowhere else |
| **VS9: Copy is special** | Compiler-known interface that affects codegen and assignment semantics |
| **VS11: Array repeat copies** | `[x; n]` puts a copy of `x` in every slot, so `x`'s type must be plain data (VS5d): `[0u8; 64]`, and `[[0i64; 8]; 8]` for a grid. Here a `@copies` type counts as plain data at any size when its fields are plain data: the 16-byte cap (CP3) keeps a hidden copy cheap, and a repeat writes its n copies out, so `[Pair<i128>(a: x, b: x); 4]` repeats as `[(x, x); 4]` does. A value that owns something would have n owners; build such elements one at a time (a loop pushing into a `Vec`). The length is part of the array's type, so `n` is a literal or a module `const` (E0984) |
| **VS12: A value is at most 64 KiB** | Any value can sit in a stack frame, and a task's stack is 1 MiB. A type over 64 KiB is a compile error (E0980): an array, or a struct, tuple or enum whose parts add up past it. Large parts belong on the heap, in a `Vec` or a `Heap`. Every target and backend has the same limit |

<!-- test: skip -->
```rask
func duplicate<T: Copy>(value: T) -> (T, T) {
    (value, value)  // OK: T is Copy, so value can be copied
}

func try_duplicate<T>(value: T) -> (T, T) {
    (value, value)  // ERROR: cannot use value twice (moved)
}
```

| Type | Satisfies `T: Copy`? | Reason |
|------|----------------------|--------|
| `i32` | Yes | Builtin |
| `string` | Yes | Builtin: immutable, refcounted (see `std.strings/S1`) |
| `i32?` | Yes | Optional of a type that copies |
| `string?` | Yes | Optional of a type that copies |
| `(i32, i32)` | No | A tuple always moves |
| `[u8; 4]` | No | A fixed array always moves |
| `@copies struct Point{x: i32, y: i32}` | Yes | Declared `@copies` |
| `struct UserId{id: u64}` | No | Not declared `@copies` |
| `enum Direction { North, South }` | Yes | Payload-free enum |
| `enum Shape { Circle(f32), Rect(f32, f32) }` | No | Carries data, not declared `@copies` |
| `i32 or ParseError` | No | A `T or E` always moves |
| `StringView` | Yes | The standard library declares it `@copies` (see `std.strings/V1`) |
| `Vec<i32>` | No | Collection type, never Copy |
| `any Widget` | No | Interface object, owns heap data |

**Copy vs Clone:**

| Interface | Operation | When available | Cost |
|-------|-----------|----------------|------|
| `Copy` | Implicit copy on assign/pass | A copying builtin, a payload-free enum, a `@copies` type, or an optional of one | Bitwise copy (cheap) |
| `Cloneable` | Explicit `.clone()` call | If all fields are Cloneable | May allocate (visible cost) |

All Copy types are also Cloneable. Not all Cloneable types are Copy.

**Generic types:**

<!-- test: skip -->
```rask
@copies
struct Pair<T> {
    first: T
    second: T
}

let p1 = Pair(first: 1, second: 2)        // Pair<i32>: 8 bytes, copies
let p2 = p1                                // Implicit copy

let p3 = Pair(first: 1i64, second: 2i64)  // Pair<i64>: 16 bytes, copies

let p5 = Pair(first: "a", second: "b")    // Pair<string>: 32 bytes
let p6 = p5                                // Moves: over the cap
```

A `Pair<T>` without `@copies` always moves, whatever `T` is.

## Error Messages

A move error says why the type moves: no `@copies` on its declaration, owns heap memory, `@resource`. For a struct or enum that would qualify, the help names both ways out, the annotation first. A `.clone()` at every use of an 8-byte struct would make cheap copies look like the expensive ones.

```
ERROR [E0800]: use of moved value: `p`
   |
 9 |     let q = p
   |     ----------- value moved here
10 |     println("{p.x}")
   |               ^ value used here after move

NOTE: `Point` moves: its declaration has no `@copies`
HELP: declare `Point` as `@copies` (8 bytes, every field copies), or add `p.clone()` here
```

When the type can't be `@copies`, the note says what stops it and the help offers `.clone()` alone:

```
NOTE: `Big` moves: it is 24 bytes, and only a type of 16 bytes or less can be `@copies`
HELP: add `x.clone()` if you need an independent copy
```

For a tuple or an array of plain data that would fit, the help offers the named type:

```
NOTE: `(i32, i32)` moves: a tuple always does
HELP: add `pos.clone()` here, or give the pair a name: a `@copies` struct with two `i32` fields
```

**Too big to copy [CP3]:**
```
ERROR [mem.value/CP3]: `@copies` type `Point` is over the 16-byte cap
   |
1  |  @copies
   |  ------- declared to copy here
2  |  struct Point {
   |
5  |      id: u64
   |      ^^^^^^^ with this field Point is 20 bytes (limit is 16)

WHY: a copy is hidden work, so only a type of 16 bytes or less may copy.
     The cap is fixed (VS6). `@copies` can't raise it.

FIX: shrink the type (id: u32 fits in 16), or remove @copies and let Point
     move. Call sites that relied on copying will then ask for `.clone()`.
```

**A field that moves [CP2]:**
```
ERROR [mem.value/CP2]: `@copies` type `Tagged` has a field that moves
   |
1  |  @copies
   |  ------- declared to copy here
2  |  struct Tagged {
3  |      names: Vec<string>
   |      ^^^^^^^^^^^^^^^^^^ `Vec<string>` owns heap memory

FIX: remove @copies, or take the field out.
```

## Edge Cases

| Case | Rule | Handling |
|------|------|----------|
| Struct of two `i32` fields, no annotation | VS5 | Moves |
| `@copies` struct with all copying fields but >16 bytes | CP3 | Error at the declaration |
| `@copies` struct with a field of an unannotated struct type | CP2 | Error at the declaration, naming the field's type |
| `@copies` on a generic type, one instantiation over 16 bytes | CP5 | That instantiation moves. The move error names its size |
| `Pair<T>` (`@copies`) used twice in a body generic over `T` | CP5, `type.generics/G1b` | The body copies it. A call at `T = i128` makes it 32 bytes, so it moves there: the error is at that call, names `Pair<i128>`, and points at the second use in the body |
| Method of a `@copies` generic type copies `self`, called on `Vec3<f64>` | `type.generics/G1b`, G6a | E1014 at the method call |
| `@copies @resource` | CP6 | Error |
| Payload-free enum, no annotation | VS5a | Copies |
| Payload-free enum gains its first payload | VS5 | It now moves. Uses that stored a second copy get a move error whose note says the enum carries data and has no `@copies` |
| `(Point, Point)` where `Point` is `@copies` | VS5c | Moves: a tuple always does |
| `Point?` where `Point` is `@copies` and 16 bytes | VS5b | Copies, at 24 bytes with its tag |
| `Point?` where `Point` is unannotated | VS5b | Moves |
| `@copies struct Rgba { c: [u8; 4] }` | CP2 | OK: the array is plain data. `rgba.c` on its own still moves |
| `@copies struct Line { a: (i32, i32), b: (i32, i32) }` | CP2, CP3 | OK: plain data, 16 bytes |
| `[[0i64; 8]; 8]` | VS11 | OK: the row is plain data |
| `[none; 64]` as a `[(i32, i32)?; 64]` | VS5d, VS11 | OK: an optional of plain data is plain data, though it moves |
| Adding `@copies` to a type | CP1 | Non-breaking |
| Removing `@copies` from a type | CP1 | Breaking: every use that relied on the copy now moves |
| Copy type in `take` parameter | — | Value is copied in; `take` is semantically redundant but allowed |
| `[row; 3]` where `Row` holds a `Vec` | VS11 | Error: the three slots would share one buffer |
| `[t; n]` with an unbounded type parameter `T` | VS11 | Error in the generic body; `T: Copy` makes it legal |
| `[0i64; 8193]` | VS12 | Error: 65,544 bytes is over the 64 KiB a value can take |
| `[0i64; 8192]` | VS12 | OK: exactly 64 KiB |
| A struct of two `[u8; 40000]` fields | VS12 | Error: each fits, the struct doesn't |
| `Vec<u8>` holding 10 MB | VS12 | OK: the elements live on the heap; the value is the `Vec`'s three words |

---

## Appendix (non-normative)

### Rationale

**VS1–VS5 (who copies):** Without implicit copy, even `let y = x` for integers would invalidate `x`, so the builtins copy. For a type you declare, the declaration is the only place that can say whether a second copy is harmless. A `Point` is just numbers. A `SessionToken` is also just a number, and copying it by accident is a bug. The compiler can't tell them apart from the fields, so it doesn't guess: a struct moves until its author says it copies.

**Why the annotation and not the size (the rule this replaced).** Until this change a struct or enum copied automatically when all its fields did and it was 16 bytes or less, with `@unique` to opt out and `@small` to pin the size. Three things were wrong with it.

1. Adding a field changed the meaning of code elsewhere. A struct that grew from 16 to 24 bytes went from copying to moving, and the errors landed in whatever files used it. `@small` existed to move that error back to the declaration, but only for authors who had thought to write it.
2. The safe behaviour was the opt-in. An 8-byte capability token copied freely unless its author knew to write `@unique`. Forgetting an annotation should cost a compile error, not a duplicated token.
3. It was three concepts (the automatic rule, `@unique`, `@small`) for a job one annotation does.

I had rejected this design once. The argument was that Go copies structs at any size, so asking for an annotation on every `Point` and `Vec3` would make Rask noisier than Go on the most basic code in the language. That argument was a prediction, so I measured it. I switched the compiler to move every struct and data-carrying enum and ran it over the examples, the projects, the benchmarks and the test suite.

- Four of the five validation programs compiled unchanged: the grep clone, the text editor, the game loop and the sensor processor.
- The HTTP API server needed one annotation, on `EmailAddress { raw: string }`, which is built into a `User` from a borrowed parameter.
- The scripting VM needed one, on its 16-byte `Value`, which is stored and reused everywhere.
- Every other example and project compiled unchanged. A couple of benchmark solutions needed a `.clone()` or an annotation.
- The standard library needed fixing in about a dozen places those programs reach, mostly builder methods on small value types.
- The tests that broke were mostly the ones written to test copying.

So the cost is real and small: Go needs no line where Rask now needs one, on a type or two per program. The prediction overshot because it counted declarations and the cost is paid at uses. Parameters borrow and a field read is a view, so most code that handles a small struct never asks whether it copies. What does ask is storing: `e.prev = e.pos`, `Entity(pos: at, prev: at)`, `return v[0]`, a swap. A type used that way is one its author would call a plain value, and it gets one line.

**Payload-free enums copy (VS5a).** My first draft made every enum move, on the grounds that one rule with no exception is easier to hold, and that an automatic copy would turn into a move the day a variant gained a payload. The HTTP server is the counterexample. With plain enums moving it needed four annotations instead of one, and three of them were `Priority`, `Status` and `AuthError`: tags that get stored from a borrowed request into a record (`h.status = s`). `[Cell.Empty; 64]` stopped compiling too. The cost landed on every tag enum in every program, to guard against a rare edit that already breaks every place that builds or matches the changed variant. A set of names is a number, and numbers copy.

**`min`, `max` and `clamp` take their arguments (`std.math/G1`).** They used to borrow two values and return one of them, which only works for a type that copies. Under this rule that would have failed for every struct without `@copies`, with the error inside the standard library. Taking the arguments is what "give me the larger of these" means for a value that moves.

**CP5 (generic types copy where they qualify).** I first wrote `@copies` on a generic type as a promise about every instantiation, with an error for one that didn't fit. That put an error about a library's annotation in the code of whoever wrote `Vec2<i128>`, and it meant a generic math type could never be `@copies` at all, since no bound says "fits in 16 bytes". An instantiation that moves is the smaller cost, and its type arguments are written at the use. The same goes for a generic body that uses one twice: the body is checked per call (`type.generics/G1b`), so `dup(Pair<i32>)` compiles and `dup(Pair<i128>)` is an error at that call. Treating `Pair<T>` as moving in every generic body would have made the small case pay: a `Pair<T>` couldn't meet a `Copy` bound or be read twice in any generic body. The price is that `Vec3<f64>` is refused at calls into bodies that reuse one.

**Nominal types follow what they wrap.** `type UserId = u64` copies and `struct UserId { id: u64 }` moves. The two spellings now differ on purpose. A nominal type says "a `u64` under another name", with the `u64` on the same line. A struct is a new thing, and new things move. A token that must not be duplicated is a struct.

**Tuples and arrays move, an optional follows its inside (VS5b, VS5c).** The first draft kept the old size test for the three types that have no declaration. That left the question the annotation was meant to end. `(f64, f64)` copied and `(f64, f64, f64)` moved. `[u8; 16]` copied and `[u8; 17]` moved. `string` copied and `string?` moved, and so did the optional of any 16-byte `@copies` type, because the tag pushed it over. So the size test is gone from all three.

An optional is its inside or nothing, so it copies when its inside does. A 16-byte value and its tag make 24 bytes, the one copy over the cap (VS6). `Point??` adds a second tag; the `?`s are in the type for anyone to count, and I'd rather that than a rule with a depth limit.

A tuple is a struct without a name. It gets the struct's default and not the struct's way out, since an annotation on a use would make `@copies (i32, i32)` and `(i32, i32)` two types that look the same. I think that's right. Tuples earn their place where they are taken apart on the spot, `let (q, r) = divmod(a, b)` and `for (key, value) in map`, and there copying never comes up. A pair that is stored and reused is a struct missing its name. The cost is grid code: Go reuses a `[2]int` coordinate freely, and Rask asks for a `.clone()` or a `@copies struct Pos`. I measured it the same way as the struct rule. It added no error to any example, project or benchmark solution, but those hardly use tuples as values, so that mostly says the code already names its pairs. What broke was tests that pass tuples and arrays around, and one compiler bug it uncovered (rask-lang/rask#2205). A grid search written for the purpose, with `(i32, i32)` positions in a queue and a map, needed three `.clone()` calls. With a `@copies struct Pos` it needed none.

**Plain data (VS5d).** Moving on its own and being allowed inside a `@copies` type are different questions. `Rgba { c: [u8; 4] }` and `Uuid { bytes: [u8; 16] }` are plain values, and their author says so on the struct. The same notion fixes array repeat: under the size test `[[0u8; 4]; 4]` compiled and `[[0i64; 8]; 8]` didn't, because the 64-byte row wasn't Copy.

**VS6 (fixed cap):** The cap is a design judgment, not a hardware law. Below 16 bytes a copy is cheap enough to hide when the author has said the type is a plain value. Above it, copies involve real memory traffic, so you write `.clone()`. A configurable cap would give the same source different meanings per build.

**Naming.** `@copies` reads as a sentence about the type: `Point` copies. An earlier round rejected `@copy` for naming a compiler concept and chose `@small`, which named the size. That was right while copying was automatic and the annotation only pinned the size. Now the annotation is what grants the copy, and naming it after the size would hide what it does. `@clones` would be wrong: every type with cloneable fields already clones.

**Why 16 bytes:**

| Criterion | Justification |
|-----------|---------------|
| ABI boundary | Most ABIs pass ≤16 bytes in registers (x86-64 SysV, ARM AAPCS, RISC-V) |
| Common type coverage | Covers `Point3D{x, y, z: f32}`, `RGBA`, a pair of `i64`, a wrapped `string` |
| Cache line fraction | 16 bytes = 1/4 cache line; small enough to not pollute cache |

**Compared with other languages.** Rust has the same shape: `#[derive(Clone, Copy)]`, with no size cap. Hylo asks for an explicit `.copy()` even on a `Point2D`. Swift and Go copy any struct at any size without a word. Rask sits with Rust on who decides (the type's author) and keeps its own cap on how big a hidden copy may be.

**Platform ABI considerations:** The 16-byte cap is a *semantic* boundary, not an ABI boundary. On Windows x64 (8-byte register limit), 9-16 byte types still copy but are passed by hidden reference. The ABI detail is invisible to the programmer.

**A value fits on the stack (VS12):** A local, a temporary, an argument and the copy you get reading a `Vec` element all live in a stack frame natively, and a task runs on a 1 MiB stack. So `let z = [0i64; 10000000]` compiled, ran on the interpreter (which has no stack limit) and overflowed natively (#2066). Moving big values to the heap behind the program's back would make the backends agree, at the cost of a hidden allocation, which is exactly what Rask avoids elsewhere. So the limit is part of the type instead: a value is at most 64 KiB, a sixteenth of a task's stack, and anything bigger is a `Vec` or a `Heap` you can see. This catches a single value that can't fit. It can't catch a frame with a dozen large locals, or recursion too deep for the stack; those stop with the stack overflow panic described in [mem.stack](stack.md).

**Pointer width (VS7a):** A struct of three pointers is 24 bytes on a 64-bit target and 12 on a 32-bit one. If the cap measured the real layout, a `@copies` struct of them would compile on only one. So the cap measures every type as if pointers were 8 bytes, whatever the target, and the layout in memory uses the real width. On a 32-bit target some small types therefore can't copy when copying would be cheap. I'd rather pay that than have a program's meaning depend on where it's built.

**What about performance-critical code?** Projects that need to audit every copy can enable `@warn(implicit_copy)`, an opt-in warning that flags all implicit copies without changing semantics. See `tool.warnings`.

### Patterns & Guidance

**Move-only vs resource types:**

| Aspect | Plain struct (no `@copies`) | Resource (`@resource`) |
|--------|-----------------------------|--------------------|
| Implicit copy | No | No |
| Can drop | Yes | No (must consume) |
| Explicit clone | Allowed | Not allowed |
| Use case | IDs, tokens, most data | Resource safety |
| Example | `struct UserId` | `@resource struct File` |

### See Also

- [Ownership Rules](ownership.md) — Single-owner model and move semantics (`mem.ownership`)
- [Borrowing](borrowing.md) — Scoped borrowing rules (`mem.borrowing`)
- [Linearity](linear.md) — How `@resource` and `Heap<T>` extend the value model with must-consume rules (`mem.linear`)
- [Resource Types](resource-types.md) — `@resource` annotation (`mem.resources`)
- [Warnings](../tooling/warnings.md) — `@warn(implicit_copy)` (`tool.warnings`)
