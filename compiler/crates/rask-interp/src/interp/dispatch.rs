// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Value calling, builtin dispatch, method routing, and type extractors.

use std::sync::{Arc, Mutex};

use crate::value::{BuiltinKind, FloatKind, GenericFrame, Value};

use super::{Interpreter, RuntimeError};

impl Interpreter {
    /// Call a closure and hand back both its result and the final value of its
    /// first parameter.
    ///
    /// `modify` gives the closure mutable access to the element and is supposed
    /// to keep whatever the closure leaves there. It didn't: it called the
    /// closure with a copy and threw the copy away, so
    /// `v.modify(0, |mutate x: i64| { x = x + 100; return x })` answered 101 and
    /// left the element at 1 — and the spec's own
    /// `|u| { u.visit_count += 1 }` example did nothing at all (#843).
    ///
    /// The interpreter's closure values carry parameter *names* and nothing
    /// else, with no `mutate` marker, so the binding is read back out before
    /// the scope is popped. Whether the closure was *allowed* to write is the
    /// checker's business, and it already enforces `mutate`.
    ///
    /// The element comes back even when the call fails: a panic after the
    /// closure wrote `x = 99` leaves 99 behind, as the closure works on the
    /// element in place natively (#1926). The caller writes it back and then
    /// passes the failure on.
    pub(crate) fn call_closure_keeping_arg(
        &mut self,
        func: Value,
        args: Vec<Value>,
    ) -> (Result<Value, RuntimeError>, Option<Value>) {
        if let Value::Closure { params, body, captured_env, lent, carried, generics, ret, .. } = &func {
            self.enter_closure(captured_env, lent, carried.is_empty(), generics);
            let first = params.first().cloned();
            for (param, arg) in params.iter().zip(args.into_iter()) {
                self.env.define(param.clone(), arg.copy_on_bind());
            }
            let result = self.eval_expr(&body).map_err(|diag| {
                self.failed_call_span = Some(diag.span);
                diag.error
            });
            let final_arg = first.and_then(|name| self.env.get(&name));
            // A `try` in the body leaves the closure, as a `return` does,
            // with the error as its result (#1781).
            let value = self.closure_outcome(&body, result, *ret);
            self.leave_closure();
            return (value, final_arg);
        }
        // A named function does declare `mutate`: lend it storage for the
        // argument, and read that back.
        let decl = match &func {
            Value::Function { name, .. } => self.functions.get(name).cloned(),
            _ => None,
        };
        let lent = decl.filter(|d| d.params.first().is_some_and(|p| p.is_mutate)).map(|d| {
            let cell = crate::env::slot(args.first().cloned().unwrap_or(Value::Unit));
            self.lent_args = Some(super::LentArgs {
                depth: self.call_depth,
                callee: d.name.clone(),
                slots: vec![Some(cell.clone())],
                depths: Vec::new(),
            });
            cell
        });
        let value = self.call_value(func, args);
        self.lent_args = None;
        (value, lent.and_then(|cell| cell.get()))
    }

    /// Call a value, keeping where the failure happened.
    ///
    /// `Some(span)` is a line inside the callee; `None` means the call
    /// machinery itself refused — an undefined function, a wrong argument
    /// count — and the caller's own span is the right one.
    ///
    /// The distinction is the whole point. `call_value` hands back a bare
    /// `RuntimeError`, so every frame re-attached its own span on the way out
    /// and the surviving one was the outermost call in `main`: a panic in
    /// `inner()` two frames down was reported at `println("{middle()}")`
    /// (#1110).
    ///
    /// `call_generics` is the frame the call site recorded, for a generic
    /// function named right there (`keep(x)`). A function value that carries
    /// its own, from where it was named, runs under those instead.
    pub(crate) fn call_value_spanned(
        &mut self,
        func: Value,
        args: Vec<Value>,
        call_generics: GenericFrame,
    ) -> Result<Value, (RuntimeError, Option<rask_ast::Span>)> {
        if let Value::Function { name, generics } = &func {
            if let Some(decl) = self.functions.get(name).cloned() {
                let generics = generics.clone().or(call_generics);
                return self
                    .call_function(&decl, args, generics)
                    .map_err(|diag| (diag.error, Some(diag.span)));
            }
        }
        self.call_value(func, args).map_err(|e| (e, None))
    }

