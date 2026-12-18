// SPDX-License-Identifier: (MIT OR Apache-2.0)

//! Runs a Rask program in-process by interpreting the Cranelift IR codegen
//! builds for it (`rask_codegen::ClifProgram`), over real memory, calling the
//! C runtime compiled into the compiler (`rask-runtime-sys`).
//!
//! It is the IR the native backend compiles, so the two agree by
//! construction: every MIR instruction reaches here through the same
//! lowering. What differs is only what the machine would do: instructions
//! are executed one at a time, and a call into C goes through libffi, or in
//! the playground build (wasm64) through a caller generated per signature
//! shape (`ffi`).
//!
//! Panics: a C call runs under `rask_panic_catch`, so a panic comes back as a
//! value instead of a `longjmp` over Rust frames. It travels up the
//! interpreted frames as `Trap::Panic`, each running the unwind records it
//! pushed, and is raised again (`rask_panic_rethrow`) where the interpreter
//! was entered from C.

mod c;
mod ct;
mod exec;
mod ffi;
#[cfg(target_arch = "wasm64")]
mod fibers;
mod load;
mod track;
pub mod memory;

use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CString};
use std::sync::{OnceLock, RwLock};

use cranelift_codegen::ir;

pub use ct::{Allowed, Frame, Limits, Stop};
pub use load::LoadError;

/// A loaded program. Leaked: C holds pointers into it (data, trampolines)
/// for as long as the process runs.
pub struct Program {
    funcs: Vec<Func>,
    data: Vec<DataAddr>,
    by_name: HashMap<String, usize>,
    data_by_name: HashMap<String, usize>,
    /// Trampoline code address → function index, so an indirect call
    /// through one is interpreted directly instead of through libffi.
    trampolines: RwLock<HashMap<usize, usize>>,
    /// The origin file table (`rask_origin_files`), for `set_origin_files`.
    origin_files: Option<(usize, u64)>,
    /// `dlopen` handles of the libraries loaded with the program, searched
    /// before the process for a C function.
    /// Always empty in the playground build, which loads no libraries.
    #[cfg_attr(target_arch = "wasm64", allow(dead_code))]
    libraries: Vec<usize>,
    /// The user's source files.
    sources: rask_ast::SourceMap,
}

struct Func {
    name: String,
    sig: ir::Signature,
    body: Option<ir::Function>,
    /// `SourceLoc` `n` of the body is `places[n - 1]`.
    places: Vec<rask_ast::Span>,
    /// The calls inlined into the body.
    inlined: Vec<rask_mir::InlineRegion>,
    /// For each `SourceLoc`, the innermost place in the user's files it
    /// stands for (`track::site_of`).
    sites: OnceLock<Vec<Option<rask_ast::Span>>>,
    decoded: OnceLock<Result<exec::Decoded, String>>,
    native: OnceLock<Result<ffi::NativeFn, String>>,
    trampoline: OnceLock<Result<usize, String>>,
}

#[derive(Clone)]
enum DataAddr {
    Addr(usize),
    /// Thread-local runtime data: the address is asked for on every read.
    Tls(String),
}

/// Why interpreted code stopped early.
pub(crate) enum Trap {
    /// A Rask panic: the message (malloc'd, owned) and whether it starts with
    /// its location.
    Panic { msg: *mut c_char, located: c_int },
    /// Something the interpreter can't do. Ends the process, or a comptime
    /// run.
    Fatal(String),
    /// A comptime limit or forbidden call (`ct`); never outside a comptime
    /// run.
    Stop(Stop),
}

impl Program {
    /// Interpret function `name` with no arguments, as C would call it.
    fn call_by_name(&'static self, name: &str) -> Result<(), Trap> {
        let Some(&idx) = self.by_name.get(name) else {
            return Ok(());
        };
        exec::call(self, idx, &[]).map(|_| ())
    }
}

/// Call `name`, a function taking and returning nothing, under `limits`,
/// in this process. Comptime code runs this way: nothing it does ends the
/// process, and what it leaves in memory (the program's constants) stays
/// for the caller to read.
pub fn call_comptime(program: &'static Program, name: &str, limits: &Limits<'_>) -> Result<(), Stop> {
    let idx = find(program, name)?;
    run(program, idx, &[], limits).map(|_| ())
}

