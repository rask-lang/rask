// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! The interpreter implementation.
//!
//! This is a tree-walk interpreter that directly evaluates the AST.
//! After desugaring, arithmetic operators become method calls (a + b → a.add(b)),
//! so the interpreter implements these methods on primitive types.

use std::collections::HashMap;
use indexmap::IndexMap;
use std::sync::{Arc, Mutex};
use std::sync::mpsc;

mod register;
mod monomorphize;
mod call;
mod exec_stmt;
mod assign;
mod eval_expr;
mod pattern;
mod collections;
mod map_keys;
mod format;
mod operators;
pub(crate) mod overflow;
pub(crate) mod dispatch;
mod transmute;
pub(crate) mod union_bits;

use rask_ast::decl::{BenchmarkDecl, Decl, EnumDecl, FnDecl, StructDecl, TestDecl};
use rask_ast::Span;
use rask_ast::ty::TypeExpr;

use crate::env::Environment;
use crate::resource::ResourceTracker;
use crate::value::{GenericFrame, Value};


/// A `Range<T>` value: the stdlib struct `stdlib/range.rk` declares, which is
/// also what native builds for a range literal.
///
/// It used to be a `Value::Range` variant of its own, which meant a range had
/// no fields to read and so no way to carry the sequence surface — every
/// adapter and terminal on a range had to be a compiler special case, and none
/// were (#920). `step` is a magnitude here; `descending` carries the sign.
pub(crate) fn range_value(
    start: i64,
    end: i64,
    inclusive: bool,
    step: i64,
    descending: bool,
    bounded: bool,
) -> Value {
    range_struct(
        Value::int(start),
        Value::int(end),
        Value::int(step),
        inclusive,
        descending,
        bounded,
    )
}

/// A `Range<T>` whose fields are already values of `T`. The 128-bit integers
/// don't fit the `i64` fields [`range_value`] builds, so their ranges come
/// through here and the loop walks them with the stdlib's `as_sequence`.
pub(crate) fn range_struct(
    start: Value,
    end: Value,
    stride: Value,
    inclusive: bool,
    descending: bool,
    bounded: bool,
) -> Value {
    let mut fields = IndexMap::new();
    fields.insert("start".to_string(), start);
    fields.insert("end".to_string(), end);
    fields.insert("stride".to_string(), stride);
    fields.insert("inclusive".to_string(), Value::Bool(inclusive));
    fields.insert("descending".to_string(), Value::Bool(descending));
    fields.insert("bounded".to_string(), Value::Bool(bounded));
    Value::Struct(Arc::new(Mutex::new(crate::value::StructData {
        name: "Range".to_string(),
        fields,
        resource_id: None,
        type_args: None,
    })))
}

/// Whether `v` is a `Range` struct, of any element type.
pub(crate) fn is_range(v: &Value) -> bool {
    matches!(v, Value::Struct(s) if s.lock().unwrap().name == "Range")
}

/// The five fields a range's loop and slice paths read, or `None` when the
/// value isn't a range.
pub(crate) fn as_range(v: &Value) -> Option<(i64, i64, bool, i64, bool, bool)> {
    let Value::Struct(s) = v else { return None };
    let guard = s.lock().unwrap();
    if guard.name != "Range" {
        return None;
    }
    let int = |name: &str| match guard.fields.get(name) {
        Some(Value::Int(n, _)) => Some(*n),
        _ => None,
    };
    let flag = |name: &str| matches!(guard.fields.get(name), Some(Value::Bool(true)));
    Some((
        int("start")?,
        int("end")?,
        flag("inclusive"),
        int("stride")?,
        flag("descending"),
        flag("bounded"),
    ))
}

/// Declarations collected during registration.
struct RegisteredProgram {
    entry_fn: Option<FnDecl>,
    tests: Vec<TestDecl>,
    benchmarks: Vec<BenchmarkDecl>,
    test_fns: Vec<FnDecl>,
}

/// Result of running a single test.
#[derive(Debug)]
pub struct TestResult {
    pub name: String,
    pub passed: bool,
    pub duration: std::time::Duration,
    pub errors: Vec<String>,
    /// Test was skipped via skip("reason")
    pub skipped: Option<String>,
    /// Whatever the body printed. Captured per-test rather than written straight
    /// through, so the CLI can show it under the test that produced it — and so
    /// both backends render it the same way (#612).
    pub output: String,
}

/// Result of running a single benchmark.
#[derive(Debug)]
pub struct BenchmarkResult {
    pub name: String,
    pub iterations: u64,
    pub total: std::time::Duration,
    pub min: std::time::Duration,
    pub max: std::time::Duration,
    pub mean: std::time::Duration,
    pub median: std::time::Duration,
    /// Why the body stopped, when it did. Every pass used to discard its
    /// result, so a body that panicked or divided by zero still produced a row
    /// of min/max/mean/median measuring how long it took to fail — printed next
    /// to the ones that worked (#1182). There was nowhere to put the reason
    /// either, which is what this is.
    pub error: Option<String>,
}

/// The tree-walk interpreter.
pub struct Interpreter {
    /// Variable bindings (scoped).
    pub(crate) env: Environment,
    /// Function declarations, one entry per declaration. The key is the
    /// function's name, except that a stdlib function sharing a name with a
    /// program one goes by `name~std` (#1706).
    functions: HashMap<String, Arc<FnDecl>>,
    /// Template copies (`rask-template`) by the template's id, each with the
    /// instance arguments it was written out for, as reflection spells them.
    template_copies: HashMap<rask_ast::NodeId, Vec<(Vec<rask_types::TypeBinding>, Arc<FnDecl>)>>,
    /// The checker's table of copies: copy function id → (template id, the
    /// instance's arguments). `register_declarations` indexes it by template.
    copies_of: HashMap<rask_ast::NodeId, (rask_ast::NodeId, Vec<rask_types::TypeBinding>)>,
    /// Each function declaration's key in `functions`.
    function_keys: HashMap<rask_ast::NodeId, String>,
    /// A name the checker resolved to a function → that function's
    /// declaration. What a name calls is this, not how it's spelled.
    named_functions: HashMap<rask_ast::NodeId, rask_ast::NodeId>,
    /// Enum declarations by name.
    pub(crate) enums: HashMap<String, Arc<EnumDecl>>,
    /// Struct declarations by name (for @resource checking).
    pub(crate) struct_decls: HashMap<String, StructDecl>,
    /// Union declarations by name: a read of a member that isn't the live one
    /// reinterprets the live one's bytes (mem.unsafe/UN2).
    pub(crate) union_decls: HashMap<String, rask_ast::decl::UnionDecl>,
    /// Where the innermost `call_function` failed, when one did.
    ///
    /// The method-dispatch path hands back a bare `RuntimeError`, so a
    /// diagnostic rebuilt at the call site gets the call site's own span — and
    /// a panic several frames down was reported at the outermost call in
    /// `main` (#1110). Taken and restored around each call, never read as
    /// ambient state.
    pub(crate) failed_call_span: Option<Span>,
    /// `RASK_RUNTIME_CHECKS`: report a linear value still live at scope exit.
    pub(crate) runtime_checks: bool,
    /// The whole declaration list, kept so a layout can be computed from it.
    ///
    /// `reflect.fields<T>()` reports each field's offset and size, and there was
    /// nothing here to compute them from — the interpreter answered 0 for both
    /// while native answered the truth (#1104). `rask_layout::compute_struct_layout`
    /// wants a `Decl`, and `struct_decls` holds the `StructDecl` inside one.
    pub(crate) type_decls: Vec<Decl>,
    /// Nominal newtype name → what it wraps, as written.
    ///
    /// `type NodeId = u64` is transparent to everything except the type checker,
    /// so nothing here needed the target until `reflect.is_flat` had to follow
    /// it — a newtype over a primitive is flat, and answering "not declared" made
    /// it not (#791).
    pub(crate) nominal_targets: HashMap<String, rask_ast::ty::TypeExpr>,
    /// `type alias X = Y` — the transparent kind, which is the same type under
    /// another spelling. An instance call takes its prefix from the receiver's
    /// *value*, so the alias is long gone by then; a static call takes it from
    /// the spelling, and `Zwibble.make(7)` found nothing named `Zwibble` in
    /// scope. Resolved through here before the static-call path reads the name
    /// (#998).
    pub(crate) transparent_aliases: HashMap<String, String>,
    /// Module consts whose value folds (`comptime_if::const_facts`). A
    /// `comptime if` in a `comptime for` can compare against one, as native
    /// folds it.
    pub(crate) const_facts: Arc<HashMap<String, rask_ast::comptime_if::Fact>>,
    /// Monomorphized struct declarations (e.g., "Buffer<i32, 256>" -> concrete struct).
    monomorphized_structs: HashMap<String, StructDecl>,
    /// Methods from extend blocks (type_name -> method_name -> FnDecl).
    pub(crate) methods: HashMap<String, HashMap<String, Arc<FnDecl>>>,
    /// Linear resource tracker.
    pub(crate) resource_tracker: ResourceTracker,
    /// Optional output buffer for capturing stdout (used in tests).
    pub(crate) output_buffer: Option<Arc<Mutex<String>>>,
    /// The `using ThreadPool` block this code runs under. Not a variable:
    /// a job's closure carries off only what it names, and lost it.
    pub(crate) thread_pool: Option<Arc<crate::value::ThreadPoolInner>>,
    /// Command-line arguments passed to the program.
    pub(crate) cli_args: Vec<String>,
    /// Build script state (set when running via `run_build`).
    pub(crate) build_state: Option<crate::build_context::BuildState>,
    /// The program's files by `Span::file_id`, for error origins (ER15) and
    /// panic locations.
    pub(crate) sources: Arc<rask_ast::SourceMap>,
    /// Static expression types from the checker, keyed by NodeId. Used to
    /// recover integer widths for overflow checking (type.overflow). Empty
    /// when types weren't supplied (e.g. comptime pre-check paths).
    pub(crate) node_types: HashMap<rask_ast::NodeId, rask_types::Type>,
    /// CM1: closure literals that outlive the frame that built them, from the
    /// ownership pass. Those snapshot their captures; the rest share the live
    /// slots so a write reaches the enclosing variable (MC4).
    pub(crate) escaping_closures: std::collections::HashSet<rask_ast::NodeId>,
    /// ctrl.ensure/C1: the ensures each expression cancels by consuming what
    /// they clean up (`rask_check::ensure_cancels`).
    pub(crate) ensure_cancels: Arc<HashMap<rask_ast::NodeId, Vec<rask_ast::NodeId>>>,
    /// Ensures cancelled since they were last scheduled.
    pub(crate) cancelled_ensures: std::collections::HashSet<rask_ast::NodeId>,
    /// What each closure literal captures (ownership's answer).
    pub(crate) closure_captures: Arc<HashMap<rask_ast::NodeId, Vec<String>>>,
    /// Reads that hand a binding to a new owner, and the captures each
    /// carrying closure takes (ownership's `moving_reads`/`moved_captures`).
    /// The slot is emptied there, so the old name stops holding what moved:
    /// a channel end closes when its last owner is done with it (#2037).
    pub(crate) moving_reads: Arc<std::collections::HashSet<rask_ast::NodeId>>,
    pub(crate) moved_captures: Arc<HashMap<rask_ast::NodeId, Vec<String>>>,
    /// Slots read by a moving read whose hand-over hasn't happened yet. A
    /// call empties the ones its arguments queued once they all evaluated; a
    /// statement empties the rest when it completes and drops them when it
    /// leaves early, so `eat(c, try fails())` leaves `c` in place for its
    /// ensure.
    pub(crate) pending_moves: Vec<crate::env::Slot>,
    /// Closures that captured a link or a `Local` box (#1356).
    pub(crate) task_bound_closures: std::collections::HashSet<rask_ast::NodeId>,
    /// Closures in a generic body, with each capture whose type mentions a
    /// type parameter. Task-bound if one of those types, with the running
    /// call's type arguments filled in, holds a link or is a `Local` box.
    pub(crate) generic_closure_captures: Arc<HashMap<rask_ast::NodeId, Vec<(String, rask_types::Type)>>>,
    /// The checker's type table, for asking whether a type may cross tasks.
    pub(crate) types: Arc<rask_check::TypeTable>,
    /// What each generic call's type parameters resolved to, keyed by the call.
    /// Written in the caller's own terms: inside `wrap<U>`, `keep(u)` records
    /// `T = U`, so the caller's frame is substituted in before it's used.
    pub(crate) call_type_args: Arc<HashMap<rask_ast::NodeId, Vec<rask_types::TypeBinding>>>,
    /// The concrete type arguments of the function or closure body running
    /// now, innermost last. A frame is pushed for every call, `None` for a
    /// body with nothing generic in it, so only the top one is ever read: a
    /// body sees its own type parameters, not its caller's.
    ///
    /// A closure carries the frame it was built under and pushes it when
    /// called, because it can run after the generic call that built it has
    /// returned, or on another task.
    pub(crate) generic_frames: Vec<GenericFrame>,
    /// Optional layers the checker gave the expression the last `return`
    /// handed back, for the call to widen it to the declared return type.
    /// Every `return` sets it, so the call that catches one reads its own.
    pub(crate) returned_depth: Option<usize>,
    /// `(type, method)` → its `extend` header's target arguments as written
    /// (`["(K, V)"]` for `extend Pairs<(K, V)>`), for a header that has any. A
    /// method call matches them against the receiver's type.
    pub(crate) extend_header_patterns: HashMap<(String, String), Vec<rask_ast::ty::TypeExpr>>,
    /// XC4/XC5: which package each source file belongs to, and which `extend`
    /// blocks carry their package in the method name because the block is on a
    /// type that package doesn't own.
    ///
    /// Native puts the package in the symbol; a tree-walker has no symbols, so
    /// it keys the method the same way and answers a call from whichever
    /// package is currently executing. Both empty outside a package build.
    pub(crate) file_packages: HashMap<u16, String>,
    pub(crate) conformance_disambiguation: HashMap<rask_ast::NodeId, String>,
    /// OR4: each `implements` block's interface by its own name (the checker's).
    pub(crate) conformance_interfaces: HashMap<rask_ast::NodeId, String>,
    /// The package whose function is running, innermost last.
    pub(crate) package_stack: Vec<Option<String>>,
    /// OR1: operator calls the checker resolved to a conformance, so `2.0 * m`
    /// runs the `f64 implements Mul<Meters>` body instead of asking the float
    /// layer to multiply a struct.
    pub(crate) operator_targets: HashMap<rask_ast::NodeId, rask_check::OperatorTarget>,
    /// What the checker resolved each pattern to. A bare `Idle` tested
    /// against a `State?` names `State.Idle`; only the checker knows that.
    pub(crate) pattern_targets: Arc<HashMap<rask_ast::NodeId, rask_types::PatternTarget>>,
    /// type.primitives/L9: literals their type builds (`TypedProgram::literal_conversions`).
    pub(crate) literal_conversions: HashMap<rask_ast::NodeId, rask_check::LiteralConversion>,
    /// type.generics/GT7: calls through a bound naming a generic interface.
    pub(crate) conformance_calls: HashMap<rask_ast::NodeId, rask_check::ConformanceCall>,
    /// Nested Rask calls currently on the host stack.
    ///
    /// An interpreted call costs about 30 KB of Rust stack — `eval_expr` is one
    /// match with 80 arms and Rust sizes the frame for the union of every arm's
    /// locals — so the host stack runs out at a few hundred Rask frames. It used
    /// to run out by overflowing: SIGABRT, no message, no exit code (#759).
    /// Counted here so the limit is reported instead.
    pub(crate) call_depth: usize,
    /// A stack overflow is unwinding: the ensures it runs get the segments
    /// past the cap, as native's get the reserve below its stack limit.
    pub(crate) overflow_unwinding: bool,
    /// ER31a: `try` sites whose error the checker decided to wrap in a variant
    /// of the enclosing function's error enum, keyed by the `try` expression.
    pub(crate) error_wraps: HashMap<rask_ast::NodeId, rask_types::ErrorWrap>,
    /// ER14a: `??` sites that keep the optional shape instead of unwrapping.
    pub(crate) fallback_keeps_shape: std::collections::HashSet<rask_ast::NodeId>,
    /// ER9: `return` values that go to the error side (`TypedProgram::err_returns`).
    pub(crate) err_returns: std::collections::HashSet<rask_ast::NodeId>,
    /// struct.c-interop/PP4: each call of a C macro, as the checker typed it.
    /// Computed here directly; no C compiler is involved.
    pub(crate) c_macro_calls: HashMap<rask_ast::NodeId, rask_c_parse::cexpr::MacroCall>,
    /// ER16a: `try` node → the postfix-chain step it attaches to, when that
    /// isn't the operand itself. `try read_file(p).len()` propagates at the
    /// call and hands `.len()` the payload.
    pub(crate) try_chain_placement: HashMap<rask_ast::NodeId, rask_ast::NodeId>,
    /// ER22: the type `else as e` binds, keyed by the `if … is` node.
    pub(crate) else_binding_types: HashMap<rask_ast::NodeId, rask_types::Type>,
    /// ER16a: the `try` whose propagation is still owed, and the step it waits
    /// for. Armed when a `try` node is evaluated, discharged at that step.
    pub(crate) pending_try_step: Option<(rask_ast::NodeId, rask_ast::NodeId)>,
    /// The caller's place behind each `mutate` argument of the call about to
    /// start, so the callee binds that place instead of a copy.
    pub(crate) lent_args: Option<LentArgs>,
    /// The `for` loops currently driving a `Sequence<T>`, innermost last
    /// (type.sequence/SEQ6). A `SequenceYield` builtin call runs the top
    /// frame's body; nesting works because each frame is pushed by its own loop.
    pub(crate) yield_stack: Vec<YieldFrame>,
}

