<!-- id: tool.describe -->
<!-- status: decided -->
<!-- summary: JSON schema for rask describe module API output -->

# Describe Schema

`rask describe` emits a structured summary of a module's public interface in JSON (v1) or human-readable text.

## CLI

| Flag | Effect |
|------|--------|
| **C1: Default** | `rask describe <file>` — human-readable text output |
| **C2: JSON** | `--format json` — machine-readable JSON |
| **C3: Private** | `--all` — include private items (`"public": false`) |
| **C4: API file** | `rask api --write [dir]` — write the package's `rask.api` (AF1) |

<!-- test: parse -->
```rask
// rask describe src/server.rk
// rask describe src/server.rk --format json
// rask describe src/server.rk --all
```

## Top-Level Schema

| Rule | Description |
|------|-------------|
| **S1: Version field** | Always `1` for this spec; consumers check `version` and ignore unknown fields |
| **S2: Empty arrays** | All arrays default to `[]` when empty |
| **S3: Absent optionals** | Optional fields omitted when absent, never `null` |

```json
{
  "version": 1,
  "module": "server",
  "file": "src/server.rk",
  "imports": [],
  "types": [],
  "enums": [],
  "interfaces": [],
  "functions": [],
  "constants": [],
  "externs": []
}
```

| Field | Type | Description |
|-------|------|-------------|
| `version` | `integer` | Schema version (always `1`) |
| `module` | `string` | Module name (from file name) |
| `file` | `string` | Source file path |
| `imports` | `Import[]` | Module imports |
| `types` | `StructType[]` | Struct definitions |
| `enums` | `EnumType[]` | Enum definitions |
| `interfaces` | `InterfaceType[]` | Interface definitions |
| `functions` | `Function[]` | Top-level functions |
| `constants` | `Constant[]` | Top-level constants |
| `externs` | `ExternFunc[]` | External function declarations |
| `aliases` | `Alias[]` | `type X = Y` and `type alias X = Y` |
| `unions` | `Union[]` | Union declarations |
| `exports` | `Export[]` | Re-exports (`export internal.Name as N`) |

## Function

| Rule | Description |
|------|-------------|
| **F1: Self mode** | `self_mode` is `"self"`, `"mutate"`, or `"take"`; absent for standalone functions |
| **F2: Result split** | Return type split into `ok`/`err` for `T or E` types |
| **F3: Optional fields** | `type_params`, `attrs`, `unsafe`, `comptime` omitted when absent/false |
| **F4: Type parameters as written** | Each `type_params` entry is the parameter as declared, bounds and all: `"T"`, `"T: Comparable + Copy"`, `"comptime N: usize"`, `"Rhs = Self"`. A changed bound changes what callers may pass, so a name alone understated the signature. The same holds for structs, enums, interfaces and aliases |

```json
{
  "name": "start",
  "public": true,
  "params": [
    { "name": "config", "type": "Config", "mode": "borrow" }
  ],
  "returns": { "ok": "()", "err": "ServerError" },
  "self_mode": "take",
  "type_params": ["T"],
  "attrs": ["inline"],
  "unsafe": false,
  "comptime": false
}
```

| Field | Type | Description |
|-------|------|-------------|
| `name` | `string` | Function name |
| `public` | `bool` | Whether the function is `public` |
| `params` | `Param[]` | Parameters (excluding self) |
| `returns` | `Returns` | Return type |
| `self_mode` | `string?` | `"self"`, `"mutate"`, or `"take"` |
| `type_params` | `string[]?` | Type parameters as written (F4) |
| `attrs` | `string[]?` | Attributes (`@inline`, `@entry`, etc.) |
| `unsafe` | `bool?` | True if `unsafe func` |
| `comptime` | `bool?` | True if `comptime func` |

### Param

| Field | Type | Description |
|-------|------|-------------|
| `name` | `string` | Parameter name |
| `type` | `string` | Type as written in source |
| `mode` | `string` | `"borrow"` (default), `"mutate"`, `"take"` or `"deleting"` |
| `default` | `string?` | The default value's source text, when the parameter has one |

### Returns

| Field | Type | Description |
|-------|------|-------------|
| `ok` | `string` | Success type; `"()"` for void |
| `err` | `string?` | Error type; absent for non-Result returns |

```json
{ "ok": "i32" }
{ "ok": "ProcessResult", "err": "IoError" }
{ "ok": "()" }
```

## StructType

| Rule | Description |
|------|-------------|
| **T1: Methods merged** | Methods from struct body and `extend` blocks appear in one `methods` array |
| **T2: An `extend` on a type the file doesn't declare publicly still reports** | `extend char` (a primitive), `extend math` where the container is `struct math { }` (package-visible), and an `extend` on a type declared in another file all produce an entry carrying the public methods, with `"extended": true` and `"public": false`. The methods are surface — `math.ln(x)` and `c.len_utf8()` resolve to them — so dropping them understated the module. Text output writes `extend <name>` rather than `struct <name>`, which is true of all three shapes |