/// Call `name`, a function from strings to a string, with `args`, under
/// `limits`, in this process. The toolchain runs Rask code this way: the
/// manifest loader and build scripts.
pub fn call_strings(program: &'static Program, name: &str, args: &[&str], limits: &Limits<'_>) -> Result<String, Stop> {
    use cranelift_codegen::ir::ArgumentPurpose;
    let idx = find(program, name)?;
    // A string result goes through the caller's memory, the first argument;
    // a string argument is the address of the caller's header.
    let sig = &program.funcs[idx].sig;
    let shaped = sig.returns.is_empty()
        && sig.params.len() == args.len() + 1
        && sig.params[0].purpose == ArgumentPurpose::StructReturn;
    if !shaped {
        return Err(Stop::Fault(format!("`{name}` doesn't take {} strings and return one", args.len())));
    }
    let mut out = [0u64; 2];
    let mut headers: Vec<[u64; 2]> = vec![[0; 2]; args.len()];
    for (h, a) in headers.iter_mut().zip(args) {
        // SAFETY: a 16-byte header the runtime fills from `a`'s bytes.
        unsafe { memory::rask_string_from_bytes(h.as_mut_ptr() as *mut c_void, a.as_ptr() as *const c_char, a.len() as i64) };
    }
    let mut raw = vec![out.as_mut_ptr() as u128];
    raw.extend(headers.iter_mut().map(|h| h.as_mut_ptr() as u128));
    let result = run(program, idx, &raw, limits);
    for h in &headers {
        // SAFETY: built above; the callee borrowed it.
        unsafe { memory::rask_string_free(h.as_ptr() as *const c_void) };
    }
    result?;
    // SAFETY: the call returned, so it wrote a live string to `out`, which
    // is ours to release.
    let text = String::from_utf8_lossy(unsafe { memory::string_bytes(out.as_ptr() as usize) }).into_owned();
    unsafe { memory::rask_string_free(out.as_ptr() as *const c_void) };
    Ok(text)
}

fn find(program: &'static Program, name: &str) -> Result<usize, Stop> {
    program.by_name.get(name).copied().ok_or_else(|| Stop::Fault(format!("no function `{name}` in the program")))
}

/// Interpret function `idx` with `args` under `limits`, a panic or a limit
/// coming back as a `Stop`.
fn run(program: &'static Program, idx: usize, args: &[u128], limits: &Limits<'_>) -> Result<Vec<u128>, Stop> {
    ct::run(limits, || match exec::call(program, idx, args) {
        Ok(v) => Ok(v),
        Err(Trap::Panic { msg, located }) => {
            // SAFETY: a malloc'd C string, owned here.
            let text = unsafe { std::ffi::CStr::from_ptr(msg) }.to_string_lossy().into_owned();
            unsafe { c::free(msg as *mut c_void) };
            let trace = ct::take_trace()
                .into_iter()
                .flat_map(|(idx, loc)| {
                    let f = &program.funcs[idx];
                    let at = loc.checked_sub(1).and_then(|i| f.places.get(i as usize)).copied();
                    frames(f, at)
                })
                .collect();
            Err(Stop::Panic { message: strip_location(text, located != 0), trace })
        }
        Err(Trap::Fatal(msg)) => Err(Stop::Fault(msg)),
        Err(Trap::Stop(stop)) => Err(stop),
    })
}

/// The frames a place in `f` stands for, innermost first: the functions
/// inlined around it, then `f` itself at the outermost inlined call.
///
/// A region is known by the callee's body, so a function inlined at two
/// calls in `f` names the first of them: the function is right, the call
/// may not be.
fn frames(f: &Func, at: Option<rask_ast::Span>) -> Vec<Frame> {
    let name = rask_codegen::program_fn_name(&f.name).to_string();
    let Some(at) = at else {
        return vec![Frame { function: name, at: None }];
    };
    let within = |outer: rask_ast::Span, s: rask_ast::Span| {
        outer.file_id == s.file_id && outer.start <= s.start && s.end <= outer.end && outer.end > 0
    };
    let mut around: Vec<&rask_mir::InlineRegion> = f.inlined.iter().filter(|r| within(r.callee_body_span, at)).collect();
    around.sort_by_key(|r| r.callee_body_span.end - r.callee_body_span.start);
    around.dedup_by_key(|r| r.callee_body_span);
    let mut out = Vec::new();
    let mut here = at;
    for r in around {
        out.push(Frame { function: r.callee_name.clone(), at: Some(here) });
        here = r.call_site;
    }
    out.push(Frame { function: name, at: Some(here) });
    out
}

