<!-- id: std.io -->
<!-- status: decided -->
<!-- summary: Reader/Writer interfaces, buffered wrappers, standard streams, IoError -->
<!-- depends: memory/resource-types.md, types/error-types.md -->

# I/O

Interface-based I/O: `Reader` and `Writer` as foundation, buffered wrappers for efficiency, linear standard stream handles, single `IoError` enum.

One vocabulary for whole-stream I/O, everywhere (interfaces, `File`, `TcpConnection`, and the `fs.*` convenience functions): `read_text`/`write_text` for strings, `read_bytes`/`write_bytes` for bytes, `read_lines` for line vectors. Bare `read`/`write` are the low-level partial operations. If you guess a name from this grid, it exists.

## IoError

| Rule | Description |
|------|-------------|
| **E1: Single error type** | All I/O operations return `T or IoError` |
| **E2: OS mapping** | Variants map to OS-level error categories; `Other(string)` is the catch-all |

<!-- surface -->
```rask
enum IoError {
    NotFound(string)
    PermissionDenied(string)
    AlreadyExists(string)
    BrokenPipe
    ConnectionReset
    TimedOut
    UnexpectedEof
    Other(string)
    Cancelled           // the task was cancelled while the call waited (conc.async/CN3)
}
```

## Reader Interface

| Rule | Description |
|------|-------------|
| **R1: Read** | `read(buf)` reads up to `buf.len()` bytes. Returns bytes read (0 = EOF) |
| **R2: Read bytes** | `read_bytes()` reads all remaining bytes into an owned `Vec<u8>`. Allocates |
| **R3: Read text** | `read_text()` reads all as UTF-8 string. Fails on invalid UTF-8 |
| **R4: Read exact** | `read_exact(buf)` fills `buf` completely or returns `UnexpectedEof` |

<!-- surface -->
```rask
interface Reader {
    func read(mutate self, mutate buf: Vec<u8>) -> usize or IoError
    func read_bytes(mutate self) -> Vec<u8> or IoError
    func read_text(mutate self) -> string or IoError
    func read_exact(mutate self, mutate buf: Vec<u8>) -> void or IoError
}
```

`buf` is `mutate` because filling it is the whole point — a parameter is
read-only unless it says so (`mem.parameters/PM2`), and without the marker the
interface couldn't be implemented at all: every body that wrote into `buf` was
rejected.

`read_text` and `read_exact` have default bodies in the interface — `read_bytes`
plus UTF-8 validation, and `read` in a loop. A conformance only writes its own
when it can do better. Every reader decoding text the same way is the point: what
a bad byte reports isn't something each stream should decide.

Counts are `usize`, what `Vec.len()` returns: `read` fills at most `buf.len()`
bytes, so its answer is a length of the same kind.

Owned byte results are `Vec<u8>`; byte inputs are `Vec<u8>` views — everywhere in the I/O surface.

## Writer Interface

| Rule | Description |
|------|-------------|
| **W1: Write** | `write(data)` writes up to `data.len()` bytes. Returns bytes written |
| **W2: Write bytes** | `write_bytes(data)` writes the entire buffer, retrying partial writes internally |
| **W3: Flush** | `flush()` flushes internal buffers to the underlying sink |
| **W4: Write text** | `write_text(data)` writes a whole string (its UTF-8 bytes). Mirror of `read_text` |

<!-- surface -->
```rask
interface Writer {
    func write(mutate self, data: Vec<u8>) -> usize or IoError
    func write_bytes(mutate self, data: Vec<u8>) -> void or IoError
    func write_text(mutate self, data: string) -> void or IoError
    func flush(mutate self) -> void or IoError
}
```

## Seek Interface

| Rule | Description |
|------|-------------|
| **K1: Seek** | `seek(pos)` repositions the stream. Returns the new absolute position |
| **K2: SeekFrom** | Position specified as `SeekFrom.Start(n)`, `SeekFrom.End(n)`, or `SeekFrom.Current(n)` |
| **K3: Position** | `position()` returns the current stream position without seeking |

<!-- surface -->
```rask
enum SeekFrom {
    Start(i64)
    End(i64)
    Current(i64)
}

interface Seeker {
    func seek(mutate self, pos: SeekFrom) -> i64 or IoError
    func position(self) -> i64 or IoError
}
```

`File` and `Buffer` implement `Seeker`. Standard streams do not — they are sequential.

