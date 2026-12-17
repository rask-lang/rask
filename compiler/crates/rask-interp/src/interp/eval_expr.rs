// SPDX-License-Identifier: (MIT OR Apache-2.0)
//\! Expression evaluation.

use indexmap::IndexMap;
use std::sync::{Arc, Mutex, RwLock, mpsc};

use rask_ast::expr::{ArgMode, BinOp, Expr, ExprKind, UnaryOp};
use rask_ast::ty::TypeExpr;

use crate::value::{FloatKind, ModuleKind, PoolTask, StructData, ThreadPoolInner, TypeConstructorKind, Value};

use crate::env::Slot;
use super::{AssertDetail, Interpreter, RuntimeDiagnostic, RuntimeError};

/// What `locate` found: storage a write can reach, or only a value.
enum Located {
    Place(Slot),
    Value(Value),
}

impl Located {
    fn into_value(self) -> Value {
        match self {
            Located::Place(cell) => cell.get().unwrap_or(Value::Unit),
            Located::Value(v) => v,
        }
    }
}


/// type.primitives/NT1 — a numeric type's associated constant, carrying the
/// type's own width so overflow checks see the right bounds. u64::MAX doesn't
/// fit an i64; it's carried as the same bit pattern and read back unsigned
/// because the kind says U64.
pub(crate) fn primitive_type_constant(type_name: &str, field: &str, machine: rask_ast::Target) -> Option<Value> {
    use crate::value::IntKind;
    use rask_ast::expr::Literal;
    match machine.numeric_constant(type_name, field)? {
        Literal::Float(f) => {
            let kind = FloatKind::from_name(type_name).unwrap_or(FloatKind::Untyped);
            Some(Value::Float(kind.round(f), kind))
        }
        Literal::Int(n) => {
            let kind = match type_name {
                "i128" => return Some(Value::Int128(n)),
                "u128" => return Some(Value::Uint128(n as u128)),
                "i8" => IntKind::I8,
                "i16" => IntKind::I16,
                "i32" => IntKind::I32,
                "i64" => IntKind::I64,
                "isize" => IntKind::isize_kind(machine),
                "u8" => IntKind::U8,
                "u16" => IntKind::U16,
                "u32" => IntKind::U32,
                "u64" => IntKind::U64,
                "usize" => IntKind::usize_kind(machine),
                _ => return None,
            };
            Some(Value::Int(n as i64, kind))
        }
        _ => None,
    }
}

/// True when a condition contains an `is` pattern whose bindings the rest of
/// the condition and the taken branch need to see. Only `&&` chains qualify:
/// under `||` or `!` a match on one side says nothing about the other.
pub(super) fn cond_binds_pattern(cond: &Expr) -> bool {
    match &cond.kind {
        ExprKind::IsPattern { .. } => true,
        // OPT19: `expr? as v` binds too — a bare `expr?` with no binder doesn't.
        ExprKind::IsPresent { binding: Some(_), .. } => true,
        ExprKind::Binary { op: BinOp::And, left, right } => {
            cond_binds_pattern(left) || cond_binds_pattern(right)
        }
        _ => false,
    }
}

/// Set origin on an error value (the inner payload of Err). Only sets if not already set (ER15).
fn set_error_origin(mut val: Value, origin: &Arc<str>) -> Value {
    if let Value::Enum { origin: existing, .. } = &mut val {
        existing.get_or_insert_with(|| origin.clone());
    }
    val
}

/// The absent value an emptied optional slot is left holding (OPT32).
fn absent_value() -> Value {
    Value::none()
}

/// The present counterpart — an optional holding `payload`.
fn present_value(payload: Value) -> Value {
    Value::some(payload)
}

/// ER31a: build the boundary-enum variant around a propagated error.
/// What a call site knows about its arguments beyond their values: the
/// place behind each `mutate` one, and the optional layers the checker gave
/// each expression.
struct CallArgPlaces {
    slots: Vec<Option<Slot>>,
    depths: Vec<Option<usize>>,
}

impl Interpreter {
    /// Run a `catch` handler with the error bound. `catch _ =>` binds nothing —
    /// the discard is visible in the source, so there's no name to introduce.
    fn run_catch_body(
        &mut self,
        clause: &rask_ast::expr::CatchClause,
        err: Value,
    ) -> Result<Value, RuntimeDiagnostic> {
        self.env.push_scope();
        if !clause.is_discard() {
            self.env.define(clause.binder.clone(), err);
        }
        let result = self.eval_expr(&clause.body);
        self.env.pop_scope();
        result
    }

    fn wrap_propagated_error(&self, wrap: &rask_types::ErrorWrap, inner: Value) -> Value {
        let variant_index = self
            .enums
            .get(&wrap.enum_name)
            .and_then(|d| d.variants.iter().position(|v| v.name == wrap.variant))
            .unwrap_or(0) as u32;
        Value::Enum {
            name: wrap.enum_name.clone(),
            variant: wrap.variant.clone(),
            fields: vec![inner],
            variant_index,
            origin: None,
        }
    }

    /// `val!`: the payload of a `Some` or `Ok`, or the panic for `none` and
    /// `Err`, reported at the `!` rather than where the operand starts
    /// (ctrl.panic/S6, #1372).
    pub(super) fn force(
        &mut self,
        val: &Value,
        message: Option<&str>,
        bang: rask_ast::Span,
    ) -> Result<Value, RuntimeDiagnostic> {
        match val {
            Value::Enum {
                variant, fields, ..
            } => match variant.as_str() {
                "Some" => Ok(fields.first().cloned().unwrap_or(Value::Unit)),
                "None" => {
                    if let Some(msg) = message {
                        Err(RuntimeDiagnostic::new(
                            RuntimeError::Panic(msg.to_string()),
                            bang
                        ))
                    } else {
                        Err(RuntimeDiagnostic::new(RuntimeError::ForcedAbsent, bang))
                    }
                }
                "Ok" => Ok(fields.first().cloned().unwrap_or(Value::Unit)),
                "Err" => {
                    if let Some(msg) = message {
                        Err(RuntimeDiagnostic::new(
                            RuntimeError::Panic(msg.to_string()),
                            bang
                        ))
                    } else {
                        // ER15: `!` panics *using* the error's message.
                        // The payload is right here, and every error
                        // type has a `message()` — E0344 is what makes
                        // that true — so there is always something to
                        // say beyond "it was an error" (#1009).
                        let payload = fields.first().cloned().unwrap_or(Value::Unit);
                        Err(match self.describe_error_value(&payload) {
                            Ok(text) => RuntimeDiagnostic::new(RuntimeError::ForcedError(text), bang),
                            Err(e) => RuntimeDiagnostic::new(e, bang),
                        })
                    }
                }
                _ => Err(RuntimeDiagnostic::new(
                    RuntimeError::TypeError(format!(
                        "! operator requires Option or Result, got {}",
                        variant
                    )),
                    bang
                )),
            },
            _ => Err(RuntimeDiagnostic::new(
                RuntimeError::TypeError(format!(
                    "! operator requires Option or Result, got {}",
                    val.type_name()
                )),
                bang
            )),
        }
    }
}

/// Set origin on a Result.Err or Option.None wrapper and its inner error value.
/// Only sets if not already set (first propagation site wins, per ER15).
fn set_result_origin(mut val: Value, origin: &Arc<str>) -> Value {
    if let Value::Enum { variant, fields, origin: existing, .. } = &mut val {
        if variant == "Err" || variant == "None" {
            for f in fields.iter_mut() {
                *f = set_error_origin(std::mem::replace(f, Value::Unit), origin);
            }
            existing.get_or_insert_with(|| origin.clone());
        }
    }
    val
}

/// Map comparison method names back to operator symbols.
fn comparison_op_symbol(method: &str) -> Option<&'static str> {
    match method {
        "eq" => Some("=="),
        "lt" => Some("<"),
        "gt" => Some(">"),
        "le" => Some("<="),
        "ge" => Some(">="),
        _ => None,
    }
}

/// One operand as an assertion message shows it.
///
/// A string is quoted, because an empty one and a trailing space are invisible
/// otherwise — `assertion failed:  ==  ` says nothing. Everything else renders
/// the way it prints. Native quotes the same way and doesn't escape either, so
/// the same failing assert reads the same on both backends (#994).
fn assert_operand(v: &Value) -> String {
    match v {
        Value::String(s) => format!("\"{}\"", s.lock().unwrap()),
        Value::Char(c) => format!("'{}'", c),
        other => format!("{}", other),
    }
}

/// Build a descriptive failure message for assert/check.
///
/// After desugaring, `a == b` becomes `a.eq(b)` and `a != b` becomes
/// `!a.eq(b)`. This function recognizes both forms and re-evaluates the
/// operands to show actual values in the error message.
/// Render a failed comparison the way the native runtime renders it.
///
/// The two backends drifted here: native quoted strings and chars and the
/// interpreter didn't, so `assert "a" == "b"` reported `"a" == "b"` on one and
/// `a == b` on the other. Native's is the better message — quotes are what make
/// a trailing space or an empty string visible — so this follows it, including
/// the detail that the string form carries no `(left: …, right: …)` tail: the
/// values are already in the line, and repeating a long string twice buries it.
///
/// `differential.sh` compares the two backends' output byte for byte, so a
/// suite file with a failing string comparison used to diverge on formatting
/// alone.
/// How the comparison read, or the empty string when there is nothing to say.
///
/// The caller supplies "assertion failed" / "check failed" — this is only the
/// detail after it, so a form with no detail can come back empty rather than
/// repeating the caller's own words back at it (#1098).
fn format_comparison(interp: &Interpreter, left: &Value, op: &str, right: &Value) -> String {
    // Same order as the MIR side picks its helper: the string form when both
    // sides are strings, then char when both are chars, then the plain form.
    // A `string?` against a string is neither: it renders as an optional does.
    if matches!(left, Value::String(_)) && matches!(right, Value::String(_)) {
        return format!("\"{}\" {} \"{}\"", left, op, right);
    }
    if matches!(left, Value::Char(_)) && matches!(right, Value::Char(_)) {
        return format!(
            "'{}' {} '{}' (left: '{}', right: '{}')",
            left, op, right, left, right,
        );
    }
    // A Vec, a struct, an optional: native lowers each side through the same
    // renderer `{:debug}` uses, and so does this.
    if !renders_as_operand(left) || !renders_as_operand(right) {
        let (l, r) = (interp.debug_format(left), interp.debug_format(right));
        return format!("{} {} {} (left: {}, right: {})", l, op, r, l, r);
    }
    format!("{} {} {} (left: {}, right: {})", left, op, right, left, right)
}

/// A scalar, which prints the way it does under `println`. Anything else
/// goes through the debug renderer.
fn renders_as_operand(v: &Value) -> bool {
    matches!(
        v,
        Value::Bool(_)
            | Value::Int(..)
            | Value::Int128(_)
            | Value::Uint128(_)
            | Value::Float(..)
            | Value::Char(_)
            | Value::String(_)
    )
}

/// The detail line for a failed `assert`/`check` with no hand-written message.
///
/// Empty when the operands can't be read back — the caller's "assertion
/// failed" then stands alone.
fn build_comparison_message(interp: &mut Interpreter, condition: &Expr) -> String {
    match &condition.kind {
        // Desugared comparison: a.eq(b), a.lt(b), etc.
        ExprKind::MethodCall { object, method, args, .. }
            if args.len() == 1 && comparison_op_symbol(method).is_some() =>
        {
            let op_str = comparison_op_symbol(method).unwrap();
            let left_val = interp.eval_expr(object).ok();
            let right_val = interp.eval_expr(&args[0].expr).ok();
            match (left_val, right_val) {
                (Some(l), Some(r)) => format_comparison(interp, &l, op_str, &r),
                _ => String::new(),
            }
        }
        // Desugared != : !(a.eq(b))
        ExprKind::Unary { op: UnaryOp::Not, operand } => {
            match &operand.kind {
                ExprKind::MethodCall { object, method, args, .. }
                    if method == "eq" && args.len() == 1 =>
                {
                    let left_val = interp.eval_expr(object).ok();
                    let right_val = interp.eval_expr(&args[0].expr).ok();
                    match (left_val, right_val) {
                        (Some(l), Some(r)) => format_comparison(interp, &l, "!=", &r),
                        _ => String::new(),
                    }
                }
                _ => {
                    let val = interp.eval_expr(operand).ok();
                    match val {
                        Some(v) => format!("!({}) — value was {}", v, v),
                        None => String::new(),
                    }
                }
            }
        }
        // Pre-desugar Binary (in case desugar was skipped, e.g. spec test runner)
        ExprKind::Binary { op, left, right } if matches!(op,
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge
        ) => {
            let op_str = match op {
                BinOp::Eq => "==",
                BinOp::Ne => "!=",
                BinOp::Lt => "<",
                BinOp::Gt => ">",
                BinOp::Le => "<=",
                BinOp::Ge => ">=",
                _ => unreachable!(),
            };
            let left_val = interp.eval_expr(left).ok();
            let right_val = interp.eval_expr(right).ok();
            match (left_val, right_val) {
                (Some(l), Some(r)) => format_comparison(interp, &l, op_str, &r),
                _ => String::new(),
            }
        }
        // is pattern: assert x is Some
        ExprKind::IsPattern { expr, pattern, .. } => {
            let pat_name = match &pattern.kind {
                rask_ast::expr::PatternKind::Constructor { name, .. } => name.as_str(),
                rask_ast::expr::PatternKind::Ident(n) => n.as_str(),
                rask_ast::expr::PatternKind::Wildcard => "_",
                _ => "pattern",
            };
            let val = interp.eval_expr(expr).ok();
            match val {
                Some(v) => format!("{} is not {}", v, pat_name),
                None => String::new(),
            }
        }
        _ => String::new(),
    }
}

impl Interpreter {
    /// A condition's truth, with any `is` bindings in it visible to the rest of
    /// the condition.
    ///
    /// `if` and `while` have gone through `eval_cond_bindings` since #256;
    /// `assert` and `check` evaluated their condition as an ordinary expression,
    /// so `assert e is Bad.FoundAt(at) && at == 2` failed with "undefined
    /// variable `at`" while the same test under `if` worked, and native ran both.
    /// The bindings live for the condition and no longer — there is no branch
    /// here for them to be visible in.
    fn eval_cond_scoped(&mut self, cond: &Expr) -> Result<bool, RuntimeDiagnostic> {
        if !cond_binds_pattern(cond) {
            let value = self.eval_expr(cond)?;
            return Ok(self.is_truthy(&value));
        }
        self.env.push_scope();
        let taken = self.eval_cond_bindings(cond);
        self.env.pop_scope();
        taken
    }

    /// Evaluate a condition, defining each `is` pattern's bindings in the
    /// current scope as it matches, so later `&&` operands can use them.
    /// Callers push the scope that holds them.
    pub(super) fn eval_cond_bindings(&mut self, cond: &Expr) -> Result<bool, RuntimeDiagnostic> {
        match &cond.kind {
            ExprKind::Binary { op: BinOp::And, left, right } => {
                if !self.eval_cond_bindings(left)? {
                    return Ok(false);
                }
                self.eval_cond_bindings(right)
            }
            ExprKind::IsPattern { expr: inner, pattern } => {
                let value = self.eval_expr(inner)?;
                match self.match_pattern(pattern, &value) {
                    Some(bindings) => {
                        for (name, val) in bindings {
                            self.env.define(name, val);
                        }
                        Ok(true)
                    }
                    None => Ok(false),
                }
            }
            // OPT19: `expr? as v` — present means bind the payload and take the
            // branch; absent (or an error) means don't.
            ExprKind::IsPresent { expr: inner, binding: Some(name) } => {
                let value = self.eval_expr(inner)?;
                let (present, payload) = match &value {
                    Value::Enum { variant, fields, .. } => (
                        matches!(variant.as_str(), "Some" | "Ok"),
                        fields.first().cloned().unwrap_or(Value::Unit),
                    ),
                    // A niche-encoded optional arrives as the payload itself.
                    other => (true, other.clone()),
                };
                if present {
                    self.env.define(name.clone(), payload);
                }
                Ok(present)
            }
            _ => {
                let value = self.eval_expr(cond)?;
                Ok(self.is_truthy(&value))
            }
        }
    }

    /// The numeric type a `parse` call was inferred to produce, spelled the way
    /// a turbofish would have spelled it. `None` when the slot isn't a number
    /// the parse surface has a width for.
    /// What `json.decode<T>` builds, as the checker resolved `T`: the ok side
    /// of the call's type, with this call's type parameters bound.
    ///
    /// The written argument is only a spelling. `json.JsonValue` and an
    /// imported `JsonValue` are the same type, and comparing the spelling
    /// sent the qualified one down the struct-decoding path (#1435). A
    /// spelling also can't say what `[i64; SIZE]`'s length is or what a
    /// generic's fields hold.
    fn json_decode_target(&self, node_id: rask_ast::NodeId) -> Option<rask_types::Type> {
        let rask_types::Type::Result { ok, .. } = self.node_types.get(&node_id)? else {
            return None;
        };
        let ok = match self.generic_frames.last().and_then(|f| f.as_deref()) {
            Some(frame) => rask_check::substitute_type(ok, frame),
            None => (**ok).clone(),
        };
        (!ok.has_unsolved_var()).then_some(ok)
    }

