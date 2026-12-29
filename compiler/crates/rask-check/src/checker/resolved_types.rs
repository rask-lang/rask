// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Every binding must end up with a type.
//!
//! Inference can finish with a variable still open — nothing in scope
//! constrained it, or inference has a gap. Either way there's no type to
//! compile against, and the alternative to saying so is guessing a size, which
//! silently corrupts a float, a string or a struct rather than failing. So this
//! reports instead, naming the binding the programmer can annotate.
//!
//! Scoped to `let`/`mut` bindings in program code on purpose. That's the place
//! an annotation actually goes, so the message can show the fix; and stdlib
//! signatures carry their own open variables for generic parameters, which are
//! abstract-but-known rather than unresolved.

use rask_ast::decl::{Decl, DeclKind};
use rask_ast::stmt::{Stmt, StmtKind};
use rask_ast::expr::{Expr, ExprKind};
use rask_ast::{NodeId, Span};
use std::collections::HashMap;

use super::errors::TypeError;
use super::type_table::TypeTable;
use super::TypeChecker;
use rask_types::Type;

/// Is the open-node census switched on?
pub(crate) fn tracing_open_nodes() -> bool {
    std::env::var_os("RASK_TRACE_OPEN_NODES").is_some()
}

/// Does this type still contain an inference variable anywhere inside it?
pub(crate) fn is_open_type(ty: &Type) -> bool {
    ty.has_unsolved_var()
}

/// A type to show in the suggested annotation. The outer shape is usually
/// known — it's the inside that's open — so `Vec<?>` becomes `Vec<i64>` rather
/// than a bare placeholder, which reads as a real fix instead of a shrug.
fn suggest(ty: &Type, names: &HashMap<crate::TypeId, String>) -> Option<String> {
    let (head, args) = match ty {
        Type::Generic { base, args } => {
            let n = names.get(base)?.clone();
            (n.trim().to_string(), args)
        }
        Type::UnresolvedGeneric { name, args } => {
            (name.trim().to_string(), args)
        }
        _ => return None,
    };
    let filled = match head.as_str() {
        "Vec" => "Vec<i64>".replace("Vec", &head),
        "Map" => "Map<string, i64>".to_string(),
        _ if args.is_empty() => head.clone(),
        _ => format!("{head}<…>"),
    };
    Some(filled)
}

impl TypeChecker {
    pub(super) fn validate_resolved_binding_types(
        &mut self,
        decls: &[Decl],
        node_types: &HashMap<NodeId, Type>,
    ) {
        let names: HashMap<crate::TypeId, String> = self
            .types
            .type_names
            .iter()
            .map(|(n, i)| (*i, n.clone()))
            .collect();
        let mut found = Vec::new();
        for decl in decls {
            walk_decl(decl, node_types, &names, &self.types, &mut found);
        }
        // A binding reported here is the place to say what it is; an
        // `UnsettledInstance` at a use of it (`o.greet()`) says the same twice.
        let binding_vars: Vec<rask_types::TypeVarId> = found
            .iter()
            .filter_map(|(_, init)| init.as_ref())
            .flat_map(super::resolve::open_vars)
            .collect();
        let instances = std::mem::take(&mut self.unsettled_instance_vars);
        let dropped: Vec<Span> = instances
            .iter()
            .filter(|(_, vars)| vars.iter().any(|v| binding_vars.contains(v)))
            .map(|(span, _)| *span)
            .collect();
        if !dropped.is_empty() {
            self.errors.retain(|e| !matches!(e, TypeError::UnsettledInstance { span, .. } if dropped.contains(span)));
        }
        for (err, _) in found {
            self.errors.push(err);
        }
        // A value nothing names: an open variable that neither a binding nor
        // an instance error has accounted for gets reported at the smallest
        // expression holding it, which is where the type went missing.
        let mut covered: Vec<rask_types::TypeVarId> = binding_vars;
        covered.extend(instances.into_iter().flat_map(|(_, vars)| vars));
        let mut values = OpenValues { node_types, stdlib: self.stdlib_typed_nodes.as_ref(), found: Vec::new(), annotated: Vec::new() };
        for decl in decls {
            rask_ast::visit::visit_decl(decl, &mut values);
        }
        covered.extend(values.annotated.iter().flat_map(super::resolve::open_vars));
        let mut values = values.found;
        values.sort_by_key(|(span, _)| (span.end - span.start, span.start));
        for (span, ty) in values {
            let vars = super::resolve::open_vars(&ty);
            if vars.iter().any(|v| covered.contains(v)) {
                continue;
            }
            covered.extend(vars);
            self.errors.push(TypeError::UnresolvedType {
                name: None,
                ty: self.types.display_type(&ty),
                hint: suggest(&ty, &names),
                span,
            });
        }
        // type.temporary/TM2: nothing keeps a temporary value.
        self.check_temporaries(decls, node_types);
    }
}

