// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Ownership and borrowing analysis for the Rask language.
//!
//! This crate verifies memory safety by tracking:
//! - Move semantics: detecting use-after-move
//! - Borrow scopes: persistent (block) vs instant (semicolon)
//! - Aliasing rules: shared XOR exclusive access

mod state;
mod error;
mod field_reuse;
mod replaces;
mod link_stores;
mod callees;
mod borrowed_tasks;
mod diagnostic;
mod resize;
mod pointers;

pub use field_reuse::field_reuses;

pub use state::{BindingState, BorrowMode, BorrowScope, ActiveBorrow};
pub use error::{
    EnsureHold, Lender, LinearDiscardPosition, LinkEscape, MoveReason, OwnershipError, OwnershipErrorKind,
    PointerLoss, PointerSink, Sink,
};

use std::collections::{HashMap, HashSet};

use rask_ast::decl::{Decl, DeclKind, FnDecl};
use rask_ast::expr::{BinOp, Expr, ExprKind, Pattern, PatternKind, UnaryOp};
use rask_ast::stmt::{ForBinding, Stmt, StmtKind};
use rask_ast::Span;
use rask_ast::ty::TypeExpr;
use rask_types::Type;
use rask_check::{CopyVerdict, TypedProgram};
use rask_ast::ty::ParamMode;

/// Result of ownership analysis.
#[derive(Debug)]
pub struct OwnershipResult {
    /// CM1: closure literals that outlive the frame that built them. Lowering
    /// and the interpreter read this to decide whether a capture is the value
    /// or a pointer to it.
    pub escaping_closures: HashSet<rask_ast::NodeId>,
    /// What each closure literal captures, by name: the free variables of its
    /// body. A carrying closure holds these and nothing else, and its clone
    /// copies these (mem.closures/CV2).
    pub closure_captures: HashMap<rask_ast::NodeId, Vec<String>>,
    /// Closure literals that capture a link or a `Local` box, so they may not
    /// reach another task (mem.ownership/T2, conc.sync/SH7). A task block
    /// that captures one is an error here; a closure value that reaches
    /// `spawn` some other way is refused when the task starts, from a flag
    /// lowering puts on it (#1356).
    pub task_bound_closures: HashSet<rask_ast::NodeId>,
    /// Closure literals in a generic body whose captures mention a type
    /// parameter, with each such capture's name and type. Whether one may
    /// cross is decided per instantiation, by mono and the interpreter
    /// (`TypeTable::generic_closure_task_bound`).
    pub generic_closure_captures: HashMap<rask_ast::NodeId, Vec<(String, Type)>>,
    /// CM3: for each closure that outlives its frame, the captures that are
    /// lent parameters of that frame. The environment holds the caller's
    /// value without owning it, so lowering marks those slots never to free.
    pub lent_captures: HashMap<rask_ast::NodeId, Vec<String>>,
    /// Assignments to a whole binding whose value had moved out, on every
    /// path (`Moved`) or on some (`MaybeMoved`): `let (a, b) = t; t = …`,
    /// `keep.push(Holder(t: t)); t = …`. The slot holds nothing of its own
    /// there, so writing over it releases nothing; lowering reads these
    /// with `field_reuses`.
    ///
    /// A non-Copy `mutate` parameter doesn't need this: a whole one given
    /// away is taken (`mutate_param_moves`), leaving its slot empty, so the
    /// write that refills it releases whatever the slot holds, on every path.
    pub refills_after_move: HashSet<rask_ast::NodeId>,
    /// Uses of a non-Copy `mutate` parameter that give it away whole
    /// (`store.push(w)`, `Holder(w: w)`), by the expression naming it.
    /// The slot is the caller's, and its own unwinding releases what is in
    /// it, so lowering reads these as a take: the bytes go to the new owner and
    /// the slot is left empty. Otherwise a panic after the hand-over finds
    /// the value in both places.
    pub mutate_param_moves: HashSet<rask_ast::NodeId>,
    /// Names read whole and handed to a new owner (`let b = a`, `consume(a)`
    /// with a `take` parameter), by the `Ident` expression. The interpreter
    /// empties the slot there, so the last owner of a channel end is the one
    /// that drops it: a `Sender` given away and still held by its old name
    /// kept the channel open (#2037).
    pub moving_reads: HashSet<rask_ast::NodeId>,
    /// The captures each carrying closure takes out of its frame, by closure
    /// node. The non-Copy subset of `closure_captures` that the frame no
    /// longer owns afterwards; the interpreter empties those slots (#2037).
    pub moved_captures: HashMap<rask_ast::NodeId, Vec<String>>,
    /// conc.async/B1: tasks joined where they were spawned whose block turned
    /// out to consume something it names, by `Spawn` node. Such a task takes
    /// its captures the way any task does; `check_ownership` runs again with
    /// these left out of the borrowing ones.
    pub consuming_tasks: HashSet<rask_ast::NodeId>,
    /// The source expressions of `for` loops over links whose body can't
    /// delete anything, so lowering walks the list without recording it with
    /// its rack or keeping a cursor (mem.racks/RK16).
    pub quiet_loops: HashSet<rask_ast::NodeId>,
    /// ctrl.ensure/C1: the expressions that consume a binding an `ensure` in
    /// scope names, each with the `ensure` statements that consumption
    /// cancels. Lowering and the interpreter cancel from this rather than
    /// working out for themselves which calls take what.
    pub ensure_cancels: EnsureCancels,
    /// ctrl.ensure/C6: each `ensure` whose cleanup consumes one binding, with
    /// that binding's name. What lowering registers the ensure's resource
    /// against, so the exits know which value is gone when it's cancelled.
    pub ensure_subjects: HashMap<rask_ast::NodeId, String>,
}

/// Consuming expression → the `ensure` statements it cancels.
pub type EnsureCancels = HashMap<rask_ast::NodeId, Vec<rask_ast::NodeId>>;

/// An `ensure` in scope and one binding its body names.
#[derive(Debug, Clone)]
struct EnsureWatch {
    name: String,
    /// The declaration `name` resolved to in the ensure body. A later `let`
    /// of the same name is a different binding, and moving it cancels
    /// nothing.
    symbol: Option<u32>,
    /// The part of `name` the body consumes, when it consumes some:
    /// `["a"]` for `ensure p.a.close()`, empty for the whole binding.
    /// `None` when the body only reads `name` (`tag` in
    /// `ensure c.close(tag.len())`): giving it away can't cancel the
    /// cleanup, which still runs and reads it.
    subject: Option<Vec<String>>,
    /// The places under `name` the body reads, as field paths (empty for
    /// the whole binding).
    reads: Vec<Vec<String>>,
    /// The other bindings the body consumes. Giving away one of several
    /// can't cancel the cleanup without skipping the rest.
    also_cleans: Vec<String>,
    ensure: rask_ast::NodeId,
}

/// What giving a watched place away does to its ensure.
enum WatchVerdict {
    Cancels,
    Refused,
}

/// What the watched bindings looked like before a walk.
struct WatchSnapshot {
    epoch: u64,
    given_away: Vec<bool>,
    fields_consumed: usize,
}

/// W2 tracking: active `with` block binding info.
#[derive(Debug, Clone)]
struct WithBindingInfo {
    /// The binding the source belongs to.
    root: String,
}

/// LP14/LP16: Tracks the collection being iterated in a `for mutate` loop.
#[derive(Debug, Clone)]
struct ForMutateInfo {
    /// The binding the collection belongs to.
    root: String,
    /// Binding variable names (e.g. ["item"])
    binding_names: Vec<String>,
}

/// Where a name was declared: the block, and whether it is a parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Declared {
    block: u32,
    param: bool,
    /// Which declaration this is. A name declared again (a shadowing `let`,
    /// a loop variable reusing a view's name) gets a new one, so what was
    /// recorded about the old binding can tell it no longer applies.
    id: u32,
}

/// The names in scope where a nested scope starts, and which of them were
/// views. `leave_scope` puts both back for the names the scope declared.
struct Scope {
    decls: HashMap<String, Declared>,
    lent: HashMap<String, LentValue>,
    states: HashMap<String, BindingState>,
    types: HashMap<String, Type>,
}


pub struct OwnershipChecker<'a> {
    /// The typed program from type checking.
    program: &'a TypedProgram,
    /// Set while a generic body is re-checked for one linear instantiation.
    /// The type a method's `self` is, while a method body is walked.
    self_ty: Option<Type>,
    /// State of each binding (owned, moved, borrowed).
    /// Key is the binding name (since we don't have SymbolId in scope).
    bindings: HashMap<String, BindingState>,
    /// Current block ID for tracking borrow scopes.
    current_block: u32,
    /// Current statement ID for instant borrows.
    current_stmt: u32,
    /// Type of each binding, for generating move-reason diagnostics.
    binding_types: HashMap<String, Type>,
    /// Bindings that are @resource types (must be consumed).
    resource_bindings: HashSet<String>,
    /// Field paths inside a binding that still owe a consume.
    resource_field_debts: HashMap<String, Vec<Vec<String>>>,
    /// The collection a `with` element was lent out of.
    ptr_lenders: HashMap<String, String>,
    /// Of those, the ones `Heap(…)` allocated. They follow the same rules — L1–L6 are
    /// shared between `@resource` and `Owned<T>` — but the fix is `drop(name)`,
    /// so the diagnostic differs (#819).
    owned_bindings: HashSet<String>,
    /// Locals bound to a value a container lent out: name → what lent it.
    /// `let v = m.get(k) ?? Vec.new()` is fine where it stands — the borrow
    /// lives in the block — and wrong the moment it is returned (#1206).
    lent_locals: HashMap<String, LentValue>,
    /// Parameters the caller only lent out: name → (declaration span, `mutate`).
    /// A borrow can't be given away, so consuming one is an error rather than a
    /// move (#804).
    borrowed_params: HashMap<String, (Span, bool)>,
    /// Bindings that name part of something else, which still owns it: name →
    /// (where the pattern or `? as` bound it, what it's part of). Neither owed
    /// nor the binding's to give away. Scoped to the arm or branch that bound
    /// it.
    parts: Parts,
    /// Fields a paired read moved out and the refill hasn't put back yet:
    /// (root, field path, the binding that has it, where). The slot is empty
    /// until the refill, so reading it, or the value around it, is E0959.
    taken_fields: Vec<(String, Vec<String>, String, Span, Option<u32>)>,
    /// Bindings of a value-mode `for` over a collection. The loop lends each
    /// element (ctrl.loops/LP1), so the binding can't be given away any more
    /// than a borrowed parameter can (LP6). Scoped to the loop body; read
    /// through `loop_item`, which ignores an entry a later binding of the
    /// same name hides.
    borrowed_loop_items: HashMap<String, LoopItem>,
    /// `with … as name` bindings: the source still holds the value, the
    /// block only reaches into it. Name → (the `with` source, what it reads).
    borrowed_with: HashMap<String, (Span, String)>,
    /// Type parameters in scope bounded by `Copy`, whose values copy.
    copy_params: HashSet<String>,
    /// Loops being walked, innermost last: the label, and the join of the
    /// binding states at every `break` that leaves it. What a `break` path
    /// consumed is consumed after the loop too.
    loop_exits: Vec<(Option<String>, Option<HashMap<String, BindingState>>)>,
    /// Same shape for `continue`: the join of the states that go round again.
    loop_continues: Vec<(Option<String>, Option<HashMap<String, BindingState>>)>,
    /// Linear values a closure that stays in its frame captured: name → where
    /// the closure is. `mem.closures/CM1` says such a closure *borrows* a
    /// resource, and L3 says a borrow isn't a consumption — so a `close()` in
    /// the body is the #804 error one door along. Only live while the body is
    /// being walked.
    borrowed_captures: HashMap<String, Span>,
    /// Which of the borrowed and `mutate` parameters belong to the closure
    /// being walked. They follow the function rules; only the fix is spelled
    /// differently, `|take p: T|` (mem.closures/CP4).
    closure_params: HashSet<String>,
    /// `mutate` parameters: name → declaration span. Consuming one is allowed —
    /// that's what exclusive access is for — but the value has to be back before
    /// the function returns (#815).
    mutate_params: HashMap<String, Span>,
    /// Resource bindings registered with `ensure` (consumption committed).
    ensure_registered: HashSet<String>,
    /// The `ensure` statement whose body is being walked. A consume in there
    /// runs at scope exit, so it commits the value instead of moving it.
    ensure_at: Option<Span>,
    /// The places the `ensure` body being walked consumes, as (root, path).
    ensure_consumes: Vec<(String, Vec<String>)>,
    /// The `ensure`s in scope and the bindings their bodies name, innermost
    /// last. Consuming one of those bindings cancels the `ensure` (C1).
    ensure_watch: Vec<EnsureWatch>,
    /// Bumped at each consumption recorded in `ensure_cancels`, so an
    /// enclosing expression doesn't record the one its operand already did.
    watch_epoch: u64,
    watch_recorded: HashMap<(rask_ast::NodeId, String), u64>,
    /// Every field place given away so far, as (root, path, root's
    /// declaration). A field move leaves its root bound, so this is how an
    /// `ensure p.a.close()` learns `eat(p.a)` happened.
    fields_consumed: Vec<(String, Vec<String>, Option<u32>)>,
    ensure_cancels: EnsureCancels,
    ensure_subjects: HashMap<rask_ast::NodeId, String>,
    /// Active `with` block bindings for W2 checking.
    active_with_bindings: Vec<WithBindingInfo>,
    /// LP14/LP16: Active `for mutate` loops for structural mutation checking.
    active_for_mutates: Vec<ForMutateInfo>,
    /// Names a `let`/`mut` inside a `with` or loop body declared again, so
    /// they no longer name the held source: a `mut v` in `for x in v { … }`
    /// is a new vector. Scoped to the block that declared them.
    shadowed_holds: HashSet<String>,
    /// `take` link parameters: links a caller handed over, so a delete
    /// through one names its node.
    take_link_params: HashSet<String>,
    deleting_params: HashSet<String>,
    /// Parameters this body owns (`take`): a pointer into one can't leave it.
    taken_params: HashSet<String>,
    /// Functions declared `extern "C"` without a body. A pointer one answers
    /// points into nothing the compiler can see (PT1): C doesn't say.
    c_functions: HashSet<String>,
    /// Each method's parameter names in order, `self` included, so a call
    /// can line its receiver and arguments up with `pointer_returns`.
    method_params: HashMap<(String, String), Vec<String>>,
    /// Every parameter, with its written type when it has one.
    param_types: HashMap<String, Option<TypeExpr>>,
    /// The innermost declaration of each name in scope: its block, and whether
    /// it is a parameter. Saved and restored wherever a scope ends.
    binding_decl_blocks: HashMap<String, Declared>,
    /// The last `Declared::id` handed out.
    last_decl: u32,
    /// O11: module-level const names. A const is never given away, so a
    /// consumption of one is an error rather than a move.
    module_consts: std::collections::HashSet<String>,
    /// Closure literals bound to a name, so a task block that calls one —
    /// `let f = || { … }` then `spawn { f() }` — is checked for the writes the
    /// closure makes as well as its own. Only the literal case is in here — a
    /// closure that arrives through a parameter or a call has no body to read.
    closure_literals: HashMap<String, Expr>,
    /// Names bound to a declared function (`let g = add_one`). A function
    /// captures nothing, so both sides of a borrowing task may call one.
    named_fn_values: HashMap<String, replaces::Key>,
    /// How many times each name in this body is bound or assigned. B4 checks
    /// a body's calls after walking it, when these maps hold each name's last
    /// binding, so a name bound more than once is followed by none of them.
    fn_name_bindings: HashMap<String, u32>,
    /// The closure nodes the parser wraps around task blocks (`spawn { … }`).
    /// A task block runs once, so unlike a closure it may consume what it
    /// captures (conc.async/S6).
    task_bodies: HashSet<rask_ast::NodeId>,
    /// Task blocks that borrow their frame: joined in the block that spawned
    /// them, before anything else touches the handle (`borrowed_tasks`).
    borrowing_spawns: HashSet<rask_ast::NodeId>,
    /// The closure nodes of those tasks' blocks, and the spawn of each.
    borrowing_bodies: HashMap<rask_ast::NodeId, rask_ast::NodeId>,
    /// Names in the body being checked that hold a borrowing task's handle.
    borrowed_handles: HashSet<String>,
    /// CM1: closure literals that outlive the frame that built them, so they
    /// carry their captures instead of pointing at them. Collected before any
    /// body is walked — see `collect_escaping_closures`.
    escaping_closures: HashSet<rask_ast::NodeId>,
    /// Names in the walk of `collect_escaping_closures` that stand for storage
    /// this frame doesn't own, so assigning one writes there: the function's
    /// `mutate` parameters (the caller's variable) and `with` bindings (the
    /// box's payload, the collection's element).
    places_in_walk: HashSet<String>,
    /// See `OwnershipResult::closure_captures`.
    closure_captures: HashMap<rask_ast::NodeId, Vec<String>>,
    /// What each function and method may write over under its `mutate`
    /// parameters (`replaces`).
    replaces: replaces::Replaces,
    /// Whether each function may store a link (mem.racks/RK16).
    link_stores: link_stores::LinkStores,
    current_param_spans: Vec<Span>,
    /// While `link_stores` is worked out: summarizing, and the type
    /// parameters the body's possible stores hang on.
    summarizing: std::cell::Cell<bool>,
    link_param_hits: std::cell::RefCell<std::collections::BTreeSet<String>>,
    quiet_loops: HashSet<rask_ast::NodeId>,
    /// Method names some declaration gives no Rask body (`@native`,
    /// `@builtin`): a call that could reach one of them can't be summarised.
    bodyless_methods: HashSet<String>,
    /// See `OwnershipResult::task_bound_closures`.
    task_bound_closures: HashSet<rask_ast::NodeId>,
    /// See `OwnershipResult::lent_captures`.
    lent_captures: HashMap<rask_ast::NodeId, Vec<String>>,
    /// See `OwnershipResult::refills_after_move`.
    refills_after_move: HashSet<rask_ast::NodeId>,
    /// See `OwnershipResult::mutate_param_moves`.
    mutate_param_moves: HashSet<rask_ast::NodeId>,
    /// See `OwnershipResult::moving_reads`.
    moving_reads: HashSet<rask_ast::NodeId>,
    /// See `OwnershipResult::moved_captures`.
    moved_captures: HashMap<rask_ast::NodeId, Vec<String>>,
    /// See `OwnershipResult::consuming_tasks`.
    consuming_tasks: HashSet<rask_ast::NodeId>,
    /// Spawns made to take their captures because an earlier run found them
    /// consuming (`consuming_tasks`).
    carrying_tasks: HashSet<rask_ast::NodeId>,
    /// See `OwnershipResult::generic_closure_captures`.
    generic_closure_captures: HashMap<rask_ast::NodeId, Vec<(String, Type)>>,
    /// The type parameters the body being walked can name: its own and its
    /// owner's.
    type_params_in_scope: Vec<String>,
    /// The function whose body is being walked.
    current_fn: Option<rask_ast::NodeId>,
    /// The parameters an `extend` header brings into scope, while its methods
    /// are walked (`rask_check::header_type_params`).
    header_type_params: Vec<String>,
    /// Closure literals whose body assigns to something they captured. MC4
    /// promises the caller sees those writes, which only a borrow capture can
    /// deliver, so these are never swept up by the call-result rule in
    /// `closure_ids_of`.
    closure_writes_a_capture: HashSet<rask_ast::NodeId>,
    /// Free-function parameter modes by name → per-position `take` flags.
    ///
    /// Lets a call consume arguments to `take` params with no call-site marker
    /// (#296). Every function is in here, including those with no `take` at
    /// all: SL4 needs to know a parameter positively *is* a borrow, and an
    /// absent entry means "no signature in reach", which stays conservative.
    fn_take_params: HashMap<String, Vec<bool>>,
    /// Per function name, which parameters carry `deleting`.
    fn_deleting_params: HashMap<String, Vec<bool>>,
    /// (type, method) -> (is the receiver `deleting`, which parameters are). Built
    /// here rather than carried on `MethodSig`, which has 46 construction sites.
    method_deleting: HashMap<(String, String), (bool, Vec<bool>)>,
    /// The yield parameters of the sequence literals being checked (SEQ44).
    yield_params: HashSet<String>,
    /// The sequence terminals that keep items, by host type and method,
    /// from the stdlib's `@keeps_items` and `@picks_item`.
    /// The body being checked is such a terminal: its callers hand it only
    /// items the chain owns (SEQ47), so it may keep its receiver's.
    keeps_own_items: bool,
}

/// The live parts (see `Checker::parts`). Looked up by name, and also kept
/// as a list: a newer binding of the same name hides a part from lookups,
/// but its holder still mustn't change under it.
#[derive(Debug, Clone, Default)]
struct Parts {
    by_name: HashMap<String, (Span, PartOf)>,
    /// Every held part bound in the scopes being walked, hidden or not.
    held: Vec<(String, Span, PartOf)>,
}

impl Parts {
    fn get(&self, name: &str) -> Option<&(Span, PartOf)> {
        self.by_name.get(name)
    }

    fn contains_key(&self, name: &str) -> bool {
        self.by_name.contains_key(name)
    }

    fn insert(&mut self, name: String, part: (Span, PartOf)) {
        if part.1.held {
            self.held.push((name.clone(), part.0, part.1.clone()));
        }
        self.by_name.insert(name, part);
    }

    /// A new binding called `name`: lookups stop finding a part of that
    /// name, and a part held by the old `name` is no longer held by anything
    /// the new name reaches. The old holder can't be named until the scope
    /// that hides it ends, and then the part is gone too.
    fn remove(&mut self, name: &str) {
        self.by_name.remove(name);
        for (_, _, of) in &mut self.held {
            if of.owner.as_ref().is_some_and(|(root, _)| root == name) {
                of.owner = None;
            }
        }
    }

    fn clear(&mut self) {
        self.by_name.clear();
        self.held.clear();
    }

    /// The part bound at `at` reads nothing any more: a walk took its box.
    fn end(&mut self, name: &str, at: Span) {
        if self.by_name.get(name).is_some_and(|(a, _)| *a == at) {
            self.by_name.remove(name);
        }
        self.held.retain(|(_, a, _)| *a != at);
    }
}

/// What a part (see `parts`) belongs to.
#[derive(Debug, Clone)]
struct PartOf {
    /// The value, rendered for the message.
    from: String,
    /// `false`: a value this frame only borrows. `match s { Full(c) => … }`
    /// with `s` lent gives `c` on the same loan.
    ///
    /// `true`: an aggregate this frame owns, holding a `Heap` the binding
    /// reads. The aggregate's release frees the block (mem.heap: reading one
    /// back out is a borrow), so giving the binding away would free it twice.
    held: bool,
    /// For a held part, the place holding it as a path: `(*first).next` is
    /// `first` and `["next"]`. While the part is live that place can't be
    /// given away or replaced, since the box would go with it.
    owner: Option<(String, Vec<String>)>,
}

/// A `for` binding the loop lends.
#[derive(Clone)]
struct LoopItem {
    /// The loop.
    span: Span,
    /// The collection, for messages.
    from: String,
    /// The loop variable's declaration.
    decl: Option<u32>,
}

/// A value a container lent out, carried from wherever the walk found it to
/// the `return` that hands it on.
#[derive(Debug, Clone)]
struct LentValue {
    /// `index.get(…)`, for the message.
    call: String,
    /// Where the element sits: the holder's root, the steps down to the
    /// element, and the declaration the root resolves to. `None` when the
    /// holder isn't a place.
    place: Option<(String, Vec<String>, Option<u32>)>,
}

impl<'a> OwnershipChecker<'a> {
    pub fn new(program: &'a TypedProgram) -> Self {
        Self {
            program,
            self_ty: None,
            bindings: HashMap::new(),
            binding_types: HashMap::new(),
            current_block: 0,
            current_stmt: 0,
            resource_bindings: HashSet::new(),
            resource_field_debts: HashMap::new(),
            ptr_lenders: HashMap::new(),
            owned_bindings: HashSet::new(),
            lent_locals: HashMap::new(),
            borrowed_params: HashMap::new(),
            parts: Parts::default(),
            taken_fields: Vec::new(),
            borrowed_loop_items: HashMap::new(),
            borrowed_with: HashMap::new(),
            copy_params: HashSet::new(),
            loop_exits: Vec::new(),
            loop_continues: Vec::new(),
            borrowed_captures: HashMap::new(),
            closure_params: HashSet::new(),
            mutate_params: HashMap::new(),
            ensure_registered: HashSet::new(),
            ensure_at: None,
            ensure_watch: Vec::new(),
            ensure_consumes: Vec::new(),
            watch_epoch: 0,
            watch_recorded: HashMap::new(),
            fields_consumed: Vec::new(),
            ensure_cancels: HashMap::new(),
            ensure_subjects: HashMap::new(),
            active_with_bindings: Vec::new(),
            active_for_mutates: Vec::new(),
            shadowed_holds: HashSet::new(),
            take_link_params: HashSet::new(),
            deleting_params: HashSet::new(),
            taken_params: HashSet::new(),
            c_functions: HashSet::new(),
            method_params: HashMap::new(),
            param_types: HashMap::new(),
            binding_decl_blocks: HashMap::new(),
            last_decl: 0,
            module_consts: std::collections::HashSet::new(),
            task_bodies: HashSet::new(),
            borrowing_spawns: HashSet::new(),
            borrowing_bodies: HashMap::new(),
            borrowed_handles: HashSet::new(),
            closure_literals: HashMap::new(),
            named_fn_values: HashMap::new(),
            fn_name_bindings: HashMap::new(),
            escaping_closures: HashSet::new(),
            places_in_walk: HashSet::new(),
            closure_captures: HashMap::new(),
            task_bound_closures: HashSet::new(),
            lent_captures: HashMap::new(),
            refills_after_move: HashSet::new(),
            mutate_param_moves: HashSet::new(),
            moving_reads: HashSet::new(),
            moved_captures: HashMap::new(),
            consuming_tasks: HashSet::new(),
            carrying_tasks: HashSet::new(),
            generic_closure_captures: HashMap::new(),
            replaces: HashMap::new(),
            link_stores: HashMap::new(),
            current_param_spans: Vec::new(),
            summarizing: std::cell::Cell::new(false),
            link_param_hits: std::cell::RefCell::new(std::collections::BTreeSet::new()),
            quiet_loops: HashSet::new(),
            bodyless_methods: HashSet::new(),
            type_params_in_scope: Vec::new(),
            current_fn: None,
            header_type_params: Vec::new(),
            closure_writes_a_capture: HashSet::new(),
            fn_take_params: HashMap::new(),
            fn_deleting_params: HashMap::new(),
            method_deleting: HashMap::new(),
            yield_params: HashSet::new(),
            keeps_own_items: false,
        }
    }

    /// The checked type of an expression, read through the instance being
    /// re-checked when there is one.
    /// Which of a callee's parameters are `take`, read off its type. A call
    /// through a function value moves exactly what a direct call would,
    /// because the modes are part of the value's type (type.functions/FT1).
    /// A callee the checker left untyped falls back to the declaration of
    /// that name.
    /// The callee is the compiler's builtin, not a program function that
    /// took its name. `drop`, `skip` and `expect_fail` aren't reserved, so
    /// the written name alone doesn't say which (#2144).
    pub(crate) fn is_builtin_call(&self, func: &Expr) -> bool {
        self.program.resolutions.get(&func.id).map_or(true, |sym| {
            matches!(
                self.program.symbols.get(*sym).map(|s| &s.kind),
                Some(rask_resolve::SymbolKind::BuiltinFunction { .. })
            )
        })
    }

    fn callee_take_params(&self, func: &Expr) -> Option<Vec<bool>> {
        match self.node_ty(&func.id) {
            Some(Type::Fn { params, .. }) => {
                Some(params.iter().map(|p| p.mode == ParamMode::Take).collect())
            }
            _ => func.name().and_then(|n| self.fn_take_params.get(n).cloned()),
        }
    }

