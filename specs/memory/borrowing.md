<!-- id: mem.borrowing -->
<!-- status: decided -->
<!-- summary: Views of fields and elements last until their last use; a growable source can't free a viewed element; `with` for writes -->
<!-- depends: memory/ownership.md, memory/value-semantics.md -->
<!-- implemented-by: compiler/crates/rask-mir/, compiler/crates/rask-interp/ -->

# Borrowing

A view into `point.x` can't go stale — struct fields sit at fixed offsets. But `vec[i]` points into a heap buffer that any `push` could reallocate, invalidating every reference into it. That difference determines how long you can hold a view.

**Fixed-layout sources** (struct fields, arrays) can't resize. A view lasts until its last use.

**Growable sources** (Vec, Map) own heap buffers that can reallocate. A `let` of an element is still a view until its last use, because it holds the element itself and not its address: a `push` that moves the buffer leaves it reading the same element. What a view can't survive is the element being freed or changed under it. The compiler doesn't tell one index from another, so while the view lives the collection's elements aren't written at all: no `remove`, `clear`, `replace`, assignment into an element, `for mutate` or `with` write. A `Map` can't `insert` either, because inserting a key that's already there frees its old value. Writes go through inline access or `with`, after the view's last use.

**A rack is neither.** `Rack<T>` never moves a node, so a `Link<T>` is a reference you keep and follow — it is not an access mode at all, and nothing below applies to it. That's what the type is for: see [racks.md](racks.md).

`string` is immutable and Copy (16 bytes, refcounted). String slices (`s[i..j]`) are temporary views — they can't be stored because the slice would dangle if the source string's refcount drops to zero. To store a substring, convert it: `.view()` for a zero-copy `StringView` that holds a refcount on the source buffer, or `.to_string()` for an independent copy. See `std.strings/S2`, `std.strings/V1`.

| Rule | Source | Access model | Why |
|------|--------|-------------|-----|
| **B1: Fixed = held until last use** | Struct fields, arrays | View valid until its last use (S1) | Layout can't change |
| **B2: Growable = views + `with`** | Vec, Map | `let` views an element until its last use (S1); writes go inline or through `with` | Heap buffer can reallocate, so a view holds the element, not its address |
| **B5: String slices = inline only** | string | `s[i..j]` temporary for expression | Slice has no refcount; source could be freed |

**The test:** can the source resize? Vec and Map own heap buffers that can reallocate, so a view of an element holds the element and a `Vec` may grow under it, but nothing may change or free its elements. A view of a run of elements (`let row = v[a..b]`, a `[T]`) holds their address instead, so the `Vec` can't grow while it lives (`type.arrays/AR5`). Struct fields and arrays have fixed in-place layout. Strings are immutable but slices are temporary views (S2).

## Parameter and Receiver Borrows

| Rule | Description |
|------|-------------|
| **B3: Call duration** | Function parameters and method receivers are borrowed for the call duration |
| **B4: Element access follows source** | Indexing into a borrowed collection follows the collection's own rules |

| Annotation | Borrow Mode | Determined By |
|------------|-------------|---------------|
| (none) | Shared | Default — read-only, enforced |
| `mutate` | Exclusive | Mutable access, enforced |
| `take` | N/A | Ownership transfer, not a borrow |

<!-- test: skip -->
```rask
func process(items: Vec<Item>) {
    // items: borrowed for entire function
    // items[0].field: inline access, temporary borrow for the expression

    let first = items[0].name   // Copy out if Copy, temporary borrow if not
    items.push(new_item)          // OK: no view held
}
```

## Views Last Until Their Last Use

A view holds its source from its `let` until the last line that reads it, the way a closure holds what it captured (`mem.closures/MC1`).

