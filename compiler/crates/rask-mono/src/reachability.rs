// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Monomorphization driver - reachability-driven instantiation.
//!
//! Walks the call graph from main(), instantiating generic functions on demand.
//! This is the core loop per spec rules M1-M4:
//!   M1: Walk reachable code from main()
//!   M2: Instantiate each unique (function_id, [type_args])
//!   M3: Compute layouts (done after this pass)
//!   M4: Transitive - new instantiations may discover more calls

use crate::MonoFunction;
use rask_ast::{
    decl::{Decl, DeclKind, FnDecl},
    expr::{Expr, ExprKind},
    stmt::{Stmt, StmtKind},
};
use rask_ast::NodeId;
use rask_ast::ty::TypeExpr;
use rask_types::{Type, TypeBinding, TypeDef, TypeId};
use rask_check::{Callee, TypedProgram};
use std::collections::{HashMap, HashSet, VecDeque};

/// Monomorphization work item
struct WorkItem {
    id: crate::FuncId,
    name: String,
    /// Every type parameter this copy fixes, named. Owner's first, then the
    /// method's own — the order the symbol name is built from.
    type_args: Vec<TypeBinding>,
    /// How many generic instantiations in a row demanded this one (CT68).
    depth: usize,
    /// A copy at the declaration's own type parameters, for checking only
    /// (`add_stand_ins`).
    stand_in: bool,
}

use rask_types::INSTANTIATION_LIMIT;

/// Generate a mangled name for a generic function instantiation.
/// e.g., ("render_children", [Inline]) → "render_children$Inline"
///
/// Bindings carry the checker's types, ids and all; this is the one place they
/// become names, because a symbol is text (#1393).
pub fn mangle_name(base: &str, type_args: &[TypeBinding], types: Option<&rask_check::TypeTable>) -> String {
    if type_args.is_empty() {
        return base.to_string();
    }
    let args_str: Vec<String> = type_args
        .iter()
        .map(|b| {
            let named = types
                .and_then(|t| Monomorphizer::nameable_type(&b.ty, t))
                .unwrap_or_else(|| b.ty.clone());
            symbol_spelling(&named)
        })
        .collect();
    format!("{}${}", base, args_str.join("_"))
}

/// One type argument as it appears inside a symbol name.
///
/// A written instantiation flattens: `Wrap<i64>` becomes `Wrap$i64`,
/// `Pair<i64, Big>` becomes `Pair$i64$Big`, so a symbol name never holds a
/// `<` (#871).
///
/// `?` and ` or ` get names of their own rather than being dropped: `i64?` and
/// `i64` are different instantiations of the same method and can't share a
/// symbol (#872).
fn symbol_spelling(ty: &Type) -> String {
    let spelled = format!("{}", ty);
    if spelled.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return spelled;
    }
    spelled
        .replace(" or ", "$or$")
        .replace('?', "$opt")
        .replace(", ", "$")
        .replace('<', "$")
        .replace('>', "")
        .replace(' ', "_")
}

/// Drives monomorphization: reachability first, instantiation on demand.
pub struct Monomorphizer<'a> {
    /// Lookup table: function name → original declaration
    fn_table: HashMap<String, &'a Decl>,
    /// Methods extracted from struct/enum/impl declarations.
    /// Keyed by qualified name: "Type_method".
    method_table: HashMap<String, Method<'a>>,
    /// Every function's symbol by its declaration, and what a method call
    /// runs (`crate::Symbols`).
    pub symbols: crate::Symbols,
    bound_symbols: HashMap<NodeId, String>,
    /// Resolved type args per call site (from typechecker)
    call_type_args: &'a HashMap<NodeId, Vec<TypeBinding>>,
    /// Type checker output, when monomorphizing a real program. The standalone
    /// reachability tests build a Monomorphizer without it and keep the
    /// conservative bare-name behaviour.
    typed: Option<&'a TypedProgram>,
    /// External package module names — `pkg.func()` enqueues `func`, not `pkg_func`
    package_modules: std::collections::HashSet<String>,
    /// Each instance queued so far and the id it was given, keyed by the
    /// symbol it is emitted under. Two spellings of one type (`Version` by id
    /// and by name) are one instance.
    seen: HashMap<String, crate::FuncId>,
    /// BFS work queue
    queue: VecDeque<WorkItem>,
    /// The item whose body is being walked: its symbol and chain depth, so
    /// what it enqueues knows who demanded it.
    current: Option<(String, usize)>,
    /// Which instantiation demanded each generic one, by symbol, for the
    /// chain CT68 prints.
    demanded_by: HashMap<String, String>,
    /// Each generic instance as a person reads it (`nest<Vec<i32>>`), by
    /// symbol, for the message.
    shown: HashMap<String, String>,
    /// Set when a chain passed `INSTANTIATION_LIMIT`: the generic instances
    /// in it as a person reads them, outermost first. Reachability stops
    /// there.
    pub too_deep: Option<Vec<String>>,
    /// The generic types an encode or decode walk is inside, outermost
    /// first. `type Gx<T> = Vec<Gx<Vec<T>>>` reaches a bigger `Gx` at every
    /// level, so the walk is a CT68 chain like any other (`codec_enter`).
    codec_path: Vec<Type>,
    /// The innermost expression being visited: its span, and the nodes
    /// whose recorded types say what it queues (`Site`).
    site: Option<Site>,
    /// For each generic instance, by symbol, the expression the chain
    /// demanding it starts at: `show(Pair(a: 3))` in `main` for `show<i64>`,
    /// and for each instance `show<i64>` needs at `show`'s own `T`. A mistake
    /// only the instance makes is the caller's (type.generics/G1b). An
    /// instance a generic body asks for at the same types whatever its `T`
    /// (`show(Pair(a: 3i64))` inside `outer<T>`) starts a chain of its own,
    /// at that call: no caller of `outer` chose those types.
    entered_at: HashMap<String, rask_ast::Span>,
    /// The first value an instance renders that no block renders (#2567).
    pub unrendered: Option<crate::Unrendered>,
    /// Resulting instantiated functions
    pub results: Vec<MonoFunction>,
    /// The functions something outside the program's own calls runs: the
    /// entry, test runners, C exports, the error message main prints. Nothing
    /// in a body names them, so they are where liveness starts.
    pub roots: Vec<crate::FuncId>,
    /// The program's entry point (`ResolvedProgram::entry`), when built.
    pub entry: Option<crate::FuncId>,
    /// The functions a test, bench or claim runner calls, by symbol.
    pub entries: HashMap<String, crate::FuncId>,
    /// The stdlib's private consts by declaration, with their initializers:
    /// run only when reachable code reads one (#1622).
    stdlib_consts: HashMap<NodeId, Expr>,
    /// Those a reachable body has read.
    reached_consts: HashSet<NodeId>,
    /// The key `hash`/`eq` each map-building call needs (`note_map_key_fns`).
    pub map_key_fns: HashMap<NodeId, crate::MapKeyFns>,
    /// The field defaults each decoded struct calls (`note_decode_defaults`).
    pub decode_defaults: HashMap<(rask_layout::LayoutKey, String), crate::FuncId>,
    /// Type → the `generate` that builds it as a claim input (type.claims/IN2).
    pub claim_generators: HashMap<rask_types::TypeId, crate::FuncId>,
    /// Type -> how it decodes through its own `decode` (`queue_decode_defaults`).
    pub custom_decodes: HashMap<rask_types::TypeId, crate::CustomDecodeFn>,
    /// Each generic instance a decode builds (`queue_decode_defaults`). The
    /// decoder fills `Outer<string>`'s `kids: Vec<Pair<T>>` with
    /// `Pair<string>`s that no expression names, so nothing else would give
    /// that instance a layout.
    pub decoded_instances: Vec<(rask_types::TypeId, Vec<Type>)>,
    /// Type -> its `__encode_json` (`queue_custom_encodes`).
    pub custom_encodes: HashMap<rask_types::TypeId, crate::FuncId>,
    /// Type -> its own `debug`, for each type a derived debug renders as a
    /// part (`note_debug_parts`).
    pub own_debugs: HashMap<Type, crate::FuncId>,
    /// Element type -> its `clone`, for a fixed array whose clone calls each
    /// element's (`note_elem_clone`).
    pub elem_clones: HashMap<Type, crate::FuncId>,
    /// Node ids handed out to instantiated copies. Starts above every id the
    /// original program used, so a copy's nodes can never be mistaken for the
    /// nodes they were cloned from.
    /// True while walking a `test`/`benchmark` block's synthesized body. A `try`
    /// there ends the test rather than propagating (std.testing/T20), and the
    /// message it reports needs its `message()` body queued like `r!` does.
    in_test_body: bool,
    /// The records of the generic instance being worked out: what the
    /// checker recorded for its body's nodes, with its arguments in. Moved
    /// into its `MonoFunction` when the instance is done.
    records: crate::InstanceCalls,
    /// Whether the function being walked is a generic instance, whose records
    /// are its own rather than the program's.
    in_instance: bool,
    /// The type arguments of the instance being walked; empty for a function
    /// that isn't generic.
    instance_args: Vec<TypeBinding>,
    instance_projections: HashMap<(String, String), Type>,
    /// Interface name → object-compatible method names (TR1–TR3).
    /// A vtable references a slot per compatible method, so boxing a value as
    /// `any Interface` makes every such method of the concrete type reachable even
    /// if it's never called explicitly.
    interface_methods: HashMap<String, Vec<String>>,
    /// Expression NodeId → interface name, for implicit TR5 coercion sites (a value
    /// passed where `any Interface` is expected, with no written-out cast).
    interface_coercions: HashMap<NodeId, rask_check::BoxedAs>,
    /// All declarations, for roots that don't come from a function body
    /// (module-level `const` initializers).
    decls: &'a [Decl],
    /// Every vtable a box site needs (`mark_boxed`).
    pub vtables: HashMap<(Type, rask_check::BoxedAs), crate::VTable>,
    /// Vtable bodies the compiler writes itself (`written_slot`).
    pub written_slots: Vec<crate::WrittenSlot>,
}

use crate::symbols::MethodOwner;

/// The length a stand-in binds a `comptime N` to. Any number lays the body
/// out, and the move check doesn't read it; one, not zero, so no array in the
/// body is empty.
const STAND_IN_LEN: usize = 1;

/// The owner an `extend` header writes: `extend One<A, B>` gives `One` with
/// `["A", "B"]`, and `extend Wrap<Wrap<U>>` gives `Wrap` with `["U"]`, the
/// names a call binds. `None` when the header binds nothing.
///
/// Only the words the resolver found to be the block's parameters
/// (`header_params`) bind: in `extend Pair<i64, Item>`, `i64` is the type it
/// says, not a parameter.
fn header_owner(target: &TypeExpr, header_params: Option<&[String]>) -> Option<MethodOwner> {
    let mut params: Vec<String> = Vec::new();
    for arg in target.args() {
        rask_check::header_pattern_names(&arg, &mut params);
    }
    if let Some(declared) = header_params {
        params.retain(|p| declared.contains(p));
    }
    if params.is_empty() || target.name().is_none() {
        return None;
    }
    Some(MethodOwner { params, template: target.clone(), bounds: Vec::new(), comptime_params: Vec::new() })
}

/// A method as `method_table` files it: the method, the declaration it
/// sits in, and the type its `self` is.
///
/// The declaration lowering reads, with `self`'s type written in, is made by
/// `decl` when an instance needs one. Making it up front copied every method
/// of the program and the stdlib, about 2,500 of them, on each of the three
/// runs `rask check` makes, to instantiate a few dozen (#2903).
struct Method<'a> {
    /// Its own name, or for an operator conformance's method the name with
    /// the applied argument in it (OR4).
    func: std::borrow::Cow<'a, FnDecl>,
    parent: &'a Decl,
    owner: TypeExpr,
}

impl Method<'_> {
    fn span(&self) -> rask_ast::Span {
        self.parent.span
    }

    fn decl(&self) -> Decl {
        Decl { id: self.parent.id, kind: DeclKind::Fn(with_self_type(&self.func, &self.owner)), span: self.parent.span }
    }
}

/// Methods declared directly by a type declaration or an `extend` block.
fn methods_of(decl: &Decl) -> &[FnDecl] {
    match &decl.kind {
        DeclKind::Struct(s) => &s.methods,
        DeclKind::Enum(e) => &e.methods,
        DeclKind::Impl(i) => &i.methods,
        _ => &[],
    }
}

/// A method with `self`'s type written down.
///
/// `self` parses as `self: Self` and nothing substituted it, so MIR lowering
/// recovered the receiver's type by splitting the mangled function name at its
/// first underscore — `Document_delete_line` → `Document`. That is only right
/// while no type name contains an underscore. A dependency's declarations
/// carry the package they came from (`Helper_liba`), so all of them do, and
/// `Helper_liba_describe` read its receiver as a type called `Helper`: `self.n`
/// found no such field and fell back to `i64`, printing the receiver's address
/// where the field's value belongs (#1129).
///
/// Both places that file a method under `Type_method` know the type, so both
/// write it in — the bare name, generic owner included. A per-receiver copy in
/// `run` replaces it with the instantiated type; the template is laid out by
/// the shared layout. Keeping `Self` for a generic owner left the name split as
/// the only answer, and a private stdlib enum (`HandleList_async`) read as
/// `HandleList`.
fn with_self_type(method: &FnDecl, owner: &TypeExpr) -> FnDecl {
    let mut method = method.clone();
    if let Some(p) = method.params.first_mut() {
        if p.name == "self" && p.ty.as_ref().is_some_and(|t| t.is_name("Self")) {
            p.ty = Some(owner.clone());
        }
    }
    method
}

/// OR4: `Mul<f64>` and `Mul<Meters>` on one type both call their method
/// `mul`, so a conformance's operator method goes by the name with the applied
/// argument in it, the name the checker files it under.
fn operator_filed_name(decl: &Decl, method: &FnDecl, conformance_interfaces: &HashMap<NodeId, String>) -> Option<String> {
    let DeclKind::Impl(i) = &decl.kind else { return None };
    let (t, iface) = i.interface.as_ref().zip(conformance_interfaces.get(&decl.id))?;
    rask_stdlib::operators::conformance_method_name(&i.target_ty, t, iface, &method.name)
}

