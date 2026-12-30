// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! The back half: mono → MIR → passes → codegen → object file.
//!
//! One copy for every entry point. `rask compile`, `rask build`, `rask test`,
//! `rask bench` and the MIR dumps each used to write this out themselves, and
//! the copies drifted: benchmarks never registered vtables, left module consts
//! out of lowering, and then fell back to the interpreter when either one
//! mattered (#1563). `rask mir` printed MIR from before the passes.

use std::collections::{BTreeMap, HashMap, HashSet};

use rask_ast::decl::{Decl, DeclKind};
use rask_ast::{Profile, Span};
use rask_diagnostics::{Diagnostic, Severity};
use rask_mir::{FuncId, Folded, MirFunction, MirType};
use rask_mono::MonoProgram;
use rask_check::TypedProgram;


/// Everything the back half reads. Nothing in it is changed.
pub struct BackEnd<'a> {
    pub mono: &'a MonoProgram,
    pub typed: &'a TypedProgram,
    pub decls: &'a [Decl],
    pub folded: &'a Folded,
    pub package_modules: &'a HashSet<String>,
    /// Every source file, by `Span::file_id`: panic locations, try origins,
    /// DWARF and where a C import's header is looked for.
    pub sources: &'a rask_ast::SourceMap,
}

impl<'a> BackEnd<'a> {
    pub fn of(
        result: &'a crate::CompileResult,
    ) -> Self {
        BackEnd {
            mono: &result.mono,
            typed: &result.typed,
            decls: &result.decls,
            folded: &result.folded,
            package_modules: &result.package_modules,
            sources: &result.sources,
        }
    }
}

