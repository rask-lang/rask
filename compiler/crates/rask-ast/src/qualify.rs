// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Renaming declarations and every reference to them.
//!
//! Two passes give a declaration a new name: a dependency's names carry the
//! package they came from (`rask-compiler`'s `package_scope`), and a stdlib
//! module's private helpers carry the module (`rask-stdlib`'s stubs). Both
//! merge declarations into one flat namespace, so both need the same rename:
//! the declaration, the references to it, and not a local that happens to
//! share its spelling.

use std::collections::{HashMap, HashSet};

use crate::decl::{Decl, DeclKind};
use crate::expr::{Expr, ExprKind, Pattern, PatternKind};
use crate::rewrite::{self, Rewrite};

/// Rename every declaration in `map` and every reference to it in `decls`.
pub fn qualify_in_place(decls: &mut [Decl], map: &HashMap<String, String>) {
    if map.is_empty() {
        return;
    }
    let constants: HashSet<String> = constant_names(decls).filter_map(|n| map.get(&n).cloned()).collect();
    let _ = rewrite_references(decls, map, &constants);
    for decl in decls.iter_mut() {
        rename_declaration(decl, map);
    }
}

/// Point every reference to a name in `map` at its new name, leaving the
/// declarations themselves alone.
///
/// A local can share a spelling with a function or const (both are
/// snake_case), and renaming the reference would point it at a declaration
/// instead of at the binding. The set of bound names is collected per
/// declaration and not per block, so a name bound anywhere in a body is left
/// alone throughout it: erring that way leaves a reference that resolve
/// reports, where erring the other way silently reads a local as a function.
///
/// `constants` holds the new names that are constants. A bare capitalised
/// name in a pattern is renamed only when it names one of those: the same
/// spelling can be a variant of the scrutinee (`Circle` in
/// `enum Shape { Circle(Circle) }`), and only the checker knows the
/// scrutinee. The constructor form `Circle(c)` is the same case, with the
/// same answer: a head spelled like a variant of one of `decls`' enums keeps
/// its spelling and carries the renamed struct beside it (`as_type`).
///
/// Returns the names of `map` that were found and rewritten: the program's
/// uses of them, by the name it wrote.
#[must_use]
pub fn rewrite_references(
    decls: &mut [Decl],
    map: &HashMap<String, String>,
    constants: &HashSet<String>,
) -> HashSet<String> {
    let mut used: HashSet<String> = HashSet::new();
    if map.is_empty() {
        return used;
    }
    let variants: HashSet<String> = decls
        .iter()
        .filter_map(|d| match &d.kind {
            DeclKind::Enum(e) => Some(e.variants.iter().map(|v| v.name.clone())),
            _ => None,
        })
        .flatten()
        .collect();
    for decl in decls.iter_mut() {
        let shadowed = names_bound_in(decl);
        let mut r = Qualifier { map, shadowed: &shadowed, constants, variants: &variants, used: &mut used };
        rewrite::rewrite_decl(decl, &mut r);
    }
    used
}

/// The names of the module constants in `decls`.
pub fn constant_names(decls: &[Decl]) -> impl Iterator<Item = String> + '_ {
    decls.iter().filter_map(|d| match &d.kind {
        DeclKind::Const(c) => Some(c.name.clone()),
        _ => None,
    })
}

struct Qualifier<'a> {
    map: &'a HashMap<String, String>,
    shadowed: &'a HashSet<String>,
    constants: &'a HashSet<String>,
    /// Variant names of the enums being rewritten.
    variants: &'a HashSet<String>,
    used: &'a mut HashSet<String>,
}

impl Qualifier<'_> {
    /// The new name for one that names a declaration here and isn't a local.
    fn lookup(&mut self, name: &str) -> Option<String> {
        if self.shadowed.contains(name) {
            return None;
        }
        self.renamed(name)
    }

    /// The new name for `name`, with no shadow check, noting the use.
    fn renamed(&mut self, name: &str) -> Option<String> {
        let q = self.map.get(name)?;
        self.used.insert(name.to_string());
        Some(q.clone())
    }
}

