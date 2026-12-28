// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Networking module methods (net.*) and TCP connection instance methods.
//!
//! Layer: RUNTIME — socket operations require OS access.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use crate::interp::{Interpreter, RuntimeError};
use crate::value::{Socket, Value};

/// Build a Result.Ok(value).
fn make_result_ok(value: Value) -> Value {
    Value::ok(value)
}

/// Build a `Result.Err(IoError.Other(message))`.
///
/// The payload used to be a bare string. Every `net` function declares
/// `T or IoError`, so `e.message()` on the error side failed with "no method
/// `message` on type `string`" — while native, which builds a real `IoError`,
/// was fine (#863). The outer tag was wrong too: `Err` is variant 1, not 0.
fn make_result_err(msg: &str) -> Value {
    Value::err(Value::stdlib_enum(
        "IoError",
        "Other",
        vec![Value::String(Arc::new(Mutex::new(msg.to_string())))],
    ))
}

fn is_cancelled(e: &std::io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<Cancelled>())
}

#[derive(Debug)]
struct Cancelled;
impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cancelled")
    }
}
impl std::error::Error for Cancelled {}

// ─── The last error, for `IoError.last_os_error()` ────────────
//
// stdlib/io.rk asks three natives about the last failure: its errno, which
// `IoError` variant that is, and its message. Native answers from errno; the
// interpreter answers from the last error one of its I/O natives recorded on
// this thread, so the Rask that builds an `IoError` runs on both.

thread_local! {
    static LAST_OS_ERROR: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
}

/// Record why an I/O native failed. A cancelled wait is `ECANCELED`, which is
/// what native's waits leave in errno.
pub(crate) fn set_last_os_error(e: &std::io::Error) {
    let code = if is_cancelled(e) {
        libc::ECANCELED
    } else {
        e.raw_os_error().unwrap_or(libc::EIO)
    };
    LAST_OS_ERROR.with(|c| c.set(code));
}

/// The `IoError` variant index for an errno, in stdlib/io.rk declaration
/// order. Rust's own reading of the errno, so there's no table to keep beside
/// runtime.c's; `ECANCELED` is the one it has no kind for.
fn error_kind(code: i32) -> i32 {
    use std::io::ErrorKind as K;
    if code == libc::ECANCELED {
        return 8;
    }
    match std::io::Error::from_raw_os_error(code).kind() {
        K::NotFound => 0,
        K::PermissionDenied => 1,
        K::AlreadyExists => 2,
        K::BrokenPipe => 3,
        K::ConnectionReset => 4,
        K::TimedOut => 5,
        _ => 7,
    }
}