    /// Run a closure. `places` holds the caller's storage behind each `mutate`
    /// argument, by position: the parameter binds to it, so the body's writes
    /// land there (mem.closures/CP2). The checker matched the call's markers
    /// against the closure's modes (type.functions/FT1), so a place is there
    /// exactly where the parameter is `mutate`.
    pub(crate) fn call_closure(
        &mut self,
        closure: Value,
        args: Vec<Value>,
        places: Vec<Option<crate::env::Slot>>,
    ) -> Result<Value, RuntimeError> {
        let Value::Closure { params, body, captured_env, lent, carried, generics, ret, .. } = &closure else {
            return self.call_value(closure, args);
        };
        self.enter_closure(captured_env, lent, carried.is_empty(), generics);
        for (i, (param, arg)) in params.iter().zip(args.into_iter()).enumerate() {
            match places.get(i).cloned().flatten() {
                Some(cell) => self.env.define_lent(param.clone(), cell),
                // Closure params are by-value bindings (VS1) — copy so the
                // body can't alias the caller's value.
                None => self.env.define(param.clone(), arg.copy_on_bind()),
            }
        }
        // Where it failed, for the caller that rebuilds a diagnostic from the
        // bare error — the same note `call_function` leaves (#1110).
        let result = self.eval_expr(&body).map_err(|diag| {
            self.failed_call_span = Some(diag.span);
            diag.error
        });
        // A `try` in the body leaves the closure, as a `return` does, with
        // the error as its result. Escaping it left the function that
        // called the closure instead (#1781).
        let value = self.closure_outcome(&body, result, *ret);
        self.leave_closure();
        value
    }

    pub(crate) fn call_value(&mut self, func: Value, args: Vec<Value>) -> Result<Value, RuntimeError> {
        let mut func = func;
        match &mut func {
            Value::Function { name, generics } => {
                if let Some(decl) = self.functions.get(name.as_str()).cloned() {
                    self.call_function(&decl, args, generics.take()).map_err(|diag| diag.error)
                } else {
                    Err(RuntimeError::UndefinedFunction(std::mem::take(name)))
                }
            }
            Value::Builtin(kind) => {
                let kind = *kind;
                // Handle async builtins separately as they need mutable access
                if kind == BuiltinKind::SequenceYield {
                    return Ok(self.run_yield_body(args));
                }
                if kind == BuiltinKind::Cancelled {
                    return self.call_async_method("cancelled", args);
                }
                self.call_builtin(kind, args)
            }
            Value::ModuleFunction { module, function } => {
                self.call_module_method(module, function, args)
            }
            Value::EnumConstructor {
                enum_name,
                variant_name,
                field_count,
                variant_index,
            } => {
                if args.len() != *field_count {
                    return Err(RuntimeError::ArityMismatch {
                        expected: *field_count,
                        got: args.len(),
                    });
                }
                Ok(Value::Enum {
                    name: std::mem::take(enum_name),
                    variant: std::mem::take(variant_name),
                    fields: args.into(),
                    variant_index: *variant_index,
                    origin: None,
                    type_args: None,
                })
            }
            closure @ Value::Closure { .. } => {
                let closure = std::mem::replace(closure, Value::Unit);
                self.call_closure(closure, args, Vec::new())
            }
            Value::NominalConstructor { type_name } => {
                if args.len() != 1 {
                    return Err(RuntimeError::ArityMismatch {
                        expected: 1,
                        got: args.len(),
                    });
                }
                Ok(Value::Nominal {
                    type_name: std::mem::take(type_name),
                    inner: Box::new(args.into_iter().next().unwrap()),
                })
            }
            _ => Err(RuntimeError::TypeError(format!(
                "{} is not callable",
                func.type_name()
            ))),
        }
    }

    /// Call a built-in function.
    fn call_builtin(&self, kind: BuiltinKind, args: Vec<Value>) -> Result<Value, RuntimeError> {
        match kind {
            // Assemble the whole line first, then write it once. Writing the
            // pieces separately let another thread's output land between them,
            // splicing two lines into one (#704).
            BuiltinKind::Println => {
                let mut line: String = args.iter()
                    .map(|a| a.to_string())
                    .collect::<Vec<_>>()
                    .join(" ");
                line.push('\n');
                self.write_output(&line);
                Ok(Value::Unit)
            }
            BuiltinKind::Print => {
                let line: String = args.iter()
                    .map(|a| a.to_string())
                    .collect::<Vec<_>>()
                    .join(" ");
                self.write_output(&line);
                Ok(Value::Unit)
            }
            // stderr isn't captured the way `write_output` captures stdout —
            // test harnesses diff stdout, and the point of eprint is to stay
            // out of that.
            BuiltinKind::EPrintln => {
                let line: Vec<String> = args.iter().map(|a| format!("{}", a)).collect();
                eprintln!("{}", line.join(" "));
                Ok(Value::Unit)
            }
            BuiltinKind::EPrint => {
                let line: Vec<String> = args.iter().map(|a| format!("{}", a)).collect();
                eprint!("{}", line.join(" "));
                Ok(Value::Unit)
            }
            BuiltinKind::Panic => {
                let msg = args
                    .first()
                    .map(|v| format!("{}", v))
                    .unwrap_or_else(|| "panic".to_string());
                Err(RuntimeError::Panic(msg))
            }
            BuiltinKind::Cancelled => {
                // Handled in call_value
                unreachable!("Async builtins should be handled in call_value")
            }
            BuiltinKind::SequenceYield => {
                unreachable!("SequenceYield is handled in call_value — it runs a loop body")
            }
            BuiltinKind::Todo => {
                let msg = if let Some(Value::String(s)) = args.first() {
                    let s = s.lock().unwrap();
                    format!("not yet implemented: {}", s)
                } else {
                    "not yet implemented".to_string()
                };
                Err(RuntimeError::Panic(msg))
            }
            BuiltinKind::Unreachable => {
                let msg = if let Some(Value::String(s)) = args.first() {
                    let s = s.lock().unwrap();
                    format!("entered unreachable code: {}", s)
                } else {
                    "entered unreachable code".to_string()
                };
                Err(RuntimeError::Panic(msg))
            }
            BuiltinKind::Format => {
                if args.is_empty() {
                    return Err(RuntimeError::TypeError(
                        "format() requires at least one argument (template string)".into(),
                    ));
                }
                match &args[0] {
                    Value::String(s) => {
                        let template = s.lock().unwrap().clone();
                        let result = self.format_string(&template, &args[1..])?;
                        Ok(Value::String(Arc::new(Mutex::new(result))))
                    }
                    _ => Err(RuntimeError::TypeError(
                        "format() first argument must be a string".into(),
                    )),
                }
            }
            BuiltinKind::Skip => {
                let reason = args
                    .first()
                    .map(|v| format!("{}", v))
                    .unwrap_or_else(|| "no reason".to_string());
                Err(RuntimeError::TestSkipped(reason))
            }
            BuiltinKind::ExpectFail => {
                Err(RuntimeError::TestExpectFail)
            }
            // mem.owned/OW3: consuming an `Owned` frees its heap value. There's
            // no heap block to release here — the interpreter's values go when the
            // last name to them does — so this only has to agree about the result.
            // Native's `drop` is the one that actually frees.
            BuiltinKind::Drop => Ok(Value::Unit),
        }
    }

