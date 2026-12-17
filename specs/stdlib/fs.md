<!-- id: std.fs -->
<!-- status: decided -->
<!-- summary: Two-tier file API — convenience functions and linear File handles with Reader/Writer -->
<!-- depends: stdlib/io.md, memory/resource-types.md -->

# File System

Two tiers: convenience functions (open/close internally) and `File` handles with explicit lifecycle. `File` is `@resource` — must be consumed before scope exit.

## File Type

| Rule | Description |
|------|-------------|
| **F1: Linear resource** | `File` is `@resource`. `file.close()` (takes ownership) is the only way to consume it |
| **F2: Reader/Writer** | `File` implements `Reader` and `Writer` interfaces |

<!-- surface -->
```rask
@resource
struct File {
    // Opaque — wraps OS file descriptor
}

File implements Reader {
    func read(mutate self, mutate buf: Vec<u8>) -> usize or IoError
    func read_bytes(mutate self) -> Vec<u8> or IoError
    func read_text(mutate self) -> string or IoError
    func read_exact(mutate self, mutate buf: Vec<u8>) -> void or IoError
}

File implements Writer {
    func write(mutate self, data: Vec<u8>) -> usize or IoError
    func write_bytes(mutate self, data: Vec<u8>) -> void or IoError
    func write_text(mutate self, data: string) -> void or IoError
    func flush(mutate self) -> void or IoError
}

extend File {
    func close(take self) -> void or IoError
    func metadata(self) -> Metadata or IoError
}
```

`read` takes `mutate buf` because filling it is the job; `std.io` has the
reasoning. `File.metadata()` asks the open handle rather than the path, so a
file renamed or removed since it was opened still answers, and it flushes first
so `size` counts what the handle wrote.

No `lines()` on `File`. Line reading is `fs.read_lines(path)` (eager) or `BufferedReader.new(file).lines()` (lazy) — see `std.io`.

## Convenience Functions

| Rule | Description |
|------|-------------|
| **F3: Self-contained** | Convenience functions open, operate, and close internally — no resource obligation |

Same vocabulary as the `Reader`/`Writer` methods — `fs.read_text(path)` is `open + read_text + close`:

| Function | Signature |
|----------|-----------|
| `fs.read_text` | `(path: string) -> string or IoError` |
| `fs.read_bytes` | `(path: string) -> Vec<u8> or IoError` |
| `fs.read_lines` | `(path: string) -> Vec<string> or IoError` |
| `fs.write_text` | `(path: string, content: string) -> void or IoError` |
| `fs.write_bytes` | `(path: string, data: Vec<u8>) -> void or IoError` |
| `fs.append_text` | `(path: string, content: string) -> void or IoError` |
| `fs.exists` | `(path: string) -> bool` |

<!-- surface -->
```rask
extend fs {
    func read_text(path: string) -> string or IoError
    func read_bytes(path: string) -> Vec<u8> or IoError
    func read_lines(path: string) -> Vec<string> or IoError
    func write_text(path: string, content: string) -> void or IoError
    func write_bytes(path: string, data: Vec<u8>) -> void or IoError
    func append_text(path: string, content: string) -> void or IoError
    func exists(path: string) -> bool
}
```

<!-- test: parse -->
```rask
let content = try fs.read_text("config.txt")
try fs.write_text("output.txt", "hello world")
```

## File Handle Functions

| Rule | Description |
|------|-------------|
| **F4: Must consume** | Returned `File` must be closed via `close()` or `ensure`. Compiler rejects unconsumed handles |

| Function | Signature |
|----------|-----------|
| `fs.open` | `(path: string) -> File or IoError` |
| `fs.create_file` | `(path: string) -> File or IoError` |
| `fs.open_with` | `(path: string, opts: OpenOptions) -> File or IoError` |

<!-- surface -->
```rask
extend fs {
    func open(path: string) -> File or IoError
    func create_file(path: string) -> File or IoError
    func open_with(path: string, opts: OpenOptions) -> File or IoError
}
```

<!-- test: skip -->
```rask
mut file = try fs.open("data.txt")
ensure file.close()
let data = try file.read_text()
process(data)
```

## OpenOptions

| Rule | Description |
|------|-------------|
| **F5: Builder pattern** | Each method returns a new `OpenOptions` for chaining. All off to start with |
| **F6: Say what to open for** | `open_with` fails with `IoError.Other` when no access is set, when `create` or `truncate` comes without `write` or `append`, and when `truncate` and `append` are both set — rather than guessing which was meant |

<!-- surface -->
```rask
struct OpenOptions { }

extend OpenOptions {
    func new() -> OpenOptions
    func read(self, on: bool) -> OpenOptions
    func write(self, on: bool) -> OpenOptions
    func append(self, on: bool) -> OpenOptions
    func create(self, on: bool) -> OpenOptions
    func truncate(self, on: bool) -> OpenOptions
}
```

<!-- test: skip -->
```rask
struct OpenOptions {
    read: bool
    write: bool
    append: bool
    create: bool
    truncate: bool
}

let file = try fs.open_with("log.txt",
    OpenOptions.new().append(true).create(true))
ensure file.close()
```

`append` is a way of writing, so it doesn't need `write` beside it. "Create,
don't truncate" — `write(true).create(true)` — is one of the shapes `fopen`'s
mode strings can't say, which is why `open_with` is built on `open(2)`.

## Directory and Path Operations

