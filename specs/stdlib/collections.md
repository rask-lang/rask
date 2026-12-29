<!-- id: std.collections -->
<!-- status: decided -->
<!-- summary: Vec, Map, Set and OrderedMap with inline access + `with`, optional capacity bounds, fallible try_ variants -->
<!-- depends: memory/borrowing.md, memory/value-semantics.md -->

# Collections (Vec, Map, Set and OrderedMap)

Vec, Map, Set and OrderedMap with optional capacity constraints, inline element access, fallible allocation. For nodes that reference each other, see `mem.racks`.

## Collection Types

| Rule | Description |
|------|-------------|
| **C1: Value ownership** | Collections own their data. No lifetime parameters |
| **C2: Panic on alloc failure** | Growth operations (`push`, `insert`, `push_all`) panic on OOM. Fallible variants (`try_push`, `try_insert`, `try_push_all`) return `T or E` with the rejected value |
| **C3: Inline access** | Element access via `[]` is inline (expression-scoped). Multi-statement access via `with` |
| **C4: A collection of resources is owed** | A `Vec`, `Map` or `Rack` holding values that must be consumed must be consumed itself: moved, or handed over with `consume`. Methods that would drop an element or copy one out are refused on it (`mem.resources/RC1`–RC5) |

| Type | Purpose | Creation |
|------|---------|----------|
| `Vec<T>` | Ordered, indexed | `Vec.new()`, `Vec.with_capacity(n)`, `Vec.fixed(n)`, `Vec.from([T; N])` |
| `Map<K,V>` | Key-value associative | `Map.new()`, `Map.with_capacity(n)`, `Map.from([(K,V); N])` |
| `Set<T>` | Unique values | `Set.new()` |
| `OrderedMap<K,V>` | Key-value, walked in insertion order | `OrderedMap.new()`, after `import collections.OrderedMap` |

<!-- surface -->
```rask
struct Vec<T> { }
struct Map<K: Hashable, V> { }
struct Set<T: Hashable> { }

extend Vec<T> {
    func new() -> Vec<T>
    func with_capacity(n: usize) -> Vec<T>
    func fixed(n: usize) -> Vec<T>
}

extend Map<K, V> {
    func new() -> Map<K, V>
    func with_capacity(n: usize) -> Map<K, V>
}
```

## Set

| Rule | Description |
|------|-------------|
| **C5: Membership is `contains`** | `s.contains(v)`, not `contains`. A set has no keys, and `Vec` and `string` already spell it this way. `Map` keeps `contains` because there a key is one of two things you could mean |
| **C6: Insert and remove report change** | `s.insert(v)` and `s.remove(v)` return `bool` — whether the set changed. `insert` on a value already present is not an error, it answers `false` |
| **C7: A Map underneath** | `Set<T>` is `Map<T, bool>`, written in Rask, so both backends run one source and a set's hashing, growth and iteration order are the map's. `T` carries the same key constraints (C-key rules below) |
| **C7a: Equal and Cloneable, nothing else** | Two maps are `==` when they hold the same keys with equal values, two sets when they hold the same values, in any insertion order. `clone()` copies every entry. Neither has an order or a hash (type.generics/EQ4a) |
| **C8: `to_vec`, not `iter`** | The values come out as `s.to_vec()`. A stored iterator isn't a thing (SEQ31) — an adapter chain terminates in the expression that starts it — so a set hands back what it built and the name says so. A loop needs neither: `for v in s` walks the set where it is, through its `as_sequence` (type.sequence/SEQ48), in the map's order |

<!-- surface -->
```rask
extend Set<T> {
    func new() -> Set<T>
    func contains(self, value: T) -> bool
    func insert(mutate self, take value: T) -> bool
    func remove(mutate self, value: T) -> bool
    func to_vec(self) -> Vec<T>
    func as_sequence(self) -> Sequence<T>
}
```

<!-- test: skip -->
```rask
mut seen: Set<string> = Set.new()
if seen.insert(name) {
    // first time we've seen this one
}
if seen.contains(other) { … }
seen.remove(name)
for v in seen { … }
```

