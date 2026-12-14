<!-- id: std.iteration -->
<!-- status: decided -->
<!-- summary: Iteration modes for Vec, Map, and Rack collections -->
<!-- depends: stdlib/collections.md, control/loops.md, types/sequence-protocol.md -->

# Collection Iteration Patterns

Four iteration modes per collection: value (default, read-only), mutable (read-write), index (explicit), and take-all (consuming).

## Iteration Modes

| Rule | Description |
|------|-------------|
| **I1: Value mode** | Default `for x in collection` yields borrowed elements (read-only). Natural, matches all major languages. A write through the binding is a compile error (E0372) pointing at `for mutate` — before it was enforced the two backends disagreed about what the write meant, one writing through and one dropping it |
| **I2: Index mode** | Use range `for i in 0..collection.len()` for index-based mutation |
| **I3: Take-all mode** | `.take_all()` moves every element out and leaves the collection empty; the loop owns each one |
| **I4: Mutable mode** | `for mutate x in collection` yields mutable access to each element. Structural mutation still forbidden |

| Collection | Value Mode (Default) | Mutable Mode | Index Mode | Take All Mode |
|------------|---------------------|--------------|------------|--------------|
| `Vec<T>` | `for item in vec` -> borrowed `T` | `for mutate item in vec` -> mutable `T` | `for i in 0..vec.len()` -> `usize` | `for item in vec.take_all()` -> `T` |
| `Rack<T>` | `for n in rack` -> `Link<T>` | — links already write through | `for n in rack.nodes()` -> `Link<T>` | — `delete` frees, it doesn't hand back |
| `Map<K,V>` | `for (k, v) in map` -> `(K, borrowed V)` | `for mutate (k, v) in map` -> `(K, mutable V)` | `for k in map.keys()` -> `K` | `for (k,v) in map.take_all()` -> `(K, V)` |

## Value Access

| Rule | Description |
|------|-------------|
| **A1: Copy out** | `collection[i]` copies T when T: Copy |
| **A2: Field copy** | `collection[i].field` copies field when field: Copy |
| **A3: Expression borrow** | `collection[i].method()` borrows for call, released at `;` |
| **A4: No move** | `collection[i]` where T: !Copy never moves the element out. Bound with `let` it's a read-only view (mem.borrowing/E4); stored, returned or bound `mut` it's a compile error. Use `.clone()`, `remove` or `.take_all()` to get one of your own |

<!-- test: skip -->
```rask
vec[i].field              // Copy out field (A2)
vec[i].method()           // Expression-scoped borrow (A3)
vec[i] = value            // Mutate in place
```

## Value Mode Constraints

| Rule | Description |
|------|-------------|
| **R1: No structural mutation** | `vec.remove(i)`, `vec.push(x)`, `rack.delete(n)` forbidden inside value loops |
| **R2: Read-only** | Value mode is read-only. Use index mode for mutation |
| **R3: No take parameters** | Cannot pass borrowed items to `take` parameters |

| Operation | In Value Loop | Reason |
|-----------|---------------|--------|
| `vec.remove(i)` | Forbidden | Structural mutation |
| `vec.push(item)` | Forbidden | Structural mutation |
| Field mutation | Forbidden | Value mode is read-only |
| Read-only access | Allowed | Natural use case |
| `take` param | Forbidden | Ownership transfer impossible |

## Mutable Iteration

`for mutate` provides mutable access to each element without switching to index mode. The binding acts as a mutable alias for the current element — each use desugars to inline access on the underlying collection.

| Rule | Description |
|------|-------------|
| **MI1: No structural mutation** | Cannot insert, remove, or clear during mutable iteration (same as R1) |
| **MI2: In-place mutation** | `item.field = x` is in-place mutation. `item = x` replaces the entire element |
| **MI3: Collection readable** | Other elements accessible via inline expression access during iteration |
| **MI4: No take parameters** | Cannot pass `item` to `take` parameters (same as R3) |

<!-- test: skip -->
```rask
// Mutable iteration (clean)
for mutate entity in entities {
    entity.health -= damage
    entity.last_hit = now()
    if entity.health <= 0 {
        entity.status = Status.Dead
    }
}

// Equivalent index mode (verbose)
for i in 0..entities.len() {
    entities[i].health -= damage
    entities[i].last_hit = now()
    if entities[i].health <= 0 {
        entities[i].status = Status.Dead
    }
}
```

Reading other elements is allowed (MI3):

<!-- test: skip -->
```rask
for mutate entity in entities {
    entity.health -= damage
    let max = entities[0].max_health    // OK: inline read of another element
    if entity.health > max {
        entity.health = max
    }
}
```

**Map mutable iteration:** Keys are always copies. `mutate` applies to the value binding:

<!-- test: skip -->
```rask
for mutate (key, value) in config {
    // key is a copy (immutable), value is mutable
    value.count += 1
    value.last_access = now()
}
```

