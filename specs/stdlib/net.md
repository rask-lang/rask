<!-- id: std.net -->
<!-- status: decided -->
<!-- summary: TCP/UDP networking and DNS resolution with linear resource handles and string addresses -->
<!-- depends: stdlib/io.md, memory/resource-types.md -->

# Net

TCP and UDP networking with DNS resolution. String addresses, linear resource handles. HTTP protocol support is in `std.http`.

## Types

| Rule | Description |
|------|-------------|
| **N1: TcpListener** | TCP server socket. Linear resource — must close |
| **N2: TcpConnection** | TCP read/write connection. Linear resource — must close |
| **N3: String addresses** | All addresses are plain strings (e.g. `"0.0.0.0:8080"`). No `SocketAddr` type |

## Module Functions

| Rule | Description |
|------|-------------|
| **N4: Listen** | `net.tcp_listen(addr)` binds and listens on a TCP address |
| **N5: Connect** | `net.tcp_connect(addr)` connects to a remote TCP address. `net.tcp_connect(addr, within: limit)` gives up with `IoError.TimedOut` once `limit` has passed. The name lookup isn't covered: the OS resolver takes no timeout |

<!-- surface -->
```rask
extend net {
    func tcp_listen(addr: string) -> TcpListener or IoError
    func tcp_connect(addr: string, within: Duration? = none) -> TcpConnection or IoError
}
```

## TcpListener

<!-- surface -->
```rask
@resource
struct TcpListener { }

extend TcpListener {
    func accept(self) -> TcpConnection or IoError
    func local_addr(self) -> string
    func dup(self) -> TcpListener or IoError
    func close(take self) -> void or IoError
}
```

<!-- test: skip -->
```rask
import net

let listener = try net.tcp_listen("0.0.0.0:8080")
ensure listener.close()

loop {
    let conn = try listener.accept()
    spawn {
        ensure conn.close()
        try handle(conn)
    }.detach()
}
```

## TcpConnection

| Rule | Description |
|------|-------------|
| **N6: Reader/Writer** | `TcpConnection` implements `Reader` and `Writer` (see `std.io`) — TCP is a byte transport. `read_text`/`write_text` (from the interfaces) cover text protocols |
| **N10: Half close** | `shutdown_write()` stops sending: the peer reads end of stream once what was already written arrives, and this end can still read. It acts on the socket, not the handle, so every dup (N9) stops sending too. A later write returns `IoError.BrokenPipe`. Calling it again, or after the connection is over, succeeds. It doesn't flush a writer wrapped around another dup. The handle still has to be closed (N7) |
| **N11: Time limit** | `set_timeout(limit)` bounds each read or write call: past `limit` it fails with `IoError.TimedOut`. A timed-out `read` consumed nothing and the connection stays usable. A timed-out `read_bytes` or write may have moved part of the data, so the stream is in an unknown state: close it. `read_exact` and `read_text` are built on `read` and `read_bytes`, so `read_exact` gets the limit for each `read` it makes. The OS keeps the limit to its clock tick, so a zero limit waits at most one tick. `none` waits as long as it takes, which is where a new connection starts. Like N10 it acts on the socket, so every dup shares the limit. Data already there is read whatever the limit |

<!-- surface -->
```rask
@resource
struct TcpConnection { }

TcpConnection implements Reader {
    func read(mutate self, mutate buf: Vec<u8>) -> usize or IoError
    func read_bytes(mutate self) -> Vec<u8> or IoError
    func read_text(mutate self) -> string or IoError
    func read_exact(mutate self, mutate buf: Vec<u8>) -> void or IoError
}

TcpConnection implements Writer {
    func write(mutate self, data: Vec<u8>) -> usize or IoError
    func write_bytes(mutate self, data: Vec<u8>) -> void or IoError
    func write_text(mutate self, data: string) -> void or IoError
    func flush(mutate self) -> void or IoError
}

extend TcpConnection {
    func remote_addr(self) -> string
    func dup(self) -> TcpConnection or IoError
    func shutdown_write(mutate self) -> void or IoError
    func set_timeout(mutate self, limit: Duration?) -> void or IoError
    func close(take self) -> void or IoError
}
```

### Connection

| Rule | Description |
|------|-------------|
| **N12: One interface for any byte stream** | `net.Connection` is what a TCP connection and a TLS one (the `tls` package) have in common: read, write, a time limit, close. It's a `@resource interface` (type.interfaces/TR20), so an `any Connection` may hold a `TcpConnection` and has to be closed like one. Code that shouldn't care whether the bytes are encrypted takes or stores an `any Connection`. An implementation keeps N11's contract: past the limit a call fails with `IoError.TimedOut`, a timed-out `read` consumed nothing, and a `read` of 0 bytes is the end of the stream |
| **N13: Wrap** | `net.Wrap` turns a `TcpConnection` into some other `any Connection`, given the host name the far end has to prove it is and how long the handshake may take (`none`: as long as it takes). It takes the raw connection, so on failure it closes it. A TLS package's config implements it; `HttpClient.with_tls` (std.http/C6) takes one. `clone` is there so a client holding one can be cloned |

