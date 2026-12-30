// SPDX-License-Identifier: (MIT OR Apache-2.0)
#![allow(dead_code)]
//! JSON module methods (json.*).
//!
//! Layer: PURE — custom recursive-descent parser, no OS access.
//!
//! Provides: json.parse(), json.stringify(), json.stringify_pretty(),
//! json.encode(struct), json.decode<T>(string).

use std::collections::HashMap;
use indexmap::IndexMap;
use std::sync::{Arc, Mutex};

use rask_ast::decl::{field_attrs, StructDecl};
use rask_types::{GenericArg, LangItem, Type, TypeDef};

use crate::interp::{Interpreter, RuntimeError};
use crate::value::{FloatKind, MapData, MapKey, Value};

impl Interpreter {
    /// Handle json module methods.
    pub(crate) fn call_json_method(
        &mut self,
        method: &str,
        args: Vec<Value>,
    ) -> Result<Value, RuntimeError> {
        // A JsonValue already has a Rask encoder, and native runs it. Running
        // the Rust one below instead put two encoders behind one call, and they
        // disagreed: the Rust one walks the insertion-ordered backing store, so
        // interp printed object keys in insertion order while native printed
        // seeded order (determinism/D7). Same source both backends now; the
        // Rust path is for what has no Rask version — a struct, encoded by
        // reflection.
        if matches!(method, "encode" | "encode_pretty") {
            if let Some(Value::Enum { name, .. }) = args.first() {
                if name == "JsonValue" {
                    let recv = args[0].clone();
                    let body = if method == "encode_pretty" {
                        "to_string_pretty"
                    } else {
                        "to_string"
                    };
                    return self.call_rask_method("JsonValue", body, recv, vec![], None);
                }
            }
        }

        // `json.parse`, `json.stringify` and `json.stringify_pretty` used to be
        // handled here. std.json has one verb pair and no parse/stringify family
        // (specs/stdlib/json.md), so nothing could call them from Rask; the
        // untyped path is `json.parse` in stdlib/json.rk, which both backends
        // run. What's left below needs a struct declaration to work from, which
        // is why it's still Rust.
        match method {
            "encode" => {
                // Encode a struct to JSON string
                let value = args
                    .into_iter()
                    .next()
                    .ok_or(RuntimeError::ArityMismatch { expected: 1, got: 0 })?;
                let value = self.written_as(&value)?;
                let json_val = value_to_json(&value, &self.struct_decls, &self.enums)?;
                let s = stringify_value(&json_val, false, 0);
                Ok(Value::String(Arc::new(Mutex::new(s))))
            }
            "encode_pretty" => {
                let value = args
                    .into_iter()
                    .next()
                    .ok_or(RuntimeError::ArityMismatch { expected: 1, got: 0 })?;
                let value = self.written_as(&value)?;
                let json_val = value_to_json(&value, &self.struct_decls, &self.enums)?;
                let s = stringify_value(&json_val, true, 0);
                Ok(Value::String(Arc::new(Mutex::new(s))))
            }
            "to_value" => {
                let value = args
                    .into_iter()
                    .next()
                    .ok_or(RuntimeError::ArityMismatch { expected: 1, got: 0 })?;
                let value = self.written_as(&value)?;
                value_to_json(&value, &self.struct_decls, &self.enums)
            }
            "decode" => Err(RuntimeError::TypeError(
                "json.decode needs the target type: json.decode<T>(text)".into(),
            )),
            _ => Err(RuntimeError::NoSuchMethod {
                ty: "json".to_string(),
                method: method.to_string(),
            }),
        }
    }

    /// std.encoding/E12b: `value` with every value of a type that has its own
    /// `encode` replaced by what that answers, down to the leaves. The encoder
    /// below then writes the result the normal way, so a type's wire form is
    /// whatever its `encode` returns, however deeply the type sits in a `Vec`,
    /// a `Map`, an optional or another struct. Read off the checker's table.
    pub(crate) fn written_as(&mut self, value: &Value) -> Result<Value, RuntimeError> {
        if !self.types.has_custom_encodes() {
            return Ok(value.clone());
        }
        match value {
            Value::Struct(s) => {
                let name = s.lock().unwrap().name.clone();
                // A struct-shaped variant is a struct named `Enum.Variant`; the
                // `encode` belongs to the enum.
                let owner = name.split_once('.').map_or(name.as_str(), |(e, _)| e).to_string();
                if self.writes_itself(&owner) {
                    let wire = self.call_rask_method(&owner, "encode", value.clone(), vec![], None)?;
                    return self.written_as(&wire);
                }
                let fields: Vec<(String, Value)> =
                    s.lock().unwrap().fields.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                let mut out = IndexMap::new();
                for (k, v) in fields {
                    out.insert(k, self.written_as(&v)?);
                }
                Ok(Value::new_struct(name, out, None))
            }
            Value::Enum { name, variant, fields, variant_index, origin, type_args } => {
                if self.writes_itself(name) {
                    let wire = self.call_rask_method(name, "encode", value.clone(), vec![], None)?;
                    return self.written_as(&wire);
                }
                let mut mapped = Vec::with_capacity(fields.len());
                for f in fields {
                    mapped.push(self.written_as(f)?);
                }
                Ok(Value::Enum {
                    name: name.clone(),
                    variant: variant.clone(),
                    fields: mapped.into(),
                    variant_index: *variant_index,
                    origin: origin.clone(),
                    type_args: type_args.clone(),
                })
            }
            Value::Vec(v) => {
                let items: Vec<Value> = v.lock().unwrap().iter().cloned().collect();
                let mut out = Vec::with_capacity(items.len());
                for item in &items {
                    out.push(self.written_as(item)?);
                }
                Ok(Value::vec(out))
            }
            Value::Map(m) => {
                let entries: Vec<(MapKey, Value)> =
                    m.lock().unwrap().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                let mut out = MapData::with_capacity(entries.len());
                for (k, v) in entries {
                    out.insert(k, self.written_as(&v)?);
                }
                Ok(Value::Map(Arc::new(Mutex::new(out))))
            }
            // A newtype writes itself if it has its own `encode`, and as what
            // it wraps otherwise, which may have one (#2972).
            Value::Nominal { type_name, inner } => {
                if self.writes_itself(type_name) {
                    let wire = self.call_rask_method(type_name, "encode", value.clone(), vec![], None)?;
                    return self.written_as(&wire);
                }
                self.written_as(inner)
            }
            other => Ok(other.clone()),
        }
    }

    /// Does the type named this have its own `encode`?
    fn writes_itself(&self, name: &str) -> bool {
        let types = &self.types;
        types.get_type_id(name).is_some_and(|id| types.custom_encode(id).is_some())
    }