```json
{
  "name": "Server",
  "public": true,
  "type_params": ["T"],
  "attrs": ["resource"],
  "fields": [
    { "name": "port", "type": "u16", "public": true,
      "doc": "Port to bind. 0 asks the OS for a free one." },
    { "name": "connections", "type": "Vec<Connection>", "public": false }
  ],
  "methods": []
}
```

| Field | Type | Description |
|-------|------|-------------|
| `name` | `string` | Struct name |
| `public` | `bool` | Whether the struct is `public` |
| `extended` | `bool?` | Present and `true` when the entry is an `extend` block on a type this file doesn't declare publicly (T2). Omitted otherwise |
| `type_params` | `string[]?` | Type parameters as written (F4) |
| `attrs` | `string[]?` | Attributes (`@resource`, `@copies`, etc.) |
| `implements` | `string[]?` | Interfaces from `T implements I` blocks, each with its `where` condition: `"Displayable where T: Displayable"` |
| `fields` | `Field[]` | Struct fields. Each is `{ name, type, public }` plus `doc` when the field carries a `///` comment and `default` (source text) when it has one |
| `methods` | `Function[]` | Methods from struct body and extend blocks |

## EnumType

| Rule | Description |
|------|-------------|
| **E1: Positional fields** | Tuple variants use `"0"`, `"1"`, ... as field names |
| **E2: Unit variants** | Unit variants have an empty `fields` array |

```json
{
  "name": "ServerError",
  "public": true,
  "type_params": [],
  "variants": [
    { "name": "BindFailed", "fields": [{ "name": "0", "type": "string", "public": true }] },
    { "name": "Quit", "fields": [] }
  ],
  "methods": []
}
```

| Field | Type | Description |
|-------|------|-------------|
| `name` | `string` | Enum name |
| `public` | `bool` | Whether the enum is `public` |
| `type_params` | `string[]?` | Type parameters as written (F4) |
| `attrs` | `string[]?` | Attributes |
| `implements` | `string[]?` | As for structs |
| `variants` | `Variant[]` | Enum variants |
| `methods` | `Function[]` | Methods from extend blocks |

## InterfaceType

```json
{
  "name": "Reader",
  "public": true,
  "methods": [
    {
      "name": "read",
      "public": true,
      "self_mode": "self",
      "params": [{ "name": "buf", "type": "Vec<u8>", "mode": "borrow" }],
      "returns": { "ok": "usize", "err": "IoError" }
    }
  ]
}
```

| Field | Type | Description |
|-------|------|-------------|
| `type_params` | `string[]?` | As written (F4): `interface Scale<Rhs>` |
| `extends` | `string[]?` | Super-interfaces |
| `assoc_types` | `string[]?` | Associated types as written: `"type Out: Comparable"` |
| `duck` | `bool?` | True for a `duck interface` |
| `unsafe` | `bool?` | True for an `unsafe interface` |

## Alias, Union, Export

```json
{ "name": "Meters", "public": true, "type": "f64", "transparent": false, "implements": ["Equal"] }
{ "name": "Raw", "public": true, "fields": [{ "name": "i", "type": "i32", "public": true }] }
{ "path": ["internal", "Parser"], "alias": "P" }
```

`transparent` is true for `type alias X = Y` and false for a nominal `type X = Y`.

## Import

```json
{ "path": ["net"], "alias": null, "is_glob": false, "is_lazy": false }
{ "path": ["http", "Request"], "alias": "HttpReq", "is_glob": false, "is_lazy": false }
```

## Constant

| Field | Type | Description |
|-------|------|-------------|
| `name` | `string` | Constant name |
| `type` | `string?` | Type annotation if present |
| `public` | `bool` | Whether the constant is `public` |

## ExternFunc

```json
{
  "abi": "C",
  "name": "sqlite3_open",
  "params": [
    { "name": "filename", "type": "RawPtr<u8>", "mode": "borrow" },
    { "name": "db", "type": "RawPtr<RawPtr<sqlite3>>", "mode": "borrow" }
  ],
  "returns": { "ok": "i32" }
}
```

## Visibility Filtering

| Rule | Description |
|------|-------------|
| **V1: Public default** | Only `public` items appear by default |
| **V2: All flag** | `--all` includes private items, marked `"public": false` |

## Versioning

| Rule | Description |
|------|-------------|
| **VR1: Minor additions** | Adding optional fields keeps version at `1`; consumers ignore unknown keys |
| **VR2: Breaking changes** | Changing field semantics or removing fields bumps to `v2` |

