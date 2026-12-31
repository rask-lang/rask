// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Stub loader — parses .rk stub files to extract type/method metadata.
//!
//! Stub files in stdlib/ (net.rk, http.rk, etc.) are the single source of truth for builtin type APIs.
//! (force rebuild 2)

use rask_ast::decl::{Decl, DeclKind, FnDecl};
use rask_ast::Span;
use rask_ast::ty::TypeExpr;
use std::collections::HashMap;
use std::sync::OnceLock;

pub use crate::reach::Reach;

/// How many sources the stdlib contributes to the `file_id` space.
///
/// Which layer a stdlib module belongs to (rask-lang/rask#1648).
///
/// Two things decide it. What the module needs from the machine: `Core`
/// needs nothing and runs anywhere, an interrupt handler included; `Alloc`
/// needs a heap; `Std` needs an operating system. And what a small build
/// should carry: `Core` and `Alloc` together are what a chip ships, and
/// they are the language's own surface rather than libraries: its types,
/// the ambient functions, the collections, Encode/Decode and reflection, and
/// the few essentials a chip reaches for (hex and base64). `Std` is the
/// libraries. A CSV parser needs only a heap, and it still isn't `Alloc`,
/// because a program that never parses CSV shouldn't pay for one; the
/// formats are `Std` for that reason, not because they need an OS. A module may only name things from its own layer and below, and
/// `stdlib_layers` in rask-cli's tests holds that line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Layer {
    Core,
    Alloc,
    Std,
}

impl Layer {
    pub fn name(self) -> &'static str {
        match self {
            Layer::Core => "core",
            Layer::Alloc => "alloc",
            Layer::Std => "std",
        }
    }
}

/// The layer of each stdlib file. Every entry of `STUB_SOURCES` has one; a
/// test checks.
const LAYERS: &[(&str, Layer)] = &[
    ("ops.rk", Layer::Core),
    ("cmp.rk", Layer::Core),
    ("option.rk", Layer::Core),
    ("result.rk", Layer::Core),
    ("int.rk", Layer::Core),
    ("num.rk", Layer::Core),
    ("float.rk", Layer::Core),
    ("math.rk", Layer::Core),
    ("char.rk", Layer::Core),
    ("range.rk", Layer::Core),
    ("sync.rk", Layer::Core),
    ("string.rk", Layer::Alloc),
    ("bytes.rk", Layer::Alloc),
    ("collections.rk", Layer::Alloc),
    (FORWARDERS_FILE, Layer::Alloc),
    ("memory.rk", Layer::Alloc),
    ("builtins.rk", Layer::Alloc),
    ("bits.rk", Layer::Alloc),
    ("fmt.rk", Layer::Alloc),
    ("sequence.rk", Layer::Alloc),
    ("random.rk", Layer::Alloc),
    ("hex.rk", Layer::Alloc),
    ("base64.rk", Layer::Alloc),
    // Encode/Decode and field reflection are language features the compiler
    // does most of; the files are their surface. Alloc because what they
    // hand back (field names, a Vec of them) lives on the heap.
    ("encoding.rk", Layer::Alloc),
    ("reflect.rk", Layer::Alloc),
    // Useful, not essential: a build that never names them shouldn't carry
    // them, so they sit above the chip's layers whatever they need.
    ("digest.rk", Layer::Std),
    ("json.rk", Layer::Std),
    ("url.rk", Layer::Std),
    ("path.rk", Layer::Std),
    ("csv.rk", Layer::Std),
    ("fs.rk", Layer::Std),
    ("net.rk", Layer::Std),
    ("http.rk", Layer::Std),
    ("io.rk", Layer::Std),
    ("os.rk", Layer::Std),
    ("cli.rk", Layer::Std),
    ("terminal.rk", Layer::Std),
    ("time.rk", Layer::Std),
    ("thread.rk", Layer::Std),
    ("async.rk", Layer::Std),
    ("sim.rk", Layer::Std),
    ("claims.rk", Layer::Std),
    // A build script's API: only the interpreter runs build scripts.
    ("build.rk", Layer::Std),
    ("std.rk", Layer::Std),
];

/// The layer of a stdlib file, by the name `stub_sources` gives it.
pub fn layer_of(file: &str) -> Option<Layer> {
    LAYERS.iter().find(|(f, _)| *f == file).map(|(_, l)| *l)
}

/// One past `STUB_SOURCES` for the generated forwarders, which have no file of
/// their own but still need spans that resolve somewhere.
pub const STDLIB_FILE_COUNT: u16 = STUB_SOURCES.len() as u16 + 1;

/// First `file_id` the stdlib's own sources use.
///
/// Stubs are parsed separately from the user's package, so their ids can't come
/// from the same running counter — they'd collide, and a diagnostic raised
/// inside a stdlib body would resolve against the user's file.
///
/// The two spaces are disjoint by construction: the package counts up from 0,
/// the stdlib occupies the top of the range. Derived from the actual stub count
/// rather than picked, so the only ceiling is `file_id`'s own width — a package
/// would need ~65,500 files to reach it, and `parse_rk_files` reports that as an
/// error rather than letting the two spaces overlap.
pub const STDLIB_FILE_ID_BASE: u16 = u16::MAX - STDLIB_FILE_COUNT + 1;

/// Was this declaration parsed out of a stdlib stub?
///
/// The stdlib's sources occupy the top of the `file_id` range by construction,
/// so the span answers it: no flag has to be threaded down from whoever
/// collected the declarations.
pub fn is_stdlib_span(span: rask_ast::Span) -> bool {
    span.file_id >= STDLIB_FILE_ID_BASE
}

/// The stdlib file a span is in, without `.rk`: `http` for `stdlib/http.rk`.
pub fn stdlib_file_stem(span: rask_ast::Span) -> Option<&'static str> {
    let index = span.file_id.checked_sub(STDLIB_FILE_ID_BASE)? as usize;
    let (name, _) = all_sources().get(index)?;
    Some(name.strip_suffix(".rk").unwrap_or(name))
}

/// `(name, source, file_id)` for every stub, so a caller can register them with
/// a `SourceMap` and have stdlib spans resolve against stdlib text.
pub fn stub_sources() -> impl Iterator<Item = (&'static str, &'static str, u16)> {
    all_sources()
        .iter()
        .enumerate()
        .map(|(i, (name, src))| (*name, *src, stub_file_id(i)))
}

/// The file name the generated sequence forwarders are parsed under.
pub const FORWARDERS_FILE: &str = "sequence_forwarders.rk";

/// Every stub source, with the generated forwarders spliced in behind
/// `collections.rk`.
///
/// They sit there rather than at the end for the same reason `collections.rk`
/// is first: a method and a free function share one name table, and these carry
/// names like `count` and `find` that builtins also spells.
fn all_sources() -> &'static [(&'static str, &'static str)] {
    static ALL: OnceLock<Vec<(&'static str, &'static str)>> = OnceLock::new();
    ALL.get_or_init(|| {
        let src_of = |name: &str| {
            STUB_SOURCES
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, s)| *s)
                .unwrap_or("")
        };
        let generated: &'static str = Box::leak(
            crate::forwarders::generated_source(
                src_of("sequence.rk"),
                &[src_of("collections.rk")],
            )
            .into_boxed_str(),
        );
        let mut all: Vec<(&'static str, &'static str)> = Vec::with_capacity(STUB_SOURCES.len() + 1);
        for entry in STUB_SOURCES {
            all.push(*entry);
            if entry.0 == "collections.rk" {
                all.push((FORWARDERS_FILE, generated));
            }
        }
        all
    })
}

/// The `file_id` for the nth stub source.
fn stub_file_id(index: usize) -> u16 {
    debug_assert!(index < STDLIB_FILE_COUNT as usize, "stub index out of range");
    STDLIB_FILE_ID_BASE + index as u16
}

/// Every stdlib file, parsed once. Each accessor below is a view of this, so a
/// declaration has one `NodeId` whichever list it reached a pass through — the
/// resolver's symbol for `cancelled` and the checker's declaration of it agree on
/// which node they mean. They used to be six separate parses, each numbering
/// from its own base.
fn parsed_stdlib() -> &'static [Option<Vec<Decl>>] {
    &parsed().0
}

/// Every name each `std`-layer file writes, by file id, read off the tokens
/// the parse lexed (`crate::reach::names_written`).
pub(crate) fn std_names_written() -> &'static HashMap<u16, Vec<String>> {
    &parsed().1
}

fn parsed() -> &'static (Vec<Option<Vec<Decl>>>, HashMap<u16, Vec<String>>) {
    static PARSED: OnceLock<(Vec<Option<Vec<Decl>>>, HashMap<u16, Vec<String>>)> = OnceLock::new();
    PARSED.get_or_init(|| {
        let mut next_id: u32 = 1_000_000;
        let mut names = HashMap::new();
        let decls = (0..all_sources().len()).map(|i| parse_stub(i, &mut next_id, &mut names)).collect();
        (decls, names)
    })
}

/// Every stub file's parsed declarations, in file order.
pub(crate) fn parsed_decls() -> impl Iterator<Item = &'static Decl> {
    parsed_stdlib().iter().flatten().flatten()
}

/// One stub file's parsed declarations by its name (`"ops.rk"`), or `None` if
/// there is no such file or it doesn't lex.
pub(crate) fn parsed_file(name: &str) -> Option<&'static [Decl]> {
    let index = all_sources().iter().position(|(file, _)| *file == name)?;
    parsed_stdlib()[index].as_deref()
}

