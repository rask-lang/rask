# Rask Language Card

The whole language, compressed and normative. This is the reference that travels with a prompt when a model writes Rask, and the lookup page when a human forgets a rule. Every claim matches the specs; citations like `mem.borrowing/W2` point at the deep file (see [specs/CONVENTIONS.md](specs/CONVENTIONS.md)). If this card and a spec disagree, the spec wins — file the discrepancy.

Rask is a compiled systems language: value semantics, single ownership, no GC, no lifetime annotations, no function coloring. Safety mechanisms are visible in source (`with`, `mutate`, `take`, `ensure`) and failures are compile errors or deterministic panics — never UB. A safe program can't leak memory, by design; `tests/leak_gate.sh` holds the implementation to it. Direction: [NORTH_STAR.md](NORTH_STAR.md).

## Syntax core

<!-- test: parse -->
```rask
func add(a: i32, b: i32) -> i32 {
    return a + b             // functions need explicit return
}

func main() {
    let x = 42               // permanent binding, deep: no reassign, no mutation through it
    mut counter = 0          // rebindable binding (never "let mut" — one keyword each)
    counter = counter + 1

    let sign = if x > 0 { "+" } else { "-" }    // `if` is an expression; bodies are always braced
    let label = match x {
        0 => "zero",
        n if n > 0 => "positive",         // guard arms use => like all arms
        _ => "negative",
    }
}
```

- Newlines terminate statements; `;` only for multiple per line. Every `if`, `else`, loop and function body is braced, even a one-liner: `if x > 0 { return x }`. `:` means a type or a label, nothing else.
- Brackets: `( )` holds values, `[ ]` lists and indexes, `{ }` code and declaration bodies. A struct is built like a call, by field name in any order: `Point(x: 1.0, y: 2.0)`, `Point(y: 2.0, x)` (bare `x` is `x: x`), `Point(y: 0.0, ..p)`. A pattern reads the same way: `let Point(x, y) = p`, and `Point(x as px, y)` binds field `x` as `px`.
- Inside `( )` and `[ ]` a newline separates items, so a list written one per line needs no commas. A line can't start with `-` or `*` to continue the one above; end the line with the operator instead.
- Blocks in expression context produce their last expression; functions always `return` (`ctrl.flow`).
- Static access uses `.`: `Token.Plus`, `Point.origin()`, `Vec.new()` — there is no `::`.
- Loops: `for x in xs`, `for i in 0..n` (half-open) / `0..=n` (inclusive), `while cond`, `loop` (only `loop` supports `break value`). Labels: `outer: loop { break outer }`.
- Comments `//`. String interpolation `"{x}"`, debug format `"{x:debug}"`.
- `void` is the unit type (not `()`); `none` is the absent value.

## Ownership and values

Everything is a value with exactly one owner (`mem.ownership`). Numbers, `bool`, `char`, `string`, `bytes`, `Link<T>` and payload-free enums copy on assignment. A struct or enum copies only when declared `@copies`, which it may be when it holds plain data of 16 bytes at most. Everything else **moves**, tuples and fixed arrays included, and the source binding becomes invalid.

<!-- test: parse -->
```rask
let names = Vec.from(["a", "b"])
let other = names            // moves — names is now invalid
let backup = other.clone()   // explicit copy; allocation is visible

func show(v: Vec<i32>) { }         // borrow (default): read-only, caller keeps it
func grow(mutate v: Vec<i32>) { }  // exclusive mutable access, caller keeps it
func eat(take v: Vec<i32>) { }     // ownership transfer
eat(v)                             // `v` is gone after this — the next use is an error
```

- `string` is Copy (16 bytes, immutable, refcounted) — pass it freely, never `.clone()` it.
- A `Link<T>` is one word and Copy — pushing one into a `Vec` leaves you holding it. Explicit `.clone()` for everything that moves is deliberate design; don't work around it (`mem.value-semantics`).
- `@copies` goes on the line before `struct`/`enum`. With it, `struct Point { x: i32, y: i32 }` copies; without it, `Point` moves. `T?` copies when `T` does.
- `discard x` drops early and invalidates the binding.

