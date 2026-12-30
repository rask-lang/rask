// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Shared linking utilities for compile and build commands.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process;
use rask_ast::Profile;

use crate::output;

/// Sources that require pthreads (Linux, macOS — not Windows/bare-metal).
const PTHREAD_SOURCES: &[&str] = &[
    "thread.c",
    "threadpool.c",
    "channel.c",
    "sync.c",
];

/// Linux-only: the green scheduler, whose poller is epoll.
const LINUX_SOURCES: &[&str] = &[
    "green.c",
];

/// Every other `.c` under the runtime directory — the portable set, read from
/// the directory rather than listed here.
///
/// It used to be a 21-entry constant, which is a directory listing a human had
/// to keep in step. `unicode_text.c` was added to the tree and to that list in
/// the same change, so every `rask` binary built before it linked a `string.c`
/// that called into a file it had never heard of — three `undefined reference to
/// rask_canonical_decompose`-style lines, on programs that used no strings, with
/// nothing pointing at the compiler being stale (#1041).
///
/// Subdirectories count: `core-math/` keeps the vendored math library in its
/// upstream shape, one directory per function with its own headers.
///
/// The platform lists above stay written down: which sources need pthreads and
/// which are Linux-only is knowledge, not something a listing can tell you.
/// Sorted, so link order and the cache key don't depend on readdir order.
fn portable_sources(runtime_dir: &Path) -> Result<Vec<String>, String> {
    let sources: Vec<String> = runtime_files(runtime_dir, "c")?
        .into_iter()
        .filter(|n| {
            !PTHREAD_SOURCES.contains(&n.as_str()) && !LINUX_SOURCES.contains(&n.as_str())
        })
        .collect();

    if sources.is_empty() {
        return Err(format!(
            "no runtime sources in {} — runtime is incomplete",
            runtime_dir.display()
        ));
    }
    Ok(sources)
}

