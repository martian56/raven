# std.http

A small HTTP/1.1 **client** and **server**, both built on [std.net](net.md).
The client sends `GET`, `POST`, `PUT`, `DELETE`, `PATCH`, and `HEAD` requests
and hands back a captured response. Every call returns
`Result[HttpResponse, Error]`, so transport failures (DNS, connect, timeout)
come back as an [std.error](error.md) `Error` you handle with `match`. The
server (`Server`, `Request`, `Response`, `Method`) lets you route requests to
handler functions; jump to [Server](#server) below.

```rust
from std.http import get

fun main() {
    match get("https://example.com") {
        case Ok(resp) { print(resp.status_code) } // 200
        case Err(e) { print("request failed") }
    }
}
```

## Importing

```rust
from std.http import get, post, put, delete, patch, head, request, request_with_timeout, stream
```

Select the functions you use. The `HttpResponse` type comes in with the
module and needs no separate selector.

Every client call shares one connection pool, so requests to the same host
reuse kept-alive connections instead of opening a new one each time, across
calls and goroutines. A request with no timeout of its own gives up after 120
seconds overall.

## The response type

### `class HttpResponse`

```rust
class HttpResponse {
    status_code: int
    status_text: str
    headers: str
    body: str
}
```

| Field | Meaning |
|-------|---------|
| `status_code` | The HTTP status as an `int`, for example `200` or `404`. |
| `status_text` | The reason phrase, for example `"OK"` or `"Not Found"`. |
| `headers` | Response headers as `Key: Value` lines joined by `\n`. |
| `body` | The full response body as a `str`. |

Read the fields directly off the value once you have unwrapped the `Ok`
case, or use its methods:

| Method | Returns |
|--------|---------|
| `r.is_success()` | whether the status is 2xx (`is_redirect`, `is_client_error`, and `is_server_error` cover 3xx, 4xx, and 5xx) |
| `r.header(name)` | a header as an `Option[str]`, case-insensitive; repeats are joined with `, ` |
| `r.header_all(name)` | every value of a header, as a `list[str]` |
| `r.header_map()` | all headers as a `dict[str, list[str]]` keyed by lowercase name |
| `r.text()` | the body |
| `r.json()` | the body decoded into a `FromJson` type, as a `Result` |
| `r.json_value()` | the body parsed to a `JsonValue` |
| `r.error_for_status()` | `Ok(r)` below 400, otherwise an `Err` of kind `"http_status"` (like `raise_for_status`) |

```rust
from std.http import get
from std.json import FromJson

@derive(FromJson)
class User {
    name: str
}

fun main() {
    match get("https://api.example.com/users") {
        case Ok(r) {
            print(r.status_code, r.header("content-type"))
            match r.error_for_status() {
                case Ok(_) {
                    let users: list[User] = r.json().unwrap_or([])
                    print(users.len())
                }
                case Err(e) { print(e.message) }
            }
        }
        case Err(e) { print("request failed: ${e.message}") }
    }
}
```

## A 404 is not an error

A non-2xx HTTP status (404, 500, and the like) is a successful request that
returned a response, so it takes the `Ok` path with `status_code` set to the
server's value. Only transport failures (DNS, connect, timeout, malformed
response) take the `Err` path. Inspect `status_code` yourself to tell a 200
from a 404:

```rust
from std.http import get

fun main() {
    match get("https://example.com/missing") {
        case Ok(resp) { print(resp.body) if resp.status_code == 200 else print("server returned ${resp.status_code}") }
        case Err(e) { print("could not reach server") }
    }
}
```

## Requests

### `get(url: str) -> Result[HttpResponse, Error]`

Send a `GET` to `url`. No request body.

```rust
from std.http import get

fun main() {
    match get("https://example.com") {
        case Ok(resp) {
            print(resp.status_code) // 200
            print(resp.body)
        }
        case Err(e) { print("request failed") }
    }
}
```

### `post(url: str, body: str) -> Result[HttpResponse, Error]`

Send `body` to `url` with a `POST`.

```rust
from std.http import post

fun main() {
    match post("https://example.com/items", "{\"name\":\"raven\"}") {
        case Ok(resp) { print(resp.status_code) }
        case Err(e) { print("request failed") }
    }
}
```

### `put(url: str, body: str) -> Result[HttpResponse, Error]`

Send `body` to `url` with a `PUT`.

### `delete(url: str) -> Result[HttpResponse, Error]`

Send a `DELETE` to `url`. No request body.

### `patch(url: str, body: str) -> Result[HttpResponse, Error]`

Send `body` to `url` with a `PATCH`, for a partial update.

```rust
from std.http import patch

fun main() {
    match patch("https://example.com/items/1", "{\"name\":\"raven\"}") {
        case Ok(resp) { print(resp.status_code) }
        case Err(e) { print("request failed") }
    }
}
```

### `head(url: str) -> Result[HttpResponse, Error]`

Send a `HEAD` to `url`. The response carries the status and headers but no
body, so `resp.body` is empty. Use it to check status or read headers without
transferring the payload.

```rust
from std.http import head

fun main() {
    match head("https://example.com") {
        case Ok(resp) {
            print(resp.status_code) // 200
            print(resp.headers)
        }
        case Err(e) { print("request failed") }
    }
}
```

