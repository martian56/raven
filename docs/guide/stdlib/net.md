# std.net

TCP, UDP, and Unix domain sockets: connect a client stream, bind a listener
and accept connections, read and write bytes, send datagrams, resolve DNS
names, probe whether an address is reachable, and parse IP addresses. The
handle types (`TcpStream`, `TcpListener`, `UdpSocket`, `UnixListener`) and the
free functions all return values through the `Result[T, Error]` model.

```rust
from std.net import connect

fun main() {
    match connect("example.com:80") {
        case Ok(stream) {
            stream.close()
            print("connected")
        }
        case Err(e) { print(e.message) }
    }
}
```

## Importing

```rust
from std.net import connect, listen, dns_lookup, reachable
```

Select the free functions you use. The methods on `TcpStream` and
`TcpListener` arrive with the types, so they need no separate selector.

A socket cannot cross the FFI boundary, so the runtime keeps the real socket
in a process-wide registry and hands Raven an opaque integer id. `TcpStream`
and `TcpListener` are thin classes wrapping that id; every method looks the
socket up by id and acts on it.

```rust
class TcpStream {
    id: int
}
class TcpListener {
    id: int
}
```

You rarely touch `id` directly. Build the handles with `connect`, `listen`,
and `accept`, and use the methods below.

## The error model

Every fallible operation returns `Result[T, Error]` where `Error` is the
[std.error](error.md) type tagged with kind `"net"`. The message is a short
context prefix (the operation name) joined to the OS error text. Match on the
`Result`, or use the [std.error](error.md) combinators to thread it.

```rust
from std.net import connect

fun main() {
    match connect("127.0.0.1:9999") {
        case Ok(stream) { stream.close() }
        case Err(e) { print(e.message) } // e.g. connect 127.0.0.1:9999: ...
    }
}
```

The one exception is `reachable`, which never fails and returns a plain
`bool` rather than a `Result`.

## Connecting a client

### `connect(addr: str) -> Result[TcpStream, Error]`

Open a TCP stream to `addr` in `"host:port"` form. On success you get an open
`TcpStream`; on failure an `Err` carrying the OS message.

```rust
from std.net import connect

fun main() {
    match connect("example.com:80") {
        case Ok(stream) {
            print("connected")
            stream.close()
        }
        case Err(e) { print(e.message) }
    }
}
```

## Reading and writing a stream

The stream methods come in with the `TcpStream` type.

### `read(self, max: int) -> Result[str, Error]`

Read up to `max` bytes and return them as a `str`. The payload is a raw
byte buffer carried in a `str`, not guaranteed to be text; the bytes are
preserved exactly, with no UTF-8 conversion, so binary data round-trips. A
clean end of stream returns `Ok("")`, so an empty result means EOF rather than
an error.

### `read_all(self) -> Result[str, Error]`

Read until end of stream, accumulating every byte into one `str`. It reads
in 4 KiB chunks and stops at a clean EOF. Like `read`, the payload is a byte
buffer carried in a `str`, not guaranteed text.

```rust
from std.net import connect

fun main() {
    match connect("example.com:80") {
        case Ok(stream) {
            stream.write("GET / HTTP/1.0\r\nHost: example.com\r\n\r\n")
            match stream.read_all() {
                case Ok(body) { print(body) }
                case Err(e) { print(e.message) }
            }
            stream.close()
        }
        case Err(e) { print(e.message) }
    }
}
```

### `write(self, data: str) -> Result[int, Error]`

Write all bytes of `data` and return the count written.

### `set_read_timeout_ms(self, ms: int)`

Set the read timeout in milliseconds. A value of `0` means no timeout
(blocking reads); a positive value makes a stalled read fail rather than hang.
This method does not return a `Result`.

### `set_write_timeout_ms(self, ms: int)`

Set the write timeout in milliseconds, the same way as the read timeout: `0`
means no timeout, and a positive value makes a stalled write fail rather than
hang. This method does not return a `Result`.

### `local_addr(self) -> Result[str, Error]` and `peer_addr(self) -> Result[str, Error]`

This end's address and the remote end's address, as `"host:port"`. An IPv6
host is bracketed, as in `"[::1]:51000"`.

### `read_ctx(self, ctx: Context, max: int) -> Result[str, Error]`

