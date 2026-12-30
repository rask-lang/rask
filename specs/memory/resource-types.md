<!-- id: mem.resources -->
<!-- status: decided -->
<!-- summary: @resource marks struct types as linear — must be consumed exactly once -->
<!-- depends: memory/linear.md, memory/ownership.md, control/ensure.md -->
<!-- implemented-by: compiler/crates/rask-interp/ -->

# Resource Types

`@resource` marks a struct type as **linear** — every value of that type must be consumed exactly once. You can't forget to close a file or commit a transaction; the compiler enforces it.

The consume-exactly-once rules live in [`mem.linear`](linear.md) and apply identically to `@resource` structs, `Heap<T>`, and linear elements in pools. This spec describes the `@resource` annotation and the patterns specific to I/O handles and transactions.

## Declaration

<!-- test: parse -->
```rask
@resource
struct File {
    handle: RawHandle
    path: string
}

@resource
struct Connection {
    socket: RawSocket
    state: ConnectionState
}
```

`@resource` on an interface makes its box linear instead: `any I` must be consumed through one of `I`'s `take self` methods, whatever type it holds (`type.interfaces/TR20`).

## Consumption Rules

`@resource` values follow the linearity rules `mem.linear/L1–L8`. This table restates them in `@resource` context with the rule identifiers they're cited by in other specs:

| Rule | Citation | Description |
|------|----------|-------------|
| **R1** | `mem.linear/L1` | Must be consumed before scope exit |
| **R2** | `mem.linear/L2` | Cannot be consumed twice |
| **R3** | `mem.linear/L3` | Can borrow for reading without consuming |
| **R4** | `mem.linear/L4` | Registering with `ensure` counts as consumption commitment |
| **R6** | `mem.linear/L7` | Nothing may stand between acquiring the resource and committing its cleanup |
| **EO1** | `mem.linear/L7` | `ensure` bodies run LIFO, so a resource derived from another has its `ensure` registered **second** — the source order reads backwards from the run order. That order is the only one L7 permits: deriving from a resource is a statement in that resource's window, so the dependency's `ensure` has to come first. Registered the other way round, the dependency would be torn down while its dependent is still live |

A resource is consumed by calling a method with `take self`, passing to a `take` parameter, or explicit consumption (e.g., `file.close()`).

<!-- test: skip -->
```rask
@resource
struct File { ... }

extend File {
    func close(take self) -> void or Error {
        // ... close logic ...
    }

    func read(self, mutate buf: [u8]) -> usize or Error {
        // ... read logic (non-consuming) ...
    }
}
```

<!-- test: parse -->
```rask
func process() -> void or Error {
    let file = try File.open("data.txt")
    let data = try file.read_text()
    try process_data(data)
    try file.close()                          // Consumed
    return
}
```

**Forgetting to consume (L1):**
<!-- test: compile-fail: ownership -->
```rask
@resource
struct DbConn {
    handle: i32
}

extend DbConn {
    func open(path: string) -> DbConn or Error {
        return DbConn(handle: 1)
    }

    func read_text(self) -> string or Error {
        return "data"
    }

    func close(take self) -> void or Error {
        return
    }
}

func bad() -> void or Error {
    let conn = try DbConn.open("data.txt")
    let data = try conn.read_text()
    return
    // ERROR: conn not consumed before scope exit
}
```

**Double consumption (L2):**
<!-- test: compile-fail: ownership -->
```rask
@resource
struct DbConn {
    handle: i32
}

extend DbConn {
    func open(path: string) -> DbConn or Error {
        return DbConn(handle: 1)
    }

    func close(take self) -> void or Error {
        return
    }
}

func also_bad() -> void or Error {
    let conn = try DbConn.open("data.txt")
    try conn.close()
    try conn.close()    // ERROR: conn already consumed
    return
}
```

## The `ensure` Statement

`ensure` commits to consuming a resource at scope exit, satisfying L1 immediately.

| Phase | What happens |
|-------|--------------|
| Registration | `ensure file.close()` marks `file` as "consumption committed" |
| During scope | `file` can be borrowed (read/mutate) but not consumed |
| Scope exit | `ensure` block runs, consuming `file` |