## API File

A package keeps its public API in a checked-in file, `rask.api`, so a change to it shows up in review as its own small diff: a parameter that became `take`, a function that turned `public`, a return type that grew `or E`, a struct that stopped being hashable because someone added a private float. Inside a large implementation diff those are one line among hundreds.

| Rule | Description |
|------|-------------|
| **AF1: One file per project** | `rask api --write [dir]` writes `rask.api` at the package root. It covers the root package and every subpackage under it (`struct.modules/PO1`), each line prefixed with the package's path: `parse: …`, `parse.lexer: …`. Path dependencies and fetched packages aren't included. A single file is refused: a program nothing imports has no API to keep. `--write` with `--all` is refused: the file is the public API only |
| **AF2: One line per item** | Every public item, public member and public conformance gets a line that names it in full: `parse: func Parser.next(mutate self) -> Token`, not `next` indented under a `Parser` header. Types and bounds are written as the source writes them (F4); a default is written as `rask fmt` writes it, on one line. A line carries what a caller can observe: `unsafe` and `comptime` on a function, annotations on a field (`@rename("port") Cfg.port: i64`; lint switches like `@allow` are left out), an enum's backing type and each variant's value (`enum Flag: u8`, `Flag.B = 2`). A constant without a written type shows the type the checker inferred, and its value when it's a literal. No doc comments, no private items, no file names |
| **AF3: Facts the source doesn't say** | What callers rely on but the declaration may not spell out gets a line of its own: `Key copies`, `Key is linear`, `Key is local`, and `Key derives I` for each of `Equal`, `Hashable`, `Comparable`, `Cloneable`, `Debug`, `Encode`, `Decode` the type gets structurally rather than by a written `implements`. A struct with private fields is written `struct Key { .. }`. A generic type's facts are taken at `i64` for every parameter and say so: `Pair<i64> derives Equal`. A type with comptime parameters gets none |
| **AF4: Ordered by name** | Items sort by package path, then name, so moving a function between files changes nothing. Under a type: its head, its facts (sorted), fields and variants in declaration order (order is layout and, for a union or a C-facing struct, ABI), then conformances and methods, sorted |
| **AF5: Checked when present** | `rask check <dir>` compares the package with its `rask.api` when the file exists. A difference is an error listing the removed and added lines, and the run exits 1. A package without the file isn't compared: the file's presence is the opt-in |
| **AF6: Required to publish** | `rask publish` refuses a package without `rask.api`, or with a stale one. A published package has importers, so its API diff is the review that matters most |
| **AF7: Accepting a change** | `rask api --write` overwrites the file with the package as it is, and leaves it alone when nothing changed. The file is output, never merged; the diff is where it's reviewed |

I chose one line per item over the indented `rask api` listing because a diff line has to say by itself what changed. An indented method line loses its type as soon as the diff trims the context around it, and so does the error in AF5.

I chose one file per project over one per package. Per-package files leave a subpackage's API unchecked unless someone remembers to write a file there too, and the package path on each line keeps the diff readable. The prefix makes a line grep-able by package.

AF3 exists because the declaration alone misses the breaking changes Rask makes easy to cause: whether a type copies, is linear or is thread-local, and which structural conformances it gets, all follow from its fields, private ones included. Adding a private `f64` to a public struct removes `Hashable`, and every caller using it as a map key breaks. Without the fact line, the file wouldn't change.

Types are written as the source writes them, not resolved to their package. A rename through `import x as y` shows as a change even though the type is the same, and two packages' `Token` types read alike. Resolving every type needs the checker's names for types in other packages, which `rask api` doesn't have yet; the source spelling is what a reviewer reads anyway.

I made the file opt-in for `rask check` rather than required for every package. An application's own package has no importers, and a file there would be churn nobody reads. `rask publish` requires it (AF6). Comparing against the last published version to suggest a semver bump isn't specified yet.

```
// Public API of package `parse` and its subpackages. Written by `rask api --write`; `rask check` fails when it's stale.
parse: struct Ast { .. }
parse: Ast is linear
parse: Ast.root: Node
parse: const MAX_DEPTH: usize = 64
parse: enum ParseError
parse: ParseError derives Debug
parse: ParseError derives Equal
parse: ParseError.Eof
parse: ParseError.Unexpected(Token)
parse: ParseError implements Displayable
parse: func ParseError.message(self) -> string
parse: export lexer.Token
parse: func parse(take src: string, depth: usize = 64) -> Ast or ParseError
parse: type alias Span = (usize, usize)
parse.lexer: @copies struct Token
parse.lexer: Token copies
parse.lexer: Token.kind: Kind
parse.lexer: Token.span: Span
```