    /// `json.decode<T>(text)`.
    pub(crate) fn json_decode(&mut self, ty: &Type, args: Vec<Value>) -> Result<Value, RuntimeError> {
        let input = self.expect_string(&args, 0)?;
        // The untyped path is a Rask function — `json.parse` in stdlib/json.rk,
        // which is also what native calls. Its JsonParser is the grammar; the
        // Rust one below is only still here for the typed path, where the
        // target's fields come from struct declarations rather than from the
        // text.
        if self.types.is_lang(ty, LangItem::JsonValue) {
            let text = Value::String(Arc::new(Mutex::new(input)));
            return self.call_rask_static("json", "parse", vec![text]);
        }
        let parsed = match parse_json(&input) {
            Ok(v) => v,
            Err(e) => return Ok(make_result_err(JsonErrKind::Parse, &e)),
        };
        // The struct declarations are lent to the decode while the defaults
        // it runs borrow the interpreter, and put back after.
        let decls = std::mem::take(&mut self.struct_decls);
        let mut failed = None;
        let decoded = {
            let mut cx = Decode { decls: &decls, interp: self, failed: &mut failed };
            json_to_typed(&parsed, ty, "", &mut cx)
        };
        self.struct_decls = decls;
        if let Some(e) = failed {
            return Err(e);
        }
        match decoded {
            Ok(value) => Ok(make_result_ok(value)),
            Err(e) => Ok(make_result_err(e.kind, &e.message)),
        }
    }

}

// ─── JSON Parser (recursive descent) ───

struct JsonParser<'a> {
    input: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_whitespace(&mut self) {
        while self.pos < self.input.len() {
            match self.input[self.pos] {
                b' ' | b'\t' | b'\n' | b'\r' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.input.get(self.pos).copied()
    }

    fn advance(&mut self) -> Option<u8> {
        let c = self.input.get(self.pos).copied()?;
        self.pos += 1;
        Some(c)
    }

    fn expect(&mut self, expected: u8) -> Result<(), String> {
        match self.advance() {
            Some(c) if c == expected => Ok(()),
            Some(c) => Err(format!(
                "expected '{}', found '{}' at byte {}",
                expected as char, c as char, self.pos - 1
            )),
            None => Err(format!("unexpected end of input, expected '{}'", expected as char)),
        }
    }

    fn parse_value(&mut self) -> Result<Value, String> {
        self.skip_whitespace();
        match self.peek() {
            Some(b'"') => self.parse_string_value(),
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b't') | Some(b'f') => self.parse_bool(),
            Some(b'n') => self.parse_null(),
            Some(c) if c == b'-' || c.is_ascii_digit() => self.parse_number(),
            Some(c) => Err(format!("unexpected character '{}' at byte {}", c as char, self.pos)),
            None => Err("unexpected end of input".to_string()),
        }
    }

    /// Bytes in, UTF-8 out.
    ///
    /// This used to push each raw byte with `c as char`, which reads a UTF-8
    /// continuation byte as the Latin-1 character of the same number — so
    /// decoding `{"name": "é"}` gave back `Ã©`, and every non-ASCII string that
    /// went through `json.decode` on the interpreter came out mojibake while
    /// native was fine. A `\u` pair for an astral character wasn't combined
    /// either, so an emoji became two replacement characters (#847).
    fn parse_string_raw(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut bytes: Vec<u8> = Vec::new();
        let push_char = |bytes: &mut Vec<u8>, c: char| {
            let mut buf = [0u8; 4];
            bytes.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        };
        loop {
            match self.advance() {
                Some(b'"') => {
                    return String::from_utf8(bytes)
                        .map_err(|_| format!("string is not valid UTF-8 at byte {}", self.pos))
                }
                Some(b'\\') => {
                    match self.advance() {
                        Some(b'"') => bytes.push(b'"'),
                        Some(b'\\') => bytes.push(b'\\'),
                        Some(b'/') => bytes.push(b'/'),
                        Some(b'b') => bytes.push(0x08),
                        Some(b'f') => bytes.push(0x0C),
                        Some(b'n') => bytes.push(b'\n'),
                        Some(b'r') => bytes.push(b'\r'),
                        Some(b't') => bytes.push(b'\t'),
                        Some(b'u') => {
                            let hex = self.parse_hex4()?;
                            // A high surrogate is half a character: JSON spells
                            // anything above the BMP as a pair.
                            let cp = if (0xD800..0xDC00).contains(&hex)
                                && self.peek() == Some(b'\\')
                            {
                                let save = self.pos;
                                self.advance();
                                if self.peek() == Some(b'u') {
                                    self.advance();
                                    let low = self.parse_hex4()?;
                                    if (0xDC00..0xE000).contains(&low) {
                                        0x10000 + ((hex - 0xD800) << 10) + (low - 0xDC00)
                                    } else {
                                        self.pos = save;
                                        hex
                                    }
                                } else {
                                    self.pos = save;
                                    hex
                                }
                            } else {
                                hex
                            };
                            push_char(&mut bytes, char::from_u32(cp).unwrap_or('\u{FFFD}'));
                        }
                        Some(c) => return Err(format!("invalid escape '\\{}' at byte {}", c as char, self.pos)),
                        None => return Err("unexpected end of input in string escape".to_string()),
                    }
                }
                Some(c) => bytes.push(c),
                None => return Err("unexpected end of input in string".to_string()),
            }
        }
    }

    fn parse_hex4(&mut self) -> Result<u32, String> {
        let mut val = 0u32;
        for _ in 0..4 {
            match self.advance() {
                Some(c) if c.is_ascii_hexdigit() => {
                    val = val * 16
                        + match c {
                            b'0'..=b'9' => (c - b'0') as u32,
                            b'a'..=b'f' => (c - b'a' + 10) as u32,
                            b'A'..=b'F' => (c - b'A' + 10) as u32,
                            _ => unreachable!(),
                        };
                }
                _ => return Err(format!("bad \\u escape at byte {}", self.pos)),
            }
        }
        Ok(val)
    }

    fn parse_string_value(&mut self) -> Result<Value, String> {
        let s = self.parse_string_raw()?;
        Ok(make_json_string(&s))
    }

    fn parse_number(&mut self) -> Result<Value, String> {
        let start = self.pos;
        // Optional minus
        if self.peek() == Some(b'-') {
            self.advance();
        }
        // Integer part
        if self.peek() == Some(b'0') {
            self.advance();
        } else {
            if !self.peek().map_or(false, |c| c.is_ascii_digit()) {
                return Err(format!("expected a digit at byte {}", self.pos));
            }
            while self.peek().map_or(false, |c| c.is_ascii_digit()) {
                self.advance();
            }
        }
        // Fractional part
        if self.peek() == Some(b'.') {
            self.advance();
            while self.peek().map_or(false, |c| c.is_ascii_digit()) {
                self.advance();
            }
        }
        // Exponent
        if self.peek() == Some(b'e') || self.peek() == Some(b'E') {
            self.advance();
            if self.peek() == Some(b'+') || self.peek() == Some(b'-') {
                self.advance();
            }
            while self.peek().map_or(false, |c| c.is_ascii_digit()) {
                self.advance();
            }
        }
        let num_str = std::str::from_utf8(&self.input[start..self.pos])
            .map_err(|_| "invalid UTF-8 in number".to_string())?;
        let n: f64 = num_str
            .parse()
            .map_err(|_| format!("invalid number: {}", num_str))?;
        Ok(make_json_number(n))
    }

    fn parse_bool(&mut self) -> Result<Value, String> {
        if self.input[self.pos..].starts_with(b"true") {
            self.pos += 4;
            Ok(make_json_bool(true))
        } else if self.input[self.pos..].starts_with(b"false") {
            self.pos += 5;
            Ok(make_json_bool(false))
        } else {
            Err(format!("unexpected character '{}' at byte {}", self.peek().unwrap_or(b'?') as char, self.pos))
        }
    }

    fn parse_null(&mut self) -> Result<Value, String> {
        if self.input[self.pos..].starts_with(b"null") {
            self.pos += 4;
            Ok(make_json_null())
        } else {
            Err(format!("unexpected character '{}' at byte {}", self.peek().unwrap_or(b'?') as char, self.pos))
        }
    }

    fn parse_array(&mut self) -> Result<Value, String> {
        self.expect(b'[')?;
        self.skip_whitespace();
        let mut items: Vec<Value> = Vec::new();
        if self.peek() == Some(b']') {
            self.advance();
            return Ok(make_json_array(items));
        }
        loop {
            let val = self.parse_value()?;
            items.push(val);
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => {
                    self.advance();
                }
                Some(b']') => {
                    self.advance();
                    return Ok(make_json_array(items));
                }
                _ => return Err(format!("expected ',' or ']' at byte {}", self.pos)),
            }
        }
    }

    fn parse_object(&mut self) -> Result<Value, String> {
        self.expect(b'{')?;
        self.skip_whitespace();
        let mut entries: Vec<(String, Value)> = Vec::new();
        if self.peek() == Some(b'}') {
            self.advance();
            return Ok(make_json_object(entries));
        }
        loop {
            self.skip_whitespace();
            let key = self.parse_string_raw()?;
            self.skip_whitespace();
            self.expect(b':')?;
            let val = self.parse_value()?;
            entries.push((key, val));
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => {
                    self.advance();
                }
                Some(b'}') => {
                    self.advance();
                    return Ok(make_json_object(entries));
                }
                _ => return Err(format!("expected ',' or '}}' at byte {}", self.pos)),
            }
        }
    }
}

