// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Extract module description from parsed AST.

use rask_ast::ty::TypeExpr;
use std::collections::HashMap;
use std::path::Path;

use rask_ast::decl::*;

use crate::types::*;

/// Extract a module description from parsed declarations.
pub fn extract(decls: &[Decl], source: &str, file: &str, opts: &DescribeOpts) -> ModuleDescription {
    let cx = Cx { source, opts };
    let module_name = Path::new(file)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown")
        .to_string();

    let mut struct_map: HashMap<String, usize> = HashMap::new();
    let mut enum_map: HashMap<String, usize> = HashMap::new();

    let mut types: Vec<StructDesc> = Vec::new();
    let mut enums: Vec<EnumDesc> = Vec::new();
    let mut interfaces: Vec<InterfaceDesc> = Vec::new();
    let mut functions: Vec<FunctionDesc> = Vec::new();
    let mut constants: Vec<ConstantDesc> = Vec::new();
    let mut imports: Vec<ImportDesc> = Vec::new();
    let mut externs: Vec<ExternDesc> = Vec::new();
    let mut aliases: Vec<AliasDesc> = Vec::new();
    let mut unions: Vec<UnionDesc> = Vec::new();
    let mut exports: Vec<ExportDesc> = Vec::new();

    // Pass 1: every type this file declares, registered before any `extend` is
    // merged. One pass meant an `extend` written above its struct found nothing
    // and its methods were dropped.
    for decl in decls {
        match &decl.kind {
            DeclKind::Struct(s) => {
                if !opts.show_all && !s.is_pub {
                    continue;
                }
                let idx = types.len();
                struct_map.insert(s.name.clone(), idx);
                types.push(extract_struct(s, &cx));
            }
            DeclKind::Enum(e) => {
                if !opts.show_all && !e.is_pub {
                    continue;
                }
                let idx = enums.len();
                enum_map.insert(e.name.clone(), idx);
                enums.push(extract_enum(e, &cx));
            }
            _ => {}
        }
    }

    // Pass 2: everything else.
    for decl in decls {
        match &decl.kind {
            DeclKind::Struct(_) | DeclKind::Enum(_) => {}
            DeclKind::Interface(t) => {
                if !opts.show_all && !t.is_pub {
                    continue;
                }
                interfaces.push(extract_interface(t, &cx));
            }
            DeclKind::Fn(f) => {
                if !opts.show_all && !f.is_pub {
                    continue;
                }
                functions.push(extract_function(f, &cx));
            }
            DeclKind::Const(c) => {
                if !opts.show_all && !c.is_pub {
                    continue;
                }
                constants.push(ConstantDesc {
                    name: c.name.clone(),
                    doc: c.doc.clone(),
                    type_str: c.ty.as_ref().map(|t| t.to_string()),
                    public: c.is_pub,
                    value: literal(&c.init).then(|| cx.text(&c.init)).flatten(),
                    init_span: (c.init.span.start, c.init.span.end),
                });
            }
            DeclKind::Import(i) => {
                imports.push(ImportDesc {
                    path: i.path.clone(),
                    alias: i.alias.clone(),
                    is_glob: i.is_glob,
                    is_lazy: i.is_lazy,
                });
            }
            DeclKind::Extern(e) => {
                externs.push(extract_extern(e, &cx));
            }
            DeclKind::Impl(imp) => {
                // Merge methods into their target type
                let methods: Vec<FunctionDesc> = imp
                    .methods
                    .iter()
                    .filter(|m| opts.show_all || m.is_pub)
                    .map(|m| extract_function(m, &cx))
                    .collect();
                // TV1: a conformance is package-internal unless declared `public`.
                let conformance = imp
                    .interface
                    .as_ref()
                    .filter(|_| opts.show_all || imp.is_pub)
                    .map(|i| conformance_text(i, &imp.where_bounds));

                // `extend Wrapper<T>` targets the type `Wrapper`.
                let target_name = imp.target_ty.name().unwrap_or_default();
                let target = target_name.as_str();

                if let Some(&idx) = struct_map.get(target) {
                    types[idx].methods.extend(methods);
                    push_conformance(&mut types[idx].implements, conformance);
                } else if let Some(&idx) = enum_map.get(target) {
                    enums[idx].methods.extend(methods);
                    push_conformance(&mut enums[idx].implements, conformance);
                } else if !methods.is_empty() || conformance.is_some() {
                    // The target isn't a public type declared in this file: it's a
                    // primitive (`extend char`), a package-visible container holding
                    // public functions (`struct math { }` plus `extend math`), or a
                    // type declared elsewhere. The methods are still surface — this
                    // is what `math.ln` and `c.len_utf8()` resolve to — so report
                    // them against a stub that says what the container's visibility
                    // actually is, rather than dropping them.
                    let idx = types.len();
                    struct_map.insert(target.to_string(), idx);
                    types.push(StructDesc {
                        name: target.to_string(),
                        doc: None,
                        public: false,
                        extended: Some(true),
                        type_params: None,
                        attrs: None,
                        hidden_fields: None,
                        implements: conformance.map(|c| vec![c]),
                        fields: Vec::new(),
                        methods,
                    });
                }
            }
            DeclKind::TypeAlias(a) => {
                if !opts.show_all && !a.is_pub {
                    continue;
                }
                aliases.push(AliasDesc {
                    name: a.name.clone(),
                    public: a.is_pub,
                    type_params: extract_type_params(&a.type_params),
                    type_str: a.target.to_string(),
                    transparent: a.is_transparent,
                    implements: non_empty(a.with_interfaces.iter().map(|t| t.to_string()).collect()),
                });
            }
            DeclKind::Union(u) => {
                if !opts.show_all && !u.is_pub {
                    continue;
                }
                unions.push(UnionDesc {
                    name: u.name.clone(),
                    doc: u.doc.clone(),
                    public: u.is_pub,
                    fields: u.fields.iter().filter(|f| opts.show_all || f.visibility.is_pub()).map(|f| extract_field(f, &cx)).collect(),
                });
            }
            DeclKind::Export(e) => {
                for item in &e.items {
                    exports.push(ExportDesc { path: item.path.clone(), alias: item.alias.clone() });
                }
            }
            DeclKind::Test(_) | DeclKind::Benchmark(_) | DeclKind::CImport(_) | DeclKind::Annotation(_) => {}
        }
    }

    ModuleDescription {
        version: 1,
        module: module_name,
        file: file.to_string(),
        imports,
        types,
        enums,
        interfaces,
        functions,
        constants,
        externs,
        aliases,
        unions,
        exports,
    }
}