/// One stub file's declarations, parsed with ids from `next_id` (which comes
/// back advanced past them), or `None` if it doesn't lex.
///
/// Every reader of the stubs goes through here, so they all see the same
/// names: a module's private helpers are qualified with the module, and a
/// program's own function of the same name can't replace one (#1351).
///
/// A `std`-layer file also leaves the names it writes in `names`, for the
/// reach graph.
fn parse_stub(stub_index: usize, next_id: &mut u32, names: &mut HashMap<u16, Vec<String>>) -> Option<Vec<Decl>> {
    let (file, source) = all_sources()[stub_index];
    let file_id = stub_file_id(stub_index);
    let lex_result = rask_lexer::Lexer::new_with_file_id(source, file_id).tokenize();
    if layer_of(file) == Some(Layer::Std) {
        names.insert(file_id, crate::reach::names_written(&lex_result.tokens));
    }
    if !lex_result.is_ok() {
        return None;
    }
    let mut parser = rask_parser::Parser::new_with_file_id(lex_result.tokens, *next_id, file_id)
        .allow_keyword_fn_names();
    let mut decls = parser.parse().decls;
    *next_id = parser.next_node_id();
    // The stdlib declares no `Heap` of its own, so each `Heap(x)` in it is
    // the allocation.
    struct HeapAllocations;
    impl rask_ast::rewrite::Rewrite for HeapAllocations {
        fn expr(&mut self, e: &mut rask_ast::expr::Expr) {
            use rask_ast::expr::ExprKind;
            if matches!(&e.kind, ExprKind::Call { func, .. } if matches!(&func.kind, ExprKind::Ident(n) if n == "Heap")) {
                e.make_heap_allocation();
            }
        }
    }
    rask_ast::rewrite::rewrite_decls(&mut decls, &mut HeapAllocations);
    expand_width_families(&mut decls, next_id);
    Some(decls)
}

/// The primitive types a family block in the stdlib (`extend Integer`,
/// `extend Float`) is written for, each with its size in bytes.
///
/// Every integer width answers `count_ones`, each at its own width, and the
/// same for the float methods. Spelling that out per width is ten copies of one
/// block kept in step by hand; written against the family, it is one. The
/// block is filed under each member with `Self` read as that member and
/// `BYTES` as its size, so every reader of the stdlib — the checker, the
/// registry, both backends — sees `extend i8 { … }` through `extend u128 { … }`
/// and nothing family-shaped. `BYTES` is what lets a family method name an
/// array as wide as the value: `to_be_bytes(self) -> [u8; BYTES]`.
///
/// `isize` and `usize` aren't members: they are `i64` and `u64` under another
/// name, not types with methods of their own.
pub const WIDTH_FAMILIES: &[(&str, &[(&str, u8)])] = &[
    (
        "Integer",
        &[
            ("i8", 1), ("i16", 2), ("i32", 4), ("i64", 8), ("i128", 16),
            ("u8", 1), ("u16", 2), ("u32", 4), ("u64", 8), ("u128", 16),
        ],
    ),
    // The integers that fit a register. The overflow hatches have no 128-bit
    // forms yet, so stdlib/int.rk declares them here.
    (
        "MachineInteger",
        &[("i8", 1), ("i16", 2), ("i32", 4), ("i64", 8), ("u8", 1), ("u16", 2), ("u32", 4), ("u64", 8)],
    ),
    ("Float", &[("f32", 4), ("f64", 8)]),
];

/// Replace each block extending a family in `WIDTH_FAMILIES` with one block per
/// member type.
///
/// A method with a body gets its own copy of it per member, every expression
/// and statement renumbered: each pass keys what it learns about a node by its
/// id, and `self >> 8` is a different instruction in the `u8` copy than in the
/// `i128` one. `Self` and `BYTES` are filled in wherever they appear, in types
/// and as names in a body (`Self.from_le_bytes(b)`, `0..BYTES`).
pub fn expand_width_families(decls: &mut Vec<Decl>, next_id: &mut u32) {
    let mut out = Vec::with_capacity(decls.len());
    for decl in decls.drain(..) {
        let family = match &decl.kind {
            DeclKind::Impl(i) if i.interface.is_none() => i
                .target_ty
                .bare_name()
                .and_then(|n| WIDTH_FAMILIES.iter().find(|(f, _)| *f == n)),
            _ => None,
        };
        let Some((_, members)) = family else {
            out.push(decl);
            continue;
        };
        for (member, bytes) in members.iter() {
            let mut copy = decl.clone();
            copy.id = rask_ast::NodeId(*next_id);
            *next_id += 1;
            rask_ast::rewrite::rewrite_decl(&mut copy, &mut AsMember { member, bytes: *bytes, next_id });
            if let DeclKind::Impl(block) = &mut copy.kind {
                block.target_ty = TypeExpr::named(member.to_string());
            }
            out.push(copy);
        }
    }
    *decls = out;
}

/// One member's copy of a family block: `Self` and `BYTES` filled in, every
/// node given a fresh id.
struct AsMember<'a> {
    member: &'a str,
    bytes: u8,
    next_id: &'a mut u32,
}

impl AsMember<'_> {
    fn fresh(&mut self) -> rask_ast::NodeId {
        let id = rask_ast::NodeId(*self.next_id);
        *self.next_id += 1;
        id
    }
}

impl rask_ast::rewrite::Rewrite for AsMember<'_> {
    fn expr(&mut self, e: &mut rask_ast::expr::Expr) {
        use rask_ast::expr::ExprKind;
        e.id = self.fresh();
        match &e.kind {
            ExprKind::Ident(n) if n == "Self" => e.kind = ExprKind::Ident(self.member.to_string()),
            ExprKind::Ident(n) if n == "BYTES" => e.kind = ExprKind::Int(self.bytes as i128, None),
            _ => {}
        }
    }

    fn body(&mut self, b: &mut Vec<rask_ast::stmt::Stmt>) {
        for stmt in b.iter_mut() {
            stmt.id = self.fresh();
        }
    }

    fn func(&mut self, f: &mut rask_ast::decl::FnDecl) {
        f.id = self.fresh();
    }

    fn ty(&mut self, t: &mut TypeExpr) {
        let (member, bytes) = (self.member, self.bytes);
        *t = t.substitute(&|n| match n {
            "Self" => Some(TypeExpr::named(member.to_string())),
            "BYTES" => Some(TypeExpr::Int(bytes.to_string())),
            _ => None,
        });
    }
}

/// Embedded stub file sources.
const STUB_SOURCES: &[(&str, &str)] = &[
    ("collections.rk", include_str!("../../../../stdlib/collections.rk")),
    ("memory.rk", include_str!("../../../../stdlib/memory.rk")),
    ("string.rk", include_str!("../../../../stdlib/string.rk")),
    ("bytes.rk", include_str!("../../../../stdlib/bytes.rk")),
    ("option.rk", include_str!("../../../../stdlib/option.rk")),
    ("result.rk", include_str!("../../../../stdlib/result.rk")),
    ("io.rk", include_str!("../../../../stdlib/io.rk")),
    ("random.rk", include_str!("../../../../stdlib/random.rk")),
    // Ahead of builtins for the same reason collections.rk is: a method and a
    // free function share one name table, so whichever loads later wins the
    // bare name. With sequence.rk after builtins, giving `Sequence.min` a body
    // made `min(5.0, 3.0)` resolve to it and report "expected 1 argument,
    // found 2". `Vec.min` never had the problem only because collections.rk
    // already loads first (#1046).
    ("sequence.rk", include_str!("../../../../stdlib/sequence.rk")),
    // Same reason, and after sequence.rk because its adapters forward there:
    // `Range.min`/`max` would otherwise take the bare `min`/`max` off builtins.
    ("range.rk", include_str!("../../../../stdlib/range.rk")),
    ("builtins.rk", include_str!("../../../../stdlib/builtins.rk")),
    ("fs.rk", include_str!("../../../../stdlib/fs.rk")),
    ("net.rk", include_str!("../../../../stdlib/net.rk")),
    ("json.rk", include_str!("../../../../stdlib/json.rk")),
    ("hex.rk", include_str!("../../../../stdlib/hex.rk")),
    ("base64.rk", include_str!("../../../../stdlib/base64.rk")),
    ("digest.rk", include_str!("../../../../stdlib/digest.rk")),
    ("terminal.rk", include_str!("../../../../stdlib/terminal.rk")),
    ("url.rk", include_str!("../../../../stdlib/url.rk")),
    ("csv.rk", include_str!("../../../../stdlib/csv.rk")),
    ("cli.rk", include_str!("../../../../stdlib/cli.rk")),
    ("std.rk", include_str!("../../../../stdlib/std.rk")),
    ("http.rk", include_str!("../../../../stdlib/http.rk")),
    ("sim.rk", include_str!("../../../../stdlib/sim.rk")),
    ("claims.rk", include_str!("../../../../stdlib/claims.rk")),
    ("build.rk", include_str!("../../../../stdlib/build.rk")),
    ("async.rk", include_str!("../../../../stdlib/async.rk")),
    ("thread.rk", include_str!("../../../../stdlib/thread.rk")),
    ("sync.rk", include_str!("../../../../stdlib/sync.rk")),
    ("time.rk", include_str!("../../../../stdlib/time.rk")),
    ("os.rk", include_str!("../../../../stdlib/os.rk")),
    ("path.rk", include_str!("../../../../stdlib/path.rk")),
    ("math.rk", include_str!("../../../../stdlib/math.rk")),
    ("char.rk", include_str!("../../../../stdlib/char.rk")),
    ("float.rk", include_str!("../../../../stdlib/float.rk")),
    ("int.rk", include_str!("../../../../stdlib/int.rk")),
    ("bits.rk", include_str!("../../../../stdlib/bits.rk")),
    ("num.rk", include_str!("../../../../stdlib/num.rk")),
    // OR2: the operator interfaces. After num.rk so the numeric roster is in
    // place; nothing here has a body, so load order is otherwise free.
    ("ops.rk", include_str!("../../../../stdlib/ops.rk")),
    ("cmp.rk", include_str!("../../../../stdlib/cmp.rk")),
    ("reflect.rk", include_str!("../../../../stdlib/reflect.rk")),
    ("fmt.rk", include_str!("../../../../stdlib/fmt.rk")),
    ("encoding.rk", include_str!("../../../../stdlib/encoding.rk")),
];

/// The stdlib's compilable declarations, with what desugaring recorded.
pub struct CompilableStdlib {
    pub decls: Vec<Decl>,
    /// OR1: the stdlib's own method calls that were operators.
    pub operator_calls: std::collections::HashSet<rask_ast::NodeId>,
}