impl Rewrite for Qualifier<'_> {
    fn ty(&mut self, t: &mut crate::ty::TypeExpr) {
        // A type can never name a local, so the shadow set doesn't apply.
        let mut found: Vec<String> = Vec::new();
        t.walk_paths(&mut |path| {
            if let [n] = path {
                if self.map.contains_key(n) {
                    found.push(n.clone());
                }
            }
        });
        self.used.extend(found);
        t.rename(&|name| self.map.get(name).cloned());
    }

    fn expr(&mut self, e: &mut Expr) {
        match &mut e.kind {
            ExprKind::Ident(name) | ExprKind::GenericName { name, .. } => {
                if let Some(q) = self.lookup(name) {
                    *name = q;
                }
            }
            // A type name, so no shadow check.
            ExprKind::StructLit { name, .. } => rename_path_head(name, |n| self.renamed(n)),
            // `using pool { … }` names a declaration the same way a call does.
            ExprKind::UsingBlock { name, .. } => {
                if let Some(q) = self.lookup(name) {
                    *name = q;
                }
            }
            _ => {}
        }
    }

    fn pattern(&mut self, p: &mut Pattern) {
        // `Colour.Red` in a pattern is the enum's name and the variant's; only
        // the enum is a declaration. A fieldless `Colour.Red` parses as an
        // identifier pattern, dot included. A bare capitalised name binds
        // nothing: it's a variant of the scrutinee, a type, or a constant
        // (type.enums/PM9), and is renamed only as a constant. A lowercase
        // name binds and is never a reference.
        let name = match &mut p.kind {
            PatternKind::Constructor { name, as_type, .. } if self.variants.contains(name.as_str()) => {
                *as_type = self.renamed(name);
                return;
            }
            PatternKind::Constructor { name, .. } | PatternKind::Struct { name, .. } => name,
            PatternKind::Ident(name) if name.contains('.') => name,
            PatternKind::Ident(name) if !crate::expr::pattern_name_binds(name) => {
                // Check before `lookup`, which counts the name as a use.
                let is_constant = !self.shadowed.contains(name.as_str())
                    && self.map.get(name.as_str()).is_some_and(|q| self.constants.contains(q));
                if is_constant {
                    if let Some(q) = self.lookup(name) {
                        *name = q;
                    }
                }
                return;
            }
            PatternKind::Wildcard
            | PatternKind::Ident(_)
            | PatternKind::Literal(_)
            | PatternKind::Tuple(_)
            | PatternKind::Or(_)
            | PatternKind::Range { .. }
            | PatternKind::TypePat { .. } => return,
        };
        rename_path_head(name, |n| self.renamed(n));
    }
}

/// Rename the declaration a dotted name starts with.
///
/// `Shape`, `Shape.Circle` in a pattern, `Shape.Circle { r: 1 }` as a
/// literal: the first segment is the declaration and the rest are its
/// members, which keep their names.
pub fn rename_path_head(name: &mut String, mut new_name: impl FnMut(&str) -> Option<String>) {
    let (head, tail) = match name.split_once('.') {
        Some((head, tail)) => (head, Some(tail)),
        None => (name.as_str(), None),
    };
    if let Some(to) = new_name(head) {
        *name = match tail {
            Some(tail) => format!("{to}.{tail}"),
            None => to,
        };
    }
}

///
/// A renamed extern keeps the symbol C knows it by in `@c_name`: the new name
/// is Rask's, the linker still wants the old one.
pub fn rename_declaration(decl: &mut Decl, map: &HashMap<String, String>) {
    if let DeclKind::Extern(e) = &mut decl.kind {
        let Some(q) = map.get(&e.name) else { return };
        if crate::attr::c_name(&e.attrs).is_none() {
            e.attrs.push(c_name_attr(&e.name));
        }
        e.name = q.clone();
        return;
    }
    let Some(name) = decl.name_mut() else { return };
    if let Some(q) = map.get(name.as_str()) {
        *name = q.clone();
    }
}

/// `@c_name("name")`.
fn c_name_attr(name: &str) -> crate::attr::Attr {
    let spelling = Expr { id: crate::NodeId::DUMMY, kind: ExprKind::String(name.to_string()), span: crate::Span::new(0, 0) };
    let arg = crate::attr::AttrArg { label: None, value: crate::attr::AttrValue::Expr(spelling) };
    crate::attr::Attr::synthetic("c_name", Some(vec![arg]))
}