### `request(method: str, url: str, body: str, headers: str) -> Result[HttpResponse, Error]`

The general form the others delegate to. `method` is the HTTP verb
(`"GET"`, `"POST"`, and so on), `body` is the request body (pass `""` for
none), and `headers` is a `str` of `Key: Value` lines separated by `\n`
(pass `""` for none). Use `request` when you need a custom method or
request headers.

```rust
from std.http import request

fun main() {
    let headers = "Accept: application/json\nX-Token: secret"
    match request("GET", "https://example.com/api", "", headers) {
        case Ok(resp) { print(resp.body) }
        case Err(e) { print("request failed") }
    }
}
```

`get`, `post`, `put`, and `delete` are thin wrappers: `get` and `delete`
pass `""` for both body and headers, while `post` and `put` pass your body
and `""` for headers.

### `request_with(method, url, body, headers: dict[str, str], timeout_ms = 0)`

Like `request`, with the headers as a dict. A header name that is not a valid
token, or a value holding a line break, is an `Err` instead of being sent, so
a value taken from user input cannot inject headers. `get_with(url, params,
headers)` adds `params` as a percent-encoded query string, and
`with_query(url, params)` builds that URL on its own.

```rust
from std.http import request_with, get_with

fun main() {
    let r = request_with("GET", "https://example.com/api", "", {"Accept": "application/json"})
    print(r.is_ok())
    let s = get_with("https://example.com/search", {"q": "raven lang"}, {"X-Token": "abc"})
    print(s.is_ok())
}
```

### `request_ctx(ctx, method, url, body, headers) -> Result[HttpResponse, Error]`

Like `request`, but bounded by a [`Context`](sync.md): the context's deadline
caps the request, and a cancel returns an `Err` of kind `"cancelled"` at once
(the abandoned request finishes in the background). A handler passes
`req.ctx()` so its outgoing calls stop when its client leaves.
`Client.send_ctx` and `Client.get_ctx` do the same for a client.

```rust
from std.http import request_ctx
from std.sync import background

fun main() {
    let ctx = background().with_timeout(2000)
    match request_ctx(ctx, "GET", "https://example.com/slow", "", "") {
        case Ok(r) { print(r.status_code) }
        case Err(e) { print(e.kind) } // "deadline" after two seconds
    }
}
```

### `request_with_timeout(method, url, body, headers, timeout_ms) -> Result[HttpResponse, Error]`

Like `request`, with an overall deadline for connecting, sending, and reading
the complete response body. A positive `timeout_ms` replaces the default;
zero or a negative value keeps the normal client timeouts. A deadline failure
is an `Err` with error kind `"http"`.

```rust
from std.http import request_with_timeout

fun main() {
    match request_with_timeout(
        "POST",
        "https://example.com/infer",
        "{\"prompt\":\"hello\"}",
        "Content-Type: application/json",
        120000,
    ) {
        case Ok(resp) { print(resp.body) }
        case Err(e) { print("request failed: ${e.message}") }
    }
}
```

Use this form for endpoints that legitimately take longer than the default,
such as model inference. It still buffers the entire response; use `stream`
when the body should be consumed as it arrives.

## A client with defaults

`Client.new(base_url)` holds a base URL, default headers, and a timeout, like
a `requests.Session`. Paths are joined to the base URL. `with_header`,
`with_bearer(token)`, and `with_timeout_ms` return a new client with that
default and leave the original unchanged, so `api.with_bearer(t).get(path)`
adds the token for that call only; `get`, `delete`,
`post`, `put`, and `patch` send a request (the last three send their body as
JSON), `get_with(path, params, headers)` adds a query string and headers, and
`send(method, path, body, extra_headers)` covers the rest. Extra headers
replace defaults of the same name in any casing, and an invalid header is an
`Err`. A gzip response is decoded for you.

```rust
from std.http import Client

fun main() {
    let api = Client.new("https://api.example.com/v1").with_bearer("token").with_timeout_ms(5000)
    match api.get("/orders?page=2") {
        case Ok(r) { print(r.status_code) }
        case Err(e) { print("request failed: ${e.message}") }
    }
}
```

## Streaming responses

### `stream(method, url, body, headers, timeout_ms) -> Result[HttpStream, Error]`

Open a request without buffering its complete body. The returned `HttpStream`
already contains `status_code`, `status_text`, and `headers`. Its timeout is
per connection/read operation rather than an overall stream deadline, so a
healthy server-sent-event stream can remain open indefinitely.

```rust
class HttpStream {
    id: int
    status_code: int
    status_text: str
    headers: str
}
```

Call `read_chunk()` repeatedly. It returns at most 8 KiB, `Ok("")` at the end
of the body, or `Err` for a failed or timed-out read. Only one goroutine should
read a stream at a time. Always call `close()` when finished to release the
connection and runtime handle.

```rust
from std.http import stream

fun main() {
    match stream("GET", "https://example.com/events", "", "", 30000) {
        case Ok(body) {
            var done = false
            while not done {
                match body.read_chunk() {
                    case Ok(chunk) {
                        if chunk.length() == 0 {
                            done = true
                        } else {
                            print(chunk)
                        }
                    }
                    case Err(e) {
                        print("stream failed: ${e.message}")
                        done = true
                    }
                }
            }
            body.close()
        }
        case Err(e) { print("could not open stream: ${e.message}") }
    }
}
```