    /// A method call on a value.
    ///
    /// The Rust implementations below cover the primitive layer. When none of
    /// them recognises the method, the answer is a Rask implementation — from
    /// `stdlib/*.rk` or from user code — rather than an error. Those Rust arms
    /// used to be walls: `JsonValue.to_string`, written in Rask and working
    /// natively, was unreachable on the interpreter however the source read
    /// (#689). One fallback here covers every type, so migrating a module to
    /// Rask needs no interpreter change at all.
    ///
    /// `generics` is the frame for `method`'s body, from the call site. Only
    /// that body gets it: a builtin that calls some other Rask function on the
    /// way (`sort` reaching `compare`) hands that one nothing.
    pub(crate) fn call_method(
        &mut self,
        receiver: Value,
        method: &str,
        args: Vec<Value>,
        generics: GenericFrame,
    ) -> Result<Value, RuntimeError> {
        // A method written in Rask is the method: the one native compiles.
        // The Rust arms used to be asked first, so wherever both existed the
        // two backends ran different code. `Vec.flat_map` built the whole
        // vector here where the Rask body is lazy, and `v.flat_map(f).take(1)`
        // called `f` once natively and for every element here (#1562).
        if let Some(name) = Self::nominal_type_name(&receiver) {
            if self.has_rask_body(&name, method) {
                return self.call_rask_method(&name, method, receiver, args, generics);
            }
        }
        match self.call_primitive_method(receiver.clone(), method, args.clone(), generics.clone()) {
            Err(RuntimeError::NoSuchMethod { ty, method: m }) => {
                match Self::nominal_type_name(&receiver) {
                    // Report the primitive layer's error, not the lookup's — it
                    // names the receiver type the user wrote.
                    Some(name) => {
                        match self.call_rask_method(&name, method, receiver.clone(), args.clone(), generics) {
                            Err(RuntimeError::NoSuchMethod { .. }) => {}
                            other => return other,
                        }
                        // A bodiless `@native` method on a stdlib type: the
                        // interpreter's half of the symbol table native codegen
                        // keeps, receiver first as in the C signature.
                        if let Some(symbol) = Self::stdlib_native_symbol(&name, method) {
                            let mut all = vec![receiver];
                            all.extend(args);
                            if let Some(out) = self.call_native_symbol(&symbol, &all) {
                                return out;
                            }
                        }
                        Err(RuntimeError::NoSuchMethod { ty, method: m })
                    }
                    None => Err(RuntimeError::NoSuchMethod { ty, method: m }),
                }
            }
            other => other,
        }
    }

