// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Compiles the whole C runtime into a static library and writes the table
//! of its functions' addresses (`symbols.rs`).
//!
//! The source selection and flags follow what `rask-cli`'s link step uses for
//! a native program (`commands/link.rs`), so a program run in-process calls
//! the same code with the same float semantics (`-ffp-contract=off`,
//! `determinism/D12`).
//!
//! Two renames make the runtime fit inside the compiler binary:
//! - its `main` becomes `rask_runtime_main`, which the interpreter calls
//!   with the program's arguments;
//! - `rask_origin_files`, an array a compiled program defines, is read
//!   through a pointer the interpreter sets (`rask_origin_files_ptr`), since
//!   an array's size has to be known where it's defined.
//!
//! wasm64 (the playground) builds the same runtime against `runtime/wasm/`,
//! a small libc and cooperative threads of its own (`runtime/wasm/README.md`).
//! It needs clang 19 or newer, named by `RASK_WASM_CC`, and an archiver that
//! indexes wasm objects (`RASK_WASM_AR`, `llvm-ar` by default).

#[path = "../rask-stdlib/src/runtime_header.rs"]
#[allow(dead_code)]
mod runtime_header;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Sources that need pthreads; same list as `rask-cli`'s link step.
const PTHREAD_SOURCES: &[&str] = &["thread.c", "threadpool.c", "channel.c", "sync.c"];
/// Linux only: the green scheduler, whose poller is epoll.
const LINUX_SOURCES: &[&str] = &["green.c"];
/// Not on wasm: the native fiber switch, which `wasm/fiber.c` replaces.
const NOT_WASM_SOURCES: &[&str] = &["fiber.c"];

fn main() {
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let runtime = manifest.join("../../runtime");
    if arch == "wasm64" {
        build_wasm(&runtime, &manifest, &out);
        return;
    }
    println!("cargo:rerun-if-env-changed=RASK_NO_GREEN");
    let no_green = std::env::var("RASK_NO_GREEN").map(|v| v != "0").unwrap_or(false);

    let mut files = Vec::new();
    collect(&runtime, &mut files);
    files.sort();
    files.retain(|f| !f.starts_with(runtime.join("wasm")));
    files.retain(|f| {
        let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let top = f.parent() == Some(runtime.as_path());
        if top && PTHREAD_SOURCES.contains(&name) {
            return os == "linux" || os == "macos";
        }
        if top && LINUX_SOURCES.contains(&name) {
            return os == "linux" && !no_green;
        }
        true
    });

    println!("cargo:rerun-if-changed=c/glue.c");
    files.push(manifest.join("c/glue.c"));

    let mut build = cc::Build::new();
    build
        .files(&files)
        .include(&runtime)
        .flag("-ffp-contract=off")
        .flag_if_supported("-std=gnu11")
        .flag_if_supported("-ffunction-sections")
        .flag_if_supported("-fdata-sections")
        .define("_GNU_SOURCE", None)
        .define("_DARWIN_C_SOURCE", None)
        .define("main", Some("rask_runtime_main"))
        .define("rask_origin_files", Some("(*rask_origin_files_ptr)"))
        .opt_level(2)
        .warnings(false);
    if no_green {
        build.define("RASK_NO_GREEN", None);
    }
    build.compile("rask_runtime");
    match os.as_str() {
        "linux" => {
            for lib in ["pthread", "m", "rt", "dl"] {
                println!("cargo:rustc-link-lib={lib}");
            }
        }
        "macos" => println!("cargo:rustc-link-lib=m"),
        _ => {}
    }

    write_symbols(&out.join("symbols.rs"));
}

/// The runtime for the playground: wasm64, no OS. Every thread is a fiber
/// on the one the browser gives (`wasm/fiber.c`), and `setjmp` is wasm's
/// exception handling.
fn build_wasm(runtime: &Path, manifest: &Path, out: &Path) {
    println!("cargo:rerun-if-env-changed=RASK_WASM_CC");
    println!("cargo:rerun-if-env-changed=RASK_WASM_AR");
    let cc = std::env::var("RASK_WASM_CC").unwrap_or_else(|_| "clang".to_string());
    let ar = std::env::var("RASK_WASM_AR").unwrap_or_else(|_| "llvm-ar".to_string());
    let mut files = Vec::new();
    collect(runtime, &mut files);
    files.sort();
    files.retain(|f| {
        let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let top = f.parent() == Some(runtime);
        !(top && (LINUX_SOURCES.contains(&name) || NOT_WASM_SOURCES.contains(&name)))
    });
    println!("cargo:rerun-if-changed=c/glue.c");
    files.push(manifest.join("c/glue.c"));

    let mut build = cc::Build::new();
    build
        .compiler(&cc)
        .archiver(&ar)
        .no_default_flags(true)
        .files(&files)
        .include(runtime.join("wasm/include"))
        .include(runtime)
        .flag("--target=wasm64-unknown-unknown")
        .flag("-O2")
        .flag("-ffp-contract=off")
        .flag("-std=gnu11")
        .flag("-ffunction-sections")
        .flag("-fdata-sections")
        // `setjmp`/`longjmp` (panics, `rask_panic_catch`) as wasm exceptions.
        .flag("-mexception-handling")
        .flag("-mllvm")
        .flag("-wasm-enable-sjlj")
        .define("_GNU_SOURCE", None)
        .define("RASK_NO_SIGNALS", None)
        .define("main", Some("rask_runtime_main"))
        .define("rask_origin_files", Some("(*rask_origin_files_ptr)"))
        .warnings(false);
    if let Err(e) = build.try_compile("rask_runtime") {
        panic!(
            "building the C runtime for wasm64 with `{cc}` failed: {e}\n\
             It needs clang 19 or newer (older ones emit 32-bit table indices \
             wasm64 rejects); name one with RASK_WASM_CC."
        );
    }
    write_wasm_symbols(&out.join("symbols.rs"));
}