A non-2xx response still opens successfully, letting you read its error body.
Only DNS, connection, TLS, timeout, or malformed-response failures return
`Err` from `stream` itself.

## Worked example: fetch and report

This GETs a URL, reports the status, and prints the body only on a 200.

```rust
from std.http import get

fun fetch(url: str) {
    match get(url) {
        case Ok(resp) {
            print("status: ${resp.status_code} ${resp.status_text}")
            if resp.status_code == 200 {
                print(resp.body)
            }
        }
        case Err(e) { print("error reaching ${url}") }
    }
}

fun main() {
    fetch("https://example.com")
}
```

## Server

The server side of `std.http` runs an HTTP/1.1 endpoint. You build a routing
table on a `Server`, then `listen`. A handler is a function from a `Request` to
a `Response`.

```rust
from std.http import Server, Request, Response

fun hello(req: Request) -> Response {
    return Response.text("Hello, ${req.param("name")}!")
}

fun main() {
    let app = Server.new()
    app.get("/", (req: Request) -> Response => Response.html("<h1>Raven[/h1]"))
    app.get("/hello/:name", hello)
    app.post("/echo", (req: Request) -> Response => Response.json_raw(req.body))
    match app.listen(8080) {
        case Ok(_) {}
        case Err(e) { print(e.message) }
    }
}
```

`listen` binds the address and blocks, accepting connections and serving each
in its own goroutine, so connections are handled concurrently.

### Listening

| Method | Binds |
|--------|-------|
| `app.listen(port)` | `127.0.0.1:port` |
| `app.listen_on(host, port)` | `host:port`; use `"0.0.0.0"` for every interface, and an IPv6 host such as `"::"` needs no brackets |
| `app.listen_addr(addr)` | an address string, `"host:port"` or `"[v6]:port"` |
| `app.listen_tls(port, cfg)`, `app.listen_tls_on(host, port, cfg)`, `app.listen_tls_addr(addr, cfg)` | the same, serving HTTPS with a `TlsServerConfig` from [std.tls](tls.md) |

Each returns `Result[Listening, Error]`. A failed bind (the port is taken, the
host is not local) is an `Err` right away. Once bound, the server prints
`listening on http://127.0.0.1:8080` to stderr and blocks until `shutdown`, then
returns `Ok` with where it listened:

```rust
class Listening {
    host: str
    port: int
    secure: bool = false
}
```

`Listening.url()` gives the base URL (`https://` for a TLS server). Port `0` asks the system for a free port.
Since `listen` blocks, read the real port from another goroutine with
`app.wait_listening()`, which waits for the bind and returns the same
`Listening` (or the bind error):

```rust
from std.http import Server, Request, Response, get

fun main() {
    let app = Server.new()
    app.get("/", (req: Request) -> Response => Response.text("ok"))
    spawn {
        let _ = app.listen(0)
    }
    match app.wait_listening() {
        case Ok(at) {
            match get(at.url()) {
                case Ok(r) { print(r.body) }
                case Err(e) { print(e.message) }
            }
        }
        case Err(e) { print(e.message) }
    }
    app.shutdown()
}
```

An HTTPS server loads its certificate chain and key once and runs each
connection's TLS handshake on that connection's goroutine, bounded by the
read timeout (10 seconds when there is none). A client that fails the
handshake is dropped without disturbing the others. For local development,
`std.tls.self_signed` makes a certificate:

```rust
from std.http import Server, Request, Response
from std.tls import server_config

fun main() {
    let app = Server.new()
    app.get("/", (req: Request) -> Response => Response.text("secure"))
    match server_config("cert.pem", "key.pem") {
        case Ok(cfg) {
            match app.listen_tls(8443, cfg) {
                case Ok(at) { print("stopped serving", at.url()) }
                case Err(e) { print(e.message) }
            }
        }
        case Err(e) { print(e.message) }
    }
}
```

A handshake counts as an idle connection, so `shutdown` ends it at once.
Request contexts (`req.ctx()`) work the same over TLS, client hang-up
included.

`with_logging(false)` silences the server's own stderr lines: the `listening
on` line, accept errors (the accept loop backs off from 5 ms up to 1 s while
they persist), and failed handlers.

### Access log

`with_access_log()` turns on a one-line-per-request log to stderr, returning
the server so it chains onto `Server.new()`. Each served request prints its
method, target, status code, body size, and how long the handler chain took:

```rust
from std.http import Server, Request, Response

