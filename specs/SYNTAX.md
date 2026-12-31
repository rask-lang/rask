# Rask Syntax Design

**Goals:**
- Intuitive for Python devs (clean, readable, minimal ceremony)
- Not irritating for Rust devs (expression-oriented, pattern matching, explicit ownership)
- Not verbose like Go (no `if err != nil` noise, good inference)
- Syntactic Noise ≤ 0.3 (at most 30% ceremony tokens)

---

## Design Principles

### 1. Newlines Are Statement Terminators
No semicolons required. Use `;` only for multiple statements on one line. 
Of course, if you want you can have them, it works both ways.

```rask
let x = 1
let y = 2
let z = 3; let w = 4  // Multiple on one line
```

**Rationale:** Python devs expect newlines to matter. Rust devs won't care — semicolons are just noise most of the time.

**Continuation.** A newline ends a statement unless the *next* line starts with
something that can only continue one. That's the whole rule — no line-continuation
character, and no looking at whether the previous line "seems finished".

A line continues the one before it when it starts with:

| Starts with | Example |
|---|---|
| `.` `?.` | a method chain |
| `?` | a presence test |
| `[` | an index |
| `&&` `\|\|` | boolean |
| `==` `!=` `<=` `>=` | comparison |
| `&` `\|` `^` `<<` `>>` | bitwise |
| `/` `%` | division, remainder |
| `??` `catch` | absence, failure |
| `else` | the other branch of an `if` |

```rask
let total = items
    .filter(|i| i.active)
    .count()

let ok = ready
    && connected
    && !paused
```

**Deliberately excluded:** `+`, `-`, `*`, `<`, `>`, `..`. Each is ambiguous at the
start of a line, so a line beginning with one of them is a new statement:

- `-` is also prefix negation. `-x` on its own line is a negation, not a
  subtraction from the line above.
- `*` is also a dereference.
- `<` and `>` also open and close generic arguments.
- `..` also starts a value's spread, `..base`, and an open range, `..10`. A range
  stays on one line.
- `+` has no prefix meaning, so a line starting with one is a parse error rather
  than a separate statement — the one case where the exclusion says so out loud.

```rask
let b = a
- a            // a negation, discarded — `b` is `a`, not `a - a`
```

The exclusion list is load-bearing: it's what makes the rule decidable by looking
at one token. Extending continuation to any of the six needs the ambiguity solved
first, not worked around. JavaScript's automatic semicolon insertion is the
cautionary case — it guesses from the previous line and never recovered from the
corners that produces.

### Brackets

Each bracket means one thing, so which to write never needs looking up:

| Bracket | Holds | Examples |
|---|---|---|
| `( )` | values: what's passed in, what's built, what a pattern takes apart | `f(x)`, `Point(x: 1, y: 2)`, `Circle(r)`, `(a, b)` |
| `{ }` | a body: code, or the members of a declaration | `if x { … }`, `struct Point { x: i64 }`, `match v { … }` |
| `[ ]` | elements: a sequence, or one of them | `[1, 2, 3]`, `v[i]` |
| `< >` | type arguments | `Vec<i64>`, `Map<string, User>` |

Building a value is calling its type, and a pattern is that call run backwards.

**Lists.** Inside `( )` and `[ ]`, a newline separates items the way it separates
statements, and the same continuation rule applies to an item that runs over a
line. Commas are optional, like `;`. A line starting with `-` or `*` would read as a
new item (`-b`, `*p`), so that's an error unless a comma comes before it: to continue
the line above, end that line with the operator.

```rask
send(
    to: user.email
    subject: "Welcome"
    body: render(template)
)

let total = a -
    b              // a line ending in an operator can't be finished
```

### 2. Braces for Every Body; the Colon Only Annotates

A body is always a block in braces. A short one fits on one line. An arm, of `match`, `select` or `catch`, follows `=>`.

```rask
// One line
if x > 0 { return x }
let sign = if x > 0 { "+" } else { "-" }

// Several lines
if x > 0 {
    process(x)
    return x
}
```

The colon means one thing: what comes before it is named, what follows is its type or value. `x: i64` in a parameter or a `let`, `host: "a"` in a struct literal or pattern.

**Why:** An earlier draft also let `:` open a one-expression body (`if c: a else: b`). That gave the colon two jobs in the same positions, so `if ok: x` and `ok: bool` looked alike, and a reader had to know which. Braces cost two characters on a short body and nothing on a long one.

### 3. Minimal Type Annotations
Types inferred within function bodies. Public signatures require explicit types; private functions can omit them entirely.

```rask
let x = 42            // i64 inferred (within body)
let y: u64 = 42       // Explicit when needed

// Public: full signature required
public func add(a: i32, b: i32) -> i32 {
    return a + b
}

// Private: types optional. Each set of argument types gets its own checked copy
func add(a, b) {
    return a + b
}
// add(1, 2) checks a copy (i64, i64) -> i64; add(1.5, 2.0) one at (f64, f64) -> f64
```

See [Gradual Constraints](types/gradual-constraints.md) for full rules on omitted types, bounds, and return types.

### 4. Keywords Are English Words
Try to use readable keywords, not symbols or abbreviations.

| Concept | Rask | Rust | Go |
|---------|------|------|-----|
| Variable binding | `let` / `mut` | `let` / `let mut` | `:=` or `var` |
| Function | `func` | `fn` | `func` |
| Return | `return` | `return` | `return` |
| Match | `match` | `match` | `switch` |
| Struct | `struct` | `struct` | `type...struct` |
| Visibility | `public` | `pub` | Capitalization |

