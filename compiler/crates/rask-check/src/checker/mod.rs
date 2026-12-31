// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Type checker implementation.

use std::collections::{HashMap, HashSet};

use rask_ast::decl::Decl;
use rask_ast::NodeId;
use rask_ast::ty::TypeExpr;
use rask_resolve::{ResolvedProgram, SymbolId};

use rask_types::{FnParam, Type};

mod type_defs;
pub(crate) mod type_table;
mod inference;
mod errors;
mod parse_type;
mod borrow;
mod declarations;
mod sizes;
mod annotations;
mod check_pattern;
mod check_fn;
mod check_stmt;
mod check_expr;
mod unify;
mod generics;
mod gradual;
mod resolve;
pub mod operators;
mod validate;
mod derive;
mod clone_rule;
mod arg_labels;
mod visibility;
mod reads_as;
mod temporary;
mod unreachable;
mod expect_text;
pub use reads_as::ReadsAs;
pub use unreachable::Leaves;
pub use derive::WrapperFns;
pub(crate) mod resolved_types;

pub use type_defs::{CContext, Callee, CallModes, ConformanceCall, LiteralConversion, LiteralValue, TypedProgram, WrapperMethod, PlacedArg, receiver_name, ErasedError, BoxedAs};
pub use type_table::{primitive_spelling, Fit, CustomDecode, CustomEncode, TaskBound, TypeTable, WireHook, WrittenType};
pub use operators::{operator_interface, OperatorTarget};
pub use inference::{TypeConstraint, InferenceContext};
pub use errors::{ArgProblem, HoldsItself, WireHookProblem, TypeError, TypeArgSite, KeyFix, InvalidCastClass, IndexErrorKind, InterfaceBoundContext, KeptBy, TwoBranch, FreeConversion, ArrayViewWriteKind, ExpectTextMisuse, NotIterableShape};
pub use parse_type::resolve_type_expr;

pub use generics::{bind_header_patterns, header_pattern_names};
pub use declarations::{block_type_param_bounds, header_type_params};

use borrow::ActiveBorrow;

/// Binding mutability and origin — used to pick the right error message
/// when a read-only binding is mutated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingKind {
    /// `mut x` — rebindable, mutable
    Mut,
    /// A `mutate` parameter. Writable like `mut`, except that a whole
    /// assignment to one of type `any I` is refused: the caller lent its own
    /// value, whose type it fixed, so the callee can't swap in another.
    MutateParam,
    /// `let x` — deep-immutable local binding
    Let,
    /// A module-level `const`. One instance for the whole program, reachable
    /// from every task, so PS2 puts package-level mutable state behind a sync
    /// box rather than allowing a bare one to be written.
    ModuleConst,
    /// Default parameter (read-only; use `mutate` to allow mutation)
    Param,
    /// `with expr as v` — read-only with-binding (use `as mut v` to mutate)
    WithRead,
    /// `with v[a..b] as part`: a writable `[T]` whose elements are written
    /// but which is never re-pointed (type.arrays/AR7).
    WithView,
    /// A name a test or a pattern introduced, not a declaration: `if x? as v`
    /// (OPT19 binds a let), a match-arm payload, `catch e =>`, a `for` element
    /// in the default read-only mode (std.iteration/I1). Read-only like `let`,
    /// but there is no `let` to change — the fix depends on where it came from,
    /// which is what `Bound` carries.
    Bound(BoundFrom),
}

/// The source of an open `with v[a..b] as part`: its place, the depth of
/// the scope defining its root, and the first binding cut from it.
#[derive(Debug, Clone)]
pub(super) struct OpenCut {
    pub(super) path: Vec<String>,
    pub(super) depth: Option<usize>,
    pub(super) binding: String,
    pub(super) span: rask_ast::Span,
}

/// Where a `Bound` name came from, so the mutation error can name the remedy
/// that exists for that form instead of "add `mut`", which none of them accept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundFrom {
    /// `if x? as v`, `r is E as e`, a match-arm payload, `catch e =>`,
    /// `while q.pop()? as item`. The name is the payload the test proved
    /// present, read out of the scrutinee — writing to it can't reach back.
    Payload,
    /// A `for` element in the default mode. `for mutate x in xs` is the form
    /// that writes back (std.iteration/I1, I4).
    Element,
    /// `with v[i] as p` where `v` itself is read-only: a `let`, a plain
    /// parameter. Writing `p` writes back into `v`.
    ReadOnlySource,
    /// The receiver of `x?.m(…)` (OPT10), read out of `x` like a payload.
    /// The user never named it, so errors talk about the chain instead.
    Chain,
}

/// One enclosing loop, innermost last in `loop_forms`.
#[derive(Debug, Clone)]
pub struct LoopFrame {
    /// "while", "for" or "loop".
    pub form: &'static str,
    pub header: rask_ast::Span,
    pub label: Option<String>,
    /// What a `break v` produces: a `loop` in expression position has one,
    /// every other loop is a statement and has none.
    pub value: Option<Type>,
}

/// A deferred read-only-binding check. See `pending_mutations`.
#[derive(Debug, Clone)]
pub struct PendingMutation {
    pub root: String,
    pub ty: rask_types::Type,
    pub kind: BindingKind,
    pub span: rask_ast::Span,
    /// The object of each field or index step between the root and the
    /// written place. A write past a raw pointer lands in what it points at,
    /// not in the root, and only their solved types say where that is.
    pub steps: Vec<NodeId>,
    /// For a method call on the place: the receiver's type and the method.
    /// `None` for an assignment, which always writes.
    pub call: Option<PendingCall>,
}

/// A method call whose receiver's `self` mode is asked after solving.
#[derive(Debug, Clone)]
pub struct PendingCall {
    pub recv: rask_types::Type,
    pub method: String,
    /// The type parameter bounds where the call was written. A receiver of
    /// type `T` answers through them, and by the time the check runs the
    /// function's bounds are out of scope (#2159).
    pub bounds: HashMap<String, Vec<TypeExpr>>,
}

/// A `with s.staged() as x` whose payload is judged cloneable after solving:
/// an integer literal inside it has a type only once defaults land.
#[derive(Debug, Clone)]
pub struct PendingStaged {
    pub name: String,
    pub payload: rask_types::Type,
    /// The type parameter bounds where the block was written: a `T:
    /// Cloneable` payload clones.
    pub bounds: HashMap<String, Vec<TypeExpr>>,
    pub span: rask_ast::Span,
}

/// A deferred `mutate self` check on a receiver whose type wasn't solved yet.
/// See `pending_self_mutations`.
#[derive(Debug, Clone)]
pub struct PendingSelfMutation {
    pub root: String,
    pub ty: rask_types::Type,
    pub kind: BindingKind,
    pub method: String,
    pub span: rask_ast::Span,
    /// The type parameter bounds where the call was written.
    pub bounds: HashMap<String, Vec<TypeExpr>>,
}

impl BindingKind {
    pub fn is_read_only(&self) -> bool {
        matches!(
            self,
            BindingKind::Let
                | BindingKind::ModuleConst
                | BindingKind::Param
                | BindingKind::WithRead
                | BindingKind::Bound(_)
        )
    }
}

/// Classification of unsafe operations for auditing and tooling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnsafeCategory {
    PointerDeref,
    PointerDerefWrite,
    PointerArithmetic,
    PointerMethod,
    ExternCall,
    UnsafeFuncCall,
    Transmute,
    UnionFieldAccess,
    UncheckedArith,
}

