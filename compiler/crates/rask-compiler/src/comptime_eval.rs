// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! The compile-time fold — the single source of truth for comptime values.
//!
//! Every `comptime` block, every call to a `comptime func`, and every
//! `const … = comptime …` is computed here, while compiling, and recorded
//! under its node (ctrl.comptime/CT2, CT56). Lowering reads the value and
//! never sees the code. Something the evaluator can't compute, or a value
//! nothing static can hold, is a compile error at the `comptime` that asked
//! for it: there is no run-time fallback (#1552).
//!
//! Runs once in the compile pipeline (`finalize_compile`), and on the check
//! path for its errors, so both backends report the same ones.

use std::collections::{HashMap, HashSet};

use rask_ast::decl::{Decl, DeclKind};
use rask_ast::expr::{Expr, ExprKind};
use rask_ast::Span;
use rask_comptime::{ComptimeInterpreter, ComptimeValue, EnumRef};
use rask_diagnostics::Diagnostic;
use rask_mir::Folded;
use rask_mono::MonoProgram;
use rask_check::TypedProgram;

use crate::{is_comptime_init, CfgConfig};

#[cfg(target_arch = "wasm32")]
use rask_comptime::ComptimeError;
#[cfg(target_arch = "wasm32")]
use rask_mir::{ComptimeGlobalMeta, FoldedForm, FoldedNode, FoldedStmt};
#[cfg(target_arch = "wasm32")]
use crate::comptime_aggregate::{encode, encode_list, encode_map, natural_type, NoBytes};

/// CT35: backwards branches allowed per fold unless `@comptime_quota` says more.
pub(crate) const DEFAULT_BRANCH_QUOTA: usize = 1_000;

/// An interpreter for the program's compile-time code: its functions, the
/// build configuration, and which expressions the checker typed as enums.
pub fn interpreter(decls: &[Decl], typed: &TypedProgram, cfg: Option<&CfgConfig>) -> ComptimeInterpreter {
    let mut interp = ComptimeInterpreter::new(typed.types.target());
    if let Some(c) = cfg {
        interp.inject_cfg(c);
    }
    interp.register_functions(decls);
    interp.register_builtin_bodies(builtin_bodies(typed));
    interp.know_enums(enum_refs(typed));
    interp.know_literals(literal_calls(typed));
    interp.know_c_macros(typed.c_macro_calls.clone());
    interp.know_fn_refs(fn_refs(typed));
    interp
}

/// Each name the resolver bound to a function, with that function's declaration.
fn fn_refs(typed: &TypedProgram) -> HashMap<rask_ast::NodeId, rask_ast::NodeId> {
    typed
        .resolutions
        .iter()
        .filter_map(|(&node, &sym)| match typed.symbols.get(sym)?.kind {
            rask_resolve::SymbolKind::Function { decl, .. }
            | rask_resolve::SymbolKind::BuiltinFunction { decl: Some(decl), .. } => Some((node, decl)),
            _ => None,
        })
        .collect()
}

/// The stdlib functions the program can call bare that are written in Rask:
/// the ones the resolver bound as builtins with a declaration (#1785).
fn builtin_bodies(typed: &TypedProgram) -> Vec<rask_ast::decl::FnDecl> {
    let wanted: std::collections::HashSet<rask_ast::NodeId> = typed
        .symbols
        .iter()
        .filter_map(|sym| match &sym.kind {
            rask_resolve::SymbolKind::BuiltinFunction { decl: Some(decl), .. } => Some(*decl),
            _ => None,
        })
        .collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    rask_stdlib::StubRegistry::compilable_decls()
        .into_iter()
        .filter_map(|d| match d.kind {
            DeclKind::Fn(f) if wanted.contains(&f.id) => Some(f),
            _ => None,
        })
        .collect()
}