/// Every file with extension `ext` under `dir`, as `/`-separated paths
/// relative to it, sorted.
pub fn runtime_files(dir: &Path, ext: &str) -> Result<Vec<String>, String> {
    fn walk(dir: &Path, prefix: &str, ext: &str, out: &mut Vec<String>) -> Result<(), String> {
        let entries = std::fs::read_dir(dir)
            .map_err(|e| format!("failed to read runtime dir {}: {}", dir.display(), e))?;
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else { continue };
            let rel = format!("{prefix}{name}");
            let path = entry.path();
            if path.is_dir() {
                walk(&path, &format!("{rel}/"), ext, out)?;
            } else if path.extension().and_then(|e| e.to_str()) == Some(ext) {
                out.push(rel);
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, "", ext, &mut out)?;
    out.sort();
    Ok(out)
}

/// Extra link-time inputs (libraries, object files, search paths).
#[derive(Default)]
pub struct LinkOptions {
    /// System libraries to link (-l flags, e.g. "m" for libm)
    pub libs: Vec<String>,
    /// Additional object files or C source files to link
    pub objects: Vec<String>,
    /// Library search paths (-L flags)
    pub search_paths: Vec<String>,
    /// Whether the binary outlives the command that asked for it.
    ///
    /// `rask compile` and `rask build` hand one over; `rask run` and `rask
    /// test` run it and delete it. Only the first kind is worth collecting
    /// debug symbols for — see the `dsymutil` call in `link_executable_with`.
    pub keeps_binary: bool,
    /// Link the sim runtime (sim.md): `-DRASK_SIM`. green.c stays in: under
    /// sim its workers are threads the seed schedules, so the run queues,
    /// steals and preemption that ship are the ones a seed replays (#1381).
    pub sim: bool,
}

/// Platform-specific linking configuration derived from a target triple.
struct TargetConfig {
    cc: String,
    cc_args: Vec<String>,
    sources: Vec<String>,
    link_flags: Vec<String>,
    /// Mach-O output, which keeps its debug info differently from ELF.
    macho: bool,
    sim: bool,
}

impl TargetConfig {
    fn for_target(target: Option<&str>, runtime_dir: &Path, sim: bool) -> Result<Self, String> {
        let host_os = std::env::consts::OS;
        let host_arch = std::env::consts::ARCH;
        let host_triple = format!("{}-{}", host_arch, host_os);

        let target_triple = target.unwrap_or(&host_triple);
        // Splitting the name on '-' and calling field 1 the OS is right for
        // Rask's own spelling and wrong for a full triple:
        // `aarch64-apple-darwin` came out as OS "apple" and the link refused
        // with "runtime not available for OS 'apple'". Both spellings go
        // through the target table first (#1185).
        let (target_arch, target_os) = rask_codegen::targets::arch_and_os(target_triple)?;
        let (target_arch, target_os) = (target_arch.as_str(), target_os.as_str());

        // Check runtime support for this OS
        match target_os {
            "linux" | "macos" => {}
            "windows" => return Err(format!(
                "cross-compilation to {} — Windows runtime not yet available",
                target_triple,
            )),
            "none" if target_arch == "wasm32" => return Err(format!(
                "cross-compilation to wasm32 — requires wasm-ld (not yet supported)",
            )),
            "none" => return Err(format!(
                "cross-compilation to {} — bare-metal runtime not yet available",
                target_triple,
            )),
            _ => return Err(format!(
                "cross-compilation to {} — runtime not available for OS '{}'",
                target_triple, target_os,
            )),
        }

        // The compiler `import c` asked for this target's system headers.
        let compiler = rask_c_parse::toolchain::c_compiler(target_arch, target_os)?;
        let (cc, cc_args) = (compiler.program, compiler.args);

        // Select runtime sources
        let mut sources = portable_sources(runtime_dir)?;
        match target_os {
            "linux" => {
                sources.extend(PTHREAD_SOURCES.iter().map(|s| s.to_string()));
                // RASK_NO_GREEN builds the source set macOS gets, on Linux.
                // Off Linux there is no green scheduler and the tasks run on
                // OS threads (`green_threads.c`), and nothing on a Linux
                // machine exercised that — which is how `spawn` came to fail
                // at link on macOS for two releases (#1180). This is the seam
                // that lets a Linux gate check it.
                if !no_green() {
                    sources.extend(LINUX_SOURCES.iter().map(|s| s.to_string()));
                }
            }
            "macos" => {
                sources.extend(PTHREAD_SOURCES.iter().map(|s| s.to_string()));
                // No green scheduler on macOS yet (needs kqueue backend), so
                // `green_threads.c` — in the portable set — supplies the
                // scheduler's entry points on top of pthreads.
            }
            _ => {}
        }

        // Platform-specific link flags
        let link_flags = match target_os {
            // `-lrt` for the preemption timer: `timer_create` lives in librt
            // before glibc 2.34, and in libc (with an empty librt) after.
            // `--gc-sections` / `-dead_strip`: drop the runtime functions the
            // program never reaches (see `profile_cflags`).
            "linux" => vec!["-no-pie".into(), "-Wl,--gc-sections".into(), "-lpthread".into(), "-lm".into(), "-lrt".into()],
            "macos" => vec!["-Wl,-dead_strip".into(), "-lpthread".into(), "-lm".into()],
            _ => vec![],
        };

        Ok(TargetConfig { cc, cc_args, sources, link_flags, macho: target_os == "macos", sim })
    }
}

/// Validate a target name — the same answer codegen will give.
///
/// It used to accept anything shaped like `arch-os`, which is why a
/// misspelling reached codegen and came back as an object in the wrong format
/// (#1185). One list, one answer.
pub fn validate_target(target: &str) -> Result<(), String> {
    rask_codegen::targets::codegen_triple(target).map(|_| ())
}

/// `validate_target`, for a command that has to emit code: a front-end-only
/// target is refused here, before the frontend spends its time on it.
pub fn validate_build_target(target: &str) -> Result<(), String> {
    validate_target(target)?;
    rask_codegen::targets::no_backend(target).map_or(Ok(()), Err)
}

/// What `cfg.*` answers for a build: the target's facts, or the host's when
/// there is no `--target`. Built before the front end runs, since that is
/// where `comptime if cfg.os` picks its branch.
pub fn build_cfg(
    target: Option<&str>,
    profile: &Profile,
    features: Vec<String>,
) -> Result<rask_compiler::CfgConfig, String> {
    let Some(t) = target else {
        return Ok(rask_compiler::CfgConfig::from_host(profile, features));
    };
    let (arch, os) = rask_codegen::targets::arch_and_os(t)?;
    let env = rask_codegen::targets::target_env(t)?;
    Ok(rask_compiler::CfgConfig::for_target(&arch, &os, &env, profile, features))
}

// ─── Runtime object cache ────────────────────────────────────────────────
//
// The runtime is 28 C files and they were recompiled from source on every
// `rask run`, `rask test` and `rask compile` — 1.8s of the 1.9s a hello-world
// takes, and ~10 minutes of a gate that gets through 373 files serially. The
// sources don't change between those invocations; only the Rask object does.
//
// So each source is compiled once into a cached `.o` and reused. Objects, not
// an archive: a static archive only contributes the members that resolve an
// undefined symbol, and passing every object explicitly keeps the link exactly
// as it was.

/// Compile flags for a profile — the ones that have to match between the
/// cached objects and the link, or the cache would hand back objects built
/// for a different build.
fn profile_cflags(profile: &Profile) -> Vec<String> {
    let mut flags = vec![profile.opt.cflag().to_string()];
    if profile.debug_info {
        flags.push("-g".to_string());
    }
    // The runtime's own assertions follow the profile's `checks`, the same
    // key that keeps the unsafe pointer checks (`struct.build/PR1`).
    if profile.checks {
        flags.push("-DRASK_DEBUG".to_string());
    }
    // One section per function and per object, so the link can drop what
    // the program never reaches. The runtime is linked whole (every object,
    // always), and without this hello world carried all of it: json, the
    // map, sim's fault injection, 784 KB for one println.
    flags.push("-ffunction-sections".to_string());
    flags.push("-fdata-sections".to_string());
    flags
}

/// The runtime is POSIX 2008 plus two platform extensions: `dladdr` for symbol
/// names in leak traces, `_SC_NPROCESSORS_ONLN` for the default worker count.
/// Each libc hides those behind its own macro, and each macro is inert on the
/// other platform. `compiler/runtime/Makefile` passes the same pair — the two
/// have to agree, or `make` builds a dialect nobody ships.
///
/// `-ffp-contract=off` is part of what a float means (`determinism/D12`): a
/// compiler free to fuse `a * b + c` into one rounding gives different bits on
/// a machine with FMA than on one without. gcc fuses by default outside strict
/// ISO mode and clang within an expression, so without the flag the runtime's
/// float code would answer differently on aarch64 than on x86-64.
fn feature_cflags(sim: bool) -> Vec<String> {
    let mut flags = vec![
        "-D_GNU_SOURCE".to_string(),
        "-D_DARWIN_C_SOURCE".to_string(),
        "-ffp-contract=off".to_string(),
    ];
    if no_green() {
        flags.push("-DRASK_NO_GREEN".to_string());
    }
    if sim {
        flags.push("-DRASK_SIM".to_string());
    }
    flags
}

/// Build without the green scheduler, on a platform that could have it.
///
/// `RASK_HAS_GREEN` in `rask_runtime.h` reads the same name, so the sources and
/// the headers agree. What it buys is the ability to run the no-green build on
/// Linux — the configuration every macOS program gets, and the one nothing here
/// could exercise.
fn no_green() -> bool {
    std::env::var("RASK_NO_GREEN").map(|v| v != "0").unwrap_or(false)
}

fn extra_cflags() -> Vec<String> {
    std::env::var("RASK_EXTRA_CFLAGS")
        .map(|e| e.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default()
}

/// Where cached runtime objects live.
///
/// Not the package's `build/.cache`: `rask run` on a loose file has no package,
/// and the runtime is the same for every package on the machine anyway.
fn runtime_cache_root() -> PathBuf {
    if let Ok(dir) = std::env::var("RASK_RUNTIME_CACHE") {
        return PathBuf::from(dir);
    }
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        return PathBuf::from(xdg).join("rask").join("runtime");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".cache").join("rask").join("runtime");
    }
    std::env::temp_dir().join("rask-runtime-cache")
}

