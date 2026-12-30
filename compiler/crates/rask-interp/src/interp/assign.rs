// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Assignment and destructuring.

use rask_ast::expr::{Expr, ExprKind, Pattern};
use rask_types::Type;
use rask_ast::stmt::TuplePat;

use crate::env::Slot;
use crate::value::Value;

use super::{Interpreter, RuntimeError};

/// OPT6/#380: widen a bare `T` to `Some(T)` when it's stored into a slot that
/// currently holds an `Option` (an `Option<T>`-typed place). Storing `none`
/// (already an `Option`) passes through. This matches the type checker accepting
/// `x = v` / `pool[h].f = v` as widening positions — without it, the bare value
/// lands in the slot and a later `?` read sees no `Some`.
fn wrap_like(old: Option<&Value>, new: Value) -> Value {
    let old_is_option = matches!(old, Some(Value::Enum { name, .. }) if name == "Option");
    let new_is_option = matches!(&new, Value::Enum { name, .. } if name == "Option");
    if old_is_option && !new_is_option {
        Value::some(new)
    } else {
        new
    }
}

impl Interpreter {
    /// Destructure a value according to a list of TuplePat patterns.
    /// Handles nested patterns like `(a, (b, c), _)` recursively.
    /// A destructure that read variable `init` as a move: the slot it
    /// queued to empty, taken back off the queue, with the variable's
    /// type. The destructure moves only the parts it binds
    /// (mem.ownership/O12), and the caller queues those instead. A
    /// resource still goes whole: its parts leave only through its own
    /// `take self` methods (O15).
    pub(super) fn moved_whole(&mut self, init: &Expr, moves_from: usize) -> Option<(Slot, Type)> {
        if !matches!(init.kind, ExprKind::Ident(_)) || self.pending_moves.len() != moves_from + 1 {
            return None;
        }
        let ty = self.node_types.get(&init.id)?.clone();
        if self.types.is_copy(&ty) || self.types.is_linear_value(&ty) {
            return None;
        }
        Some((self.pending_moves.pop()?, ty))
    }

    /// Queue each part `pats` binds out of the tuple in `slot` that isn't
    /// Copy. One that doesn't line up with its type keeps the whole move.
    pub(super) fn move_tuple_parts(&mut self, pats: &[TuplePat], slot: Slot, ty: &Type) {
        let mut parts = Vec::new();
        if self.tuple_parts_bound(pats, &slot, ty, &mut parts) {
            self.pending_moves.extend(parts);
        } else {
            self.pending_moves.push(slot);
        }
    }

    fn tuple_parts_bound(&self, pats: &[TuplePat], slot: &Slot, ty: &Type, out: &mut Vec<Slot>) -> bool {
        let Type::Tuple(elems) = ty else { return false };
        if elems.len() != pats.len() {
            return false;
        }
        pats.iter().zip(elems).enumerate().all(|(i, (pat, elem))| {
            let part = Slot::TupleElem(Box::new(slot.clone()), i);
            match pat {
                TuplePat::Wildcard => true,
                TuplePat::Name(_) => {
                    if !self.types.is_copy(elem) {
                        out.push(part);
                    }
                    true
                }
                TuplePat::Nested(inner) => self.tuple_parts_bound(inner, &part, elem, out),
            }
        })
    }

    /// Queue each field `fields` binds out of the struct in `slot` that
    /// isn't Copy. One the type doesn't name keeps the whole move.
    pub(super) fn move_struct_parts(&mut self, fields: &[(String, rask_ast::Span, Pattern)], slot: Slot, ty: &Type) {
        let declared = self.struct_field_types(ty);
        let held = match slot.get() {
            Some(Value::Struct(ref s)) => Some(s.clone()),
            _ => None,
        };
        let (Some(declared), Some(held)) = (declared, held) else {
            self.pending_moves.push(slot);
            return;
        };
        let mut parts = Vec::new();
        for (name, _, _) in fields {
            let Some((_, fty)) = declared.iter().find(|(n, _)| n == name) else {
                self.pending_moves.push(slot);
                return;
            };
            if !self.types.is_copy(fty) {
                parts.push(Slot::Field(held.clone(), name.clone()));
            }
        }
        self.pending_moves.extend(parts);
    }