/// Each literal its type builds (type.primitives/L9), as the call that builds it.
fn literal_calls(typed: &TypedProgram) -> HashMap<rask_ast::NodeId, rask_comptime::LiteralCall> {
    typed
        .literal_conversions
        .iter()
        .filter_map(|(&node, conv)| {
            let owner = typed.types.get(conv.ty)?.name().to_string();
            let arg = match conv.value {
                rask_check::LiteralValue::Int(n) => ComptimeValue::I64(n),
                rask_check::LiteralValue::Float(x) => ComptimeValue::F64(x),
            };
            Some((node, rask_comptime::LiteralCall { owner, method: conv.method.clone(), arg }))
        })
        .collect()
}

/// Each expression the checker typed as an enum, with that enum's fieldless
/// variants. `MemoryOrder.SeqCst` copied to a call as a stdlib default has no
/// resolution in the program, but the checker typed it all the same.
fn enum_refs(typed: &TypedProgram) -> HashMap<rask_ast::NodeId, EnumRef> {
    let mut by_type: HashMap<rask_types::TypeId, Option<EnumRef>> = HashMap::new();
    let mut out = HashMap::new();
    for (&node, ty) in &typed.node_types {
        let rask_types::Type::Named(id) = ty else { continue };
        let found = by_type.entry(*id).or_insert_with(|| {
            let rask_types::TypeDef::Enum { name, variants, .. } = typed.types.get(*id)? else { return None };
            let units = variants.iter().filter(|(_, fields)| fields.is_empty()).map(|(v, _)| v.clone()).collect();
            Some(EnumRef { name: name.clone(), units })
        });
        if let Some(e) = found {
            out.insert(node, e.clone());
        }
    }
    out
}

/// Fold every compile-time value in the program and, with `run_tests`, run
/// its `comptime test`s (std.testing/T11). Returns the values and the errors;
/// a program with any error doesn't compile.
///
/// `decls` is the whole program, stdlib included; `mono` lays it out.
#[allow(clippy::too_many_arguments)]
pub fn fold_comptime(
    decls: &[Decl],
    typed: &TypedProgram,
    mono: &MonoProgram,
    package_modules: &HashSet<String>,
    sources: &rask_ast::SourceMap,
    cfg: Option<&CfgConfig>,
    run_tests: bool,
) -> (Folded, Vec<Diagnostic>) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = cfg;
        crate::comptime_miri::fold(decls, typed, mono, package_modules, sources, run_tests)
    }
    // No libffi on wasm, so no `rask-miri`: the playground folds on the AST
    // interpreter.
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (package_modules, sources);
        let (folded, mut diags) = fold_on_ast(decls, typed, mono, cfg);
        if run_tests {
            diags.extend(evaluate_comptime_tests(decls, typed, cfg));
        }
        (folded, diags)
    }
}

#[cfg(target_arch = "wasm32")]
fn fold_on_ast(
    decls: &[Decl],
    typed: &TypedProgram,
    mono: &MonoProgram,
    cfg: Option<&CfgConfig>,
) -> (Folded, Vec<Diagnostic>) {
    let interp = interpreter(decls, typed, cfg);

    let records = rask_mono::NodeRecords::from_typed(typed);
    let type_names: HashMap<rask_types::TypeId, String> = typed.types.type_name_map();
    // Nominal types are what they wrap (`type Cents = i64` is an i64), the
    // same view lowering takes, so a folded one is written as its value.
    let nominals = crate::emit::nominal_underlying(typed);
    let ctx = rask_mir::lower::MirContext::new(typed, &mono.struct_layouts, &mono.enum_layouts, &records, &type_names)
        .with_nominal_underlying(&nominals);

    let mut fold = Fold { interp, typed, mono, ctx: &ctx, folded: Folded::default(), diags: Vec::new() };

    // Module consts first, in declaration order, so compile-time code can read
    // them: `func f(n: i32 = MAX_RETRIES)` folds `MAX_RETRIES` at every call.
    // A const that has to be compile-time is folded and recorded; any other
    // goes into the environment if it can be computed, and is a run-time
    // value otherwise (`const S = Shared.new(…)`).
    for decl in decls {
        let DeclKind::Const(c) = &decl.kind else { continue };
        if is_comptime_init(&c.init, decls) {
            let quota = quota_of(c, decl.span, &mut fold.diags);
            let declared = c.ty.as_ref().map(|t| fold.ctx.resolve_type_expr(t));
            if let Some(v) = fold.fold(&c.init, quota, declared) {
                fold.folded.consts.insert(c.name.clone(), c.init.id);
                fold.interp.define_global(c.name.clone(), v);
            }
        } else {
            fold.interp.reset_branch_count();
            fold.interp.set_quota(DEFAULT_BRANCH_QUOTA);
            if let Ok(v) = fold.interp.eval_expr(&c.init) {
                fold.interp.define_global(c.name.clone(), v);
            }
        }
    }

    for target in targets(decls) {
        match target {
            Target::Value(e) => {
                fold.fold(e, DEFAULT_BRANCH_QUOTA, None);
            }
            Target::Stmt(stmt, body) => fold.settle(stmt, body),
        }
    }

    // In source order, so the errors come out in the order they're written.
    let mut literals: Vec<_> = typed.literal_conversions.iter().collect();
    literals.sort_by_key(|(_, c)| (c.span.file_id, c.span.start));
    for (&node, conv) in literals {
        fold.fold_literal(node, conv);
    }

    (fold.folded, dedup(fold.diags))
}