<!-- test: parse -->
```rask
func process() -> void or Error {
    let file = try File.open("data.txt")
    ensure file.close()        // Consumption committed

    let header = try file.read_header()
    try validate(header)       // Can use try freely

    let body = try file.read_body()
    try transform(body)

    return
    // ensure runs: file.close() called
}
```

**Error handling in `ensure`:** If the ensured operation returns `T or E`, errors are logged (debug mode), accumulated if multiple ensures fail, and returned as the scope's error if no explicit return.

<!-- test: parse -->
```rask
func risky() -> void or Error {
    let file = try File.open("data.txt")
    ensure file.close()        // May fail

    try risky_operation()         // If this fails, ensure still runs

    return
}
// If risky_operation() fails: file.close() runs, then try propagates
// If file.close() fails: that error is returned
```

## Resources + Error Paths

`ensure` bridges resources with error handling: commit to cleanup early, then use `try` freely.

<!-- test: parse -->
```rask
func process(path: string) -> Data or Error {
    let file = try File.open(path)
    ensure file.close()        // Guarantees consumption on any exit

    let header = try file.read_header()  // Early return? ensure runs
    if !header.valid {
        return InvalidHeader      // ensure runs, file closed
    }

    let data = try file.read_body()      // Early return? ensure runs
    return data                           // Normal exit: ensure runs
}
```

## Resources in Error Types

When the caller needs the resource for recovery/retry, return it in the error type.

<!-- test: skip -->
```rask
enum FileError {
    ReadFailed(file: File, reason: string),
    WriteFailed(file: File, reason: string),
}

func read_config(file: File) -> Config or FileError {
    let data = if file.read_text() ? as d { d } else as reason {
        return FileError.ReadFailed(file, reason)
    }

    let config = try parse(data)
    try file.close()
    return config
}
```

| Pattern | When to use |
|---------|-------------|
| Resource in error type | Caller needs the resource for recovery/retry |
| `ensure` | Cleanup is always the same (just close it) |
| Hybrid | Different cleanup depending on error type |

## Resources in Collections

| Rule | Collection | Resource allowed? | Reason |
|------|------------|-------------------|--------|
| **RC1** | `Vec<Resource>` | Yes, and the `Vec` is owed | It must be consumed like the resources in it: moved, or `consume`d |
| **RC2** | `Rack<Resource>` | Yes, and the `Rack` is owed | Same as `Vec`. `take(link)` hands a node back (`mem.racks/RK22`) |
| **RC3** | `Map<K, Resource>` | Yes, and the `Map` is owed | Same as `Vec`. `insert` hands back the value it replaces, so that one is owed too |
| **RC4** | `Resource?` | Yes | Must match and consume |
| **RC5: Nothing loses an element** | `Vec`, `Map`, `Rack` | | A method that would drop an element (`clear`, `remove_where`, writing over `v[i]`, a rack's `delete`) or hand out a copy of one (`get`, `first`, `clone`, a rack's `snapshot`) is refused, and so is a `for` over `take_all()`, which drops the rest on an early exit. The method says which it does (`@drops_elements`, `@copies_elements`); the element's linearity rules it out. A generic body is checked against each type it's called with |
| **RC6: No fixed arrays** | `[Resource; N]` | No | Nothing moves one element out of an array, so the array could only be dropped whole. Refused wherever the type turns up, nested ones included: `[Pair; 3]` where `Pair` has a resource field, `[Vec<File>; 2]`, a `Heap` of one, and `Box<File>` when `Box<T>` has a `[T; 2]` field. Use a `Vec` (E0860) |

A container of things that must be consumed must be consumed itself, the way a
`Heap` must. Elements come out one at a time with `pop` and `remove`, which hand
the element back, and `consume` takes the lot. The `ensure` that commits the
container (L7) is a `consume`, and the drain that wants to hear about each
failure is a `pop` loop:

<!-- test: skip -->
```rask
func close_all(take files: Vec<File>) -> void or Error {
    ensure files.consume(|take f| f.close())
    while files.pop()? as f {
        try f.close()
    }
}
```

If the third `close` fails, `try` leaves and the rest are still in `files`, so
the `ensure` closes them. A normal exit hands the `ensure` an empty vector.
`consume` hands over every element even after one fails, and answers with the
first failure, so `try files.consume(|take f| f.close())` closes them all and
reports one. A consumer that can't fail (`|take h| drop(h)`) makes a call that
can't either (`type.errors/ER49`). A
`mutate` parameter needs neither: what the loop doesn't drain is still the
caller's.

