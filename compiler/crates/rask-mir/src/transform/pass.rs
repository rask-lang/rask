// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Pass manager — runs MIR optimization passes in sequence.
//!
//! Each pass implements `MirPass`. The `PassManager` runs them in order,
//! threading a `PassContext` for metadata collection and diagnostic accumulation.

use std::collections::{HashMap, HashSet};
use rask_diagnostics::Diagnostic;
use crate::MirFunction;
use crate::transform::bounds_elim::BoundsCheckElimPass;
use crate::transform::inline::InlineRegion;

/// Shared context threaded through the pass pipeline.
/// Passes write metadata and diagnostics here; downstream consumers read them.
#[derive(Debug, Default)]
pub struct PassContext {
    /// The machine the program is for.
    pub target: rask_ast::Target,
    /// DI5: inline region metadata per caller function name.
    pub inline_regions: HashMap<String, Vec<InlineRegion>>,
    /// Accumulated diagnostics from analysis passes (typestate errors, etc.).
    pub diagnostics: Vec<Diagnostic>,
    /// BE1: Number of bounds checks proven unnecessary by interval analysis.
    pub bounds_checks_eliminated: u32,
    /// BE2: Number of bounds checks retained (couldn't prove in-bounds).
    pub bounds_checks_retained: u32,
    /// Every function name in the program, refreshed before each pass.
    ///
    /// A call to one of these is the program's own, never a spelling MIR
    /// minted for itself — which is the only thing that tells the two apart
    /// once they are both just a name (see `crate::own_names`). Refreshed
    /// rather than computed once because passes add functions: the closure
    /// environment glue arrives mid-pipeline.
    pub own_functions: HashSet<String>,
    /// Struct layouts that hold a `Rack` somewhere inside (`rack_holding_structs`).
    /// A value of one lives until its function exits, however early its name
    /// is last read: links elsewhere point into the rack, and those don't show
    /// up as reads of the name (#1587).
    pub rack_holders: HashSet<u32>,
    /// Which struct and enum layouts are Copy (`CopyLayouts`).
    pub copy_layouts: crate::CopyLayouts,
    /// What each struct and variant field is, so a pass can ask whether a
    /// value owns anything (`frees::owns`).
    pub field_types: crate::FieldTypes,
    /// The init thunk of every module-level const that has a slot, by the
    /// function's name. Lowering made them from the const declarations, so
    /// it says which they are; `const_free` reads them.
    pub const_init_thunks: HashSet<String>,
    /// What each vtable slot calls, from monomorphization's vtables.
    pub vtable_bodies: crate::vtable_layout::VtableBodies,
    /// Functions run from outside the program's own calls: the entry, test
    /// runners, C exports, vtable slots, what codegen calls by name. Liveness
    /// starts here (`dead_fns`).
    pub outside_roots: HashSet<String>,
    /// Functions that exist to be called: every instance monomorphization
    /// made (a call asked for it), every one some body named before
    /// inlining, and every copy closure specialization made. Anything else
    /// lowering made for its own reasons, so liveness starts there too
    /// (`dead_fns`).
    pub made_for_calls: HashSet<String>,
}

/// Convenience alias.
pub type PipelineResult = PassContext;

/// A MIR-to-MIR transformation pass.
pub trait MirPass {
    /// Short name for logging/debugging.
    fn name(&self) -> &str;

    /// Run on the full set of functions with shared context.
    /// Default iterates per-function.
    fn run(&self, fns: &mut Vec<MirFunction>, ctx: &mut PassContext) {
        for func in fns.iter_mut() {
            self.run_function(func, ctx);
        }
    }

    /// Run on a single function. Default is no-op.
    fn run_function(&self, _func: &mut MirFunction, _ctx: &mut PassContext) {}
}

/// Runs a sequence of MIR passes.
pub struct PassManager {
    passes: Vec<Box<dyn MirPass>>,
}

impl PassManager {
    pub fn new() -> Self {
        Self { passes: Vec::new() }
    }

    /// Add a pass to the pipeline.
    pub fn add(&mut self, pass: impl MirPass + 'static) {
        self.passes.push(Box::new(pass));
    }

    /// Run all passes in order. Returns the accumulated context.
    ///
    /// `RASK_DUMP_PASS=<name>` prints the MIR after that pass — `--dump-mir`
    /// shows the lowering's output, which is before any of this ran, so a pass
    /// that breaks the CFG leaves no trace anywhere. `RASK_DUMP_PASS=all`
    /// prints after every pass. Restrict to one function with
    /// `RASK_DUMP_FN=<function name>`.
    pub fn run(&self, fns: &mut Vec<MirFunction>) -> PipelineResult {
        self.run_with(fns, PassContext::default())
    }

