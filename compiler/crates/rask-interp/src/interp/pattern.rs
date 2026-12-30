// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Pattern matching and value comparison.

use std::collections::HashMap;
use std::sync::Arc;

use rask_ast::ty::TypeExpr;
use rask_ast::expr::{Expr, ExprKind, Pattern, PatternKind};
use rask_types::PatternTarget;

use crate::value::{IntKind, Value};

use super::Interpreter;

impl Interpreter {
    /// Does `name` name a real type (primitive, or a declared struct/enum)?
    /// Used to tell a type-discriminator pattern (`i32`, `DivError`) apart
    /// from a plain variable-binding pattern (`x`) on a Result scrutinee —
    /// only the former should fail the arm outright on a mismatch instead of
    /// falling through to bind.
    fn is_known_type_name(&self, name: &str) -> bool {
        let base = name;
        // The wide set here on purpose: a match arm can name `string`. A
        // nominal type missing from this list made `r is Meters` bind a new
        // variable called `Meters`, which always matches.
        rask_ast::primitives::is_builtin_value_type(base)
            || self.enums.contains_key(base)
            || self.struct_decls.contains_key(base)
            || self.nominal_targets.contains_key(base)
            || matches!(base, "Vec" | "Map")
    }

    /// ER22: what `else as e` holds after `if x is P` missed: `x` without
    /// the leaf `P` named, shaped as the checker typed it (`rest_ty`).
    ///
    /// On a two-branch value that's the payload of the other side. A flat
    /// `T? or E` keeps a layer: testing `T` or `E` leaves an optional (`E?`,
    /// `T?`), testing `none` leaves `T or E`. A union error less one member
    /// stays a result too (#1454).
    pub(super) fn else_binding_value(
        scrutinee_ty: Option<&rask_types::Type>,
        value: Value,
        rest_ty: Option<&rask_types::Type>,
    ) -> Value {
        use rask_types::Type;
        let Value::Enum { name, variant, fields, .. } = &value else { return value };
        if name != "Result" && name != "Option" {
            return value;
        }
        let payload = fields.first().cloned().unwrap_or(Value::Unit);
        match rest_ty {
            // `E?` or `T?` out of a flat value: the error moves into an
            // option; the success side already is one.
            Some(rest) if rest.is_option() => {
                if variant == "Err" { Value::some(payload) } else { payload }
            }
            Some(Type::Result { ok: rest_ok, .. }) => {
                let had_option = matches!(scrutinee_ty, Some(Type::Result { ok, .. }) if ok.is_option());
                if variant == "Ok" && had_option && !rest_ok.is_option() {
                    // `none` was tested, so the option holds a value.
                    let inner = match &payload {
                        Value::Enum { fields, .. } => fields.first().cloned().unwrap_or(Value::Unit),
                        other => other.clone(),
                    };
                    Value::ok(inner)
                } else {
                    value
                }
            }
            _ => payload,
        }
    }

    /// Does a pattern's enum spelling name the enum a value carries? Under a
    /// transparent `type alias HB = Holder<Big>` the pattern says `HB` while
    /// the value was built as `Holder`.
    fn names_enum(&self, spelled: &str, enum_name: &str) -> bool {
        spelled == enum_name || self.resolve_transparent_alias(spelled) == enum_name
    }

    /// Does `value` hold variant `pat_variant` of enum `pat_enum`? Against a
    /// `T or E` or `T?` the variant names a branch's own enum, so the walk
    /// goes into the payload (ER28); a flat `T? or E` wears an `Option`
    /// inside the `Ok` (`Ok(Some(Light.Red))`), so it goes through both
    /// layers (#1849).
    fn match_variant_tag(&self, pat_enum: &str, pat_variant: &str, value: &Value) -> Option<HashMap<String, Value>> {
        match value {
            Value::Enum { name: en, variant, .. } if self.names_enum(pat_enum, en) && variant == pat_variant => {
                Some(HashMap::new())
            }
            Value::Enum { name: en, variant, fields, .. } if wraps_payload(en, variant) => {
                self.match_variant_tag(pat_enum, pat_variant, fields.first()?)
            }
            _ => None,
        }
    }