<!-- surface -->
```rask
File implements Seeker {
    func seek(mutate self, pos: SeekFrom) -> i64 or IoError
    func position(self) -> i64 or IoError
}
```

Past the end is legal — the position moves and a read from there gives nothing. A negative *absolute* position is not, and the interface bodies reject it rather than leaving it to the backends: C's `fseek` fails on one and Rust's `SeekFrom::Start` takes a `u64` and would clamp.

## Buffered Wrappers

| Rule | Description |
|------|-------------|
| **B1: BufferedReader** | Wraps `Reader` with internal buffer (default 8KB) for efficient small reads and line access |
| **B2: BufferedWriter** | Wraps `Writer` with internal buffer (default 8KB). Flushes on full buffer, explicit `flush()`, or drop (best-effort) |
| **B3: Linearity inherited** | Buffered wrappers inherit linearity from their inner type |
| **B6: Take** | `take()` consumes the wrapper and hands back the inner stream, which is how a wrapped `File` gets closed. A `BufferedWriter` flushes first, best-effort as B2's drop does: call `flush()` before it when the error matters. Bytes a `BufferedReader` read ahead and didn't hand out go with it |
| **B7: Write-through** | A `BufferedReader<TcpConnection>` is a `Writer`. Writes go straight to the socket, unbuffered, so a line protocol reads a request and answers on the same connection without a second handle. Only a connection: over a `File` or a `Buffer`, `write` is a compile error |

<!-- surface -->
```rask
struct BufferedReader<R> { }

extend BufferedReader<R> {
    func new(take inner: R) -> BufferedReader<R>
    func with_capacity(capacity: usize, take inner: R) -> BufferedReader<R>
    func read_line(mutate self) -> string or IoError         // strips trailing newline
    func lines(mutate self) -> Sequence<string or IoError>   // lazy line sequence
    func take(take self) -> R
}

BufferedReader<R> implements Reader {
    func read(mutate self, mutate buf: Vec<u8>) -> usize or IoError
    func read_bytes(mutate self) -> Vec<u8> or IoError
    func read_text(mutate self) -> string or IoError
    func read_exact(mutate self, mutate buf: Vec<u8>) -> void or IoError
}

BufferedReader<TcpConnection> implements Writer {   // declared in net
    func write(mutate self, data: Vec<u8>) -> usize or IoError
    func write_bytes(mutate self, data: Vec<u8>) -> void or IoError
    func write_text(mutate self, data: string) -> void or IoError
    func flush(mutate self) -> void or IoError
}

struct BufferedWriter<W> { }

extend BufferedWriter<W> {
    func new(take inner: W) -> BufferedWriter<W>
    func with_capacity(capacity: usize, take inner: W) -> BufferedWriter<W>
    func take(take self) -> W
}

BufferedWriter<W> implements Writer {
    func write(mutate self, data: Vec<u8>) -> usize or IoError
    func write_bytes(mutate self, data: Vec<u8>) -> void or IoError
    func write_text(mutate self, data: string) -> void or IoError
    func flush(mutate self) -> void or IoError
}
```

<!-- test: skip -->
```rask
let reader = BufferedReader.new(file)              // default 8KB
let reader = BufferedReader.with_capacity(4096, file)
```

`read_line` past the end is `IoError.UnexpectedEof`, as `io.read_line` reports
it; a last line with no newline still counts. `lines()` stops at the end, and a
failed read is yielded once and ends it.

<!-- test: skip -->
```rask
mut reader = BufferedReader.new(try fs.open("data.txt"))
for line in reader.lines() {
    let text = try line
    println(text)
}
try reader.take().close()
```

The wrapper owns the file, so the file is closed through `take()` rather than
an `ensure` on a name that has already moved.

## Standard Streams

| Rule | Description |
|------|-------------|
| **S1: Linear handles** | `Stdin`, `Stdout`, `Stderr` are `@resource` — must be consumed via `close()` or `ensure` |
| **S2: Send not Sync** | Standard streams are `Send` but not `Sync`. Transfer via channel or protect with mutex |
| **S3: Close semantics** | `close()` releases the handle, not the underlying fd (OS manages that at exit). It flushes, so nothing written through the handle is still buffered when it goes. `close(take self)` — a `mutate` receiver consumes nothing, and the obligation would never be dischargeable |
| **S4: Ordering with `println`** | A handle's writes go through the same buffered stream `println` uses, so output appears in the order the program wrote it |

