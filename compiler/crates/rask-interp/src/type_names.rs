// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Written type names made unique for this interpreter.
//!
//! Workaround, until the playground runs the C runtime on wasm and this
//! interpreter goes (#2344). It keys structs, enums, methods and printed
//! values by the name the source wrote, so a program `ParseError` and the
//! stdlib's would be one type to it. The compiler's backends read the
//! checker's types by declaration and need none of this; only this
//! interpreter's copy of the program is rewritten.

use std::collections::HashMap;

use rask_ast::decl::Decl;
use rask_ast::expr::{Expr, ExprKind, Pattern, PatternKind};
use rask_ast::rewrite::{rewrite_decl, rewrite_decls, Rewrite};
use rask_ast::ty::TypeExpr;
use rask_ast::NodeId;
use rask_check::{TypeTable, TypedProgram};
use rask_types::{PatternTarget, Type};

/// Rewrite `decls` (the program's, with what the checker derived) so that
/// every type is written as the name it goes by in the checker's table:
///
/// - a program type sharing a stdlib type's name says its symbol
///   (`ParseError#57`), and the bare name stays the stdlib's (#1333);
/// - `is json.JsonError` drops the module, which said the stdlib's type was
///   meant (#1470);
/// - a transparent alias is written as its target (#1316);
/// - a program `any Writer` shadowing the stdlib's says the interface's
///   symbol (#1426).
pub fn name_types_apart(decls: &mut [Decl], typed: &TypedProgram) {
    let types = &typed.types;
    rename_types(decls, &types.shadowing_symbols(), typed);
    rewrite_decls(decls, &mut ModuleTypePatterns(types));
    for decl in decls.iter_mut() {
        rewrite_decl(decl, &mut Aliases(types, decl.span));
    }
    rewrite_decls(decls, &mut AnySymbols(types));
}

/// Give each type in `map` its symbol, in its declaration and everywhere the
/// program names it. The stdlib's own declarations, and what the checker
/// derived for a stdlib type, keep the stdlib's names.
///
/// `rask_ast::qualify` renames every bare name in a pattern, which is wrong
/// here: a bare `ParseError` in a pattern is just as often `AppError`'s
/// variant of that name. Only the ones the checker read as a type test are
/// the type (`type_test_patterns`); a bare constructor pattern is always a
/// variant. A dotted one is the program's type only when the checker found
/// the program's enum there: `io.IoError.BrokenPipe` arrives with its module
/// dropped, as `IoError.BrokenPipe`, and still names the stdlib's (#2298).
fn rename_types(decls: &mut [Decl], map: &HashMap<String, String>, typed: &TypedProgram) {
    if map.is_empty() {
        return;
    }
    let type_tests = &typed.type_test_patterns;

    struct Types<'a> {
        map: &'a HashMap<String, String>,
        type_tests: &'a HashMap<NodeId, String>,
        typed: &'a TypedProgram,
        locals: std::collections::HashSet<String>,
    }

    impl Rewrite for Types<'_> {
        fn ty(&mut self, t: &mut TypeExpr) {
            t.rename(&|name| self.map.get(name).cloned());
        }

        fn expr(&mut self, e: &mut Expr) {
            // A default argument the stdlib wrote, copied into the call: its
            // `MemoryOrder` is the stdlib's, as the checker read it.
            if rask_stdlib::is_stdlib_span(e.span) {
                return;
            }
            match &mut e.kind {
                ExprKind::Ident(name) | ExprKind::GenericName { name, .. } => {
                    if !self.locals.contains(name.as_str()) {
                        if let Some(to) = self.map.get(name.as_str()) {
                            *name = to.clone();
                        }
                    }
                }
                ExprKind::StructLit { name, .. } => {
                    rask_ast::qualify::rename_path_head(name, |n| self.map.get(n).cloned())
                }
                _ => {}
            }
        }

        fn pattern(&mut self, p: &mut Pattern) {
            // A bare name the checker read as a type test names the type; in
            // the stdlib's own bodies it names the stdlib's.
            if let PatternKind::Ident(name) = &mut p.kind {
                if !name.contains('.') {
                    if self.type_tests.contains_key(&p.id) && !rask_stdlib::is_stdlib_span(p.span) {
                        if let Some(to) = self.map.get(name.as_str()) {
                            *name = to.clone();
                        }
                    }
                    return;
                }
            }
            // `ParseError.Plain` and `ParseError { .. }` name the type.
            let name = match &mut p.kind {
                PatternKind::Ident(name) | PatternKind::Constructor { name, .. } if name.contains('.') => name,
                PatternKind::Struct { name, .. } => name,
                _ => return,
            };
            if let Some(PatternTarget::Variant { enum_id, .. }) = self.typed.pattern_targets.get(&p.id) {
                if self.typed.types.declared_by_stdlib(*enum_id) {
                    return;
                }
            }
            rask_ast::qualify::rename_path_head(name, |n| self.map.get(n).cloned());
        }
    }

    for decl in decls.iter_mut() {
        if rask_stdlib::is_stdlib_span(decl.span) {
            continue;
        }
        // A bare type test reads as a binding to a syntactic walk; it isn't one.
        let mut locals = rask_ast::qualify::names_bound_in(decl);
        locals.retain(|n| !type_tests.values().any(|t| t == n));
        rewrite_decl(decl, &mut Types { map, type_tests, typed, locals });
        rask_ast::qualify::rename_declaration(decl, map);
    }
}

struct ModuleTypePatterns<'a>(&'a TypeTable);

impl Rewrite for ModuleTypePatterns<'_> {
    fn pattern(&mut self, p: &mut Pattern) {
        let PatternKind::TypePat { ty: TypeExpr::Named { path, .. }, .. } = &mut p.kind else {
            return;
        };
        if path.len() > 1 && self.0.module_named(&path[0]).is_some() {
            path.remove(0);
        }
    }
}

/// A declaration's types, read in the package of the file it sits in.
struct Aliases<'a>(&'a TypeTable, rask_ast::Span);

impl Rewrite for Aliases<'_> {
    fn ty(&mut self, t: &mut TypeExpr) {
        *t = self.0.expand_aliases_at(t, self.1);
    }
}

struct AnySymbols<'a>(&'a TypeTable);

impl Rewrite for AnySymbols<'_> {
    fn ty(&mut self, t: &mut TypeExpr) {
        let TypeExpr::Any(inner) = t else { return };
        let Some(name) = inner.name() else { return };
        let Type::InterfaceObject { decl, .. } = self.0.interface_object(&name) else { return };
        let symbol = self.0.interface_symbol(&name, decl);
        if symbol != name {
            **inner = TypeExpr::Named { path: vec![symbol], args: inner.args().to_vec(), at: rask_ast::WrittenAt::NONE };
        }
    }
}
