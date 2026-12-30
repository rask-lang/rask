<!-- summary: A closure that outlives its frame carries what it captured; one that stays points at it, and the compiler decides which -->
<!-- depends: memory/borrowing.md, memory/value-semantics.md -->
<!-- implemented-by: compiler/crates/rask-check/, compiler/crates/rask-mir/ -->

# Closures

A closure either points at what it captured or carries it:

```rask
mut total = 0
let add = |x| { total = total + x }      // points at `total` — the write lands outside

func make_filter(tags: Vec<string>) -> func(Entry) -> bool {
    return |entry| { return tags.contains(entry.tag) }   // carries `tags`
}
```

There is no word for this, because there is never a choice. A closure that
outlives the frame that built it *must* carry — pointing at a frame that is gone
is the bug the rule exists to prevent — and one that stays *should* point, or
MC4's write-back has nowhere to land. One legal answer per literal, so the
compiler works it out.

| Rule | Description |
|------|-------------|
| **CM1: Outliving decides** | A closure carries its captures exactly when it outlives its frame: handed to a `take` parameter, returned, or stored into a field. Everything else points |
| **CM2: Carrying moves** | A carried non-Copy capture is moved into the environment, so the outer name is gone and a later use is the ordinary use-after-move error. A Copy capture is copied and the outer name is fine (VS1/VS2) |
| **CM3: Lent parameters are still borrowed** | A carrying closure can't move what the frame doesn't own. A `param: T`, `mutate param: T` or `self` belongs to the caller and is still there when the call returns, so it stays borrowed and SL4's limit rides the return |
| **CM4: A closure never consumes what it captured** | The body may read and write a capture, never give it away: not to a `take`, not as its result, not by a `take self` method. Pointing or carrying makes no difference (E0891, E0907). A linear value can't be carried at all, since nothing could ever consume it there (E0913). What a closure consumes comes in as a `take` parameter (CP4). A task block isn't a closure and may (`conc.async/S6`) |

CM4 is there because nothing says how many times a closure runs. One
`close()` in the body reads as one consumption and is any number at runtime:

```rask
func twice(take f: func()) { f()  f() }

let c = Conn.open(1)
twice(|| { c.close() })                // error[E0891]: one `c`, closed once per call

let close_it = |take c: Conn| { c.close() }
close_it(Conn.open(1))
close_it(Conn.open(2))                  // each call is handed its own Conn
```

A `take` parameter is a fresh value on every call, so consuming it is fine,
and handing the same value in twice is the ordinary use-after-move error at the
call site. The `twice` above closed one handle twice on native before this rule;
the interpreter's runtime flag caught it, native has none.

## Capture rules

| Where the closure goes | Non-Copy captures | Copy captures |
|------|-------------------|---------------|
| Stays in its frame | Borrowed (source stays valid) | Borrowed — the write comes back (MC4) |
| Outlives it | Moved (source consumed) | Copied |

```rask
let tags = get_tags()  // Vec<string>

// Stays — borrows tags, tags still valid after the call
filter_vec(items, |item| tags.contains(item.tag))
print(tags.len())  // OK

// Outlives — carries tags, so tags is consumed
store_callback(|entry: Entry| -> bool { return tags.contains(entry.tag) })
print(tags.len())  // ERROR: tags moved into the closure
```

A closure that stays borrows a Copy capture rather than copying it. That's what
makes MC1's inference mean anything: `mut total = 0; let add = |x| { total =
total + x }` has to reach the caller's `total`, and an `i32` is Copy. Copy
decides what happens when a value *escapes* — which is why a carried one is
copied — not whether a borrow is a borrow.

### Why no keyword

An earlier design wrote `own` at the literal. The argument for it was
visibility: the reader should see where a move happens. Two things sank it.

It restated what the compiler already knew. Omitting it where it was needed was
a compile error whose fix was *"prefix the closure with `own`"* — the compiler
printing the word back at you is the sign that the word is not carrying
information (commitment 5).

And it was a footgun in the other direction. Adding `own` to a closure that
didn't need it silently changed the answer:

```rask
mut n = 0
let f = || { n += 1 }
f()
print(n)                // 1

