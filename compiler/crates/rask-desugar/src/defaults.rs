// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Struct field defaults (FD2): a struct literal that leaves a field out gets
//! the field's declared default.
//!
//! Default *arguments* aren't filled here. Which function a call reaches is
//! the resolver's answer, and this pass runs before it, so it could only go by
//! the callee's name: a closure bound to a function's name got the function's
//! defaults, and a program declaring any `shrink` took the default away from
//! `Vec.shrink()` (#1312). The checker places a call's arguments where it
//! resolves the call (`place_free_call`, `place_method_args`).

use std::collections::{HashMap, HashSet};
use rask_ast::decl::{Decl, DeclKind, FnDecl};
use rask_ast::expr::{Expr, ExprKind, FieldInit};
use rask_ast::stmt::{Stmt, StmtKind};
use rask_ast::package::PackageId;
use rask_ast::NodeId;

use crate::scope::{Key, Owner, Scope};

/// Fill omitted struct-literal fields from their defaults. `stdlib` holds the
/// stdlib's declarations, whose defaults count where the program declares no
/// type of that name.
pub(crate) fn desugar_struct_defaults(decls: &mut [Decl], id_base: u32, stdlib: &[Decl], scope: &Scope) {
    let scope = scope.clone();
    let mut lookup = StructDefaults::default();
    lookup.add(&scope, stdlib);
    lookup.add(&scope, decls);
    let mut ctx = DefaultDesugarer {
        scope,
        lookup,
        from: Owner::Program(None),
        // Own band, clear of the stdlib's parsed ids and of operator
        // desugaring's. See DESUGAR_ID_BASE for why the bands must not overlap.
        next_id: id_base,
    };
    for decl in decls {
        ctx.from = Owner::Program(ctx.scope.packages.at(decl.span));
        ctx.desugar_decl(decl);
    }
}

/// Check whether an expression is a valid default (comptime-evaluable).
///
/// Accepts: literals, negated literals, enum-style paths (Type.Variant),
/// bool literals, null. Rejects everything else.
pub fn is_valid_default_expr(expr: &Expr) -> bool {
    match &expr.kind {
        // Literals
        ExprKind::Int(_, _)
        | ExprKind::Float(_, _)
        | ExprKind::String(_)
        | ExprKind::Bytes(_)
        | ExprKind::EmbedFile { .. }
        | ExprKind::StringInterp(_)
        | ExprKind::Char(_)
        | ExprKind::Bool(_)
        | ExprKind::None => true,

        // Negated literal: -1, -3.14
        ExprKind::Unary { op: rask_ast::expr::UnaryOp::Neg, operand } => {
            matches!(&operand.kind, ExprKind::Int(_, _) | ExprKind::Float(_, _))
        }

        // Enum-style path: Color.Red, FileMode.Read
        ExprKind::Field { object, .. } => {
            object.name().is_some()
        }

        // Dynamic field — not valid as a default
        ExprKind::DynamicField { .. } => false,

        // Array of valid defaults: [1, 2, 3]
        ExprKind::Array(elems) => elems.iter().all(is_valid_default_expr),

        // Tuple of valid defaults: (1, "a")
        ExprKind::Tuple(elems) => elems.iter().all(is_valid_default_expr),

        _ => false,
    }
}

#[derive(Default)]
struct StructDefaults {
    /// Struct field defaults (FD1): type -> [(field name, default expr)].
    /// Only structs with at least one defaulted field are recorded.
    struct_defaults: HashMap<Key, Vec<(String, Expr)>>,
    declared_types: HashSet<Key>,
}

impl StructDefaults {
    fn add(&mut self, scope: &Scope, decls: &[Decl]) {
        for decl in decls {
            match &decl.kind {
                DeclKind::Struct(s) => {
                    let key = scope.key(decl, &s.name);
                    self.declared_types.insert(key.clone());
                    let defaults: Vec<(String, Expr)> = s.fields.iter()
                        .filter_map(|f| f.default.as_ref().map(|d| (f.name.clone(), d.clone())))
                        .collect();
                    if !defaults.is_empty() {
                        self.struct_defaults.insert(key, defaults);
                    }
                }
                DeclKind::Enum(e) => {
                    self.declared_types.insert(scope.key(decl, &e.name));
                }
                _ => {}
            }
        }
    }
}

/// Clone an expression, assigning fresh NodeIds to avoid collisions.
fn clone_expr_with_fresh_ids(
    expr: &Expr,
    fresh_id: &mut impl FnMut() -> NodeId,
) -> Expr {
    Expr {
        id: fresh_id(),
        kind: clone_expr_kind(&expr.kind, fresh_id),
        span: expr.span,
    }
}

