// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Monomorphization pass - eliminates generics by instantiating concrete copies.
//!
//! Takes type-checked AST and produces monomorphized program with:
//! - Concrete function instances for each unique (function_id, [type_args])
//! - Computed memory layouts for all structs and enums
//! - Reachability analysis starting from main()

pub mod drop_names;
pub mod runtime_abi;
mod instance;
mod reachability;
mod symbols;
pub mod reflect;

use rask_layout::{
    arg_owns_storage, generic_instance_name, compute_enum_layout, compute_struct_layout,
    compute_union_layout, type_size_align, EnumLayout, FieldLayout, LayoutCache, LayoutKey, StructLayout,
};
use rask_stdlib::is_stdlib_span;
pub use instance::Instance;
pub use symbols::{MessageCall, ResolvedCall, Symbols};

/// A function the program compiles, by identity rather than by name: a
/// monomorphized instance, or a function MIR lowering makes for itself (a
/// closure body, a wrapper, a thunk). Two functions spelled alike in two
/// packages have two ids. The symbol a function is linked under is only for
/// the linker and for messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct FuncId(pub u32);

impl std::fmt::Display for FuncId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "fn#{}", self.0)
    }
}

/// The synthetic attribute on a function a test or benchmark runner calls.
/// Each one is a root: nothing in the program calls it.
pub const RUNNER_ENTRY: &str = "runner_entry";
pub use reachability::{mangle_name, Monomorphizer};

use rask_ast::decl::Decl;
use rask_ast::NodeId;
use rask_types::{Type, TypeBinding, TypeDef, TypeId};
use rask_check::TypedProgram;
use std::collections::{HashMap, HashSet, VecDeque};

/// A type that writes its own `decode` (std.encoding/E12b), as the decoders
/// need it: what to read the input as, and the function that takes that and
/// answers `T or string`, the string being a rejection's message.
#[derive(Debug, Clone)]
pub struct CustomDecodeFn {
    /// What `decode` reads. Decoded the normal way first.
    pub wire: Type,
    /// The type's `__decode_checked`.
    pub adapter: FuncId,
}

/// Monomorphized program with all generics eliminated
/// The functions a map calls to hash and compare its keys.
#[derive(Debug, Clone)]
pub struct MapKeyFns {
    pub hash: FuncId,
    pub eq: FuncId,
}

/// What boxing one concrete type as `any I` points at.
#[derive(Debug, Clone)]
pub struct VTable {
    pub name: String,
    /// One per interface method, in the interface's order.
    pub slots: Vec<VTableSlot>,
}

#[derive(Debug, Clone)]
pub struct VTableSlot {
    pub method: String,
    /// The body the slot calls. `None` when the type has none for it, which
    /// codegen reports by the method's name.
    pub func: Option<FuncId>,
}

/// A vtable body for a method with no Rask body behind it, which the
/// compiler writes the way a direct call on `ty` lowers: a built-in's
/// `to_string` or `hash`, or a derived `debug`
/// (`MirLowerer::lower_written_slot`, #2312, #2407).
#[derive(Debug, Clone)]
pub struct WrittenSlot {
    pub id: FuncId,
    pub symbol: String,
    /// The boxed type.
    pub ty: Type,
    pub method: String,
    /// For `clone`: the box the copy goes into, and the type's own
    /// `clone(self) -> Self` that makes it, if it has a body. An interface's
    /// `clone(self) -> any I` is filled that way (type.interfaces/TR11).
    pub reboxed: Option<(rask_check::BoxedAs, Option<FuncId>)>,
}

pub struct MonoProgram {
    pub functions: Vec<MonoFunction>,
    /// How many function ids monomorphization gave out. Ids from here up are
    /// free for functions made later (lowering's closures and wrappers).
    pub ids_given: u32,
    pub struct_layouts: Vec<StructLayout>,
    pub enum_layouts: Vec<EnumLayout>,
    /// The checker's name for each type id. A resolved type carries an id, and
    /// whatever needs to know what it is — which handle a field owns, say —
    /// reads the name here rather than off the type's rendering.
    pub type_names: HashMap<rask_types::TypeId, String>,
    /// What frees each declared handle, by its id (`drop_names`).
    pub handle_releases: drop_names::HandleReleases,
    /// Calls that build a `Map` whose key compares through its own `eq`/`hash`,
    /// and the functions that are (#1391).
    pub map_key_fns: HashMap<NodeId, MapKeyFns>,
    /// (struct, field) → the method a `json.decode` calls for that field's
    /// default when the input leaves it out (std.encoding/E20).
    pub decode_defaults: HashMap<(rask_layout::LayoutKey, String), FuncId>,
    /// Type → the `generate` that builds it as a claim input (type.claims/IN2).
    pub claim_generators: HashMap<rask_types::TypeId, FuncId>,
    /// Type -> how it decodes through its own `decode` (std.encoding/E12b).
    pub custom_decodes: HashMap<rask_types::TypeId, CustomDecodeFn>,
    /// Type -> its `__encode_json`, for a type that writes itself out
    /// through its own `encode` (std.encoding/E12b).
    pub custom_encodes: HashMap<rask_types::TypeId, FuncId>,
    /// Type -> its own `debug`, where a derived debug renders a value of it
    /// as a part: a field, a payload, an element (std.fmt/G3, #2420).
    pub own_debugs: HashMap<rask_types::Type, FuncId>,
    /// Element type -> its `clone`, where a fixed array's clone (or a `Vec`
    /// made from a held array) runs each element's own (type.generics/CL1).
    pub elem_clones: HashMap<rask_types::Type, FuncId>,
    /// Every vtable the program boxes into, by (concrete type, interface).
    /// The one place a vtable's name and slots are decided; lowering points a
    /// box at an entry and codegen builds the data from it.
    pub vtables: HashMap<(Type, rask_check::BoxedAs), VTable>,
    /// Vtable bodies with no Rask declaration: lowering builds each from
    /// its type and method (#2312, #2407).
    pub written_slots: Vec<WrittenSlot>,
    /// Every function's symbol by its declaration, and what a call runs.
    pub symbols: Symbols,
    /// The functions run from outside the program's own calls
    /// (`Monomorphizer::roots`).
    pub roots: Vec<FuncId>,
    /// The program's entry point (`main`, or the function marked `@entry`).
    /// None in a runner build: the runner is the entry, and codegen makes it.
    pub entry: Option<FuncId>,
    /// The functions a test, bench or claim runner calls, by symbol.
    pub entries: HashMap<String, FuncId>,
    /// Stdlib consts nothing reachable reads, whose initializers don't run
    /// before `main` (`Monomorphizer::unreached_consts`, #1622).
    pub unreached_consts: std::collections::HashSet<NodeId>,
}

/// Everything recorded per node, for the whole program: the checker's records
/// plus the ones monomorphization carried onto instantiated bodies.
///
/// Lowering runs after monomorphization and sees both kinds of node, so it
/// wants one map of each. The two sets of ids are disjoint by construction:
/// instantiation allocates above everything the checker used. One struct so
/// no pipeline can take one merged table and forget the next; the native run
/// path used to lower with the checker's own `escaping_closures`, and so knew
/// nothing about a closure in a generic body.
pub struct NodeRecords {
    pub node_types: HashMap<NodeId, Type>,
    pub call_targets: HashMap<NodeId, rask_check::Callee>,
    /// OR1: operator calls a conformance answered.
    pub operator_targets: HashMap<NodeId, rask_check::OperatorTarget>,
    /// ER31a: `try` sites that wrap their error.
    pub error_wraps: HashMap<NodeId, rask_types::ErrorWrap>,
    /// ER14a: `??` sites that keep the optional shape.
    pub fallback_keeps_shape: HashSet<NodeId>,
    /// ER9: `return` values that go to the error side.
    pub err_returns: HashSet<NodeId>,
    /// CM1: closure literals that outlive the frame that built them.
    pub escaping_closures: HashSet<NodeId>,
    /// CM3: lent captures of those closures (ownership).
    pub lent_captures: HashMap<NodeId, Vec<String>>,
    /// Assignments whose new value takes the old one (ownership).
    pub field_reuses: HashSet<NodeId>,
    /// Loops over links that no delete can reach (ownership).
    pub quiet_loops: HashSet<NodeId>,
    /// See `TypedProgram::moving_reads`.
    pub moving_reads: HashSet<NodeId>,
    pub ensure_cancels: HashMap<NodeId, Vec<NodeId>>,
    pub ensure_subjects: HashMap<NodeId, String>,
    /// Closure literals that may not reach another task (#1356).
    pub task_bound_closures: HashSet<NodeId>,
}

