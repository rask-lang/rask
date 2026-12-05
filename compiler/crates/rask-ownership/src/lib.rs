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
mod parallel_calls;
mod borrowed_tasks;
mod diagnostic;
mod resize;
mod pointers;

pub use field_reuse::field_reuses;

pub use state::{BindingState, BorrowMode, BorrowScope, ActiveBorrow};
pub use error::{
    AccessKind, EnsureHold, Lender, LinearDiscardPosition, LinkEscape, MoveReason, OwnershipError, OwnershipErrorKind,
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
    /// Any errors found during analysis.
    pub errors: Vec<OwnershipError>,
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
    ensure_span: Span,
}

/// What giving a watched place away does to its ensure.
enum WatchVerdict {
    Cancels,
    Refused(EnsureHold),
}

/// What the watched bindings looked like before a walk.
struct WatchSnapshot {
    epoch: u64,
    given_away: Vec<bool>,
    fields_consumed: usize,
}

impl OwnershipResult {
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
}

/// W2 tracking: active `with` block binding info.
#[derive(Debug, Clone)]
struct WithBindingInfo {
    /// The source as written (e.g. "rows" from `with rows[i] as r`, or
    /// "h.items"), for messages.
    collection_name: String,
    /// The same as a path: the binding it belongs to, and the fields below it.
    root: String,
    fields: Vec<String>,
    /// Span of the `with` binding for error messages
    span: Span,
    /// The `as` name: the element itself for the length of the block.
    binding: String,
}

/// LP14/LP16: Tracks the collection being iterated in a `for mutate` loop.
#[derive(Debug, Clone)]
struct ForMutateInfo {
    /// Collection as written (e.g. "items" from `for mutate item in items`)
    collection_name: String,
    /// The same as a path, as in `WithBindingInfo`.
    root: String,
    fields: Vec<String>,
    /// Binding variable names (e.g. ["item"])
    binding_names: Vec<String>,
    /// Span for error messages
    span: Span,
    /// `for mutate`, or a plain `for` (LP8), which holds its source the same
    /// way while it walks it.
    mutate: bool,
}

/// Ownership and borrow checker.
/// One read or write one side of a parallel pair makes of a place it
/// doesn't own.
struct SideAccess {
    root: String,
    path: Vec<String>,
    write: bool,
    span: Span,
}

/// Where a view link came from: the parameter that was lent for reading.
#[derive(Clone)]
struct ViewOrigin {
    param: String,
    of_closure: bool,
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
    instance: Option<&'a Instance>,
    /// The type a method's `self` is, while a method body is walked.
    self_ty: Option<Type>,
    /// State of each binding (owned, moved, borrowed).
    /// Key is the binding name (since we don't have SymbolId in scope).
    bindings: HashMap<String, BindingState>,
    /// Currently active borrows.
    borrows: Vec<ActiveBorrow>,
    /// Current block ID for tracking borrow scopes.
    current_block: u32,
    /// Current statement ID for instant borrows.
    current_stmt: u32,
    /// Type of each binding, for generating move-reason diagnostics.
    binding_types: HashMap<String, Type>,
    /// Bindings that are @resource types (must be consumed).
    resource_bindings: HashSet<String>,
    /// Where each resource binding was acquired, so a diagnostic about a later
    /// statement can point back at it.
    resource_acquired_at: HashMap<String, Span>,
    /// Resources already owed on entry to each enclosing loop body, so a
    /// `break` or `continue` can tell the ones it is walking out on from the
    /// ones the code after the loop still consumes.
    loop_entry_resources: Vec<HashSet<String>>,
    /// For a binding that isn't a resource itself but *holds* one, the field
    /// paths that still owe consumption.
    ///
    /// `struct Pair { a: Conn, b: Conn }` gives `p` two debts, and `p.a.close()`
    /// pays one of them. Tracking the obligation on the binding alone can only be
    /// all-or-nothing: either a projection discharges the whole holder — so
    /// `p.b` leaks silently — or it discharges nothing, and `w.conn.close()` on a
    /// wrapper with one resource can't be written at all, because there is no
    /// `w.close()` to call (#828).
    resource_field_debts: HashMap<String, Vec<Vec<String>>>,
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
    /// `let tmp = src.items` on a non-Copy field: `tmp` is a view of
    /// `src.items` under a name of its own (mem.borrowing/S1). Reading it is
    /// fine; handing it to an owner is the same E0909 the field read gets.
    field_views: HashMap<String, FieldView>,
    /// Views a `let` in an inner block hid by reusing the name: (the depth
    /// of that block, the name, the outer view), put back when it ends.
    shadowed_views: Vec<(u32, String, FieldView)>,
    /// Fields a paired read moved out and the refill hasn't put back yet:
    /// (root, field path, the binding that has it, where). The slot is empty
    /// until the refill, so reading it, or the value around it, is E0959.
    taken_fields: Vec<(String, Vec<String>, String, Span, Option<u32>)>,
    /// Set while the operand of a field read is checked: the outermost read
    /// already asked about taken fields for the whole path.
    field_path_checked: bool,
    /// Receivers and arguments a call already answered for, from what its
    /// callee reads (`replaces`): `self.bump()` with `self.log` taken reads
    /// `self.n` only.
    taken_judged: HashSet<rask_ast::NodeId>,
    /// `let x = p.f` reads a later `p.f = …` in the same list refills
    /// (`field_reuse::refill_pairs`): moves, not views.
    refill_takes: HashSet<rask_ast::NodeId>,
    /// The place an assignment is writing while its value is checked.
    /// `self.list = More(h, Heap(self.list))` builds the new value out of the
    /// old one, and the old one is gone afterwards, so a field read of the
    /// target itself moves out rather than viewing.
    store_target: Option<(String, Vec<String>)>,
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
    /// How many times each linear name has been assigned a new value. The
    /// commit window reads it: `rest = *next` means the old `rest` was
    /// consumed, which is the commitment, and the new one starts its own.
    refills: HashMap<String, u32>,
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
    /// Span of the `ensure` statement that registered each resource (C4 diagnostics).
    ensure_spans: HashMap<String, Span>,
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
    /// Link locals whose initializer was a `rack.insert(...)` — they name a node
    /// nothing else in this body has a name for, so a delete elsewhere can't be
    /// deleting them. Every other link local is *derived* (a field read, an
    /// iteration binding, a call result) and may alias whatever a delete names.
    /// `take` parameters whose type is a link: the caller consumed the name at the
    /// call site, so deleting one here is already visible to them.
    /// Bindings whose resource the field walk could not name, and the shape that
    /// stopped it. These owe the whole binding; the reason rides along so the
    /// error can say why it named the root.
    coarse_resources: HashMap<String, String>,
    /// Parameters declared `deleting`: the caller was told this call may delete
    /// nodes it never named, so an unnamed delete through them is allowed.
    /// Names already reported by an exit check, so a body with several returns
    /// doesn't repeat itself.
    exit_reported: HashSet<String>,
    deleting_params: HashSet<String>,
    /// Which rack a link local came out of, by root name. A link's *type* can't
    /// say — two `Rack<Node>` parameters give links of the same type — so the
    /// origin is carried from wherever the link was derived.
    link_rack_root: HashMap<String, String>,
    /// A container that has had a link put into it, and which rack that link
    /// came from. E0379 walks *expressions* to find a link leaving, and a
    /// container is neither a link nor built where the link went in — `v.push(n)`
    /// several statements before `return v` (#941). The rack rides on the
    /// container name instead, so the same escape test covers it.
    container_link_rack: HashMap<String, String>,
    /// Rack bindings this body may write nodes through: `mut` locals, and
    /// `mutate`/`deleting` parameters. A link is an access path into a rack, not
    /// a permission of its own, so this is what a node write is checked against.
    writable_racks: HashSet<String>,
    /// Link parameters, by name. A link handed in this way has no rack in scope,
    /// so its writability was settled at the call site instead.
    link_params: HashSet<String>,
    /// Links this body may write nodes through: a `mutate`/`deleting` link
    /// parameter, and anything reached from one by following edges.
    ///
    /// Permission propagates *outward* along edges, which is the direction that
    /// makes sense: an edge only connects co-owned nodes, so if you may write
    /// this node you may write the ones it points at. The read-only case needs no
    /// propagation at all — no permission is the default, so a link derived from
    /// a plain borrow inherits nothing and stays a view.
    writable_links: HashSet<String>,
    take_link_params: HashSet<String>,
    identified_links: HashSet<String>,
    /// Spans where a link was consumed by `rack.delete(...)`, so a use-after-move
    /// on a link can tell "the node was deleted here" from "you moved it here".
    link_delete_spans: std::collections::HashSet<Span>,
    /// Link locals that died at a delete without being what it deleted: every
    /// one at a `clear` or a `deleting` call, and the possible aliases at a
    /// named one. Each may name a node that's still alive; it's revoked
    /// because nothing here can tell. Keyed by name as well as span, since
    /// the link a delete names dies at the same span and *was* deleted.
    link_revoked: std::collections::HashSet<(String, Span)>,
    /// mem.unsafe/PT1: what each binding holding a raw pointer points into,
    /// as the names of the values in this body that own that storage.
    ptr_sources: HashMap<String, Vec<String>>,
    /// A binding lent out of a collection (a loop item, a `with` element, a
    /// pattern over a borrowed value) and the collection: a pointer into the
    /// item points into the collection.
    ptr_lenders: HashMap<String, String>,
    /// Where a pointer died and why, keyed by the span its binding was marked
    /// gone at, the way `link_delete_spans` tells a delete from a move.
    ptr_deaths: HashMap<Span, Vec<(String, PointerLoss)>>,
    /// Parameters this body owns (`take`): a pointer into one can't leave it.
    taken_params: HashSet<String>,
    /// Set while walking the binding at the root of a field read whose result
    /// holds no pointer: a dead pointer elsewhere in the value doesn't stop it.
    pointer_free_read: bool,
    /// Functions declared `extern "C"` without a body. A pointer one answers
    /// points into nothing the compiler can see (PT1): C doesn't say.
    c_functions: HashSet<String>,
    /// PT1, inferred per body: for a function (`None`) or a method (its
    /// type), which parameters a returned pointer can point into, receiver
    /// included, by position (`pointers.rs`).
    pointer_returns: HashMap<(Option<String>, String), Vec<bool>>,
    /// Each method's parameter names in order, `self` included, so a call
    /// can line its receiver and arguments up with `pointer_returns`.
    method_params: HashMap<(String, String), Vec<String>>,
    /// Loops iterating a `Rack`'s own nodes: (element type key, binding names).
    /// A `delete` of one of those bindings is picking an arbitrary node rather
    /// than a node the caller named, so it invalidates every other link local.
    rack_iterations: Vec<(Option<String>, Vec<String>)>,
    /// Every parameter, with its written type when it has one.
    param_types: HashMap<String, Option<TypeExpr>>,
    /// SL1: Bindings created by `const` from non-copy expressions (block-scoped borrows).
    /// Maps binding name → block_id where the borrow was created.
    borrow_bindings: HashMap<String, u32>,
    /// The innermost declaration of each name in scope: its block, and whether
    /// it is a parameter. Saved and restored wherever a scope ends.
    binding_decl_blocks: HashMap<String, Declared>,
    /// The last `Declared::id` handed out.
    last_decl: u32,
    /// Declarations that hold a view link, by decl id, and whether the view
    /// is a closure's parameter. A plain `o: Link<T>` parameter is one; so is
    /// `let p = o` and `let o = o`, which copy the view under another
    /// declaration (PM10). Keyed by declaration, not name, so a new `o` that
    /// isn't a copy is not a view.
    view_decls: HashMap<u32, ViewOrigin>,
    /// Writes through a link declaration that wasn't a view when they were
    /// checked: (decl id, name, span). See `view_write`.
    link_writes: Vec<(u32, String, Span)>,
    /// SL1: Bindings that hold scope-limited closures.
    /// Maps binding name → (borrow_block, binding_block).
    /// borrow_block: the block where the captured borrow lives.
    /// binding_block: the block where the closure binding was declared.
    /// Escape: binding_block < borrow_block (binding outlives borrow).
    scope_limited_closures: HashMap<String, (u32, u32)>,
    /// O11: module-level const names. A const is never given away, so a
    /// consumption of one is an error rather than a move.
    module_consts: std::collections::HashSet<String>,
    /// SL1: each non-carrying closure expression's scope limit, keyed by the
    /// closure's own node.
    ///
    /// This was one `Option<u32>`, published before the body was walked with
    /// "record scope limit for the next binding to pick up". The next binding
    /// was often *inside* the body: the closure's own first `let` took the
    /// flag, so the closure itself came back unlimited and an innocent local
    /// got the limit instead. `mut sum = extra` inside a closure that captured
    /// a Vec was enough to reject the whole thing (#869). Keyed by node, a
    /// binding asks about its own initializer and the body can't answer for it.
    closure_scope_limits: HashMap<rask_ast::NodeId, u32>,
    /// The capture that set a closure literal's limit, when it is a local the
    /// closure points at, and the same for a name holding such a closure. The
    /// error names it: the closure outlives that variable.
    closure_points_at: HashMap<rask_ast::NodeId, String>,
    limited_points_at: HashMap<String, (String, Span)>,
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
    /// Which parameters each function and method can resize (`resize.rs`).
    fn_resizes: resize::FnResizes,
    /// What each function and method may write over under its `mutate`
    /// parameters (`replaces`).
    replaces: replaces::Replaces,
    /// Whether each function may store a link (mem.racks/RK16).
    link_stores: link_stores::LinkStores,
    /// Parameter pairs each function may use at the same time (conc.async/B4).
    parallel_uses: parallel_calls::ParallelUses,
    /// The parameters of the function being checked, in order, and where
    /// each is declared: a name refers to one only when it resolves there.
    current_params: Vec<String>,
    current_param_spans: Vec<Span>,
    /// While `link_stores` is worked out: summarizing, and the type
    /// parameters the body's possible stores hang on.
    summarizing: std::cell::Cell<bool>,
    link_param_hits: std::cell::RefCell<std::collections::BTreeSet<String>>,
    quiet_loops: HashSet<rask_ast::NodeId>,
    /// Method names some declaration gives no Rask body (`@native`,
    /// `@builtin`): a call that could reach one of them can't be summarised.
    bodyless_methods: HashSet<String>,
    method_resizes: resize::MethodResizes,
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
    /// Borrowed captures of a leaving task whose type names a type parameter.
    /// Whether one is Copy depends on the call, so each instantiation is asked
    /// (`check_generic_task_borrows`).
    generic_task_borrows: Vec<GenericTaskBorrow>,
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
    item_terminals: HashMap<(String, String), Terminal>,
    /// The body being checked is such a terminal: its callers hand it only
    /// items the chain owns (SEQ47), so it may keep its receiver's.
    keeps_own_items: bool,
    /// MC2: closure bindings that hold a mutable capture, and what they hold.
    /// `(binding, variables, where the closure was written, last statement that
    /// mentions the binding)` — the record dies at that statement, so reading
    /// the variable after the closure's last call is fine.
    mutable_captures: Vec<MutableCapture>,
    /// Errors accumulated during analysis.
    errors: Vec<OwnershipError>,
}

/// One generic function at one set of type arguments, re-checked because an
/// argument is linear (#1366).
///
/// The generic body was checked once with `T` standing for nothing in
/// particular, and a type parameter is never linear, so `func forget<T>(take
/// x: T) {}` passed and dropped whatever `Conn` it was handed. The spec checks
/// generics per usage with concrete types (`type.generics`, code
/// specialization), so the body is walked again with `T` read as `Conn`.
struct Instance {
    /// Type parameter name to the concrete type it stands for.
    subst: HashMap<String, Type>,
    /// The body's expression types with `subst` applied, where that changed them.
    node_types: HashMap<rask_ast::NodeId, Type>,
}

/// A leaving task in a generic body reads a borrowed name of type `ty`, which
/// mentions a type parameter.
struct GenericTaskBorrow {
    func: rask_ast::NodeId,
    name: String,
    lender: Lender,
    ty: Type,
    at: Span,
}

/// A generic instantiation waiting to be re-checked.
struct InstanceJob<'d> {
    func: &'d FnDecl,
    /// The type a method is declared on, as its header writes it (`Holder<T>`).
    owner: Option<TypeExpr>,
    subst: HashMap<String, Type>,
    /// The call in concrete code the instantiation was reached from.
    call_span: Span,
    /// Generic functions from that call down to this one, outermost first.
    chain: Vec<String>,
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

/// How long a pattern's bindings view the place they were read from.
#[derive(Debug, Clone, Copy)]
enum ViewsLast {
    /// The match arm or `if` branch the pattern guards.
    Arm,
    /// The rest of the block: `let Running(job) = self.state else { return }`.
    Block,
}

/// A non-Copy field read, as the value it views.
#[derive(Debug, Clone)]
struct FieldView {
    /// `src.items`, for messages: an element step reads `src.boxes[…].names`.
    path: String,
    /// The fields below `root`, with `replaces::ELEM` for each element step.
    steps: Vec<String>,
    /// `src`.
    root: String,
    field_ty: String,
    /// `let tmp = src.items` when it was bound to a name: `tmp` and the span.
    bound: Option<(String, Span)>,
    /// The block depth the view was bound at; it lasts until that block ends
    /// (mem.borrowing/S1).
    block: u32,
    /// The declaration `root` resolves to, so a later binding that reuses the
    /// name isn't taken for it.
    root_sym: Option<u32>,
    /// The declaration of the name bound to the view, so a later binding of
    /// that name (a loop variable) isn't taken for it.
    decl: Option<u32>,
    /// An element a container lent (`rows.get(i)`, `rows.find(p)`), not a
    /// field read. Storing one is `check_lent_escape`'s question; here it
    /// only stops the container changing under it.
    lent: bool,
}

/// A `for` binding the loop lends.
#[derive(Clone)]
struct LoopItem {
    /// The loop.
    span: Span,
    /// The collection, for messages.
    from: String,
    /// A sequence lends it, not a collection.
    by_sequence: bool,
    /// The variable the collection lives in, when it is one.
    root: Option<String>,
    /// The loop variable's declaration.
    decl: Option<u32>,
}

/// A non-Copy field read, as the place it reads.
struct ViewPlace {
    root: String,
    steps: Vec<String>,
    /// `root` and `steps` as written, for messages.
    shown: String,
    field_ty: String,
}

/// A value a container lent out, carried from wherever the walk found it to
/// the `return` that hands it on.
/// Who a chain's items belong to (`chain_head`).
#[derive(Debug)]
enum ChainHead {
    /// A `map` made them: the chain's own to give.
    Owns,
    /// Handed on from `head`. A collection still holds each item, so one
    /// can be read where it sits; anything else lends each item for one
    /// call.
    Lends { head: String, collection: bool },
    /// Nothing this walk can judge.
    Unknown,
}

#[derive(Debug, Clone)]
struct LentValue {
    /// `index.get(…)`, for the message.
    call: String,
    /// The container it came out of.
    holder: String,
    /// `Vec` or `Map` — which one, for naming the copying spelling.
    lender: String,
    payload_ty: String,
    /// The method that hands back a copy, when the container has one.
    clone_form: Option<String>,
    /// The lookup itself, which may be several lines from the `return`.
    span: Span,
    /// Where the element sits: the holder's root, the steps down to the
    /// element, and the declaration the root resolves to. `None` when the
    /// holder isn't a place.
    place: Option<(String, Vec<String>, Option<u32>)>,
}

/// One live mutable capture: a closure binding and the variables its body writes.
#[derive(Debug, Clone)]
struct MutableCapture {
    /// The name the closure is bound to.
    holder: String,
    /// Variables from the enclosing scope the body assigns to.
    vars: Vec<String>,
    /// Where the closure literal is.
    span: Span,
    /// Index of the last statement in the holder's block that mentions it.
    dies_after: usize,
    /// Which block's statement list `dies_after` counts in.
    block: u32,
}

impl<'a> OwnershipChecker<'a> {
    pub fn new(program: &'a TypedProgram) -> Self {
        Self {
            program,
            instance: None,
            self_ty: None,
            bindings: HashMap::new(),
            binding_types: HashMap::new(),
            borrows: Vec::new(),
            current_block: 0,
            current_stmt: 0,
            resource_bindings: HashSet::new(),
            resource_acquired_at: HashMap::new(),
            loop_entry_resources: Vec::new(),
            resource_field_debts: HashMap::new(),
            owned_bindings: HashSet::new(),
            lent_locals: HashMap::new(),
            borrowed_params: HashMap::new(),
            parts: Parts::default(),
            field_views: HashMap::new(),
            shadowed_views: Vec::new(),
            taken_fields: Vec::new(),
            field_path_checked: false,
            taken_judged: HashSet::new(),
            refill_takes: HashSet::new(),
            store_target: None,
            borrowed_loop_items: HashMap::new(),
            borrowed_with: HashMap::new(),
            copy_params: HashSet::new(),
            loop_exits: Vec::new(),
            loop_continues: Vec::new(),
            refills: HashMap::new(),
            borrowed_captures: HashMap::new(),
            closure_params: HashSet::new(),
            mutate_params: HashMap::new(),
            ensure_registered: HashSet::new(),
            ensure_spans: HashMap::new(),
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
            coarse_resources: HashMap::new(),
            exit_reported: HashSet::new(),
            deleting_params: HashSet::new(),
            link_rack_root: HashMap::new(),
            container_link_rack: HashMap::new(),
            writable_racks: HashSet::new(),
            link_params: HashSet::new(),
            writable_links: HashSet::new(),
            take_link_params: HashSet::new(),
            identified_links: HashSet::new(),
            link_delete_spans: std::collections::HashSet::new(),
            link_revoked: std::collections::HashSet::new(),
            ptr_sources: HashMap::new(),
            ptr_lenders: HashMap::new(),
            ptr_deaths: HashMap::new(),
            taken_params: HashSet::new(),
            pointer_free_read: false,
            c_functions: HashSet::new(),
            pointer_returns: HashMap::new(),
            method_params: HashMap::new(),
            rack_iterations: Vec::new(),
            param_types: HashMap::new(),
            borrow_bindings: HashMap::new(),
            binding_decl_blocks: HashMap::new(),
            last_decl: 0,
            view_decls: HashMap::new(),
            link_writes: Vec::new(),
            scope_limited_closures: HashMap::new(),
            module_consts: std::collections::HashSet::new(),
            closure_scope_limits: HashMap::new(),
            closure_points_at: HashMap::new(),
            limited_points_at: HashMap::new(),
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
            fn_resizes: HashMap::new(),
            replaces: HashMap::new(),
            link_stores: HashMap::new(),
            parallel_uses: HashMap::new(),
            current_params: Vec::new(),
            current_param_spans: Vec::new(),
            summarizing: std::cell::Cell::new(false),
            link_param_hits: std::cell::RefCell::new(std::collections::BTreeSet::new()),
            quiet_loops: HashSet::new(),
            bodyless_methods: HashSet::new(),
            method_resizes: HashMap::new(),
            type_params_in_scope: Vec::new(),
            current_fn: None,
            generic_task_borrows: Vec::new(),
            header_type_params: Vec::new(),
            closure_writes_a_capture: HashSet::new(),
            mutable_captures: Vec::new(),
            fn_take_params: HashMap::new(),
            fn_deleting_params: HashMap::new(),
            method_deleting: HashMap::new(),
            yield_params: HashSet::new(),
            item_terminals: HashMap::new(),
            keeps_own_items: false,
            errors: Vec::new(),
        }
    }

    /// type.sequence/SEQ34, SEQ47: a terminal that keeps items keeps only
    /// what the chain owns, or a Copy item it copies. `to_vec`, `to_map` and
    /// `reduce` keep every item they're handed; `find`, `min`, `max` and their
    /// `_by` and `_by_key` forms keep the one they answer with.
    ///
    /// A collection's items sit in the collection, so a picked one is the
    /// element where it sits, a view like `get`'s (`picks_lent_item`). That
    /// leaves the others: `to_vec` and friends over a collection's lent items,
    /// and any keeping terminal over a sequence that makes its items or that
    /// the frame can't see into. A yield lends its item for one call, so once
    /// the walk moves on nothing holds it. Natively the compiler made these
    /// work by cloning each item behind the program's back (#1415 was the
    /// double free before that). A `map` in front is the copy written out.
    fn check_terminal_keeps_owned_items(&mut self, expr: &Expr, object: &Expr, method: &str) {
        let Some(terminal) = self.item_terminal(object, method) else { return };
        let picks = terminal == Terminal::Picks;
        if self.keeps_own_items && Self::rooted_at_self(self.chain_source(object)) {
            return;
        }
        let ChainHead::Lends { head, collection } = self.chain_head(object) else { return };
        if picks && collection {
            return;
        }
        let Some(result) = self.node_ty(&expr.id) else { return };
        // The item as the terminal sees it: a `T?` for the pickers and
        // `reduce`, a `Vec<T>` for `to_vec`, and for `to_map` the key and
        // the value, either of which may be the lent one.
        let mut items: Vec<Type> = match self.type_name_of(result).as_deref() {
            Some("Vec") => Self::vec_elem(result).into_iter().collect(),
            Some("Map") => match result {
                Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => args
                    .iter()
                    .filter_map(|a| match a {
                        rask_types::GenericArg::Type(t) => Some((**t).clone()),
                    })
                    .collect(),
                _ => Vec::new(),
            },
            _ => result.as_option().cloned().into_iter().collect(),
        };
        // `enumerate` builds its pair, so the pair is the chain's own; only
        // the half it was lent has to copy. `v.enumerate().to_vec()` over
        // strings is a `(u64, string)`: 24 bytes, not Copy, and nothing in it
        // that isn't.
        if Self::chain_has(object, "enumerate") {
            items = items
                .into_iter()
                .map(|t| match &t {
                    Type::Tuple(parts) if parts.len() == 2 => parts[1].clone(),
                    _ => t,
                })
                .collect();
        }
        let Some(elem) = items.into_iter().find(|t| {
            // Not settled: nothing to judge, and the checker reports it. An
            // unbounded `T` moves (G1a).
            self.copy_verdict_params_move(t) == CopyVerdict::Move
                // A box is shared by count, the way a derived container
                // shares its boxes: a second reference, not a deep clone.
                && !Self::is_boxed_interface(t)
        }) else {
            return;
        };
        self.errors.push(OwnershipError {
            kind: OwnershipErrorKind::KeepsLentItems {
                terminal: method.to_string(),
                elem: format!("{}", self.program.types.resolve_type_names(&elem)),
                lender: head,
                collection,
            },
            span: expr.span,
        });
    }

    /// type.sequence/SEQ47 for `Vec.zip`: it borrows both vectors and builds
    /// pairs that own what they hold, so each side has to be something a
    /// copy can produce. For a vector of vectors nothing could: the pairs and
    /// the source both held the same inner vectors and freed them twice
    /// (#1652). The interpreter copies values and never noticed.
    fn check_zip_items_copy(&mut self, expr: &Expr) {
        let is_vec_zip = matches!(
            self.program.call_targets.get(&expr.id),
            Some(rask_check::Callee::Method { recv, method, .. })
                if method == "zip"
                    && rask_check::receiver_name(recv, &self.program.types).as_deref() == Some("Vec")
        );
        if !is_vec_zip {
            return;
        }
        let Some(Type::Tuple(parts)) = self.node_ty(&expr.id).and_then(Self::vec_elem) else { return };
        for elem in &parts {
            if matches!(elem, Type::Var(_)) || self.is_copy(elem) || Self::is_boxed_interface(elem) {
                continue;
            }
            self.errors.push(OwnershipError {
                kind: OwnershipErrorKind::ZipOfLentItems {
                    elem: format!("{}", self.program.types.resolve_type_names(elem)),
                },
                span: expr.span,
            });
            return;
        }
    }

    /// What `object.method(…)` does with the items it's handed, if it's a
    /// terminal that keeps any. An array walks as a sequence.
    fn item_terminal(&self, object: &Expr, method: &str) -> Option<Terminal> {
        let ty = self.node_ty(&object.id)?;
        let host = match ty {
            Type::Array { .. } => "Sequence".to_string(),
            other => self.type_name_of(other)?,
        };
        self.item_terminals.get(&(host, method.to_string())).copied()
    }