    fn parse_target_from_node(&self, node_id: rask_ast::NodeId) -> Option<&'static str> {
        use rask_types::Type as T;
        let T::Result { ok, .. } = self.node_types.get(&node_id)? else {
            return None;
        };
        Some(match **ok {
            T::I8 => "i8",
            T::I16 => "i16",
            T::I32 => "i32",
            T::I64 => "i64",
            T::U8 => "u8",
            T::U16 => "u16",
            T::U32 => "u32",
            T::U64 => "u64",
            T::Usize => "usize",
            T::Isize => "isize",
            T::F32 => "f32",
            T::F64 => "f64",
            _ => return None,
        })
    }

    /// Pick which string parse a `parse` call wants. An explicit
    /// `parse<f64>()` names the target; `const x: f64 = s.parse()` leaves it to
    /// inference, so fall back to the checker's type for the call node. Names
    /// other than `parse` pass through untouched.
    fn parse_target_method(
        &self,
        method: &str,
        type_args: &Option<Vec<rask_ast::ty::TypeExpr>>,
        node_id: rask_ast::NodeId,
    ) -> std::string::String {
        if method != "parse" {
            return method.to_string();
        }
        let float_target = match type_args.as_ref().and_then(|ta| ta.first()) {
            Some(ty) => matches!(ty.bare_name(), Some("f32" | "f64")),
            None => matches!(
                self.node_types.get(&node_id),
                Some(rask_types::Type::Result { ok, .. })
                    if matches!(**ok, rask_types::Type::F32 | rask_types::Type::F64)
            ),
        };
        if float_target { "parse_float".to_string() } else { method.to_string() }
    }

    /// Evaluate an expression whose result is transferred into a new owner
    /// (a binding, an assignment target, a struct field, a collection slot).
    /// Reading a place — a variable, field, or index — copies value-type
    /// aggregates so the new owner can't alias the source (VS1). Fresh
    /// temporaries (literals, calls, arithmetic) are already independent and
    /// pass through untouched.
    pub(crate) fn eval_owned(&mut self, expr: &Expr) -> Result<Value, RuntimeDiagnostic> {
        let value = self.eval_expr(expr)?;
        if Self::expr_is_place(expr) {
            Ok(value.copy_on_bind())
        } else {
            Ok(value)
        }
    }

    /// What a `[..]` literal builds: a fixed-size array when the type checker
    /// typed it `[T; N]`, a `Vec` when the slot it lands in is one.
    fn collection_literal(&self, id: rask_ast::NodeId, values: Vec<Value>) -> Value {
        match self.node_types.get(&id) {
            Some(rask_types::Type::Array { .. }) => Value::array(values),
            _ => Value::vec(values),
        }
    }

    /// A place expression names existing storage that may still be live after
    /// the read, so copying it on transfer is required for value semantics.
    fn expr_is_place(expr: &Expr) -> bool {
        matches!(
            expr.kind,
            ExprKind::Ident(_) | ExprKind::Field { .. } | ExprKind::Index { .. }
        )
    }

    /// Where an expression's value lives, when a write can reach it there: a
    /// variable, or a field, element or map entry inside one. Anything else is
    /// just its value. Each part of the expression is evaluated once, so a
    /// caller can read the value from the place instead of evaluating twice.
    fn locate(&mut self, expr: &Expr) -> Result<Located, RuntimeDiagnostic> {
        match &expr.kind {
            ExprKind::Ident(name) => match self.env.slot_of(name) {
                Some(cell) => Ok(Located::Place(cell.clone())),
                None => Ok(Located::Value(self.eval_expr(expr)?)),
            },
            // `*owned` is the owned value itself (mem.owned/OW3).
            ExprKind::Unary { op: UnaryOp::Deref, operand } => match self.locate(operand)? {
                Located::Place(cell)
                    if !matches!(cell.get(), Some(Value::RawPtr(_))) => Ok(Located::Place(cell)),
                _ => Ok(Located::Value(self.eval_expr(expr)?)),
            },
            // A name that isn't a variable heads a type or module path
            // (`Color.Red`, `i32.MAX`), which only `eval_expr` knows.
            ExprKind::Field { object, .. }
                if matches!(&object.kind, ExprKind::Ident(n) if self.env.slot_of(n).is_none()) =>
            {
                Ok(Located::Value(self.eval_expr(expr)?))
            }
            ExprKind::Field { object, field } => {
                let located = self.locate(object)?;
                // `t.1` where `t` is a place: a place of its own, so
                // `mutate t.1` writes `t` (#1819).
                if let Located::Place(parent) = &located {
                    if let Some(Value::Tuple(items)) = &parent.get() {
                        if let Some(i) = field.parse::<usize>().ok().filter(|i| *i < items.len()) {
                            return Ok(Located::Place(Slot::TupleElem(Box::new(parent.clone()), i)));
                        }
                    }
                }
                let base = located.into_value();
                let place = match &base {
                    Value::Struct(s) | Value::Link { node: s, .. }
                        if s.lock().unwrap().fields.contains_key(field) =>
                    {
                        Some(Slot::Field(Arc::clone(s), field.clone()))
                    }
                    Value::Vec(v) => field
                        .parse::<usize>()
                        .ok()
                        .filter(|i| *i < v.lock().unwrap().len())
                        .map(|i| Slot::Elem(Arc::clone(v), i)),
                    _ => None,
                };
                match place {
                    Some(place) => Ok(Located::Place(place)),
                    None => Ok(Located::Value(self.read_field(expr.id, base, field, expr.span)?)),
                }
            }
            ExprKind::Index { object, index } => {
                let base = self.locate(object)?.into_value();
                let idx = self.eval_expr(index)?;
                let idx = narrow_position(&base, idx).map_err(|e| RuntimeDiagnostic::new(e, expr.span))?;
                let place = match (&base, &idx) {
                    (Value::Vec(v), Value::Int(i, _)) => usize::try_from(*i)
                        .ok()
                        .filter(|i| *i < v.lock().unwrap().len())
                        .map(|i| Slot::Elem(Arc::clone(v), i)),
                    (Value::Map(m), _) => {
                        let key = self
                            .map_key(idx.clone())
                            .map_err(|e| RuntimeDiagnostic::new(e, expr.span))?;
                        let map = m.lock().unwrap();
                        self.map_index(&map, &key)
                            .map_err(|e| RuntimeDiagnostic::new(e, expr.span))?
                            .map(|i| Slot::Entry(Arc::clone(m), i))
                    }
                    _ => None,
                };
                match place {
                    Some(place) => Ok(Located::Place(place)),
                    // Out of bounds, a missing key, a string byte: the read
                    // says what's wrong.
                    None => Ok(Located::Value(self.read_index(base, idx, expr.span)?)),
                }
            }
            _ => Ok(Located::Value(self.eval_expr(expr)?)),
        }
    }

    /// Evaluate a call's arguments, and find the place behind each `mutate`
    /// one. The callee binds its parameter to that place, so every write
    /// lands on the caller's storage the moment it happens — including one
    /// made after the call returned, by a Sequence driven later (#1324, #1489).
    fn eval_call_args(
        &mut self,
        args: &[rask_ast::expr::CallArg],
    ) -> Result<(Vec<Value>, CallArgPlaces), RuntimeDiagnostic> {
        let mut values = Vec::with_capacity(args.len());
        let mut places = Vec::with_capacity(args.len());
        let depths = args.iter().map(|a| self.static_option_depth(&a.expr)).collect();
        let moves_from = self.pending_moves.len();
        for arg in args {
            if matches!(arg.mode, ArgMode::Mutate | ArgMode::Deleting) {
                match self.locate(&arg.expr)? {
                    Located::Place(cell) => {
                        values.push(cell.get().unwrap_or(Value::Unit));
                        places.push(Some(cell));
                    }
                    Located::Value(v) => {
                        values.push(v);
                        places.push(None);
                    }
                }
            } else {
                values.push(self.eval_expr(&arg.expr)?);
                places.push(None);
            }
        }
        self.complete_moves(moves_from);
        Ok((values, CallArgPlaces { slots: places, depths }))
    }

    /// Empty the slots queued since `from`: their hand-over happened.
    pub(super) fn complete_moves(&mut self, from: usize) {
        for slot in self.pending_moves.drain(from..) {
            slot.set(Value::Unit);
        }
    }

    /// Hand the next call to `callee` the places behind its `mutate`
    /// parameters and the arguments' optional layers, indexed by parameter
    /// (see `LentArgs`).
    fn lend_places(&mut self, callee: &str, args: CallArgPlaces) {
        let CallArgPlaces { slots, depths } = args;
        let worth_it = slots.iter().any(Option::is_some) || depths.iter().any(Option::is_some);
        self.lent_args = worth_it.then(|| super::LentArgs {
            depth: self.call_depth,
            callee: callee.to_string(),
            slots,
            depths,
        });
    }

    /// `obj.field`, once `obj` is evaluated.
    fn read_field(&mut self, node: rask_ast::NodeId, obj: Value, field: &str, span: rask_ast::Span) -> Result<Value, RuntimeDiagnostic> {
        // `p.x` is `(*p).x`: the field of what the pointer points at.
        if let Value::RawPtr(p) = &obj {
            let pointee = p.read().map_err(|e| RuntimeDiagnostic::new(e, span))?;
            return self.read_field(node, pointee, field, span);
        }
        match obj {
            Value::Struct(ref s) => {
                let guard = s.lock().unwrap();
                if let Some(v) = guard.fields.get(field) {
                    return Ok(v.clone());
                }
                if let Some(u) = self.union_decls.get(&guard.name) {
                    return crate::interp::union_bits::reinterpret(u, &guard.fields, field, self.types.target())
                        .map_err(|msg| RuntimeDiagnostic::new(RuntimeError::TypeError(msg), span));
                }
                Ok(Value::Unit)
            }
            // Following a link: one deref, nothing to check. No lookup,
            // no liveness test — the link holds the node.
            Value::Link { ref node, .. } => {
                Ok(node.lock().unwrap().fields.get(field).cloned().unwrap_or(Value::Unit))
            }
            // Nominal type .value extraction
            Value::Nominal { ref inner, .. } if field == "value" => {
                Ok(*inner.clone())
            }
            // Tuple field access: tuple.0, tuple.1, ...
            Value::Tuple(ref items) if field.parse::<usize>().is_ok() => {
                let idx = field.parse::<usize>().unwrap();
                Ok(items.get(idx).cloned().unwrap_or(Value::Unit))
            }
            Value::Vec(ref v) if field.parse::<usize>().is_ok() => {
                let idx = field.parse::<usize>().unwrap();
                let vec = v.lock().unwrap();
                Ok(vec.get(idx).cloned().unwrap_or(Value::Unit))
            }
            // `time.Instant`, `http.Response`, `json.JsonValue` — an
            // exported type name resolves to the type, so the qualified
            // and unqualified spellings mean the same thing. `math` is the
            // one module whose members are values rather than types.
            Value::Module(kind) => {
                if kind.exports_type(field) {
                    return Ok(Value::Type(field.to_string()));
                }
                if kind == ModuleKind::Math {
                    return self.get_math_field(field)
                        .map_err(|e| RuntimeDiagnostic::new(e, span));
                }
                // `fs.exists` named as a value: the same function `import
                // fs.exists` binds (#1783).
                if rask_stdlib::StubRegistry::load().has_method(kind.name(), field) {
                    return Ok(Value::ModuleFunction { module: kind, function: field.to_string() });
                }
                Err(RuntimeDiagnostic::new(
                    RuntimeError::TypeError(format!(
                        "module has no member '{}'",
                        field
                    )),
                    span
                ))
            }
            Value::Package(ref pkg_name) => {
                // A stdlib module with no Rust side of its own (`bits`)
                // is bound as a package, but its types are registered
                // under their bare names, like every stdlib type. The
                // prefixed lookup above never found `bits$BinaryBuilder`
                // and the type was unreachable through its module
                // (#1456). Same answer `Value::Module` gives.
                if rask_stdlib::modules::exports_type(pkg_name, field) {
                    return Ok(Value::Type(field.to_string()));
                }
                // `hex.encode` named as a value (#1783).
                // A generic one carries the types the checker gave this use.
                if let Some(name) = self.rask_module_function(pkg_name, field) {
                    return Ok(Value::Function { name, generics: self.call_generics(node) });
                }
                Err(RuntimeDiagnostic::new(
                    RuntimeError::UndefinedVariable(field.to_string()),
                    span,
                ))
            }
            // Type-level field access: handles lib.Color.Red after
            // lib.Color resolved to Value::Type("lib$Color").
            Value::Type(ref type_name) => {
                if let Some(enum_decl) = self.enums.get(type_name) {
                    if let Some((vidx, variant)) = enum_decl.variants.iter().enumerate().find(|(_, v)| v.name == *field) {
                        let field_count = variant.fields.len();
                        if field_count == 0 {
                            return Ok(Value::Enum {
                                name: type_name.clone(),
                                variant: field.to_string(),
                                fields: vec![],
                                variant_index: vidx as u32, origin: None,
                            });
                        } else {
                            return Ok(Value::EnumConstructor {
                                enum_name: type_name.clone(),
                                variant_name: field.to_string(),
                                field_count,
                                variant_index: vidx as u32,
                            });
                        }
                    }
                }
                Err(RuntimeDiagnostic::new(
                    RuntimeError::TypeError(format!(
                        "type '{}' has no field '{}'",
                        type_name, field
                    )),
                    span,
                ))
            }
            _ => Err(RuntimeDiagnostic::new(
                RuntimeError::TypeError(format!(
                    "cannot access field on {}",
                    obj.type_name()
                )),
                span
            )),
        }
    }

    /// `obj[idx]`, once both are evaluated.
    fn read_index(&mut self, obj: Value, idx: Value, span: rask_ast::Span) -> Result<Value, RuntimeDiagnostic> {
        let idx = narrow_position(&obj, idx).map_err(|e| RuntimeDiagnostic::new(e, span))?;
        // `p[i]` is `*p.add(i)`.
        if let (Value::RawPtr(p), Value::Int(i, _)) = (&obj, &idx) {
            return p.stepped(*i as i64).read().map_err(|e| RuntimeDiagnostic::new(e, span));
        }
        match (&obj, &idx) {
            (Value::Vec(v), Value::Int(i, _)) => {
                let vec = v.lock().unwrap();
                let idx = *i as usize;
                match vec.get(idx).cloned() {
                    Some(val) => Ok(val),
                    None => Err(RuntimeDiagnostic::new(
                        RuntimeError::Panic(format!(
                            "index out of bounds: index is {} but length is {}",
                            i, vec.len()
                        )),
                        span,
                    )),
                }
            }
            // `[]` on a string means bytes in both forms
            // (std.strings/U1b): a range slices, a scalar index reads
            // one byte. It used to yield the character at index `i`,
            // scanning from byte zero, so the same bracket counted two
            // different units. Indexing panics out of range; `byte_at`
            // is the probe.
            (Value::String(s), Value::Int(i, _)) => {
                let str_val = s.lock().unwrap();
                match usize::try_from(*i).ok().and_then(|n| str_val.as_bytes().get(n)) {
                    Some(&b) => Ok(Value::Int(b as i64, crate::value::IntKind::U8)),
                    None => Err(RuntimeDiagnostic::new(
                        RuntimeError::Panic(format!(
                            "index out of bounds: index is {} but length is {} bytes",
                            i,
                            str_val.len()
                        )),
                        span,
                    )),
                }
            }
            // `b[i]` (std.bytes/BY4), with the message a string's has.
            (Value::Bytes(b), Value::Int(i, _)) => {
                match usize::try_from(*i).ok().and_then(|n| b.get(n)) {
                    Some(&x) => Ok(Value::Int(x as i64, crate::value::IntKind::U8)),
                    None => Err(RuntimeDiagnostic::new(
                        RuntimeError::Panic(format!(
                            "index out of bounds: index is {} but length is {} bytes",
                            i,
                            b.len()
                        )),
                        span,
                    )),
                }
            }
            // Byte offsets (std.strings/U1, S5). Out of range clamps;
            // an offset inside a character panics, because the result
            // would be a `string` that isn't valid UTF-8. Both have to
            // match `rask_string_substr` — an empty range used to reach
            // Rust's slicing and abort the process with a Rust panic
            // instead of a Rask one.
            (Value::String(s), idx_range) if crate::interp::as_range(idx_range).is_some() => {
                let (start, end, inclusive, _, _, bounded) =
                    crate::interp::as_range(idx_range).unwrap();
                let (start, end, inclusive) =
                    (&start, &if bounded { end } else { i64::MAX }, &inclusive);
                let str_val = s.lock().unwrap();
                let len = str_val.len() as i64;
                let start_idx = (*start).max(0).min(len) as usize;
                let end_idx = if *end == i64::MAX {
                    str_val.len()
                } else {
                    let e = if *inclusive { *end + 1 } else { *end };
                    e.max(0).min(len) as usize
                };
                if start_idx >= end_idx {
                    return Ok(Value::String(Arc::new(Mutex::new(String::new()))));
                }
                let Some(slice) = str_val.get(start_idx..end_idx) else {
                    return Err(RuntimeDiagnostic::new(
                        RuntimeError::Panic(format!(
                            "s[{start_idx}..{end_idx}] cuts a character in half - \
                             these are byte offsets, and one of them lands inside \
                             a multi-byte character. `char_indices()` gives offsets \
                             that don't."
                        )),
                        span,
                    ));
                };
                Ok(Value::String(Arc::new(Mutex::new(slice.to_string()))))
            }
            (Value::Map(m), _) => {
                let found = self
                    .map_get(m, idx.clone())
                    .map_err(|e| RuntimeDiagnostic::new(e, span))?;
                found.ok_or_else(|| {
                    RuntimeDiagnostic::new(
                        RuntimeError::Panic("key not found in map".to_string()),
                        span,
                    )
                })
            }
            _ => Err(RuntimeDiagnostic::new(
                RuntimeError::TypeError(format!(
                    "cannot index {} with {}",
                    obj.type_name(),
                    idx.type_name()
                )),
                span
            )),
        }
    }

    pub(crate) fn eval_expr(&mut self, expr: &Expr) -> Result<Value, RuntimeDiagnostic> {
        let result = self.eval_expr_steps(expr);
        // ctrl.ensure/C1: this expression consumed what an ensure names, so
        // that ensure doesn't run. A panic still counts: the value was handed
        // over before it unwound. A `try`, `return` or `break` that left
        // from inside, an argument's say, left before the hand-over.
        let left_early = matches!(
            &result,
            Err(d) if matches!(
                d.error,
                RuntimeError::TryError(_) | RuntimeError::Return(_)
                    | RuntimeError::Break(..) | RuntimeError::Continue(_)
            )
        );
        if !left_early {
            if let Some(ensures) = self.ensure_cancels.get(&expr.id) {
                self.cancelled_ensures.extend(ensures.iter().copied());
            }
        }
        result
    }

    fn eval_expr_steps(&mut self, expr: &Expr) -> Result<Value, RuntimeDiagnostic> {
        // ER16a: this is the chain step an enclosing `try` attached to. Evaluate
        // it, then propagate here — the rest of the chain works on the payload,
        // which is what `(try read_file(p)).len()` means.
        if let Some((try_id, step)) = self.pending_try_step {
            if step == expr.id {
                self.pending_try_step = None;
                let val = self.eval_expr_inner(expr)?;
                return self.apply_try(try_id, expr.span, val);
            }
        }
        let val = self.eval_expr_inner(expr)?;
        Ok(self.rewrap_newtype_result(expr, val))
    }

    /// A method a nominal newtype inherits runs on the value underneath
    /// (type.aliases/T12), so what comes back is that value's type: `a.add(b)`
    /// on two `Money`s answered a bare `i64`, and `.value` on it failed. The
    /// checker typed the call as `Money`, so it is wrapped back here. A method
    /// whose answer isn't the newtype (`hash`, `eq`) is left alone. In a
    /// generic body the checker's type is `T`, which this instance binds.
    fn rewrap_newtype_result(&self, expr: &Expr, val: Value) -> Value {
        if !matches!(expr.kind, ExprKind::MethodCall { .. }) {
            return val;
        }
        let Some(ty) = self.node_types.get(&expr.id) else { return val };
        let ty = match self.generic_frames.last().and_then(|f| f.as_deref()) {
            Some(frame) => rask_check::substitute_type(ty, frame),
            None => ty.clone(),
        };
        self.wrap_as_newtype(&ty, val)
    }

    /// `Atomic<T>.default()`: the cell holds `T`'s zero, read off the
    /// checker's type for the call. Building a bare integer 0 for every
    /// payload made `Atomic<bool>.default().load()` print `0` (#2001).
    fn atomic_default(&self, call: rask_ast::NodeId) -> Result<Value, RuntimeError> {
        use rask_types::{GenericArg, Type};
        let payload = match self.node_types.get(&call) {
            Some(Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. }) => match args.first() {
                Some(GenericArg::Type(t)) => Some((**t).clone()),
                _ => None,
            },
            _ => None,
        };
        let payload = payload.map(|t| match self.generic_frames.last().and_then(|f| f.as_deref()) {
            Some(frame) => rask_check::substitute_type(&t, frame),
            None => t,
        });
        let zero = payload.as_ref().and_then(|t| self.zero_of(t)).ok_or_else(|| {
            RuntimeError::Panic(format!(
                "`Atomic.default()` has no zero for {}; use `Atomic.new`",
                payload.map_or("this payload".to_string(), |t| format!("`{t}`")),
            ))
        })?;
        Ok(Value::Atomic(std::sync::Arc::new(std::sync::Mutex::new(zero))))
    }

    /// The all-zero value of a primitive or a newtype over one: 0, `false`,
    /// `'\0'`, a null pointer. `None` for anything else.
    fn zero_of(&self, ty: &rask_types::Type) -> Option<Value> {
        use rask_types::Type;
        Some(match ty {
            Type::Bool => Value::Bool(false),
            Type::Char => Value::Char('\0'),
            Type::I128 => Value::Int128(0),
            Type::U128 => Value::Uint128(0),
            Type::F32 | Type::F64 => Value::Float(0.0, crate::value::FloatKind::from_type(ty)),
            Type::RawPtr(_) => Value::RawPtr(crate::ptr::RawPtr::null()),
            Type::Named(id) => match self.types.get(*id) {
                Some(rask_types::TypeDef::NominalAlias { underlying, .. }) => {
                    let inner = self.zero_of(underlying)?;
                    return Some(self.wrap_as_newtype(ty, inner));
                }
                _ => return None,
            },
            Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Isize
            | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::Usize => {
                Value::Int(0, crate::value::IntKind::from_type(ty, self.types.target()))
            }
            _ => return None,
        })
    }

    /// `val` as a value of `ty`, adding each newtype layer it lacks: an `i64`
    /// answered for `Outer` over `Inner` over `i64` becomes `Outer(Inner(n))`.
    fn wrap_as_newtype(&self, ty: &rask_types::Type, val: Value) -> Value {
        let rask_types::Type::Named(id) = ty else { return val };
        let Some(rask_types::TypeDef::NominalAlias { name, underlying, .. }) = self.types.get(*id) else { return val };
        if matches!(&val, Value::Nominal { type_name, .. } if type_name == name) {
            return val;
        }
        let inner = self.wrap_as_newtype(underlying, val);
        Value::Nominal { type_name: name.clone(), inner: Box::new(inner) }
    }

    /// ER16/ER16a: hand back the payload, or leave through the other branch.
    /// `try_id` is the `try` node; its `error_wraps` entry decides whether the
    /// error leaves wearing the caller's boundary enum (ER31a).
    pub(crate) fn apply_try(
        &mut self,
        try_id: rask_ast::NodeId,
        span: rask_ast::Span,
        val: Value,
    ) -> Result<Value, RuntimeDiagnostic> {
        match &val {
            Value::Enum { variant, fields, .. } => match variant.as_str() {
                "Ok" | "Some" => Ok(fields.first().cloned().unwrap_or(Value::Unit)),
                "Err" | "None" => {
                    let origin = self.origin_string(span);
                    if let Some(wrap) = self.error_wraps.get(&try_id).cloned() {
                        // ER31a: the caller declared a boundary enum, so the
                        // error leaves wearing it.
                        let inner = fields.first().cloned().unwrap_or(Value::Unit);
                        let wrapped = set_result_origin(
                            Value::err(self.wrap_propagated_error(&wrap, inner)),
                            &origin,
                        );
                        Err(RuntimeDiagnostic::new(RuntimeError::TryError(wrapped), span))
                    } else {
                        let propagated = set_result_origin(val, &origin);
                        Err(RuntimeDiagnostic::new(RuntimeError::TryError(propagated), span))
                    }
                }
                _ => Err(RuntimeDiagnostic::new(
                    RuntimeError::TypeError(format!(
                        "`try` requires an Ok/Some or Err/None variant, got {}",
                        variant
                    )),
                    span,
                )),
            },
            _ => Err(RuntimeDiagnostic::new(
                RuntimeError::TypeError(format!(
                    "`try` requires a result or an optional, got {}",
                    val.type_name()
                )),
                span,
            )),
        }
    }

    /// `io.IoError` as a method receiver, when `method` names one of its
    /// variants — the enum's own name, or `None` if this isn't that shape.
    ///
    /// The head isn't checked against a module list: `import http as h` gives a
    /// name no list knows, and a module the program imported is bound in the
    /// environment like anything else, so "is it a variable?" answers nothing
    /// either. What rules this shape out is the head already owning the middle
    /// name — a value with a field by that name, or an enum with a variant by
    /// it, which is what `Level.Low.label()` is: a method on the *value*
    /// `Level.Low`, not a variant of a type called `Low`.
    fn module_qualified_enum_receiver(&self, object: &Expr, method: &str) -> Option<String> {
        // `import io.IoError as IErr` binds the alias to the type, so
        // `IErr.NotFound("x")` reaches a variant the same way `IErr.BrokenPipe`
        // does, rather than failing as a method on the type (#2299).
        if let ExprKind::Ident(ident) = &object.kind {
            if let Some(Value::Type(ref type_name)) = self.env.get(ident) {
                if let Some(decl) = self.enums.get(type_name) {
                    if decl.variants.iter().any(|v| v.name == method)
                        || rask_ast::decl::GENERATED_ENUM_STATICS.contains(&method)
                    {
                        return Some(type_name.clone());
                    }
                }
            }
        }
        let ExprKind::Field { object: head, field: type_name } = &object.kind else { return None };
        let Some(head_name) = head.name() else { return None };
        if let Some(Value::Struct(ref s)) = self.env.get(head_name) {
            if s.lock().unwrap().fields.contains_key(type_name.as_str()) {
                return None;
            }
        }
        let head_owns_it = self
            .enums
            .get(head_name)
            .is_some_and(|e| e.variants.iter().any(|v| v.name == *type_name));
        if head_owns_it {
            return None;
        }
        let decl = self.enums.get(type_name)?;
        (decl.variants.iter().any(|v| v.name == method)
            || rask_ast::decl::GENERATED_ENUM_STATICS.contains(&method))
        .then(|| type_name.clone())
    }

    fn eval_expr_inner(&mut self, expr: &Expr) -> Result<Value, RuntimeDiagnostic> {
        match &expr.kind {
            ExprKind::Int(..) | ExprKind::Float(..) if self.literal_conversions.contains_key(&expr.id) => {
                self.build_from_literal(expr)
            }
            ExprKind::Int(n, suffix) => {
                use rask_ast::token::IntSuffix;
                use crate::value::IntKind;
                // Kind comes from an explicit suffix, else the checker's
                // inferred type for this literal (defaults to i64). This is
                // where width first attaches to a value (type.overflow).
                // A literal that needed 64 or 128 bits for its magnitude still
                // leaves the type open — the marker says which types it *can't*
                // be. So the checker's answer decides for those too, same as for
                // a literal with no suffix at all (#800).
                let open = matches!(
                    suffix,
                    None | Some(IntSuffix::U64ByMagnitude) | Some(IntSuffix::I128ByMagnitude)
                );
                if open {
                    match self.node_types.get(&expr.id) {
                        Some(rask_types::Type::I128) => return Ok(Value::Int128(*n)),
                        Some(rask_types::Type::U128) => return Ok(Value::Uint128(*n as u128)),
                        // A whole number the checker made a float: `let n = 7`
                        // then `n * 0.5`. Built as an int, `n / 2` was integer
                        // division here and float division on native (#2104).
                        Some(t @ (rask_types::Type::F32 | rask_types::Type::F64)) => {
                            return Ok(Value::Float(*n as f64, FloatKind::from_type(t)))
                        }
                        _ => {}
                    }
                }
                let kind = match suffix {
                    Some(IntSuffix::I128) | Some(IntSuffix::I128ByMagnitude) => {
                        return Ok(Value::Int128(*n))
                    }
                    // Past `i128::MAX` the token holds a bit pattern; reading
                    // it back as `u128` is what recovers the value.
                    Some(IntSuffix::U128) | Some(IntSuffix::U128ByMagnitude) => {
                        return Ok(Value::Uint128(*n as u128))
                    }
                    Some(IntSuffix::I8) => IntKind::I8,
                    Some(IntSuffix::I16) => IntKind::I16,
                    Some(IntSuffix::I32) => IntKind::I32,
                    Some(IntSuffix::I64) => IntKind::I64,
                    Some(IntSuffix::Isize) => IntKind::isize_kind(self.types.target()),
                    Some(IntSuffix::U8) => IntKind::U8,
                    Some(IntSuffix::U16) => IntKind::U16,
                    Some(IntSuffix::U32) => IntKind::U32,
                    Some(IntSuffix::Usize) => IntKind::usize_kind(self.types.target()),
                    Some(IntSuffix::U64) => IntKind::U64,
                    // The marker's own band is the fallback when the checker
                    // left nothing behind.
                    Some(IntSuffix::U64ByMagnitude) => self
                        .node_types
                        .get(&expr.id)
                        .map(|t| IntKind::from_type(t, self.types.target()))
                        .unwrap_or(IntKind::U64),
                    None => self.node_types.get(&expr.id).map(|t| IntKind::from_type(t, self.types.target())).unwrap_or(IntKind::Untyped),
                };
                Ok(Value::Int(*n as i64, kind))
            }
            // Same as the integer literal above: the suffix wins, otherwise
            // take the width the checker inferred. This is where a float's
            // width first attaches to a value.
            ExprKind::Float(n, suffix) => {
                use rask_ast::token::FloatSuffix;
                let kind = match suffix {
                    Some(FloatSuffix::F32) => FloatKind::F32,
                    Some(FloatSuffix::F64) => FloatKind::F64,
                    None => self
                        .node_types
                        .get(&expr.id)
                        .map(FloatKind::from_type)
                        .unwrap_or(FloatKind::Untyped),
                };
                Ok(Value::Float(kind.round(*n), kind))
            }
            // A plain string is literal text. It used to be re-scanned for
            // `{...}` at runtime, which broke escapes: `"\{braces\}"` desugars
            // to the literal `{braces}`, and the re-scan read that back as an
            // interpolation and went looking for a variable (#521).
            ExprKind::String(s) => Ok(Value::String(Arc::new(Mutex::new(s.clone())))),
            ExprKind::Bytes(b) => Ok(Value::Bytes(Arc::new(b.clone()))),

            // Parsed segments, for the paths that skip desugar (the spec test
            // runner). Desugar turns these into a concat chain instead.
            ExprKind::StringInterp(segments) => {
                use rask_ast::expr::StringSegment;
                let mut out = String::new();
                for seg in segments {
                    match seg {
                        StringSegment::Literal(text) => out.push_str(text),
                        StringSegment::Expr(inner, spec) => {
                            let v = self.eval_expr(inner)?;
                            let display = format!("{}", v);
                            match spec {
                                Some(spec) => out.push_str(&self.render_spec(&v, *spec, display)),
                                None => out.push_str(&display),
                            }
                        }
                        // Only a `format` template holds one, and the desugar
                        // always rewrites `format`.
                        StringSegment::Placeholder { span, .. } => {
                            return Err(RuntimeDiagnostic::new(
                                RuntimeError::TypeError("a `format` placeholder outside a `format` call".into()),
                                *span,
                            ));
                        }
                    }
                }
                Ok(Value::String(Arc::new(Mutex::new(out))))
            }
            ExprKind::Char(c) => Ok(Value::Char(*c)),
            ExprKind::Bool(b) => Ok(Value::Bool(*b)),
            // OPT3: `none` is Option::None — a stateless sentinel, cheaply cloned.
            ExprKind::None => Ok(Value::none()),

            ExprKind::Ident(name) | ExprKind::GenericName { name, .. } => {
                // A name the checker resolved to a function is that function,
                // whatever else the spelling is bound to here (a builtin).
                if let Some(key) = self.named_function(expr.id) {
                    return Ok(Value::Function {
                        name: key.to_string(),
                        generics: self.call_generics(expr.id),
                    });
                }
                // A `comptime N` parameter: the length this call bound it to.
                // It shadows a module const of the same name, not a local.
                if let Some(rask_types::Type::Len(n)) =
                    self.generic_frames.last().and_then(|f| f.as_deref()).and_then(|f| f.get(name))
                {
                    if self.env.slot_of(name).is_none() || self.env.is_module_level(name) {
                        let kind = crate::value::IntKind::from_type(&rask_types::Type::Usize, self.types.target());
                        return Ok(Value::Int(*n as i64, kind));
                    }
                }
                if let Some(val) = self.env.get(name) {
                    // Handed to a new owner: the old name holds nothing once
                    // the hand-over happens, so only the new owner keeps it
                    // alive (#2037).
                    if self.moving_reads.contains(&expr.id) {
                        if let Some(slot) = self.env.slot_of(name) {
                            self.pending_moves.push(slot.clone());
                        }
                    }
                    return Ok(val);
                }
                if self.functions.contains_key(name) {
                    // Named as a value, a generic function carries the types
                    // the checker gave this use; in call position the call
                    // carries them instead, and this finds nothing.
                    return Ok(Value::Function {
                        name: name.clone(),
                        generics: self.call_generics(expr.id),
                    });
                }
                let base_name = name.as_str();
                let has_type_args = !expr.written_type_args().is_empty();

                if TypeConstructorKind::from_name(base_name).is_some() || base_name == "f32x8" {
                    return Ok(Value::for_type_name(base_name));
                }
                // User-defined struct types (e.g., Box, Pair)
                if self.struct_decls.contains_key(base_name) {
                    return Ok(Value::Type(base_name.to_string()));
                }
                // `Holder<i64>.Full(4)`. Only when arguments were actually
                // written: a bare enum name is intercepted before it gets here,
                // and answering for it too would change what `Holder` alone
                // means. The arguments have already done their work in the
                // checker (#782).
                if has_type_args && self.enums.contains_key(base_name) {
                    return Ok(Value::Type(base_name.to_string()));
                }
                // `make<i32>(2)`: the checker bound the written arguments at the
                // call, and the call hands them to the body (#712).
                if has_type_args && self.functions.contains_key(base_name) {
                    return Ok(Value::Function {
                        name: base_name.to_string(),
                        generics: self.call_generics(expr.id),
                    });
                }
                // Prelude free functions from stdlib/async.rk. These are usable
                // unqualified inside `using Multitasking`, without an import.
                if let Some(kind) = super::register::prelude_builtin(base_name) {
                    return Ok(Value::Builtin(kind));
                }
                Err(RuntimeDiagnostic::new(RuntimeError::UndefinedVariable(name.clone()), expr.span))
            }

            ExprKind::Call { func, args } => {
                // PP4: a C macro, computed here the way C would.
                if let Some(call) = self.c_macro_calls.get(&expr.id).cloned() {
                    let mut vals = Vec::with_capacity(args.len());
                    for a in args {
                        vals.push(self.eval_expr(&a.expr)?);
                    }
                    return self.c_macro_value(&call, vals).map_err(|e| RuntimeDiagnostic::new(e, expr.span));
                }
                // mem.unsafe: the checker gave the call its target type.
                if func.name() == Some("transmute") && args.len() == 1 {
                    let arg = &args[0].expr;
                    let value = self.eval_expr(arg)?;
                    let (Some(from), Some(to)) = (self.node_types.get(&arg.id), self.node_types.get(&expr.id)) else {
                        return Err(RuntimeDiagnostic::new(
                            RuntimeError::TypeError("transmute: the checker left no types for this call".to_string()),
                            expr.span,
                        ));
                    };
                    return self.transmute(&value, from, to).map_err(|e| RuntimeDiagnostic::new(e, expr.span));
                }
                if let ExprKind::OptionalField { object, field } = &func.kind {
                    let obj_val = self.eval_expr(object)?;
                    let arg_vals: Vec<Value> = args
                        .iter()
                        .map(|a| self.eval_expr(&a.expr))
                        .collect::<Result<_, _>>()?;

                    if let Value::Enum {
                        name,
                        variant,
                        fields,
                        ..
                    } = &obj_val
                    {
                        if name == "Result" {
                            match variant.as_str() {
                                "Ok" => {
                                    let inner = fields.first().cloned().unwrap_or(Value::Unit);
                                    let generics = self.call_generics(expr.id);
                                    return self.call_method(inner, field, arg_vals, generics)
                                        .map_err(|e| RuntimeDiagnostic::new(e, expr.span));
                                }
                                "Err" => {
                                    return Err(RuntimeDiagnostic::new(RuntimeError::TryError(obj_val), expr.span));
                                }
                                _ => {}
                            }
                        } else if name == "Option" {
                            match variant.as_str() {
                                "Some" => {
                                    let inner = fields.first().cloned().unwrap_or(Value::Unit);
                                    let generics = self.call_generics(expr.id);
                                    let result = self.call_method(inner, field, arg_vals, generics)
                                        .map_err(|e| RuntimeDiagnostic::new(e, expr.span))?;
                                    return Ok(Value::some(result));
                                }
                                "None" => {
                                    return Ok(Value::none());
                                }
                                _ => {}
                            }
                        }
                    }

                    let outer = self.failed_call_span.take();
                    let generics = self.call_generics(expr.id);
                    let result = self.call_method(obj_val, field, arg_vals, generics);
                    let inner = self.failed_call_span.take();
                    self.failed_call_span = outer;
                    return result
                        .map_err(|e| RuntimeDiagnostic::new(e, inner.unwrap_or(expr.span)));
                }

                // A bare name in call position is a function, not a variable —
                // report it as one so the help points at the right thing.
                let func_val = self.eval_expr(func).map_err(|diag| {
                    match (&diag.error, &func.kind) {
                        (RuntimeError::UndefinedVariable(n), ExprKind::Ident(_)) => {
                            RuntimeDiagnostic::new(
                                RuntimeError::UndefinedFunction(n.clone()),
                                diag.span,
                            )
                        }
                        _ => diag,
                    }
                })?;
                let (arg_vals, places) = self.eval_call_args(args)?;
                // What the callee's type parameters stand for here, written
                // (`count<Plain>()`, #968) or inferred: the checker recorded
                // both under this call.
                let generics = self.call_generics(expr.id);
                // `name_of<T>()` after `import reflect.name_of`:
                // `reflect.name_of<T>()` (#2268).
                if let Value::ModuleFunction { module: ModuleKind::Reflect, function } = &func_val {
                    let mut written = func.written_type_args().iter().map(|t| self.resolve_type_param(t));
                    let Some(first_type) = written.next() else {
                        return Err(RuntimeDiagnostic::new(
                            RuntimeError::TypeError(format!(
                                "{function} needs the type it's asking about: write `{function}<T>()`"
                            )),
                            expr.span,
                        ));
                    };
                    let rest: Vec<TypeExpr> = written.collect();
                    return self
                        .call_reflect_method(function, &first_type, &rest, arg_vals)
                        .map_err(|e| RuntimeDiagnostic::new(e, expr.span));
                }
                // `decode<T>(text)` after `import json.decode`: `json.decode<T>`.
                if let Value::ModuleFunction { module: ModuleKind::Json, function } = &func_val {
                    if function == "decode" {
                        let target = match self.json_decode_target(expr.id) {
                            Some(t) => t,
                            None => {
                                let written = func.written_type_args().first().ok_or_else(|| {
                                    RuntimeDiagnostic::new(
                                        RuntimeError::TypeError("decode needs the target type: decode<T>(text)".to_string()),
                                        expr.span,
                                    )
                                })?;
                                let written = self.resolve_type_param(written);
                                rask_check::resolve_type_expr(&written, &self.types).map_err(|e| {
                                    RuntimeDiagnostic::new(RuntimeError::TypeError(e.to_string()), expr.span)
                                })?
                            }
                        };
                        return self.json_decode(&target, arg_vals).map_err(|e| RuntimeDiagnostic::new(e, expr.span));
                    }
                }
                if let Value::Closure { .. } = &func_val {
                    // Each argument takes the layers its parameter's type
                    // has beyond its own: `f(a)` with `a: i64? = none` hands a
                    // `func(i64??)` a present inner `none`, not the outer one
                    // (type.optionals/OPT31, #2063).
                    let arg_vals = match self.node_types.get(&func.id).cloned() {
                        Some(rask_types::Type::Fn { params, .. }) => arg_vals
                            .into_iter()
                            .enumerate()
                            .map(|(i, v)| {
                                let want = params.get(i).and_then(|p| self.option_layers(&p.ty));
                                match (want, places.depths.get(i).copied().flatten()) {
                                    (Some(want), Some(have)) => (have..want).fold(v, |v, _| Value::some(v)),
                                    _ => v,
                                }
                            })
                            .collect(),
                        _ => arg_vals,
                    };
                    // A panic inside the body is reported on its own line,
                    // as a named function's is.
                    let outer = self.failed_call_span.take();
                    let result = self.call_closure(func_val, arg_vals, places.slots);
                    let inner = self.failed_call_span.take();
                    self.failed_call_span = outer;
                    return result.map_err(|e| RuntimeDiagnostic::new(e, inner.unwrap_or(expr.span)));
                }
                // `Sh.Opt([1], 3)`: each payload takes the optional layers
                // its declared type has beyond the argument's own.
                let arg_vals = match &func_val {
                    Value::EnumConstructor { enum_name, variant_index, .. } => {
                        self.wrap_variant_payload(enum_name, *variant_index, arg_vals, &places.depths, expr.id)
                    }
                    _ => arg_vals,
                };
                if let Value::Function { name, .. } = &func_val {
                    if let Some(decl) = self.functions.get(name) {
                        let callee = decl.name.clone();
                        self.lend_places(&callee, places);
                    }
                }
                // The callee's own line when it has one — a panic several
                // frames down belongs where it happened, not at the outermost
                // call (#1110).
                let result = self.call_value_spanned(func_val, arg_vals, generics);
                self.lent_args = None;
                result.map_err(|(e, at)| RuntimeDiagnostic::new(e, at.unwrap_or(expr.span)))
            }

            ExprKind::MethodCall {
                object,
                method,
                type_args,
                args,
            } => {
                // `io.IoError.NotFound("x")` — a payload-carrying variant
                // reached through the module that exports its enum, which is
                // the spelling IM1 asks for. Everything below reads the enum's
                // name off an `Ident`, so a qualified receiver never matched
                // and the call failed with "type IoError has no method
                // 'NotFound'" (#1108). Rewritten to the bare name here, once,
                // rather than in each of the branches that key off it.
                let rewritten;
                let object = match self.module_qualified_enum_receiver(object, method) {
                    Some(bare) => {
                        rewritten = Expr {
                            id: object.id,
                            span: object.span,
                            kind: ExprKind::Ident(bare),
                        };
                        &rewritten
                    }
                    None => object,
                };
                // GF7: `T.zero()` on a type parameter is the same call on the
                // type the running body was instantiated with.
                let instantiated;
                let object = match self.type_param_receiver(object) {
                    Some(concrete) => {
                        instantiated = concrete;
                        &instantiated
                    }
                    None => object,
                };
                // A newtype's inherited static method is its underlying
                // type's, through as many newtype layers as it takes.
                let mut underlying = None;
                while let Some(next) = self.newtype_static_receiver(underlying.as_ref().unwrap_or(object), method) {
                    underlying = Some(next);
                }
                let object = underlying.as_ref().unwrap_or(object);
                if let Some(ident) = object.name() {
                    // A transparent `type alias` is the same type under another
                    // spelling, and everything below keys off the spelling. One
                    // rewrite here reaches every branch — the enum table, the
                    // stdlib namespaces, `extend` methods — rather than each of
                    // them learning about aliases (#998).
                    let name = &self.resolve_transparent_alias(ident);
                    if let Some(enum_decl) = self.enums.get(name).cloned() {
                        // .variants() — return Vec of all fieldless variant values
                        if method == "variants" {
                            let has_payload = enum_decl.variants.iter().any(|v| !v.fields.is_empty());
                            if has_payload {
                                return Err(RuntimeDiagnostic::new(
                                    RuntimeError::TypeError(format!(
                                        "variants() requires fieldless enum, but `{}` has variants with fields",
                                        name
                                    )),
                                    expr.span
                                ));
                            }
                            let values: Vec<Value> = enum_decl.variants.iter().enumerate().map(|(idx, v)| {
                                Value::Enum {
                                    name: name.clone(),
                                    variant: v.name.clone(),
                                    fields: vec![],
                                    variant_index: idx as u32, origin: None,
                                }
                            }).collect();
                            return Ok(Value::vec(values));
                        }

                        // E18: from_value(n) — construct enum from integer discriminant
                        if method == "from_value" {
                            let has_payload = enum_decl.variants.iter().any(|v| !v.fields.is_empty());
                            if has_payload {
                                return Err(RuntimeDiagnostic::new(
                                    RuntimeError::TypeError(format!(
                                        "from_value() requires fieldless enum, but `{}` has variants with fields",
                                        name
                                    )),
                                    expr.span
                                ));
                            }
                            let arg_vals: Vec<Value> = args
                                .iter()
                                .map(|a| self.eval_expr(&a.expr))
                                .collect::<Result<_, _>>()?;
                            let target_val = match arg_vals.first() {
                                Some(Value::Int(n, _)) => *n,
                                _ => return Err(RuntimeDiagnostic::new(
                                    RuntimeError::TypeError("from_value() expects an integer argument".to_string()),
                                    expr.span
                                )),
                            };
                            for (idx, v) in enum_decl.variants.iter().enumerate() {
                                let disc = v.discriminant.unwrap_or(idx as i128);
                                if disc == target_val as i128 {
                                    return Ok(Value::some(Value::Enum {
                                            name: name.clone(),
                                            variant: v.name.clone(),
                                            fields: vec![],
                                            variant_index: idx as u32,
                                            origin: None,
                                        }));
                                }
                            }
                            return Ok(Value::none());
                        }

                        if let Some((vidx, variant)) = enum_decl.variants.iter().enumerate().find(|(_, v)| &v.name == method)
                        {
                            let field_count = variant.fields.len();
                            let arg_vals: Vec<Value> = args
                                .iter()
                                .map(|a| self.eval_expr(&a.expr))
                                .collect::<Result<_, _>>()?;
                            if arg_vals.len() != field_count {
                                return Err(RuntimeDiagnostic::new(
                                    RuntimeError::ArityMismatch {
                                        expected: field_count,
                                        got: arg_vals.len(),
                                    },
                                    expr.span
                                ));
                            }
                            // `Ev.One(big)` into a `One(Big?)` payload: the
                            // argument takes the optional layers its declared
                            // type has beyond its own, as a named payload does.
                            let depths: Vec<_> = args.iter().map(|a| self.static_option_depth(&a.expr)).collect();
                            let fields = self.wrap_variant_payload(name, vidx as u32, arg_vals, &depths, expr.id);
                            return Ok(Value::Enum {
                                name: name.clone(),
                                variant: method.clone(),
                                fields,
                                variant_index: vidx as u32, origin: None,
                            });
                        }
                    }

                    // One method, not the type's whole table: `Vec.new()` copied
                    // every `Vec` method on each call.
                    if let Some(method_fn) = self.methods.get(name).and_then(|m| m.get(method)).cloned() {
                        // Skip a declaration whose body lives in the
                        // backend (e.g. `@native` fs.write_bytes): it falls
                        // through to the built-in module dispatch.
                        let has_body = !method_fn.body_lives_elsewhere();
                        let is_static = method_fn
                            .params
                            .first()
                            .map(|p| p.name != "self")
                            .unwrap_or(true);
                        // A stdlib module goes through module dispatch below,
                        // which falls back to this same Rask body when it has
                        // no implementation of its own. Jumping the queue here
                        // took the Rask body even when the Rust one was the
                        // only runnable version: `fs.read_text` is `extern "C"`
                        // calls through raw pointers (#696), which a tree
                        // walker can't execute, so it started failing with
                        // `undefined function fopen` and took grep_clone and
                        // markdown_renderer with it.
                        let is_module = ModuleKind::from_name(name).is_some();
                        if is_static && has_body && !is_module {
                            let (arg_vals, places) = self.eval_call_args(args)?;
                            let generics = self.static_call_generics(expr.id, object, method);
                            let callee = method_fn.name.clone();
                            self.lend_places(&callee, places);
                            let result = self.call_function(&method_fn, arg_vals, generics);
                            self.lent_args = None;
                            return result;
                        }
                    }
                }

                // A transparent alias over a stdlib type reaches its statics
                // through the environment rather than the tables above —
                // `Duration.from_millis` is a value in scope, `Zwibble` is not.
                // Look up what the alias names (#998).
                //
                // A receiver that is a place is kept as one: a `mutate self`
                // method binds `self` to it, the way a `mutate` argument binds.
                let aliased = match &object.kind {
                    ExprKind::Ident(ident) => {
                        let target = self.resolve_transparent_alias(ident);
                        (target != *ident).then(|| self.env.get(&target)).flatten()
                    }
                    _ => None,
                };
                let (receiver, receiver_place) = match aliased {
                    Some(v) => (v, None),
                    None => match &object.kind {
                        // A `take self` receiver goes to the method the way a
                        // `take` argument does: the name is emptied with the
                        // arguments' moves, so the method holds the last copy.
                        ExprKind::Ident(_) if self.moving_reads.contains(&object.id) => {
                            (self.eval_expr(object)?, None)
                        }
                        ExprKind::Ident(_) | ExprKind::Field { .. } | ExprKind::Index { .. } => {
                            match self.locate(object)? {
                                Located::Place(cell) => (cell.get().unwrap_or(Value::Unit), Some(cell)),
                                Located::Value(v) => (v, None),
                            }
                        }
                        _ => (self.eval_expr(object)?, None),
                    },
                };
                let (mut arg_vals, arg_places) = self.eval_call_args(args)?;

                if method == "default"
                    && matches!(receiver, Value::TypeConstructor(crate::value::TypeConstructorKind::Atomic))
                {
                    return self.atomic_default(expr.id).map_err(|e| RuntimeDiagnostic::new(e, expr.span));
                }

                // A stdlib parameter declared as one of its type's own
                // parameters (`take value: T` of `Vec.push`, of `Shared.new`)
                // takes the type argument, so the value widens to it the way a
                // declared parameter of a user function does: `v.push(1)` on a
                // `Vec<i32?>` stores `Some(1)`, and `Shared<Big?>.new(b)` holds
                // `Some(b)`. Builtin methods take their arguments untyped, so
                // nothing else does this. A constructor's type arguments are on
                // the call; a method's on its receiver.
                let declared_at = match &receiver {
                    Value::Vec(_) => Some(("Vec", object.id)),
                    Value::Map(_) => Some(("Map", object.id)),
                    Value::TypeConstructor(kind) => Some((kind.name(), expr.id)),
                    _ => None,
                };
                if let Some(meta) = declared_at
                    .and_then(|(ty, _)| rask_stdlib::mir_metadata::lookup(&format!("{ty}_{method}")))
                {
                    let typed_at = declared_at.map(|(_, at)| at).unwrap_or(expr.id);
                    for (i, p) in meta.slot_params() {
                        let Some(slot) = arg_vals.get_mut(i) else { continue };
                        if let Some(want) = self.container_elem_option_depth(typed_at, p) {
                            // The argument's type says how many layers it
                            // brings: `push(none)` into a `Vec<i64??>` is the
                            // outer `none`, not an absent inner value (#2044).
                            let have = arg_places
                                .depths
                                .get(i)
                                .copied()
                                .flatten()
                                .unwrap_or_else(|| super::call::option_depth(slot));
                            for _ in have..want {
                                *slot = Value::some(slot.clone());
                            }
                        }
                    }
                }

                // `p.cast<U>()` — natively the next read through it takes
                // `U`'s width. The target is the checker's type for the call,
                // which covers `let q: *u8 = p.cast()` as well (#1012).
                if method == "cast" && arg_vals.is_empty() {
                    if let Value::RawPtr(p) = &receiver {
                        let pointee = |id: rask_ast::NodeId| match self.node_types.get(&id) {
                            Some(rask_types::Type::RawPtr(inner)) => {
                                Some(crate::value::IntKind::from_type(inner, self.types.target()))
                                    .filter(|k| *k != crate::value::IntKind::Untyped)
                            }
                            _ => None,
                        };
                        return p
                            .cast_to(pointee(object.id), pointee(expr.id))
                            .map(Value::RawPtr)
                            .map_err(|e| RuntimeDiagnostic::new(e, expr.span));
                    }
                }

                // `let a: u8 = "300".parse()` names its target through
                // inference rather than a turbofish, and without the name here
                // `parse` fell back to the 64-bit parse and kept 300 in a u8
                // (#919). The checker's type for the call node is the same
                // answer the turbofish would have given.
                if type_args.is_none()
                    && method == "parse"
                    && matches!(&receiver, Value::String(_))
                {
                    if let Some(name) = self.parse_target_from_node(expr.id) {
                        arg_vals.insert(0, Value::String(Arc::new(Mutex::new(name.to_string()))));
                    }
                }

                // The methods whose answer depends on a written type argument
                // (`json.decode<T>`, `reflect.fields<T>`, `s.parse<f64>()`).
                // Inside a generic body the written type names a parameter;
                // what this call bound it to is what they get (#699).
                if let Some(first_type) = type_args
                    .as_ref()
                    .and_then(|ta| ta.first())
                    .map(|t| self.resolve_type_param(t))
                {
                    match &receiver {
                        Value::Module(ModuleKind::Json) if method == "decode" => {
                            let target = match self.json_decode_target(expr.id) {
                                Some(t) => t,
                                None => rask_check::resolve_type_expr(&first_type, &self.types).map_err(|e| {
                                    RuntimeDiagnostic::new(RuntimeError::TypeError(e.to_string()), expr.span)
                                })?,
                            };
                            return self
                                .json_decode(&target, arg_vals)
                                .map_err(|e| RuntimeDiagnostic::new(e, expr.span));
                        }
                        Value::Module(ModuleKind::Reflect) => {
                            // `implements<T, I>` names two.
                            let rest: Vec<TypeExpr> = type_args
                                .iter()
                                .flatten()
                                .skip(1)
                                .map(|t| self.resolve_type_param(t))
                                .collect();
                            return self
                                .call_reflect_method(method, &first_type, &rest, arg_vals)
                                .map_err(|e| RuntimeDiagnostic::new(e, expr.span));
                        }
                        // `"3.5".parse<f64>()` — without the target, parse has
                        // nothing to go on and read every string as an integer,
                        // so parsing a float reported an error (#480).
                        Value::String(_) if method == "parse" => {
                            if let Some(target) = first_type.bare_name() {
                                arg_vals.insert(0, Value::String(Arc::new(Mutex::new(target.to_string()))));
                            }
                        }
                        _ => {}
                    }
                }

                // AN6: `field.has<A>()` on a reflect FieldInfo answers from
                // the field's raw attachments (hidden `__attrs`), matched by
                // annotation name. Mirrors the native lowering's constant.
                if let Value::Struct(s) = &receiver {
                    let is_field_info = s.lock().unwrap().name == "FieldInfo";
                    if is_field_info && matches!(method.as_str(), "has" | "get") {
                        if let Some(annotation) = type_args
                            .as_ref()
                            .and_then(|ta| ta.first())
                            .and_then(|t| self.resolve_type_param(t).bare_name().map(str::to_string))
                        {
                            let attrs = self.field_info_attrs(s);
                            let found = attrs.iter().find(|a| a.is(&annotation));
                            if method == "has" {
                                return Ok(Value::Bool(found.is_some()));
                            }
                            // AN6/AN8: `get<A>()` exists only to be
                            // field-projected. The record is built here so the
                            // projection reads it; nothing may bind it, and
                            // that part is the checker's to enforce.
                            let Some(attr) = found else {
                                return Err(RuntimeDiagnostic::new(
                                    RuntimeError::Generic(format!(
                                        "`{}` has no `@{}` to read — guard the read with `comptime if field.has<{}>()`",
                                        field_info_name(s), annotation, annotation
                                    )),
                                    expr.span,
                                ));
                            };
                            return Ok(self.annotation_record(&annotation, &attr.clone()));
                        }
                    }
                }

                // `param.is<T>()` on a reflect ParamInfo: the parameter's
                // checked type against T, as native folds it.
                if let Value::Struct(s) = &receiver {
                    let param_ty = {
                        let guard = s.lock().unwrap();
                        match (guard.name.as_str(), guard.fields.get("__type")) {
                            ("ParamInfo", Some(Value::ReflectedType(t))) => Some(t.clone()),
                            _ => None,
                        }
                    };
                    if let (Some(param_ty), true) = (param_ty, method == "is") {
                        let Some(candidate) = type_args.as_ref().and_then(|ta| ta.first()) else {
                            return Err(RuntimeDiagnostic::new(
                                RuntimeError::TypeError(
                                    "`param.is<T>()` needs the type it's asking about".into(),
                                ),
                                expr.span,
                            ));
                        };
                        let candidate = self.resolve_type_param(candidate);
                        return Ok(Value::Bool(rask_check::reflect::param_is(
                            &self.types,
                            &param_ty,
                            &candidate,
                        )));
                    }
                }

                if let Value::Type(type_name) = &receiver {
                    return self.call_type_method(type_name, method, arg_vals)
                        .map_err(|e| RuntimeDiagnostic::new(e, expr.span));
                }

                // A package's own declarations are reached through names the
                // compiler already qualified; what's left is the stdlib's.
                if let Value::Package(pkg_name) = &receiver {
                    // A bodiless `@native` declaration in the stdlib: answered
                    // by symbol, the way native codegen's dispatch table does.
                    if let Some(symbol) = Self::stdlib_native_symbol(pkg_name, method) {
                        if let Some(result) = self.call_native_symbol(&symbol, &arg_vals) {
                            return result.map_err(|e| RuntimeDiagnostic::new(e, expr.span));
                        }
                    }
                    // A stdlib module's own call from inside one of its bodies,
                    // run against a program that imported names from the
                    // module but never the module: `fs.create_file`'s
                    // `fs.create_handle(path)` reached here as a package and
                    // failed as an undefined variable (#1602). The module's
                    // seams are answered by its module dispatch.
                    if let Some(kind) = ModuleKind::from_name(pkg_name) {
                        return self
                            .call_module_method(&kind, method, arg_vals)
                            .map_err(|e| RuntimeDiagnostic::new(e, expr.span));
                    }
                    return Err(RuntimeDiagnostic::new(
                        RuntimeError::UndefinedVariable(method.clone()),
                        expr.span,
                    ));
                }

                // Width-aware integer overflow (type.overflow OV1–OV4, SH1).
                // The width comes from the operand values' IntKind, so this is
                // correct even in generic code. i128/u128 are checked in their
                // own method impls.
                if let Some(result) =
                    self.try_checked_int_arith(&receiver, method, &arg_vals)
                {
                    return result.map_err(|e| RuntimeDiagnostic::new(e, expr.span));
                }

                // `parse` picks its runtime by target type. An explicit
                // `parse<f64>()` carries it in type_args; `const x: f64 =
                // s.parse()` infers it, so fall back to the checker's type for
                // the call. Without this every parse ran the integer path and
                // "3.5" came back as an error (#480).
                let method = self.parse_target_method(method, type_args, expr.id);
                let method = self.conformance_call_method(expr.id, object.id).unwrap_or(method);

                // Rendering a type whose `to_string` differs per `extend`
                // block: the value doesn't say which block it fits, its
                // checked type does (#1777).
                if method == "to_string" || (method == "__fmt" && arg_vals.len() == 5) {
                    if let Some(filed) = self.rendered_by(object.id) {
                        let result = if method == "__fmt" {
                            self.render_with_spec_by(receiver, &arg_vals, &filed)
                        } else {
                            self.call_method(receiver, &filed, arg_vals, None)
                        };
                        return result.map_err(|e| RuntimeDiagnostic::new(e, expr.span));
                    }
                }

                // OR1: a pair the checker resolved to a conformance goes
                // straight to that body. Going through `call_method` would hand
                // `2.0 * meters` to the float layer, which answers "expected
                // float, got struct" — the receiver alone can't tell the two
                // apart, and the right operand is what decides.
                if let Some(target) = self.operator_targets.get(&expr.id).cloned() {
                    let outer = self.failed_call_span.take();
                    let result = self.call_operator_conformance(
                        &target,
                        receiver.clone(),
                        arg_vals.clone(),
                    );
                    let inner = self.failed_call_span.take();
                    self.failed_call_span = outer;
                    // A conformance with no body — `instant - instant` — says
                    // what the pair answers with and leaves the arithmetic to
                    // the layer below, which has it already.
                    if let Some(result) = result {
                        return result
                            .map_err(|e| RuntimeDiagnostic::new(e, inner.unwrap_or(expr.span)));
                    }
                }

                // Blame the line the callee failed on, not this call. Taken
                // and restored around the call so an error swallowed inside it
                // can't leave a stale span for something later (#1110).
                let outer = self.failed_call_span.take();
                let generics = self.method_call_generics(expr.id, object.id, &method);
                let mut slots = vec![receiver_place];
                slots.extend(arg_places.slots);
                let mut depths = vec![None];
                depths.extend(arg_places.depths);
                self.lend_places(&method, CallArgPlaces { slots, depths });
                let result = self.call_method(receiver, &method, arg_vals, generics);
                self.lent_args = None;
                let inner = self.failed_call_span.take();
                self.failed_call_span = outer;
                result.map_err(|e| RuntimeDiagnostic::new(e, inner.unwrap_or(expr.span)))
            }

            ExprKind::Binary { op, left, right } => match op {
                // An `&&` chain whose tests bind, away from an `if`/`while`
                // root: `(s is Circle(r) && r > 1.0) || d`. The bindings reach
                // the rest of the chain and end with it.
                BinOp::And if cond_binds_pattern(expr) => {
                    self.env.push_scope();
                    let taken = self.eval_cond_bindings(expr);
                    self.env.pop_scope();
                    Ok(Value::Bool(taken?))
                }
                BinOp::And => {
                    let l = self.eval_expr(left)?;
                    if !self.is_truthy(&l) {
                        Ok(Value::Bool(false))
                    } else {
                        let r = self.eval_expr(right)?;
                        Ok(Value::Bool(self.is_truthy(&r)))
                    }
                }
                BinOp::Or => {
                    let l = self.eval_expr(left)?;
                    if self.is_truthy(&l) {
                        Ok(Value::Bool(true))
                    } else {
                        let r = self.eval_expr(right)?;
                        Ok(Value::Bool(self.is_truthy(&r)))
                    }
                }
                _ => {
                    // Arithmetic ops: handle directly (needed for string interpolation
                    // expressions which bypass the desugaring pass)
                    let l = self.eval_expr(left)?;
                    let r = self.eval_expr(right)?;
                    self.eval_binop(*op, l, r)
                        .map_err(|e| RuntimeDiagnostic::new(e, expr.span))
                }
            },

            // `&x`: a pointer to where `x` lives (mem.unsafe). A write
            // through it is a write to `x`.
            ExprKind::Unary { op: UnaryOp::Ref, operand } => match self.locate(operand)? {
                Located::Place(slot) => Ok(Value::RawPtr(crate::ptr::RawPtr {
                    target: crate::ptr::PtrTarget::Place(slot),
                    index: 0,
                    view: None,
                })),
                Located::Value(_) => Err(RuntimeDiagnostic::new(
                    RuntimeError::TypeError("`&` needs a variable, a field or an element".to_string()),
                    expr.span,
                )),
            },
            ExprKind::Unary { op, operand } => {
                let val = self.eval_expr(operand)?;
                match op {
                    UnaryOp::Not => match val {
                        Value::Bool(b) => Ok(Value::Bool(!b)),
                        _ => Err(RuntimeDiagnostic::new(
                            RuntimeError::TypeError(format!(
                                "! requires bool, got {}",
                                val.type_name()
                            )),
                            expr.span
                        )),
                    },
                    UnaryOp::Neg => match val {
                        Value::Int(n, kind) => super::overflow::checked_neg(kind, n)
                            .map(|v| Value::Int(v, kind))
                            .map_err(|e| RuntimeDiagnostic::new(e, expr.span)),
                        Value::Float(n, k) => Ok(Value::Float(-n, k)),
                        _ => Err(RuntimeDiagnostic::new(
                            RuntimeError::TypeError(format!(
                                "- requires number, got {}",
                                val.type_name()
                            )),
                            expr.span
                        )),
                    },
                    // Two different derefs share the `*` spelling. On a raw
                    // pointer it's a read through the pointer, the same thing
                    // `p.read()` does. On anything else it's `*owned`, a
                    // borrow: `Owned<T>` is transparent — the value already is
                    // the T — so the deref hands it straight back
                    // (mem.owned/OW3).
                    UnaryOp::Deref => match &val {
                        Value::RawPtr(p) => p
                            .read()
                            .map_err(|e| RuntimeDiagnostic::new(e, expr.span)),
                        _ => Ok(val),
                    },
                    // `own` heap-allocates on native (#739); the interpreter's
                    // values are already independent of any stack frame, so
                    // there's nothing further to do here — same OW5 transparency
                    // as Deref above.
                    UnaryOp::Heap => Ok(val),
                    _ => Err(RuntimeDiagnostic::new(
                        RuntimeError::TypeError(format!(
                            "unhandled unary op {:?}",
                            op
                        )),
                        expr.span
                    )),
                }
            }

            ExprKind::Block(stmts) => {
                self.env.push_scope();
                let result = self.exec_stmts(stmts);
                self.env.pop_scope();
                result
            }

            ExprKind::Loop { body, label } => {
                let loop_label = label.as_deref();
                loop {
                    self.env.push_scope();
                    match self.exec_stmts(body) {
                        Ok(_) => {}
                        Err(diag) => {
                            self.env.pop_scope();
                            match diag.error {
                                // `break search i` from inside a nested loop
                                // lands here, at the loop that owns the label.
                                RuntimeError::Break(v, ref target)
                                    if target.is_none() || target.as_deref() == loop_label =>
                                {
                                    break Ok(v);
                                }
                                RuntimeError::Continue(ref target)
                                    if target.is_none() || target.as_deref() == loop_label =>
                                {
                                    continue;
                                }
                                _ => break Err(diag),
                            }
                        }
                    }
                    self.env.pop_scope();
                }
            }

            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => {
                // `if x is Pat(v) && …` and `if x? as v` — the payload has to be
                // in scope for the rest of the condition and for the then-branch
                // (#256). A bare `x?` binds nothing: `x` stays optional.
                if cond_binds_pattern(cond) {
                    self.env.push_scope();
                    let taken = match self.eval_cond_bindings(cond) {
                        Ok(t) => t,
                        Err(e) => {
                            self.env.pop_scope();
                            return Err(e);
                        }
                    };
                    if taken {
                        let result = self.eval_branch(expr, then_branch);
                        self.env.pop_scope();
                        return result;
                    }
                    self.env.pop_scope();
                    return match else_branch {
                        Some(else_br) => self.eval_branch(expr, else_br),
                        None => Ok(Value::Unit),
                    };
                }

                let cond_val = self.eval_expr(cond)?;
                if self.is_truthy(&cond_val) {
                    self.eval_branch(expr, then_branch)
                } else if let Some(else_br) = else_branch {
                    self.eval_branch(expr, else_br)
                } else {
                    Ok(Value::Unit)
                }
            }

            ExprKind::Range {
                start,
                end,
                inclusive,
            } => {
                let start_val = start.as_ref().map(|s| self.eval_expr(s)).transpose()?;
                let end_val = end.as_ref().map(|e| self.eval_expr(e)).transpose()?;
                let bound = |v: Option<Value>, what: &str, default: i64| match v {
                    None => Ok(default),
                    Some(Value::Int(n, _)) => Ok(n),
                    Some(v) => Err(RuntimeDiagnostic::new(
                        RuntimeError::TypeError(format!(
                            "range {} must be an integer, got {}",
                            what,
                            v.type_name()
                        )),
                        expr.span,
                    )),
                };
                // `Range<T>` is one ordinary stdlib struct (ctrl.ranges/R6), so
                // this is the struct value native builds too — the methods in
                // `stdlib/range.rk` read these fields on either backend.
                match (&start_val, &end_val) {
                    (Some(Value::Int128(_)), _) | (_, Some(Value::Int128(_))) => {
                        let wide = |v: Option<Value>, default: i128| match v {
                            None => Ok(Value::Int128(default)),
                            Some(Value::Int128(n)) => Ok(Value::Int128(n)),
                            Some(Value::Int(n, _)) => Ok(Value::Int128(n as i128)),
                            Some(v) => bound(Some(v), "bound", 0).map(|n| Value::Int128(n as i128)),
                        };
                        Ok(crate::interp::range_struct(
                            wide(start_val, 0)?,
                            wide(end_val, i128::MAX)?,
                            Value::Int128(1),
                            *inclusive,
                            false,
                            end.is_some(),
                        ))
                    }
                    (Some(Value::Uint128(_)), _) | (_, Some(Value::Uint128(_))) => {
                        let wide = |v: Option<Value>, default: u128| match v {
                            None => Ok(Value::Uint128(default)),
                            Some(Value::Uint128(n)) => Ok(Value::Uint128(n)),
                            Some(Value::Int(n, _)) if n >= 0 => Ok(Value::Uint128(n as u128)),
                            Some(v) => Err(RuntimeDiagnostic::new(
                                RuntimeError::TypeError(format!(
                                    "u128 range bound out of range: {}",
                                    v
                                )),
                                expr.span,
                            )),
                        };
                        Ok(crate::interp::range_struct(
                            wide(start_val, 0)?,
                            wide(end_val, u128::MAX)?,
                            Value::Uint128(1),
                            *inclusive,
                            false,
                            end.is_some(),
                        ))
                    }
                    _ => Ok(crate::interp::range_value(
                        bound(start_val, "start", 0)?,
                        bound(end_val, "end", i64::MAX)?,
                        *inclusive,
                        1,
                        false,
                        end.is_some(),
                    )),
                }
            }

            ExprKind::StructLit { name, type_args, fields, spread } => {
                // Explicit generic args (`Ring<i64> { }`) give two names, and
                // they are not interchangeable. The value carries the BASE name
                // — methods and field decls register under it (like the
                // inferred `Ring { }` form), so dispatch keys match. The
                // field-type lookup further down needs the INSTANTIATED one
                // instead: that decl has the type parameters substituted, and
                // without it a field declared `T` never looks like the `i64?`
                // it was instantiated to, so the wrap below never fires (#1080).
                let concrete_name = name.clone();
                // `Slot<i64>.Pair { … }` (E4a): the arguments are the enum's,
                // and an enum value doesn't carry them, so there's no struct
                // to instantiate.
                let names_a_variant = name.rsplit_once('.').is_some_and(|(enum_path, variant)| {
                    let enum_name = enum_path.rsplit('.').next().unwrap_or(enum_path);
                    self.enums
                        .get(enum_name)
                        .is_some_and(|decl| decl.variants.iter().any(|v| v.name == variant))
                });
                let decl_name = if type_args.is_empty() || names_a_variant {
                    name.clone()
                } else {
                    let args: Vec<TypeExpr> =
                        type_args.iter().map(|t| self.resolve_type_param(t)).collect();
                    self.monomorphize_struct(name, &args)
                        .map_err(|e| RuntimeDiagnostic::new(e, expr.span))?
                };

                // `A4.N { v: 5 }` is an enum variant with a named payload, not a
                // struct — it just shares the literal's syntax. Built as a
                // struct named "A4.N" it was the wrong kind of value everywhere
                // downstream: a `N { v }` arm compares against the variant name
                // and never matched, so every such arm fell through (#910).
                // The enum is the segment before the variant: a module in front,
                // `bits.BinaryParseError.UnexpectedEnd { … }`, only says where
                // the enum lives (#1461).
                if let Some((enum_path, variant_name)) = concrete_name.rsplit_once('.') {
                    let enum_name = enum_path.rsplit('.').next().unwrap_or(enum_path);
                    if let Some(decl) = self.enums.get(enum_name) {
                        if let Some((idx, variant)) = decl
                            .variants
                            .iter()
                            .enumerate()
                            .find(|(_, v)| v.name == variant_name)
                        {
                            // Payload order is the declaration's, whatever order
                            // the literal wrote the fields in.
                            let decl_fields: Vec<String> =
                                variant.fields.iter().map(|f| f.name.clone()).collect();
                            let mut payload = Vec::with_capacity(decl_fields.len());
                            let mut depths = Vec::with_capacity(decl_fields.len());
                            for field_name in &decl_fields {
                                let Some(f) = fields.iter().find(|f| f.name == *field_name) else {
                                    return Err(RuntimeDiagnostic::new(
                                        RuntimeError::Generic(format!(
                                            "`{enum_name}.{variant_name}` needs a value for `{field_name}`"
                                        )),
                                        expr.span,
                                    ));
                                };
                                payload.push(self.eval_owned(&f.value)?);
                                depths.push(self.static_option_depth(&f.value));
                            }
                            let payload = self.wrap_variant_payload(enum_name, idx as u32, payload, &depths, expr.id);
                            return Ok(Value::enum_with_index(
                                enum_name.to_string(),
                                variant_name.to_string(),
                                payload,
                                idx as u32,
                            ));
                        }
                    }
                }

                let mut field_values = IndexMap::new();

                if let Some(spread_expr) = spread {
                    if let Value::Struct(ref s) = self.eval_expr(spread_expr)? {
                        let guard = s.lock().unwrap();
                        // Spread copies the source's fields into the new struct
                        // (VS1) — sharing them would alias the spread source.
                        for (k, v) in guard.fields.iter() {
                            field_values.insert(k.clone(), v.copy_on_bind());
                        }
                    }
                }

                // A field declared `T?` or `T or E` given a bare `T` has to be
                // wrapped here, the same way an annotated binding is — without
                // it `Holder { slot: 77 }` stored a raw 77 and `h.slot?` then
                // complained the value wasn't an optional at all (#376).
                let field_types = self
                    .struct_decls
                    .get(&decl_name)
                    .or_else(|| self.struct_decls.get(&concrete_name))
                    .map(|d| {
                        // A generic struct's fields are written in its own
                        // parameters, which this literal's type binds:
                        // `Slot<i64?> { v: none }` fills a `T?` that is `i64??`.
                        let frame = self.literal_type_args(expr.id, &d.type_params);
                        d.fields.iter()
                            .map(|f| (f.name.clone(), self.fill_type_params(&f.ty, frame.as_ref())))
                            .collect::<Vec<_>>()
                    });
                for field in fields {
                    let value = self.eval_owned(&field.value)?;
                    let value = match field_types.as_ref()
                        .and_then(|ts| ts.iter().find(|(n, _)| *n == field.name))
                    {
                        Some((_, ty)) => super::exec_stmt::auto_wrap_for_annotation(
                            value, ty, self.static_option_depth(&field.value),
                        ),
                        None => value,
                    };
                    self.check_bits(&decl_name, &field.name, &value)
                        .map_err(|e| RuntimeDiagnostic::new(e, field.value.span))?;
                    field_values.insert(field.name.clone(), value);
                }

                let resource_id = if self.is_resource_type(&concrete_name) {
                    let id = self.resource_tracker.register(&concrete_name, self.env.scope_depth());
                    self.resource_tracker.set_born(id, expr.span);
                    Some(id)
                } else {
                    None
                };

                let built = Value::new_struct(concrete_name, field_values, resource_id);
                // `World { entities: store, player: link }` — edges born with
                // the struct. Record them so a later delete can null them.
                crate::rack::register_nested(&built);
                Ok(built)
            }

            ExprKind::Field { object, field } => {
                // type.primitives/NT1 — `i32.MAX`, `u8.MIN`, `f64.EPSILON`, …
                // The interpreter had no answer for these at all; only MIR did.
                if let Some(type_name) = object.name() {
                    if let Some(v) = primitive_type_constant(type_name, field, self.types.target()) {
                        return Ok(v);
                    }
                }
                if let Some(ident) = object.name() {
                    // A transparent `type alias` names the same enum, so a
                    // variant reached through it is that enum's variant (#998).
                    // Written type arguments (`Holder<i64>.Full(4)`) have already
                    // done their work in the checker (#782).
                    let enum_name = &self.resolve_transparent_alias(ident);
                    if let Some(enum_decl) = self.enums.get(enum_name) {
                        if let Some((vidx, variant)) =
                            enum_decl.variants.iter().enumerate().find(|(_, v)| &v.name == field)
                        {
                            let field_count = variant.fields.len();
                            if field_count == 0 {
                                return Ok(Value::Enum {
                                    name: enum_name.to_string(),
                                    variant: field.clone(),
                                    fields: vec![],
                                    variant_index: vidx as u32, origin: None,
                                });
                            } else {
                                return Ok(Value::EnumConstructor {
                                    enum_name: enum_name.to_string(),
                                    variant_name: field.clone(),
                                    field_count,
                                    variant_index: vidx as u32,
                                });
                            }
                        }
                    }
                }

                let obj = self.eval_expr(object)?;
                self.read_field(expr.id, obj, field, expr.span)
            }

            // CT49: Dynamic field access — value.(expr) resolves to field access by string
            ExprKind::DynamicField { object, field_expr } => {
                let field_name_val = self.eval_expr(field_expr)?;
                let field_name = match &field_name_val {
                    Value::String(s) => s.lock().unwrap().clone(),
                    _ => {
                        return Err(RuntimeDiagnostic::new(
                            RuntimeError::TypeError(
                                "dynamic field access requires a string expression".into(),
                            ),
                            expr.span,
                        ));
                    }
                };
                let obj = self.eval_expr(object)?;
                match obj {
                    Value::Struct(ref s) => {
                        let guard = s.lock().unwrap();
                        match guard.fields.get(&field_name) {
                            Some(val) => Ok(val.clone()),
                            None => Err(RuntimeDiagnostic::new(
                                RuntimeError::TypeError(format!(
                                    "struct '{}' has no field '{}'",
                                    guard.name, field_name
                                )),
                                expr.span,
                            )),
                        }
                    }
                    _ => Err(RuntimeDiagnostic::new(
                        RuntimeError::TypeError(format!(
                            "cannot access dynamic field on {}",
                            obj.type_name()
                        )),
                        expr.span,
                    )),
                }
            }

            ExprKind::OptionalField { object, field } => {
                let obj_val = self.eval_expr(object)?;
                match obj_val {
                    Value::Enum { ref variant, ref fields, .. } if variant == "Some" => {
                        let inner = fields.first().cloned().unwrap_or(Value::Unit);
                        // Access field on the inner value
                        let field_val = match inner {
                            Value::Struct(ref s) => {
                                s.lock().unwrap().fields.get(field).cloned().unwrap_or(Value::Unit)
                            }
                            Value::Tuple(ref items) if field.parse::<usize>().is_ok_and(|i| i < items.len()) => {
                                items[field.parse::<usize>().unwrap()].clone()
                            }
                            _ => {
                                return Err(RuntimeDiagnostic::new(
                                    RuntimeError::TypeError(format!(
                                        "cannot access field '{}' on {}",
                                        field, inner.type_name()
                                    )),
                                    expr.span,
                                ));
                            }
                        };
                        // If the field is already an Option, return it directly
                        if let Value::Enum { ref name, .. } = field_val {
                            if name == "Option" {
                                return Ok(field_val);
                            }
                        }
                        // Wrap in Some
                        Ok(Value::some(field_val))
                    }
                    Value::Enum { ref variant, .. } if variant == "None" => {
                        Ok(Value::none())
                    }
                    _ => {
                        Err(RuntimeDiagnostic::new(
                            RuntimeError::TypeError(format!(
                                "?. requires Option type, got {}",
                                obj_val.type_name()
                            )),
                            expr.span,
                        ))
                    }
                }
            }

            ExprKind::Index { object, index } => {
                let obj = self.eval_expr(object)?;
                let idx = self.eval_expr(index)?;

                self.read_index(obj, idx, expr.span)
            }

            // A literal's elements are new owners, like a struct literal's
            // fields: `(v[0], v[1])` copies the elements out, so a later
            // write to `v[0]` doesn't show through the tuple.
            //
            // Each element is widened to the literal's element type: in
            // `let v: Vec<i64??> = [none, a]` the `none` is the outer layer and
            // `a` (an `i64?`) needs one more, which only the types say (#2044).
            ExprKind::Array(elements) => {
                let want = self.literal_elem_option_depth(expr.id);
                let mut values: Vec<Value> = Vec::with_capacity(elements.len());
                for e in elements {
                    let v = self.eval_owned(e)?;
                    values.push(match (want, self.static_option_depth(e)) {
                        (Some(want), Some(have)) => (have..want).fold(v, |v, _| Value::some(v)),
                        _ => v,
                    });
                }
                Ok(self.collection_literal(expr.id, values))
            }

            ExprKind::ArrayRepeat { value, count } => {
                let val = self.eval_expr(value)?;
                let n = match self.eval_expr(count)? {
                    Value::Int(n, _) => n as usize,
                    other => return Err(RuntimeDiagnostic::new(
                        RuntimeError::TypeError(format!(
                            "array repeat count must be integer, found {}", other.type_name()
                        )),
                        expr.span
                    )),
                };
                // Each slot owns its element: `[[0; 3]; 3]` is three rows, not
                // one row three times.
                let values: Vec<Value> = (0..n).map(|_| val.copy_on_bind()).collect();
                Ok(self.collection_literal(expr.id, values))
            }

            ExprKind::Tuple(elements) => {
                let values: Vec<Value> = elements
                    .iter()
                    .map(|e| self.eval_owned(e))
                    .collect::<Result<_, _>>()?;
                Ok(Value::tuple(values))
            }

            ExprKind::Match { scrutinee, arms } => {
                let value = self.eval_expr(scrutinee)?;
                // Looked up before an arm's bindings can shadow the name.
                let scrutinee_slot = scrutinee.name().and_then(|n| self.env.slot_of(n)).cloned();

                for arm in arms {
                    if let Some(bindings) = self.match_pattern(&arm.pattern, &value) {
                        self.env.push_scope();
                        for (name, val) in bindings {
                            self.env.define(name, val);
                        }
                        // A guard's own `is`/`? as` bindings reach the arm body.
                        let taken = match &arm.guard {
                            Some(guard) => self.eval_cond_bindings(guard),
                            None => Ok(true),
                        };
                        if !matches!(taken, Ok(true)) {
                            self.env.pop_scope();
                            taken?;
                            continue;
                        }
                        // `other => eat(other)`: the arm took the scrutinee,
                        // so an ensure on it stands down before the body can
                        // leave by `return` or `try`.
                        if let Some(ensures) = self.ensure_cancels.get(&arm.pattern.id) {
                            self.cancelled_ensures.extend(ensures.iter().copied());
                        }
                        // The arm's binding is the value's new owner: the
                        // scrutinee variable holds nothing from here (#2037).
                        if self.moving_reads.contains(&arm.pattern.id) {
                            if let Some(slot) = &scrutinee_slot {
                                slot.set(Value::Unit);
                            }
                        }
                        let result = self.eval_branch(expr, &arm.body);
                        self.env.pop_scope();
                        return result;
                    }
                }

                Err(RuntimeDiagnostic::new(RuntimeError::NoMatchingArm, expr.span))
            }

            ExprKind::IfLet {
                expr: scrutinee,
                pattern,
                then_branch,
                else_branch,
                else_binding,
            } => {
                let value = self.eval_expr(scrutinee)?;

                if let Some(bindings) = self.match_pattern(pattern, &value) {
                    self.env.push_scope();
                    for (name, val) in bindings {
                        self.env.define(name, val);
                    }
                    let result = self.eval_branch(expr, then_branch);
                    self.env.pop_scope();
                    result
                } else if let Some(else_br) = else_branch {
                    // ER22: `else as e` binds what the test ruled out.
                    self.env.push_scope();
                    if let Some(name) = else_binding {
                        let scrutinee_ty = self.node_types.get(&scrutinee.id);
                        let rest_ty = self.else_binding_types.get(&expr.id);
                        let rest = Self::else_binding_value(scrutinee_ty, value, rest_ty);
                        self.env.define(name.clone(), rest);
                    }
                    let result = self.eval_branch(expr, else_br);
                    self.env.pop_scope();
                    result
                } else {
                    Ok(Value::Unit)
                }
            }

            ExprKind::IsPattern { expr: inner, pattern } => {
                let value = self.eval_expr(inner)?;
                let matched = self.match_pattern(pattern, &value).is_some();
                Ok(Value::Bool(matched))
            }


            ExprKind::Try { expr: inner } => {
                // ER17: `try { … }` block form. Inner `try`s raise TryError;
                // nothing catches it here, so it keeps going to the caller.
                if matches!(&inner.kind, ExprKind::Block(_)) {
                    return self.eval_expr(inner);
                }
                // ER16a: the `try` may belong to a step inside the chain rather
                // than to the whole of it — `try read_file(p).len()` propagates
                // at the call and hands `.len()` the payload. The checker picked
                // the step; arm it and let `eval_expr` discharge it there.
                if let Some(step) = self.try_chain_placement.get(&expr.id).copied() {
                    if step != inner.id {
                        let saved = self.pending_try_step.replace((expr.id, step));
                        let out = self.eval_expr(inner);
                        self.pending_try_step = saved;
                        return out;
                    }
                }
                let val = self.eval_expr(inner)?;
                self.apply_try(expr.id, expr.span, val)
            }

            // ER14: `r catch e => body`. The body runs only on failure, with
            // the error bound; `catch _ =>` binds nothing.
            ExprKind::Catch { value, ref clause } => {
                // ER18: on a `try { … }` operand the handler covers the whole
                // block — the first inner `try` that fails lands here.
                let is_try_block = match &value.kind {
                    ExprKind::Try { expr: e } => matches!(e.kind, ExprKind::Block(_)),
                    _ => false,
                };
                if is_try_block {
                    return match self.eval_expr(value) {
                        Ok(v) => Ok(v),
                        Err(diag) => match diag.error {
                            RuntimeError::TryError(err_val) => {
                                let bound = match &err_val {
                                    Value::Enum { fields, .. } => {
                                        fields.first().cloned().unwrap_or(Value::Unit)
                                    }
                                    _ => err_val,
                                };
                                self.run_catch_body(clause, bound)
                            }
                            other => Err(RuntimeDiagnostic::new(other, diag.span)),
                        },
                    };
                }
                let val = self.eval_expr(value)?;
                // ER14a: a handler that produces a two-branch value (`catch _ =>
                // none` is the common one) keeps the shape, so a success goes
                // back wrapped rather than unwrapped.
                let keeps_shape = self.fallback_keeps_shape.contains(&expr.id);
                // `catch _ => none` is the one handler whose own shape differs
                // from the operand's: a `T or E` in, a `T?` out. Passing the
                // `Ok(v)` straight back left a Result sitting where the type
                // said `T?`, and a `T?` annotation then wrapped it a second
                // time — so `got? as v` bound a Result to `v` (#634).
                let drop_to_optional = keeps_shape && matches!(clause.body.kind, ExprKind::None);
                match &val {
                    Value::Enum { variant, fields, .. } => match variant.as_str() {
                        "Ok" | "Some" if drop_to_optional => Ok(present_value(
                            fields.first().cloned().unwrap_or(Value::Unit),
                        )),
                        "Ok" | "Some" if keeps_shape => Ok(val.clone()),
                        "Ok" | "Some" => Ok(fields.first().cloned().unwrap_or(Value::Unit)),
                        "Err" | "None" => {
                            let bound = fields.first().cloned().unwrap_or(Value::Unit);
                            let value = self.run_catch_body(clause, bound)?;
                            // The handler's value stands in for a `T?` success
                            // and widens into it (ER14, OPT31).
                            Ok(match (self.static_option_depth(expr), self.static_option_depth(&clause.body)) {
                                (Some(want), Some(have)) if !keeps_shape => (have..want).fold(value, |v, _| Value::some(v)),
                                _ => value,
                            })
                        }
                        _ => Err(RuntimeDiagnostic::new(
                            RuntimeError::TypeError(format!(
                                "`catch` requires a result, got variant {}",
                                variant
                            )),
                            expr.span,
                        )),
                    },
                    _ => Err(RuntimeDiagnostic::new(
                        RuntimeError::TypeError(format!(
                            "`catch` requires a result, got {}",
                            val.type_name()
                        )),
                        expr.span,
                    )),
                }
            }

            // OPT32: `take slot` — hand back what was there, leave `none`.
            ExprKind::Take { place } => {
                let val = self.eval_expr(place)?;
                self.assign_target(place, absent_value())
                    .map_err(|e| RuntimeDiagnostic::new(e, expr.span))?;
                Ok(val)
            }

            // Postfix `?` — presence predicate. OPT10/ER12.
            // When in a condition with narrowing, the outer If handler evaluates
            // the scrutinee directly; this path only fires for bare `x?` uses
            // outside a condition.
            ExprKind::IsPresent { expr: inner, .. } => {
                let val = self.eval_expr(inner)?;
                match &val {
                    Value::Enum { variant, .. } => match variant.as_str() {
                        "Some" | "Ok" => Ok(Value::Bool(true)),
                        "None" | "Err" => Ok(Value::Bool(false)),
                        _ => Err(RuntimeDiagnostic::new(
                            RuntimeError::TypeError(format!(
                                "? presence predicate requires Option or Result, got variant {}",
                                variant
                            )),
                            expr.span,
                        )),
                    },
                    _ => Err(RuntimeDiagnostic::new(
                        RuntimeError::TypeError(format!(
                            "? presence predicate requires Option or Result, got {}",
                            val.type_name()
                        )),
                        expr.span,
                    )),
                }
            }

            ExprKind::Unwrap { expr: inner, message, bang } => {
                let val = self.eval_expr(inner)?;
                self.force(&val, message.as_deref(), *bang)
            }

            ExprKind::Closure { params, body, .. } => {
                // mem.closures/MC1: a closure that stays in its frame borrows
                // what it captures, so a write inside it reaches the enclosing
                // variable. One that outlives its frame copies instead —
                // sharing live storage would let it read a variable that
                // changed after it was built, or one that is gone.
                //
                // CM1: which it is comes from the ownership pass, the same set
                // lowering reads, so the two backends can't drift. Both halves
                // of the split were once added together with only one wired
                // here, and `own` aliased: `mut n = 0; let f = own || { print(n)
                // }; n = 42; f()` printed 42 on the interpreter and 0 on native.
                let carried: Vec<String> = if self.escaping_closures.contains(&expr.id) {
                    self.closure_captures.get(&expr.id).cloned().unwrap_or_default()
                } else {
                    Vec::new()
                };
                let captured = if carried.is_empty() {
                    self.env.capture_shared()
                } else {
                    self.env.capture_snapshot(&carried)
                };
                // What the closure carries off, its frame no longer holds: a
                // task that took a `Sender` closes the channel when it ends,
                // not when the frame that built it does (#2037).
                for name in self.moved_captures.get(&expr.id).into_iter().flatten() {
                    self.env.assign(name, Value::Unit);
                }
                Ok(Value::Closure {
                    params: params.iter().map(|p| p.name.clone()).collect(),
                    body: Arc::new((**body).clone()),
                    captured_env: captured,
                    lent: self.env.lent_names(),
                    carried,
                    task_bound: self.closure_is_task_bound(expr.id),
                    generics: self.generic_frames.last().cloned().flatten(),
                    ret: self.closure_ret(expr.id),
                })
            }

            // A task block: build its body as the carrying closure it is
            // underneath, and hand that to the task.
            ExprKind::Spawn { target, args, body, .. } => {
                let closure = self.eval_expr(body)?;
                // The runtime comes first, whichever way the task then runs:
                // a call the checker couldn't follow (an interface object, a
                // stored closure) reaches here outside its block and panics,
                // as natively (conc.async/CC3). Checked only on the path a
                // task that escapes takes, a task that borrows its frame ran
                // with no runtime at all.
                match target {
                    rask_ast::expr::SpawnTarget::Green => {
                        self.require_multitasking().map_err(|e| RuntimeDiagnostic::new(e, expr.span))?;
                    }
                    // `requires_pool: false` with no pool runs here (S2).
                    rask_ast::expr::SpawnTarget::Pool if !self.in_thread_pool() => {
                        let requires = match args.first() {
                            Some(a) => !matches!(self.eval_expr(&a.expr)?, Value::Bool(false)),
                            None => true,
                        };
                        if requires {
                            return Err(RuntimeDiagnostic::new(Self::no_pool(), expr.span));
                        }
                        return self.run_task_in_place(closure).map_err(|e| RuntimeDiagnostic::new(e, expr.span));
                    }
                    _ => {}
                }
                // A task that borrows its frame (conc.async/S5) runs beside
                // it, like any other. Run to the end before the frame went on,
                // a task that waits on the frame never finished: an unbuffered
                // send blocked for a receive the frame hadn't reached (#2002).
                if !self.escaping_closures.contains(&body.id) {
                    return self.spawn_borrowing_task(closure).map_err(|e| RuntimeDiagnostic::new(e, expr.span));
                }
                let started = match target {
                    rask_ast::expr::SpawnTarget::Green => self.spawn_async_task(closure, body),
                    rask_ast::expr::SpawnTarget::Thread => self.spawn_os_thread(closure, body),
                    rask_ast::expr::SpawnTarget::Pool => self.spawn_pool_task(closure, body),
                };
                started.map_err(|e| RuntimeDiagnostic::new(e, expr.span))
            }

            ExprKind::Cast { expr, ty } => {
                let val = self.eval_expr(expr)?;
                match (val, ty.bare_name().unwrap_or_default()) {
                    // CV1/CV4: int→float rounds. f32 rounds at 24 bits, so the
                    // result has to go through f32 — keeping full i64 precision
                    // here made the interpreter answer 16777217 where native
                    // (which really has an f32) answered 16777216 (#334).
                    (Value::Int(n, _), "f32") => Ok(Value::Float(n as f32 as f64, FloatKind::F32)),
                    (Value::Int(n, _), "f64") => Ok(Value::Float(n as f64, FloatKind::F64)),
                    (Value::Float(n, _), t @ ("i64" | "i32" | "i16" | "i8"
                        | "u64" | "u32" | "u16" | "u8" | "usize")) => {
                        let kind = crate::value::IntKind::from_name(t, self.types.target()).unwrap_or(crate::value::IntKind::Untyped);
                        Ok(Value::Int(kind.wrap(n as i64), kind))
                    }
                    (Value::Int(n, _), t @ ("i64" | "i32" | "i16" | "i8" | "u64" | "u32"
                        | "u16" | "u8" | "usize")) => {
                        let kind = crate::value::IntKind::from_name(t, self.types.target()).unwrap_or(crate::value::IntKind::Untyped);
                        Ok(Value::Int(kind.wrap(n), kind))
                    }
                    (Value::Int(n, _), "string") => {
                        Ok(Value::String(Arc::new(Mutex::new(n.to_string()))))
                    }
                    (Value::Float(n, _), "string") => {
                        Ok(Value::String(Arc::new(Mutex::new(n.to_string()))))
                    }
                    (Value::Char(c), "i32" | "i64" | "u32" | "u8" | "u64" | "usize") => {
                        Ok(Value::int(c as i64))
                    }
                    (Value::Int(n, _), "char") => {
                        Ok(Value::Char(char::from_u32(n as u32).unwrap_or('\0')))
                    }
                    // i128 conversions. Widening reads the source's signedness,
                    // not just its bits: an unsigned value is carried as its bit
                    // pattern in an i64, so `u64::MAX` sits there as -1 and a
                    // plain `as u128` sign-extends it to `u128::MAX` (#934).
                    // Same two-step `auto_wrap_for_annotation` uses on a literal.
                    (Value::Int(n, kind), "i128") => Ok(Value::Int128(if kind.signed() {
                        n as i128
                    } else {
                        n as u64 as i128
                    })),
                    (Value::Int(n, kind), "u128") => Ok(Value::Uint128(if kind.signed() {
                        n as u128
                    } else {
                        n as u64 as u128
                    })),
                    (Value::Int128(n), "i64" | "i32" | "i16" | "i8") => Ok(Value::int(n as i64)),
                    (Value::Int128(n), "u64" | "u32" | "u16" | "u8" | "usize" | "u128") => Ok(Value::Uint128(n as u128)),
                    (Value::Int128(n), "f32") => Ok(Value::Float(n as f32 as f64, FloatKind::F32)),
                    (Value::Int128(n), "f64") => Ok(Value::Float(n as f64, FloatKind::F64)),
                    (Value::Int128(n), "string") => {
                        Ok(Value::String(Arc::new(Mutex::new(n.to_string()))))
                    }
                    // u128 conversions
                    (Value::Uint128(n), "i64" | "i32" | "i16" | "i8") => Ok(Value::int(n as i64)),
                    (Value::Uint128(n), "i128") => Ok(Value::Int128(n as i128)),
                    (Value::Uint128(n), "f32") => Ok(Value::Float(n as f32 as f64, FloatKind::F32)),
                    (Value::Uint128(n), "f64") => Ok(Value::Float(n as f64, FloatKind::F64)),
                    (Value::Uint128(n), "u128" | "u64" | "u32" | "u16" | "u8" | "usize") => Ok(Value::Uint128(n)),
                    (Value::Uint128(n), "string") => {
                        Ok(Value::String(Arc::new(Mutex::new(n.to_string()))))
                    }
                    (Value::Float(n, _), "i128") => Ok(Value::Int128(n as i128)),
                    (Value::Float(n, _), "u128") => Ok(Value::Uint128(n as u128)),
                    // float → float: retag, and round if the target is
                    // narrower. Without this the cast fell through the
                    // catch-all below and kept the source's width.
                    (Value::Float(n, _), t @ ("f32" | "f64")) => {
                        let k = FloatKind::from_name(t).unwrap_or(FloatKind::F64);
                        Ok(Value::Float(k.round(n), k))
                    }
                    // E18: fieldless enum to integer cast
                    (Value::Enum { ref name, ref variant, ref fields, variant_index, .. }, target)
                        if fields.is_empty()
                        && rask_ast::primitives::is_machine_integer(target) =>
                    {
                        let disc = if let Some(enum_decl) = self.enums.get(name) {
                            enum_decl.variants.iter()
                                .find(|v| v.name == *variant)
                                .and_then(|v| v.discriminant)
                                .unwrap_or(variant_index as i128)
                        } else {
                            variant_index as i128
                        };
                        Ok(Value::int(disc as i64))
                    }
                    (v, _) => Ok(v),
                }
            }

            ExprKind::Convert { expr: inner, target, kind } => {
                let val = self.eval_expr(inner)?;
                super::overflow::convert(val, target.bare_name().unwrap_or_default(), *kind, self.types.target())
                    .map_err(|e| RuntimeDiagnostic::new(e, expr.span))
            }

            ExprKind::NullCoalesce { value, default } => {
                let val = self.eval_expr(value)?;
                // ER14a: when the right side is still wrapped the chain carries
                // the layer onward, so a present left operand goes back
                // untouched. Only a collapsing `??` hands back the payload.
                let keeps_shape = self.fallback_keeps_shape.contains(&expr.id);
                match &val {
                    Value::Enum { name, variant, fields, .. }
                        if matches!(name.as_str(), "Option" | "Result")
                            && matches!(variant.as_str(), "Some" | "Ok") =>
                    {
                        if keeps_shape {
                            Ok(val.clone())
                        } else {
                            Ok(fields.first().cloned().unwrap_or(Value::Unit))
                        }
                    }
                    Value::Enum { name, variant, .. }
                        if matches!(name.as_str(), "Option" | "Result")
                            && matches!(variant.as_str(), "None" | "Err") =>
                    {
                        self.eval_expr(default)
                    }
                    _ => Ok(val),
                }
            }

            ExprKind::UsingBlock { name, args, body }
                if name == "ThreadPool" =>
            {
                let num_threads = if args.is_empty() {
                    std::thread::available_parallelism()
                        .map(|n| n.get())
                        .unwrap_or(4)
                } else {
                    self.eval_expr(&args[0].expr)?.as_int()
                        .map_err(|e| RuntimeDiagnostic::new(RuntimeError::TypeError(e), expr.span))? as usize
                };

                let (tx, rx) = mpsc::channel::<PoolTask>();
                let rx = Arc::new(Mutex::new(rx));
                let mut workers = Vec::with_capacity(num_threads);

                for _ in 0..num_threads {
                    let rx = Arc::clone(&rx);
                    workers.push(
                        crate::spawn_interp_thread(move || {
                            loop {
                                let task = {
                                    let rx = rx.lock().unwrap();
                                    rx.recv()
                                };
                                match task {
                                    Ok(task) => (task.work)(),
                                    Err(_) => break,
                                }
                            }
                        })
                        .map_err(|e| RuntimeDiagnostic::new(e, expr.span))?,
                    );
                }

                let pool = Arc::new(ThreadPoolInner {
                    sender: Mutex::new(Some(tx)),
                    workers: Mutex::new(Vec::new()),
                    size: num_threads,
                    pending: Mutex::new(0),
                    idle: std::sync::Condvar::new(),
                });

                let outer = self.thread_pool.replace(Arc::clone(&pool));
                self.env.push_scope();

                // `exec_stmts`, not a loop over `exec_stmt`: that one runs the
                // block's `ensure`s, and a bare loop skipped every one of them.
                let result = self.exec_stmts(body);

                pool.drain();
                *pool.sender.lock().unwrap() = None;
                for w in workers {
                    let _ = w.join();
                }
                self.env.pop_scope();
                self.thread_pool = outer;
                result
            }

            ExprKind::UsingBlock { name, args, body }
                if name == "Multitasking" =>
            {
                use crate::value::{MultitaskingRuntime, ACTIVE_RUNTIME};

                let num_workers = if args.is_empty() {
                    std::thread::available_parallelism()
                        .map(|n| n.get())
                        .unwrap_or(4)
                } else {
                    self.eval_expr(&args[0].expr)?.as_int()
                        .map_err(|e| RuntimeDiagnostic::new(RuntimeError::TypeError(e), expr.span))? as usize
                };

                let runtime = Arc::new(
                    MultitaskingRuntime::new(num_workers)
                        .map_err(|e| RuntimeDiagnostic::new(e, expr.span))?,
                );

                // C1: exactly one active block per process — nested blocks panic at runtime
                {
                    let mut slot = ACTIVE_RUNTIME.write().unwrap();
                    if slot.is_some() {
                        return Err(RuntimeDiagnostic::new(
                            RuntimeError::Panic(
                                "nested `using Multitasking` blocks are not allowed\n\
                                 only one block may be active per process at a time".to_string(),
                            ),
                            expr.span,
                        ));
                    }
                    *slot = Some(runtime.clone());
                }

                self.env.push_scope();
                let scope_depth = self.env.scope_depth();

                // `exec_stmts` runs the block's `ensure`s; a bare loop over
                // `exec_stmt` skipped them.
                let result = match self.exec_stmts(body) {
                    Ok(val) => val,
                    Err(e) => {
                        runtime.shutdown();
                        *ACTIVE_RUNTIME.write().unwrap() = None;
                        self.env.pop_scope();
                        return Err(e);
                    }
                };

                let leak = self.end_resource_scope(scope_depth, expr.span);

                runtime.shutdown();
                *ACTIVE_RUNTIME.write().unwrap() = None;
                self.env.pop_scope();
                leak?;
                Ok(result)
            }


            ExprKind::Assert { condition, message } => {
                if self.eval_cond_scoped(condition)? {
                    Ok(Value::Unit)
                } else {
                    let detail = if let Some(msg_expr) = message {
                        let v = self.eval_expr(msg_expr)?;
                        AssertDetail::Message(format!("{}", v))
                    } else {
                        AssertDetail::Comparison(build_comparison_message(self, condition))
                    };
                    Err(RuntimeDiagnostic::new(RuntimeError::AssertionFailed(detail), expr.span))
                }
            }

            ExprKind::Check { condition, message } => {
                if self.eval_cond_scoped(condition)? {
                    Ok(Value::Unit)
                } else {
                    // A hand-written message gets `file:line:`, the same as
                    // `assert cond, "msg"` — without it a failing check read
                    // like an ordinary `print`. The comparison form already
                    // says "check failed: a == b (…)" and carries no location
                    // on either backend, so it goes in as it is.
                    let detail = if let Some(msg_expr) = message {
                        let v = self.eval_expr(msg_expr)?;
                        let origin = self.origin_string(expr.span);
                        AssertDetail::Message(if origin.is_empty() {
                            format!("{}", v)
                        } else {
                            format!("{}: {}", origin, v)
                        })
                    } else {
                        AssertDetail::Comparison(build_comparison_message(self, condition))
                    };
                    Err(RuntimeDiagnostic::new(RuntimeError::CheckFailed(detail), expr.span))
                }
            }

            ExprKind::WithAs { bindings, body } => {
                self.eval_with_as(expr, bindings, body)
            }

            ExprKind::Comptime { body } => {
                self.env.push_scope();
                let result = self.exec_stmts(body);
                self.env.pop_scope();
                result
            }

            ExprKind::Unsafe { body } => {
                // Unsafe relaxes static checks — the interpreter has none, so evaluate as block
                self.env.push_scope();
                let result = self.exec_stmts(body);
                self.env.pop_scope();
                result
            }

            // Select: channel multiplexing (conc.select/A1-A3, P1-P2)
            ExprKind::Select { arms, is_priority } => {
                self.eval_select(expr, arms, *is_priority)
            }

            _ => Ok(Value::Unit),
        }
    }
    /// type.primitives/L9: a literal its type builds, through the same
    /// `from_literal` the compile-time fold runs
    /// for native code.
    #[inline(never)]
    fn build_from_literal(&mut self, expr: &Expr) -> Result<Value, RuntimeDiagnostic> {
        use crate::value::{FloatKind, IntKind};
        let conv = self.literal_conversions[&expr.id].clone();
        let owner = self.types.get(conv.ty).map(|d| d.name().to_string()).unwrap_or_default();
        let method = conv.method.as_str();
        let arg = match conv.value {
            rask_check::LiteralValue::Int(n) => Value::Int(n, IntKind::I64),
            rask_check::LiteralValue::Float(x) => Value::Float(x, FloatKind::F64),
        };
        let func = self.methods.get(&owner).and_then(|m| m.get(method)).cloned().ok_or_else(|| {
            RuntimeDiagnostic::new(
                RuntimeError::NoSuchMethod { ty: owner.clone(), method: method.to_string() },
                expr.span,
            )
        })?;
        self.call_function(&func, vec![arg], None)
    }

    /// `with a as x, b as y { … }` — the box family's scoped access.
    ///
    /// Its own function so its locals stay out of `eval_expr`'s frame. Rust
    /// sizes a frame for the union of every arm's locals, so a 200-line arm is
    /// paid for by every interpreted call, however trivial (#759).
    #[inline(never)]
    fn eval_with_as(
        &mut self,
        expr: &Expr,
        bindings: &[rask_ast::expr::WithBinding],
        body: &[rask_ast::stmt::Stmt],
    ) -> Result<Value, RuntimeDiagnostic> {
            // Classify each binding source
            enum WithSource {
                /// pool[handle] — index-based collection access
                Index { collection: Value, key: Value },
                /// Mutex — exclusive lock
                Mutex(Arc<Mutex<Value>>),
                /// Cell<T> — exclusive access (CE4/CE5)
                Cell(Arc<Mutex<Value>>),
                /// Shared.read() — shared read lock
                SharedRead(Arc<RwLock<Value>>),
                /// Shared.write() — exclusive write lock
                SharedWrite(Arc<RwLock<Value>>),
            }

            struct WithInfo {
                source: WithSource,
                name: String,
                /// ST1: bound to a working copy that commits as one move on a
                /// non-panic exit and is discarded on unwind. Every `with` over
                /// a sync box already works on a copy here and writes it back at
                /// block exit — staged is that, minus the writeback when the
                /// body panicked (ST3).
                staged: bool,
            }

            let mut infos: Vec<WithInfo> = Vec::new();

            for binding in bindings {
                let source = if let ExprKind::Index { object, index } = &binding.source.kind {
                    // pool[handle] pattern
                    let collection = self.eval_expr(object)?;
                    let key = self.eval_expr(index)?;
                    let key = narrow_position(&collection, key)
                        .map_err(|e| RuntimeDiagnostic::new(e, binding.source.span))?;
                    WithSource::Index { collection, key }
                } else if let ExprKind::MethodCall { object, method, .. } = &binding.source.kind {
                    // shared.read() or shared.write()
                    let obj = self.eval_expr(object)?;
                    // `read`/`write` are the verbs on every strategy
                    // (conc.sync/SH5); which lock they take — if any — is the
                    // strategy's business.
                    match (&obj, method.as_str()) {
                        (Value::Shared(s), "read") => WithSource::SharedRead(Arc::clone(s)),
                        (Value::Shared(s), "write" | "staged") => WithSource::SharedWrite(Arc::clone(s)),
                        (Value::RaskMutex(m), "read" | "write" | "staged") => {
                            WithSource::Mutex(Arc::clone(m))
                        }
                        (Value::Cell(c), "read" | "write") => WithSource::Cell(Arc::clone(c)),
                        _ => {
                            return Err(RuntimeDiagnostic::new(
                                RuntimeError::TypeError(format!(
                                    "with...as: unsupported method call .{}() on {}",
                                    method, obj.type_name()
                                )),
                                expr.span,
                            ));
                        }
                    }
                } else {
                    // Plain expression — evaluate and check type
                    let val = self.eval_expr(&binding.source)?;
                    match val {
                        Value::RaskMutex(ref m) => WithSource::Mutex(Arc::clone(m)),
                        Value::Cell(ref c) => WithSource::Cell(Arc::clone(c)),
                        _ => {
                            return Err(RuntimeDiagnostic::new(
                                RuntimeError::TypeError(format!(
                                    "with...as: expected Cell, Mutex, Shared, or collection index, got {}",
                                    val.type_name()
                                )),
                                expr.span,
                            ));
                        }
                    }
                };

                let staged = matches!(
                    &binding.source.kind,
                    ExprKind::MethodCall { method, .. } if method == "staged"
                );
                infos.push(WithInfo {
                    source,
                    name: binding.name.clone(),
                    staged,
                });
            }

            // Check aliasing for index-based bindings
            for i in 0..infos.len() {
                for j in (i + 1)..infos.len() {
                    if let (
                        WithSource::Index { collection: c1, key: k1 },
                        WithSource::Index { collection: c2, key: k2 },
                    ) = (&infos[i].source, &infos[j].source) {
                        if Self::same_collection(c1, c2) && Self::value_eq(k1, k2) {
                            return Err(RuntimeDiagnostic::new(
                                RuntimeError::Panic(rask_ast::expr::WITH_ALIAS_PANIC.to_string()),
                                expr.span,
                            ));
                        }
                    }
                }
            }

            // Acquire locks and bind values
            self.env.push_scope();

            // Hold lock guards in scope for Mutex/Shared
            let mut mutex_guards: Vec<(String, std::sync::MutexGuard<'_, Value>)> = Vec::new();
            let mut rw_read_guards: Vec<std::sync::RwLockReadGuard<'_, Value>> = Vec::new();
            let mut rw_write_guards: Vec<(String, std::sync::RwLockWriteGuard<'_, Value>)> = Vec::new();

            for info in &infos {
                match &info.source {
                    WithSource::Index { collection, key } => {
                        let elem = self.index_into(collection, key)
                            .map_err(|e| RuntimeDiagnostic::new(e, expr.span))?;
                        self.env.define_borrowed(info.name.clone(), crate::env::slot(elem));
                    }
                    WithSource::Mutex(m) => {
                        let guard = crate::lock_waiting(m).map_err(|e| RuntimeDiagnostic::new(
                            RuntimeError::Panic(format!("Mutex.lock: poisoned: {}", e)),
                            expr.span,
                        ))?;
                        // ST1: staged works on a copy. A plain `Value::clone`
                        // shares the `Arc` behind a struct or a Vec, so writes
                        // through the binding land in the box whatever the
                        // writeback below decides — deep_clone is what makes the
                        // discard on unwind mean anything.
                        let bound = if info.staged { guard.deep_clone() } else { guard.clone() };
                        self.env.define_borrowed(info.name.clone(), crate::env::slot(bound));
                        mutex_guards.push((info.name.clone(), guard));
                    }
                    WithSource::Cell(c) => {
                        let guard = c.lock().map_err(|_| RuntimeDiagnostic::new(
                            RuntimeError::Panic(
                                "Cell is exclusively borrowed — recursive access in with block".to_string(),
                            ),
                            expr.span,
                        ))?;
                        self.env.define_borrowed(info.name.clone(), crate::env::slot(guard.clone()));
                        mutex_guards.push((info.name.clone(), guard));
                    }
                    WithSource::SharedRead(s) => {
                        let guard = crate::read_waiting(s).map_err(|e| RuntimeDiagnostic::new(
                            RuntimeError::Panic(format!("Shared.read: poisoned: {}", e)),
                            expr.span,
                        ))?;
                        self.env.define_borrowed(info.name.clone(), crate::env::slot(guard.clone()));
                        rw_read_guards.push(guard);
                    }
                    WithSource::SharedWrite(s) => {
                        let guard = crate::write_waiting(s).map_err(|e| RuntimeDiagnostic::new(
                            RuntimeError::Panic(format!("Shared.write: poisoned: {}", e)),
                            expr.span,
                        ))?;
                        let bound = if info.staged { guard.deep_clone() } else { guard.clone() };
                        self.env.define_borrowed(info.name.clone(), crate::env::slot(bound));
                        rw_write_guards.push((info.name.clone(), guard));
                    }
                }
            }

            // Execute body. Capture the exit instead of `?`-returning: unwind
            // releases access but keeps writes (ctrl.panic/U2), so the
            // writeback and scope-pop below must run even on panic.
            // `exec_stmts` so the body's own `ensure`s run.
            let body_result = self.exec_stmts(body);

            // ST3: a staged binding's copy is discarded on unwind, so survivors
            // see the last committed state and never a torn one. Every other
            // binding flushes (U2: unwind releases access but keeps writes).
            let unwinding = matches!(&body_result, Err(d) if d.error.is_panic());
            let discard: std::collections::HashSet<&str> = infos
                .iter()
                .filter(|i| i.staged && unwinding)
                .map(|i| i.name.as_str())
                .collect();

            // Writeback (U2: mutations made before the panic are flushed,
            // not rolled back). Read locks never write back — the checker
            // rejects mutation through them (conc.sync/R1).
            let mut writeback_err: Option<RuntimeDiagnostic> = None;
            for info in &infos {
                if !matches!(info.source, WithSource::SharedRead(_))
                    && !discard.contains(info.name.as_str())
                {
                    if let Some(updated) = self.env.get(&info.name) {
                        match &info.source {
                            WithSource::Index { collection, key } => {
                                if let Err(e) = self.write_back_index(collection, key, updated) {
                                    if writeback_err.is_none() {
                                        writeback_err = Some(RuntimeDiagnostic::new(e, expr.span));
                                    }
                                }
                            }
                            WithSource::Mutex(_) | WithSource::Cell(_) | WithSource::SharedWrite(_) => {
                                // Writeback handled via guards below
                            }
                            WithSource::SharedRead(_) => {
                                // Read-only, no writeback
                            }
                        }
                    }
                }
            }

            // Write back to Mutex/Cell guards
            for (name, mut guard) in mutex_guards {
                if discard.contains(name.as_str()) {
                    continue;
                }
                if let Some(updated) = self.env.get(&name) {
                    *guard = updated.clone();
                }
            }

            // Write back to Shared write guards
            for (name, mut guard) in rw_write_guards {
                if discard.contains(name.as_str()) {
                    continue;
                }
                if let Some(updated) = self.env.get(&name) {
                    *guard = updated.clone();
                }
            }

            // Read guards dropped automatically
            drop(rw_read_guards);

            self.env.pop_scope();

            // A body panic/error wins; otherwise surface a writeback failure.
            match body_result {
                Err(e) => Err(e),
                Ok(v) => match writeback_err {
                    Some(e) => Err(e),
                    None => Ok(v),
                },
            }
    }

    /// Channel multiplexing (conc.select/A1-A3, P1-P2).
    ///
    /// Its own function so its locals stay out of `eval_expr`'s frame — Rust
    /// sizes one frame for the union of every arm's locals (#759).
    #[inline(never)]
    fn eval_select(
        &mut self,
        expr: &Expr,
        arms: &[rask_ast::expr::SelectArm],
        is_priority: bool,
    ) -> Result<Value, RuntimeDiagnostic> {
            use rask_ast::expr::SelectArmKind;

            if arms.is_empty() {
                return Err(RuntimeDiagnostic::new(
                    RuntimeError::Panic("select with zero arms [conc.select/P3]".to_string()),
                    expr.span,
                ));
            }

            // Evaluate channel expressions up front
            struct SelectEntry {
                kind: EvalSelectKind,
                arm_idx: usize,
            }
            #[allow(dead_code)]
            enum EvalSelectKind {
                Recv {
                    rx: Arc<crate::chan::ReceiverEnd>,
                    binding: String,
                },
                Send {
                    tx: Arc<crate::chan::SenderEnd>,
                    value: Value,
                },
                Default,
            }

            let mut entries = Vec::new();
            let mut default_idx: Option<usize> = None;

            for (i, arm) in arms.iter().enumerate() {
                match &arm.kind {
                    SelectArmKind::Recv { channel, binding } => {
                        let ch_val = self.eval_expr(channel)?;
                        match ch_val {
                            Value::Receiver(ref rx) => {
                                entries.push(SelectEntry {
                                    kind: EvalSelectKind::Recv {
                                        rx: Arc::clone(rx),
                                        binding: binding.clone(),
                                    },
                                    arm_idx: i,
                                });
                            }
                            _ => {
                                return Err(RuntimeDiagnostic::new(
                                    RuntimeError::TypeError(format!(
                                        "select recv arm expects Receiver, got {}",
                                        ch_val.type_name()
                                    )),
                                    expr.span,
                                ));
                            }
                        }
                    }
                    SelectArmKind::Send { channel, value } => {
                        let ch_val = self.eval_expr(channel)?;
                        let send_val = self.eval_expr(value)?;
                        match ch_val {
                            Value::Sender(ref tx) => {
                                entries.push(SelectEntry {
                                    kind: EvalSelectKind::Send {
                                        tx: Arc::clone(tx),
                                        value: send_val,
                                    },
                                    arm_idx: i,
                                });
                            }
                            _ => {
                                return Err(RuntimeDiagnostic::new(
                                    RuntimeError::TypeError(format!(
                                        "select send arm expects Sender, got {}",
                                        ch_val.type_name()
                                    )),
                                    expr.span,
                                ));
                            }
                        }
                    }
                    SelectArmKind::Default => {
                        default_idx = Some(i);
                    }
                }
            }

            // Build poll order: sequential for priority, shuffled for fair
            let mut poll_order: Vec<usize> = (0..entries.len()).collect();
            if !is_priority {
                // Simple shuffle (P1: random fair). Seeded through `seed_entropy`
                // rather than the clock directly — reading the clock panics on
                // wasm, and in the playground a panic is a trap.
                let mut rng = crate::seed_entropy();
                for i in (1..poll_order.len()).rev() {
                    rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
                    let j = (rng as usize) % (i + 1);
                    poll_order.swap(i, j);
                }
            }

            // A select that can wait answers `T or SelectError`; one with a
            // `_:` arm never waits and answers the arm's value.
            let wrap = |v: Value, ok: bool| {
                if default_idx.is_some() {
                    return v;
                }
                if ok { Value::ok(v) } else { Value::err(v) }
            };
            let token = crate::value::current_cancel();

            loop {
                // Read before probing, so a change after a probe found nothing
                // still ends the wait below.
                let seen = crate::chan::select_epoch();
                let mut all_closed = true;

                for &entry_idx in &poll_order {
                    let entry = &entries[entry_idx];
                    match &entry.kind {
                        EvalSelectKind::Recv { rx, binding } => match rx.try_recv() {
                            Ok(val) => {
                                self.env.push_scope();
                                self.env.define(binding.clone(), val);
                                let result = self.eval_expr(&arms[entry.arm_idx].body);
                                self.env.pop_scope();
                                return Ok(wrap(result?, true));
                            }
                            Err(crate::chan::RecvError::Closed) => {}
                            Err(_) => all_closed = false,
                        },
                        EvalSelectKind::Send { tx, value } => match tx.try_send(value.clone()) {
                            Ok(()) => {
                                let result = self.eval_expr(&arms[entry.arm_idx].body)?;
                                return Ok(wrap(result, true));
                            }
                            Err(crate::chan::SendError::Full(_)) => all_closed = false,
                            Err(_) => {}
                        },
                        EvalSelectKind::Default => unreachable!(),
                    }
                }

                // Default arm fires if nothing ready (A3)
                if let Some(idx) = default_idx {
                    return self.eval_expr(&arms[idx].body);
                }
                if all_closed {
                    let closed = self.enum_variant("SelectError", "Closed", vec![])
                        .map_err(|e| RuntimeDiagnostic::new(e, expr.span))?;
                    return Ok(wrap(closed, false));
                }
                if crate::chan::select_wait(seen, token.as_ref()) {
                    let cancelled = self.enum_variant("SelectError", "Cancelled", vec![])
                        .map_err(|e| RuntimeDiagnostic::new(e, expr.span))?;
                    return Ok(wrap(cancelled, false));
                }
            }
    }

}


impl Interpreter {
    /// The attachments on the field a reflect FieldInfo describes
    /// (type.annotations/AN6), read off its declaration.
    pub(super) fn field_info_attrs(&self, s: &Arc<Mutex<StructData>>) -> Vec<rask_ast::attr::Attr> {
        let guard = s.lock().unwrap();
        let owner = match guard.fields.get("__owner") {
            Some(Value::String(text)) => text.lock().unwrap().clone(),
            _ => return Vec::new(),
        };
        let index = match guard.fields.get("__index") {
            Some(Value::Int(i, _)) => *i as usize,
            _ => return Vec::new(),
        };
        self.struct_decls
            .get(&owner)
            .and_then(|d| d.fields.get(index))
            .map(|f| f.attrs.clone())
            .unwrap_or_default()
    }
}

/// The field's own name, for a diagnostic that says which field went wrong.
pub(super) fn field_info_name(s: &Arc<Mutex<StructData>>) -> String {
    let guard = s.lock().unwrap();
    match guard.fields.get("name") {
        Some(Value::String(text)) => text.lock().unwrap().clone(),
        _ => "field".to_string(),
    }
}

impl Interpreter {
    /// The attachment `indexed(weight: 3, label: "t")` as a struct value, so a
    /// projection off `get<A>()` reads it like any other field access
    /// (type.annotations/AN6).
    ///
    /// Desugar already filled the declared defaults into the attachment text,
    /// so what's written here is the whole record — the same values native
    /// lowering splices from, which is what keeps the two backends agreeing on
    /// what a default was. The declaration is consulted only for field types:
    /// `3` is an integer for `weight: i64` and a float for `scale: f64`, and
    /// the literal alone can't say which.
    fn annotation_record(&self, annotation: &str, attr: &rask_ast::attr::Attr) -> Value {
        let declared: Vec<(String, String)> = self
            .struct_decls
            .get(annotation)
            .map(|d| {
                d.fields
                    .iter()
                    .map(|f| (f.name.clone(), f.ty.bare_name().unwrap_or_default().to_string()))
                    .collect()
            })
            .unwrap_or_default();

        let mut fields = IndexMap::new();
        for (name, value) in attr.labelled() {
            let ty = declared
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, t)| t.as_str())
                .unwrap_or("");
            fields.insert(name.to_string(), annotation_value(value, ty));
        }
        Value::Struct(Arc::new(Mutex::new(StructData {
            name: annotation.to_string(),
            fields,
            resource_id: None,
        })))
    }
}