impl NodeRecords {
    /// The checker's records alone, for a program with no instantiated bodies.
    pub fn from_typed(typed: &TypedProgram) -> Self {
        Self {
            node_types: typed.node_types.clone(),
            call_targets: typed.call_targets.clone(),
            operator_targets: typed.operator_targets.clone(),
            error_wraps: typed.error_wraps.clone(),
            fallback_keeps_shape: typed.fallback_keeps_shape.clone(),
            err_returns: typed.err_returns.clone(),
            escaping_closures: typed.escaping_closures.clone(),
            lent_captures: typed.lent_captures.clone(),
            field_reuses: typed.field_reuses.clone(),
            quiet_loops: typed.quiet_loops.clone(),
            moving_reads: typed.moving_reads.clone(),
            ensure_cancels: typed.ensure_cancels.clone(),
            ensure_subjects: typed.ensure_subjects.clone(),
            task_bound_closures: typed.task_bound_closures.clone(),
        }
    }
}


/// The key functions each map-building call in a function's body needs,
/// worked out while walking it. A generic body's differ in each of its
/// instances, so these are per function; what a call runs is read through
/// `Symbols` at the instance.
#[derive(Debug, Clone, Default)]
pub struct InstanceCalls {
    pub map_key_fns: HashMap<NodeId, MapKeyFns>,
}

/// Monomorphized function instance
pub struct MonoFunction {
    pub id: FuncId,
    /// The symbol it is linked under, and how messages name it.
    pub name: String,
    /// The declaration's own symbol, before type arguments: `Vec_max_by_key`
    /// for `Vec_max_by_key$Row_usize`.
    pub declared: String,
    /// The type parameters this copy fixes, each named by the parameter it binds.
    pub type_args: Vec<TypeBinding>,
    /// What each `T.Out` the function writes is on this instance, keyed
    /// `("T", "Out")` (AT6/AT8).
    pub projections: HashMap<(String, String), Type>,
    /// Its map-building calls' key functions, for a generic instance. Empty
    /// for a function with no type arguments: those are in
    /// `MonoProgram::map_key_fns`.
    pub calls: InstanceCalls,
    pub body: Decl,
    /// A copy at the declaration's own type parameters rather than at
    /// types: a generic body checked as written (`Roots::Every`). Nothing
    /// runs it.
    pub stand_in: bool,
    /// For a method of a generic type, the bounds its owner puts on the
    /// owner's parameters (`extend Ring<U> where U: Copy`).
    pub owner_bounds: Vec<rask_ast::decl::TypeParam>,
}

impl MonoFunction {
    /// Declared without a Rask body (`@native`, `@builtin`, `@unimplemented`):
    /// nothing compiles it, and a call to it is lowered by what it declares.
    /// Decided by the declaration, so a program's own empty `func drop` is
    /// still compiled.
    pub fn runs_in_runtime(&self) -> bool {
        matches!(&self.body.kind, rask_ast::decl::DeclKind::Fn(f) if f.body_lives_elsewhere())
    }
}

/// Ends a stand-in's symbol, so it never meets a real instance's.
pub(crate) const STAND_IN_SUFFIX: &str = "$stand_in";

/// The type names a field's layout waits on.
///
/// Only what the field holds by value. A builtin box or collection is a
/// pointer, so its size is known before what it points at; a program's generic
/// waits only on the arguments it holds inline (`inline_params`). Following
/// every argument made `enum Expr { Neg(Wrapped) }` and
/// `struct Wrapped { items: Vec<Expr> }` a cycle, the cycle fell back to
/// source order, and `Expr` was laid out before `Wrapped` had a size: an
/// 8-byte guess for a 32-byte payload (#1436).
///
/// The layouts that have to exist before one holding `ty` by value is laid
/// out: a declared type's own, and a program generic's instance at these
/// arguments (`One<Big>` is sized against its instance, #1444), plus whatever
/// the arguments it holds inline need.
fn collect_type_deps(
    ty: &Type,
    inline_params: &HashMap<TypeId, Vec<bool>>,
    handles: &HashSet<TypeId>,
    out: &mut HashSet<LayoutKey>,
) {
    let go = |t: &Type, out: &mut HashSet<LayoutKey>| collect_type_deps(t, inline_params, handles, out);
    match ty {
        Type::Named(id) => {
            out.insert(LayoutKey::of(*id));
        }
        // A handle's arguments live behind its pointer.
        Type::Generic { base, .. } if handles.contains(base) => {}
        Type::Generic { base, args } => {
            out.insert(LayoutKey::of(*base));
            let arg_tys: Vec<Type> = type_args_of(args);
            if arg_tys.len() == args.len() {
                out.insert(LayoutKey::instance(*base, arg_tys));
            }
            let inline = inline_params.get(base);
            for (i, arg) in args.iter().enumerate() {
                let held = inline.map_or(true, |flags| flags.get(i).copied().unwrap_or(true));
                if let (true, rask_types::GenericArg::Type(inner)) = (held, arg) {
                    go(inner, out);
                }
            }
        }
        Type::Result { ok, err } => {
            go(ok, out);
            go(err, out);
        }
        Type::Tuple(elems) | Type::Union(elems) => {
            for e in elems {
                go(e, out);
            }
        }
        Type::Array { elem, .. } => go(elem, out),
        _ => {}
    }
}

/// The type arguments of a generic, when each is a type.
fn type_args_of(args: &[rask_types::GenericArg]) -> Vec<Type> {
    args.iter()
        .filter_map(|a| match a {
            rask_types::GenericArg::Type(t) => Some((**t).clone()),
        })
        .collect()
}

/// The type parameters `ty` holds by value, not behind a handle's pointer.
fn held_params(ty: &Type, handles: &HashSet<TypeId>, out: &mut HashSet<String>) {
    let go = |t: &Type, out: &mut HashSet<String>| held_params(t, handles, out);
    match ty {
        Type::UnresolvedNamed(name) => {
            out.insert(name.clone());
        }
        Type::Generic { base, .. } if handles.contains(base) => {}
        Type::UnresolvedGeneric { name, .. } if rask_layout::generic_is_one_word(name) => {}
        Type::Heap(_) => {}
        Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => {
            for arg in args {
                if let rask_types::GenericArg::Type(inner) = arg {
                    go(inner, out);
                }
            }
        }
        Type::Result { ok, err } => {
            go(ok, out);
            go(err, out);
        }
        Type::Tuple(elems) | Type::Union(elems) => {
            for e in elems {
                go(e, out);
            }
        }
        Type::Array { elem, .. } => go(elem, out),
        _ => {}
    }
}

/// For each generic declaration, which of its parameters it holds by value
/// somewhere in its fields — not only behind a pointer. `List<T> { items:
/// Vec<T> }` holds none; `One<T> { v: T }` holds its one. A parameter passed
/// on to another of the program's generics counts as held, since that one
/// may hold it.
fn inline_type_params(declared: &[Declared], handles: &HashSet<TypeId>) -> HashMap<TypeId, Vec<bool>> {
    let mut out = HashMap::new();
    for d in declared {
        let params = d.def.type_params();
        if params.is_empty() || !matches!(d.def, TypeDef::Struct { .. } | TypeDef::Enum { .. }) {
            continue;
        }
        let mut held = HashSet::new();
        for ty in d.def.held_types() {
            held_params(ty, handles, &mut held);
        }
        out.insert(d.id, params.iter().map(|p| held.contains(p)).collect());
    }
    out
}

/// What laying out a program's generic instantiations needs from the checker.
struct Instantiations<'a> {
    /// Each instantiation the program mentions: the generic declaration and
    /// its arguments.
    reached: Vec<(TypeId, Vec<Type>)>,
    type_names: &'a HashMap<TypeId, String>,
}

/// A type the declarations define, as the checker registered it: what
/// layout reads.
struct Declared<'a> {
    id: TypeId,
    def: &'a TypeDef,
    /// Declared by the stdlib, whose generics are runtime objects behind an
    /// empty struct.
    in_stdlib: bool,
}

/// The types `decls` declare that take part in layout: structs, enums,
/// unions, and nominal newtypes, which a struct holding one needs sized first
/// (#445). A declaration the checker didn't register (it had errors) has none.
fn declared_types<'a>(decls: &[Decl], types: &'a rask_check::TypeTable) -> Vec<Declared<'a>> {
    decls
        .iter()
        .filter_map(|decl| {
            let id = types.declared_type(decl.id)?;
            let def = types.get(id)?;
            let laid_out = match def {
                TypeDef::Struct { .. } | TypeDef::Enum { .. } | TypeDef::Union { .. } | TypeDef::NominalAlias { .. } => true,
                TypeDef::Interface { .. } | TypeDef::Primitive { .. } => false,
            };
            laid_out.then(|| Declared { id, def, in_stdlib: is_stdlib_span(decl.span) })
        })
        .collect()
}

/// One layout to compute.
enum LayoutStep {
    /// The `Declared` at this index.
    Decl(usize),
    /// An instantiation of the generic `Declared` at `decl`, laid out as `name`.
    Instance { decl: usize, args: Vec<Type>, name: String },
}

