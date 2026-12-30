// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Which of the stdlib's `std`-layer files a program carries (#2903).
//!
//! The `core` and `alloc` files are the language's own surface and go into
//! every build. The `std` files are libraries: json, http, fs and the rest. A
//! program that never imports `json` shouldn't have json's bodies checked,
//! instantiated and lowered on every `rask check`, and before this they were:
//! about a quarter of checking a one-line program was the stdlib's libraries.
//!
//! Nothing is pre-imported, so a program reaches a `std` file only through an
//! `import` of its module. That file then reaches whatever other `std` files
//! it names: `http` names `net`'s `TcpStream`, so a program importing `http`
//! carries `net` too. The names are read off each file's tokens, so the graph
//! errs towards carrying a file it didn't need (a local variable called `path`
//! pulls in `path.rk`), never towards leaving out one it did.
//!
//! Two kinds of `std` file are carried by every build, imported or not,
//! because the program reaches them without naming their module:
//!
//! - one declaring a lang item (`@lang(task_handle) struct Handle<T>` in
//!   `async.rk`). The compiler takes these by identity: `spawn { … }` hands
//!   back an `async.Handle` whether or not the program imported `async`.
//! - one extending a type no `std` file declares. `Channel` is in scope with
//!   no import, and its methods live in `extend Channel<T>` in `async.rk`.

use std::collections::{BTreeSet, HashMap};
use std::sync::OnceLock;

use rask_ast::token::TokenKind;

use crate::stubs::{layer_of, stub_sources, Layer};

/// The `std`-layer files one build carries. Every other stdlib file, and
/// every file that isn't the stdlib's, is always in.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Reach {
    std_files: BTreeSet<u16>,
}

impl Reach {
    /// Every stdlib file: for a caller with no program to ask (the language
    /// server's stdlib view, coverage, a build script), and for tests.
    pub fn everything() -> Reach {
        Reach { std_files: graph().edges.keys().copied().collect() }
    }

    /// What a program importing `modules` carries: each imported `std`
    /// module's file, the files every build carries, and every `std` file
    /// those name, transitively. A module that isn't a `std` file
    /// (`collections`, a package's own) adds nothing.
    pub fn of_imports<'a>(modules: impl IntoIterator<Item = &'a str>) -> Reach {
        let graph = graph();
        let mut todo: Vec<u16> = modules.into_iter().filter_map(std_file_of_module).collect();
        todo.extend(graph.always.iter().copied());
        let mut std_files = BTreeSet::new();
        while let Some(file) = todo.pop() {
            if std_files.insert(file) {
                todo.extend(graph.edges[&file].iter().copied());
            }
        }
        Reach { std_files }
    }

    /// Whether a declaration from `file_id` is in the build.
    pub fn includes(&self, file_id: u16) -> bool {
        !graph().edges.contains_key(&file_id) || self.std_files.contains(&file_id)
    }

    /// Whether this is every stdlib file, so a filtered list is the whole one.
    pub fn is_everything(&self) -> bool {
        self.std_files.len() == graph().edges.len()
    }

    /// The carried `std` files by name, for a test or a diagnostic.
    pub fn std_file_names(&self) -> Vec<&'static str> {
        let names: HashMap<u16, &'static str> = stub_sources().map(|(n, _, id)| (id, n)).collect();
        self.std_files.iter().map(|id| names[id]).collect()
    }
}

/// The file of a `std` module by the module's name: `json` is `json.rk`.
fn std_file_of_module(module: &str) -> Option<u16> {
    stub_sources()
        .find(|(file, _, _)| file.strip_suffix(".rk") == Some(module))
        .filter(|(file, _, _)| layer_of(file) == Some(Layer::Std))
        .map(|(_, _, id)| id)
}

/// The `std` files and what carries them. Built once per process.
struct Graph {
    /// Each `std` file and the other `std` files it names.
    edges: HashMap<u16, BTreeSet<u16>>,
    /// The `std` files every build carries (see the module doc).
    always: BTreeSet<u16>,
}

