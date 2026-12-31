# Multi-package fixtures

Nothing in the repo declared a dependency until these existed. A grep for dependency declarations
across `projects/`, `examples/` and `tests/` found no hits, so every multi-package
build was untested — which is how #1112 reached the tree: a library that exports a
function returning its own struct can't be consumed at all, and *any* consumer
fails, whether or not it calls that function.

Each fixture is a `libpkg/` and an `app/` that depends on it by path. The gate
(`tests/packages_gate.sh`) builds `app/`, runs it, and diffs its output against
`expected.txt`. It deletes `rask.lock` first — the dependency is a relative path
in this same tree, so the lockfile pins nothing and its checksum goes stale the
moment anyone edits the library, reporting an edit you just made on purpose as
"dependency 'libpkg' has changed".

A fixture that isn't expected to work yet goes in `tests/known_fail_packages.txt`
with its tracking issue. Either kind of failure counts: `const-export/` builds and
links and then prints the wrong number.

| fixture | shape | state |
|---|---|---|
| `basic/` | a scalar function, a struct the *caller* constructs, functions that *take* one | green |
| `constructor/` | a function that constructs the library's own struct and hands it back | #1112 |
| `const-export/` | reading an exported `const` | #1123 — builds, prints `0` |
| `const-same-name-in-two-packages/` | `app`, `liba` and `libb` each declare `LIMIT` with a different type and `N` with a different value; each package reads its own, as a value and as an array length | green (#2672) |
| `method-export/` | calling a method on an exported struct | #1124 |
| `vec-return/` | a function returning `Vec<T>` | #1125 |
| `enum-export/` | `import libpkg.SomeEnum` | #1126 |
| `build-script-context/` | `build.rk` reads `ctx.target`, `ctx.profile`, `ctx.features`, then `compile_c(CompileOptions(...))` with a glob, an include directory and flags, and a `step` with a `tool` | green |
| `build-script-rust/` | `build.rk` calls `compile_rust` on a staticlib crate and links it (needs `cargo`) | green |
| `named-args/` | named arguments in declaration order on a library function and method | green |
| `named-args-any-order/` | a library function called with its labels in a different order than declared, through the namespace and through an import | green |
| `package-method/` | a dependency's method without `public`, rejected with E0413 | green (#1417) |
| `package-field/` | reading and writing a dependency's field without `public`, rejected with E0396 | green (#2372) |
| `package-field-default/` | a literal of a dependency's type whose non-public field has a default, rejected with E0396 | green (#2372) |
| `package-field-pattern/` | a pattern naming a dependency's non-public field, rejected with E0396; `..` is fine | green (#2372) |
| `package-field-extend/` | the app's own `extend` block on a dependency's type reading its `private` field, rejected with E0396 | green (#2372) |
| `default-features/` | `default: true` features reaching `cfg.features`, and a dependency's own `comptime if` | green (#1420) |
| `dependency-heap-beside-builtin-heap/` | the library declares `struct Heap<T>`; the app's `Heap` stays the built-in one in a struct field, a local and `clone`, and `libpkg.Heap` is still the library's | green (#2945) |
| `dependency-lanes-beside-builtin-lanes/` | the library declares `struct Lanes<T>`; the stdlib's `Lanes<T, N>` and the app's `f32x4` stay the built-in SIMD type, and the library's methods still work | green (#3046) |
| `dependency-qualified-length-type/` | the program spells the library's `Buf<comptime N: usize>` as `libpkg.Buf<3>`, `libpkg.Buf<5>.new()` and `libpkg.Buf.new<7>()`; each keeps its length | green (#3129) |
| `variant-named-like-type/` | a variant spelled like the library's own struct, matched as `Circle(r)` on the enum and on the struct | green (#2119) |
| `reflected-construction/` | a library's `T(comptime for …)` building the app's type: package-visible fields written from outside the package, `private` and `@no_serialize` ones left to their defaults; then a library generic reading them back with `v.(f.name)`, package-visible ones included | green |
| `embed-file/` | `@embed_file` in the app and in a dependency, each relative to its own package root | green (#1890) |
| `namesakes-desugar/` | the app and the library each declare `Oops` and a `@binary struct Header`: the library's derived `message()` delegates to its own `Oops`, and `Header.SIZE` / `libpkg.Header.SIZE` read the right struct | green (#2282) |
| `unallowed-capability/` | a dependency declares `extern "C"` and the app's entry for it has no `allow = ["ffi"]`: refused with E0230. The check lives in the compiler, so `rask run --interp`, `rask test` and `rask check` refuse it too | green (#2452) |
| `entry-named-unlike-package/` | the entry `foo = { path = "../libdir", allow = ["ffi"] }` points at a package named `bar`: refused when it loads, with "name the entry `bar`" | green (#2674) |
| `dependency-imports-undeclared/` | liba imports libb without listing it; the app lists both. Refused with E0233 in liba, where it used to build because the app happened to depend on libb | green (#2671) |
| `same-name-from-two-imports/` | `import liba.MAX` and `import libb.MAX` in one file: a use of `MAX` is refused with E0232 naming both imports, where the second used to replace the first silently | green (#2447, #2673) |
| `two-globs-one-name/` | `import liba.*` and `import libb.*` both offer `who`, `label`, `Tag`, and `math.*` and `libb.*` both offer `sin`: compiles while the clashing names go unused (another file's `import libb.who` too) and `Tag` is written `liba.Tag`; the program's own `label` wins without error | green (#2673) |
| `two-globs-one-name-used/` | a use of `who` with both globs offering one: refused with E0232 naming both imports | green (#2673) |
| `named-and-glob-one-name-used/` | `import liba.*` and `import libb.who`, then a use of `who`: refused with E0232, the named import doesn't win | green (#2673) |
| `two-globs-one-annotation-used/` | `import liba.*` and `import libb.*`, both declaring `@validate`, then `@validate` on a field: refused with E0232 | green (#2673) |
| `glob-and-module-one-name-used/` | `import liba.*` offers a function `math`, `import math` binds the stdlib module, and `math.sqrt` uses the name: refused with E0232 | green (#2673) |
| `glob-and-stdlib-glob-one-name-used/` | a use of `sin` with `import math.*` and `import libb.*` both offering one: refused with E0232 | green (#2673) |
| `dependency-import-meets-program-name/` | `liba` imports `libb.common`; the program declares its own `common`. Each package sees its own `common` | green (#2449) |
| `dependency-cant-import-program-sub-package/` | libpkg writes `import inner`, has no `inner` of its own, and the app has one: refused with "unknown package", since the app's sub-packages are the app's | green (#2451) |
| `sub-package-in-two-deps/` | `liba` and `libb` each have a sub-package `inner/` and `import inner`; each gets its own (`liba.inner`, `libb.inner`), though the app has an `inner` too | green (#2450) |
| `dependency-named-like-stdlib-module/` | a dependency named `csv` builds `csv.Item(v: 3)` and `csv.Change.Add(at: 1, item: …)`: the imported package hides the stdlib module | green (#2889) |
| `sub-package-named-like-stdlib-module/` | the same with a sub-package `json/` | green (#2889) |
| `program-import-stays-in-program/` | the program imports `thread.Thread`; `liba` uses `Thread` without importing it and is refused with E0210 | green (#2451) |
| `dependency-bound-boxing/` | the app's generic `func boxw<T: libpkg.Writer>` casts its `T` to `any libpkg.Writer`; the bound, checked after every body, still names the library's interface | green (#2631) |
| `heap-in-app-beside-dependency-box/` | the app declares its own `struct Heap<T>`; the library's `import memory.Heap` still means the built-in box | green (#2631) |
| `heap-in-dependency-beside-app-box/` | the library declares `public struct Heap<T>`; the app's `import memory.Heap` still means the built-in box | green (#2631) |

Five of the six are the same root: `check_package` flattens a dependency's public
declarations into the root's and renames each through `prefix_decl`, which renames
the declaration's own name and nothing that refers to it — then pushes a *second*,
unprefixed copy when the consumer imported the name, giving the type two
declarations and two TypeIds. Whoever fixes it will likely close all five at once.

`const-export/` is the one to look at first anyway: it is the only one that
doesn't fail loudly.
