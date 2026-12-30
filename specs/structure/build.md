<!-- id: struct.build -->
<!-- status: decided -->
<!-- summary: rask.toml manifest contents, build.rk build scripts; dependency permissions, features, CLI, cross-compilation -->
<!-- depends: structure/manifest.md, structure/modules.md, structure/packages.md -->

# Build System

A package declares what it is in `rask.toml`: metadata, dependencies, features and profiles, as data. How the file is read and checked (the schema line, unknown keys, typed strings, version history) is [struct.manifest](manifest.md). This spec covers what goes in it. Code generation and native compilation go in an optional `func build()` in `build.rk`, which most packages don't have.

## Manifest

| Rule | Description |
|------|-------------|
| **PK1: One file** | `rask.toml` in the package root, checked against the `rask-package` schema (`struct.manifest/MF1`) |
| **PK2: Data only** | The manifest holds values. No conditionals, no code; a build that needs code writes `func build()` (BL1) |
| **PK3: Independent of the script** | The manifest loads without `build.rk`, so dependency resolution works even when `func build()` doesn't compile. Outside tools read it with any TOML parser |
| **PK4: Optional** | No `rask.toml` needed for a zero-dependency package: name from the directory, version 0.0.0 |

```toml
schema = "rask-package@1"

[package]
name = "my-app"
version = "1.0.0"

[dependencies]
http = { registry = "^2.0" }
json = { registry = "^1.5" }
```

### Tables

| Table | Purpose |
|-------|---------|
| `[package]` | Identity and metadata (required) |
| `[dependencies]` | Ordinary dependencies |
| `[dev-dependencies]` | Dependencies of `test` blocks (D4) |
| `[build-dependencies]` | Dependencies of `func build()` (D4) |
| `[features.<name>]` | Feature flag, with the dependencies it gates (F1) |
| `[exclusive-features.<name>]` | Pick-one feature group (FG1) |
| `[profiles.<name>]` | Custom build profile (PR2) |

### Package Keys

| Key | Type | Purpose |
|-----|------|---------|
| `name` | string | Package name (required) |
| `version` | version | `"1.0.0"` (required) |
| `description` | string | Package description (for publishing) |
| `license` | string | SPDX license identifier |
| `repository` | string | Source repository URL |
| `members` | list | Workspace member directories |
| `sandbox` | bool | Sandbox root build script (default: `false`). Deps always sandboxed (SB1) |
| `vendor-dir` | string | Resolve dependencies from this directory first (VD3) |

## Dependencies

| Rule | Description |
|------|-------------|
| **D1: Semver ranges** | Version strings use semver: `"^2.0"` (compatible), `">=1.5"` (minimum), `"=1.0.0"` (exact) |
| **D2: One source** | A dependency names exactly one of `registry`, `path` or `git` (`struct.manifest/MF5`). `rev` and `branch` belong to `git` |
| **D3: No duplicates** | A name gets one entry across every dependency table, top-level and feature alike: `import x` has to lead to one package. An exclusive group's options are alternatives, so each may name it |
| **D3a: An entry is named for its package** | An entry's name is the `name` in the dependency's own `rask.toml`, which is what `import` uses. An entry named anything else is refused when the dependency loads: `import foo` would find nothing, and `foo`'s `allow` would grant nothing |
| **D3b: A package imports what it declares** | A dependency's `import` reaches its own sub-packages and the dependencies its own `rask.toml` lists, nothing else. A dependency the program happens to list too is no exception: whether a library builds must not depend on what the program using it depends on (E0233) |
| **D4: Scopes** | `dev-dependencies` for test deps, `build-dependencies` for build script deps. Any other table is an error (`struct.manifest/MF3`) |
| **D4a: A dev dep goes where the test blocks go** | A release build strips `test` blocks (`std.testing/T1`), so it links no dev dependency and drops the now-dead imports with them. Every other build keeps the test blocks and links the deps they need. A use that survives the strip — ordinary code reaching a dev dep — names the scope and fails |
| **D4b: Scopes don't inherit** | Only the root's scoped deps are linked. A dependency's own dev deps belong to its own test run; pulling them in would link half the tree to run one test |

```toml
[dependencies]
http   = { registry = "^2.0" }
epoll  = { registry = "^1.0", target = "linux" }
shared = { path = "../shared" }
tls    = { git = "https://github.com/x/tls", branch = "main" }
tokio  = { registry = "^1.0", with = ["rt-multi-thread", "net"] }
```

| Key | Type | Purpose |
|-----|------|---------|
| `registry` | version range | From the registry |
| `path` | string | Local path dependency |
| `git` | string | Git repository URL |
| `rev` | string | Git revision (with `git`) |
| `branch` | string | Git branch (with `git`) |
| `target` | string | Platform filter |
| `with` | list | Enable features of the dependency |
| `allow` | list | Permitted capabilities (PM3) |
| `select` | table | Exclusive feature choices (FG5) |
| `feature` | string | Additional feature gate |

## Dependency Permissions

I chose compile-time capability inference over author annotations — the compiler scans imports, so capabilities track actual behavior rather than trust. A JSON parser that quietly imports `io.net` can't hide it.