`Set` has been in BI1's always-available list from the start. It resolved as a
builtin and had no methods at all until #1017 — `Set.new()` type-checked and
`s.insert(x)` was "no method `insert` found" three lines later.

## OrderedMap

`Map`'s iteration order is seeded per process (`determinism/D7`). `OrderedMap`
is for state whose order is part of what the program computes — a lockstep
simulation walking its entity table every tick, where two machines have to
visit the entries in the same order.

| Rule | Description |
|------|-------------|
| **OM1: Insertion order** | Iteration visits entries in the order their keys were first inserted. Re-inserting a present key replaces the value and keeps its place; a removed key inserted again goes to the back |
| **OM2: Order comes from a slot vector** | Entries live in a `Vec<(K, V)?>` in insertion order, with a `Map<K, usize>` from key to slot. The index's hash seed decides where buckets sit and nothing a program can observe, so the order is the same in every mode and on every machine, and `sim/SD1`'s hash-order stream doesn't reach it |
| **OM3: Removal leaves a hole** | `remove` empties the slot and moves nothing. Once holes number at least 16 and outnumber live entries, the slots are packed in order and the index rewritten — `remove` is amortized O(1). When that happens depends only on the sequence of inserts and removes |
| **OM4: Keys are stored twice** | Once in the slot, once in the index, so `insert` needs `K: Cloneable`. `string` and the integers are Copy and pay nothing |
| **OM5: `get` needs a Copy value** | `get` is a Rask function, and a function can't hand back a view of what its receiver holds (mem.borrowing/S3). So it needs a Copy value; other values go through `read`, `modify` or `get_clone`. `vec.get` and `map.get` are the compiler's own and answer with a view |
| **OM6: Order counts for `==`** | Two ordered maps are equal when they hold equal entries in the same order. Order is what this type promises, so unlike `Map` (C7a) it is part of the value |
| **OM7: Written in Rask** | Over `Vec` and `Map`, like `Set` (C7), so both backends run one source. It's a stdlib type, imported like any other, not one of BI1's always-available names |

<!-- surface -->
```rask
extend OrderedMap<K, V> {
    func new() -> OrderedMap<K, V>
    func len(self) -> usize
    func contains(self, key: K) -> bool
    func insert(mutate self, take key: K, take value: V) -> V?
    func remove(mutate self, key: K) -> V?
    func read(self, key: K, f: func(V) -> R) -> R?
    func modify(mutate self, key: K, f: func(mutate V) -> R) -> R?
    func get(self, key: K) -> V?
    func keys(self) -> Sequence<K>
    func values(self) -> Sequence<V>
    func as_sequence(self) -> Sequence<(K, V)>
}
```

<!-- test: skip -->
```rask
import collections.OrderedMap

mut entities: OrderedMap<u32, Entity> = OrderedMap.new()
entities.insert(id, spawn())
for (id, e) in entities { … }      // same order on every machine
```

Key order — a B-tree, with range queries — was the other candidate. Insertion
order is cheaper on every operation and is what the programs asking for this
need; a sorted map is a separate type if one ever earns its place.

## Capacity Semantics

| Rule | Description |
|------|-------------|
| **CP1: Unbounded** | `capacity() == none`, grows indefinitely. `with_capacity(n)` is a pre-allocation hint, not a bound — it stays unbounded |
| **CP2: Bounded** | `capacity()` present with value `n`, cannot exceed `n` elements. `is_bounded()` says which, `is_full()` says whether it's there, `remaining()` says how much room is left (`none` when unbounded) |
| **CP3: Fixed** | Bounded + pre-allocated at creation — `Vec.fixed(n)`. A bound of 0 is legal: the vector is permanently full |
| **CP4: A Vec can be bounded; a Map can't** | There is no `Map.fixed(n)`, so a map has no way to *become* bounded — which makes `capacity()`, `is_bounded()` and `try_insert` on one methods with a single possible answer. They're gone. `try_` variants exist for the collection that can refuse |

## Allocation

Growth operations panic on failure (C2). Fallible `try_` variants return `T or E` with the rejected value for code that needs to handle allocation failure — bounded collections, embedded, or OOM-aware paths.