/// The generic owner a method in `parent_decl` binds, if any: the
/// parameters an `extend Wrapper<T>` header says, or else `type_params`, the
/// owning type's. The header may leave them out (`extend Wrapper`); without
/// the fallback such a method had no parameters to bind and never got a
/// per-receiver copy, so one `Wrapper_get` returning a word served
/// `Wrapper<f64>` and `Wrapper<string>` alike (#916).
/// `comptime` names the owning type's `comptime` parameters, taken from its
/// declaration by identity: a program `Wide<comptime N>` shares its name with
/// the stdlib's `Wide<T>` (#2540). A header that renames one (`extend
/// Wide<M>`) has it by position.
///
/// `types`, once the checker has run, gives an `extend` block the bounds its
/// type's declaration puts on the header's parameters as well as its `where`
/// clause (`rask_check::block_type_param_bounds`). Without it, `new`'s first
/// filing has the `where` clause alone; `bind_methods_by_type` refiles every
/// method of a checked program.
fn method_owner(
    target: &TypeExpr,
    parent_decl: &Decl,
    type_params: Option<&[String]>,
    comptime: &[String],
    types: Option<&rask_check::TypeTable>,
) -> Option<MethodOwner> {
    let type_name = target.name()?;
    let header_params = match &parent_decl.kind {
        DeclKind::Impl(i) => i.header_params.as_deref(),
        _ => None,
    };
    let mut owner = header_owner(target, header_params).or_else(|| {
        type_params.filter(|params| !params.is_empty()).map(|params| MethodOwner {
            template: TypeExpr::generic(type_name.clone(), params.iter().map(TypeExpr::named).collect()),
            params: params.to_vec(),
            bounds: Vec::new(),
            comptime_params: Vec::new(),
        })
    })?;
    let declared = type_params.unwrap_or_default();
    owner.comptime_params = if target.args().is_empty() {
        comptime.to_vec()
    } else {
        target
            .args()
            .iter()
            .zip(declared)
            .filter(|(_, d)| comptime.contains(d))
            .filter_map(|(arg, _)| arg.bare_name().map(str::to_string))
            .filter(|n| owner.params.contains(n))
            .collect()
    };
    owner.bounds = match &parent_decl.kind {
        DeclKind::Impl(i) => match types {
            Some(types) => rask_check::block_type_param_bounds(i, types),
            None => i.where_bounds.clone(),
        },
        DeclKind::Struct(s) => s.type_params.clone(),
        DeclKind::Enum(e) => e.type_params.clone(),
        _ => Vec::new(),
    };
    Some(owner)
}

/// Wrap a method FnDecl as a top-level Decl and register it under its
/// qualified name (Type_method).
fn register_method<'a>(
    target: &TypeExpr,
    method: std::borrow::Cow<'a, FnDecl>,
    parent_decl: &'a Decl,
    method_table: &mut HashMap<String, Method<'a>>,
    method_owners: &mut HashMap<String, MethodOwner>,
    owner_params: &HashMap<String, Vec<String>>,
) {
    let Some(type_name) = target.name() else { return };
    let qualified = format!("{}_{}", type_name, method.name);
    let fallback = owner_params.get(&type_name).map(Vec::as_slice);
    let comptime: Vec<String> = match &parent_decl.kind {
        DeclKind::Struct(s) => s.type_params.iter().filter(|tp| tp.is_comptime).map(|tp| tp.name.clone()).collect(),
        DeclKind::Enum(e) => e.type_params.iter().filter(|tp| tp.is_comptime).map(|tp| tp.name.clone()).collect(),
        _ => Vec::new(),
    };
    if let Some(owner) = method_owner(target, parent_decl, fallback, &comptime, None) {
        method_owners.insert(qualified.clone(), owner);
    }
    let owner = TypeExpr::named(type_name.as_str());
    method_table.insert(qualified, Method { func: method, parent: parent_decl, owner });
}

/// An expression being visited, for `Monomorphizer::entered_at`.
struct Site {
    span: rask_ast::Span,
    /// The expression and, for a call, its receiver and arguments.
    typed_by: Vec<NodeId>,
}

impl<'a> Monomorphizer<'a> {
    /// `conformance_interfaces` is the checker's: each `implements` block's
    /// interface by its own name, which decides how an operator conformance's
    /// methods are filed (OR4). `link_symbols` is the resolver's: the
    /// symbol of each dependency function that can't go by its name.
    pub fn new(
        decls: &'a [Decl],
        call_type_args: &'a HashMap<NodeId, Vec<TypeBinding>>,
        conformance_interfaces: &HashMap<NodeId, String>,
        link_symbols: &HashMap<NodeId, String>,
    ) -> Self {
        let mut fn_table: HashMap<String, &Decl> = HashMap::new();
        let mut method_table = HashMap::new();
        let mut method_owners: HashMap<String, MethodOwner> = HashMap::new();

        // Type parameters per declared type, by bare name — PC1, so a struct
        // that never wrote `<T>` still reports the parameters its field types
        // imply. `register_method` falls back to this when an `extend` header
        // leaves them out.
        let mut owner_params: HashMap<String, Vec<String>> = HashMap::new();
        for decl in decls {
            let (name, params) = match &decl.kind {
                DeclKind::Struct(s) => (&s.name, rask_ast::type_params::struct_type_param_names(s)),
                DeclKind::Enum(e) => (&e.name, rask_ast::type_params::enum_type_param_names(e)),
                _ => continue,
            };
            if params.is_empty() {
                continue;
            }
            let bare = name.trim().to_string();
            owner_params.insert(bare, params);
        }



        for decl in decls {
            match &decl.kind {
                DeclKind::Fn(_) if link_symbols.contains_key(&decl.id) => {
                    fn_table.insert(link_symbols[&decl.id].clone(), decl);
                }
                DeclKind::Fn(f) => {
                    // One entry per declaration. A program function named like
                    // a stdlib one keeps the plain name and the stdlib's goes
                    // by a qualified symbol, so each call reaches the body the
                    // checker resolved it to. One entry per *name* kept
                    // whichever came last, and a program's own `clamp` was
                    // compiled as calls to the stdlib's (#1706).
                    let symbol = match fn_table.get(&f.name) {
                        Some(other) if other.id != decl.id => {
                            let std_symbol = rask_types::conformance_symbol(&f.name, "std");
                            if rask_stdlib::is_stdlib_span(decl.span) {
                                std_symbol
                            } else {
                                let stdlib_one = fn_table.remove(&f.name).expect("checked above");
                                fn_table.insert(std_symbol, stdlib_one);
                                f.name.clone()
                            }
                        }
                        _ => f.name.clone(),
                    };
                    fn_table.insert(symbol, decl);
                }
                DeclKind::Struct(s) => {
                    for method in &s.methods {
                        register_method(
                            &TypeExpr::named(s.name.as_str()), std::borrow::Cow::Borrowed(method), decl,
                            &mut method_table,
                            &mut method_owners, &owner_params,
                        );
                    }
                }
                DeclKind::Enum(e) => {
                    for method in &e.methods {
                        register_method(
                            &TypeExpr::named(e.name.as_str()), std::borrow::Cow::Borrowed(method), decl,
                            &mut method_table,
                            &mut method_owners, &owner_params,
                        );
                    }
                }
                DeclKind::Impl(i) => {
                    for method in &i.methods {
                        // OR4: `Mul<f64>` and `Mul<Meters>` on one type both
                        // call their method `mul`, and one `Meters_mul` symbol
                        // between them would mean the second body overwrote the
                        // first. The applied argument goes into the name, the
                        // same rule the checker files them under.
                        let method = match operator_filed_name(decl, method, conformance_interfaces) {
                            Some(name) => std::borrow::Cow::Owned(FnDecl { name, ..method.clone() }),
                            None => std::borrow::Cow::Borrowed(method),
                        };
                        register_method(
                            &i.target_ty, method, decl,
                            &mut method_table,
                            &mut method_owners, &owner_params,
                        );
                    }
                }
                _ => {}
            }
        }

        // TR1–TR3: object-compatible methods per interface — a method drops out if
        // it declares its own type params (TR3) or returns Self (TR2), matching
        // the vtable layout in codegen.
        let mut interface_methods: HashMap<String, Vec<String>> = HashMap::new();
        for decl in decls {
            if let DeclKind::Interface(t) = &decl.kind {
                let compatible = t.methods.iter()
                    .filter(|m| m.type_params.is_empty()
                        && !m.ret_ty.as_ref().is_some_and(|t| t.is_name("Self")))
                    .map(|m| m.name.clone())
                    .collect();
                interface_methods.insert(t.name.clone(), compatible);
            }
        }

        let mut mono = Self {
            fn_table,
            method_table,
            call_type_args,
            typed: None,
            package_modules: std::collections::HashSet::new(),
            seen: HashMap::new(),
            queue: VecDeque::new(),
            current: None,
            demanded_by: HashMap::new(),
            shown: HashMap::new(),
            too_deep: None,
            codec_path: Vec::new(),
            site: None,
            entered_at: HashMap::new(),
            unrendered: None,
            results: Vec::new(),
            roots: Vec::new(),
            entry: None,
            entries: HashMap::new(),
            stdlib_consts: HashMap::new(),
            reached_consts: HashSet::new(),
            bound_symbols: HashMap::new(),
            map_key_fns: HashMap::new(),
            decode_defaults: HashMap::new(),
            claim_generators: HashMap::new(),
            custom_decodes: HashMap::new(),
            decoded_instances: Vec::new(),
            custom_encodes: HashMap::new(),
            own_debugs: HashMap::new(),
            elem_clones: HashMap::new(),
            in_test_body: false,
            records: crate::InstanceCalls::default(),
            instance_args: Vec::new(),
            instance_projections: HashMap::new(),
            in_instance: false,
            interface_methods,
            interface_coercions: HashMap::new(),
            decls,
            symbols: crate::Symbols { by_decl: HashMap::new(), owners: method_owners, instantiable: HashSet::new(), instances: HashMap::new() },
            vtables: HashMap::new(),
            written_slots: Vec::new(),
        };
        mono.symbols.by_decl = mono.symbols_by_decl();
        mono
    }

    /// Build a reachability pass that resolves methods through the type checker.
    ///
    /// `new` keys methods by `Type_method`, so when a program type shadows a
    /// stdlib one — a user `struct JsonError` over stdlib's `enum JsonError` —
    /// whichever declaration comes last in the flattened decl list wins the
    /// entry, and calls on the other type reach the wrong body. The checker
    /// already bound every method to a TypeId; this rebinds the table to match.
    pub fn with_typed_program(decls: &'a [Decl], typed: &'a TypedProgram) -> Self {
        let mut mono = Self::new(decls, &typed.call_type_args, &typed.conformance_interfaces, &typed.link_symbols);
        mono.typed = Some(typed);
        // One method list per interface declaration, keyed the way MIR and the
        // vtables name it. Read off the declarations by name, a program's
        // `interface Writer` and the stdlib's shared one entry (#1426).
        mono.interface_methods = rask_check::interface_vtable_methods(&typed.types);
        mono.bind_methods_by_type(typed);
        // Again: methods are filed by type now.
        mono.symbols.by_decl = mono.symbols_by_decl();
        mono.symbols.instantiable = mono
            .method_table
            .values()
            .map(|m| &*m.func)
            .chain(mono.fn_table.values().filter_map(|d| match &d.kind {
                DeclKind::Fn(f) => Some(f),
                _ => None,
            }))
            .filter(|f| !f.body_lives_elsewhere())
            .map(|f| f.id)
            .collect();
        mono
    }

    /// Each function and method declaration's symbol. A method of a type
    /// takes the one `bind_methods_by_type` filed it under; the rest are
    /// registered under one name each.
    fn symbols_by_decl(&self) -> HashMap<NodeId, String> {
        let mut out: HashMap<NodeId, String> = self.bound_symbols.clone();
        let mut entries: Vec<(&String, &FnDecl)> = self
            .method_table
            .iter()
            .map(|(k, m)| (k, &*m.func))
            .chain(self.fn_table.iter().filter_map(|(k, d)| match &d.kind {
                DeclKind::Fn(f) => Some((k, f)),
                _ => None,
            }))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        for (name, f) in entries {
            out.entry(f.id).or_insert_with(|| name.clone());
        }
        out
    }

    /// Re-key `method_table` on type identity instead of declaration order.
    fn bind_methods_by_type(&mut self, typed: &TypedProgram) {
        let by_id: HashMap<NodeId, &Decl> = self.decls.iter().map(|d| (d.id, d)).collect();

        let owned: Vec<(TypeId, Vec<NodeId>)> = typed
            .types
            .types_with_methods()
            .map(|(id, decls)| (id, decls.to_vec()))
            .collect();

        for (type_id, decl_ids) in owned {
            let type_name = typed.types.type_name(type_id);
            let self_owner = TypeExpr::named(type_name.as_str());
            let type_params = typed.types.get(type_id).map(|def| def.type_params());
            let comptime = typed.types.get(type_id).map(|def| def.comptime_params().to_vec()).unwrap_or_default();

            for decl_id in decl_ids {
                let Some(decl) = by_id.get(&decl_id) else { continue };
                // XC5: a block whose methods another package also declares on
                // this type gets the package in its symbol, so both bodies are
                // emitted instead of the later block's overwriting the earlier.
                // The checker decides which blocks those are and the call site
                // asks for the same name.
                let suffix = typed.conformance_disambiguation.get(&decl_id);
                let target = match &decl.kind {
                    DeclKind::Impl(i) => i.target_ty.clone(),
                    DeclKind::Struct(s) => TypeExpr::named(s.name.as_str()),
                    DeclKind::Enum(e) => TypeExpr::named(e.name.as_str()),
                    _ => continue,
                };
                for method in methods_of(decl) {
                    let name = operator_filed_name(decl, method, &typed.conformance_interfaces)
                        .unwrap_or_else(|| method.name.clone());
                    let plain = format!("{}_{}", type_name, name);
                    let qualified = match suffix {
                        Some(pkg) => rask_types::conformance_symbol(&plain, pkg),
                        None => plain,
                    };
                    // `new` filed this method by the bare name its block
                    // writes. When that isn't the symbol it goes by now (a
                    // program `Wide` beside the stdlib's is `Wide#id`), the
                    // old entry is a second copy with the other `Wide`'s
                    // parameters: a stand-in made of it left the program's
                    // `comptime N` unbound (#2864).
                    if let Some(written) = target.name().map(|t| format!("{t}_{name}")) {
                        let stale = written != qualified
                            && matches!(self.method_table.get(&written), Some(m) if m.func.id == method.id);
                        if stale {
                            self.method_table.remove(&written);
                            self.symbols.owners.remove(&written);
                        }
                    }
                    let body = Method { func: std::borrow::Cow::Borrowed(method), parent: decl, owner: self_owner.clone() };
                    // The owner goes under the same symbol, so a call on
                    // `Staged<f64>` finds the parameters to copy the body at.
                    // The owning type's parameters come from the checker: by
                    // name, a program `Staged<T>` and the stdlib's are one.
                    match method_owner(&target, decl, type_params, &comptime, Some(&typed.types)) {
                        Some(owner) => self.symbols.owners.insert(qualified.clone(), owner),
                        None => self.symbols.owners.remove(&qualified),
                    };
                    self.bound_symbols.insert(method.id, qualified.clone());
                    self.method_table.insert(qualified, body);
                }
            }
        }
    }