| Rule | Description |
|------|-------------|
| **PM1: Inferred** | Capabilities are inferred from stdlib imports and `unsafe` blocks, not declared by package authors |
| **PM2: Root unrestricted** | Root package has no capability restrictions — only dependencies are gated |
| **PM3: Consumer consent** | `allow = ["net", "read"]` on the dependency — explicit opt-in |
| **PM4: Build enforcement** | Compiling errors if a dep uses capabilities not covered by `allow`, on every command and backend (`build`, `run`, `test`, `check`, `--interp`) |
| **PM5: Lock file tracking** | `rask.lock` records inferred capabilities per package (struct.packages/LK5) |
| **PM6: Update detection** | `rask update` warns if a dependency's capabilities changed |
| **PM7: Transitive** | A dep's capabilities include its transitive deps' capabilities |
| **PM8: Build script sandbox** | Dependency build scripts run sandboxed by default (SB1-SB7) — structured APIs work without escape, `exec()` gated by `build_exec` |
| **PM9: build_exec gating** | `exec()` and `exec_output()` in build scripts require `allow: ["build_exec"]` on the dep. Structured APIs don't require it |
| **PM10: Structured build APIs** | `compile_c`, `compile_rust`, `pkg_config`, `link_library`, `write_source` need no extra capabilities — sandboxed by construction |

| Import prefix | Capability |
|---------------|------------|
| `io.net`, `http` | `net` |
| `io.fs` | `read`, `write` |
| `os.exec`, `os.process` | `exec` |
| `unsafe` blocks, `extern` declarations | `ffi` |
| `exec()` / `exec_output()` in `func build()` | `build_exec` |

```toml
[dependencies]
http-client  = { registry = "^2.0", allow = ["net"] }
parser       = { registry = "^1.0" }                          # no capabilities needed — silent
native-lib   = { registry = "^3.0", allow = ["ffi", "read"] } # uses extern + file reading
protobuf-gen = { registry = "^2.0", allow = ["build_exec"] }  # build script calls protoc via exec()
```

```
error[E0230]: dependency `sketchy-lib` uses network access (io.net, http) but isn't allowed to
  --> sketchy-lib/src/client.rk:3:1
    |
  3 | import io.net
    | ^^^^^^^^^^^^^ this needs `net`
    = fix: add `allow = ["net"]` to `sketchy-lib`'s entry in rask.toml
```

```
ERROR [struct.build/PM9]: build_exec capability required
   dependency 'protobuf-gen' build script calls exec("protoc") but is not allowed
   add `allow = ["build_exec"]` to protobuf-gen in rask.toml
```

## Features

| Rule | Description |
|------|-------------|
| **F1: Optional deps** | Deps in a feature's tables are gated by that feature |
| **F2: Code-only features** | Features without deps are flags for `comptime if` |
| **F3: Default features** | `default = true` — users disable with `--no-default-features` |
| **F4: Scopes nest** | A feature's dev and build deps go in its own `dev-dependencies` and `build-dependencies` tables |
| **F5: No duplicates** | Same dep in multiple features is an error — gate it on the other with `feature = "other"` |
| **F6: No circular enables** | Circular `enables` references are a compile error |

```toml
[features.ssl.dependencies]
openssl = { registry = "^3.0" }
ring    = { registry = "^0.17", feature = "crypto" }

[features.full]
enables = ["ssl", "verbose"]

[features.verbose]   # code-only flag
```

### Exclusive Feature Groups

| Rule | Description |
|------|-------------|
| **FG1: Mutual exclusion** | `[exclusive-features.<name>]` — exactly one option selected |
| **FG2: Required default** | Every group names its `default` option |
| **FG3: Named options** | Each `options.<name>` table holds that option's dependencies |
| **FG4: Selector agreement** | If multiple deps select different options, resolution fails with a conflict error showing both sources |
| **FG5: Consumer selection** | Consumers select through `select` on the dependency: `select = { runtime = "tokio" }` |
| **FG6: Root wins** | Root package's selection overrides transitive selections |

```toml
[exclusive-features.runtime]
default = "tokio"
options.tokio     = { tokio     = { registry = "^1.0" } }
options.async-std = { async-std = { registry = "^1.12" } }
```

Consumer selects which option:

```toml
[dependencies]
my-server = { registry = "^2.0", select = { runtime = "tokio" } }
```

```
ERROR [struct.build/FG4]: exclusive feature conflict
  "runtime" for my-db:
    dep-a selects "tokio"     (via my-db = { ..., select = { runtime = "tokio" } })
    dep-b selects "async-std" (via my-db = { ..., select = { runtime = "async-std" } })

FIX: Override in the root rask.toml:
  my-db = { registry = "^1.0", select = { runtime = "tokio" } }
```

## Profiles

| Rule | Description |
|------|-------------|
| **PR1: Built-in** | `debug` and `release` are built in. A package may declare either to change its settings, without `inherits` |
| **PR2: Inheritance** | Any other profile names its parent in `inherits`: `debug` (the default), `release` or another profile of the same package. A key the profile leaves out comes from the parent. A name is a lowercase letter followed by lowercase letters, digits, `-` and `_`, since it names the build's directory under `build/`. A bad name, an unknown parent or a circle is an error when the package builds |
| **PR3: Base** | Every chain ends at `debug` or `release`, its base. A release-based build strips `test` blocks and leaves out `[dev-dependencies]` (`std.testing/T1`). `cfg.debug` is true for a debug-based build. Everything else is a key |
| **PR4: Root only** | The manifest of the directory being built decides: the package, or the workspace root for a workspace. A member's or a dependency's `[profiles]` are unused |

```toml
[profiles.embedded]
inherits = "release"
opt-level = "size"
strip = true

[profiles.release-safe]
inherits = "release"
checks = true
```

| Key | Type | Values | `debug` | `release` |
|-----|------|--------|---------|-----------|
| `inherits` | string | Profile name | | |
| `opt-level` | string | `"none"`, `"speed"`, `"size"` | `"none"` | `"speed"` |
| `debug-info` | bool | DWARF for the program and the runtime | `true` | `false` |
| `checks` | bool | The debug checks: unsafe pointer checks (`mem.unsafe`) and the C runtime's assertions | `true` | `false` |
| `strip` | bool | Strip the symbol table from the binary | `false` | `false` |

