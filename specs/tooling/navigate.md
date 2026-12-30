<!-- id: tool.navigate -->
<!-- status: in-progress -->
<!-- summary: rask def / refs / outline / rename: the editor's navigation as commands and MCP tools -->
<!-- depends: tooling/describe-schema.md, structure/packages.md, types/generics.md, stdlib/encoding.md -->
<!-- implemented-by: compiler/crates/rask-navigate/, compiler/crates/rask-cli/src/commands/navigate.rs -->

# Navigate

Go-to-definition, find-references and rename used to live only inside the
language server. Coding agents work from a shell or through MCP, so they fell
back to grep, which can't tell a method from a field or a local of the same
name. These commands give them the compiler's answer.

```
rask def     Parser.next                 # where it is declared, and the declaration
rask refs    Parser.next                 # every use: file:line:col and the line
rask outline src/parser.rk               # top-level items with line numbers
rask rename  Parser.next advance         # prints a diff; --write applies it
rask refs    src/parser.rk:42:9          # whatever is written at that position
```

The language server answers the same questions from the same code
(`rask-navigate`), so an editor and an agent never disagree about what a name
means.

## Naming a symbol

| Rule | Description |
|------|-------------|
| **NV1: Names as rask.api writes them** | A symbol is named the way `rask api` prints it: `parse`, `Parser`, `Parser.next`, `Token.Plus`, `Config.port`. A subpackage's item may take the package path in front, `lexer.Token`, and must when the bare name matches in two packages. A dependency's or the stdlib's item takes its package: `json.decode`, `Vec.push` |
| **NV2: Positions for the rest** | `file:line:col` (1-based, as diagnostics print them) in place of a name picks whatever symbol is written there. It is the only way to name a local or a parameter, and it works for every other symbol too. A position that isn't on a name is an error naming the nearest name on that line |
| **NV3: Ambiguity is an error** | A name that matches more than one symbol (a method and a field, two packages' `Config`) lists every match with its position and exits 1. It never picks one. A position can be ambiguous too: the shorthand `Walker(step)` writes the field and the value at once, so the error lists both and each is named by its name or by another place it's written |
| **NV4: The whole project** | Every command loads the project that holds the path (`--path`, default the current directory): the root package and every subpackage under it, the same unit as `rask.api` (`tool.describe/AF1`). It answers across all their files, tests included. A single `.rk` file outside a package is a project of one |
| **NV5: What is navigable** | Functions, methods, types, aliases, constants, fields (a named variant's payload fields included, as `Shape.Rect.w`), variants, locals and parameters. Type parameters (`T` in `func f<T>`) and labels aren't: the checker doesn't record their uses, and they never leave the declaration they're written in |

## The commands

| Rule | Description |
|------|-------------|
| **NV6: def** | Prints `file:line:col` of the declaration, then its doc comment and its lines, cut after 20 with `…`. An item declared in the stdlib or a dependency prints its name and says it comes from outside the project; its source isn't shown |
| **NV7: refs** | One line per use, `file:line:col  line text`, in file then position order, the declaration first. A use in test code ends in `[test]`: inside a `test` or `benchmark` block, an `@test` function, or a `*_test.rk` file. Uses are found from what the checker resolved, never by text: a field `next` and a method `next` are different symbols |
| **NV8: Interface methods are one group** | An interface method and the methods that supply it for each type that declares the interface are one group, whether the method is written in the `implements` block or in an `extend` block. A default method's copies in implementers aren't written anywhere, so they aren't members: uses of a copy count as uses of the default. `refs` on any of them lists the uses of all, and a use that resolved to another member than the one asked ends in `[via Name]`, naming that member's type or interface |
| **NV9: outline** | A file's top-level items in order, one per line: line number, kind and the first line of the declaration as written. An `extend` or `implements` block's methods follow it, indented. `test` and `benchmark` blocks are listed by their name |
| **NV10: JSON** | `def`, `refs` and `outline` take `--json`: one object with `"version": 1` and the answer. A position is `file`, `line`, `column`, `end_column`; the text of its line is `source_line`. A use adds `definition`, `in_test` and `via` |

## Rename

`rask rename SYMBOL NEW` prints a unified diff and writes nothing. `--write`
applies the same edits. The diff is the review step, for a person or an
agent's harness.

| Rule | Description |
|------|-------------|
| **NV11: The spans refs reports** | Rename edits the uses `refs` lists, NV8's group included. A shorthand that names two things at once is expanded: renaming field `step` turns `Walker(step)` into `Walker(advance: step)` and the pattern `if w is Walker(step)` into `if w is Walker(advance as step)`; renaming the local turns them into `Walker(step: advance)` and `Walker(step as advance)` |
| **NV12: rask.api follows** | When the project has a `rask.api` and the symbol is public (a public function's parameter counts: callers write it as a label), the diff includes the file regenerated from the renamed project, so `rask check` stays green and the API change is in the same review |
| **NV13: Wire keys** | A field's or variant's name is also its encoded key (`std.encoding/E18`) unless it carries `@rename`. Renaming one without it prints a note saying the encoded key changes. `--keep-wire` adds `@rename("old")` to the declaration instead, so data already written still decodes |

It checks its own work and refuses, writing nothing, when:

| Rule | Description |
|------|-------------|
| **NV14: Only this project** | Every symbol it would rename must be declared in the project. A stdlib or dependency item is refused, and so is a group (NV8) that holds one: renaming `Point.eq` would rename `Equal.eq` |
| **NV15: Names it can see** | A duck interface's method is refused: its implementers aren't declared, so the group can't be found. So is a method an operator reaches (`a + b` calls `add`): the operator has no name in the source to edit. So is a position where more than one symbol is written |
| **NV16: A name, not a keyword** | `NEW` must be an identifier and not a keyword |
| **NV17: The result checks** | The renamed project is type-checked in memory before anything is written. If it fails (the new name collides with another), rename prints the diagnostics and exits 1 |
| **NV18: Bindings are kept** | After the check, each renamed symbol's uses must be exactly the edited spans, and no other symbol may gain or lose a use at an edited span. If a use now resolves to something else, or something else now resolves to the new name (it's shadowed, or shadows), rename names the line and exits 1 |

NV17 and NV18 are why rename can be trusted without reading every hunk: the
result compiles, and every name means what it meant before.

Renaming a public item renames it in this project. Other projects that use it
break, the same as an edit by hand; NV12 puts that in the diff.

**What rename can't see.** A name held in a string: comptime code comparing
`field.name == "port"`, a test's expected output. Claims sources
(`type.claims/CL2`) aren't loaded yet, so a claim using the old name breaks
until it's edited by hand (#2836).

**What isn't indexed yet.** The names a `for` loop, a `with … as`, a tuple
`let` and a `?`-`as` condition bind: the AST keeps no position for them, so
there's nothing to point at (#2827).

## MCP

`rask mcp` offers `def`, `refs` and `outline` beside `check` and `explain`,
and `rename`, which returns the diff and never writes. Each tool runs the
command's `--json` form (rename: the diff). The agent applies the diff with its
own file tools, so the edit goes through whatever review its harness has.

| Tool | Arguments |
|------|-----------|
| `def` | `symbol` (NV1 name or `file:line:col`), optional `path` |
| `refs` | `symbol`, optional `path` |
| `outline` | `file` |
| `rename` | `symbol`, `new_name`, optional `path`, optional `keep_wire` |

## Design choices

**Names, not just positions.** An agent knows "`Parser.next`" from reading
code, an error message or `rask.api`, not a column number. The editor knows
positions. Both are offered; names cover what can be reached from outside, and
positions cover locals.

**Rename checks instead of trusting its index.** Finding every use relies on
the parser recording where each name is written. If a construct ever lacks
that, rename would miss a site and leave broken code. NV17 and NV18 turn that
bug into a refusal with a line number.

**The wire key is a note, not a refusal.** Every struct whose fields encode is
`Encode` (`type.generics/G1`), so refusing to rename an un-`@rename`d field
would refuse nearly every field. Most are never written anywhere. The note says
it; `--keep-wire` is there for the ones that are.

**MCP rename never writes.** An agent's own file edits are what its harness
shows and reverts. A tool that wrote behind its back would skip that.