| Operation | Returns | On failure |
|-----------|---------|------------|
| `vec.push(x)` | `void` | Panics |
| `vec.try_push(x)` | `void or GrowError<T>` | Returns `GrowError.Full(T)` or `GrowError.NoMemory(T)` |
| `vec.push_all(iter)` | `void` | Panics |
| `vec.try_push_all(iter)` | `void or GrowError<T>` | Returns first rejected item. `push_all`, not `extend` — that word is the declaration keyword |
| `vec.reserve(n)` | `void` | Panics |
| `vec.try_reserve(n)` | `void or ReserveError` | Returns why; nothing was rejected, so nothing comes back |
| `map.insert(k, v)` | `V?` | Panics |

<!-- surface -->
```rask
enum GrowError<T> {
    Full(T),      // Bounded collection at capacity
    NoMemory(T),  // Allocation failed
}

enum ReserveError {
    Full,
    NoMemory,
}

extend Vec<T> {
    func push(mutate self, take value: T)
    func try_push(mutate self, take value: T) -> void or GrowError<T>
    func push_all(mutate self, items: Sequence<T>)
    func try_push_all(mutate self, items: Sequence<T>) -> void or GrowError<T>
    func try_insert(mutate self, index: i64, take value: T) -> void or GrowError<T>
    func reserve(mutate self, additional: usize)
    func try_reserve(mutate self, additional: usize) -> void or ReserveError
}

extend Map<K, V> {
    func insert(mutate self, take key: K, take value: V) -> V?
}
```

<!-- test: parse -->
```rask
vec.push(x)                 // Panics on OOM or full (like Rust/Go)
try vec.try_push(x)         // Propagate error (bounded collections, embedded)
```

**One name across the family (C2a).** `push`, `push_all` and `insert` fail for the
same two reasons and hand back the same thing, so they share `GrowError<T>`
rather than getting a per-method error type each. A function that grows any
collection can then name its error, and `std.collections` spends one name on the
concept instead of three (`std.api/SD1`, `SD2`). `try_reserve` is the one that
differs in shape — there's no rejected value to return, only a reason — so it
keeps its own type.

## From Literal Constructors

| Method | Signature | Semantics |
|--------|-----------|-----------|
| `Vec.from(arr)` | `[T; N] -> Vec<T>` | Copy array elements into new Vec |
| `Map.from(pairs)` | `[(K, V); N] -> Map<K,V>` | Build Map from `(key, value)` tuples. A repeated key keeps the later value |

<!-- surface -->
```rask
extend Vec<T> {
    func from(arr: [T; N]) -> Vec<T>
}

extend Map<K, V> {
    func from(pairs: [(K, V); N]) -> Map<K, V>
}
```

Array literals `[...]` already create Vec values, so `Vec.from([1, 2, 3])` is equivalent to `[1, 2, 3]`. The explicit constructor exists for API clarity.

| Rule | Description |
|------|-------------|
| **C9: The slot picks the shape** | `[a, b, c]` is a `Vec<T>` where the position it fills says so, a `[T; N]` where that says so, and a `[T; N]` where nothing says anything. One literal, and the destination decides — `let xs: Vec<i64> = [1, 2, 3]` and `let a: [i64; 3] = [1, 2, 3]` are both the literal doing what it was asked |
| **C10: Elements fill their slot** | An element coerces into the element type the same way a struct field's value does, so `[1, none, 3]` is a `Vec<i64?>` or a `[i64?; 3]` and the present ones acquire their tag. An empty literal takes the destination's shape whole |

A pair is a tuple, `(key, value)`. The spec used to spell it as a two-element
array, `["alice", 10]`, from before tuples existed — and an array's elements all
share one type, so that shape could only ever build a map whose keys and values
were the same type. Both constructors take a literal or an array held in a
variable; the variable keeps its own elements and the collection gets copies.

```rask
let users = Map.from([
    ("alice", User.new("Alice")),
    ("bob", User.new("Bob")),
])
```

## Vec -- Indexed Access

