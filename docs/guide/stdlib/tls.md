# std.tls

TLS streams over the raven-runtime TLS backend, for clients and servers. Use
`std.tls` when you need a raw encrypted byte stream for a protocol such as
Redis, Postgres, MySQL, or SMTP after STARTTLS negotiation, or to serve one.
For ordinary HTTPS requests, use [std.http](http.md); its client already
handles TLS.

## Importing

```rust
from std.tls import connect, connect_with, upgrade, upgrade_with, config
```

`TlsStream` and `TlsConfig` methods come in with their types.

## Connecting

### `connect(addr: str, server_name: str) -> Result[TlsStream, Error]`

Open a TCP connection to `addr` (`"host:port"`), start TLS immediately, send
`server_name` as SNI, and verify the peer against the bundled Mozilla root
store.

```rust
from std.tls import connect

fun main() {
    match connect("example.com:443", "example.com") {
        case Ok(stream) {
            let _ = stream.write("GET / HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n")
            print(stream.read_all()?)
            stream.close()
        }
        case Err(e) { print(e.message()) }
    }
}
```

### `connect_with(addr, server_name, cfg) -> Result[TlsStream, Error]`

Connect with a custom `TlsConfig`, for private CAs, client certificates, or a
development-only skip of certificate verification.

## Configuring Trust

### `config() -> TlsConfig`

Create a TLS client configuration. It starts with the bundled public roots.
The config is released when it is garbage collected; `free()` releases it
earlier.

### `add_ca_file(path: str) -> TlsConfig`

Trust PEM certificate(s) from `path` in addition to the bundled roots and return
the config for chaining.

### `try_add_ca_file(path: str) -> Result[TlsConfig, Error]`

The checked form of `add_ca_file`. Missing, unreadable, or malformed CA files
return an `Err` immediately. `add_ca_file_checked` is its older name and still
works.

### `client_cert(cert_path: str, key_path: str) -> TlsConfig`

Configure a client certificate chain and private key for mutual TLS and return
the config for chaining.

### `client_cert_checked(cert_path: str, key_path: str) -> Result[TlsConfig, Error]`

The checked form of `client_cert`. Missing, unreadable, or malformed certificate
or key files return an `Err` immediately.

### `insecure_skip_verify() -> TlsConfig`

Disable certificate verification. The connection is encrypted but the peer is
not authenticated, so this is only for local development.

```rust
from std.tls import config, connect_with

fun main() {
    let cfg = config().add_ca_file_checked("dev-ca.pem")?
    match connect_with("db.internal:5432", "db.internal", cfg) {
        case Ok(stream) {
            // speak the protocol
            stream.close()
        }
        case Err(e) { print(e.message()) }
    }
    cfg.free()
}
```

## STARTTLS

### `upgrade(stream: TcpStream, server_name: str) -> Result[TlsStream, Error]`

Turn an already-connected `std.net` TCP stream into a TLS stream on the same
socket. This is for protocols that negotiate in plaintext and then switch to
TLS. On success the original TCP stream is consumed.

### `upgrade_with(stream, server_name, cfg) -> Result[TlsStream, Error]`

The configured form of `upgrade`.

## Serving TLS

### `server_config(cert_path: str, key_path: str) -> Result[TlsServerConfig, Error]`

Load a PEM certificate chain and its private key (PKCS#8, PKCS#1, or SEC1)
once for a server. A missing or malformed file is an `Err` of kind `"tls"`.
It is released when collected, or at once with `free()`; streams already
accepted keep working.

### `accept_ctx(ctx: Context, stream: TcpStream, cfg: TlsServerConfig) -> Result[TlsStream, Error]`

Like `accept`, but the handshake gives up with an `Err` of kind
`"cancelled"` or `"deadline"` once the [`Context`](sync.md) ends, so a client
that connects and never finishes the handshake cannot hold a server's
shutdown.

### `self_signed(names: list[str], cert_path: str, key_path: str) -> Result[Unit, Error]`

Write a new self-signed certificate for `names` (DNS names such as
`"localhost"` or IP addresses such as `"127.0.0.1"`) and its private key, both
PEM, for tests and local development. On Unix the key file is readable by its
owner only. A client trusts it by passing
`cert_path` to `add_ca_file`.

```rust
from std.tls import self_signed, server_config
from std.fs import temp_dir

fun main() {
    let cert = temp_dir() + "/dev-cert.pem"
    let key = temp_dir() + "/dev-key.pem"
    let _ = self_signed(["localhost", "127.0.0.1"], cert, key).unwrap()
    print(server_config(cert, key).is_ok()) // true
}
```

### `accept(stream: TcpStream, cfg: TlsServerConfig) -> Result[TlsStream, Error]`

Run the server side of the handshake on a connection accepted with
[std.net](net.md) and return the encrypted stream, which has the same methods
as a client one. The TCP stream is consumed; a failed handshake closes it.
Accept and handshake each connection on its own goroutine, so one slow client
does not hold up the rest.

```rust
from std.net import listen
from std.tls import server_config, accept

fun main() {
    let cfg = server_config("cert.pem", "key.pem").unwrap()
    let listener = listen("0.0.0.0:8443").unwrap()
    while true {
        let conn = listener.accept().unwrap()
        spawn {
            match accept(conn, cfg) {
                case Ok(tls) {
                    let _ = tls.write("hello over TLS\n")
                    tls.close()
                }
                case Err(e) { print(e.message) }
            }
        }
    }
}
```

## Stream Methods

### `read(max: int) -> Result[str, Error]`

Read up to `max` decrypted bytes. A clean close returns `Ok("")`.

### `read_all() -> Result[str, Error]`

Read decrypted bytes until the peer closes the connection.

### `write(data: str) -> Result[int, Error]`

Encrypt and send all bytes in `data`, returning the count written.

### `read_ctx(ctx: Context, max: int) -> Result[str, Error]`

Like `read`, but give up with an `Err` of kind `"cancelled"` or `"deadline"`
once the [`Context`](sync.md) ends. A waiting read stops as soon as it does.
Records that arrive later stay buffered for the next read.

A TLS stream waits the way a `std.net` stream does: a read or write that has
to wait parks its goroutine and frees the worker thread.

### `set_read_timeout_ms(ms: int)`, `set_write_timeout_ms(ms: int)`

Set per-stream read or write timeouts. `0` disables the timeout.

### `peer_addr() -> Result[str, Error]`

The remote end's address as `"host:port"`.

### `close()`

Send TLS close-notify and release the runtime-side connection.

`TlsStream` implements [`std.net.Conn`](net.md#the-conn-trait), so code
written for a `Conn` works over TLS too.
