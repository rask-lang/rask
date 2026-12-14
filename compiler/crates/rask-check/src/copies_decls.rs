// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! mem.value/CP2–CP6: a `@copies` declaration has to be able to copy.
//!
//! The error lands on the declaration, naming the field (CP4), so a use
//! site never finds out that a type it took for a copying one moves.
//!
//! A generic `@copies` type copies at the instantiations that qualify and
//! moves at the rest (CP5), so it is rejected here only when no type argument
//! could make it qualify: a field of a fixed type that isn't plain data, or
//! fixed fields that are over 16 bytes on their own.

use rask_ast::decl::{Decl, DeclKind, Field};
use rask_ast::Span;
use rask_layout::no_params;
use rask_types::{GenericArg, Type};

use crate::{CopyVerdict, TypeError, TypedProgram};

const LIMIT: u32 = 16;

pub fn check(decls: &[Decl], typed: &TypedProgram) -> Vec<TypeError> {
    let mut found = Vec::new();
    for decl in decls {
        let (name, attrs, type_params) = match &decl.kind {
            DeclKind::Struct(s) => (&s.name, &s.attrs, &s.type_params),
            DeclKind::Enum(e) => (&e.name, &e.attrs, &e.type_params),
            _ => continue,
        };
        let Some(attr) = attrs.iter().find(|a| a.is("copies")) else { continue };
        if attrs.iter().any(|a| a.is("resource")) {
            found.push(TypeError::CopiesResource { type_name: name.to_string(), span: attr.span });
            continue;
        }
        let Some(id) = typed.types.declared_type(decl.id) else { continue };
        let fields = declared_fields(decl, typed, id);
        let params: Vec<&str> = type_params.iter().map(|p| p.name.as_str()).collect();
        let is_param = |n: &str| params.contains(&n);

        // CP2: every field plain data. A type parameter is unknown here,
        // and decided per instantiation.
        let mut moving_field = false;
        for (field, ty) in &fields {
            if typed.types.plain_verdict_with(ty, &is_param, &|_| false) != CopyVerdict::Move {
                continue;
            }
            moving_field = true;
            found.push(TypeError::CopiesFieldMoves {
                type_name: name.to_string(),
                field_ty: typed.types.resolve_type_names(ty).to_string(),
                cause: typed.types.move_cause(ty, &is_param, &|_| false),
                attr_span: attr.span,
                span: whole(field),
            });
        }
        if moving_field {
            continue;
        }

        // CP3: 16 bytes at most. A generic type is sized with every type
        // argument at zero bytes, so what's over is its fixed fields alone.
        let unit_args: Vec<Type> = params.iter().map(|_| Type::Unit).collect();
        let ty = if params.is_empty() {
            Type::Named(id)
        } else {
            Type::Generic { base: id, args: unit_args.iter().cloned().map(|t| GenericArg::Type(Box::new(t))).collect() }
        };
        let size = match typed.types.decl_size_for_copy_rule(id, &unit_args) {
            Some(size) => size as usize,
            None => typed.types.copy_size(&ty, &no_params),
        };
        if size <= LIMIT as usize {
            continue;
        }
        // In memory order, the first field whose end crosses the limit is
        // the one a reader would shrink or take out.
        let over = typed.types.first_field_past(&ty, LIMIT, &no_params);
        let span = over
            .as_ref()
            .and_then(|f| fields.iter().find(|(d, _)| d.name == f.name))
            .map(|(d, _)| whole(d))
            .unwrap_or(decl.span);
        found.push(TypeError::CopiesTooBig {
            type_name: name.to_string(),
            size,
            field: over.map(|f| f.name),
            generic: !params.is_empty(),
            attr_span: attr.span,
            span,
        });
    }
    found
}

/// Each declared field with its checked type: a struct's fields, or every
/// payload of every variant of an enum.
fn declared_fields<'a>(decl: &'a Decl, typed: &TypedProgram, id: rask_types::TypeId) -> Vec<(&'a Field, Type)> {
    match (&decl.kind, typed.types.get(id)) {
        (DeclKind::Struct(s), Some(rask_types::TypeDef::Struct { fields, .. })) => s
            .fields
            .iter()
            .filter_map(|f| fields.iter().find(|(n, _)| *n == f.name).map(|(_, t)| (f, t.clone())))
            .collect(),
        (DeclKind::Enum(e), Some(rask_types::TypeDef::Enum { variants, .. })) => e
            .variants
            .iter()
            .filter_map(|v| variants.iter().find(|(n, _)| *n == v.name).map(|(_, data)| (v, data)))
            .flat_map(|(v, data)| v.fields.iter().zip(data.iter().cloned()))
            .collect(),
        _ => Vec::new(),
    }
}

/// From a field's name to the end of its type.
fn whole(field: &Field) -> Span {
    Span { start: field.name_span.start, end: field.ty_span.end, file_id: field.name_span.file_id }
}