struct Cx<'a> {
    source: &'a str,
    opts: &'a DescribeOpts,
}

impl Cx<'_> {
    /// An expression as `rask fmt` writes it, on one line, so reformatting
    /// the file doesn't change an API line.
    fn text(&self, e: &rask_ast::expr::Expr) -> Option<String> {
        Some(rask_fmt::format_expr(self.source, e))
    }
}

/// A value written as a literal (`64`, `-1.5`, `"rask"`), which a reader of
/// the API can rely on. A computed one is the package's business.
fn literal(e: &rask_ast::expr::Expr) -> bool {
    use rask_ast::expr::{ExprKind, UnaryOp};
    match &e.kind {
        ExprKind::Int(..) | ExprKind::Float(..) | ExprKind::String(_) | ExprKind::Char(_) | ExprKind::Bool(_) => true,
        ExprKind::Unary { op: UnaryOp::Neg, operand } => matches!(operand.kind, ExprKind::Int(..) | ExprKind::Float(..)),
        _ => false,
    }
}

fn non_empty(v: Vec<String>) -> Option<Vec<String>> {
    if v.is_empty() { None } else { Some(v) }
}

/// `Displayable`, or `Displayable where T: Displayable` for a conditional one.
fn conformance_text(iface: &TypeExpr, where_bounds: &[TypeParam]) -> String {
    let mut out = iface.to_string();
    if !where_bounds.is_empty() {
        let conds: Vec<String> = where_bounds.iter().map(type_param_text).collect();
        out.push_str(" where ");
        out.push_str(&conds.join(", "));
    }
    out
}

fn push_conformance(list: &mut Option<Vec<String>>, c: Option<String>) {
    if let Some(c) = c {
        list.get_or_insert_with(Vec::new).push(c);
    }
}