/// The declarations' layouts and, given `inst`, one per instantiation that
/// needs its own, all in one dependency order. A declaration and an
/// instantiation can each hold the other: `Holder { o: One<Big> }` is sized
/// against `One$Big`, which is sized against `Big`. Laying out instantiations
/// in a second pass after every declaration left `Holder` with the shared
/// one-word `One` for a 24-byte field (#1444).
fn compute_layouts(
    decls: &[Decl],
    types: &rask_check::TypeTable,
    inst: Option<&Instantiations>,
    target: rask_ast::Target,
) -> (Vec<StructLayout>, Vec<EnumLayout>, LayoutCache) {
    let declared = declared_types(decls, types);
    let mut layout_cache = LayoutCache::new(target);
    // Every type whose size its declaration states (a handle, a runtime
    // scalar), whether or not its declaration is among `decls`: a program
    // holds a `Vec` without the stdlib's declarations being laid out.
    let mut handles = HashSet::new();
    for (i, def) in types.iter().enumerate() {
        let id = TypeId(i as u32);
        if layout_cache.note_declared_size(id, def) && def.runtime_handle().is_some() {
            handles.insert(id);
        }
    }
    let mut struct_layouts = Vec::new();
    let mut enum_layouts = Vec::new();

    // `Ordering` has no decl to compute a layout from: the compiler registers
    // it. It gets one anyway, so it behaves like every other fieldless enum
    // downstream: `compare` hands back a real Ordering value rather than a
    // bare tag (#729). It goes in first, so a struct with an `Ordering` field
    // is sized against it rather than a word (#1802).
    if let Some(id) = types.lang(rask_types::LangItem::Ordering) {
        let mut layout = rask_layout::ordering_layout();
        layout.key = Some(LayoutKey::of(id));
        layout_cache.insert(LayoutKey::of(id), (layout.size, layout.align));
        enum_layouts.push(layout);
    }

    let instances = inst.map_or_else(Vec::new, |i| instance_steps(&declared, &i.reached, i.type_names));
    let inline_params = inline_type_params(&declared, &handles);
    for step in layout_order(&declared, instances, &inline_params, &handles) {
        let idx = match step {
            LayoutStep::Decl(idx) => idx,
            LayoutStep::Instance { decl, args, name } => {
                lay_out_instance(
                    &declared[decl],
                    &args,
                    name,
                    types,
                    &handles,
                    &inline_params,
                    &mut layout_cache,
                    &mut struct_layouts,
                    &mut enum_layouts,
                );
                continue;
            }
        };
        let Declared { id, def, .. } = declared[idx];
        let generic = !def.type_params().is_empty();
        // A handle or a runtime scalar is the size its declaration says; its
        // layout (an empty struct) is still recorded for whoever reads fields.
        let declared_size = layout_cache.note_declared_size(id, def);
        let size_align = match def {
            TypeDef::Struct { .. } => {
                let mut layout = if generic {
                    // A generic declaration's shared layout: a word stands in
                    // for each type parameter. Instances that need their own
                    // get one above.
                    rask_layout::compute_shared_struct_layout(def, &layout_cache)
                } else {
                    compute_struct_layout(def, &[], &layout_cache)
                };
                layout.key = Some(LayoutKey::of(id));
                layout.name = types.type_name(id);
                let size_align = (layout.size, layout.align);
                struct_layouts.push(layout);
                size_align
            }
            TypeDef::Enum { .. } => {
                let mut layout = if generic {
                    rask_layout::compute_shared_enum_layout(def, &layout_cache)
                } else {
                    compute_enum_layout(def, &[], &layout_cache)
                };
                layout.key = Some(LayoutKey::of(id));
                layout.name = types.type_name(id);
                let size_align = (layout.size, layout.align);
                enum_layouts.push(layout);
                size_align
            }
            TypeDef::Union { .. } => {
                let mut layout = compute_union_layout(def, &layout_cache);
                layout.key = Some(LayoutKey::of(id));
                layout.name = types.type_name(id);
                let size_align = (layout.size, layout.align);
                struct_layouts.push(layout);
                size_align
            }
            // A nominal newtype has the same layout as what it wraps — it's
            // transparent, so it needs no layout of its own, just an entry so
            // fields typed by it get the right size. Without this a
            // `type Name = string` field was sized 8 instead of 16 and the
            // struct's later fields overlapped it (#445).
            // A generic one's shared size, for a field of a generic struct's
            // shared layout: what it wraps with a word per parameter, as the
            // struct's own are. Each instance gets its own above.
            TypeDef::NominalAlias { underlying, type_params, .. } if generic => {
                let word = Type::I64;
                let subst: HashMap<&str, &Type> = type_params.iter().map(|p| (p.as_str(), &word)).collect();
                type_size_align(&rask_layout::substitute_inside(underlying, &subst), &layout_cache)
            }
            TypeDef::NominalAlias { underlying, .. } => {
                // A field of one is a float to the C ABI when what it wraps is.
                layout_cache.note_nominal(id, underlying);
                type_size_align(underlying, &layout_cache)
            }
            TypeDef::Interface { .. } | TypeDef::Primitive { .. } => continue,
        };
        if !declared_size {
            layout_cache.insert(LayoutKey::of(id), size_align);
        }
    }

    (struct_layouts, enum_layouts, layout_cache)
}

/// One layout per *instantiation*, where the shared one has the wrong shape.
/// The placeholder gives every type parameter a word, which is right for a
/// scalar and right for anything boxed (a `Vec`, a `Map`, a `Shared`) since
/// those are pointers. It is wrong for anything that *is* its bytes — a struct,
/// enum, union, tuple, array, or a `string`: `One<Big>` stored 24 bytes into an
/// 8-byte slot and segfaulted on the read back (#781).
///
/// Only where such an argument is held by value, so `One<i32>` and
/// `Stack<Big> { items: Vec<T> }` keep the shared layout. Not "only where the
/// instance comes out bigger": `Maybe<string> { r: T? or MyErr }` is as big as
/// the shared one, because the error side is the wider, but its `T?` is a
/// `string?` inside. Reading the field through the shared layout typed the
/// string as a word and printed its bytes as a number (#1445).
#[allow(clippy::too_many_arguments)]
fn lay_out_instance(
    declared: &Declared,
    args: &[Type],
    instance_name: String,
    types: &rask_check::TypeTable,
    handles: &HashSet<TypeId>,
    inline_params: &HashMap<TypeId, Vec<bool>>,
    layout_cache: &mut LayoutCache,
    struct_layouts: &mut Vec<StructLayout>,
    enum_layouts: &mut Vec<EnumLayout>,
) {
    let def = declared.def;
    let held = inline_params.get(&declared.id);
    // Only when an argument the type holds by value overflows the shared slot,
    // or is a `T?` / `T or E` / union at any size. The shared slot is an `i64`,
    // and a wrapper there isn't wrapped: `Holder<bool?>(v: true)` stored a bare
    // `true` and the read found no tag. A `bool?` is two bytes now, so the size
    // alone no longer catches it...
    let overflows = args.iter().enumerate().any(|(i, a)| {
        held.map_or(true, |flags| flags.get(i).copied().unwrap_or(true))
            && (matches!(a, Type::Result { .. } | Type::Union(_))
                || inline_arg_size(a, types, layout_cache).is_some_and(|size| size > 8))
    });
    // ...or when it owns storage. A container argument fits the shared word
    // fine, and that is the problem: the shared layout says `i64`, the release
    // walk reads the layout, and `Pair<i64, Vec<i64>>`'s vector was freed by
    // nobody. The instance layout names the real type, and this one is kept
    // whatever its size.
    //
    // User declarations only. The stdlib's own generics are runtime objects
    // behind an empty struct — there is no field to describe — and giving
    // `Map<string, Vec<i32>>` an instance layout renamed the type out from
    // under method dispatch: `Map$string$Vec$i32_index`, a function nobody
    // emitted.
    let owns = !declared.in_stdlib && args.iter().any(|a| arg_owns_heap(a, handles));
    // ...or when the instance is laid out or typed differently at all. The
    // language's size is the instance's — `Pair<u8>` is two bytes to the copy
    // rule and to `reflect.size_of` — so memory has to be that too. A word per
    // parameter made `Pair<u8>` sixteen bytes here and two everywhere else.
    // And a field that only mentions a parameter keeps it in the shared
    // layout: `Edge<Leaf> { to: Link<T>? }` fits the same eight bytes, but
    // lowering read `Link<T>` as a link to nothing, a bare pointer whose
    // option is a 16-byte tagged one, and the store refused the slot (#2068).
    let same_shape = |a: &[FieldLayout], b: &[FieldLayout]| {
        a.len() == b.len()
            && a.iter().zip(b).all(|(x, y)| x.offset == y.offset && x.size == y.size && x.ty == y.ty)
    };
    let key = LayoutKey::instance(declared.id, args.to_vec());
    match def {
        TypeDef::Struct { .. } => {
            let mut layout = compute_struct_layout(def, args, layout_cache);
            if !overflows && !owns {
                let shared = rask_layout::compute_shared_struct_layout(def, layout_cache);
                if (shared.size, shared.align) == (layout.size, layout.align)
                    && same_shape(&shared.fields, &layout.fields)
                {
                    return;
                }
            }
            layout.name = instance_name;
            layout_cache.insert(key.clone(), (layout.size, layout.align));
            layout.key = Some(key);
            struct_layouts.push(layout);
        }
        TypeDef::Enum { .. } => {
            let mut layout = compute_enum_layout(def, args, layout_cache);
            if !overflows && !owns {
                let shared = rask_layout::compute_shared_enum_layout(def, layout_cache);
                if (shared.size, shared.align) == (layout.size, layout.align)
                    && shared.variants.len() == layout.variants.len()
                    && shared
                        .variants
                        .iter()
                        .zip(&layout.variants)
                        .all(|(x, y)| x.payload_offset == y.payload_offset && same_shape(&x.fields, &y.fields))
                {
                    return;
                }
            }
            layout.name = instance_name;
            layout_cache.insert(key.clone(), (layout.size, layout.align));
            layout.key = Some(key);
            enum_layouts.push(layout);
        }
        // As big as what it wraps at these arguments: with `type Named<T> =
        // Pair<T>`, a `Named<string>` is a `Pair<string>`, laid out before it.
        // Without an entry a field of one got a word.
        TypeDef::NominalAlias { type_params, underlying, .. } => {
            let subst: HashMap<&str, &Type> = type_params.iter().map(String::as_str).zip(args.iter()).collect();
            let wraps = rask_layout::substitute_inside(underlying, &subst);
            let size_align = rask_layout::type_size_align(&wraps, layout_cache);
            layout_cache.insert(key, size_align);
        }
        _ => {}
    }
}