/// Identity of one set of runtime objects: which compiler, which flags, and
/// the sources themselves.
///
/// Sources are keyed by size and mtime rather than content — the same trade the
/// package cache makes for the compiler binary. Editing `runtime/*.c` therefore
/// invalidates this on its own, which is a change for the better: the old
/// advice was that editing a runtime source did nothing until you remembered to
/// rebuild the archive by hand.
fn runtime_cache_key(
    config: &TargetConfig,
    runtime_dir: &Path,
    profile: &Profile,
) -> String {
    let mut hasher = DefaultHasher::new();
    env!("CARGO_PKG_VERSION").hash(&mut hasher);
    config.cc.hash(&mut hasher);
    config.cc_args.hash(&mut hasher);
    profile_cflags(profile).hash(&mut hasher);
    feature_cflags(config.sim).hash(&mut hasher);
    extra_cflags().hash(&mut hasher);
    config.link_flags.hash(&mut hasher);

    // Headers too: every source includes `rask_runtime.h`, so a change to it
    // is a change to all of them, and keying on the `.c` files alone handed
    // back objects built against the old header.
    let headers = runtime_files(runtime_dir, "h").unwrap_or_default();

    for src in config.sources.iter().chain(headers.iter()) {
        src.hash(&mut hasher);
        let path = runtime_dir.join(src);
        if let Ok(meta) = std::fs::metadata(&path) {
            meta.len().hash(&mut hasher);
            if let Ok(mtime) = meta.modified() {
                if let Ok(d) = mtime.duration_since(std::time::UNIX_EPOCH) {
                    d.as_nanos().hash(&mut hasher);
                }
            }
        }
    }
    format!("{:016x}", hasher.finish())
}

