# std.string

Methods for working with text. `std.string` adds an `impl str` block, so
a bare `import std.string` brings every method below into scope as a method
on any `str` value.

```rust
import std.string

fun main() {
    let name = "  Ada Lovelace  "
    print(name.trim().to_upper()) // ADA LOVELACE
}
```

## Importing

```rust
import std.string
```

Import the whole module (not a selective `{ ... }` list): the methods are
merged from an `impl str` block, and the bare import is what merges it.

Two methods are built into the compiler and need **no** import:

| Built in | Meaning |
|----------|---------|
| `str.len()` | character count (alias of `length`) |
| `str.is_empty()` | `len() == 0` |

Everything else (`concat`, `to_upper`, `substring`, `replace`, ...) comes
from `import std.string`.

## Characters and bytes

As in Python, `len(s)`, `s[i]`, `s[a..b]`, and every index a method takes or
returns (`find`, `index_of`, `substring`, `char_at`, `matches_at`, regex spans)
count **characters** (Unicode code points), so they never cut a character in
half. The `byte_*` methods count UTF-8 bytes, for protocols and file formats
that measure in bytes.

```rust
fun main() {
    let s = "héllo"
    print(len(s), s.byte_len()) // 5 6
    print(s[1], s[1..3], s.reverse()) // é él olléh
    print(s.index_of("l"), s.byte_index_of("l")) // 2 3
}
```

A string remembers whether it is pure ASCII, so for ASCII text (the usual
case) indexing is O(1). For other text `s[i]` walks from the start, so a loop
over indices is quadratic; iterate with `for c in s` instead.

Before Raven 3.11 these methods counted bytes. To keep byte offsets, switch
`len`/`length` to `byte_len`, `substring`/`slice` to `byte_slice`, `index_of`
and `last_index_of` to `byte_index_of` and `byte_last_index_of`, and `find` to
`byte_find`.

## Inspecting

### `length(self) -> int`

The number of characters in the string. An older alias of `len`; prefer
`len(s)` or `s.len()`.

```rust
import std.string

fun main() {
    print("raven".length()) // 5
    print("raven".len()) // 5 (built in, no import needed)
}
```

### `is_empty(self) -> bool`

True when the string is empty. Also available built in.

### `is_blank(self) -> bool`

True when the string is empty or contains only ASCII whitespace (space, tab,
newline, carriage return, vertical tab, form feed).

```rust
import std.string

fun main() {
    print("   \t\n".is_blank()) // true
    print(" x ".is_blank()) // false
}
```

## Slicing

### `char_at(self, i: int) -> str`

The character at index `i` as a one-character string. An out-of-range or
negative index yields the empty string; `s[i]` is the same but counts a
negative index from the end and panics when out of range.

### `byte_at(self, i: int) -> int`

The raw byte value (0..255) at byte offset `i`, or `-1` when `i` is out of
range.

```rust
import std.string

fun main() {
    print("raven".byte_at(0)) // 114
    print("raven".byte_at(9)) // -1
}
```

### `substring(self, start: int, end: int) -> str`

The characters in the half-open range `[start, end)`, clamped to
`0..length`. A `start` at or past `end` yields the empty string. `s[a..b]`
and `slice(a, b)` are the same but count negative bounds from the end.

```rust
import std.string

fun main() {
    print("raven".substring(1, 4)) // ave
    print("raven".char_at(0)) // r
}
```

### Byte methods

| Method | Result |
|---|---|
| `byte_len()` | the length in UTF-8 bytes |
| `byte_at(i)` | the byte at offset `i` as an int, or `-1` |
| `byte_slice(start, end)` | bytes `start..end` as a str; negative bounds count from the end |
| `byte_index_of(needle)`, `byte_last_index_of(needle)` | byte offset of a match, or `-1` |
| `byte_find(needle)` | byte offset of the first match, or `None` |

A byte range that cuts a multi-byte character gives a str that is not valid
UTF-8, so use these where the bytes matter, such as an HTTP `Content-Length`.

```rust
fun main() {
    let body = "naïve"
    print(body.byte_len(), body.byte_slice(0, 2), body.byte_find("v")) // 6 na Some(4)
}
```

## Case and whitespace