/// A located panic's text is `file:line: message` (`rask_panic_at`); the
/// file can hold colons, the line can't. The trace says where instead.
fn strip_location(text: String, located: bool) -> String {
    if located {
        let bytes = text.as_bytes();
        for (i, _) in text.match_indices(':') {
            let digits = bytes[i + 1..].iter().take_while(|b| b.is_ascii_digit()).count();
            if digits > 0 && text[i + 1 + digits..].starts_with(": ") {
                return text[i + 3 + digits..].to_string();
            }
        }
    }
    text
}

/// The address of data object `name` in a loaded program, to read what a
/// comptime run left there.
pub fn data_addr(program: &'static Program, name: &str) -> Option<usize> {
    program.data_by_name.get(name).and_then(|&i| match program.data[i] {
        DataAddr::Addr(a) => Some(a),
        DataAddr::Tls(_) => None,
    })
}

/// Load `program`, ready to run, with `libraries`: shared libraries its C
/// calls may land in, searched in order before the process.
pub fn load(program: rask_codegen::ClifProgram, libraries: &[&std::path::Path]) -> Result<&'static Program, LoadError> {
    load::load(program, libraries)
}

/// Raise `trap` where C entered the interpreter: a panic continues as if
/// native code had raised it here; anything else ends the process.
///
/// # Safety
/// Nothing on the caller's Rust frame may need dropping: a panic `longjmp`s.
pub(crate) unsafe fn raise(trap: Trap) -> ! {
    match trap {
        Trap::Panic { msg, located } => ffi::rask_panic_rethrow(msg, located),
        // Under a C call the interpreter made, the trap rides a panic out to
        // that call, which hands it on as itself.
        other if ffi::under_catch() => ffi::smuggle(other),
        Trap::Fatal(msg) => fatal(&msg),
        Trap::Stop(stop) => fatal(&format!("a comptime stop outside comptime: {stop:?}")),
    }
}

fn fatal(msg: &str) -> ! {
    c::eprint(&format!("error: interpreter: {msg}\n"));
    c::exit_with(70)
}

extern "C" fn entry_main(ctx: *mut c_void) {
    entry(ctx, "rask_main");
}

extern "C" fn entry_const_free(ctx: *mut c_void) {
    entry(ctx, "rask_const_free");
}

fn entry(ctx: *mut c_void, name: &str) {
    // SAFETY: `run_main` passes its `&'static Program` as `ctx`.
    let program: &'static Program = unsafe { &*(ctx as *const Program) };
    if let Err(trap) = program.call_by_name(name) {
        // SAFETY: no locals here need dropping.
        unsafe { raise(trap) }
    }
}

/// Run `program`'s `main` the way a native binary runs it, with `args` as
/// argv (`args[0]` is the program's name). Returns the exit status; a panic
/// or `exit` ends the process.
pub fn run_main(program: &'static Program, args: &[String]) -> i32 {
    track::install(program);
    if let Some((table, count)) = program.origin_files {
        // SAFETY: the table lives as long as the leaked program.
        unsafe { rask_runtime_sys::set_origin_files(table as *const *const c_char, count) };
    }
    rask_runtime_sys::set_entry(rask_runtime_sys::Entry {
        main: entry_main,
        const_free: entry_const_free,
        ctx: program as *const Program as *mut c_void,
    });
    let argv: Vec<CString> = args
        .iter()
        .map(|a| CString::new(a.as_str()).unwrap_or_else(|_| CString::new("?").unwrap()))
        .collect();
    start_main(argv)
}

#[cfg(not(target_arch = "wasm64"))]
fn start_main(argv: Vec<CString>) -> i32 {
    // SAFETY: before the runtime starts anything.
    unsafe { rask_runtime_sys::set_stack_scale(STACK_SCALE) };
    // The program's main thread too: run it on one with a scaled stack.
    let main = std::thread::Builder::new()
        .name("main".to_string())
        .stack_size(main_stack_bytes() * STACK_SCALE)
        .spawn(move || {
            let ptrs: Vec<*const c_char> = argv.iter().map(|a| a.as_ptr()).collect();
            // SAFETY: once per process (the CLI runs one program), entry set above.
            unsafe { rask_runtime_sys::run_main(&ptrs) }
        });
    match main.map(|t| t.join()) {
        Ok(Ok(status)) => status,
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(e) => {
            eprintln!("rask: could not start the program's main thread: {e}");
            101
        }
    }
}