/// The reached instantiations of the program's generic declarations, one per
/// declaration and arguments.
fn instance_steps(
    declared: &[Declared],
    reached: &[(TypeId, Vec<Type>)],
    type_names: &HashMap<TypeId, String>,
) -> Vec<LayoutStep> {
    // PC1 counts: a single letter in a field or payload type makes the type
    // generic whether or not `<T>` was written, and the checker's parameter
    // list says so. Gating on the explicit list meant an implicit-param struct
    // never got an instance layout at all, so a `Pair<i32, string>` kept the
    // shared one — where every parameter is a single word — and its 16-byte
    // string field was written into an 8-byte slot (#913).
    let generic: HashMap<TypeId, usize> = declared
        .iter()
        .enumerate()
        .filter(|(_, d)| {
            matches!(d.def, TypeDef::Struct { .. } | TypeDef::Enum { .. } | TypeDef::NominalAlias { .. })
                && !d.def.type_params().is_empty()
        })
        .map(|(i, d)| (d.id, i))
        .collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (base, args) in reached {
        let Some(&decl) = generic.get(base) else { continue };
        // An argument the checker never settled (an open variable) has no
        // instance to lay out.
        if args
            .iter()
            .any(|a| rask_layout::settle(a, rask_layout::Unsolved::Refuse, &rask_layout::no_params).is_none())
        {
            continue;
        }
        // The instance's name, for the backends that still find layouts by
        // it. An argument that can't be named has no settled identity yet.
        let Some(name) = generic_instance_name(&type_names[base], args, type_names) else { continue };
        if seen.insert(LayoutKey::instance(*base, args.clone())) {
            out.push(LayoutStep::Instance { decl, args: args.clone(), name });
        }
    }
    out
}

/// Every declared type and every instantiation in `instances`, ordered so
/// each comes after what its fields hold by value (Kahn's algorithm). An
/// instantiation waits on its fields with the arguments written in:
/// `One<Big>` waits on `Big`, `Group<string>` on `Tasks<string>`. A cycle
/// falls back to source order, instantiations last.
fn layout_order(
    declared: &[Declared],
    instances: Vec<LayoutStep>,
    inline_params: &HashMap<TypeId, Vec<bool>>,
    handles: &HashSet<TypeId>,
) -> Vec<LayoutStep> {
    let mut nodes: Vec<LayoutStep> = Vec::new();
    let mut by_key: HashMap<LayoutKey, usize> = HashMap::new();

    for (i, d) in declared.iter().enumerate() {
        by_key.insert(LayoutKey::of(d.id), nodes.len());
        nodes.push(LayoutStep::Decl(i));
    }
    for step in instances {
        if let LayoutStep::Instance { decl, args, .. } = &step {
            by_key.insert(LayoutKey::instance(declared[*decl].id, args.clone()), nodes.len());
        }
        nodes.push(step);
    }

    let mut deps: Vec<HashSet<usize>> = Vec::with_capacity(nodes.len());
    let mut rdeps: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    for (n, node) in nodes.iter().enumerate() {
        let mut keys = HashSet::new();
        match node {
            LayoutStep::Decl(idx) => {
                for ty in declared[*idx].def.held_types() {
                    collect_type_deps(ty, inline_params, handles, &mut keys);
                }
            }
            LayoutStep::Instance { decl, args, .. } => {
                let def = declared[*decl].def;
                let subst: HashMap<&str, &Type> =
                    def.type_params().iter().map(String::as_str).zip(args.iter()).collect();
                for ty in def.held_types() {
                    collect_type_deps(&rask_layout::substitute_inside(ty, &subst), inline_params, handles, &mut keys);
                }
            }
        }
        let mut node_deps = HashSet::new();
        for key in keys {
            if let Some(&dep) = by_key.get(&key) {
                if dep != n && node_deps.insert(dep) {
                    rdeps[dep].push(n);
                }
            }
        }
        deps.push(node_deps);
    }

    let mut queue: VecDeque<usize> = (0..nodes.len()).filter(|&n| deps[n].is_empty()).collect();
    let mut order = Vec::with_capacity(nodes.len());
    while let Some(n) = queue.pop_front() {
        order.push(n);
        for &dependent in &rdeps[n] {
            if deps[dependent].remove(&n) && deps[dependent].is_empty() {
                queue.push_back(dependent);
            }
        }
    }
    if order.len() < nodes.len() {
        let placed: HashSet<usize> = order.iter().copied().collect();
        order.extend((0..nodes.len()).filter(|n| !placed.contains(n)));
    }

    let mut slots: Vec<Option<LayoutStep>> = nodes.into_iter().map(Some).collect();
    order.into_iter().filter_map(|n| slots[n].take()).collect()
}

/// Does storing this type argument in a field make the aggregate responsible
/// for heap the shared layout wouldn't know about?
///
/// A container is a handle and a closure is a pointer to its block, so both fit
/// the shared word and both are invisible in it: the shared layout says `i64`,
/// the release walk believes it, and nobody gives the storage back. The
/// instance layout names the real type, which is what `container_free_for`
/// reads to pick `rask_vec_free` or `rask_closure_free`.
fn arg_owns_heap(ty: &Type, handles: &HashSet<TypeId>) -> bool {
    match ty {
        Type::Fn { .. } | Type::Heap(_) => true,
        Type::Named(id) | Type::Generic { base: id, .. } => handles.contains(id),
        Type::UnresolvedNamed(name) | Type::UnresolvedGeneric { name, .. } => arg_owns_storage(name),
        _ => false,
    }
}

/// How wide this type argument is *inline*, when it's the kind of argument that
/// lives inline at all.
///
/// The shared placeholder layout gives every type parameter one word. A scalar
/// fits. A `Vec`, `Map` or any other box is a pointer, so it fits too. What
/// doesn't is anything that *is* its bytes: a struct, enum, union, tuple, array,
/// or a `string` — a string is 16 bytes of header, and a generic slot that only
/// holds the pointer to them needs a reading convention of its own at every site
/// that touches it. One of those sites didn't have it, so a `string` payload in a
/// generic enum variant printed its address.
fn inline_arg_size(ty: &Type, types: &rask_check::TypeTable, cache: &LayoutCache) -> Option<u32> {
    match ty {
        Type::Named(id) => {
            matches!(types.get(*id), Some(TypeDef::Struct { .. } | TypeDef::Enum { .. } | TypeDef::Union { .. }))
                .then(|| cache.get(&LayoutKey::of(*id)).map(|(size, _)| size))
                .flatten()
        }
        // A nested instantiation is as wide as *its* layout — `One<One<Big>>` has
        // to see 24, not the 8 the shared `One` layout reports.
        Type::Generic { .. } => rask_layout::known_size_align(ty, cache).map(|(size, _)| size),
        // A `T?` or a `T or E` is its bytes too — 16 for an optional scalar, 24
        // for a result — so a generic slot that only holds a word can't take
        // one. Without this `Wrap { value: opt(3) }` was refused outright:
        // nothing emitted an instance layout, so the shared 8-byte slot was all
        // there was (#872).
        // An interface object is a data pointer and a vtable: two words.
        Type::Tuple(_)
        | Type::Array { .. }
        | Type::String
        | Type::Bytes
        | Type::Result { .. }
        | Type::InterfaceObject { .. } => Some(type_size_align(ty, cache).0),
        _ => None,
    }
}

