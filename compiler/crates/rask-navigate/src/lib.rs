// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Where each name in a project is declared and used (tool.navigate).
//!
//! Built from what the checker resolved, never from text: a field `next` and
//! a method `next` are different targets. The parser records where each name
//! is written (`name_span`, `method_span`, `field_span`, `TypeExpr::Named::at`),
//! and every occurrence here is one of those positions. `rask def/refs/
//! outline/rename` and the language server read the same index.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rask_ast::decl::{Decl, DeclKind, FnDecl};
use rask_ast::expr::{CallArg, Expr, ExprKind, Pattern, PatternKind};
use rask_ast::stmt::{Stmt, StmtKind};
use rask_ast::visit::{visit_body, visit_decl, Visit};
use rask_ast::{NodeId, Span};
use rask_check::{Callee, TypedProgram, WrittenType};
use rask_compiler::CheckResult;
use rask_resolve::{SymbolId, SymbolKind};
use rask_ast::ty::TypeExpr;
use rask_types::{PatternTarget, Type, TypeDef, TypeId};

mod rename;
pub use rename::{line_col, rename, FileEdit, RenameError, RenameOptions, Renamed};

/// What a name refers to. Methods have no symbol, so they're known by their
/// declaration; a named variant's payload field has none either, so it's
/// known by its variant's symbol and its place in the variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Target {
    Symbol(u32),
    Method(u32),
    Payload(u32, u32),
}

impl Target {
    fn sym(id: SymbolId) -> Self {
        Target::Symbol(id.0)
    }
    fn method(id: NodeId) -> Self {
        Target::Method(id.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Function,
    Method,
    Struct,
    Enum,
    Union,
    Interface,
    Alias,
    Const,
    Field,
    Variant,
    Local,
    Parameter,
}

impl Kind {
    pub fn word(self) -> &'static str {
        match self {
            Kind::Function => "func",
            Kind::Method => "method",
            Kind::Struct => "struct",
            Kind::Enum => "enum",
            Kind::Union => "union",
            Kind::Interface => "interface",
            Kind::Alias => "type",
            Kind::Const => "const",
            Kind::Field => "field",
            Kind::Variant => "variant",
            Kind::Local => "local",
            Kind::Parameter => "param",
        }
    }
}

/// A target declared in the project.
#[derive(Debug, Clone)]
pub struct Item {
    /// As written at the declaration.
    pub name: String,
    /// The type or interface a method, field or variant belongs to.
    pub container: Option<String>,
    pub kind: Kind,
    /// Where the name is written in the declaration.
    pub def: Span,
    /// The whole declaration.
    pub decl: Span,
    pub doc: Option<String>,
    pub is_pub: bool,
    /// A field or variant whose name is its encoded key: no `@rename`
    /// (std.encoding/E18).
    pub encoded_key: bool,
}

impl Item {
    /// `Parser.next`, `parse`: how NV1 names it.
    pub fn qualified(&self) -> String {
        match &self.container {
            Some(c) => format!("{c}.{}", self.name),
            None => self.name.clone(),
        }
    }
}

/// One place a name is written.
#[derive(Debug, Clone, Copy)]
pub struct Occurrence {
    pub span: Span,
    pub target: Target,
    pub definition: bool,
}

/// An interface method and the methods its declared `implements` blocks
/// supply for it (NV8).
#[derive(Debug, Clone)]
pub struct Group {
    pub interface: String,
    pub method: String,
    /// Each member and the type or interface it belongs to.
    pub members: Vec<(Target, String)>,
    /// The interface is declared outside the project.
    pub external: bool,
    /// A duck interface: its implementers aren't declared (NV15).
    pub duck: bool,
}

#[derive(Default)]
pub struct Index {
    /// In file, then position order.
    pub occurrences: Vec<Occurrence>,
    pub items: HashMap<Target, Item>,
    /// A target from outside the project that the project uses, and how to
    /// name it: `Vec.push`, `println`.
    pub externals: HashMap<Target, String>,
    /// Uses of a target with no name written where they happen: an operator
    /// reaching a method, a construct desugared into a call. Rename can't
    /// edit them (NV15).
    pub unwritten: HashMap<Target, Span>,
    pub groups: Vec<Group>,
    group_of: HashMap<Target, usize>,
    /// The project's files, by `Span::file_id`.
    pub files: HashMap<u16, PathBuf>,
    /// Ranges of test code: `test`/`benchmark` blocks and `@test` functions.
    test_ranges: Vec<Span>,
    /// Each local package's path (`parse.lexer`), by file.
    package_of: HashMap<u16, Vec<String>>,
}

/// A name or position that didn't pick out one target.
#[derive(Debug)]
pub enum Lookup {
    Found(Target),
    NotFound(String),
    /// NV3: every match, with its declaration.
    Ambiguous(Vec<Target>),
}

impl Index {
    pub fn build(result: &CheckResult) -> Index {
        let files = project_files(result);
        let mut ix = Index { files: files.clone(), ..Default::default() };
        for pkg in &result.local_packages {
            for f in &pkg.file_ids {
                ix.package_of.insert(*f, pkg.path.clone());
            }
        }
        let sources: HashMap<u16, &str> =
            files.keys().filter_map(|&f| Some((f, result.source_files.get(f as usize)?.1.as_str()))).collect();
        let mut b = Builder { typed: &result.typed, sources: &sources, ix, type_symbols: HashMap::new(), fn_decls: HashMap::new(), written_types: result.typed.types.written_types(), interface_methods: HashMap::new(), unwritten_methods: HashSet::new(), payloads: HashMap::new(), copies: Vec::new(), copied_from: HashMap::new(), public_params: HashSet::new() };
        let project = project_decls(result, &files);
        b.declarations(&project);
        b.locals();
        b.written_types();
        for decl in &project {
            b.walk(decl);
            b.decl_extras(decl);
        }
        let mut ix = b.ix;
        let mut seen = HashSet::new();
        ix.occurrences.retain(|o| seen.insert((o.span.file_id, o.span.start, o.span.end, o.target)));
        ix.occurrences.sort_by_key(|o| (o.span.file_id, o.span.start, !o.definition));
        ix
    }