| Rule | Description |
|------|-------------|
| **V1: Copy out or view** | `vec[i]` copies T when T: Copy; bound with `let`, a non-Copy element is a view of it until the block ends (`mem.borrowing/E4`). Panics on OOB |
| **V2: Expression borrow** | `vec[i].field` borrows for expression, released at `;` |
| **V3: Safe get** | `vec.get(i)` returns `T?`, no panic: a copy when T: Copy, else a view of the element, as `vec[i]` gives |
| **V8: Integer index** | The index is **any integer type** (no `as usize`). Checked at compile time — a non-integer index is a compile error (`type.operators/IX1`, `E0819`). The value is range-checked at access; negative or too-large panics, no wraparound |
| **V9: A count is unsigned** | `len()`, `capacity()` and every count answer `usize`. Accumulate them into `usize`/`u64`, not `i64` — that needs a policy (CV1a) and the cast proves nothing |

**V9, and why `len()` isn't signed.** Go, Java and Swift all answer `int` here, and
it is more convenient: any counter type works. It's the wrong trade for Rask. A
length cannot be negative, and a type that says so is information, not ceremony —
throwing it away to save a keystroke is the deal commitment 5 exists to refuse.
It also means `len() - 1` on an empty collection panics (`type.overflow/OV1`)
instead of quietly producing `-1` for someone to index with.

The friction people expect here doesn't materialise, because a count flows into
another count with no conversion at all:

<!-- test: skip -->
```rask
mut total: u64 = 0
for v in batches {
    total += v.len()        // no cast — both sides are counts
}
```

`let n: i64 = v.len()` *is* an error, and correctly: `usize` → `i64` is the one
int→int pair that can genuinely lose a value. Declaring the counter `i64` in the
first place is the bug that error is pointing at.

| Method | Returns | Constraint | Panics |
|--------|---------|------------|--------|
| `vec[i]` | `T` (a view when not Copy) | none | Yes (OOB) |
| `vec[i].field` | inline access (expression-scoped) | none | Yes (OOB) |
| `vec.get(i)` | `T?` (a view when not Copy) | none | No |
| `vec.get_clone(i)` | `T?` | `T: Cloneable` | No |
| `with vec[i] as v { ... }` | block value (mutable) | none | Yes (OOB) |
| `vec.insert(i, x)` | `()` | none | Yes (OOB or alloc) |
| `vec.remove(i)` | `T` | none | Yes (OOB) |
| `vec.remove_unordered(i)` | `T` | none | Yes (OOB) |
| `vec.replace(i, x)` | `T` | none | Yes (OOB) |
| `vec.pop()` | `T?` | none | No |

<!-- surface -->
```rask
extend Vec<T> {
    func get(self, index: i64) -> T?
    func get_clone(self, index: i64) -> T?
    func insert(mutate self, index: i64, take value: T)
    func remove(mutate self, index: i64) -> T
    func remove_unordered(mutate self, index: i64) -> T
    func replace(mutate self, index: i64, take value: T) -> T
    func pop(mutate self) -> T?
}
```

### Positional Insert/Remove

| Rule | Description |
|------|-------------|
| **V4: Insert at index** | `vec.insert(i, x)` inserts before position `i`, shifting later elements right. Panics on `i > len()` or alloc failure |
| **V5: Remove at index** | `vec.remove(i)` removes and returns the element at `i`, shifting later elements left. Panics on `i >= len()` |
| **V6: Pop last** | `vec.pop()` removes and returns the last element as `T?`. Returns `none` on empty vec |
| **V7a: Replace** | `vec.replace(i, x)` puts `x` at `i` and returns the element that was there, moving nothing else. How a non-Copy element comes out of the middle of a vector without shifting the rest. Panics on `i >= len()` |
| **V7: Unordered remove** | `vec.remove_unordered(i)` removes and returns the element at `i` by swapping in the last element — O(1), does not preserve order. Panics on `i >= len()` |

<!-- test: skip -->
```rask
vec[i].field              // Read field (inline access)
vec[i].field = value      // Mutate field (in-place)
let x = vec[i]          // Copy out when T is Copy, else a read-only view (V1)

// Multi-statement access (mutable by default)
with vec[i] as v {
    v.count += 1
    v.last_updated = now()
}

// One-liner shorthand
with vec[i] as v { v.count += 1 }

// Expression context — produces a value
let name = with vec[i] as v { v.name.clone() }
```

## Map Key Constraints

