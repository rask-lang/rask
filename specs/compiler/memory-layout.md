<!-- id: compiler.layout -->
<!-- status: decided -->
<!-- summary: ABI-level memory layout for enums, closures, interface objects -->
<!-- depends: types/enums.md, types/interfaces.md, memory/closures.md, memory/value-semantics.md -->

# Memory Layout

Precise memory layout for enums, closures, interface objects, and other compound types. Defines field ordering, alignment, padding, and size calculations for compiler codegen.

## Alignment and Padding Rules

| Rule | Description |
|------|-------------|
| **L1: Natural alignment** | Type aligned to its largest field's alignment. Primitives top out at 16; `@align(N)` raises a struct, or a field of a `@layout(C)` one, to N, up to 2^29 (see [Over-alignment](#over-alignment)) |
| **L2: Padding inserted** | Fields padded to maintain alignment of next field |
| **L3: Struct tail padding** | Structs padded to multiple of their alignment |
| **L4: Default reordering** | Default `@layout(Rask)`: compiler reorders fields for minimal padding (largest-alignment-first). `@layout(C)`: source order preserved |

## Over-alignment

`malloc` and a Cranelift frame both promise 16 bytes and no more, so a type aligned past 16 (an `@align(64)` cache line) needs help in both places.

| Rule | Description |
|------|-------------|
| **OA1: Heap** | Any block that holds the value comes from `rask_alloc_aligned(size, align)`, which is `posix_memalign` under the default allocator. Growth is allocate, copy, free, since there's no aligned `realloc`. The block goes back through the ordinary free |
| **OA2: Containers carry it** | A container's element description is (owned offsets, count, alignment), handed over at construction like the size. A container derived from another (clone, chunks, skip, a map's keys) copies it |
| **OA3: Frame slots** | A local past 16 gets a slot `align` bytes larger, and lives at the first aligned address in it. Every access goes through that address |
| **OA4: Headers move** | A closure environment and an interface box keep a header just before the data. When the data is aligned past 8, the header slides up the block so the data lands aligned, and the free has to find the block's start again. A closure keeps that distance in the top half of its flags word. A box doesn't keep it at all: the release recomputes it from the alignment in the vtable. Neither grows for a value that isn't over-aligned |
| **OA5: Ceiling** | 2^29, LLVM's limit, so any backend can take a layout this one accepts. Nothing below it needs less: the heap takes any power of two, and a frame slot's spare bytes never exceed the value's size, which is a multiple of N |

## Primitive Sizes and Alignment