    /// Record implicit interface-coercion sites (TR5) from the type checker.
    pub fn set_interface_coercions(&mut self, coercions: &HashMap<NodeId, rask_check::BoxedAs>) {
        self.interface_coercions = coercions.clone();
    }

    /// The vtable boxing `ty` as `any interface_name` points at: the boxed
    /// type's own body for each of the interface's methods. An instance of a
    /// type that `needs_instantiation` gets the instance's body:
    /// `io.copy(reader, …)` with a `BufferedReader<Buffer>` needs
    /// `BufferedReader_read$Buffer`. A box made in a package that declares
    /// the conformance itself runs that package's bodies (XC5).
    fn mark_boxed(&mut self, ty: Type, boxed: &rask_check::BoxedAs) {
        let Some(typed) = self.typed else { return };
        let key = (ty, boxed.clone());
        if self.vtables.contains_key(&key) {
            return;
        }
        let ty = &key.0;
        let interface_name = boxed.interface.as_str();
        let Some(methods) = self.interface_methods.get(interface_name).cloned() else { return };
        let name = format!(".vtable.{}.{}", self.vtables.len(), interface_name);
        let mut slots = Vec::with_capacity(methods.len());
        let box_clone = boxed.decl.is_some_and(|d| typed.types.box_clones(d));
        for method in methods {
            // TR11: the slot runs the type's own `clone(self) -> Self` and
            // boxes the copy, so the compiler writes it around that body.
            if method == "clone" && box_clone {
                let own = typed
                    .types
                    .boxed_method_body(ty, &method, boxed)
                    .and_then(|decl| self.symbols.by_decl.get(&decl).cloned())
                    .and_then(|qualified| {
                        let bindings = self.bindings_for(ty, &qualified);
                        self.enqueue(qualified, bindings)
                    });
                let symbol = format!("{name}.{method}");
                let id = self.new_id(symbol.clone());
                self.written_slots.push(crate::WrittenSlot {
                    id,
                    symbol,
                    ty: ty.clone(),
                    method: method.clone(),
                    reboxed: Some((boxed.clone(), own)),
                });
                slots.push(crate::VTableSlot { method, func: Some(id) });
                continue;
            }
            let Some(qualified) = typed
                .types
                .boxed_method_body(ty, &method, boxed)
                .and_then(|decl| self.symbols.by_decl.get(&decl).cloned())
            else {
                // A method the compiler answers for this type, as it does a
                // direct call, gets a body written for the slot. Anything
                // else is left empty, and codegen reports the slot by name.
                let written = match method.as_str() {
                    "debug" => true,
                    "to_string" => renders_builtin(ty),
                    "hash" => renders_builtin(ty) && !matches!(ty, Type::F32 | Type::F64),
                    _ => false,
                };
                let func = written.then(|| self.written_slot(ty, &method, format!("{name}.{method}")));
                if func.is_some() && method == "debug" {
                    let ty = ty.clone();
                    self.note_debug_parts(&ty, &mut HashSet::new());
                }
                slots.push(crate::VTableSlot { method, func });
                continue;
            };
            // The same copy a direct call on this receiver runs, so a body
            // that asks about its parameters (`reflect.name_of<T>()`) answers
            // for this instantiation, not for the shared template (#1764).
            let bindings = self.bindings_for(ty, &qualified);
            let func = self.enqueue(qualified, bindings);
            slots.push(crate::VTableSlot { method, func });
        }
        self.vtables.insert(key, crate::VTable { name, slots });
    }

    /// The vtable for the value at `id`, boxed as `any interface_name`.
    fn mark_boxed_value(&mut self, id: NodeId, boxed: &rask_check::BoxedAs) {
        if let Some(ty) = self.node_type(id) {
            self.mark_boxed(ty, boxed);
        }
    }

    /// Set the external package module names for cross-package call discovery.
    pub fn set_package_modules(&mut self, modules: std::collections::HashSet<String>) {
        self.package_modules = modules;
    }

    /// Seed the work queue from module-level `const` initializers.
    ///
    /// MIR lowering injects these initializers into every function that can
    /// reference the const, so whatever they call is genuinely reachable even
    /// though no function body mentions it. Without this a const like
    /// `const config = Shared.new(Config.from_env())` leaves `Config_from_env`
    /// undeclared and codegen fails on the injected call.
    ///
    /// A program's own consts run before `main`, in order, whether read or
    /// not, as the interpreter runs them. A private stdlib const runs only if
    /// something reachable reads it: a program that never imports `terminal`
    /// allocated `COLOR_MODE`'s `Atomic` at startup all the same (#1622).
    pub fn add_module_const_roots(&mut self) {
        for decl in self.decls {
            if let DeclKind::Const(c) = &decl.kind {
                if rask_stdlib::is_stdlib_span(decl.span) && !c.is_pub && self.typed.is_some() {
                    self.stdlib_consts.insert(decl.id, c.init.clone());
                    continue;
                }
                let init = c.init.clone();
                self.visit_expr(&init);
            }
        }
    }

    /// The stdlib consts nothing reachable reads: their initializers aren't
    /// run at startup. Complete once `run` has finished.
    pub fn unreached_consts(&self) -> HashSet<NodeId> {
        self.stdlib_consts.keys().filter(|decl| !self.reached_consts.contains(*decl)).copied().collect()
    }

    /// The name at `node` read in a reachable body: the stdlib const it
    /// resolved to is reached, and what its initializer calls with it.
    fn reach_const(&mut self, node: NodeId) {
        let Some(typed) = self.typed else { return };
        let Some(sym) = typed.resolutions.get(&node).and_then(|s| typed.symbols.get(*s)) else { return };
        let rask_resolve::SymbolKind::Constant { decl: Some(decl) } = sym.kind else { return };
        if self.reached_consts.contains(&decl) {
            return;
        }
        let Some(init) = self.stdlib_consts.get(&decl).cloned() else { return };
        self.reached_consts.insert(decl);
        self.visit_expr(&init);
    }

    /// An `extern "C"` function with a body is exported for something outside
    /// the program to call, so nothing in the call graph reaches it — it *is*
    /// the edge of the graph. Without this it was dropped as dead code and the
    /// symbol never made it into the object file: a C driver linking against it
    /// got "undefined reference", which is why struct.c-interop/EX1's export
    /// form had no working path through the compiler at all.
    /// Every non-generic top-level function with a body, as a root. For a file
    /// with no `main` — a test-only file — where an analysis pass still needs
    /// layouts and call targets.
    pub fn add_all_plain_fn_roots(&mut self) {
        // The program's own functions, not the stdlib's: those are roots
        // only where the program reaches them, as for stand-ins. Rooting
        // every one lowered the whole stdlib for each file checked.
        for decl in self.decls {
            let DeclKind::Fn(f) = &decl.kind else { continue };
            // Generic counts a parameter written without `<T>` (`value: T`).
            // One with untyped parameters that no call reached has nothing
            // to lower at: its parameters have no types (type.gradual/GC17).
            // The ownership check gets a stand-in for it instead
            // (`add_stand_ins`).
            let waiting = self.typed.is_some_and(|t| t.waiting_for_a_call.contains(&decl.id));
            if !f.body_lives_elsewhere()
                && !waiting
                && rask_ast::type_params::signature_type_param_names(f).is_empty()
                && !rask_stdlib::is_stdlib_span(decl.span)
            {
                self.enqueue_root(self.fn_symbol(f));
            }
        }
        // Methods too, from type declarations and `extend` blocks alike. One
        // on a generic owner (`extend Box<T>`) is generic itself, and one
        // with untyped parameters no call reached is skipped like a function.
        let mut methods: Vec<String> = self
            .method_table
            .iter()
            .filter(|(name, _)| !self.symbols.owners.contains_key(*name))
            .filter(|(_, m)| {
                let f = &*m.func;
                !rask_stdlib::is_stdlib_span(m.span())
                    && !f.body_lives_elsewhere()
                    && !self.typed.is_some_and(|t| t.waiting_for_a_call.contains(&f.id))
                    && rask_ast::type_params::signature_type_param_names(f).is_empty()
            })
            .map(|(name, _)| name.clone())
            .collect();
        methods.sort();
        for name in methods {
            self.enqueue_root(name);
        }
    }

    /// Every generic function and method the program declares, at its own
    /// type parameters, and every one with untyped parameters no call
    /// reached: a stand-in copy, for checking only. A type
    /// parameter moves unless bounded `Copy` (type.generics/G1a), so the body
    /// is checked once as written, whatever its callers pick and whether or
    /// not anything calls it. Code generation skips stand-ins
    /// (`MonoFunction::stand_in`).
    ///
    /// A `comptime N` is a number, not a type: an array's length must be one
    /// to lay it out, so the stand-in binds it to `STAND_IN_LEN`. Skipping
    /// such a function left a use-after-move in its body unreported until
    /// something called it (#2621).
    pub fn add_stand_ins(&mut self) {
        for decl in self.decls {
            let DeclKind::Fn(f) = &decl.kind else { continue };
            let params = rask_ast::type_params::signature_type_param_names(f);
            if f.body_lives_elsewhere() || params.is_empty() || rask_stdlib::is_stdlib_span(decl.span) {
                continue;
            }
            let comptime: Vec<String> =
                f.type_params.iter().filter(|tp| tp.is_comptime).map(|tp| tp.name.clone()).collect();
            self.enqueue_stand_in(self.fn_symbol(f), &params, &comptime);
        }
        // A method binds its owner's parameters first (`Box<T>` in
        // `extend Box<T>`), then its own, the order `method_call` uses.
        let mut methods: Vec<(String, Vec<String>, Vec<String>)> = self
            .method_table
            .iter()
            .filter_map(|(name, m)| {
                let f = &*m.func;
                if f.body_lives_elsewhere() || rask_stdlib::is_stdlib_span(m.span()) {
                    return None;
                }
                let owner = self.symbols.owners.get(name);
                let mut comptime = owner.map(|o| o.comptime_params.clone()).unwrap_or_default();
                comptime.extend(f.type_params.iter().filter(|tp| tp.is_comptime).map(|tp| tp.name.clone()));
                let owner = owner.map(|o| o.params.clone()).unwrap_or_default();
                let own = rask_ast::type_params::signature_type_param_names(f);
                let params: Vec<String> =
                    owner.iter().cloned().chain(own.into_iter().filter(|p| !owner.contains(p))).collect();
                (!params.is_empty()).then(|| (name.clone(), params, comptime))
            })
            .collect();
        methods.sort();
        for (name, params, comptime) in methods {
            self.enqueue_stand_in(name, &params, &comptime);
        }
        // A function with untyped parameters that no call reached: the
        // checker typed each such parameter as an error, and lowering treats
        // what touches one as a value it knows nothing about. The rest of
        // the body is checked like any other, so a use after move of a
        // local in it is still reported (#2818).
        let Some(typed) = self.typed else { return };
        let mut waiting: Vec<String> = self
            .decls
            .iter()
            .filter_map(|d| match &d.kind {
                DeclKind::Fn(f) if typed.waiting_for_a_call.contains(&d.id) => Some(self.fn_symbol(f)),
                _ => None,
            })
            .chain(
                self.method_table
                    .iter()
                    .filter(|(_, m)| typed.waiting_for_a_call.contains(&m.func.id))
                    .map(|(name, _)| name.clone()),
            )
            .collect();
        waiting.sort();
        waiting.dedup();
        for name in waiting {
            self.enqueue_stand_in(name, &[], &[]);
        }
    }

    /// The stand-in's symbol carries a suffix of its own: its arguments are
    /// parameter names, and `Duo<Output>` at a parameter called `Output`
    /// mangles the same as `Duo` at the stdlib's `Output` struct.
    fn enqueue_stand_in(&mut self, name: String, params: &[String], comptime: &[String]) {
        let type_args: Vec<TypeBinding> = params
            .iter()
            .map(|p| {
                let ty = if comptime.contains(p) { Type::Len(STAND_IN_LEN) } else { Type::UnresolvedNamed(p.clone()) };
                TypeBinding::new(p.clone(), ty)
            })
            .collect();
        let key = format!("{}{}", mangle_name(&name, &type_args, self.typed.map(|t| &t.types)), crate::STAND_IN_SUFFIX);
        if self.seen.contains_key(&key) {
            return;
        }
        let id = self.new_id(key);
        self.queue.push_back(WorkItem { id, name, type_args, depth: 0, stand_in: true });
    }