pub struct TypeChecker {
    /// Symbol table from resolution.
    pub(super) resolved: ResolvedProgram,
    /// The stdlib files the program carries, handed on to `TypedProgram`.
    pub(super) stdlib_reach: rask_stdlib::Reach,
    /// Type registry.
    pub(super) types: TypeTable,
    /// Inference state.
    pub(super) ctx: InferenceContext,
    /// Types assigned to nodes.
    pub(super) node_types: HashMap<NodeId, Type>,
    /// Expressions that name a writable `[T]`: a `mutate` parameter, a
    /// `with` binding over a range, or a cut of one (type.arrays/AR6).
    pub(super) writable_views: std::collections::HashSet<NodeId>,
    /// Sources of the `with v[a..b] as part` blocks being checked, which the
    /// body reaches only through the bindings (type.arrays/AR7).
    pub(super) open_cut_sources: Vec<OpenCut>,
    /// While `open_cut_sources` is non-empty: places that are part of a
    /// larger place (`v` in `v.n`) or the receiver of `.len()`, judged by
    /// the expression around them instead.
    pub(super) cut_source_exempt: std::collections::HashSet<NodeId>,
    /// Bindings of the `comptime for` loops enclosing the code being checked.
    /// `has<A>()`, `get<A>()` and `is<T>()` on a reflect item are answered
    /// while the loop unrolls, so only these may ask them.
    /// Each with the index of the scope that defines it in `local_types`, so
    /// a name redeclared inside the body isn't mistaken for the binding.
    pub(super) comptime_for_bindings: Vec<(String, usize)>,
    /// `has`/`get`/`is` called on something that isn't such a binding, with
    /// the receiver's type — an error once solving says it's a reflect item.
    pub(super) pending_reflect_items: Vec<(Type, String, rask_ast::Span)>,
    /// Node ids typed while checking stdlib declarations. Only populated when
    /// the open-node census is switched on; see `tracing_open_nodes`.
    stdlib_typed_nodes: Option<std::collections::HashSet<NodeId>>,
    /// Where each node came from, for the census. A shape on its own says a
    /// variable survived but not which expression produced it, which is the
    /// only part you can act on. Only populated under `tracing_open_nodes`.
    pub(super) node_origins: HashMap<NodeId, (rask_ast::Span, &'static str)>,
    /// Types assigned to symbols (for bindings without annotations).
    pub(super) symbol_types: HashMap<SymbolId, Type>,
    /// Collected errors.
    pub(super) errors: Vec<TypeError>,
    /// XC3: (type, applied interface, using package) triples already reported. The
    /// same collision turns up at every bound and every call that needs it, and
    /// one error is the news.
    /// XC5: `extend` blocks whose methods carry the package that wrote them,
    /// because the block is on a type that package doesn't own. Filled as each
    /// block registers — the answer is a property of that block alone.
    pub(super) conformance_disambiguation: HashMap<NodeId, String>,
    pub(super) conformance_interfaces: HashMap<NodeId, String>,
    /// MN2: where each method name on a type was first defined by a block in
    /// this program, so a second block defining it is reported as a duplicate.
    pub(super) declared_methods: HashMap<(rask_types::TypeId, String), (rask_ast::Span, Option<String>)>,
    /// The `declared_methods` the compiler wrote for a `@binary` struct
    /// (type.binary/G1–G3), so writing one again says that, not "two blocks".
    pub(super) binary_methods: std::collections::HashSet<(rask_types::TypeId, String)>,
    pub(super) reported_ambiguous_conformances:
        std::collections::HashSet<(rask_types::TypeId, String, String)>,
    /// Current function's return type (for checking return statements).
    pub(super) current_return_type: Option<Type>,
    /// The shape of a written return type that was refused and reported
    /// (RC6, VS12): `current_return_type` is then `Error`, and a `return`
    /// value is still read against this, so it isn't blamed again (#2500).
    pub(super) refused_return_shape: Option<Type>,
    /// Checking a `test` or `benchmark` body, outside any closure. It has no
    /// return type either, but unlike a constant's initializer it has
    /// somewhere for a `try` to go: the error ends the test (std.testing/T20).
    pub(super) in_test_body: bool,
    /// Result type of each enclosing loop-as-expression, innermost last. A
    /// `break v` unifies `v` with the top of this; without it the loop's type
    /// was a fresh variable nothing ever wrote to, so `let found = loop { … }`
    /// stayed open however the breaks were typed.

    /// The form of each enclosing loop, innermost last — "while", "for" or
    /// "loop", plus where its header is.
    ///
    /// `loop` is the form that produces a value; the other two are statements
    /// and have none to give when their condition goes false (ctrl.flow/CF20,
    /// CF21). `break 42` inside a `while` was accepted silently, because the
    /// only question anyone asked was whether `loop_value_types` had a top —
    /// and it only ever does for a `loop` in expression position (#1090).
    pub(super) loop_forms: Vec<LoopFrame>,
    /// `loop_forms.len()` where the innermost `ensure` body began, if one is
    /// being checked. A `break` or `continue` that leaves the loops opened
    /// inside it, or a `return`, would leave the cleanup itself.
    pub(super) ensure_floor: Option<usize>,
    /// Each range expression's bound type, checked once literals settle.
    pub(super) pending_range_bounds: Vec<(Type, rask_ast::Span)>,
    /// What each `for` loop walks, judged once solved: a range of floats is a
    /// value (`rng.range(0.0..1.0)`) but has no next element to loop over.
    pub(super) pending_loop_ranges: Vec<(Type, rask_ast::Span)>,
    /// A receiver already inferred by the caller, which `check_method_call`
    /// takes instead of inferring it again. A `for` head infers the range of
    /// `(a..b).step(s)` first to see whether it's a float loop.
    pub(super) inferred_receiver: Option<(rask_ast::NodeId, Type)>,
    /// `[x; n]` sites, sized once literal defaults settle the element type.
    /// Types to measure against the 64 KiB a value can take, once literal
    /// defaults have settled them: array repeats, tuple and struct literals,
    /// and declared types. Each carries the type parameters in scope where it
    /// was written: `Buf<N>` inside `Buf`'s own methods has no size, and read
    /// after the scope closed, `N` looked like a length nobody had settled.
    pub(super) pending_value_sizes: Vec<(Type, rask_ast::Span, Vec<String>)>,
    /// TR20: `@resource` interfaces, checked for a consuming method once all are registered.
    pub(super) pending_resource_interfaces: Vec<(rask_types::TypeId, rask_ast::Span)>,
    /// Every value made (not a read of a binding, field or element), read
    /// once inference has settled whether each is a fixed array and of what
    /// (RC6).
    pub(super) pending_array_values: Vec<(rask_ast::NodeId, rask_ast::Span)>,
    /// Collection literals filling a slot whose written type was refused.
    /// RC6: values filling a slot whose written type was refused.
    pub(super) refused_slots: Vec<rask_ast::Span>,
    /// Function types whose parameter modes differ where the parameter's
    /// type was still open (an unsuffixed literal's): borrowed and `take`
    /// match once it settles to a type that copies (type.functions/FT3).
    /// Parameter type, expected, found, parameter index, span, type params
    /// in scope.
    pub(super) pending_fn_modes: Vec<(Type, Type, Type, usize, rask_ast::Span, Vec<String>)>,
    /// Current Self type (inside extend blocks).
    pub(super) current_self_type: Option<Type>,
    /// Interface bounds on the current function's type params (name → interface names).
    /// Lets `g.greet()` resolve against `T: Greeter` for static dispatch (#314).
    pub(super) current_type_param_bounds: HashMap<String, Vec<TypeExpr>>,
    /// Interface bounds from the enclosing `extend Foo<T> where T: Interface { }`
    /// block's own where-clause, distinct from a method's own bounds (those
    /// live on the method's `FnDecl` and are folded into
    /// `current_type_param_bounds` directly). A bound declared at the extend
    /// level covers every method in the block, so `check_fn` seeds
    /// `current_type_param_bounds` from this before layering the method's own
    /// bounds on top (#838).
    pub(super) current_impl_type_param_bounds: HashMap<String, Vec<TypeExpr>>,
    /// The lengths in scope in the function body being checked: its own
    /// `comptime` parameters (`N` in `<comptime N: usize>`) and its type's.
    /// `None` outside a body, where a bare parameter name could be either a
    /// type or a length.
    pub(super) current_comptime_params: Option<Vec<String>>,
    /// Derived bodies written and not yet checked (`derive.rs`), with the
    /// type whose methods they are.
    pub(super) pending_derived: Vec<(Decl, Option<rask_types::TypeId>)>,
    /// Checking a body the compiler wrote (`check_pending_derived`). It
    /// works on the type's author's behalf, so visibility doesn't apply, and
    /// its spans are synthetic: they name no file and so no package.
    pub(super) in_derived_body: bool,
    /// Where the body being written points: the declaration of the type whose
    /// method it is, so an error in a compiler-written `clone` names the type
    /// instead of line 1 (#2431). Empty for the wrapper functions, which
    /// many types share.
    pub(super) derive_span: rask_ast::Span,
    /// Spans of field reads written out from `v.(f.name)`. These may read
    /// another package's non-public fields; `private` still applies
    /// (encoding.md).
    pub(super) reflected_reads: std::collections::HashSet<rask_ast::Span>,
    /// Derived bodies checked, handed down with the program.
    pub(super) derived_decls: Vec<Decl>,
    /// Types `write_derived_methods` has already written for. Collection runs
    /// once for the stdlib and once for the program.
    pub(super) derived_written: std::collections::HashSet<rask_types::TypeId>,
    /// While auto-derive runs: which types will derive which methods, decided
    /// up front so a type can lean on its own (`derivable_methods`).
    pub(super) derive_assumed: std::collections::HashSet<(rask_types::TypeId, &'static str)>,
    /// The newtypes `type_has_method_in` is answering for, with the method.
    /// `type Tree = Vec<Tree>` has `clone` when `Vec<Tree>` does, which asks
    /// `Tree` again; asked a second time, the answer is yes, the same as a
    /// recursive struct is assumed to derive (#3119).
    pub(super) newtypes_asked: std::cell::RefCell<Vec<(rask_types::TypeId, String)>>,
    /// The `eq`/`hash` pairs written for wrapper types, and their symbols.
    pub(super) wrapper_fns: Vec<derive::WrapperFns>,
    pub(super) wrapper_symbols: HashMap<String, rask_resolve::SymbolId>,
    /// The generic `clone` functions written for a wrapper naming type
    /// parameters (`generic_wrapper_clone`).
    pub(super) generic_wrapper_clones: Vec<(Type, String)>,
    /// `TypedProgram::derived_generic_methods`.
    pub(super) derived_generic_methods: std::collections::HashSet<String>,
    pub(super) next_derived_id: u32,
    pub(super) derived_names: usize,
    /// Operator `eq` calls, as (call, receiver, argument) nodes. Decided once
    /// the operand types settle: two equal wrappers that need their parts'
    /// own `eq` go through the wrapper's function.
    pub(super) pending_wrapper_eq: Vec<(NodeId, NodeId, NodeId, rask_ast::Span, bool)>,
    /// `.clone()` calls, as (call, receiver) nodes, decided the same way: a
    /// wrapper has no `clone` of its own to call, so the call goes through
    /// the one written for its type, or is the value itself when a copy is
    /// a clone (#1611).
    pub(super) pending_wrapper_clone: Vec<(NodeId, NodeId)>,
    /// Those decided: call node → (callee node, function name).
    pub(super) wrapper_calls: HashMap<NodeId, (NodeId, String)>,
    /// `.clone()` calls on a wrapper a copy duplicates, `i64?`: the call is
    /// its receiver.
    pub(super) copied_clones: std::collections::HashSet<NodeId>,
    pub(super) copied_reads: std::collections::HashSet<NodeId>,
    /// Each method call's argument nodes, in order. Method arguments are
    /// checked as types inside the solver; this is how a coercion decided
    /// there finds the expression it applies to.
    pub(super) method_call_args: HashMap<NodeId, Vec<(NodeId, rask_ast::Span)>>,
    /// A collection filling a `Sequence<E>` slot (SEQ48): value node → the
    /// node of the `as_sequence()` call that wraps it.
    pub(super) sequence_coercions: HashMap<NodeId, NodeId>,
    /// Every index expression and its object, for `heap_index_derefs`.
    pub(super) index_objects: Vec<(NodeId, NodeId)>,
    /// String slices as values (`slices.rs`).
    pub(super) reads_as: ReadsAs,
    pub(super) filed_methods: type_defs::FiledMethods,
    /// Operator conformances whose block left the method to the type's own:
    /// (type, operator method, the name the conformance files it under).
    pub(super) operators_left_to_inherent: Vec<(rask_types::TypeId, String, String)>,
    /// The `extend` block (no interface) each type's method was declared in.
    pub(super) inherent_method_blocks: HashMap<(rask_types::TypeId, String), NodeId>,
    /// Each range index's start, end and `..=`, for the slice call it becomes.
    /// Scope stack for local variable types (innermost scope last).
    /// Tuple: (type, binding kind). Const bindings and default params are read-only.
    pub(super) local_types: Vec<HashMap<String, (Type, BindingKind)>>,
    /// Active borrows for aliasing detection (ESAD Phase 1).
    pub(super) borrow_stack: Vec<ActiveBorrow>,

    /// Pending generic call sites: (call NodeId, one fresh type var per type
    /// parameter, named by that parameter). Resolved after constraint solving to
    /// populate TypedProgram.call_type_args.
    ///
    /// A generic function named as a value (`v.map(keep)`, `let f = keep`) is
    /// an instantiation too, recorded under the name's own NodeId.
    pub(super) pending_call_type_args: Vec<(NodeId, Vec<(String, Type)>)>,
    /// `TypedProgram::module_function_values`.
    pub(super) module_function_values: HashMap<NodeId, type_defs::ModuleFunctionValue>,
    /// The callee name of the call being checked. A generic function in call
    /// position is instantiated by the call; anywhere else, by its own node.
    pub(super) callee_ident: Option<NodeId>,
    /// Type arguments written at a *method* call, keyed by the call's NodeId.
    ///
    /// `s.parse<i64>()` says what it wants and nothing carried it: the method's
    /// `T` became a fresh variable for the call site to settle, so with no
    /// annotation and no `??` there was nothing to settle it from and the
    /// binding was reported un-inferrable. Worse, the turbofish was decorative
    /// even when it did infer — `let x: f64 = "42".parse<i64>()!` type-checked
    /// and ran the float parse (#1029).
    pub(super) written_method_type_args: HashMap<NodeId, Vec<Type>>,
    /// A `for` loop's source as written, when it's a path (`b.h`), by its
    /// node: what an E0827 fix quotes.
    pub(super) loop_sources: HashMap<NodeId, String>,
    /// TR5 checks whose container hadn't resolved yet when the call was walked
    /// — `(argument node, was it an `as any Interface`, receiver, argument)`.
    pub(super) pending_interface_elem_coercions:
        Vec<(NodeId, bool, Type, Type, Option<String>)>,
    /// TR5 for a value whose slot settles during solving (a method argument,
    /// a `catch` handler's value, a `??` default): `(value node, slot type,
    /// value type, boxing package)`, read once both have settled.
    pub(super) pending_interface_coercions: Vec<(NodeId, Type, Type, Option<String>)>,
    /// ER18: the error a `try { … } catch e =>` handler is waiting for. Inner
    /// `try`s propagate to the innermost of these instead of to the enclosing
    /// function, which is what makes the handler cover the block.
    pub(super) try_block_errors: Vec<Type>,
    /// Interpolations that asked for `{:debug}`, by the `__fmt` call's NodeId.
    ///
    /// Every type derives Debug (std.fmt/G2), so `{:debug}` needs nothing of
    /// its value — only `{}` goes through Displayable (D3). One gate served
    /// both, so a plain struct was rejected for lacking a `to_string` it was
    /// never going to need, and the suggested fix told the user to add
    /// `Displayable` when they had asked for debug output (#1032).
    pub(super) fmt_spec_calls: HashMap<NodeId, rask_ast::fmt_spec::SpecType>,
    /// CALL6: the function each call resolves to, keyed by the call's NodeId.
    /// Free calls record here immediately; method calls record when their
    /// `HasMethod` constraint resolves.
    pub(super) call_targets: HashMap<NodeId, type_defs::Callee>,
    pub(super) interface_calls: HashMap<NodeId, rask_types::TypeId>,
    /// OR1: operator calls a conformance answered, keyed by the call's NodeId.
    pub(super) operator_targets: HashMap<NodeId, operators::OperatorTarget>,
    /// L9: literals built by their type's conformance.
    pub(super) literal_conversions: HashMap<NodeId, type_defs::LiteralConversion>,
    /// GT7: calls through a bound naming a generic interface.
    pub(super) conformance_calls: HashMap<NodeId, type_defs::ConformanceCall>,
    /// GT7: calls still waiting to learn which conformance they reach, by
    /// span. One still here once deferred calls are done has nothing left to
    /// decide it, and is reported.
    pub(super) waiting_conformance_calls: HashMap<(u16, usize, usize), (String, String, Vec<String>, rask_ast::Span)>,
    /// OR1: method calls that were operators before desugaring rewrote them.
    ///
    /// `a * b` and `a.mul(b)` are one node kind by the time the checker sees
    /// them, and only the first has to resolve against a declared conformance.
    /// Desugar is the last pass that knows, so it says.
    pub(super) operator_calls: std::collections::HashSet<NodeId>,
    /// The blocks that stand where a `comptime if` decided by module consts
    /// was (`const_branches`). One that leaves the function doesn't make
    /// the code after it dead: the source holds the other branch too.
    pub(super) decided_branches: std::collections::HashSet<NodeId>,
    /// The `comptime if`s emptied for the driver's first check
    /// (`const_branches::Decided::blanked`).
    pub(super) blanked_branches: std::collections::HashSet<NodeId>,
    /// A `x?.m(…)` receiver binding → how `x` was written, when it's a path.
    pub(super) chain_receivers: HashMap<String, Option<String>>,
    /// SymbolId → type param names for generic functions.
    /// Keyed by SymbolId (not name) to avoid collisions between
    /// same-named functions in different scopes.
    pub(super) fn_type_params: HashMap<SymbolId, Vec<String>>,
    /// The ones among them declared `comptime N: usize`: bound to a length
    /// (`f<3>()`, or the length of an array argument), never to a type.
    pub(super) fn_comptime_params: HashMap<SymbolId, Vec<String>>,
    /// Each declared function's parameter defaults, in parameter order, for
    /// the ones that have any. Placed into a call that leaves them out.
    pub(super) fn_defaults: HashMap<SymbolId, Vec<Option<rask_ast::expr::Expr>>>,
    /// SymbolId → (type param name → interface bounds) for generic functions.
    /// Used to check bound satisfaction at call sites (#314).
    pub(super) fn_type_param_bounds: HashMap<SymbolId, HashMap<String, Vec<TypeExpr>>>,
    /// The stdlib's `@lanewise` functions (type.simd/MM1).
    pub(super) lanewise_fns: HashSet<SymbolId>,
    /// A call to one of them being checked: its type parameter's variable,
    /// and the variable its parameters were checked against, which is a
    /// vector when the call is lane by lane.
    pub(super) lanewise_pending: HashMap<NodeId, (Type, Type)>,
    /// `TypedProgram::lanewise_calls`.
    pub(super) lanewise_calls: HashSet<NodeId>,
    /// Call-site bound obligations, verified after constraint solving resolves
    /// the type args to concrete types.
    pub(super) pending_bound_checks: Vec<validate::BoundObligation>,
    pub(super) pending_inferred_bounds: Vec<validate::InferredBinding>,
    /// A value boxed into `any I` while its type arguments were still open
    /// (`Wrap(v: 7)`): (value, interface, decl, interface args, span). Checked
    /// again once literals take their defaults.
    /// The open variables behind each `UnsettledInstance` reported, by its
    /// span. A `let` binding left open is reported at the binding instead,
    /// so the uses it reaches drop theirs (`report_unsettled_instance`).
    pub(super) unsettled_instance_vars: Vec<(rask_ast::Span, Vec<rask_types::TypeVarId>)>,
    /// ER3a: call-site disjointness obligations read off the callee's signature.
    /// Verified after constraint solving resolves the type-arg vars.
    pub(super) pending_disjointness: Vec<validate::DisjointObligation>,
    /// Whether we're inside an `unsafe {}` block (for validating pointer ops and extern calls).
    pub(super) in_unsafe: bool,
    /// Collected unsafe operations with their locations (for tooling/auditing).
    pub(super) unsafe_ops: Vec<(rask_ast::Span, UnsafeCategory)>,
    /// Was this call site inside `unsafe`? Recorded for calls that *name* a
    /// pointer method but whose receiver type isn't known yet. The constraint
    /// solver resolves those later, long after `in_unsafe` has been unwound, so
    /// it reads the flag from here instead of from the walk.
    pub(super) ptr_method_sites: std::collections::HashMap<rask_ast::Span, bool>,
    /// The `<U>` on a `p.cast<U>()`, by call site.
    ///
    /// Both halves of pointer-method checking need it — the eager path in
    /// `check_expr` and the solver in `resolve` — and only the walk sees the
    /// call's type arguments. Recorded here for the same reason
    /// `ptr_method_sites` is: the solver runs later and has only the span.
    pub(super) ptr_cast_targets: std::collections::HashMap<rask_ast::Span, Type>,
    /// Whether we're inferring an assignment target (union field writes are safe per UN3).
    pub(super) in_assign_target: bool,
    /// Whether we're inferring an expression in statement position (value discarded).
    /// Suppresses branch-type agreement for if/else and match.
    pub(super) in_stmt_expr: bool,
    /// The type the next expression's value fills, handed to an `if`/`match`
    /// /block/`??` by `infer_expr_expecting` and taken like `in_stmt_expr`.
    pub(super) slot_type: Option<Type>,
    /// Where the next expression's `is`/`? as` bindings can be read. Set by
    /// the parent just before inferring a condition operand; every other
    /// expression starts at "nowhere".
    pub(super) binding_reach: BindingReach,
    /// GC1/GC2: Pre-created type vars for functions with inferred params/return.
    /// Key is function name, value is (param_type_vars, return_type_var).
    pub(super) inferred_fn_types: HashMap<NodeId, (Vec<(String, Type)>, Type)>,
    /// GC1/GC18: functions checked as one copy per set of argument types.
    pub(super) gradual: gradual::Gradual,
    /// TR5: implicit interface coercion sites. NodeId of expression → the
    /// interface's symbol (`TypeTable::interface_symbol`).
    /// MIR lowering uses this to emit InterfaceBox instructions at coercion sites.
    pub(super) interface_coercions: HashMap<NodeId, type_defs::BoxedAs>,
    /// See `TypedProgram::interface_casts`.
    pub(super) interface_casts: HashMap<NodeId, type_defs::BoxedAs>,
    /// See `TypedProgram::erased_try_errors`.
    pub(super) erased_try_errors: HashMap<NodeId, type_defs::ErasedError>,
    /// See `TypedProgram::catch_block_errors`.
    pub(super) catch_block_errors: HashMap<NodeId, Type>,
    /// See `TypedProgram::arm_widenings`.
    pub(super) arm_widenings: HashMap<NodeId, Type>,
    /// CB1/CB2: function values coerced to a C function pointer, and where.
    pub(super) c_fn_pointers: HashMap<NodeId, rask_ast::Span>,
    /// CB3: externs whose callback takes a closure through a context pointer.
    pub(super) c_contexts: HashMap<String, type_defs::CContext>,
    /// PP4: each extern that stands for a C function-like macro, by symbol.
    pub(super) c_macros: HashMap<NodeId, type_defs::CMacroDef>,
    /// PP4: each macro call, as typed.
    pub(super) c_macro_calls: HashMap<NodeId, rask_c_parse::cexpr::MacroCall>,
    /// PP4: C spellings of C structs whose Rask name differs (`@c_name`), by
    /// type.
    /// With the header each is declared in, when an import says.
    pub(super) c_names: HashMap<rask_types::TypeId, (rask_ast::attr::CName, Option<String>)>,
    /// PP4: each extern function, for typing a macro body that calls one:
    /// parameter types, result type, variadic.
    pub(super) c_functions: HashMap<String, (Vec<rask_ast::ty::TypeExpr>, Option<rask_ast::ty::TypeExpr>, bool)>,
    /// Externs declared with `...`: a call may pass more than they list.
    pub(super) variadic_externs: std::collections::HashSet<String>,
    /// Variadic arguments whose type isn't settled yet, checked after solving.
    pub(super) pending_variadic: Vec<(Type, rask_ast::Span)>,
    /// The `extern "C"` functions with bodies, which C can call (CB1).
    pub(super) extern_c_fns: std::collections::HashSet<SymbolId>,
    /// ER31a: `try` sites where the propagated error gets wrapped in a variant
    /// of the enclosing function's error enum. NodeId of the `try` expression →
    /// the wrapping variant. Both backends read this to build the enum value.
    pub(super) error_wraps: HashMap<NodeId, rask_types::ErrorWrap>,
    /// What each pattern resolved to, by the pattern's id.
    pub(super) pattern_targets: HashMap<NodeId, rask_types::PatternTarget>,
    /// Type tests on a `T or E` whose side is settled once inference is:
    /// (pattern, scrutinee, the type it names).
    pub(super) pending_pattern_sides: Vec<(NodeId, Type, Type)>,
    /// Constants in patterns whose type wasn't solved when the arm was
    /// checked: (name, type, span). Judged after solving (type.enums/PM9).
    pub(super) pending_constant_patterns: Vec<(String, Type, rask_ast::Span)>,
    /// ER31a: `try` sites whose source error type wasn't known yet and whose
    /// target error enum could wrap it. Settled after constraint solving.
    /// (`try` node, source error, target error, span).
    pub(super) pending_try_errors: Vec<(NodeId, Type, Type, rask_ast::Span)>,
    /// ER14a: `??` sites whose right side is still wrapped, so the whole
    /// expression keeps the optional shape. Both backends read this to know
    /// whether the present path yields the payload or the operand as-is.
    pub(super) fallback_keeps_shape: std::collections::HashSet<NodeId>,
    /// ER9: values handed back by a `return` that land on the error side.
    pub(super) err_returns: std::collections::HashSet<NodeId>,
    /// The solver's last retry of the shape constraints: nothing else will
    /// move, so a constraint that would rather wait has to commit now.
    pub(super) final_shape_pass: bool,
    /// `x ?? 0` whose operand was still open when its statement finished
    /// solving. Carried from solve to solve, and settled for good by
    /// `resolve_carried_coalesce` once the operators waiting on literals have
    /// answered.
    pub(super) carried_coalesce: Vec<TypeConstraint>,
    /// Set while `resolve_carried_coalesce` runs: nothing is left to wait for.
    pub(super) late_coalesce: bool,
    /// `5 ?? 0`, or a generic that returned its unsuffixed argument: never
    /// absent, reported once defaulting has given the number its type.
    /// (`??` node, operand, operand span, default span, `??` span)
    pub(super) pending_literal_coalesce: Vec<(NodeId, Type, rask_ast::Span, rask_ast::Span, rask_ast::Span)>,
    /// ER16b: `try` nodes that are the left half of a `try … ??` composite.
    /// Only there may a `try` take a flat `T? or E` operand (ER47).
    pub(super) flat_try_sites: std::collections::HashSet<NodeId>,
    /// ER16a: steps of the postfix chain currently under a `try`, excluding the
    /// outermost. The first one to come back `T or E` is where the `try`
    /// attaches, and the rest of the chain sees its payload.
    pub(super) try_chain_steps: std::collections::HashSet<NodeId>,
    /// ER16a: the step that took the `try`, with the error type it propagates.
    /// Set while a chain is being inferred, taken by the `try` node.
    pub(super) try_chain_unwrapped: Option<(NodeId, Type)>,
    /// `return try x` with `x` still open: the success type the return
    /// expects, for `x` to take if nothing else settles it (#961). Settled in
    /// `solve_constraints`, after everything else has had its say.
    pub(super) open_try_returns: Vec<(Type, Type, rask_ast::Span)>,
    /// ER16a: `try` node → the chain step it attaches to, when that isn't the
    /// operand itself. Lowering reads this to put the branch in the same place
    /// the checker did.
    pub(super) try_chain_placement: HashMap<NodeId, NodeId>,
    /// ER22: the type `else as e` binds, keyed by the `if … is` node.
    pub(super) else_binding_types: HashMap<NodeId, Type>,
    /// `??` nodes whose left side is an index expression. `m[k]` panics on a
    /// miss instead of yielding a `T?`, so a `??` after it is the mistake
    /// people actually make, and the fix is `.get(k)` rather than anything
    /// about the `??` itself (#645). Recorded during the walk because by the
    /// time the operand's type settles, the syntax is out of reach.
    pub(super) coalesce_index_operands: std::collections::HashSet<NodeId>,
    /// ER20: Collected error types from `try` calls in error-accumulation
    /// mode, each with where it came from.
    pub(super) inferred_errors: Vec<(Type, rask_ast::Span)>,
    /// GC7: the error sides of whole `T or E` / `T?` values returned while
    /// the error union was being collected (`return positive(n)` beside a
    /// `try`). Also in `inferred_errors`; kept here so the finished union can
    /// be checked against each, as a written signature would be.
    pub(super) whole_error_returns: Vec<(Type, rask_ast::Span)>,
    /// GC7: the returns of a function whose whole return type is open, held
    /// back until its body is checked: (value type, value node, span). Only
    /// then is it known whether any returns an error, which makes the shape
    /// `T or E` instead of `T`. Coerced one at a time, the first `return n *
    /// 2` settled it to `i64` and a later `return Bad(n: n)` didn't fit
    /// (#2912). `None` while not holding.
    pub(super) held_returns: Option<Vec<(Type, Option<NodeId>, rask_ast::Span)>>,
    /// ER20: Whether we're collecting errors instead of unifying them.
    pub(super) accumulate_errors: bool,
    /// Types for binding names and parameters, keyed by (span.start, span.end).
    pub(super) span_types: HashMap<(usize, usize, u16), Type>,
    /// GC9: methods whose `self` is mutable — declared `mutate self`/`take self`,
    /// or a private method the inference decided writes through self. Keyed by
    /// the method's span so lowering can look up the answer instead of working
    /// the rule out a second time.
    pub(super) mutate_self_fns: std::collections::HashSet<NodeId>,
    /// GC9: private methods with a plain `self` the inference decided give
    /// it away, so they're `take self` (#2737). Filled with the signatures
    /// (`infer_self_mode_from_places`), read by check_fn. Not in
    /// `mutate_self_fns`.
    pub(super) take_self_fns: std::collections::HashSet<NodeId>,
    /// `with` blocks that hold a lock for their body (see `TypedProgram`).
    pub(super) lock_withs: std::collections::HashSet<NodeId>,
    /// Each checked function's signature, by `FnDecl::id`, with inference
    /// variables still in it until the program is finished.
    pub(super) fn_sigs: HashMap<NodeId, rask_types::FnSignature>,
    /// Each method's declaration span, by `FnDecl::id`, so a message can
    /// point at a method found through its `MethodSig::decl`.
    pub(super) method_spans: HashMap<NodeId, rask_ast::Span>,
    /// Each module const's type and each extern's signature, by `Decl` id,
    /// with inference variables still in them until the program is finished.
    pub(super) const_types: HashMap<NodeId, Type>,
    pub(super) extern_sigs: HashMap<NodeId, rask_types::FnSignature>,
    /// CV1–CV10: cast/convert sites validated after literal defaults resolve
    /// their source types. Deferred so `1 as bool` sees `i32`, not a fresh var.
    pub(super) pending_casts: Vec<check_expr::PendingCast>,
    pub(super) pending_boxings: Vec<check_expr::PendingBoxing>,
    /// `transmute` calls, settled once inference has: (source, target, span).
    /// Each `transmute`'s source and target, its span, and the type
    /// parameters in scope where it was written.
    pub(super) pending_transmutes: Vec<(Type, Type, rask_ast::Span, Vec<String>)>,
    /// `for mutate` loops: the source's node, type and span. Judged once the
    /// source's type has settled, since a method call's often hasn't (SEQ45).
    pub(super) pending_for_mutate: Vec<(rask_ast::NodeId, Type, rask_ast::Span)>,
    /// #310: index sites validated after literal defaults resolve their index
    /// type. Deferred so `v[0]` sees `i32`, not a fresh literal var.
    pub(super) pending_index: Vec<check_expr::PendingIndex>,
    /// `v[4]` with an index known at compile time: checked against a
    /// vector's lane count once the container is solved (type.simd/LA1).
    pub(super) pending_lane_index: Vec<check_expr::PendingLaneIndex>,
    /// Field/index writes whose root type was still a variable when the
    /// statement was walked. Judged in `validate_pending_mutations`, so a write
    /// through a `Handle`/`Link` bound by optional narrowing is recognised for
    /// what it is instead of being reported as mutating a `let`.
    pub(super) pending_mutations: Vec<PendingMutation>,
    /// A method call's arguments, kept until the method resolves: its
    /// parameters' modes say which need a `mutate` marker and a writable
    /// place (#2338). Judged in `validate_method_arg_markers`.
    pub(super) pending_method_args: Vec<check_expr::PendingMethodArgs>,
    /// A resolved method call's parameters, in declaration order.
    pub(super) method_call_params: HashMap<NodeId, Vec<check_expr::CallParam>>,
    /// How each resolved method call's method takes `self`.
    pub(super) method_self_params: HashMap<NodeId, rask_types::SelfParam>,
    /// `x.method()` where `method` looked like `mutate self` but the receiver
    /// was still a type variable. Judged in `validate_pending_mutations`, where
    /// the receiver has a real type to answer from instead of the union of
    /// every stdlib method name (#928).
    pub(super) pending_self_mutations: Vec<PendingSelfMutation>,
    /// Staged blocks whose payload must clone (ST1). Judged in
    /// `validate_pending_staged`, after literal defaults.
    pub(super) pending_staged: Vec<PendingStaged>,
    /// Closure accesses that collided with a call's loan while the body was
    /// walked (AL2), judged once types are solved.
    pub(super) pending_aliasing: Vec<borrow::PendingAliasing>,
    /// Suppressions from the enclosing function's `@allow(...)` attributes.
    /// Statements carry no attributes, so a per-site `@allow` isn't expressible;
    /// the function is the smallest scope the AST offers.
    pub(super) allowed_warnings: Vec<String>,
    /// Per scope: whether a name is bound to a string the compiler will know —
    /// a literal or a `comptime { … }` block. `value.(name)` is a compile-time
    /// rewrite to a direct field access (ctrl.comptime/CT53), so only these can
    /// name a field. Mirrors MIR's `comptime_strings`, which does the rewrite.
    ///
    /// A stack rather than one set, because it has to shadow the way bindings
    /// do: an inner `let which = f()` must not make an outer comptime `which`
    /// unusable after the block ends. `false` is an explicit "not knowable
    /// here", which is what shadows an outer `true`.
    pub(super) comptime_string_names: Vec<HashMap<String, bool>>,
    /// ST1: the `with` binding sources seen so far, by node id. A `staged()`
    /// call is legal in exactly these positions — it hands back a working copy
    /// that commits when a scope ends, so it needs one — and the check that
    /// rejects it everywhere else asks here. Recorded before the source is
    /// inferred, so the method call finds it.
    pub(super) with_source_ids: std::collections::HashSet<rask_ast::NodeId>,
    /// `staged()` calls already reported. A body can be inferred more than once
    /// and the error is about where the call sits, not about a type.
    pub(super) staged_reported: std::collections::HashSet<rask_ast::NodeId>,
    /// Calls that wrote a named argument, checked once callees are settled.
    pub(super) labeled_calls: Vec<arg_labels::LabeledCall>,
    /// Every method call with where it was written, for the visibility check.
    pub(super) method_calls: Vec<visibility::PlacedCall>,
    /// Parameter types a closure literal's slot gives it, keyed by the
    /// closure's node. Set by `infer_expr_expecting` just before the closure
    /// is checked, so an unannotated parameter has its type while the body is
    /// checked rather than only after.
    pub(super) closure_param_expectations: HashMap<NodeId, Vec<FnParam>>,
    /// The slot a generic struct literal fills, keyed by the literal. Its
    /// type arguments come from there when none are written: `Gen(v: one)`
    /// into `Gen<*func()>` is a `Gen<*func()>`, so `one` is coerced to the
    /// pointer instead of fixing `T` as `func()` first (#2429).
    pub(super) struct_lit_expectations: HashMap<NodeId, Type>,
    /// A closure parameter with neither a mode nor a type written, checked
    /// before its slot was known (`v.take_all().reduce(|a, b| …)`: the method
    /// resolves after its arguments). Keyed by the parameter's type variable,
    /// which the closure's `Fn` type carries until it meets the slot; a `take`
    /// slot makes the parameter `take` there (mem.closures/CP4).
    pub(super) open_closure_params: HashMap<rask_types::TypeVarId, (NodeId, usize)>,
    /// Closure literals written directly as a call argument, the only ones
    /// whose parameters stay open for the slot.
    pub(super) slot_closures: HashSet<NodeId>,
    /// The closure parameters a `take` slot settled that way, applied to the
    /// closure's recorded type when checking ends.
    pub(super) closure_params_taken: HashSet<(NodeId, usize)>,
    /// Writes to an open closure parameter, held until checking ends: one
    /// a `take` slot claims may be written, one left borrowed may not.
    pub(super) open_param_writes: Vec<((NodeId, usize), TypeError)>,
    /// The return type a closure literal's slot gives it, when that is a
    /// `T or E`. The body is checked against it the way a function body is
    /// checked against its declared return: a bare `return`, or a body of
    /// type `T`, is the success branch.
    pub(super) closure_return_expectations: HashMap<NodeId, Type>,
    /// The closures that are `spawn` bodies. A task block's value is the
    /// task's result (conc.async/H5), so its last statement is its result,
    /// unlike a written closure's `{ }` body.
    pub(super) task_bodies: HashSet<NodeId>,
    /// Every integer literal, checked against its final type once solving is
    /// done. Deferred because the type is usually a var at the point the literal
    /// is seen. (value, whether the text was above `i64::MAX`, type, span).
    pub(super) pending_int_literals: Vec<(i128, bool, Type, rask_ast::Span)>,
    /// L9: every unsuffixed literal, for the ones that land in a type built
    /// from literals.
    pub(super) pending_literals: Vec<(NodeId, check_expr::PendingLiteral, rask_ast::Span)>,
    /// Literals written as `match` patterns. One of a type built from
    /// literals can't be switched on (L9).
    pub(super) pattern_literals: std::collections::HashSet<NodeId>,
    /// Module constants whose value is known here: a literal, a nominal
    /// type's constructor around one, or another such constant. A constant
    /// pattern with a known value counts as that literal for dead arms and
    /// bool coverage (type.enums/PM9). By the const's `Decl` id.
    pub(super) const_values: HashMap<NodeId, rask_ast::expr::Literal>,
    /// The module constants an annotation argument may name (type.annotations/AN3).
    pub(super) annotation_consts: HashMap<String, annotations::ConstArg>,
    /// D2: `discard` on a Copy type, checked after literal defaulting.
    /// `let n = 7` is an unsolved integer var while the body is walked, so
    /// asking at the statement missed the commonest spelling of the case.
    pub(super) pending_discards: Vec<(String, Type, rask_ast::Span)>,
    /// Matches whose scrutinee was still an open variable when the arms were
    /// walked, and that have no arm for the values the others don't name.
    ///
    /// `let x = 5` is an unsuffixed literal, so its type isn't `i64` until
    /// defaults land — and asking then is the whole point, since a match on an
    /// integer is exactly the shape that needs a wildcard (#1090).
    pub(super) pending_match_wildcards: Vec<(Type, bool, rask_ast::Span)>,
    /// `b.(comptime { … })` blocks whose value was still open when the access
    /// was walked. An unsuffixed literal is exactly that, and `comptime { 42 }`
    /// is the case worth catching (#1090).
    pub(super) pending_comptime_field_names: Vec<(Type, rask_ast::Span)>,
    /// Calls written on a type parameter itself, `T.zero()` (`type.generics/GF7`),
    /// so the bound's signature can be held to taking no `self`.
    pub(super) type_param_static_calls: std::collections::HashSet<rask_ast::NodeId>,
    /// Method calls whose receiver was still an inference variable when solving
    /// finished — retried after literal defaults land (`retry_deferred_methods`).
    pub(super) deferred_methods: Vec<TypeConstraint>,
    /// The type parameters and bounds in scope where a put-off method call or
    /// `for` source was written, keyed by its node. A retry can run after the
    /// checker has left that function, and then `T` would mean nothing:
    /// `inner(xs) + x` in a `T: Numeric` generic came back "no method `add` on
    /// `T`" (#2587), and `for x in f(item)` with `f` a closure parameter
    /// slipped past "`T` can't be iterated" (#3002).
    pub(super) deferred_scopes: HashMap<NodeId, std::rc::Rc<resolve::GenericScope>>,
    /// Field accesses and `for` items whose receiver or source was still open
    /// when the leftovers pass ran — a closure parameter, or the result of a
    /// call that itself deferred, which settle later.
    pub(super) deferred_shapes: Vec<TypeConstraint>,
    /// RC1/RC3: container-typed sites (bindings, params, returns, fields, alias
    /// targets) validated after solving, so an inferred `Vec.new()` element that
    /// unifies to a resource is caught. (Span, container type).
    pub(super) pending_container_sites: Vec<(rask_ast::Span, Type)>,
    /// RC5: method calls on a `Vec` or `Map`, with the receiver as resolved
    /// then. Checked after solving, once the element type is settled, for a
    /// method that would drop or copy an element that must be consumed.
    pub(super) pending_element_uses: Vec<(rask_ast::Span, Type, String)>,
    /// `for` loops over a value rather than a place, with its type: the loop
    /// owns it, so its elements mustn't need consuming.
    pub(super) pending_owned_loops: Vec<(rask_ast::Span, Type)>,
    /// `@noreturn` bodies, with the function's name and where it ends, checked
    /// after solving for a path that reaches the end.
    pub(super) pending_noreturn_bodies: Vec<(String, Vec<rask_ast::stmt::Stmt>, rask_ast::Span)>,
    /// SH10: struct fields and enum payloads that spell a `Shared`, checked
    /// for a box cycle once every declaration is registered, since the cycle
    /// can close through a type declared later. (Owner, field, type, span).
    pub(super) pending_shared_fields: Vec<(String, String, Type, rask_ast::Span)>,
    /// Bare names in patterns read as a type test (`r is ParseError`), by
    /// pattern. See `TypedProgram::type_test_patterns`.
    pub(super) type_test_patterns: HashMap<NodeId, String>,
    /// Bare `Pair(a, b)` patterns that matched a struct. See
    /// `TypedProgram::struct_shorthand_patterns`.
    pub(super) struct_shorthand_patterns: std::collections::HashSet<NodeId>,
    /// Patterns already reported as the wrong shape for their value (E0420).
    /// A match holding one isn't checked for exhaustiveness: what the arm
    /// meant to cover is unknown, and "missing `Circle`" beside "test the
    /// `Circle` branch first" says the same thing twice.
    pub(super) misshapen_patterns: std::collections::HashSet<rask_ast::NodeId>,
    /// Calls whose labels or defaults moved their arguments: call → where each
    /// parameter's argument comes from (`arg_labels`).
    pub(super) arg_places: HashMap<NodeId, Vec<arg_labels::Placement>>,
    /// What each call's parameters do with their arguments. See
    /// `TypedProgram::call_modes`.
    pub(super) call_modes: HashMap<NodeId, type_defs::CallModes>,
    /// Placed calls whose arguments are bound to temporaries first
    /// (`arg_labels::plan_hoist`).
    pub(super) arg_hoists: HashMap<NodeId, arg_labels::ArgHoist>,
    /// ER3/ER4: `T or E` sites in type declarations (struct/enum/union/alias),
    /// validated after `register_impl_methods` so an error type whose `message()`
    /// comes from an `extend` block is recognized regardless of declaration order.
    pub(super) pending_result_validations: Vec<(Type, rask_ast::Span)>,

    /// ER14a: `catch` bodies that yield nothing while the scrutinee's success
    /// type is still open. Unifying the guess eagerly let whichever such catch
    /// ran first decide the type, so a later, better-typed use of the same
    /// value failed instead of the catch that's actually wrong (#876).
    /// Checked once solving (and literal defaulting) is done, against
    /// whatever the success type actually settled to.
    pub(super) pending_catch_void_checks: Vec<(Type, rask_ast::Span)>,
    /// conc.sync/SH9: payloads of `Shared.take()` calls, checked for
    /// linearity once `Shared.new(5)` has defaulted its literal, with the
    /// type parameters in scope at the call.
    pub(super) pending_shared_takes: Vec<(Type, Option<NodeId>, rask_ast::Span, Vec<String>)>,
    pub(super) generic_shared_takes: HashMap<NodeId, String>,
    /// Method call arguments written `E.V`: the call's node, the argument's
    /// node, the variant and its span. Asked once every call has resolved,
    /// against `order_calls` (mem.atomics/AT6).
    pub(super) pending_atomic_orders: Vec<(NodeId, NodeId, String, rask_ast::Span)>,
    /// Calls to an operation declared `@acquires` or `@releases`: its name,
    /// that declaration, and the type of its last parameter, the order.
    pub(super) order_calls: HashMap<NodeId, (String, rask_ast::decl::DeclaredEffects, Type)>,
}

impl TypeChecker {
    /// Record that `value` is going into a position declared as `target`, and
    /// may need `T?` / `T or E` layers added on the way in.
    ///
    /// **Every position that coerces goes through here.** The rule itself lives
    /// in one place (`resolve_coercion`) keyed by one enum (`CoercionSite`,
    /// shared with MIR lowering). Before this, each position decided for itself
    /// whether to widen or to plain-unify, so the same rule got a different
    /// answer depending on which code path reached it — `f(2)` widened a bare
    /// `2` into an `i64?` parameter and `w.m(2)` rejected it (#701).
    ///
    /// The decision is deferred: whether a value needs wrapping depends on the
    /// target's shape, and at an argument or a field the target is often still
    /// an inference variable when the position is first visited.
    ///
    /// `value_node` is the expression going in; only a bare `return` has
    /// none. Some decisions reach a backend keyed by it: ER32's error branch
    /// boxes a concrete error into `any Interface` at the value, a collection
    /// filling a `Sequence<T>` slot gets `as_sequence()` written around it
    /// (SEQ48), and a function filling a `*func` slot passes its code address
    /// (CB1). Struct fields and array elements once went in without it, and
    /// C got a closure block where it wanted code (#2421).
    pub(super) fn coerce_into(
        &mut self,
        site: rask_ast::coercion::CoercionSite,
        value: Type,
        target: Type,
        value_node: Option<NodeId>,
        span: rask_ast::Span,
    ) {
        self.ctx.add_constraint(inference::TypeConstraint::Coerce {
            value,
            target,
            site,
            value_node,
            span,
        });
    }

    /// Create a new type checker.
    pub fn new(resolved: ResolvedProgram, target: rask_ast::Target) -> Self {
        let mut types = TypeTable::new(target);
        types.set_packages(
            resolved.package_imports.clone(),
            resolved.dependency_paths.clone(),
            resolved.file_packages.clone(),
        );
        Self {
            resolved,
            stdlib_reach: rask_stdlib::Reach::everything(),
            conformance_disambiguation: HashMap::new(),
            conformance_interfaces: HashMap::new(),
            declared_methods: HashMap::new(),
            binary_methods: std::collections::HashSet::new(),
            reported_ambiguous_conformances: std::collections::HashSet::new(),
            types,
            ctx: InferenceContext::new(),
            node_types: HashMap::new(),
            writable_views: std::collections::HashSet::new(),
            open_cut_sources: Vec::new(),
            cut_source_exempt: std::collections::HashSet::new(),
            node_origins: HashMap::new(),
            comptime_for_bindings: Vec::new(),
            pending_reflect_items: Vec::new(),
            stdlib_typed_nodes: None,
            symbol_types: HashMap::new(),
            errors: Vec::new(),
            current_return_type: None,
            refused_return_shape: None,
            in_test_body: false,
            loop_forms: Vec::new(),
            ensure_floor: None,
            pending_range_bounds: Vec::new(),
            pending_loop_ranges: Vec::new(),
            inferred_receiver: None,
            pending_value_sizes: Vec::new(),
            pending_resource_interfaces: Vec::new(),
            pending_array_values: Vec::new(),
            refused_slots: Vec::new(),
            pending_fn_modes: Vec::new(),
            current_self_type: None,
            current_type_param_bounds: HashMap::new(),
            current_impl_type_param_bounds: HashMap::new(),
            current_comptime_params: None,
            pending_derived: Vec::new(),
            in_derived_body: false,
            derive_span: rask_ast::Span::new(0, 0),
            reflected_reads: std::collections::HashSet::new(),
            derived_decls: Vec::new(),
            derived_written: std::collections::HashSet::new(),
            derive_assumed: std::collections::HashSet::new(),
            newtypes_asked: std::cell::RefCell::new(Vec::new()),
            wrapper_fns: Vec::new(),
            wrapper_symbols: HashMap::new(),
            generic_wrapper_clones: Vec::new(),
            derived_generic_methods: std::collections::HashSet::new(),
            next_derived_id: derive::DERIVED_ID_BASE,
            derived_names: 0,
            pending_wrapper_eq: Vec::new(),
            pending_wrapper_clone: Vec::new(),
            copied_clones: std::collections::HashSet::new(),
            copied_reads: std::collections::HashSet::new(),
            wrapper_calls: HashMap::new(),
            method_call_args: HashMap::new(),
            sequence_coercions: HashMap::new(),
            index_objects: Vec::new(),
            reads_as: ReadsAs::default(),
            filed_methods: Default::default(),
            operators_left_to_inherent: Vec::new(),
            inherent_method_blocks: HashMap::new(),
            local_types: Vec::new(),
            borrow_stack: Vec::new(),

            pending_call_type_args: Vec::new(),
            module_function_values: HashMap::new(),
            callee_ident: None,
            written_method_type_args: HashMap::new(),
            loop_sources: HashMap::new(),
            pending_interface_elem_coercions: Vec::new(),
            pending_interface_coercions: Vec::new(),
            try_block_errors: Vec::new(),
            fmt_spec_calls: HashMap::new(),
            call_targets: HashMap::new(),
            interface_calls: HashMap::new(),
            operator_targets: HashMap::new(),
            literal_conversions: HashMap::new(),
            conformance_calls: HashMap::new(),
            waiting_conformance_calls: HashMap::new(),
            operator_calls: std::collections::HashSet::new(),
            decided_branches: std::collections::HashSet::new(),
            blanked_branches: std::collections::HashSet::new(),
            chain_receivers: HashMap::new(),
            fn_type_params: HashMap::new(),
            fn_comptime_params: HashMap::new(),
            fn_defaults: HashMap::new(),
            fn_type_param_bounds: HashMap::new(),
            lanewise_fns: HashSet::new(),
            lanewise_pending: HashMap::new(),
            lanewise_calls: HashSet::new(),
            pending_bound_checks: Vec::new(),
            pending_inferred_bounds: Vec::new(),
            unsettled_instance_vars: Vec::new(),
            pending_disjointness: Vec::new(),
            in_unsafe: false,
            unsafe_ops: Vec::new(),
            ptr_method_sites: HashMap::new(),
            ptr_cast_targets: HashMap::new(),
            inferred_fn_types: HashMap::new(),
            gradual: gradual::Gradual::default(),
            in_assign_target: false,
            in_stmt_expr: false,
            slot_type: None,
            binding_reach: BindingReach::Nowhere(DeadBinding::NotACondition),
            interface_coercions: HashMap::new(),
            interface_casts: HashMap::new(),
            erased_try_errors: HashMap::new(),
            catch_block_errors: HashMap::new(),
            arm_widenings: HashMap::new(),
            c_fn_pointers: HashMap::new(),
            extern_c_fns: std::collections::HashSet::new(),
            c_contexts: HashMap::new(),
            c_macros: HashMap::new(),
            c_macro_calls: HashMap::new(),
            c_names: HashMap::new(),
            c_functions: HashMap::new(),
            variadic_externs: std::collections::HashSet::new(),
            pending_variadic: Vec::new(),
            error_wraps: HashMap::new(),
            pattern_targets: HashMap::new(),
            pending_pattern_sides: Vec::new(),
            pending_constant_patterns: Vec::new(),
            pending_try_errors: Vec::new(),
            fallback_keeps_shape: std::collections::HashSet::new(),
            err_returns: std::collections::HashSet::new(),
            final_shape_pass: false,
            carried_coalesce: Vec::new(),
            late_coalesce: false,
            pending_literal_coalesce: Vec::new(),
            flat_try_sites: std::collections::HashSet::new(),
            try_chain_steps: std::collections::HashSet::new(),
            try_chain_unwrapped: None,
            open_try_returns: Vec::new(),
            try_chain_placement: HashMap::new(),
            else_binding_types: HashMap::new(),
            coalesce_index_operands: std::collections::HashSet::new(),
            inferred_errors: Vec::new(),
            whole_error_returns: Vec::new(),
            held_returns: None,
            span_types: HashMap::new(),
            mutate_self_fns: std::collections::HashSet::new(),
            take_self_fns: std::collections::HashSet::new(),
            lock_withs: std::collections::HashSet::new(),
            fn_sigs: HashMap::new(),
            method_spans: HashMap::new(),
            const_types: HashMap::new(),
            extern_sigs: HashMap::new(),
            accumulate_errors: false,
            pending_casts: Vec::new(),
            pending_boxings: Vec::new(),
            pending_transmutes: Vec::new(),
            pending_for_mutate: Vec::new(),
            pending_int_literals: Vec::new(),
            pending_literals: Vec::new(),
            pattern_literals: std::collections::HashSet::new(),
            const_values: HashMap::new(),
            annotation_consts: HashMap::new(),
            pending_discards: Vec::new(),
            pending_match_wildcards: Vec::new(),
            pending_comptime_field_names: Vec::new(),
            type_param_static_calls: std::collections::HashSet::new(),
            deferred_methods: Vec::new(),
            deferred_scopes: HashMap::new(),
            deferred_shapes: Vec::new(),
            pending_index: Vec::new(),
            pending_lane_index: Vec::new(),
            pending_mutations: Vec::new(),
            pending_self_mutations: Vec::new(),
            pending_staged: Vec::new(),
            pending_aliasing: Vec::new(),
            with_source_ids: std::collections::HashSet::new(),
            staged_reported: std::collections::HashSet::new(),
            allowed_warnings: Vec::new(),
            comptime_string_names: vec![HashMap::new()],
            labeled_calls: Vec::new(),
            method_calls: Vec::new(),
            closure_param_expectations: HashMap::new(),
            struct_lit_expectations: HashMap::new(),
            open_closure_params: HashMap::new(),
            slot_closures: HashSet::new(),
            closure_params_taken: HashSet::new(),
            open_param_writes: Vec::new(),
            closure_return_expectations: HashMap::new(),
            task_bodies: HashSet::new(),
            pending_container_sites: Vec::new(),
            pending_element_uses: Vec::new(),
            pending_owned_loops: Vec::new(),
            pending_noreturn_bodies: Vec::new(),
            pending_shared_fields: Vec::new(),

            type_test_patterns: HashMap::new(),
            struct_shorthand_patterns: std::collections::HashSet::new(),
            misshapen_patterns: std::collections::HashSet::new(),
            arg_places: HashMap::new(),
            pending_method_args: Vec::new(),
            method_call_params: HashMap::new(),
            method_self_params: HashMap::new(),
            call_modes: HashMap::new(),
            arg_hoists: HashMap::new(),
            pending_result_validations: Vec::new(),
            pending_catch_void_checks: Vec::new(),
            pending_shared_takes: Vec::new(),
            generic_shared_takes: HashMap::new(),
            pending_atomic_orders: Vec::new(),
            order_calls: HashMap::new(),
        }
    }

    pub fn check(self, decls: &[Decl]) -> Result<TypedProgram, Vec<TypeError>> {
        let (program, errors) = self.check_lenient(decls);
        if errors.is_empty() {
            Ok(program)
        } else {
            Err(errors)
        }
    }

    /// Declarations that carry a body to check, as opposed to ones that only
    /// introduce a name or a value. Bodies are checked in a second pass so
    /// they see module-level consts already typed.
    /// The order bodies are checked in: a function whose signature is left
    /// to inference before anything that names it, the rest as written.
    ///
    /// A caller checked first sees the callee's error side still open, and
    /// the first thing it does with it pins it: `main` matching `both(n)` on
    /// a `Bad as b` arm made `both`'s error `Bad`, and `both`'s own
    /// `try small(n)` was then refused for propagating `Worse`. With `main`
    /// written last the same program ran. Among inferred functions, each
    /// one's callees go first; a cycle is checked in source order.
    fn inferred_bodies_first<'d>(&self, bodies: &[&'d Decl]) -> Vec<&'d Decl> {
        use rask_ast::decl::DeclKind;
        let inferred: HashMap<&str, usize> = bodies
            .iter()
            .enumerate()
            .filter_map(|(i, d)| match &d.kind {
                DeclKind::Fn(f) if self.inferred_fn_types.contains_key(&f.id) => Some((f.name.as_str(), i)),
                _ => None,
            })
            .collect();
        struct Names<'a>(Vec<&'a str>);
        impl<'a> rask_ast::visit::Visit<'a> for Names<'a> {
            fn expr(&mut self, e: &'a rask_ast::expr::Expr) -> bool {
                if let rask_ast::expr::ExprKind::Ident(n) = &e.kind {
                    self.0.push(n);
                }
                true
            }
        }
        fn place<'d>(
            i: usize,
            bodies: &[&'d Decl],
            inferred: &HashMap<&str, usize>,
            state: &mut [u8],
            order: &mut Vec<&'d Decl>,
        ) {
            if state[i] != 0 {
                return;
            }
            state[i] = 1;
            if let rask_ast::decl::DeclKind::Fn(f) = &bodies[i].kind {
                let mut names = Names(Vec::new());
                rask_ast::visit::visit_body(&f.body, &mut names);
                for n in names.0 {
                    if let Some(&j) = inferred.get(n) {
                        place(j, bodies, inferred, state, order);
                    }
                }
            }
            state[i] = 2;
            order.push(bodies[i]);
        }
        let mut state = vec![0u8; bodies.len()];
        let mut order = Vec::with_capacity(bodies.len());
        let mut firsts: Vec<usize> = inferred.values().copied().collect();
        firsts.sort_unstable();
        for i in firsts {
            place(i, bodies, &inferred, &mut state, &mut order);
        }
        for (i, d) in bodies.iter().enumerate() {
            if state[i] == 0 {
                order.push(d);
            }
        }
        order
    }

    /// `decls` in source order, except that a module const comes after the
    /// consts its initializer reads. `const A = B + 1` written above
    /// `const B = 4` left `A` an inference variable when it was checked, and
    /// `comptime A * 2` then refused it as holding a pointer (#3065). The
    /// resolver says which const each name reads, so two packages' `LIMIT`s
    /// don't mix. A cycle is checked in source order; E1037 reports it later.
    fn consts_after_their_reads<'d>(&self, decls: &[&'d Decl]) -> Vec<&'d Decl> {
        use rask_ast::decl::DeclKind;
        let index: HashMap<rask_ast::NodeId, usize> = decls
            .iter()
            .enumerate()
            .filter(|(_, d)| matches!(d.kind, DeclKind::Const(_)))
            .map(|(i, d)| (d.id, i))
            .collect();
        let reads = |d: &Decl| -> Vec<usize> {
            let mut out = Vec::new();
            if let DeclKind::Const(c) = &d.kind {
                rask_ast::visit::walk_expr(&c.init, &mut |e| {
                    if let Some(j) = self.module_const_decl(e.id).and_then(|id| index.get(&id)) {
                        out.push(*j);
                    }
                });
            }
            out
        };
        fn place<'d>(
            i: usize,
            decls: &[&'d Decl],
            reads: &dyn Fn(&Decl) -> Vec<usize>,
            placed: &mut [bool],
            order: &mut Vec<&'d Decl>,
        ) {
            if placed[i] {
                return;
            }
            placed[i] = true;
            for j in reads(decls[i]) {
                place(j, decls, reads, placed, order);
            }
            order.push(decls[i]);
        }
        let mut placed = vec![false; decls.len()];
        let mut order = Vec::with_capacity(decls.len());
        for i in 0..decls.len() {
            place(i, decls, &reads, &mut placed, &mut order);
        }
        order
    }

    fn is_body_decl(decl: &Decl) -> bool {
        use rask_ast::decl::DeclKind;
        matches!(
            decl.kind,
            DeclKind::Fn(_) | DeclKind::Impl(_) | DeclKind::Test(_) | DeclKind::Benchmark(_)
        )
    }

    /// Lenient variant: always returns the (partial) TypedProgram plus any errors.
    ///
    /// The TypedProgram is usable even when errors exist — node_types contains
    /// types for every expression that was successfully inferred. Callers can
    /// run ownership/effects analysis on the partial program to collect more
    /// diagnostics in a single pipeline pass.
    pub fn check_lenient(self, decls: &[Decl]) -> (TypedProgram, Vec<TypeError>) {
        self.check_lenient_with_stdlib(&[], decls)
    }

    /// Check stdlib bodies and the program together, each in its own scope.
    ///
    /// Two phases rather than one concatenated list, because a name can mean
    /// different types on either side: a program `struct Headers` shadows the
    /// stdlib's, and the stdlib's own body still has to mean its own (#515).
    /// The resolver sequences its two sets the same way.
    ///
    /// The stdlib's types and signatures are already collected
    /// (`typecheck`); `stdlib_bodies` are only checked.
    pub fn check_lenient_with_stdlib(
        mut self,
        stdlib_bodies: &[Decl],
        decls: &[Decl],
    ) -> (TypedProgram, Vec<TypeError>) {
        self.collect_import_aliases();
        self.collect_type_declarations(decls);
        self.file_primitive_assoc_defaults();
        self.file_conformance_methods();
        self.extern_c_fns = decls
            .iter()
            .filter(|d| matches!(&d.kind, rask_ast::decl::DeclKind::Fn(f) if f.abi.is_some()))
            .filter_map(|d| self.resolved.decl_symbols.get(&d.id).copied())
            .collect();
        self.collect_extern_contexts(decls);
        self.collect_c_macros(decls);
        self.variadic_externs = decls
            .iter()
            .filter_map(|d| match &d.kind {
                rask_ast::decl::DeclKind::Extern(e) if e.is_variadic => Some(e.name.clone()),
                _ => None,
            })
            .collect();
        self.per_decl(decls, Self::check_union_members);
        self.per_decl(decls, Self::check_literal_conversions);
        self.check_user_annotations(decls);
        self.check_allow_names(decls);
        self.per_decl(decls, Self::check_bound_names);
        self.check_resource_interfaces();
        self.check_type_names_as_values(decls);
        self.collect_gradual_fns(decls);

        // Global scope for module-level bindings (imports, etc.)
        self.push_scope();

        if !stdlib_bodies.is_empty() {
            for decl in stdlib_bodies {
                self.in_code_at(decl.span, |this| this.check_decl(decl));
            }
            // Everything recorded up to here came from a stdlib declaration.
            // Only collected when the census is on — it's a set of every node id
            // so far, which is not worth building otherwise.
            if resolved_types::tracing_open_nodes() {
                self.stdlib_typed_nodes = Some(self.node_types.keys().copied().collect());
            }
        }

        // Everything that isn't a body first — imports, module-level consts, type
        // aliases — then the bodies. A body that reads a module-level const needs
        // its type, and files arrive in whatever order the package lists them:
        // `main.rk` before `store.rk` meant a body was checked while
        // `const store = Mutex.new(Store.new())` was still an inference variable,
        // so `store.lock()` had no receiver type to dispatch on and the method's
        // result type was lost — silently, and only for consts without an
        // annotation (#566, #569). Imports keep their place ahead of the consts
        // that use them (`const started = time.Instant.now()`).
        let heads: Vec<&Decl> = decls.iter().filter(|d| !Self::is_body_decl(d)).collect();
        for decl in self.consts_after_their_reads(&heads) {
            self.in_code_at(decl.span, |this| this.check_decl(decl));
        }
        let bodies: Vec<&Decl> =
            decls.iter().filter(|d| Self::is_body_decl(d) && !self.is_gradual_original(d)).collect();
        for decl in self.inferred_bodies_first(&bodies) {
            self.in_code_at(decl.span, |this| this.check_decl(decl));
        }
        self.check_gradual_copies();
        self.check_pending_derived();
        self.pop_scope();

        // From here on the program is the one that gets compiled: functions
        // checked per call are their copies.
        let with_copies = self.program_with_copies(decls);
        let decls: &[Decl] = with_copies.as_deref().unwrap_or(decls);

        self.solve_constraints();
        self.check_unreachable_code(decls);
        self.check_expect_text_placement(decls);

        // ER31a: `try` sites whose source error type only became concrete here
        // (a method call's signature, say) pick widen-or-wrap now.
        self.resolve_pending_try_wraps();
        self.solve_constraints();
        self.settle_deferred_before_defaults();

        // #310: validate index expression types (integer for Vec/slice/string,
        // K for Map) BEFORE literal defaults land, so a
        // literal index can adapt to an integer Map key instead of forcing i32.
        self.validate_pending_index();
        self.validate_lane_indices();
        self.validate_method_arg_markers();
        self.validate_pending_mutations();

        // ER3a: verify no `T or E` in a callee's signature collapsed to `E or E`
        // once the type args are known.
        self.validate_pending_disjointness();

        // An operator whose other side settled after the body was walked —
        // `func double(x) { x * 2 }` called with an f64. The literal has to hear
        // about it before defaulting, or the body reports `f64 * i32` for a
        // program with no i32 in it (#904).
        self.settle_operator_literals();
        self.resolve_carried_coalesce();

        // A `[...]` method argument whose call never gave it a slot is the
        // fixed array of its elements. Before literal defaults, so the elements
        // default inside it.
        self.settle_collection_literals();

        // Calls on a literal receiver resolve first, with their own argument
        // literals still open, so those take the method's parameter types.
        self.settle_literal_receivers();

        // Default unresolved literal type vars (unsuffixed int → i64, float → f64)
        self.ctx.apply_literal_defaults();

        // Then the answers of last resort — a diverging closure's return type,
        // which no constraint ever reaches. After the return coercions above,
        // so a `return` in the same body wins.
        self.ctx.apply_var_defaults();

        // A method call that deferred on an unsuffixed literal receiver can be
        // resolved now that the literal has a type.
        self.retry_deferred_methods();
        self.file_open_method_returns();

        // #314: verify generic type args satisfy their declared bounds. After
        // literal defaults, so `Holder { item: 5 }` is checked as the `i64` it
        // became rather than skipped as an open variable (#1462).
        self.validate_pending_bound_checks();
        self.drop_copies_failing_a_bound();
        self.validate_pending_staged();

        // Every callee is known now, so every label has something to name.
        self.validate_arg_labels();
        self.validate_static_calls_on_values();
        self.validate_method_visibility();
        self.validate_pending_aliasing();

        // An integer literal has to fit the type it landed in.
        self.validate_pending_int_literals();
        self.validate_pending_literals();
        self.check_constant_overflow(decls);

        for (node, value, value_span, default_span, span) in std::mem::take(&mut self.pending_literal_coalesce) {
            self.errors.push(TypeError::CoalesceOnNonOptional {
                found: self.ctx.apply(&value),
                from_index: self.coalesce_index_operands.contains(&node),
                value_span,
                default_span,
                span,
            });
        }

        // D2: `discard` on a Copy type frees nothing. Asked here because an
        // unsuffixed literal has a type only after defaulting.
        self.validate_pending_discards();

        // A match whose scrutinee only became a number here, and a `comptime`
        // field name whose block did.
        self.validate_pending_match_wildcards();
        self.validate_pending_comptime_field_names();

        // ER14a: a void-bodied `catch` whose scrutinee's success type was still
        // open when it ran — check it against whatever that type settled to
        // (from another catch, a `try`, literal defaults, anything else),
        // instead of having decided it on the spot.
        self.validate_pending_catch_void_checks();
        self.validate_pending_shared_takes();
        self.validate_pending_atomic_orders();

        // CV1–CV10: validate casts/conversions now that literal source types
        // are concrete (e.g. `1 as bool` sees `i32`).
        self.validate_pending_casts();
        self.validate_pending_boxings();
        self.validate_pending_range_bounds();
        self.validate_pending_value_sizes();
        self.validate_pending_array_values();
        self.validate_pending_fn_modes();
        self.settle_transmutes();

        // SEQ45: after literal defaults, so the message names `Sequence<i32>`
        // rather than an open variable.
        self.validate_for_mutate_sources();

        // RC1/RC3: reject Vec/Map holding linear elements now that inferred
        // element types (`Vec.new()` + `push`, `collect`, generic returns) are
        // concrete.
        self.validate_pending_container_sites();
        self.validate_pending_element_uses();
        self.validate_pending_owned_loops();
        for (function_name, body, span) in std::mem::take(&mut self.pending_noreturn_bodies) {
            if !self.has_explicit_return(&body) {
                self.errors.push(TypeError::NoReturnFinishes { function_name, span });
            }
        }

        // SH10: a `Shared` field whose payload can hold the owner again.
        self.validate_shared_cycles();

        // TR5: an element pushed into a container the checker only resolved
        // later. A concrete value going into an `any Interface` slot has to be boxed
        // with a vtable, and the container reached through a field wasn't known
        // when the push was walked (#955).
        self.validate_pending_interface_elem_coercions();


        // Wrapper `==` and wrapper map keys, which need the settled types.
        self.settle_derived_wrappers(decls);
        let gradual_copies = self.settle_gradual_copies();
        let waiting_for_a_call = self.gradual_waiting_for_a_call();
        self.drop_repeated_copy_errors();

        // Every recorded type, with inference's answers substituted in.
        //
        // Some still hold a variable inference never solved. They stay: a
        // consumer reading the *head* of a type is right to — `Handle<?>`
        // is still a `Handle`, and that's what the ownership checker needs
        // to know a handle got dropped. What can't be done with one is compute
        // a layout, and that's guarded where layouts are made
        // (`MirContext::lookup_node_type`), not by throwing the type away here.
        //
        // `RASK_TRACE_OPEN_NODES=1` counts and shapes them, which is how you
        // find the inference gaps behind them rather than assuming.
        self.type_hoisted_args();
        for &(closure, index) in &self.closure_params_taken {
            if let Some(Type::Fn { params, .. }) = self.node_types.get_mut(&closure) {
                if let Some(p) = params.get_mut(index) {
                    p.mode = rask_ast::ty::ParamMode::Take;
                }
            }
        }
        // A write to an open parameter is an error only if no `take` slot
        // claimed it: a taken parameter is the closure's own.
        for (param, err) in std::mem::take(&mut self.open_param_writes) {
            if !self.closure_params_taken.contains(&param) {
                self.errors.push(err);
            }
        }
        // A call that never comes back is `!` to everything after the
        // checker. Unification leaves its own type open (`!` fits any slot),
        // so `if c { 1 } else { std.exit(2) }` typed the exit call `i64`, and
        // MIR read on past it into the arm's value.
        let mut node_types: HashMap<_, _> = self
            .node_types
            .iter()
            .map(|(id, ty)| {
                let ty = if self.call_targets.contains_key(id) && self.call_never_returns(*id) {
                    Type::Never
                } else {
                    self.ctx.apply(ty)
                };
                (*id, ty)
            })
            .collect();
        let heap_index_derefs = self.heap_index_derefs(&mut node_types);

        if resolved_types::tracing_open_nodes() {
            // Split by origin. A stub's type parameter is abstract-but-known
            // rather than unresolved — `string.parse<T>`'s two nodes are in every
            // program ever compiled — and counting those alongside the real gaps
            // buries the handful a person can act on.
            let from_stdlib = self.stdlib_typed_nodes.take().unwrap_or_default();
            let mut shapes: std::collections::BTreeMap<String, u32> = Default::default();
            let mut stdlib_open = 0u32;
            for (id, ty) in node_types.iter() {
                if !resolved_types::is_open_type(ty) {
                    continue;
                }
                if from_stdlib.contains(id) {
                    stdlib_open += 1;
                } else {
                    *shapes.entry(format!("{ty:?}")).or_insert(0) += 1;
                }
            }
            let total: u32 = shapes.values().sum();
            eprintln!(
                "[open-nodes] {total} of {} recorded types still hold an inference variable ({stdlib_open} more in stdlib signatures, abstract-but-known)",
                node_types.len(),
            );
            // Group by where the node came from, not by which variable id it
            // holds. Ids are allocation order — two nodes with the same gap get
            // different ids and look like two problems, while one line of source
            // that produces eight open nodes looks like eight.
            let mut sites: std::collections::BTreeMap<(u16, usize, usize, &'static str, String), u32> =
                Default::default();
            let mut unattributed = 0u32;
            for (id, ty) in node_types.iter() {
                if !resolved_types::is_open_type(ty) || from_stdlib.contains(id) {
                    continue;
                }
                match self.node_origins.get(id) {
                    Some((span, kind)) => {
                        *sites
                            .entry((span.file_id, span.start, span.end, kind, format!("{ty:?}")))
                            .or_insert(0) += 1
                    }
                    None => unattributed += 1,
                }
            }
            let mut v: Vec<_> = sites.into_iter().collect();
            v.sort_by(|a, b| b.1.cmp(&a.1));
            // The file id matters: checking one file of a package checks the
            // whole package, and a bare byte offset then names a position in a
            // file nobody can identify.
            for ((file, start, end, kind, shape), n) in v.iter().take(25) {
                eprintln!("[open-nodes] {n:>5}  file {file} bytes {start}..{end}  {kind}  {shape}");
            }
            if unattributed > 0 {
                eprintln!("[open-nodes] {unattributed:>5}  (no recorded origin)");
            }
        }

        self.validate_resolved_binding_types(decls, &node_types);

        // Build reverse map TypeId → name for normalizing Named types
        let id_to_name: HashMap<crate::TypeId, String> = self.types.type_names
            .iter()
            .map(|(name, id)| (*id, name.clone()))
            .collect();

        // Generic call type args. A call site can be recorded more than once — method resolution runs
        // again whenever the constraint solver makes progress, and the earlier
        // attempts hold variables that never got bound. Keep the entry that
        // actually resolved; a half-resolved one mangles to `Box2_echo$_` and
        // collides with every other unresolved instantiation of the same method.
        let mut call_type_args: HashMap<NodeId, Vec<rask_types::TypeBinding>> = HashMap::new();
        for (node_id, vars) in &self.pending_call_type_args {
            let resolved: Vec<rask_types::TypeBinding> = vars.iter().map(|(name, v)| {
                let applied = self.ctx.apply(v);
                // Ids kept: monomorphization spells a name only where it builds
                // a symbol or a copied declaration (#1393).
                rask_types::TypeBinding::new(name.clone(), applied)
            }).collect();
            let unsettled = |b: &rask_types::TypeBinding| Self::contains_type_var(&b.ty);
            let fully_resolved = !resolved.iter().any(unsettled);
            match call_type_args.get(node_id) {
                Some(existing) if !fully_resolved
                    && !existing.iter().any(unsettled) => {}
                _ => { call_type_args.insert(*node_id, resolved); }
            }
        }

        // Return types the checker inferred for functions that don't declare one.
        // Normalized like call type args so lowering sees names, not TypeIds.
        // Unresolved ones are dropped — "still a variable" is no better an answer
        // than the declaration gave.
        let inferred_fn_ret: HashMap<NodeId, Type> = self
            .inferred_fn_types
            .iter()
            .map(|(id, (_, ret))| {
                let applied = Self::normalize_named_types(&self.ctx.apply(ret), &id_to_name);
                (*id, applied)
            })
            .filter(|(_, ty)| !Self::contains_type_var(ty))
            .collect();

        // The receiver each call dispatches on, with inference settled. It's
        // recorded the moment the method resolves, which can be before the
        // solver has bound the receiver's own type arguments — `wrap(3.14).get()`
        // recorded `Box<?2133>`, and downstream then had a receiver that named a
        // variable instead of a type. `node_types` and `span_types` are both
        // applied on the way out; this is the same job.
        let call_targets: HashMap<NodeId, type_defs::Callee> = self
            .call_targets
            .iter()
            .map(|(id, callee)| {
                let settled = match callee {
                    type_defs::Callee::Free(sym) => type_defs::Callee::Free(*sym),
                    // Left as interned ids, not normalized to names: the
                    // receiver's `TypeId` is what dispatch keys on.
                    type_defs::Callee::Method { recv, method, package, body } => {
                        let recv = self.ctx.apply(recv);
                        // A derived method gets its body after the calls to
                        // it were checked, so those are answered here.
                        let body = body.or_else(|| self.types.method_body(&recv, method, package.as_deref()));
                        type_defs::Callee::Method { recv, method: method.clone(), package: package.clone(), body }
                    }
                };
                (*id, settled)
            })
            .collect();

        // The same normalization, for the parameters a function didn't declare.
        // A parameter left unresolved is dropped: "still a variable" is no
        // better an answer than the empty declaration already gives.
        let inferred_fn_params: HashMap<NodeId, Vec<(String, Type)>> = self
            .inferred_fn_types
            .iter()
            .map(|(id, (params, _))| {
                let solved = params
                    .iter()
                    .map(|(pname, ty)| {
                        let applied =
                            Self::normalize_named_types(&self.ctx.apply(ty), &id_to_name);
                        (pname.clone(), applied)
                    })
                    .collect::<Vec<_>>();
                (*id, solved)
            })
            .filter(|(_, params)| !params.iter().any(|(_, t)| Self::contains_type_var(t)))
            .collect();

        // A coercion noted while the value's type was still open (see
        // `note_interface_coercion_node`) is settled here. One that resolved to
        // an interface object is already boxed: boxing it again gave mono a
        // vtable for `any Shape` as a Shape with no bodies, and the interface
        // drop pass, seeing a slot nothing answers, stopped freeing the boxes
        // `c = a.twin()` replaced.
        let interface_coercions: HashMap<NodeId, type_defs::BoxedAs> = self
            .interface_coercions
            .iter()
            .filter(|(node, _)| !matches!(node_types.get(node), Some(Type::InterfaceObject { .. })))
            .map(|(node, name)| (*node, name.clone()))
            .collect();
        let arm_widenings: HashMap<NodeId, Type> = self
            .arm_widenings
            .iter()
            .map(|(n, t)| (*n, self.ctx.apply(t)))
            .collect();
        let error_wraps = self.error_wraps.clone();
        for (name, ty, span) in std::mem::take(&mut self.pending_constant_patterns) {
            let ty = self.ctx.apply(&ty);
            if self.constant_pattern_allowed(&ty) == Some(false) {
                self.errors.push(TypeError::ConstantPatternType { name, ty, span });
            }
        }
        for (id, scrutinee, named) in std::mem::take(&mut self.pending_pattern_sides) {
            if let Some(target) = self.pattern_side(&scrutinee, &named) {
                self.pattern_targets.insert(id, target);
            }
        }
        let pattern_targets = std::mem::take(&mut self.pattern_targets);
        let fallback_keeps_shape = self.fallback_keeps_shape.clone();
        let err_returns = self.err_returns.clone();
        let try_chain_placement = self.try_chain_placement.clone();
        let else_binding_types: HashMap<_, _> = self
            .else_binding_types
            .iter()
            .map(|(node, ty)| (*node, self.ctx.apply(ty)))
            .collect();

        self.check_c_fn_pointers();
        self.check_variadic_args();
        self.check_reflect_items();
        let unsafe_ops = self.unsafe_ops;

        let fn_sigs: HashMap<NodeId, rask_types::FnSignature> = self
            .fn_sigs
            .iter()
            .map(|(id, sig)| {
                let params = sig.params.iter().map(|(n, t)| (n.clone(), self.ctx.apply(t))).collect();
                (*id, rask_types::FnSignature { params, ret: self.ctx.apply(&sig.ret) })
            })
            .collect();
        let const_types: HashMap<NodeId, Type> =
            self.const_types.iter().map(|(id, ty)| (*id, self.ctx.apply(ty))).collect();
        let extern_sigs = std::mem::take(&mut self.extern_sigs);

        let span_types: HashMap<_, _> = self
            .span_types
            .iter()
            .map(|(key, ty)| (*key, self.ctx.apply(ty)))
            .collect();

        let errors: Vec<_> = {
            let ctx = &self.ctx;
            let types = &self.types;
            let resolved = &self.resolved;
            let package_of = |s: rask_ast::Span| resolved.file_packages.get(&s.file_id).and_then(|p| resolved.package_names.get(p));
            self.errors.into_iter()
                .map(|e| Self::apply_error_substitutions_with_ctx(e, ctx))
                .map(|e| types.with_conversions(e))
                .map(|e| types.explain_cancelled(e))
                .map(|mut e| {
                    if let TypeError::EqCancelled { eq_at, span, owner, .. } = &mut e {
                        if eq_at.end > eq_at.start && package_of(*eq_at) != package_of(*span) {
                            *owner = package_of(*eq_at).cloned();
                        }
                    }
                    e
                })
                .map(|e| types.resolve_error_types(e))
                // Filter out cascading errors where either side resolved to <error>.
                // These are always consequences of an earlier failure, not root causes.
                .filter(|e| !matches!(e,
                    TypeError::Mismatch { expected: Type::Error, .. }
                    | TypeError::Mismatch { found: Type::Error, .. }
                ))
                .collect()
        };

        let program = TypedProgram {
            stdlib_reach: self.stdlib_reach,
            symbols: self.resolved.symbols,
            resolutions: self.resolved.resolutions,
            body_locals: self.resolved.body_locals,
            pattern_bindings: self.resolved.pattern_bindings,
            statement_symbols: self.resolved.statement_symbols,
            decl_symbols: self.resolved.decl_symbols,
            types: self.types,
            node_types,
            call_type_args,
            call_targets,
            interface_calls: std::mem::take(&mut self.interface_calls),
            module_function_values: std::mem::take(&mut self.module_function_values),
            operator_targets: std::mem::take(&mut self.operator_targets),
            lanewise_calls: std::mem::take(&mut self.lanewise_calls),
            literal_conversions: std::mem::take(&mut self.literal_conversions),
            conformance_calls: std::mem::take(&mut self.conformance_calls),
            interface_coercions,
            interface_casts: std::mem::take(&mut self.interface_casts),
            erased_try_errors: std::mem::take(&mut self.erased_try_errors)
                .into_iter()
                .map(|(id, e)| (id, type_defs::ErasedError { error: self.ctx.apply(&e.error), boxed: e.boxed }))
                .collect(),
            catch_block_errors: std::mem::take(&mut self.catch_block_errors)
                .into_iter()
                .map(|(id, t)| (id, self.ctx.apply(&t)))
                .collect(),
            arm_widenings,
            c_fn_pointers: std::mem::take(&mut self.c_fn_pointers).into_keys().collect(),
            blanked_comptime_ifs: std::mem::take(&mut self.blanked_branches),
            c_contexts: std::mem::take(&mut self.c_contexts),
            c_macro_calls: std::mem::take(&mut self.c_macro_calls),
            c_macro_bodies: self
                .c_macros
                .iter()
                .filter_map(|(&decl, m)| {
                    let (_, body) = m.body.as_ref().ok()?;
                    Some((decl, rask_ast::decl::CMacroBody {
                        touches_memory: rask_c_parse::cexpr::touches_memory(body),
                        calls: rask_c_parse::cexpr::calls(body),
                    }))
                })
                .collect(),
            link_symbols: self.resolved.link_symbols.clone(),
            gradual: gradual_copies,
            waiting_for_a_call,
            comptime_params: self.resolved.comptime_params.clone(),
            entry: self.resolved.entry,
            conformance_disambiguation: self.conformance_disambiguation,
            conformance_interfaces: self.conformance_interfaces,
            error_wraps,
            pattern_targets,
            fallback_keeps_shape,
            item_terminals: HashMap::new(),
            err_returns,
            generic_shared_takes: std::mem::take(&mut self.generic_shared_takes),
            // Ownership fills this in; the checker has no say in it.
            escaping_closures: std::collections::HashSet::new(),
            closure_captures: HashMap::new(),
            // Filled by `typecheck` once the bodies are rewritten.
            moving_reads: std::collections::HashSet::new(),
            taking_matches: std::collections::HashSet::new(),
            moved_captures: HashMap::new(),
            field_reuses: std::collections::HashSet::new(),
            quiet_loops: std::collections::HashSet::new(),
            ensure_cancels: std::collections::HashMap::new(),
            ensure_subjects: std::collections::HashMap::new(),
            task_bound_closures: std::collections::HashSet::new(),
            generic_closure_captures: HashMap::new(),
            lent_captures: HashMap::new(),
            try_chain_placement,
            else_binding_types,
            unsafe_ops,
            span_types,
            mutate_self_fns: self.mutate_self_fns,
            take_self_fns: self.take_self_fns,
            lock_withs: self.lock_withs,
            fn_sigs,
            const_types,
            extern_sigs,
            type_test_patterns: self.type_test_patterns,
            struct_shorthand_patterns: self.struct_shorthand_patterns,
            call_modes: self.call_modes,
            arg_hoists: self
                .arg_hoists
                .into_iter()
                .map(|(call, h)| {
                    let binds = h.binds.into_iter().map(|b| (b.arg, b.let_id, b.ident)).collect();
                    (call, type_defs::ArgHoist { block: h.block, binds })
                })
                .collect(),
            arg_places: self
                .arg_places
                .into_iter()
                .map(|(call, placed)| {
                    let placed = placed
                        .into_iter()
                        .map(|p| match p {
                            arg_labels::Placement::Written(i) => PlacedArg::Written(i),
                            arg_labels::Placement::Default(e) => PlacedArg::Default(e),
                        })
                        .collect();
                    (call, placed)
                })
                .collect(),
            inferred_fn_ret,
            inferred_fn_params,
            derived_decls: self.derived_decls,
            derived_ids: Default::default(),
            template_copies: HashMap::new(),
            wrapper_calls: self.wrapper_calls,
            copied_clones: self.copied_clones,
            copied_reads: self.copied_reads,
            sequence_coercions: self.sequence_coercions,
            heap_index_derefs,
            reads_as: self.reads_as,
            filed_methods: self.filed_methods,
            wrapper_fns: self.wrapper_fns,
            derived_generic_methods: self.derived_generic_methods,
        };

        (program, errors)
    }

    /// True when any part of the type is still an unbound inference variable.
    /// Such a type mangles to `_`, which is not a name that identifies anything.
    fn contains_type_var(ty: &Type) -> bool {
        match ty {
            Type::Var(_) => true,
            Type::RawPtr(inner)
            | Type::ArrayView(inner)
            | Type::Array { elem: inner, .. } => Self::contains_type_var(inner),
            Type::Result { ok, err } => {
                Self::contains_type_var(ok) || Self::contains_type_var(err)
            }
            Type::Tuple(items) | Type::Union(items) => items.iter().any(Self::contains_type_var),
            Type::Fn { params, ret } => {
                params.iter().any(|p| Self::contains_type_var(&p.ty)) || Self::contains_type_var(ret)
            }
            Type::Heap(inner) => Self::contains_type_var(inner),
            Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => {
                args.iter().any(|a| match a {
                    crate::GenericArg::Type(t) => Self::contains_type_var(t),
                })
            }
            _ => false,
        }
    }

    /// Replace Named(TypeId) with UnresolvedNamed(name) so the monomorphizer
    /// sees consistent string-based type names regardless of resolution order.
    fn normalize_named_types(ty: &Type, id_to_name: &HashMap<crate::TypeId, String>) -> Type {
        match ty {
            Type::Named(id) => {
                if let Some(name) = id_to_name.get(id) {
                    Type::UnresolvedNamed(name.clone())
                } else {
                    ty.clone()
                }
            }
            Type::Heap(inner) => Type::Heap(Box::new(Self::normalize_named_types(inner, id_to_name))),
            Type::UnresolvedGeneric { name, args } => Type::UnresolvedGeneric {
                name: name.clone(),
                args: args.iter().map(|a| match a {
                    crate::GenericArg::Type(inner) => {
                        crate::GenericArg::Type(Box::new(Self::normalize_named_types(inner, id_to_name)))
                    }
                }).collect(),
            },
            Type::Result { ok, err } if **err == Type::None => {
                Type::option(Self::normalize_named_types(ok, id_to_name))
            }
            Type::Result { ok, err } => Type::Result {
                ok: Box::new(Self::normalize_named_types(ok, id_to_name)),
                err: Box::new(Self::normalize_named_types(err, id_to_name)),
            },
            _ => ty.clone(),
        }
    }

    /// Every type an error names, with what inference settled since. A list
    /// of the variants to resolve missed the ones added after it, and a
    /// closure's missing `return` printed its type as `_` (#2242).
    fn apply_error_substitutions_with_ctx(mut error: TypeError, ctx: &InferenceContext) -> TypeError {
        error.map_types(&|t| ctx.apply(t));
        error
    }
}

