<!-- id: type.structs -->
<!-- status: decided -->
<!-- summary: Named product types with value semantics, extend blocks, `private` keyword for encapsulation -->
<!-- depends: memory/ownership.md, memory/value-semantics.md -->
<!-- implemented-by: compiler/crates/rask-parser/, compiler/crates/rask-check/ -->

# Structs and Product Types

Named product types with value semantics, `@copies` to opt into copying, `extend` blocks for methods, `private` keyword for encapsulation.

## Struct Definition

| Rule | Description |
|------|-------------|
| **S1: Named fields** | All fields MUST have names (no tuple structs) |
| **S1a: Capitalised name** | A type's name starts with a capital letter (E0417). Building a value is written like a call, `Point(x: 1)`, so the first letter is what tells it from `point(1)`. A struct with no fields is a namespace and exempt (`struct net { }`), as is a C struct named by its header |
| **S1b: Built by name** | A struct is built by naming its fields, in any order: `Point(x: 1, y: 2)`. A bare name is short for `name: name`; `..base` fills the rest from another value. A value given by position is E0416 — only a function, a positional variant, and a nominal type (`type.aliases/T7`) take values by position. Patterns read the same way: `Point(x, y: 0)` |
| **S2: Explicit types** | All fields MUST have explicit types (no inference) |
| **S3: Field ordering** | Default layout (`@layout(Rask)`): compiler reorders fields for optimal alignment. `@layout(C)`: declaration order preserved. Field *access* is always by name — reordering doesn't change semantics |
| **S4: Visibility** | Default: package-visible. `private` restricts to `extend` blocks only. `public` for external. Visibility governs code access only — the one place it carries a second meaning is serialization, where `private` means "off the wire" (`std.encoding/E13`) |

<!-- test: parse -->
```rask
struct Name {
    field1: Type1
    field2: Type2
}
```

## Field Visibility

| Declaration | `extend` blocks | Same Package | External |
|-------------|-----------------|--------------|----------|
| `private field: T` | Read + Write | Not visible | Not visible |
| `field: T` | Read + Write | Read + Write | Not visible |
| `public field: T` | Read + Write | Read + Write | Read + Write |

| Struct Fields | Literal Construction | Pattern Match |
|---------------|---------------------|---------------|
| All `public` | Anyone | All fields bindable by anyone |
| No `private` fields | Same package (or `extend` blocks) | All fields within package; `public` only externally |
| Any `private` field | Only `extend` blocks | Only visible fields; must use `..` for hidden fields |

<!-- test: skip -->
```rask
public struct Request {
    public method: string       // anyone can read/write
    public path: string         // anyone can read/write
    id: u64                     // same package (default)
    private buffer: Vec<u8>     // extend blocks only
}

// Same package, outside extend block:
let r = new_request("GET", "/")             // factory required (buffer is private)
r.id                                          // OK: package-visible (default)
r.buffer                                      // ERROR: private

// External code:
r.method                                      // OK: public
r.id                                          // ERROR: package-only

match r {
    Request(method, path, ..) => ...       // OK: public fields only
}
```

## Value Semantics

| Property | Rule |
|----------|------|
| Copy | A struct moves unless declared `@copies`. `@copies` requires every field to copy and a size of 16 bytes or less |
| Move | Non-Copy structs move on assignment; source invalidated |
| Cloneable | Auto-derived if all fields implement Cloneable |

<!-- test: parse -->
```rask
struct UserId {
    id: u64    // moves: duplicating an ID takes an explicit .clone()
}

@copies
struct Point {
    x: i32
    y: i32     // copies: every Point is a plain value
}
```

Moving is the default because the fields can't say whether a second copy is harmless. An ID, a token or a handle is a few bytes of numbers too, and duplicating one by accident is a logic error. `@copies` is the author saying this type is a plain value.

See `mem.value` for the full copy and move rules.

## Methods