/// Parse a JSON string into a JsonValue enum.
fn parse_json(input: &str) -> Result<Value, String> {
    let mut parser = JsonParser::new(input);
    let value = parser.parse_value()?;
    parser.skip_whitespace();
    if parser.pos < parser.input.len() {
        return Err(format!(
            "trailing content after the JSON value at byte {}",
            parser.pos
        ));
    }
    Ok(value)
}

// ─── JSON Stringification ───

/// An integer's digits. A `u64` carries its value as a bit pattern in the
/// signed slot, so one past i64::MAX has to be read unsigned (#1967).
fn int_text(n: i64, kind: crate::value::IntKind) -> String {
    if matches!(kind, crate::value::IntKind::U64) {
        (n as u64).to_string()
    } else {
        n.to_string()
    }
}

/// Stringify a JsonValue (or any Value) into JSON.
fn stringify_value(value: &Value, pretty: bool, indent: usize) -> String {
    // A value can nest deeper than one stack holds (#2084).
    if crate::stack_nearly_exhausted() {
        return crate::grow_interp_stack(|| stringify_value(value, pretty, indent));
    }
    match value {
        Value::Enum { name, variant, fields, .. } if name == "JsonValue" => {
            stringify_json_variant(variant, fields, pretty, indent)
        }
        // Also handle raw Rask values directly (for json.encode)
        Value::Unit => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Int(n, k) => int_text(*n, *k),
        Value::Float(f, _) => {
            if f.is_nan() {
                "null".to_string() // JSON has no NaN
            } else if f.is_infinite() {
                "null".to_string() // JSON has no Infinity
            } else if *f == f.floor() && f.abs() < 1e15 {
                format!("{:.0}", f) // Print integer-valued floats without decimal
            } else {
                f.to_string()
            }
        }
        Value::String(s) => {
            let s = s.lock().unwrap();
            escape_json_string(&s)
        }
        Value::Vec(v) => {
            let vec = v.lock().unwrap();
            if vec.is_empty() {
                return "[]".to_string();
            }
            if pretty {
                let mut s = "[\n".to_string();
                for (i, item) in vec.iter().enumerate() {
                    s.push_str(&"  ".repeat(indent + 1));
                    s.push_str(&stringify_value(item, true, indent + 1));
                    if i < vec.len() - 1 {
                        s.push(',');
                    }
                    s.push('\n');
                }
                s.push_str(&"  ".repeat(indent));
                s.push(']');
                s
            } else {
                let items: Vec<String> = vec
                    .iter()
                    .map(|v| stringify_value(v, false, 0))
                    .collect();
                format!("[{}]", items.join(","))
            }
        }
        Value::Struct(ref s) => {
            let guard = s.lock().unwrap();
            if guard.fields.is_empty() {
                return "{}".to_string();
            }
            // Declaration order, not alphabetical. `fields` is an IndexMap, so
            // its own order is the order the struct declares — which is what
            // native emits, and what encoding.md's `comptime for` walk produces.
            // Sorting here made the same struct encode two different ways
            // depending on which backend ran it (#540).
            let sorted_keys: Vec<&String> = guard.fields.keys().collect();
            if pretty {
                let mut s = "{\n".to_string();
                for (i, key) in sorted_keys.iter().enumerate() {
                    let val = &guard.fields[*key];
                    s.push_str(&"  ".repeat(indent + 1));
                    s.push_str(&escape_json_string(key));
                    s.push_str(": ");
                    s.push_str(&stringify_value(val, true, indent + 1));
                    if i < sorted_keys.len() - 1 {
                        s.push(',');
                    }
                    s.push('\n');
                }
                s.push_str(&"  ".repeat(indent));
                s.push('}');
                s
            } else {
                let pairs: Vec<String> = sorted_keys
                    .iter()
                    .map(|k| {
                        format!(
                            "{}:{}",
                            escape_json_string(k),
                            stringify_value(&guard.fields[*k], false, 0)
                        )
                    })
                    .collect();
                format!("{{{}}}", pairs.join(","))
            }
        }
        // A JSON object built by `value_to_json`, already in the order it
        // is written: a struct's declaration, a Map's seeded order.
        Value::Map(m) => {
            let map = m.lock().unwrap();
            if map.is_empty() {
                return "{}".to_string();
            }
            let key_of = |k: &MapKey| match &k.value {
                Value::String(s) => escape_json_string(&s.lock().unwrap()),
                other => escape_json_string(&format!("{}", other)),
            };
            if pretty {
                let mut s = "{\n".to_string();
                for (i, (k, v)) in map.iter().enumerate() {
                    s.push_str(&"  ".repeat(indent + 1));
                    s.push_str(&key_of(k));
                    s.push_str(": ");
                    s.push_str(&stringify_value(v, true, indent + 1));
                    if i < map.len() - 1 {
                        s.push(',');
                    }
                    s.push('\n');
                }
                s.push_str(&"  ".repeat(indent));
                s.push('}');
                s
            } else {
                let pairs: Vec<String> = map
                    .iter()
                    .map(|(k, v)| format!("{}:{}", key_of(k), stringify_value(v, false, 0)))
                    .collect();
                format!("{{{}}}", pairs.join(","))
            }
        }
        Value::Enum { name, variant, fields, .. } if name == "Option" => {
            match variant.as_str() {
                "Some" => stringify_value(fields.first().unwrap_or(&Value::Unit), pretty, indent),
                "None" => "null".to_string(),
                _ => "null".to_string(),
            }
        }
        _ => "null".to_string(),
    }
}