mut m = 0
let g = || { m += 1 }
g()
print(m)                // 0 — the write landed on the closure's copy
```

Same shape, one keyword, different result, no diagnostic. A marker whose only
power is to select the wrong thing is not visibility.

What is left of the visibility argument is served better by the move itself: a
capture that got carried is consumed, so the next use of that name is an error
pointing at both places.

## What a returned closure may capture

| Rule | Description |
|------|-------------|
| **SL3: A local travels, a lent parameter is borrowed** | A closure leaving the function takes its locals and `take` parameters with it — they are the frame's to give, and the frame is going away. A *lent* parameter — `param: T`, `mutate param: T`, `self` — is the caller's, so the closure borrows it and SL4 decides how long that lasts |
| **SL4: The limit rides the return** | A call that answers a closure hands back whatever limits its borrowed arguments had. `make_filter(tags)` gives a closure that lives as long as `tags` does. A borrowed closure literal (`v.filter(\|x\| x > lo)`) is kept alive as long as the result, so its limit is what it points at, and one that captures nothing has none. A `take` argument was given away, so it adds no limit of its own, but a limited one brings the limit it already had: `v.filter(p).take(2)` is still limited to `v` |
| **SL5: The limit rides what holds it** | A limited closure may sit in a tuple, a struct, a variant or an optional, and the limit goes with the value: to the name it's bound to, to whatever a pattern or a destructuring `let` takes out of it, and to a field read off it whose type can hold a closure. It's checked where the value would outlive the limit (a return, a store into a field or an index, a hand-off to a `take` parameter, a channel send, a task that leaves its block), whatever shape carries it there. A part that can't hold a closure, such as `pair.1: i32`, carries nothing |

SL3 is the difference between these two:

```rask
func logging(next: func(Request) -> Response) -> func(Request) -> Response {
    return |request| { … next(request) … }   // borrows `next` — the caller's
}