/// One attachment argument as a value, read against its declared type.
/// The native side does the same in `rask-mir`'s `annotation_const`; both are
/// driven off the declared type so `weight: f64 = 1` isn't an integer on one
/// backend and a float on the other.
fn annotation_value(value: &rask_ast::attr::AttrValue, ty: &str) -> Value {
    use rask_ast::expr::Literal;
    match (value.literal(), ty) {
        (Some(Literal::Bool(b)), "bool") => Value::Bool(b),
        (Some(Literal::Float(f)), "f32" | "f64") => {
            Value::Float(f, if ty == "f32" { FloatKind::F32 } else { FloatKind::F64 })
        }
        (Some(Literal::Int(n)), "f32" | "f64") => {
            Value::Float(n as f64, if ty == "f32" { FloatKind::F32 } else { FloatKind::F64 })
        }
        (Some(Literal::Str(s)), "str" | "string") => Value::String(Arc::new(Mutex::new(s))),
        (Some(Literal::Int(n)), _) if i64::try_from(n).is_ok() => Value::int(n as i64),
        // An enum variant (`Color.Red`) or an array — kept as its written form
        // until annotation fields of those types are read back.
        _ => Value::String(Arc::new(Mutex::new(value.to_string()))),
    }
}


impl Interpreter {
    /// PP4: a C macro call's value. The arguments go in at the C types the
    /// checker gave them, the body is evaluated by C's rules, and the result
    /// comes back as the Rask number that type is.
    fn c_macro_value(
        &self,
        call: &rask_c_parse::cexpr::MacroCall,
        args: Vec<Value>,
    ) -> Result<Value, RuntimeError> {
        use rask_c_parse::cexpr::{self, CVal};
        // A pointer argument, a field read or a call into C is done by the
        // macro's own C, which only native code has.
        if call.header.is_some() {
            return Err(RuntimeError::TypeError(format!(
                "`{}` is a C macro that takes a pointer, reads memory or calls C, which only compiled code can run; drop `--interp`",
                call.name
            )));
        }
        let mut vals = Vec::with_capacity(args.len());
        for (v, ty) in args.into_iter().zip(&call.args) {
            vals.push(match v {
                Value::Int(i, _) => CVal::Int(i as i128, ty.clone()),
                Value::Bool(b) => CVal::Int(b as i128, ty.clone()),
                Value::Float(f, _) => CVal::Float(f, ty.clone()),
                other => {
                    return Err(RuntimeError::TypeError(format!(
                        "`{}` is a C macro, and got a {}",
                        call.name,
                        other.type_name()
                    )))
                }
            });
        }
        let result = call.compute(&vals).ok_or_else(|| {
            RuntimeError::Panic(format!(
                "`{}` did what C leaves undefined: a division by zero or a shift past the width",
                call.name
            ))
        })?;
        let kind = |name: &str| match name {
            "i8" => crate::value::IntKind::I8,
            "u8" => crate::value::IntKind::U8,
            "i16" => crate::value::IntKind::I16,
            "u16" => crate::value::IntKind::U16,
            "i32" => crate::value::IntKind::I32,
            "u32" => crate::value::IntKind::U32,
            "u64" => crate::value::IntKind::U64,
            _ => crate::value::IntKind::I64,
        };
        Ok(match (cexpr::rask_scalar(&call.result, self.types.target()), result) {
            (Some("bool"), CVal::Int(v, _)) => Value::Bool(v != 0),
            (Some("f32"), CVal::Float(f, _)) => Value::Float(f, crate::value::FloatKind::F32),
            (_, CVal::Float(f, _)) => Value::Float(f, crate::value::FloatKind::F64),
            (Some(name), CVal::Int(v, _)) => Value::Int(v as i64, kind(name)),
            _ => return Err(RuntimeError::TypeError(format!("`{}` doesn't answer a number", call.name))),
        })
    }
}