/// What the object file starts at. The test and benchmark runners replace
/// `main`, and run the module consts' initializers themselves.
pub enum Entry<'a> {
    Main,
    /// `(display name, function name)`, from `extract_tests`.
    Tests(&'a [(String, String)]),
    /// `(display name, function name)`, from `extract_benchmarks`.
    Benches(&'a [(String, String)]),
    /// The claims a claims build runs (type.claims).
    Claims(&'a [rask_codegen::ClaimRun]),
    /// No entry: the module consts' initializers, each run on its own while
    /// compiling (`comptime_miri`).
    Comptime,
}

impl Entry<'_> {
    fn replaces_main(&self) -> bool {
        !matches!(self, Entry::Main)
    }
}

/// MIR as codegen sees it, after every pass.
pub struct Lowered {
    pub functions: Vec<MirFunction>,
    /// What the entry's runner calls, in the entry's order: each test,
    /// bench or claim case function. Empty for `main` and comptime.
    pub entries: Vec<FuncId>,
    /// What each function referred to before the passes ran: inlining
    /// folds a callee into its caller, and a walk of the result alone
    /// would lose that the caller depended on it.
    pub calls_as_lowered: HashMap<FuncId, Vec<FuncId>>,
    /// Each function's symbol as lowering made it, the ones the passes
    /// then dropped included.
    pub names: HashMap<FuncId, String>,
    /// The function running every module const's init thunk
    /// (`CONST_INIT_ALL_FN`): a runner replacing `main` calls it first.
    pub const_init_all: FuncId,
    /// The consts with an init thunk, by key, in the order they run.
    /// Comptime runs them one at a time and keeps to it.
    pub const_order: Vec<String>,
    pub pipeline: rask_mir::PipelineResult,
    /// Every layout's field types as MIR types, for codegen.
    pub field_types: rask_mir::FieldTypes,
    /// What each module const's slot holds, by const name.
    pub const_slots: HashMap<String, MirType>,
}

/// Lower to MIR and run the pass pipeline.
pub fn lower(input: &BackEnd, entry: &Entry) -> Result<Lowered, Vec<String>> {
    lower_then(input, entry, false, |ctx, functions, consts| {
        // Comptime runs before the ownership verdict, which reports a cycle
        // as E1037 at the consts themselves. Refusing here instead turned it
        // into "can't compute this at compile time" at whichever `comptime`
        // came first, and E1037 never showed.
        let order = if matches!(entry, Entry::Comptime) { consts.order } else { consts.ordered()? };
        run_passes(input, entry, ctx, functions, order)
    })
}

/// MIR as lowering made it, before any pass: each function's own locals and
/// statements, nothing inlined or freed yet. The ownership check reads this.
pub fn lower_unoptimized(input: &BackEnd, entry: &Entry) -> Result<Vec<MirFunction>, Vec<String>> {
    lower_then(input, entry, false, |_, functions, consts| {
        consts.ordered()?;
        Ok(functions)
    })
}

/// The order the module consts' init thunks run in, or the cycle that
/// leaves them none.
struct ConstInits {
    order: Vec<FuncId>,
    cycle: Option<crate::const_order::ConstCycle>,
}

impl ConstInits {
    fn ordered(self) -> Result<Vec<FuncId>, Vec<String>> {
        match self.cycle {
            Some(cycle) => Err(vec![cycle.message()]),
            None => Ok(self.order),
        }
    }
}

/// Lower every function, then hand the result, the context it was lowered
/// in and the consts' init order to `then`.
fn lower_then<R>(
    input: &BackEnd,
    entry: &Entry,
    stand_ins: bool,
    then: impl FnOnce(&rask_mir::lower::MirContext, Vec<MirFunction>, ConstInits) -> Result<R, Vec<String>>,
) -> Result<R, Vec<String>> {
    let all_mono_decls = mono_decls(input.mono, input.decls);
    let type_names = input.typed.types.type_name_map();
    let interface_methods = rask_check::interface_vtable_methods(&input.typed.types);
    let interface_take_self = rask_check::interface_take_self_methods(&input.typed.types);
    // A generic instance's body shares the original's nodes; what differs is
    // in its own records, which lowering enters per function.
    let records = rask_mono::NodeRecords::from_typed(input.typed);
    let mut ctx = rask_mir::lower::MirContext::new(
        input.typed,
        &input.mono.struct_layouts,
        &input.mono.enum_layouts,
        &records,
        &type_names,
    )
    .with_folded(input.folded)
    .with_package_modules(input.package_modules)
    .with_interface_methods(interface_methods)
    .with_interface_take_self(interface_take_self)
    .with_mono_calls(input.mono)
    .with_sources(input.sources);
    if matches!(entry, Entry::Comptime) {
        ctx = ctx.running_comptime();
    }

    let mut errors = Vec::new();
    let mut functions = Vec::new();

    // Measure the module-level const slots before anything references them.
    rask_mir::lower::MirLowerer::compute_const_slot_types(&all_mono_decls, &ctx);

    // A runner that replaces `main` doesn't get the init thunks `main` would
    // have carried, so they're lowered on their own and the runner calls them.
    // A program with no `main` (a file of tests, checked by `rask check`)
    // gets them the same way, so the ownership check still sees what each
    // const reads.
    if entry.replaces_main() || input.mono.entry.is_none() {
        match rask_mir::lower::MirLowerer::lower_const_init_thunks(&all_mono_decls, &ctx) {
            Ok(thunks) => functions.extend(thunks),
            Err(e) => errors.push(format!("MIR lowering const initializers: {}", e)),
        }
    }

    for slot in &input.mono.written_slots {
        match rask_mir::lower::MirLowerer::lower_written_slot(slot, &ctx) {
            Ok(fns) => functions.extend(fns),
            Err(e) => errors.push(format!("MIR lowering {}: {}", slot.symbol, e)),
        }
    }

    for mono_fn in &input.mono.functions {
        if mono_fn.stand_in && !stand_ins {
            continue;
        }
        ctx.enter_instance(mono_fn);
        match rask_mir::lower::MirLowerer::lower_instance(mono_fn, &all_mono_decls, &ctx) {
            Ok(fns) => functions.extend(fns),
            // WORKAROUND (#2165): lowering can't yet build every generic
            // body at an abstract `T` (`comptime for`, reflection, a value
            // whose type depends on `T` in ways lowering can't size). Such a
            // body is checked only at the instances callers make.
            Err(_) if mono_fn.stand_in => {}
            Err(e) => errors.push(format!("MIR lowering '{}': {}", mono_fn.name, e)),
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    let declared = module_const_keys(input.decls, input.typed);
    let (order, cycle) = crate::const_order::add_const_init_all(&mut functions, &ctx, &declared, input);
    then(&ctx, functions, ConstInits { order, cycle })
}

fn run_passes(
    input: &BackEnd,
    entry: &Entry,
    ctx: &rask_mir::lower::MirContext,
    mut functions: Vec<MirFunction>,
    const_init_order: Vec<FuncId>,
) -> Result<Lowered, Vec<String>> {
    let key_of: HashMap<FuncId, String> = ctx.const_init_fns().into_iter().map(|(key, id)| (id, key)).collect();
    let const_order: Vec<String> = const_init_order.iter().map(|id| key_of[id].clone()).collect();
    // A `@bits` field shares its storage unit; its stores become
    // read-modify-write before anything reasons about them.
    let target = ctx.target();
    rask_mir::bitfields::expand_stores(&mut functions, &input.mono.struct_layouts, target);

    // A captured scalar has to live in memory before SSA runs, or SSA builds
    // phis over a variable whose real home is a stack slot (#1038).
    // Which body each vtable slot can land in, for the passes that follow a
    // call through one to the body it reaches.
    let mut vtable_bodies = rask_mir::vtable_layout::VtableBodies::default();
    for ((_, boxed), vtable) in &input.mono.vtables {
        for slot in &vtable.slots {
            vtable_bodies.insert(&boxed.interface, &slot.method, slot.func);
        }
    }
    rask_mir::transform::addr_taken::run_all(&mut functions, target);
    for func in &mut functions {
        rask_mir::transform::ssa::construct(func);
    }

    rask_mir::dispatch_trace::report();
    rask_mir::fallback::report_coverage();

    let calls_as_lowered = functions.iter().map(|f| (f.id, referred_to(f, input))).collect();
    let names = functions.iter().map(|f| (f.id, f.name.clone())).collect();
    let field_types = ctx.field_types();
    let rack_holders = rask_mir::rack_holding_structs(&field_types);
    let copy_layouts = ctx.copy_layouts(&field_types);
    let const_init_all = ctx.const_init_all_fn();
    let entries = entry_fns(input.mono, entry)?;
    let outside_roots = outside_roots(input.mono, const_init_all, &const_init_order, &entries);
    // Monomorphization made each instance for a call. Lowering can fuse that
    // call away (`rows.skip(1).min_by_key(f)` becomes an index loop), and an
    // instance nobody names then isn't a root: alive, `Vec_skip`'s loop body
    // shared the `as_sequence` yield with a live `map` body and made it take
    // rows it was only lent.
    let made_for_calls = input.mono.functions.iter().map(|f| f.id).collect();
    let pipeline = rask_mir::PassManager::default_pipeline().run_with(
        &mut functions,
        rask_mir::transform::pass::PassContext {
            target,
            rack_holders,
            copy_layouts,
            field_types,
            const_init_order,
            vtable_bodies,
            outside_roots,
            made_for_calls,
            next_func: ctx.fresh_func(),
            ..Default::default()
        },
    );

    for func in &mut functions {
        rask_mir::transform::ssa::destruct(func);
    }
    // Local structs holding links forget their edges when their frame ends.
    // After SSA is gone, so the locals named are the ones that hold the bytes.
    rask_mir::link_holders::forget_local_links(&mut functions, target);
    if matches!(entry, Entry::Claims(_)) {
        rask_mir::transform::claim_steps::instrument(&mut functions);
    }
    // Last, so every pass before it reads `dst = src` as the copy it reasons
    // about; from here an assignment says whether it wraps.
    let shape_mismatches = rask_mir::assign_shapes::make_wraps_explicit(&mut functions);
    if !shape_mismatches.is_empty() {
        return Err(shape_mismatches
            .iter()
            .map(|m| format!(
                "MIR assignment in {m} — this is a compiler bug, not something \
                 the program did; please report it with the source that produced it"
            ))
            .collect());
    }

    // Every layout id has to name the layout it claims. One that doesn't sends
    // codegen walking another type's fields — the error then names a type the
    // program never mentions, and the version that doesn't error compares the
    // wrong bytes (#1062). Cheap: one walk of each function's locals.
    let mismatches = rask_mir::layout_check::check_layout_ids(
        &functions, &input.mono.struct_layouts, &input.mono.enum_layouts,
    );
    if !mismatches.is_empty() {
        return Err(mismatches
            .iter()
            .map(|m| format!(
                "MIR layout ids in '{}': {} — this is a compiler bug, not something \
                 the program did; please report it with the source that produced it",
                m.function, m.detail
            ))
            .collect());
    }

    Ok(Lowered { functions, entries, calls_as_lowered, names, const_init_all, const_order, pipeline, field_types: ctx.field_types(), const_slots: ctx.const_slot_types.borrow().clone() })
}

/// What `emit` produced besides the object file.
pub struct Emitted {
    /// The MIR analyses' findings, warnings included. An error among them
    /// means no object was written.
    pub diagnostics: Vec<Diagnostic>,
    /// Failures that aren't diagnostics: a lowering or codegen error.
    pub errors: Vec<String>,
}

impl Emitted {
    pub fn succeeded(&self) -> bool {
        self.errors.is_empty() && !self.diagnostics.iter().any(|d| d.severity == Severity::Error)
    }
}

/// Compile to an object file at `obj_path`.
pub fn emit(
    input: &BackEnd,
    entry: &Entry,
    target: Option<&str>,
    profile: &Profile,
    obj_path: &str,
) -> Emitted {
    match lower(input, entry) {
        Ok(lowered) => emit_lowered(input, entry, lowered, target, profile, obj_path),
        Err(errors) => Emitted { diagnostics: Vec::new(), errors },
    }
}

/// `emit`, from MIR the caller already lowered and looked at.
pub fn emit_lowered(
    input: &BackEnd,
    entry: &Entry,
    lowered: Lowered,
    target: Option<&str>,
    profile: &Profile,
    obj_path: &str,
) -> Emitted {
    let mut diagnostics = Vec::new();
    let sink = Sink::Object { target, obj_path };
    let errors = match emit_inner(input, entry, lowered, profile, sink, &mut diagnostics) {
        Ok(()) => Vec::new(),
        Err(errors) => errors,
    };
    Emitted { diagnostics, errors }
}

/// The functions the entry's runner calls, in its order. A test, bench or
/// claim case function is a root package top-level function monomorphization
/// seeded by name.
fn entry_fns(mono: &MonoProgram, entry: &Entry) -> Result<Vec<FuncId>, Vec<String>> {
    let names: Vec<&str> = match entry {
        Entry::Main | Entry::Comptime => Vec::new(),
        Entry::Tests(runs) | Entry::Benches(runs) => runs.iter().map(|(_, f)| f.as_str()).collect(),
        Entry::Claims(runs) => runs.iter().map(|c| c.fn_name.as_str()).collect(),
    };
    names
        .into_iter()
        .map(|name| {
            mono.entries.get(name).copied().ok_or_else(|| {
                vec![format!("the runner's entry `{name}` was never instantiated — this is a compiler bug")]
            })
        })
        .collect()
}

/// The functions something other than the program's own calls runs: the
/// entry points monomorphization started from, what the runner replacing
/// `main` calls, the const init function, and every function codegen or the
/// runtime reaches through a table rather than a call (vtable slots, map key
/// and codec functions).
fn outside_roots(
    mono: &MonoProgram,
    const_init_all: FuncId,
    const_init_order: &[FuncId],
    entries: &[FuncId],
) -> HashSet<FuncId> {
    let mut roots: HashSet<FuncId> = mono.roots.iter().copied().collect();
    roots.extend(entries.iter().copied());
    roots.insert(const_init_all);
    // Comptime and a `comptime` caller run one const's thunk by name, so each
    // stays even when inlining folds it into the init-all function.
    roots.extend(const_init_order.iter().copied());
    roots.extend(mono.vtables.values().flat_map(|vt| vt.slots.iter().filter_map(|s| s.func)));
    roots.extend(mono.map_key_fns.values().flat_map(|k| [k.hash, k.eq]));
    roots.extend(mono.decode_defaults.values().copied());
    roots.extend(mono.claim_generators.values().copied());
    roots.extend(mono.custom_decodes.values().map(|d| d.adapter));
    roots.extend(mono.custom_encodes.values().copied());
    roots
}

/// Every function `root` can reach, by symbol, in symbol order: what it
/// calls, takes the address of, or builds a closure or ensure hook from,
/// before the passes or after; and the methods of any interface object it
/// boxes. A claim's verdict depends on these and on nothing else the program
/// holds (type.claims/D4).
///
/// Each comes with its body as codegen sees it, or `None` for one inlining
/// folded into its callers and the passes then dropped: its code is in a
/// body that is here, and the name still says the claim reaches its source.
pub fn reached_from<'f>(
    lowered: &'f Lowered,
    input: &BackEnd,
    root: FuncId,
) -> BTreeMap<String, Option<&'f MirFunction>> {
    let by_id: HashMap<FuncId, &MirFunction> = lowered.functions.iter().map(|f| (f.id, f)).collect();
    let mut seen = HashSet::new();
    let mut reached = BTreeMap::new();
    let mut queue = vec![root];
    while let Some(id) = queue.pop() {
        if !seen.insert(id) {
            continue;
        }
        let f = by_id.get(&id).copied();
        if let Some(as_lowered) = lowered.calls_as_lowered.get(&id) {
            queue.extend(as_lowered.iter().copied());
        } else if f.is_none() {
            continue;
        }
        if let Some(f) = f {
            queue.extend(referred_to(f, input));
            queue.extend(f.unwind_glue);
        }
        if let Some(name) = lowered.names.get(&id) {
            reached.insert(name.clone(), f);
        }
    }
    reached
}

/// `reached` as text that survives renumbering: each reached function's MIR
/// with every function id replaced by its name's position in `reached`.
/// Ids are handed out in declaration order, so a function added anywhere
/// shifts the ids of everything after it; a fingerprint of the raw text
/// would change with it.
pub fn reached_text(lowered: &Lowered, reached: &BTreeMap<String, Option<&MirFunction>>) -> Vec<(String, Option<String>)> {
    use rask_mir::{Callee, MirRValue, MirStmtKind};
    let position: HashMap<&str, u32> = reached.keys().enumerate().map(|(i, n)| (n.as_str(), i as u32)).collect();
    let stable: HashMap<FuncId, FuncId> = lowered
        .names
        .iter()
        .filter_map(|(id, name)| Some((*id, FuncId(*position.get(name.as_str())?))))
        .collect();
    let renumber = |id: &mut FuncId| {
        if let Some(s) = stable.get(id) {
            *id = *s;
        }
    };
    reached
        .iter()
        .map(|(name, f)| {
            let text = f.map(|f| {
                let mut f = f.clone();
                renumber(&mut f.id);
                if let Some(g) = &mut f.unwind_glue {
                    renumber(g);
                }
                for stmt in f.blocks.iter_mut().flat_map(|b| &mut b.statements) {
                    match &mut stmt.kind {
                        MirStmtKind::Call { func, .. } => {
                            if let Callee::Func(id) = &mut func.callee {
                                renumber(id);
                            }
                        }
                        MirStmtKind::Assign { rvalue: MirRValue::FuncAddr(Callee::Func(id)), .. } => renumber(id),
                        MirStmtKind::ClosureCreate { func, .. } => renumber(func),
                        MirStmtKind::EnsureHookRegister { thunk, .. } => renumber(thunk),
                        _ => {}
                    }
                }
                f.to_string()
            });
            (name.clone(), text)
        })
        .collect()
}

/// The program functions `f` names: calls, addresses taken, closures and
/// ensure hooks built, and the vtable methods of interface objects it boxes.
fn referred_to(f: &MirFunction, input: &BackEnd) -> Vec<FuncId> {
    use rask_mir::{MirRValue, MirStmtKind};
    let mut out = Vec::new();
    let mut vtables_by_name: Option<HashMap<&str, &rask_mono::VTable>> = None;
    for stmt in f.blocks.iter().flat_map(|b| &b.statements) {
        match &stmt.kind {
            MirStmtKind::Call { func, .. } => out.extend(func.func_id()),
            MirStmtKind::Assign { rvalue: MirRValue::FuncAddr(callee), .. } => out.extend(callee.func()),
            MirStmtKind::ClosureCreate { func, .. } => out.push(*func),
            MirStmtKind::EnsureHookRegister { thunk, .. } => out.push(*thunk),
            MirStmtKind::InterfaceBox { vtable_name, .. } | MirStmtKind::InterfaceLend { vtable_name, .. } => {
                let vtables = vtables_by_name.get_or_insert_with(|| {
                    input.mono.vtables.values().map(|vt| (vt.name.as_str(), vt)).collect::<HashMap<_, _>>()
                });
                if let Some(vt) = vtables.get(vtable_name.as_str()) {
                    out.extend(vt.slots.iter().filter_map(|slot| slot.func));
                }
            }
            _ => {}
        }
    }
    out
}

/// Where `emit_inner` puts the program: an object file, or IR for the
/// interpreter.
enum Sink<'a> {
    Object { target: Option<&'a str>, obj_path: &'a str },
    Interp(&'a mut Option<Interp>),
}

/// A program for the interpreter (`rask-miri`).
pub struct Interp {
    pub program: rask_codegen::ClifProgram,
    /// C the program calls that isn't in any library: the wrappers for its
    /// variadic, macro and inline calls (`companion_sources` natively). For
    /// the host, to be compiled into a library loaded beside the program.
    pub c_companions: Vec<String>,
    /// What each module const's slot holds, by const name.
    pub const_slots: HashMap<String, MirType>,
    /// The consts with an init thunk, by key, in the order they must run.
    pub const_order: Vec<String>,
}

/// The program as Cranelift IR, for the interpreter (`rask-miri`), with the
/// MIR analyses' findings. None when one of those is an error.
pub fn emit_interp(
    input: &BackEnd,
    entry: &Entry,
    profile: &Profile,
) -> (Option<Interp>, Emitted) {
    let lowered = match lower(input, entry) {
        Ok(lowered) => lowered,
        Err(errors) => return (None, Emitted { diagnostics: Vec::new(), errors }),
    };
    let mut diagnostics = Vec::new();
    let mut program = None;
    let errors = match emit_inner(input, entry, lowered, profile, Sink::Interp(&mut program), &mut diagnostics) {
        Ok(()) => Vec::new(),
        Err(errors) => errors,
    };
    (program, Emitted { diagnostics, errors })
}

fn emit_inner(
    input: &BackEnd,
    entry: &Entry,
    lowered: Lowered,
    profile: &Profile,
    sink: Sink,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(), Vec<String>> {
    let Lowered { mut functions, entries, const_init_all, const_order, pipeline, field_types, const_slots, .. } = lowered;
    let has_errors = pipeline.diagnostics.iter().any(|d| d.severity == Severity::Error);
    diagnostics.extend(pipeline.diagnostics);
    if has_errors {
        return Ok(());
    }
    if functions.is_empty() && matches!(entry, Entry::Main) {
        return Err(vec!["no functions to compile".to_string()]);
    }

    let mut codegen = match &sink {
        Sink::Object { target: Some(t), .. } => rask_codegen::CodeGenerator::new_with_target(t, profile.clone()),
        Sink::Object { target: None, .. } => rask_codegen::CodeGenerator::new(profile.clone()),
        Sink::Interp(_) => rask_codegen::CodeGenerator::new_for_interp(profile.clone()),
    }
    .map_err(|e| vec![format!("codegen init: {}", e)])?;
    let fail = |e: rask_codegen::CodegenError| vec![e.to_string()];

    codegen.declare_runtime_functions().map_err(fail)?;
    codegen.declare_stdlib_functions().map_err(fail)?;
    let mut extern_sigs: Vec<_> = input.decls.iter().filter_map(|d| match &d.kind {
        // A C macro is no symbol; its calls are routed below (PP4).
        DeclKind::Extern(e) if rask_ast::attr::c_macro(&e.attrs).is_some() => None,
        DeclKind::Extern(e) => {
            let (param_types, ret_ty) = extern_sig(d, input.typed);
            Some(rask_codegen::ExternFuncSig {
                name: e.name.clone(),
                link_name: Some(match crate::c_import::inline_header(e) {
                    Some(_) => rask_c_parse::shim::wrapper_symbol(&e.c_symbol()),
                    None => e.c_symbol(),
                }),
                param_types,
                ret_ty,
            })
        }
        _ => None,
    }).collect();
    let variadic = crate::variadic::route_calls(&mut functions, input.decls, input.typed)?;
    extern_sigs.extend(variadic.iter().map(|w| w.sig.clone()));
    let macros = crate::c_macros::route_calls(&mut functions, &input.typed.types)?;
    extern_sigs.extend(macros.plain.iter().map(|w| w.sig.clone()));
    extern_sigs.extend(macros.with_header.iter().map(|(_, w)| w.sig.clone()));
    // Only the externs the program reaches. A header declares far more than
    // a program calls, and each declared import is a symbol the link must
    // find: some of a header's functions exist only on other platforms, or
    // in a library the program never links.
    let reached = reached_symbols(&functions);
    extern_sigs.retain(|s| reached.contains(&s.name));
    let target = match &sink {
        Sink::Object { target, .. } => *target,
        Sink::Interp(_) => None,
    };
    let mut companions = vec![
        ("va".to_string(), variadic.iter().map(|w| w.source.as_str()).collect::<String>()),
        ("macro".to_string(), macros.plain.iter().map(|w| w.source.as_str()).collect::<String>()),
    ];
    companions.extend(header_companions(input, target, &macros.with_header)?);
    companions.retain(|(_, src)| !src.is_empty());
    codegen.declare_extern_functions(&extern_sigs, &input.mono.struct_layouts).map_err(fail)?;
    codegen.declare_functions(input.mono, &functions).map_err(fail)?;
    codegen.register_strings(&functions).map_err(fail)?;
    codegen.register_comptime_globals(&input.folded.data).map_err(fail)?;
    codegen.register_const_slots(&functions).map_err(fail)?;

    // Panic locations and try origins read the sources in every build; the
    // DWARF tables are codegen's call, by build mode.
    codegen.set_sources(input.sources.clone()).map_err(fail)?;
    codegen.set_inline_regions(pipeline.inline_regions);
    codegen.set_inline_sites(pipeline.inline_sites);
    codegen.set_field_types(field_types).map_err(fail)?;

    let vtables = collect_vtables(&functions, input.mono);
    if !vtables.is_empty() {
        codegen.register_vtables(&vtables).map_err(fail)?;
    }

    let mut errors = Vec::new();
    for mir_fn in &functions {
        if let Err(e) = codegen.gen_function(mir_fn) {
            errors.push(format!("codegen '{}': {}", mir_fn.name, e));
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }

    let named = |runs: &[(String, String)]| -> Vec<(String, FuncId)> {
        runs.iter().zip(&entries).map(|((display, _), id)| (display.clone(), *id)).collect()
    };
    match entry {
        Entry::Main | Entry::Comptime => {}
        Entry::Tests(tests) => codegen
            .gen_test_runner(&named(tests), const_init_all)
            .map_err(|e| vec![format!("test runner: {}", e)])?,
        Entry::Benches(benches) => codegen
            .gen_benchmark_runner(&named(benches), const_init_all)
            .map_err(|e| vec![format!("benchmark runner: {}", e)])?,
        Entry::Claims(claims) => {
            let claims: Vec<_> = claims.iter().zip(&entries).map(|(c, id)| (c, *id)).collect();
            codegen
                .gen_claim_runner(&claims, const_init_all)
                .map_err(|e| vec![format!("claim runner: {}", e)])?
        }
    }

    match sink {
        Sink::Object { obj_path, .. } => {
            codegen.emit_object(obj_path).map_err(|e| vec![format!("emit object: {}", e)])?;
            // Stale companions from an earlier build go; the set changes with
            // the headers a program's macro calls need.
            for stale in companion_sources(std::path::Path::new(obj_path)) {
                let _ = std::fs::remove_file(stale);
            }
            for (kind, src) in companions {
                let path = format!("{}.{}.c", obj_path, kind);
                std::fs::write(&path, src).map_err(|e| vec![format!("writing {}: {}", path, e)])?;
            }
            Ok(())
        }
        Sink::Interp(out) => {
            *out = Some(Interp {
                program: codegen.finish_interp().map_err(fail)?,
                c_companions: companions.into_iter().map(|(_, src)| src).collect(),
                const_slots,
                const_order,
            });
            Ok(())
        }
    }
}

/// The C companions that need headers: `inline`, wrappers for a header's
/// inline functions (struct.c-interop/IN2), and `macro<N>`, a header set's
/// macro calls.
///
/// Each its own file, apart from the variadic wrappers: those declare the C
/// functions they call without the headers, which a header's own
/// declaration would contradict.
fn header_companions(
    input: &BackEnd,
    target: Option<&str>,
    macros: &[(Vec<String>, crate::variadic::Wrapper)],
) -> Result<Vec<(String, String)>, Vec<String>> {
    let (arch, os) = match target {
        Some(t) => rask_codegen::targets::arch_and_os(t).map_err(|e| vec![e])?,
        None => (std::env::consts::ARCH.to_string(), std::env::consts::OS.to_string()),
    };
    let dirs: HashMap<u16, std::path::PathBuf> = input
        .sources
        .files()
        .filter_map(|(id, f)| Some((id, std::path::Path::new(&f.name).parent()?.to_path_buf())))
        .collect();
    let cx = crate::c_import::Context { source_dirs: &dirs, arch: &arch, os: &os };
    let mut out = vec![("inline".to_string(), crate::c_import::inline_wrappers(input.decls, &cx)?.unwrap_or_default())];
    // A C macro that reads memory or calls into C: compiled with its header,
    // which its call is made through (struct.c-interop/PP4), after those of
    // the structs it's handed. One file per set of headers, so two headers'
    // macros of the same name each mean their own.
    let mut by_header: BTreeMap<Vec<std::path::PathBuf>, String> = BTreeMap::new();
    let mut errors = Vec::new();
    let mut includes: HashMap<std::path::PathBuf, HashSet<std::path::PathBuf>> = HashMap::new();
    for (headers, w) in macros {
        let mut paths = Vec::new();
        for header in headers {
            match crate::c_import::find_header(header, &cx) {
                Ok(path) if !paths.contains(&path) => paths.push(path),
                Ok(_) => {}
                Err(msg) => errors.push(format!("the header `{}`, which its C macros are compiled with, isn't found: {}", header, msg)),
            }
        }
        // A header another one on the list includes already comes with it.
        // Included a second time, one without an include guard redefines
        // everything in it.
        for p in &paths {
            if !includes.contains_key(p) {
                let found = crate::c_import::included_files(p, &cx).unwrap_or_default();
                includes.insert(p.clone(), found);
            }
        }
        let brought_in = |p: &std::path::PathBuf| {
            paths.iter().any(|q| q != p && includes[q].contains(p) && !includes[p].contains(q))
        };
        let paths: Vec<std::path::PathBuf> = paths.iter().filter(|p| !brought_in(p)).cloned().collect();
        let src = by_header.entry(paths.clone()).or_insert_with(|| {
            paths.iter().map(|p| format!("#include \"{}\"\n", p.display())).collect()
        });
        src.push_str(&w.source);
    }
    if !errors.is_empty() {
        errors.sort();
        errors.dedup();
        return Err(errors);
    }
    out.extend(by_header.into_values().enumerate().map(|(i, src)| (format!("macro{}", i), src)));
    Ok(out)
}

/// The C files beside an object, `<obj>.<kind>.c`: wrappers for a header's
/// inline functions, for variadic calls and for macro calls. The link step
/// compiles each with the object.
pub fn companion_sources(obj: &std::path::Path) -> Vec<std::path::PathBuf> {
    let Some(name) = obj.file_name().and_then(|n| n.to_str()) else { return Vec::new() };
    let dir = match obj.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => std::path::Path::new("."),
    };
    let prefix = format!("{}.", name);
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut found: Vec<std::path::PathBuf> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".c")))
        .map(|e| obj.with_file_name(e.file_name()))
        .collect();
    found.sort();
    found
}

