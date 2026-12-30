<!-- id: mem.model -->
<!-- status: decided -->
<!-- summary: What undefined behaviour is: the complete list, the C11 concurrency model, the one rule for values lent to a call or block, what the optimizer may assume, and which mistakes a debug build catches -->
<!-- depends: memory/unsafe.md, memory/atomics.md, memory/borrowing.md, concurrency/sync.md, structure/c-interop.md -->
<!-- implemented-by: compiler/crates/rask-mir/, compiler/crates/rask-codegen/ -->

# Memory Model

Safe Rask has no undefined behaviour: every mistake is a compile error or a panic. This page is the complete list of what `unsafe` code can get wrong without the compiler or the runtime catching it. A program that does none of these behaves as written; one that does any of them has no defined meaning, in any build mode, and the optimizer may assume it doesn't happen. Other specs cite an entry here instead of repeating it.

## Concurrency

| Rule | Description |
|------|-------------|
| **MM1: C11 model** | Atomic operations and their orders mean what they mean in C11 (`memory_order_*`), which is what `mem.atomics` is ABI-compatible with. Happens-before, data race and visibility are C11's definitions |
| **MM2: Edges safe code gets** | Each of these orders everything before it in one task before everything after it in another, with no atomics written: releasing a `Shared` view and the next access that acquires it, whatever the form: `with`, an inline `s.read()`/`s.write()` (`conc.sync/R5`), a `try_read`/`try_write` that succeeds, or a `staged()` commit (`Mutex`, `Readers`); a channel send and the receive that gets that value; closing a channel and the receive that reports it closed; a `spawn` and the start of the task; the end of a task and the `join` or `cancel` that returns, each handle of a `Handles.join_all` included; the end of every task a `using Multitasking` block drains and the code after the block (`conc.async/C4`) |
| **MM3: Safe code can't race** | A data race needs a location two tasks can reach with at least one non-atomic write. Safe code can't build one: what crosses a task moves, copies or goes through `Shared` (`conc.async/S5`). The two places a task and its frame do reach the same memory are checked: a borrowing task, where nothing before the join may touch what the task writes (`conc.async/B1`, `B2`), and a rack both sides only read (`mem.racks/RK16`). A race needs a raw pointer, a C call or a `transmute` |

## Undefined Behaviour

The complete list. Nothing outside it is undefined.

| Rule | Description |
|------|-------------|
| **UB1: Data race** | Two tasks reach the same location, at least one writes, at least one access isn't atomic, and neither happens before the other (MM1). Mixing atomic and plain access to one location is included, as is an atomic access to a misaligned address |
| **UB2: Dead or null pointer** | A dereference of a null pointer, or of one into memory that was freed, moved or never handed out. One past the end of a block may be computed and compared, not dereferenced |
| **UB3: Two owners** | One value owned twice: a double free, a value read out through a pointer and kept while its old place is also dropped, or a `transmute` that makes a second `Vec`, `string`, `Heap`, link or resource from the bytes of the first |
| **UB4: Uninitialized read** | Reading memory nothing has written: a fresh `malloc` block, a C out-parameter C didn't fill |
| **UB5: Invalid value** | Reading bytes that aren't a value of the type read: a `bool` other than 0 or 1, an enum tag no variant has, a `char` that isn't a scalar value, a `*T` that is null (`mem.unsafe/PT6`) |
| **UB6: Broken contract** | Calling an `unsafe func` or a C function without its documented preconditions, or an `unsafe` conformance that doesn't keep its interface's contract (`mem.unsafe/UT2`) |
| **UB7: Assembly that lies** | An `asm` block that changes a register it doesn't list, writes memory without `clobber(memory)` (`mem.unsafe/ASM3`), or breaks a `pure`, `nomem` or `nostack` it claims |
| **UB8: A link the rack can't reach** | Putting a `Link` anywhere except by a Rask assignment: a store through a raw pointer, `*p = link` into an ordinary Rask struct included, a `malloc` block, a C struct, a `transmute`. A plain assignment records where the link lives so a delete can null it; any other write skips that, and the delete leaves it pointing at a freed node (`mem.racks`) |
| **UB9: Foreign unwind** | A C++ exception or `longjmp` crossing Rask frames. A Rask panic reaching C isn't undefined: the process aborts at the boundary (`ctrl.panics/A1`). Nothing after the abort runs, ensures included |
| **UB10: Lent storage changes behind its back** | While a value is lent, code must not change its length, its buffer or its identity through a raw pointer or C, nor anything reachable from it: an element of a lent `Vec<Vec<T>>` is lent too, and replacing it frees the buffer the loop is reading. Overwriting an element or field that owns nothing (a number, a `@copies` struct) is fine. A value is lent for the call when passed as a borrowed or `mutate` parameter, for the block of a `with` or a `for` over it, and for a `let` view until the view's last use (`mem.borrowing`) |