/// Close `reached` over what each instance holds by value. `Outer<string> {
/// h: Holder<T> }` holds a `Holder<string>`, and when `Outer<string>` was
/// only named — `reflect.fields<S>()` with `S = Outer<string>` — nothing
/// else mentioned `Holder<string>`, so `h` was laid out as the shared
/// one-word `Holder` and every offset after it was wrong.
///
/// Only instances held inline: those are what the outer layout needs, and an
/// inline type can't contain itself, so the walk ends. Following boxed ones
/// too would never end on polymorphic recursion (`Nest<T>` holding
/// `Owned<Nest<Vec<T>>>`).
fn held_inline_instances(types: &rask_check::TypeTable, reached: &mut Vec<(TypeId, Vec<Type>)>) {
    fn inline(ty: &Type, out: &mut Vec<(TypeId, Vec<Type>)>) {
        match ty {
            Type::Generic { base, args } => {
                let arg_tys = type_args_of(args);
                if arg_tys.len() == args.len() {
                    out.push((*base, arg_tys));
                }
            }
            Type::Tuple(elems) => elems.iter().for_each(|e| inline(e, out)),
            Type::Array { elem, .. } => inline(elem, out),
            Type::Result { ok, err } => {
                inline(ok, out);
                inline(err, out);
            }
            _ => {}
        }
    }
    let mut seen: HashSet<(TypeId, Vec<Type>)> = reached.iter().cloned().collect();
    let mut next = 0;
    while next < reached.len() {
        let (base, args) = reached[next].clone();
        next += 1;
        let Some(def) = types.get(base) else { continue };
        let params = def.type_params();
        if params.len() != args.len() {
            continue;
        }
        let subst: HashMap<String, Type> = params.iter().cloned().zip(args).collect();
        let mut found = Vec::new();
        for held in def.held_types() {
            inline(&rask_check::substitute_type(held, &subst), &mut found);
        }
        for instance in found {
            if seen.insert(instance.clone()) {
                reached.push(instance);
            }
        }
    }
}

/// Every generic declaration's instantiation this type mentions, at any
/// depth. A compiler-provided generic (`Heap<T>`) has no declaration to lay
/// out, so only its arguments are walked.
fn collect_generic_instances(ty: &Type, out: &mut Vec<(TypeId, Vec<Type>)>) {
    use rask_types::GenericArg;
    match ty {
        Type::Generic { base, args } => {
            let arg_tys = type_args_of(args);
            if arg_tys.len() == args.len() {
                out.push((*base, arg_tys));
            }
            for arg in args {
                if let GenericArg::Type(inner) = arg {
                    collect_generic_instances(inner, out);
                }
            }
        }
        Type::UnresolvedGeneric { args, .. } => {
            for arg in args {
                if let GenericArg::Type(inner) = arg {
                    collect_generic_instances(inner, out);
                }
            }
        }
        Type::Heap(inner) => collect_generic_instances(inner, out),
        Type::Tuple(elems) | Type::Union(elems) => {
            for elem in elems {
                collect_generic_instances(elem, out);
            }
        }
        Type::RawPtr(inner) => collect_generic_instances(inner, out),
        Type::ArrayView(inner) => collect_generic_instances(inner, out),
        Type::Array { elem, .. } => collect_generic_instances(elem, out),
        Type::Result { ok, err } => {
            collect_generic_instances(ok, out);
            collect_generic_instances(err, out);
        }
        _ => {}
    }
}

/// Where reachability starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Roots {
    /// The entry point (`main`, or the function marked `@entry`). A program
    /// with none is an error: there is nothing to run.
    Main,
    /// The functions a test, bench or claim runner calls. The runner is the
    /// entry and codegen builds it, so the program's own `main` is no root:
    /// it's an ordinary function, there only if something calls it.
    Runner,
    /// `main` if there is one, else every non-generic top-level function.
    ///
    /// For analysis only. A file of `test` blocks has no `main`, and
    /// `rask check` still has to answer whether its comptime consts fold, so
    /// layouts and call targets have to exist for whatever the file defines.
    /// The result is not a program you can run: nothing in it says which
    /// function starts.
    Analysis,
    /// `main` if there is one, and every non-generic top-level function as
    /// well, and every generic one at its own type parameters. For checking
    /// ownership on MIR: a function nothing calls is still the programmer's
    /// code, and its moves are still checked.
    Every,
    /// The module consts, the conversions of the literals types build, and
    /// the runner entries a `comptime` statement or test becomes: what a
    /// program run while compiling computes. No `main`.
    Comptime,
}