`opt-level` applies to the program, the C runtime and a build script's `compile_c` alike: `none` is Cranelift's `none` and `-O0`, `speed` is `speed` and `-O2`, `size` is `speed_and_size` and `-Os`. `compile_c` puts those flags, and `-g` with `debug-info`, ahead of the package's own (`ctx.profile.cflags()` gives them to a script that runs `cc` itself). `compile_rust` builds with `--release` unless it is `none`.

`rask build --profile embedded` and `rask run --profile embedded` build into `build/embedded/`. `rask test` always builds `debug`, as the root declares it. The profile's name is `cfg.profile`; a library that asks whether it is in a release build tests `!cfg.debug`, since the root may name its profiles anything.

I left out four keys other build systems have. `overflow-checks` would contradict `type.overflow/OV4`, which keeps overflow the same in every build. `lto` and `codegen-units` have nothing to act on: Cranelift writes one object per package and there's no link-time optimiser behind it. `panic = "abort"` waits on the bare-metal mode (`analysis.bare-metal`); `ctrl.panic` keeps unwind semantics either way.

Release 3 of the `rask-package` schema removed those four, so an older manifest that sets one still loads and the value is dropped. It did nothing then either. The old numbered `opt-level` values become `"0"` → `none`, `"1"`, `"2"`, `"3"` → `speed`, `"s"`, `"z"` → `size`; going back down, `speed` is `"2"` and `size` is `"s"`.

## Build Scripts

| Rule | Description |
|------|-------------|
| **BL1: Separate unit** | `build.rk` is compiled before the main package |
| **BL2: Full language** | Build scripts have full Rask available (I/O, pools, concurrency, C interop) |
| **BL3: No self-import** | Can't import the package being built — circular dependency error |
| **BL4: Auto-import** | Build module auto-imported — `BuildContext`, `CompileOptions`, etc. available without `import` |

```rask
func build(ctx: BuildContext) -> void or Error {
    try ctx.declare_dependency("schema.json")
    let schema = try fs.read_text("schema.json")
    try ctx.write_source("types.rk", generate_types(schema))
}
```

### BuildContext

<!-- test: parse -->
```rask
struct BuildContext {
    public package_name: string
    public package_version: string
    public package_dir: Path
    public profile: ProfileInfo
    public target: Target
    public host: Target
    public features: Set<string>
    public gen_dir: Path
    public out_dir: Path
}

struct ProfileInfo {
    public name: string
    public release: bool
    public opt_level: string
    public debug_info: bool
    public checks: bool
    public strip: bool
}

struct Target {
    public arch: string
    public os: string
    public env: string
    public triple: string
}

struct CompileOptions {
    public sources: Vec<string>
    public include: Vec<string> = []
    public flags: Vec<string> = []
}

struct RustCrateOptions {
    public path: string
    public cbindgen: bool = false
}
```

`arch`, `os` and `env` are spelled as `cfg.arch`, `cfg.os` and `cfg.env` are (`env` is `gnu`, `musl`, `msvc` or `unknown`); `triple` is the full one, for tools that want it. `features` holds the names this build enabled, defaults included. `ProfileInfo` is the resolved profile: its name, whether its base is `release` (PR3), and every key, with `opt_level` spelled as in the manifest.

`CompileOptions.sources` are relative to the package; a `*` in the last part matches any run of characters (`"vendor/zlib/*.c"`), and a pattern that matches nothing is an error. Each `include` becomes a `-I`.

`RustCrateOptions.path` is the crate's directory, relative to the package. The crate has `crate-type = ["staticlib"]` and exports `extern "C"` functions. `compile_rust` runs cargo in `out_dir` (`--release` for the release profile, `--target <triple>` when cross-compiling), links the one static library it produces, and declares the crate's `Cargo.toml` and `src/**/*.rs` as build inputs. With `cbindgen: true` it also runs `cbindgen` to write `<lib>.h` into `out_dir`.

### Methods

| Method | Description |
|--------|-------------|
| `write_source(name, code)` | Write `.rk` file to `.rk-gen/` (auto-included in compilation) |
| `write_file(name, data)` | Write arbitrary file to `out_dir` |
| `declare_dependency(path)` | Mark file as build input (triggers rebuild on change) |
| `compile_c(opts: CompileOptions)` | Compile C sources to object files |
| `compile_rust(opts: RustCrateOptions)` | Compile Rust crate via cargo (C ABI, cbindgen) |
| `link_library(name)` | Link with system library (`-l`) |
| `link_search_path(path)` | Add library search path (`-L`) |
| `pkg_config(name)` | Use pkg-config for flags |
| `step(name, inputs, body, tool = "")` | Declare an incremental build step (ST1-ST6, TV1) |
| `exec(program, args)` | Run external command, error on non-zero exit |
| `exec_output(program, args)` | Run command, capture stdout as string |
| `tool_version(program, flag)` | Record tool version for cache invalidation (TV2) |
| `env(name) -> string?` | Read environment variable |
| `warning(msg)` | Emit build warning |
| `is_cross_compiling() -> bool` | `target.triple != host.triple` |
| `find_program(name) -> Path?` | Search PATH for executable |

The build script's result is cached on `build.rk`, its declared dependencies, and the profile, target and features, since the script can read all of them.

### Incremental Steps

| Rule | Description |
|------|-------------|
| **ST1: Input hashing** | Step inputs are content-hashed. Step skipped if all hashes match previous run |
| **ST2: Glob inputs** | Input paths can use globs: `"src/proto/*.proto"` |
| **ST3: Isolation** | Steps run sequentially in declaration order |
| **ST4: Failure stops** | If a step fails, subsequent steps don't run |
| **ST5: Cache location** | Step hashes stored in `build/.build-cache/steps/` |
| **ST6: Backwards compatible** | `declare_dependency()` still works — single implicit step covering the whole `build()` function |