| Rule | Description |
|------|-------------|
| **M1: Default borrow** | `self` without modifier means borrow (mutability inferred from usage) |
| **M2: Visibility** | Methods follow same `public`/`private`/package rules. `private` methods in `extend` blocks are only callable from that type's `extend` blocks |
| **M3: Same module** | `extend` blocks MUST be in the same module as the struct definition |
| **M4: Self type** | `self` always refers to the extended struct type |
| **M5: Multiple blocks** | Multiple `extend` blocks for the same type are allowed (for organization) |
| **M6: A field is not a method** | A field whose type is a function is not callable as `h.run(5)`. Method resolution looks at the type's `extend` blocks, and a field is not in one. Reading the field is fine, and so is calling what you read |
| **M7: One name per member** | A field and a method on the same type may not share a name. The declaration is the error, reported at the method |
| **M8: Reading as a field** | `@reads_as(field)` lends a struct the read-only methods of one of its fields, as a receiver only (`type.reads-as`). `@temporary` makes its values live for the expression that makes them (`type.temporary`) |

```rask
struct Handler {
    public run: func(i64) -> i64
}

let h = Handler(run: |x| x + 1)
h.run(5)          // error[E0405]: `run` is a field on `Handler`, not a method
let f = h.run     // fine
f(5)              // 6
```

**Why M6 isn't the other way.** Making `h.run(5)` call the field is two lines of
resolution, and the argument against it is what a struct of functions *is*. Rask
has a better answer for one swappable behaviour — an interface, and `any Handler` for
the case where it varies — and the shape the field spelling is for appears
nowhere: not in `stdlib/`, not in a validation program, not in a spec. The text
editor is the tell. It is the program that most obviously wants a stack of
closures, and it keeps an enum of commands instead, which is inspectable and
gives `redo` for free.

So the spelling would be support for a shape the canon doesn't use
([RULINGS.md](../RULINGS.md), test 6). The asymmetry decides the rest: adding it
later is small, and removing it once programs lean on it is not.

**M7 is separate and stands on its own.** It is not about function types at all
— a `Session` with an `id` field and an `id()` method has two things under one
name, and `h.id` and `h.id(…)` reach different ones. Three such collisions were
in the tree when the rule first ran: `Range.step` beside `.step(s)`,
`Command.args` beside `.args(…)`, and that `Session.id`. Each was fixed by
renaming the field, since the method is the surface the specs name.


| Declaration | Mode | Effect |
|-------------|------|--------|
| `self` | Borrow | Read-only borrow (default) |
| `mutate self` | Mutate | Mutable borrow |
| `take self` | Take | Consumes struct |
| (no self) | Static | Associated function, no instance |

A public method's mode is what it declares. A non-public method may write plain
`self` and have the mode inferred from its body (`type.gradual/GC9`): a body that
writes a field gets `mutate self`.

<!-- test: parse -->
```rask
struct Point {
    x: i32
    y: i32
}

extend Point {
    func distance(self, other: Point) -> f64 {
        let dx = self.x - other.x
        let dy = self.y - other.y
        sqrt((dx*dx + dy*dy) as f64)
    }

    func origin() -> Point {
        Point(x: 0, y: 0)
    }
}
```

**Static methods:**
<!-- test: parse -->
```rask
struct Config {
    values: Map<string, string>
}

extend Config {
    func new() -> Config {                      // Static: no self
        Config(values: Map.new())
    }

    func from_file(path: string) -> Config or Error {
        // ...
    }
}

let c = Config.new()                          // Called on type
```

## Construction Patterns

**Literal construction (when all fields visible):**
<!-- test: parse -->
```rask
public struct Point {
    public x: i32
    public y: i32
}

let p = Point(x: 10, y: 20)   // OK: all fields public
```

**Field shorthand.** When a local already has the field's name, the colon and the
repeat come off — `x` means `x: x`. It works alongside long-form fields and with
update syntax:

<!-- test: parse -->
```rask
public struct Config {
    public host: string
    public port: i32
    public retries: i32
}

func rebind(base: Config, host: string, port: i32) -> Config {
    return Config(host, port, retries: 3)
}

func move_port(base: Config, port: i32) -> Config {
    return Config(port, ..base)
}
```