    /// `run`, starting from what the caller knows about the program: the
    /// target, rack-holding layouts, const init thunks, vtables.
    pub fn run_with(&self, fns: &mut Vec<MirFunction>, mut ctx: PassContext) -> PipelineResult {
        let dump_after = std::env::var("RASK_DUMP_PASS").ok();
        let dump_fn = std::env::var("RASK_DUMP_FN").ok();
        for pass in &self.passes {
            ctx.own_functions = fns.iter().map(|f| f.name.clone()).collect();
            pass.run(fns, &mut ctx);
            if dump_after.as_deref().is_some_and(|w| w == "all" || w == pass.name()) {
                eprintln!("──── after {} ────", pass.name());
                for func in fns.iter() {
                    if dump_fn.as_deref().is_none_or(|want| func.name == want) {
                        eprintln!("{}", func);
                    }
                }
            }
        }
        ctx
    }

    /// Build the default optimization pipeline.
    ///
    /// `old_frees: false` leaves out the per-kind passes that guess where each
    /// kind of value is freed: closures, `any` boxes, containers, strings. It
    /// exists to measure v0.8's single free pass against them
    /// (`tests/frees_count.sh`), and goes when they are deleted.
    pub fn default_pipeline(old_frees: bool) -> Self {
        let mut pm = Self::new();
        // Cross-function passes (sequential) — PC2
        //
        // The stack/heap decision is not here: `addr_taken::run_all` makes it
        // before SSA, because the borrow-withdrawal it does there needs the
        // answer (see its doc). It used to be this pass, first in line, with
        // nothing between the two.
        pm.add(InliningPass);
        // After inlining, deliberately: it may already have given a call site
        // its own copy of the adapter, and specializing what is left is
        // cheaper than specializing what inlining would have duplicated
        // anyway. Before every pass that reads `ClosureTargets`, which is the
        // whole point (#1146).
        pm.add(ClosureSpecializationPass);
        // Before anything asks a whole-program question: a function nothing
        // calls any more still answers it, and its specialized closures share
        // bodies with the live ones (`dead_fns`).
        pm.add(DeadFunctionPass);
        // After inlining, deliberately: an inlined chain's environments end up
        // in a frame the pre-inline analysis never saw (#1045).
        if old_frees {
            pm.add(ClosureDropInsertionPass);
            pm.add(InterfaceDropInsertionPass);
        }
        // Per-function passes — run after inlining for wider optimization window (IN5)
        pm.add(StringConcatPass);
        pm.add(CloneElisionPass);
        // After clone elision, deliberately. The drop pass decides what this
        // frame owns by reading the calls it makes, and elision *removes* one:
        // an elided `v.clone()` becomes `dst = src`, so the "fresh container"
        // is the caller's own. Running first, the pass saw a `Vec_clone` call,
        // registered the result as ours to free, and elision then made that a
        // free of the source (#1050, #1045).
        // Right here, because the three passes below are the ones that read
        // ownership metadata, and a name is only "treated as owning everything
        // it touches" if one of them asks about it. Sweeping before inlining
        // instead reported `Option_clone`, which inlining removes and nothing
        // ever consults — a warning about a name that had no answer to get
        // wrong.
        pm.add(UnmappedSpellingReportPass);
        // Before the drop pass: it asks what every definition of a name holds,
        // and one in a block nothing reaches — the code after a `panic` — is
        // not a path the value takes.
        pm.add(UnreachableBlockPass);
        // First of the passes that ask whether a callee keeps an argument.
        if old_frees {
            pm.add(LoopItemModePass);
            pm.add(ContainerDropInsertionPass);
            pm.add(StringRcInsertionPass);
            pm.add(StringRcElisionPass);
        } else {
            pm.add(FreesPass);
        }
        // Phase G: advanced analyses.
        pm.add(BoundsCheckElimPass);
        // Last: it reads what the const init thunks build, and the passes
        // above are what settle that (clone elision in particular).
        pm.add(ConstFreePass);
        pm.add(DeadCodeEliminationPass);
        // After every release is placed and every string op that survives
        // elision is settled: it arms the strings off the finished `rc_dec`s
        // and builds the glue from all the arms (ctrl.panic/U6).
        pm.add(UnwindRecordPass);
        // Again at the end: `container_drop` adds the closure environment glue,
        // whose calls no earlier sweep has seen.
        pm.add(UnmappedSpellingReportPass);
        pm
    }
}