| Rule | Description |
|------|-------------|
| **K1: Float key warning** | `Map<f32, V>` and `Map<f64, V>` produce a compile-time warning. NaN != NaN by IEEE 754, which breaks map lookup invariants — a NaN key can be inserted but never found |
| **K2: Key-typed index** | `map[k]` is checked against `K` at compile time — a wrong key type is a compile error (`type.operators/IX2`, `E0819`). An unsuffixed integer literal adapts to an integer `K` |

## Map -- Key-Based Access

| Method | Returns | Semantics |
|--------|---------|-----------|
| `map[k]` | `V` | Copy out (V: Copy), else a view. Panics if missing |
| `map[k].field` | inline access (expression-scoped) | Panics if missing |
| `map.get(k)` | `V?` | Copy out (V: Copy), else a view |
| `map.get_clone(k)` | `V?` | Clone out (V: Cloneable) |
| `with map[k] as v { ... }` | block value (mutable) | Panics if missing |
| `map.remove(k)` | `V?` | Remove and return |

### Entry API

| Method | Returns | Semantics |
|--------|---------|-----------|
| `map.insert_if_missing(k, \|\| v)` | `()` | Insert if missing, no-op if present. Panics on alloc failure |
| `map.modify_with_default(k, \|\| v, \|mutate v: V\| R)` | `R` | Insert default if missing, then mutate. One hash lookup. Panics on alloc failure |

<!-- surface -->
```rask
extend Map<K, V> {
    func get(self, key: K) -> V?
    func get_clone(self, key: K) -> V?
    func remove(mutate self, key: K) -> V?
    func insert_if_missing(mutate self, take key: K, f: func() -> V)
    func modify_with_default<R>(mutate self, key: K, default: func() -> V, f: func(mutate V) -> R) -> R
}
```

Named for what they do — `ensure` is taken by the cleanup keyword (`ctrl.ensure`) and means something else.

<!-- test: parse -->
```rask
map.insert_if_missing(user_id, || User.new(user_id))
map.modify_with_default(user_id, || User.new(user_id), |mutate u: User| {
    u.last_seen = now()
    u.visit_count += 1
})
```

## Multi-Element Mutation

| Rule | Description |
|------|-------------|
| **D1: Disjoint required** | `modify_many` and `swap` require distinct indices. Panics on duplicates |

| Operation | Signature | Semantics |
|-----------|-----------|-----------|
| `vec.swap(i, j)` | `()` | Swap two indices (panics if equal) |
| `vec.modify_many([i, j, k], \|[a, b, c]\| R)` | `R?` | Mutate multiple (panics if duplicates) |

<!-- surface -->
```rask
extend Vec<T> {
    func swap(mutate self, i: i64, j: i64)
    func modify_many<R>(mutate self, indices: Vec<i64>, f: func(mutate Vec<T>) -> R) -> R?
}
```

## Iteration

See `std.iteration` for full iteration spec.

<!-- test: parse -->
```rask
for item in vec { }              // item: borrowed T (value iteration, default)
for i in 0..vec.len() { }        // i: usize (index iteration, explicit)
for item in vec.take_all() { }   // item: T (consuming iteration)
```

### Resources in a collection

A `Vec` or `Map` holding values that must be consumed is owed itself
(`mem.resources/RC1`, RC3). `consume` takes the lot and is what an `ensure`
commits it with; `pop` and `remove` hand one back. The methods that would drop
or copy an element aren't available on it (RC5).

| Method | Returns | Notes |
|--------|---------|-------|
| `vec.consume(\|take x\| …)` | `void or E` | Hands every element over, front first, and frees the vector. Every element goes even after one fails; the first failure is the answer. A consumer that can't fail makes a call that can't |
| `map.consume(\|take k, take v\| …)` | `void or E` | The same for each entry |

<!-- surface -->
```rask
extend Vec<T> {
    func consume<E>(take self, f: func(take T) -> void or E) -> void or E
}
extend Map<K, V> {
    func consume<E>(take self, f: func(take K, take V) -> void or E) -> void or E
}
```

### Conditional Removal