/// A default is a block at every use; its errors are one error, at the
/// default.
pub(crate) fn dedup(mut diags: Vec<Diagnostic>) -> Vec<Diagnostic> {
    let mut seen = HashSet::new();
    diags.retain(|d| seen.insert((d.message.clone(), d.labels.first().map(|l| (l.span.start, l.span.end)))));
    diags
}

/// `@comptime_quota(N)` on a const, else the default.
pub(crate) fn quota_of(c: &rask_ast::decl::ConstDecl, span: Span, diags: &mut Vec<Diagnostic>) -> usize {
    let Some(arg) = c.comptime_quota_arg() else { return DEFAULT_BRANCH_QUOTA };
    match arg.literal() {
        Some(rask_ast::expr::Literal::Int(n)) if n > 0 => usize::try_from(n).unwrap_or(usize::MAX),
        _ => {
            diags.push(
                Diagnostic::error(format!("`@comptime_quota` wants a positive number of branches, found `{arg}`"))
                    .with_code("E0383")
                    .with_primary(span, "on this const")
                    .with_why("the quota is a branch count (ctrl.comptime/CT35); the default is 1,000"),
            );
            DEFAULT_BRANCH_QUOTA
        }
    }
}

/// A value with nothing static that can hold it: `what` says what's in it.
pub(crate) fn no_constant_form(what: &str, span: Span) -> Diagnostic {
    Diagnostic::error(format!("this can't be a compile-time value: it holds {what}"))
        .with_code("E0383")
        .with_primary(span, "computed here")
        .with_why(
            "a `comptime` value goes into the program as constant data of its \
             type, so nothing in it may point at memory the running program \
             would own (ctrl.comptime/CT58, CT69). Build this one at run time, \
             without `comptime`",
        )
}

/// Does the program have anything to fold?
pub(crate) fn has_comptime(decls: &[Decl], typed: &TypedProgram) -> bool {
    !typed.literal_conversions.is_empty()
        || decls.iter().any(|d| matches!(&d.kind, DeclKind::Const(c) if is_comptime_init(&c.init, decls)))
        || !targets(decls).is_empty()
}

#[cfg(target_arch = "wasm32")]
/// Where a recorded value came from: its node, and the span its errors go to.
struct NodeRef {
    id: rask_ast::NodeId,
    span: Span,
}

/// A compile-time position: a value, or a `comptime` statement.
pub(crate) enum Target<'a> {
    Value(&'a Expr),
    Stmt(&'a rask_ast::stmt::Stmt, &'a [rask_ast::stmt::Stmt]),
}