    pub fn add_exported_roots(&mut self) {
        for decl in self.decls {
            let DeclKind::Fn(f) = &decl.kind else { continue };
            if f.abi.as_deref() == Some("C") && !f.body_lives_elsewhere() && f.type_params.is_empty() {
                self.enqueue_root(self.fn_symbol(f));
            }
        }
    }

    /// Every function a test or benchmark runner calls (`RUNNER_ENTRY`).
    pub fn add_runner_entries(&mut self) {
        let entries: Vec<String> = self
            .fn_table
            .iter()
            .filter(|(_, d)| matches!(&d.kind, DeclKind::Fn(f) if f.attrs.iter().any(|a| a.is(crate::RUNNER_ENTRY))))
            .map(|(symbol, _)| symbol.clone())
            .collect();
        for symbol in entries {
            if let Some(id) = self.enqueue_root(symbol.clone()) {
                self.entries.insert(symbol, id);
            }
        }
    }

    /// The conversion behind each literal a type builds (type.primitives/L9).
    /// A program run while compiling calls it where the literal is.
    pub fn add_literal_conversion_roots(&mut self) {
        let Some(typed) = self.typed else { return };
        let symbols: Vec<String> = typed
            .literal_conversions
            .values()
            .filter_map(|conv| typed.types.method_body(&Type::Named(conv.ty), &conv.method, None))
            .filter_map(|decl| self.symbols.by_decl.get(&decl).cloned())
            .collect();
        for symbol in symbols {
            self.enqueue_root(symbol);
        }
    }

    /// Seed the work queue with the program's entry point: the function the
    /// resolver picked (`main`, or the one marked `@entry`). False when there
    /// is none, or a runner took its place and it isn't in the program.
    pub fn add_entry(&mut self, decl: Option<NodeId>) -> bool {
        let Some(decl) = decl else { return false };
        let Some(symbol) = self.symbols.by_decl.get(&decl).cloned() else { return false };
        if !self.fn_table.contains_key(&symbol) {
            return false;
        }
        let Some(id) = self.enqueue_root(symbol.clone()) else { return false };
        self.entry = Some(id);
        self.add_entry_error_message_roots(&symbol);
        true
    }

    /// struct.targets/EX4: an error out of main is printed before the process
    /// exits 1, so its `message()` is called from the entry's wrapper even
    /// when nothing in the program calls it. Nothing in the call graph says
    /// so, hence these roots. An `any Error` reaches its message through the
    /// box's vtable, which boxing it already queued.
    fn add_entry_error_message_roots(&mut self, entry: &str) {
        let Some(typed) = self.typed else { return };
        let Some(decl) = self.fn_table.get(entry) else { return };
        let DeclKind::Fn(f) = &decl.kind else { return };
        let Some(sig) = typed.fn_sigs.get(&f.id) else { return };
        let Some(calls) = self.symbols.error_messages(&sig.ret, &typed.types) else { return };
        for call in calls {
            if let crate::MessageCall::Direct(call) = call {
                let id = self.enqueue(call.qualified, call.type_args);
                self.roots.extend(id);
            }
        }
    }

    /// The symbol a top-level function is filed under: a dependency's
    /// `min` is `liba.min`, not the stdlib's `min`.
    fn fn_symbol(&self, f: &FnDecl) -> String {
        self.symbols.by_decl.get(&f.id).cloned().expect("every top-level function is in `fn_table`")
    }

        fn enqueue_root(&mut self, name: String) -> Option<crate::FuncId> {
        let id = self.enqueue(name, Vec::new());
        self.roots.extend(id);
        id
    }

    fn map_key_fns_here(&mut self) -> &mut HashMap<NodeId, crate::MapKeyFns> {
        if self.in_instance { &mut self.records.map_key_fns } else { &mut self.map_key_fns }
    }

    /// Run until fixpoint: process queue, instantiate, discover more calls
    pub fn run(&mut self) {
        while let Some(item) = self.queue.pop_front() {
            if self.too_deep.is_some() {
                break;
            }
            let mut key = mangle_name(&item.name, &item.type_args, self.typed.map(|t| &t.types));
            if item.stand_in {
                key.push_str(crate::STAND_IN_SUFFIX);
            }
            self.current = Some((key.clone(), item.depth));
            self.site = None;
            self.records = crate::InstanceCalls::default();
            self.in_instance = !item.type_args.is_empty();
            self.instance_args = item.type_args.clone();

            let concrete = match self.fn_table.get(&item.name) {
                Some(decl) => (*decl).clone(),
                None => match self.method_table.get(&item.name) {
                    Some(method) => method.decl(),
                    None => continue, // External or unknown function
                },
            };

            // Instantiate: if type_args present, clone AST with substitution.
            // Otherwise use original decl directly.
            // A generic body is lowered once per instance as it is; what
            // differs is read through the instance (`Instance`).
            let projections = if item.type_args.is_empty() {
                HashMap::new()
            } else {
                self.projections_for(&concrete, &item.type_args)
            };
            self.instance_projections = projections.clone();

            // Walk the concrete body to discover more calls (M4: transitive).
            // A stand-in is checked for its own body only: the calls it makes
            // are at types it doesn't know (`load(w, i)` inside a `comptime
            // for` has no `T` yet), and the generics it calls get stand-ins
            // of their own.
            if let (DeclKind::Fn(fn_decl), false) = (&concrete.kind, item.stand_in) {
                self.in_test_body = fn_decl.attrs.iter().any(|a| a.is("test_body"));
                for stmt in &fn_decl.body {
                    self.visit_stmt(stmt);
                }
                self.in_test_body = false;
                if self.in_instance && self.unrendered.is_none() {
                    self.unrendered = self.render_without_body(&concrete, &key);
                }
            }

            self.results.push(MonoFunction {
                id: item.id,
                name: key,
                declared: item.name.clone(),
                type_args: item.type_args,
                projections,
                calls: std::mem::take(&mut self.records),
                body: concrete,
                stand_in: item.stand_in,
                owner_bounds: self.symbols.owners.get(&item.name).map(|o| o.bounds.clone()).unwrap_or_default(),
            });
        }
    }

    /// AT6/AT8: what each `T.Out` a generic function writes reads on this
    /// instance. The projection goes through `T`'s bound — `T: Mul<f64>` asks
    /// the argument's `Mul<f64>` conformance, not whichever `Mul` it has — and
    /// is spelled into the copy like any other type. Left alone, `H.Out` reached
    /// lowering unresolved and became a pointer, so an `f64` came back as a
    /// truncated integer (#1365).
    fn projections_for(
        &self,
        original: &Decl,
        bindings: &[TypeBinding],
    ) -> HashMap<(String, String), Type> {
        let mut out = HashMap::new();
        let (Some(typed), DeclKind::Fn(f)) = (self.typed, &original.kind) else { return out };
        let types = &typed.types;
        let arg_of = |name: &str| bindings.iter().find(|b| b.param == name).map(|b| types.written(&b.ty));
        for tp in &f.type_params {
            let Some(binding) = bindings.iter().find(|b| b.param == tp.name) else { continue };
            let bounds = tp.bound_types();
            for bound in &bounds {
                let Some(TypeDef::Interface { assoc_types, .. }) =
                    types.interface_decl(bound).and_then(|id| types.get(id))
                else {
                    continue;
                };
                // `T: Mul<U>` asks about the conformance to `Mul<` U's argument `>`.
                let applied = bound.substitute(&arg_of);
                for a in assoc_types {
                    if types.projection_bound(&bounds, &a.name) != Some(bound) {
                        continue;
                    }
                    if let Some(ty) = types.project(&binding.ty, &applied, &a.name) {
                        out.insert((tp.name.clone(), a.name.clone()), ty);
                    }
                }
            }
        }
        out
    }

    /// The resolved type arguments at a call site, at the instance being
    /// walked.
    fn type_args_at(&self, id: NodeId) -> Vec<TypeBinding> {
        let args = match self.instance() {
            Some(inst) => inst.call_type_args(id).unwrap_or_default(),
            None => self.call_type_args.get(&id).cloned().unwrap_or_default(),
        };
        // Kept as the checker typed them, ids and all: names are spelled where a
        // symbol or a copied declaration needs text (`mangle_name`, `run`), and
        // nowhere else (#1393).
        args
    }

    /// `Symbols::receiver_bindings` for a receiver type in hand.
    fn bindings_for(&self, recv: &Type, qualified: &str) -> Vec<TypeBinding> {
        match self.typed {
            Some(typed) => self.symbols.receiver_bindings(recv, qualified, &typed.types),
            None => Vec::new(),
        }
    }

    /// The same type, spelled so both a symbol name and a layout lookup can be
    /// built from it: every interned id replaced by the name it stands for.
    ///
    /// A `Type::Named` prints as `<type#7>` and a `Type::Generic` as
    /// `<type#84><i32>`, neither of which names anything downstream. `None` when
    /// some part of the type has no name at all — an inference variable, a type
    /// parameter still standing for itself.
    pub fn nameable_type(ty: &Type, types: &rask_check::TypeTable) -> Option<Type> {
        let bare = |n: &str| n.trim().to_string();
        match ty {
            Type::Named(id) => {
                let name = bare(&types.type_name(*id));
                (!name.is_empty()).then(|| Type::UnresolvedNamed(name))
            }
            Type::UnresolvedNamed(name) => {
                let name = bare(name);
                (!name.is_empty()).then(|| Type::UnresolvedNamed(name))
            }
            Type::Bool | Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::I128 | Type::Isize
            | Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::U128 | Type::Usize
            | Type::F32 | Type::F64 | Type::Char | Type::String | Type::Bytes => Some(ty.clone()),
            Type::Generic { base, args } => {
                Self::nameable_generic(&bare(&types.type_name(*base)), args, types)
            }
            Type::UnresolvedGeneric { name, args } => {
                Self::nameable_generic(&bare(name), args, types)
            }
            // `T?` is a `Result` whose error side is `none`, so both shapes come
            // through here. A generic type instantiated with one needs its own
            // body: an optional is 16 bytes and a result 24, where the shared
            // layout's slot is 8 (#872).
            Type::Result { ok, err } => Some(Type::Result {
                ok: Box::new(Self::nameable_type(ok, types)?),
                err: Box::new(Self::nameable_type(err, types)?),
            }),
            // A tuple whose members are all nameable is nameable. It has to be:
            // `extend Sequence<(K, V)>` binds its parameters through the
            // receiver's tuple element, so bailing here left the whole header
            // unbound and `to_map` shared one unmangled body (#1046).
            Type::Tuple(elems) => {
                let named: Option<Vec<Type>> =
                    elems.iter().map(|e| Self::nameable_type(e, types)).collect();
                Some(Type::Tuple(named?))
            }
            // A closure type is nameable when its parameters and return are.
            // Bailing here left `Sequence<func() -> i64>.to_vec()` on the one
            // shared unmangled body, whose vector was built for 8-byte
            // integers and so never freed the closures it held (#1386).
            Type::Fn { params, ret } => {
                let params: Option<Vec<rask_types::FnParam>> = params
                    .iter()
                    .map(|p| {
                        Some(rask_types::FnParam { mode: p.mode, ty: Self::nameable_type(&p.ty, types)? })
                    })
                    .collect();
                Some(Type::Fn {
                    params: params?,
                    ret: Box::new(Self::nameable_type(ret, types)?),
                })
            }
            // `Box<[i64; 3]>.first()` returns 24 bytes; a shared body sized
            // for a word read past the value.
            Type::Array { elem, len } => Some(Type::Array {
                elem: Box::new(Self::nameable_type(elem, types)?),
                len: len.map_opt(|t| Self::nameable_type(t, types))?,
            }),
            Type::SimdVector { elem, lanes: len } => Some(Type::SimdVector {
                elem: Box::new(Self::nameable_type(elem, types)?),
                lanes: len.map_opt(|t| Self::nameable_type(t, types))?,
            }),
            // `Wrap<any Shape>` is an instance of its own: the object is two
            // words where the shared layout's slot is one. Without a name its
            // methods ran the shared body, whose `self` is a `Wrap<T>`.
            Type::InterfaceObject { decl, interface_name, args } => Some(Type::InterfaceObject {
                decl: *decl,
                interface_name: interface_name.clone(),
                args: args.iter().map(|a| Self::nameable_type(a, types)).collect::<Option<_>>()?,
            }),
            // `Two<*c_int, string>` is its own instance (#2444): a method
            // on it has to be too, or its body expects the shared layout.
            Type::RawPtr(inner) => Some(Type::RawPtr(Box::new(Self::nameable_type(inner, types)?))),
            Type::ArrayView(elem) => Some(Type::ArrayView(Box::new(Self::nameable_type(elem, types)?))),
            Type::Union(members) => Some(Type::Union(
                members.iter().map(|m| Self::nameable_type(m, types)).collect::<Option<_>>()?,
            )),
            Type::None | Type::Unit | Type::Never | Type::Len(_) => Some(ty.clone()),
            // Not settled: nothing to name an instance by.
            Type::Var(_) | Type::Assoc { .. } | Type::Error => None,
        }
    }

    fn nameable_generic(
        head: &str,
        args: &[rask_types::GenericArg],
        types: &rask_check::TypeTable,
    ) -> Option<Type> {
        if head.is_empty() || args.is_empty() {
            return None;
        }
        let mut out = Vec::with_capacity(args.len());
        for arg in args {
            let rask_types::GenericArg::Type(inner) = arg;
            let named = Self::nameable_type(inner, types)?;
            out.push(rask_types::GenericArg::Type(Box::new(named)));
        }
        Some(Type::UnresolvedGeneric { name: head.to_string(), args: out })
    }

    /// The `message()` bodies an error out of `id` renders through
    /// (`Symbols::error_messages`), queued: `r!` and a `try` in a test call
    /// them, and nothing in the source names them.
    fn queue_error_messages(&mut self, id: NodeId) {
        let Some(typed) = self.typed else { return };
        let Some(result) = self.node_type(id) else { return };
        for call in self.symbols.error_messages(&result, &typed.types).unwrap_or_default() {
            if let crate::MessageCall::Direct(call) = call {
                self.enqueue(call.qualified, call.type_args);
            }
        }
    }