This is the struct literal only. A call has no shorthand — `f(x)` is positional
and `f(x: x)` is a named argument, so there's nothing for `f(x)` to be short for.

**Factory functions (idiomatic for encapsulation):**
<!-- test: parse -->
```rask
public struct Connection {
    private socket: Socket
    public state: State
}

extend Connection {
    public func new(addr: string) -> Connection or Error {
        let socket = try connect(addr)
        return Connection(socket, state: State.Connected)  // OK: inside extend block
    }
}
```

**Update syntax (functional update):**
<!-- test: parse -->
```rask
let p2 = Point(x: 5, ..p1)    // OK: all fields public, copy p1, override x
```

| Syntax | Requirement |
|--------|-------------|
| `{ x: v, ..source }` | Source must be same type; unspecified fields copied/moved |
| All-public struct | Works anywhere |
| No `private` fields | Works within package |
| Any `private` field | Works only in `extend` blocks |

**Field defaults:**

| Rule | Description |
|------|-------------|
| **FD1: Declared defaults** | A field may declare a default: `port: i32 = 8080`. A compile-time constant, worked out once while compiling: a default that reaches I/O, or overflows its field's type, is a compile error at the default. The folded value is what every construction and decode gets, carried as constant data (`ctrl.comptime/CT58`) |
| **FD2: Omittable at construction** | Defaulted fields may be omitted in a struct literal; the declared value fills in |
| **FD3: Zero-field construction** | If every field has a default, `Config()` constructs the default value. There is no `Default` interface and no `.default()` method — this is it |
| **FD4: Missing field is an error** | A field with no default and no value is a compile error naming the field. Never silently zero |
| **FD5: Spread wins** | `Config(x: v, ..base)` — explicit fields, then spread, then defaults for anything neither covers |
| **FD6: Decode unification** | The declared default is the decode-missing-field default (`std.encoding/E20`); `@default(expr)` remains for decode-only overrides. It is also the value a field excluded from the wire form takes on decode (`std.encoding/E13a`) — a `private` or `@no_serialize` field with no default means the type is not auto-`Decode` |

<!-- test: skip -->
```rask
struct Config {
    host: string                   // required — no sensible default exists
    port: i32 = 8080
    verbose: bool = false
}

let c = Config(host: "localhost")       // port=8080, verbose=false
let d = Config(host: "x", ..c)          // spread beats defaults
```

## Generics

<!-- test: parse -->
```rask
struct Pair<T, U> {
    public first: T
    public second: U
}

let p: Pair<i32, string> = Pair(first: 1, second: "hello")
```

<!-- test: parse -->
```rask
struct SortedVec<T: Comparable> {
    private items: Vec<T>
}

extend SortedVec<T> {
    func insert(self, item: T) {
        // ... maintain sorted order
    }
}
```

Bounds checked at instantiation site. The bound is written once, on the struct, and every method in its `extend` blocks may assume it: a `SortedVec<T>` can't exist unless `T: Comparable`. The header doesn't repeat it (`extend SortedVec<T: Comparable>` is a parse error); an extra condition goes in a `where` clause. See `type.generics/GF6`.

## Unit Structs

| Property | Value |
|----------|-------|
| Size | 0 bytes |
| Use cases | Type-level markers, phantom types, interface carriers |

<!-- test: parse -->
```rask
struct Marker {}
```

## Memory Layout