/// The caller's places behind a call's `mutate` arguments, per parameter
/// index (self is 0 for a method): a variable, a field, an element or a map
/// entry (`env::Slot`).
///
/// A `mutate` parameter is the caller's place, not a copy of it
/// (mem.parameters/PM2). Copy-in at the call and copy-back at the return look
/// the same until something writes after the return: a `Sequence` built from
/// the parameter runs when a terminal drives it, long after the callee
/// returned, and its writes landed on the copy (#1324, #1489). Binding the
/// place makes the write the caller's whenever it happens.
///
/// Handed over through a field because the call machinery between the call
/// site and the binding passes values only. `callee` and `depth` pin it to
/// the call it was made for: a builtin running user code of its own in
/// between (`sort` calling `compare`) must not pick it up.
pub(crate) struct LentArgs {
    pub(crate) depth: usize,
    pub(crate) callee: String,
    pub(crate) slots: Vec<Option<crate::env::Slot>>,
    /// Optional layers the checker gave each argument's expression, so the
    /// callee widens by type rather than by what the value carries (#2044).
    pub(crate) depths: Vec<Option<usize>>,
}

/// A `for` loop driving a `Sequence<T>`.
///
/// The loop hands the sequence a `SequenceYield` and waits. Each yield runs
/// `body` with `binding` bound to the item and answers `true` to keep going;
/// `break` answers `false` (SEQ7). Anything the yield can't settle by itself —
/// a `return`, a `try` propagation, a `break` aimed at an outer label — parks
/// in `escaped` and answers `false`, and the loop re-raises it once the
/// sequence has unwound. That is SEQ8: the closure records the answer in the
/// enclosing frame and stops the traversal rather than unwinding through
/// adapter frames that would have to know to pass it on.
pub(crate) struct YieldFrame {
    pub(crate) binding: rask_ast::stmt::ForBinding,
    pub(crate) body: Vec<rask_ast::stmt::Stmt>,
    pub(crate) label: Option<String>,
    pub(crate) escaped: Option<RuntimeDiagnostic>,
    /// The variables the `for` could see, shared not copied.
    ///
    /// The body belongs to the loop's scope, but it runs from inside the
    /// sequence's frame — a closure call pushes its captures onto the same
    /// scope stack, so whatever the sequence captured shadows the loop's own
    /// names. An `own` sequence captures by copy, so `for x in seq { sum += x }`
    /// wrote to the copy and the loop read `sum` back as 0.
    pub(crate) scope: std::collections::HashMap<String, crate::env::Slot>,
    /// Which of `scope` are borrowed storage (`Environment::define_lent`).
    pub(crate) lent: std::collections::HashSet<String>,
}

/// What every spawn form says when the task would hold a link, a `Local`
/// box or a `@local` value. Worded as native's `rask_closure_refuse_crossing`
/// words it.
pub(crate) const TASK_BOUND_SPAWN: &str = "spawn: this task would hold a link, a `Local` box or a \
`@local` value, and another task would then reach what this one still can \
[mem.ownership/T2, conc.sync/SH7, mem.resources/RL1]. \
Copy the values the task needs out before spawning, or use a Mutex or Readers box";

impl Interpreter {
    /// The generic frame for the call at `call`: the type arguments the
    /// checker recorded there, plus, for a method on a generic type, the ones
    /// the receiver's type gives the `extend` block. The running body's own
    /// are filled into both.
    fn generic_frame_for_call(
        &self,
        call: rask_ast::NodeId,
        receiver: Option<(rask_ast::NodeId, &str)>,
    ) -> GenericFrame {
        let outer = self.generic_frames.last().and_then(|f| f.as_deref());
        let concrete = |ty: &rask_types::Type| match outer {
            Some(outer) => rask_check::substitute_type(ty, outer),
            None => ty.clone(),
        };
        let mut frame: HashMap<String, rask_types::Type> = HashMap::new();
        if let Some((object, method)) = receiver {
            if let Some(recv) = self.node_types.get(&object) {
                frame.extend(self.receiver_type_params(&concrete(recv), method));
            }
        }
        if let Some(args) = self.call_type_args.get(&call) {
            frame.extend(args.iter().map(|b| (b.param.clone(), concrete(&b.ty))));
        }
        (!frame.is_empty()).then(|| Arc::new(frame))
    }

    /// What a generic receiver type binds in the block `method` is declared
    /// in: `Box<Vec<i64>>` gives `T = Vec<i64>` to `extend Box<T>`, and
    /// `Pairs<(string, i64)>` gives `K = string, V = i64` to
    /// `extend Pairs<(K, V)>`. The header is matched against the receiver's
    /// type by `rask_check::bind_header_patterns`, the matcher the checker and
    /// monomorphization use, so all three bind the same names to the same
    /// types. Nothing binds when the shapes don't line up.
    fn receiver_type_params(
        &self,
        recv: &rask_types::Type,
        method: &str,
    ) -> Vec<(String, rask_types::Type)> {
        use rask_types::Type;
        let (base, args) = match recv {
            Type::Generic { base, args } => (self.types.type_name(*base), args),
            Type::UnresolvedGeneric { name, args } => (name.clone(), args),
            _ => return Vec::new(),
        };
        let base = base.as_str();
        // A header that leaves the arguments out (`extend Box`), and a method
        // declared in the type's own body, mean the declaration's names.
        let patterns: Vec<TypeExpr> = match self.extend_header_patterns.get(&(base.to_string(), method.to_string())) {
            Some(patterns) => patterns.clone(),
            None => match (self.struct_decls.get(base), self.enums.get(base)) {
                (Some(s), _) => rask_ast::type_params::struct_type_param_names(s),
                (None, Some(e)) => rask_ast::type_params::enum_type_param_names(e),
                (None, None) => return Vec::new(),
            }
            .iter()
            .map(TypeExpr::named)
            .collect(),
        };
        rask_check::bind_header_patterns(&self.types, &patterns, args).unwrap_or_default()
    }

    /// The filed `to_string` that renders the value `object` evaluated to, in
    /// this instantiation (`TypeTable::rendered_by`).
    pub(crate) fn rendered_by(&self, object: rask_ast::NodeId) -> Option<String> {
        let ty = self.node_types.get(&object)?;
        let ty = match self.generic_frames.last().and_then(|f| f.as_deref()) {
            Some(outer) => rask_check::substitute_type(ty, outer),
            None => ty.clone(),
        };
        self.types.rendered_by(&ty)
    }