/// Every compile-time position outside a module const's initializer: a
/// `comptime` block, a call to a `comptime func`, a `comptime` statement. Not
/// what's inside one — that's part of computing it — and not the body of a
/// `comptime func` or a `comptime test`, which only ever run at compile time
/// as a whole.
///
/// Nor inside a `comptime for`: its body is unrolled per field during
/// lowering, and what it decides can depend on which field it's on. Lowering
/// settles those, and one it can't settle is an error there.
pub(crate) fn targets(decls: &[Decl]) -> Vec<Target<'_>> {
    struct Collect<'a, 'd> {
        decls: &'d [Decl],
        found: Vec<Target<'a>>,
    }
    impl<'a> rask_ast::visit::Visit<'a> for Collect<'a, '_> {
        fn expr(&mut self, e: &'a Expr) -> bool {
            if matches!(e.kind, ExprKind::Comptime { .. }) || is_comptime_init(e, self.decls) {
                self.found.push(Target::Value(e));
                return false;
            }
            true
        }
        fn stmt(&mut self, s: &'a rask_ast::stmt::Stmt) -> bool {
            match &s.kind {
                rask_ast::stmt::StmtKind::Comptime(body) => {
                    self.found.push(Target::Stmt(s, body));
                    false
                }
                rask_ast::stmt::StmtKind::ComptimeFor { .. } => false,
                _ => true,
            }
        }
    }
    let mut c = Collect { decls, found: Vec::new() };
    for decl in decls {
        let bodies: Vec<&[rask_ast::stmt::Stmt]> = match &decl.kind {
            // A generic body that asks about codecs is answered per instance,
            // when its types are known (`rask-template`).
            DeclKind::Fn(f) if !f.is_comptime && !rask_ast::comptime_if::is_instance_checked(f) => vec![&f.body],
            DeclKind::Struct(s) => s.methods.iter().filter(|m| !m.is_comptime).map(|m| m.body.as_slice()).collect(),
            DeclKind::Enum(e) => e.methods.iter().filter(|m| !m.is_comptime).map(|m| m.body.as_slice()).collect(),
            DeclKind::Impl(i) => i.methods.iter().filter(|m| !m.is_comptime).map(|m| m.body.as_slice()).collect(),
            DeclKind::Test(t) if !t.is_comptime => vec![&t.body],
            DeclKind::Benchmark(b) => vec![&b.body],
            _ => Vec::new(),
        };
        for body in bodies {
            rask_ast::visit::visit_body(body, &mut c);
        }
    }
    c.found
}

#[cfg(target_arch = "wasm32")]
struct Fold<'a, 'c> {
    interp: ComptimeInterpreter,
    typed: &'a TypedProgram,
    mono: &'a MonoProgram,
    ctx: &'a rask_mir::lower::MirContext<'c>,
    folded: Folded,
    diags: Vec<Diagnostic>,
}

#[cfg(target_arch = "wasm32")]
impl Fold<'_, '_> {
    /// Compute `node`, write it out as the type it has, and record it. The
    /// value on success, for a const the rest of the fold can read.
    ///
    /// `declared` is a const's written type, which is what its value is.
    fn fold(&mut self, node: &Expr, quota: usize, declared: Option<rask_mir::MirType>) -> Option<ComptimeValue> {
        self.interp.reset_branch_count();
        self.interp.set_quota(quota);
        let value = match self.interp.eval_expr(node) {
            Ok(v) => v,
            Err(e) => {
                self.diags.push(eval_error(&e, node.span));
                return None;
            }
        };
        self.record(node.id, node.span, value, declared)
    }