### `to_upper(self) -> str` and `to_lower(self) -> str`

Case mapping. ASCII text maps `a`-`z` and `A`-`Z` and leaves other bytes;
text with any non-ASCII character uses the Unicode rules, so
`"straße".to_upper()` is `"STRASSE"` and `"ÉCOLE".to_lower()` is `"école"`.

### `capitalize(self) -> str` and `title(self) -> str`

`capitalize` upper-cases the first character and lower-cases the rest.
`title` does that for every word, where a word starts after any character
that is not a letter: `"hello big-world".title()` is `"Hello Big-World"`.

### `is_digit`, `is_alpha`, `is_alnum`, `is_ascii`

`is_digit`, `is_alpha`, and `is_alnum` are true when the string is non-empty
and every character is a digit, a letter, or either. They follow Unicode, so
`"é".is_alpha()` and `"\u{661}\u{662}".is_digit()` are true; ASCII text never
leaves the fast byte check. `is_ascii_digit` and `is_ascii_alpha` accept ASCII
characters only. `is_ascii` is true when every byte is below 128, the empty
string included.

```rust
fun main() {
    print("é".is_alpha(), "abc1".is_alpha(), "42".is_ascii_digit()) // true false true
}
```

### `char_count(self) -> int`

The number of characters, the same as `len`: `"héllo".char_count()` is 5.
`byte_len()` counts UTF-8 bytes (6 here).

### `trim(self) -> str`

Remove leading and trailing whitespace, including Unicode spaces such as the
no-break space U+00A0. Interior whitespace is kept. `strip()` is the same.

```rust
import std.string

fun main() {
    print("Hello".to_upper()) // HELLO
    print("  hi  ".trim()) // hi
}
```

### `repeat(self, n: int) -> str`

The string concatenated `n` times. A non-positive `n` yields the empty
string.

```rust
import std.string

fun main() {
    print("ab".repeat(3)) // ababab
}
```

### `trim_start(self) -> str` and `trim_end(self) -> str`

Remove leading (`trim_start`) or trailing (`trim_end`) whitespace only,
leaving the other end untouched.

```rust
import std.string

fun main() {
    print("  hi  ".trim_start()) // "hi  "
    print("  hi  ".trim_end()) // "  hi"
}
```

### `reverse(self) -> str`

The string with its characters in reverse order: `"héllo".reverse()` is
`"olléh"`.

```rust
import std.string

fun main() {
    print("raven".reverse()) // nevar
}
```

## Searching

### `find(self, needle: str) -> Option[int]` and `rfind(self, needle: str) -> Option[int]`

The index of the first (or last) occurrence of `needle`, or `None` when
it is absent. These are `index_of` and `last_index_of` with an `Option`
instead of `-1`.

```rust
fun main() {
    print("key=value".find("=")) // Some(3)
    print("key=value".find("#")) // None
}
```

### `index_of(self, needle: str) -> int`

The index of the first occurrence of `needle`, or `-1` when it is absent.
An empty needle matches at `0`.

### `last_index_of(self, needle: str) -> int`

The index of the last occurrence of `needle`, or `-1` when it is absent.
An empty needle matches at `length`.

### `count(self, needle: str) -> int`

The number of non-overlapping occurrences of `needle`, scanning left to right.
An empty needle counts as `0`.

```rust
import std.string

fun main() {
    print("a-b-a".last_index_of("a")) // 4
    print("a-b-a".count("a")) // 2
}
```

### `contains(self, needle: str) -> bool`

True when `needle` occurs anywhere in the string.

### `starts_with(self, prefix: str) -> bool` and `ends_with(self, suffix: str) -> bool`

Prefix and suffix tests, compared by bytes.

### `matches_at(self, needle: str, at: int) -> bool`

True when `needle` occurs starting at character index `at`; false when
`at` is out of range. Handy for hand-written scanning.

```rust
import std.string

fun main() {
    let path = "report.csv"
    print(path.ends_with(".csv")) // true
    print(path.index_of(".")) // 6
    print(path.contains("port")) // true
}
```

## Transforming

### `concat(self, other: str) -> str`

Join two strings. String interpolation (`"${a}${b}"`) is usually clearer for
building up text, but `concat` is the explicit method form.

