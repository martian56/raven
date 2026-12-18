# std.ini

INI files in the style of Python's `configparser`. A `ConfigParser` holds
sections of string options.

```rust
import std.ini

fun main() {
    let text = "[DEFAULT]\ntimeout = 30\n\n[server]\nhost = example.com\nport: 8080\ndebug = yes\n"
    let cfg = ini.parse(text).unwrap()
    print(cfg.sections()) // ["server"]
    print(cfg.get("server", "host")) // Some("example.com")
    print(cfg.getint("server", "port"), cfg.getboolean("server", "debug")) // Some(8080) Some(true)
    print(cfg.getint("server", "timeout")) // Some(30), from [DEFAULT]
    cfg.set("server", "port", "9090")
    print(cfg) // the file again, with the new port
}
```

`parse(text)` returns `Result[ConfigParser, Error]`; `ConfigParser()` makes an
empty one and `read_string(text)` adds a file to it.

The format follows configparser's defaults:

- A section starts with `[name]`. Options are `name = value` or
  `name: value`, with the spaces around the value trimmed.
- Option names are lowercased, so lookups ignore case. Section names are kept
  as written.
- `[DEFAULT]` options are seen in every section.
- A line indented deeper than its option continues the value on a new line.
- Lines starting with `#` or `;` are comments.
- `%(name)s` interpolation is not done; values come back as written.
- A section or option that appears twice in one file is an error, and so is
  a line with no `=` or `:`. `parse(text, strict: false)` lets later
  duplicates win, and `allow_no_value: true` reads a bare `flag` line as an
  option with an empty value. Both are also fields on `ConfigParser`.

| Method | Returns |
|---|---|
| `sections()` | section names in file order, without `DEFAULT` |
| `has_section(s)`, `has_option(s, o)` | `bool` |
| `options(s)`, `items(s)` | option names, or `(name, value)` pairs, defaults included |
| `get(s, o)` | `Option[str]` |
| `getint`, `getfloat`, `getboolean` | `Option` of the parsed value; `1`, `yes`, `true`, `on` and `0`, `no`, `false`, `off` are booleans |
| `set(s, o, value)`, `add_section(s)` | change the configuration; `set` panics when the section does not exist |
| `remove_option(s, o)`, `remove_section(s)` | `bool`: whether it was there |

`str(cfg)` (or printing it) writes the configuration back as INI text, the way
`configparser.write` does.