/// Every C symbol a call or a function address in `functions` names.
fn reached_symbols(functions: &[MirFunction]) -> HashSet<String> {
    let mut names = HashSet::new();
    for f in functions {
        for block in &f.blocks {
            for stmt in &block.statements {
                match &stmt.kind {
                    rask_mir::MirStmtKind::Call { func, .. } => {
                        names.extend(func.callee.symbol().map(str::to_string));
                    }
                    rask_mir::MirStmtKind::Assign { rvalue: rask_mir::MirRValue::FuncAddr(callee), .. } => {
                        names.extend(callee.symbol().map(str::to_string));
                    }
                    _ => {}
                }
            }
        }
    }
    names
}

/// Mono's function bodies under their mangled names, with the externs and
/// module consts lowering resolves names against.
fn mono_decls(mono: &MonoProgram, decls: &[Decl]) -> Vec<Decl> {
    let mut all: Vec<_> = mono.functions.iter().map(|f| {
        let mut decl = f.body.clone();
        if let DeclKind::Fn(ref mut fn_decl) = decl.kind {
            fn_decl.name = f.name.clone();
        }
        decl
    }).collect();
    all.extend(decls.iter()
        .filter(|d| matches!(&d.kind, DeclKind::Extern(_) | DeclKind::Const(_)))
        .cloned());
    all
}