impl Interpreter {
    /// The `@native` symbols net.rk and io.rk declare that need a socket or
    /// the last I/O error. Receiver first, as in the C signature.
    pub(crate) fn call_net_native(
        &mut self,
        symbol: &str,
        args: &[Value],
    ) -> Option<Result<Value, RuntimeError>> {
        let int_arg = |i: usize| match args.get(i) {
            Some(Value::Int(n, _)) => Ok(*n),
            _ => Err(RuntimeError::TypeError(format!("{symbol}: expected an integer argument"))),
        };
        Some(match symbol {
            "rask_io_errno" => Ok(Value::Int(LAST_OS_ERROR.with(|c| c.get()) as i64, crate::value::IntKind::I32)),
            "rask_io_error_kind" => int_arg(0)
                .map(|code| Value::Int(error_kind(code as i32) as i64, crate::value::IntKind::I32)),
            "rask_io_error_message" => int_arg(0).map(|code| {
                Value::String(Arc::new(Mutex::new(
                    std::io::Error::from_raw_os_error(code as i32).to_string(),
                )))
            }),
            "rask_net_resolves" => self.expect_string(args, 0).map(|a| Value::Bool(udp_resolve(&a).is_some())),
            // net.resolve: every address the name has, in getaddrinfo's
            // order, or `none`. Port 0 because the lookup wants one.
            "rask_net_resolve" => self.expect_string(args, 0).map(|host| {
                use std::net::ToSocketAddrs;
                match (host.as_str(), 0).to_socket_addrs() {
                    Ok(addrs) => Value::some(Value::vec(
                        addrs.map(|a| Value::String(Arc::new(Mutex::new(a.ip().to_string())))).collect(),
                    )),
                    Err(_) => Value::none(),
                }
            }),
            "rask_net_udp_bind"
            | "rask_net_udp_send_to"
            | "rask_net_udp_receive"
            | "rask_net_udp_try_receive"
            | "rask_net_local_addr"
            | "rask_net_close"
                if symbol == "rask_net_udp_bind" || matches!(args.first(), Some(Value::UdpSocket(_))) =>
            {
                self.call_udp_native(symbol, args)
            }
            "rask_net_read_some" => {
                let Some(Value::TcpConnection(stream)) = args.first() else {
                    return Some(Err(RuntimeError::TypeError(
                        "rask_net_read_some: expected a TcpConnection".to_string(),
                    )));
                };
                let max = match int_arg(1) {
                    Ok(n) => n.max(0) as usize,
                    Err(e) => return Some(Err(e)),
                };
                let conn = match Self::unlocked_socket(stream, "read from") {
                    Ok(conn) => conn,
                    Err(e) => return Some(Err(e)),
                };
                let mut buf = vec![0u8; max];
                match conn.and_then(|mut c| c.read(&mut buf)) {
                    Ok(n) => {
                        buf.truncate(n);
                        let bytes: Vec<Value> =
                            buf.into_iter().map(|b| Value::Int(b as i64, crate::value::IntKind::U8)).collect();
                        Ok(Value::some(Value::vec(bytes)))
                    }
                    Err(e) => {
                        set_last_os_error(&e);
                        Ok(Value::none())
                    }
                }
            }
            _ => return None,
        })
    }
}

// ─── Waiting on a socket, and being cancelled while waiting ──
//
// A task parked on a socket ends its wait when it is cancelled
// (conc.async/CN3), the way native's `rask_thread_io_wait` does it: `poll` on
// the socket and on a pipe of the wait's own, and the cancel writes a byte to
// the pipe. It used to retry every 2ms and look at the token in between.

/// The wake pipe. The cancel's waker holds a reference, so the descriptors
/// outlive a canceller that fetched the waker just before the wait ended.
struct WakePipe {
    read: std::os::fd::RawFd,
    write: std::os::fd::RawFd,
}

impl WakePipe {
    fn new() -> std::io::Result<Self> {
        let mut fds = [0 as libc::c_int; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        for fd in fds {
            unsafe {
                libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK);
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }
        Ok(WakePipe { read: fds[0], write: fds[1] })
    }
}

impl Drop for WakePipe {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.read);
            libc::close(self.write);
        }
    }
}

/// Wait until `fd` is ready to read (or to write), or the task is cancelled.
/// True when cancelled. A cancel that is already there wins before the wait.
fn wait_ready(
    fd: std::os::fd::RawFd,
    want_write: bool,
    token: &Arc<crate::value::CancelToken>,
) -> std::io::Result<bool> {
    let pipe = Arc::new(WakePipe::new()?);
    let waker_pipe = pipe.clone();
    let _wake = token.wake_on_cancel(Arc::new(move || unsafe {
        let byte = 1u8;
        libc::write(waker_pipe.write, &byte as *const u8 as *const libc::c_void, 1);
    }));
    loop {
        if token.is_cancelled() {
            return Ok(true);
        }
        let mut fds = [
            libc::pollfd {
                fd,
                events: if want_write { libc::POLLOUT } else { libc::POLLIN },
                revents: 0,
            },
            libc::pollfd { fd: pipe.read, events: libc::POLLIN, revents: 0 },
        ];
        let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if n < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if token.is_cancelled() {
            return Ok(true);
        }
        if fds[0].revents != 0 {
            return Ok(false);
        }
    }
}