func counter() -> func() -> i64 {
    mut n = 0
    return || { n += 1  return n }           // carries `n` — the frame's
}
```

and the borrow half is what the whole sequence protocol rests on —
`vec.filter(|u| u.active)` is `Vec.filter(self, pred) -> Sequence<T>` returning a
closure over a borrowed receiver. Moving the receiver in would cost every adapter
chain a `take self`. The adapters after the head do take theirs
(`type.sequence/SEQ12`): each one's source is the sequence before it, which
nobody else holds. Their callbacks stay borrowed.

SL4 is why nobody writes a lifetime. The signature already says it: the return type is a
closure and the parameters say `take` or not, so the caller works out what the result is
limited to without reading the body. `type.sequence/SEQ26` is this rule under another name —
a sequence over a borrowed source is limited to that source, so it can be consumed in place
and not stored.

What makes SL4 sound is PM6: a borrowed parameter can't be given away or stored in an
aggregate, so the *only* way one reaches the caller again is the return value. There is
nowhere else for the borrow to go.

**Which means the signature has to be true.** SL4 reads parameter modes and nothing else —
there is no "and if the mode can't be determined, assume the worst" clause, because a rule
whose meaning depends on what the compiler managed to look up is not a rule. `spawn` was the
case that proved it while it took a closure: it was declared `spawn(f: func() -> T)` for a
long time, a borrow, though the task kept the closure and ran it after the call returned —
which is how `conc.tasks/T3` came to be enforced by a guess. A task is a block now
(`conc.async/S1`), and the block is carried into the task by construction.

I had this written as a flat "scope-limited closures cannot escape", which is what SL1-SL2 were
originally drafted against. That was never what the compiler did, and it contradicted the escape
analysis described further down this page — escaping is exactly the case that gets a heap
environment. The rule is the lifetime, not the prefix.

## A closure has one owner

A closure value is move-only, like a `Vec`. It's a function plus an environment,
and the environment is where its captures live, so copying the value would mean
either two owners of one environment or a hidden copy of everything in it.
Neither is something a reader can see in `let g = f`.

| Rule | Description |
|------|-------------|
| **CV1: Function values move** | Every `func(…) -> R` value moves on assignment, on a `take` and on a store, whatever it captured. Each mention of a declared function's name is a fresh value, so `keep(add)` twice is fine; a value bound to a local (`let f = add`) moves like any other |
| **CV2: `.clone()` copies the environment** | `f.clone()` builds a second closure with its own environment. A carried capture is cloned into it with its type's own clone, written or derived, so a `Wrap` that writes `clone` gets that clone and the two closures share nothing; a pointed-at capture is pointed at again, so the clone has the same limit (MC3). A closure lent to a borrowed parameter may be one that points, so a clone of it can't outlive the call either: storing it in a `mutate` parameter is E0862, and keeping it means taking it (`take f`). A closure with nothing to clone (a named function, a closure with no captures) clones for the cost of a pointer |
| **CV3: The limit rides the environment** | A closure carried into another closure's environment brings its limit along (SL5 applied to environments). `b.on_click = \|\| p() + 1`, `register(\|\| p() + 1)` with `register(take f)`, or sending it on a channel or carrying it in a task that leaves its block (`conc.async/S5`), with `p` pointing at a local, is an error there (SL5), the same as doing it with `p` itself. A clone of `p` points where `p` does, so it can't go either (E0862); moving `p` itself makes it carry what it captured |
| **CV4: A closure carries only what it can clone** | A carried capture must be Cloneable (`type.generics/CL1`). That is enough: a closure's clone runs each carried value's own clone (CV2), so every closure can be cloned and the code calling `f.clone()` never needs to know what `f` captured. Carrying something that isn't is an error at the capture: an `any Interface` with no clone, a `Handles`. Put it in a `Shared` and carry that, which clones as a reference. A pointed-at capture can be anything: the clone points at it again |

Most code never moves a closure at all. `v.map(f)`, `for x in seq` and a callback that is
only called all borrow it, and a borrow is free. The move shows up when one closure
goes to two keepers:

```rask
let on_save = |doc: Doc| { log.write(doc.name) }
editor.on_save(on_save.clone())      // first keeper gets its own copy
backup.on_save(on_save)              // the second takes the original
```

Each keeper owns a closure of its own, so a write one of them makes to what it
carried is not seen by the other. State two closures really share is `Shared<T>`,
which says so.

This is what makes the borrow rules hold for closures. A borrowed parameter can't
be stored (`mem.parameters/PM6`), and since a closure is not Copy, `PM6b` gives a
callee no way round that. A struct holding a closure, a tuple or optional of one,
and a generic `T: Copy` filled with one are all move-only for the same reason, so
none of them can smuggle a borrowed closure out either.

I had closures as Copy, with a reference count on the environment to sort out
who frees it. Every rule above then needed an exception: a function could keep a
closure it only borrowed, since the copy looked independent, and so `SL4` didn't
hold; two copies of a closure wrote the same carried `Vec`, a second owner
without `Shared`; and detached tasks holding copies of one closure raced. The
compiler made up the difference by reading function bodies to find out which
ones kept a closure. The `.clone()` costs a word at the few places that hand one
closure to two keepers (nothing in the stdlib, the examples or the validation
programs needed one when this was measured); in exchange a closure follows the same rules as every other
value.

## Closure parameters

Parameters are independent of capture mode. Both closure modes use the same parameter syntax.

| Rule | Description |
|------|-------------|
| **CP1: Borrow by default** | `\|x\|` binds parameter `x` by read-only borrow, unless the slot the closure fills takes that parameter: then `x` is `take` (CP4). `items.reduce(\|a, b\| …)` fills `func(take T, take T) -> T`, so the body may return `a` or `b`, and a `fold` body may grow its accumulator in place. Capture mode is inferred the same way, so the mode of an unmarked parameter is too; `mutate` is always written, since it writes back to the caller |
| **CP2: Mutable parameter** | `\|mutate x: T\|` binds parameter `x` by mutable borrow. The type is required for the same reason a public function's is — this parameter writes back to the caller, so the shape it writes gets named |
| **CP3: Only parameters live in the pipes** | Everything in `\|…\|` is a parameter. Captures never appear there — they're inferred (MC1) — so there is nothing for a reader to disambiguate |
| **CP4: Take parameter** | `\|take x: T\|` takes ownership of its argument, like a function's `take` parameter: the body owes what it was handed, and a call through it moves the argument (`type.functions/FT1`). Its type is `func(take T)`, so it fills `func(take T)` slots; `\|mutate x: T\|` fills `func(mutate T)` (FT2). The type can be left to the slot, as for a borrowed parameter: nothing writes back through this one |

<!-- test: parse -->
```rask
// Borrow parameter (default)
let print_name = |u: User| print(u.name)