/// The declarations of `decls` from files `reach` carries.
fn narrow(decls: &[Decl], reach: &Reach) -> Vec<Decl> {
    decls.iter().filter(|d| reach.includes(d.span.file_id)).cloned().collect()
}

/// A stdlib list cut down to one reach, built once per reach and kept for
/// the process. A process sees a handful of reaches (one per program it
/// checks), so what leaks is bounded by those.
struct Narrowed<T: ?Sized + 'static> {
    by_reach: std::sync::Mutex<Option<HashMap<Reach, &'static T>>>,
}

impl<T: ?Sized + 'static> Narrowed<T> {
    const fn new() -> Self {
        Narrowed { by_reach: std::sync::Mutex::new(None) }
    }

    /// The whole list when `reach` is everything; otherwise its cut,
    /// building it with `cut` the first time.
    fn get(&self, reach: &Reach, all: &'static T, cut: impl FnOnce(&'static T) -> &'static T) -> &'static T {
        if reach.is_everything() {
            return all;
        }
        let mut by_reach = self.by_reach.lock().unwrap_or_else(|e| e.into_inner());
        let by_reach = by_reach.get_or_insert_with(HashMap::new);
        if let Some(cut) = by_reach.get(reach) {
            return cut;
        }
        let built = cut(all);
        by_reach.insert(reach.clone(), built);
        built
    }
}

/// The stdlib desugared once, and which of its declarations get compiled.
struct DesugaredStdlib {
    decls: Vec<Decl>,
    operator_calls: std::collections::HashSet<rask_ast::NodeId>,
    /// What `compilable` keeps. In a file with any body: bodied functions,
    /// `extend` blocks with a bodied method, and every other kind of
    /// declaration. In a file without one: its types and interfaces, which
    /// resolution and conformance checks still need (#320). A declaration
    /// desugaring added is kept too.
    ///
    /// Whether a function or block has a body is read after desugaring: an
    /// empty `TcpConnection implements Connection { }` gets the copies of
    /// `Reader`'s default methods there, and a box's vtable points at them.
    dropped: std::collections::HashSet<rask_ast::NodeId>,
}

fn desugared_stdlib() -> &'static DesugaredStdlib {
    static CACHE: OnceLock<DesugaredStdlib> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut decls = Vec::new();
        let mut dropped = std::collections::HashSet::new();
        let bodied = |d: &Decl| match &d.kind {
            DeclKind::Fn(f) => !f.body.is_empty(),
            DeclKind::Impl(i) => i.methods.iter().any(|m| !m.body.is_empty()),
            _ => false,
        };
        for parsed in parsed_stdlib().iter().flatten() {
            let file_has_body = parsed.iter().any(bodied);
            for decl in parsed {
                let keep = match &decl.kind {
                    // Decided below, once desugaring has run.
                    DeclKind::Fn(_) | DeclKind::Impl(_) => true,
                    DeclKind::Struct(_) | DeclKind::Enum(_) | DeclKind::Interface(_) => true,
                    DeclKind::Extern(_) | DeclKind::Import(_) | DeclKind::TypeAlias(_)
                    | DeclKind::Const(_) => file_has_body,
                    _ => continue,
                };
                if !keep {
                    dropped.insert(decl.id);
                }
                decls.push(decl.clone());
            }
        }
        let desugared = rask_desugar::desugar(&mut decls, rask_desugar::Desugaring::Stdlib);
        dropped.extend(
            decls
                .iter()
                .filter(|d| matches!(d.kind, DeclKind::Fn(_) | DeclKind::Impl(_)) && !bodied(d))
                .map(|d| d.id),
        );
        decide_header_params(&mut decls);
        DesugaredStdlib { decls, operator_calls: desugared.operator_calls, dropped }
    })
}

/// Which words of each stdlib `extend` header are type parameters, the rule
/// the resolver applies to a program's blocks: a word is a parameter unless it
/// names a type. The stdlib never goes through the resolver, and every type
/// its headers name is a scalar, `string`/`bytes`, or declared in it.
fn decide_header_params(decls: &mut [Decl]) {
    let mut declared: HashMap<String, Vec<String>> = HashMap::new();
    for decl in decls.iter() {
        let (name, params) = match &decl.kind {
            DeclKind::Struct(s) => (s.name.clone(), rask_ast::type_params::struct_type_param_names(s)),
            DeclKind::Enum(e) => (e.name.clone(), rask_ast::type_params::enum_type_param_names(e)),
            DeclKind::Interface(i) => (i.name.clone(), Vec::new()),
            DeclKind::TypeAlias(a) => (a.name.clone(), Vec::new()),
            _ => continue,
        };
        declared.entry(name).or_insert(params);
    }
    let names_type = |word: &str| {
        rask_ast::primitives::is_scalar(word) || rask_ast::primitives::is_string_valued(word) || declared.contains_key(word)
    };
    for decl in decls.iter_mut() {
        let DeclKind::Impl(i) = &mut decl.kind else { continue };
        if i.header_params.is_some() {
            continue;
        }
        let args = i.target_ty.args();
        let mut out: Vec<String> = if args.is_empty() {
            i.target_ty.name().and_then(|n| declared.get(&n).cloned()).unwrap_or_default()
        } else {
            Vec::new()
        };
        for arg in args.iter() {
            arg.walk_paths(&mut |path| {
                if let [word] = path {
                    if !names_type(word) && !out.contains(word) {
                        out.push(word.clone());
                    }
                }
            });
        }
        for tp in &i.where_bounds {
            if !out.contains(&tp.name) {
                out.push(tp.name.clone());
            }
        }
        i.header_params = Some(out);
    }
}

/// A method extracted from a stub file.
#[derive(Debug, Clone)]
pub struct MethodStub {
    pub name: String,
    /// The declaration's id, the same one the compiled stdlib carries.
    pub decl: rask_ast::NodeId,
    /// Visible to a program: declared `public`, or part of a conformance,
    /// whose methods carry the conformance's visibility (TV1). A stdlib module
    /// is its own package, so a member without it is the module's own and a
    /// program can't name it (struct.modules/V1, V2).
    pub is_pub: bool,
    pub takes_self: bool,
    /// True if declared `mutate self` — method mutates the receiver.
    pub mutate_self: bool,
    /// True if declared `take self` — method consumes the receiver.
    pub take_self: bool,
    pub params: Vec<(String, TypeExpr)>, // (name, type)
    /// Each parameter's declared mode, positionally matching `params`.
    ///
    /// `take` on a parameter is the declaration saying the callee keeps what it
    /// is handed. That is the fact MIR needs to decide whether the caller still
    /// owes a release on a string it passed — `v.push(s)` hands the reference
    /// over, `m.get(k)` only reads it — and before this it had to guess from a
    /// list of method names kept by hand in two passes.
    pub param_modes: Vec<StubParamMode>,
    /// Each parameter declared as the receiver's own type, positionally
    /// matching `params`: `other: Vec<T>` in `extend Vec<T> { func eq(self,
    /// other: Vec<T>) }`. A fixed array borrows `Vec`'s methods, and for it
    /// such a parameter is the array's type, not a `Vec` (#1413).
    pub own_type_params: Vec<bool>,
    /// `void` when nothing is declared.
    pub ret_ty: TypeExpr,
    pub doc: Option<String>,
    pub source_file: String,
    /// Byte offset span of the method name within the stub source.
    pub span: Span,
    /// Declared `@unimplemented` — the signature exists so the API can be
    /// designed and referenced, but nothing implements it on either backend.
    ///
    /// An empty body alone doesn't mean this: most stubs have empty bodies and
    /// are implemented natively in the runtime or the interpreter. This marks
    /// the ones that are genuinely holes, so calling one is an error the user
    /// sees at their call site rather than `Function not found: Vec_reserve`
    /// out of codegen.
    pub unimplemented: bool,
    /// Declared `@builtin` — the pair's *types* are written here and the
    /// arithmetic is the compiler's. `instant - instant` is a machine
    /// subtraction on two nanosecond counts; the conformance exists so the
    /// result type is a declaration instead of a `match` in the type checker.
    pub builtin: bool,
    /// Declared `@native` — the body isn't here, it's in the backends.
    ///
    /// This is the boundary of the language's blessed core, written down. An
    /// empty body used to mean four different things with nothing to tell them
    /// apart: implemented in the C runtime via the dispatch table, implemented
    /// as a bare symbol, resolved entirely at compile time, or not implemented
    /// at all. A reader of `stdlib/char.rk` couldn't tell which, and neither
    /// could a test — which is how `f64.floor()` shipped working on the
    /// interpreter and missing from codegen (#687).
    ///
    /// `Some` with a symbol names the C entry point, and native codegen builds
    /// its call from this declaration (`rask_codegen::dispatch`). An empty
    /// symbol means `@native` alone, for the ones lowered by another route.
    pub native: Option<NativeDecl>,
    /// Declared `@runtime_args(…)`: the C call's arguments, when it takes
    /// more than the program wrote (`RuntimeArg`).
    pub runtime_args: Option<Vec<RuntimeArg>>,
    /// The type parameters in scope: the extended type's (`T` of `extend
    /// Vec<T>`) and the method's own, explicit or a single letter (PC1). A
    /// parameter or return of one of these
    /// is a value of a width only the call site knows.
    pub type_params: Vec<String>,
    /// How many of `type_params`, from the front, are the extended type's
    /// rather than the method's own. `Vec.get -> T?` answers with one of the
    /// receiver's elements; `Vec.fold -> U` answers with whatever the callback
    /// built, which points into nothing.
    pub extended_type_params: usize,
    /// The stub has a Rask body — the implementation is right here, and both
    /// backends run it. The registry couldn't answer this before, which meant
    /// nothing could distinguish "written in Rask" from "declared only".
    pub has_body: bool,
    /// Declared `comptime func` — evaluated by the comptime engine, so the
    /// keyword already says where the body lives.
    pub is_comptime: bool,
    /// Declared `unsafe func`: the call has to be written inside `unsafe`.
    pub is_unsafe: bool,
    /// Interface bounds on the method's own type parameters: `decode<T: Decode>`
    /// gives `[("T", "Decode")]`. Carried because nothing else does — the
    /// checker builds module signatures from these stubs, and without the bound
    /// `json.decode<WithPtr>` type-checked clean and failed later, in MIR
    /// lowering on native and as a bogus "missing field" on interp.
    pub type_param_bounds: Vec<(String, TypeExpr)>,
    /// `@grows`, `@shrinks`, `@io`, `@waits`.
    pub effects: rask_ast::decl::DeclaredEffects,
}