fn clone_expr_kind(
    kind: &ExprKind,
    fresh_id: &mut impl FnMut() -> NodeId,
) -> ExprKind {
    match kind {
        ExprKind::Int(v, suffix) => ExprKind::Int(*v, suffix.clone()),
        ExprKind::Float(v, suffix) => ExprKind::Float(*v, suffix.clone()),
        ExprKind::String(s) => ExprKind::String(s.clone()),
        ExprKind::Bytes(b) => ExprKind::Bytes(b.clone()),
        ExprKind::EmbedFile { path, contents } => ExprKind::EmbedFile { path: path.clone(), contents: contents.clone() },
        ExprKind::Char(c) => ExprKind::Char(*c),
        ExprKind::Bool(b) => ExprKind::Bool(*b),
        ExprKind::None => ExprKind::None,
        ExprKind::Ident(n) => ExprKind::Ident(n.clone()),
        ExprKind::Field { object, field, .. } => ExprKind::Field {
            object: Box::new(clone_expr_with_fresh_ids(object, fresh_id)),
            field: field.clone(),
            reflected: false, type_args: Vec::new(), field_span: rask_ast::Span::new(0, 0)
        },
        ExprKind::Unary { op, operand } => ExprKind::Unary {
            op: *op,
            operand: Box::new(clone_expr_with_fresh_ids(operand, fresh_id)),
        },
        ExprKind::Array(elems) => ExprKind::Array(
            elems.iter().map(|e| clone_expr_with_fresh_ids(e, fresh_id)).collect(),
        ),
        ExprKind::Tuple(elems) => ExprKind::Tuple(
            elems.iter().map(|e| clone_expr_with_fresh_ids(e, fresh_id)).collect(),
        ),
        // For any other expression kind in a default value, just clone as-is
        // (the validator should have rejected complex expressions)
        other => other.clone(),
    }
}

// ---- Desugaring Traversal ----

struct DefaultDesugarer<'a> {
    scope: Scope<'a>,
    lookup: StructDefaults,
    /// Whose names the code being walked means: the package of its
    /// declaration, or the stdlib for a body copied out of it.
    from: Owner,
    next_id: u32,
}