// Mutable-borrow parameter (explicit type required)
let grow = |mutate item: Item| { item.level += 1 }

// Take parameter: the body owns what each call hands it
let finish = |take c: Conn| { c.close() }
```

**Return semantics:** `return` inside a closure exits the closure, not the enclosing function
(`ctrl.flow/CF26`). Expression-bodied closures implicitly return their expression; block-bodied
closures require explicit `return`.

```rask
let double = |x| x * 2          // implicit return

let parse = |s| {
    if s == "" { return none }
    return parse_inner(s)
}
```

## Mutable capture

A closure that writes an enclosing local mutably borrows it. Nobody writes that down — it's
inferred from the body, exactly as a read capture already is.

| Rule | Description |
|------|-------------|
| **MC1: Inferred from use** | A closure's captures are inferred: read the variable and it's borrowed, write it and it's borrowed mutably. There is no capture list and no `mutate` annotation on a capture. A read borrow lasts until the closure's last use, and what it reads can't change until then (`mem.borrowing/A2`, E0868): `let s: Sequence<T> = v` then `v.clear()` would leave `s` walking whatever `v` holds next. Like any capture it's per field (`mem.borrowing/F4`): a closure reading `w.width` leaves `w.xs` free to change |
| **MC2: Exclusive access** | While a closure that writes a variable lives, nothing else reaches what it writes. Per field, like MC1: a closure writing `w.physics` leaves `w.meshes` free for another closure or the frame |
| **MC3: Scope-limited** | A closure that points can't outlive any variable it captured, read or written, Copy or not. A variable ends with its block, so a closure kept in an outer variable past a loop body can't point at the body's `let` (E0862). Giving the variable away or freeing it ends it too, so neither may happen before the closure's last use (E0861) |
| **MC4: See mutations** | Caller sees mutations after closure completes |
<!-- test: run | 8 -->
```rask
func main() {
    mut total = 0
    let add = |x| { total = total + x }   // `total` captured mutably, inferred
    add(5)
    add(3)
    println("{total}")                    // 8 — the capture is over, MC4
    return
}
```

**How long "exists" lasts.** Until the closure's last use, not until the end of the block.
MC4 is the reason: seeing the mutations is the whole point, so the read after the last call
has to work. A closure written inline — `v.filter(|x| { seen = seen + 1; return x > 1 })` —
dies at the end of its statement, so nothing else can overlap it and the rule never bites.

What MC2 rejects is two things reaching the variable at once:

<!-- test: compile-fail: ownership -->
```rask
func two_writers() {
    mut n = 0
    let a = || { n = n + 1 }
    let b = || { n = n + 2 }   // error: `n` is already captured for writing by `a`
    a()
    b()
}
```

and the same for a read or a write from outside between two calls. Two closures over different
fields of one struct don't conflict:

<!-- test: run | 1 1 -->
```rask
struct Physics { steps: i64 }
struct World { physics: Physics, meshes: Vec<i64> }

func step(mutate p: Physics) { p.steps += 1 }

