# Raven for Python developers

Raven reads like Python with braces, so most Python habits carry over. This
page lists what is different, in the order you are likely to hit it. Each
row describes Raven as it is today; the [language reference](language-reference.md)
has the full rules.

## At a glance

| Python | Raven | Notes |
| --- | --- | --- |
| `def add(a, b):` | `fun add(a: int, b: int) -> int {` | Parameter types are required; the return type is required when there is a value. |
| indentation blocks | `{ }` blocks | Newlines still end statements; `;` is optional. |
| `x = 1` | `let x = 1` / `var x = 1` | `let` cannot be reassigned, `var` can. Types are inferred. |
| `True`, `False`, `None` | `true`, `false`, `None` | `None` is an `Option` value, not a universal null. |
| `f"total {n}"` | `"total ${n}"` | Every string interpolates; format specs work: `"${x:.2}"`. |
| `"%d" % n` | `"${n}"` | There is no `%` formatting. `"{} and {}".format(a, b)` works, with the same specs. |
| `7 / 2` is `3.5` | `7 / 2` is `3.5` | Same as Python 3. The compiler warns when `int / int` is only printed. |
| `7 // 2` | `7 div 2` | `//` starts a comment in Raven. |
| `if xs:`, `while queue:` | `if xs {`, `while queue {` | Collections, strings, numbers and `Option`s test as in Python; other classes need `__bool__`. |
| `name or "anon"` | the same, on an `Option` | `opt or default` unwraps; elsewhere `and`/`or` give a `bool`. |
| `0 <= i < n`, `x is None` | the same | `x == None` works too. |
| `a \| b`, `a & b`, `a - b` on sets | the same | `d \| e` merges dicts; `**=` and `\|=` work. |
| `and`, `or`, `not`, `in` | the same | `x not in xs` works too. |
| `a if c else b` | the same | |
| `lambda x: x + 1` | `x => x + 1` | Block bodies: `(x: int) => { return x + 1 }`. |
| `f(x, key=1)` | `f(x, key: 1)` | Named arguments use `:`. Defaults work as in Python. |
| `def f(*args, flag=False, **kw)` | `fun f(*args: int, flag: bool = false, **kw: str)` | Each collector has one element type; `f(*xs)` and `f(**d)` spread. |
| nested `def`, `nonlocal` | nested `fun`; `var` | A lambda or nested function can assign the `var`s it uses; no `nonlocal` needed. |
| `xs[1:3]`, `xs[::-1]`, `xs[1:3] = ys` | the same | `xs[1..3]` is the same slice; ranges are `a..b` (exclusive) and `a..=b`. |
| `del xs[i]`, `del d[k]` | the same | `del xs[a:b]` removes a range. |
| `t[0]`, `len(t)`, `x in (a, b)` | the same | `t.0` also reads an item; the position of `t[i]` must be a number unless every item has one type. |
| `map(int, parts)`, `key=len` | `map(int, parts)`, `key: len` | A builtin passed as a value is the function it names. |
| `case Point(x=0, y=y):` | `case Point(x: 0, y: y) {` | Keyword class patterns use `:`. |
| `f"{n:,} {x=} {s!r}"` | `"${n:,} ${x=} ${s!r}"` | The whole format mini-language works. |
| `for i, x in enumerate(xs):` | `for i, x in enumerate(xs) {` | Comprehensions are the same: `[x * 2 for x in xs if x > 0]`, with any number of `for` and `if` clauses. |
| `sum(x * x for x in xs)` | the same | A generator expression fed to `sum`, `any`, `all` or `for` runs as one loop with no list. |
| `def gen(): yield x` | `fun gen() -> Iterator[int] { yield x }` | Compiled to a state machine, not a thread. `yield from xs` works. |
| `a, b = b, a`, `first, *rest = xs` | `a, b = b, a`, `let first, *rest = xs` | `let a, b = ...` or `var` for new names; a starred name only works there. `x = y = 0` chains. |
| `for ... else`, `while ... else` | the same | `pass` and the walrus `(n := f())` work too. |
| a script with top-level statements | the same | Only in the file you run; a module with top-level statements is an error. |
| `import math` | `import std.math` | The standard library lives under `std`. |
| `from .models import User` | `from "./models" import User` | Local files are quoted paths. |
| `pip install`, `venv` | `rvpm add`, `rv.toml` | Dependencies are git tags; see [rvpm](rvpm.md). |
| `pytest` | `rvpm test` | `test_*` functions in `*_test.rv` files. |
| `try:` / `except E as e:` / `finally:` / `raise` | `try { } except e { } finally { }`, `raise e` | Sugar over `Result` and `?`; see Errors below. |
| `def __str__(self)`, `__eq__`, `__len__`, `__add__`, ... | `fun __str__(self) -> str`, ... | Dunder methods are the Raven protocol methods (`to_string`, `eq`, `len`, `add`); an unknown dunder is an error. |
| `key, value = line.split("=")` | the same | Unpacking a list panics on a length mismatch, like Python's `ValueError`. |
| `@property`, `@staticmethod`, `@dataclass` | the same | A method without `self` is already static and every class already has what `@dataclass` adds, so the last two change nothing. There are no other decorators; `@classmethod` is a static method that builds `Self(...)`. |
| a class inside a class | the same, with braces | `Outer.Inner` outside, `Inner` inside; no access to an outer instance. |
| `with open(p) as f:` | `with open(p)? as f { }` | `open` comes from `from std.fs import open`. The class implements `Resource`. |
| `threading`, `asyncio` | `spawn`, channels | Goroutines run in parallel on every core. |