| Type | Size (bytes) | Alignment (bytes) |
|------|--------------|-------------------|
| `bool` | 1 | 1 |
| `i8`, `u8` | 1 | 1 |
| `i16`, `u16` | 2 | 2 |
| `i32`, `u32`, `f32` | 4 | 4 |
| `i64`, `u64`, `f64` | 8 | 8 |
| `isize`, `usize` | 8 | 8 (64-bit target) |
| `*T` (pointer) | 8 | 8 |
| `Link<T>` | 8 | 8 (the node's address) |

## Structs

Default layout (`@layout(Rask)`): compiler reorders fields for minimal padding. `@layout(C)`: source order preserved for FFI compatibility.

```rask
struct Example {
    a: u8,      // source order: first
    b: u32,     // source order: second
    c: u16,     // source order: third
}
// Source layout (if @layout(C)): 10 bytes + 6 padding = 16 bytes
// Optimized layout (default):   b at 0, c at 4, a at 6 = 8 bytes (0 padding)
```

| Rule | Description |
|------|-------------|
| **S1: Default reorder** | Default `@layout(Rask)`: fields sorted by alignment (largest first) to minimize padding |
| **S2: C layout** | `@layout(C)`: fields in source order, no reordering (required for FFI) |
| **S3: Offset calculation** | `offset[i] = align_up(offset[i-1] + size[i-1], align[i])` |
| **S4: Total size** | `size = align_up(offset[last] + size[last], struct_align)` |

## Enums

Enums use tagged union layout: discriminant + union of variant payloads.

### Simple Enums (No Payloads)

```rask
enum Color { Red, Green, Blue }
```

Layout:
- Size: 1 byte (discriminant only)
- Discriminant: `u8` with values 0, 1, 2

### Enums with Payloads

```rask
// `T or E` is a builtin sum; layout matches a two-variant enum
T or E {
    T,      // variant 0 (success value, bare)
    E,      // variant 1 (error value, bare)
}
```

Layout structure:
```
[discriminant: u8 or u16][padding][payload union]
```

| Rule | Description |
|------|-------------|
| **E1: Discriminant first** | Tag stored as first field |
| **E2: Discriminant size** | `u8` (≤256 variants), `u16` (≤65536 variants) |
| **E3: Union layout** | All variant payloads stored in same memory location |
| **E4: Union size** | Size = max(size of all variants) |
| **E5: Enum alignment** | Alignment = max(discriminant_align, max variant alignment) |
| **E6: Padding after tag** | Discriminant padded to alignment of largest variant |

Example: `i32 or string`

```
i32 or string:
  discriminant: u8 at offset 0
  padding: 7 bytes (to align to 8-byte string)
  payload union at offset 8:
    - ok variant: i32 (4 bytes)
    - err variant: string (16 bytes: tagged union, see String section)

Total size: 8 (discriminant+padding) + 16 (union) = 24 bytes
Alignment: 8 bytes (string's alignment)
```

### Discriminant Values

Variants numbered sequentially from 0 in source order:

```rask
enum Token {
    Plus,     // discriminant = 0
    Minus,    // discriminant = 1
    Star,     // discriminant = 2
}
```

### Niche Optimization

Certain types have unused bit patterns that can encode enum discriminants without extra storage.

| Rule | Description |
|------|-------------|
| **N1: Link niche** | `Link<T>?` uses the null address for `none` (8 bytes, not 16) |
| **N2: Reference niche** | `(&T)?` uses null pointer for `none` (8 bytes, not 16) |
| **N3: NonZero types** | Future: `NonZeroU32?` etc. use zero as `none` |

**Link<T>? Layout:**
```
// Without niche (naive):       16 bytes = [tag: u8][pad: 7][Link: 8]
// With niche (optimized):        8 bytes = [addr: u64]
//   where 0 means `none`, anything else is the node's address
```

Null is the right sentinel here rather than a chosen-by-hand one: a niche picks a value its own domain can't produce, and for an address that is null. It also means a freshly zeroed rack chunk arrives with every edge already reading as `none`.

**Priority:** the link niche MUST be implemented before ABI stabilization. Graph code is full of `Link<T>?` fields and doubling each one is not acceptable.

## Closures

Closures are structs containing captured values plus a function pointer.

### Storable Closures

```rask
let x = 42
let y = 3.14
let f = |a: i32| -> i32 { a + x }
```

Generated struct:
```rask
struct Closure_f {
    x: i32,              // captured value
    fn_ptr: *u8,         // pointer to generated function
}
```

| Rule | Description |
|------|-------------|
| **CL1: Struct layout** | Closure = struct of captured values + function pointer |
| **CL2: Capture order** | Captures ordered by first use in closure body (declaration order) |
| **CL3: Function pointer last** | Function pointer stored as final field |
| **CL4: Zero-size if no captures** | Pure closures (no captures) = single function pointer |

Layout example:
```rask
let name = "Alice"
let age = 30
let greet = |msg: string| print("{msg}, {name}, age {age}")
```

Generated:
```rask
struct Closure_greet {
    name: string,        // offset 0, size 16 (first use in body)
    age: i32,            // offset 16, size 4 (second use in body)
    fn_ptr: *u8,         // offset 24, size 8
}
// Total: 32 bytes
```

Function signature: `fn(Closure_greet*, string) -> void`

### Immediate Closures

No memory allocation. Closure accesses stack frame directly. Codegen inlines the closure body at call site when possible.

### Local-Only Closures

Same as storable closures, but type system prevents escape. Memory layout identical.

## Interface Objects (`any Interface`)

Interface objects are fat pointers: data pointer + vtable pointer.

```rask
let w: any Widget = button
```

Layout:
```
struct InterfaceObject {
    data: *u8,       // pointer to actual object
    vtable: *VTable, // pointer to vtable
}
// Total: 16 bytes (two pointers)
```

| Rule | Description |
|------|-------------|
| **TR1: Fat pointer** | Two-word value: data pointer + vtable pointer |
| **TR2: Data pointer first** | `*T` at offset 0 |
| **TR3: Vtable pointer second** | `*VTable` at offset 8 |
| **TR4: Alignment** | 8 bytes (pointer alignment) |

### VTable Layout

VTable = method pointer table + type metadata.

```
struct VTable {
    size: usize,              // offset 0: size of concrete type
    align: usize,             // offset 8: alignment of concrete type
    drop_fn: *u8,             // offset 16: destructor (null if trivial)
    method_1: *u8,            // offset 24: first method
    method_2: *u8,            // offset 32: second method
    ...                       // more methods
}
```

| Rule | Description |
|------|-------------|
| **V1: Type info first** | Size and alignment at fixed offsets (0, 8) |
| **V2: Drop function** | Drop function at offset 16 (null if type has trivial drop) |
| **V3: Method order** | Compatible methods stored in interface declaration order; incompatible methods (`Self` return, generic) have no slot |
| **V4: Per-type vtable** | One vtable per (interface, concrete type) pair |
| **V5: Static lifetime** | Vtables stored in read-only data section |

Example vtable for `Button: Widget`:

```rask
interface Widget {
    func draw(self, canvas: Canvas)
    func size(self) -> (i32, i32)
    func click(self, x: i32, y: i32)
}
```

Vtable:
```
Button_Widget_vtable:
  [0]  size: 64              // sizeof(Button)
  [8]  align: 8              // alignof(Button)
  [16] drop: null            // Button has trivial drop
  [24] draw: &Button_draw    // function pointer
  [32] size: &Button_size    // function pointer
  [40] click: &Button_click  // function pointer
```

Method call translation:
```rask
widget.draw(canvas)
↓
vtable = widget.vtable
fn_ptr = vtable[24]  // offset of draw method
fn_ptr(widget.data, canvas)
```

### Heap Layout and Collection Thinning

Owned `any Interface` values heap-allocate with the vtable pointer as a header:

```
Heap block:  [vtable_ptr | concrete_data...]
              ^            ^
              base         base + 8

Fat pointer:  data = base + 8,  vtable = static vtable address
```

Collections can exploit this layout: store just the base address (8 bytes) instead of the full fat pointer (16 bytes). Reading an element inflates it back:

```
Thin (collection):  base_ptr                      →  8 bytes per element
Fat (local/param):  (data = base+8, vtable = *base)  → 16 bytes

Fat → thin:  base = data_ptr - 8
Thin → fat:  data = base + 8, vtable = *(base)
```

Borrowed fat pointers (where `data_ptr` points to stack data for a function call) don't have the vtable header. Rask's ownership rules prevent storing borrowed values in collections, so the invariant holds.

## Arrays

Fixed-size arrays store elements inline, no indirection.

```rask
let arr: [i32; 4] = [1, 2, 3, 4]
```

| Rule | Description |
|------|-------------|
| **A1: Inline storage** | Elements stored contiguously |
| **A2: No padding between** | Elements packed with natural alignment |
| **A3: Total size** | `size = element_size * count` |
| **A4: Alignment** | Same as element alignment |

## Tuples

Tuples follow struct layout rules: elements in order, padded for alignment.

```rask
let t: (u8, i32, u16) = (1, 2, 3)
```

Layout:
```
offset 0: u8    (1 byte)
offset 1: pad   (3 bytes)
offset 4: i32   (4 bytes)
offset 8: u16   (2 bytes)
offset 10: pad  (2 bytes, tail padding to align to 4)
Total: 12 bytes, alignment 4
```

## Dynamic Collections

### Vec<T>

```rask
struct Vec<T> {
    ptr: *T,            // offset 0, 8 bytes
    len: usize,         // offset 8, 8 bytes
    cap: usize,         // offset 16, 8 bytes
}
// Total: 24 bytes
```

Heap layout:
```
[element_0][element_1][...][element_len-1][unused capacity...]
```

### Map<K, V>

Implementation-defined hash table layout. Struct contains:

```rask
struct Map<K, V> {
    buckets: *Bucket<K, V>,   // offset 0
    len: usize,               // offset 8
    cap: usize,               // offset 16
}
// Total: 24 bytes
```

Internal bucket structure and hashing strategy are implementation-defined and subject to change. Do not depend on internal layout.

### Rack<T>

A rack is a handle to a runtime structure (`RaskRack`), not a layout the ABI
pins down. What the ABI *does* pin down is the shape of a node, because that is
what a `Link<T>` points into:

```
slot: [ inline edge records ][ RackNode header ][ T payload ]
                                                 ^
                                                 Link<T> points here
```

The header sits immediately before the payload, so `link.field` is the same
base+offset load a pointer-to-struct gets — no adjustment, no lookup. Slots live
in fixed-size chunks the rack never reallocates, which is what makes a node's
address stable for its whole life (`mem.racks/RK1`).

One inline edge record precedes the header per `Link`-typed field the node
declares, so overwriting such a field finds its record by arithmetic and unlinks
in constant time whatever the in-degree (RK10). Links held anywhere else — a
struct outside the rack, a `Vec` or `Map` element — go on a separate list the
fixup scans.

`Link<T>`:
```
// 8 bytes: the payload address. Nothing else.
```

## String

Built-in `string` type. 16 bytes, tagged union (`std.strings/S8`). The MSB of the last byte discriminates between heap and SSO modes:

```
Heap mode (last byte MSB = 0):
  [header_ptr: *u8 (8B)][len: usize (8B)]
  Header at ptr: { refcount: atomic_u32, capacity: u32, data: [u8] }

SSO mode (last byte MSB = 1):
  [inline_data: [u8; 15]][len_tag: u8]
  Length = len_tag & 0x7F (range 0..15)
```

Total: 16 bytes. Alignment: 8 bytes. Both modes are Copy (16-byte memcpy).

SSO strings store UTF-8 data directly in the 16-byte value — no heap pointer, no refcount. Heap strings point to a refcounted header followed by UTF-8 data, no null terminator unless needed for FFI.

Strings ≤ 15 bytes (including all single-byte-per-char ASCII strings up to 15 chars) use SSO. Strings > 15 bytes use heap mode. `StringBuilder.build()` produces SSO when the result fits.

## References

A reference is ephemeral (expression-scoped) and never stored in a struct, but
its layout matters for the calling convention: a single pointer, 8 bytes.

An array `[T]` (`type.arrays/AR3`) is the one other fat pointer besides an
interface object: a pointer to its first element and a length, 16 bytes. A
`Vec<T>` is one pointer to its header.

## Zero-Sized Types (ZST)

Types with no fields have zero size:

```rask
struct Unit {}
// size: 0, alignment: 1
```

| Rule | Description |
|------|-------------|
| **Z1: No allocation** | ZSTs never allocated on heap |
| **Z2: Distinct addresses** | Each instance may have distinct address (unspecified) |
| **Z3: Vec optimization** | `Vec<void>` stores only length, no pointer/capacity |

## Padding and Size Examples

### Example 1: Struct with Mixed Sizes

```rask
struct Example {
    a: u8,              // offset 0
    b: u64,             // offset 8 (7 bytes padding)
    c: u16,             // offset 16
    d: u8,              // offset 18
}
// Total: offset 18 + 1 = 19, padded to 24 (alignment 8)
```

### Example 2: Enum with Large Variant

```rask
enum Message {
    Ping,                           // no payload
    Data([u8; 1024]),               // 1024 bytes
    Ack(u32),                       // 4 bytes
}
```

Layout:
```
discriminant: u8 at offset 0
padding: 7 bytes
payload union at offset 8: 1024 bytes (max variant size)
Total: 1032 bytes
```

### Example 3: Closure Capturing Multiple Values

```rask
let x: u8 = 1
let y: u64 = 2
let z: u32 = 3
let f = |a: i32| a + z
```

Generated:
```rask
struct Closure_f {
    z: u32,             // offset 0 (only capture, used in body)
    fn_ptr: *u8,        // offset 8 (padded)
}
// Total: 16 bytes
```

Note: `x` and `y` not captured (not used in body).

## Calling Convention

Function calls follow System V AMD64 ABI on Linux, Windows x64 calling convention on Windows.

| Arguments | Location |
|-----------|----------|
| First 6 integers/pointers | RDI, RSI, RDX, RCX, R8, R9 |
| First 8 floats | XMM0-XMM7 |
| Remaining arguments | Stack (right-to-left) |
| Return value (≤16 bytes) | RAX, RDX |
| Return value (>16 bytes) | Pointer passed in RDI |

**Fat pointer calling convention:**

An interface object is the one fat pointer, and it is passed as two consecutive
register arguments — data pointer first, vtable pointer second:
```rask
func f(w: any Widget)
```
Arguments: data in RDI, vtable in RSI. It consumes two argument slots, so in
`func process(x: i32, w: any Widget, y: i32)` the `y` lands in RCX.

## Codegen Validation

The compiler must:
1. Calculate sizes and offsets at compile time
2. Insert padding to maintain alignment invariants
3. Generate field access code with correct offsets
4. Emit vtables with correct method ordering

Test suite should validate:
- Struct sizes match manual calculation
- Enum discriminant values are sequential
- Vtable method offsets are correct
- Closure captures are alphabetically ordered

## Error Messages

A type over the 64 KiB a value can hold ([mem.value/VS12](../memory/value-semantics.md)) is rejected by the checker, at the type that is too large:

```
error[E0980]: `[u8; 100000]` is too large for a value
  --> main.rk:2:5
   |
 2 |     data: [u8; 100000]
   |     ^^^^^^^^^^^^^^^^^^ 100000 bytes
   = why: any value can land in a stack frame and a task's stack is 1 MiB, so
          one value holds at most 64 KiB
```

That many elements belong in a `Vec`.

## See Also

- `type.enums` — Enum semantics and discriminant rules
- `type.interfaces` — Interface objects and `any` compatibility
- `mem.closures` — Closure capture semantics
- `mem.value` — Copy vs move, the 16-byte copy cap