    /// type.primitives/L9: a literal its type builds, through the type's
    /// `from_literal`, recorded under the
    /// literal's node like any other compile-time value.
    fn fold_literal(&mut self, node: rask_ast::NodeId, conv: &rask_check::LiteralConversion) {
        let rask_check::LiteralConversion { ty, value, method, span } = conv;
        let Some(owner) = self.typed.types.get(*ty).map(|d| d.name().to_string()) else { return };
        self.interp.reset_branch_count();
        self.interp.set_quota(DEFAULT_BRANCH_QUOTA);
        let Some(built) = self.interp.eval_literal_call(node) else { return };
        match built {
            Ok(v) => {
                self.record(node, *span, v, None);
            }
            Err(e) => {
                let shown = match *value {
                    rask_check::LiteralValue::Int(n) => n.to_string(),
                    rask_check::LiteralValue::Float(x) => format!("{x:?}"),
                };
                self.diags.push(
                    Diagnostic::error(format!("`{shown}` can't be a `{owner}`: {e}"))
                        .with_code("E0383")
                        .with_primary(*span, format!("built by `{owner}.{}` while compiling", rask_stdlib::operators::method_display(method)))
                        .with_why(
                            "a literal in a slot of a type that builds itself from literals is \
                             that type's conversion, run while compiling (type.primitives/L9). \
                             A conversion that fails has no value to put in the program",
                        ),
                );
            }
        }
    }

    /// Write `value` out as the type `node` has and record it.
    fn record(
        &mut self,
        node_id: rask_ast::NodeId,
        span: Span,
        value: ComptimeValue,
        declared: Option<rask_mir::MirType>,
    ) -> Option<ComptimeValue> {
        let node = NodeRef { id: node_id, span };
        let checked = self.typed.node_types.get(&node.id);
        let ty = declared.unwrap_or_else(|| match checked {
            Some(t) => self.ctx.type_to_mir(t),
            None => rask_mir::MirType::I64,
        });
        match self.data_for(&value, &ty, checked) {
            Ok(meta) => {
                let symbol = rask_mir::folded_symbol(node.id);
                self.folded.data.insert(symbol.clone(), meta);
                self.folded.nodes.insert(node.id, FoldedNode { symbol, ty });
                Some(value)
            }
            Err(NoBytes::Overflow(why)) => {
                self.diags.push(
                    Diagnostic::error(format!("integer overflow at compile time: {why}"))
                        .with_code("R0018")
                        .with_primary(node.span, "computed here")
                        .with_why("comptime overflow is a compile error (type.overflow/CT1)"),
                );
                None
            }
            Err(NoBytes::Gap(what)) => {
                self.diags.push(no_constant_form(&what, node.span));
                None
            }
        }
    }

    /// Settle a `comptime` statement. A `comptime if` keeps the branch its
    /// condition picks; a block of statements runs, and an `assert` in it
    /// that fails is a compile error.
    fn settle(&mut self, stmt: &rask_ast::stmt::Stmt, body: &[rask_ast::stmt::Stmt]) {
        self.interp.reset_branch_count();
        self.interp.set_quota(DEFAULT_BRANCH_QUOTA);
        if let Some((cond, _, _)) = rask_ast::comptime_if::parts(body) {
            match self.interp.eval_expr(cond) {
                Ok(ComptimeValue::Bool(b)) => {
                    self.folded.statements.insert(stmt.id, FoldedStmt::Branch(b));
                }
                Ok(other) => self.diags.push(
                    Diagnostic::error(format!(
                        "a `comptime if` condition has to be a `bool`, and this one is a `{}`",
                        other.type_name()
                    ))
                    .with_code("E0383")
                    .with_primary(cond.span, "computed here"),
                ),
                Err(e) => self.diags.push(eval_error(&e, cond.span)),
            }
            return;
        }
        match self.interp.eval_test_block(body) {
            Ok(()) => {
                self.folded.statements.insert(stmt.id, FoldedStmt::Ran);
            }
            Err(e) => self.diags.push(eval_error(&e, stmt.span)),
        }
    }