/// A socket a cancel can interrupt (conc.async/CN3). In a task each call
/// asks not to wait (`MSG_DONTWAIT`), and one that would wait does so in
/// `wait_ready`; outside one it's the plain blocking socket.
///
/// Per call, not `set_nonblocking`: that flag belongs to the socket, which
/// every dup of the connection shares. A task clearing it on its way out
/// put a socket another task was reading back into blocking mode, and that
/// read could no longer be cancelled.
struct Cancellable {
    s: std::net::TcpStream,
    token: Option<Arc<crate::value::CancelToken>>,
}

#[cfg(target_os = "linux")]
const SEND_FLAGS: libc::c_int = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
// Elsewhere std sets SO_NOSIGPIPE on the socket when it makes it.
#[cfg(not(target_os = "linux"))]
const SEND_FLAGS: libc::c_int = libc::MSG_DONTWAIT;

impl Cancellable {
    fn new(s: &std::net::TcpStream) -> std::io::Result<Self> {
        Ok(Cancellable { s: s.try_clone()?, token: crate::value::current_cancel() })
    }

    fn retry<T>(
        &mut self,
        want_write: bool,
        mut op: impl FnMut(&mut std::net::TcpStream) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        use std::os::fd::AsRawFd;
        loop {
            match op(&mut self.s) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    let Some(token) = &self.token else { return Err(e) };
                    // Waiting on the socket isn't running, so the task's slot
                    // goes back for the wait (conc.runtime/P2.5).
                    let fd = self.s.as_raw_fd();
                    if crate::without_task_slot(|| wait_ready(fd, want_write, token))? {
                        return Err(std::io::Error::other(Cancelled));
                    }
                }
                r => return r,
            }
        }
    }
}

/// `n` from a `recv`/`send`, or the error it set.
fn sock_result(n: isize) -> std::io::Result<usize> {
    if n < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

impl Read for Cancellable {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::os::fd::AsRawFd;
        if self.token.is_none() {
            return self.s.read(buf);
        }
        self.retry(false, |s| {
            let n = unsafe {
                libc::recv(s.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len(), libc::MSG_DONTWAIT)
            };
            sock_result(n)
        })
    }
}

impl Write for Cancellable {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        use std::os::fd::AsRawFd;
        if self.token.is_none() {
            return self.s.write(buf);
        }
        self.retry(true, |s| {
            let n = unsafe { libc::send(s.as_raw_fd(), buf.as_ptr() as *const libc::c_void, buf.len(), SEND_FLAGS) };
            sock_result(n)
        })
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// `accept`, ended by a cancel the same way.
fn accept_cancellable(l: &std::net::TcpListener) -> std::io::Result<std::net::TcpStream> {
    let Some(token) = crate::value::current_cancel() else {
        return l.accept().map(|(s, _)| s);
    };
    use std::os::fd::AsRawFd;
    l.set_nonblocking(true)?;
    let got = loop {
        match l.accept() {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                match wait_ready(l.as_raw_fd(), false, &token) {
                    Ok(true) => break Err(std::io::Error::other(Cancelled)),
                    Ok(false) => {}
                    Err(e) => break Err(e),
                }
            }
            r => break r.map(|(s, _)| s),
        }
    };
    let _ = l.set_nonblocking(false);
    let s = got?;
    s.set_nonblocking(false)?;
    Ok(s)
}