    /// type.generics/GT7: the filed method a call through a bound reaches in
    /// this instantiation, the lookup monomorphization makes for native code.
    pub(crate) fn conformance_call_method(&self, call: rask_ast::NodeId, object: rask_ast::NodeId) -> Option<String> {
        let target = self.conformance_calls.get(&call)?;
        let outer = self.generic_frames.last().and_then(|f| f.as_deref());
        let concrete = |ty: &rask_types::Type| match outer {
            Some(outer) => rask_check::substitute_type(ty, outer),
            None => ty.clone(),
        };
        let recv = concrete(self.node_types.get(&object)?);
        let args: Vec<rask_types::Type> = target.args.iter().map(concrete).collect();
        self.types.conformance_method_for(&recv, &target.method, &args)
    }

    /// The generic frame for `Type.f(…)` written at `call`: the call's own type
    /// arguments, and what a written `Wrap<i64>` gives the `extend Wrap<U>`
    /// block `f` is declared in. A function there without `self` reads `U`
    /// as much as a method does: `U.zero()` (type.generics/GF6, GF7).
    pub(crate) fn static_call_generics(
        &self,
        call: rask_ast::NodeId,
        object: &rask_ast::expr::Expr,
        method: &str,
    ) -> GenericFrame {
        let written = object.written_type_args();
        let (Some(name), false) = (object.name(), written.is_empty()) else {
            return self.call_generics(call);
        };
        let args: Option<Vec<rask_types::GenericArg>> = written
            .iter()
            .map(|t| {
                rask_check::resolve_type_expr(&self.resolve_type_param(t), &self.types)
                    .ok()
                    .map(|ty| rask_types::GenericArg::Type(Box::new(ty)))
            })
            .collect();
        let Some(args) = args else { return self.call_generics(call) };
        let recv = rask_types::Type::UnresolvedGeneric { name: name.to_string(), args };
        let mut frame: HashMap<String, rask_types::Type> =
            self.receiver_type_params(&recv, method).into_iter().collect();
        if let Some(own) = self.call_generics(call) {
            frame.extend(own.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        (!frame.is_empty()).then(|| Arc::new(frame))
    }

    /// The generic frame for a call written at `call` with no receiver.
    pub(crate) fn call_generics(&self, call: rask_ast::NodeId) -> GenericFrame {
        self.generic_frame_for_call(call, None)
    }

    /// The generic frame for `object.method(…)` written at `call`, whose
    /// receiver's type also binds the type parameters of the block the method
    /// is declared in.
    ///
    /// A receiver typed `any I` says nothing about them: the value `receiver`
    /// evaluated to does. A `Sq<i64>` remembers `T = i64` from the literal
    /// that built it, so `name_of<T>()` in its `Shape` methods reads `i64`
    /// however the call reached it (#1764).
    pub(crate) fn method_call_generics(
        &self,
        call: rask_ast::NodeId,
        object: rask_ast::NodeId,
        method: &str,
        receiver: &Value,
    ) -> GenericFrame {
        let frame = self.generic_frame_for_call(call, Some((object, method)));
        if !matches!(self.node_types.get(&object), Some(rask_types::Type::InterfaceObject { .. })) {
            return frame;
        }
        let Some(dynamic) = self.value_receiver_type(receiver) else { return frame };
        let mut merged: HashMap<String, rask_types::Type> =
            self.receiver_type_params(&dynamic, method).into_iter().collect();
        if let Some(own) = frame {
            merged.extend(own.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        (!merged.is_empty()).then(|| Arc::new(merged))
    }

    /// A generic struct or enum value's own type, `Sq<i64>`, from what it
    /// remembers its parameters stand for.
    fn value_receiver_type(&self, receiver: &Value) -> Option<rask_types::Type> {
        let (name, bound) = match receiver {
            Value::Struct(s) => {
                let data = s.lock().unwrap();
                (data.name.clone(), data.type_args.clone()?)
            }
            Value::Enum { name, type_args, .. } => (name.clone(), type_args.clone()?),
            _ => return None,
        };
        let params = match (self.struct_decls.get(&name), self.enums.get(&name)) {
            (Some(s), _) => &s.type_params,
            (None, Some(e)) => &e.type_params,
            (None, None) => return None,
        };
        let args = params
            .iter()
            .map(|p| bound.get(&p.name).map(|t| rask_types::GenericArg::Type(Box::new(t.clone()))))
            .collect::<Option<Vec<_>>>()?;
        Some(rask_types::Type::UnresolvedGeneric { name, args })
    }

    /// Does the closure literal `id`, built here, have to stay on this task?
    ///
    /// One in a generic body is judged from its captures' types with this
    /// call's type arguments filled in — the same question monomorphization
    /// asks of each copy it makes, so `keep<Vec<Link<Node>>>` is refused on
    /// both backends however empty the vector is (#1382).
    pub(crate) fn closure_is_task_bound(&self, id: rask_ast::NodeId) -> bool {
        if self.task_bound_closures.contains(&id) {
            return true;
        }
        let Some(captures) = self.generic_closure_captures.get(&id) else {
            return false;
        };
        let frame = self.generic_frames.last().and_then(|f| f.as_deref());
        self.types.generic_closure_task_bound(captures, |ty| {
            frame.map(|frame| rask_check::substitute_type(ty, frame))
        })
    }

    /// Enter a closure's body: its captures in a scope of their own, under the
    /// generic frame it was built in. Pair with `leave_closure`.
    pub(crate) fn enter_closure<'c>(
        &mut self,
        captured_env: impl IntoIterator<Item = (&'c String, &'c crate::env::Slot)>,
        lent: &std::collections::HashSet<String>,
        shares: bool,
        generics: &GenericFrame,
    ) {
        self.env.push_scope();
        for (name, slot) in captured_env {
            if lent.contains(name) {
                self.env.define_lent(name.clone(), slot.clone());
            } else if shares {
                // A closure that stays in its frame reads the frame's own
                // variables: `let (n, list) = t` inside it reads `t`'s parts
                // rather than emptying the frame's `t`.
                self.env.define_borrowed(name.clone(), slot.clone());
            } else {
                self.env.define_slot(name.clone(), slot.clone());
            }
        }
        self.generic_frames.push(generics.clone());
    }

    pub(crate) fn leave_closure(&mut self) {
        self.generic_frames.pop();
        self.env.pop_scope();
    }

    pub fn new() -> Self {
        Self {
            env: Environment::new(),
            functions: HashMap::new(),
            template_copies: HashMap::new(),
            copies_of: HashMap::new(),
            function_keys: HashMap::new(),
            named_functions: HashMap::new(),
            enums: HashMap::new(),
            struct_decls: HashMap::new(),
            union_decls: HashMap::new(),
            failed_call_span: None,
            runtime_checks: crate::resource::runtime_checks_enabled(),
            type_decls: Vec::new(),
            monomorphized_structs: HashMap::new(),
            methods: HashMap::new(),
            nominal_targets: HashMap::new(),
            transparent_aliases: HashMap::new(),
            const_facts: Arc::new(HashMap::new()),
            resource_tracker: ResourceTracker::new(),
            output_buffer: None,
            thread_pool: None,
            cli_args: vec![],
            build_state: None,
            sources: Arc::default(),
            node_types: HashMap::new(),
            escaping_closures: std::collections::HashSet::new(),
            ensure_cancels: Arc::new(HashMap::new()),
            cancelled_ensures: std::collections::HashSet::new(),
            closure_captures: Default::default(),
            moving_reads: Default::default(),
            moved_captures: Default::default(),
            pending_moves: Vec::new(),
            task_bound_closures: std::collections::HashSet::new(),
            generic_closure_captures: Arc::new(HashMap::new()),
            types: Arc::new(rask_check::TypeTable::default()),
            call_type_args: Arc::new(HashMap::new()),
            generic_frames: Vec::new(),
            returned_depth: None,
            extend_header_patterns: HashMap::new(),
            file_packages: HashMap::new(),
            conformance_disambiguation: HashMap::new(),
            conformance_interfaces: HashMap::new(),
            package_stack: Vec::new(),
            operator_targets: HashMap::new(),
            pattern_targets: Arc::new(HashMap::new()),
            literal_conversions: HashMap::new(),
            conformance_calls: HashMap::new(),
            call_depth: 0,
            overflow_unwinding: false,
            error_wraps: HashMap::new(),
            try_chain_placement: HashMap::new(),
            else_binding_types: HashMap::new(),
            pending_try_step: None,
            fallback_keeps_shape: std::collections::HashSet::new(),
            err_returns: std::collections::HashSet::new(),
            c_macro_calls: HashMap::new(),
            lent_args: None,
            yield_stack: Vec::new(),
        }
    }

    pub fn with_args(args: Vec<String>) -> Self {
        Self {
            env: Environment::new(),
            functions: HashMap::new(),
            template_copies: HashMap::new(),
            copies_of: HashMap::new(),
            function_keys: HashMap::new(),
            named_functions: HashMap::new(),
            enums: HashMap::new(),
            struct_decls: HashMap::new(),
            union_decls: HashMap::new(),
            failed_call_span: None,
            runtime_checks: crate::resource::runtime_checks_enabled(),
            type_decls: Vec::new(),
            monomorphized_structs: HashMap::new(),
            methods: HashMap::new(),
            nominal_targets: HashMap::new(),
            transparent_aliases: HashMap::new(),
            const_facts: Arc::new(HashMap::new()),
            resource_tracker: ResourceTracker::new(),
            output_buffer: None,
            thread_pool: None,
            cli_args: args,
            node_types: HashMap::new(),
            escaping_closures: std::collections::HashSet::new(),
            ensure_cancels: Arc::new(HashMap::new()),
            cancelled_ensures: std::collections::HashSet::new(),
            closure_captures: Default::default(),
            moving_reads: Default::default(),
            moved_captures: Default::default(),
            pending_moves: Vec::new(),
            task_bound_closures: std::collections::HashSet::new(),
            generic_closure_captures: Arc::new(HashMap::new()),
            types: Arc::new(rask_check::TypeTable::default()),
            call_type_args: Arc::new(HashMap::new()),
            generic_frames: Vec::new(),
            returned_depth: None,
            extend_header_patterns: HashMap::new(),
            file_packages: HashMap::new(),
            conformance_disambiguation: HashMap::new(),
            conformance_interfaces: HashMap::new(),
            package_stack: Vec::new(),
            operator_targets: HashMap::new(),
            pattern_targets: Arc::new(HashMap::new()),
            literal_conversions: HashMap::new(),
            conformance_calls: HashMap::new(),
            call_depth: 0,
            overflow_unwinding: false,
            error_wraps: HashMap::new(),
            try_chain_placement: HashMap::new(),
            else_binding_types: HashMap::new(),
            pending_try_step: None,
            fallback_keeps_shape: std::collections::HashSet::new(),
            err_returns: std::collections::HashSet::new(),
            c_macro_calls: HashMap::new(),
            build_state: None,
            sources: Arc::default(),
            lent_args: None,
            yield_stack: Vec::new(),
        }
    }

    /// Returns interpreter and output buffer reference.
    pub fn with_captured_output() -> (Self, Arc<Mutex<String>>) {
        let buffer = Arc::new(Mutex::new(String::new()));
        let interp = Self {
            env: Environment::new(),
            functions: HashMap::new(),
            template_copies: HashMap::new(),
            copies_of: HashMap::new(),
            function_keys: HashMap::new(),
            named_functions: HashMap::new(),
            enums: HashMap::new(),
            struct_decls: HashMap::new(),
            union_decls: HashMap::new(),
            failed_call_span: None,
            runtime_checks: crate::resource::runtime_checks_enabled(),
            type_decls: Vec::new(),
            monomorphized_structs: HashMap::new(),
            methods: HashMap::new(),
            nominal_targets: HashMap::new(),
            transparent_aliases: HashMap::new(),
            const_facts: Arc::new(HashMap::new()),
            resource_tracker: ResourceTracker::new(),
            output_buffer: Some(buffer.clone()),
            thread_pool: None,
            cli_args: vec![],
            build_state: None,
            sources: Arc::default(),
            node_types: HashMap::new(),
            escaping_closures: std::collections::HashSet::new(),
            ensure_cancels: Arc::new(HashMap::new()),
            cancelled_ensures: std::collections::HashSet::new(),
            closure_captures: Default::default(),
            moving_reads: Default::default(),
            moved_captures: Default::default(),
            pending_moves: Vec::new(),
            task_bound_closures: std::collections::HashSet::new(),
            generic_closure_captures: Arc::new(HashMap::new()),
            types: Arc::new(rask_check::TypeTable::default()),
            call_type_args: Arc::new(HashMap::new()),
            generic_frames: Vec::new(),
            returned_depth: None,
            extend_header_patterns: HashMap::new(),
            file_packages: HashMap::new(),
            conformance_disambiguation: HashMap::new(),
            conformance_interfaces: HashMap::new(),
            package_stack: Vec::new(),
            operator_targets: HashMap::new(),
            pattern_targets: Arc::new(HashMap::new()),
            literal_conversions: HashMap::new(),
            conformance_calls: HashMap::new(),
            call_depth: 0,
            overflow_unwinding: false,
            error_wraps: HashMap::new(),
            try_chain_placement: HashMap::new(),
            else_binding_types: HashMap::new(),
            pending_try_step: None,
            fallback_keeps_shape: std::collections::HashSet::new(),
            err_returns: std::collections::HashSet::new(),
            c_macro_calls: HashMap::new(),
            lent_args: None,
            yield_stack: Vec::new(),
        };
        (interp, buffer)
    }

    /// Turn the scope-exit leak check on or off, whatever `RASK_RUNTIME_CHECKS` said.
    pub fn set_runtime_checks(&mut self, on: bool) {
        self.runtime_checks = on;
    }

    /// The program's files, for error origins (ER15) and panic locations.
    pub fn set_sources(&mut self, sources: rask_ast::SourceMap) {
        self.sources = Arc::new(sources);
    }

    /// `file:line` for where `span` starts, when its file is the program's.
    fn location(&self, span: Span) -> Option<String> {
        self.sources.locate(span).map(|(file, line, _)| format!("{}:{}", file, line))
    }

    /// Compute an error origin string like `"file.rk:42"` from a span.
    /// Follow a transparent `type alias` chain to the type it names.
    ///
    /// Bounded rather than trusting the chain to be acyclic: `type alias A = B`
    /// with `type alias B = A` is a resolution error, not something a runtime
    /// loop should hang on.
    pub(crate) fn resolve_transparent_alias(&self, name: &str) -> String {
        let mut current = name;
        for _ in 0..16 {
            match self.transparent_aliases.get(current) {
                Some(target) if target != current => current = target,
                _ => break,
            }
        }
        current.to_string()
    }

    pub(crate) fn origin_string(&self, span: Span) -> Arc<str> {
        Arc::from(self.location(span).unwrap_or_else(|| "<unknown>".to_string()))
    }

    /// What a panic says where native's `rask_panic_at` would say it: the
    /// text user code reads out of `JoinError.Panicked(msg)`, and the line a
    /// failed test reports.
    ///
    /// Not `Display`: that renders a panic as `panic: boom`, and
    /// `JoinError.message()` wraps it again as `task panicked: panic: boom`.
    /// The reporter's own wording belongs at print time, not baked into a
    /// string a program is going to print itself (#748). The location is what
    /// you want when a task or a test dies, so that's what it carries —
    /// `file:line: boom`, matching native.
    pub(crate) fn panic_message(&self, diag: &RuntimeDiagnostic) -> String {
        // Every way the program can panic, not the `Panic` variant alone.
        // `is_panic` is the same question the exit code asks — OV1–OV4 and
        // OPT13 say an overflow and a forced `x!` panic, whatever enum variant
        // carries the message — and only `Panic` got a location here, so a task
        // that died on `v!` reported "! on a value that was absent" with no file
        // or line while native said `f.rk:7:`.
        let msg = match &diag.error {
            RuntimeError::Panic(m) => m.clone(),
            e => format!("{}", e),
        };
        if !diag.error.is_panic() {
            return msg;
        }
        // file:line, no column — see the note in the runtime's rask_panic_at:
        // the two backends point their columns at different sub-expressions,
        // and the line is the useful half.
        match self.location(diag.span) {
            Some(at) => format!("{}: {}", at, msg),
            None => msg,
        }
    }

    /// Supply the checker's static expression types, enabling width-aware
    /// integer overflow checks (type.overflow). Without this the interpreter
    /// falls back to unchecked i64 arithmetic.
    pub fn set_escaping_closures(
        &mut self,
        escaping: std::collections::HashSet<rask_ast::NodeId>,
    ) {
        self.escaping_closures = escaping;
    }

    pub fn set_node_types(&mut self, node_types: HashMap<rask_ast::NodeId, rask_types::Type>) {
        self.node_types = node_types;
    }

    /// Take every per-node table the checker produced.
    ///
    /// Four call sites set the same four tables one at a time, so a new one was
    /// four edits and three chances to miss. They pass the whole program here
    /// instead.
    pub fn adopt_checker_tables(&mut self, typed: &rask_check::TypedProgram) {
        self.node_types = typed.node_types.clone();
        self.copies_of = typed.template_copies.clone();
        self.error_wraps = typed.error_wraps.clone();
        self.try_chain_placement = typed.try_chain_placement.clone();
        self.else_binding_types = typed.else_binding_types.clone();
        self.fallback_keeps_shape = typed.fallback_keeps_shape.clone();
        self.err_returns = typed.err_returns.clone();
        self.c_macro_calls = typed.c_macro_calls.clone();
        self.operator_targets = typed.operator_targets.clone();
        self.pattern_targets = Arc::new(typed.pattern_targets.clone());
        self.literal_conversions = typed.literal_conversions.clone();
        self.conformance_calls = typed.conformance_calls.clone();
        self.escaping_closures = typed.escaping_closures.clone();
        self.ensure_cancels = Arc::new(typed.ensure_cancels.clone());
        self.closure_captures = Arc::new(typed.closure_captures.clone());
        self.moving_reads = Arc::new(typed.moving_reads.clone());
        self.moved_captures = Arc::new(typed.moved_captures.clone());
        self.task_bound_closures = typed.task_bound_closures.clone();
        self.generic_closure_captures = Arc::new(typed.generic_closure_captures.clone());
        self.types = Arc::new(typed.types.clone());
        self.call_type_args = Arc::new(typed.call_type_args.clone());
        // XC4/XC5: which package wrote each file, and which `extend` blocks
        // carry their package in the method name.
        self.file_packages = typed.file_packages.clone();
        self.conformance_disambiguation = typed.conformance_disambiguation.clone();
        self.conformance_interfaces = typed.conformance_interfaces.clone();
        self.named_functions = typed
            .resolutions
            .iter()
            .filter_map(|(name, sym)| match &typed.symbols.get(*sym)?.kind {
                rask_resolve::SymbolKind::Function { decl, .. }
                | rask_resolve::SymbolKind::BuiltinFunction { decl: Some(decl), .. } => Some((*name, *decl)),
                _ => None,
            })
            .collect();
    }

    /// The function a name refers to, when the checker resolved it to one:
    /// the program's own `clamp` over the builtin, a function over a stdlib
    /// one of the same name. `None` for a variable, a builtin or a name the
    /// checker didn't see.
    fn named_function(&self, name_node: rask_ast::NodeId) -> Option<&str> {
        let decl = self.named_functions.get(&name_node)?;
        self.function_keys.get(decl).map(String::as_str)
    }

    /// The package whose code is running. `None` outside a package build, and
    /// for anything the compiler generated.
    pub(crate) fn current_package(&self) -> Option<&str> {
        self.package_stack.last()?.as_deref()
    }

    /// XC4/XC5: the name a method is registered under for the package that is
    /// running — `label` becomes `label~liba` where that package's block is on
    /// someone else's type.
    pub(crate) fn conformance_method_name(&self, method: &str) -> Option<String> {
        if self.conformance_disambiguation.is_empty() {
            return None;
        }
        let pkg = self.current_package()?;
        Some(rask_types::conformance_symbol(method, pkg))
    }

    /// The nominal type name of a runtime value, for matching against a generic
    /// function's type parameter. `None` for values with no name to give.
    pub(crate) fn runtime_type_name(value: &Value) -> Option<String> {
        match value {
            Value::Struct(s) => Some(s.lock().unwrap().name.clone()),
            Value::Enum { name, .. } => Some(name.clone()),
            Value::Bool(_) => Some("bool".to_string()),
            Value::Int(_, _) => Some("i64".to_string()),
            Value::Float(_, _) => Some("f64".to_string()),
            Value::Char(_) => Some("char".to_string()),
            Value::String(_) => Some("string".to_string()),
            Value::Bytes(_) => Some("bytes".to_string()),
            _ => None,
        }
    }

    /// A written type argument with the running body's type parameters
    /// replaced by what this instantiation bound them to, spelled the way
    /// native spells it.
    ///
    /// Read off the generic frame, which holds the checker's types for the
    /// call. It used to be guessed from the argument values, so `T = i32`
    /// read as `i64` because every integer value looks alike (#699, #968).
    /// `T` in `T.zero()`, written as the type the running body has for it:
    /// `Meters`, or `Box<i64>` as a generic name. `None` when `object` is
    /// anything else: a value, or a name no frame binds.
    pub(crate) fn type_param_receiver(&self, object: &rask_ast::expr::Expr) -> Option<rask_ast::expr::Expr> {
        let rask_ast::expr::ExprKind::Ident(name) = &object.kind else { return None };
        if self.env.get(name).is_some() {
            return None;
        }
        let frame = self.generic_frames.last().and_then(|f| f.as_deref())?;
        frame.get(name)?;
        let concrete = self.resolve_type_param(&TypeExpr::named(name.clone()));
        let base = concrete.last_segment()?.to_string();
        let kind = if concrete.args().is_empty() {
            rask_ast::expr::ExprKind::Ident(base)
        } else {
            rask_ast::expr::ExprKind::GenericName { name: base, type_args: concrete.args().to_vec() }
        };
        Some(rask_ast::expr::Expr { id: object.id, span: object.span, kind })
    }

    /// `Money.zero()` on `type Money = i64 implements Numeric`: a static
    /// method the newtype inherits rather than defines is the underlying
    /// type's, so the receiver is rewritten to `i64` (type.aliases/T12). The
    /// result is wrapped back by `rewrap_newtype_result`.
    pub(crate) fn newtype_static_receiver(
        &self,
        object: &rask_ast::expr::Expr,
        method: &str,
    ) -> Option<rask_ast::expr::Expr> {
        let rask_ast::expr::ExprKind::Ident(name) = &object.kind else { return None };
        let target = self.nominal_targets.get(name)?;
        if self.methods.get(name).is_some_and(|m| m.contains_key(method)) {
            return None;
        }
        let base = target.last_segment()?.to_string();
        let kind = if target.args().is_empty() {
            rask_ast::expr::ExprKind::Ident(base)
        } else {
            rask_ast::expr::ExprKind::GenericName { name: base, type_args: target.args().to_vec() }
        };
        Some(rask_ast::expr::Expr { id: object.id, span: object.span, kind })
    }

    /// How many optional layers the checker gave `expr`'s type, with this
    /// frame's type parameters filled in. `None` when the innermost type is
    /// still open (an inference variable or a parameter the frame doesn't
    /// bind), and the caller falls back to what the value carries.
    ///
    /// Widening has to read this, not the value: `none` from an `i64?` and
    /// `none` meant for the outer layer of an `i64??` are the same value, and
    /// only the type says whether the slot wants `some(none)` (#2044).
    pub(crate) fn static_option_depth(&self, expr: &rask_ast::expr::Expr) -> Option<usize> {
        let ty = self.node_types.get(&expr.id)?;
        self.option_layers(ty)
    }

    /// A checker type as the running generic instance binds it: `T` in
    /// `func f<T>` is `i64` in `f<i64>`. Outside a generic body, unchanged.
    pub(crate) fn in_instance(&self, ty: &rask_types::Type) -> rask_types::Type {
        match self.generic_frames.last().and_then(|f| f.as_deref()) {
            Some(frame) => rask_check::substitute_type(ty, frame),
            None => ty.clone(),
        }
    }

    /// How many optional layers `ty` has, with this frame's type parameters
    /// filled in; `None` while the innermost type is open.
    pub(crate) fn option_layers(&self, ty: &rask_types::Type) -> Option<usize> {
        let ty = self.in_instance(ty);
        let mut depth = 0;
        let mut cur = &ty;
        while let Some(inner) = cur.as_option() {
            depth += 1;
            cur = inner;
        }
        match cur {
            rask_types::Type::Var(_) | rask_types::Type::UnresolvedNamed(_) | rask_types::Type::Error => None,
            _ => Some(depth),
        }
    }

    /// One branch of an `if` or `match`, widened to the whole expression's
    /// type. `if c { none } else { k }` typed `i64?` hands back a bare `k`
    /// from its else branch, and whoever reads the `if` counts on the layers
    /// its type has (#2044).
    pub(crate) fn eval_branch(
        &mut self,
        whole: &rask_ast::expr::Expr,
        branch: &rask_ast::expr::Expr,
    ) -> Result<Value, RuntimeDiagnostic> {
        let value = self.eval_expr(branch)?;
        Ok(match (self.static_option_depth(whole), self.static_option_depth(branch)) {
            (Some(want), Some(have)) => (have..want).fold(value, |v, _| Value::some(v)),
            _ => value,
        })
    }

    /// What the closure expression `id` is typed to return, read where it is
    /// built so a generic frame's parameters are filled in.
    pub(crate) fn closure_ret(&self, id: rask_ast::NodeId) -> crate::value::ClosureRet {
        use rask_types::Type;
        let Some(Type::Fn { ret, .. }) = self.node_types.get(&id) else {
            return crate::value::ClosureRet { wraps_ok: false, layers: None };
        };
        match &**ret {
            // A real error side: `T?` is a `Result` whose error is `none` to
            // the checker, and its `none` is no success.
            Type::Result { ok, err } if !matches!(**err, Type::None) => {
                crate::value::ClosureRet { wraps_ok: true, layers: self.option_layers(ok) }
            }
            other => crate::value::ClosureRet { wraps_ok: false, layers: self.option_layers(other) },
        }
    }

    pub(crate) fn resolve_type_param(&self, ty: &TypeExpr) -> TypeExpr {
        let frame = self.generic_frames.last().and_then(|f| f.as_deref());
        self.fill_type_params(ty, frame)
    }

    /// A variant's payload values, each wrapped into the optional layers its
    /// declared type has beyond the value's own (`depths`, the checker's count
    /// for each argument, or the value's when unknown). Stored bare,
    /// `Sh.Opt(o: [1, 2], w: 3)` gave a `Vec<i64>?` payload a plain vector,
    /// and `o?` in a match arm refused it as not an optional.
    pub(crate) fn wrap_variant_payload(
        &self,
        enum_name: &str,
        variant_index: u32,
        values: Vec<Value>,
        depths: &[Option<usize>],
        at: rask_ast::NodeId,
    ) -> Vec<Value> {
        let Some(decl) = self.enums.get(enum_name) else { return values };
        let Some(variant) = decl.variants.get(variant_index as usize) else { return values };
        let frame = self.literal_type_args(at, &decl.type_params);
        values
            .into_iter()
            .enumerate()
            .map(|(i, v)| match variant.fields.get(i) {
                Some(f) => {
                    let ty = self.fill_type_params(&f.ty, frame.as_ref());
                    exec_stmt::auto_wrap_for_annotation(v, &ty, depths.get(i).copied().flatten())
                }
                None => v,
            })
            .collect()
    }

    /// A variant of the declared enum `enum_name`, built at `at`. A generic
    /// enum's value keeps what the checker's type there binds its parameters
    /// to, for methods called through `any I` (#1764).
    pub(crate) fn declared_variant(
        &self,
        enum_name: &str,
        variant: &str,
        fields: Vec<Value>,
        variant_index: u32,
        at: rask_ast::NodeId,
    ) -> Value {
        let type_args = self
            .enums
            .get(enum_name)
            .and_then(|d| self.literal_type_args(at, &d.type_params))
            .filter(|a| !a.is_empty())
            .map(Arc::new);
        Value::Enum {
            name: enum_name.to_string(),
            variant: variant.to_string(),
            fields: fields.into(),
            variant_index,
            origin: None,
            type_args,
        }
    }

    /// What a generic struct literal's type binds each of the struct's
    /// parameters to, read from the checker's type for the literal.
    pub(crate) fn literal_type_args(
        &self,
        literal: rask_ast::NodeId,
        params: &[rask_ast::decl::TypeParam],
    ) -> Option<HashMap<String, rask_types::Type>> {
        if params.is_empty() {
            return None;
        }
        let ty = self.node_types.get(&literal)?;
        let outer = self.generic_frames.last().and_then(|f| f.as_deref());
        let ty = match outer {
            Some(outer) => rask_check::substitute_type(ty, outer),
            None => ty.clone(),
        };
        let args = match &ty {
            rask_types::Type::Generic { args, .. } | rask_types::Type::UnresolvedGeneric { args, .. } => args,
            _ => return None,
        };
        Some(
            params
                .iter()
                .zip(args)
                .filter_map(|(p, a)| match a {
                    rask_types::GenericArg::Type(t) => Some((p.name.clone(), (**t).clone())),
                })
                .collect(),
        )
    }

    /// `frame` with what each projection `T.Out` the function's type
    /// parameters allow reads on this call, keyed `"T.Out"`. The projection
    /// goes through the one bound whose interface declares `Out`, as the
    /// monomorphizer does. Without it, `reflect.name_of<H.Out>()` inside
    /// `probe<H: Unwrap>` printed `H.Out` and `reflect.fields<H.Out>()` called
    /// it not a struct (#1768).
    pub(crate) fn with_projections(&self, func: &rask_ast::decl::FnDecl, frame: GenericFrame) -> GenericFrame {
        let Some(bound_frame) = frame.as_deref() else { return frame };
        let mut extra: Vec<(String, rask_types::Type)> = Vec::new();
        for tp in &func.type_params {
            let Some(binding) = bound_frame.get(&tp.name) else { continue };
            let bounds = tp.bound_types();
            for bound in &bounds {
                let Some(rask_types::TypeDef::Interface { assoc_types, .. }) =
                    self.types.interface_decl(bound).and_then(|id| self.types.get(id))
                else {
                    continue;
                };
                let applied = self.fill_type_params(bound, Some(bound_frame));
                for a in assoc_types {
                    if self.types.projection_bound(&bounds, &a.name) != Some(bound) {
                        continue;
                    }
                    if let Some(ty) = self.types.project(binding, &applied, &a.name) {
                        extra.push((format!("{}.{}", tp.name, a.name), ty));
                    }
                }
            }
        }
        if extra.is_empty() {
            return frame;
        }
        let mut merged = bound_frame.clone();
        merged.extend(extra);
        Some(Arc::new(merged))
    }

    /// `ty` with the parameters `frame` binds written in, projections
    /// (`T.Out`) included.
    pub(crate) fn fill_type_params(&self, ty: &TypeExpr, frame: Option<&HashMap<String, rask_types::Type>>) -> TypeExpr {
        let spell = |bound: &rask_types::Type| {
            rask_mono::Monomorphizer::nameable_type(bound, &self.types)
                .unwrap_or_else(|| self.types.resolve_type_names(bound))
                .to_type_expr()
        };
        let ty = match frame {
            Some(f) if f.keys().any(|k| k.contains('.')) => {
                ty.substitute_projections(&|head, tail| f.get(&format!("{head}.{tail}")).map(spell))
            }
            _ => ty.clone(),
        };
        // A type `nameable_type` doesn't cover (an array, anywhere inside)
        // still has to come out with its declared types named: the bare ids
        // print as `<type#N>`, which nothing resolves.
        ty.substitute(&|name| frame?.get(name).map(spell))
    }

    /// How many optional layers a container's Nth type argument declares —
    /// `Vec<i32?>` at index 0 answers 1, `Map<string, i32??>` at index 1
    /// answers 2. `None` when the receiver's type isn't a resolved container.
    pub(crate) fn container_elem_option_depth(
        &self,
        node_id: rask_ast::NodeId,
        index: usize,
    ) -> Option<usize> {
        use rask_types::{GenericArg, Type};
        let args = match self.node_types.get(&node_id)? {
            Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => args,
            _ => return None,
        };
        let GenericArg::Type(inner) = args.get(index)? else {
            return None;
        };
        // With the frame's type parameters filled in: a `Vec<T?>` in a body
        // where `T` is `i64?` holds two layers, and counting one left
        // `v.push(x)` of an absent `x` as the outer `none`.
        self.option_layers(inner).or_else(|| {
            let mut depth = 0;
            let mut cur: &rask_types::Type = inner;
            while let Some(next) = cur.as_option() {
                depth += 1;
                cur = next;
            }
            Some(depth)
        })
    }

    /// How many optional layers a collection literal's element type has.
    pub(crate) fn literal_elem_option_depth(&self, id: rask_ast::NodeId) -> Option<usize> {
        use rask_types::{GenericArg, Type};
        match self.node_types.get(&id)? {
            Type::Array { elem, .. } => self.option_layers(elem),
            Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => match args.first()? {
                GenericArg::Type(inner) => self.option_layers(inner),
            },
            _ => None,
        }
    }

    /// ER31a: supply the `try` sites whose error gets wrapped in the enclosing
    /// function's error enum. Without this, those errors propagate unwrapped and
    /// the caller's `match` on the boundary enum finds a variant it doesn't know.
    pub fn set_error_wraps(
        &mut self,
        wraps: HashMap<rask_ast::NodeId, rask_types::ErrorWrap>,
    ) {
        self.error_wraps = wraps;
    }

    /// ER16a: supply the `try` sites that attach to a step inside a postfix
    /// chain rather than to the whole operand.
    pub fn set_try_chain_placement(
        &mut self,
        placement: HashMap<rask_ast::NodeId, rask_ast::NodeId>,
    ) {
        self.try_chain_placement = placement;
    }

    /// ER14a: supply the `??` sites whose right side is still wrapped, so a
    /// present left operand is handed back with its layer intact.
    pub fn set_fallback_keeps_shape(
        &mut self,
        sites: std::collections::HashSet<rask_ast::NodeId>,
    ) {
        self.fallback_keeps_shape = sites;
    }

    pub fn inject_cfg(&mut self, cfg: &rask_comptime::CfgConfig) {
        let mut fields = IndexMap::new();
        fields.insert("os".to_string(), Value::String(Arc::new(Mutex::new(cfg.os.clone()))));
        fields.insert("arch".to_string(), Value::String(Arc::new(Mutex::new(cfg.arch.clone()))));
        fields.insert("env".to_string(), Value::String(Arc::new(Mutex::new(cfg.env.clone()))));
        fields.insert("profile".to_string(), Value::String(Arc::new(Mutex::new(cfg.profile.clone()))));
        fields.insert("debug".to_string(), Value::Bool(cfg.profile == "debug"));
        fields.insert("features".to_string(), Value::vec(
            cfg.features.iter().map(|f| Value::String(Arc::new(Mutex::new(f.clone())))).collect(),
        ));
        self.env.define("cfg".to_string(), Value::new_struct(
            "Cfg".to_string(),
            fields,
            None,
        ));
    }

    /// Build the interpreter a task will run on: the program's tables, the
    /// block's captures, and the resources among them, which the task owes
    /// from here on (conc.async/S6). Every spawn form goes through
    /// `task_from_closure`, which calls this. One path, because patching one
    /// copy and not the others is how #882's first fix changed nothing: two
    /// copies looked identical and only one was reached.
    ///
    /// `named` is every name the block mentions. The snapshot holds the whole
    /// visible environment, and handing a resource the block never names to
    /// the task would leave the parent closing something it no longer tracks.
    pub(crate) fn spawn_child(
        &mut self,
        captured_vars: HashMap<String, crate::env::Slot>,
        generics: &GenericFrame,
        named: &std::collections::HashSet<String>,
    ) -> Self {
        let mut child = Interpreter::new();
        // The body is the closure's, so it runs under the frame it was built in.
        child.generic_frames.push(generics.clone());
        child.functions = self.functions.clone();
        child.function_keys = self.function_keys.clone();
        child.named_functions = self.named_functions.clone();
        child.enums = self.enums.clone();
        child.struct_decls = self.struct_decls.clone();
        child.union_decls = self.union_decls.clone();
        child.methods = self.methods.clone();
        child.node_types = self.node_types.clone();
        child.escaping_closures = self.escaping_closures.clone();
        child.ensure_cancels = self.ensure_cancels.clone();
        child.closure_captures = Arc::clone(&self.closure_captures);
        child.moving_reads = Arc::clone(&self.moving_reads);
        child.moved_captures = Arc::clone(&self.moved_captures);
        child.task_bound_closures = self.task_bound_closures.clone();
        child.generic_closure_captures = self.generic_closure_captures.clone();
        child.types = self.types.clone();
        child.const_facts = self.const_facts.clone();
        child.call_type_args = self.call_type_args.clone();
        child.extend_header_patterns = self.extend_header_patterns.clone();
        child.operator_targets = self.operator_targets.clone();
        child.pattern_targets = Arc::clone(&self.pattern_targets);
        child.literal_conversions = self.literal_conversions.clone();
        child.conformance_calls = self.conformance_calls.clone();
        child.error_wraps = self.error_wraps.clone();
        child.try_chain_placement = self.try_chain_placement.clone();
        child.else_binding_types = self.else_binding_types.clone();
        child.fallback_keeps_shape = self.fallback_keeps_shape.clone();
        child.err_returns = self.err_returns.clone();
        // A task that panics reports `file:line:col`, so the child needs the
        // source it's running (#748). Without this a spawned task's message
        // came back as bare text while the main thread's carried a location.
        child.sources = Arc::clone(&self.sources);
        child.runtime_checks = self.runtime_checks;
        // The same capture buffer, not a fresh one. A `test` block's runner
        // captures the main thread's output and prints it under the test's
        // name; a task writing to the real stdout instead put its lines
        // somewhere the runner never looked, so `println` inside a spawned task
        // was lost — and a task that panicked was invisible for the same
        // reason, which is the failure std.testing/T19 exists to surface
        // (#1093). Shared rather than copied, because there is one report.
        child.output_buffer = self.output_buffer.clone();
        child.thread_pool = self.thread_pool.clone();
        // The task owns what it captured. It runs on its own interpreter with
        // its own resource tracker, so without this the parent went on owing
        // a resource the task had already closed, and died at the scope's exit
        // claiming a leak native never had (#882).
        let handed: Vec<Value> = captured_vars
            .iter()
            .filter(|(name, _)| named.contains(*name))
            .filter_map(|(_, slot)| slot.get())
            .collect();
        for (name, cell) in captured_vars {
            child.env.define_slot(name, cell);
        }
        for value in &handed {
            self.hand_resources_to_task(value, &mut child);
        }
        child
    }

    /// Wrap a spawned body's thread as the `Handle` every spawn form returns,
    /// tracked so `join`/`detach` consume it.
    fn hand_out_handle(
        &mut self,
        join_handle: std::thread::JoinHandle<Result<Value, String>>,
        cancel: Arc<crate::value::CancelToken>,
    ) -> Value {
        let inner = crate::value::HandleInner::new(join_handle, cancel);
        let ptr = Arc::as_ptr(&inner) as usize;
        self.resource_tracker.register_handle(ptr, "Handle", self.env.scope_depth());
        Value::Handle(inner)
    }

    /// What every spawn form needs: the task's interpreter, holding what the
    /// block captured, and the body it runs. `block` is the task block's
    /// closure node, read for the names it mentions.
    fn task_from_closure(
        &mut self,
        form: &str,
        closure: Value,
        block: &rask_ast::expr::Expr,
    ) -> Result<(Interpreter, Arc<rask_ast::expr::Expr>, crate::value::ClosureRet), RuntimeError> {
        let mut closure = closure;
        let Value::Closure { body, captured_env, task_bound, generics, ret, .. } = &mut closure else {
            return Err(RuntimeError::TypeError(format!(
                "{form}: a task block evaluated to {}",
                closure.type_name()
            )));
        };
        if *task_bound {
            return Err(RuntimeError::Panic(TASK_BOUND_SPAWN.to_string()));
        }
        let mut named = std::collections::HashSet::new();
        rask_ast::visit::walk_expr(block, &mut |e| {
            if let rask_ast::expr::ExprKind::Ident(n) = &e.kind {
                named.insert(n.clone());
            }
        });
        // A closure value the block captures carries what it captured out of
        // sight of the checker (#1356).
        let crossing_bound_closure = captured_env.iter().any(|(name, slot)| {
            named.contains(name)
                && matches!(slot.get(), Some(Value::Closure { task_bound: true, .. }))
        });
        if crossing_bound_closure {
            return Err(RuntimeError::Panic(TASK_BOUND_SPAWN.to_string()));
        }
        // A rack carried into the task leaves no link to its nodes on this
        // side (mem.racks/RK24).
        for (name, slot) in captured_env.iter() {
            if let Some(v) = slot.get().filter(|_| named.contains(name)) {
                crate::rack::sever_racks_in(&v);
            }
        }
        let child = self.spawn_child(std::mem::take(captured_env), generics, &named);
        Ok((child, Arc::clone(body), *ret))
    }

    /// Run a task's body on this thread, now, and hand back a handle whose
    /// join gives what it ended with: a `requires_pool: false` spawn with no
    /// pool.
    pub(crate) fn run_task_in_place(&mut self, closure: Value) -> Result<Value, RuntimeError> {
        let (child, body, ret) = self.borrowing_task(closure)?;
        let ended = run_task_body(child, body, ret);
        let cancel = Arc::new(crate::value::CancelToken::default());
        let join_handle = crate::spawn_interp_thread(move || ended)?;
        Ok(self.hand_out_handle(join_handle, cancel))
    }

    /// Start a task that borrows its frame (conc.async/S5) on a thread of its
    /// own. It shares the frame's slots, which the checker keeps it the only
    /// writer of until the join, and it may capture task-bound closures: it
    /// ends before the frame does.
    pub(crate) fn spawn_borrowing_task(&mut self, closure: Value) -> Result<Value, RuntimeError> {
        let (child, body, ret) = self.borrowing_task(closure)?;
        let cancel = Arc::new(crate::value::CancelToken::default());
        let flag = cancel.clone();
        let join_handle = crate::spawn_interp_thread(move || {
            crate::with_task_slot(move || {
                crate::value::with_cancel_flag(flag, move || run_task_body(child, body, ret))
            })
        })?;
        Ok(self.hand_out_handle(join_handle, cancel))
    }

    fn borrowing_task(&mut self, closure: Value) -> Result<(Interpreter, Arc<rask_ast::expr::Expr>, crate::value::ClosureRet), RuntimeError> {
        let mut closure = closure;
        let Value::Closure { body, captured_env, generics, ret, .. } = &mut closure else {
            return Err(RuntimeError::TypeError(format!(
                "a task block evaluated to {}",
                closure.type_name()
            )));
        };
        let mut named = std::collections::HashSet::new();
        rask_ast::visit::walk_expr(&body, &mut |e| {
            if let rask_ast::expr::ExprKind::Ident(n) = &e.kind {
                named.insert(n.clone());
            }
        });
        let child = self.spawn_child(std::mem::take(captured_env), generics, &named);
        Ok((child, Arc::clone(body), *ret))
    }

    /// A `using Multitasking` block is open somewhere in the process.
    pub(crate) fn require_multitasking(&self) -> Result<(), RuntimeError> {
        if crate::value::ACTIVE_RUNTIME.read().unwrap().is_some() {
            return Ok(());
        }
        Err(RuntimeError::Panic(
            "RUNTIME PANIC: spawn with no active `using Multitasking` scope\n\
             \n\
             This can happen when:\n\
             - A closure containing a spawn is stored and called outside a block\n\
             - An interface object dispatches to an impl that spawns\n\
             - FFI calls back into Rask outside any scope\n\
             \n\
             Install a `using Multitasking { ... }` block that encloses the call.".to_string(),
        ))
    }

    pub(crate) fn no_pool() -> RuntimeError {
        RuntimeError::Panic("ThreadPool.spawn requires `using ThreadPool` context".to_string())
    }

    /// Inside a `using ThreadPool` block.
    pub(crate) fn in_thread_pool(&self) -> bool {
        self.thread_pool.is_some()
    }

    /// Start an OS thread (`Thread.spawn { … }`).
    pub(crate) fn spawn_os_thread(&mut self, closure: Value, block: &rask_ast::expr::Expr) -> Result<Value, RuntimeError> {
        let (child, body, ret) = self.task_from_closure("Thread.spawn", closure, block)?;
        let cancel = Arc::new(crate::value::CancelToken::default());
        let flag = cancel.clone();
        let join_handle = crate::spawn_interp_thread(move || {
            crate::value::with_cancel_flag(flag, move || run_task_body(child, body, ret))
        })?;
        Ok(self.hand_out_handle(join_handle, cancel))
    }

    /// Start a green task (`spawn { … }` in `using Multitasking`). In the
    /// interpreter it's an OS thread.
    pub(crate) fn spawn_async_task(&mut self, closure: Value, block: &rask_ast::expr::Expr) -> Result<Value, RuntimeError> {
        let (child, body, ret) = self.task_from_closure("spawn", closure, block)?;

        // The thread starts now; the body waits for one of the scope's
        // task slots before running, so `workers: n` bounds how many
        // run at once (#1111).
        let cancel = Arc::new(crate::value::CancelToken::default());
        let flag = cancel.clone();
        let join_handle = crate::spawn_interp_thread(move || {
            crate::with_task_slot(move || {
                crate::value::with_cancel_flag(flag, move || run_task_body(child, body, ret))
            })
        })?;
        Ok(self.hand_out_handle(join_handle, cancel))
    }

    /// Start a job on the thread pool (`ThreadPool.spawn { … }`).
    pub(crate) fn spawn_pool_task(&mut self, closure: Value, block: &rask_ast::expr::Expr) -> Result<Value, RuntimeError> {
        use crate::value::PoolTask;

        let Some(pool) = self.thread_pool.clone() else { return Err(Self::no_pool()) };
        let (child, body, ret) = self.task_from_closure("ThreadPool.spawn", closure, block)?;

        let (result_tx, result_rx) = mpsc::sync_channel::<Result<Value, String>>(1);
        let cancel = Arc::new(crate::value::CancelToken::default());
        let flag = cancel.clone();

        let finished = Arc::clone(&pool);
        let task = PoolTask {
            work: Box::new(move || {
                let ended = crate::value::with_cancel_flag(flag, move || run_task_body(child, body, ret));
                let _ = result_tx.send(ended);
                finished.job_done();
            }),
        };

        // The block stays open until its last job ends (see `drain`), so a
        // closed sender means this spawn came after the block, from a task
        // that outlived it.
        let sender = pool.sender.lock().unwrap();
        let Some(ref tx) = *sender else { return Err(Self::no_pool()) };
        pool.job_started();
        if tx.send(task).is_err() {
            return Err(Self::no_pool());
        }
        drop(sender);

        let join_handle = crate::spawn_interp_thread(move || {
            result_rx
                .recv()
                .unwrap_or(Err("thread pool task dropped".to_string()))
        })?;
        Ok(self.hand_out_handle(join_handle, cancel))
    }

    /// Divert print output into a fresh buffer, handing back whatever was
    /// installed before. Restore with `restore_output_capture`.
    pub(crate) fn begin_output_capture(&mut self) -> Option<Arc<Mutex<String>>> {
        let previous = self.output_buffer.take();
        self.output_buffer = Some(Arc::new(Mutex::new(String::new())));
        previous
    }

    /// Put back `previous` and return what was captured meanwhile. When a buffer
    /// was already installed the captured text is appended to it instead, so an
    /// outer capture still sees everything.
    pub(crate) fn restore_output_capture(
        &mut self,
        previous: Option<Arc<Mutex<String>>>,
    ) -> String {
        let captured = self
            .output_buffer
            .take()
            .map(|b| b.lock().unwrap().clone())
            .unwrap_or_default();
        if let Some(outer) = &previous {
            outer.lock().unwrap().push_str(&captured);
        }
        self.output_buffer = previous;
        captured
    }

    fn write_output(&self, s: &str) {
        if let Some(buf) = &self.output_buffer {
            buf.lock().unwrap().push_str(s);
        } else {
            print!("{}", s);
        }
    }

    fn write_output_ln(&self) {
        if let Some(buf) = &self.output_buffer {
            buf.lock().unwrap().push('\n');
        } else {
            println!();
        }
    }

    fn is_resource_type(&self, name: &str) -> bool {
        if name == "File" {
            return true;
        }
        self.struct_decls
            .get(name)
            .map(|s| s.attrs.iter().any(|a| a.is("resource")))
            .unwrap_or(false)
    }

    pub(crate) fn get_resource_id(&self, value: &Value) -> Option<u64> {
        match value {
            Value::Struct(ref s) => s.lock().unwrap().resource_id,
            _ if value.tracked_as_file().is_some() => {
                self.resource_tracker.lookup_file_id(value.tracked_as_file()?)
            }
            Value::Handle(h) => {
                let ptr = Arc::as_ptr(h) as usize;
                self.resource_tracker.lookup_handle_id(ptr)
            }
            _ => None,
        }
    }

    /// Hand every live resource in `value` over to a task's interpreter.
    ///
    /// A task runs on its own `Interpreter`, so it has its own resource
    /// tracker. An `own` capture moves the resource into the task — the
    /// ownership pass says so at compile time — but the parent's tracker
    /// never heard, so it went on owing a resource the task had already
    /// closed and reported a leak at scope exit for a program that ran
    /// correctly. Native, with no tracker, printed nothing. Same walk as
    /// `transfer_resource_to_scope`, moving entries out instead of re-depthing
    /// them (#882).
    pub(crate) fn hand_resources_to_task(&mut self, value: &Value, child: &mut Interpreter) {
        // A value can nest deeper than one stack holds (#2084).
        if crate::stack_nearly_exhausted() {
            return crate::grow_interp_stack(|| self.hand_resources_to_task(value, child));
        }
        if self.resource_tracker.is_empty() {
            return;
        }
        let mut move_one = |this: &mut Self, id: u64| {
            if let Some(entry) = this.resource_tracker.take_entry(id) {
                child.resource_tracker.insert_entry(id, entry, 0);
            }
        };
        match value {
            _ if value.tracked_as_file().is_some() => {
                let ptr = value.tracked_as_file().expect("just checked");
                if let Some(id) = self.resource_tracker.lookup_file_id(ptr) {
                    move_one(self, id);
                    child.resource_tracker.register_file_id(ptr, id);
                }
            }
            Value::Handle(h) => {
                let ptr = Arc::as_ptr(h) as usize;
                if let Some(id) = self.resource_tracker.lookup_handle_id(ptr) {
                    move_one(self, id);
                    child.resource_tracker.register_handle_id(ptr, id);
                }
            }
            Value::Struct(ref s) => {
                let (id, fields) = {
                    let data = s.lock().unwrap();
                    (data.resource_id, data.fields.values().cloned().collect::<Vec<_>>())
                };
                if let Some(id) = id {
                    move_one(self, id);
                }
                for field in &fields {
                    self.hand_resources_to_task(field, child);
                }
            }
            Value::Enum { fields, .. } => {
                for field in fields {
                    self.hand_resources_to_task(field, child);
                }
            }
            Value::Tuple(items) => {
                for item in items.iter() {
                    self.hand_resources_to_task(item, child);
                }
            }
            Value::Vec(items) => {
                let snapshot: Vec<Value> = items.lock().unwrap().items.clone();
                for item in &snapshot {
                    self.hand_resources_to_task(item, child);
                }
            }
            _ => {}
        }
    }

    /// Handles nested values like Result.Ok(file) or Result.Err(FileError{file}).
    fn transfer_resource_to_scope(&mut self, value: &Value, new_depth: usize) {
        self.move_resources_to_scope(value, new_depth, false);
    }

    /// Hand what a call stored into a `mutate` argument to the caller.
    ///
    /// `self.tasks = Tasks.More(spawn { f() }, …)` puts a handle made in this call
    /// into the caller's value, and the return value is not the only way out
    /// of a call. Outward only: an entry already owned further out stays
    /// where it is.
    pub(crate) fn hand_resources_to_caller(&mut self, value: &Value, caller_depth: usize) {
        self.move_resources_to_scope(value, caller_depth, true);
    }

    fn move_resources_to_scope(&mut self, value: &Value, new_depth: usize, outward_only: bool) {
        // A program with no live resources has nothing to hand over, and this
        // walks aggregates — so the common case doesn't pay for the search.
        if self.resource_tracker.is_empty() {
            return;
        }
        // One level of the walk per level of nesting, and a value built by a
        // loop can nest deeper than a stack holds (#2084).
        crate::with_stack_room(|| self.move_resources_here(value, new_depth, outward_only))
    }

    fn move_resources_here(&mut self, value: &Value, new_depth: usize, outward_only: bool) {
        match value {
            _ if value.tracked_as_file().is_some() => {
                let ptr = value.tracked_as_file().expect("just checked");
                if let Some(id) = self.resource_tracker.lookup_file_id(ptr) {
                    self.resource_tracker.transfer_to_scope(id, new_depth, outward_only);
                }
            }
            Value::Handle(h) => {
                let ptr = Arc::as_ptr(h) as usize;
                if let Some(id) = self.resource_tracker.lookup_handle_id(ptr) {
                    self.resource_tracker.transfer_to_scope(id, new_depth, outward_only);
                }
            }
            Value::Struct(ref s) => {
                let (id, fields) = {
                    let data = s.lock().unwrap();
                    (data.resource_id, data.fields.values().cloned().collect::<Vec<_>>())
                };
                if let Some(id) = id {
                    self.resource_tracker.transfer_to_scope(id, new_depth, outward_only);
                }
                // A struct that isn't itself a resource can still hold one —
                // `return Wrap { conn: conn }` hands it over just as directly.
                for field in &fields {
                    self.move_resources_to_scope(field, new_depth, outward_only);
                }
            }
            Value::Enum { fields, .. } => {
                for field in fields {
                    self.move_resources_to_scope(field, new_depth, outward_only);
                }
            }
            // `return (request, responder)` hands the resource to the caller
            // the same way a struct field does. Without this the callee's scope
            // exit read it as a leak, and native — which has no runtime tracker
            // — disagreed (#792). A `Vec` can't hold a resource at all
            // (mem.resources/RC1, RC3), so walking one costs nothing and finds
            // nothing.
            Value::Tuple(items) => {
                for item in items.iter() {
                    self.move_resources_to_scope(item, new_depth, outward_only);
                }
            }
            Value::Vec(items) => {
                let snapshot: Vec<Value> = items.lock().unwrap().items.clone();
                for item in &snapshot {
                    self.move_resources_to_scope(item, new_depth, outward_only);
                }
            }
            _ => {}
        }
    }

    /// Register external package names so `pkg.func()` works at runtime.
    pub fn register_packages(&mut self, names: &[String]) {
        for name in names {
            // `import string.StringBuilder` names the `string` stub file, but
            // `string` already means the type, and its constructor reaches
            // every function the file declares. Binding a package over it
            // left `string.from_char` looking for `string$from_char`, which
            // a bodiless `@native` never registers.
            if crate::value::TypeConstructorKind::from_name(name).is_some() {
                continue;
            }
            self.env.define(name.clone(), Value::Package(name.clone()));
        }
    }

    pub fn run(&mut self, decls: &[Decl]) -> Result<Value, RuntimeDiagnostic> {
        let registered = self.register_declarations(decls)
            .map_err(|e| RuntimeDiagnostic::new(e, Span::new(0, 0)))?;

        if let Some(entry) = registered.entry_fn {
            // On a big stack, like every spawned task. `main` ran on the process
            // main thread's 8 MiB, so it managed ~245 nested Rask calls where a
            // task got ~450 on its 16 MiB — the same program, a different depth
            // depending on which thread ran it (#759).
            let value = crate::on_interp_stack(|| self.call_function(&entry, vec![], None));
            // O4: a detached task's panic has to reach stderr, and a reaper
            // racing process exit doesn't satisfy that — the report just
            // vanishes, which is the failure O4 exists to prevent. Wait here,
            // whichever way main finished.
            crate::join_detached_reapers();
            // Before the `?`, so a program that ends in an error still reports
            // its store stats.
            crate::rack::print_stats();
            let value = value?;
            // struct.targets/EX4: an error out of main is exit status 1, not 0.
            // A `try` that propagates already lands in the error path; an
            // explicit `return SomeError` came back as an ordinary value and
            // the process reported success (#345).
            if let Some(err) = Self::main_error_return(entry.ret_ty.as_ref(), &value) {
                let msg = self
                    .describe_error_value(err)
                    .map_err(|e| RuntimeDiagnostic::new(e, entry.span))?;
                return Err(RuntimeDiagnostic::new(
                    RuntimeError::MainReturnedError(msg),
                    entry.span,
                ));
            }
            Ok(value)
        } else {
            Err(RuntimeDiagnostic::new(RuntimeError::NoEntryPoint, Span::new(0, 0)))
        }
    }

    /// Call one function of a Rask program as a library: `name(args...)`,
    /// where every parameter is a `string` and so is the result. How the
    /// toolchain runs Rask code it ships, like the manifest loader, with no
    /// `main` and no process boundary between them.
    pub fn call_string_function(
        &mut self,
        decls: &[Decl],
        name: &str,
        args: &[&str],
    ) -> Result<String, RuntimeDiagnostic> {
        self.register_declarations(decls)
            .map_err(|e| RuntimeDiagnostic::new(e, Span::new(0, 0)))?;
        let func = self.functions.get(name).cloned().ok_or_else(|| {
            RuntimeDiagnostic::new(
                RuntimeError::Generic(format!("no function `{name}` to call")),
                Span::new(0, 0),
            )
        })?;
        let args: Vec<Value> = args
            .iter()
            .map(|a| Value::String(Arc::new(Mutex::new(a.to_string()))))
            .collect();
        let value = crate::on_interp_stack(|| self.call_function(&func, args, None))?;
        match value {
            Value::String(ref s) => Ok(s.lock().unwrap().clone()),
            other => Err(RuntimeDiagnostic::new(
                RuntimeError::Generic(format!("`{name}` returned {}, not a string", other.type_name())),
                func.span,
            )),
        }
    }

    /// The error `main` returned, if it returned one. `ret_ty` is main's
    /// declared return type — without a `T or E` there's no error branch and
    /// every value is a success.
    fn main_error_return<'v>(ret_ty: Option<&TypeExpr>, value: &'v Value) -> Option<&'v Value> {
        call::result_sides(ret_ty?)?;
        match value {
            Value::Enum { name, variant, fields, .. } if name == "Result" => {
                (variant == "Err").then(|| fields.first().unwrap_or(&UNIT))
            }
            _ => None,
        }
    }


    /// Human-readable text for an error value: its own `message()` when the
    /// type defines one, otherwise the value as printed.
    /// The error's `message()`, or its debug form when it has none. A panic
    /// inside `message()` is the program's panic and comes back as one (#2096).
    fn describe_error_value(&mut self, err: &Value) -> Result<String, RuntimeError> {
        let owned = err.clone();
        match self.call_method(owned.clone(), "message", vec![], None) {
            Ok(Value::String(ref s)) => Ok(s.lock().unwrap().clone()),
            Err(e) if e.is_panic() => Err(e),
            _ => Ok(format!("{}", owned)),
        }
    }

    /// Run a build script: register declarations, find `func build(ctx)`,
    /// call it with the BuildContext value. Sets `build_state` so method
    /// dispatch can accumulate link flags and other state.
    pub fn run_build(
        &mut self,
        decls: &[Decl],
        state: crate::build_context::BuildState,
    ) -> Result<Value, RuntimeDiagnostic> {
        let ctx_value = state.to_value();
        self.build_state = Some(state);

        let registered = self.register_declarations(decls)
            .map_err(|e| RuntimeDiagnostic::new(e, Span::new(0, 0)))?;

        // Find func build — it's the entry point for build scripts
        let build_fn = registered.entry_fn
            .or_else(|| self.functions.get("build").map(|f| (**f).clone()))
            .ok_or_else(|| RuntimeDiagnostic::new(
                RuntimeError::Generic("build.rk has no func build()".into()),
                Span::new(0, 0),
            ))?;

        // If func build takes a parameter, pass ctx; otherwise call with no args
        let value = if build_fn.params.is_empty() {
            self.call_function(&build_fn, vec![], None)?
        } else {
            self.call_function(&build_fn, vec![ctx_value], None)?
        };
        // An error `build` returns, by `try` or by `return`, is a failed
        // build. It used to come back as an ordinary value and the build went
        // on without whatever the script hadn't got to yet: a `try` on a
        // missing directory skipped every `compile_c` after it, and the link
        // then failed on symbols nobody had compiled.
        if let Some(err) = Self::main_error_return(build_fn.ret_ty.as_ref(), &value) {
            let msg = self
                .describe_error_value(err)
                .map_err(|e| RuntimeDiagnostic::new(e, build_fn.span))?;
            return Err(RuntimeDiagnostic::new(
                RuntimeError::Generic(format!("build() returned an error: {msg}")),
                build_fn.span,
            ));
        }
        Ok(value)
    }

    /// Take the build state after a build script finishes.
    pub fn take_build_state(&mut self) -> Option<crate::build_context::BuildState> {
        self.build_state.take()
    }

    /// Run all tests in the program (test blocks + @test functions).
    /// Does NOT require an entry point.
    pub fn run_tests(&mut self, decls: &[Decl], filter: Option<&str>) -> Vec<TestResult> {
        let registered = match self.register_declarations(decls) {
            Ok(r) => r,
            Err(e) => {
                return vec![TestResult {
                    name: "<registration>".to_string(),
                    passed: false,
                    duration: std::time::Duration::ZERO,
                    errors: vec![format!("{}", e)],
                    skipped: None,
                    output: String::new(),
                }];
            }
        };

        // Same stack as `main` and every spawned task, so a test's recursion
        // depth doesn't depend on which entry point ran it (#759).
        crate::on_interp_stack(|| {
            let mut results = Vec::new();

            for test_decl in &registered.tests {
                if let Some(pat) = filter {
                    if !test_decl.name.contains(pat) {
                        continue;
                    }
                }
                results.push(self.run_single_test(&test_decl.name, &test_decl.body));
            }

            for test_fn in &registered.test_fns {
                if let Some(pat) = filter {
                    if !test_fn.name.contains(pat) {
                        continue;
                    }
                }
                results.push(self.run_test_function(test_fn));
            }

            results
        })
    }

    /// Run all benchmarks in the program.
    pub fn run_benchmarks(&mut self, decls: &[Decl], filter: Option<&str>) -> Vec<BenchmarkResult> {
        let registered = match self.register_declarations(decls) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("Registration error: {}", e);
                return vec![];
            }
        };