`for f in files.take_all()` reads better and is refused (RC5): the loop owns the
drained vector, and a `try` out of it drops what's left.

Looking is fine. `for f in files`, `with files[i] as f` and `files.read(i, …)`
lend an element where it lives.

A rack is the container to reach for when more than one thing needs the same
resource. The rack owns it and the others hold a `Link`, which reads the node
where it lives and can't consume it. `rack.take(link)` is the one way out, and
it sets every other link to `none` on the way (`mem.racks/RK22`). The `ensure`
is the same `consume`:

<!-- test: skip -->
```rask
mut conns: Rack<Connection> = Rack.new()
ensure conns.consume(|take c| c.close())
let a = conns.insert(try Connection.open(addr))
try a.send(request)              // through the link, in place
try conns.take(a).close()        // out of the rack, and closed
```

The cost is at the other holders. A link kept in a field is optional
(`mem.racks/RK7`), so a struct that keeps one looks before every use, even when
the connection lives as long as `main` and the `none` arm can't happen:

<!-- test: skip -->
```rask
struct Users { db: Link<Connection>? }

extend Users {
    func find(self, id: i64) -> User or DbError {
        if self.db? as db { return try db.query_one(FIND, id) }
        return DbError.Closed
    }
}
```

Passing the connection as a parameter has no such check. Reach for the rack
when the holders really do outlive the call.

## Staying on one task

A resource moves to another task like any value: `spawn` takes it, the frame
it left can't name it any more, and one owner means one task at a time. That
is enough for a handle that isn't thread-safe. It isn't enough for handles
that share state the compiler can't see: a statement and its database
connection, a widget and its window. Each is its own value, so nothing stops
one of them moving while the other stays, and then two tasks are inside the
same C object.

| Rule | Description |
|------|-------------|
| **RL1: `@local` stays on its task** | A struct or enum declared `@local` can't be moved to another task, wherever it sits: the value itself, a field, an option or enum payload, a container element or rack node, a channel end that carries it, a closure capture, or inside a locking `Shared`. It is refused exactly where a `Shared<T, Local>` is (`conc.sync/SH7`), for the same reason: it reaches state no lock guards. An interface may be declared `@local` too: `any I` of it is refused in the same places, and a task-bound value converts only to such an `any` (`type.interfaces/TR17`) |
| **RL2: It restricts, it promises nothing** | `@local` needs no `unsafe`. It only removes programs. It goes on any struct, enum or interface, with or without `@resource` |
| **RL3: One task at a time, not one thread** | A task the frame waits for may borrow a `@local` value, as long as the code beside it and every other such task name none (`conc.async/B3`). So no two tasks are ever inside `@local` state together, but the borrowing task runs on another thread while the owner waits |

<!-- test: skip -->
```rask
@resource
@local
struct Connection { raw: *u8 }

@resource
@local
struct Statement { raw: *u8 }

func worker(take stmt: Statement) -> Handle<void> {
    return spawn { stmt.step() }      // error: `Statement` is `@local`
}
```

Mark every type in the family. A statement made from a `@local` connection is
only kept beside it if `Statement` says so too.

The mark is coarse. A `Session` that owns the connection and every statement
made from it could move whole, safely, and is refused anyway. A pool of
`@local` connections behind a `Shared` can't be handed to request tasks either:
one task owns them and the others ask it over a channel. A handle that is safe
on any thread as long as one task has it at a time doesn't want the mark.

RL3 is the rule a C library means by "one thread at a time per handle", which
is what SQLite, libcurl easy handles and most parsers ask for. It is not
thread affinity. A handle that must only ever be touched from the thread that
made it (a window, a GL context) isn't covered, nor is state a library keeps
per thread, nor an API that only works on the main thread. Keep those on
`main` or a `Thread.spawn` of their own, and don't lend them to a task.

I chose the `Local` box's rule over affinity because it was already there:
one check, one runtime flag, one thing to learn. Affinity would refuse the
borrow too, which is the one way a `@local` value gets used in a parallel
section at all.

## Error Messages