/// The functions the table lists: every one the header declares that isn't
/// `static inline` there.
fn table_names() -> Vec<&'static str> {
    let mut names: Vec<&str> = runtime_header::symbols()
        .filter(|name| {
            let w = runtime_header::prototype(name).unwrap();
            !w.ret.split_whitespace().any(|t| t == "static" || t == "inline")
        })
        .collect();
    names.sort_unstable();
    names
}

/// The table, with each function declared at its real types. A wasm call
/// through a table checks the callee's type, and the linker stands a trap in
/// for a function declared at a type it isn't. A function the header writes
/// in a way `register` can't say (`...`, a struct by value) is left out.
fn write_wasm_symbols(path: &Path) {
    use runtime_header::Register;
    let rust = |r: Register| match r {
        Register::I8 => "i8",
        Register::I16 => "i16",
        Register::I32 => "i32",
        Register::I64 => "i64",
        Register::I128 => "i128",
        Register::F32 => "f32",
        Register::F64 => "f64",
    };
    let typed: Vec<(&str, runtime_header::Registers)> = table_names()
        .into_iter()
        .filter_map(|n| runtime_header::prototype(n).unwrap().registers().map(|r| (n, r)))
        .collect();
    let mut src = String::from("#[allow(dead_code, clashing_extern_declarations, improper_ctypes)]\nextern \"C\" {\n");
    for (n, r) in &typed {
        let params: Vec<String> = r.params.iter().enumerate().map(|(i, p)| format!("a{i}: {}", rust(*p))).collect();
        let ret = r.ret.map(|t| format!(" -> {}", rust(t))).unwrap_or_default();
        writeln!(src, "    fn {n}({}){ret};", params.join(", ")).unwrap();
    }
    src.push_str("}\n\npub static FUNCTIONS: &[(&str, unsafe extern \"C\" fn())] = &[\n");
    for (n, r) in &typed {
        let params: Vec<&str> = r.params.iter().map(|p| rust(*p)).collect();
        let ret = r.ret.map(|t| format!(" -> {}", rust(t))).unwrap_or_default();
        writeln!(
            src,
            "    (\"{n}\", unsafe {{ std::mem::transmute::<unsafe extern \"C\" fn({}){ret}, unsafe extern \"C\" fn()>({n}) }}),",
            params.join(", ")
        )
        .unwrap();
    }
    src.push_str("];\n");
    std::fs::write(path, src).unwrap();
}

/// `extern "C"` declarations for every function `rask_runtime.h` declares,
/// and the table of their addresses. Taking each address keeps it through
/// the linker's section garbage collection and pulls its object out of the
/// archive.
fn write_symbols(path: &Path) {
    let names = table_names();
    let mut src = String::from("#[allow(dead_code, clashing_extern_declarations)]\nextern \"C\" {\n");
    for n in &names {
        writeln!(src, "    fn {n}();").unwrap();
    }
    src.push_str("}\n\npub static FUNCTIONS: &[(&str, unsafe extern \"C\" fn())] = &[\n");
    for n in &names {
        writeln!(src, "    (\"{n}\", {n}),").unwrap();
    }
    src.push_str("];\n");
    std::fs::write(path, src).unwrap();
}


/// The `.c` files under `dir`; every file and directory is watched.
fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    println!("cargo:rerun-if-changed={}", dir.display());
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()));
    for path in entries.flatten().map(|e| e.path()) {
        if path.is_dir() {
            collect(&path, out);
        } else {
            println!("cargo:rerun-if-changed={}", path.display());
            if path.extension().and_then(|s| s.to_str()) == Some("c") {
                out.push(path);
            }
        }
    }
}