    fn node_ty(&self, id: &rask_ast::NodeId) -> Option<&'a Type> {
        let program: &'a TypedProgram = self.program;
        program.node_types.get(id)
    }

    /// Run ownership analysis, reading parameter modes from `extra` as well.
    ///
    /// `extra` is the stdlib. Its bodies are not walked — only its signatures
    /// are read, so a call to a stdlib function can see what it takes. The
    /// ownership checker had never been handed them: `stdlib_decls` was built
    /// for the type checker and stopped there, so PM3 had never fired for a
    /// stdlib function called by name, and `mem.closures/SL4` had to guess a
    /// mode it could have read. A user function of the same name still wins —
    /// the program's own declarations are collected second.
    pub fn check_with_signatures(mut self, decls: &[Decl], extra: &[Decl]) -> OwnershipResult {
        self.collect_signatures(extra);
        self.collect_signatures(decls);
        self.infer_link_stores(&[extra, decls]);
        self.run(decls)
    }

    /// Parameter modes, per function and per method. No bodies.
    fn collect_signatures(&mut self, decls: &[Decl]) {
        // Collect `take`-parameter positions for every free function so calls
        // can consume the matching argument (PM3) with no call-site marker (#296).
        for decl in decls {
            // Methods too: `sc.purge()` has to revoke the caller's links when
            // `purge` is declared `deleting self`, and the receiver is where that
            // declaration sits.
            if let DeclKind::Impl(impl_decl) = &decl.kind {
                let ty = impl_decl.target_ty.name().unwrap_or_default();
                for m in &impl_decl.methods {
                    self.method_params.insert(
                        (ty.clone(), m.name.clone()),
                        m.params.iter().map(|p| p.name.clone()).collect(),
                    );
                    let self_deleting = m
                        .params
                        .iter()
                        .any(|p| p.name == "self" && p.is_deleting);
                    let params: Vec<bool> = m
                        .params
                        .iter()
                        .filter(|p| p.name != "self")
                        .map(|p| p.is_deleting)
                        .collect();
                    if self_deleting || params.iter().any(|d| *d) {
                        self.method_deleting
                            .insert((ty.clone(), m.name.clone()), (self_deleting, params));
                    }
                }
            }
            if let DeclKind::Extern(ext) = &decl.kind {
                self.c_functions.insert(ext.name.clone());
            }
            if let DeclKind::Fn(fn_decl) = &decl.kind {
                let takes: Vec<bool> = fn_decl.params.iter().map(|p| p.is_take).collect();
                let deletings: Vec<bool> = fn_decl.params.iter().map(|p| p.is_deleting).collect();
                self.fn_deleting_params.insert(fn_decl.name.clone(), deletings);
                self.fn_take_params.insert(fn_decl.name.clone(), takes);
            }
        }
    }

    fn run(mut self, decls: &[Decl]) -> OwnershipResult {
        // O11: which names are module-level consts. Collected before any body
        // is walked, because a const is visible in every function whether or
        // not its declaration came first in the file.
        for decl in decls {
            if let DeclKind::Const(c) = &decl.kind {
                self.module_consts.insert(c.name.clone());
            }
        }
        self.collect_escaping_closures(decls);
        for decl in decls {
            self.check_decl(decl);
        }
        OwnershipResult {
            escaping_closures: self.escaping_closures,
            closure_captures: self.closure_captures,
            task_bound_closures: self.task_bound_closures,
            generic_closure_captures: self.generic_closure_captures,
            lent_captures: self.lent_captures,
            refills_after_move: self.refills_after_move,
            mutate_param_moves: self.mutate_param_moves,
            moving_reads: self.moving_reads,
            moved_captures: self.moved_captures,
            consuming_tasks: self.consuming_tasks,
            quiet_loops: self.quiet_loops,
            ensure_cancels: self.ensure_cancels,
            ensure_subjects: self.ensure_subjects,
        }
    }

    fn check_decl(&mut self, decl: &Decl) {
        match &decl.kind {
            DeclKind::Fn(fn_decl) => self.check_fn(fn_decl, &[]),
            DeclKind::Struct(s) => {
                self.self_ty = self.declared_type_from_name(&owner_header(&s.name, &s.type_params));
                for method in &s.methods {
                    self.check_fn(method, &s.type_params);
                }
                self.self_ty = None;
            }
            DeclKind::Enum(e) => {
                self.self_ty = self.declared_type_from_name(&owner_header(&e.name, &e.type_params));
                for method in &e.methods {
                    self.check_fn(method, &e.type_params);
                }
                self.self_ty = None;
            }
            DeclKind::Interface(_) => {}
            DeclKind::Extern(_) => {}
            DeclKind::Impl(impl_decl) => {
                self.self_ty = self.declared_type_from_name(&impl_decl.target_ty);
                let header = rask_check::header_type_params(impl_decl, &self.program.types);
                for method in &impl_decl.methods {
                    self.header_type_params = header.clone();
                    self.check_fn(method, &impl_decl.where_bounds);
                }
                self.header_type_params.clear();
                self.self_ty = None;
            }
            DeclKind::Import(_) => {}
            DeclKind::Export(_) => {}
            DeclKind::Const(_) => {} // Module-level consts handled differently
            // "Like a function" has to include the exit check, or a `test` block
            // is the one place linearity doesn't apply — which is exactly where
            // resources get exercised.
            DeclKind::Test(test_decl) => {
                self.check_body(&test_decl.body);
            }
            DeclKind::Benchmark(bench_decl) => {
                self.check_body(&bench_decl.body);
            }
            DeclKind::CImport(_) => {}
            DeclKind::Union(_) => {}
            DeclKind::TypeAlias(_) => {}
            DeclKind::Annotation(_) => {}
        }
    }

    /// Per-body state. `binding_types` and `binding_decl_blocks` were not being
    /// reset, so a name declared in one body stayed typed in the next — latent
    /// until something iterated the map to decide which names to invalidate, at
    /// which point a `first` from one test body got marked dead in another.
    fn reset_body_state(&mut self) {
        self.type_params_in_scope.clear();
        self.bindings.clear();
        self.binding_types.clear();
        self.binding_decl_blocks.clear();
        self.resource_bindings.clear();
        self.resource_field_debts.clear();
        self.ptr_lenders.clear();
        // Keyed by name, so a `c` in one function would otherwise hand the next
        // function's `c` its line: E0881 in one body cited another body's `let`
        // as where the resource was acquired.
        self.owned_bindings.clear();
        self.ensure_registered.clear();
        self.ensure_at = None;
        self.ensure_watch.clear();
        self.watch_recorded.clear();
        self.fields_consumed.clear();
        self.active_with_bindings.clear();
        self.active_for_mutates.clear();
        // Keyed by name too, so an `f` in one body would otherwise answer for
        // the next body's `f`.
        self.closure_literals.clear();
        self.borrowed_handles.clear();
        self.named_fn_values.clear();
        self.fn_name_bindings.clear();
        self.param_types.clear();
        self.borrowed_params.clear();
        self.parts.clear();
        self.taken_fields.clear();
        self.borrowed_loop_items.clear();
        self.borrowed_with.clear();
        self.lent_locals.clear();
        self.loop_exits.clear();
        self.loop_continues.clear();
        self.mutate_params.clear();
        self.deleting_params.clear();
        self.take_link_params.clear();
        self.taken_params.clear();
        self.current_block = 0;
        self.current_stmt = 0;
    }

    fn check_fn(&mut self, fn_decl: &FnDecl, owner_params: &[rask_ast::decl::TypeParam]) {
        self.reset_body_state();
        // The checker's own rules for which names are parameters: the
        // owner's header, its `where` clause, and the function's declared and
        // implied ones.
        let mut params = self.header_type_params.clone();
        params.extend(owner_params.iter().map(|p| p.name.clone()));
        params.extend(rask_ast::type_params::signature_type_param_names(fn_decl));
        self.type_params_in_scope = params;
        self.current_fn = Some(fn_decl.id);
        self.copy_params = owner_params
            .iter()
            .chain(&fn_decl.type_params)
            .filter(|p| p.bounds.iter().any(|b| b.ty.name().is_some_and(|n| rask_check::bound_implies_copy(&n))))
            .map(|p| p.name.clone())
            .collect();

        self.keeps_own_items = ["keeps_items", "picks_item"]
            .iter()
            .any(|a| rask_ast::attr::has(&fn_decl.attrs, a));
        self.current_param_spans = fn_decl.params.iter().map(|p| p.name_span).collect();
        for param in &fn_decl.params {
            if param.is_take && is_written_link(&param.ty) {
                self.take_link_params.insert(param.name.clone());
            }
            if param.is_deleting {
                self.deleting_params.insert(param.name.clone());
            }
        }

        // Register parameter type strings for W2 pool detection
        self.param_types.clear();
        for param in &fn_decl.params {
            self.param_types.insert(param.name.clone(), param.ty.clone());
            if param.is_take {
                self.taken_params.insert(param.name.clone());
            }
        }

        // A rack reached through a `mutate`/`deleting` parameter is writable; one
        // reached through a plain borrow is the caller's to write. Has to come
        // after the map above — `name_holds_rack` reads it, so running this in the
        // earlier loop silently answered "no" for every parameter.

        // What each parameter's type is, the same way a `let` records one.
        //
        // Nothing did this, so `consume_arg` — which lets a Copy value through,
        // because handing one over copies it and the caller keeps theirs — found
        // no type for any parameter and treated every one as move-only. Passing
        // a borrowed `n: i32` to a `take` parameter was rejected as giving away
        // something that isn't yours, when an i32 is four bytes of copy.
        for param in &fn_decl.params {
            if param.name == "self" {
                continue;
            }
            let ty = self
                .checked_param_type(&param.name)
                .cloned()
                .or_else(|| param.ty.as_ref().and_then(|t| self.type_from_name(t)));
            if let Some(ty) = ty {
                self.binding_types.insert(param.name.clone(), ty);
            }
        }

        // Register parameters as owned or borrowed bindings
        self.borrowed_params.clear();
        self.mutate_params.clear();
        for param in &fn_decl.params {
            // Block 0: a parameter outlives the whole body.
            self.declare(param.name.clone(), 0, true);
            if param.is_mutate {
                // "Resource types must be consumed exactly once. Only `take`
                // parameters can consume them" (mem.parameters). A resource behind
                // a `mutate` borrow can't be given away even if something is put
                // back, so it joins the borrows instead — consume-and-replace is
                // for ordinary move-only values, where the spec is silent.
                if param.ty.as_ref().is_some_and(|t| self.is_resource_type_name(t)) {
                    self.borrowed_params
                        .insert(param.name.clone(), (param.name_span, true));
                } else {
                    self.mutate_params.insert(param.name.clone(), param.name_span);
                }
            }
            if !param.is_take && !param.is_mutate {
                // What the caller lent out. Giving it away is an error — they keep
                // it and go on using it (#804).
                //
                // A `mutate` parameter is left out on purpose. It's exclusive
                // access, so taking the value out and writing a replacement back is
                // a legitimate pattern — `out.push(b.build()); b = StringBuilder.new()`
                // is what `mutate` is *for*. What's missing there is the other half
                // of the rule: consuming one and putting nothing back leaves the
                // caller holding a hole, and nothing checks that yet.
                self.borrowed_params
                    .insert(param.name.clone(), (param.name_span, param.is_mutate));
            }
            if param.is_take && param.name == "self" {
                self.bindings.insert(param.name.clone(), BindingState::Owned);
                // L1 on `take self`: a holder of a resource that isn't one itself
                // owes what it holds. `Holder<Conn>.drop_it(take self) {}` lets
                // the `Conn` go with nobody consuming it. A `@resource`'s own
                // `take self` method is the consumption, so it owes nothing.
                if let Some(ty) = self.self_ty.clone() {
                    if self.program.types.is_linear_value(&ty) && !self.is_directly_resource(&ty) {
                        self.register_resource_binding("self", Some(&ty));
                    }
                }
            } else if param.is_take {
                // `take` parameter: owned
                self.bindings.insert(param.name.clone(), BindingState::Owned);
                // Check if it's a resource type
                if let Some(pty) = param.ty.as_ref().filter(|t| self.is_resource_type_name(t)) {
                    let ty = self.declared_type_from_name(pty);
                    self.register_resource_binding(&param.name.clone(), ty.as_ref());
                    // A `take` parameter arrives owed, same as a local the body
                    // acquired. The signature is where it came from, so that's
                    // what L7 points back at.
                }
            } else if param.is_mutate {
                // Mutate parameters: treat as owned within the body.
                // The caller holds the exclusive borrow; within the function
                // we can freely read and write the parameter.
                self.bindings.insert(param.name.clone(), BindingState::Owned);
            } else {
                // Shared (non-mutate, non-take): borrowed for call duration
                self.bindings.insert(
                    param.name.clone(),
                    BindingState::Borrowed {
                        mode: BorrowMode::Shared,
                        scope: BorrowScope::Persistent { block_id: 0 },
                    },
                );
                let _borrow = ActiveBorrow::new(
                    param.name.clone(),
                    BorrowMode::Shared,
                    BorrowScope::Persistent { block_id: 0 },
                    Span::new(0, 0),
                );
            }
        }

        // Check function body
        self.check_block(&fn_decl.body);

        // Check for unconsumed resources at function exit. The closing brace, not
        // the last statement — "goes out of scope here" pointing at whatever
        // happened to be written last reads as an accusation of that line.
        let exit_span = if fn_decl.span.end > fn_decl.span.start {
            Span::new(fn_decl.span.end.saturating_sub(1), fn_decl.span.end)
        } else {
            fn_decl.body.last().map(|s| s.span).unwrap_or(Span::new(0, 0))
        };
        self.check_resource_consumption(exit_span);
    }

    /// A body with no parameters: reset, walk, then the scope-exit check.
    fn check_body(&mut self, body: &[Stmt]) {
        self.reset_body_state();
        self.current_param_spans.clear();
        self.check_block(body);
        self.check_resource_consumption(
            body.last().map(|s| s.span).unwrap_or(Span::new(0, 0)),
        );
    }

    fn enter_scope(&self) -> Scope {
        Scope {
            decls: self.binding_decl_blocks.clone(),
            lent: self.lent_locals.clone(),
            states: self.bindings.clone(),
            types: self.binding_types.clone(),
        }
    }

    /// End a scope. A name it declared, or shadowed, goes back to what it
    /// was outside: view or not, moved or not, and its type. The `v` of
    /// `if m.get(k)? as v` stopped being a view at the branch's end and kept
    /// rejecting `return v` in functions checked after it, and an inner
    /// `let v: Vec<i64>` given away left an outer `let v: i64` moved. A name
    /// it only assigned keeps what the assignment made it.
    fn leave_scope(&mut self, outer: Scope) {
        let redeclared: Vec<String> = self
            .binding_decl_blocks
            .keys()
            .chain(outer.decls.keys())
            .filter(|n| self.binding_decl_blocks.get(*n) != outer.decls.get(*n))
            .cloned()
            .collect();
        for name in redeclared {
            match outer.lent.get(&name) {
                Some(lent) => self.lent_locals.insert(name.clone(), lent.clone()),
                None => self.lent_locals.remove(&name),
            };
            // A name the scope alone declared keeps its last state: the
            // resource check after the scope reads whether it was consumed.
            // A state with no outer declaration behind it is a leftover from
            // an earlier scope's binding (the first of two `if x? as old`),
            // and restoring it would undo this scope's consumption.
            if outer.decls.contains_key(&name) {
                if let Some(state) = outer.states.get(&name) {
                    self.bindings.insert(name.clone(), state.clone());
                }
            }
            match outer.types.get(&name) {
                Some(ty) => self.binding_types.insert(name, ty.clone()),
                None => self.binding_types.remove(&name),
            };
        }
        self.binding_decl_blocks = outer.decls;
    }

    fn check_block(&mut self, stmts: &[Stmt]) {
        let shadowed_on_entry = self.shadowed_holds.clone();
        // A `let` in the block may reuse a part's name (`parts`); the part is
        // back once the block's own names are gone.
        let parts_on_entry = self.parts.clone();
        // A name's block is the innermost declaration in scope: an inner `let k`
        // ends with its block and must not stand for an outer `k` after it.
        let decls_on_entry = self.enter_scope();
        self.check_block_body(stmts);
        self.shadowed_holds = shadowed_on_entry;
        self.parts = parts_on_entry;
        self.leave_scope(decls_on_entry);
    }

    fn check_block_body(&mut self, stmts: &[Stmt]) {
        let block_id = self.current_block;
        self.current_block += 1;
        let resources_on_entry: HashSet<String> = self.resource_bindings.clone();
        let watch_on_entry = self.ensure_watch.len();

        // MC2 needs to know where each name is mentioned for the last time, so
        // a mutable capture can stop being exclusive once the closure holding
        // it is done. Cheaper here than during the walk: the whole list is in
        // hand, and it is one pass.
        let _last_mention = Self::last_mentions(stmts);

        for (_index, stmt) in stmts.iter().enumerate() {
            let watch_before = self.watch_snapshot();
            self.check_stmt(stmt);
            if let Some(at) = Self::moving_operand(stmt) {
                self.watch_record(watch_before, at);
            }
            // After the walk, not before: the closure's own body is where the
            // write lives, and checking it against its own record would report
            // every mutable capture as a conflict with itself.
            self.current_stmt += 1;
        }

        // Resources this block introduced go out of scope here.
        self.check_block_resources(
            &resources_on_entry,
            stmts.last().map(|s| s.span).unwrap_or(Span::new(0, 0)),
        );
        // So do the `ensure`s it scheduled.
        self.ensure_watch.truncate(watch_on_entry);

        self.current_block = block_id;
    }

    /// The names a pattern binds. A variant's bare name binds nothing.
    fn collect_pattern_binding_names(&self, pattern: &Pattern, out: &mut Vec<String>) {
        match &pattern.kind {
            PatternKind::Ident(name) if !name.contains('.') && !self.names_variant(pattern) => {
                out.push(name.clone())
            }
            PatternKind::Tuple(pats) | PatternKind::Constructor { fields: pats, .. } => {
                for p in pats {
                    self.collect_pattern_binding_names(p, out);
                }
            }
            PatternKind::Struct { fields, .. } => {
                for (_, p) in fields {
                    self.collect_pattern_binding_names(p, out);
                }
            }
            PatternKind::Or(pats) => {
                for p in pats {
                    self.collect_pattern_binding_names(p, out);
                }
            }
            PatternKind::TypePat { binding: Some(name), .. } => out.push(name.clone()),
            _ => {}
        }
    }

    /// Whether the checker read `pattern` as a variant's name rather than a
    /// binding: `Open` against a `Got`.
    fn names_variant(&self, pattern: &Pattern) -> bool {
        matches!(self.program.pattern_targets.get(&pattern.id), Some(rask_types::PatternTarget::Variant { .. }))
    }

    /// Check a loop body accounting for values carried across iterations.
    ///
    /// A move inside a loop body is a use-after-move on the next iteration.
    /// One linear pass misses it (the move looks like it happens once), so
    /// after discovering which pre-loop bindings the body moves, re-run the
    /// body with those pre-moved to catch the second-iteration use. `exclude`
    /// names the loop's own per-iteration bindings (for/while-let), which are
    /// freshly bound each iteration and are not carried.
    ///
    /// `only_break_leaves` is a bare `loop`: no condition to fall out of, so
    /// the state after it is exactly the join of its `break`s. Draining a list
    /// of resources is that shape — the arm that finds the end breaks, and
    /// by then the list is gone.
    fn check_loop_body(
        &mut self,
        body: &[Stmt],
        exclude: &[String],
        label: Option<&String>,
        only_break_leaves: bool,
    ) {
        let pre_loop = self.bindings.clone();
        self.loop_exits.push((label.cloned(), None));
        self.loop_continues.push((label.cloned(), None));

        // Pass 1: discover which pre-loop bindings the body consumes.
        self.check_block(body);

        // What reaches the next iteration: every `continue`, plus the end of
        // the body when it can fall off its end. A move just before a
        // `return` never comes round again, so it isn't carried.
        let continues = self.loop_continues.last_mut().and_then(|top| top.1.take());
        let back_edge = if Self::is_terminal_block(body) {
            continues.unwrap_or_default()
        } else {
            let mut end = self.bindings.clone();
            if let Some(c) = continues {
                for (name, state) in &c {
                    if let Some(prev) = end.get(name) {
                        let merged = Self::join_binding_states(prev, state);
                        end.insert(name.clone(), merged);
                    }
                }
            }
            end
        };
        let carried: Vec<(String, Span)> = pre_loop
            .iter()
            .filter(|(name, pre)| Self::is_available(pre) && !exclude.contains(name))
            .filter_map(|(name, _)| match back_edge.get(name) {
                Some(state) if !Self::is_available(state) => {
                    Self::unavailable_span(state).map(|at| (name.clone(), at))
                }
                _ => None,
            })
            .collect();

        if !carried.is_empty() {
            // Pass 2: re-analyze with carried values pre-moved. Discard pass-1
            // errors — pass 2 sees a strict superset (stricter entry state).
            // What pass 1 marked as reported goes with them, or pass 2 would
            // skip those reports as duplicates and nothing would say them.
            self.bindings = pre_loop;
            if let Some(top) = self.loop_exits.last_mut() {
                top.1 = None;
            }
            for (name, at) in &carried {
                self.bindings
                    .insert(name.clone(), BindingState::MaybeMoved { at: *at });
            }
            self.check_block(body);
        }

        let breaks = self.loop_exits.pop().and_then(|(_, b)| b);
        self.loop_continues.pop();
        if only_break_leaves {
            // No `break` at all: nothing after the loop runs.
            if let Some(breaks) = breaks {
                self.bindings = breaks;
            }
            return;
        }
        // After the loop, a value the body consumes is only maybe-consumed —
        // the loop may run zero times (mem.linear/L1, ctrl.ensure/C3). Don't
        // clobber loop-local binding states.
        for (name, at) in &carried {
            self.bindings
                .insert(name.clone(), BindingState::MaybeMoved { at: *at });
        }
        if let Some(breaks) = breaks {
            self.merge_branch_bindings(&breaks);
        }
    }

    /// A `break` leaves its loop with the state it has here.
    fn record_loop_exit(&mut self, label: Option<&String>) {
        Self::record_loop_edge(&mut self.loop_exits, label, &self.bindings);
    }

    /// Join `bindings` into the entry for the loop `label` names (the
    /// innermost when it names none).
    fn record_loop_edge(
        edges: &mut [(Option<String>, Option<HashMap<String, BindingState>>)],
        label: Option<&String>,
        bindings: &HashMap<String, BindingState>,
    ) {
        let target = match label {
            Some(l) => edges.iter().rposition(|(name, _)| name.as_ref() == Some(l)),
            None => edges.len().checked_sub(1),
        };
        let Some(i) = target else { return };
        let here = bindings.clone();
        let joined = match edges[i].1.take() {
            None => here,
            Some(mut acc) => {
                for (name, state) in &here {
                    if let Some(prev) = acc.get(name) {
                        let merged = Self::join_binding_states(prev, state);
                        acc.insert(name.clone(), merged);
                    }
                }
                acc
            }
        };
        edges[i].1 = Some(joined);
    }

    /// `mut x = rows[i]`, `mut x = rows.get(i)!` or a pick, of an element that
    /// isn't Copy.
    ///
    /// Under `let` the binding is a view of the element where it sits: it
    /// lasts until the block ends, the collection can't change under it, and
    /// it can't be stored or returned (mem.borrowing/B2, S1, S3, S5).
    /// `record_field_view` keeps track of it like a field view. `mut` asks for
    /// a second writable name for the same element, which S5 rules out the
    /// same way it rules out `mut x = value.field`: a write through either
    /// would be a write through both. `with` scopes the exclusive access;
    /// `.clone()` asks for a separate value.
    fn check_element_binding(&mut self, _name: &str, init: &Expr, is_mut: bool) {
        if let ExprKind::Field { .. } = &init.kind {
            return;
        }
        if !is_mut {
            return;
        }
        let Some(_lent) = self.lent_value_where(init, &Self::element_not_copy) else {
            return;
        };
    }

    /// An element a collection lends that isn't Copy, so a binding of it is a
    /// view rather than a copy. Nothing asks again per instantiation here, so
    /// an unbounded `T` is the move G1a says it is.
    fn element_not_copy(&self, ty: &Type) -> bool {
        self.copy_verdict_params_move(ty) == CopyVerdict::Move
    }


    // ─── Where a value may go ────────────────────────────────────────────



    // ─── Closures that point at their frame ────────────────────────────────




    /// The name a field, index or unwrap chain reads out of, if it ends in one.
    fn projection_root(expr: &Expr) -> Option<&str> {
        match &expr.kind {
            ExprKind::Field { object, .. }
            | ExprKind::OptionalField { object, .. }
            | ExprKind::Index { object, .. } => match &object.kind {
                ExprKind::Ident(name) => Some(name),
                _ => Self::projection_root(object),
            },
            ExprKind::Unwrap { expr: inner, .. } | ExprKind::IsPresent { expr: inner, .. } => {
                match &inner.kind {
                    ExprKind::Ident(name) => Some(name),
                    _ => Self::projection_root(inner),
                }
            }
            _ => None,
        }
    }





    /// A branch that ends in a whole variable hands it over, wherever the
    /// `if` or `match` goes: `let r = if c { fresh } else { Vec.new() }` moves
    /// `fresh` into `r` just as `let r = fresh` does, and only on the path
    /// that took that branch. Only the branch itself is asked, so the state
    /// forks `check_expr` makes for the arms see the move, and a later use is
    /// a use of a maybe-moved value. Nested `if`s, `match`es and blocks are
    /// asked where they are.
    fn move_branch_value(&mut self, branch: &Expr) {
        if let Some(tail) = self.name_yielded(branch) {
            self.handle_assignment(tail, tail.span, false);
        }
    }

    /// The variable `expr` yields when it ends in one, through any blocks:
    /// `x` for `{ log(); x }`. Asked once the blocks' scopes are gone, so a
    /// name a block declared over an outer one (or over a const) now means
    /// the outer one, which isn't the value; that yields nothing. A name the
    /// block alone declared still holds its last state and is moved as usual.
    fn name_yielded<'e>(&self, expr: &'e Expr) -> Option<&'e Expr> {
        match &expr.kind {
            ExprKind::Ident(_) => Some(expr),
            ExprKind::Block(stmts) => {
                let Some(Stmt { kind: StmtKind::Expr(tail), .. }) = stmts.last() else { return None };
                let found = self.name_yielded(tail)?;
                let ExprKind::Ident(name) = &found.kind else { return None };
                let outer_meaning = self.binding_decl_blocks.contains_key(name) || self.module_consts.contains(name);
                let shadowed_here = outer_meaning
                    && stmts.iter().any(|st| match &st.kind {
                        StmtKind::Let { name: n, .. } | StmtKind::Mut { name: n, .. } => n == name,
                        _ => false,
                    });
                (!shadowed_here).then_some(found)
            }
            _ => None,
        }
    }







    /// Two roots are the same binding when they resolve to the same
    /// declaration. Without a resolution either way, the name decides.
    fn same_root(a: Option<u32>, b: Option<u32>) -> bool {
        match (a, b) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
    }

    /// The declaration the name at the root of a place resolves to.
    fn root_symbol(&self, e: &Expr) -> Option<u32> {
        match &e.kind {
            ExprKind::Ident(_) => self.program.resolutions.get(&e.id).map(|s| s.0),
            ExprKind::Field { object, .. }
            | ExprKind::OptionalField { object, .. }
            | ExprKind::Index { object, .. } => self.root_symbol(object),
            ExprKind::Unwrap { expr, .. } => self.root_symbol(expr),
            _ => None,
        }
    }


    /// A call reads, under each place it's handed, what its callee reads
    /// there. Those places are then judged, so the plain read check skips them.
    fn check_taken_call(&mut self, call: &Expr) {
        if self.taken_fields.is_empty() {
            return;
        }
        // Every operand the call answers for is judged, the ones it reads
        // nothing of included: `self.bump()` reads `self.n` and not the rest
        // of `self`.
        let _operands: Vec<rask_ast::NodeId> = match &call.kind {
            ExprKind::MethodCall { object, args, .. } => std::iter::once(object.as_ref())
                .chain(args.iter().map(|a| &a.expr))
                .map(|e| e.id)
                .collect(),
            ExprKind::Call { args, .. } => args.iter().map(|a| a.expr.id).collect(),
            _ => Vec::new(),
        };
    }






    /// A place expression rendered back to source, for a message. `None` for
    /// anything that isn't a plain name or field chain.
    fn render_place(expr: &Expr) -> Option<String> {
        match &expr.kind {
            ExprKind::Ident(n) => Some(n.clone()),
            ExprKind::Field { object, field } => {
                Some(format!("{}.{}", Self::render_place(object)?, field))
            }
            ExprKind::Index { object, .. } => Some(format!("{}[…]", Self::render_place(object)?)),
            _ => None,
        }
    }

    fn check_stmt(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::Mut { name, name_span: _, ty, init } => {
                if self.active_for_mutates.iter().any(|f| &f.root == name)
                    || self.active_with_bindings.iter().any(|w| &w.root == name)
                {
                    self.shadowed_holds.insert(name.clone());
                }
                self.check_expr(init);
                self.check_element_binding(name, init, true);
                // let: Copy types are copied (source stays valid),
                // non-Copy types are moved (source invalidated)
                self.handle_assignment(init, stmt.span, true);
                self.bindings.insert(name.clone(), BindingState::Owned);
                self.borrowed_captures.remove(name);
                self.declare(name.clone(), self.current_block, false);
                // What the name holds is its declared type, not the initializer's:
                // `let so: string? = mk()` binds a `string?` (24 bytes, moves) to
                // a call that returns a `string` (Copy).
                if let Some(t) = self.node_ty(&stmt.id).or_else(|| self.node_ty(&init.id)).cloned() {
                    self.binding_types.insert(name.clone(), t);
                }
                // SL1: the name takes over the limit of any closure `init` holds.
                if matches!(init.kind, ExprKind::Closure { .. }) {
                    self.closure_literals.insert(name.clone(), init.clone());
                }
                if self.borrowing_spawns.contains(&init.id) {
                    self.borrowed_handles.insert(name.clone());
                }
                self.note_named_fn_value(name, init);
                // Track resource types. The annotation and the initializer are
                // both asked: an annotation the name table can't place — a
                // wrapper, an alias — used to suppress what the checker had
                // already worked out about the value (#827).
                //
                // `= none` holds nothing, so there is nothing to consume yet. A
                // later assignment registers the binding when it puts a resource
                // in — see the `Assign` arm.
                //
                // `let m = part` was refused (`consume_binding`), so nothing
                // came over and `m` owes nothing; registering it reported the
                // same mistake twice more.
                let from_part = matches!(&init.kind, ExprKind::Ident(src) if self.parts.contains_key(src));
                if !matches!(init.kind, ExprKind::None)
                    && !from_part
                    && (ty.as_ref().is_some_and(|t| self.is_resource_type_name(t))
                        || self.expr_is_resource_type(init))
                {
                    let value_ty = self.node_ty(&init.id).cloned();
                    self.register_resource_binding(name, value_ty.as_ref());
                }
                self.parts.remove(name);
                // Refused above, so `name` reads what the part reads.
                if let ExprKind::Ident(src) = &init.kind {
                    if let Some(part) = self.parts.get(src).cloned() {
                        self.parts.insert(name.clone(), part);
                    }
                }
                self.track_owned_binding(name, init);
            }
            StmtKind::MutTuple { patterns, init } => {
                self.check_expr(init);
                self.handle_assignment(init, stmt.span, true);
                let names = rask_ast::stmt::tuple_pats_flat_names(patterns);
                let elem_types = match self.node_ty(&init.id) {
                    Some(Type::Tuple(elems)) => Some(elems.clone()),
                    _ => None,
                };
                for (i, name) in names.iter().enumerate() {
                    self.bindings.insert(name.to_string(), BindingState::Owned);
                    self.declare(name.to_string(), self.current_block, false);
                    if let Some(ref elems) = elem_types {
                        if let Some(elem_ty) = elems.get(i) {
                            self.binding_types.insert(name.to_string(), elem_ty.clone());
                            if self.type_is_resource(elem_ty) {
                                self.resource_bindings.insert(name.to_string());
                            }
                        }
                    }
                }
                // SL1: `let (f, n) = pair` hands `f` the limit `pair` carries.
                let _names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            }
            StmtKind::Let { name, name_span: _, ty, init } => {
                if self.active_for_mutates.iter().any(|f| &f.root == name)
                    || self.active_with_bindings.iter().any(|w| &w.root == name)
                {
                    self.shadowed_holds.insert(name.clone());
                }
                self.check_expr(init);
                self.check_element_binding(name, init, false);
                // non-Copy types are moved (O3); field/index projections create borrows.
                self.handle_assignment(init, stmt.span, false);
                self.bindings.insert(name.clone(), BindingState::Owned);
                self.borrowed_captures.remove(name);
                self.declare(name.clone(), self.current_block, false);
                // What the name holds is its declared type, not the initializer's
                // (see the `mut` arm).
                if let Some(bound) = self.node_ty(&stmt.id).or_else(|| self.node_ty(&init.id)).cloned() {
                    self.binding_types.insert(name.clone(), bound);
                }
                if let Some(_t) = self.node_ty(&init.id).cloned() {
                    // SL1: Only a projection (field/index) borrow creates a borrow view.
                    // Whole-variable moves create owned bindings; closures can capture freely.
                    let (_, _projection) = Self::extract_root_and_fields(init);
                }
                // SL1: the name takes over the limit of any closure `init` holds.
                if matches!(init.kind, ExprKind::Closure { .. }) {
                    self.closure_literals.insert(name.clone(), init.clone());
                }
                if self.borrowing_spawns.contains(&init.id) {
                    self.borrowed_handles.insert(name.clone());
                }
                self.note_named_fn_value(name, init);
                // Track resource types. The annotation and the initializer are
                // both asked: an annotation the name table can't place — a
                // wrapper, an alias — used to suppress what the checker had
                // already worked out about the value (#827).
                //
                // `= none` holds nothing, so there is nothing to consume yet. A
                // later assignment registers the binding when it puts a resource
                // in — see the `Assign` arm.
                //
                // `let m = part` was refused (`consume_binding`), so nothing
                // came over and `m` owes nothing; registering it reported the
                // same mistake twice more.
                let from_part = matches!(&init.kind, ExprKind::Ident(src) if self.parts.contains_key(src));
                if !matches!(init.kind, ExprKind::None)
                    && !from_part
                    && (ty.as_ref().is_some_and(|t| self.is_resource_type_name(t))
                        || self.expr_is_resource_type(init))
                {
                    let value_ty = self.node_ty(&init.id).cloned();
                    self.register_resource_binding(name, value_ty.as_ref());
                }
                self.parts.remove(name);
                // Refused above, so `name` reads what the part reads.
                if let ExprKind::Ident(src) = &init.kind {
                    if let Some(part) = self.parts.get(src).cloned() {
                        self.parts.insert(name.clone(), part);
                    }
                }
                self.track_owned_binding(name, init);
            }
            // `let Point(x, y) = p`: reading fields out of the source is a
            // projection, so the source is borrowed rather than moved, exactly as
            // `let x = p.x` would be (F1). Moving the whole struct instead would
            // make one destructuring the last use of the value, which is not what
            // reading two of its fields means.
            //
            // Any other pattern, as in the guard `let Circle(r) = s else { return }`,
            // reads its value as a `match` does, with the rest of the block as the
            // arm: the bindings are parts of the value and last until the block
            // ends. The `else` runs on the path where nothing was bound.
            StmtKind::LetPattern { pattern, init, is_mut, else_branch } => {
                self.check_expr(init);
                if let Some(else_branch) = else_branch {
                    self.check_fallback(else_branch);
                }
                let PatternKind::Struct { fields, .. } = &pattern.kind else {
                    let init_ty = self.node_ty(&init.id).cloned();
                    let part_of = self.pattern_part_source(init);
                    self.register_pattern_bindings_typed(pattern, init_ty.as_ref(), init.span, part_of.as_ref(), self.current_block);
                    let mut bound = Vec::new();
                    self.collect_pattern_binding_names(pattern, &mut bound);
                    return;
                };
                if let ExprKind::Ident(_source) = &init.kind {
                    let _mode = if *is_mut {
                        BorrowMode::Exclusive
                    } else {
                        BorrowMode::Shared
                    };
                } else {
                    self.handle_assignment(init, stmt.span, *is_mut);
                }
                for name in rask_ast::stmt::pattern_binding_names(pattern) {
                    self.bindings.insert(name.clone(), BindingState::Owned);
                    self.declare(name, self.current_block, false);
                }
                // SL1: a field bound by name takes the type the struct gives
                // it, and with it any limit the struct carries.
                let declared = self.node_ty(&init.id).and_then(|t| self.struct_fields_for_type(t));
                let mut names = Vec::new();
                for (field_name, pat) in fields {
                    if let PatternKind::Ident(n) = &pat.kind {
                        if let Some((_, t)) = declared
                            .as_ref()
                            .and_then(|fs| fs.iter().find(|(f, _)| f == field_name))
                        {
                            self.binding_types.insert(n.clone(), t.clone());
                        }
                        names.push(n.clone());
                    }
                }
            }
            StmtKind::LetTuple { patterns, init } => {
                self.check_expr(init);
                self.handle_assignment(init, stmt.span, false);
                let names = rask_ast::stmt::tuple_pats_flat_names(patterns);
                let elem_types = match self.node_ty(&init.id) {
                    Some(Type::Tuple(elems)) => Some(elems.clone()),
                    _ => None,
                };
                for (i, name) in names.iter().enumerate() {
                    self.bindings.insert(name.to_string(), BindingState::Owned);
                    self.declare(name.to_string(), self.current_block, false);
                    if let Some(ref elems) = elem_types {
                        if let Some(elem_ty) = elems.get(i) {
                            self.binding_types.insert(name.to_string(), elem_ty.clone());
                            if self.type_is_resource(elem_ty) {
                                self.resource_bindings.insert(name.to_string());
                            }
                        }
                    }
                }
                // SL1: `let (f, n) = pair` hands `f` the limit `pair` carries.
                let _names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            }
            StmtKind::Expr(expr) => {
                self.check_expr(expr);
                // H1/L1: a resource-typed value with nothing to bind it to is
                // dropped the instant it's produced — e.g. `spawn { … }` used
                // as a bare statement, with the Handle never joined/detached.
                // A bare `Ident` is never a *fresh* value — it names an
                // existing binding, which the end-of-scope check (E0805)
                // already tracks; flagging it here too would double-report
                // the same leak.
            }
            StmtKind::Assign { target, value, .. } => {
                let (_t_root, _t_fields) = Self::extract_root_and_fields(target);
                self.check_expr(value);
                // Only a `mut` name can be assigned, so `keep = rows[0]` is
                // `mut keep = rows[0]` with the declaration further up.
                if let ExprKind::Ident(name) = &target.kind {
                    // `p = o` with `o` a view: `p` may hold a view from here,
                    // and in a loop before here too.
                    if !matches!(value.kind, ExprKind::Field { .. }) {
                        self.check_element_binding(name, value, true);
                    }
                }
                let lent_given = self.give_away_if_lent(value, None);
                // `rest = *next` walks a list: the box `next` reads moves
                // into the new `rest` rather than going with the old one. Only
                // when `rest` holds it (`cur = *n` from `cur.next? as n` too);
                // any other part of the old value still goes with it.
                let taken_over = match &value.kind {
                    ExprKind::Unary { op: UnaryOp::Deref, operand } => match &operand.kind {
                        ExprKind::Ident(p) => self.parts.get(p).and_then(|(at, of)| {
                            let holder = of.owner.as_ref()?;
                            // `xs[0] = *n` with `n` out of `xs[1]`: a path
                            // through an index can't say which element holds it.
                            if Self::goes_through_index(target) {
                                return None;
                            }
                            let target_path = Self::place_path(target)?;
                            let inside = holder.0 == target_path.0 && holder.1.starts_with(&target_path.1);
                            (of.held && inside).then(|| (*at, p.clone()))
                        }),
                        _ => None,
                    },
                    _ => None,
                };
                // The old value went with the walk, and the box `n` read with
                // it: `n` reads nothing from here on.
                if let Some((at, part)) = taken_over {
                    self.parts.end(&part, at);
                    self.mark_moved(part, stmt.span);
                }
                // W2/LP14: replacing what a `with` or `for mutate` holds a
                // place in frees the buffer that place is in.
                // PT4: `*p = v` where `p` points into a held place.
                // PT3: storing over something with storage of its own frees
                // what it held, under any pointer into it.
                // The refill a paired read was waiting for: the slot is full
                // again. After the value, which may not read it.
                if let (Some(root), Some(fields)) = Self::extract_root_and_fields(target) {
                    self.taken_fields.retain(|(r, f, ..)| !(*r == root && *f == fields));
                }
                if let ExprKind::Ident(name) = &target.kind {
                    // What it holds now is whatever the assignment put there;
                    // a view stored this way is reported below.
                    // A lent element lasts as long as the name does.
                    let _block = self.binding_decl_blocks.get(name).map_or(self.current_block, |d| d.block);
                }
                // A whole-variable assignment reinitializes the target — it is
                // not a use of the old value, so don't flag a moved/maybe-moved
                // target here (the type checker already forbids assigning a
                // `const`). Field/index targets are a genuine use of the root.
                let reinit_target = match &target.kind {
                    ExprKind::Ident(name) => {
                        if matches!(
                            self.bindings.get(name),
                            Some(BindingState::Moved { .. } | BindingState::MaybeMoved { .. })
                        ) {
                            self.refills_after_move.insert(stmt.id);
                        }
                        true
                    }
                    _ => {
                        self.check_expr(target);
                        false
                    }
                };
                // L1: a linear value still owed can't be written over —
                // the assignment drops it unconsumed. `mut c = Conn(1); c =
                // Conn(2)` leaked the first connection, and `q = Heap(…)` the
                // first box.
                // Assignments move the value — except a link into a field.
                //
                // A link is a pointer, so both cases copy the same pointer; what
                // differs is who keeps it honest afterwards. The rack maintains a
                // field-held link (it nulls it at delete), so the source name stays
                // good. Nothing maintains a local, so a local-to-local copy revokes
                // the source and `delete` takes it — which is what makes
                // use-after-delete a compile error (analysis.fourth-option).
                // A node write asks the *rack*, not the link. A link is an
                // access path — following an edge doesn't grant anything the
                // rack didn't already grant, which is why read-only needs no
                // second link type and can't be laundered by one hop.
                let link_into_field = !reinit_target
                    && self
                        .node_ty(&value.id)
                        .cloned()
                        .is_some_and(|ty| self.is_link_type(&ty));
                // A lent value given away is reported above, at the value.
                if !link_into_field && !lent_given {
                    self.handle_assignment(value, stmt.span, true);
                }
                if reinit_target {
                    if let ExprKind::Ident(target_name) = &target.kind {
                        self.bindings.insert(target_name.clone(), BindingState::Owned);
                        // Putting a resource into a binding gives it the
                        // obligation, whether or not it had one before. This is
                        // what makes `mut c: Conn? = none` work: nothing to
                        // consume at the declaration, and a real one to consume
                        // once something fills it (#827).
                        // Unless the target is a parameter: PM2 hands a `mutate`
                        // slot back to the caller, so refilling one is the
                        // consume-and-replace pattern, not a new obligation this
                        // body owes. Registering it made `c = Conn { … }` inside
                        // `churn(mutate c: Conn)` report a leak of the very value
                        // the caller is about to get back.
                        if self.expr_is_resource_type(value)
                            && !self.mutate_params.contains_key(target_name)
                            && !self.borrowed_params.contains_key(target_name)
                        {
                            self.resource_bindings.insert(target_name.clone());
                            // A new value, so a new window: the old one had to
                            // be gone for the name to take this one.

                        }
                    }
                }
                // SL2: propagate or reject scope-limited closure on assignment.
                // If the target is a plain binding, propagate the scope limit so
                // later uses of that binding are still caught. If the target is a
                // field/index (can't be tracked), treat it as an escape.
                // A name rebound stands for what it holds now. Without this a
                // `mut f` reassigned to a second closure still answered with
                // the first one's body.
                if let ExprKind::Ident(target_name) = &target.kind {
                    self.note_named_fn_value(target_name, value);
                    if matches!(value.kind, ExprKind::Closure { .. }) {
                        self.closure_literals.insert(target_name.clone(), value.clone());
                    } else {
                        self.closure_literals.remove(target_name);
                    }
                }
                // SL1: into a name, the limit follows; into a field or an
                // index, `check_flow` has already refused it.
                if let ExprKind::Ident(target_name) = &target.kind {
                    let _decl_block = self.binding_decl_blocks
                        .get(target_name).map(|d| d.block)
                        .unwrap_or(self.current_block);
                } else if let Some(_root) = Self::assign_root(target) {
                    // PT1: a pointer stored into part of a value: the value
                    // now points where it does.
                }
            }
            StmtKind::Return(expr) => {
                if let Some(expr) = expr {
                    self.check_expr(expr);
                    // `return x` hands `x` itself on, the move `handle_assignment`
                    // makes for `let y = x`. Recorded as a moving read so that a
                    // sequence loop's body, which reaches `x` through a capture,
                    // takes it out of the frame rather than copying it.
                    let whole = self.moved_whole(expr);
                    if whole.is_some() {
                        self.moving_reads.insert(expr.id);
                    }
                    self.consume_returned_resources(expr);
                    self.give_away_if_lent(expr, Some("return"));
                    // The value leaves with the return, before the scope's
                    // ensures run: one that reads it is cancelled (C1), as
                    // after any other move.
                    if let Some(name) = whole {
                        if matches!(self.bindings.get(&name), Some(BindingState::Owned)) {
                            self.bindings.insert(name, BindingState::Moved { at: expr.span });
                        }
                    }
                    // Control leaves here, so this is an exit like any other. The
                    // end-of-body check alone misses an early return that skips a
                    // consume or a replacement.
                    self.check_exit_obligations(stmt.span);
                } else {
                    // A bare `return` is an exit too.
                    self.check_exit_obligations(stmt.span);
                }
            }
            StmtKind::While { label, cond, body } => {
                // `while it? as v` binds `v` for the body, as `if` does.
                let saved_parts = self.parts.clone();
                let saved_decls = self.enter_scope();
                let resources_before = self.resource_bindings.clone();
                self.check_expr(cond);
                self.check_chain_resources(cond, &resources_before);
                // `v` is a new value each time round. Carried like a binding
                // from before the loop, the first pass's move made every later
                // pass's `v` maybe-moved (`while pool.pop()? as c { try
                // c.close() }`). Every test of an `&&` chain binds afresh.
                // A resource is owed by the body that got it.
                let present_resource = self.optional_payload_resource(cond);
                let mut clauses = Vec::new();
                Self::and_clauses(cond, &mut clauses);
                let fresh: Vec<String> = clauses.iter().flat_map(|c| self.clause_bound_names(c)).collect();
                self.check_loop_body(body, &fresh, label.as_ref(), false);
                if let Some(ref binding) = present_resource {
                    let span = body.last().map_or(stmt.span, |s| s.span);
                    self.check_present_binding_consumed(binding, span);
                }
                self.parts = saved_parts;
                self.leave_scope(saved_decls);
            }
            StmtKind::WhileLet { label, pattern, expr, body } => {
                self.check_expr(expr);
                let scrutinee_ty = self.node_ty(&expr.id).cloned();
                let saved_parts = self.parts.clone();
                let saved_decls = self.enter_scope();
                let part_of = self.pattern_part_source(expr);
                self.register_pattern_bindings_typed(
                    pattern,
                    scrutinee_ty.as_ref(),
                    expr.span,
                    part_of.as_ref(), self.current_block + 1,
                );
                // SL1: what the pattern binds takes over any limit the
                // scrutinee carries.
                {
                    let mut bound = Vec::new();
                    self.collect_pattern_binding_names(pattern, &mut bound);
                }
                let mut bound = Vec::new();
                self.collect_pattern_binding_names(pattern, &mut bound);
                self.check_loop_body(body, &bound, label.as_ref(), false);
                self.parts = saved_parts;
                self.leave_scope(saved_decls);
            }
            StmtKind::For { label, binding, mutate, iter, body, .. } => {
                self.check_expr(iter);
                self.note_quiet_loop(iter, body);
                let binding_names: Vec<String> = binding.names().iter().map(|s| s.to_string()).collect();
                let saved_decls = self.enter_scope();
                for name in &binding_names {
                    // A loop binding shadows any outer type for its name; with
                    // no entry of its own, lookups fall back to the checker's
                    // type of each use, which is the item's.
                    self.binding_types.remove(name);
                    self.bindings.insert(name.clone(), BindingState::Owned);
                    self.lent_locals.remove(name);
                    // Each iteration's value ends with the body.
                    self.declare(name.clone(), self.current_block + 1, false);
                }
                let iterates_rack = self.rack_iteration_elem(iter);
                if let Some(_elem) = iterates_rack {
                    // The element of a rack iteration is a link, and the binding
                    // needs the type recorded or nothing downstream can tell it is
                    // one — that is what makes it a *derived* link rather than an
                    // untyped name.
                    if let ForBinding::Single(name) = binding {
                        if let Some(ty) = self
                            .node_ty(&iter.id)
                            .and_then(|t| Self::sequence_element(t))
                        {
                            self.binding_types.insert(name.clone(), ty);
                        }
                    }
                }
                // LP14/LP16: track for-mutate context. A plain `for` over a
                // place holds it too (LP8): `v.clear()` inside `for x in v`
                // panicked natively and the interpreter walked the old items.
                // Only over the place itself — `for x in v.clone()` walks a
                // copy and leaves `v` free.
                // A lazy chain off a place, `m.keys()` or `v.filter(f)`, walks
                // the place as it goes (type.sequence), so it holds it too.
                let walks_place = matches!(iter.kind, ExprKind::Ident(_) | ExprKind::Field { .. } | ExprKind::Index { .. })
                    || (matches!(iter.kind, ExprKind::MethodCall { .. })
                        && self.node_ty(&iter.id).is_some_and(|t| {
                            rask_check::receiver_name(t, &self.program.types).as_deref() == Some("Sequence")
                        }));
                let held = if *mutate || walks_place { self.held_source(iter) } else { None };
                let pushed = held.is_some();
                if let Some(root) = held {
                    self.active_for_mutates.push(ForMutateInfo {
                        root,
                        binding_names: binding_names.clone(),
                    });
                }
                let saved_items = self.borrowed_loop_items.clone();
                let saved_parts = self.parts.clone();
                for name in &binding_names {
                    self.parts.remove(name);
                }
                let lender = if *mutate || (self.keeps_own_items && rask_check::lent_items::rooted_at_self(iter)) {
                    None
                } else {
                    self.loop_lender(iter)
                };
                // PT1: a pointer into an item points into the collection.
                let _lends = *mutate || lender.is_some();
                for name in &binding_names {
                    match &lender {
                        Some(from) => {
                            let item = LoopItem {
                                span: stmt.span,
                                from: from.0.clone(),
                                decl: self.decl_id(name),
                            };
                            self.borrowed_loop_items.insert(name.clone(), item);
                        }
                        None => {
                            self.borrowed_loop_items.remove(name);
                        }
                    }
                }
                self.check_loop_body(body, &binding_names, label.as_ref(), false);
                self.borrowed_loop_items = saved_items;
                self.parts = saved_parts;
                self.leave_scope(saved_decls);
                if pushed {
                    self.active_for_mutates.pop();
                }
            }
            StmtKind::Loop { label, body } => {
                self.check_loop_body(body, &[], label.as_ref(), true);
            }
            StmtKind::Break { label, value } => {
                if let Some(v) = value {
                    self.check_expr(v);
                    // `break c` carries `c` out as the loop's value: a move,
                    // as `let d = c` is. Left owned, an `ensure` on `c` ran
                    // and closed what the loop handed out.
                    if let Some(name) = self.moved_whole(v) {
                        if self.bindings.get(&name).is_some_and(Self::is_available) {
                            self.give_away_if_lent(v, Some("break"));
                            self.consume_returned_resources(v);
                            self.bindings.insert(name, BindingState::Moved { at: v.span });
                        }
                    } else {
                        self.consume_returned_resources(v);
                    }
                }
                self.record_loop_exit(label.as_ref());
            }
            StmtKind::Continue(label) => {
                Self::record_loop_edge(&mut self.loop_continues, label.as_ref(), &self.bindings);
            }
            StmtKind::Ensure { body, else_handler } => {
                // What the body consumes is committed, found by the same walk
                // that finds consumes anywhere else. Matching the shape of the
                // body instead saw `ensure latch.release()` but not
                // `ensure log.set(latch.release())` (#1301).
                let prev = self.ensure_at.replace(stmt.span);
                let outer = std::mem::take(&mut self.ensure_consumes);
                self.check_block(body);
                let consumed = std::mem::replace(&mut self.ensure_consumes, outer);
                self.ensure_at = prev;
                if let Some((_name, handler)) = else_handler {
                    self.check_block(handler);
                }
                self.watch_ensure(stmt, consumed);
            }
            StmtKind::Comptime(body) => {
                self.check_block(body);
            }
            StmtKind::ComptimeFor { iter, body, .. } => {
                self.check_expr(iter);
                self.check_block(body);
            }
            StmtKind::Discard { name, name_span: _ } => {
                // A binding already gone can't be discarded again (D1).
                match self.bindings.get(name) {
                    _ => {}
                }
                // D3, a resource can't be discarded, is the checker's: it
                // knows the type. Here the binding just ends, so a rejected
                // `discard` isn't also reported as a resource never consumed.
                self.resource_bindings.remove(name);
                self.bindings.insert(name.clone(), BindingState::Discarded { at: stmt.span });
            }
        }
    }

    fn check_expr(&mut self, expr: &Expr) {
        let before = self.watch_snapshot();
        self.check_expr_inner(expr);
        self.watch_record(before, expr);
    }

    fn check_expr_inner(&mut self, expr: &Expr) {
        match &expr.kind {
            ExprKind::Ident(name) => {
                // Check if this identifier is used after move
                if let Some(state) = self.bindings.get(name) {
                    // PT3: a pointer whose pointee went is reported as that,
                    // unless this reads a part of the value that holds none.
                    if let BindingState::PointerDead { at: _ } = state {
                        return;
                    }
                    let Some(state) = self.bindings.get(name) else { return };
                    match state {
                        BindingState::Moved { at: _ } => {
                            // The binding's own reason first: an `Owned` box reads
                            // as its payload type, so going by the node's type
                            // blamed the copy threshold and suggested `.clone()`
                            // on something that had just been freed (#819).
                        }
                        BindingState::MaybeMoved { at: _ } => {
                            // The binding's own reason first: an `Owned` box reads
                            // as its payload type, so going by the node's type
                            // blamed the copy threshold and suggested `.clone()`
                            // on something that had just been freed (#819).
                        }
                        _ => {}
                    }
                }
            }
            ExprKind::Int(_, _) | ExprKind::Float(_, _) | ExprKind::String(_)
            | ExprKind::StringInterp(_) | ExprKind::Bytes(_)
            | ExprKind::Char(_) | ExprKind::Bool(_) | ExprKind::None | ExprKind::GenericName { .. } => {}

            ExprKind::Binary { left, op: _, right } => {
                self.check_expr(left);
                self.check_expr(right);
            }
            ExprKind::Unary { op, operand } => {
                self.check_expr(operand);
                // `Heap(x)` moves `x` into the box (mem.heap/HP4), wherever it
                // sits: a binding, an argument, a variant's payload. Only the
                // plain-binding case was ever recorded — by the binding, not by
                // the `Heap` — so `Conns.More(c, Heap(rest))` left `rest` owing
                // after it had gone into the list, and a linked list of
                // resources couldn't be built one node at a time.
                if matches!(op, UnaryOp::Heap) {
                    self.consume_into_owner(operand, Sink::Heap);
                }
            }
            ExprKind::Call { func, args } => {
                self.check_expr(func);
                self.check_taken_call(expr);
                // #296/PM3: a `take` parameter consumes its argument with no
                // call-site marker. Look up the callee's take-parameter positions.
                let callee_takes: Option<Vec<bool>> = if let Some(name) = func.name() {
                    // `drop` is a compiler builtin, so it has no declaration in
                    // `decls` for the take-parameter scan to find — and without
                    // that, `drop(p)` didn't consume `p`: the leak was reported on
                    // a value that had just been freed, and freeing it twice drew
                    // no error at all (#819). mem.owned/OW3 says it consumes.
                    if name == "drop" && self.is_builtin_call(func) {
                        self.check_drop_of_a_field(args);
                        Some(vec![true])
                    } else {
                        self.callee_take_params(func)
                    }
                } else {
                    self.callee_take_params(func)
                };
                let callee_deletings: Option<Vec<bool>> = if let Some(name) = func.name() {
                    self.fn_deleting_params.get(name).cloned()
                } else {
                    None
                };
                let mut deleting_args: Vec<Expr> = Vec::new();
                let _rack_args = self.rack_arg_roots(args);
                let is_yield = func.name().is_some_and(|n| self.yield_params.contains(n));
                for (i, arg) in args.iter().enumerate() {
                    // A yield lends what it's handed for one call, and a
                    // tuple built for it carries that loan without keeping
                    // its parts: `enumerate`'s `yield((i, x))` (SEQ44).
                    match &arg.expr.kind {
                        ExprKind::Tuple(parts) if is_yield => parts.iter().for_each(|p| self.check_expr(p)),
                        _ => self.check_expr(&arg.expr),
                    }
                    let known_mode = callee_takes.as_ref().and_then(|t| t.get(i)).copied();
                    let is_take_param = known_mode.unwrap_or(false);
                    // SL4: a scope-limited closure handed to a *borrow*
                    // parameter doesn't escape. PM6 says a borrowed parameter
                    // can't be given away or stored in an aggregate, so the
                    // only way out of the callee is the return value — and the
                    // limit rides along with it. That's the whole middleware
                    // shape: `logging(handler)` borrows the handler and answers
                    // a closure over it, which lives as long as the handler
                    // does. A `take` parameter is the real escape: the callee
                    // keeps it and the caller can't see where it goes (SL2).
                    // Passing a rack to a `deleting` parameter revokes every link
                    // local into it — but not until the rest of the arguments have
                    // been checked, or a link passed alongside it reads as already
                    // dead at its own call.
                    if callee_deletings
                        .as_ref()
                        .and_then(|d| d.get(i))
                        .copied()
                        .unwrap_or(false)
                    {
                        deleting_args.push(arg.expr.clone());
                    }
                    let callee_name = match &func.kind {
                        ExprKind::Ident(n) => Some(n.clone()),
                        _ => None,
                    };
                    if is_take_param {
                        // LP16: reject passing for-mutate binding to take parameter
                        // Inside an `ensure` body the call runs at scope exit,
                        // so the value is still the frame's until then — that
                        // deferral is what `ensure` is. The method form already
                        // said so (`is_take_self_method` below is guarded the
                        // same way); a plain call was not, so `ensure drop(p)`
                        // marked the box moved on the spot and every later read
                        // of `p` was a use-after-move. That is the form
                        // `mem.heap` documents for exactly this, and the only
                        // reason to write it is to go on using the box (#882).
                        // `drop(src.items)` has its own message (E0890).
                        let _callee = callee_name.clone().unwrap_or_else(|| "this call".to_string());
                        self.consume_arg_or_commit(&arg.expr, callee_name.as_deref());
                    }
                }
                // W2/LP14: an argument handed to a parameter the callee resizes.
                // A closure called by name does what its body does, deletes
                // included.
                if let Some(name) = func.name() {
                    if let Some(lit) = self.closure_literals.get(name).cloned() {
                        self.replay_closure_deletes(&lit, expr.span);
                    }
                }
            }
            ExprKind::MethodCall { object, method, type_args: _, args } => {
                self.check_taken_call(expr);
                self.check_expr(object);
                // #296/PM3: consume arguments bound to `take` parameters. T1: a
                // channel `send` is one (`send(self, take value: T)`).
                let method_takes: Option<Vec<ParamMode>> = self.method_param_modes(expr.id, object, method);
                let mut rack_args = self.rack_arg_roots(args);
                // For a method call the receiver is an argument too.
                if let Some(root) = self.rack_root_of_arg(object) {
                    if !rack_args.contains(&root) {
                        rack_args.push(root);
                    }
                }
                // `deleting` on a method: the receiver carries it as often as a
                // parameter does, and a call has to revoke the caller's links
                // either way.
                let mut method_deleting_args: Vec<Expr> = Vec::new();
                if let Some(recv_ty) = self.receiver_type_name(object) {
                    if let Some((self_deleting, param_deleting)) =
                        self.method_deleting.get(&(recv_ty, method.clone())).cloned()
                    {
                        if self_deleting {
                            method_deleting_args.push((**object).clone());
                        }
                        for (i, arg) in args.iter().enumerate() {
                            if param_deleting.get(i).copied().unwrap_or(false) {
                                method_deleting_args.push(arg.expr.clone());
                            }
                        }
                    }
                }
                for (i, arg) in args.iter().enumerate() {
                    self.check_expr(&arg.expr);
                    // SL2: scope-limited closure passed as method argument
                    let is_take_param = matches!(
                        method_takes.as_ref().and_then(|t| t.get(i)),
                        Some(ParamMode::Take)
                    );
                    // SL4, as above: only a `take` parameter keeps it.
                    let _known_mode = method_takes
                        .as_ref()
                        .and_then(|t| t.get(i))
                        .map(|m| matches!(m, ParamMode::Take));
                    if is_take_param {
                        // LP16: reject passing for-mutate binding to take parameter
                        let _callee = match Self::render_place(object) {
                            Some(o) => format!("{}.{}", o, method),
                            None => method.clone(),
                        };
                        self.consume_arg_or_commit(&arg.expr, Some(method.as_str()));
                    }
                }
                // A clone is a value of its own: it carries what the receiver
                // carries but doesn't borrow the receiver, same as a take.
                let _lends_receiver = method != "clone" && !self.is_take_self_method(object, method);
                // `List.Cons(1, rest)` — a variant constructor takes its payload by
                // value, so a box handed to one is consumed. After the args have
                // been read, same reason as the struct literal above.
                if self.names_a_variant(object, method) {
                    self.consume_owned_into_aggregate(expr);
                }
                // A delete names its victim only if the argument is a link this
                // body can vouch for: one `insert` handed over, or one a caller
                // passed by `take`. Anything else — a field read, an iteration
                // binding, a call result — may alias any node in the rack, so
                // every *derived* link local has to die with it. And a delete of
                // an unvouched-for link is not a named delete at all: it takes
                // everything, the same way `clear` does.
                if method == "delete" && self.receiver_type_name(object).as_deref() == Some("Rack")
                {
                    let named = args.first().is_some_and(|a| self.is_identified_link(&a.expr));
                    if let Some(a) = args.first() {
                        if let ExprKind::Ident(name) = &a.expr.kind {
                            // The link named here dies with its node (RK5). It
                            // used to die as a side effect of `delete`'s `take
                            // link` parameter consuming it — but a `Link<T>` is
                            // a machine word naming a node, so it copies, and
                            // `consume_arg` rightly leaves a Copy value alone.
                            // Killing it here says what is actually true: the
                            // node is gone, so every name for it is dead.
                            self.mark_moved(name.clone(), expr.span);
                        }
                    }
                    let _victim = if named {
                        args.first().and_then(|a| a.expr.name()).map(str::to_string)
                    } else {
                        None
                    };
                }
                // `rack.clear()` deletes every node at once, and `rack.apply(ops)`
                // the ones `ops` recorded. Neither names a link, so a local link
                // into that rack has to die here the same way it would at an
                // explicit `delete`; otherwise the checkless read the whole
                // model rests on reads freed memory.
                // RK20: a function a `Staged` buffer keeps until it applies
                // may not hold a link of its own. The buffer's links are
                // checked at the apply; one in a closure environment isn't.
                if self.receiver_type_name(object).as_deref() == Some("Staged") {
                    for _a in args {
                        // Written in place or bound to a name first.
                    }
                }
                // W2/LP14: a size change to what a `with` or `for mutate`
                // holds a place in, through the receiver or an argument.
                // PT1: a pointer handed to a method that keeps it
                // (`ptrs.push(p)`): the receiver now points where it does.
                // PT4: `p.write(v)` where `p` points into a held place.
                // A `take self` method consumes its receiver.
                let takes_self = self.is_take_self_method(object, method);
                if let (true, Some(ensure_at)) = (takes_self, self.ensure_at) {
                    self.commit_in_ensure(object, ensure_at);
                } else if takes_self {
                    match &object.kind {
                        ExprKind::Ident(name) => {
                            let name = name.clone();
                            let sink = method.clone();
                            // A `mutate` parameter consumed as a receiver
                            // (`b.build()`) is given away the same as one
                            // passed to a `take` parameter: taken, so the
                            // write that refills the slot has nothing to free.
                            if self.mutate_params.contains_key(&name)
                                && !self.node_ty(&object.id).is_some_and(|t| self.is_copy(t))
                            {
                                self.mutate_param_moves.insert(object.id);
                            }
                            self.consume_binding(&name, expr.span, Some(&sink));
                        }
                        // `w.conn.close()` — the receiver is a field, so the
                        // binding itself isn't moved (`w.label` stays readable),
                        // but the field it owed is paid. Only the named field:
                        // discharging the whole holder is how `p.a.close()` came
                        // to silently cover `p.b` (#828).
                        ExprKind::Field { .. } => {
                            self.note_field_consumed(object);
                            let (root, path) = Self::extract_root_and_fields(object);
                            // A field of a borrowed parameter isn't the body's
                            // to consume: `o.bag.finish()` on a plain `o`
                            // consumed the caller's `bag`, and the caller
                            // went on reading it.
                            if let (Some(root), Some(path)) = (root, path) {
                                self.pay_field_debt(&root, &path);
                            }
                        }
                        // `obj.get(k)!.as_array()`: the lookup lends the value
                        // and the container keeps it. A `take self` method
                        // given it is its second owner (#1429).
                        _ => {}
                    }
                }
            }
            ExprKind::Field { object, field: _ } | ExprKind::OptionalField { object, field: _ } => {
                self.check_expr(object);
            }
            ExprKind::DynamicField { object, field_expr } => {
                self.check_expr(object);
                self.check_expr(field_expr);
            }
            ExprKind::Index { object, index } => {
                self.check_expr(object);
                self.check_expr(index);
                // Index creates an instant borrow for growable types
            }
            ExprKind::StructLit { spread, .. } => {
                // Each part moves in as soon as it's read, in written order,
                // so a second mention of the same value sees it gone:
                // `Pair(a: v, b: v)` had two owners of one vector and native
                // freed it twice. Marking a part moved before reading it would
                // turn its own read into a use-after-move.
                self.check_and_consume_parts(expr);
                if let Some(spread) = spread {
                    self.check_expr(spread);
                }
                self.consume_spread(expr);
            }
            ExprKind::Array(_) => {
                self.check_and_consume_parts(expr);
            }
            ExprKind::ArrayRepeat { value, count } => {
                self.check_expr(value);
                self.check_expr(count);
            }
            ExprKind::Tuple(_) => {
                self.check_and_consume_parts(expr);
            }
            ExprKind::Range { start, end, inclusive: _ } => {
                if let Some(start) = start {
                    self.check_expr(start);
                }
                if let Some(end) = end {
                    self.check_expr(end);
                }
            }
            // A task block: its body is a closure node the task keeps, so it
            // goes through the closure rules as a closure handed to a `take`
            // would — carrying its captures (CM1) — except that it runs once
            // and so may consume them (`task_bodies`).
            ExprKind::Spawn { body, .. } if self.borrowing_spawns.contains(&expr.id) => {
                self.check_expr(body);
            }
            ExprKind::Spawn { body, .. } => {
                self.check_expr(body);
                // A closure the block calls by name runs in the task too, on
                // its own copy of what it captured.
                let mut named = Vec::new();
                rask_ast::visit::walk_expr(body, &mut |e| {
                    if let ExprKind::Ident(n) = &e.kind {
                        if let Some(c) = self.closure_literals.get(n) {
                            if !named.iter().any(|(m, _): &(String, Expr)| m == n) {
                                named.push((n.clone(), c.clone()));
                            }
                        }
                    }
                });
            }
            ExprKind::Closure { params, body, .. } => {
                // CM1: a closure that outlives its frame carries its captures;
                // one that doesn't points at them. Worked out in
                // `collect_escaping_closures`, not written at the literal —
                // there was never a second legal answer for the compiler to be
                // told.
                let carries = self.closure_carries_captures(expr.id);
                let is_task = self.task_bodies.contains(&expr.id);
                // A task block that borrows its frame (conc.async/B1) points at
                // what it names, and runs once: what it consumes is moved in at
                // the spawn, the rest stays the frame's.
                let borrows_frame = self.borrowing_bodies.contains_key(&expr.id);
                // Collect names from closure params (these shadow outer bindings)
                let param_names: HashSet<String> = params.iter().map(|p| p.name.clone()).collect();

                // Scan body for free variables with field projection tracking (F4)
                let mut captures = Vec::new();
                let mut capture_projections: HashMap<String, Option<Vec<String>>> = HashMap::new();
                self.collect_free_vars_with_projections(body, &param_names, &mut captures, &mut capture_projections);
                self.closure_captures.insert(expr.id, captures.clone());

                // A capture is a use of the outer binding where the closure is
                // made: `let w = v; let f = || v.len()` gave the closure the
                // vector `w` now owned.
                //
                // Maybe-moved too: a task spawned in a loop moved the value in
                // on the turn before (#2023).
                for name in &captures {
                    if matches!(self.bindings.get(name), Some(BindingState::Moved { .. } | BindingState::MaybeMoved { .. })) {
                        let read = Expr { id: expr.id, span: expr.span, kind: ExprKind::Ident(name.clone()) };
                        self.check_expr(&read);
                    }
                }

                // T2/SH7: what this closure takes with it, asked whether it may
                // reach another task. A generic body re-walked for one
                // instantiation sees the same captures; once is enough.
                self.check_task_crossing(expr.id, body, &captures, is_task);
                // CM2: a carried capture moves into the environment, which then
                // owns it. A view (`let src = p.run`) is still its owner's, so
                // carrying one is the second owner S1 forbids; it has to be
                // cloned first, the way a struct field built from it does.
                if carries {
                    for name in &captures {
                        let _read = Expr { id: expr.id, span: expr.span, kind: ExprKind::Ident(name.clone()) };
                    }
                }
                // CM3: what a carrying closure or a task holds without owning.
                // A task frees what it was given (S6), so one that frees a
                // borrowed parameter frees the caller's.
                if carries || is_task {
                    let lent: Vec<String> =
                        captures.iter().filter(|n| self.outlives_this_call(n)).cloned().collect();
                    if !lent.is_empty() {
                        self.lent_captures.insert(expr.id, lent);
                    }
                }

                // Separate resource captures from non-resource captures
                let resource_captures: Vec<String> = captures.iter()
                    .filter(|name| self.resource_bindings.contains(*name))
                    .cloned()
                    .collect();

                // A closure never consumes what it captured (mem.closures/CM4):
                // nothing bounds how many times it runs, so one `close()` in
                // the body is any number of closes. A carrying closure would
                // still move a linear capture into an environment that can
                // never give it up, so that is refused here, at the capture.
                // The value goes in as a `take` argument instead (CP4).
                //
                // Reported after the body: a body that tries to consume the
                // capture gets E0891 there, which says the same thing closer
                // to the mistake. The outer name is moved all the same, so one
                // mistake is one error and not a cascade of "never consumed".
                //
                // A task block is the exception: it runs once, so a resource it
                // captures is its to consume, and it has to (`L1`), the same
                // as a resource a function body acquires.
                // conc.async/S5: a task that leaves its block carries what it
                // names, and a lent parameter isn't the frame's to carry. The
                // task would read it after the caller freed it (#2033). A Copy
                // value is copied in, so it crosses.
                if is_task && !borrows_frame {
                    for name in &captures {
                        let first = Self::first_use(body, name);
                        if self.capture_is_copy(name, first) {
                            continue;
                        }
                        if let Some(_lender) = self.lender_of(name) {
                            // `x: T` is Copy for some `T` and not others, so
                            // each call that fixes `T` decides.
                            let generic = first.and_then(|e| self.program.node_types.get(&e.id)).filter(|t| {
                                t.mentions_type_param(&|n| self.type_params_in_scope.iter().any(|p| p == n))
                            });
                            if let (Some(_ty), Some(_func)) = (generic, self.current_fn) {
                                continue;
                            }
                        }
                    }
                }

                let mut stranded: Vec<(String, Option<String>)> = Vec::new();
                if carries {
                    for name in &captures {
                        if !self.capture_is_copy(name, Self::first_use(body, name)) && !self.outlives_this_call(name) {
                            self.report_part_owner_changed(name, &[], name.clone(), "move", expr.span, None);
                        }
                    }
                    for name in &resource_captures {
                        if !is_task {
                            let ty = self.binding_types.get(name).map(|t| self.program.types.resolve_type_names(t).to_string());
                            stranded.push((name.clone(), ty));
                        }
                        self.moved_captures.entry(expr.id).or_default().push(name.clone());
                        self.mark_moved(name.clone(), expr.span);
                    }
                }

                // CV4: what a closure carries, a clone of it copies, so a
                // carried capture has to be Cloneable. A resource capture
                // already failed above, and a task block is no closure value:
                // nothing clones it.
                //
                // The type is the checker's at the capture's first use, the
                // same read the task-crossing check makes. One that mentions a
                // type parameter is asked again in each instance, where it
                // is the substituted type.

                // Non-resource captures move in the same way.
                if carries {
                    for name in &captures {
                        if !resource_captures.contains(name) {
                            if self.bindings.contains_key(name) {
                                // Copy types stay valid in the outer scope (VS1/VS2).
                                //
                                // Through `capture_is_copy`, which also reads a
                                // parameter's declared type. `binding_types` alone
                                // holds only `let`/`mut` bindings, so a captured
                                // *parameter* looked non-Copy and was marked moved:
                                // `v.filter(|c| c != n)` inside a branch then
                                // reported `n` maybe-moved at the next use, while
                                // the identical code with `n` a local was fine
                                // (#768). Same lookup the borrowing path below
                                // already used.
                                //
                                // SL3: a lent parameter is not the frame's to
                                // give. It is the caller's and is still there
                                // when the call returns, so an escaping closure
                                // borrows it and the limit rides the return
                                // (SL4) — which is the whole sequence protocol:
                                // `Vec.filter(self, pred) -> Sequence<T>`
                                // answers a closure over a borrowed receiver.
                                if !self.capture_is_copy(name, Self::first_use(body, name)) && !self.outlives_this_call(name) {
                                    self.moved_captures.entry(expr.id).or_default().push(name.clone());
                                    // A part is its holder's (`parts`): carrying
                                    // it off is giving it away, and the closure
                                    // would outlive the box.
                                    if self.parts.contains_key(name) {
                                        self.consume_binding(name, expr.span, None);
                                        continue;
                                    }
                                    self.mark_moved(name.clone(), expr.span);
                                }
                            }
                        }
                    }
                }

                // Check closure body with isolated state
                let saved_bindings = self.bindings.clone();
                let saved_resources = self.resource_bindings.clone();
                let saved_ensure = self.ensure_registered.clone();
                // The closure's body runs in a frame of its own: a capture it
                // gives away is the closure's, not the enclosing binding the
                // `ensure` out here names. Creating the closure is where that
                // binding moved, and that was recorded out here.
                let saved_watch = std::mem::take(&mut self.ensure_watch);

                self.resource_bindings.clear();
                self.ensure_registered.clear();

                // A closure parameter is a parameter, and the function rules
                // apply (mem.closures/CP1, CP2, CP4): a borrowed one can't be
                // given away or returned whole, a `take` one is the body's and
                // owes what a `take` parameter owes. Registered as owned,
                // `|p: Vec<i64>| { return p }` handed the caller its own vector
                // back under a second name (#1458).
                let saved_borrowed_params = self.borrowed_params.clone();
                let saved_mutate_params = self.mutate_params.clone();
                // Only this closure's own: an enclosing closure's parameter
                // reached from here is a capture, which the capture rules cover.
                let saved_closure_params = std::mem::take(&mut self.closure_params);
                let saved_parts = self.parts.clone();
                // The closure's parameters shadow outer names only inside it.
                // Left behind, `|v|`'s `Vec` type answered for a later
                // `for v in ...` whose items are `i64`, and pushing `v` read
                // as giving away an owning value (#2093).
                let saved_binding_types = self.binding_types.clone();
                let saved_decls = self.enter_scope();
                for p in params {
                    // A parameter is a new name, whatever an outer `n` was.
                    self.parts.remove(&p.name);
                    self.lent_locals.remove(&p.name);
                    self.bindings.insert(p.name.clone(), BindingState::Owned);
                    self.declare(p.name.clone(), self.current_block + 1, true);
                    self.closure_params.insert(p.name.clone());
                    self.borrowed_params.remove(&p.name);
                    self.mutate_params.remove(&p.name);
                    if p.is_mutate {
                        self.mutate_params.insert(p.name.clone(), p.name_span);
                    } else if !p.is_take {
                        self.borrowed_params.insert(p.name.clone(), (p.name_span, false));
                    }
                }

                // And what each one's type is. `|x|` writes no annotation, so
                // the only place that knows is the checker — it typed the
                // closure itself. Without this a closure parameter had no
                // recorded type, so `is_copy` said no and `pair.push(x)` on an
                // `x: i64` read as a move: the next `pair.push(x * 2)` was
                // rejected as a use after move.
                if let Some(Type::Fn { params: param_tys, .. }) =
                    self.node_ty(&expr.id).cloned()
                {
                    for (p, ty) in params.iter().zip(param_tys.iter()) {
                        self.binding_types.insert(p.name.clone(), ty.ty.clone());
                        // A `take` parameter arrives owed, like a function's.
                        if p.is_take && self.program.types.is_linear_value(&ty.ty) {
                            self.register_resource_binding(&p.name, Some(&ty.ty));
                        }
                    }
                }

                // Every capture is on loan to the body, whether the closure
                // points at it or carries it: the body may read and write it,
                // never give it away (CM4). Nothing bounds how many times a
                // closure runs, so a give-away in the body is any number of
                // them — `twice(|| { c.close() })` closed one handle twice on
                // native (#882, #1318), and `|| b` handed every caller the same
                // `Bag` (#1449).
                //
                // A task block owns what it carried in: it runs once, so giving
                // a capture away there is giving it away once.
                let saved_borrowed_captures = std::mem::take(&mut self.borrowed_captures);
                // A borrowing task's resource captures are tracked like a
                // task's, so a consume or an `ensure` in it is seen; one it
                // leaves alone goes back to the frame, which still owes it, and
                // needs nothing committed inside the task.
                let saved_borrowed_handles = self.borrowed_handles.clone();
                for name in &resource_captures {
                    self.bindings.insert(name.clone(), BindingState::Owned);
                    if is_task || borrows_frame {
                        let ty = self.binding_types.get(name).cloned();
                        self.register_resource_binding(name, ty.as_ref());
                        if borrows_frame {
                            self.borrowed_handles.insert(name.clone());
                        }
                    } else {
                        self.borrowed_captures.insert(name.clone(), expr.span);
                    }
                }
                for name in &captures {
                    if !resource_captures.contains(name) {
                        if !is_task && !borrows_frame && self.bindings.contains_key(name) && !self.capture_is_copy(name, Self::first_use(body, name)) {
                            self.borrowed_captures.insert(name.clone(), expr.span);
                        }
                        self.bindings.insert(name.clone(), BindingState::Owned);
                    }
                }

                // A sequence literal's one parameter is its yield. Any other
                // closure's parameters shadow an outer yield of the same name.
                let saved_yields = self.yield_params.clone();
                for p in params {
                    self.yield_params.remove(&p.name);
                }
                // A closure of the shape a sequence is written as,
                // `func(func(T) -> bool)`, fills a Sequence slot (SEQ36).
                let is_sequence = matches!(
                    self.node_ty(&expr.id),
                    Some(Type::Fn { params: outer, ret })
                        if matches!(**ret, Type::Unit)
                            && matches!(outer.as_slice(), [p] if matches!(&p.ty, Type::Fn { params: inner, ret } if inner.len() == 1 && matches!(**ret, Type::Bool)))
                );
                if let [p] = params.as_slice() {
                    if is_sequence {
                        self.yield_params.insert(p.name.clone());
                    }
                }
                self.check_expr(body);
                self.yield_params = saved_yields;
                // PM2 for the closure's own `mutate` parameters: the caller's
                // slot is still there when the call returns. `|mutate v| { keep
                // = v }` handed `keep` the caller's vector and left the caller
                // a hole, where a named function is refused (E0836).
                {
                    let in_scope_mutate = self.mutate_params.clone();
                    self.mutate_params.retain(|n, _| params.iter().any(|p| p.is_mutate && p.name == *n));
                    let _end = Span::new(body.span.end.saturating_sub(1), body.span.end);
                    self.mutate_params = in_scope_mutate;
                }
                if !matches!(body.kind, ExprKind::Block(_)) {
                    // The implicit return of an expression body, held to the
                    // same second-owner rule as `return`, for the closure's
                    // own parameters. An enclosing function's parameter
                    // reached here is a capture, which has its own check.
                    let in_scope_borrowed = std::mem::take(&mut self.borrowed_params);
                    let in_scope_mutate = std::mem::take(&mut self.mutate_params);
                    for p in params {
                        if let Some(entry) = in_scope_borrowed.get(&p.name) {
                            self.borrowed_params.insert(p.name.clone(), *entry);
                        }
                        if let Some(entry) = in_scope_mutate.get(&p.name) {
                            self.mutate_params.insert(p.name.clone(), *entry);
                        }
                    }
                    self.borrowed_params = in_scope_borrowed;
                    self.mutate_params = in_scope_mutate;
                }

                if borrows_frame {
                    for name in &resource_captures {
                        let used_up = self.ensure_registered.contains(name)
                            || matches!(
                                self.bindings.get(name),
                                Some(BindingState::Moved { .. } | BindingState::MaybeMoved { .. })
                            );
                        if !used_up {
                            self.resource_bindings.remove(name);
                        }
                    }
                }
                // Check resource consumption at closure exit

                // What a borrowing task gave away, on any path through it.
                // Handing one back as the task's value moves it too.
                let taken: Vec<String> = if borrows_frame {
                    let handed_back = self.handed_back_captures(body, &captures);
                    captures
                        .iter()
                        .filter(|n| {
                            handed_back.contains(*n)
                                || self.ensure_registered.contains(*n)
                                || matches!(
                                    self.bindings.get(*n),
                                    Some(BindingState::Moved { .. } | BindingState::MaybeMoved { .. } | BindingState::Discarded { .. })
                                )
                        })
                        .cloned()
                        .collect()
                } else {
                    Vec::new()
                };

                // Restore outer scope
                self.borrowed_handles = saved_borrowed_handles;
                self.bindings = saved_bindings;
                self.resource_bindings = saved_resources;
                self.ensure_registered = saved_ensure;
                self.ensure_watch = saved_watch;
                self.borrowed_captures = saved_borrowed_captures;
                self.borrowed_params = saved_borrowed_params;
                self.mutate_params = saved_mutate_params;
                self.closure_params = saved_closure_params;
                self.parts = saved_parts;
                self.binding_types = saved_binding_types;
                self.leave_scope(saved_decls);

                // A carrying closure took the resource, so the outer scope
                // stops owing it. A borrowing one still owes what it lent.
                if carries {
                    for name in &resource_captures {
                        self.resource_bindings.remove(name);
                    }
                }
                // A borrowing task that gave something it names away has to
                // take its captures instead; the run that follows treats it so.
                if !taken.is_empty() {
                    if let Some(spawn) = self.borrowing_bodies.get(&expr.id) {
                        self.consuming_tasks.insert(*spawn);
                    }
                }
            }
            ExprKind::If { cond, then_branch, else_branch, .. } => {
                // A payload `cond` binds lives in the then-branch only.
                let saved_parts = self.parts.clone();
                let saved_decls = self.enter_scope();
                let resources_before = self.resource_bindings.clone();
                self.check_expr(cond);
                self.check_chain_resources(cond, &resources_before);
                // OPT19: `if x? as c` reads the payload out of `x`. For a linear
                // payload "read out" can only mean moved — a resource can't be
                // copied — so `c` carries the obligation from here and `x` no
                // longer does. Neither half held before: the binding leaked
                // silently and the optional it came from was never registered at
                // all (#827).
                let present_resource = self.optional_payload_resource(cond);
                // A resource the chain's last test binds is owed by the
                // then-branch, as the single-test forms' are.
                let chain_bound: Vec<String> = self
                    .resource_bindings
                    .difference(&resources_before)
                    .filter(|name| present_resource.as_ref() != Some(*name))
                    .cloned()
                    .collect();
                let pre_branch = self.bindings.clone();
                self.check_expr(then_branch);
                self.move_branch_value(then_branch);
                self.parts = saved_parts;
                self.leave_scope(saved_decls);
                if let Some(ref binding) = present_resource {
                    self.check_present_binding_consumed(binding, then_branch.span);
                }
                for binding in &chain_bound {
                    self.check_present_binding_consumed(binding, then_branch.span);
                }
                let then_terminal = Self::is_terminal_expr(then_branch);
                if let Some(else_branch) = else_branch {
                    let after_then = self.bindings.clone();
                    self.bindings = pre_branch;
                    self.check_expr(else_branch);
                    self.move_branch_value(else_branch);
                    let else_terminal = Self::is_terminal_expr(else_branch);
                    if then_terminal && !else_terminal {
                        // then returns — only else state survives
                    } else if else_terminal && !then_terminal {
                        // else returns — only then state survives
                        self.bindings = after_then;
                    } else {
                        self.merge_branch_bindings(&after_then);
                    }
                } else {
                    // No else — the implicit empty branch keeps the pre-branch
                    // state. Merge the then-branch against it so a move or
                    // consumption in the then-branch becomes maybe-moved (#294).
                    let after_then = self.bindings.clone();
                    self.bindings = pre_branch;
                    if !then_terminal {
                        self.merge_branch_bindings(&after_then);
                    }
                }
            }
            ExprKind::IfLet { expr: scrutinee, pattern, then_branch, else_branch, else_binding: _ } => {
                self.check_expr(scrutinee);
                let pre_branch = self.bindings.clone();
                let scrutinee_ty = self.node_ty(&scrutinee.id).cloned();
                let saved_parts = self.parts.clone();
                let saved_decls = self.enter_scope();
                let part_of = self.pattern_part_source(scrutinee);
                let resources_before = self.resource_bindings.clone();
                let mut bound = Vec::new();
                self.collect_pattern_binding_names(pattern, &mut bound);
                // A test that binds nothing reads a place and leaves it whole:
                // `if g is Open` takes nothing out of `g`, so it drops nothing.
                // A temporary is gone after the test, and a linear payload
                // nobody named goes with it.
                if !bound.is_empty() || Self::place_path(scrutinee).is_none() {
                    self.register_pattern_bindings_typed(
                        pattern,
                        scrutinee_ty.as_ref(),
                        scrutinee.span,
                        part_of.as_ref(), self.current_block + 1,
                    );
                }
                // SL1: what the pattern binds takes over any limit the
                // scrutinee carries.
                // A resource the pattern binds lives in the then-branch only, as
                // an `if x? as c` binding does. Left registered past the branch,
                // `if m is Conn as c { return c }` reported `c` as leaked at the
                // function's last line.
                let pattern_bound: Vec<String> = self
                    .resource_bindings
                    .difference(&resources_before)
                    .cloned()
                    .collect();
                self.check_expr(then_branch);
                self.move_branch_value(then_branch);
                self.parts = saved_parts;
                self.leave_scope(saved_decls);
                for binding in &pattern_bound {
                    self.check_present_binding_consumed(binding, then_branch.span);
                }
                let then_terminal = Self::is_terminal_expr(then_branch);
                if let Some(else_branch) = else_branch {
                    let after_then = self.bindings.clone();
                    self.bindings = pre_branch;
                    self.check_expr(else_branch);
                    self.move_branch_value(else_branch);
                    let else_terminal = Self::is_terminal_expr(else_branch);
                    if then_terminal && !else_terminal {
                        // then returns — only else state survives
                    } else if else_terminal && !then_terminal {
                        self.bindings = after_then;
                    } else {
                        self.merge_branch_bindings(&after_then);
                    }
                } else {
                    // No else — merge against the implicit empty branch (#294).
                    let after_then = self.bindings.clone();
                    self.bindings = pre_branch;
                    if !then_terminal {
                        self.merge_branch_bindings(&after_then);
                    }
                }
            }
            ExprKind::Block(stmts) => {
                self.check_block(stmts);
            }
            ExprKind::Match { scrutinee, arms } => {
                self.check_scrutinee(scrutinee);
                let scrutinee_ty = self.node_ty(&scrutinee.id).cloned();
                // L5: matching destructures the scrutinee. For a non-Copy
                // owned binding, ownership transfers into the arms — the
                // arm patterns receive the parts. Mark the scrutinee Moved
                // so the function-exit check doesn't ask the caller to also
                // consume it. Borrowed scrutinees stay borrowed.
                if let ExprKind::Ident(name) = &scrutinee.kind {
                    let owned = matches!(
                        self.bindings.get(name),
                        Some(BindingState::Owned | BindingState::PointerDead { .. })
                    );
                    let needs_move = scrutinee_ty
                        .as_ref()
                        .map_or(false, |ty| !self.is_copy(ty));
                    if owned && needs_move {
                        self.mark_moved(name.clone(), scrutinee.span);
                    }
                }
                // Arms are alternatives, not sequential code: each is checked
                // from the same pre-match state and their end-states join
                // (mem.linear/L1 — every arm must consume). A diverging arm
                // (returns/breaks) contributes nothing to the join.
                let pre_arms = self.bindings.clone();
                let mut merged: Option<HashMap<String, BindingState>> = None;
                let part_of = self.pattern_part_source(scrutinee);
                let saved_parts = self.parts.clone();
                let saved_decls = self.enter_scope();
                for arm in arms {
                    self.parts = saved_parts.clone();
                    self.binding_decl_blocks = saved_decls.decls.clone();
                    self.bindings = pre_arms.clone();
                    // A pattern's bindings belong to their own arm. Left on the
                    // books they were still owed while the *next* arm was being
                    // checked, which reads as that arm standing in a window it
                    // has nothing to do with.
                    let before_arm = self.resource_bindings.clone();
                    self.register_pattern_bindings_typed(
                        &arm.pattern,
                        scrutinee_ty.as_ref(),
                        scrutinee.span,
                        part_of.as_ref(), self.current_block + 1,
                    );
                    // SL1: what the arm binds takes over any limit the
                    // scrutinee carries.
                    {
                        let mut bound = Vec::new();
                        self.collect_pattern_binding_names(&arm.pattern, &mut bound);
                    }
                    // `x => out.push(x)` hands on what the scrutinee lent.
                    let saved_lent = self.lent_locals.clone();
                    for name in arm.pattern.bound_names() {
                        self.lent_locals.remove(name);
                    }
                    if let Some(guard) = &arm.guard {
                        let before_guard = self.resource_bindings.clone();
                        self.check_expr(guard);
                        self.check_chain_resources(guard, &before_guard);
                    }
                    self.check_expr(&arm.body);
                    self.lent_locals = saved_lent;
                    self.move_branch_value(&arm.body);
                    let terminal = Self::is_terminal_expr(&arm.body);
                    self.close_arm_resources(&before_arm, terminal, arm.body.span);
                    if terminal {
                        continue;
                    }
                    let after_arm = self.bindings.clone();
                    merged = Some(match merged {
                        None => after_arm,
                        Some(acc) => {
                            self.bindings = acc;
                            self.merge_branch_bindings(&after_arm);
                            self.bindings.clone()
                        }
                    });
                }
                self.parts = saved_parts;
                self.leave_scope(saved_decls);
                // All arms diverge → code after is unreachable; keep pre-match.
                self.bindings = merged.unwrap_or(pre_arms);
            }
            ExprKind::Try { expr: inner } | ExprKind::Take { place: inner } => {
                self.check_expr(inner);
                // `take p.f` empties the field: a write, for any view of it.
                if matches!(expr.kind, ExprKind::Take { .. }) {
                }
                if matches!(expr.kind, ExprKind::Try { .. }) {
                }
            }
            ExprKind::Catch { value, ref clause } => {
                self.check_expr(value);
                // The handler runs only on failure, so what it consumes doesn't
                // count against the success path.
                let pre_handler = self.bindings.clone();
                self.check_expr(&clause.body);
                self.bindings = pre_handler;
            }
            ExprKind::IsPresent { expr: inner, binding } => {
                self.check_expr(inner);
                // OPT19: `x? as v` introduces `v` in the then-branch, and the pass
                // was dropping the name entirely. Moves happened to be caught
                // anyway — `consume_arg` marks by name whether or not the name was
                // registered — but the *type* was missing, so anything reasoning
                // about what `v` is saw nothing.
                if let Some(name) = binding {
                    // Out of a borrowed optional, `v` is a view of the same
                    // loan: handing it back gave the caller its own vector
                    // under a second name, as `is Arr(a)` did (#1425, #1452).
                    // Out of a place that keeps holding a `Heap`, `v` reads it
                    // where it is: `if (*first).next? as n { drop(n) }` freed
                    // the block `first`'s release frees again.
                    match self.present_part_source(inner) {
                        Some(of) => {
                            self.parts.insert(name.clone(), (inner.span, of));
                        }
                        None => {
                            self.parts.remove(name);
                        }
                    }
                    // `if rows.get(1)? as m` reads the element where it sits,
                    // as `let m = rows.get(1)!` does.
                    self.declare(name.clone(), self.current_block + 1, false);
                    let _lent = self.lent_payload(inner);
                    if let Some(ty) = self.node_ty(&inner.id).cloned() {
                        let narrowed = ty.as_option().cloned().unwrap_or(ty);
                        // SL1: `o? as g` hands `g` any limit `o` carries.
                        self.bindings.insert(name.clone(), BindingState::Owned);
                        if self.type_is_resource(&narrowed) && !self.parts.contains_key(name) {
                            self.resource_bindings.insert(name.clone());
                        } else {
                            self.resource_bindings.remove(name);
                        }
                        // `if n.child? as c` is how an edge is followed, so this
                        // is the main place write permission has to carry over.
                        self.binding_types.insert(name.clone(), narrowed);
                    }
                }
            }
            ExprKind::Unwrap { expr: inner, .. } => {
                self.check_expr(inner);
            }
            ExprKind::IsPattern { expr: scrutinee, pattern } => {
                self.check_scrutinee(scrutinee);
                // What a condition's `is` binds is registered as `if x is P`
                // registers it (the IfLet arm): a resource payload is owed by
                // the branch the chain guards, and a temporary's linear payload
                // nobody named leaks with it. Skipped, `make() is Open(h) &&
                // h.size() > 10 { }` dropped the handle without a word.
                let mut bound = Vec::new();
                self.collect_pattern_binding_names(pattern, &mut bound);
                if !bound.is_empty() || Self::place_path(scrutinee).is_none() {
                    let scrutinee_ty = self.node_ty(&scrutinee.id).cloned();
                    let part_of = self.pattern_part_source(scrutinee);
                    self.register_pattern_bindings_typed(
                        pattern,
                        scrutinee_ty.as_ref(),
                        scrutinee.span,
                        part_of.as_ref(),
                        self.current_block + 1,
                    );
                }
            }
            ExprKind::NullCoalesce { value, default } => {
                self.check_expr(value);
                self.check_fallback(default);
            }
            ExprKind::Cast { expr: inner, ty: _ } => {
                self.check_expr(inner);
            }
            ExprKind::Convert { expr: inner, .. } => {
                self.check_expr(inner);
            }
            ExprKind::UsingBlock { name: _, args, body } => {
                for arg in args {
                    self.check_expr(&arg.expr);
                }
                self.check_block(body);
            }
            ExprKind::WithAs { bindings, body } => {
                let prev_count = self.active_with_bindings.len();
                for binding in bindings {
                    self.check_expr(&binding.source);
                    // W2: Track binding info for structural mutation checking
                    if let ExprKind::Index { object, .. } = &binding.source.kind {
                        if let Some(root) = self.held_source(object) {
                            self.active_with_bindings.push(WithBindingInfo { root });
                        }
                    }
                }
                // Each `as` name is a fresh binding for the body. It used to
                // be left unregistered, so `as b` read the state of whatever
                // `b` was in scope: an earlier `b` that had been moved made
                // every use of the new one a use after move.
                let saved_decls = self.enter_scope();
                let shadowed: Vec<(String, Option<BindingState>, Option<Type>)> = bindings
                    .iter()
                    .map(|b| {
                        let state = self.bindings.insert(b.name.clone(), BindingState::Owned);
                        self.declare(b.name.clone(), self.current_block + 1, false);
                        let ty = self.binding_types.remove(&b.name);
                        (b.name.clone(), state, ty)
                    })
                    .collect();
                let saved_with = self.borrowed_with.clone();
                for b in bindings.iter() {
                    let from = Self::with_source_text(&b.source).unwrap_or_else(|| "its source".to_string());
                    self.borrowed_with.insert(b.name.clone(), (b.source.span, from));
                    // PT1: an element is its collection's storage. A `Shared`
                    // or a link's payload is reached only inside the block, so
                    // a pointer into one dies with the binding.
                    match &b.source.kind {
                        ExprKind::Index { object, .. } => self.record_pointer_lender(&b.name, object),
                        _ => {
                            self.ptr_lenders.remove(&b.name);
                        }
                    }
                }
                self.check_block(body);
                self.check_with_value(bindings, body);
                self.borrowed_with = saved_with;
                self.leave_scope(saved_decls);
                for (name, state, ty) in shadowed.into_iter().rev() {
                    match state {
                        Some(s) => self.bindings.insert(name.clone(), s),
                        None => self.bindings.remove(&name),
                    };
                    match ty {
                        Some(t) => self.binding_types.insert(name, t),
                        None => self.binding_types.remove(&name),
                    };
                }
                self.active_with_bindings.truncate(prev_count);
            }
            ExprKind::Unsafe { body } => {
                self.check_block(body);
            }
            ExprKind::Comptime { body } => {
                self.check_block(body);
            }
            ExprKind::Loop { label, body } => {
                self.check_loop_body(body, &[], label.as_ref(), true);
            }
            ExprKind::Assert { condition, message } | ExprKind::Check { condition, message } => {
                self.check_expr(condition);
                if let Some(msg) = message {
                    self.check_expr(msg);
                }
            }
            ExprKind::Select { arms, .. } => {
                for arm in arms {
                    match &arm.kind {
                        rask_ast::expr::SelectArmKind::Recv { channel, .. } => {
                            self.check_expr(channel);
                        }
                        rask_ast::expr::SelectArmKind::Send { channel, value } => {
                            self.check_expr(channel);
                            self.check_expr(value);
                        }
                        rask_ast::expr::SelectArmKind::Default => {}
                    }
                    self.check_expr(&arm.body);
                }
            }
        }
    }

    /// Check if an expression is terminal (always returns/breaks/continues).
    /// Used to determine that code after a branch is unreachable from that branch.
    fn is_terminal_expr(expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::Block(stmts) => Self::is_terminal_block(stmts),
            _ => false,
        }
    }

    fn is_terminal_block(stmts: &[Stmt]) -> bool {
        stmts.last().map_or(false, |s| match &s.kind {
            StmtKind::Return(_) | StmtKind::Break { .. } | StmtKind::Continue(_) => true,
            StmtKind::Expr(e) => Self::is_terminal_expr(e),
            _ => false,
        })
    }

    /// Whether a binding can still be used (not moved/maybe-moved/discarded).
    fn is_available(state: &BindingState) -> bool {
        matches!(state, BindingState::Owned | BindingState::Borrowed { .. } | BindingState::PointerDead { .. })
    }

    /// Extract the move/discard span from an unavailable state.
    fn unavailable_span(state: &BindingState) -> Option<Span> {
        match state {
            BindingState::Moved { at }
            | BindingState::MaybeMoved { at }
            | BindingState::Discarded { at } => Some(*at),
            _ => None,
        }
    }

    /// Join two binding states at a control-flow merge (O3, mem.linear/L1).
    /// A value gone on some incoming paths but live on others becomes
    /// `MaybeMoved`: later use is an error, and a linear value is not
    /// definitely consumed.
    fn join_binding_states(a: &BindingState, b: &BindingState) -> BindingState {
        let a_gone = !Self::is_available(a);
        let b_gone = !Self::is_available(b);
        match (a_gone, b_gone) {
            // Live on both paths — keep the state (borrows already released),
            // unless a pointer in it died on one of them (PT3).
            (false, false) => match (a, b) {
                (BindingState::PointerDead { .. }, _) => a.clone(),
                (_, BindingState::PointerDead { .. }) => b.clone(),
                _ => a.clone(),
            },
            // Gone on both paths. Definitely unavailable, unless one side is
            // only maybe-gone, which keeps the result maybe.
            (true, true) => {
                if matches!(a, BindingState::MaybeMoved { .. })
                    || matches!(b, BindingState::MaybeMoved { .. })
                {
                    let at = Self::unavailable_span(a)
                        .or_else(|| Self::unavailable_span(b))
                        .unwrap_or(Span::new(0, 0));
                    BindingState::MaybeMoved { at }
                } else {
                    a.clone()
                }
            }
            // Gone on exactly one path — maybe-moved.
            _ => {
                let at = if a_gone {
                    Self::unavailable_span(a)
                } else {
                    Self::unavailable_span(b)
                }
                .unwrap_or(Span::new(0, 0));
                BindingState::MaybeMoved { at }
            }
        }
    }

    /// Merge binding states after two branches join (O3, mem.linear/L1).
    /// `other` holds one branch's post-state; `self.bindings` holds the other's.
    /// Only bindings that existed before the branch (present in both maps) are
    /// merged — branch-local bindings are out of scope after the join.
    /// A value moved on either branch becomes maybe-moved, so any later use is
    /// an error and a linear value consumed on only one path is not treated as
    /// consumed.
    fn merge_branch_bindings(&mut self, other: &HashMap<String, BindingState>) {
        for (name, then_state) in other {
            if let Some(else_state) = self.bindings.get(name) {
                let merged = Self::join_binding_states(else_state, then_state);
                self.bindings.insert(name.clone(), merged);
            }
        }
    }

    /// Handle assignment semantics based on Copy status:
    ///
    /// Copy types (VS1/VS2): implicit bitwise copy, source stays valid.
    /// Non-Copy + `let` (is_mutable=true): move, source invalidated.
    /// Non-Copy + `const` (is_mutable=false): block-scoped borrow.

    /// Is this a `Link<T>`? Both spellings: `Link` resolves to a declared stdlib
    /// struct, so the type arrives as `Generic` after resolution and
    /// `UnresolvedGeneric` before it.
    fn is_link_type(&self, ty: &rask_types::Type) -> bool {
        // `Link<T>?` counts too — an edge field is optional, so reading one out
        // yields the optional shape rather than a bare link, and it is still just
        // a pointer being copied.
        if let Some(inner) = ty.as_option() {
            return self.is_link_type(inner);
        }
        match ty {
            rask_types::Type::UnresolvedGeneric { name, .. } => name == "Link",
            rask_types::Type::Generic { base, .. } => {
                self.program.types.type_name(*base) == "Link"
            }
            _ => false,
        }
    }

    /// First type argument of a generic type, as a comparable string. Used to
    /// pair a `Rack<T>` with the `Link<T>` locals pointing into it.
    fn elem_key(&self, ty: &rask_types::Type) -> Option<String> {
        let ty = ty.as_option().unwrap_or(ty);
        let arg = match ty {
            rask_types::Type::UnresolvedGeneric { args, .. } => args.first()?,
            rask_types::Type::Generic { args, .. } => args.first()?,
            _ => return None,
        };
        match arg {
            rask_types::GenericArg::Type(t) => {
                Some(format!("{}", self.program.types.resolve_type_names(t)))
            }
        }
    }












    /// True if this argument is a link the body can vouch for: an `insert` result,
    /// or a `take` parameter the caller already gave up.
    fn is_identified_link(&self, arg: &Expr) -> bool {
        let ExprKind::Ident(name) = &arg.kind else {
            return false;
        };
        self.take_link_params.contains(name)
    }


    /// Element type key if this expression iterates a `Rack`'s nodes — either
    /// `rack.nodes()`/`rack.links()` or the rack itself.
    fn rack_iteration_elem(&self, iter: &Expr) -> Option<Option<String>> {
        if let ExprKind::MethodCall { object, method, .. } = &iter.kind {
            if matches!(method.as_str(), "nodes" | "links")
                && self.receiver_type_name(object).as_deref() == Some("Rack")
            {
                return Some(
                    self.node_ty(&object.id)
                        .and_then(|ty| self.elem_key(ty)),
                );
            }
        }
        if self.receiver_type_name(iter).as_deref() == Some("Rack") {
            return Some(
                self.node_ty(&iter.id)
                    .and_then(|ty| self.elem_key(ty)),
            );
        }
        None
    }




    /// RK3/RK5 through a closure: calling a closure that deletes from a rack
    /// it captured is that delete, at the call. A named delete kills the link
    /// it names, an unnamed one (`clear`, a link the closure can't vouch for)
    /// every local link into the rack, exactly as if the body were written
    /// at the call. Without this, `let kill = || { r.delete(a) }; kill();
    /// a.v` read the freed node (#1665).
    ///
    /// Only a closure literal bound to a name is seen into; one that arrives
    /// through a parameter has no body here to read.
    /// A rack method that removes nodes the call doesn't name: one its
    /// declaration says shrinks the rack (`clear`, `apply`), other than
    /// `delete`, which names its node.
    fn unnamed_rack_delete(&self, call: &Expr, object: &Expr, method: &str) -> bool {
        method != "delete"
            && self.receiver_type_name(object).as_deref() == Some("Rack")
            && self.program.declared_effects(call.id).shrinks
    }

    fn replay_closure_deletes(&mut self, closure: &Expr, span: Span) {
        let ExprKind::Closure { body, .. } = &closure.kind else { return };
        let mut deletes: Vec<(Expr, Option<String>)> = Vec::new();
        rask_ast::visit::walk_expr(body, &mut |e| {
            let ExprKind::MethodCall { object, method, args, .. } = &e.kind else { return };
            if self.receiver_type_name(object).as_deref() != Some("Rack") {
                return;
            }
            match method.as_str() {
                "delete" => {
                    let named = args
                        .first()
                        .filter(|a| self.is_identified_link(&a.expr))
                        .and_then(|a| a.expr.name())
                        .map(str::to_string);
                    deletes.push(((**object).clone(), named));
                }
                _ if self.unnamed_rack_delete(e, object, method) => deletes.push(((**object).clone(), None)),
                _ => {}
            }
        });
        for (_rack, victim) in deletes {
            match &victim {
                Some(name) => {
                    self.mark_moved(name.clone(), span);
                }
                None => {}
            }
        }
    }



    /// Element type of a sequence type (`Vec<T>`, `Rack<T>`), if it has one.
    fn sequence_element(ty: &rask_types::Type) -> Option<rask_types::Type> {
        let args = match ty {
            rask_types::Type::Generic { args, .. } => args,
            rask_types::Type::UnresolvedGeneric { args, .. } => args,
            _ => return None,
        };
        match args.first()? {
            rask_types::GenericArg::Type(t) => Some((**t).clone()),
        }
    }

    /// Root names of the arguments that carry a `Rack`, deduplicated in order.
    fn rack_arg_roots(&self, args: &[rask_ast::expr::CallArg]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for arg in args {
            if let Some(root) = self.rack_root_of_arg(&arg.expr) {
                if !out.contains(&root) {
                    out.push(root);
                }
            }
        }
        out
    }

    /// The rack-holding parameter an argument hands over, if it hands one.
    /// Asked of the argument's own type, not just its root: `self.hurt` in a
    /// method of a struct holding a rack is a `Vec` field, and a callee given
    /// that has no rack to delete from. Asking the root made
    /// `self.hurt.push(u)` demand `deleting self`.
    fn rack_root_of_arg(&self, arg: &Expr) -> Option<String> {
        let root = Self::extract_root_and_fields(arg).0?;
        if !self.name_holds_rack(&root) {
            return None;
        }
        match self.node_ty(&arg.id) {
            Some(ty) if !self.type_holds_rack(ty, &mut Vec::new()) => None,
            _ => Some(root),
        }
    }

    /// Could a value of this type reach a `Rack`: itself, a field, a type
    /// argument (`Vec<Rack<T>>`, `Wrap<Rack<T>>`), a variant's payload. An
    /// argument that can is a rack the callee may delete from.
    fn type_holds_rack(&self, ty: &rask_types::Type, seen: &mut Vec<rask_types::TypeId>) -> bool {
        use rask_types::{GenericArg, Type, TypeDef};
        if self.type_name_of(ty).as_deref() == Some("Rack") {
            return true;
        }
        let (id, args): (rask_types::TypeId, &[GenericArg]) = match ty {
            Type::Named(id) => (*id, &[]),
            Type::Generic { base, args } => (*base, args.as_slice()),
            Type::Tuple(items) | Type::Union(items) => {
                return items.iter().any(|t| self.type_holds_rack(t, seen));
            }
            Type::Array { elem, .. } => return self.type_holds_rack(elem, seen),
            Type::Result { ok, err } => {
                return self.type_holds_rack(ok, seen) || self.type_holds_rack(err, seen);
            }
            _ => return false,
        };
        if args.iter().any(|GenericArg::Type(t)| self.type_holds_rack(t, seen)) {
            return true;
        }
        if seen.contains(&id) {
            return false;
        }
        seen.push(id);
        match self.program.types.get(id) {
            Some(TypeDef::Struct { fields, .. }) => {
                fields.clone().iter().any(|(_, t)| self.type_holds_rack(t, seen))
            }
            Some(TypeDef::Enum { variants, .. }) => variants
                .clone()
                .iter()
                .any(|(_, ts)| ts.iter().any(|t| self.type_holds_rack(t, seen))),
            _ => false,
        }
    }

    /// Is this name a parameter whose type carries a `Rack`?
    fn name_holds_rack(&self, name: &str) -> bool {
        // `self` has no written type; its type is the owner's.
        if name == "self" {
            if let Some(ty) = &self.self_ty {
                return self.type_holds_rack(ty, &mut Vec::new());
            }
        }
        if let Some(ty) = self.checked_param_type(name) {
            return self.type_holds_rack(ty, &mut Vec::new());
        }
        let Some(Some(written)) = self.param_types.get(name) else { return false };
        match self.type_from_name(written) {
            Some(ty) => self.type_holds_rack(&ty, &mut Vec::new()),
            None => self.type_string_holds_rack(written),
        }
    }

    /// The checker's type for a parameter of the function being checked.
    /// `type_from_name` drops a written type's arguments, so a
    /// `mutate rs: Vec<Rack<Node>>` read as holding no rack.
    fn checked_param_type(&self, name: &str) -> Option<&Type> {
        if !self.param_types.contains_key(name) {
            return None;
        }
        let sig = self.program.fn_sigs.get(&self.current_fn?)?;
        sig.params.iter().find(|(n, _)| n == name).map(|(_, t)| t)
    }

    /// Does a declared type name hold a `Rack` — directly or in a field?
    fn type_string_holds_rack(&self, ty: &TypeExpr) -> bool {
        let Some(base) = ty.name() else { return false };
        if base == "Rack" {
            return true;
        }
        match self.program.types.get_type_id(&base) {
            Some(id) => self.rack_elem_of(&rask_types::Type::Named(id)).is_some(),
            None => false,
        }
    }

    /// Element type of a `Rack<T>`, looking through a struct that holds one.
    fn rack_elem_of(&self, ty: &rask_types::Type) -> Option<String> {
        if self.type_name_of(ty).as_deref() == Some("Rack") {
            return self.elem_key(ty);
        }
        let id = match ty {
            rask_types::Type::Named(id) => *id,
            rask_types::Type::Generic { base, .. } => *base,
            _ => return None,
        };
        let rask_types::TypeDef::Struct { fields, .. } = self.program.types.get(id)? else {
            return None;
        };
        fields
            .clone()
            .into_iter()
            .find_map(|(_, fty)| self.rack_elem_of(&fty))
    }

    fn type_name_of(&self, ty: &rask_types::Type) -> Option<String> {
        match ty {
            rask_types::Type::UnresolvedGeneric { name, .. } => {
                Some(name.to_string())
            }
            rask_types::Type::Generic { base, .. } => {
                let n = self.program.types.type_name(*base);
                Some(n.as_str().to_string())
            }
            rask_types::Type::Named(id) => {
                let n = self.program.types.type_name(*id);
                Some(n.as_str().to_string())
            }
            _ => None,
        }
    }


    /// The variable `expr` moves when it's taken as a value, by
    /// `handle_assignment`'s rule: a whole variable of a type that isn't Copy,
    /// or an `Owned` box whatever its payload. A field or an element borrows
    /// instead, and a Copy value is copied.
    /// `name` was moved at `at`. Only a binding can be: a declared
    /// function's name is a fresh value at each mention (`mem.closures/CV1`),
    /// so `keep(add)` twice moves nothing.
    fn mark_moved(&mut self, name: String, at: Span) {
        if self.bindings.contains_key(&name) {
            self.bindings.insert(name, BindingState::Moved { at });
        }
    }

    fn moved_whole(&self, expr: &Expr) -> Option<String> {
        let ExprKind::Ident(name) = &expr.kind else { return None };
        let ty = self.node_ty(&expr.id)?;
        if self.is_copy(ty) && !self.owned_bindings.contains(name) {
            return None;
        }
        Some(name.clone())
    }

    fn handle_assignment(&mut self, expr: &Expr, span: Span, is_mutable: bool) {
        // `let h = { v }` hands `v` over as `let h = v` does. Nothing moved it,
        // so `v` stayed usable beside the `h` that now owned it.
        if matches!(expr.kind, ExprKind::Block(_)) {
            if let Some(tail) = self.name_yielded(expr) {
                self.handle_assignment(tail, tail.span, is_mutable);
            }
            return;
        }
        if let Some(ty) = self.node_ty(&expr.id) {
            // Copy types: both source and target remain valid (VS1/VS2). An
            // `Owned` box is never one of them however small its payload — there
            // is one owner, and moving it hands that over (#819).
            let names_an_owned_box = match &expr.kind {
                ExprKind::Ident(name) => self.owned_bindings.contains(name),
                _ => false,
            };
            if self.is_copy(ty) && !names_an_owned_box {
                return;
            }

            // Non-Copy types: whole-variable access moves the source (O3);
            // field/index projections create a borrow (mode depends on is_mutable).
            // F1: Extract root binding and optional field projection
            if self.pay_moved_field(expr) {
                return;
            }
            let (root, projection) = Self::extract_root_and_fields(expr);
            if let Some(source_name) = root {
                if projection.is_some() {
                    // Reading a link out of a field copies a pointer and leaves the
                    // field exactly as it was — so it borrows nothing, the same way
                    // a Copy value above borrows nothing. Without this, the ordinary
                    // graph splice `p.next = n.next` reads as an exclusive borrow of
                    // `n` (correct when the field is owned data being moved out) and
                    // collides with the shared borrow `if n.prev? as p` already
                    // holds (analysis.fourth-option).
                    if self.is_link_type(ty) {
                        return;
                    }
                    // F1: Field-projected — borrow the source
                    let _mode = if is_mutable { BorrowMode::Exclusive } else { BorrowMode::Shared };
                } else {
                    // O11: `let x = CONFIG` makes `x` an owner of a value every
                    // function reads. The interpreter emptied the const there,
                    // so the next read of it found nothing.
                    if self.module_consts.contains(&source_name) && !self.bindings.contains_key(&source_name) {
                        self.consume_binding(&source_name, span, None);
                        return;
                    }
                    // A borrowed *parameter* being moved out of is PM6 — giving
                    // away something the caller still owns. Reporting it as a
                    // borrow conflict named the wrong event: nothing is being
                    // mutated in `o.only = next`, and neither the message nor
                    // the fix said `take next` (#818). A closure binds its own
                    // parameters as owned, so it's asked by name too: `keep =
                    // v` in `|v: Vec<string>|` moved the caller's vector into a
                    // capture (#2030). A parameter reached as a capture is the
                    // capture rules' to judge; a task block owns what it carries.
                    let own_param = self.closure_params.contains(&source_name)
                        || matches!(self.bindings.get(&source_name), Some(BindingState::Borrowed { .. }));
                    if own_param && self.borrowed_params.contains_key(&source_name) {
                        self.consume_binding(&source_name, span, None);
                        return;
                    }
                    // A closure's capture moved into another variable is the
                    // capture given away, as `out.push(v)` gives it (CM4).
                    // Only the push was asked: `|| { keep = v }` compiled, and
                    // natively both `v`'s owner and `keep` freed the vector.
                    if self.borrowed_captures.contains_key(&source_name) {
                        self.consume_binding(&source_name, span, None);
                        return;
                    }
                    // Whole-variable assignment: move source regardless of const/mut
                    if let Some(state) = self.bindings.get(&source_name) {
                        match state {
                            BindingState::Borrowed { .. } => {
                                return;
                            }
                            // Already reported. Every caller walks this same
                            // expression with `check_expr` first, and its `Ident`
                            // arm reports the use — at the name rather than at
                            // the whole statement, which is the better underline.
                            // Reporting again here gave one `let z = x` two
                            // identical E0800s at two spans (#1092). There is
                            // still nothing to move.
                            BindingState::Moved { .. } | BindingState::MaybeMoved { .. } => {
                                return;
                            }
                            BindingState::Discarded { at: _ } => {
                                return;
                            }
                            // A loop's element is lent, the same as a part
                            // matched out of a borrowed value: `let q = item`
                            // would be a second owner of what the collection
                            // still holds.
                            BindingState::Owned
                                if self.loop_item(&source_name).is_some()
                                    || self.parts.contains_key(&source_name) =>
                            {
                                self.consume_binding(&source_name, span, None);
                                return;
                            }
                            BindingState::Owned => {}
                            // Its use was reported where `check_expr` met the
                            // name; the move still happens.
                            BindingState::PointerDead { .. } => {}
                        }
                    }
                    self.report_part_owner_changed(&source_name, &[], source_name.clone(), "move", span, None);
                    if matches!(expr.kind, ExprKind::Ident(_)) {
                        self.moving_reads.insert(expr.id);
                    }
                    self.mark_moved(source_name, span);
                }
            }
        }
    }

    /// Does this name hold a value, rather than name a type?
    ///
    /// `Shape.Empty` has the shape of `p.x` and is not a field read at all — it
    /// is a constructor, and there is no source for the binding to be a second
    /// name for. Reading it as a projection rejected `mut out = List.Nil` with
    /// "a field read is a view" and offered `List.Nil.clone()` as the fix, which
    /// means nothing (#1212).
    ///
    /// Every binding and every parameter is registered, so a root that isn't
    /// there is a type, a module, or something else that owns nothing.
    fn names_a_value(&self, root: &str) -> bool {
        self.bindings.contains_key(root)
    }

    /// F1: Extract root binding name and field projection from a field expression.
    /// `state.health` → (Some("state"), Some(["health"]))
    /// `state` → (Some("state"), None)
    /// Complex expressions → (None, None)
    fn extract_root_and_fields(expr: &Expr) -> (Option<String>, Option<Vec<String>>) {
        match &expr.kind {
            ExprKind::Ident(name) => (Some(name.clone()), None),
            ExprKind::Field { object, field } => {
                let (root, fields) = Self::extract_root_and_fields(object);
                if let Some(root) = root {
                    let mut projection = fields.unwrap_or_default();
                    projection.push(field.clone());
                    (Some(root), Some(projection))
                } else {
                    (None, None)
                }
            }
            _ => (None, None),
        }
    }

    /// Container methods that hand the element back where it lives, and the
    /// spelling that hands back a copy instead.
    ///
    /// `m.get(k)` reads the map's value in place — the map still holds it,
    /// which is what makes a plain read cheap. `pop`, `remove` and `take_all`
    /// are deliberately not here: those take the element out, so what comes
    /// back is the caller's.
    const LENDING_METHODS: &'static [(&'static str, &'static str, Option<&'static str>)] = &[
        ("Vec", "get", Some("get_clone")),
        ("Vec", "first", None),
        ("Vec", "last", None),
        ("Map", "get", Some("get_clone")),
    ];

    /// Is this expression a value a container lent out?
    ///
    /// Written as a walk rather than a flag on the type, because the borrow
    /// travels through the shapes a program actually writes around a lookup:
    /// `m.get(k) ?? Vec.new()`, `m.get(k)!`, a local bound to either, an `if`
    /// whose arms both look one up. The value's type says nothing — a
    /// `Vec<i64>` out of `get` and one out of `Vec.new()` are the same type and
    /// different ownership, which is the whole bug.
    fn lent_value(&self, expr: &Expr) -> Option<LentValue> {
        self.lent_value_where(expr, &Self::element_not_copy)
    }

    /// The collection a pick answers with an item of (`Chains::picks_lent_item`).
    fn picks_lent_item<'e>(&self, object: &'e Expr, method: &str) -> Option<&'e Expr> {
        let node_ty = |id: &rask_ast::NodeId| self.node_ty(id);
        rask_check::lent_items::Chains { typed: self.program, node_ty: &node_ty }.picks_lent_item(object, method)
    }

    /// `lent_value`, asking `payload_ok` which payloads count.
    fn lent_value_where(
        &self,
        expr: &Expr,
        payload_ok: &dyn Fn(&Self, &Type) -> bool,
    ) -> Option<LentValue> {
        match &expr.kind {
            ExprKind::MethodCall { object, method, args, .. } => {
                let recv = self.node_ty(&object.id)?;
                let head = match recv {
                    Type::Array { .. } => "array".to_string(),
                    other => self.type_name_of(other)?,
                };
                let (holder_expr, head, _clone_form) = match Self::LENDING_METHODS
                    .iter()
                    .find(|(t, m, _)| *t == head && m == method)
                {
                    Some((_, _, clone_form)) => (object.as_ref(), head, *clone_form),
                    None => {
                        let holder = self.picks_lent_item(object, method)?;
                        let lender = self.node_ty(&holder.id).and_then(|t| self.type_name_of(t)).unwrap_or(head);
                        (holder, lender, None)
                    }
                };
                // A lookup answers `T?`, and the element it lends is the `T`.
                // `rows[0]` answers the element itself: stripping a `?` there
                // judged a `Vec<string?>`'s element by `string`, which is
                // Copy, and the element went back to the caller still the
                // vector's.
                let ty = self.node_ty(&expr.id)?;
                let ty = ty.as_option().unwrap_or(ty);
                if !payload_ok(self, ty) {
                    return None;
                }
                let source = Self::render_place(holder_expr).unwrap_or_else(|| head.to_lowercase());
                let written = if args.is_empty() { "()" } else { "(…)" };
                Some(LentValue {
                    call: format!("{}.{}{}", source, method, written),
                    place: self.element_of(holder_expr),
                })
            }
            // A `with` block's value is its tail's. One rooted at the block's
            // own binding can't leave it (`check_with_value`); one rooted
            // outside is the same view a bare lookup would be.
            ExprKind::WithAs { body, .. } => self.lent_value_where(Self::stmts_tail(body)?, payload_ok),
            // `rows[0]` is the same read `rows.get(0)` is, minus the `T?`.
            ExprKind::Index { object, .. } => {
                let recv = self.node_ty(&object.id)?;
                let head = self.type_name_of(recv)?;
                if !matches!(head.as_str(), "Vec" | "Map") {
                    return None;
                }
                let ty = self.node_ty(&expr.id)?;
                if !payload_ok(self, ty) {
                    return None;
                }
                let holder = Self::render_place(object).unwrap_or_else(|| head.to_lowercase());
                Some(LentValue {
                    call: format!("{}[…]", holder),
                    place: self.element_of(object),
                })
            }
            // The default side is fresh; the lookup side is not, and one path
            // out of two is enough to make the return ambiguous.
            ExprKind::NullCoalesce { value, .. } => self.lent_value_where(value, payload_ok),
            // `rows[0]!` hands on the payload, so the payload is what's judged:
            // a `Vec<Line?>` element is not Copy, the `Line` in it is.
            ExprKind::Try { expr: inner } | ExprKind::Unwrap { expr: inner, .. } => {
                self.lent_unwrapped(inner, self.node_ty(&expr.id)?, payload_ok)
            }
            ExprKind::Ident(name) => self.lent_locals.get(name).cloned(),
            ExprKind::If { then_branch, else_branch, .. } => self
                .lent_value_where(then_branch, payload_ok)
                .or_else(|| else_branch.as_ref().and_then(|b| self.lent_value_where(b, payload_ok))),
            ExprKind::Block(stmts) => {
                Self::stmts_tail(stmts).and_then(|e| self.lent_value_where(e, payload_ok))
            }
            // A field read through a link is the node's field where the rack
            // keeps it (mem.racks/RK2). `return l.v` handed the caller the
            // node's vector, and the rack freed it again.
            ExprKind::Field { object, field }
                if self.node_ty(&object.id).is_some_and(|t| self.is_link_type(t)) =>
            {
                let ty = self.node_ty(&expr.id)?;
                if !payload_ok(self, ty) {
                    return None;
                }
                let link = Self::render_place(object).unwrap_or_else(|| "link".to_string());
                Some(LentValue {
                    call: format!("{}.{}", link, field),
                    place: None,
                })
            }
            // A part of a lent value sits in the holder too: `p.1` of the pair
            // `enumerate().find(…)` picked, `rows[0].name` of the row the
            // vector keeps. The copying method answers the whole element, so
            // the fix is a `.clone()` of the part.
            ExprKind::Field { object, field } => {
                let ty = self.node_ty(&expr.id)?;
                if !payload_ok(self, ty) {
                    return None;
                }
                let lent = self.lent_value_where(object, &|_, _| true)?;
                Some(LentValue {
                    call: format!("{}.{}", lent.call, field),
                    ..lent
                })
            }
            // An arm that names the whole scrutinee hands on what it lent.
            ExprKind::Match { scrutinee, arms } => arms.iter().find_map(|arm| {
                self.lent_value_where(&arm.body, payload_ok).or_else(|| match &arm.pattern.kind {
                    PatternKind::Ident(name) if Self::yields_name(&arm.body, name) => {
                        self.lent_value_where(scrutinee, payload_ok)
                    }
                    _ => None,
                })
            }),
            _ => None,
        }
    }

    /// Does `expr` evaluate to `name` on some path, through the forms
    /// `lent_value_where` follows?
    fn yields_name(expr: &Expr, name: &str) -> bool {
        match &expr.kind {
            ExprKind::Ident(n) => n == name,
            ExprKind::NullCoalesce { value, .. } => Self::yields_name(value, name),
            ExprKind::Try { expr } | ExprKind::Unwrap { expr, .. } => Self::yields_name(expr, name),
            ExprKind::Field { object, .. } => Self::yields_name(object, name),
            ExprKind::If { then_branch, else_branch, .. } => {
                Self::yields_name(then_branch, name)
                    || else_branch.as_ref().is_some_and(|b| Self::yields_name(b, name))
            }
            ExprKind::Block(stmts) => Self::stmts_tail(stmts).is_some_and(|e| Self::yields_name(e, name)),
            ExprKind::Match { arms, .. } => arms.iter().any(|a| Self::yields_name(&a.body, name)),
            _ => false,
        }
    }


    /// A `with` block's value outlives its bindings, so it can't be a view
    /// into one: `with db.read() as d { d.users.get(id) }` handed out the
    /// user the map still held, and a later removal freed it under the reader
    /// (mem.borrowing/S3, W6).
    fn check_with_value(&mut self, bindings: &[rask_ast::expr::WithBinding], body: &[Stmt]) {
        let Some(tail) = Self::stmts_tail(body) else { return };
        let Some(lent) = self.lent_value(tail) else { return };
        let Some((root, _, _)) = &lent.place else { return };
        if !bindings.iter().any(|b| &b.name == root) {
            return;
        }
    }

    /// The tail expression of a block's statements, when it has one.
    fn stmts_tail(stmts: &[Stmt]) -> Option<&Expr> {
        match stmts.last().map(|s| &s.kind) {
            Some(StmtKind::Expr(e)) => Some(e),
            Some(StmtKind::Return(Some(e))) => Some(e),
            _ => None,
        }
    }

    /// The element a holder lends, as a place: `rows` → `rows[…]`.
    fn element_of(&self, holder: &Expr) -> Option<(String, Vec<String>, Option<u32>)> {
        let (root, mut steps) = self.place_of(holder, true)?;
        if !self.names_a_value(&root) {
            return None;
        }
        if !matches!(self.node_ty(&holder.id), Some(Type::Array { .. })) {
            steps.push(replaces::ELEM.to_string());
        }
        Some((root, steps, self.root_symbol(holder)))
    }

    /// `let best = rows.find(p)`: `best` is the element where it sits, so
    /// changing `rows` while `best` is in scope would free it under the
    /// reader (mem.borrowing/S5, E0958). Any payload that isn't Copy: a
    /// string the vector frees is gone as surely as a vector is.
    /// What `inner` lends, judged by `ty`, the payload a `?`, `!` or
    /// present-as takes out of it rather than the optional it answers.
    fn lent_unwrapped(
        &self,
        inner: &Expr,
        ty: &Type,
        payload_ok: &dyn Fn(&Self, &Type) -> bool,
    ) -> Option<LentValue> {
        if !payload_ok(self, ty) {
            return None;
        }
        self.lent_value_where(inner, &|_, _| true)
    }

    /// `lent_value` of the payload `x? as v` binds out of `inner`.
    fn lent_payload(&self, inner: &Expr) -> Option<LentValue> {
        let ty = self.node_ty(&inner.id)?;
        self.lent_unwrapped(inner, ty.as_option().unwrap_or(ty), &Self::element_not_copy)
    }





    /// `drop(h.inner)` on a field of an aggregate — the aggregate owns it.
    ///
    /// Storing a box in a field moves it in, and the aggregate's release gives
    /// it back when the aggregate dies. A hand-drop of the same field is a
    /// second owner, and the two of them ran in that order: the hand-drop freed
    /// the block and the struct's release freed it again, which glibc reports
    /// as "double free detected in tcache 2".
    ///
    /// Making `drop` quietly do nothing on a field was the other way out, and
    /// it is worse — the author wrote a consume and got none, with nowhere to
    /// learn it, and whether `drop(x)` frees anything would depend on whether
    /// `x` is a binding or a projection. So the shape doesn't compile (#1202).
    ///
    /// Only a field of something this frame can see. A local you own is yours
    /// to take apart — `drop(p)` on a `Heap` binding is exactly what
    /// mem.heap/HP3 asks for.
    fn check_drop_of_a_field(&mut self, args: &[rask_ast::expr::CallArg]) {
        let Some(arg) = args.first() else { return };
        let (Some(root), Some(fields)) = Self::extract_root_and_fields(&arg.expr) else {
            return;
        };
        if fields.is_empty() || !self.names_a_value(&root) {
            return;
        }
        let Some(_ty) = self.node_ty(&arg.expr.id).cloned() else { return };
    }








    /// The collection a `with` or `for mutate` holds a place in, as written
    /// and as a path: `rows`, `h.items`, and for a loop `items.iter()` is
    /// `items`. `None` for anything that isn't a name or a field chain.
    fn held_source(&self, expr: &Expr) -> Option<String> {
        let mut place = match &expr.kind {
            ExprKind::MethodCall { object, .. } => object,
            _ => expr,
        };
        // An element is held through its container: resizing `v` moves
        // `v[0]`, so walking `v[0]` holds `v`.
        while let ExprKind::Index { object, .. } = &place.kind {
            place = object;
        }
        self.place_of(place, true).map(|(root, _)| root)
    }


    /// Check if a type is Copy (implicit copy on assignment).
    /// Copy-ness of a captured name. Locals carry a resolved `Type`; a bare
    /// parameter only has its type-annotation string, so fall back to that.
    /// Whether capturing `name` copies it. `read` is an expression reading
    /// the name where it is captured: a `for` item has no recorded type of its
    /// own, so the checker's type there answers for it. Without that, an `i64`
    /// loop item captured by a stored closure read as moved, and so did an
    /// outer `v` of the same name after the loop.
    fn capture_is_copy(&self, name: &str, read: Option<&Expr>) -> bool {
        // A link counts here for the same reason a Copy value does: capturing one
        // copies a pointer into the closure, so it can't dangle and must not
        // scope-limit the closure. Without this, `children.filter(|c| c != n)` —
        // the ordinary "drop this child" idiom — is rejected because `n` reads as
        // a scoped borrow (analysis.fourth-option).
        if let Some(t) = self.binding_types.get(name) {
            return self.is_copy(t) || self.is_link_type(t);
        }
        if let Some(Some(tn)) = self.param_types.get(name) {
            if let Some(t) = self.type_from_name(tn) {
                return self.is_copy(&t) || self.is_link_type(&t);
            }
        }
        if let Some(t) = read.and_then(|e| self.node_ty(&e.id)) {
            return self.is_copy(t) || self.is_link_type(t);
        }
        // A parameter whose annotation didn't resolve: fall back to the spelling,
        // so a `Link<T>` param behaves the same as a resolved one.
        self.param_types
            .get(name)
            .is_some_and(is_written_link)
    }

    /// Resolve a simple type-annotation string to a `Type`. Handles primitives,
    /// plain named types, and a generic spelling reduced to its base name;
    /// anything else returns None (treated as non-Copy, the safe default).
    fn type_from_name(&self, ty: &TypeExpr) -> Option<Type> {
        // `Handle<Item>` has to reach `is_copy`, which answers by base name for
        // `Link` and stays conservative for every other container.
        // Returning None here made a captured `n: Handle<Item>` parameter look
        // non-Copy, so a carrying closure marked it moved (#768). The arguments
        // aren't needed — nothing downstream inspects them.
        if !ty.args().is_empty() {
            return Some(Type::UnresolvedGeneric { name: ty.name()?, args: Vec::new() });
        }
        let name = ty.bare_name()?;
        Some(match name {
            "bool" => Type::Bool,
            "char" => Type::Char,
            "string" => Type::String,
            "bytes" => Type::Bytes,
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
            "isize" => Type::Isize,
            "usize" => Type::Usize,
            _ => return self.program.types.get_type_id(name).map(Type::Named),
        })
    }

    /// Copied rather than moved (mem.value/VS1). A type parameter is when this
    /// function or its owner bounds it by `Copy`.
    fn is_copy(&self, ty: &Type) -> bool {
        self.copy_verdict(ty) == CopyVerdict::Copy
    }

    /// A check that rejects a program asks for `Move`, not `!is_copy`:
    /// `is_copy` counts a type it can't place as a move, and rejecting on
    /// "couldn't tell" would reject on a guess.
    /// Is `name` a type parameter of the function being walked?
    fn names_type_param(&self, name: &str) -> bool {
        self.type_params_in_scope.iter().any(|p| p == name)
    }

    fn copy_verdict_params_move(&self, ty: &Type) -> CopyVerdict {
        self.program.types.copy_verdict_params_move(ty, &|name| self.names_type_param(name), &|name| self.copy_params.contains(name))
    }

    fn copy_verdict(&self, ty: &Type) -> CopyVerdict {
        self.program.types.copy_verdict_with(ty, &|name| self.names_type_param(name), &|name| self.copy_params.contains(name))
    }




    /// Resolve a scrutinee `Type` to a struct's `(name, type)` field list, if
    /// the type names a struct (or a `Generic` whose base is a struct).
    fn struct_fields_for_type(&self, ty: &Type) -> Option<Vec<(String, Type)>> {
        if let Type::Generic { base, args } = ty {
            let subst = self.def_args_subst(*base, args);
            if let Some(rask_types::TypeDef::Struct { fields, .. }) = self.program.types.get(*base) {
                return Some(
                    fields
                        .iter()
                        .map(|(n, t)| (n.clone(), rask_check::substitute_type(t, &subst)))
                        .collect(),
                );
            }
        }
        let id = match ty {
            Type::Named(id) => *id,
            Type::Generic { base, .. } => *base,
            Type::UnresolvedNamed(name) | Type::UnresolvedGeneric { name, .. } => {
                let base = name;
                self.program.types.get_type_id(base)?
            }
            _ => return None,
        };
        match self.program.types.get(id)? {
            rask_types::TypeDef::Struct { fields, .. } => Some(fields.clone()),
            _ => None,
        }
    }

    /// Look up struct fields by struct name. Used when a struct pattern names
    /// the struct directly but the scrutinee type is unresolved.
    fn struct_fields_by_name(&self, name: &str) -> Option<Vec<(String, Type)>> {
        let id = self.program.types.get_type_id(name)?;
        match self.program.types.get(id)? {
            rask_types::TypeDef::Struct { fields, .. } => Some(fields.clone()),
            _ => None,
        }
    }

    /// Find a variant's payload types in the enum that `scrutinee_ty` points to,
    /// or — when scrutinee is a `Result { ok, err }` — search inside `ok` then
    /// `err`. The constructor name may be qualified (`FileError.ReadFailed`)
    /// or bare (`ReadFailed`); the qualified prefix is honored when present.
    fn variant_payload_for(&self, scrutinee_ty: &Type, ctor: &str) -> Option<Vec<Type>> {
        let (enum_name, variant_name) = match ctor.split_once('.') {
            Some((e, v)) => (Some(e.to_string()), v.to_string()),
            None => (None, ctor.to_string()),
        };

        // Qualified: jump straight to the named enum — through the scrutinee
        // when it is that enum, so its type arguments come along.
        if let Some(name) = &enum_name {
            if let Type::Generic { base, args } = scrutinee_ty {
                if self.program.types.get_type_id(name) == Some(*base) {
                    return self.generic_variant_payload(*base, args, &variant_name);
                }
            }
            return self.variant_payload_by_enum(name, &variant_name);
        }

        match scrutinee_ty {
            Type::Named(id) => self.variant_payload_in_def(*id, &variant_name),
            // The payload as this instantiation has it: `Box2<Conn>.Some2(x)`
            // binds a `Conn`, not a `T`. Read off the declaration, `x` was
            // never linear and dropping it went unreported (#1366).
            Type::Generic { base, args } => self.generic_variant_payload(*base, args, &variant_name),
            Type::Result { ok, err } => self
                .variant_payload_for(ok, &variant_name)
                .or_else(|| self.variant_payload_for(err, &variant_name)),
            Type::Union(variants) => variants
                .iter()
                .find_map(|v| self.variant_payload_for(v, &variant_name)),
            Type::UnresolvedNamed(name) | Type::UnresolvedGeneric { name, .. } => {
                let base = name;
                let id = self.program.types.get_type_id(base)?;
                self.variant_payload_in_def(id, &variant_name)
            }
            _ => None,
        }
    }

    fn generic_variant_payload(
        &self,
        base: rask_types::TypeId,
        args: &[rask_types::GenericArg],
        variant: &str,
    ) -> Option<Vec<Type>> {
        let subst = self.def_args_subst(base, args);
        self.variant_payload_in_def(base, variant)
            .map(|ts| ts.iter().map(|t| rask_check::substitute_type(t, &subst)).collect())
    }

    /// A generic declaration's parameters bound to the arguments a type gives them.
    fn def_args_subst(&self, id: rask_types::TypeId, args: &[rask_types::GenericArg]) -> HashMap<String, Type> {
        let params = match self.program.types.get(id) {
            Some(rask_types::TypeDef::Enum { type_params, .. })
            | Some(rask_types::TypeDef::Struct { type_params, .. }) => type_params,
            _ => return HashMap::new(),
        };
        params
            .iter()
            .zip(args)
            .filter_map(|(p, a)| match a {
                rask_types::GenericArg::Type(t) => Some((p.clone(), (**t).clone())),
            })
            .collect()
    }

    fn variant_payload_in_def(&self, id: rask_types::TypeId, variant: &str) -> Option<Vec<Type>> {
        match self.program.types.get(id)? {
            rask_types::TypeDef::Enum { variants, .. } => variants
                .iter()
                .find(|(n, _)| n == variant)
                .map(|(_, ts)| ts.clone()),
            _ => None,
        }
    }

    fn variant_payload_by_enum(&self, enum_name: &str, variant: &str) -> Option<Vec<Type>> {
        let id = self.program.types.get_type_id(enum_name)?;
        self.variant_payload_in_def(id, variant)
    }

    /// Search every registered enum for a variant by bare name. Used as a
    /// fallback when the scrutinee type is unavailable.
    fn variant_payload_by_name(&self, ctor: &str) -> Option<Vec<Type>> {
        if let Some((e, v)) = ctor.split_once('.') {
            return self.variant_payload_by_enum(e, v);
        }
        for def in self.program.types.iter() {
            if let rask_types::TypeDef::Enum { variants, .. } = def {
                if let Some((_, ts)) = variants.iter().find(|(n, _)| n == ctor) {
                    return Some(ts.clone());
                }
            }
        }
        None
    }

    /// Register pattern bindings, walking with scrutinee type info so a linear
    /// position's `_` becomes ER43 and a binding at a linear position is added
    /// to `resource_bindings`. The `pattern_span` is the scrutinee/match-arm
    /// span used for diagnostics. `scrutinee_ty: None` skips ER42/ER43 checks
    /// at the top level — callers without a known type pass None.
    /// `part_of` is what still owns the scrutinee. A loan's bindings are
    /// parts on the same loan, owed by nobody here, and a `_` over a linear
    /// part discards nothing. An aggregate this frame owns keeps only its
    /// `Heap`s: those bindings are parts too, and the rest come out as usual.
    fn register_pattern_bindings_typed(
        &mut self,
        pattern: &Pattern,
        scrutinee_ty: Option<&Type>,
        pattern_span: Span,
        part_of: Option<&PartOf>,
        scope: u32,
    ) {
        let owned = !part_of.is_some_and(|of| !of.held);
        match &pattern.kind {
            PatternKind::Ident(name) => {
                // A variant's name, bare or qualified, tests the tag and binds
                // nothing (the checker says which names are variants). Its
                // payload goes unnamed, so a linear one is dropped. This used
                // to go by the dot alone: a bare `Open` registered a resource
                // binding called `Open`, and a qualified `Got.Open` dropped
                // its `Conn` without a word.
                if let Some(rask_types::PatternTarget::Variant { enum_id: _, variant: _ }) =
                    self.program.pattern_targets.get(&pattern.id)
                {
                    return;
                }
                // Unchecked: a dotted name can't be a binding.
                if name.contains('.') {
                    return;
                }
                self.bindings.insert(name.clone(), BindingState::Owned);
                self.declare(name.clone(), scope, false);
                let part = part_of.filter(|of| {
                    !of.held || scrutinee_ty.is_some_and(|ty| self.pattern_payload_is_borrowed(ty))
                });
                match part {
                    Some(of) => {
                        self.parts.insert(name.clone(), (pattern_span, of.clone()));
                    }
                    None => {
                        self.parts.remove(name);
                    }
                }
                if let Some(ty) = scrutinee_ty {
                    self.binding_types.insert(name.clone(), ty.clone());
                    if owned && self.type_is_resource(ty) && !self.pattern_payload_is_borrowed(ty) {
                        self.resource_bindings.insert(name.clone());
                    }
                }
            }
            PatternKind::Literal(_) | PatternKind::Range { .. } => {
                // Literal/range matches don't bind. Linear values are not
                // comparable, so this position must be primitive — nothing to do.
            }
            PatternKind::Tuple(pats) => {
                let elem_tys = scrutinee_ty.and_then(|ty| match ty {
                    Type::Tuple(elems) => Some(elems.clone()),
                    _ => None,
                });
                for (i, pat) in pats.iter().enumerate() {
                    let pos_ty = elem_tys.as_ref().and_then(|tys| tys.get(i));
                    self.register_pattern_bindings_typed(pat, pos_ty, pattern_span, part_of, scope);
                }
            }
            PatternKind::Struct { name, fields, rest } => {
                let struct_fields = scrutinee_ty
                    .and_then(|ty| self.struct_fields_for_type(ty))
                    .or_else(|| self.struct_fields_by_name(name));
                for (field_name, pat) in fields {
                    let pos_ty = struct_fields
                        .as_ref()
                        .and_then(|fs| fs.iter().find(|(n, _)| n == field_name))
                        .map(|(_, t)| t.clone());
                    self.register_pattern_bindings_typed(pat, pos_ty.as_ref(), pattern_span, part_of, scope);
                }
                // ER43: `..` rest discards every unmentioned linear field.
                if *rest {
                    if let Some(_struct_fields) = struct_fields {
                        let _mentioned: std::collections::HashSet<&str> =
                            fields.iter().map(|(n, _)| n.as_str()).collect();
                    }
                }
            }
            PatternKind::Constructor { name, fields } => {
                let payload_tys = scrutinee_ty
                    .and_then(|ty| self.variant_payload_for(ty, name))
                    .or_else(|| self.variant_payload_by_name(name));
                for (i, pat) in fields.iter().enumerate() {
                    let pos_ty = payload_tys.as_ref().and_then(|tys| tys.get(i));
                    if let PatternKind::Wildcard = &pat.kind {
                        continue;
                    }
                    self.register_pattern_bindings_typed(pat, pos_ty, pattern_span, part_of, scope);
                }
            }
            PatternKind::Or(pats) => {
                // Each alternative binds the same names; let the typed walk
                // mark resources on the first, then de-dup with the rest.
                for pat in pats {
                    self.register_pattern_bindings_typed(pat, scrutinee_ty, pattern_span, part_of, scope);
                }
            }
            PatternKind::TypePat { ty, binding } => {
                if let Some(name) = binding {
                    self.bindings.insert(name.clone(), BindingState::Owned);
                    self.declare(name.clone(), self.current_block + 1, false);
                    match part_of.filter(|of| !of.held) {
                        Some(of) => {
                            self.parts.insert(name.clone(), (pattern_span, of.clone()));
                        }
                        None => {
                            self.parts.remove(name);
                        }
                    }
                    // Resolve the narrowed type to determine linearity, by its
                    // head: `FileError<T>` → `FileError`.
                    let base = ty.name().unwrap_or_default();
                    if let Some(id) = self.program.types.get_type_id(&base) {
                        let narrow_ty = Type::Named(id);
                        self.binding_types.insert(name.clone(), narrow_ty.clone());
                        if owned && self.type_is_resource(&narrow_ty) {
                            self.resource_bindings.insert(name.clone());
                        }
                    }
                }
            }
            _ => {}
        }
    }


    /// Collect free variables with field projection tracking.
    /// `projections` maps captured var name → narrowest field projection used in the closure.
    fn collect_free_vars_with_projections(
        &self,
        expr: &Expr,
        locals: &HashSet<String>,
        out: &mut Vec<String>,
        projections: &mut HashMap<String, Option<Vec<String>>>,
    ) {
        self.collect_free_vars_inner(expr, locals, out, projections);
    }

    // ---- Which closures outlive the frame that built them ----

    /// A closure that outlives its frame has to carry its captures; one that
    /// doesn't can point at them. That isn't a choice — a closure handed to a
    /// task or stored in a field would be reading a dead frame otherwise — so
    /// the compiler decides it rather than asking for a word at the literal.
    ///
    /// Collected up front, before any body is walked, because the literal is
    /// where the captures are taken and the escape is usually a line or two
    /// further down: `let f = || { … }` says nothing, `store(f)` says it all.
    /// Still function-local — nothing here reads past the body it is walking.
    ///
    /// Where a closure ends up outliving the frame:
    ///
    /// - handed to a `take` parameter
    /// - the body of a task block (`spawn { … }`), which the task keeps
    /// - returned
    /// - stored into a struct field, or assigned through a field or an index
    ///
    /// A borrow parameter is not on the list: PM6 says the callee can't keep
    /// what it borrowed, so the closure dies with the call.
    fn collect_escaping_closures(&mut self, decls: &[Decl]) {
        for decl in decls {
            match &decl.kind {
                DeclKind::Fn(f) => self.escapes_in_fn(f),
                DeclKind::Struct(s) => {
                    for m in &s.methods { self.escapes_in_fn(m); }
                }
                DeclKind::Enum(e) => {
                    for m in &e.methods { self.escapes_in_fn(m); }
                }
                DeclKind::Impl(i) => {
                    for m in &i.methods { self.escapes_in_fn(m); }
                }
                // `test` and `benchmark` bodies are function bodies, and the
                // task tests live in them.
                DeclKind::Test(t) => self.escapes_in_body(&t.body),
                DeclKind::Benchmark(b) => self.escapes_in_body(&b.body),
                _ => {}
            }
        }
    }

    /// The captures a block hands back whole as its value: the tail
    /// expression or a `return`, a captured name or a field path under one
    /// that doesn't copy. The value leaves with the task's result.
    fn handed_back_captures(&self, body: &Expr, captures: &[String]) -> HashSet<String> {
        let mut out = HashSet::new();
        let mut note = |v: &Expr| {
            if matches!(v.kind, ExprKind::Ident(_) | ExprKind::Field { .. })
                && self.node_ty(&v.id).is_some_and(|t| !self.is_copy(t))
            {
                if let Some((root, _)) = Self::side_place(v) {
                    if captures.contains(&root) {
                        out.insert(root);
                    }
                }
            }
        };
        let ExprKind::Block(stmts) = &body.kind else {
            note(body);
            return out;
        };
        if let Some(Stmt { kind: StmtKind::Expr(v), .. }) = stmts.last() {
            note(v);
        }
        rask_ast::visit::walk_expr(body, &mut |e| {
            for st in Self::own_stmts(e) {
                if let StmtKind::Return(Some(v)) = &st.kind {
                    note(v);
                }
            }
        });
        out
    }

    fn escapes_in_fn(&mut self, f: &FnDecl) {
        self.places_in_walk = f.params.iter().filter(|p| p.is_mutate).map(|p| p.name.clone()).collect();
        self.escapes_in_body(&f.body);
        self.places_in_walk.clear();
    }

    fn escapes_in_body(&mut self, body: &[Stmt]) {
        let mut named: HashMap<String, Vec<rask_ast::NodeId>> = HashMap::new();
        self.escapes_in_stmts(body, &mut named);
    }

    fn escapes_in_stmts(&mut self, body: &[Stmt], named: &mut HashMap<String, Vec<rask_ast::NodeId>>) {
        for w in borrowed_tasks::windows(body) {
            if self.carrying_tasks.contains(&w.spawn.id) {
                continue;
            }
            self.borrowing_spawns.insert(w.spawn.id);
            self.borrowing_bodies.insert(w.body.id, w.spawn.id);
        }
        for stmt in body {
            self.escapes_in_stmt(stmt, named);
        }
    }

    fn escapes_in_stmt(&mut self, stmt: &Stmt, named: &mut HashMap<String, Vec<rask_ast::NodeId>>) {
        match &stmt.kind {
            StmtKind::Let { name, init, .. } | StmtKind::Mut { name, init, .. } => {
                self.places_in_walk.remove(name);
                self.escapes_in_expr(init, named);
                let carried = self.closure_ids_of(init, named);
                if carried.is_empty() { named.remove(name); }
                else { named.insert(name.clone(), carried); }
            }
            StmtKind::Assign { target, value, .. } => {
                self.escapes_in_expr(value, named);
                self.escapes_in_expr(target, named);
                // Through a field or an index the closure lands in something
                // that outlives the assignment; a plain name is just a rebind,
                // unless it names storage outside the frame (`places_in_walk`).
                let local = match &target.kind {
                    ExprKind::Ident(name) if !self.places_in_walk.contains(name) => Some(name),
                    _ => None,
                };
                if let Some(name) = local {
                    let carried = self.closure_ids_of(value, named);
                    if carried.is_empty() { named.remove(name); }
                    else { named.insert(name.clone(), carried); }
                } else {
                    self.mark_escaping(value, named);
                }
            }
            StmtKind::Return(Some(e)) => {
                self.escapes_in_expr(e, named);
                self.mark_escaping(e, named);
            }
            StmtKind::Break { value: Some(e), .. } => {
                self.escapes_in_expr(e, named);
                self.mark_escaping(e, named);
            }
            StmtKind::Expr(e) => self.escapes_in_expr(e, named),
            StmtKind::LetTuple { init, .. } | StmtKind::MutTuple { init, .. } => self.escapes_in_expr(init, named),
            StmtKind::LetPattern { init, else_branch, .. } => {
                self.escapes_in_expr(init, named);
                if let Some(e) = else_branch {
                    self.escapes_in_expr(e, named);
                }
            }
            StmtKind::While { cond, body, .. } => {
                self.escapes_in_expr(cond, named);
                self.escapes_in_stmts(body, named);
            }
            StmtKind::WhileLet { expr, body, .. } => {
                self.escapes_in_expr(expr, named);
                self.escapes_in_stmts(body, named);
            }
            StmtKind::For { iter, body, .. } | StmtKind::ComptimeFor { iter, body, .. } => {
                self.escapes_in_expr(iter, named);
                self.escapes_in_stmts(body, named);
            }
            StmtKind::Loop { body, .. } | StmtKind::Comptime(body) => {
                self.escapes_in_stmts(body, named)
            }
            StmtKind::Ensure { body, else_handler } => {
                self.escapes_in_stmts(body, named);
                if let Some((_, handler)) = else_handler {
                    self.escapes_in_stmts(handler, named);
                }
            }
            StmtKind::Return(None) | StmtKind::Break { value: None, .. }
            | StmtKind::Continue(_) | StmtKind::Discard { .. } => {}
        }
    }

    fn escapes_in_expr(&mut self, expr: &Expr, named: &mut HashMap<String, Vec<rask_ast::NodeId>>) {
        rask_ast::visit::walk_expr_pruned(expr, &mut |e| {
            match &e.kind {
                ExprKind::Call { func, args } => {
                    let takes = self.callee_take_params(func);
                    for (i, arg) in args.iter().enumerate() {
                        if takes.as_ref().and_then(|t| t.get(i)).copied().unwrap_or(false) {
                            self.mark_escaping(&arg.expr, named);
                        }
                    }
                    true
                }
                ExprKind::MethodCall { object, method, args, .. } => {
                    let modes = self.method_param_modes(e.id, object, method);
                    for (i, arg) in args.iter().enumerate() {
                        let takes = matches!(
                            modes.as_ref().and_then(|m| m.get(i)),
                            Some(ParamMode::Take)
                        );
                        if takes {
                            self.mark_escaping(&arg.expr, named);
                        }
                    }
                    true
                }
                ExprKind::StructLit { fields, .. } => {
                    for field in fields {
                        self.mark_escaping(&field.value, named);
                    }
                    true
                }
                // Statement order decides what a name stands for, and the
                // expression walk has none, so the statement walker takes these.
                // Every shape that holds statements has to be here: `using
                // Multitasking { … }` is where the spawns live, and routing it
                // through the plain walk instead lost the `let f = || …` that
                // `store(f)` two lines down needs.
                ExprKind::Block(body)
                | ExprKind::Unsafe { body } | ExprKind::Comptime { body }
                | ExprKind::Loop { body, .. } => {
                    self.escapes_in_stmts(body, named);
                    false
                }
                ExprKind::UsingBlock { args, body, .. } => {
                    for a in args { self.escapes_in_expr(&a.expr, named); }
                    self.escapes_in_stmts(body, named);
                    false
                }
                ExprKind::WithAs { bindings, body } => {
                    for b in bindings { self.escapes_in_expr(&b.source, named); }
                    let saved = self.places_in_walk.clone();
                    self.places_in_walk.extend(bindings.iter().map(|b| b.name.clone()));
                    self.escapes_in_stmts(body, named);
                    self.places_in_walk = saved;
                    false
                }
                // A task joined in this block before anything else touches its
                // handle can't outlive the frame, so it points at what it names
                // like a closure that stays (conc.async/S5).
                ExprKind::Spawn { body, .. } if self.borrowing_spawns.contains(&e.id) => {
                    self.escapes_in_expr(body, named);
                    false
                }
                // A task block's body is kept by the task, so it outlives this
                // frame and carries what it captures.
                ExprKind::Spawn { body, .. } => {
                    self.escaping_closures.insert(body.id);
                    self.task_bodies.insert(body.id);
                    // A closure value the block names goes into the task with
                    // it, so it outlives this frame as well and has to carry
                    // what it captured. Pointing, it would write into this
                    // frame from another task.
                    let mut held = Vec::new();
                    rask_ast::visit::walk_expr(body, &mut |x| {
                        if let ExprKind::Ident(n) = &x.kind {
                            if let Some(ids) = named.get(n) {
                                held.extend(ids.iter().copied());
                            }
                        }
                    });
                    self.escaping_closures.extend(held);
                    true
                }
                // A closure body is its own frame's business. What it stores or
                // returns escapes *its* frame, and the names out here mean
                // nothing inside it.
                ExprKind::Closure { params, body, .. } => {
                    let locals: HashSet<String> =
                        params.iter().map(|p| p.name.clone()).collect();
                    if self.body_assigns_a_free_name(body, &locals) {
                        self.closure_writes_a_capture.insert(e.id);
                    }
                    let mut inner = HashMap::new();
                    self.escapes_in_expr(body, &mut inner);
                    // The body's value leaves it the way a `return` does: a
                    // closure that ends `{ let f = || …; f }` hands `f` out.
                    match &body.kind {
                        ExprKind::Block(stmts) => {
                            if let Some(Stmt { kind: StmtKind::Expr(v), .. }) = stmts.last() {
                                self.mark_escaping(v, &mut inner);
                            }
                        }
                        _ => self.mark_escaping(body, &mut inner),
                    }
                    false
                }
                _ => true,
            }
        });
    }

    /// The closure literals an expression may be carrying: written there, bound
    /// to a name that holds one, or handed to a call whose result carries it.
    ///
    /// That last one is `return v.filter(|m| m > want)`. `filter` only borrows
    /// its closure — PM6 says it can't keep it — so the closure reaches the
    /// caller through the `Sequence` it answers, and `want` has to travel with
    /// it. Reading only the parameter mode there left the closure pointing at a
    /// frame that was already gone.
    ///
    /// A call that answers something unrelated to the closure it was handed
    /// gets caught in this net too, and carrying captures it could have pointed
    /// at is the harmless direction — except for a closure that *writes* one,
    /// where carrying would drop the write-back MC4 promises. Those are left
    /// alone: a mutating closure that genuinely rides out on a result is
    /// throwing the write away whatever it captures by, which is E0892's
    /// complaint rather than this one's.
    fn closure_ids_of(
        &self,
        expr: &Expr,
        named: &HashMap<String, Vec<rask_ast::NodeId>>,
    ) -> Vec<rask_ast::NodeId> {
        match &expr.kind {
            ExprKind::Closure { .. } => vec![expr.id],
            ExprKind::Ident(name) => named.get(name).cloned().unwrap_or_default(),
            ExprKind::Call { args, .. } | ExprKind::MethodCall { args, .. } => args
                .iter()
                .flat_map(|a| self.closure_ids_of(&a.expr, named))
                .filter(|id| !self.closure_writes_a_capture.contains(id))
                .collect(),
            _ => Vec::new(),
        }
    }

    fn mark_escaping(&mut self, expr: &Expr, named: &HashMap<String, Vec<rask_ast::NodeId>>) {
        for id in self.closure_ids_of(expr, named) {
            self.escaping_closures.insert(id);
        }
    }

    /// Whether a closure body assigns to a name it did not declare — a write
    /// the enclosing frame is promised to see (MC4).
    fn body_assigns_a_free_name(&self, body: &Expr, locals: &HashSet<String>) -> bool {
        let mut found = false;
        let mut declared = locals.clone();
        rask_ast::visit::walk_expr_pruned(body, &mut |e| {
            if let ExprKind::Block(stmts) = &e.kind {
                for stmt in stmts {
                    if let StmtKind::Assign { target, .. } = &stmt.kind {
                        if let Some(root) = Self::extract_root_and_fields(target).0 {
                            if !declared.contains(&root) {
                                found = true;
                            }
                        }
                    }
                    Self::names_declared_by(stmt, &mut declared);
                }
            }
            true
        });
        found
    }


    // ─── What may reach another task ──────────────────────────────────────

    /// mem.ownership/T2, conc.sync/SH7: a closure's captures, asked whether
    /// they may reach another task. A link is its node's address and a
    /// `Local` box takes no lock, so either keeps a value on the task that
    /// made it, however deep it sits (`TypeTable::task_bound`).
    ///
    /// A task block that captures one is an error at the capture. Any other
    /// closure that does is marked, so a task that reaches it as a value
    /// refuses it when the task starts (#1356). A capture whose type mentions
    /// a type parameter is task-bound in some instantiations and not others,
    /// so it is recorded for whoever sees the concrete type.
    ///
    /// The type checker used to answer this from spans: every name used
    /// inside a `spawn` block's span. This pass already knows each closure's
    /// captures, so the question moved here, next to the rest of "may this
    /// value go there" (#1662).
    fn check_task_crossing(
        &mut self,
        closure_id: rask_ast::NodeId,
        body: &Expr,
        captures: &[String],
        is_task: bool,
    ) {
        for name in captures {
            // The first use is the outer binding's: a name shadowed earlier
            // in the body isn't a capture at all.
            let Some(at) = Self::first_use(body, name) else { continue };
            let Some(ty) = self.node_ty(&at.id).cloned() else { continue };
            match self.program.types.task_bound(&ty) {
                Some(_reason) => {
                    self.task_bound_closures.insert(closure_id);
                }
                None => {
                    let generic = ty.mentions_type_param(&|n| {
                        self.type_params_in_scope.iter().any(|p| p == n)
                    });
                    if generic {
                        let entry = self.generic_closure_captures.entry(closure_id).or_default();
                        if !entry.iter().any(|(n, t)| n == name && *t == ty) {
                            entry.push((name.clone(), ty));
                        }
                    }
                }
            }
        }
        // PT2: a pointer into this frame can't cross into a task.
        // A closure the block calls by name crosses with it, so what that
        // closure captured is asked as this task's. The flag on the closure
        // would refuse it at run time; here it's a compile error with the
        // capture under the caret.
        if is_task {
            for name in captures {
                let Some(lit) = self.closure_literals.get(name).cloned() else { continue };
                let ExprKind::Closure { params, body: inner, .. } = &lit.kind else { continue };
                let locals: HashSet<String> = params.iter().map(|p| p.name.clone()).collect();
                let mut inner_captures = Vec::new();
                self.collect_free_vars_with_projections(inner, &locals, &mut inner_captures, &mut HashMap::new());
                for cap in inner_captures {
                    let Some(at) = Self::first_use(inner, &cap) else { continue };
                    let Some(_ty) = self.node_ty(&at.id).cloned() else { continue };
                }
            }
        }
        // A generic capture already known to be task-bound needs no
        // per-instantiation answer.
        if self.task_bound_closures.contains(&closure_id) {
            self.generic_closure_captures.remove(&closure_id);
        }
    }

    /// The first place `name` is read in `expr`, in source order.
    fn first_use<'e>(expr: &'e Expr, name: &str) -> Option<&'e Expr> {
        let mut found: Option<&'e Expr> = None;
        rask_ast::visit::walk_expr_pruned(expr, &mut |e| {
            if found.is_some() {
                return false;
            }
            if matches!(&e.kind, ExprKind::Ident(n) if n == name) {
                found = Some(e);
                return false;
            }
            true
        });
        found
    }

    /// Whether a closure literal carries its captures rather than pointing at
    /// them. `mem.closures/CM1`: it does exactly when it outlives its frame.
    fn closure_carries_captures(&self, id: rask_ast::NodeId) -> bool {
        self.escaping_closures.contains(&id)
    }

    // ---- A task's write to a capture nothing reads back ----









    fn collect_free_vars_inner(
        &self,
        expr: &Expr,
        locals: &HashSet<String>,
        out: &mut Vec<String>,
        projections: &mut HashMap<String, Option<Vec<String>>>,
    ) {
        // F4: For field access expressions, try to extract root + projection
        // and record the field-level capture instead of whole-object.
        if let ExprKind::Field { .. } = &expr.kind {
            let (root, fields) = Self::extract_root_and_fields(expr);
            if let Some(ref root_name) = root {
                if !locals.contains(root_name) && self.bindings.contains_key(root_name) {
                    if !out.contains(root_name) {
                        out.push(root_name.clone());
                    }
                    // Record or merge field projection for this capture.
                    // If this capture already has a whole-object access (None), keep it.
                    // If it has a different field, widen to whole-object.
                    let entry = projections.entry(root_name.clone());
                    match entry {
                        std::collections::hash_map::Entry::Vacant(e) => {
                            e.insert(fields);
                        }
                        std::collections::hash_map::Entry::Occupied(mut e) => {
                            // Merge: if existing is None (whole-object), keep None.
                            // If existing is Some(fields_a) and new is Some(fields_b),
                            // union the field sets. If new is None, widen to None.
                            match (e.get_mut(), &fields) {
                                (None, _) => {} // already whole-object
                                (existing @ Some(_), None) => { *existing = None; }
                                (Some(ref mut existing_fields), Some(new_fields)) => {
                                    for f in new_fields {
                                        if !existing_fields.contains(f) {
                                            existing_fields.push(f.clone());
                                        }
                                    }
                                }
                            }
                        }
                    }
                    return; // Don't recurse into Field — we already handled the root
                }
            }
        }

        match &expr.kind {
            ExprKind::Ident(name) => {
                if !locals.contains(name) && self.bindings.contains_key(name) {
                    if !out.contains(name) {
                        out.push(name.clone());
                        // Whole-object access (no field projection)
                        projections.entry(name.clone()).or_insert(None);
                    } else {
                        // Already captured — widen to whole-object if accessed directly
                        projections.insert(name.clone(), None);
                    }
                }
            }
            ExprKind::Binary { left, right, .. } => {
                self.collect_free_vars_inner(left, locals, out, projections);
                self.collect_free_vars_inner(right, locals, out, projections);
            }
            ExprKind::Unary { operand, .. } => {
                self.collect_free_vars_inner(operand, locals, out, projections);
            }
            ExprKind::Call { func, args } => {
                self.collect_free_vars_inner(func, locals, out, projections);
                for arg in args { self.collect_free_vars_inner(&arg.expr, locals, out, projections); }
            }
            ExprKind::MethodCall { object, args, .. } => {
                self.collect_free_vars_inner(object, locals, out, projections);
                for arg in args { self.collect_free_vars_inner(&arg.expr, locals, out, projections); }
            }
            ExprKind::Field { object, .. } | ExprKind::OptionalField { object, .. } => {
                // Field access on non-free-var roots (handled above for free vars)
                self.collect_free_vars_inner(object, locals, out, projections);
            }
            ExprKind::Index { object, index } => {
                self.collect_free_vars_inner(object, locals, out, projections);
                self.collect_free_vars_inner(index, locals, out, projections);
            }
            ExprKind::If { cond, then_branch, else_branch, .. } => {
                self.collect_free_vars_inner(cond, locals, out, projections);
                self.collect_free_vars_inner(then_branch, locals, out, projections);
                if let Some(e) = else_branch { self.collect_free_vars_inner(e, locals, out, projections); }
            }
            ExprKind::Block(stmts) => {
                self.collect_free_vars_body_inner(stmts, locals, out, projections);
            }
            // A task's block names what it names, wherever it runs.
            ExprKind::Spawn { args, body, .. } => {
                for a in args { self.collect_free_vars_inner(&a.expr, locals, out, projections); }
                self.collect_free_vars_inner(body, locals, out, projections);
            }
            ExprKind::Closure { params, body, .. } => {
                let mut inner_locals = locals.clone();
                for p in params { inner_locals.insert(p.name.clone()); }
                self.collect_free_vars_inner(body, &inner_locals, out, projections);
            }
            ExprKind::Match { scrutinee, arms } => {
                self.collect_free_vars_inner(scrutinee, locals, out, projections);
                for arm in arms {
                    self.collect_free_vars_inner(&arm.body, locals, out, projections);
                    if let Some(g) = &arm.guard { self.collect_free_vars_inner(g, locals, out, projections); }
                }
            }
            ExprKind::IfLet { expr: scrutinee, then_branch, else_branch, .. } => {
                self.collect_free_vars_inner(scrutinee, locals, out, projections);
                self.collect_free_vars_inner(then_branch, locals, out, projections);
                if let Some(e) = else_branch { self.collect_free_vars_inner(e, locals, out, projections); }
            }
            ExprKind::IsPattern { expr: scrutinee, .. } => {
                self.collect_free_vars_inner(scrutinee, locals, out, projections);
            }
            ExprKind::Try { expr: inner } | ExprKind::Take { place: inner } => {
                self.collect_free_vars_inner(inner, locals, out, projections);
            }
            ExprKind::Catch { value, clause } => {
                self.collect_free_vars_inner(value, locals, out, projections);
                self.collect_free_vars_inner(&clause.body, locals, out, projections);
            }
            ExprKind::IsPresent { expr: inner, .. } => {
                self.collect_free_vars_inner(inner, locals, out, projections);
            }
            ExprKind::Unwrap { expr: inner, .. }
            | ExprKind::Cast { expr: inner, .. }
            | ExprKind::Convert { expr: inner, .. } => {
                self.collect_free_vars_inner(inner, locals, out, projections);
            }
            ExprKind::NullCoalesce { value, default } => {
                self.collect_free_vars_inner(value, locals, out, projections);
                self.collect_free_vars_inner(default, locals, out, projections);
            }
            ExprKind::Range { start, end, .. } => {
                if let Some(s) = start { self.collect_free_vars_inner(s, locals, out, projections); }
                if let Some(e) = end { self.collect_free_vars_inner(e, locals, out, projections); }
            }
            ExprKind::StructLit { fields, spread, .. } => {
                for f in fields { self.collect_free_vars_inner(&f.value, locals, out, projections); }
                if let Some(s) = spread { self.collect_free_vars_inner(s, locals, out, projections); }
            }
            ExprKind::Array(elems) | ExprKind::Tuple(elems) => {
                for e in elems { self.collect_free_vars_inner(e, locals, out, projections); }
            }
            ExprKind::ArrayRepeat { value, count } => {
                self.collect_free_vars_inner(value, locals, out, projections);
                self.collect_free_vars_inner(count, locals, out, projections);
            }
            ExprKind::UsingBlock { args, body, .. } => {
                for arg in args { self.collect_free_vars_inner(&arg.expr, locals, out, projections); }
                self.collect_free_vars_body_inner(body, locals, out, projections);
            }
            ExprKind::WithAs { bindings, body } => {
                for b in bindings { self.collect_free_vars_inner(&b.source, locals, out, projections); }
                self.collect_free_vars_body_inner(body, locals, out, projections);
            }
            ExprKind::Assert { condition, message } | ExprKind::Check { condition, message, .. } => {
                self.collect_free_vars_inner(condition, locals, out, projections);
                if let Some(m) = message { self.collect_free_vars_inner(m, locals, out, projections); }
            }
            ExprKind::Select { arms, .. } => {
                for arm in arms {
                    self.collect_free_vars_inner(&arm.body, locals, out, projections);
                }
            }
            ExprKind::Unsafe { body } | ExprKind::Comptime { body } | ExprKind::Loop { body, .. } => {
                self.collect_free_vars_body_inner(body, locals, out, projections);
            }
            _ => {
                // Literals, string interpolation, etc.
            }
        }
    }

    /// Free variables of a statement list, with each statement seeing the names
    /// the ones above it declared.
    ///
    /// Without this a closure's own `mut total = 0` didn't shadow an outer
    /// `total`, so the outer one was reported as a capture the closure writes —
    /// which registered a borrow on a variable the closure never touches, and
    /// under MC2 rejected the outer name's next use.
    fn collect_free_vars_body_inner(
        &self,
        body: &[Stmt],
        locals: &HashSet<String>,
        out: &mut Vec<String>,
        projections: &mut HashMap<String, Option<Vec<String>>>,
    ) {
        let mut scope = locals.clone();
        for stmt in body {
            self.collect_free_vars_stmt_inner(stmt, &scope, out, projections);
            Self::names_declared_by(stmt, &mut scope);
        }
    }

    /// The names a statement introduces into the rest of its block.
    fn names_declared_by(stmt: &Stmt, scope: &mut HashSet<String>) {
        match &stmt.kind {
            StmtKind::Let { name, .. } | StmtKind::Mut { name, .. } => {
                scope.insert(name.clone());
            }
            StmtKind::LetTuple { patterns, .. } | StmtKind::MutTuple { patterns, .. } => {
                for name in rask_ast::stmt::tuple_pats_flat_names(patterns) {
                    scope.insert(name.to_string());
                }
            }
            StmtKind::LetPattern { pattern, .. } => {
                for name in pattern.bound_names() {
                    scope.insert(name.to_string());
                }
            }
            _ => {}
        }
    }

    fn collect_free_vars_stmt_inner(
        &self,
        stmt: &Stmt,
        locals: &HashSet<String>,
        out: &mut Vec<String>,
        projections: &mut HashMap<String, Option<Vec<String>>>,
    ) {
        match &stmt.kind {
            StmtKind::Expr(e) => self.collect_free_vars_inner(e, locals, out, projections),
            StmtKind::Mut { init, .. } | StmtKind::Let { init, .. } => {
                self.collect_free_vars_inner(init, locals, out, projections);
            }
            StmtKind::MutTuple { init, .. } | StmtKind::LetTuple { init, .. } => {
                self.collect_free_vars_inner(init, locals, out, projections);
            }
            StmtKind::LetPattern { init, else_branch, .. } => {
                self.collect_free_vars_inner(init, locals, out, projections);
                if let Some(e) = else_branch {
                    self.collect_free_vars_inner(e, locals, out, projections);
                }
            }
            StmtKind::Assign { target, value, .. } => {
                self.collect_free_vars_inner(target, locals, out, projections);
                self.collect_free_vars_inner(value, locals, out, projections);
            }
            StmtKind::Return(Some(e)) | StmtKind::Break { value: Some(e), .. } => {
                self.collect_free_vars_inner(e, locals, out, projections);
            }
            StmtKind::While { cond, body, .. } => {
                self.collect_free_vars_inner(cond, locals, out, projections);
                self.collect_free_vars_body_inner(body, locals, out, projections);
            }
            StmtKind::WhileLet { expr, body, .. } => {
                self.collect_free_vars_inner(expr, locals, out, projections);
                self.collect_free_vars_body_inner(body, locals, out, projections);
            }
            StmtKind::Loop { body, .. } => {
                self.collect_free_vars_body_inner(body, locals, out, projections);
            }
            StmtKind::For { iter, body, .. } => {
                self.collect_free_vars_inner(iter, locals, out, projections);
                self.collect_free_vars_body_inner(body, locals, out, projections);
            }
            StmtKind::Ensure { body, else_handler } => {
                self.collect_free_vars_body_inner(body, locals, out, projections);
                if let Some((_, handler_body)) = else_handler {
                    self.collect_free_vars_body_inner(handler_body, locals, out, projections);
                }
            }
            StmtKind::Comptime(body) => {
                self.collect_free_vars_body_inner(body, locals, out, projections);
            }
            StmtKind::ComptimeFor { iter, body, .. } => {
                self.collect_free_vars_inner(iter, locals, out, projections);
                self.collect_free_vars_body_inner(body, locals, out, projections);
            }
            StmtKind::Return(None) | StmtKind::Break { value: None, .. }
            | StmtKind::Continue(_) | StmtKind::Discard { .. } => {}
        }
    }

    // ---- conc.async/B2–B4: code that may run at the same time ----

    fn note_named_fn_value(&mut self, name: &str, value: &Expr) {
        *self.fn_name_bindings.entry(name.to_string()).or_default() += 1;
        match self.callee_key(value) {
            Some(key) => {
                self.named_fn_values.insert(name.to_string(), key);
            }
            None => {
                self.named_fn_values.remove(name);
            }
        }
    }

    /// Whether these statements write `name` or something under it: assign
    /// to it, call a `mutate self` method on it, or hand it to a `mutate`
    /// parameter.
    fn body_writes_name(&self, body: &[Stmt], name: &str) -> bool {
        let rooted = |e: &Expr| Self::side_place(e).is_some_and(|(root, _)| root == name);
        let mode_writes = |a: &rask_ast::expr::CallArg| {
            matches!(a.mode, rask_ast::expr::ArgMode::Mutate | rask_ast::expr::ArgMode::Deleting) && rooted(&a.expr)
        };
        let stmt_writes = |st: &Stmt| match &st.kind {
            StmtKind::Assign { target, .. } => rooted(target),
            StmtKind::For { mutate: true, iter, .. } => rooted(iter),
            _ => false,
        };
        let mut all = Vec::new();
        Self::flatten_stmts(body, &mut all);
        if all.iter().any(|st| stmt_writes(st)) {
            return true;
        }
        let mut found = false;
        for stmt in body {
            rask_ast::visit::walk_stmt(stmt, &mut |e| match &e.kind {
                ExprKind::MethodCall { object, method, args, .. } => {
                    if rooted(object)
                        && (self.is_mutate_self_method(object, method) || self.is_take_self_method(object, method))
                    {
                        found = true;
                    }
                    if args.iter().any(|a| mode_writes(a)) {
                        found = true;
                    }
                }
                ExprKind::Call { args, .. } if args.iter().any(|a| mode_writes(a)) => found = true,
                // `with e[0] as g { g += 1 }` inside `with v[0] as e` writes
                // `e`, however deep the chain of bindings goes.
                ExprKind::WithAs { bindings, body: inner }
                    if bindings.iter().any(|b| rooted(&b.source) && self.body_writes_name(inner, &b.name)) =>
                {
                    found = true;
                }
                _ => {
                    if Self::own_stmts(e).iter().any(|st| stmt_writes(st)) {
                        found = true;
                    }
                }
            });
        }
        found
    }

    /// The statements an expression holds directly, and those of the loops,
    /// `ensure`s and `comptime` bodies among them, which hang off a statement
    /// rather than off an expression the walker visits.
    fn own_stmts(e: &Expr) -> Vec<&Stmt> {
        let mut out = Vec::new();
        match &e.kind {
            ExprKind::Block(body)
            | ExprKind::Loop { body, .. }
            | ExprKind::UsingBlock { body, .. }
            | ExprKind::WithAs { body, .. }
            | ExprKind::Unsafe { body }
            | ExprKind::Comptime { body } => Self::flatten_stmts(body, &mut out),
            _ => {}
        }
        out
    }

    fn flatten_stmts<'s>(body: &'s [Stmt], out: &mut Vec<&'s Stmt>) {
        for stmt in body {
            out.push(stmt);
            match &stmt.kind {
                StmtKind::While { body, .. }
                | StmtKind::WhileLet { body, .. }
                | StmtKind::Loop { body, .. }
                | StmtKind::For { body, .. }
                | StmtKind::ComptimeFor { body, .. }
                | StmtKind::Comptime(body) => Self::flatten_stmts(body, out),
                StmtKind::Ensure { body, else_handler } => {
                    Self::flatten_stmts(body, out);
                    if let Some((_, handler)) = else_handler {
                        Self::flatten_stmts(handler, out);
                    }
                }
                _ => {}
            }
        }
    }

    /// The root name and field path of a place: `p` → `(p, [])`, `p.a.b` →
    /// `(p, [a, b])`. An index stands for the whole container, since nothing
    /// here can tell two subscripts apart.
    fn side_place(expr: &Expr) -> Option<(String, Vec<String>)> {
        match &expr.kind {
            ExprKind::Ident(name) => Some((name.clone(), Vec::new())),
            ExprKind::Field { object, field } | ExprKind::OptionalField { object, field } => {
                let (root, mut path) = Self::side_place(object)?;
                path.push(field.clone());
                Some((root, path))
            }
            ExprKind::Index { object, .. } => Self::side_place(object),
            _ => None,
        }
    }

    // ---- MC2: a mutable capture is exclusive while it lasts ----
    //
    // `mem.closures/MC2` says that while a mutable capture exists, nothing else
    // may reach the variable. Two closures writing one counter, or a read
    // between two calls that change it, is the same aliasing bug the borrow
    // rules exist to stop — and nothing checked it, so both compiled (#1087).
    //
    // The capture lasts until the closure's last use, not to the end of the
    // block. MC4 is the reason: "caller sees mutations after the closure
    // completes" is the whole point of a mutable capture, so a read after the
    // last call has to stay legal.
    //
    // Only a closure bound to a name is tracked. One written inline —
    // `v.each(|x| { total = total + x })` — dies at the semicolon, so there is
    // never a second thing reaching the variable while it lives.

    /// Every name any expression in this statement mentions.
    fn names_in(stmt: &Stmt) -> HashSet<String> {
        let mut out = HashSet::new();
        rask_ast::visit::walk_stmt(stmt, &mut |e| {
            if let ExprKind::Ident(name) = &e.kind {
                out.insert(name.clone());
            }
        });
        out
    }

    /// For each name, the last statement in this list that mentions it.
    fn last_mentions(stmts: &[Stmt]) -> HashMap<String, usize> {
        let mut out = HashMap::new();
        for (index, stmt) in stmts.iter().enumerate() {
            for name in Self::names_in(stmt) {
                out.insert(name, index);
            }
        }
        out
    }

    /// The name at the root of an assignment target: `x`, `x.f`, `x[i].f`.
    fn assign_root(target: &Expr) -> Option<String> {
        match &target.kind {
            ExprKind::Ident(name) => Some(name.clone()),
            ExprKind::Field { object, .. }
            | ExprKind::OptionalField { object, .. }
            | ExprKind::Index { object, .. }
            | ExprKind::DynamicField { object, .. } => Self::assign_root(object),
            _ => None,
        }
    }







    /// Check if a method call uses `take self`.
    fn is_take_self_method(&self, object: &Expr, method_name: &str) -> bool {
        self.self_param_of(object, method_name) == Some(rask_types::SelfParam::Take)
    }

    /// Check if a method call uses `mutate self` — it writes its receiver.
    fn is_mutate_self_method(&self, object: &Expr, method_name: &str) -> bool {
        self.self_param_of(object, method_name) == Some(rask_types::SelfParam::Mutate)
    }

    /// How interface `id` (or one it extends) declares `method_name`'s receiver.
    fn interface_self_param(
        &self,
        id: rask_types::TypeId,
        method_name: &str,
        seen: &mut Vec<rask_types::TypeId>,
    ) -> Option<rask_types::SelfParam> {
        if seen.contains(&id) {
            return None;
        }
        seen.push(id);
        let Some(rask_types::TypeDef::Interface { methods, super_interfaces, .. }) = self.program.types.get(id) else {
            return None;
        };
        if let Some(m) = methods.iter().find(|m| m.name == method_name) {
            return Some(m.self_param);
        }
        super_interfaces.iter().find_map(|parent| {
            let pid = self.program.types.parent_interface(id, parent)?;
            self.interface_self_param(pid, method_name, seen)
        })
    }

    /// How a method takes its receiver, looked up from the receiver's type.
    fn self_param_of(&self, object: &Expr, method_name: &str) -> Option<rask_types::SelfParam> {
        if let Some(ty) = self.node_ty(&object.id) {
            // Through `any Interface` the interface says how the method takes
            // its receiver. A `take self` called on a loop's lent item or a
            // borrowed parameter has to be refused like the concrete call is.
            if let Type::InterfaceObject { decl: Some(id), .. } = ty {
                return self.interface_self_param(*id, method_name, &mut Vec::new());
            }
            // By id: a stdlib type arrives as its own *name* when the call that
            // produced it went through the module-function path, so
            // `io.stdout()` gives back `UnresolvedNamed("Stdout")` (#859).
            let type_id = self.named_type_id(ty);
            if let Some(id) = type_id {
                if let Some(def) = self.program.types.get(id) {
                    let methods = match def {
                        rask_types::TypeDef::Struct { methods, .. } => methods,
                        rask_types::TypeDef::Enum { methods, .. } => methods,
                        _ => return None,
                    };
                    for m in methods {
                        if m.name == method_name {
                            return Some(m.self_param);
                        }
                    }
                }
            }
            // A compiler-provided generic (`Shared`, `Vec`, `Heap`) keeps its
            // methods in the stdlib declarations, not the type table. Unasked,
            // `s.take()` left the box owed after emptying it.
            let base = match ty {
                Type::Generic { base, .. } => Some(self.program.types.type_name(*base)),
                Type::UnresolvedGeneric { name, .. } => Some(name.clone()),
                _ => None,
            };
            if base
                .and_then(|b| rask_stdlib::mir_metadata::lookup(&format!("{}_{}", b, method_name)))
                .is_some_and(|m| m.takes_self && m.take_self)
            {
                return Some(rask_types::SelfParam::Take);
            }
        }
        None
    }

    /// Mark an argument as consumed (moved) when it names a binding.
    /// Copy values (VS1/VS2) stay valid — passing them to `take` copies.
    fn consume_arg(&mut self, arg_expr: &Expr, sink: Option<&str>) {
        if self.pay_moved_field(arg_expr) {
            return;
        }
        // `out.push(m.get(k)!)`, or the same through a name bound to the
        // lookup (`let m = rows.get(1)!; out.push(m)`). The name's own state
        // says nothing about the lookup: it moved like any binding, and the
        // vector and `out` both freed the element.
        if let ExprKind::Ident(name) = &arg_expr.kind {
            // An `Owned` box reads as its payload, so a small payload made the
            // binding look Copy and `drop(p)` consumed nothing — the leak was
            // reported on a freed value and `drop(p); drop(p)` drew no error at
            // all. Linearity is a property of the box, not of what's in it (#819).
            // The checker's type for this very node, when the binding table
            // has nothing. A `for` binding is recorded only for a rack
            // iteration, so `for i in 1..4 { v.push(i); println("{i}") }` read
            // as a move of `i` and asked for `i.clone()` on an integer — the
            // table's silence means "not recorded", and treating it as "not
            // Copy" is the right default only where there is nothing else to
            // ask.
            let ty = self
                .binding_types
                .get(name)
                .or_else(|| self.node_ty(&arg_expr.id));
            let is_copy = !self.owned_bindings.contains(name)
                && ty.map(|t| self.is_copy(t)).unwrap_or(false);
            if !is_copy {
                if self.mutate_params.contains_key(name) {
                    self.mutate_param_moves.insert(arg_expr.id);
                }
                self.moving_reads.insert(arg_expr.id);
                self.consume_binding(name, arg_expr.span, sink);
            }
        }
    }
    /// Best-effort display name for a resource-typed value, recursing through
    /// `T or E` to name whichever side is actually linear (E0834: a bare
    /// statement whose type is `Handle<T> or E` still leaks the handle).
    fn resource_type_display(&self, ty: &Type) -> String {
        match ty {
            Type::Named(id) | Type::Generic { base: id, .. } => self.program.types.type_name(*id),
            Type::Result { ok, err } => {
                if self.program.types.is_linear_value(ok) {
                    self.resource_type_display(ok)
                } else {
                    self.resource_type_display(err)
                }
            }
            // A tuple or an array names its parts, and `Display` alone
            // prints a registered one as `<type#7>`.
            _ => self.program.types.resolve_type_names(ty).to_string(),
        }
    }

    /// What must hold wherever control leaves the body: every resource consumed,
    /// every `mutate` parameter refilled. Reported at each `return` as well as at
    /// the end, because an early return is an exit and the end-of-body check can't
    /// see it.
    fn check_exit_obligations(&mut self, span: Span) {
        self.check_resource_consumption(span);
    }






    /// End-of-arm for the resources a match arm's pattern introduced: L1 where
    /// the arm falls through, then off the books either way.
    ///
    /// A diverging arm is somebody else's problem — the `return` it ends on ran
    /// the exit checks already.
    fn close_arm_resources(&mut self, before: &HashSet<String>, terminal: bool, _span: Span) {
        let introduced: Vec<String> = self
            .resource_bindings
            .iter()
            .filter(|n| !before.contains(*n))
            .cloned()
            .collect();
        for name in introduced {
            if !terminal {
                let _consumed =
                    matches!(self.bindings.get(&name), Some(BindingState::Moved { .. }))
                        || self.ensure_registered.contains(&name);
            }
            self.resource_bindings.remove(&name);
            self.ensure_registered.remove(&name);
        }
    }





    /// The loop item `name` is, unless a later binding of the name hides it:
    /// `let v = …` inside `for v in vs` owns what it holds.
    fn loop_item(&self, name: &str) -> Option<&LoopItem> {
        self.borrowed_loop_items.get(name).filter(|item| item.decl == self.decl_id(name))
    }





    fn declare(&mut self, name: String, block: u32, param: bool) {
        self.last_decl += 1;
        self.binding_decl_blocks.insert(name, Declared { block, param, id: self.last_decl });
    }



    /// The declaration `name` refers to here.
    fn decl_id(&self, name: &str) -> Option<u32> {
        self.binding_decl_blocks.get(name).map(|d| d.id)
    }



    /// Whose `name` is, when it's only borrowed here: a lent parameter, a
    /// `for` item the collection still holds, a `with` binding. A task that
    /// leaves would carry it and free it (S6) while its owner still has it:
    /// `for v in vs { spawn { v.len() }.detach() }` freed every element twice.
    fn lender_of(&self, name: &str) -> Option<crate::Lender> {
        if self.outlives_this_call(name) {
            return Some(crate::Lender::Caller);
        }
        if let Some(item) = self.loop_item(name) {
            return Some(crate::Lender::Loop(item.from.clone()));
        }
        self.borrowed_with.get(name).map(|(_, from)| crate::Lender::With(from.clone()))
    }

    /// A borrowed or `mutate` parameter, not shadowed by a local of the same name.
    fn outlives_this_call(&self, name: &str) -> bool {
        (self.borrowed_params.contains_key(name) || self.mutate_params.contains_key(name))
            && self.binding_decl_blocks.get(name).map_or(true, |d| d.param)
    }

    /// A scrutinee is read, not stored. `match (a, b)` builds a tuple only to
    /// match its parts, so the tuple takes nothing from `a` and `b` the way
    /// one bound or handed on would.
    fn check_scrutinee(&mut self, scrutinee: &Expr) {
        match &scrutinee.kind {
            ExprKind::Tuple(parts) => {
                for part in parts {
                    self.check_expr(part);
                }
            }
            _ => self.check_expr(scrutinee),
        }
    }

    /// The collection a value-mode `for` lends its elements out of, when it is
    /// one: a `Vec`, `Map` or array, named by a binding or a field path or
    /// returned by a call. An adapter chain yields values the loop owns
    /// (`take_all()`, a `map`), and a range yields integers; neither is a
    /// `Vec`, so neither lends.
    ///
    /// A returned collection used to count as owned. It isn't: the loop holds
    /// the temporary and frees it, elements included, when it ends, so an
    /// element given away inside was freed twice natively (`for s in sites()
    /// { out.push(Change.Rename { at: s }) }`). LP4 has value mode lend
    /// whatever the source; `take_all()` is the consuming walk (LP7).
    fn loop_lender(&self, iter: &Expr) -> Option<(String, bool)> {
        // `take_all()` behind `filter`/`take`/`skip` still hands the loop
        // each element it lets through.
        let node_ty = |id: &rask_ast::NodeId| self.node_ty(id);
        let chains = rask_check::lent_items::Chains { typed: self.program, node_ty: &node_ty };
        if self.is_take_all(chains.chain_source(iter)) {
            return None;
        }
        // Whether the loop lends is the source's type's business, never
        // whether it has a name to print: `for m in try f()` lent like
        // `for m in f()` but read as owning, and the item given away was
        // freed with the temporary.
        let place = Self::place_text(iter).or_else(|| Self::call_text(iter));
        let ty = self.node_ty(&iter.id)?;
        let name = match ty {
            Type::Generic { base, .. } => self.program.types.type_name(*base),
            Type::UnresolvedGeneric { name, .. } => name.clone(),
            Type::Array { .. } => return Some((place.unwrap_or_else(|| "the array".to_string()), false)),
            _ => return None,
        };
        match name.as_str() {
            "Vec" | "Map" => Some((place.unwrap_or_else(|| "the collection".to_string()), false)),
            // A yield lends its item for one call, whether the sequence walks
            // a collection or made the item itself (type.sequence/SEQ34).
            "Sequence" | "SequenceMut" => Some((place.unwrap_or_else(|| "the sequence".to_string()), true)),
            _ => None,
        }
    }

    /// A call the checker dispatched to `Vec.take_all` or `Map.take_all`: it
    /// hands back a `Vec` like any other call, but the loop over it owns each
    /// element (std.iteration/T2, ctrl.loops/LP7) — MIR moves them out one by
    /// one instead of freeing them with the temporary.
    fn is_take_all(&self, expr: &Expr) -> bool {
        match self.program.call_targets.get(&expr.id) {
            Some(rask_check::Callee::Method { recv, method, .. }) if method == "take_all" => {
                matches!(
                    rask_check::receiver_name(recv, &self.program.types).as_deref(),
                    Some("Vec" | "Map")
                )
            }
            _ => false,
        }
    }

    /// `sites()`, `try f()` or `items.clone()`, for a message.
    fn call_text(expr: &Expr) -> Option<String> {
        match &expr.kind {
            ExprKind::Try { expr } => Some(format!("try {}", Self::place_text(expr).or_else(|| Self::call_text(expr))?)),
            ExprKind::Unwrap { expr, .. } => Some(format!("{}!", Self::place_text(expr).or_else(|| Self::call_text(expr))?)),
            ExprKind::Call { func, .. } => Some(format!("{}()", Self::place_text(func)?)),
            ExprKind::MethodCall { object, method, .. } => {
                let recv = Self::place_text(object).or_else(|| Self::call_text(object))?;
                Some(format!("{}.{}()", recv, method))
            }
            _ => None,
        }
    }

    /// `items` or `self.items`, for a message; `None` for anything that isn't
    /// a place.
    fn place_text(expr: &Expr) -> Option<String> {
        match &expr.kind {
            ExprKind::Ident(name) => Some(name.clone()),
            ExprKind::Field { object, field } => Some(format!("{}.{}", Self::place_text(object)?, field)),
            _ => None,
        }
    }

    /// What a `with` source reaches into: `s` for `s.write()`, `items` for
    /// `items[i]`.
    fn with_source_text(source: &Expr) -> Option<String> {
        match &source.kind {
            ExprKind::MethodCall { object, .. } | ExprKind::Index { object, .. } => {
                Self::place_text(object)
            }
            _ => Self::place_text(source),
        }
    }

    /// A lent name handed on whole — returned, or stored over another
    /// variable — leaves two owners: the lender still has it. `with v[0] as
    /// p { return p }` gave the caller the element `v` still held. Only a
    /// non-Copy value; a Copy one is copied out.
    fn give_away_if_lent(&mut self, expr: &Expr, sink: Option<&str>) -> bool {
        let ExprKind::Ident(name) = &expr.kind else { return false };
        // A borrowed match payload is E0872's already, by type.
        let lent = self.borrowed_with.contains_key(name) || self.loop_item(name).is_some();
        if !lent {
            return false;
        }
        // An unbounded `T` is the move G1a says it is: nothing asks again
        // per instantiation, and with `T` a vector the lender still holds
        // what was handed on.
        if self
            .node_ty(&expr.id)
            .is_some_and(|t| self.copy_verdict_params_move(t) != CopyVerdict::Move)
        {
            return false;
        }
        self.consume_binding(name, expr.span, sink);
        true
    }

    fn consume_binding(&mut self, name: &str, span: Span, _sink: Option<&str>) {
        // Reported, and the consume still goes ahead: the mistake is when it
        // happens, and refusing it would add "never consumed" on top.
        self.report_part_owner_changed(name, &[], name.to_string(), "give away", span, None);
        // O11: a const is not the function's to give away. Every function sees
        // the same one, so a move would leave the others holding nothing —
        // which is what happened: the move was tracked per function, so the
        // same consume was an error in a body that read the const again and
        // silently fine in one that didn't (#1079).
        //
        // Only reached for a non-Copy const. A scalar, a `string` or a small
        // struct is copied into the `take` rather than given, under PM6b, and
        // never gets here.
        if self.module_consts.contains(name) {
            return;
        }
        if let Some(&(_declared_at, _is_mutate)) = self.borrowed_params.get(name) {
            return;
        }
        if let Some((_matched_at, PartOf { from: _, held: true, .. })) = self.parts.get(name).cloned() {
            return;
        }
        if let Some((_matched_at, PartOf { from: _, .. })) = self.parts.get(name).cloned() {
            return;
        }
        if let Some(LoopItem { span: _loop_at, from: _, .. }) = self.loop_item(name).cloned() {
            return;
        }
        if let Some((_with_at, _from)) = self.borrowed_with.get(name).cloned() {
            return;
        }
        if let Some(&_closure_at) = self.borrowed_captures.get(name) {
            return;
        }
        self.mark_moved(name.to_string(), span);
    }

    /// Name of the type a receiver expression evaluates to. Handles resolved
    /// (`Named`/`Generic`) and still-unresolved (`UnresolvedNamed`/
    /// `UnresolvedGeneric`) forms. Returns the base name without generic params.
    fn receiver_type_name(&self, object: &Expr) -> Option<String> {
        let ty = self.node_ty(&object.id)?;
        let id = match ty {
            Type::Named(id) => *id,
            Type::Generic { base, .. } => *base,
            Type::UnresolvedNamed(name) => {
                return Some(name.to_string());
            }
            Type::UnresolvedGeneric { name, .. } => return Some(name.clone()),
            _ => return None,
        };
        match self.program.types.get(id)? {
            rask_types::TypeDef::Struct { name, .. }
            | rask_types::TypeDef::Enum { name, .. }
            | rask_types::TypeDef::Interface { name, .. }
            | rask_types::TypeDef::Union { name, .. }
            | rask_types::TypeDef::NominalAlias { name, .. }
            | rask_types::TypeDef::Primitive { name, .. } => {
                Some(name.to_string())
            }
        }
    }

    /// Parameter modes of the method a call resolved to, as its declaration
    /// says: the checker's resolved receiver first, the receiver's own type
    /// when the checker recorded none.
    ///
    /// The declaration is the whole answer. A channel `send` was a special
    /// case once, recognised by its name and a span the checker recorded,
    /// because no declaration was read for it; `Sender.send` declares
    /// `take value: T` like any other keeping parameter.
    fn method_param_modes(&self, call: rask_ast::NodeId, object: &Expr, method_name: &str) -> Option<Vec<ParamMode>> {
        let resolved = self.program.call_targets.get(&call).and_then(|c| c.recv_type_id());
        let id = match resolved {
            Some(id) => id,
            None => match self.node_ty(&object.id)? {
                Type::Named(id) => *id,
                Type::Generic { base, .. } => *base,
                // A stdlib type named as the receiver of a static method arrives
                // as its name.
                Type::UnresolvedNamed(name) => self.program.types.get_type_id(name)?,
                _ => return None,
            },
        };
        let methods = match self.program.types.get(id)? {
            rask_types::TypeDef::Struct { methods, .. } => methods,
            rask_types::TypeDef::Enum { methods, .. } => methods,
            _ => return None,
        };
        methods
            .iter()
            .find(|m| m.name == method_name)
            .map(|m| m.params.iter().map(|(_, mode)| *mode).collect())
    }

    /// L1/ER42: a type-name annotation refers to a transitively-linear type.
    /// Strips generic args ("File<T>" → "File") and asks the type table.
    ///
    /// An optional is stripped first. A `Conn?` is still a connection that has to
    /// be closed on the path where it exists — but `get_type_id("Conn?")` finds
    /// nothing, so the annotation said "not a resource" and the binding was never
    /// registered. `mut maybe: Conn? = Conn { … }` then dropped it with no
    /// diagnostic at all (#827).
    fn is_resource_type_name(&self, ty: &TypeExpr) -> bool {
        let inner = Self::strip_optional(ty);
        if !inner.args().is_empty() {
            return self
                .written_generic(inner)
                .is_some_and(|t| self.program.types.is_linear_value(&t));
        }
        let Some(base) = inner.name() else { return false };
        if let Some(id) = self.program.types.get_type_id(&base) {
            return self.program.types.is_transitive_resource_by_id(id);
        }
        false
    }

    /// `Holder<Conn>` as written, as a `Type` whose arguments are known — the
    /// base alone says nothing about whether this instantiation holds a
    /// resource. Arguments it can't read come back as unresolved names.
    fn written_generic(&self, ty: &TypeExpr) -> Option<Type> {
        let base = self.program.types.get_type_id(&ty.name()?)?;
        let args = ty
            .args()
            .iter()
            .map(|a| {
                let t = if !a.args().is_empty() {
                    self.written_generic(a)
                        .unwrap_or_else(|| Type::UnresolvedNamed(a.name().unwrap_or_default()))
                } else {
                    a.bare_name()
                        .and_then(|n| self.program.types.get_type_id(n))
                        .map(Type::Named)
                        .or_else(|| self.type_from_name(a))
                        .unwrap_or_else(|| Type::UnresolvedNamed(a.name().unwrap_or_default()))
                };
                rask_types::GenericArg::Type(Box::new(t))
            })
            .collect();
        Some(Type::Generic { base, args })
    }

    /// `Conn?` and `Conn or none` → `Conn`. Repeats, so `Conn??` gets there too.
    fn strip_optional(ty: &TypeExpr) -> &TypeExpr {
        match ty {
            TypeExpr::Optional(inner) => Self::strip_optional(inner),
            TypeExpr::Result { ok, err } if **err == TypeExpr::NoneType => Self::strip_optional(ok),
            _ => ty,
        }
    }

    /// L1/ER42: a `Type` value must be consumed exactly once — `@resource`
    /// directly, or through nested fields/variants/tuples/optionals.
    ///
    /// Uses `is_linear_value`, not `type_is_transitive_resource`: the latter
    /// recurses into *every* generic arg and so would treat `Link<File>` as
    /// linear. A link is a copyable reference, so binding one must not demand
    /// consumption. (No container takes a linear value at all now —
    /// `mem.resource-types/RC1`–RC3 reject it at the type.)

    fn is_directly_resource(&self, ty: &Type) -> bool {
        self.program.types.is_directly_resource(ty)
    }

    fn type_is_resource(&self, ty: &Type) -> bool {
        self.program.types.is_linear_value(ty)
    }

    /// The borrowed value a scrutinee is part of, if it is one: a borrowed
    /// parameter, a part matched out of one, or a field path under either.
    fn borrowed_source(&self, expr: &Expr) -> Option<String> {
        match &expr.kind {
            ExprKind::Ident(name) => {
                if self.borrowed_params.contains_key(name) {
                    Some(name.clone())
                } else {
                    self.parts
                        .get(name)
                        .filter(|(_, of)| !of.held)
                        .map(|(_, of)| of.from.clone())
                }
            }
            ExprKind::Field { object, .. } => self.borrowed_source(object),
            // An element still lives in its container (mem.borrowing/E4), so
            // `es[0].v` is as much the caller's as `es` is.
            ExprKind::Index { object, .. } => self.borrowed_source(object),
            _ => None,
        }
    }

    /// What a pattern matched against `scrutinee` binds parts of: the loan
    /// it's on, or the aggregate holding it. `T?` and `T or E` are wrappers,
    /// not aggregates: nothing releases what's behind the tag, so their
    /// payload is the pattern's (mem.heap).
    fn pattern_part_source(&self, scrutinee: &Expr) -> Option<PartOf> {
        if let Some(from) = self.borrowed_source(scrutinee) {
            return Some(PartOf { from, held: false, owner: None });
        }
        if matches!(self.node_ty(&scrutinee.id), Some(Type::Result { .. })) {
            return None;
        }
        let owner = Self::place_path(scrutinee)?;
        self.held_place(scrutinee).map(|from| PartOf { from, held: true, owner: Some(owner) })
    }

    /// What `scrutinee? as v` makes `v` part of. A bare optional local gives
    /// its payload away: the wrapper carries it linearly, so `v` takes the
    /// obligation over (#827). Out of a field, an element or a `Heap`, the
    /// optional stays where it is, so a `Heap` it holds stays the holder's.
    fn present_part_source(&self, scrutinee: &Expr) -> Option<PartOf> {
        if let Some(from) = self.borrowed_source(scrutinee) {
            return Some(PartOf { from, held: false, owner: None });
        }
        if let ExprKind::Ident(name) = &scrutinee.kind {
            // A part is no wrapper of its own: what it reads, its holder frees.
            let (_, of) = self.parts.get(name).filter(|(_, of)| of.held)?;
            return Some(PartOf { from: name.clone(), held: true, owner: of.owner.clone() });
        }
        let payload = self.node_ty(&scrutinee.id)?.as_option()?;
        if !self.pattern_payload_is_borrowed(payload) {
            return None;
        }
        let owner = Self::place_path(scrutinee)?;
        self.held_place(scrutinee).map(|from| PartOf { from, held: true, owner: Some(owner) })
    }

    /// A place as its root binding and the fields below it. A deref reaches
    /// through the `Heap` to the value it owns, and an element counts as its
    /// container, as `report_held_source_change` reads them.
    fn place_path(expr: &Expr) -> Option<(String, Vec<String>)> {
        match &expr.kind {
            ExprKind::Ident(name) => Some((name.clone(), Vec::new())),
            ExprKind::Field { object, field } => {
                let (root, mut fields) = Self::place_path(object)?;
                fields.push(field.clone());
                Some((root, fields))
            }
            ExprKind::Index { object, .. } => Self::place_path(object),
            ExprKind::Unary { op: UnaryOp::Deref, operand } => Self::place_path(operand),
            _ => None,
        }
    }

    /// The live part read out of `place` or out of something inside it, if
    /// any: `n` from `if (*first).next? as n` for `first` or `first.next`,
    /// but not for `first.label`.
    ///
    /// `except` leaves out the part bound at that span. A `for mutate` item
    /// or a `with` element stands for its collection: writing it writes the
    /// collection.
    fn part_inside(&self, root: &str, fields: &[String], except: Option<Span>) -> Option<(String, Span, String)> {
        let alias = self.element_alias_of(root);
        let mut places = vec![(root.to_string(), fields)];
        if let Some(collection) = alias {
            places.push((collection, &[][..]));
        }
        self.parts.held.iter().rev().find_map(|(name, at, of)| {
            if except == Some(*at) {
                return None;
            }
            let (r, f) = of.owner.as_ref()?;
            places
                .iter()
                .any(|(root, fields)| r == root && (f.starts_with(fields) || fields.starts_with(f)))
                .then(|| (name.clone(), *at, of.from.clone()))
        })
    }

    fn goes_through_index(expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::Index { .. } => true,
            ExprKind::Field { object, .. } | ExprKind::Unary { operand: object, .. } => {
                Self::goes_through_index(object)
            }
            _ => false,
        }
    }

    /// The collection a `for mutate` item or a `with` element is a place in.
    fn element_alias_of(&self, name: &str) -> Option<String> {
        if let Some(fm) = self.active_for_mutates.iter().rev().find(|f| f.binding_names.iter().any(|b| b == name)) {
            return Some(fm.root.clone());
        }
        if self.borrowed_with.contains_key(name) {
            return self.ptr_lenders.get(name).cloned();
        }
        None
    }


    fn report_part_owner_changed(
        &mut self,
        root: &str,
        fields: &[String],
        _shown: String,
        _operation: &str,
        _span: Span,
        except: Option<Span>,
    ) -> bool {
        let Some((_part, _part_at, _from)) = self.part_inside(root, fields, except) else { return false };
        true
    }

    /// A place rooted in a value this frame can see, rendered for a message:
    /// `s`, `s.next`, `(*first).next`, `xs[…]`. `None` for anything else, such
    /// as a call's result, which nothing goes on holding.
    fn held_place(&self, expr: &Expr) -> Option<String> {
        match &expr.kind {
            ExprKind::Ident(name) => self.names_a_value(name).then(|| name.clone()),
            ExprKind::Field { object, field } => {
                let object_place = self.held_place(object)?;
                Some(match &object.kind {
                    ExprKind::Unary { op: UnaryOp::Deref, .. } => format!("({object_place}).{field}"),
                    _ => format!("{object_place}.{field}"),
                })
            }
            ExprKind::Index { object, .. } => Some(format!("{}[…]", self.held_place(object)?)),
            ExprKind::Unary { op: UnaryOp::Deref, operand } => {
                Some(format!("*{}", self.held_place(operand)?))
            }
            _ => None,
        }
    }

    /// Is a value of this type, read out of an aggregate by a pattern, the
    /// aggregate's rather than the reader's?
    ///
    /// A `Heap<T>` is. Storing one in a field or an enum payload consumed it
    /// (mem.heap/HP4) and the aggregate's release gives the block back — which
    /// is what makes `Cons(i64, Heap<List>)` free its whole chain. So
    /// `match l { Cons(head, rest) => … }` borrows `rest`: it owes nothing, and
    /// `Cons(_, rest)` discards nothing.
    ///
    /// A `@resource` is not. There are no destructors, so nothing but an
    /// explicit consume ever closes one, and matching it out of an enum is the
    /// last chance to.
    ///
    /// So is a `Heap<T>?` slot: the optional is a wrapper only when it's a
    /// binding of its own, and inside an aggregate the aggregate's release
    /// still frees what's behind the tag.
    fn pattern_payload_is_borrowed(&self, ty: &Type) -> bool {
        ty.heap_payload().is_some() || ty.as_option().is_some_and(|t| t.heap_payload().is_some())
    }

    /// Whether an expression's inferred type is transitively linear.
    fn expr_is_resource_type(&self, expr: &Expr) -> bool {
        if let Some(ty) = self.node_ty(&expr.id) {
            if self.type_is_resource(ty) {
                return true;
            }
        }
        // `let c = File.open(p) catch e => { … }` binds the ok side, and the
        // node the checker typed is the call, not the fallback — so the type of
        // the `catch` itself was nothing and the obligation was never created.
        // A resource that arrives through a fallback is still a resource (#882).
        match &expr.kind {
            ExprKind::Catch { value, .. } => {
                let Some(ty) = self.node_ty(&value.id) else { return false };
                match ty {
                    Type::Result { ok, .. } => self.type_is_resource(ok),
                    _ => self.type_is_resource(ty),
                }
            }
            _ => false,
        }
    }

    /// A branch that runs on one path only: a guard's `else`, the default
    /// of `??`. One that leaves (`?? return out`) hands nothing on to the
    /// code after it; one that falls through leaves its moves maybe-done,
    /// as an `if` without an `else` does.
    fn check_fallback(&mut self, branch: &Expr) {
        let before = self.bindings.clone();
        self.check_expr(branch);
        let after = std::mem::replace(&mut self.bindings, before);
        if !Self::is_terminal_expr(branch) {
            self.merge_branch_bindings(&after);
        }
    }

    /// ctrl.ensure/C6: what this `ensure` cleans up and what it reads,
    /// watched from here to the end of its block.
    ///
    /// What the body consumes is what it cleans up (mem.linear/L4), found by
    /// the walk that just checked it: `latch` in
    /// `ensure log.record(latch.release())`, `w` in `ensure w.take().close()`
    /// (#1992), `c` in `ensure close_with(c, why)`. Giving that away before
    /// the exit cancels the ensure. Anything else the body reads still has to
    /// be there when it runs, so giving it away is an error, and a body that
    /// consumes nothing (`ensure println(v.len())`) has nothing that cancels
    /// it (#1978).
    ///
    /// A binding that only ever copies (an `i64`, a `string`) never moves,
    /// so it never cancels.
    fn watch_ensure(&mut self, stmt: &Stmt, consumed: Vec<(String, Vec<String>)>) {
        // A cleanup on something that isn't a local (a module constant) has
        // no binding to watch.
        let mut subjects: Vec<(String, Vec<String>)> = Vec::new();
        for (root, path) in consumed {
            if !self.bindings.contains_key(&root) {
                continue;
            }
            // Two parts of one binding: the ensure cleans up what holds both.
            match subjects.iter_mut().find(|(r, _)| *r == root) {
                Some((_, p)) => {
                    let common = p.iter().zip(&path).take_while(|(a, b)| a == b).count();
                    p.truncate(common);
                }
                None => subjects.push((root, path)),
            }
        }
        if let [(root, _)] = subjects.as_slice() {
            self.ensure_subjects.insert(stmt.id, root.clone());
        }
        // Every place the body reads, keyed by the name at its root: the
        // longest field chain off each identifier, `[]` for a bare one.
        let mut chains: HashMap<rask_ast::NodeId, Vec<String>> = HashMap::new();
        rask_ast::visit::walk_stmt(stmt, &mut |e| {
            if !matches!(e.kind, ExprKind::Field { .. }) {
                return;
            }
            let mut path = Vec::new();
            let mut place = e;
            while let ExprKind::Field { object, field } = &place.kind {
                path.push(field.clone());
                place = object;
            }
            if matches!(place.kind, ExprKind::Ident(_)) {
                path.reverse();
                let slot = chains.entry(place.id).or_default();
                if path.len() > slot.len() {
                    *slot = path;
                }
            }
        });
        let mut seen: Vec<(String, Option<u32>, Vec<Vec<String>>)> = Vec::new();
        rask_ast::visit::walk_stmt(stmt, &mut |e| {
            if let ExprKind::Ident(name) = &e.kind {
                let symbol = self.program.resolutions.get(&e.id).map(|s| s.0);
                let read = chains.get(&e.id).cloned().unwrap_or_default();
                match seen.iter_mut().find(|(n, s, _)| n == name && *s == symbol) {
                    Some((_, _, reads)) => {
                        if !reads.contains(&read) {
                            reads.push(read);
                        }
                    }
                    None => seen.push((name.clone(), symbol, vec![read])),
                }
            }
        });
        seen.sort();
        for (name, symbol, reads) in seen {
            let live = matches!(
                self.bindings.get(&name),
                Some(s) if !matches!(
                    s,
                    BindingState::Moved { .. } | BindingState::MaybeMoved { .. } | BindingState::Discarded { .. }
                )
            );
            if !live {
                continue;
            }
            let subject = subjects.iter().find(|(r, _)| *r == name).map(|(_, p)| p.clone());
            let also_cleans = match subject {
                Some(_) => subjects.iter().filter(|(r, _)| *r != name).map(|(r, _)| r.clone()).collect(),
                None => Vec::new(),
            };
            self.ensure_watch.push(EnsureWatch {
                name,
                symbol,
                subject,
                reads,
                also_cleans,
                ensure: stmt.id,
            });
        }
    }

    fn is_given_away(&self, name: &str) -> bool {
        matches!(self.bindings.get(name), Some(BindingState::Moved { .. } | BindingState::MaybeMoved { .. }))
    }

    /// Note a field place given away, for an `ensure` on it.
    fn note_field_consumed(&mut self, expr: &Expr) {
        let place = match &expr.kind {
            ExprKind::Take { place } => place.as_ref(),
            _ => expr,
        };
        if !matches!(place.kind, ExprKind::Field { .. }) || self.ensure_at.is_some() {
            return;
        }
        if let (Some(root), Some(path)) = Self::extract_root_and_fields(place) {
            let symbol = self.root_symbol(place);
            self.fields_consumed.push((root, path, symbol));
        }
    }

    /// Which watched bindings were still ours before a walk.
    fn watch_snapshot(&self) -> Option<WatchSnapshot> {
        if self.ensure_watch.is_empty() {
            return None;
        }
        Some(WatchSnapshot {
            epoch: self.watch_epoch,
            given_away: self.ensure_watch.iter().map(|w| self.is_given_away(&w.name)).collect(),
            fields_consumed: self.fields_consumed.len(),
        })
    }

    /// Does `expr` name the binding `name` resolved to `symbol`?
    fn names_binding(&self, expr: &Expr, name: &str, symbol: Option<u32>) -> bool {
        let mut found = false;
        rask_ast::visit::walk_expr(expr, &mut |e| {
            if let ExprKind::Ident(n) = &e.kind {
                if n == name && Self::same_root(symbol, self.program.resolutions.get(&e.id).map(|s| s.0)) {
                    found = true;
                }
            }
        });
        found
    }

    /// After walking `at`: a watched binding it gave away is consumed by
    /// `at`, unless an operand inside it already said so.
    fn watch_record(&mut self, before: Option<WatchSnapshot>, at: &Expr) {
        let Some(before) = before else { return };
        let watched = before.given_away.len().min(self.ensure_watch.len());
        let fields: Vec<(String, Vec<String>, Option<u32>)> =
            self.fields_consumed[before.fields_consumed.min(self.fields_consumed.len())..].to_vec();
        let mut hits: Vec<(usize, String, WatchVerdict)> = Vec::new();
        for i in 0..watched {
            let w = &self.ensure_watch[i];
            if self.watch_recorded.get(&(w.ensure, w.name.clone())).is_some_and(|e| *e > before.epoch) {
                continue;
            }
            let whole = !before.given_away[i]
                && self.is_given_away(&w.name)
                && self.names_binding(at, &w.name, w.symbol);
            if whole {
                if let Some(verdict) = Self::watch_verdict(w, None) {
                    hits.push((i, w.name.clone(), verdict));
                }
                continue;
            }
            // A field given away: what the ensure cleans up goes with it when
            // the field holds it, and a part it still needs or reads is gone.
            let field = fields.iter().find_map(|(root, path, symbol)| {
                if *root != w.name || !Self::same_root(*symbol, w.symbol) {
                    return None;
                }
                let verdict = Self::watch_verdict(w, Some(path))?;
                Some((format!("{}.{}", root, path.join(".")), verdict))
            });
            if let Some((place, verdict)) = field {
                hits.push((i, place, verdict));
            }
        }
        if hits.is_empty() {
            return;
        }
        self.watch_epoch += 1;
        for (i, _place, verdict) in hits {
            let w = self.ensure_watch[i].clone();
            self.watch_recorded.insert((w.ensure, w.name.clone()), self.watch_epoch);
            match verdict {
                WatchVerdict::Cancels => {
                    let entry = self.ensure_cancels.entry(at.id).or_default();
                    if !entry.contains(&w.ensure) {
                        entry.push(w.ensure);
                    }
                }
                WatchVerdict::Refused => {}
            }
        }
    }

    /// What giving away `w`'s binding (`moved` is `None`) or the field at
    /// `moved` does to its ensure. `None`: nothing the ensure touches.
    fn watch_verdict(w: &EnsureWatch, moved: Option<&Vec<String>>) -> Option<WatchVerdict> {
        let overlaps = |a: &Vec<String>, b: &Vec<String>| a.starts_with(b) || b.starts_with(a);
        let whole: Vec<String> = Vec::new();
        let moved = moved.unwrap_or(&whole);
        match &w.subject {
            Some(path) if path.starts_with(moved) => Some(match w.also_cleans.first() {
                None => WatchVerdict::Cancels,
                Some(_) => WatchVerdict::Refused,
            }),
            Some(path) if moved.starts_with(path) => Some(WatchVerdict::Refused),
            _ => w.reads.iter().any(|r| overlaps(r, moved)).then_some(WatchVerdict::Refused),
        }
    }

    /// The expression a statement hands its value from, where a move the
    /// statement itself makes (`return v`, `let (a, b) = t`) is recorded.
    fn moving_operand(stmt: &Stmt) -> Option<&Expr> {
        match &stmt.kind {
            StmtKind::Let { init, .. }
            | StmtKind::Mut { init, .. }
            | StmtKind::LetTuple { init, .. }
            | StmtKind::MutTuple { init, .. }
            | StmtKind::LetPattern { init, .. } => Some(init),
            StmtKind::Return(Some(e)) | StmtKind::Expr(e) => Some(e),
            StmtKind::Assign { value, .. } => Some(value),
            StmtKind::Break { value: Some(e), .. } => Some(e),
            _ => None,
        }
    }


    /// Register a resource as ensure-committed, recording where.
    fn register_ensure(&mut self, name: &str, _ensure_span: Span) {
        self.ensure_registered.insert(name.to_string());
    }

    /// A `return` hands its value to the caller, which consumes any resource in
    /// it (mem.linear/L2).
    ///
    /// Reading a name isn't a move, so `return conn` left the binding Owned and
    /// scope exit reported it as leaked — with a suggested fix (`close()` it
    /// first) that would hand the caller a dead connection. There was no version
    /// of the function that satisfied the checker and still worked (#792).
    ///
    /// Aggregates count, because handing back `(request, responder)` is what the
    /// flagship `Responder` design does. A projection doesn't: `return conn.fd`
    /// reads a field and leaves the resource behind, which really is a leak.
    fn consume_returned_resources(&mut self, expr: &Expr) {
        match &expr.kind {
            // `return self.c` hands the field's debt to the caller.
            ExprKind::Field { .. } => {
                self.pay_moved_field(expr);
            }
            ExprKind::Ident(name) => {
                if self.resource_bindings.contains(name)
                    && matches!(self.bindings.get(name), Some(BindingState::Owned | BindingState::PointerDead { .. }))
                {
                    self.mark_moved(name.clone(), expr.span);
                }
            }
            ExprKind::Tuple(elems) | ExprKind::Array(elems) => {
                for e in elems {
                    self.consume_returned_resources(e);
                }
            }
            ExprKind::StructLit { fields, spread, .. } => {
                for f in fields {
                    self.consume_returned_resources(&f.value);
                }
                if let Some(s) = spread {
                    self.consume_returned_resources(s);
                }
            }
            // `Holder.Full(conn)` — an enum variant carrying a payload, which
            // parses as a method call on the type name. A free function call
            // isn't here on purpose: passing a resource to one already moves it
            // through the argument path, which knows the parameter's mode and
            // this doesn't.
            ExprKind::MethodCall { object, method, args, .. }
                if self.names_a_variant(object, method) =>
            {
                for arg in args {
                    self.consume_returned_resources(&arg.expr);
                }
            }
            // The value a branch produces is the value returned.
            ExprKind::If { then_branch, else_branch, .. } => {
                self.consume_returned_resources(then_branch);
                if let Some(e) = else_branch {
                    self.consume_returned_resources(e);
                }
            }
            _ => {}
        }
    }

    /// Is `object.method(…)` an enum variant construction rather than a call?
    /// Read off the type table, which is authoritative for type names — a
    /// variant can share its name with one from another enum.
    fn names_a_variant(&self, object: &Expr, method: &str) -> bool {
        let Some(name) = object.name() else { return false };
        let Some(type_id) = self.program.types.get_type_id(name) else { return false };
        matches!(
            self.program.types.get(type_id),
            Some(rask_types::TypeDef::Enum { variants, .. })
                if variants.iter().any(|(v, _)| v == method)
        )
    }

    /// Extract resource names from ensure expressions (e.g., `file.close()`).
    /// A consume inside an `ensure` body. The call runs at scope exit, so the
    /// value stays the frame's until then and is committed now (mem.linear/L4).
    fn commit_in_ensure(&mut self, consumed: &Expr, ensure_at: Span) {
        if let (Some(root), path) = Self::extract_root_and_fields(consumed) {
            self.ensure_consumes.push((root, path.unwrap_or_default()));
        }
        match &consumed.kind {
            ExprKind::Ident(name) => {
                // An `ensure` gives the value away as surely as the call does,
                // later. What this frame only has on loan — a borrowed
                // parameter, a capture, a matched-out part, a loop item — gets
                // the error the direct call gets. `ensure c.close()` on a
                // borrowed `c` used to pass, and closed the caller's handle.
                if self.is_on_loan(name) {
                    self.consume_binding(name, consumed.span, None);
                    return;
                }
                if self.resource_bindings.contains(name) {
                    self.register_ensure(name, ensure_at);
                }
            }
            // `ensure w.conn.close()` commits that field's debt, exactly as the
            // direct call pays it (#828's per-field debts).
            ExprKind::Field { .. } => {
                if let (Some(root), Some(path)) = Self::extract_root_and_fields(consumed) {
                    self.pay_field_debt(&root, &path);
                }
            }
            ExprKind::Take { place } => self.commit_in_ensure(place, ensure_at),
            _ => {}
        }
    }

    /// Whether giving `name` away is refused outright — `consume_binding`'s
    /// early returns.
    fn is_on_loan(&self, name: &str) -> bool {
        self.module_consts.contains(name)
            || self.borrowed_params.contains_key(name)
            || self.parts.contains_key(name)
            || self.loop_item(name).is_some()
            || self.borrowed_with.contains_key(name)
            || self.borrowed_captures.contains_key(name)
    }

    /// An argument handed to a `take` parameter: consumed, or committed when
    /// the call sits in an `ensure` body.
    fn consume_arg_or_commit(&mut self, arg_expr: &Expr, sink: Option<&str>) {
        match self.ensure_at {
            Some(ensure_at) => self.commit_in_ensure(arg_expr, ensure_at),
            None => self.consume_arg(arg_expr, sink),
        }
    }


    /// `Heap(expr)` allocates, so the binding it initializes is linear (L1–L6,
    /// same rules as `@resource`).
    ///
    /// Every payload. The scalar exception used to live here — a `Heap<i32>`
    /// really was an `i32`, so there was nothing to free (#819) — and it went
    /// when `Heap(…)` stopped skipping the allocation for payloads that fit the
    /// slot (#1256). A block is a block whatever is in it.
    fn track_owned_binding(&mut self, name: &str, init: &Expr) {
        if !matches!(&init.kind, ExprKind::Unary { op: UnaryOp::Heap, .. }) {
            return;
        }
        self.resource_bindings.insert(name.to_string());
        self.owned_bindings.insert(name.to_string());
    }

    /// Hand each part of an aggregate being built here to it.
    ///
    /// A struct field, a tuple or array element, or an enum variant payload
    /// belongs to the aggregate now. A nested aggregate is its own expression
    /// and was handed its parts when it was checked.
    /// Read each part of a tuple, array or struct literal and move it in,
    /// one part at a time.
    fn check_and_consume_parts(&mut self, expr: &Expr) {
        match &expr.kind {
            ExprKind::Tuple(elems) | ExprKind::Array(elems) => {
                for e in elems {
                    self.check_expr(e);
                    self.consume_into_owner(e, Sink::Element);
                }
            }
            ExprKind::StructLit { name, fields, .. } => {
                let ty = self
                    .node_ty(&expr.id)
                    .map(|t| self.resource_type_display(t))
                    .unwrap_or_else(|| name.clone());
                for f in fields {
                    self.check_expr(&f.value);
                    let into = Sink::StructField { ty: ty.clone(), field: f.name.clone() };
                    self.consume_into_owner(&f.value, into);
                }
            }
            _ => {}
        }
    }

    /// A spread reads the fields nobody listed (type.structs/FD5), so
    /// `Config(port, ..base)` works on a borrowed `base`. Only a box or a
    /// resource has to go along with what it holds.
    fn consume_spread(&mut self, expr: &Expr) {
        let ExprKind::StructLit { spread, fields, .. } = &expr.kind else { return };
        let Some(base) = spread.as_deref() else { return };
        if let ExprKind::Ident(name) = &base.kind {
            if self.owned_bindings.contains(name) || self.resource_bindings.contains(name) {
                self.consume_binding(name, expr.span, None);
                return;
            }
        }
        // A field the spread fills that isn't Copy moves out of the base
        // (mem.ownership/O2), so the base is gone after. Treated as a read,
        // `Holder(n: 2, ..a)` left `a` and the new value sharing one vector,
        // and a push through one showed in the other.
        let takes_owned = self
            .node_ty(&expr.id)
            .and_then(|t| match t {
                Type::Named(id) | Type::Generic { base: id, .. } => self.program.types.get(*id),
                _ => None,
            })
            .is_some_and(|def| match def {
                rask_types::TypeDef::Struct { fields: declared, .. } => declared
                    .iter()
                    .filter(|(n, _)| !fields.iter().any(|f| &f.name == n))
                    .any(|(_, t)| !self.is_copy(t)),
                _ => false,
            });
        if takes_owned {
            // Through the same door as a listed field, so a base that is
            // itself a field read, `..o.h`, is a view stored as an owner
            // rather than a silent second owner.
            let ty = self
                .node_ty(&expr.id)
                .map(|t| self.resource_type_display(t))
                .unwrap_or_default();
            self.consume_into_owner(base, Sink::StructField { ty, field: "..".to_string() });
        }
    }

    fn consume_owned_into_aggregate(&mut self, expr: &Expr) {
        match &expr.kind {
            ExprKind::MethodCall { object, method, args, .. }
                if self.names_a_variant(object, method) =>
            {
                let variant = match Self::render_place(object) {
                    Some(o) => format!("{}.{}", o, method),
                    None => method.clone(),
                };
                for arg in args {
                    self.consume_into_owner(&arg.expr, Sink::Payload { variant: variant.clone() });
                }
            }
            _ => {}
        }
    }

    /// One value handed to an owner: an aggregate's part or a `Heap`'s payload.
    fn consume_into_owner(&mut self, expr: &Expr, _into: Sink) {
        let ExprKind::Ident(name) = &expr.kind else {
            return;
        };
        // A `@resource` counts too. L5 says assigning to another binding
        // consumes, and a field is another binding — the aggregate takes on
        // the debt, reported as `h.c`. Leaving the source binding owing as
        // well made the program unwritable: consuming `h` satisfies `h.c` and
        // there is nothing left for `c` to be consumed by (#882).
        if self.owned_bindings.contains(name) || self.resource_bindings.contains(name) {
            self.consume_binding(name, expr.span, None);
        } else {
            // Any other non-Copy value moves in too (mem.ownership/O2): the
            // aggregate owns it from here. Not recording that left
            // `let t = (v, 1)` with two owners of one vector, and a loop's
            // borrowed element could be stored away and freed twice (#1395).
            self.consume_arg(expr, None);
        }
    }


    /// At function exit, emit errors for unconsumed @resource bindings, and C4
    /// errors for ensured resources whose consumption isn't statically definite.

    /// `if x? as c` where the payload is a resource: register `c` and take the
    /// obligation off `x`. Returns the binding name when it did.
    ///
    /// OPT19 calls `c` "the payload read out of the scrutinee". For a Copy payload
    /// that reads as a copy, which is why writing through `c` is rejected. A linear
    /// payload can't be copied, so the only coherent reading there is a move: `c`
    /// holds the resource inside the branch and `x` doesn't hold it afterwards —
    /// on the absent path there was nothing to hold (#827). A part (`parts`)
    /// is the exception: something else still holds it, so `c` owes nothing.
    fn optional_payload_resource(&mut self, cond: &Expr) -> Option<String> {
        let ExprKind::IsPresent { expr: inner, binding: Some(name) } = &cond.kind else {
            return None;
        };
        let payload = self
            .node_ty(&inner.id)
            .and_then(|ty| ty.as_option())?
            .clone();
        if !self.type_is_resource(&payload) || self.parts.contains_key(name) {
            return None;
        }
        // The scrutinee gave the payload away. A call result had no binding to
        // charge in the first place.
        if let ExprKind::Ident(source) = &inner.kind {
            if self.resource_bindings.contains(source) {
                self.mark_moved(source.clone(), cond.span);
            }
        }
        self.bindings.insert(name.clone(), BindingState::Owned);
        self.declare(name.clone(), self.current_block + 1, false);
        self.binding_types.insert(name.clone(), payload);
        self.resource_bindings.insert(name.clone());
        Some(name.clone())
    }

    /// ctrl.flow/CF37: a resource bound by a test that has another test after
    /// it in the `&&` chain. When the later test fails, the else can't see the
    /// name (CF35), so nothing could consume what it holds.
    fn check_chain_resources(&mut self, cond: &Expr, before: &HashSet<String>) {
        let mut clauses = Vec::new();
        Self::and_clauses(cond, &mut clauses);
        for pair in clauses.windows(2) {
            let (clause, _next) = (pair[0], pair[1]);
            for name in self.clause_bound_names(clause) {
                if !self.resource_bindings.contains(&name) || before.contains(&name) {
                    continue;
                }
                // Reported once: the leak check at the branch's end would
                // say it again.
                self.resource_bindings.remove(&name);
            }
        }
    }

    /// The tests of an `&&` chain, left to right.
    fn and_clauses<'e>(expr: &'e Expr, out: &mut Vec<&'e Expr>) {
        match &expr.kind {
            ExprKind::Binary { op: BinOp::And, left, right } => {
                Self::and_clauses(left, out);
                Self::and_clauses(right, out);
            }
            _ => out.push(expr),
        }
    }

    /// The names one test of a condition binds.
    fn clause_bound_names(&self, clause: &Expr) -> Vec<String> {
        match &clause.kind {
            ExprKind::IsPresent { binding: Some(name), .. } => vec![name.clone()],
            ExprKind::IsPattern { pattern, .. } => {
                let mut names = Vec::new();
                self.collect_pattern_binding_names(pattern, &mut names);
                names
            }
            _ => Vec::new(),
        }
    }

    /// The `? as` binding lives only inside the branch, so its obligation is
    /// checked there rather than at function exit — otherwise the branch merge
    /// would leave it maybe-moved and report a leak on a program that closed it.
    fn check_present_binding_consumed(&mut self, name: &str, _span: Span) {
        self.resource_bindings.remove(name);
        self.bindings.remove(name);
    }


    /// Register a resource binding, recording per-field debts when the value
    /// isn't a resource itself but holds one.
    ///
    /// A `@resource` value owes itself and there is nothing to break down. A
    /// plain struct that happens to carry one owes exactly those fields, and
    /// consuming `p.a` should pay that debt and no other (#828).
    fn register_resource_binding(&mut self, name: &str, ty: Option<&Type>) {
        self.resource_bindings.insert(name.to_string());
        let Some(ty) = ty else { return };
        self.binding_types.entry(name.to_string()).or_insert_with(|| ty.clone());
        let paths = self.resource_field_paths(ty, 0);
        if !paths.is_empty() {
            self.resource_field_debts.insert(name.to_string(), paths);
        }
    }

    /// The field paths inside `ty` that owe consumption, or empty when `ty` owes
    /// as a whole.
    ///
    /// Empty for an `@resource` type — the value *is* the obligation — and empty
    /// for anything the walk can't name a path into: a tuple, an optional, an
    /// enum payload. Those keep the whole-value obligation, which is the
    /// conservative answer.
    fn resource_field_paths(&self, ty: &Type, depth: u32) -> Vec<Vec<String>> {
        if depth > 8 {
            return Vec::new();
        }
        let Some(id) = self.named_type_id(ty) else { return Vec::new() };
        let Some(rask_types::TypeDef::Struct { is_resource, .. }) = self.program.types.get(id) else {
            return Vec::new();
        };
        // The value is the obligation; there is nothing to split.
        if *is_resource {
            return Vec::new();
        }
        // Fields as this instantiation has them: `Holder<Conn>.item` is a `Conn`.
        let Some(fields) = self.struct_fields_for_type(ty) else { return Vec::new() };
        let mut out = Vec::new();
        for (fname, fty) in &fields {
            if !self.program.types.is_linear_value(fty) {
                continue;
            }
            let inner = self.resource_field_paths(fty, depth + 1);
            if inner.is_empty() {
                out.push(vec![fname.clone()]);
            } else {
                for mut path in inner {
                    let mut full = vec![fname.clone()];
                    full.append(&mut path);
                    out.push(full);
                }
            }
        }
        out
    }

    /// The declared type a written name refers to, optional stripped — the shape
    /// `resource_field_paths` needs, which `type_from_name` doesn't give for a
    /// declared struct (it answers `UnresolvedGeneric` for anything with `<`).
    fn declared_type_from_name(&self, ty: &TypeExpr) -> Option<Type> {
        let inner = Self::strip_optional(ty);
        if !inner.args().is_empty() {
            return self.written_generic(inner);
        }
        let base = inner.name()?;
        self.program.types.get_type_id(&base).map(Type::Named)
    }

    /// The `TypeId` behind a named or unresolved-named type.
    fn named_type_id(&self, ty: &Type) -> Option<rask_types::TypeId> {
        match ty {
            Type::Named(id) => Some(*id),
            Type::UnresolvedNamed(name) => {
                let base = name.trim();
                self.program.types.get_type_id(base)
            }
            Type::Generic { base, .. } => Some(*base),
            _ => None,
        }
    }

    /// A `take self` call on `root.a.b` pays that debt. Returns true when it
    /// matched one, so the caller knows not to fall through to the whole-binding
    /// consumption.
    /// A field that owes a consume, moved out whole — returned, bound, or passed
    /// to a `take` parameter. The debt goes with it. Only a move pays: the
    /// projection was a borrow before, and a resource field read that way was
    /// never consumed (`return p.c` from `take p` was reported as a leak).
    fn pay_moved_field(&mut self, expr: &Expr) -> bool {
        // `take self.link` moves the field out just the same.
        if let ExprKind::Take { place } = &expr.kind {
            return self.pay_moved_field(place);
        }
        self.note_field_consumed(expr);
        if !matches!(expr.kind, ExprKind::Field { .. }) {
            return false;
        }
        let (Some(root), Some(path)) = Self::extract_root_and_fields(expr) else {
            return false;
        };
        if !self
            .resource_field_debts
            .get(&root)
            .is_some_and(|debts| debts.iter().any(|d| *d == path))
        {
            return false;
        }
        self.pay_field_debt(&root, &path)
    }

    fn pay_field_debt(&mut self, root: &str, path: &[String]) -> bool {
        let Some(debts) = self.resource_field_debts.get_mut(root) else {
            return false;
        };
        let before = debts.len();
        // Consuming `w.inner` pays for everything under it, since the value that
        // held them is gone.
        debts.retain(|d| !d.starts_with(path));
        if debts.len() == before {
            return false;
        }
        if debts.is_empty() {
            // Everything it owed is paid, so the binding itself is discharged.
            self.resource_bindings.remove(root);
        }
        true
    }

    fn check_resource_consumption(&mut self, _span: Span) {
        let _names: Vec<String> = {
            let mut v: Vec<String> = self.resource_bindings.iter().cloned().collect();
            v.sort();
            v
        };
    }

    /// The obligations a block introduced, judged where that block ends.
    ///
    /// A resource declared inside a block goes out of scope at the closing brace,
    /// so that's where "was it consumed" has an answer. Deferring it to the
    /// function's exit worked for a plain nested block — the binding state
    /// survives — but not for a branch: the merge drops branch-local names, so at
    /// the function's exit `c` was absent from `bindings` entirely, "absent" isn't
    /// `Moved`, and a resource opened *and* closed inside an `if` was reported as
    /// leaked.
    ///
    /// Which names belong to this block comes from a snapshot taken on entry, not
    /// from `binding_decl_blocks`. Block ids are depth-like rather than unique —
    /// a nested block is numbered with the depth its enclosing block was at — so
    /// a binding declared in the enclosing block matches the nested block's id,
    /// and an id comparison judged it early, while it was still `Moved` inside the
    /// branch. That silently *dropped* a real maybe-consumed leak.
    fn check_block_resources(&mut self, entered_with: &HashSet<String>, _span: Span) {
        let mut names: Vec<String> = self
            .resource_bindings
            .iter()
            .filter(|n| !entered_with.contains(*n))
            .cloned()
            .collect();
        if names.is_empty() {
            return;
        }
        names.sort();
        // Judged, so the function-exit pass must not judge them again — by then
        // the state they were judged on is gone.
        for name in names {
            self.resource_bindings.remove(&name);
        }
    }

}

