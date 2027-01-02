# std.secrets

Tokens and random choices from the operating system's secure random source,
after Python's `secrets`. Use it for passwords, session ids, API keys, and
reset links. [std.random](random.md) is faster but predictable, for
simulations and games.

```rust
import std.secrets

fun main() {
    print(secrets.token_hex(16)) // 32 hex characters
    print(secrets.token_urlsafe(32)) // 43 URL-safe characters
    print(secrets.randbelow(6) + 1) // a die roll
    print(secrets.choice(["red", "green", "blue"]))
    print(secrets.compare_digest("token", "token")) // true
}
```

| Function | Returns |
|---|---|
| `token_bytes(n = 32)` | `n` random bytes |
| `token_hex(n = 32)` | `n` random bytes as `2n` lowercase hex characters |
| `token_urlsafe(n = 32)` | `n` random bytes as URL-safe base64 without padding |
| `randbelow(n)` | a random int in `0..n`, without bias; panics when `n` is not positive |
| `randbits(k)` | a random int of `k` bits (up to 62) |
| `choice(items)` | a random item; panics on an empty list |
| `compare_digest(a, b)` | whether `a == b`, in time that depends only on the lengths |

`n` for the token functions is 0 to 65536, and they panic outside it. 32 bytes (256 bits) is plenty for
any token.