| Rule | Description |
|------|-------------|
| **S1: Held until last use** | A view holds its source from where it's bound to its last use. Two reads count somewhere other than their line: a read in a loop body counts on every pass, so the view is held to the loop's end, and a read in an `ensure` counts where the ensure runs, at block exit. A view is a `let` of a non-Copy field (`let old = s.f`), including one reached through an element (`let v = s.boxes[0].names`), and what a `match` arm or `if x is V(p)` binds out of a place (`match self.state { Running(job) => … }`: `job` is a view of `self.state` for the arm). Writing over the viewed place, or removing the element it sits in, is an error (E0958) only if the view is read on some path after the write; a path that leaves first (`if gone { cells.remove(k); return }`) doesn't count. So adding a read can make an earlier write an error; E0958 names both lines. Refilling the viewed field itself (`let old = o.a` … `o.a = …`) with nothing in between that can leave early isn't a conflict: the read becomes a move out of the field and `old` a value of its own (`mem.ownership/O12`) |
| **S2: Source outlives borrow** | Source must be valid for borrow's entire duration |
| **S3: No escape** | A view of something you only borrow cannot be stored in a struct, returned, sent cross-task, or handed to a `take` parameter — `m.get(k)!.as_array()` gives `as_array(take self)` a value `m` still holds. A view of a part of a value you own can: handing it on moves the part out (`mem.ownership/O12`) |
| **S4: Duration extension** | Borrowing a temporary keeps the temporary alive for as long as the view holds it. The hold ending frees nothing: the temporary is released at block end like a named local |
| **S5: Exclusive access** | Source cannot be mutated while borrowed; mutable borrow excludes all other access |

<!-- test: skip -->
```rask
let point = get_point()
let x = point.x               // View, held until its last use
let y = point.y               // Another view
validate(x)                    // OK: x still valid
process(x, y)                  // OK: both valid
```

**Held until last use (S1).** A write after the view's last read is fine:

<!-- test: compile -->
```rask
struct Cell { value: i64, name: string }

func bump(mutate cells: Map<string, Cell>, name: string) {
    let c = cells.get(name) ?? return
    cells[name] = Cell(value: c.value + 1, name: c.name)    // `c` isn't read again
}

func main() {
    mut cells: Map<string, Cell> = Map.new()
    cells.insert("a", Cell(value: 1, name: "a"))
    bump(mutate cells, "a")
    println("{cells["a"].value}")
}
```

Read `c` again after the write and the write becomes the error. E0958 points at both lines:

<!-- test: compile-fail: ownership -->
```rask
struct Cell { value: i64, name: string }

func bump(mutate cells: Map<string, Cell>, name: string) {
    let c = cells.get(name) ?? return
    cells[name] = Cell(value: c.value + 1, name: c.name)    // ERROR: `c` is still read below
    println("{c.value}")
}

func main() {
    mut cells: Map<string, Cell> = Map.new()
    bump(mutate cells, "a")
}
```

A loop reads its body again on the next pass, so a read above the write still counts:

<!-- test: compile-fail: ownership -->
```rask
struct Inner { xs: Vec<i64> }
struct Outer { a: Inner }

func spin(mutate o: Outer) {
    let v = o.a
    for i in 0..3 {
        println("{v.xs.len()}")
        o.a = Inner(xs: Vec.new())    // ERROR: the next pass reads `v`
    }
}

func main() {
    mut o = Outer(a: Inner(xs: Vec.new()))
    spin(mutate o)
}
```

A write on a path that leaves before the read doesn't count:

<!-- test: compile -->
```rask
struct Cell { value: i64, name: string }

func drop_or_show(mutate cells: Map<string, Cell>, name: string, gone: bool) {
    let c = cells.get(name) ?? return
    if gone {
        cells.remove(name)    // OK: this path returns before `c` is read
        return
    }
    println("{c.value}")
}

func main() {
    mut cells: Map<string, Cell> = Map.new()
    cells.insert("a", Cell(value: 1, name: "a"))
    drop_or_show(mutate cells, "a", false)
}
```

**Duration extension (S4):**
<!-- test: skip -->
```rask
let x = get_point().x         // OK: temporary extended

// Equivalent to:
let _temp = get_point()
let x = _temp.x
// _temp is released at block end, as a named local would be
```

Every temporary in the chain that the borrow transitively depends on is extended. Temporaries in inner blocks are NOT extended to outer blocks.

<!-- test: compile-fail: unbuilt -->
```rask
struct Point { x: i64, y: i64 }
func get_point() -> Point { return Point(x: 1, y: 2) }

func main() {
    let x = {
        let p = get_point()
        p.x  // ERROR: p dies at block end
    }
    println("{x}")
}
```

The block above is `unbuilt`: nothing rejects it today. It used to be a
four-line fragment calling an undefined `get_point`, so it failed at *resolve*
and the harness counted that as the rule firing — a green tick for a check that
does not exist. Written out in full, it compiles.

**String slices are temporary (S2):**
<!-- test: compile-fail: typecheck -->
```rask
let s = "hello world"
let slice = s[0..5]    // ERROR: string slices can't be stored
```