/// conc.async/B1: a task joined where it was spawned borrows its frame unless
/// its block consumes something it names. Which ones do is the analysis's own
/// answer, so a run that finds one is run again with it taking its captures.
/// Each round only adds, so this ends.
fn grow_carrying(carrying: &mut HashSet<rask_ast::NodeId>, result: &OwnershipResult) -> bool {
    let before = carrying.len();
    carrying.extend(result.consuming_tasks.iter().copied());
    carrying.len() != before
}

/// Run ownership analysis on a typed program.
///
/// `stdlib_decls` are the stdlib's declarations
/// (`StubRegistry::typecheck_decls`): the program's calls into it read their
/// parameter modes from there, and its bodies are walked for what lowering
/// needs of them.
pub fn check_ownership(
    program: &TypedProgram,
    decls: &[Decl],
    stdlib_decls: &[Decl],
) -> OwnershipResult {
    let mut carrying = HashSet::new();
    let mut result = loop {
        let mut checker = OwnershipChecker::new(program);
        checker.carrying_tasks = carrying.clone();
        let result = checker.check_with_signatures(decls, stdlib_decls);
        if !grow_carrying(&mut carrying, &result) {
            break result;
        }
    };
    // The stdlib's bodies are lowered like the program's, so lowering needs
    // their returns' moves too. They aren't checked for errors here — only
    // walked for this.
    let mut stdlib = OwnershipChecker::new(program);
    stdlib.collect_signatures(decls);
    stdlib.collect_signatures(stdlib_decls);
    stdlib.infer_replaces(&[decls, stdlib_decls]);
    // CM1 holds in the stdlib too: `Sequence.map` returns a closure that
    // outlives its frame and carries what it captures. Left unmarked, it was
    // lowered as one that borrows and moved to the heap later owning nothing,
    // so the `walk()` it carried was never freed.
    stdlib.collect_escaping_closures(stdlib_decls);
    for decl in stdlib_decls {
        stdlib.check_decl(decl);
    }
    result.escaping_closures.extend(stdlib.escaping_closures);
    // A stdlib closure crosses to a task the same way a program's does.
    result.task_bound_closures.extend(stdlib.task_bound_closures);
    result.lent_captures.extend(stdlib.lent_captures);
    result.refills_after_move.extend(stdlib.refills_after_move);
    result.mutate_param_moves.extend(stdlib.mutate_param_moves);
    result.generic_closure_captures.extend(stdlib.generic_closure_captures);
    result.quiet_loops.extend(stdlib.quiet_loops);
    result.ensure_cancels.extend(stdlib.ensure_cancels);
    result.ensure_subjects.extend(stdlib.ensure_subjects);
    result
}

/// A type declaration's own header as a written type: `Holder<T>`.
fn owner_header(name: &str, params: &[rask_ast::decl::TypeParam]) -> TypeExpr {
    if params.is_empty() {
        return TypeExpr::named(name);
    }
    TypeExpr::generic(name, params.iter().map(|p| TypeExpr::named(&p.name)).collect())
}

/// A parameter declared as `Link<T>`.
fn is_written_link(ty: &Option<TypeExpr>) -> bool {
    ty.as_ref().is_some_and(|t| t.name().as_deref() == Some("Link") && !t.args().is_empty())
}