/// Compile the runtime once per (compiler, flags, sources) and reuse it.
///
/// Returns the object paths in `config.sources` order.
fn runtime_objects(
    config: &TargetConfig,
    runtime_dir: &Path,
    profile: &Profile,
) -> Result<Vec<PathBuf>, String> {
    let dir = runtime_cache_root().join(runtime_cache_key(config, runtime_dir, profile));
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("failed to create runtime cache dir {}: {}", dir.display(), e))?;

    let profile_flags = profile_cflags(profile);
    let features = feature_cflags(config.sim);
    let extra = extra_cflags();
    let mut objects = Vec::with_capacity(config.sources.len());

    for src in &config.sources {
        // `core-math/sin/sin.c` caches as `core-math-sin-sin.o`.
        let stem = src.trim_end_matches(".c").replace('/', "-");
        let obj = dir.join(format!("{}.o", stem));
        if obj.is_file() {
            objects.push(obj);
            continue;
        }

        // Compile to a private name and rename into place. `differential.sh`
        // runs many `rask` processes at once and they share this directory; a
        // rename is atomic, a half-written .o linked by a sibling is not.
        let tmp = dir.join(format!("{}.{}.tmp.o", stem, process::id()));
        let mut cmd = process::Command::new(&config.cc);
        cmd.args(&config.cc_args);
        cmd.args(&profile_flags);
        cmd.args(&features);
        // The link is -no-pie on Linux, so the objects must not be PIE either.
        if config.link_flags.iter().any(|f| f == "-no-pie") {
            cmd.arg("-fno-pie");
        }
        cmd.args(&extra);
        cmd.arg("-c").arg(runtime_dir.join(src));
        cmd.arg("-o").arg(&tmp);

        let status = cmd
            .status()
            .map_err(|e| cc_failed(&config.cc, &e))?;
        if !status.success() {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("compiling runtime source {} failed", src));
        }
        // A rename losing the race with a sibling process is fine — both wrote
        // the same bytes from the same source with the same flags.
        if let Err(e) = std::fs::rename(&tmp, &obj) {
            let _ = std::fs::remove_file(&tmp);
            if !obj.is_file() {
                return Err(format!("failed to install {}: {}", obj.display(), e));
            }
        }
        objects.push(obj);
    }

    Ok(objects)
}