/// The playground has one thread, whose stack the page set; Rask threads are
/// fibers on it.
#[cfg(target_arch = "wasm64")]
fn start_main(argv: Vec<CString>) -> i32 {
    fibers::install();
    let ptrs: Vec<*const c_char> = argv.iter().map(|a| a.as_ptr()).collect();
    // SAFETY: once per instance (the page makes a fresh one per run), entry set.
    unsafe { rask_runtime_sys::run_main(&ptrs) }
}

/// How many times the native stack an interpreted program gets. Each Rask
/// call costs the interpreter about 1 KiB of its own stack, where a native
/// frame is tens of bytes; at 32× a recursion native finishes doesn't run out
/// here. The stacks are reserved address space, touched only as used.
#[cfg(not(target_arch = "wasm64"))]
const STACK_SCALE: usize = 32;

/// The size a native program's main thread gets.
#[cfg(not(target_arch = "wasm64"))]
fn main_stack_bytes() -> usize {
    const DEFAULT: usize = 8 << 20;
    let mut rl = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: fills `rl`.
    if unsafe { libc::getrlimit(libc::RLIMIT_STACK, &mut rl) } != 0 || rl.rlim_cur == libc::RLIM_INFINITY {
        return DEFAULT;
    }
    (rl.rlim_cur as usize).clamp(1 << 20, 64 << 20)
}

/// Run `program`'s `main` in a child process, as a native binary would run,
/// and collect what it printed. `args[0]` is the program's name; `env` is
/// added to the child's environment.
///
/// The child is a `fork` of this process, so a crash, `exit` or leaked lock
/// in the program ends only the child. Forking is only sound while this
/// process has one thread, which the CLI guarantees by calling this from the
/// main thread before it starts any.
#[cfg(not(target_arch = "wasm64"))]
pub fn output(program: &'static Program, args: &[String], env: &[(&str, &str)]) -> std::io::Result<std::process::Output> {
    use std::io::Read;
    use std::os::fd::FromRawFd;
    use std::os::unix::process::ExitStatusExt;

    if let Ok(tasks) = std::fs::read_dir("/proc/self/task") {
        if tasks.count() > 1 {
            return Err(std::io::Error::other("running a program in a child needs a single-threaded process"));
        }
    }
    let env: Vec<(CString, CString)> = env
        .iter()
        .map(|(k, v)| (CString::new(*k).unwrap_or_default(), CString::new(*v).unwrap_or_default()))
        .collect();
    let mut out = [0 as c_int; 2];
    let mut err = [0 as c_int; 2];
    // SAFETY: plain pipe/fork; the child only touches its own copies.
    unsafe {
        if libc::pipe(out.as_mut_ptr()) != 0 || libc::pipe(err.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        libc::fflush(std::ptr::null_mut());
        let pid = libc::fork();
        if pid < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if pid == 0 {
            libc::dup2(out[1], 1);
            libc::dup2(err[1], 2);
            for fd in [out[0], out[1], err[0], err[1]] {
                libc::close(fd);
            }
            for (k, v) in &env {
                libc::setenv(k.as_ptr(), v.as_ptr(), 1);
            }
            let status = run_main(program, args);
            // `exit`, not `_exit`: C stdio and the runtime's exit hooks run,
            // as they do when a native `main` returns.
            libc::exit(status);
        }
        libc::close(out[1]);
        libc::close(err[1]);
        // Both pipes drained together, without a thread: forking again for
        // the next program needs this process back to one thread.
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut open = [Some(std::fs::File::from_raw_fd(out[0])), Some(std::fs::File::from_raw_fd(err[0]))];
        let mut buf = [0u8; 65536];
        while open.iter().any(Option::is_some) {
            let mut fds: Vec<libc::pollfd> = [out[0], err[0]]
                .iter()
                .zip(&open)
                .filter(|(_, f)| f.is_some())
                .map(|(&fd, _)| libc::pollfd { fd, events: libc::POLLIN, revents: 0 })
                .collect();
            if libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            for p in fds.iter().filter(|p| p.revents != 0) {
                let i = if p.fd == out[0] { 0 } else { 1 };
                let n = open[i].as_mut().expect("polled only open pipes").read(&mut buf)?;
                if n == 0 {
                    open[i] = None;
                } else if i == 0 {
                    stdout.extend_from_slice(&buf[..n]);
                } else {
                    stderr.extend_from_slice(&buf[..n]);
                }
            }
        }
        let mut status: c_int = 0;
        while libc::waitpid(pid, &mut status, 0) < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
        Ok(std::process::Output { status: std::process::ExitStatus::from_raw(status), stdout, stderr })
    }
}