**Rack iteration needs no mode.** A link carries write access with it, so
walking a rack and writing through the links is the plain loop:

<!-- test: skip -->
```rask
for e in world.nodes() {
    e.health -= 10
}
```

### When to use mutable vs index mode

| Need | Use |
|------|-----|
| Mutate element fields | `for mutate item in vec` — clean, intent clear |
| Mutate + access other elements | `for mutate item in vec` — MI3 allows reads |
| Structural mutation (insert/remove) | Index mode — `for i in 0..`, or collect links with `rack.nodes()` first |
| Swap or reorder elements | Index mode — need indices for `vec.swap(i, j)` |

## Take-All Iteration

| Rule | Description |
|------|-------------|
| **T1: Empties the collection** | `.take_all()` borrows the collection mutably (`mutate self`) and moves every element out. The collection is left empty and still usable — a bounded `Vec` keeps its bound, a `Map` its table |
| **T2: Hands back a Vec** | `.take_all()` returns the drained `Vec<T>`, not a `Sequence<T>` — a sequence lends its items and this one has to give them away (`type.sequence/SEQ34-SEQ35`). `for x in v.take_all()` is an ordinary for-over-Vec on a temporary the loop owns, which is what lets it consume linear elements |
| **T3: Early exit cleanup** | On `break`/`return`/`try`, remaining items cleaned up in LIFO order |

| Collection | Method | Yields |
|------------|--------|--------|
| `Vec<T>` | `.take_all()` | `Vec<T>`, iterated as `T` |
| `Map<K,V>` | `.take_all()` | `Vec<(K, V)>`, iterated as `(K, V)` |

<!-- surface -->
```rask
extend Vec<T> {
    func take_all(mutate self) -> Vec<T>
}
extend Map<K, V> {
    func take_all(mutate self) -> Vec<(K, V)>
}
```

`mutate self`, not `take self`. Taking the collection would leave nothing to be
empty — the binding is gone — and every caller that wants to refill it
(`take_where`, a work queue drained each tick) would have to build a new one.
Emptying in place keeps the binding, its bound and its buffer.

<!-- test: skip -->
```rask
for job in queue.take_all() {
    if job.cancelled {
        break  // the remaining jobs are dropped (LIFO order)
    }
    run(job)
}
```

## Mutation During Iteration

In-place mutation uses mutable mode (`for mutate`). Structural mutation requires index mode (explicit range or `.handles()`). Programmer responsibility for structural changes.

| Rule | Description |
|------|-------------|
| **M1: In-place safe** | `vec[i].field = x` doesn't invalidate indices |
| **M2: Growth unsafe** | `vec.push(x)` inside loop: new elements not visited, length captured at start |
| **M3: Removal unsafe** | `vec.remove_unordered(i)` inside loop: later indices refer to wrong elements |

<!-- test: skip -->
```rask
// Mutable mode for in-place mutation
for mutate entity in entities {
    entity.health -= 10
}

// Index mode for structural mutation
for i in (0..entities.len()).rev() {
    if entities[i].health <= 0 {
        entities.remove_unordered(i)
    }
}

// Value mode is read-only
for entity in entities {
    print(entity.health)
}
```

## Linear Types

| Rule | Description |
|------|-------------|
| **L1: Value iteration lends** | `for file in files` over a `Vec<Linear>` lends each element, as for any `Vec`. Consuming one inside the loop is the usual "can't give away a borrowed value" error |
| **L2: No take-all loop** | `for x in v.take_all()` is refused when the elements must be consumed: the loop owns the drained vector, and an early exit drops what's left (`mem.resources/RC5`). Drain with `while v.pop()? as x`, which leaves the rest in `v` |

<!-- test: skip -->
```rask
// COMPILE ERROR: a `try` out of the loop drops the files it hasn't reached
for file in files.take_all() { try file.close() }

// The rest stay in `files`, still owed
while files.pop()? as file { try file.close() }
```

## Map Key Constraints

| Rule | Description |
|------|-------------|
| **K1: Keys copied or lent** | `for (k, v) in map` hands the loop a copy of each key when `K` copies. A key that moves (a tuple, an unannotated struct) is lent for the iteration, as the value is: read it, pass it on, `.clone()` it to keep it |
| **K2: Float key warning** | `Map<f32, V>` and `Map<f64, V>` produce a compile-time warning. NaN != NaN breaks map lookup invariants |

<!-- test: skip -->
```rask
// OK: u64 is Copy
for (id, count) in counts {
    print(id, count)
}

// OK: string keys (Copy), borrowed values
for (key, value) in config {
    print(key, value)
}

// OK: a tuple key moves, so the loop lends it
for (pos, tile) in tiles {
    draw(pos.0, pos.1, tile)
}
```

## Error Propagation (`try`)