fn stringify_json_variant(variant: &str, fields: &[Value], pretty: bool, indent: usize) -> String {
    match variant {
        "Null" => "null".to_string(),
        "Bool" => {
            if let Some(Value::Bool(b)) = fields.first() {
                b.to_string()
            } else {
                "false".to_string()
            }
        }
        "Number" => {
            if let Some(Value::Float(f, _)) = fields.first() {
                if f.is_nan() || f.is_infinite() {
                    "null".to_string()
                } else if *f == f.floor() && f.abs() < 1e15 {
                    format!("{:.0}", f)
                } else {
                    f.to_string()
                }
            } else if let Some(Value::Int(n, k)) = fields.first() {
                int_text(*n, *k)
            } else {
                "0".to_string()
            }
        }
        "String" => {
            if let Some(Value::String(s)) = fields.first() {
                escape_json_string(&s.lock().unwrap())
            } else {
                "\"\"".to_string()
            }
        }
        "Array" => {
            if let Some(arr) = fields.first() {
                stringify_value(arr, pretty, indent)
            } else {
                "[]".to_string()
            }
        }
        "Object" => {
            // Object wraps a Map (represented as Vec<[key, value]> or similar)
            if let Some(map) = fields.first() {
                stringify_value(map, pretty, indent)
            } else {
                "{}".to_string()
            }
        }
        _ => "null".to_string(),
    }
}

/// Escape a string for JSON output.
fn escape_json_string(s: &str) -> String {
    let mut result = String::with_capacity(s.len() + 2);
    result.push('"');
    for c in s.chars() {
        match c {
            '"' => result.push_str("\\\""),
            '\\' => result.push_str("\\\\"),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            '\u{08}' => result.push_str("\\b"),
            '\u{0C}' => result.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                result.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => result.push(c),
        }
    }
    result.push('"');
    result
}

// ─── Value Conversion ───

/// Convert a Rask Value (struct, vec, etc.) into a JsonValue enum value.
fn value_to_json(
    value: &Value,
    struct_decls: &HashMap<String, StructDecl>,
    enums: &HashMap<String, Arc<rask_ast::decl::EnumDecl>>,
) -> Result<Value, RuntimeError> {
    // A value can nest deeper than one stack holds (#2084).
    if crate::stack_nearly_exhausted() {
        return crate::grow_interp_stack(|| value_to_json(value, struct_decls, enums));
    }
    match value {
        Value::Unit => Ok(make_json_null()),
        Value::Bool(b) => Ok(make_json_bool(*b)),
        // Keep the integer. Through `f64` an `i64` past 2^53 lost its low bits:
        // `9007199254740993` encoded as `…992` here while native, which writes
        // the field straight out, kept it exactly (#847). The Number variant's
        // stringifier already renders an integer payload.
        Value::Int(n, k) => Ok(make_json_int(*n, *k)),
        Value::Float(f, _) => Ok(make_json_number(*f)),
        Value::String(s) => Ok(make_json_string(&s.lock().unwrap())),
        Value::Vec(v) => {
            let vec = v.lock().unwrap();
            let items: Result<Vec<Value>, RuntimeError> =
                vec.iter().map(|v| value_to_json(v, struct_decls, enums)).collect();
            Ok(make_json_array(items?))
        }
        // A struct-shaped enum variant (`Shape.Circle { radius: f64 }`) is a
        // plain struct value here — the interpreter doesn't keep the enum
        // identity on it, only the dotted name the parser desugared it to —
        // so it used to encode as `{"radius":1}`, dropping the variant name
        // entirely. Anything that isn't a declared struct isn't one (#854).
        Value::Struct(ref s) if !struct_decls.contains_key(&s.lock().unwrap().name) => {
            let dotted = s.lock().unwrap().name.clone();
            let found = dotted.split_once('.').and_then(|(enum_name, variant_name)| {
                enums.get(enum_name).and_then(|decl| {
                    decl.variants
                        .iter()
                        .find(|v| v.name == variant_name)
                        .map(|v| (decl, v))
                })
            });
            let Some((enum_decl, variant)) = found else {
                return Err(RuntimeError::TypeError(format!(
                    "cannot convert enum variant `{}` to JSON: no declaration found for it",
                    dotted
                )));
            };
            let guard = s.lock().unwrap();
            let mut entries = Vec::with_capacity(guard.fields.len());
            for (k, v) in guard.fields.iter() {
                if k.starts_with('_') {
                    continue; // internal field
                }
                entries.push((k.clone(), value_to_json(v, struct_decls, enums)?));
            }
            drop(guard);
            encode_enum_variant(enum_decl, variant, entries)
        }
        Value::Struct(ref s) => {
            let guard = s.lock().unwrap();
            // The declaration says which fields are on the wire and under what
            // key; the value only knows field names, so both are looked up here.
            let decl = struct_decls.get(&guard.name);
            let mut entries = Vec::with_capacity(guard.fields.len());
            for (k, v) in guard.fields.iter() {
                if k.starts_with('_') {
                    continue; // internal field
                }
                let field = decl.and_then(|d| d.fields.iter().find(|f| f.name == *k));
                // `private` and `@no_serialize` stay off the wire (E13, E19).
                if field.is_some_and(|f| !f.serialized()) {
                    continue;
                }
                let attrs = field.map(|f| f.attrs.as_slice()).unwrap_or(&[]);
                entries.push((
                    field_attrs::serial_name(attrs, k),
                    value_to_json(v, struct_decls, enums)?,
                ));
            }
            Ok(make_json_object(entries))
        }
        Value::Map(m) => {
            // In the order `for` visits it, as native writes it (#1938).
            let seeded = crate::value::map_entries_seeded(&m.lock().unwrap());
            let mut entries = Vec::with_capacity(seeded.len());
            for (k, v) in seeded.iter() {
                let key = match k {
                    Value::String(s) => s.lock().unwrap().clone(),
                    other => format!("{}", other),
                };
                entries.push((key, value_to_json(v, struct_decls, enums)?));
            }
            Ok(make_json_object(entries))
        }
        // A newtype is on the wire as the value it wraps (std.encoding).
        Value::Nominal { inner, .. } => value_to_json(inner, struct_decls, enums),
        Value::Enum { name, variant, fields, .. } if name == "Option" => {
            match variant.as_str() {
                "Some" if !fields.is_empty() => value_to_json(&fields[0], struct_decls, enums),
                _ => Ok(make_json_null()),
            }
        }
        Value::Enum { name, variant, fields, variant_index, .. } if name == "JsonValue" => {
            // Already a JsonValue, return as-is
            Ok(Value::Enum {
                name: name.clone(),
                variant: variant.clone(),
                fields: fields.clone(),
                variant_index: *variant_index, origin: None, type_args: None,
            })
        }
        // std.encoding/E22-E25: unit and tuple-shaped variants. A struct-shaped
        // variant goes through the `Value::Struct` arm above instead — the
        // parser desugars `Enum.Variant { ... }` into a struct literal, so
        // this arm only ever sees the positional (tuple/unit) construction.
        Value::Enum { name, variant, fields, .. } => {
            let enum_decl = enums.get(name);
            let variant_decl = enum_decl.and_then(|d| d.variants.iter().find(|v| &v.name == variant));
            let variant_attrs: &[rask_ast::attr::Attr] = variant_decl.map(|v| v.attrs.as_slice()).unwrap_or(&[]);
            let serial_name = field_attrs::serial_name(variant_attrs, variant);
            let tag_field = enum_decl.and_then(|d| field_attrs::tag_field(&d.attrs));

            if fields.is_empty() {
                return match tag_field {
                    None => Ok(make_json_string(&serial_name)),
                    Some(tf) => Ok(make_json_object(vec![(tf, make_json_string(&serial_name))])),
                };
            }
            // Field names come from the declaration, not from how many there
            // are: a written name (`Wrapped(value: i64)`) makes this
            // struct-shaped (E22) even with a single field. Only the
            // parser's synthetic `_0` for a truly unnamed lone field gets the
            // bare-value form (E23) — matching native, which reads the same
            // distinction off `FieldLayout.name` (#951 review).
            let field_name = |i: usize| -> String {
                variant_decl
                    .and_then(|v| v.fields.get(i))
                    .map(|f| f.name.clone())
                    .unwrap_or_else(|| rask_ast::decl::positional_field_name(i))
            };
            let is_single_unnamed = fields.len() == 1 && rask_ast::decl::is_positional_field_name(&field_name(0));

            if is_single_unnamed && tag_field.is_none() {
                // E23: the payload goes directly under the variant name.
                let payload = value_to_json(&fields[0], struct_decls, enums)?;
                return Ok(make_json_object(vec![(serial_name, payload)]));
            }
            if is_single_unnamed {
                // Rejected at the declaration as E0841, so this is an internal
                // invariant, not a user error (ctrl.panic/S7).
                return Err(RuntimeError::TypeError(format!(
                    "internal: `@tag` on `{}.{}` with an unnamed payload reached the \
                     interpreter — should have been rejected as E0841",
                    name, variant
                )));
            }
            // Struct-shaped: named field(s), or several fields the parser
            // numbered `_0`, `_1`, … because none of them were written with
            // a name.
            let mut entries = Vec::with_capacity(fields.len());
            for (i, f) in fields.iter().enumerate() {
                entries.push((field_name(i), value_to_json(f, struct_decls, enums)?));
            }
            match tag_field {
                None => Ok(make_json_object(vec![(serial_name, make_json_object(entries))])),
                Some(tf) => {
                    if entries.iter().any(|(k, _)| *k == tf) {
                        return Err(RuntimeError::TypeError(format!(
                            "internal: `@tag(\"{}\")` on `{}.{}` collides with a payload field \
                             — should have been rejected as E0842",
                            tf, name, variant
                        )));
                    }
                    entries.insert(0, (tf, make_json_string(&serial_name)));
                    Ok(make_json_object(entries))
                }
            }
        }
        // A newtype with no `encode` of its own is written as what it wraps.
        Value::Nominal { inner, .. } => value_to_json(inner, struct_decls, enums),
        _ => Err(RuntimeError::TypeError(format!(
            "cannot convert {} to JSON",
            value.type_name()
        ))),
    }
}