/// Module-level constants' keys (`rask_mir::lower::const_key`) in
/// declaration order — the order their init thunks have to run in, since a
/// later const can read an earlier one.
fn module_const_keys(decls: &[Decl], typed: &TypedProgram) -> Vec<String> {
    decls.iter()
        .filter_map(|d| match &d.kind {
            DeclKind::Const(c) => Some(rask_mir::lower::const_key(&typed.link_symbols, d, c)),
            _ => None,
        })
        .collect()
}

/// An extern's parameter types and result (`None` for none) as C sees them,
/// from the checker's signature: what the C ABI classifier finds a struct
/// argument's layout by, and what codegen declares a scalar with. A type the
/// checker couldn't resolve is `Error`, which crosses as a word.
pub(crate) fn extern_sig(decl: &Decl, typed: &TypedProgram) -> (Vec<rask_types::Type>, Option<rask_types::Type>) {
    let sig = typed.extern_sigs.get(&decl.id).expect("the checker records every extern's signature");
    let params = sig.params.iter().map(|(_, t)| c_abi_type(t.clone(), &typed.types)).collect();
    let ret = (sig.ret != rask_types::Type::Unit).then(|| c_abi_type(sig.ret.clone(), &typed.types));
    (params, ret)
}

/// A nominal `type Meters = f64` is `Meters` to the checker and a `double` to
/// C, so it's handed down as what it wraps: codegen has no type table to look
/// through it with, and sent it across as an integer, which put a `double`
/// result in the wrong register (#1858).
pub(crate) fn c_abi_type(mut ty: rask_types::Type, types: &rask_check::TypeTable) -> rask_types::Type {
    // A newtype may wrap another newtype; a declaration can't wrap itself.
    for _ in 0..32 {
        let rask_types::Type::Named(id) = &ty else { break };
        let Some(rask_types::TypeDef::NominalAlias { type_params, underlying, .. }) = types.get(*id) else { break };
        if !type_params.is_empty() {
            break;
        }
        ty = underlying.clone();
    }
    ty
}

/// One vtable per (concrete type, interface) pair some `InterfaceBox` builds.
fn collect_vtables(functions: &[MirFunction], mono: &MonoProgram) -> Vec<rask_codegen::vtable::VTableInfo> {
    let by_name: HashMap<&str, &rask_mono::VTable> =
        mono.vtables.values().map(|vt| (vt.name.as_str(), vt)).collect();
    let by_id: HashMap<FuncId, &MirFunction> = functions.iter().map(|f| (f.id, f)).collect();
    let mut seen = HashSet::new();
    let mut vtables = Vec::new();
    for mir_fn in functions {
        for block in &mir_fn.blocks {
            for stmt in &block.statements {
                // A lend describes its vtable as fully as a box does: the
                // first one seen is the one emitted.
                let (concrete_mir, concrete_type, interface_name, concrete_size, concrete_align, vtable_name) =
                    match &stmt.kind {
                        rask_mir::MirStmtKind::InterfaceBox {
                            value, concrete_type, interface_name, concrete_size, concrete_align, vtable_name, ..
                        } => (
                            match value {
                                rask_mir::MirOperand::Local(id) => mir_fn
                                    .locals
                                    .iter()
                                    .chain(mir_fn.params.iter())
                                    .find(|l| l.id == *id)
                                    .map(|l| l.ty.clone()),
                                _ => None,
                            },
                            concrete_type,
                            interface_name,
                            *concrete_size,
                            *concrete_align,
                            vtable_name,
                        ),
                        rask_mir::MirStmtKind::InterfaceLend {
                            concrete, concrete_type, interface_name, concrete_size, concrete_align, vtable_name, ..
                        } => (
                            Some(concrete.clone()),
                            concrete_type,
                            interface_name,
                            *concrete_size,
                            *concrete_align,
                            vtable_name,
                        ),
                        _ => continue,
                    };
                if !seen.insert(vtable_name.clone()) {
                    continue;
                }
                let Some(&table) = by_name.get(vtable_name.as_str()) else { continue };
                let vt_methods = table.slots.iter().enumerate()
                    .map(|(i, slot)| rask_codegen::vtable::VTableMethod {
                        name: slot.method.clone(),
                        func: slot.func,
                        vtable_offset: rask_codegen::vtable::method_offset(i),
                        self_by_value: slot.func.and_then(|id| by_id.get(&id))
                            .and_then(|f| f.params.first())
                            .is_some_and(|p| self_travels_by_value(&p.ty)),
                    })
                    .collect();
                vtables.push(rask_codegen::vtable::VTableInfo {
                    data_name: vtable_name.clone(),
                    concrete_type: concrete_type.clone(),
                    interface_name: interface_name.clone(),
                    concrete_size,
                    concrete_align,
                    methods: vt_methods,
                    concrete_mir,
                });
            }
        }
    }
    vtables
}

/// A `self` of this type is passed as the value itself, not the address of
/// where it lives: an `i64` or a handle is, a struct, a string or a borrowed
/// `self` (`Ptr`) isn't. The box holds the value's bytes, so a by-address
/// `self` is the box's data address as it stands.
fn self_travels_by_value(ty: &rask_mir::MirType) -> bool {
    !matches!(ty, rask_mir::MirType::Ptr) && !ty.passed_by_address()
}

/// The fields, `physics.steps`, that bytes `off..off + len` of a struct laid
/// out by `layouts[layout]` sit in: as deep as one field still holds them all.
fn field_path(layouts: &[rask_layout::StructLayout], layout: usize, off: u32, len: u32) -> Option<String> {
    let field = layouts
        .get(layout)?
        .fields
        .iter()
        .find(|f| f.offset <= off && off.saturating_add(len) <= f.offset + f.size)?;
    let deeper = (field.offset != off || field.size != len)
        .then(|| rask_layout::struct_index_for(&field.ty, layouts))
        .flatten()
        .and_then(|inner| field_path(layouts, inner, off - field.offset, len));
    Some(match deeper {
        Some(rest) => format!("{}.{}", field.name, rest),
        None => field.name.clone(),
    })
}

/// E1037 at the first const of `cycle`, with each read along it.
fn const_cycle_diagnostic(input: &BackEnd, cycle: &crate::const_order::ConstCycle) -> Diagnostic {
    let span_of = |key: &str| {
        input.decls.iter().find_map(|d| match &d.kind {
            DeclKind::Const(c) if rask_mir::lower::const_key(&input.typed.link_symbols, d, c) == key => Some((d.span, c.name.clone())),
            _ => None,
        })
    };
    let names: Vec<String> = cycle.keys.iter().map(|k| span_of(k).map(|(_, n)| n).unwrap_or_else(|| k.clone())).collect();
    let mut d = Diagnostic::error(format!(
        "module consts read each other while they are initialized: {}",
        names.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(" reads "),
    ))
    .with_code("E1037");
    for (i, pair) in cycle.keys.windows(2).enumerate() {
        if let Some((span, _)) = span_of(&pair[0]) {
            let msg = format!("`{}` reads `{}`", names[i], names[i + 1]);
            d = if i == 0 { d.with_primary(span, msg) } else { d.with_secondary(span, msg) };
        }
    }
    d.with_help("break the loop: give one of them a value that reads neither")
}