| Attribute | Behavior |
|-----------|----------|
| (default) | `@layout(Rask)` — compiler reorders fields for minimal padding. User writes logical order; compiler uses optimal physical order |
| `@layout(C)` | C layout rules: declaration order, C alignment, no reordering. Required for FFI structs |
| `@packed` | Remove padding: fields back to back in declaration order, alignment 1. Field reads may be unaligned |
| `@align(N)` | Minimum alignment of N bytes, a power of two up to 2^29. The size rounds up to a multiple of N, and a struct holding one is aligned to N too. Every place the value lives honours it: frame slots, `Vec`/`Map` buffers, `Heap`, rack nodes, `Shared` payloads, closure environments, interface boxes. With `@packed` the fields stay back to back and only the struct's alignment and tail padding change, as C's `packed, aligned(N)` does |
| `@align(N)` on a field | Only in a `@layout(C)` struct, C's `aligned(N)` on a member. The field starts at a multiple of N: its alignment is the larger of N and what it would have anyway (1 under `@packed`), so in a packed struct it can lower one too. The struct is aligned to N at least, and its size rounds up to that. Not on a bitfield, which shares its unit with its neighbours. Outside `@packed`, an N no bigger than the field type's own alignment changes nothing, so it's an error. Any other struct refuses it: the attribute means what C's member alignment means, and only C's layout says what that is |
| `@binary` | Binary wire format (see [Binary Structs](binary.md)) |

The default `@layout(Rask)` means users don't think about field ordering for performance. The compiler sorts fields largest-alignment-first to minimize padding. Since field access is by name, reordering has no semantic effect.

<!-- test: parse -->
```rask
@layout(C)
struct Request {
    tag: u8
    @align(16) payload: u64     // offset 16; Request is 32 bytes, aligned to 16
}
```

IDE shows actual memory layout (field offsets, total size, padding) on hover over a struct definition.

<!-- test: parse -->
```rask
@layout(C)
public struct CPoint {
    x: i32
    y: i32
}
```

Types with `extern "C"` must use `@layout(C)`. See `struct.modules` for C interop details.

## Pattern Matching

Assuming `Point` with `public` fields (see Construction Patterns above):

<!-- test: parse -->
```rask
struct Point {
    public x: i32
    public y: i32
}

func describe(point: Point) -> string {
    match point {
        Point(x: 0, y) => return "on y-axis at {y}"
        Point(x, y: 0) => return "on x-axis at {x}"
        Point(x, y) => return "at ({x}, {y})"
    }
}
```

A field pattern either tests a value or binds one. `x: 0` tests; `y` binds, and
the same shorthand as construction applies — `y` means `y: y`. Arms are tried in
order, so the general one goes last.

After the colon goes a pattern, and a bare type name there is a type test
(type.errors/ER27, per field): `Job(id, result: IoError)` asks whether `result`
holds an `IoError`, which means something when the field is a union or an
optional. `Point(x: i32, y)` doesn't: `x` is an `i32` already, the test always
passes and binds nothing, and it doesn't rename or annotate `x`. That is E0423;
write `Point(x, y)`.

The braces make this a `match`-only form: in `if point is Point { … }` the `{`
opens the branch, so an `is` test names the type and nothing else.

**Partial patterns:**
<!-- test: parse -->
```rask
struct Vertex {
    public x: i32
    public y: i32
    public z: i32
}

func flat(v: Vertex) -> i32 {
    match v {
        Vertex(x, ..) => return x
    }
}
```

`..` covers the fields the pattern doesn't name, which is also how a `private`
field is skipped.

The same pattern binds in a `let`/`mut`, without a `match` around it:

<!-- test: parse -->
```rask
struct Point {
    public x: i32
    public y: i32
}

func shifted(p: Point) -> i32 {
    mut Point(x, ..) = p    // Bind the fields named, ignore the rest
    x = x + 1
    let Point(x as px, y as py) = p    // Rename while binding
    return x + px + py
}

func height_on_axis(p: Point) -> i32 {
    let Point(x: 0, y) = p else { return -1 }    // Test a field, leave if it fails
    return y
}
```

Reading fields out of a struct is a projection, so the source is borrowed, not
moved (`mem.borrowing/F1`) — it stays usable afterwards, exactly as it would after
`let x = p.x`. A pattern that can't fail needs nothing more; one that tests a
value (`x: 0`, a variant in a field) needs an `else` that leaves the block
(`ctrl.flow/CF13`).

`as` renames a field, the same word that names a value everywhere else.
`Point(x: px)` is a parse error: after a field's colon goes a pattern that
tests, and the fix written out is `Point(x as px)`.