/// Wrap a struct-shaped variant's already-encoded fields per E22/E24, honoring
/// `@rename` (E25). External (default): nest under the variant name
/// (`{"Circle": {"radius": 1.0}}`). Internal (`@tag("field")`): flatten the
/// tag into the same object as the fields (`{"type": "Click", "x": 10}`).
fn encode_enum_variant(
    enum_decl: &rask_ast::decl::EnumDecl,
    variant: &rask_ast::decl::Variant,
    mut entries: Vec<(String, Value)>,
) -> Result<Value, RuntimeError> {
    let serial_name = field_attrs::serial_name(&variant.attrs, &variant.name);
    match field_attrs::tag_field(&enum_decl.attrs) {
        None => Ok(make_json_object(vec![(serial_name, make_json_object(entries))])),
        Some(tf) => {
            if entries.iter().any(|(k, _)| *k == tf) {
                return Err(RuntimeError::TypeError(format!(
                    "internal: `@tag(\"{}\")` on `{}.{}` collides with a payload field \
                     — should have been rejected as E0842",
                    tf, enum_decl.name, variant.name
                )));
            }
            entries.insert(0, (tf, make_json_string(&serial_name)));
            Ok(make_json_object(entries))
        }
    }
}

// ─── JsonValue Constructors ───

fn make_json_null() -> Value {
    Value::stdlib_enum("JsonValue", "Null", vec![])
}

fn make_json_bool(b: bool) -> Value {
    Value::stdlib_enum("JsonValue", "Bool", vec![Value::Bool(b)])
}

fn make_json_number(n: f64) -> Value {
    Value::stdlib_enum("JsonValue", "Number", vec![Value::Float(n, FloatKind::Untyped)])
}

fn make_json_int(n: i64, kind: crate::value::IntKind) -> Value {
    Value::stdlib_enum("JsonValue", "Number", vec![Value::Int(n, kind)])
}

fn make_json_string(s: &str) -> Value {
    Value::stdlib_enum("JsonValue", "String", vec![Value::String(Arc::new(Mutex::new(s.to_string())))])
}

fn make_json_array(items: Vec<Value>) -> Value {
    Value::stdlib_enum("JsonValue", "Array", vec![Value::vec(items)])
}

fn make_json_object(entries: Vec<(String, Value)>) -> Value {
    // A real Map, not a struct that looks like one. The struct stand-in meant
    // `value.as_object()` handed back something with no `get` on it.
    // Last value wins for a repeated key (J5) — `insert` already does that.
    let mut pairs = MapData::with_capacity(entries.len());
    for (k, v) in entries {
        pairs.insert(MapKey::string(k), v);
    }
    Value::stdlib_enum("JsonValue", "Object", vec![Value::Map(Arc::new(Mutex::new(pairs)))])
}

// ─── JSON Decode (typed deserialization) ───

/// Which JsonError variant a failure maps to.
#[derive(Clone, PartialEq)]
pub(crate) enum JsonErrKind {
    Parse,
    Type,
    Missing,
    /// A type's own `decode` refused; the error holds where, and the message
    /// is why.
    Refused { path: String },
}

impl JsonErrKind {
    fn variant(&self) -> &'static str {
        match self {
            JsonErrKind::Parse => "ParseError",
            JsonErrKind::Type => "TypeError",
            JsonErrKind::Missing => "MissingField",
            JsonErrKind::Refused { .. } => "Refused",
        }
    }
}

pub(crate) struct JsonErr {
    kind: JsonErrKind,
    message: String,
}

fn type_err(path: &str, want: &str, got: &Value) -> JsonErr {
    let where_ = if path.is_empty() { "the value".to_string() } else { path.to_string() };
    JsonErr {
        kind: JsonErrKind::Type,
        message: format!("{} should be {}, found {}", where_, want, json_kind_name(got)),
    }
}

fn json_kind_name(v: &Value) -> &'static str {
    match unwrap_json_value(v) {
        Value::Unit => "null",
        Value::Bool(_) => "a boolean",
        Value::Int(..) | Value::Float(_, _) => "a number",
        Value::String(_) => "a string",
        Value::Vec(_) => "an array",
        Value::Map(_) => "an object",
        Value::Struct(_) => "an object",
        _ if is_json_null(v) => "null",
        _ => "an unknown value",
    }
}

fn child_path(path: &str, name: &str) -> String {
    if path.is_empty() {
        format!("field {}", name)
    } else {
        format!("{}.{}", path, name)
    }
}

