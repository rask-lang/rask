---
paths:
  - "**/*.rk"
  - "compiler/**"
  - "runtime/**"
  - "stdlib/**"
  - "tests/**"
  - "examples/**"
---

# Toolchain

Binary: `compiler/target/release/rask`. Build: `cd compiler && cargo build --release -p rask-cli`.
Releases: https://github.com/rask-lang/rask/releases

`rask --help` lists the commands, `rask <command> --help` their flags.

**Native is the default everywhere.** `--interp` opts out. `rask test --native`
is accepted and does nothing, so a bug "reproduced on the interpreter" with it
was native all along. `--interp` runs the same MIR as native, so a
disagreement is in codegen or a runtime call; a lowering bug shows on both. A
native crash, SIGILL, flake or divergence: the `debug-native` skill.

## Things that waste time

- In a cloud session the binary comes from the environment snapshot and can be
  days older than the clone, while `runtime/*.c` is current. A stale binary gives
  raw `ld` undefined-symbol errors for `rask_*` internals that read like a codegen
  bug (#1041). A SessionStart hook rebuilds it in the background (log in
  `compiler/target/session-start-build.log`); run `cargo build --release -p
  rask-cli` before trusting it. [docs/cloud-cache.md](../../docs/cloud-cache.md)
  covers the snapshot.
- `stdlib/*.rk` is `include_str!`'d into the compiler, so an edit does nothing
  until you rebuild. `runtime/*.c` is compiled by the linker itself and cached by
  size+mtime in `$XDG_CACHE_HOME/rask/runtime` (or `RASK_RUNTIME_CACHE`), so an
  edit takes effect on the next compile. `librask_runtime.a` isn't linked by
  anything.
- A **failed** `rask build` exits 1 and leaves the previous binary in
  `build/debug/`. Check the exit code; don't pipe the build through `tail`.
- `rask build` caches objects in `build/.cache/`, keyed on source, profile,
  target and the compiler binary, so rebuilding `rask` invalidates it. `--force`
  or `--no-cache` bypasses. `rask run` and `rask compile` don't cache.
