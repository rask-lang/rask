// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! std.reflect — compile-time type introspection (interpreter implementation).

use std::sync::{Arc, Mutex};
use indexmap::IndexMap;

use rask_ast::ty::TypeExpr;
use rask_check::reflect;

use crate::interp::{Interpreter, RuntimeError};
use crate::value::{StructData, Value};

impl Interpreter {
    /// `reflect.<method><T>()`, with `T` already resolved in the running body.
    ///
    /// `rest` is any further type argument (`implements<T, I>`'s `I`), resolved
    /// the same way; `args` the call's ordinary arguments.
    pub(crate) fn call_reflect_method(
        &self,
        method: &str,
        ty: &TypeExpr,
        rest: &[TypeExpr],
        args: Vec<Value>,
    ) -> Result<Value, RuntimeError> {
        // The type-table questions are answered in rask-types, from the same
        // table native reads.
        let refused = |why: String| RuntimeError::TypeError(why);
        // The written argument, already resolved in the running body, as the
        // checker's type. The playground has no per-call records to read.
        let written = ty;
        let ty = &rask_check::resolve_type_expr(written, &self.types).map_err(|_| {
            refused(format!("reflect.{method}<{}>(): no type by that name", written.source()))
        })?;
        match method {
            "fields" => return self.reflect_fields(written, ty),
            "variants" => return self.reflect_variants(written, ty),
            "methods" => {
                let facts = reflect::methods(&self.types, ty).map_err(refused)?;
                return Ok(Value::vec(facts.into_iter().map(method_info).collect()));
            }
            "params" => {
                let facts = reflect::params(&self.types, ty).map_err(refused)?;
                return Ok(Value::vec(facts.into_iter().map(param_info).collect()));
            }
            "has_method" => {
                let name = string_arg(&args, method)?;
                let facts = reflect::methods(&self.types, ty).map_err(refused)?;
                return Ok(Value::Bool(facts.iter().any(|m| m.name == name)));
            }
            "has_field" => {
                let name = string_arg(&args, method)?;
                return Ok(Value::Bool(reflect::field_names(&self.types, ty).contains(&name)));
            }
            "interfaces" => {
                let names = reflect::interfaces(&self.types, ty).map_err(refused)?;
                return Ok(Value::vec(names.into_iter().map(string_value).collect()));
            }
            "implements" => {
                let Some(iface) = rest.first() else {
                    return Err(refused(
                        "reflect.implements needs the interface too: reflect.implements<T, I>()".into(),
                    ));
                };
                let iface_args = iface
                    .args()
                    .iter()
                    .map(|a| rask_check::resolve_type_expr(a, &self.types))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| refused(format!("reflect.implements: `{}` names no type", iface.source())))?;
                let iface = self.types.interface_object_written(iface, iface_args);
                return reflect::implements(&self.types, ty, &iface).map(Value::Bool).map_err(refused);
            }
            _ => {}
        }