/// Monomorphize a type-checked program.
///
/// Reachability drives instantiation (tree-shaking): only functions reachable
/// from the roots get instantiated.
///
/// 1. Build function lookup table from declarations
/// 2. BFS from the roots: discover calls → instantiate on demand → walk instantiated body
/// 3. Compute layouts for all referenced structs/enums
///
/// `package_modules` names the imported external packages, so reachability
/// finds `pkg.func()` calls.
pub fn monomorphize(
    program: &TypedProgram,
    decls: &[Decl],
    package_modules: std::collections::HashSet<String>,
    roots: Roots,
) -> Result<MonoProgram, MonomorphizeError> {
    let mut mono = Monomorphizer::with_typed_program(decls, program);
    mono.set_package_modules(package_modules);
    mono.set_interface_coercions(&program.interface_coercions);

    if roots == Roots::Comptime {
        mono.add_module_const_roots();
        mono.add_literal_conversion_roots();
        mono.add_runner_entries();
    } else {
        let has_main = roots != Roots::Runner && mono.add_entry(program.entry);
        match roots {
            Roots::Main if !has_main => return Err(MonomorphizeError::NoEntryPoint),
            Roots::Analysis if !has_main => mono.add_all_plain_fn_roots(),
            Roots::Every => {
                mono.add_all_plain_fn_roots();
                mono.add_stand_ins();
            }
            _ => {}
        }
        mono.add_module_const_roots();
        mono.add_exported_roots();
        mono.add_runner_entries();
    }

    mono.run();
    if let Some(chain) = mono.too_deep.take() {
        return Err(MonomorphizeError::InstantiationTooDeep { chain });
    }
    if let Some(unrendered) = mono.unrendered.take() {
        return Err(MonomorphizeError::NotDisplayableInInstance(unrendered));
    }

    let type_names: HashMap<rask_types::TypeId, String> = program.types.type_name_map();

    // Every instantiation the program mentions: in an expression's type, as a
    // call's type argument, or as a field of a concrete type. A generic body's
    // expression types count at each of its instances.
    //
    // A call's type arguments count whether or not anything is built from
    // them: `reflect.fields<Holder<string>>()` calls a native stub, so no
    // instance of a generic function carries `Holder<string>`, and the field
    // facts were read off the shared layout, where `t: T` is one word (#968).
    //
    // A stand-in (`Roots::Every`) is a generic body at its own parameters, so
    // its `Inl<Item>` names no instance: `Item` is the parameter, not a type.
    // Laid out anyway, it sized `Item` as an unknown name and warned
    // "unknown type 'Item' in layout" — silent only for a one-letter name,
    // which layout guesses is a parameter (#1813). A stand-in still counts
    // for what it names concretely, like a `Inl<u8>` built inside it.
    let mut stand_in_types: Vec<(Type, Vec<&str>)> = Vec::new();
    for f in mono.results.iter().filter(|f| f.stand_in) {
        let params: Vec<&str> = f.type_args.iter().map(|b| b.param.as_str()).collect();
        let inst = Instance::new(&f.type_args, &f.projections, program);
        for id in reachability::body_nodes(&f.body) {
            let call_args = inst.call_type_args(id).unwrap_or_default().into_iter().map(|b| b.ty);
            for ty in inst.node_type(id).into_iter().chain(call_args) {
                stand_in_types.push((ty, params.clone()));
            }
        }
    }
    let instance_node_types: Vec<Type> = mono
        .results
        .iter()
        .filter(|f| !f.type_args.is_empty() && !f.stand_in)
        .flat_map(|f| {
            let inst = Instance::new(&f.type_args, &f.projections, program);
            reachability::body_nodes(&f.body).into_iter().flat_map(move |id| {
                let call_args = inst.call_type_args(id).unwrap_or_default().into_iter().map(|b| b.ty);
                inst.node_type(id).into_iter().chain(call_args)
            })
        })
        .collect();
    // A concrete function's expression types as the checker recorded them.
    // A generic body's raw types name its own parameters (`Holder<Output>`
    // inside `Holder`), so it counts only at its instances, above.
    let concrete_node_types: Vec<&Type> = mono
        .results
        .iter()
        .filter(|f| f.type_args.is_empty())
        .flat_map(|f| reachability::body_nodes(&f.body))
        .flat_map(|id| {
            let call_args = program.call_type_args.get(&id).into_iter().flatten().map(|b| &b.ty);
            program.node_types.get(&id).into_iter().chain(call_args)
        })
        .collect();
    let mut reached: Vec<(TypeId, Vec<Type>)> = Vec::new();
    for ty in concrete_node_types
        .into_iter()
        .chain(instance_node_types.iter())
        // A type argument is an instantiation even when nothing builds one.
        // `reflect.fields<Box2<string>>()` names the type and never constructs
        // it, so it appeared in no expression's type — and the layout that
        // would have said `value` is sixteen bytes was never emitted.
        // Reflection then read the shared layout and reported a `string` field
        // as an eight-byte `i64` (#968).
        .chain(mono.results.iter().filter(|f| !f.stand_in).flat_map(|f| f.type_args.iter().map(|b| &b.ty)))
    {
        collect_generic_instances(ty, &mut reached);
    }
    for (ty, params) in &stand_in_types {
        let mut found = Vec::new();
        collect_generic_instances(ty, &mut found);
        let concrete = |a: &Type| rask_layout::settle(a, rask_layout::Unsolved::Refuse, &|n| params.contains(&n)).is_some();
        reached.extend(found.into_iter().filter(|(_, args)| args.iter().all(concrete)));
    }
    for d in declared_types(decls, &program.types) {
        if matches!(d.def, TypeDef::Struct { .. } | TypeDef::Enum { .. } | TypeDef::Union { .. })
            && d.def.type_params().is_empty()
        {
            for ty in d.def.held_types() {
                collect_generic_instances(ty, &mut reached);
            }
        }
    }
    reached.extend(mono.decoded_instances.iter().cloned());
    held_inline_instances(&program.types, &mut reached);

    // Declared and instance layouts in one dependency order, the declared ones
    // shared with the interpreter so both backends read one set of offsets
    // (#1104).
    let (struct_layouts, enum_layouts, layout_cache) = compute_layouts(
        decls,
        &program.types,
        Some(&Instantiations { reached, type_names: &type_names }),
        // What runs while compiling runs on the compiler's machine.
        if roots == Roots::Comptime { rask_ast::Target::host() } else { program.types.target() },
    );

    if let Some(err) = refused_instance_value(&mono.results, program, &layout_cache, &struct_layouts, &enum_layouts) {
        return Err(err);
    }

    let unreached_consts = mono.unreached_consts();
    mono.symbols.instances = mono
        .results
        .iter()
        .filter(|f| !f.runs_in_runtime())
        .map(|f| (f.name.clone(), f.id))
        .collect();
    let ids_given = mono.ids_given();
    Ok(MonoProgram {
        ids_given,
        functions: mono.results,
        struct_layouts,
        enum_layouts,
        type_names: program.types.type_name_map(),
        handle_releases: drop_names::handle_releases(&program.types),
        map_key_fns: mono.map_key_fns,
        decode_defaults: mono.decode_defaults,
        claim_generators: mono.claim_generators,
        custom_decodes: mono.custom_decodes,
        custom_encodes: mono.custom_encodes,
        own_debugs: mono.own_debugs,
        elem_clones: mono.elem_clones,
        vtables: mono.vtables,
        written_slots: mono.written_slots,
        symbols: mono.symbols,
        roots: mono.roots,
        entry: mono.entry,
        entries: mono.entries,
        unreached_consts,
    })
}

#[derive(Debug)]
pub enum MonomorphizeError {
    NoEntryPoint,
    UnresolvedGeneric {
        function_name: String,
        type_param: String,
    },
    LayoutError {
        type_name: String,
        reason: String,
    },
    /// ctrl.comptime/CT68: each generic instance demanded a deeper one, past
    /// `rask_types::INSTANTIATION_LIMIT`. The chain, outermost first.
    InstantiationTooDeep {
        chain: Vec<String>,
    },
    /// An instance makes a value over `MAX_VALUE_SIZE` (E0980). The checker
    /// sizes every type it can; `[0u8; N]` and `(T, T)` only have a size once
    /// an instance fills `N` or `T` in.
    ValueTooLarge {
        ty: Type,
        bytes: u64,
        span: rask_ast::Span,
    },
    /// An instance gives a `Lanes<T, N>` a count type.simd/T3 refuses
    /// (E1005): `splat<f32, 3>`. Like the size, only the instance knows it.
    LaneCountInvalid {
        ty: Type,
        lanes: usize,
        span: rask_ast::Span,
    },
    /// An instance gives `Lanes<T, N>` a lane type type.simd/T2 refuses
    /// (E1007): `splat<i128, 4>`, or a program's own `Numeric` struct.
    LaneTypeInvalid {
        ty: Type,
        elem: Type,
        span: rask_ast::Span,
    },
    /// An instance renders a value no block renders (E0826): `show<T>`
    /// writes `{p}` with `p: Pair<T>`, only `extend Pair<string>` has a
    /// `to_string`, and the call makes `show<i64>` (#2567).
    NotDisplayableInInstance(Unrendered),
}

/// A value an instance renders that nothing renders at its types.
#[derive(Debug, Clone)]
pub struct Unrendered {
    /// The receiver at the instance's types, as messages spell it.
    pub ty: String,
    /// The render in the generic body.
    pub at: rask_ast::Span,
    /// The instances from the outer call down to the one that renders
    /// (`show<i64>`), as a person reads them.
    pub chain: Vec<String>,
    /// The call outside every instance that started the chain.
    pub call: Option<rask_ast::Span>,
}

/// The first value a generic instance makes that can't be one: too large, or
/// a vector with a lane count or lane type no vector has. A type instance counts too:
/// `Buf<3>` holding a `Lanes<f32, N>` makes an `f32x3` though no function
/// body names one, so it is refused where a body first uses the instance.
fn refused_instance_value(
    functions: &[MonoFunction],
    program: &TypedProgram,
    cache: &rask_layout::LayoutCache,
    struct_layouts: &[StructLayout],
    enum_layouts: &[EnumLayout],
) -> Option<MonomorphizeError> {
    let instance_fields = struct_layouts
        .iter()
        .map(|l| (&l.key, l.fields.iter().collect::<Vec<_>>()))
        .chain(enum_layouts.iter().map(|l| (&l.key, l.variants.iter().flat_map(|v| &v.fields).collect())));
    let bad_instances: Vec<(Type, BadVector)> = instance_fields
        .filter_map(|(key, fields)| {
            let key = key.as_ref().filter(|k| !k.args.is_empty())?;
            fields.iter().find_map(|f| bad_vector(&f.ty)).map(|bad| (key.ty(), bad))
        })
        .collect();
    let mut in_stdlib = None;
    for f in functions {
        // A stand-in binds a `comptime N` to a length of its own choosing, so
        // its vectors and sizes are nothing a program asked for.
        if f.stand_in {
            continue;
        }
        let inst = Instance::new(&f.type_args, &f.projections, program);
        for (id, span) in reachability::body_nodes_with_spans(&f.body) {
            let Some(ty) = inst.node_type(id) else { continue };
            let bad = bad_vector(&ty).or_else(|| {
                bad_instances.iter().find(|(inst, _)| ty.contains(&|t| t == inst)).map(|(_, bad)| bad.clone())
            });
            if let Some(bad) = bad {
                let err = match bad {
                    BadVector::Lanes(ty, lanes) => MonomorphizeError::LaneCountInvalid { ty, lanes, span },
                    BadVector::Elem(ty, elem) => MonomorphizeError::LaneTypeInvalid { ty, elem, span },
                };
                // Pointed at the program's own code when it has the value
                // too: `splat<f32, 3>` makes it in the stdlib's body first.
                if !is_stdlib_span(span) {
                    return Some(err);
                }
                in_stdlib.get_or_insert(err);
            }
            if f.type_args.is_empty() {
                continue;
            }
            let Some((size, _)) = rask_layout::known_size_align(&ty, cache) else { continue };
            if size > rask_layout::MAX_VALUE_SIZE {
                return Some(MonomorphizeError::ValueTooLarge { ty, bytes: u64::from(size), span });
            }
        }
    }
    in_stdlib
}

/// A vector type.simd refuses: a lane count T3 doesn't allow, or a lane type
/// outside T2's list. `T: Numeric` admits more than T2 does, so a generic
/// lane type is checked where an instance fills it in.
#[derive(Clone)]
enum BadVector {
    Lanes(Type, usize),
    Elem(Type, Type),
}