    /// The element `compare` a `sort()` on this receiver will be lowered to.
    ///
    /// `sort()` is `T: Comparable` (std.collections/SO3), so a Vec of
    /// aggregates is ordered by the element type's own `compare` — and MIR
    /// lowering decides that, after this pass. So the body is queued from here,
    /// the same way `r!` queues an error type's `message`.
    ///
    /// It used to arrive by accident: the bare-name widening enqueued every
    /// `compare` in the program, this one among them. Narrowing that took the
    /// accident away and `sort()` fell back to comparing raw bytes — the
    /// elements came out ordered by whichever field landed in the first eight
    /// (#1062).
    fn sort_comparator_fn(&self, recv_id: NodeId) -> Option<(String, Vec<TypeBinding>)> {
        let typed = self.typed?;
        let ty = self.node_type(recv_id)?;
        let ty = &ty;
        let elem = match typed.types.lang_args(ty, rask_types::LangItem::Vec)?.first()? {
            rask_types::GenericArg::Type(inner) => inner,
        };
        // Asked the way MIR asks (`method_on`), so a generic instance's
        // `compare` is queued at its arguments: `Bx<string>`'s, not `Bx`'s.
        let callee = Callee::Method {
            recv: Type::clone(elem),
            method: "compare".to_string(),
            package: None,
            body: typed.types.method_body(elem, "compare", None),
        };
        let call = self.symbols.method_call(&callee, Vec::new(), &typed.types)?;
        self.method_table.contains_key(&call.qualified).then_some((call.qualified, call.type_args))
    }

    /// A call that hands back a `Map` whose key compares through its own `eq`
    /// and `hash` — a struct, an enum, a `Vec` — needs both bodies, and nothing
    /// in the source calls them: the map does, from the runtime. So they're
    /// queued from here, and the names they were emitted under are recorded
    /// for lowering to take the addresses of (#1391). The same reason
    /// `sort_comparator_fn` exists.
    ///
    /// Every call is asked rather than only `Map.new`: a map comes out of
    /// `Map.from`, `with_capacity`, a generic constructor like `Set.new` whose
    /// body builds one, and whatever comes next. Lowering looks the record up
    /// where it builds a map, so a call that only passes one along costs a
    /// lookup nobody reads.
    fn note_map_key_fns(&mut self, id: NodeId) {
        let Some(typed) = self.typed else { return };
        let Some(ty) = self.node_type(id) else {
            return;
        };
        let ty = &ty;

        let key = typed.types.lang_args(ty, rask_types::LangItem::Map).and_then(|a| a.first());
        let Some(rask_types::GenericArg::Type(key)) = key else { return };
        let key = key.as_ref().clone();
        let Some(fns) = self.key_fns(&key) else { return };
        self.map_key_fns_here().insert(id, fns);
    }

    /// The `hash` and `eq` a map with this key calls, queued, or `None` when
    /// the key's bytes are its identity (an integer, a string, a link: the
    /// runtime has those).
    fn key_fns(&mut self, key: &Type) -> Option<crate::MapKeyFns> {
        let typed = self.typed?;
        let name_of = |reach: &mut Self, key: &Type, method: &str| -> Option<crate::FuncId> {
            match key {
                Type::Named(id) if matches!(
                    typed.types.get(*id),
                    Some(rask_types::TypeDef::Struct { .. } | rask_types::TypeDef::Enum { .. })
                ) => {
                    let qualified = format!("{}_{method}", rask_check::receiver_name(key, &typed.types)?);
                    if !reach.method_table.contains_key(&qualified) {
                        return None;
                    }
                    reach.enqueue(qualified, Vec::new())
                }
                // A tuple, optional or result key: the checker wrote its pair
                // as free functions (`TypedProgram::wrapper_fns`).
                Type::Tuple(_) | Type::Result { .. } => {
                    let fns = typed.wrapper_fns.iter().find(|w| &w.ty == key)?;
                    let name = if method == "hash" { fns.hash.clone()? } else { fns.eq.clone()? };
                    reach.enqueue(name, Vec::new())
                }
                Type::Generic { .. } if typed.types.is_lang(key, rask_types::LangItem::Vec) => {
                    let qualified = format!("Vec_{method}");
                    let bindings = reach.bindings_for(key, &qualified);
                    if bindings.is_empty() {
                        return None;
                    }
                    reach.enqueue(qualified, bindings)
                }
                // A generic struct or enum: its `hash` and `eq` at this
                // instance. Without them the runtime hashed the key's bytes,
                // so two equal keys holding separate heap strings missed.
                Type::Generic { base, .. } if matches!(
                    typed.types.get(*base),
                    Some(rask_types::TypeDef::Struct { .. } | rask_types::TypeDef::Enum { .. })
                ) => {
                    let qualified = format!("{}_{method}", rask_check::receiver_name(key, &typed.types)?);
                    if !reach.method_table.contains_key(&qualified) {
                        return None;
                    }
                    let bindings = reach.bindings_for(key, &qualified);
                    if bindings.is_empty() {
                        return None;
                    }
                    reach.enqueue(qualified, bindings)
                }
                _ => None,
            }
        };
        // A newtype key uses its own `hash` or `eq` when it writes one, and
        // otherwise what it wraps: it inherits `Equal` and `Hashable` and has
        // the same bytes, so the wrapped type's method works on it unchanged.
        // Without this a newtype over a `Vec` hashed the handle and never
        // found an equal key (#3164).
        let pick = |reach: &mut Self, method: &str| -> Option<crate::FuncId> {
            let mut key = key.clone();
            for _ in 0..=INSTANTIATION_LIMIT {
                let Some(wraps) = typed.types.newtype_wraps(&key) else { break };
                let own = rask_check::receiver_name(&key, &typed.types).map(|name| format!("{name}_{method}"));
                if let Some(qualified) = own.filter(|q| reach.method_table.contains_key(q)) {
                    let bindings = match key {
                        Type::Generic { .. } => reach.bindings_for(&key, &qualified),
                        _ => Vec::new(),
                    };
                    return reach.enqueue(qualified, bindings);
                }
                key = wraps;
            }
            name_of(reach, &key, method)
        };
        let hash = pick(self, "hash")?;
        let eq = pick(self, "eq")?;
        Some(crate::MapKeyFns { hash, eq })
    }

    /// Queue the field defaults a `json.decode` call may run, and record which
    /// method is which. Nothing in the source calls them: the decoder does,
    /// for a field the input leaves out (std.encoding/E20).
    fn note_decode_defaults(&mut self, id: NodeId) {
        let ty = self.node_type(id);
        let Some(Type::Result { ok, .. }) = ty else { return };
        let ok = ok.as_ref().clone();
        self.queue_decode_defaults(&ok, &mut HashSet::new());
    }

    /// The symbol of the method desugar wrote on type `id` as `method` (a
    /// decode default, a decode or encode adapter), found through the
    /// checker's record of the type's methods.
    fn generated_method(&self, id: rask_types::TypeId, method: &str) -> Option<String> {
        let typed = self.typed?;
        let decl = typed.types.method_body(&Type::Named(id), method, None)?;
        self.bound_symbols.get(&decl).cloned()
    }

    fn queue_decode_defaults(&mut self, ty: &Type, seen: &mut HashSet<Type>) {
        let Some(typed) = self.typed else { return };
        match ty {
            Type::Named(id) => {
                if !seen.insert(ty.clone()) {
                    return;
                }
                // A type that builds itself is built by its `generate`, and
                // its fields are that function's business.
                if typed.types.builds_claim_inputs(*id) {
                    let symbol = typed
                        .types
                        .method_body(ty, "generate", None)
                        .and_then(|decl| self.bound_symbols.get(&decl).cloned());
                    if let Some(symbol) = symbol {
                        if let Some(func) = self.enqueue(symbol, Vec::new()) {
                            self.claim_generators.insert(*id, func);
                        }
                    }
                    return;
                }
                // A type that decodes through its own `decode` is read as its
                // wire type and handed to the adapter; its fields aren't read.
                if let Some(custom) = typed.types.custom_decode(*id).cloned() {
                    if let Some(adapter) = self.generated_method(*id, rask_ast::decl::field_attrs::DECODE_ADAPTER) {
                        if let Some(adapter) = self.enqueue(adapter, Vec::new()) {
                            self.custom_decodes.insert(*id, crate::CustomDecodeFn { wire: custom.wire.clone(), adapter });
                        }
                    }
                    self.queue_decode_defaults(&custom.wire, seen);
                    return;
                }
                let fields = match typed.types.get(*id) {
                    Some(rask_types::TypeDef::Struct { fields, .. }) => fields,
                    // An enum's payloads are built too (claims only; a decode
                    // never reaches one).
                    Some(rask_types::TypeDef::Enum { variants, .. }) => {
                        for (_, payload) in variants.clone() {
                            for t in payload {
                                self.queue_decode_defaults(&t, seen);
                            }
                        }
                        return;
                    }
                    // A nominal type is built as its underlying type.
                    Some(rask_types::TypeDef::NominalAlias { underlying, .. }) => {
                        let underlying = underlying.clone();
                        self.queue_decode_defaults(&underlying, seen);
                        return;
                    }
                    _ => return,
                };
                for (field, field_ty) in fields {
                    let method = rask_ast::decl::field_attrs::decode_default_method(field);
                    if let Some(method) = self.generated_method(*id, &method) {
                        if let Some(f) = self.enqueue(method, Vec::new()) {
                            self.decode_defaults.insert((rask_layout::LayoutKey::of(*id), field.clone()), f);
                        }
                    }
                    self.queue_decode_defaults(field_ty, seen);
                }
            }
            // A field's or a wire type's own spelling of a declared type.
            Type::UnresolvedNamed(name) => {
                if let Some(id) = typed.types.get_type_id(name) {
                    self.queue_decode_defaults(&Type::Named(id), seen);
                }
            }
            Type::Generic { .. } => {
                if !seen.insert(ty.clone()) || !self.codec_enter(ty) {
                    return;
                }
                self.queue_decode_defaults_generic(ty, seen);
                self.codec_path.pop();
            }
            Type::UnresolvedGeneric { args, .. } => {
                for rask_types::GenericArg::Type(t) in args {
                    self.queue_decode_defaults(t, seen);
                }
            }
            // A claim builds either side of a `T or E`.
            Type::Result { ok, err } => {
                self.queue_decode_defaults(ok, seen);
                self.queue_decode_defaults(err, seen);
            }
            Type::Tuple(elems) => {
                for e in elems {
                    self.queue_decode_defaults(e, seen);
                }
            }
            _ => {}
        }
    }

    /// `queue_decode_defaults` for a generic type: its arguments, and a
    /// program's generic struct, enum or newtype at those arguments.
    fn queue_decode_defaults_generic(&mut self, ty: &Type, seen: &mut HashSet<Type>) {
        let Some(typed) = self.typed else { return };
        let Type::Generic { base, args } = ty else { return };
        for rask_types::GenericArg::Type(t) in args {
            self.queue_decode_defaults(t, seen);
        }
        // A program's generic struct or enum: its fields at these
        // arguments are built too.
        let Some(def) = typed.types.get(*base) else { return };
        let params = def.type_params();
        if params.is_empty() || params.len() != args.len() || typed.types.declared_by_stdlib(*base) {
            return;
        }
        let arg_tys: Vec<Type> = args.iter().map(|rask_types::GenericArg::Type(t)| t.as_ref().clone()).collect();
        let subst: HashMap<String, Type> = params.iter().cloned().zip(arg_tys.iter().cloned()).collect();
        let held: Vec<Type> = match def {
            rask_types::TypeDef::Struct { fields, .. } => {
                // Each field default at these arguments: the instance's
                // own, which the decoder calls for this layout.
                let bindings: Vec<TypeBinding> =
                    params.iter().zip(&arg_tys).map(|(p, t)| TypeBinding::new(p.clone(), t.clone())).collect();
                for (field, _) in fields {
                    let method = rask_ast::decl::field_attrs::decode_default_method(field);
                    if let Some(method) = self.generated_method(*base, &method) {
                        if let Some(instance) = self.enqueue(method, bindings.clone()) {
                            let key = rask_layout::LayoutKey { id: *base, args: arg_tys.clone() };
                            self.decode_defaults.insert((key, field.clone()), instance);
                        }
                    }
                }
                fields.iter().map(|(_, t)| t.clone()).collect()
            }
            rask_types::TypeDef::Enum { variants, .. } => variants.iter().flat_map(|(_, p)| p.iter().cloned()).collect(),
            // A newtype has no layout of its own: what it wraps, at
            // these arguments, is what gets built.
            rask_types::TypeDef::NominalAlias { .. } => {
                if let Some(wraps) = typed.types.newtype_wraps(ty) {
                    self.queue_decode_defaults(&wraps, seen);
                }
                return;
            }
            _ => return,
        };
        self.decoded_instances.push((*base, arg_tys));
        for t in held {
            self.queue_decode_defaults(&rask_check::substitute_type(&t, &subst), seen);
        }
    }

    /// Step an encode or decode walk into generic type `ty`. False, with the
    /// chain recorded, once one of the program's generic types is on the
    /// path more than `INSTANTIATION_LIMIT` times (CT68).
    ///
    /// Only the program's own generics count. A chain of different types,
    /// `S0` holding `Vec<S1>` holding `Vec<S2>` and so on, is finite however
    /// long it is, and counting every `Vec` on the way refused it. A stdlib
    /// generic can't grow by itself: growth comes back through a program
    /// type, `Gx` inside `Gx` inside `Gx`.
    fn codec_enter(&mut self, ty: &Type) -> bool {
        if self.too_deep.is_some() {
            return false;
        }
        let Some(typed) = self.typed else { return false };
        self.codec_path.push(ty.clone());
        let base = match ty {
            Type::Generic { base, .. } if !typed.types.declared_by_stdlib(*base) => *base,
            _ => return true,
        };
        let copies = self
            .codec_path
            .iter()
            .filter(|t| matches!(t, Type::Generic { base: b, .. } if *b == base))
            .count();
        if copies <= INSTANTIATION_LIMIT {
            return true;
        }
        self.too_deep = Some(self.codec_path.iter().map(|t| typed.types.display_type_names(t).to_string()).collect());
        self.codec_path.clear();
        false
    }