        let mut results = Vec::new();

        for bench in &registered.benchmarks {
            if let Some(pat) = filter {
                if !bench.name.contains(pat) {
                    continue;
                }
            }
            results.push(self.run_single_benchmark(&bench.name, &bench.body));
        }

        results
    }
}

impl Default for Interpreter {
    fn default() -> Self {
        Self::new()
    }
}

/// A runtime error.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("undefined variable `{0}`")]
    UndefinedVariable(String),

    #[error("undefined function `{0}`")]
    UndefinedFunction(String),

    #[error("{0}")]
    TypeError(String),

    #[error("division by zero; check divisor before dividing")]
    DivisionByZero,

    #[error("{0}")]
    IntegerOverflow(String),

    #[error("expected {expected} argument{}, got {got}", if *.expected == 1 { "" } else { "s" })]
    ArityMismatch { expected: usize, got: usize },

    #[error("no method `{method}` on type `{ty}`")]
    NoSuchMethod { ty: String, method: String },

    #[error("no field `{field}` on type `{ty}`")]
    NoSuchField { ty: String, field: String },

    #[error("index {index} out of bounds (length is {len})")]
    IndexOutOfBounds { index: i64, len: usize },

    #[error("resource is closed; cannot {operation} a closed {resource_type}")]
    ResourceClosed { resource_type: String, operation: String },

    #[error("panic: {0}")]
    Panic(String),

    #[error("no matching arm in match; add a wildcard `_` arm to handle all cases")]
    NoMatchingArm,

    #[error("multiple @entry functions found; only one `func main()` or `@entry` per program")]
    MultipleEntryPoints,

    #[error("no entry point found; add `func main()` or use `@entry`")]
    NoEntryPoint,

    /// The interpreter ran out of call depth. Reported rather than left to
    /// overflow the host stack, which killed the process with nothing printed.
    #[error("recursion too deep: {depth} nested calls, innermost `{function}`")]
    RecursionTooDeep { function: String, depth: usize },

    /// struct.targets/EX4: main returned the error branch of its `T or E`.
    #[error("{0}")]
    MainReturnedError(String),

    #[error("{0}")]
    Generic(String),

    #[error("exit with code {0}")]
    Exit(i32),

    // Control flow (not actual errors)
    #[error("return")]
    Return(Value),

    /// Break value plus the label it targets, if any (CF23/CF25). A loop only
    /// absorbs an unlabeled break or one naming itself; anything else keeps
    /// unwinding to the loop that owns the label.
    #[error("break")]
    Break(Value, Option<String>),

    /// Continue plus the label it targets, if any (CF24).
    #[error("continue")]
    Continue(Option<String>),

    /// Error propagation via try operator. The text only shows when one escapes
    /// uncaught — a `try` in a `test` block, which has no caller to hand the
    /// error to (std.testing/T20). The test runner appends the error's own
    /// `message()`; `Display` can't, having no interpreter to call it with.
    /// Native prints the same words (#932).
    #[error("{}", rask_stdlib::panic_messages::TRY_PROPAGATED_NOWHERE)]
    TryError(Value),

    /// `x!` on an absent optional (type.optionals/OPT13).
    #[error("! on a value that was absent")]
    ForcedAbsent,

    /// `r!` on an error result (type.errors/ER15). A separate case from
    /// ForcedAbsent because they are different mistakes: one had nothing there,
    /// the other had a failure it threw away. Both used to report "value was
    /// None", which for the error case names something that never happened.
    ///
    /// Carries the error's own `message()`. ER15 says `!` panics *using* it,
    /// and ctrl.panic/F3 wants a panic message to be a function of the failing
    /// operation's operands — here the operand is the error, and every error
    /// type has a `message()` (that's what E0344 enforces), so there is always
    /// something to print. Reporting only "was an error" threw away the one
    /// thing the reader wanted and had in hand (#1009).
    #[error("! on a value that was an error: {0}")]
    ForcedError(String),

    /// Assertion failed (assert expr) — stops test immediately
    #[error("{}", .0.framed("assertion failed"))]
    AssertionFailed(AssertDetail),

    /// Check failed (check expr) — test continues, marked failed
    #[error("{}", .0.framed("check failed"))]
    CheckFailed(AssertDetail),

    /// Test skipped via skip("reason")
    #[error("skipped: {0}")]
    TestSkipped(String),

    /// Test expects failure via expect_fail()
    #[error("expect_fail")]
    TestExpectFail,
}