/// What the ownership check on MIR finds (v0.8 part B, #2123). A generic
/// body lowered at several instances reports each mistake once.
pub fn check_ownership(input: &BackEnd) -> Result<Vec<Diagnostic>, Vec<String>> {
    let (target, fields, copy, functions, cycle) =
        lower_then(input, &Entry::Main, true, |ctx, functions, consts| {
            let fields = ctx.field_types();
            let copy = ctx.copy_layouts(&fields);
            Ok((ctx.target(), fields, copy, functions, consts.cycle))
        })?;
    if let Some(cycle) = cycle {
        return Ok(vec![const_cycle_diagnostic(input, &cycle)]);
    }
    let modes = rask_mir::check::modes_of(&functions);
    let program = rask_mir::check::views::Program::of(&functions, target, fields, copy, &modes);
    let layouts = &input.mono.struct_layouts;
    let findings: Vec<Vec<rask_mir::check::Finding>> = functions
        .iter()
        .map(|f| {
            use rask_mir::check::{views::Owner, Finding};
            let mut found = rask_mir::check::check(f, &modes, target);
            found.extend(rask_mir::check::views::check(f, &modes, &program, target));
            // `let m = n` with `n` a box view is one mistake: `m` never
            // freeing the box is what giving it to `m` would mean.
            let given: HashSet<String> = found
                .iter()
                .filter_map(|x| match x {
                    Finding::ViewStored { view, into: Owner::Variable(name), .. }
                        if matches!(view.kind, rask_mir::ViewKind::Box { .. }) =>
                    {
                        Some(name.clone())
                    }
                    _ => None,
                })
                .collect();
            found.retain(|x| !matches!(x, Finding::NotConsumed { name, .. } if given.contains(name)));
            // `eat(s.r!)` with `s` borrowed is one mistake: the views pass
            // reports the field read handed to `eat`, and the move check the
            // unwrapped part given away. The view's message names the clone.
            // So is `out.push(items)` after `Bag(items, n)` matched out of
            // a borrowed `bags[0]`: the element is the vector's whatever
            // `bags` is, so the view's message is the one that holds.
            let viewed: Vec<rask_ast::Span> = found
                .iter()
                .flat_map(|x| match x {
                    Finding::ViewStored { view, at, .. } => vec![view.at, *at],
                    _ => Vec::new(),
                })
                .collect();
            found.retain(|x| {
                !matches!(x, Finding::GaveAwayBorrowed { owner: rask_mir::check::Lender::Part { .. }, at, .. }
                    if viewed.iter().any(|v| v.start < at.end && at.start < v.end))
            });
            // A join that borrows on one path and owns on another is the one
            // mistake; what its arms' values owe or hand on says it again.
            let mixed: Vec<rask_ast::Span> = found
                .iter()
                .filter_map(|x| match x {
                    Finding::MixedJoin(j) => Some(j.at),
                    _ => None,
                })
                .collect();
            found.retain(|x| {
                let at = match x {
                    Finding::Discarded { at, .. } | Finding::GaveAwayPart { at, .. } => *at,
                    _ => return true,
                };
                !mixed.iter().any(|m| m.start <= at.start && at.end <= m.end)
            });
            // `let x = p.a` then `drop(x)` is `drop(p.a)`: the free is the
            // mistake, and the views pass reading it as `p.a` written over
            // under `x` says it again.
            let dropped: Vec<rask_ast::Span> = found
                .iter()
                .filter_map(|x| match x {
                    Finding::DropOfOwnedField { at, .. } => Some(*at),
                    _ => None,
                })
                .collect();
            found.retain(|x| {
                !matches!(x, Finding::ViewReplaced { at, view, .. }
                    if view.kind == rask_mir::ViewKind::Field
                        && dropped.iter().any(|d| at.start <= d.start && d.end <= at.end))
            });
            // `v.push(rows[0].h)` with `h` linear is one mistake too: the move
            // check reports the part given away out of the container, and
            // the views pass the element it reads (#2527). The move check's
            // message holds, as it did before the views pass saw such reads.
            let parts: Vec<(rask_ast::Span, String)> = found
                .iter()
                .filter_map(|x| match x {
                    Finding::GaveAwayPart { at, path, .. } => Some((*at, path.clone())),
                    _ => None,
                })
                .collect();
            found.retain(|x| {
                !matches!(x, Finding::ViewStored { view, at, .. }
                    if matches!(view.kind, rask_mir::ViewKind::Element { .. })
                        && parts.iter().any(|(a, p)| a == at && *p == view.path))
            });
            // `xs[0] = *n` with `n` the box at `xs[1].next` is one mistake:
            // replacing what holds the box `n` reads. The payload handed to
            // the write as a view is the same line said again.
            let replaced: Vec<(String, rask_ast::Span)> = found
                .iter()
                .filter_map(|x| match x {
                    Finding::BoxHolderChanged { view, at, .. } => {
                        Some((format!("*{}", view.bound.as_ref().map_or(&view.path, |(name, _)| name)), *at))
                    }
                    _ => None,
                })
                .collect();
            found.retain(|x| {
                !matches!(x, Finding::ViewStored { view, at, .. }
                    if replaced.iter().any(|(p, w)| *p == view.path && w.start <= at.start && at.end <= w.end))
            });
            // `mut taken = *next` is refused as a writable view: the binding
            // is the mistake. What the rest of the body then does with
            // `taken`, read as a holder of `next`'s box, is that line again.
            let refused: Vec<String> = found
                .iter()
                .filter_map(|x| match x {
                    Finding::ViewMutable { view, .. } => view.bound.as_ref().map(|(name, _)| name.clone()),
                    _ => None,
                })
                .collect();
            found.retain(|x| !matches!(x, Finding::BoxHolderChanged { holder, .. } if refused.contains(holder)));
            found
        })
        .collect();
    // A callee as the program wrote it: `close`, not `Conn_close`.
    // Where a view was handed, in the words the ownership messages use.
    let sink_of = |into: rask_mir::check::views::Owner| -> rask_mir::check::error::Sink {
        use rask_mir::check::views::{Owner, Wrapper};
        use rask_mir::check::error::Sink;
        let field_name = |layout: u32, field: u32| {
            let l = layouts.get(layout as usize);
            let f = l.and_then(|l| l.fields.get(field as usize)).map(|f| f.name.clone()).unwrap_or_default();
            // `Pair<U, T>` as the user writes it, not the
            // layout's mangled `Pair$U$T`.
            let shown = l.map(|l| match &l.key {
                Some(k) => {
                    let ty = if k.args.is_empty() {
                        rask_types::Type::Named(k.id)
                    } else {
                        rask_types::Type::Generic {
                            base: k.id,
                            args: k.args.iter().map(|a| rask_types::GenericArg::Type(Box::new(a.clone()))).collect(),
                        }
                    };
                    input.typed.types.display_type_names(&ty).to_string()
                }
                None => l.name.clone(),
            });
            (shown.unwrap_or_default(), f)
        };
        match into {
            Owner::Variable(place) => Sink::Place { place: place.clone(), root: place },
            Owner::Field { variable: Some(v), layout, field, place } => {
                let place = place.unwrap_or_else(|| format!("{v}.{}", field_name(layout, field).1));
                Sink::Place { place, root: v }
            }
            Owner::Field { variable: None, layout, field, .. } => {
                let (ty, field) = field_name(layout, field);
                Sink::StructField { ty, field }
            }
            Owner::Element => Sink::Element,
            Owner::Payload(w) => Sink::Payload {
                variant: match w {
                    Wrapper::Some => "Some".to_string(),
                    Wrapper::Ok => "Ok".to_string(),
                    Wrapper::Err => "Err".to_string(),
                    Wrapper::Variant { layout, tag } => {
                        let e = input.mono.enum_layouts.get(layout as usize);
                        // `Gg.Two` as the program writes a variant, not the
                        // instance's mangled `Gg$arr8$i64` (#2557).
                        let name = e
                            .map(|e| match &e.key {
                                Some(k) => input.typed.types.display_type_names(&rask_types::Type::Named(k.id)).to_string(),
                                None => e.name.clone(),
                            })
                            .unwrap_or_default();
                        match e.zip(tag).and_then(|(e, t)| e.variants.iter().find(|v| v.tag == t)) {
                            Some(v) => format!("{name}.{}", v.name),
                            None => name,
                        }
                    }
                },
            },
            Owner::TakeArg(callee) => Sink::TakeArg { callee },
            Owner::Closure => Sink::Closure,
            Owner::Boxed(interface) => Sink::Boxed { interface },
            Owner::WithValue(binding) => Sink::WithValue { binding },
            Owner::Returned => Sink::Return,
        }
    };
    let convert = |f: rask_mir::check::Finding| {
            use rask_mir::check::{Finding, Lender};
            use rask_mir::ViewKind;
            use rask_mir::check::error::OwnershipErrorKind as K;
            let (kind, span) = match f {
                Finding::UseAfterMove(u) => {
                    let reason = rask_mir::check::error::MoveReason::Type(u.cause);
                    let kind = if u.maybe {
                        K::UseAfterMaybeMove { name: u.name, moved_at: u.moved, reason }
                    } else {
                        K::UseAfterMove { name: u.name, moved_at: u.moved, reason }
                    };
                    (kind, u.used)
                }
                Finding::UseAfterFree { name, used, freed, by } => (K::UseAfterFree { name, freed_at: freed, by }, used),
                Finding::DropOfOwnedField { path, root, ty, at } => (K::DropOfAnOwnedField { path, root, field_ty: ty }, at),
                Finding::BoundMidChain { name, ty, at, next_test } => {
                    (K::ResourceBoundMidChain { name, type_name: ty, next_test }, at)
                }
                Finding::MixedJoin(j) => (K::MixedJoin { part: j.part, holder: j.holder, ty: j.ty, part_at: j.part_at }, j.at),
                Finding::DroppedPart(p) => {
                    use rask_mir::DropPosition as D;
                    use rask_mir::check::error::LinearDiscardPosition as L;
                    let position = match p.position {
                        D::Whole => L::Scrutinee,
                        D::Field { constructor, field, index } => L::Field { constructor, field, index },
                        D::Unnamed { variant, index, arity } => L::Unnamed { variant, index, arity },
                        D::TypeTest { name } => L::TypeTest { name },
                    };
                    (K::LinearWildcardDiscard { position, type_name: p.ty }, p.at)
                }
                Finding::GaveAwayBorrowed { name, at, owner, to, again, .. } => match owner {
                    Lender::Param { declared_at, is_mutate, of_closure, cloneable, captured } => {
                        let sink = to;
                        let only_a_copy = again || captured;
                        (K::ConsumeBorrowedParam { name, declared_at, is_mutate, sink, of_closure, cloneable, only_a_copy }, at)
                    }
                    Lender::Capture { closure_at, ty, linear } => (
                        K::ConsumeBorrowedCapture { name, closure_at, ty: Some(ty).filter(|t| !t.is_empty()), linear },
                        at,
                    ),
                    Lender::Const => (K::ConsumeConst { name, sink: None }, at),
                    Lender::LoopItem { collection, loop_at } => (
                        K::ConsumeLoopItem { name, from: collection, by_sequence: false, loop_at, sink: None },
                        at,
                    ),
                    Lender::SequenceItem { source, loop_at } => (
                        K::ConsumeLoopItem { name, from: source, by_sequence: true, loop_at, sink: None },
                        at,
                    ),
                    Lender::Part { from, matched_at, is_mutate, .. } => {
                        (K::ConsumeBorrowedPart { name, from, matched_at, is_mutate, sink: None }, at)
                    }
                    Lender::With { collection, with_at } => {
                        (K::ConsumeWithBinding { name, from: collection, with_at, sink: to }, at)
                    }
                },
                Finding::GaveAwayPart { path, at, holder, to, returned } => {
                    use rask_mir::check::Holder;
                    use rask_mir::check::error::LentPlace as P;
                    let place = match holder {
                        Holder::Lent { root, lender } => match lender {
                            Lender::Param { declared_at, is_mutate, of_closure, .. } => {
                                P::Param { root, declared_at, is_mutate, of_closure }
                            }
                            Lender::Capture { closure_at, .. } => P::Capture { root, closure_at },
                            Lender::Const => P::Const { root },
                            Lender::LoopItem { collection, loop_at } => P::LoopItem { root, collection, loop_at },
                            Lender::SequenceItem { source, loop_at } => P::LoopItem { root, collection: source, loop_at },
                            Lender::Part { from, matched_at, is_mutate, .. } => P::Part { root, from, matched_at, is_mutate },
                            Lender::With { collection, with_at } => P::With { root, collection, with_at },
                        },
                        Holder::Element { container, kind } => P::Element { container, kind },
                        Holder::Node { link } => P::Node { link },
                    };
                    let sink = to;
                    (K::ConsumeLentPart { path, place, sink, returned }, at)
                }
                Finding::ReturnedBorrowed { name, at, owner, .. } => match owner {
                    Lender::Param { declared_at, is_mutate, of_closure, .. } => (
                        K::BorrowedFieldEscapes {
                            path: name.clone(),
                            root: name,
                            field_ty: None,
                            declared_at,
                            is_mutate,
                            of_closure,
                        },
                        at,
                    ),
                    Lender::Capture { closure_at, ty, .. } => {
                        (K::BorrowedCaptureEscapes { path: name.clone(), root: name, ty, closure_at }, at)
                    }
                    Lender::Const => (K::ConsumeConst { name, sink: None }, at),
                    Lender::LoopItem { collection, loop_at } => (
                        K::ConsumeLoopItem { name, from: collection, by_sequence: false, loop_at, sink: None },
                        at,
                    ),
                    Lender::SequenceItem { source, loop_at } => (
                        K::ConsumeLoopItem { name, from: source, by_sequence: true, loop_at, sink: None },
                        at,
                    ),
                    Lender::Part { from, declared_at, is_mutate, of_closure, .. } => (
                        K::BorrowedFieldEscapes {
                            path: name,
                            root: from,
                            field_ty: None,
                            declared_at,
                            is_mutate,
                            of_closure,
                        },
                        at,
                    ),
                    Lender::With { collection, with_at } => {
                        (K::ConsumeWithBinding { name, from: collection, with_at, sink: None }, at)
                    }
                },
                Finding::MutateLeftEmpty { name, consumed_at, declared_at, maybe, early, .. } => {
                    (K::MutateParamLeftEmpty { name, consumed_at, declared_at, maybe, early }, consumed_at)
                }
                Finding::CarriesLinear { name, ty, at } => {
                    (K::LinearCaptureCarried { name, ty: Some(ty).filter(|t| !t.is_empty()) }, at)
                }
                Finding::CarriesUncloneable { name, ty, at } => (K::CarriesUncloneable { captured: name, ty }, at),
                Finding::Overwritten { name, at, consume, through, payload } => (K::LinearOverwritten { name, consume, through, payload }, at),
                Finding::CommitDeferred { name, at, acquired_at, ensure: true, consume } => {
                    (K::EnsureConsumesNothing { name, acquired_at, consume }, at)
                }
                Finding::CommitDeferred { name, at, acquired_at, ensure: false, consume } => {
                    (K::ResourceCommitDeferred { name, acquired_at, consume }, at)
                }
                Finding::EnsureMaybeConsumed { name, ensure_at, consumed_at } => {
                    (K::EnsureMaybeConsumed { name, ensure_at, consumed_at }, ensure_at)
                }
                Finding::Discarded { ty, at } => (K::ResourceDiscardedAsStatement { type_name: ty }, at),
                Finding::UnnamedLeaksEarly { ty, made, at, on_try } => (K::UnnamedLeaksEarly { type_name: ty, made_at: made, on_try }, at),
                Finding::NotConsumed { name, at, heap: true, .. } => (K::OwnedNotConsumed { name }, at),
                Finding::NotConsumed { name, at, on_try: Some(acquired_at), consume, borrows, .. } => {
                    (K::ResourceLeaksOnTry { name, acquired_at, consume, borrows }, at)
                }
                Finding::NotConsumed { name, at, opaque: Some(where_), .. } => (K::ResourceNotConsumedOpaque { name, where_ }, at),
                Finding::NotConsumed { name, at, consume, maybe, .. } => (K::ResourceNotConsumed { name, consume, maybe }, at),
                Finding::ViewReplaced { view, at, read, given } => (
                    K::ViewOutlivedReplace {
                        given,
                        read_at: read,
                        name: view.bound.as_ref().map(|(n, _)| n.clone()).unwrap_or_else(|| view.path.clone()),
                        viewed_at: view.bound.as_ref().map(|(_, s)| *s).unwrap_or(view.at),
                        element: matches!(view.kind, ViewKind::Element { .. }),
                        payload: matches!(view.kind, ViewKind::Payload) || view.bound_out_of.is_some(),
                        path: match (view.kind, view.bound_out_of) {
                            (ViewKind::Element { holder, .. }, _) => holder,
                            (_, Some(place)) => place,
                            (ViewKind::Field | ViewKind::Payload | ViewKind::Box { .. } | ViewKind::Pointee, None) => view.path,
                        },
                    },
                    at,
                ),
                Finding::ViewMutable { view, kept } => {
                    let (binding, at) = view.bound.clone().unwrap_or((view.path.clone(), view.at));
                    match view.kind {
                        ViewKind::Pointee => (
                            K::PointeeTaken {
                                pointer: view.root,
                                path: view.path,
                                ty: view.ty,
                                into: rask_mir::check::error::Sink::Place { place: binding.clone(), root: binding },
                                read_at: view.at,
                            },
                            at,
                        ),
                        ViewKind::Field | ViewKind::Payload => (K::MutableFieldView { binding, path: view.path, field_ty: view.ty, root: view.root, kept }, at),
                        _ => (K::MutableElementView { binding, elem_ty: view.ty, call: view.path }, at),
                    }
                }
                Finding::HeldGivenAway { item, collection, form, held_at, at } => {
                    let kind = match form {
                        rask_mir::HoldForm::With => {
                            K::ConsumeWithBinding { name: item, from: collection, with_at: held_at, sink: None }
                        }
                        rask_mir::HoldForm::ForMutate => K::ForMutateTakeItem { item, collection, loop_span: held_at },
                        rask_mir::HoldForm::For => K::ConsumeLoopItem {
                            name: item,
                            from: collection,
                            by_sequence: false,
                            loop_at: held_at,
                            sink: None,
                        },
                    };
                    (kind, at)
                }
                Finding::PointedAtGiven { given, freed, holder, at } => (K::PointedAtGiven { given, freed, holder }, at),
                Finding::PointedAtChanged { changed, holder, in_body, at } => (K::PointedAtChanged { changed, holder, in_body }, at),
                Finding::OutlivesLimit { value, limit, limiter, into, caller, task, link, carried, at } => {
                    let kind = if link {
                        K::LinkOutlivesRack {
                            link: value.unwrap_or_else(|| limit.clone()),
                            rack: limit,
                            via: match into {
                                Some(target) => rask_mir::check::error::LinkEscape::Assignment { target },
                                None => rask_mir::check::error::LinkEscape::Return,
                            },
                            carried,
                        }
                    } else {
                        K::ScopeLimitedClosureEscapes {
                            name: into.clone().or(value).unwrap_or_else(|| "<closure>".to_string()),
                            points_at: Some(limit),
                            via: match (&into, caller) {
                                _ if task => rask_mir::check::error::ClosureEscape::Task,
                                (None, _) => rask_mir::check::error::ClosureEscape::Return,
                                (Some(_), true) => rask_mir::check::error::ClosureEscape::Caller,
                                (Some(_), false) => rask_mir::check::error::ClosureEscape::Block,
                            },
                            limiter,
                        }
                    };
                    (kind, at)
                }
                Finding::HeldChanged { collection, form, held_at, operation, via, at } => {
                    let operation = operation.to_string();
                    let kind = match form {
                        rask_mir::HoldForm::With => {
                            K::WithBlockStructuralMutation { collection, operation, via, binding_span: held_at }
                        }
                        rask_mir::HoldForm::For | rask_mir::HoldForm::ForMutate => K::ForMutateStructuralMutation {
                            collection,
                            operation,
                            via,
                            loop_span: held_at,
                            loop_form: if form == rask_mir::HoldForm::ForMutate { "for mutate" } else { "for" },
                        },
                    };
                    (kind, at)
                }
                Finding::LentReturned { view, at } if view.kind == ViewKind::Pointee => (
                    K::PointeeTaken { pointer: view.root, path: view.path, ty: view.ty, into: rask_mir::check::error::Sink::Return, read_at: view.at },
                    at,
                ),
                Finding::LentReturned { view, at } => {
                    let ViewKind::Element { holder, lender } = view.kind else { unreachable!("a field view is no lent value") };
                    (
                        K::LentValueEscapes {
                            into: rask_mir::check::error::Sink::Return,
                            call: view.path,
                            holder,
                            lender,
                            payload_ty: view.ty,
                            clone_form: None,
                            lent_at: view.at,
                        },
                        at,
                    )
                }
                Finding::ViewStored { view, into, at, .. } if matches!(view.kind, ViewKind::Box { .. }) => {
                    let takeable = matches!(view.kind, ViewKind::Box { takeable: true });
                    use rask_mir::check::views::Owner;
                    let (name, bound_at) = view.bound.unwrap_or((view.path.clone(), view.at));
                    let sink = match into {
                        Owner::TakeArg(callee) => Some(callee),
                        Owner::Variable(binding) => Some(binding),
                        _ => None,
                    };
                    (K::GiveAwayHeldPart { name, from: view.path, bound_at, sink, takeable }, at)
                }
                Finding::EnsureNeedsMoved { name, needs, ensure_at, at } => {
                    use rask_mir::check::EnsureNeeds;
                    let why = match needs {
                        EnsureNeeds::Reads => rask_mir::check::error::EnsureHold::Reads,
                        EnsureNeeds::PartOf(w) => rask_mir::check::error::EnsureHold::PartOf(w),
                        EnsureNeeds::AlsoCleans(o) => rask_mir::check::error::EnsureHold::AlsoCleans(o),
                        EnsureNeeds::CleanedTwice => rask_mir::check::error::EnsureHold::CleanedTwice,
                    };
                    (K::EnsureReadsMoved { name, why, ensure_at }, at)
                }
                Finding::PartMissing { path, root, whole, moved_at, into, kept, reader, when, named, write, at, .. } => {
                    // Only a name the program wrote: an instance (`show$Request#190`)
                    // or the method behind `==` says nothing to the reader.
                    let reader = reader
                        .filter(|r| r.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.'));
                    (K::PartMissing { path, root, whole, moved_at, into: into.map(sink_of), kept, reader, when, named, write }, at)
                }
                Finding::BoxHolderChanged { view, holder, field, operation, at } => {
                    let (part, part_at) = view.bound.unwrap_or((view.path.clone(), view.at));
                    let field = field.and_then(|(l, f)| layouts.get(l as usize)?.fields.get(f as usize).map(|f| f.name.clone()));
                    let holder = match field {
                        Some(f) => format!("{holder}.{f}"),
                        None => holder,
                    };
                    (K::PartOwnerChanged { owner: holder, operation: operation.to_string(), part, from: view.path, part_at }, at)
                }
                Finding::ViewStored { view, into, at, .. } if view.kind == ViewKind::Pointee => {
                    (K::PointeeTaken { pointer: view.root, path: view.path, ty: view.ty, into: sink_of(into), read_at: view.at }, at)
                }
                Finding::ViewStored { view, into, at, .. } if matches!(view.kind, ViewKind::Element { .. }) => {
                    use rask_mir::check::views::Owner;
                    let ViewKind::Element { holder, lender } = view.kind else { unreachable!() };
                    let kind = match into {
                        Owner::TakeArg(method) => K::LentValueGivenAway {
                            call: view.path,
                            holder,
                            lender,
                            payload_ty: view.ty,
                            method,
                            clone_form: None,
                        },
                        Owner::Variable(binding) => {
                            K::MutableElementView { binding, elem_ty: view.ty, call: view.path }
                        }
                        other => K::LentValueEscapes {
                            into: sink_of(other),
                            call: view.path,
                            holder,
                            lender,
                            payload_ty: view.ty,
                            clone_form: None,
                            lent_at: view.at,
                        },
                    };
                    (kind, at)
                }
                Finding::BoxTakenFromPart { path, root, at } => (K::BoxTakenFromPart { path, root }, at),
                Finding::HeapDropLoses { ty, at, .. } => (K::HeapDropLoses { ty }, at),
                Finding::ViewStored { view, into, at, kept } => {
                    let into = sink_of(into);
                    (
                        K::FieldViewStored { into, path: view.path, root: view.root, field_ty: view.ty, bound: view.bound, kept, owed: view.owed },
                        at,
                    )
                }
                Finding::SharedGraphWrite { what, freed, at } => (K::SharedGraphWrite { what, freed }, at),
                Finding::StagedFnHoldsLink { at } => (K::StagedFnHoldsLink, at),
                Finding::PointerDangles { name, pointee, loss, lost_at, view, at } => {
                    use rask_mir::check::PointerLoss as L;
                    let loss = match loss {
                        L::Resized { operation, via } => {
                            rask_mir::check::error::PointerLoss::Resized { operation: operation.to_string(), via }
                        }
                        L::Moved => rask_mir::check::error::PointerLoss::Moved,
                        L::Replaced => rask_mir::check::error::PointerLoss::Replaced,
                        L::OutOfScope => rask_mir::check::error::PointerLoss::OutOfScope,
                        L::Written => rask_mir::check::error::PointerLoss::Written,
                    };
                    (K::PointerDangles { name, pointee, loss, lost_at, view }, at)
                }
                Finding::PointerEscapes { pointee, into, view, at } => {
                    use rask_mir::check::PointerSink as S;
                    let into = match into {
                        S::Return => rask_mir::check::error::PointerSink::Return,
                        S::Place(p) => rask_mir::check::error::PointerSink::Place(p),
                        S::Task(t) => rask_mir::check::error::PointerSink::Task(t),
                        S::Sent => rask_mir::check::error::PointerSink::Sent,
                    };
                    (K::PointerEscapes { pointee, into, view }, at)
                }
                Finding::LinkDeleted { name, used, deleted_at, maybe, how, reader, why } => {
                    use rask_mir::check::{error::MoveReason, LinkLoss};
                    let reason = match how {
                        LinkLoss::Deleted => MoveReason::LinkDeleted,
                        LinkLoss::Revoked => MoveReason::LinkRevoked(why),
                        LinkLoss::RackLeft => MoveReason::LinkRackLeft,
                        LinkLoss::RackFreed => MoveReason::LinkRackFreed,
                        LinkLoss::RackOutOfScope => MoveReason::LinkRackOutOfScope,
                        LinkLoss::ElementFreed => MoveReason::LinkElementFreed,
                        LinkLoss::OwnerDeleted => MoveReason::LinkOwnerDeleted,
                    };
                    let kind = if let Some(reader) = reader {
                        K::LinkReaderDead { reader, link: name, deleted_at, maybe, reason }
                    } else if maybe {
                        K::UseAfterMaybeMove { name, moved_at: deleted_at, reason }
                    } else {
                        K::UseAfterMove { name, moved_at: deleted_at, reason }
                    };
                    (kind, used)
                }
                Finding::TaskBoundSent { name, var, at } => match var.reason {
                    rask_check::TaskBound::LocalBox => (K::LocalSharedSent { name }, at),
                    rask_check::TaskBound::Marked(_) => {
                        let marked = var.marked.unwrap_or_else(|| var.ty.clone());
                        (K::LocalValueSent { name, ty: var.ty, marked }, at)
                    }
                    _ => (K::LinkSent { name, ty: var.ty, bare_link: var.bare_link }, at),
                },
                Finding::TaskBoundBoxed { interface, var, at } => {
                    let why = match var.reason {
                        rask_check::TaskBound::LocalBox => rask_mir::check::error::BoxedBound::LocalBox,
                        rask_check::TaskBound::Marked(_) => {
                            rask_mir::check::error::BoxedBound::Marked(var.marked.unwrap_or_else(|| var.ty.clone()))
                        }
                        _ => rask_mir::check::error::BoxedBound::Link,
                    };
                    (K::TaskBoundBoxed { interface, ty: var.ty, why }, at)
                }
                Finding::LinearBoxed { interface, ty, consumer, at } => (K::LinearBoxed { interface, ty, consumer }, at),
                Finding::NodeWriteNeedsWritableRack { link, rack, lent_as, of_closure, at } => (K::NodeWriteNeedsWritableRack { link, rack, of_closure, lent_as }, at),
                Finding::HeldNodeDeleted { collection, link, holder_span, in_loop, at } => {
                    (K::HeldNodeDeleted { collection, link, holder_span, in_loop }, at)
                }
                Finding::HeldEntryRemoved { collection, binding, holder_span, holder, at } => {
                    (K::HeldEntryRemoved { collection, binding, holder_span, holder }, at)
                }
                Finding::UndeclaredDelete { param, how, at } => {
                    use rask_mir::check::UnnamedDelete as D;
                    let operation = match how {
                        D::Delete => "`delete` here chooses which nodes die".to_string(),
                        D::Dropped(call) => format!("`{call}` here chooses which nodes die"),
                        D::Consumed(link) => format!("handing `{link}` to something that consumes it chooses which nodes die"),
                        D::Forwarded(rack) => format!("handing `{rack}` to a `deleting` parameter chooses which nodes die"),
                        D::Replaced(param) => format!("overwriting racks held in `{param}` frees every node in them"),
                        D::Freed(rack) => format!("freeing `{rack}`, the caller's rack, frees every node in it"),
                        D::Sent(rack) => format!("sending `{rack}`, the caller's rack, away cuts every link into it"),
                    };
                    (K::UndeclaredDelete { param, operation }, at)
                }
                Finding::PointerWriteUnderView { pointee, holder_span, in_loop, at } => {
                    (K::PointerWriteUnderView { pointee, holder_span, in_loop }, at)
                }
                Finding::InitOverLive { pointee, at } => (K::InitOverLive { pointee }, at),
                Finding::ArgReadsWritten { written, reader, closure, at } => {
                    (K::ArgReadsWritten { written, reader, closure }, at)
                }
                Finding::ArgsAtOnce { what, at } => (K::ParallelArgsConflict { what, other_span: at }, at),
                Finding::TaskWriteLost { name, at, spawn_at } => (K::TaskWriteLost { name, spawn_span: spawn_at }, at),
                Finding::TaskCarriesLoan { name, at, lender, .. } => (K::TaskCapturesBorrow { name, lender }, at),
                Finding::SideBound { name, at, other, other_at, function_value } => {
                    (K::SideTaskBound { name, other, other_span: other_at, function_value }, at)
                }
                Finding::CaptureHeld { name, part, holder, captured_at, second_closure, lent_by_call, at } => {
                    let name = match part.and_then(|(sid, off, len)| field_path(layouts, sid.id as usize, off, len)) {
                        Some(fields) => format!("{name}.{fields}"),
                        None => name,
                    };
                    (K::MutableCaptureConflict { name, holder, captured_at, second_closure, lent_by_call }, at)
                }
                Finding::SideConflict { name, at, other_writes, other_at } => {
                    (K::SideConflict { name, other_writes, other_span: other_at }, at)
                }
                Finding::ViewReturned { view, at, owner } => match owner {
                    Lender::Param { declared_at, is_mutate, of_closure, .. } => (
                        K::BorrowedFieldEscapes {
                            path: view.path,
                            root: view.root,
                            field_ty: Some(view.ty),
                            declared_at,
                            is_mutate,
                            of_closure,
                        },
                        at,
                    ),
                    Lender::Capture { closure_at, .. } => (
                        K::BorrowedCaptureEscapes { path: view.path, root: view.root, ty: view.ty, closure_at },
                        at,
                    ),
                    Lender::Const => (K::ConsumeConst { name: view.root, sink: None }, at),
                    Lender::LoopItem { collection, loop_at } => (
                        K::ConsumeLoopItem { name: view.root, from: collection, by_sequence: false, loop_at, sink: None },
                        at,
                    ),
                    Lender::SequenceItem { source, loop_at } => (
                        K::ConsumeLoopItem { name: view.root, from: source, by_sequence: true, loop_at, sink: None },
                        at,
                    ),
                    Lender::Part { from, declared_at, is_mutate, of_closure, .. } => (
                        K::BorrowedFieldEscapes {
                            path: view.path,
                            root: from,
                            field_ty: Some(view.ty),
                            declared_at,
                            is_mutate,
                            of_closure,
                        },
                        at,
                    ),
                    Lender::With { collection, with_at } => {
                        (K::ConsumeWithBinding { name: view.root, from: collection, with_at, sink: None }, at)
                    }
                },
            };
            (kind, span)
    };

    // A copy of a generic body was checked as the body, for any `T`. What
    // only goes wrong at this copy's types (all of it, when a type argument
    // must be consumed) is reported at the call that chose them, pointing
    // into the body (type.generics/G6).
    let index: HashMap<FuncId, usize> = functions.iter().enumerate().map(|(i, f)| (f.id, i)).collect();
    // A closure or `spawn` body is lowered as a function of its own; its
    // calls count as calls of the declaration it was made inside.
    let mut made_inside: HashMap<usize, Vec<usize>> = HashMap::new();
    for (k, f) in functions.iter().enumerate() {
        if let Some(&owner) = f.made_for.and_then(|o| index.get(&o)) {
            made_inside.entry(owner).or_default().push(k);
        }
    }
    let in_instance = |i: usize| {
        functions[i].instance.is_some()
            || functions[i].made_for.and_then(|o| index.get(&o)).is_some_and(|&o| functions[o].instance.is_some())
    };
    let calls = |i: usize| {
        std::iter::once(i)
            .chain(made_inside.get(&i).into_iter().flatten().copied())
            .flat_map(|f| functions[f].blocks.iter().flat_map(|b| &b.statements))
            .filter_map(|st| match &st.kind {
                rask_mir::MirStmtKind::Call { func, .. } => func
                    .func_id()
                    .and_then(|id| index.get(&id))
                    .copied()
                    .filter(|&j| functions[j].instance.is_some())
                    .map(|j| (j, st.span)),
                _ => None,
            })
    };
    let mut seen = HashSet::new();
    // Each error with the unit that found it: a function, or a caller's
    // blame of an instance it calls.
    let mut errors: Vec<(rask_mir::check::error::OwnershipErrorKind, Span, (usize, Option<usize>))> = Vec::new();
    // One E0878 per closure: each instance of a generic body finds the same
    // clash, at a statement whose span can differ with the type.
    let mut held_by = HashSet::new();
    for (i, found) in findings.iter().enumerate() {
        for f in found.iter().filter(|f| !blamed_on_caller(&functions[i], f)) {
            if let rask_mir::check::Finding::CaptureHeld { holder, captured_at, .. } = f {
                if !held_by.insert((holder.clone(), *captured_at)) {
                    continue;
                }
            }
            if seen.insert(f.clone()) {
                let (kind, span) = convert(f.clone());
                errors.push((kind, span, (i, None)));
            }
        }
        if in_instance(i) {
            continue;
        }
        for (j, at) in calls(i) {
            let mut path = vec![j];
            // One copy through a call is one mistake: `push_all` clones each
            // element, and saying so again for the `clone` inside it adds
            // nothing.
            let mut copy_reported = false;
            blame_instance(j, &mut path, false, &findings, &functions, &made_inside, &calls, &mut |chain, blamed, inst| {
                use rask_mir::check::Finding;
                use rask_mir::check::error::OwnershipErrorKind as K;
                let kind = match blamed {
                    Blamed::Element(loss) => K::ElementLostInGenericInstance {
                        chain,
                        param: loss.param.as_ref().map(|p| p.0.clone()).unwrap_or_default(),
                        type_arg: loss.param.as_ref().map(|p| p.1.clone()).unwrap_or_default(),
                        method: loss.method.clone(),
                        kind: loss.kind,
                        holder: loss.holder,
                        at: loss.at,
                    },
                    Blamed::Copy(_) if copy_reported => return,
                    Blamed::Copy(c) => {
                        copy_reported = true;
                        K::CopyHandleInGenericInstance {
                            chain,
                            method: c.method.clone(),
                            ty: c.ty.clone(),
                            handle: c.handle.clone(),
                            kind: c.kind,
                            at: c.at,
                        }
                    }
                    Blamed::Replace(r) => K::ReplaceLentInGenericInstance {
                        chain,
                        param: r.param.clone(),
                        ty: r.ty.clone(),
                        at: r.at,
                    },
                    Blamed::Take(take) => K::TakeInGenericInstance {
                        chain,
                        param: take.param.clone(),
                        type_arg: take.type_arg.clone(),
                        take_at: take.at,
                    },
                    Blamed::Finding(Finding::TaskCarriesLoan { name, at, lender, instance_ty: Some(ty) }) => {
                        K::TaskBorrowInGenericInstance {
                            chain,
                            name: name.clone(),
                            lender: lender.clone(),
                            type_arg: ty.clone(),
                            read_at: *at,
                        }
                    }
                    // `drop(h)` of a `Heap<T>` still holding the `T` this
                    // call made a resource.
                    Blamed::Finding(Finding::HeapDropLoses { param, at, .. }) if inst.linear => K::ElementLostInGenericInstance {
                        chain,
                        param: param.as_ref().map(|p| p.0.clone()).unwrap_or_default(),
                        type_arg: param.as_ref().map(|p| p.1.clone()).unwrap_or_default(),
                        method: "drop".to_string(),
                        kind: rask_ast::decl::ElementLoss::Drops,
                        holder: rask_mir::LossHolder::Heap,
                        at: *at,
                    },
                    // A linear instance blames every mistake on the call, a
                    // move among them; the linear wording says more.
                    Blamed::Finding(f) if moved_by_instance(f) && !inst.linear => {
                        let (inner, inner_span) = convert(f.clone());
                        K::MovesInGenericInstance {
                            chain,
                            type_args: inst.type_args.clone(),
                            inner_span,
                            inner: Box::new(inner),
                        }
                    }
                    Blamed::Finding(f) => {
                        let (inner, inner_span) = convert(f.clone());
                        K::LinearInGenericInstance {
                            chain,
                            type_args: inst.type_args.clone(),
                            inner_span,
                            inner: Box::new(inner),
                        }
                    }
                };
                errors.push((kind, at, (i, Some(j))));
            });
        }
    }
    // Instances of one generic body find the same mistake once each, worded
    // with their own types (`Vec<i64>`, `Vec<string>`), so no text tells the
    // copies apart. Where they came from does: a mistake of one kind at one
    // place is reported by the first unit that finds it, and a later unit's
    // copy is dropped. Within one unit every error is its own mistake
    // (`return if b { a } else { c }` is two), unless it prints identically.
    use rask_mir::check::error::OwnershipErrorKind as K;
    let mut claimed: HashMap<_, (usize, Option<usize>)> = HashMap::new();
    let mut printed = HashSet::new();
    Ok(errors
        .into_iter()
        .filter_map(|(kind, span, unit)| {
            let inner = match &kind {
                K::LinearInGenericInstance { inner, inner_span, .. }
                | K::MovesInGenericInstance { inner, inner_span, .. } => {
                    Some((std::mem::discriminant(&**inner), *inner_span))
                }
                _ => None,
            };
            let key = (std::mem::discriminant(&kind), inner, span);
            if *claimed.entry(key).or_insert(unit) != unit {
                return None;
            }
            let d = rask_diagnostics::ToDiagnostic::to_diagnostic(&rask_mir::check::error::OwnershipError { kind, span });
            let labels: Vec<_> = d.labels.iter().map(|l| (l.span, l.message.clone())).collect();
            printed.insert((d.message.clone(), labels)).then_some(d)
        })
        .collect())
}

/// What went wrong inside a generic instance.
enum Blamed<'f> {
    Finding(&'f rask_mir::check::Finding),
    Element(&'f rask_mir::ElementLoss),
    Take(&'f rask_mir::PlainTake),
    Replace(&'f rask_mir::LentReplacement),
    Copy(&'f rask_mir::HandleCopy),
}

/// A mistake in a copy of a generic body that the caller's choice of types
/// made: every one, when a type argument must be consumed, and a value used
/// after it moved where it moves only at this instance's type.
fn blamed_on_caller(f: &rask_mir::MirFunction, finding: &rask_mir::check::Finding) -> bool {
    f.instance.as_ref().is_some_and(|i| i.linear)
        || matches!(finding, rask_mir::check::Finding::TaskCarriesLoan { instance_ty: Some(_), .. })
        || moved_by_instance(finding)
}

/// A move the generic body as written doesn't make: its type copies there,
/// and this instance's doesn't fit 16 bytes (mem.value/CP5).
fn moved_by_instance(finding: &rask_mir::check::Finding) -> bool {
    use rask_mir::check::Finding;
    match finding {
        Finding::UseAfterMove(u) => matches!(u.cause, rask_check::MoveCause::AtInstance(_)),
        Finding::GaveAwayBorrowed { by_instance, .. }
        | Finding::ReturnedBorrowed { by_instance, .. }
        | Finding::MutateLeftEmpty { by_instance, .. }
        | Finding::PartMissing { by_instance, .. } => *by_instance,
        Finding::ViewStored { view, .. } | Finding::ViewReturned { view, .. } => view.by_instance,
        _ => false,
    }
}

/// Each mistake the caller's types made in generic instance `j` and in the
/// instances it calls, with the chain of generic functions from the outer
/// call down to where it happens. `path` holds the instances being walked,
/// so a recursive generic stops.
fn blame_instance<'f, I: Iterator<Item = (usize, Span)>>(
    j: usize,
    path: &mut Vec<usize>,
    losses_named: bool,
    findings: &'f [Vec<rask_mir::check::Finding>],
    functions: &'f [rask_mir::MirFunction],
    made_inside: &HashMap<usize, Vec<usize>>,
    calls: &impl Fn(usize) -> I,
    report: &mut impl FnMut(Vec<String>, Blamed<'f>, &'f rask_mir::InstanceOf),
) {
    let chain = |path: &[usize]| path.iter().filter_map(|&k| functions[k].instance.as_ref().map(|x| x.generic.clone())).collect::<Vec<_>>();
    let Some(inst) = functions[j].instance.as_ref() else { return };
    // A closure or `spawn` body made in this copy is lowered as a function
    // of its own, and moves at the caller's types the same way.
    let mut bodies = vec![j];
    let mut next = 0;
    while next < bodies.len() {
        bodies.extend(made_inside.get(&bodies[next]).into_iter().flatten().copied());
        next += 1;
    }
    for &k in &bodies {
        for f in findings[k].iter().filter(|f| blamed_on_caller(&functions[k], f)) {
            report(chain(path), Blamed::Finding(f), inst);
        }
    }
    if !losses_named {
        for loss in &inst.element_losses {
            report(chain(path), Blamed::Element(loss), inst);
        }
    }
    for take in &inst.plain_takes {
        report(chain(path), Blamed::Take(take), inst);
    }
    for r in &inst.lent_replacements {
        report(chain(path), Blamed::Replace(r), inst);
    }
    for c in &inst.handle_copies {
        report(chain(path), Blamed::Copy(c), inst);
    }
    // A call this body already loses elements at is that one mistake: the
    // losses inside the callee (`delete_all`'s own `delete`) say it again.
    for (k, at) in calls(j) {
        if path.contains(&k) {
            continue;
        }
        let named = losses_named || inst.element_losses.iter().any(|l| l.at == at);
        path.push(k);
        blame_instance(k, path, named, findings, functions, made_inside, calls, report);
        path.pop();
    }
}