## Types

Every value has a type known at compile time. Locals are inferred, so most
code only writes types on function signatures and class fields:

```rust
fun average(xs: list[float]) -> float {
    var total = 0.0
    for x in xs {
        total += x
    }
    return total / float(len(xs))
}

fun main() {
    let scores = [3.5, 4.0, 5.0]
    print("average ${average(scores):.2}")
}
```

The built-in collection types are `list[T]`, `dict[K, V]`, `set[T]` and
tuples. An empty literal needs its element type from somewhere: a pushed
value, an annotation, or the function it is passed to.

`int` and `float` mix the way Python mixes them in arithmetic (`1 + 2.5` is
`3.5`), but a parameter or variable of type `int` will not accept a `float`.
Convert with `int(x)`, `float(x)` and `str(x)`.

## Classes

Fields are declared in the class body, with optional defaults. There is no
`__init__`: the class is constructed by field, positionally or by name.
Methods take `self` explicitly; a method without `self` is static.

```rust
class Account {
    owner: str
    balance: float = 0.0

    fun deposit(self, amount: float) {
        self.balance += amount
    }

    fun empty(owner: str) -> Account = Account(owner: owner)
}

fun main() {
    let a = Account("ann", 10.0)
    a.deposit(5.0)
    let b = Account.empty("bob")
    print("${a.owner} ${a.balance} ${b.balance}")
}
```

Classes print and compare with `==` automatically when their fields
can. Operators come from methods with plain names: `add` for `+`, `index`
for `x[i]`, `equals` for `==`, `lt` for `<`. Shared behavior across types
goes through traits (`trait Shape { fun area(self) -> float }`) or a base
class: `class Dog: Animal { ... }` inherits `Animal`'s fields and methods,
and an override calls the base version with `super().name(...)`. There is
no `__init__` to chain, since `Dog("rex", "lab")` sets the base fields too;
setup code that `__post_init__` would hold goes in `fun init(self)`.

## Errors: Result instead of exceptions

A function that can fail returns `Result[T, E]` (`Ok(value)` or
`Err(error)`), and a value that may be missing is `Option[T]` (`Some(value)`
or `None`). `?` returns early with the error, which covers most uses of
`try`/`raise`:

```rust
fun parse_port(text: str) -> Result[int, Error] {
    let n = text.parse_int().ok_or(error("not a number: ${text}"))?
    if n < 1 or n > 65535 {
        return Err(error("port out of range: ${n}"))
    }
    return Ok(n)
}

fun main() {
    match parse_port("80x") {
        case Ok(port) { print("port ${port}") }
        case Err(e) { print("bad port: ${e}") }
    }
}
```

`try`/`except`/`finally` work too, as local sugar over the same `Result`s: a
failing `?` or a `raise` inside `try` jumps to the matching `except`, and
`except "io" as e` matches an error's kind. Nothing unwinds, so they cost no
more than `?`.

```rust
fun port_or_default(text: str) -> int {
    var port = 80
    try {
        port = text.parse_int().ok_or(error("not a number"))?
    } except e {
        print("using 80: " + e.message)
    }
    return port
}
```

`with` works on any class that implements `Resource` (`enter` and
`exit(failed)`), and on `Mutex`, `File` and sockets from the standard library.

Bugs that Python reports as `IndexError`, `KeyError` or `ZeroDivisionError`
are panics in Raven: the program stops and prints the message with the line
it came from. Use `d.get(k)` (an `Option`) instead of `d[k]` when a key may
be missing. The [debugging page](debugging.md) shows the output and how to
get a backtrace.

## Concurrency: goroutines instead of threads

`spawn` starts a goroutine. Goroutines are cheap (start thousands), run in
parallel on every core, and talk through channels. There is no global
interpreter lock and no `async`/`await`: a blocking call only blocks its own
goroutine.

```rust
from std.sync import channel

fun main() {
    let results: Channel[int] = channel()
    for i in 1..=3 {
        spawn {
            results.send(i * i)
        }
    }
    var total = 0
    for _ in 0..3 {
        total += results.recv()
    }
    print(total) // 14
}
```

Lists and dicts shared between goroutines are memory-safe but not
synchronized; guard shared state with a `Mutex` from `std.sync`, or pass
values through channels.

## Projects and tools

| Task | Python | Raven |
| --- | --- | --- |
| Run a file | `python app.py` | `raven run app.rv` |
| New project | `mkdir`, `venv` | `rvpm new app` |
| Add a dependency | `pip install x` | `rvpm add github.com/user/x` |
| Run tests | `pytest` | `rvpm test` |
| Format | `black` | `raven fmt --write file.rv` or `rvpm fmt` |
| Type check | `mypy` | `raven check file.rv` (also part of every build) |
| Editor support | Pylance | `raven lsp`, started by the VS Code extension ([Editor setup](editor.md)) |

A Raven program compiles to a native executable: `raven build app.rv -o app`
or `rvpm build` makes one you can copy to another machine of the same OS.
