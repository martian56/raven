# std.websocket

WebSockets ([RFC 6455](https://www.rfc-editor.org/rfc/rfc6455)) for both ends
of a connection. `connect` opens a client connection to a `ws://` or `wss://`
URL; on the server, [std.http](http.md)'s `Server.websocket` accepts them.
Either way you get a `WebSocket`, which answers pings, joins fragmented
messages, masks client frames, and finishes the close handshake for you.

## Importing

```rust
from std.websocket import WebSocket, Message, connect

fun main() {
    match connect("ws://127.0.0.1:8080/ws") {
        case Ok(ws) {
            let _ = ws.send_text("hello")
            print(ws.recv_text().unwrap_or("no reply"))
            let _ = ws.close(1000, "")
            ws.close_now()
        }
        case Err(e) { print(e.message) }
    }
}
```

## Checking the origin

Browsers let any site open a WebSocket to your server and send the visitor's
cookies with it. If a route relies on cookies, compare
`req.header("origin")` with your own site before you trust the connection.

## Connecting

| Function | Returns |
|----------|---------|
| `connect(url)` | `Result[WebSocket, Error]` for a `ws://host[:port]/path` or `wss://...` URL |
| `connect_with(url, headers)` | the same, sending extra handshake headers (`Authorization`, `Origin`) |

A `wss://` URL connects over [std.tls](tls.md) and verifies the server's
certificate. A refused handshake (a 404, a missing route, a wrong
`Sec-WebSocket-Accept`) is an `Err` of kind `"websocket"`.

## Messages

```rust
enum Message {
    Text(str),
    Binary(str),
    Close(int, str),
}
```

`ws.recv()` waits for the next message and returns `Result[Message, Error]`.
Pings are answered and pongs dropped on the way. `Close(code, reason)` means
the peer closed the connection (code 1005 when it sent none); the reply is
sent for you, and the connection is finished. An Err means the connection
failed, timed out, or broke the protocol; a protocol error closes it with the
matching status. After a `Close` or an Err, call `ws.close_now()` when you
are done, or open the socket in a `with` block, which does it for you.

| Method | Effect |
|--------|--------|
| `ws.recv()` | the next message |
| `ws.recv_text()` | the next text message, skipping binary ones; Err once the peer closes |
| `ws.send_text(text)` | send a text message; Err when `text` is not valid UTF-8 |
| `ws.send_binary(data)` | send a binary message (`data` holds raw bytes) |
| `ws.ping(data)` | send a ping (at most 125 bytes) |
| `ws.close(code, reason)` | start the close handshake; keep calling `recv` to read the peer's answer |
| `ws.close_now()` | drop the connection at once |
| `ws.set_read_timeout_ms(ms)` | bound how long `recv` waits (0 waits forever) |
| `ws.max_message` | the largest message `recv` accepts (1 MiB by default); a larger one closes the connection with status 1009 |

The send methods return `Result[Unit, Error]`. Sending is safe from several
goroutines at once; receive from one goroutine at a time. As RFC 6455
requires, a received text message or close reason that is not valid UTF-8
fails the connection with status 1007, and `recv` returns an Err.

```rust
from std.websocket import WebSocket, Message, connect

fun main() {
    let ws = connect("wss://echo.example.com/").unwrap()
    ws.max_message = 8 * 1048576
    let _ = ws.send_binary("\x01\x02\x03")
    match ws.recv() {
        case Ok(Binary(b)) { print("got ${b.byte_len()} bytes") }
        case Ok(Close(code, reason)) { print("closed: ${code} ${reason}") }
        case Ok(_) {}
        case Err(e) { print(e.message) }
    }
    ws.close_now()
}
```

## Serving

See [WebSockets in std.http](http.md#websockets): `app.websocket("/ws",
handler)` runs `handler(ws)` for each connection, and `Response.websocket(req,
f)` upgrades from inside an ordinary handler. For a server you write yourself
on [std.net](net.md), answer the handshake with `accept_key(key)` (the
`Sec-WebSocket-Accept` value for a client's `Sec-WebSocket-Key`) and wrap the
stream with `server_socket(stream, pending)`, passing any bytes already read
past the request. `stream` is any [`Conn`](net.md#the-conn-trait): a
`TcpStream`, or a `TlsStream` for `wss://` (an HTTPS server from
`listen_tls` upgrades over TLS the same way).

## See also

- [std.http](http.md) for the server side.
- [std.sync](sync.md) to fan messages out to many sockets over channels.