/// `TcpStream::connect`, ended by a cancel the same way. std has no
/// non-blocking connect, so a task's connect starts one by hand for each
/// address the name resolves to and waits for it to finish in `wait_ready`.
fn connect_cancellable(addr: &str) -> std::io::Result<std::net::TcpStream> {
    let Some(token) = crate::value::current_cancel() else {
        return std::net::TcpStream::connect(addr);
    };
    use std::net::ToSocketAddrs;
    let mut last = std::io::Error::new(std::io::ErrorKind::InvalidInput, "no address to connect to");
    for sa in addr.to_socket_addrs()? {
        match connect_one(&sa, &token) {
            Ok(s) => return Ok(s),
            Err(e) if is_cancelled(&e) => return Err(e),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn connect_one(
    sa: &std::net::SocketAddr,
    token: &Arc<crate::value::CancelToken>,
) -> std::io::Result<std::net::TcpStream> {
    use std::os::fd::FromRawFd;
    let (family, storage, len) = sockaddr_of(sa);
    let fd = unsafe { libc::socket(family, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // Owned from here, so every early return closes it.
    let stream = unsafe { std::net::TcpStream::from_raw_fd(fd) };
    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    stream.set_nonblocking(true)?;
    let rc = unsafe {
        libc::connect(fd, &storage as *const libc::sockaddr_storage as *const libc::sockaddr, len)
    };
    if rc != 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(e);
        }
        if wait_ready(fd, true, token)? {
            return Err(std::io::Error::other(Cancelled));
        }
        if let Some(e) = stream.take_error()? {
            return Err(e);
        }
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

/// A `SocketAddr` as the `sockaddr` bytes `connect` takes.
fn sockaddr_of(sa: &std::net::SocketAddr) -> (libc::c_int, libc::sockaddr_storage, libc::socklen_t) {
    let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    match sa {
        std::net::SocketAddr::V4(a) => {
            let sin = unsafe { &mut *(&mut storage as *mut _ as *mut libc::sockaddr_in) };
            sin.sin_family = libc::AF_INET as libc::sa_family_t;
            sin.sin_port = a.port().to_be();
            sin.sin_addr = libc::in_addr { s_addr: u32::from_ne_bytes(a.ip().octets()) };
            #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
            {
                sin.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
            }
            (libc::AF_INET, storage, std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t)
        }
        std::net::SocketAddr::V6(a) => {
            let sin6 = unsafe { &mut *(&mut storage as *mut _ as *mut libc::sockaddr_in6) };
            sin6.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            sin6.sin6_port = a.port().to_be();
            sin6.sin6_addr = libc::in6_addr { s6_addr: a.ip().octets() };
            sin6.sin6_flowinfo = a.flowinfo();
            sin6.sin6_scope_id = a.scope_id();
            #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
            {
                sin6.sin6_len = std::mem::size_of::<libc::sockaddr_in6>() as u8;
            }
            (libc::AF_INET6, storage, std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t)
        }
    }
}

impl Interpreter {
    /// The raw seams under `net`'s module functions. `tcp_listen`,
    /// `tcp_connect` and the address check are the Rask bodies in net.rk over
    /// these; the Rust copies here used to win, with the check kept in step by
    /// hand (#1562).
    pub(crate) fn call_net_method(
        &mut self,
        method: &str,
        args: Vec<Value>,
    ) -> Result<Value, RuntimeError> {
        match method {
            // `rask_net_tcp_listen`
            "listen_handle" => {
                let addr = self.expect_string(&args, 0)?;
                match std::net::TcpListener::bind(&addr) {
                    Ok(sock) => {
                        let arc = Arc::new(Mutex::new(Socket::Open(sock)));
                        let ptr = Arc::as_ptr(&arc) as usize;
                        self.resource_tracker.register_file(ptr, self.env.scope_depth());
                        Ok(Value::some(Value::TcpListener(arc)))
                    }
                    Err(e) => {
                        set_last_os_error(&e);
                        Ok(Value::none())
                    }
                }
            }
            // `rask_net_tcp_connect`
            "connect_handle" => {
                let addr = self.expect_string(&args, 0)?;
                match connect_cancellable(&addr) {
                    Ok(sock) => {
                        let arc = Arc::new(Mutex::new(Socket::Open(sock)));
                        let ptr = Arc::as_ptr(&arc) as usize;
                        self.resource_tracker.register_file(ptr, self.env.scope_depth());
                        Ok(Value::some(Value::TcpConnection(arc)))
                    }
                    Err(e) => {
                        set_last_os_error(&e);
                        Ok(Value::none())
                    }
                }
            }
            _ => {
                // A bodiless `@native` in net.rk (`udp_bind_handle`).
                if let Some(symbol) = Self::stdlib_native_symbol("net", method) {
                    if let Some(result) = self.call_native_symbol(&symbol, &args) {
                        return result;
                    }
                }
                Err(RuntimeError::NoSuchMethod {
                    ty: "net".to_string(),
                    method: method.to_string(),
                })
            }
        }
    }

    /// Handle TcpListener instance methods.
    pub(crate) fn call_tcp_listener_method(
        &mut self,
        listener: &Arc<Mutex<Socket<std::net::TcpListener>>>,
        method: &str,
        _args: Vec<Value>,
    ) -> Result<Value, RuntimeError> {
        match method {
            // `rask_net_tcp_accept`: the connection, or `none` with the OS
            // error recorded. `accept` is the Rask body
            // in net.rk that turns the second into an `IoError` (#1562).
            "accept_handle" => {
                let guard = listener.lock().unwrap();
                let l = guard.as_ref().ok_or_else(|| {
                    RuntimeError::ResourceClosed { resource_type: "TcpListener".to_string(), operation: "accept on".to_string() }
                })?;
                match accept_cancellable(l) {
                    Ok(stream) => {
                        let arc = Arc::new(Mutex::new(Socket::Open(stream)));
                        let ptr = Arc::as_ptr(&arc) as usize;
                        self.resource_tracker
                            .register_file(ptr, self.env.scope_depth());
                        Ok(Value::some(Value::TcpConnection(arc)))
                    }
                    Err(e) => {
                        set_last_os_error(&e);
                        Ok(Value::none())
                    }
                }
            }
            "close" => {
                if !listener.lock().unwrap().is_open() {
                    return Ok(make_result_ok(Value::Unit));
                }
                let ptr = Arc::as_ptr(listener) as usize;
                if let Some(id) = self.resource_tracker.lookup_file_id(ptr) {
                    self.resource_tracker
                        .mark_consumed(id)
                        .map_err(|msg| RuntimeError::Panic(msg))?;
                }
                let _ = listener.lock().unwrap().take();
                Ok(make_result_ok(Value::Unit))
            }
            "local_addr" => {
                let guard = listener.lock().unwrap();
                let l = guard.as_ref().ok_or_else(|| {
                    RuntimeError::ResourceClosed { resource_type: "TcpListener".to_string(), operation: "get address of".to_string() }
                })?;
                match l.local_addr() {
                    Ok(addr) => Ok(Value::String(Arc::new(Mutex::new(addr.to_string())))),
                    Err(e) => Ok(make_result_err(&e.to_string())),
                }
            }
            // Each dup is its own handle on the socket (net/N9), so closing
            // one leaves the other open. `rask_net_dup`: `none` with the OS
            // error recorded when the duplicate fails; `dup` is the Rask body.
            "dup_handle" => {
                let guard = listener.lock().unwrap();
                let s = guard.as_ref().ok_or_else(|| RuntimeError::ResourceClosed {
                    resource_type: "TcpListener".to_string(),
                    operation: "dup on".to_string(),
                })?;
                match s.try_clone() {
                    Ok(d) => {
                        let arc = Arc::new(Mutex::new(Socket::Open(d)));
                        self.resource_tracker.register_file(Arc::as_ptr(&arc) as usize, self.env.scope_depth());
                        Ok(Value::some(Value::TcpListener(arc)))
                    }
                    Err(e) => {
                        set_last_os_error(&e);
                        Ok(Value::none())
                    }
                }
            }
            _ => Err(RuntimeError::NoSuchMethod {
                ty: "TcpListener".to_string(),
                method: method.to_string(),
            }),
        }
    }

    /// A handle of the connection's own, taken under the lock and used after
    /// it's released. I/O that waited while holding the lock stalled every
    /// other user of the handle: a task reading the socket kept the task
    /// writing to it from ever sending what the read waited for.
    fn unlocked_socket(
        stream: &Arc<Mutex<Socket<std::net::TcpStream>>>,
        operation: &str,
    ) -> Result<std::io::Result<Cancellable>, RuntimeError> {
        let guard = stream.lock().unwrap();
        let s = guard.as_ref().ok_or_else(|| RuntimeError::ResourceClosed {
            resource_type: "TcpConnection".to_string(),
            operation: operation.to_string(),
        })?;
        Ok(Cancellable::new(s))
    }

    /// Handle TcpConnection instance methods.
    pub(crate) fn call_tcp_stream_method(
        &mut self,
        stream: &Arc<Mutex<Socket<std::net::TcpStream>>>,
        method: &str,
        args: Vec<Value>,
    ) -> Result<Value, RuntimeError> {
        match method {
            // `rask_net_read_bytes` / `rask_net_write_bytes`: the bytes or
            // `none`, a count or -1, with the OS error recorded. `read_bytes`,
            // `write_bytes`, `read_text` and `write_text` are the Rask bodies
            // in net.rk over these; their Rust copies here used to win, and a
            // failure came back as `Err(<a string>)` (#1562).
            "read_bytes_raw" => {
                let conn = Self::unlocked_socket(stream, "read from")?;
                let mut buf = Vec::new();
                match conn.and_then(|mut c| c.read_to_end(&mut buf)) {
                    Ok(_) => {
                        let bytes: Vec<Value> = buf.into_iter().map(|b| Value::int(b as i64)).collect();
                        Ok(Value::some(Value::vec(bytes)))
                    }
                    Err(e) => {
                        set_last_os_error(&e);
                        Ok(Value::none())
                    }
                }
            }
            "write_bytes_raw" => {
                let bytes: Vec<u8> = match args.first() {
                    Some(Value::Vec(v)) => v.lock().unwrap().iter().map(|val| match val {
                        Value::Int(n, _) => *n as u8,
                        _ => 0,
                    }).collect(),
                    _ => return Err(RuntimeError::TypeError(format!(
                        "TcpConnection.write_bytes: expected Vec<u8>, got {}",
                        args.first().map(|v| v.type_name()).unwrap_or("missing")
                    ))),
                };
                let conn = Self::unlocked_socket(stream, "write to")?;
                match conn.and_then(|mut c| c.write_all(&bytes).and_then(|_| c.flush())) {
                    Ok(()) => Ok(Value::int(bytes.len() as i64)),
                    Err(e) => {
                        set_last_os_error(&e);
                        Ok(Value::int(-1))
                    }
                }
            }
            "remote_addr" => {
                let guard = stream.lock().unwrap();
                let s = guard.as_ref().ok_or_else(|| {
                    RuntimeError::ResourceClosed { resource_type: "TcpConnection".to_string(), operation: "get address of".to_string() }
                })?;
                match s.peer_addr() {
                    Ok(addr) => Ok(Value::String(Arc::new(Mutex::new(addr.to_string())))),
                    Err(e) => Ok(make_result_err(&e.to_string())),
                }
            }
            "close" => {
                if !stream.lock().unwrap().is_open() {
                    return Ok(make_result_ok(Value::Unit));
                }
                let ptr = Arc::as_ptr(stream) as usize;
                if let Some(id) = self.resource_tracker.lookup_file_id(ptr) {
                    self.resource_tracker
                        .mark_consumed(id)
                        .map_err(|msg| RuntimeError::Panic(msg))?;
                }
                let _ = stream.lock().unwrap().take();
                Ok(make_result_ok(Value::Unit))
            }
            // Each dup is its own handle on the socket (net/N9), so closing
            // one leaves the other open. `rask_net_dup`: `none` with the OS
            // error recorded when the duplicate fails; `dup` is the Rask body.
            "dup_handle" => {
                let guard = stream.lock().unwrap();
                let s = guard.as_ref().ok_or_else(|| RuntimeError::ResourceClosed {
                    resource_type: "TcpConnection".to_string(),
                    operation: "dup on".to_string(),
                })?;
                match s.try_clone() {
                    Ok(d) => {
                        let arc = Arc::new(Mutex::new(Socket::Open(d)));
                        self.resource_tracker.register_file(Arc::as_ptr(&arc) as usize, self.env.scope_depth());
                        Ok(Value::some(Value::TcpConnection(arc)))
                    }
                    Err(e) => {
                        set_last_os_error(&e);
                        Ok(Value::none())
                    }
                }
            }
            // `rask_net_shutdown_write`: 0, or -1 with the OS error recorded.
            // It acts on the socket, so every dup stops sending (net/N10).
            "shutdown_write_raw" => {
                let guard = stream.lock().unwrap();
                let s = guard.as_ref().ok_or_else(|| RuntimeError::ResourceClosed {
                    resource_type: "TcpConnection".to_string(),
                    operation: "shut down".to_string(),
                })?;
                match s.shutdown(std::net::Shutdown::Write) {
                    Ok(()) => Ok(Value::int(0)),
                    // The connection is already over, so the write side is
                    // gone: what was asked (net/N10), as native counts it.
                    Err(e) if e.kind() == std::io::ErrorKind::NotConnected => Ok(Value::int(0)),
                    Err(e) => {
                        set_last_os_error(&e);
                        Ok(Value::int(-1))
                    }
                }
            }
            _ => Err(RuntimeError::NoSuchMethod {
                ty: "TcpConnection".to_string(),
                method: method.to_string(),
            }),
        }
    }

}

// ─── UDP ─────────────────────────────────────────────────────
//
// The same natives as native's runtime.c, so stdlib/net.rk's Rask bodies run
// unchanged on both backends: -1 with the error left for
// `IoError.last_os_error()`, -2 for an address that names nothing.

/// The first IPv4 address `addr` names, the way native's `getaddrinfo` with
/// AF_INET picks one. `ToSocketAddrs` alone would take `::1` for localhost.
fn udp_resolve(addr: &str) -> Option<std::net::SocketAddr> {
    use std::net::ToSocketAddrs;
    addr.to_socket_addrs().ok()?.find(|a| a.is_ipv4())
}

fn udp_bytes(v: Option<&Value>) -> Vec<u8> {
    match v {
        Some(Value::Vec(v)) => v
            .lock()
            .unwrap()
            .iter()
            .map(|val| match val {
                Value::Int(n, _) => *n as u8,
                _ => 0,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn some(v: Value) -> Value {
    Value::Enum { name: "Option".to_string(), variant: "Some".to_string(), fields: vec![v].into(), variant_index: 0, origin: None, type_args: None }
}

fn none() -> Value {
    Value::Enum { name: "Option".to_string(), variant: "None".to_string(), fields: vec![].into(), variant_index: 1, origin: None, type_args: None }
}

/// One datagram, waiting in a task the way a cancel can interrupt.
fn udp_recv(sock: &std::net::UdpSocket, buf: &mut [u8]) -> std::io::Result<(usize, std::net::SocketAddr)> {
    use std::os::fd::AsRawFd;
    let Some(token) = crate::value::current_cancel() else {
        return sock.recv_from(buf);
    };
    sock.set_nonblocking(true)?;
    let result = loop {
        match sock.recv_from(buf) {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => match wait_ready(sock.as_raw_fd(), false, &token) {
                Ok(true) => break Err(std::io::Error::other(Cancelled)),
                Ok(false) => continue,
                Err(e) => break Err(e),
            },
            other => break other,
        }
    };
    let _ = sock.set_nonblocking(false);
    result
}

impl Interpreter {
    fn call_udp_native(&mut self, symbol: &str, args: &[Value]) -> Result<Value, RuntimeError> {
        use crate::value::{IntKind, UdpHandle};
        let int = |n: i64| Value::Int(n, IntKind::I64);
        if symbol == "rask_net_udp_bind" {
            let addr = self.expect_string(args, 0)?;
            let bound = match udp_resolve(&addr) {
                Some(sa) => std::net::UdpSocket::bind(sa),
                None => Err(std::io::Error::from_raw_os_error(libc::EADDRNOTAVAIL)),
            };
            return Ok(match bound {
                Ok(sock) => {
                    let arc = Arc::new(Mutex::new(UdpHandle::Open(sock)));
                    let ptr = Arc::as_ptr(&arc) as usize;
                    self.resource_tracker.register_file(ptr, self.env.scope_depth());
                    some(Value::UdpSocket(arc))
                }
                Err(e) => {
                    set_last_os_error(&e);
                    none()
                }
            });
        }
        let Some(Value::UdpSocket(sock)) = args.first() else {
            return Err(RuntimeError::TypeError(format!("{symbol}: expected a UdpSocket")));
        };
        let closed = || RuntimeError::ResourceClosed {
            resource_type: "UdpSocket".to_string(),
            operation: "use".to_string(),
        };
        match symbol {
            "rask_net_local_addr" => {
                let guard = sock.lock().unwrap();
                let UdpHandle::Open(s) = &*guard else { return Err(closed()) };
                let text = s.local_addr().map(|a| a.to_string()).unwrap_or_else(|_| "unknown".to_string());
                Ok(Value::String(Arc::new(Mutex::new(text))))
            }
            "rask_net_close" => {
                if !matches!(&*sock.lock().unwrap(), UdpHandle::Open(_)) {
                    return Ok(make_result_ok(Value::Unit));
                }
                let ptr = Arc::as_ptr(sock) as usize;
                if let Some(id) = self.resource_tracker.lookup_file_id(ptr) {
                    self.resource_tracker.mark_consumed(id).map_err(RuntimeError::Panic)?;
                }
                *sock.lock().unwrap() = UdpHandle::Closed;
                Ok(make_result_ok(Value::Unit))
            }
            "rask_net_udp_send_to" => {
                let data = udp_bytes(args.get(1));
                let addr = self.expect_string(args, 2)?;
                let Some(sa) = udp_resolve(&addr) else { return Ok(int(-2)) };
                let guard = sock.lock().unwrap();
                let UdpHandle::Open(s) = &*guard else { return Err(closed()) };
                match s.send_to(&data, sa) {
                    Ok(_) => Ok(int(0)),
                    Err(e) => {
                        set_last_os_error(&e);
                        Ok(int(-1))
                    }
                }
            }
            "rask_net_udp_receive" | "rask_net_udp_try_receive" => {
                // A clone to wait on, so a close from another task isn't
                // held off by this lock.
                let s = match &*sock.lock().unwrap() {
                    UdpHandle::Open(s) => s.try_clone(),
                    _ => return Err(closed()),
                };
                let mut buf = vec![0u8; 65536];
                let received = if symbol == "rask_net_udp_try_receive" {
                    // Nothing waiting is an empty Vec, as runtime.c says it.
                    match s.and_then(|s| s.set_nonblocking(true).and_then(|_| s.recv_from(&mut buf))) {
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            return Ok(some(Value::vec(Vec::new())));
                        }
                        other => other,
                    }
                } else {
                    s.and_then(|s| udp_recv(&s, &mut buf))
                };
                match received {
                    Ok((n, from)) => {
                        // [payload][sender][sender's length], as runtime.c
                        // hands it to net.rk.
                        let from = from.to_string();
                        buf.truncate(n);
                        buf.extend_from_slice(from.as_bytes());
                        buf.push(from.len() as u8);
                        let bytes = buf.into_iter().map(|b| Value::Int(b as i64, IntKind::U8)).collect();
                        Ok(some(Value::vec(bytes)))
                    }
                    Err(e) => {
                        if is_cancelled(&e) {
                            set_last_os_error(&std::io::Error::from_raw_os_error(libc::ECANCELED));
                        } else {
                            set_last_os_error(&e);
                        }
                        Ok(none())
                    }
                }
            }
            _ => Err(RuntimeError::TypeError(format!("UdpSocket has no native `{symbol}`"))),
        }
    }
}
