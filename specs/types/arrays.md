<!-- id: type.arrays -->
<!-- status: proposed -->
<!-- summary: `[T]` is a run of elements that can't grow: a borrowed view of part of a Vec or fixed array, made by `v[a..b]` -->
<!-- depends: memory/borrowing.md, memory/closures.md, memory/parameters.md, concurrency/async.md, stdlib/collections.md, types/operators.md -->

# Arrays

`[T; N]` is a fixed array: N elements, owned, the length in the type. `[T]` is
an array whose length is known at run time. It never owns its elements. It's a
view of a run of them inside a `Vec`, a fixed array or another `[T]`, and it
can't grow, because the buffer it points into belongs to someone else.

So `[T]` is a `Vec` that can't push. A function that only reads or writes
elements takes one, and then anything holding a run of elements can be passed
to it.

<!-- test: skip -->
```rask
func sort(mutate xs: [i64]) { … }

sort(mutate v)            // a whole Vec
sort(mutate v[..h])       // its first h elements
sort(mutate row)          // a [i64; 64]
```

## Making one

| Rule | Description |
|------|-------------|
| **AR1: A range index makes one** | `v[a..b]`, `v[a..]`, `v[..b]`, `v[a..=b]` and `v[..]` on a `Vec<T>`, a `[T; N]` or a `[T]` give a `[T]` of those elements. The bounds are any integer type, as an element index is (`type.operators/IX1`). A bound below zero or past the length, or `a > b`, panics, as an element index out of range does. The range index here is built in, like the element index, and not a `Slice` conformance (`type.operators/IX4`): the result points into the receiver's buffer, which only the compiler can hand out |
| **AR2: A whole one passes as itself** | Where a `[T]` is expected, a `Vec<T>` or a `[T; N]` passes as all of its elements: `v[..]` without the brackets. Read-only where the parameter is, `mutate` where it's `mutate` (`mem.parameters/PM5`). Where a read-only `[u8]` is expected, a `bytes`, `BytesView` or `BytesSlice` passes too: its bytes don't change, so a read-only view of them is always sound |
| **AR3: Two words** | A `[T]` is a pointer to its first element and a length, 16 bytes. Making one allocates nothing and copies no element. A read-only one copies, like an element view: both copies view the same elements |

## How long one lives

A read-only array is a value with a limit, exactly as a closure that points at
its captures is (`mem.closures/SL4`, SL5). A writable one is a borrow and
stays where it was made.

| Rule | Description |
|------|-------------|
| **AR4: Read-only arrays carry a limit** | A read-only `[T]` lives as long as the source it was cut from. It can be bound with `let`, passed, held in a tuple, struct, optional or sequence, used as a type argument, and returned from a function that cut it from a lent parameter: the limit rides the return to the caller, who holds the source (SL4). It's checked where the array would outlive its source (a return of one cut from a local, a store into a longer-lived field, a channel send, a task that leaves its block, a `take` parameter), whatever carries it there (SL5). A return of one cut from a local is E1022 |
| **AR5: The source holds still** | Until a read-only array's last use (`mem.borrowing/S1`), its source isn't resized, reordered or written, and isn't moved or freed (E1021). An element view (`let e = v[i]`, `mem.borrowing/E4`) lets the `Vec` grow under it, because it holds the element's bytes. An array holds their address, so a `push` that could move the buffer has to wait for it |
| **AR6: Writable arrays are lent, not held** | A writable `[T]` exists only as a `mutate` parameter or receiver, borrowed for the call (`mem.borrowing/B3`), and as a `with` binding (AR7). It isn't bound with `let` or `mut`, returned, or held in anything. `mut row = v[a..b]` is an error, as `mut x = v[i]` is (E0871). Overlapping writable views of one buffer are what this design keeps out, and `with` and a call's arguments are the two places that check it |
| **AR7: `with`** | `with v[a..b] as part { … }` binds a writable `[T]`. Inside the block, `v` is reached only through its bindings: no `v[i]`, no `v[c..d]`, and `v` isn't passed anywhere, read or write. `v.len()` is fine, since nothing in the block can change it (W2). Assigning to a binding (`part = other`) is an error: an array's elements are written one by one or by a method, and an array is never re-pointed |

Inside a `with` over one element, `with v[i] as e`, passing `mutate v` to a
helper is an error under AR7 as well. The helper could sort `v` and move the
element `e` names, which W2 forbids.

## Several at once

| Rule | Description |
|------|-------------|
| **AR8: Disjoint, checked** | Several bindings of one source in one `with` may not overlap. An element `v[k]` counts as the range `k..k+1`. Two half-open ranges are known not to overlap when their bounds are integer constants, or when the end of one and the start of the other are the same name or constant (`..h` and `h..`, `a..b` and `b..c`). Then nothing is checked at run time. Otherwise the `with` compares the bounds on entry and panics on an overlap, as two equal keys panic (W3). An inclusive range never counts as known: `..=h` and `h..` share `h`. An empty range overlaps nothing |
| **AR9: A binding is a place of its own** | Two bindings borrow the way two variables do. Each can go `mutate` to a different task joined in the block (`conc.async/B1`), and B2 sees no conflict between them. A task that names `v[a..b]` without `with` names `v`, so splitting a buffer between tasks always goes through `with` |

