<!-- id: conc.async -->
<!-- status: decided -->
<!-- summary: Green tasks with must-use handles, no async/await split, explicit resource declaration -->
<!-- depends: memory/ownership.md, memory/resource-types.md, memory/closures.md, memory/borrowing.md -->

# Execution Model

Green tasks with must-use handles. No async/await split — the same function works whether called from a green task or sync code. Explicit resource declaration.

## Spawn Constructs

A task's body is a block, written after the word that says what runs it:

```rask
func serve_one(server: HttpServer, handler: func(Request) -> Response) -> void or HttpError {
    let (req, responder) = try server.accept()
    spawn { responder.respond(handler(req)) }.detach()
}
```

| Rule | Description |
|------|-------------|
| **S1: Green task** | `spawn { … }` runs the block as a green task; must run with an active `using Multitasking` block in the process |
| **S2: Pooled thread** | `ThreadPool.spawn { … }` runs the block on the thread pool; must run with an active `using ThreadPool` block. `ThreadPool.spawn(requires_pool: false) { … }` doesn't: with no pool open, the block runs right there, before the spawn returns |
| **S3: Raw thread** | `Thread.spawn { … }` runs the block on a new OS thread; no runtime required |
| **S4: Must-use handle** | All spawn forms return handles that must be joined or detached — dropping one is a compile error |
| **S5: A task that leaves works on copies** | A task whose handle leaves the block that spawned it carries what its block names: a Copy value is copied, anything else is moved and the outer name is gone. A borrow can't cross (E0982; E0983 when a generic body meets a non-Copy type, including a `@copies` generic or `Lanes` that moves at that call, `type.generics/G1b`), and neither can a link or a `Local` box (`mem.ownership/T2`, `conc.sync/SH7`). A write the task never reads back is an error (E0896) — see [mem.closures](../memory/closures.md#spawn). The value both sides need is a `Shared` reached through a clone, or the block's result. A task joined where it was spawned borrows instead ([B1](#tasks-that-borrow)) |
| **S6: The block runs once** | A task block isn't a closure value: nothing can name it or run it a second time. So it may use up what it captures — answer a responder, close a file, hand a value on, return it — the way any block may. A resource it captures is the task's to consume on every path (`mem.linear/L1`). A closure never may (`mem.closures/CM4`) |
| **S7: The block's value is the result** | What the block evaluates to is what `join()` hands back. `return v` ends the task with `v`, and `try` ends it with the error, so the task's result is a `T or E`. The block is the task's whole frame, the same as a closure body is (`ctrl.flow/CF26`): the function that spawned it may have returned long before, so there is nothing further out for `return` to leave. `break` and `continue` can't reach a loop outside the block |

<!-- test: skip -->
```rask
mut (src, dst) = try open_pair()
spawn {
    ensure src.close()
    ensure dst.close()
    try copy(mutate src, mutate dst)
}.detach()

let h = spawn {
    if cancelled() {
        return 0
    }
    expensive()
}
```

I had `spawn(|| { … })` for a long time. A closure was the wrong shape: it may
run any number of times, so it can't consume what it captures, and a task that
answers a request has to. That took a second spawn (`spawn_with`, the value
passed in as a `take` parameter) to put back what the block form says for
free. The task runs once, so the body is a block.

Spawning doesn't appear in signatures. No function declares `using Multitasking` — the compiler infers which functions (transitively) need a runtime and checks callers against the current lexical scope. See [Runtime Scope](#runtime-scope) below.

```rask
func main() -> void or Error {
    using Multitasking {
        let listener = try TcpListener.bind("0.0.0.0:8080")
        ensure listener.close()

        loop {
            mut conn = try listener.accept()
            spawn { handle_connection(conn) }.detach()
        }
    }
}

func handle_connection(conn: TcpConnection) -> void or Error {
    let request = try conn.read()
    let user = try fetch_user(request.id)
    try conn.write(user.to_json())
}
```

## Tasks that borrow

A closure that stays in its frame points at what it names, and one that leaves
carries it (`mem.closures/CM1`). A task gets the same rule. If its handle is
joined in the block that spawned it, before anything else touches the handle,
the task can't outlive the frame, so it points at what it names. What runs
beside it is the code between the spawn and the join.

<!-- test: skip -->
```rask
func total(tree: Tree) -> i64 {
    match tree {
        Leaf(v) => return v,
        Node(l, r) => {
            let h = ThreadPool.spawn(requires_pool: false) { total(l) }
            let b = total(r)
            return try h.join() + b
        }
    }
}
```

| Rule | Description |
|------|-------------|
| **B1: Joined here, borrowed** | `let h = <spawn> { … }` followed, later in the same block, by `h.join()` as the handle's only use: the task points at what its block names, as a closure that stays does. Nothing is copied or moved in. The join has to run whenever its statement does: not after `&&`, `\|\|` or `??`, not in a branch, a loop or a closure. Nothing between the spawn and the join may leave the block with the task still running: a `try` there is an error (E0881). Either keep the fallible result in a variable, join, then `try` it, or catch the error and end the task before returning: `h.cancel()` followed, in the same block, by nothing that names `h` and then a `return`. Such a cancel is the one other use the handle may have, since that path never reaches the join. `ensure h.join()` doesn't cover it: an `ensure` runs on every path, the join's included, so it's a second use of the handle and the task carries instead ([S5](#spawn-constructs)). The value a `match` or `if` tests runs first, so `match h.join() { … }` counts. A block that consumes something it names (hands it to a `take` parameter, calls a `take self` method on it, returns it, moves it into a binding) carries instead, since a task may use up what it carried in (S6). So does anything else done with the handle (stored, passed, detached) ([S5](#spawn-constructs)) |
| **B2: No conflicts** | If the task writes a place, the code before its join may not read or write it, and the other way round. Giving a value away counts as writing it, and so does calling, or handing on, a closure that writes. Places are compared by path, so `p.x` and `p.y` are separate and `p` overlaps both. Two ranges of one source are separate when `type.arrays/AR8` can show it at compile time (`v[..h]` and `v[h..]`), and two `with` bindings always are (`type.arrays/AR9`). Both may read the same thing (E0960). In the statement holding the join, what's written to the join's left runs before it |
| **B3: One side for what stays on one thread** | A `Local` box, a `@local` value (`mem.resources/RL3`), or a value holding either, may be named by the task or the code beside it, not both (E0961). So may a function value taken from a field, a container or a call: two of those can be the same closure lent twice, or a closure and its `.clone()`, which points at the same captures (`mem.closures/CV2`), and nothing says whether it writes what it captured. Racks and links are the exception (`mem.racks/RK16`) |
| **B4: Function values are checked where they're passed** | A task may call a function-typed parameter. Whoever calls the function is checked instead: the same closure passed where the function may run it twice at once, when it writes what it captured, or two arguments where one writes what the other touches, is an error at the call (E0964). A declared function captures nothing and always passes. A call through a function-typed parameter is followed to what each caller passes: a declared function or a closure literal by what its body runs at once, anything else as though it may run every function argument beside every argument. An argument local to the function making the call is checked there in that cautious way. A name bound more than once is followed by none of its bindings. A closure's `.clone()` counts as the closure itself, since it points at the same captures |
| **B5: A panic waits for the task** | If the spawning code panics before the join, the unwind cancels the task and waits for it before any frame goes: the task still points into them. The cancel wakes a task parked in a receive or send (CN3), so a task waiting on a send the dying code never reached doesn't hold the unwind forever. The cancel reaches whatever the task is joining too (CN6), so one parked joining a task of its own doesn't hold the unwind either. Its result and any panic are dropped. A borrowing task needs no `ensure` (E0882 doesn't apply) |
| **B6: A worker's join may run the task** | A pool worker that joins a pooled task nobody has started runs it itself. A worker then only waits for a task another thread is running, so recursive spawn-and-join can't deadlock a small pool. Any other thread waits, so the pool never runs more tasks at once than it has workers |

B2 is what makes the schedule not matter. Running the task first, running it
beside the code before the join, or running that code first all give the same
answer. That's why `requires_pool: false` may run the block on the spot: a
library can split its work without making every caller open a pool, and runs
in order when nobody did.

Racks are the exception to B3: the task and the code beside it may both name
one rack, its links and values holding them, as long as both only read it.
Structural changes go into a `Staged<T>` buffer that the rack applies after
the join (`mem.racks/RK16`–RK21).

Two halves of one `Vec` go through `with`: `with v[..h] as a, v[h..] as b`
lends both at once, and a task can take either (`type.arrays/AR8`, AR9).
`ThreadPool.each_part` does the same for many parts (`type.arrays/AR10`).

## Must-Use Handles

| Rule | Description |
|------|-------------|
| **H1: Must consume** | Every spawn form returns `Handle<T>`, which must be joined or detached — compile error if unused |
| **H2: Join** | `h.join()` waits for result, returns `T or JoinError`, consumes handle |
| **H3: Detach** | `h.detach()` opts out of tracking (fire-and-forget), consumes handle |
| **H4: Cancel** | `h.cancel()` requests cooperative cancellation, waits for exit, returns `T or JoinError`: what the body returned, or its panic |
| **H5: One handle type** | A green task, a pooled job and an OS thread all hand back the same `Handle<T>`. What ran the work is the spawn call's business; the caller only ever waits, lets go, or asks it to stop |

<!-- test: skip -->
```rask
// Propagate errors
let h = spawn { compute() }
let result = try h.join()

// Panic on task failure
let h = spawn { work() }
h.join()!

// Handle explicitly
let h = spawn { fallible_work() }
match h.join() {
    T as val                   => process(val),
    JoinError.Panicked(msg)    => println("task panicked: {msg}"),
}

spawn { background_work() }.detach()

spawn { work() }  // ERROR [conc.async/H1]: unused Handle
```

### Handle API

<!-- test: skip -->
```rask
@resource
struct Handle<T> { }

extend Handle<T> {
    func join(take self) -> T or JoinError
    func detach(take self)
    func cancel(take self) -> T or JoinError
}

enum JoinError {
    Panicked(string),  // task panicked with message
}
```

I had `TaskHandle` and `ThreadHandle` for a long time. They did the same three
things, and the split meant every piece of code that holds handles had to pick
one or be written twice. So there is one.

## Multiple Tasks

| Rule | Description |
|------|-------------|
| **M1: Join each** | A fixed set of tasks is joined handle by handle |
| **M2: Handle group** | `Handles<T>` holds handles for a count known only at run time: `new()`, `add(h)`, `join_all()`, `detach()`. `join_all` gives one `T or JoinError` per handle in add order; `detach` lets them all run on. The group is linear like the handles it holds: joined or detached exactly once |
| **M3: Plain Rask** | `Handles<T>` is written in Rask (`stdlib/async.rk`): a linked list built from an enum and `Heap`. A group of any other linear type is written the same way |

<!-- test: skip -->
```rask
let h1 = spawn { work1() }
let h2 = spawn { work2() }
let a = try h1.join()
let b = try h2.join()

mut pages = Handles<Page>.new()
ensure pages.detach()
for url in urls {
    pages.add(spawn { return fetch(url) })
}
let results = pages.join_all()
```

The group has no `spawn` of its own. `add` takes a handle from any spawn form,
so one method covers tasks, threads and pool jobs, and the spawn stays visible
at the call site.

I dropped the free `join_all(a, b)` and `select_first(a, b)`. A call that takes
any number of handles and hands back a tuple of their results can't be declared
in Rask, and the `Vec<Handle<T>>` version couldn't be called when a `Vec`
couldn't hold a linear value. It can now (`mem.resources/RC1`), but joining
two handles is two lines, and a loop is what `Handles` is for. Racing tasks for the first result is still open; a
channel both send to covers it today.

## Runtime Scope

`using Multitasking(config) { ... }` is a block that opts the program into concurrency. It does not appear on function signatures — only as a block, typically near the top of `main`.

| Rule | Description |
|------|-------------|
| **C1: Single active runtime** | At most one `using Multitasking` block is active in the process at any time. Entering a second while one is active is an error |
| **C2: Process-global visibility** | While the block is active, every thread in the process can `spawn` — the runtime lives in a process-global slot |
| **C3: Block-scoped lifetime** | The runtime starts on block entry and shuts down on block exit. No refcounting, no persistence across blocks |
| **C4: Drain on exit** | Normal block exit waits for all tasks (including detached ones) to finish before returning. Panic-unwinding the block signals cancellation to remaining tasks without draining them (see edge cases) |
| **C5: Sequential blocks OK** | After one block exits cleanly, another may be opened (new runtime, possibly different config). Non-overlapping only |
| **C6: Libraries don't install runtimes** | Only application code opens `using Multitasking`. Libraries `spawn` assuming the caller already did. Violation triggers C1's nesting error |

`workers: n` is how many tasks may be *running*, not a cap on threads. A task
blocked in `join` isn't running anything, so it doesn't hold a slot — without
that, `workers: 1` plus one nested spawn+join had nobody left to run the inner
task and hung.

All three runtimes read it that way: the green scheduler starts a replacement
worker for as long as a join lasts, and the two thread-backed ones (off Linux,
and the interpreter) hold n slots that a task takes before it runs and gives up
while it waits. Reusing a blocked worker's thread needs the fiber switch; until
then a nested join costs a thread per level, and the green scheduler reports a
deadlock rather than growing past 32 of them.

`using ThreadPool(config) { ... }` works the same way for CPU-bound pools. The two can be combined with `using Multitasking, ThreadPool { }` (installs both; teardown in reverse order on block exit).

<!-- test: parse -->
```rask
func main() {
    using Multitasking(workers: 4) {
        // every spawn below, on any thread, uses this runtime
        // body
    }
    // block exit: all spawned tasks drained, runtime shut down
}
```

### Checking for a runtime

"Is there a runtime?" is a **runtime check with a static fast path.** `spawn` reads the process-global runtime slot and panics if it's empty — that's the check that always holds. On top of it, the compiler proves the common cases ahead of time and reports them as compile errors, so most missing-scope bugs never reach a running program. Dynamic dispatch is where the static path gives up.

The static path works from inference: the compiler figures out which functions transitively reach `spawn` through their call graph. That inference is **internal compiler metadata** — users write no annotations on signatures.

| Rule | Description |
|------|-------------|
| **CC1: Direct spawn check** | A lexical `spawn { }` outside any `using Multitasking` block, or `ThreadPool.spawn { }` outside any `using ThreadPool` block, in a function nothing calls — the entry point, a `test` block, a `@test` function → compile error at the spawn |
| **CC2: Inferred-requirement check** | A call to any function inferred as requiring a runtime, lexically outside any block installing that runtime → compile error at the call |
| **CC3: Runtime check** | The check the other two are an optimization of. Where the call target isn't statically known — a closure stored and called across block boundaries, interface-object dispatch, FFI calling in — the spawn finds the slot empty and panics with a clear message |

The three apply to both runtimes alike, each checked against its own block: a `using Multitasking` doesn't satisfy `ThreadPool.spawn`, nor the reverse. A task's block runs under the runtime that accepted it, so a `spawn` inside `spawn { }` needs nothing more, and a `ThreadPool.spawn(requires_pool: false)` with the literal `false` needs no block (S2).

CC1 and CC2 split by *who has to open the block*, not by how far away the `spawn` is. A function that spawns and leaves the scope to its caller is the normal shape — `http.serve` spawns per connection — so blaming its definition would make it unwritable. The error goes to the call site, which is where the block belongs. CC1 is what's left: a root nothing calls, so there is no call site to point at.

So the honest summary: direct calls and ordinary call chains are caught at compile time; anything reached through a stored closure, an `any Interface`, or an FFI entry point is caught on the first `spawn`, at runtime. A program can't spawn without a runtime either way — what varies is whether you find out before or after you run it.

Inference is invisible in source: writing or reading a function's body never involves Multitasking annotations. Users see the compile error at the **call site** ("calling `X` requires a `using Multitasking` scope; `X` needs it because it calls `spawn` at `f.rk:42`"), not at the definition.

## I/O Model

| Rule | Description |
|------|-------------|
| **IO1: Transparent pausing** | Stdlib I/O pauses the task, not the thread — no `.await` needed |
| **IO2: Sync fallback** | Outside any `using Multitasking` block, I/O blocks the calling thread |

```rask
func process_file(path: string) -> Data or Error {
    mut file = try File.open(path)
    let contents = try file.read_bytes()
    parse(contents)
}
```

I/O flow: function calls stdlib → stdlib issues non-blocking syscall → scheduler parks task → other tasks run → I/O completes → task wakes. IDEs show pause points as ghost annotations: `⟨pauses⟩`.

## Join Semantics

| Rule | Description |
|------|-------------|
| **J1: Context-dependent** | `.join()` pauses the green task (scheduler runs others) or blocks the thread (sync mode) |

| Calling from | `.join()` behavior |
|--------------|-------------------|
| Green task | Pauses task (scheduler runs others) |
| Sync mode | Blocks thread |

**Error handling:**
```rask
try h.join()          // propagate JoinError
h.join()!             // panic if task panicked
match h.join() { }    // explicit handling
```

## Cancellation

| Rule | Description |
|------|-------------|
| **CN1: Cooperative** | Cancellation sets a flag; the work checks `cancelled()`. Same for a task, a pooled job and an OS thread: `cancelled()` reads the flag of whichever one is running it |
| **CN2: Ensure runs** | `ensure` blocks always run, even on cancellation |
| **CN3: A cancel ends a wait** | A task parked in a channel `receive` or `send`, a `sleep`, or a socket call wakes when it's cancelled, and the call returns `Cancelled`: `ReceiveError.Cancelled`, `SendError.Cancelled`, `SysError.Cancelled`, `IoError.Cancelled`. A call that doesn't need to wait completes: a value already in the channel is received. Lock waits keep waiting, since what they wait for ends by its own code anyway. A join keeps waiting too, but hands the cancel on to the task it joins (CN6) |
| **CN6: A cancel reaches what the task waits for** | A cancelled task's join cancels the task it joins before waiting for it, and a join already waiting when the cancel comes hands it on then. That task's joins do the same. So a cancel reaches everything the cancelled task is still waiting to finish, however it was spawned: a borrowing task, a `Handles` set, a handle passed to a helper, a pool job or a thread. A task it never joins (detached, or whose handle it gave away) isn't reached; whoever holds that handle cancels it |
| **CN4: No kill at pause points** | Cancellation never terminates a task at a suspension point. A cancelled task always resumes and exits through its own control flow — the flag check or the `Cancelled` error return. Preemption pauses tasks, never kills them |
| **CN5: The body's ending is the answer** | `cancel()` and `join()` return what the body returned, or its panic. Cancellation is not a third way to end: a body that stops early says so in its own return type |

CN4 is what keeps invisible suspension safe around locks: a lock held across a pause is released only by the holder's own block exit or panic unwind — there is no third "died while suspended" path (`ctrl.panic/LK4`).

<!-- test: skip -->
```rask
let h = spawn {
    let file = try File.open("data.txt")
    ensure file.close()

    mut done = 0
    while !cancelled() {
        do_work()
        done += 1
    }
    return done
}

sleep(5.seconds)!
let finished = try h.cancel()   // how far it got
```

A cancel reaches a task that is waiting, not only one that polls: the wait
ends with `Cancelled`, and the task carries on through its own code. Without
that, `cancel()` on a task parked in a receive waited forever.

`JoinError.Cancelled` used to exist, and `cancel()` answered with it whatever
the body did. That threw away a value the task had already produced, and when
that value is linear (a `File`, a `Handle`), nothing could close it. A body
that sees `cancelled()` returns like any other; if the caller needs to tell
"stopped early" from "finished", the body's return type says so.

## Channels

| Rule | Description |
|------|-------------|
| **CH1: Non-linear** | `Sender<T>` and `Receiver<T>` can go out of scope without explicit close |
| **CH2: Buffered/unbuffered** | `Channel<T>.unbuffered()` (sync) or `Channel<T>.buffered(n)` (async buffer) |
| **CH3: Close on scope exit** | When the last sender goes out of scope the channel closes for receiving once drained; when the last receiver does, sends fail. Errors are silently ignored |
| **CH4: Explicit close** | `tx.close()` / `rx.close()` return `Result` for error handling. Closing one clone ends that end only; the channel closes when its last clone on that side is gone |
| **CH5: A clone competes** | Both ends clone. Every clone of a `Receiver` takes from the same stream: each value goes to exactly one receiver, whichever asks first. A clone never broadcasts. Values leave in the order they were sent; which receiver takes each one is unspecified |

<!-- test: skip -->
```rask
mut (tx, rx) = Channel<Message>.buffered(100)

let producer = spawn {
    for msg in generate_messages() {
        try tx.send(msg)
    }
}

let consumer = spawn {
    loop {
        let msg = rx.receive() catch _ => break    // closed and drained
        process(msg)
    }
}

try producer.join()
try consumer.join()
```

### Channel Operations

| Operation | Returns | Description |
|-----------|---------|-------------|
| `tx.send(val)` | `void or SendError` | Send value, pauses/blocks if full |
| `rx.receive()` | `T or ReceiveError` | Receive value, pauses/blocks if empty |
| `tx.close()` | `void or CloseError` | Explicit close with error handling |
| `rx.close()` | `void or CloseError` | Explicit close with error handling |
| `tx.try_send(val)` | `void or TrySendError<T>` | Non-blocking send. `take`s the value; a full or closed channel hands it back inside the error, untouched (a rack in it keeps its links, `mem.racks/RK24`) |
| `rx.try_receive()` | `T or TryReceiveError` | Non-blocking receive |

### Buffered Items on Close

| Scenario | Behavior |
|----------|----------|
| Sender closed, buffer has items | Items remain — receivers can drain |
| All senders closed | Channel closed for writing, readable until empty |
| One receiver closed, others remain | The others keep draining |
| Last receiver closed, buffer has items | Items discarded (lost) |
| All receivers closed | Senders get a `Closed` error on next send |

**CH5 (a pool of workers on one channel):** Go's most common pool, N workers draining one jobs
channel, is a clone per worker.

<!-- test: run | 5050 -->
```rask
import async.{Channel, Receiver}

func worker(take jobs: Receiver<i64>) -> i64 {
    mut sum = 0
    loop {
        let j = jobs.receive() catch _ => break
        sum += j
    }
    return sum
}

func main() {
    using Multitasking {
        let (tx, rx) = Channel<i64>.buffered(16)
        let r2 = rx.clone()
        let a = spawn { return worker(rx) }
        ensure a.cancel()
        let b = spawn { return worker(r2) }
        ensure b.cancel()
        for i in 1..=100 { tx.send(i)! }
        tx.close()!
        println("{a.join()! + b.join()!}")
    }
}
```

A clone is another consumer of the same stream, not a copy of it. That matters for a receiver that
fires once: cloning `Timer.after(…)` or `os.signals(…)` into N workers wakes one of them. To tell
every worker to stop, close the jobs channel or cancel the tasks.

## Error Messages

```
ERROR [conc.async/H1]: unused Handle
   |
12 |  spawn { work() }
   |  ^^^^^^^^^^^^^^^^ Handle must be joined or detached
```

```
ERROR [conc.async/CC1]: `spawn` needs a `using Multitasking { }` scope
   |
5  |  spawn { fetch(url) }
   |  ^^^^^^^^^^^^^^^^^^^^^^^^ no block installs a runtime for this task

FIX: wrap the caller chain in `using Multitasking { ... }`, typically near main:

    func main() {
        using Multitasking {
            spawn { fetch(url) }.detach()
        }
    }
```

```
ERROR [conc.async/CC2]: calling `fetch_page` requires a Multitasking scope
   |
12 |  fetch_page(url)
   |  ^^^^^^^^^^ this function transitively requires a runtime
   |
NOTE: `fetch_page` reaches `spawn` at stdlib/http.rk:42

FIX: wrap the caller chain in `using Multitasking { ... }`.
```

```
RUNTIME PANIC: spawn with no active `using Multitasking` scope

This can happen when:
  - A closure containing a spawn is stored and called outside a block
  - An interface object dispatches to an impl that spawns
  - FFI calls back into Rask outside any scope

Install a `using Multitasking { ... }` block that encloses the call.
```

```
ERROR [conc.async/B2]: a task and the code before its join both touch `count`, and one writes it
   |
 3 |  let h = ThreadPool.spawn { count += 1 }
   |                             ^^^^^ written here
 4 |  print(count)
   |        ----- read here, maybe at the same time
   |
FIX: give the task its own variable and combine the results after the join
WHY: the task may run at the same time as the code before its join, so a
     write on one side and a read on the other is a data race.
```

```
ERROR [conc.async/B4]: these arguments may run at the same time, and they race
   |
 5 |  both(tick, tick)
   |       ^^^^  ---- may run while this one does
   |       `tick` runs twice at once and writes what it captured
   |
FIX: pass closures that touch different variables, or one that only reads
WHY: `both` runs one in a task and the other beside it, which may be on
     different threads.
```

## Edge Cases

| Case | Rule | Handling |
|------|------|----------|
| Direct `spawn` in a root (entry point, `test` block, `@test` function) outside any block | CC1 | Compile error at the `spawn` |
| Direct `spawn` in an ordinary function | CC2 | No error here — reported at each call site outside a block |
| Call to function transitively reaching `spawn`, outside any block | CC2 | Compile error at the call |
| Closure stored / interface object dispatch reaches `spawn` outside a block | CC3 | Runtime panic — target not statically known |
| `.join()` on cancelled task | H2, CN5 | Returns what the body returned when it stopped, or its panic |
| Cancelled while joining | CN6 | The joined task is cancelled too, and so on down; the join returns once it ends |
| Cancelled while parked on I/O | CN3, CN4 | Task resumes; the pending operation returns `Cancelled`; task exits via its own control flow, ensures run |
| Cancelled while holding a lock | CN4 | No forced release — the lock releases when the task's own exit path leaves the block (`ctrl.panic/LK4`) |
| Panic-unwind of `using` block with tasks still pending | C4 | Cancellation signalled, no drain. A task that never reaches another check point never runs again — its ensures are skipped and locks it held stay held. Teardown of a dying runtime, not a state the program continues from |
| Channel send after all receivers closed | CH3 | Returns `Closed` error |
| Cancelled while an unbuffered send waits for its receiver | CN3 | The offer is withdrawn and `send` returns `Cancelled`, unless a receiver already took the value, in which case it was sent |
| Cancelled while `select` waits | CN3 | Ends with `SelectError.Cancelled` (conc.select/CL4) |
| Nested `using Multitasking` blocks | C1 | Error — second `enter` aborts (compile error if lexically nested, runtime panic otherwise) |
| Library opens `using Multitasking` while app already did | C6 | Falls under C1 — runtime panic |
| Test block spawns | C6 | Tests are application code — the test opens its own `using Multitasking { }`; the runner serializes runtime-holding tests to respect C1 (`std.testing/T17–T19`) |
| Detached task outlives `using` block body | C4 | Block exit still drains detached tasks. Truly outliving the block is impossible |

---

## Appendix (non-normative)

### Rationale

**S4 (must-use handles):** I wanted compile-time tracking of spawned tasks. Go's fire-and-forget `go` is ergonomic but loses track of goroutines — forgotten tasks are silent bugs. Must-use handles make the choice explicit: `.join()` or `.detach()`. (In type theory these are called "affine types" — values that must be used at most once.)

**IO1 (transparent pausing):** No async/await split means no ecosystem split. The same function works whether called from a green task or sync context. IDEs show pause points — transparency through tooling, not syntax.

**CH1 (non-linear channels):** Channels aren't `@resource` types. Fire-and-forget patterns (`.detach()` tasks) would require close ceremony. Go's channels drop without explicit close. Matches `ensure` philosophy — explicit handling available, implicit path simple.

### Comparison with Go

| Aspect | Go | Rask |
|--------|-----|------|
| Spawn syntax | `go func()` | `spawn { }.detach()` |
| Track tasks | Manual (WaitGroup) | Compile-time (must-use handles) |
| Forgotten tasks | Silent | Compile error |
| Async/sync split | No | No |

### Channel Error Types

<!-- test: parse -->
```rask
enum SendError { Closed, Cancelled }
enum ReceiveError { Closed, Cancelled }
enum CloseError { AlreadyClosed, FlushFailed }
enum TrySendError<T> { Full(T), Closed(T) }
enum TryReceiveError { Empty, Closed }
```

### Architecture

```
┌─────────────────────────────────────────────────┐
│                  Multitasking                    │
│  ┌──────────┐ ┌──────────┐ ┌──────────┐        │
│  │ Thread 1 │ │ Thread 2 │ │ Thread N │        │
│  │   ◇◇◇◇   │ │   ◇◇◇◇   │ │   ◇◇◇◇   │        │
│  └──────────┘ └──────────┘ └──────────┘        │
└─────────────────────────────────────────────────┘
  ◇ = green task (concurrent, interleaved)
```

### Metrics Validation

| Metric | Target | This Design |
|--------|--------|-------------|
| TC (Transparency) | >= 0.90 | `using Multitasking { ... }` block visible at application entry; spawns visible at callsite |
| ED (Ergonomic Delta) | <= 1.2 | Close to Go ergonomics |
| SN (Syntactic Noise) | <= 0.30 | No `.await`, no boilerplate |
| MC (Mechanical Correctness) | >= 0.90 | Must-use handles catch forgotten tasks |

### See Also

- `conc.select` — select and multiplex
- `conc.sync` — synchronization primitives
- `mem.resources` — `@resource` types and `ensure` cleanup