    /// The data a value is used from: a string's characters, a list's or a
    /// map's elements, or anything else's bytes as `ty`.
    fn data_for(
        &self,
        value: &ComptimeValue,
        ty: &rask_mir::MirType,
        checked: Option<&rask_types::Type>,
    ) -> Result<ComptimeGlobalMeta, NoBytes> {
        let empty = |form| ComptimeGlobalMeta {
            form,
            bytes: Vec::new(),
            elem_count: 0,
            elem: None,
            map_types: None,
            string_relocs: Vec::new(),
        };
        // A collection's element types, from its checked type: `Vec<string>`
        // says its elements are strings even when there are none.
        let type_args: Vec<&rask_types::Type> = match checked {
            Some(rask_types::Type::Generic { args, .. } | rask_types::Type::UnresolvedGeneric { args, .. }) => args
                .iter()
                .filter_map(|a| match a {
                    rask_types::GenericArg::Type(t) => Some(t.as_ref()),
                })
                .collect(),
            _ => Vec::new(),
        };
        match value {
            ComptimeValue::String(s) if *ty == rask_mir::MirType::Buffer => {
                Ok(ComptimeGlobalMeta { bytes: s.as_bytes().to_vec(), ..empty(FoldedForm::Text) })
            }
            // A list is a `Vec` unless the slot is a fixed array.
            ComptimeValue::Array(items) if !matches!(ty, rask_mir::MirType::Array { .. }) => {
                let elem = match type_args.first() {
                    Some(t) => self.ctx.type_to_mir(t),
                    None => items.first().and_then(natural_type).unwrap_or(rask_mir::MirType::I64),
                };
                let ser = encode_list(items, &elem, self.ctx, self.mono)?;
                Ok(ComptimeGlobalMeta {
                    bytes: ser.bytes,
                    string_relocs: ser.string_relocs,
                    elem_count: items.len(),
                    elem: Some(elem),
                    ..empty(FoldedForm::List)
                })
            }
            ComptimeValue::Map(entries) => {
                let (k, v) = match type_args.as_slice() {
                    [k, v] => (self.ctx.type_to_mir(k), self.ctx.type_to_mir(v)),
                    _ => entries
                        .first()
                        .and_then(|(k, v)| Some((natural_type(k)?, natural_type(v)?)))
                        .unwrap_or((rask_mir::MirType::I64, rask_mir::MirType::I64)),
                };
                let ser = encode_map(entries, &k, &v, self.ctx, self.mono)?;
                Ok(ComptimeGlobalMeta {
                    bytes: ser.bytes,
                    string_relocs: ser.string_relocs,
                    elem_count: entries.len(),
                    map_types: Some((k, v)),
                    ..empty(FoldedForm::Map)
                })
            }
            _ => {
                let ser = encode(value, ty, self.ctx, self.mono)?;
                Ok(ComptimeGlobalMeta { bytes: ser.bytes, string_relocs: ser.string_relocs, ..empty(FoldedForm::Value) })
            }
        }
    }
}

#[cfg(target_arch = "wasm32")]
/// A block that didn't finish, or that asked the evaluator for something it
/// can't do. Either way the value doesn't exist, and nothing stands in for it.
fn eval_error(e: &ComptimeError, span: Span) -> Diagnostic {
    if let ComptimeError::Unimplemented { message, at, function, calls } = e {
        return reached_todo(message.as_deref(), *at, function.as_deref(), calls, span);
    }
    let (code, why) = match e {
        ComptimeError::DivisionByZero => ("R0001", "division by zero is undefined"),
        ComptimeError::IntegerOverflow(_) => ("R0018", "comptime overflow is a compile error (type.overflow/CT1)"),
        _ if e.is_hard() => (
            "E0383",
            "a `comptime` value is computed while compiling, so there is no run time to retry on (ctrl.comptime/CT2)",
        ),
        _ => (
            "E0383",
            "a `comptime` value is computed while compiling or not at all; there is no run-time fallback (ctrl.comptime/CT2)",
        ),
    };
    Diagnostic::error(format!("can't compute this at compile time: {e}"))
        .with_code(code)
        .with_primary(span, "computed here")
        .with_why(why)
}