| Item | Line |
|------|------|
| Struct, union | `struct Name<T: Bound>`, `union Name`, attributes first: `@copies struct Vec2`; ` { .. }` when it has private fields |
| Field | `Name.field: Type`, plus ` = default` when it has one |
| Enum, variant | `enum Name`, then `Name.Variant` or `Name.Variant(Type, …)` |
| Interface | `interface Name<P>: Super` (`duck interface`, `unsafe interface`), then `Name.type Out: Bound` and `func Name.method(…)` |
| Fact | `Name copies`, `Name is linear`, `Name is local`, `Name derives Interface` (AF3) |
| Conformance | `Name implements Interface` |
| Method | `func Name.method(…)` |
| Function | `func name<T: Bound>(mode param: Type = default) -> R or E` |
| Constant | `const NAME: Type`, plus ` = value` for a literal |
| Type | `type Name = Target` or `type alias Name = Target`, with ` implements I, …` |
| Re-export | `export path.Name`, or `export path.Name as Alias` |

Public methods on a type the package doesn't declare public (T2) get their method lines and no head: `parse: func char.is_ident(self) -> bool`. The methods are callable, so they're API; the type isn't the package's to describe.

```
$ rask check
error: the public API changed, and rask.api is out of date
    = note: - parse: func parse(src: string) -> Ast
            + parse: func parse(take src: string) -> Ast or ParseError
    = fix: run `rask api --write` to accept the change, then commit rask.api with it
```

## Edge Cases

| Case | Rule | Handling |
|------|------|----------|
| No public items | V1 | All arrays empty |
| Extend block in different file | T1 | Methods merged into defining type |
| No return type annotation | F2 | `"ok": "()"` |
| Type-inferred constant | — | `type` field omitted |
| No explicit type on param | — | Type as written in source |

## Full Example

```rask
import net
import json

public struct Server {
    public port: u16
    connections: Vec<Connection>
}

public enum ServerError {
    BindFailed(string)
    ConfigInvalid(string)
}

extend Server {
    public func start(take self, config: Config) -> void or ServerError {
        // ...
    }

    public func stop(take self) {
        // ...
    }
}
```

`rask describe src/server.rk --format json` produces:

```json
{
  "version": 1,
  "module": "server",
  "file": "src/server.rk",
  "imports": [
    { "path": ["net"], "alias": null, "is_glob": false, "is_lazy": false },
    { "path": ["json"], "alias": null, "is_glob": false, "is_lazy": false }
  ],
  "types": [
    {
      "name": "Server",
      "public": true,
      "fields": [
        { "name": "port", "type": "u16", "public": true },
        { "name": "connections", "type": "Vec<Connection>", "public": false }
      ],
      "methods": [
        {
          "name": "start",
          "public": true,
          "self_mode": "take",
          "params": [{ "name": "config", "type": "Config", "mode": "borrow" }],
          "returns": { "ok": "()", "err": "ServerError" }
        },
        {
          "name": "stop",
          "public": true,
          "self_mode": "take",
          "params": [],
          "returns": { "ok": "()" }
        }
      ]
    }
  ],
  "enums": [
    {
      "name": "ServerError",
      "public": true,
      "variants": [
        { "name": "BindFailed", "fields": [{ "name": "0", "type": "string", "public": true }] },
        { "name": "ConfigInvalid", "fields": [{ "name": "0", "type": "string", "public": true }] }
      ],
      "methods": []
    }
  ],
  "interfaces": [],
  "functions": [],
  "constants": [],
  "externs": []
}
```

Human-readable output (without `--format json`):

```
server (src/server.rk)

  public struct Server
    public port: u16
    connections: Vec<Connection>

    public func start(take self, config: Config) -> void or ServerError
    public func stop(take self)

  public enum ServerError
    BindFailed(string)
    ConfigInvalid(string)
```

---

## Appendix (non-normative)

### Rationale

**S3 (absent optionals):** Omitting absent fields rather than emitting `null` keeps the JSON compact and avoids consumers needing null-checks for every optional.

**F2 (result split):** Splitting `T or E` into `ok`/`err` fields makes it trivial for tools to detect error-returning functions without parsing type strings.

**T1 (methods merged):** Consumers don't care whether a method was in the struct body or an `extend` block. Merging them gives one place to look.

### What's Not Included

- Function bodies, expressions, or implementation details
- Type inference results — only explicitly written types
- Conformances the checker infers; only `implements` blocks the module writes
- Private items (unless `--all`)
- Function bodies' doc comments beyond the declaration's own `///`

### See Also

- `tool.lint` — convention violations
- `tool.warnings` — compiler warnings
- `rask explain` — deep analysis of a single function (call graph, resources)
- `rask check --json` — compilation errors with structured diagnostics