/// The first vector in `ty` that can't be one.
fn bad_vector(ty: &Type) -> Option<BadVector> {
    let bad = std::cell::RefCell::new(None);
    ty.contains(&|t| match t {
        Type::SimdVector { lanes: rask_types::ArrayLen::Known(n), .. } if !rask_ast::primitives::is_simd_lane_count(*n) => {
            *bad.borrow_mut() = Some(BadVector::Lanes(t.clone(), *n));
            true
        }
        // A stand-in body (`MonoFunction::stand_in`) keeps its type
        // parameters; only an instance's lane type is known.
        Type::SimdVector { elem, .. } if !elem.is_simd_lane() && !matches!(**elem, Type::UnresolvedNamed(_)) => {
            *bad.borrow_mut() = Some(BadVector::Elem(t.clone(), (**elem).clone()));
            true
        }
        _ => false,
    });
    bad.into_inner()
}

impl std::fmt::Display for MonomorphizeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoEntryPoint => write!(f, "no `main` function to compile from"),
            Self::UnresolvedGeneric { function_name, type_param } => write!(
                f,
                "`{}` needs a concrete type for `{}`, but the call site never fixed one",
                function_name, type_param,
            ),
            Self::LayoutError { type_name, reason } => {
                write!(f, "cannot lay out `{}` in memory: {}", type_name, reason)
            }
            Self::InstantiationTooDeep { chain } => {
                let first = chain.first().map(String::as_str).unwrap_or("?");
                match chain.get(1) {
                    Some(second) => write!(
                        f,
                        "`{}` needs `{}`, and every copy needs a bigger one: instantiation never ends ({} levels and counting)",
                        first,
                        second,
                        chain.len()
                    ),
                    None => write!(f, "instantiating `{}` never ends", first),
                }
            }
            Self::ValueTooLarge { ty, bytes, .. } => {
                write!(f, "`{}` is too large for a value ({} bytes)", ty, bytes)
            }
            Self::LaneCountInvalid { ty, lanes, .. } => {
                write!(f, "`{}` has {} lanes, which no vector can have", ty, lanes)
            }
            Self::LaneTypeInvalid { elem, .. } => write!(f, "`{}` can't be a SIMD lane", elem),
            Self::NotDisplayableInInstance(u) => write!(f, "`{}` does not implement `Displayable`", u.ty),
        }
    }
}