// ============================================================================
// Public API
// ============================================================================

/// Spellings that reach a name through its module, rewritten to the bare name
/// they mean before anything reads the program. Both backends run these
/// declarations, so this is one rewrite instead of one per backend.
fn drop_module_qualifiers(resolved: ResolvedProgram, decls: &mut [Decl]) -> (ResolvedProgram, PatternModules) {
    heap_calls_allocate(&resolved, decls);
    let resolved = call_module_functions_bare(resolved, decls);
    let modules = PatternModules::new(&resolved);
    modules.type_tests(decls);
    (resolved, modules)
}

/// Which type and const names each stdlib file keeps private (by file id),
/// and the type names more than one stdlib declaration uses. A private type is its
/// file's own: another file's type of the name is a different type (#2944).
fn stdlib_type_visibility(
    decls: &[Decl],
) -> (HashMap<u16, HashSet<String>>, HashSet<String>) {
    let mut private: HashMap<u16, HashSet<String>> = HashMap::new();
    let mut seen = HashSet::new();
    let mut repeated = HashSet::new();
    for decl in decls {
        let (name, public) = match &decl.kind {
            rask_ast::decl::DeclKind::Struct(s) => (s.name.as_str(), s.is_pub),
            rask_ast::decl::DeclKind::Enum(e) => (e.name.as_str(), e.is_pub),
            rask_ast::decl::DeclKind::Interface(i) => (i.name.as_str(), i.is_pub),
            rask_ast::decl::DeclKind::Union(u) => (u.name.as_str(), u.is_pub),
            rask_ast::decl::DeclKind::TypeAlias(a) => (a.name.as_str(), a.is_pub),
            // A const shares no table with types; only its file's array
            // lengths need to know it is private.
            rask_ast::decl::DeclKind::Const(c) => {
                if !c.is_pub {
                    private.entry(decl.span.file_id).or_default().insert(c.name.clone());
                }
                continue;
            }
            _ => continue,
        };
        if !seen.insert(name) {
            repeated.insert(name.to_string());
        }
        if !public {
            private.entry(decl.span.file_id).or_default().insert(name.to_string());
        }
    }
    (private, repeated)
}

