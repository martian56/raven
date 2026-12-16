# std.regex

Regular expressions: compile a pattern once into a reusable handle, then test
for a match, find the first match or every match, pull out capture groups,
replace matches, and split on a pattern.

```rust
from std.regex import compile

fun main() {
    match compile("[0-9]+") {
        case Ok(re) {
            print(re.is_match("order 42")) // true
            re.free()
        }
        case Err(e) { print(e.message) }
    }
}
```

The engine is RE2-style (Rust's `regex` crate): matching takes linear time,
and backreferences (`\1` inside a pattern) and lookaround (`(?=...)`,
`(?<=...)`) are not supported. Named groups are written `(?P<name>...)` or
`(?<name>...)`.

## Python's `re` functions

The module has Python's `re` functions with the same argument order. They
compile the pattern (keeping a small cache) and panic on an invalid one, as
Python raises `re.error`; call `compile` to get a `Result` instead.

| Function | Returns |
|---|---|
| `search(p, s, flags = 0)` | the first match anywhere, `Option[Match]` |
| `match_start(p, s, flags = 0)` | a match at the start of `s` (Python's `re.match`; `match` is a keyword in Raven) |
| `fullmatch(p, s, flags = 0)` | a match covering all of `s` |
| `findall(p, s, flags = 0)` | the matched text, or group 1 when the pattern has groups |
| `finditer(p, s, flags = 0)` | every match, `list[Match]` |
| `sub(p, repl, s, count = 0, flags = 0)` | `s` with matches replaced; `\1`, `\g<1>`, `\g<name>` insert groups |
| `subn(...)` | `(text, count)` |
| `sub_with(p, f, s, count = 0, flags = 0)` | replacements computed by `f(match)`, like passing a function to `re.sub` |
| `split(p, s, maxsplit = 0, flags = 0)` | the pieces between matches, with the groups in between when the pattern has groups |
| `escape(s)` | `s` with special characters escaped |

The flags are `IGNORECASE` (`I`), `MULTILINE` (`M`), `DOTALL` (`S`), and
`VERBOSE` (`X`), combined with `|`; `compile(p, flags)` takes them too. A
compiled `Regex` has the same methods: `search`, `match_start`, `fullmatch`,
`findall`, `finditer`, `sub`, `subn`, `sub_with`, and `split_max` (Python's
`split`, since `split` below keeps its older behavior).

A `Match` gives `group(i = 0)`, `named(name)`, `groups()`, `groupdict()`,
`start(i)`, `end(i)`, `span(i)` (character positions), and `matched(i)`.
`group` returns `""` for a group that did not take part; `groups()` and
`groupdict()` use `None` for it, as Python does. `findall` with several
groups returns group 1 for each match where Python returns tuples; use
`findall_groups` for every group.

Matches follow the engine's leftmost-first rule, so a pattern whose first
alternative can match empty differs from Python in one case: after an empty
match, Python also tries a non-empty match at the same position (`|a` on
`"a"` finds `""`, `"a"`, `""`), while Raven moves on (`""`, `""`). Put the
non-empty alternative first (`a|`) to get Python's result.

```rust
import std.regex
from std.regex import Match

fun main() {
    print(regex.sub("(\\w)(\\d)", "\\2\\1", "a1 b2")) // 1a 2b
    match regex.search("(?P<user>\\w+)@(?P<host>[\\w.]+)", "mail ada@example.com") {
        case Some(m) { print(m.named("user"), m.span()) } // ada (5, 20)
        case None {}
    }
    print(regex.findall("\\d+", "a1 b22")) // ["1", "22"]
    print(regex.split("[,;]", "a,b;c", maxsplit: 1)) // ["a", "b;c"]
    print(regex.search("HELLO", "say hello", regex.IGNORECASE).is_some()) // true
    print(regex.sub_with("\\d+", (m: Match) -> str => str(int(m.group()) * 2), "x5 y21")) // x10 y42
}
```

## Importing

```rust
from std.regex import compile
```

`compile` is the entry point. The methods on `Regex` arrive with the type, so
they need no separate selector.

## Compiling a pattern

A pattern is compiled once into a `Regex` handle, then reused for every match
operation. Compiling is the only fallible step: an invalid pattern is reported
here rather than at each match.

### `compile(pattern: str, flags: int = 0) -> Result[Regex, Error]`

Compile `pattern` into a reusable `Regex`. On success the result is
`Ok(Regex)`. An invalid pattern is `Err(Error)` from [std.error](error.md),
tagged with kind `"regex"`, its message the underlying syntax error.

```rust
from std.regex import compile

fun main() {
    let result = compile("(") // unbalanced group
    match result {
        case Ok(re) { re.free() }
        case Err(e) { print(e.message) } // a regex syntax error
    }
}
```

## Freeing a handle

The runtime keeps a compiled pattern in a process-wide registry. The entry is
released after the `Regex` is garbage collected, so you do not have to free
it. `free()` releases it right away, which is useful for a large pattern you
are done with; calling it twice is harmless.

### `free(self)`

Release the compiled pattern and drop its registry entry. Do not call any other
method on the handle afterward.

## Matching

### `is_match(self, text: str) -> bool`

True when the pattern matches anywhere in `text`.

```rust
from std.regex import compile

fun main() {
    match compile("^[a-z]+$") {
        case Ok(re) {
            print(re.is_match("raven")) // true
            print(re.is_match("R2D2")) // false
            re.free()
        }
        case Err(e) { print(e.message) }
    }
}
```

### `find(self, text: str) -> Option[str]`

The first match in `text`, or `None` when there is no match. A matched empty
string is `Some("")`, distinct from `None`.

```rust
from std.regex import compile

fun main() {
    match compile("[0-9]+") {
        case Ok(re) {
            match re.find("room 237, floor 4") {
                case Some(s) { print(s) } // 237
                case None { print("no digits") }
            }
            re.free()
        }
        case Err(e) { print(e.message) }
    }
}
```

### `find_all(self, text: str) -> list[str]`

Every non-overlapping match in `text`, in order. No matches yields an empty
list.

```rust
from std.regex import compile

fun main() {
    match compile("[0-9]+") {
        case Ok(re) {
            for n in re.find_all("a1 b22 c333") {
                print(n) // 1, then 22, then 333
            }
            re.free()
        }
        case Err(e) { print(e.message) }
    }
}
```

## Capture groups

### `captures(self, text: str) -> list[str]`

The capture groups of the first match: group 0 (the whole match) first, then
groups 1, 2, and so on. An unmatched optional group is an empty string. No
match yields an empty list.

```rust
from std.regex import compile

fun main() {
    match compile("([0-9]+)-([0-9]+)") {
        case Ok(re) {
            let groups = re.captures("range 10-20 here")
            print(groups[0]) // 10-20  (whole match)
            print(groups[1]) // 10
            print(groups[2]) // 20
            re.free()
        }
        case Err(e) { print(e.message) }
    }
}
```

### `capture_names(self) -> list[str]` and `named_captures(self, text: str) -> dict[str, str]`

`capture_names` lists each group's name in order, `""` for group 0 and for an
unnamed group. `named_captures` maps each named group of the first match to
its text (`""` when an optional group did not match); no match gives an empty
dict.

```rust
from std.regex import compile

fun main() {
    let re = compile("(?P<key>[a-z]+)=(?P<val>[0-9]+)").unwrap()
    print(re.named_captures("cost=42")) // {"key": "cost", "val": "42"}
    re.free()
}
```

## Match positions

`find_span(text)` returns the character range `(start, end)` of the first match, or
`None`. `find_span_at(text, from)` starts looking at character `from`, and
`find_all_spans(text)` returns the range of every non-overlapping match.

```rust
from std.regex import compile

fun main() {
    let re = compile("[0-9]+").unwrap()
    print(re.find_span("ab 12 c")) // Some((3, 5))
    print(re.find_all_spans("1 22 333")) // [(0, 1), (2, 4), (5, 8)]
    re.free()
}
```

## Replacing

### `replace_all(self, text: str, repl: str) -> str`

Replace every non-overlapping match in `text` with `repl`. Group references in
`repl` are honored: `$1` and `${1}` for numbered groups, `$name` for named
groups. Prefer `sub`, which reads Python's `\1` and `\g<name>` and has no
`$2x` trap (a `$` followed by letters is read as a group name).

```rust
from std.regex import compile

fun main() {
    match compile("([a-z]+)@([a-z]+)") {
        case Ok(re) {
            let masked = re.replace_all("ada@host bob@host", "$1@***")
            print(masked) // ada@*** bob@***
            re.free()
        }
        case Err(e) { print(e.message) }
    }
}
```

## Splitting

### `split(self, text: str) -> list[str]`

Split `text` on the pattern, returning the pieces in order.

```rust
from std.regex import compile

fun main() {
    match compile("[, ]+") {
        case Ok(re) {
            for part in re.split("a, b,  c   d") {
                print(part)
            }
            re.free()
        }
        case Err(e) { print(e.message) }
    }
}
// commas and spaces, run together
// a, b, c, d
```

## Supported syntax

The engine is RE2-style, with linear-time matching and **no** backreferences
and **no** lookaround (no `\1` inside the pattern, no `(?=...)` or `(?<=...)`).
The usual constructs are supported: character classes, anchors, quantifiers,
alternation, groups, named groups, and Unicode classes.

## A note on newlines in results

`find_all`, `captures`, and `split` return their pieces as a `list[str]`.
Internally the pieces are joined on `\n` to cross the runtime boundary, so a
matched substring or split piece that itself contains a literal newline reads
back as two list elements. A pattern that does not match newline content is
unaffected.

## Worked example: parsing key=value lines

```rust
from std.regex import compile

fun main() {
    let lines = ["host=localhost", "port=8080", "debug=true"]

    // Match the value that follows `=` on each line.
    match compile("=([a-z0-9]+)") {
        case Ok(re) {
            for line in lines {
                match re.find(line) {
                    case Some(hit) { print("${line} -> ${hit}") } // ... -> =localhost ...
                    case None { print("skip: ${line}") }
                }
            }
            re.free()
        }
        case Err(e) { print("bad pattern: ${e.message}") }
    }
}
```

Output (`find` returns the whole match, so the `=` is included):

```
host=localhost -> =localhost
port=8080 -> =8080
debug=true -> =true
```

## See also

- [std.string](string.md) for literal substring search and replace when you do
  not need a full pattern.
- [std.error](error.md) for the `Error` type that `compile` returns on failure.
