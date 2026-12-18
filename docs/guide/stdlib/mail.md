# std.mail

Build email messages and send them over SMTP, after Python's
`email.message`, `email.utils`, and `smtplib`.

```rust
from std.mail import Message, SmtpClient

fun send_reset(host: str, user: str, password: str) -> Result[Unit, Error] {
    let msg = Message.new()
        .from_addr("Bot <bot@example.com>")
        .to("ada@example.com")
        .subject("Reset your password")
        .text("Open the link to reset your password.")
        .html("<p>Open the <a href=\"https://example.com/reset\">link</a>.</p>")
    let smtp = SmtpClient.connect_starttls(host + ":587", host)?
    smtp.login(user, password)?
    smtp.send(msg)?
    return smtp.quit()
}
```

## Message

Each builder method returns the message, so calls chain.

| Method | Sets |
|--------|------|
| `from_addr(addr)` | the sender: `addr` or `Name <addr>` |
| `to(addr)`, `cc(addr)`, `bcc(addr)` | a recipient; call again for more. Bcc recipients get the mail but are not listed in it |
| `reply_to(addr)` | the Reply-To header |
| `subject(s)` | the subject |
| `text(body)` | the plain text body |
| `html(body)` | an HTML body; with a text body too, the two become alternatives |
| `attach(filename, data, content_type = "")` | an attachment; the type is guessed from the name when not given |
| `header(name, value)` | any other header |

`to_string()` gives the RFC 5322 text with MIME parts and CRLF line ends.
Non-ASCII subjects, names, and bodies are encoded (RFC 2047 words and
base64). `recipients()` lists every To, Cc, and Bcc address and
`sender_address()` the bare sender address.

```rust
from std.mail import Message

fun main() {
    let msg = Message.new().from_addr("a@example.com").to("b@example.com").subject("Hi").text("Hello")
    print(msg.to_string().contains("Subject: Hi")) // true
}
```

## SmtpClient

| Function or method | Does |
|--------------------|------|
| `SmtpClient.connect_starttls(addr, server_name)` | connects, then upgrades to TLS with STARTTLS (port 587) |
| `SmtpClient.connect_tls(addr, server_name)` | TLS from the first byte (port 465) |
| `SmtpClient.connect(addr)` | no encryption, for a local relay or a test server |
| `login(user, password)` | AUTH PLAIN, or AUTH LOGIN when that is all the server offers |
| `send(msg)` | sends to every recipient; adds Date and Message-ID when missing |
| `send_raw(sender, rcpts, data)` | sends already formatted message text |
| `has_extension(name)` | whether the server listed an EHLO extension |
| `command(line, expect = -1)` | sends any command and returns `(code, text)` |
| `quit()` | ends the session and closes the connection |
| `close()` | closes the connection without QUIT |

Every method returns a `Result`; a reply code other than the expected one is
an error that carries the server's text. A command containing a line break
is refused, and line breaks in header fields (subject, addresses, file names)
are turned into spaces, so user input cannot add headers or commands. A
connect call that fails after the socket opens closes it again. The certificate is verified against
`server_name` as in [std.tls](tls.md).

## Addresses

`parseaddr(s)` splits `Name <addr>` into `(name, addr)`, and
`formataddr(name, addr)` joins them, quoting or encoding the name as needed.
`format_date_now()` gives the current time in the Date header format.

```rust
from std.mail import parseaddr, formataddr

fun main() {
    print(parseaddr("Ada Lovelace <ada@example.com>")) // ("Ada Lovelace", "ada@example.com")
    print(formataddr("Lovelace, Ada", "ada@example.com")) // "Lovelace, Ada" <ada@example.com>
}
```