<!-- surface -->
```rask
@resource
public interface Connection: Reader, Writer {
    func set_timeout(mutate self, limit: Duration?) -> void or IoError
    func close(take self) -> void or IoError
}

public interface Wrap {
    func wrap(self, take raw: TcpConnection, host: string, within: Duration?) -> any Connection or any Error
    func clone(self) -> any Wrap
}

TcpConnection implements Connection { }
```

<!-- test: skip -->
```rask
import net

mut conn = try net.tcp_connect("example.com:80")
ensure conn.close()
try conn.write_text("GET / HTTP/1.1\r\nHost: example.com\r\n\r\n")
let response = try conn.read_text()
```

## UDP

| Rule | Description |
|------|-------------|
| **U1: UdpSocket** | Connectionless datagram socket. Linear resource — must close |
| **U2: Bind** | `net.udp_bind(addr)` creates a socket bound to a local address. Port 0 picks a free one |
| **U3: Whole datagrams** | `send_to` sends one datagram, or fails with `IoError` when it doesn't fit in one (65507 bytes). `receive_from` returns one whole datagram and its sender |
| **U4: No promises** | A datagram may be lost, arrive twice, or overtake one sent before it. The API says nothing more, and sim exercises all three (`sim/N1`) |

<!-- surface -->
```rask
@resource
struct UdpSocket { }

struct Datagram {
    public data: Vec<u8>
    public from: string
}

extend net {
    func udp_bind(addr: string) -> UdpSocket or IoError
}
```

<!-- surface -->
```rask
extend UdpSocket {
    func send_to(self, data: Vec<u8>, addr: string) -> void or IoError
    func receive_from(self) -> Datagram or IoError
    func local_addr(self) -> string
    func close(take self) -> void or IoError
}
```

<!-- test: skip -->
```rask
import net

let socket = try net.udp_bind("0.0.0.0:9000")
ensure socket.close()

let d = try socket.receive_from()
try socket.send_to(d.data, d.from)
```

## DNS

| Rule | Description |
|------|-------------|
| **D1: Resolve** | `net.resolve(host)` returns IP address strings for a hostname |
| **D2: No caching** | The stdlib does not cache DNS results. OS resolver caching applies |
| **D3: Unknown names fail** | A name that resolves to nothing is `IoError.Other("could not resolve <host>")`, the error `tcp_connect` gives for it. An empty `Vec` would be a failure nobody checks |

<!-- surface -->
```rask
extend net {
    func resolve(host: string) -> Vec<string> or IoError
}
```

<!-- test: skip -->
```rask
let addrs = try net.resolve("example.com")
// ["93.184.216.34", "2606:2800:220:1:248:1893:25c8:1946"]
```

## Resource Safety

| Rule | Description |
|------|-------------|
| **N7: Must consume** | Both `TcpListener` and `TcpConnection` must be closed before scope exit. Compiler rejects unconsumed handles |
| **N8: Double close** | `close()` on already-closed handle is a no-op (supports ensure + explicit close) |
| **N9: Dup duplicates** | `dup()` on a `TcpListener` or `TcpConnection` duplicates the socket's descriptor. The copy is a handle of its own that must be closed too (N7). Closing one copy leaves the others working; the peer sees end of stream once every copy is closed. Out of descriptors, `dup` returns the `IoError`. `clone()` stays refused (mem.linear/L8) |

<!-- test: skip -->
```rask
func handle(conn: TcpConnection) -> void or IoError {
    ensure conn.close()
    let data = try conn.read_bytes()
    try conn.write_bytes(process(data))
}
```

## Error Messages

```
ERROR [std.net/N7]: connection not consumed
   |
3  |  let conn = try listener.accept()
   |        ^^^^ `TcpConnection` is a @resource that must be closed

WHY: Network connections are linear resources to prevent socket leaks.

FIX: Add `ensure conn.close()` after accepting.
```

```
ERROR [std.net/N4]: bind failed
   |
2  |  let listener = try net.tcp_listen("0.0.0.0:8080")
   |                       ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^ IoError.Other("address in use")

WHY: Another process is already listening on this address.
```

## Edge Cases