Like `read`, but a read waiting for data ends as soon as the
[`Context`](sync.md) is cancelled or passes its deadline, with an `Err` of
kind `"cancelled"` or `"deadline"`. Nothing is lost: bytes that arrive later
are there for the next read. An already cancelled context fails at once.

```rust
from std.net import listen, connect
from std.sync import background

fun main() {
    let server = listen("127.0.0.1:0").unwrap()
    let client = connect(server.local_addr().unwrap()).unwrap()
    let peer = server.accept().unwrap()
    match client.read_ctx(background().with_timeout(50), 1024) {
        case Ok(data) { print("got", data) }
        case Err(e) { print(e.kind) } // deadline
    }
    let _ = peer.write("hello")
    print(client.read_ctx(background(), 1024).unwrap()) // hello
}
```

### `set_nodelay(self, on: bool) -> Result[bool, Error]`

Turn Nagle's algorithm off (`true`) so small writes go out at once, or back
on. Streams from `accept` start with it off.

### `set_keepalive(self, on: bool) -> Result[bool, Error]`

Turn TCP keepalive probes on or off, so a peer that vanished from an idle
connection is eventually noticed. The probe timing is the operating system's.

### `shutdown_write(self)` and `shutdown_read(self)`

Half-close the stream. After `shutdown_write` the peer reads end of file while
this end can still read the reply, the way a client signals the end of an
upload. Both return `Result[bool, Error]`.

### `close(self)`

Close the stream, releasing the runtime-side socket. It does not return a
`Result`.

```rust
from std.net import connect

fun main() {
    match connect("example.com:80") {
        case Ok(stream) {
            stream.set_read_timeout_ms(2000)
            match stream.write("GET / HTTP/1.0\r\n\r\n") {
                case Ok(n) { print("sent ${n} bytes") }
                case Err(e) { print(e.message) }
            }
            match stream.read(1024) {
                case Ok(reply) { print(reply) }
                case Err(e) { print(e.message) }
            }
            stream.close()
        }
        case Err(e) { print(e.message) }
    }
}
```

## The `Conn` trait

`Conn` is a connected byte stream: `TcpStream` here, and `TlsStream` from
[std.tls](tls.md). It has `read`, `write`, and `flush` (from `Reader` and
`Writer` in [std.io](io.md)), `read_ctx`, `set_read_timeout_ms`,
`set_write_timeout_ms`, `peer_addr`, and `close`. Code written against `Conn`
serves plain and TLS connections alike; std.http's server and
`std.websocket.server_socket` take one.

```rust
from std.net import Conn

fun greet(c: Conn) {
    let _ = c.write("hello\n")
    c.close()
}
```

## Binding a listener

### `listen(addr: str) -> Result[TcpListener, Error]`

Bind a TCP listener to `addr` in `"host:port"` form.

### `accept(self) -> Result[TcpStream, Error]`

A method on `TcpListener`. Block until a connection arrives and return the
accepted `TcpStream`. `accept` blocks the calling goroutine, but the other
goroutines keep running on the worker pool.

A server loops: bind once with `listen`, then call `accept` repeatedly. It can
serve each accepted stream before accepting the next, or `spawn` a goroutine
per stream to serve connections concurrently.

```rust
from std.net import listen

fun serve() {
    match listen("127.0.0.1:7878") {
        case Ok(server) {
            while true {
                match server.accept() {
                    case Ok(client) {
                        match client.read(1024) {
                            case Ok(req) { client.write("hello\n") }
                            case Err(e) { print(e.message) }
                        }
                        client.close()
                    }
                    case Err(e) { print(e.message) }
                }
            }
        }
        case Err(e) { print(e.message) }
    }
}
```

A single program can act as both a client and a server at once: run the accept
loop in one goroutine and open client connections from another. Goroutines run
in parallel across the worker pool, so the server keeps accepting while the
client work proceeds.

### `local_addr(self) -> Result[str, Error]`

A method on `TcpListener`. The bound address as `"host:port"`. After binding
port `0`, this reports the port the system picked:

```rust
from std.net import listen

fun main() {
    match listen("127.0.0.1:0") {
        case Ok(server) {
            match server.local_addr() {
                case Ok(addr) { print("bound ${addr}") }
                case Err(e) { print(e.message) }
            }
            server.close()
        }
        case Err(e) { print(e.message) }
    }
}
```

### `close(self)`

A method on `TcpListener`. Stop listening and release the runtime-side socket,
freeing the bound port. An `accept` blocked on the listener in another
goroutine returns an `Err`. It does not return a `Result`.

