<!-- id: std.os -->
<!-- status: decided -->
<!-- summary: Process control, environment, platform info, subprocess spawning, signal handling -->
<!-- depends: stdlib/io.md, stdlib/time.md, concurrency/async.md -->

# OS

Single `os` module: env vars, args, exit, platform info, subprocess spawning, and signal handling.

## Environment Variables

| Rule | Description |
|------|-------------|
| **E1: Get** | `os.env(key)` returns `string?` |
| **E2: Get with default** | `os.env_or(key, default)` returns `string` |
| **E3: Set** | `os.set_env(key, value)` sets an env var |
| **E4: Remove** | `os.remove_env(key)` unsets an env var |
| **E5: List all** | `os.env_vars()` returns `Vec<(string, string)>` |

<!-- surface -->
```rask
extend os {
    func env(key: string) -> string?
    func env_or(key: string, default: string) -> string
    func set_env(key: string, value: string)
    func remove_env(key: string)
    func env_vars() -> Vec<(string, string)>
}
```

## Command-Line Arguments

| Rule | Description |
|------|-------------|
| **A1: Raw args** | `os.args()` returns `Vec<string>` including program name at index 0 |

<!-- surface -->
```rask
extend os {
    func args() -> Vec<string>
}
```

## Process Control

| Rule | Description |
|------|-------------|
| **P1: Exit** | `os.exit(code: i32)` exits the process. It's `@noreturn`: it never comes back (`ctrl.flow/CF34`) |
| **P2: PID** | `os.pid()` returns `u32` |

<!-- surface -->
```rask
extend os {
    @noreturn
    func exit(code: i32)
    func pid() -> u32
}
```

## Platform Info

| Rule | Description |
|------|-------------|
| **I1: Platform** | `os.platform()` returns `"linux"`, `"macos"`, `"windows"`, or `"wasm"` |
| **I2: Architecture** | `os.arch()` returns `"x86_64"`, `"aarch64"`, or `"wasm32"` |

<!-- surface -->
```rask
extend os {
    func platform() -> string
    func arch() -> string
}
```

<!-- test: parse -->
```rask
import os

func main() {
    let port = os.env_or("PORT", "8080")
    let args = os.args()

    if args.len() < 2 {
        println("Usage: {args[0]} <file>")
        os.exit(1)
    }

    println("Running on {os.platform()}/{os.arch()}")
}
```

## SysError

| Rule | Description |
|------|-------------|
| **SY1: Shared error type** | `SysError` covers rare platform-level failures (sleep, clock operations). One shared type instead of a one-variant enum per syscall. Implements `Error` (`type.errors/ER4`) |

<!-- surface -->
```rask
enum SysError {
    Unsupported(string)     // operation not available on this platform
    Failed(string)          // raw OS error text
    Cancelled               // a cancel ended the wait (`time.sleep`, conc.async/CN3)
}
```

These are "should never happen" failures — most callers `try` them upward or crash with `!`.

## Subprocess

| Rule | Description |
|------|-------------|
| **C1: Command builder** | `Command` configures program, args, env, working directory, and I/O before execution. The env setter is `set_env`: `os.env(key)` already reads one, and a builder step spelled like a getter misleads |
| **C2: Run** | `command.run()` executes to completion and captures output |
| **C3: Spawn** | `command.spawn()` starts the process and returns a linear `Process` handle |
| **C4: Process resource** | `Process` is `@resource` — must be consumed via `wait()` or `kill_and_wait()` |
| **C5: Poll doesn't consume** | `poll()` answers `none` while the child runs and its `Output` once it has exited, either way leaving the handle to be consumed later |
| **C6: Piped streams stay open** | `spawn` leaves the configured pipes open in the parent, so `write_stdin` has somewhere to write and `read_stdout` something to read. `wait` closes stdin first — a child reading to EOF would never exit |

