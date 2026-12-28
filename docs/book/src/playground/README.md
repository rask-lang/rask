# Try it in the browser

The [playground](/app/) runs Rask without installing anything. It's the
compiler, its interpreter and the C runtime compiled to WebAssembly, so the
code runs in your browser rather than on a server.

**[Open the playground →](/app/)**

Write code on the left, `Ctrl+Enter` to run, output on the right. **Run tests**
runs the file's `test` blocks instead of `main`. The examples dropdown loads the
programs from
[examples/](https://github.com/rask-lang/rask/tree/main/examples), and **Copy
link** gives you a URL with your code in it.

It needs WebAssembly's 64-bit memory and its promise integration, which
recent Chrome and Firefox have and Safari doesn't yet.

## What it can't do

A browser has no files, no sockets and no C library, so anything needing one of
those is refused with a message rather than half-working:

| | |
|---|---|
| `fs`, `io`, `net`, `http` | no filesystem or sockets |
| `extern "C"`, `import c` | no libc to call |

Everything else runs, `spawn` and channels included. There is one thread, so
tasks take turns: a task runs until it waits on a channel, a join, a lock or a
sleep, then the next one runs. A sleep with nothing else to do skips ahead
instead of waiting, so a program that sleeps for a minute finishes at once.
Output matches a native build unless the program depends on timing, like
which of two racing tasks prints first.

The dropdown only lists examples that actually run here. The rest are in
[examples/](https://github.com/rask-lang/rask/tree/main/examples); to run those,
[install Rask](../getting-started/installation.md) and run the file directly.

## Source

[Playground UI](https://github.com/rask-lang/rask/tree/main/docs/playground) ·
[WASM bindings](https://github.com/rask-lang/rask/tree/main/compiler/crates/rask-wasm)