/// Report every call naming a spelling MIR minted that nothing accounts for.
///
/// Prints rather than transforms. `tests/spellings_gate.sh` sweeps the corpus
/// for the report, so a new mint nobody wrote a line for is a red gate instead
/// of a silent leak. It used to be a side effect of `mir_metadata::declared()`,
/// which every query goes through — but that function is handed a bare name and
/// cannot tell a mint from the program's own `func string_shoutify` (#1217), so
/// the question moved to where the program's function names are in hand.
pub struct UnmappedSpellingReportPass;

impl MirPass for UnmappedSpellingReportPass {
    fn name(&self) -> &str { "unmapped_spelling_report" }
    fn run(&self, fns: &mut Vec<MirFunction>, ctx: &mut PassContext) {
        crate::own_names::report_unshaped_calls(fns, &ctx.own_functions);
    }
}

// Wrapper structs for existing passes

/// Free what module-level consts hold, after the program is done (#1116).
pub struct ConstFreePass;

impl MirPass for ConstFreePass {
    fn name(&self) -> &str { "const_free" }
    fn run(&self, fns: &mut Vec<MirFunction>, ctx: &mut PassContext) {
        crate::add_const_free(fns, &ctx.const_init_thunks);
    }
}

/// Give each frame that owns something an unwind record and the glue that
/// releases it on a panic (#1422).
pub struct UnwindRecordPass;

impl MirPass for UnwindRecordPass {
    fn name(&self) -> &str { "unwind_records" }
    fn run(&self, fns: &mut Vec<MirFunction>, ctx: &mut PassContext) {
        crate::transform::unwind::build_unwind_records(fns, ctx.target);
    }
}

/// Drop every value the frame owns where its scope ends (`crate::frees`).
pub struct FreesPass;

impl MirPass for FreesPass {
    fn name(&self) -> &str { "frees" }
    fn run(&self, fns: &mut Vec<MirFunction>, ctx: &mut PassContext) {
        crate::frees::insert_frees(fns, &ctx.field_types, &ctx.copy_layouts, &ctx.vtable_bodies);
    }
}

/// Settle whether each `for` body over a sequence keeps its item.
pub struct LoopItemModePass;

impl MirPass for LoopItemModePass {
    fn name(&self) -> &str { "loop_item_modes" }
    fn run(&self, fns: &mut Vec<MirFunction>, _ctx: &mut PassContext) {
        crate::container_drop::settle_loop_item_modes(fns);
    }
}

/// Free a container this function built and never handed on (#1027).
pub struct ContainerDropInsertionPass;

impl MirPass for ContainerDropInsertionPass {
    fn name(&self) -> &str { "container_drop_insertion" }
    fn run(&self, fns: &mut Vec<MirFunction>, _ctx: &mut PassContext) {
        crate::insert_container_drops(fns);
    }
}

/// Free the heap closures each frame is left holding — after inlining, because
/// that is what decides which frame holds them (#1045).
pub struct ClosureDropInsertionPass;

impl MirPass for ClosureDropInsertionPass {
    fn name(&self) -> &str { "closure_drop_insertion" }
    fn run(&self, fns: &mut Vec<MirFunction>, ctx: &mut PassContext) {
        crate::insert_all_closure_drops(fns, &ctx.vtable_bodies);
    }
}

/// Insert `InterfaceDrop` for interface objects that don't escape their function (#366).
pub struct InterfaceDropInsertionPass;

impl MirPass for InterfaceDropInsertionPass {
    fn name(&self) -> &str { "interface_drop_insertion" }
    fn run(&self, fns: &mut Vec<MirFunction>, ctx: &mut PassContext) {
        crate::insert_interface_drops(fns, &ctx.vtable_bodies);
    }
}

/// Cross-function inliner — splices small/once-called function bodies into callers (IN1-IN5).
pub struct InliningPass;

impl MirPass for InliningPass {
    fn name(&self) -> &str { "inlining" }
    fn run(&self, fns: &mut Vec<MirFunction>, ctx: &mut PassContext) {
        ctx.made_for_calls.extend(crate::transform::dead_fns::named_anywhere(fns));
        ctx.inline_regions = crate::transform::inline::inline_functions(fns, ctx.target);
    }
}