/// What a failed `assert` or `check` has to say, and who gets to frame it.
///
/// The two forms are different things. A comparison is the compiler's own
/// account of operands it read — `1 == 2 (left: 1, right: 2)` — and reads as
/// "assertion failed: …". A hand-written message is the programmer's, and
/// native prints it alone: prefixing it says something the author already said
/// better.
///
/// One `String` for both meant no consumer could tell which it had, so the
/// `run` path prefixed unconditionally. The comparison form came out
/// "assertion failed: assertion failed: 1 == 2 (left: 1, right: 2)" and the
/// message form gained a prefix native never prints (#1098).
#[derive(Debug, Clone)]
pub enum AssertDetail {
    /// How the comparison read, or empty when the operands couldn't be
    /// evaluated a second time to report them.
    Comparison(String),
    /// The message the program wrote.
    Message(String),
}

impl AssertDetail {
    /// The whole line, with `kind` — "assertion failed" or "check failed" —
    /// supplied only where it belongs.
    pub fn framed(&self, kind: &str) -> String {
        match self {
            AssertDetail::Comparison(d) if d.is_empty() => kind.to_string(),
            AssertDetail::Comparison(d) => format!("{}: {}", kind, d),
            AssertDetail::Message(m) => m.clone(),
        }
    }
}