/// Each `extend` block learns which of its header's words are type
/// parameters (`ImplDecl::header_params`), from the resolver, which knows what
/// is in scope where the block is written. A block the resolver never saw
/// keeps what it was built with.
fn write_header_params(resolved: &ResolvedProgram, decls: &mut [Decl]) {
    for decl in decls {
        if let rask_ast::decl::DeclKind::Impl(i) = &mut decl.kind {
            if let Some(params) = resolved.extend_header_params.get(&decl.id) {
                i.header_params = Some(params.clone());
            }
        }
    }
}

/// `Heap(x)` allocates when its `Heap` is `memory.Heap`, and is an ordinary
/// call when the program declared a `Heap` of its own (#2274). The parser
/// can't tell them apart, so the resolver's answer decides here, before any
/// pass reads the call.
fn heap_calls_allocate(resolved: &ResolvedProgram, decls: &mut [Decl]) {
    use rask_ast::expr::{Expr, ExprKind};
    use rask_resolve::{BuiltinTypeKind, SymbolKind};

    struct Allocations<'a>(&'a ResolvedProgram);
    impl rask_ast::rewrite::Rewrite for Allocations<'_> {
        fn expr(&mut self, e: &mut Expr) {
            let symbol = |id| self.0.resolutions.get(&id).and_then(|sym| self.0.symbols.get(*sym)).map(|s| &s.kind);
            let is_builtin = match &e.kind {
                ExprKind::Call { func, .. } => match symbol(func.id) {
                    Some(SymbolKind::BuiltinType { builtin: BuiltinTypeKind::Heap }) => true,
                    // `import memory.Heap as Box`, then `Box(x)` (#3089).
                    Some(SymbolKind::TypeAlias { target: TypeExpr::Named { path, args, .. }, from_import: true }) => {
                        args.is_empty()
                            && matches!(path.as_slice(), [module, name]
                                if rask_resolve::module_builtin_type(module, name) == Some(BuiltinTypeKind::Heap))
                    }
                    _ => false,
                },
                // `memory.Heap(x)`: the module spelling of the same type (#2497).
                ExprKind::MethodCall { object, method, type_args: None, .. } => matches!(
                    symbol(object.id),
                    Some(SymbolKind::BuiltinModule { module })
                        if rask_resolve::module_builtin_type(module.name(), method) == Some(BuiltinTypeKind::Heap)
                ),
                _ => false,
            };
            if is_builtin {
                e.make_heap_allocation();
            }
        }
    }
    rask_ast::rewrite::rewrite_decls(decls, &mut Allocations(resolved));
}