## Resolving and probing

### `dns_lookup(host: str) -> Result[list[str], Error]`

Resolve `host` to its IP addresses as a `list[str]`. An empty result is an
empty list, not a one-element list of `""`.

```rust
from std.net import dns_lookup

fun main() {
    match dns_lookup("example.com") {
        case Ok(addrs) {
            var i = 0
            while i < addrs.len() {
                print(addrs[i])
                i = i + 1
            }
        }
        case Err(e) { print(e.message) }
    }
}
```

### `reachable(addr: str) -> bool`

Probe whether `addr` in `"host:port"` form accepts a TCP connection within a
short timeout. This is a non-failing check: it returns a plain `bool` and
never sets an error.

```rust
from std.net import reachable

fun main() {
    print("up") if reachable("127.0.0.1:7878") else print("down")
}
```

## UDP

`UdpSocket.bind(addr)` (or `bind_udp(addr)`) binds a datagram socket; port 0
picks a free one. Each `send_to(data, addr)` sends one datagram, and
`recv_from(max)` waits for the next one and returns its payload with the
sender's `"host:port"`. A datagram longer than `max` is cut to `max` bytes.
After `connect(addr)` the socket talks to that peer alone through `send(data)`
and `recv(max)`. `set_read_timeout_ms`, `set_broadcast`, `local_addr`, and
`close` round it out.

```rust
from std.net import UdpSocket

fun main() {
    let server = UdpSocket.bind("127.0.0.1:0").unwrap()
    let client = UdpSocket.bind("127.0.0.1:0").unwrap()
    let _ = client.send_to("ping", server.local_addr().unwrap())
    let (data, from) = server.recv_from(1500).unwrap()
    let _ = server.send_to("pong", from)
    let (reply, _) = client.recv_from(1500).unwrap()
    print(data, reply)
}
```

## Unix domain sockets

On Linux and other Unix systems, `connect_unix(path)` connects to a Unix
domain socket (a Docker daemon, a local Postgres) and returns a `TcpStream`:
every stream method above works the same. `listen_unix(path)` returns a
`UnixListener` whose `accept` yields those streams; closing it removes the
socket file. On Windows both return an `Err` saying Unix sockets are not
supported.

```rust
from std.net import connect_unix

fun main() {
    match connect_unix("/var/run/docker.sock") {
        case Ok(s) {
            let _ = s.write("GET /version HTTP/1.0\r\n\r\n")
            print(s.read_all().unwrap_or(""))
            s.close()
        }
        case Err(e) { print(e.message) }
    }
}
```

## IP addresses

`IpAddr.parse(text)` (or `ip_address(text)`) parses an IPv4 or IPv6 address,
brackets allowed, like Python's `ipaddress.ip_address`; anything else is an
`Err`. The value prints in canonical form and answers `is_v4`, `is_v6`,
`is_loopback`, `is_private` (RFC 1918, or `fc00::/7` for IPv6), `is_multicast`,
`is_unspecified`, and `is_link_local`. `in_network(cidr)` checks membership in
a network such as `"10.0.0.0/8"`; an address of the other family is never in
it, and a malformed network is an `Err`.

```rust
from std.net import IpAddr

fun main() {
    let ip = IpAddr.parse("10.0.0.5").unwrap()
    print(ip.is_private(), ip.in_network("10.0.0.0/8").unwrap()) // true true
    print(IpAddr.parse("[::1]").unwrap()) // ::1
}
```

## Worked example: a one-shot client

Connect, send a request, read the reply, and close, handling the `Result` at
each step.

```rust
from std.net import connect

fun fetch(addr: str, request: str) -> Result[str, Error] {
    let stream = connect(addr)?
    stream.set_read_timeout_ms(3000)
    stream.write(request)?
    let reply = stream.read(4096)?
    stream.close()
    return Ok(reply)
}

fun main() {
    match fetch("example.com:80", "GET / HTTP/1.0\r\n\r\n") {
        case Ok(body) { print(body) }
        case Err(e) { print(e.message) }
    }
}
```

## See also

- [std.http](http.md) builds request and response handling on top of TCP.
- [std.tls](tls.md) encrypts a stream, as a client or as a server.
- [std.error](error.md) for the `Error` type, `error_kind`, and the `?`
  operator used above.
- [std.string](string.md) for slicing and scanning the byte buffers that
  `read` returns.