| Method | Returns | Notes |
|--------|---------|-------|
| `vec.remove_where(\|x\| bool)` | `usize` | Remove matching, return count. No allocation |
| `vec.take_where(\|x\| bool)` | `Vec<T>` | Remove matching and return them. Allocates |

<!-- surface -->
```rask
extend Vec<T> {
    func remove_where(mutate self, f: func(T) -> bool) -> usize
    func take_where(mutate self, f: func(T) -> bool) -> Vec<T>
}
```

Two forms: count or collect. There is no `retain` — invert the predicate on `remove_where`.

## Sorting

| Rule | Description |
|------|-------------|
| **SO1: Stable by default** | `sort()` preserves relative order of equal elements |
| **SO2: In-place** | Sorting mutates the Vec. No new allocation (may use O(log n) stack) |
| **SO3: Comparable required** | `sort()` requires `T: Comparable`. Custom ordering uses `sort_by` |

`sort_by` and `sort_by_key` are where the guarantee earns its keep: a comparator can look at part of an element and a key extractor does by definition, so two that tie can differ in every other field and their order *is* observable. Both are backed by the same merge sort — `sort_by_key` extracts each key once and sorts an index permutation by them, so a tie leaves the elements in the order they were already in.

`sort` hands off to the platform sort, which is faster and needs no scratch buffer. That's sound wherever `Comparable` compares whole elements — two that tie are then indistinguishable and there is nothing for stability to preserve — and it isn't where a hand-written `compare` ignores a field.

| Method | Signature | Semantics |
|--------|-----------|-----------|
| `vec.sort()` | `() -> void` | Stable sort, `T: Comparable` |
| `vec.sort_by(cmp)` | `(\|T, T\| -> Ordering) -> void` | Stable sort with custom comparator |
| `vec.sort_by_key(f)` | `(\|T\| -> K) -> void` where `K: Comparable` | Stable sort by extracted key |

<!-- surface -->
```rask
extend Vec<T> {
    func sort(mutate self)
    func sort_by(mutate self, cmp: func(T, T) -> Ordering)
    func sort_by_key<K: Comparable>(mutate self, f: func(T) -> K)
}
```

<!-- test: skip -->
```rask
mut scores = [3, 1, 4, 1, 5]
scores.sort()
// [1, 1, 3, 4, 5]

mut users = get_users()
users.sort_by_key(|u| u.name)
users.sort_by(|a, b| b.score.compare(a.score))  // descending
```

## Vec Convenience Methods

| Method | Signature | Interface Required | Notes |
|--------|-----------|----------------|-------|
| `vec.contains(item)` | `(T) -> bool` | `T: Equal` | Linear scan |
| `vec.first()` | `() -> T?` | none | First element or `none`, a view when `T` isn't Copy, like `get` (V3). On a `Vec<T?>` the result is `T??` — outer layer says "vec was empty", inner says "slot was empty" (`type.optionals/OPT28`) |
| `vec.last()` | `() -> T?` | none | Last element or `none`, a view like `first`. Same layering on a `Vec<T?>` |
| `vec.reverse()` | `(mutate self)` | none | In-place reversal |
| `vec.remove_adjacent_duplicates()` | `(mutate self)` | `T: Equal` | The name says the limitation: only runs of equal neighbors collapse. Sort first for full dedup |

<!-- surface -->
```rask
extend Vec<T> {
    func contains(self, item: T) -> bool
    func first(self) -> T?
    func last(self) -> T?
    func reverse(mutate self)
    func remove_adjacent_duplicates(mutate self)
}
```

<!-- test: skip -->
```rask
mut items = [3, 1, 4, 1, 5]
items.contains(4)             // true
items.first()                 // 3
items.last()                  // 5
items.reverse()               // [5, 1, 4, 1, 3]

items.sort()                            // [1, 1, 3, 4, 5]
items.remove_adjacent_duplicates()      // [1, 3, 4, 5]
```

## Map Convenience Methods

| Method | Returns | Notes |
|--------|---------|-------|
| `map.contains(k)` | `bool` | Check key existence without copying value |
| `map.keys()` | `Sequence<K>`, lazily | The keys |
| `map.values()` | `Sequence<V>`, lazily | The values, in `keys()` order |