/// `async.cancelled()` becomes `cancelled()`: a free function a module
/// exports, reached through the module, is the bare call
/// (structure.modules/IM1).
///
/// The resolver points such a call node at the function's symbol. Rewriting
/// the call rather than teaching each pass the qualified spelling is what lets
/// every rule written against the bare call apply to it. Lowered as a method
/// on a namespace, the qualified call failed natively with "unresolved
/// variable `async`" (#1349).
///
/// A dependency's function reached through its package, `libpkg.helper()`,
/// is the same: the resolver's answer says which `helper` it is, so the bare
/// spelling loses nothing, even when the program has a `helper` of its own.
/// A package const read as `libpkg.LIMIT` becomes `LIMIT` the same way.
///
/// The call keeps its node id; the callee takes the module name's, resolved
/// to the function now.
fn call_module_functions_bare(mut resolved: ResolvedProgram, decls: &mut [Decl]) -> ResolvedProgram {
    use rask_ast::expr::{Expr, ExprKind};
    use rask_ast::rewrite::{self, Rewrite};

    struct Bare<'a> {
        resolved: &'a mut ResolvedProgram,
    }
    impl Rewrite for Bare<'_> {
        fn expr(&mut self, e: &mut Expr) {
            use rask_resolve::SymbolKind;
            fn kind_of(r: &ResolvedProgram, id: rask_ast::NodeId) -> Option<&SymbolKind> {
                r.resolutions.get(&id).and_then(|&s| r.symbols.get(s)).map(|s| &s.kind)
            }
            let is_package = |r: &ResolvedProgram, id| matches!(kind_of(r, id), Some(SymbolKind::ExternalPackage { .. }));
            let is_function = |r: &ResolvedProgram, id| {
                matches!(kind_of(r, id), Some(SymbolKind::Function { .. } | SymbolKind::ExternFunction { .. }))
            };
            // `libpkg.helper` or `libpkg.LIMIT` as a value: the same declaration, named bare.
            if let ExprKind::Field { object, field, .. } = &e.kind {
                let is_value = is_function(self.resolved, e.id)
                    || matches!(kind_of(self.resolved, e.id), Some(SymbolKind::Constant { .. }));
                if is_package(self.resolved, object.id) && is_value {
                    e.kind = ExprKind::Ident(field.clone());
                }
                return;
            }
            let ExprKind::MethodCall { object, method, method_span, args, type_args } = &mut e.kind else {
                return;
            };
            // `libpkg.PICK()` calls the function a package's constant holds.
            let through_module = matches!(kind_of(self.resolved, object.id), Some(SymbolKind::BuiltinModule { .. }))
                || (is_package(self.resolved, object.id)
                    && (is_function(self.resolved, e.id)
                        || matches!(kind_of(self.resolved, e.id), Some(SymbolKind::Constant { .. }))));
            if !through_module {
                return;
            }
            let Some(fn_sym) = self.resolved.resolutions.remove(&e.id) else { return };
            let kind = match type_args.take() {
                Some(type_args) => ExprKind::GenericName { name: method.clone(), type_args, name_span: *method_span },
                None => ExprKind::Ident(method.clone()),
            };
            // The callee spans the function's name as written, not the module's.
            let func = Expr { id: object.id, span: *method_span, kind };
            self.resolved.resolutions.insert(object.id, fn_sym);
            e.kind = ExprKind::Call { func: Box::new(func), args: std::mem::take(args) };
        }
    }
    rewrite::rewrite_decls(decls, &mut Bare { resolved: &mut resolved });
    resolved
}