/// A type extracted from a stub file.
#[derive(Debug, Clone)]
pub struct TypeStub {
    pub name: String,
    /// Declared without `public`: the module's own, hidden from program code
    /// by the resolver, and not importable. A compiler-provided
    /// type the stdlib only `extend`s has no declaration to say so, and is
    /// public.
    pub is_private: bool,
    pub doc: Option<String>,
    pub methods: Vec<MethodStub>,
    pub source_file: String,
    /// Byte offset span of the type name within the stub source.
    pub span: Span,
}

/// What a `@native(...)` attribute says about the C entry point behind it.
///
/// Native codegen calls the symbol with an argument and return convention it
/// reads off the declaration's types. These are the facts the types can't
/// carry, written as labelled arguments:
///
/// - `panics: true` — the C function can panic, so the call records its site
///   first and the report names the program's line.
/// - `returns: …` — how the C side hands back a result whose type alone
///   doesn't say (see `NativeReturn`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeDecl {
    /// Empty for `@native` with no symbol.
    pub symbol: String,
    pub panics: bool,
    pub returns: Option<NativeReturn>,
}

/// How a C entry point reports what a declaration's return type can't spell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeReturn {
    /// The address of a value the C side keeps holding, not a fresh one:
    /// `Args.program()` answers the string inside the parsed arguments.
    Pointer,
    /// A negative return is the failure: `void or E`'s error, with nothing
    /// to carry.
    Negative,
    /// 0 for success, or a `RASK_CHAN_*` code the error enum has a variant for.
    Status,
    /// The C side can't fail and returns nothing; the `void or E` is always
    /// its success.
    Nothing,
}

impl NativeDecl {
    /// Read `@native`, `@native("sym")` or `@native("sym", label: value, …)`.
    ///
    /// The stdlib is the only writer, so a label or value this doesn't know is
    /// a typo in `stdlib/*.rk` and fails loudly rather than being dropped.
    fn from_attr(a: &rask_ast::attr::Attr, owner: &str) -> NativeDecl {
        let mut out = NativeDecl {
            symbol: a.positional().and_then(|v| v.string()).unwrap_or_default(),
            ..NativeDecl::default()
        };
        for (label, value) in a.labelled() {
            match (label, value.literal(), value.ident()) {
                ("panics", Some(rask_ast::expr::Literal::Bool(b)), _) => out.panics = b,
                ("returns", _, Some("pointer")) => out.returns = Some(NativeReturn::Pointer),
                ("returns", _, Some("negative")) => out.returns = Some(NativeReturn::Negative),
                ("returns", _, Some("status")) => out.returns = Some(NativeReturn::Status),
                ("returns", _, Some("nothing")) => out.returns = Some(NativeReturn::Nothing),
                _ => panic!(
                    "`@{a}` on `{owner}`: `{label}` isn't something `@native` takes. \
                     It takes `panics: true` and `returns: pointer | negative | \
                     status | nothing`"
                ),
            }
        }
        out
    }
}

/// One argument of the C call behind a stdlib declaration, in the order the
/// runtime takes them: `@runtime_args(size(T), n, desc(T))` on
/// `Vec.with_capacity(n: usize)`.
///
/// Most arguments are the ones the program wrote. The others are facts about
/// a type parameter that only the call site knows, and the C side can't ask
/// for: how wide one element is, what it owns. The receiver is not listed; it
/// is always the first argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeArg {
    /// The declared parameter at `index` (receiver not counted). `holds` is
    /// the extended type's parameter it is declared as, when it is a bare one
    /// (`value: T` on `Shared<T>.new`): the value goes in as that type, an
    /// `i64` into a `Shared<i64?>` wrapped.
    Param { index: usize, holds: Option<usize> },
    /// A fact about one of the extended type's parameters, or a pair of them.
    Of(TypeFact, FactOf),
}

/// What a fact is about: the extended type's parameter at this index (`T` of
/// `extend Vec<T>` is 0), or the tuple of two of them, `(K, V)`, which is how
/// a map hands out its entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactOf {
    Param(usize),
    Pair(usize, usize),
}

/// What a call site tells the runtime about one type parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeFact {
    /// `size(T)`: bytes per value.
    Size,
    /// `align(T)`: the value's alignment.
    Align,
    /// `desc(T)`: what one value owns, which codegen expands into the offsets
    /// the runtime frees through.
    Desc,
    /// `atomic_kind(T)`: how an atomic cell does arithmetic on its payload.
    AtomicKind,
    /// `hash_eq(K)`: the addresses of a key's own `hash` and `eq`, or nothing
    /// when the key has none.
    HashEq,
    /// `value_offset((K, V))`: where the second field of the pair starts.
    ValueOffset,
    /// `cut_on_crossing(T)`: 1 when a value may carry a rack anywhere inside
    /// it — it holds one, or holds an `any I` box whose value might — else 0.
    /// A channel of such values cuts each one loose as it goes in
    /// (mem.racks/RK24).
    CutOnCrossing,
}

impl RuntimeArg {
    /// Read `@runtime_args(…)`. Every declared parameter appears once, and
    /// every fact names one of the extended type's parameters; the stdlib is
    /// the only writer, so anything else is a typo in `stdlib/*.rk`.
    fn list_from_attr(
        a: &rask_ast::attr::Attr,
        owner: &str,
        params: &[(String, TypeExpr)],
        type_params: &[String],
        extended: usize,
    ) -> Vec<RuntimeArg> {
        use rask_ast::expr::ExprKind;
        let bad = |what: String| -> ! { panic!("`@{a}` on `{owner}`: {what}") };
        let mut out = Vec::new();
        for arg in a.args.iter().flatten() {
            if arg.label.is_some() {
                bad("takes no labels".into());
            }
            let Some(e) = arg.value.expr() else { bad("takes expressions".into()) };
            match &e.kind {
                ExprKind::Ident(name) => match params.iter().position(|(p, _)| p == name) {
                    Some(index) => {
                        let holds = match &params[index].1 {
                            TypeExpr::Named { path, args, .. } if path.len() == 1 && args.is_empty() => {
                                type_params[..extended].iter().position(|t| *t == path[0])
                            }
                            _ => None,
                        };
                        out.push(RuntimeArg::Param { index, holds });
                    }
                    None => bad(format!("`{name}` is not one of its parameters")),
                },
                ExprKind::Call { func, args } => {
                    let fact = match &func.kind {
                        ExprKind::Ident(f) => match f.as_str() {
                            "size" => TypeFact::Size,
                            "align" => TypeFact::Align,
                            "desc" => TypeFact::Desc,
                            "atomic_kind" => TypeFact::AtomicKind,
                            "hash_eq" => TypeFact::HashEq,
                            "value_offset" => TypeFact::ValueOffset,
                            "cut_on_crossing" => TypeFact::CutOnCrossing,
                            other => bad(format!("`{other}` is not a type fact")),
                        },
                        _ => bad("a fact is `name(T)`".into()),
                    };
                    let param = |e: &rask_ast::expr::Expr| -> usize {
                        let ExprKind::Ident(tp) = &e.kind else {
                            bad("a fact names a type parameter or a pair of them".into())
                        };
                        type_params[..extended].iter().position(|p| p == tp).unwrap_or_else(|| {
                            bad(format!("`{tp}` is not a parameter of the extended type"))
                        })
                    };
                    let of = match args.as_slice() {
                        [one] => match &one.expr.kind {
                            ExprKind::Tuple(pair) if pair.len() == 2 => {
                                FactOf::Pair(param(&pair[0]), param(&pair[1]))
                            }
                            _ => FactOf::Param(param(&one.expr)),
                        },
                        _ => bad("a fact takes one type parameter or one pair".into()),
                    };
                    match (fact, of) {
                        (TypeFact::ValueOffset, FactOf::Param(_)) => {
                            bad("`value_offset` is about a pair, `(K, V)`".into())
                        }
                        (TypeFact::AtomicKind | TypeFact::HashEq | TypeFact::CutOnCrossing, FactOf::Pair(..)) => {
                            bad("this fact is about one type parameter".into())
                        }
                        _ => out.push(RuntimeArg::Of(fact, of)),
                    }
                }
                _ => bad("takes parameter names and `fact(T)`".into()),
            }
        }
        for i in 0..params.len() {
            let n = out.iter().filter(|r| matches!(r, RuntimeArg::Param { index, .. } if *index == i)).count();
            if n != 1 {
                bad(format!("parameter `{}` is listed {n} times, not once", params[i].0));
            }
        }
        out
    }
}

/// A stub parameter's declared mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StubParamMode {
    pub is_take: bool,
    pub is_mutate: bool,
    pub is_deleting: bool,
}

/// Top-level function extracted from stubs (println, print, etc.).
#[derive(Debug, Clone)]
pub struct FunctionStub {
    pub name: String,
    /// The declaration this came from, as every other stdlib accessor numbers it.
    pub decl_id: rask_ast::NodeId,
    /// The function's own id (`FnDecl::id`), the one its body is compiled under.
    pub fn_id: rask_ast::NodeId,
    /// Declared `public`: program code may call it. A private one is a helper
    /// of its own file, and another file may keep one of the same name.
    pub is_pub: bool,
    /// Parameters with no written type are left out of a stub's signature:
    /// every stdlib parameter is annotated.
    pub params: Vec<(String, TypeExpr)>,
    /// Each parameter's declared mode, positionally matching `params`.
    ///
    /// Kept beside the name/type pairs rather than folded into them because the
    /// LSP reads those as a pair to render a signature, and only the resolver
    /// needs the modes — it registers a symbol per parameter, and a mode
    /// defaulted to `false` there would quietly reject a correct `mutate` at a
    /// call site.
    pub param_modes: Vec<StubParamMode>,
    /// `void` when nothing is declared.
    pub ret_ty: TypeExpr,
    pub doc: Option<String>,
    pub source_file: String,
    /// Byte offset span of the function name within the stub source.
    pub span: Span,
    /// `@io`, `@waits` and the rest, as on a method.
    pub effects: rask_ast::decl::DeclaredEffects,
    /// The function's type parameters, explicit or a single letter (PC1).
    pub type_params: Vec<String>,
    /// `@native("sym")`: the C function a call runs, as on a method.
    pub native: Option<NativeDecl>,
}

