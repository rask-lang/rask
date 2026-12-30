// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Human-readable text output for `rask describe`.

use crate::types::*;

/// Format a module description as compact text.
pub fn format_text(desc: &ModuleDescription) -> String {
    let mut out = String::new();

    out.push_str(&format!("{} ({})\n", desc.module, desc.file));

    for s in &desc.types {
        out.push('\n');
        format_struct(&mut out, s);
    }

    for e in &desc.enums {
        out.push('\n');
        format_enum(&mut out, e);
    }

    for t in &desc.interfaces {
        out.push('\n');
        format_interface(&mut out, t);
    }

    for f in &desc.functions {
        out.push('\n');
        format_doc(&mut out, &f.doc, "  ");
        out.push_str("  ");
        format_function(&mut out, f);
        out.push('\n');
    }

    for c in &desc.constants {
        out.push('\n');
        format_doc(&mut out, &c.doc, "  ");
        if c.public {
            out.push_str("  public ");
        } else {
            out.push_str("  ");
        }
        out.push_str(&format!("const {}", c.name));
        if let Some(ty) = &c.type_str {
            out.push_str(&format!(": {}", ty));
        }
        out.push('\n');
    }

    for a in &desc.aliases {
        out.push('\n');
        out.push_str(if a.public { "  public " } else { "  " });
        out.push_str(&alias_line(a));
        out.push('\n');
    }

    for u in &desc.unions {
        out.push('\n');
        format_doc(&mut out, &u.doc, "  ");
        out.push_str(&format!("  {}union {}\n", if u.public { "public " } else { "" }, u.name));
        for f in &u.fields {
            out.push_str(&format!("    {}: {}\n", f.name, f.type_str));
        }
    }

    for x in &desc.exports {
        out.push('\n');
        out.push_str(&format!("  {}\n", export_line(x)));
    }

    for e in &desc.externs {
        out.push('\n');
        format_doc(&mut out, &e.doc, "  ");
        out.push_str(&format!("  extern \"{}\" func {}(", e.abi, e.name));
        format_params(&mut out, &e.params);
        out.push(')');
        format_returns(&mut out, &e.returns);
        out.push('\n');
    }

    out
}

fn format_doc(out: &mut String, doc: &Option<String>, indent: &str) {
    if let Some(d) = doc {
        for line in d.lines() {
            out.push_str(indent);
            out.push_str("/// ");
            out.push_str(line);
            out.push('\n');
        }
    }
}

fn format_struct(out: &mut String, s: &StructDesc) {
    format_doc(out, &s.doc, "  ");
    format_attrs(out, &s.attrs);
    if s.extended.unwrap_or(false) {
        // Not a struct this file declares — an `extend` on a primitive, on a
        // package-visible container, or on a type from another file.
        out.push_str("  extend ");
    } else if s.public {
        out.push_str("  public struct ");
    } else {
        out.push_str("  struct ");
    }
    out.push_str(&s.name);
    format_type_params_inline(out, &s.type_params);
    out.push('\n');

    for f in &s.fields {
        format_doc(out, &f.doc, "    ");
        out.push_str("    ");
        if f.public {
            out.push_str("public ");
        }
        let default = f.default.as_ref().map(|d| format!(" = {d}")).unwrap_or_default();
        out.push_str(&format!("{}: {}{default}\n", f.name, f.type_str));
    }
    if s.hidden_fields == Some(true) {
        out.push_str("    ..\n");
    }
    format_implements(out, &s.name, &s.implements);

    if !s.fields.is_empty() && !s.methods.is_empty() {
        out.push('\n');
    }

    for m in &s.methods {
        format_doc(out, &m.doc, "    ");
        out.push_str("    ");
        format_function(out, m);
        out.push('\n');
    }
}

fn format_enum(out: &mut String, e: &EnumDesc) {
    format_doc(out, &e.doc, "  ");
    format_attrs(out, &e.attrs);
    if e.public {
        out.push_str("  public enum ");
    } else {
        out.push_str("  enum ");
    }
    out.push_str(&e.name);
    format_type_params_inline(out, &e.type_params);
    out.push('\n');

    for v in &e.variants {
        out.push_str(&format!("    {}", v.name));
        if !v.fields.is_empty() {
            out.push('(');
            let field_strs: Vec<String> = v
                .fields
                .iter()
                .map(|f| {
                    // Named fields: "name: type", positional: just "type"
                    if rask_ast::decl::is_positional_field_name(&f.name) {
                        f.type_str.clone()
                    } else {
                        format!("{}: {}", f.name, f.type_str)
                    }
                })
                .collect();
            out.push_str(&field_strs.join(", "));
            out.push(')');
        }
        out.push('\n');
    }
    format_implements(out, &e.name, &e.implements);

    if !e.variants.is_empty() && !e.methods.is_empty() {
        out.push('\n');
    }

    for m in &e.methods {
        format_doc(out, &m.doc, "    ");
        out.push_str("    ");
        format_function(out, m);
        out.push('\n');
    }
}