    pub(super) fn match_pattern(&self, pattern: &Pattern, value: &Value) -> Option<HashMap<String, Value>> {
        match &pattern.kind {
            PatternKind::Wildcard => Some(HashMap::new()),

            PatternKind::Ident(name) => {
                // A module constant tests the value against the constant's,
                // the way a literal in its place would (type.enums/PM9).
                if let Some(PatternTarget::Constant) = self.pattern_targets.get(&pattern.id) {
                    // `u8.MAX` is a numeric type's constant, not a binding.
                    let constant = match name.split_once('.') {
                        Some((ty, field)) => crate::interp::eval_expr::primitive_type_constant(ty, field, self.types.target())?,
                        None => self.env.get(name)?,
                    };
                    return Self::value_eq(value, &constant).then(HashMap::new);
                }
                // A bare name the checker resolved to a variant tests that
                // variant: `o is Idle` against a `State?` is `State.Idle`.
                // The value can't say which enum was meant (`none` holds no
                // enum at all), so the checker's answer is the one used.
                if let Some(PatternTarget::Variant { enum_id, variant }) = self.pattern_targets.get(&pattern.id) {
                    if !name.contains('.') {
                        return self.match_variant_tag(&self.types.type_name(*enum_id), variant, value);
                    }
                }
                // Qualified name: "Message.Quit" → match enum "Message" variant "Quit"
                if let Some((path, pat_variant)) = name.rsplit_once('.') {
                    let pat_enum = path.rsplit('.').next().unwrap_or(path);
                    if let Value::Struct(ref s) = value {
                        // Unit struct variant with no fields
                        let guard = s.lock().unwrap();
                        return (guard.name == *name && guard.fields.is_empty()).then(HashMap::new);
                    }
                    return self.match_variant_tag(pat_enum, pat_variant, value);
                }
                // A variant of the scrutinee's own enum — match on the tag.
                //
                // Scoped to that enum on purpose. Asking whether *any* declared
                // enum has a variant by this name makes the answer depend on what
                // else the program happens to declare: `is ParseError` against a
                // `T or ParseError` stopped matching once the stdlib's `JsonError`
                // (which has a `ParseError` variant) was in the table, because
                // the name looked like a variant and the arm compared it against
                // `Err`. The scrutinee's own enum is the only one that can
                // legitimately answer this.
                if let Value::Enum { name: sc_name, variant, .. } = value {
                    let is_own_variant = self
                        .enums
                        .get(sc_name)
                        .is_some_and(|e| e.variants.iter().any(|v| v.name == *name));
                    if is_own_variant {
                        if variant == name {
                            return Some(HashMap::new());
                        } else {
                            return None;
                        }
                    }
                }
                // ER27: bare type name as match arm on a Result or Option
                // scrutinee — match by payload type. Primitives (`i32`,
                // `f64`, ...) and user type names (`DivError`) match if the
                // Ok/Err/Some payload has that runtime type. A name that's a
                // *recognized* type (primitive, or a declared struct/enum)
                // settles the arm outright: match or don't, but never fall
                // through to the generic variable-binding case below, which
                // binds unconditionally and used to let e.g. an `i32` arm
                // catch an Err(DivError) payload just because "i32" looked
                // like an ordinary identifier (#391). Option needs the same
                // treatment as Result (#579) — without it, `x is i32` on a
                // `T?` fell through to the variable-binding case and matched
                // unconditionally, `none` included.
                //
                // It's the type pattern with nothing bound, so it goes through
                // the same walk: a flat `string? or E` wears two wrappers, and
                // checking only the outer one answered `r is string` false
                // while `r is string as s` matched.
                if let Value::Enum { name: sc_name, .. } = value {
                    if (sc_name == "Result" || sc_name == "Option") && self.is_known_type_name(name) {
                        let as_type =
                            Pattern::new(pattern.id, PatternKind::TypePat { ty: TypeExpr::named(name.as_str()), binding: None }, pattern.span);
                        return self.match_pattern(&as_type, value);
                    }
                }
                // Not a known variant — treat as variable binding
                let mut bindings = HashMap::new();
                bindings.insert(name.clone(), value.clone());
                Some(bindings)
            }

            PatternKind::Literal(lit_expr) => {
                if self.values_equal(value, lit_expr) {
                    Some(HashMap::new())
                } else {
                    None
                }
            }

            PatternKind::Constructor { name, fields, .. } => {
                if let Value::Enum {
                    name: enum_name,
                    variant,
                    fields: enum_fields,
                    ..
                } = value
                {
                    // Handle qualified: "Message.Text" → enum "Message", variant
                    // "Text". Anything before the enum says where it lives:
                    // `pa.Shape.Circle`.
                    let matches = if let Some((path, pat_variant)) = name.rsplit_once('.') {
                        let pat_enum = path.rsplit('.').next().unwrap_or(path);
                        self.names_enum(pat_enum, enum_name) && variant == pat_variant
                    } else {
                        variant == name
                    };
                    if matches && fields.len() == enum_fields.len() {
                        let mut bindings = HashMap::new();
                        for (pat, val) in fields.iter().zip(enum_fields.iter()) {
                            if let Some(sub_bindings) = self.match_pattern(pat, val) {
                                bindings.extend(sub_bindings);
                            } else {
                                return None;
                            }
                        }
                        return Some(bindings);
                    }
                    // ER28: for a Result scrutinee, descend into Ok/Err and
                    // match against the inner value. Lets `match r { IoError.NotFound(p) => ... }`
                    // work when r: T or IoError.
                    if wraps_payload(enum_name, variant) {
                        if let Some(inner) = enum_fields.first() {
                            return self.match_pattern(pattern, inner);
                        }
                    }
                }
                None
            }

            PatternKind::Struct {
                name: pat_name,
                fields: pat_fields,
                rest: _, ..
            } => {
                if let Value::Struct(ref s) = value {
                    let guard = s.lock().unwrap();
                    if guard.name == *pat_name {
                        let mut bindings = HashMap::new();
                        for (field_name, _, field_pattern) in pat_fields {
                            if let Some(field_val) = guard.fields.get(field_name) {
                                if let Some(sub_bindings) =
                                    self.match_pattern(field_pattern, field_val)
                                {
                                    bindings.extend(sub_bindings);
                                } else {
                                    return None;
                                }
                            } else {
                                return None;
                            }
                        }
                        return Some(bindings);
                    }
                }
                // An enum variant with a named payload — `N { v }` — is written
                // the same way but isn't a struct value: the payload is stored
                // positionally on `Value::Enum` and the names live on the
                // declaration. Only `Value::Struct` was handled here, so such an
                // arm never matched at all and every one of them fell to the
                // wildcard (#910).
                if let Value::Enum { name: enum_name, variant, fields: payload, .. } = value {
                    let (pat_enum, pat_variant) = match pat_name.rsplit_once('.') {
                        Some((e, v)) => (Some(e.rsplit('.').next().unwrap_or(e)), v),
                        None => (None, pat_name.as_str()),
                    };
                    if variant != pat_variant
                        || pat_enum.is_some_and(|e| !self.names_enum(e, enum_name))
                    {
                        // ER28, as for `Constructor` above: against a
                        // `T or E` the arm names the error's own variant,
                        // so look inside the Ok/Err payload. `Fail.A(n)`
                        // desugars to this named form when `A`'s fields are
                        // labelled, and `assert r is Fail.A(n: 3)` is one
                        // from the start (#1958).
                        if wraps_payload(enum_name, variant) {
                            if let Some(inner) = payload.first() {
                                return self.match_pattern(pattern, inner);
                            }
                        }
                        return None;
                    }
                    // Field order comes from the declaration; the pattern may
                    // name a subset, in any order.
                    let decl_fields = self
                        .enums
                        .get(enum_name)
                        .and_then(|e| e.variants.iter().find(|v| v.name == *variant))
                        .map(|v| &v.fields)?;
                    let mut bindings = HashMap::new();
                    for (field_name, _, field_pattern) in pat_fields {
                        let idx = decl_fields.iter().position(|f| f.name == *field_name)?;
                        let field_val = payload.get(idx)?;
                        bindings.extend(self.match_pattern(field_pattern, field_val)?);
                    }
                    return Some(bindings);
                }
                None
            }

            PatternKind::Tuple(patterns) => {
                let elems = value.as_tuple_elements()?;
                if patterns.len() != elems.len() {
                    return None;
                }
                let mut bindings = HashMap::new();
                for (pat, val) in patterns.iter().zip(elems.iter()) {
                    bindings.extend(self.match_pattern(pat, val)?);
                }
                Some(bindings)
            }

            PatternKind::Or(patterns) => {
                for pat in patterns {
                    if let Some(bindings) = self.match_pattern(pat, value) {
                        return Some(bindings);
                    }
                }
                None
            }

            PatternKind::Range { start, end } => {
                // Bounds are literal chars or ints, checked by the parser.
                let in_range = match (value, &start.kind, &end.kind) {
                    (Value::Char(c), ExprKind::Char(s), ExprKind::Char(e)) => c >= s && c <= e,
                    (Value::Int(n, _), ExprKind::Int(s, _), ExprKind::Int(e, _)) => {
                        i128::from(*n) >= *s && i128::from(*n) <= *e
                    }
                    _ => false,
                };
                if in_range { Some(HashMap::new()) } else { None }
            }

            // ER23/ER27: `TypeName [as name]` type pattern, and OPT15's
            // `none`. A flat `T? or E` wears two wrappers, so the walk goes
            // down layer by layer — the pattern names one leaf (OPT30).
            PatternKind::TypePat { ty, binding } => {
                // In a generic body `T as x` names whatever this call bound
                // `T` to; the value only knows its concrete type (#1439).
                let resolved = self.resolve_type_param(ty);
                let ty = &resolved;
                let mut current = value;
                loop {
                    let Value::Enum { name: sc_name, variant, fields, .. } = current else {
                        return None;
                    };
                    if sc_name != "Result" && sc_name != "Option" {
                        return None;
                    }
                    // The absent branch carries no payload, so it's the
                    // variant itself that answers, not an inner value.
                    // An optional answers at its own layer. Looking further
                    // into a present one found the `none` inside a
                    // `some(none)`, so `x is none` on an `i64??` holding an
                    // absent `i64?` said yes (#2044).
                    if *ty == TypeExpr::NoneType {
                        if variant == "None" {
                            return Some(HashMap::new());
                        }
                        if sc_name == "Option" {
                            return None;
                        }
                    }
                    let Some(inner) = fields.first() else { return None };
                    // ER23 at variant granularity: `r is MyErr.Worse as w` names
                    // one variant of the error enum and binds *that variant's*
                    // payload. `match` has always dispatched this way on a
                    // `T or E`; `is` compared the whole error type against
                    // "MyErr.Worse", never matched, and descended into the payload
                    // looking for another two-branch value — so the test answered
                    // "no match" for the value it was written for (#766).
                    if let Some((written_enum, variant_name)) = enum_variant_path(ty) {
                        // The checker resolved which enum the pattern names;
                        // a generic one's values carry its declared name
                        // (`GrowError#192`), not the written `GrowError`.
                        let declared = match self.pattern_targets.get(&pattern.id) {
                            Some(PatternTarget::Variant { enum_id, .. }) => Some(self.types.type_name(*enum_id)),
                            _ => None,
                        };
                        let enum_name = declared.as_deref().unwrap_or(written_enum);
                        if let Value::Enum { name, variant: v, fields: payload, .. } = inner {
                            if name == enum_name && v == variant_name {
                                let mut bindings = HashMap::new();
                                if let Some(n) = binding {
                                    bindings.insert(n.clone(), variant_payload(payload));
                                }
                                return Some(bindings);
                            }
                            // Right enum, wrong variant — this test is false, and
                            // descending into the payload would answer a different
                            // question.
                            if name == enum_name {
                                return None;
                            }
                        }
                    }
                    if runtime_type_matches(inner, ty) {
                        let mut bindings = HashMap::new();
                        if let Some(n) = binding {
                            bindings.insert(n.clone(), inner.clone());
                        }
                        return Some(bindings);
                    }
                    current = inner;
                }
            }
        }
    }

