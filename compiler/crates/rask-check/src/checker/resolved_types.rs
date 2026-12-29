// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Every binding and every value must end up with a type.
//!
//! Inference can finish with a variable still open — nothing in scope
//! constrained it, or inference has a gap. Either way there's no type to
//! compile against, and the alternative to saying so is guessing a size, which
//! silently corrupts a float, a string or a struct rather than failing. So this
//! reports instead: at the unannotated `let`/`mut` the value went into, since
//! that's where an annotation goes, or, for a value nothing names
//! (`Vec.new().len()`), at the expression where it first appears (#2569).
//!
//! Program code only: stdlib signatures carry their own open variables for
//! generic parameters, which are abstract-but-known rather than unresolved.

use rask_ast::decl::Decl;
use rask_ast::stmt::{Stmt, StmtKind};
use rask_ast::expr::Expr;
use rask_ast::{NodeId, Span};
use std::collections::HashMap;

use super::errors::TypeError;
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
        let mut open = OpenTypes {
            node_types,
            stdlib: self.stdlib_typed_nodes.as_ref(),
            bindings: Vec::new(),
            values: Vec::new(),
            stmts: Vec::new(),
        };
        for decl in decls {
            rask_ast::visit::visit_decl(decl, &mut open);
        }

        // An open type in a statement that already has an error is almost
        // always that error's fallout: a call to a missing method leaves its
        // receiver `Vec<_>`, an unknown annotation leaves the value it covers
        // open. Saying "couldn't work out the type" next to it adds nothing,
        // and so do later uses of the same variable.
        use rask_diagnostics::ToDiagnostic;
        let error_spans: Vec<Span> = self
            .errors
            .iter()
            .filter_map(|e| e.to_diagnostic().primary_span())
            .collect();
        let stmts = std::mem::take(&mut open.stmts);
        let after_error = |span: Span| -> bool {
            stmts
                .iter()
                .filter(|s| s.start <= span.start && span.end <= s.end)
                .min_by_key(|s| s.end - s.start)
                .is_some_and(|s| error_spans.iter().any(|e| s.start <= e.start && e.end <= s.end))
        };
        let mut covered: Vec<rask_types::TypeVarId> = Vec::new();
        let mut bindings = Vec::new();
        for (name, span, ty) in open.bindings {
            if after_error(span) {
                covered.extend(super::resolve::open_vars(&ty));
            } else {
                bindings.push((name, span, ty));
            }
        }
        let mut values = Vec::new();
        for (span, ty) in open.values {
            if after_error(span) {
                covered.extend(super::resolve::open_vars(&ty));
            } else {
                values.push((span, ty));
            }
        }

        // A binding reported here is the place to say what it is; an
        // `UnsettledInstance` at a use of it (`o.greet()`) says the same twice.
        let binding_vars: Vec<rask_types::TypeVarId> = bindings
            .iter()
            .flat_map(|(_, _, t)| super::resolve::open_vars(t))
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
        for (name, span, ty) in bindings {
            self.errors.push(TypeError::UnresolvedType {
                name: Some(name),
                ty: self.types.display_type(&ty),
                hint: suggest(&ty, &names),
                span,
            });
        }

        // A value nothing names: an open variable that neither a binding nor
        // an instance error has accounted for gets reported once, at the first
        // expression in the source to finish with it open (the innermost of
        // the first use), which is where the type went missing.
        covered.extend(binding_vars);
        covered.extend(instances.into_iter().flat_map(|(_, vars)| vars));
        values.sort_by_key(|(span, _)| (span.end, span.end - span.start));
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

/// Is this type open with nothing broken inside it? A type with an error in it
/// was reported where the error is.
fn open_and_whole(t: &Type) -> bool {
    t.has_unsolved_var() && !t.contains(&|t| matches!(t, Type::Error))
}

/// Everything in program code whose type is still open.
struct OpenTypes<'t> {
    node_types: &'t HashMap<NodeId, Type>,
    stdlib: Option<&'t std::collections::HashSet<NodeId>>,
    /// Unannotated `let`/`mut` bindings, anywhere: function bodies, closures,
    /// match arms. That's where an annotation goes, so the message can show it.
    bindings: Vec<(String, Span, Type)>,
    /// Expressions open with a known outer shape (`Vec<_>`, `Two<string, _>`).
    /// A bare open variable is left out: those are expressions whose value
    /// nothing reads (a block ending in a statement, the callee name of a
    /// call), and the census of valid programs finds only them.
    values: Vec<(Span, Type)>,
    /// Every statement's span, to tell which statement a report belongs to.
    stmts: Vec<Span>,
}

impl<'a> rask_ast::visit::Visit<'a> for OpenTypes<'_> {
    fn stmt(&mut self, stmt: &'a Stmt) -> bool {
        self.stmts.push(stmt.span);
        match &stmt.kind {
            // `let _ = f()` throws the value away: nothing to annotate, and
            // the value itself is still checked below.
            StmtKind::Let { name, name_span, ty: None, init }
            | StmtKind::Mut { name, name_span, ty: None, init }
                if !name.starts_with('_') =>
            {
                if let Some(t) = self.node_types.get(&init.id).filter(|t| open_and_whole(t)) {
                    self.bindings.push((name.clone(), *name_span, t.clone()));
                }
            }
            _ => {}
        }
        true
    }

    fn expr(&mut self, expr: &'a Expr) -> bool {
        if self.stdlib.is_some_and(|s| s.contains(&expr.id)) {
            return true;
        }
        if let Some(t) = self.node_types.get(&expr.id) {
            if !matches!(t, Type::Var(_)) && open_and_whole(t) {
                self.values.push((expr.span, t.clone()));
            }
        }
        true
    }
}