func main() {
    mut w = World(physics: Physics(steps: 0), meshes: Vec.new())
    let a = || { step(mutate w.physics) }
    let b = || { w.meshes.push(1) }    // fine: `a` holds `w.physics`, not `w`
    a()
    b()
    println("{w.physics.steps} {w.meshes.len()}")
}
```

When two closures do need the same field, one closure that does both jobs is usually the answer; `Shared` is the answer when they genuinely have to be separate.

**Why inferred, when `ensure`, `take` and `mutate`-on-a-parameter are all explicit.** Those three
are visible because each one costs something or changes what the caller may do afterwards: `take`
kills the variable, a `mutate` parameter writes back through the call, `ensure` schedules code.
A mutable *borrow* capture does none of that. It's one pointer in an environment that's
stack-allocated when the closure doesn't escape — no allocation, no move, no clone, nothing the
caller has to know.

What it does buy is a safety guarantee (MC2, MC3), and that guarantee is mechanical: the compiler
enforces it whether or not you wrote a word. Principle 5 says where that kind of fact belongs —
"track effects, **captures**, and modes as metadata surfaced via tooling (IDE ghosts, lints)
instead of type-system constraints". An annotation the compiler doesn't need is an experience of
safety, and the goal is for safety to be a property instead.

The split that matters is already in this spec, one section up: whether a capture is pointed at
or carried is worked out, not written. Requiring `mutate` on a capture was the odd rule out, not
the pattern.

**The desugar needs nothing special.** `for x in seq { total = total + x }` lowers to
`seq(|x| { total = total + x; return true })`. `total` is captured mutably by inference, like any
other closure. There is no capture list to emit, no mixed capture-and-parameter bracket to
design, and no exemption for compiler-generated code — an earlier draft invented one (an "MC5")
and it is not needed once captures are inferred.

## spawn

A task's body is a block, not a closure (`conc.async/S1`), but it captures the way a
carrying closure does: the task outlives the frame that started it, so it gets its own copy
of everything the block names, and that copy lives in the task's environment, which dies
when the task does.

```rask
spawn {
    vec.push(1)  // the task's vec — carried in, the outer name is gone
}
```

The difference is CM4. A closure may run any number of times, so it can't give away what it
captured. A task block runs once — nothing can name it, so nothing can run it again — and it
may (`conc.async/S6`):

```rask
spawn { responder.respond(handler(req)) }    // the task owns `responder` and answers it
```

Carrying keeps the task memory-safe; it doesn't make the program right.

| Rule | Description |
|------|-------------|
| **SP1: A write the task never uses is an error** | Inside a task block, a write to a capture that nothing downstream puts to use is a compile error (E0896). The task is writing its own copy and the copy is about to die, so the write goes nowhere |

SP1 exists because carrying is silent for the sizes that matter least. A `Vec` capture is
moved and the outer name dies with it, which a reader can't miss; an `i64` is copied and
the outer name reads fine, so `mut count = 0` followed by `spawn { count += 1 }` used
to type-check, run, and print `0`. Memory-safe and wrong, which is the worst quadrant.

```rask
mut count = 0
spawn { count += 1 }          // error E0896 — lands on the task's copy

let total = Shared.new(0)         // the fix: one value, two holders
let t = total.clone()
spawn { with t.write() as c { c += 1 } }
```

A write the task puts to use is doing work, so it stays legal — a task that sums into a
local and returns it, or counts something for its own output, is unaffected. `join()` hands
back the block's value; it is not a write-back for captures.

"Puts to use" is stricter than "reads again", and the loop is why:

```rask
spawn {
    for i in 0..10 { total += i }     // error E0896
}
```

Every write here is read — by the next iteration. The accumulation is still thrown away,
because the only thing those reads feed is another write that goes nowhere. So a read only
counts when it reaches a use, which lets the whole chain collapse at once.

Deadness here is decidable from the block alone, which is why it's an error and not a lint:
no program wants the write it rejects.

## Error messages

**Scope-limited closure escapes [SL3]:**
```
ERROR [E0800]: use of moved value: `tags`
   |
3  |  let f = || process(tags)
   |            ^^^^^^^^^^^^^^ `tags` carried into a closure that outlives this frame
4  |  return f
5  |  print(tags.len())
   |        ^^^^ value used here after move

WHY: the closure is returned, so it outlives the frame `tags` lives in (CM1).
     It takes `tags` with it, and there is nothing left here to read.

FIX: give the closure its own copy, and keep yours:

  let f = || process(tags.clone())
```

There is no "closure cannot escape" error any more. A closure that escapes takes
what it captured; the only thing left to report is the outer name being gone,
which is the move error every other consumption prints.

**Closure consumes a capture [CM4]:**
```
ERROR [E0891]: cannot consume `c` — a closure can't give away what it captured
   |
3  |  twice(|| { c.close() })
   |        --   ^^^^^^^^^ this consumes `c`
   |        |
   |        this closure captured `c`

FIX: pass `c` in instead of capturing it — a `take` parameter:

  |take c: Conn| { … }

or, if this runs once as a task, a task block, which may consume what
it captures:

  spawn { … }
```

**Mutable capture conflict [MC2]:**
```
ERROR [mem.closures/MC2]: variable already mutably captured
   |
3  |  let a = || { x += 1 }
   |               ^ x mutably captured here — the body writes it
4  |  let b = || { x += 2 }
   |               ^ cannot capture x again

FIX: Use Shared<T> for shared mutable state:

  let x = Shared.new(0)
  let a = || x.modify(|v| v += 1)
  let b = || x.modify(|v| v += 2)
