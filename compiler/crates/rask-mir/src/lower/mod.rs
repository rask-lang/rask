// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! MIR lowering - transform AST to MIR CFG.

mod arrays;
mod closures;
mod collections;
mod concurrency;
mod errors;
mod expr;
mod iterators;
mod json_decode;
mod match_lower;
mod result_path;
mod runtime_args;
mod stmt;
pub(crate) use stmt::{is_runtime_handle, mutate_param_by_pointer};

use crate::FieldAccess;
use crate::operand::Mint;
use crate::{
    BlockBuilder, MirFunction, MirOperand, MirRValue, MirStmt, MirStmtKind, MirTerminator,
    MirTerminatorKind, MirType, BlockId, LocalId, operand::{MirConst, FunctionRef},
};
use crate::types::{StructLayoutId, EnumLayoutId};
use rask_ast::{
    decl::{ConstDecl, Decl, DeclKind, FnDecl},
    expr::{BinOp, Expr, ExprKind, UnaryOp},
    NodeId, Span,
};
use rask_layout::{StructLayout, EnumLayout};
use rask_types::Type;
use self::expr::{PatternTest, PlacedElement};
use rask_ast::ty::{ParamMode, TypeExpr};
use std::collections::HashMap;

/// Typed expression result from lowering
type TypedOperand = (MirOperand, MirType);

/// No arm widenings: a lowering context built without a checked program.
static EMPTY_ARM_WIDENINGS: std::sync::LazyLock<HashMap<NodeId, rask_types::Type>> =
    std::sync::LazyLock::new(HashMap::new);

/// `none` for `Link<T>?` — the null address. See `rask_types::abi`.
pub(crate) const LINK_NONE_SENTINEL: i64 = rask_types::abi::LINK_NONE_SENTINEL;

/// The `none` word for a lowered type that is a niche *option*.
///
/// `Link<T>?` collapses to `Link`, so for a link the value and the option are
/// one type and the word itself carries the answer.
pub(crate) fn mir_niche_none(ty: &MirType) -> Option<i64> {
    match ty {
        MirType::Option(inner) if inner.is_niche_payload() => ty.niche_none(),
        MirType::Link(_) => ty.niche_none(),
        _ => None,
    }
}

/// `T?`, collapsing the link niche. `Link<T>?` *is* one word — the address,
/// with null for `none` — so wrapping it in an `Option` would give the local a
/// tagged-union shape codegen then reads a tag byte out of. That read goes
/// through the sentinel itself, which is not an address you may load from.
///
pub(crate) fn option_of(inner: MirType) -> MirType {
    MirType::Option(Box::new(inner))
}

/// `dst = ` a fresh heap block for a value of type `ty`, `size` bytes long.
///
/// `malloc` only promises 16-byte alignment, so an `@align(64)` value goes
/// through `rask_alloc_aligned`. Both blocks go back through `rask_free`.
pub(crate) fn alloc_block_for(dst: LocalId, size: u32, ty: &MirType, target: rask_ast::Target) -> MirStmt {
    let size = MirOperand::Constant(MirConst::Int(size.max(1) as i64));
    let (name, args) = match rask_layout::align_of(ty, target) {
        a if a > crate::MALLOC_ALIGN => (
            "rask_alloc_aligned",
            vec![size, MirOperand::Constant(MirConst::Int(a as i64))],
        ),
        _ => ("rask_alloc", vec![size]),
    };
    MirStmt::dummy(MirStmtKind::Call {
        dst: Some(dst),
        func: FunctionRef::reading(name),
        args,
    })
}


/// An iterator chain recognized from AST method call nesting.
///
/// vec.iter().filter(|x| pred(x)).map(|x| transform(x))
///  ↓source    ↓adapters[0]        ↓adapters[1]
///
/// Fused into a single index-based loop at MIR level.
pub(crate) struct IterChain<'a> {
    /// Source collection (the `.iter()` receiver)
    pub source: &'a Expr,
    /// Adapter operations in application order
    pub adapters: Vec<IterAdapter<'a>>,
}

/// A single iterator adapter operation.
pub(crate) enum IterAdapter<'a> {
    Filter { closure: &'a Expr },
    Map { closure: &'a Expr },
    Take { count: &'a Expr },
    Skip { count: &'a Expr },
    TakeWhile { closure: &'a Expr },
    SkipWhile { closure: &'a Expr },
    Enumerate,
}

/// #270: classify a function's params for `mutate` write-back. Returns one entry
/// per param: `Some(ty)` for a `mutate` param that needs a pointer of its own,
/// `None` otherwise. A real aggregate's local already is an address, so it stays
/// `None`; a scalar and a container handle both need one, for the same reason —
/// the local holds a value rather than a place (#270, #1197).
///
/// A receiver only gets a pointer from a Rask body. A `@native` method's
/// receiver is whatever its C signature takes, which is the value:
/// `Random.u64(mutate self)` hands `rask_rng_u64` the handle.
/// A parameter's MIR type: the checker's, from `sig`, for a function it
/// checked; the written one for a function made after.
fn param_mir_type(p: &rask_ast::decl::Param, sig: Option<&rask_types::FnSignature>, ctx: &MirContext) -> Option<MirType> {
    match sig {
        Some(sig) => sig.params.iter().find(|(n, _)| *n == p.name).map(|(_, t)| ctx.type_to_mir(t)),
        None => p.ty.as_ref().map(|t| ctx.resolve_type_expr(t)),
    }
}

/// The checker's type for each of `params`, in order.
fn sig_param_tys(params: &[rask_ast::decl::Param], sig: Option<&rask_types::FnSignature>) -> Vec<Option<Type>> {
    params
        .iter()
        .map(|p| sig.and_then(|s| s.params.iter().find(|(n, _)| *n == p.name)).map(|(_, t)| t.clone()))
        .collect()
}

fn scalar_mutate_params(
    f: &rask_ast::decl::FnDecl,
    sig: Option<&rask_types::FnSignature>,
    ctx: &MirContext,
) -> Vec<Option<MirType>> {
    let native = f.body_lives_elsewhere();
    f.params
        .iter()
        .map(|p| {
            if (native && p.name == "self") || !param_is_mutate(f, p, ctx) {
                return None;
            }
            let ty = param_mir_type(p, sig, ctx)?;
            mutate_param_passing(ParamMode::Mutate, false, &ty).0
        })
        .collect()
}

/// Which params are `mutate` on an aggregate — the ones the caller passes by
/// address, so a callee's write is supposed to reach the caller's storage.
fn aggregate_mutate_params(
    f: &rask_ast::decl::FnDecl,
    sig: Option<&rask_types::FnSignature>,
    ctx: &MirContext,
) -> Vec<bool> {
    let native = f.body_lives_elsewhere();
    f.params
        .iter()
        .map(|p| {
            if !param_is_mutate(f, p, ctx) {
                return false;
            }
            let Some(ty) = param_mir_type(p, sig, ctx) else { return false };
            mutate_param_passing(ParamMode::Mutate, native && p.name == "self", &ty).1
        })
        .collect()
}

/// How a parameter of type `ty` is passed: `(Some(ty), _)` for a `mutate`
/// parameter that gets a pointer of its own (a scalar, or a container handle
/// that isn't a native method's receiver), `(_, true)` for a `mutate` aggregate whose local
/// already is the caller's address. A declared function, a closure literal
/// and a call through a function value all answer from here, so the two
/// ends of a call can't disagree.
pub(crate) fn mutate_param_passing(mode: ParamMode, native_receiver: bool, ty: &MirType) -> (Option<MirType>, bool) {
    if mode != ParamMode::Mutate {
        return (None, false);
    }
    if crate::lower::stmt::mutate_param_needs_own_pointer(native_receiver, ty) {
        (Some(ty.clone()), false)
    } else {
        (None, crate::lower::stmt::mutate_param_by_pointer(ty))
    }
}

/// What lowering knows about a function a call can name: the program's own
/// functions by the symbol each is emitted under, and the stdlib's natives by
/// `Type_method`. A call finds its callee's through the symbol the checker's
/// target resolves to (`MirLowerer::callee_sig`), never by putting a name
/// together from what the source spelled.
#[derive(Clone)]
struct FuncSig {
    ret_ty: MirType,
    /// #270: per-parameter (is_mutate, scalar type) — populated for user
    /// functions/methods. A `Some(ty)` entry marks a scalar `mutate` param that
    /// is passed by pointer (the caller passes an address, the callee loads/stores
    /// through it); `None` means the param is not a by-pointer scalar mutate.
    /// Empty for extern/stdlib (no scalar mutate write-back).
    scalar_mutate_params: Vec<Option<MirType>>,
    /// Per-parameter: a `mutate` param of an aggregate type, which the caller
    /// passes as an address. A collection element passed here has to be written
    /// back after the call — the caller handed over a copy.
    aggregate_mutate_params: Vec<bool>,
    /// Element type when the function returns `Vec<T>`. `ret_ty` collapses a Vec
    /// to an opaque pointer, so `for x in f()` has nothing to type its binding
    /// from once the checker's node types are out of reach (a closure body, an
    /// instantiated copy) — the declared return type is the remaining record.
    ret_vec_elem: Option<MirType>,
    /// The checker's parameter types, positionally. What an argument is
    /// coerced into, and what an unannotated closure argument's parameters
    /// are: `|req| { … }` passed to a `func(Request) -> Response` parameter
    /// has nothing else to go on when the closure has no checked type of its
    /// own. `None` for a function made after checking.
    param_tys: Vec<Option<Type>>,
    /// `take self`: the call consumes its receiver (an `ensure` on it is
    /// cancelled, a handle field it came from is emptied).
    take_self: bool,
    /// Writes through `self`: `mutate self` or `take self` as declared, or a
    /// private method whose mode type.gradual/GC9 inferred from its body. A
    /// receiver reached through a field or an element has to be handed over
    /// as the place, or the write lands in a copy. Never set for a native
    /// method, which writes through the receiver value it is handed.
    mutates_self: bool,
    /// The parameters declared `take`, by position, `self` counted like the
    /// other per-parameter lists. Handing a linear value to one moves it
    /// (mem.linear/L5); a borrowed parameter doesn't. Counted without `self`,
    /// a method's `take` argument read as borrowed (`v.push(t)`, #2310).
    takes: Vec<usize>,
}

impl FuncSig {
    /// A function lowering makes up: it returns `ret_ty`, and nothing about
    /// its parameters is asked of it.
    fn returning(ret_ty: MirType) -> Self {
        FuncSig {
            ret_ty,
            scalar_mutate_params: Vec::new(),
            aggregate_mutate_params: Vec::new(),
            ret_vec_elem: None,
            param_tys: Vec::new(),
            take_self: false,
            mutates_self: false,
            takes: Vec::new(),
        }
    }

    /// A function declared in Rask, at the instance `sig` describes.
    fn declared(f: &rask_ast::decl::FnDecl, symbol: &str, sig: Option<rask_types::FnSignature>, ctx: &MirContext) -> Self {
        let (ret_ty, ret_vec_elem) = match &sig {
            Some(s) => (ctx.type_to_mir(&s.ret), ctx.vec_elem_mir(&s.ret)),
            None => (ctx.fn_ret_ty(f.id, f.ret_ty.as_ref()), vec_elem_of_type(f.ret_ty.as_ref(), ctx)),
        };
        FuncSig {
            ret_ty,
            scalar_mutate_params: scalar_mutate_params(f, sig.as_ref(), ctx),
            aggregate_mutate_params: aggregate_mutate_params(f, sig.as_ref(), ctx),
            ret_vec_elem,
            param_tys: sig_param_tys(&f.params, sig.as_ref()),
            take_self: f.params.first().is_some_and(|p| param_is_take(f, p, ctx)),
            mutates_self: method_mutates_self(f, ctx),
            takes: take_positions(&f.params),
        }
    }
}

/// Every signature a call in this program can reach (`FuncSig`): the
/// program's functions by id, the stdlib natives by runtime symbol, and the
/// `extern "C"` declarations in `all_decls` by C name.
fn program_signatures(all_decls: &[Decl], ctx: &MirContext) -> HashMap<crate::Callee, FuncSig> {
    use crate::Callee;
    let mut sigs = HashMap::new();
    for meta in rask_stdlib::mir_metadata::method_metas() {
        sigs.insert(Callee::Native(meta.qualified_name.clone()), FuncSig::returning(ctx.resolve_type_expr(&meta.ret_ty)));
    }
    let reg = rask_stdlib::stubs::StubRegistry::load();
    for ty in reg.type_names() {
        for m in reg.methods(ty) {
            let Some(sig) = sigs.get_mut(&Callee::Native(format!("{}_{}", ty, m.name))) else { continue };
            sig.take_self = m.take_self;
            // `mutates_self` stays false: a native gets its receiver as the
            // value it is (a `Vec` is a pointer to its header), and writes
            // through that. Handing it the place's address instead gives it a
            // pointer to the pointer.
            let first = usize::from(m.takes_self);
            sig.takes = m.param_modes.iter().enumerate().filter(|(_, mode)| mode.is_take).map(|(i, _)| i + first).collect();
        }
    }
    for (id, m) in &ctx.instances {
        if let DeclKind::Fn(f) = &m.body.kind {
            sigs.insert(Callee::Func(*id), FuncSig::declared(f, &m.name, ctx.instance_sig(f, Some(m)), ctx));
        }
    }
    for d in all_decls {
        if let DeclKind::Extern(ext) = &d.kind {
            let ret = match ctx.typed.and_then(|t| t.extern_sigs.get(&d.id)) {
                Some(sig) if sig.ret != Type::Unit => ctx.type_to_mir(&sig.ret),
                _ => MirType::Void,
            };
            sigs.insert(Callee::Extern(ext.name.clone()), FuncSig::returning(ret));
        }
    }
    sigs
}

/// What a resolved call runs: the instance monomorphization made, or, for a
/// stdlib declaration the C runtime answers, the runtime entry by its symbol.
pub fn resolved_callee(c: rask_mono::ResolvedCall) -> crate::Callee {
    match c.func {
        Some(id) => crate::Callee::Func(id),
        None => crate::Callee::Native(c.symbol),
    }
}

/// Loop context for break/continue
struct LoopContext {
    label: Option<String>,
    /// Block to jump to on `continue`
    continue_block: BlockId,
    /// Block to jump to on `break`
    exit_block: BlockId,
    /// For `break value` - local to assign the value to
    result_local: Option<LocalId>,
    /// ensure_stack depth when loop started — loop-scoped ensures
    /// are stack[ensure_depth..] and must run on break/continue/iteration-end.
    ensure_depth: usize,
}

/// One wrapper layer of a type, as seen by `coerce_into_wrapper`.
#[derive(Debug, Clone, PartialEq)]
enum WrapLayer {
    Option,
    Result { err: MirType },
}

/// Every value the program computes at compile time, handed down from the
/// fold (ctrl.comptime/CT2, CT56). A `comptime` position never reaches MIR as
/// code to run: it reaches it as the value, or the program didn't compile.
#[derive(Debug, Clone, Default)]
pub struct Folded {
    /// Each folded node — a `comptime` block, a call to a `comptime func` —
    /// and where its value lives.
    pub nodes: HashMap<NodeId, FoldedNode>,
    /// Module consts whose value is folded, by key (`const_key`), and the
    /// node holding it.
    pub consts: HashMap<String, NodeId>,
    /// The data the values live in, by symbol.
    pub data: HashMap<String, ComptimeGlobalMeta>,
    /// Each `comptime` statement the fold settled, by the statement.
    pub statements: HashMap<NodeId, FoldedStmt>,
}

/// What a `comptime` statement came to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FoldedStmt {
    /// A `comptime if`: which arm of its `if` / `else if` chain the program
    /// keeps, counted from 0 (`comptime_if::arm`). One past the last
    /// condition is the final `else`, or nothing when there is none. Only
    /// that arm is code; the others were never there.
    Branch(usize),
    /// A `comptime { … }` of statements: it ran while compiling, and nothing
    /// of it is left to run.
    Ran,
}

/// One folded value: its data symbol, and the MIR type its bytes were written
/// as. The bytes and the type come from the same place, so a read can't pick
/// a width the write didn't use.
#[derive(Debug, Clone)]
pub struct FoldedNode {
    pub symbol: String,
    pub ty: MirType,
}

/// What a folded value's data holds.
#[derive(Debug, Clone, PartialEq)]
pub enum FoldedForm {
    /// The value exactly as it sits in memory; a use copies it out.
    Value,
    /// A string's characters. A use is a string literal, which is already
    /// const data with a sentinel refcount (#1074).
    Text,
    /// A list's elements. A use builds a `Vec` the user owns from them.
    List,
    /// A map's entries, key then value. A use inserts them into a new map: a
    /// hash table seeds its layout per process, so there's no table to emit
    /// (#1075).
    Map,
}

/// The data behind a folded value.
#[derive(Debug, Clone)]
pub struct ComptimeGlobalMeta {
    pub form: FoldedForm,
    pub bytes: Vec<u8>,
    /// Element count (for a list or a map)
    pub elem_count: usize,
    /// What a list's elements are, from its checked type. Without it, indexing
    /// one had no element type to resolve, and an empty `Vec<string>` came out
    /// with word-sized slots for sixteen-byte strings.
    pub elem: Option<MirType>,
    /// What a folded `Map`'s keys and values are. The blob is its entries as
    /// `(K, V)` tuples, and lowering builds the map they go into.
    pub map_types: Option<(MirType, MirType)>,
    /// `(byte offset, text)` for each string too long to sit inline.
    /// Codegen emits a static header for the text and writes its address at the
    /// offset — a pointer isn't a byte, so it can't travel in `bytes`.
    pub string_relocs: Vec<(usize, String)>,
}

/// The data symbol for a folded node.
pub fn folded_symbol(node: NodeId) -> String {
    format!("__comptime_{}", node.0)
}

/// Prefix for the writable data slot holding a module-level const's value.
/// Codegen finds the slots by scanning `GlobalRef` names for this prefix, so
/// the two sides can't drift apart.
pub const CONST_SLOT_PREFIX: &str = "__rask_const_slot__";

/// The body of a `main` that can return an error; `main` itself is the
/// wrapper that reports it (`MirLowerer::entry_wrapper`).
pub const ENTRY_BODY_FN: &str = "main$body";

/// The name a module const goes by in MIR: a dependency's by its link
/// symbol, so a program's `LIMIT` and a package's `LIMIT` each get their own
/// slot, init thunk and local; any other const by its own name. A reference
/// finds it through what the name resolved to (`MirContext::const_key_at`).
pub fn const_key(link_symbols: &HashMap<NodeId, String>, decl: &Decl, c: &ConstDecl) -> String {
    link_symbols.get(&decl.id).cloned().unwrap_or_else(|| c.name.clone())
}

/// Data-slot name for a module-level const.
pub fn const_slot_name(const_name: &str) -> String {
    format!("{}{}", CONST_SLOT_PREFIX, const_name)
}

/// The function that runs every const's init thunk, each after the consts
/// it reads (`rask_compiler::const_order`). `main` calls it first; a runner
/// replacing `main` does the same.
pub const CONST_INIT_ALL_FN: &str = "__rask_const_init_all";

/// Name of the thunk that fills a module-level const's slot. One per const,
/// run by `CONST_INIT_ALL_FN`.
pub fn const_init_fn_name(const_name: &str) -> String {
    format!("__rask_const_init__{}", const_name)
}

/// Local in an init thunk holding the initializer's value. Named so the
/// measuring pass can read the const's real MIR type back off the thunk.
const CONST_SLOT_VALUE_LOCAL: &str = "__const_slot_value";

/// A literal initializer folds to a constant, so a copy per function is
/// indistinguishable from a shared one. Must agree with `try_eval_const_init`.
///
/// A literal some type builds itself from (type.primitives/L9) isn't one: its
/// value is the folded result of the type's conversion, not the number written.
/// Nor is one going into a wrapper, `const W: i64?? = 7`: the init thunk builds
/// the layers the declared type says.
fn const_init_is_literal(init: &Expr, declared: Option<&MirType>, ctx: &MirContext) -> bool {
    !matches!(declared, Some(MirType::Option(_) | MirType::Result { .. }))
        && matches!(
        &init.kind,
        ExprKind::Int(..) | ExprKind::Float(..) | ExprKind::String(_) | ExprKind::Bytes(_) | ExprKind::Bool(_)
    ) && !ctx.folded.nodes.contains_key(&init.id)
        && !ctx.typed.is_some_and(|t| t.literal_conversions.contains_key(&init.id))
}

/// Empty tables, for the fields a caller doesn't have. `'static`, so they
/// satisfy any `MirContext<'a>`.
mod empty {
    use super::*;
    use std::sync::OnceLock;

    macro_rules! empty_of {
        ($name:ident, $ty:ty) => {
            pub fn $name() -> &'static $ty {
                static V: OnceLock<$ty> = OnceLock::new();
                V.get_or_init(Default::default)
            }
        };
    }
    empty_of!(strings, std::collections::HashSet<String>);
    empty_of!(node_ids, std::collections::HashSet<NodeId>);
    empty_of!(folded, Folded);
    empty_of!(node_names, HashMap<NodeId, String>);
    empty_of!(map_key_fns, HashMap<NodeId, rask_mono::MapKeyFns>);
    empty_of!(decode_defaults, HashMap<(rask_layout::LayoutKey, String), crate::FuncId>);
    empty_of!(claim_generators, HashMap<rask_types::TypeId, crate::FuncId>);
    empty_of!(custom_decodes, HashMap<rask_types::TypeId, rask_mono::CustomDecodeFn>);
    empty_of!(custom_encodes, HashMap<rask_types::TypeId, crate::FuncId>);
    empty_of!(own_debugs, HashMap<rask_types::Type, crate::FuncId>);
    empty_of!(elem_clones, HashMap<rask_types::Type, crate::FuncId>);
    empty_of!(vtables, HashMap<(rask_types::Type, rask_check::BoxedAs), rask_mono::VTable>);
    empty_of!(symbols, rask_mono::Symbols);
    empty_of!(erased_try_errors, HashMap<NodeId, rask_check::ErasedError>);
    empty_of!(catch_block_errors, HashMap<NodeId, Type>);
}

impl<'a> MirContext<'a> {
    /// The machine being lowered for.
    pub fn target(&self) -> rask_ast::Target {
        self.target
    }

    /// A context from the checker's and monomorphizer's output.
    ///
    /// Six call sites used to build this struct field by field — 21 fields each,
    /// across two crates — and they drifted. The comptime evaluator passed an
    /// empty `call_targets` for two months, because an unrelated commit needed
    /// the struct to compile and an empty map was the quickest way there; the
    /// effect was a `comptime { }` block lowering with method dispatch blanked
    /// out while the same code lowered by the main pipeline had it (#425, #727).
    ///
    /// The tables that come straight off `TypedProgram` are read here, so
    /// they can't be forgotten or blanked. The per-node records come from
    /// `records` instead, which the real pipeline builds merged with the
    /// monomorphizer's instantiated bodies (`MonoProgram::node_records`):
    /// taking the unmerged ones off `typed` would lose every generic
    /// instantiation.
    ///
    /// Everything else defaults to empty, with a `with_*` to set it. A new field
    /// is one edit here, and no call site can miss it.
    pub fn new(
        typed: &'a rask_check::TypedProgram,
        struct_layouts: &'a [StructLayout],
        enum_layouts: &'a [EnumLayout],
        records: &'a rask_mono::NodeRecords,
        type_names: &'a HashMap<rask_types::TypeId, String>,
    ) -> Self {
        Self {
            struct_layouts,
            enum_layouts,
            node_types: NodeMap::of(&records.node_types),
            call_targets: NodeMap::of(&records.call_targets),
            instance_args: None,
            stand_in: false,
            copy_params: Default::default(),
            type_params: &[],
            owner_bounds: &[],
            operator_targets: NodeMap::of(&records.operator_targets),
            error_wraps: &records.error_wraps,
            fallback_keeps_shape: &records.fallback_keeps_shape,
            err_returns: &records.err_returns,
            escaping_closures: &records.escaping_closures,
            lent_captures: &records.lent_captures,
            field_reuses: &records.field_reuses,
            quiet_loops: &records.quiet_loops,
            moving_reads: &records.moving_reads,
            ensure_cancels: &records.ensure_cancels,
            ensure_subjects: &records.ensure_subjects,
            task_bound_closures: NodeSet::of(&records.task_bound_closures),
            type_names,
            handle_releases: rask_mono::drop_names::handle_releases(&typed.types),
            // Straight off the checker — never optional.
            type_defs: &typed.types,
            target: typed.types.target(),
            mutate_self_fns: Some(&typed.mutate_self_fns),
            take_self_fns: Some(&typed.take_self_fns),
            interface_coercions: &typed.interface_coercions,
            interface_casts: &typed.interface_casts,
            erased_try_errors: &typed.erased_try_errors,
            catch_block_errors: &typed.catch_block_errors,
            arm_widenings: &typed.arm_widenings,
            c_fn_pointers: &typed.c_fn_pointers,
            c_contexts: &typed.c_contexts,
            copied_reads: &typed.copied_reads,
            c_macro_calls: &typed.c_macro_calls,
            try_chain_placement: &typed.try_chain_placement,
            inferred_fn_ret: &typed.inferred_fn_ret,
            fn_sigs: &typed.fn_sigs,
            typed: Some(typed),
            instances: HashMap::new(),
            next_func: std::cell::Cell::new(0),
            const_inits: std::cell::RefCell::new(HashMap::new()),
            const_init_all: std::cell::OnceCell::new(),
            signatures: std::cell::OnceCell::new(),
            // Defaults; the `with_*` below set the ones a caller has.
            folded: empty::folded(),
            comptime_inline: false,
            package_modules: empty::strings(),
            sources: None,
            interface_methods: HashMap::new(),
            interface_take_self: HashMap::new(),
            map_key_fns: CallMap::of(empty::map_key_fns()),
            decode_defaults: empty::decode_defaults(),
            claim_generators: empty::claim_generators(),
            custom_decodes: empty::custom_decodes(),
            custom_encodes: empty::custom_encodes(),
            own_debugs: empty::own_debugs(),
            elem_clones: empty::elem_clones(),
            vtables: empty::vtables(),
            symbols: empty::symbols(),
            unreached_consts: empty::node_ids(),
            entry: None,
            const_slot_types: std::cell::RefCell::new(HashMap::new()),
        }
    }

    pub fn with_folded(mut self, folded: &'a Folded) -> Self {
        self.folded = folded;
        self
    }

    /// Code run while compiling: it runs on the compiler's own machine, at
    /// its pointer width, whatever the program is built for.
    pub fn running_comptime(mut self) -> Self {
        self.comptime_inline = true;
        self.target = rask_ast::Target::host();
        self
    }

    pub fn with_package_modules(
        mut self,
        modules: &'a std::collections::HashSet<String>,
    ) -> Self {
        self.package_modules = modules;
        self
    }

    pub fn with_sources(mut self, sources: &'a rask_ast::SourceMap) -> Self {
        self.sources = Some(sources);
        self
    }

    pub fn with_interface_methods(mut self, methods: HashMap<String, Vec<String>>) -> Self {
        self.interface_methods = methods;
        self
    }

    pub fn with_interface_take_self(mut self, methods: HashMap<String, std::collections::HashSet<String>>) -> Self {
        self.interface_take_self = methods;
        self
    }

    /// What monomorphization decided per call: which copy it names, and the
    /// key functions a map it builds needs.
    /// Lower what follows as `records`' instance: its records answer for its
    /// body's nodes before the checker's do.
    pub fn enter_instance(&mut self, f: &'a rask_mono::MonoFunction) {
        self.instance_args = Some((&f.type_args, &f.projections));
        self.stand_in = f.stand_in;
        self.type_params = match &f.body.kind {
            rask_ast::decl::DeclKind::Fn(d) => &d.type_params,
            _ => &[],
        };
        self.owner_bounds = &f.owner_bounds;
        self.copy_params = self
            .owner_bounds
            .iter()
            .chain(self.type_params)
            .filter(|p| p.bounds.iter().any(|b| b.ty.name().is_some_and(|n| rask_check::bound_implies_copy(&n))))
            .map(|p| p.name.clone())
            .collect();
        let inst = match self.typed {
            Some(typed) if !f.type_args.is_empty() => Some(rask_mono::Instance::new(&f.type_args, &f.projections, typed)),
            _ => None,
        };
        self.node_types.instance = inst.map(|i| (i, (|inst: &rask_mono::Instance<'_>, id: NodeId| inst.node_type(id)) as fn(&rask_mono::Instance<'_>, NodeId) -> Option<Type>));
        self.call_targets.instance = inst.map(|i| (i, (|inst: &rask_mono::Instance<'_>, id: NodeId| inst.call_target(id)) as fn(&rask_mono::Instance<'_>, NodeId) -> Option<rask_check::Callee>));
        self.operator_targets.instance = inst.map(|i| (i, (|inst: &rask_mono::Instance<'_>, id: NodeId| inst.operator_target(id)) as fn(&rask_mono::Instance<'_>, NodeId) -> Option<rask_check::OperatorTarget>));
        self.task_bound_closures.instance = inst;
        self.map_key_fns.instance = Some(&f.calls.map_key_fns);
    }

    /// The interface method a call `x.method(…)` runs when `x` is the type
    /// parameter `param` of the function being lowered: the first of its
    /// bounds (or their super-interfaces) to declare it, with the interface's
    /// name.
    pub fn bound_method(&self, param: &str, method: &str) -> Option<(String, &'a rask_types::MethodSig)> {
        let bounds = self
            .type_params
            .iter()
            .chain(self.owner_bounds)
            .filter(|p| p.name == param)
            .flat_map(|p| p.bounds.iter().map(|b| b.ty.clone()))
            .collect();
        self.interfaces_method(bounds, method)
    }

    /// `method` as the interface named `interface` (or a super-interface)
    /// declares it.
    pub fn interface_method(&self, interface: &str, method: &str) -> Option<(String, &'a rask_types::MethodSig)> {
        let written = rask_ast::ty::TypeExpr::named(interface);
        self.interfaces_method(vec![written], method)
    }

    /// Whether the type parameter `param` of the body being lowered is bounded
    /// by `interface`, directly or through a bound's super-interfaces.
    pub fn param_bounded_by(&self, param: &str, interface: &str) -> bool {
        let defs: &'a rask_check::TypeTable = self.type_defs;
        let mut work: Vec<rask_ast::ty::TypeExpr> = self
            .type_params
            .iter()
            .chain(self.owner_bounds)
            .filter(|p| p.name == param)
            .flat_map(|p| p.bounds.iter().map(|b| b.ty.clone()))
            .collect();
        let mut seen = std::collections::HashSet::new();
        while let Some(bound) = work.pop() {
            let Some(id) = defs.interface_decl(&bound) else { continue };
            if !seen.insert(id) {
                continue;
            }
            let Some(rask_types::TypeDef::Interface { name, super_interfaces, .. }) = defs.get(id) else {
                continue;
            };
            if defs.interface_symbol(name, Some(id)) == interface {
                return true;
            }
            work.extend(super_interfaces.iter().cloned());
        }
        false
    }

    fn interfaces_method(&self, work: Vec<rask_ast::ty::TypeExpr>, method: &str) -> Option<(String, &'a rask_types::MethodSig)> {
        self.declaring_interface(work, method).map(|(name, sig, _)| (name, sig))
    }

    /// The type each parameter of `method` has as the interface named
    /// `interface` declares it, for an argument passed through an `any`
    /// box. A type naming one of the interface's own type parameters takes
    /// the box's argument for it (`box_args`, as in `any Gen<i64>`). `None`
    /// where it names a parameter of an interface further up, which the box
    /// doesn't carry.
    pub fn interface_param_tys(
        &self,
        interface: &str,
        method: &str,
        box_args: &[rask_types::Type],
    ) -> Vec<Option<rask_types::Type>> {
        let written = rask_ast::ty::TypeExpr::named(interface);
        let Some((declarer, sig, generics)) = self.declaring_interface(vec![written], method) else {
            return Vec::new();
        };
        let subst: std::collections::HashMap<&str, rask_types::Type> =
            if declarer == interface && box_args.len() == generics.len() {
                generics.iter().map(|g| g.name.as_str()).zip(box_args.iter().cloned()).collect()
            } else {
                std::collections::HashMap::new()
            };
        let is_param = |n: &str| generics.iter().any(|g| g.name == n);
        sig.params
            .iter()
            .map(|(t, _)| {
                if !t.mentions_type_param(&is_param) {
                    return Some(t.clone());
                }
                let t = rask_check::TypeChecker::substitute_type_params(t, &subst);
                (!t.mentions_type_param(&is_param)).then_some(t)
            })
            .collect()
    }

    /// `interfaces_method`, with the type parameters of the interface that
    /// declares the method.
    fn declaring_interface(
        &self,
        mut work: Vec<rask_ast::ty::TypeExpr>,
        method: &str,
    ) -> Option<(String, &'a rask_types::MethodSig, &'a [rask_types::InterfaceTypeParam])> {
        let defs: &'a rask_check::TypeTable = self.type_defs;
        let mut seen = std::collections::HashSet::new();
        while let Some(bound) = work.pop() {
            let Some(id) = defs.interface_decl(&bound) else { continue };
            if !seen.insert(id) {
                continue;
            }
            let Some(rask_types::TypeDef::Interface { name, methods, super_interfaces, type_params, .. }) = defs.get(id) else {
                continue;
            };
            if let Some(sig) = methods.iter().find(|m| m.name == method) {
                return Some((defs.interface_symbol(name, Some(id)), sig, type_params.as_slice()));
            }
            work.extend(super_interfaces.iter().cloned());
        }
        None
    }

    pub fn with_mono_calls(mut self, mono: &'a rask_mono::MonoProgram) -> Self {
        self.instances = mono.functions.iter().filter(|f| !f.runs_in_runtime()).map(|f| (f.id, f)).collect();
        self.next_func.set(mono.ids_given);
        self.map_key_fns = CallMap::of(&mono.map_key_fns);
        self.decode_defaults = &mono.decode_defaults;
        self.claim_generators = &mono.claim_generators;
        self.custom_decodes = &mono.custom_decodes;
        self.own_debugs = &mono.own_debugs;
        self.elem_clones = &mono.elem_clones;
        self.custom_encodes = &mono.custom_encodes;
        self.vtables = &mono.vtables;
        self.symbols = &mono.symbols;
        self.unreached_consts = &mono.unreached_consts;
        self.entry = mono.entry;
        self
    }


}

/// No extern takes a closure through a context pointer.
pub(crate) static EMPTY_C_CONTEXTS: std::sync::LazyLock<HashMap<String, rask_check::CContext>> =
    std::sync::LazyLock::new(HashMap::new);
pub(crate) static EMPTY_C_MACRO_CALLS: std::sync::LazyLock<HashMap<NodeId, rask_c_parse::cexpr::MacroCall>> =
    std::sync::LazyLock::new(HashMap::new);

/// No `.clone()` turned into a copy.
pub(crate) static EMPTY_COPIED_READS: std::sync::LazyLock<std::collections::HashSet<NodeId>> =
    std::sync::LazyLock::new(std::collections::HashSet::new);

/// No function value coerced to a C function pointer.
pub(crate) static EMPTY_C_FN_POINTERS: std::sync::LazyLock<std::collections::HashSet<NodeId>> =
    std::sync::LazyLock::new(std::collections::HashSet::new);

/// Layout context for MIR lowering — struct/enum metadata from monomorphization.
pub struct MirContext<'a> {
    pub struct_layouts: &'a [StructLayout],
    /// GC9: spans of methods whose `self` is mutable, from the type checker.
    /// A declared `mutate self` is visible on the Param, but an *inferred* one
    /// isn't — this carries the checker's answer so lowering doesn't re-derive
    /// the rule. Keyed by (span.start, span.end, file_id).
    ///
    /// `None` means no type checker ran, which is only legitimate for the
    /// synthetic lowering units the unit tests hand-build. A real compile that
    /// arrives without it is a plumbing bug, and `method_mutates_self` says so
    /// rather than quietly answering "doesn't mutate".
    pub mutate_self_fns: Option<&'a std::collections::HashSet<NodeId>>,
    /// GC9's inferred `take self`: private methods whose plain `self` the
    /// checker decided is given away (#2737). `None` exactly when
    /// `mutate_self_fns` is.
    pub take_self_fns: Option<&'a std::collections::HashSet<NodeId>>,
    pub enum_layouts: &'a [EnumLayout],
    /// Type information for each expression node from type checking
    pub node_types: NodeMap<'a, Type>,
    /// TypeId → name mapping from the type checker, for resolving Named types.
    pub type_names: &'a HashMap<rask_types::TypeId, String>,
    /// What frees each declared handle, by its id, read off the checker's
    /// table once (`rask_mono::drop_names`).
    pub handle_releases: rask_mono::drop_names::HandleReleases,
    /// The checker's type table.
    ///
    /// A layout has dropped `@resource` and substituted its field types by the
    /// time it exists, and `std.reflect`'s `is_resource` and flatness walk are
    /// asking about exactly those (#791). This is the declarations as the checker
    /// recorded them — the same thing the interpreter reads off its AST maps.
    pub type_defs: &'a rask_check::TypeTable,
    /// The machine being lowered for: the checker's, except for code run
    /// while compiling, which runs on the compiler's own machine.
    pub target: rask_ast::Target,
    /// Every value computed at compile time. Lowering reads these instead
    /// of lowering the code that would compute them.
    pub folded: &'a Folded,
    /// Lowering a program that runs while compiling (`rask_compiler::
    /// comptime_miri`): a `comptime` block is its code, a `comptime if` is an
    /// `if`, and a literal its type builds calls that type's conversion.
    pub comptime_inline: bool,
    /// Names of imported external packages — used to recognize cross-package
    /// qualified calls like `pkg.func()` and `pkg.Type` field access.
    pub package_modules: &'a std::collections::HashSet<String>,
    /// The program's files, for a try site's origin (None in tests).
    pub sources: Option<&'a rask_ast::SourceMap>,
    /// Interface method lists for interface object dispatch.
    /// Key: interface name, Value: method names in declaration order.
    pub interface_methods: HashMap<String, Vec<String>>,
    /// The methods of each interface declared `take self`, by the same keys.
    /// A call through `any Interface` to one of these consumes the box.
    pub interface_take_self: HashMap<String, std::collections::HashSet<String>>,
    /// TR5: implicit interface coercion sites, by the value's node.
    pub interface_coercions: &'a HashMap<NodeId, rask_check::BoxedAs>,
    /// TR5: `value as any I`, by the cast's node.
    pub interface_casts: &'a HashMap<NodeId, rask_check::BoxedAs>,
    /// See `TypedProgram::arm_widenings`.
    pub arm_widenings: &'a HashMap<NodeId, rask_types::Type>,
    /// CB1/CB2: function values passed where C wants a function pointer.
    pub c_fn_pointers: &'a std::collections::HashSet<NodeId>,
    /// CB3: externs whose callback takes a closure through its context.
    pub c_contexts: &'a HashMap<String, rask_check::CContext>,
    /// Field reads standing in for a `.clone()` that is a byte copy.
    pub copied_reads: &'a std::collections::HashSet<NodeId>,
    /// struct.c-interop/PP4: each call of a C macro, as the checker typed it.
    pub c_macro_calls: &'a HashMap<rask_ast::NodeId, rask_c_parse::cexpr::MacroCall>,
    /// ER31a: `try` sites whose propagated error gets wrapped in a variant of
    /// the enclosing function's error enum, keyed by the `try` expression.
    pub error_wraps: &'a HashMap<NodeId, rask_types::ErrorWrap>,
    /// ER14a: `??` sites whose right side is still wrapped, so the present
    /// path hands back the left operand instead of its payload.
    pub fallback_keeps_shape: &'a std::collections::HashSet<NodeId>,
    /// ER9: `return` values that go to the error side.
    pub err_returns: &'a std::collections::HashSet<NodeId>,
    /// CM1: closure literals that outlive the frame that built them. Those
    /// carry their captures; the rest hold the address and write through it.
    pub escaping_closures: &'a std::collections::HashSet<NodeId>,
    /// CM3: for those closures, the captures that are lent parameters of the
    /// frame that built them (ownership). Held, never freed by the closure.
    pub lent_captures: &'a std::collections::HashMap<NodeId, Vec<String>>,
    /// Assignments whose new value takes the old one: the slot's old value is
    /// the new one's now, so nothing is released before the write (ownership).
    pub field_reuses: &'a std::collections::HashSet<NodeId>,
    /// `for` loops over links that no delete can reach, by source expression
    /// (`rask_check::quiet_loops`): walked without recording the list or keeping a cursor.
    pub quiet_loops: &'a std::collections::HashSet<NodeId>,
    /// Names read whole and handed to a new owner, by the `Ident` expression
    /// (`rask_check::moving_reads`). Inside a sequence loop's body such a read takes the
    /// value out of the frame's slot.
    pub moving_reads: &'a std::collections::HashSet<NodeId>,
    /// Consuming expression → the `ensure` statements it cancels
    /// (`rask_check::ensure_cancels`, ctrl.ensure/C1).
    pub ensure_cancels: &'a std::collections::HashMap<NodeId, Vec<NodeId>>,
    /// `ensure` statement → the binding its cleanup consumes
    /// (ctrl.ensure/C6): what its resource is registered against.
    pub ensure_subjects: &'a std::collections::HashMap<NodeId, String>,
    /// Closures that captured a link or a `Local` box (#1356).
    pub task_bound_closures: NodeSet<'a>,
    /// ER16a: `try` node → the postfix-chain step it attaches to. The branch
    /// goes there, and the rest of the chain works on the payload.
    pub try_chain_placement: &'a HashMap<NodeId, NodeId>,
    /// A map-building call → the `hash`/`eq` its keys go through (#1391).
    pub map_key_fns: CallMap<'a, rask_mono::MapKeyFns>,
    /// (struct, field) → the method that builds that field's decode default.
    pub decode_defaults: &'a HashMap<(rask_layout::LayoutKey, String), crate::FuncId>,
    /// Type → the `generate` that builds it as a claim input (type.claims/IN2).
    pub claim_generators: &'a HashMap<rask_types::TypeId, crate::FuncId>,
    pub custom_decodes: &'a HashMap<rask_types::TypeId, rask_mono::CustomDecodeFn>,
    pub custom_encodes: &'a HashMap<rask_types::TypeId, crate::FuncId>,
    /// A type's own `debug`, for a derived debug that renders a value of it
    /// as a part (`rask_mono::MonoProgram::own_debugs`).
    pub own_debugs: &'a HashMap<rask_types::Type, crate::FuncId>,
    /// An element type's `clone`, for an array clone that runs each
    /// element's (`rask_mono::MonoProgram::elem_clones`).
    pub elem_clones: &'a HashMap<rask_types::Type, crate::FuncId>,
    /// Every function's symbol, and what a method call runs, from
    /// monomorphization.
    pub symbols: &'a rask_mono::Symbols,
    /// Stdlib consts nothing reachable reads: `main` doesn't run their
    /// initializers (`MonoProgram::unreached_consts`).
    pub unreached_consts: &'a std::collections::HashSet<NodeId>,
    /// The program's entry point (`MonoProgram::entry`).
    pub entry: Option<crate::FuncId>,
    /// Monomorphization's vtables, by (concrete type, interface).
    pub vtables: &'a HashMap<(rask_types::Type, rask_check::BoxedAs), rask_mono::VTable>,
    /// See `TypedProgram::erased_try_errors`.
    pub erased_try_errors: &'a HashMap<NodeId, rask_check::ErasedError>,
    /// See `TypedProgram::catch_block_errors`.
    pub catch_block_errors: &'a HashMap<NodeId, Type>,
    /// CALL6: the receiver type dispatch actually selected, per call node.
    ///
    /// Authoritative for method-name qualification. `node_types` holds the type
    /// assigned to the receiver *expression*, which is frequently an unresolved
    /// variable or missing outright; this is the applied type the checker
    /// dispatched on, so lowering reads it instead of guessing a prefix from
    /// the receiver's syntactic shape.
    pub call_targets: NodeMap<'a, rask_check::Callee>,
    /// The type arguments and projections of the instance being lowered:
    /// what its own type parameters stand for in a type its body writes.
    pub instance_args: Option<(&'a [rask_types::TypeBinding], &'a HashMap<(String, String), Type>)>,
    /// The instance being lowered is a stand-in: its type arguments are its
    /// own type parameters (`MonoFunction::stand_in`).
    pub stand_in: bool,
    /// The instance's type parameters bounded by `Copy`.
    pub copy_params: std::collections::HashSet<String>,
    /// The type parameters the function being lowered declares, with their
    /// bounds: what a stand-in's call through a bound reads its modes from.
    pub type_params: &'a [rask_ast::decl::TypeParam],
    /// What a generic owner promises about its parameters, for a method
    /// (`MonoFunction::owner_bounds`). Read beside `type_params`.
    pub owner_bounds: &'a [rask_ast::decl::TypeParam],
    /// OR1: operator calls the checker resolved to a conformance.
    ///
    /// `a * b` is a machine instruction on some pairs and a call on others, and
    /// on a primitive receiver it's the *right* operand that decides. Lowering
    /// can't re-derive that from the receiver's MIR type — an `f64` receiver
    /// looks like plain arithmetic either way — so it reads what the checker
    /// settled on.
    pub operator_targets: NodeMap<'a, rask_check::OperatorTarget>,
    /// Module-level const name → the MIR type its global slot holds.
    ///
    /// Filled by `compute_const_slot_types` before any function is lowered.
    /// It has to come from actually lowering the initializer: the checker's
    /// type for `time.Instant.now()` is the struct `Instant`, but lowering
    /// resolves the stdlib signature to a plain `i64`, and a reference that
    /// guessed the struct would deref a timestamp as a pointer. Left empty,
    /// consts keep the old re-evaluate-per-function behaviour.
    pub const_slot_types: std::cell::RefCell<HashMap<String, MirType>>,
    /// Function name → return type the checker inferred, for the ones that don't
    /// declare it. Only consulted when there's no annotation to read.
    pub inferred_fn_ret: &'a HashMap<NodeId, Type>,
    /// Each checked function's signature, by `FnDecl::id`.
    pub fn_sigs: &'a HashMap<NodeId, rask_types::FnSignature>,
    /// The checker's output, which an instance's records are read from.
    pub typed: Option<&'a rask_check::TypedProgram>,
    /// Every function monomorphization made whose body is in Rask, by id.
    pub instances: HashMap<crate::FuncId, &'a rask_mono::MonoFunction>,
    /// The next id for a function lowering makes itself (a closure body, a
    /// const's init thunk, a fallible `main`'s body). Monomorphization's ids
    /// end where this starts.
    next_func: std::cell::Cell<u32>,
    /// Each module const's init thunk, by the const. The thunk and main's call
    /// to it are made apart, so both ask here.
    const_inits: std::cell::RefCell<HashMap<String, crate::FuncId>>,
    /// The function that runs every init thunk (`CONST_INIT_ALL_FN`).
    const_init_all: std::cell::OnceCell<crate::FuncId>,
    /// Every callable's signature (`program_signatures`), filled by the first
    /// function lowered.
    signatures: std::cell::OnceCell<HashMap<crate::Callee, FuncSig>>,
}

/// A per-node record as lowering reads it. Outside a generic instance it is
/// the checker's record. Inside one it is the generic body's record read at
/// the instance (`rask_mono::Instance`), substituted when asked, the way rustc
/// reads a generic MIR body at an instance. Nothing is stored per instance,
/// and a record that can't be read at the instance is absent rather than the
/// body's generic one.
pub struct NodeMap<'a, V: Clone> {
    pub global: &'a HashMap<NodeId, V>,
    pub instance: Option<(rask_mono::Instance<'a>, fn(&rask_mono::Instance<'_>, NodeId) -> Option<V>)>,
}

impl<V: Clone> Clone for NodeMap<'_, V> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<V: Clone> Copy for NodeMap<'_, V> {}

impl<'a, V: Clone> NodeMap<'a, V> {
    pub fn of(global: &'a HashMap<NodeId, V>) -> Self {
        NodeMap { global, instance: None }
    }

    pub fn get(&self, id: &NodeId) -> Option<std::borrow::Cow<'a, V>> {
        match &self.instance {
            Some((inst, read)) => read(inst, *id).map(std::borrow::Cow::Owned),
            None => self.global.get(id).map(std::borrow::Cow::Borrowed),
        }
    }

    pub fn contains_key(&self, id: &NodeId) -> bool {
        self.get(id).is_some()
    }

    /// No checker ran: a hand-built unit with nothing recorded.
    pub fn is_empty(&self) -> bool {
        self.global.is_empty()
    }
}

/// Which instance each call goes to: the function being lowered's own, from
/// monomorphization, else the program's.
pub struct CallMap<'a, V> {
    pub global: &'a HashMap<NodeId, V>,
    pub instance: Option<&'a HashMap<NodeId, V>>,
}

impl<V> Clone for CallMap<'_, V> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<V> Copy for CallMap<'_, V> {}

impl<'a, V> CallMap<'a, V> {
    pub fn of(global: &'a HashMap<NodeId, V>) -> Self {
        CallMap { global, instance: None }
    }

    pub fn get(&self, id: &NodeId) -> Option<&'a V> {
        self.instance.and_then(|m| m.get(id)).or_else(|| self.global.get(id))
    }

    pub fn contains_key(&self, id: &NodeId) -> bool {
        self.get(id).is_some()
    }
}

/// `NodeMap` for a set of nodes.
#[derive(Clone, Copy)]
pub struct NodeSet<'a> {
    pub global: &'a std::collections::HashSet<NodeId>,
    pub instance: Option<rask_mono::Instance<'a>>,
}

impl<'a> NodeSet<'a> {
    pub fn of(global: &'a std::collections::HashSet<NodeId>) -> Self {
        NodeSet { global, instance: None }
    }

    pub fn contains(&self, id: &NodeId) -> bool {
        match &self.instance {
            Some(inst) => inst.task_bound(*id),
            None => self.global.contains(id),
        }
    }
}

/// For contexts built without checker data (tests, comptime).
pub static EMPTY_FN_SIGS: std::sync::LazyLock<HashMap<NodeId, rask_types::FnSignature>> =
    std::sync::LazyLock::new(HashMap::new);

/// For contexts built without checker data (tests, comptime): no function has an
/// inferred return type, so every signature comes from its annotation.
pub static EMPTY_INFERRED_RET: std::sync::LazyLock<HashMap<NodeId, Type>> =
    std::sync::LazyLock::new(HashMap::new);

impl<'a> MirContext<'a> {
    /// The element of a checked `Vec<T>`, as MIR.
    pub(crate) fn vec_elem_mir(&self, ty: &Type) -> Option<MirType> {
        match self.lang_args(ty, rask_types::LangItem::Vec)?.first()? {
            // An unresolved inference variable is not an answer. It lowers to
            // Ptr, which is indistinguishable from a genuine `Vec<SomeStruct>`,
            // so accepting it here shadowed the fallbacks that *do* know —
            // `Vec.from([1, 2, 3])` ended up with a pointer element type and
            // `|x| { return x + 1 }` compiled to pointer arithmetic (x + 8).
            rask_types::GenericArg::Type(inner) if matches!(**inner, Type::Var(_)) => None,
            rask_types::GenericArg::Type(inner) => Some(self.type_to_mir(inner)),
        }
    }

    /// The number this instance binds a `comptime N: usize` parameter to,
    /// when `name` is one.
    pub fn comptime_len(&self, name: &str) -> Option<usize> {
        let (inst, _) = self.node_types.instance.as_ref()?;
        inst.type_args.iter().find(|b| b.param == name).and_then(|b| match b.ty {
            Type::Len(n) => Some(n),
            _ => None,
        })
    }

    /// `name` is a type parameter this instance binds: the `T` of `T.make(0)`
    /// inside `fresh<T: Make>`.
    pub fn binds_type_param(&self, name: &str) -> bool {
        self.node_types.instance.as_ref().is_some_and(|(inst, _)| {
            inst.type_args.iter().any(|b| b.param == name && !matches!(b.ty, Type::Len(_)))
        })
    }

    /// The module and function a call runs when the checker bound it to a
    /// module's function: `json.encode(v)`, or `encode(v)` after
    /// `import json.encode`. Both spellings file the same target.
    pub fn module_function(&self, call: NodeId) -> Option<(String, String)> {
        let rask_check::Callee::Method { recv, method, .. } = &*self.call_targets.get(&call)? else {
            return None;
        };
        let module = rask_check::receiver_name(recv, &self.typed?.types)?;
        Some((module, method.clone()))
    }

    /// What a method call runs, at this instance: the body's symbol and the
    /// type arguments it was made for. `None` when no body in Rask is behind
    /// the call (a native, a primitive's operation, a builtin).
    pub fn method_call(&self, call: NodeId) -> Option<rask_mono::ResolvedCall> {
        let callee = self.call_targets.get(&call)?;
        let own_args = match &self.node_types.instance {
            Some((inst, _)) => inst.call_type_args(call).unwrap_or_default(),
            None => self.typed?.call_type_args.get(&call).cloned().unwrap_or_default(),
        };
        self.symbols.method_call(&callee, own_args, self.type_defs)
    }

    /// The type arguments the checker recorded for `call`, in the callee's
    /// parameter order and as this instance reads them: `reflect.fields<T>()`
    /// in an instance at `T = Point` gives `[Point]`.
    pub fn call_types(&self, call: NodeId) -> Vec<Type> {
        self.call_bindings(call).into_iter().map(|b| b.ty).collect()
    }

    /// The same, each with the callee's parameter it binds.
    pub fn call_bindings(&self, call: NodeId) -> Vec<rask_types::TypeBinding> {
        let bindings = match &self.node_types.instance {
            Some((inst, _)) => inst.call_type_args(call),
            None => self.typed.and_then(|t| t.call_type_args.get(&call).cloned()),
        };
        bindings.unwrap_or_default()
    }

    /// What a call written as `f(…)` runs, at this instance: a function by
    /// its declaration, or a module's function imported bare (`sleep(d)`
    /// after `import time.sleep`), or a native module function by its runtime
    /// name. `None` for a builtin or a closure held in a variable.
    pub fn call_target(&self, call: NodeId) -> Option<crate::Callee> {
        let callee = self.call_targets.get(&call)?;
        let typed = self.typed?;
        if let rask_check::Callee::Free(sym) = &*callee {
            if typed.is_extern_fn(*sym) {
                return Some(crate::Callee::Extern(typed.symbols.get(*sym)?.name.clone()));
            }
        }
        let type_args = match &self.node_types.instance {
            Some((inst, _)) => inst.call_type_args(call).unwrap_or_default(),
            None => typed.call_type_args.get(&call).cloned().unwrap_or_default(),
        };
        match self
            .symbols
            .free_call(&callee, type_args.clone(), typed)
            .or_else(|| self.symbols.method_call(&callee, type_args, self.type_defs))
        {
            Some(c) => Some(resolved_callee(c)),
            None => self.symbols.native(&callee, self.type_defs).map(crate::Callee::Native),
        }
    }

    /// The call of program function `id`, with the effects its declaration
    /// states. The declaration is looked up by its own symbol,
    /// not the copy's: `Vec_remove_unordered$Rack$Conn` is still
    /// `Vec_remove_unordered`, and its `@moves_out` holds for every copy.
    pub fn call_func(&self, id: crate::FuncId) -> FunctionRef {
        match self.instances.get(&id) {
            Some(f) => FunctionRef::body(id, &f.declared),
            None => FunctionRef::func(id),
        }
    }

    /// What calling `method` on a `recv` runs, for a call lowering makes
    /// that the checker never saw (a sort's `compare`, an index): the program
    /// function the method's declaration became at this receiver, else its
    /// native entry.
    pub fn method_on(&self, recv: &Type, method: &str) -> Option<crate::Callee> {
        let callee = rask_check::Callee::Method {
            recv: recv.clone(),
            method: method.to_string(),
            package: None,
            body: self.type_defs.method_body(recv, method, None),
        };
        match self.symbols.method_call(&callee, Vec::new(), self.type_defs) {
            Some(c) => Some(resolved_callee(c)),
            None => self.symbols.native(&callee, self.type_defs).map(crate::Callee::Native),
        }
    }

    /// The checked type a struct or enum MIR type lays out.
    pub fn declared_type(&self, ty: &MirType) -> Option<Type> {
        let key = match ty {
            MirType::Struct(s) => self.struct_layouts.get(s.id as usize)?.key.as_ref(),
            MirType::Enum(e) => self.enum_layouts.get(e.id as usize)?.key.as_ref(),
            _ => None,
        }?;
        Some(key.ty())
    }

    /// The call of `callee`, shaped as its declaration says.
    pub fn call_ref(&self, callee: crate::Callee) -> FunctionRef {
        match callee {
            crate::Callee::Func(id) => self.call_func(id),
            crate::Callee::Native(name) => FunctionRef::native(name),
            crate::Callee::Extern(name) => FunctionRef::extern_c(name),
        }
    }

    /// An id for a function lowering makes itself.
    pub fn fresh_func(&self) -> crate::FuncId {
        let id = self.next_func.get();
        self.next_func.set(id + 1);
        crate::FuncId(id)
    }

    /// The init thunk of module const `name`.
    pub fn const_init_fn(&self, name: &str) -> crate::FuncId {
        if let Some(id) = self.const_inits.borrow().get(name) {
            return *id;
        }
        let id = self.fresh_func();
        self.const_inits.borrow_mut().insert(name.to_string(), id);
        id
    }

    /// Each module const's init thunk lowering has asked for, by the const.
    pub fn const_init_fns(&self) -> HashMap<String, crate::FuncId> {
        self.const_inits.borrow().clone()
    }

    /// The function that runs every init thunk (`CONST_INIT_ALL_FN`).
    pub fn const_init_all_fn(&self) -> crate::FuncId {
        *self.const_init_all.get_or_init(|| self.fresh_func())
    }

    /// The function a name used as a value refers to, at this instance: the
    /// copy for the type arguments recorded at the name.
    pub fn function_value(&self, name_node: NodeId) -> Option<crate::Callee> {
        let typed = self.typed?;
        let type_args = match &self.node_types.instance {
            Some((inst, _)) => inst.call_type_args(name_node).unwrap_or_default(),
            None => typed.call_type_args.get(&name_node).cloned().unwrap_or_default(),
        };
        self.symbols.function_value(name_node, type_args, typed).map(resolved_callee)
    }

    /// A native module function named as a value (`time.sleep`): the runtime
    /// entry it's called by, `{module}_{function}`. `None` when the name isn't
    /// a module function or the function has a body in Rask
    /// (`function_value` names that one).
    pub fn native_function_value(&self, name_node: NodeId) -> Option<String> {
        let f = self.typed?.module_function_values.get(&name_node)?;
        if self.symbols.of_decl(f.decl).is_some() {
            return None;
        }
        Some(format!("{}_{}", f.module, f.function))
    }

    /// What a method call on a union runs at this instance: one symbol per
    /// member, in member order (`Symbols::union_method_calls`).
    pub fn union_method_calls(&self, call: NodeId) -> Option<Vec<crate::Callee>> {
        let callee = self.call_targets.get(&call)?;
        let calls = self.symbols.union_method_calls(&callee, self.type_defs)?;
        Some(calls.into_iter().map(resolved_callee).collect())
    }

    /// How to call `message()` on each error the result at `node` can carry,
    /// one per union member in member order (`Symbols::error_messages`).
    pub fn error_messages(&self, node: NodeId) -> Option<Vec<rask_mono::MessageCall>> {
        let result = self.lookup_raw_type(node)?;
        self.symbols.error_messages(&result, self.type_defs)
    }

    /// The whole `if`/`match` type an arm widens to (`TypedProgram::arm_widenings`),
    /// at this instance. In `if c { x } else { none }` with `T = i64?` the
    /// whole is `i64??`; read raw it was `T?`, one layer, and `x` went in
    /// unwrapped.
    pub fn arm_widening(&self, arm: NodeId) -> Option<Type> {
        let whole = self.arm_widenings.get(&arm)?;
        match &self.node_types.instance {
            Some((inst, _)) => inst.ty(whole),
            None => Some(whole.clone()),
        }
    }

    /// The error a `try` boxes into the function's `any I`, at this instance,
    /// and what it's boxed as (`TypedProgram::erased_try_errors`).
    pub fn erased_try_error(&self, try_id: NodeId) -> Option<(Type, rask_check::BoxedAs)> {
        let erased = self.erased_try_errors.get(&try_id)?;
        let error = match &self.node_types.instance {
            Some((inst, _)) => inst.ty(&erased.error)?,
            None => erased.error.clone(),
        };
        Some((error, erased.boxed.clone()))
    }

    /// What a `try { … } catch e =>` handler binds, at this instance.
    pub fn catch_block_error(&self, catch_id: NodeId) -> Option<Type> {
        let error = self.catch_block_errors.get(&catch_id)?;
        match &self.node_types.instance {
            Some((inst, _)) => inst.ty(error),
            None => Some(error.clone()),
        }
    }

    /// The checker's type for the module const declared by `decl`. `None`
    /// without checker data, or where checking failed.
    /// The type a const declares, `None` when it declares none.
    pub fn declared_const_type(&self, decl: NodeId, c: &ConstDecl) -> Option<MirType> {
        c.ty.as_ref().and_then(|_| self.const_type(decl))
    }

    pub fn const_type(&self, decl: NodeId) -> Option<MirType> {
        let ty = self.typed?.const_types.get(&decl)?;
        (!ty.contains(&|t| matches!(t, Type::Error))).then(|| self.type_to_mir(ty))
    }

    /// The checker's signature for `f`, with the type arguments of `instance`
    /// written in. `None` for a function made after checking.
    pub fn instance_sig(&self, f: &rask_ast::decl::FnDecl, instance: Option<&rask_mono::MonoFunction>) -> Option<rask_types::FnSignature> {
        let sig = self.fn_sigs.get(&f.id)?;
        let (Some(mono), Some(typed)) = (instance.filter(|m| !m.type_args.is_empty()), self.typed) else {
            return Some(sig.clone());
        };
        let inst = rask_mono::Instance::new(&mono.type_args, &mono.projections, typed);
        let instance = |t: &Type| inst.ty(t).unwrap_or_else(|| t.clone());
        Some(rask_types::FnSignature {
            params: sig.params.iter().map(|(n, t)| (n.clone(), instance(t))).collect(),
            ret: instance(&sig.ret),
        })
    }

    /// A function's MIR return type: the declared one, else the type the checker
    /// inferred for it, else void.
    ///
    /// The last step is a real answer only for a function with no `return` value
    /// — `func f() { }`. A missing annotation on `func f() { return 41 }` used to
    /// land there too, so the signature said void while the body returned an i64
    /// and Cranelift rejected the function (#571).
    pub fn fn_ret_ty(&self, decl: NodeId, declared: Option<&TypeExpr>) -> MirType {
        if let Some(s) = declared {
            return self.resolve_type_expr(s);
        }
        match self.inferred_fn_ret.get(&decl) {
            Some(ty) => self.type_to_mir(ty),
            None => MirType::Void,
        }
    }

    /// Empty context for tests that don't need layouts or type information.
    pub fn empty_with_map(map: &'a HashMap<NodeId, Type>) -> MirContext<'a> {
        static EMPTY_FOLDED: std::sync::LazyLock<Folded> =
            std::sync::LazyLock::new(Folded::default);
        static EMPTY_PACKAGES: std::sync::LazyLock<std::collections::HashSet<String>> =
            std::sync::LazyLock::new(std::collections::HashSet::new);
        static EMPTY_TYPE_NAMES: std::sync::LazyLock<HashMap<rask_types::TypeId, String>> =
            std::sync::LazyLock::new(HashMap::new);
        static EMPTY_COERCIONS: std::sync::LazyLock<HashMap<NodeId, rask_check::BoxedAs>> =
            std::sync::LazyLock::new(HashMap::new);
        static EMPTY_ERROR_WRAPS: std::sync::LazyLock<HashMap<NodeId, rask_types::ErrorWrap>> =
            std::sync::LazyLock::new(HashMap::new);
        static EMPTY_COALESCE_SHAPE: std::sync::LazyLock<std::collections::HashSet<NodeId>> =
            std::sync::LazyLock::new(std::collections::HashSet::new);
        static EMPTY_ENSURE_CANCELS: std::sync::LazyLock<std::collections::HashMap<NodeId, Vec<NodeId>>> =
            std::sync::LazyLock::new(std::collections::HashMap::new);
        static EMPTY_ENSURE_SUBJECTS: std::sync::LazyLock<std::collections::HashMap<NodeId, String>> =
            std::sync::LazyLock::new(std::collections::HashMap::new);
        static EMPTY_LENT: std::sync::LazyLock<std::collections::HashMap<NodeId, Vec<String>>> =
            std::sync::LazyLock::new(std::collections::HashMap::new);
        static EMPTY_ESCAPING: std::sync::LazyLock<std::collections::HashSet<NodeId>> =
            std::sync::LazyLock::new(std::collections::HashSet::new);
        static EMPTY_TRY_PLACEMENT: std::sync::LazyLock<HashMap<NodeId, NodeId>> =
            std::sync::LazyLock::new(HashMap::new);
        static EMPTY_TARGETS: std::sync::LazyLock<HashMap<NodeId, rask_check::Callee>> =
            std::sync::LazyLock::new(HashMap::new);
        static EMPTY_OPERATOR_TARGETS:
            std::sync::LazyLock<HashMap<NodeId, rask_check::OperatorTarget>> =
            std::sync::LazyLock::new(HashMap::new);
        static EMPTY_TYPE_DEFS: std::sync::LazyLock<rask_check::TypeTable> =
            std::sync::LazyLock::new(Default::default);
        MirContext {
            struct_layouts: &[],
            mutate_self_fns: None,
            take_self_fns: None,
            enum_layouts: &[],
            node_types: NodeMap::of(map),
            type_names: &EMPTY_TYPE_NAMES,
            type_defs: &EMPTY_TYPE_DEFS,
            target: rask_ast::Target::LP64,
            folded: &EMPTY_FOLDED,
            package_modules: &EMPTY_PACKAGES,
            sources: None,
            interface_methods: HashMap::new(),
            interface_take_self: HashMap::new(),
            interface_coercions: &EMPTY_COERCIONS,
            interface_casts: &EMPTY_COERCIONS,
            erased_try_errors: empty::erased_try_errors(),
            catch_block_errors: empty::catch_block_errors(),
            arm_widenings: &EMPTY_ARM_WIDENINGS,
            c_fn_pointers: &EMPTY_ESCAPING,
            c_contexts: &crate::lower::EMPTY_C_CONTEXTS,
            copied_reads: &crate::lower::EMPTY_COPIED_READS,
            c_macro_calls: &crate::lower::EMPTY_C_MACRO_CALLS,
            error_wraps: &EMPTY_ERROR_WRAPS,
            fallback_keeps_shape: &EMPTY_COALESCE_SHAPE,
            err_returns: &EMPTY_COALESCE_SHAPE,
            escaping_closures: &EMPTY_ESCAPING,
            lent_captures: &EMPTY_LENT,
            field_reuses: &EMPTY_ESCAPING,
            quiet_loops: &EMPTY_ESCAPING,
            moving_reads: &EMPTY_ESCAPING,
            ensure_cancels: &EMPTY_ENSURE_CANCELS,
            ensure_subjects: &EMPTY_ENSURE_SUBJECTS,
            task_bound_closures: NodeSet::of(&EMPTY_ESCAPING),
            try_chain_placement: &EMPTY_TRY_PLACEMENT,
            map_key_fns: CallMap::of(empty::map_key_fns()),
            decode_defaults: empty::decode_defaults(),
            claim_generators: empty::claim_generators(),
            custom_decodes: empty::custom_decodes(),
            custom_encodes: empty::custom_encodes(),
            own_debugs: empty::own_debugs(),
            elem_clones: empty::elem_clones(),
            vtables: empty::vtables(),
            symbols: empty::symbols(),
            unreached_consts: empty::node_ids(),
            entry: None,
            call_targets: NodeMap::of(&EMPTY_TARGETS),
            instance_args: None,
            stand_in: false,
            comptime_inline: false,
            copy_params: Default::default(),
            type_params: &[],
            owner_bounds: &[],
            operator_targets: NodeMap::of(&EMPTY_OPERATOR_TARGETS),
            handle_releases: Default::default(),
            const_slot_types: std::cell::RefCell::new(HashMap::new()),
            inferred_fn_ret: &EMPTY_INFERRED_RET,
            fn_sigs: &EMPTY_FN_SIGS,
            typed: None,
            instances: HashMap::new(),
            next_func: std::cell::Cell::new(0),
            const_inits: std::cell::RefCell::new(HashMap::new()),
            const_init_all: std::cell::OnceCell::new(),
            signatures: std::cell::OnceCell::new(),
        }
    }

    /// A field-less **stdlib** struct is a runtime handle, not an aggregate.
    ///
    /// The stdlib is full of these: `public struct File { }`, and the same
    /// shape for `TcpConnection`, `Metadata`, `Instant`, `Random`,
    /// `ThreadPool`, and the handle types in async.rk and thread.rk. The
    /// `struct` exists so `extend` has somewhere to hang methods; the value is
    /// a file descriptor or a pointer. Typed as an aggregate, a local holding
    /// one is an *address*, so reading a handle out of a `T or E` bound the
    /// address of the result slot instead of the descriptor in it — which is
    /// how the native HTTP server accepted connections and then read from a
    /// made-up fd (#673).
    ///
    /// Stdlib only: a user's field-less struct is a real value with its own
    /// identity. `struct Bad { }` used as the error side of `i64 or Bad` is
    /// told apart from the ok side by its MIR type, and collapsing it to i64
    /// makes both branches identical.
    fn is_sequence(&self, id: rask_types::TypeId) -> bool {
        use rask_types::LangItem;
        [LangItem::Sequence, LangItem::SequenceMut].iter().any(|&l| self.type_defs.lang(l) == Some(id))
    }

    fn struct_or_handle(&self, idx: u32, sl: &StructLayout) -> MirType {
        if let Some(key) = sl.key.as_ref().filter(|k| sl.fields.is_empty() && self.type_defs.declared_by_stdlib(k.id)) {
            // `@runtime_scalar(u64)` says which integer; a stub with no
            // fields and no scalar named is a word.
            return match self.type_defs.get(key.id).and_then(|d| d.runtime_scalar()) {
                Some(scalar) => self.type_to_mir(&scalar),
                None => MirType::I64,
            };
        }
        MirType::Struct(StructLayoutId::new(idx, sl.size, sl.align))
    }

    /// The struct layout a checked type lowers to, or `None` when it lowers to
    /// anything else (a container, a handle, a scalar, an optional).
    pub fn struct_of(&self, ty: &Type) -> Option<(u32, &StructLayout)> {
        match self.type_to_mir(ty) {
            MirType::Struct(sid) => Some((sid.id, self.struct_layouts.get(sid.id as usize)?)),
            _ => None,
        }
    }

    /// `struct_of` for enums.
    pub fn enum_of(&self, ty: &Type) -> Option<(u32, &EnumLayout)> {
        match self.type_to_mir(ty) {
            MirType::Enum(eid) => Some((eid.id, self.enum_layouts.get(eid.id as usize)?)),
            _ => None,
        }
    }

    /// The MIR type of a declared struct or enum, found by the checked type's
    /// identity: its instance's layout when mono made one, else its
    /// declaration's.
    fn declared_layout_mir(&self, ty: &Type) -> Option<MirType> {
        // A runtime handle (`Vec`, `File`) is a pointer to storage the runtime
        // owns, whatever fields its stub declares: `@handle` says so.
        //
        // Workaround: a task `Handle` stays an `i64`. As a pointer, a `Handles`
        // that `detach(take self)` has taken is no longer released again by
        // its caller, and that stray release is all that frees the nodes
        // `Handles` drains with `rest = *next` (#1585).
        if let Type::Named(id) | Type::Generic { base: id, .. } = ty {
            if self.type_defs.is_handle(*id) && self.type_defs.lang(rask_types::LangItem::TaskHandle) != Some(*id) {
                return None;
            }
        }
        if let Some(i) = rask_layout::struct_index_for(ty, self.struct_layouts) {
            let sl = &self.struct_layouts[i];
            return Some(self.struct_or_handle(i as u32, sl));
        }
        let i = rask_layout::enum_index_for(ty, self.enum_layouts)?;
        let el = &self.enum_layouts[i];
        Some(MirType::Enum(EnumLayoutId::new(i as u32, el.size, el.align)))
    }

    /// AN1: the declared type of one field of a user annotation.
    ///
    /// Annotations register as nominal structs in the checker's table but never
    /// get a layout — nothing constructs one (AN3), so mono has no reason to
    /// lay it out. The table is where the declaration still is.
    pub fn annotation_field_type(&self, annotation: &str, field: &str) -> Option<MirType> {
        use rask_types::TypeDef;
        let id = match self.type_defs.lookup(annotation)? {
            rask_types::Type::Named(id) => id,
            _ => return None,
        };
        let TypeDef::Struct { fields, .. } = self.type_defs.get(id)? else {
            return None;
        };
        fields
            .iter()
            .find(|(name, _)| name == field)
            .map(|(_, ty)| self.type_to_mir(ty))
    }

    /// One payload field of an enum variant as declared, and what each of the
    /// enum's type parameters stands for in `enum_ty`. `None` when `enum_ty`
    /// isn't a user enum with that variant and field.
    fn variant_payload_decl(
        &self,
        enum_ty: Option<&Type>,
        variant: &str,
        field_index: usize,
    ) -> Option<(&'a Type, HashMap<String, Type>)> {
        let (id, args): (rask_types::TypeId, &[rask_types::GenericArg]) = match enum_ty? {
            Type::Named(id) => (*id, &[]),
            Type::Generic { base, args } => (*base, args),
            _ => return None,
        };
        let rask_types::TypeDef::Enum { type_params, variants, .. } = self.type_defs.get(id)? else {
            return None;
        };
        let bare_variant = variant.rsplit('.').next().unwrap_or(variant);
        let declared = variants.iter().find(|(n, _)| n == bare_variant)?.1.get(field_index)?;
        let params = type_params
            .iter()
            .cloned()
            .zip(args.iter().filter_map(|a| match a {
                rask_types::GenericArg::Type(t) => Some((**t).clone()),
            }))
            .collect();
        Some((declared, params))
    }

    /// The checked type of one payload field of an enum variant: the
    /// declaration's field type with `enum_ty`'s type arguments substituted in.
    pub fn variant_payload_type(&self, enum_ty: Option<&Type>, variant: &str, field_index: usize) -> Option<Type> {
        let (declared, params) = self.variant_payload_decl(enum_ty, variant, field_index)?;
        Some(rask_check::substitute_type(declared, &params))
    }

    /// The MIR type of one payload field of an enum variant, when the enum's
    /// shared layout can't say it.
    ///
    /// A generic enum's shared layout gives every type parameter one word and
    /// records a placeholder type in the slot, so the layout can't say what a
    /// payload binding actually holds. `match m { Maybe.Just(v) => … }` on a
    /// `Maybe<Wrap<i64>>` bound `v` as an integer, and the arm loaded the inner
    /// struct's 8 bytes and dereferenced them as a pointer (#871).
    ///
    /// `None` for anything the layout already gets right: a concrete payload, a
    /// non-generic enum, an enum whose instantiation isn't settled.
    pub fn variant_payload_mir(&self, enum_ty: Option<&Type>, variant: &str, field_index: usize) -> Option<MirType> {
        let (declared, params) = self.variant_payload_decl(enum_ty, variant, field_index)?;
        // Only a payload declared *as* one of the type parameters. Anything
        // concrete is already spelled out in the layout.
        let Type::UnresolvedNamed(param) = declared else { return None };
        Some(self.type_to_mir(params.get(param)?))
    }

    /// Size in bytes for a MirType, from `rask_layout`. A struct or enum carries its
    /// real byte size in its `StructLayoutId`/`EnumLayoutId`.
    pub fn mir_type_size(&self, ty: &MirType) -> u32 {
        rask_layout::size_of(ty, self.target())
    }

    /// The MIR type of a written type: the checker's resolver turns it into
    /// a checked type, and that lowers like any other. A written type with no
    /// resolution (a stub's bare type parameter) is a word.
    pub fn resolve_type_expr(&self, ty: &TypeExpr) -> MirType {
        match rask_check::resolve_type_expr(ty, self.type_defs) {
            Ok(checked) => self.type_to_mir(&checked),
            Err(_) => MirType::Ptr,
        }
    }

    /// A generic newtype at these arguments is what it wraps at them.
    /// `None` when `def` isn't a newtype.
    fn newtype_at(&self, def: Option<&rask_types::TypeDef>, args: &[rask_types::GenericArg]) -> Option<MirType> {
        let Some(rask_types::TypeDef::NominalAlias { type_params, underlying, .. }) = def else {
            return None;
        };
        let map: HashMap<String, Type> = type_params
            .iter()
            .cloned()
            .zip(args.iter().filter_map(|a| match a {
                rask_types::GenericArg::Type(t) => Some((**t).clone()),
            }))
            .collect();
        Some(self.type_to_mir(&rask_check::substitute_type(underlying, &map)))
    }

    /// A generic the checker left as a name with arguments: a stub's
    /// `Channel<i64>`. The name resolves to its declaration, and the type
    /// lowers as that declaration at these arguments.
    fn resolve_unresolved_generic(&self, name: &str, args: &[rask_types::GenericArg]) -> MirType {
        match self.type_defs.lookup(name) {
            Some(Type::Named(base)) => self.type_to_mir(&Type::Generic { base, args: args.to_vec() }),
            _ => MirType::Ptr,
        }
    }

    /// The MIR type a single type name stands for: a scalar's spelling, or
    /// the declaration the checker's table resolves it to.
    pub fn resolve_type_name(&self, name: &str) -> MirType {
        match name {
            "i8" => MirType::I8,
            "i16" => MirType::I16,
            "i32" => MirType::I32,
            "i64" => MirType::I64,
            "i128" => MirType::I128,
            "isize" => MirType::isize_ty(self.target()),
            "u8" => MirType::U8,
            "u16" => MirType::U16,
            "u32" => MirType::U32,
            "u64" => MirType::U64,
            "u128" => MirType::U128,
            "usize" => MirType::usize_ty(self.target()),
            "f32" => MirType::F32,
            "f64" => MirType::F64,
            "bool" => MirType::Bool,
            "char" => MirType::Char,
            // `bytes` is a string's value without the UTF-8 rule: same layout,
            // same refcount, same runtime (std.bytes/BY3).
            "string" | "bytes" => MirType::Buffer,
            // Bare `Error` is `any Error` written short (#1095). BI2 reserves the
            // name, so nothing else reaches here under it.
            "Error" => MirType::InterfaceObject { interface_name: "Error".to_string() },
            // A transparent alias resolves to its target (IM3), a module
            // prefix to the type it reaches (#1097). A compiler-provided
            // handle has no declaration and is a pointer.
            _ => match self.type_defs.lookup(name) {
                Some(found) if !matches!(found, Type::UnresolvedNamed(_) | Type::UnresolvedGeneric { .. }) => {
                    self.type_to_mir(&found)
                }
                _ => MirType::Ptr,
            },
        }
    }

    /// The registration a whole container of links needs, or `None`.
    ///
    /// A container filled entry by entry has each `push` record its edge. One
    /// that arrives whole doesn't: `h.list = h.list.filter(…)` builds a fresh
    /// vector, and no push ever ran over it. Registering the container's
    /// contents is idempotent — a record is one per (container, target) — so
    /// doing it at every such assignment costs nothing where the pushes already
    /// did the work.
    pub(crate) fn container_link_registration(&self, ty: &Type) -> Option<&'static str> {
        let register = match crate::ContainerKind::of(ty, self.type_defs)? {
            crate::ContainerKind::Vec => "rask_link_register_vec",
            crate::ContainerKind::Map => "rask_link_register_map",
            _ => return None,
        };
        let value = self.container_value(ty)?;
        // A key holding a link — the link itself, a tuple or struct with one
        // inside, or a vector of them — names its node as a link value does:
        // the delete drops the entry either way. The map records a key
        // vector's links itself, so a delete can't change the key (#3066).
        let key_is_link = register == "rask_link_register_map"
            && self.lang_args(ty, rask_types::LangItem::Map).and_then(|a| a.first()).is_some_and(|k| {
                let rask_types::GenericArg::Type(k) = k;
                self.type_holds_link(k, 0)
            });
        // `Vec<Link<T>?>` holds edges the same as `Vec<Link<T>>`; its `none`
        // entries are skipped by the registration. So does a `Vec<Cursor>`,
        // whose elements hold links inside them (#1804): the runtime finds
        // those through the element map.
        // Links an inner container holds are that container's to record: it
        // is a holder of its own. Asked of the outer one, the runtime would
        // read the inner handles as links (#1804 review).
        (key_is_link || self.type_holds_link_directly(value, 0)).then_some(register)
    }

    /// Whether a value of `ty` holds a link anywhere inside it: itself, a
    /// field, a tuple or array element, or a container's elements. Bounded,
    /// because a value type can reach itself through a container
    /// (`struct Tree { kids: Vec<Tree> }`).
    /// `type_holds_link`, not counting links inside a container the value holds.
    fn type_holds_link_directly(&self, ty: &Type, depth: u32) -> bool {
        if depth > 8 {
            return false;
        }
        let bare = ty.as_option().unwrap_or(ty);
        if self.is_link_type(bare) {
            return true;
        }
        if self.container_value(bare).is_some() {
            return false;
        }
        match (bare, self.type_layout(bare)) {
            (_, MirType::Struct(id)) => self
                .struct_layouts
                .get(id.id as usize)
                .is_some_and(|l| l.fields.iter().any(|f| self.type_holds_link_directly(&f.ty, depth + 1))),
            (_, MirType::Enum(id)) => self.enum_layouts.get(id.id as usize).is_some_and(|l| {
                l.variants.iter().any(|v| v.fields.iter().any(|f| self.type_holds_link_directly(&f.ty, depth + 1)))
            }),
            (Type::Tuple(elems), _) => elems.iter().any(|e| self.type_holds_link_directly(e, depth + 1)),
            (Type::Array { elem, .. }, _) => self.type_holds_link_directly(elem, depth + 1),
            // `T or E`: whichever side is live holds its links where it would alone.
            (Type::Result { ok, err }, _) => {
                self.type_holds_link_directly(ok, depth + 1) || self.type_holds_link_directly(err, depth + 1)
            }
            _ => false,
        }
    }

    pub(crate) fn type_holds_link(&self, ty: &Type, depth: u32) -> bool {
        if depth > 8 {
            return false;
        }
        let bare = ty.as_option().unwrap_or(ty);
        if self.is_link_type(bare) {
            return true;
        }
        if let Some(value) = self.container_value(bare) {
            return self.type_holds_link(value, depth + 1);
        }
        match (bare, self.type_layout(bare)) {
            (_, MirType::Struct(id)) => self
                .struct_layouts
                .get(id.id as usize)
                .is_some_and(|l| l.fields.iter().any(|f| self.type_holds_link(&f.ty, depth + 1))),
            (_, MirType::Enum(id)) => self.enum_layouts.get(id.id as usize).is_some_and(|l| {
                l.variants.iter().any(|v| v.fields.iter().any(|f| self.type_holds_link(&f.ty, depth + 1)))
            }),
            (Type::Tuple(elems), _) => elems.iter().any(|e| self.type_holds_link(e, depth + 1)),
            (Type::Array { elem, .. }, _) => self.type_holds_link(elem, depth + 1),
            // `T or E`: whichever side is live holds its links where it would alone.
            (Type::Result { ok, err }, _) => {
                self.type_holds_link(ok, depth + 1) || self.type_holds_link(err, depth + 1)
            }
            _ => false,
        }
    }

    /// Whether a value of `ty` holds a link behind a tag: in the payload of a
    /// tagged `T?`, or in an enum variant's fields (#1801). Those are live only
    /// while their variant is, so they are recorded per store
    /// (`rask_link_guarded`) rather than once, by a descriptor of fixed slots.
    pub(crate) fn mir_has_guarded_link(&self, ty: &MirType) -> bool {
        self.mir_guarded(ty, 0)
    }

    fn mir_guarded(&self, ty: &MirType, depth: u32) -> bool {
        if depth > 8 {
            return false;
        }
        match ty {
            MirType::Struct(id) => self.struct_layouts.get(id.id as usize).is_some_and(|l| {
                l.fields.iter().any(|f| self.type_has_guarded_link(&f.ty, depth + 1))
            }),
            MirType::Enum(id) => self.enum_layouts.get(id.id as usize).is_some_and(|l| {
                l.variants.iter().any(|v| v.fields.iter().any(|f| self.type_holds_link(&f.ty, depth + 1)))
            }),
            MirType::Option(inner) if !inner.is_niche_payload() => self.mir_holds_link(inner, depth + 1),
            MirType::Result { ok, err } => {
                self.mir_holds_link(ok, depth + 1) || self.mir_holds_link(err, depth + 1)
            }
            MirType::Tuple(parts) => parts.iter().any(|p| self.mir_guarded(p, depth + 1)),
            MirType::Array { elem, .. } => self.mir_guarded(elem, depth + 1),
            _ => false,
        }
    }

    /// Whether everything a value of `ty` owns is counted: strings and plain
    /// words, with no container, block, closure or box anywhere inside. A copy
    /// of such a value takes a reference to each string and is as good as the
    /// original, so it can be lent and kept freely. One that owns a container
    /// can't be copied that way, and is handed over or not at all.
    ///
    /// Anything it can't settle within the depth bound counts as owning one.
    pub(crate) fn mir_owns_only_counted(&self, ty: &MirType, depth: u32) -> bool {
        if depth > 8 {
            return false;
        }
        match ty {
            MirType::Container(_)
            | MirType::Heap(_)
            | MirType::FuncPtr(_)
            | MirType::InterfaceObject { .. }
            | MirType::Union(_) => false,
            MirType::Option(inner) => self.mir_owns_only_counted(inner, depth + 1),
            MirType::Result { ok, err } => {
                self.mir_owns_only_counted(ok, depth + 1) && self.mir_owns_only_counted(err, depth + 1)
            }
            MirType::Tuple(parts) => parts.iter().all(|p| self.mir_owns_only_counted(p, depth + 1)),
            MirType::Array { elem, .. } => self.mir_owns_only_counted(elem, depth + 1),
            MirType::Struct(id) => self.struct_layouts.get(id.id as usize).is_some_and(|l| {
                l.fields.iter().all(|f| self.mir_owns_only_counted(&self.type_to_mir(&f.ty), depth + 1))
            }),
            MirType::Enum(id) => self.enum_layouts.get(id.id as usize).is_some_and(|l| {
                l.variants.iter().all(|v| {
                    v.fields.iter().all(|f| self.mir_owns_only_counted(&self.type_to_mir(&f.ty), depth + 1))
                })
            }),
            _ => true,
        }
    }

    pub(crate) fn mir_holds_link(&self, ty: &MirType, depth: u32) -> bool {
        if depth > 8 {
            return false;
        }
        match ty {
            MirType::Link(_) => true,
            MirType::Option(inner) => self.mir_holds_link(inner, depth + 1),
            MirType::Struct(id) => self.struct_layouts.get(id.id as usize).is_some_and(|l| {
                l.fields.iter().any(|f| self.type_holds_link(&f.ty, depth + 1))
            }),
            MirType::Enum(id) => self.enum_layouts.get(id.id as usize).is_some_and(|l| {
                l.variants.iter().any(|v| v.fields.iter().any(|f| self.type_holds_link(&f.ty, depth + 1)))
            }),
            MirType::Tuple(parts) => parts.iter().any(|p| self.mir_holds_link(p, depth + 1)),
            MirType::Array { elem, .. } => self.mir_holds_link(elem, depth + 1),
            _ => false,
        }
    }

    fn type_has_guarded_link(&self, ty: &Type, depth: u32) -> bool {
        if depth > 8 {
            return false;
        }
        if let Some(inner) = ty.as_option() {
            // A niche `Link<T>?` is a plain slot; any other optional's payload
            // is behind its tag.
            return !self.is_link_type(inner) && self.type_holds_link(inner, depth + 1);
        }
        match (ty, self.type_layout(ty)) {
            (_, MirType::Struct(id)) => self.struct_layouts.get(id.id as usize).is_some_and(|l| {
                l.fields.iter().any(|f| self.type_has_guarded_link(&f.ty, depth + 1))
            }),
            (_, MirType::Enum(id)) => self.enum_layouts.get(id.id as usize).is_some_and(|l| {
                l.variants.iter().any(|v| v.fields.iter().any(|f| self.type_holds_link(&f.ty, depth + 1)))
            }),
            (Type::Tuple(elems), _) => elems.iter().any(|e| self.type_has_guarded_link(e, depth + 1)),
            (Type::Array { elem, .. }, _) => self.type_has_guarded_link(elem, depth + 1),
            // A `T or E` payload is behind its tag, like an optional's.
            (Type::Result { ok, err }, _) => {
                self.type_holds_link(ok, depth + 1) || self.type_holds_link(err, depth + 1)
            }
            _ => false,
        }
    }

    /// The counterpart: what to call on the container a place *held*, when that
    /// place is about to hold a different one.
    ///
    /// A container's records name it by address and live on the targets, which
    /// have no way to hear that nobody holds the container any more. So
    /// `old.children = old.children.filter(…)` left records for the vector it
    /// replaced, and a later delete of one of those targets walked a record for
    /// storage the program had finished with (#983).
    pub(crate) fn container_link_forget(&self, ty: &Type) -> Option<&'static str> {
        match self.container_link_registration(ty)? {
            "rask_link_register_vec" => Some("rask_link_forget_vec"),
            "rask_link_register_map" => Some("rask_link_forget_map"),
            _ => None,
        }
    }

    /// Is this an aggregate holding an edge anywhere inside it — a `Link<T>` or
    /// a `Vec`/`Map` of them, at any depth of inline nesting? Asked to decide
    /// whether registering a freshly stored value is worth emitting.
    ///
    /// A bare link is not an aggregate: a local or parameter holding one is a
    /// root, which the checker keeps from outliving its node (mem.racks/RK5),
    /// and the rack never records it.
    pub(crate) fn struct_carries_links(&self, ty: &MirType) -> bool {
        matches!(ty, MirType::Struct(_) | MirType::Tuple(_) | MirType::Array { .. })
            && !crate::types::link_slots_by(ty, &|id| self.struct_link_slots(id as usize), self.target()).is_empty()
    }

    /// Where struct layout `id` holds edges, offsets from its start
    /// (`crate::link_slots`).
    ///
    /// Walked over the checker's types rather than the MIR ones: a
    /// `Vec<Link<T>>` field and a `Vec<i64>` field are the same
    /// `MirType::Container`, and only the element type says which one the rack
    /// has to hear about.
    pub(crate) fn struct_link_slots(&self, id: usize) -> Vec<crate::LinkSlot> {
        let mut out = Vec::new();
        if let Some(layout) = self.struct_layouts.get(id) {
            for f in &layout.fields {
                self.type_link_slots(&f.ty, f.offset, 0, &mut out);
            }
        }
        out
    }

    fn type_link_slots(&self, ty: &Type, base: u32, depth: u32, out: &mut Vec<crate::LinkSlot>) {
        // A type that reaches itself does so through a pointer, which this walk
        // doesn't follow; the bound only keeps a pathological nesting finite.
        if depth > 16 {
            return;
        }
        let bare = ty.as_option().unwrap_or(ty);
        if self.is_link_type(bare) {
            out.push(crate::LinkSlot {
                kind: rask_mono::runtime_abi::RASK_RACK_FIELD_LINK as i32,
                offset: base,
            });
            return;
        }
        if let Some(reg) = self.container_link_registration(bare) {
            let kind = match reg {
                "rask_link_register_vec" => rask_mono::runtime_abi::RASK_RACK_FIELD_VEC,
                _ => rask_mono::runtime_abi::RASK_RACK_FIELD_MAP,
            };
            out.push(crate::LinkSlot { kind: kind as i32, offset: base });
            return;
        }
        // Only the value itself from here on: a tagged `T?` holding a struct
        // with a link is variant-dependent, like an enum payload.
        match (ty, self.type_layout(ty)) {
            (_, MirType::Struct(id)) => {
                if let Some(layout) = self.struct_layouts.get(id.id as usize) {
                    for f in &layout.fields {
                        self.type_link_slots(&f.ty, base + f.offset, depth + 1, out);
                    }
                }
            }
            (Type::Tuple(elems), MirType::Tuple(parts)) => {
                for (elem, at) in elems.iter().zip(rask_layout::tuple_offsets(&parts, self.target())) {
                    self.type_link_slots(elem, base + at, depth + 1, out);
                }
            }
            (Type::Array { elem, .. }, MirType::Array { elem: melem, len }) => {
                for i in 0..len {
                    self.type_link_slots(elem, base + i * rask_layout::size_of(&*melem, self.target()), depth + 1, out);
                }
            }
            _ => {}
        }
    }

    /// Is this the stdlib's `Link<T>`? Asked by declaration: a program's own
    /// `struct Link<T>` is an ordinary struct, with no niche.
    pub(crate) fn is_link_type(&self, ty: &Type) -> bool {
        self.type_defs.is_lang(ty, rask_types::LangItem::Link)
    }

    /// The lang item `ty` is an instance of: `Vec` for a `Vec<i64>`. By
    /// declaration, so a program's own `struct Rack` answers `None`.
    pub(crate) fn lang_of(&self, ty: &Type) -> Option<rask_types::LangItem> {
        self.type_defs.lang_of(ty)
    }

    /// The lang item the receiver of method call `node` is, as the checker
    /// recorded it: the one thing that tells `v.modify(i, f)` on a `Vec` from
    /// `m.modify(k, f)` on a `Map`.
    pub(crate) fn receiver_lang(&self, node: NodeId) -> Option<rask_types::LangItem> {
        match &*self.call_targets.get(&node)? {
            rask_check::Callee::Method { recv, .. } => self.lang_of(recv),
            rask_check::Callee::Free(_) => None,
        }
    }

    /// The type arguments of an instance of `item`, or `None` when `ty` isn't
    /// one.
    pub(crate) fn lang_args<'t>(&self, ty: &'t Type, item: rask_types::LangItem) -> Option<&'t [rask_types::GenericArg]> {
        self.type_defs.lang_args(ty, item)
    }

    /// The `T` of a `Vec<T>` or the `V` of a `Map<K, V>`: the value a
    /// container holds, for questions about what lives inside it.
    fn container_value<'t>(&self, ty: &'t Type) -> Option<&'t Type> {
        let args = self
            .lang_args(ty, rask_types::LangItem::Vec)
            .or_else(|| self.lang_args(ty, rask_types::LangItem::Map))?;
        args.iter().rev().find_map(|a| match a {
            rask_types::GenericArg::Type(t) => Some(&**t),
        })
    }

    /// `Link<T>` — the node's address, carrying `T`'s layout so a field access
    /// through it is the same base+offset projection an aggregate local gets.
    /// Falls back to a bare pointer when `T` has no layout to attach (a generic
    /// body, or a node type nothing instantiated).
    fn link_mir_type(&self, arg: Option<&rask_types::GenericArg>) -> MirType {
        let node = match arg {
            Some(rask_types::GenericArg::Type(t)) => self.type_to_mir(t),
            _ => return MirType::Ptr,
        };
        match node {
            MirType::Struct(sid) => MirType::Link(sid),
            _ => MirType::Ptr,
        }
    }

    /// The word that means `none` for a niche option: a raw pointer's or a
    /// stdlib link's.
    pub(crate) fn niche_option_sentinel(&self, ty: &Type) -> Option<i64> {
        let inner = ty.as_option()?;
        if let Type::RawPtr(_) = inner {
            return Some(rask_types::abi::RAW_PTR_NONE_SENTINEL);
        }
        self.is_link_type(inner).then_some(LINK_NONE_SENTINEL)
    }

    /// The MIR type of a niche option, keeping *which* niche it is.
    ///
    /// `Handle<T>?` and `Link<T>?` are the same shape with different `none`
    /// words. Collapsing both to `Option(Handle)` — which is what a struct
    /// field's type used to do — put the handle's all-ones `none` into a link
    /// field, and the rack then tried to register an edge from address -1.
    pub(crate) fn niche_option_mir_type(&self, ty: &Type) -> Option<MirType> {
        let inner = ty.as_option()?;
        if let Type::RawPtr(_) = inner {
            return Some(MirType::Option(Box::new(MirType::RawPtr)));
        }
        let args = self.lang_args(inner, rask_types::LangItem::Link)?;
        Some(MirType::Option(Box::new(self.link_mir_type(args.first()))))
    }

    /// Every layout's field types as MIR types, for codegen's walks over a
    /// struct's or a variant's fields.
    ///
    /// An instance layout's type-parameter field carries the substituted type,
    /// so it converts like any other field. A shared layout's still names the
    /// parameter, which resolves to no layout and comes out a bare word that
    /// owns nothing.
    pub fn field_types(&self) -> crate::FieldTypes {
        let field = |f: &rask_layout::FieldLayout| self.type_to_mir(&f.ty);
        crate::FieldTypes {
            target: self.target(),
            structs: self
                .struct_layouts
                .iter()
                .map(|l| l.fields.iter().map(field).collect())
                .collect(),
            variants: self
                .enum_layouts
                .iter()
                .map(|l| l.variants.iter().map(|v| v.fields.iter().map(field).collect()).collect())
                .collect(),
            struct_links: (0..self.struct_layouts.len()).map(|id| self.struct_link_slots(id)).collect(),
            struct_racks: (0..self.struct_layouts.len()).map(|id| self.struct_rack_ranges(id, 0, 0)).collect(),
            struct_offsets: self.struct_layouts.iter().map(|l| l.fields.iter().map(|f| f.offset).collect()).collect(),
        }
    }

    /// Where struct layout `id` holds racks, as byte ranges from `base`,
    /// a `Vec<Rack<T>>` field's included: the checker's types say so where
    /// the MIR ones can't.
    fn struct_rack_ranges(&self, id: usize, base: u32, depth: u32) -> Vec<(u32, u32)> {
        let mut out = Vec::new();
        let Some(layout) = self.struct_layouts.get(id) else { return out };
        for f in layout.fields.iter().filter(|f| self.type_defs.holds_rack(&f.ty)) {
            match self.type_layout(&f.ty) {
                MirType::Struct(inner) if depth < 16 => out.extend(self.struct_rack_ranges(inner.id as usize, base + f.offset, depth + 1)),
                _ => out.push((base + f.offset, f.size)),
            }
        }
        out
    }

    /// Which struct and enum layouts copy, by the checker's rule
    /// (mem.value/VS5): a layout copies when the type it lays out does, at
    /// its type arguments. A generic declaration's shared layout still names
    /// its parameters and doesn't copy, unless it is an enum that carries no
    /// data; neither does a layout with no type behind it.
    pub fn copy_layouts(&self, fields: &crate::FieldTypes) -> crate::CopyLayouts {
        let copies = |key: &Option<rask_layout::LayoutKey>| {
            let Some(key) = key else { return false };
            let params = match self.type_defs.get(key.id) {
                Some(rask_types::TypeDef::Struct { type_params, .. })
                | Some(rask_types::TypeDef::Enum { type_params, .. }) => type_params.len(),
                _ => return false,
            };
            if key.args.len() != params {
                return false;
            }
            let ty = if key.args.is_empty() {
                Type::Named(key.id)
            } else {
                Type::Generic {
                    base: key.id,
                    args: key.args.iter().map(|t| rask_types::GenericArg::Type(Box::new(t.clone()))).collect(),
                }
            };
            self.type_defs.is_copy(&ty)
        };
        let mut layouts = crate::CopyLayouts::for_target(fields.target);
        for (id, l) in self.struct_layouts.iter().enumerate() {
            if copies(&l.key) {
                layouts.structs.insert(id as u32);
            }
        }
        for (id, l) in self.enum_layouts.iter().enumerate() {
            if copies(&l.key) || l.variants.iter().all(|v| v.fields.is_empty()) {
                layouts.enums.insert(id as u32);
            }
        }
        layouts
    }

    /// The MIR type of a checked type.
    ///
    /// A container is `Container(kind)` wherever it sits, so what frees it is
    /// in the type itself; everything else is the layout `type_layout` finds.
    pub fn type_to_mir(&self, ty: &Type) -> MirType {
        let mir = self.type_layout(ty);
        if mir != MirType::Ptr {
            return mir;
        }
        if let Some(kind) = crate::ContainerKind::of(ty, self.type_defs) {
            if kind == crate::ContainerKind::Rack(None) {
                let node = match self.lang_args(ty, rask_types::LangItem::Rack).and_then(|a| a.first()) {
                    Some(rask_types::GenericArg::Type(t)) => match self.type_to_mir(t) {
                        MirType::Struct(sid) => Some(sid),
                        _ => None,
                    },
                    _ => None,
                };
                return MirType::Container(crate::ContainerKind::Rack(node));
            }
            return MirType::Container(kind);
        }
        // A handle that frees itself: by its declaration's release, or, for a
        // `Shared` box, its strategy's. It is what an aggregate or a container
        // holding one gives back when it goes (#1859).
        match ty {
            Type::Named(_) | Type::Generic { .. } | Type::UnresolvedGeneric { .. } | Type::UnresolvedNamed(_) => {
                rask_mono::drop_names::container_free_for(ty, self.type_names, &self.handle_releases)
                    .and_then(crate::ContainerKind::handle)
                    .map_or(mir, MirType::Container)
            }
            _ => mir,
        }
    }

    fn type_layout(&self, ty: &Type) -> MirType {
        match ty {
            Type::Unit | Type::None => MirType::Void,
            Type::Bool => MirType::Bool,
            Type::I8 => MirType::I8,
            Type::I16 => MirType::I16,
            Type::I32 => MirType::I32,
            Type::I64 => MirType::I64,
            Type::I128 => MirType::I128,
            Type::U8 => MirType::U8,
            Type::U16 => MirType::U16,
            Type::U32 => MirType::U32,
            Type::U64 => MirType::U64,
            Type::U128 => MirType::U128,
            // Where `usize` and `isize` get a width: the target's pointer.
            Type::Usize => MirType::usize_ty(self.target()),
            Type::Isize => MirType::isize_ty(self.target()),
            Type::F32 => MirType::F32,
            Type::F64 => MirType::F64,
            Type::Char => MirType::Char,
            Type::String | Type::Bytes => MirType::Buffer,
            Type::Never => MirType::Void,
            Type::Len(_) => unreachable!("a length is a type argument, never a value's type"),
            Type::InterfaceObject { interface_name, decl, .. } => MirType::InterfaceObject {
                interface_name: self.type_defs.interface_symbol(interface_name, *decl),
            },
            // Named types — look up in struct/enum layouts by name
            Type::UnresolvedNamed(name) => self.resolve_type_name(name),
            // `Heap<T>` structurally, not through the rendered name: an inner
            // type the checker has resolved is a `Named(TypeId)`, which renders
            // as an id and leaves `resolve_type_str` nothing to look up. A
            // `Shared<Heap<Pt>, Local>` came out as `heap<ptr>` and the read
            // through it segfaulted.
            Type::Heap(inner) => MirType::Heap(Box::new(self.type_to_mir(inner))),
            // Link<T> → the node's address; Rack<T> → the rack's.
            Type::Generic { args, .. } if self.is_link_type(ty) => {
                self.link_mir_type(args.first())
            }
            Type::Generic { .. } if self.type_defs.is_lang(ty, rask_types::LangItem::Rack) => {
                MirType::Ptr
            }
            // A sequence is the closure that drives it (SEQ36). As an empty
            // stdlib struct it lowered to a word, so a `map` carrying a
            // `walk()` read its capture as a copied number and kept nothing
            // the `walk()` pointed at alive.
            Type::Named(id) | Type::Generic { base: id, .. } if self.is_sequence(*id) => {
                MirType::FuncPtr(crate::types::SignatureId(0))
            }
            // A declared type is found by its identity. A newtype has no
            // layout of its own: it is what it wraps.
            Type::Named(id) => {
                if let Some(rask_types::TypeDef::NominalAlias { underlying, .. }) = self.type_defs.get(*id) {
                    return self.type_to_mir(underlying);
                }
                self.declared_layout_mir(ty).unwrap_or(MirType::Ptr)
            }
            Type::Generic { base, args } => {
                // A generic newtype is whatever it wraps at these arguments:
                // `Saturating<u8>` is a `u8`. Read by name, it was the bare
                // `T`, a pointer, and the arithmetic ran a word wide.
                if let Some(wrapped) = self.newtype_at(self.type_defs.get(*base), args) {
                    return wrapped;
                }
                self.declared_layout_mir(ty).unwrap_or(MirType::Ptr)
            }
            Type::UnresolvedGeneric { name, args } => self.resolve_unresolved_generic(name, args),
            Type::RawPtr(_) => MirType::RawPtr,
            // type.arrays/AR3: the first element's address and the count. The
            // elements belong to someone else, so neither part releases
            // anything.
            Type::ArrayView(_) => MirType::array_view(self.target()),
            // A closure is a pointer to its block, and saying so in the type is
            // what lets a carrier holding one give it back. `MirType::Ptr` is
            // every other pointer as well, so a tuple element or an optional's
            // payload spelled that way carried no way to tell a closure from an
            // address — and nothing freed it (#1253). It is also what makes
            // `func(…) -> …?` a niche: a present closure is never null.
            Type::Fn { .. } => MirType::FuncPtr(crate::types::SignatureId(0)),
            // Tuple → struct-like layout with positional fields. A container
            // part keeps its kind, as a wrapper's payload does: the release
            // walk has no other way to tell `(Vec<i64>, i64)`'s vector from a
            // plain word (#1395).
            Type::Tuple(fields) => {
                MirType::Tuple(fields.iter().map(|t| self.type_to_mir(t)).collect())
            }
            // Array → real array with element type and length. A container
            // element keeps its kind, the same as a tuple part (#1403).
            Type::Array { elem, len } => MirType::Array {
                elem: Box::new(self.type_to_mir(elem)),
                len: len.known().expect("an instance has a number for every array length") as u32,
            },
            // Option (T or none): niche-optimized handle, or a tagged union.
            //
            // A handle keeps the collapsed spelling — `type_to_mir` gives bare
            // `Handle` where `resolve_type_str` gives `Option(Handle)`, and
            // everything downstream accepts either. A *link* does not: it used
            // to collapse the same way, and then `Vec<Link<T>?>.get()` collapsed
            // twice and lost the outer option's tag (#959). `Option(Link)` is a
            // niche by `MirType::is_niche_payload`, which is what the checks
            // ask, so the spelling costs nothing.
            Type::Result { ok: inner, err } if **err == Type::None => {
                MirType::Option(Box::new(self.type_to_mir(inner)))
            }
            // Result<T, E> → tagged union (tag + max(T, E) payload)
            Type::Result { ok, err } => MirType::Result {
                ok: Box::new(self.type_to_mir(ok)),
                err: Box::new(self.type_to_mir(err)),
            },
            // A union's members in canonical order: MIR names the member that
            // is present by its position, so every frame has to agree on the
            // order however the checker's type was built. A substitution
            // (`Mm | T` at `T = Aa`) keeps the written order, which isn't
            // the order `Aa | Mm` has elsewhere.
            Type::Union(_) => match self.canonical_union(ty) {
                Type::Union(members) => MirType::Union(members.iter().map(|t| self.type_to_mir(t)).collect()),
                one => self.type_to_mir(&one),
            },
            // SIMD vector → MirType::SimdVector
            Type::SimdVector { elem, lanes } => MirType::SimdVector {
                elem: Box::new(self.type_to_mir(elem)),
                lanes: lanes.known().expect("an instance has a number for every lane count") as u32,
            },
            // Should not reach MIR lowering
            Type::Var(_) | Type::Error => MirType::Ptr,
            // AT6: a projection resolves during type checking; one reaching
            // MIR named a conformance that doesn't exist and was already
            // reported.
            Type::Assoc { .. } => MirType::Ptr,
        }
    }

    /// `ty`, a union, with its members sorted and deduplicated the way the
    /// checker builds one (`Type::union_named`, by declared name).
    pub(crate) fn canonical_union(&self, ty: &Type) -> Type {
        let Type::Union(members) = ty else { return ty.clone() };
        Type::union_named(members.clone(), |id| self.type_names.get(&id).cloned())
    }

    /// The MIR type for an expression node — `None` when the checker's answer
    /// can't be one.
    ///
    /// This is the only place a checker type becomes a layout, which makes it
    /// the only place that can invent a width. Two answers can't be layouts: a
    /// type still holding an inference variable nobody solved, and one still
    /// naming a type parameter the substitution missed. Both convert to a
    /// plausible 8-byte scalar — `Ptr` for a bare variable, `i64` through a
    /// stub's spelling of one — and nothing downstream can tell either from a
    /// real answer.
    ///
    /// That's why call sites around this crate grew
    /// `.filter(|t| !matches!(t, MirType::Ptr))`: each was reaching for this
    /// check and catching one half of it. The guard belongs here, where no call
    /// site can miss it, and `None` then means one thing — the checker has no
    /// answer. Absence every consumer already handles; a wrong width none of
    /// them can (#1020).
    ///
    /// `lookup_raw_type` deliberately hands both over: reading the *head* of a
    /// type is fine with an open argument. `Handle<?>` is still a
    /// `Handle`, which is how the ownership checker knows a handle was
    /// dropped.
    pub fn lookup_node_type(&self, node_id: NodeId) -> Option<MirType> {
        let found = self.node_types.get(&node_id);
        crate::fallback::record_lookup(found.as_deref());
        let ty = found?;
        // A guess at a parameter's layout would be wrong code, except in a
        // stand-in: nothing compiles it, and its own parameters are the types
        // its locals have.
        if crate::fallback::type_is_open(&ty) || (self.mentions_own_type_param(&ty) && !self.stand_in) {
            return None;
        }
        Some(self.type_to_mir(&ty))
    }

    /// Look up the raw Type for an expression node (preserves generic info).
    /// Whether a value of `ty`, a type as the generic body declares it, is
    /// known to move. A type parameter is `Unknown` unless bounded: an
    /// instance's concrete type doesn't decide what the body may do.
    pub fn declared_verdict(&self, ty: &Type) -> rask_check::CopyVerdict {
        let bindings = self.instance_args.map(|(b, _)| b).unwrap_or(&[]);
        self.type_defs.copy_verdict_with(ty, &|n| bindings.iter().any(|b| b.param == n), &|n| self.copy_params.contains(n))
    }

    /// Whether `name` is one of the type parameters of the function being
    /// lowered, its owner's included: one its instance binds, or one it
    /// declares. Read from the declarations, never the spelling, so `Output`
    /// in `map_all<Item, Output>` counts as surely as `T` (#1566).
    /// An instance binds only the header words resolve ruled parameters, so
    /// `extend Sequence<StringSlice>` binds nothing for `StringSlice`.
    pub(crate) fn is_own_type_param(&self, name: &str) -> bool {
        self.instance_args.is_some_and(|(bindings, _)| bindings.iter().any(|b| b.param == name))
            || self.type_params.iter().chain(self.owner_bounds).any(|p| p.name == name)
    }

    /// Whether `ty` is one of this function's own type parameters.
    fn is_own_type_param_type(&self, ty: &Type) -> bool {
        matches!(ty, Type::UnresolvedNamed(name) | Type::UnresolvedGeneric { name, .. } if self.is_own_type_param(name))
    }

    /// Whether `ty` still mentions one of this function's own type
    /// parameters. A concrete instance must not: mono substitutes every record
    /// it copies, so one that survives means a substitution went missing, and
    /// a guessed layout for it reads back as a plausible 8-byte scalar. That is
    /// how a `string` element ended up in an 8-byte slot with no refcount on it
    /// (#1020).
    fn mentions_own_type_param(&self, ty: &Type) -> bool {
        ty.contains(&|t| matches!(t,
            Type::UnresolvedNamed(name) | Type::UnresolvedGeneric { name, .. } if self.is_own_type_param(name)))
    }

    /// A `take` parameter of a copyable aggregate arrives as the address of
    /// the caller's value, which the caller still owns: it gave a copy. The
    /// callee writes to a frame-own copy, or `p.x = 50` lands in the
    /// caller's `b` (#1757). Functions and closures both ask this.
    pub fn take_gets_own_copy(&self, mir: &MirType, checked: Option<&Type>) -> bool {
        matches!(
            mir,
            MirType::Struct(_) | MirType::Enum(_) | MirType::Tuple(_) | MirType::Array { .. }
                | MirType::Option(_) | MirType::Result { .. } | MirType::Union(_)
        ) && checked.is_some_and(|t| self.is_copy(t))
    }

    /// Copied rather than moved (mem.value/VS1). In a stand-in a type
    /// parameter moves unless bounded by `Copy` (type.generics/G1a).
    pub fn is_copy(&self, ty: &Type) -> bool {
        if self.stand_in {
            self.type_defs.is_copy_with(ty, &|n| self.is_own_type_param(n), &|n| self.copy_params.contains(n))
        } else {
            self.type_defs.is_copy(ty)
        }
    }

    /// Whether a parameter declared as `ty` can be cloned whatever the
    /// caller binds: every type parameter it mentions is bounded Cloneable
    /// or Copy. `Box<T>` with a bare `T` isn't, though its shape alone
    /// passes, and a caller's `Box<Conn>` would then be closed twice.
    pub fn declared_cloneable(&self, ty: &Type) -> bool {
        let bounded = |n: &str| self.copy_params.contains(n) || self.param_bounded_by(n, "Cloneable");
        let open = ty.contains(&|t| {
            matches!(t, Type::UnresolvedNamed(n) | Type::UnresolvedGeneric { name: n, .. }
                if self.is_own_type_param(n) && !bounded(n))
        });
        match ty {
            _ if open => false,
            Type::UnresolvedNamed(n) if self.is_own_type_param(n) => true,
            _ => rask_check::implements_interface(self.type_defs, ty, "Cloneable"),
        }
    }

    /// Whether a value of `ty` can be cloned. In a stand-in a type parameter
    /// can when a bound says so: `Cloneable`, or one that makes it Copy (all
    /// Copy types are Cloneable, mem.value).
    ///
    /// Inside a tuple, optional or generic the parameter counts the same:
    /// whether `(T, i64)` or `T?` is Cloneable turns only on whether `T` is,
    /// so each bounded parameter is asked about as `i64`, a type its bound
    /// admits. Judging only a bare `T` by its bound refused `T?` with `T:
    /// Cloneable` (#2600).
    pub fn cloneable(&self, ty: &Type) -> bool {
        let bounded = |n: &str| self.copy_params.contains(n) || self.param_bounded_by(n, "Cloneable");
        match ty {
            Type::UnresolvedNamed(n) if self.stand_in && self.is_own_type_param(n) => bounded(n),
            _ if self.stand_in => {
                let params = std::cell::RefCell::new(HashMap::new());
                ty.contains(&|t| {
                    if let Type::UnresolvedNamed(n) = t {
                        if self.is_own_type_param(n) && bounded(n) {
                            params.borrow_mut().insert(n.clone(), Type::I64);
                        }
                    }
                    false
                });
                let as_admitted = rask_check::substitute_type(ty, &params.into_inner());
                rask_check::implements_interface(self.type_defs, &as_admitted, "Cloneable")
            }
            _ => rask_check::implements_interface(self.type_defs, ty, "Cloneable"),
        }
    }

    /// Which part of the Copy rule makes `ty` move, as `is_copy` sees it.
    pub fn move_cause_of(&self, ty: &Type) -> rask_check::MoveCause {
        if self.stand_in {
            self.type_defs.move_cause(ty, &|n| self.is_own_type_param(n), &|n| self.copy_params.contains(n))
        } else {
            self.type_defs.move_cause(ty, &rask_layout::no_params, &|_| false)
        }
    }

    /// The type the checker recorded for `node_id` in the generic body,
    /// before the instance's arguments go in, moves whatever they are. An
    /// unbounded `T` is the stand-in's to judge, where it moves
    /// (type.generics/G1a); an instance leaves it alone.
    pub fn declared_moves(&self, node_id: NodeId) -> bool {
        self.node_types.global.get(&node_id).is_some_and(|t| match self.declared_verdict(t) {
            rask_check::CopyVerdict::Move => true,
            rask_check::CopyVerdict::Unknown => self.stand_in,
            rask_check::CopyVerdict::Copy => false,
        })
    }

    /// This copy of a generic body moves the value the generic body as
    /// written copies at `node_id`: a `Pair<T>` read at `T = i128`. What goes
    /// wrong with it is the call's doing (type.generics/G1b).
    pub fn moves_by_instance(&self, node_id: NodeId) -> bool {
        self.instance_args.is_some()
            && self.node_types.global.get(&node_id).is_some_and(|d| self.declared_verdict(d) == rask_check::CopyVerdict::Copy)
    }

    /// What the resolver bound the name written at `node` to.
    pub fn symbol_at(&self, node: NodeId) -> Option<&'a rask_resolve::Symbol> {
        let typed = self.typed?;
        typed.symbols.get(*typed.resolutions.get(&node)?)
    }

    /// See `const_key`.
    pub fn const_key(&self, decl: &Decl, c: &ConstDecl) -> String {
        match self.typed {
            Some(typed) => const_key(&typed.link_symbols, decl, c),
            None => c.name.clone(),
        }
    }

    /// The key of the dependency const the name at `node` resolved to. `None`
    /// for anything else, whose key is the name as written.
    pub fn const_key_at(&self, node: NodeId) -> Option<&'a str> {
        let rask_resolve::SymbolKind::Constant { decl: Some(decl) } = self.symbol_at(node)?.kind else {
            return None;
        };
        self.typed?.link_symbols.get(&decl).map(String::as_str)
    }

    /// The name a value read at `node` is held under: a module const's key
    /// (`const_key_at`), else the name as written. `None` when the name
    /// resolved to something that isn't a value, such as a function: module
    /// consts sit in every function's locals by key, and a dependency's own
    /// `helper()` must not read the program's `const helper`.
    ///
    /// A resolution counts only for the name it resolved: lowering parks an
    /// assert operand such as `maybe(1)` in a local it names itself, read
    /// through the call's node id so the checker's type still applies
    /// (`bind_assert_operand`).
    pub fn value_key<'s>(&'s self, node: NodeId, written: &'s str) -> Option<&'s str> {
        use rask_resolve::SymbolKind as K;
        match self.symbol_at(node) {
            Some(s) if matches!(s.kind, K::Constant { .. }) => Some(self.const_key_at(node).unwrap_or(written)),
            Some(s) if !matches!(s.kind, K::Variable { .. } | K::Parameter { .. }) && s.name == written => None,
            _ => Some(written),
        }
    }

    /// The name at `node` is a module: `io` in `io.IoError`, `lib` for a package.
    pub fn names_a_module(&self, node: NodeId) -> bool {
        use rask_resolve::SymbolKind as K;
        matches!(self.symbol_at(node).map(|s| &s.kind), Some(K::BuiltinModule { .. } | K::ExternalPackage { .. }))
    }

    /// The name at `node` is a stdlib module: `fs` in `fs.exists(p)`.
    pub fn names_a_stdlib_module(&self, node: NodeId) -> bool {
        matches!(self.symbol_at(node).map(|s| &s.kind), Some(rask_resolve::SymbolKind::BuiltinModule { .. }))
    }

    /// The name at `node` is a type: `Point`, `Vec`, or `io.IoError` as a whole.
    pub fn names_a_type(&self, node: NodeId) -> bool {
        use rask_resolve::SymbolKind as K;
        matches!(
            self.symbol_at(node).map(|s| &s.kind),
            Some(K::Struct { .. } | K::Enum { .. } | K::BuiltinType { .. } | K::TypeAlias { .. } | K::Interface { .. })
        )
    }

    /// The variant names of the enum the name at `node` is bound to.
    pub fn enum_variants_at(&self, node: NodeId) -> Option<impl Iterator<Item = &'a str>> {
        match &self.symbol_at(node)?.kind {
            rask_resolve::SymbolKind::Enum { variants } => Some(variants.iter().map(|(v, _)| v.as_str())),
            _ => None,
        }
    }

    pub fn lookup_raw_type(&self, node_id: NodeId) -> Option<std::borrow::Cow<'a, Type>> {
        let found = self.node_types.get(&node_id);
        crate::fallback::record_lookup(found.as_deref());
        found
    }

    /// Why the value at `node_id` moves rather than copies, or `None` when
    /// the checker's type for it is Copy. A type the checker didn't record
    /// moves, for no reason it can name.
    pub fn move_cause(&self, node_id: NodeId) -> Option<rask_check::MoveCause> {
        // A type that moves in the generic body as written moves at every
        // instance, so the body's reason is the one to give: a `Box<T>` has
        // no `@copies` whatever `T` is. Judged, and blamed, with the
        // instance's parameters as parameters.
        let declared = self.node_types.global.get(&node_id);
        if let Some(declared) = declared {
            if self.declared_verdict(declared) == rask_check::CopyVerdict::Move {
                let bindings = self.instance_args.map(|(b, _)| b).unwrap_or(&[]);
                return Some(self.type_defs.move_cause(
                    declared,
                    &|n| bindings.iter().any(|b| b.param == n),
                    &|n| self.copy_params.contains(n),
                ));
            }
        }
        let ty = self.lookup_raw_type(node_id)?;
        if self.is_copy(&ty) {
            return None;
        }
        let cause = self.move_cause_of(&ty);
        // The body copies it and this instance's type doesn't fit: a
        // `Pair<T>` at `T = i128`. The call chose that, so the error goes
        // there (mem.value/CP5).
        let by_instance = self.instance_args.is_some()
            && declared.is_some_and(|d| self.declared_verdict(d) == rask_check::CopyVerdict::Copy);
        Some(if by_instance { rask_check::MoveCause::AtInstance(Box::new(cause)) } else { cause })
    }

    /// Is a value of this checked type text: a `string`, or a nominal type
    /// over one? Its MIR type is a `Buffer` either way, and so is `bytes`, so
    /// this is the question to ask wherever text and bytes behave differently.
    pub fn is_text(&self, ty: &Type) -> bool {
        let mut ty = ty;
        // A nominal over a nominal is fine; a cycle was rejected by the checker,
        // but nothing here should spin on one.
        for _ in 0..8 {
            if matches!(ty, Type::String) {
                return true;
            }
            let nominal = match ty {
                Type::Named(id) | Type::Generic { base: id, .. } => self.type_defs.get_nominal_underlying(*id),
                _ => None,
            };
            match nominal {
                Some(under) => ty = under,
                None => return false,
            }
        }
        false
    }

    /// `is_text` for an expression node. No checker type means no.
    pub fn node_is_text(&self, node_id: NodeId) -> bool {
        self.lookup_raw_type(node_id).is_some_and(|t| self.is_text(&t))
    }

    /// Extract stdlib type prefix for method name qualification.
    ///
    /// Returns the type prefix (e.g. "Vec", "Map", "string") used to build
    /// qualified method names like "Vec_push", "Map_get", "string_len".
    /// Without qualification, bare names like "get" or "len" are ambiguous
    /// across Vec, Map and String.
    ///
    /// Type/module names are derived from stdlib stub files via
    /// `rask_stdlib::mir_metadata`. Structural types (Result, Option, Ptr)
    /// are matched directly since they're language-level, not stdlib.
    pub fn stdlib_type_prefix(ty: &Type) -> Option<&str> {
        let names = rask_stdlib::mir_metadata::stdlib_type_names();
        let modules = rask_stdlib::mir_metadata::stdlib_module_names();
        match ty {
            Type::String => Some("string"),
            Type::Bytes => Some("bytes"),
            Type::UnresolvedNamed(name) => {
                if names.contains(name.as_str()) || modules.contains(name.as_str()) {
                    Some(name.as_str())
                } else {
                    None
                }
            }
            Type::UnresolvedGeneric { name, .. } => {
                if names.contains(name.as_str()) || modules.contains(name.as_str()) {
                    Some(name.as_str())
                } else {
                    None
                }
            }
            Type::Result { err, .. } if **err == Type::None => Some("Option"),
            Type::Result { .. } => Some("Result"),
            Type::RawPtr(_) => Some("Ptr"),
            Type::Heap(_) => Some("Heap"),
            _ => None,
        }
    }

    /// Extract type prefix for method name qualification, including user types.
    ///
    /// Extends `stdlib_type_prefix` to also handle user-defined struct/enum
    /// types from extend blocks. Monomorphization produces qualified names
    /// like "Person_greet"; this ensures MIR calls match.
    /// OR6: the prefix a *conformance* method's symbol carries.
    ///
    /// Not `builtin_method_prefix`: that collapses widths, so every float
    /// receiver answers `f64` and an `f32 implements Mul<…>` body would be
    /// called under someone else's name. A conformance is filed on the type as
    /// written.
    pub fn conformance_prefix(
        ty: &Type,
        type_names: &HashMap<rask_types::TypeId, String>,
    ) -> Option<String> {
        Self::type_prefix(ty, type_names)
            .or_else(|| rask_check::primitive_spelling(ty).map(str::to_string))
    }

    pub fn type_prefix(ty: &Type, type_names: &HashMap<rask_types::TypeId, String>) -> Option<String> {
        if let Some(s) = Self::stdlib_type_prefix(ty) {
            return Some(s.to_string());
        }
        // A resolved name is a dispatch prefix if it names a type. Capitalization
        // was the whole test, which is right for user types — they must start
        // uppercase — and wrong for the two stdlib types spelled lowercase,
        // `string` and `cstring`. `string` never came through here because
        // `Type::String` is its own variant; `cstring` did, and lost its prefix.
        let names_a_type = |name: &std::string::String| {
            name.chars().next().map_or(false, |c| c.is_uppercase())
                || rask_stdlib::mir_metadata::stdlib_type_names().contains(name.as_str())
        };
        match ty {
            Type::Named(id) => type_names.get(id).filter(|n| names_a_type(n)).cloned(),
            Type::Generic { base, .. } => {
                type_names.get(base).filter(|n| names_a_type(n)).cloned()
            }
            Type::UnresolvedNamed(name)
                if name.chars().next().map_or(false, |c| c.is_uppercase()) =>
            {
                Some(name.clone())
            }
            Type::UnresolvedGeneric { name, .. }
                if name.chars().next().map_or(false, |c| c.is_uppercase()) =>
            {
                Some(name.clone())
            }
            _ => None,
        }
    }

    /// XC5: the package whose `extend` block a call reaches, when more than one
    /// declares the method. The checker decided it; monomorphization emitted
    /// the body under the matching symbol.
    pub fn recorded_conformance_package(&self, node: NodeId) -> Option<String> {
        match &*self.call_targets.get(&node)? {
            rask_check::Callee::Method { package, .. } => package.clone(),
            rask_check::Callee::Free(_) => None,
        }
    }

    /// GT7: the filed name the checker or monomorphization recorded for a
    /// call written as `method` (`render$0` for `render`), if it has one.
    pub fn recorded_filed_method(&self, node: NodeId, method: &str) -> Option<String> {
        match &*self.call_targets.get(&node)? {
            rask_check::Callee::Method { method: filed, .. }
                if filed.as_str() != method && rask_stdlib::operators::method_display(filed) == method =>
            {
                Some(filed.clone())
            }
            _ => None,
        }
    }

    pub fn recorded_prefix(&self, node: NodeId) -> Option<String> {
        // OR1: an operator the pair resolved names its own receiver. Reading it
        // off the MIR type instead would collapse `f32` onto `f64` — the width
        // collapse the builtin prefixes want and a conformance symbol doesn't.
        if let Some(target) = self.operator_targets.get(&node) {
            return Self::conformance_prefix(&target.recv, self.type_names);
        }
        match &*self.call_targets.get(&node)? {
            // The record is written before monomorphization, so a receiver
            // still typed as one of this function's type parameters would
            // mangle to `T_method`. Asked of the type, not its spelling: a
            // parameter named `Duration` must not hide `time.Duration`, which
            // the record holds by id (#2504).
            rask_check::Callee::Method { recv, .. } if self.is_own_type_param_type(recv) => None,
            rask_check::Callee::Method { recv, method, .. } => Self::type_prefix(recv, self.type_names)
                .or_else(|| Self::declared_width_prefix(recv, method))
                .or_else(|| builtin_method_prefix(recv).map(str::to_string)),
            rask_check::Callee::Free(_) => None,
        }
    }

    /// A primitive method a stdlib file declares at one width — `f32.to_bits`
    /// in float.rk — is filed under that width. The builtin prefixes collapse
    /// `f32` onto `f64`, which is right for a libm call and wrong here:
    /// `f32.to_bits()` is the f32's own 32 bits.
    fn declared_width_prefix(recv: &Type, method: &str) -> Option<String> {
        let name = rask_check::primitive_spelling(recv)?;
        rask_stdlib::lookup_method(name, method).map(|_| name.to_string())
    }

    /// The answer a callable type hands back, for a type the checker resolved.
    /// `None` if it isn't callable. A sequence answers nothing — it is driven
    /// for its yields, not for a return value.
    /// What calling a value of this type returns, and how it takes each
    /// argument. A sequence is called with its yield callback, which it only
    /// borrows.
    pub fn callable_sig(
        &self,
        ty: &Type,
        type_names: &HashMap<rask_types::TypeId, String>,
    ) -> Option<(MirType, Vec<ParamMode>)> {
        if let Type::Fn { params, ret } = ty {
            return Some((self.type_to_mir(ret), params.iter().map(|p| p.mode).collect()));
        }
        let head = Self::type_prefix(ty, type_names)?;
        match head.as_str() {
            "Sequence" | "SequenceMut" => Some((MirType::Void, vec![ParamMode::Borrow])),
            _ => None,
        }
    }

}

/// Supplementary metadata for a local variable, keyed by variable name.
/// Consolidates type prefix, full type string, collection element type,
/// and channel element size into one struct so they stay in sync.
/// A name's local and metadata as they were before a scope rebound it.
/// A name a closure body reads from the frame around it.
pub(super) struct FreeVar {
    pub name: String,
    /// The enclosing frame's local.
    pub outer: LocalId,
    pub ty: MirType,
    /// The checker's answer, for `ClosureCapture::copy`.
    pub moves: Option<rask_check::MoveCause>,
    /// The first read of it in the body, whose checker type is the
    /// variable's. None for a variable lowering made up.
    pub read: Option<rask_ast::NodeId>,
}

#[derive(Clone)]
pub(crate) struct SavedName {
    name: String,
    local: Option<(LocalId, MirType)>,
    meta: Option<LocalMeta>,
}

#[derive(Clone, Default)]
pub(crate) struct LocalMeta {
    /// The checker's type for the local: a parameter's from the signature, a
    /// binding's from its statement or initializer. Where a later use of the
    /// name has no type of its own recorded, this is the answer.
    pub checked_type: Option<Type>,
    /// The name stands for a place this frame doesn't own: a `mutate`
    /// parameter (mem.borrowing/M-rules), or a `with` binding on a box whose
    /// payload is bound by address. Whole-value reassignment has to land in
    /// that place, so `p = expr` lowers to a Store(*p, ...) instead of
    /// Assign(p, ...).
    pub assigns_through: bool,
    /// This local holds an *address*, and the scalar at it has this type. Reads
    /// of the bare name load through it, writes store through it, and the size
    /// of the access comes from here. `None` for a normal local and for an
    /// aggregate, whose MIR value is already an address used through field
    /// access rather than a bare load.
    ///
    /// Two things produce one. A scalar (Copy) `mutate` parameter arrives by
    /// pointer so the callee's writes reach the caller's storage (#270). And a
    /// `mut` scalar that an `ensure` body reads and the function later writes
    /// gets a stack cell of its own, so the cleanup hook can capture the cell
    /// rather than a snapshot taken when the ensure was scheduled (#1011).
    pub scalar_through_ptr: Option<MirType>,
}

/// A struct or enum met by a derived `{:debug}`: its layout and, when known,
/// its checked type with names resolved.
pub(super) type DebugKey = (MirType, Option<rask_types::Type>);

pub struct MirLowerer<'a> {
    builder: BlockBuilder,
    /// Variable name → (local id, type)
    locals: HashMap<String, (LocalId, MirType)>,
    /// The type tests a pattern's fields passed, by the field pattern's id,
    /// for the binding that follows the test (`field_type_tests`).
    field_type_tests: HashMap<rask_ast::NodeId, PatternTest>,
    /// Stack of enclosing loops (innermost last)
    loop_stack: Vec<LoopContext>,
    /// Layout context from monomorphization
    ctx: &'a MirContext<'a>,
    /// Synthesized closure functions produced during lowering
    synthesized_functions: Vec<MirFunction>,
    /// Counter for generating unique closure function names
    closure_counter: u32,
    /// The `none` writes that end a `take` (`take v[0].next`), by the take's
    /// node id. The payload already went to the taken value, so the write
    /// releases nothing: releasing the old value freed what the taker holds.
    take_writes: std::collections::HashSet<NodeId>,
    /// `with` bindings the block may only read: a read lock's payload, or an
    /// element of a value this frame can't write (`with v[0] as s` on a
    /// borrowed `v`). `take s.next` is refused there (E0366), so no hint
    /// offers it.
    read_only_withs: std::collections::HashSet<LocalId>,
    /// The structs and enums whose json encoder is being written inline right
    /// now, and those written as a function of their own because they hold
    /// themselves (`Tree { kids: Vec<Tree> }`), with that function's name.
    /// Types whose decode shape is being built, with the shape's local: a
    /// type met again inside its own shape points back at it (#2371).
    json_shapes_building: Vec<(MirType, crate::LocalId)>,
    json_encoding: Vec<MirType>,
    json_encoders: Vec<(MirType, crate::FuncId)>,
    /// Newtypes whose JSON encoding is being expanded inline, and the
    /// encoder functions made for those that hold themselves.
    json_newtypes_open: Vec<rask_types::Type>,
    json_newtype_encoders: Vec<(rask_types::Type, crate::FuncId)>,
    /// Newtypes and types with their own `decode` whose decode shape is
    /// being built, each with the back-references to point at it once it
    /// exists.
    json_shapes_open: Vec<(rask_types::Type, Vec<crate::LocalId>)>,
    /// The function rendering each struct and enum's derived `{:debug}`
    /// (#2897), keyed by the checker's type as well: a generic declaration's
    /// instances share one layout and render their fields differently.
    debug_renderers: Vec<(DebugKey, crate::FuncId)>,
    /// The function rendering a newtype that holds itself, `type Tree =
    /// Vec<Tree>`, as what it wraps; and the newtypes whose rendering is
    /// being written inline right now. One met again inside its own
    /// rendering calls its function instead of expanding forever.
    debug_newtype_renderers: Vec<(DebugKey, crate::FuncId)>,
    debug_newtypes_open: Vec<DebugKey>,
    /// Whether the task block just lowered boxes its result.
    ///
    /// Written by `lower_closure_expecting` and read by `lower_spawn`, right
    /// after. A one-shot handoff rather than a return value because the
    /// decision is made where the closure's entry point is built.
    spawn_result_boxed: bool,
    /// The last carrying task block's captures as the frame named them, by
    /// environment offset, for the spawn that builds it.
    task_sources: Vec<(u32, LocalId)>,
    /// The closure being lowered is a C function pointer (CB2): compiled with
    /// no environment, entered the C way, and handed back as its address.
    c_callback: bool,
    /// The argument being lowered for a borrowing parameter. A box made
    /// from a named value right there lives for the call and lends the
    /// value, the way passing the value itself would; boxed anywhere else,
    /// the value moves into the box (type.interfaces/TR10).
    borrowed_arg: Option<rask_ast::NodeId>,
    /// Locals that hold an address rather than a value: a capture reached
    /// by address inside a closure body, or a collection element bound in
    /// place (`BindPlace`). A whole-value write to one replaces what the
    /// storage holds, so the old value is released there.
    pub(crate) addressed_locals: std::collections::HashSet<LocalId>,
    /// A guarded whole-name arm's view of the scrutinee, by arm pattern:
    /// what its guard reads before the arm binds the name (`bind_whole`).
    pub(crate) guard_views: HashMap<rask_ast::NodeId, (LocalId, MirType)>,
    /// The variable the innermost `match` being lowered reads, when its
    /// scrutinee is one: the scrutinee's node, the name, and its local. An
    /// arm binding the whole value takes it from there (`lower_arm_body`).
    pub(crate) matched_var: Option<(rask_ast::NodeId, String, LocalId, MirType)>,
    /// What the innermost `match`'s arm names meant before the match, put
    /// back after each arm body (`lower_arm_body`). The name table is flat,
    /// so an arm's binding otherwise outlived its arm: `Pick.B(p) => p`
    /// left a parameter `p` naming the payload for the rest of the
    /// function, and the next arm saw the previous arm's names (#2732).
    pub(crate) arm_names: Option<Vec<SavedName>>,
    /// The `BindPlace` part of `addressed_locals`: storage a collection or a
    /// box owns. A closure written over one is given back there; a capture's
    /// old closure is the creating frame's to drop. For an element of a vector
    /// or map, the container too: a link stored into the element is recorded
    /// against it (`emit_link_store`).
    pub(crate) placed_locals: HashMap<LocalId, Option<stmt::ElementHolder>>,
    /// The address each placed local sits at (`bind_place`).
    pub(crate) place_addrs: HashMap<LocalId, LocalId>,
    /// Elements the enclosing `with` blocks of this function hold open. A
    /// nested `with` naming one of them again panics like two bindings of one
    /// `with` do (mem.borrowing/W3).
    open_with_elements: Vec<PlacedElement>,
    /// A whole value being written over a `with`/`for mutate` binding whose
    /// element holds links: the container the element is lent from and the
    /// release that ends the loan once the store is done (`lower_stmt`).
    pub(crate) assign_loan: Option<(MirOperand, &'static str)>,
    /// Each variable a pattern or `? as` bound that owes a consume, with its
    /// type shown for messages.
    pub(crate) linear_bindings: HashMap<LocalId, String>,
    /// While a closure body is lowered: its captures that are a `mutate`
    /// parameter of type `any I` of the enclosing function (TR18).
    pub(crate) lent_captures: std::collections::HashSet<String>,
    /// When the declaration being lowered is a copy of a generic body: what
    /// that copy got wrong at its types, for the call that chose them. Kept
    /// here, not on the builder, because a closure, `spawn` block or thunk
    /// in the body is lowered on a builder of its own, and what it does
    /// belongs to this copy all the same.
    pub(crate) instance: Option<crate::InstanceOf>,
    /// While a `for` body over a sequence is lowered: its exits to the
    /// enclosing function, each with the loop's variables it moved.
    pub(crate) seq_exits: Option<SeqExits>,
    /// Name of the function being lowered (for closure naming)
    parent_name: String,
    /// What the function's attributes say about raw-pointer checks
    /// (mem.unsafe, debug-mode safety).
    pointer_checks: PointerChecks,
    /// Variable name → supplementary metadata (type prefix, full type, elem type, channel size).
    /// Keys may exist here without a corresponding entry in `locals` (e.g. module imports).
    local_meta: HashMap<String, LocalMeta>,
    /// Names this function reassigns, anywhere in its body — an `=` target, or
    /// an argument passed `mutate`/`own`/`deleting`, or a `take <place>`.
    ///
    /// Only the ensure-hook capture decision reads this (see
    /// `scalars_frozen_after_here`). A name that is never reassigned holds the
    /// same value at panic time as when the ensure was scheduled, which is what
    /// makes snapshotting a scalar into the hook's env exact instead of stale.
    reassigned_names: std::collections::HashSet<String>,
    /// `reassigned_names` without the assignments that step a raw pointer
    /// along from itself (`p = p.add(1)`). What PT7's block tracking reads.
    pointer_rebound: std::collections::HashSet<String>,
    /// Every name that appears inside an `ensure` body in this function.
    ///
    /// Scanned up front, because whether a `mut` scalar needs a stack cell has
    /// to be decided at its binding — which lowering reaches before it reaches
    /// the `ensure` that reads it (#1011).
    ensure_read_names: std::collections::HashSet<String>,
    /// W2a/W2b: Active `with` pool bindings for re-resolution after pool mutators.
    /// Maps pool variable name → Vec of (handle_local, binding_local, pool_local).
    /// When set, `return expr` inside an inlined closure body assigns to the
    /// target local and jumps to the continuation block instead of emitting
    /// MirTerminator::Return.  Used by fold/reduce/etc. The third part is the
    /// enclosing function's return type when the body is a `for` over a
    /// sequence: its `return` answers for that function, so the value is
    /// shaped for that function's return type before it is stored.
    inline_return_target: Option<(LocalId, BlockId, Option<MirType>)>,
    /// The type a `return` inside the inlined body stored, when one fired.
    ///
    /// Doubles as "the body already stored its result and terminated". Without
    /// it, fold assigned the body's fall-off value over the accumulator the
    /// return had just written, resetting it every iteration (#462) — and an
    /// inlined predicate reported the wrong type for its result local.
    inline_return_taken: Option<MirType>,
    /// A function value a fused chain calls per element, lowered once ahead
    /// of the loop: the local holding it, what it answers, and its modes.
    /// Keyed by the argument expression (`rows.find(is_short)`).
    fused_fns: HashMap<rask_ast::NodeId, (LocalId, MirType, Vec<ParamMode>)>,
    /// Stack of active ensure cleanup blocks (innermost last).
    /// At function exit points (return, try error, implicit return),
    /// this becomes the cleanup_chain on CleanupReturn terminators.
    ensure_stack: Vec<BlockId>,
    /// Collection elements lent to something that writes through them, waiting
    /// for the call to be emitted so the borrow can be released.
    ///
    /// Reading `v[i]` copies the element out of the buffer — that's the value
    /// semantics `let e = v[i]` needs. A callee that writes through a `mutate`
    /// parameter would write into that copy, so it gets a pointer to the real
    /// element instead, held across exactly the one call.
    elem_writebacks: Vec<ElemWriteback>,
    /// C1/C2: the flag of each `ensure` in this function that something can
    /// cancel, by statement. Set by the expressions `MirContext::ensure_cancels`
    /// names; the cleanup reads it and stands down.
    ensure_flags: HashMap<rask_ast::NodeId, LocalId>,
    /// Module-level consts with a non-literal initializer, by name, waiting to
    /// be materialized on first reference in this function.
    ///
    /// They used to be emitted eagerly at the top of every function. That put
    /// `const config = Shared.new(Config.from_env())` inside `Config.from_env`
    /// itself, which then called itself forever — the binary died on a stack
    /// overflow before reaching main's first line (#463). Materializing at the
    /// use site keeps them out of functions that never mention them.
    pending_module_consts: HashMap<String, (Expr, Option<MirType>)>,
    /// Module consts whose initializer is a literal, with its value. Injected
    /// at a function's entry, and again by `materialize_module_const` in a
    /// closure body, which has its own locals.
    literal_consts: HashMap<String, (MirOperand, MirType)>,
    /// Module consts whose value folds (`comptime_if::const_facts`), by name.
    /// The name means the const while it names no local or a const local
    /// (`builder.is_const`); any other local of that name shadows it.
    const_facts: HashMap<String, rask_ast::comptime_if::Fact>,
    /// Module-level consts that own a global slot, and the type stored there.
    /// A reference loads from the slot instead of re-running the initializer.
    const_slots: HashMap<String, MirType>,
    /// Set while lowering a const's init thunk. Inside its own thunk the const
    /// is a definition, not a reference — that one place runs the initializer.
    const_init_target: Option<String>,
    /// Declared type of the struct field currently being initialised, as written.
    /// `Map.new()` needs its key/value sizes, and the checker doesn't type the
    /// nodes of a stdlib body — `Headers(entries: Map.new())` had no type on
    /// that call, so the map was built with 8-byte slots and a `string` value lost
    /// half of its 16 bytes.
    field_type_hint: Option<Type>,
    /// Element type of a Vec built by a fused `collect()`, keyed by the local
    /// holding it. The fused loop is the only place that type exists — the
    /// checker leaves `collect()`'s element an inference variable — and a binding
    /// needs it so `for v in page` knows what it is iterating.
    collected_elem_types: HashMap<LocalId, MirType>,
    /// Stack of enclosing `try { … } catch e => …` handlers (innermost last).
    /// A `try` inside one of these blocks jumps to the handler instead of
    /// returning from the function (ER18).
    catch_frames: Vec<CatchFrame>,
    /// How many `ensure` bodies are being lowered. Their statements are the
    /// cleanup, not statements standing between an acquisition and it.
    in_ensure_body: u32,
    /// The value of the expression statement lowered last. An `ensure` body's
    /// value is its last statement's, and a `catch` handler branches on it
    /// (`lower_ensure_body`).
    last_stmt_value: Option<TypedOperand>,
    /// This body is a `test` block's, lowered as a void function by
    /// `extract_tests`. A `try` here has no caller to propagate to and ends the
    /// test instead (#932). Read off the synthetic declaration's `test_body`
    /// attribute rather than guessed from the void return type — every function
    /// without a return annotation has one of those, `main` included, and
    /// guessing panicked in them with a message about test blocks.
    in_test_body: bool,
    /// This body is a `comptime func`'s. All of it is compile-time code
    /// (ctrl.comptime/CT56), so a `comptime if` in it is an ordinary `if` and
    /// a `comptime` block is its statements, as in the program the fold runs.
    /// The fold settles only `comptime` positions in run-time code, so read
    /// any other way these reached lowering with no answer (#2764).
    comptime_body: bool,
    /// The function is a sequence terminal marked `@keeps_items` or
    /// `@picks_item`: the items of a loop over its own receiver are its to
    /// keep.
    keeps_own_items: bool,
    /// ER16a: the `try` whose branch is still owed, and the chain step it
    /// attaches to. Armed by `lower_try` and discharged by `lower_expr` when it
    /// reaches that step.
    pending_try_step: Option<(NodeId, NodeId)>,
    /// Bindings in this body whose initializer folded to a compile-time string.
    /// `value.(name)` reads them so a field name can be given a name of its own
    /// (`let which = comptime { "y" }`) instead of being spelled inline (#930).
    comptime_strings: HashMap<String, String>,
    /// The last field read noted as a view: its expression and local. A
    /// `let` bound straight to that expression is the view under a name.
    /// The expressions whose value is a view, and the local holding it.
    expr_views: HashMap<rask_ast::NodeId, LocalId>,
    /// `*hb` reads that end a branch of an `if`, `match` or block whose
    /// value is bound or handed on: how the binding takes it. See
    /// `mark_box_tails`.
    tail_reads: HashMap<rask_ast::NodeId, TailRead>,
    /// Raw pointers whose block lowering saw made, by the local holding them.
    /// See `PtrBlock`.
    ptr_blocks: HashMap<LocalId, PtrBlock>,
}

/// One field's compile-time-known metadata inside an unrolled `comptime for
/// field in reflect.fields<T>()` body (CT48–CT54). Mirrors the interpreter's
/// FieldInfo shape (rask-interp/src/stdlib/reflect.rs) so native and interp
/// agree.
#[derive(Clone)]
pub(crate) struct ReflectFieldConst {
    pub(crate) name: String,
    pub(crate) type_name: String,
    pub(crate) wire: rask_check::reflect::WireForm,
    pub(crate) offset: u32,
    pub(crate) size: u32,
    pub(crate) is_public: bool,
    pub(crate) serial_name: String,
    pub(crate) serialized: bool,
    pub(crate) has_default: bool,
    /// Raw attribute strings (`indexed(weight:3)`) — what `field.has<A>()`
    /// answers from (type.annotations/AN6).
    pub(crate) attrs: Vec<rask_ast::attr::Attr>,
}

/// Where a `try` inside a `try { … } catch e => …` block sends its error.
#[derive(Clone)]
pub(crate) struct CatchFrame {
    /// Block that binds `e` and runs the handler body.
    pub(crate) handler_block: BlockId,
    /// Slot the failing error payload is copied into before the jump.
    pub(crate) err_val: LocalId,
    /// Type of that slot — the enclosing function's error type.
    pub(crate) err_ty: MirType,
    /// Slot carrying the failing Result's origin line (ER15).
    pub(crate) origin_line: LocalId,
}

impl<'a> MirLowerer<'a> {
    /// This declaration is a copy of a generic body.
    pub(crate) fn in_instance(&self) -> bool {
        self.instance.is_some()
    }

    /// This declaration is a copy of a generic body at a type that must be
    /// consumed.
    pub(crate) fn instance_is_linear(&self) -> bool {
        self.instance.as_ref().is_some_and(|i| i.linear)
    }

    /// The type parameter whose argument put a value that must be consumed
    /// into `ty`: the one bound to `ty` itself, else the first `ty` holds.
    /// `drop(b)` of a `Heap<B>` at `B = Tok` blames `B`, not another linear
    /// parameter of the same copy.
    pub(crate) fn linear_param_in(&self, ty: &Type) -> Option<(String, String)> {
        self.instance.as_ref()?;
        let defs = self.ctx.type_defs;
        let mut bindings: Vec<&rask_types::TypeBinding> = self.ctx.instance_args?.0.iter().filter(|b| defs.holds_linear_value(&b.ty)).collect();
        bindings.sort_by(|a, b| a.param.cmp(&b.param));
        let held = ty.peel_heap();
        bindings
            .iter()
            .find(|b| b.ty == *held)
            .or_else(|| bindings.iter().find(|b| ty.contains(&|t| *t == b.ty)))
            .map(|b| (b.param.clone(), defs.display_type_names(&b.ty).to_string()))
    }

    pub(crate) fn note_element_loss_record(&mut self, loss: crate::ElementLoss) {
        if let Some(instance) = self.instance.as_mut() {
            instance.element_losses.push(loss);
        }
    }

    /// A `take` on a `Shared` of type parameter `param`, wrong in this
    /// instance when `param` is no value consumed exactly once here.
    pub(crate) fn note_generic_take(&mut self, param: &str, at: rask_ast::Span) {
        let Some(instance) = self.instance.as_mut() else { return };
        if let Some((_, ty)) = instance.plain_params.iter().find(|(p, _)| p == param) {
            let take = crate::PlainTake { param: param.to_string(), type_arg: ty.clone(), at };
            instance.plain_takes.push(take);
        }
    }

    /// `param = v` on a `mutate` parameter that is an `any I` in this
    /// instance. Outside an instance the type checker already refused it.
    pub(crate) fn note_lent_replacement_record(&mut self, replacement: crate::LentReplacement) {
        if let Some(instance) = self.instance.as_mut() {
            instance.lent_replacements.push(replacement);
        }
    }

    /// A copy this instance can't make: see `InstanceOf::handle_copies`.
    pub(crate) fn note_handle_copy_record(&mut self, copy: crate::HandleCopy) {
        if let Some(instance) = self.instance.as_mut() {
            instance.handle_copies.push(copy);
        }
    }

    /// The signature of the program function, stdlib native or C function
    /// `callee` names.
    fn signature(&self, callee: &crate::Callee) -> Option<&FuncSig> {
        self.ctx.signatures.get()?.get(callee)
    }

    /// The signature of what the call `call` runs, at this instance: the
    /// function the checker resolved it to (`MirContext::call_target`).
    /// `None` for a call through a function value, a builtin, and a call the
    /// checker has no target for.
    fn callee_sig(&self, call: rask_ast::NodeId) -> Option<&FuncSig> {
        self.signature(&self.ctx.call_target(call)?)
    }

    /// The checker's type for `node`, as MIR. `what` names the node for the
    /// error, which only a node made after checking can hit.
    pub(crate) fn checked_mir_type(&self, node: NodeId, what: &str) -> Result<MirType, LoweringError> {
        self.ctx
            .lookup_raw_type(node)
            .map(|ty| self.ctx.type_to_mir(&ty))
            .ok_or_else(|| LoweringError::no_checked_type(what))
    }

    /// Lower a monomorphized function declaration to MIR.
    ///
    /// Get the metadata entry for a variable, creating a default if absent.
    pub(crate) fn meta_mut(&mut self, name: &str) -> &mut LocalMeta {
        self.local_meta.entry(name.to_string()).or_default()
    }

    /// What `names` stand for now, to put back once a scope that rebinds them
    /// ends. Lowering keeps one flat name table, so without this a pattern's
    /// binding outlived its branch: CF12's `if d is Del { … }` rebinds `d` to
    /// the payload, and after the `if`, `d` still named the payload.
    pub(crate) fn save_names(&self, names: Vec<&str>) -> Vec<SavedName> {
        names
            .into_iter()
            .map(|n| SavedName {
                name: n.to_string(),
                local: self.locals.get(n).cloned(),
                meta: self.local_meta.get(n).cloned(),
            })
            .collect()
    }

    pub(crate) fn restore_names(&mut self, saved: Vec<SavedName>) {
        for s in saved {
            match s.local {
                Some(l) => {
                    self.locals.insert(s.name.clone(), l);
                }
                None => {
                    self.locals.remove(&s.name);
                }
            }
            match s.meta {
                Some(m) => {
                    self.local_meta.insert(s.name, m);
                }
                None => {
                    self.local_meta.remove(&s.name);
                }
            }
        }
    }

    /// Get the metadata entry for a variable (read-only).
    pub(crate) fn meta(&self, name: &str) -> Option<&LocalMeta> {
        self.local_meta.get(name)
    }

    /// The checker's type for `expr`. Every name the program wrote has one
    /// at its use. A name lowering made up (a `with` block's guard, a hidden
    /// parameter's alias) has no node the checker saw, so it answers with
    /// the type recorded when it was bound.
    pub(crate) fn checked_type_of(&self, expr: &Expr) -> Option<Type> {
        if let Some(ty) = self.ctx.lookup_raw_type(expr.id).filter(|t| !crate::fallback::type_is_open(t)) {
            return Some(ty.into_owned());
        }
        match &expr.kind {
            ExprKind::Ident(name) => self.meta(name).and_then(|m| m.checked_type.clone()),
            _ => None,
        }
    }

    /// The name `expr`'s type dispatches under: `Vec` for a `Vec<i64>`,
    /// `Shared`, `string`, `Person`.
    /// The lang item `expr`'s checked type is an instance of.
    pub(crate) fn lang_of_expr(&self, expr: &Expr) -> Option<rask_types::LangItem> {
        self.ctx.lang_of(&self.checked_type_of(expr)?)
    }

    pub(crate) fn type_base_of(&self, expr: &Expr) -> Option<String> {
        let ty = self.checked_type_of(expr)?;
        MirContext::type_prefix(&ty, self.ctx.type_names).map(|p| p.trim().to_string())
    }

    /// True when the name `e` is refers to a value here — a local, a
    /// module-level const (materialised or still pending), or a comptime
    /// global. Used to stop a capitalised value name from being read as a
    /// type. False when `e` is not a name.
    pub(crate) fn holds_a_value(&self, e: &Expr) -> bool {
        let Some(name) = e.name() else { return false };
        let Some(name) = self.ctx.value_key(e.id, name) else { return false };
        self.locals.contains_key(name)
            || self.const_slots.contains_key(name)
            || self.pending_module_consts.contains_key(name)
            || self.ctx.folded.consts.contains_key(name)
    }

    /// The local the name `e` reads, by what it resolved to: a function the
    /// name resolved to reads none, even with a module const of that name
    /// among the locals (`value_key`).
    pub(crate) fn local_at(&self, e: &Expr) -> Option<(LocalId, MirType)> {
        let name = self.ctx.value_key(e.id, e.name()?)?;
        self.locals.get(name).cloned()
    }

    /// Record a module-level const's type from its initializer, e.g.
    /// `Shared.new(Metrics { … })` → `Shared<Metrics>`.
    ///
    /// A cross-module const reference gets left an inference var by the checker,
    /// so guard access can't read the inner type off the use site — the
    /// initializer is the only place it's concrete.
    pub(crate) fn record_module_const_meta(&mut self, name: &str, init: &Expr) {
        if let Some(ty) = self.ctx.lookup_raw_type(init.id).filter(|t| !crate::fallback::type_is_open(t)) {
            self.meta_mut(name).checked_type = Some(ty.into_owned());
        }
    }

    /// Bring a module-level const into scope the first time it's named in this
    /// function. Returns the local, or `None` if `name` isn't one.
    ///
    /// Consts with a global slot load the one value that the init thunk stored
    /// before main; the rest still re-run their initializer here (see
    /// `pending_module_consts`).
    ///
    /// Idempotent: once emitted the const lives in `locals` like any other
    /// binding, so later references in the same function reuse it.

    pub(crate) fn materialize_module_const(
        &mut self,
        name: &str,
    ) -> Result<Option<(LocalId, MirType)>, LoweringError> {
        if let Some((local_id, ty)) = self.locals.get(name) {
            return Ok(Some((*local_id, ty.clone())));
        }
        if self.const_init_target.as_deref() != Some(name) {
            if let Some(ty) = self.const_slots.get(name).cloned() {
                return Ok(Some(self.load_const_slot(name, ty)));
            }
        }
        let (op, ty) = if let Some((op, ty)) = self.literal_consts.get(name).cloned() {
            (op, ty)
        } else if let Some((init, declared)) = self.pending_module_consts.get(name).cloned() {
            let (op, ty) = self.lower_expr(&init)?;
            self.const_value_as_declared(op, ty, declared)
        } else {
            return Ok(None);
        };
        let local_id = self.builder.alloc_local(name.to_string(), ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: local_id,
            rvalue: MirRValue::Use(op),
        }));
        self.locals.insert(name.to_string(), (local_id, ty.clone()));
        self.builder.note_const(local_id);
        Ok(Some((local_id, ty)))
    }

    /// Read a module-level const out of its global slot.
    ///
    /// The slot always holds 8 bytes: the value itself for scalars, a heap
    /// pointer for aggregates. An aggregate reference copies the bytes out, so
    /// each function gets its own immutable copy — the shared thing is the box
    /// the pointer points at, which is the whole point of #470.
    fn load_const_slot(&mut self, name: &str, ty: MirType) -> (LocalId, MirType) {
        let addr = self.builder.alloc_temp(MirType::Ptr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::GlobalRef {
            dst: addr,
            name: const_slot_name(name),
        }));

        let local_id = self.builder.alloc_local(name.to_string(), ty.clone());
        if ty.passed_by_address() {
            let heap = self.builder.alloc_temp(MirType::Ptr);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: heap,
                rvalue: MirRValue::Deref(MirOperand::Local(addr)),
            }));
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: local_id,
                rvalue: MirRValue::Use(MirOperand::Local(heap)),
            }));
        } else {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: local_id,
                rvalue: MirRValue::Deref(MirOperand::Local(addr)),
            }));
        }
        self.locals.insert(name.to_string(), (local_id, ty.clone()));
        self.builder.note_const(local_id);
        (local_id, ty)
    }

    /// Fill a const's global slot at the end of its init thunk.
    fn store_const_slot(&mut self, name: &str, value: MirOperand, ty: &MirType) {
        let addr = self.builder.alloc_temp(MirType::Ptr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::GlobalRef {
            dst: addr,
            name: const_slot_name(name),
        }));

        let aggregate = ty.passed_by_address();
        let stored = if aggregate {
            // The value sits in this thunk's frame, which is gone by the time
            // anything reads the slot. Copy it to the heap and share that.
            let size = self.aggregate_size(ty);
            let heap = self.builder.alloc_temp(MirType::Ptr);
            self.builder.push_stmt(alloc_block_for(heap, size, ty, self.ctx.target()));
            // One store of the whole value. Copied a word at a time through
            // `Field { field_index: 0, byte_offset }`, every word read field 0:
            // codegen picks a struct's field by index and the offset never
            // counted, so `const P: Point = Point(x: 1, y: 6)` read back `1 1`.
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                addr: heap,
                offset: 0,
                value,
                store_size: size,
                field: None,
            }));
            MirOperand::Local(heap)
        } else {
            value
        };

        // The slot holds an aggregate's heap address, or a scalar at its own
        // width.
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
            addr,
            offset: 0,
            value: stored,
            store_size: if aggregate { rask_layout::size_of(&MirType::Ptr, self.ctx.target()) } else { rask_layout::size_of(ty, self.ctx.target()) },
            field: None,
        }));
    }

    /// `val` as the error side of `result_ty`, when it is that `T or E`'s `E`
    /// (or, already wrapped, its union): tag 1, no origin, the error as
    /// payload. `None` when it isn't the error side.
    ///
    /// What a function's exit does for `return e` (codegen's `exit_value`),
    /// for a `return` whose value is stored before it leaves.
    pub(super) fn wrap_err_branch(
        &mut self,
        val: &MirOperand,
        val_ty: &MirType,
        result_ty: &MirType,
    ) -> Option<MirOperand> {
        let MirType::Result { err, .. } = result_ty else { return None };
        let is_err = **err == *val_ty
            || (matches!(**err, MirType::Union(_)) && self.union_member_index(err, val_ty).is_some());
        if !is_err {
            return None;
        }
        self.build_err(val.clone(), val_ty, result_ty)
    }

    /// A value leaving a function or closure body as its answer, shaped for
    /// `ret_ty`: on the error side where the checker put it there (ER9),
    /// wrapped into the success side's layers otherwise. `node` is the
    /// returned expression, or a closure's whole body; an expression-bodied
    /// closure's `|x| Bad(code: x)` came back as the success side (#2021).
    pub(super) fn shape_returned(
        &mut self,
        node: rask_ast::NodeId,
        val: MirOperand,
        val_ty: &MirType,
        ret_ty: &MirType,
    ) -> Result<MirOperand, LoweringError> {
        if self.ctx.err_returns.contains(&node) {
            return self.build_err(val, val_ty, ret_ty).ok_or_else(|| {
                LoweringError::InvalidConstruct(format!(
                    "a return on the error side of `{}`, which has none", ret_ty
                ))
            });
        }
        Ok(self.coerce_into_wrapper(rask_ast::coercion::CoercionSite::Return, val, val_ty, ret_ty))
    }

    /// `val` on the error side of `result_ty`: tag 1, no origin, the error as
    /// payload — a union member wrapped into the union first. `None` when
    /// `result_ty` has no error side.
    pub(super) fn build_err(
        &mut self,
        val: MirOperand,
        val_ty: &MirType,
        result_ty: &MirType,
    ) -> Option<MirOperand> {
        let MirType::Result { err, .. } = result_ty else { return None };
        let err_ty = (**err).clone();
        let payload = if matches!(err_ty, MirType::Union(_)) && err_ty != *val_ty {
            self.wrap_operand_into_union(&val, val_ty, &err_ty)?
        } else {
            val
        };
        let slot = self.fresh_aggregate(result_ty.clone());
        self.store_wrapper_tag(slot, result_ty, rask_mono::runtime_abi::RASK_TAG_ABSENT);
        self.store_wrapper_payload(slot, result_ty, payload, &err_ty);
        Some(MirOperand::Local(slot))
    }

    /// An aggregate's own size, from its layout.
    pub(crate) fn aggregate_size(&self, ty: &MirType) -> u32 {
        match ty {
            MirType::Struct(StructLayoutId { id, .. }) => self
                .ctx
                .struct_layouts
                .get(*id as usize)
                .map_or(rask_layout::size_of(ty, self.ctx.target()), |l| l.size),
            MirType::Enum(EnumLayoutId { id, .. }) => self
                .ctx
                .enum_layouts
                .get(*id as usize)
                .map_or(rask_layout::size_of(ty, self.ctx.target()), |l| l.size),
            other => rask_layout::size_of(other, self.ctx.target()),
        }
    }

    /// The MIR type a module-level const's slot holds, as measured by
    /// `compute_const_slot_types`. `None` means no slot — the const falls back
    /// to being re-evaluated at each reference.
    fn module_const_slot_ty(&self, name: &str) -> Option<MirType> {
        self.ctx.const_slot_types.borrow().get(name).cloned()
    }

    /// The type arguments of a generic type, written or resolved.
    pub(crate) fn generic_args<'t>(&self, ty: &'t Type) -> Option<&'t Vec<rask_types::GenericArg>> {
        match ty {
            Type::UnresolvedGeneric { args, .. } | Type::Generic { args, .. } => Some(args),
            _ => None,
        }
    }

    /// What a collection holds: the element of a `Vec`, the *value* of a
    /// `Map`. Indexing any of them yields this type.
    pub(crate) fn collection_elem_of_checker_type(&self, ty: &Type) -> Option<MirType> {
        self.collection_elem_type(ty).map(|t| self.ctx.type_to_mir(&t))
    }

    /// `collection_elem_of_checker_type`, as the checker's type. For the
    /// questions a layout can't answer — a `Buffer` element is a `string` or
    /// `bytes`, and only this says which.
    pub(crate) fn collection_elem_type(&self, ty: &Type) -> Option<Type> {
        // A fixed array holds its element type outright. Without this arm every
        // element-typed dispatch decision — `join`'s string vs integer variant,
        // `sort`'s comparator — read "not a collection" and took the integer
        // branch, so `["a", "b"].join("-")` printed the bytes as numbers (#1021).
        if let Type::Array { elem, .. } = ty {
            return Some((**elem).clone());
        }
        // A box holding a collection is transparent here: `Shared<Map<K, V>>`
        // holds what its `Map` holds, and `self.counters.read().get(k)` asks
        // exactly that.
        // A program's own `struct Heap<T>` is no box: the built-in one is the
        // only `Heap` the checker leaves unresolved (#2872).
        if let Some(inner) = ty.heap_payload() {
            return self.collection_elem_type(inner);
        }
        if let Type::Generic { base, args } = ty {
            if self.ctx.handle_releases.is_shared(*base) {
                let rask_types::GenericArg::Type(inner) = args.first()? else { return None };
                return self.collection_elem_type(inner);
            }
        }
        use rask_types::LangItem;
        let Type::Generic { args, .. } = ty else { return None };
        let arg = match self.ctx.type_defs.lang_of(ty)? {
            // `Sequence<T>` carries its element the way a `Vec` does; without
            // it, `for (k, v) in self` inside `Sequence.to_map` had no element
            // type and fell back to a word (#1046).
            LangItem::Vec | LangItem::Sequence | LangItem::SequenceMut => args.first()?,
            // `m[k]` and `m.get(k)` yield V, not K.
            LangItem::Map => args.get(1)?,
            _ => return None,
        };
        match arg {
            // An unresolved variable is not an answer — see below.
            rask_types::GenericArg::Type(inner) if matches!(**inner, Type::Var(_)) => None,
            rask_types::GenericArg::Type(inner) => Some((**inner).clone()),
        }
    }

    pub(crate) fn vec_elem_of_checker_type(&self, ty: &Type) -> Option<MirType> {
        self.ctx.vec_elem_mir(ty)
    }

    /// `Map<K, V>` → the two MIR types, when the checker settled both.
    ///
    /// An unresolved inference variable is not an answer, the same reason
    /// `vec_elem_of_checker_type` refuses one: it lowers to `Ptr`, which is
    /// indistinguishable from a real pointer-shaped type.
    pub(crate) fn map_kv_of_checker_type(&self, ty: &Type) -> Option<(MirType, MirType)> {
        let args = self.ctx.lang_args(ty, rask_types::LangItem::Map)?;
        if args.len() < 2 {
            return None;
        }
        let settled = |i: usize| match args.get(i) {
            Some(rask_types::GenericArg::Type(inner)) if !matches!(**inner, Type::Var(_)) => {
                Some(self.ctx.type_to_mir(inner))
            }
            _ => None,
        };
        Some((settled(0)?, settled(1)?))
    }

    /// The struct layout of whatever an expression evaluates to, when it's a
    /// struct. Walks field chains (`a.b.c`) so a nested field's declared type
    /// stays reachable.
    pub(crate) fn struct_layout_of_expr(&self, expr: &Expr) -> Option<rask_layout::StructLayout> {
        let from_checker = self
            .ctx
            .lookup_raw_type(expr.id)
            .and_then(|ty| self.ctx.struct_of(&ty).map(|(_, l)| l.clone()));
        if from_checker.is_some() {
            return from_checker;
        }
        match &expr.kind {
            ExprKind::Ident(name) => match self.locals.get(name).map(|(_, t)| t.clone()) {
                Some(MirType::Struct(crate::types::StructLayoutId { id, .. })) => {
                    self.ctx.struct_layouts.get(id as usize).cloned()
                }
                _ => None,
            },
            ExprKind::Field { object, field, .. } => {
                let base = self.struct_layout_of_expr(object)?;
                let f = base.fields.iter().find(|f| f.name == *field)?;
                self.ctx.struct_of(&f.ty).map(|(_, l)| l.clone())
            }
            _ => None,
        }
    }

    /// Base type name of an indexed object — `"Vec"` for both `rows[i]` and
    /// `self.rows[i]`. Generics are stripped: `Vec<Row>` → `Vec`.
    ///
    pub(crate) fn index_object_base(&self, object: &Expr) -> Option<String> {
        self.type_base_of(object)
    }

    /// The address of `collection[at]`: a Vec element by index, a Map value
    /// by key. Panics the way `v[i]` and `m[k]` do when there's no such
    /// element.
    pub(crate) fn emit_element_slot(&mut self, collection: MirOperand, at: MirOperand, map: bool) -> LocalId {
        let slot = self.builder.alloc_temp(MirType::Ptr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(slot),
            func: if map {
                crate::runtime_ops::map_slot()
            } else {
                crate::runtime_ops::vec_slot()
            },
            args: vec![collection, at],
        }));
        slot
    }

    /// Bind `local` to the element `collection[at]` where it sits, for a
    /// `with` or `for mutate` binding. Writes through it are writes to the
    /// element, and nothing needs putting back: the binding owns nothing, so
    /// leaving the body by any route, a panic included, leaves the collection
    /// whole.
    pub(crate) fn bind_element_in_place(&mut self, local: LocalId, collection: MirOperand, at: MirOperand, map: bool) -> LocalId {
        let slot = self.emit_element_slot(collection.clone(), at, map);
        self.bind_place(local, slot);
        self.placed_locals.insert(local, Some(stmt::ElementHolder { coll: collection, map, slot }));
        slot
    }

    /// Bind `local` to the storage at `addr`, where it sits.
    pub(crate) fn bind_place(&mut self, local: LocalId, addr: LocalId) {
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::BindPlace { dst: local, addr }));
        self.addressed_locals.insert(local);
        self.placed_locals.insert(local, None);
        self.place_addrs.insert(local, addr);
    }

    /// Read `array[at]` into `dst` for a walk over the array. An element that
    /// holds storage (a struct with a `Vec` in it) comes back lent, the way
    /// `rask_vec_get` lends a vector's: read as a plain copy it looked like a
    /// second owner, and releasing it freed what the array still holds. A
    /// plain number is just copied.
    pub(crate) fn read_array_element(&mut self, dst: LocalId, array: LocalId, at: LocalId, elem: &MirType) {
        let elem_size = rask_layout::size_of(elem, self.ctx.target());
        if elem.is_plain_scalar() {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst,
                rvalue: MirRValue::ArrayIndex {
                    base: MirOperand::Local(array),
                    index: MirOperand::Local(at),
                    elem_size,
                    inline: elem.stored_inline_in_array(),
                },
            }));
            return;
        }
        let offset = self.builder.alloc_temp(MirType::I64);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: offset,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Mul,
                left: MirOperand::Local(at),
                right: MirOperand::Constant(MirConst::Int(elem_size as i64)),
            },
        }));
        let slot = self.builder.alloc_temp(MirType::Ptr);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: slot,
            rvalue: MirRValue::BinaryOp {
                op: crate::operand::BinOp::Add,
                left: MirOperand::Local(array),
                right: MirOperand::Local(offset),
            },
        }));
        let place = self.builder.alloc_temp(elem.clone());
        self.bind_place(place, slot);
        // The walk reads a copy of the bytes, still lent: anything that
        // retains it (a pair built around it) retains its own copy, not the
        // array's slot.
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst,
            rvalue: MirRValue::Use(MirOperand::Local(place)),
        }));
    }

    /// Hand an `Ordering` back as its tag when the function is declared to
    /// return a plain integer.
    ///
    /// That combination means a comparator closure: `rask_vec_sort_by`'s C
    /// adapter reads the return as a number and tests it against zero, so
    /// returning the aggregate handed it a stack address and `sort_by` sorted
    /// by address — a different order run to run. The tag is exactly what
    /// crossed this boundary before `Ordering` had a layout (#729).
    ///
    /// Applied at the return terminator rather than at the closure's tail
    /// expression, because `|a, b| { return a.compare(b) }` reaches the same
    /// boundary through an explicit `return`.
    fn ordering_return_as_tag(&mut self, value: Option<MirOperand>) -> Option<MirOperand> {
        if *self.builder.ret_ty() != MirType::I64 {
            return value;
        }
        let Some(MirOperand::Local(id)) = value else { return value };
        let Some(ty) = self.builder.local_type(id) else { return value };
        if !self.is_ordering_ty(&ty) {
            return value;
        }
        let tag = self.emit_ordering_tag_i64(MirOperand::Local(id));
        Some(MirOperand::Local(tag))
    }

    /// The type a `return` from here hands back: the function's, which in the
    /// body of a `for` over a sequence isn't the builder's. That body is the
    /// yield closure, and its own return type is `bool`.
    pub(crate) fn return_ty(&self) -> MirType {
        self.inline_return_target
            .as_ref()
            .and_then(|t| t.2.clone())
            .unwrap_or_else(|| self.builder.ret_ty().clone())
    }

    /// What an empty `return` hands back: nothing from a `void` function, and
    /// an Ok built here from a `void or E` one. Codegen used to fill the Ok
    /// in when it met a return with no value, so every other reader of MIR
    /// (the inliner, miri) saw a result function return nothing (#1555).
    pub(crate) fn empty_return_value(&mut self) -> Option<MirOperand> {
        let ret_ty = self.return_ty();
        if !matches!(&ret_ty, MirType::Result { ok, .. } if matches!(ok.as_ref(), MirType::Void)) {
            return None;
        }
        let slot = self.fresh_aggregate(ret_ty.clone());
        // The tag and a zeroed origin, so the caller's copy of the whole slot
        // carries no stale bytes.
        self.store_wrapper_tag(slot, &ret_ty, rask_mono::runtime_abi::RASK_TAG_PRESENT);
        Some(MirOperand::Local(slot))
    }

    /// Terminate the current block as a function return.
    ///
    /// One place, because there are four of them — `return`, `try`'s error path
    /// (twice), and the implicit tail — and each one has to run the same exits:
    /// the ensure chain.
    ///
    /// In a `for` over a sequence the value goes where the body's `return`
    /// statements put theirs, and the yield stops with the flag raised. A plain
    /// `Return` there answered the yield instead: `try` in the loop body ended
    /// the loop and the function carried on as if it had succeeded.
    /// Is the code being lowered compile-time code, where a `comptime if` is
    /// an `if` and a `comptime` block its statements: the program the fold
    /// runs, or a `comptime func`'s body.
    pub(crate) fn runs_while_compiling(&self) -> bool {
        self.ctx.comptime_inline || self.comptime_body
    }

    pub(crate) fn terminate_return(&mut self, value: Option<MirOperand>) {
        if let Some((dst, cont, Some(_))) = self.inline_return_target.clone() {
            if let Some(val) = value {
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst,
                    rvalue: MirRValue::Use(val),
                }));
            }
            // The body's own `ensure`s run on the way out (#2756).
            self.emit_scope_cleanup(0);
            self.raise_seq_exit();
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: cont }));
            return;
        }
        let value = self.ordering_return_as_tag(value);
        if self.ensure_stack.is_empty() {
            self.builder
                .terminate(MirTerminator::dummy(MirTerminatorKind::Return { value }));
        } else {
            self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::CleanupReturn {
                value,
                cleanup_chain: self.cleanup_chain(),
            }));
        }
    }

    /// Raise a sequence loop's flag: the body asked to leave the enclosing
    /// function. A moved variable needs no per-exit record here: a `return`
    /// that hands a frame variable on takes it through the capture
    /// (`take_through_address`), which zeroes the frame's slot, so the frame's
    /// usual frees find nothing left on that exit and the whole value on any
    /// other.
    pub(crate) fn raise_seq_exit(&mut self) {
        let Some(exits) = self.seq_exits.as_ref() else { return };
        let flag = exits.flag;
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: flag,
            rvalue: MirRValue::Use(MirOperand::Constant(crate::operand::MirConst::Int(1))),
        }));
    }

    /// `break lbl` or `continue lbl` inside a sequence loop's body, naming a
    /// loop outside it. The body is a yield closure, so the loop is in another
    /// function: raise the flag with this exit's code and stop the sequence.
    /// The frame running the loop reads the code once the sequence returns and
    /// does the exit there, which repeats this when that frame is itself a
    /// sequence body (#2134).
    fn leave_sequence_body(&mut self, label: &str, is_continue: bool) -> Result<(), LoweringError> {
        let Some(exits) = self.seq_exits.as_mut() else {
            return Err(LoweringError::InvalidConstruct(format!("No loop with label '{}'", label)));
        };
        let key = (label.to_string(), is_continue);
        let index = match exits.outer.iter().position(|e| *e == key) {
            Some(i) => i,
            None => {
                exits.outer.push(key);
                exits.outer.len() - 1
            }
        };
        let (flag, stop_block) = (exits.flag, exits.stop_block);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: flag,
            rvalue: MirRValue::Use(MirOperand::Constant(crate::operand::MirConst::Int(
                OUTER_EXIT_BASE + index as i64,
            ))),
        }));
        // Ensures written inside the body run here; the enclosing frame's own
        // run when it does the exit.
        self.emit_scope_cleanup(0);
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: stop_block }));
        let dead_block = self.builder.create_block();
        self.builder.switch_to_block(dead_block);
        Ok(())
    }

    /// A value the fold computed, as a MIR value of the type its bytes were
    /// written in.
    ///
    /// - A string is a string literal (`FoldedForm::Text`).
    /// - A list or a map is built from its elements into a collection the use
    ///   owns.
    /// - Anything else is its bytes: a scalar is loaded, an aggregate copied
    ///   out, so changing the copy leaves the constant alone.
    ///
    /// `at` is the expression being lowered, where a map's key `hash`/`eq`
    /// are recorded.
    pub(crate) fn load_folded(
        &mut self,
        folded: &FoldedNode,
        at: NodeId,
    ) -> Result<(MirOperand, MirType), LoweringError> {
        let Some(meta) = self.ctx.folded.data.get(&folded.symbol) else {
            return Err(LoweringError::InvalidConstruct(format!(
                "folded value `{}` has no data", folded.symbol
            )));
        };
        if meta.form == FoldedForm::Text {
            let text = String::from_utf8(meta.bytes.clone()).map_err(|_| {
                LoweringError::InvalidConstruct(format!("folded string `{}` isn't UTF-8", folded.symbol))
            })?;
            return Ok((MirOperand::Constant(MirConst::String(text)), MirType::Buffer));
        }
        // An aggregate's data is named as a value of its own type, so the
        // copy below is a copy between two of them. Named as a bare address,
        // an optional or a result read it as a payload and wrapped it:
        // `by: (func(i64) -> i64)? = none` arrived as `Some(<address>)`.
        let in_place = meta.form == FoldedForm::Value && folded.ty.passed_by_address();
        let data = self.builder.alloc_temp(if in_place { folded.ty.clone() } else { MirType::Ptr });
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::GlobalRef {
            dst: data,
            name: folded.symbol.clone(),
        }));
        match meta.form {
            FoldedForm::List => {
                // The vector is told what it holds so what it hands out is
                // retained and released like one.
                let elem_desc = meta.elem.clone().unwrap_or(MirType::I64);
                let elem_size = rask_layout::size_of(&elem_desc, self.ctx.target()) as i64;
                let vec_ty = MirType::Container(crate::types::ContainerKind::Vec);
                let vec_local = self.builder.alloc_temp(vec_ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(vec_local),
                    func: FunctionRef::keeping("rask_vec_from_static", &[0]).handing_back("rask_vec_free"),
                    args: vec![
                        MirOperand::Local(data),
                        MirOperand::Constant(MirConst::Int(meta.elem_count as i64)),
                        MirOperand::Constant(MirConst::Int(elem_size)),
                        crate::elem_strs::elem(elem_desc),
                    ],
                }));
                Ok((MirOperand::Local(vec_local), vec_ty))
            }
            FoldedForm::Map => {
                // An empty map has no first entry to read the key and value
                // types off, and holds nothing that could tell the
                // difference, so any pair will do for one.
                let (k, v) = meta.map_types.clone().unwrap_or((MirType::I64, MirType::I64));
                self.build_comptime_map(data, meta.elem_count, k, v, at)
            }
            FoldedForm::Value | FoldedForm::Text => {
                let value = self.builder.alloc_temp(folded.ty.clone());
                let rvalue = if in_place {
                    // One aggregate assigned from another copies its bytes,
                    // so the use owns a copy and the data stays as it was.
                    MirRValue::Use(MirOperand::Local(data))
                } else {
                    MirRValue::Deref(MirOperand::Local(data))
                };
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: value, rvalue }));
                Ok((MirOperand::Local(value), folded.ty.clone()))
            }
        }
    }

    /// The `T` in a declared `Owned<T>`, or `None` if the type isn't one.
    ///
    /// `Owned<T>` is the only box whose slot holds a pointer to a value the
    /// program otherwise treats as a plain `T` (OW5) — the rest of the family is
    /// opaque, reached through `with`. So it's the only one where a store or a
    /// read has to cross the boundary.
    ///
    /// The built-in box is the only `Heap` the checker leaves unresolved. Read
    /// by name, a program's own `struct Heap<T>` in a field was boxed on store
    /// and the box never freed (#2872).
    pub(crate) fn owned_payload(&self, ty: &rask_types::Type) -> Option<rask_types::Type> {
        ty.heap_payload().cloned()
    }

    /// When `callee` names a local holding a function value: the local with
    /// the closure, and what calling it answers. Read off the checker's type
    /// for the callee, so every way of binding a function value is covered at
    /// once. A `mutate` parameter's local is the caller's address, so the
    /// closure is loaded through it, the way any read of the name is.
    pub(crate) fn callable_local(
        &mut self,
        callee: &Expr,
    ) -> Result<Option<(LocalId, MirType, Vec<ParamMode>)>, LoweringError> {
        let ExprKind::Ident(name) = &callee.kind else { return Ok(None) };
        let Some((local, _)) = self.local_at(callee) else { return Ok(None) };
        let Some(ty) = self.ctx.lookup_raw_type(callee.id) else { return Ok(None) };
        let Some((ret, modes)) = self.ctx.callable_sig(&ty, self.ctx.type_names) else { return Ok(None) };
        if self.meta(name).is_some_and(|m| m.scalar_through_ptr.is_some()) {
            let (op, _) = self.lower_expr(callee)?;
            let MirOperand::Local(loaded) = op else { return Ok(None) };
            return Ok(Some((loaded, ret, modes)));
        }
        Ok(Some((local, ret, modes)))
    }

    /// Box a value on its way into a declared `Heap<T>` slot, unless it is a
    /// block already.
    pub(crate) fn box_into_owned_slot(
        &mut self,
        val: MirOperand,
        val_ty: &MirType,
    ) -> MirOperand {
        if matches!(val_ty, MirType::Heap(_)) {
            return val;
        }
        self.box_into_owned(val, val_ty)
    }

    /// Heap-allocate a copy of `val` and hand back the block's address — what
    /// `Heap(…)` means.
    ///
    /// Every payload gets a block. Skipping the allocation for the ones that fit
    /// the slot saved a `malloc` on `Heap(42)` and cost the compiler a second
    /// shape to carry everywhere: what `*b` reads, what `drop(b)` frees and
    /// what a field holds were each answered twice, from a flag on the binding,
    /// and a flag can't cross a carrier (#1234, #1256). The allocation is also
    /// what the source asked for — `Heap(…)` is written where the cost is.
    ///
    /// The block is the payload's own size, written and read at that width:
    /// an `f32` written eight bytes wide and read four comes back 0.
    pub(crate) fn box_into_owned(&mut self, val: MirOperand, val_ty: &MirType) -> MirOperand {
        let width = rask_layout::size_of(val_ty, self.ctx.target());
        let heap = self.builder.alloc_temp(MirType::Heap(Box::new(val_ty.clone())));
        self.builder.push_stmt(alloc_block_for(heap, width, val_ty, self.ctx.target()));
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
            addr: heap,
            offset: 0,
            value: val,
            store_size: width,
            field: None,
        }));
        MirOperand::Local(heap)
    }

    /// An operand as a local, spilling a constant into a temp when it isn't one.
    pub(crate) fn as_local(&mut self, op: MirOperand) -> LocalId {
        match op {
            MirOperand::Local(id) => id,
            _ => {
                let tmp = self.builder.alloc_temp(MirType::I64);
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: tmp,
                    rvalue: MirRValue::Use(op),
                }));
                tmp
            }
        }
    }

    /// What the collection this expression evaluates to holds — element for a
    /// `Vec`, value for a `Map`.
    ///
    /// Tries the checker's type for the expression, then the declared type of a
    /// struct field, then what a `Vec` expression's callee declares. The field
    /// case covers a field node the checker didn't type: the declaration is
    /// all there is to go on.
    pub(crate) fn collection_elem_of_expr(&self, expr: &Expr) -> Option<MirType> {
        self.collection_elem_of_expr_inner(expr)
    }

    /// An element a call takes *out* of this collection, typed so a container
    /// element says which container it is (`MirType::Container`).
    ///
    /// `elem` is what tracking found, which is a bare `Ptr` when lowering
    /// only saw an address. The frame owns what `remove` and friends hand
    /// over, and the free it owes a `Vec<Vec<T>>`'s element is `Vec_free` —
    /// which a bare pointer can't say.
    /// The checker's type first; inside a monomorphized stdlib body it often
    /// has none, and the receiver's written type (substituted by mono) does.
    pub(crate) fn handed_over_elem(&self, collection: &Expr, elem: MirType) -> MirType {
        if elem != MirType::Ptr {
            return elem;
        }
        if let Some(ty) = self.ctx.lookup_raw_type(collection.id) {
            let elems = self
                .ctx
                .lang_args(&ty, rask_types::LangItem::Vec)
                .or_else(|| self.ctx.lang_args(&ty, rask_types::LangItem::Sequence));
            if let Some(rask_types::GenericArg::Type(inner)) = elems.and_then(|a| a.first()) {
                if !matches!(**inner, Type::Var(_)) {
                    return self.ctx.type_to_mir(inner);
                }
            }
        }
        let tracked = match &collection.kind {
            ExprKind::Ident(_) => self.checked_type_of(collection),
            // `v.take_all()` holds what `v` holds.
            ExprKind::MethodCall { object, method, .. } if method == "take_all" => {
                return self.handed_over_elem(object, elem);
            }
            _ => None,
        };
        if let Some(elem) = tracked.as_ref().and_then(|t| self.ctx.vec_elem_mir(t)) {
            return elem;
        }
        elem
    }

    fn collection_elem_of_expr_inner(&self, expr: &Expr) -> Option<MirType> {
        if let Some(ty) = self.ctx.lookup_raw_type(expr.id) {
            if let Some(elem) = self.collection_elem_of_checker_type(&ty) {
                return Some(elem);
            }
        }
        if let Some(elem) = self.checked_type_of(expr).and_then(|ty| self.collection_elem_of_checker_type(&ty)) {
            return Some(elem);
        }
        if let ExprKind::Field { object, field, .. } = &expr.kind {
            if let Some(layout) = self.struct_layout_of_expr(object) {
                if let Some(f) = layout.fields.iter().find(|f| f.name == *field) {
                    if let Some(elem) = self.collection_elem_of_checker_type(&f.ty.clone()) {
                        return Some(elem);
                    }
                }
            }
        }
        // A comptime-built global — `const SQUARES = comptime { … }` — records
        // what it holds alongside its bytes.
        if let ExprKind::Ident(name) = &expr.kind {
            let name = self.ctx.const_key_at(expr.id).unwrap_or(name);
            if let Some(elem) = self.ctx.folded.consts.get(name)
                .and_then(|node| self.ctx.folded.nodes.get(node))
                .and_then(|f| self.ctx.folded.data.get(&f.symbol))
                .and_then(|g| g.elem.clone())
            {
                return Some(elem);
            }
        }
        // A view over a collection holds what the collection holds, so ask the
        // receiver. `for prime in PRIMES.iter()` types as `Vec<?>` — the checker
        // leaves the element a variable — while `PRIMES` itself knows.
        // `values` views a collection; `read`/`write` unwrap a box around
        // one. Either way the receiver is the thing that knows.
        if let ExprKind::MethodCall { object, method, .. } = &expr.kind {
            if matches!(method.as_str(), "values" | "into_iter" | "read" | "write") {
                if let Some(elem) = self.collection_elem_of_expr(object) {
                    return Some(elem);
                }
            }
        }
        self.vec_elem_of_expr(expr)
    }

    pub(crate) fn vec_elem_of_expr(&self, expr: &Expr) -> Option<MirType> {
        if let Some(ty) = self.ctx.lookup_raw_type(expr.id) {
            if let Some(elem) = self.vec_elem_of_checker_type(&ty) {
                return Some(elem);
            }
        }
        match &expr.kind {
            ExprKind::Ident(_) => self
                .checked_type_of(expr)
                .and_then(|t| self.collection_elem_of_checker_type(&t)),
            // A `Vec<T>` field: the struct's declaration is the answer when the
            // checker didn't type the field node.
            ExprKind::Field { object, field, .. } => {
                let layout = self.struct_layout_of_expr(object)?;
                let f = layout.fields.iter().find(|f| f.name == *field)?;
                self.vec_elem_of_checker_type(&f.ty.clone())
            }
            // A call: what the function it runs declares it returns.
            ExprKind::Call { .. } | ExprKind::MethodCall { .. } => {
                self.callee_sig(expr.id).and_then(|s| s.ret_vec_elem.clone())
            }
            _ => None,
        }
    }

    /// Value type of a `Map<K, V>` receiver, for sizing what `get` hands back.
    ///
    /// The checker's type first, then the struct layout for a `self.field`
    /// receiver, then a variable's recorded `Map<K, V>` annotation. Stdlib bodies
    /// carry synthesized node IDs the checker never typed — `Headers.get` calling
    /// `self.entries.get(…)` is exactly that — so the layout path is the one that
    /// answers there.
    pub(crate) fn map_value_mir(&self, receiver: &Expr) -> Option<MirType> {
        fn value_of(ty: &Type, lower: &MirLowerer<'_>) -> Option<MirType> {
            match lower.ctx.lang_args(ty, rask_types::LangItem::Map)?.get(1)? {
                rask_types::GenericArg::Type(v) => Some(lower.ctx.type_to_mir(v)),
            }
        }

        if let Some(ty) = self.ctx.lookup_raw_type(receiver.id) {
            if let Some(v) = value_of(&ty, self) {
                return Some(v);
            }
        }

        match &receiver.kind {
            ExprKind::Field { object, field, .. } => {
                let base_ty = match &object.kind {
                    ExprKind::Ident(name) => self.locals.get(name).map(|(_, t)| t.clone()),
                    _ => None,
                }?;
                let MirType::Struct(crate::types::StructLayoutId { id, .. }) = base_ty else {
                    return None;
                };
                let layout = self.ctx.struct_layouts.get(id as usize)?;
                let f = layout.fields.iter().find(|f| f.name == *field)?;
                value_of(&f.ty, self)
            }
            ExprKind::Ident(name) => {
                let checked = self.meta(name).and_then(|m| m.checked_type.clone())?;
                self.map_kv_of_checker_type(&checked).map(|(_, value)| value)
            }
            _ => None,
        }
    }

    /// Is `ty` a nominal newtype? It has no layout of its own: it is what it
    /// wraps.
    pub(crate) fn is_newtype(&self, ty: &Type) -> bool {
        let (Type::Named(id) | Type::Generic { base: id, .. }) = ty else { return false };
        matches!(self.ctx.type_defs.get(*id), Some(rask_types::TypeDef::NominalAlias { .. }))
    }

    /// Does this expression have the type of a nominal newtype?
    pub(crate) fn expr_is_transparent_newtype(&self, expr: &Expr) -> bool {
        self.ctx.lookup_raw_type(expr.id).is_some_and(|ty| self.is_newtype(&ty))
    }

    /// Lower a nominal newtype construction, `Id(5)`, to the wrapped value
    /// itself. `None` when `node` doesn't build one.
    pub(crate) fn lower_newtype_wrap(
        &mut self,
        node: &Expr,
        inner: Option<&Expr>,
    ) -> Result<Option<TypedOperand>, LoweringError> {
        let Some(ty) = self.ctx.lookup_raw_type(node.id).filter(|t| self.is_newtype(t)) else {
            return Ok(None);
        };
        let Some(inner) = inner else { return Ok(None) };
        let (op, _) = self.lower_expr(inner)?;
        Ok(Some((op, self.ctx.type_to_mir(&ty))))
    }

    /// Method-dispatch prefix for a Struct/Enum MIR type — its layout name.
    /// Lets dispatch mangle `{Type}_{method}` from the concrete MIR type when
    /// the checker left the receiver untyped.
    pub(crate) fn mir_aggregate_prefix(&self, ty: &MirType) -> Option<String> {
        match ty {
            MirType::Struct(StructLayoutId { id, .. }) => self
                .ctx
                .struct_layouts
                .get(*id as usize)
                .map(|l| l.name.clone()),
            MirType::Enum(EnumLayoutId { id, .. }) => self
                .ctx
                .enum_layouts
                .get(*id as usize)
                .map(|l| l.name.clone()),
            _ => None,
        }
    }

    /// How many wrapper layers a type carries, outermost first.
    ///
    /// `i64? or E` is `[Result{err: E}, Option]` over a core of `i64`.
    fn wrapper_layers(ty: &MirType) -> (Vec<WrapLayer>, &MirType) {
        let mut layers = Vec::new();
        let mut cur = ty;
        loop {
            match cur {
                MirType::Option(inner) => {
                    layers.push(WrapLayer::Option);
                    cur = inner;
                }
                MirType::Result { ok, err } => {
                    layers.push(WrapLayer::Result {
                        err: (**err).clone(),
                    });
                    cur = ok;
                }
                _ => return (layers, cur),
            }
        }
    }

    /// An argument coerced into its parameter's type, with the type it has
    /// afterwards. Handing back the type it was written as let a later step
    /// wrap it a second time: `v.try_insert(0, 5)` on a `Vec<i32?>` passed
    /// `Some(Some(5))` truncated to four bytes, and read back as absent.
    ///
    /// `lends`: the parameter only reads it, so a wrapper built around it is a
    /// view of the argument, not its owner (#2147).
    pub(super) fn coerce_arg(
        &mut self,
        op: MirOperand,
        src_ty: MirType,
        dst_ty: &MirType,
        lends: bool,
    ) -> (MirOperand, MirType) {
        let wraps = Self::wrapper_layers(dst_ty).0.len() > Self::wrapper_layers(&src_ty).0.len();
        let site = rask_ast::coercion::CoercionSite::Argument;
        let op = self.wrap_into(site, op, &src_ty, dst_ty, lends);
        (op, if wraps { dst_ty.clone() } else { src_ty })
    }

    /// Wrap `val` into the layers `dst_ty` has and `src_ty` doesn't.
    ///
    /// Every position that can coerce a bare value into a wrapper goes through
    /// here: `return`, a `let` with an annotation, a call argument, a struct
    /// field. Each of those used to carry its own wrap, which is why the depth
    /// they supported disagreed — `return` did one layer plus a hardcoded
    /// `T? or E`, a struct field did exactly one, and codegen's widening did
    /// Option only. Anything at depth 2 landed in whichever gap it happened to
    /// hit: `f32??` truncated its payload, `i64? or E` returned a bare integer
    /// the caller dereferenced, `string??` in a field read back as `none`
    /// (#644, #637, #376, #383).
    ///
    /// Layer count is what's compared, never the payload's own type — an `i32`
    /// literal going into an `i64` payload is still a value that needs wrapping,
    /// and requiring the types to match exactly is what made `return 5` from an
    /// `i64? or E` skip the wrap entirely.
    /// A const's initializer value, wrapped into the type the const declares:
    /// `const W: i64?? = 7` builds both layers, as `let w: i64?? = 7` does.
    fn const_value_as_declared(&mut self, op: MirOperand, ty: MirType, declared: Option<MirType>) -> (MirOperand, MirType) {
        match declared {
            Some(declared) if declared != ty => {
                let op = self.coerce_into_wrapper(rask_ast::coercion::CoercionSite::AnnotatedBinding, op, &ty, &declared);
                (op, declared)
            }
            _ => (op, ty),
        }
    }

    fn coerce_into_wrapper(
        &mut self,
        site: rask_ast::coercion::CoercionSite,
        val: MirOperand,
        src_ty: &MirType,
        dst_ty: &MirType,
    ) -> MirOperand {
        self.wrap_into(site, val, src_ty, dst_ty, false)
    }

    /// `coerce_into_wrapper`, where `lends` says the wrappers built only lend
    /// `val`: the value stays its owner's, and releasing a wrapper would
    /// free it a second time (#2147).
    fn wrap_into(
        &mut self,
        site: rask_ast::coercion::CoercionSite,
        val: MirOperand,
        src_ty: &MirType,
        dst_ty: &MirType,
        lends: bool,
    ) -> MirOperand {
        // A `return` that goes to the error side never reaches here: the
        // checker recorded it (`err_returns`) and the return builds it. What
        // a catch arm hands back has no such record yet, so it still picks
        // the side by type.
        let err_branch_by_type = site == rask_ast::coercion::CoercionSite::CatchArm;

        let (dst_layers, _) = Self::wrapper_layers(dst_ty);
        let (src_layers, _) = Self::wrapper_layers(src_ty);
        // An `i32?` going where an `i64?` belongs widens first (CV1a), so the
        // layers built below hold a payload of the width they say.
        let n_add = dst_layers.len().saturating_sub(src_layers.len());
        let inner_dst = Self::peel_layers(dst_ty, n_add);
        let (val, src_ty) = match self.widen_optional(val.clone(), src_ty, &inner_dst) {
            Some(wide) => (wide, &inner_dst),
            None => (val, src_ty),
        };
        if n_add == 0 {
            return val;
        }

        // A niche option — `Handle<T>?` or `Link<T>?` — is one word: the value
        // itself, with a reserved word for `none`. There's no tag to write, and
        // wrapping anyway built a 16-byte `Some(v)` for an 8-byte slot.
        if matches!(dst_ty, MirType::Option(inner) if inner.is_niche_payload()) {
            return val;
        }

        // An error value at a Result layer is the err side, not a payload to
        // wrap as Ok. Only the outermost added layer can be the one it belongs
        // to, since the layers below it are the ok branch's own shape.
        if err_branch_by_type {
            if let Some(WrapLayer::Result { err }) = dst_layers.first() {
                if src_ty == err {
                    return val;
                }
                // A union member is the err side too, and it is never *equal*
                // to the union — `AErr` against `AErr | BErr` misses. It fell
                // through and got wrapped as Ok, so `return AErr { … }` from an
                // `i64 or (AErr | BErr)` came back to the caller as a success
                // whose value was the error's payload bytes read as an integer
                // (#1013). Not a crash, an answer, which is the worst thing
                // `T or E` can do.
                //
                // The `try` path has always done this — `wrap_union_member` in
                // lower/errors.rs — because propagation goes through a
                // different producer. One shape, two producers, one of them
                // covered.
                if matches!(err, MirType::Union(_)) {
                    if let Some(wrapped) = self.wrap_operand_into_union(&val, src_ty, err) {
                        return wrapped;
                    }
                }
            }
        }

        // A field read wrapped on its way somewhere is still that view: the
        // wrapper goes where the read would have, and is judged the same
        // (`return q.b` from a `T or E` function returns it).
        let carried = match &val {
            MirOperand::Local(l) => self.builder.view(*l).cloned(),
            _ => None,
        };
        // Build inwards-out: the innermost added layer takes the value, each
        // layer above it takes the slot built beneath.
        let mut cur_op = val;
        let mut cur_ty = src_ty.clone();
        for depth in (0..n_add).rev() {
            // `dst_layers[depth]` is the layer being added; everything from
            // there inwards is the type of the slot it builds.
            let layer_ty = Self::peel_layers(dst_ty, depth);
            let slot = self.fresh_aggregate(layer_ty.clone());
            if lends {
                self.builder.note_lent_wrap(slot);
            }
            // Some for an Option, Ok for a Result; a success carries no origin.
            self.store_wrapper_tag(slot, &layer_ty, rask_mono::runtime_abi::RASK_TAG_PRESENT);
            self.store_wrapper_payload(slot, &layer_ty, cur_op, &cur_ty);
            cur_op = MirOperand::Local(slot);
            cur_ty = layer_ty;
        }
        if let (Some(view), MirOperand::Local(slot)) = (carried, &cur_op) {
            self.builder.note_view(*slot, view);
        }
        cur_op
    }

    /// `x == v` where `x` is a `T?` and `v` is a bare `T`: wrap the bare side so
    /// both are optionals, which is the comparison codegen already knows.
    ///
    /// The checker accepts the mixed form and the interpreter answers it by
    /// wrapping, the way every other position auto-wraps a bare value. MIR
    /// emitted a raw compare between a 16-byte optional slot and a scalar
    /// instead, and codegen then read the scalar as an address — so
    /// `let a: bool? = true` then `if a == true` failed Cranelift's verifier
    /// (`load.i8 v10 ; v10 = 1`, loading from the address 1), and the `i64?`
    /// spelling segfaulted at runtime while the interpreter printed the answer
    /// (#834).
    ///
    /// `x == none` is untouched: `none`'s type isn't the payload's, so neither
    /// side matches.
    pub(crate) fn align_optional_compare(
        &mut self,
        op: crate::operand::BinOp,
        left: MirOperand,
        left_ty: &MirType,
        right: MirOperand,
        right_ty: &MirType,
    ) -> OptionalCompare {
        let payload_of = |ty: &MirType| match ty {
            MirType::Option(inner) => Some((**inner).clone()),
            _ => None,
        };
        if payload_of(left_ty).is_none() && payload_of(right_ty).is_none() {
            return OptionalCompare::Operands(left, right);
        }
        // An equality operand is an argument position — `a == v` is `a.eq(v)`
        // after desugaring, and `v` is the argument.
        let site = rask_ast::coercion::CoercionSite::Argument;
        // Numbers of two widths meet at the wider one (CV1a), so `i64? ==
        // i32` and `i32? == i64` both compare as `i64?`, and `f64? == f32` as
        // `f64?`. Matching the payload exactly sent either straight to a raw
        // compare of a 16-byte optional against a scalar, which read the
        // scalar as an address (#1981, #2354).
        let core = |ty: &MirType| payload_of(ty).unwrap_or_else(|| ty.clone());
        let (lc, rc) = (core(left_ty), core(right_ty));
        let shared = if lc == rc {
            lc
        } else if lc.is_int_like() && rc.is_int_like() && lc.is_unsigned() != rc.is_unsigned() {
            return OptionalCompare::Answered(self.compare_optional_by_parts(op, left, left_ty, right, right_ty));
        } else if Self::same_number_family(&lc, &rc) {
            let target = self.ctx.target();
            if rask_layout::size_of(&rc, target) > rask_layout::size_of(&lc, target) { rc } else { lc }
        } else {
            return OptionalCompare::Operands(left, right);
        };
        let wrapper = MirType::Option(Box::new(shared));
        // Comparing only reads: the wrapper lends the bare side (#2147).
        let left = self.wrap_into(site, left, left_ty, &wrapper, true);
        let right = self.wrap_into(site, right, right_ty, &wrapper, true);
        OptionalCompare::Operands(left, right)
    }

    /// `==`/`!=` between a signed and an unsigned integer, at least one side
    /// optional, answered as tags then payloads. No one type holds both
    /// payloads' values (none at all over `u128`), and widening both into the
    /// larger read `-1i32` as `u64::MAX`, so `u64?(u64::MAX) == -1i32` said
    /// true. The payload compare is the bare mixed-sign one, which codegen
    /// answers by value (#2419).
    ///
    /// A `none`'s payload bytes are compared too; the tag test masks out
    /// what that says.
    fn compare_optional_by_parts(
        &mut self,
        op: crate::operand::BinOp,
        left: MirOperand,
        left_ty: &MirType,
        right: MirOperand,
        right_ty: &MirType,
    ) -> MirOperand {
        use crate::operand::BinOp as B;
        let (left_tag, left_val) = self.optional_parts(left, left_ty);
        let (right_tag, right_val) = self.optional_parts(right, right_ty);
        let payloads_equal = self.emit_bool_op(B::Eq, left_val, right_val);
        let zero = || MirOperand::Constant(MirConst::Int(0));
        let equal = match (left_tag, right_tag) {
            (Some(lt), Some(rt)) => {
                let same_tag = self.emit_bool_op(B::Eq, lt.clone(), rt);
                let both_none = self.emit_bool_op(B::Ne, lt, zero());
                let parts_agree = self.emit_bool_op(B::Or, both_none, payloads_equal);
                self.emit_bool_op(B::And, same_tag, parts_agree)
            }
            (Some(tag), None) | (None, Some(tag)) => {
                let present = self.emit_bool_op(B::Eq, tag, zero());
                self.emit_bool_op(B::And, present, payloads_equal)
            }
            (None, None) => payloads_equal,
        };
        if !matches!(op, B::Ne) {
            return equal;
        }
        let dst = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst,
            rvalue: MirRValue::UnaryOp { op: crate::operand::UnaryOp::Not, operand: equal },
        }));
        MirOperand::Local(dst)
    }

    /// The tag (0 is present) and payload of a tagged optional; a bare value
    /// has no tag and is its own payload.
    fn optional_parts(&mut self, val: MirOperand, ty: &MirType) -> (Option<MirOperand>, MirOperand) {
        let MirType::Option(inner) = ty else { return (None, val) };
        let val = match val {
            MirOperand::Local(_) => val,
            other => {
                let tmp = self.builder.alloc_temp(ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: tmp,
                    rvalue: MirRValue::Use(other),
                }));
                MirOperand::Local(tmp)
            }
        };
        let tag = self.emit_option_tag(&val, None);
        let payload = self.emit_option_payload(val, (**inner).clone(), false);
        (Some(MirOperand::Local(tag)), MirOperand::Local(payload))
    }

    fn emit_bool_op(&mut self, op: crate::operand::BinOp, left: MirOperand, right: MirOperand) -> MirOperand {
        let dst = self.builder.alloc_temp(MirType::Bool);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst,
            rvalue: MirRValue::BinaryOp { op, left, right },
        }));
        MirOperand::Local(dst)
    }

    /// Both integers or both floats: a pair where the narrower widens into
    /// the wider without a written conversion (CV1a).
    fn same_number_family(a: &MirType, b: &MirType) -> bool {
        (a.is_int_like() && b.is_int_like()) || (a.is_float() && b.is_float())
    }

    /// An optional over a narrower number rebuilt over the wider one `dst`
    /// asks for, at any depth (`i32??` into `i64??`): the tag copied, the
    /// payload widened. `None` when nothing needs converting.
    ///
    /// A `none`'s payload bytes are copied through the cast too; nothing reads
    /// them.
    fn widen_optional(&mut self, val: MirOperand, src_ty: &MirType, dst_ty: &MirType) -> Option<MirOperand> {
        let (MirType::Option(src_inner), MirType::Option(dst_inner)) = (src_ty, dst_ty) else { return None };
        if src_inner.is_niche_payload() || dst_inner.is_niche_payload() {
            return None;
        }
        let (src_layers, src_core) = Self::wrapper_layers(src_ty);
        let (dst_layers, dst_core) = Self::wrapper_layers(dst_ty);
        let all_options = |l: &[WrapLayer]| l.iter().all(|w| matches!(w, WrapLayer::Option));
        if src_layers.len() != dst_layers.len()
            || !all_options(&src_layers)
            || !all_options(&dst_layers)
            || !Self::same_number_family(&src_core, &dst_core)
            || src_core == dst_core
        {
            return None;
        }
        let tag = self.builder.alloc_temp(MirType::U8);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: tag,
            rvalue: MirRValue::EnumTag { value: val.clone() },
        }));
        let payload = self.builder.alloc_temp((**src_inner).clone());
        let rvalue = self.payload_field(val, src_ty, src_inner);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: payload, rvalue }));
        let payload = MirOperand::Local(payload);
        let inner = match self.widen_optional(payload.clone(), src_inner, dst_inner) {
            Some(wide) => wide,
            None if src_inner.is_int_like() => self.widen_operand(payload, dst_inner),
            None => payload,
        };
        let slot = self.builder.alloc_temp(dst_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
            addr: slot,
            offset: rask_types::abi::TAG_OFFSET,
            value: MirOperand::Local(tag),
            store_size: rask_types::abi::TAG_BYTES,
            field: None,
        }));
        self.store_wrapper_payload(slot, dst_ty, inner, dst_inner);
        Some(MirOperand::Local(slot))
    }

    /// Write a `T?`'s, a `T or E`'s or a union's tag (a union's member index),
    /// one byte at the front. A `T or E`'s origin is zeroed with it: a success,
    /// and an error made here rather than propagated, come from nowhere.
    /// A temporary a value is built into, field by field. The value starts
    /// here: the release pass takes the slot for a value of its own, so what
    /// the stores put in it (an error's box, a payload's strings) is released
    /// with it rather than left to whoever reads it.
    pub(crate) fn fresh_aggregate(&mut self, ty: MirType) -> LocalId {
        let slot = self.builder.alloc_temp(ty);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local: slot }));
        slot
    }

    pub(crate) fn store_wrapper_tag(&mut self, slot: LocalId, wrapper_ty: &MirType, tag: i64) {
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
            addr: slot,
            offset: rask_types::abi::TAG_OFFSET,
            value: MirOperand::Constant(MirConst::Int(tag)),
            store_size: rask_types::abi::TAG_BYTES,
            field: None,
        }));
        if matches!(wrapper_ty, MirType::Result { .. }) {
            self.zero_result_origin(slot);
        }
    }

    /// A scalar operand converted to `slot`'s type when the two differ in
    /// width or register class, for a store into a slot of that type. A
    /// narrower value stored as is leaves the bytes above it holding whatever
    /// was there.
    ///
    /// Only a real change converts. A handle typed `i64` going into a `ptr`
    /// slot is the same word, and copying it through a temporary hid the move
    /// from the ownership pass, which then dropped the handle on the way out:
    /// `os.signals` handed back a receiver it had already freed.
    pub(crate) fn to_slot_width(&mut self, value: MirOperand, slot: &MirType) -> MirOperand {
        let have = match &value {
            MirOperand::Local(id) => self.builder.local_type(*id),
            _ => None,
        };
        match have {
            Some(have)
                if !have.passed_by_address()
                    && !slot.passed_by_address()
                    && rask_layout::size_of(&have, self.ctx.target()) > 0
                    && rask_layout::size_of(slot, self.ctx.target()) > 0
                    && (rask_layout::size_of(&have, self.ctx.target()) != rask_layout::size_of(slot, self.ctx.target()) || have.is_float() != slot.is_float()) =>
            {
                let converted = self.builder.alloc_temp(slot.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: converted,
                    rvalue: MirRValue::Cast { value, target_ty: slot.clone() },
                }));
                MirOperand::Local(converted)
            }
            _ => value,
        }
    }

    /// A scalar going into a runtime container's slot, as a local of the
    /// slot's own type: the runtime copies the slot's width out of it, so the
    /// value has to be that wide and in that register class. A constant has
    /// no type of its own until it lands in one. Anything passed by address
    /// already is its storage.
    pub(crate) fn as_slot_value(&mut self, value: MirOperand, slot: &MirType) -> MirOperand {
        if slot.passed_by_address() || rask_layout::size_of(slot, self.ctx.target()) == 0 {
            return value;
        }
        match value {
            MirOperand::Constant(c) => {
                let typed = self.builder.alloc_temp(slot.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: typed,
                    rvalue: MirRValue::Use(MirOperand::Constant(c)),
                }));
                MirOperand::Local(typed)
            }
            local => self.to_slot_width(local, slot),
        }
    }

    /// Read element `i` of a tuple whose elements are `fields`, saying where
    /// it sits and how big it is. The release pass needs both to empty just
    /// that element when it's handed on: a read without them made
    /// `let (_, b) = t; return b` count all of `t` as handed on, and the `_`
    /// part was never released (#2183).
    pub(crate) fn tuple_part(&self, base: MirOperand, fields: &[MirType], i: usize) -> MirRValue {
        let target = self.ctx.target();
        match fields.get(i) {
            Some(elem) => MirRValue::Field {
                base,
                field_index: i as u32,
                byte_offset: Some(rask_layout::tuple_offsets(fields, target)[i]),
                access: FieldAccess::for_field(elem, rask_layout::size_of(elem, target)),
            },
            None => MirRValue::Field { base, field_index: i as u32, byte_offset: None, access: FieldAccess::Word },
        }
    }

    /// The arguments `Map_entries` takes for a `Map<key, val>`: the map, then
    /// where a value sits in an entry and how big an entry is. An entry is a
    /// `(key, value)` tuple, read by the same code that reads any tuple, so
    /// its layout comes from `tuple_offsets` rather than the runtime's guess:
    /// it used to put the value at the next eight-byte boundary, and a
    /// `Map<i32, i32>` read each value four bytes early.
    pub(crate) fn map_entries_args(&self, map: MirOperand, key: &MirType, val: &MirType) -> Vec<MirOperand> {
        let fields = [key.clone(), val.clone()];
        let value_offset = rask_layout::tuple_offsets(&fields, self.ctx.target())[1];
        let entry_size = rask_layout::size_of(&MirType::Tuple(fields.to_vec()), self.ctx.target());
        vec![
            map,
            MirOperand::Constant(MirConst::Int(value_offset as i64)),
            MirOperand::Constant(MirConst::Int(entry_size as i64)),
        ]
    }

    /// The entries of a `Map<key, val>` as a fresh Vec of `(key, value)`
    /// tuples. The Vec is the caller's to free, but its items are shallow
    /// copies that point into the map's own keys and values, so the call is
    /// marked as pointing into its argument: liveness keeps the map alive while
    /// the entries are in use. Without that, a struct holding the map was
    /// released at its last read, the `.lists` that fed this call, and walking
    /// the entries read freed vectors.
    pub(crate) fn emit_map_entries(&mut self, map: MirOperand, key: &MirType, val: &MirType) -> LocalId {
        let entries = self.builder.alloc_temp(MirType::Container(crate::types::ContainerKind::Vec));
        let args = self.map_entries_args(map, key, val);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(entries),
            func: FunctionRef {
                points_into_args: true,
                ..FunctionRef::borrowing("rask_map_entries").handing_back("rask_vec_free")
            },
            args,
        }));
        entries
    }

    /// Fill `slot`, a local holding a `T?`, with a present `value`. A niche
    /// option is its payload, so the value is the whole of it.
    ///
    /// A wrapper option is written tag and payload apart, so it starts with a
    /// `ZeroAggregate`, as a struct literal does: that is where a new value
    /// begins, and what the release pass reads as one. Without it, the
    /// accumulator `reduce` refills each turn was never a value of the frame's,
    /// and every partial result it replaced leaked.
    pub(crate) fn fill_present(&mut self, slot: LocalId, value: MirOperand) {
        let ty = self.builder.local_type(slot).expect("an option slot has a type");
        let MirType::Option(inner) = &ty else {
            panic!("fill_present on a {ty:?}, not an option");
        };
        if rask_layout::wrapper_of(&ty, self.ctx.target()).is_none() {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: slot,
                rvalue: MirRValue::Use(value),
            }));
            return;
        }
        let inner = (**inner).clone();
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local: slot }));
        self.store_wrapper_tag(slot, &ty, rask_mono::runtime_abi::RASK_TAG_PRESENT);
        self.store_wrapper_payload(slot, &ty, value, &inner);
    }

    /// Fill `slot`, a local holding a `T?`, with `none`.
    pub(crate) fn fill_absent(&mut self, slot: LocalId) {
        let ty = self.builder.local_type(slot).expect("an option slot has a type");
        if rask_layout::wrapper_of(&ty, self.ctx.target()).is_some() {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ZeroAggregate { local: slot }));
            self.store_wrapper_tag(slot, &ty, rask_mono::runtime_abi::RASK_TAG_ABSENT);
            return;
        }
        let sentinel = ty.niche_none().expect("an option with no layout is a niche");
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
            dst: slot,
            rvalue: MirRValue::Use(MirOperand::Constant(MirConst::Int(sentinel))),
        }));
    }

    /// Clear a `T or E`'s origin: no source line, no file.
    pub(crate) fn zero_result_origin(&mut self, slot: LocalId) {
        for (offset, size) in [
            (rask_types::abi::RESULT_ORIGIN_LINE_OFFSET, rask_types::abi::RESULT_ORIGIN_LINE_BYTES),
            (rask_types::abi::RESULT_ORIGIN_FILE_OFFSET, 8),
        ] {
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
                addr: slot,
                offset,
                value: MirOperand::Constant(MirConst::Int(0)),
                store_size: size,
                field: None,
            }));
        }
    }

    /// Write a wrapper's payload at its offset, as the side it fills: a scalar
    /// converted to that side's type, an aggregate copied whole. `value_ty` is
    /// the value's own type, which says which side of a `T or E` it is.
    pub(crate) fn store_wrapper_payload(
        &mut self,
        slot: LocalId,
        wrapper_ty: &MirType,
        value: MirOperand,
        value_ty: &MirType,
    ) {
        let arm = match wrapper_ty {
            MirType::Option(inner) => (**inner).clone(),
            MirType::Result { ok, err } => {
                if value_ty == &**err {
                    (**err).clone()
                } else {
                    (**ok).clone()
                }
            }
            _ => value_ty.clone(),
        };
        let size = self.aggregate_size(&arm);
        if size == 0 {
            return;
        }
        // `let opt: i64? = big` with `big: u32` (CV1a): stored at its own
        // width into an 8-byte payload, it left four bytes of whatever was
        // there above the value.
        let value = self.to_slot_width(value, &arm);
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Store {
            addr: slot,
            offset: rask_layout::payload_offset_of(wrapper_ty, self.ctx.target()),
            value,
            store_size: size,
            field: None,
        }));
    }

    /// `ty` with `n` of its outermost wrapper layers removed.
    fn peel_layers(ty: &MirType, n: usize) -> MirType {
        let mut cur = ty;
        for _ in 0..n {
            match cur {
                MirType::Option(inner) => cur = inner,
                MirType::Result { ok, .. } => cur = ok,
                _ => break,
            }
        }
        cur.clone()
    }

    /// Current cleanup chain in LIFO order (last-registered ensure runs first).
    fn cleanup_chain(&self) -> Vec<BlockId> {
        self.ensure_stack.iter().rev().copied().collect()
    }

    /// Inline loop-scoped ensure cleanup at break/continue/iteration-end.
    /// Copies statements from ensures registered after `depth` in LIFO order.
    /// For simple ensures (Unreachable terminator): copies statements inline.
    /// For branching ensures (`catch` handler): creates block copies at the exit point.
    /// C1/C2: `expr` has just been lowered. If it consumes a binding an
    /// `ensure` in scope cleans up, the checker said so
    /// (`MirContext::ensure_cancels`, from `rask_check::ensure_cancels`): set that ensure's flag now, so it
    /// stands down.
    ///
    /// Now, and not when the enclosing statement ends. A consuming call owns
    /// its receiver from the moment it is made, whatever it returns, and code
    /// can leave between the call and the end of the statement: `let v =
    /// h.join() catch e => { return -1 }` returns from the catch arm with the
    /// handle already freed by `join`.
    ///
    /// Which expressions consume is the checker's answer, not this one's. Lowering used to work it out again from the callee's declared
    /// signature and a list of shapes, which missed a `take` argument passed
    /// through a function value (#1989), the root of `w.take().close()`
    /// (#1992) and any value that isn't a resource (#1978).
    pub(super) fn mark_consumed_by(&mut self, expr: &rask_ast::expr::Expr) {
        // A closure is marked where it is built, whichever way it got there.
        if matches!(expr.kind, rask_ast::expr::ExprKind::Closure { .. }) {
            return;
        }
        self.mark_consumed_at(expr.id);
    }

    pub(super) fn mark_consumed_at(&mut self, id: rask_ast::NodeId) {
        let Some(ensures) = self.ctx.ensure_cancels.get(&id) else { return };
        for ensure in ensures {
            if let Some(flag) = self.ensure_flags.get(ensure) {
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::ResourceConsume { resource_id: *flag }));
            }
        }
    }

    /// True for types whose MIR value is a single 8-byte pointer to the live
    /// data — an aggregate's stack address, or a heap pointer (Vec/Map/String).
    /// Capturing such a value by value is capture-by-reference: the ensure hook
    /// sees later mutations (U2). Scalars are excluded (a value copy would go
    /// stale), as are fat pointers (an interface object — 16 bytes, doesn't fit an
    /// 8-byte env slot).
    /// Collect every name this body reassigns. Walks closure and task bodies
    /// too: a closure writing an outer name reassigns it just the same.
    pub(crate) fn collect_reassigned(body: &[rask_ast::stmt::Stmt]) -> std::collections::HashSet<String> {
        let mut out = std::collections::HashSet::new();
        for stmt in body {
            Self::scan_reassigned_stmt(stmt, &mut out, false);
        }
        out
    }

    /// The same, without `p = p.add(n)` and the other steps a raw pointer takes
    /// from itself. A pointer only ever reassigned that way stays in the block
    /// it started in, so it keeps its bounds check (mem.unsafe/PT7).
    pub(crate) fn collect_reassigned_apart_from_pointer_steps(
        body: &[rask_ast::stmt::Stmt],
    ) -> std::collections::HashSet<String> {
        let mut out = std::collections::HashSet::new();
        for stmt in body {
            Self::scan_reassigned_stmt(stmt, &mut out, true);
        }
        out
    }

    /// `p = p.add(n)`, `p = unsafe p.sub(1)`: the value is `p` moved along by
    /// pointer arithmetic or a cast.
    fn is_pointer_step(name: &str, value: &Expr) -> bool {
        let mut cur = value;
        loop {
            match &cur.kind {
                ExprKind::Unsafe { body } if body.len() == 1 => match &body[0].kind {
                    rask_ast::stmt::StmtKind::Expr(e) => cur = e,
                    _ => return false,
                },
                ExprKind::MethodCall { object, method, .. }
                    if matches!(method.as_str(), "add" | "sub" | "offset" | "cast") =>
                {
                    cur = object
                }
                ExprKind::Ident(n) => return n == name && !std::ptr::eq(cur, value),
                _ => return false,
            }
        }
    }

    fn note_place(place: &Expr, out: &mut std::collections::HashSet<String>) {
        // The root of the place is what gets rebound. `s.f = 1` mutates through
        // `s` without changing what `s` points at, but counting it costs only
        // precision, and precision here only ever means "hook not reified".
        let mut cur = place;
        loop {
            match &cur.kind {
                ExprKind::Ident(name) => {
                    out.insert(name.clone());
                    return;
                }
                ExprKind::Field { object, .. }
                | ExprKind::OptionalField { object, .. }
                | ExprKind::Index { object, .. }
                | ExprKind::DynamicField { object, .. } => cur = object,
                _ => return,
            }
        }
    }

    /// The expressions and nested bodies directly under a statement.
    ///
    /// One enumeration, three questions asked of it: which names this body
    /// reassigns, which names its `ensure`s read, and where the `ensure`s are.
    /// Keeping them on one walker is what stops the three drifting apart as
    /// statement kinds are added.
    fn stmt_children(
        stmt: &rask_ast::stmt::Stmt,
    ) -> (Vec<&Expr>, Vec<&Vec<rask_ast::stmt::Stmt>>) {
        use rask_ast::stmt::StmtKind as SK;
        let mut kids: Vec<&Expr> = Vec::new();
        let mut bodies: Vec<&Vec<rask_ast::stmt::Stmt>> = Vec::new();
        match &stmt.kind {
            SK::Assign { target, value, .. } => {
                kids.push(target);
                kids.push(value);
            }
            SK::Let { init, .. } | SK::Mut { init, .. } => kids.push(init),
            SK::LetTuple { init, .. } | SK::MutTuple { init, .. } => kids.push(init),
            SK::LetPattern { init, else_branch, .. } => {
                kids.push(init);
                kids.extend(else_branch.as_deref());
            }
            SK::Expr(e) | SK::Return(Some(e)) => kids.push(e),
            SK::Break { value: Some(e), .. } => kids.push(e),
            SK::While { cond, body, .. } => {
                kids.push(cond);
                bodies.push(body);
            }
            SK::WhileLet { expr, body, .. } => {
                kids.push(expr);
                bodies.push(body);
            }
            SK::For { iter, body, .. } | SK::ComptimeFor { iter, body, .. } => {
                kids.push(iter);
                bodies.push(body);
            }
            SK::Loop { body, .. } | SK::Comptime(body) => bodies.push(body),
            SK::Ensure { body, catch_handler } => {
                bodies.push(body);
                if let Some((_, handler)) = catch_handler {
                    bodies.push(handler);
                }
            }
            _ => {}
        }
        (kids, bodies)
    }

    fn scan_reassigned_stmt(
        stmt: &rask_ast::stmt::Stmt,
        out: &mut std::collections::HashSet<String>,
        skip_steps: bool,
    ) {
        use rask_ast::stmt::StmtKind as SK;
        // The one thing a statement says on its own: an assignment rebinds the
        // root of its target. Everything else is in the children.
        if let SK::Assign { target, value, .. } = &stmt.kind {
            let step = skip_steps
                && matches!(&target.kind, ExprKind::Ident(n) if Self::is_pointer_step(n, value));
            if !step {
                Self::note_place(target, out);
            }
        }
        let (kids, bodies) = Self::stmt_children(stmt);
        for k in kids {
            Self::scan_reassigned_expr(k, out, skip_steps);
        }
        for b in bodies {
            Self::scan_reassigned_body(b, out, skip_steps);
        }
    }

    /// Every name read inside an `ensure` in this body, nested scopes included.
    ///
    /// An over-approximation on purpose: it collects every identifier the ensure
    /// mentions, bound or not, because the cost of a false positive is one
    /// scalar getting a stack cell it didn't need, and the cost of a miss is an
    /// ensure that silently doesn't run on a panic.
    pub(crate) fn collect_ensure_reads(
        body: &[rask_ast::stmt::Stmt],
    ) -> std::collections::HashSet<String> {
        let mut out = std::collections::HashSet::new();
        Self::find_ensures_body(body, &mut out);
        out
    }

    fn find_ensures_body(
        body: &[rask_ast::stmt::Stmt],
        out: &mut std::collections::HashSet<String>,
    ) {
        use rask_ast::stmt::StmtKind as SK;
        for stmt in body {
            if let SK::Ensure { body, catch_handler } = &stmt.kind {
                Self::note_idents_body(body, out);
                if let Some((_, handler)) = catch_handler {
                    Self::note_idents_body(handler, out);
                }
            }
            // Nested scopes can hold their own ensures.
            let (kids, bodies) = Self::stmt_children(stmt);
            for k in kids {
                Self::find_ensures_expr(k, out);
            }
            for b in bodies {
                Self::find_ensures_body(b, out);
            }
        }
    }

    fn find_ensures_expr(expr: &Expr, out: &mut std::collections::HashSet<String>) {
        let (kids, bodies) = Self::expr_children(expr);
        for k in kids {
            Self::find_ensures_expr(k, out);
        }
        for b in bodies {
            Self::find_ensures_body(b, out);
        }
    }

    fn note_idents_body(
        body: &[rask_ast::stmt::Stmt],
        out: &mut std::collections::HashSet<String>,
    ) {
        for stmt in body {
            let (kids, bodies) = Self::stmt_children(stmt);
            for k in kids {
                Self::note_idents_expr(k, out);
            }
            for b in bodies {
                Self::note_idents_body(b, out);
            }
        }
    }

    fn note_idents_expr(expr: &Expr, out: &mut std::collections::HashSet<String>) {
        if let ExprKind::Ident(name) = &expr.kind {
            out.insert(name.clone());
        }
        let (kids, bodies) = Self::expr_children(expr);
        for k in kids {
            Self::note_idents_expr(k, out);
        }
        for b in bodies {
            Self::note_idents_body(b, out);
        }
    }

    fn scan_reassigned_body(
        body: &[rask_ast::stmt::Stmt],
        out: &mut std::collections::HashSet<String>,
        skip_steps: bool,
    ) {
        for stmt in body {
            Self::scan_reassigned_stmt(stmt, out, skip_steps);
        }
    }

    /// The sub-expressions and nested bodies directly under an expression.
    fn expr_children(expr: &Expr) -> (Vec<&Expr>, Vec<&Vec<rask_ast::stmt::Stmt>>) {
        let mut kids: Vec<&Expr> = Vec::new();
        let mut bodies: Vec<&Vec<rask_ast::stmt::Stmt>> = Vec::new();
        match &expr.kind {
            // A callee that can write its argument rebinds the caller's local.
            ExprKind::Call { func, args } => {
                kids.push(func);
                for a in args {
                    kids.push(&a.expr);
                }
            }
            ExprKind::MethodCall { object, args, .. } => {
                kids.push(object);
                for a in args {
                    kids.push(&a.expr);
                }
            }
            // OPT32: `take <place>` leaves `none` behind — a write to the place.
            ExprKind::Take { place } => kids.push(place),
            ExprKind::Binary { left, right, .. } => {
                kids.push(left);
                kids.push(right);
            }
            ExprKind::Unary { operand, .. } => kids.push(operand),
            ExprKind::Field { object, .. } | ExprKind::OptionalField { object, .. } => kids.push(object),
            ExprKind::IsPresent { expr: inner, .. }
            | ExprKind::Cast { expr: inner, .. }
            | ExprKind::Convert { expr: inner, .. }
            | ExprKind::IsPattern { expr: inner, .. }
            | ExprKind::Try { expr: inner } => kids.push(inner),
            ExprKind::Unwrap { expr: inner, message, .. } => {
                kids.push(inner);
                kids.extend(message.iter().map(|m| m.as_ref()));
            }
            ExprKind::DynamicField { object, field_expr } => {
                kids.push(object);
                kids.push(field_expr);
            }
            ExprKind::Index { object, index } => {
                kids.push(object);
                kids.push(index);
            }
            ExprKind::NullCoalesce { value, default } => {
                kids.push(value);
                kids.push(default);
            }
            ExprKind::Catch { value, clause } => {
                kids.push(value);
                kids.push(&clause.body);
            }
            ExprKind::If { cond, then_branch, else_branch, .. } => {
                kids.push(cond);
                kids.push(then_branch);
                kids.extend(else_branch.iter().map(|b| b.as_ref()));
            }
            ExprKind::IfLet { expr: scrut, then_branch, else_branch, .. } => {
                kids.push(scrut);
                kids.push(then_branch);
                kids.extend(else_branch.iter().map(|b| b.as_ref()));
            }
            ExprKind::Match { scrutinee, arms } => {
                kids.push(scrutinee);
                kids.extend(arms.iter().map(|a| a.body.as_ref()));
            }
            ExprKind::Range { start, end, .. } => {
                kids.extend(start.iter().map(|b| b.as_ref()));
                kids.extend(end.iter().map(|b| b.as_ref()));
            }
            ExprKind::StructLit { fields, .. } => kids.extend(fields.iter().map(|f| &f.value)),
            ExprKind::Array(items) | ExprKind::Tuple(items) => kids.extend(items.iter()),
            ExprKind::ArrayRepeat { value, count } => {
                kids.push(value);
                kids.push(count);
            }
            ExprKind::WithAs { bindings, body } => {
                kids.extend(bindings.iter().map(|b| &b.source));
                bodies.push(body);
            }
            ExprKind::Block(body)
            | ExprKind::Loop { body, .. }
            | ExprKind::UsingBlock { body, .. }
            | ExprKind::Unsafe { body }
            | ExprKind::Comptime { body } => bodies.push(body),
            ExprKind::Closure { body, .. } | ExprKind::Spawn { body, .. } => kids.push(body),
            ExprKind::Assert { condition, message } | ExprKind::Check { condition, message } => {
                kids.push(condition);
                kids.extend(message.iter().map(|m| m.as_ref()));
            }
            ExprKind::StringInterp(segments) => {
                use rask_ast::expr::StringSegment;
                for seg in segments {
                    if let StringSegment::Expr(e, _) = seg {
                        kids.push(e);
                    }
                }
            }
            _ => {}
        }
        (kids, bodies)
    }

    fn scan_reassigned_expr(expr: &Expr, out: &mut std::collections::HashSet<String>, skip_steps: bool) {
        // What an expression says on its own: a call that can write an argument
        // rebinds the caller's local, and `take <place>` leaves `none` behind
        // (OPT32) — a write to the place.
        match &expr.kind {
            ExprKind::Call { args, .. } | ExprKind::MethodCall { args, .. } => {
                for a in args {
                    if a.mode != rask_ast::expr::ArgMode::Default {
                        Self::note_place(&a.expr, out);
                    }
                }
            }
            ExprKind::Take { place } => Self::note_place(place, out),
            _ => {}
        }
        let (kids, bodies) = Self::expr_children(expr);
        for k in kids {
            Self::scan_reassigned_expr(k, out, skip_steps);
        }
        for b in bodies {
            Self::scan_reassigned_body(b, out, skip_steps);
        }
    }

    /// Nothing in this function reassigns any of these names, so the value an
    /// ensure hook snapshots when the ensure is scheduled is the value the
    /// cleanup would read during unwind.
    ///
    /// Coarser than it could be — a write *before* the ensure is harmless, and
    /// this counts it — but the direction is safe: an unclear case keeps the
    /// ensure inline-only, which is what it was before hooks existed.
    fn scalars_frozen_after_here(&self, names: &[&String]) -> bool {
        names.iter().all(|n| !self.reassigned_names.contains(n.as_str()))
    }

    fn is_ref_capturable(ty: &MirType) -> bool {
        // Everything that lives in a stack slot, by `passed_by_address`, plus
        // the pointer-like words a hook must read where they are now. A
        // separate list here drifted: a `string?` counted as a scalar got a
        // cell of its own whose writes nothing released (#1917), and an
        // `any I` box or a SIMD vector was snapshotted, so the unwind hook
        // read the slot's address as the value (#2859).
        ty.passed_by_address() || matches!(ty, MirType::Ptr | MirType::RawPtr | MirType::Container(_))
    }

    /// The type of a closure's local for a capture: the type of the outer
    /// local it stands for.
    ///
    /// A `mut` scalar an `ensure` reads lives in a stack cell, registered as
    /// `Ptr` by name (that is how the capture decision reads it as an
    /// address), but the local itself is a one-word array. Typing the
    /// closure's copy `Ptr` made it look like a scalar's address instead of
    /// an aggregate, so `addr_taken` turned each read into a load through it,
    /// one dereference too many: the value was read as if it were a pointer.
    /// That was #1011 for the ensure thunk, and a segfault for any closure,
    /// or `for` body over a sequence, that wrote such a variable, and for a
    /// closure that copies it in (returned, stored, spawned).
    ///
    /// A borrowed capture points at the outer local, so it is whatever the
    /// outer local is, pointers included. A copied-in capture holds the bytes
    /// of the outer value: only an outer aggregate (the cell among them)
    /// says more than the registered type does.
    pub(crate) fn capture_local_type(&self, outer: LocalId, registered: &MirType, access: crate::CaptureAccess) -> MirType {
        let borrowed = access == crate::CaptureAccess::Borrowed;
        self.builder
            .local_type(outer)
            .filter(|t| {
                t.passed_by_address()
                    || (borrowed && matches!(t, MirType::Ptr | MirType::RawPtr | MirType::Container(_)))
            })
            .unwrap_or_else(|| registered.clone())
    }

    /// Reify an ensure body as a runtime hook thunk so the cleanup runs if the
    /// scope unwinds on a native panic (ctrl.panic/U1). Returns
    /// `(thunk, captures)` on success; `None` keeps inline-only behavior.
    ///
    /// The body may be any statement list, with or without a `catch`
    /// handler — both are lowered into the thunk the same way the inline cleanup
    /// block lowers them, through `lower_ensure_catch_handler`.
    ///
    /// Free variables are captured by reference where the MIR value already *is*
    /// an address (structs, enums, arrays, tuples, strings, pointers, handles),
    /// so cleanup sees mutations made before the panic. A scalar has no such
    /// address: its value lives in an SSA variable, so all the thunk could
    /// capture is a snapshot taken when the ensure was scheduled. Printing a
    /// stale number during unwind is worse than not printing, so a body that
    /// reads a scalar the function writes again returns `None` and stays
    /// inline-only. A scalar nothing writes after the ensure is scheduled is
    /// captured by value — the snapshot is the live value by definition.
    ///
    /// The optional `resource` id is captured by value so the thunk can skip a
    /// cleanup whose receiver was already consumed (C1).
    fn try_reify_ensure_hook(
        &mut self,
        body: &[rask_ast::stmt::Stmt],
        catch_handler: &Option<(String, Vec<rask_ast::stmt::Stmt>)>,
        resource: Option<LocalId>,
    ) -> Option<(crate::FuncId, Vec<crate::stmt::ClosureCapture>)> {
        if body.is_empty() {
            return None;
        }

        // Free variables of the body plus, if there is one, the handler body
        // with its error parameter bound.
        let mut free = self.collect_free_vars_block(body);
        if let Some((param_name, handler_body)) = catch_handler {
            let mut bound = std::collections::HashSet::new();
            bound.insert(param_name.clone());
            let mut seen: std::collections::HashSet<String> =
                free.iter().map(|v| v.name.clone()).collect();
            self.walk_free_vars_block(handler_body, &bound, &mut seen, &mut free);
        }

        // A scalar the body reads can only be snapshotted (see the doc comment).
        // Sound only while nothing writes it after the ensure is scheduled.
        let scalar_reads: Vec<&String> = free
            .iter()
            .filter(|v| !Self::is_ref_capturable(&v.ty))
            .map(|v| &v.name)
            .collect();
        if !scalar_reads.is_empty() && !self.scalars_frozen_after_here(&scalar_reads) {
            return None;
        }

        // Ordered captures: free vars first, then the resource id when present.
        // Aggregates go by reference (their MIR value is the address); scalars
        // by value.
        struct Cap {
            outer: LocalId,
            name: String,
            ty: MirType,
            by_ref: bool,
            copy: bool,
        }
        let mut caps: Vec<Cap> = free
            .iter()
            .map(|v| Cap {
                outer: v.outer,
                name: v.name.clone(),
                ty: v.ty.clone(),
                by_ref: Self::is_ref_capturable(&v.ty),
                copy: v.moves.is_none(),
            })
            .collect();
        let res_index = resource.map(|res| {
            caps.push(Cap {
                outer: res,
                name: "__ensure_res".to_string(),
                ty: MirType::I64,
                by_ref: false,
                copy: true,
            });
            caps.len() - 1
        });

        let thunk_name = format!("{}__ensure_thunk_{}", self.parent_name, self.closure_counter);
        self.closure_counter += 1;
        let thunk_id = self.ctx.fresh_func();

        let mut thunk_builder = BlockBuilder::new(thunk_id, thunk_name, MirType::Void);
        let env_param = thunk_builder.add_param("__env".to_string(), MirType::Ptr, rask_ast::ty::ParamMode::Borrow);

        let captures = crate::stmt::lay_out_captures(
            caps.iter().map(|c| (c.outer, c.ty.clone(), c.by_ref, c.copy)),
            self.ctx.target(),
        );
        let mut thunk_locals: HashMap<String, (LocalId, MirType)> = HashMap::new();
        let mut thunk_res_local: Option<LocalId> = None;
        let mut thunk_addressed: std::collections::HashSet<LocalId> = std::collections::HashSet::new();
        for (i, cap) in caps.iter().enumerate() {
            let cap_ty = if cap.by_ref { self.capture_local_type(cap.outer, &cap.ty, crate::CaptureAccess::Borrowed) } else { cap.ty.clone() };
            let dst = thunk_builder.alloc_local(cap.name.clone(), cap_ty.clone());
            thunk_builder.push_stmt(MirStmt::dummy(MirStmtKind::LoadCapture {
                dst,
                env_ptr: env_param,
                offset: captures[i].offset,
                access: if cap.by_ref {
                    crate::CaptureAccess::Borrowed
                } else {
                    crate::CaptureAccess::Value
                },
            }));
            if Some(i) == res_index {
                thunk_res_local = Some(dst);
            } else {
                if cap.by_ref {
                    thunk_addressed.insert(dst);
                }
                // The body still resolves the name the way the outer function
                // did — through the pointer for a cell — so the registered type
                // stays `cap.ty`.
                thunk_locals.insert(cap.name.clone(), (dst, cap.ty.clone()));
            }
        }

        // Consumption cancellation (C1): skip the body if already consumed.
        if let Some(res_local) = thunk_res_local {
            let consumed = thunk_builder.alloc_temp(MirType::I64);
            thunk_builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                dst: Some(consumed),
                func: crate::FunctionRef::reading(crate::RESOURCE_IS_CONSUMED),
                args: vec![MirOperand::Local(res_local)],
            }));
            let body_block = thunk_builder.create_block();
            let skip_block = thunk_builder.create_block();
            thunk_builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                cond: MirOperand::Local(consumed),
                then_block: skip_block,
                else_block: body_block,
            }));
            thunk_builder.switch_to_block(skip_block);
            thunk_builder.terminate(MirTerminator::dummy(MirTerminatorKind::Return { value: None }));
            thunk_builder.switch_to_block(body_block);
        }

        // Lower the body into the thunk (reuses method resolution). The thunk
        // is its own MIR function and materialises its own copy of any const
        // it touches.
        let saved_builder = std::mem::replace(&mut self.builder, thunk_builder);
        let saved_locals = std::mem::replace(&mut self.locals, thunk_locals);
        let saved_loop_stack = std::mem::take(&mut self.loop_stack);
        let saved_ensure_stack = std::mem::take(&mut self.ensure_stack);
        let saved_ensure_flags = std::mem::take(&mut self.ensure_flags);
        // The thunk's own bindings must not leave their metadata behind: a `let`
        // inside the body would otherwise mark an outer `mut` of the same name
        // immutable, and a later ensure would snapshot it.
        let saved_meta = self.local_meta.clone();
        // A write to a by-reference capture replaces what the frame's cell
        // holds, and the body that runs from the hook on a panic is the only
        // thing left to release the old value (#1895). The value is still the
        // cell's to release: `EnsureHookPop` reads what the hook holds, so the
        // frame doesn't release it before the hook is gone.
        let saved_addressed = std::mem::replace(&mut self.addressed_locals, thunk_addressed);
        let saved_placed = std::mem::take(&mut self.placed_locals);
        let saved_open_with = std::mem::take(&mut self.open_with_elements);
        let body_result = self.lower_ensure_body(body, catch_handler);
        self.addressed_locals = saved_addressed;
        self.placed_locals = saved_placed;
        self.open_with_elements = saved_open_with;
        thunk_builder = std::mem::replace(&mut self.builder, saved_builder);
        self.locals = saved_locals;
        self.loop_stack = saved_loop_stack;
        self.ensure_stack = saved_ensure_stack;
        self.ensure_flags = saved_ensure_flags;
        self.local_meta = saved_meta;

        if body_result.is_err() {
            return None;
        }
        if thunk_builder.current_block_unterminated() {
            thunk_builder.terminate(MirTerminator::dummy(MirTerminatorKind::Return { value: None }));
        }

        let mut thunk_fn = thunk_builder.finish();
        // The hook runs only on a panic, which ends resources unconsumed
        // anyway; the frame's own copy of the body is the drop checked for
        // a resource left in the box.
        for d in &mut thunk_fn.hand_drops {
            d.loses = None;
        }
        self.synthesized_functions.push(thunk_fn);

        Some((thunk_id, captures))
    }

    /// End of a loop body: run the loop-scoped ensures (EN7) and hand control
    /// to the next iteration.
    ///
    /// A body that already terminated has nothing to hand on. `return` is the
    /// case that matters: it terminates the block and leaves it that way, so
    /// terminating again overwrote the `return` with this goto and the value
    /// was silently thrown away — `for x in xs { return x }` ran the loop out
    /// and fell through to whatever followed (#635). `break` and `continue`
    /// leave a fresh dead block behind instead, so they still land here and
    /// still get their unreachable goto, same as before.
    fn close_loop_body(&mut self, ensure_depth: usize, next: BlockId) {
        if !self.builder.current_block_unterminated() {
            return;
        }
        self.emit_scope_cleanup(ensure_depth);
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto {
            target: next,
        }));
    }

    /// Run the cleanups registered above `depth`, newest first, here in the
    /// current block, and carry on after them.
    ///
    /// Each one is copied in whole: every block its body made, not only the
    /// first. A body with a `match`, an `if`, a loop or an `else` handler is a
    /// small graph of blocks, and copying just the head ran the statements
    /// before the first branch and dropped the rest (#1916: an `ensure` whose
    /// body was a `match` did nothing at the end of a loop turn). The copy is
    /// ordinary code in the frame's own flow, so every pass that follows a
    /// value through the frame sees the body's reads where they happen.
    ///
    /// The end of a body is an `Unreachable` (the original is spliced into a
    /// chain by codegen); in the copy it is a jump to wherever the next body
    /// starts. A body that lowered a nested `ensure` already ran it in its own
    /// copy (`lower_ensure_body`), so its blocks hold no registration left over.
    fn emit_scope_cleanup(&mut self, depth: usize) {
        for i in (depth..self.ensure_stack.len()).rev() {
            let head = self.ensure_stack[i];
            self.copy_cleanup_body(head);
        }
    }

    fn copy_cleanup_body(&mut self, head: BlockId) {
        // The blocks the body can reach, in the order they were found.
        let mut order: Vec<BlockId> = Vec::new();
        let mut seen: std::collections::HashSet<BlockId> = std::collections::HashSet::new();
        let mut stack = vec![head];
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            order.push(id);
            let Some(kind) = self.builder.block_terminator_kind(id) else { continue };
            match kind {
                // A chain of bodies and a return are leaving the frame; they
                // name blocks that aren't part of this body.
                MirTerminatorKind::CleanupReturn { .. } | MirTerminatorKind::Return { .. } => {}
                other => stack.extend(crate::analysis::cfg::successors(&MirTerminator::dummy(other))),
            }
        }

        let merge = self.builder.create_block();
        let copy_of: HashMap<BlockId, BlockId> =
            order.iter().map(|b| (*b, self.builder.create_block())).collect();
        self.builder.note_cleanup_copies(copy_of.iter().map(|(orig, copy)| (*copy, *orig)));
        let remap = |b: &BlockId| copy_of.get(b).copied().unwrap_or(*b);

        // Into the copy of the head from the block this was called in.
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Goto { target: copy_of[&head] }));
        for id in &order {
            let stmts: Vec<_> = self.builder.block_stmts(*id).to_vec();
            let term = self.builder.block_terminator(*id);
            self.builder.switch_to_block(copy_of[id]);
            for stmt in stmts {
                self.builder.push_stmt(stmt);
            }
            let kind = match term.kind {
                MirTerminatorKind::Unreachable => MirTerminatorKind::Goto { target: merge },
                MirTerminatorKind::Goto { target } => MirTerminatorKind::Goto { target: remap(&target) },
                MirTerminatorKind::Branch { cond, then_block, else_block } => MirTerminatorKind::Branch {
                    cond,
                    then_block: remap(&then_block),
                    else_block: remap(&else_block),
                },
                MirTerminatorKind::Switch { value, cases, default } => MirTerminatorKind::Switch {
                    value,
                    cases: cases.into_iter().map(|(v, b)| (v, remap(&b))).collect(),
                    default: remap(&default),
                },
                other => other,
            };
            self.builder.terminate(MirTerminator::new(kind, term.span));
        }
        self.builder.switch_to_block(merge);
    }

    /// `all_decls` provides function signatures for resolving call return types.
    /// `ctx` provides struct/enum layout data for resolving field types and offsets.
    ///
    /// Returns the lowered function plus any synthesized closure functions.
    /// Lower a monomorphized function declaration to MIR.
    ///
    /// `qualified_name` overrides the function name from the AST. Needed because
    /// monomorphization produces qualified names like "Document_new" while the
    /// AST FnDecl still has bare "new".
    pub fn lower_function(
        decl: &Decl,
        all_decls: &[Decl],
        ctx: &MirContext,
    ) -> Result<Vec<MirFunction>, LoweringError> {
        let DeclKind::Fn(f) = &decl.kind else {
            return Err(LoweringError::InvalidConstruct("Expected function declaration".to_string()));
        };
        Self::lower_function_inner(decl, all_decls, ctx, (ctx.fresh_func(), f.name.clone(), None), None)
    }

    /// Lower `instance`, the function monomorphization made: its id, its
    /// symbol, and the type arguments it is for.
    pub fn lower_instance(
        instance: &rask_mono::MonoFunction,
        all_decls: &[Decl],
        ctx: &MirContext,
    ) -> Result<Vec<MirFunction>, LoweringError> {
        Self::lower_function_inner(&instance.body, all_decls, ctx, (instance.id, instance.name.clone(), Some(instance)), None)
    }

    /// Lower the thunk that fills one module-level const's global slot.
    /// Reuses the normal function path so the initializer sees the same
    /// signature tables and const metadata every other function does.
    fn lower_const_init(
        key: &str,
        c: &ConstDecl,
        all_decls: &[Decl],
        ctx: &MirContext,
    ) -> Result<Vec<MirFunction>, LoweringError> {
        let name = const_init_fn_name(key);
        let id = ctx.const_init_fn(key);
        let decl = Decl {
            id: NodeId(0),
            span: Span::new(0, 0),
            kind: DeclKind::Fn(FnDecl {
                id: rask_ast::NodeId::DUMMY,
                name: name.clone(),
                type_params: Vec::new(),
                params: Vec::new(),
                ret_ty: None,
                body: Vec::new(),
                is_pub: false,
                is_private: true,
                is_comptime: false,
                is_unsafe: false,
                abi: None,
                attrs: Vec::new(),
                doc: None,
                span: Span::new(0, 0),
                decl_start: 0, header: None,
            }),
        };
        Self::lower_function_inner(&decl, all_decls, ctx, (id, name, None), Some((key, &c.init)))
    }

    /// Measure what each module-level const's global slot has to hold, by
    /// lowering its initializer once and taking the resulting MIR type.
    ///
    /// Must run before any function is lowered: references read the answer out
    /// of `ctx.const_slot_types`, and a const missing from that map keeps the
    /// old per-function behaviour. The thunks lowered here are thrown away —
    /// only their types are wanted, and the real ones are emitted alongside
    /// main. A const whose initializer doesn't lower in isolation simply
    /// doesn't get a slot.
    pub fn compute_const_slot_types(all_decls: &[Decl], ctx: &MirContext) {
        let mut measured = HashMap::new();
        for d in all_decls {
            let DeclKind::Const(c) = &d.kind else { continue };
            let key = ctx.const_key(d, c);
            if const_init_is_literal(&c.init, ctx.declared_const_type(d.id, c).as_ref(), ctx) || measured.contains_key(&key) {
                continue;
            }
            // `const N = comptime …` is already evaluated and folded into a
            // data section. Giving it a slot would turn the folded constant
            // back into a runtime load, and any const computed from it would
            // stop folding too.
            if ctx.folded.consts.contains_key(&key) {
                continue;
            }
            if let Ok(Some(ty)) = Self::measure_const_init_ty(&key, c, all_decls, ctx) {
                measured.insert(key, ty);
            }
        }
        *ctx.const_slot_types.borrow_mut() = measured;
    }

    /// Emit the real init thunks for every const that got a slot.
    ///
    /// Normally these come out alongside `main`, which is where the calls to
    /// them are emitted too. The test and benchmark runners skip `main` — its
    /// only job there is making the test bodies reachable — so the thunks have
    /// to be produced separately, and their entry point calls them itself.
    /// Run `compute_const_slot_types` first; a const with no slot is a folded
    /// literal and needs no thunk.
    pub fn lower_const_init_thunks(
        all_decls: &[Decl],
        ctx: &MirContext,
    ) -> Result<Vec<MirFunction>, LoweringError> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for d in all_decls {
            let DeclKind::Const(c) = &d.kind else { continue };
            let key = ctx.const_key(d, c);
            if !ctx.const_slot_types.borrow().contains_key(&key) || !seen.insert(key.clone()) {
                continue;
            }
            out.extend(Self::lower_const_init(&key, c, all_decls, ctx)?);
        }
        Ok(out)
    }

    /// A lowerer for a function the compiler writes itself, with nothing
    /// lowered into it yet: `func_name` (function `id`) returning `ret_ty`,
    /// ordinary pointer checks, no test, instance or const-initializer role.
    fn blank(ctx: &'a MirContext<'a>, id: crate::FuncId, func_name: String, ret_ty: MirType) -> Self {
        MirLowerer {
            builder: BlockBuilder::new(id, func_name.clone(), ret_ty),
            locals: HashMap::new(),
            field_type_tests: HashMap::new(),
            loop_stack: Vec::new(),
            ctx,
            synthesized_functions: Vec::new(),
            closure_counter: 0,
            take_writes: Default::default(),
            read_only_withs: Default::default(),
            json_encoding: Vec::new(),
            json_shapes_building: Vec::new(),
            json_encoders: Vec::new(),
            json_newtypes_open: Vec::new(),
            json_newtype_encoders: Vec::new(),
            json_shapes_open: Vec::new(),
            debug_renderers: Vec::new(),
            debug_newtype_renderers: Vec::new(),
            debug_newtypes_open: Vec::new(),
            spawn_result_boxed: false,
            task_sources: Vec::new(),
            c_callback: false,
            borrowed_arg: None,
            addressed_locals: std::collections::HashSet::new(),
            guard_views: HashMap::new(),
            matched_var: None,
            arm_names: None,
            placed_locals: HashMap::new(),
            place_addrs: HashMap::new(),
            open_with_elements: Vec::new(),
            assign_loan: None,
            linear_bindings: HashMap::new(),
            lent_captures: std::collections::HashSet::new(),
            instance: None,
            seq_exits: None,
            parent_name: func_name,
            pointer_checks: PointerChecks::DebugOnly,
            local_meta: HashMap::new(),
            reassigned_names: std::collections::HashSet::new(),
            pointer_rebound: std::collections::HashSet::new(),
            ensure_read_names: std::collections::HashSet::new(),
            inline_return_target: None,
            inline_return_taken: None,
            fused_fns: HashMap::new(),
            ensure_stack: Vec::new(),
            elem_writebacks: Vec::new(),
            ensure_flags: HashMap::new(),
            pending_module_consts: HashMap::new(),
            literal_consts: HashMap::new(),
            const_facts: HashMap::new(),
            const_slots: HashMap::new(),
            const_init_target: None,
            collected_elem_types: HashMap::new(),
            field_type_hint: None,
            catch_frames: Vec::new(),
            in_ensure_body: 0,
            last_stmt_value: None,
            in_test_body: false,
            comptime_body: false,
            keeps_own_items: false,
            pending_try_step: None,
            comptime_strings: HashMap::new(),
            expr_views: HashMap::new(),
            tail_reads: HashMap::new(),
            ptr_blocks: HashMap::new(),
        }
    }

    /// The body of a vtable slot whose method has no Rask body behind it
    /// (`WrittenSlot`): `ty` boxed as an interface the compiler
    /// answers for it. Lowered the way a direct call on a `ty` is, so a box
    /// does what the unboxed value does:
    ///
    /// - `to_string` on a number, `bool`, `char` or `string` (#2312);
    /// - `debug` on any type without a `debug` of its own, the derived
    ///   rendering (std.fmt/G2);
    /// - `hash` on a number, `bool`, `char` or `string`.
    ///
    /// Boxed as `any Debug` or `any Hashable`, these types had an empty slot
    /// and the program didn't link (#2407). `eq` and `compare` take a `Self`,
    /// so they have no slot at all (type.interfaces/TR2).
    ///
    /// - `clone` for an interface that declares `clone(self) -> any I`: the
    ///   type's own `clone(self) -> Self`, boxed again (TR11).
    pub fn lower_written_slot(
        slot: &rask_mono::WrittenSlot,
        ctx: &'a MirContext<'a>,
    ) -> Result<Vec<MirFunction>, LoweringError> {
        if let Some((boxed, own)) = &slot.reboxed {
            return Self::lower_reboxing_clone(slot, boxed, *own, ctx);
        }
        let (ty, method) = (&slot.ty, slot.method.as_str());
        let self_ty = ctx.type_to_mir(ty);
        let ret_ty = if method == "hash" { MirType::U64 } else { MirType::Buffer };
        let mut l = MirLowerer::blank(ctx, slot.id, slot.symbol.clone(), ret_ty.clone());
        let this = MirOperand::Local(l.builder.add_param(
            "self".to_string(),
            self_ty.clone(),
            rask_ast::ty::ParamMode::Borrow,
        ));
        let call = |l: &mut Self, func: FunctionRef, args: Vec<MirOperand>, ty: MirType| {
            let out = l.builder.alloc_temp(ty);
            l.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call { dst: Some(out), func, args }));
            MirOperand::Local(out)
        };
        let unsupported = || {
            LoweringError::InvalidConstruct(format!("no compiler-written `{method}` for a boxed `{ty}`"))
        };
        let answer = match method {
            "to_string" if matches!(ty, Type::String) => this,
            "to_string" => call(
                &mut l,
                FunctionRef::borrowing(expr::scalar_render_fn(&self_ty)).writing_string(),
                vec![this],
                MirType::Buffer,
            ),
            "debug" => l.debug_render_value(&this, &self_ty, Some(ty), &expr::no_links())?,
            "hash" if matches!(ty, Type::String) => {
                call(&mut l, FunctionRef::borrowing("string_hash"), vec![this], MirType::U64)
            }
            "hash" => l.lower_scalar_hash(&this, &self_ty).ok_or_else(unsupported)?.0,
            _ => return Err(unsupported()),
        };
        l.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Return { value: Some(answer) }));
        let mut out = vec![l.builder.finish()];
        out.extend(l.synthesized_functions);
        Ok(out)
    }

    /// The `clone` slot of a box whose interface declares `func clone(self)
    /// -> any I` (type.interfaces/TR11): copy the boxed value the way
    /// `x.clone()` on it does, and box the copy with the same vtable. `own` is
    /// the type's `clone` body, written or derived. A type with none is a
    /// built-in one: a Copy value is its own copy, and a `string` shares its
    /// buffer.
    fn lower_reboxing_clone(
        slot: &rask_mono::WrittenSlot,
        boxed: &rask_check::BoxedAs,
        own: Option<crate::FuncId>,
        ctx: &'a MirContext<'a>,
    ) -> Result<Vec<MirFunction>, LoweringError> {
        let ty = &slot.ty;
        let self_ty = ctx.type_to_mir(ty);
        let box_ty = MirType::InterfaceObject { interface_name: boxed.interface.clone() };
        let mut l = MirLowerer::blank(ctx, slot.id, slot.symbol.clone(), box_ty);
        let this = MirOperand::Local(l.builder.add_param(
            "self".to_string(),
            self_ty.clone(),
            rask_ast::ty::ParamMode::Borrow,
        ));
        let copy = match own {
            Some(id) => {
                let out = l.builder.alloc_temp(self_ty.clone());
                l.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(out),
                    func: FunctionRef::func(id),
                    args: vec![this],
                }));
                MirOperand::Local(out)
            }
            None if matches!(self_ty, MirType::Buffer) => {
                let out = l.builder.alloc_temp(self_ty.clone());
                l.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: Some(out),
                    func: crate::runtime_ops::string_clone(),
                    args: vec![this],
                }));
                MirOperand::Local(out)
            }
            None if ctx.type_defs.is_copy(ty) => this,
            None => {
                return Err(LoweringError::InvalidConstruct(format!(
                    "a boxed `{ty}` has no `clone` to fill `any {}`'s",
                    boxed.interface
                )))
            }
        };
        let (boxed_copy, _) = l.emit_interface_box(copy, &self_ty, Some(ty), boxed, true)?;
        l.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Return { value: Some(boxed_copy) }));
        let mut out = vec![l.builder.finish()];
        out.extend(l.synthesized_functions);
        Ok(out)
    }

    /// Lower one const initializer in isolation and report its MIR type.
    fn measure_const_init_ty(
        key: &str,
        c: &ConstDecl,
        all_decls: &[Decl],
        ctx: &MirContext,
    ) -> Result<Option<MirType>, LoweringError> {
        let fns = Self::lower_const_init(key, c, all_decls, ctx)?;
        Ok(fns
            .first()
            .and_then(|f| {
                f.locals
                    .iter()
                    .find(|l| l.name.as_deref() == Some(CONST_SLOT_VALUE_LOCAL))
            })
            .map(|l| l.ty.clone()))
    }

    /// Lower one function, and refuse to hand back MIR that was built on a
    /// guessed type.
    ///
    /// Every place lowering can't resolve a type routes through
    /// `fallback::unknown_type`. Guessing i64 there is right only for a payload
    /// that already fits a machine word, so it used to pass silently for
    /// integers and quietly corrupt everything else. The record is drained
    /// around each function so a failure names the function that caused it.
    fn lower_function_inner(
        decl: &Decl,
        all_decls: &[Decl],
        ctx: &MirContext,
        own: (crate::FuncId, String, Option<&rask_mono::MonoFunction>),
        const_init: Option<(&str, &Expr)>,
    ) -> Result<Vec<MirFunction>, LoweringError> {
        crate::fallback::reset();
        let result = Self::lower_function_typed(decl, all_decls, ctx, own, const_init);
        let gave_up = crate::fallback::take_hits();
        // An empty node-type map means nobody ran the checker — the lowering unit
        // tests hand-build ASTs to assert block structure, so *every* node is
        // untyped there and "couldn't resolve a type" says nothing. A real
        // compile always arrives with node types.
        let synthetic = ctx.node_types.is_empty();
        if !gave_up.is_empty() && !synthetic && !crate::fallback::fallback_allowed() {
            return Err(LoweringError::UnknownType(gave_up));
        }
        result
    }

    /// `own` is the function's id, its symbol, and the instance it is when
    /// monomorphization made it.
    fn lower_function_typed(
        decl: &Decl,
        all_decls: &[Decl],
        ctx: &MirContext,
        (own_id, func_name, instance): (crate::FuncId, String, Option<&rask_mono::MonoFunction>),
        const_init: Option<(&str, &Expr)>,
    ) -> Result<Vec<MirFunction>, LoweringError> {
        let fn_decl = match &decl.kind {
            DeclKind::Fn(f) => f,
            _ => {
                return Err(LoweringError::InvalidConstruct(
                    "Expected function declaration".to_string(),
                ))
            }
        };

        // The signature the checker gave this function, with this instance's
        // type arguments written in. A function the compiler made after
        // checking (a const initializer, a test runner's `main`) has none.
        let own_sig = ctx.instance_sig(fn_decl, instance);
        let ret_ty = match &own_sig {
            Some(sig) => ctx.type_to_mir(&sig.ret),
            None => ctx.fn_ret_ty(fn_decl.id, fn_decl.ret_ty.as_ref()),
        };

        // Every callable's signature, by the symbol it is emitted under. Made
        // once for the program: the first function lowered builds it.
        ctx.signatures.get_or_init(|| program_signatures(all_decls, ctx));

        // Const slots are filled from the entry point, so only it emits the
        // thunk calls.
        let is_entry_point = const_init.is_none() && ctx.entry.is_some_and(|e| e == own_id);
        let mut const_init_thunks: Vec<(String, ConstDecl)> = Vec::new();

        // An entry point that can return an error is lowered as an ordinary
        // function under another name, and the entry becomes a wrapper that
        // calls it and reports the error (`entry_wrapper`). C calls the entry
        // as `void rask_main(void)`, so the error has to be dealt with before
        // it gets there, and by then the body's `ensure`s have run.
        let fallible_entry = is_entry_point
            && matches!(own_sig.as_ref().map(|s| &s.ret), Some(Type::Result { err, .. }) if **err != Type::None);
        let entry_messages = own_sig
            .as_ref()
            .filter(|_| fallible_entry)
            .and_then(|sig| ctx.symbols.error_messages(&sig.ret, ctx.type_defs));
        let entry_name = func_name.clone();
        let (body_id, func_name) = if fallible_entry { (ctx.fresh_func(), ENTRY_BODY_FN.to_string()) } else { (own_id, func_name) };

        let mut lowerer = MirLowerer::blank(ctx, body_id, func_name.clone(), ret_ty.clone());
        lowerer.pointer_checks = PointerChecks::of(&fn_decl.attrs);
        lowerer.const_init_target = const_init.map(|(n, _)| n.to_string());
        lowerer.in_test_body = fn_decl.attrs.iter().any(|a| a.is("test_body"));
        lowerer.comptime_body = fn_decl.is_comptime;
        lowerer.keeps_own_items = ["keeps_items", "picks_item"].iter().any(|a| rask_ast::attr::has(&fn_decl.attrs, a));
        if let Some(mono) = instance.filter(|m| !m.type_args.is_empty()) {
            let mut args: Vec<&rask_types::TypeBinding> = mono.type_args.iter().collect();
            args.sort_by(|a, b| a.param.cmp(&b.param));
            let shown = |t: &Type| ctx.type_defs.display_type_names(t).to_string();
            lowerer.instance = Some(crate::InstanceOf {
                generic: fn_decl.name.clone(),
                type_args: args.iter().map(|b| format!("{} = {}", b.param, shown(&b.ty))).collect::<Vec<_>>().join(", "),
                linear: args.iter().any(|b| ctx.type_defs.holds_linear_value(&b.ty)),
                element_losses: Vec::new(),
                plain_params: args
                    .iter()
                    .filter(|b| !ctx.type_defs.is_linear_value(&b.ty))
                    .map(|b| (b.param.clone(), shown(&b.ty)))
                    .collect(),
                plain_takes: Vec::new(),
                lent_replacements: Vec::new(),
                handle_copies: Vec::new(),
            });
        }
        // A stdlib method that hands back a view says so in its declaration;
        // an instance carries the declaration's fact under its own symbol.
        let declared = instance.map_or(fn_decl.name.as_str(), |m| m.declared.as_str());
        if let Some(i) = rask_stdlib::mir_metadata::lookup(declared).and_then(|m| m.viewed_argument()) {
            lowerer.builder.note_lends_from(i);
        }

        // Which names this body reassigns (see `reassigned_names`). Scanned once
        // here rather than tracked as lowering goes, because the question is
        // about statements the ensure hasn't reached yet.
        if const_init.is_none() {
            lowerer.builder.note_source_name(fn_decl.name.clone());
        }
        lowerer.reassigned_names = Self::collect_reassigned(&fn_decl.body);
        lowerer.pointer_rebound = Self::collect_reassigned_apart_from_pointer_steps(&fn_decl.body);
        lowerer.ensure_read_names = Self::collect_ensure_reads(&fn_decl.body);

        // Resolve Self from the function name, for the methods that still
        // arrive with it: a generic owner's template keeps `Self` because the
        // per-receiver copy is what knows the layout. Splitting at the first
        // underscore is right there and only there — a type name with an
        // underscore in it reads as a different type, which is what made a
        // dependency's `Helper_liba_describe` look up a `Helper` (#1129). Mono
        // writes the type in wherever it knows it, so this sees the rest.
        let self_type: Option<TypeExpr> = fn_decl.params.iter()
            .any(|p| p.ty.as_ref().is_some_and(|t| t.is_name("Self")))
            .then(|| {
                // Extract the type name prefix from the qualified function name
                lowerer.parent_name.split('_').next().map(TypeExpr::named)
            })
            .flatten();

        // Add parameters
        let mut own_copies: Vec<(String, LocalId, MirType)> = Vec::new();
        for param in &fn_decl.params {
            let written = match &param.ty {
                Some(t) if t.is_name("Self") => self_type.as_ref().or(param.ty.as_ref()),
                other => other.as_ref(),
            };
            let checked_param: Option<Type> = own_sig
                .as_ref()
                .and_then(|sig| sig.params.iter().find(|(n, _)| *n == param.name))
                .map(|(_, ty)| ty.clone());
            let checked = checked_param.as_ref().map(|ty| ctx.type_to_mir(ty));
            let param_ty = match (&checked, written) {
                (Some(ty), _) => ty.clone(),
                (None, Some(t)) => ctx.resolve_type_expr(t),
                (None, None) => MirType::Void,
            };
            // #270: a scalar `mutate` param is passed by pointer so the callee can
            // write back through it. Register the param local as a pointer; reads
            // load and writes store through it, keyed by the recorded scalar type.
            let is_take = param_is_take(fn_decl, param, ctx);
            let is_mutate = param_is_mutate(fn_decl, param, ctx);
            let scalar_mutate = is_mutate
                && crate::lower::stmt::mutate_param_needs_own_pointer(
                    param.name == "self" && fn_decl.body_lives_elsewhere(),
                    &param_ty,
                );
            let local_ty = if scalar_mutate { MirType::Ptr } else { param_ty.clone() };
            // The parameter keeps saying which container it is, so a frame that
            // gets it back from a call knows which free matches (#1502).
            let declared_ty = if scalar_mutate { local_ty.clone() } else { param_ty.clone() };
            let local_id = lowerer.builder.add_param(
                param.name.clone(),
                declared_ty,
                rask_ast::ty::ParamMode::from_flags(is_take, is_mutate),
            );
            let linear = checked_param.as_ref().is_some_and(|t| ctx.type_defs.is_linear_value(t));
            let declared_ty = ctx
                .fn_sigs
                .get(&fn_decl.id)
                .and_then(|sig| sig.params.iter().find(|(n, _)| *n == param.name))
                .map(|(_, t)| t);
            let declared = declared_ty.map_or(rask_check::CopyVerdict::Unknown, |t| ctx.declared_verdict(t));
            let moves_here = checked_param
                .as_ref()
                .filter(|t| declared != rask_check::CopyVerdict::Move && !ctx.is_copy(t))
                .map(|t| ctx.type_defs.display_type_names(t).to_string());
            lowerer.builder.declare_param(crate::DeclaredParam {
                local: local_id,
                at: param.name_span,
                of_closure: false,
                linear,
                declared,
                cloneable: declared_ty.is_some_and(|t| ctx.declared_cloneable(t)),
                deleting: param.is_deleting,
                holds_rack: checked_param.as_ref().is_some_and(|t| ctx.type_defs.holds_rack(t)),
                holds_view: checked_param.as_ref().is_some_and(|t| ctx.type_defs.holds_view(t)),
                sequence: checked_param.as_ref().map(|t| t.as_option().unwrap_or(t)).is_some_and(|t| ctx.type_defs.is_lang(t, rask_types::LangItem::Sequence) || ctx.type_defs.is_lang(t, rask_types::LangItem::SequenceMut)),
                holds_frame_pointer: checked_param.as_ref().is_none_or(|t| ctx.type_defs.holds_frame_pointer(t)),
                pointee: scalar_mutate.then(|| param_ty.clone()),
                lent_by: None,
                moves_here,
            });
            let consumes_itself = param.name == "self"
                && checked_param.as_ref().is_some_and(|t| ctx.type_defs.take_self_consumes(t));
            if is_take && !consumes_itself && linear {
                let consume = checked_param.as_ref().map(|t| lowerer.owed(t, &param.name)).unwrap_or_default();
                lowerer.builder.note_linear(local_id, consume);
                let debts = checked_param.as_ref().map(|t| lowerer.field_debts(t, 0)).unwrap_or_default();
                lowerer.note_field_debts(local_id, &param.name, debts);
            }
            if checked_param.as_ref().is_some_and(|t| ctx.type_defs.holds_local_box(t)) {
                lowerer.builder.note_local_box(local_id);
            }
            let own_copy = is_take && ctx.take_gets_own_copy(&param_ty, checked_param.as_ref());
            if own_copy {
                own_copies.push((param.name.clone(), local_id, param_ty.clone()));
            }
            lowerer.locals.insert(param.name.clone(), (local_id, local_ty));
            {
                let meta = lowerer.local_meta.entry(param.name.clone()).or_default();
                if is_mutate {
                    meta.assigns_through = true;
                }
                if scalar_mutate {
                    meta.scalar_through_ptr = Some(param_ty.clone());
                }
                // The checker's type for the parameter, with this instance's
                // arguments in: `Sequence<(K, V)>` is `Sequence<(i32, i32)>`
                // in `to_map`'s copy for one (#1046).
                meta.checked_type = checked_param.clone();
            }
        }
        // After every parameter: passes expect the parameters to be the
        // first locals.
        for (name, param_local, ty) in own_copies {
            let copy = lowerer.builder.alloc_local(name.clone(), ty.clone());
            lowerer.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: copy,
                rvalue: MirRValue::Use(MirOperand::Local(param_local)),
            }));
            lowerer.locals.insert(name, (copy, ty));
        }

        // Module consts under their keys (`const_key`).
        let module_consts: Vec<(String, &ConstDecl, NodeId)> = all_decls
            .iter()
            .filter_map(|d| match &d.kind {
                DeclKind::Const(c) => Some((ctx.const_key(d, c), c, d.id)),
                _ => None,
            })
            .collect();
        lowerer.const_facts = rask_ast::comptime_if::const_facts_keyed(
            module_consts.iter().map(|(key, c, _)| (key.as_str(), &c.init, c.ty.as_ref().and_then(|t| t.bare_name()))),
            &|node| ctx.const_key_at(node),
            &|_| None,
        )
        .into_iter()
        .collect();

        // Inject module-level constants as locals so functions can reference them.
        // Literal consts are evaluated directly; complex initializers (constructor
        // calls, etc.) are lowered as regular expressions at function entry.
        for (key, c, decl) in &module_consts {
            if lowerer.locals.contains_key(key) {
                continue;
            }
            if let Some((op, ty)) = lowerer.try_eval_const_init(&c.init, ctx.declared_const_type(*decl, c)) {
                lowerer.literal_consts.insert(key.clone(), (op.clone(), ty.clone()));
                let local_id = lowerer.builder.alloc_local(key.clone(), ty.clone());
                lowerer.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: local_id,
                    rvalue: MirRValue::Use(op),
                }));
                lowerer.locals.insert(key.clone(), (local_id, ty));
                lowerer.builder.note_const(local_id);
            } else if lowerer.ctx.folded.consts.contains_key(key) {
                // Folded at compile time: a reference reads the folded value
                // (`load_folded`). Queueing the initializer as well
                // ran the `comptime` block again at runtime, at the first
                // reference in every function — inside a loop, once a turn —
                // and each run built a Vec nothing freed
                // (examples/17_comptime.rk, #1399).
            } else {
                // Non-literal init (e.g. Shared<T>.new(...)). The type
                // metadata is recorded here regardless — it costs nothing,
                // emits no code, and method dispatch reads the const's box
                // type (`Mutex<Store>`) from more places than just the
                // reference site.
                lowerer.record_module_const_meta(key, &c.init);
                match lowerer.module_const_slot_ty(key) {
                    // One value in a global slot, filled once before main.
                    Some(ty) => {
                        lowerer.const_slots.insert(key.clone(), ty);
                    }
                    // Type not pinned down: fall back to re-running the
                    // initializer at the first reference in this function.
                    None => {
                        lowerer.pending_module_consts.insert(key.clone(), (c.init.clone(), ctx.declared_const_type(*decl, c)));
                    }
                }
            }
        }

        // Every const's init thunk runs before main's first line, each after
        // the consts it reads; which those are is known only once every
        // function is lowered, so `CONST_INIT_ALL_FN` is built then. A stdlib
        // const nothing reachable reads isn't run (#1622).
        if is_entry_point {
            let mut seen = std::collections::HashSet::new();
            for (key, c, decl) in &module_consts {
                if !lowerer.const_slots.contains_key(key)
                    || ctx.unreached_consts.contains(decl)
                    || !seen.insert(key.clone())
                {
                    continue;
                }
                const_init_thunks.push((key.clone(), (*c).clone()));
            }
            if !const_init_thunks.is_empty() {
                lowerer.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
                    dst: None,
                    func: FunctionRef::func(ctx.const_init_all_fn()),
                    args: Vec::new(),
                }));
            }
        }

        // The init thunk's whole body is the const's initializer.
        if let Some((const_name, init)) = const_init {
            let declared = module_consts
                .iter()
                .find(|(key, ..)| key == const_name)
                .and_then(|(_, c, decl)| ctx.declared_const_type(*decl, c));
            let (op, actual_ty) = lowerer.lower_expr(init)?;
            let (op, actual_ty) = lowerer.const_value_as_declared(op, actual_ty, declared);
            // Park the value in a named local so the measuring pass can read
            // the const's real MIR type back off this function.
            let value = lowerer
                .builder
                .alloc_local(CONST_SLOT_VALUE_LOCAL.to_string(), actual_ty.clone());
            lowerer.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: value,
                rvalue: MirRValue::Use(op),
            }));
            lowerer.store_const_slot(const_name, MirOperand::Local(value), &actual_ty);
        }

        // Lower function body
        for stmt in &fn_decl.body {
            lowerer.lower_stmt(stmt)?;
        }

        // Implicit return for functions that don't explicitly return.
        // Void functions get `return`, non-void get Unreachable (caller
        // must ensure all paths return explicitly).
        if lowerer.builder.current_block_unterminated() {
            // An empty body ends where the function does; a report about
            // what it owes on the way out points there, not at the file's start.
            if lowerer.builder.current_span().end == 0 {
                lowerer.builder.set_span(fn_decl.span);
            }
            let implicit_ok = matches!(ret_ty, MirType::Void)
                || matches!(&ret_ty, MirType::Result { ok, .. } if matches!(ok.as_ref(), MirType::Void));
            if implicit_ok {
                let return_value = lowerer.empty_return_value();
                if lowerer.ensure_stack.is_empty() {
                    lowerer.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Return { value: return_value }));
                } else {
                    lowerer.builder.terminate(MirTerminator::dummy(MirTerminatorKind::CleanupReturn {
                        value: return_value,
                        cleanup_chain: lowerer.cleanup_chain(),
                    }));
                }
            } else {
                lowerer.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));
            }
        }

        // Every element borrow is released right after the call it was taken
        // for, at one of the two call-emission points that lower `mutate` args.
        // A leftover means some other call shape reached a `mutate` aggregate
        // param without going through those — the borrow would stay open and
        // the next push into that Vec would panic, a long way from the cause.
        debug_assert!(
            lowerer.elem_writebacks.is_empty(),
            "{}: {} element borrow(s) never released — a call path reached a \
             `mutate` aggregate parameter without a matching release",
            lowerer.parent_name,
            lowerer.elem_writebacks.len(),
        );

        let wrapper = if fallible_entry {
            let body = std::mem::replace(&mut lowerer.builder, BlockBuilder::new(own_id, entry_name, MirType::Void));
            lowerer.entry_wrapper(body_id, &ret_ty, entry_messages.as_deref());
            let mut wrapper = std::mem::replace(&mut lowerer.builder, body).finish();
            wrapper.is_entry = true;
            Some(wrapper)
        } else {
            None
        };

        let mut main_fn = lowerer.builder.finish();
        main_fn.instance = lowerer.instance.take();
        main_fn.is_extern_c = fn_decl.abi.is_some();
        main_fn.is_entry = is_entry_point && !fallible_entry;
        main_fn.span = decl.span;
        main_fn.inline_hint = fn_decl.attrs.iter().any(|a| a.is("inline"));
        let mut result = vec![main_fn];
        if let Some(mut wrapper) = wrapper {
            wrapper.span = decl.span;
            result.push(wrapper);
        }
        // A function lowering made up on the way (an ensure thunk, a wrapper
        // around a closure) has no declaration of its own; a stack overflow
        // caught at its entry is reported at the function it was made for.
        let made_for = result[0].id;
        result.extend(lowerer.synthesized_functions.into_iter().map(|mut f| {
            if f.span.end == 0 {
                f.span = decl.span;
            }
            f.made_for = Some(made_for);
            f
        }));
        for (key, c) in &const_init_thunks {
            result.extend(Self::lower_const_init(key, c, all_decls, ctx)?);
        }
        Ok(result)
    }

    /// `main` for a `main` that can return an error: call the body, and on
    /// the error side hand its `message()` to the runtime, which prints it
    /// and exits 1 (struct.targets/EX4). `messages` is `None` when the error
    /// has no message to call; the runtime then says only that main failed.
    fn entry_wrapper(&mut self, body: crate::FuncId, result_ty: &MirType, messages: Option<&[rask_mono::MessageCall]>) {
        let result = self.builder.alloc_temp(result_ty.clone());
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: Some(result),
            func: FunctionRef::func(body),
            args: Vec::new(),
        }));
        let failed = self.emit_option_tag(&MirOperand::Local(result), None);
        let err_block = self.builder.create_block();
        let ok_block = self.builder.create_block();
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
            cond: MirOperand::Local(failed),
            then_block: err_block,
            else_block: ok_block,
        }));

        self.builder.switch_to_block(err_block);
        let text = match (result_ty, messages) {
            (MirType::Result { err, .. }, Some(messages)) => {
                let payload = self.builder.alloc_temp((**err).clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: payload,
                    rvalue: self.payload_field(MirOperand::Local(result), result_ty, err),
                }));
                self.emit_error_message_text(messages, payload, err)
            }
            _ => None,
        };
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Call {
            dst: None,
            func: FunctionRef::reading("main_error_exit"),
            args: vec![match text {
                Some(text) => MirOperand::Local(text),
                None => MirOperand::Constant(MirConst::Int(0)),
            }],
        }));
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Unreachable));

        self.builder.switch_to_block(ok_block);
        self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Return { value: None }));
    }

    /// Evaluate a module-level constant initializer to a MIR constant.
    /// Only handles simple literals; complex expressions fall through.
    fn try_eval_const_init(&self, expr: &Expr, checked: Option<MirType>) -> Option<(MirOperand, MirType)> {
        if !const_init_is_literal(expr, checked.as_ref(), self.ctx) {
            return None;
        }
        match &expr.kind {
            ExprKind::Int(val, suffix) => {
                let ty = if let Some(ty) = checked {
                    ty
                } else {
                    match suffix {
                        Some(rask_ast::token::IntSuffix::I8) => MirType::I8,
                        Some(rask_ast::token::IntSuffix::I16) => MirType::I16,
                        Some(rask_ast::token::IntSuffix::I32) => MirType::I32,
                        Some(rask_ast::token::IntSuffix::U8) => MirType::U8,
                        Some(rask_ast::token::IntSuffix::U16) => MirType::U16,
                        Some(rask_ast::token::IntSuffix::U32) => MirType::U32,
                        Some(rask_ast::token::IntSuffix::U64)
                        | Some(rask_ast::token::IntSuffix::U64ByMagnitude) => MirType::U64,
                        Some(rask_ast::token::IntSuffix::I128)
                        | Some(rask_ast::token::IntSuffix::I128ByMagnitude) => MirType::I128,
                        Some(rask_ast::token::IntSuffix::U128)
                        | Some(rask_ast::token::IntSuffix::U128ByMagnitude) => MirType::U128,
                        _ => MirType::I64,
                    }
                };
                // `const F: f64 = 7` is the float 7.0: a float constant, not
                // an integer one that float arithmetic then reads.
                let konst = match ty {
                    MirType::I128 | MirType::U128 => MirConst::Int128(*val),
                    MirType::F32 | MirType::F64 => MirConst::Float(*val as f64),
                    _ => MirConst::Int(*val as i64),
                };
                Some((MirOperand::Constant(konst), ty))
            }
            ExprKind::Float(val, _) => {
                let ty = checked.unwrap_or(MirType::F64);
                Some((MirOperand::Constant(MirConst::Float(*val)), ty))
            }
            ExprKind::String(s) => Some((MirOperand::Constant(MirConst::String(s.clone())), MirType::Buffer)),
            ExprKind::Bytes(b) => Some((MirOperand::Constant(MirConst::Bytes(b.clone())), MirType::Buffer)),
            ExprKind::Bool(b) => Some((MirOperand::Constant(MirConst::Bool(*b)), MirType::Bool)),
            _ => None,
        }
    }

    /// Look up the type of an expression from the type checker.
    /// Returns None if type info is unavailable (e.g., in tests without full type checking).
    fn lookup_expr_type(&self, expr: &Expr) -> Option<MirType> {
        self.ctx.lookup_node_type(expr.id)
    }

    /// What a `for` over `expr` binds each turn, from the checker's type of
    /// `expr`: a range's bound type, an array's element, or what a `Vec`,
    /// `Sequence` or map projection (`m.keys()` is a `Sequence<K>`) holds.
    fn extract_iterator_elem_type(&self, expr: &Expr) -> Option<MirType> {
        let ty = self.ctx.lookup_raw_type(expr.id)?;
        match &*ty {
            Type::Generic { base, args } if self.ctx.type_defs.lang(rask_types::LangItem::Range) == Some(*base) => {
                args.first().map(|rask_types::GenericArg::Type(t)| self.ctx.type_to_mir(t))
            }
            _ => self.collection_elem_of_checker_type(&ty),
        }
    }

    /// The success payload of an Option/Result being bound, from the checker if
    /// it typed the node and from the value's own MIR type otherwise.
    ///
    /// The checker doesn't type every node, so `extract_payload_type` alone
    /// returns None often enough to matter — and the lowered value's type is
    /// sitting right there saying `Option(T)` or `Result { ok: T }`. Consulting
    /// it turns most "couldn't work out the payload" cases into an answer instead
    /// of a guess.
    pub(super) fn payload_type_of(&self, expr: &Expr, val_ty: &MirType) -> Option<MirType> {
        self.extract_payload_type(expr).or_else(|| match val_ty {
            MirType::Result { ok, .. } => Some(ok.as_ref().clone()),
            MirType::Option(inner) => Some(inner.as_ref().clone()),
            _ => None,
        })
    }

    /// As `payload_type_of`, for a site that knows whether the optional is
    /// niche-encoded.
    ///
    /// A niche optional carries no tag and no wrapper — a `Handle?` *is* a
    /// `Handle`, with `none` as a sentinel — so `val_ty` is already the payload
    /// type and there's no `Option` for the match above to see through.
    pub(super) fn payload_type_of_niche(
        &self,
        expr: &Expr,
        val_ty: &MirType,
        is_niche: bool,
    ) -> Option<MirType> {
        if is_niche {
            // A niche optional and its payload share a representation — `none`
            // is the null pointer, so there is no wrapper to unwrap. They do
            // not share a *type*: handing back `val_ty` bound `t` in
            // `x is Link<T> as t` at `Link<T>?`, so every later read of `t`
            // was lowered as an unwrap of an optional that isn't there. One
            // dereference too many, and `t.name` read through whatever the
            // first field held (#1179).
            return Some(
                Self::payload_of_mir(val_ty).unwrap_or_else(|| val_ty.clone()),
            );
        }
        self.payload_type_of(expr, val_ty)
    }

    /// The error payload, same two sources as `payload_type_of`.
    pub(super) fn err_type_of(&self, expr: &Expr, val_ty: &MirType) -> Option<MirType> {
        self.extract_err_type(expr).or_else(|| match val_ty {
            MirType::Result { err, .. } => Some(err.as_ref().clone()),
            _ => None,
        })
    }

    /// Extract the Ok/Some payload type from the raw type of an expression.
    /// For Option<T>, returns T. For Result<T, E>, returns T.
    /// MirType::Ptr is a legitimate result for Vec/Map/Channel/etc.,
    /// so the caller must not treat Ptr as "unresolved".
    fn extract_payload_type(&self, expr: &Expr) -> Option<MirType> {
        if let Some(ty) = self.ctx.lookup_raw_type(expr.id) {
            match &*ty {
                Type::Result { ok: inner, err } if **err == Type::None => {
                    Some(self.ctx.type_to_mir(inner))
                }
                Type::Result { ok, .. } => {
                    Some(self.ctx.type_to_mir(ok))
                }
                _ => None,
            }
        } else {
            None
        }
    }

    /// Ok/Some payload of an already-lowered MIR type.
    ///
    /// The backstop for `extract_payload_type`: stdlib bodies and post-mono
    /// copies carry synthesized node IDs the checker never typed, so the only
    /// record of the payload type is the scrutinee's own MIR type, built from
    /// the callee's declared return type. Without this an if-let over a stdlib
    /// `T or E` binds its payload as a bare i64 and method dispatch on the
    /// binding has no type to work from.
    pub(crate) fn payload_of_mir(ty: &MirType) -> Option<MirType> {
        match ty {
            MirType::Result { ok, .. } => Some((**ok).clone()),
            MirType::Option(inner) => Some((**inner).clone()),
            _ => None,
        }
    }

    /// Extract the Err payload type from the raw type of an expression.
    fn extract_err_type(&self, expr: &Expr) -> Option<MirType> {
        if let Some(ty) = self.ctx.lookup_raw_type(expr.id) {
            match &*ty {
                Type::Result { err, .. } => {
                    Some(self.ctx.type_to_mir(err))
                }
                _ => None,
            }
        } else {
            None
        }
    }

    /// Which side of a `T or E` a type test names: `true` the error (or
    /// absent) side, `false` the success side. The checker settled it once
    /// inference had (`PatternTarget::Side`).
    pub(crate) fn pattern_is_err_side(
        &self,
        pat: &rask_ast::expr::Pattern,
        name: &str,
        val_ty: &MirType,
    ) -> Result<bool, LoweringError> {
        // `none` is the absent side, whatever was recorded for it.
        if name == "none" {
            return Ok(true);
        }
        match self.pattern_target(pat) {
            Some(rask_types::PatternTarget::Side { err, .. }) => Ok(*err),
            // A variant of one side's enum: the side whose enum it is.
            Some(rask_types::PatternTarget::Variant { enum_id, .. }) => {
                let MirType::Result { err, .. } = val_ty else { return Ok(false) };
                let is_it = |t: &MirType| match t {
                    MirType::Enum(eid) => self
                        .ctx
                        .enum_layouts
                        .get(eid.id as usize)
                        .and_then(|l| l.key.as_ref())
                        .is_some_and(|k| k.id == *enum_id),
                    _ => false,
                };
                Ok(match err.as_ref() {
                    MirType::Union(members) => members.iter().any(is_it),
                    other => is_it(other),
                })
            }
            _ => Err(LoweringError::InvalidConstruct(format!(
                "type test `{name}` on `{val_ty:?}` has no side from the checker"
            ))),
        }
    }

    /// What the checker resolved `pat` to. `None` for a pattern built after
    /// checking, which never names a variant the checker didn't.
    pub(crate) fn pattern_target(&self, pat: &rask_ast::expr::Pattern) -> Option<&rask_types::PatternTarget> {
        self.ctx.typed?.pattern_targets.get(&pat.id)
    }

    /// Does `pat` name a variant rather than bind a value?
    pub(crate) fn pattern_names_variant(&self, pat: &rask_ast::expr::Pattern) -> bool {
        match self.pattern_target(pat) {
            Some(rask_types::PatternTarget::Variant { .. }) => true,
            Some(
                rask_types::PatternTarget::Binding
                | rask_types::PatternTarget::Side { .. }
                | rask_types::PatternTarget::Constant,
            ) => false,
            None => {
                crate::fallback::unresolved_pattern("lower/pattern_names_variant");
                false
            }
        }
    }

    /// Is `pat`, a bare name, a type test the checker recorded? A payload
    /// name the checker never recorded is a binding, so this asks without
    /// complaining about the missing record.
    pub(crate) fn pattern_tests_side(&self, pat: &rask_ast::expr::Pattern) -> bool {
        matches!(self.pattern_target(pat), Some(rask_types::PatternTarget::Side { .. }))
    }

    /// Is `pat` a bare name the checker found to be a constant
    /// (type.enums/PM9)? It tests the value against the constant.
    pub(crate) fn pattern_constant(&self, pat: &rask_ast::expr::Pattern) -> bool {
        matches!(self.pattern_target(pat), Some(rask_types::PatternTarget::Constant))
    }

    /// Does `pat`, a bare name, bind the value it matches? A recorded variant
    /// or type test doesn't.
    pub(crate) fn pattern_binds(&self, pat: &rask_ast::expr::Pattern) -> bool {
        match self.pattern_target(pat) {
            Some(rask_types::PatternTarget::Binding) => true,
            Some(_) => false,
            None => {
                crate::fallback::unresolved_pattern("lower/pattern_binds");
                true
            }
        }
    }

    /// The tag of the variant `pat` names, read from the enum `val_ty` is.
    /// `None` when `val_ty` isn't that enum: a binding, or a variant of one
    /// branch of a `T or E`.
    pub(crate) fn pattern_variant_tag(
        &self,
        pat: &rask_ast::expr::Pattern,
        val_ty: &MirType,
    ) -> Option<i64> {
        let MirType::Enum(eid) = val_ty else { return None };
        let layout = self.ctx.enum_layouts.get(eid.id as usize)?;
        let variant = match self.pattern_target(pat) {
            Some(rask_types::PatternTarget::Variant { enum_id, variant }) => {
                if layout.key.as_ref().is_some_and(|k| k.id != *enum_id) {
                    return None;
                }
                variant.as_str()
            }
            Some(
                rask_types::PatternTarget::Binding
                | rask_types::PatternTarget::Side { .. }
                | rask_types::PatternTarget::Constant { .. },
            ) => return None,
            None => {
                crate::fallback::unresolved_pattern("lower/pattern_variant_tag");
                return None;
            }
        };
        layout.variants.iter().find(|v| v.name == variant).map(|v| v.tag as i64)
    }

    /// Resolve a pattern to its expected discriminant tag using the scrutinee's
    /// real type. `r is DivError` on `T or DivError` routes to tag 1 (err) by
    /// type identity, not by the capitalization of "DivError".
    pub(crate) fn pattern_tag_in_type_context(
        &self,
        pattern: &rask_ast::expr::Pattern,
        val_ty: &MirType,
    ) -> Result<i64, LoweringError> {
        use rask_ast::expr::PatternKind;
        if let Some(rask_types::PatternTarget::Side { err, .. }) = self.pattern_target(pattern) {
            return Ok(*err as i64);
        }
        match &pattern.kind {
            PatternKind::Ident(name) if !self.pattern_binds(pattern) => {
                if let Some(tag) = self.pattern_variant_tag(pattern, val_ty) {
                    return Ok(tag);
                }
                // Not a variant of the scrutinee's own enum: on a `T or E` a
                // name picks a side.
                if matches!(val_ty, MirType::Result { .. } | MirType::Option(_)) {
                    return Ok(self.pattern_is_err_side(pattern, name, val_ty)? as i64);
                }
                Ok(0)
            }
            PatternKind::Ident(_) => Ok(0),
            PatternKind::TypePat { ty, .. } => Ok(self.pattern_is_err_side(pattern, &type_pat_name(ty), val_ty)? as i64),
            // A named variant is a variant like a positional one: `s is
            // Rect(w, h)` tested against tag 0 whatever `Rect` was, so it was
            // true of every first variant and of nothing else.
            PatternKind::Constructor { .. } | PatternKind::Struct { .. } => {
                Ok(self.pattern_variant_tag(pattern, val_ty).unwrap_or(0))
            }
            _ => Ok(0),
        }
    }

    /// Which member of a union a type is, by position as written.
    pub(crate) fn union_member_index(&self, union_ty: &MirType, member: &MirType) -> Option<usize> {
        let MirType::Union(members) = union_ty else {
            return None;
        };
        if let Some(i) = members.iter().position(|m| m == member) {
            return Some(i);
        }
        // A member that never got a layout lowers to something anonymous, so
        // compare by nominal name when the types themselves don't match.
        let name = self.mir_type_name(member)?;
        members
            .iter()
            .position(|m| self.mir_type_name(m).as_deref() == Some(name.as_str()))
    }

    /// Put a member value into its union's `[member index][payload]` layout.
    ///
    /// The operand twin of `wrap_union_member`, which takes a local because the
    /// `try` path already has one. Returns `None` when the value isn't a member
    /// of this union, so the caller can fall through to whatever it did before.
    fn wrap_operand_into_union(
        &mut self,
        val: &MirOperand,
        src_ty: &MirType,
        union_ty: &MirType,
    ) -> Option<MirOperand> {
        let MirType::Union(members) = union_ty else {
            return None;
        };
        if matches!(src_ty, MirType::Union(_)) {
            return None;
        }
        let index = self.union_member_index(union_ty, src_ty)?;
        let member = members.get(index)?.clone();

        let slot = self.fresh_aggregate(union_ty.clone());
        self.store_wrapper_tag(slot, union_ty, index as i64);
        self.store_wrapper_payload(slot, union_ty, val.clone(), &member);
        Some(MirOperand::Local(slot))
    }

    /// Check if an expression's type is niche-optimized Option<Handle<T>>.
    fn is_niche_option_expr(&self, expr: &Expr) -> bool {
        self.niche_sentinel_of_expr(expr).is_some()
    }

    /// The `none` word for an expression whose checker type is a niche option.
    fn niche_sentinel_of_expr(&self, expr: &Expr) -> Option<i64> {
        let ty = self.ctx.lookup_raw_type(expr.id)?;
        self.ctx.niche_option_sentinel(&ty)
    }

    /// Same question, with the lowered type as a second opinion. A `Handle?`
    /// field inside a pool element often has no checker type to read — the
    /// element's fields aren't typed at the use site — and reading it as a
    /// tagged option then tested a tag that isn't there (#438).
    ///
    /// This is the answer. `is_niche_option_expr` on its own is only right
    /// where there is no lowered type to consult; three call sites used to
    /// spell this out inline instead, which is how the checker-only version
    /// kept getting used where a MIR type was sitting right there.
    pub(crate) fn option_is_niche(&self, expr: &Expr, ty: &MirType) -> bool {
        self.option_niche(expr, ty).is_some()
    }

    /// `option_is_niche`, and which word means `none` when it is one.
    ///
    /// The lowered type answers first. It knows whether this is a handle or a
    /// link, and those have different sentinels; the checker type is the
    /// fallback for the case `option_is_niche` exists for, where there is no
    /// useful MIR type at the use site.
    pub(crate) fn option_niche(&self, expr: &Expr, ty: &MirType) -> Option<i64> {
        if let Some(sentinel) = mir_niche_none(ty) {
            return Some(sentinel);
        }
        // A lowered `Option` whose payload is a settled non-niche type has
        // already answered: it carries a tag, and the checker must not talk us
        // out of reading it. The two can disagree — a stub whose MIR return
        // type is a tagged `i64?` where the checker says `Handle<T>?` — and
        // taking the checker's word there emitted a sentinel compare against a
        // slot address.
        if matches!(ty, MirType::Option(inner)
            if !inner.is_niche_payload() && !matches!(**inner, MirType::Ptr))
        {
            return None;
        }
        self.niche_sentinel_of_expr(expr)
    }

    /// `option_is_niche` for a value that's already lowered — reads the MIR
    /// type off the operand's local.
    pub(crate) fn option_operand_niche(&self, expr: &Expr, op: &MirOperand) -> Option<i64> {
        if let MirOperand::Local(id) = op {
            if let Some(s) = self.builder.local_type(*id).as_ref().and_then(mir_niche_none) {
                return Some(s);
            }
        }
        self.niche_sentinel_of_expr(expr)
    }

    /// Emit a tag-equivalent check for an option value.
    ///
    /// Returns a local that is 0 for Some, non-zero for None — matching
    /// the tag convention used by branches. Works for both niche-optimized
    /// (compare-to-sentinel) and tagged union (EnumTag load) options.
    fn emit_option_tag(&mut self, value: &MirOperand, niche: Option<i64>) -> LocalId {
        if let Some(sentinel) = niche {
            let result = self.builder.alloc_temp(MirType::U8);
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: result,
                rvalue: MirRValue::BinaryOp {
                    op: crate::operand::BinOp::Eq,
                    left: value.clone(),
                    right: MirOperand::Constant(MirConst::Int(sentinel)),
                },
            }));
            result
        } else {
            let result = self.builder.alloc_temp(self.stored_tag_type(value));
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                dst: result,
                rvalue: MirRValue::EnumTag { value: value.clone() },
            }));
            result
        }
    }

    /// The type a tag read off `value` has: the width its enum's layout
    /// stores. A byte for the usual enum, two for one with over 256 variants,
    /// more for a backed one. Wrappers (`T?`, `T or E`) keep a byte.
    fn stored_tag_type(&self, value: &MirOperand) -> MirType {
        let MirOperand::Local(id) = value else { return MirType::U8 };
        match self.builder.local_type(*id) {
            Some(MirType::Enum(eid)) => self
                .ctx
                .enum_layouts
                .get(eid.id as usize)
                .map_or(MirType::U8, |l| self.ctx.type_to_mir(&l.tag_ty)),
            _ => MirType::U8,
        }
    }

    /// Read a wrapper's payload as `arm`: at the offset the wrapper's layout
    /// gives, in place for an aggregate and loaded at its own width for a
    /// scalar. The offset is the base local's own when it is a wrapper, and
    /// `wrapper_ty`'s otherwise.
    ///
    /// Saying both outright is the point. When `ok` and `err` disagree about
    /// being an aggregate, codegen can't tell from the wrapper which one is
    /// being read (#383/#389).
    pub(crate) fn payload_field(
        &self,
        base: MirOperand,
        wrapper_ty: &MirType,
        arm: &MirType,
    ) -> MirRValue {
        let stored = match &base {
            MirOperand::Local(id) => self.builder.local_type(*id).filter(|t| rask_layout::wrapper_of(t, self.ctx.target()).is_some()),
            _ => None,
        };
        let wrapper = stored.as_ref().unwrap_or(wrapper_ty);
        MirRValue::Field {
            byte_offset: Some(rask_layout::payload_offset_of(wrapper, self.ctx.target())),
            access: FieldAccess::for_field(arm, rask_layout::size_of(arm, self.ctx.target())),
            base,
            field_index: 0,
        }
    }

    /// Extract the payload of a `T?` or one side of a `T or E` into a new
    /// local. A niche option is its payload.
    fn emit_option_payload(
        &mut self,
        value: MirOperand,
        payload_ty: MirType,
        is_niche: bool,
    ) -> LocalId {
        let result = self.builder.alloc_temp(payload_ty.clone());
        let rvalue = if is_niche {
            MirRValue::Use(value)
        } else {
            // The container has the last word on how the payload is *stored*.
            // `Map.get` returns `i64?` — a pointer to the map's own value — while
            // the checker calls the payload a `User`. Addressing the container
            // instead of loading that pointer handed back the address of the tag,
            // so `self.users.get(id) ?? …` read a User out of the option's own
            // first bytes and `/users/1` segfaulted.
            let stored = match &value {
                MirOperand::Local(id) => self.builder.local_type(*id),
                _ => None,
            };
            let arm = match &stored {
                Some(MirType::Option(inner)) => (**inner).clone(),
                _ => payload_ty.clone(),
            };
            let wrapper = stored.unwrap_or_else(|| MirType::Option(Box::new(payload_ty)));
            self.payload_field(value, &wrapper, &arm)
        };
        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: result, rvalue }));
        result
    }

    /// Look up a user enum variant's field types, keyed by variant name.
    /// Returns (mir type, absolute byte offset within the enum, field size)
    /// per field, in declaration order. `None` when `scrutinee_ty` isn't a
    /// user enum or the variant/layout can't be found (Option/Result, whose
    /// payload comes from `extract_payload_type` instead).
    ///
    /// `checked` is the checker's type of the enum value. A generic enum's
    /// shared layout holds a one-word placeholder where a payload was declared
    /// as a type parameter; the field's type comes from `checked` instead, so
    /// `Maybe<f64>`'s `Has(x)` binds an `f64`, not its bits.
    pub(super) fn variant_field_types(
        &self,
        scrutinee_ty: &MirType,
        checked: Option<&Type>,
        variant_name: &str,
    ) -> Option<Vec<(MirType, u32, u32)>> {
        let MirType::Enum(crate::types::EnumLayoutId { id: idx, .. }) = scrutinee_ty else {
            return None;
        };
        let layout = self.ctx.enum_layouts.get(*idx as usize)?;
        let bare_name = variant_name.rsplit('.').next().unwrap_or(variant_name);
        let variant = layout.variants.iter().find(|v| v.name == bare_name)?;
        Some(variant.fields.iter().enumerate().map(|(i, f)| {
            let ty = self.ctx
                .variant_payload_mir(checked, bare_name, i)
                .unwrap_or_else(|| self.ctx.type_to_mir(&f.ty));
            (ty, variant.payload_offset + f.offset, f.size)
        }).collect())
    }

    /// Field names of a named variant of the enum `scrutinee_ty`, in
    /// declaration order.
    fn variant_field_names(&self, scrutinee_ty: &MirType, variant_name: &str) -> Option<Vec<String>> {
        let MirType::Enum(crate::types::EnumLayoutId { id: idx, .. }) = scrutinee_ty else {
            return None;
        };
        let layout = self.ctx.enum_layouts.get(*idx as usize)?;
        let bare_name = variant_name.rsplit('.').next().unwrap_or(variant_name);
        let variant = layout.variants.iter().find(|v| v.name == bare_name)?;
        Some(variant.fields.iter().map(|f| f.name.clone()).collect())
    }

    /// Whether `pattern` binds a name anywhere inside a variant's fields.
    fn binds_any(&self, pattern: &rask_ast::expr::Pattern) -> bool {
        use rask_ast::expr::PatternKind;
        let binds = |f: &rask_ast::expr::Pattern| match &f.kind {
            PatternKind::Ident(_) => self.pattern_binds(f),
            PatternKind::TypePat { binding, .. } => binding.is_some(),
            _ => self.binds_any(f),
        };
        match &pattern.kind {
            PatternKind::Constructor { fields, .. } => fields.iter().any(binds),
            PatternKind::Struct { fields, .. } => fields.iter().any(|(_, _, f)| binds(f)),
            PatternKind::Tuple(parts) => parts.iter().any(binds),
            _ => false,
        }
    }

    /// Whether a variant field's pattern needs testing at runtime: a nested
    /// variant, a type test, or a literal or range somewhere inside one. A bare
    /// name that binds, or `_`, takes any value.
    pub(super) fn nested_needs_test(&self, pattern: &rask_ast::expr::Pattern) -> bool {
        use rask_ast::expr::PatternKind;
        match &pattern.kind {
            PatternKind::Wildcard => false,
            PatternKind::Ident(_) => !self.pattern_binds(pattern),
            _ => true,
        }
    }

    /// Does a field's pattern ask what the field holds: a type or `none` on a
    /// union or optional field (`result: IoError`, `val: i64 as n`), or the
    /// variant an enum-typed field is? Tested on the field's own value, the way
    /// the same pattern tests a `T or E` that isn't in a field.
    pub(super) fn field_pattern_tests_type(&self, pattern: &rask_ast::expr::Pattern) -> bool {
        use rask_ast::expr::PatternKind;
        match &pattern.kind {
            PatternKind::Ident(_) => !self.pattern_binds(pattern),
            PatternKind::TypePat { .. } => true,
            _ => false,
        }
    }

    /// Branch to `fail` unless the field `value` (a `ty`, which the checker
    /// calls `checked`) passes the type test `pattern`; carry on in the block
    /// where it does.
    pub(super) fn emit_field_type_test(
        &mut self,
        value: &MirOperand,
        ty: &MirType,
        checked: Option<&Type>,
        pattern: &rask_ast::expr::Pattern,
        fail: BlockId,
    ) -> Result<(), LoweringError> {
        let niche = self.field_niche(ty, checked);
        let test = self.emit_is_test_typed(checked, value, ty, niche, pattern, fail)?;
        self.field_type_tests.insert(pattern.id, test);
        Ok(())
    }

    /// Bind the name a passed type test (`result: IoError as e`) gives the
    /// field's payload. A pattern with no `as` binds nothing. The test that
    /// passed (`emit_field_type_test`) says where a flat `T? or E`'s payload
    /// sits.
    pub(super) fn bind_field_type_pattern(
        &mut self,
        value: &MirOperand,
        ty: &MirType,
        checked: Option<&Type>,
        pattern: &rask_ast::expr::Pattern,
    ) {
        // `T` without `as` names a type to test and binds nothing.
        if matches!(&pattern.kind, rask_ast::expr::PatternKind::TypePat { binding: None, .. }) {
            return;
        }
        let Some(test) = self.field_type_tests.remove(&pattern.id) else {
            return;
        };
        let niche = self.field_niche(ty, checked);
        let payload_ty = match (niche, ty) {
            (Some(_), _) => Some(Self::payload_of_mir(ty).unwrap_or_else(|| ty.clone())),
            (None, MirType::Result { err, .. }) if Self::is_flat_two_layer(ty) => Some((**err).clone()),
            (None, _) => Self::payload_of_mir(ty),
        };
        self.bind_tested_pattern_typed(&test, pattern, checked, value.clone(), payload_ty, niche.is_some(), ty);
    }

    /// Which word means `none` in a field that is an optional, from its lowered
    /// type and then the checker's.
    fn field_niche(&self, ty: &MirType, checked: Option<&Type>) -> Option<i64> {
        if let Some(sentinel) = mir_niche_none(ty) {
            return Some(sentinel);
        }
        if matches!(ty, MirType::Option(inner) if !inner.is_niche_payload() && !matches!(**inner, MirType::Ptr)) {
            return None;
        }
        self.ctx.niche_option_sentinel(checked?)
    }

    /// Test `pattern` against `value`, a `ty`, branching to `fail` when it
    /// doesn't match. Returns in the block where it did.
    ///
    /// For a pattern nested inside a variant's field: `Outer.Wrapped(Inner.Bad(m))`
    /// tests `Wrapped` with the switch and `Bad` here. Each level reads its tag
    /// only after the level above has passed, so a payload is never read as a
    /// variant it isn't. Nothing is bound: `bind_pattern_fields` does that once
    /// the whole test has passed. Before this the inner tag wasn't tested at all,
    /// so `Wrapped(Inner.Good(_))` took the first `Wrapped` arm, and the inner
    /// binding was never made (#1645).
    ///
    /// `checked` is the checker's type of `value`, which says what a generic
    /// enum's payload holds where its layout only has a placeholder.
    pub(super) fn emit_subpattern_test(
        &mut self,
        value: &MirOperand,
        ty: &MirType,
        checked: Option<&Type>,
        pattern: &rask_ast::expr::Pattern,
        fail: BlockId,
    ) -> Result<(), LoweringError> {
        use rask_ast::expr::{Pattern, PatternKind};
        match &pattern.kind {
            PatternKind::Wildcard => Ok(()),
            PatternKind::Ident(_) if self.pattern_binds(pattern) => Ok(()),
            PatternKind::Ident(_) if self.pattern_constant(pattern) => {
                let pass = self.builder.create_block();
                self.emit_pattern_test(value, pattern, pass, fail)?;
                self.builder.switch_to_block(pass);
                Ok(())
            }
            PatternKind::TypePat { .. } => self.emit_field_type_test(value, ty, checked, pattern, fail),
            PatternKind::Ident(_) if !self.pattern_names_variant(pattern) => {
                self.emit_field_type_test(value, ty, checked, pattern, fail)
            }
            // A variant of the error side of a `T or E`, or of one member of a
            // union, in a part of the value: the side tag, the member index and
            // the variant tag, each read once the one above held. The same test
            // `x is E.Variant(..)` runs on a value of that type.
            PatternKind::Constructor { .. } | PatternKind::Struct { .. } | PatternKind::Ident(_)
                if matches!(ty, MirType::Result { .. } | MirType::Union(_))
                    && self.deep_result_path(pattern, ty).is_some() =>
            {
                self.emit_field_type_test(value, ty, checked, pattern, fail)
            }
            PatternKind::Literal(_) | PatternKind::Range { .. } => {
                let pass = self.builder.create_block();
                self.emit_pattern_test(value, pattern, pass, fail)?;
                self.builder.switch_to_block(pass);
                Ok(())
            }
            // A named variant tests like its positional spelling.
            // A struct has no tag to test: its field patterns are the test.
            PatternKind::Struct { fields, .. } if matches!(ty, MirType::Struct(_)) => {
                for (local, field_ty, field_checked, field_pat) in
                    self.read_struct_pattern_fields(value, ty, checked, fields, "__sub")
                {
                    self.emit_subpattern_test(
                        &MirOperand::Local(local), &field_ty, field_checked.as_ref(), field_pat, fail,
                    )?;
                }
                Ok(())
            }
            PatternKind::Tuple(pats) => {
                for (local, elem_ty, elem_checked, elem_pat) in
                    self.read_tuple_pattern_elems(value, ty, checked, pats, "__sub")
                {
                    self.emit_subpattern_test(
                        &MirOperand::Local(local), &elem_ty, elem_checked.as_ref(), elem_pat, fail,
                    )?;
                }
                Ok(())
            }
            PatternKind::Struct { name, fields, .. } => {
                let Some(names) = self.variant_field_names(ty, name) else {
                    return Err(LoweringError::InvalidConstruct(format!(
                        "`{name} {{ … }}` nested in a variant pattern needs an enum or struct \
                         field, found `{ty:?}`"
                    )));
                };
                let positional = names
                    .iter()
                    .map(|n| {
                        fields.iter().find(|(f, _, _)| f == n).map_or_else(|| Pattern::new(rask_ast::NodeId::DUMMY, PatternKind::Wildcard, rask_ast::Span::new(0, 0)), |(_, _, p)| p.clone())
                    })
                    .collect();
                // The same pattern, its fields in declaration order; a field it
                // doesn't name is a `_` nothing looks up.
                let as_constructor =
                    Pattern::new(pattern.id, PatternKind::Constructor { name: name.clone(), fields: positional, as_type: None, name_span: rask_ast::Span::new(0, 0) }, pattern.span);
                self.emit_subpattern_test(value, ty, checked, &as_constructor, fail)
            }
            PatternKind::Ident(name) | PatternKind::Constructor { name, .. } => {
                let fields: &[Pattern] = match &pattern.kind {
                    PatternKind::Constructor { fields, .. } => fields,
                    _ => &[],
                };
                let (Some(tag), Some(field_types)) =
                    (self.pattern_variant_tag(pattern, ty), self.variant_field_types(ty, checked, name))
                else {
                    return Err(LoweringError::InvalidConstruct(format!(
                        "`{name}` nested in a variant pattern names no variant of the \
                         field's type `{ty:?}`; only an enum's own variants nest so far"
                    )));
                };
                let tag_local = self.emit_enum_tag(value.clone());
                let is_variant = self.emit_eq_const(tag_local, tag);
                let pass = self.builder.create_block();
                self.builder.terminate(MirTerminator::dummy(MirTerminatorKind::Branch {
                    cond: MirOperand::Local(is_variant),
                    then_block: pass,
                    else_block: fail,
                }));
                self.builder.switch_to_block(pass);
                for (j, field_pat) in fields.iter().enumerate() {
                    if !self.nested_needs_test(field_pat) {
                        continue;
                    }
                    let Some((field_ty, off, sz)) = field_types.get(j).cloned() else {
                        return Err(LoweringError::InvalidConstruct(format!(
                            "`{name}` has {} fields, the pattern names {}",
                            field_types.len(),
                            fields.len(),
                        )));
                    };
                    let inner = self.builder.alloc_temp(field_ty.clone());
                    self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                        dst: inner,
                        rvalue: MirRValue::Field {
                            base: value.clone(),
                            field_index: j as u32,
                            byte_offset: Some(off),
                            access: FieldAccess::for_field(&field_ty, sz),
                        },
                    }));
                    let field_checked = self.ctx.variant_payload_type(checked, name, j);
                    if field_types.len() == 1 {
                        self.note_sole_part(value, inner, field_checked.as_ref());
                    }
                    self.emit_subpattern_test(
                        &MirOperand::Local(inner), &field_ty, field_checked.as_ref(), field_pat, fail,
                    )?;
                }
                Ok(())
            }
            PatternKind::Or(_) => Err(LoweringError::InvalidConstruct(
                "an or-pattern reached a nested test: `expand_or` should have split it".to_string(),
            )),
        }
    }

    /// Read each field a struct pattern names out of the struct `value` into a
    /// local of its own: the local, its lowered type, the checker's type for
    /// it (instantiated when the struct's type is known) and its pattern.
    fn read_struct_pattern_fields<'p>(
        &mut self,
        value: &MirOperand,
        ty: &MirType,
        checked: Option<&Type>,
        fields: &'p [(String, rask_ast::Span, rask_ast::expr::Pattern)],
        local_prefix: &str,
    ) -> Vec<(LocalId, MirType, Option<Type>, &'p rask_ast::expr::Pattern)> {
        let instantiated = checked.and_then(|c| self.struct_fields_of(c));
        let mut reads = Vec::new();
        for (field_name, _, field_pat) in fields {
            let Some((field_idx, field_layout)) = self.struct_field(ty, field_name) else {
                continue;
            };
            let field_checked = instantiated
                .as_ref()
                .and_then(|fs| fs.iter().find(|(n, _)| n == field_name))
                .map(|(_, t)| t.clone())
                .unwrap_or_else(|| field_layout.ty.clone());
            let field_ty = self.ctx.type_to_mir(&field_checked);
            let local = self.builder.alloc_local(format!("{local_prefix}_{field_name}"), field_ty.clone());
            self.read_layout_field(
                local, value.clone(), field_idx as u32, &field_layout, &field_ty, field_layout.offset,
            );
            reads.push((local, field_ty, Some(field_checked), field_pat));
        }
        reads
    }

    /// Read each element a tuple pattern names out of the tuple `value`, as
    /// `read_struct_pattern_fields` does for a struct's fields.
    fn read_tuple_pattern_elems<'p>(
        &mut self,
        value: &MirOperand,
        ty: &MirType,
        checked: Option<&Type>,
        pats: &'p [rask_ast::expr::Pattern],
        local_prefix: &str,
    ) -> Vec<(LocalId, MirType, Option<Type>, &'p rask_ast::expr::Pattern)> {
        let checked_elems = match checked {
            Some(Type::Tuple(elems)) => Some(elems.as_slice()),
            _ => None,
        };
        let mut reads = Vec::new();
        for (j, pat) in pats.iter().enumerate() {
            let elem_checked = checked_elems.and_then(|e| e.get(j)).cloned();
            let elem_ty = match (ty, &elem_checked) {
                (MirType::Tuple(parts), _) if j < parts.len() => parts[j].clone(),
                (_, Some(c)) => self.ctx.type_to_mir(c),
                _ => continue,
            };
            let local = self.builder.alloc_local(format!("{local_prefix}_{j}"), elem_ty.clone());
            // Where the element sits, so the ownership check knows which
            // part a name bound here is: `((a, b), n)` binding `b` is
            // `t.0.1`, not all of `t.0`.
            let rvalue = match ty {
                MirType::Tuple(parts) => self.tuple_part(value.clone(), parts, j),
                _ => MirRValue::Field { base: value.clone(), field_index: j as u32, byte_offset: None, access: FieldAccess::Word },
            };
            self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign { dst: local, rvalue }));
            reads.push((local, elem_ty, elem_checked, pat));
        }
        reads
    }

    /// Bind what one part of a nested pattern names, out of the local that
    /// holds that part: a plain name takes it, a type test binds its payload,
    /// and a pattern with parts of its own binds inside it.
    fn bind_field_value(
        &mut self,
        value: MirOperand,
        field_ty: MirType,
        field_checked: Option<&Type>,
        field_pat: &rask_ast::expr::Pattern,
    ) {
        use rask_ast::expr::PatternKind;
        match &field_pat.kind {
            PatternKind::Ident(binding) if self.pattern_binds(field_pat) => {
                let bound = self.builder.alloc_local(binding.clone(), field_ty.clone());
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: bound,
                    rvalue: MirRValue::Use(value),
                }));
                self.locals.insert(binding.clone(), (bound, field_ty));
            }
            PatternKind::TypePat { .. } => {
                self.bind_field_type_pattern(&value, &field_ty, field_checked, field_pat);
            }
            PatternKind::Constructor { .. } | PatternKind::Struct { .. } | PatternKind::Tuple(_) => {
                self.bind_pattern_fields(field_pat, value, None, false, &field_ty, field_checked);
            }
            _ => {}
        }
    }

    /// Bind the names `pattern` introduces, reading them out of `value`.
    /// `checked` is the checker's type of `value`: a generic enum's payload
    /// takes its type from there, never from the layout's placeholder.
    pub(super) fn bind_pattern_fields(
        &mut self,
        pattern: &rask_ast::expr::Pattern,
        value: MirOperand,
        payload_ty: Option<MirType>,
        is_niche: bool,
        scrutinee_ty: &MirType,
        checked: Option<&Type>,
    ) {
        use rask_ast::expr::{Pattern, PatternKind};
        // A pattern that was tested as a whole on a `T or E` or a union binds
        // along the path that test took.
        if !matches!(&pattern.kind, PatternKind::TypePat { .. })
            && self.field_type_tests.contains_key(&pattern.id)
        {
            self.bind_field_type_pattern(&value, scrutinee_ty, checked, pattern);
            return;
        }
        match &pattern.kind {
            // A named variant binds like its positional spelling: each field's
            // pattern at that field's index, `_` for the ones it leaves out.
            PatternKind::Struct { name, fields, .. }
                if self.variant_field_names(scrutinee_ty, name).is_some() =>
            {
                let names = self.variant_field_names(scrutinee_ty, name).unwrap_or_default();
                let positional = names
                    .iter()
                    .map(|n| {
                        fields
                            .iter()
                            .find(|(f, _, _)| f == n)
                            .map_or_else(|| Pattern::new(rask_ast::NodeId::DUMMY, PatternKind::Wildcard, rask_ast::Span::new(0, 0)), |(_, _, p)| p.clone())
                    })
                    .collect();
                // The same pattern, its fields in declaration order; a field it
                // doesn't name is a `_` nothing looks up.
                let as_constructor =
                    Pattern::new(pattern.id, PatternKind::Constructor { name: name.clone(), fields: positional, as_type: None, name_span: rask_ast::Span::new(0, 0) }, pattern.span);
                self.bind_pattern_fields(&as_constructor, value, payload_ty, is_niche, scrutinee_ty, checked);
            }
            // A struct or tuple pattern nested in a variant's field: read each
            // part it names and bind inside it.
            PatternKind::Struct { fields, .. } if matches!(scrutinee_ty, MirType::Struct(_)) => {
                for (local, field_ty, field_checked, field_pat) in
                    self.read_struct_pattern_fields(&value, scrutinee_ty, checked, fields, "__bind")
                {
                    self.bind_field_value(MirOperand::Local(local), field_ty, field_checked.as_ref(), field_pat);
                }
            }
            PatternKind::Tuple(pats) => {
                for (local, elem_ty, elem_checked, elem_pat) in
                    self.read_tuple_pattern_elems(&value, scrutinee_ty, checked, pats, "__bind")
                {
                    self.bind_field_value(MirOperand::Local(local), elem_ty, elem_checked.as_ref(), elem_pat);
                }
            }
            PatternKind::Constructor { name, fields, .. } => {
                // User enums carry a distinct type per field (e.g. `Circle(f64)`
                // vs `Rectangle(f64, f64)`); `payload_ty` is only a single type
                // (from extract_payload_type, which only understands Option/Result),
                // so look up each field's real type from the enum layout when one
                // exists. Falls back to `payload_ty` for niche Option/Result values.
                let variant_fields = self.variant_field_types(scrutinee_ty, checked, name);
                for (i, field_pat) in fields.iter().enumerate() {
                    if let (PatternKind::Ident(name), false) = (&field_pat.kind, self.pattern_tests_side(field_pat)) {
                        let demand = || payload_ty.clone().unwrap_or_else(|| {
                            crate::fallback::unknown_type("lower/mod:constructor_payload")
                        });
                        let (field_ty, field_loc) = if let Some(ref vf) = variant_fields {
                            vf.get(i)
                                .map(|(ty, off, sz)| (ty.clone(), Some((*off, *sz))))
                                .unwrap_or_else(|| (demand(), None))
                        } else {
                            (demand(), None)
                        };
                        let local = self.builder.alloc_local(name.clone(), field_ty.clone());
                        self.locals.insert(name.clone(), (local, field_ty.clone()));
                        let rvalue = if is_niche {
                            // Niche: the value IS the payload
                            MirRValue::Use(value.clone())
                        } else {
                            MirRValue::Field {
                                base: value.clone(),
                                field_index: i as u32,
                                byte_offset: field_loc.map(|(off, _)| off),
                                access: field_loc.map_or(FieldAccess::Word, |(_, sz)| {
                                    FieldAccess::for_field(&field_ty, sz)
                                }),
                            }
                        };
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                            dst: local,
                            rvalue,
                        }));
                    } else if self.binds_any(field_pat) && !is_niche {
                        // A nested variant pattern: its tags were tested before
                        // binding, so the field holds that variant. Read it out
                        // and bind inside it the same way (#1645).
                        let Some((field_ty, off, sz)) =
                            variant_fields.as_ref().and_then(|vf| vf.get(i).cloned())
                        else {
                            continue;
                        };
                        let inner = self.builder.alloc_temp(field_ty.clone());
                        self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                            dst: inner,
                            rvalue: MirRValue::Field {
                                base: value.clone(),
                                field_index: i as u32,
                                byte_offset: Some(off),
                                access: FieldAccess::for_field(&field_ty, sz),
                            },
                        }));
                        let field_checked = self.ctx.variant_payload_type(checked, name, i);
                        if matches!(&field_pat.kind, PatternKind::TypePat { .. }) {
                            self.bind_field_type_pattern(
                                &MirOperand::Local(inner), &field_ty, field_checked.as_ref(), field_pat,
                            );
                        } else {
                            self.bind_pattern_fields(
                                field_pat, MirOperand::Local(inner), None, false, &field_ty,
                                field_checked.as_ref(),
                            );
                        }
                    }
                    // Wildcard, Literal in field position — skip binding
                }
            }
            // ER23/ER27: `Type as name` on an option or a flat `T? or E`'s
            // error side binds the payload the caller names. A plain `T or E`
            // binds along its result path instead (`bind_result_path`).
            PatternKind::TypePat { binding: Some(name), .. } => {
                let bound_ty = payload_ty.clone().unwrap_or_else(|| {
                    crate::fallback::unknown_type("lower/mod:typepat_payload")
                });
                let local = self.builder.alloc_local(name.clone(), bound_ty.clone());
                let rvalue = if is_niche {
                    MirRValue::Use(value.clone())
                } else {
                    self.payload_field(value.clone(), scrutinee_ty, &bound_ty)
                };
                self.builder.push_stmt(MirStmt::dummy(MirStmtKind::Assign {
                    dst: local,
                    rvalue,
                }));
                self.locals.insert(name.clone(), (local, bound_ty.clone()));
            }
            // Ident that is a variant name: no binding (pure match)
            // Ident that is a variable: this shouldn't reach here (it's a binding, not a match)
            _ => {}
        }
    }

    /// Collect free variables in a closure body — names used but not defined
    /// within the closure itself (params or local bindings).
    fn collect_free_vars(
        &self,
        body: &Expr,
        params: &[rask_ast::expr::ClosureParam],
    ) -> Vec<FreeVar> {
        let mut free = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let bound: std::collections::HashSet<String> =
            params.iter().map(|p| p.name.clone()).collect();
        self.walk_free_vars(body, &bound, &mut seen, &mut free);
        free
    }

    /// Capture `name` if it's a local of the enclosing frame that the closure
    /// hasn't bound itself.
    fn note_free_name(
        &self,
        name: &str,
        id: rask_ast::NodeId,
        bound: &std::collections::HashSet<String>,
        seen: &mut std::collections::HashSet<String>,
        free: &mut Vec<FreeVar>,
    ) {
        if bound.contains(name) || seen.contains(name) {
            return;
        }
        if let Some((local_id, ty)) = self.locals.get(name) {
            // A module const lives in no frame: the closure body brings it in
            // itself, as any function does. Captured, a closure handed to C
            // had nowhere to read it from (#2177).
            if self.builder.is_const(*local_id) {
                return;
            }
            seen.insert(name.to_string());
            free.push(FreeVar {
                name: name.to_string(),
                outer: *local_id,
                ty: ty.clone(),
                moves: self.ctx.move_cause(id),
                read: Some(id),
            });
        }
    }

    /// A constant in a pattern (type.enums/PM9) reads the constant, so the
    /// closure captures it the way it captures `n == MAX`.
    fn walk_pattern_constants(
        &self,
        pattern: &rask_ast::expr::Pattern,
        bound: &std::collections::HashSet<String>,
        seen: &mut std::collections::HashSet<String>,
        free: &mut Vec<FreeVar>,
    ) {
        use rask_ast::expr::PatternKind;
        match &pattern.kind {
            PatternKind::Ident(name) => {
                if self.pattern_constant(pattern) && !name.contains('.') {
                    self.note_free_name(name, pattern.id, bound, seen, free);
                }
            }
            PatternKind::Constructor { fields, .. } => {
                for p in fields { self.walk_pattern_constants(p, bound, seen, free); }
            }
            PatternKind::Struct { fields, .. } => {
                for (_, _, p) in fields { self.walk_pattern_constants(p, bound, seen, free); }
            }
            PatternKind::Tuple(elems) | PatternKind::Or(elems) => {
                for p in elems { self.walk_pattern_constants(p, bound, seen, free); }
            }
            PatternKind::Wildcard
            | PatternKind::Literal(_)
            | PatternKind::Range { .. }
            | PatternKind::TypePat { .. } => {}
        }
    }

    /// Recursive walk to find free variable references.
    fn walk_free_vars(
        &self,
        expr: &Expr,
        bound: &std::collections::HashSet<String>,
        seen: &mut std::collections::HashSet<String>,
        free: &mut Vec<FreeVar>,
    ) {
        use rask_ast::expr::ExprKind;
        match &expr.kind {
            ExprKind::Ident(name) => self.note_free_name(name, expr.id, bound, seen, free),
            ExprKind::Block(stmts) => {
                self.walk_free_vars_block(stmts, bound, seen, free);
            }
            ExprKind::Binary { left, right, .. } => {
                self.walk_free_vars(left, bound, seen, free);
                self.walk_free_vars(right, bound, seen, free);
            }
            ExprKind::Unary { operand, .. } => {
                self.walk_free_vars(operand, bound, seen, free);
            }
            ExprKind::Call { func, args } => {
                self.walk_free_vars(func, bound, seen, free);
                for arg in args {
                    self.walk_free_vars(&arg.expr, bound, seen, free);
                }
            }
            ExprKind::MethodCall { object, args, .. } => {
                self.walk_free_vars(object, bound, seen, free);
                for arg in args {
                    self.walk_free_vars(&arg.expr, bound, seen, free);
                }
            }
            ExprKind::If { cond, then_branch, else_branch, .. } => {
                self.walk_free_vars(cond, bound, seen, free);
                self.walk_free_vars(then_branch, bound, seen, free);
                if let Some(e) = else_branch {
                    self.walk_free_vars(e, bound, seen, free);
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                self.walk_free_vars(scrutinee, bound, seen, free);
                for arm in arms {
                    self.walk_pattern_constants(&arm.pattern, bound, seen, free);
                    let mut arm_bound = bound.clone();
                    collect_pattern_names(&arm.pattern, &mut arm_bound);
                    if let Some(g) = &arm.guard {
                        self.walk_free_vars(g, &arm_bound, seen, free);
                    }
                    self.walk_free_vars(&arm.body, &arm_bound, seen, free);
                }
            }
            ExprKind::Field { object, .. } => {
                self.walk_free_vars(object, bound, seen, free);
            }
            ExprKind::DynamicField { object, field_expr } => {
                self.walk_free_vars(object, bound, seen, free);
                self.walk_free_vars(field_expr, bound, seen, free);
            }
            ExprKind::Index { object, index } => {
                self.walk_free_vars(object, bound, seen, free);
                self.walk_free_vars(index, bound, seen, free);
            }
            ExprKind::Array(elems) => {
                for e in elems { self.walk_free_vars(e, bound, seen, free); }
            }
            ExprKind::Tuple(elems) => {
                for e in elems { self.walk_free_vars(e, bound, seen, free); }
            }
            ExprKind::StructLit { fields, spread, .. } => {
                for f in fields { self.walk_free_vars(&f.value, bound, seen, free); }
                if let Some(s) = spread { self.walk_free_vars(s, bound, seen, free); }
            }
            ExprKind::Closure { params: inner_params, body, .. } => {
                let mut inner_bound = bound.clone();
                for p in inner_params { inner_bound.insert(p.name.clone()); }
                self.walk_free_vars(body, &inner_bound, seen, free);
            }
            ExprKind::Spawn { body, .. } => self.walk_free_vars(body, bound, seen, free),
            ExprKind::Try { expr: inner } | ExprKind::Take { place: inner } => {
                self.walk_free_vars(inner, bound, seen, free);
            }
            ExprKind::Catch { value, ref clause } => {
                self.walk_free_vars(value, bound, seen, free);
                let mut inner_bound = bound.clone();
                inner_bound.insert(clause.binder.clone());
                self.walk_free_vars(&clause.body, &inner_bound, seen, free);
            }
            ExprKind::IsPresent { expr: inner, .. } => {
                self.walk_free_vars(inner, bound, seen, free);
            }
            ExprKind::Unwrap { expr: inner, message, .. } => {
                self.walk_free_vars(inner, bound, seen, free);
                if let Some(m) = message {
                    self.walk_free_vars(m, bound, seen, free);
                }
            }
            ExprKind::Cast { expr: inner, .. } | ExprKind::Convert { expr: inner, .. } => {
                self.walk_free_vars(inner, bound, seen, free);
            }
            ExprKind::NullCoalesce { value, default } => {
                self.walk_free_vars(value, bound, seen, free);
                self.walk_free_vars(default, bound, seen, free);
            }
            ExprKind::Range { start, end, .. } => {
                if let Some(s) = start { self.walk_free_vars(s, bound, seen, free); }
                if let Some(e) = end { self.walk_free_vars(e, bound, seen, free); }
            }
            ExprKind::IfLet { expr: inner, pattern, then_branch, else_branch, else_binding: _ } => {
                self.walk_free_vars(inner, bound, seen, free);
                self.walk_pattern_constants(pattern, bound, seen, free);
                let mut then_bound = bound.clone();
                collect_pattern_names(pattern, &mut then_bound);
                self.walk_free_vars(then_branch, &then_bound, seen, free);
                if let Some(e) = else_branch { self.walk_free_vars(e, bound, seen, free); }
            }
            ExprKind::IsPattern { expr: inner, pattern } => {
                self.walk_free_vars(inner, bound, seen, free);
                self.walk_pattern_constants(pattern, bound, seen, free);
            }
            ExprKind::Assert { condition, message } | ExprKind::Check { condition, message } => {
                self.walk_free_vars(condition, bound, seen, free);
                if let Some(m) = message { self.walk_free_vars(m, bound, seen, free); }
            }
            ExprKind::OptionalField { object, .. } => {
                self.walk_free_vars(object, bound, seen, free);
            }
            ExprKind::ArrayRepeat { value, count } => {
                self.walk_free_vars(value, bound, seen, free);
                self.walk_free_vars(count, bound, seen, free);
            }
            ExprKind::UsingBlock { args, body, .. } => {
                for arg in args {
                    self.walk_free_vars(&arg.expr, bound, seen, free);
                }
                self.walk_free_vars_block(body, bound, seen, free);
            }
            ExprKind::Unsafe { body } | ExprKind::Comptime { body } => {
                self.walk_free_vars_block(body, bound, seen, free);
            }
            ExprKind::WithAs { bindings, body } => {
                for binding in bindings {
                    self.walk_free_vars(&binding.source, bound, seen, free);
                }
                self.walk_free_vars_block(body, bound, seen, free);
            }
            ExprKind::Loop { body, .. } => {
                self.walk_free_vars_block(body, bound, seen, free);
            }
            ExprKind::Select { arms, .. } => {
                for arm in arms {
                    match &arm.kind {
                        rask_ast::expr::SelectArmKind::Recv { channel, .. } => {
                            self.walk_free_vars(channel, bound, seen, free);
                        }
                        rask_ast::expr::SelectArmKind::Send { channel, value } => {
                            self.walk_free_vars(channel, bound, seen, free);
                            self.walk_free_vars(value, bound, seen, free);
                        }
                        rask_ast::expr::SelectArmKind::Default => {}
                    }
                    self.walk_free_vars(&arm.body, bound, seen, free);
                }
            }
            // Literals — no free variables
            ExprKind::Int(..) | ExprKind::Float(..) | ExprKind::String(..)
            | ExprKind::StringInterp(..) | ExprKind::Bytes(..) | ExprKind::EmbedFile { .. }
            | ExprKind::Char(..) | ExprKind::Bool(..) | ExprKind::None | ExprKind::GenericName { .. } | ExprKind::Type(_) => {}
        }
    }

    fn walk_free_vars_block(
        &self,
        stmts: &[rask_ast::stmt::Stmt],
        bound: &std::collections::HashSet<String>,
        seen: &mut std::collections::HashSet<String>,
        free: &mut Vec<FreeVar>,
    ) {
        let mut local_bound = bound.clone();
        for stmt in stmts {
            self.walk_free_vars_stmt(stmt, &local_bound, seen, free);
            match &stmt.kind {
                rask_ast::stmt::StmtKind::Mut { name, .. }
                | rask_ast::stmt::StmtKind::Let { name, .. } => {
                    local_bound.insert(name.clone());
                }
                rask_ast::stmt::StmtKind::MutTuple { patterns, .. }
                | rask_ast::stmt::StmtKind::LetTuple { patterns, .. } => {
                    for n in rask_ast::stmt::tuple_pats_flat_names(patterns) { local_bound.insert(n.to_string()); }
                }
                rask_ast::stmt::StmtKind::LetPattern { pattern, .. } => {
                    for n in rask_ast::stmt::pattern_binding_names(pattern) { local_bound.insert(n); }
                }
                _ => {}
            }
        }
    }

    fn walk_free_vars_stmt(
        &self,
        stmt: &rask_ast::stmt::Stmt,
        bound: &std::collections::HashSet<String>,
        seen: &mut std::collections::HashSet<String>,
        free: &mut Vec<FreeVar>,
    ) {
        use rask_ast::stmt::{ForBinding, StmtKind};
        match &stmt.kind {
            StmtKind::Expr(e) | StmtKind::ComptimeIf(e) => self.walk_free_vars(e, bound, seen, free),
            StmtKind::Mut { init, .. } | StmtKind::Let { init, .. } => {
                self.walk_free_vars(init, bound, seen, free);
            }
            StmtKind::MutTuple { init, .. } | StmtKind::LetTuple { init, .. } => {
                self.walk_free_vars(init, bound, seen, free);
            }
            StmtKind::LetPattern { pattern, init, else_branch, .. } => {
                self.walk_free_vars(init, bound, seen, free);
                self.walk_pattern_constants(pattern, bound, seen, free);
                if let Some(e) = else_branch {
                    self.walk_free_vars(e, bound, seen, free);
                }
            }
            StmtKind::Return(Some(e)) => self.walk_free_vars(e, bound, seen, free),
            StmtKind::Return(None) => {}
            StmtKind::Assign { target, value, .. } => {
                self.walk_free_vars(target, bound, seen, free);
                self.walk_free_vars(value, bound, seen, free);
            }
            StmtKind::While { cond, body, .. } => {
                self.walk_free_vars(cond, bound, seen, free);
                self.walk_free_vars_block(body, bound, seen, free);
            }
            StmtKind::WhileLet { pattern, expr, body, .. } => {
                self.walk_free_vars(expr, bound, seen, free);
                self.walk_pattern_constants(pattern, bound, seen, free);
                let mut body_bound = bound.clone();
                collect_pattern_names(pattern, &mut body_bound);
                self.walk_free_vars_block(body, &body_bound, seen, free);
            }
            StmtKind::For { binding, iter, body, .. } => {
                self.walk_free_vars(iter, bound, seen, free);
                let mut inner_bound = bound.clone();
                match binding {
                    ForBinding::Single(name) => { inner_bound.insert(name.clone()); }
                    ForBinding::Tuple(names) => {
                        for name in names { inner_bound.insert(name.clone()); }
                    }
                }
                self.walk_free_vars_block(body, &inner_bound, seen, free);
            }
            StmtKind::Loop { body, .. } => {
                self.walk_free_vars_block(body, bound, seen, free);
            }
            StmtKind::Break { value, .. } => {
                if let Some(v) = value { self.walk_free_vars(v, bound, seen, free); }
            }
            StmtKind::Continue(_) => {}
            StmtKind::Ensure { body, catch_handler } => {
                self.walk_free_vars_block(body, bound, seen, free);
                if let Some((name, handler)) = catch_handler {
                    let mut inner_bound = bound.clone();
                    inner_bound.insert(name.clone());
                    self.walk_free_vars_block(handler, &inner_bound, seen, free);
                }
            }
            StmtKind::Comptime(body) => {
                self.walk_free_vars_block(body, bound, seen, free);
            }
            StmtKind::ComptimeFor { iter, body, .. } => {
                self.walk_free_vars(iter, bound, seen, free);
                self.walk_free_vars_block(body, bound, seen, free);
            }
            StmtKind::NamedArg { name, value } => {
                self.walk_free_vars(name, bound, seen, free);
                self.walk_free_vars(value, bound, seen, free);
            }
            // `discard v` spends the variable: the closure body must hold it
            // to release it. Not captured, the body dropped nothing and the
            // enclosing frame went on using `v` as if it were still there.
            StmtKind::Discard { name, .. } => {
                if bound.contains(name.as_str()) || seen.contains(name.as_str()) {
                    return;
                }
                let Some((local_id, ty)) = self.locals.get(name) else { return };
                if self.builder.is_const(*local_id) {
                    return;
                }
                seen.insert(name.clone());
                free.push(FreeVar {
                    name: name.clone(),
                    outer: *local_id,
                    ty: ty.clone(),
                    moves: self.ctx.move_cause(stmt.id),
                    read: Some(stmt.id),
                });
            }
        }
    }
}

/// Collect variable names bound by a pattern into a set.
fn collect_pattern_names(
    pattern: &rask_ast::expr::Pattern,
    names: &mut std::collections::HashSet<String>,
) {
    use rask_ast::expr::PatternKind;
    match &pattern.kind {
        // A capitalised name is a variant or constant and binds nothing.
        PatternKind::Ident(name) if rask_ast::expr::pattern_name_binds(name) => {
            names.insert(name.clone());
        }
        PatternKind::Ident(_) => {}
        PatternKind::Constructor { fields, .. } => {
            for p in fields { collect_pattern_names(p, names); }
        }
        PatternKind::Struct { fields, .. } => {
            for (_, _, p) in fields { collect_pattern_names(p, names); }
        }
        PatternKind::Tuple(elems) => {
            for p in elems { collect_pattern_names(p, names); }
        }
        PatternKind::Or(alts) => {
            // All alternatives bind the same names; just collect from the first
            if let Some(first) = alts.first() { collect_pattern_names(first, names); }
        }
        PatternKind::Wildcard | PatternKind::Literal(_) | PatternKind::Range { .. } => {}
        PatternKind::TypePat { binding, .. } => {
            if let Some(name) = binding {
                names.insert(name.clone());
            }
        }
    }
}


// =================================================================
// Operator mappings
// =================================================================

/// Element type of a declared `Vec<T>` return type: `Vec<SeedSpec>` →
/// `Struct(SeedSpec)`. `None` for anything that isn't a Vec.
fn vec_elem_of_type(ret_ty: Option<&TypeExpr>, ctx: &MirContext) -> Option<MirType> {
    match ret_ty? {
        TypeExpr::Named { path, args, .. } if path.len() == 1 && path[0] == "Vec" && args.len() == 1 => {
            Some(ctx.resolve_type_expr(&args[0]))
        }
        _ => None,
    }
}

/// The MIR operator a desugared method name stands for: `add` is `+`.
fn operator_method_to_binop(method: &str) -> Option<crate::operand::BinOp> {
    rask_ast::expr::binary_op_of_method(method).map(lower_binop)
}

/// The MIR operator a desugared unary method name stands for: `neg` is `-`.
fn operator_method_to_unaryop(method: &str) -> Option<crate::operand::UnaryOp> {
    rask_ast::expr::unary_op_of_method(method).map(lower_unaryop)
}

fn lower_binop(op: BinOp) -> crate::operand::BinOp {
    use crate::operand::BinOp as MirBinOp;
    match op {
        BinOp::Add => MirBinOp::Add,
        BinOp::Sub => MirBinOp::Sub,
        BinOp::Mul => MirBinOp::Mul,
        BinOp::Div => MirBinOp::Div,
        BinOp::Mod => MirBinOp::Mod,
        BinOp::Eq => MirBinOp::Eq,
        BinOp::Ne => MirBinOp::Ne,
        BinOp::Lt => MirBinOp::Lt,
        BinOp::Gt => MirBinOp::Gt,
        BinOp::Le => MirBinOp::Le,
        BinOp::Ge => MirBinOp::Ge,
        BinOp::And => MirBinOp::And,
        BinOp::Or => MirBinOp::Or,
        BinOp::BitAnd => MirBinOp::BitAnd,
        BinOp::BitOr => MirBinOp::BitOr,
        BinOp::BitXor => MirBinOp::BitXor,
        BinOp::Shl => MirBinOp::Shl,
        BinOp::Shr => MirBinOp::Shr,
    }
}

/// Map AST unary operator to MIR unary operator.
fn lower_unaryop(op: UnaryOp) -> crate::operand::UnaryOp {
    use crate::operand::UnaryOp as MirUnaryOp;
    match op {
        UnaryOp::Neg => MirUnaryOp::Neg,
        UnaryOp::Not => MirUnaryOp::Not,
        UnaryOp::BitNot => MirUnaryOp::BitNot,
        UnaryOp::Ref | UnaryOp::Deref | UnaryOp::Heap => unreachable!(),
    }
}
/// Return type for a known stdlib function, resolving a named error type
/// against the program's layouts.
///
/// A stub's `T or E` used to lose `E` outright — the metadata parser wrote I64
/// into the error slot no matter what was declared. That gave the Result an
/// 8-byte payload where an error enum needs its own size, and left the match on
/// it with no enum to switch on: `JoinError.Panicked(m)` read the payload as an
/// address (#677). With a context in hand the declared name resolves to its
/// real layout.
fn stdlib_return_mir_type_in(func_name: &str, ctx: Option<&MirContext>) -> MirType {
    stdlib_return_mir_type_known(func_name, ctx).unwrap_or(MirType::I64)
}

/// The same answer, but `None` where the old code shrugged and said i64.
///
/// Telling "the stubs declare this" apart from "nobody here knows" is what lets
/// a caller ask the checker before it guesses. `s.clone()` is the case that
/// forced it: no stub declares `string_clone`, so the chain ran off the end and
/// typed the destination i64 — half a string, no refcount, and a pointer
/// printed as a number.
fn stdlib_return_mir_type_known(func_name: &str, ctx: Option<&MirContext>) -> Option<MirType> {
    // Try stub-derived metadata first
    if let Some(meta) = rask_stdlib::mir_metadata::lookup(func_name) {
        // Unless what it says is `T`. `Vec.remove` is declared `-> T` and the
        // stub has no idea what the caller instantiated — recording that as i64
        // is where every "eight bytes of a sixteen-byte string" in this area
        // came from. Let the caller ask the checker instead (#1020).
        if meta.ret_category.names_a_type_param() {
            return None;
        }
        // The stub's own words, parsed by the one parser that knows all the
        // shapes. `RetCategory`'s coarser reading of the same string used to
        // answer here, and it collapsed `f32` into `f64` and every named stdlib
        // type into `i64` — including the ones that aren't word-sized runtime
        // handles, which is what `StringView` needed a hard-coded exception for
        // (#1025).
        let Some(ctx) = ctx else { return None };
        return Some(ctx.resolve_type_expr(&meta.ret_ty));
    }

    // No suffix guessing. There used to be a block here that answered from the
    // *end* of the mangled name — `_to_string`, `_trim`, `_replace`,
    // `_is_empty`, `_contains` and friends — for "user type methods and methods
    // not yet in stubs". It was blind to the receiver, so it answered for any
    // type whose method happened to share a name with a string's.
    //
    // That is how `Shared<i32>.replace(7)` came back as a `string`: the strategy
    // rewrite used to turn it into `Cell_replace`, which ends in `_replace`. The box
    // arm in lower/expr.rs existed to shadow this, which is why it looked
    // redundant and wasn't.
    //
    // Instrumented across the 362 suite files and every example, the block fired
    // zero times — a user type's methods have signatures from their own
    // declarations, which is consulted first, and the stdlib's are in the stub
    // metadata above. Its only live effect was the wrong answer.
    //
    // main later added `char_is_*` and `char_eq` to that block for the Unicode
    // work. Those come from `stdlib/char.rk` like any other declared method, so
    // deleting the block doesn't take them with it — the char suite covers it.

    None
}

/// Parameter positions declared `take`, `self` excluded and not counted.
fn take_positions(params: &[rask_ast::decl::Param]) -> Vec<usize> {
    params
        .iter()
        .enumerate()
        .filter(|(_, p)| p.name != "self" && p.is_take)
        .map(|(i, _)| i)
        .collect()
}

/// Is this parameter `take`? Written, or for `self` inferred by the checker
/// (GC9: a private method that gives its receiver away, #2737).
fn param_is_take(f: &rask_ast::decl::FnDecl, p: &rask_ast::decl::Param, ctx: &MirContext) -> bool {
    p.is_take || (p.name == "self" && ctx.take_self_fns.is_some_and(|set| set.contains(&f.id)))
}

/// True if this method writes through `self`.
///
/// `mutate self` and `take self` are visible right here on the parameter. An
/// *inferred* mode is not: type.gradual/GC9 lets a private method omit it and
/// have the compiler decide from the body, and that decision happens in the type
/// checker. It records the spans it decided for, so this reads the answer rather
/// than walking the body again — one implementation of GC9, not two that drift.
fn method_mutates_self(f: &rask_ast::decl::FnDecl, ctx: &MirContext) -> bool {
    let Some(p) = f.params.first() else { return false };
    p.name == "self" && (param_is_take(f, p, ctx) || param_is_mutate(f, p, ctx))
}

/// Is this parameter `mutate`? Written, or for `self` inferred by the checker
/// (GC9). An inferred one is passed and bound exactly as a written one, so
/// `self = Pt(...)` reaches the caller's value, not a local copy (#2969).
fn param_is_mutate(f: &rask_ast::decl::FnDecl, p: &rask_ast::decl::Param, ctx: &MirContext) -> bool {
    if p.is_mutate {
        return true;
    }
    if p.name != "self" || p.is_take {
        return false;
    }
    match ctx.mutate_self_fns {
        Some(set) => set.contains(&f.id),
        // Same test for a synthetic unit the rest of lowering uses: no node
        // types means nobody ran the checker, so there was no GC9 decision to
        // record and "doesn't mutate" is the honest answer.
        None if ctx.node_types.is_empty() => false,
        None => panic!(
            "lowering `{}` needs the GC9 self-mode decision but MirContext was \
             built without `mutate_self_fns`. Only the checker can answer this — \
             pass `Some(&typed.mutate_self_fns)`.",
            f.name
        ),
    }
}

/// The method-name prefix for a receiver with no nominal name of its own.
///
/// The checker records `Callee::Method { recv }` for every non-inference
/// receiver, these included, but `type_prefix` answers `None` for them — so
/// `x.floor()` skipped the recorded answer and re-derived the same prefix from
/// its MIR type further down the chain. This is the one mapping both ends use,
/// so they can't disagree about it.
///
/// Narrow integer widths mangle to their widest sibling: codegen has `i64_*` /
/// `u64_*` entries and narrower values ride in the same slots. That has to
/// become per-width when `std.bits` lands — `(0 as i32).count_zeros()` is 32,
/// not 64, so those methods can't share one symbol.
///
/// 128-bit has its own prefix. It used to ride the 64-bit symbols, which was
/// defensible while nothing could build a value wider than 64 bits — that stops
/// being true once arithmetic is real, and `abs` on a value past the boundary
/// truncated (#762, #794). Only `abs` and `to_string` need an `i128_*` symbol
/// today; those are the two methods the checker accepts at that width.
pub fn builtin_method_prefix(ty: &Type) -> Option<&'static str> {
    match ty {
        Type::F32 | Type::F64 => Some("f64"),
        Type::Bool => Some("bool"),
        Type::Char => Some("char"),
        Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Isize => Some("i64"),
        Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::Usize => Some("u64"),
        // 128-bit dispatches on its own prefix. It used to ride the 64-bit
        // symbols, which was defensible only while no value needed more than 64
        // bits — `abs` on an `i128` truncated the moment that stopped being
        // true (#762, #794).
        Type::I128 => Some("i128"),
        Type::U128 => Some("u128"),
        // A slice dispatches like the container it came from: `parts[2..]
        // .join(" ")` is `Vec_join`. Without this the call fell through to the
        // name-policy table, which guesses "a two-argument `join` means Vec" —
        // right here, and only by luck.
        Type::Array { .. } => Some("Vec"),
        _ => None,
    }
}

/// The dispatch prefix for a builtin type named in source, which is the spelling
/// a folded comptime const carries in `ComptimeGlobalMeta.type_prefix`.
///
/// Goes through `builtin_method_prefix` so the width collapse — narrow integers
/// dispatch on their widest sibling — is stated in one place. A folded const used
/// its own type name as the prefix directly, so `const B: u32 = comptime { … }`
/// interpolated into a string emitted `u32_to_string`, which no backend has
/// (#824).
pub fn builtin_method_prefix_for_name(name: &str) -> Option<&'static str> {
    let ty = match name {
        "i8" => Type::I8,
        "i16" => Type::I16,
        "i32" => Type::I32,
        "i64" => Type::I64,
        "i128" => Type::I128,
        "u8" => Type::U8,
        "u16" => Type::U16,
        "u32" => Type::U32,
        "u64" => Type::U64,
        "u128" => Type::U128,
        "f32" => Type::F32,
        "f64" => Type::F64,
        "bool" => Type::Bool,
        "char" => Type::Char,
        // A string receiver never reaches `builtin_method_prefix` — it comes out
        // of `stdlib_type_prefix` instead — but it is spelled the same either way.
        "string" => return Some("string"),
        "bytes" => return Some("bytes"),
        _ => return None,
    };
    builtin_method_prefix(&ty)
}


/// Extract type prefix from a type annotation string.
///
/// Handles generic types like "Vec<i64>" → "Vec", "Map<K,V>" → "Map",
/// plain named types like "Handle" → "Handle",
/// and module-qualified types like "time.Instant" → "Instant".
/// Returns None for primitives (i64, f64, bool, string, etc.).
pub fn type_prefix_from_str(s: &str) -> Option<String> {
    let s = s.trim();
    // Strip module prefix (time.Instant → Instant)
    let base = s.rsplit('.').next().unwrap_or(s);
    // Strip generic args (Vec<i64> → Vec)
    let name = base.trim();
    // Reject primitives and empty
    if name.is_empty() { return None; }
    match name {
        _ if rask_ast::primitives::is_builtin_value_type(name) || name == "()" => None,
        _ if name.chars().next().map_or(false, |c| c.is_uppercase()) => {
            Some(name.to_string())
        }
        // Module-level functions like "time" — not a type prefix
        _ => None,
    }
}

/// `type_prefix_from_str` for a written type: the name methods are filed
/// under. `time.Instant` → `Instant`, `Vec<i64>` → `Vec`; `None` for a
/// primitive.
pub fn type_prefix_of(ty: &TypeExpr) -> Option<String> {
    let name = ty.last_segment()?;
    if rask_ast::primitives::is_builtin_value_type(name) {
        return None;
    }
    name.starts_with(char::is_uppercase).then(|| name.to_string())
}

/// The name a type pattern tests against: `none`, `MyErr`, `MyErr.Worse`,
/// `Refused` for `Refused<i64>` — the layouts it is compared with carry no
/// arguments.
pub(crate) fn type_pat_name(ty: &TypeExpr) -> String {
    match ty {
        TypeExpr::NoneType => "none".to_string(),
        TypeExpr::Named { path, .. } => path.join("."),
        other => other.to_string(),
    }
}

/// Determine result type for a binary operation.
/// Comparison ops return Bool, arithmetic returns the operand type.
/// The operators whose two integer operands meet at one width: arithmetic and
/// bitwise, not comparison (which compares by value across widths) and not a
/// shift (whose amount keeps its own type).
fn is_widening_arithmetic(op: &crate::operand::BinOp) -> bool {
    use crate::operand::BinOp as B;
    matches!(op, B::Add | B::Sub | B::Mul | B::Div | B::Mod | B::BitAnd | B::BitOr | B::BitXor)
}

fn is_comparison(op: &crate::operand::BinOp) -> bool {
    use crate::operand::BinOp as B;
    matches!(op, B::Eq | B::Ne | B::Lt | B::Gt | B::Le | B::Ge)
}

/// What `align_optional_compare` leaves for the caller: two operands to
/// compare, or the finished answer.
pub(crate) enum OptionalCompare {
    Operands(MirOperand, MirOperand),
    Answered(MirOperand),
}

fn binop_result_type(op: &crate::operand::BinOp, operand_ty: &MirType) -> MirType {
    use crate::operand::BinOp as B;
    match op {
        B::Eq | B::Ne | B::Lt | B::Gt | B::Le | B::Ge | B::And | B::Or => MirType::Bool,
        _ => operand_ty.clone(),
    }
}

/// Something owed to a `mutate` argument once its call has been emitted.
pub(crate) enum ElemWriteback {
    /// An element borrowed out of a collection, waiting to be released.
    ReleaseBorrow {
        /// The collection the element was borrowed from.
        collection: MirOperand,
        /// Which release to call — Vec and Map keep separate borrow counts.
        release: Mint,
    },
    /// A scalar variable handed over as `mutate`. Codegen keeps scalars in
    /// registers, so the address the callee wrote through is a spilled copy —
    /// read it back into the variable or the write is lost (#899).
    ScalarCopyBack {
        /// The caller's variable.
        dst: LocalId,
        /// The spill slot the callee wrote through.
        addr: LocalId,
    },
}

/// When a raw-pointer access checks for null (mem.unsafe, debug-mode safety).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PointerChecks {
    /// Checked in a debug build, not in release.
    DebugOnly,
    /// `@checked_unsafe`: checked in every build.
    Always,
    /// `@unchecked_unsafe`: never checked.
    Never,
}

/// The block a raw pointer points into, for a debug build's bounds check
/// (mem.unsafe/PT7): the pointer came from `as_ptr()` on a local `Vec`,
/// `string` or array of scalars, maybe moved along by `add`, `sub`, `offset`
/// or `cast`. The block is read at the access, not when the pointer was made:
/// PT3 keeps the root from changing size while the pointer is in use, and if
/// it did anyway, the pointer is outside the root's storage now and the check
/// says so.
/// How a value bound out of a branch takes a `*hb` that ends the branch.
#[derive(Debug, Clone)]
pub(crate) enum TailRead {
    /// `let`: a view of the payload where the block keeps it.
    View,
    /// `mut`, an assignment or a move: the payload taken out. Carries the
    /// variable an assignment writes into, as `lower_moved_value` takes it.
    Move(Option<String>),
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum PtrBlock {
    Vec { root: LocalId },
    Str { root: LocalId },
    Array { root: LocalId, bytes: i64 },
}

impl PointerChecks {
    fn of(attrs: &[rask_ast::attr::Attr]) -> PointerChecks {
        if attrs.iter().any(|a| a.is("unchecked_unsafe")) {
            PointerChecks::Never
        } else if attrs.iter().any(|a| a.is("checked_unsafe")) {
            PointerChecks::Always
        } else {
            PointerChecks::DebugOnly
        }
    }
}

#[derive(Debug)]
pub enum LoweringError {
    UnresolvedVariable(String),
    UnresolvedGeneric(String),
    InvalidConstruct(String),
    /// Lowering couldn't work out a type and would have guessed i64. Fatal on
    /// purpose: the guess is only ever right for a payload that already fits a
    /// machine word, so silently taking it turns a missing feature into a
    /// miscompile — an f64 loses its value, a string or a struct becomes an
    /// address. Carries the sites that gave up so the report names them.
    UnknownType(Vec<(&'static str, u32)>),
}

impl LoweringError {
    /// The checker records a type for every `what` it checks, so one without
    /// is a node made after checking that nothing typed: a compiler bug.
    pub fn no_checked_type(what: &str) -> Self {
        LoweringError::InvalidConstruct(format!(
            "internal compiler error: the checker recorded no type for this {what}"
        ))
    }
}

impl std::fmt::Display for LoweringError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoweringError::UnresolvedVariable(name) => write!(f, "unresolved variable `{name}`"),
            LoweringError::UnresolvedGeneric(name) => write!(f, "unresolved generic `{name}`"),
            LoweringError::InvalidConstruct(what) => write!(f, "{what}"),
            LoweringError::UnknownType(sites) => {
                let where_ = sites.iter().map(|(s, _)| *s).collect::<Vec<_>>().join(", ");
                write!(
                    f,
                    "couldn't work out a type here, so there's nothing safe to \
                     compile — a guess is only ever right for a value that fits a \
                     machine word, and would silently corrupt an f64, a string or \
                     a struct.\n         \
                     A type annotation on the binding usually settles it \
                     (`let xs: Vec<i64> = …`).\n         \
                     Gave up in: {where_}"
                )
            }
        }
    }
}

// ─── Tests ──────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{operand::MirConst, MirRValue, MirStmt};
    use rask_ast::decl::{Decl, DeclKind, FnDecl, Param};
    use rask_ast::expr::{ArgMode, CallArg, Expr, ExprKind, MatchArm, Pattern, PatternKind};
    use rask_ast::stmt::{ForBinding, Stmt, StmtKind};
    use rask_ast::{NodeId, Span};

    // ── AST construction helpers ────────────────────────────────

    fn sp() -> Span {
        Span::new(0, 0)
    }

    fn int_expr(val: i128) -> Expr {
        Expr { id: NodeId(100), kind: ExprKind::Int(val, None), span: sp() }
    }

    fn float_expr(val: f64) -> Expr {
        Expr { id: NodeId(101), kind: ExprKind::Float(val, None), span: sp() }
    }

    fn string_expr(s: &str) -> Expr {
        Expr { id: NodeId(102), kind: ExprKind::String(s.to_string()), span: sp() }
    }

    fn bool_expr(val: bool) -> Expr {
        Expr { id: NodeId(103), kind: ExprKind::Bool(val), span: sp() }
    }

    fn ident_expr(name: &str) -> Expr {
        Expr { id: NodeId(105), kind: ExprKind::Ident(name.to_string()), span: sp() }
    }

    fn call_expr(func: &str, args: Vec<Expr>) -> Expr {
        Expr {
            id: NodeId(106),
            kind: ExprKind::Call {
                func: Box::new(ident_expr(func)),
                args: args.into_iter().map(|expr| CallArg { name: None, mode: ArgMode::Default, expr, name_span: rask_ast::Span::new(0, 0) }).collect(),
            },
            span: sp(),
        }
    }

    fn binary_expr(op: BinOp, left: Expr, right: Expr) -> Expr {
        Expr {
            id: NodeId(107),
            kind: ExprKind::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            },
            span: sp(),
        }
    }

    fn unary_expr(op: UnaryOp, operand: Expr) -> Expr {
        Expr {
            id: NodeId(108),
            kind: ExprKind::Unary {
                op,
                operand: Box::new(operand),
            },
            span: sp(),
        }
    }

    fn method_call_expr(obj: Expr, method: &str, args: Vec<Expr>) -> Expr {
        Expr {
            id: NodeId(109),
            kind: ExprKind::MethodCall {
                object: Box::new(obj),
                method: method.to_string(),
                type_args: None,
                args: args.into_iter().map(|expr| CallArg { name: None, mode: ArgMode::Default, expr, name_span: rask_ast::Span::new(0, 0) }).collect(), method_span: rask_ast::Span::new(0, 0)
            },
            span: sp(),
        }
    }

    fn if_expr(cond: Expr, then_br: Expr, else_br: Option<Expr>) -> Expr {
        Expr {
            id: NodeId(110),
            kind: ExprKind::If {
                cond: Box::new(cond),
                then_branch: Box::new(then_br),
                else_branch: else_br.map(Box::new),
            },
            span: sp(),
        }
    }

    fn match_expr(scrutinee: Expr, arms: Vec<MatchArm>) -> Expr {
        Expr {
            id: NodeId(111),
            kind: ExprKind::Match {
                scrutinee: Box::new(scrutinee),
                arms,
            },
            span: sp(),
        }
    }

    fn try_expr(inner: Expr) -> Expr {
        Expr {
            id: NodeId(112),
            kind: ExprKind::Try { expr: Box::new(inner) },
            span: sp(),
        }
    }

    fn return_stmt(val: Option<Expr>) -> Stmt {
        Stmt { id: NodeId(200), kind: StmtKind::Return(val), span: sp() }
    }

    fn let_stmt(name: &str, ty: Option<&str>, init: Expr) -> Stmt {
        Stmt {
            id: NodeId(201),
            kind: StmtKind::Mut {
                name: name.to_string(),
                name_span: sp(),
                ty: ty.and_then(rask_parser::parse_type),
                init,
            },
            span: sp(),
        }
    }

    fn const_stmt(name: &str, ty: Option<&str>, init: Expr) -> Stmt {
        Stmt {
            id: NodeId(202),
            kind: StmtKind::Let {
                name: name.to_string(),
                name_span: sp(),
                ty: ty.and_then(rask_parser::parse_type),
                init,
            },
            span: sp(),
        }
    }

    fn expr_stmt(e: Expr) -> Stmt {
        Stmt { id: NodeId(203), kind: StmtKind::Expr(e), span: sp() }
    }

    fn while_stmt(cond: Expr, body: Vec<Stmt>) -> Stmt {
        Stmt {
            id: NodeId(204),
            kind: StmtKind::While { label: None, cond, body },
            span: sp(),
        }
    }

    fn loop_stmt(label: Option<&str>, body: Vec<Stmt>) -> Stmt {
        Stmt {
            id: NodeId(205),
            kind: StmtKind::Loop {
                label: label.map(|s| s.to_string()),
                body,
            },
            span: sp(),
        }
    }

    fn for_stmt(binding: &str, iter: Expr, body: Vec<Stmt>) -> Stmt {
        Stmt {
            id: NodeId(206),
            kind: StmtKind::For {
                label: None,
                binding: ForBinding::Single(binding.to_string()),
                mutate: false,
                iter,
                body,
            },
            span: sp(),
        }
    }

    fn break_stmt(label: Option<&str>, value: Option<Expr>) -> Stmt {
        Stmt {
            id: NodeId(207),
            kind: StmtKind::Break {
                label: label.map(|s| s.to_string()),
                value,
            },
            span: sp(),
        }
    }

    fn continue_stmt(label: Option<&str>) -> Stmt {
        Stmt {
            id: NodeId(208),
            kind: StmtKind::Continue(label.map(|s| s.to_string())),
            span: sp(),
        }
    }

    fn ensure_stmt(body: Vec<Stmt>, handler: Option<(&str, Vec<Stmt>)>) -> Stmt {
        Stmt {
            id: NodeId(209),
            kind: StmtKind::Ensure {
                body,
                catch_handler: handler.map(|(n, s)| (n.to_string(), s)),
            },
            span: sp(),
        }
    }

    fn assign_stmt(target: Expr, value: Expr) -> Stmt {
        Stmt {
            id: NodeId(210),
            kind: StmtKind::Assign { target, value, op: None },
            span: sp(),
        }
    }

    fn make_fn(name: &str, params: Vec<(&str, &str)>, ret_ty: Option<&str>, body: Vec<Stmt>) -> Decl {
        Decl {
            id: NodeId(0),
            kind: DeclKind::Fn(FnDecl {
                id: rask_ast::NodeId::DUMMY,
                name: name.to_string(),
                type_params: vec![],
                params: params
                    .into_iter()
                    .map(|(n, ty)| Param {
                        name: n.to_string(),
                        name_span: sp(),
                        ty: rask_parser::parse_type(ty),
                        is_take: false,
                        is_mutate: false, is_deleting: false,
                        default: None,
                    })
                    .collect(),
                ret_ty: ret_ty.and_then(rask_parser::parse_type),
                body,
                is_pub: false,
                is_private: false,
                is_comptime: false,
                is_unsafe: false,
                abi: None,
                attrs: vec![],
                doc: None,
                span: sp(),
                decl_start: sp().start, header: None,
            }),
            span: sp(),
        }
    }

    /// What the checker would record for a hand-built body: the type of each
    /// annotated binding and each cast, for the primitive types these tests
    /// write.
    fn checked_types(decl: &Decl) -> HashMap<NodeId, Type> {
        struct Collect(HashMap<NodeId, Type>);
        fn primitive(ty: &TypeExpr) -> Option<Type> {
            Some(match ty.to_string().as_str() {
                "i32" => Type::I32,
                "i64" => Type::I64,
                "f64" => Type::F64,
                "bool" => Type::Bool,
                "string" => Type::String,
                _ => return None,
            })
        }
        impl rask_ast::rewrite::Rewrite for Collect {
            fn expr(&mut self, e: &mut Expr) {
                if let ExprKind::Cast { ty, .. } = &e.kind {
                    if let Some(t) = primitive(ty) {
                        self.0.insert(e.id, t);
                    }
                }
            }
            fn body(&mut self, b: &mut Vec<Stmt>) {
                for s in b.iter() {
                    if let StmtKind::Mut { ty: Some(ty), .. } | StmtKind::Let { ty: Some(ty), .. } = &s.kind {
                        if let Some(t) = primitive(ty) {
                            self.0.insert(s.id, t);
                        }
                    }
                }
            }
        }
        let mut c = Collect(HashMap::new());
        rask_ast::rewrite::rewrite_decl(&mut decl.clone(), &mut c);
        c.0
    }

    fn lower(decl: &Decl, all_decls: &[Decl]) -> MirFunction {
        let node_types = checked_types(decl);
        let ctx = MirContext::empty_with_map(&node_types);
        let mut fns = MirLowerer::lower_function(decl, all_decls, &ctx).expect("lowering failed");
        fns.remove(0) // Return the main function (first element)
    }

    fn lower_one(decl: &Decl) -> MirFunction {
        lower(decl, &[decl.clone()])
    }

    // ── helpers for inspecting MIR ──────────────────────────────

    fn has_return(f: &MirFunction) -> bool {
        f.blocks.iter().any(|b| matches!(b.terminator.kind, MirTerminatorKind::Return { .. }))
    }

    fn has_branch(f: &MirFunction) -> bool {
        f.blocks.iter().any(|b| matches!(b.terminator.kind, MirTerminatorKind::Branch { .. }))
    }

    fn has_switch(f: &MirFunction) -> bool {
        f.blocks.iter().any(|b| matches!(b.terminator.kind, MirTerminatorKind::Switch { .. }))
    }

    fn has_goto(f: &MirFunction) -> bool {
        f.blocks.iter().any(|b| matches!(b.terminator.kind, MirTerminatorKind::Goto { .. }))
    }

    fn count_blocks(f: &MirFunction) -> usize {
        f.blocks.len()
    }

    fn find_call(f: &MirFunction, func_name: &str) -> bool {
        f.blocks.iter().any(|b| {
            b.statements.iter().any(|s| matches!(&s.kind, MirStmtKind::Call { func, .. } if func.is_native(func_name)))
        })
    }

    fn find_assign_binop(f: &MirFunction) -> bool {
        f.blocks.iter().any(|b| {
            b.statements.iter().any(|s| matches!(s.kind, MirStmtKind::Assign { rvalue: MirRValue::BinaryOp { .. }, .. }))
        })
    }

    fn find_assign_unaryop(f: &MirFunction) -> bool {
        f.blocks.iter().any(|b| {
            b.statements.iter().any(|s| matches!(s.kind, MirStmtKind::Assign { rvalue: MirRValue::UnaryOp { .. }, .. }))
        })
    }

    fn find_ensure_push(f: &MirFunction) -> bool {
        f.blocks.iter().any(|b| {
            b.statements.iter().any(|s| matches!(s.kind, MirStmtKind::EnsurePush { .. }))
        })
    }

    fn find_ensure_pop(f: &MirFunction) -> bool {
        f.blocks.iter().any(|b| {
            b.statements.iter().any(|s| matches!(s.kind, MirStmtKind::EnsurePop))
        })
    }

    fn find_cleanup_return(f: &MirFunction) -> bool {
        f.blocks.iter().any(|b| matches!(b.terminator.kind, MirTerminatorKind::CleanupReturn { .. }))
    }

    fn find_enum_tag(f: &MirFunction) -> bool {
        f.blocks.iter().any(|b| {
            b.statements.iter().any(|s| matches!(s.kind, MirStmtKind::Assign { rvalue: MirRValue::EnumTag { .. }, .. }))
        })
    }

    // ═══════════════════════════════════════════════════════════
    // Type parameters that shouldn't have got this far
    // ═══════════════════════════════════════════════════════════

    fn declared(names: &[&str]) -> Vec<rask_ast::decl::TypeParam> {
        names
            .iter()
            .map(|n| rask_ast::decl::TypeParam {
                name: n.to_string(),
                is_comptime: false,
                comptime_type: None,
                bounds: vec![],
                default: None,
            })
            .collect()
    }

    #[test]
    fn spots_a_type_parameter_the_substitution_missed() {
        use rask_types::{GenericArg, Type};
        let node_types = HashMap::new();
        let params = declared(&["T", "Output"]);
        let mut ctx = MirContext::empty_with_map(&node_types);
        ctx.type_params = &params;
        let named = |n: &str| Type::UnresolvedNamed(n.to_string());

        assert!(ctx.mentions_own_type_param(&named("T")));
        // A long name is as much a parameter as a short one (#1566).
        assert!(ctx.mentions_own_type_param(&named("Output")));
        assert!(ctx.mentions_own_type_param(&Type::Result { ok: Box::new(named("T")), err: Box::new(Type::None) }));
        assert!(ctx.mentions_own_type_param(&Type::UnresolvedGeneric {
            name: "Vec".to_string(),
            args: vec![GenericArg::Type(Box::new(named("Output")))],
        }));
        assert!(ctx.mentions_own_type_param(&Type::Tuple(vec![Type::I64, named("T")])));
    }

    #[test]
    fn a_real_type_is_not_a_parameter() {
        use rask_types::{GenericArg, Type};
        let node_types = HashMap::new();
        let params = declared(&["T"]);
        let mut ctx = MirContext::empty_with_map(&node_types);
        ctx.type_params = &params;

        assert!(!ctx.mentions_own_type_param(&Type::String));
        assert!(!ctx.mentions_own_type_param(&Type::I64));
        // Not declared here, so a type, however it is spelled.
        assert!(!ctx.mentions_own_type_param(&Type::UnresolvedNamed("U".to_string())));
        assert!(!ctx.mentions_own_type_param(&Type::UnresolvedGeneric {
            name: "Vec".to_string(),
            args: vec![GenericArg::Type(Box::new(Type::String))],
        }));
    }

    // ═══════════════════════════════════════════════════════════
    // Literals
    // ═══════════════════════════════════════════════════════════

    #[test]
    fn lower_integer_literal() {
        let decl = make_fn("f", vec![], Some("i64"), vec![return_stmt(Some(int_expr(42)))]);
        let f = lower_one(&decl);
        let ret_block = f.blocks.iter().find(|b| matches!(b.terminator.kind, MirTerminatorKind::Return { .. })).unwrap();
        if let MirTerminatorKind::Return { value: Some(MirOperand::Constant(MirConst::Int(42))) } = &ret_block.terminator.kind {
            // good
        } else {
            panic!("Expected return 42, got: {:?}", ret_block.terminator);
        }
    }

    #[test]
    fn lower_string_literal() {
        let decl = make_fn("f", vec![], Some("string"), vec![return_stmt(Some(string_expr("hello")))]);
        let f = lower_one(&decl);
        assert_eq!(f.ret_ty, MirType::Buffer);
    }

    #[test]
    fn lower_bool_literal() {
        let decl = make_fn("f", vec![], Some("bool"), vec![return_stmt(Some(bool_expr(true)))]);
        let f = lower_one(&decl);
        let ret_block = f.blocks.iter().find(|b| matches!(b.terminator.kind, MirTerminatorKind::Return { .. })).unwrap();
        if let MirTerminatorKind::Return { value: Some(MirOperand::Constant(MirConst::Bool(true))) } = &ret_block.terminator.kind {
            // good
        } else {
            panic!("Expected return true, got: {:?}", ret_block.terminator);
        }
    }

    // ═══════════════════════════════════════════════════════════
    // Variables and bindings
    // ═══════════════════════════════════════════════════════════

    #[test]
    fn lower_variable_reference() {
        let decl = make_fn("f", vec![], Some("i32"), vec![
            const_stmt("x", Some("i32"), int_expr(42)),
            return_stmt(Some(ident_expr("x"))),
        ]);
        let f = lower_one(&decl);
        assert!(f.locals.iter().any(|l| l.name.as_deref() == Some("x")));
    }

    #[test]
    fn lower_unresolved_variable_errors() {
        let decl = make_fn("f", vec![], None, vec![return_stmt(Some(ident_expr("no_such_var")))]);
        let node_types = HashMap::new();
        let ctx = MirContext::empty_with_map(&node_types);
        let result = MirLowerer::lower_function(&decl, &[decl.clone()], &ctx);
        assert!(result.is_err());
    }

    #[test]
    fn lower_let_binding() {
        let binding = let_stmt("x", Some("i32"), int_expr(10));
        // The checker files an annotated binding's type under its statement.
        let node_types = HashMap::from([(binding.id, Type::I32)]);
        let decl = make_fn("f", vec![], None, vec![binding, return_stmt(None)]);
        let ctx = MirContext::empty_with_map(&node_types);
        let f = MirLowerer::lower_function(&decl, &[decl.clone()], &ctx).expect("lowering failed").remove(0);
        let x_local = f.locals.iter().find(|l| l.name.as_deref() == Some("x"));
        assert!(x_local.is_some());
        assert_eq!(x_local.unwrap().ty, MirType::I32);
    }

    #[test]
    fn lower_let_infers_type() {
        let decl = make_fn("f", vec![], None, vec![
            let_stmt("x", None, int_expr(42)),
            return_stmt(None),
        ]);
        let f = lower_one(&decl);
        let x_local = f.locals.iter().find(|l| l.name.as_deref() == Some("x")).unwrap();
        assert_eq!(x_local.ty, MirType::I64);
    }

    #[test]
    fn lower_assignment() {
        let decl = make_fn("f", vec![], None, vec![
            let_stmt("x", Some("i32"), int_expr(0)),
            assign_stmt(ident_expr("x"), int_expr(42)),
            return_stmt(None),
        ]);
        let f = lower_one(&decl);
        let assign_count = f.blocks.iter()
            .flat_map(|b| b.statements.iter())
            .filter(|s| matches!(s.kind, MirStmtKind::Assign { .. }))
            .count();
        assert!(assign_count >= 2);
    }

    // ═══════════════════════════════════════════════════════════
    // Operators
    // ═══════════════════════════════════════════════════════════

    #[test]
    fn lower_binary_op_and_or() {
        // Short-circuit: `&&`/`||` lower to a branch + per-arm assigns,
        // not a single BinaryOp. Verify the branch terminator is emitted.
        let decl = make_fn("f", vec![], Some("bool"), vec![
            return_stmt(Some(binary_expr(BinOp::And, bool_expr(true), bool_expr(false)))),
        ]);
        let f = lower_one(&decl);
        assert!(has_branch(&f));
    }

    #[test]
    fn lower_desugared_add_method() {
        let decl = make_fn("f", vec![("a", "i32"), ("b", "i32")], Some("i32"), vec![
            return_stmt(Some(method_call_expr(ident_expr("a"), "add", vec![ident_expr("b")]))),
        ]);
        let f = lower_one(&decl);
        assert!(find_assign_binop(&f));
    }

    #[test]
    fn lower_desugared_neg_method() {
        let decl = make_fn("f", vec![("a", "i32")], Some("i32"), vec![
            return_stmt(Some(method_call_expr(ident_expr("a"), "neg", vec![]))),
        ]);
        let f = lower_one(&decl);
        assert!(find_assign_unaryop(&f));
    }

    #[test]
    fn lower_unary_not() {
        let decl = make_fn("f", vec![], Some("bool"), vec![
            return_stmt(Some(unary_expr(UnaryOp::Not, bool_expr(true)))),
        ]);
        let f = lower_one(&decl);
        assert!(find_assign_unaryop(&f));
    }

    // ═══════════════════════════════════════════════════════════
    // Function calls
    // ═══════════════════════════════════════════════════════════

    #[test]
    fn lower_function_call() {
        let callee = make_fn("greet", vec![], None, vec![return_stmt(None)]);
        let decl = make_fn("main", vec![], None, vec![
            expr_stmt(call_expr("greet", vec![])),
            return_stmt(None),
        ]);
        let f = lower(&decl, &[decl.clone(), callee]);
        assert!(find_call(&f, "greet"));
    }

    #[test]
    fn lower_call_with_args() {
        let add = make_fn("add", vec![("a", "i32"), ("b", "i32")], Some("i32"), vec![
            return_stmt(Some(int_expr(0))),
        ]);
        let decl = make_fn("main", vec![], Some("i32"), vec![
            return_stmt(Some(call_expr("add", vec![int_expr(1), int_expr(2)]))),
        ]);
        let f = lower(&decl, &[decl.clone(), add]);
        assert!(find_call(&f, "add"));
    }

    // ═══════════════════════════════════════════════════════════
    // Function metadata
    // ═══════════════════════════════════════════════════════════

    #[test]
    fn lower_function_params() {
        let decl = make_fn("add", vec![("a", "i32"), ("b", "i32")], Some("i32"), vec![
            return_stmt(Some(int_expr(0))),
        ]);
        let f = lower_one(&decl);
        assert_eq!(f.params.len(), 2);
        assert_eq!(f.params[0].name.as_deref(), Some("a"));
        assert_eq!(f.params[0].ty, MirType::I32);
        assert_eq!(f.params[1].name.as_deref(), Some("b"));
        assert!(f.params[0].is_param);
        assert!(f.params[1].is_param);
    }

    #[test]
    fn lower_function_name_and_ret_ty() {
        let decl = make_fn("compute", vec![], Some("f64"), vec![return_stmt(Some(float_expr(0.0)))]);
        let f = lower_one(&decl);
        assert_eq!(f.name, "compute");
        assert_eq!(f.ret_ty, MirType::F64);
    }

    #[test]
    fn lower_void_return() {
        let decl = make_fn("f", vec![], None, vec![return_stmt(None)]);
        let f = lower_one(&decl);
        let ret = f.blocks.iter().find(|b| matches!(b.terminator.kind, MirTerminatorKind::Return { .. })).unwrap();
        assert!(matches!(ret.terminator.kind, MirTerminatorKind::Return { value: None }));
    }

    // ═══════════════════════════════════════════════════════════
    // parse_type_str
    // ═══════════════════════════════════════════════════════════

    #[test]
    fn resolve_type_name_coverage() {
        let node_types = HashMap::new();
        let ctx = MirContext::empty_with_map(&node_types);
        assert_eq!(ctx.resolve_type_name("i8"), MirType::I8);
        assert_eq!(ctx.resolve_type_name("i16"), MirType::I16);
        assert_eq!(ctx.resolve_type_name("i32"), MirType::I32);
        assert_eq!(ctx.resolve_type_name("i64"), MirType::I64);
        assert_eq!(ctx.resolve_type_name("u8"), MirType::U8);
        assert_eq!(ctx.resolve_type_name("u16"), MirType::U16);
        assert_eq!(ctx.resolve_type_name("u32"), MirType::U32);
        assert_eq!(ctx.resolve_type_name("u64"), MirType::U64);
        assert_eq!(ctx.resolve_type_name("f32"), MirType::F32);
        assert_eq!(ctx.resolve_type_name("f64"), MirType::F64);
        assert_eq!(ctx.resolve_type_name("bool"), MirType::Bool);
        assert_eq!(ctx.resolve_type_name("char"), MirType::Char);
        assert_eq!(ctx.resolve_type_name("string"), MirType::Buffer);
        assert_eq!(ctx.resolve_type_name("SomeStruct"), MirType::Ptr);
    }

    // ═══════════════════════════════════════════════════════════
    // Control flow
    // ═══════════════════════════════════════════════════════════

    #[test]
    fn lower_if_creates_branch() {
        let decl = make_fn("f", vec![], Some("i64"), vec![
            return_stmt(Some(if_expr(bool_expr(true), int_expr(1), Some(int_expr(2))))),
        ]);
        let f = lower_one(&decl);
        assert!(has_branch(&f));
        assert!(count_blocks(&f) >= 4);
    }

    #[test]
    fn lower_if_without_else() {
        let decl = make_fn("f", vec![], None, vec![
            return_stmt(Some(if_expr(bool_expr(true), int_expr(1), None))),
        ]);
        let f = lower_one(&decl);
        assert!(has_branch(&f));
    }

    #[test]
    fn lower_match_creates_switch() {
        let decl = make_fn("f", vec![("x", "i32")], Some("i64"), vec![
            return_stmt(Some(match_expr(
                ident_expr("x"),
                vec![
                    MatchArm { pattern: Pattern::new(NodeId(1), PatternKind::Literal(Box::new(int_expr(1))), rask_ast::Span::new(0, 0)), guard: None, body: Box::new(int_expr(10)) },
                    MatchArm { pattern: Pattern::new(NodeId(2), PatternKind::Literal(Box::new(int_expr(2))), rask_ast::Span::new(0, 0)), guard: None, body: Box::new(int_expr(20)) },
                ],
            ))),
        ]);
        let f = lower_one(&decl);
        assert!(has_switch(&f));
    }

    #[test]
    fn lower_while_loop_cfg() {
        let decl = make_fn("f", vec![], None, vec![
            let_stmt("x", Some("i32"), int_expr(10)),
            while_stmt(
                binary_expr(BinOp::Gt, ident_expr("x"), int_expr(0)),
                vec![assign_stmt(ident_expr("x"), int_expr(0))],
            ),
            return_stmt(None),
        ]);
        let f = lower_one(&decl);
        assert!(has_branch(&f));
        assert!(has_goto(&f));
        assert!(count_blocks(&f) >= 4);
    }

    #[test]
    fn lower_for_loop() {
        let range = Expr {
            id: NodeId(300),
            kind: ExprKind::Range {
                start: Some(Box::new(int_expr(0))),
                end: Some(Box::new(int_expr(10))),
                inclusive: false,
            },
            span: sp(),
        };
        let decl = make_fn("f", vec![], None, vec![
            for_stmt("i", range, vec![expr_stmt(call_expr("process", vec![ident_expr("i")]))]),
            return_stmt(None),
        ]);
        let f = lower_one(&decl);
        assert!(has_branch(&f));
        // Range for-loops desugar to counter-based while (no "next" call)
        assert!(find_call(&f, "process"));
    }

    #[test]
    fn lower_infinite_loop() {
        let decl = make_fn("f", vec![], None, vec![
            loop_stmt(None, vec![break_stmt(None, None)]),
            return_stmt(None),
        ]);
        let f = lower_one(&decl);
        assert!(has_goto(&f));
        assert!(has_return(&f));
    }

    #[test]
    fn lower_continue() {
        let decl = make_fn("f", vec![], None, vec![
            let_stmt("x", Some("i32"), int_expr(0)),
            while_stmt(
                binary_expr(BinOp::Lt, ident_expr("x"), int_expr(10)),
                vec![continue_stmt(None)],
            ),
            return_stmt(None),
        ]);
        let f = lower_one(&decl);
        let goto_count = f.blocks.iter()
            .filter(|b| matches!(b.terminator.kind, MirTerminatorKind::Goto { .. }))
            .count();
        assert!(goto_count >= 2);
    }

    #[test]
    fn lower_break_outside_loop_errors() {
        let decl = make_fn("f", vec![], None, vec![break_stmt(None, None)]);
        let node_types = HashMap::new();
        let ctx = MirContext::empty_with_map(&node_types);
        let result = MirLowerer::lower_function(&decl, &[decl.clone()], &ctx);
        assert!(result.is_err());
    }

    #[test]
    fn lower_continue_outside_loop_errors() {
        let decl = make_fn("f", vec![], None, vec![continue_stmt(None)]);
        let node_types = HashMap::new();
        let ctx = MirContext::empty_with_map(&node_types);
        let result = MirLowerer::lower_function(&decl, &[decl.clone()], &ctx);
        assert!(result.is_err());
    }

    // ═══════════════════════════════════════════════════════════
    // Error handling
    // ═══════════════════════════════════════════════════════════

    #[test]
    fn lower_try_creates_tag_check() {
        let callee = make_fn("fallible", vec![], Some("i32"), vec![return_stmt(Some(int_expr(0)))]);
        let decl = make_fn("f", vec![], Some("i32"), vec![
            return_stmt(Some(try_expr(call_expr("fallible", vec![])))),
        ]);
        let f = lower(&decl, &[decl.clone(), callee]);
        assert!(find_enum_tag(&f));
        assert!(has_branch(&f));
    }

    #[test]
    fn lower_ensure_push_cleanup_return() {
        let decl = make_fn("f", vec![], None, vec![
            ensure_stmt(
                vec![expr_stmt(call_expr("do_work", vec![]))],
                None,
            ),
            return_stmt(None),
        ]);
        let f = lower_one(&decl);
        assert!(find_ensure_push(&f));
        // Body goes in cleanup block, exit uses CleanupReturn
        assert!(find_cleanup_return(&f));
    }

    #[test]
    fn lower_unwrap_panics_on_err() {
        let decl = make_fn("f", vec![("x", "i32")], Some("i32"), vec![
            return_stmt(Some(Expr {
                id: NodeId(400),
                kind: ExprKind::Unwrap {
                    expr: Box::new(ident_expr("x")),
                    message: None,
                    bang: sp(),
                },
                span: sp(),
            })),
        ]);
        let f = lower_one(&decl);
        assert!(find_enum_tag(&f));
        assert!(has_branch(&f));
        assert!(find_call(&f, "panic_unwrap"));
        assert!(f.blocks.iter().any(|b| matches!(b.terminator.kind, MirTerminatorKind::Unreachable)));
    }

    // ═══════════════════════════════════════════════════════════
    // End-to-end
    // ═══════════════════════════════════════════════════════════

    #[test]
    fn e2e_hello_world() {
        let print_fn = make_fn("print", vec![("s", "string")], None, vec![return_stmt(None)]);
        let decl = make_fn("main", vec![], None, vec![
            expr_stmt(call_expr("print", vec![string_expr("Hello, world!")])),
        ]);
        let f = lower(&decl, &[decl.clone(), print_fn]);
        assert_eq!(f.name, "main");
        assert!(find_call(&f, "print"));
    }

    #[test]
    fn e2e_mir_display_roundtrip() {
        let decl = make_fn("factorial", vec![("n", "i32")], Some("i32"), vec![
            return_stmt(Some(ident_expr("n"))),
        ]);
        let f = lower_one(&decl);
        let output = format!("{}", f);
        assert!(output.contains(" factorial("));
        assert!(output.contains("n: i32"));
        assert!(output.contains("-> i32"));
        assert!(output.contains("bb0:"));
        assert!(output.contains("return"));
    }

    #[test]
    fn e2e_nested_calls() {
        let g = make_fn("g", vec![("a", "i32")], Some("i32"), vec![return_stmt(Some(ident_expr("a")))]);
        let h = make_fn("h", vec![("a", "i32")], Some("i32"), vec![return_stmt(Some(ident_expr("a")))]);
        let decl = make_fn("f", vec![("x", "i32")], Some("i32"), vec![
            return_stmt(Some(call_expr("g", vec![call_expr("h", vec![ident_expr("x")])]))),
        ]);
        let all = vec![decl.clone(), g, h];
        let f = lower(&decl, &all);
        assert!(find_call(&f, "g"));
        assert!(find_call(&f, "h"));
    }

    #[test]
    fn e2e_assert_generates_branch() {
        let decl = make_fn("f", vec![("x", "i32")], None, vec![
            expr_stmt(Expr {
                id: NodeId(500),
                kind: ExprKind::Assert {
                    condition: Box::new(binary_expr(BinOp::Gt, ident_expr("x"), int_expr(0))),
                    message: Some(Box::new(string_expr("x must be positive"))),
                },
                span: sp(),
            }),
            return_stmt(None),
        ]);
        let f = lower_one(&decl);
        assert!(has_branch(&f));
        assert!(find_call(&f, "assert_fail"));
        assert!(f.blocks.iter().any(|b| matches!(b.terminator.kind, MirTerminatorKind::Unreachable)));
    }

    #[test]
    fn e2e_cast_expression() {
        let decl = make_fn("f", vec![("x", "i32")], Some("i64"), vec![
            return_stmt(Some(Expr {
                id: NodeId(600),
                kind: ExprKind::Cast {
                    expr: Box::new(ident_expr("x")),
                    ty: rask_ast::ty::TypeExpr::named("i64"),
                },
                span: sp(),
            })),
        ]);
        let f = lower_one(&decl);
        let has_cast = f.blocks.iter().any(|b| {
            b.statements.iter().any(|s| matches!(s.kind, MirStmtKind::Assign { rvalue: MirRValue::Cast { .. }, .. }))
        });
        assert!(has_cast);
    }

    // ═══════════════════════════════════════════════════════════
    // Type constructors + enum variants
    // ═══════════════════════════════════════════════════════════

    fn lower_with_ctx(decl: &Decl, all_decls: &[Decl], ctx: &MirContext) -> MirFunction {
        let mut fns = MirLowerer::lower_function(decl, all_decls, ctx).expect("lowering failed");
        fns.remove(0)
    }

    fn find_store(f: &MirFunction) -> bool {
        f.blocks.iter().any(|b| {
            b.statements.iter().any(|s| matches!(s.kind, MirStmtKind::Store { .. }))
        })
    }

    fn count_stores(f: &MirFunction) -> usize {
        f.blocks.iter()
            .flat_map(|b| b.statements.iter())
            .filter(|s| matches!(s.kind, MirStmtKind::Store { .. }))
            .count()
    }

    #[test]
    fn lower_enum_variant_construct() {
        // Shape.Circle(5.0) → store tag 0, store payload f64
        use rask_layout::{EnumLayout, VariantLayout, FieldLayout};

        let shape_enum = EnumLayout {
            key: Some(rask_layout::LayoutKey::of(rask_types::TypeId(0))),
            name: "Shape".to_string(),
            size: 16,
            align: 8,
            tag_ty: rask_types::Type::U8,
            tag_offset: 0,
            variants: vec![
                VariantLayout {
                    name: "Circle".to_string(),
                    tag: 0,
                    payload_offset: 8,
                    payload_size: 8,
                    fields: vec![FieldLayout {
                        name: "f0".to_string(),
                        ty: rask_types::Type::F64,
                        offset: 0,
                        size: 8,
                        align: 8,
                        attrs: vec![],
                        has_declared_default: false,
                        is_public: true,
                        serialized: true,
                        decl_index: 0,
                        is_type_param: false,
                        is_float: false,
                        bits: None,
                    }],
                    attrs: vec![],
                },
                VariantLayout {
                    name: "Square".to_string(),
                    tag: 1,
                    payload_offset: 8,
                    payload_size: 8,
                    fields: vec![FieldLayout {
                        name: "f0".to_string(),
                        ty: rask_types::Type::F64,
                        offset: 0,
                        size: 8,
                        align: 8,
                        attrs: vec![],
                        has_declared_default: false,
                        is_public: true,
                        serialized: true,
                        decl_index: 0,
                        is_type_param: false,
                        is_float: false,
                        bits: None,
                    }],
                    attrs: vec![],
                },
            ],
            attrs: vec![],
        };

        let enum_layouts = vec![shape_enum];
        // The checker types a variant constructor as its enum.
        let call = method_call_expr(ident_expr("Shape"), "Circle", vec![float_expr(5.0)]);
        let node_types = HashMap::from([(call.id, rask_types::Type::Named(rask_types::TypeId(0)))]);
        let folded = Folded::default();
        let type_names = HashMap::new();
        let empty_coercions = HashMap::new();
        let empty_error_wraps = HashMap::new();
        let empty_fallback_shape = std::collections::HashSet::new();
        let empty_escaping = std::collections::HashSet::new();
        let empty_lent = std::collections::HashMap::new();
        let empty_ensure_cancels = std::collections::HashMap::new();
        let empty_ensure_subjects = std::collections::HashMap::new();
        let empty_try_placement = HashMap::new();
        let empty_targets = HashMap::new();
        let empty_operator_targets = HashMap::new();
        let empty_type_defs = rask_check::TypeTable::default();
        let ctx = MirContext {
            // No checker in a hand-built lowering unit, so there's no GC9
            // decision to read. Stated, not defaulted.
            mutate_self_fns: None,
            take_self_fns: None,
            struct_layouts: &[],
            enum_layouts: &enum_layouts,
            node_types: NodeMap::of(&node_types),
            type_names: &type_names,
            type_defs: &empty_type_defs,
            target: rask_ast::Target::LP64,
            comptime_inline: false,
            folded: &folded,
            package_modules: &std::collections::HashSet::new(),
            sources: None,
            interface_methods: HashMap::new(),
            interface_take_self: HashMap::new(),
            interface_coercions: &empty_coercions,
            interface_casts: &empty_coercions,
            erased_try_errors: empty::erased_try_errors(),
            catch_block_errors: empty::catch_block_errors(),
            arm_widenings: &EMPTY_ARM_WIDENINGS,
            c_fn_pointers: &crate::lower::EMPTY_C_FN_POINTERS,
            c_contexts: &crate::lower::EMPTY_C_CONTEXTS,
            copied_reads: &crate::lower::EMPTY_COPIED_READS,
            c_macro_calls: &crate::lower::EMPTY_C_MACRO_CALLS,
            error_wraps: &empty_error_wraps,
            fallback_keeps_shape: &empty_fallback_shape,
            err_returns: &empty_fallback_shape,
            escaping_closures: &empty_escaping,
            lent_captures: &empty_lent,
            field_reuses: &empty_escaping,
            quiet_loops: &empty_escaping,
            moving_reads: &empty_escaping,
            ensure_cancels: &empty_ensure_cancels,
            ensure_subjects: &empty_ensure_subjects,
            task_bound_closures: NodeSet::of(&empty_escaping),
            try_chain_placement: &empty_try_placement,
            map_key_fns: CallMap::of(empty::map_key_fns()),
            decode_defaults: empty::decode_defaults(),
            claim_generators: empty::claim_generators(),
            custom_decodes: empty::custom_decodes(),
            custom_encodes: empty::custom_encodes(),
            own_debugs: empty::own_debugs(),
            elem_clones: empty::elem_clones(),
            vtables: empty::vtables(),
            symbols: empty::symbols(),
            unreached_consts: empty::node_ids(),
            entry: None,
            call_targets: NodeMap::of(&empty_targets),
            instance_args: None,
            stand_in: false,
            copy_params: Default::default(),
            type_params: &[],
            owner_bounds: &[],
            operator_targets: NodeMap::of(&empty_operator_targets),
            handle_releases: Default::default(),
            const_slot_types: std::cell::RefCell::new(HashMap::new()),
            inferred_fn_ret: &EMPTY_INFERRED_RET,
            fn_sigs: &EMPTY_FN_SIGS,
            typed: None,
            instances: HashMap::new(),
            next_func: std::cell::Cell::new(0),
            const_inits: std::cell::RefCell::new(HashMap::new()),
            const_init_all: std::cell::OnceCell::new(),
            signatures: std::cell::OnceCell::new(),
        };

        let decl = make_fn("f", vec![], None, vec![
            expr_stmt(call),
            return_stmt(None),
        ]);
        let f = lower_with_ctx(&decl, &[decl.clone()], &ctx);

        // Should emit stores for tag + payload, not a Call
        assert!(find_store(&f));
        assert_eq!(count_stores(&f), 2); // tag store + payload store
        assert!(!find_call(&f, "Circle"));
    }

    #[test]
    fn lower_enum_variant_no_payload() {
        // Color.Red() → store tag only
        use rask_layout::{EnumLayout, VariantLayout};

        let color_enum = EnumLayout {
            key: Some(rask_layout::LayoutKey::of(rask_types::TypeId(0))),
            name: "Color".to_string(),
            size: 1,
            align: 1,
            tag_ty: rask_types::Type::U8,
            tag_offset: 0,
            variants: vec![
                VariantLayout { name: "Red".to_string(), tag: 0, payload_offset: 0, payload_size: 0, fields: vec![], attrs: vec![] },
                VariantLayout { name: "Green".to_string(), tag: 1, payload_offset: 0, payload_size: 0, fields: vec![], attrs: vec![] },
                VariantLayout { name: "Blue".to_string(), tag: 2, payload_offset: 0, payload_size: 0, fields: vec![], attrs: vec![] },
            ],
            attrs: vec![],
        };

        let enum_layouts = vec![color_enum];
        // The checker types a variant constructor as its enum.
        let call = method_call_expr(ident_expr("Color"), "Red", vec![]);
        let node_types = HashMap::from([(call.id, rask_types::Type::Named(rask_types::TypeId(0)))]);
        let folded = Folded::default();
        let type_names = HashMap::new();
        let empty_coercions = HashMap::new();
        let empty_error_wraps = HashMap::new();
        let empty_fallback_shape = std::collections::HashSet::new();
        let empty_escaping = std::collections::HashSet::new();
        let empty_lent = std::collections::HashMap::new();
        let empty_ensure_cancels = std::collections::HashMap::new();
        let empty_ensure_subjects = std::collections::HashMap::new();
        let empty_try_placement = HashMap::new();
        let empty_targets = HashMap::new();
        let empty_operator_targets = HashMap::new();
        let empty_type_defs = rask_check::TypeTable::default();
        let ctx = MirContext {
            // No checker in a hand-built lowering unit, so there's no GC9
            // decision to read. Stated, not defaulted.
            mutate_self_fns: None,
            take_self_fns: None,
            struct_layouts: &[],
            enum_layouts: &enum_layouts,
            node_types: NodeMap::of(&node_types),
            type_names: &type_names,
            type_defs: &empty_type_defs,
            target: rask_ast::Target::LP64,
            comptime_inline: false,
            folded: &folded,
            package_modules: &std::collections::HashSet::new(),
            sources: None,
            interface_methods: HashMap::new(),
            interface_take_self: HashMap::new(),
            interface_coercions: &empty_coercions,
            interface_casts: &empty_coercions,
            erased_try_errors: empty::erased_try_errors(),
            catch_block_errors: empty::catch_block_errors(),
            arm_widenings: &EMPTY_ARM_WIDENINGS,
            c_fn_pointers: &crate::lower::EMPTY_C_FN_POINTERS,
            c_contexts: &crate::lower::EMPTY_C_CONTEXTS,
            copied_reads: &crate::lower::EMPTY_COPIED_READS,
            c_macro_calls: &crate::lower::EMPTY_C_MACRO_CALLS,
            error_wraps: &empty_error_wraps,
            fallback_keeps_shape: &empty_fallback_shape,
            err_returns: &empty_fallback_shape,
            escaping_closures: &empty_escaping,
            lent_captures: &empty_lent,
            field_reuses: &empty_escaping,
            quiet_loops: &empty_escaping,
            moving_reads: &empty_escaping,
            ensure_cancels: &empty_ensure_cancels,
            ensure_subjects: &empty_ensure_subjects,
            task_bound_closures: NodeSet::of(&empty_escaping),
            try_chain_placement: &empty_try_placement,
            map_key_fns: CallMap::of(empty::map_key_fns()),
            decode_defaults: empty::decode_defaults(),
            claim_generators: empty::claim_generators(),
            custom_decodes: empty::custom_decodes(),
            custom_encodes: empty::custom_encodes(),
            own_debugs: empty::own_debugs(),
            elem_clones: empty::elem_clones(),
            vtables: empty::vtables(),
            symbols: empty::symbols(),
            unreached_consts: empty::node_ids(),
            entry: None,
            call_targets: NodeMap::of(&empty_targets),
            instance_args: None,
            stand_in: false,
            copy_params: Default::default(),
            type_params: &[],
            owner_bounds: &[],
            operator_targets: NodeMap::of(&empty_operator_targets),
            handle_releases: Default::default(),
            const_slot_types: std::cell::RefCell::new(HashMap::new()),
            inferred_fn_ret: &EMPTY_INFERRED_RET,
            fn_sigs: &EMPTY_FN_SIGS,
            typed: None,
            instances: HashMap::new(),
            next_func: std::cell::Cell::new(0),
            const_inits: std::cell::RefCell::new(HashMap::new()),
            const_init_all: std::cell::OnceCell::new(),
            signatures: std::cell::OnceCell::new(),
        };

        let decl = make_fn("f", vec![], None, vec![
            expr_stmt(call),
            return_stmt(None),
        ]);
        let f = lower_with_ctx(&decl, &[decl.clone()], &ctx);

        assert!(find_store(&f));
        assert_eq!(count_stores(&f), 1); // tag only
    }

    #[test]
    fn lower_enum_variant_multi_field() {
        // Msg.Pair(1, 2) → store tag + 2 payload fields
        use rask_layout::{EnumLayout, VariantLayout, FieldLayout};

        let msg_enum = EnumLayout {
            key: Some(rask_layout::LayoutKey::of(rask_types::TypeId(0))),
            name: "Msg".to_string(),
            size: 12,
            align: 4,
            tag_ty: rask_types::Type::U8,
            tag_offset: 0,
            variants: vec![
                VariantLayout { name: "Empty".to_string(), tag: 0, payload_offset: 4, payload_size: 0, fields: vec![], attrs: vec![] },
                VariantLayout {
                    name: "Pair".to_string(),
                    tag: 1,
                    payload_offset: 4,
                    payload_size: 8,
                    fields: vec![
                        FieldLayout { name: "f0".to_string(), ty: rask_types::Type::I32, offset: 0, size: 4, align: 4, attrs: vec![], has_declared_default: false, is_public: true, serialized: true, decl_index: 0, is_type_param: false, is_float: false, bits: None },
                        FieldLayout { name: "f1".to_string(), ty: rask_types::Type::I32, offset: 4, size: 4, align: 4, attrs: vec![], has_declared_default: false, is_public: true, serialized: true, decl_index: 0, is_type_param: false, is_float: false, bits: None },
                    ],
                    attrs: vec![],
                },
            ],
            attrs: vec![],
        };

        let enum_layouts = vec![msg_enum];
        // The checker types a variant constructor as its enum.
        let call = method_call_expr(ident_expr("Msg"), "Pair", vec![int_expr(1), int_expr(2)]);
        let node_types = HashMap::from([(call.id, rask_types::Type::Named(rask_types::TypeId(0)))]);
        let folded = Folded::default();
        let type_names = HashMap::new();
        let empty_coercions = HashMap::new();
        let empty_error_wraps = HashMap::new();
        let empty_fallback_shape = std::collections::HashSet::new();
        let empty_escaping = std::collections::HashSet::new();
        let empty_lent = std::collections::HashMap::new();
        let empty_ensure_cancels = std::collections::HashMap::new();
        let empty_ensure_subjects = std::collections::HashMap::new();
        let empty_try_placement = HashMap::new();
        let empty_targets = HashMap::new();
        let empty_operator_targets = HashMap::new();
        let empty_type_defs = rask_check::TypeTable::default();
        let ctx = MirContext {
            // No checker in a hand-built lowering unit, so there's no GC9
            // decision to read. Stated, not defaulted.
            mutate_self_fns: None,
            take_self_fns: None,
            struct_layouts: &[],
            enum_layouts: &enum_layouts,
            node_types: NodeMap::of(&node_types),
            type_names: &type_names,
            type_defs: &empty_type_defs,
            target: rask_ast::Target::LP64,
            comptime_inline: false,
            folded: &folded,
            package_modules: &std::collections::HashSet::new(),
            sources: None,
            interface_methods: HashMap::new(),
            interface_take_self: HashMap::new(),
            interface_coercions: &empty_coercions,
            interface_casts: &empty_coercions,
            erased_try_errors: empty::erased_try_errors(),
            catch_block_errors: empty::catch_block_errors(),
            arm_widenings: &EMPTY_ARM_WIDENINGS,
            c_fn_pointers: &crate::lower::EMPTY_C_FN_POINTERS,
            c_contexts: &crate::lower::EMPTY_C_CONTEXTS,
            copied_reads: &crate::lower::EMPTY_COPIED_READS,
            c_macro_calls: &crate::lower::EMPTY_C_MACRO_CALLS,
            error_wraps: &empty_error_wraps,
            fallback_keeps_shape: &empty_fallback_shape,
            err_returns: &empty_fallback_shape,
            escaping_closures: &empty_escaping,
            lent_captures: &empty_lent,
            field_reuses: &empty_escaping,
            quiet_loops: &empty_escaping,
            moving_reads: &empty_escaping,
            ensure_cancels: &empty_ensure_cancels,
            ensure_subjects: &empty_ensure_subjects,
            task_bound_closures: NodeSet::of(&empty_escaping),
            try_chain_placement: &empty_try_placement,
            map_key_fns: CallMap::of(empty::map_key_fns()),
            decode_defaults: empty::decode_defaults(),
            claim_generators: empty::claim_generators(),
            custom_decodes: empty::custom_decodes(),
            custom_encodes: empty::custom_encodes(),
            own_debugs: empty::own_debugs(),
            elem_clones: empty::elem_clones(),
            vtables: empty::vtables(),
            symbols: empty::symbols(),
            unreached_consts: empty::node_ids(),
            entry: None,
            call_targets: NodeMap::of(&empty_targets),
            instance_args: None,
            stand_in: false,
            copy_params: Default::default(),
            type_params: &[],
            owner_bounds: &[],
            operator_targets: NodeMap::of(&empty_operator_targets),
            handle_releases: Default::default(),
            const_slot_types: std::cell::RefCell::new(HashMap::new()),
            inferred_fn_ret: &EMPTY_INFERRED_RET,
            fn_sigs: &EMPTY_FN_SIGS,
            typed: None,
            instances: HashMap::new(),
            next_func: std::cell::Cell::new(0),
            const_inits: std::cell::RefCell::new(HashMap::new()),
            const_init_all: std::cell::OnceCell::new(),
            signatures: std::cell::OnceCell::new(),
        };

        let decl = make_fn("f", vec![], None, vec![
            expr_stmt(call),
            return_stmt(None),
        ]);
        let f = lower_with_ctx(&decl, &[decl.clone()], &ctx);

        assert_eq!(count_stores(&f), 3); // tag + 2 fields
    }

    #[test]
    fn lower_method_on_value_still_works() {
        // a.add(b) where a is a local variable → BinaryOp (not static call)
        let decl = make_fn("f", vec![("a", "i32"), ("b", "i32")], Some("i32"), vec![
            return_stmt(Some(method_call_expr(ident_expr("a"), "add", vec![ident_expr("b")]))),
        ]);
        let f = lower_one(&decl);
        assert!(find_assign_binop(&f));
        assert!(!find_call(&f, "i32_add"));
    }

    // ═══════════════════════════════════════════════════════════
    // Concurrency: using Multitasking {} emits runtime init/shutdown
    // ═══════════════════════════════════════════════════════════

    #[test]
    fn lower_using_multitasking_emits_init_shutdown() {
        let using_block = Expr {
            id: NodeId(700),
            kind: ExprKind::UsingBlock {
                name: "Multitasking".to_string(),
                args: vec![],
                body: vec![
                    expr_stmt(call_expr("work", vec![])),
                ],
            },
            span: sp(),
        };
        let work = make_fn("work", vec![], None, vec![return_stmt(None)]);
        let decl = make_fn("main", vec![], None, vec![
            expr_stmt(using_block),
            return_stmt(None),
        ]);
        let f = lower(&decl, &[decl.clone(), work]);
        assert!(find_call(&f, "rask_runtime_init"), "missing rask_runtime_init call");
        assert!(find_call(&f, "rask_runtime_shutdown"), "missing rask_runtime_shutdown call");
        assert!(find_call(&f, "work"), "missing body work() call");
    }

    #[test]
    fn lower_using_threadpool_emits_init_shutdown() {
        let using_block = Expr {
            id: NodeId(701),
            kind: ExprKind::UsingBlock {
                name: "ThreadPool".to_string(),
                args: vec![],
                body: vec![
                    expr_stmt(call_expr("work", vec![])),
                ],
            },
            span: sp(),
        };
        let work = make_fn("work", vec![], None, vec![return_stmt(None)]);
        let decl = make_fn("main", vec![], None, vec![
            expr_stmt(using_block),
            return_stmt(None),
        ]);
        // ThreadPool installs the worker pool, not the green scheduler — the
        // two contexts are independent, and sharing one init was why
        // `workers: n` went nowhere (#686).
        let f = lower(&decl, &[decl.clone(), work]);
        assert!(find_call(&f, "rask_threadpool_init"), "ThreadPool should emit pool init");
        assert!(find_call(&f, "rask_threadpool_shutdown"), "ThreadPool should emit pool shutdown");
        assert!(!find_call(&f, "rask_runtime_init"), "ThreadPool must not start the green scheduler");
        assert!(find_call(&f, "work"));
    }

    #[test]
    fn lower_using_block_ending_in_return_tears_down_once() {
        let using_block = Expr {
            id: NodeId(703),
            kind: ExprKind::UsingBlock {
                name: "ThreadPool".to_string(),
                args: vec![],
                body: vec![expr_stmt(call_expr("work", vec![])), return_stmt(None)],
            },
            span: sp(),
        };
        let work = make_fn("work", vec![], None, vec![return_stmt(None)]);
        let decl = make_fn("main", vec![], None, vec![expr_stmt(using_block)]);
        // The return leaves through the cleanup chain, which runs the
        // teardown. The block's own exit code used to be appended to the
        // returning block as well, so the pool was shut down twice.
        let f = lower(&decl, &[decl.clone(), work]);
        let shuts_down = |b: &crate::MirBlock| {
            b.statements.iter().any(|s| matches!(&s.kind,
                MirStmtKind::Call { func, .. } if func.is_native("rask_threadpool_shutdown")))
        };
        for b in &f.blocks {
            if matches!(b.terminator.kind, MirTerminatorKind::CleanupReturn { .. }) {
                assert!(!shuts_down(b), "a returning block also ran the teardown inline");
            }
        }
    }

    #[test]
    fn lower_using_unknown_no_init() {
        let using_block = Expr {
            id: NodeId(702),
            kind: ExprKind::UsingBlock {
                name: "SomeOtherContext".to_string(),
                args: vec![],
                body: vec![
                    expr_stmt(call_expr("work", vec![])),
                ],
            },
            span: sp(),
        };
        let work = make_fn("work", vec![], None, vec![return_stmt(None)]);
        let decl = make_fn("main", vec![], None, vec![
            expr_stmt(using_block),
            return_stmt(None),
        ]);
        let f = lower(&decl, &[decl.clone(), work]);
        assert!(!find_call(&f, "rask_runtime_init"), "Unknown context should not emit init");
        assert!(!find_call(&f, "rask_runtime_shutdown"), "Unknown context should not emit shutdown");
        assert!(!find_call(&f, "rask_threadpool_init"), "Unknown context should not start a pool");
        assert!(find_call(&f, "work"));
    }
}

/// The call that builds one end of a channel (`channel_tx`, `channel_rx`) on
/// demand. The end is the caller's, released as its declared type says: one
/// sender or one receiver fewer, and the channel goes with the last of them.
pub(crate) fn channel_half(extract: &'static str) -> FunctionRef {
    FunctionRef::reading(extract).handing_back(channel_half_release(extract))
}

/// The MIR type of a channel end: a handle that frees itself by its declared
/// release. A plain `i64` here said nothing about freeing it, so a closure
/// environment carrying a `Sender` never gave it back.
pub(crate) fn channel_half_ty(extract: &'static str) -> MirType {
    let release = channel_half_release(extract);
    MirType::Container(
        crate::ContainerKind::handle(release)
            .unwrap_or_else(|| panic!("`{release}` is not a declared handle release")),
    )
}

fn channel_half_release(extract: &'static str) -> &'static str {
    let end = if extract == "rask_channel_get_tx" { "Sender" } else { "Receiver" };
    rask_stdlib::handles::declared_release(end)
        .unwrap_or_else(|| panic!("stdlib/async.rk declares no release for `{end}`"))
}

/// How a `for` body over a sequence leaves the enclosing function, or a loop
/// around it.
pub(crate) struct SeqExits {
    /// The body's view of the frame's flag, raised to 1 by a `return` and to
    /// `OUTER_EXIT_BASE + i` by the `i`th entry of `outer`.
    pub(crate) flag: LocalId,
    /// Block of the yield body that stops the sequence after raising the flag.
    pub(crate) stop_block: BlockId,
    /// `break lbl` / `continue lbl` naming a loop outside the body, in the
    /// order first met: `(label, is_continue)`. The frame running the loop
    /// does each one after the sequence returns.
    pub(crate) outer: Vec<(String, bool)>,
}

/// First flag value a labelled exit from a sequence body raises; 1 is `return`.
pub(crate) const OUTER_EXIT_BASE: i64 = 2;
