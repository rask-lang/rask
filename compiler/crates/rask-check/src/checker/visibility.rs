// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Who may call a method (struct.modules/V1, V2, V5) or reach a field by
//! name (type.structs/S4).
//!
//! A `private` method is for its own type's methods. A method without
//! `public` belongs to the package that declared it, and the stdlib is a
//! package of its own. A method in a conformance block has no visibility of
//! its own: it is part of the conformance.
//!
//! Checked once inference has settled every callee, against the call's own
//! position: the type whose methods it sits in, and the package its span
//! belongs to. Neither can be read off the checker's mode when a deferred
//! constraint is solved, which is why the check waits for this pass.

use rask_ast::{NodeId, Span};

use super::errors::TypeError;
use super::type_defs::Callee;
use super::type_table::TypeOwner;
use super::TypeChecker;

use rask_types::{Type, TypeDef, TypeId};

/// Who may call a method that isn't public.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MethodAccess {
    /// `private` (V5): the type's own methods only.
    Private,
    /// No `public` (V1): code in the declaring package.
    Package(TypeOwner),
}

/// A method call, with where it was written.
pub(super) struct PlacedCall {
    pub call: NodeId,
    pub span: Span,
    /// The type whose methods the call sits in, if any.
    pub inside: Option<TypeId>,
    /// The receiver is a value (`p.make()`), not a type (`Point.make()`).
    pub on_value: bool,
    /// The receiver is spelled as a type: a name that is a type and not a
    /// local. Not `!on_value`, which also holds for a name inference hadn't
    /// bound yet when the call was first recorded.
    pub on_type: bool,
}

impl TypeChecker {
    /// Remember a method call for `validate_method_visibility`. A body can be
    /// inferred more than once; the first record stands.
    pub(super) fn note_method_call(&mut self, call: NodeId, span: Span, on_value: bool, on_type: bool) {
        if self.in_derived_body || self.method_calls.iter().any(|c| c.call == call) {
            return;
        }
        let inside = self.inside_type();
        self.method_calls.push(PlacedCall { call, span, inside, on_value, on_type });
    }

    /// A method with no `self` called on a value: `p.make()` for a static
    /// `make()`. Native called it and dropped the receiver; the interpreter
    /// passed the receiver as an extra argument and failed. A static method
    /// is reached through its type, `Point.make()`.
    ///
    /// And the other way round: a method with `self` called through its type,
    /// `Point.show()`, which has no value to hand it.
    pub(super) fn validate_static_calls_on_values(&mut self) {
        let mut found = Vec::new();
        for placed in &self.method_calls {
            let Some(Callee::Method { recv, method, .. }) = self.call_targets.get(&placed.call) else {
                continue;
            };
            let recv = self.resolve_named(&self.ctx.apply(recv));
            let (Type::Named(id) | Type::Generic { base: id, .. }) = recv else { continue };
            let sig = match self.types.get(id) {
                Some(TypeDef::Struct { methods, .. })
                | Some(TypeDef::Enum { methods, .. })
                | Some(TypeDef::NominalAlias { methods, .. }) => methods.iter().find(|m| &m.name == method),
                _ => None,
            };
            let Some(sig) = sig else { continue };
            let is_static = matches!(sig.self_param, rask_types::SelfParam::None);
            if placed.on_value && is_static {
                found.push(TypeError::StaticCallOnValue {
                    ty: self.types.shown_name(id),
                    method: method.clone(),
                    span: placed.span,
                });
            } else if placed.on_type && !is_static {
                found.push(TypeError::InstanceCallOnType {
                    ty: self.types.shown_name(id),
                    method: method.clone(),
                    span: placed.span,
                });
            }
        }
        self.errors.extend(found);
    }

    /// The package a span's code belongs to.
    fn owner_of_span(&self, span: Span) -> TypeOwner {
        if span.file_id >= rask_stdlib::stubs::STDLIB_FILE_ID_BASE {
            return TypeOwner::Stdlib;
        }
        match self.package_of(span) {
            Some(p) => TypeOwner::Package(p.to_string()),
            None => TypeOwner::Program,
        }
    }