| Loop Type | Original Collection | Remaining Items |
|-----------|---------------------|-----------------|
| Value/Index mode | Intact | N/A |
| Take-all mode | Already taken | Dropped (LIFO) |

<!-- test: skip -->
```rask
// Elements that must be consumed can't be left to the drop (L2):
while files.pop()? as file {
    ensure file.close()   // Runs if try exits; the rest stay in `files`
    try file.write(data)
}
```

## Error Messages

```
ERROR [std.iteration/L2]: a `for` over `take_all()` would drop what's left if it exits early
   |
3  |  for file in files.take_all() { try file.close() }
   |              ^^^^^^^^^^^^^^^^ the loop owns these, and a `try` leaves the rest

FIX: drain with `while files.pop()? as file { try file.close() }`
```

```
ERROR [std.iteration/R1]: cannot mutate collection during value iteration
   |
3  |  for item in vec {
   |              ^^^ value iteration borrows vec
4  |      vec.remove(i)
   |      ^^^^^^^^^^^^^ cannot mutate

FIX: collect the indices first, then remove:

  mut to_remove: Vec<usize> = Vec.new()
  for i in 0..vec.len() {
      if vec[i].expired { to_remove.push(i) }
  }
  for i in to_remove.rev() { vec.remove(i) }
```

```
ERROR [std.iteration/R2]: cannot mutate items during value iteration
   |
3  |  for entity in entities {
   |                ^^^^^^^^ value iteration is read-only
4  |      entity.health -= 10
   |      ^^^^^^^^^^^^^^^^^^ cannot mutate borrowed value

FIX: Use mutable iteration:

  for mutate entity in entities {
      entity.health -= 10
  }
```

```
ERROR [std.iteration/MI1]: cannot modify collection structure during mutable iteration
   |
3  |  for mutate entity in entities {
   |                       ^^^^^^^^ mutable iteration active
4  |      entities.push(new_entity)
   |      ^^^^^^^^^^^^^^^^^^^^^^^^^ structural mutation forbidden

WHY: Mutable iteration allows in-place element mutation, not structural
     changes (insert/remove/clear). Structural changes could invalidate
     the iteration position.

FIX: Use index mode for structural mutation, or collect changes first:

  // Option 1: index mode
  for i in 0..entities.len() {
      if entities[i].should_split {
          entities.push(entities[i].split())
      }
  }

  // Option 2: collect first
  mut to_add = Vec.new()
  for mutate entity in entities {
      if entity.should_split {
          to_add.push(entity.split())
      }
  }
  for item in to_add.take_all() { entities.push(item) }
```

```
WARNING [std.iteration/K2]: float type used as map key
   |
3  |  let cache: Map<f64, Stats> = Map.new()
   |                   ^^^ f64 keys break map lookups when NaN is present

WHY: NaN != NaN by IEEE 754. A NaN key can be inserted but never
     found by lookup, silently breaking map semantics.

FIX: Use an integer key or newtype wrapper with defined equality:

  let cache: Map<u64, Stats> = Map.new()
```

## Edge Cases

| Case | Rule | Handling |
|------|------|----------|
| Empty collection | — | Loop body never executes |
| `Vec<Linear>` value iteration | L1 | Compile error |
| `Vec<Linear>` mutable iteration | L1 | Compile error (same reason — use `.take_all()`) |
| Out-of-bounds index | — | Panic |
| Invalid handle | — | Panic (generation mismatch) |
| Mutate in value loop | R2 | Compile error |
| Structural mutation in mutable loop | MI1 | Compile error |
| `break value` for !Copy | A4 | Requires `.clone()` |
| Infinite range (`0..`) | — | Works (lazy) |
| Zero-sized types (`Vec<void>`) | — | Yields values (all identical) |
| `Map<f32, V>` or `Map<f64, V>` | K2 | Compile-time warning |

---

## Appendix (non-normative)

### Patterns & Guidance

**When to use each mode:**

| Mode | Use When |
|------|----------|
| Value (default) | Read-only iteration — the common case |
| Mutable | In-place element mutation without structural changes |
| Index (explicit) | Structural mutation (insert/remove), swaps, or need indices |
| Take All | Consuming all items, transferring ownership |

**Safe removal patterns:**

<!-- test: skip -->
```rask
// 1. Reverse iteration for removal
for i in (0..vec.len()).rev() {
    if vec[i].expired { vec.remove_unordered(i) }
}

// 2. Collect during value iteration, then mutate
let to_remove = Vec.new()
for (i, item) in vec.enumerate() {
    if item.expired { to_remove.push(i) }
}
for i in to_remove.rev() { vec.remove_unordered(i) }

// 3. Filter via take_all
let vec = vec.take_all().filter(|item| !item.expired).to_vec()
```

### See Also

- `std.collections` — Vec, Map APIs
- `mem.racks` — Rack and Link types
- `ctrl.loops` — Loop syntax and desugaring
- `type.sequence` — Sequence protocol, adapters, terminals