/// Every name a declaration's bodies bind, anywhere inside them.
pub fn names_bound_in(decl: &Decl) -> HashSet<String> {
    let mut out: HashSet<String> = HashSet::new();
    let params_of = |f: &crate::decl::FnDecl, out: &mut HashSet<String>| {
        for p in &f.params {
            out.insert(p.name.clone());
        }
    };
    match &decl.kind {
        DeclKind::Fn(f) => params_of(f, &mut out),
        DeclKind::Struct(s) => s.methods.iter().for_each(|m| params_of(m, &mut out)),
        DeclKind::Enum(e) => e.methods.iter().for_each(|m| params_of(m, &mut out)),
        DeclKind::Interface(t) => t.methods.iter().for_each(|m| params_of(m, &mut out)),
        DeclKind::Impl(i) => i.methods.iter().for_each(|m| params_of(m, &mut out)),
        _ => {}
    }
    crate::visit::walk_decl(decl, &mut |e| match &e.kind {
        ExprKind::Closure { params, .. } => {
            for p in params {
                out.insert(p.name.clone());
            }
        }
        ExprKind::WithAs { bindings, .. } => {
            for b in bindings {
                out.insert(b.name.clone());
            }
        }
        ExprKind::Catch { clause, .. } => {
            out.insert(clause.binder.clone());
        }
        ExprKind::IfLet { pattern, else_binding, .. } => {
            out.extend(pattern.bound_names().into_iter().map(str::to_string));
            if let Some(b) = else_binding {
                out.insert(b.clone());
            }
        }
        ExprKind::IsPattern { pattern, .. } => {
            out.extend(pattern.bound_names().into_iter().map(str::to_string));
        }
        ExprKind::Match { arms, .. } => {
            for arm in arms {
                out.extend(arm.pattern.bound_names().into_iter().map(str::to_string));
            }
        }
        _ => {}
    });
    bound_by_statements(decl, &mut out);
    out
}

fn bound_by_statements(decl: &Decl, out: &mut HashSet<String>) {
    fn body(stmts: &[crate::stmt::Stmt], out: &mut HashSet<String>) {
        use crate::stmt::{ForBinding, StmtKind, TuplePat};
        fn tuple(pats: &[TuplePat], out: &mut HashSet<String>) {
            for p in pats {
                match p {
                    TuplePat::Name(n) => {
                        out.insert(n.clone());
                    }
                    TuplePat::Wildcard => {}
                    TuplePat::Nested(inner) => tuple(inner, out),
                }
            }
        }
        for stmt in stmts {
            match &stmt.kind {
                StmtKind::Let { name, .. } | StmtKind::Mut { name, .. } => {
                    out.insert(name.clone());
                }
                StmtKind::LetTuple { patterns, .. } | StmtKind::MutTuple { patterns, .. } => {
                    tuple(patterns, out)
                }
                StmtKind::LetPattern { pattern, .. } => {
                    out.extend(pattern.bound_names().into_iter().map(str::to_string))
                }
                StmtKind::While { body: b, .. } | StmtKind::Loop { body: b, .. } => body(b, out),
                StmtKind::WhileLet { pattern, body: b, .. } => {
                    out.extend(pattern.bound_names().into_iter().map(str::to_string));
                    body(b, out);
                }
                StmtKind::For { binding, body: b, .. }
                | StmtKind::ComptimeFor { binding, body: b, .. } => {
                    match binding {
                        ForBinding::Single(n) => {
                            out.insert(n.clone());
                        }
                        ForBinding::Tuple(ns) => out.extend(ns.iter().cloned()),
                    }
                    body(b, out);
                }
                StmtKind::Comptime(b) => body(b, out),
                StmtKind::Ensure { body: b, catch_handler } => {
                    body(b, out);
                    if let Some((param, handler)) = catch_handler {
                        out.insert(param.clone());
                        body(handler, out);
                    }
                }
                StmtKind::Expr(_)
                | StmtKind::ComptimeIf(_)
                | StmtKind::NamedArg { .. }
                | StmtKind::Assign { .. }
                | StmtKind::Return(_)
                | StmtKind::Break { .. }
                | StmtKind::Continue(_)
                | StmtKind::Discard { .. } => {}
            }
        }
    }
    match &decl.kind {
        DeclKind::Fn(f) => body(&f.body, out),
        DeclKind::Struct(s) => s.methods.iter().for_each(|m| body(&m.body, out)),
        DeclKind::Enum(e) => e.methods.iter().for_each(|m| body(&m.body, out)),
        DeclKind::Interface(t) => t.methods.iter().for_each(|m| body(&m.body, out)),
        DeclKind::Impl(i) => i.methods.iter().for_each(|m| body(&m.body, out)),
        DeclKind::Test(t) => body(&t.body, out),
        DeclKind::Benchmark(b) => body(&b.body, out),
        _ => {}
    }
}
