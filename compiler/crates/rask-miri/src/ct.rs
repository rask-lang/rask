// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Running at compile time: the limits comptime code runs under (CT29, CT35)
//! and the C calls it may make (CT7).
//!
//! The state lives in a thread-local for the length of one `call_comptime`.
//! Outside one, every check is a single null test.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;

/// What comptime code may do with a C function.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Allowed {
    Call,
    /// Return zeroes without calling: printing at comptime does nothing.
    Skip,
    Deny,
}

/// The limits for one comptime run.
pub struct Limits<'a> {
    /// Backward branches (CT35). Runaway recursion is the depth limit's.
    pub quota: usize,
    /// Interpreted frames deep (CT29).
    pub max_depth: usize,
    /// What a C function, by its symbol, may do.
    pub allow: &'a dyn Fn(&str) -> Allowed,
}

/// Why a comptime run stopped early.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// A Rask panic: its message, and the interpreted frames it unwound
    /// through, innermost first. `forced` is set when it was `!` on a value
    /// that wasn't there, read from the runtime call, not from the text.
    Panic { message: String, trace: Vec<Frame>, forced: Option<Forced> },
    /// Past the branch quota, which was this.
    Quota(usize),
    /// Past the depth limit, which was this.
    Depth(usize),
    /// A call comptime code may not make; the C symbol.
    Forbidden(String),
    /// Something the interpreter can't do, or a fault the native code would
    /// have died of.
    Fault(String),
}

/// What `!` found instead of a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Forced {
    /// An error, with its `message()` when the error type has one.
    Error(Option<String>),
    /// `none`.
    Absent,
}

/// One interpreted frame a panic left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// The function, by its name in the program.
    pub function: String,
    /// The call it was making when the panic came through, if codegen
    /// gave that call a place.
    pub at: Option<rask_ast::Span>,
}

pub(crate) struct State {
    quota: usize,
    used: Cell<usize>,
    depth: Cell<usize>,
    max_depth: usize,
    allow: *const (dyn Fn(&str) -> Allowed + 'static),
    /// (function index, `SourceLoc` bits) of each frame a panic unwound.
    trace: RefCell<Vec<(usize, u32)>>,
    /// What `!` found, when the panic under way is one.
    forced: RefCell<Option<Forced>>,
}

thread_local! {
    static ACTIVE: Cell<*const State> = const { Cell::new(std::ptr::null()) };
}

fn with<R>(f: impl FnOnce(&State) -> R) -> Option<R> {
    let s = ACTIVE.with(Cell::get);
    // SAFETY: set only while `run` holds the state on its frame.
    (!s.is_null()).then(|| f(unsafe { &*s }))
}

pub(crate) fn active() -> bool {
    ACTIVE.with(|a| !a.get().is_null())
}

/// Count one backward branch against the quota.
#[inline]
pub(crate) fn tick() -> Result<(), usize> {
    with(|s| {
        let n = s.used.get() + 1;
        s.used.set(n);
        if n > s.quota { Err(s.quota) } else { Ok(()) }
    })
    .unwrap_or(Ok(()))
}

/// Enter an interpreted frame; `leave` pairs with every `Ok`.
#[inline]
pub(crate) fn enter() -> Result<(), usize> {
    with(|s| {
        let d = s.depth.get() + 1;
        if d > s.max_depth {
            return Err(s.max_depth);
        }
        s.depth.set(d);
        Ok(())
    })
    .unwrap_or(Ok(()))
}

#[inline]
pub(crate) fn leave() {
    with(|s| s.depth.set(s.depth.get() - 1));
}

/// Note that a panic unwound through function `idx` at the call with
/// `SourceLoc` `loc`.
#[inline]
pub(crate) fn unwound(idx: usize, loc: u32) {
    with(|s| s.trace.borrow_mut().push((idx, loc)));
}

/// The frames noted since the run began, innermost first.
pub(crate) fn take_trace() -> Vec<(usize, u32)> {
    with(|s| std::mem::take(&mut *s.trace.borrow_mut())).unwrap_or_default()
}

/// Note that the panic about to start is `!` finding `what`.
pub(crate) fn note_forced(what: Forced) {
    with(|s| *s.forced.borrow_mut() = Some(what));
}

/// What `!` found, if the panic that stopped the run was one.
pub(crate) fn take_forced() -> Option<Forced> {
    with(|s| s.forced.borrow_mut().take()).flatten()
}

/// What comptime code may do with C function `name`; `Call` outside comptime.
pub(crate) fn allowed(name: &str) -> Allowed {
    // SAFETY: the policy outlives the run that set the state.
    with(|s| unsafe { (*s.allow)(name) }).unwrap_or(Allowed::Call)
}

extern "C" {
    fn rask_unwind_head() -> *mut c_void;
    fn rask_ensure_stack_set(head: *mut c_void);
    fn rask_access_stack_take() -> *mut c_void;
    fn rask_access_stack_set(head: *mut c_void);
}

/// Run `f` under `limits`. Comptime runs don't nest.
pub(crate) fn run<R>(limits: &Limits<'_>, f: impl FnOnce() -> R) -> R {
    assert!(!active(), "comptime runs don't nest");
    // SAFETY: the lifetime is erased only for as long as `state` is
    // installed, which ends before `limits` can go.
    let allow: *const (dyn Fn(&str) -> Allowed + 'static) = unsafe { std::mem::transmute(limits.allow) };
    let state = State { quota: limits.quota, used: Cell::new(0), depth: Cell::new(0), max_depth: limits.max_depth, allow, trace: RefCell::new(Vec::new()), forced: RefCell::new(None) };
    // A run stopped by its quota leaves the records and held accesses of the
    // frames it abandoned; they point into memory that's gone, so they are
    // dropped, not run.
    // SAFETY: reading and restoring this thread's runtime stacks.
    let (unwind, access) = unsafe {
        let access = rask_access_stack_take();
        rask_access_stack_set(access);
        (rask_unwind_head(), access)
    };
    struct Reset(*mut c_void, *mut c_void);
    impl Drop for Reset {
        fn drop(&mut self) {
            ACTIVE.with(|a| a.set(std::ptr::null()));
            // SAFETY: the heads noted before the run, still valid below it.
            unsafe {
                rask_ensure_stack_set(self.0);
                rask_access_stack_set(self.1);
            }
        }
    }
    let _reset = Reset(unwind, access);
    ACTIVE.with(|a| a.set(&state));
    f()
}