    pub fn group(&self, t: Target) -> Option<&Group> {
        self.group_of.get(&t).map(|&g| &self.groups[g])
    }

    /// The targets NV8 treats as one: a group's members, or `t` alone.
    pub fn family(&self, t: Target) -> Vec<Target> {
        match self.group(t) {
            Some(g) => g.members.iter().map(|(m, _)| *m).collect(),
            None => vec![t],
        }
    }

    pub fn uses_of(&self, targets: &[Target]) -> Vec<&Occurrence> {
        self.occurrences.iter().filter(|o| targets.contains(&o.target)).collect()
    }

    fn targets_at(&self, file_id: u16, offset: usize) -> Vec<&Occurrence> {
        let mut hits: Vec<&Occurrence> = self
            .occurrences
            .iter()
            .filter(|o| o.span.file_id == file_id && o.span.start <= offset && offset < o.span.end)
            .collect();
        if hits.is_empty() {
            // The cursor just after a name.
            hits = self.occurrences.iter().filter(|o| o.span.file_id == file_id && o.span.end == offset).collect();
        }
        hits
    }

    /// The distinct symbols written at `offset`: one, or two for a
    /// shorthand (NV3), or none.
    pub fn symbols_at(&self, file_id: u16, offset: usize) -> Vec<Target> {
        let mut targets: Vec<Target> = self.targets_at(file_id, offset).iter().map(|o| o.target).collect();
        targets.sort();
        targets.dedup();
        targets
    }

    /// The nearest name on the line holding `offset`, for NV2's error.
    pub fn nearest_on_line(&self, file_id: u16, line: std::ops::Range<usize>, offset: usize) -> Option<&Occurrence> {
        self.occurrences
            .iter()
            .filter(|o| o.span.file_id == file_id && line.start <= o.span.start && o.span.end <= line.end)
            .min_by_key(|o| o.span.start.abs_diff(offset).min(o.span.end.abs_diff(offset)))
    }

    pub fn in_test(&self, span: Span) -> bool {
        let in_test_file = self
            .files
            .get(&span.file_id)
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.ends_with("_test"));
        in_test_file
            || self.test_ranges.iter().any(|r| r.file_id == span.file_id && r.start <= span.start && span.end <= r.end)
    }

    /// How a target is named in messages and NV1.
    pub fn display(&self, t: Target) -> String {
        if let Some(item) = self.items.get(&t) {
            return item.qualified();
        }
        self.externals.get(&t).cloned().unwrap_or_else(|| "?".to_string())
    }

    /// NV1: a name as `rask api` prints it, optionally with a package path in
    /// front.
    pub fn lookup(&self, name: &str) -> Lookup {
        let segs: Vec<&str> = name.split('.').collect();
        let mut found: Vec<Target> = Vec::new();
        for (&t, item) in &self.items {
            if matches!(item.kind, Kind::Local | Kind::Parameter) {
                continue;
            }
            // A payload field's container is its variant, `Shape.Circle`.
            let mut own: Vec<&str> = item.container.as_deref().map_or(Vec::new(), |c| c.split('.').collect());
            own.push(item.name.as_str());
            if segs.len() < own.len() || segs[segs.len() - own.len()..] != own[..] {
                continue;
            }
            let prefix = &segs[..segs.len() - own.len()];
            if prefix.is_empty() || self.package_matches(item.def.file_id, prefix) {
                found.push(t);
            }
        }
        if found.is_empty() {
            found = self.externals.iter().filter(|(_, n)| n.as_str() == name).map(|(t, _)| *t).collect();
        }
        found.sort();
        found.dedup();
        match found.len() {
            0 => Lookup::NotFound(format!("no symbol named `{name}` in this project")),
            1 => Lookup::Found(found[0]),
            _ => Lookup::Ambiguous(found),
        }
    }

    fn package_matches(&self, file: u16, prefix: &[&str]) -> bool {
        let Some(path) = self.package_of.get(&file) else { return false };
        path.len() >= prefix.len() && path[path.len() - prefix.len()..].iter().map(String::as_str).eq(prefix.iter().copied())
    }

    pub fn file_id(&self, path: &Path) -> Option<u16> {
        let want = path.canonicalize().ok()?;
        self.files.iter().find(|(_, p)| p.canonicalize().ok().as_deref() == Some(&want)).map(|(id, _)| *id)
    }
}

