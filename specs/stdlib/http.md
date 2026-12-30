<!-- id: std.http -->
<!-- status: decided -->
<!-- summary: HTTP/1.1 client and server with typed requests, linear server handles -->
<!-- depends: stdlib/net.md, stdlib/io.md, stdlib/time.md, memory/resource-types.md -->

# HTTP

HTTP/1.1 client and server. Convenience functions for simple requests, `HttpClient` for configuration, `HttpServer` for accept loops with linear response handles.

## Types

| Rule | Description |
|------|-------------|
| **T1: Request** | Method, URL, headers, body. Constructable for client, received from server |
| **T2: Response** | Status code, headers, body. Constructable for server, received from client |
| **T3: Headers** | Case-insensitive header map |
| **T4: Method** | Standard HTTP method enum |

<!-- surface -->
```rask
struct Request {
    method: Method
    url: string
    headers: Headers
    body: string
}

struct Response {
    status: u16
    headers: Headers
    body: string
}

enum Method { Get, Head, Post, Put, Delete, Patch, Options }
```

## Headers

| Rule | Description |
|------|-------------|
| **H1: Case-insensitive** | Header name lookup is case-insensitive (`"Content-Type"` matches `"content-type"`) |
| **H2: Multi-value** | Multiple values for the same header are comma-joined per RFC 7230 |

<!-- surface -->
```rask
struct Headers { }

extend Headers {
    func new() -> Headers
    func get(self, name: string) -> string?
    func set(mutate self, name: string, value: string)
    func contains(self, name: string) -> bool
    func remove(mutate self, name: string) -> string?
    func len(self) -> usize
    func iter(self) -> Sequence<(string, string)>
}
```

## Request API

<!-- surface -->
```rask
extend Request {
    func new(method: Method, url: string) -> Request
    func with_header(take self, name: string, value: string) -> Request
    func with_body(take self, body: string) -> Request

    func path(self) -> string                      // URL path before '?'
    func query_param(self, name: string) -> string? // single query parameter
    func query_params(self) -> Map<string, string>  // all query parameters
}
```

## Response API

| Rule | Description |
|------|-------------|
| **R1: Status helpers** | Named constructors for common status codes |
| **R2: Status categories** | `is_ok()`, `is_error()`, `is_redirect()`, `is_client_error()`, `is_server_error()` check status code ranges |

<!-- surface -->
```rask
extend Response {
    // Constructors
    func new(status: u16, body: string) -> Response
    func ok(body: string) -> Response                  // 200
    func json(body: string) -> Response                // 200 + Content-Type: application/json
    func created(body: string) -> Response             // 201
    func no_content() -> Response                      // 204
    func not_found() -> Response                       // 404
    func bad_request(message: string) -> Response      // 400
    func internal_error(message: string) -> Response   // 500
    func redirect(url: string) -> Response             // 302

    // Builder
    func with_status(take self, status: u16) -> Response
    func with_header(take self, name: string, value: string) -> Response

    // Status checks
    func is_ok(self) -> bool            // 200-299
    func is_redirect(self) -> bool      // 300-399
    func is_client_error(self) -> bool  // 400-499
    func is_server_error(self) -> bool  // 500-599
    func is_error(self) -> bool         // 400-599
}
```

## Client

| Rule | Description |
|------|-------------|
| **C1: Module convenience** | `http.get()`, `http.post()` etc. for one-off requests. Uses a shared internal client |
| **C2: Full request** | `http.request(req)` for custom method, headers, body |
| **C3: HttpClient** | Configurable client for timeouts, default headers, connection reuse |
| **C4: Not a resource** | `HttpClient` is not `@resource` — pooled connections close on drop |
| **C5: Whole-request timeout** | `with_timeout(t)` bounds the whole request: connecting, sending, every redirect and reading the full response. Past `t` the call fails with `HttpError.Timeout`. Every client starts at 30 seconds, as the module functions use; `with_timeout(none)` waits as long as the server takes. Name lookup isn't covered |
| **C6: TLS is handed in** | `with_tls(w)` lets the client fetch `https://` URLs: it connects over TCP (port 443 unless the URL names one) and hands the connection to `w` (std.net/N13) with the URL's host and what is left of the C5 limit, so the handshake counts against it. Without `with_tls`, an `https://` URL fails with `HttpError.NoTls`. A failed wrap is `HttpError.Tls(e)`, with the wrapper's error as it came. The client speaks HTTP/1.1 only, so a TLS config that offers other protocols by ALPN has to offer `http/1.1` too. A redirect keeps the scheme its `Location` names. https connections aren't pooled (C4): a pooled `any Connection` would have to be closed, and dropping the client can't |