| **UB11: Writing what isn't writable** | A write through a pointer to memory nobody may change: a string's bytes (a literal lives in read-only memory, and every copy of a `string` shares one buffer), a C `const` buffer, read-only mapped pages |

UB10 is the one entry that is about safe code's promises, not the pointer's. Each lend is a construct in the source: Rask has no storable references, so none outlives the call or block that made it, and the code inside can rely on the value keeping its shape. That's what lets a `for` loop read the buffer once and lets a bounds check proved at the top of a loop be dropped.

<!-- test: skip -->
```rask
func shrink(q: *Vec<string>) { unsafe { (*q).clear() } }

func show(v: Vec<string>, q: *Vec<string>) {     // q points at the caller's v
    for i in 0..v.len() {
        shrink(q)                // UB10: v is lent to show, and its length changes
        println("{v[i]}")
    }
}

func bump(mutate v: Vec<i64>, p: *i64) {          // p points into v's buffer
    v[0] = 1
    unsafe { *p = 2 }            // fine: an element's value, not v's storage
    println("{v[0]}")            // prints 2
}
```

## What the Optimizer May Assume

| Rule | Description |
|------|-------------|
| **OP1: Only the list** | The optimizer may assume no entry of UB1–UB11 happens, and nothing else. In particular it doesn't assume a pointer write leaves a lent value's elements alone: `bump` above prints 2 |
| **OP2: Plain accesses merge** | Plain loads and stores through a pointer may be combined, reordered among themselves or removed when no other task can observe the difference (UB1 rules out the rest). There is no volatile access yet: memory-mapped registers need it, and it waits on `analysis.bare-metal` |
| **OP3: Safe code needs no help** | Nothing in UB1–UB11 is reachable without `unsafe`, a C call or `asm`. A program with none of those is defined whatever the optimizer does |

## What a Debug Build Catches

Release builds check none of these, and neither does a function marked `@unchecked_unsafe` or a `read_unchecked` call. `@checked_unsafe`, or a profile with `checks = true` (`struct.build/PR1`), keeps the checks in release (`mem.unsafe`).

| Entry | Debug build |
|-------|-------------|
| UB1 data race | Not caught |
| UB2 null pointer | Panics at a plain `*p` or `p.field` read or write. Not caught yet when the place goes on to a method call, as in `(*p).items.len()` ([#2785](https://github.com/rask-lang/rask/issues/2785)) |
| UB2 out of bounds | Panics where the pointer's source is a known local (`mem.unsafe/PT7`); not caught otherwise |
| UB2 freed memory | Not caught. Freeing through a pointer the compiler tracks is a compile error (`mem.unsafe/PT3`) |
| UB3 double free | Not caught |
| UB4–UB11 | Not caught |

A misaligned plain dereference isn't on the list: a pointer access never assumes alignment, so it's defined and at worst slower on some targets (`mem.unsafe`, `@packed`). Only atomics need alignment (UB1). Reading a union through a field other than the one last written is defined too, as in C. Only reading a result that isn't a valid value of that field's type is UB5.

---

## Appendix (non-normative)

### Rationale

**One list.** The pieces were in five specs and disagreed: unsafe.md called reading the wrong union field undefined in one table and showed it as a bit reinterpretation in another; its debug table promised use-after-free and alignment panics nobody built. A complete list is the only form a reader can check code against.

**UB10, not nothing and not `noalias`.** The compiler already relies on lent values keeping their shape: it drops a bounds check it proved at a loop's top, and a `for` loop holds the buffer it started with. Without UB10 (`none`) both come back in every loop that calls a function the compiler can't see into, the game loop's `for i in 0..entities.len() { update(entities[i]) }` included, to make one `unsafe` mistake panic instead of reading freed memory. Rust-style `noalias` (any pointer access to a lent place is UB) would make `bump` undefined, needs exact MIR-level rules for when a lend starts and ends that nothing checks (rask-miri tracks frees, not lends), and buys load caching nobody has measured. UB10 is bounded by constructs a reader can see ([#527](https://github.com/rask-lang/rask/issues/527)).

**Misaligned plain access stays defined.** `*T` is documented as possibly unaligned, and `@packed` structs depend on it. On a target that traps, the access is slower; that's the whole cost.

### See Also

- [Unsafe](unsafe.md): what `unsafe` allows and the pointer rules (`mem.unsafe`)
- [Atomics](atomics.md): `Atomic<T>` and memory orders (`mem.atomics`)
- [Borrowing](borrowing.md): when a view starts and ends (`mem.borrowing`)
- [C interop](../structure/c-interop.md) (`struct.c-interop`)