String slices are temporary views into the string's buffer — storing one directly would create a dangling reference if the source string is freed. Convert to a storable form: `.view()` (zero-copy, refcounted), `.to_string()` (independent copy), or `Span` indices:
<!-- test: skip -->
```rask
let s = "hello world"
let v = s[0..5].view()           // zero-copy view, keeps s's buffer alive
process(v)

let owned = s[0..5].to_string()  // copy to independent string
process(owned)

let span = Span(0, 5)            // or store indices
process(s[span])                   // resolve inline
```

## Inline Expression Access

Single-expression access to collection elements works inline. The compiler creates a temporary borrow for the duration of the expression.

| Rule | Description |
|------|-------------|
| **E1: Expression duration** | Inline access valid only within the expression |
| **E2: Chain calls OK** | `v[i].field.method()` is one expression |
| **E3: Lvalue in-place** | `collection[key].field = value` is in-place mutation, not copy-modify-discard |
| **E4: Rvalue copies or views** | `let x = collection[key]` copies if Copy and is a view of the element if not (B2, S1): it lasts until its last use (S1), can't be stored or returned (S3), and the collection's elements can't be written, removed or replaced before then (E0958, see B2). Holding the element costs a copy of its bytes, `size_of(T)`, and nothing on the heap; for a large inline element (`[u8; 4096]`), read the field you need instead. `rows.get(i)!` and a pick (`type.sequence/SEQ50`) give the same view. `mut x = collection[key]` of a non-Copy element is a compile error (E0871): a second writable name for the element. Change it inline or with `with` |
| **E5: Sync inline access** | `shared.read().chain`, `shared.write().chain`, and `mutex.lock().chain` follow E1-E4 rules. Lock held for expression duration, released at expression end. Standalone `.read()`/`.write()`/`.lock()` without chaining is a compile error |

<!-- test: skip -->
```rask
entities[i].health -= damage     // In-place mutation (E3)
if entities[i].health <= 0 {     // New inline access
    entities.remove(i)           // No active borrow - OK
}

let hp = entities[i].health      // Copy out i32 (E4, Copy type)
process(entities[i].name)        // Temporary borrow for call duration (E1)
entities[i].pos.normalize()      // Method chain (E2)
```

**Sync primitive inline access (E5):**
<!-- test: skip -->
```rask
let timeout = config.read().timeout           // Copy out (E4)
let name = config.read().user.name             // Copy out (string is Copy)
config.write().timeout = 60.seconds             // In-place mutation (E3)
queue.lock().push(item)                         // Mutex inline access

// Multi-statement still needs with
with config.write() as c {
    c.timeout = 60.seconds
    c.max_retries = 5
}
```

For non-Copy types, `let x = collection[key]` is a view of the element (E4) and `mut x = collection[key]` is a compile error. Use `with` to change the element over several statements, or `.clone()` for a separate value.

An inline sync write is at most one store: if the right-hand side panics, the lock releases with nothing written (`ctrl.panic/U4`), so a single inline assignment can't leave a multi-field invariant half-done. A method call in the chain can still panic mid-mutation — that's `ctrl.panic/LK3`, same as anywhere.

## Multi-Statement Access (`with...as`)

`with` is a first-class block scope for multi-statement access to collection elements and `Shared` values. Not sugar for closures — `return`, `try`, `break`, and `continue` work naturally.

| Rule | Description |
|------|-------------|
| **W1: First-class block** | `with` is a real scope — `return` exits the function, `try` propagates to the enclosing function, `break`/`continue` work for surrounding loops |
| **W2: No structural mutation** | Source collection cannot be structurally mutated inside the `with` block (no insert, remove, push, pop, clear, and no reordering: sort, swap, reverse, because the binding would name a different element afterwards) or replaced (`v = …`, `h.items = …`), however the change gets there: a method on the source, a method on what holds it (`h.reset()` resizing `self.items`), or a helper handed it as `mutate` whose body can resize that parameter, directly or through further calls. Whether a helper can is inferred from its body (`comp.advanced/EF3`); a helper that only writes elements, or grows a vector of its own, is fine. The source may be a field (`with h.items[0]`), and then a change to any other field of `h` is fine too. Reading and writing other elements via inline access is allowed |
| **W3: Aliasing check** | Multiple bindings from same collection: runtime panic if same key/handle. Ranges are checked for overlap, at compile time where the bounds show it (`type.arrays/AR8`) |
| **W4: Error semantics** | Panics on invalid handle/OOB (matches direct indexing) |
| **W5: Mutable binding** | `with` bindings are mutable — the block exists for multi-statement mutation. The binding is the element where it sits in the source, not a copy: a write through it is a write to the element, at once, so leaving the block by any route (a panic included) keeps every write made so far. Read-only access comes from the source, not the binding: `shared.read()` bindings reject mutation (E0360, conc.sync/R1), and plain reads use inline access |
| **W6: Value production** | Block can produce a value (last expression) — `with` works in expression context |
| **W7: The body is braced** | One line or many: `with X as v { v.n += 1 }`. A colon body is a parse error, as for every body (`ctrl.flow/CF5`) |
| **W8: Lent, not given** | The source still holds the value when the block ends, so a binding can't be handed to a `take` parameter, stored, or moved (E0919). Change it in place; to give the value away, take it out of the source first |