impl RuntimeError {
    /// Is this the program panicking, as opposed to failing some other way?
    ///
    /// struct.targets/EX4 puts a panic at exit 101 and an error returned from
    /// `main` at exit 1, and the distinction is the point: 101 says "a bug",
    /// 1 says "the program said no". Only `Panic` was counted here, so an
    /// overflow, a divide by zero, a forced `x!` on `none` and a failed
    /// `assert` all exited 1 on the interpreter while native exited 101 for
    /// every one of them.
    ///
    /// Panicking is what the *spec* says these do — OV1–OV4 and SH1 say
    /// "panics", OPT13 says `x!` panics when there's nothing to force — so the
    /// exit code follows the rule rather than the enum variant that happens to
    /// carry the message.
    ///
    /// Deliberately not here: `MainReturnedError` (EX4's exit-1 case),
    /// `UndefinedVariable`, `TypeError`, `NoSuchMethod` and friends — those are
    /// checker gaps surfacing at runtime, not the program panicking, and giving
    /// them 101 would say the program hit a bug in itself when it didn't.
    pub fn is_panic(&self) -> bool {
        matches!(
            self,
            RuntimeError::Panic(_)
                | RuntimeError::IntegerOverflow(_)
                | RuntimeError::DivisionByZero
                | RuntimeError::IndexOutOfBounds { .. }
                | RuntimeError::ForcedAbsent
                | RuntimeError::ForcedError(_)
                | RuntimeError::NoMatchingArm
                | RuntimeError::ResourceClosed { .. }
                | RuntimeError::AssertionFailed(_)
                | RuntimeError::RecursionTooDeep { .. }
        )
    }
}