```rask
func build(ctx: BuildContext) -> void or Error {
    try ctx.step("codegen", ["schema.json"], || {
        let schema = try fs.read_text("schema.json")
        try ctx.write_source("types.rk", generate_types(schema))
    })

    try ctx.step("protobuf", ["api.proto"], || {
        try ctx.exec("protoc", ["--rask_out=.rk-gen/", "api.proto"])
    }, tool: "protoc")
}
```

`tool` comes after the body because it has a default, and once a call names an argument the rest are named too, so a closure can't follow `tool:`.

| Rule | Description |
|------|-------------|
| **TV1: Tool fingerprint** | When `tool` is specified (a program name, looked up on `PATH`), the step also hashes the program's path and its `--version` output. A tool that isn't on `PATH` is an error |
| **TV2: Version command** | `ctx.tool_version("protoc", "--version")` — records version string in cache |

## Build Script Sandbox

Your code is trusted. Their code is sandboxed. Dependency build scripts run in an OS-native sandbox that restricts filesystem access, blocks network, and filters environment variables. Structured build APIs (`compile_c`, `pkg_config`, etc.) work inside the sandbox — only `exec()` requires explicit permission.

| Rule | Description |
|------|-------------|
| **SB1: Deps always sandboxed** | Dependency build scripts run sandboxed — no network, restricted filesystem. No opt-out |
| **SB2: Filesystem scope** | Read: package source dir, declared inputs, system lib paths. Write: `build/`, `.rk-gen/` only |
| **SB3: No network** | Build scripts cannot access the network. Downloads belong in dependency resolution, not build scripts |
| **SB4: Env whitelist** | Build scripts see `PATH`, `HOME`, `CC`, `CXX`, `PKG_CONFIG_PATH`, `RASK_*`. All others hidden |
| **SB5: Root not sandboxed** | Root package build scripts are not sandboxed by default. Opt in with `sandbox = true` under `[package]` |
| **SB6: Structured APIs exempt** | `compile_c`, `compile_rust`, `pkg_config`, `link_library`, `write_source` work inside the sandbox without extra capabilities |
| **SB7: Platform implementation** | Sandbox uses OS-native isolation — spec defines behavior, not mechanism |

```
ERROR [struct.build/SB2]: sandbox violation
   build script for 'sketchy-lib' tried to read /home/user/.ssh/id_rsa
   build scripts can only read their own source directory and declared inputs
```

```
ERROR [struct.build/SB4]: sandbox violation
   build script for 'aws-codegen' tried to read environment variable AWS_SECRET_ACCESS_KEY
   only safe environment variables are exposed to build scripts (PATH, HOME, CC, CXX, PKG_CONFIG_PATH, RASK_*)
```

Root package opt-in (for CI with untrusted PRs):

```toml
[package]
name = "my-app"
version = "1.0.0"
sandbox = true     # sandbox own build script too — deps are always sandboxed regardless
```

## Build Pipeline

| Rule | Description |
|------|-------------|
| **LC1: Order** | Load `rask.toml` → resolve deps → compile build deps → run `func build()` → compile main package → link |
| **LC2: Caching** | Build script only re-runs when `build.rk` or declared dependencies change |
| **PP1: Package parallelism** | Independent packages compile in parallel (up to CPU count) |
| **PP2: Pipeline parallelism** | Package B's parsing can start while package A is still in codegen |
| **PP3: Jobs flag** | `--jobs N` or `-j N` controls parallelism. Default: CPU count |

