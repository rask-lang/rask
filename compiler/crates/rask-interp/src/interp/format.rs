// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! String formatting and interpolation.

use rask_ast::fmt_spec::{pad, parse_spec, FormatSpec, SpecType};

use rask_types::Type;

use crate::value::{GenericFrame, Value};

use super::{Interpreter, RuntimeError};

impl Interpreter {
    /// A type name as the program wrote it. Part of the workaround in
    /// `type_names` (#2344): this interpreter's copy of the program calls a
    /// type that shares its name by its symbol (`ParseError#57`), which a
    /// printed value doesn't show.
    fn written_type_name(&self, name: &str) -> String {
        match self.types.get_type_id(name) {
            Some(id) if self.types.type_name(id) == name => self.types.written_type_name(id),
            _ => name.to_string(),
        }
    }

    pub(super) fn format_string(&mut self, template: &str, args: &[Value]) -> Result<String, RuntimeError> {
        let mut result = String::new();
        let mut chars = template.chars().peekable();
        let mut arg_index = 0usize;

        while let Some(c) = chars.next() {
            if c == '{' {
                if chars.peek() == Some(&'{') {
                    chars.next();
                    result.push('{');
                    continue;
                }
                let mut spec_str = String::new();
                while let Some(&next) = chars.peek() {
                    if next == '}' {
                        chars.next();
                        break;
                    }
                    spec_str.push(chars.next().unwrap());
                }
                let (arg_id, fmt_spec) = if let Some(colon_pos) = spec_str.find(':') {
                    let id_part = &spec_str[..colon_pos];
                    let spec_part = &spec_str[colon_pos + 1..];
                    (id_part.to_string(), Some(spec_part.to_string()))
                } else {
                    (spec_str, None)
                };

                let value = if arg_id.is_empty() {
                    if arg_index < args.len() {
                        let v = args[arg_index].clone();
                        arg_index += 1;
                        v
                    } else {
                        return Err(RuntimeError::TypeError(format!(
                            "format() not enough arguments (expected at least {})",
                            arg_index + 1
                        )));
                    }
                } else if let Ok(idx) = arg_id.parse::<usize>() {
                    if idx < args.len() {
                        args[idx].clone()
                    } else {
                        return Err(RuntimeError::TypeError(format!(
                            "format() argument index {} out of range (have {} args)",
                            idx,
                            args.len()
                        )));
                    }
                } else {
                    self.resolve_named_placeholder(&arg_id)?
                };

                match fmt_spec {
                    Some(spec) => {
                        let formatted = self.apply_format_spec(&value, &spec)?;
                        result.push_str(&formatted);
                    }
                    None => {
                        result.push_str(&format!("{}", value));
                    }
                }
            } else if c == '}' {
                if chars.peek() == Some(&'}') {
                    chars.next();
                    result.push('}');
                } else {
                    result.push('}');
                }
            } else {
                result.push(c);
            }
        }

        Ok(result)
    }

    /// Resolve a named placeholder like "name" or "obj.field" from the environment.
    fn resolve_named_placeholder(&self, name: &str) -> Result<Value, RuntimeError> {
        let parts: Vec<&str> = name.split('.').collect();
        if let Some(val) = self.env.get(parts[0]) {
            let mut current = val.clone();
            for &part in &parts[1..] {
                let next = match &current {
                    Value::Struct(s) => {
                        s.lock().unwrap().fields.get(part).cloned().unwrap_or(Value::Unit)
                    }
                    _ => {
                        return Err(RuntimeError::TypeError(format!(
                            "cannot access field '{}' on {}",
                            part,
                            current.type_name()
                        )));
                    }
                };
                current = next;
            }
            Ok(current)
        } else {
            Err(RuntimeError::UndefinedVariable(parts[0].to_string()))
        }
    }

    /// A runtime template (`format(t, …)` where `t` isn't a literal) still
    /// parses its specs here. Static templates never reach this — the desugar
    /// pass turns them into `__fmt` calls (std.fmt/CM5).
    fn apply_format_spec(&mut self, value: &Value, spec: &str) -> Result<String, RuntimeError> {
        match parse_spec(spec) {
            Some(parsed) => self.render_spec(value, None, parsed, format!("{}", value)),
            None => Err(RuntimeError::TypeError(format!("`{}` is not a format spec", spec))),
        }
    }