/// Every program expression whose type is open with a known outer shape
/// (`Vec<?>`, `Two<string, ?>`). A bare open variable is left out: those are
/// expressions whose value nothing reads (a block ending in a statement, the
/// callee name of a call), and the census of valid programs finds only them.
struct OpenValues<'t> {
    node_types: &'t HashMap<NodeId, Type>,
    stdlib: Option<&'t std::collections::HashSet<NodeId>>,
    found: Vec<(Span, Type)>,
    /// Open types under an annotated binding. The annotation says what the
    /// value is; when inference still disagrees, or the annotation itself
    /// didn't resolve, that was reported where it went wrong.
    annotated: Vec<Type>,
}

impl<'a> rask_ast::visit::Visit<'a> for OpenValues<'_> {
    fn stmt(&mut self, stmt: &'a Stmt) -> bool {
        if let StmtKind::Let { ty: Some(_), init, .. } = &stmt.kind {
            if let Some(t) = self.node_types.get(&init.id) {
                self.annotated.push(t.clone());
            }
        }
        true
    }

    fn expr(&mut self, expr: &'a Expr) -> bool {
        if self.stdlib.is_some_and(|s| s.contains(&expr.id)) {
            return true;
        }
        if let Some(t) = self.node_types.get(&expr.id) {
            if !matches!(t, Type::Var(_))
                && t.has_unsolved_var()
                && !t.contains(&|t| matches!(t, Type::Error))
            {
                self.found.push((expr.span, t.clone()));
            }
        }
        true
    }
}

fn walk_decl(
    decl: &Decl,
    node_types: &HashMap<NodeId, Type>,
    names: &HashMap<crate::TypeId, String>,
    types: &TypeTable,
    out: &mut Vec<(TypeError, Option<Type>)>,
) {
    match &decl.kind {
        DeclKind::Fn(f) => walk_body(&f.body, node_types, names, types, out),
        DeclKind::Impl(i) => {
            for m in &i.methods {
                walk_body(&m.body, node_types, names, types, out);
            }
        }
        DeclKind::Test(t) => walk_body(&t.body, node_types, names, types, out),
        _ => {}
    }
}

fn walk_body(
    body: &[Stmt],
    node_types: &HashMap<NodeId, Type>,
    names: &HashMap<crate::TypeId, String>,
    types: &TypeTable,
    out: &mut Vec<(TypeError, Option<Type>)>,
) {
    for stmt in body {
        walk_stmt(stmt, node_types, names, types, out);
    }
}

fn walk_stmt(
    stmt: &Stmt,
    node_types: &HashMap<NodeId, Type>,
    names: &HashMap<crate::TypeId, String>,
    types: &TypeTable,
    out: &mut Vec<(TypeError, Option<Type>)>,
) {
    match &stmt.kind {
        // An annotated binding already said what it is; if inference still
        // disagrees that's a mismatch, reported elsewhere.
        // `let _ = f()` throws the value away — there's nothing to annotate and
        // nothing downstream that could care what it was.
        StmtKind::Let { name, .. } if name == "_" || name.starts_with('_') => {}
        StmtKind::Let { name, name_span, ty: None, init } => {
            if let Some(t) = node_types.get(&init.id) {
                // A type with an error in it was reported where the error is.
                if t.has_unsolved_var() && !t.contains(&|t| matches!(t, Type::Error)) {
                    out.push((
                        TypeError::UnresolvedType {
                            name: Some(name.clone()),
                            ty: types.display_type(t),
                            hint: suggest(t, names),
                            span: *name_span,
                        },
                        Some(t.clone()),
                    ));
                }
            }
            walk_expr(init, node_types, names, types, out);
        }
        StmtKind::Let { init, .. } => walk_expr(init, node_types, names, types, out),
        StmtKind::Expr(e) | StmtKind::ComptimeIf(e) | StmtKind::Return(Some(e)) => walk_expr(e, node_types, names, types, out),
        StmtKind::While { body, .. }
        | StmtKind::WhileLet { body, .. }
        | StmtKind::Loop { body, .. }
        | StmtKind::For { body, .. }
        | StmtKind::Comptime(body) => walk_body(body, node_types, names, types, out),
        StmtKind::Ensure { body, else_handler } => {
            walk_body(body, node_types, names, types, out);
            if let Some((_, handler)) = else_handler {
                walk_body(handler, node_types, names, types, out);
            }
        }
        _ => {}
    }
}

/// Recurse into the block-bearing expressions, so a binding inside an `if` or a
/// loop body is checked too.
fn walk_expr(
    expr: &Expr,
    node_types: &HashMap<NodeId, Type>,
    names: &HashMap<crate::TypeId, String>,
    types: &TypeTable,
    out: &mut Vec<(TypeError, Option<Type>)>,
) {
    match &expr.kind {
        ExprKind::Block(body) | ExprKind::Loop { body, .. } => {
            walk_body(body, node_types, names, types, out)
        }
        ExprKind::If { then_branch, else_branch, .. } => {
            walk_expr(then_branch, node_types, names, types, out);
            if let Some(e) = else_branch {
                walk_expr(e, node_types, names, types, out);
            }
        }
        _ => {}
    }
}