    /// The nominal type a value belongs to, for looking up its Rask methods.
    /// `Value::type_name` answers "struct"/"enum", which no method table is
    /// keyed by.
    pub(crate) fn nominal_type_name(v: &Value) -> Option<String> {
        Some(match v {
            Value::Struct(s) => s.lock().unwrap().name.clone(),
            // A callable is a `Sequence<T>` as far as method lookup goes: that
            // is the type the adapters and terminals are written on, and a
            // closure of the right shape *is* one (type.sequence/SEQ36). The
            // checker has already refused any other method, and the primitive
            // layer's error is the one reported, so a genuine typo still reads
            // "no method `foo` on type `closure`".
            Value::Closure { .. } | Value::Function { .. } => "Sequence".to_string(),
            Value::Enum { name, .. } => name.clone(),
            // A newtype's own methods, its conformances included, are filed
            // under its name. Without this arm `w8 + w8` on a `type W8 = u8`
            // with its own `add` found nothing here and fell through to the
            // `u8` underneath, which overflowed where the program wrapped.
            Value::Nominal { type_name, .. } => type_name.clone(),
            // The collections, so a method written in Rask on one of them is
            // reachable. Nothing was until `Vec.as_sequence` — the chain head a
            // collection stands for (SEQ48) — so the fallback below had never
            // been asked for a Vec and these arms were simply missing.
            // A Rask-bodied method on `extend string` had no way to be reached:
            // the Rust arms answer every string method the primitive layer
            // knows and this table had no arm for a string, so the fallback
            // that finds Rask bodies was never consulted for one.
            // `string.to_cstring()` is the first such method (#949).
            Value::String(_) => "string".to_string(),
            Value::Bytes(_) => "bytes".to_string(),
            // The integer widths, for the methods int.rk writes in Rask
            // (`to_be_bytes`, `from_le`, …). An untyped literal is an i64.
            Value::Int(_, crate::value::IntKind::Untyped) => "i64".to_string(),
            Value::Int(_, kind) => kind.name().to_string(),
            Value::Int128(_) => "i128".to_string(),
            Value::Uint128(_) => "u128".to_string(),
            // The other scalars, for a program's own `f64 implements Named`:
            // boxed as `any Named`, `c.name()` found nothing here (#2285).
            Value::Float(_, kind) => kind.name().to_string(),
            Value::Bool(_) => "bool".to_string(),
            Value::Char(_) => "char".to_string(),
            Value::Vec(_) => "Vec".to_string(),
            Value::Map(_) => "Map".to_string(),
            Value::Rack(_) => "Rack".to_string(),
            Value::Staged(_) => "Staged".to_string(),
            Value::Duration(_) => "Duration".to_string(),
            Value::Instant(_) => "Instant".to_string(),
            Value::File(_) => "File".to_string(),
            Value::TcpListener(_) => "TcpListener".to_string(),
            Value::TcpConnection(_) => "TcpConnection".to_string(),
            Value::UdpSocket(_) => "UdpSocket".to_string(),
            _ => return None,
        })
    }

    fn call_primitive_method(
        &mut self,
        receiver: Value,
        method: &str,
        args: Vec<Value>,
        generics: GenericFrame,
    ) -> Result<Value, RuntimeError> {
        match &receiver {
            Value::Module(module) => self.call_module_method(module, method, args),
            #[cfg(not(target_arch = "wasm32"))]
            Value::File(f) => self.call_file_method(f, method, args),
            Value::Duration(nanos) => self.call_duration_method(*nanos, method, args),
            Value::Instant(instant) => self.call_instant_method(instant, method, args),
            #[cfg(not(target_arch = "wasm32"))]
            Value::Struct(ref s) if s.lock().unwrap().name == "Metadata" => {
                let guard = s.lock().unwrap();
                self.call_metadata_method(&guard.fields, method)
            }
            Value::Struct(ref s) if s.lock().unwrap().name == "cstring" => {
                let guard = s.lock().unwrap();
                self.call_cstring_method(&guard.fields, method)
            }
            Value::Struct(ref s) if s.lock().unwrap().name == "BuildContext" => {
                if method == "step" {
                    return self.call_build_step(args);
                }
                let state = self.build_state.as_mut().ok_or_else(|| {
                    RuntimeError::Generic("BuildContext used outside build script".into())
                })?;
                crate::build_context::call_method(state, method, args)
                    .map_err(RuntimeError::Generic)
            }
            Value::RawPtr(p) => crate::ptr::call_ptr_method(p, method, args, self.types.target()),
            Value::SimdF32x8(data) => match method {
                "sum" => {
                    let sum: f32 = data.iter().sum();
                    Ok(Value::Float(sum as f64, FloatKind::Untyped))
                }
                "add" | "sub" | "mul" | "div" => {
                    if args.is_empty() {
                        return Err(RuntimeError::TypeError(format!("f32x8.{} requires an argument", method)));
                    }
                    let other = match &args[0] {
                        Value::SimdF32x8(d) => d,
                        _ => return Err(RuntimeError::TypeError(format!(
                            "f32x8.{} expects f32x8, found {}", method, args[0].type_name()
                        ))),
                    };
                    let mut r = [0.0f32; 8];
                    for i in 0..8 {
                        r[i] = match method {
                            "add" => data[i] + other[i],
                            "sub" => data[i] - other[i],
                            "mul" => data[i] * other[i],
                            "div" => data[i] / other[i],
                            _ => unreachable!(),
                        };
                    }
                    Ok(Value::SimdF32x8(r))
                }
                _ => Err(RuntimeError::TypeError(format!(
                    "f32x8 has no method '{}'", method
                ))),
            },
            // `Shared<T, Local>` — the strategy that takes no lock. `read` and
            // `write` are the same operation here; the verb is intent the
            // reader can see, not a different call (conc.sync/SH5).
            Value::Cell(ref c) => match method {
                // R3: a `Local` box is never contended, so the non-blocking
                // pair always succeeds — the same answer wrapped in `Some`.
                "try_read" | "try_write" if args.len() == 1 => {
                    let closure = args.into_iter().next().unwrap();
                    let snapshot = { c.lock().unwrap().clone() };
                    let (result, written) = self.call_closure_keeping_arg(closure, vec![snapshot]);
                    // `try_write` lends the payload `mutate`: what the closure
                    // left in its parameter is the new payload.
                    if let Some(new) = written.filter(|_| method == "try_write") {
                        *c.lock().unwrap() = new;
                    }
                    Ok(Value::some(result?))
                }
                "read" | "write" => {
                    let guard = c.lock().unwrap();
                    Ok(guard.clone())
                }
                "get" => {
                    let guard = c.lock().unwrap();
                    Ok(guard.clone())
                }
                // Another handle on the same cell, as under the other two
                // strategies.
                "clone" => Ok(Value::Cell(Arc::clone(c))),
                "set" => {
                    if args.len() != 1 {
                        return Err(RuntimeError::TypeError("Cell.set expects 1 argument".into()));
                    }
                    let mut guard = c.lock().unwrap();
                    *guard = args.into_iter().next().unwrap();
                    Ok(Value::Unit)
                }
                "replace" => {
                    if args.len() != 1 {
                        return Err(RuntimeError::TypeError("Cell.replace expects 1 argument".into()));
                    }
                    let mut guard = c.lock().unwrap();
                    let old = std::mem::replace(&mut *guard, args.into_iter().next().unwrap());
                    Ok(old)
                }
                "take" => {
                    // Consume the cell — return inner value
                    let guard = c.lock().unwrap();
                    Ok(guard.clone())
                }
                _ => Err(RuntimeError::NoSuchMethod {
                    ty: "Shared".to_string(),
                    method: method.to_string(),
                }),
            },
            _ => self.call_builtin_method(receiver, method, args, generics),
        }
    }
    /// Helper to extract an integer from args.
    pub(crate) fn expect_int(&self, args: &[Value], idx: usize) -> Result<i64, RuntimeError> {
        match args.get(idx) {
            Some(Value::Int(n, _)) => Ok(*n),
            Some(v) => Err(RuntimeError::TypeError(format!(
                "expected int, got {}",
                v.type_name()
            ))),
            None => Err(RuntimeError::ArityMismatch {
                expected: idx + 1,
                got: args.len(),
            }),
        }
    }

