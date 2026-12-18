// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Shared<T> and Mutex<T> methods — sync primitive wrappers.
//!
//! Layer: RUNTIME — RwLock/Mutex require OS synchronization primitives.

use std::sync::{Arc, Mutex, RwLock};

use crate::interp::{Interpreter, RuntimeError};
use crate::value::Value;

impl Interpreter {
    /// Handle Shared<T> instance methods.
    pub(crate) fn call_shared_method(
        &mut self,
        shared: &Arc<RwLock<Value>>,
        method: &str,
        args: Vec<Value>,
    ) -> Result<Value, RuntimeError> {
        match method {
            // Shared<T>.read() -> T  (inline access, E5/R5)
            // Returns a snapshot — lock held only during clone.
            // For aggregate types (Struct, Vec, etc.), clone shares the Arc,
            // so subsequent field access operates on shared data.
            "read" if args.is_empty() => {
                let guard = crate::read_waiting(shared).map_err(|e| {
                    RuntimeError::Panic(format!("Shared.read: lock poisoned: {}", e))
                })?;
                Ok(guard.clone())
            }
            // Shared<T>.write() -> T  (inline access, E5/R5)
            // Returns a snapshot for inline mutation. Aggregate types share
            // through Arc, so field mutations go to the shared data.
            "write" if args.is_empty() => {
                let guard = crate::write_waiting(shared).map_err(|e| {
                    RuntimeError::Panic(format!("Shared.write: lock poisoned: {}", e))
                })?;
                Ok(guard.clone())
            }
            // Shared<T>.try_read(|T| -> R) -> Option<R>  (non-blocking, R3)
            "try_read" => {
                let closure = args.into_iter().next().ok_or(RuntimeError::ArityMismatch {
                    expected: 1,
                    got: 0,
                })?;
                match shared.try_read() {
                    // The lock is held for the closure, as native holds it.
                    Ok(guard) => {
                        let result = self.call_closure_with_arg(&closure, guard.clone())?;
                        drop(guard);
                        Ok(Value::some(result))
                    }
                    Err(_) => Ok(Value::none()),
                }
            }
            // Shared<T>.try_write(|T| -> R) -> Option<R>  (non-blocking, R3)
            "try_write" => {
                let closure = args.into_iter().next().ok_or(RuntimeError::ArityMismatch {
                    expected: 1,
                    got: 0,
                })?;
                match shared.try_write() {
                    // `f`'s answer is the call's, not the box's new value.
                    // What `f` left in its `mutate` parameter is the new
                    // payload, also when it then failed.
                    Ok(mut guard) => {
                        let (result, written) = self.call_closure_keeping_arg(closure, vec![guard.clone()]);
                        if let Some(new) = written {
                            *guard = new;
                        }
                        drop(guard);
                        Ok(Value::some(result?))
                    }
                    Err(_) => Ok(Value::none()),
                }
            }
            // The single-expression shorthands, under every strategy.
            "get" | "take" if args.is_empty() => {
                let guard = crate::read_waiting(shared).map_err(|e| {
                    RuntimeError::Panic(format!("Shared.get: lock poisoned: {}", e))
                })?;
                Ok(guard.clone())
            }
            // Arity is checked in the body, not the arm: a guard here turns a
            // wrong-arity call into "no such method", which is both a worse
            // message and a drift-test failure.
            "set" | "replace" => {
                let Some(value) = args.into_iter().next() else {
                    return Err(RuntimeError::ArityMismatch { expected: 1, got: 0 });
                };
                let mut guard = crate::write_waiting(shared).map_err(|e| {
                    RuntimeError::Panic(format!("Shared.{}: lock poisoned: {}", method, e))
                })?;
                let old = std::mem::replace(&mut *guard, value);
                Ok(if method == "replace" { old } else { Value::Unit })
            }
            "clone" => Ok(Value::Shared(Arc::clone(shared))),
            _ => Err(RuntimeError::NoSuchMethod {
                ty: "Shared".to_string(),
                method: method.to_string(),
            }),
        }
    }

    /// Inline sync access helper — acquires the appropriate lock and returns
    /// a clone of the inner value. Used by assign_target for field assignment
    /// through .write()/.lock()/.read() chains.
    pub(crate) fn call_inline_sync_access(
        &mut self,
        receiver: &Value,
        method: &str,
    ) -> Result<Value, RuntimeError> {
        match (receiver, method) {
            (Value::Shared(s), "read") => {
                let guard = crate::read_waiting(s).map_err(|e| {
                    RuntimeError::Panic(format!("Shared.read: lock poisoned: {}", e))
                })?;
                Ok(guard.clone())
            }
            (Value::Shared(s), "write") => {
                let guard = crate::write_waiting(s).map_err(|e| {
                    RuntimeError::Panic(format!("Shared.write: lock poisoned: {}", e))
                })?;
                Ok(guard.clone())
            }
            // `Shared<T, Local>` is a cell: no lock to take, and both verbs
            // answer (conc.sync/SH5). Without this arm the inline chain — the
            // one `shared.write().field = v` takes — reported "invalid inline
            // sync access: .write() on Cell" for every `Local` box (#1232).
            (Value::Cell(c), "read") | (Value::Cell(c), "write") => {
                let guard = c.lock().map_err(|e| {
                    RuntimeError::Panic(format!("Shared.{}: lock poisoned: {}", method, e))
                })?;
                Ok(guard.clone())
            }
            // `Shared<T, Mutex>` is a mutex, and it answers to `read` and
            // `write` too — which lock a verb takes is the strategy's business
            // (SH5), and under `Mutex` both take the exclusive one.
            (Value::RaskMutex(m), "read" | "write") => {
                let guard = crate::lock_waiting(m).map_err(|e| {
                    RuntimeError::Panic(format!("Shared.{}: lock poisoned: {}", method, e))
                })?;
                Ok(guard.clone())
            }
            _ => Err(RuntimeError::TypeError(format!(
                "inline sync access: .{}() not supported on {}",
                method, receiver.type_name()
            ))),
        }
    }

