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

## The modules

### Text and formatting

| Module | What it is for |
|--------|----------------|
| [std.string](stdlib/string.md) | methods on `str`: slicing, case, search, replace |
| [std.fmt](stdlib/fmt.md) | padding, joining, number bases, the `Debug` trait |
| [std.regex](stdlib/regex.md) | regular expressions |
| [std.encoding](stdlib/encoding.md) | hex and base64 |

### Data structures and iteration

| Module | What it is for |
|--------|----------------|
| [std.collections](stdlib/collections.md) | hash-backed `dict` and `set` |
| [std.list](stdlib/list.md) | utility functions over the built-in `list` |
| [std.option](stdlib/option.md) | combinators over the built-in `Option` |
| [std.iter](stdlib/iter.md) | lazy iterator adapters and consumers |
| [std.itertools](stdlib/itertools.md) | Python's itertools over lists: product, permutations, combinations, groupby, ... |
| [std.functools](stdlib/functools.md) | reduce, partial, memoize, and a result cache |
| [std.cmp](stdlib/cmp.md) | sorting and comparison helpers |
| [std.hash](stdlib/hash.md) | non-cryptographic hashing |

### Numbers

| Module | What it is for |
|--------|----------------|
| [std.math](stdlib/math.md) | float and integer math, constants |
| [std.random](stdlib/random.md) | a seeded random number generator |

### Input, output, and the system

| Module | What it is for |
|--------|----------------|
| [std.io](stdlib/io.md) | console input and output |
| [std.fs](stdlib/fs.md) | files and directories |
| [std.path](stdlib/path.md) | path string manipulation (no IO) |
| [std.env](stdlib/env.md) | environment, arguments, platform |
| [std.process](stdlib/process.md) | run external programs |
| [std.time](stdlib/time.md) | timestamps and calendar conversions |

### Networking

| Module | What it is for |
|--------|----------------|
| [std.net](stdlib/net.md) | TCP sockets |
| [std.http](stdlib/http.md) | an HTTP client and server |
| [std.tls](stdlib/tls.md) | verified TLS streams and STARTTLS upgrades |
| [std.json](stdlib/json.md) | JSON parse and stringify |

### Concurrency, errors, FFI, testing

| Module | What it is for |
|--------|----------------|
| [std.sync](stdlib/sync.md) | channels for goroutines |
| [std.error](stdlib/error.md) | the `Error` type and `Result` helpers |
| [std.ffi](stdlib/ffi.md) | bridge values to C and access raw memory |
| [std.test](stdlib/test.md) | assertions for test programs |
| [std.core](stdlib/core.md) | the always-in-scope core traits |