    /// A `json.encode` of `value` writes every type with its own `encode` that
    /// the value holds through that type's `__encode_json`, which nothing in the
    /// source calls: the encoder does. Queue each, and record which is which.
    fn note_json_encode(&mut self, id: NodeId, value: NodeId) {
        let Some(typed) = self.typed else { return };
        let is_encode = matches!(
            self.call_target(id),
            Some(Callee::Method { recv, method, .. })
                if matches!(method.as_str(), "encode" | "encode_pretty")
                    && rask_check::receiver_name(&recv, &typed.types).as_deref() == Some("json")
        );
        if !is_encode {
            return;
        }
        if let Some(ty) = self.node_type(value) {
            self.queue_custom_encodes(&ty, &mut HashSet::new());
        }
    }

    fn queue_custom_encodes(&mut self, ty: &Type, seen: &mut HashSet<Type>) {
        let Some(typed) = self.typed else { return };
        // A JsonValue held inside the value (a struct field, a `Vec` element,
        // a payload) is written by its Rask encoder, the same one a bare
        // `json.encode(v)` of it uses. Lowering names it there; nothing in
        // the source does (#1784).
        if typed.types.is_lang(ty, rask_types::LangItem::JsonValue) {
            if let Some(call) = self.symbols.json_value_encoder(false, &typed.types) {
                self.enqueue(call.qualified, call.type_args);
            }
            return;
        }
        match ty {
            Type::Named(id) => {
                if !seen.insert(ty.clone()) {
                    return;
                }
                // Written through its own `encode`: its fields aren't written,
                // and what `encode` returns is queued when the adapter runs.
                if typed.types.custom_encode(*id).is_some() {
                    if let Some(adapter) = self.generated_method(*id, rask_ast::decl::field_attrs::ENCODE_ADAPTER) {
                        if let Some(adapter) = self.enqueue(adapter, Vec::new()) {
                            self.custom_encodes.insert(*id, adapter);
                        }
                    }
                    return;
                }
                match typed.types.get(*id) {
                    Some(rask_types::TypeDef::Struct { fields, .. }) => {
                        for (_, field_ty) in fields.clone() {
                            self.queue_custom_encodes(&field_ty, seen);
                        }
                    }
                    Some(rask_types::TypeDef::Enum { variants, .. }) => {
                        for (_, payload) in variants.clone() {
                            for t in payload {
                                self.queue_custom_encodes(&t, seen);
                            }
                        }
                    }
                    // A newtype with no `encode` of its own is written as
                    // what it wraps (#2972).
                    Some(rask_types::TypeDef::NominalAlias { .. }) => {
                        if let Some(wraps) = typed.types.newtype_wraps(ty) {
                            self.queue_custom_encodes(&wraps, seen);
                        }
                    }
                    _ => {}
                }
            }
            Type::UnresolvedNamed(name) => {
                if let Some(id) = typed.types.get_type_id(name) {
                    self.queue_custom_encodes(&Type::Named(id), seen);
                }
            }
            Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => {
                // `type Tree<T> = Vec<Tree<T>>` holds itself.
                if !seen.insert(ty.clone()) || !self.codec_enter(ty) {
                    return;
                }
                for arg in args {
                    if let rask_types::GenericArg::Type(t) = arg {
                        self.queue_custom_encodes(t, seen);
                    }
                }
                if let Some(wraps) = typed.types.newtype_wraps(ty) {
                    self.queue_custom_encodes(&wraps, seen);
                }
                self.codec_path.pop();
            }
            Type::Result { ok, .. } => self.queue_custom_encodes(ok, seen),
            Type::Array { elem, .. } => self.queue_custom_encodes(elem, seen),
            Type::Tuple(elems) => {
                for e in elems {
                    self.queue_custom_encodes(e, seen);
                }
            }
            _ => {}
        }
    }

    /// Whether the `json.decode` call `id` builds a `JsonValue`: the ok side of
    /// its type, which is what lowering reads to choose `json.parse`.
    /// `json.decode<JsonValue>` lowers to a call to `json.parse` (same job,
    /// already written in Rask), so that body has to be reachable even though
    /// the source never names it. Any other `T` needs its decode defaults.
    ///
    /// Keyed on the checker's target, not on how the call was spelled: a
    /// syntactic `json.decode` test sat in one branch of the method-call walk,
    /// and a call that reached another branch, or `import json as j`, got a
    /// `json_parse` nobody compiled (#1435, #1600). Asked of the checker's type
    /// for the call too, as lowering asks it: the written argument is a
    /// spelling, and `json.JsonValue` didn't match one.
    fn note_json_decode(&mut self, id: NodeId) {
        let Some(typed) = self.typed else { return };
        let Some(decode) = self.call_target(id) else { return };
        let is_decode = matches!(
            &decode,
            Callee::Method { recv, method, .. }
                if method == "decode"
                    && rask_check::receiver_name(recv, &typed.types).as_deref() == Some("json")
        );
        if !is_decode {
            return;
        }
        if self.decodes_json_value(id) {
            if let Some(call) = self.symbols.json_parser(&decode, &typed.types) {
                self.enqueue(call.qualified, call.type_args);
            }
        } else {
            self.note_decode_defaults(id);
        }
    }

    /// `claims.input<T>` builds a `T` the way a decode would, so a field the
    /// wire form leaves out takes its default here too (type.claims/IN1).
    fn note_claim_input(&mut self, id: NodeId) {
        let Some(typed) = self.typed else { return };
        // `claims.input<T>`, and `Choices.make<T>()` in a generator, which
        // builds a `T` the same way.
        let is_input = match self.call_target(id) {
            Some(Callee::Method { recv, method, .. }) => {
                (method == "make" && typed.types.is_lang(&recv, rask_types::LangItem::Choices))
                    || (method == "input"
                        && rask_check::receiver_name(&recv, &typed.types).as_deref() == Some("claims"))
            }
            _ => false,
        };
        if !is_input {
            return;
        }
        let Some(ty) = self.node_type(id) else {
            return;
        };
        let ty = &ty;
        self.queue_decode_defaults(&ty, &mut HashSet::new());
        // A counterexample prints the input in its debug form.
        self.note_debug_parts(ty, &mut HashSet::new());
    }

    /// Queue the clones a closure's clone calls for a carried value of type
    /// `ty`. The closure's clone takes a tuple, optional, result or array
    /// apart and clones each part where it lies, so only the parts that
    /// declare a `clone` get one queued.
    fn note_capture_clone(&mut self, ty: &Type) {
        match ty {
            Type::Tuple(parts) => parts.iter().for_each(|p| self.note_capture_clone(p)),
            Type::Array { elem, .. } => self.note_capture_clone(elem),
            Type::Result { ok, err } => {
                self.note_capture_clone(ok);
                self.note_capture_clone(err);
            }
            _ => self.note_elem_clone(ty),
        }
    }

    /// Queue `ty`'s own `clone` for an array or `Vec.from` that clones each
    /// element through it, and record it by type for lowering
    /// (`MonoProgram::elem_clones`). An array element is walked into: its
    /// elements are cloned one by one too.
    fn note_elem_clone(&mut self, ty: &Type) {
        let Some(typed) = self.typed else { return };
        let ty = &typed.types.clone_as(ty);
        if let Type::Array { elem, .. } = ty {
            let elem = (**elem).clone();
            return self.note_elem_clone(&elem);
        }
        // A closure's clone is the runtime's copy, which lowering calls
        // itself (`clone_one`).
        if matches!(ty, Type::Fn { .. }) || !typed.types.clone_runs_program_code(ty) {
            return;
        }
        let key = typed.types.resolve_type_names(ty);
        if self.elem_clones.contains_key(&key) {
            return;
        }
        // A tuple or optional declares no `clone`: it runs the one the
        // checker wrote for it.
        if let Some(rask_check::WrapperMethod::Runs(sym)) = typed.wrapper_method(ty, "clone") {
            if let Some(call) = self.symbols.free_call(&Callee::Free(sym), Vec::new(), typed) {
                if let Some(f) = self.enqueue(call.qualified, call.type_args) {
                    self.elem_clones.insert(key, f);
                }
            }
            return;
        }
        let callee = Callee::Method {
            recv: ty.clone(),
            method: "clone".to_string(),
            package: None,
            body: typed.types.method_body(ty, "clone", None),
        };
        if let Some(call) = self.symbols.method_call(&callee, Vec::new(), &typed.types) {
            if let Some(f) = self.enqueue(call.qualified, call.type_args) {
                self.elem_clones.insert(key, f);
            }
        }
    }

    /// A derived debug renders a value part by part at compile time, and a
    /// part whose type writes its own `debug` renders through that body
    /// (std.fmt/G3, G6): `Wrap(p: custom)` for a `Wrap { p: Pt }` whose `Pt`
    /// has one. No call node names those bodies, so they're queued here and
    /// recorded by layout for lowering to call (#2420).
    ///
    /// `ty` is the whole value. It is walked the way lowering renders it:
    /// struct fields, enum payloads, and whatever a wrapper, tuple, array or
    /// container holds. A part that writes its own `debug` is its body's
    /// business from there, so the walk stops at it.
    fn note_debug_parts(&mut self, ty: &Type, seen: &mut HashSet<Type>) {
        let Some(typed) = self.typed else { return };
        if !seen.insert(ty.clone()) {
            return;
        }
        match ty {
            Type::Named(_) | Type::Generic { .. } => {
                let (id, args) = match ty {
                    Type::Named(id) => (*id, &[][..]),
                    Type::Generic { base, args } => (*base, args.as_slice()),
                    _ => unreachable!(),
                };
                let callee = Callee::Method {
                    recv: ty.clone(),
                    method: "debug".to_string(),
                    package: None,
                    body: typed.types.method_body(ty, "debug", None),
                };
                // Only a `debug` this instance has: `extend Bx<i64>`'s body
                // isn't a `Bx<string>`'s, which renders by its fields. The
                // checker already refused any `debug` that isn't
                // `func debug(self) -> string` (#2463).
                let usable = rask_check::reflect::instance_method(&typed.types, ty, "debug").is_some();
                let call = if usable { self.symbols.method_call(&callee, Vec::new(), &typed.types) } else { None };
                if let Some(call) = call {
                    if let Some(f) = self.enqueue(call.qualified, call.type_args) {
                        // Spelled by name, as lowering spells the type it
                        // renders, whichever way each side wrote it.
                        self.own_debugs.insert(typed.types.resolve_type_names(ty), f);
                    }
                    return;
                }
                for rask_types::GenericArg::Type(t) in args {
                    self.note_debug_parts(t, seen);
                }
                let held: Vec<Type> = match typed.types.get(id) {
                    Some(rask_types::TypeDef::Struct { type_params, fields, .. }) => {
                        let subst = rask_check::TypeTable::generic_field_subst(type_params, args);
                        fields.iter().map(|(_, t)| rask_check::TypeTable::substitute_generic_field(t, &subst)).collect()
                    }
                    Some(rask_types::TypeDef::Enum { type_params, variants, .. }) => {
                        let subst = rask_check::TypeTable::generic_field_subst(type_params, args);
                        variants
                            .iter()
                            .flat_map(|(_, p)| p.iter())
                            .map(|t| rask_check::TypeTable::substitute_generic_field(t, &subst))
                            .collect()
                    }
                    // A newtype with no `debug` of its own renders as what
                    // it wraps.
                    Some(rask_types::TypeDef::NominalAlias { .. }) => typed.types.newtype_wraps(ty).into_iter().collect(),
                    _ => return,
                };
                for t in held {
                    self.note_debug_parts(&t, seen);
                }
            }
            // A field's own spelling of a declared type.
            Type::UnresolvedNamed(name) => {
                if let Some(id) = typed.types.get_type_id(name) {
                    self.note_debug_parts(&Type::Named(id), seen);
                }
            }
            Type::UnresolvedGeneric { args, .. } => {
                for rask_types::GenericArg::Type(t) in args {
                    self.note_debug_parts(t, seen);
                }
            }
            Type::Result { ok, err } => {
                self.note_debug_parts(ok, seen);
                self.note_debug_parts(err, seen);
            }
            Type::Tuple(parts) | Type::Union(parts) => {
                for t in parts {
                    self.note_debug_parts(t, seen);
                }
            }
            Type::Array { elem, .. } => self.note_debug_parts(elem, seen),
            _ => {}
        }
    }

    fn decodes_json_value(&self, id: NodeId) -> bool {
        let Some(typed) = self.typed else { return false };
        let ty = self.node_type(id);
        match &ty {
            Some(rask_types::Type::Result { ok, .. }) => typed.types.is_lang(ok, rask_types::LangItem::JsonValue),
            _ => false,
        }
    }

    /// Is the checker's type for `id` the lang item `item`?
    fn node_is_lang(&self, id: NodeId, item: rask_types::LangItem) -> bool {
        let Some(typed) = self.typed else { return false };
        self.node_type(id).is_some_and(|ty| typed.types.is_lang(&ty, item))
    }

    /// Add a (name, type_args) pair to queue if not already seen
    /// What the checker dispatched a call to. A node in an instantiated copy
    /// has its own record, with the receiver already concrete; the generic
    /// body's record still names the type parameter. Reading only the latter
    /// is what widened `self[i].hash()` inside `Vec_hash$i64` to every `hash`
    /// there is, the generic `Vec_hash` among them, which then had no `T`.
    fn call_target(&self, id: NodeId) -> Option<rask_check::Callee> {
        match self.instance() {
            Some(inst) => inst.call_target(id),
            None => self.typed?.call_targets.get(&id).cloned(),
        }
    }

    /// The type of a node in the body being walked, at the instance being
    /// walked.
    fn node_type(&self, id: NodeId) -> Option<Type> {
        match self.instance() {
            Some(inst) => inst.node_type(id),
            None => self.typed?.node_types.get(&id).cloned(),
        }
    }