// ─── Tests ──────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use rask_ast::decl::{
        Decl, DeclKind, EnumDecl, Field, FieldVisibility, FnDecl, ImplDecl, Param, StructDecl, Variant,
    };
    use rask_ast::expr::{ArgMode, CallArg, Expr, ExprKind};
    use rask_ast::stmt::{Stmt, StmtKind};
    use rask_ast::{NodeId, Span};

    fn sp() -> Span {
        Span::new(0, 0)
    }

    fn ident_expr(name: &str) -> Expr {
        Expr {
            id: NodeId(101),
            kind: ExprKind::Ident(name.to_string()),
            span: sp(),
        }
    }

    fn call_expr(func_name: &str, args: Vec<Expr>) -> Expr {
        Expr {
            id: NodeId(102),
            kind: ExprKind::Call {
                func: Box::new(ident_expr(func_name)),
                args: args.into_iter().map(|expr| CallArg { name: None, mode: ArgMode::Default, expr, name_span: rask_ast::Span::new(0, 0) }).collect(),
            },
            span: sp(),
        }
    }

    fn return_stmt(val: Option<Expr>) -> Stmt {
        Stmt {
            id: NodeId(200),
            kind: StmtKind::Return(val),
            span: sp(),
        }
    }

    fn expr_stmt(e: Expr) -> Stmt {
        Stmt {
            id: NodeId(201),
            kind: StmtKind::Expr(e),
            span: sp(),
        }
    }

    /// Each function its own id, so `by_decl` can tell them apart.
    fn make_fn(name: &str, params: Vec<(&str, &str)>, ret_ty: Option<&str>, body: Vec<Stmt>) -> Decl {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
        let id = NodeId(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        Decl {
            id,
            kind: DeclKind::Fn(FnDecl {
                id,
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
                ret_ty: ret_ty.map(|s| rask_parser::parse_type(s).unwrap()),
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

    fn fn_id(decls: &[Decl], name: &str) -> Option<NodeId> {
        decls.iter().find_map(|d| match &d.kind {
            DeclKind::Fn(f) if f.name == name => Some(f.id),
            _ => None,
        })
    }

    /// The checker's answer for `decls`, with `main` as the entry.
    fn typed_with_main(decls: &[Decl]) -> TypedProgram {
        TypedProgram { entry: fn_id(decls, "main"), ..dummy_typed_program() }
    }

    fn dummy_typed_program() -> TypedProgram {
        TypedProgram {
            stdlib_reach: rask_stdlib::Reach::everything(),
            moving_reads: std::collections::HashSet::new(),
            taking_matches: std::collections::HashSet::new(),
            decl_symbols: HashMap::new(),
            moved_captures: std::collections::HashMap::new(),
            symbols: rask_resolve::SymbolTable::new(),
            mutate_self_fns: std::collections::HashSet::new(),
            take_self_fns: std::collections::HashSet::new(),
            fn_sigs: HashMap::new(),
            const_types: HashMap::new(),
            extern_sigs: HashMap::new(),
            c_fn_pointers: std::collections::HashSet::new(),
            heap_payload_reads: std::collections::HashSet::new(),
            heap_slot_boxes: std::collections::HashSet::new(),
            blanked_comptime_ifs: std::collections::HashSet::new(),
            c_contexts: std::collections::HashMap::new(),
            c_macro_calls: std::collections::HashMap::new(),
            c_macro_bodies: std::collections::HashMap::new(),
            resolutions: std::collections::HashMap::new(),
            body_locals: std::collections::HashMap::new(),
            pattern_bindings: std::collections::HashMap::new(),
            statement_symbols: std::collections::HashMap::new(),
            types: rask_check::TypeTable::new(rask_ast::Target::LP64),
            node_types: std::collections::HashMap::new(),
            call_type_args: std::collections::HashMap::new(),
            call_targets: std::collections::HashMap::new(),
            interface_calls: std::collections::HashMap::new(),
            module_function_values: std::collections::HashMap::new(),
            operator_targets: std::collections::HashMap::new(),
            lanewise_calls: std::collections::HashSet::new(),
            literal_conversions: std::collections::HashMap::new(),
            conformance_calls: std::collections::HashMap::new(),
            interface_coercions: std::collections::HashMap::new(),
            interface_casts: std::collections::HashMap::new(),
            erased_try_errors: HashMap::new(),
            catch_block_errors: HashMap::new(),
            arm_widenings: std::collections::HashMap::new(),
            link_symbols: std::collections::HashMap::new(),
            gradual: Default::default(),
            lock_withs: std::collections::HashSet::new(),
            waiting_for_a_call: std::collections::HashSet::new(),
            comptime_params: std::collections::HashSet::new(),
            entry: None,
            conformance_disambiguation: std::collections::HashMap::new(),
            conformance_interfaces: std::collections::HashMap::new(),
            error_wraps: std::collections::HashMap::new(),
            pattern_targets: std::collections::HashMap::new(),
            fallback_keeps_shape: std::collections::HashSet::new(),
            item_terminals: Default::default(),
            err_returns: std::collections::HashSet::new(),
            generic_shared_takes: HashMap::new(),
            escaping_closures: std::collections::HashSet::new(),
            closure_captures: std::collections::HashMap::new(),
            lent_captures: std::collections::HashMap::new(),
            field_reuses: std::collections::HashSet::new(),
            quiet_loops: std::collections::HashSet::new(),
            ensure_cancels: std::collections::HashMap::new(),
            ensure_subjects: std::collections::HashMap::new(),
            task_bound_closures: std::collections::HashSet::new(),
            generic_closure_captures: std::collections::HashMap::new(),
            try_chain_placement: std::collections::HashMap::new(),
            else_binding_types: std::collections::HashMap::new(),
            unsafe_ops: Vec::new(),
            span_types: std::collections::HashMap::new(),
            type_test_patterns: std::collections::HashMap::new(),
            struct_shorthand_patterns: std::collections::HashSet::new(),
            arg_places: std::collections::HashMap::new(),
            call_modes: std::collections::HashMap::new(),
            arg_hoists: std::collections::HashMap::new(),
            inferred_fn_ret: std::collections::HashMap::new(),
            inferred_fn_params: std::collections::HashMap::new(),
            derived_decls: Vec::new(),
            derived_ids: Default::default(),
            template_copies: HashMap::new(),
            wrapper_calls: std::collections::HashMap::new(),
            copied_clones: std::collections::HashSet::new(),
            copied_reads: std::collections::HashSet::new(),
            sequence_coercions: std::collections::HashMap::new(),
            heap_index_derefs: std::collections::HashMap::new(),
            reads_as: Default::default(),
            filed_methods: Default::default(),
            wrapper_fns: Vec::new(),
            derived_generic_methods: std::collections::HashSet::new(),
        }
    }

    // ── Monomorphize entry point ────────────────────────────────

    #[test]
    fn no_main_returns_error() {
        let decls = vec![make_fn("helper", vec![], None, vec![return_stmt(None)])];
        let tp = dummy_typed_program();
        let result = monomorphize(&tp, &decls, Default::default(), Roots::Main);
        assert!(matches!(result, Err(MonomorphizeError::NoEntryPoint)));
    }

    #[test]
    fn main_only() {
        let decls = vec![make_fn(
            "main",
            vec![],
            None,
            vec![return_stmt(None)],
        )];
        let tp = typed_with_main(&decls);
        let result = monomorphize(&tp, &decls, Default::default(), Roots::Main).unwrap();
        assert_eq!(result.functions.len(), 1);
        assert_eq!(result.functions[0].name, "main");
    }

    #[test]
    fn unreachable_function_excluded() {
        let decls = vec![
            make_fn("main", vec![], None, vec![return_stmt(None)]),
            make_fn("dead_code", vec![], None, vec![return_stmt(None)]),
        ];
        let tp = typed_with_main(&decls);
        let result = monomorphize(&tp, &decls, Default::default(), Roots::Main).unwrap();
        assert_eq!(result.functions.len(), 1);
        assert_eq!(result.functions[0].name, "main");
    }

    #[test]
    fn recursive_function_terminates() {
        // main calls itself (cycle)
        let decls = vec![make_fn(
            "main",
            vec![],
            None,
            vec![expr_stmt(call_expr("main", vec![])), return_stmt(None)],
        )];
        let tp = typed_with_main(&decls);
        let result = monomorphize(&tp, &decls, Default::default(), Roots::Main).unwrap();
        assert_eq!(result.functions.len(), 1);
    }

    // ── Reachability walker ─────────────────────────────────────

    // ── Method reachability ─────────────────────────────────────

    fn method_call_expr(object: Expr, method: &str, args: Vec<Expr>) -> Expr {
        Expr {
            id: NodeId(300),
            kind: ExprKind::MethodCall {
                object: Box::new(object),
                method: method.to_string(),
                type_args: None,
                args: args.into_iter().map(|expr| CallArg { name: None, mode: ArgMode::Default, expr, name_span: rask_ast::Span::new(0, 0) }).collect(), method_span: rask_ast::Span::new(0, 0)
            },
            span: sp(),
        }
    }

    fn make_method(name: &str, params: Vec<(&str, &str)>, ret_ty: Option<&str>, body: Vec<Stmt>) -> FnDecl {
        FnDecl {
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
            ret_ty: ret_ty.map(|s| rask_parser::parse_type(s).unwrap()),
            body,
            is_pub: false,
            is_private: false,
            is_comptime: false,
            is_unsafe: false,
            abi: None,
            attrs: vec![],
            doc: None,
            span: sp(),
            decl_start: 0, header: None,
        }
    }

    #[test]
    fn method_call_on_type_enqueues_static_method() {
        // main calls Point.new() — static method on struct
        let decls = vec![
            make_fn(
                "main",
                vec![],
                None,
                vec![
                    expr_stmt(method_call_expr(ident_expr("Point"), "new", vec![])),
                    return_stmt(None),
                ],
            ),
            Decl {
                id: NodeId(0),
                kind: DeclKind::Struct(StructDecl {
                    name: "Point".to_string(),
                    type_params: vec![],
                    fields: vec![
                        Field { name: "x".to_string(), name_span: sp(), ty: rask_parser::parse_type("i32").unwrap(), ty_span: sp(), visibility: FieldVisibility::Package, attrs: vec![], default: None, doc: None },
                        Field { name: "y".to_string(), name_span: sp(), ty: rask_parser::parse_type("i32").unwrap(), ty_span: sp(), visibility: FieldVisibility::Package, attrs: vec![], default: None, doc: None },
                    ],
                    methods: vec![
                        make_method("new", vec![], Some("Point"), vec![return_stmt(None)]),
                    ],
                    is_pub: false,
                    attrs: vec![],
                    doc: None, name_span: rask_ast::Span::new(0, 0)
                }),
                span: sp(),
            },
        ];

        let empty_type_args = std::collections::HashMap::new();
        let mut mono = Monomorphizer::new(&decls, &empty_type_args, &HashMap::new(), &HashMap::new());
        mono.add_entry(fn_id(&decls, "main"));
        mono.run();

        let names: Vec<&str> = mono.results.iter().map(|f| f.name.as_str()).collect();
        assert!(names.contains(&"main"));
        assert!(names.contains(&"Point_new"), "static method should be reachable: {:?}", names);
    }

    #[test]
    fn method_in_impl_block_reachable() {
        // main calls Counter.increment() via extend block
        let decls = vec![
            make_fn(
                "main",
                vec![],
                None,
                vec![
                    expr_stmt(method_call_expr(ident_expr("Counter"), "increment", vec![])),
                    return_stmt(None),
                ],
            ),
            Decl {
                id: NodeId(0),
                kind: DeclKind::Impl(ImplDecl {
                    interface: None,
                    target_ty: rask_parser::parse_type("Counter").unwrap(),
                    methods: vec![
                        make_method("increment", vec![("self", "Counter")], None, vec![return_stmt(None)]),
                    ],
                    doc: None,
                    is_unsafe: false,
                    is_pub: false,
                    where_bounds: vec![],
                    assoc_bindings: Vec::new(),
                    header_params: None,
                }),
                span: sp(),
            },
        ];

        let empty_type_args = std::collections::HashMap::new();
        let mut mono = Monomorphizer::new(&decls, &empty_type_args, &HashMap::new(), &HashMap::new());
        mono.add_entry(fn_id(&decls, "main"));
        mono.run();

        let names: Vec<&str> = mono.results.iter().map(|f| f.name.as_str()).collect();
        assert!(names.contains(&"Counter_increment"), "impl method should be reachable: {:?}", names);
    }

    #[test]
    fn unreachable_method_excluded() {
        // main doesn't call any methods — dead_method should be excluded
        let decls = vec![
            make_fn("main", vec![], None, vec![return_stmt(None)]),
            Decl {
                id: NodeId(0),
                kind: DeclKind::Struct(StructDecl {
                    name: "Widget".to_string(),
                    type_params: vec![],
                    fields: vec![],
                    methods: vec![
                        make_method("dead_method", vec![], None, vec![return_stmt(None)]),
                    ],
                    is_pub: false,
                    attrs: vec![],
                    doc: None, name_span: rask_ast::Span::new(0, 0)
                }),
                span: sp(),
            },
        ];

        let empty_type_args = std::collections::HashMap::new();
        let mut mono = Monomorphizer::new(&decls, &empty_type_args, &HashMap::new(), &HashMap::new());
        mono.add_entry(fn_id(&decls, "main"));
        mono.run();

        assert_eq!(mono.results.len(), 1);
        assert_eq!(mono.results[0].name, "main");
    }

    #[test]
    fn enum_method_reachable() {
        // main calls Color.default()
        let decls = vec![
            make_fn(
                "main",
                vec![],
                None,
                vec![
                    expr_stmt(method_call_expr(ident_expr("Color"), "default", vec![])),
                    return_stmt(None),
                ],
            ),
            Decl {
                id: NodeId(0),
                kind: DeclKind::Enum(EnumDecl {
                    name: "Color".to_string(),
                    type_params: vec![],
                    variants: vec![
                        Variant { name: "Red".to_string(), name_span: rask_ast::Span::new(0, 0), fields: vec![], attrs: vec![], discriminant: None },
                        Variant { name: "Blue".to_string(), name_span: rask_ast::Span::new(0, 0), fields: vec![], attrs: vec![], discriminant: None },
                    ],
                    methods: vec![
                        make_method("default", vec![], Some("Color"), vec![return_stmt(None)]),
                    ],
                    is_pub: false,
                    attrs: vec![],
                    doc: None,
                    backing_type: None, name_span: rask_ast::Span::new(0, 0)
                }),
                span: sp(),
            },
        ];

        let empty_type_args = std::collections::HashMap::new();
        let mut mono = Monomorphizer::new(&decls, &empty_type_args, &HashMap::new(), &HashMap::new());
        mono.add_entry(fn_id(&decls, "main"));
        mono.run();

        let names: Vec<&str> = mono.results.iter().map(|f| f.name.as_str()).collect();
        assert!(names.contains(&"Color_default"), "enum method should be reachable: {:?}", names);
    }
}
