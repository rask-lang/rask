# Examples

Complete programs, not fragments. Each one lives in
[examples/](https://github.com/rask-lang/rask/tree/main/examples) with a recorded output in
`tests/golden/`, which enrolls it in the example gate: every CI run compiles it on both
backends and diffs what it prints. A program listed here works, or the build is red.

| Program | What it exercises |
|---|---|
| [grep_clone.rk](https://github.com/rask-lang/rask/blob/main/examples/grep_clone.rk) | CLI flags, file reads, `catch` on the error branch, string scanning |
| [file_copy.rk](https://github.com/rask-lang/rask/blob/main/examples/file_copy.rk) | An error enum, `catch` on each failing call, optionals |
| [game_loop.rk](https://github.com/rask-lang/rask/blob/main/examples/game_loop.rk) | Fixed-timestep loop, entities in a `Rack` reached through `Link`s, the player shooting at enemies that walk at it |
| [text_editor.rk](https://github.com/rask-lang/rask/blob/main/examples/text_editor.rk) | Undo stack, `ensure` cleanup, linear resources |
| [parameter_modes.rk](https://github.com/rask-lang/rask/blob/main/examples/parameter_modes.rk) | Borrow, `mutate`, `take`. The subject of the tour's steps [19](../learn/19-mutate.md) and [20](../learn/20-take.md) |

Run one:

```bash
rask run examples/grep_clone.rk -- -n pattern file.txt
```

There were walkthrough chapters here. They quoted code by hand, were checked only for
parsing, and drifted: the game-loop page taught `Pool<T>`, which the design replaced with
racks and links. Guide chapters now pull their code out of these programs
([how this book is built](../contributing/how-this-book-is-built.md)),
so a walkthrough can't say something the program doesn't do.