        // The rules are in rask-types so native folds the same answers — each
        // backend deriving its own is how `is_integer<i32>()` came back `false`
        // here while native couldn't lower the call at all (#775).
        match reflect::answer(&self.types, method, ty) {
            reflect::ReflectAnswer::Bool(b) => Ok(Value::Bool(b)),
            reflect::ReflectAnswer::Int(n) => Ok(Value::int(n as i64)),
            reflect::ReflectAnswer::Str(s) => Ok(Value::String(Arc::new(Mutex::new(s)))),
            reflect::ReflectAnswer::Unsupported(why) => Err(RuntimeError::TypeError(format!(
                "reflect.{method}<{}>() can't be answered: {why}", written.source()
            ))),
            reflect::ReflectAnswer::NoSuchMethod => Err(RuntimeError::NoSuchMethod {
                ty: "reflect".to_string(),
                method: method.to_string(),
            }),
        }
    }

    /// The layout of the struct `id` is, with its type arguments substituted.
    ///
    /// A generic instantiation gets its own: `Pair<string>` puts 16 bytes where
    /// `Pair<i64>` puts 8, and reading the shared layout — where every
    /// parameter stands in as a word — would report the field after it at the
    /// wrong offset. Same rule native follows, for the same reason (#781, #968).
    fn struct_layout_of(
        &self,
        id: rask_types::TypeId,
        subst: &[(String, rask_types::Type)],
        params: &[String],
    ) -> Option<rask_layout::StructLayout> {
        if subst.len() != params.len() {
            return None;
        }
        let type_args: Vec<rask_types::Type> = subst.iter().map(|(_, t)| t.clone()).collect();
        self.types.struct_layout(id, &type_args)
    }

    /// reflect.fields<T>() → []FieldInfo
    ///
    /// A generic instantiation is written `Ring<i64>` and declared as `Ring`, so
    /// the declaration is found under the base name and the type arguments are
    /// substituted into the field types — otherwise every generic struct
    /// answered "not a struct type" (#968).
    fn reflect_fields(&self, written: &TypeExpr, ty: &rask_types::Type) -> Result<Value, RuntimeError> {
        let id = reflect::declared_type(&self.types, ty);
        let decl = id
            .and_then(|id| self.struct_decls.get(&self.types.type_name(id)))
            .ok_or_else(|| {
                RuntimeError::TypeError(format!(
                    "reflect.fields<{}>(): not a struct type",
                    written.source()
                ))
            })?;
        let params: Vec<String> = decl.type_params.iter().map(|p| p.name.clone()).collect();
        let subst = reflect::instance_subst(&self.types, ty);
        let declared = |name: &str| match id.and_then(|id| self.types.get(id)) {
            Some(rask_types::TypeDef::Struct { fields, .. }) => {
                fields.iter().find(|(n, _)| n == name).map(|(_, t)| t.clone())
            }
            _ => None,
        };
        let layout = id.and_then(|id| self.struct_layout_of(id, &subst, &params));

        let field_infos: Vec<Value> = decl
            .fields
            .iter()
            .enumerate()
            .map(|(index, f)| {
                let mut fields = IndexMap::new();
                fields.insert(
                    "name".to_string(),
                    Value::String(Arc::new(Mutex::new(f.name.clone()))),
                );
                // The checker declared every field it saw; a missing one
                // reads as an unknown type rather than a guessed name.
                let field_ty = declared(&f.name).unwrap_or(rask_types::Type::Error);
                fields.insert(
                    "type_name".to_string(),
                    Value::String(Arc::new(Mutex::new(
                        reflect::substituted_label(&self.types, &field_ty, &subst),
                    ))),
                );
                let wire = reflect::wire_form(&self.types, &field_ty, &subst);
                fields.insert("wire_kind".to_string(), wire_kind_value(wire.kind));
                fields.insert("wire_optional".to_string(), Value::Bool(wire.optional));
                fields.insert("has_decode".to_string(), Value::Bool(wire.own_decode));
                fields.insert("has_encode".to_string(), Value::Bool(wire.own_encode));
                // Both were 0 here while native reported the truth (#1104).
                // The numbers come from the layout pass mono already runs, so
                // the two backends can't drift into two answers.
                let (offset, size) = layout
                    .as_ref()
                    .and_then(|l| l.fields.iter().find(|fl| fl.name == f.name))
                    .map(|fl| (fl.offset as i64, fl.size as i64))
                    .unwrap_or((0, 0));
                fields.insert("offset".to_string(), Value::int(offset));
                fields.insert("size".to_string(), Value::int(size));
                fields.insert(
                    "is_public".to_string(),
                    Value::Bool(f.visibility.is_pub()),
                );
                // E18: @rename("...") overrides the serialized key name.
                let serial_name = rename_of(&f.attrs).unwrap_or_else(|| f.name.clone());
                fields.insert(
                    "serial_name".to_string(),
                    Value::String(Arc::new(Mutex::new(serial_name))),
                );
                // E13, E19: on the wire unless `private` or `@no_serialize`.
                fields.insert("serialized".to_string(), Value::Bool(f.serialized()));
                // E20/FD6: a declared default (`x: T = v`) or a decode-only
                // @default(expr) makes the field optional during decode.
                fields.insert(
                    "has_default".to_string(),
                    Value::Bool(f.default.is_some() || has_attr(&f.attrs, "default")),
                );
                // AN6: which declaration and field this describes, hidden
                // behind `__` — `field.has<A>()` reads the attachments there.
                fields.insert(
                    "__owner".to_string(),
                    Value::String(Arc::new(Mutex::new(decl.name.clone()))),
                );
                fields.insert("__index".to_string(), Value::int(index as i64));
                Value::Struct(Arc::new(Mutex::new(StructData {
                    name: "FieldInfo".to_string(),
                    fields,
                    resource_id: None,
                    type_args: None,
                })))
            })
            .collect();

        Ok(Value::vec(field_infos))
    }
}