## Borrowing and access

No references can be stored in structs, returned, or sent cross-task — this is the keystone rule; it's why there are no lifetimes (`mem.borrowing`). What you get instead depends on one question: **can the source change size?**

- **Fixed layout** (struct fields, arrays): views last until their last use.
- **Growable** (Vec, Map, string): access is per-expression, or a `with` block for multiple statements.

<!-- test: parse -->
```rask
let hp = units[i].health           // Copy types: copy out
units[i].health -= damage          // in-place expression access
let e = units[i]                   // ERROR if element isn't Copy — use with or .clone()

with units[i] as entity {          // multi-statement access; writes back at block exit
    entity.health -= damage
    if entity.health <= 0 { entity.status = Status.Dead }
    try log_hit(entity.id)         // return/try/break/continue work — real block, not a closure
}
with units[i] as e { e.health -= 10 } // one-liner form
```

- Inside `with` on Vec/Map: no structural mutation (push/insert/remove/clear) — compile error (`mem.borrowing/W2`). A rack needs no `with` at all: a link is already a stable name for a node, so you hold it directly.
- Aliasing: many readers XOR one mutator, per field — disjoint fields of the same struct can be borrowed simultaneously (F2).
- `s[i..j]`, `trim()` and the pieces `split`/`lines` yield are slices (`@temporary`): they live for one expression. `let t = line.trim()` is refused; `line.trim().to_string()` copies, `.view()` shares. A slice is a method receiver, not a `string` argument.
- All checks are function-local. Errors point at the function you're editing.

## Racks and links

Graphs, trees, entity systems — anything that needs stored identity — live in a
`Rack<T>`. A `Link<T>` names one node, and it is the one reference in Rask you
may put in a struct field (`mem.racks`).

Deleting a node sets every `Link<T>?` field pointing at it to `none` *before*
the delete returns. So a link to a dead node can't be observed, and following a
live one is a pointer hop — no lookup, no generation check, no cleanup to
remember.

<!-- test: compile -->
```rask
import memory.Rack
import memory.Link

struct Entity {
    name: string
    health: i32
    damage: i32
    target: Link<Entity>?      // a stored reference — links are the exception
}

func combat_round(mutate world: Rack<Entity>) {
    for e in world.nodes() {
        if e.target? as t {    // `?`-test binds; there's no flow typing
            t.health -= e.damage
        }
    }
}

func fight() {
    mut world = Rack<Entity>.new()
    let a = world.insert(Entity(name: "A", health: 100, damage: 7, target: none))
    let b = world.insert(Entity(name: "B", health: 100, damage: 5, target: none))
    a.target = b
    b.target = a

    combat_round(mutate world)
    world.delete(b)            // a.target is `none` now, set by the delete
}
```

Permission to write a node travels with the link, not with the rack — so
nothing has to be threaded through, and there is no context clause here:

<!-- test: compile -->
```rask
import memory.Rack
import memory.Link

struct Player { name: string, health: i32 }

func heal(mutate p: Link<Player>, n: i32) {   // `p: Link<Player>` is read-only
    p.health += n
}

func tend(mutate roster: Rack<Player>) {
    let first = roster.insert(Player(name: "Ada", health: 10))
    heal(mutate first, 5)                     // the caller marks it too
    for p in roster.nodes() { p.health += 1 } // writing through the rack directly
}
```