**Resource not consumed [L1]:**
```
ERROR [mem.linear/L1]: resource not consumed before scope exit
   |
3  |  let file = try File.open("data.txt")
   |        ^^^^ File created here
8  |  }
   |  ^ scope ends without consuming file

WHY: @resource types must be explicitly consumed. They cannot be silently discarded.

FIX: Consume with a method or register with ensure:

  try file.close()           // Explicit consumption
  ensure file.close()        // Deferred consumption
```

**Double consumption [L2]:**
```
ERROR [mem.linear/L2]: resource already consumed
   |
5  |  try file.close()
   |      ^^^^ consumed here
6  |  try file.close()
   |      ^^^^ cannot consume again
```

## Edge Cases

| Case | Rule | Handling |
|------|------|----------|
| Resource in error path | L1 | Must consume or register with `ensure` |
| Resource in error type | L1 | Caller must extract and consume from error |
| Resource across match arms | L1 | Each arm must consume (or share `ensure`) |
| Nested resource values | L1 | Each level must be consumed |
| Resource + panic | L4 | `ensure` runs during unwind |
| Conditional consumption | L1 | Both branches must consume |
| Loop with resource | L1 | Can't create resource in loop without consuming each iteration |
| `rack.delete(n)` on a `Rack<Resource>` | RC5 | Compile error (E0823); `rack.take(n)` hands it back |
| `[conn_a, conn_b]` as a fixed array | RC6 | Compile error (E0860), and so is `Vec.from([conn_a, conn_b])`, whose parameter is an array. The same literal builds a `Vec` in a `Vec` slot: `let conns: Vec<Conn> = [conn_a, conn_b]` |
| `[a, b]` in a generic body, `T` a resource at the call | RC6 | Not refused in the body: the type is `[T; 2]`. Each instance is checked the RC5 way, so dropping it is E0904 at the call that makes `T = File`; passing it on whole is fine |
| `@local` value in a `spawn` | RL1 | Compile error at the spawn |

**Conditional consumption:**
<!-- test: parse -->
```rask
func conditional(file: File, keep_open: bool) -> void or Error {
    if keep_open {
        GLOBAL_FILES.store(file)  // Consumes by transfer
    } else {
        try file.close()             // Consumes by close
    }
    // Both branches consume
    return
}
```

## Examples

### File Processing
<!-- test: parse -->
```rask
func process_file(path: string) -> Data or Error {
    let file = try File.open(path)
    ensure file.close()

    let header = try file.read_header()
    let data = try file.read_body()

    return data
}
```

### Database Transaction
<!-- test: parse -->
```rask
func update_user(db: Database, user_id: u64) -> void or Error {
    let txn = try db.begin_transaction()
    ensure txn.rollback()     // Default: rollback on error

    let user = try txn.query_user(user_id)
    user.last_login = now()
    try txn.update_user(user)

    try txn.commit()             // Explicit commit consumes txn
                              // ensure no longer needed (already consumed)
    return
}
```

### Many connections

A `Vec` of connections is owed like each connection (RC1). The `ensure` commits
the lot, and each request is served from the vector:

<!-- test: skip -->
```rask
func serve_all(take conns: Vec<Connection>) -> void or Error {
    ensure conns.consume(|take c| c.close())
    for c in conns {
        try c.handle_request()
    }
    return
}
```

---

## Appendix (non-normative)

### Rationale

**Why `@resource` exists:** Linearity is a property, but in real code you want to attach it to a specific kind of value — a file, a socket, a transaction. `@resource` is the annotation that says "every value of this struct type is linear." Rules L1–L8 do the work; the annotation just scopes them to a concrete type.

**L4 (ensure):** The bridge between linearity and error handling. Commit to cleanup early, then use `try` freely knowing it'll happen.

**RC1–RC5 (a container of obligations is an obligation):** a drop can't return errors and there are no destructors, so a `Vec` holding linear elements can't be allowed to drop them. RC1 used to say it can't hold them either, which made "a variable number of open files" a program the language couldn't write. `Heap` already had the answer: the box is linear because what it holds is. A `Vec` is the same, and the methods that would lose an element are the ones that go. I chose `pop` as the drain over `for x in v.take_all()`: an early exit from a `pop` loop leaves the rest in `v`, where the `ensure` or the caller still sees them. With `take_all` they'd be in a temporary nobody can name.