impl Interpreter {
    /// reflect.variants<T>() → []VariantInfo, from the enum's layout — the one
    /// mono computes, with this instantiation's arguments, so the offsets are
    /// the ones native reports.
    fn reflect_variants(&self, written: &TypeExpr, ty: &rask_types::Type) -> Result<Value, RuntimeError> {
        let not_enum = || {
            RuntimeError::TypeError(format!("reflect.variants<{}>(): not an enum type", written.source()))
        };
        // `enums` rather than `type_decls`: it holds the stdlib's enums too,
        // `Ordering` among them.
        let id = reflect::declared_type(&self.types, ty).ok_or_else(not_enum)?;
        let subst = reflect::instance_subst(&self.types, ty);
        let type_args: Vec<rask_types::Type> = subst.iter().map(|(_, t)| t.clone()).collect();
        let layout = self.types.enum_layout(id, &type_args).ok_or_else(not_enum)?;
        let facts = rask_mono::reflect::variant_facts(&layout, &self.types, &subst);
        Ok(Value::vec(facts.into_iter().map(variant_info).collect()))
    }
}

/// A field's wire kind as the `reflect.WireKind` variant it names.
fn wire_kind_value(kind: reflect::WireKind) -> Value {
    Value::stdlib_enum("WireKind", kind.variant(), Vec::new())
}

fn string_value(s: String) -> Value {
    Value::String(Arc::new(Mutex::new(s)))
}

fn info_struct(name: &str, fields: IndexMap<String, Value>) -> Value {
    Value::Struct(Arc::new(Mutex::new(StructData {
        name: name.to_string(),
        fields,
        resource_id: None,
        type_args: None,
    })))
}

/// The name `has_field`/`has_method` ask about.
fn string_arg(args: &[Value], method: &str) -> Result<String, RuntimeError> {
    match args.first() {
        Some(Value::String(s)) => Ok(s.lock().unwrap().clone()),
        _ => Err(RuntimeError::TypeError(format!(
            "reflect.{method}<T>(name) needs the name it's asking about"
        ))),
    }
}

fn method_info(m: reflect::MethodFact) -> Value {
    let mut f = IndexMap::new();
    f.insert("name".to_string(), string_value(m.name));
    f.insert("is_public".to_string(), Value::Bool(m.is_public));
    f.insert("param_count".to_string(), Value::int(m.param_count as i64));
    f.insert("return_type_name".to_string(), string_value(m.return_type_name));
    info_struct("MethodInfo", f)
}

fn param_info(p: reflect::ParamFact) -> Value {
    use rask_ast::ty::ParamMode;
    let mut f = IndexMap::new();
    f.insert("index".to_string(), Value::int(p.index as i64));
    f.insert("type_name".to_string(), string_value(p.type_name));
    f.insert("is_mutate".to_string(), Value::Bool(p.mode == ParamMode::Mutate));
    f.insert("is_take".to_string(), Value::Bool(p.mode == ParamMode::Take));
    // What `param.is<T>()` compares against.
    f.insert("__type".to_string(), Value::ReflectedType(Arc::new(p.ty)));
    info_struct("ParamInfo", f)
}

fn variant_info(v: rask_mono::reflect::VariantFact) -> Value {
    let fields: Vec<Value> = v
        .fields
        .into_iter()
        .map(|p| {
            let mut f = IndexMap::new();
            f.insert("name".to_string(), string_value(p.name.clone()));
            f.insert("type_name".to_string(), string_value(p.type_name));
            f.insert("wire_kind".to_string(), wire_kind_value(p.wire.kind));
            f.insert("wire_optional".to_string(), Value::Bool(p.wire.optional));
            f.insert("has_decode".to_string(), Value::Bool(p.wire.own_decode));
            f.insert("has_encode".to_string(), Value::Bool(p.wire.own_encode));
            f.insert("offset".to_string(), Value::int(p.offset as i64));
            f.insert("size".to_string(), Value::int(p.size as i64));
            // A payload has no visibility or wire annotations of its own.
            f.insert("is_public".to_string(), Value::Bool(true));
            f.insert("serial_name".to_string(), string_value(p.name));
            f.insert("serialized".to_string(), Value::Bool(true));
            f.insert("has_default".to_string(), Value::Bool(p.has_default));
            info_struct("FieldInfo", f)
        })
        .collect();
    let mut f = IndexMap::new();
    f.insert("name".to_string(), string_value(v.name));
    f.insert("has_fields".to_string(), Value::Bool(!fields.is_empty()));
    f.insert("field_count".to_string(), Value::int(fields.len() as i64));
    f.insert("fields".to_string(), Value::vec(fields));
    f.insert("serial_name".to_string(), string_value(v.serial_name));
    info_struct("VariantInfo", f)
}

/// True if the attribute `name` is present, bare or with arguments.
fn has_attr(attrs: &[rask_ast::attr::Attr], name: &str) -> bool {
    rask_ast::attr::has(attrs, name)
}

/// The key `@rename("...")` gives the field, if it has one.
fn rename_of(attrs: &[rask_ast::attr::Attr]) -> Option<String> {
    rask_ast::attr::find(attrs, "rename")?.positional()?.string()
}