fun main() {
    let app = Server.new().with_access_log()
    app.get("/", (req: Request) -> Response => Response.text("ok"))
    match app.listen(8080) {
        case Ok(_) {}
        case Err(e) { print(e.message) }
    }
}
```

```text
GET / 200 2B 0ms
GET /missing?x=1 404 9B 0ms
```

The log is written at the single point every request passes through, so it
covers every route without a line in each handler. It is off by default.

### Timeouts

A `Server` bounds how long one slow client can hold a connection, so an idle or
trickling client cannot pin a goroutine open indefinitely. Read and write
timeouts both default to **30 seconds** and are set in seconds:

<!-- check: skip -->

```rust
let app = Server.new().with_timeout(15) // both read and write -> 15s
// or set them separately:
let app2 = Server.new().with_read_timeout(10).with_write_timeout(30)
```

`0` disables a timeout (the connection may then block forever on a slow
client). The read timeout bounds each read of the request line, headers, and
body; the write timeout bounds each write of the response. When a read times
out the server closes the connection instead of waiting.

`with_request_timeout(seconds)` bounds reading a whole request, headers and
body together (60 seconds by default), so a client that trickles one byte at a
time cannot hold a connection open. A body that misses it is answered with
`408 Request Timeout`.

A client that sends `Expect: 100-continue` gets `100 Continue` before the
server reads the body, so it does not wait out its own timer first.

### Keep-alive

Connections are kept alive by default: an HTTP/1.1 client can send several
requests over one connection instead of reconnecting each time, which is faster
and is what browsers and HTTP libraries expect. The server reuses the
connection unless the client sends `Connection: close` (an HTTP/1.0 client must
opt in with `Connection: keep-alive`). Each response carries the matching
`Connection` header, and a kept-alive connection that sends no new request
for 15 seconds is closed. `with_idle_timeout(seconds)` changes that; `0` uses
the read timeout instead. HTTP pipelining is supported: bytes read past one request are
carried into the next parse, so a client may send several requests back to back
on one connection and read the responses in order.

### Graceful shutdown

`shutdown()` stops the server cleanly: it stops accepting new connections, lets
the requests already in flight finish, and then `listen` returns. Because
`listen` blocks, call `shutdown` from another goroutine:

```rust
from std.http import Server, Request, Response
from std.sync import sleep_millis

fun main() {
    let app = Server.new()
    app.get("/", (req: Request) -> Response => Response.text("ok"))
    // Stop cleanly from another goroutine (here after a delay; in a real
    // program on some condition):
    spawn {
        sleep_millis(5000)
        app.shutdown()
    }
    let _ = app.listen(8080) // returns once in-flight requests drain
    print("stopped")
}
```

Idle keep-alive connections are closed as soon as `shutdown` is called, so a
browser or a pooling client holding a connection open does not delay the stop.
A request in progress finishes and gets `Connection: close`. To bound the wait
for slow requests, set `with_shutdown_timeout(seconds)`: connections still busy
at the deadline are closed and `listen` returns. The default waits for them.

`shutdown` is safe to call more than once, and a stopped server can `listen`
again. It works on a server bound to port `0` too: it closes the listener,
which wakes the blocked accept. It is the clean way to stop a server
in a test (start it in a goroutine, exercise it, then shut it down) or to wire
up a controlled stop. To trigger it from inside a request handler, have the
handler call a named function that calls `app.shutdown()`, since a handler
closure is a single expression.

### Routing

Register a handler per method with `get`, `post`, `put`, `delete`, `patch`,
`head`, or `options` (or the general `route(method, pattern, handler)`), and
`all(pattern, handler)` for every method. Routes are tried in the order you
register them; the first match wins.

When no route matches the method, the server answers for you:

- `HEAD` runs the `GET` route for the path and sends its headers without the
  body.
- `OPTIONS` gets `204 No Content` with an `Allow` header listing the methods
  the path supports.
- Any other method on a path that has routes gets `405 Method Not Allowed`
  with `Allow`.
- A path with no routes gets `404`, and a method the server does not know
  gets `501 Not Implemented`.

`app.not_found(handler)` replaces the plain 404 for paths no route matches,
including files a `static` mount does not have.

`dispatch(routes, req)` (the router itself), `match_path(pattern, path)`, and
`parse_query(qs, out)` are public for tests and custom servers.

A path segment written `:name` is a **capture**: it matches any single segment
and binds it under that name, read in the handler with `req.param("name")`.

<!-- check: skip -->

```rust
app.get("/users/:id", show_user) // /users/42  -> param("id") == "42"
app.get("/users/:id/posts/:slug", show) // two captures
```

Captures are percent-decoded: `/users/John%20Doe` gives `param("name") ==
"John Doe"`. `req.path` keeps the raw path. A request in absolute form
(`GET http://host/users/1`, as sent to a proxy) routes by its path.

Each registered route is a `Route` (`method`, `pattern`, and `handler`). The
matcher is exported as `match_path(pattern, path)`, which returns the
captures as `Some(dict)` or `None` when the path does not match:
`match_path("/users/:id", "/users/42")` is `Some({"id": "42"})`.

### Handlers

A handler is a value of type `fun(Request) -> Response`. Use a named function
for anything with more than one statement, or a single-expression closure for a
one-liner:

<!-- check: skip -->

```rust
fun show_user(req: Request) -> Response {
    let id = req.param("id")
    return Response.text("user ${id}")
}

app.get("/users/:id", show_user)
app.get("/ping", (req: Request) -> Response => Response.text("pong"))
```

### Handlers that return errors

A handler that returns `Result[Response, Error]` can use `?`. Adapt it with
`app.handle(f)`; an `Err` goes to the server's error handler:

```rust
from std.http import Server, Request, Response
from std.error import error_kind

@derive(ToJson, FromJson)
class User {
    name: str
    age: int
}

fun create_user(req: Request) -> Result[Response, Error] {
    let user: User = req.json()? // bad JSON becomes a 400
    if user.age < 0 {
        return Err(error_kind("bad_request", "age must not be negative"))
    }
    return Ok(Response.created_json(user))
}

fun main() {
    let app = Server.new()
    app.post("/users", app.handle(create_user))
    match app.listen(8080) {
        case Ok(_) {}
        case Err(e) { print(e.message) }
    }
}
```

The default error handler maps the error kind to a status: `json` and
`bad_request` to 400 (with the message as the body), `unauthorized` 401,
`forbidden` 403, `not_found` 404, `conflict` 409, and anything else to a 500
whose details go to the server log, not the client. Replace it with
`app.on_error(f)`, where `f` is a `fun(Request, Error) -> Response`.

### Routers

A `Router` groups routes with their own middleware; `app.mount(prefix,
router)` attaches them under a path prefix. A router has the same `get`,
`post`, `put`, `delete`, `patch`, `head`, `options`, `all`, and `use` methods,
and `router.mount` nests another router. Its routes are copied when mounted, so
add them first.

```rust
from std.http import Server, Router, Request, Response

fun show(req: Request) -> Response {
    return Response.text("item ${req.param_int("id").unwrap_or(0)}")
}

fun audit(req: Request, next: fun(Request) -> Response) -> Response {
    print("item ${req.param("id")} requested")
    return next(req)
}

fun main() {
    let items = Router.new()
    items.use(audit)
    items.get("/:id", show)
    let app = Server.new()
    app.mount("/api/items", items) // GET /api/items/7
}
```

Middleware has three scopes:

| Added with | Runs | Sees `req.params` |
|------------|------|-------------------|
| `app.use(mw)` | for every request, before routing | no |
| `app.use_at(prefix, mw)` | for paths under `prefix` (`/api` covers `/api/x`, not `/apis`), before routing | no |
| `router.use(mw)` | for the router's routes, after routing | yes |
| `wrap(mw, handler)` | for one route: `app.get("/admin", wrap(require_admin, dashboard))` | yes |

`use_at` matches the path the way routing does, so `//api/x` and `/%61pi/x`
count as under `/api`. `req.path` is the raw path: do not guard routes with a
check such as `req.path.starts_with("/admin")`, which those forms get past.

### CORS

`cors(origin)` is middleware for cross-origin requests. Pass `"*"`, one origin,
or a comma-separated list:

```rust
from std.http import Server, cors

fun main() {
    let app = Server.new()
    app.use(cors("https://app.example.com"))
}
```

A preflight (`OPTIONS` with `Access-Control-Request-Method`) from an allowed
origin is answered with 204, the allowed methods, the requested headers, and
`Access-Control-Max-Age: 86400`. Other responses to an allowed origin gain
`Access-Control-Allow-Origin` and `Vary: Origin`. A request from an origin not
listed passes through without CORS headers, so the browser blocks it.

### `class Request`

```text
class Request {
    method: Method
    path: str
    version: str
    headers: dict[str, str] // keys lowercased
    params: dict[str, str] // captured :name segments
    query: dict[str, str] // decoded query string
    body: str
    context: dict[str, str] // values set by middleware (see below)
    target: str // the raw request target, path and query string
    ip: str // the client address
}
```

`req.ctx()` returns a [`Context`](sync.md) for the request. It is cancelled
when the client disconnects, when the shutdown timeout closes the connection,
or once the response has been sent, and with
`app.with_handler_timeout(seconds)` it also gets a deadline that many seconds
after the handler starts. Pass it to `request_ctx`, `recv_ctx`, `ctx.sleep`,
or a `Select` so work for a client that left stops early. A client that
half-closes its side of the connection after sending the request counts as
gone. The context is made on first use, so a handler that never calls `ctx()`
pays nothing for it. A task that calls `ctx()` after the response was sent gets
a context that has already ended.

```rust
from std.http import Server, Request, Response

fun report(req: Request) -> Response {
    let ctx = req.ctx()
    if not ctx.sleep(3000) {
        return Response.text("client left") // nobody reads this
    }
    return Response.text("done")
}

fun main() {
    let app = Server.new().with_handler_timeout(10)
    app.get("/report", report)
    let _ = app.listen(8080)
}
```

`req.ip` is the socket's peer address. Behind a proxy you control, call
`app.with_trust_proxy()` to take it from the first `X-Forwarded-For` entry
instead. Use it only when the proxy replaces that header. Many proxies append
to it, and then the first entry is whatever the client sent.

A header sent more than once arrives as one comma-separated value (`Cookie`
lines are joined with `"; "`).

The accessors return `""` when a key is absent, so you can use them without
unwrapping an `Option`:

| Method | Returns |
|--------|---------|
| `req.header(name)` | a request header (case-insensitive), `""` if absent |
| `req.param(name)` | a captured path segment, `""` if absent |
| `req.query_value(name)` | a query-string value, `""` if absent |
| `req.query_opt(name)` | a query-string value as an `Option[str]` |
| `req.query_int(name)` | a query-string value parsed as an `Option[int]` |
| `req.query_all(name)` | every value of a repeated key (`?tag=a&tag=b`), as a `list[str]` |
| `req.query_string()` | the raw query string after `?` |
| `req.param_int(name)` | a captured path segment parsed as an `Option[int]` |
| `req.form()` | an `application/x-www-form-urlencoded` body as a `dict[str, str]` (empty for other content types) |
| `req.cookie(name)` | a cookie value as an `Option[str]` (see Cookies) |
| `req.bearer_token()` | the token from `Authorization: Bearer`, as an `Option[str]` |