    /// A struct type's fields, with its type arguments filled in.
    pub(super) fn struct_field_types(&self, ty: &Type) -> Option<Vec<(String, Type)>> {
        let (id, args) = match ty {
            Type::Named(id) => (*id, &[][..]),
            Type::Generic { base, args } => (*base, args.as_slice()),
            _ => return None,
        };
        let rask_types::TypeDef::Struct { type_params, fields, .. } = self.types.get(id)? else {
            return None;
        };
        let subst = rask_check::TypeTable::generic_field_subst(type_params, args);
        Some(fields.iter().map(|(n, t)| (n.clone(), rask_check::TypeTable::substitute_generic_field(t, &subst))).collect())
    }

    /// The payload types of one variant of an enum type, at its arguments.
    pub(super) fn variant_payload_types(&self, ty: &Type, variant: &str) -> Option<Vec<Type>> {
        let (id, args) = match ty {
            Type::Named(id) => (*id, &[][..]),
            Type::Generic { base, args } => (*base, args.as_slice()),
            _ => return None,
        };
        let rask_types::TypeDef::Enum { type_params, variants, .. } = self.types.get(id)? else {
            return None;
        };
        let (_, payload) = variants.iter().find(|(n, _)| n == variant)?;
        let subst = rask_check::TypeTable::generic_field_subst(type_params, args);
        Some(payload.iter().map(|t| rask_check::TypeTable::substitute_generic_field(t, &subst)).collect())
    }

    pub(super) fn destructure_tuple_pats(&mut self, pats: &[TuplePat], value: Value) -> Result<(), RuntimeError> {
        let elements = Self::value_to_elements(value, pats.len())?;
        for (pat, val) in pats.iter().zip(elements) {
            self.bind_tuple_pat(pat, val)?;
        }
        Ok(())
    }

    fn bind_tuple_pat(&mut self, pat: &TuplePat, value: Value) -> Result<(), RuntimeError> {
        match pat {
            TuplePat::Name(name) => {
                self.env.define(name.clone(), value);
            }
            TuplePat::Wildcard => {
                // discard
            }
            TuplePat::Nested(inner_pats) => {
                let elements = Self::value_to_elements(value, inner_pats.len())?;
                for (p, v) in inner_pats.iter().zip(elements) {
                    self.bind_tuple_pat(p, v)?;
                }
            }
        }
        Ok(())
    }

    /// Extract positional elements from a tuple-like value (tuple, Vec or Struct).
    fn value_to_elements(value: Value, expected: usize) -> Result<Vec<Value>, RuntimeError> {
        match value {
            Value::Tuple(ref items) => {
                if items.len() != expected {
                    return Err(RuntimeError::TypeError(format!(
                        "tuple destructuring: expected {} elements, got {}",
                        expected, items.len()
                    )));
                }
                Ok((**items).clone())
            }
            Value::Vec(ref v) => {
                let vec = v.lock().unwrap();
                if vec.len() != expected {
                    return Err(RuntimeError::TypeError(format!(
                        "tuple destructuring: expected {} elements, got {}",
                        expected, vec.len()
                    )));
                }
                Ok(vec.items.clone())
            }
            Value::Struct(ref s) => {
                let guard = s.lock().unwrap();
                let vals: Vec<_> = guard.fields.values().cloned().collect();
                if vals.len() != expected {
                    return Err(RuntimeError::TypeError(format!(
                        "tuple destructuring: expected {} elements, got {}",
                        expected, vals.len()
                    )));
                }
                Ok(vals)
            }
            _ => {
                Err(RuntimeError::TypeError(format!(
                    "cannot destructure {} into tuple", value.type_name()
                )))
            }
        }
    }