<!-- test: skip -->
```rask
func sort_parallel(mutate xs: [i64]) -> void or JoinError {
    if xs.len() < 4096 {
        xs.sort()
        return
    }
    let h = xs.len() / 2
    with xs[..h] as left, xs[h..] as right {     // AR8: `..h` and `h..`, nothing checked
        let t = ThreadPool.spawn(requires_pool: false) { sort_parallel(mutate left) }
        let done = sort_parallel(mutate right)
        try t.join()
        try done
    }
    merge_halves(mutate xs, h)
}
```

Nothing in that function promises anything. The two halves can't overlap, the
task can't outlive the block, and neither half can grow under the other.

## Many parts at once

| Rule | Description |
|------|-------------|
| **AR10: `ThreadPool.each_part`** | `ThreadPool.each_part(mutate xs, size, f)` cuts `xs` into parts of `size` elements (the last one shorter) and calls `f(mutate part, start)` on each, where `start` is the part's first index in `xs`. With a pool open, the parts run on it at once; without one, they run in order, as `requires_pool: false` does (`conc.async/S2`). It's written in Rask with AR8's halving, in `stdlib/`. `f` runs beside itself, so B4 checks it: it may read what it captures and write only its part |

<!-- test: skip -->
```rask
ThreadPool.each_part(mutate entities, 1024, |mutate part, start| {
    for mutate e in part {
        e.position.x += e.velocity.dx * dt
    }
})
```

That's the loop a game writes every tick, and Go's version (a `for` stepping by
`k` with a `go` inside, and a `WaitGroup`) is longer.

## What it has

| Rule | Description |
|------|-------------|
| **AR11: Reading and writing elements** | `len`, `is_empty`, `xs[i]` (panics out of range), `get(i)`, `for x in xs`, `for mutate x in xs`, and the sequence adapters with the array as the chain head (`type.sequence/SEQ48`): `xs.filter(p)`. A chain over a read-only array is limited to it (AR4) |
| **AR12: Declared once** | The methods of `Vec` that never change its length (`sort`, `sort_by`, `reverse`, `swap`, `contains`, `first`, `last`, `get`, …) are declared on `[T]` only. A `Vec` or fixed-array receiver passes as all of itself (AR2), so `v.sort()` is unchanged, and `rask api Vec` and completion list them under `Vec` too. Nothing that changes the length exists on `[T]` |
| **AR13: Equal and Hashable through T** | Same length, equal elements, as for `Vec` (`type.generics/EQ4`, HA3b). Not Comparable |

## Why

I wanted parallel code to split a buffer without anyone promising the parts
don't overlap. Fork-join already lets a task borrow from its caller's frame. The
one thing missing was a way to lend out *part* of a collection, the way a field
is part of a struct. `[T]` is that part, and every rule above is one Rask
already had for an element, a field or a closure, applied to a run of elements.

Rust has the same type as `&[T]` and `&mut [T]`, with lifetimes. Rask gets the
read-only half without lifetimes the way closures do: the signature's parameter
modes say where the limit comes from. A writable array stays inside the block
or call that made it, so it needs no limit at all. Go's slice can `append`,
which may or may not reallocate, so two slices of one array alias until one of
them grows; a `[T]` can't grow, so that question doesn't come up.

Two other shapes were on the table:

- **A `@temporary` struct, like `StringSlice`** (`type.temporary`). A temporary
  lives for one expression, so `let row = v[a..b]` and `with v[a..b] as part`
  would both be refused, and those are the forms parallel code needs. A struct
  also can't point into a `Vec`'s buffer.
- **Inferring it.** A `mutate v: Vec<T>` parameter whose body never resizes `v`
  could accept a range. Then editing the body would break callers, and the
  signature wouldn't say which functions take a range (`RULINGS.md` §2). `[T]`
  in the signature says it.

## Implementation status

Built, on both backends: read-only `[T]` (AR1–AR5, indexing, `len`, `is_empty`,
`for x in xs` from AR11), `mutate` `[T]` parameters with the AR8 overlap
check at the call, and `with v[a..b] as part` (AR7–AR9). Writing through a
read-only view is E1023; a `take` `[T]` parameter is E1024; re-pointing a
writable view is E1034; reaching `v` inside its `with` is E1035. Writing an element that holds a `Link` through a view isn't
supported yet: a link slot records its edge through the vector, and a view
doesn't know its vector (#2928). Still to come:

- `each_part` (AR10).
- `get`, `first`, `last`, `contains` and the adapters, which arrive with AR12's
  move of `Vec`'s non-growing methods onto `[T]`.
- AR13, Equal and Hashable.
- `bytes` and its views passing as `[u8]`.

## Not included

- **Steps** (`v[::2]`). A step makes the array non-contiguous, so it would stop
  being two words. Add it when a program needs it.
- **Returning writable arrays** (`split_at(mutate xs, h)` giving two). The
  caller would need to know the two don't overlap, which is the function body's
  business. `with xs[..h] as a, xs[h..] as b` says it where it's used.
- **String and bytes slices** stay expression-scoped (`std.strings/SL4`,
  `std.bytes`). Giving them AR4's limit instead would let `let hdr = pkt[0..4]`
  work for every byte type alike; that's its own change.
