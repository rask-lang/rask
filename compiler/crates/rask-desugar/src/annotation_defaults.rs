// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Fill declared defaults into annotation attachments (type.annotations/AN3).
//!
//! `@indexed()` on a field, where `annotation @indexed { weight: i64 = 1 }`,
//! becomes `@indexed(weight: 1)`. AN3 says an attachment checks like
//! construction of the annotation's record, and construction gets its defaults
//! filled right here in desugar — so attachments do too.
//!
//! Filling early means every later consumer sees a complete attachment: the
//! checker validating it, MIR lowering splicing `get<A>().weight`, and the
//! interpreter answering the same question. None of them has to look the
//! declaration back up, so none of them can disagree about what a default was.
//!
//! Here is also where each attachment learns which declaration it names
//! (`Attr::declared`). Two packages may each declare `@validate`; the
//! attachment is looked up from the package it is written in, the way a type
//! name is: its own package's annotation, an imported name, or
//! `@liba.validate` through a package binding. A dependency's annotation
//! reaches another package only if it is public.

use rask_ast::attr::{Attr, AttrArg, AttrValue};
use rask_ast::decl::{AnnotationDecl, Decl, DeclKind};
use rask_ast::expr::Expr;
use rask_ast::rewrite::{self, Rewrite};
use rask_ast::NodeId;
use std::collections::HashMap;

use crate::scope::{Key, Owner, Scope};

/// One declared annotation, as an attachment needs it.
struct Declared {
    decl: NodeId,
    is_pub: bool,
    defaults: Vec<(String, Expr)>,
}

/// Point every attachment of a user-declared annotation at its declaration
/// and make it name all the annotation's fields. Attachments of
/// compiler-known attributes (`@rename`, `@test`, …) are left alone: nothing
/// declares them.
pub(crate) fn fill_annotation_defaults(decls: &mut [Decl], scope: &Scope) {
    let declared: HashMap<Key, Declared> = decls
        .iter()
        .filter_map(|d| match &d.kind {
            DeclKind::Annotation(ann) => Some((
                scope.key(d, &ann.name),
                Declared { decl: d.id, is_pub: ann.is_pub, defaults: defaults_of(ann) },
            )),
            _ => None,
        })
        .collect();
    if declared.is_empty() {
        return;
    }
    for decl in decls.iter_mut() {
        let from = scope.owner_of(decl.span, None);
        rewrite::rewrite_decl(decl, &mut Attachments { scope, declared: &declared, from });
    }
}

struct Attachments<'a> {
    scope: &'a Scope<'a>,
    declared: &'a HashMap<Key, Declared>,
    /// Whose names the declaration being walked means.
    from: Owner,
}

impl Rewrite for Attachments<'_> {
    fn attr(&mut self, attr: &mut Attr) {
        if !matches!(attr.path.len(), 1 | 2) {
            return;
        }
        let visible = |k: &Key| {
            self.declared.get(k).is_some_and(|d| d.is_pub || k.0 == self.from)
        };
        let Some(key) = self.scope.type_from(self.from, &attr.path, attr.path.len() - 1, visible) else { return };
        let ann = &self.declared[&key];
        attr.declared = Some(ann.decl);
        fill(attr, &ann.defaults);
    }
}

/// Fields with a declared default, as `(name, value)`. The value is the
/// declared expression itself, so a filled attachment is exactly what writing
/// it out by hand would have parsed to, and the checker judges both alike.
fn defaults_of(ann: &AnnotationDecl) -> Vec<(String, Expr)> {
    ann.fields
        .iter()
        .filter_map(|f| Some((f.name.clone(), f.default.clone()?)))
        .collect()
}

fn fill(attr: &mut Attr, defaults: &[(String, Expr)]) {
    if defaults.is_empty() {
        return;
    }
    let given: Vec<String> = attr.labelled().map(|(l, _)| l.to_string()).collect();
    let args = attr.args.get_or_insert_with(Vec::new);
    for (label, value) in defaults {
        if !given.contains(label) {
            args.push(AttrArg { label: Some(label.clone()), value: AttrValue::Expr(value.clone()) });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decls(src: &str) -> Vec<Decl> {
        let lexed = rask_lexer::Lexer::new(src).tokenize();
        let parsed = rask_parser::Parser::new(lexed.tokens).parse();
        assert!(parsed.errors.is_empty(), "{:?}", parsed.errors);
        parsed.decls
    }

    fn field_attrs(decls: &[Decl]) -> Vec<String> {
        decls
            .iter()
            .filter_map(|d| match &d.kind {
                DeclKind::Struct(s) => Some(s),
                _ => None,
            })
            .flat_map(|s| s.fields.iter().flat_map(|f| f.attrs.iter().map(|a| a.to_string())))
            .collect()
    }

    #[test]
    fn fills_the_missing_defaults() {
        let mut d = decls(
            "annotation @indexed { weight: i64 = 1, label: string = \"none\" }\n\
             struct Doc {\n@indexed(weight: 3)\ntitle: string\n@indexed()\nbody: string }",
        );
        let packages = rask_ast::package::Packages::default();
        let scope = crate::scope::Scope::new(&d, &[], &packages, false);
        fill_annotation_defaults(&mut d, &scope);
        assert_eq!(
            field_attrs(&d),
            vec![
                "indexed(weight: 3, label: \"none\")".to_string(),
                "indexed(weight: 1, label: \"none\")".to_string(),
            ]
        );
    }

    #[test]
    fn an_attachment_names_its_declaration() {
        let mut d = decls(
            "annotation @validate { max: i64 = 10 }\n\
             struct Form {\n@validate()\ncode: i64\n@rename(\"c\")\nother: i64 }",
        );
        let packages = rask_ast::package::Packages::default();
        let scope = crate::scope::Scope::new(&d, &[], &packages, false);
        fill_annotation_defaults(&mut d, &scope);
        let DeclKind::Struct(s) = &d[1].kind else { panic!() };
        assert_eq!(s.fields[0].attrs[0].declared, Some(d[0].id));
        assert_eq!(s.fields[1].attrs[0].declared, None);
    }

    #[test]
    fn compiler_known_attributes_are_left_alone() {
        let mut d = decls(
            "annotation @indexed { weight: i64 = 1 }\n\
             struct Doc {\n@rename(\"t\")\ntitle: string }",
        );
        let packages = rask_ast::package::Packages::default();
        let scope = crate::scope::Scope::new(&d, &[], &packages, false);
        fill_annotation_defaults(&mut d, &scope);
        assert_eq!(field_attrs(&d), vec!["rename(\"t\")".to_string()]);
    }
}