<!-- surface -->
```rask
extend http {
    func get(url: string) -> Response or HttpError
    func post(url: string, body: string) -> Response or HttpError
    func put(url: string, body: string) -> Response or HttpError
    func delete(url: string) -> Response or HttpError
    func request(request: Request) -> Response or HttpError
}
```

<!-- test: skip -->
```rask
import http

let resp = try http.get("http://api.example.com/users")
if resp.is_ok() {
    println(resp.body)
}
```

### HttpClient

<!-- surface -->
```rask
struct HttpClient { }

extend HttpClient {
    func new() -> HttpClient
    func with_timeout(take self, timeout: Duration?) -> HttpClient
    func with_header(take self, name: string, value: string) -> HttpClient
    func with_max_redirects(take self, n: u32) -> HttpClient
    func with_tls<W: net.Wrap>(take self, take w: W) -> HttpClient

    func get(self, url: string) -> Response or HttpError
    func post(self, url: string, body: string) -> Response or HttpError
    func put(self, url: string, body: string) -> Response or HttpError
    func delete(self, url: string) -> Response or HttpError
    func request(self, request: Request) -> Response or HttpError
}
```

<!-- test: skip -->
```rask
import http
import time

let client = HttpClient.new()
    .with_timeout(Duration.seconds(30))
    .with_header("Authorization", "Bearer token123")

let resp = try client.get("http://api.example.com/users")
```

## Server

| Rule | Description |
|------|-------------|
| **S1: HttpServer** | `http.listen(addr)` returns an `HttpServer` — a TCP listener that parses HTTP/1.1. Linear resource — must close. Free function, parallel to `net.tcp_listen` |
| **S2: Responder** | Linear handle for sending exactly one response per request. Compiler guarantees every accepted request gets a response |
| **S3: Accept loop** | Server yields `(Request, Responder)` pairs. Spawn tasks for concurrent handling. `accept` reads the whole request before it returns, within the read limit (S5) |
| **S5: Read limit** | A request must arrive within the server's read limit, counted from the accepted connection. Every server starts at 30 seconds; `with_read_timeout(t)` changes it and `with_read_timeout(none)` waits as long as the client takes. A client past the limit gets `408 Request Timeout` and the connection closes; `accept` then fails with `HttpError.Timeout` |

<!-- surface -->
```rask
extend http {
    func listen(addr: string) -> HttpServer or HttpError
}

@resource
struct HttpServer { }

extend HttpServer {
    func accept(self) -> (Request, Responder) or HttpError
    func local_addr(self) -> string
    func with_read_timeout(take self, timeout: Duration?) -> HttpServer
    func close(take self) -> void or IoError
}

@resource
struct Responder { }

extend Responder {
    func respond(take self, response: Response) -> void or HttpError
}
```

<!-- test: skip -->
```rask
import http

func main() -> void or Error {
    using Multitasking {
        let server = try http.listen("0.0.0.0:8080")
        ensure server.close()

        loop {
            let (req, responder) = try server.accept()
            spawn {
                ensure responder.respond(Response.internal_error("unhandled"))
                let response = handle(req)
                responder.respond(response)
            }.detach()
        }
    }
}
```

### Convenience Server

