// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Allocation tracking for a program `run_main` runs. Every block the
//! runtime allocates is recorded with the line of Rask that asked for it, so
//! a double free, a read or write of a freed block, and a block still held at
//! exit are each reported by where they happened.
//!
//! A freed block isn't handed back at once. It is filled with `POISON` and
//! kept, up to `QUARANTINE_BYTES` with the oldest released first, so freeing
//! it again is recognized and touching it is caught: an interpreted load
//! that reads poison, or a store over poison, looks the address up. C
//! runtime code touching a freed block isn't checked; it reads poison.
//!
//! A line is the innermost interpreted call in the user's files: a block
//! `Vec.push` grows is charged to the line that pushed.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard, OnceLock};

use rask_ast::Span;

use crate::{frames, Program};

const POISON: u8 = 0xDB;
const QUARANTINE_BYTES: usize = 64 << 20;

static PROGRAM: OnceLock<&'static Program> = OnceLock::new();
static ON: AtomicBool = AtomicBool::new(false);
static HEAP: LazyLock<Mutex<Heap>> = LazyLock::new(Mutex::default);

thread_local! {
    /// (function, `SourceLoc`) of each interpreted call in progress on this
    /// thread, outermost first.
    static CALLS: RefCell<Vec<(u32, u32)>> = const { RefCell::new(Vec::new()) };
}

/// This thread's call stack, taken out for a fiber switch (`crate::fibers`).
#[cfg(target_arch = "wasm64")]
pub(crate) fn take_state() -> Vec<(u32, u32)> {
    CALLS.with(|c| std::mem::take(&mut *c.borrow_mut()))
}

#[cfg(target_arch = "wasm64")]
pub(crate) fn put_state(calls: Vec<(u32, u32)>) {
    CALLS.with(|c| *c.borrow_mut() = calls);
}

struct Block {
    size: usize,
    site: Option<Span>,
}

#[derive(Clone, Copy)]
struct Freed {
    size: usize,
    allocated: Option<Span>,
    freed: Option<Span>,
}

#[derive(Default)]
struct Heap {
    live: HashMap<usize, Block>,
    freed: BTreeMap<usize, Freed>,
    order: VecDeque<usize>,
    freed_bytes: usize,
}

impl Heap {
    fn quarantine(&mut self, addr: usize, block: Block, site: Option<Span>) {
        // SAFETY: a live block of this size, ours until released below.
        unsafe { std::ptr::write_bytes(addr as *mut u8, POISON, block.size) };
        self.freed.insert(addr, Freed { size: block.size, allocated: block.site, freed: site });
        self.order.push_back(addr);
        self.freed_bytes += block.size;
        while self.freed_bytes > QUARANTINE_BYTES {
            let Some(old) = self.order.pop_front() else { break };
            if let Some(f) = self.freed.remove(&old) {
                self.freed_bytes -= f.size;
                // SAFETY: from malloc or posix_memalign, freed once, here.
                unsafe { crate::c::free(old as *mut c_void) };
            }
        }
    }

    /// The freed block `addr` falls in, with its start.
    fn freed_at(&self, addr: usize) -> Option<(usize, Freed)> {
        let (&start, &f) = self.freed.range(..=addr).next_back()?;
        (addr < start + f.size).then_some((start, f))
    }
}

fn heap() -> MutexGuard<'static, Heap> {
    HEAP.lock().unwrap_or_else(|e| e.into_inner())
}

/// Route the runtime's allocator through the tracker, for `program`.
pub(crate) fn install(program: &'static Program) {
    let _ = PROGRAM.set(program);
    ON.store(true, Ordering::Relaxed);
    let a = rask_runtime_sys::Allocator {
        alloc,
        realloc,
        free,
        alloc_aligned,
        live_blocks,
        report_leaks,
        ctx: std::ptr::null_mut(),
    };
    // SAFETY: before the runtime starts; `free` and `realloc` pass blocks
    // they don't know on to libc.
    unsafe { rask_runtime_sys::set_allocator(&a) };
}