| Type | Implements | Linear |
|------|------------|--------|
| `Stdin` | `Reader` | Yes |
| `Stdout` | `Writer` | Yes |
| `Stderr` | `Writer` | Yes |

<!-- surface -->
```rask
@resource
struct Stdin { }
@resource
struct Stdout { }
@resource
struct Stderr { }

Stdin implements Reader {
    func read(mutate self, mutate buf: Vec<u8>) -> usize or IoError
    func read_bytes(mutate self) -> Vec<u8> or IoError
    func read_text(mutate self) -> string or IoError
    func read_exact(mutate self, mutate buf: Vec<u8>) -> void or IoError
}
extend Stdin {
    func close(take self)
}

Stdout implements Writer {
    func write(mutate self, data: Vec<u8>) -> usize or IoError
    func write_bytes(mutate self, data: Vec<u8>) -> void or IoError
    func write_text(mutate self, data: string) -> void or IoError
    func flush(mutate self) -> void or IoError
}
extend Stdout {
    func close(take self)
}

Stderr implements Writer {
    func write(mutate self, data: Vec<u8>) -> usize or IoError
    func write_bytes(mutate self, data: Vec<u8>) -> void or IoError
    func write_text(mutate self, data: string) -> void or IoError
    func flush(mutate self) -> void or IoError
}
extend Stderr {
    func close(take self)
}

extend io {
    func stdin() -> Stdin
    func stdout() -> Stdout
    func stderr() -> Stderr
}
```

<!-- test: skip -->
```rask
import io

mut stdout = io.stdout()
ensure stdout.close()
try stdout.write_text("Hello, world!\n")
try stdout.flush()
```

## Buffer Type

| Rule | Description |
|------|-------------|
| **B4: In-memory** | `Buffer` implements both `Reader` and `Writer`. Not linear (no OS resource) |
| **B5: Read position** | Reading advances a cursor and writing appends bytes, so every `Reader` and `Writer` method takes `mutate self`, and `Buffer` holds its bytes and cursor as plain fields. I want the signature to say a read changes the reader, not hide the cursor behind a lock |

<!-- test: skip -->
```rask
mut buf = Buffer.new()
try buf.write_text("hello ")
try buf.write_text("world")
let result = string.from_utf8(buf.to_bytes())  // "hello world"
```

| Method | Returns | Description |
|--------|---------|-------------|
| `Buffer.new()` | `Buffer` | Empty buffer |
| `Buffer.from(take data: Vec<u8>)` | `Buffer` | Initialized with data, position at 0. Takes the `Vec` rather than copying it |
| `to_bytes(self)` | `Vec<u8>` | Every byte written, from the start — not just what's left to read. A copy, which is what `to_` says |
| `len(self)` | `usize` | Total bytes written |

<!-- surface -->
```rask
struct Buffer { }

extend Buffer {
    func new() -> Buffer
    func from(take data: Vec<u8>) -> Buffer
    func to_bytes(self) -> Vec<u8>
    func len(self) -> usize
}

Buffer implements Reader {
    func read(mutate self, mutate buf: Vec<u8>) -> usize or IoError
    func read_bytes(mutate self) -> Vec<u8> or IoError
    func read_text(mutate self) -> string or IoError
    func read_exact(mutate self, mutate buf: Vec<u8>) -> void or IoError
}
Buffer implements Writer {
    func write(mutate self, data: Vec<u8>) -> usize or IoError
    func write_bytes(mutate self, data: Vec<u8>) -> void or IoError
    func write_text(mutate self, data: string) -> void or IoError
    func flush(mutate self) -> void or IoError
}
Buffer implements Seeker {
    func seek(mutate self, pos: SeekFrom) -> i64 or IoError
    func position(self) -> i64 or IoError
}
```

No `reset` — `buf.seek(SeekFrom.Start(0))` is the one way to rewind.

## Convenience Functions

| Rule | Description |
|------|-------------|
| **C1: No handles** | `io.read_line()` and `io.copy()` avoid ceremony of acquiring stream handles |

| Function | Signature | Description |
|----------|-----------|-------------|
| `io.read_line()` | `-> string or IoError` | Read one line from stdin (strips newline) |
| `io.copy(mutate reader, mutate writer)` | `-> u64 or IoError` | Copy all bytes, a chunk at a time, returns total copied. `u64`, not `usize`: it counts bytes that went past, not bytes held, and a stream can outgrow the address space |