    pub(super) fn values_equal(&self, value: &Value, lit_expr: &Expr) -> bool {
        match (&value, &lit_expr.kind) {
            (Value::Int(a, _), ExprKind::Int(b, _)) => i128::from(*a) == *b,
            (Value::Int128(a), ExprKind::Int(b, _)) => *a == *b,
            (Value::Uint128(a), ExprKind::Int(b, _)) => *a == *b as u128,
            (Value::Float(a, _), ExprKind::Float(b, _)) => *a == *b,
            (Value::Bool(a), ExprKind::Bool(b)) => *a == *b,
            (Value::Char(a), ExprKind::Char(b)) => *a == *b,
            (Value::String(a), ExprKind::String(b)) => *a.lock().unwrap() == *b,
            _ => false,
        }
    }

    /// Whether two values are the one collection, not two with equal contents.
    pub(crate) fn same_collection(a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Vec(a), Value::Vec(b)) => Arc::ptr_eq(a, b),
            (Value::Map(a), Value::Map(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    /// Compare two runtime values for equality.
    pub(crate) fn value_eq(a: &Value, b: &Value) -> bool {
        crate::with_stack_room(|| Self::value_eq_here(a, b))
    }

    fn value_eq_here(a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Unit, Value::Unit) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Int(a, _), Value::Int(b, _)) => a == b,
            // `value_hash` and `value_cmp` both have these; equality didn't, so
            // a 128-bit Map key hashed to the right bucket and then compared
            // unequal to itself (#663). Mixed with a machine-width integer too,
            // since an unsuffixed literal arrives as `Int` — `m.get(5)` on a
            // `Map<i128, _>` has to find the key it just inserted.
            (Value::Int128(a), Value::Int128(b)) => a == b,
            (Value::Uint128(a), Value::Uint128(b)) => a == b,
            (Value::Int128(a), Value::Int(b, _)) | (Value::Int(b, _), Value::Int128(a)) => {
                *a == *b as i128
            }
            (Value::Uint128(a), Value::Int(b, _)) | (Value::Int(b, _), Value::Uint128(a)) => {
                *b >= 0 && *a == *b as u128
            }
            (Value::Float(a, _), Value::Float(b, _)) => a == b,
            (Value::Char(a), Value::Char(b)) => a == b,
            // Locking both sides hangs when they are the same buffer, and a
            // string compared with itself isn't hypothetical: `for mutate (k, v)
            // in map` writes each entry back under the key it just read out, so
            // probe and stored key share one Arc (#738). Same guard the struct
            // arm below already carries.
            (Value::String(a), Value::String(b)) => {
                Arc::ptr_eq(a, b) || *a.lock().unwrap() == *b.lock().unwrap()
            }
            (Value::Bytes(a), Value::Bytes(b)) => a == b,
            (Value::Enum { name: n1, variant: v1, fields: f1, .. },
             Value::Enum { name: n2, variant: v2, fields: f2, .. }) => {
                n1 == n2 && v1 == v2 && f1.len() == f2.len()
                    && f1.iter().zip(f2.iter()).all(|(a, b)| Self::value_eq(a, b))
            }
            // Pointer equality is address equality — `p == q` asks whether
            // they point at the same place, never what is stored there.
            (Value::RawPtr(a), Value::RawPtr(b)) => a.same_place(b),
            // Field-wise, the same shape `value_hash` already uses. Without this
            // two structurally equal structs never compared equal, so a Map keyed
            // by a struct could be inserted into but never read: `m.insert(Id {
            // value: 1 }, …)` then `m.get(Id { value: 1 })` missed every time.
            //
            // This is the auto-derived equality. A type with its own `extend T
            // with Equal` isn't consulted — there's no interpreter to dispatch
            // through here — which is the same limitation the enum arm has.
            // Two links are equal when they name the same node — identity,
            // not the node's fields (mem.racks/RK11). `call_link_method`
            // answers the direct `a == b` spelling; this is the path a `Map`
            // takes, and without an arm here it fell to `_ => false`, so a
            // link key could be inserted and never found again (#1268).
            (Value::Link { node: n1, .. }, Value::Link { node: n2, .. }) => Arc::ptr_eq(n1, n2),
            (Value::Struct(s1), Value::Struct(s2)) => {
                if Arc::ptr_eq(s1, s2) {
                    return true;
                }
                let a = s1.lock().unwrap();
                let b = s2.lock().unwrap();
                a.name == b.name
                    && a.fields.len() == b.fields.len()
                    && a.fields.iter().all(|(name, av)| {
                        b.fields.get(name).is_some_and(|bv| Self::value_eq(av, bv))
                    })
            }
            // TU9: a tuple compares element by element, and so does a `Vec`.
            // Without this a `Map<(i64, i64), …>` accepted an insert and then
            // missed every read, while native found the key (#812).
            (Value::Tuple(a), Value::Tuple(b)) => {
                Arc::ptr_eq(a, b)
                    || (a.len() == b.len()
                        && a.iter().zip(b.iter()).all(|(x, y)| Self::value_eq(x, y)))
            }
            // Same `ptr_eq` shortcut the struct arm carries: locking both sides
            // hangs when they are the same buffer.
            (Value::Vec(a), Value::Vec(b)) => {
                if Arc::ptr_eq(a, b) {
                    return true;
                }
                let a = a.lock().unwrap();
                let b = b.lock().unwrap();
                a.items.len() == b.items.len()
                    && a.items.iter().zip(b.items.iter()).all(|(x, y)| Self::value_eq(x, y))
            }
            // A nominal newtype is its underlying value plus a name (T9), so
            // two of the same type compare by what they wrap. Without this a
            // `Map<UserId, …>` could be inserted into but never read back.
            (Value::Nominal { type_name: n1, inner: i1 },
             Value::Nominal { type_name: n2, inner: i2 }) => {
                n1 == n2 && Self::value_eq(i1, i2)
            }
            _ => false,
        }
    }

    /// Compute a hash for a runtime value (for auto-derived Hashable).
    pub(crate) fn value_hash(value: &Value) -> u64 {
        crate::with_stack_room(|| Self::value_hash_here(value))
    }

    fn value_hash_here(value: &Value) -> u64 {
        use std::hash::{Hash, Hasher};
        use std::collections::hash_map::DefaultHasher;
        let mut hasher = DefaultHasher::new();
        match value {
            Value::Unit => 0u8.hash(&mut hasher),
            Value::Bool(b) => b.hash(&mut hasher),
            Value::Int(n, _) => n.hash(&mut hasher),
            Value::Int128(n) => n.hash(&mut hasher),
            Value::Uint128(n) => n.hash(&mut hasher),
            Value::Char(c) => c.hash(&mut hasher),
            Value::String(s) => s.lock().unwrap().hash(&mut hasher),
            Value::Bytes(b) => b.hash(&mut hasher),
            Value::Enum { name, variant, fields, .. } => {
                name.hash(&mut hasher);
                variant.hash(&mut hasher);
                for f in fields {
                    Self::value_hash(f).hash(&mut hasher);
                }
            }
            Value::Struct(ref s) => {
                let guard = s.lock().unwrap();
                guard.name.hash(&mut hasher);
                for (k, v) in &guard.fields {
                    k.hash(&mut hasher);
                    Self::value_hash(v).hash(&mut hasher);
                }
            }
            Value::Nominal { type_name, inner } => {
                type_name.hash(&mut hasher);
                Self::value_hash(inner).hash(&mut hasher);
            }
            // Element-wise, to match the equality arm — every tuple used to
            // hash to the same number, which is only survivable because
            // equality decides the bucket, and equality had no arm either.
            Value::Tuple(items) => {
                items.len().hash(&mut hasher);
                for item in items.iter() {
                    Self::value_hash(item).hash(&mut hasher);
                }
            }
            Value::Vec(v) => {
                let guard = v.lock().unwrap();
                guard.items.len().hash(&mut hasher);
                for item in &guard.items {
                    Self::value_hash(item).hash(&mut hasher);
                }
            }
            // Equal keys hash equal, and equal here is the same node. The slot
            // index is what identifies one without going through its address —
            // the same thing `l.hash()` answers on both backends, and the same
            // reason: an address doesn't replay (#1268).
            Value::Link { rack_id, node } => {
                Self::link_slot(*rack_id, node).hash(&mut hasher);
            }
            _ => 0u8.hash(&mut hasher),
        }
        hasher.finish()
    }

    /// A node's slot in its rack, or -1 when the rack is gone.
    ///
    /// What identifies a node without naming where it happens to sit. Native
    /// reads the same number out of the node header (`rask_link_slot`).
    pub(crate) fn link_slot(rack_id: u32, node: &Arc<std::sync::Mutex<crate::value::StructData>>) -> i64 {
        crate::value::rack_by_id(rack_id)
            .and_then(|r| {
                let key = Arc::as_ptr(node) as usize;
                let slot = r.lock().unwrap().slot_of.get(&key).copied();
                slot
            })
            .map(|s| s as i64)
            .unwrap_or(-1)
    }

    /// Compare two runtime values for ordering.
    /// Returns None if the values are not comparable.
    pub(crate) fn value_cmp(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
        // A value can nest deeper than one stack holds (#2084).
        if crate::stack_nearly_exhausted() {
            return crate::grow_interp_stack(|| Self::value_cmp(a, b));
        }
        match (a, b) {
            // A `u64` travels as its bit pattern in an i64, so one above
            // `i64::MAX` reads as negative. Compared signed, `sort()` put
            // 18000000000000000000 ahead of 3.
            (Value::Int(a, IntKind::U64), Value::Int(b, _))
            | (Value::Int(a, _), Value::Int(b, IntKind::U64)) => Some((*a as u64).cmp(&(*b as u64))),
            (Value::Int(a, _), Value::Int(b, _)) => Some(a.cmp(b)),
            (Value::Int128(a), Value::Int128(b)) => Some(a.cmp(b)),
            (Value::Uint128(a), Value::Uint128(b)) => Some(a.cmp(b)),
            // The float total order (type.operators/ORD3): NaN sorts last rather
            // than comparing Equal to everything, which left a NaN in a Vec
            // stopping the sort wherever it happened to sit. The comparison
            // *operators* stay IEEE — that's `call_float_method`, not this.
            (Value::Float(a, _), Value::Float(b, _)) => Some(crate::value::float_total_cmp(*a, *b)),
            // `s <= s` hands the same Arc in twice; locking it a second time
            // deadlocks, so answer from identity first.
            (Value::String(a), Value::String(b)) => {
                if Arc::ptr_eq(a, b) {
                    return Some(std::cmp::Ordering::Equal);
                }
                Some(a.lock().unwrap().cmp(&*b.lock().unwrap()))
            }
            (Value::Bytes(a), Value::Bytes(b)) => Some(a.as_slice().cmp(b.as_slice())),
            (Value::Bool(a), Value::Bool(b)) => Some(a.cmp(b)), // false < true
            (Value::Char(a), Value::Char(b)) => Some(a.cmp(b)),
            // CO3: structs — lexicographic by field declaration order
            // (IndexMap preserves insertion order = declaration order)
            (Value::Struct(ref s1), Value::Struct(ref s2)) => {
                if Arc::ptr_eq(s1, s2) {
                    return Some(std::cmp::Ordering::Equal);
                }
                let g1 = s1.lock().unwrap();
                let g2 = s2.lock().unwrap();
                for ((_, v1), (_, v2)) in g1.fields.iter().zip(g2.fields.iter()) {
                    match Self::value_cmp(v1, v2) {
                        Some(std::cmp::Ordering::Equal) => continue,
                        other => return other,
                    }
                }
                Some(std::cmp::Ordering::Equal)
            }
            // CO1: enums — variant order first, then payload
            (Value::Enum { variant_index: i1, variant: v1, fields: f1, .. },
             Value::Enum { variant_index: i2, variant: v2, fields: f2, .. }) => {
                if v1 != v2 {
                    return Some(i1.cmp(i2));
                }
                // Same variant — compare payloads lexicographically
                for (a, b) in f1.iter().zip(f2.iter()) {
                    match Self::value_cmp(a, b) {
                        Some(std::cmp::Ordering::Equal) => continue,
                        other => return other,
                    }
                }
                Some(std::cmp::Ordering::Equal)
            }
            // TU9: element by element, left to right — the first difference
            // decides, like a word in a dictionary.
            (Value::Tuple(a), Value::Tuple(b)) => {
                if a.len() != b.len() {
                    return None;
                }
                for (x, y) in a.iter().zip(b.iter()) {
                    match Self::value_cmp(x, y) {
                        Some(std::cmp::Ordering::Equal) => continue,
                        other => return other,
                    }
                }
                Some(std::cmp::Ordering::Equal)
            }
            _ => None,
        }
    }
}