### `replace(self, from: str, to: str) -> str`

Replace every non-overlapping occurrence of `from` with `to`, scanning left
to right. An empty `from` returns the input unchanged.

```rust
import std.string

fun main() {
    print("a-b-c".replace("-", "+")) // a+b+c
    print("one".concat(" ").concat("two")) // one two
}
```

## Splitting

### `split(self, sep: str) -> list[str]`

Split on every non-overlapping occurrence of `sep`, left to right. Consecutive
separators produce empty pieces. An empty `sep` returns the whole string as a
single element.

```rust
import std.string

fun main() {
    for p in "a,b,c".split(",") {
        print(p) // a, then b, c
    }
}
```

### `splitn(self, sep: str, limit: int) -> list[str]` and `rsplit(self, sep: str, maxsplit: int) -> list[str]`

`splitn` splits into at most `limit` pieces from the left, the last piece
keeping the rest; a `limit` below 1 splits on every separator. `rsplit` is
Python's: at most `maxsplit` splits from the right, no limit when negative.
`s.split(sep, maxsplit)` is the same from the left.

### `partition(self, sep: str) -> (str, str, str)` and `rpartition(self, sep: str) -> (str, str, str)`

Split at the first (or last) `sep` into `(before, sep, after)`, as in Python.
When `sep` is absent, `partition` returns `(self, "", "")` and `rpartition`
returns `("", "", self)`.

### `strip_prefix`, `strip_suffix`, `remove_prefix`, `remove_suffix`

`strip_prefix(p)` is the rest after `p`, or `None` when the string does not
start with `p`; `strip_suffix` is the same at the end. `remove_prefix` and
`remove_suffix` return the string unchanged instead of `None`.

```rust
fun main() {
    print("a.b.c".splitn(".", 2)) // ["a", "b.c"]
    print("a.b.c".rsplit(".", 1)) // ["a.b", "c"]
    print("k=v=w".partition("=")) // ("k", "=", "v=w")
    print("v1.2".strip_prefix("v")) // Some("1.2")
    print("a.rv".remove_suffix(".py")) // a.rv
}
```

### `split_whitespace(self) -> list[str]`

Split on runs of ASCII whitespace, discarding empty pieces. Leading and
trailing whitespace produce no empty elements.

```rust
import std.string

fun main() {
    for w in "  one   two  ".split_whitespace() {
        print(w) // one, then two
    }
}
```

### `lines(self) -> list[str]`

Split into lines on `\n`, stripping a trailing `\r` from each line so both
Unix and Windows endings work. A trailing newline does not produce a final
empty line.

```rust
import std.string

fun main() {
    for l in "x\r\ny".lines() {
        print(l) // x, then y
    }
}
```

## Python names and signatures

Python's spellings work with Python's arguments. Where Raven had another name
first, both work; the Python one is the one to reach for.

| Python | Notes |
|---|---|
| `strip()`, `lstrip()`, `rstrip()` | also `strip(chars)` and friends, which remove any of `chars`; `trim`, `trim_start`, `trim_end` are the same without `chars` |
| `split()`, `split(sep)`, `split(sep, maxsplit)` | no argument splits on runs of whitespace (`split_whitespace`) |
| `rsplit(sep, maxsplit)`, `splitlines()` | `splitlines` is `lines` |
| `index(sub)`, `rindex(sub)` | panic when `sub` is absent; `find` and `rfind` return an `Option` instead |
| `startswith(p)`, `endswith(p)` | `p` may be a tuple or list of strings: true when any matches |
| `isalpha()`, `isdigit()`, `isalnum()`, `isspace()`, `isupper()`, `islower()` | `isalpha`, `isdigit`, and `isalnum` look at ASCII |
| `upper()`, `lower()`, `swapcase()`, `capitalize()`, `title()` | |
| `casefold()` | lowercase for caseless comparison, with `ß` folded to `ss` |
| `zfill(width)` | zeros after any sign |
| `center(width)`, `ljust(width)`, `rjust(width)` | each also takes a fill character |
| `removeprefix(p)`, `removesuffix(s)` | also `remove_prefix`, `remove_suffix` |
| `expandtabs()`, `expandtabs(tabsize)` | |
| `count(sub)`, `replace(old, new)`, `partition(sep)`, `rpartition(sep)`, `join(xs)` | |
| `format(...)` | `{}`, `{0}`, `{!r}`, `{{`, and the specs of `${x:spec}` (`{:>8}`, `{:.2f}`, `{:05}`); one to six arguments |