/// The declarations written in the project's files. Template copies and
/// the checker's derived `eq`/`hash`/`clone` are left out: the compiler
/// wrote those, and their spans point at nothing in the source.
pub fn project_decls<'a>(result: &'a CheckResult, files: &HashMap<u16, PathBuf>) -> Vec<&'a Decl> {
    result
        .decls
        .iter()
        .filter(|d| files.contains_key(&d.span.file_id) && !result.copies.contains(&d.id) && !result.typed.derived_ids.contains(&d.id))
        .collect()
}

/// The project's own source files: the local packages', or for loose files
/// every Rask file that was checked.
fn project_files(result: &CheckResult) -> HashMap<u16, PathBuf> {
    let rk = |p: &Path| p.extension().is_some_and(|e| e == "rk");
    if result.local_packages.is_empty() {
        return result
            .source_files
            .iter()
            .enumerate()
            .filter(|(_, (p, _))| rk(p))
            .map(|(i, (p, _))| (i as u16, p.clone()))
            .collect();
    }
    result
        .local_packages
        .iter()
        .flat_map(|pkg| pkg.file_ids.iter())
        .filter_map(|&id| Some((id, result.source_files.get(id as usize)?.0.clone())))
        .filter(|(_, p)| rk(p))
        .collect()
}

struct Builder<'a> {
    typed: &'a TypedProgram,
    sources: &'a HashMap<u16, &'a str>,
    ix: Index,
    /// A project type's symbol, by the type the checker registered for it.
    type_symbols: HashMap<TypeId, SymbolId>,
    /// Every function and method declaration in the project, for argument
    /// labels.
    fn_decls: HashMap<NodeId, &'a FnDecl>,
    /// Where a public function's parameters are named: the labels its
    /// callers write, so they are part of the public API (NV12).
    public_params: HashSet<Span>,
    /// What each written type name named (`TypeTable::written_types`).
    written_types: HashMap<Span, WrittenType>,
    /// A project interface's method, by the interface's type and the
    /// method's name: what a call on a type parameter or an `any` box names.
    interface_methods: HashMap<(TypeId, String), Target>,
    /// A method the compiler wrote into a block rather than the user: an
    /// interface's default copied into each implementer, a generated
    /// `message`. It isn't an item and its body isn't walked, since its
    /// spans belong to the original. A copy maps to the default it was
    /// copied from, so a call through it is a use of that default.
    unwritten_methods: HashSet<NodeId>,
    /// A named variant's payload fields, in order, by the variant's symbol.
    payloads: HashMap<SymbolId, Vec<String>>,
    copies: Vec<(NodeId, Span)>,
    copied_from: HashMap<NodeId, Target>,
}