fn extract_field(f: &Field, cx: &Cx) -> FieldDesc {
    FieldDesc {
        name: f.name.clone(),
        type_str: f.ty.to_string(),
        public: f.visibility.is_pub(),
        doc: f.doc.clone(),
        default: f.default.as_ref().and_then(|d| cx.text(d)),
        attrs: non_empty(f.attrs.iter().map(|a| a.to_string()).collect()),
    }
}

fn extract_struct(s: &StructDecl, cx: &Cx) -> StructDesc {
    let opts = cx.opts;
    let fields: Vec<FieldDesc> = s
        .fields
        .iter()
        .filter(|f| opts.show_all || f.visibility.is_pub())
        .map(|f| extract_field(f, cx))
        .collect();

    let methods: Vec<FunctionDesc> = s
        .methods
        .iter()
        .filter(|m| opts.show_all || m.is_pub)
        .map(|m| extract_function(m, cx))
        .collect();

    let type_params = extract_type_params(&s.type_params);
    let attrs = if s.attrs.is_empty() {
        None
    } else {
        Some(s.attrs.iter().map(|a| a.to_string()).collect())
    };

    StructDesc {
        name: s.name.clone(),
        extended: None,
        doc: s.doc.clone(),
        public: s.is_pub,
        type_params,
        attrs,
        hidden_fields: (!opts.show_all && s.fields.iter().any(|f| !f.visibility.is_pub())).then_some(true),
        implements: None,
        fields,
        methods,
    }
}

fn extract_enum(e: &EnumDecl, cx: &Cx) -> EnumDesc {
    let opts = cx.opts;
    let variants: Vec<VariantDesc> = e
        .variants
        .iter()
        .map(|v| {
            let fields: Vec<FieldDesc> = v
                .fields
                .iter()
                .enumerate()
                .map(|(i, f)| FieldDesc {
                    // Positional fields use index as name
                    name: if f.name.is_empty() {
                        i.to_string()
                    } else {
                        f.name.clone()
                    },
                    type_str: f.ty.to_string(),
                    public: true,
                    doc: f.doc.clone(),
                    default: None,
                    attrs: non_empty(f.attrs.iter().map(|a| a.to_string()).collect()),
                })
                .collect();
            VariantDesc {
                name: v.name.clone(),
                fields,
                value: v.discriminant.as_ref().map(|d| d.value),
            }
        })
        .collect();

    let methods: Vec<FunctionDesc> = e
        .methods
        .iter()
        .filter(|m| opts.show_all || m.is_pub)
        .map(|m| extract_function(m, cx))
        .collect();

    let type_params = extract_type_params(&e.type_params);

    EnumDesc {
        name: e.name.clone(),
        doc: e.doc.clone(),
        public: e.is_pub,
        type_params,
        attrs: non_empty(e.attrs.iter().map(|a| a.to_string()).collect()),
        implements: None,
        backing: e.backing_type.as_ref().map(|t| t.to_string()),
        variants,
        methods,
    }
}

fn extract_interface(t: &InterfaceDecl, cx: &Cx) -> InterfaceDesc {
    let methods: Vec<FunctionDesc> = t.methods.iter().map(|m| extract_function(m, cx)).collect();
    let assoc_types = t
        .assoc_types
        .iter()
        .map(|a| {
            let mut out = format!("type {}", a.name);
            if !a.bounds.is_empty() {
                let bounds: Vec<String> = a.bounds.iter().map(|b| b.ty.to_string()).collect();
                out.push_str(&format!(": {}", bounds.join(" + ")));
            }
            if let Some(d) = &a.default {
                out.push_str(&format!(" = {d}"));
            }
            out
        })
        .collect();

    InterfaceDesc {
        name: t.name.clone(),
        doc: t.doc.clone(),
        public: t.is_pub,
        type_params: extract_type_params(&t.type_params),
        extends: non_empty(t.super_interfaces.iter().map(|i| i.to_string()).collect()),
        assoc_types: non_empty(assoc_types),
        duck: t.is_duck.then_some(true),
        r#unsafe: t.is_unsafe.then_some(true),
        methods,
    }
}