fn format_interface(out: &mut String, t: &InterfaceDesc) {
    format_doc(out, &t.doc, "  ");
    if t.public {
        out.push_str("  public interface ");
    } else {
        out.push_str("  interface ");
    }
    out.push_str(&t.name);
    out.push_str(&type_params(&t.type_params));
    if let Some(ext) = &t.extends {
        out.push_str(&format!(": {}", ext.join(" + ")));
    }
    out.push('\n');
    for a in t.assoc_types.iter().flatten() {
        out.push_str(&format!("    type {a}\n"));
    }

    for m in &t.methods {
        format_doc(out, &m.doc, "    ");
        out.push_str("    ");
        format_function(out, m);
        out.push('\n');
    }
}

fn format_function(out: &mut String, f: &FunctionDesc) {
    if f.public {
        out.push_str("public ");
    }
    out.push_str(&signature(f, None));
}

/// `func Owner.name<T>(self, x: T = 1) -> R or E`: a function's header as
/// written, without its visibility. `owner` qualifies a method.
pub(crate) fn signature(f: &FunctionDesc, owner: Option<&str>) -> String {
    let mut out = String::new();
    if f.comptime == Some(true) {
        out.push_str("comptime ");
    }
    if f.r#unsafe == Some(true) {
        out.push_str("unsafe ");
    }
    out.push_str("func ");
    if let Some(owner) = owner {
        out.push_str(owner);
        out.push('.');
    }
    out.push_str(&f.name);
    out.push_str(&type_params(&f.type_params));
    out.push('(');
    let mut parts: Vec<String> = Vec::new();
    if let Some(sm) = &f.self_mode {
        match sm.as_str() {
            "self" => parts.push("self".to_string()),
            _ => parts.push(format!("{} self", sm)),
        }
    }
    parts.extend(f.params.iter().map(param));
    out.push_str(&parts.join(", "));
    out.push(')');
    format_returns(&mut out, &f.returns);
    out
}

fn param(p: &ParamDesc) -> String {
    let default = p.default.as_ref().map(|d| format!(" = {d}")).unwrap_or_default();
    format!("{}{}: {}{default}", mode_prefix(&p.mode), p.name, p.type_str)
}

/// The keyword a mode is written with, and its space; none for a borrow.
fn mode_prefix(mode: &str) -> String {
    match mode {
        "borrow" | "" => String::new(),
        m => format!("{} ", m),
    }
}

fn format_returns(out: &mut String, ret: &ReturnsDesc) {
    if ret.ok == "()" && ret.err.is_none() {
        return;
    }
    out.push_str(" -> ");
    out.push_str(&ret.ok);
    if let Some(err) = &ret.err {
        out.push_str(" or ");
        out.push_str(err);
    }
}

fn format_params(out: &mut String, params: &[ParamDesc]) {
    let parts: Vec<String> = params.iter().map(param).collect();
    out.push_str(&parts.join(", "));
}

fn format_type_params_inline(out: &mut String, tps: &Option<Vec<String>>) {
    out.push_str(&type_params(tps));
}

/// `<T: Comparable, comptime N: usize>`, or nothing.
pub(crate) fn type_params(tps: &Option<Vec<String>>) -> String {
    match tps {
        Some(params) if !params.is_empty() => format!("<{}>", params.join(", ")),
        _ => String::new(),
    }
}

fn format_implements(out: &mut String, owner: &str, implements: &Option<Vec<String>>) {
    for i in implements.iter().flatten() {
        out.push_str(&format!("    {owner} implements {i}\n"));
    }
}

fn format_attrs(out: &mut String, attrs: &Option<Vec<String>>) {
    for a in attrs.iter().flatten() {
        out.push_str(&format!("  @{a}\n"));
    }
}

/// `type Id = i64 implements Hashable` or `type alias Bytes = Vec<u8>`.
pub(crate) fn alias_line(a: &AliasDesc) -> String {
    let kind = if a.transparent { "type alias" } else { "type" };
    let mut line = format!("{kind} {}{} = {}", a.name, type_params(&a.type_params), a.type_str);
    if let Some(ifaces) = &a.implements {
        line.push_str(&format!(" implements {}", ifaces.join(", ")));
    }
    line
}

/// `export lexer.Token` or `export lexer.Token as Tok`.
pub(crate) fn export_line(x: &ExportDesc) -> String {
    match &x.alias {
        Some(alias) => format!("export {} as {alias}", x.path.join(".")),
        None => format!("export {}", x.path.join(".")),
    }
}