/// What a typed decode needs besides the input: the struct declarations, and
/// the interpreter to run a field's default on.
struct Decode<'a> {
    decls: &'a HashMap<String, StructDecl>,
    interp: &'a mut Interpreter,
    /// A default that failed at runtime. That's the program's failure, not
    /// the input's, so it ends the decode and comes back as the error itself.
    failed: &'a mut Option<RuntimeError>,
}

/// A declared type the decode walks into: its declaration, and what each of
/// its parameters is bound to here.
struct Declared<'t> {
    def: &'t TypeDef,
    /// The type's symbol (`type_name`): what the interpreter's own tables
    /// file it under.
    symbol: String,
    subst: HashMap<String, Type>,
}

impl Declared<'_> {
    /// A member's type as this instance reads it: `Either<i64>`'s `Left(T)`
    /// holds an `i64`.
    fn member(&self, ty: &Type) -> Type {
        if self.subst.is_empty() {
            ty.clone()
        } else {
            rask_check::substitute_type(ty, &self.subst)
        }
    }
}

impl Decode<'_> {
    /// `ty` with any name the checker left unresolved looked up, so the rest of
    /// the decode sees one spelling of each type.
    fn resolved(&self, ty: &Type) -> Type {
        let types = &self.interp.types;
        match ty {
            Type::UnresolvedNamed(name) => types.get_type_id(name).map(Type::Named).unwrap_or_else(|| ty.clone()),
            Type::UnresolvedGeneric { name, args } => match types.get_type_id(name) {
                Some(base) => Type::Generic { base, args: args.clone() },
                None => ty.clone(),
            },
            _ => ty.clone(),
        }
    }

    /// The declaration behind a struct or enum type, with its parameters bound.
    fn declared(&self, ty: &Type) -> Option<Declared<'_>> {
        let (id, args): (_, &[GenericArg]) = match ty {
            Type::Named(id) => (*id, &[]),
            Type::Generic { base, args } => (*base, args),
            _ => return None,
        };
        let def = self.interp.types.get(id)?;
        let params: &[String] = match def {
            TypeDef::Struct { type_params, .. } | TypeDef::Enum { type_params, .. } => type_params,
            _ => return None,
        };
        let subst = params
            .iter()
            .zip(args)
            .map(|(p, GenericArg::Type(t))| (p.clone(), (**t).clone()))
            .collect();
        Some(Declared { def, symbol: self.interp.types.type_name(id), subst })
    }

    /// The `Vec`/`Map` arguments of a collection type.
    fn collection<'t>(&self, ty: &'t Type, wanted: &str) -> Option<Vec<&'t Type>> {
        let Type::Generic { base, args } = ty else { return None };
        if self.interp.types.type_name(*base) != wanted {
            return None;
        }
        Some(args.iter().map(|GenericArg::Type(t)| t.as_ref()).collect())
    }

    /// How a type decodes through its own `decode` (std.encoding/E12b): its
    /// name, and the wire type `decode` reads. `None` for any other type.
    /// Read off the checker's table, which says so once.
    fn custom_decode(&self, ty: &Type) -> Option<(String, Type)> {
        let types = &self.interp.types;
        let id = types.conformance_target(ty)?;
        let custom = types.custom_decode(id)?;
        let wire = match self.declared(ty) {
            Some(d) => d.member(&custom.wire),
            None => custom.wire.clone(),
        };
        Some((types.type_name(id), wire))
    }

    /// Does a member left out of the input still decode? A `T?` takes `none`,
    /// and so does a custom decode whose wire type is one.
    fn takes_absent(&self, ty: &Type) -> bool {
        match self.custom_decode(ty) {
            Some((_, wire)) => self.takes_absent(&wire),
            None => ty.is_option(),
        }
    }

    fn label(&self, ty: &Type) -> String {
        self.interp.types.display_type(ty)
    }

    /// The value of a field the input doesn't supply: its default, run by
    /// calling the method desugar wrote for it (E20, type.structs/FD6).
    fn default_of(&mut self, ty: &str, field: &rask_ast::decl::Field) -> Result<Value, JsonErr> {
        let method = field_attrs::decode_default_method(&field.name);
        self.interp.call_rask_static(ty, &method, Vec::new()).map_err(|e| {
            *self.failed = Some(e);
            JsonErr {
                kind: JsonErrKind::Missing,
                message: format!("the default for field \"{}\" failed", field.name),
            }
        })
    }
}