    /// A shift or `pow` exponent, which the checker types the same as the
    /// receiver — so a 128-bit receiver gets a 128-bit exponent. It's a count,
    /// not a value, so widening it back down is the whole job (#800).
    pub(crate) fn expect_shift_amount(&self, args: &[Value], idx: usize) -> Result<i64, RuntimeError> {
        match args.get(idx) {
            Some(Value::Int(n, _)) => Ok(*n),
            // Out of `i64` range is out of any bit width, so clamping high is
            // the same answer the caller's own overflow check would give.
            Some(Value::Int128(n)) => Ok(i64::try_from(*n).unwrap_or(i64::MAX)),
            Some(Value::Uint128(n)) => Ok(i64::try_from(*n).unwrap_or(i64::MAX)),
            Some(v) => Err(RuntimeError::TypeError(format!(
                "expected int, got {}",
                v.type_name()
            ))),
            None => Err(RuntimeError::ArityMismatch {
                expected: idx + 1,
                got: args.len(),
            }),
        }
    }

    /// Helper to extract a float from args.
    ///
    /// An `Int` counts. An unsuffixed literal in a float position is a `1` that
    /// should have become `1.0` — the checker takes the slot's type and the
    /// interpreter's value doesn't carry that, so `x + 1` on an `f64` arrived here
    /// as an integer and was refused, while native computed 3.5. Mixing a float
    /// with an integer *variable* is a compile error now (#816), so anything that
    /// reaches this point is the literal case.
    pub(crate) fn expect_float(&self, args: &[Value], idx: usize) -> Result<f64, RuntimeError> {
        match args.get(idx) {
            Some(Value::Float(n, _)) => Ok(*n),
            Some(Value::Int(n, _)) => Ok(*n as f64),
            Some(v) => Err(RuntimeError::TypeError(format!(
                "expected float, got {}",
                v.type_name()
            ))),
            None => Err(RuntimeError::ArityMismatch {
                expected: idx + 1,
                got: args.len(),
            }),
        }
    }

    /// Helper to extract a bool from args.
    pub(crate) fn expect_bool(&self, args: &[Value], idx: usize) -> Result<bool, RuntimeError> {
        match args.get(idx) {
            Some(Value::Bool(b)) => Ok(*b),
            Some(v) => Err(RuntimeError::TypeError(format!(
                "expected bool, got {}",
                v.type_name()
            ))),
            None => Err(RuntimeError::ArityMismatch {
                expected: idx + 1,
                got: args.len(),
            }),
        }
    }