| Function | Signature | Description |
|----------|-----------|-------------|
| `fs.read_dir` | `(path: string) -> Vec<DirEntry> or IoError` | List directory contents, without `.` and `..`, in no particular order |
| `fs.create_dir` | `(path: string) -> void or IoError` | Create single directory |
| `fs.create_dir_all` | `(path: string) -> void or IoError` | Create directory tree (mkdir -p) |
| `fs.remove_file` | `(path: string) -> void or IoError` | Remove file — pairs with `remove_dir`, the name says which one it handles |
| `fs.remove_dir` | `(path: string) -> void or IoError` | Remove empty directory |
| `fs.remove_dir_all` | `(path: string) -> void or IoError` | Remove directory tree recursively. A symlink inside is removed as a link, never followed |
| `fs.rename` | `(from: string, to: string) -> void or IoError` | Rename/move file or directory |
| `fs.copy` | `(from: string, to: string) -> void or IoError` | Copy file |
| `fs.absolute_path` | `(path: string) -> string or IoError` | Resolve symlinks, make absolute |
| `fs.metadata` | `(path: string) -> Metadata or IoError` | Get metadata without opening |
| `fs.current_dir` | `() -> Path` | Current working directory |
| `fs.home_dir` | `() -> Path?` | User home directory, `none` if unknown |

<!-- surface -->
```rask
extend fs {
    func read_dir(path: string) -> Vec<DirEntry> or IoError
    func create_dir(path: string) -> void or IoError
    func create_dir_all(path: string) -> void or IoError
    func remove_file(path: string) -> void or IoError
    func remove_dir(path: string) -> void or IoError
    func remove_dir_all(path: string) -> void or IoError
    func rename(from: string, to: string) -> void or IoError
    func copy(from: string, to: string) -> void or IoError
    func absolute_path(path: string) -> string or IoError
    func metadata(path: string) -> Metadata or IoError
    func current_dir() -> Path
    func home_dir() -> Path?
}
```

## Metadata and DirEntry

<!-- surface -->
```rask
struct Metadata {
    size: u64
    modified: u64       // Unix timestamp, seconds
    accessed: u64       // Unix timestamp, seconds
    is_file: bool
    is_dir: bool
    is_symlink: bool
}

struct DirEntry {
    name: string        // File name (no path)
    path: string        // The directory and the name joined
}
```

`path` is the directory as given and the name joined, not an absolute path, so
it's usable as it stands with any `fs` call. I picked `read_dir` with entries
over a names-only `list_dir`: names alone leave the caller to join each one back
onto the directory before using it, and an entry is where `is_dir` and friends go
when they come. There is one listing function, not two.

### Implementation Notes

`fs.metadata` is written in Rask over a single `stat`, so the failure branch is
a real `IoError` — it used to be a `@native` whose C side returned a null
pointer that codegen handed back as a valid `Metadata`, and the `catch` never
ran (#674).

What's built differs from the declaration above in two ways:

- `modified` and `accessed` are `i64`, not `u64`. `time_t` is signed and a
  pre-1970 timestamp is a real value; widening it to `u64` would turn it into a
  very large positive number instead of reporting the date
- `is_file`, `is_dir` and `is_symlink` aren't there yet. The first two are mode
  bits off the same `stat`; `is_symlink` needs `lstat`, since `stat` follows the
  link and would answer `false` every time

## Error Messages

```
ERROR [std.fs/F1]: file handle not consumed
   |
3  |  let file = try fs.open("data.txt")
   |        ^^^^ `File` is a @resource that must be closed

WHY: File is a linear resource. Every code path must call close() or use ensure.

FIX: Add `ensure file.close()` after opening.
```

```
ERROR [std.fs/F4]: file not found
   |
5  |  let file = try fs.open("missing.txt")
   |                   ^^^^^^^^^^^^^^^^^^^^^^^^ IoError.NotFound

WHY: The path does not exist on the filesystem.
```

## Edge Cases

| Case | Behavior | Rule |
|------|----------|------|
| `close()` on already-closed file | No-op (supports ensure + explicit close) | F1 |
| `ensure` + explicit `close()` before scope end | Safe — ensure's close silently succeeds | F1 |
| File handle not closed | Compile error | F4 |
| `fs.exists` on symlink to missing target | Returns `false` | F3 |
| `fs.write_text` to existing file | Truncates and overwrites | F3 |
| `fs.append_text` to nonexistent file | Creates it | F3 |
| `fs.remove_file` on a directory | `IoError.Other` — use `remove_dir` | F3 |

---

## Appendix (non-normative)

### Rationale

**F1 (linear File):** Prevents resource leaks by construction. The compiler catches every code path where a file might go unconsumed. The `ensure` pattern makes this ergonomic.

**F3 (convenience functions):** For the common case of "read a file and move on," there's no reason to expose a handle. Convenience functions cover 80% of file operations.

**F5 (builder pattern):** `OpenOptions` avoids a proliferation of `fs.open_read_write_create` variants. Each setter returns a new value for chaining.

### Patterns & Guidance

**Transaction pattern** — write to temp file, close, then rename:

<!-- test: skip -->
```rask
mut file = try fs.create_file("data.tmp")
ensure file.close()
try file.write_bytes(serialize(data))
file.close()!
try fs.rename("data.tmp", "data.json")
```

### See Also

- `std.io` — `Reader`/`Writer` interfaces, `IoError` enum
- `mem.resource-types` — `@resource` and `ensure` semantics
- `type.errors` — `T or E` result pattern