/// Link with extra libraries and object files.
pub fn link_executable_with(
    obj_path: &str,
    bin_path: &str,
    opts: &LinkOptions,
    profile: &Profile,
    target: Option<&str>,
) -> Result<(), String> {
    let runtime_dir = find_runtime_dir()?;
    let config = TargetConfig::for_target(target, &runtime_dir, opts.sim)?;

    for src in &config.sources {
        if !runtime_dir.join(src).exists() {
            return Err(format!(
                "missing {} in {} — runtime is incomplete",
                src,
                runtime_dir.display()
            ));
        }
    }

    let runtime_objs = runtime_objects(&config, &runtime_dir, profile)?;
    let companion_objs = companions(obj_path, &config, profile)?;

    let mut cmd = process::Command::new(&config.cc);
    cmd.args(&config.cc_args);
    for flag in profile_cflags(profile) {
        cmd.arg(flag);
    }
    cmd.arg(obj_path); // Rask .o first: keeps our DWARF section offsets valid
    for obj in &runtime_objs {
        cmd.arg(obj);
    }
    for obj in &opts.objects {
        cmd.arg(obj);
    }
    for obj in &companion_objs {
        cmd.arg(obj);
    }
    // Escape hatch for investigating a runtime-level bug: the runtime is
    // compiled here, so there was otherwise no way to get a sanitizer into a
    // Rask binary. `RASK_EXTRA_CFLAGS="-fsanitize=address -g"` is what #577's
    // heap corruption needs, and the same door serves -fsanitize=undefined,
    // coverage flags, or a one-off -D. It is part of the cache key, so the
    // runtime objects are built with it too rather than only the link.
    for flag in extra_cflags() {
        cmd.arg(flag);
    }
    cmd.args(["-o", bin_path]);
    for flag in &config.link_flags {
        cmd.arg(flag);
    }
    for path in &opts.search_paths {
        cmd.arg(format!("-L{}", path));
    }
    for lib in &opts.libs {
        cmd.arg(format!("-l{}", lib));
    }
    // ld64 has no `-s`, and its `-S -x` keeps every global symbol, the
    // runtime's C functions among them; Mach-O is stripped after the link.
    if profile.strip && !config.macho {
        cmd.arg("-s");
    }

    let out = cmd
        .output()
        .map_err(|e| cc_failed(&config.cc, &e))?;

    // A Mach-O link doesn't copy DWARF into the executable the way ELF does.
    // ld64 writes a debug map instead — one stab per object file, naming where
    // that object's debug info lives — and lldb goes back to the objects at
    // debug time. The `.o` is deleted just below, so the map points at
    // nothing: #1184 got the sections named the Mach-O way and the info still
    // wasn't reachable from a debugger. `dsymutil` is the step that copies it
    // out of the objects into a `.dSYM` bundle while they're still there.
    if out.status.success() && config.macho && profile.debug_info && !profile.strip && opts.keeps_binary {
        write_dsym(bin_path);
    }

    // Always clean up the intermediate .o file
    let _ = std::fs::remove_file(obj_path);
    for src in rask_compiler::emit::companion_sources(Path::new(obj_path)) {
        let _ = std::fs::remove_file(src.with_extension("o"));
        let _ = std::fs::remove_file(src);
    }

    // Both streams go back out. Capturing was for the hint below, and dropping
    // either one silently would be the opposite of what it is for: a `cc`
    // front-end run with `-v`, or a wrapper like ccache, writes to stdout, and
    // that used to reach the terminal because this was `.status()`.
    if !out.stdout.is_empty() {
        print!("{}", String::from_utf8_lossy(&out.stdout));
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !stderr.is_empty() {
        eprint!("{}", stderr);
    }

    if !out.status.success() {
        let mut msg = format!("linker exited with status {}", out.status);
        if let Some(hint) = stale_runtime_hint(&stderr) {
            msg.push_str("\n\n");
            msg.push_str(&hint);
        }
        return Err(msg);
    }
    if profile.strip && config.macho {
        strip_macho(bin_path)?;
    }

    Ok(())
}

/// Drop a linked Mach-O executable's symbol table and debug info, keeping
/// only what the dynamic loader needs (`struct.build/PR3`, `strip`).
fn strip_macho(bin_path: &str) -> Result<(), String> {
    let out = process::Command::new("strip")
        .arg(bin_path)
        .output()
        .map_err(|e| format!("the profile strips the binary, and `strip` could not run: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "the profile strips the binary, and `strip {bin_path}` failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(())
}

/// Compile `sources`, C the program calls that no library provides
/// (`rask_compiler::emit::Interp::c_companions`), into a shared library at
/// `lib`, for the interpreter to load beside the program.
pub fn shared_companions(sources: &[String], lib: &Path) -> Result<(), String> {
    let runtime_dir = find_runtime_dir()?;
    let config = TargetConfig::for_target(None, &runtime_dir, false)?;
    let mut srcs = Vec::new();
    for (i, src) in sources.iter().enumerate() {
        let path = lib.with_extension(format!("{i}.c"));
        std::fs::write(&path, src).map_err(|e| format!("writing {}: {}", path.display(), e))?;
        srcs.push(path);
    }
    let out = process::Command::new(&config.cc)
        .args(&config.cc_args)
        .args(profile_cflags(&Profile::debug()))
        .args(["-shared", "-fPIC", "-o"])
        .arg(lib)
        .args(&srcs)
        .output()
        .map_err(|e| cc_failed(&config.cc, &e));
    for src in &srcs {
        let _ = std::fs::remove_file(src);
    }
    let out = out?;
    if !out.status.success() {
        return Err(format!("compiling the C beside the program failed:\n{}", String::from_utf8_lossy(&out.stderr)));
    }
    Ok(())
}

/// Why the C compiler couldn't be started. A missing one is the common case on
/// a fresh machine, so it says what to install and that run and test can skip it.
fn cc_failed(cc: &str, e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        format!(
            "no C compiler: `{}` isn't on PATH. Native builds link with one; install gcc or clang. \
             `rask run` and `rask test` can skip it with --interp.",
            cc
        )
    } else {
        format!("failed to run {}: {}", cc, e)
    }
}

/// Compile the object's C companions (`rask_compiler::emit::companion_sources`)
/// with the runtime's compiler and flags, so they're built for the same target.
fn companions(obj_path: &str, config: &TargetConfig, profile: &Profile) -> Result<Vec<String>, String> {
    let mut objs = Vec::new();
    for src in rask_compiler::emit::companion_sources(Path::new(obj_path)) {
        let obj = src.with_extension("o");
        let out = process::Command::new(&config.cc)
            .args(&config.cc_args)
            .args(profile_cflags(profile))
            .arg("-c")
            .arg(&src)
            .arg("-o")
            .arg(&obj)
            .output()
            .map_err(|e| cc_failed(&config.cc, &e))?;
        if !out.status.success() {
            return Err(format!(
                "compiling the C beside the program ({}) failed:\n{}",
                src.display(),
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        objs.push(obj.display().to_string());
    }
    Ok(objs)
}

/// Collect a Mach-O binary's debug info into `<bin>.dSYM`.
///
/// A warning, not an error. `dsymutil` comes with the LLVM or Xcode tools
/// rather than with Rask, and a binary that runs but can't be stepped through
/// is worth keeping — failing the link over it would turn a missing debugger
/// feature into a build that produces nothing at all.
fn write_dsym(bin_path: &str) {
    let note = "the program links and runs, but a debugger will show no source lines";
    match process::Command::new("dsymutil").arg(bin_path).output() {
        Ok(out) if out.status.success() => {}
        Ok(out) => eprintln!(
            "{}: dsymutil failed: {}\n       {}",
            output::warning_label(),
            String::from_utf8_lossy(&out.stderr).trim(),
            note,
        ),
        Err(e) => eprintln!(
            "{}: could not run dsymutil ({})\n       {}\n       It comes with the LLVM or Xcode command-line tools.",
            output::warning_label(),
            e,
            note,
        ),
    }
}

/// Explain an undefined `rask_*` symbol, which almost always means the binary
/// and the runtime tree disagree.
///
/// Raw `ld` output for this reads as a bug in the program being compiled: it
/// names `string.c` line numbers and Unicode internals for a program that never
/// touched a string, and says nothing about the compiler (#1041). The source
/// list is read from the runtime directory now, so the original cause is gone,
/// but a runtime whose sources and headers are out of step still lands here.
fn stale_runtime_hint(stderr: &str) -> Option<String> {
    // The symbol's own name, not the line: GNU ld puts `rask_module:` in front
    // of every undefined reference from a Rask object, so matching the line
    // blamed the runtime for a missing C library too.
    let undefined_rask_symbol = stderr.lines().filter_map(undefined_symbol).any(|name| {
        name.starts_with("rask_") || name.starts_with("_rask_")
    });
    if !undefined_rask_symbol {
        return None;
    }
    Some(
        "note: those are runtime symbols, so this is the compiler and the runtime \
         tree disagreeing — not a problem with the program being compiled.\n\
         \x20     Rebuild both:\n\
         \x20       cd compiler/runtime && make\n\
         \x20       cargo build --release -p rask-cli"
            .to_string(),
    )
}

/// The name in a linker's "undefined reference to `name'" (GNU ld) or
/// "undefined symbol: name" (lld, ld64).
fn undefined_symbol(line: &str) -> Option<&str> {
    if let Some((_, rest)) = line.split_once("undefined reference to `") {
        return rest.split('\'').next();
    }
    let (_, rest) = line.split_once("undefined symbol: ")?;
    rest.split_whitespace().next()
}

#[cfg(test)]
mod stale_runtime_hint_tests {
    use super::stale_runtime_hint;

    #[test]
    fn a_missing_runtime_symbol_gets_the_note() {
        let ld = "/usr/bin/ld: string.c:(.text+0x10): undefined reference to `rask_canonical_decompose'";
        assert!(stale_runtime_hint(ld).is_some());
    }

    #[test]
    fn a_missing_c_library_symbol_does_not() {
        // From a package whose build.rk compiled nothing: the reference sits
        // in `rask_module`, but the symbol is the package's own C.
        let ld = "/usr/bin/ld: rask_module:(.text+0x1224f): undefined reference to `ting_quic_new'";
        assert!(stale_runtime_hint(ld).is_none());
    }
}

/// Locate the runtime directory containing runtime.c and args.c.
/// Searches:
/// 1. RASK_RUNTIME_DIR environment variable
/// 2. Relative to the rask binary (walking up to find compiler/runtime/)
/// 3. The copy baked into this binary, unpacked to the cache
///
/// A checkout on disk wins over the baked-in copy on purpose: editing
/// `runtime/*.c` has to take effect on the next compile, which is what makes
/// runtime work possible without rebuilding the compiler.
pub fn find_runtime_dir() -> Result<std::path::PathBuf, String> {
    if let Ok(dir) = std::env::var("RASK_RUNTIME_DIR") {
        let p = Path::new(&dir);
        if p.join("runtime.c").exists() {
            return Ok(p.to_path_buf());
        }
    }

    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(exe_dir) = exe_path.parent() {
            let mut dir = exe_dir.to_path_buf();
            for _ in 0..5 {
                let candidate = dir.join("compiler").join("runtime");
                if candidate.join("runtime.c").exists() {
                    return Ok(candidate);
                }
                let candidate = dir.join("runtime");
                if candidate.join("runtime.c").exists() {
                    return Ok(candidate);
                }
                if !dir.pop() {
                    break;
                }
            }
        }
    }

    unpack_embedded_runtime()
}

/// The runtime sources baked in by `build.rs`, keyed by file name.
mod embedded {
    include!(concat!(env!("OUT_DIR"), "/embedded_runtime.rs"));
}

/// Write the baked-in runtime to the cache and return that directory.
///
/// Written once and then left alone. `runtime_cache_key` identifies sources by
/// size and mtime, so rewriting these on every run would change the mtimes,
/// miss the object cache every time, and recompile 29 C files per build. The
/// directory is named after the contents, so a different compiler build gets a
/// different directory rather than overwriting one in use.
fn unpack_embedded_runtime() -> Result<PathBuf, String> {
    let mut hasher = DefaultHasher::new();
    for (name, contents) in embedded::EMBEDDED_RUNTIME {
        name.hash(&mut hasher);
        contents.hash(&mut hasher);
    }
    let dir = runtime_cache_root()
        .join("src")
        .join(format!("{:016x}", hasher.finish()));

    if dir.join("runtime.c").exists() {
        return Ok(dir);
    }

    // Build under a private name and rename in, so a half-written directory is
    // never visible to a concurrent `rask run`.
    let staging = dir.with_extension(format!("tmp.{}", process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)
        .map_err(|e| format!("cannot create {}: {}", staging.display(), e))?;
    for (name, contents) in embedded::EMBEDDED_RUNTIME {
        let path = staging.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {}", parent.display(), e))?;
        }
        std::fs::write(&path, contents)
            .map_err(|e| format!("cannot write {}: {}", name, e))?;
    }

    match std::fs::rename(&staging, &dir) {
        Ok(()) => Ok(dir),
        // Another process got there first; its copy is the same bytes.
        Err(_) if dir.join("runtime.c").exists() => {
            let _ = std::fs::remove_dir_all(&staging);
            Ok(dir)
        }
        Err(e) => Err(format!(
            "cannot place the runtime at {}: {}\n\
             note: set RASK_RUNTIME_CACHE to a writable directory, or \
             RASK_RUNTIME_DIR to a runtime checkout",
            dir.display(),
            e
        )),
    }
}