    /// The instance being walked, when it is one.
    fn instance(&self) -> Option<crate::Instance<'_>> {
        let typed = self.typed?;
        (!self.instance_args.is_empty())
            .then(|| crate::Instance::new(&self.instance_args, &self.instance_projections, typed))
    }


    /// The first value instance `key`'s body renders that no block renders
    /// at this instance, with the chain of instances that reached it and
    /// the call outside them that started it.
    fn render_without_body(&self, body: &Decl, key: &str) -> Option<crate::Unrendered> {
        let inst = self.instance()?;
        let (ty, at) = body_nodes_with_spans(body)
            .into_iter()
            .find_map(|(id, span)| inst.render_without_body(id).map(|ty| (ty, span)))?;
        let mut chain = Vec::new();
        // Up to where the chain was entered: an instance asked for at the
        // same types whatever its parent's are started its own.
        let entered = self.entered_at.get(key);
        let mut k = Some(key.to_string());
        while let Some(at) = k {
            chain.extend(self.shown.get(&at).cloned());
            k = self.demanded_by.get(&at).filter(|p| self.entered_at.get(*p) == entered).cloned();
        }
        chain.reverse();
        let ty = self.typed.map_or_else(|| ty.to_string(), |t| t.types.display_type_names(&ty).to_string());
        Some(crate::Unrendered { ty, at, chain, call: self.entered_at.get(key).copied() })
    }

    /// How many function ids were given out: the next free one.
    pub(crate) fn ids_given(&self) -> u32 {
        self.seen.len() as u32
    }

    /// The id of a vtable body the compiler writes for `ty`'s `method`
    /// (`WrittenSlot`), emitted as `symbol`.
    fn written_slot(&mut self, ty: &Type, method: &str, symbol: String) -> crate::FuncId {
        let id = self.new_id(symbol.clone());
        self.written_slots.push(crate::WrittenSlot { id, symbol, ty: ty.clone(), method: method.to_string(), reboxed: None });
        id
    }

    /// A fresh id for the instance emitted as `key`.
    fn new_id(&mut self, key: String) -> crate::FuncId {
        let id = crate::FuncId(self.seen.len() as u32);
        self.seen.insert(key, id);
        id
    }

    /// Queue `name` at `type_args` unless it is already, and give back the
    /// instance's id. `None` when the chain of generic instances has run too
    /// deep (CT68).
    fn enqueue(&mut self, name: String, type_args: Vec<TypeBinding>) -> Option<crate::FuncId> {
        // The size half of CT68: `Grow<T>` holding `Grow<(T, T)>` doubles its
        // argument each step, so memory ran out long before the depth limit
        // (`rask_types::INSTANTIATION_SIZE_LIMIT`). Asked before the name is
        // spelled out, which is as big as the type.
        if type_args.iter().any(|b| rask_types::past_size_limit(&b.ty)) {
            if self.too_deep.is_none() {
                let mut chain = Vec::new();
                let mut at = self.current.as_ref().map(|(k, _)| k.clone());
                while let Some(k) = at {
                    if let Some(shown) = self.shown.get(&k) {
                        chain.push(shown.clone());
                    }
                    at = self.demanded_by.get(&k).cloned();
                }
                chain.reverse();
                chain.push(format!("{}<…>", name));
                self.too_deep = Some(chain);
            }
            return None;
        }
        let key = mangle_name(&name, &type_args, self.typed.map(|t| &t.types));
        // A template instance written out as a plain function of its own
        // (`rask-template`) is that function: `gather$Moving`, not `gather`
        // at `Moving`, and `Box_names$Pair` for a method (ctrl.comptime/CT50).
        if !type_args.is_empty() && (self.fn_table.contains_key(&key) || self.method_table.contains_key(&key)) {
            return self.enqueue(key, Vec::new());
        }
        if let Some(id) = self.seen.get(&key) {
            return Some(*id);
        }
        // CT68: a generic instance demanded by a generic instance is one
        // step deeper in a chain; anything else starts a new one.
        if !type_args.is_empty() {
            let args: Vec<String> = type_args
                .iter()
                .map(|b| match self.typed {
                    Some(t) => t.types.display_type_names(&b.ty).to_string(),
                    None => b.ty.to_string(),
                })
                .collect();
            let shown = self.shown_name(&name, &type_args, &args);
            self.shown.insert(key.clone(), shown);
            let from_parent = || match &self.current {
                Some((parent, _)) if self.in_instance => self.entered_at.get(parent).copied(),
                _ => None,
            };
            let entered = match &self.site {
                Some(site) if !self.in_instance || !self.follows_instance(site) => Some(site.span),
                _ => from_parent(),
            };
            if let Some(at) = entered {
                self.entered_at.insert(key.clone(), at);
            }
        }
        let depth = match (&self.current, type_args.is_empty()) {
            (Some((parent, d)), false) => {
                self.demanded_by.insert(key.clone(), parent.clone());
                d + 1
            }
            _ => 0,
        };
        if depth > INSTANTIATION_LIMIT {
            if self.too_deep.is_none() {
                let mut chain = vec![key.clone()];
                let mut at = key.clone();
                while let Some(parent) = self.demanded_by.get(&at) {
                    chain.push(parent.clone());
                    at = parent.clone();
                }
                chain.reverse();
                // Only the generic links read as a chain; the root that
                // started it (`main`) is where it was reached from, not part
                // of it.
                let chain = chain.iter().filter_map(|k| self.shown.get(k).cloned()).collect();
                self.too_deep = Some(chain);
            }
            return None;
        }
        let id = self.new_id(key);
        self.queue.push_back(WorkItem { id, name, type_args, depth, stand_in: false });
        Some(id)
    }

    // --- AST visitors: find calls, enqueue discovered functions ---

    fn visit_stmt(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::Expr(e) | StmtKind::ComptimeIf(e) => self.visit_expr(e),
            StmtKind::Mut { init, .. } | StmtKind::Let { init, .. } => {
                self.visit_expr(init);
            }
            StmtKind::Assign { target, value, .. } => {
                self.visit_expr(target);
                self.visit_expr(value);
            }
            StmtKind::NamedArg { name, value } => {
                self.visit_expr(name);
                self.visit_expr(value);
            }
            StmtKind::Return(Some(e)) => self.visit_expr(e),
            StmtKind::Return(None) => {}
            StmtKind::While { cond, body, .. } => {
                self.visit_expr(cond);
                for s in body {
                    self.visit_stmt(s);
                }
            }
            StmtKind::For { iter, body, .. } => {
                // A range held in a value runs through its `as_sequence`, and
                // nothing in the source calls it (#2167). A range written in
                // the loop is a counter loop and needs no body.
                if !matches!(iter.kind, ExprKind::Range { .. }) {
                    if let (Some(typed), Some(ty)) = (self.typed, self.node_type(iter.id)) {
                        if let Some(call) = self.symbols.range_sequence(&ty, &typed.types) {
                            self.enqueue(call.qualified, call.type_args);
                        }
                    }
                }
                self.visit_expr(iter);
                for s in body {
                    self.visit_stmt(s);
                }
            }
            StmtKind::Loop { body, .. } => {
                for s in body {
                    self.visit_stmt(s);
                }
            }
            StmtKind::Ensure { body, catch_handler } => {
                for s in body {
                    self.visit_stmt(s);
                }
                if let Some((_param, handler)) = catch_handler {
                    for s in handler {
                        self.visit_stmt(s);
                    }
                }
            }
            StmtKind::WhileLet { expr, body, .. } => {
                self.visit_expr(expr);
                for s in body {
                    self.visit_stmt(s);
                }
            }
            StmtKind::Comptime(body) => {
                for s in body {
                    self.visit_stmt(s);
                }
            }
            StmtKind::ComptimeFor { iter, body, .. } => {
                self.visit_expr(iter);
                for s in body {
                    self.visit_stmt(s);
                }
            }
            StmtKind::MutTuple { init, .. }
            | StmtKind::LetTuple { init, .. } => {
                self.visit_expr(init);
            }
            StmtKind::LetPattern { init, else_branch, .. } => {
                self.visit_expr(init);
                if let Some(e) = else_branch {
                    self.visit_expr(e);
                }
            }
            StmtKind::Break { value: Some(e), .. } => self.visit_expr(e),
            StmtKind::Break { value: None, .. } | StmtKind::Continue(_) => {}
            StmtKind::Discard { .. } => {}
        }
    }

    /// An instance as a person reads it: `show<i64>`, and for a method the
    /// type it is called on, `Pair<i64>.show`, not the symbol `Pair_show`.
    /// `args` are `type_args` spelled out.
    fn shown_name(&self, name: &str, type_args: &[TypeBinding], args: &[String]) -> String {
        let method = self.method_table.get(name).map(|m| m.func.name.as_str());
        let (Some(owner), Some(method)) = (self.symbols.owners.get(name), method) else {
            return format!("{}<{}>", name, args.join(", "));
        };
        let spelled = |param: &str| type_args.iter().position(|b| b.param == param).map(|i| args[i].clone());
        let recv = owner.template.substitute(&|n| spelled(n).map(|s| TypeExpr::named(s.as_str())));
        let own: Vec<&str> = type_args
            .iter()
            .zip(args)
            .filter(|(b, _)| !owner.params.contains(&b.param))
            .map(|(_, a)| a.as_str())
            .collect();
        match own.is_empty() {
            true => format!("{recv}.{method}"),
            false => format!("{recv}.{method}<{}>", own.join(", ")),
        }
    }

    /// Visit `expr` as the innermost expression: what it queues is reached
    /// through it.
    fn visit_expr(&mut self, expr: &Expr) {
        let mut typed_by = vec![expr.id];
        match &expr.kind {
            // Not the callee: its recorded type is the generic function's
            // own signature, whose `T` is not the body's. What the call
            // picks for it is in the call's type arguments.
            ExprKind::Call { args, .. } => {
                typed_by.extend(args.iter().map(|a| a.expr.id));
            }
            ExprKind::MethodCall { object, args, .. } => {
                typed_by.push(object.id);
                typed_by.extend(args.iter().map(|a| a.expr.id));
            }
            _ => {}
        }
        let outer = self.site.replace(Site { span: expr.span, typed_by });
        self.visit_expr_within(expr);
        self.site = outer;
    }

    /// Whether what `site` queues depends on the instance being walked:
    /// some type recorded for it names one of the body's own parameters.
    /// A type the instance can't fill counts too, so a doubt keeps the
    /// caller's blame.
    fn follows_instance(&self, site: &Site) -> bool {
        let (Some(inst), Some(typed)) = (self.instance(), self.typed) else { return false };
        let moves = |t: &Type| inst.ty(t).as_ref() != Some(t);
        site.typed_by.iter().any(|id| {
            typed.node_types.get(id).is_some_and(moves)
                || typed.call_type_args.get(id).is_some_and(|args| args.iter().any(|b| moves(&b.ty)))
        })
    }

    fn visit_expr_within(&mut self, expr: &Expr) {
        // TR5: implicit coercion to `any Interface` (function arg, field, element)
        // with no written-out cast — the checker flags these by NodeId.
        if let Some(boxed) = self.interface_coercions.get(&expr.id).cloned() {
            self.mark_boxed_value(expr.id, &boxed);
        }
        if matches!(expr.kind, ExprKind::Call { .. } | ExprKind::MethodCall { .. }) {
            self.note_map_key_fns(expr.id);
            self.note_json_decode(expr.id);
            self.note_claim_input(expr.id);
        }
        // A map the fold computed is built where it's used: the name of a
        // `const` or a `comptime` block. Its key's `hash`/`eq` are found the
        // same way as for a call.
        if matches!(expr.kind, ExprKind::Ident(_) | ExprKind::Comptime { .. }) {
            self.note_map_key_fns(expr.id);
        }

        match &expr.kind {
            ExprKind::Call { func, args } => {
                // The checker said what the call runs: a function by its
                // symbol, or for `sleep(d)` after `import time.sleep` the
                // module's function (#1359). `make<i32>(2)`'s written
                // arguments are in `type_args_at` (#712). MIR resolves the
                // same call with the same `Symbols`.
                let type_args = self.type_args_at(expr.id);
                let resolved = match (self.typed, self.call_target(expr.id)) {
                    (Some(typed), Some(callee)) => self
                        .symbols
                        .free_call(&callee, type_args.clone(), typed)
                        .or_else(|| self.symbols.method_call(&callee, type_args, &typed.types)),
                    _ => None,
                };
                if let Some(call) = resolved {
                    self.enqueue(call.qualified, call.type_args);
                }
                // A name being called isn't a function value; anything else in
                // that position (a closure, a field holding one) is walked.
                if !matches!(func.kind, ExprKind::Ident(_) | ExprKind::GenericName { .. }) {
                    self.visit_expr(func);
                }
                for arg in args {
                    self.visit_expr(&arg.expr);
                }
            }
            ExprKind::MethodCall { object, method, args, .. } => {
                let type_args = self.type_args_at(expr.id);
                if let [arg] = args.as_slice() {
                    self.note_json_encode(expr.id, arg.expr.id);
                }

                // `json.encode(v)` where v is a JsonValue is `v.to_string()`,
                // the encoder in stdlib/json.rk. MIR asks
                // `Symbols::json_value_encoder` the same question; when only
                // lowering named it, nothing had queued the body and codegen
                // reported `Function not found: JsonValue_to_string`.
                if matches!(&object.kind, ExprKind::Ident(n) if n == "json")
                    && matches!(method.as_str(), "encode" | "encode_pretty")
                    && args.len() == 1
                    && self.node_is_lang(args[0].expr.id, rask_types::LangItem::JsonValue)
                {
                    let pretty = method == "encode_pretty";
                    if let Some(call) = self.typed.and_then(|t| self.symbols.json_value_encoder(pretty, &t.types)) {
                        self.enqueue(call.qualified, call.type_args);
                    }
                    for arg in args {
                        self.visit_expr(&arg.expr);
                    }
                    return;
                }

                // The checker said which declaration the call runs, and an
                // instance says it for a call on its type parameter. The
                // symbol is that declaration's; no name is built here.
                // `sort()` on a Vec of aggregates needs the element type's own
                // `compare`, and nothing in the source names it — see
                // `sort_comparator_fn`. Before either branch below, because a
                // `Vec` receiver resolves through the first one and a
                // still-generic one through the second.
                if method == "sort" {
                    if let Some((cmp, type_args)) = self.sort_comparator_fn(object.id) {
                        self.enqueue(cmp, type_args);
                    }
                }
                // A fixed array's clone calls each element's own clone where
                // that runs program code, and so does a `Vec` made from a held
                // array, through `Vec.clone` (type.generics/CL1). No call node
                // names either body.
                if method == "clone" && args.is_empty() {
                    if let Some(Type::Array { elem, .. }) = self.node_type(object.id) {
                        self.note_elem_clone(&elem);
                    }
                }
                let makes_vec = self
                    .node_type(expr.id)
                    .zip(self.typed)
                    .is_some_and(|(t, typed)| typed.types.is_lang(&t, rask_types::LangItem::Vec));
                if method == "from" && makes_vec {
                    if let [arg] = args.as_slice() {
                        let held = !matches!(arg.expr.kind, ExprKind::Array(_));
                        if let (true, Some(Type::Array { elem, .. }), Some(made)) =
                            (held, self.node_type(arg.expr.id), self.node_type(expr.id))
                        {
                            if self.typed.is_some_and(|t| t.types.clone_runs_program_code(&elem)) {
                                self.note_elem_clone(&made);
                            }
                        }
                    }
                }
                // `x.debug()` and `{x:debug}` (`x.__fmt(…)`, which the checker
                // records as `debug`) with no body of the type's own: the
                // derived rendering, whose parts may have one.
                if matches!(
                    self.call_target(expr.id),
                    Some(Callee::Method { method: m, body: None, .. }) if m == "debug"
                ) {
                    if let Some(ty) = self.node_type(object.id) {
                        self.note_debug_parts(&ty, &mut HashSet::new());
                    }
                }

                match self.call_target(expr.id) {
                    // A wrapper's method at an instance: the function the
                    // checker wrote for its type (`Instance::call_target`).
                    Some(callee @ Callee::Free(_)) => {
                        if let Some(call) = self.typed.and_then(|t| self.symbols.free_call(&callee, Vec::new(), t)) {
                            self.enqueue(call.qualified, call.type_args);
                        }
                    }
                    // `Vec.clone` and `Map.clone` where no element clone runs
                    // program code: MIR calls the runtime's copy instead
                    // (`TypeTable::clones_by_runtime_copy`), so the body isn't
                    // compiled.
                    Some(Callee::Method { body: Some(_), .. })
                        if method == "clone"
                            && self.typed.is_some_and(|t| {
                                self.node_type(object.id).is_some_and(|ty| t.types.clones_by_runtime_copy(&ty))
                            }) => {}
                    Some(callee @ Callee::Method { body: Some(_), .. }) => {
                        // A native has a declaration and no body to compile.
                        // MIR asks `Symbols::method_call` the same question.
                        if let Some(call) = self
                            .typed
                            .and_then(|t| self.symbols.method_call(&callee, type_args.clone(), &t.types))
                        {
                            self.enqueue(call.qualified, call.type_args);
                        }
                    }
                    // A union of error types switches on its member at run
                    // time, so each member's own body is reachable.
                    // MIR asks `Symbols::union_method_calls` the same question.
                    Some(callee @ Callee::Method { recv: Type::Union(_), body: None, .. }) => {
                        let calls = self.typed.and_then(|t| self.symbols.union_method_calls(&callee, &t.types));
                        for call in calls.unwrap_or_default() {
                            self.enqueue(call.qualified, call.type_args);
                        }
                    }
                    // A primitive's operation or a builtin the compiler lowers
                    // itself: nothing to generate.
                    Some(Callee::Method { body: None, .. }) => {}
                    // Not a method the checker dispatched: `Type.method()` on a
                    // type the checker routed elsewhere, or `pkg.func()`
                    // reaching another package's function by its own name.
                    _ => {
                        if let Some(name) = object.name() {
                            if self.package_modules.contains(name) {
                                self.enqueue(method.clone(), type_args.clone());
                            } else {
                                self.enqueue(format!("{}_{}", name, method), type_args.clone());
                            }
                        }
                    }
                }

                self.visit_expr(object);
                for arg in args {
                    self.visit_expr(&arg.expr);
                }
            }
            ExprKind::Binary { left, right, .. } => {
                self.visit_expr(left);
                self.visit_expr(right);
            }
            ExprKind::Unary { operand, .. } => {
                self.visit_expr(operand);
            }
            ExprKind::Block(stmts) => {
                for stmt in stmts {
                    self.visit_stmt(stmt);
                }
            }
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                self.visit_expr(cond);
                self.visit_expr(then_branch);
                if let Some(else_br) = else_branch {
                    self.visit_expr(else_br);
                }
            }
            ExprKind::IfLet {
                expr,
                then_branch,
                else_branch,
                ..
            } => {
                self.visit_expr(expr);
                self.visit_expr(then_branch);
                if let Some(else_br) = else_branch {
                    self.visit_expr(else_br);
                }
            }
            ExprKind::IsPattern { expr, .. } => {
                self.visit_expr(expr);
            }
            ExprKind::Match { scrutinee, arms } => {
                self.visit_expr(scrutinee);
                for arm in arms {
                    self.visit_expr(&arm.body);
                    if let Some(guard) = &arm.guard {
                        self.visit_expr(guard);
                    }
                }
            }
            ExprKind::Try { expr: e } => {
                // T20: a `try` in a test block ends that test rather than
                // propagating, and what it reports is the error's own
                // `message()`, which MIR resolves the same way. Only in a test
                // body: anywhere else the error goes to the caller.
                if self.in_test_body {
                    self.queue_error_messages(e.id);
                }
                // ER32: the error leaves boxed as the function's `any I`.
                if let Some(erased) = self.typed.and_then(|t| t.erased_try_errors.get(&expr.id)) {
                    let error = match self.instance() {
                        Some(inst) => inst.ty(&erased.error),
                        None => Some(erased.error.clone()),
                    };
                    if let Some(error) = error {
                        self.mark_boxed(error, &erased.boxed);
                    }
                }
                self.visit_expr(e)
            }
            ExprKind::Take { place: e } => self.visit_expr(e),
            ExprKind::Catch { value, ref clause } => {
                self.visit_expr(value);
                self.visit_expr(&clause.body);
            }
            ExprKind::IsPresent { expr: e, .. } => self.visit_expr(e),
            ExprKind::Unwrap { expr: e, message, .. } => {
                // ER15: `r!` panics *using* the error's `message()`, a body
                // nothing in the source names (#1009). Only when no custom
                // message was written: `r! "msg"` says what to print.
                match message {
                    Some(m) => self.visit_expr(m),
                    None => self.queue_error_messages(e.id),
                }
                self.visit_expr(e)
            }
            ExprKind::NullCoalesce { value, default } => {
                self.visit_expr(value);
                self.visit_expr(default);
            }
            ExprKind::Field { object, .. } => {
                // `fs.exists` named as a value reaches the module's function.
                let type_args = self.type_args_at(expr.id);
                if let Some(f) = self.typed.and_then(|t| self.symbols.function_value(expr.id, type_args, t)) {
                    self.enqueue(f.qualified, f.type_args);
                }
                self.visit_expr(object);
            }
            ExprKind::OptionalField { object, .. } => {
                self.visit_expr(object);
            }
            ExprKind::DynamicField { object, field_expr } => {
                self.visit_expr(object);
                self.visit_expr(field_expr);
            }
            ExprKind::Index { object, index } => {
                self.visit_expr(object);
                self.visit_expr(index);
            }
            ExprKind::StructLit { fields, spread, .. } => {
                for field in fields {
                    self.visit_expr(&field.value);
                }
                if let Some(s) = spread {
                    self.visit_expr(s);
                }
            }
            ExprKind::Array(elems) => {
                for elem in elems {
                    self.visit_expr(elem);
                }
            }
            ExprKind::ArrayRepeat { value, count } => {
                self.visit_expr(value);
                self.visit_expr(count);
            }
            ExprKind::Tuple(elems) => {
                for elem in elems {
                    self.visit_expr(elem);
                }
            }
            ExprKind::Range { start, end, .. } => {
                if let Some(s) = start {
                    self.visit_expr(s);
                }
                if let Some(e) = end {
                    self.visit_expr(e);
                }
            }
            ExprKind::Closure { body, .. } | ExprKind::Spawn { body, .. } => {
                // A carrying closure's clone clones what it carries, each
                // value through its own `clone` where that runs program code
                // (mem.closures/CV4). No call node names those bodies.
                let firsts: Vec<NodeId> = self
                    .typed
                    .and_then(|t| t.moved_captures.get(&expr.id))
                    .map(|caps| caps.iter().map(|(_, first)| *first).collect())
                    .unwrap_or_default();
                for id in firsts {
                    if let Some(ty) = self.node_type(id) {
                        self.note_capture_clone(&ty);
                    }
                }
                self.visit_expr(body);
            }
            ExprKind::Cast { expr: inner, .. } => {
                // TR5: `value as any Interface` boxes `value` — pull in the vtable's methods.
                if let Some(boxed) = self.typed.and_then(|t| t.interface_casts.get(&expr.id)).cloned() {
                    self.mark_boxed_value(inner.id, &boxed);
                }
                self.visit_expr(inner);
            }
            ExprKind::Convert { expr, .. } => self.visit_expr(expr),
            ExprKind::Unsafe { body } | ExprKind::Comptime { body }
            | ExprKind::Loop { body, .. } => {
                for s in body {
                    self.visit_stmt(s);
                }
            }
            ExprKind::UsingBlock { args, body, .. } => {
                for arg in args {
                    self.visit_expr(&arg.expr);
                }
                for s in body {
                    self.visit_stmt(s);
                }
            }
            ExprKind::WithAs { bindings, body } => {
                for binding in bindings {
                    self.visit_expr(&binding.source);
                    // A staged working copy is the payload's clone, which
                    // lowering calls where it runs program code. No call node
                    // names it.
                    if let ExprKind::MethodCall { method, args, .. } = &binding.source.kind {
                        if method == "staged" && args.is_empty() {
                            if let Some(payload) = self.node_type(binding.source.id) {
                                self.note_elem_clone(&payload);
                            }
                        }
                    }
                }
                for s in body {
                    self.visit_stmt(s);
                }
            }
            ExprKind::Select { arms, .. } => {
                for arm in arms {
                    self.visit_expr(&arm.body);
                }
            }
            ExprKind::Assert { condition, message }
            | ExprKind::Check { condition, message } => {
                // A failed comparison with no message shows both sides in
                // their debug form.
                if message.is_none() {
                    if let Some((left, right, _)) = condition.assert_comparison() {
                        for side in [left.id, right.id] {
                            if let Some(ty) = self.node_type(side) {
                                self.note_debug_parts(&ty, &mut HashSet::new());
                            }
                        }
                    }
                }
                self.visit_expr(condition);
                if let Some(msg) = message {
                    self.visit_expr(msg);
                }
            }
            // Leaves - no sub-expressions
            ExprKind::Int(..)
            | ExprKind::Float(..)
            | ExprKind::String(_) | ExprKind::StringInterp(_) | ExprKind::Bytes(_)
            | ExprKind::EmbedFile { .. }
            | ExprKind::Char(_)
            | ExprKind::Bool(_)
            | ExprKind::None
            | ExprKind::Type(_) => {}

            // A bare name that resolves to a function is a reference to it —
            // `http.serve(addr, handle)` passes the handler this way.
            // Treated as a leaf, the function was never marked reachable, so
            // nothing emitted it and MIR lowering reported the name as an
            // unresolved variable.
            ExprKind::Ident(_) | ExprKind::GenericName { .. } => {
                if let ExprKind::Ident(_) = &expr.kind {
                    self.reach_const(expr.id);
                }
                // A generic one is instantiated where it's named: the checker
                // recorded its type arguments under this node, the same as for
                // a call, and MIR reads the rewrite to point the function value
                // at that copy. Enqueuing one with no arguments produced a
                // call to the uninstantiated `T_greet` that nothing emits.
                let type_args = self.type_args_at(expr.id);
                if let Some(f) = self.typed.and_then(|t| self.symbols.function_value(expr.id, type_args, t)) {
                    self.enqueue(f.qualified, f.type_args);
                }
            }
        }
    }
}