#[inline]
pub(crate) fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Run `f`, a call function `idx` makes at `loc`, with the call recorded.
#[inline]
pub(crate) fn calling<R>(idx: usize, loc: u32, f: impl FnOnce() -> R) -> R {
    let record = push(idx, loc);
    let r = f();
    pop(record);
    r
}

/// Record a call function `idx` makes at `loc`, until `pop` gets what this
/// returns.
#[inline]
pub(crate) fn push(idx: usize, loc: u32) -> Option<usize> {
    if !on() {
        return None;
    }
    Some(CALLS.with(|c| {
        let mut c = c.borrow_mut();
        c.push((idx as u32, loc));
        c.len() - 1
    }))
}

#[inline]
pub(crate) fn pop(record: Option<usize>) {
    if let Some(depth) = record {
        CALLS.with(|c| c.borrow_mut().truncate(depth));
    }
}

/// The innermost place in the user's files `loc` of function `idx` stands
/// for: the place itself, or the call a function holding it was inlined at.
fn site_of(p: &'static Program, idx: usize, loc: u32) -> Option<Span> {
    let f = &p.funcs[idx];
    let sites = f.sites.get_or_init(|| {
        f.places
            .iter()
            .map(|&place| {
                frames(f, Some(place))
                    .into_iter()
                    .filter_map(|fr| fr.at)
                    .find(|s| p.sources.get(s.file_id).is_some())
            })
            .collect()
    });
    loc.checked_sub(1).and_then(|i| sites.get(i as usize)).copied().flatten()
}

/// Where this thread is in the user's code: `at`, else the innermost call.
fn here(at: Option<(usize, u32)>) -> Option<Span> {
    let p = PROGRAM.get()?;
    if let Some(s) = at.and_then(|(idx, loc)| site_of(p, idx, loc)) {
        return Some(s);
    }
    CALLS.with(|c| c.borrow().iter().rev().find_map(|&(idx, loc)| site_of(p, idx as usize, loc)))
}

fn line(site: Option<Span>) -> String {
    site.and_then(|s| PROGRAM.get()?.sources.locate(s))
        .map(|(file, line, _)| format!("{file}:{line}"))
        .unwrap_or_else(|| "a place with no source line".to_string())
}

fn record(ptr: *mut c_void, size: i64, site: Option<Span>) -> *mut c_void {
    if !ptr.is_null() {
        heap().live.insert(ptr as usize, Block { size: size as usize, site });
    }
    ptr
}

extern "C" fn alloc(size: i64, _: *mut c_void) -> *mut c_void {
    // SAFETY: plain malloc.
    record(unsafe { crate::c::malloc(size as usize) }, size, here(None))
}

extern "C" fn alloc_aligned(size: i64, align: i64, _: *mut c_void) -> *mut c_void {
    let mut ptr = std::ptr::null_mut();
    // SAFETY: `align` is a power of two past 16, as the runtime asks.
    if unsafe { crate::c::posix_memalign(&mut ptr, align as usize, size as usize) } != 0 {
        return std::ptr::null_mut();
    }
    record(ptr, size, here(None))
}