/// The modules a pattern can be spelled through: whatever the program's
/// imports bound as one, so `import json as j` makes `j.JsonError` the
/// qualified spelling.
struct PatternModules(HashMap<String, &'static str>);

impl PatternModules {
    fn new(resolved: &ResolvedProgram) -> Self {
        PatternModules(
            resolved
                .symbols
                .iter()
                .filter_map(|s| match &s.kind {
                    rask_resolve::SymbolKind::BuiltinModule { module } => Some((s.name.clone(), module.name())),
                    _ => None,
                })
                .collect(),
        )
    }

    /// A bare `is json.JsonError` is a type test, not a name the checker
    /// would split into enum `json` and variant `JsonError` (#1352).
    fn type_tests(&self, decls: &mut [Decl]) {
        use rask_ast::expr::{Pattern, PatternKind};
        use rask_ast::ty::TypeExpr;

        struct Tests<'a>(&'a HashMap<String, &'static str>);
        impl rask_ast::rewrite::Rewrite for Tests<'_> {
            fn pattern(&mut self, p: &mut Pattern) {
                let PatternKind::Ident(name) = &p.kind else { return };
                let Some((head, tail)) = name.split_once('.') else { return };
                let Some(module) = self.0.get(head) else { return };
                if rask_stdlib::modules::exports_type(module, tail) {
                    let ty = TypeExpr::Named { path: vec![head.to_string(), tail.to_string()], args: Vec::new(), at: rask_ast::WrittenAt::NONE };
                    p.kind = PatternKind::TypePat { ty, binding: None };
                }
            }
        }
        if !self.0.is_empty() {
            rask_ast::rewrite::rewrite_decls(decls, &mut Tests(&self.0));
        }
    }

    /// `io.IoError.BrokenPipe` → `IoError.BrokenPipe`, once checking is done.
    ///
    /// While the program is checked the module stays: a bare `IoError` means
    /// the program's own type when it declares one, and the module is what
    /// says this one is the stdlib's. Stripped first, the pattern named the
    /// program's enum and `match` took the wrong arm (#2298). After
    /// `TypedProgram::attach_derived` the bare name means the stdlib's type,
    /// which is what every later pass reads.
    fn strip(&self, decls: &mut [Decl]) {
        use rask_ast::expr::{Pattern, PatternKind};

        struct Strip<'a>(&'a HashMap<String, &'static str>);
        impl rask_ast::rewrite::Rewrite for Strip<'_> {
            fn pattern(&mut self, p: &mut Pattern) {
                let (PatternKind::Ident(name) | PatternKind::Constructor { name, .. } | PatternKind::Struct { name, .. }) =
                    &mut p.kind
                else {
                    return;
                };
                if let Some((head, tail)) = name.split_once('.') {
                    if self.0.contains_key(head) {
                        *name = tail.to_string();
                    }
                }
            }
        }
        if !self.0.is_empty() {
            rask_ast::rewrite::rewrite_decls(decls, &mut Strip(&self.0));
        }
    }
}