/// Runtime error with source location for diagnostic display.
#[derive(Debug)]
pub struct RuntimeDiagnostic {
    pub error: RuntimeError,
    pub span: Span,
}

impl RuntimeDiagnostic {
    pub fn new(error: RuntimeError, span: Span) -> Self {
        Self { error, span }
    }
}

impl std::fmt::Display for RuntimeDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}", self.error)
    }
}

impl std::error::Error for RuntimeDiagnostic {}

/// Run a task block to its result, or the message it failed with. A `return`
/// in the block ends the task with that value.
/// The task's result, the way a closure call produces one: `return v` and a
/// `try` that leaves both end the block with their value (conc.async/S7), and
/// a value of type `T` filling a `T or E` result is its success side.
fn run_task_body(mut interp: Interpreter, body: Arc<rask_ast::expr::Expr>, ret: crate::value::ClosureRet) -> Result<Value, String> {
    let ended = match interp.eval_expr(&body) {
        Ok(val) => Ok(val),
        Err(diag) if matches!(diag.error, RuntimeError::Return(_) | RuntimeError::TryError(_)) => Err(diag.error),
        Err(diag) => return Err(interp.panic_message(&diag)),
    };
    interp
        .closure_outcome(&body, ended, ret)
        .map_err(|e| interp.panic_message(&RuntimeDiagnostic::new(e, body.span)))
}

/// A unit value to lend out where a reference is wanted and nothing is held.
static UNIT: Value = Value::Unit;