- A link a *caller* owns travels freely. One into a rack this body declared can't be returned or stored anywhere longer-lived (RK6).
- Edges are `Link<T>?` for now. A required edge is rejected — delete would have no `none` to write (RK7).
- A function that deletes nodes its caller didn't hand it says `deleting`, and the call revokes the caller's links into that rack (RK9).
- `Pool<T>` + `Handle<T>` did this job before and is deleted (rask-lang/rask#908). Same job, one extra indirection and a staleness check you had to remember.

## Collections and iteration

`Vec<T>`, `Map<K,V>` and `Set<T>` (`std.collections`). Growth ops (`push`, `insert`) **panic** on allocation failure; `try_push`/`try_insert` return the rejected value for OOM-aware code. `Set` is `insert`/`contains`/`remove`/`len`/`is_empty`/`clear`/`to_vec`, where `insert` and `remove` answer `bool` — whether the set changed. **Map iteration order is unspecified and seeded per process — never depend on it**; sort explicitly (`determinism/D7`).

There are no stored iterator objects. Collection methods return `Sequence<T>` — a push-based protocol where the source drives the loop and hands you each item (`type.sequence`). A chain is lazy: building it runs nothing, and the work happens at the terminal in a single pass.

**There is no `collect()`** — the terminal says what it builds: `to_vec()`, `to_map()` for a sequence of pairs, `join(sep)` for a string (`type.sequence/SEQ31`):

<!-- test: parse -->
```rask
let active = users.filter(|u| u.active).map(|u| u.name).to_vec()

for x in vec { }               // borrowed elements
for mutate x in vec { }        // in-place mutation
for n in rack.nodes() { }      // racks yield links; write through them directly
```

A chain can be split across statements inside one block — `let s = v.filter(p)` is fine, and `s.to_vec()` later in the same block is fine. What it can't do is outlive what it borrows: a sequence over `v` can't be returned, stored in a struct, or sent to another task (`type.sequence/SEQ26`), exactly like any closure that captures a borrow.

**Lazy, not resumable.** There is no `next()`, no `peek`, no `zip`. A push source keeps its position on the call stack, so it can't hand one back or hold two at once — anything needing that uses indices (`type.sequence/SEQ38`, `SEQ39`).

## Strings

`string`: UTF-8, immutable, refcounted, Copy (`std.strings`). Interpolation is the one way to combine strings — no `+`, no concat function. `StringBuilder` for loops (`push`, `push_char`, zero-copy `build()`), `join` for lists.

`bytes`: the same value without the UTF-8 rule (`std.bytes`). Literal `x"89 50 4E 47"`. Fill a `Vec<u8>`, then `v.freeze()` (no copy); `b.to_vec()` gives the bytes back as a `Vec<u8>`, reusing the buffer when nothing else holds it. `s.as_bytes()` is free; `string.from_utf8(b)` checks and shares. `b[i]` is a `u8`; `b[i..j]` slices like a string (`.view()` shares, `.to_bytes()` copies). Not Displayable: print with `{b:debug}`. `bits.BinaryReader.new(b)` reads it.

## Method surface

The names below are the ones that exist. Guessing from Rust or Python is the
most common way to lose a first attempt here — `to_lower`, `collect`, `find` on
a string and `entries` on a map look right and aren't.

**`string`** — `len` `is_empty` `contains` `starts_with` `ends_with` `trim`
`trim_start` `trim_end` `to_uppercase` `to_lowercase` `replace` (`limit:` n)
`repeat` `reverse` `is_ascii` · `s[i..j]`, not `substring`
`split` `split_whitespace` `lines` `chars` `char_indices` `bytes`
`parse<T>` (`"42".parse<i32>()`, not `parse_int`)
`index_of` / `last_index_of` (→ `usize?`, not a plain index) · `char_at` (→ `char?`) · `as_bytes`

**`bytes`** — `len` `is_empty` `starts_with` `ends_with` `contains` `index_of`
`hash` `to_vec` `view`; `Vec<u8>.freeze()`

**`Vec<T>`** — `push` `pop` `len` `is_empty` `get` `first` `last` `contains`
`insert` `remove` `clear` `reverse` `swap` `sort` `sort_by` `chunks` `clone`
`join`

**`Map<K,V>`** — `insert` `get` `remove` `keys` `values` `len` `is_empty`
`clear` `clone`, and **`contains`** for presence, not `contains_key`. `m[k] = v` inserts or replaces; `m[k]` reads and
panics when the key is absent, so test with `contains` or use `get`.

**Sequence adapters** (straight off a collection, or a `string` splitter) — `map` `filter`
`take` `skip` `take_while` `skip_while` `chain` `enumerate` `flatten`
`flat_map`. No `zip` (needs two positions), no `sort` (sorting a lazy chain
means buffering it — `to_vec()` then `sort()`), and it's `take`, not `limit`.
**Terminals** — `to_vec` `to_map` `join` `fold` `reduce` `sum` `product`
`count` `min` `max` `min_by` `max_by` `min_by_key` `max_by_key` `any` `all`
`find` `for_each`. A chain ends in one of these or in a `for` loop.
A string splitter yields slices of the string, which can't be kept as they are:
`s.split(",").to_strings()` copies them into a `Vec<string>`, and `to_vec()`
there is an error.

There is no `.iter()`: a collection is its own chain head, so `v.map(f)`
starts a lazy sequence over `v` and `v.map(f).to_vec()` builds the Vec
(`type.sequence/SEQ48`). The chain allocates once, at the terminal
(`type.sequence/SEQ41`).

`.len()` answers `usize` everywhere, and so do indices. `usize` widens to
`u64` on its own; `u64` to `usize`, and either to `i64`, is `.to<…>()!`, or
keep the count unsigned.

## Types

<!-- test: parse -->
```rask
struct Point { x: f64, y: f64 }              // value type; fields package-visible by default
struct User {
    public name: string                      // exported
    email: string                            // package-visible (default)
    private hash: u64                        // extend blocks only
    retries: i32 = 3                         // declared field default
}
let u = User(name: "bo", email: "e", hash: h())   // retries filled from default
// All fields defaulted → `Config()` is the empty construction. There is NO Default interface.

extend Point {                               // methods live in extend blocks
    func length(self) -> f64 { return (self.x * self.x + self.y * self.y).sqrt() }
    func scale(mutate self, k: f64) { self.x *= k; self.y *= k }
    func origin() -> Point { return Point(x: 0.0, y: 0.0) }   // static: Point.origin()
}

enum Shape {                                 // tagged union; exhaustive match required
    Circle(radius: f64)
    Rect(width: f64, height: f64)
    Dot
}

type UserId = u64                            // NOMINAL — a distinct type, not an alias
type TaskId = u64 implements Equal, Hashable     // …and it inherits no interfaces; opt in with `implements`
type alias Bytes = Vec<u8>                   // transparent alias
```

- Tuples: `(a, b)`, arity ≥ 2. Unions `A | B` appear only in error position.
- Conversions: `as` is lossless only — including int→float, so `i64 as f32` is an error. Anything that can lose something names a policy: `x.to<u8>()!` (the common one — exact or it fails, `!` panics), `x.wrap<u8>()` (low bits), `x.clamp<u8>()` (pin to range) — both integers-only — and `x.round<T>()`. `to` yields `T or ConvertError`, so `try` and `catch` work on it too. Float→int is `to` (no fraction allowed), `round`, `floor` and `ceil` — all fallible, no toward-zero mode (`type.primitives`).
- Integer overflow **panics in all builds**. Opt out per-value with `Wrapping<T>`/`Saturating<T>` from `num` (`type.integer-overflow`).
- Floats are not Hashable/Comparable — structs containing `f64` can't be Map keys or `sort()`ed without a custom conformance (HA4/CO4).

## Optionals and errors

`T?` is sugar for `T or none`; `T or E` is the builtin result sum. **There are no `Ok`/`Err`/`Some`/`None` wrappers anywhere.** Branches are picked by type (`type.errors`, `type.optionals`).

<!-- test: parse -->
```rask
import fs
import io.IoError

func find(id: i32) -> User? {
    if id == 0 { return none }
    return load(id)                          // bare value widens for optionals
}

func read_config(path: string) -> Config or (IoError | ParseError) {
    let text = try fs.read_text(path)     // try: extract or propagate (prefix, not `?` suffix)
    return try parse(text)                   // error unions compose with |
}
```

Operator surface — three words, three jobs: `try` means something **leaves**, a `?` means something is **missing**, `catch` means something **failed**:

| Form | Meaning |
|---|---|
| `x?` | `bool` — present test on an optional. A plain boolean; touching the payload is the bind below |
| `x? as v` | test and bind `v` — works on any scrutinee, no restrictions |
| `x?.field` | optional chain — projects when present, `none` otherwise. Optionals only |
| `x ?? <expr>` | **absence fallback:** the payload, or the right side — a value, or any written-out exit (`?? return E`, `?? break`) |
| `r catch e => <expr>` | **failure fallback:** the payload, or the body with the error bound — a value, or a written-out exit |
| `r catch _ => <expr>` | same, dropping the error *visibly*. There is no bare-value `catch` — an error never dies silently |
| `try x` | **leaves:** propagate the bad branch to the caller (error widened, or `none` in a `T?` fn) |
| `try f() ?? <expr>` | the flat-shape composite (`T? or E` callee): error up, absence here |
| `r!` / `r! "msg"` | extract or panic |
| `if r is IoError as e { }` | error-side type test and bind |
| `let Circle(r) = s else { return }` | pattern guard: a pattern that can miss, and the way out when it does |

**Every exit is written where it happens.** Bare `try` leaves to the caller — one keyword, one meaning. Everything else that leaves does so with a visible `return`/`break`/`continue`/`panic` on the fallback's right side. And a *discarded error* is always visible too: `catch _ =>` is the loud, greppable spelling of "an error dies here" — the fallbacks are split per shape precisely because dropping a `none` loses nothing while dropping an `E` loses information.

The error-conversion rules — widening into a union, wrapping into a boundary enum, boxing into `any Error` — are attached to `try`, so bare `try r` does work no other form does. `try` also places itself in a postfix chain: `try read_file(p).len()` needs no parens (`type.errors/ER16a`).

**The line shows which shape.** Nothing with a `?` applies to a result — no `r?` test, no `r ?? v`, no `r?.field` chain; failures use `catch`, tests use `is`, and projection is `try r.field` (`try` attaches to the fallible step). `catch` never appears on an optional — absence has nothing to catch. `try`, `!` and `match` work on both.

- Auto-wrap for `T or E` fires **only at `return`**; optionals widen at any position (ER9–ER11).
- Every error type satisfies `Error` (`func message(self) -> string`) — **auto-derived for enums**, overridable. Primitives can't be error types; `void or string` is illegal. `SysError` covers rare platform failures.
- Errors are for what callers can handle; panics are for bugs (bounds, overflow, stale handles). Panics kill the task, run `ensure` blocks, and are deterministic (`ctrl.panic`).

## Interfaces and generics

Conformance is **nominal — declared, not shape-matched** (`type.generics/G1`):

<!-- test: parse -->
```rask
interface Comparable { func compare(self, other: Self) -> Ordering }

Score implements Comparable {
    func compare(self, other: Score) -> Ordering { return self.value.compare(other.value) }
}
Ring<T> implements Countable {}             // one interface per block; empty block = methods already exist
Ring<T> implements Sizable {}
public Point implements Displayable { }     // public conformance is declared, never inferred

duck interface Sketchy { func poke(self) }       // opt-in shape-matching — prototyping only;
                                             // harden by deleting `duck` + accepting generated declarations
```

- Auto-derived (no declaration needed): **Equal, Hashable, Comparable, Cloneable** for eligible field types, `Debug` for all types, `Encode`/`Decode` markers (a type that protects an invariant makes its field `private`, which is never read from the wire, and writes its `decode`, `T implements Decode { func decode(raw: u16) -> T or MyError { … } }`, which json, csv and claims call wherever `T` appears, `std.encoding/E13a`, E12b). A type with its own `decode` also needs its `encode`, `T implements Encode { func encode(self) -> u16 { return self.value } }`, or `@no_encode`; an empty `Encode` block doesn't do (E12d, E12e), `Error` for enums. Structs and enums only — a nominal newtype (`type TaskId = u64`) inherits nothing from what it wraps and opts in with `implements …` (`type.aliases/T10`, T11). Overriding `Equal` cancels auto-derived `Hashable`/`Comparable` — redeclare them consistently (OC1).
- Method-name collision between two conformances: compile error; put the second conformance on a nominal type of its own, `type Loud = Doc` (MN3). Not an orphan rule: who owns the type never matters.
- Generics monomorphize (`func max<T: Comparable>(a: T, b: T) -> T`). Public functions declare bounds; private functions may omit types and bounds entirely — inferred from the body, still fully static (`type.gradual`). Error unions infer too: `-> Config or _`.
- Operators are authored sugar on concrete types: `a + b` calls `a.add(b)` — write the method, get the operator. Arithmetic operators require Copy types (no allocating `+`); `+=` has no such limit. Generic operator use goes through nominal bounds (OP1). There is no `From`/`Into` — `try` widens error unions structurally, and there's one string type.
- Runtime polymorphism: `any Interface` boxes the value (heap allocation + vtable). Conversion is always explicit — `button as any Widget` — including in collections and arguments (TR5). Methods returning `Self` or generic methods can't be called through `any`.

## Resources and cleanup

`@resource` types are linear: must be consumed exactly once — the compiler rejects a path where a file might not close (`mem.resource-types`, `mem.linear`). A `Vec`, `Map` or `Rack` holding them is owed too: commit it with `ensure files.consume(|take f| f.close())` and drain with `while files.pop()? as f { try f.close() }`. Methods that would drop or copy an element (`clear`, `get`, a rack's `delete`) aren't available on it. A handle several things use lives in a rack and they hold its link: `rack.take(link)` hands the value back and sets every link to it to `none` (`mem.racks/RK22`).

`@local` on a struct or enum keeps its values on the task that made them: moving one into a `spawn` is a compile error (`mem.resources/RL1`). It's for C handles that share state behind them, like a statement and its connection.

<!-- test: parse -->
```rask
func process(path: string) -> Data or Error {
    mut file = try fs.open(path)
    ensure file.close()                 // runs on every exit: return, try, panic. LIFO order.
    let text = try file.read_text()
    return parse(text)
}

let tx = try db.begin()
ensure tx.rollback()                    // safety net
try tx.insert(a)
tx.commit()                             // consuming tx cancels the ensure
```

Consumption must be statically definite at every exit — consuming in one branch and merging is a compile error; restructure so the consuming branch exits (`ctrl.ensure/C3–C5`). Channel send counts as consumption.

## Concurrency

Uncolored: no `async`/`await`; I/O pauses the task automatically. Runtimes are opt-in blocks, typically in `main` (`conc.async`):

<!-- test: parse -->
```rask
import net

func main() -> void or Error {
    using Multitasking {                          // green-task runtime; block drains on exit
        let listener = try net.tcp_listen("0.0.0.0:8080")
        ensure listener.close()
        loop {
            let conn = try listener.accept()
            spawn { handle(conn) }.detach()  // handles MUST be joined or detached
        }
    }
}
```

- `spawn {}` → green task (needs `using Multitasking`); `ThreadPool.spawn` → CPU work (needs `using ThreadPool`; combine: `using Multitasking, ThreadPool`); `Thread.spawn {}` → OS thread.
- A spawned closure carries what it captured: the task outlives the block that made it, so captures move in rather than borrow, and the outer name is gone. Nothing to write — the compiler works it out. Two tasks that both need the same `Shared` each get a `.clone()` of it.
- Every spawn form returns `Handle<T>`. `h.join()` → `T or JoinError` (`JoinError.Panicked(msg)` is the only failure); `h.cancel()` raises the flag the body polls with `cancelled()` and returns what the body returned; `Handles<T>` holds a run-time count (`add`, `join_all`, `detach`); dropping a handle unconsumed is a compile error.
- Channels transfer ownership: `mut (tx, rx) = Channel<Msg>.buffered(100)`; `try tx.send(m)`, `rx.receive()` (not `recv`), non-blocking `try_send`/`try_receive`.
- `select { rx1 -> v => handle(v), tx <- msg => sent(), _ => fallback() }` — random among ready arms; `select_priority` for ordered; `Timer.after(d)` for timeouts. Without a `_` arm it waits and gives `T or SelectError` (`Closed`: every channel closed, `Cancelled`: task cancelled), so write `select { … }!` when neither should happen.
- Shared state crosses tasks only through a `Shared` — there is no shared mutable memory otherwise. One type, with the synchronisation as a strategy (`mem.shared-rack-heap/BX1`): `Shared<T>` is readers-XOR-writer (the default, built with `Shared.new`), `Shared<T, Mutex>` a plain lock (`Shared.mutex`), `Shared<T, Local>` no lock at all (`Shared.local`). `Cell<T>` and `Mutex<T>` are not types.
- Access is scoped, never a guard you can store: `config.read().timeout` and `queue.write().push(x)` inline, `with config.write() as c { … }` for several statements, `get`/`set` for a Copy value. `return`, `try`, `break` and `continue` all work through a `with` block, which is why it's a block and not a closure. `Atomic*` for counters and flags. Locks release at expression or block end; they cannot leak out.
- Closures capture by value at field granularity; a closure capturing borrowed data can't leave its scope.

## Comptime

Two stages, syntactically marked (`ctrl.comptime`). Comptime code computes constants and decides what runtime code exists; any *pure* function is callable at comptime — no marking needed (CT6).

<!-- test: parse -->
```rask
const PRIMES = comptime {
    mut v = Vec.new()
    for n in 2..100 { if is_prime(n) { v.push(n) } }
    v                                             // the table is built into the program
}

func encode<T: Encode>(value: T, mutate w: Writer) -> void or Error {
    comptime for field in reflect.fields<T>() {   // unrolls per field at compile time
        comptime if field.serialized {
            try w.write_key(field.serial_name)
            try encode(value.(field.name), mutate w)  // body is runtime code (residue)
        }
    }
}
```

No I/O (`@embed_file` excepted), no racks/concurrency/`any Interface` at comptime. `comptime if cfg.os == "linux"` for conditional compilation — discarded branches are only syntax-checked. Serialization is built on this plus `@rename`/`@no_serialize`/`@default` field annotations (`std.encoding`) — there are no macros. Auto-derive covers every non-`private` field; `private` means off the wire.

## Modules, build, unsafe

- Package = directory; all files in it share visibility. Default is package-visible; `public` exports; `private` (fields/methods) restricts to `extend` blocks. Struct with any private field → construct via factory function.
- `import http` then `http.get(...)` — qualified by default; `import mylib.{Parser, Lexer}` for unqualified names.
- **Nothing comes pre-imported.** Only primitives, `string`, `Vec`, `Map`, `Set`, `Error`, `Channel` and `none` are in scope on their own. Everything else in the stdlib needs asking for: `import string.StringBuilder`, `import sync.{Shared, Mutex}`, `import memory.{Rack, Link, Heap}`, `import fs.File`, `import time.Duration`, `import thread.Thread`. There is no prelude — a name you didn't import is a name the compiler leaves free for you to declare yourself.
- `rask.toml` declares the package (deps, features, profiles), checked against a versioned schema; an optional `build.rk` holds a `func build(ctx)` script. Capabilities (fs/net/ffi) are inferred from imports and gated by `allow = [...]` on the dependency (`struct.build`, `struct.manifest`).
- C interop and raw pointers live in `unsafe` blocks only (`mem.unsafe`). Cross-platform: `comptime if cfg.os`.
- Testing: `test "name" { assert x == y }` blocks; `rask test`.

## Common mistakes (especially if you know Rust)

1. **`type X = Y` creates a distinct nominal type.** For a transparent alias write `type alias X = Y` — the opposite of Rust/TypeScript.
2. **No `Ok`/`Err`/`Some`/`None`.** Return bare values or the error value. On results: handle with `catch`, test with `is` (`IoError as e`), never `is Ok` — and never `r?`; `?` is absence-only and doesn't apply to results.
3. **Bindings are `let`/`mut`** — never `let mut`. `mut`, not `let`, is the rebindable one; `const` exists only at module level.
4. **`try` is a prefix keyword**, not a `?` suffix: `let x = try f()`. The `?` suffix means absence, on optionals only — and **`?`-tests don't narrow; there is no flow typing.** `if x? { use(x) }` doesn't unwrap `x`; Kotlin/TypeScript smart-cast instincts fail here. Bind instead (`if x? as v { use(v) }`) or exit with the fallback (`let v = x ?? return`).
5. **Methods live in `extend Point { }` blocks**, not in the struct body; interface conformance is `Point implements Interface { }` — and it's required (nominal), methods matching by shape is not enough.
6. **Boxing is explicit**: `render(button as any Widget)` — no implicit conversion to `any Interface`, even when the target type is known.
7. **No `&`, `&mut`, lifetimes, or storable references.** Pass values (borrow is the default mode); store a `Link<T>` into a rack, an index, or a `Span` instead of a reference; use `with` for multi-statement element access.
8. **Explicit `return` in functions.** Only block *expressions* (if/match arms, `with`) use last-expression value.
9. **No string `+` or concat** — interpolation `"{a}{b}"`, `StringBuilder`, or `join`. Strings are Copy: never `.clone()` a string, never try to mutate one.
10. **`.clone()` on collections/large types is required and intentional** — don't add reference workarounds; the visible cost is the design.
11. **`|` has three meanings**: closure params `|x| x + 1`, error unions `IoError | ParseError` (error position only), bitwise-or. Match alternatives also use `|`.
12. **Map iteration order is seeded-random** — sort before iterating if order matters. `push`/`insert` panic on OOM; `try_push` for fallible.
13. **Static paths use `.`**: `Shape.Circle(2.0)`, `Vec.new()`, `Token.Plus` — never `::`.
14. **`void` and `none`**, not `()` and `null`: `func f() -> void or Error`, `return none`. A raw pointer that may be absent is `*T?`, and its absence is `none` too.
15. **Struct literals use parens, not braces**: `Point(x: 1.0, y: 2.0)`, never `Point { x: 1.0, y: 2.0 }`. Fields go by name, so `Point(1.0, 2.0)` is an error; only functions, positional variants and newtypes take values by position.
16. **There is no prelude.** Rust hands you `Vec`, `String` and `Option` for free; Rask hands you primitives, `string`, `Vec`, `Map`, `Set`, `Error`, `Channel` and `none`, and nothing else. `StringBuilder`, `Shared`, `Mutex`, `Rack`, `Link`, `File`, `Duration`, `Thread` all need an `import` line. Reaching for one without it is the single easiest way to not compile.

## Spec vs compiler (temporary)

`Error` is auto-derived for enums a signature names as an error type — the `E`
of a `T or E` return. That covers how error types are written, but it is
narrower than ER6, which says every enum. An enum reached as an error only
through inference (a private function with no declared error type, or `or _`)
still needs a hand-written `message()`.

`Timer.after` and `Timer.interval` are declared but have no native entry point,
so a program using either fails at codegen with "Function not found" (#1066).
`os.Command` is in the same state. An `Atomic*` can't be reached from more than
one task yet — `spawn` needs `own`, which moves it, and there's no way to hand a
second task its own handle (#1068), so use `Shared<i64>` for a counter until
that lands.

The spec is normative; the compiler lags it in places. Nominal conformance is now enforced (#283 landed). Still lagging: implicit `any Interface` coercion is still accepted (#284), seeded Map order (#285), and some codegen paths fail on valid programs (see the open codegen issues). Write to the spec; don't infer rules from what today's binary accepts.
