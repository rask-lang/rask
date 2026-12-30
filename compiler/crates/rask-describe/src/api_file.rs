// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! A project's `rask.api` file (tool.describe/AF1–AF7): every public item of
//! the root package and its subpackages on a line of its own, prefixed with
//! the package and named in full, so a diff line says by itself what changed.

use std::collections::BTreeMap;

use crate::text::{signature, type_params};
use crate::types::*;

pub const FILE_NAME: &str = "rask.api";

/// One package's part of the file.
pub struct PackageApi {
    /// How an importer names it: `parse`, `parse.lexer`.
    pub path: String,
    /// Its files' public items.
    pub modules: Vec<ModuleDescription>,
    /// What the checker concluded about each public type, by type name:
    /// `Key copies`, `Key derives Hashable`, `Pair<i64> is linear` (AF3).
    pub facts: BTreeMap<String, Vec<String>>,
}

/// One top-level item and the lines under it.
#[derive(Default)]
struct Item {
    name: String,
    head: Option<String>,
    /// Fields and variants, in declaration order: order is layout.
    ordered: Vec<String>,
    implements: Vec<String>,
    methods: Vec<String>,
}

/// The text of `rask.api` for `packages`.
pub fn api_file(packages: &[PackageApi]) -> String {
    let mut groups: Vec<(&str, Item, Vec<String>)> = Vec::new();
    for pkg in packages {
        for mut item in items(&pkg.modules) {
            let mut facts = pkg.facts.get(&item.name).cloned().unwrap_or_default();
            facts.sort();
            item.implements.sort();
            item.methods.sort();
            groups.push((&pkg.path, item, facts));
        }
    }
    groups.sort_by(|a, b| (a.0, &a.1.name, &a.1.head).cmp(&(b.0, &b.1.name, &b.1.head)));

    let root = packages.first().map(|p| p.path.as_str()).unwrap_or_default();
    let mut out = format!(
        "// Public API of package `{root}` and its subpackages. Written by `rask api --write`; `rask check` fails when it's stale.\n"
    );
    for (path, item, facts) in groups {
        let lines = item.head.iter().chain(&facts).chain(&item.ordered).chain(&item.implements).chain(&item.methods);
        for line in lines {
            out.push_str(&format!("{path}: {line}\n"));
        }
    }
    out
}

/// A package's items, its files merged: a type's methods may sit in another
/// file's `extend` block.
fn items(modules: &[ModuleDescription]) -> Vec<Item> {
    let mut types: Vec<Item> = Vec::new();
    let mut others: Vec<Item> = Vec::new();
    let alone = |name: &str, head: String| Item { name: name.to_string(), head: Some(head), ..Item::default() };

    for m in modules {
        for s in &m.types {
            let item = type_item(&mut types, &s.name);
            if s.extended != Some(true) {
                // Private fields aren't API, but that a type has them is: no
                // literal outside the package builds it (SV3).
                let hidden = if s.hidden_fields == Some(true) { " { .. }" } else { "" };
                item.head = Some(format!("{}struct {}{}{hidden}", attrs(&s.attrs), s.name, type_params(&s.type_params)));
                item.ordered.extend(s.fields.iter().map(|f| field(&s.name, f)));
            }
            members(item, &s.name, &s.implements, &s.methods);
        }
        for e in &m.enums {
            let item = type_item(&mut types, &e.name);
            let backing = e.backing.as_ref().map(|t| format!(": {t}")).unwrap_or_default();
            item.head = Some(format!("{}enum {}{}{backing}", attrs(&e.attrs), e.name, type_params(&e.type_params)));
            item.ordered.extend(e.variants.iter().map(|v| variant(&e.name, v)));
            members(item, &e.name, &e.implements, &e.methods);
        }
        for t in &m.interfaces {
            let item = type_item(&mut types, &t.name);
            let mut head = String::new();
            if t.r#unsafe == Some(true) {
                head.push_str("unsafe ");
            }
            if t.duck == Some(true) {
                head.push_str("duck ");
            }
            head.push_str(&format!("interface {}{}", t.name, type_params(&t.type_params)));
            if let Some(ext) = &t.extends {
                head.push_str(&format!(": {}", ext.join(" + ")));
            }
            item.head = Some(head);
            item.ordered.extend(t.assoc_types.iter().flatten().map(|a| format!("{}.{a}", t.name)));
            item.methods.extend(t.methods.iter().map(|f| signature(f, Some(&t.name))));
        }
        for u in &m.unions {
            let item = type_item(&mut types, &u.name);
            item.head = Some(format!("union {}", u.name));
            item.ordered.extend(u.fields.iter().map(|f| field(&u.name, f)));
        }
        for a in &m.aliases {
            let kind = if a.transparent { "type alias" } else { "type" };
            let mut line = format!("{kind} {}{} = {}", a.name, type_params(&a.type_params), a.type_str);
            if let Some(ifaces) = &a.implements {
                line.push_str(&format!(" implements {}", ifaces.join(", ")));
            }
            type_item(&mut types, &a.name).head = Some(line);
        }
        for f in &m.functions {
            others.push(alone(&f.name, signature(f, None)));
        }
        for c in &m.constants {
            let ty = c.type_str.as_ref().map(|t| format!(": {t}")).unwrap_or_default();
            let value = c.value.as_ref().map(|v| format!(" = {v}")).unwrap_or_default();
            others.push(alone(&c.name, format!("const {}{ty}{value}", c.name)));
        }
        for x in &m.exports {
            let path = x.path.join(".");
            let (name, line) = match &x.alias {
                Some(alias) => (alias.clone(), format!("export {path} as {alias}")),
                None => (x.path.last().cloned().unwrap_or_default(), format!("export {path}")),
            };
            others.push(alone(&name, line));
        }
    }
    types.extend(others);
    types
}

