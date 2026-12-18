# Standard library

Raven ships a batteries-included standard library. Every module is bundled
into the compiler, so there is nothing to install: just `import` what you
need. This page explains how imports work and the conventions shared across
modules, then links to a reference page for each one.

## How modules are imported

Bring a module's functions into scope by name with `from`, or import the
module and call through its name:

```rust
from std.math import sqrt
import std.fs

fun main() {
    print(sqrt(16.0)) // 4.0
    print(fs.exists("missing.txt")) // false
}
```

Two modules can declare a type of the same name (`std.csv` and `std.io` both
have a `Reader`). Each stays in its own module: `import std.csv` makes `Reader`
mean the CSV one, and when you import both modules, pick one by name with
`from std.io import Reader` or rename with `from std.csv import Reader as CsvReader`.

`import std.math` adds only the name `math`. The module's functions stay
behind it, so `import std.math` and `import std.log` work together (`math.log`
is the logarithm, `log` the logging module), and your own `fun exp` does not
clash with `math.exp`.

`str` methods (`split`, `strip`, `upper`, `replace`, ...), `dict` and `set`,
and `Result`/`Option` helpers are part of the prelude, like the builtins
`print`, `len`, `range`, and `sorted`, so they need no import:

```rust
fun main() {
    let counts = {"a": 1}
    counts["b"] = 2
    print("a,b".split(","), "  hi ".strip().upper(), len(counts))
}
```

## Core traits are always in scope

`std.core` defines the foundational traits (`ToString`, `Eq`, `Ord`,
`Hash`, `Iterator[T]`) and implements them for the primitive types. It is
auto-imported, so you never write `import std.core`:

```rust
fun describe[T: ToString](x: T) -> str = x.to_string()
```

See [core traits](stdlib/core.md) for the full set.

## Errors use Result and Option

Anything that can fail returns `Result[T, Error]`; anything that can be
absent returns `Option[T]`. There are no exceptions and no `null`. Handle a
`Result` with `match`, or propagate it with the `?` operator inside a
function that itself returns `Result`:

```rust
from std.fs import read

fun load(path: str) -> Result[str, Error] {
    let text = read(path)? // returns early on Err
    return Ok(text.trim())
}

fun main() {
    match load("note.txt") {
        case Ok(s) { print(s) }
        case Err(e) { print("could not load") }
    }
}
```

See [std.error](stdlib/error.md) for `Error`, `?`, and the `Result`/`Option`
helpers.

## Conventions

The modules follow a few rules, so a name you have not looked up yet is
usually the one you would guess. Older names that break a rule still work;
their docs point to the name to use.

- **Python's name comes first.** Where Python has a name, it is the primary
  one: `startswith`, `upper`, `strip`, `isalpha`, `setdefault`, `issubset`.
  Rust-style spellings (`starts_with`, `to_upper`, `trim`, `is_alpha`,
  `get_or_insert`, `is_subset`) are kept as aliases.
- **Length is `len`.** `len(x)` and `x.len()` work on every sized type.
  `str.length()` is an older alias of `len`.
- **Search results are `Option`.** `find`, `rfind`, `index_of` on lists,
  `get`, and `pop` return `Option` when the value can be missing. Python's
  forms that panic instead (`str.index`, `list.index`, `list.pop(i)`) exist
  for code that knows the value is there. `str.index_of`, `str.last_index_of`,
  and `str.byte_at` predate this rule and return `-1`; prefer `find`, `rfind`,
  and indexing.
- **Fallible calls return `Result`; `try_` marks the checked twin.** A
  function that can fail returns `Result[T, Error]`. When a module also has a
  convenient form that panics or returns a sentinel, the checked one is named
  `try_...`: `time.try_zone`, `DateTime.try_of`, `fs.try_modified` (beside
  `fs.modified`, which returns `-1`), `TlsConfig.try_add_ca_file` (its older
  name `add_ca_file_checked` still works). Parsing follows Python:
  `int(s)` and `s.as_int()` panic on bad input, `s.parse_int()` returns an
  `Option`.