/// Convert a parsed JsonValue into a typed Rask value. `ty` is the target as
/// the checker resolved it, so a generic's parameters and an array's length
/// are already settled.
fn json_to_typed(
    json: &Value,
    ty: &Type,
    path: &str,
    cx: &mut Decode<'_>,
) -> Result<Value, JsonErr> {
    let ty = &cx.resolved(ty);

    // `T?` — null or absent becomes none, anything else Some(T).
    if let Some(inner) = ty.as_option() {
        if is_json_null(json) {
            return Ok(Value::none());
        }
        return Ok(Value::some(json_to_typed(json, inner, path, cx)?));
    }

    // The untyped tree, handed back as-is.
    if cx.interp.types.is_lang(ty, LangItem::JsonValue) {
        return Ok(json.clone());
    }

    // A type that writes its own `decode`: read the input as what it takes,
    // the normal way, and hand that over. What it refuses with comes back as
    // the message of its error, behind where in the input the value was.
    if let Some((name, wire_ty)) = cx.custom_decode(ty) {
        let wire = json_to_typed(json, &wire_ty, path, cx)?;
        let answer = cx.interp.call_rask_static(&name, rask_ast::decl::field_attrs::DECODE_ADAPTER, vec![wire]);
        let answer = match answer {
            Ok(v) => v,
            Err(e) => {
                *cx.failed = Some(e);
                return Err(JsonErr {
                    kind: JsonErrKind::Type,
                    message: format!("`{}`'s decode failed", name),
                });
            }
        };
        let mut answer = answer;
        return match &mut answer {
            Value::Enum { variant, fields, .. } if variant == "Ok" && fields.len() == 1 => Ok(fields[0].clone()),
            Value::Enum { variant, fields, .. } if variant == "Err" && fields.len() == 1 => {
                let why = match &fields[0] {
                    Value::String(s) => s.lock().unwrap().clone(),
                    other => format!("{:?}", other),
                };
                let where_ = if path.is_empty() { "the value" } else { path };
                Err(JsonErr { kind: JsonErrKind::Refused { path: where_.to_string() }, message: why })
            }
            other => {
                *cx.failed = Some(RuntimeError::TypeError(format!(
                    "`{}`'s decode answered {:?}, not a `T or string`", name, other
                )));
                Err(JsonErr { kind: JsonErrKind::Type, message: format!("`{}`'s decode failed", name) })
            }
        };
    }

    // A newtype reads as the value it wraps, then wraps it.
    if let Type::Named(id) = ty {
        if let Some(rask_types::TypeDef::NominalAlias { underlying, .. }) = cx.interp.types.get(*id) {
            let inner = json_to_typed(json, &underlying.clone(), path, cx)?;
            return Ok(cx.interp.wrap_as_newtype(ty, inner));
        }
    }

    let raw = unwrap_json_value(json);

    if let Some([elem]) = cx.collection(ty, "Vec").as_deref() {
        let Value::Vec(items) = raw else {
            return Err(type_err(path, "a list", json));
        };
        let items = items.lock().unwrap().clone();
        let mut out = Vec::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            let base = if path.is_empty() { "the list" } else { path };
            out.push(json_to_typed(item, elem, &format!("{}[{}]", base, i), cx)?);
        }
        return Ok(Value::vec(out));
    }
    if let Some([key, value_ty]) = cx.collection(ty, "Map").as_deref() {
        if !matches!(key, Type::String) {
            return Err(JsonErr {
                kind: JsonErrKind::Type,
                message: format!(
                    "a Map decoded from JSON needs string keys, not `{}` — JSON object keys are always strings",
                    cx.label(key)
                ),
            });
        }
        let entries = object_entries(raw).ok_or_else(|| type_err(path, "an object", json))?;
        let mut pairs = MapData::with_capacity(entries.len());
        for (k, v) in entries {
            // A map's entries are keys, not fields: `key a`, as native says it.
            let at = if path.is_empty() { format!("key {}", k) } else { child_path(path, &k) };
            let value = json_to_typed(&v, value_ty, &at, cx)?;
            pairs.insert(MapKey::string(k), value);
        }
        return Ok(Value::Map(Arc::new(Mutex::new(pairs))));
    }

    // `[T; N]`: a list of exactly N.
    if let Type::Array { elem, len } = ty {
        let Some(count) = len.known() else {
            return Err(JsonErr {
                kind: JsonErrKind::Type,
                message: format!("`{}` has no known length", cx.label(ty)),
            });
        };
        let Value::Vec(items) = raw else {
            return Err(type_err(path, "a list", json));
        };
        let items = items.lock().unwrap().clone();
        let base = if path.is_empty() { "the list" } else { path };
        if items.len() != count {
            return Err(JsonErr {
                kind: JsonErrKind::Type,
                message: format!("{} should hold {} items, found {}", base, count, items.len()),
            });
        }
        let mut out = Vec::with_capacity(count);
        for (i, item) in items.iter().enumerate() {
            out.push(json_to_typed(item, elem, &format!("{}[{}]", base, i), cx)?);
        }
        return Ok(Value::array(out));
    }

    match ty {
        Type::String => return extract_string(raw).map_err(|_| type_err(path, "string", json)),
        Type::Bool => return extract_bool(raw).map_err(|_| type_err(path, "bool", json)),
        Type::F32 | Type::F64 => {
            return extract_float(raw).map_err(|_| type_err(path, &cx.label(ty), json));
        }
        _ => {}
    }
    if let Some(kind) = rask_check::primitive_spelling(ty)
        .and_then(|name| crate::value::IntKind::from_name(name, cx.interp.types.target()))
    {
        return extract_int(raw, kind, path).map_err(|e| e.unwrap_or_else(|| type_err(path, "an integer", json)));
    }

    let unknown = |cx: &Decode<'_>| JsonErr {
        kind: JsonErrKind::Type,
        message: format!("`{}` isn't a type json.decode knows how to build", cx.label(ty)),
    };
    let Some(declared) = cx.declared(ty) else {
        return Err(unknown(cx));
    };
    let (name, members): (String, Vec<(String, Type)>) = match declared.def {
        TypeDef::Enum { variants, .. } => {
            let variants: Vec<(String, Vec<Type>)> = variants
                .iter()
                .map(|(n, ts)| (n.clone(), ts.iter().map(|t| declared.member(t)).collect()))
                .collect();
            let decl = cx.interp.enums.get(&declared.symbol).cloned().ok_or_else(|| unknown(cx))?;
            return json_to_enum(json, raw, &decl, &variants, path, cx);
        }
        TypeDef::Struct { fields, .. } => {
            (declared.symbol.clone(), fields.iter().map(|(n, t)| (n.clone(), declared.member(t))).collect())
        }
        _ => return Err(unknown(cx)),
    };
    let decl = cx.decls.get(&name).ok_or_else(|| unknown(cx))?;
    let entries = object_entries(raw).ok_or_else(|| type_err(path, "an object", json))?;
    let mut fields = IndexMap::new();
    for field in &decl.fields {
        // `private` and `@no_serialize` fields aren't in the wire form (E13,
        // E19), so they always take their default, even when the input has
        // the key (E13b). E13a makes sure there is one.
        if !field.serialized() {
            fields.insert(field.name.clone(), cx.default_of(&name, field)?);
            continue;
        }
        let field_ty = members
            .iter()
            .find(|(n, _)| *n == field.name)
            .map(|(_, t)| t)
            .expect("the checker typed every declared field");
        let key = field_attrs::serial_name(&field.attrs, &field.name);
        match entries.iter().find(|(k, _)| *k == key) {
            Some((_, v)) => {
                let value = json_to_typed(v, field_ty, &child_path(path, &key), cx)?;
                fields.insert(field.name.clone(), value);
            }
            // `@default` covers a missing key, and so does a declared
            // default — a field the input leaves out takes it
            // (E20, type.structs/FD6). Only `@default` counted, so
            // `tag: string = "fallback"` failed the decode (#853).
            None if field_attrs::decode_default(field).is_some() => {
                fields.insert(field.name.clone(), cx.default_of(&name, field)?);
            }
            // A `T?` field takes `none`; anything else has to be there (J9).
            // A custom decode whose wire type is `T?` reads the absence as
            // that wire value.
            None if cx.takes_absent(field_ty) => {
                let value = json_to_typed(&Value::Unit, field_ty, &child_path(path, &key), cx)?;
                fields.insert(field.name.clone(), value);
            }
            None => {
                return Err(JsonErr {
                    kind: JsonErrKind::Missing,
                    message: format!("field \"{}\" not found in the JSON object", key),
                })
            }
        }
    }
    // Keys the struct doesn't declare are skipped (J10).
    Ok(Value::new_struct(name, fields, None))
}