/// Type-check a program. Always returns the (partial) TypedProgram, with
/// the errors.
///
/// The stdlib comes along: its types and signatures are collected once from
/// `StubRegistry::checked_decls`, and its bodies are checked with the program. Takes the declarations mutably to add the ones the
/// checker wrote (`TypedProgram::attach_derived`): every caller goes on to
/// read every body.
///
/// The partial program lets the driver run ownership and effects even when
/// there are type errors, so you see all three kinds at once instead of
/// fixing them one category at a time.
pub fn typecheck(
    resolved: ResolvedProgram,
    decls: &mut Vec<Decl>,
    operator_calls: &std::collections::HashSet<NodeId>,
    target: rask_ast::Target,
    calls: &crate::CallConditions,
    reach: &rask_stdlib::Reach,
) -> (TypedProgram, Vec<TypeError>) {
    let (resolved, pattern_modules) = drop_module_qualifiers(resolved, decls);
    write_header_params(&resolved, decls);
    let decided = crate::const_branches::decide(decls, &resolved, calls);
    let mut checker = TypeChecker::new(resolved, target);
    checker.stdlib_reach = reach.clone();
    checker.operator_calls = operator_calls.clone();
    checker.decided_branches = decided.taken;
    checker.blanked_branches = decided.blanked;
    // Stdlib types register first so a program declaration of the same name
    // shadows rather than overwrites.
    let mut stdlib_decls = rask_stdlib::StubRegistry::checked_decls(reach);
    write_header_params(&checker.resolved, &mut stdlib_decls);
    let stdlib_decls = &stdlib_decls[..];
    let (private, repeated) = stdlib_type_visibility(stdlib_decls);
    checker.types.set_stdlib_visibility(private, repeated);
    checker.types.stdlib_mode = true;
    checker.collect_type_declarations(stdlib_decls);
    checker.types.stdlib_mode = false;
    checker.file_primitive_assoc_defaults();
    // The stdlib's bodies are compiled into every program, so they're checked
    // with it. Without that, everything downstream sees them as untyped and
    // lowering has to guess what a call inside them refers to (#425).
    //
    // Bodies only: everything was collected above, and collecting again
    // would mint a second TypeId per name (`JsonValue` not unifying with
    // itself) and list each method twice (#1553).
    // The stdlib's own operators go in the same set: its bodies are checked
    // here too, and `path / "x"` in path.rk is an operator like any other.
    let stdlib = rask_stdlib::StubRegistry::compilable(reach);
    checker.operator_calls.extend(stdlib.operator_calls.iter().copied());
    // A module const goes ahead of the bodies, which read its type. An
    // extern goes in for its signature, which the backends read.
    use rask_ast::decl::DeclKind;
    let consts = stdlib.decls.iter().filter(|d| matches!(d.kind, DeclKind::Const(_)));
    let rest = stdlib.decls.iter().filter(|d| matches!(d.kind, DeclKind::Fn(_) | DeclKind::Impl(_) | DeclKind::Extern(_)));
    let mut bodies: Vec<Decl> = consts.chain(rest).cloned().collect();
    write_header_params(&checker.resolved, &mut bodies);
    let (mut typed, mut errors) = checker.check_lenient_with_stdlib(&bodies, decls);
    // Functions checked per call are compiled as their copies. Which copy
    // came from which function stays on `typed` for the tools that show it.
    typed.gradual.place(decls);
    errors.extend(crate::unused_results::unused_results(decls, &typed));
    errors.extend(crate::unused_results::unused_results(&bodies, &typed));
    typed.item_terminals = crate::lent_items::item_terminals(&[stdlib_decls, decls]);
    // The stdlib's `@copies` declarations are held to the same rule: a wrong
    // one would otherwise copy nowhere and say nothing.
    errors.extend(crate::copies_decls::check(stdlib_decls, &typed));
    errors.extend(crate::copies_decls::check(decls, &typed));
    errors.extend(crate::lent_items::check(decls, &typed));
    errors.extend(crate::repeat_copy::check(decls, &typed));
    errors.extend(crate::pointer_stores::check(decls, &typed));
    errors.extend(crate::c_callbacks::check(decls, &typed));
    typed.attach_derived(decls);
    pattern_modules.strip(decls);
    // After the rewrite: placed arguments are in parameter order there. The
    // stdlib's bodies get the same rewrite where the backends take their copy
    // (`rewrite_checked_nodes`), so they're read after it here too.
    let mut bodies = bodies;
    typed.rewrite_checked_nodes(&mut bodies);
    let all: [&[Decl]; 2] = [&decls[..], &bodies[..]];
    let moves = crate::moving_reads::find(&typed, &all);
    typed.moving_reads = moves.reads.clone();
    let (consumed, payloads) = (&moves.consumed, &moves.payloads);
    let ensures = crate::ensure_cancels::find(&typed, consumed, &all);
    let closures = crate::closures::find(&typed, &typed.moving_reads, consumed, payloads, &ensures.subject_symbols, &all);
    typed.taking_matches =
        crate::moving_reads::taking_matches(&typed, &moves, closures.moved_symbols.values().flatten().copied());
    typed.ensure_cancels = ensures.cancels;
    typed.ensure_subjects = ensures.subjects;
    typed.escaping_closures = closures.escaping;
    typed.closure_captures = closures.captures;
    typed.lent_captures = closures.lent;
    typed.moved_captures = closures.moved;
    typed.task_bound_closures = closures.task_bound;
    typed.generic_closure_captures = closures.generic;
    // A closure or task cancels an ensure where it takes the ensure's
    // subject as a capture.
    for (at, cancelled) in ensures.capture_cancels {
        let taken = closures.moved_symbols.get(&at);
        for ensure in cancelled {
            let subject = ensures.subject_symbols.get(&ensure);
            if subject.is_some_and(|s| taken.is_some_and(|t| t.contains(s))) {
                let entry = typed.ensure_cancels.entry(at).or_default();
                if !entry.contains(&ensure) {
                    entry.push(ensure);
                }
            }
        }
    }
    typed.quiet_loops = crate::quiet_loops::find(&typed, &all);
    typed.field_reuses = crate::field_reuses::find(&typed, &all);
    (typed, errors)
}

/// Where the names an `is` or `? as` test binds can be read.
#[derive(Clone, Copy, Debug)]
pub(super) enum BindingReach {
    /// The rest of the `&&` chain, and the branch the chain guards: the
    /// then-branch of an `if`, a `while` body, the arm under a match guard.
    Onward,
    /// Nowhere, for the reason given.
    Nowhere(DeadBinding),
}

pub use errors::{DeadBinding, Growing};