PP1-PP3 aren't built. A pass that checked each package on its own thread was,
and it was wrong: it handed the checker one package's declarations and nothing
else, so a library that named a type from its own dependency failed with
`unknown type` before the real check ran (#1295). The real check merges every
package into one program and checks that, which is also what monomorphization
needs. Parallelism has to come back inside that, not as a second pass beside it.

```
rask build
  ├─ 1. Find rask.toml (or use defaults)
  ├─ 2. Load the manifest (PK3, struct.manifest/LD1)
  ├─ 3. Resolve dependencies (maximal compatible)
  ├─ 4. Check rask.lock + verify capabilities (PM4) + verify signatures (SG4)
  ├─ 5. Download missing deps
  ├─ 6. Run build steps (if build() exists) — sandboxed for deps (SB1)
  ├─ 7. Compile (every package's declarations merged into one program)
  │     ├─ Parse → Resolve → Type-check → Ownership-check
  │     ├─ Monomorphize → MIR → Cranelift/LLVM
  │     └─ Emit object file
  ├─ 8. Link → build/<profile>/<name>
  └─ 9. Report result
```

| Trigger | Runs build script? |
|---------|------|
| First build | Yes |
| No changes | No (cached) |
| `build.rk` modified | Yes |
| Declared dependency modified | Yes |
| `rask build --force` | Yes |

### Compilation Cache

| Rule | Description |
|------|-------------|
| **XC1: Local cache** | `~/.rask/cache/compiled/` stores compiled artifacts by cache key |
| **XC2: Hit = skip** | If cache key matches, skip compilation and use cached artifact |
| **XC3: Signature-based invalidation** | Dependency change only invalidates if its public API signature changes |
| **XC4: Cache size limit** | Default 2 GB. Configurable via `RASK_CACHE_SIZE`. LRU eviction |
| **XC5: No cache flag** | `--no-cache` forces full recompilation |

## Conditional Compilation

| Rule | Description |
|------|-------------|
| **CC1: comptime if** | Use `comptime if cfg.field` in regular code (the manifest has no conditionals, PK2) |
| **CC2: cfg fields** | `os`, `arch`, `env`, `profile`, `features` |

```rask
func get_backend() -> Backend {
    comptime if cfg.os == "linux" {
        return LinuxBackend.new()
    } else {
        return GenericBackend.new()
    }
}
```

## CLI

All commands live under the `rask` binary. No separate tools.

| Command | Description |
|---------|-------------|
| `rask build` | Build current package (debug profile) |
| `rask build --release` | Build with release profile |
| `rask build --profile <name>` | Build with a profile from `[profiles]` (PR2); `rask run` takes it too |
| `rask build --target <triple>` | Cross-compile |
| `rask run [file] [-- args]` | Build and execute |
| `rask test [filter]` | Build and run tests |
| `rask bench [filter]` | Build and run benchmarks |
| `rask check` | Type-check without codegen |
| `rask watch [command]` | File watch + auto-rebuild |
| `rask add <pkg> [version]` | Add dependency to rask.toml |
| `rask remove <pkg>` | Remove dependency from rask.toml |
| `rask migrate --to <N>` | Rewrite rask.toml for schema version N (`struct.manifest/MG1`) |
| `rask fetch` | Download dependencies |
| `rask update [pkg]` | Update to latest compatible versions |
| `rask publish` | Publish to registry |
| `rask vendor` | Copy deps to `vendor/` for offline builds |
| `rask audit` | Check deps for known vulnerabilities |
| `rask clean` | Remove build artifacts |
| `rask clean --all` | Remove build artifacts + cache |

| Rule | Description |
|------|-------------|
| **CL1: Zero-config default** | `rask build` works with no flags, no rask.toml, no config |
| **CL2: Consistent flags** | `--release`, `--target`, `--verbose` work on all build commands |
| **CL3: Machine-readable output** | `--format json` on all commands for CI integration |
| **CL4: Exit codes** | 0 = success, 1 = build error, 2 = usage error |

### rask add

| Rule | Description |
|------|-------------|
| **AD1: Registry lookup** | Without a version, asks the registry for its newest stable release and writes `^` of it. Pre-releases are only added when named exactly |
| **AD2: Preserves formatting** | Inserts the dependency with a comment- and format-preserving TOML edit; nothing else in the file changes |
| **AD3: Dedup check** | Error if the name is already a dependency anywhere in the file (suggest `rask update`) |
| **AD4: Lock update** | Runs resolution and updates `rask.lock` after adding. If that fails, `rask.toml` is put back as it was |
| **AD5: Capability prompt** | Prompts if the registry says the dep uses capabilities, and writes `allow` on yes. Without a terminal to ask on, `--allow` has to name them |

```
$ rask add http
  Added http = { registry = "^2.1.0", allow = ["net"] }

$ rask add openssl --feature ssl
  Added openssl = { registry = "^3.1.0" } to [features.ssl.dependencies]

$ rask add mock-server --dev
  Added mock-server = { registry = "^2.0.0" } to [dev-dependencies]
```

### rask remove

| Rule | Description |
|------|-------------|
| **RM1: Unused check** | Warns if removing a dep that other deps depend on transitively |
| **RM2: Lock update** | Updates `rask.lock` after removing |

## Output Directory

```
myproject/
  rask.toml
  main.rk
  .rk-gen/                      # Generated source files (build script output)
  build/
    debug/
      myproject                  # Debug binary
    release/
      myproject                  # Release binary
    aarch64-linux/
      release/
        myproject                # Cross-compiled binary
    .cache/                      # Compilation cache
    .build-cache/
      steps/                     # Build step hashes
```

| Rule | Description |
|------|-------------|
| **OD1: Default location** | `build/` in project root. Override with `RASK_BUILD_DIR` |
| **OD2: Profile directories** | `build/<profile>/` — `debug`, `release`, or custom profile name |
| **OD3: Target directories** | `build/<target-triple>/<profile>/` for cross-compilation |
| **OD4: Binary naming** | Binary name = package name from `rask.toml` (or directory name if no rask.toml) |
| **OD5: .gitignore** | `rask build` auto-creates `build/.gitignore` with `*` on first run |
| **OD6: Clean** | `rask clean` removes `build/` entirely. `rask clean --all` also removes `~/.rask/cache/` entries for this project |
| **OD7: Workspace binaries** | `rask build` builds all workspace executable members. `rask run --member <name>` selects which to run |

## Cross-Compilation

Cross-compilation for pure Rask code works without installing external toolchains. C interop cross-compilation requires a cross-linker (the compiler tells you what you need).

### Target Triples

Format: `<arch>-<os>` or `<arch>-<os>-<env>`

| Component | Values |
|-----------|--------|
| `arch` | `x86_64`, `aarch64`, `arm`, `riscv64`, `wasm32` |
| `os` | `linux`, `macos`, `windows`, `freebsd`, `none` (bare metal) |
| `env` | `gnu`, `musl`, `msvc` (optional, has sane defaults) |

| Rule | Description |
|------|-------------|
| **XT1: Host default** | No `--target` flag → build for host platform |
| **XT2: Pure Rask** | Cross-compiling pure Rask code requires only the compiler |
| **XT3: C interop** | Cross-compiling with C deps requires a cross-linker. Compiler reports what's missing |
| **XT4: cfg access** | `comptime if cfg.os`, `comptime if cfg.arch` resolve to target, not host |
| **XT5: Build script runs on host** | `func build()` always executes on the host machine |
| **XT6: Target in BuildContext** | `ctx.target.arch`, `ctx.target.os`, `ctx.target.env` available in build scripts |
| **XT7: Platform-specific deps** | `epoll = { registry = "^1.0", target = "linux" }` — only included when targeting linux |
| **XT8: Multi-target** | Multiple `--target` flags build for all specified targets |
| **XT9: Target list** | `rask targets` lists all available targets with tier info |

### Target Tiers

**Tier 1 (tested, guaranteed):** `x86_64-linux`, `aarch64-linux`, `x86_64-macos`, `aarch64-macos`

**Tier 2 (builds, best-effort):** `x86_64-windows-msvc`, `aarch64-windows-msvc`, `x86_64-linux-musl`, `aarch64-linux-musl`

**Tier 3 (community):** `riscv64-linux`, `x86_64-freebsd`

**Front end only:** `wasm32-none`, `arm-none`. They type-check and lower to MIR, and no backend emits code for them yet: Cranelift has no wasm and no 32-bit ARM. CI lowers every test program for `arm-none`, so 32-bit assumptions get caught before a backend exists. Building for one is an error that says so.

These short names are Rask's own spelling. Each maps to a full triple before
codegen sees it (`aarch64-macos` → `aarch64-apple-darwin`), and a name that
doesn't map is an error. Handing the short name to the target parser directly
is lenient in the worst way: it reads the architecture and defaults the rest,
so `aarch64-macos` produced an ELF object with nothing said about it.

## Watch Mode

| Rule | Description |
|------|-------------|
| **WA1: Default command** | `rask watch` → runs `rask check` on change (type-check only, no codegen — fastest feedback) |
| **WA2: Custom command** | `rask watch build`, `rask watch test`, `rask watch run` — any rask subcommand |
| **WA3: Debounce** | 100ms debounce — multiple rapid saves trigger one rebuild |
| **WA4: Scope** | Watches `.rk` files, `rask.toml`, `build.rk`, and declared build step inputs |
| **WA5: Clear output** | Clears terminal on each rebuild (disable with `--no-clear`) |
| **WA6: Error persistence** | Errors stay on screen until fixed (no scrolling away) |
| **WA7: Process management** | `rask watch run` kills the previous process before starting new one |
| **WA8: Signal forwarding** | Ctrl+C stops watch mode, sends SIGTERM to child process |

## Publishing & Distribution

These are deferred — rules defined for future implementation.

### Publishing

| Rule | Description |
|------|-------------|
| **PB1: Pre-checks** | `rask publish` runs check + test before uploading |
| **PB2: Required metadata** | `description` and `license` required for publishing |
| **PB3: Dry run** | `--dry-run` shows what would be published without uploading |
| **PB4: Authentication** | API token stored in `~/.rask/credentials` or `RASK_REGISTRY_TOKEN` |
| **PB5: No path deps** | Publish fails if package has path dependencies (struct.packages/RG3) |
| **PB6: Reproducible tarball** | Deterministic file ordering, no timestamps in archive |
| **PB7: Size limit** | 10 MB max package size. Error with breakdown if exceeded |
| **PB8: Duck interfaces reported** | Publish reports the `duck interface` declarations the package carries (`type.generics/DT2`) as a warning with a count, not an error. `type.generics/DT1` already keeps them out of the public API, so they can't affect a consumer — this is a reminder that a sketch shipped, not a gate |
| **PB9: Inferred signatures reported** | Publish reports non-public functions with omitted types or bounds (`type.gradual/GC11`), same treatment as PB8 and for the same reason: they can't break external callers |

Both are warnings on purpose. A release check earns an error by protecting someone; these two can only affect the package's own author, so they inform and get out of the way. The gates that do block a release are PB2, PB5, PB7, and the explicit-signature rules the type checker enforces before publish is even reached (`type.gradual/GC5`, `type.generics/DT1`).

```
WARNING [struct.build/PB8]: publishing 2 duck interfaces
   |
src/shapes.rk:12  duck interface Frobber {
src/render.rk:8   duck interface Drawable {
   |
WHY: a duck interface is a contract that was never written down — matched by
     shape. It can't reach consumers (DT1 keeps it package-internal), but
     inside the package accidental matches are still silent.

FIX: delete `duck`. For `Frobber`, 3 types already match by shape; the
     "harden duck interface" quick action (type.generics/DT4) inserts their
     conformance declarations:

  Widget implements Frobber {}
  Gadget implements Frobber {}
  Doohickey implements Frobber {}

     Or keep the sketch — `@allow(idiom/duck-interface)` silences the nudge.
```

```
WARNING [struct.build/PB9]: 7 non-public functions have inferred signatures
   |
src/parse.rk:34   func scan(input, pos) {
src/parse.rk:61   func fold(items) -> Node or _ {
   ... 5 more (rask lint --rule idiom/inferred-signature for the full list)
   |
WHY: inference is for code you're still sketching. These are fine — they're
     fully type-checked and invisible outside the package — but a body edit
     can shift the inferred signature and break callers inside the package.

FIX: "Make signature explicit" (per function), or ignore — this is not a gate.
```

### Signing

| Rule | Description |
|------|-------------|
| **SG1: Sign on publish** | `rask publish` signs the tarball with the author's Ed25519 key |
| **SG2: Unsigned flag** | Publishing without a key requires explicit `--unsigned` |
| **SG3: Registry stores signatures** | Registry stores detached signatures alongside tarballs |
| **SG4: Verify on fetch** | `rask fetch` verifies signatures. Mismatch = hard error, no `--skip-verify` |
| **SG5: TOFU** | First publish of a package records the signing key. Subsequent publishes must match or use explicit rotation (KM2) |
| **SG6: Lock file fingerprint** | `rask.lock` records expected signing key fingerprint per registry package (struct.packages/LK8) |
| **SG7: Grandfathered** | Packages published before signing was required are verified by checksum only (LK3) |

```
ERROR [struct.build/SG4]: signature verification failed
   package 'http-client' version 2.1.0 — signature does not match known key
   expected key: ed25519:a1b2c3d4...
   got key:      ed25519:e5f6g7h8...
```

### Key Management

| Rule | Description |
|------|-------------|
| **KM1: Key storage** | Ed25519 private key in `~/.rask/credentials` alongside API token (PB4) |
| **KM2: Key rotation** | `rask keys rotate` generates new key, publishes rotation record signed by old key |
| **KM3: Multi-key** | A package can have multiple authorized keys (team publishing) |

| Command | Description |
|---------|-------------|
| `rask keys generate` | Generate Ed25519 keypair, store in `~/.rask/credentials` |
| `rask keys list` | Show key fingerprints and associated packages |
| `rask keys rotate` | Rotate signing key — new key signed by old |

### Vendoring

| Rule | Description |
|------|-------------|
| **VD1: Copy** | `rask vendor` copies all resolved dependencies to `vendor/` |
| **VD2: Checksum preserved** | Vendored packages include their checksums for integrity |
| **VD3: vendor-dir config** | `vendor-dir = "vendor"` under `[package]` enables vendor resolution |
| **VD4: Priority** | Vendor dir takes priority over registry. Lock file still required |
| **VD5: Offline** | With vendored deps, `rask build` works without network access |

### Dependency Auditing

| Rule | Description |
|------|-------------|
| **AU1: Advisory database** | Fetches from `https://advisories.rask-lang.dev` |
| **AU2: Lock file based** | Checks exact versions from `rask.lock`, not constraints from `rask.toml` |
| **AU3: Exit code** | Returns non-zero if vulnerabilities found (for CI gates) |
| **AU4: Ignore list** | `rask audit --ignore CVE-2024-1234` for acknowledged risks |
| **AU5: Offline mode** | `rask audit --db ./advisory-db.json` for air-gapped environments |

## Error Messages

```
rask.toml: line 5: duplicate key `dependencies.http`
```

```
ERROR [struct.build/BL3]: circular dependency
   |
8  |  import myapp
   |  ^^^^^^^^^^^^ build script cannot import the package being built
```

## Edge Cases

| Case | Rule | Handling |
|------|------|----------|
| No `rask.toml` | PK4 | Name from directory, version 0.0.0, no deps |
| Only `[package]` | PK1 | Valid — declares identity only |
| Misspelled key | PK1 | Error naming the nearest valid key (`struct.manifest/MF3`) |
| Build script imports main package | BL3 | Compile error |
| Generated file conflicts with source | BL1 | Compile error: duplicate file |
| Dep with both `path` and `git` | D2 | Error: pick exactly one source |
| Circular `enables` | F6 | Compile error |
| Dep needs capabilities but no `allow` | PM4 | Build error with fix suggestion |
| Build script reads outside source dir | SB2 | Sandbox error with path shown |
| Build script accesses hidden env var | SB4 | Sandbox error — variable not in whitelist |
| Dep build script calls `exec()` without `build_exec` | PM9 | Build error with fix suggestion |
| Root uses `sandbox: true` + `exec()` | SB5 | Works — root chooses its own restrictions |
| Signature mismatch on fetch | SG4 | Hard error — no override |
| Package predates signing | SG7 | Checksum-only verification (LK3) |

---

## Appendix (non-normative)

### Rationale

**PK1 (rask.toml):** This was a `package` block in `build.rk`, in Rask syntax, for one language and one file. It cost more than it bought: every tool that wanted a dependency list (Renovate, a registry indexer, an editor plugin) had to parse Rask, and `rask add` needed a Rask-aware editor to keep formatting. A manifest is shallow data, which is where TOML is strongest, and the type checking the Rask block gave comes back through the schema (`struct.manifest`). Code stays in `build.rk`, which most packages don't need.

**BL2 (full language):** Build scripts need I/O, external tool execution, and sometimes concurrency. Restricting them to a subset creates artificial limitations. Full language access makes complex build scenarios (protoc, cbindgen, code generation) straightforward.

**PM1 (import-inferred permissions):** I could have gone with author-declared capabilities (like npm's `engines` field) or process-level permissions (like Deno's `--allow-net`). Author declarations are trust-based — a malicious package just lies. Process-level permissions work but check at runtime, not compile time. Import-inferred capabilities are verifiable (the compiler traces the import graph), catch issues before any code runs, and don't add annotation burden to package authors. The tradeoff: `unsafe`/FFI is the escape hatch — a package with `allow = ["ffi"]` can do anything through C calls. But `ffi` is a loud, visible capability, and if a JSON parser needs it, that's a red flag.

**FG1-FG6 (exclusive features):** Cargo features are additive-only — you can't express "pick exactly one backend." This causes real bugs: sqlx with both tokio and async-std enabled, openssl with conflicting vendoring options. Exclusive groups solve this with a table of their own, `[exclusive-features]`. Additive features keep set-union resolution. Exclusive groups require all selectors to agree, with clear conflict errors showing both sources. Root override is the escape hatch.

**SB1 (default sandbox):** I chose to always sandbox dependency build scripts because the threat model is supply chain attacks — you can't trust a package to opt into its own restrictions. Root package build scripts are unsandboxed by default because the threat model doesn't include your own code. For CI with untrusted PRs, `sandbox = true` opts in. Structured APIs (`compile_c`, `pkg_config`, etc.) cover most build needs without sandbox escape.

**PM9 (build_exec as separate capability):** I separated `build_exec` from runtime `exec` because they're different trust decisions. A git library that shells out to `git` at runtime (`allow = ["exec"]`) is different from a library whose build script calls `protoc` (`allow = ["build_exec"]`). Most deps with build scripts only use structured APIs and need zero special permissions — that's the design goal.

**SG1 (package signing):** Checksums (LK3) verify integrity — the bits you got match what was published. Signing verifies provenance — the bits were published by someone who holds the key. TOFU is pragmatic: a full PKI adds complexity most users won't engage with. The first publish establishes the key binding; the common attack (compromised registry serving modified packages) is caught without a trust hierarchy. Ed25519 because it's fast, small keys/signatures, widely implemented.

### Sandbox Platform Mechanisms

The sandbox spec (SB1-SB7) defines behavior. Platform mechanisms are implementation details:

- **Linux:** Mount namespace (bind-mount source dir, build dir, system lib paths read-only) + network namespace (no interfaces). Lightweight — similar to what Flatpak/bubblewrap use.
- **macOS:** Seatbelt profile via `sandbox_init()` — deny network, allow file-read on source/system paths, allow file-write on build dir. The kernel mechanism behind App Sandbox.
- **Windows:** AppContainer with explicit capability grants for filesystem paths. Provides filesystem and network isolation.

### Comptime vs Build Scripts

| Task | Use | Why |
|------|-----|-----|
| Compute lookup tables | Comptime | Pure computation |
| Embed file contents | Comptime (`@embed_file`) | Safe, read-only |
| Generate code from schema | Build script | Needs parsing libraries |
| Call external tools (protoc) | Build script | Subprocess execution |
| Compile C sources | Build script | C compiler invocation |
| Feature-based code paths | `comptime if cfg` | Compile-time branching |

### Rust Crate Integration

Rust crates exporting C ABI functions can be compiled and linked via `compile_rust`. The Rust crate produces a static library; an optional cbindgen step generates a C header that Rask imports with `import c`.

<!-- test: skip -->
```rask
func build(ctx: BuildContext) -> void or Error {
    try ctx.compile_rust(RustCrateOptions(
        path: "vendor/fast-hash"
        cbindgen: true
    ))
    return
}
```

### Testing Build Scripts

```rask
@test
func roundtrip_codegen() -> bool {
    let output = generate_types('{"name": "string"}')
    assert output.contains("name: string")
    return true
}
```

Run with: `rask test build.rk`

### Full Example

```toml
schema = "rask-package@1"

[package]
name = "my-api"
version = "1.0.0"
description = "REST API server"
license = "MIT"

[dependencies]
http          = { registry = "^2.0", allow = ["net"] }
json          = { registry = "^1.5" }
epoll         = { registry = "^1.0", target = "linux" }
protobuf-rask = { registry = "^0.9", allow = ["build_exec"] }

[dev-dependencies]
mock-server = { registry = "^2.0" }

[features.ssl.dependencies]
openssl            = { registry = "^3.0", target = "linux", allow = ["ffi"] }
security-framework = { registry = "^2.0", target = "macos" }

[features.full]
enables = ["ssl", "logging"]

[features.logging]

[profiles.staging]
inherits = "release"
debug-info = true
```

And `build.rk`, because this package generates code:

```rask
func build(ctx: BuildContext) -> void or Error {
    try ctx.step("protobuf", ["api.proto"], || {
        try ctx.exec("protoc", ["--rask_out=.rk-gen/", "api.proto"])
    }, tool: "protoc")
}
```

### Implementation Status

| Feature | Status |
|---------|--------|
| Manifest in `rask.toml` (PK1-PK4) | Implemented (`struct.manifest`) |
| `rask build` end-to-end pipeline | Implemented |
| Output directories (OD1-OD5) | Implemented |
| Build scripts (BL1-BL3): `BuildContext` written in Rask (`stdlib/build.rk`), run on rask-miri, with `Target`, `ProfileInfo`, `features`, `compile_c(opts)`, `compile_rust(opts)` and `step(..., tool:)` | Implemented. `compile_rust`'s `cbindgen` isn't covered by a test |
| Build script caching (LC1-LC2) | Implemented |
| Compilation caching (XC1-XC5) | Implemented |
| Parallel dependency checking (PP1-PP3) | Not implemented |
| Capability inference (PM1-PM8) | Implemented |
| Lock file system (LK1-LK7) | Implemented |
| Feature resolution (F1-F6, FG1-FG6) | Implemented |
| Dependency scopes (D4, D4a, D4b) | Implemented |
| `rask add`/`remove` (AD1-AD5, RM1-RM2) | Implemented. Without a terminal, AD5's prompt becomes an error asking for `--allow` |
| `rask init` project scaffolding | Implemented |
| `rask fetch` dependency validation | Implemented |
| `rask update` lock regeneration | Implemented |
| `rask clean` (OD6) | Implemented |
| `rask targets` (XT9) | Implemented |
| `rask watch` (WA1-WA8) | Implemented |
| CLI flags: --release, --target, --verbose (CL1-CL4) | Implemented |
| Profiles (PR1-PR4) | Implemented |
| Remote registry (RG1-RG4) | Implemented |
| Vendoring (VD1-VD5) | Implemented |
| Workspaces (WS1-WS3) | Implemented |
| Conditional compilation (CC1-CC2) | Implemented |
| Cross-compilation toolchain (XT1-XT8) | Not started |
| Build script sandbox (SB1-SB7) | Not started |
| Build exec gating (PM9-PM10) | Implemented |
| Package signing (SG1-SG7, KM1-KM3) | Implemented |

### See Also

- `struct.manifest` — how `rask.toml` is read, checked and migrated
- `struct.modules` — module system, imports, visibility
- `struct.packages` — versioning, dependency resolution, lock files
- `ctrl.comptime` — compile-time execution
