# How the Rask Compiler Works

A walkthrough of the compiler code. Assumes no Rust or compiler background.

For deep dives, see the files in [`docs/`](docs/).

## What a compiler does

A compiler reads source code (text) and transforms it into something a computer
can execute. It does this in stages, each one understanding the code at a deeper
level:

```
Source text  →  Tokens  →  Tree structure  →  Meaning  →  Execution
  "1 + 2"    [1] [+] [2]   Add(1, 2)        "integer"    3
```

## The crate map

Each stage lives in its own crate (Rust's word for library) under
`compiler/crates/`:

```
compiler/crates/
├── rask-ast/            Data structures everything shares (tokens, AST nodes)
├── rask-lexer/          Stage 1: Text → tokens
├── rask-parser/         Stage 2: Tokens → tree (AST)
├── rask-desugar/        Stage 3: Simplify tree (operators → method calls)
├── rask-resolve/        Stage 4: Connect names to definitions
├── rask-types/          The type data every stage after the checker reads
├── rask-check/          Stage 5: Figure out every expression's type
├── rask-mono/           Stage 6: Eliminate generics
├── rask-mir/            Stage 7: Flatten into basic blocks (MIR)
├── rask-codegen/        Stage 8: Generate machine code (Cranelift)
├── rask-miri/           Alternative to 8: run MIR against the C runtime (--interp, comptime, build scripts, playground)
├── rask-cli/            The `rask` command—dispatches to everything
├── rask-diagnostics/    Error formatting (shared by all stages)
├── rask-stdlib/         Built-in type methods (print, Vec, etc.)
├── rask-fmt/            Code formatter
├── rask-lint/           Linter
├── rask-describe/       Public API display
├── rask-lsp/            Editor integration (Language Server Protocol)
├── rask-rt/             Runtime library (green threads, channels)
├── rask-spec-test/      Spec validation
└── rask-wasm/           The browser playground: rask-miri and the C runtime on wasm64
```

## The two execution paths

Every path runs the same front end and lowers to the same MIR. What happens to
the MIR is the fork:

```
.rk → Lexer → Parser → Desugar → Resolve → TypeCheck → Comptime → Mono → MIR (ownership check)
                                                                          │
                                                ┌─────────────────────────┴──────────┐
                                                │                                    │
                                      Codegen + Link (Cranelift)           rask-miri (interpret the CLIF)
                                      rask run, rask compile, rask build   rask run --interp, comptime,
                                                                           build scripts, the playground
```

- **Native** (`rask run`, `rask compile`, `rask build`): Cranelift codegen,
  linked against the C runtime. `rask run` builds a temp binary, runs it and
  deletes it. `rask build` adds `rask.toml`, `build.rk` scripts, dependencies
  and profiles.
- **Interpreted** (`rask run --interp`): codegen builds the same Cranelift IR,
  and `rask-miri` executes it one instruction at a time over real memory,
  calling the same C runtime: through libffi on a host, directly on wasm64. Comptime and
  build scripts run the same way, and so does the browser playground
  (`rask-wasm`), where `spawn` tasks take turns on the one thread.

Each stage also has a CLI command for inspection: `rask lex`, `rask parse`,
`rask resolve`, `rask check`, `rask mono`, `rask mir`.

## Deep dives

| Document | What it covers |
|----------|----------------|
| [Pipeline Stages](docs/01-pipeline.md) | Each compilation stage: what it does, its input/output, key code |
| [Type System](docs/02-types.md) | Type inference, unification, constraints, how generics work |
| [Interpreter](docs/03-interpreter.md) | How `rask-miri` runs a program, and how the playground runs it in a browser |
| [Code Generation](docs/04-codegen.md) | MIR, Cranelift, linking, the C runtime |
| [Maintainer Guide](docs/05-maintainer.md) | Where to find things, how to add features, Rust cheat sheet |

## Shared concepts

Three data types thread through the entire compiler:

**NodeId** — Every AST node gets a unique integer ID. Later stages attach
information to nodes via `HashMap<NodeId, Something>` instead of modifying
the tree. The parser assigns IDs sequentially; the desugarer starts at
1,000,000 to avoid collisions.

**Span** — Every token and AST node records its byte offset range
(`start..end`) in the source. This is how error messages point to the right
character.

**Diagnostic** — All stages convert their errors into a unified `Diagnostic`
type with severity, message, source labels, and help text. The CLI formats
these for human or JSON output.