#[cfg(test)]
mod target_tests {
    use super::*;
    use crate::value::IntKind;

    /// `usize.MAX` is the target's, and carries its width.
    #[test]
    fn pointer_sized_limits_follow_the_target() {
        let arm = rask_ast::Target::for_arch("arm");
        let x86 = rask_ast::Target::LP64;
        assert!(matches!(
            primitive_type_constant("usize", "MAX", arm),
            Some(Value::Int(n, IntKind::U32)) if n == u32::MAX as i64
        ));
        assert!(matches!(
            primitive_type_constant("isize", "MIN", arm),
            Some(Value::Int(n, IntKind::I32)) if n == i32::MIN as i64
        ));
        assert!(matches!(
            primitive_type_constant("usize", "MAX", x86),
            Some(Value::Int(-1, IntKind::U64))
        ));
    }
}

/// A 128-bit index into a Vec, array, string or bytes, as the `i64` every
/// position check reads. An index outside `i64` is past every length, so it
/// panics here with its full value, as native lowering does (#2103). A Map
/// key, a Pool handle or a pointer offset is left as it is.
pub(crate) fn narrow_position(container: &Value, idx: Value) -> Result<Value, RuntimeError> {
    if !matches!(container, Value::Vec(_) | Value::String(_) | Value::Bytes(_)) {
        return Ok(idx);
    }
    let wide = match idx {
        Value::Int128(n) => i64::try_from(n).map_err(|_| n.to_string()),
        Value::Uint128(n) => i64::try_from(n).map_err(|_| n.to_string()),
        other => return Ok(other),
    };
    match wide {
        Ok(n) => Ok(Value::Int(n, crate::value::IntKind::I64)),
        Err(shown) => Err(RuntimeError::Panic(format!(
            "index out of bounds: index is {shown}, past any length"
        ))),
    }
}