    /// Helper to extract a string from args.
    pub(crate) fn expect_string(&self, args: &[Value], idx: usize) -> Result<String, RuntimeError> {
        match args.get(idx) {
            Some(Value::String(s)) => Ok(s.lock().unwrap().clone()),
            Some(v) => Err(RuntimeError::TypeError(format!(
                "expected string, got {}",
                v.type_name()
            ))),
            None => Err(RuntimeError::ArityMismatch {
                expected: idx + 1,
                got: args.len(),
            }),
        }
    }

    /// Helper to extract a char from args.
    pub(crate) fn expect_char(&self, args: &[Value], idx: usize) -> Result<char, RuntimeError> {
        match args.get(idx) {
            Some(Value::Char(c)) => Ok(*c),
            Some(v) => Err(RuntimeError::TypeError(format!(
                "expected char, got {}",
                v.type_name()
            ))),
            None => Err(RuntimeError::ArityMismatch {
                expected: idx + 1,
                got: args.len(),
            }),
        }
    }


    /// Call a method whose body is Rask, from `stdlib/*.rk` or user code.
    ///
    /// The Rust implementations in `stdlib/` cover the primitive layer. When one
    /// doesn't recognise a method, the answer is the Rask implementation rather
    /// than an error — that's what makes a module written in Rask reachable from
    /// the interpreter instead of shadowed by its Rust twin.
    /// OR1: run the body the checker's pair resolution picked.
    ///
    /// The receiver's type comes from the value rather than from the recorded
    /// target: inside a generic body the target still names the type parameter,
    /// and here the concrete value is in hand. `None` means the conformance has
    /// no body — `instant - instant` is a declaration of what the pair answers
    /// with, not a function — so the caller falls back to the layer that has
    /// the arithmetic.
    pub(crate) fn call_operator_conformance(
        &mut self,
        target: &rask_check::OperatorTarget,
        receiver: Value,
        args: Vec<Value>,
    ) -> Option<Result<Value, RuntimeError>> {
        // OR12: a `@builtin` conformance has no body — it says what the pair
        // answers with and leaves the arithmetic to the layer below, which has
        // it already.
        if target.builtin {
            return None;
        }
        let ty = Self::nominal_type_name(&receiver)
            .or_else(|| Self::runtime_type_name(&receiver))?;
        let mut names = vec![target.method.clone()];
        // A bare `T: Mul` bound files the method under the parameter's own name
        // (`mul$T`). The argument in hand is what it stands for.
        if let Some(rhs) = &target.rhs {
            if let Some(arg) = args.first().and_then(Self::runtime_type_name) {
                if &arg != rhs {
                    names.push(format!("{}${}", target.operator, arg));
                }
            }
        }
        for name in names {
            match self.call_rask_method(&ty, &name, receiver.clone(), args.clone(), None) {
                Err(RuntimeError::NoSuchMethod { .. }) => {}
                other => return Some(other),
            }
        }
        None
    }

    /// Does the stdlib declare `type_name.method` with a Rask body, not one
    /// whose body lives in the backends (`@native`, `@builtin`)? A program's
    /// own methods have their own path below, with the resource bookkeeping
    /// a `take self` needs.
    pub(crate) fn has_rask_body(&self, type_name: &str, method: &str) -> bool {
        rask_stdlib::StubRegistry::load()
            .lookup_method(type_name, method)
            .is_some_and(|m| m.has_body)
            && self
                .methods
                .get(type_name)
                .and_then(|ms| ms.get(method))
                .is_some_and(|f| !f.body_lives_elsewhere())
    }

    pub(crate) fn call_rask_method(
        &mut self,
        type_name: &str,
        method: &str,
        receiver: Value,
        args: Vec<Value>,
        generics: GenericFrame,
    ) -> Result<Value, RuntimeError> {
        let Some(func) = self
            .methods
            .get(type_name)
            .and_then(|ms| ms.get(method))
            .cloned()
            .filter(|f| !f.body_lives_elsewhere())
        else {
            return Err(RuntimeError::NoSuchMethod {
                ty: type_name.to_string(),
                method: method.to_string(),
            });
        };
        let mut all = vec![receiver];
        all.extend(args);
        self.call_method_body(&func, all, generics)
    }

    /// Run a Rask method body, receiver first.
    pub(crate) fn call_method_body(
        &mut self,
        func: &rask_ast::decl::FnDecl,
        args: Vec<Value>,
        generics: GenericFrame,
    ) -> Result<Value, RuntimeError> {
        self.call_function(func, args, generics).map_err(|d| d.error)
    }

    /// A variant of a declared enum, with its index read off the declaration.
    /// Writing the index by hand is how a Rust-built `IoError` ended up with a
    /// tag the enum doesn't give that variant.
    pub(crate) fn enum_variant(
        &self,
        enum_name: &str,
        variant: &str,
        fields: Vec<Value>,
    ) -> Result<Value, RuntimeError> {
        let index = self
            .enums
            .get(enum_name)
            .and_then(|e| e.variants.iter().position(|v| v.name == variant))
            .ok_or_else(|| RuntimeError::TypeError(format!("`{enum_name}` declares no variant `{variant}`")))?;
        Ok(Value::Enum {
            name: enum_name.to_string(),
            variant: variant.to_string(),
            fields: fields.into(),
            variant_index: index as u32,
            origin: None,
            type_args: None,
        })
    }