<!-- check: skip -->

```rust
fun search(req: Request) -> Response {
    let q = req.query_value("q") // /search?q=birds -> "birds"
    let auth = req.header("authorization")
    return Response.text("query: ${q}")
}
```

### `class Response`

Build a response with a constructor, then refine it with chaining builders.

```rust
class Response {
    status: int
    headers: dict[str, str]
    body: str
}
```

| Constructor | Status | Content-Type |
|-------------|--------|--------------|
| `Response.ok(body)` / `Response.text(body)` | 200 | `text/plain` |
| `Response.html(body)` | 200 | `text/html` |
| `Response.json(value)` | 200 | `application/json` (serializes a `ToJson` value, see below) |
| `Response.json_raw(body)` | 200 | `application/json` (body is already JSON text) |
| `Response.file(path)` | 200 / 404 | from the file extension (see below) |
| `Response.created(body)` | 201 | `text/plain` |
| `Response.created_json(value)` | 201 | `application/json` |
| `Response.no_content()` | 204 | none |
| `Response.not_found()` | 404 | `text/plain` |
| `Response.bad_request(msg)` | 400 | `text/plain` |
| `Response.unauthorized(msg)` | 401 | `text/plain` |
| `Response.forbidden(msg)` | 403 | `text/plain` |
| `Response.conflict(msg)` | 409 | `text/plain` |
| `Response.unprocessable(msg)` | 422 | `text/plain` |
| `Response.too_many_requests(msg)` | 429 | `text/plain` |
| `Response.server_error(msg)` | 500 | `text/plain` |
| `Response.redirect(location)` | 302 | sets `Location` |
| `Response.redirect_with(code, location)` | `code` (301, 303, 307, 308) | sets `Location` |
| `Response.status(code)` | `code` | none; finish with `json_body` or `text_body` |
| `Response.with_body(status, body)` | any | none |
| `Response.stream(content_type, f)` | 200 | `content_type`; `f` writes the body (see Streaming) |
| `Response.stream_sized(content_type, length, f)` | 200 | as `stream`, with a known `Content-Length` |
| `Response.sse(f)` | 200 | `text/event-stream` |
| `Response.websocket(req, f)` | 101 / 426 / 400 | upgrades to a WebSocket (see WebSockets) |

The builders return the response, so they chain:

<!-- check: skip -->

```rust
fun create(req: Request) -> Response {
    return Response.created(req.body).header("X-Created-By", "raven")
}
```

| Builder | Effect |
|---------|--------|
| `resp.header(name, value)` | set a response header, replacing any earlier value under any casing |
| `resp.content_type(value)` | set `Content-Type` |
| `resp.status_code(code)` | replace the status code |
| `resp.json_body(value)` | replace the body with `value` as JSON |
| `resp.text_body(text)` | replace the body with plain text |
| `resp.append_header(name, value)` | add to a header, joining with `, ` |

`Response.status(404).json_body(err)` builds any status with a JSON body.

The server adds `Content-Length` and `Connection` (`keep-alive` or `close`)
when it writes the response.

### Working with JSON

`Response.json(value)` serializes any value whose type implements
[`ToJson`](json.md), so a `@derive(ToJson)` class or enum, a `list`, a
`dict[str, T]`, a `JsonValue`, an `Option`, or a scalar, and sets
`application/json`. No string-building, no manual escaping:

<!-- check: skip -->

```rust
@derive(ToJson, FromJson)
class User {
    name: str
    age: int
}

fun show_user(req: Request) -> Response {
    return Response.json(User(name: "Ada", age: 36)) // {"name":"Ada","age":36}
}
```

To read a JSON request body into a class, use `req.json[T]()`, which decodes
the body through the type's `FromJson` impl. Decoding failures (bad JSON, a
missing or mistyped field) come back as an `Error`:

<!-- check: skip -->

```rust
fun create_user(req: Request) -> Response {
    return match req.json[User]() {
        case Ok(user) { Response.json(user).status_code(201) }
        case Err(e) { Response.bad_request(e.message()) }
    }
}
```

The type can also come from an annotation, `let user: User = req.json()?`, and
`decode[User](req.body)` from [std.json](json.md) does the same thing without a
request. For ad-hoc access when a class is overkill, `req.json_value()` returns
the body as a `JsonValue`.

### Serving files

`Response.file(path)` reads a file and serves it with a `Content-Type` chosen
from its extension, in any case: text types (`html`, `css`, `js`, `mjs`,
`json`, `map`, `svg`, `txt`, `csv`, `md`, `xml`), images (`png`, `jpg`, `gif`,
`webp`, `avif`, `ico`), fonts (`woff`, `woff2`, `ttf`, `otf`), `wasm`, `pdf`,
`zip`, `gz`, audio and video (`mp3`, `wav`, `mp4`, `webm`); otherwise
`application/octet-stream`. A missing file is a 404. A file up to 1 MiB is
read into memory whole; a larger one is streamed in 64 KiB pieces with its
`Content-Length`.