impl<'a> Builder<'a> {
    fn text(&self, span: Span) -> Option<&'a str> {
        self.sources.get(&span.file_id)?.get(span.start..span.end)
    }

    fn written(&self, span: Span) -> bool {
        span.end > span.start && self.sources.contains_key(&span.file_id)
    }

    fn item(&mut self, t: Target, item: Item) {
        self.ix.occurrences.push(Occurrence { span: item.def, target: t, definition: true });
        self.ix.items.insert(t, item);
    }

    /// The name a use of `t` must be spelled with.
    fn expected_name(&self, t: Target) -> Option<&str> {
        self.ix.items.get(&t).map(|i| i.name.as_str())
    }

    /// A use of `t` written at `span`. Kept only when the text there is the
    /// target's name; a use with nothing written is noted for NV15.
    fn use_at(&mut self, span: Span, t: Target, whole: Span) {
        let text = if self.written(span) { self.text(span) } else { None };
        let ok = match (text, self.expected_name(t)) {
            (Some(text), Some(name)) => text == name,
            (Some(text), None) => is_ident(text),
            (None, _) => false,
        };
        if ok {
            self.ix.occurrences.push(Occurrence { span, target: t, definition: false });
        } else if self.ix.items.contains_key(&t) {
            self.ix.unwritten.entry(t).or_insert(whole);
        }
    }

    fn external_name(&mut self, t: Target, name: impl FnOnce() -> Option<String>) {
        if !self.ix.items.contains_key(&t) && !self.ix.externals.contains_key(&t) {
            if let Some(n) = name() {
                self.ix.externals.insert(t, n);
            }
        }
    }

    fn symbol_use(&mut self, span: Span, sid: SymbolId, whole: Span) {
        let t = Target::sym(sid);
        let typed = self.typed;
        // A local with no item is one whose name the AST keeps no position
        // for (a `for`, `with` or tuple binding). It isn't outside the
        // project, so it isn't listed as external: it goes unindexed.
        if !self.ix.items.contains_key(&t)
            && matches!(typed.symbols.get(sid).map(|s| &s.kind), Some(SymbolKind::Variable { .. } | SymbolKind::Parameter { .. }))
        {
            return;
        }
        self.external_name(t, || {
            let s = typed.symbols.get(sid)?;
            let parent = match &s.kind {
                SymbolKind::Field { parent } => typed.symbols.get(*parent).map(|p| p.name.clone()),
                SymbolKind::EnumVariant { enum_id } => typed.symbols.get(*enum_id).map(|p| p.name.clone()),
                _ => None,
            };
            Some(match parent {
                Some(p) => format!("{p}.{}", s.name),
                None => s.name.clone(),
            })
        });
        self.use_at(span, t, whole);
    }

    // ---- declarations ----

    fn declarations(&mut self, decls: &[&'a Decl]) {
        let typed = self.typed;
        // A project interface's declaration, by the type the checker
        // registered for it.
        let mut interfaces: HashMap<TypeId, (NodeId, bool)> = HashMap::new();
        for decl in decls {
            if let Some(id) = typed.types.declared_type(decl.id) {
                if let Some(&s) = typed.decl_symbols.get(&decl.id) {
                    self.type_symbols.insert(id, s);
                }
                if let DeclKind::Interface(i) = &decl.kind {
                    interfaces.insert(id, (decl.id, i.is_duck));
                }
            }
        }
        // Group keys: (interface decl, method name) → group index.
        let mut group_keys: HashMap<(Option<NodeId>, String, String), usize> = HashMap::new();
        for decl in decls {
            let sym = typed.decl_symbols.get(&decl.id).copied();
            match &decl.kind {
                DeclKind::Fn(f) => {
                    self.fn_decls.insert(f.id, f);
                    if f.is_pub {
                        self.public_params.extend(f.params.iter().map(|p| p.name_span));
                    }
                    if let (Some(s), Some(h)) = (sym, &f.header) {
                        self.named(Target::sym(s), h.name, Kind::Function, None, decl.span, f.doc.clone(), f.is_pub, false);
                    }
                    self.test_fn(f, decl.span);
                }
                DeclKind::Struct(s) => {
                    let name = self.text(s.name_span).unwrap_or(&s.name).to_string();
                    if let Some(sid) = sym {
                        self.named(Target::sym(sid), s.name_span, Kind::Struct, None, decl.span, s.doc.clone(), s.is_pub, false);
                        self.fields(sid, &s.fields, &name);
                    }
                    self.methods(&s.methods, &name, decl.span);
                }
                DeclKind::Union(u) => {
                    let name = self.text(u.name_span).unwrap_or(&u.name).to_string();
                    if let Some(sid) = sym {
                        self.named(Target::sym(sid), u.name_span, Kind::Union, None, decl.span, u.doc.clone(), u.is_pub, false);
                        self.fields(sid, &u.fields, &name);
                    }
                }
                DeclKind::Enum(e) => {
                    let name = self.text(e.name_span).unwrap_or(&e.name).to_string();
                    if let Some(sid) = sym {
                        self.named(Target::sym(sid), e.name_span, Kind::Enum, None, decl.span, e.doc.clone(), e.is_pub, false);
                        if let Some(SymbolKind::Enum { variants }) = typed.symbols.get(sid).map(|s| &s.kind) {
                            for v in &e.variants {
                                if let Some((_, vid)) = variants.iter().find(|(n, _)| *n == v.name) {
                                    let encoded = !v.attrs.iter().any(|a| a.path == ["rename"]);
                                    self.named(Target::sym(*vid), v.name_span, Kind::Variant, Some(name.clone()), v.name_span, None, e.is_pub, encoded);
                                    self.payload_fields(*vid, &v.fields, &format!("{name}.{}", v.name), e.is_pub);
                                }
                            }
                        }
                    }
                    self.methods(&e.methods, &name, decl.span);
                }
                DeclKind::Interface(i) => {
                    let name = self.text(i.name_span).unwrap_or(&i.name).to_string();
                    if let Some(sid) = sym {
                        self.named(Target::sym(sid), i.name_span, Kind::Interface, None, decl.span, i.doc.clone(), i.is_pub, false);
                    }
                    self.methods(&i.methods, &name, decl.span);
                    let iface = typed.types.declared_type(decl.id);
                    for m in &i.methods {
                        let g = self.group_for(&mut group_keys, Some(decl.id), &name, &m.name, false, i.is_duck);
                        self.join(g, Target::method(m.id), name.clone());
                        if let Some(id) = iface {
                            self.interface_methods.insert((id, m.name.clone()), Target::method(m.id));
                        }
                    }
                }
                DeclKind::Impl(imp) => {
                    let container = match &imp.target_ty {
                        rask_ast::ty::TypeExpr::Named { path, at, .. } => {
                            self.text(at.0).map(str::to_string).or_else(|| path.last().cloned()).unwrap_or_default()
                        }
                        other => other.to_string(),
                    };
                    self.methods(&imp.methods, &container, decl.span);
                }
                DeclKind::Const(c) => {
                    if let Some(s) = sym {
                        self.named(Target::sym(s), c.name_span, Kind::Const, None, decl.span, c.doc.clone(), c.is_pub, false);
                    }
                }
                DeclKind::TypeAlias(a) => {
                    if let Some(s) = sym {
                        self.named(Target::sym(s), a.name_span, Kind::Alias, None, decl.span, None, a.is_pub, false);
                    }
                }
                DeclKind::Test(_) | DeclKind::Benchmark(_) => self.ix.test_ranges.push(decl.span),
                // `import lexer.{make}` writes `make`'s name.
                DeclKind::Import(i) => {
                    if let (Some(span), Some(&s)) = (i.name_span, typed.resolutions.get(&decl.id)) {
                        self.symbol_use(span, s, decl.span);
                    }
                }
                DeclKind::Export(_)
                | DeclKind::CImport(_)
                | DeclKind::Extern(_)
                | DeclKind::Annotation(_) => {}
            }
        }
        self.link_copies();
        self.conformances(&mut group_keys, &interfaces);
    }

    /// NV8's members: each project type's method that supplies an
    /// interface's method, wherever the type declares it. A method in an
    /// `extend` block counts as much as one in the `implements` block, which
    /// may be empty. An interface a type has by its shape (`Error` through
    /// `message`, a duck interface) counts too: there the method's name is
    /// the conformance, so renaming it alone would quietly drop it.
    fn conformances(&mut self, keys: &mut HashMap<(Option<NodeId>, String, String), usize>, interfaces: &HashMap<TypeId, (NodeId, bool)>) {
        let typed = self.typed;
        let types = &typed.types;
        let mut checker = rask_check::InterfaceChecker::new(types);
        let by_shape: Vec<(TypeId, String)> = types
            .interfaces()
            .filter(|(id, _)| matches!(types.get(*id), Some(TypeDef::Interface { by_shape, is_duck, type_params, .. }) if (*by_shape || *is_duck) && type_params.is_empty()))
            .map(|(id, n)| (id, n.to_string()))
            .collect();
        let mut owners: Vec<TypeId> = self.type_symbols.keys().copied().collect();
        owners.sort_by_key(|t| t.0);
        for owner in owners {
            if !matches!(types.get(owner), Some(TypeDef::Struct { .. } | TypeDef::Enum { .. } | TypeDef::NominalAlias { .. })) {
                continue;
            }
            let ty = Type::Named(owner);
            let mut supplied: Vec<(TypeId, Vec<String>)> = Vec::new();
            for applied in types.written_conformances(owner) {
                if let Some(id) = types.interface_decl(&applied) {
                    supplied.push((id, checker.interface_methods_written(&applied).into_iter().map(|m| m.name).collect()));
                }
            }
            for (id, name) in &by_shape {
                let written = TypeExpr::Declared { id: id.0, name: name.clone(), args: Vec::new() };
                if checker.check_satisfies(&ty, &written, Span::new(0, 0)).is_ok() {
                    supplied.push((*id, checker.interface_methods_written(&written).into_iter().map(|m| m.name).collect()));
                }
            }
            for (id, methods) in supplied {
                let iname = types.type_name(id);
                for m in methods {
                    let Some(body) = types.method_body(&ty, &m, None) else { continue };
                    let t = Target::method(body);
                    let Some(container) = self.ix.items.get(&t).and_then(|i| i.container.clone()) else { continue };
                    let g = match interfaces.get(&id) {
                        Some(&(decl, duck)) => self.group_for(keys, Some(decl), &iname, &m, false, duck),
                        None => self.group_for(keys, None, &iname, &m, true, false),
                    };
                    if !self.ix.groups[g].members.iter().any(|(x, _)| *x == t) {
                        self.join(g, t, container);
                    }
                }
            }
        }
    }

    fn group_for(
        &mut self,
        keys: &mut HashMap<(Option<NodeId>, String, String), usize>,
        decl: Option<NodeId>,
        interface: &str,
        method: &str,
        external: bool,
        duck: bool,
    ) -> usize {
        let key = (decl, interface.to_string(), method.to_string());
        *keys.entry(key).or_insert_with(|| {
            self.ix.groups.push(Group {
                interface: interface.to_string(),
                method: method.to_string(),
                members: Vec::new(),
                external,
                duck,
            });
            self.ix.groups.len() - 1
        })
    }

    fn join(&mut self, g: usize, t: Target, owner: String) {
        self.ix.groups[g].members.push((t, owner));
        self.ix.group_of.insert(t, g);
    }

    #[allow(clippy::too_many_arguments)]
    fn named(&mut self, t: Target, def: Span, kind: Kind, container: Option<String>, decl: Span, doc: Option<String>, is_pub: bool, encoded_key: bool) {
        let Some(name) = self.text(def).filter(|n| is_ident(n)) else { return };
        let name = name.to_string();
        self.item(t, Item { name, container, kind, def, decl, doc, is_pub, encoded_key });
    }

    fn fields(&mut self, owner: SymbolId, fields: &[rask_ast::decl::Field], container: &str) {
        let Some(SymbolKind::Struct { fields: syms }) = self.typed.symbols.get(owner).map(|s| s.kind.clone()) else { return };
        let is_pub = self.typed.symbols.get(owner).is_some_and(|s| s.is_pub);
        for f in fields {
            if let Some((_, fid)) = syms.iter().find(|(n, _)| *n == f.name) {
                let encoded = !f.attrs.iter().any(|a| a.path == ["rename"]);
                let field_pub = is_pub && !matches!(f.visibility, rask_ast::decl::FieldVisibility::Private);
                self.named(Target::sym(*fid), f.name_span, Kind::Field, Some(container.to_string()), f.name_span, f.doc.clone(), field_pub, encoded);
            }
        }
    }

    /// A named variant's fields. A positional variant's have no names, and
    /// the parser gives them none that are written.
    fn payload_fields(&mut self, variant: SymbolId, fields: &[rask_ast::decl::Field], container: &str, is_pub: bool) {
        let mut names = Vec::new();
        for (i, f) in fields.iter().enumerate() {
            names.push(f.name.clone());
            let encoded = !f.attrs.iter().any(|a| a.path == ["rename"]);
            self.named(Target::Payload(variant.0, i as u32), f.name_span, Kind::Field, Some(container.to_string()), f.name_span, f.doc.clone(), is_pub, encoded);
        }
        self.payloads.insert(variant, names);
    }

    /// The field `name` of `owner`: a struct's field symbol, or a named
    /// variant's payload field.
    fn field_of(&self, owner: SymbolId, name: &str) -> Option<Target> {
        match &self.typed.symbols.get(owner)?.kind {
            SymbolKind::Struct { fields } => fields.iter().find(|(n, _)| n == name).map(|(_, s)| Target::sym(*s)),
            SymbolKind::EnumVariant { .. } => {
                let i = self.payloads.get(&owner)?.iter().position(|n| n == name)?;
                Some(Target::Payload(owner.0, i as u32))
            }
            _ => None,
        }
    }

    fn methods(&mut self, methods: &'a [FnDecl], container: &str, block: Span) {
        for m in methods {
            self.fn_decls.insert(m.id, m);
            match &m.header {
                Some(h) if written_in(h.name, block) => {
                    self.named(Target::method(m.id), h.name, Kind::Method, Some(container.to_string()), m.span, m.doc.clone(), m.is_pub, false);
                    if m.is_pub {
                        self.public_params.extend(m.params.iter().map(|p| p.name_span));
                    }
                    self.test_fn(m, m.span);
                }
                header => {
                    self.unwritten_methods.insert(m.id);
                    if let Some(h) = header {
                        self.copies.push((m.id, h.name));
                    }
                }
            }
        }
    }

    /// Point each copied default at the default it was copied from, by the
    /// name span the copy kept. Runs once every method is an item.
    fn link_copies(&mut self) {
        let defs: HashMap<Span, Target> =
            self.ix.items.iter().filter(|(_, i)| i.kind == Kind::Method).map(|(t, i)| (i.def, *t)).collect();
        for (id, name) in std::mem::take(&mut self.copies) {
            if let Some(&t) = defs.get(&name) {
                self.copied_from.insert(id, t);
            }
        }
    }

    /// Walk a declaration's bodies, skipping the methods the user didn't write.
    fn walk(&mut self, decl: &'a Decl) {
        let methods: &'a [FnDecl] = match &decl.kind {
            DeclKind::Struct(s) => &s.methods,
            DeclKind::Enum(e) => &e.methods,
            DeclKind::Interface(i) => &i.methods,
            DeclKind::Impl(i) => &i.methods,
            _ => return visit_decl(decl, self),
        };
        for m in methods {
            if !self.unwritten_methods.contains(&m.id) {
                visit_body(&m.body, self);
            }
        }
    }

    fn test_fn(&mut self, f: &FnDecl, span: Span) {
        if f.attrs.iter().any(|a| a.path == ["test"]) {
            self.ix.test_ranges.push(span);
        }
    }

    /// Locals and parameters: their symbols are declared where the name is
    /// written.
    fn locals(&mut self) {
        let typed = self.typed;
        for s in typed.symbols.iter() {
            let kind = match s.kind {
                SymbolKind::Variable { .. } => Kind::Local,
                SymbolKind::Parameter { .. } => Kind::Parameter,
                _ => continue,
            };
            if self.text(s.span) != Some(s.name.as_str()) || !self.written(s.span) {
                continue;
            }
            let is_pub = kind == Kind::Parameter && self.public_params.contains(&s.span);
            self.named(Target::sym(s.id), s.span, kind, None, s.span, None, is_pub, false);
        }
    }

    /// Every named type written in the program, as the checker logged it.
    fn written_types(&mut self) {
        let written: Vec<(Span, WrittenType)> = self.written_types.iter().map(|(s, w)| (*s, w.clone())).collect();
        for (span, what) in written {
            if !self.sources.contains_key(&span.file_id) {
                continue;
            }
            let sid = match what {
                WrittenType::Decl(id) => self.type_symbols.get(&id).copied(),
                WrittenType::Alias(s) => Some(s),
            };
            if let Some(sid) = sid {
                self.symbol_use(span, sid, span);
            }
        }
    }

    // ---- uses ----

    fn type_symbol(&self, ty: &Type) -> Option<SymbolId> {
        let ty = ty.as_option().unwrap_or(ty);
        match ty {
            Type::Named(id) | Type::Generic { base: id, .. } => self.type_symbols.get(id).copied(),
            _ => None,
        }
    }

    fn member(&self, owner: SymbolId, name: &str) -> Option<SymbolId> {
        match &self.typed.symbols.get(owner)?.kind {
            SymbolKind::Struct { fields } => fields.iter().find(|(n, _)| n == name).map(|(_, s)| *s),
            SymbolKind::Enum { variants } => variants.iter().find(|(n, _)| n == name).map(|(_, s)| *s),
            _ => None,
        }
    }

    fn callee(&mut self, call: &Expr) -> Option<(Target, Option<NodeId>)> {
        match self.typed.call_targets.get(&call.id)? {
            Callee::Free(s) => {
                let decl = match &self.typed.symbols.get(*s)?.kind {
                    SymbolKind::Function { decl, .. } => Some(*decl),
                    _ => None,
                };
                Some((Target::sym(*s), decl))
            }
            Callee::Method { recv, method, body, .. } => {
                if let Some(b) = body {
                    if let Some(&t) = self.copied_from.get(b) {
                        let decl = match t {
                            Target::Method(id) => Some(NodeId(id)),
                            _ => None,
                        };
                        return Some((t, decl));
                    }
                    let t = Target::method(*b);
                    let typed = self.typed;
                    self.external_name(t, || {
                        let head = match recv.as_option().unwrap_or(recv) {
                            Type::Named(id) | Type::Generic { base: id, .. } => typed.types.type_name(*id),
                            other => typed.types.display_type(other),
                        };
                        Some(format!("{head}.{method}"))
                    });
                    return Some((t, Some(*b)));
                }
                // A call on a type parameter or an `any` box names the
                // interface's declaration.
                let iface = self.typed.interface_calls.get(&call.id)?;
                let t = *self.interface_methods.get(&(*iface, method.clone()))?;
                let decl = match t {
                    Target::Method(id) => Some(NodeId(id)),
                    _ => None,
                };
                Some((t, decl))
            }
        }
    }

    fn labels(&mut self, decl: Option<NodeId>, args: &[CallArg]) {
        let Some(f) = decl.and_then(|d| self.fn_decls.get(&d).copied()) else { return };
        for a in args {
            let Some(name) = &a.name else { continue };
            let Some(p) = f.params.iter().find(|p| &p.name == name) else { continue };
            let param = self.ix.items.iter().find(|(_, i)| i.kind == Kind::Parameter && i.def == p.name_span).map(|(t, _)| *t);
            if let Some(t) = param {
                self.use_at(a.name_span, t, a.name_span);
            }
        }
    }

    fn pattern(&mut self, p: &Pattern) {
        match &p.kind {
            PatternKind::Constructor { name_span, fields, .. } => {
                let owner = self.pattern_owner(p);
                if let Some(o) = owner {
                    self.symbol_use(*name_span, o, p.span);
                }
                for f in fields {
                    self.pattern(f);
                }
            }
            PatternKind::Struct { name_span, fields, .. } => {
                let owner = self.pattern_owner(p);
                if let Some(o) = owner {
                    self.owner_use(*name_span, o, p.span);
                    for (name, at, _) in fields {
                        if let Some(f) = self.field_of(o, name) {
                            self.use_at(*at, f, *at);
                        }
                    }
                }
                for (_, _, sub) in fields {
                    self.pattern(sub);
                }
            }
            PatternKind::Tuple(ps) | PatternKind::Or(ps) => {
                for sub in ps {
                    self.pattern(sub);
                }
            }
            PatternKind::Wildcard | PatternKind::Ident(_) | PatternKind::Literal(_) | PatternKind::Range { .. } | PatternKind::TypePat { .. } => {}
        }
    }

    /// A use of a struct or variant where `Enum.Variant` may be written as a
    /// whole: the enum and the variant each get their own part.
    fn owner_use(&mut self, span: Span, owner: SymbolId, whole: Span) {
        let enum_id = match self.typed.symbols.get(owner).map(|s| &s.kind) {
            Some(SymbolKind::EnumVariant { enum_id }) => Some(*enum_id),
            _ => None,
        };
        if let (Some(e), Some(text)) = (enum_id, self.text(span)) {
            if let Some(dot) = text.rfind('.') {
                let head = Span { end: span.start + dot, ..span };
                let tail = Span { start: span.start + dot + 1, ..span };
                if !text[..dot].contains('.') {
                    self.symbol_use(head, e, whole);
                }
                self.symbol_use(tail, owner, whole);
                return;
            }
            // The span holds the variant alone; the enum may be written just
            // before it, `Shape.` in front of `Circle`.
            let enum_name = self.typed.symbols.get(e).map(|s| s.name.clone()).unwrap_or_default();
            let head_start = span.start.checked_sub(enum_name.len() + 1);
            if let Some(start) = head_start {
                let head = Span { start, end: span.start - 1, ..span };
                if self.text(Span { end: span.start, ..head }).is_some_and(|t| t == format!("{enum_name}.")) {
                    let before = self.sources.get(&span.file_id).and_then(|src| src[..start].chars().next_back());
                    if !before.is_some_and(|c| c == '.' || c == '_' || c.is_alphanumeric()) {
                        self.symbol_use(head, e, whole);
                    }
                }
            }
        }
        self.symbol_use(span, owner, whole);
    }

    /// The struct or variant a `Name(…)` pattern names: a variant from the
    /// checker's pattern targets, a struct from its written-type log.
    fn pattern_owner(&self, p: &Pattern) -> Option<SymbolId> {
        if let Some(PatternTarget::Variant { enum_id, variant }) = self.typed.pattern_targets.get(&p.id) {
            let e = self.type_symbols.get(enum_id)?;
            return self.member(*e, variant);
        }
        let name_span = match &p.kind {
            PatternKind::Struct { name_span, .. } | PatternKind::Constructor { name_span, .. } => *name_span,
            _ => return None,
        };
        match self.written_types.get(&name_span)? {
            WrittenType::Decl(id) => self.type_symbols.get(id).copied(),
            WrittenType::Alias(_) => None,
        }
    }

    fn decl_extras(&mut self, decl: &'a Decl) {
        // Field defaults and parameter defaults are expressions outside the
        // bodies `visit_decl` walks.
        let mut defaults: Vec<&'a Expr> = Vec::new();
        let fns: Vec<&'a FnDecl> = match &decl.kind {
            DeclKind::Fn(f) => vec![f],
            DeclKind::Struct(s) => {
                defaults.extend(s.fields.iter().filter_map(|f| f.default.as_ref()));
                s.methods.iter().collect()
            }
            DeclKind::Enum(e) => e.methods.iter().collect(),
            DeclKind::Impl(i) => i.methods.iter().collect(),
            DeclKind::Interface(i) => i.methods.iter().collect(),
            _ => Vec::new(),
        };
        for f in fns.into_iter().filter(|f| !self.unwritten_methods.contains(&f.id)) {
            defaults.extend(f.params.iter().filter_map(|p| p.default.as_ref()));
        }
        for e in defaults {
            rask_ast::visit::visit_expr(e, self);
        }
    }
}