fn graph() -> &'static Graph {
    static GRAPH: OnceLock<Graph> = OnceLock::new();
    GRAPH.get_or_init(|| {
        let std_files: Vec<(&'static str, &'static str, u16)> =
            stub_sources().filter(|(file, _, _)| layer_of(file) == Some(Layer::Std)).collect();

        // Who declares what. A module's own name is its file's (`json` in
        // `json.parse(s)`); a type, function or const is the file that
        // declares it. A name two files declare points at both.
        let mut owners: HashMap<String, BTreeSet<u16>> = HashMap::new();
        // `extend File` in fs.rk puts methods on io.rk's type, so a program
        // that reaches io needs fs for them: an edge from io to fs. Every
        // type the block's header names counts: `i64 implements Mul<Duration>`
        // in time.rk is reached through `Duration`, not through `i64`.
        let mut extended_in: Vec<(Vec<String>, u16)> = Vec::new();
        let mut always = BTreeSet::new();
        for (file, _, id) in &std_files {
            let stem = file.strip_suffix(".rk").unwrap_or(file);
            owners.entry(stem.to_string()).or_default().insert(*id);
            for decl in crate::stubs::parsed_file(file).unwrap_or(&[]) {
                if let rask_ast::decl::DeclKind::Impl(i) = &decl.kind {
                    let mut header = Vec::new();
                    for ty in std::iter::once(&i.target_ty).chain(&i.interface) {
                        ty.walk_paths(&mut |path| header.extend(path.last().cloned()));
                    }
                    extended_in.push((header, *id));
                    continue;
                }
                if declares_lang_item(decl) {
                    always.insert(*id);
                }
                if let Some(name) = decl.name() {
                    // A private helper is qualified with its module (#1351);
                    // the module's name already points here.
                    let name = name.rsplit('.').next().unwrap_or(name);
                    owners.entry(name.to_string()).or_default().insert(*id);
                }
            }
        }

        let mut graph: HashMap<u16, BTreeSet<u16>> = HashMap::new();
        let written = crate::stubs::std_names_written();
        for (_, _, id) in &std_files {
            let named = graph.entry(*id).or_default();
            for word in written.get(id).into_iter().flatten() {
                if let Some(files) = owners.get(word) {
                    named.extend(files.iter().copied().filter(|f| f != id));
                }
            }
        }
        for (header, extender) in extended_in {
            let owning: BTreeSet<u16> =
                header.iter().filter_map(|name| owners.get(name)).flatten().copied().collect();
            if owning.is_empty() {
                // Only builtin or `core`/`alloc` types: the program has them
                // without an import, so these methods must be there too.
                always.insert(extender);
            }
            for owner in owning {
                if owner != extender {
                    graph.entry(owner).or_default().insert(extender);
                }
            }
        }
        Graph { edges: graph, always }
    })
}

/// Whether `decl` is marked `@lang(…)`, a declaration the compiler takes by
/// identity rather than through the program's imports.
fn declares_lang_item(decl: &rask_ast::decl::Decl) -> bool {
    let attrs = match &decl.kind {
        rask_ast::decl::DeclKind::Struct(s) => &s.attrs,
        rask_ast::decl::DeclKind::Enum(e) => &e.attrs,
        _ => return false,
    };
    attrs.iter().any(|a| a.is("lang"))
}

/// Every name a file's tokens write: each identifier not after a dot, and
/// each word inside a string literal, which is where an interpolation's
/// expressions are.
pub(crate) fn names_written(tokens: &[rask_ast::token::Token]) -> Vec<String> {
    let mut words = Vec::new();
    let mut after_dot = false;
    for token in tokens {
        let member = std::mem::replace(&mut after_dot, matches!(token.kind, TokenKind::Dot));
        match &token.kind {
            // `p.path` and `b.build()` are members, not the modules. A
            // qualified name's module comes before the dot and is read there.
            TokenKind::Ident(_) if member => {}
            TokenKind::Ident(name) => words.push(name.clone()),
            TokenKind::String(text, _) => {
                words.extend(
                    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
                        .filter(|w| !w.is_empty())
                        .map(str::to_string),
                );
            }
            _ => {}
        }
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(reach: &Reach) -> Vec<&'static str> {
        reach.std_file_names()
    }

    #[test]
    fn importing_nothing_carries_only_what_the_language_reaches() {
        // async: `spawn`'s handle and `Channel`'s methods. json and claims:
        // lang items. path: named by json.
        let carried = names(&Reach::of_imports([]));
        assert!(carried.contains(&"async.rk"), "{carried:?}");
        for library in ["http.rk", "net.rk", "csv.rk", "fs.rk", "io.rk", "time.rk"] {
            assert!(!carried.contains(&library), "{library}: {carried:?}");
        }
    }

    #[test]
    fn a_module_outside_std_adds_nothing() {
        assert_eq!(
            names(&Reach::of_imports(["collections", "fmt", "nosuch"])),
            names(&Reach::of_imports([]))
        );
    }

    #[test]
    fn an_import_carries_its_file_and_what_that_names() {
        let reach = Reach::of_imports(["http"]);
        let carried = names(&reach);
        assert!(carried.contains(&"http.rk"), "{carried:?}");
        assert!(carried.contains(&"net.rk"), "http names net's TcpStream: {carried:?}");
        assert!(!carried.contains(&"csv.rk"), "{carried:?}");
    }

    #[test]
    fn core_and_alloc_are_always_in() {
        let reach = Reach::of_imports([]);
        for (file, _, id) in stub_sources() {
            if layer_of(file) != Some(Layer::Std) {
                assert!(reach.includes(id), "{file}");
            }
        }
        assert!(reach.includes(0), "a program's own file");
    }

    #[test]
    fn everything_is_every_std_file() {
        let all = Reach::everything();
        assert!(all.is_everything());
        let std_count = stub_sources().filter(|(f, _, _)| layer_of(f) == Some(Layer::Std)).count();
        assert_eq!(all.std_file_names().len(), std_count);
    }
}