| Case | Behavior | Rule |
|------|----------|------|
| `close()` on already-closed handle | No-op | N8 |
| Connection not closed | Compile error | N7 |
| Invalid address string | `IoError.Other` | N4, N5 |
| Remote closes during read | `IoError.ConnectionReset` or empty result | N2 |
| `read_text` on non-UTF-8 data | `IoError.Other("invalid UTF-8")` — use `read_bytes` for raw bytes | N6 |
| `close()` fails (rare) | `IoError` returned; `ensure conn.close()` discards it | N8 |
| Write through a dup after closing the original | Works; the peer reads it | N9 |
| Dup never closed | Compile error, like the original | N7, N9 |
| `dup` with no descriptors left | `IoError` (EMFILE) | N9 |
| Write after `shutdown_write()` | `IoError.BrokenPipe` | N10 |
| `shutdown_write()` twice, or after the peer closed | Succeeds | N10 |
| `shutdown_write()` on one dup, write on another | `IoError.BrokenPipe`: the socket stopped sending | N9, N10 |
| `shutdown_write()` while a `BufferedWriter` on another dup holds data | The buffered bytes never arrive; flush the wrapper first | N10, io/B6 |
| Read with a limit, peer silent | `IoError.TimedOut` after the limit; nothing consumed | N11 |
| Write with a limit, peer drains slowly | `IoError.TimedOut` once the whole call passes the limit; part may have been sent | N11 |
| `read_bytes` with a limit, peer trickles | `IoError.TimedOut` once the whole call passes the limit; what arrived is lost | N11 |
| Limit too large to add to the clock | No limit | N11 |
| `tcp_connect(addr, within: t)`, host never answers | `IoError.TimedOut` after the limit | N5 |
| `tcp_connect(addr, within: t)`, `t` zero | `IoError.TimedOut` without trying | N5 |
| Accept on closed listener | `IoError.Other("listener closed")` | N1 |
| UDP datagram over 65507 bytes | `IoError` from `send_to`, nothing sent | U3 |
| UDP datagram to a port nobody bound | Sent; it's gone, and the sender isn't told | U4 |
| DNS resolution for an unknown name | `IoError.Other` | D3 |
| DNS resolution for IP literal | Returns the IP itself | D1 |

---

## Appendix (non-normative)

### Rationale

**N6 (byte transport):** `string` is UTF-8 by construction — binary protocols (TLS records, file transfer) would fail validation or corrupt. Byte signatures match the `Reader`/`Writer` interfaces; `read_text`/`write_text` (`std.io/R3`, `W4`) cover text-protocol call sites.

**N3 (string addresses):** No `SocketAddr` or `IpAddr` types. Simpler API, and parsing can be added later without breaking changes.

**N9 (dup duplicates):** Two names for one socket would let one close it under the other, the use-after-close linearity exists to prevent. A duplicated descriptor gives each handle its own lifetime, so each owes its own `close`, which is what `@resource` already checks. It's `dup`, not `clone`: a clone can't fail and copies, and this one makes a new OS handle that can run out, so it returns `T or IoError`, and `clone` on a resource keeps meaning a compile error everywhere. The cost is that `close` doesn't mean "the connection is over" while a copy lives: a reader on another task holding a dup keeps the peer from seeing end of stream. That's the POSIX model, and the one a program splitting reads and writes across tasks wants. A request-reply loop on one task doesn't need a dup: a `BufferedReader` over the connection writes to it too (io/B7).

**U1 (UDP as linear resource):** Same reasoning as TCP — sockets are OS resources that must be explicitly closed. UDP's connectionless nature doesn't change the resource obligation.

**U3 (no caller buffer):** The first draft had `receive_from(buf)` fill a buffer and return a length, the way the C call does. A fresh `Vec<u8>` per datagram is how TCP's reads already work here, and a `Datagram` with named fields reads better at the call site than a `(usize, string)` tuple. I also dropped `connect`/`send`/`receive`: a connected UDP socket only saves passing the address, and a game client can keep the server's address in a variable.

**D1 (string results):** DNS results are IP address strings, consistent with N3's string address philosophy. Parsing into structured types can be added later.

**N10 (half close):** A server that reads to end of stream before it answers, like the one under N9, can't be talked to without it: a client's only way to end the stream was `close`, and then it can't read the answer. Splitting reads and writes across dups (N9) doesn't help either, since `close` on one copy doesn't end the stream while the reader's copy lives. `shutdown(SHUT_WR)` is that signal. It acts on the socket because that's what the OS does, and a per-handle version would fail the case above: the reader's copy never writes, yet it would hold the stream open. The cost, as with `close` under N9: code handed one copy can end sending for every copy. A connection that's already over counts as shut down, because its write side is gone either way and Linux's ENOTCONN would otherwise make a repeated call fail natively and pass under sim. Only the write side is offered: shutting down reads has no effect the peer can see.

**N11 (time limit):** I went with one limit on the socket rather than a deadline argument on every read. A protocol loop sets it once, and http.rk, which needs a shrinking deadline, passes its own limit to the raw read underneath. It's per call, as Python's `settimeout` is: one `write_text` gets one limit however many times it waits, and a read returns at the first byte. A peer that trickles a byte a second still never trips a ten-second limit on a read loop, so a whole-exchange deadline is the caller's to keep, as `HttpClient.with_timeout` does (std.http/C5). I didn't take Go's absolute `SetDeadline`: the limit lives in the socket so dups share it, and a per-call limit is what a protocol loop sets once and forgets. Acting on the socket matches N10 and is what SO_RCVTIMEO does: a dup handed to a reader task can't keep a limit of its own. `none` rather than a zero `Duration`, because a zero limit reads as "don't wait at all".

### Deferred

- Multicast
- Raw sockets
- `SocketAddr` / `IpAddr` types
- TLS: a package, not the stdlib ([tls.md](../packages/tls.md))
- Unix domain sockets

### See Also

- `std.http` — HTTP/1.1 client and server (application layer)
- `std.io` — `IoError`, `Reader`/`Writer` interfaces
- `mem.resource-types` — `@resource` and `ensure` semantics