/// The item for type `name`, made the first time it's seen.
fn type_item<'a>(types: &'a mut Vec<Item>, name: &str) -> &'a mut Item {
    match types.iter().position(|i| i.name == name) {
        Some(i) => &mut types[i],
        None => {
            types.push(Item { name: name.to_string(), ..Item::default() });
            types.last_mut().unwrap()
        }
    }
}

fn members(item: &mut Item, owner: &str, implements: &Option<Vec<String>>, methods: &[FunctionDesc]) {
    item.implements.extend(implements.iter().flatten().map(|i| format!("{owner} implements {i}")));
    item.methods.extend(methods.iter().map(|f| signature(f, Some(owner))));
}

/// Attributes that change what an item is (`@copies`, `@resource`,
/// `@rename("id")`), written before it in name order, since their order
/// means nothing. Lint switches aren't API.
fn attrs(attrs: &Option<Vec<String>>) -> String {
    let mut kept: Vec<&String> = attrs
        .iter()
        .flatten()
        .filter(|a| !matches!(a.split('(').next().unwrap_or(a), "allow" | "deny" | "warn"))
        .collect();
    kept.sort();
    kept.iter().map(|a| format!("@{a} ")).collect()
}

fn field(owner: &str, f: &FieldDesc) -> String {
    let default = f.default.as_ref().map(|d| format!(" = {d}")).unwrap_or_default();
    format!("{}{owner}.{}: {}{default}", attrs(&f.attrs), f.name, f.type_str)
}

fn variant(owner: &str, v: &VariantDesc) -> String {
    let value = v.value.map(|n| format!(" = {n}")).unwrap_or_default();
    if v.fields.is_empty() {
        return format!("{owner}.{}{value}", v.name);
    }
    let fields: Vec<String> = v
        .fields
        .iter()
        .map(|f| if rask_ast::decl::is_positional_field_name(&f.name) { f.type_str.clone() } else { format!("{}{}: {}", attrs(&f.attrs), f.name, f.type_str) })
        .collect();
    format!("{owner}.{}({}){value}", v.name, fields.join(", "))
}

/// The lines that differ between two API files, in order: `('-', line)` for
/// one only `old` has, `('+', line)` for one only `new` has. Comments and
/// blank lines don't count.
pub fn diff(old: &str, new: &str) -> Vec<(char, String)> {
    let keep = |t: &str| -> Vec<String> {
        t.lines().map(str::trim_end).filter(|l| !l.is_empty() && !l.starts_with("//")).map(str::to_string).collect()
    };
    let (a, b) = (keep(old), keep(new));
    // Longest common subsequence, then a walk that emits what isn't in it.
    let mut lcs = vec![vec![0u32; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            lcs[i][j] = if a[i] == b[j] { lcs[i + 1][j + 1] + 1 } else { lcs[i + 1][j].max(lcs[i][j + 1]) };
        }
    }
    let (mut i, mut j, mut out) = (0, 0, Vec::new());
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            i += 1;
            j += 1;
        } else if i < a.len() && (j == b.len() || lcs[i + 1][j] >= lcs[i][j + 1]) {
            out.push(('-', a[i].clone()));
            i += 1;
        } else {
            out.push(('+', b[j].clone()));
            j += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::diff;

    #[test]
    fn a_changed_line_is_a_removal_then_an_addition() {
        let d = diff("// c\nparse: func a()\nparse: func b()\n", "parse: func a()\nparse: func b(x: i64)\n");
        assert_eq!(d, vec![('-', "parse: func b()".to_string()), ('+', "parse: func b(x: i64)".to_string())]);
    }

    #[test]
    fn comments_and_blank_lines_are_not_differences() {
        assert!(diff("// one\n\nparse: func a()\n", "// two\nparse: func a()\n").is_empty());
    }
}
