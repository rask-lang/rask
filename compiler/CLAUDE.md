Pipeline: `.rk → Lexer → Parser → Desugar → Resolve → TypeCheck → Comptime → MIR (ownership check) → Codegen/Interp`.
[COMPILER.md](COMPILER.md) walks through the crates. What follows is what the
code won't tell you.

## Hand information down, never re-derive it

Each pass hands the next one what it worked out, as data. The parser is the only
thing that reads source syntax: a type is a `TypeExpr` from there on, a checked
type is a `Type`, and written type arguments live in their own field
(`GenericName.type_args`, `StructLit.type_args`), not inside a name. A string is
a name, never a type; `Display` on `TypeExpr`/`Type` is for messages and
mangling, and nothing reads it back. If a pass needs something an earlier pass
knew, add a field.

The compiler once had seven type-string parsers that had drifted apart, each
disagreement a bug on one backend. `rask-cli/tests/no_type_text_reparsing.rs`
fails the build when one comes back.

## Error messages

A confusing error is a bug.

- User-facing errors go through `rask-diagnostics`, never `eprintln!` or `panic!`.
  Each crate turns its errors into diagnostics in its own `src/diagnostic.rs`.
- A diagnostic says what's wrong, where, and what to do next. "expected `T`,
  found `U`" is a start, not the message. An obvious fix is a suggestion
  (`suggestions.rs`) shown as code. Codes live in `codes.rs`.
- Write the message before the check. If you can't phrase it clearly, the check
  probably isn't the right shape.

## Invariants by crate

- **rask-ast**: `Target` (pointer width, C `char` signedness) is passed as a
  value to every stage that needs it. There is no global.
- **rask-types**: the `Type` data every later stage reads. Depends on `rask-ast`
  alone and checks nothing.
- **rask-layout**: the one size model. MIR's `MirType` implements `Shaped`, so
  MIR and codegen size with `rask_layout::size_of(ty, target)` and keep no size
  rules of their own. The checker reads layout, never the reverse.
- **rask-mono**: an `Instance` is a generic function at one set of type
  arguments; the body's checker records are read with the arguments substituted
  on demand, nothing copied per instance.
- **rask-mir**: MIR types say what a value's bytes are and how it's released,
  nothing about what it means. `string` and `bytes` are both `Buffer`; how one
  prints or which methods it has is asked of the checker during lowering, and no
  later pass needs to know. Release kinds: nothing (scalars, `Ptr`, `FuncPtr`),
  a refcount (`Buffer`), its kind's free (`Container(kind)`), an owned block
  (`Heap(T)`), aggregates release their parts.
- **rask-mir calls**: a `FunctionRef` carries its `shape` (who owns what crosses
  the call). Never decide by a callee's name; state the shape where the call is
  emitted (`like`, `borrowing`, `releasing`, `reading`). `tests/spellings_gate.sh`
  reports a stdlib-family call that doesn't. A new MIR instruction needs codegen
  and `rask-miri` too.
- **rask-codegen**: stdlib calls into the C runtime come from `@native("sym")`
  declarations plus `rask_runtime.h` (`dispatch.rs`). Anything else lowering
  calls by C symbol carries a `CallAbi`.
- **rask-miri**: `--interp`, comptime and build scripts. Runs the same MIR as
  native against the same C runtime, so a backend disagreement is in codegen or
  in how one side calls the runtime. A MIR lowering bug gives the same wrong
  answer on both; only a test's expected output catches it.
- **rask-interp** (and rask-comptime): the browser playground's AST interpreter
  until the C runtime runs on wasm (#2344). Nothing else uses it; it gets
  nothing the playground doesn't need.
- **rask-stdlib**: a new stdlib function is declared in `stdlib/*.rk` and says
  where its body lives: a Rask body, `comptime func`, `@native("symbol")`,
  `@builtin` (the compiler lowers it, e.g. `Shared.read`) or `@unimplemented`.
  Write it in Rask when it can be, so both backends run the same source.
  `every_stdlib_function_says_where_its_body_lives` fails on a hollow one.
- **rask-diagnostics**: depends on nothing but `rask-ast`.
  `rask-cli/tests/crate_layers.rs` fails the build if it grows a dependency.
