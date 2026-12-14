<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/book/src/assets/rask-logo-white@3x.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/book/src/assets/rask-logo-dark@3x.png">
    <img alt="rask logo" src="docs/book/src/assets/rask-logo-dark@3x.png" width="500">
  </picture>
</p>

**Rask is a systems language with no garbage collector and no lifetime annotations.**

One rule gets it there: you can't store a reference. Borrow a value for a call or an expression, but you can't put the borrow in a struct field or return it. Nothing outlives what it points at, so there are no lifetimes to write.

<!-- test: compile -->
```rask
import fs
import io

func grep(path: string, pat: string) -> void or io.IoError {
    mut file = try fs.open(path)
    ensure file.close()

    let text = try file.read_text()
    for line in text.lines() {
        if line.contains(pat) { println(line) }
    }
}
```

`ensure` closes the file on every exit, including the early returns from `try`. Leave it out and the program doesn't compile. Full example: [grep_clone.rk](examples/grep_clone.rk).

## Why

- **Signatures hold types and nothing else.** No `'a`, anywhere.
- **Cleanup is deterministic.** A value is freed when its owner goes out of scope. No GC, no pauses.
- **Files and sockets must be closed.** Forgetting is a compile error.
- **No use-after-free, no data races, no leaks in safe code.** That is the design. The compiler still has known bugs here.

What it costs:

- More `.clone()` calls. A struct copies only when declared `@copies`, and only small plain data may be.
- Functions return owned values, never references.
- Graphs live in a `Rack<T>`, and fields hold a `Link<T>`, not a pointer.

Somewhere between Rust and Go. Closer to Rust on safety, closer to Go on ceremony. I think it's a good trade. Some days I'm less sure. The long argument: [WHY_RASK.md](WHY_RASK.md).

## Start

```bash
curl -fsSL https://rask-lang.dev/install.sh | sh
```

Linux on x86_64 and macOS on Apple silicon. Anything else: [build from source](CONTRIBUTING.md#build-from-source).

<!-- test: run | Hello, Rask! -->
```rask
func main() {
    println("Hello, Rask!")
}
```

```bash
rask run hello.rk
```

Then:

- [The tour](https://rask-lang.dev/book/learn/README.html): short steps, each a file you run and finish.
- [Playground](https://rask-lang.dev/app/): no install.
- [examples/](examples/): whole programs, run by CI.
- [LANGUAGE_CARD.md](LANGUAGE_CARD.md): the whole language on one page.
- [specs/](specs/): the exact rules and the reasoning. Start at [CORE_DESIGN.md](specs/CORE_DESIGN.md).

## Status

A solo project, and nothing is stable yet. The compiler (Cranelift) and the interpreter both run real programs, including an HTTP JSON server. Not memory-safe yet: natively compiled code still frees memory wrongly in known cases.

[Releases](https://github.com/rask-lang/rask/releases) · [Issues](https://github.com/rask-lang/rask/issues) · [Roadmap](ROADMAP.md) · [Contributing](CONTRIBUTING.md) · [Blog](https://rask-lang.dev/blog/)

MIT or Apache 2.0, your choice.