    /// Call a Rask `extend`-block function that takes no `self` —
    /// `json.parse(text)`, and anything else where the Rust layer wants the
    /// Rask body rather than a second copy of it.
    pub(crate) fn call_rask_static(
        &mut self,
        type_name: &str,
        method: &str,
        args: Vec<Value>,
    ) -> Result<Value, RuntimeError> {
        let Some(func) = self
            .methods
            .get(type_name)
            .and_then(|ms| ms.get(method))
            .cloned()
            .filter(|f| !f.body_lives_elsewhere())
        else {
            return Err(RuntimeError::NoSuchMethod {
                ty: type_name.to_string(),
                method: method.to_string(),
            });
        };
        self.call_function(&func, args, None).map_err(|d| d.error)
    }
    /// Helper to extract an i128 from args.
    pub(crate) fn expect_int128(&self, args: &[Value], idx: usize) -> Result<i128, RuntimeError> {
        match args.get(idx) {
            Some(Value::Int128(n)) => Ok(*n),
            // A narrower operand widens into the 128-bit one. `a * 2` writes the
            // 2 as an ordinary literal, and requiring an `Int128` on both sides
            // reported "expected i128, got i64" for arithmetic the checker had
            // already accepted (#762).
            Some(Value::Int(n, _)) => Ok(*n as i128),
            Some(v) => Err(RuntimeError::TypeError(format!(
                "expected i128, got {}",
                v.type_name()
            ))),
            None => Err(RuntimeError::ArityMismatch {
                expected: idx + 1,
                got: args.len(),
            }),
        }
    }

    /// Helper to extract a u128 from args.
    pub(crate) fn expect_uint128(&self, args: &[Value], idx: usize) -> Result<u128, RuntimeError> {
        match args.get(idx) {
            Some(Value::Uint128(n)) => Ok(*n),
            // A narrower operand widens, as for `expect_int128`. A negative one
            // has no u128 to widen into, so it stays an error rather than
            // wrapping to something enormous.
            Some(Value::Int(n, _)) if *n >= 0 => Ok(*n as u128),
            Some(v) => Err(RuntimeError::TypeError(format!(
                "expected u128, got {}",
                v.type_name()
            ))),
            None => Err(RuntimeError::ArityMismatch {
                expected: idx + 1,
                got: args.len(),
            }),
        }
    }

    /// Check if a value is truthy.
    pub(crate) fn is_truthy(&self, val: &Value) -> bool {
        match val {
            Value::Bool(b) => *b,
            Value::Unit => false,
            Value::Int(0, _) => false,
            _ => true,
        }
    }


    /// Handle ctx.step(name, inputs, body) — incremental build step.
    /// Hashes input files, skips if unchanged since last run.
    fn call_build_step(&mut self, args: Vec<Value>) -> Result<Value, RuntimeError> {
        use crate::build_context;

        if args.len() != 3 {
            return Err(RuntimeError::Generic(format!(
                "step expects 3 args (name, inputs, body), got {}", args.len()
            )));
        }

        let name = match &args[0] {
            Value::String(s) => s.lock().unwrap().clone(),
            _ => return Err(RuntimeError::TypeError("step: name must be string".into())),
        };

        let inputs: Vec<String> = match &args[1] {
            Value::Vec(v) => {
                let items = v.lock().unwrap();
                items.iter().map(|item| match item {
                    Value::String(s) => Ok(s.lock().unwrap().clone()),
                    _ => Err(RuntimeError::TypeError("step: inputs must be Vec<string>".into())),
                }).collect::<Result<Vec<_>, _>>()?
            }
            _ => return Err(RuntimeError::TypeError("step: inputs must be Vec<string>".into())),
        };

        let closure = args[2].clone();
        if !matches!(closure, Value::Closure { .. }) {
            return Err(RuntimeError::TypeError("step: body must be a closure".into()));
        }

        let state = self.build_state.as_ref().ok_or_else(|| {
            RuntimeError::Generic("step() used outside build script".into())
        })?;

        // ST1: a step whose inputs hash as they did when it last succeeded
        // doesn't run again.
        let cached = match &state.step_cache_dir {
            Some(cache_dir) => {
                let current = build_context::hash_inputs(&state.package_dir, &inputs, &state.tool_versions)
                    .map_err(RuntimeError::Generic)?;
                if build_context::load_step_hash(cache_dir, &name) == Some(current) {
                    return Ok(Value::ok(Value::Unit));
                }
                Some((cache_dir.clone(), current))
            }
            None => None,
        };

        // The body's own `void or Error` is the step's.
        let result = self.call_value(closure, Vec::new())?;
        let failed = matches!(&result, Value::Enum { name, variant, .. } if name == "Result" && variant == "Err");
        // A body that ran off its end gave back nothing; that's success.
        let result = match result {
            r @ Value::Enum { .. } if matches!(&r, Value::Enum { name, .. } if name == "Result") => r,
            _ => Value::ok(Value::Unit),
        };
        if let (Some((cache_dir, hash)), false) = (cached, failed) {
            let _ = build_context::save_step_hash(&cache_dir, &name, hash);
        }
        Ok(result)
    }
}

