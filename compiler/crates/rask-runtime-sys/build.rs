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
//! wasm32 (the playground) has no C toolchain in the build: nothing is
//! compiled and the table is empty.

#[path = "../rask-stdlib/src/runtime_header.rs"]
#[allow(dead_code)]
mod runtime_header;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Sources that need pthreads; same list as `rask-cli`'s link step.
const PTHREAD_SOURCES: &[&str] = &["thread.c", "threadpool.c", "channel.c", "sync.c"];
/// Linux only: the green scheduler, whose poller is epoll.
const LINUX_SOURCES: &[&str] = &["green.c"];

fn main() {
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if arch == "wasm32" {
        std::fs::write(out.join("symbols.rs"), "pub static FUNCTIONS: &[(&str, unsafe extern \"C\" fn())] = &[];\n").unwrap();
        return;
    }

    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let runtime = manifest.join("../../runtime");
    println!("cargo:rerun-if-env-changed=RASK_NO_GREEN");
    let no_green = std::env::var("RASK_NO_GREEN").map(|v| v != "0").unwrap_or(false);

    let mut files = Vec::new();
    collect(&runtime, &mut files);
    files.sort();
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

/// `extern "C"` declarations for every function `rask_runtime.h` declares,
/// and the table of their addresses. Taking each address keeps it through
/// the linker's section garbage collection and pulls its object out of the
/// archive.
fn write_symbols(path: &Path) {
    let mut names: Vec<&str> = runtime_header::symbols()
        .filter(|name| {
            let w = runtime_header::prototype(name).unwrap();
            !w.ret.split_whitespace().any(|t| t == "static" || t == "inline")
        })
        .collect();
    names.sort_unstable();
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