A rack was the last one out, because `delete` answers nothing and so no call consumed a node. `take` is that call. It also turned out to be the answer to a question I'd been asking about C bindings: how do two things share a handle that has to be freed exactly once, visibly, with nobody left holding a dead copy? I looked at a handle type that frees itself, which is a destructor with a C function in it (rask-lang/rask#2206), and it broke what `ensure` is for. A rack already does the hard half: it knows every link, and nulls them. All it lacked was a way to get the node back.

**RC6 (no fixed arrays):** an array of resources could be built but never taken apart. `pop` and `remove` are what make a `Vec` of them work, and an array has neither: its length is its type. I looked at giving it a way out (`for take x in a`, or destructuring `let [x, y] = a`) and at checking element writes the way field writes are checked. Both buy a second container of obligations with its own rules, for a case `Vec` already covers with a heap allocation as the only cost (a build with no heap has no `Vec`; a tuple is the stand-in there until it gets a fixed-capacity one). So the type is refused, and anything that holds one. The fix at a literal is the annotation: `let conns: Vec<Conn> = [a, b]`.

**RL1–RL3 (`@local`):** I said in `mem.unsafe` that Rask needs no `Send`, and I still think so: a value has one owner, so moving it moves all of it. The gap is two values that are secretly one. `@local` closes it from the binding's side, by keeping the whole family where it was made. It's the rule `Shared<T, Local>` and `Link` already follow, with a name a struct can ask for. It is one task at a time and not thread affinity (RL3): a task the frame waits for may borrow one. It refuses some programs that would have been fine, like moving a connection together with everything made from it. Telling those apart means tracking which values belong together, and that is the machinery I left out.

There used to be an R5 as well: a `Pool<Resource>` dropped non-empty panicked at run time, because the compiler couldn't statically track what a pool held. That was the only runtime rule in this spec, and it went with the pool. Everything here is a compile error now.

### Patterns & Guidance

**Comparison with other mechanisms:**

| Mechanism | Cleanup | Visible? | Guaranteed? |
|-----------|---------|----------|-------------|
| RAII (Rust/C++) | Automatic in drop | No | Yes |
| Manual (C) | Explicit call | Yes | No |
| GC finalizers | Eventual | No | No |
| Resource types | Explicit + compiler | Yes | Yes |

Resource types are "visible RAII" — you see it, the compiler guarantees it.

**Move-only vs resource types:**

| Aspect | Plain struct (no `@copies`) | Resource (`@resource`) |
|--------|-----------------------------|--------------------|
| Implicit copy | No | No |
| Can drop | Yes | No (must consume) |
| Explicit clone | Allowed | Not allowed |
| Use case | IDs, tokens, most data | Resource safety |
| Example | `struct UserId` | `@resource struct File` |

**Resources in errors — helper pattern:**

<!-- test: skip -->
```rask
extend FileError {
    func close_and_convert(take self) -> Error or Error {
        match self {
            FileError.ReadFailed(file, reason) => {
                try file.close()
                return Error.Read(reason)
            }
            FileError.WriteFailed(file, reason) => {
                try file.close()
                return Error.Write(reason)
            }
        }
    }
}

// Usage:
read_config(file) catch e => return e.close_and_convert()
```

**Compound resources with ensure:**
<!-- test: parse -->
```rask
func process_files(paths: Vec<string>) -> void or Error {
    let files = Vec.new()

    for path in paths {
        let file = try File.open(path)
        ensure file.close()  // Each file gets its own ensure
        files.push(file)
    }

    // Process all files...
    for file in files {
        try process(file)
    }

    return
    // All ensures run in reverse order
}
```

### See Also

- [Linearity](linear.md) — Rule set (L1–L8) shared by `@resource` and `Heap<T>` (`mem.linear`)
- [Heap Values](heap.md) — `Heap<T>`, the other linear value (`mem.heap`)
- [Value Semantics](value-semantics.md) — Copy vs move, `@copies` (`mem.value`)
- [Ownership Rules](ownership.md) — Single-owner model (`mem.ownership`)
- [Ensure](../control/ensure.md) — Deferred execution (`ctrl.ensure`)