```

## Edge cases

| Case | Handling |
|------|----------|
| Carrying closure captures Copy type | Value copied; the outer name is untouched |
| Carrying closure captures move-only type | Type moved in, source invalid |
| Carrying closure captures resource type | Error (E0913): it would sit in an environment nothing can consume. Pass it as a `take` parameter; a task block may capture and consume it (`conc.async/S6`) |
| Pointing closure captures resource type | Resource borrowed; reading it is fine, consuming it in the body is an error (E0891) |
| Any closure gives away a non-Copy capture | CM4: returning it or a non-Copy field of it (E0907), or handing it to a `take` (E0891), is an error. `\|\| b.clone()` returns a copy |
| `\|take x: T\|` called twice | Each call needs its own argument; passing one value twice is the use-after-move error |
| Nested closures | Each level borrows or carries from its immediate outer scope |
| Pure closure (no captures) | Self-contained either way; nothing to decide |
| Mutable capture of a Copy type | Borrows mutably (not copied), mutations visible to caller |
| One closure to two keepers | Second use is a use-after-move (CV1); `.clone()` one of them (CV2) |
| Borrowed closure parameter stored | Error (PM6): the parameter is the caller's. `take` on the declaration |
| Carrying closure captures a pointing closure | The pointing closure's limit comes along (CV3) |
| Carrying closure captures a non-Cloneable value | Error (CV4); carry a `Shared` of it |

I had carrying closures allowed to consume a resource capture for a while: the
closure owned it, so the `close()` looked legitimate. It wasn't — `store(||
{ c.close() })` and a `store` that calls its callback twice closed one handle
twice on native. Nothing in a closure's type says "runs once", and I didn't want
one: a `take` parameter already says "this call owns this value", per call. The
one place that really runs once is a task, and its body is a block for exactly
that reason (`conc.async/S6`).

```rask
func store(take f: func(take Conn)) { … }

let c = Conn.open(1)
store(|| { c.close() })             // error[E0891]
store(|take c: Conn| { c.close() }) // fine: whoever calls it hands it a Conn
```

---

## Implementation

### Capture semantics

The ownership pass answers CM1 for every closure literal and publishes the set
(`escaping_closures`). Lowering and the interpreter both read it, so the two
backends cannot disagree about what a capture is — they did once, when each got
its own half of the rule.

A carrying closure moves non-Copy values into its environment block, and the
ownership checker marks the source consumed. A pointing closure records a shared
borrow on each captured variable; the source stays valid.

The environment slot is what makes the difference concrete, and there are three
shapes of it:

| Capture | Slot holds | A write inside the body lands on |
|---|---|---|
| Points | The variable's address (8 bytes) | The creating frame's variable |
| Carries | The variable itself | The environment — so it survives to the next call |
| Task block | A copy | The task's own state, by construction |

The carrying row is the one that's easy to get wrong. Loading the value out at
the top of the call and working on the loaded copy reads correctly and throws
every write away, so a counter closure answers 1 however many times you call it.
The environment *is* the variable's home once the closure carried it there, so
the body works through the slot's address for its whole life.

The block itself is owned like any other value (CV1): it has one holder, and the
holder's frame frees it when it ends, unless it was moved on first. The free
releases what the block carries too: a capture moved in is the environment's, so
the environment gives it back when it dies, the same way the frame would have. A
`.clone()` (CV2) builds a new block and clones each carried capture into it.

### Closure block layout

```
[block size | owned entries | entry count | flags | clone_fn | func_ptr | captured_var_0 | ...]
 ^ closure_ptr - 40                                             ^ closure_ptr