/// Does the runtime `value` have type `ty_name`?
/// Handles primitives (`i32`, `f64`, `string`, `bool`, `char`) and named
/// enum/struct types. Used by ER27 match type patterns.
/// What a binder on an enum variant sees: the one field, a tuple of several, or
/// unit when the variant carries nothing.
fn variant_payload(fields: &[Value]) -> Value {
    match fields.len() {
        0 => Value::Unit,
        1 => fields[0].clone(),
        _ => Value::tuple(fields.to_vec()),
    }
}

fn runtime_type_matches(value: &Value, ty: &TypeExpr) -> bool {
    // `Heap(x)` evaluates to `x` here: the box has no value of its own, so
    // `Heap<i64> as b` asks about what it holds (#1791).
    if let TypeExpr::Named { path, args, .. } = ty {
        if let ([name], [inner]) = (path.as_slice(), args.as_slice()) {
            if name == "Heap" {
                return runtime_type_matches(value, inner);
            }
        }
    }
    let head = ty.name().unwrap_or_default();
    let bare = ty.bare_name().unwrap_or_default();
    match value {
        Value::Bool(_) => bare == "bool",
        Value::Char(_) => bare == "char",
        Value::String(_) => bare == "string",
        // `Value::Int` holds the register-width integers; 128-bit ones are
        // `Int128`/`Uint128` and match their own arms.
        Value::Int(_, _) => rask_ast::primitives::is_machine_integer(bare),
        Value::Float(_, _) => rask_ast::primitives::is_float(bare),
        // A user type compares on its base name. The value carries `Wrap`; the
        // test can be written `Wrap<i64>`, and nothing at runtime records which
        // instantiation this one is — same reason `Vec` below only checks `Vec`.
        // `m.get("k") is Wrap<i64> as w` on a `Map<string, Wrap<i64>>` answered
        // false here while native took the branch (#871).
        Value::Enum { name, .. } => *name == head,
        Value::Struct(s) => s.lock().unwrap().name == head,
        // `type Meters = i64` is its own type. Its generic runtime name is
        // "nominal", so the catch-all below never matched `r is Meters`.
        Value::Nominal { type_name, .. } => *type_name == head,
        // Generic containers: compare the base name only — the interpreter
        // doesn't track element types at runtime, so it can't verify `<i32>`
        // matches. rask#217 generic type patterns.
        Value::Vec(_) => head == "Vec",
        // A tuple type has no name to compare — the arity is all this can check.
        Value::Tuple(items) => matches!(ty, TypeExpr::Tuple(elems) if elems.len() == items.len()),
        Value::Map(_) => head == "Map",
        // Everything else answers with its own runtime type name — Duration,
        // Instant, File, Cell, Shared, TcpConnection, and the 128-bit integers.
        // A catch-all `false` here said "no" for every one of them, so
        // `r is Duration` on a `Duration or TimeError` took the else branch and
        // bound the Duration as if it were the error.
        other => other.type_name() == head,
    }
}

/// `MyErr.Worse` as a pattern's type: the enum and the variant it names.
fn enum_variant_path(ty: &TypeExpr) -> Option<(&str, &str)> {
    match ty {
        TypeExpr::Named { path, args, .. } if args.is_empty() => match path.as_slice() {
            [enum_name, variant] => Some((enum_name, variant)),
            _ => None,
        },
        _ => None,
    }
}


/// `Ok`, `Err` and `Some` hold the value a variant pattern is really about:
/// `match r { IoError.NotFound(p) => .. }` on a `T or IoError`, and the same
/// through the `Option` of a flat `T? or E`.
fn wraps_payload(enum_name: &str, variant: &str) -> bool {
    (enum_name == "Result" && matches!(variant, "Ok" | "Err"))
        || (enum_name == "Option" && variant == "Some")
}