    /// Render `value` under `spec`. `display` is what the value's own
    /// `to_string()` gives — passed in so a user `Displayable` impl can be
    /// consulted by the caller that has the interpreter mutably.
    pub(crate) fn render_spec(
        &mut self,
        value: &Value,
        ty: Option<&Type>,
        spec: FormatSpec,
        display: String,
    ) -> Result<String, RuntimeError> {
        // A radix spec shows the bit pattern at the value's own width: an
        // `i8` of -1 is `ff`, not the 64-bit word it is carried in (std.fmt/S3).
        let as_int = |v: &Value| match v {
            Value::Int(n, kind) => Some(match kind.bits() {
                Some(bits) if bits < 64 => *n & ((1i64 << bits) - 1),
                _ => *n,
            }),
            Value::Char(c) => Some(*c as i64),
            Value::Bool(b) => Some(*b as i64),
            _ => None,
        };

        let base = match spec.ty {
            SpecType::Debug => self.debug_format(value, ty)?,
            // `.n` on `e` is the mantissa's decimals: `{:.2e}` of 1.5 is `1.50e0`.
            SpecType::Exp => {
                let as_float = match value {
                    Value::Float(n, _) => Some(*n),
                    Value::Int(n, _) => Some(*n as f64),
                    _ => None,
                };
                match (as_float, spec.precision) {
                    (Some(n), Some(prec)) => format!("{:.prec$e}", n, prec = prec),
                    (Some(n), None) => format!("{:e}", n),
                    (None, _) => display,
                }
            }
            SpecType::Hex { upper } => match as_int(value) {
                Some(n) if upper => format!("{:X}", n),
                Some(n) => format!("{:x}", n),
                None => display,
            },
            SpecType::Binary => match as_int(value) {
                Some(n) => format!("{:b}", n),
                None => display,
            },
            SpecType::Octal => match as_int(value) {
                Some(n) => format!("{:o}", n),
                None => display,
            },
            SpecType::Display => match (spec.precision, value) {
                (Some(prec), Value::Float(n, _)) => format!("{:.prec$}", n, prec = prec),
                // Precision on a string truncates it — the one non-float use
                // the grammar allows.
                (Some(prec), Value::String(_)) => display.chars().take(prec).collect(),
                _ => display,
            },
        };

        let numeric = matches!(
            value,
            Value::Int(..) | Value::Float(_, _) | Value::Int128(_) | Value::Uint128(_)
        );
        Ok(pad(&base, spec.width, spec.effective_align(numeric), spec.fill))
    }