#[cfg(target_arch = "wasm32")]
/// A `todo()` met while computing a value: name the function that holds it,
/// point at the `todo()`, and at each call that led there. The block asking
/// for the value is the primary label, since that is what failed to compute;
/// the `todo()` is what to go and write.
fn reached_todo(
    message: Option<&str>,
    at: Span,
    function: Option<&str>,
    calls: &[rask_comptime::ComptimeCall],
    span: Span,
) -> Diagnostic {
    let todo = match message {
        Some(m) => format!("todo(\"{m}\")"),
        None => "todo()".to_string(),
    };
    let holder = match function {
        Some(f) => format!("`{f}`"),
        None => "the `comptime` block".to_string(),
    };
    let mut d = Diagnostic::error(format!("can't compute this at compile time: {holder} reached `{todo}`"))
        .with_code("E0383")
        .with_primary(span, "computed here");
    // In the block itself the `todo()` is inside the primary span already.
    if function.is_some() {
        d = d.with_secondary(at, "`todo()` reached here");
    }
    // Innermost call first. A few say how it got there; a deep recursion
    // needs no more. A call inside the block is the block's own.
    let inside = |c: &rask_comptime::ComptimeCall| {
        c.span.file_id == span.file_id && span.start <= c.span.start && c.span.end <= span.end
    };
    for call in calls.iter().filter(|c| !inside(c)).take(4) {
        d = d.with_secondary(call.span, format!("`{}` is called here", call.function));
    }
    d.with_why("a `comptime` value is computed while compiling, so the code it reaches has to be written")
        .with_fix(match function {
            Some(f) => format!("write `{f}`, or compute this value at run time instead of in `comptime`"),
            None => "write the value, or compute it at run time instead of in `comptime`".to_string(),
        })
}

#[cfg(target_arch = "wasm32")]
/// Run every `comptime test` in the program (std.testing/T11).
///
/// A `comptime test` is supposed to run during compilation, with a failure
/// reported as a compile error. Nothing ran them: `is_comptime` was parsed and
/// then ignored, so they were collected by the test runner and executed at run
/// time like any other test — `rask check` on a failing one exited 0.
///
/// Every way a test body can fail to finish is an error here, not just a false
/// `assert`. That's what makes the two edge cases in the spec fall out: a test
/// that opens a file or reaches `spawn` can't run at compile time, so saying so
/// is the whole answer.
fn evaluate_comptime_tests(decls: &[Decl], typed: &TypedProgram, cfg: Option<&CfgConfig>) -> Vec<Diagnostic> {
    let tests: Vec<(&rask_ast::decl::TestDecl, Span)> = decls
        .iter()
        .filter_map(|d| match &d.kind {
            DeclKind::Test(t) if t.is_comptime => Some((t, d.span)),
            _ => None,
        })
        .collect();
    if tests.is_empty() {
        return Vec::new();
    }

    let mut interp = interpreter(decls, typed, cfg);

    let mut diags = Vec::new();
    for (test, span) in tests {
        interp.reset_branch_count();
        let Err(err) = interp.eval_test_block(&test.body) else {
            continue;
        };
        diags.push(comptime_test_diagnostic(&test.name, err, span));
    }
    diags
}

#[cfg(target_arch = "wasm32")]
fn comptime_test_diagnostic(
    name: &str,
    err: rask_comptime::ComptimeError,
    test_span: Span,
) -> Diagnostic {
    use rask_comptime::ComptimeError;

    if let ComptimeError::AssertionFailed { kind, label, span } = &err {
        let label = if label.is_empty() { "this was false".to_string() } else { label.clone() };
        return Diagnostic::error(format!("comptime test \"{name}\" failed"))
            .with_code("E0848")
            .with_primary(*span, label)
            .with_why(format!(
                "a `comptime test` runs during compilation, so a failing `{kind}` \
                 is a compile error rather than a red line in the test report \
                 [std.testing/T11]"
            ));
    }

    Diagnostic::error(format!("comptime test \"{name}\" can't run at compile time"))
        .with_code("E0848")
        .with_primary(test_span, err.to_string())
        .with_why(
            "a `comptime test` is evaluated by the compiler, which has no files, \
             no sockets and no scheduler — only the comptime subset. Drop the \
             `comptime` and let it run as an ordinary test [std.testing/T11]"
                .to_string(),
        )
}