    fn assign_nested_field(&self, obj: &Value, field_chain: &[String], value: Value) -> Result<(), RuntimeError> {
        // `p.x = v` through a raw pointer: change the value where it points
        // and put it back, so a pointer into C memory sees the write too.
        if let Value::RawPtr(p) = obj {
            let pointee = p.read()?;
            self.assign_nested_field(&pointee, field_chain, value)?;
            return p.write(pointee);
        }
        if field_chain.is_empty() {
            return Err(RuntimeError::TypeError(
                "cannot assign to a value directly through nested field chain".to_string(),
            ));
        }

        if field_chain.len() == 1 {
            let field = &field_chain[0];
            match obj {
                // A struct field and a node field are the same write. Writing a
                // link into either creates an incoming edge, and the target's
                // delete has to be able to find it — so both record a backlink.
                // (`world.player = e` and `entity.target = e` differ only in
                // where the holder lives.)
                Value::Struct(s) | Value::Link { node: s, .. } => {
                    let mut guard = s.lock().unwrap();
                    self.check_bits(&guard.name, field, &value)?;
                    // A union's write makes this member the live one (UN3).
                    if self.union_decls.contains_key(&guard.name) {
                        guard.fields.clear();
                    }
                    let previous = guard.fields.get(field).cloned();
                    let value = wrap_like(previous.as_ref(), value);
                    guard.fields.insert(field.clone(), value.clone());
                    drop(guard);
                    crate::rack::register_field(s, field, previous.as_ref(), &value);
                    return Ok(());
                }
                Value::Vec(v) if field.parse::<usize>().is_ok() => {
                    let idx = field.parse::<usize>().unwrap();
                    let mut vec = v.lock().unwrap();
                    if idx < vec.len() {
                        let value = wrap_like(Some(&vec[idx]), value);
                        vec[idx] = value.clone();
                        drop(vec);
                        // A list backlink names the list, not the slot, so the
                        // displaced element needs no unlinking — see store.rs.
                        crate::rack::register_element(v, &value);
                        return Ok(());
                    }
                    return Err(RuntimeError::IndexOutOfBounds { index: idx as i64, len: vec.len() });
                }
                _ => return Err(RuntimeError::TypeError(format!(
                    "cannot assign field '{}' on {}", field, obj.type_name()
                ))),
            }
        }

        // Multi-level: drill down through struct fields
        let first = &field_chain[0];
        match obj {
            Value::Struct(s) | Value::Link { node: s, .. } => {
                let guard = s.lock().unwrap();
                let inner = guard.fields.get(first).cloned().ok_or_else(|| {
                    RuntimeError::TypeError(format!("no field '{}' on struct", first))
                })?;
                drop(guard);
                // A tuple field is rebuilt and written back as a whole, which
                // records whatever links the new tuple holds.
                if let Value::Tuple(items) = &inner {
                    let rebuilt = self.tuple_with_written(items, &field_chain[1..], value)?;
                    s.lock().unwrap().fields.insert(first.clone(), rebuilt.clone());
                    crate::rack::register_field(s, first, Some(&inner), &rebuilt);
                    return Ok(());
                }
                self.assign_nested_field(&inner, &field_chain[1..], value)
            }
            Value::Tuple(items) if first.parse::<usize>().is_ok() => {
                // Reached through something that can't be written back — the
                // element itself must be a cell for the write to land.
                let i = first.parse::<usize>().unwrap();
                let inner = items.get(i).cloned().ok_or(RuntimeError::IndexOutOfBounds {
                    index: i as i64,
                    len: items.len(),
                })?;
                self.assign_nested_field(&inner, &field_chain[1..], value)
            }
            // `world.player.health = x` — the edge is optional, so the chain
            // steps through `Some(link)` transparently once it is known live.
            Value::Enum { name, variant, fields, .. }
                if name == "Option" && variant == "Some" && !fields.is_empty() =>
            {
                self.assign_nested_field(&fields[0], field_chain, value)
            }
            _ => Err(RuntimeError::TypeError(format!(
                "cannot access field '{}' on {}", first, obj.type_name()
            ))),
        }
    }

    /// `items` with the place `chain` names inside it set to `value`, as a new
    /// tuple. An element that is a cell (a struct) is written in place; a
    /// nested tuple is rebuilt the same way.
    fn tuple_with_written(
        &self,
        items: &std::sync::Arc<Vec<Value>>,
        chain: &[String],
        value: Value,
    ) -> Result<Value, RuntimeError> {
        let Some(first) = chain.first() else {
            return Err(RuntimeError::TypeError("cannot assign to a tuple directly through a field chain".to_string()));
        };
        let i = first.parse::<usize>().map_err(|_| {
            RuntimeError::TypeError(format!("cannot access field '{}' on tuple", first))
        })?;
        let mut new_items: Vec<Value> = (**items).clone();
        let len = new_items.len();
        let slot = new_items.get_mut(i).ok_or(RuntimeError::IndexOutOfBounds { index: i as i64, len })?;
        if chain.len() == 1 {
            *slot = wrap_like(Some(slot), value);
        } else if let Value::Tuple(inner) = &slot.clone() {
            *slot = self.tuple_with_written(inner, &chain[1..], value)?;
        } else {
            self.assign_nested_field(slot, &chain[1..], value)?;
        }
        Ok(Value::tuple(new_items))
    }