`format` is for a template held in a variable; for a literal, interpolation
(`"${a} and ${b}"`) is shorter and faster.

```rust
fun main() {
    print("xxhixx".strip("x"), "a  b\tc".split(), "a,b,c".split(",", 1)) // hi ["a", "b", "c"] ["a", "b,c"]
    print("hello".index("l"), "-7".zfill(4), "ab".center(6, "*")) // 2 -007 **ab**
    print("file.rv".endswith((".rv", ".py")), "  ".isspace()) // true true
    let template = "{} scored {:.1f}"
    print(template.format("ann", 9.25)) // ann scored 9.2
}
```

## Character sets

As in Python's `string` module, `std.string` has `ascii_lowercase`,
`ascii_uppercase`, `ascii_letters`, `digits`, `hexdigits`, `octdigits`,
`punctuation`, `whitespace`, and `printable`.

```rust
import std.string

fun main() {
    print(string.digits, string.ascii_uppercase) // 0123456789 ABCDEFGHIJKLMNOPQRSTUVWXYZ
    print("x" in string.ascii_letters, "Straße".casefold() == "STRASSE".casefold()) // true true
}
```

## Parsing

### `parse_int(self) -> Option[int]`

Parse a base-10 integer with an optional leading `+` or `-`. The string is
trimmed first. Returns `None` when it is empty or holds any non-digit
character.

```rust
import std.string

fun main() {
    match "  -42 ".parse_int() {
        case Some(n) { print(n) } // -42
        case None { print("no int") }
    }
    match "12x".parse_int() {
        case Some(n) { print(n) }
        case None { print("no int") } // no int
    }
}
```

### `parse_float(self) -> Option[float]`

Parse a floating point number the way Python's `float()` does: an optional
sign, digits with an optional `.fraction` and `e`/`E` exponent, or `inf`,
`infinity`, or `nan` in any case. The string is trimmed first and the result
is correctly rounded (`"0.3"` parses to the float that prints as `0.3`).
Returns `None` on any trailing or invalid character.

```rust
import std.string

fun main() {
    match "3.5e2".parse_float() {
        case Some(f) { print(f) } // 350.0
        case None { print("no float") }
    }
}
```

## Comparison and matching

`str` values compare lexicographically by bytes with `<`, `<=`, `>`, and
`>=`, and they support `==`. A string literal can also be a `match` pattern,
compared by content:

```rust
fun classify(word: str) -> int {
    return match word {
        case "yes" { 1 }
        case "no" { 0 }
        case _ { -1 }
    }
}
```

## Template

`Template(template: text)` is Python's `string.Template`: `$name` and
`${name}` are placeholders, and `$$` is a literal `$`. It suits text a user
edits, where `${}` interpolation does not apply. `substitute(mapping)` returns
`Err` for a placeholder missing from the dict or a `$` without a name;
`safe_substitute(mapping)` leaves those as written.

```rust
from std.string import Template

fun main() {
    let t = Template(template: "Hello $who, you owe $$\${amount}.")
    print(t.substitute({"who": "Ada", "amount": "5"}).unwrap()) // Hello Ada, you owe $5.
    print(t.safe_substitute({"who": "Bo"})) // Hello Bo, you owe $${amount}.
}
```

In a Raven string literal `${` starts interpolation, so write the template
with `\${` (or read it from a file) when it uses the braced form.

## Worked example: a tiny slug builder

```rust
import std.string

fun slug(title: str) -> str {
    return title.trim().to_lower().replace(" ", "-")
}

fun main() {
    print(slug("  Hello World  ")) // hello-world
}
```

## See also

- [std.fmt](fmt.md) for padding, joining, and number formatting.
- [std.regex](regex.md) for pattern matching beyond literal substrings.
- The [language reference](../language-reference.md) for string literals,
  interpolation, and block strings.