Visibility in patterns: `extend` blocks see all fields; same package sees package-visible + `public` fields; external sees only `public` fields. `private` fields require `..`.

## Edge Cases

| Case | Rule | Handling |
|------|------|----------|
| Empty struct | S1 | Valid (unit struct), size 0 |
| Single field | S1 | Valid, no special treatment |
| Recursive field | S2 | MUST use `Heap<T>` or `Link<T>` for indirection |
| Self-referential | S2 | Use `Link<Self>?` and put the nodes in a `Rack<Self>` |
| Struct over 16 bytes | — | Can't be `@copies`; moves, explicit `.clone()` for a second value |
| Struct in Vec | — | Allowed if non-linear |
| Linear field | — | Struct becomes linear; must be consumed |
| Generic instantiation | — | Bounds checked; a `@copies` generic struct copies at the instantiations that qualify and moves at the rest (`mem.value/CP5`) |

## Examples

### Data Transfer Object
<!-- test: parse -->
```rask
public struct User {
    public id: u64
    public name: string
    public email: string
}

extend User {
    func validate(self) -> void or Error {
        if self.email.contains("@") { return }
        return Error.invalid("email")
    }
}
```

### Encapsulated State
<!-- test: parse -->
```rask
public struct Counter {
    private value: i64
}

extend Counter {
    public func new() -> Counter {
        Counter(value: 0)       // OK: inside extend block
    }

    public func increment(self) {
        self.value += 1             // OK: inside extend block
    }

    public func get(self) -> i64 {
        self.value                  // OK: inside extend block
    }
}
// counter.value from outside extend block → compile error (private)
```

### Linear Resource Wrapper
<!-- test: parse -->
```rask
@resource
struct FileHandle {
    private fd: i32
}

extend FileHandle {
    func open(path: string) -> FileHandle or Error {
        let fd = unsafe { libc.open(path.cstr(), O_RDONLY) }
        if fd < 0 { return Error.io() }
        return FileHandle(fd)
    }

    func close(take self) -> void or Error {
        unsafe { libc.close(self.fd) }
        return
    }
}
```

---

## Appendix (non-normative)

### Rationale

**S4 (visibility):** Fields default to package-visible — same as functions and types. Same package = same team. `private` restricts to `extend` blocks for when you need encapsulation (invariant protection). `public` widens to external access. This keeps data-oriented design zero-ceremony while giving an explicit opt-in for encapsulation. I think the `private` keyword pulling its weight by signaling intent — "this field has invariants" — is more informative than a silent default.

**M3 (same module):** Methods in separate `extend` blocks keep data and behavior distinct, but requiring same-module keeps the type's behavior discoverable.

**Field defaults (FD1–FD6):** This flipped — the original design rejected default field values in favor of factory functions. Declared defaults won because they're author-chosen values visible in the declaration (transparency preserved), they kill the factory boilerplate, and one mechanism feeds construction, decode-missing-fields, and "give me a fresh value" — which also eliminated the `Default` interface (`type.generics`). The line held: zero-initialization is still not automatic. A defaultless field must be provided, and the compiler names it — universal zeros are Go's silent-wrong design.

### Patterns & Guidance

**Disjoint field borrowing:** Functions that need a single field should take that field's type directly: `func f(mutate entities: Rack<Entity>)`. The borrow checker tracks field-level borrows at call sites — passing `state.entities` borrows only that field. See `mem.borrowing/F1`–`F4`.

### See Also

- `mem.ownership` — Move semantics
- `mem.value` — What copies: `@copies` and the 16-byte cap
- `mem.borrowing` — View scoping, disjoint field borrowing (`mem.borrowing/F1`–`F4`)
- `type.generics` — Generic bounds and instantiation
- `struct.modules` — C interop details
- [Binary Structs](binary.md) — `@binary` wire format layout

### Remaining Issues

1. **Tuple structs** — Should `struct Point(i32, i32)` be supported for positional construction?