```

The closure value points at `func_ptr`. `closure_ptr + 8` is the environment pointer,
the implicit first argument to the closure function.

The five header words are on every block, stack or heap. The entries list the
captures the environment owns (CM2), by offset and kind. Dropping a closure walks
that list and releases each one, then frees the block if the heap flag is set.
`.clone()` copies the block to the heap and gives the copy its own of each entry
(CV2). When a carried capture's clone runs program code (a written clone, an
`any I` box, a closure that has a clone function, or a tuple, optional, result or
array holding one), the compiler writes a clone function for that closure and
stores it in `clone_fn`; the copy then calls it to fill each carried slot with
the value's own clone. A tuple, optional, result or array is cloned part by part
in place, so a generic `(T, i64)` works at every instance. Otherwise `clone_fn`
is null and the entries are enough. A copy the compiler makes on its own, to
keep a lent closure alive inside one it carries, copies the block without
running `clone_fn`'s program code: no `.clone()` was written there. Neither needs to know who built the closure, which is usually some other
frame.

### Heap vs. stack

Heap exactly when the closure outlives the frame that built it — returned, stored, or
handed to a `take` parameter (CM1). Everything else is a stack slot. The signature
says which: a borrowed parameter can't keep a closure (PM6, CV1), so a call never
has to be looked into to know.

This is the same question CM1 answers, and it is answered once: the closure that
outlives its frame is exactly the one that carries its captures and exactly the
one that needs a heap block. Treating a keyword as the question instead is what
made a returned closure read a popped frame.

| Escapes its frame? | Allocation | Freed by |
|---|---|---|
| No | Stack slot | The frame, on the way out |
| Yes | Heap, behind a size header | Its one holder, when that frame ends (CV1) |

The header is there because the frame that frees a closure usually isn't the one that built
it: `let tick = counter()` hands the caller a block whose capture layout only `counter` knew.

---

## Appendix (non-normative)

### Rationale

**Why inference rather than a keyword.** This went the other way first. The
objection to inferring was that the same `|x| …` would mean different things
depending on how it was used, which the reader can't see at the literal — so
`own` was introduced to say it out loud.

That objection doesn't survive contact. Inference picks between *legal* and
*rejected*, not between two meanings: when a closure escapes, pointing at its
captures is a dangling read, and when it doesn't, carrying them drops the
write-back MC4 promises. There was never a second answer for the keyword to
select, which is why omitting it printed a fix that just said to write it.

The case where two answers really did exist was a closure kept in a frame with
private state across calls — `own` there bought you a counter the caller
couldn't see. That went with the keyword. A callable with state of its own is a
struct with a method, which is how it reads anyway.

### Patterns & guidance

| Scenario | Pattern |
|----------|---------|
| Iterator adapter | `items.filter(\|i\| condition)` — points at the source, dies with the chain |
| Simple callback | `\|x\| x * 2` (pure, no captures) |
| Callback with context | `\|event\| process(context, event)` handed to a `take` parameter — carries `context` |
| Callback that consumes | `\|take item: T\|` — the caller hands each call its own value |
| Task that consumes | `spawn { … value.close() … }` — a task block runs once, so it may |
| Mutating a local | `\|x\| count += x` — the mutable capture is inferred (MC1) |
| Shared mutable state (multiple closures) | `Shared<T>` |
| Callback stored for later | Whatever stores it declares `take`, and the closure carries |
| Same callback in two places | `.clone()` for all but the last (CV2) |

**`Shared<T>` for shared mutable state:**

```rask
let counter = Shared.new(0)

button1.on_click(|event| {
    with counter.write() as c { c += 1 }
})
button2.on_click(|event| {
    with counter.write() as c { c += 10 }
})
```

### IDE integration

| Context | Ghost annotation |
|---------|------------------|
| Closure, no captures | `[inline]` |
| Pointing closure | `[borrows: name, other]` |
| Carrying closure with copies | `[copies: name (i32)]` |
| Carrying closure with moves | `[moves: name (Vec<string>)]` |
| Mutable capture | `[mutate: count]` |

### See also

- [Value Semantics](value-semantics.md) — Copy vs move (`mem.value`)
- [Borrowing](borrowing.md) — Block-scoped views and `with`-based access (`mem.borrowing`)
- [Shared, Rack and Heap](shared-rack-heap.md) — The three that hand out scoped access (`mem.shared-rack-heap`)
- [Synchronization](../concurrency/sync.md) — `Shared<T, S>`, the single-value container (`conc.sync`)
- [Racks and Links](racks.md) — a reference that can live in a field, for graph-shaped state (`mem.racks`)
- [Linearity](linear.md) — A linear value reaches a closure as a `take` parameter (`mem.linear`)
- [Heap Values](heap.md) — a `Heap<T>` is linear, so it can't be carried either (`mem.heap`)
- [Execution Model](../concurrency/async.md) — a task block runs once, so it consumes what it captures (`conc.async/S6`)