/// Registry of all stub data, lazily loaded.
pub struct StubRegistry {
    types: HashMap<String, TypeStub>,
    functions: Vec<FunctionStub>,
    sources: HashMap<String, &'static str>,
}

static REGISTRY: OnceLock<StubRegistry> = OnceLock::new();

impl StubRegistry {
    /// Check if a file path points to a stdlib stub file.
    ///
    /// Matches a bare `stdlib/string.rk` as well as an absolute path. The LSP
    /// always has an absolute one; `rask fmt stdlib/` does not, and requiring the
    /// leading slash is what left the formatter parsing the stubs without the
    /// allowances they need.
    pub fn is_stdlib_path(path: &str) -> bool {
        let path = path.replace('\\', "/");
        STUB_SOURCES.iter().any(|(name, _)| {
            let tail = format!("stdlib/{}", name);
            path == tail || path.ends_with(&format!("/{}", tail))
        })
    }

    /// Get the global stub registry (lazily initialized).
    pub fn load() -> &'static StubRegistry {
        REGISTRY.get_or_init(|| {
            let mut registry = StubRegistry {
                types: HashMap::new(),
                functions: Vec::new(),
                sources: HashMap::new(),
            };
            for (stub_index, (filename, source)) in all_sources().iter().enumerate() {
                registry.sources.insert(filename.to_string(), source);
                let Some(decls) = &parsed_stdlib()[stub_index] else { continue };
                for decl in decls {
                    registry.process_decl(decl, filename, source);
                }
            }
            registry.inherit_interface_defaults();

            registry
        })
    }

    /// TD2: a conformance has every default method of its interface it
    /// doesn't write itself — `File.read_text` is `Reader`'s. The compiler
    /// copies the bodies in at desugaring; the registry is read before that,
    /// so it files the same methods here. Across files: `Reader` is in io.rk
    /// and `TcpConnection`'s conformance in net.rk.
    fn inherit_interface_defaults(&mut self) {
        let mut defaults: Vec<(String, FnDecl, &'static str, &'static str, Span)> = Vec::new();
        let mut conformances: Vec<(String, TypeExpr, String)> = Vec::new();
        for (stub_index, (filename, source)) in all_sources().iter().enumerate() {
            let Some(decls) = &parsed_stdlib()[stub_index] else { continue };
            for decl in decls {
                match &decl.kind {
                    DeclKind::Interface(i) => {
                        for m in i.methods.iter().filter(|m| !m.body.is_empty()) {
                            defaults.push((i.name.clone(), m.clone(), filename, source, decl.span));
                        }
                    }
                    DeclKind::Impl(i) => {
                        if let (Some(iface), Some(target)) = (i.interface.as_ref().and_then(|t| t.name()), i.target_ty.name()) {
                            conformances.push((target, i.target_ty.clone(), iface));
                        }
                    }
                    _ => {}
                }
            }
        }
        for (target, target_ty, iface) in conformances {
            let Some(entry) = self.types.get_mut(&target) else { continue };
            for (_, m, filename, source, span) in defaults.iter().filter(|d| d.0 == iface) {
                if entry.methods.iter().any(|have| have.name == m.name) {
                    continue;
                }
                entry.methods.push(fn_to_method_stub(m, filename, source, *span, true, &target_ty));
            }
        }
    }

    /// All stdlib declarations, parsed, with full method signatures
    /// preserved: every method name and its parameter and return types, even
    /// where the body is empty. Built once per process.
    ///
    /// Only the files `reach` carries; the rest belong to libraries the
    /// program never imported.
    pub fn typecheck_decls(reach: &Reach) -> &'static [Decl] {
        static CACHE: OnceLock<Vec<Decl>> = OnceLock::new();
        static NARROWED: Narrowed<[Decl]> = Narrowed::new();
        let all = CACHE.get_or_init(|| {
            parsed_stdlib()
                .iter()
                .flatten()
                .flatten()
                .filter(|decl| matches!(&decl.kind,
                    DeclKind::Fn(_) | DeclKind::Impl(_) | DeclKind::Extern(_)
                    | DeclKind::Struct(_) | DeclKind::Enum(_) | DeclKind::Import(_)
                    | DeclKind::TypeAlias(_) | DeclKind::Interface(_) | DeclKind::Const(_)))
                .cloned()
                .collect()
        });
        NARROWED.get(reach, all, |all| Box::leak(narrow(all, reach).into_boxed_slice()))
    }

    /// Stdlib declarations with empty-body methods stripped.
    /// Used by the monomorphizer, interpreter, and codegen which need
    /// real implementations, not stub signatures. A caller that rewrites
    /// them takes its own copy with `to_vec`.
    pub fn compilable_decls(reach: &Reach) -> &'static [Decl] {
        &Self::compilable(reach).decls
    }

    /// The same, with what desugaring recorded about the stdlib's own bodies.
    ///
    /// The checker checks those bodies along with the program, and the stdlib
    /// writes operators too — so it needs to know which of its calls were
    /// operators for the same reason it needs to know about the program's.
    ///
    /// Built once per process. Building it per call cloned, stripped and
    /// lifted the whole stdlib about six times on every `rask check` (#2903).
    ///
    /// Only the files `reach` carries, built once per reach.
    pub fn compilable(reach: &Reach) -> &'static CompilableStdlib {
        static COMPILABLE: OnceLock<CompilableStdlib> = OnceLock::new();
        static NARROWED: Narrowed<CompilableStdlib> = Narrowed::new();
        let all = COMPILABLE.get_or_init(|| {
            let desugared = desugared_stdlib();
            let mut decls: Vec<Decl> = desugared
                .decls
                .iter()
                .filter(|d| !desugared.dropped.contains(&d.id))
                .cloned()
                .collect();
            for decl in &mut decls {
                // Strip empty-body methods from Impl blocks so they don't reach
                // the monomorphizer as no-op stubs that shadow C runtime
                // implementations.
                if let DeclKind::Impl(ref mut i) = decl.kind {
                    i.methods.retain(|m| !m.body.is_empty());
                }
            }
            lift_inline_methods(&mut decls);
            CompilableStdlib { decls, operator_calls: desugared.operator_calls.clone() }
        });
        NARROWED.get(reach, all, |all| {
            Box::leak(Box::new(CompilableStdlib { decls: narrow(&all.decls, reach), operator_calls: all.operator_calls.clone() }))
        })
    }

    /// Every stdlib declaration, desugared: the type checker's view, with each
    /// type, signature and body exactly once (#1553).
    ///
    /// The same desugaring run as `compilable`'s, so a node desugaring added
    /// has one id whichever set it is read from.
    ///
    /// Only the files `reach` carries.
    pub fn checked_decls(reach: &Reach) -> Vec<Decl> {
        let mut decls = if reach.is_everything() {
            desugared_stdlib().decls.clone()
        } else {
            narrow(&desugared_stdlib().decls, reach)
        };
        lift_inline_methods(&mut decls);
        decls
    }

    /// The stdlib declarations desugaring needs from outside the program:
    /// every struct, enum and interface, and every `extend` block declaring a
    /// `message`.
    ///
    /// Telling `Point(x: 1)` from a call needs to know `Point` is a struct —
    /// the stdlib's `SourceLoc` as much as a program's own — and a struct
    /// literal leaving a field out takes the field's default. An error
    /// variant delegates its message to a payload that has one (ER37).
    /// `rask-desugar` can't read this registry itself — this crate already
    /// depends on it — so the caller hands the list in.
    ///
    /// Parsed, not desugared: a default has to be a literal or an enum path
    /// (`is_valid_default_expr`), and there is nothing in one to rewrite.
    pub fn desugar_declarations() -> &'static [Decl] {
        static CACHE: OnceLock<Vec<Decl>> = OnceLock::new();
        CACHE.get_or_init(|| {
            let mut decls = Vec::new();
            for decl in parsed_stdlib().iter().flatten().flatten() {
                let keep = match &decl.kind {
                    DeclKind::Impl(i) => i.methods.iter().any(|m| m.name == "message"),
                    DeclKind::Enum(_) | DeclKind::Struct(_) => true,
                    // A program type conforming to one inherits its
                    // defaults (type.generics/TD2).
                    DeclKind::Interface(_) => true,
                    _ => false,
                };
                if keep {
                    decls.push(decl.clone());
                }
            }
            decls
        })
    }

    /// Return struct and enum declarations from ALL stdlib files (not just those
    /// with function bodies). Used to register type definitions (fields, variants)
    /// that the type checker needs for field access and pattern matching.
    pub fn all_type_decls() -> impl Iterator<Item = &'static Decl> {
        parsed_stdlib()
            .iter()
            .flatten()
            .flatten()
            .filter(|decl| matches!(&decl.kind, DeclKind::Struct(_) | DeclKind::Enum(_) | DeclKind::Impl(_)))
    }

    /// Every public interface the stub sources declare, with the file it's in.
    pub fn public_interfaces() -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        for (stub_index, (file, _)) in all_sources().iter().enumerate() {
            let Some(parsed) = &parsed_stdlib()[stub_index] else { continue };
            for decl in parsed {
                if let DeclKind::Interface(i) = &decl.kind {
                    if i.is_pub {
                        out.push((*file, i.name.clone()));
                    }
                }
            }
        }
        out
    }

    fn process_decl(&mut self, decl: &rask_ast::decl::Decl, filename: &str, source: &str) {
        let decl_span = decl.span;
        match &decl.kind {
            DeclKind::Struct(s) => {
                let base_name = s.name.clone();
                let name_span = find_name_span(source, &base_name, "struct", decl_span);
                let entry = self.types.entry(base_name.clone()).or_insert_with(|| TypeStub {
                    name: base_name,
                    is_private: false,
                    doc: s.doc.clone(),
                    methods: Vec::new(),
                    source_file: format!("stdlib/{}", filename),
                    span: name_span,
                });
                entry.is_private |= !s.is_pub;
                for m in &s.methods {
                    entry.methods.push(fn_to_method_stub(m, filename, source, decl_span, false, &declared_type(&s.name, rask_ast::type_params::struct_type_param_names(s))));
                }
            }
            DeclKind::Enum(e) => {
                let base_name = e.name.clone();
                let name_span = find_name_span(source, &base_name, "enum", decl_span);
                let entry = self.types.entry(base_name.clone()).or_insert_with(|| TypeStub {
                    name: base_name,
                    is_private: false,
                    doc: e.doc.clone(),
                    methods: Vec::new(),
                    source_file: format!("stdlib/{}", filename),
                    span: name_span,
                });
                entry.is_private |= !e.is_pub;
                for m in &e.methods {
                    entry.methods.push(fn_to_method_stub(m, filename, source, decl_span, false, &declared_type(&e.name, rask_ast::type_params::enum_type_param_names(e))));
                }
            }
            DeclKind::Impl(i) => {
                let base_name = i.target_ty.name().unwrap_or_default();
                // OR6: `i64 implements Mul<Duration>` is a conformance, not a
                // declaration that `i64` is a stdlib type. Filing it as one made
                // `i64.MAX` a member of a type rather than a numeric constant,
                // and the assert compiled to a call to `MAX_eq`.
                //
                // Only the conformance blocks. `char` and `string` really are
                // stdlib-implemented — `extend char { … }` in char.rk is where
                // their methods come from — so an inherent block on a primitive
                // still files the type it's written on.
                let in_conformance = i.interface.is_some();
                if in_conformance && rask_ast::primitives::is_scalar(&base_name) {
                    if let Some(entry) = self.types.get_mut(&base_name) {
                        for m in &i.methods {
                            entry.methods.push(fn_to_method_stub(m, filename, source, decl_span, true, &i.target_ty));
                        }
                    }
                    return;
                }
                let entry = self.types.entry(base_name.clone()).or_insert_with(|| TypeStub {
                    name: base_name.clone(),
                    is_private: false,
                    doc: None,
                    methods: Vec::new(),
                    source_file: format!("stdlib/{}", filename),
                    span: find_name_span(source, &base_name, "extend", decl_span),
                });
                for m in &i.methods {
                    entry.methods.push(fn_to_method_stub(m, filename, source, decl_span, in_conformance, &i.target_ty));
                }
            }
            DeclKind::Fn(f) => {
                let name_span = find_func_name_span(source, &f.name, decl_span);
                self.functions.push(FunctionStub {
                    name: f.name.clone(),
                    decl_id: decl.id,
                    fn_id: f.id,
                    is_pub: f.is_pub,
                    params: f.params.iter()
                        .filter(|p| p.name != "self")
                        .filter_map(|p| Some((p.name.clone(), p.ty.clone()?)))
                        .collect(),
                    param_modes: f.params.iter()
                        .filter(|p| p.name != "self")
                        .map(|p| StubParamMode {
                            is_take: p.is_take,
                            is_mutate: p.is_mutate,
                            is_deleting: p.is_deleting,
                        })
                        .collect(),
                    ret_ty: f.ret_ty.clone().unwrap_or(TypeExpr::Unit),
                    doc: f.doc.clone(),
                    source_file: format!("stdlib/{}", filename),
                    span: name_span,
                    effects: f.declared_effects(),
                    type_params: rask_ast::type_params::signature_type_param_names(f),
                    native: rask_ast::attr::find(&f.attrs, "native")
                        .map(|a| NativeDecl::from_attr(a, &f.name)),
                });
            }
            _ => {}
        }
    }

    /// Get methods for a type.
    pub fn methods(&self, type_name: &str) -> &[MethodStub] {
        self.types.get(type_name)
            .map(|t| t.methods.as_slice())
            .unwrap_or(&[])
    }

    /// Look up a specific method on a type.
    pub fn lookup_method(&self, type_name: &str, method_name: &str) -> Option<&MethodStub> {
        self.methods(type_name).iter().find(|m| m.name == method_name)
    }

    /// Check if a method exists on a type.
    pub fn has_method(&self, type_name: &str, method_name: &str) -> bool {
        self.lookup_method(type_name, method_name).is_some()
    }

    /// Get type stub by name.
    pub fn get_type(&self, type_name: &str) -> Option<&TypeStub> {
        self.types.get(type_name)
    }

    /// Get all registered type names.
    pub fn type_names(&self) -> impl Iterator<Item = &str> {
        self.types.keys().map(|s| s.as_str())
    }

    /// Get all top-level function stubs.
    pub fn functions(&self) -> &[FunctionStub] {
        &self.functions
    }

    /// Get the source text for a stub file by filename (e.g. "collections.rk").
    pub fn source(&self, filename: &str) -> Option<&str> {
        self.sources.get(filename).copied()
    }

    /// Convert a byte offset within a stub file to 0-based (line, col).
    pub fn offset_to_lsp_position(&self, source_file: &str, offset: usize) -> Option<(u32, u32)> {
        let filename = source_file.strip_prefix("stdlib/")?;
        let source = self.sources.get(filename)?;
        let line_map = rask_ast::LineMap::new(source);
        let (line, col) = line_map.offset_to_line_col(source, offset);
        // LineMap returns 1-based, LSP wants 0-based
        Some((line - 1, col - 1))
    }
}