- **Success with no value is `Result[Unit, Error]`.** `fs.write`,
  `File.close`, and similar calls return `Ok(())`, where `()` is the one
  value of `Unit` (Python's functions return `None` there); check `is_ok()`
  or use `?`.
- **Constants are module names.** `math.PI`, `math.INF`, `csv.QUOTE_ALL`, and
  `log.Level.INFO` read like Python's, and `from std.math import PI` works.
  The older function forms (`math.pi()`, `math.infinity()`, `log.DEBUG()`)
  still work.
- **End of input is `None`.** `io.read_line_opt()` returns `None` at end of
  input. `io.read_line()` returns an empty string there, the same as for a
  blank line, so loops that must tell the two apart use `read_line_opt`.
- **Time spans.** `time.sleep(seconds)` takes a float like Python's, and
  `time.sleep_for(d)` takes a `Duration`. `time.sleep_millis` and
  `sync.sleep_millis` are the same function. Inside a goroutine a sleep parks
  the goroutine and frees its worker thread; on the main thread it blocks the
  thread.
- **Release handles you open.** Channels, locks, atomics, wait groups,
  `Regex`, `TlsConfig`, `TlsServerConfig`, and `process.Child` release what
  they hold when the collector frees them; their `free()` only releases it
  sooner. Files and sockets do not: call `close()` on each one (or open it in
  a `with`), or it keeps its descriptor until the program exits.
- **Dates are `DateTime`.** `DateTime.now()`, its fields, arithmetic and
  formatting are the primary time API, like Python's `datetime`. The int
  timestamp functions (`time.now()`, `add_days`, `format_timestamp`) are
  for code that stores Unix seconds.
- **`min`, `max` and `abs` are builtins.** `min` and `max` work on ints,
  floats, and anything ordered, and `abs` on any value with an `abs()`
  method, as in Python. `math.min`, `math.max`, `math.abs` and
  `math.clamp` take floats, and their `_int` twins are older spellings;
  `cmp.clamp` is the generic clamp.
- **Internal helpers start with `_`.** A module function or class whose name
  starts with `_` is an implementation detail; do not import it.

Where two modules overlap, one is the home of the feature and the other
keeps a thin alias: paths belong to [std.path](stdlib/path.md) (`fs.join`,
`fs.basename`, and friends forward to it), URL encoding to
[std.url](stdlib/url.md) (`encoding.url_encode` is the same), byte hex to
[std.encoding](stdlib/encoding.md) (`crypto.to_hex` is the same), and
`fmt.to_hex` formats an int. `std.option` and `std.list` repeat prelude
methods as free functions for older code; call the methods.

## The modules

### Text and formatting

| Module | What it is for |
|--------|----------------|
| [std.string](stdlib/string.md) | methods on `str`: slicing, case, search, replace; character sets |
| [std.fmt](stdlib/fmt.md) | padding, joining, number bases, the `Debug` trait |
| [std.regex](stdlib/regex.md) | regular expressions |
| [std.textwrap](stdlib/textwrap.md) | wrapping, filling, dedenting, and indenting text |
| [std.html](stdlib/html.md) | HTML escaping and unescaping |
| [std.difflib](stdlib/difflib.md) | comparing sequences, unified diffs, close matches |
| [std.pprint](stdlib/pprint.md) | readable layout of nested values |
| [std.unicodedata](stdlib/unicodedata.md) | Unicode normal forms (NFC, NFD, NFKC, NFKD) |
| [std.encoding](stdlib/encoding.md) | hex and base64 |

### Data structures and iteration

| Module | What it is for |
|--------|----------------|
| [std.collections](stdlib/collections.md) | hash-backed `dict` and `set`, `Deque`, `PriorityQueue`, `Counter`, `DefaultDict`, `ChainMap` |
| [std.list](stdlib/list.md) | utility functions over the built-in `list` |
| [std.option](stdlib/option.md) | combinators over the built-in `Option` |
| [std.iter](stdlib/iter.md) | lazy iterator adapters and consumers |
| [std.itertools](stdlib/itertools.md) | Python's itertools over lists: product, permutations, combinations, groupby, ... |
| [std.functools](stdlib/functools.md) | reduce, partial, memoize, and a result cache |
| [std.heapq](stdlib/heapq.md) | heap functions over a list: push, pop, nlargest, merge |
| [std.bisect](stdlib/bisect.md) | binary search and sorted insertion |
| [std.cmp](stdlib/cmp.md) | sorting and comparison helpers |
| [std.hash](stdlib/hash.md) | non-cryptographic hashing |

### Numbers

| Module | What it is for |
|--------|----------------|
| [std.math](stdlib/math.md) | float and integer math, constants |
| [std.random](stdlib/random.md) | a seeded random number generator |
| [std.statistics](stdlib/statistics.md) | mean, median, stdev, quantiles, correlation, regression |
| [std.bigint](stdlib/bigint.md) | integers of any size |
| [std.decimal](stdlib/decimal.md) | exact decimal arithmetic for money |
| [std.fractions](stdlib/fractions.md) | exact rational numbers |
| [std.secrets](stdlib/secrets.md) | secure tokens and random choices, like Python's `secrets` |

### Input, output, and the system

| Module | What it is for |
|--------|----------------|
| [std.io](stdlib/io.md) | console input and output, `StringIO`, the `Reader` and `Writer` traits |
| [std.fs](stdlib/fs.md) | files and directories |
| [std.path](stdlib/path.md) | path strings, and `Path`, Python's `pathlib.Path` |
| [std.glob](stdlib/glob.md) | finding files by pattern, `fnmatch` |
| [std.shutil](stdlib/shutil.md) | copying, moving, and removing trees, `which`, disk usage |
| [std.tempfile](stdlib/tempfile.md) | temporary files and directories that clean up after themselves |
| [std.env](stdlib/env.md) | environment, arguments, platform, `.env` files |
| [std.cli](stdlib/cli.md) | command line parsing, like Python's `argparse` |
| [std.process](stdlib/process.md) | run external programs, `Command` with env, cwd, and timeout |
| [std.time](stdlib/time.md) | timestamps and calendar conversions |
| [std.calendar](stdlib/calendar.md) | leap years, weekdays, month grids and text calendars |

### Data formats

| Module | What it is for |
|--------|----------------|
| [std.csv](stdlib/csv.md) | CSV readers and writers, like Python's `csv` |
| [std.toml](stdlib/toml.md) | TOML parsing, decoding into classes, and writing |
| [std.ini](stdlib/ini.md) | INI files, like Python's `configparser` |
| [std.xml](stdlib/xml.md) | parse, search, build, and write XML, like `xml.etree.ElementTree` |
| [std.mail](stdlib/mail.md) | build MIME email messages and send them over SMTP |
| [std.mimetypes](stdlib/mimetypes.md) | MIME types from file names and back |
| [std.archive](stdlib/archive.md) | read and write zip and tar (`.tar.gz`) archives |

### Networking

| Module | What it is for |
|--------|----------------|
| [std.net](stdlib/net.md) | TCP sockets |
| [std.http](stdlib/http.md) | an HTTP client and server, with streaming responses and WebSockets |
| [std.tls](stdlib/tls.md) | verified TLS streams and STARTTLS upgrades |
| [std.websocket](stdlib/websocket.md) | WebSocket clients and the connection type `std.http` serves |
| [std.json](stdlib/json.md) | JSON parse and stringify |

### Concurrency, errors, FFI, testing

| Module | What it is for |
|--------|----------------|
| [std.sync](stdlib/sync.md) | channels for goroutines |
| [std.error](stdlib/error.md) | the `Error` type and `Result` helpers |
| [std.ffi](stdlib/ffi.md) | bridge values to C and access raw memory |
| [std.test](stdlib/test.md) | assertions for test programs |
| [std.core](stdlib/core.md) | the always-in-scope core traits |