impl DefaultDesugarer<'_> {
    fn desugar_decl(&mut self, decl: &mut Decl) {
        match &mut decl.kind {
            DeclKind::Fn(f) => self.desugar_fn_body(f),
            DeclKind::Struct(s) => {
                for m in &mut s.methods { self.desugar_fn_body(m); }
            }
            DeclKind::Enum(e) => {
                for m in &mut e.methods { self.desugar_fn_body(m); }
            }
            DeclKind::Impl(i) => {
                for m in &mut i.methods { self.desugar_fn_body(m); }
            }
            DeclKind::Interface(t) => {
                for m in &mut t.methods { self.desugar_fn_body(m); }
            }
            DeclKind::Const(c) => self.desugar_expr(&mut c.init),
            DeclKind::Test(t) => {
                for s in &mut t.body { self.desugar_stmt(s); }
            }
            DeclKind::Benchmark(b) => {
                for s in &mut b.body { self.desugar_stmt(s); }
            }
            DeclKind::Import(_) | DeclKind::Export(_) | DeclKind::Extern(_)
            | DeclKind::Union(_) | DeclKind::TypeAlias(_)
            | DeclKind::CImport(_) | DeclKind::Annotation(_) => {}
        }
    }

    /// A method copied out of a stdlib interface (TD2) builds the stdlib's
    /// types, whichever program type it was copied into.
    fn desugar_fn_body(&mut self, f: &mut FnDecl) {
        let outer = self.from;
        self.from = self.scope.owner_of(f.span, self.package());
        for stmt in &mut f.body {
            self.desugar_stmt(stmt);
        }
        self.from = outer;
    }

    /// The program package the code being walked is in, if any.
    fn package(&self) -> Option<PackageId> {
        match self.from {
            Owner::Program(package) => package,
            Owner::Stdlib => None,
        }
    }

    fn desugar_stmt(&mut self, stmt: &mut Stmt) {
        match &mut stmt.kind {
            StmtKind::Expr(e) | StmtKind::ComptimeIf(e) => self.desugar_expr(e),
            StmtKind::NamedArg { name, value } => {
                self.desugar_expr(name);
                self.desugar_expr(value);
            }
            StmtKind::Mut { init, .. } | StmtKind::Let { init, .. } => self.desugar_expr(init),
            StmtKind::MutTuple { init, .. }
            | StmtKind::LetTuple { init, .. } => {
                self.desugar_expr(init);
            }
            StmtKind::LetPattern { init, else_branch, .. } => {
                self.desugar_expr(init);
                if let Some(e) = else_branch {
                    self.desugar_expr(e);
                }
            }
            StmtKind::Assign { target, value, .. } => {
                self.desugar_expr(target);
                self.desugar_expr(value);
            }
            StmtKind::Return(Some(e)) => self.desugar_expr(e),
            StmtKind::Return(None) => {}
            StmtKind::Break { value: Some(v), .. } => self.desugar_expr(v),
            StmtKind::Break { value: None, .. } | StmtKind::Continue(_) => {}
            StmtKind::While { cond, body, .. } => {
                self.desugar_expr(cond);
                for s in body { self.desugar_stmt(s); }
            }
            StmtKind::WhileLet { expr, body, .. } => {
                self.desugar_expr(expr);
                for s in body { self.desugar_stmt(s); }
            }
            StmtKind::Loop { body, .. } => {
                for s in body { self.desugar_stmt(s); }
            }
            StmtKind::For { iter, body, .. } => {
                self.desugar_expr(iter);
                for s in body { self.desugar_stmt(s); }
            }
            StmtKind::Ensure { body, catch_handler } => {
                for s in body { self.desugar_stmt(s); }
                if let Some((_, handler)) = catch_handler {
                    for s in handler { self.desugar_stmt(s); }
                }
            }
            StmtKind::Comptime(body) => {
                for s in body { self.desugar_stmt(s); }
            }
            StmtKind::ComptimeFor { iter, body, .. } => {
                self.desugar_expr(iter);
                for s in body { self.desugar_stmt(s); }
            }
            StmtKind::Discard { .. } => {}
        }
    }

    fn desugar_expr(&mut self, expr: &mut Expr) {
        // Recurse into child expressions first
        match &mut expr.kind {
            ExprKind::Call { func, args } => {
                self.desugar_expr(func);
                for arg in args.iter_mut() { self.desugar_expr(&mut arg.expr); }
            }
            ExprKind::MethodCall { object, args, .. } => {
                self.desugar_expr(object);
                for arg in args.iter_mut() { self.desugar_expr(&mut arg.expr); }
            }
            ExprKind::Binary { left, right, .. } => {
                self.desugar_expr(left);
                self.desugar_expr(right);
            }
            ExprKind::Unary { operand, .. } => self.desugar_expr(operand),
            ExprKind::Field { object, .. } | ExprKind::OptionalField { object, .. } => {
                self.desugar_expr(object);
            }
            ExprKind::DynamicField { object, field_expr } => {
                self.desugar_expr(object);
                self.desugar_expr(field_expr);
            }
            ExprKind::Index { object, index } => {
                self.desugar_expr(object);
                self.desugar_expr(index);
            }
            ExprKind::Block(stmts) => {
                for s in stmts { self.desugar_stmt(s); }
            }
            ExprKind::If { cond, then_branch, else_branch, .. } => {
                self.desugar_expr(cond);
                self.desugar_expr(then_branch);
                if let Some(e) = else_branch { self.desugar_expr(e); }
            }
            ExprKind::IfLet { expr, then_branch, else_branch, .. } => {
                self.desugar_expr(expr);
                self.desugar_expr(then_branch);
                if let Some(e) = else_branch { self.desugar_expr(e); }
            }
            ExprKind::Match { scrutinee, arms } => {
                self.desugar_expr(scrutinee);
                for arm in arms {
                    if let Some(g) = &mut arm.guard { self.desugar_expr(g); }
                    self.desugar_expr(&mut arm.body);
                }
            }
            ExprKind::Try { expr: e } | ExprKind::Take { place: e } => self.desugar_expr(e),
            ExprKind::Catch { value, ref mut clause } => {
                self.desugar_expr(value);
                self.desugar_expr(&mut clause.body);
            }
            ExprKind::IsPresent { expr: e, .. } => {
                self.desugar_expr(e);
            }
            ExprKind::Unwrap { expr: e, message, .. } => {
                self.desugar_expr(e);
                if let Some(m) = message {
                    self.desugar_expr(m);
                }
            }
            ExprKind::Cast { expr: e, .. }
            | ExprKind::Convert { expr: e, .. } => {
                self.desugar_expr(e);
            }
            ExprKind::NullCoalesce { value, default } => {
                self.desugar_expr(value);
                self.desugar_expr(default);
            }
            ExprKind::IsPattern { expr, .. } => self.desugar_expr(expr),
            ExprKind::Range { start, end, .. } => {
                if let Some(s) = start { self.desugar_expr(s); }
                if let Some(e) = end { self.desugar_expr(e); }
            }
            ExprKind::StructLit { name, fields, spread, comptime_fields, .. } => {
                for f in fields.iter_mut() { self.desugar_expr(&mut f.value); }
                if let Some(s) = spread { self.desugar_expr(s); }
                for s in comptime_fields.iter_mut() { self.desugar_stmt(s); }
                // FD2/FD5: fill omitted fields from declared defaults. A spread
                // (`..base`) already covers every unlisted field, so defaults
                // only fire when there is no spread.
                // A `comptime for` writes its fields once it unrolls; template
                // expansion fills the defaults then (std.encoding/E26).
                if spread.is_none() && comptime_fields.is_empty() {
                    self.fill_struct_defaults(name, fields);
                }
            }
            ExprKind::Array(elems) | ExprKind::Tuple(elems) => {
                for e in elems { self.desugar_expr(e); }
            }
            ExprKind::ArrayRepeat { value, count } => {
                self.desugar_expr(value);
                self.desugar_expr(count);
            }
            ExprKind::Closure { body, .. } => self.desugar_expr(body),
            ExprKind::Spawn { args, body, .. } => {
                for a in args { self.desugar_expr(&mut a.expr); }
                self.desugar_expr(body);
            }
            ExprKind::WithAs { bindings, body } => {
                for b in bindings { self.desugar_expr(&mut b.source); }
                for s in body { self.desugar_stmt(s); }
            }
            ExprKind::Unsafe { body }
            | ExprKind::Comptime { body }
            | ExprKind::Loop { body, .. } => {
                for s in body { self.desugar_stmt(s); }
            }
            ExprKind::Assert { condition, message } | ExprKind::Check { condition, message } => {
                self.desugar_expr(condition);
                if let Some(m) = message { self.desugar_expr(m); }
            }
            ExprKind::Select { arms, .. } => {
                for arm in arms {
                    match &mut arm.kind {
                        rask_ast::expr::SelectArmKind::Recv { channel, .. } => self.desugar_expr(channel),
                        rask_ast::expr::SelectArmKind::Send { channel, value } => {
                            self.desugar_expr(channel);
                            self.desugar_expr(value);
                        }
                        rask_ast::expr::SelectArmKind::Default => {}
                    }
                    self.desugar_expr(&mut arm.body);
                }
            }
            ExprKind::UsingBlock { args, body, .. } => {
                for a in args { self.desugar_expr(&mut a.expr); }
                for s in body { self.desugar_stmt(s); }
            }
            // Terminals
            ExprKind::Int(_, _) | ExprKind::Float(_, _) | ExprKind::String(_)
            | ExprKind::StringInterp(_) | ExprKind::Bytes(_) | ExprKind::EmbedFile { .. } | ExprKind::Char(_) | ExprKind::Bool(_)
            | ExprKind::Ident(_) | ExprKind::GenericName { .. } | ExprKind::Type(_) | ExprKind::None => {}
        }
    }

    /// FD2: fill in defaults for struct-literal fields the caller omitted.
    fn fill_struct_defaults(&mut self, name: &str, fields: &mut Vec<FieldInit>) {
        let path: Vec<String> = name.split('.').map(str::to_string).collect();
        let declared = |k: &Key| self.lookup.declared_types.contains(k);
        let Some(defaults) = self
            .scope
            .type_from(self.from, &path, path.len() - 1, declared)
            .and_then(|key| self.lookup.struct_defaults.get(&key))
        else {
            return;
        };
        // Clone out so we don't hold a borrow on self.lookup while mutating.
        let defaults = defaults.clone();
        let mut filled = 0usize;
        let next_id = &mut self.next_id;
        let mut id_gen = || {
            let id = NodeId(*next_id);
            *next_id += 1;
            id
        };
        for (field_name, default_expr) in &defaults {
            if fields.iter().any(|f| &f.name == field_name) {
                continue;
            }
            // A default is a compile-time constant (FD1): the copy is a
            // `comptime` block, so a scalar or a string folds to a constant
            // where it's filled in. Its purity is checked once, at the
            // declaration, through the default's own `comptime func`.
            let value = clone_expr_with_fresh_ids(default_expr, &mut id_gen);
            let span = value.span;
            let block = Stmt { id: id_gen(), kind: StmtKind::Expr(value), span };
            fields.push(FieldInit {
                name: field_name.clone(),
                value: Expr { id: id_gen(), kind: ExprKind::Comptime { body: vec![block] }, span }, name_span: rask_ast::Span::new(0, 0)
            });
            filled += 1;
        }
        // A default is an expression like any other, so what gets substituted in
        // needs this same pass run over it: `inner: Inner = Inner {}` has to have
        // *Inner's* own defaults filled in too. The snapshot in `lookup` is taken
        // before the walk starts, so desugaring the stored default wouldn't help
        // — the copy handed to the call site is what matters (#311).
        let start = fields.len() - filled;
        for i in start..fields.len() {
            let mut value = std::mem::replace(
                &mut fields[i].value,
                Expr { id: NodeId(0), kind: ExprKind::Bool(false), span: rask_ast::Span::new(0, 0) },
            );
            // Read where the default was written: libpkg's `inner: Inner =
            // Inner()` is libpkg's `Inner`, whoever builds the struct.
            let outer = self.from;
            self.from = self.scope.owner_of(value.span, self.package());
            self.desugar_expr(&mut value);
            self.from = outer;
            fields[i].value = value;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rask_ast::Span;

    fn sp() -> Span { Span::new(0, 0) }
    fn int_expr(v: i128) -> Expr {
        Expr { id: NodeId(0), kind: ExprKind::Int(v, None), span: sp() }
    }
    fn str_expr(s: &str) -> Expr {
        Expr { id: NodeId(0), kind: ExprKind::String(s.to_string()), span: sp() }
    }

    #[test]
    fn valid_default_exprs() {
        assert!(is_valid_default_expr(&int_expr(42)));
        assert!(is_valid_default_expr(&str_expr("hello")));
        assert!(is_valid_default_expr(&Expr {
            id: NodeId(0),
            kind: ExprKind::Bool(true),
            span: sp(),
        }));
        // Enum path: Color.Red
        assert!(is_valid_default_expr(&Expr {
            id: NodeId(0),
            kind: ExprKind::Field {
                object: Box::new(Expr {
                    id: NodeId(0),
                    kind: ExprKind::Ident("Color".to_string()),
                    span: sp(),
                }),
                field: "Red".to_string(),
                reflected: false, type_args: Vec::new(), field_span: rask_ast::Span::new(0, 0)
            },
            span: sp(),
        }));
    }

    #[test]
    fn struct_default_fills_omitted_field() {
        use rask_ast::decl::{Decl, Field, FieldVisibility, StructDecl};
        use rask_ast::stmt::Stmt;
        use rask_ast::expr::FieldInit;

        fn field(name: &str, ty: &str, default: Option<Expr>) -> Field {
            Field {
                name: name.to_string(), name_span: sp(), ty: rask_ast::ty::TypeExpr::named(ty), ty_span: sp(),
                visibility: FieldVisibility::Public, attrs: vec![], default, doc: None,
            }
        }

        // struct Config { host: string, port: i32 = 8080 }
        let struct_decl = Decl {
            id: NodeId(0),
            kind: DeclKind::Struct(StructDecl {
                name: "Config".to_string(),
                type_params: vec![],
                fields: vec![
                    field("host", "string", None),
                    field("port", "i32", Some(int_expr(8080))),
                ],
                methods: vec![], is_pub: false, attrs: vec![], doc: None, name_span: rask_ast::Span::new(0, 0)
            }),
            span: sp(),
        };

        // const c = Config { host: "x" }
        let lit = Expr {
            id: NodeId(0),
            kind: ExprKind::StructLit {
                name: "Config".to_string(),
                type_args: vec![],
                fields: vec![FieldInit { name: "host".to_string(), value: str_expr("x"), name_span: rask_ast::Span::new(0, 0) }],
                spread: None,
                comptime_fields: vec![],
                declared: None,
                reflected: vec![], name_span: rask_ast::Span::new(0, 0)
            },
            span: sp(),
        };
        let main = Decl {
            id: NodeId(0),
            kind: DeclKind::Fn(FnDecl {
                id: rask_ast::NodeId::DUMMY,
                name: "main".to_string(), type_params: vec![], params: vec![],
                ret_ty: None,
                body: vec![Stmt { id: NodeId(0), kind: StmtKind::Expr(lit), span: sp() }],
                is_pub: false, is_private: false, is_comptime: false, is_unsafe: false,
                abi: None, attrs: vec![], doc: None, span: sp(), decl_start: sp().start, header: None,
            }),
            span: sp(),
        };

        let mut decls = vec![struct_decl, main];
        let packages = rask_ast::package::Packages::default();
        let scope = crate::scope::Scope::new(&decls, &[], &packages, false);
        desugar_struct_defaults(&mut decls, crate::DEFAULT_ARGS_ID_BASE, &[], &scope);

        let DeclKind::Fn(f) = &decls[1].kind else { panic!("expected fn") };
        let StmtKind::Expr(e) = &f.body[0].kind else { panic!("expected expr stmt") };
        let ExprKind::StructLit { fields, .. } = &e.kind else { panic!("expected struct lit") };
        assert_eq!(fields.len(), 2, "port default should be filled in");
        let port = fields.iter().find(|fi| fi.name == "port").expect("port field");
        // A default is a compile-time constant (FD1), so it's filled in as a
        // `comptime` block around the declared value.
        let ExprKind::Comptime { body } = &port.value.kind else {
            panic!("expected the default in a comptime block, got {:?}", port.value.kind)
        };
        match body.as_slice() {
            [Stmt { kind: StmtKind::Expr(Expr { kind: ExprKind::Int(8080, _), .. }), .. }] => {}
            other => panic!("expected filled default 8080, got {other:?}"),
        }
    }

    #[test]
    fn struct_default_not_filled_with_spread() {
        use rask_ast::decl::{Decl, Field, FieldVisibility, StructDecl};
        use rask_ast::stmt::Stmt;
        use rask_ast::expr::FieldInit;

        // struct Config { port: i32 = 8080 }, literal `Config { ..base }`.
        let struct_decl = Decl {
            id: NodeId(0),
            kind: DeclKind::Struct(StructDecl {
                name: "Config".to_string(), type_params: vec![],
                fields: vec![Field {
                    name: "port".to_string(), name_span: sp(), ty: rask_ast::ty::TypeExpr::named("i32"), ty_span: sp(),
                    visibility: FieldVisibility::Public, attrs: vec![], default: Some(int_expr(8080)), doc: None,
                }],
                methods: vec![], is_pub: false, attrs: vec![], doc: None, name_span: rask_ast::Span::new(0, 0)
            }),
            span: sp(),
        };
        let lit = Expr {
            id: NodeId(0),
            kind: ExprKind::StructLit {
                name: "Config".to_string(),
                type_args: vec![],
                fields: vec![],
                spread: Some(Box::new(Expr { id: NodeId(0), kind: ExprKind::Ident("base".to_string()), span: sp() })),
                comptime_fields: vec![],
                declared: None,
                reflected: vec![], name_span: rask_ast::Span::new(0, 0)
            },
            span: sp(),
        };
        let main = Decl {
            id: NodeId(0),
            kind: DeclKind::Fn(FnDecl {
                id: rask_ast::NodeId::DUMMY,
                name: "main".to_string(), type_params: vec![], params: vec![], ret_ty: None,
                body: vec![Stmt { id: NodeId(0), kind: StmtKind::Expr(lit), span: sp() }],
                is_pub: false, is_private: false, is_comptime: false, is_unsafe: false,
                abi: None, attrs: vec![], doc: None, span: sp(), decl_start: sp().start, header: None,
            }),
            span: sp(),
        };

        let mut decls = vec![struct_decl, main];
        let packages = rask_ast::package::Packages::default();
        let scope = crate::scope::Scope::new(&decls, &[], &packages, false);
        desugar_struct_defaults(&mut decls, crate::DEFAULT_ARGS_ID_BASE, &[], &scope);

        let DeclKind::Fn(f) = &decls[1].kind else { panic!("expected fn") };
        let StmtKind::Expr(e) = &f.body[0].kind else { panic!("expected expr stmt") };
        let ExprKind::StructLit { fields, .. } = &e.kind else { panic!("expected struct lit") };
        assert!(fields.is_empty(), "spread covers all fields; defaults must not be filled");
    }

    #[test]
    fn invalid_default_rejects_function_call() {
        let call_expr = Expr {
            id: NodeId(0),
            kind: ExprKind::Call {
                func: Box::new(Expr {
                    id: NodeId(0),
                    kind: ExprKind::Ident("compute".to_string()),
                    span: sp(),
                }),
                args: vec![],
            },
            span: sp(),
        };
        assert!(!is_valid_default_expr(&call_expr));
    }
}
