# std.toml

TOML 1.0, like Python's `tomllib`. A document parses into the same
`JsonValue` tree that [std.json](json.md) uses, so a table is an `Object`, an
integer an `Int`, and a float a `Number`. Dates and times are kept as their
text (`Str`). `decode` fills a class through `FromJson`, the way
`json.decode` does.

```rust
import std.toml
from std.json import FromJson

@derive(FromJson)
class Server {
    host: str
    port: int
}

@derive(FromJson)
class Config {
    name: str
    tags: list[str]
    server: Server
}

fun main() {
    let text = "name = \"app\"\ntags = [\"web\", \"api\"]\n\n[server]\nhost = \"localhost\"\nport = 8080\n"
    let doc = toml.parse(text).unwrap()
    print(doc.get("server").unwrap().get("port")) // Some(8080)
    let cfg: Config = toml.decode(text).unwrap()
    print(cfg.server.port) // 8080
    print(toml.stringify(doc))
}
```

| Function | Returns |
|---|---|
| `parse(text)`, `loads(text)` | `Result[JsonValue, Error]`, an `Object` at the top |
| `decode[T](text)` | `Result[T, Error]` for any `T` with `FromJson` |
| `stringify(doc)`, `dumps(doc)` | the document as TOML text |

Everything in TOML 1.0 is read: bare, quoted, and dotted keys, `[table]` and
`[[array of tables]]` headers, inline tables, the four string forms (with
escapes and line-ending backslashes in `"""` strings), integers with `_`,
`0x`, `0o`, and `0b`, floats including `inf` and `nan`, booleans, arrays
across lines, and comments. A duplicate key, a table defined twice, or a
malformed value is an `Error` of kind `toml` that names the line.

`stringify` writes a table's plain keys first, then its sub-tables as
`[a.b]` sections and lists of tables as `[[a]]` sections. A `Null` has no TOML
form and is left out. The top-level value must be an `Object`.