/// Every expression and statement node of a declaration's body: what an
/// instance has records for.
pub(crate) fn body_nodes(decl: &Decl) -> Vec<NodeId> {
    body_nodes_with_spans(decl).into_iter().map(|(id, _)| id).collect()
}

/// `body_nodes`, with where each is written.
pub(crate) fn body_nodes_with_spans(decl: &Decl) -> Vec<(NodeId, rask_ast::Span)> {
    struct Collect(Vec<(NodeId, rask_ast::Span)>);
    impl rask_ast::rewrite::Rewrite for Collect {
        fn expr(&mut self, e: &mut rask_ast::expr::Expr) {
            self.0.push((e.id, e.span));
        }
        fn body(&mut self, b: &mut Vec<rask_ast::stmt::Stmt>) {
            self.0.extend(b.iter().map(|s| (s.id, s.span)));
        }
    }
    let mut c = Collect(Vec::new());
    rask_ast::rewrite::rewrite_decl(&mut decl.clone(), &mut c);
    c.0
}

/// A built-in type whose `to_string`, `eq` and `hash` the compiler writes, with no Rask
/// body to put in a vtable: the numbers, `bool`, `char` and `string`.
fn renders_builtin(ty: &Type) -> bool {
    matches!(
        ty,
        Type::Bool
            | Type::I8
            | Type::I16
            | Type::I32
            | Type::I64
            | Type::I128
            | Type::Isize
            | Type::U8
            | Type::U16
            | Type::U32
            | Type::U64
            | Type::U128
            | Type::Usize
            | Type::F32
            | Type::F64
            | Type::Char
            | Type::String
    )
}