**Operators are the exception.** The rule is about *keywords* — the words that
introduce a declaration or a control structure. Operators stay symbols: `!` for
negation, `&&` and `||` for boolean and/or, and no word-spelled aliases for any
of them. There is no `not`, no `and`, no `or` operator (`or` is taken, and it
means something else entirely — the error type in `T or E`).

I went back and forth on `not` and landed on `!`. `if not ready` does read
better in isolation, but negation shows up inside larger expressions far more
often than on its own, and there `!ready && connected` beats
`not ready && connected` — the word is long enough to look like an operand.
Keeping one spelling also means one precedence to know.

### 5. Expression-Oriented
Everything that can be an expression is one. Blocks in expression context produce values implicitly; function bodies require explicit `return`.

```rask
let result = {
    let temp = compute()
    transform(temp)  // Last expression is the value (expression context)
}

// Function bodies: require explicit return
func compute() -> i32 {
    return 42  // Explicit return required
}
```

---

## Core Syntax

### Comments

```rask
// Line comment

/* Block comment
   can span lines */

/// Doc comment for the following item
/// Supports markdown
```

### Literals

```rask
// Numbers
42                  // i64
42u64               // u64 (suffix)
3.14                // f64
3.14f32             // f32
0xFF                // Hex
0b1010              // Binary
0o777               // Octal
1_000_000           // Underscores for readability

// Strings
"hello"             // string literal
"line 1\nline 2"    // Escape sequences; "…" and r"…" end on their line
"hi {name}"         // Interpolation (std.fmt)
"\{ \}"             // Literal braces are escaped
r"C:\{dir}"         // Raw: no escapes, no holes, text as written
r#"a "b" {c}"#      // Raw that holds quotes and may span lines; more #s if the text has "#
"""
Multi-line
string literal, {name}
"""                 // Escapes and holes like "…"

// Bytes
x"89 50 4E 47"      // bytes literal: hex pairs, spaces allowed between them
x""                 // empty bytes

// Characters
'a'
'\n'

// Booleans
true
false
```

### Variable Bindings

```rask
let x = 42                  // Permanent binding — x always refers to this value
let name = "Alice"
mut counter = 0               // Rebindable — can reassign counter later
counter = 1                   // Reassignment

mut x = "shadow"              // Shadowing allowed (IDE shows ghost annotation)
```

| Syntax | Meaning |
|--------|---------|
| `let x = v` | Permanent binding — `x` cannot be reassigned |
| `mut x = v` | Rebindable — `x` can be reassigned |
| `x = v` | Reassignment (variable must exist) |

**`let` is deep.** `let v = Vec.new()` forbids:
- Rebinding: `v = other`
- Index/field assign: `v[0] = x`, `v.field = x`
- Mutating method calls: `v.push(1)`, `v.sort()`
- Passing as a `mutate` parameter: `f(v)` where `f(mutate x)`

Use `mut` when the value needs to change. Moving/consuming is still fine on a `let` binding (`take self` methods, passing as `take` parameter) — transfer of ownership is not mutation.

In practice, most collections bind with `mut` since building usually involves mutation. `let` is for values that are complete at creation: function returns, literals, frozen comptime data, or an already-built value that won't be modified further.

```rask
let xs = [1, 2, 3]            // fine — complete at creation
let sum = xs.sum()            // fine — non-mutating method
mut v = Vec.new()               // needs mut to push
v.push(1)

let v2 = Vec.new()
v2.push(1)                      // ERROR: cannot mutate `v2` — declared `let`
```

**Why `let`/`mut`:** the immutable binding is the default and the most common statement in the language, so it gets no extra weight — `let` and `mut` are both three letters, and mutation is the marked case you opt into, never the cheaper one to type. (This was `const`/`mut` for a while: five letters for the good default, three for the exception. Zig has the same inversion with `const`/`var` and gets the same complaint — the keyword lengths punish the binding you want people to reach for.) `let mut x = 5` from Rust muscle memory gets a pointed error: drop the `let`.

`const` still exists, but only at module level, for package-level constants. Inside a function it's a parse error that points to `let`.

---

## Declarations

### Module Constants

`const` lives at module level only — it declares package-level constants. Locals use `let`/`mut`.

```rask
const MAX_RETRIES = 3
const PRIMES = comptime { sieve(100) }        // frozen comptime data
const db = Shared.new(Database.new())         // module global — Shared for mutable state
```

Module `const` follows the same rules as `let` (permanent, deep). Mutable package state goes through `Atomic`/`Mutex`/`Shared` — see [structure/modules.md](structure/modules.md) PS1–PS4.

### Functions

```rask
func greet(name: string) {           // Returns void — no arrow needed
    println("Hello, {name}")
}

func add(a: i32, b: i32) -> i32 {
    return a + b              // Explicit return required
}

func divide(a: f64, b: f64) -> f64 or Error {
    if b == 0.0 { return Error.DivByZero }
    return a / b              // Auto-wrapped in Ok (explicit return)
}
```

**Unit return (`void`):** `void` is the zero-sized type for "nothing returned" (`type.primitives/P6`). Elide the arrow when the function returns `void` and has no `or` clause. Write it explicitly when combined with an error:

```rask
func greet(name: string)                     // Returns void (elided)
func save(data: Data) -> void or Error       // Explicit when or is present
func compute() -> i32                        // Non-void: always explicit
```

Rule: `or E` attaches to an explicit return type. `func foo() or Error` is a parse error — write `-> void or Error`.

**`return` without a value:** Valid only when the function's return type is `void`. Otherwise write `return expr`.

**Private functions — types optional (gradual constraints):**
Private functions can leave types out; each call checks a copy at the types it passes. That's for code you're still sketching — written-out signatures are where a finished module lands, and `rask lint` says so in a package that looks publishable. Public functions must declare types.

```rask
func double(x) {
    return x * 2          // double(21) checks a copy at i64, double(1.5) one at f64
}
func greet(name) {
    println("Hi, {name}")  // a copy per type passed as `name`, each returning void
}

// Partial annotation — mix explicit and inferred
func process(data: Vec<Record>, handler) -> void or Error {
    try handler(data)
}
// handler takes the type of the closure each caller passes

// Public: MUST have full types
public func serve(port: i32) -> void or Error { ... }
```

**Parameter modes:**
Default is read-only borrow. Mutation and ownership transfer are explicit.
```rask
func validate(data: Data)            // Read-only borrow (default)
func update(mutate data: Data)       // Mutable borrow (explicit)
func consume(take data: Data)        // Takes ownership

validate(data)                       // borrow: bare
update(mutate data)                  // mutate: marked at the call site too
consume(data)                        // take: bare; the checker's use-after-move errors guard it
```

**Named arguments (optional, any order):**
```rask
func create_user(name: string, email: string, admin: bool)

// Positional (IDE shows names as ghost text)
create_user("Alice", "alice@x.com", false)

// Named, in any order
create_user(admin: false, name: "Alice", email: "alice@x.com")

// Positional first, then named
create_user("Alice", admin: false, email: "alice@x.com")
```
A label puts its argument on the parameter it names. Unnamed arguments fill the parameters in order from the first; once a call names one argument, the rest are named too, since an unnamed one after them has no position left to mean. A struct's fields work the same way. Arguments run in the order they're written, wherever they land (`type.operators/EO1`).

A name the callee doesn't have, two arguments for one parameter, an unnamed argument after a named one, and a label on a callee whose parameters have no names (a closure value, a tuple variant) are compile errors (E0903). IDE shows parameter names as ghost annotations even for positional calls.

**Default arguments:**
```rask
func connect(host: string, port: i32 = 8080, timeout: i32 = 30)
func greet(name: string, greeting: string = "Hello")

// Calls
connect("localhost")                      // port=8080, timeout=30
connect("localhost", 443)                 // timeout=30
connect("localhost", timeout: 60)         // port=8080, named skips
connect(host: "localhost", timeout: 60)   // All named
```

| Rule | Description |
|------|-------------|
| Constants only | Defaults must be compile-time constants |
| Order | Optional params must come after required params |
| Skip with named | Named args can skip optional params (uses default) |

**Methods (in extend blocks):**
```rask
struct Point {
    x: i32
    y: i32
}

extend Point {
    func distance(self, other: Point) -> f64 {
        let dx = self.x - other.x
        let dy = self.y - other.y
        return sqrt((dx*dx + dy*dy) as f64)
    }

    func origin() -> Point {        // Static (no self)
        return Point(x: 0, y: 0)
    }
}
```

Methods go in `extend` blocks, separate from data. Keeps struct/enum definitions focused on data layout.

### Structs

```rask
struct User {
    public name: string          // public = visible outside package
    public email: string
    password_hash: string     // Package-private
}

// Construction: fields by name, in any order
let user = User(
    name: "Alice"
    email: "alice@example.com"
    password_hash: hash(pwd)
)

// Update syntax: the rest of the fields come from `user`
let updated = User(email: "new@example.com", ..user)

// Field shorthand — a local with the field's name needs no colon
let email = "new@example.com"
let renamed = User(email, ..user)
```

A struct is filled by name, and a bare name is short for `name: name`. A function
is filled by position: `f(x)` passes `x` as the first argument whatever it's
called, and `f(x: x)` labels it. So `User(email)` and `f(email)` look alike and
differ in what fills which slot, and the first letter says which one you're
reading: a type's name starts with a capital (E0417), a function's doesn't. A
value written by position, or a bare name that isn't a field, is E0416 with the
field to name.

**Field defaults:** a field may declare a default (compile-time constant, same rule as default arguments). Defaulted fields can be omitted at construction; if every field has a default, `Config()` constructs the default value — there is no `Default` interface or `.default()` method. A struct with any defaultless field has no empty construction; the compiler names the missing field.

```rask
struct Config {
    host: string                      // no default — required at construction
    port: i32 = 8080
    verbose: bool = false
}

let c = Config(host: "localhost")        // port=8080, verbose=false
let c2 = Config(host: "x", port: 443)
```

**Copying structs** (a struct moves unless it says otherwise):
```rask
@copies
struct Point {
    x: i32
    y: i32
}
// Every Point copies on assignment. Needs plain-data fields and 16 bytes or less
```

**Linear structs** (must consume exactly once):
```rask
@resource
struct File {
    fd: i32
}

extend File {
    func close(take self) -> void or Error {
        // ...
    }
}
// Compiler error if you forget to call close()
```