| Rule | Description |
|------|-------------|
| **S4: serve** | `http.serve(addr, handler)` — one-line server for simple cases, the same as `http.listen(addr)` then `server.serve(handler)`. The method form serves a server already bound, so one that listened on port `0` can read `local_addr()` before serving; binding again from the address alone leaves a gap where another process can take the port. Spawns a green task per connection, which reads the request (within S5's limit) and then calls the handler, so a client that is slow to send holds up only its own task. Each task gets its own `.clone()` of `handler` (`mem.closures/CV2`), so a handler that writes what it carried is an error at the call (`conc.async/B4`): state shared across requests is a `Shared<T>`. The clone copies what the handler carried, so large read-only state goes in a `Shared` too, which clones as a reference. Requires `using Multitasking`. A failed `listen` is returned as is; a failed `accept` drops that connection and serving goes on, except a cancel (`conc.async/CN3`), which ends `serve` with `HttpError.Io(IoError.Cancelled)` after closing the listener |

<!-- surface -->
```rask
extend http {
    func serve(
        addr: string
        take handler: func(Request) -> Response
    ) -> void or HttpError
}

extend HttpServer {
    func serve(
        take self
        take handler: func(Request) -> Response
    ) -> void or HttpError
}
```

<!-- test: skip -->
```rask
import http

func main() -> void or Error {
    using Multitasking {
        try http.serve("0.0.0.0:8080", handle)
    }
}

func handle(req: Request) -> Response {
    return match req.path() {
        "/health" => Response.ok("ok"),
        "/users" => handle_users(req),
        _ => Response.not_found(),
    }
}

func handle_users(req: Request) -> Response {
    if req.method is Method.Get {
        let users = get_all_users()
        return Response.json(json.encode(users))
    }
    if req.method is Method.Post {
        let user = json.decode<User>(req.body)
            catch _ => return Response.bad_request("invalid json")
        save_user(user)
        return Response.json(json.encode(user)).with_status(201)
    }
    return Response.new(405, "method not allowed")
}
```

## HttpError

<!-- surface -->
```rask
enum HttpError {
    ConnectionFailed(string)
    Timeout
    InvalidUrl(string)
    InvalidResponse(string)
    TooManyRedirects
    NoTls
    Tls(any Error)
    Io(IoError)
}
```

## Error Messages

```
ERROR [std.http/S2]: responder not consumed
   |
5  |  let (req, responder) = try server.accept()
   |              ^^^^^^^^^ `Responder` is a @resource that must respond

WHY: Every accepted HTTP request must get a response. Responder is linear.

FIX: Add `ensure responder.respond(Response.internal_error("unhandled"))` after accepting.
```

```
ERROR [std.http/C1]: request failed
   |
3  |  let resp = try http.get("http://down.example.com")
   |                   ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^ HttpError.ConnectionFailed("connection refused")

WHY: Could not establish TCP connection to the remote host.
```

## Edge Cases

| Case | Behavior | Rule |
|------|----------|------|
| Responder not consumed | Compile error | S2 |
| `ensure` + explicit `respond()` | Safe — ensure's respond is a no-op if already sent | S2 |
| Redirect loop | `HttpError.TooManyRedirects` (default limit: 10) | C1 |
| Invalid URL | `HttpError.InvalidUrl` | C1 |
| `https://` URL, no `with_tls` | `HttpError.NoTls`: TLS is a package ([tls.md](../packages/tls.md)), so the client has to be given one | C6 |
| `https://` URL, wrap fails (bad certificate, handshake) | `HttpError.Tls(e)`, `e` the wrapper's own error | C6 |
| Server trickles the handshake | `HttpError.Timeout` once the C5 limit is spent | C5, C6 |
| Response body too large | Reads fully into memory (no streaming in v1) | T2 |
| Server slower than `with_timeout` | `HttpError.Timeout`, whichever step it was on | C5 |
| No `with_timeout` call, or a module function | `HttpError.Timeout` after 30 seconds | C5 |
| Malformed HTTP response | `HttpError.InvalidResponse` | C1 |
| Client sends no request, or too slowly | `408 Request Timeout` and the connection closes, after the read limit (30 seconds unless `with_read_timeout` says otherwise); `accept` fails with `HttpError.Timeout`, `serve` goes on | S5 |
| Server accept on closed server | `HttpError.Io(IoError.Other("server closed"))` | S1 |
| Request with no Content-Type | Header absent, body sent as-is | T1 |

---

## Appendix (non-normative)

### Rationale

**S2 (linear Responder):** I wanted the compiler to guarantee every request gets a response. Forgetting to respond is a common server bug — the client hangs, the connection leaks. Making Responder `@resource` catches this at compile time. The `ensure` pattern provides a fallback response for error paths.

**C4 (HttpClient not @resource):** Connection pools are an optimization, not a correctness obligation. Forcing `.close()` on every client adds ceremony for the 99% case. Pooled connections close on drop — this is the one place I'm OK with implicit cleanup because there's no data loss risk.

**C5 (whole-request timeout):** I made the limit cover the whole exchange, not each socket wait. A per-wait limit lets a server that sends one byte every few seconds hold a request forever, and "this call returns within 30 seconds" is what a caller actually wants. Underneath, each read and write is given whatever is left of the deadline (std.net/N11). The 30-second default is the same for `http.get` and `HttpClient.new()`: adding a header by switching to a client shouldn't quietly take the limit away.

**C6 (TLS handed in):** TLS lives in a package (pkg.tls), so the client can't make a TLS connection on its own; it can only be given something that does. I put the seam after the TCP connect, not at the dial. The client keeps doing what it already does (name lookup, the default port, the deadline) and the package only does the handshake, and a proxy tunnel can go in front of it later. The handshake gets the rest of the deadline, or a server trickling its certificates would get around C5. The wrapped connection comes back as an `any net.Connection`, a `@resource` box, so a request that fails halfway still has to close it, the same as plain TCP. `HttpError.Tls` keeps the wrapper's error whole: a certificate that doesn't match is the error people actually debug, and they need to branch on which one it was. `with_tls` is generic so the call site is `with_tls(tls.Config.new())`, with no cast; the client boxes it.

**C1 (shared internal client):** Module-level functions (`http.get`, etc.) reuse a shared internal client for connection pooling. Without this, every call does a fresh TCP handshake. Use `HttpClient.new()` when you need isolation or custom settings.

**S5 (read limit):** One client that connects and sends nothing used to stall `serve` for good: the accept loop sat in that client's read and every other connection waited behind it (#2727). Reading in the connection's own task fixes the stall, but without a limit each silent client still holds a task and a descriptor forever, so the limit is there too. 30 seconds matches the client's C5 default. The manual `accept` loop reads before it returns, so the limit is what keeps one silent client from holding it up for longer than that.

**S4 (serve):** Covers the common pattern of "listen, accept in a loop, spawn a task per request." Three lines instead of ten. For anything more complex (graceful shutdown, connection limits), use `http.listen` and the accept loop directly.

### Deferred

- HTTP/2
- WebSockets
- Streaming request/response bodies
- Server-sent events
- Cookie jar
- Proxy support
- Client certificate authentication

### Validation

This spec enables validation target #1 (HTTP JSON API server):

<!-- test: skip -->
```rask
import http
import json

struct User {
    public id: u64
    public name: string
    public email: string
}

func main() -> void or Error {
    using Multitasking {
        try http.serve("0.0.0.0:8080", handle)
    }
}

func handle(req: Request) -> Response {
    return match req.path() {
        "/health" => Response.ok("ok"),
        "/users" => match req.method {
            Method.Get => {
                let users = db_list_users()
                Response.json(json.encode(users))
            },
            Method.Post => {
                let user = json.decode<User>(req.body)
                    catch _ => return Response.bad_request("invalid json")
                let saved = db_create_user(user)
                Response.json(json.encode(saved)).with_status(201)
            },
            _ => Response.new(405, "method not allowed"),
        },
        _ => Response.not_found(),
    }
}
```

### See Also

- `std.net` — TCP/UDP transport layer
- `std.io` — `IoError`, `Reader`/`Writer` interfaces
- `std.json` — JSON encoding/decoding for request/response bodies
- `std.time` — `Duration` for timeouts
- `mem.resource-types` — `@resource` and `ensure` semantics