impl<'a> Visit<'a> for Builder<'a> {
    fn expr(&mut self, e: &'a Expr) -> bool {
        match &e.kind {
            ExprKind::Ident(_) => {
                if let Some(&s) = self.typed.resolutions.get(&e.id) {
                    // `lexer.helper` read as a value is rewritten to a bare
                    // `helper` spanning both parts; the name is the tail.
                    let span = match self.text(e.span).and_then(|t| t.rfind('.')) {
                        Some(dot) => Span::with_file(e.span.start + dot + 1, e.span.end, e.span.file_id),
                        None => e.span,
                    };
                    self.symbol_use(span, s, e.span);
                }
            }
            ExprKind::GenericName { name_span, .. } => {
                if let Some(&s) = self.typed.resolutions.get(&e.id) {
                    self.symbol_use(*name_span, s, e.span);
                }
            }
            ExprKind::Field { object, field, field_span, .. } => {
                let target = self.typed.resolutions.get(&e.id).copied().or_else(|| {
                    let owner = match self.typed.resolutions.get(&object.id) {
                        Some(&o) if matches!(self.typed.symbols.get(o).map(|s| &s.kind), Some(SymbolKind::Enum { .. })) => Some(o),
                        _ => self.typed.node_types.get(&object.id).and_then(|t| self.type_symbol(t)),
                    }?;
                    self.member(owner, field)
                });
                if let Some(s) = target {
                    self.symbol_use(*field_span, s, e.span);
                }
            }
            ExprKind::OptionalField { object, field, field_span } => {
                let owner = self.typed.node_types.get(&object.id).and_then(|t| self.type_symbol(t));
                if let Some(s) = owner.and_then(|o| self.member(o, field)) {
                    self.symbol_use(*field_span, s, e.span);
                }
            }
            ExprKind::MethodCall { method_span, args, .. } => {
                if let Some((t, decl)) = self.callee(e) {
                    if matches!(t, Target::Method(_)) {
                        self.use_at(*method_span, t, e.span);
                    }
                    self.labels(decl, args);
                }
            }
            ExprKind::Call { args, .. } => {
                if let Some((_, decl)) = self.callee(e) {
                    self.labels(decl, args);
                }
            }
            ExprKind::StructLit { name, name_span, fields, .. } => {
                // `Shape.Circle(radius: 2)` resolves to the enum; the variant
                // is the name's last part.
                let owner = self.typed.resolutions.get(&e.id).copied().and_then(|s| {
                    match self.typed.symbols.get(s).map(|x| &x.kind) {
                        Some(SymbolKind::Enum { .. }) => self.member(s, name.rsplit('.').next()?),
                        _ => Some(s),
                    }
                });
                if let Some(o) = owner {
                    self.owner_use(*name_span, o, e.span);
                    for f in fields {
                        if let Some(t) = self.field_of(o, &f.name) {
                            self.use_at(f.name_span, t, f.name_span);
                        }
                    }
                }
            }
            ExprKind::Match { arms, .. } => {
                for arm in arms {
                    self.pattern(&arm.pattern);
                }
            }
            ExprKind::IfLet { pattern, .. } | ExprKind::IsPattern { pattern, .. } => self.pattern(pattern),
            _ => {}
        }
        true
    }

    fn stmt(&mut self, s: &'a Stmt) -> bool {
        if let StmtKind::WhileLet { pattern, .. } | StmtKind::LetPattern { pattern, .. } = &s.kind {
            self.pattern(pattern);
        }
        true
    }
}

/// A method's name is written in its block: a copied default keeps the
/// interface's span, a generated method has none.
pub fn written_in(name: Span, block: Span) -> bool {
    name.file_id == block.file_id && block.start <= name.start && name.end <= block.end
}

pub fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_alphabetic() || c == '_') && chars.all(|c| c.is_alphanumeric() || c == '_')
}