<!-- surface -->
```rask
struct Command { }

extend Command {
    func new(program: string) -> Command
    func arg(take self, arg: string) -> Command
    func args(take self, args: Vec<string>) -> Command
    func set_env(take self, key: string, value: string) -> Command
    func working_dir(take self, dir: string) -> Command
    func stdin(take self, cfg: Stdio) -> Command
    func stdout(take self, cfg: Stdio) -> Command
    func stderr(take self, cfg: Stdio) -> Command

    func run(take self) -> Output or IoError
    func spawn(take self) -> Process or IoError
}

enum Stdio { Inherit, Piped, Null }
```

### Output

<!-- surface -->
```rask
struct Output {
    status: i32
    stdout: string
    stderr: string
}

extend Output {
    func success(self) -> bool    // status == 0
}
```

### Process

<!-- surface -->
```rask
@resource
struct Process { }

extend Process {
    func wait(take self) -> Output or IoError
    func kill_and_wait(take self) -> Output or IoError
    func poll(self) -> Output? or IoError      // non-blocking: none = still running
    func pid(self) -> u32
    func write_stdin(self, data: string) -> void or IoError
    func read_stdout(self) -> string or IoError
}
```

<!-- test: skip -->
```rask
import os

// Run to completion
let output = try Command.new("ls").arg("-la").run()
if output.success() {
    println(output.stdout)
}

// Spawn and interact
let proc = try Command.new("grep")
    .arg("hello")
    .stdin(Stdio.Piped)
    .stdout(Stdio.Piped)
    .spawn()
ensure proc.kill_and_wait()

try proc.write_stdin("hello world\ngoodbye world\n")
let result = try proc.read_stdout()
let output = try proc.wait()
```

## Signals

| Rule | Description |
|------|-------------|
| **SG1: Signal enum** | Named signals for portable handling |
| **SG2: Channel-based** | `os.signals(list)` returns a `Receiver<Signal>` from the concurrency module |
| **SG3: Default restored** | When the receiver is dropped, the default OS signal behavior is restored |

<!-- surface -->
```rask
enum Signal {
    Interrupt       // SIGINT (Ctrl+C)
    Terminate       // SIGTERM
    Hangup          // SIGHUP
    User1           // SIGUSR1
    User2           // SIGUSR2
}

extend os {
    func signals(list: Vec<Signal>) -> Receiver<Signal> or IoError
}
```

<!-- test: skip -->
```rask
import os

// Graceful shutdown
let signals = try os.signals([Signal.Interrupt, Signal.Terminate])

// Block until signal received
let sig = try signals.receive()
println("Received {sig}, shutting down...")
cleanup()
```

<!-- test: skip -->
```rask
import os

// Server with graceful shutdown
func main() -> void or Error {
    using Multitasking {
        let signals = try os.signals([Signal.Interrupt, Signal.Terminate])
        let server = try http.listen("0.0.0.0:8080")
        ensure server.close()

        let serve = spawn {
            while !cancelled() {
                let (req, responder) = try server.accept()
                spawn {
                    responder.respond(handle(req))
                }.detach()
            }
        }

        signals.receive()!          // wait for Ctrl-C or SIGTERM
        let _ = serve.cancel()     // stop taking connections
    }
}
```

## Error Messages

```
ERROR [std.os/P1]: unreachable code after os.exit()
   |
5  |  os.exit(1)
6  |  println("done")
   |  ^^^^^^^^^^^^^^^ unreachable — os.exit() never returns

WHY: os.exit() has return type ! (never), so subsequent code is dead.

FIX: Remove unreachable code or move os.exit() to end of block.
```

## Edge Cases