`Server.static(prefix, dir)` mounts a directory: it serves
`GET <prefix>/<path>` (and HEAD) from `<dir>/<path>`, subdirectories included.
A directory, or the prefix itself, serves its `index.html`, and a prefix of
`"/"` serves the whole site. Each file carries `Last-Modified`, and a request
with a matching `If-Modified-Since` gets `304 Not Modified`.
`static_with(prefix, dir, max_age)` adds `Cache-Control: public,
max-age=<max_age>`. Names are percent-decoded, then parent references (`..`),
backslashes, drive markers, control bytes, and symlinks are refused, so a
request cannot escape `dir`. Dotfiles and dot directories (`.env`,
`.git/config`) are hidden by default, as in Express's `serve-static`; pass
`static_with(prefix, dir, dotfiles: true)` to serve them, for example for
`/.well-known/`. A missing or hidden file goes to the `not_found` handler.

A route segment written `:name` matches one path segment; `*name` as the last
segment matches the rest of the path, slashes and all
(`/assets/*file` matches `/assets/css/main.css` with `file` = `css/main.css`).

```rust
from std.http import Server, Request, Response

fun main() {
    let app = Server.new()
    app.static("/static", "public") // GET /static/style.css -> public/style.css
    app.get("/", (req: Request) -> Response => Response.file("public/index.html"))
    match app.listen(8080) {
        case Ok(_) {}
        case Err(e) { print(e.message) }
    }
}
```

Paths are relative to the process's working directory. The handler that
`static` registers calls `serve_from(dir, req)`, which serves the request's
`file` capture from `dir`; a route of your own written with a `*file` segment
can call it too and gets the same path checks.

### `enum Method`

```rust
enum Method {
    Get,
    Post,
    Put,
    Delete,
    Patch,
    Head,
    Options,
    Unknown,
}
```

`req.method` is one of these. `Unknown` stands for any verb the server does not
model and never matches a registered route. `parse_method(s)` turns a method
token into a `Method`, ignoring case (`parse_method("get")` is `Get`, and an
unrecognized token is `Unknown`). The enum derives `Eq` and
`ToString`, so you can compare it or print it.

### A goroutine per connection

`listen` hands each accepted connection to its own goroutine, so a slow handler
only delays its own client. A handler or middleware that panics (an index out
of range, a failed `unwrap`) ends only its connection's goroutine: the client
gets `500 Internal Server Error`, the connection closes, the panic is logged to
stderr, and the server keeps serving. See `catch_panic` in
[std.sync](sync.md) for what a panic leaves behind. The goroutines run in parallel across the worker
pool, and a connection waiting on a read or write does not hold up the others.

## Middleware

`server.use(mw)` wraps every request. A middleware takes the request and
`next`, the rest of the chain, and returns a response: it can answer on its
own, change the request first, or change the response `next` returns.
Middleware runs in the order added, before routing.

`req.set_value(key, value)` attaches a value for later middleware and
handlers, and `req.value(key)` reads it back as an `Option`.
`req.bearer_token()` reads `Authorization: Bearer ...`.

```rust
from std.http import Request, Response, Server

fun require_token(req: Request, next: fun(Request) -> Response) -> Response {
    match req.bearer_token() {
        case Some(token) {
            req.set_value("user", token)
            return next(req)
        }
        case None { return Response.with_body(401, "sign in first") }
    }
}

fun me(req: Request) -> Response {
    return Response.ok("hello ${req.value("user").unwrap_or("?")}")
}

fun main() {
    let s = Server.new()
    s.use(require_token)
    s.get("/me", me)
    // let _ = s.listen(8080)
}
```

## Cookies

`req.cookie(name)` reads one from the `Cookie` header. `resp.set_cookie(c)`
adds a `Set-Cookie` header (call it once per cookie), and
`resp.clear_cookie(name)` deletes one. `Cookie.new(name, value)` starts with
safe defaults (path `/`, HttpOnly, SameSite=Lax, a session cookie) and has
`with_max_age(seconds)`, `with_secure`, `with_http_only`, `with_same_site`,
`with_path`, and `with_domain`.

A cookie value may hold any text: bytes a cookie cannot carry (`;`, `,`,
spaces, quotes, `%`, controls) are percent-encoded, and `req.cookie` decodes
them (and strips surrounding quotes). `;` and control bytes are removed from
the path and domain, `same_site` accepts only `Strict`, `Lax`, or `None`, and a
cookie whose name is not a valid token is not sent.

```rust
from std.http import Cookie, Response

fun main() {
    let r = Response.ok("signed in").set_cookie(Cookie.new("session", "abc").with_max_age(86400).with_secure(true))
    print(r.headers.get_or("Set-Cookie", "")) // session=abc; Path=/; Max-Age=86400; HttpOnly; Secure; SameSite=Lax
}
```

## Streaming responses from a handler