/// An enum, tagged the way the encoder writes it (std.encoding/E22–E25).
/// External: a unit variant is its name as a string, any other an object with
/// the name as its one key, holding a lone unnamed payload itself (E23) or the
/// fields. Internal (`@tag`): an object whose tag member names the variant,
/// with the fields beside it.
fn json_to_enum(
    json: &Value,
    raw: &Value,
    decl: &rask_ast::decl::EnumDecl,
    typed: &[(String, Vec<Type>)],
    path: &str,
    cx: &mut Decode<'_>,
) -> Result<Value, JsonErr> {
    let where_ = if path.is_empty() { "the value".to_string() } else { path.to_string() };
    let find = |wire: &str| {
        decl.variants
            .iter()
            .position(|v| field_attrs::serial_name(&v.attrs, &v.name) == wire)
            .ok_or_else(|| JsonErr {
                kind: JsonErrKind::Type,
                message: format!("{} names no variant: \"{}\"", where_, wire),
            })
    };
    let string_of = |v: &Value| match unwrap_json_value(v) {
        Value::String(s) => Some(s.lock().unwrap().clone()),
        _ => None,
    };
    let tag_field = field_attrs::tag_field(&decl.attrs);
    let (index, body) = match &tag_field {
        Some(tf) => {
            let entries = object_entries(raw).ok_or_else(|| type_err(path, "an object", json))?;
            let tag = entries.iter().find(|(k, _)| k == tf).ok_or_else(|| JsonErr {
                kind: JsonErrKind::Missing,
                message: format!("field \"{}\" not found in the JSON object", tf),
            })?;
            let wire = string_of(&tag.1).ok_or_else(|| type_err(&child_path(path, tf), "a string", &tag.1))?;
            (find(&wire)?, Some(json.clone()))
        }
        None => match string_of(json) {
            Some(wire) => {
                let index = find(&wire)?;
                if !decl.variants[index].fields.is_empty() {
                    return Err(JsonErr {
                        kind: JsonErrKind::Type,
                        message: format!("{}: variant \"{}\" has a payload, so it is an object", where_, wire),
                    });
                }
                (index, None)
            }
            None => {
                let entries = object_entries(raw)
                    .filter(|e| e.len() == 1)
                    .ok_or_else(|| type_err(path, "a variant name or an object with one key", json))?;
                let (wire, body) = entries.into_iter().next().expect("one entry");
                let index = find(&wire)?;
                if decl.variants[index].fields.is_empty() {
                    return Err(JsonErr {
                        kind: JsonErrKind::Type,
                        message: format!("{}: variant \"{}\" has no payload, so it is a string", where_, wire),
                    });
                }
                (index, Some(body))
            }
        },
    };
    let variant = &decl.variants[index];
    let payload = &typed
        .iter()
        .find(|(n, _)| *n == variant.name)
        .expect("the checker typed every declared variant")
        .1;
    let wire = field_attrs::serial_name(&variant.attrs, &variant.name);
    let mut fields = Vec::with_capacity(variant.fields.len());
    if let Some(body) = body {
        let inner = if tag_field.is_some() {
            path.to_string()
        } else if path.is_empty() {
            format!("variant {}", wire)
        } else {
            format!("{}.{}", path, wire)
        };
        let bare = variant.fields.len() == 1 && rask_ast::decl::is_positional_field_name(&variant.fields[0].name);
        if bare {
            fields.push(json_to_typed(&body, &payload[0], &inner, cx)?);
        } else {
            let entries = object_entries(unwrap_json_value(&body))
                .ok_or_else(|| type_err(&inner, "an object", &body))?;
            for (field, field_ty) in variant.fields.iter().zip(payload) {
                match entries.iter().find(|(k, _)| *k == field.name) {
                    Some((_, v)) => fields.push(json_to_typed(v, field_ty, &child_path(&inner, &field.name), cx)?),
                    None if field_ty.is_option() => fields.push(Value::none()),
                    None => {
                        return Err(JsonErr {
                            kind: JsonErrKind::Missing,
                            message: format!("field \"{}\" not found in the JSON object", field.name),
                        })
                    }
                }
            }
        }
    }
    Ok(Value::enum_with_index(decl.name.clone(), variant.name.clone(), fields, index as u32))
}

/// Unwrap a JsonValue enum to its inner content for easier inspection.
fn unwrap_json_value(json: &Value) -> &Value {
    match json {
        Value::Enum {
            name,
            variant,
            fields,
            ..
        } if name == "JsonValue" => match variant.as_str() {
            "String" | "Number" | "Bool" | "Array" | "Object" => {
                fields.first().unwrap_or(json)
            }
            _ => json,
        },
        _ => json,
    }
}

fn is_json_null(v: &Value) -> bool {
    matches!(
        v,
        Value::Enum { name, variant, .. } if name == "JsonValue" && variant == "Null"
    ) || matches!(v, Value::Unit)
}

fn extract_string(v: &Value) -> Result<Value, ()> {
    match v {
        Value::String(_) => Ok(v.clone()),
        _ => Err(()),
    }
}

/// A number read into an integer type: cut toward zero, and refused when it
/// doesn't fit (#1953; std.json J2). `Err(None)` is "not a number at all".
fn extract_int(v: &Value, kind: crate::value::IntKind, path: &str) -> Result<Value, Option<JsonErr>> {
    let whole = match v {
        Value::Int(n, k) if matches!(k, crate::value::IntKind::U64) => (*n as u64) as f64,
        Value::Int(n, _) => *n as f64,
        Value::Float(f, _) => f.trunc(),
        _ => return Err(None),
    };
    let bits = kind.bits().unwrap_or(64);
    let (lo, hi) = if kind.is_unsigned() {
        (0.0, 2f64.powi(bits as i32))
    } else {
        (-(2f64.powi(bits as i32 - 1)), 2f64.powi(bits as i32 - 1))
    };
    if !(whole >= lo && whole < hi) {
        let name = match kind {
            crate::value::IntKind::I8 => "an i8",
            crate::value::IntKind::I16 => "an i16",
            crate::value::IntKind::I32 => "an i32",
            crate::value::IntKind::U8 => "a u8",
            crate::value::IntKind::U16 => "a u16",
            crate::value::IntKind::U32 => "a u32",
            crate::value::IntKind::U64 => "a u64",
            crate::value::IntKind::I64 | crate::value::IntKind::Untyped => "an i64",
        };
        let where_ = if path.is_empty() { "the value" } else { path };
        return Err(Some(JsonErr {
            kind: JsonErrKind::Type,
            message: format!("{} should be {}, found {:.0}", where_, name, whole),
        }));
    }
    let n = if matches!(kind, crate::value::IntKind::U64) { (whole as u64) as i64 } else { whole as i64 };
    Ok(Value::Int(n, kind))
}

fn extract_float(v: &Value) -> Result<Value, ()> {
    match v {
        Value::Float(f, k) => Ok(Value::Float(*f, *k)),
        Value::Int(n, _) => Ok(Value::Float(*n as f64, FloatKind::Untyped)),
        _ => Err(()),
    }
}

fn extract_bool(v: &Value) -> Result<Value, ()> {
    match v {
        Value::Bool(b) => Ok(Value::Bool(*b)),
        _ => Err(()),
    }
}

/// Key/value pairs of a JSON object, in the order they were parsed.
fn object_entries(v: &Value) -> Option<Vec<(String, Value)>> {
    match v {
        Value::Map(m) => {
            let map = m.lock().unwrap();
            let mut out = Vec::with_capacity(map.len());
            for (k, val) in map.iter() {
                let Value::String(s) = &k.value else { continue };
                out.push((s.lock().unwrap().clone(), val.clone()));
            }
            Some(out)
        }
        // A struct read as an object: `json.from_value` on an already-built value.
        Value::Struct(s) => {
            let guard = s.lock().unwrap();
            Some(guard.fields.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        }
        _ => None,
    }
}

// ─── Result / Option helpers ───

fn make_result_ok(value: Value) -> Value {
    Value::ok(value)
}

fn make_result_err(kind: JsonErrKind, msg: &str) -> Value {
    Value::err(make_json_error(kind, msg))
}

/// The `JsonError` a failing decode hands back (J3). A bare string used to go
/// here, so `e.message()` didn't resolve — the error had no type.
fn make_json_error(kind: JsonErrKind, msg: &str) -> Value {
    let text = |s: &str| Value::String(Arc::new(Mutex::new(s.to_string())));
    let payload = match &kind {
        JsonErrKind::Refused { path } => vec![text(path), text(msg)],
        _ => vec![text(msg)],
    };
    Value::stdlib_enum("JsonError", kind.variant(), payload)
}