    /// Quote a string for `{:debug}`, escaping what would otherwise make the
    /// output unreadable — `a"b` came out as `"a"b"`, three quotes and no way
    /// to tell which one closed it. Matches `rask_string_debug` in the runtime.
    fn quote_debug(s: &str) -> String {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('"');
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                    out.push_str(&format!("\\x{:02x}", c as u32));
                }
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }

    /// `{value:debug}`. `ty` is the value's checked type where the caller
    /// knows it: values don't carry their type arguments, and a `debug`
    /// written for one instance (`extend Bx<i64>`) is filed under a name of
    /// its own that only the type finds. The parts' types follow from it.
    pub(crate) fn debug_format(&mut self, value: &Value, ty: Option<&Type>) -> Result<String, RuntimeError> {
        // A value can nest deeper than one stack holds (#2084).
        if crate::stack_nearly_exhausted() {
            return crate::grow_interp_stack(|| self.debug_format(value, ty));
        }
        // A type's own `debug` wins over the built-in form, at any depth, as
        // on native (#2974). The checker already refused any `debug` that
        // isn't `func debug(self) -> string`.
        if let Some((own, frame)) = self.own_debug(value, ty) {
            return match self.call_method_body(&own, vec![value.clone()], frame)? {
                Value::String(ref s) => Ok(s.lock().unwrap().clone()),
                other => Ok(format!("{}", other)),
            };
        }
        Ok(match value {
            Value::String(s) => Self::quote_debug(&s.lock().unwrap()),
            Value::Bytes(b) => rask_ast::token::bytes_literal(b),
            Value::Char(c) => format!("'{}'", c),
            Value::Vec(v) => {
                let items: Vec<Value> = v.lock().unwrap().items.clone();
                let elem = type_arg(ty, 0);
                let items =
                    items.iter().map(|v| self.debug_format(v, elem.as_ref())).collect::<Result<Vec<_>, _>>()?;
                format!("[{}]", items.join(", "))
            }
            // Parens, and a one-element tuple keeps its comma — `(1,)` is a
            // tuple where `(1)` is a parenthesized number.
            Value::Tuple(items) => {
                let elems = match ty {
                    Some(Type::Tuple(ts)) => ts.clone(),
                    _ => Vec::new(),
                };
                let parts = items
                    .iter()
                    .enumerate()
                    .map(|(i, v)| self.debug_format(v, elems.get(i)))
                    .collect::<Result<Vec<_>, _>>()?;
                if parts.len() == 1 {
                    format!("({},)", parts[0])
                } else {
                    format!("({})", parts.join(", "))
                }
            }
            Value::Struct(ref s) => {
                // Printed the way it's built: `Point(x: 1, y: 2)`. A program
                // type sharing a stdlib type's name carries a symbol of its
                // own; it prints as written.
                let (name, fields) = {
                    let guard = s.lock().unwrap();
                    let fields: Vec<(String, Value)> =
                        guard.fields.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                    (guard.name.clone(), fields)
                };
                let field_types = ty.and_then(|t| self.struct_field_types(t)).unwrap_or_default();
                let field_ty = |f: &str| field_types.iter().find(|(n, _)| n == f).map(|(_, t)| t.clone());
                // A struct that reads as one of its fields renders as that
                // field (std.fmt/G6), as native does.
                let reads_as = self.types.get_type_id(&name).and_then(|id| match self.types.get(id) {
                    Some(rask_types::TypeDef::Struct { reads_as, .. }) => reads_as.clone(),
                    _ => None,
                });
                if let Some((k, v)) = reads_as.and_then(|r| fields.iter().find(|(k, _)| *k == r)) {
                    return self.debug_format(v, field_ty(k).as_ref());
                }
                let name = self.written_type_name(&name);
                let field_strs = fields
                    .iter()
                    .map(|(k, v)| Ok(format!("{}: {}", k, self.debug_format(v, field_ty(k).as_ref())?)))
                    .collect::<Result<Vec<_>, RuntimeError>>()?;
                format!("{}({})", name, field_strs.join(", "))
            }
            // A map's iteration order is unspecified and seeded per process
            // (std.collections, determinism/D7) — this interpreter seeds it
            // too, in `map_entries_seeded` — so there is no runtime order to
            // print. The renderer picks one: sorted by key, or by the rendered
            // entry when the key has no ordering (a struct, a tuple). Native
            // does the same, in `debug_render_map_loop`.
            Value::Map(m) => {
                let pairs: Vec<(Value, Value)> =
                    m.lock().unwrap().iter().map(|(k, v)| (k.value.clone(), v.clone())).collect();
                let (key_ty, val_ty) = (type_arg(ty, 0), type_arg(ty, 1));
                let mut entries = pairs
                    .iter()
                    .map(|(k, v)| {
                        let (kt, vt) = (self.debug_format(k, key_ty.as_ref())?, self.debug_format(v, val_ty.as_ref())?);
                        Ok((debug_sort_key(k), kt, vt))
                    })
                    .collect::<Result<Vec<(Option<DebugKey>, String, String)>, RuntimeError>>()?;
                if entries.is_empty() {
                    return Ok("Map {}".to_string());
                }
                if entries.iter().all(|(k, _, _)| k.is_some()) {
                    entries.sort_by(|a, b| a.0.cmp(&b.0));
                } else {
                    entries.sort_by(|a, b| (&a.1, &a.2).cmp(&(&b.1, &b.2)));
                }
                let parts: Vec<String> = entries
                    .iter()
                    .map(|(_, k, v)| format!("{}: {}", k, v))
                    .collect();
                format!("Map {{ {} }}", parts.join(", "))
            }
            // A link renders as the node it names (fmt/G6), in the node's own
            // debug form.
            Value::Link { node, .. } => {
                let node = node.lock().unwrap().clone();
                let node_ty = type_arg(ty, 0);
                self.debug_format(&Value::Struct(std::sync::Arc::new(std::sync::Mutex::new(node))), node_ty.as_ref())?
            }
            // `T?` and `T or E` render as what they hold (fmt/G6): the payload's
            // own form, or `none` for an absent optional. The wrapper's own
            // name isn't something a program writes.
            Value::Enum { name, variant, fields, .. }
                if (name == "Option" || name == "Result") && fields.len() <= 1 =>
            {
                let payload_ty = match ty {
                    Some(Type::Result { ok, err }) => Some(if variant == "Err" { (**err).clone() } else { (**ok).clone() }),
                    _ => type_arg(ty, if variant == "Err" { 1 } else { 0 }),
                };
                match fields.first() {
                    Some(payload) => self.debug_format(payload, payload_ty.as_ref())?,
                    None => "none".to_string(),
                }
            }
            Value::Enum { name, variant, fields, .. } => {
                // A named variant prints its field names, as it's built.
                let declared: Vec<String> = self
                    .enums
                    .get(name.as_str())
                    .and_then(|e| e.variants.iter().find(|v| v.name == *variant))
                    .map(|v| v.fields.iter().map(|f| f.name.clone()).collect())
                    .unwrap_or_default();
                let payload_types = ty.and_then(|t| self.variant_payload_types(t, variant)).unwrap_or_default();
                let name = self.written_type_name(name);
                if fields.is_empty() {
                    format!("{}.{}", name, variant)
                } else {
                    let field_strs = fields
                        .iter()
                        .enumerate()
                        .map(|(i, v)| {
                            let text = self.debug_format(v, payload_types.get(i))?;
                            Ok(match declared.get(i) {
                                Some(f) if !rask_ast::decl::is_positional_field_name(f) => format!("{}: {}", f, text),
                                _ => text,
                            })
                        })
                        .collect::<Result<Vec<_>, RuntimeError>>()?;
                    format!("{}.{}({})", name, variant, field_strs.join(", "))
                }
            }
            // A newtype with no `debug` of its own renders as what it wraps.
            Value::Nominal { inner, .. } => {
                let wraps = ty.and_then(|t| self.types.newtype_wraps(t));
                self.debug_format(inner, wraps.as_ref())?
            }
            _ => format!("{}", value),
        })
    }

    /// The `debug` a value of `ty` has written for it, with what the block's
    /// type parameters stand for. Without a usable type, the one written for
    /// every instance of the value's type.
    fn own_debug(&self, value: &Value, ty: Option<&Type>) -> Option<(std::sync::Arc<rask_ast::decl::FnDecl>, GenericFrame)> {
        let ty = ty.filter(|t| matches!(t, Type::Named(_) | Type::Generic { .. }));
        let Some(ty) = ty else {
            return self.user_method(value, "debug").map(|f| (f, None));
        };
        let sig = rask_check::reflect::instance_method(&self.types, ty, "debug")
            .filter(|sig| sig.origin.has_body())?;
        let owner = match value {
            Value::Struct(s) => s.lock().unwrap().name.split('.').next().unwrap_or_default().to_string(),
            Value::Enum { name, .. } => name.clone(),
            Value::Nominal { type_name, .. } => type_name.clone(),
            _ => return None,
        };
        let body = self.methods.get(&owner)?.get(&sig.name)?.clone();
        if body.body_lives_elsewhere() {
            return None;
        }
        let subst: std::collections::HashMap<String, Type> =
            rask_check::reflect::instance_subst(&self.types, ty).into_iter().collect();
        Some((body, (!subst.is_empty()).then(|| std::sync::Arc::new(subst))))
    }

    pub(super) fn interpolate_string(&mut self, s: &str) -> Result<String, RuntimeError> {
        let mut result = String::new();
        let mut chars = s.chars().peekable();

        while let Some(c) = chars.next() {
            if c == '{' {
                if chars.peek() == Some(&'{') {
                    result.push('{');
                    result.push('{');
                    chars.next();
                    continue;
                }
                let mut expr_str = String::new();
                let mut closed = false;
                while let Some(&next) = chars.peek() {
                    if next == '}' {
                        chars.next();
                        closed = true;
                        break;
                    }
                    expr_str.push(chars.next().unwrap());
                }
                // No closing brace — pass the text through as-is. Re-emitting a
                // `}` here turned the one-character string `"{"` into `"{}"`,
                // so it compared unequal to the same literal on native.
                if !closed {
                    result.push('{');
                    result.push_str(&expr_str);
                    continue;
                }
                if expr_str.is_empty() || expr_str.starts_with(':') {
                    result.push('{');
                    result.push_str(&expr_str);
                    result.push('}');
                    continue;
                }
                let (expr_part, fmt_spec) = if let Some(colon_pos) = expr_str.find(':') {
                    (&expr_str[..colon_pos], Some(&expr_str[colon_pos..]))
                } else {
                    (expr_str.as_str(), None)
                };
                let value = self.eval_interpolation_expr(expr_part)?;
                if let Some(spec) = fmt_spec {
                    if spec == ":debug" {
                        result.push_str(&self.debug_format(&value, None)?);
                    } else {
                        result.push_str(&Self::format_value_with_spec(&value, spec));
                    }
                } else {
                    result.push_str(&format!("{}", value));
                }
            } else if c == '}' && chars.peek() == Some(&'}') {
                result.push('}');
                result.push('}');
                chars.next();
            } else {
                result.push(c);
            }
        }

        Ok(result)
    }

    /// Evaluate an expression inside string interpolation using the real parser.
    fn eval_interpolation_expr(&mut self, expr_str: &str) -> Result<Value, RuntimeError> {
        let expr_str = expr_str.trim();

        let lex_result = rask_lexer::Lexer::new(expr_str).tokenize();
        if !lex_result.errors.is_empty() {
            return Err(RuntimeError::TypeError(format!(
                "invalid interpolation expression: {}", expr_str
            )));
        }

        let mut parser = rask_parser::Parser::new(lex_result.tokens);
        let expr = parser.parse_expr().map_err(|e| {
            RuntimeError::TypeError(format!(
                "cannot parse interpolation '{}': {}", expr_str, e.message
            ))
        })?;

        self.eval_expr(&expr).map_err(|diag| diag.error)
    }

    /// Format a value with a format specifier like :.2, :.1, :b, :x, etc.
    /// Render `value` under `spec` (which still carries its leading `:`).
    ///
    /// The set of specs handled here is the one `rask_ast::fmt_spec` defines —
    /// the parser rejects anything else before it gets this far, so the
    /// fall-through arms are for specs that don't apply to this value's type
    /// (`:x` on a string), not for unknown syntax.
    fn format_value_with_spec(value: &Value, spec: &str) -> String {
        debug_assert!(
            rask_ast::fmt_spec::is_valid_spec(&spec[1..]),
            "unvalidated format spec reached the formatter: {spec}",
        );
        let spec = &spec[1..]; // strip leading ':'
        match value {
            Value::Float(f, k) => {
                if let Some(precision) = spec.strip_prefix('.') {
                    if let Ok(p) = precision.parse::<usize>() {
                        return format!("{:.*}", p, f);
                    }
                }
                k.format(*f)
            }
            Value::Int(n, k) => {
                let unsigned = *n as u64;
                match spec {
                    "b" if k.is_unsigned() => format!("{:b}", unsigned),
                    "x" if k.is_unsigned() => format!("{:x}", unsigned),
                    "X" if k.is_unsigned() => format!("{:X}", unsigned),
                    "o" if k.is_unsigned() => format!("{:o}", unsigned),
                    "b" => format!("{:b}", n),
                    "x" => format!("{:x}", n),
                    "X" => format!("{:X}", n),
                    "o" => format!("{:o}", n),
                    _ => format!("{}", n),
                }
            }
            _ => format!("{}", value),
        }
    }
}