/// Convert a FnDecl to a MethodStub with span.
/// Move methods written inside a `struct`/`enum` block into an `extend` block.
///
/// Everything downstream reads a stdlib method out of an `extend`: the type
/// checker's list of stdlib bodies is functions and `extend` blocks only, since
/// re-declaring the type there would mint a second TypeId for the same name. A
/// method left on the type declaration therefore reached codegen having never
/// been type-checked, and lowering couldn't tell what its match arms bound —
/// `SeekFrom_message: unresolved variable _0` (#1249). Today the only such
/// method is the `message()` ER6 derives, which desugaring just added.
fn lift_inline_methods(decls: &mut Vec<Decl>) {
    let mut lifted = Vec::new();
    for decl in decls.iter_mut() {
        let (name, params, methods) = match &mut decl.kind {
            DeclKind::Enum(e) if !e.methods.is_empty() => {
                (e.name.clone(), rask_ast::type_params::enum_type_param_names(e), std::mem::take(&mut e.methods))
            }
            DeclKind::Struct(s) if !s.methods.is_empty() => {
                (s.name.clone(), rask_ast::type_params::struct_type_param_names(s), std::mem::take(&mut s.methods))
            }
            _ => continue,
        };
        let target_ty = declared_type(&name, params.clone());
        lifted.push(Decl {
            id: decl.id,
            span: decl.span,
            kind: DeclKind::Impl(rask_ast::decl::ImplDecl {
                interface: None,
                target_ty,
                methods,
                assoc_bindings: Vec::new(),
                is_unsafe: false,
                is_pub: false,
                where_bounds: Vec::new(),
                doc: None,
                header_params: Some(params),
            }),
        });
    }
    decls.extend(lifted);
}

/// The type a declaration declares, written the way an `extend` header would
/// name it: `Vec<T>` for `struct Vec<T>`, and for `struct Pair { first: T }`
/// too, whose `T` is a parameter by PC1.
fn declared_type(name: &str, type_params: Vec<String>) -> TypeExpr {
    TypeExpr::generic(name.to_string(), type_params.into_iter().map(TypeExpr::named).collect())
}

/// `in_conformance`: the method is part of an `implements` block, so its
/// visibility is the conformance's rather than its own. `own_ty` is the type
/// the block extends, as its header spells it.
fn fn_to_method_stub(
    f: &FnDecl,
    filename: &str,
    source: &str,
    parent_span: Span,
    in_conformance: bool,
    own_ty: &TypeExpr,
) -> MethodStub {
    let self_param = f.params.iter().find(|p| p.name == "self");
    let takes_self = self_param.is_some();
    let mutate_self = self_param.map_or(false, |p| p.is_mutate);
    let take_self = self_param.map_or(false, |p| p.is_take);
    let params: Vec<(String, TypeExpr)> = f.params.iter()
        .filter(|p| p.name != "self")
        .filter_map(|p| Some((p.name.clone(), p.ty.clone()?)))
        .collect();
    let param_modes: Vec<StubParamMode> = f.params.iter()
        .filter(|p| p.name != "self")
        .map(|p| StubParamMode {
            is_take: p.is_take,
            is_mutate: p.is_mutate,
            is_deleting: p.is_deleting,
        })
        .collect();
    let own_type_params: Vec<bool> = params.iter().map(|(_, ty)| ty == own_ty).collect();
    // The block's parameters are the bare names its header passes the type
    // (`extend Vec<T>`), the way the resolver puts them in scope; a concrete
    // argument (`extend Sequence<string>`) isn't one.
    let mut type_params: Vec<String> = own_ty
        .args()
        .iter()
        .filter_map(TypeExpr::bare_name)
        .filter(|n| !rask_ast::primitives::is_builtin_value_type(n))
        .map(str::to_string)
        .collect();
    let extended_type_params = type_params.len();
    // The method's own: the explicit `<U>` list plus every single letter its
    // signature writes (PC1), so `fold(self, init: U, …) -> U` has one.
    for name in rask_ast::type_params::signature_type_param_names(f) {
        if !type_params.contains(&name) {
            type_params.push(name);
        }
    }

    // Parser appends `<T: Bound>` to generic function names; strip for lookup.
    let bare_name = f.name.clone();
    let span = find_func_name_span(source, &bare_name, parent_span);

    let runtime_args = rask_ast::attr::find(&f.attrs, "runtime_args").map(|a| {
        RuntimeArg::list_from_attr(a, &f.name, &params, &type_params, extended_type_params)
    });

    MethodStub {
        name: bare_name,
        decl: f.id,
        is_pub: f.is_pub || in_conformance,
        takes_self,
        mutate_self,
        take_self,
        params,
        param_modes,
        own_type_params,
        ret_ty: f.ret_ty.clone().unwrap_or(TypeExpr::Unit),
        doc: f.doc.clone(),
        source_file: format!("stdlib/{}", filename),
        span,
        unimplemented: f.attrs.iter().any(|a| a.is("unimplemented")),
        builtin: f.attrs.iter().any(|a| a.is("builtin")),
        has_body: !f.body.is_empty(),
        is_comptime: f.is_comptime,
        is_unsafe: f.is_unsafe,
        native: rask_ast::attr::find(&f.attrs, "native")
            .map(|a| NativeDecl::from_attr(a, &f.name)),
        runtime_args,
        type_params,
        extended_type_params,
        type_param_bounds: f.type_params.iter()
            .flat_map(|tp| tp.bounds.iter().map(move |b| (tp.name.clone(), b.ty.clone())))
            .collect(),
        effects: f.declared_effects(),
    }
}