extern "C" fn realloc(ptr: *mut c_void, _old: i64, new_size: i64, ctx: *mut c_void) -> *mut c_void {
    if ptr.is_null() {
        return alloc(new_size, ctx);
    }
    let site = here(None);
    let mut h = heap();
    let addr = ptr as usize;
    if let Some(block) = h.live.remove(&addr) {
        // Moved every time, so a pointer kept into the old block is caught.
        // SAFETY: plain malloc.
        let fresh = unsafe { crate::c::malloc(new_size as usize) };
        if fresh.is_null() {
            h.live.insert(addr, block);
            return fresh;
        }
        // SAFETY: both blocks hold at least this many bytes.
        unsafe { std::ptr::copy_nonoverlapping(ptr as *const u8, fresh as *mut u8, block.size.min(new_size as usize)) };
        h.live.insert(fresh as usize, Block { size: new_size as usize, site });
        h.quarantine(addr, block, site);
        return fresh;
    }
    if let Some((start, f)) = h.freed_at(addr) {
        drop(h);
        misuse(&format!("realloc of a freed {}-byte block{}", f.size, inside(addr - start)), f, "reallocated", site);
    }
    // Allocated before tracking began.
    // SAFETY: a libc block nothing else holds.
    let fresh = unsafe { crate::c::realloc(ptr, new_size as usize) };
    drop(h);
    record(fresh, new_size, site)
}

extern "C" fn free(ptr: *mut c_void, _: *mut c_void) {
    if ptr.is_null() {
        return;
    }
    let site = here(None);
    let addr = ptr as usize;
    let mut h = heap();
    if let Some(block) = h.live.remove(&addr) {
        h.quarantine(addr, block, site);
        return;
    }
    if let Some((start, f)) = h.freed_at(addr) {
        drop(h);
        misuse(&format!("double free of a {}-byte block{}", f.size, inside(addr - start)), f, "freed again", site);
    }
    drop(h);
    // Allocated before tracking began.
    // SAFETY: a libc block the runtime is done with.
    unsafe { crate::c::free(ptr) };
}

/// Whether `v`, `bytes` wide, is all poison: worth looking up.
#[inline]
pub(crate) fn poisoned(v: u128, bytes: u32) -> bool {
    let all = u128::from_ne_bytes([POISON; 16]);
    let m = if bytes >= 16 { u128::MAX } else { (1u128 << (bytes * 8)) - 1 };
    v & m == all & m
}

/// An interpreted load or store of `bytes` at `addr`, at `loc` of function
/// `idx`, found poison: report it if the address is in a freed block.
#[cold]
pub(crate) fn touched(addr: usize, bytes: u32, write: bool, idx: usize, loc: u32) {
    let Some((start, f)) = heap().freed_at(addr) else { return };
    let what = if write { "write" } else { "read" };
    misuse(
        &format!("use after free: a {bytes}-byte {what} {} bytes into a freed {}-byte block", addr - start, f.size),
        f,
        what,
        here(Some((idx, loc))),
    );
}

/// Where in a block a pointer to it points, when not at the start.
fn inside(offset: usize) -> String {
    if offset == 0 { String::new() } else { format!(", {offset} bytes in") }
}

fn misuse(headline: &str, f: Freed, verb: &str, at: Option<Span>) -> ! {
    crate::c::eprint(&format!(
        "rask: {headline}\n  allocated at {}\n  freed at {}\n  {verb} at {}\n",
        line(f.allocated),
        line(f.freed),
        line(at)
    ));
    crate::c::abort_now()
}

extern "C" fn live_blocks(bytes: *mut i64, _: *mut c_void) -> i64 {
    let h = heap();
    // SAFETY: the runtime passes its own local.
    unsafe { *bytes = h.live.values().map(|b| b.size as i64).sum() };
    h.live.len() as i64
}

/// The blocks still live at exit, grouped by the line that allocated them,
/// most first.
extern "C" fn report_leaks(_: *mut c_void) {
    let h = heap();
    let mut groups: HashMap<String, (usize, usize)> = HashMap::new();
    for b in h.live.values() {
        let g = groups.entry(line(b.site)).or_default();
        g.0 += 1;
        g.1 += b.size;
    }
    drop(h);
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then_with(|| a.0.cmp(&b.0)));
    let mut text = "  still held, by the line that allocated it:\n".to_string();
    for (at, (count, bytes)) in groups {
        text += &format!("    {count} allocation{}, {bytes} bytes — {at}\n", if count == 1 { "" } else { "s" });
    }
    crate::c::eprint(&text);
}