<!-- surface -->
```rask
extend Map<K, V> {
    func contains(self, key: K) -> bool
    func keys(self) -> Sequence<K>
    func values(self) -> Sequence<V>
}
```

<!-- test: parse -->
```rask
let scores = Map.from([("alice", 10), ("bob", 20)])
scores.contains("alice")      // true
for name in scores.keys() { println(name) }
for score in scores.values() { println(format("{}", score)) }
```

**Iteration order is unspecified and seeded per process** — don't depend on it. The hash seed varies between production runs (and across sim seeds, so order-dependent code fails under test rather than in production). Need a stable order? Sort explicitly: `map.keys().to_vec().sort()`, with a `.map(|k| k.clone())` before `to_vec` when the key moves (`type.sequence/SEQ47`). Keys whose hashes are equal come out in insertion order, so a `hash` that skips fields makes order-dependent code harder to catch under sim. See `determinism/D7`. `{m:debug}` is the one place that can't ask you to sort, so it sorts by key itself (`std.fmt/G5`).

## Shrinking

Infallible, best-effort. If the allocator can't provide a smaller block, the collection keeps its current allocation.

One method, because `shrink_to_fit()` was `shrink_to(0)` with the argument
left out, and `std.api/SD5` gives one operation one spelling. The argument
defaults to 0, which is `SD2` — the surface grows by parameter.

<!-- test: parse -->
```rask
vec.shrink()       // give back everything past len — the old shrink_to_fit
vec.shrink(n)      // give back everything past n, or past len when that's larger
vec.shrink(to: n)  // the same, named
```

<!-- surface -->
```rask
extend Vec<T> {
    func shrink(mutate self, to: usize = 0)
}
```

## Capacity Introspection

| Method | Returns | Semantics |
|--------|---------|-----------|
| `vec.len()` | `usize` | Current element count |
| `vec.capacity()` | `usize?` | `none` = unbounded, value = max capacity |
| `vec.is_bounded()` | `bool` | `capacity()?` |
| `vec.remaining()` | `usize?` | `none` = unbounded, value = slots available |
| `vec.allocated()` | `usize` | How many elements the buffer has room for — the same unit as `len()`, and a different question from `capacity()`, which is the bound. May exceed `len()`; `shrink()` gives the difference back |

<!-- surface -->
```rask
extend Vec<T> {
    func len(self) -> usize
    func capacity(self) -> usize?
    func is_bounded(self) -> bool
    func is_full(self) -> bool
    func remaining(self) -> usize?
    func allocated(self) -> usize
}
```

## Comptime Collections

At compile time, collections use a compiler-managed allocator (256MB total, 16MB per array). A `Vec` or `Map` a comptime block hands back is embedded in the program as constant data, and a `const` can't be changed afterwards. See `ctrl.comptime` (CT17–CT18).

<!-- test: parse -->
```rask
const PRIMES: Vec<u32> = comptime {
    mut v: Vec<u32> = Vec.new()
    for n in 2..100 {
        if is_prime(n) { v.push(n) }
    }
    v
}
```

## Thread Safety

| Type | `Send` | `Sync` |
|------|--------|--------|
| `Vec<T>` | if `T: Send` | if `T: Sync` |
| `Map<K,V>` | if `K,V: Send` | if `K,V: Sync` |

## FFI

<!-- surface -->
```rask
extend Vec<T> {
    unsafe func as_ptr(self) -> *T                  // immutable access
    unsafe func as_mut_ptr(mutate self) -> *T       // mutable access
}
```