    /// Execute a closure with one argument, returning the closure's result.
    pub(crate) fn call_closure_with_arg(
        &mut self,
        closure: &Value,
        arg: Value,
    ) -> Result<Value, RuntimeError> {
        match closure {
            Value::Closure {
                params,
                body,
                captured_env,
                lent,
                carried,
                generics,
                ret,
                ..
            } => {
                self.enter_closure(captured_env, lent, carried.is_empty(), generics);
                if let Some(param_name) = params.first() {
                    self.env.define(param_name.clone(), arg);
                }
                let result = self.eval_expr(body).map_err(|diag| diag.error);
                let value = self.closure_outcome(body, result, *ret);
                self.leave_closure();
                value
            }
            _ => Err(RuntimeError::TypeError(format!(
                "expected closure, found {}",
                closure.type_name()
            ))),
        }
    }

    /// Execute a closure with no arguments, returning the closure's result.
    pub(crate) fn call_closure_no_args(
        &mut self,
        closure: &Value,
    ) -> Result<Value, RuntimeError> {
        match closure {
            Value::Closure {
                params,
                body,
                captured_env,
                lent,
                carried,
                generics,
                ret,
                ..
            } => {
                if !params.is_empty() {
                    return Err(RuntimeError::TypeError(format!(
                        "expected zero-argument closure, got closure with {} parameter(s)",
                        params.len()
                    )));
                }

                self.enter_closure(captured_env, lent, carried.is_empty(), generics);
                let result = self.eval_expr(body).map_err(|diag| diag.error);
                let value = self.closure_outcome(body, result, *ret);
                self.leave_closure();
                value
            }
            _ => Err(RuntimeError::TypeError(format!(
                "expected closure, found {}",
                closure.type_name()
            ))),
        }
    }

    /// `Shared<T, Mutex>` methods.
    pub(crate) fn call_mutex_method(
        &mut self,
        mutex: &Arc<Mutex<Value>>,
        method: &str,
        args: Vec<Value>,
    ) -> Result<Value, RuntimeError> {
        match method {
            "try_read" | "try_write" => {
                let closure = args.into_iter().next().ok_or(RuntimeError::ArityMismatch {
                    expected: 1,
                    got: 0,
                })?;
                match mutex.try_lock() {
                    // The lock is held for the closure, as native holds it.
                    // `try_write` lends the payload `mutate`: what the closure
                    // left in its parameter is the new payload.
                    Ok(mut guard) => {
                        let (result, written) = self.call_closure_keeping_arg(closure, vec![guard.clone()]);
                        if let Some(new) = written.filter(|_| method == "try_write") {
                            *guard = new;
                        }
                        drop(guard);
                        Ok(Value::some(result?))
                    }
                    Err(_) => Ok(Value::none()),
                }
            }
            // `read`/`write` on the `Mutex` strategy both take the one lock it
            // has — slower than `Readers` would be there, never wrong (SH5).
            "read" | "write" if args.is_empty() => {
                let guard = crate::lock_waiting(mutex).map_err(|e| {
                    RuntimeError::Panic(format!("Shared.write: lock poisoned: {}", e))
                })?;
                Ok(guard.clone())
            }
            "get" | "take" if args.is_empty() => {
                let guard = crate::lock_waiting(mutex).map_err(|e| {
                    RuntimeError::Panic(format!("Shared.get: lock poisoned: {}", e))
                })?;
                Ok(guard.clone())
            }
            "set" | "replace" => {
                let Some(value) = args.into_iter().next() else {
                    return Err(RuntimeError::ArityMismatch { expected: 1, got: 0 });
                };
                let mut guard = crate::lock_waiting(mutex).map_err(|e| {
                    RuntimeError::Panic(format!("Shared.{}: lock poisoned: {}", method, e))
                })?;
                let old = std::mem::replace(&mut *guard, value);
                Ok(if method == "replace" { old } else { Value::Unit })
            }
            "clone" => Ok(Value::RaskMutex(Arc::clone(mutex))),
            _ => Err(RuntimeError::NoSuchMethod {
                ty: "Mutex".to_string(),
                method: method.to_string(),
            }),
        }
    }

}