| Attribute | Copy | Drop | Use Case |
|-----------|------|------|----------|
| (none) | Never (moves, `.clone()` to duplicate) | Yes | Most types, IDs, tokens |
| `@copies` | Always | Yes | Points, colors, small wrappers |
| `@resource` | Never | Never | Files, connections |

### Enums (Sum Types)

`T or E` is a builtin tagged-union sum type, not a user enum — no `Ok`/`Err` constructors. `T?` is sugar for `T or none` (one variant is the built-in zero-field type `none`); no `Some`/`None` constructors. See [types/optionals.md](types/optionals.md) and [types/error-types.md](types/error-types.md). User enums cover everything else:

```rask
// Positional payloads — clean for wrappers and simple cases
enum Shape {
    Circle(f64)
    Square(f64)
}

// Named payloads — when fields have distinct roles. Filled and matched by
// name, like a struct: `Completed(timestamp: now())`, `Failed(error)`.
enum Status {
    Pending
    Active
    Completed(timestamp: i64)
    Failed(error: string)
}

// Mix: each variant chooses independently
enum Event {
    Click(Point)                          // positional
    Resize(width: i32, height: i32)    // named
    Quit                                   // no payload
}
```

```rask
// extend blocks add methods to user types
extend Shape {
    func area(self) -> f64 {
        return match self {
            Circle(r)  => 3.14159 * r * r,
            Square(s)  => s * s,
        }
    }

    func scale(self, factor: f64) -> Shape {
        return match self {
            Circle(r)  => Circle(r * factor),
            Square(s)  => Square(s * factor),
        }
    }
}
```

### Interfaces

```rask
interface Displayable {
    func to_string(self) -> string
}

interface Comparable {
    func compare(self, other: Self) -> Ordering
}
```

**Conformance is declared:** a type satisfies an interface through `Type implements Interface` (`type.generics/G1`):
```rask
Point implements Displayable {
    func to_string(self) -> string {
        return "({self.x}, {self.y})"
    }
}
```

If the type already has the methods, an empty declaration suffices: `Point implements Displayable {}`.

**Duck interfaces (scratchpad only):** an interface marked `duck` matches by shape — any type with the right methods satisfies it, no declaration. Sketch with it, then delete the keyword to harden (the compiler generates the missing conformance declarations). It can't leave the package: `public duck interface` is an error (`type.generics/DT1`). Inside the package it's allowed but nudged — lint and `rask publish` report it, neither blocks. The stdlib ships none.

**One interface per block, and only its methods inside:** a block names exactly one interface and holds exactly what that interface asks for. A type with three conformances writes three blocks; its own methods go in `extend LogSource { }` (`type.generics/CD1`, `CD2`):

```rask
LogSource implements Reader {
    func read(mutate self, buf: Buffer) -> usize or IoError { ... }
}

LogSource implements Displayable {
    func to_string(self) -> string { ... }
}

LogSource implements Error {
    func message(self) -> string { ... }
}
```

**Name collisions:** two interfaces demanding the same method name with the same signature share one implementation. Different signatures: a compile error, and the second conformance goes on a nominal type of its own (`type Loud = Dog`, then `Loud implements Announcer`). Ownership never matters here; this is not an orphan rule (`type.generics/MN3`).

**Runtime polymorphism:** Use `any Interface` for heterogeneous collections. Conversion is explicit — it heap-allocates, and the cast marks where (`type.interfaces/TR5`):
```rask
let widgets: Vec<any Widget> = [
    button as any Widget
    textbox as any Widget
    slider as any Widget
]
for w in widgets { w.draw() }    // Dynamic dispatch
```

### Generics

Single uppercase letters in type position are automatically type parameters:

```rask
// T is automatically a type parameter (no <T> declaration needed).
// `take`: a T might be a moving type, so giving it back needs ownership.
func identity(take x: T) -> T {
    return x
}

struct Pair {
    first: T
    second: U
}
```

**Same name = same type:**
```rask
func swap(take a: T, take b: T) -> (T, T) {
    return (b, a)  // Both T must be the same type
}
```

Longer names must resolve to declared types — a typo like `Confg` is an unknown-type error, never a silent generic. Descriptive type parameters use an explicit list:

```rask
func map<Item, Output>(list: Vec<Item>, f: |Item| -> Output) -> Vec<Output> {
    // ... implementation ...
}
```

**Omitted types entirely (gradual constraints):**
```rask
func identity(x) {
    return x                // Inferred generic: func identity<T>(x: T) -> T
}
func sum(items) {
    return items.sum()      // a copy per Vec type passed in
}

// Mix: explicit type + inferred bounds
func sort(items: Vec<T>) {
    items.sort()            // T is auto-generic (single letter), bound inferred as T: Comparable
}
```

**Context blocks with `using`:**
```rask
// `using` installs a process-global slot for a block's lexical extent.
// It never appears on a signature.
using Multitasking {
    let t = spawn { return work() }
    let answer = t.join()!
}
```