### Syntax

```
with <source>[<key>] as <binding> { <body> }

// Multiple elements
with <source>[<key1>] as <binding1>, <source>[<key2>] as <binding2> { <body> }

// A run of elements, as a writable [T] (type.arrays/AR7)
with <source>[<a>..<b>] as <binding> { <body> }
```

### Examples

<!-- test: skip -->
```rask
// Multi-statement access
with entities[i] as entity {
    entity.health -= damage
    entity.last_hit = now()
    if entity.health <= 0 {
        entity.status = Status.Dead
    }
}

// Multiple elements from same collection
with entities[i] as e1, entities[j] as e2 {
    e1.health -= e2.attack    // Runtime panic if i == j
}

// Expression context — produces a value
let name = with entities[i] as entity { entity.name }

// One-liner shorthand
with entities[i] as e { e.health -= 10 }

// return/try/break work naturally
func apply_buff(mutate entities: Vec<Entity>, i: u64) -> void or Error {
    with entities[i] as entity {
        entity.strength += 10
        entity.defense += 5
        entity.buff_expiry = now() + Duration.seconds(30)
        try log_buff_applied(entity.id)
    }
}
```

### Structural mutation restriction (W2)

For Vec and Map: structural mutations are forbidden inside the `with` block — operations that add, remove, or reallocate elements (insert, remove, push, pop, clear). Reading and writing other elements via inline access works normally. (Strings are immutable — `with` doesn't apply to them.)

<!-- test: compile-fail: ownership -->
```rask
struct Item { count: i64 }

func main() {
    mut vec: Vec<Item> = Vec.new()
    vec.push(Item(count: 0))
    let i = 0
    with vec[i] as item {
        item.count += 1
        vec.push(Item(count: 9))   // ERROR: structural mutation inside with block
    }
}
```

There used to be an exception here, four rules wide, for `Pool<T>`: a handle survived reallocation, so `insert` and `remove(other)` were allowed inside a `with pool[h]` block and the compiler re-resolved the binding after each. That machinery went with the pool (rask-lang/rask#908). What replaced it needs no exception — a rack never moves a node, so a link is not a borrow and there is no block to sit inside:

<!-- test: skip -->
```rask
entity.health -= other.bonus       // just a read through a link
other.last_attacker = entity       // just a write
let ally = world.insert(new_ally)  // inserting doesn't invalidate anything
entity.allies.push(ally)
world.delete(expired)              // and neither does deleting
```

For multi-statement access to two elements of the same collection, the comma syntax is the one to reach for:
<!-- test: skip -->
```rask
with entities[i] as e1, entities[j] as e2 {
    e1.health -= e2.attack    // Runtime panic if i == j
}
```

The same-key restriction still applies — accessing `entities[i]` (same index variable as the `with` binding) inside the block is a compile error. Use the binding instead.

For iteration + mutation, use mutable iteration (`std.iteration/I4`):
<!-- test: skip -->
```rask
for mutate entity in entities {
    entity.update()
}
```

### Unified `with` across container types

One syntax for all container types that hold values behind indirection. Bindings are mutable; read-only access is a property of the source.

| Container | Access | Read-only access |
|-----------|--------|------------------|
| Vec/Map | `with items[k] as e { ... }` | inline reads |
| Shared | `with shared.write() as v { ... }` | `with shared.read() as v { ... }` — mutation is E0360 |

A source that is neither an element reached by key, a range of elements (`type.arrays/AR7`) nor a `Shared` is a compile error (`E0874`). Those are the two cases the block earns its keep in — it keeps one element's access alive across several statements, and it holds the lock for its duration. `with h.data as d { d.push(1) }` has neither, and does exactly what `h.data.push(1)` does. A `Link<T>` has neither either, and for a better reason: it is already the node. A call on anything but a `Shared` is a compile error too (`E0926`), and the worse case: `with c.write() as v` over a user type's `write` returns a value, so `v` is a copy and every write to it is thrown away at block exit. A user type can't take part in `with` yet; [library-protocols.md](../analysis/library-protocols.md) proposes an `Access` conformance for that.

Shared requires explicit `.read()` or `.write()` — bare `with shared as v` is a compile error. A `.read()` binding is the one read-only binding: mutating through it is rejected at the mutation site (E0360), and it never writes back.

See [sync.md](../concurrency/sync.md) for what each strategy costs.

## Disjoint Field Borrowing

When you pass `value.field` to a function, the borrow checker tracks the borrow at field granularity. Two borrows on different fields of the same struct don't conflict.

| Rule | Description |
|------|-------------|
| **F1: Field-level tracking** | Passing `value.field` to a `mutate` parameter borrows only that field |
| **F2: Non-overlapping** | Borrows on disjoint fields of the same struct can coexist |
| **F3: Whole-object conflict** | A borrow of the whole struct conflicts with any field-level borrow |
| **F4: Closure captures** | Closures capture variables at field granularity — disjoint field captures on different threads don't conflict |

A run of elements is the same idea for a collection: `v[..h]` and `v[h..]` are parts of `v` the way `p.x` and `p.y` are parts of `p`. Each is a `[T]`, and binding both in one `with` lends them out at once (`type.arrays/AR8`).

<!-- test: skip -->
```rask
struct GameState {
    entities: Rack<Entity>
    score: i32
}

// Takes the field directly — decoupled from GameState
func movement_system(mutate entities: Rack<Entity>, dt: f32) {
    for e in entities.nodes() {
        e.position.x += e.velocity.dx * dt
    }
}

func update_score(mutate score: i32, points: i32) {
    score += points
}

func update(mutate state: GameState, dt: f32) {
    movement_system(state.entities, dt)   // Borrows state.entities
    update_score(state.score, 10)          // Borrows state.score (no conflict — F2)
}
```

**Parallel field access (F4):**

<!-- test: skip -->
```rask
func parallel_update(mutate state: GameState, dt: f32) {
    scoped {
        // Compiler sees: captures state.entities mutably
        spawn {
            for e in state.entities.nodes() {
                e.position.x += e.velocity.dx * dt
            }
        }
        // Compiler sees: captures state.score mutably — disjoint, no conflict
        spawn {
            state.score += 10
        }
    }
}
```

Functions take concrete field types, not struct-coupled projections. This means `movement_system` works with any `Rack<Entity>`, not just one from `GameState`.

## Access Rules

Many read-only borrows can coexist, OR one mutable borrow can exist — but not both. This prevents one piece of code from modifying data while another is reading it.

| Rule | Read borrow | Mutable borrow |
|------|-------------|----------------|
| **A1: Other reads** | Allowed | Forbidden |
| **A2: Mutations** | Forbidden | Forbidden |
| **A3: Count** | Unlimited | Exactly one |

This is sometimes called "aliasing XOR mutation" — you can alias (have multiple references) or mutate, but not both at the same time.

## Borrow Checking

All checks are performed **locally** within the function. No cross-function analysis.

| Check | When | Error |
|-------|------|-------|
| Duration validity | At borrow creation | "source doesn't live long enough" |
| Aliasing violation | At conflicting access | "cannot mutate while borrowed" |
| Escape attempt | At assignment/return | "borrow cannot escape scope" |

## Error Messages

Error messages use value-based framing. No "statement-scoped" or "view released at semicolon" language.

**Writable binding of a non-Copy element [E4]:**
```
ERROR [mem.borrowing/E4]: `entity` and `entities[…]` would be the same `Entity`, both writable
   |
5  |  mut entity = entities[i]
   |               ^^^^^^^^^^^ this element stays where the collection keeps it

WHY: a `let` of an element that isn't Copy is a view of it where it sits, and
     a read-only one sits fine beside the collection. `mut` asks for exclusive
     access instead, and a plain binding can't say for how long.

FIX: read through a view, change it with `with`, or ask for a separate value:

  let entity = entities[i]
  with entities[i] as entity { entity.update() }
  mut entity = entities[i].clone()
```

**Storing view from string [B2]:**
```
ERROR [mem.borrowing/B2]: cannot store string slice
   |
3  |  let slice = line[0..5]
   |                ^^^^^^^^^^ string slices can't be stored

WHY: String slices are temporary views without their own refcount.
     Storing one would dangle if the source is freed.

FIX 1: Store a zero-copy view (keeps line's buffer alive):

  let view = line[0..5].view()

FIX 2: Copy to an independent string:

  let copy = line[0..5].to_string()

FIX 3: Store indices:

  let span = Span(0, 5)
  process(line[span])
```

**Structural mutation inside with [W2]:**
```
ERROR [mem.borrowing/W2]: cannot push to `vec` inside with block — vec can reallocate
   |
5  |  with vec[i] as item {
   |  ---- element borrowed here
6  |      item.count += 1
7  |      vec.push(new_item)
   |      ^^^^^^^^^^^^^^^^^^ structural mutation not allowed inside with block

WHY: Vec/Map can reallocate, invalidating the borrowed element.

FIX: Move the structural mutation outside the with block:

  with vec[i] as item { item.count += 1 }
  vec.push(new_item)

  // Or, if the elements reference each other and get deleted individually,
  // this is what a rack is for — a node never moves, so nothing invalidates:
  //   item.count += 1
  //   world.insert(new_item)
```

## Edge Cases

| Case | Rule | Handling |
|------|------|----------|
| Borrow from temporary | S4 | Temporary duration extended to match borrow |
| Chained temporaries | S4 | ALL temporaries in chain extended |
| Temporary in inner block | S3 | NOT extended to outer block |
| Nested borrows | S1 | Inner borrow must not outlive outer |
| Borrow across match arms | S1 | All arms see same borrow mode |
| Clone of borrowed | — | Allowed (creates independent copy) |
| Borrow of clone | — | Borrows the new copy, not original |
| Inline access in method chain | E2 | Access spans entire chain |
| `collection[key].field = value` | E3 | In-place lvalue mutation |
| `let x = collection[key]` (non-Copy) | E4 | View until its last use |
| `mut x = collection[key]` (non-Copy) | E4 | Compile error (E0871) |
| `collection.push(…)` while a view of an element lives | B2 | Allowed: the view holds the element, not its address |
| `collection.remove(i)`, `clear()`, `pop()` or a write over the element while a view lives | S5 | Compile error (E0958) |
| `shared.read().field` | E5 | Expression-scoped read lock, same as E1-E4 |
| `shared.write().field = value` | E5 | Expression-scoped write lock, in-place mutation |
| `mutex.lock().field` | E5 | Expression-scoped exclusive lock |
| `shared.read()` standalone | E5 | Compile error — must access a field or method |
| Multiple sync accesses in one expression | E5/DL4 | Compile error — deadlock risk (see `conc.sync/DL4`) |
| `with` and `return` | W1 | Exits the function |
| `with` and `try` | W1 | Propagates to enclosing function |
| `with` and `break`/`continue` | W1 | Applies to surrounding loop |
| Nested `with` same collection | W2 | Compile error (use comma syntax) |
| Inline read of other element inside `with` | W2 | Allowed |
| Inline write of other element inside `with` | W2 | Allowed (runtime panic if same key) |
| Structural mutation inside `with` | W2 | Compile error |
| Disjoint field borrows | F2 | Non-overlapping fields can be borrowed simultaneously |
| Field borrow + whole-struct borrow | F3 | Compile error: struct already borrowed |
| Same field borrowed twice | F2 | Compile error: field already borrowed |

## Quick Reference

| Aspect | Fixed Sources | Growable Sources |
|--------|---------------|------------------|
| Types | Struct fields, arrays | Vec, Map, string |
| View duration | Until its last use | Expression only (inline access) |
| **Parameter borrows** | Block-scoped (call duration) | Block-scoped (call duration) |
| Can store in `let`? | Yes | Copy types only |
| Multi-statement use? | Direct | `with...as` or copy out |
| The test | Can't grow or shrink | Can grow or shrink |

| Aspect | Sync Primitives (Shared, Mutex) |
|--------|---------------------------------|
| Inline access | `.read()/.write()/.lock()` + field chain (E5) |
| View duration | Expression only (lock released at expression end) |
| Can store in `let`? | Copy types only |
| Multi-statement use? | `with...as` |

## Examples

### String Parsing
<!-- test: parse -->
```rask
type alias Header = (StringView, StringView)

func parse_header(line: string) -> Header? {
    let colon = try line.find(':')
    let key = line[0..colon].trim().view()      // Zero-copy view (std.strings/V1)
    let value = line[colon+1..].trim().view()   // Shares line's buffer
    return (key, value)
}
```

Use `.to_string()` instead of `.view()` when the result must not pin the source buffer (e.g. keeping a few headers from a huge request body).

### Entity Update (Inline Access)
<!-- test: parse -->
```rask
func update_combat(mutate entities: Vec<Entity>) {
    mut i: u64 = 0
    while i < entities.len() {
        entities[i].health -= 10         // Inline access (E1)
        if entities[i].health <= 0 {     // New inline access
            entities.remove(i)           // No active borrow - OK
        } else {
            i += 1
        }
    }
}
```

### Multi-Statement Mutation
<!-- test: parse -->
```rask
func apply_buff(mutate entities: Vec<Entity>, i: u64) -> void or Error {
    with entities[i] as entity {
        entity.strength += 10
        entity.defense += 5
        entity.buff_expiry = now() + Duration.seconds(30)
        try log_buff_applied(entity.id)
    }
}
```

---

## Appendix (non-normative)

### Rationale

**B1/B2 (fixed vs growable):** I wanted views without lifetimes. Collections can change structurally — `Vec` reallocates, `Map` rehashes. A view that held an element's address would dangle, so a view holds the element itself: a `push` that moves the buffer leaves it reading the same element, and only removing or overwriting that element is refused. B2 used to allow inline access and `with` only, which made `let r = rows[i]` an error while `rows.get(i)!` and `rows.max_by_key(f)` gave the same view. Three spellings of one read with two answers was the worse deal. A `Rack` is the exception that proves the rule: it never moves a node, which is the whole reason a `Link<T>` can be stored where no other reference can.

**S1 (held until last use):** Views used to last until their block ended. That made this an error for no reason, since nothing reads `c` after the write:

<!-- test: skip -->
```rask
let c = cells.get(name) ?? return
cells[name] = Cell(value: c.value + 1, name: c.name)
```

The fix was a block around the `let` just to end the view. The cost of last use is that a line's legality depends on a read below it: add `println(c.value)` at the bottom and the write above turns red. That's the "fine here, explodes 20 lines later" I set out to avoid, so E0958 names both lines, the write and the read that makes it wrong. Closures already worked this way (`mem.closures/MC1`), so it's one rule for both.

**S3 (no escape):** The cost is more `.clone()` calls. I think that's better than scope annotations leaking into function signatures.

**W1 (with as first-class block):** The biggest concrete win over the old closure-based `modify()`. Closures can't propagate `return`/`try`/`break` to the enclosing function — `with` can. One access pattern for every container type.

**W2 (structural mutation):** The compiler categorizes each collection method as structural (changes element count or triggers reallocation: insert, remove, push, pop, clear) or non-structural (reads/writes existing elements). For Vec/Map/string, structural mutations are forbidden inside `with` — they could invalidate the borrowed element.

**W2a–W2d (retired with pools):** there were four extra rules here letting `insert` and `remove(other)` happen inside a `with pool[h]` block, because a handle survived reallocation and the compiler could re-resolve the binding with a generation check. I argued at the time that one more per-type rule was cheap given pools already had context clauses, generation coalescing and frozen modifiers. That was the tell: the exception was only affordable because the type it served was already expensive. All of it went together (rask-lang/rask#908), and what replaced it needs no rule — a rack node never moves, so there is no binding to re-resolve and no block to be inside.

**W5 (mutable binding):** `with` exists for multi-statement access — and the overwhelming majority of cases involve mutation. If you just need to read, inline access usually suffices and `.read()` takes a shared lock. I tried flipping this to read-only-by-default with `as mut` opting in (consistency with `let`/`mut`), and it put ceremony on nearly every real with-block in the codebase — the same keyword-length inversion `const`/`mut` had, just one level up. So mutability stays on the source, not the binding: `.read()`/`.write()` picks the lock, and a bare binding mutates. The one enforced exception: a `.read()` binding rejects mutation at the mutation site (E0360) and never writes back — under the old unenforced design that write leaked through the read lock.

**E5 (sync inline access):** Collections got inline access through `[]` indexing — `items[i].field` works without `with`. Sync primitives didn't have an equivalent. `.read()`, `.write()`, and `.lock()` now serve the same role: they produce expression-scoped access to the inner value. The lock is visible in the dot-chain (`config.read().timeout`), so cost transparency is preserved. `with` blocks remain for multi-statement access — inline is just the single-expression shorthand.

**Why string slices are temporary:** Strings are immutable and refcounted, but a slice (`s[i..j]`) is a raw view into the buffer without its own refcount. Storing it directly would require borrow tracking — contradicting the "no storable references" principle. Instead, storing is an explicit conversion: `.view()` produces a `StringView` that holds its own refcount on the buffer (zero-copy, can't dangle — a value, not a tracked borrow), `.to_string()` produces an independent copy. Both costs are visible at the conversion site; no borrow tracking needed.

**Inline access is still a temporary borrow:** `process(items[i].name)` where `name` is a string — it's a temporary borrow for the expression. The user sees: "you can use it inline, or copy it out, or use `with`." Value-based framing, borrow-based implementation. Users don't need to understand the implementation.

### Patterns & Guidance

**The pattern for collections:**

<!-- test: skip -->
```rask
// Pattern 1: Copy out the value (Copy types)
let health = items[i].health   // Value copied
if health <= 0 { ... }

// Pattern 2: with for multi-statement access
with items[i] as entity {
    entity.health -= damage
    entity.last_hit = now()
}

// Pattern 3: One line
with items[i] as e { e.health -= damage }
```

**The pattern for parsers (zero-copy views):**

Parsers can't return raw references into input buffers — but they don't need to. `StringView` (`std.strings/V1`) is a storable zero-copy substring: it shares the source's buffer and holds a refcount on it, so it can't dangle.

<!-- test: parse -->
```rask
struct Token {
    kind: TokenKind
    text: StringView
}

func tokenize(input: string) -> Vec<Token> {
    mut tokens = Vec.new()
    // scan() returns positions — views allocate nothing per token
    for (start, end, kind) in scan(input) {
        tokens.push(Token(kind, text: input[start..end].view()))
    }
    return tokens
}
```

*When you want positions, not text* (diagnostics, wire offsets), or when pinning the input buffer is wrong, store `Span` indices instead and resolve against the original input inline:

<!-- test: skip -->
```rask
let source = try read_file(path)
let tokens = tokenize(source)
for tok in tokens {
    process(source[tok.span])  // inline access, no copy
}
```

The cost vs Rust: zero copies either way. Views carry a refcount bump per token (elidable — `comp.string-refcount-elision`) and keep the input buffer alive; spans are free but unvalidated — indices into the wrong string are on you.

### IDE Integration

The IDE makes access patterns visible through ghost annotations.

| Context | Annotation |
|---------|------------|
| View | `[view: until line N]`, N its last use; the loop's last line for a read in a loop, the block's last line for a read in an `ensure` |
| Inline access | `[inline access]` |
| `with` block | `[bound: lines N-M]` |
| Conflict site | `[conflict: viewed on line N]` |

<!-- test: skip -->
```rask
// Inline access (collection)
let health = items[i].health  // [inline access]
if health <= 0 {              // health is a Copy value
    items.remove(i)           // OK - no conflict
}
```

<!-- test: skip -->
```rask
// View of a field (struct field)
let pos = entity.position    // [view: until line 6]
let vel = entity.velocity    // [view: until line 6]
normalize(pos)               // [uses view from line 3]
apply(pos, vel)              // [uses views from lines 3-4]; views released here
```

Hover information shows the access type, duration, and suggested patterns for that source type.

**String ownership:** `string` is Copy (immutable, refcounted, 16 bytes) — no `.clone()` needed. See `std.strings/S1` and the [Why Immutable Strings?](../stdlib/strings.md#why-immutable-strings) appendix for rationale.

### See Also

- [Value Semantics](value-semantics.md) — Copy vs move behavior (`mem.value-semantics`)
- [Ownership Rules](ownership.md) — Single-owner model (`mem.ownership`)
- [Shared, Rack and Heap](shared-rack-heap.md) — The types whose `with` access follows these rules (`mem.shared-rack-heap`)
- [Racks and Links](racks.md) — nodes with stable identity, and the one reference that can live in a field (`mem.racks`)
- [Collections](../stdlib/collections.md) — Vec, Map APIs (`std.collections`)
- [Cell](cell.md) — Retired; folded into `Shared<T, Local>` (`mem.cell`)
- [Synchronization](../concurrency/sync.md) — `Shared<T, S>` `with` access (`conc.sync`)
- [Structs](../types/structs.md) — Struct definition, methods, value semantics (`type.structs`)