`Response.stream(content_type, f)` sends the status and headers, then runs `f`
with a `BodyWriter` on the connection's goroutine. Each `w.write(data)` goes
to the client at once as a chunk of a `Transfer-Encoding: chunked` body, and
returns `false` once the client is gone, so a loop knows to stop. The response
ends when `f` returns. `Response.stream_sized(content_type, length, f)` sends
a `Content-Length` instead; writing past `length` returns `false`, and a body
shorter than declared closes the connection. An HTTP/1.0 client gets the body
without chunking, ended by closing the connection, and a HEAD request gets the
headers without running `f`.

`Response.sse(f)` is a stream of
[server-sent events](https://html.spec.whatwg.org/multipage/server-sent-events.html):
`w.write_event(data)` sends one event (a multi-line `data` becomes several
`data:` lines) and `w.write_named_event(name, data)` adds an `event:` line.

```rust
from std.http import Server, Request, Response, BodyWriter
from std.sync import sleep_millis

fun ticks(w: BodyWriter) {
    for i in range(10) {
        if not w.write_event("tick ${i}") {
            return // the client went away
        }
        sleep_millis(1000)
    }
}

fun main() {
    let app = Server.new()
    app.get("/events", (req: Request) -> Response => Response.sse(ticks))
    app.get("/export.csv", (req: Request) -> Response => Response.stream("text/csv", (w: BodyWriter) => {
        let _ = w.write("id,name\n")
        for i in range(3) {
            let _ = w.write("${i},row ${i}\n")
        }
    }))
    let _ = app.listen(8080)
}
```

The write timeout applies to each write. Gzip (`with_gzip`) leaves streamed
bodies alone.

## WebSockets

`app.websocket(pattern, handler)` accepts WebSocket connections on a GET route
and runs `handler` with a [`WebSocket`](websocket.md) on the connection's
goroutine; the connection closes when the handler returns.
`app.websocket_with(pattern, handler)` also passes the upgrade `Request`, for
its path captures, query, and headers. Inside an ordinary handler,
`Response.websocket(req, f)` does the upgrade after your own checks, such as
authentication. A request that is not a valid upgrade gets 426 Upgrade
Required.

```rust
from std.http import Server
from std.websocket import WebSocket, Message

fun echo(ws: WebSocket) {
    while true {
        match ws.recv() {
            case Ok(Text(t)) { let _ = ws.send_text("echo: ${t}") }
            case Ok(Binary(b)) { let _ = ws.send_binary(b) }
            case _ { return }
        }
    }
}

fun main() {
    let app = Server.new()
    app.websocket("/ws", echo)
    let _ = app.listen(8080)
}
```

The read and write timeouts do not apply to an upgraded connection; use
`ws.set_read_timeout_ms` for an idle limit. A graceful shutdown waits for open
WebSockets unless `with_shutdown_timeout` is set, which closes them at the
deadline.

## Streaming request bodies

A route registered with `post_stream`, `put_stream`, or
`route_stream(method, pattern, max_bytes, handler)` gets its body as a
stream instead of in `req.body`: `req.body_reader()` returns a `BodyReader`
whose `read(n)` gives up to `n` bytes and `""` at the end, so an upload of
any size is handled a piece at a time. `read_all()` and `bytes_read()` are
there too, and a `BodyReader` is a `Reader` from [std.io](io.md).

```rust
from std.http import Server, Request, Response

fun save(req: Request) -> Response {
    let body = req.body_reader()
    var total = 0
    while true {
        match body.read(65536) {
            case Ok(piece) {
                if piece.byte_len() == 0 {
                    break
                }
                total += piece.byte_len() // write `piece` to a file here
            }
            case Err(e) { return Response.with_body(413, e.message) }
        }
    }
    return Response.text("stored ${total} bytes")
}

fun main() {
    let app = Server.new().with_max_stream_body(1073741824)
    app.post_stream("/upload", save)
}
```

- The limit is `max_bytes` for `route_stream` (0 means the server's
  `with_max_stream_body`, 1 GiB unless set). A `Content-Length` over it is
  answered with 413 before the handler runs; a chunked body over it makes
  `read` return an `Err` of kind `"http"` once it gets there.
- Chunked and `Content-Length` bodies both work, and `Expect: 100-continue`
  is answered when the handler first reads.
- The request timeout does not cover a streamed body; each read still waits
  at most the read timeout.
- What the handler leaves unread is discarded after the response, so the
  connection can serve the next request. More than 1 MiB left over closes
  the connection instead.
- On other routes `req.body_reader()` reads the buffered `req.body`.
- The route the request line names decides whether the body streams. If
  middleware changes `req.path` or `req.method` so that a buffered route
  handles a streamed body, the body is read into `req.body` first, under
  `with_max_body`.

## Limits and compression

`with_max_body(bytes)` answers a larger request body with 413 Payload Too
Large; the default is 10 MiB. It does not apply to streaming routes (see
above). `with_gzip()` compresses text, JSON,
JavaScript, XML, and SVG responses of 1 KiB or more when the client sends
`Accept-Encoding: gzip` (not `gzip;q=0`), and adds `Vary: Accept-Encoding`.

## See also

- [std.net](net.md) for the TCP sockets this client is built on.
- [std.websocket](websocket.md) for the WebSocket type and the client side.
- [std.json](json.md) for parsing and building request and response bodies.
- [std.error](error.md) for the `Error` type returned on transport failure
  (the errors here are tagged with kind `"http"`).