/// Find the span of a type name after a keyword (struct/enum/extend) within a decl range.
fn find_name_span(source: &str, name: &str, keyword: &str, within: Span) -> Span {
    let start = within.start;
    let end = within.end.min(source.len());
    let text = &source[start..end];
    let pattern = format!("{} {}", keyword, name);
    if let Some(pos) = text.find(&pattern) {
        let name_start = start + pos + keyword.len() + 1;
        let name_end = name_start + name.len();
        Span::new(name_start, name_end)
    } else {
        within
    }
}

/// Find the span of a function name (`func name(`) within a decl range.
fn find_func_name_span(source: &str, name: &str, within: Span) -> Span {
    let start = within.start;
    let end = within.end.min(source.len());
    let text = &source[start..end];
    let pattern1 = format!("func {}(", name);
    let pattern2 = format!("func {}", name);
    let pos = text.find(&pattern1).or_else(|| text.find(&pattern2));
    if let Some(pos) = pos {
        // Point to the name, not the `func` keyword
        let name_start = start + pos + 5; // "func " is 5 chars
        let name_end = name_start + name.len();
        Span::new(name_start, name_end)
    } else {
        within
    }
}

/// Check if a declaration has a non-empty function body worth compiling.
/// Returns true for:
/// - Top-level functions with non-empty bodies
/// - Struct/enum declarations (type definitions needed by compilable functions)
/// - Impl/extend blocks where at least one method has a non-empty body
/// - Extern declarations (needed for C interop in stdlib)


#[cfg(test)]
mod tests {
    #[test]
    fn json_decode_carries_its_decode_bound() {
        let reg = super::StubRegistry::load();
        let m = reg.methods("json").iter()
            .find(|m| m.name == "decode")
            .expect("json.decode stub")
            .clone();
        assert_eq!(m.type_param_bounds, vec![("T".to_string(), TypeExpr::named("Decode"))]);
    }

    use super::*;

    #[test]
    fn stubs_load_without_panic() {
        let reg = StubRegistry::load();
        assert!(reg.types.len() > 0, "No types loaded");
    }

    #[test]
    fn vec_methods_present() {
        let reg = StubRegistry::load();
        let methods = reg.methods("Vec");
        assert!(methods.len() > 10, "Expected many Vec methods, got {}", methods.len());
        assert!(reg.has_method("Vec", "push"));
        assert!(reg.has_method("Vec", "pop"));
        assert!(reg.has_method("Vec", "len"));
        assert!(reg.has_method("Vec", "new"));
    }

    #[test]
    fn method_takes_self() {
        let reg = StubRegistry::load();
        let new = reg.lookup_method("Vec", "new").unwrap();
        assert!(!new.takes_self, "Vec.new() should not take self");
        let push = reg.lookup_method("Vec", "push").unwrap();
        assert!(push.takes_self, "Vec.push() should take self");
    }

    #[test]
    fn method_has_doc() {
        let reg = StubRegistry::load();
        let push = reg.lookup_method("Vec", "push").unwrap();
        assert!(push.doc.is_some(), "Vec.push() should have a doc comment");
    }

    #[test]
    fn string_methods_present() {
        let reg = StubRegistry::load();
        assert!(reg.has_method("string", "len"));
        assert!(reg.has_method("string", "contains"));
        assert!(reg.has_method("string", "trim"));
    }

    #[test]
    fn top_level_functions() {
        let reg = StubRegistry::load();
        let fns = reg.functions();
        let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
        assert!(names.contains(&"println"), "Missing println: {:?}", names);
        assert!(names.contains(&"print"), "Missing print: {:?}", names);
    }

    #[test]
    fn type_has_doc() {
        let reg = StubRegistry::load();
        let vec_type = reg.get_type("Vec").unwrap();
        assert!(vec_type.doc.is_some(), "Vec should have a doc comment");
    }

    #[test]
    fn all_types_loaded() {
        let reg = StubRegistry::load();
        let expected = [
            "Vec", "Map", "Rack", "Link", "string", "Option", "Result", "File", "Random",
            "fs", "net", "json", "io", "std", "http",
            "JsonValue", "JsonError",
            "Headers", "Request", "Response", "HttpServer", "Responder", "HttpClient",
            "Method", "HttpError",
        ];
        for name in &expected {
            assert!(reg.get_type(name).is_some(), "Missing type: {}", name);
        }
    }

    #[test]
    fn method_spans_are_precise() {
        let reg = StubRegistry::load();
        let push = reg.lookup_method("Vec", "push").unwrap();
        assert!(push.span.start > 0, "Method span should be non-zero");
        assert!(push.span.end > push.span.start, "Method span should have positive length");
        let source = reg.source("collections.rk").unwrap();
        let name_text = &source[push.span.start..push.span.end];
        assert_eq!(name_text, "push");
    }

    #[test]
    fn type_spans_are_precise() {
        let reg = StubRegistry::load();
        let vec_type = reg.get_type("Vec").unwrap();
        assert!(vec_type.span.start > 0);
        let source = reg.source("collections.rk").unwrap();
        let name_text = &source[vec_type.span.start..vec_type.span.end];
        assert_eq!(name_text, "Vec");
    }

    #[test]
    fn function_spans_are_precise() {
        let reg = StubRegistry::load();
        let println_fn = reg.functions().iter().find(|f| f.name == "println").unwrap();
        assert!(println_fn.span.start > 0);
        let source = reg.source("builtins.rk").unwrap();
        let name_text = &source[println_fn.span.start..println_fn.span.end];
        assert_eq!(name_text, "println");
    }

    #[test]
    fn disambiguates_same_name_methods() {
        let reg = StubRegistry::load();
        // Both Vec and Map have `new` — spans should point to different locations
        let vec_new = reg.lookup_method("Vec", "new").unwrap();
        let map_new = reg.lookup_method("Map", "new").unwrap();
        assert_ne!(vec_new.span.start, map_new.span.start,
            "Vec.new and Map.new should have different spans");

        let source = reg.source("collections.rk").unwrap();
        assert_eq!(&source[vec_new.span.start..vec_new.span.end], "new");
        assert_eq!(&source[map_new.span.start..map_new.span.end], "new");
    }

    #[test]
    fn fs_module_methods() {
        let reg = StubRegistry::load();
        assert!(reg.has_method("fs", "read_text"));
        assert!(reg.has_method("fs", "write_text"));
        assert!(reg.has_method("fs", "exists"));
        assert!(reg.has_method("fs", "open"));
        assert!(reg.has_method("fs", "create_file"));
    }

    #[test]
    fn module_types_loaded() {
        let reg = StubRegistry::load();
        for module in &["fs", "net", "json", "io", "std"] {
            let ts = reg.get_type(module);
            assert!(ts.is_some(), "Missing module type: {}", module);
        }
    }

    #[test]
    fn offset_to_position_works() {
        let reg = StubRegistry::load();
        // First line, first char should be (0, 0)
        let pos = reg.offset_to_lsp_position("stdlib/builtins.rk", 0);
        assert_eq!(pos, Some((0, 0)));
    }

    // ─── Stdlib discoverability: full API surface ──────────────

    #[test]
    fn vec_full_api() {
        let reg = StubRegistry::load();
        let expected = [
            "new", "with_capacity", "fixed", "len", "is_empty", "capacity",
            "is_bounded", "remaining", "allocated",
            "push", "try_push", "pop", "clear", "insert", "remove",
            "reserve", "try_reserve", "get", "get_clone",
        ];
        for method in &expected {
            assert!(reg.has_method("Vec", method), "Vec missing method: {}", method);
        }
    }

    #[test]
    fn map_full_api() {
        let reg = StubRegistry::load();
        // No `capacity`/`is_bounded`/`try_insert`: a map has no way to become
        // bounded (std.collections/CP4), so each could give exactly one answer.
        let expected = [
            "new", "with_capacity", "len", "is_empty",
            "insert", "remove", "clear", "get", "get_clone", "contains",
            "read", "modify", "insert_if_missing", "modify_with_default",
            "keys", "values",
        ];
        for method in &expected {
            assert!(reg.has_method("Map", method), "Map missing method: {}", method);
        }
    }

    #[test]
    fn rack_full_api() {
        let reg = StubRegistry::load();
        let expected = [
            "new", "insert", "delete", "delete_all", "take", "consume", "len", "is_empty", "contains", "nodes",
            "clear", "snapshot", "corresponding",
        ];
        for method in &expected {
            assert!(reg.has_method("Rack", method), "Rack missing method: {}", method);
        }
    }

    #[test]
    fn string_full_api() {
        let reg = StubRegistry::load();
        let expected = [
            "len", "is_empty", "contains", "starts_with", "ends_with",
            "trim", "split", "replace", "chars",
        ];
        for method in &expected {
            assert!(reg.has_method("string", method), "string missing method: {}", method);
        }
    }

    #[test]
    fn string_case_methods_discoverable() {
        let reg = StubRegistry::load();
        assert!(reg.has_method("string", "to_uppercase"), "string missing to_uppercase");
        assert!(reg.has_method("string", "to_lowercase"), "string missing to_lowercase");
    }