    pub(super) fn validate_method_visibility(&mut self) {
        let calls = std::mem::take(&mut self.method_calls);
        for placed in &calls {
            // A placeholder (`{b:debug}`, `{x}`) is the formatter calling the
            // type's `debug` or `to_string` hook, like `b[i]` calling `index`:
            // the author wrote it for formatting to reach, `public` or not.
            if self.fmt_spec_calls.contains_key(&placed.call) {
                continue;
            }
            let Some(Callee::Method { recv, method, .. }) = self.call_targets.get(&placed.call) else {
                continue;
            };
            let recv = self.resolve_named(&self.ctx.apply(recv));
            let method = method.clone();
            let Some(access) = self.method_access(&recv, &method) else { continue };
            let allowed = match &access {
                MethodAccess::Private => matches!(
                    recv,
                    Type::Named(id) | Type::Generic { base: id, .. } if placed.inside == Some(id)
                ),
                MethodAccess::Package(owner) => *owner == self.owner_of_span(placed.span),
            };
            if allowed {
                continue;
            }
            let ty = super::receiver_name(&recv, &self.types).unwrap_or_else(|| recv.to_string());
            let declared_by = match access {
                MethodAccess::Private => None,
                MethodAccess::Package(owner) => Some(owner.describe()),
            };
            self.errors.push(TypeError::MethodNotVisible { ty, method, declared_by, span: placed.span });
        }
    }

    /// The restriction on calling `method` on `recv`, when it has one.
    ///
    /// A type the checker holds answers from its own record. A builtin it
    /// doesn't (`string`) has its methods in the stdlib's stub registry, and
    /// those are the stdlib's.
    fn method_access(&self, recv: &Type, method: &str) -> Option<MethodAccess> {
        if let Type::Named(id) | Type::Generic { base: id, .. } = recv {
            return self.types.method_access(*id, method).cloned();
        }
        let prefix = super::receiver_name(recv, &self.types)?;
        let stub = rask_stdlib::lookup_method(&prefix, method)?;
        (!stub.is_pub).then_some(MethodAccess::Package(TypeOwner::Stdlib))
    }

    /// Why the code at `span` may not name `field` of struct `type_id`, when
    /// it may not. `inside` is the type whose methods that code sits in.
    ///
    /// A `private` field is for the type's own methods, in the package that
    /// declared it: another package may extend the type but not reach its
    /// private fields. A field without `public` is for the declaring package,
    /// the way a method without `public` is, except to `v.(f.name)`, which
    /// reads any non-private field (encoding.md).
    pub(super) fn field_not_visible(
        &self,
        type_id: TypeId,
        field: &str,
        inside: Option<TypeId>,
        span: Span,
    ) -> Option<TypeError> {
        if self.in_derived_body {
            return None;
        }
        let Some(TypeDef::Struct { fields, private_fields, field_decls, .. }) = self.types.get(type_id)
        else {
            return None;
        };
        let at = fields.iter().position(|(f, _)| f == field)?;
        let owner = self.types.declared_by(type_id);
        let declared_by = if private_fields.iter().any(|p| p == field) {
            // The type's own extend blocks, not one another package wrote.
            if inside == Some(type_id) && owner == self.owner_of_span(span) {
                return None;
            }
            None
        } else {
            if field_decls.get(at).is_none_or(|d| d.is_public) || self.reflected_reads.contains(&span) {
                return None;
            }
            if owner == self.owner_of_span(span) {
                return None;
            }
            Some(owner.describe())
        };
        Some(TypeError::FieldNotVisible { ty: self.types.shown_name(type_id), field: field.to_string(), declared_by, span })
    }

    /// The type whose methods the code being checked sits in.
    pub(super) fn inside_type(&self) -> Option<TypeId> {
        self.self_type_id(self.current_self_type.as_ref())
    }

    /// The type a recorded `self` type names.
    pub(super) fn self_type_id(&self, self_type: Option<&Type>) -> Option<TypeId> {
        match self_type.map(|t| self.resolve_named(t)) {
            Some(Type::Named(id)) | Some(Type::Generic { base: id, .. }) => Some(id),
            _ => None,
        }
    }
}