<!-- surface -->
```rask
extend io {
    func read_line() -> string or IoError
    func copy(mutate reader: any Reader, mutate writer: any Writer) -> u64 or IoError
}
```

## Interface Implementations Summary

| Type | Reader | Writer | Seeker | Linear |
|------|--------|--------|--------|--------|
| `Stdin` | Yes | -- | -- | Yes |
| `Stdout` | -- | Yes | -- | Yes |
| `Stderr` | -- | Yes | -- | Yes |
| `File` (from `fs`) | Yes | Yes | Yes | Yes |
| `TcpConnection` (from `net`) | Yes | Yes | -- | Yes |
| `Buffer` | Yes | Yes | Yes | No |
| `BufferedReader<R>` | Yes | if R is `TcpConnection` | -- | Inherits from R |
| `BufferedWriter<W>` | -- | Yes | -- | Inherits from W |

## Error Messages

```
ERROR [std.io/S1]: standard stream not consumed
   |
3  |  let stdout = io.stdout()
   |        ^^^^^^ `Stdout` is a @resource that must be closed

WHY: Standard streams are linear resources to prevent accidental close or leak.

FIX: Add `ensure stdout.close()` after acquiring the handle.
```

```
ERROR [std.io/R3]: invalid UTF-8
   |
5  |  let text = try file.read_text()
   |                   ^^^^^^^^^^^^^^^^ stream contains invalid UTF-8

WHY: read_text() requires valid UTF-8. Use read_bytes() for raw bytes.
```

## Edge Cases

| Case | Behavior | Rule |
|------|----------|------|
| Read from closed stream | `IoError.Other("stream closed")` | E1 |
| Write to broken pipe | `IoError.BrokenPipe` | E1 |
| `read_text` with invalid UTF-8 | `IoError.Other("invalid UTF-8")` | R3 |
| `read_exact` on short stream | `IoError.UnexpectedEof` | R4 |
| `io.copy(f, f)` | Compile error: one value can't be passed `mutate` twice | C1 |
| `BufferedWriter` flush on drop fails | Error silently discarded | B2 |
| `Stdout` not closed | Compile error | S1 |
| `Buffer` overflow | Grows like `Vec` (fallible allocation) | B4 |
| Zero-length read/write | Returns `0`, no-op | R1, W1 |
| Write through a `BufferedReader` over a `File`, `Buffer` or `Stdin` | Compile error: no `write` on that instantiation | B7 |

---

## Appendix (non-normative)

### Rationale

**S1 (linear streams):** Standard streams are process-global resources. Linear typing prevents accidentally closing stdout mid-program, multiple closers racing, or silent leaks in long-running processes.

**B2 (flush on drop):** Best-effort flush on drop avoids silent data loss in the common case. For critical writes, call `flush()` explicitly and handle the error.

**B7 (write-through):** A line protocol reads a request and answers on the same socket. `BufferedReader.new` takes the connection, so without B7 the answer needs a second handle from `dup()`, and two handles mean two closes to get right. Writes aren't buffered because the reader can't know when to flush: a reply that sat in a buffer while the reader waited for the next request would deadlock both ends. It's a connection and not every `Writer` because a socket's two directions are separate streams. A `File` has one position, which read-ahead has moved, so a write through the wrapper would land after bytes the program hasn't seen, and generic code taking a `Writer` would do it without a word at the call. The cost is a single owner: when reading and writing run on different tasks, each still needs its own handle from `dup()` (net/N9).

**C1 (convenience functions):** `io.read_line()` covers the "ask user for input" case without acquiring a Stdin handle. Most simple programs don't need direct stream access.

### Thread Safety

| Type | `Send` | `Sync` |
|------|--------|--------|
| `Stdin` | Yes | No |
| `Stdout` | Yes | No |
| `Stderr` | Yes | No |
| `Buffer` | Yes | No |
| `BufferedReader<R>` | if R: Send | No |
| `BufferedWriter<W>` | if W: Send | No |

### See Also

- `std.fs` — `File` type implementing Reader/Writer
- `std.net` — `TcpConnection` implements Reader/Writer
- `mem.resource-types` — `@resource` and `ensure` semantics
- `type.errors` — `T or E` result pattern