A `Vec<T>`'s elements sit side by side, each `T`'s own size apart, so `as_ptr()` is a C array of `T`: a `Vec<u8>` is a byte buffer and `p.offset(1)` is the next element. I chose that over giving every scalar a word-wide slot, which wasted seven bytes of every byte and made the pointer step disagree with the layout (#985).

There's no way to adopt a buffer C allocated as a `Vec`. Rask would free it with its own allocator, which is only right when C used the same `malloc`. If C interop needs it, the shape is a constructor inside `unsafe` that copies the elements out.

## Error Messages

```
ERROR [std.collections/C4]: `clear` would drop a `File` still in this `Vec`
   |
5  |  files.clear()
   |  ^^^^^^^^^^^^^ `clear` would drop a `File` still in this `Vec`

WHY: `File` must be consumed, and nothing consumes what `clear` throws away.

FIX: take each one out and consume it: `while files.pop()? as f { … }`, or
     `files.consume(|take f| …)` for all of them
```

```
PANIC [std.collections/C2]: push failed — collection at capacity
   |
5  |  vec.push(item)
   |       ^^^^^^^^^ bounded collection is full

FIX: Use try_push to handle capacity limits:

  if vec.try_push(item) is GrowError.Full(overflow) {
      process_overflow(overflow)
  }
```

## Edge Cases

| Case | Rule | Handling |
|------|------|----------|
| `vec[usize.MAX]` | V1 | Panic (bounds check) |
| `vec.get(usize.MAX)` | V3 | Returns `none` |
| `Vec.fixed(0).push(x)` | C2 | Panics (capacity 0). Use `try_push` to handle |
| OOM on unbounded `push()` | C2 | Panics. Use `try_push` for OOM-aware code |
| `vec.insert(n, x)` where `n > len()` | V4 | Panic (bounds check) |
| `vec.remove(n)` where `n >= len()` | V5 | Panic (bounds check) |
| `with vec[i] as e1, vec[i] as e2` | D1 | Panic (duplicate index) |
| ZST in `Vec<void>` | — | `len()` tracks count, no storage allocated |
| `Vec<LinearResource>` dropped with elements in it | C4 | Compile error: it must be consumed |
| `Map<f32, V>` or `Map<f64, V>` | K1 | Compile-time warning (NaN breaks lookups) |
| Panic inside `with` | — | Collection left in valid state |
| `sort()` on empty Vec | SO1 | No-op |
| `sort()` where `T: !Comparable` | SO3 | Compile error — use `sort_by` |
| `sort_by` comparator panics | SO2 | Vec left in valid but unspecified order |

---

## Appendix (non-normative)

### Rationale

**C2 (panic on alloc failure):** I considered making all growth operations fallible (and did, initially). In practice, 98% of push calls ignored the error — application code can't meaningfully recover from OOM on unbounded collections. Rust's `Vec::push` and Go's `append` both panic on OOM. The `try_` variants exist for the cases that matter: bounded collections, embedded systems, and allocation-aware code. The rejected value is still returned in the error so callers can retry or log without losing data.

**C3 (inline access):** Collections can grow/shrink, invalidating any held views. Inline expression access kills this bug class. Multi-statement access uses `with`. See `mem.borrowing/B2`.

**C4 (a collection of resources is owed):** collection drop can't propagate errors from a resource's cleanup, so a collection may not drop one. It used to follow that a collection couldn't hold one, which left "a variable number of open files" unwritable. Now the collection carries the obligation instead, the way a `Heap` does: `pop`, `remove` and a rack's `take` hand an element back, and `consume` hands back all of them (`mem.resources/RC1`–RC5).

### Patterns & Guidance

**When to use which collection:**
- `Vec<T>` — Ordered data, access by position, elements don't need stable identity
- `Map<K,V>` — Lookup by arbitrary key, no ordering guarantees
- `OrderedMap<K,V>` — Lookup by key, walked in insertion order on every run and machine
- `Rack<T>` + `Link<T>` — Elements reference each other (graphs, trees), need stable identity

**Pattern selection for element access:**
- 1 statement: `vec[i].field = x`
- Method chain: `vec[i].value.method().chain()`
- 2+ statements: `with vec[i] as v { ... }`
- Error propagation: `with vec[i] as v { try validate(v) }`

**Part of a collection:** `v[a..b]` is a `[T]`, a borrowed view of those
elements that can't grow (`type.arrays`). It can be passed, viewed with `let`
or bound with `with`, but not stored. A *stored* run is either `.to_vec()` (its
own value, its own elements) or the two indices, kept as what they are. For text, `StringView` is the storable form (`std.strings/V1`).

### See Also

- `mem.racks` — Nodes with stable identity that reference each other
- `mem.borrowing` — View duration rules
- `std.iteration` — Collection iteration modes
- `type.sequence` — Sequence protocol, adapters, terminals