There used to be a signature form as well — `func damage(h: Handle<Player>) using Pool<Player>` — which declared a pool the compiler threaded in as a hidden parameter. Pools are gone (rask-lang/rask#908) and so is the clause; a signature `using` is now a parse error that tells you to pass the thing as a parameter.

**Constraints with `where`:**
```rask
func sort(items: Vec<T>) -> Vec<T> where T: Comparable {
    // ...
}

func process(data: T) -> U where T: Input, U: Output {
    // ...
}

// Multiple constraints on same type
func debug_sort(items: Vec<T>) where T: Comparable + Debug {
    // ...
}
```

**Signature order:**
```rask
// generics → params → return → where
public func lookup<K, V>(map: Map<K, V>, key: K) -> V or NotFound
    where K: HashKey, V: Cloneable
{
    let v = try map.get(key)
    return v.clone()
}
```

**Explicit declaration (disambiguation):**
```rask
// When a name conflicts with a real type, force it generic with <>
func make_item<Item>(x: Item) -> Item {
    return x
}

// Also useful for clarity in complex signatures
struct Cache<Key, Value> {
    data: Map<Key, Value>
}
```

**Angle bracket parsing (no turbofish):**

The parser resolves `<` as generic vs comparison without requiring Rust's `::<>` turbofish syntax:

| Rule | Description |
|------|-------------|
| `<` after identifier | Try balanced `<...>` parse; if closing `>` is followed by `(`, `.`, `{`, `,`, `)`, `>`, or `;`, it's generics |
| Otherwise | `<` is a comparison operator |

```rask
sort<i32>(items)           // > followed by ( → generic call
Vec<Vec<i32>>              // nested >> → split into > > (generics)
a < b                      // no matching generic pattern → comparison
Map<string, Vec<i32>>      // , inside <> → generic parameters
```

The ambiguous case `f(a<b, c>(d))` parses as a generic call `a<b, c>(d)`. To express the comparison, use parentheses: `f((a < b), (c > d))`. This matches Kotlin, TypeScript, and Scala's approach — locally resolved, no name resolution during parsing.

### Type Declarations

`type` creates a nominal type — same layout, no implicit conversion. This is the default because when you name a type, you usually want it distinct.

```rask
type UserId = u64 implements Equal, Hashable
type Email = string implements Equal, Debug

let id = UserId(42)           // explicit construction
let raw: u64 = id.value       // explicit extraction
find_user(42)                   // ❌ compile error
find_user(UserId(42))           // ✓
```

`type alias` for transparent shorthand — alias and underlying type are identical:

```rask
type alias Matrix = Vec<Vec<f64>>
type alias Pair<T> = (T, T)
type alias Handler = func(i32) -> string

let coords: Pair<f64> = (1.0, 2.0)  // Pair<f64> IS (f64, f64)
```

A function type says how each parameter is passed, the same way a declaration does: `func(take Vec<i64>)`, `func(mutate Counter)`. A function value only fits a type with its own modes ([functions.md](types/functions.md)).

A function type's return runs to the end of the type, so a trailing `?` or `or E` belongs to the return. To apply it to the whole function, put the function in parentheses:

```rask
let parse: func(string) -> i64? = to_number    // returns i64?
let hook: (func(i64) -> i64)? = none           // no function at all
func make() -> (func(i64) -> i64) or Oops      // a function, or an error
```

Visibility: `public type Name = ...` exports the type. See [type-aliases.md](types/type-aliases.md).

### Tuples

Anonymous product types. Use when naming fields adds nothing.

```rask
let pair: (i32, string) = (42, "hello")
let nested: ((i32, i32), string) = ((1, 2), "point")

// Destructuring
let (x, y) = pair
for (key, value) in map { ... }
```

---

## Control Flow

### If/Else

```rask
// One line
if x > 0 { println("positive") }
if x > 0 { return x }

// Several lines
if x > 0 {
    println("positive")
} else {
    println("non-positive")
}

// Else if
if x > 0 { "positive" }
else if x < 0 { "negative" }
else { "zero" }

// As expression
let sign = if x > 0 { "+" } else if x < 0 { "-" } else { "0" }

// A long condition breaks after or before an operator; no parens needed
if x > 0
    && y < 10 {
    handle()
}
```

**Rules:**
- No parens around a condition, on one line or several. The `{` that opens the body ends it
- Every body is in braces

### Match

```rask
// Arms use => (clear separation from type annotations in patterns)
match status {
    Pending => println("waiting..."),
    Active => println("running"),
    Completed(ts) => println("done at {ts}"),
    Failed(e) => println("error: {e}"),
}

// As expression
let message = match status {
    Pending => "waiting",
    Active => "running",
    _ => "other",
}

// Multi-statement arm (braces)
match status {
    Pending => handle_pending(),
    Failed(e) => {
        log(e)
        notify_admin()
        return e
    }
}

// Pattern guards (T or E match with type patterns)
match response {
    Body as body if body.len() > 0 => process(body),
    Body => handle_empty(),
    HttpError as e => handle_error(e),
}

// Destructuring — `x: 0` tests a value, `y` binds one (same shorthand)
match point {
    Point(x: 0, y) => println("on y-axis at {y}"),
    Point(x, y: 0) => println("on x-axis at {x}"),
    Point(x, y) => println("at ({x}, {y})"),
}

// `..` covers the fields the pattern doesn't name
match vertex {
    Vertex(x, ..) => println("x is {x}"),
}
```

Arms are tried in order, so the general one goes last. A pattern reads the way the
value is built: `Point(x, y: 0)` binds the field `x` and tests the field `y`, and
`Circle(r)` takes a positional variant's value by position.

### Pattern Matching in Conditions: `is`

Match a single pattern in `if` or `while` with automatic binding:

```rask
// Check enum variant with binding
if state is Connected(sock) { sock.send(data) }

if cached? as value {
    process(value)
} else {
    recompute()
}

// Loop while pattern matches (Option narrowing with `as`)
while reader.next()? as line {
    process(line)
}

// Combined with other conditions
if state is Connected(sock) && sock.is_ready() {
    sock.send(data)!
}
```

**When to use `is` vs other constructs:**

| Use Case | Recommended |
|----------|-------------|
| Check optional presence | `if opt?` (test) or `if opt? as v` (bind) |
| Check error variant on `T or E` | `if r is IoError as e` |
| Check user enum variant | `if x is Variant` (bare name, whatever it carries) |
| Leave unless it matches | `let Connected(sock) = state else { return }` |
| Exhaustive handling | `match` |
| Loop over a sequence | `for x in seq` |

`is` is non-exhaustive — unmatched patterns skip the block. Use `match` when you need to handle all cases.

**Where a bound name reaches.** A name bound by `is` or `? as` reaches the rest of its `&&` chain and the body that chain guards: the `if` branch, the `while` body, or a match arm under a guard. `||` and `!` carry nothing, and the `else` sees none of it. A binding nothing can read is an error with the fix written out (`ctrl.flow/CF8`–`CF10`):

```rask
if s is Circle(r) && r > 1.0 { use(r) }     // ✅
if s is Circle(r) || s is Dot { use(r) }    // ❌ `r` has no value when `Dot` held
if s is Circle(r) | Square(r) { use(r) }    // ✅ one pattern, both bind `r`
```

**One spelling each.** Each test has one way to write it, and the others are errors whose fix is that spelling:

| Write | Not |
|-------|-----|
| `x?` | `!(x is none)` |
| `x? as v` | `x is T as v` on a `T?` |
| `Circle` (test only) | `Circle(_)`, `Circle()` |
| `let Circle(r) = s else { … }` | `let r = s is Circle else { … }` |
| `Point(x as px)` (rename a field) | `Point(x: px)` |

**Guards bind:**

The fallback operators are the guards, and the binding is the payload from then on — no test ever changes a binding's type:

```rask
let opt = load() ?? return                     // absent diverts; opt: T after
let conn = connect() catch e => return e       // failure diverts; conn: Connection after
```

One-liners cover the common cases — `try` propagates, `??` fills in for absence, `catch` handles failure:

```rask
let data = try read_file(path)                              // propagate the error
let ms = raw.parse() ?? return BadRequest("not a number")   // absence → leave
let port = config.port ?? 8080                              // a value instead
```

`try` works on optionals and results alike. The fallback is one word per shape: `??` for absence, `catch e =>` for failure — either right side is a value to carry on with, or an exit written where it happens (`type.optionals/OPT11`, `type.errors/ER14`).

### Loops

**Infinite loop with value:**
```rask
// Loop that produces a value via 'break'
let input = loop {
    let x = read_input()
    if x.is_valid() { break x }    // Exit loop with value
    println("Invalid, try again")
}
```

**Infinite loop without value:**
```rask
loop {
    let conn = server.accept()
    spawn { handle(conn) }.detach()
}
```

**While:**
```rask
while queue.len() > 0 {
    let task = queue.pop()
    process(task)
}

// Inline
while running { process_next() }
```

**For-in:**
```rask
for item in items { process(item) }

for i in 0..10 {
    println("{i}")
}

for (key, value) in map {
    println("{key}: {value}")
}

// Step ranges
for i in (0..100).step(2) { process_even(i) }      // 0, 2, 4, ..., 98
for i in (10..0).step(-1) { countdown(i) }         // 10, 9, 8, ..., 1
for x in (0.0..1.0).step(0.25) { interpolate(x) }  // 0.0, 0.25, 0.5, 0.75
```

**Labels:**
```rask
outer: for row in rows {
    for cell in row {
        if cell == target { break outer }
    }
}

// Break with value from labeled loop
let result = search: loop {
    for item in items {
        if item.matches() { break search item }
    }
    if no_more() { break search none }
}
```

### Control Transfer

| Keyword | Meaning |
|---------|---------|
| `return value` | Exit function with value |
| `return` | Exit function with `()` |
| `break` | Exit loop |
| `break label` | Exit labeled loop |
| `break value` | Exit `loop` with value |
| `break label value` | Exit labeled `loop` with value |
| `continue` | Next iteration |
| `continue label` | Next iteration of labeled loop |

---

## Ownership & Memory Syntax

Rack access, `ensure` cleanup, and `@resource` types are shown in the sections above (see [Structs](#structs), [Generics](#generics), [Parameter modes](#functions)). For full semantics, see:

- [racks.md](memory/racks.md) — nodes with stable identity, links that live in fields
- [ensure.md](control/ensure.md) — Deferred cleanup
- [resource-types.md](memory/resource-types.md) — Must-consume types
- [parameters.md](memory/parameters.md) — Parameter modes (borrow, mutate, take)
- [borrowing.md](memory/borrowing.md) — Disjoint field borrowing

---

## Error Handling Syntax

```rask
// Optional shorthand — bare value auto-wraps
let x: i32? = 42
let name = user?.profile?.name    // `none` if any step is `none`
let port = config.port ?? 8080
let must_exist = optional!

// Error union
func load_config() -> Config or (IoError | ParseError) {
    let content = try read_file("config.json")
    let config = try parse_json(content)
    return config                                   // Bare T — auto-wraps to success branch
}
```

**One family, one word per job.** `try` propagates the bad branch to the caller unchanged. The fallback handles it here — `??` for absence, `catch` for failure — and the right side is a value to carry on with, or any divergence (`return`, `break`, `continue`, `panic(…)`), so every exit is written where it happens. `catch`'s binder is mandatory: `e =>` to use the error, `_ =>` to drop it — a discarded error is always visible in the text. The glance rule: `try` means something leaves, `?` means something missing, `catch` means something failed.

| Form | Leaves? | The other branch |
|------|---------|------------------|
| `x ?? v` | no | is this value (an absence carried nothing) |
| `r catch e => f(e)` | no | is this value, computed from the error |
| `r catch _ => v` | no | is this value; the error is dropped, acknowledged |
| `try x` | **yes** | propagates the other branch |
| `x ?? return y` | **yes — and the line says so** | leaves the function with `y` |
| `x ?? break` / `?? continue` | **yes — and the line says so** | leaves the loop |
| `r catch e => return f(e)` | **yes — and the line says so** | exits with something built from the error |

```rask
let port = config.port ?? 8080                                 // nothing leaves
return dispatch(req) catch e => error_response(e)                 // handled at a boundary

let data = try read_file(path)                                 // propagates — leaves
let ms   = raw.parse() ?? return BadRequest("bad ms")
let dto  = json.decode(body) catch _ => return BadRequest("bad JSON")
let text = fs.read_text(p) catch e => return context("reading {p}", e)
```

The `?`-family stays absence-only: nothing with a `?` applies to a result, `?.` included — project with `try r.field`, where `try` attaches to the fallible step.

See [error-types.md](types/error-types.md), [optionals.md](types/optionals.md).

### Development Panics

```rask
func process(item: Item) -> Report {
    todo()                    // panics: "not yet implemented"
    todo("handle edge case")  // panics: "not yet implemented: handle edge case"
}

match direction {
    North => go_north(),
    South => go_south(),
    _ => unreachable()        // panics if reached
}
```

Both are `@noreturn`: they never come back, so an arm made of one needs no value. `todo()` marks unfinished code; `unreachable()` marks impossible branches.

---

## Concurrency Syntax

```rask
// A task's body is a block; its value is the task's result
let handle = spawn { compute() }
let result = try handle.join()
spawn { background_work() }.detach()
// The block runs once, so it may consume what it captures
spawn { conn.close() }.detach()
// An OS thread, a pool job
let t = Thread.spawn { work() }
let j = ThreadPool.spawn { crunch(x) }
// Joined in the block that spawned it, a task borrows instead of copying.
// With no pool, `requires_pool: false` runs it right here.
let h = ThreadPool.spawn(requires_pool: false) { total(left) }
let r = total(right)
let sum = try h.join() + r

// Channels
let (tx, rx) = Channel<Message>.buffered(100)
try tx.send(msg)
let msg = try rx.receive()

// Select
select {
    rx1 -> msg => process1(msg),
    rx2 -> msg => process2(msg),
    Timer.after(5.seconds) -> _ => handle_timeout(),
}!

// Shared state
let config = Shared.new(AppConfig())
let timeout = with config.read() as c { c.timeout }
with config.write() as c { c.timeout = 60.seconds }
```

See [concurrency/](concurrency/).

---

## Attributes

`@` prefix (familiar from Python decorators, Java annotations).

```rask
@layout(C)
struct CPoint {
    x: i32
    y: i32
}

@deprecated("use new_function instead")
func old_function() { ... }

@inline
func hot_path() { ... }

@no_alloc
func interrupt_handler() {
    // Compile error if any allocation occurs
    // Cannot: grow Vec, create string, use .clone() on heap types
}

func main() {
    // Program entry point — func main() is auto-detected
    // @entry available for non-main entry point names
}

test "addition" {
    assert 1 + 1 == 2
    assert x > 0, "x must be positive"   // optional message after comma
}

```

### Attribute Summary

| Attribute | Target | Effect |
|-----------|--------|--------|
| `@entry` | Function | Marks non-main function as entry point (optional) |
| `@inline` | Function | Inline at every call, whatever its size (not a recursive one) |
| `@no_alloc` | Function | Compile error on heap allocation |
| `@noreturn` | Function | Never comes back to its caller (`exit`, `panic`); declares no result type (`ctrl.flow/CF34`) |
| `@deprecated(msg)` | Any | Warn on use |
| `@layout(C)` | Struct | C-compatible memory layout |
| `@packed` | Struct | Remove padding |
| `@align(N)` | Struct, field of a `@layout(C)` struct | Minimum N-byte alignment |
| `@binary` | Struct | Wire format with bit-level fields |
| `@copies` | Struct, Enum with payloads | Values copy implicitly (≤16 bytes, all fields plain data) |
| `@resource` | Struct | Must consume, cannot copy or drop |
| `@no_encode` | Struct | Prevent auto-derive of `Encode` (`std.encoding/E16`) |
| `@no_decode` | Struct | Prevent auto-derive of `Decode` (`std.encoding/E16`) |
| `@tag("field")` | Enum | Internally tagged serialization (`std.encoding/E24`) |
| `@rename("name")` | Field, Variant | Override serialized name (`std.encoding/E18`) |
| `@no_serialize` | Field | Exclude from the wire form, both directions (`std.encoding/E19`) |
| `@default(expr)` | Field | Default value when field missing during decode (`std.encoding/E20`) |

On a field, attributes come before `public`: `@align(16) public payload: u64`.

### Comptime Field Access

Access a struct field by comptime-known string. Resolves at compile time to a direct field access (`ctrl.comptime/CT49`):

```rask
value.(field.name)              // inside comptime for over reflect.fields<T>()
value.("x")                     // string literal
```

---

## Modules and Imports

```rask
// File: math/vector.rk
public struct Vec3 {
    public x: f32
    public y: f32
    public z: f32
}

// File: main.rk
import math.vector.Vec3
import math.vector.*           // Import all public items
import math.vector.Vec3 as V3  // Alias

// Visibility
public struct Public { ... }      // Visible to dependents
struct PackagePrivate { ... }  // Default, package only
```

---

## Comparison Examples

### HTTP Handler

**Go:**
```go
func handler(w http.ResponseWriter, r *http.Request) {
    body, err := io.ReadAll(r.Body)
    if err != nil {
        http.Error(w, err.Error(), 500)
        return
    }

    var req Request
    err = json.Unmarshal(body, &req)
    if err != nil {
        http.Error(w, err.Error(), 400)
        return
    }

    result, err := process(req)
    if err != nil {
        http.Error(w, err.Error(), 500)
        return
    }

    json.NewEncoder(w).Encode(result)
}
```

**Rask:**
```rask
func handler(w: ResponseWriter, r: Request) -> void or HttpError {
    let body = try r.body.read_bytes()
    let req = try json.decode<Request>(body)
    let result = try process(req)
    return w.write_json(result)
}
```

**Noise comparison:**
- Go: 20 lines, ~40% error handling
- Rask: 5 lines, error handling is `try`

### File Processing

**Python:**
```python
def process_file(path):
    with open(path) as f:
        content = f.read()
    return transform(content)
```

**Rask:**
```rask
func process_file(path: string) -> Data or IoError {
    mut file = try File.open(path)
    ensure file.close()
    let content = try file.read_text()
    return transform(content)
}
```

Similar structure, explicit error handling and resource cleanup.

### Iteration

**Python:**
```python
active_users = [u for u in users if u.active]
names = [u.name for u in active_users]
```

**Rask:**
```rask
let active_users = users.filter(|u| u.active).to_vec()
let names = active_users.map(|u| u.name).to_vec()
```

---

## Verified Examples

<!-- test: run | Hello, World -->
```rask
func greet(name: string) {
    println("Hello, {name}")
}

func main() {
    greet("World")
}
```

<!-- test: run | positive -->
```rask
let x = 5
if x > 0 {
    println("positive")
} else {
    println("non-positive")
}
```

<!-- test: run | 0\n1\n2 -->
```rask
for i in 0..3 {
    println("{i}")
}
```

<!-- test: run | two -->
```rask
let n = 2
match n {
    1 => println("one"),
    2 => println("two"),
    _ => println("other"),
}
```

<!-- test: run | 6 -->
```rask
func main() {
    mut v = Vec.new()
    v.push(1)
    v.push(2)
    v.push(3)
    mut sum = 0
    for i in 0..v.len() {
        sum += v[i]
    }
    println("{sum}")
}
```

---

## Summary

| Feature | Rask Syntax | Notes |
|---------|-------------|-------|
| Statement separator | Newline | `;` optional for multiple per line |
| Blocks | `{ }` | Every body, one line or several |
| Types | `: Type` | Inference reduces annotations |
| Functions | `func name(params) -> Type` | Familiar |
| Permanent binding | `let x = ...` | Cannot reassign (value still mutable) |
| Rebindable | `mut x = ...` | Can reassign |
| Mutable | `mutate param` | Explicit mutable borrow |
| Ownership | `take param` | Explicit when consuming |
| Optional | `T?` | Sugar for `T or none`; bare value + `none` literal, no `Some`/`None` |
| Error union | `T or E` | No `Ok`/`Err` — bare T auto-wraps at return; E is its own type |
| Error prop | `try expr` | Prefix keyword |
| Other branch | `x ?? v` (absent) / `r catch e => f(e)` (failed) | Right side is a value or a written-out exit; `catch` always binds — `e =>` or `_ =>` |
| Match | `match x { ... }` | Expression with `=>` arms |
| Pattern condition | `if x is Pattern` | Non-exhaustive, binds `v` |
| Guard extraction | `let P(v) = x else { }` | A pattern that can miss; binds for the rest of the block. Optionals and results use `??` and `catch` |
| Loops | `for x in xs { ... }` | Always braced, like every body |
| Loop value | `break expr` | Exit loop with value |
| Attributes | `@name` | Familiar from Python/Java |
| Omitted types | `func f(x) { x + 1 }` | Private functions only; see [gradual constraints](types/gradual-constraints.md) |
| Generics | Implicit single letters (`T`, `U`); explicit `<Name>` otherwise | `where` for constraints |
| Closures | `\|x\| expr`, `\|take x: T\| expr` | Rust-style pipes; parameters take modes like a function's |
| Named args | `name: value` | Any order, optional (IDE ghosts) |
| Default args | `param = value` | Constants only, after required |
| Interpolation | `"{x}"` | In `"…"` and `"""…"""`; `\{` for a literal brace; raw `r"…"` is text as written |
| Comments | `//` and `/* */` | Standard |

The syntax is immediately readable for Python, Rust, or Go devs, with minimal ceremony and visible ownership semantics.