    /// std.api/SD4: neither wrapper has methods — the operators are the whole
    /// API, and a stub reappearing here would put a second spelling back.
    #[test]
    fn the_wrappers_carry_no_methods() {
        let reg = StubRegistry::load();
        let cut = [
            "is_some", "is_none", "is_ok", "is_err",
            "unwrap", "unwrap_err", "unwrap_or", "unwrap_or_else",
            "map", "map_err", "and_then", "filter", "or", "ok", "to_option",
            "ok_or", "to_result",
        ];
        for method in &cut {
            assert!(!reg.has_method("Option", method), "Option grew a method: {}", method);
            assert!(!reg.has_method("Result", method), "Result grew a method: {}", method);
        }
    }

    #[test]
    fn file_full_api() {
        let reg = StubRegistry::load();
        let expected = [
            "write", "close",
        ];
        for method in &expected {
            assert!(reg.has_method("File", method), "File missing method: {}", method);
        }
    }

    #[test]
    fn file_read_discoverable() {
        let reg = StubRegistry::load();
        assert!(reg.has_method("File", "read_bytes"), "File missing method: read_bytes");
        assert!(reg.has_method("File", "read_text"), "File missing method: read_text");
    }

    #[test]
    fn builtin_functions_present() {
        let reg = StubRegistry::load();
        let fns = reg.functions();
        let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
        let expected = ["println", "print", "panic"];
        for name in &expected {
            assert!(names.contains(name), "Missing builtin function: {}", name);
        }
    }

    #[test]
    fn stderr_builtins() {
        let reg = StubRegistry::load();
        let fns = reg.functions();
        let names: Vec<&str> = fns.iter().map(|f| f.name.as_str()).collect();
        // eprintln/eprint: same convenience as println/print but for stderr
        assert!(names.contains(&"eprintln"), "Missing eprintln");
        assert!(names.contains(&"eprint"), "Missing eprint");
        // `assert` is deliberately absent. It used to be declared in
        // `builtins.rk` and this test required it — but `assert` is a keyword,
        // so the parser rejected that declaration and everything after it in
        // the file. The extractor is line-based and picked the name up anyway,
        // which is the only reason the requirement passed. The declaration is
        // gone; `assert cond, "msg"` is parsed as a keyword form and needs no
        // stub, which the whole suite demonstrates on every run.
        assert!(
            !names.contains(&"assert"),
            "`assert` is a keyword — a stub declaration for it can't parse, and \
             the file it sits in stops parsing there"
        );
    }

    #[test]
    fn method_signatures_have_return_types() {
        let reg = StubRegistry::load();
        // These methods must declare return types — not empty string
        let checks = [
            ("Vec", "len"), ("Vec", "pop"), ("Vec", "get"),
            ("Map", "len"), ("Map", "get"), ("Map", "contains"),
            ("string", "len"), ("string", "contains"),
        ];
        for (ty, method) in &checks {
            let m = reg.lookup_method(ty, method)
                .unwrap_or_else(|| panic!("{}.{} not found", ty, method));
            assert!(m.ret_ty != TypeExpr::Unit, "{}.{}() has no return type", ty, method);
        }
    }

    #[test]
    fn self_receiver_consistency() {
        let reg = StubRegistry::load();
        // Static methods should NOT take self
        let statics = [("Vec", "new"), ("Map", "new"), ("Rack", "new")];
        for (ty, method) in &statics {
            let m = reg.lookup_method(ty, method).unwrap();
            assert!(!m.takes_self, "{}.{} should be static (no self)", ty, method);
        }
        // Instance methods should take self
        let instances = [
            ("Vec", "push"), ("Vec", "len"), ("Vec", "pop"),
            ("Map", "insert"), ("Map", "len"), ("Map", "get"),
            ("string", "len"), ("string", "contains"),
        ];
        for (ty, method) in &instances {
            let m = reg.lookup_method(ty, method).unwrap();
            assert!(m.takes_self, "{}.{} should take self", ty, method);
        }
    }
}

#[cfg(test)]
mod boundary_tests {
    use super::*;

    /// Every `stdlib/*.rk` file is either compiled into STUB_SOURCES or listed
    /// here as deliberately left out.
    ///
    /// STUB_SOURCES is what the type checker knows the stdlib to be, and it's a
    /// hand-written list of `include_str!`s — a macro can't glob a directory, so
    /// nothing keeps it honest on its own. `reflect.rk` had been sitting on disk
    /// unlisted: `reflect.fields<T>()` had no return type, so `f.name` in a
    /// `comptime for` had no type either, and native couldn't dispatch a string
    /// method off it or infer what a `Vec` collecting it held (#931). Nothing
    /// failed loudly — the feature just half-worked.
    #[test]
    fn every_stdlib_file_is_listed_or_deliberately_left_out() {
        // Empty, and the last two entries are worth the note: `fmt.rk` and
        // `encoding.rk` were out because they declare an interface the compiler
        // already provides, and a declaration made `Displayable` look like a
        // interface a program had written — which is gated on `T implements Interface`,
        // so every inherent `to_string` in the stdlib stopped counting. The gate
        // asks what kind of interface it is now rather than whether a declaration
        // exists, so `stdlib/` is the source of truth for all 29 files (#990).
        const DELIBERATELY_ABSENT: &[&str] = &[];

        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../stdlib");
        let mut on_disk: Vec<String> = std::fs::read_dir(dir)
            .unwrap_or_else(|e| panic!("can't read {}: {}", dir, e))
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".rk"))
            .collect();
        on_disk.sort();

        let listed: std::collections::HashSet<&str> =
            STUB_SOURCES.iter().map(|(name, _)| *name).collect();

        let missing: Vec<&String> = on_disk
            .iter()
            .filter(|n| !listed.contains(n.as_str()) && !DELIBERATELY_ABSENT.contains(&n.as_str()))
            .collect();
        assert!(
            missing.is_empty(),
            "stdlib files the type checker never sees: {:?}\n\
             add them to STUB_SOURCES, or to DELIBERATELY_ABSENT with a reason",
            missing
        );

        let stale: Vec<&&str> = DELIBERATELY_ABSENT
            .iter()
            .filter(|n| !on_disk.iter().any(|d| d == *n) || listed.contains(**n))
            .collect();
        assert!(
            stale.is_empty(),
            "DELIBERATELY_ABSENT names files that are gone or now listed: {:?}",
            stale
        );
    }

    /// Every stdlib function says where its body lives.
    ///
    /// Four answers are legitimate: a Rask body right here, `comptime func`
    /// (the comptime engine evaluates it, so the keyword is the marker),
    /// `@native` (the backends implement it), or `@unimplemented` (nothing does,
    /// and calling it is an error the user sees at the call site). A fifth state
    /// — an empty body with no marker — used to be the majority, and it meant
    /// any of those with nothing to tell them apart. That's how `f64.floor()` came to work on
    /// the interpreter and be missing from codegen (#687), and how three
    /// implementations of `Path` came to disagree (#688).
    ///
    /// The list below is what remains unmarked. It shrinks; it must not grow.
    #[test]
    /// Every stdlib source parses.
    ///
    /// A syntax error in `stdlib/*.rk` was swallowed whole: `cargo build`
    /// exited 0, the method with the error silently vanished from the
    /// registry, and the first anyone heard of it was a user's call site
    /// failing with `Function not found: Set_clear` at codegen — a name from
    /// a file they never wrote. The stub extractor reads what it can and
    /// skips the rest, which is the right behaviour for a *reader* and the
    /// wrong one for a build.
    #[test]
    fn every_stdlib_source_parses() {
        let mut broken: Vec<String> = Vec::new();
        for (name, src) in STUB_SOURCES {
            let lex = rask_lexer::Lexer::new(src).tokenize();
            if !lex.errors.is_empty() {
                broken.push(format!("{name}: {} lex error(s), first: {:?}",
                    lex.errors.len(), lex.errors[0]));
                continue;
            }
            let parsed = rask_parser::Parser::new(lex.tokens).parse();
            if !parsed.errors.is_empty() {
                broken.push(format!("{name}: {} parse error(s), first: {}",
                    parsed.errors.len(), parsed.errors[0].message));
            }
        }
        assert!(
            broken.is_empty(),
            "{} stdlib source file(s) don't parse. Nothing else catches this — \
             the build stays green and the declarations in the broken file go \
             missing, surfacing later as `Function not found` at a call \
             site:\n  {}",
            broken.len(),
            broken.join("\n  ")
        );
    }

    #[test]
    fn every_stdlib_file_has_a_layer() {
        let missing: Vec<&str> = all_sources().iter().map(|(n, _)| *n).filter(|n| layer_of(n).is_none()).collect();
        assert!(missing.is_empty(), "stdlib files with no entry in LAYERS: {missing:?}");
        let extra: Vec<&str> = LAYERS.iter().map(|(n, _)| *n).filter(|n| !all_sources().iter().any(|(m, _)| m == n)).collect();
        assert!(extra.is_empty(), "LAYERS names files that aren't stub sources: {extra:?}");
    }

    #[test]
    fn every_stdlib_function_says_where_its_body_lives() {
        let reg = StubRegistry::load();
        let mut unmarked: Vec<String> = Vec::new();
        for type_name in reg.type_names() {
            let Some(t) = reg.get_type(&type_name) else { continue };
            for m in &t.methods {
                if m.unimplemented || m.native.is_some() || m.builtin {
                    continue;
                }
                // A method with a Rask body is its own answer. The registry
                // doesn't carry bodies, so `has_body` stands in for it.
                if m.has_body || m.is_comptime {
                    continue;
                }
                unmarked.push(format!("{}.{}", type_name, m.name));
            }
        }
        unmarked.sort();
        assert!(
            unmarked.is_empty(),
            "{} stdlib functions have an empty body and no marker. Every one has to \
             say where its body lives — `@native(\"symbol\")`, `@builtin`, \
             `@unimplemented`, `comptime func`, or a Rask body:\n  {}",
            unmarked.len(),
            unmarked.join("\n  ")
        );
    }
}