#[cfg(test)]
impl Interpreter {
    /// Check if a method dispatches (doesn't return NoSuchMethod).
    /// A panic from inside a match arm counts as "implemented" — the method
    /// was dispatched, it just has a bug with arg handling.
    pub(crate) fn has_method_dispatch(&mut self, value: Value, method: &str) -> bool {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.call_method(value, method, vec![], None)
        }));
        !matches!(result, Ok(Err(RuntimeError::NoSuchMethod { .. })))
    }

    /// Does the Rust layer answer this method itself, without falling back to
    /// a Rask body?
    pub(crate) fn has_rust_method(&mut self, value: Value, method: &str) -> bool {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.call_primitive_method(value, method, vec![], None)
        }));
        !matches!(result, Ok(Err(RuntimeError::NoSuchMethod { .. })))
    }

    /// Check if a module method is recognized by the interpreter dispatch.
    /// Uses name-only matching — never executes the method body — so it
    /// won't block on I/O (stdin, network, etc.).
    pub(crate) fn has_module_dispatch(
        &self,
        module: &crate::value::ModuleKind,
        method: &str,
    ) -> bool {
        use crate::value::ModuleKind::*;
        match module {
            Fs => matches!(method,
                "read_text" | "read_bytes" | "read_lines" | "write_text" | "write_bytes"
                | "append_text" | "exists" | "open_handle" | "create_handle" | "absolute_path"
                | "remove_file" | "create_dir" | "create_dir_all"
                | "rename" | "copy" | "current_dir" | "home_dir"
                | "stat_load" | "loaded_size" | "loaded_mtime" | "loaded_atime"
                | "read_dir_names" | "remove_dir_raw" | "kind_raw" | "open_with_handle"
            ),
            Io => matches!(method, "read_line"),
            Net => matches!(method, "listen_handle" | "connect_handle"),
            Time => matches!(method, "sleep"),
            Random => matches!(method, "u64" | "f32" | "f64" | "i64" | "bool" | "range" | "shuffle" | "choice"),
            Math => matches!(method,
                "sin" | "cos" | "tan" | "asin" | "acos" | "atan" | "atan2"
                | "exp" | "ln" | "log2" | "log10"
                | "hypot" | "to_radians" | "to_degrees"
            ),
            Os | Std => matches!(method,
                "env" | "env_or" | "set_env" | "remove_env" | "env_vars"
                | "args" | "exit" | "pid" | "platform" | "arch"
            ),
            // No "parse": the grammar is `json.parse` in stdlib/json.rk now, and
            // the Rust parser here is only still reachable through the typed
            // `decode`, where the shape comes from a struct declaration.
            Json => matches!(method,
                "encode" | "encode_pretty" | "to_value" | "decode"
            ),
            Path => false, // Path module has no module-level methods
            Async => matches!(method, "cancelled"),
            Thread => matches!(method, "Thread" | "ThreadPool"),
            Http | Cli => false,
            Env => matches!(method, "var" | "vars"),
            Reflect => false,
        }
    }
}


impl Interpreter {
    /// What a closure call hands back, given how its body ended. Call it
    /// before leaving the closure: the body's type is read in its frame.
    ///
    /// A `try` that left hands back the error, already the result's shape.
    /// Otherwise the value takes the optional layers the closure's type
    /// declares beyond what the returned expression's type has (`|k| -> i64?
    /// { return k }` hands back `some(k)`, #2044), and in a `T or E` closure a
    /// bare value is the success side. The same rules a function's declared
    /// return applies.
    pub(crate) fn closure_outcome(
        &mut self,
        body: &rask_ast::expr::Expr,
        ended: Result<Value, RuntimeError>,
        ret: crate::value::ClosureRet,
    ) -> Result<Value, RuntimeError> {
        let (value, have) = match ended {
            // A body the checker put on the error side, as it does a `return`
            // (#2021): `|x| Bad(code: x)` in a `func(i64) -> i64 or Bad` slot.
            Ok(v) if self.err_returns.contains(&body.id) => return Ok(Value::err(v)),
            Ok(v) => (v, self.static_option_depth(body)),
            Err(RuntimeError::Return(v)) => (v, self.returned_depth.take()),
            Err(RuntimeError::TryError(v)) => return Ok(v),
            Err(e) => return Err(e),
        };
        if ret.wraps_ok && matches!(&value, Value::Enum { name, .. } if name == "Result") {
            return Ok(value);
        }
        let value = match ret.layers {
            Some(want) => {
                let have = have.unwrap_or_else(|| super::call::option_depth(&value));
                (have..want).fold(value, |v, _| Value::some(v))
            }
            None => value,
        };
        Ok(if ret.wraps_ok { Value::ok(value) } else { value })
    }
}