/// The parameter's mode as written: `take`, `mutate`, `deleting`, or `borrow`
/// for no keyword.
fn param_mode(p: &rask_ast::decl::Param) -> &'static str {
    if p.is_take {
        "take"
    } else if p.is_deleting {
        "deleting"
    } else if p.is_mutate {
        "mutate"
    } else {
        "borrow"
    }
}

fn extract_function(f: &FnDecl, cx: &Cx) -> FunctionDesc {
    let mut self_mode = None;
    let mut params: Vec<ParamDesc> = Vec::new();

    for p in &f.params {
        if p.name == "self" {
            self_mode = Some(match param_mode(p) {
                "borrow" => "self".to_string(),
                m => m.to_string(),
            });
            continue;
        }

        let mode = param_mode(p);

        params.push(ParamDesc {
            name: p.name.clone(),
            type_str: p.ty.as_ref().map(|t| t.to_string()).unwrap_or_default(),
            mode: mode.to_string(),
            default: p.default.as_ref().and_then(|d| cx.text(d)),
        });
    }

    let returns = parse_return_type(f.ret_ty.as_ref());

    let type_params = extract_type_params(&f.type_params);
    let attrs = if f.attrs.is_empty() {
        None
    } else {
        Some(f.attrs.iter().map(|a| a.to_string()).collect())
    };

    let r#unsafe = if f.is_unsafe { Some(true) } else { None };
    let comptime = if f.is_comptime { Some(true) } else { None };

    FunctionDesc {
        name: f.name.clone(),
        doc: f.doc.clone(),
        public: f.is_pub,
        params,
        returns,
        self_mode,
        type_params,
        context: None, // Context clauses aren't in the AST signature yet
        attrs,
        r#unsafe,
        comptime,
    }
}

fn extract_extern(e: &ExternDecl, cx: &Cx) -> ExternDesc {
    let params: Vec<ParamDesc> = e
        .params
        .iter()
        .map(|p| {
            let mode = param_mode(p);
            ParamDesc {
                name: p.name.clone(),
                type_str: p.ty.as_ref().map(|t| t.to_string()).unwrap_or_default(),
                mode: mode.to_string(),
                default: p.default.as_ref().and_then(|d| cx.text(d)),
            }
        })
        .collect();

    ExternDesc {
        abi: e.abi.clone(),
        name: e.name.clone(),
        doc: e.doc.clone(),
        params,
        returns: parse_return_type(e.ret_ty.as_ref()),
    }
}

/// Parse a return type string into ok/err components.
/// "T or E" → { ok: "T", err: "E" }
/// "Result<T, E>" → { ok: "T", err: "E" }  (parser normalizes "T or E" to this)
/// "T" → { ok: "T" }
/// None → { ok: "()" }
pub fn parse_return_type(ret_ty: Option<&TypeExpr>) -> ReturnsDesc {
    match ret_ty {
        None => ReturnsDesc {
            ok: "()".to_string(),
            err: None,
        },
        Some(TypeExpr::Result { ok, err }) => ReturnsDesc {
            ok: ok.to_string(),
            err: Some(err.to_string()),
        },
        Some(t) => ReturnsDesc {
            ok: t.to_string(),
            err: None,
        },
    }
}

/// Each type parameter as written: `T`, `T: Comparable + Copy`,
/// `comptime N: usize`, `Rhs = Self`.
fn extract_type_params(tps: &[TypeParam]) -> Option<Vec<String>> {
    non_empty(tps.iter().map(type_param_text).collect())
}

fn type_param_text(tp: &TypeParam) -> String {
    let mut out = String::new();
    if tp.is_comptime {
        out.push_str("comptime ");
    }
    out.push_str(&tp.name);
    if let Some(ty) = &tp.comptime_type {
        out.push_str(&format!(": {ty}"));
    } else if !tp.bounds.is_empty() {
        let bounds: Vec<String> = tp.bounds.iter().map(|b| b.ty.to_string()).collect();
        out.push_str(&format!(": {}", bounds.join(" + ")));
    }
    if let Some(d) = &tp.default {
        out.push_str(&format!(" = {d}"));
    }
    out
}