/// Drop the functions inlining orphaned (`dead_fns`).
pub struct DeadFunctionPass;

impl MirPass for DeadFunctionPass {
    fn name(&self) -> &str { "dead-functions" }
    fn run(&self, fns: &mut Vec<MirFunction>, ctx: &mut PassContext) {
        crate::transform::dead_fns::remove_dead_functions(fns, &ctx.made_for_calls, &ctx.outside_roots);
    }
}

/// Self-concat → in-place append (eliminates O(n²) string building).
pub struct StringConcatPass;

impl MirPass for StringConcatPass {
    fn name(&self) -> &str { "string_concat" }
    fn run(&self, fns: &mut Vec<MirFunction>, _ctx: &mut PassContext) {
        crate::optimize_string_concat(fns);
    }
}

/// Last-use clone → move when source is dead after clone.
pub struct CloneElisionPass;

impl MirPass for CloneElisionPass {
    fn name(&self) -> &str { "clone_elision" }
    fn run(&self, fns: &mut Vec<MirFunction>, ctx: &mut PassContext) {
        crate::elide_clones(fns, &ctx.own_functions);
    }
}

/// Remove unreachable blocks and dead assignments.
pub struct DeadCodeEliminationPass;

impl MirPass for DeadCodeEliminationPass {
    fn name(&self) -> &str { "dce" }
    fn run_function(&self, func: &mut MirFunction, _ctx: &mut PassContext) {
        crate::transform::dce::eliminate_dead_code(func);
    }
}

/// Remove blocks nothing reaches. `dce` does it too, at the end; this is for
/// the ownership passes in between.
pub struct UnreachableBlockPass;

impl MirPass for UnreachableBlockPass {
    fn name(&self) -> &str { "unreachable_blocks" }
    fn run_function(&self, func: &mut MirFunction, _ctx: &mut PassContext) {
        crate::transform::dce::remove_unreachable_blocks(func);
    }
}

/// Insert explicit RcInc/RcDec for string-typed locals (RC1, RC2).
pub struct StringRcInsertionPass;

impl MirPass for StringRcInsertionPass {
    fn name(&self) -> &str { "string_rc_insert" }
    // Whole-program rather than per-function: releasing a struct that arrived
    // by value needs to know whether the callee kept it, and that answer is
    // the callee's parameter modes (`container_drop::params_a_callee_keeps`).
    fn run(&self, fns: &mut Vec<MirFunction>, ctx: &mut PassContext) {
        let targets = crate::closure_targets::ClosureTargets::build(fns);
        let reach = crate::closure_reach::ClosureReach::build(fns);
        let kept = crate::container_drop::params_a_callee_keeps(fns);
        let closure_keeps = |func: &str, closure, i, n| {
            crate::container_drop::closure_call_keeps_argument(&targets, &reach, &kept, func, closure, i, n)
        };
        let writes = crate::transform::inline::params_written_through(fns);
        for func in fns.iter_mut() {
            crate::transform::rc_insert::insert_rc_ops(
                func,
                &kept,
                &writes,
                &ctx.own_functions,
                &closure_keeps,
                &ctx.rack_holders,
                &ctx.copy_layouts,
                ctx.target,
            );
        }
    }
}

/// One adapter body per closure that reaches it, so a mixed target set stops
/// costing the call site next door its drops (#1146).
pub struct ClosureSpecializationPass;

impl MirPass for ClosureSpecializationPass {
    fn name(&self) -> &str { "closure_specialize" }
    fn run(&self, fns: &mut Vec<MirFunction>, ctx: &mut PassContext) {
        let before: HashSet<String> = fns.iter().map(|f| f.name.clone()).collect();
        crate::transform::closure_specialize::specialize_adapters(fns);
        // A copy made here was made for the call sites it serves. Read as
        // unnamed before inlining, one serving only a dead function stayed
        // as a root of its own.
        ctx.made_for_calls.extend(fns.iter().map(|f| &f.name).filter(|n| !before.contains(*n)).cloned());
    }
}

/// Elide unnecessary RcInc/RcDec via escape analysis and literal propagation (RE1-RE6).
pub struct StringRcElisionPass;

impl MirPass for StringRcElisionPass {
    fn name(&self) -> &str { "string_rc_elide" }
    fn run_function(&self, func: &mut MirFunction, ctx: &mut PassContext) {
        crate::transform::rc_elide::elide_rc_ops(func, &ctx.own_functions);
    }
}