/// The `i`th type argument of a generic type: a `Vec`'s element, a `Map`'s
/// key or value, an optional's payload.
fn type_arg(ty: Option<&Type>, i: usize) -> Option<Type> {
    match ty? {
        Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => match args.get(i)? {
            rask_types::GenericArg::Type(t) => Some((**t).clone()),
        },
        _ => None,
    }
}

/// The order `{m:debug}` sorts a map's entries by, for keys that have one.
///
/// `Int` covers every integer width, `bool` and `char`; an unsigned value goes
/// in as unsigned, which is what native's comparator does. `Float` is the IEEE
/// total-order key — flip every bit of a negative, set the sign bit of a
/// non-negative — the same transform `rask_f64_order_key` uses, so every NaN
/// is equal and sorts last on both backends.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum DebugKey {
    Int(i128),
    Float(u64),
    Text(String),
}

pub(crate) fn debug_sort_key(v: &Value) -> Option<DebugKey> {
    Some(match v {
        Value::Int(n, k) if k.is_unsigned() => DebugKey::Int(*n as u64 as i128),
        Value::Int(n, _) => DebugKey::Int(*n as i128),
        Value::Int128(n) => DebugKey::Int(*n),
        Value::Bool(b) => DebugKey::Int(*b as i128),
        Value::Char(c) => DebugKey::Int(*c as u32 as i128),
        Value::Float(f, _) => {
            // Every NaN is the one positive NaN, as in the runtime's key.
            let bits = if f.is_nan() { 0x7ff8_0000_0000_0000 } else { f.to_bits() };
            DebugKey::Float(if bits & (1 << 63) != 0 { !bits } else { bits | 1 << 63 })
        }
        Value::String(s) => DebugKey::Text(s.lock().unwrap().clone()),
        _ => return None,
    })
}