    /// Evaluate an expression that will be the target of an index assignment.
    /// For bare idents, looks up in env. For nested Index exprs, evaluates to
    /// get the Arc-wrapped collection (Vec/Map/Pool share through Arc<Mutex>).
    fn eval_index_target(&mut self, expr: &Expr) -> Result<Value, RuntimeError> {
        match &expr.kind {
            ExprKind::Ident(var_name) => {
                self.env.get(var_name)
                    .ok_or_else(|| RuntimeError::UndefinedVariable(var_name.clone()))
            }
            _ => self.eval_expr(expr).map_err(|diag| diag.error),
        }
    }

    /// Assign `value` into `container[idx]`.
    fn assign_index(&mut self, container: &Value, idx: &Value, value: Value) -> Result<(), RuntimeError> {
        let idx = &super::eval_expr::narrow_position(container, idx.clone())?;
        // `p[i] = v` is `*p.add(i) = v`.
        if let (Value::RawPtr(p), Value::Int(i, _)) = (container, idx) {
            return p.stepped(*i as i64).write(value);
        }
        match container {
            Value::Vec(v) => {
                if let Value::Int(i, _) = idx {
                    let idx = *i as usize;
                    let mut vec = v.lock().unwrap();
                    if idx < vec.len() {
                        let stored = wrap_like(Some(&vec[idx]), value);
                        vec[idx] = stored.clone();
                        drop(vec);
                        // A link written into a slot is an edge, as one pushed
                        // is: deleting its node has to reach this slot.
                        crate::rack::register_element(v, &stored);
                        Ok(())
                    } else {
                        Err(RuntimeError::IndexOutOfBounds { index: *i, len: vec.len() })
                    }
                } else {
                    Err(RuntimeError::TypeError("Vec index must be an integer".to_string()))
                }
            }
            Value::Map(m) => {
                self.map_insert(m, idx.clone(), value)?;
                Ok(())
            }
            _ => Err(RuntimeError::TypeError(format!(
                "cannot index-assign on {}", container.type_name()
            ))),
        }
    }

    /// Assign `value` into a field chain on `container[idx].field_chain...`.
    fn assign_index_field(
        &mut self,
        container: &Value,
        idx: &Value,
        field_chain: &[String],
        value: Value,
    ) -> Result<(), RuntimeError> {
        let idx = &super::eval_expr::narrow_position(container, idx.clone())?;
        if let (Value::RawPtr(p), Value::Int(i, _)) = (container, idx) {
            return self.assign_nested_field(&Value::RawPtr(p.stepped(*i as i64)), field_chain, value);
        }
        match container {
            Value::Vec(v) => {
                if let Value::Int(i, _) = idx {
                    let idx = *i as usize;
                    let mut vec = v.lock().unwrap();
                    if idx < vec.len() {
                        // A tuple element is a value, not a cell: build the
                        // new tuple and put it back in the slot (#2228).
                        if let Value::Tuple(items) = &vec[idx] {
                            let items = items.clone();
                            let rebuilt = self.tuple_with_written(&items, field_chain, value)?;
                            vec[idx] = rebuilt.clone();
                            drop(vec);
                            crate::rack::register_element(v, &rebuilt);
                            return Ok(());
                        }
                        self.assign_nested_field(&vec[idx], field_chain, value)
                    } else {
                        Err(RuntimeError::IndexOutOfBounds { index: *i, len: vec.len() })
                    }
                } else {
                    Err(RuntimeError::TypeError("Vec index must be an integer".to_string()))
                }
            }
            Value::Map(m) => match self.map_get(m, idx.clone())? {
                Some(Value::Tuple(ref items)) => {
                    let rebuilt = self.tuple_with_written(&items, field_chain, value)?;
                    self.map_insert(m, idx.clone(), rebuilt)?;
                    Ok(())
                }
                Some(v) => self.assign_nested_field(&v, field_chain, value),
                None => Err(RuntimeError::Panic("key not found in map".to_string())),
            },
            _ => Err(RuntimeError::TypeError(format!(
                "cannot index into {}; only Vec, Map, and Pool support indexing", container.type_name()
            ))),
        }
    }