| Case | Rule | Handling |
|------|------|----------|
| `os.env("MISSING")` | E1 | Returns `none` |
| `os.args()` with no args | A1 | Vec contains at least program name |
| `os.exit(0)` in defer | P1 | Exits immediately, remaining defers skipped |
| Process not consumed | C4 | Compile error |
| `wait()` on exited process | C4 | Returns cached Output |
| `write_stdin` without `Stdio.Piped` | C3 | `IoError.Other("stdin not piped")` |
| `read_stdout` without `Stdio.Piped` | C3 | `IoError.Other("stdout not piped")` |
| `read_stdout` then `wait()` | C6 | What `read_stdout` took is not in `Output.stdout` — the two read one pipe |
| `poll()` after the child exited | C5 | Answers its `Output`, and the handle is still yours to consume |
| Killed child's status | C4 | 128+signal, the number a shell reports |
| Program not found | C2 | `IoError.NotFound` |
| Signal receiver dropped | SG3 | Default OS signal behavior restored |
| Multiple receivers for same signal | SG2 | Last registration wins, previous receiver gets closed |
| `SIGKILL` / `SIGSTOP` | SG1 | Not in enum — cannot be caught (OS enforced) |

---

## Appendix (non-normative)

### Rationale

**Single module:** Previous design split env vars, args, and exit across `env`, `cli`, and `std` modules. One `os` import is simpler — these are all process-level operations.

**E1 (returns optional):** Env vars may or may not exist. Returning `string?` forces handling the missing case. `env_or` covers the common "default value" pattern.

**C1 (Command builder):** Builder pattern matches `OpenOptions` in `std.fs`. Each setter returns a new Command. `run()` covers the common case (execute, capture output). `spawn()` is for long-running or interactive processes.

**C4 (linear Process):** A spawned subprocess is an OS resource. Forgetting to wait on it leaves a zombie process. Making it `@resource` catches this at compile time. `kill_and_wait` is the consumption method for `ensure` — guarantees the child is reaped even on error paths.

**SG2 (channel-based signals):** Callbacks in signal context are tricky — limited to async-signal-safe functions, reentrancy issues, can't allocate. Channels avoid all of this. The signal handler writes to a pipe, the channel reads it in normal context. Integrates with `select` for multiplexing.

**SG3 (default restored on drop):** Channels are non-linear (`conc.async/CH1`), so the receiver can go out of scope. When the last clone of it does, the signal handler is de-registered and the default OS behavior resumes (terminate for SIGINT/SIGTERM). This prevents stale handlers. The runtime notices at the next signal rather than at the drop: the send finds no receiver, so it restores the default and raises the signal again. Nothing between the drop and that signal can tell the difference.

A full channel drops the signal instead of blocking the reader. `os.signals` buffers 16.

### Patterns & Guidance

**Environment-based configuration:**

<!-- test: skip -->
```rask
struct Config {
    host: string
    port: i64
    debug: bool
}

func load_config() -> Config {
    return Config(
        host: os.env_or("HOST", "localhost")
        port: (os.env("PORT") ?? "8080").parse<i64>() catch _ => 8080
        debug: os.env("DEBUG")?.to_lowercase() == "true"
    )
}
```

**Platform-specific paths:**

<!-- test: skip -->
```rask
func default_config_dir() -> string {
    return match os.platform() {
        "linux" => os.env_or("XDG_CONFIG_HOME", "{os.env_or("HOME", "/tmp")}/.config"),
        "macos" => "{os.env_or("HOME", "/tmp")}/Library/Application Support",
        "windows" => os.env_or("APPDATA", "C:/Users/Default/AppData/Roaming"),
        _ => ".config",
    }
}
```

**Subprocess pipeline:**

<!-- test: skip -->
```rask
// Run a command and check its exit status
let output = try Command.new("cargo").arg("build").run()
if !output.success() {
    println("Build failed: {output.stderr}")
    os.exit(1)
}
```

**Graceful shutdown pattern:**

<!-- test: skip -->
```rask
let signals = try os.signals([Signal.Interrupt, Signal.Terminate])

// In a select or spawn, wait for signal
spawn {
    let sig = try signals.receive()
    println("Shutting down on {sig}...")
    shutdown_server()
}.detach()
```

### See Also

- `std.cli` — Structured argument parsing (builds on `os.args()`)
- `std.io` — `IoError`, `Reader`/`Writer` interfaces
- `conc.async` — Channels for signal delivery, `cancel` for shutdown
- `mem.resource-types` — `@resource` and `ensure` semantics