    /// `self`, or a place inside it (`self.entries`).
    fn rooted_at_self(expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::Ident(n) => n == "self",
            ExprKind::Field { object, .. } | ExprKind::Index { object, .. } => Self::rooted_at_self(object),
            ExprKind::MethodCall { object, .. } => Self::rooted_at_self(object),
            _ => false,
        }
    }

    /// Adapters that hand on what they were given. `enumerate` hands on each
    /// item too, paired with its index; `as_sequence` is the collection's own
    /// chain head (SEQ49).
    const LENDS: &'static [&'static str] =
        &["filter", "take", "skip", "take_while", "skip_while", "enumerate", "as_sequence"];

    /// Who the items of a chain belong to, read off its shape (SEQ34): walk
    /// back through the adapters that hand on what they were given, and see
    /// what's left.
    fn chain_head(&self, expr: &Expr) -> ChainHead {
        let cur = self.chain_source(expr);
        if let ExprKind::MethodCall { object, method, args, .. } = &cur.kind {
            // A `map` makes values for the chain, which are its own to give.
            if matches!(method.as_str(), "map" | "filter_map") {
                return ChainHead::Owns;
            }
            // `flat_map(f)` is `map(f).flatten()`: it yields what each
            // sequence `f` makes yields, so it owns its items only when every
            // one of those does. Classed as owning,
            // `h.as_sequence().flat_map(|r| r.as_sequence()).find(p)` kept a
            // row `h` still held and natively freed it twice.
            if method == "flat_map" {
                if args.first().is_some_and(|f| self.closure_makes_owners(&f.expr)) {
                    return ChainHead::Owns;
                }
                let head = Self::call_text(cur).unwrap_or_else(|| "the sequence".to_string());
                return ChainHead::Lends { head, collection: false };
            }
            // `chain` yields each half's items as that half hands them over:
            // owned only when both halves own theirs. A lent item stays lent
            // through the second yield, and nothing holds it where a pick
            // could read it in place, so it isn't a collection's any more.
            // Classed as unknowable, `a.as_sequence().chain(b.as_sequence())
            // .find(p)` over vectors of vectors kept a lent row as the
            // answer and natively freed it twice.
            if method == "chain" {
                let other = args.first().map(|a| self.chain_head(&a.expr));
                return match (self.chain_head(object), other) {
                    (ChainHead::Owns, Some(ChainHead::Owns)) => ChainHead::Owns,
                    (ChainHead::Lends { head, .. }, _) | (_, Some(ChainHead::Lends { head, .. })) => {
                        ChainHead::Lends { head, collection: false }
                    }
                    _ => ChainHead::Unknown,
                };
            }
            if method == "flatten" {
                // `Vec<Vec<T>>.flatten` yields `self[i][j]`: an element of a
                // vector it walks, lent for one call (SEQ34).
                if self.node_ty(&object.id).and_then(|t| self.type_name_of(t)).as_deref() == Some("Vec") {
                    let head = Self::call_text(cur).unwrap_or_else(|| "the sequence".to_string());
                    return ChainHead::Lends { head, collection: false };
                }
                // `Sequence<Sequence<U>>.flatten` yields what each inner
                // sequence yields. Out of a `map(f)` (through any adapters
                // that hand its sequences on) every inner sequence is one `f`
                // made, so `f`'s results say who owns the items; any other
                // inner sequence was handed to the chain and lends its items
                // like every sequence does (SEQ34). Classed as unknowable,
                // `g.map(|r| r.as_sequence()).flatten().find(p)` kept a row
                // `g` still held and natively freed it twice.
                if let ExprKind::MethodCall { method: m, args: margs, .. } = &self.chain_source(object).kind {
                    if m == "map" && margs.first().is_some_and(|f| self.closure_makes_owners(&f.expr)) {
                        return ChainHead::Owns;
                    }
                }
                let head = Self::call_text(cur).unwrap_or_else(|| "the sequence".to_string());
                return ChainHead::Lends { head, collection: false };
            }
        }
        let Some(ty) = self.node_ty(&cur.id) else { return ChainHead::Unknown };
        let is_vec = matches!(self.type_name_of(ty).as_deref(), Some("Vec"));
        let is_array = matches!(ty, Type::Array { .. });
        // A vector or array made for the chain (`load().find(p)`,
        // `v.take_all()`, `[a, b]`) is nobody else's, so its elements are the
        // chain's to give: a call's result is its caller's (mem.borrowing/S3),
        // a literal is a temporary that owns what was put in it, and a lookup
        // that lends answers an option, never a bare `Vec`. An `enumerate`
        // pair is built around the element, and nothing moves it out first.
        if (is_vec || is_array)
            && matches!(
                cur.kind,
                ExprKind::Call { .. } | ExprKind::MethodCall { .. } | ExprKind::Array(_)
            )
            && !Self::chain_has_before(expr, cur, "enumerate")
        {
            return ChainHead::Owns;
        }
        let head = Self::render_place(cur)
            .or_else(|| Self::call_text(cur))
            .unwrap_or_else(|| "the sequence".to_string());
        // A vector or an array held in a place holds its elements where a
        // pick can answer with one (mem.borrowing/B1). A map's pairs are made
        // by the walk, so they lend like any sequence's items.
        if is_vec || is_array {
            return ChainHead::Lends { head, collection: Self::is_place(cur) };
        }
        if matches!(self.type_name_of(ty).as_deref(), Some("Map" | "Set" | "Sequence")) {
            return ChainHead::Lends { head, collection: false };
        }
        ChainHead::Unknown
    }

    /// Whether every value the closure `f` can answer, its tail and each
    /// `return`, owns the items it yields.
    fn closure_makes_owners(&self, f: &Expr) -> bool {
        let ExprKind::Closure { body, .. } = &f.kind else { return false };
        let mut results = Vec::new();
        Self::tail_values(body, &mut results);
        rask_ast::visit::walk_expr_pruned(body, &mut |e| {
            if matches!(e.kind, ExprKind::Closure { .. }) {
                return false;
            }
            for st in Self::own_stmts(e) {
                if let StmtKind::Return(Some(v)) = &st.kind {
                    results.push(v);
                }
            }
            true
        });
        !results.is_empty() && results.iter().all(|e| self.result_owns_items(e))
    }

    /// Whether the items of `e`, a value a closure answers, are its
    /// receiver's. A collection answered is handed over whole, with what it
    /// holds (mem.borrowing/S3); a sequence owns its items when its head does.
    fn result_owns_items(&self, e: &Expr) -> bool {
        match self.node_ty(&e.id) {
            Some(Type::Array { .. }) => true,
            Some(t) if self.type_name_of(t).as_deref() == Some("Vec") => true,
            _ => matches!(self.chain_head(e), ChainHead::Owns),
        }
    }

    /// The values `e` can finish with, through blocks and the arms of an
    /// `if` or `match`. A block ending in a statement adds nothing: its exits
    /// are its `return`s.
    fn tail_values<'e>(e: &'e Expr, out: &mut Vec<&'e Expr>) {
        match &e.kind {
            ExprKind::Block(stmts) => {
                if let Some(Stmt { kind: StmtKind::Expr(v), .. }) = stmts.last() {
                    Self::tail_values(v, out);
                }
            }
            ExprKind::If { then_branch, else_branch, .. } | ExprKind::IfLet { then_branch, else_branch, .. } => {
                Self::tail_values(then_branch, out);
                if let Some(e) = else_branch {
                    Self::tail_values(e, out);
                }
            }
            ExprKind::Match { arms, .. } => {
                for arm in arms {
                    Self::tail_values(&arm.body, out);
                }
            }
            _ => out.push(e),
        }
    }

    /// What a chain walks: `expr` with the adapters that hand on what they
    /// were given peeled off.
    fn chain_source<'e>(&self, expr: &'e Expr) -> &'e Expr {
        let mut cur = expr;
        while let ExprKind::MethodCall { object, method, .. } = &cur.kind {
            let lends = Self::LENDS.contains(&method.as_str())
                // A map's keys and values sit in the map.
                || (matches!(method.as_str(), "keys" | "values")
                    && self.node_ty(&object.id).and_then(|t| self.type_name_of(t)).as_deref() == Some("Map"));
            if !lends {
                break;
            }
            cur = object;
        }
        cur
    }

    /// `rows`, `self.rows` or `grid[i]`: storage that outlives the statement.
    fn is_place(expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::Ident(_) => true,
            ExprKind::Field { object, .. } | ExprKind::Index { object, .. } => Self::is_place(object),
            _ => false,
        }
    }

    /// Whether a chain passes through `adapter`.
    /// Whether the adapters between `expr` and its source `cur` include
    /// `adapter`.
    fn chain_has_before(expr: &Expr, cur: &Expr, adapter: &str) -> bool {
        let mut at = expr;
        while !std::ptr::eq(at, cur) {
            let ExprKind::MethodCall { object, method, .. } = &at.kind else { return false };
            if method == adapter {
                return true;
            }
            at = object;
        }
        false
    }

    fn chain_has(expr: &Expr, adapter: &str) -> bool {
        let mut cur = expr;
        while let ExprKind::MethodCall { object, method, .. } = &cur.kind {
            if method == adapter {
                return true;
            }
            cur = object;
        }
        false
    }

    /// `any Interface`.
    fn is_boxed_interface(ty: &Type) -> bool {
        matches!(ty, Type::InterfaceObject { .. })
    }

    /// `T` out of a `Vec<T>`.
    fn vec_elem(ty: &Type) -> Option<Type> {
        let args = match ty {
            Type::Generic { args, .. } | Type::UnresolvedGeneric { args, .. } => args,
            _ => return None,
        };
        match args.first()? {
            rask_types::GenericArg::Type(t) => Some((**t).clone()),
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
        if let Some(inst) = self.instance {
            if let Some(t) = inst.node_types.get(id) {
                return Some(t);
            }
        }
        program.node_types.get(id)
    }

    /// A written type that names a parameter of the instance being re-checked.
    fn instance_type(&self, ty: &TypeExpr) -> Option<&'a Type> {
        let inst = self.instance?;
        if !ty.args().is_empty() {
            return None;
        }
        inst.subst.get(ty.bare_name()?)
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
        self.infer_resizes(&[extra, decls]);
        self.infer_replaces(&[extra, decls]);
        self.infer_link_stores(&[extra, decls]);
        self.infer_parallel_uses(&[extra, decls]);
        self.infer_pointer_returns(&[extra, decls]);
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
                    let terminal = if rask_ast::attr::has(&m.attrs, "picks_item") {
                        Some(Terminal::Picks)
                    } else if rask_ast::attr::has(&m.attrs, "keeps_items") {
                        Some(Terminal::KeepsAll)
                    } else {
                        None
                    };
                    if let Some(t) = terminal {
                        self.item_terminals.insert((ty.clone(), m.name.clone()), t);
                    }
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
        self.check_size_fences(decls);
        self.check_generic_size_fences(decls);
        self.check_linear_instantiations(decls);
        self.check_generic_takes(decls);
        self.check_generic_task_borrows(decls);
        self.check_generic_element_uses(decls);
        OwnershipResult {
            errors: self.errors,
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

    /// SM1/SM2: a `@small` type asserts it stays within the copy threshold.
    ///
    /// The annotation buys one thing — the error lands *here* rather than at
    /// every use site. Adding a field that pushes a struct past 16 bytes flips
    /// every assignment from copy to move (VS1/VS6), and those errors surface
    /// wherever the type is passed, with only the `MoveReason` note connecting
    /// them back to a field nobody was looking at.
    ///
    /// Nothing else changes: `@small` never raises the threshold and never
    /// makes a type copy that otherwise wouldn't. It's an assertion about
    /// layout, so the check is a size comparison and nothing more (SM1).
    fn check_size_fences(&mut self, decls: &[Decl]) {
        for decl in decls {
            let DeclKind::Struct(s) = &decl.kind else { continue };
            if !s.attrs.iter().any(|a| a.is("small")) {
                continue;
            }
            let Some(type_id) = self.program.types.get_type_id(&s.name) else { continue };
            let ty = rask_types::Type::Named(type_id);
            // A declaration, outside any function: no parameters in scope.
            let size = self.program.types.copy_size(&ty, &rask_check::no_params);
            if size <= 16 {
                continue;
            }
            // Name the field that took it over: in memory order, the first
            // one whose end crosses 16 is the one a reader would delete or
            // shrink. More useful than the total alone, which says the type is
            // too big without saying where to look.
            let offending_field = self
                .program
                .types
                .first_field_past(&ty, 16, &rask_check::no_params)
                .map(|f| (f.name, f.size as usize));
            self.errors.push(OwnershipError {
                kind: OwnershipErrorKind::SmallTypeTooBig {
                    type_name: s.name.clone(),
                    size,
                    offending_field,
                },
                span: decl.span,
            });
        }
    }

    /// SM3: a `@small` generic type has to fit at *every* instantiation.
    ///
    /// The annotation is read at the definition, but it's a promise about the
    /// concrete types callers plug in. `@small struct Pair<T>` is 16 bytes at
    /// `Pair<i64>` and 32 at `Pair<string>` — the same source text, one of
    /// which quietly breaks the promise. Checking only the declaration would
    /// pass both, which is the worst of the two: the annotation says "cheap to
    /// copy" and the reader has no way to tell it isn't.
    ///
    /// So every instantiation the program actually mentions gets sized with
    /// its type arguments substituted in. The error lands on the declaration
    /// rather than the use site, because that's where the promise was made and
    /// where either fix goes — narrow what the type holds, or drop `@small`.
    /// Each body the declarations run, with the type parameters in scope in
    /// it: the rules `check_fn` uses.
    fn bodies_with_params<'d>(&self, decls: &'d [Decl]) -> Vec<(Vec<&'d [Stmt]>, Vec<String>)> {
        let method = |f: &'d FnDecl, owner: Vec<String>| {
            let mut params = owner;
            params.extend(rask_ast::type_params::signature_type_param_names(f));
            (vec![f.body.as_slice()], params)
        };
        let mut out = Vec::new();
        for decl in decls {
            match &decl.kind {
                DeclKind::Fn(f) => out.push(method(f, Vec::new())),
                DeclKind::Struct(s) => {
                    let owner: Vec<String> = s.type_params.iter().map(|p| p.name.clone()).collect();
                    out.extend(s.methods.iter().map(|m| method(m, owner.clone())));
                }
                DeclKind::Enum(e) => {
                    let owner: Vec<String> = e.type_params.iter().map(|p| p.name.clone()).collect();
                    out.extend(e.methods.iter().map(|m| method(m, owner.clone())));
                }
                DeclKind::Impl(i) => {
                    let mut owner = rask_check::header_type_params(i, &self.program.types);
                    owner.extend(i.where_bounds.iter().map(|p| p.name.clone()));
                    out.extend(i.methods.iter().map(|m| method(m, owner.clone())));
                }
                // A default method: the interface's parameters and `Self`.
                DeclKind::Interface(t) => {
                    let mut owner: Vec<String> = t.type_params.iter().map(|p| p.name.clone()).collect();
                    owner.push("Self".to_string());
                    out.extend(t.methods.iter().map(|m| method(m, owner.clone())));
                }
                DeclKind::Test(t) => out.push((vec![t.body.as_slice()], Vec::new())),
                DeclKind::Benchmark(b) => out.push((vec![b.body.as_slice()], Vec::new())),
                _ => {}
            }
        }
        out
    }

    fn check_generic_size_fences(&mut self, decls: &[Decl]) {
        // Only generic structs carrying the fence. Concrete ones already went
        // through check_size_fences.
        let mut fenced: HashMap<String, Span> = HashMap::new();
        for decl in decls {
            let DeclKind::Struct(s) = &decl.kind else { continue };
            if s.type_params.is_empty() || !s.attrs.iter().any(|a| a.is("small")) {
                continue;
            }
            fenced.insert(s.name.clone(), decl.span);
        }
        if fenced.is_empty() {
            return;
        }

        // Every generic type the program mentions, from the types the checker
        // settled on. Nested ones count too — `Vec<Pair<string>>` instantiates
        // `Pair<string>` just as much as a bare binding does. One that still
        // names a type parameter of the body it's in (`Duo<Big>` inside
        // `func first<Big>`) is no instantiation yet, and its instances at
        // concrete arguments exist only once the body is instantiated, which
        // this pass doesn't see (#1815).
        let mut instances: Vec<(rask_types::TypeId, Vec<rask_types::GenericArg>)> = Vec::new();
        for (bodies, params) in self.bodies_with_params(decls) {
            let mut found = Vec::new();
            // A called function's own type (`func(Duo<Big>) -> Big` for a
            // generic `first<Big>`) names the callee's parameters, not an
            // instantiation; the call's arguments and result say what it was
            // called with.
            let mut callees = HashSet::new();
            for stmt in bodies.iter().copied().flatten() {
                rask_ast::visit::walk_stmt(stmt, &mut |e| {
                    if let ExprKind::Call { func, .. } = &e.kind {
                        callees.insert(func.id);
                    }
                });
            }
            for stmt in bodies.into_iter().flatten() {
                rask_ast::visit::walk_stmt(stmt, &mut |e| {
                    if callees.contains(&e.id) {
                        return;
                    }
                    if let Some(ty) = self.program.node_types.get(&e.id) {
                        collect_generic_instances(ty, &mut found);
                    }
                });
            }
            instances.extend(found.into_iter().filter(|(_, args)| {
                !args.iter().any(|a| matches!(a, rask_types::GenericArg::Type(t) if mentions_param(t, &params)))
            }));
        }
        for decl in decls {
            if let DeclKind::Const(c) = &decl.kind {
                rask_ast::visit::walk_expr(&c.init, &mut |e| {
                    if let Some(ty) = self.program.node_types.get(&e.id) {
                        collect_generic_instances(ty, &mut instances);
                    }
                });
            }
        }

        let mut reported: HashSet<String> = HashSet::new();
        for (base, args) in instances {
            let Some(rask_types::TypeDef::Struct { name, type_params, fields, .. }) =
                self.program.types.get(base)
            else {
                continue;
            };
            let (name, type_params, fields) =
                (name.clone(), type_params.clone(), fields.clone());
            let Some(decl_span) = fenced.get(&name).copied() else { continue };
            if type_params.len() != args.len() {
                continue;
            }

            let full = Type::Generic { base, args: args.clone() };
            let rendered = format!("{}", self.program.types.resolve_type_names(&full));
            if !reported.insert(rendered.clone()) {
                continue;
            }

            let subst: HashMap<&str, &Type> = type_params
                .iter()
                .zip(args.iter())
                .filter_map(|(p, a)| match a {
                    rask_types::GenericArg::Type(t) => Some((p.as_str(), t.as_ref())),
                })
                .collect();

            let total = self.program.types.copy_size(&full, &rask_check::no_params);
            if total <= 16 {
                continue;
            }
            let offender = self.program.types.first_field_past(&full, 16, &rask_check::no_params).map(|f| {
                let concrete = fields
                    .iter()
                    .find(|(n, _)| *n == f.name)
                    .map(|(_, t)| substitute_params(t, &subst));
                let ty_text = match concrete {
                    Some(t) => format!("{}", self.program.types.resolve_type_names(&t)),
                    None => f.ty.to_string(),
                };
                (f.name, f.size as usize, ty_text)
            });

            self.errors.push(OwnershipError {
                kind: OwnershipErrorKind::SmallInstantiationTooBig {
                    type_name: rendered,
                    base_name: name.as_str().to_string(),
                    size: total,
                    offending_field: offender,
                },
                span: decl_span,
            });
        }
    }

    /// #1366: walk each generic function again for every set of type
    /// arguments that includes a linear one, and report what that walk finds
    /// at the call that asked for it.
    ///
    /// Once per `(function, type arguments)`. A generic calling another generic
    /// passes the obligation on, so the inner call is queued with the outer
    /// substitution applied and still blamed on the outer call.
    fn check_linear_instantiations(&mut self, decls: &[Decl]) {
        let generic_fns = generic_bodies(decls);
        if generic_fns.is_empty() {
            return;
        }

        let mut queue: std::collections::VecDeque<InstanceJob> = std::collections::VecDeque::new();
        for decl in decls {
            for stmt in decl_body(decl) {
                rask_ast::visit::walk_stmt(stmt, &mut |e| {
                    if let Some(job) = self.instance_at(e, &generic_fns, &HashMap::new(), None, true) {
                        queue.push_back(job);
                    }
                });
            }
        }

        let mut seen: HashSet<(String, String)> = HashSet::new();
        while let Some(job) = queue.pop_front() {
            if !seen.insert((callee_label(&job), render_subst(&job.subst, self.program))) {
                continue;
            }
            for err in self.instance_errors(job.func, job.owner.as_ref(), &job.subst) {
                self.errors.push(OwnershipError {
                    kind: OwnershipErrorKind::LinearInGenericInstance {
                        chain: job.chain.clone(),
                        type_args: render_subst(&job.subst, self.program),
                        inner_span: err.span,
                        inner: Box::new(err.kind),
                    },
                    span: job.call_span,
                });
            }
            for stmt in &job.func.body {
                rask_ast::visit::walk_stmt(stmt, &mut |e| {
                    if let Some(inner) = self.instance_at(e, &generic_fns, &job.subst, Some(&job), true) {
                        queue.push_back(inner);
                    }
                });
            }
        }
    }

    /// conc.sync/SH9 in a generic body. `take` on a `Shared<T>` empties the
    /// box, which is sound only when `T` is consumed exactly once. The body
    /// can't promise that, so each call that fixes `T` is asked instead, and a
    /// call supplying an `i64` is the one reported. A generic calling a generic
    /// passes its `T` on, the same way `check_linear_instantiations` does.
    fn check_generic_takes(&mut self, decls: &[Decl]) {
        let generic_fns = generic_bodies(decls);
        let mut takes: HashMap<*const FnDecl, Vec<(String, Span)>> = HashMap::new();
        for (func, _) in generic_fns.values() {
            for stmt in &func.body {
                rask_ast::visit::walk_stmt(stmt, &mut |e| {
                    let ExprKind::MethodCall { object, method, args, .. } = &e.kind else { return };
                    if method != "take" || !args.is_empty() {
                        return;
                    }
                    let payload = self
                        .node_ty(&object.id)
                        .and_then(|t| self.program.types.shared_payload(t));
                    if let Some(Type::UnresolvedNamed(p)) = payload {
                        if is_type_param_name(p) {
                            takes.entry(*func as *const FnDecl).or_default().push((p.clone(), e.span));
                        }
                    }
                });
            }
        }
        if takes.is_empty() {
            return;
        }

        let mut queue: std::collections::VecDeque<InstanceJob> = std::collections::VecDeque::new();
        for decl in decls {
            for stmt in decl_body(decl) {
                rask_ast::visit::walk_stmt(stmt, &mut |e| {
                    if let Some(job) = self.instance_at(e, &generic_fns, &HashMap::new(), None, false) {
                        queue.push_back(job);
                    }
                });
            }
        }
        let mut seen: HashSet<(String, String)> = HashSet::new();
        while let Some(job) = queue.pop_front() {
            if !seen.insert((callee_label(&job), render_subst(&job.subst, self.program))) {
                continue;
            }
            for (param, take_at) in takes.get(&(job.func as *const FnDecl)).into_iter().flatten() {
                let Some(arg) = job.subst.get(param) else { continue };
                // Still a parameter: the caller is generic itself, and its
                // own callers are the ones that fix it.
                // An error or an open variable was reported where it came from.
                if matches!(arg, Type::UnresolvedNamed(n) if is_type_param_name(n))
                    || matches!(arg, Type::Error | Type::Var(_))
                    || self.program.types.is_linear_value(arg)
                {
                    continue;
                }
                self.errors.push(OwnershipError {
                    kind: OwnershipErrorKind::TakeInGenericInstance {
                        chain: job.chain.clone(),
                        param: param.clone(),
                        type_arg: format!("{}", self.program.types.resolve_type_names(arg)),
                        take_at: *take_at,
                    },
                    span: job.call_span,
                });
            }
            for stmt in &job.func.body {
                rask_ast::visit::walk_stmt(stmt, &mut |e| {
                    if let Some(inner) = self.instance_at(e, &generic_fns, &job.subst, Some(&job), false) {
                        queue.push_back(inner);
                    }
                });
            }
        }
    }

    /// conc.async/S5 in a generic body. A task that leaves its block may read
    /// a borrowed `x: T` when `T` is Copy, since the task gets its own copy,
    /// and must not otherwise. Each call that fixes `T` is asked, and one
    /// supplying a type that moves is reported there.
    fn check_generic_task_borrows(&mut self, decls: &[Decl]) {
        if self.generic_task_borrows.is_empty() {
            return;
        }
        let generic_fns = generic_bodies(decls);
        let mut queue: std::collections::VecDeque<InstanceJob> = std::collections::VecDeque::new();
        for decl in decls {
            for stmt in decl_body(decl) {
                rask_ast::visit::walk_stmt(stmt, &mut |e| {
                    if let Some(job) = self.instance_at(e, &generic_fns, &HashMap::new(), None, false) {
                        queue.push_back(job);
                    }
                });
            }
        }
        let mut seen: HashSet<(String, String)> = HashSet::new();
        let mut found = Vec::new();
        while let Some(job) = queue.pop_front() {
            if !seen.insert((callee_label(&job), render_subst(&job.subst, self.program))) {
                continue;
            }
            for b in self.generic_task_borrows.iter().filter(|b| b.func == job.func.id) {
                let ty = rask_check::substitute_type(&b.ty, &job.subst);
                // Still a parameter: the caller is generic itself, and its
                // own callers fix it.
                if ty.mentions_type_param(&is_type_param_name) || matches!(ty, Type::Error | Type::Var(_)) {
                    continue;
                }
                if self.is_copy(&ty) || self.is_link_type(&ty) {
                    continue;
                }
                found.push(OwnershipError {
                    kind: OwnershipErrorKind::TaskBorrowInGenericInstance {
                        chain: job.chain.clone(),
                        name: b.name.clone(),
                        lender: b.lender.clone(),
                        type_arg: format!("{}", self.program.types.resolve_type_names(&ty)),
                        read_at: b.at,
                    },
                    span: job.call_span,
                });
            }
            for stmt in &job.func.body {
                rask_ast::visit::walk_stmt(stmt, &mut |e| {
                    if let Some(inner) = self.instance_at(e, &generic_fns, &job.subst, Some(&job), false) {
                        queue.push_back(inner);
                    }
                });
            }
        }
        self.errors.extend(found);
    }

    /// mem.resources/RC5 in a generic body. `v.clear()` on a `Vec<T>` is fine
    /// for most `T` and drops what must be consumed for a linear one, so each
    /// call that fixes `T` is asked, the way `check_generic_takes` asks.
    fn check_generic_element_uses(&mut self, decls: &[Decl]) {
        let generic_fns = generic_bodies(decls);
        let mut uses: HashMap<*const FnDecl, Vec<(String, String, bool, Span)>> = HashMap::new();
        for (func, _) in generic_fns.values() {
            for stmt in &func.body {
                rask_ast::visit::walk_stmt(stmt, &mut |e| {
                    let ExprKind::MethodCall { method, .. } = &e.kind else { return };
                    let Some(rask_check::Callee::Method { recv, .. }) = self.program.call_targets.get(&e.id) else {
                        return;
                    };
                    let Type::Generic { base, args } = recv else { return };
                    if !matches!(self.program.types.type_name(*base).as_str(), "Vec" | "Map") {
                        return;
                    }
                    let effect = self.program.declared_effects(e.id);
                    if !(effect.drops_elements || effect.copies_elements) {
                        return;
                    }
                    for a in args {
                        if let rask_types::GenericArg::Type(t) = a {
                            if let Type::UnresolvedNamed(p) = t.as_ref() {
                                if is_type_param_name(p) {
                                    uses.entry(*func as *const FnDecl).or_default().push((
                                        p.clone(),
                                        method.clone(),
                                        effect.copies_elements,
                                        e.span,
                                    ));
                                }
                            }
                        }
                    }
                });
            }
        }
        if uses.is_empty() {
            return;
        }

        let mut queue: std::collections::VecDeque<InstanceJob> = std::collections::VecDeque::new();
        for decl in decls {
            for stmt in decl_body(decl) {
                rask_ast::visit::walk_stmt(stmt, &mut |e| {
                    if let Some(job) = self.instance_at(e, &generic_fns, &HashMap::new(), None, true) {
                        queue.push_back(job);
                    }
                });
            }
        }
        let mut seen: HashSet<(String, String)> = HashSet::new();
        while let Some(job) = queue.pop_front() {
            if !seen.insert((callee_label(&job), render_subst(&job.subst, self.program))) {
                continue;
            }
            for (param, method, copies, at) in uses.get(&(job.func as *const FnDecl)).into_iter().flatten() {
                let Some(arg) = job.subst.get(param) else { continue };
                if !self.program.types.holds_linear_value(arg) {
                    continue;
                }
                self.errors.push(OwnershipError {
                    kind: OwnershipErrorKind::ElementLostInGenericInstance {
                        chain: job.chain.clone(),
                        param: param.clone(),
                        type_arg: format!("{}", self.program.types.resolve_type_names(arg)),
                        method: method.clone(),
                        copies: *copies,
                        at: *at,
                    },
                    span: job.call_span,
                });
            }
            for stmt in &job.func.body {
                rask_ast::visit::walk_stmt(stmt, &mut |e| {
                    if let Some(inner) = self.instance_at(e, &generic_fns, &job.subst, Some(&job), true) {
                        queue.push_back(inner);
                    }
                });
            }
        }
    }

    /// A call to a program generic, once `outer` (the caller's own
    /// substitution, if it is a generic being re-checked) is applied. With
    /// `linear_only`, only one that has a linear type argument.
    fn instance_at<'d>(
        &self,
        e: &Expr,
        generic_fns: &GenericBodies<'d>,
        outer: &HashMap<String, Type>,
        from: Option<&InstanceJob>,
        linear_only: bool,
    ) -> Option<InstanceJob<'d>> {
        if !matches!(e.kind, ExprKind::Call { .. } | ExprKind::MethodCall { .. }) {
            return None;
        }
        let mut subst: HashMap<String, Type> = HashMap::new();
        let (func, owner) = match self.program.call_targets.get(&e.id)? {
            rask_check::Callee::Free(sym) => {
                let name = self.program.symbols.get(*sym)?.name.clone();
                generic_fns.get(&(None, name))?.clone()
            }
            rask_check::Callee::Method { recv, method, .. } => {
                // The receiver's type arguments bind the header's parameters:
                // `extend Holder<T>` called on a `Holder<Conn>` has `T = Conn`.
                let recv = rask_check::substitute_type(recv, outer);
                let (base, args) = match &recv {
                    Type::Generic { base, args } => (*base, args.clone()),
                    Type::Named(id) => (*id, Vec::new()),
                    _ => return None,
                };
                let ty_name = self.program.types.type_name(base);
                let (func, owner) =
                    generic_fns.get(&(Some(ty_name.to_string()), method.clone()))?.clone();
                if let Some(header) = &owner {
                    for (p, a) in header.args().iter().zip(&args) {
                        if let (Some(p), rask_types::GenericArg::Type(t)) = (p.bare_name(), a) {
                            subst.insert(p.to_string(), (**t).clone());
                        }
                    }
                }
                (func, owner)
            }
        };
        if let Some(bindings) = self.program.call_type_args.get(&e.id) {
            for b in bindings {
                subst.insert(b.param.clone(), rask_check::substitute_type(&b.ty, outer));
            }
        }
        if linear_only && !subst.values().any(|t| self.program.types.is_linear_value(t)) {
            return None;
        }
        let label = match owner.as_ref().and_then(TypeExpr::name) {
            Some(ty) => format!("{}.{}", ty, func.name),
            None => func.name.clone(),
        };
        let (call_span, chain) = match from {
            Some(job) => {
                let mut chain = job.chain.clone();
                chain.push(label);
                (job.call_span, chain)
            }
            None => (e.span, vec![label]),
        };
        Some(InstanceJob { func, owner, subst, call_span, chain })
    }

    /// What re-checking `func` at `subst` finds that checking it generically
    /// didn't.
    fn instance_errors(
        &self,
        func: &FnDecl,
        owner: Option<&TypeExpr>,
        subst: &HashMap<String, Type>,
    ) -> Vec<OwnershipError> {
        let mut node_types = HashMap::new();
        for stmt in &func.body {
            rask_ast::visit::walk_stmt(stmt, &mut |e| {
                if let Some(t) = self.program.node_types.get(&e.id) {
                    let concrete = rask_check::substitute_type(t, subst);
                    if concrete != *t {
                        node_types.insert(e.id, concrete);
                    }
                }
            });
        }
        let inst = Instance { subst: subst.clone(), node_types };
        let generic = self.walk_alone(func, owner, None);
        let concrete = self.walk_alone(func, owner, Some(&inst));
        concrete
            .into_iter()
            .filter(|c| {
                !generic
                    .iter()
                    .any(|g| g.span == c.span && g.kind.to_string() == c.kind.to_string())
            })
            .collect()
    }

    /// One function body, walked by a checker of its own that shares this
    /// one's signatures.
    fn walk_alone<'b>(
        &self,
        func: &FnDecl,
        owner: Option<&TypeExpr>,
        inst: Option<&'b Instance>,
    ) -> Vec<OwnershipError>
    where
        'a: 'b,
    {
        let mut c: OwnershipChecker<'b> = OwnershipChecker::new(self.program);
        c.instance = inst;
        c.self_ty = owner.and_then(|o| c.declared_type_from_name(o));
        c.fn_take_params = self.fn_take_params.clone();
        c.fn_deleting_params = self.fn_deleting_params.clone();
        c.method_deleting = self.method_deleting.clone();
        c.module_consts = self.module_consts.clone();
        c.escaping_closures = self.escaping_closures.clone();
        c.check_fn(func, &[]);
        c.errors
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
        self.link_writes.clear();
        self.type_params_in_scope.clear();
        self.bindings.clear();
        self.binding_types.clear();
        self.binding_decl_blocks.clear();
        self.borrow_bindings.clear();
        self.borrows.clear();
        self.resource_bindings.clear();
        // Keyed by name, so a `c` in one function would otherwise hand the next
        // function's `c` its line: E0881 in one body cited another body's `let`
        // as where the resource was acquired.
        self.resource_acquired_at.clear();
        self.owned_bindings.clear();
        self.ensure_registered.clear();
        self.ensure_spans.clear();
        self.ensure_at = None;
        self.ensure_watch.clear();
        self.watch_recorded.clear();
        self.fields_consumed.clear();
        self.active_with_bindings.clear();
        self.active_for_mutates.clear();
        self.scope_limited_closures.clear();
        self.closure_scope_limits.clear();
        self.closure_points_at.clear();
        self.limited_points_at.clear();
        // Keyed by name too, so an `f` in one body would otherwise answer for
        // the next body's `f`.
        self.closure_literals.clear();
        self.borrowed_handles.clear();
        self.named_fn_values.clear();
        self.fn_name_bindings.clear();
        self.mutable_captures.clear();
        self.param_types.clear();
        self.identified_links.clear();
        self.coarse_resources.clear();
        self.resource_field_debts.clear();
        self.borrowed_params.clear();
        self.parts.clear();
        self.field_views.clear();
        self.shadowed_views.clear();
        self.taken_fields.clear();
        self.store_target = None;
        self.borrowed_loop_items.clear();
        self.borrowed_with.clear();
        self.lent_locals.clear();
        self.loop_exits.clear();
        self.loop_continues.clear();
        self.refills.clear();
        self.mutate_params.clear();
        self.exit_reported.clear();
        self.deleting_params.clear();
        self.link_rack_root.clear();
        self.container_link_rack.clear();
        self.writable_racks.clear();
        self.link_params.clear();
        self.writable_links.clear();
        self.take_link_params.clear();
        self.link_delete_spans.clear();
        self.link_revoked.clear();
        self.ptr_sources.clear();
        self.ptr_lenders.clear();
        self.ptr_deaths.clear();
        self.taken_params.clear();
        self.rack_iterations.clear();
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

        self.current_params = fn_decl.params.iter().map(|p| p.name.clone()).collect();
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
            if is_written_link(&param.ty) {
                self.link_params.insert(param.name.clone());
                if param.is_mutate || param.is_deleting {
                    self.writable_links.insert(param.name.clone());
                }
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
        for param in &fn_decl.params {
            if (param.is_mutate || param.is_deleting) && self.name_holds_rack(&param.name) {
                self.writable_racks.insert(param.name.clone());
            }
        }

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
            if is_written_link(&param.ty) && !param.is_take && !param.is_mutate && !param.is_deleting {
                self.mark_view(&param.name, ViewOrigin { param: param.name.clone(), of_closure: false });
            }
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
                    self.resource_acquired_at
                        .insert(param.name.clone(), param.name_span);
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
                let borrow = ActiveBorrow::new(
                    param.name.clone(),
                    BorrowMode::Shared,
                    BorrowScope::Persistent { block_id: 0 },
                    Span::new(0, 0),
                );
                self.borrows.push(borrow);
            }
        }

        // Check function body
        self.check_block(&fn_decl.body);
        if self.instance.is_none() {
            self.check_parallel_calls(&fn_decl.body);
        }

        // Check for unconsumed resources at function exit. The closing brace, not
        // the last statement — "goes out of scope here" pointing at whatever
        // happened to be written last reads as an accusation of that line.
        let exit_span = if fn_decl.span.end > fn_decl.span.start {
            Span::new(fn_decl.span.end.saturating_sub(1), fn_decl.span.end)
        } else {
            fn_decl.body.last().map(|s| s.span).unwrap_or(Span::new(0, 0))
        };
        self.check_resource_consumption(exit_span);
        self.check_mutate_params_refilled(exit_span);
    }

    /// A body with no parameters: reset, walk, then the scope-exit check.
    fn check_body(&mut self, body: &[Stmt]) {
        self.reset_body_state();
        self.current_params.clear();
        self.current_param_spans.clear();
        self.check_block(body);
        if self.instance.is_none() {
            self.check_parallel_calls(body);
        }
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
        if self.instance.is_none() {
            self.check_borrowing_tasks(stmts);
        }
    }

    /// conc.async/S5: a task that borrows this frame runs beside the code up
    /// to its join, so the two are held to what two blocks that may run at
    /// once are: no place one writes is touched by the other.
    fn check_borrowing_tasks(&mut self, stmts: &[Stmt]) {
        for w in borrowed_tasks::windows(stmts) {
            if !self.borrowing_spawns.contains(&w.spawn.id) {
                continue;
            }
            let sides = [w.body.clone(), borrowed_tasks::beside(&w, parallel_calls::SYNTHETIC)];
            self.check_parallel_sides(&sides);
        }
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
        let last_mention = Self::last_mentions(stmts);
        for (take, _) in field_reuse::refill_pairs(self, stmts) {
            self.refill_takes.insert(take);
        }

        for (index, stmt) in stmts.iter().enumerate() {
            self.check_mutable_capture_access(stmt);
            let owed_before = self.resource_bindings.len();
            let pending_before = self.commit_state();
            let errors_before = self.errors.len();
            let watch_before = self.watch_snapshot();
            self.check_stmt(stmt);
            if let Some(at) = Self::moving_operand(stmt) {
                self.watch_record(watch_before, at);
            }
            // Where each obligation started, for a diagnostic about a later
            // statement to point back at. One place rather than at each of the
            // ten registration sites, and it reads the same: whatever statement
            // put the name on the list is where the resource came from.
            if self.resource_bindings.len() != owed_before {
                let fresh: Vec<String> = self
                    .resource_bindings
                    .iter()
                    .filter(|n| !self.resource_acquired_at.contains_key(*n))
                    .cloned()
                    .collect();
                for name in fresh {
                    self.resource_acquired_at.insert(name, stmt.span);
                }
            }
            self.check_commit_window(&pending_before, errors_before, stmt);
            // After the walk, not before: the closure's own body is where the
            // write lives, and checking it against its own record would report
            // every mutable capture as a conflict with itself.
            self.register_mutable_capture(stmt, index, block_id, &last_mention);
            self.current_stmt += 1;

            // Release instant borrows at statement end
            self.release_instant_borrows(self.current_stmt - 1);
        }
        self.mutable_captures.retain(|c| c.block != block_id);

        // Release persistent borrows at block end
        self.release_persistent_borrows(block_id);

        // Resources this block introduced go out of scope here.
        self.check_block_resources(
            &resources_on_entry,
            stmts.last().map(|s| s.span).unwrap_or(Span::new(0, 0)),
        );
        // So do the `ensure`s it scheduled.
        self.check_watch_definite(watch_on_entry, stmts.last().map(|s| s.span).unwrap_or(Span::new(0, 0)));
        self.ensure_watch.truncate(watch_on_entry);

        // SL2: Check if any scope-limited closures would escape this block.
        // A closure escapes if its borrow_block is inside the block being exited
        // but its binding_block is outside (binding outlives the borrow).
        let block_inner = block_id + 1;
        let escaping: Vec<String> = self.scope_limited_closures.iter()
            .filter(|(_, &(borrow_block, binding_block))| {
                // Borrow was created in this block or deeper, but binding is in outer scope
                borrow_block >= block_inner && binding_block < block_inner
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in &escaping {
            if matches!(self.bindings.get(name), Some(BindingState::Owned)) {
                // Where the closure that points at a local was put in `name`,
                // when that is the limit; the block's end otherwise.
                let at = self.limited_points_at.get(name).cloned();
                self.errors.push(OwnershipError {
                    span: at
                        .as_ref()
                        .map(|(_, sp)| *sp)
                        .unwrap_or_else(|| stmts.last().map(|s| s.span).unwrap_or(Span::new(0, 0))),
                    kind: OwnershipErrorKind::ScopeLimitedClosureEscapes {
                        name: name.clone(),
                        points_at: at.map(|(t, _)| t),
                    },
                });
            }
            self.scope_limited_closures.remove(name);
        }

        // Clean up scope-limited closures whose bindings were in this block
        // (they naturally die with the block — no escape).
        let dying: Vec<String> = self.scope_limited_closures.iter()
            .filter(|(_, &(_, binding_block))| binding_block >= block_inner)
            .map(|(name, _)| name.clone())
            .collect();
        for name in dying {
            self.scope_limited_closures.remove(&name);
        }

        // A view lasts until its block ends (S1); an outer one a `let` here
        // hid is back.
        self.field_views.retain(|_, v| v.block < block_inner);
        let (back, kept): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.shadowed_views).into_iter().partition(|(d, _, _)| *d >= block_inner);
        self.shadowed_views = kept;
        for (_, name, view) in back {
            self.field_views.insert(name, view);
        }

        // PT3: what this block declared is freed here, so a pointer into it
        // held outside is dead.
        self.kill_pointers_at_block_exit(block_inner, stmts.last().map(|s| s.span).unwrap_or(Span::new(0, 0)));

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
        let saved_errors = self.errors.len();
        let saved_reported = self.exit_reported.clone();
        self.loop_entry_resources.push(self.resource_bindings.clone());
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
            self.errors.truncate(saved_errors);
            self.exit_reported = saved_reported;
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
        self.loop_entry_resources.pop();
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
    fn check_element_binding(&mut self, name: &str, init: &Expr, is_mut: bool) {
        if let ExprKind::Field { .. } = &init.kind {
            self.check_mutable_field_view(name, init, is_mut);
            return;
        }
        if !is_mut {
            return;
        }
        let Some(lent) = self.lent_value_where(init, &Self::element_not_copy) else {
            return;
        };
        self.errors.push(OwnershipError {
            kind: OwnershipErrorKind::MutableElementView {
                binding: name.to_string(),
                elem_ty: lent.payload_ty,
                call: lent.call,
            },
            span: init.span,
        });
    }

    /// An element a collection lends that isn't Copy, so a binding of it is a
    /// view rather than a copy. Nothing asks again per instantiation here, so
    /// an unbounded `T` is the move G1a says it is.
    fn element_not_copy(&self, ty: &Type) -> bool {
        self.copy_verdict_params_move(ty) == CopyVerdict::Move
    }

    /// S5: `mut x = value.field` on a field that isn't Copy.
    ///
    /// A field read is a view that lives until the block ends (S1), and a
    /// read-only view is fine — the source stays readable beside it. Binding one
    /// as `mut` asks for something else: S5 says a mutable borrow excludes all
    /// other access to the source, and a plain binding has no way to say for how
    /// long. So the two names stay live together and a write through either is a
    /// write through both — `escaped.push(1)` puts an element in `h.data`.
    /// `with` is the form that scopes the exclusion; `.clone()` is the form that
    /// asks for a separate value.
    fn check_mutable_field_view(&mut self, name: &str, init: &Expr, is_mut: bool) {
        if !is_mut {
            return;
        }
        let Some(view) = self.non_copy_field_view(init) else {
            return;
        };
        self.errors.push(OwnershipError {
            kind: OwnershipErrorKind::MutableFieldView {
                binding: name.to_string(),
                path: view.shown,
                field_ty: view.field_ty,
            },
            span: init.span,
        });
    }

    // ─── Where a value may go ────────────────────────────────────────────

    /// Is `expr` allowed to go to `into`? Asked at every place a value gets a
    /// new holder: a return, a store, a struct, tuple, variant or `Heap`
    /// being built, a `take` argument. Returns whether it reported, in which
    /// case the caller has nothing to move.
    ///
    /// Two kinds of value are restricted, and an aggregate treats them
    /// differently. A value that may not get a second owner — a view of a
    /// field, an element a lookup lent, a borrowed parameter — is caught where
    /// it first gets one, and building a tuple or struct around it is such a
    /// place, so its parts are asked there. A value that may not outlive a
    /// scope — a link into a rack this body declared — has no owner to get,
    /// so an aggregate carries it along and the question is asked again where
    /// the aggregate goes.
    ///
    /// Each of these used to be checked by its own walk, and each walk
    /// followed a different subset of shapes: the link check looked inside
    /// tuples but not branches, the lookup check inside branches but not
    /// tuples, and only at a return (#1662).
    fn check_flow(&mut self, expr: &Expr, into: Sink, span: Span) -> bool {
        let owned = self.check_flow_second_owner(expr, &into);
        let scoped = self.check_flow_outlives(expr, &into, span);
        owned || scoped
    }

    /// The second-owner half of `check_flow`, on its own for a closure's
    /// result: a closure returns to its caller in the same frame, so nothing
    /// it hands back outlives a rack that frame declared.
    fn check_flow_second_owner(&mut self, expr: &Expr, into: &Sink) -> bool {
        let mut values = Vec::new();
        self.values_reaching(expr, false, &mut values);
        let mut hit = false;
        for value in values {
            // An element a lookup lent is also a part of whatever holds it,
            // often a borrowed parameter. The lookup's message names the
            // call; one complaint per value.
            if self.check_lent_escape(value, into) {
                hit = true;
                continue;
            }
            hit |= match into {
                Sink::Return if self.check_held_part_returned(value) => true,
                Sink::Return if self.check_const_returned(value) => true,
                Sink::Return => {
                    let field = self.check_borrowed_field_escape(value);
                    let capture = self.check_borrowed_capture_escape(value);
                    field || capture
                }
                _ => self.check_view_owned(value, into.clone()),
            };
        }
        hit
    }

    // ─── Closures that point at their frame ────────────────────────────────

    /// SL2: a closure that points at its frame, going somewhere that outlives
    /// it: out of the function, or into a field or an index. A plain name
    /// takes the limit over instead (`inherit_frame_limit`), and so does a
    /// tuple, struct or variant built around one: the limit rides along to
    /// whatever name the aggregate is bound to, and is asked again where that
    /// goes. A `take` argument has its own rule, which knows the parameter's
    /// mode (`check_closure_arg_escape`).
    ///
    /// A closure returned through an `if` or inside a tuple used to compile:
    /// only a bare name or the returned expression itself was asked (#1662).
    fn check_frame_bound_closure(&mut self, expr: &Expr, into: &Sink) -> bool {
        match into {
            Sink::Return => {}
            Sink::Place { place, root } if place != root => {}
            _ => return false,
        }
        let Some((_, name, points_at)) = self.frame_limit_and_target(expr) else { return false };
        // Reported here, so the block exit doesn't report it again.
        self.scope_limited_closures.remove(&name);
        self.errors.push(OwnershipError {
            kind: OwnershipErrorKind::ScopeLimitedClosureEscapes { name, points_at },
            span: expr.span,
        });
        true
    }

    /// The innermost block a closure in `expr` points into, and a name for the
    /// message: a tracked name, a closure built right here, or a part read out
    /// of a tracked name (`pair.0`, `h.callback`) whose type can hold one.
    /// Looks through branches and through the aggregates built here.
    fn frame_limit_of(&self, expr: &Expr) -> Option<(u32, String)> {
        self.frame_limit_and_target(expr).map(|(limit, name, _)| (limit, name))
    }

    /// `frame_limit_of`, plus the local the limiting closure points at when
    /// that is what limits it (`closure_points_at`).
    fn frame_limit_and_target(&self, expr: &Expr) -> Option<(u32, String, Option<String>)> {
        let mut values = Vec::new();
        self.values_reaching(expr, true, &mut values);
        let mut found: Option<(u32, String, Option<String>)> = None;
        for value in values {
            let hit = match &value.kind {
                ExprKind::Ident(name) => self
                    .scope_limited_closures
                    .get(name)
                    .map(|&(limit, _)| (limit, name.clone(), self.limited_points_at.get(name).map(|(t, _)| t.clone()))),
                _ => None,
            }
            .or_else(|| {
                self.closure_scope_limits.get(&value.id).map(|&limit| {
                    (limit, "<closure>".to_string(), self.closure_points_at.get(&value.id).cloned())
                })
            })
            .or_else(|| {
                let root = Self::projection_root(value)?;
                let &(limit, _) = self.scope_limited_closures.get(root)?;
                let ty = self.node_ty(&value.id)?;
                let shown = Self::render_place(value).unwrap_or_else(|| root.to_string());
                self.type_holds_callable(ty, &mut Vec::new())
                    .then(|| (limit, shown, self.limited_points_at.get(root).map(|(t, _)| t.clone())))
            });
            if let Some(hit) = hit {
                found = Some(match found {
                    Some(f) if f.0 >= hit.0 => f,
                    _ => hit,
                });
            }
        }
        found
    }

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

    /// Can a value of this type hold a closure: is it one, or does it hold one
    /// in a tuple element, an option, a container, or a struct or enum field?
    fn type_holds_callable(&self, ty: &Type, seen: &mut Vec<rask_types::TypeId>) -> bool {
        self.type_holds(ty, &|t| self.type_is_callable(t), seen)
    }

    /// Is `ty` a `leaf`, or does it hold one anywhere a value can sit: a tuple
    /// element, an option, a container, a struct or enum field?
    ///
    /// A `Link<T>` holds nothing: the node sits in its rack, and the link is a
    /// pointer that copies (mem.racks/RK2). Walking into `T` made returning a
    /// `Map<string, Link<Pkg>>` lookup read as handing out the node's vectors.
    fn type_holds(
        &self,
        ty: &Type,
        leaf: &dyn Fn(&Type) -> bool,
        seen: &mut Vec<rask_types::TypeId>,
    ) -> bool {
        if leaf(ty) {
            return true;
        }
        if self.is_link_type(ty) {
            return false;
        }
        let def = |id: rask_types::TypeId, seen: &mut Vec<rask_types::TypeId>| -> bool {
            if seen.contains(&id) {
                return false;
            }
            seen.push(id);
            match self.program.types.get(id) {
                Some(rask_types::TypeDef::Struct { fields, .. }) => {
                    fields.iter().any(|(_, t)| self.type_holds(t, leaf, seen))
                }
                Some(rask_types::TypeDef::Enum { variants, .. }) => variants
                    .iter()
                    .any(|(_, payload)| payload.iter().any(|t| self.type_holds(t, leaf, seen))),
                _ => false,
            }
        };
        match ty {
            Type::Tuple(elems) | Type::Union(elems) => {
                elems.iter().any(|t| self.type_holds(t, leaf, seen))
            }
            Type::Array { elem, .. } => self.type_holds(elem, leaf, seen),
            Type::Result { ok, err } => {
                self.type_holds(ok, leaf, seen) || self.type_holds(err, leaf, seen)
            }
            Type::Named(id) => def(*id, seen),
            Type::Generic { base, args } => {
                args.iter().any(|a| matches!(a, rask_types::GenericArg::Type(t) if self.type_holds(t, leaf, seen)))
                    || def(*base, seen)
            }
            Type::UnresolvedGeneric { args, .. } => args
                .iter()
                .any(|a| matches!(a, rask_types::GenericArg::Type(t) if self.type_holds(t, leaf, seen))),
            _ => ty.as_option().is_some_and(|inner| self.type_holds(inner, leaf, seen)),
        }
    }

    /// A name bound from `from` takes over the frame limit of any closure
    /// `from` holds, if the name's type can hold one. `binding_block` is where
    /// the name was declared, which is what the block-exit check compares the
    /// limit against.
    fn inherit_frame_limit(&mut self, names: &[String], from: &Expr, binding_block: u32) {
        // PT1: and the pointers it holds, by the same route.
        self.inherit_pointer_sources(names, from);
        let Some((limit, _, target)) = self.frame_limit_and_target(from) else { return };
        for name in names {
            let holds = self
                .binding_types
                .get(name)
                .cloned()
                .is_some_and(|ty| self.type_holds_callable(&ty, &mut Vec::new()));
            if holds {
                self.scope_limited_closures.insert(name.clone(), (limit, binding_block));
                match &target {
                    Some(t) => self.limited_points_at.insert(name.clone(), (t.clone(), from.span)),
                    None => self.limited_points_at.remove(name),
                };
            }
        }
    }

    /// The outlives half of `check_flow`. Only a return and a store can take
    /// a value past the scope it was made in.
    fn check_flow_outlives(&mut self, expr: &Expr, into: &Sink, span: Span) -> bool {
        let via = match into {
            Sink::Return => LinkEscape::Return,
            Sink::Place { root, .. } => LinkEscape::Assignment { target: root.clone() },
            _ => return false,
        };
        let mut hit = self.check_frame_bound_closure(expr, into);
        hit |= self.check_pointer_escape(expr, into);
        let mut values = Vec::new();
        self.values_reaching(expr, true, &mut values);
        // Two arms returning the same name are one escape, not two.
        let mut seen: Vec<&str> = Vec::new();
        for value in values {
            if let ExprKind::Ident(name) = &value.kind {
                if seen.contains(&name.as_str()) {
                    continue;
                }
                seen.push(name);
            }
            hit |= self.check_link_escape(value, via.clone(), span);
        }
        hit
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

    /// The values `expr` hands over: itself, or what each branch of an `if`
    /// or `match` and a block's tail produces. With `through_parts`, also the
    /// parts of a tuple, array, struct or variant built right here, which go
    /// wherever the aggregate goes.
    fn values_reaching<'e>(&self, expr: &'e Expr, through_parts: bool, out: &mut Vec<&'e Expr>) {
        match &expr.kind {
            ExprKind::If { then_branch, else_branch, .. } => {
                self.values_reaching(then_branch, through_parts, out);
                if let Some(e) = else_branch {
                    self.values_reaching(e, through_parts, out);
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                for arm in arms {
                    self.values_reaching(&arm.body, through_parts, out);
                    // `y => y ?? fallback` hands on the scrutinee itself.
                    if let PatternKind::Ident(name) = &arm.pattern.kind {
                        if Self::yields_name(&arm.body, name) {
                            self.values_reaching(scrutinee, through_parts, out);
                        }
                    }
                }
            }
            ExprKind::Block(stmts) | ExprKind::Unsafe { body: stmts } => {
                if let Some(tail) = Self::stmts_tail(stmts) {
                    // A name the block declared is its own value, whatever
                    // the same name means outside: `{ let ORG = Pt(..) ORG }`
                    // hands out a fresh value, not the const. The checks on
                    // these values ask about outer names, so it is left out.
                    let start = out.len();
                    self.values_reaching(tail, through_parts, out);
                    let declared = |name: &String| {
                        stmts.iter().any(|st| match &st.kind {
                            StmtKind::Let { name: n, .. } | StmtKind::Mut { name: n, .. } => n == name,
                            _ => false,
                        })
                    };
                    let mut i = start;
                    while i < out.len() {
                        match &out[i].kind {
                            ExprKind::Ident(name) if declared(name) => {
                                out.remove(i);
                            }
                            _ => i += 1,
                        }
                    }
                }
            }
            ExprKind::Tuple(elems) | ExprKind::Array(elems) if through_parts => {
                for e in elems {
                    self.values_reaching(e, through_parts, out);
                }
            }
            ExprKind::StructLit { fields, spread, .. } if through_parts => {
                for f in fields {
                    self.values_reaching(&f.value, through_parts, out);
                }
                if let Some(sp) = spread {
                    self.values_reaching(sp, through_parts, out);
                }
            }
            ExprKind::MethodCall { object, method, args, .. }
                if through_parts && self.names_a_variant(object, method) =>
            {
                for a in args {
                    self.values_reaching(&a.expr, through_parts, out);
                }
            }
            _ => out.push(expr),
        }
    }

    /// S1/S3 wherever a value gets an owner: a field read, or a name bound to
    /// one, handed to an aggregate, a `Heap`, a `take` parameter or a place.
    /// Returns whether it reported, in which case the caller has nothing to
    /// move.
    ///
    /// Only the assignment was checked at first (#1283). `Bag { items:
    /// src.items }` and `let tmp = src.items` followed by `out.items = tmp`
    /// still compiled, and native freed the caller's Vec (#1459).
    fn check_view_owned(&mut self, expr: &Expr, into: Sink) -> bool {
        let Some(view) = self.field_view(expr) else {
            return false;
        };
        self.errors.push(OwnershipError {
            kind: OwnershipErrorKind::FieldViewStored {
                into,
                path: view.path,
                root: view.root,
                field_ty: view.field_ty,
                bound: view.bound,
            },
            span: expr.span,
        });
        true
    }

    /// The field this expression views, if it is a non-Copy field read or a
    /// name bound to one.
    ///
    /// A read of the place being assigned is not a view: the assignment
    /// replaces it, so what was read moves into the new value (`field_reuse`
    /// tells lowering not to release it).
    fn field_view(&self, expr: &Expr) -> Option<FieldView> {
        if let ExprKind::Ident(name) = &expr.kind {
            return self.field_views.get(name).filter(|v| !v.lent).cloned();
        }
        let view = self.non_copy_field_view(expr)?;
        if let Some((t_root, t_fields)) = &self.store_target {
            if *t_root == view.root && view.steps.starts_with(t_fields) {
                return None;
            }
        }
        Some(FieldView {
            path: view.shown,
            steps: view.steps,
            root: view.root,
            field_ty: view.field_ty,
            bound: None,
            block: self.current_block,
            root_sym: self.root_symbol(expr),
            decl: None,
            lent: false,
        })
    }

    /// `value.field` when it reads a field whose value a second owner would
    /// share: not Copy, and not linear. The path and the field's type name.
    ///
    /// The place may go through the elements of a `Vec` or `Map`
    /// (`s.boxes[0].names`): what is read is still a field of something the
    /// container owns, and replacing that field, or dropping the element,
    /// frees it.
    fn non_copy_field_view(&self, expr: &Expr) -> Option<ViewPlace> {
        if !matches!(expr.kind, ExprKind::Field { .. }) {
            return None;
        }
        let (root, steps) = self.element_place(expr)?;
        if !self.names_a_value(&root) {
            return None;
        }
        let ty = self.node_ty(&expr.id)?.clone();
        if self.copy_verdict(&ty) != CopyVerdict::Move {
            return None;
        }
        // A linear field isn't viewed, it's moved out: the obligation goes with
        // it, and the move rules decide whether the root was ours to take from.
        // A link is a pointer the rack keeps honest, so it copies.
        if self.type_is_resource(&ty) || self.is_link_type(&ty) {
            return None;
        }
        Some(ViewPlace {
            shown: replaces::render_steps(&root, &steps),
            field_ty: self.resource_type_display(&ty),
            root,
            steps,
        })
    }

    /// A place as its root binding and the steps below it, through fields and
    /// through the elements of a `Vec` or `Map` (`replaces::ELEM`). The
    /// elements of a fixed-size array are its own storage and take no step.
    fn element_place(&self, expr: &Expr) -> Option<(String, Vec<String>)> {
        self.place_of(expr, true)
    }

    /// Writing over `place` frees what it held, so a view still in scope of
    /// it, of a field inside it or of the value around it would read freed
    /// storage (mem.borrowing/S1, S5): E0958 at the write.
    ///
    /// A read the refill pairs with is a move, never a view, so
    /// consume-and-replace stays legal.
    fn check_views_at_write(&mut self, place: &Expr, under: &[String], at: Span) {
        let Some((mut root, mut fields)) = self.place_of(place, true) else {
            return;
        };
        let mut sym = self.root_symbol(place);
        // A `for mutate` item is an element of the collection it walks, so
        // writing its field writes that field of every element.
        if let Some(fm) = self.active_for_mutates.iter().rev().find(|f| f.mutate && f.binding_names.contains(&root)) {
            let mut through = fm.fields.clone();
            through.push(replaces::ELEM.to_string());
            through.extend(fields);
            fields = through;
            root = fm.root.clone();
            sym = None;
        } else if let Some(w) = self.active_with_bindings.iter().rev().find(|w| w.binding == root) {
            // So is a `with rows[i] as w` binding: `w.tags = …` writes over
            // the field of the element a view outside the block may read.
            let mut through = w.fields.clone();
            through.push(replaces::ELEM.to_string());
            through.extend(fields);
            fields = through;
            root = w.root.clone();
            sym = None;
        }
        fields.extend(under.iter().cloned());
        let hits = |name: &str, view: &FieldView| {
            if view.root != root || name == root || !Self::same_root(view.root_sym, sym) {
                return false;
            }
            // A write that goes through an element reaches nothing in a view
            // of the container itself: the vector keeps its buffer and the
            // view sees the new element.
            if let Some(k) = fields.iter().position(|f| f == replaces::ELEM) {
                if view.steps.len() <= k {
                    return false;
                }
            }
            let n = view.steps.len().min(fields.len());
            view.steps[..n] == fields[..n]
        };
        // A view an inner `let` hid by name still reads the field.
        let mut ended: Vec<(String, FieldView)> = Vec::new();
        let names: Vec<String> =
            self.field_views.iter().filter(|(n, v)| hits(n, v)).map(|(n, _)| n.clone()).collect();
        for name in names {
            if let Some(view) = self.field_views.remove(&name) {
                ended.push((name, view));
            }
        }
        let mut kept = Vec::new();
        for (depth, name, view) in std::mem::take(&mut self.shadowed_views) {
            if hits(&name, &view) {
                ended.push((name, view));
            } else {
                kept.push((depth, name, view));
            }
        }
        self.shadowed_views = kept;
        for (name, view) in ended {
            self.errors.push(OwnershipError {
                kind: OwnershipErrorKind::ViewOutlivedReplace {
                    name,
                    path: view.path,
                    viewed_at: view.bound.map(|(_, s)| s).unwrap_or(at),
                    element: view.lent,
                },
                span: at,
            });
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

    /// A read of a place that overlaps a field a paired read moved out and
    /// the refill hasn't put back: the field itself, something inside it, or
    /// the whole value around it. Natively the slot is empty there.
    fn check_taken_read(&mut self, expr: &Expr) {
        if self.taken_fields.is_empty() || self.taken_judged.contains(&expr.id) {
            return;
        }
        self.check_taken_path(expr, &[]);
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
        let operands: Vec<rask_ast::NodeId> = match &call.kind {
            ExprKind::MethodCall { object, args, .. } => std::iter::once(object.as_ref())
                .chain(args.iter().map(|a| &a.expr))
                .map(|e| e.id)
                .collect(),
            ExprKind::Call { args, .. } => args.iter().map(|a| a.expr.id).collect(),
            _ => Vec::new(),
        };
        self.taken_judged.extend(operands);
        for (place, under) in self.call_reads(call) {
            self.check_taken_path(place, &under);
        }
    }

    fn check_taken_path(&mut self, expr: &Expr, under: &[String]) {
        let (Some(root), fields) = Self::extract_root_and_fields(expr) else {
            return;
        };
        let mut fields = fields.unwrap_or_default();
        fields.extend(under.iter().cloned());
        let sym = self.root_symbol(expr);
        let hit = self.taken_fields.iter().find(|(r, f, _, _, s)| {
            let n = f.len().min(fields.len());
            *r == root && Self::same_root(*s, sym) && f[..n] == fields[..n]
        });
        if let Some((r, f, name, at, _)) = hit.cloned() {
            self.errors.push(OwnershipError {
                kind: OwnershipErrorKind::TakenFieldRead {
                    path: format!("{}.{}", r, f.join(".")),
                    name,
                    taken_at: at,
                },
                span: expr.span,
            });
        }
    }

    /// A call writing through what it's given: each path under a `mutate`
    /// argument or a `mutate self` receiver the callee may replace
    /// (`replaces`). `self.set_reg(…)` writes registers, so it leaves a view of
    /// `self.code` alone.
    fn check_views_at_writing_call(&mut self, call: &Expr) {
        if self.field_views.is_empty() && self.shadowed_views.is_empty() {
            return;
        }
        for (place, path) in self.call_writes(call) {
            self.check_views_at_write(place, &path, call.span);
        }
    }

    /// A pattern matched against a place binds views of what is in it: `job`
    /// in `match self.state { Running(job) => … }` is the payload inside
    /// `self.state`, not a copy, and lasts as long as the arm does. Writing
    /// over `self.state` in the arm frees the payload under it, so each
    /// non-Copy binding is recorded like `let job = self.state` would be
    /// (mem.borrowing/S1, E0958).
    ///
    /// Only a place that stays where it is: a field chain, or a `mutate`
    /// parameter. A local scrutinee is moved into the arms and its bindings
    /// own what they got; a `Heap` payload belongs to the holder and is
    /// tracked as a part. Returns what each name was bound to before, for
    /// `end_pattern_views`.
    fn record_pattern_views(
        &mut self,
        pattern: &Pattern,
        scrutinee: &Expr,
        last: ViewsLast,
    ) -> Vec<(String, Option<FieldView>)> {
        let (Some(root), fields) = Self::extract_root_and_fields(scrutinee) else {
            return Vec::new();
        };
        let fields = fields.unwrap_or_default();
        let held_in_place = if fields.is_empty() {
            self.borrowed_params.get(&root).is_some_and(|&(_, is_mutate)| is_mutate)
        } else {
            self.names_a_value(&root)
        };
        if !held_in_place {
            return Vec::new();
        }
        let path = replaces::render_steps(&root, &fields);
        let root_sym = self.root_symbol(scrutinee);
        let mut names = Vec::new();
        self.collect_pattern_binding_names(pattern, &mut names);
        let mut prior = Vec::new();
        for name in names {
            let Some(ty) = self.binding_types.get(&name).cloned() else { continue };
            if self.copy_verdict(&ty) != CopyVerdict::Move
                || self.type_is_resource(&ty)
                || self.is_link_type(&ty)
                || self.pattern_payload_is_borrowed(&ty)
            {
                continue;
            }
            let outer = self.field_views.remove(&name);
            if let Some(outer) = &outer {
                // Still reads its field while the arm, or the rest of an inner
                // block, hides it by name.
                match last {
                    ViewsLast::Arm => self.shadowed_views.push((self.current_block + 1, name.clone(), outer.clone())),
                    ViewsLast::Block if outer.block < self.current_block => {
                        self.shadowed_views.push((self.current_block, name.clone(), outer.clone()))
                    }
                    ViewsLast::Block => {}
                }
            }
            self.field_views.insert(
                name.clone(),
                FieldView {
                    path: path.clone(),
                    steps: fields.clone(),
                    root: root.clone(),
                    field_ty: self.resource_type_display(&ty),
                    bound: Some((name.clone(), pattern.span)),
                    block: self.current_block,
                    root_sym,
                    decl: self.decl_id(&name),
                    lent: false,
                },
            );
            prior.push((name, outer));
        }
        prior
    }

    /// The arm is over: its bindings stop viewing, and a view of the same name
    /// from outside is back.
    fn end_pattern_views(&mut self, prior: Vec<(String, Option<FieldView>)>) {
        for (name, outer) in prior {
            self.field_views.remove(&name);
            if let Some(outer) = outer {
                self.shadowed_views.retain(|(_, n, v)| !(n == &name && v.path == outer.path && v.bound == outer.bound));
                self.field_views.insert(name, outer);
            }
        }
    }

    /// `let tmp = src.items`: remember that `tmp` is a view, or forget that a
    /// rebound name was one. `let t2 = tmp` is the same view again.
    fn record_field_view(&mut self, name: &str, init: &Expr) {
        // A `let` in an inner block hides an outer view of the same name until
        // the block ends.
        if let Some(outer) = self.field_views.remove(name) {
            if outer.block < self.current_block {
                self.shadowed_views.push((self.current_block, name.to_string(), outer));
            }
        }
        // Moved out until the refill puts a value back: owned, not a view.
        if self.refill_takes.contains(&init.id) {
            if let (Some(root), Some(fields)) = Self::extract_root_and_fields(init) {
                let sym = self.root_symbol(init);
                self.taken_fields.push((root, fields, name.to_string(), init.span, sym));
            }
            return;
        }
        let view = match &init.kind {
            ExprKind::Ident(src) => self.field_views.get(src).cloned().map(|v| FieldView {
                bound: Some((name.to_string(), init.span)),
                block: self.current_block,
                decl: self.decl_id(name),
                ..v
            }),
            _ => self.non_copy_field_view(init).map(|view| FieldView {
                path: view.shown,
                steps: view.steps,
                root: view.root,
                field_ty: view.field_ty,
                bound: Some((name.to_string(), init.span)),
                block: self.current_block,
                root_sym: self.root_symbol(init),
                decl: self.decl_id(name),
                lent: false,
            }),
        };
        let view = view.or_else(|| self.lent_view(name, init, self.current_block));
        if let Some(v) = view {
            self.field_views.insert(name.to_string(), v);
        }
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
                // `mut` is what makes a rack's nodes writable here.
                self.writable_racks.insert(name.clone());
                self.check_expr(init);
                self.check_element_binding(name, init, true);
                // let: Copy types are copied (source stays valid),
                // non-Copy types are moved (source invalidated)
                self.handle_assignment(init, stmt.span, true);
                self.bindings.insert(name.clone(), BindingState::Owned);
                self.borrowed_captures.remove(name);
                let copied_view = self.view_of(init);
                self.declare(name.clone(), self.current_block, false);
                if let Some(origin) = copied_view {
                    self.mark_view(name, origin);
                }
                self.record_lent_binding(name, init);
                self.record_field_view(name, init);
                if let Some(t) = self.node_ty(&init.id).cloned() {
                    self.record_link_provenance(name, &t, init);
                }
                // What the name holds is its declared type, not the initializer's:
                // `let so: string? = mk()` binds a `string?` (24 bytes, moves) to
                // a call that returns a `string` (Copy).
                if let Some(t) = self.node_ty(&stmt.id).or_else(|| self.node_ty(&init.id)).cloned() {
                    self.binding_types.insert(name.clone(), t);
                }
                // SL1: the name takes over the limit of any closure `init` holds.
                self.inherit_frame_limit(std::slice::from_ref(name), init, self.current_block);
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
                let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
                self.inherit_frame_limit(&names, init, self.current_block);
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
                let copied_view = self.view_of(init);
                self.declare(name.clone(), self.current_block, false);
                if let Some(origin) = copied_view {
                    self.mark_view(name, origin);
                }
                self.record_lent_binding(name, init);
                self.record_field_view(name, init);
                // What the name holds is its declared type, not the initializer's
                // (see the `mut` arm).
                if let Some(bound) = self.node_ty(&stmt.id).or_else(|| self.node_ty(&init.id)).cloned() {
                    self.binding_types.insert(name.clone(), bound);
                }
                if let Some(t) = self.node_ty(&init.id).cloned() {
                    self.record_link_provenance(name, &t, init);
                    // SL1: Only a projection (field/index) borrow creates a borrow view.
                    // Whole-variable moves create owned bindings; closures can capture freely.
                    let (_, projection) = Self::extract_root_and_fields(init);
                    if !self.is_copy(&t) && projection.is_some() {
                        self.borrow_bindings.insert(name.clone(), self.current_block);
                    }
                }
                // SL1: the name takes over the limit of any closure `init` holds.
                self.inherit_frame_limit(std::slice::from_ref(name), init, self.current_block);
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
                    self.inherit_frame_limit(&bound, init, self.current_block);
                    self.record_pattern_views(pattern, init, ViewsLast::Block);
                    return;
                };
                if let ExprKind::Ident(source) = &init.kind {
                    let mode = if *is_mut {
                        BorrowMode::Exclusive
                    } else {
                        BorrowMode::Shared
                    };
                    for (field_name, _) in fields {
                        self.create_borrow_with_projection(
                            source.clone(),
                            mode,
                            stmt.span,
                            Some(vec![field_name.clone()]),
                        );
                    }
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
                self.inherit_frame_limit(&names, init, self.current_block);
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
                let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
                self.inherit_frame_limit(&names, init, self.current_block);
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
                if !matches!(expr.kind, ExprKind::Ident(_)) && self.expr_is_resource_type(expr) {
                    let type_name = self.node_ty(&expr.id)
                        .map(|ty| self.resource_type_display(ty))
                        .unwrap_or_else(|| "?".to_string());
                    self.errors.push(OwnershipError {
                        kind: OwnershipErrorKind::ResourceDiscardedAsStatement { type_name },
                        span: expr.span,
                    });
                }
            }
            StmtKind::Assign { target, value, .. } => {
                let (t_root, t_fields) = Self::extract_root_and_fields(target);
                self.store_target = t_root.map(|r| (r, t_fields.unwrap_or_default()));
                self.check_expr(value);
                self.store_target = None;
                // Only a `mut` name can be assigned, so `keep = rows[0]` is
                // `mut keep = rows[0]` with the declaration further up.
                if let ExprKind::Ident(name) = &target.kind {
                    // `p = o` with `o` a view: `p` may hold a view from here,
                    // and in a loop before here too.
                    if let Some(origin) = self.view_of(value) {
                        self.mark_view(name, origin);
                    }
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
                self.check_part_owner_kept(target, "replace", stmt.span, taken_over.as_ref().map(|(at, _)| *at));
                // The old value went with the walk, and the box `n` read with
                // it: `n` reads nothing from here on.
                if let Some((at, part)) = taken_over {
                    self.parts.end(&part, at);
                    self.mark_moved(part, stmt.span);
                }
                // W2/LP14: replacing what a `with` or `for mutate` holds a
                // place in frees the buffer that place is in.
                if let Some(place) = self.replaced_place(stmt) {
                    self.report_held_source_change(place, "replace", None, stmt.span);
                }
                // PT4: `*p = v` where `p` points into a held place.
                if let Some(ptr) = Self::written_pointer(target) {
                    self.check_pointer_write(ptr, stmt.span);
                }
                // PT3: storing over something with storage of its own frees
                // what it held, under any pointer into it.
                if let (Some(root), Some(ty)) = (Self::assign_root(target), self.node_ty(&target.id)) {
                    if !Self::has_no_storage(ty) || self.replaces_owned_block(target) {
                        self.kill_pointers_into(&root, PointerLoss::Replaced, stmt.span, None);
                    }
                }
                // The refill a paired read was waiting for: the slot is full
                // again. After the value, which may not read it.
                if let (Some(root), Some(fields)) = Self::extract_root_and_fields(target) {
                    self.taken_fields.retain(|(r, f, ..)| !(*r == root && *f == fields));
                }
                self.check_views_at_write(target, &[], stmt.span);
                if let ExprKind::Ident(name) = &target.kind {
                    self.record_lent_binding(name, value);
                    // What it holds now is whatever the assignment put there;
                    // a view stored this way is reported below.
                    self.field_views.remove(name);
                    // A lent element lasts as long as the name does.
                    let block = self.binding_decl_blocks.get(name).map_or(self.current_block, |d| d.block);
                    if let Some(view) = self.lent_view(name, value, block) {
                        self.field_views.insert(name.clone(), view);
                    }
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
                if let ExprKind::Ident(name) = &target.kind {
                    let linear = self.resource_bindings.contains(name) || self.owned_bindings.contains(name);
                    if linear && matches!(self.bindings.get(name), Some(BindingState::Owned)) {
                        self.errors.push(OwnershipError {
                            kind: OwnershipErrorKind::LinearOverwritten {
                                consume: self.consume_calls(name),
                                name: name.clone(),
                            },
                            span: stmt.span,
                        });
                    }
                }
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
                if !reinit_target {
                    self.check_node_write(target, stmt.span);
                }
                let mut second_owner = false;
                if let Some(root) = Self::extract_root_and_fields(target).0 {
                    let place = Self::render_place(target).unwrap_or_else(|| format!("{root}[…]"));
                    let into = Sink::Place { place, root };
                    // S1/S5: `out.items = src.items` would store a view of
                    // `src.items` in a place that owns what it holds. This
                    // used to be caught by accident, as an exclusive borrow
                    // of `src` colliding with another; an owned local didn't
                    // collide, and native freed one vector twice (#1283).
                    second_owner = self.check_flow_second_owner(value, &into);
                    self.check_flow_outlives(value, &into, stmt.span);
                }
                let link_into_field = !reinit_target
                    && self
                        .node_ty(&value.id)
                        .cloned()
                        .is_some_and(|ty| self.is_link_type(&ty));
                // A lent value given away is reported above, at the value.
                if !link_into_field && !second_owner && !lent_given {
                    self.handle_assignment(value, stmt.span, true);
                }
                if reinit_target {
                    if let ExprKind::Ident(target_name) = &target.kind {
                        // Rebinding replaces what the name holds, links included:
                        // `v = Vec.new()` after a `v.push(n)` points at nothing.
                        match self.link_bearing_root(value) {
                            Some(rack) => {
                                self.container_link_rack.insert(target_name.clone(), rack);
                            }
                            None => {
                                self.container_link_rack.remove(target_name);
                            }
                        }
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
                            self.resource_acquired_at.insert(target_name.clone(), stmt.span);
                            *self.refills.entry(target_name.clone()).or_default() += 1;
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
                    let decl_block = self.binding_decl_blocks
                        .get(target_name).map(|d| d.block)
                        .unwrap_or(self.current_block);
                    self.inherit_frame_limit(std::slice::from_ref(target_name), value, decl_block);
                } else if let Some(root) = Self::assign_root(target) {
                    // PT1: a pointer stored into part of a value: the value
                    // now points where it does.
                    self.add_pointer_sources(&root, value);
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
                    self.check_flow(expr, Sink::Return, stmt.span);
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
                    self.inherit_frame_limit(&bound, expr, self.current_block);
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
                // RC5: the loop owns what `take_all` handed back, and an early
                // exit drops the rest. Elements that must be consumed are
                // drained with `while v.pop()? as x`, which leaves the rest in
                // `v`.
                if self.is_take_all(iter)
                    && self
                        .node_ty(&iter.id)
                        .is_some_and(|t| self.program.types.is_linear_value(t))
                {
                    self.errors.push(OwnershipError {
                        kind: OwnershipErrorKind::DrainLoopOverLinear,
                        span: iter.span,
                    });
                }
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
                if let Some(elem) = iterates_rack {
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
                        if let Some(root) = self.link_root_of_expr(iter) {
                            self.link_rack_root.insert(name.clone(), root);
                        }
                    }
                    self.rack_iterations.push((elem, binding_names.clone()));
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
                if let Some((collection_name, root, fields)) = held {
                    self.active_for_mutates.push(ForMutateInfo {
                        collection_name,
                        root,
                        fields,
                        binding_names: binding_names.clone(),
                        span: stmt.span,
                        mutate: *mutate,
                    });
                }
                let saved_items = self.borrowed_loop_items.clone();
                let saved_parts = self.parts.clone();
                for name in &binding_names {
                    self.parts.remove(name);
                }
                let lender = if *mutate || (self.keeps_own_items && Self::rooted_at_self(iter)) {
                    None
                } else {
                    self.loop_lender(iter)
                };
                // PT1: a pointer into an item points into the collection.
                let lends = *mutate || lender.is_some();
                self.record_loop_item(&binding_names, iter, lends);
                for name in &binding_names {
                    match &lender {
                        Some(from) => {
                            let root = match &iter.kind {
                                ExprKind::Ident(n) => Some(n.clone()),
                                _ => Self::projection_root(iter).map(str::to_string),
                            };
                            let item = LoopItem {
                                span: stmt.span,
                                from: from.0.clone(),
                                by_sequence: from.1,
                                root,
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
                if self.rack_iteration_elem(iter).is_some() {
                    self.rack_iterations.pop();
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
                self.check_loop_exit_obligations(stmt.span);
                self.record_loop_exit(label.as_ref());
            }
            StmtKind::Continue(label) => {
                self.check_loop_exit_obligations(stmt.span);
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
            StmtKind::Discard { name, name_span } => {
                // A binding already gone can't be discarded again (D1).
                match self.bindings.get(name) {
                    Some(BindingState::Discarded { at }) => {
                        self.errors.push(OwnershipError {
                            kind: OwnershipErrorKind::UseAfterDiscard { name: name.clone(), discarded_at: *at },
                            span: *name_span,
                        });
                    }
                    Some(BindingState::Moved { at }) => {
                        let reason = self.move_reason_for_at(name, *at);
                        self.errors.push(OwnershipError {
                            kind: OwnershipErrorKind::UseAfterMove { name: name.clone(), moved_at: *at, reason },
                            span: *name_span,
                        });
                    }
                    Some(BindingState::MaybeMoved { at }) => {
                        let reason = self.move_reason_for_at(name, *at);
                        self.errors.push(OwnershipError {
                            kind: OwnershipErrorKind::UseAfterMaybeMove { name: name.clone(), moved_at: *at, reason },
                            span: *name_span,
                        });
                    }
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
            ExprKind::Ident(name) if !self.field_path_checked && self.taken_fields.iter().any(|(r, ..)| r == name) => {
                self.check_taken_read(expr);
                self.field_path_checked = true;
                self.check_expr(expr);
                self.field_path_checked = false;
            }
            ExprKind::Ident(name) => {
                // Check if this identifier is used after move
                if let Some(state) = self.bindings.get(name) {
                    // PT3: a pointer whose pointee went is reported as that,
                    // unless this reads a part of the value that holds none.
                    if let BindingState::PointerDead { at } = state {
                        if !self.pointer_free_read {
                            if let Some(kind) = self.pointer_death(name, *at) {
                                self.errors.push(OwnershipError { kind, span: expr.span });
                            }
                        }
                        return;
                    }
                    if Self::is_available(state) && !self.pointer_free_read {
                        self.check_pointer_use(name, expr.span);
                    }
                    let Some(state) = self.bindings.get(name) else { return };
                    match state {
                        BindingState::Moved { at } => {
                            // The binding's own reason first: an `Owned` box reads
                            // as its payload type, so going by the node's type
                            // blamed the copy threshold and suggested `.clone()`
                            // on something that had just been freed (#819).
                            let reason = if self.owned_bindings.contains(name) {
                                MoveReason::Owned
                            } else {
                                self.node_ty(&expr.id)
                                    .map(|ty| self.move_reason_at(name, ty, *at))
                                    .unwrap_or_else(|| self.move_reason_for_at(name, *at))
                            };
                            self.errors.push(OwnershipError {
                                kind: OwnershipErrorKind::UseAfterMove {
                                    name: name.clone(),
                                    moved_at: *at,
                                    reason,
                                },
                                span: expr.span,
                            });
                        }
                        BindingState::MaybeMoved { at } => {
                            // The binding's own reason first: an `Owned` box reads
                            // as its payload type, so going by the node's type
                            // blamed the copy threshold and suggested `.clone()`
                            // on something that had just been freed (#819).
                            let reason = if self.owned_bindings.contains(name) {
                                MoveReason::Owned
                            } else {
                                self.node_ty(&expr.id)
                                    .map(|ty| self.move_reason_at(name, ty, *at))
                                    .unwrap_or_else(|| self.move_reason_for_at(name, *at))
                            };
                            self.errors.push(OwnershipError {
                                kind: OwnershipErrorKind::UseAfterMaybeMove {
                                    name: name.clone(),
                                    moved_at: *at,
                                    reason,
                                },
                                span: expr.span,
                            });
                        }
                        BindingState::Discarded { at } => {
                            self.errors.push(OwnershipError {
                                kind: OwnershipErrorKind::UseAfterDiscard {
                                    name: name.clone(),
                                    discarded_at: *at,
                                },
                                span: expr.span,
                            });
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
                self.check_views_at_writing_call(expr);
                self.check_view_lent_for_writing(expr);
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
                let rack_args = self.rack_arg_roots(args);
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
                    self.check_closure_arg_escape(expr.id, &arg.expr, known_mode);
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
                        if let ExprKind::Ident(name) = &arg.expr.kind {
                            if let Some(fm) = self.active_for_mutates.iter().find(|fm| fm.mutate && fm.binding_names.contains(name)) {
                                self.errors.push(OwnershipError {
                                    kind: OwnershipErrorKind::ForMutateTakeItem {
                                        item: name.clone(),
                                        collection: fm.collection_name.clone(),
                                        loop_span: fm.span,
                                    },
                                    span: arg.expr.span,
                                });
                            }
                        }
                        self.require_deleting_for_derived_consume(&arg.expr, &rack_args, expr.span);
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
                        let callee = callee_name.clone().unwrap_or_else(|| "this call".to_string());
                        if (callee == "drop" && self.is_builtin_call(func))
                            || !self.check_flow(&arg.expr, Sink::TakeArg { callee }, arg.expr.span)
                        {
                            self.consume_arg_or_commit(&arg.expr, callee_name.as_deref());
                        }
                    }
                }
                for rack_arg in &deleting_args {
                    self.forward_to_deleting_param(rack_arg, expr.span);
                }
                // W2/LP14: an argument handed to a parameter the callee resizes.
                self.check_held_sources(expr);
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
                self.check_views_at_writing_call(expr);
                self.check_view_lent_for_writing(expr);
                self.check_terminal_keeps_owned_items(expr, object, method);
                if method == "zip" && args.len() == 1 {
                    self.check_zip_items_copy(expr);
                }
                self.note_link_into_container(object, method, args);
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
                    let known_mode = method_takes
                        .as_ref()
                        .and_then(|t| t.get(i))
                        .map(|m| matches!(m, ParamMode::Take));
                    self.check_closure_arg_escape(expr.id, &arg.expr, known_mode);
                    if is_take_param {
                        // LP16: reject passing for-mutate binding to take parameter
                        if let ExprKind::Ident(name) = &arg.expr.kind {
                            if let Some(fm) = self.active_for_mutates.iter().find(|fm| fm.mutate && fm.binding_names.contains(name)) {
                                self.errors.push(OwnershipError {
                                    kind: OwnershipErrorKind::ForMutateTakeItem {
                                        item: name.clone(),
                                        collection: fm.collection_name.clone(),
                                        loop_span: fm.span,
                                    },
                                    span: arg.expr.span,
                                });
                            }
                        }
                        if method != "delete" {
                            self.require_deleting_for_derived_consume(&arg.expr, &rack_args, expr.span);
                        }
                        let callee = match Self::render_place(object) {
                            Some(o) => format!("{}.{}", o, method),
                            None => method.clone(),
                        };
                        if !self.check_flow(&arg.expr, Sink::TakeArg { callee }, arg.expr.span) {
                            self.consume_arg_or_commit(&arg.expr, Some(method.as_str()));
                        }
                    }
                }
                // A clone is a value of its own: it carries what the receiver
                // carries but doesn't borrow the receiver, same as a take.
                let lends_receiver = method != "clone" && !self.is_take_self_method(object, method);
                self.check_receiver_limit(expr.id, object, lends_receiver);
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
                    if named {
                        self.kill_derived_links_into_rack(object, expr.span);
                    } else {
                        self.kill_links_into_rack(object, expr.span);
                    }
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
                            // The unnamed kill above counted it among the
                            // possibly-deleted; it's the one that certainly was.
                            self.link_revoked.remove(&(name.clone(), expr.span));
                            self.link_delete_spans.insert(a.expr.span);
                        }
                    }
                    self.link_delete_spans.insert(expr.span);
                    if !named {
                        self.require_deleting(object, "`delete` here", expr.span);
                    }
                    let victim = if named {
                        args.first().and_then(|a| a.expr.name()).map(str::to_string)
                    } else {
                        None
                    };
                    self.check_held_node_deleted(object, victim.as_deref(), expr.span);
                }
                // `rack.clear()` deletes every node at once, and `rack.apply(ops)`
                // the ones `ops` recorded. Neither names a link, so a local link
                // into that rack has to die here the same way it would at an
                // explicit `delete`; otherwise the checkless read the whole
                // model rests on reads freed memory.
                if self.unnamed_rack_delete(expr, object, method) {
                    self.kill_links_into_rack(object, expr.span);
                    // A clear is a delete, so the names it kills must report as
                    // freed rather than as moved.
                    self.link_delete_spans.insert(expr.span);
                    self.require_deleting(object, "`clear` here", expr.span);
                    self.check_held_node_deleted(object, None, expr.span);
                }
                for rack_arg in &method_deleting_args {
                    self.forward_to_deleting_param(rack_arg, expr.span);
                }
                // RK20: a function a `Staged` buffer keeps until it applies
                // may not hold a link of its own. The buffer's links are
                // checked at the apply; one in a closure environment isn't.
                if self.receiver_type_name(object).as_deref() == Some("Staged") {
                    for a in args {
                        // Written in place or bound to a name first.
                        let literal_id = match &a.expr.kind {
                            ExprKind::Closure { .. } => Some(a.expr.id),
                            ExprKind::Ident(name) => self.closure_literals.get(name).map(|l| l.id),
                            _ => None,
                        };
                        if literal_id.is_some_and(|id| self.task_bound_closures.contains(&id)) {
                            self.errors.push(OwnershipError {
                                kind: OwnershipErrorKind::StagedFnHoldsLink,
                                span: a.expr.span,
                            });
                        }
                    }
                }
                // W2/LP14: a size change to what a `with` or `for mutate`
                // holds a place in, through the receiver or an argument.
                self.check_held_sources(expr);
                // PT1: a pointer handed to a method that keeps it
                // (`ptrs.push(p)`): the receiver now points where it does.
                if self.is_mutate_self_method(object, method)
                    && self.node_ty(&object.id).is_some_and(|t| self.type_holds_pointer(t))
                {
                    if let Some(root) = Self::assign_root(object) {
                        for a in args {
                            self.add_pointer_sources(&root, &a.expr);
                        }
                    }
                }
                // PT4: `p.write(v)` where `p` points into a held place.
                if matches!(self.node_ty(&object.id), Some(Type::RawPtr(_)))
                    && rask_stdlib::ptr_methods::lookup(method)
                        .is_some_and(|m| matches!(m.sig, rask_stdlib::PtrSig::Write))
                {
                    self.check_pointer_write(object, expr.span);
                }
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
                            if let Some(root) = root.as_ref() {
                                if let Some(&(declared_at, is_mutate)) = self.borrowed_params.get(root) {
                                    let copy = self.node_ty(&object.id).is_some_and(|t| self.is_copy(t));
                                    if !copy {
                                        self.errors.push(OwnershipError {
                                            kind: OwnershipErrorKind::ConsumeBorrowedParam {
                                                name: Self::render_place(object).unwrap_or_else(|| root.clone()),
                                                declared_at,
                                                is_mutate,
                                                sink: Some(method.clone()),
                                                of_closure: self.closure_params.contains(root),
                                            },
                                            span: expr.span,
                                        });
                                    }
                                }
                            }
                            if let (Some(root), Some(path)) = (root, path) {
                                self.pay_field_debt(&root, &path);
                            }
                        }
                        // `obj.get(k)!.as_array()`: the lookup lends the value
                        // and the container keeps it. A `take self` method
                        // given it is its second owner (#1429).
                        _ => self.check_lent_value_taken(object, method),
                    }
                }
            }
            ExprKind::Field { object, field: _ } | ExprKind::OptionalField { object, field: _ } => {
                let outer_checked = self.field_path_checked;
                if !outer_checked {
                    self.check_taken_read(expr);
                }
                self.field_path_checked = true;
                // PT3: a part with no pointer in it reads fine after the
                // value's pointer died. Only along a chain of field reads.
                let outer = self.pointer_free_read;
                let chain = matches!(
                    object.kind,
                    ExprKind::Ident(_) | ExprKind::Field { .. } | ExprKind::OptionalField { .. }
                );
                let free = self.node_ty(&expr.id).is_some_and(|t| !self.type_holds_pointer(t));
                self.pointer_free_read = chain && (outer || free);
                self.check_expr(object);
                self.pointer_free_read = outer;
                self.field_path_checked = outer_checked;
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
                // mem.value/VS11: every slot gets a copy of the one value, so
                // the value has to be Copy. A `Vec` repeated three times was
                // one buffer with three owners, freed three times (#2050). A
                // generic body is judged once with its unbounded parameters
                // moving; its instances add nothing.
                if self.instance.is_none() {
                    if let Some(ty) = self.node_ty(&value.id).cloned() {
                        if self.copy_verdict_params_move(&ty) == CopyVerdict::Move {
                            self.errors.push(OwnershipError {
                                kind: OwnershipErrorKind::RepeatNotCopy {
                                    ty: self.program.types.resolve_type_names(&ty).to_string(),
                                    reason: self.move_reason(&ty),
                                },
                                span: value.span,
                            });
                        }
                    }
                }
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
                self.check_spawn_lost_writes(body);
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
                for (_, closure) in named {
                    self.check_spawn_lost_writes(&closure);
                }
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
                if self.instance.is_none() {
                    self.closure_captures.insert(expr.id, captures.clone());
                }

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

                // CB6: C calls a function pointer with only its own arguments,
                // so there's nowhere for captures to come from.
                if self.instance.is_none() && self.program.c_fn_pointers.contains(&expr.id) {
                    if let Some(first) = captures.first() {
                        self.errors.push(OwnershipError {
                            kind: OwnershipErrorKind::CCallbackCaptures { captured: first.clone() },
                            span: expr.span,
                        });
                    }
                }

                // T2/SH7: what this closure takes with it, asked whether it may
                // reach another task. A generic body re-walked for one
                // instantiation sees the same captures; once is enough.
                if self.instance.is_none() {
                    self.check_task_crossing(expr.id, body, &captures, is_task);
                }
                // CM2: a carried capture moves into the environment, which then
                // owns it. A view (`let src = p.run`) is still its owner's, so
                // carrying one is the second owner S1 forbids; it has to be
                // cloned first, the way a struct field built from it does.
                if carries {
                    for name in &captures {
                        let read = Expr { id: expr.id, span: expr.span, kind: ExprKind::Ident(name.clone()) };
                        self.check_flow_second_owner(&read, &Sink::Closure);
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
                if is_task && !borrows_frame && self.instance.is_none() {
                    for name in &captures {
                        let first = Self::first_use(body, name);
                        if self.capture_is_copy(name, first) {
                            continue;
                        }
                        if let Some(lender) = self.lender_of(name) {
                            let at = first.map_or(expr.span, |e| e.span);
                            // `x: T` is Copy for some `T` and not others, so
                            // each call that fixes `T` decides.
                            let generic = first.and_then(|e| self.program.node_types.get(&e.id)).filter(|t| {
                                t.mentions_type_param(&|n| self.type_params_in_scope.iter().any(|p| p == n))
                            });
                            if let (Some(ty), Some(func)) = (generic, self.current_fn) {
                                self.generic_task_borrows.push(GenericTaskBorrow {
                                    func,
                                    name: name.clone(),
                                    lender,
                                    ty: ty.clone(),
                                    at,
                                });
                                continue;
                            }
                            self.errors.push(OwnershipError {
                                kind: OwnershipErrorKind::TaskCapturesBorrow { name: name.clone(), lender },
                                span: at,
                            });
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
                if carries && !is_task {
                    for name in &captures {
                        if resource_captures.contains(name) || self.outlives_this_call(name) {
                            continue;
                        }
                        let Some(at) = Self::first_use(body, name) else { continue };
                        let generic = self.program.node_types.get(&at.id).is_some_and(|t| {
                            t.mentions_type_param(&|n| self.type_params_in_scope.iter().any(|p| p == n))
                        });
                        if generic != self.instance.is_some() {
                            continue;
                        }
                        let Some(ty) = self.node_ty(&at.id).cloned() else { continue };
                        if !rask_check::implements_interface(&self.program.types, &ty, "Cloneable") {
                            self.errors.push(OwnershipError {
                                kind: OwnershipErrorKind::CarriesUncloneable {
                                    captured: name.clone(),
                                    ty: self.program.types.resolve_type_names(&ty).to_string(),
                                },
                                span: expr.span,
                            });
                        }
                    }
                }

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
                } else {
                    // A closure that stays in its frame points at its captures
                    // (mem.closures: the slot holds the variable's address), so
                    // it can't outlive the shortest-lived of them (MC3). A Copy
                    // value is no exception: the closure holds its address, not
                    // a copy, and a closure kept in an outer variable past the
                    // block of a `let k` it read pointed at a dead slot (#2014).
                    // A parameter outlives the whole body, so it sets no limit,
                    // which is what keeps `v.iter().filter(|x| x >= budget)` fine.
                    let mut scope_limit: Option<u32> = None;
                    for name in &captures {
                        if resource_captures.contains(name) || !self.bindings.contains_key(name) {
                            continue;
                        }
                        let Some(block) = self.body_local_block(name) else { continue };
                        if scope_limit.map_or(true, |l| block > l) {
                            scope_limit = Some(block);
                            self.closure_points_at.insert(expr.id, name.clone());
                        }
                    }
                    // Tighten further if any capture is itself scope-limited (borrow binding
                    // or persistent borrow): the closure inherits the inner constraint.
                    // Copy captures are skipped — a shared param like `budget: f64` is
                    // modeled as a persistent borrow, but it's copied into the closure,
                    // so it never dangles and must not scope-limit the closure.
                    for name in &captures {
                        if resource_captures.contains(name) { continue; }
                        if self.outlives_this_call(name) { continue; }
                        if self.capture_is_copy(name, Self::first_use(body, name)) { continue; }
                        if let Some(&block_id) = self.borrow_bindings.get(name) {
                            scope_limit = Some(match scope_limit {
                                None => block_id,
                                Some(existing) => existing.max(block_id),
                            });
                        }
                        for borrow in &self.borrows {
                            if borrow.source == *name {
                                if let BorrowScope::Persistent { block_id } = borrow.scope {
                                    scope_limit = Some(match scope_limit {
                                        None => block_id,
                                        Some(existing) => existing.max(block_id),
                                    });
                                }
                            }
                        }
                    }
                    // Shared borrow for non-resource captures (F4: with field projections)
                    for name in &captures {
                        if !resource_captures.contains(name) {
                            if self.bindings.contains_key(name) {
                                let projection = capture_projections.get(name).cloned().flatten();
                                let mut borrow = ActiveBorrow::new(
                                    name.clone(),
                                    BorrowMode::Shared,
                                    BorrowScope::Persistent { block_id: self.current_block },
                                    expr.span,
                                );
                                if let Some(fields) = projection {
                                    borrow = borrow.with_projection(fields);
                                }
                                self.borrows.push(borrow);
                            }
                        }
                    }
                    // SL1: record this closure's scope limit against its own
                    // node, so whoever binds, assigns, returns or passes *this
                    // expression* reads it and nothing else can.
                    if let Some(limit) = scope_limit {
                        self.closure_scope_limits.insert(expr.id, limit);
                    }
                }

                // Check closure body with isolated state
                let saved_bindings = self.bindings.clone();
                let saved_borrows = self.borrows.clone();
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
                    if !p.is_mutate && !p.is_take {
                        self.mark_view(&p.name, ViewOrigin { param: p.name.clone(), of_closure: true });
                    }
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
                            self.resource_acquired_at.insert(p.name.clone(), p.name_span);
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
                        self.resource_acquired_at.insert(name.clone(), expr.span);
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
                let errors_before_body = self.errors.len();
                self.check_expr(body);
                self.yield_params = saved_yields;
                // PM2 for the closure's own `mutate` parameters: the caller's
                // slot is still there when the call returns. `|mutate v| { keep
                // = v }` handed `keep` the caller's vector and left the caller
                // a hole, where a named function is refused (E0836).
                {
                    let in_scope_mutate = self.mutate_params.clone();
                    self.mutate_params.retain(|n, _| params.iter().any(|p| p.is_mutate && p.name == *n));
                    let end = Span::new(body.span.end.saturating_sub(1), body.span.end);
                    self.check_mutate_params_refilled(end);
                    self.mutate_params = in_scope_mutate;
                }
                for (name, ty) in stranded {
                    let consumed_in_body = self.errors[errors_before_body..].iter().any(|e| {
                        matches!(&e.kind, OwnershipErrorKind::ConsumeBorrowedCapture { name: n, .. } if *n == name)
                    });
                    if !consumed_in_body {
                        self.errors.push(OwnershipError {
                            kind: OwnershipErrorKind::LinearCaptureCarried { name, ty },
                            span: expr.span,
                        });
                    }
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
                    self.check_flow_second_owner(body, &Sink::Return);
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
                self.check_resource_consumption_in_closure(expr.span, is_task || borrows_frame);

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
                self.borrows = saved_borrows;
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
                self.inherit_frame_limit(&bound, scrutinee, self.current_block);
                // A resource the pattern binds lives in the then-branch only, as
                // an `if x? as c` binding does. Left registered past the branch,
                // `if m is Conn as c { return c }` reported `c` as leaked at the
                // function's last line.
                let pattern_bound: Vec<String> = self
                    .resource_bindings
                    .difference(&resources_before)
                    .cloned()
                    .collect();
                let pattern_views = self.record_pattern_views(pattern, scrutinee, ViewsLast::Arm);
                self.check_expr(then_branch);
                self.end_pattern_views(pattern_views);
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
                        self.inherit_frame_limit(&bound, scrutinee, self.current_block);
                    }
                    let arm_views = self.record_pattern_views(&arm.pattern, scrutinee, ViewsLast::Arm);
                    // `x => out.push(x)` hands on what the scrutinee lent.
                    let saved_lent = self.lent_locals.clone();
                    for name in arm.pattern.bound_names() {
                        self.lent_locals.remove(name);
                    }
                    if let PatternKind::Ident(name) = &arm.pattern.kind {
                        self.record_lent_binding(name, scrutinee);
                    }
                    if let Some(guard) = &arm.guard {
                        let before_guard = self.resource_bindings.clone();
                        self.check_expr(guard);
                        self.check_chain_resources(guard, &before_guard);
                    }
                    self.check_expr(&arm.body);
                    self.lent_locals = saved_lent;
                    self.end_pattern_views(arm_views);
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
                    self.check_views_at_write(inner, &[], expr.span);
                }
                if matches!(expr.kind, ExprKind::Try { .. }) {
                    self.check_try_leaks_a_resource(expr.span);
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
                    let lent = self.lent_payload(inner);
                    self.record_lent(name, lent.clone());
                    if let Some(view) = self.lent_view_of(name, inner, self.current_block + 1, || lent) {
                        self.field_views.insert(name.clone(), view);
                    }
                    if let Some(ty) = self.node_ty(&inner.id).cloned() {
                        let narrowed = ty.as_option().cloned().unwrap_or(ty);
                        // SL1: `o? as g` hands `g` any limit `o` carries.
                        if self.type_holds_callable(&narrowed, &mut Vec::new()) {
                            if let Some((limit, _)) = self.frame_limit_of(inner) {
                                self.scope_limited_closures
                                    .insert(name.clone(), (limit, self.current_block));
                            }
                        }
                        self.bindings.insert(name.clone(), BindingState::Owned);
                        if self.type_is_resource(&narrowed) && !self.parts.contains_key(name) {
                            self.resource_bindings.insert(name.clone());
                        } else {
                            self.resource_bindings.remove(name);
                        }
                        self.identified_links.remove(name);
                        if let Some(root) = self.link_root_of_expr(inner) {
                            self.link_rack_root.insert(name.clone(), root);
                        }
                        // `if n.child? as c` is how an edge is followed, so this
                        // is the main place write permission has to carry over.
                        if self.expr_root_is_writable_link(inner) {
                            self.writable_links.insert(name.clone());
                        } else {
                            self.writable_links.remove(name);
                        }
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
                    self.inherit_frame_limit(&bound, scrutinee, self.current_block);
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
                        if let Some((collection_name, root, fields)) = self.held_source(object) {
                            self.active_with_bindings.push(WithBindingInfo {
                                collection_name,
                                root,
                                fields,
                                span: binding.source.span,
                                binding: binding.name.clone(),
                            });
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
                    self.ptr_sources.remove(&b.name);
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

    /// Record whether a new link local names a node nothing else in this body
    /// knows about. Only a direct `rack.insert(...)` qualifies: a field read, an
    /// iteration binding or a call result may be a second name for a node some
    /// other local also names, and a delete of either invalidates both.
    fn record_link_provenance(&mut self, name: &str, ty: &rask_types::Type, init: &Expr) {
        // A container binding takes its links from whatever it is bound to, and
        // loses them when it's bound to something else. Recomputed rather than
        // accumulated, so `v = Vec.new()` after a `v.push(n)` starts clean.
        if !self.is_link_type(ty) {
            match self.link_bearing_root(init) {
                Some(rack) => {
                    self.container_link_rack.insert(name.to_string(), rack);
                }
                None => {
                    self.container_link_rack.remove(name);
                }
            }
            return;
        }
        self.container_link_rack.remove(name);
        let from_insert = matches!(
            &init.kind,
            ExprKind::MethodCall { object, method, .. }
                if method == "insert" && self.receiver_type_name(object).as_deref() == Some("Rack")
        );
        if from_insert {
            self.identified_links.insert(name.to_string());
        } else {
            self.identified_links.remove(name);
        }
        match self.link_root_of_expr(init) {
            Some(root) => {
                self.link_rack_root.insert(name.to_string(), root);
            }
            None => {
                self.link_rack_root.remove(name);
            }
        }
        // Following an edge off a writable link yields another writable link.
        if self.expr_root_is_writable_link(init) {
            self.writable_links.insert(name.to_string());
        } else {
            self.writable_links.remove(name);
        }
    }

    /// A link handed to a container keeps the container alive no longer than its
    /// rack. `v.push(n)`, `m.insert(k, n)`, `v[i] = n` — anything that puts a
    /// link somewhere the container outlives the statement.
    fn note_link_into_container(
        &mut self,
        object: &Expr,
        method: &str,
        args: &[rask_ast::expr::CallArg],
    ) {
        let Some(root) = Self::extract_root_and_fields(object).0 else { return };
        // `clear` throws the links away with everything else, so what's left
        // points at nothing and outlives nothing.
        if method == "clear" && args.is_empty() {
            self.container_link_rack.remove(&root);
            return;
        }
        for arg in args {
            if let Some(rack) = self.link_bearing_root(&arg.expr) {
                self.container_link_rack.insert(root.clone(), rack);
                return;
            }
        }
    }

    /// The rack behind a value that is, or contains, a link. Walks the literal
    /// forms the same way the escape check does, so `[n]` and `(n, 7)` count.
    fn link_bearing_root(&self, expr: &Expr) -> Option<String> {
        match &expr.kind {
            ExprKind::Tuple(elems) | ExprKind::Array(elems) => {
                elems.iter().find_map(|e| self.link_bearing_root(e))
            }
            ExprKind::StructLit { fields, spread, .. } => fields
                .iter()
                .find_map(|f| self.link_bearing_root(&f.value))
                .or_else(|| spread.as_ref().and_then(|sp| self.link_bearing_root(sp))),
            ExprKind::Ident(name) => self
                .container_link_rack
                .get(name)
                .cloned()
                .or_else(|| self.link_carrying_expr_root(expr)),
            _ => self.link_carrying_expr_root(expr),
        }
    }

    /// The rack behind an expression whose *own* type is a link.
    fn link_carrying_expr_root(&self, expr: &Expr) -> Option<String> {
        let ty = self.node_ty(&expr.id)?;
        if !self.is_link_type(ty) {
            return None;
        }
        self.link_root_of_expr(expr)
    }

    /// Whether this expression is reached from a link this body may write through.
    fn expr_root_is_writable_link(&self, expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::Ident(name) => self.writable_links.contains(name),
            ExprKind::Field { object, .. }
            | ExprKind::OptionalField { object, .. }
            | ExprKind::Index { object, .. }
            | ExprKind::MethodCall { object, .. } => self.expr_root_is_writable_link(object),
            ExprKind::IsPresent { expr: inner, .. } | ExprKind::Unwrap { expr: inner, .. } => {
                self.expr_root_is_writable_link(inner)
            }
            _ => false,
        }
    }

    /// A write through a link is permitted by the rack the node lives in.
    ///
    /// `n.value = 5` doesn't change `n` — it changes a node inside a rack, so
    /// the question is whether *that rack* is writable here. This is the rule
    /// `Handle` has always had (`scene.nodes[h].f = x` needs `mutate scene`); a
    /// link just spells the path differently. Asking the rack rather than the
    /// link is what makes a read-only view free: a function taking `s: Rack<T>`
    /// can read every node and write none, with nothing to propagate along edges
    /// and no way to launder a read-only link into a writable one.
    fn check_node_write(&mut self, target: &Expr, span: Span) {
        let Some(root) = Self::extract_root_and_fields(target).0 else { return };
        let is_link = self
            .binding_types
            .get(&root)
            .is_some_and(|ty| self.is_link_type(ty));
        if !is_link && !self.take_link_params.contains(&root) {
            let param_link = self
                .param_types
                .get(&root)
                .is_some_and(is_written_link);
            if !param_link {
                return;
            }
        }
        // A `mutate` link parameter is the callee's licence to write the node —
        // that's the whole point of passing links around instead of racks. The
        // caller proved it may at the call site; here the signature says it will.
        if self.mutate_params.contains_key(&root)
            || self.deleting_params.contains(&root)
            || self.writable_links.contains(&root)
        {
            return;
        }
        if self.view_write(&root, span) {
            return;
        }
        match self.link_root_of_expr(target) {
            // The rack has a name here, so the answer is about that name.
            Some(rack) => {
                if !self.writable_racks.contains(&rack) {
                    self.errors.push(OwnershipError {
                        kind: OwnershipErrorKind::NodeWriteNeedsWritableRack {
                            link: root,
                            rack: Some(rack),
                            of_closure: false,
                            lent_as: None,
                        },
                        span,
                    });
                }
            }
            // The rack isn't named here. A plain link parameter, a closure's
            // included, is a view whatever else is in scope (PM10): a writable
            // rack beside it doesn't make it a writer, or `poke(mutate self,
            // o: Link<Unit>)` could write `o`'s node with nobody having lent it
            // for writing. A link this body derived some other way belongs to
            // the one writable rack it could have come from, since an edge only
            // connects co-owned nodes; with none, nothing granted the write.
            None => {
                if self.writable_racks.is_empty() {
                    self.errors.push(OwnershipError {
                        kind: OwnershipErrorKind::NodeWriteNeedsWritableRack {
                            link: root,
                            rack: None,
                            of_closure: false,
                            lent_as: None,
                        },
                        span,
                    });
                }
            }
        }
    }

    /// Writing through link `root` here, by assignment or by lending it as
    /// `mutate`: report it if `root` holds a view, and say whether it did.
    ///
    /// Asked of the declaration, not the name: `if m.get(k)? as o` inside
    /// `f(o: Link<T>)` is a new `o`, and `let o = o` is the same view again.
    /// A write that passes is kept until the body ends, because a later
    /// `p = o` makes every write through `p` a write through the view, the
    /// ones above it included (a loop runs them after the assignment).
    fn view_write(&mut self, root: &str, span: Span) -> bool {
        let Some(decl) = self.decl_id(root) else { return false };
        match self.view_decls.get(&decl).cloned() {
            Some(origin) => {
                self.report_view_write(root.to_string(), origin, span);
                true
            }
            None => {
                self.link_writes.push((decl, root.to_string(), span));
                false
            }
        }
    }

    fn report_view_write(&mut self, link: String, origin: ViewOrigin, span: Span) {
        let lent_as = (origin.param != link).then_some(origin.param);
        self.errors.push(OwnershipError {
            kind: OwnershipErrorKind::NodeWriteNeedsWritableRack {
                link,
                rack: None,
                of_closure: origin.of_closure,
                lent_as,
            },
            span,
        });
    }

    /// A call that lends a view link for writing: `f(mutate p)`, or a
    /// `mutate self` method called on it. Same rule as `p.x = …` (PM10).
    fn check_view_lent_for_writing(&mut self, call: &Expr) {
        let mut lent: Vec<&Expr> = Vec::new();
        match &call.kind {
            ExprKind::Call { args, .. } => lent.extend(
                args.iter()
                    .filter(|a| matches!(a.mode, rask_ast::expr::ArgMode::Mutate | rask_ast::expr::ArgMode::Deleting))
                    .map(|a| &a.expr),
            ),
            ExprKind::MethodCall { object, method, args, .. } => {
                if self.is_mutate_self_method(object, method) {
                    lent.push(object);
                }
                lent.extend(
                    args.iter()
                        .filter(|a| matches!(a.mode, rask_ast::expr::ArgMode::Mutate | rask_ast::expr::ArgMode::Deleting))
                        .map(|a| &a.expr),
                );
            }
            _ => {}
        }
        for e in lent {
            let Some(root) = Self::extract_root_and_fields(e).0 else { continue };
            let is_link = self.binding_types.get(&root).is_some_and(|ty| self.is_link_type(ty));
            if !is_link {
                continue;
            }
            // The function's own view parameter, lent as is, is the checker's
            // E0321 already; reporting it here too said one mistake twice.
            let own_param = self.binding_decl_blocks.get(&root).is_some_and(|d| d.param)
                && self
                    .decl_id(&root)
                    .and_then(|d| self.view_decls.get(&d))
                    .is_some_and(|o| !o.of_closure);
            if !own_param {
                self.view_write(&root, e.span);
            }
        }
    }


    /// A link may not outlive the rack it points into.
    ///
    /// Nothing else catches this. The use-after-delete rule tracks deletes, and
    /// no delete happened — the rack just went out of scope and took its nodes
    /// with it. Block-scoped borrowing would have caught it, except a link is
    /// Copy and escapes freely, which is the point of a link. So the escape has
    /// to be checked directly: a link whose rack this body declared can't be
    /// returned, and can't be assigned into a name that outlives that rack.
    ///
    /// A link into a *parameter* rack is fine — the caller owns it, so it
    /// outlives the call. That's the case that has to keep working:
    /// `func first(mutate s: Rack<T>) -> Link<T>` is an ordinary accessor.
    ///
    /// A link inside an aggregate escapes just as well as a bare one —
    /// `return Holder(link: n)` is the same dangle with a wrapper on it — so
    /// `check_flow_outlives` hands this each part. Returns whether it reported.
    fn check_link_escape(&mut self, expr: &Expr, via: LinkEscape, span: Span) -> bool {
        // A container that had a link put into it escapes with the link inside
        // it. Asked first, because the container's own type isn't a link and the
        // walk below would stop at that (#941).
        let via_container = match &expr.kind {
            ExprKind::Ident(name) => self.container_link_rack.get(name).cloned(),
            _ => None,
        };
        let carried = via_container.is_some();
        let rack = match via_container {
            Some(rack) => rack,
            None => {
                let Some(ty) = self.node_ty(&expr.id) else { return false };
                if !self.is_link_type(ty) {
                    return false;
                }
                let Some(rack) = self.link_root_of_expr(expr) else { return false };
                rack
            }
        };
        // A parameter rack outlives this body, so nothing can escape it here.
        if self.param_types.contains_key(&rack) {
            return false;
        }
        let Some(rack_block) = self.binding_decl_blocks.get(&rack).map(|d| d.block) else { return false };
        let escapes = match &via {
            LinkEscape::Return => true,
            LinkEscape::Assignment { target } => self
                .binding_decl_blocks
                .get(target)
                .is_some_and(|d| rack_block > d.block),
        };
        if !escapes {
            return false;
        }
        let link = match &expr.kind {
            ExprKind::Ident(n) => n.clone(),
            _ => rack.clone(),
        };
        self.errors.push(OwnershipError {
            kind: OwnershipErrorKind::LinkOutlivesRack { link, rack, via, carried },
            span,
        });
        true
    }

    /// Which rack a link expression came out of, by root name. Follows the two
    /// ways a link is obtained — from a rack (`g.nodes.insert(…)`,
    /// `g.nodes.nodes()`) and from another link (`n.peer`, or a name that already
    /// has an origin recorded).
    fn link_root_of_expr(&self, expr: &Expr) -> Option<String> {
        match &expr.kind {
            ExprKind::Ident(name) => self.link_rack_root.get(name).cloned(),
            ExprKind::MethodCall { object, method, .. } => {
                if matches!(method.as_str(), "insert" | "nodes" | "links" | "snapshot")
                    && self.receiver_type_name(object).as_deref() == Some("Rack")
                {
                    return Self::extract_root_and_fields(object).0;
                }
                self.link_root_of_expr(object)
            }
            ExprKind::Field { object, .. }
            | ExprKind::OptionalField { object, .. }
            | ExprKind::Index { object, .. } => self.link_root_of_expr(object),
            ExprKind::IsPresent { expr: inner, .. } | ExprKind::Unwrap { expr: inner, .. } => {
                self.link_root_of_expr(inner)
            }
            _ => None,
        }
    }

    /// True if this argument is a link the body can vouch for: an `insert` result,
    /// or a `take` parameter the caller already gave up.
    fn is_identified_link(&self, arg: &Expr) -> bool {
        let ExprKind::Ident(name) = &arg.kind else {
            return false;
        };
        self.identified_links.contains(name) || self.take_link_params.contains(name)
    }

    /// Kill only the *derived* link locals — the ones that may be a second name
    /// for whatever just died. Locals with their own `insert` behind them name
    /// distinct nodes and survive.
    fn kill_derived_links_into_rack(&mut self, rack: &Expr, span: Span) {
        let elem = self
            .node_ty(&rack.id)
            .and_then(|ty| self.elem_key(ty));
        let dead: Vec<String> = self
            .binding_types
            .iter()
            .filter(|(name, ty)| {
                self.is_link_type(ty)
                    && !self.identified_links.contains(name.as_str())
                    && !self.take_link_params.contains(name.as_str())
                    && matches!(
                        self.bindings.get(name.as_str()),
                        None | Some(BindingState::Owned)
                    )
                    && (elem.is_none() || self.elem_key(ty) == elem)
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in dead {
            self.mark_moved(name.clone(), span);
            self.link_revoked.insert((name, span));
        }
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

    /// True if this argument names a binding introduced by iterating a rack.
    fn is_rack_iteration_binding(&self, arg: &Expr) -> bool {
        let ExprKind::Ident(name) = &arg.kind else {
            return false;
        };
        self.rack_iterations
            .iter()
            .any(|(_, names)| names.contains(name))
    }

    /// Handing a link to a `take` parameter is handing it to something that may
    /// delete it. If the link is one this body derived — out of an edge, out of
    /// iteration — the caller never named it, so this is an unnamed delete wearing
    /// a call's clothing and needs the same declaration.
    fn require_deleting_for_derived_consume(
        &mut self,
        arg: &Expr,
        rack_args: &[String],
        span: Span,
    ) {
        let ExprKind::Ident(name) = &arg.kind else { return };
        let is_link = match self.binding_types.get(name) {
            Some(ty) => self.is_link_type(ty),
            // Parameters aren't in `binding_types`, so fall back to the declared
            // type name.
            None => self
                .param_types
                .get(name)
                .is_some_and(is_written_link),
        };
        if !is_link || self.is_identified_link(arg) {
            return;
        }
        // Which rack it belongs to isn't recoverable from the link, so this is
        // exact only when the body has one rack-bearing parameter — the ordinary
        // case. With none, there is nothing the caller could be holding.
        // Which rack will the callee delete from? Whichever one this same call
        // hands it — a callee can't delete a link without a rack to delete it
        // from. That makes the blame exact however many racks are in scope, and
        // needs no guess about where the link came from. A call that passes no
        // rack can't delete the caller's node at all.
        for param in rack_args.to_vec() {
            if self.deleting_params.contains(&param) {
                continue;
            }
            self.errors.push(OwnershipError {
                kind: OwnershipErrorKind::UndeclaredDelete {
                    param,
                    operation: format!("handing `{}` to something that consumes it", name),
                },
                span,
            });
        }
    }

    /// An unnamed delete reaches nodes the caller never handed over, so the
    /// parameter it goes through has to say so. A rack this body owns outright is
    /// exempt — the caller has no links into it to lose.
    fn require_deleting(&mut self, rack: &Expr, op: &str, span: Span) {
        let Some(root) = Self::extract_root_and_fields(rack).0 else {
            return;
        };
        if !self.param_types.contains_key(&root) || self.deleting_params.contains(&root) {
            return;
        }
        self.errors.push(OwnershipError {
            kind: OwnershipErrorKind::UndeclaredDelete {
                param: root,
                operation: op.to_string(),
            },
            span,
        });
    }

    /// A rack handed to a `deleting` parameter. The callee picks the victims,
    /// so this body's links into the rack die here — and if the rack came in
    /// as this body's own parameter, the caller above has links too and was
    /// never told. That makes the hand-off an unnamed delete through that
    /// parameter, the fifth shape next to `delete`, `clear` and a consumed
    /// derived link, and it needs the same `deleting` declaration. Without
    /// this a `mutate` wrapper around a `deleting` callee compiled, and the
    /// caller's next read of its link was a use after free (#1664).
    fn forward_to_deleting_param(&mut self, arg: &Expr, span: Span) {
        let op = match arg.name() {
            Some(n) => format!("handing `{n}` to a `deleting` parameter"),
            None => "handing it to a `deleting` parameter".to_string(),
        };
        self.require_deleting(arg, &op, span);
        self.kill_links_for_deleting_arg(arg, span);
        self.check_held_node_deleted(arg, None, span);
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
        for (rack, victim) in deletes {
            match &victim {
                Some(name) => {
                    self.kill_derived_links_into_rack(&rack, span);
                    self.mark_moved(name.clone(), span);
                }
                None => self.kill_links_into_rack(&rack, span),
            }
            self.link_delete_spans.insert(span);
            self.check_held_node_deleted(&rack, victim.as_deref(), span);
        }
    }

    /// RK1 with W2/LP14: a `with` or `for mutate` whose source lives in a rack
    /// node (`with a.items[0]`, `a` a link) holds a place inside that node,
    /// and deleting the node frees it. `victim` is the link a named delete
    /// takes; `None` is a delete that picks its own nodes (`clear`, a link
    /// the body can't vouch for, a `deleting` call), which may take any node
    /// in the rack. Deleting a different node is fine: nodes never move.
    ///
    /// A source reached through more than one field may hop through another
    /// link to a different node, so any delete on the rack counts for it.
    /// That can refuse a program that was safe, never the other way.
    ///
    /// Nothing asked this before, and `with a.items[0] { r.delete(a) }`
    /// segfaulted when the block released its view (#1666).
    fn check_held_node_deleted(&mut self, rack: &Expr, victim: Option<&str>, span: Span) {
        let Some(rack_root) = Self::extract_root_and_fields(rack).0 else { return };
        let holds = |root: &str, fields: &[String]| -> bool {
            self.link_rack_root.get(root).is_some_and(|r| *r == rack_root)
                && match victim {
                    Some(v) => v == root || fields.len() > 1,
                    None => true,
                }
        };
        let mut found: Vec<(String, String, Span, bool)> = Vec::new();
        if let Some(wb) = self.active_with_bindings.iter().find(|w| holds(&w.root, &w.fields)) {
            found.push((wb.collection_name.clone(), wb.root.clone(), wb.span, false));
        }
        if let Some(fm) = self.active_for_mutates.iter().find(|f| f.mutate && holds(&f.root, &f.fields)) {
            found.push((fm.collection_name.clone(), fm.root.clone(), fm.span, true));
        }
        for (collection, link, holder_span, in_loop) in found {
            self.errors.push(OwnershipError {
                kind: OwnershipErrorKind::HeldNodeDeleted { collection, link, holder_span, in_loop },
                span,
            });
        }
    }

    /// At a call passing `arg` to a `deleting` parameter, the callee picks which
    /// nodes die, so every link local into that rack dies here.
    fn kill_links_for_deleting_arg(&mut self, arg: &Expr, span: Span) {
        let Some(root) = Self::extract_root_and_fields(arg).0 else {
            return;
        };
        let elem = self
            .binding_types
            .get(&root)
            .and_then(|ty| self.rack_elem_of(ty));
        let dead: Vec<String> = self
            .binding_types
            .iter()
            .filter(|(name, ty)| {
                if !self.is_link_type(ty)
                    || !matches!(
                        self.bindings.get(name.as_str()),
                        None | Some(BindingState::Owned)
                    )
                {
                    return false;
                }
                // A link whose origin is recorded dies only if it came out of
                // *this* rack — two racks of the same node type hand out links
                // of the same type, so the element type alone can't separate them.
                // An unrecorded origin has to die: over-killing is a rejected
                // program, under-killing is a use after free.
                match self.link_rack_root.get(name.as_str()) {
                    Some(origin) => *origin == root,
                    None => elem.is_none() || self.elem_key(ty) == elem,
                }
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in dead {
            self.mark_moved(name.clone(), span);
            self.link_revoked.insert((name, span));
        }
        self.link_delete_spans.insert(span);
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

    /// Mark every live local link with the rack's element type as deleted.
    /// Conservative on the rack: links are not tracked back to the rack they
    /// came from, so two racks of the same node type kill each other's locals.
    fn kill_links_into_rack(&mut self, rack: &Expr, span: Span) {
        let elem = self
            .node_ty(&rack.id)
            .and_then(|ty| self.elem_key(ty));
        let dead: Vec<String> = self
            .binding_types
            .iter()
            .filter(|(name, ty)| {
                self.is_link_type(ty)
                    && matches!(
                        self.bindings.get(name.as_str()),
                        None | Some(BindingState::Owned)
                    )
                    && (elem.is_none() || self.elem_key(ty) == elem)
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in dead {
            self.mark_moved(name.clone(), span);
            self.link_revoked.insert((name, span));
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
                    let mode = if is_mutable { BorrowMode::Exclusive } else { BorrowMode::Shared };
                    self.create_borrow_with_projection(source_name, mode, span, projection);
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
                                self.errors.push(OwnershipError {
                                    kind: OwnershipErrorKind::MutateWhileBorrowed {
                                        name: source_name.clone(),
                                        borrow_span: span,
                                    },
                                    span,
                                });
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
                            BindingState::Discarded { at } => {
                                self.errors.push(OwnershipError {
                                    kind: OwnershipErrorKind::UseAfterDiscard {
                                        name: source_name.clone(),
                                        discarded_at: *at,
                                    },
                                    span,
                                });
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

    /// A terminal that answers with one of the items a collection lent it:
    /// `find`, `min`, `max` and their `_by` and `_by_key` forms over a
    /// vector held in a place, or over a chain of
    /// adapters that only hand on what they were given. The answer is the
    /// item where it sits, the same as `get`'s (type.sequence/SEQ34).
    /// Answers with the collection that holds it.
    ///
    /// A `map` between the terminal and the source gives the chain items of
    /// its own, which the terminal may hand on (SEQ47). Over anything else
    /// that lends, nothing holds the item once the walk moves on, and
    /// `check_terminal_keeps_owned_items` rejects the pick outright.
    fn picks_lent_item<'e>(&self, object: &'e Expr, method: &str) -> Option<&'e Expr> {
        if self.item_terminal(object, method) != Some(Terminal::Picks) {
            return None;
        }
        match self.chain_head(object) {
            ChainHead::Lends { collection: true, .. } => Some(self.chain_source(object)),
            _ => None,
        }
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
                let (holder_expr, head, clone_form) = match Self::LENDING_METHODS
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
                    holder: source,
                    lender: head,
                    payload_ty: self.lent_payload_display(ty),
                    clone_form: clone_form.map(|c| c.to_string()),
                    span: expr.span,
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
                    holder,
                    lender: head,
                    payload_ty: self.lent_payload_display(ty),
                    clone_form: Some("get_clone".to_string()),
                    span: expr.span,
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
                    holder: link,
                    lender: "Rack".to_string(),
                    payload_ty: self.lent_payload_display(ty),
                    clone_form: None,
                    span: expr.span,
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
                    payload_ty: self.lent_payload_display(ty),
                    clone_form: None,
                    span: expr.span,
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

    /// A value a container lent, handed to a `take`: the receiver of a `take
    /// self` method or an argument for a `take` parameter.
    ///
    /// Any payload that isn't Copy, not only a container: a `JsonValue` out of
    /// `obj.get(k)` is the map's as much as a `Vec` is, and `as_array(take self)`
    /// hands its vector to the caller while the map still frees it. A Copy
    /// payload is copied into the `take` (mem.parameters/PM6b), so it has no
    /// second owner.
    fn check_lent_value_taken(&mut self, object: &Expr, method: &str) {
        let not_copy = |this: &Self, ty: &Type| !this.is_copy(ty);
        let Some(lent) = self.lent_value_where(object, &not_copy) else { return };
        self.errors.push(OwnershipError {
            kind: OwnershipErrorKind::LentValueGivenAway {
                call: lent.call,
                holder: lent.holder,
                lender: lent.lender,
                payload_ty: lent.payload_ty,
                method: method.to_string(),
                clone_form: lent.clone_form,
            },
            span: object.span,
        });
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
        self.errors.push(OwnershipError {
            kind: OwnershipErrorKind::LentValueEscapes {
                into: Sink::WithValue { binding: root.clone() },
                call: lent.call,
                holder: lent.holder,
                lender: lent.lender,
                payload_ty: lent.payload_ty,
                clone_form: lent.clone_form,
                lent_at: lent.span,
            },
            span: tail.span,
        });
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
        let lent = self.lent_value_where(inner, &|_, _| true)?;
        Some(LentValue { payload_ty: self.lent_payload_display(ty), ..lent })
    }

    /// `lent_value` of the payload `x? as v` binds out of `inner`.
    fn lent_payload(&self, inner: &Expr) -> Option<LentValue> {
        let ty = self.node_ty(&inner.id)?;
        self.lent_unwrapped(inner, ty.as_option().unwrap_or(ty), &Self::element_not_copy)
    }

    fn lent_view(&self, name: &str, init: &Expr, block: u32) -> Option<FieldView> {
        self.lent_view_of(name, init, block, || self.lent_value(init))
    }

    fn lent_view_of(
        &self,
        name: &str,
        init: &Expr,
        block: u32,
        lent: impl FnOnce() -> Option<LentValue>,
    ) -> Option<FieldView> {
        if let ExprKind::Ident(src) = &init.kind {
            return self.field_views.get(src).filter(|v| v.lent).cloned().map(|v| FieldView {
                bound: Some((name.to_string(), init.span)),
                block,
                decl: self.decl_id(name),
                ..v
            });
        }
        let lent = lent()?;
        let (root, steps, root_sym) = lent.place?;
        Some(FieldView {
            path: lent.holder,
            steps,
            root,
            field_ty: lent.payload_ty,
            bound: Some((name.to_string(), lent.span)),
            block,
            root_sym,
            decl: self.decl_id(name),
            lent: true,
        })
    }

    /// `Vec<i64>`, not `Vec`. The name table drops the arguments and `Display`
    /// on a resolved generic prints `<type#7><i64>`, so neither alone is a
    /// type a reader recognises.
    fn lent_payload_display(&self, ty: &Type) -> String {
        match ty {
            Type::Result { ok, err } if **err == Type::None => format!("{}?", self.lent_payload_display(ok)),
            Type::Generic { base, args } if !args.is_empty() => {
                let head = self.program.types.type_name(*base);
                let inner: Vec<String> = args
                    .iter()
                    .map(|a| match a {
                        rask_types::GenericArg::Type(t) => self.lent_payload_display(t),
                    })
                    .collect();
                format!("{}<{}>", head, inner.join(", "))
            }
            other => self.resource_type_display(other),
        }
    }

    /// Remember whether a binding holds a borrowed value, or forget that it
    /// did. A `mut` rebound to something fresh is no longer lent, and a stale
    /// entry would reject a program that is fine.
    fn record_lent_binding(&mut self, name: &str, init: &Expr) {
        let lent = self.lent_value(init);
        self.record_lent(name, lent);
    }

    fn record_lent(&mut self, name: &str, lent: Option<LentValue>) {
        match lent {
            Some(lent) => {
                self.lent_locals.insert(name.to_string(), lent);
            }
            None => {
                self.lent_locals.remove(name);
            }
        }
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
        let Some(ty) = self.node_ty(&arg.expr.id).cloned() else { return };
        self.errors.push(OwnershipError {
            kind: OwnershipErrorKind::DropOfAnOwnedField {
                path: format!("{}.{}", root, fields.join(".")),
                root,
                field_ty: self.resource_type_display(&ty),
            },
            span: arg.expr.span,
        });
    }

    /// A value the container still holds, on its way out of the function.
    ///
    /// The signature says the caller owns what comes back, and on the lookup
    /// path it doesn't: two names for one buffer, and whoever frees it second
    /// frees it twice. The compiler's answer today is to free neither, which is
    /// safe and leaks — so the shape is rejected instead and the copy is
    /// written down (#1206).
    ///
    /// This is mem.borrowing/S3, which says a view can't be stored in a
    /// struct, returned, or sent to another task, and it holds wherever the
    /// value is going: a return, a field, an aggregate part, a `Heap`. Only
    /// the return was checked at first, and a lookup stored in a field or
    /// returned inside a tuple read freed memory (#1662).
    ///
    /// Two destinations belong to other checks. A bare local name keeps the
    /// lookup as a view (`record_lent_binding`), which is asked again where
    /// the name goes. A `take` argument is `check_lent_value_taken`'s, whose
    /// message names the method. Returns whether it reported.
    fn check_lent_escape(&mut self, expr: &Expr, into: &Sink) -> bool {
        match into {
            Sink::TakeArg { .. } => return false,
            // `place` and `root` are both rendered from the target, and they
            // are equal exactly when the target is a bare name.
            Sink::Place { place, root } if place == root => return false,
            _ => {}
        }
        let Some(lent) = self.lent_value(expr) else { return false };
        // A `@picks_item` body hands back one of its receiver's items: that is
        // what a pick is, and its callers hold the answer as a view, the way
        // they hold `get`'s (type.sequence/SEQ34).
        if matches!(into, Sink::Return)
            && self.keeps_own_items
            && matches!(&lent.place, Some((root, _, _)) if root == "self")
        {
            return false;
        }
        self.errors.push(OwnershipError {
            kind: OwnershipErrorKind::LentValueEscapes {
                into: into.clone(),
                call: lent.call,
                holder: lent.holder,
                lender: lent.lender,
                payload_ty: lent.payload_ty,
                clone_form: lent.clone_form,
                lent_at: lent.span,
            },
            span: expr.span,
        });
        true
    }

    /// S3: a view into a borrowed parameter's field, handed back to the caller.
    ///
    /// A parameter without `take` is on loan (PM1), and a field of it is a view
    /// that lives until the block ends (S1). Returning that view gives the
    /// caller a second name for the field: `return self.value` on a `Vec` hands
    /// back the same buffer, so a `push` through the returned value is a `push`
    /// into the struct — identically on both backends. Nothing said so, and
    /// whoever frees it second frees it twice.
    ///
    /// Only a field of a *borrowed* root: a local you own is yours to take
    /// apart, and a `take` parameter was given to you.
    ///
    /// A payload matched out of one is the same view under its own name:
    /// `if self is Array(a) { return a }` handed the caller the vector the
    /// borrowed `JsonValue` still held, and the caller freed it (#1425).
    ///
    /// So is the parameter itself: `func back(b: Bag) -> Bag { return b }`
    /// gave the caller its own `Bag` back under a second name (#1452).
    ///
    /// The value a branch produces is the value returned; `check_flow` hands
    /// this each one. Returns whether it reported.
    fn check_borrowed_field_escape(&mut self, expr: &Expr) -> bool {
        // `let t = b.items; return t` returns `b.items` under another name.
        if let ExprKind::Ident(name) = &expr.kind {
            if let Some(view) = self.field_views.get(name).cloned() {
                let Some(&(declared_at, is_mutate)) = self.borrowed_params.get(&view.root) else {
                    return false;
                };
                let of_closure = self.closure_params.contains(&view.root);
                self.errors.push(OwnershipError {
                    kind: OwnershipErrorKind::BorrowedFieldEscapes {
                        path: view.path,
                        root: view.root,
                        of_closure,
                        field_ty: view.field_ty,
                        declared_at,
                        is_mutate,
                    },
                    span: expr.span,
                });
                return true;
            }
        }
        let (Some(root), fields) = Self::extract_root_and_fields(expr) else {
            return false;
        };
        let fields = fields.unwrap_or_default();
        // The whole parameter. A return never reaches `consume_binding`, so
        // this is the only place that sees it, and the container pass in MIR
        // reads a returned parameter as given away (#1452). A `mutate` one is
        // the same alias: nothing can be put back after the return, so the
        // caller is left holding what it handed out.
        let loaned_part = self.parts.get(&root).filter(|(_, of)| !of.held).map(|(_, of)| of.from.clone());
        let whole_param = if fields.is_empty() && loaned_part.is_none() {
            match (self.borrowed_params.get(&root), self.mutate_params.get(&root)) {
                (Some(&found), _) => Some(found),
                (None, Some(&declared_at)) => Some((declared_at, true)),
                (None, None) => return false,
            }
        } else {
            None
        };
        let (path, root) = if fields.is_empty() {
            match loaned_part {
                Some(from) => (root.clone(), from),
                None => (root.clone(), root),
            }
        } else {
            (format!("{}.{}", root, fields.join(".")), root)
        };
        // A field of a `mutate` parameter, too: the return is the last thing
        // the body does, so nothing can be put back in the field, and the
        // caller's value and the returned one share it. `return self.items`
        // from a `mutate self` method handed back the struct's own vector.
        let Some((declared_at, is_mutate)) = whole_param
            .or_else(|| self.borrowed_params.get(&root).copied())
            .or_else(|| self.mutate_params.get(&root).map(|&at| (at, true)))
        else {
            return false;
        };
        let Some(ty) = self.node_ty(&expr.id).cloned() else {
            return false;
        };
        if self.copy_verdict(&ty) != CopyVerdict::Move {
            return false;
        }
        self.errors.push(OwnershipError {
            kind: OwnershipErrorKind::BorrowedFieldEscapes {
                path,
                field_ty: self.resource_type_display(&ty),
                declared_at,
                is_mutate,
                of_closure: self.closure_params.contains(&root),
                root,
            },
            span: expr.span,
        });
        true
    }

    /// A `Heap` read out of an aggregate this frame owns, returned. A return
    /// never reaches `consume_binding`, so this is where it's caught.
    fn check_held_part_returned(&mut self, expr: &Expr) -> bool {
        let ExprKind::Ident(name) = &expr.kind else { return false };
        let Some((bound_at, PartOf { from, held: true, .. })) = self.parts.get(name).cloned() else {
            return false;
        };
        self.errors.push(OwnershipError {
            kind: OwnershipErrorKind::GiveAwayHeldPart {
                name: name.clone(),
                from,
                bound_at,
                sink: None,
            },
            span: expr.span,
        });
        true
    }

    /// A non-Copy const handed back by a `return` or a closure's result. The
    /// caller would own the value every other function reads: the
    /// interpreter handed out the const's own storage, so writing to the
    /// result changed the const.
    fn check_const_returned(&mut self, expr: &Expr) -> bool {
        let ExprKind::Ident(name) = &expr.kind else { return false };
        if !self.module_consts.contains(name) || self.bindings.contains_key(name) {
            return false;
        }
        if self.node_ty(&expr.id).is_none_or(|ty| self.is_copy(ty)) {
            return false;
        }
        self.consume_binding(name, expr.span, Some("return"));
        true
    }

    /// A non-Copy capture, or a part of one, handed back as the closure's
    /// result. The body may not give a capture away (`mem.closures/CM4`):
    /// every call would hand out the same value (#1449).
    fn check_borrowed_capture_escape(&mut self, expr: &Expr) -> bool {
        let (Some(root), fields) = Self::extract_root_and_fields(expr) else {
            return false;
        };
        let Some(&closure_at) = self.borrowed_captures.get(&root) else {
            return false;
        };
        let Some(ty) = self.node_ty(&expr.id).cloned() else {
            return false;
        };
        if self.copy_verdict(&ty) != CopyVerdict::Move {
            return false;
        }
        let path = match fields {
            Some(f) if !f.is_empty() => format!("{}.{}", root, f.join(".")),
            _ => root.clone(),
        };
        self.errors.push(OwnershipError {
            kind: OwnershipErrorKind::BorrowedCaptureEscapes {
                path,
                root,
                ty: self.resource_type_display(&ty),
                closure_at,
            },
            span: expr.span,
        });
        true
    }

    /// W2/LP14 at a call: the receiver of a size-changing method, or an
    /// argument handed to a parameter the callee can resize, asked against
    /// every place a `with` or `for mutate` is holding. Only a method called
    /// on the held name was asked before, so `grow(mutate v)` inside
    /// `with v[0]` cleared the vector under the binding (#1668).
    fn check_held_sources(&mut self, call: &Expr) {
        let operation = match &call.kind {
            ExprKind::MethodCall { method, .. } => method.clone(),
            _ => "resize".to_string(),
        };
        for (place, via) in self.resized_places(call) {
            let op = if via.is_some() { "resize".to_string() } else { operation.clone() };
            self.report_held_source_change(place, &op, via.clone(), call.span);
            // Through a `mutate` receiver or argument: the callee may replace
            // or free anything inside, resize or not.
            self.check_part_owner_kept(place, "change", call.span, None);
            // PT3: and its buffer may have moved under any pointer into it.
            if let Some(root) = Self::assign_root(place) {
                self.kill_pointers_into(
                    &root,
                    PointerLoss::Resized { operation: operation.clone(), via },
                    call.span,
                    None,
                );
            }
        }
    }

    /// Report `place` changing size or being replaced, once per kind of
    /// holder, if it overlaps something a `with` or `for mutate` holds a
    /// place in: the same path, a part of it, or what it is a part of.
    fn report_held_source_change(&mut self, place: &Expr, operation: &str, via: Option<String>, span: Span) {
        // An element changes in place inside its container, so `v[0].clear()`
        // is a change to `v` here; which element can't be told apart.
        let mut place = place;
        while let ExprKind::Index { object, .. } = &place.kind {
            place = object;
        }
        let Some((root, fields)) = self.place_of(place, true) else { return };
        let overlaps = |r: &str, f: &[String]| {
            r == root && (f.starts_with(&fields) || fields.starts_with(f))
        };
        if self.shadowed_holds.contains(&root) {
            return;
        }
        if let Some(wb) = self.active_with_bindings.iter().find(|w| overlaps(&w.root, &w.fields)) {
            self.errors.push(OwnershipError {
                kind: OwnershipErrorKind::WithBlockStructuralMutation {
                    collection: wb.collection_name.clone(),
                    operation: operation.to_string(),
                    via: via.clone(),
                    binding_span: wb.span,
                },
                span,
            });
        }
        if let Some(fm) = self.active_for_mutates.iter().find(|f| overlaps(&f.root, &f.fields)) {
            self.errors.push(OwnershipError {
                kind: OwnershipErrorKind::ForMutateStructuralMutation {
                    collection: fm.collection_name.clone(),
                    operation: operation.to_string(),
                    via,
                    loop_span: fm.span,
                    loop_form: if fm.mutate { "for mutate" } else { "for" },
                },
                span,
            });
        }
    }

    /// The collection a `with` or `for mutate` holds a place in, as written
    /// and as a path: `rows`, `h.items`, and for a loop `items.iter()` is
    /// `items`. `None` for anything that isn't a name or a field chain.
    fn held_source(&self, expr: &Expr) -> Option<(String, String, Vec<String>)> {
        let mut place = match &expr.kind {
            ExprKind::MethodCall { object, .. } => object,
            _ => expr,
        };
        // An element is held through its container: resizing `v` moves
        // `v[0]`, so walking `v[0]` holds `v`.
        while let ExprKind::Index { object, .. } = &place.kind {
            place = object;
        }
        // Element steps inside the path (`rows[0].kids`) are kept as
        // `replaces::ELEM`, the way a view's path spells them.
        let (root, fields) = self.place_of(place, true)?;
        let shown = Self::render_place(place).unwrap_or_else(|| root.clone());
        Some((shown, root, fields))
    }

    fn create_borrow_with_projection(
        &mut self,
        source_name: String,
        mode: BorrowMode,
        span: Span,
        projection: Option<Vec<String>>,
    ) {
        if let Some(state) = self.bindings.get(&source_name) {
            match state {
                BindingState::Owned => {
                    self.bindings.insert(
                        source_name.clone(),
                        BindingState::Borrowed {
                            mode,
                            scope: BorrowScope::Persistent { block_id: self.current_block },
                        },
                    );
                    let mut borrow = ActiveBorrow::new(
                        source_name,
                        mode,
                        BorrowScope::Persistent { block_id: self.current_block },
                        span,
                    );
                    if let Some(fields) = projection {
                        borrow = borrow.with_projection(fields);
                    }
                    self.borrows.push(borrow);
                }
                BindingState::Borrowed { mode: existing_mode, .. } => {
                    // Check if there's an actual conflict considering field-level borrows.
                    // Non-overlapping field borrows on the same binding don't conflict.
                    let has_conflict = self.borrows.iter().any(|b| {
                        b.source == source_name && b.overlaps(&projection) && (
                            *existing_mode == BorrowMode::Exclusive
                            || mode == BorrowMode::Exclusive
                        )
                    });

                    if has_conflict {
                        self.errors.push(OwnershipError {
                            kind: OwnershipErrorKind::BorrowConflict {
                                name: source_name,
                                requested: if mode == BorrowMode::Shared { AccessKind::Read } else { AccessKind::Write },
                                existing: if *existing_mode == BorrowMode::Shared { AccessKind::Read } else { AccessKind::Write },
                                existing_span: span,
                            },
                            span,
                        });
                    } else {
                        let mut borrow = ActiveBorrow::new(
                            source_name,
                            mode,
                            BorrowScope::Persistent { block_id: self.current_block },
                            span,
                        );
                        if let Some(fields) = projection {
                            borrow = borrow.with_projection(fields);
                        }
                        self.borrows.push(borrow);
                    }
                }
                BindingState::Moved { at } => {
                    let reason = self.move_reason_for(&source_name);
                    self.errors.push(OwnershipError {
                        kind: OwnershipErrorKind::UseAfterMove {
                            name: source_name,
                            moved_at: *at,
                            reason,
                        },
                        span,
                    });
                }
                BindingState::MaybeMoved { at } => {
                    let reason = self.move_reason_for(&source_name);
                    self.errors.push(OwnershipError {
                        kind: OwnershipErrorKind::UseAfterMaybeMove {
                            name: source_name,
                            moved_at: *at,
                            reason,
                        },
                        span,
                    });
                }
                BindingState::Discarded { at } => {
                    self.errors.push(OwnershipError {
                        kind: OwnershipErrorKind::UseAfterDiscard {
                            name: source_name,
                            discarded_at: *at,
                        },
                        span,
                    });
                }
                // Reported at the name (PT3); a borrow of it adds nothing.
                BindingState::PointerDead { .. } => {}
            }
        }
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
        if let Some(t) = self.instance_type(ty) {
            return Some(t.clone());
        }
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

    /// Determine why a type is move-only (not Copy).
    /// `move_reason`, but told where the invalidation happened. A link is only
    /// reported as deleted if that span really was a `delete` — an ordinary move
    /// into another name is a move, and saying "deleted here" about a `let` that
    /// deleted nothing is worse than saying nothing at all.
    fn move_reason_at(&self, name: &str, ty: &Type, at: Span) -> MoveReason {
        if self.is_link_type(ty) && !self.link_delete_spans.contains(&at) {
            return MoveReason::LinkMoved;
        }
        if self.is_link_type(ty) && self.link_revoked.contains(&(name.to_string(), at)) {
            return MoveReason::LinkRevoked;
        }
        self.move_reason(ty)
    }

    fn move_reason_for_at(&self, name: &str, at: Span) -> MoveReason {
        match self.binding_types.get(name) {
            Some(ty) => self.move_reason_at(name, ty, at),
            None => MoveReason::Unknown,
        }
    }

    fn move_reason(&self, ty: &Type) -> MoveReason {
        // A link isn't moved anywhere — `delete` frees its node, which kills every
        // name for it. Report it as what it is rather than as a transfer.
        if self.is_link_type(ty) {
            return MoveReason::LinkDeleted;
        }
        let type_name = format!("{}", self.program.types.display_type_names(ty));
        // Before size: a resource moves because it's linear, and blaming the
        // copy threshold suggested `.clone()` on a value that has none.
        if self.type_is_resource(ty) {
            return MoveReason::Resource { type_name };
        }
        match ty {
            // String and bytes are Copy (S1) — this branch shouldn't be reached
            Type::String | Type::Bytes => MoveReason::Unknown,
            Type::Generic { base, args } => {
                let base_name = self.program.types.type_name(*base);
                // The compiler-native generics have no fields to blame — same
                // gap `is_copy` has to work around for the same reason.
                if self.program.types.is_handle(*base) {
                    if matches!(base_name.as_str(), "Vec" | "Map") {
                        MoveReason::OwnsHeapMemory { type_name }
                    } else {
                        MoveReason::Unknown
                    }
                } else if let Some(def) = self.program.types.get(*base) {
                    match def {
                        rask_types::TypeDef::Struct { type_params, fields, is_unique, .. } => {
                            if *is_unique {
                                return MoveReason::Unique { type_name };
                            }
                            let subst = rask_check::TypeTable::generic_field_subst(type_params, args);
                            let all_fields_copy = fields.iter()
                                .all(|(_, t)| self.is_copy(&rask_check::TypeTable::substitute_generic_field(t, &subst)));
                            if all_fields_copy {
                                MoveReason::SizeExceedsThreshold { type_name, size: self.program.types.copy_size(ty, &|n| self.names_type_param(n)) }
                            } else {
                                MoveReason::OwnsHeapMemory { type_name }
                            }
                        }
                        rask_types::TypeDef::Enum { type_params, variants, .. } => {
                            let subst = rask_check::TypeTable::generic_field_subst(type_params, args);
                            let all_copy = variants.iter().all(|(_, data)| data.iter()
                                .all(|t| self.is_copy(&rask_check::TypeTable::substitute_generic_field(t, &subst))));
                            if all_copy {
                                MoveReason::SizeExceedsThreshold { type_name, size: self.program.types.copy_size(ty, &|n| self.names_type_param(n)) }
                            } else {
                                MoveReason::OwnsHeapMemory { type_name }
                            }
                        }
                        _ => MoveReason::Unknown,
                    }
                } else {
                    MoveReason::Unknown
                }
            }
            Type::Named(type_id) => {
                if let Some(def) = self.program.types.get(*type_id) {
                    match def {
                        rask_types::TypeDef::Struct { fields, is_unique, .. } => {
                            // U1: @unique types report as Unique, not size/heap
                            if *is_unique {
                                return MoveReason::Unique { type_name };
                            }
                            let all_fields_copy = fields.iter().all(|(_, t)| self.is_copy(t));
                            if all_fields_copy {
                                MoveReason::SizeExceedsThreshold { type_name, size: self.program.types.copy_size(ty, &|n| self.names_type_param(n)) }
                            } else {
                                MoveReason::OwnsHeapMemory { type_name }
                            }
                        }
                        rask_types::TypeDef::Enum { variants, .. } => {
                            let all_copy = variants.iter().all(|(_, data)| data.iter().all(|t| self.is_copy(t)));
                            if all_copy {
                                MoveReason::SizeExceedsThreshold { type_name, size: self.program.types.copy_size(ty, &|n| self.names_type_param(n)) }
                            } else {
                                MoveReason::OwnsHeapMemory { type_name }
                            }
                        }
                        _ => MoveReason::Unknown,
                    }
                } else {
                    MoveReason::Unknown
                }
            }
            Type::Result { .. } | Type::Union(_) => MoveReason::OwnsHeapMemory { type_name },
            _ => {
                let size = self.program.types.copy_size(ty, &|n| self.names_type_param(n));
                if size > 16 {
                    MoveReason::SizeExceedsThreshold { type_name, size }
                } else {
                    MoveReason::Unknown
                }
            }
        }
    }


    /// Look up the move reason for a binding by name.
    fn move_reason_for(&self, name: &str) -> MoveReason {
        // Checked before the type: an `Owned<Big>` binding reads as a `Big`, so
        // the type alone would blame the copy threshold and suggest `.clone()` —
        // which for an already-dropped box is the wrong advice entirely.
        if self.owned_bindings.contains(name) {
            return MoveReason::Owned;
        }
        if let Some(ty) = self.binding_types.get(name) {
            self.move_reason(ty)
        } else {
            MoveReason::Unknown
        }
    }

    /// Release instant borrows that end at the given statement.
    fn release_instant_borrows(&mut self, stmt_id: u32) {
        self.borrows.retain(|b| {
            !matches!(b.scope, BorrowScope::Instant { stmt_id: id } if id == stmt_id)
        });
    }

    /// Release persistent borrows that end at the given block.
    fn release_persistent_borrows(&mut self, block_id: u32) {
        let mut released_bindings = HashSet::new();

        // Remove borrows for this block
        self.borrows.retain(|b| {
            if matches!(b.scope, BorrowScope::Persistent { block_id: id } if id == block_id) {
                released_bindings.insert(b.source.clone());
                false
            } else {
                true
            }
        });

        // Restore bindings to Owned if no borrows remain
        for binding_name in released_bindings {
            let remaining_borrows = self.borrows.iter().filter(|b| b.source == binding_name).count();

            if remaining_borrows == 0 {
                if let Some(state) = self.bindings.get(&binding_name) {
                    if matches!(state, BindingState::Borrowed { .. }) {
                        self.bindings.insert(binding_name.clone(), BindingState::Owned);
                    }
                }
            }
        }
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

    /// The payload of `variant` of the enum `id`, with the type arguments the
    /// scrutinee gives it. The scrutinee may be that enum or a `T or E` with
    /// it as one branch.
    fn variant_payload_by_id(
        &self,
        scrutinee_ty: Option<&Type>,
        id: rask_types::TypeId,
        variant: &str,
    ) -> Option<Vec<Type>> {
        match scrutinee_ty {
            Some(Type::Generic { base, args }) if *base == id => self.generic_variant_payload(id, args, variant),
            Some(Type::Result { ok, err }) => self
                .variant_payload_by_id(Some(ok), id, variant)
                .or_else(|| self.variant_payload_by_id(Some(err), id, variant)),
            _ => self.variant_payload_in_def(id, variant),
        }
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
            PatternKind::Wildcard => {
                if let Some(ty) = scrutinee_ty {
                    if owned && self.type_is_resource(ty) && !self.pattern_payload_is_borrowed(ty) {
                        self.errors.push(OwnershipError {
                            kind: OwnershipErrorKind::LinearWildcardDiscard {
                                position: error::LinearDiscardPosition::Scrutinee,
                                type_name: format!(
                                    "{}",
                                    self.program.types.resolve_type_names(ty)
                                ),
                            },
                            span: pattern_span,
                        });
                    }
                }
            }
            PatternKind::Ident(name) => {
                // A variant's name, bare or qualified, tests the tag and binds
                // nothing (the checker says which names are variants). Its
                // payload goes unnamed, so a linear one is dropped. This used
                // to go by the dot alone: a bare `Open` registered a resource
                // binding called `Open`, and a qualified `Got.Open` dropped
                // its `Conn` without a word.
                if let Some(rask_types::PatternTarget::Variant { enum_id, variant }) =
                    self.program.pattern_targets.get(&pattern.id)
                {
                    let payload = self.variant_payload_by_id(scrutinee_ty, *enum_id, variant).unwrap_or_default();
                    for (i, ty) in payload.iter().enumerate() {
                        if owned && self.type_is_resource(ty) && !self.pattern_payload_is_borrowed(ty) {
                            self.errors.push(OwnershipError {
                                kind: OwnershipErrorKind::LinearWildcardDiscard {
                                    position: error::LinearDiscardPosition::Unnamed {
                                        variant: variant.clone(),
                                        index: i,
                                        arity: payload.len(),
                                    },
                                    type_name: format!("{}", self.program.types.resolve_type_names(ty)),
                                },
                                span: pattern_span,
                            });
                        }
                    }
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
                    if let Some(struct_fields) = struct_fields {
                        let mentioned: std::collections::HashSet<&str> =
                            fields.iter().map(|(n, _)| n.as_str()).collect();
                        for (fname, fty) in &struct_fields {
                            if owned
                                && !mentioned.contains(fname.as_str())
                                && self.type_is_resource(fty)
                                && !self.pattern_payload_is_borrowed(fty)
                            {
                                self.errors.push(OwnershipError {
                                    kind: OwnershipErrorKind::LinearWildcardDiscard {
                                        position: error::LinearDiscardPosition::Field {
                                            constructor: name.clone(),
                                            field: Some(fname.clone()),
                                            index: None,
                                        },
                                        type_name: format!(
                                            "{}",
                                            self.program.types.resolve_type_names(fty)
                                        ),
                                    },
                                    span: pattern_span,
                                });
                            }
                        }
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
                        if let Some(ty) = pos_ty {
                            if owned
                                && self.type_is_resource(ty)
                                && !self.pattern_payload_is_borrowed(ty)
                            {
                                self.errors.push(OwnershipError {
                                    kind: OwnershipErrorKind::LinearWildcardDiscard {
                                        position: error::LinearDiscardPosition::Field {
                                            constructor: name.clone(),
                                            field: None,
                                            index: Some(i),
                                        },
                                        type_name: format!(
                                            "{}",
                                            self.program.types.resolve_type_names(ty)
                                        ),
                                    },
                                    span: pattern_span,
                                });
                            }
                        }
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
        }
    }

    /// Collect free variables referenced in an expression (excluding local bindings).
    /// Also collects field projections for each capture (F4: closure field-level captures).
    fn collect_free_vars(&self, expr: &Expr, locals: &HashSet<String>, out: &mut Vec<String>) {
        self.collect_free_vars_inner(expr, locals, out, &mut HashMap::new());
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

    /// A closure literal the ownership pass decided points at its captures
    /// rather than carrying them (CM1).
    ///
    /// Every escape site asks this before reporting. A closure already known to
    /// outlive its frame carries what it captured, so there is nothing left to
    /// dangle; one that reaches an escape site without being known is a gap in
    /// `collect_escaping_closures`, and saying so beats lowering it as a borrow
    /// and handing it a dead frame.
    fn is_borrowing_closure(&self, expr: &Expr) -> bool {
        matches!(expr.kind, ExprKind::Closure { .. })
            && !self.escaping_closures.contains(&expr.id)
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
                Some(reason) => {
                    self.task_bound_closures.insert(closure_id);
                    if is_task {
                        self.report_task_bound(name, &ty, reason, at.span);
                    }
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
        if is_task {
            for name in captures {
                if let Some(at) = Self::first_use(body, name) {
                    self.check_pointer_sent(name, at.span);
                }
            }
        }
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
                    let Some(ty) = self.node_ty(&at.id).cloned() else { continue };
                    if let Some(reason) = self.program.types.task_bound(&ty) {
                        self.report_task_bound(&cap, &ty, reason, at.span);
                    }
                }
            }
        }
        // A generic capture already known to be task-bound needs no
        // per-instantiation answer.
        if self.task_bound_closures.contains(&closure_id) {
            self.generic_closure_captures.remove(&closure_id);
        }
    }

    fn report_task_bound(&mut self, name: &str, ty: &Type, reason: rask_check::TaskBound, span: Span) {
        let kind = match reason {
            rask_check::TaskBound::LocalBox => OwnershipErrorKind::LocalSharedSent { name: name.to_string() },
            rask_check::TaskBound::Link => OwnershipErrorKind::LinkSent {
                name: name.to_string(),
                ty: self.program.types.resolve_type_names(ty).to_string(),
                bare_link: self.is_link_type(ty),
            },
            // `task_bound` never answers it: a rack moves whole.
            rask_check::TaskBound::Rack => return,
        };
        self.errors.push(OwnershipError { kind, span });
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

    /// A task block gets a **copy** of every capture, and the
    /// task's environment dies when the task does. So a write to a capture the
    /// task never puts to use goes nowhere: the counter in the task is not the
    /// counter the parent prints, and `join()` is not a write-back.
    ///
    /// Only Copy captures ever reach here. Anything bigger is already rejected
    /// as an escaping borrow (SL2) or moved in, and a move leaves the parent
    /// nothing to read.
    ///
    /// The write is dead, and deadness is decidable from the body alone, so it
    /// is an error rather than a lint. The fix is a value that outlives the
    /// task: `Shared` reached through a clone, a channel, or the closure's
    /// return value.
    fn check_spawn_lost_writes(&mut self, arg: &Expr) {
        let ExprKind::Closure { params, body, .. } = &arg.kind else { return };
        let locals: HashSet<String> = params.iter().map(|p| p.name.clone()).collect();

        // Nothing in the environment survives the task, so every capture starts
        // out with no use ahead of it. A read walking backwards is what puts one
        // there.
        let all_reads = self.task_reads(body, &locals);
        let mut lost = Vec::new();
        self.task_used_expr(body, &locals, &HashSet::new(), &all_reads, &mut lost);

        lost.sort_by_key(|(_, span)| (span.start, span.end));
        lost.dedup();
        for (name, span) in lost {
            self.errors.push(OwnershipError {
                kind: OwnershipErrorKind::TaskWriteLost { name, spawn_span: arg.span },
                span,
            });
        }
    }

    /// Backward walk over a task body answering, at each point, which captures
    /// still have a use ahead of them.
    ///
    /// Plain liveness is not enough, and the loop is why. In
    ///
    /// ```text
    /// for i in 0..10 { total += i }
    /// ```
    ///
    /// every write is read — by the next iteration. Liveness calls that live and
    /// the whole accumulation is still thrown away, because the only thing the
    /// reads feed is another write that goes nowhere. So a read only counts when
    /// it reaches a *use*: a write whose target has no use ahead of it
    /// contributes none of its own reads, which lets the chain collapse to
    /// nothing in one fixpoint. (Compilers call these faint variables — dead
    /// ones, plus the ones that only keep themselves alive.)
    ///
    /// Over-approximating is the safe direction: a capture in the set is one
    /// this reports nothing about.
    fn task_used_expr(
        &self,
        expr: &Expr,
        locals: &HashSet<String>,
        used_out: &HashSet<String>,
        all_reads: &HashSet<String>,
        lost: &mut Vec<(String, Span)>,
    ) -> HashSet<String> {
        match &expr.kind {
            ExprKind::Block(stmts) => {
                self.task_used_body(stmts, locals, used_out, all_reads, lost)
            }
            // Branches are alternatives, so what either one needs is needed
            // before the test.
            ExprKind::If { cond, then_branch, else_branch, .. } => {
                let mut used = self.task_used_expr(then_branch, locals, used_out, all_reads, lost);
                match else_branch {
                    Some(e) => used.extend(self.task_used_expr(e, locals, used_out, all_reads, lost)),
                    None => used.extend(used_out.iter().cloned()),
                }
                used.extend(self.task_reads(cond, locals));
                used
            }
            ExprKind::IfLet { expr: scrutinee, then_branch, else_branch, .. } => {
                let mut used = self.task_used_expr(then_branch, locals, used_out, all_reads, lost);
                match else_branch {
                    Some(e) => used.extend(self.task_used_expr(e, locals, used_out, all_reads, lost)),
                    None => used.extend(used_out.iter().cloned()),
                }
                used.extend(self.task_reads(scrutinee, locals));
                used
            }
            ExprKind::Match { scrutinee, arms } => {
                let mut used = HashSet::new();
                for arm in arms {
                    used.extend(self.task_used_expr(&arm.body, locals, used_out, all_reads, lost));
                    if let Some(g) = &arm.guard {
                        used.extend(self.task_reads(g, locals));
                    }
                }
                if arms.is_empty() {
                    used.extend(used_out.iter().cloned());
                }
                used.extend(self.task_reads(scrutinee, locals));
                used
            }
            // A nested closure borrows the task's environment, so a write in
            // there is one the task can still read back. Everything it names
            // counts as used.
            _ => {
                let mut used = used_out.clone();
                used.extend(self.task_reads(expr, locals));
                used
            }
        }
    }

    fn task_used_body(
        &self,
        body: &[Stmt],
        locals: &HashSet<String>,
        used_out: &HashSet<String>,
        all_reads: &HashSet<String>,
        lost: &mut Vec<(String, Span)>,
    ) -> HashSet<String> {
        // A backward walk needs each statement's scope, which only a forward
        // one knows: a name a `let` introduces shadows the capture below it.
        let mut scopes = Vec::with_capacity(body.len());
        let mut scope = locals.clone();
        for stmt in body {
            scopes.push(scope.clone());
            Self::names_declared_by(stmt, &mut scope);
        }

        let mut used = used_out.clone();
        for (stmt, scope) in body.iter().zip(scopes.iter()).rev() {
            used = self.task_used_stmt(stmt, scope, &used, all_reads, lost);
        }
        used
    }

    fn task_used_stmt(
        &self,
        stmt: &Stmt,
        locals: &HashSet<String>,
        used_out: &HashSet<String>,
        all_reads: &HashSet<String>,
        lost: &mut Vec<(String, Span)>,
    ) -> HashSet<String> {
        match &stmt.kind {
            StmtKind::Assign { target, value, .. } => {
                let root = Self::extract_root_and_fields(target).0;
                let captured = root
                    .as_ref()
                    .filter(|r| !locals.contains(*r) && self.bindings.contains_key(*r));
                let Some(name) = captured else {
                    let mut used = used_out.clone();
                    used.extend(self.task_reads(target, locals));
                    used.extend(self.task_reads(value, locals));
                    return used;
                };
                if !used_out.contains(name) {
                    // Nothing ahead wants what this writes, so the write is
                    // thrown away — and so is everything it read to get there.
                    lost.push((name.clone(), stmt.span));
                    return used_out.clone();
                }
                let mut used = used_out.clone();
                // The write replaces the value, so what was there is wanted
                // only where the new value is built from it — `n = n + 1`, or a
                // write to one field of a struct that keeps the others.
                used.remove(name);
                used.extend(self.task_reads(value, locals));
                if !matches!(target.kind, ExprKind::Ident(_)) {
                    used.insert(name.clone());
                    used.extend(self.task_reads(target, locals));
                }
                used
            }
            StmtKind::Expr(e) => self.task_used_expr(e, locals, used_out, all_reads, lost),
            StmtKind::Mut { init, .. } | StmtKind::Let { init, .. }
            | StmtKind::MutTuple { init, .. } | StmtKind::LetTuple { init, .. } => {
                let mut used = used_out.clone();
                used.extend(self.task_reads(init, locals));
                used
            }
            StmtKind::LetPattern { init, else_branch, .. } => {
                let mut used = used_out.clone();
                used.extend(self.task_reads(init, locals));
                if let Some(e) = else_branch {
                    used.extend(self.task_reads(e, locals));
                }
                used
            }
            // A return leaves the task, so nothing after it runs and only what
            // it hands back is wanted.
            StmtKind::Return(Some(e)) => self.task_reads(e, locals),
            StmtKind::Return(None) => HashSet::new(),
            // Where the jump lands takes a CFG to say. Everything the body
            // reads is the answer that can't be wrong.
            StmtKind::Break { .. } | StmtKind::Continue(_) => all_reads.clone(),
            StmtKind::While { cond, body, .. } => {
                let mut used = self.task_used_loop(body, locals, used_out, all_reads, lost);
                used.extend(self.task_reads(cond, locals));
                used
            }
            StmtKind::WhileLet { expr, body, .. } => {
                let mut used = self.task_used_loop(body, locals, used_out, all_reads, lost);
                used.extend(self.task_reads(expr, locals));
                used
            }
            StmtKind::Loop { body, .. } => {
                self.task_used_loop(body, locals, used_out, all_reads, lost)
            }
            StmtKind::For { binding, iter, body, .. }
            | StmtKind::ComptimeFor { binding, iter, body, .. } => {
                // The loop's own binding shadows a capture of the same name
                // inside the body, so the body's reads of it are not reads of
                // the capture. Without this `spawn { i = 5  for i in 0..3 {
                // println("{i}") } }` looked like the write was put to use, by
                // the loop variable that replaced it.
                let mut inner = locals.clone();
                for name in binding.names() {
                    inner.insert(name.to_string());
                }
                let mut used = self.task_used_loop(body, &inner, used_out, all_reads, lost);
                used.extend(self.task_reads(iter, locals));
                used
            }
            // An `ensure` body runs at every exit, including ones this walk has
            // no edge for, so read it and claim nothing about writes inside.
            StmtKind::Ensure { body, else_handler } => {
                let mut used = used_out.clone();
                used.extend(self.task_reads_body(body, locals));
                if let Some((_, handler)) = else_handler {
                    used.extend(self.task_reads_body(handler, locals));
                }
                used
            }
            StmtKind::Comptime(body) => {
                let mut used = used_out.clone();
                used.extend(self.task_reads_body(body, locals));
                used
            }
            StmtKind::Discard { .. } => used_out.clone(),
        }
    }

    /// A loop body runs again, so what it needs on entry it also needs on the
    /// way out. Grow the set until that stops adding anything, then walk it once
    /// more — the reports only mean something at the fixpoint.
    fn task_used_loop(
        &self,
        body: &[Stmt],
        locals: &HashSet<String>,
        used_out: &HashSet<String>,
        all_reads: &HashSet<String>,
        lost: &mut Vec<(String, Span)>,
    ) -> HashSet<String> {
        let mut body_out = used_out.clone();
        loop {
            let mark = lost.len();
            let body_in = self.task_used_body(body, locals, &body_out, all_reads, lost);
            lost.truncate(mark);
            let grown: HashSet<String> = body_out.union(&body_in).cloned().collect();
            if grown == body_out {
                break;
            }
            body_out = grown;
        }
        self.task_used_body(body, locals, &body_out, all_reads, lost)
    }

    fn task_reads(&self, expr: &Expr, locals: &HashSet<String>) -> HashSet<String> {
        let mut names = Vec::new();
        self.collect_free_vars_inner(expr, locals, &mut names, &mut HashMap::new());
        names.into_iter().collect()
    }

    fn task_reads_body(&self, body: &[Stmt], locals: &HashSet<String>) -> HashSet<String> {
        let mut names = Vec::new();
        self.collect_free_vars_body_inner(body, locals, &mut names, &mut HashMap::new());
        names.into_iter().collect()
    }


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

    fn collect_free_vars_stmt(&self, stmt: &Stmt, locals: &HashSet<String>, out: &mut Vec<String>) {
        self.collect_free_vars_stmt_inner(stmt, locals, out, &mut HashMap::new());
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

    /// B2 and B3 across pieces of code that may run at the same time: a
    /// borrowing task and the code before its join, or two arguments a
    /// callee may run at once.
    fn check_parallel_sides(&mut self, sides: &[Expr]) {
        let accesses: Vec<Vec<SideAccess>> = sides.iter().map(|s| self.side_accesses(s)).collect();

        // B2: one block's write against anything another block does to an
        // overlapping place.
        let mut reported: HashSet<String> = HashSet::new();
        for i in 0..accesses.len() {
            for j in 0..accesses.len() {
                if i == j {
                    continue;
                }
                for w in accesses[i].iter().filter(|a| a.write) {
                    if reported.contains(&w.root) {
                        continue;
                    }
                    // A write in an earlier block is reported against the
                    // later one's access; a pair of writes once, not twice.
                    let hit = accesses[j].iter().find(|a| {
                        a.root == w.root
                            && Self::paths_overlap(&a.path, &w.path)
                            && (!a.write || i < j)
                    });
                    if let Some(other) = hit {
                        reported.insert(w.root.clone());
                        self.errors.push(OwnershipError {
                            kind: OwnershipErrorKind::SideConflict {
                                name: Self::path_text(&w.root, &w.path),
                                other_writes: other.write,
                                other_span: other.span,
                            },
                            span: w.span,
                        });
                    }
                }
            }
        }

        // B3: whatever must stay on one thread, in one block only. A rack
        // and its links are the exception when every block naming one only
        // reads it (mem.racks/RK16): those blocks are checked as readers.
        let mut first_exclusive: Option<(String, Span, bool)> = None;
        let mut first_any: Option<(String, Span, bool)> = None;
        let mut graph_sides: Vec<usize> = Vec::new();
        for (i, side) in sides.iter().enumerate() {
            let ExprKind::Closure { params, body, .. } = &side.kind else { continue };
            let locals: HashSet<String> = params.iter().map(|p| p.name.clone()).collect();
            let mut captures = Vec::new();
            self.collect_free_vars_with_projections(body, &locals, &mut captures, &mut HashMap::new());
            let mut graph: Option<(String, Span, bool)> = None;
            let mut exclusive: Option<(String, Span, bool)> = None;
            for name in &captures {
                let Some(at) = Self::first_use(body, name) else { continue };
                let Some(ty) = self.node_ty(&at.id) else { continue };
                match self.program.types.side_bound(ty) {
                    Some(rask_check::TaskBound::LocalBox) if exclusive.is_none() => {
                        exclusive = Some((name.clone(), at.span, false));
                    }
                    Some(rask_check::TaskBound::Link | rask_check::TaskBound::Rack) if graph.is_none() => {
                        graph = Some((name.clone(), at.span, false));
                    }
                    _ => {}
                }
            }
            // A closure value the block calls takes what it captured along.
            if exclusive.is_none() {
                exclusive = captures.iter().find_map(|name| {
                    let lit = self.closure_literals.get(name)?;
                    if !self.task_bound_closures.contains(&lit.id) {
                        return None;
                    }
                    Some((name.clone(), Self::first_use(body, name)?.span, false))
                });
            }
            // A function value whose body this pass can't see — a parameter,
            // a field, a vector element — may be the same closure another
            // block calls, and that closure may write what it captured:
            // `both(h, h)`. Only a declared function or a closure literal
            // this pass has read is called in the open.
            if exclusive.is_none() {
                exclusive = self.opaque_call_in(body);
            }
            if graph.is_some() {
                graph_sides.push(i);
            }
            let this = exclusive.clone().or_else(|| graph.clone());
            let Some((name, span, opaque_fn)) = this else { continue };
            // Something exclusive in one block conflicts with anything bound
            // in another; two readers of a graph don't.
            let clash = match (&exclusive, &first_exclusive, &first_any) {
                (Some(_), _, Some(other)) => Some(other.clone()),
                (None, Some(other), _) => Some(other.clone()),
                _ => None,
            };
            if let Some((other, other_span, other_fn)) = clash {
                self.errors.push(OwnershipError {
                    kind: OwnershipErrorKind::SideTaskBound {
                        name,
                        other,
                        other_span,
                        function_value: opaque_fn || other_fn,
                    },
                    span,
                });
                return;
            }
            if exclusive.is_some() && first_exclusive.is_none() {
                first_exclusive = exclusive.clone();
            }
            if first_any.is_none() {
                first_any = Some((name, span, opaque_fn));
            }
        }
        if graph_sides.len() >= 2 {
            for i in graph_sides {
                self.check_shared_graph_block(&sides[i]);
            }
        }
    }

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

    /// A function value whose body this pass has read, or that has none to
    /// hide: a declared function, a name bound to one, a closure literal or a
    /// name bound to one.
    fn fn_value_in_view(&self, e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Closure { .. } | ExprKind::GenericName { .. } => true,
            // A parameter is checked where the function is called (B4).
            ExprKind::Ident(name) => {
                self.fn_key(e).is_some()
                    || self.closure_literals.contains_key(name)
                    || self.named_fn_values.contains_key(name)
                    || self.is_param_ref(e)
            }
            _ => false,
        }
    }

    /// The first function value in `body` that the pass can't see into, called
    /// or handed on, with what to call it in a message.
    fn opaque_call_in(&self, body: &Expr) -> Option<(String, Span, bool)> {
        let mut found = None;
        rask_ast::visit::walk_expr_pruned(body, &mut |e| {
            if found.is_some() {
                return false;
            }
            if !matches!(self.node_ty(&e.id), Some(Type::Fn { .. })) {
                return true;
            }
            if self.fn_value_in_view(e) {
                // A literal's body is walked like the rest of the block.
                return matches!(e.kind, ExprKind::Closure { .. });
            }
            let name = match &e.kind {
                ExprKind::Ident(name) => name.clone(),
                _ => "this function value".to_string(),
            };
            found = Some((name, e.span, true));
            false
        });
        found
    }

    /// Every place one side reads or writes that it doesn't declare
    /// itself, by root name and field path. A closure value the block calls is
    /// expanded into what its body does, since that runs in the block too.
    fn side_accesses(&self, side: &Expr) -> Vec<SideAccess> {
        let ExprKind::Closure { params, body, .. } = &side.kind else { return Vec::new() };
        let locals: HashSet<String> = params.iter().map(|p| p.name.clone()).collect();
        let mut out = Vec::new();
        self.collect_side_accesses(body, &locals, &mut out, 0);
        out
    }

    fn collect_side_accesses(&self, body: &Expr, locals: &HashSet<String>, out: &mut Vec<SideAccess>, depth: u32) {
        let mut captures = Vec::new();
        self.collect_free_vars_with_projections(body, locals, &mut captures, &mut HashMap::new());
        let captured: HashSet<&String> = captures.iter().collect();
        let push = |place: &Expr, write: bool, out: &mut Vec<SideAccess>| {
            if let Some((root, path)) = Self::side_place(place) {
                if captured.contains(&root) {
                    out.push(SideAccess { root, path, write, span: place.span });
                }
            }
        };
        let mut called: Vec<String> = Vec::new();
        rask_ast::visit::walk_expr_pruned(body, &mut |e| {
            match &e.kind {
                ExprKind::Block(_)
                | ExprKind::Loop { .. }
                | ExprKind::UsingBlock { .. }
                | ExprKind::Unsafe { .. }
                | ExprKind::Comptime { .. } => {
                    for stmt in Self::own_stmts(e) {
                        match &stmt.kind {
                            StmtKind::Assign { target, .. } => push(target, true, out),
                            StmtKind::For { mutate: true, iter, .. } => push(iter, true, out),
                            // A move into a new binding gives the value away.
                            StmtKind::Let { init, .. } | StmtKind::Mut { init, .. }
                                if matches!(init.kind, ExprKind::Ident(_) | ExprKind::Field { .. })
                                    && self.node_ty(&init.id).is_some_and(|t| !self.is_copy(t)) =>
                            {
                                push(init, true, out)
                            }
                            _ => {}
                        }
                    }
                }
                ExprKind::MethodCall { object, method, args, .. } => {
                    if self.is_mutate_self_method(object, method) || self.is_take_self_method(object, method) {
                        push(object, true, out);
                    }
                    // Giving a value away is the last write to it: the other
                    // side may be reading it as it goes.
                    let modes = self.method_param_modes(e.id, object, method);
                    for (i, a) in args.iter().enumerate() {
                        let takes = modes.as_ref().and_then(|m| m.get(i)) == Some(&ParamMode::Take);
                        if takes || matches!(a.mode, rask_ast::expr::ArgMode::Mutate | rask_ast::expr::ArgMode::Deleting) {
                            push(&a.expr, true, out);
                        }
                        // A closure handed on may be called there.
                        if let ExprKind::Ident(name) = &a.expr.kind {
                            if captured.contains(name) && self.closure_literals.contains_key(name) {
                                called.push(name.clone());
                            }
                        }
                    }
                }
                ExprKind::Call { func, args } => {
                    let takes = self.callee_take_params(func);
                    for (i, a) in args.iter().enumerate() {
                        let gives = takes.as_ref().and_then(|t| t.get(i)).copied().unwrap_or(false);
                        if gives || matches!(a.mode, rask_ast::expr::ArgMode::Mutate | rask_ast::expr::ArgMode::Deleting) {
                            push(&a.expr, true, out);
                        }
                        if let ExprKind::Ident(name) = &a.expr.kind {
                            if captured.contains(name) && self.closure_literals.contains_key(name) {
                                called.push(name.clone());
                            }
                        }
                    }
                    // A parameter's callers are checked for what they pass
                    // (B4).
                    if let ExprKind::Ident(name) = &func.kind {
                        if captured.contains(name) && !self.is_param_ref(func) {
                            called.push(name.clone());
                        }
                    }
                }
                // `with v[0] as e { e += 1 }` writes `v` through `e`.
                ExprKind::WithAs { bindings, body } => {
                    for b in bindings {
                        if self.body_writes_name(body, &b.name) {
                            push(&b.source, true, out);
                        }
                    }
                    for stmt in Self::own_stmts(e) {
                        match &stmt.kind {
                            StmtKind::Assign { target, .. } => push(target, true, out),
                            StmtKind::For { mutate: true, iter, .. } => push(iter, true, out),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            // The outermost place is the read; its parts aren't read apart
            // from it. An index's subscript is still its own read.
            if let Some((root, path)) = Self::side_place(e) {
                if captured.contains(&root) {
                    out.push(SideAccess { root, path, write: false, span: e.span });
                }
                if let ExprKind::Index { index, .. } = &e.kind {
                    let mut inner = Vec::new();
                    self.collect_side_accesses(index, locals, &mut inner, depth);
                    out.extend(inner);
                }
                return false;
            }
            true
        });
        // A closure value the block calls does what its body does. One whose
        // body this pass can't see (a function-typed parameter) might write
        // whatever it captured, so calling it counts as writing it.
        for name in called {
            // A declared function captures nothing; a parameter's callers are
            // checked for what they pass (B4).
            if self.named_fn_values.contains_key(&name) {
                continue;
            }
            match self.closure_literals.get(&name) {
                Some(lit) if depth < 8 => {
                    if let ExprKind::Closure { params, body: inner, .. } = &lit.kind {
                        let inner_locals: HashSet<String> = params.iter().map(|p| p.name.clone()).collect();
                        let mut inner_out = Vec::new();
                        self.collect_side_accesses(inner, &inner_locals, &mut inner_out, depth + 1);
                        let at = Self::first_use(body, &name).map(|e| e.span).unwrap_or(body.span);
                        out.extend(inner_out.into_iter().map(|a| SideAccess { span: at, ..a }));
                    }
                }
                Some(_) => {}
                None => {
                    if let Some(at) = Self::first_use(body, &name) {
                        out.push(SideAccess { root: name.clone(), path: Vec::new(), write: true, span: at.span });
                    }
                }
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

    fn paths_overlap(a: &[String], b: &[String]) -> bool {
        a.iter().zip(b).all(|(x, y)| x == y)
    }

    fn path_text(root: &str, path: &[String]) -> String {
        let mut s = root.to_string();
        for f in path {
            s.push('.');
            s.push_str(f);
        }
        s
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

    /// Names this statement list assigns to, including through the bodies that
    /// hang off a statement rather than off a block expression.
    fn assigned_in(stmts: &[Stmt], out: &mut Vec<String>) {
        for stmt in stmts {
            if let StmtKind::Assign { target, .. } = &stmt.kind {
                if let Some(root) = Self::assign_root(target) {
                    out.push(root);
                }
            }
            match &stmt.kind {
                StmtKind::While { body, .. }
                | StmtKind::WhileLet { body, .. }
                | StmtKind::Loop { body, .. }
                | StmtKind::For { body, .. }
                | StmtKind::ComptimeFor { body, .. }
                | StmtKind::Comptime(body) => Self::assigned_in(body, out),
                StmtKind::Ensure { body, else_handler } => {
                    Self::assigned_in(body, out);
                    if let Some((_, handler)) = else_handler {
                        Self::assigned_in(handler, out);
                    }
                }
                _ => {}
            }
        }
    }

    /// Which of a closure's captures its body writes.
    ///
    /// Intersecting with the captures is what makes the scan safe to keep
    /// flat: a name the body declares itself is not a capture, so a local
    /// `total` inside can't be mistaken for the outer one.
    fn written_captures(&self, body: &Expr, captures: &[String]) -> Vec<String> {
        let mut written: Vec<String> = Vec::new();
        rask_ast::visit::walk_expr(body, &mut |e| match &e.kind {
            // Every block expression anywhere below, so the assignments inside
            // an `if` arm or a nested closure are seen too.
            ExprKind::Block(stmts) => Self::assigned_in(stmts, &mut written),
            // `v.push(1)` writes `v` as surely as `v[0] = 1` does, and
            // `h.items.push(1)` writes `h`.
            ExprKind::MethodCall { object, method, .. } => {
                if self.is_mutate_self_method(object, method) {
                    if let Some(root) = Self::assign_root(object) {
                        written.push(root);
                    }
                }
            }
            _ => {}
        });
        captures
            .iter()
            .filter(|name| written.contains(name))
            .cloned()
            .collect()
    }

    /// The closure a `let`/`mut` statement binds, if it binds one that borrows
    /// its captures. A carrying closure moved them instead, and a use of the
    /// variable afterwards is already a use after move.
    fn closure_binding<'s>(&self, stmt: &'s Stmt) -> Option<(&'s String, &'s Expr)> {
        let (name, init) = match &stmt.kind {
            StmtKind::Let { name, init, .. } | StmtKind::Mut { name, init, .. } => (name, init),
            _ => return None,
        };
        if self.is_borrowing_closure(init) { Some((name, init)) } else { None }
    }

    /// MC2: report anything in this statement that reaches a variable a live
    /// closure is holding.
    fn check_mutable_capture_access(&mut self, stmt: &Stmt) {
        let touched = Self::names_in(stmt);
        // What a closure *this* statement binds would write, so the message can
        // say "captured again" only when that is what happened — a second
        // closure that merely reads the variable is still a conflict, but a
        // different sentence.
        let would_write = self.captures_a_statement_writes(stmt);

        let mut hit: Vec<(String, String, Span, bool)> = Vec::new();
        for capture in &self.mutable_captures {
            for name in &capture.vars {
                if touched.contains(name) {
                    hit.push((
                        name.clone(),
                        capture.holder.clone(),
                        capture.span,
                        would_write.contains(name),
                    ));
                }
            }
        }
        for (name, holder, captured_at, second_closure) in hit {
            self.errors.push(OwnershipError {
                kind: OwnershipErrorKind::MutableCaptureConflict {
                    name: name.clone(),
                    holder: holder.clone(),
                    captured_at,
                    second_closure,
                },
                span: stmt.span,
            });
            // One report per conflict. The second access to the same variable
            // is the same mistake, and a loop body would otherwise say it once
            // per statement.
            self.mutable_captures.retain(|c| c.holder != holder);
        }
    }

    /// The captures a closure bound by this statement writes, if it binds one.
    fn captures_a_statement_writes(&self, stmt: &Stmt) -> Vec<String> {
        let Some((_, closure)) = self.closure_binding(stmt) else { return Vec::new() };
        let ExprKind::Closure { params, body, .. } = &closure.kind else { return Vec::new() };
        let param_names: HashSet<String> = params.iter().map(|p| p.name.clone()).collect();
        let mut captures = Vec::new();
        self.collect_free_vars(body, &param_names, &mut captures);
        self.written_captures(body, &captures)
    }

    /// Record what a closure this statement binds holds, and retire the
    /// records whose closure has now seen its last use.
    fn register_mutable_capture(
        &mut self,
        stmt: &Stmt,
        index: usize,
        block_id: u32,
        last_mention: &HashMap<String, usize>,
    ) {
        if let Some((holder, closure)) = self.closure_binding(stmt) {
            let vars = self.captures_a_statement_writes(stmt);
            if !vars.is_empty() {
                self.mutable_captures.push(MutableCapture {
                    holder: holder.clone(),
                    vars,
                    span: closure.span,
                    dies_after: last_mention.get(holder).copied().unwrap_or(index),
                    block: block_id,
                });
            }
        }

        self.mutable_captures
            .retain(|c| !(c.block == block_id && c.dies_after <= index));
    }

    /// The calls that consume resource `name`, spelled for a fix: `drop(frame)`
    /// for a `Heap` box, else each public `take self` method in declaration
    /// order, with `…` standing in for any arguments (`responder.respond(…)`).
    ///
    /// All of them rather than one: a `Transaction` has `commit` and
    /// `rollback`, nothing in its declaration says which is the cleanup, and
    /// naming the wrong one in an `ensure` commits half-done work on every
    /// error exit. Private helpers (`Process.finish`) are left out.
    fn consume_calls(&self, name: &str) -> Vec<String> {
        if self.owned_bindings.contains(name) {
            return vec![format!("drop({})", name)];
        }
        let Some(id) = self.binding_types.get(name).and_then(|t| self.named_type_id(t)) else {
            return Vec::new();
        };
        let methods = match self.program.types.get(id) {
            Some(rask_types::TypeDef::Struct { methods, .. } | rask_types::TypeDef::Enum { methods, .. }) => methods,
            _ => return Vec::new(),
        };
        // A method from a narrower `extend` doesn't apply: `extend Vec<u8>`'s
        // `freeze` isn't a way to consume a `Vec<Conn>`.
        let args: Vec<String> = match self.binding_types.get(name) {
            Some(Type::Generic { args, .. }) => args
                .iter()
                .map(|a| match a {
                    rask_types::GenericArg::Type(t) => {
                        format!("{}", self.program.types.resolve_type_names(t))
                    }
                })
                .collect(),
            _ => Vec::new(),
        };
        let applies = |m: &&rask_types::MethodSig| {
            m.owner_patterns.iter().zip(&args).all(|(pat, arg)| {
                let pat = pat.to_string();
                is_type_param_name(&pat) || pat == *arg
            })
        };
        methods
            .iter()
            .filter(|m| m.self_param == rask_types::SelfParam::Take && m.is_public)
            .filter(applies)
            .map(|m| {
                let args = if m.params.is_empty() { "" } else { "…" };
                format!("{}.{}({})", name, m.name, args)
            })
            .collect()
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
        self.check_lent_value_taken(arg_expr, sink.unwrap_or("this call"));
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
        self.check_watch_definite(0, span);
        self.check_mutate_params_refilled(span);
    }

    /// `try` is a way out of the function, so a resource still open when one
    /// runs leaks whenever that call fails.
    ///
    /// ```text
    /// let file = try File.open(path)
    /// let header = try file.read_header()   // `file` leaks on failure
    /// ```
    ///
    /// The happy path closes it, which is why this is invisible in testing. The
    /// answer is the one `ensure` exists for: commit the cleanup at the point of
    /// acquisition and every exit runs it, `try` included. Consuming explicitly
    /// later cancels it (L6), so the happy path reads unchanged.
    ///
    /// Only bindings still owed and not yet committed. An ensured one is
    /// covered by definition, and one already consumed owes nothing.
    fn check_try_leaks_a_resource(&mut self, span: Span) {
        let open: Vec<(String, Span)> = self
            .uncommitted_linears()
            .into_iter()
            .map(|n| {
                let at = self.resource_acquired_at.get(&n).copied().unwrap_or(span);
                (n, at)
            })
            .collect();
        for (name, acquired_at) in open {
            if !self.exit_reported.insert(format!("try:{}", name)) {
                continue;
            }
            let consume = self.consume_calls(&name);
            self.errors.push(OwnershipError {
                kind: OwnershipErrorKind::ResourceLeaksOnTry { name, acquired_at, consume },
                span,
            });
        }
    }


    /// Linear bindings that still owe a consumption and haven't committed to
    /// one. Sorted, so a function with two of them reports in a stable order.
    ///
    /// Committed means either `ensure` (the consumption is scheduled) or gone
    /// (already moved or consumed). Both leave nothing for an abnormal exit to
    /// lose.
    fn uncommitted_linears(&self) -> Vec<String> {
        let mut open: Vec<String> = self
            .resource_bindings
            .iter()
            .filter(|n| !self.ensure_registered.contains(*n))
            .filter(|n| !matches!(self.bindings.get(*n), Some(BindingState::Moved { .. })))
            .cloned()
            .collect();
        open.sort();
        open
    }

    /// What each uncommitted linear still owes, as a count.
    ///
    /// A plain struct holding two resources owes one debt per field, and an
    /// `ensure` pays them one at a time — so "is it still on the list" can't
    /// tell the first of two `ensure`s from a statement that committed nothing.
    /// The count can.
    ///
    /// Paired with how many times the name was refilled, so a statement that
    /// consumed the value and put a new one in counts as the commitment.
    fn commit_state(&self) -> Vec<(String, usize, u32)> {
        self.uncommitted_linears()
            .into_iter()
            .map(|n| {
                let debts = self.resource_field_debts.get(&n).map_or(0, |d| d.len());
                let refills = self.refills.get(&n).copied().unwrap_or(0);
                (n, debts, refills)
            })
            .collect()
    }

    /// mem.linear/L7: nothing may stand between acquiring a linear value and
    /// committing its cleanup.
    ///
    /// ```text
    /// let file = try File.open(path)
    /// let limit = config.read_limit()   // panics here and `file` is gone
    /// ensure file.close()
    /// ```
    ///
    /// `try` was already refused in that window, because the error exit is
    /// written in the source and can be pointed at. A panic is the same leak
    /// through an exit nothing marks — any index, any overflow, any call — and
    /// Rask has no destructor to catch what falls out. So the rule is the
    /// window itself: the statement after an acquisition commits it, or the
    /// program doesn't build.
    ///
    /// One commitment per statement is enough. `let (a, b) = pair()` is allowed
    /// to take two statements to ensure both — each one shortens the window,
    /// and registration order stays acquisition order, which is what makes the
    /// LIFO teardown come out right.
    fn check_commit_window(
        &mut self,
        pending_before: &[(String, usize, u32)],
        errors_before: usize,
        stmt: &Stmt,
    ) {
        if pending_before.is_empty() {
            return;
        }
        // An `ensure` body is the cleanup, not a statement racing it. It runs at
        // scope exit, so a sibling resource still owed while it is being walked
        // is the ordinary state of a block with two `ensure`s in it.
        if self.ensure_at.is_some() {
            return;
        }
        // Leaving the scope is not standing in the window. L1 and the `try`
        // check own those paths and phrase it better.
        if matches!(
            stmt.kind,
            StmtKind::Return(_) | StmtKind::Break { .. } | StmtKind::Continue(_)
        ) {
            return;
        }
        let still = self.commit_state();
        let progressed = pending_before.iter().any(|(name, debts, refills)| {
            match still.iter().find(|(n, _, _)| n == name) {
                None => true,
                Some((_, now, now_refills)) => now < debts || now_refills != refills,
            }
        });
        if progressed {
            return;
        }
        // The `try` in this statement already said it, with the better message.
        if self.errors[errors_before..]
            .iter()
            .any(|e| matches!(e.kind, OwnershipErrorKind::ResourceLeaksOnTry { .. }))
        {
            return;
        }
        for (name, _, _) in pending_before {
            // A `take self` method is where its receiver gets consumed, so it
            // has no window to commit in (mem.linear/L7). What `self` holds is
            // still owed by the end — L1 covers that.
            if name == "self" {
                continue;
            }
            // A task borrowing this frame needs no `ensure`: a panic before
            // its join waits for it already (conc.async/S5), and an `ensure`
            // would be a second use of the handle.
            if self.borrowed_handles.contains(name) {
                continue;
            }
            if !self.exit_reported.insert(format!("commit:{}", name)) {
                continue;
            }
            let acquired_at = self
                .resource_acquired_at
                .get(name)
                .copied()
                .unwrap_or(stmt.span);
            // An `ensure` here was meant to be the commit. Saying "move the
            // ensure up" would point at the line already in the right place.
            let consume = self.consume_calls(name);
            let kind = if matches!(stmt.kind, StmtKind::Ensure { .. }) {
                OwnershipErrorKind::EnsureConsumesNothing { name: name.clone(), acquired_at, consume }
            } else {
                OwnershipErrorKind::ResourceCommitDeferred { name: name.clone(), acquired_at, consume }
            };
            self.errors.push(OwnershipError { kind, span: stmt.span });
        }
    }

    /// `break` and `continue` leave the loop body, so a resource the body
    /// acquired this turn dies there.
    ///
    /// ```text
    /// while i < 3 {
    ///     let c = Conn(id: i)
    ///     if i == 1 { break }      // `c` is never closed
    ///     c.close()
    /// }
    /// ```
    ///
    /// The closing brace is the only exit the check knew about, and on the
    /// path that breaks, control never reaches it. `return` had been taught
    /// this; the two jumps that leave a loop had not (#882).
    ///
    /// Only what the loop introduced. A resource acquired before the loop and
    /// closed after it is still owed at the `break` and is nobody's problem
    /// there — judging the whole set would report every one of those.
    fn check_loop_exit_obligations(&mut self, span: Span) {
        let Some(entered_with) = self.loop_entry_resources.last().cloned() else {
            return;
        };
        let mut names: Vec<String> = self
            .resource_bindings
            .iter()
            .filter(|n| !entered_with.contains(*n))
            .cloned()
            .collect();
        names.sort();
        self.check_resource_names(names, span);
    }

    /// End-of-arm for the resources a match arm's pattern introduced: L1 where
    /// the arm falls through, then off the books either way.
    ///
    /// A diverging arm is somebody else's problem — the `return` it ends on ran
    /// the exit checks already.
    fn close_arm_resources(&mut self, before: &HashSet<String>, terminal: bool, span: Span) {
        let introduced: Vec<String> = self
            .resource_bindings
            .iter()
            .filter(|n| !before.contains(*n))
            .cloned()
            .collect();
        for name in introduced {
            if !terminal {
                let consumed =
                    matches!(self.bindings.get(&name), Some(BindingState::Moved { .. }))
                        || self.ensure_registered.contains(&name);
                if !consumed {
                    self.errors.push(OwnershipError {
                        kind: OwnershipErrorKind::ResourceNotConsumed {
                            consume: self.consume_calls(&name),
                            name: name.clone(),
                        },
                        span,
                    });
                }
            }
            self.resource_bindings.remove(&name);
            self.ensure_registered.remove(&name);
            self.resource_acquired_at.remove(&name);
            self.resource_field_debts.remove(&name);
        }
    }

    /// Give a binding away: mark it moved, or refuse if it was only borrowed.
    ///
    /// A parameter without `take` is the caller's value on loan (PM1). Handing it
    /// to a `take` parameter or a `take self` method used to just overwrite the
    /// state with `Moved`, so the callee consumed something it didn't own and the
    /// caller was never told — a double-close for a `@resource`, and a use of a
    /// given-away value for anything else (#804).
    /// SL2/SL4: a scope-limited closure passed as an argument.
    ///
    /// Handed to a `take` parameter it escapes, and that's the error. Handed to
    /// a borrow the callee cannot keep it (PM6), so the only way it reaches the
    /// caller again is the return value — record the limit against the call, and
    /// whatever binds the result inherits it.
    fn check_closure_arg_escape(
        &mut self,
        call_id: rask_ast::NodeId,
        arg: &Expr,
        param_is_take: Option<bool>,
    ) {
        // The signature decides, and only the signature. This used to read
        // "trust the mode, unless no mode is in reach, in which case assume the
        // worst", which made a language rule mean different things depending on
        // what the compiler managed to look up. SL4 is read off the signature
        // at every call site.
        //
        // A callee with no mode in reach — a call through a closure variable —
        // is a call whose argument the callee cannot store either: it is a
        // Rask body, so PM6 binds it.
        let is_take = param_is_take.unwrap_or(false);
        let limit = self.carried_limit(arg).or_else(|| self.lent_local_limit(arg));
        let Some((borrow_block, name)) = limit else { return };
        // A `take` argument was given away, so it lends the result nothing.
        // Anything else would be the rule contradicting itself: SL4 says a
        // `take` argument contributes no limit, and recording one here made
        //
        //     let f = make_filter(tags)    // take tags: Vec<string>
        //     return f
        //
        // an escape, when `tags` is the closure's own and there is no borrow
        // left to outlive. The one thing still wrong at a `take` is handing
        // over a closure that is itself scope-limited: the callee keeps it and
        // the caller can't see where it goes (SL2).
        if is_take {
            // A limited result of another call handed straight on brings its
            // limit: `wrap(v.filter(p))` is still limited to `v`.
            if matches!(&arg.kind, ExprKind::Call { .. } | ExprKind::MethodCall { .. }) {
                self.record_call_limit(call_id, borrow_block);
                return;
            }
            if matches!(&arg.kind, ExprKind::Ident(n) if self.scope_limited_closures.contains_key(n))
                || self.is_borrowing_closure(arg)
            {
                self.errors.push(OwnershipError {
                    kind: OwnershipErrorKind::ScopeLimitedClosureEscapes {
                        name: name.clone(),
                        points_at: self
                            .limited_points_at
                            .get(&name)
                            .map(|(t, _)| t)
                            .or_else(|| self.closure_points_at.get(&arg.id))
                            .cloned(),
                    },
                    span: arg.span,
                });
                self.scope_limited_closures.remove(&name);
            }
            return;
        }
        self.record_call_limit(call_id, borrow_block);
    }

    /// SL4 for the receiver of a method call, which is an argument like any
    /// other. `v.filter(p)` lends `v` to a call that answers a closure, so the
    /// result is limited to `v` the same as `make_filter(v)` would be. A
    /// `take self` receiver was given away and lends nothing of its own, but a
    /// limited one brings its limit: `v.filter(p).take(2)` is still limited to
    /// `v`. A named limited sequence handed to an adapter is no escape — the
    /// adapter answers a sequence holding it, and the limit goes with that.
    fn check_receiver_limit(&mut self, call_id: rask_ast::NodeId, object: &Expr, lends: bool) {
        let limit = if lends {
            self.carried_limit(object).or_else(|| self.lent_local_limit(object))
        } else {
            self.carried_limit(object)
        };
        if let Some((block, _)) = limit {
            self.record_call_limit(call_id, block);
        }
    }

    /// The limit a value already has: a limited closure by name, a borrowing
    /// closure built here, or the result of a call that answered one.
    fn carried_limit(&self, expr: &Expr) -> Option<(u32, String)> {
        match &expr.kind {
            ExprKind::Ident(name) => self
                .scope_limited_closures
                .get(name)
                .map(|&(b, _)| (b, name.clone())),
            ExprKind::Closure { .. } if self.is_borrowing_closure(expr) => self
                .closure_scope_limits
                .get(&expr.id)
                .map(|&b| (b, "<closure>".to_string())),
            ExprKind::Call { .. } | ExprKind::MethodCall { .. } => self
                .closure_scope_limits
                .get(&expr.id)
                .map(|&b| (b, "<closure>".to_string())),
            _ => None,
        }
    }

    /// SL3: a plain local, or a part of one, lent to a call. The call may
    /// answer a closure built over it (`make_filter(tags)`,
    /// `w.items.filter(p)`), so the result is limited to the block that frees
    /// the storage it reads. A lent parameter needs no entry: it outlives the
    /// whole body already, and so does a view of one (`for v in vs`,
    /// `let items = b.items` over a parameter `b`).
    fn lent_local_limit(&self, expr: &Expr) -> Option<(u32, String)> {
        let name = match &expr.kind {
            ExprKind::Ident(name) => name.as_str(),
            _ => Self::projection_root(expr)?,
        };
        let read = matches!(expr.kind, ExprKind::Ident(_)).then_some(expr);
        if self.capture_is_copy(name, read) {
            return None;
        }
        let owner = self.storage_owner(name);
        self.frame_owned_block(&owner).map(|b| (b, name.to_string()))
    }

    /// The loop item `name` is, unless a later binding of the name hides it:
    /// `let v = …` inside `for v in vs` owns what it holds.
    fn loop_item(&self, name: &str) -> Option<&LoopItem> {
        self.borrowed_loop_items.get(name).filter(|item| item.decl == self.decl_id(name))
    }

    /// The variable whose storage `name` reads: `name` itself, or, for a view
    /// (a `for` item a collection lends, `let items = b.items`), the owner of
    /// what it views, followed through views of views.
    fn storage_owner(&self, name: &str) -> String {
        let mut cur = name.to_string();
        let mut seen = vec![cur.clone()];
        loop {
            let next = self
                .field_views
                .get(&cur)
                .filter(|v| v.decl == self.decl_id(&cur))
                .map(|v| v.root.clone())
                .or_else(|| self.loop_item(&cur).and_then(|item| item.root.clone()));
            match next {
                Some(n) if !seen.contains(&n) => {
                    seen.push(n.clone());
                    cur = n;
                }
                _ => return cur,
            }
        }
    }

    /// Only if the call hands a closure back. `apply(f, 10) -> i64` borrows
    /// the closure and answers a number — the number carries no borrow, and
    /// marking the call limited made `return n` on an `i64` read as a
    /// closure escaping.
    fn record_call_limit(&mut self, call_id: rask_ast::NodeId, block: u32) {
        if !self.call_answers_a_closure(call_id) {
            return;
        }
        let existing = self.closure_scope_limits.get(&call_id).copied();
        self.closure_scope_limits
            .insert(call_id, existing.map_or(block, |e| e.max(block)));
    }

    /// Does this call's result hold a closure, and so a borrow worth tracking?
    /// A struct, tuple or optional around one does too (SL5).
    fn call_answers_a_closure(&self, call_id: rask_ast::NodeId) -> bool {
        let Some(ty) = self.node_ty(&call_id) else { return false };
        return self.type_holds_callable(ty, &mut Vec::new());
    }

    /// A function value, or a sequence, which is one underneath. `Sequence`
    /// is declared as an empty struct, so its fields say nothing: it has to
    /// be known by name. Recognising only the unresolved spelling let every
    /// call answering a resolved `Sequence<T>` drop its limit (#2036).
    fn type_is_callable(&self, ty: &Type) -> bool {
        match ty {
            Type::Fn { .. } => true,
            Type::UnresolvedNamed(n) => {
                n.starts_with("func(") || n.starts_with('|') || n.starts_with("Sequence<")
            }
            Type::UnresolvedGeneric { .. } | Type::Generic { .. } | Type::Named(_) => {
                matches!(self.type_name_of(ty).as_deref(), Some("Sequence" | "SequenceMut"))
            }
            _ => false,
        }
    }

    fn declare(&mut self, name: String, block: u32, param: bool) {
        self.last_decl += 1;
        self.binding_decl_blocks.insert(name, Declared { block, param, id: self.last_decl });
    }

    /// Record that the current declaration of `name` holds a view link.
    fn mark_view(&mut self, name: &str, origin: ViewOrigin) {
        let Some(id) = self.decl_id(name) else { return };
        if self.view_decls.insert(id, origin.clone()).is_some() {
            return;
        }
        let (now_view, rest): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.link_writes).into_iter().partition(|(d, _, _)| *d == id);
        self.link_writes = rest;
        for (_, link, span) in now_view {
            self.report_view_write(link, origin.clone(), span);
        }
    }

    /// Where the view came from, when `init` is a bare name holding one.
    fn view_of(&self, init: &Expr) -> Option<ViewOrigin> {
        let ExprKind::Ident(src) = &init.kind else { return None };
        self.view_decls.get(&self.decl_id(src)?).cloned()
    }

    /// The declaration `name` refers to here.
    fn decl_id(&self, name: &str) -> Option<u32> {
        self.binding_decl_blocks.get(name).map(|d| d.id)
    }

    /// SL3: the block whose end frees `name`'s storage, when this frame owns
    /// it; `None` when it outlives the call.
    ///
    /// A lent parameter outlives it. The caller holds the value across the
    /// call and keeps holding it after — that's what `param: T` and
    /// `mutate param: T` mean (PM1, PM2) — so a closure built over one still
    /// points at something live when the function returns. `self` is the
    /// case the whole sequence surface rests on: `vec.filter(|u| u.active)`
    /// returns a `Sequence<T>` over a borrowed receiver.
    ///
    /// A local does not, and a `take` parameter does not either: the frame
    /// owns it, and frees it on the way out (block 0, the whole body).
    fn frame_owned_block(&self, name: &str) -> Option<u32> {
        let d = self.binding_decl_blocks.get(name)?;
        if !d.param {
            return Some(d.block);
        }
        (d.block == 0 && self.taken_params.contains(name)).then_some(0)
    }

    /// The block that declared `name`, when the body did; `None` for a
    /// parameter, which outlives the whole body. The innermost declaration in
    /// scope wins, so a `let k` shadowing parameter `k` is the body's.
    fn body_local_block(&self, name: &str) -> Option<u32> {
        self.binding_decl_blocks.get(name).filter(|d| !d.param).map(|d| d.block)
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
        if self.is_take_all(self.chain_source(iter)) {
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

    fn consume_binding(&mut self, name: &str, span: Span, sink: Option<&str>) {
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
            self.errors.push(OwnershipError {
                kind: OwnershipErrorKind::ConsumeConst {
                    name: name.to_string(),
                    sink: sink.map(str::to_string),
                },
                span,
            });
            return;
        }
        if let Some(&(declared_at, is_mutate)) = self.borrowed_params.get(name) {
            self.errors.push(OwnershipError {
                kind: OwnershipErrorKind::ConsumeBorrowedParam {
                    name: name.to_string(),
                    declared_at,
                    is_mutate,
                    sink: sink.map(str::to_string),
                    of_closure: self.closure_params.contains(name),
                },
                span,
            });
            return;
        }
        if let Some((matched_at, PartOf { from, held: true, .. })) = self.parts.get(name).cloned() {
            self.errors.push(OwnershipError {
                kind: OwnershipErrorKind::GiveAwayHeldPart {
                    name: name.to_string(),
                    from,
                    bound_at: matched_at,
                    sink: sink.map(str::to_string),
                },
                span,
            });
            return;
        }
        if let Some((matched_at, PartOf { from, .. })) = self.parts.get(name).cloned() {
            self.errors.push(OwnershipError {
                kind: OwnershipErrorKind::ConsumeBorrowedPart {
                    name: name.to_string(),
                    from,
                    matched_at,
                    sink: sink.map(str::to_string),
                },
                span,
            });
            return;
        }
        if let Some(LoopItem { span: loop_at, from, by_sequence, .. }) = self.loop_item(name).cloned() {
            self.errors.push(OwnershipError {
                kind: OwnershipErrorKind::ConsumeLoopItem {
                    name: name.to_string(),
                    from,
                    by_sequence,
                    loop_at,
                    sink: sink.map(str::to_string),
                },
                span,
            });
            return;
        }
        if let Some((with_at, from)) = self.borrowed_with.get(name).cloned() {
            self.errors.push(OwnershipError {
                kind: OwnershipErrorKind::ConsumeWithBinding {
                    name: name.to_string(),
                    from,
                    with_at,
                    sink: sink.map(str::to_string),
                },
                span,
            });
            return;
        }
        if let Some(&closure_at) = self.borrowed_captures.get(name) {
            let ty = self.binding_types.get(name);
            self.errors.push(OwnershipError {
                kind: OwnershipErrorKind::ConsumeBorrowedCapture {
                    name: name.to_string(),
                    closure_at,
                    ty: ty.map(|t| self.program.types.resolve_type_names(t).to_string()),
                    linear: ty.is_some_and(|t| self.program.types.is_linear_value(t)),
                },
                span,
            });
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
        if let Some(t) = self.instance_type(Self::strip_optional(ty)) {
            return self.program.types.is_linear_value(t);
        }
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
                let t = if let Some(t) = self.instance_type(a) {
                    t.clone()
                } else if !a.args().is_empty() {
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

    /// Why the field walk can't reach a resource inside this type — `None` when it
    /// can, i.e. the type is a plain struct with named fields. Every shape that
    /// holds values without giving them a field path is listed, so a type matching
    /// none of them is reported as unrecognised rather than joining the bucket in
    /// silence.
    fn opaque_resource_shape(&self, ty: &Type) -> Option<String> {
        if ty.as_option().is_some() {
            return Some("an optional".to_string());
        }
        if let Type::Tuple(_) = ty {
            return Some("a tuple".to_string());
        }
        if let Type::UnresolvedGeneric { name, args } = ty {
            if !args.is_empty() {
                let base = name;
                return Some(Self::container_shape(base));
            }
        }
        let args = match ty {
            Type::Generic { args, .. } => args.clone(),
            _ => Vec::new(),
        };
        let Some(id) = self.named_type_id(ty) else {
            return Some("a type the checker does not recognise".to_string());
        };
        let name = self.program.types.type_name(id);
        let base = name.as_str().to_string();
        if !args.is_empty() {
            return Some(Self::container_shape(&base));
        }
        match self.program.types.get(id) {
            Some(rask_types::TypeDef::Enum { .. }) => Some("an enum payload".to_string()),
            Some(rask_types::TypeDef::Union { .. }) => Some("a union member".to_string()),
            Some(rask_types::TypeDef::Struct { .. }) => None,
            _ => Some("a type the checker does not recognise".to_string()),
        }
    }

    fn container_shape(base: &str) -> String {
        match base {
            "Vec" => "a `Vec` element".to_string(),
            "Map" => "a `Map` entry".to_string(),
            "Set" => "a `Set` element".to_string(),
            other => format!("a `{}` payload", other),
        }
    }

    /// The type carries `@resource` itself, as opposed to merely containing one.
    fn is_directly_resource(&self, ty: &Type) -> bool {
        // By id, not by matching `Named`: the checker hands some types down by
        // name, and a stdlib call's `File` arrives as `UnresolvedNamed("File")`.
        let Some(id) = self.named_type_id(ty) else { return false };
        matches!(
            self.program.types.get(id),
            Some(rask_types::TypeDef::Struct { is_resource: true, .. })
        )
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

    /// `owner` given away or replaced while a part read out of it is live:
    /// the part would go on reading a box that's gone, and native printed
    /// garbage or segfaulted. Returns whether it reported.
    fn check_part_owner_kept(&mut self, owner: &Expr, operation: &str, span: Span, except: Option<Span>) -> bool {
        let Some((root, fields)) = Self::place_path(owner) else { return false };
        let shown = self.held_place(owner).unwrap_or_else(|| root.clone());
        self.report_part_owner_changed(&root, &fields, shown, operation, span, except)
    }

    fn report_part_owner_changed(
        &mut self,
        root: &str,
        fields: &[String],
        shown: String,
        operation: &str,
        span: Span,
        except: Option<Span>,
    ) -> bool {
        let Some((part, part_at, from)) = self.part_inside(root, fields, except) else { return false };
        self.errors.push(OwnershipError {
            kind: OwnershipErrorKind::PartOwnerChanged {
                owner: shown,
                operation: operation.to_string(),
                part,
                from,
                part_at,
            },
            span,
        });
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
                ensure_span: stmt.span,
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
        for (i, place, verdict) in hits {
            let w = self.ensure_watch[i].clone();
            self.watch_recorded.insert((w.ensure, w.name.clone()), self.watch_epoch);
            match verdict {
                WatchVerdict::Cancels => {
                    let entry = self.ensure_cancels.entry(at.id).or_default();
                    if !entry.contains(&w.ensure) {
                        entry.push(w.ensure);
                    }
                }
                WatchVerdict::Refused(why) => self.errors.push(OwnershipError {
                    kind: OwnershipErrorKind::EnsureReadsMoved { name: place, why, ensure_at: w.ensure_span },
                    span: at.span,
                }),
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
                Some(other) => WatchVerdict::Refused(EnsureHold::AlsoCleans(other.clone())),
            }),
            Some(path) if moved.starts_with(path) => {
                let subject = std::iter::once(w.name.clone()).chain(path.iter().cloned()).collect::<Vec<_>>().join(".");
                Some(WatchVerdict::Refused(EnsureHold::PartOf(subject)))
            }
            _ => w.reads.iter().any(|r| overlaps(r, moved)).then_some(WatchVerdict::Refused(EnsureHold::Reads)),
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

    /// C3/C4: at an exit, a binding a scheduled `ensure` names is consumed on
    /// every path here or on none. From `from` on in `ensure_watch`; a
    /// resource's own receiver is judged with the resource.
    fn check_watch_definite(&mut self, from: usize, span: Span) {
        let watched: Vec<EnsureWatch> = self.ensure_watch[from.min(self.ensure_watch.len())..].to_vec();
        for w in watched {
            // A field's cleanup is judged with its holder's debts.
            if w.subject.as_ref().is_none_or(|p| !p.is_empty()) || self.ensure_registered.contains(&w.name) {
                continue;
            }
            let Some(BindingState::MaybeMoved { at }) = self.bindings.get(&w.name) else { continue };
            let consumed_at = *at;
            if !self.exit_reported.insert(format!("ensure:{}", w.name)) {
                continue;
            }
            self.errors.push(OwnershipError {
                kind: OwnershipErrorKind::EnsureMaybeConsumed { name: w.name.clone(), ensure_at: w.ensure_span, consumed_at },
                span,
            });
        }
    }

    /// Register a resource as ensure-committed, recording where.
    fn register_ensure(&mut self, name: &str, ensure_span: Span) {
        self.ensure_registered.insert(name.to_string());
        self.ensure_spans.entry(name.to_string()).or_insert(ensure_span);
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

    /// At closure exit, report what the body owns and didn't consume.
    fn check_resource_consumption_in_closure(&mut self, span: Span, in_task: bool) {
        let mut names: Vec<String> = self.resource_bindings.iter().cloned().collect();
        names.sort();
        for name in names {
            // C4: an ensured resource consumed on some paths but not all is a
            // compile error — its cleanup can't be decided statically.
            if self.ensure_registered.contains(&name) {
                if let Some(BindingState::MaybeMoved { at }) = self.bindings.get(&name) {
                    let consumed_at = *at;
                    let ensure_at = self.ensure_spans.get(&name).copied().unwrap_or(span);
                    self.errors.push(OwnershipError {
                        kind: OwnershipErrorKind::EnsureMaybeConsumed {
                            name: name.clone(),
                            ensure_at,
                            consumed_at,
                        },
                        span,
                    });
                }
                continue;
            }
            if !matches!(self.bindings.get(&name), Some(BindingState::Moved { .. })) {
                // A `return` in a task block already said it, at the return.
                if in_task && self.exit_reported.contains(&name) {
                    continue;
                }
                self.errors.push(OwnershipError {
                    kind: OwnershipErrorKind::ResourceNotConsumedInClosure { name, in_task },
                    span,
                });
            }
        }
    }

    /// PM2: a `mutate` parameter is still there when the call returns, so one
    /// that was consumed has to have been replaced on every path.
    ///
    /// Consuming one is legitimate — `out.push(b.build()); b = StringBuilder.new()`
    /// is what exclusive access is for. Consuming it and putting nothing back is
    /// not: the caller reads a hole, and nothing checked for it (#815). A
    /// reassignment sets the binding back to `Owned`, so the state at exit is the
    /// whole test.
    fn check_mutate_params_refilled(&mut self, span: Span) {
        let mut names: Vec<(String, Span)> =
            self.mutate_params.iter().map(|(n, s)| (n.clone(), *s)).collect();
        names.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, declared_at) in names {
            // Every `return` runs this as well as the closing brace, so without a
            // dedupe one empty slot reports once per exit.
            if !self.exit_reported.insert(format!("mutate:{}", name)) {
                continue;
            }
            let (consumed_at, maybe) = match self.bindings.get(&name) {
                Some(BindingState::Moved { at }) => (*at, false),
                Some(BindingState::MaybeMoved { at }) => (*at, true),
                _ => continue,
            };
            self.errors.push(OwnershipError {
                kind: OwnershipErrorKind::MutateParamLeftEmpty {
                    name,
                    consumed_at,
                    declared_at,
                    maybe,
                },
                span,
            });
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
    fn consume_into_owner(&mut self, expr: &Expr, into: Sink) {
        if self.check_flow(expr, into, expr.span) {
            return;
        }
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
            let (clause, next) = (pair[0], pair[1]);
            for name in self.clause_bound_names(clause) {
                if !self.resource_bindings.contains(&name) || before.contains(&name) {
                    continue;
                }
                let type_name = self
                    .binding_types
                    .get(&name)
                    .map(|ty| format!("{}", self.program.types.display_type_names(ty)))
                    .unwrap_or_default();
                self.errors.push(OwnershipError {
                    kind: OwnershipErrorKind::ResourceBoundMidChain {
                        name: name.clone(),
                        type_name,
                        next_test: next.span,
                    },
                    span: clause.span,
                });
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
    fn check_present_binding_consumed(&mut self, name: &str, span: Span) {
        let consumed = matches!(self.bindings.get(name), Some(BindingState::Moved { .. }))
            || self.ensure_registered.contains(name);
        if !consumed {
            self.errors.push(OwnershipError {
                kind: OwnershipErrorKind::ResourceNotConsumed {
                    name: name.to_string(),
                    consume: self.consume_calls(name),
                },
                span,
            });
        }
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
            return;
        }
        if !self.is_directly_resource(ty) {
            if let Some(shape) = self.opaque_resource_shape(ty) {
                self.coarse_resources.insert(name.to_string(), shape);
            }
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
        if let Some(t) = self.instance_type(Self::strip_optional(ty)) {
            return Some(t.clone());
        }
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
            self.resource_field_debts.remove(root);
        }
        true
    }

    fn check_resource_consumption(&mut self, span: Span) {
        let names: Vec<String> = {
            let mut v: Vec<String> = self.resource_bindings.iter().cloned().collect();
            v.sort();
            v
        };
        self.check_resource_names(names, span);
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
    fn check_block_resources(&mut self, entered_with: &HashSet<String>, span: Span) {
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
        self.check_resource_names(names.clone(), span);
        // Judged, so the function-exit pass must not judge them again — by then
        // the state they were judged on is gone.
        for name in names {
            self.resource_bindings.remove(&name);
        }
    }

    fn check_resource_names(&mut self, names: Vec<String>, span: Span) {
        for name in names {
            if self.ensure_registered.contains(&name) {
                // C3/C4: ensure commits consumption. At scope exit the receiver
                // must be definitely consumed (ensure cancelled) or definitely
                // not (ensure runs) — never maybe. Maybe-consumed is a C4 error.
                if let Some(BindingState::MaybeMoved { at }) = self.bindings.get(&name) {
                    let consumed_at = *at;
                    let ensure_at = self.ensure_spans.get(&name).copied().unwrap_or(span);
                    self.errors.push(OwnershipError {
                        kind: OwnershipErrorKind::EnsureMaybeConsumed {
                            name: name.clone(),
                            ensure_at,
                            consumed_at,
                        },
                        span,
                    });
                }
                continue;
            }
            // Not registered with ensure: must be consumed (Moved) before exit.
            if !matches!(self.bindings.get(&name), Some(BindingState::Moved { .. })) {
                if !self.exit_reported.insert(name.clone()) {
                    continue;
                }
                // A holder that owes named fields is reported by field, so the
                // message points at what's actually still open rather than at a
                // binding with no `close()` of its own (#828).
                if let Some(debts) = self.resource_field_debts.get(&name) {
                    let mut paths: Vec<String> = debts
                        .iter()
                        .map(|d| format!("{}.{}", name, d.join(".")))
                        .collect();
                    paths.sort();
                    for path in paths {
                        self.errors.push(OwnershipError {
                            kind: OwnershipErrorKind::ResourceNotConsumed { name: path, consume: Vec::new() },
                            span,
                        });
                    }
                    continue;
                }
                let kind = if self.owned_bindings.contains(&name) {
                    OwnershipErrorKind::OwnedNotConsumed { name }
                } else if let Some(where_) = self.coarse_resources.get(&name).cloned() {
                    // The walk found a resource it had no field path to, so the
                    // obligation fell back to the whole binding. Saying which shape
                    // stopped it is what keeps that from reading like a bug.
                    OwnershipErrorKind::ResourceNotConsumedOpaque { name, where_ }
                } else {
                    let consume = self.consume_calls(&name);
                    OwnershipErrorKind::ResourceNotConsumed { name, consume }
                };
                self.errors.push(OwnershipError { kind, span });
            }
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

/// What a sequence terminal keeps of the items it's handed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Terminal {
    /// Every one (`to_vec`, `reduce`).
    KeepsAll,
    /// The one it answers with (`find`, `max_by_key`).
    Picks,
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

/// The statements of a declaration's bodies: a function's, each method's, a
/// test's or a benchmark's.
fn decl_body(decl: &Decl) -> Vec<&Stmt> {
    match &decl.kind {
        DeclKind::Fn(f) => f.body.iter().collect(),
        DeclKind::Impl(i) => i.methods.iter().flat_map(|m| m.body.iter()).collect(),
        DeclKind::Struct(s) => s.methods.iter().flat_map(|m| m.body.iter()).collect(),
        DeclKind::Enum(e) => e.methods.iter().flat_map(|m| m.body.iter()).collect(),
        DeclKind::Test(t) => t.body.iter().collect(),
        DeclKind::Benchmark(b) => b.body.iter().collect(),
        _ => Vec::new(),
    }
}

/// Generic bodies the program declares, keyed by (type a method is on, name):
/// the body, and the header of the type it's declared on.
type GenericBodies<'d> = HashMap<(Option<String>, String), (&'d FnDecl, Option<TypeExpr>)>;

/// Every generic function and method body in `decls`, keyed by owner and name.
fn generic_bodies(decls: &[Decl]) -> GenericBodies<'_> {
    let mut generic_fns: GenericBodies = HashMap::new();
    for d in decls {
        match &d.kind {
            DeclKind::Fn(f) if !f.type_params.is_empty() => {
                generic_fns.insert((None, f.name.clone()), (f, None));
            }
            DeclKind::Impl(i) => {
                let Some(ty) = i.target_ty.name() else { continue };
                let header_generic = !i.target_ty.args().is_empty();
                for m in &i.methods {
                    if header_generic || !m.type_params.is_empty() {
                        generic_fns.insert(
                            (Some(ty.clone()), m.name.clone()),
                            (m, Some(i.target_ty.clone())),
                        );
                    }
                }
            }
            DeclKind::Struct(st) => {
                for m in &st.methods {
                    if !st.type_params.is_empty() || !m.type_params.is_empty() {
                        generic_fns.insert(
                            (Some(st.name.clone()), m.name.clone()),
                            (m, Some(owner_header(&st.name, &st.type_params))),
                        );
                    }
                }
            }
            DeclKind::Enum(en) => {
                for m in &en.methods {
                    if !en.type_params.is_empty() || !m.type_params.is_empty() {
                        generic_fns.insert(
                            (Some(en.name.clone()), m.name.clone()),
                            (m, Some(owner_header(&en.name, &en.type_params))),
                        );
                    }
                }
            }
            _ => {}
        }
    }
    generic_fns
}

/// How a re-checked body is named to the reader: `forget`, `Holder.drop_it`.
fn callee_label(job: &InstanceJob) -> String {
    job.chain.last().cloned().unwrap_or_else(|| job.func.name.clone())
}

/// A type declaration's own header as a written type: `Holder<T>`.
fn owner_header(name: &str, params: &[rask_ast::decl::TypeParam]) -> TypeExpr {
    if params.is_empty() {
        return TypeExpr::named(name);
    }
    TypeExpr::generic(name, params.iter().map(|p| TypeExpr::named(&p.name)).collect())
}

/// `T = Conn, U = i64`, in parameter order by name so one instantiation always
/// renders the same.
fn render_subst(subst: &HashMap<String, Type>, program: &TypedProgram) -> String {
    let mut pairs: Vec<(&String, &Type)> = subst.iter().collect();
    pairs.sort_by(|a, b| a.0.cmp(b.0));
    pairs
        .iter()
        .map(|(p, t)| format!("{} = {}", p, program.types.resolve_type_names(t)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Every `Name<Args…>` reachable inside a type, including nested ones.
/// Does `ty` name one of `params`?
fn mentions_param(ty: &Type, params: &[String]) -> bool {
    use rask_types::GenericArg;
    let go = |t: &Type| mentions_param(t, params);
    let args = |args: &[GenericArg]| args.iter().any(|a| matches!(a, GenericArg::Type(t) if go(t)));
    match ty {
        Type::UnresolvedNamed(name) => params.iter().any(|p| p == name),
        Type::Generic { args: a, .. } | Type::UnresolvedGeneric { args: a, .. } => args(a),
        Type::Result { ok, err } => go(ok) || go(err),
        Type::Array { elem, .. } | Type::RawPtr(elem) | Type::SimdVector { elem, .. } => go(elem),
        Type::Tuple(elems) | Type::Union(elems) => elems.iter().any(go),
        Type::Fn { params: ps, ret } => ps.iter().any(|p| go(&p.ty)) || go(ret),
        _ => false,
    }
}

fn collect_generic_instances(
    ty: &Type,
    out: &mut Vec<(rask_types::TypeId, Vec<rask_types::GenericArg>)>,
) {
    use rask_types::GenericArg;
    match ty {
        Type::Generic { base, args } => {
            out.push((*base, args.clone()));
            for a in args {
                if let GenericArg::Type(t) = a {
                    collect_generic_instances(t, out);
                }
            }
        }
        Type::UnresolvedGeneric { args, .. } => {
            for a in args {
                if let GenericArg::Type(t) = a {
                    collect_generic_instances(t, out);
                }
            }
        }
        Type::Result { ok, err } => {
            collect_generic_instances(ok, out);
            collect_generic_instances(err, out);
        }
        Type::Array { elem, .. } => collect_generic_instances(elem, out),
        Type::RawPtr(inner) => collect_generic_instances(inner, out),
        Type::Tuple(elems) | Type::Union(elems) => {
            for e in elems {
                collect_generic_instances(e, out);
            }
        }
        Type::Fn { params, ret } => {
            for p in params {
                collect_generic_instances(&p.ty, out);
            }
            collect_generic_instances(ret, out);
        }
        _ => {}
    }
}

/// Replace a generic struct's type parameters with the instantiation's
/// arguments. Parameters reach here as `UnresolvedNamed("T")` — the checker
/// never resolves them to a TypeId because there's nothing to resolve to.
fn substitute_params(ty: &Type, subst: &HashMap<&str, &Type>) -> Type {
    use rask_types::GenericArg;
    match ty {
        Type::UnresolvedNamed(name) => match subst.get(name.as_str()) {
            Some(t) => (*t).clone(),
            None => ty.clone(),
        },
        Type::Result { ok, err } => Type::Result {
            ok: Box::new(substitute_params(ok, subst)),
            err: Box::new(substitute_params(err, subst)),
        },
        Type::Array { elem, len } => Type::Array {
            elem: Box::new(substitute_params(elem, subst)),
            len: len.map(|t| substitute_params(t, subst)),
        },
        Type::RawPtr(inner) => Type::RawPtr(Box::new(substitute_params(inner, subst))),
        Type::Tuple(elems) => {
            Type::Tuple(elems.iter().map(|e| substitute_params(e, subst)).collect())
        }
        Type::Generic { base, args } => Type::Generic {
            base: *base,
            args: args
                .iter()
                .map(|a| match a {
                    GenericArg::Type(t) => {
                        GenericArg::Type(Box::new(substitute_params(t, subst)))
                    }
                })
                .collect(),
        },
        _ => ty.clone(),
    }
}

/// A parameter declared as `Link<T>`.
fn is_written_link(ty: &Option<TypeExpr>) -> bool {
    ty.as_ref().is_some_and(|t| t.name().as_deref() == Some("Link") && !t.args().is_empty())
}

/// PC1: a single uppercase letter names a type parameter.
fn is_type_param_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!((chars.next(), chars.next()), (Some(c), None) if c.is_ascii_uppercase())
}