    pub(super) fn assign_target(&mut self, target: &Expr, value: Value) -> Result<(), RuntimeError> {
        match &target.kind {
            // `*p = v` through a raw pointer writes where it points. Peeling the
            // deref off the way `Owned` wants assigned `v` to `p` itself, so the
            // pointer became a number and the buffer never saw the write.
            //
            // mem.owned/OW3: writing through `*owned` is a mutable borrow, and
            // `Owned<T>` is transparent — the binding already holds the T. So
            // `(*p).x = v` is `p.x = v`, and the deref peels off here.
            ExprKind::Unary { op: rask_ast::expr::UnaryOp::Deref, operand } => {
                let target = self.eval_expr(operand).map_err(|diag| diag.error)?;
                if let Value::RawPtr(p) = &target {
                    return p.write(value);
                }
                self.assign_target(operand, value)
            }
            ExprKind::Ident(name) => {
                let value = wrap_like(self.env.get(name).as_ref(), value);
                if !self.env.assign(name, value) {
                    return Err(RuntimeError::UndefinedVariable(name.clone()));
                }
                Ok(())
            }
            ExprKind::Field { .. } => {
                let mut field_chain = Vec::new();
                let mut current = target;
                while let ExprKind::Field { object, field: f, .. } = &current.kind {
                    field_chain.push(f.clone());
                    current = object;
                }
                field_chain.reverse();

                // `(*p).x` names the same storage as `p.x` — the deref is a
                // borrow through a transparent `Owned`, not a step in the path.
                while let ExprKind::Unary {
                    op: rask_ast::expr::UnaryOp::Deref, operand,
                } = &current.kind {
                    current = operand;
                }

                match &current.kind {
                    ExprKind::Ident(var_name) => {
                        if let Some(obj) = self.env.get(var_name) {
                            let obj = obj.clone();
                            // A tuple is a value, not a cell: writing into one
                            // builds the new tuple and stores it back (#1799).
                            if let Value::Tuple(items) = &obj {
                                let rebuilt = self.tuple_with_written(items, &field_chain, value)?;
                                self.env.assign(var_name, rebuilt);
                                return Ok(());
                            }
                            self.assign_nested_field(&obj, &field_chain, value)
                        } else {
                            Err(RuntimeError::UndefinedVariable(var_name.clone()))
                        }
                    }
                    ExprKind::Index { object: idx_obj, index: idx_expr } => {
                        let idx_val = self.eval_expr(idx_expr).map_err(|diag| diag.error)?;
                        let container = self.eval_index_target(idx_obj)?;
                        self.assign_index_field(&container, &idx_val, &field_chain, value)
                    }
                    // Inline sync access: shared.write().field = value
                    ExprKind::MethodCall { object, method, args, .. }
                        if args.is_empty() && matches!(method.as_str(), "write" | "read") =>
                    {
                        let receiver = self.eval_expr(object).map_err(|diag| diag.error)?;
                        let obj = self.call_inline_sync_access(&receiver, method)
                            .map_err(|_| RuntimeError::TypeError(format!(
                                "invalid inline sync access: .{}() on {}",
                                method, receiver.type_name()
                            )))?;
                        self.assign_nested_field(&obj, &field_chain, value)
                    }
                    // `x!.f = v` through a link writes the node, and a
                    // `none` panics the way reading `x!` does. Any other
                    // payload is a copy, which the checker rejects (#2075).
                    ExprKind::Unwrap { expr: inner, message, bang } => {
                        let whole = self.eval_expr(inner).map_err(|diag| diag.error)?;
                        let payload = self
                            .force(&whole, message.as_deref(), *bang)
                            .map_err(|diag| diag.error)?;
                        self.assign_nested_field(&payload, &field_chain, value)
                    }
                    _ => Err(RuntimeError::TypeError("invalid assignment target; assign to a variable, field, or index".to_string())),
                }
            }
            ExprKind::Index { object, index } => {
                let idx = self.eval_expr(index).map_err(|diag| diag.error)?;
                let obj = self.eval_index_target(object)?;
                self.assign_index(&obj, &idx, value)
            }
            _ => Err(RuntimeError::TypeError(
                "invalid assignment target".to_string(),
            )),
        }
    }
}

