# std.core

The foundational traits every Raven program builds on. `std.core` is the
prelude: the compiler merges it into every program before name resolution, so
its traits and impls are always in scope. You never write `import std.core`,
and there is nothing to import selectively.

```rust
fun main() {
    print(42.to_string()) // 42
    print(3.compare(7) < 0) // true (3 sorts before 7)
}
```

These traits make the rest of the standard library polymorphic. A function
bounded by one of them, for example `fun f[T: ToString](x: T)`, works for any
type that implements it, including your own.

## The traits

| Trait | Method | Purpose |
|-------|--------|---------|
| `ToString` | `to_string(self) -> str`, `repr(self) -> str` | Generic textual rendering. The basis of generic printing and of string interpolation for user types. |
| `Eq` | `equals(self, other: Self) -> bool` | Structural equality. Reflexive, symmetric, and transitive for the built-in impls. |
| `Ord` | `compare(self, other: Self) -> int`, plus `lt`, `le`, `gt`, `ge` | Total ordering. Negative when `self` sorts first, zero when equal, positive otherwise. |
| `Hash` | `hash(self) -> int` | Stable hash for hash maps and sets. A `Hash` type should also be `Eq` so equal values hash equally. |
| `Iterator[T]` | `next(self) -> Option[T]` | A sequence producing values one at a time. The element type `T` is a parameter on the trait. |
| `Resource` | `enter(self)`, `exit(self, failed: bool)` | What a `with` block calls on entry and on every way out. `enter` defaults to doing nothing. |

`Self` in a signature means the implementing type, so `Eq for int` reads as
`equals(self, other: int) -> bool`.

## ToString

```text
trait ToString {
    fun to_string(self) -> str
    fun repr(self) -> str
}
```

Renders a value as text. `print` and string interpolation both render any
value whose type implements `ToString`, so implementing it is what lets a type
print.

`repr` is the text shown for a value inside a list, dict, set, tuple, or
`Option`. Its default returns `to_string()`; `str` and `char` override it to
quote the value, which is why `print(["a"])` shows `["a"]`. As in Python, the
quoted form escapes backslashes, the quote character, `\n`, `\r`, `\t`, and
other control characters (`\x01`), so the text is unambiguous and stays on
one line: `print(["a\nb"])` shows `["a\nb"]`. It is meant for reading, not
as source: `${` is not escaped, so pasting a repr back into code may
interpolate.

Built in for `int`, `float`, `bool`, `char`, and `str`. The scalar impls
render through interpolation (`"${self}"`); `ToString for str` returns the
string unchanged.

```rust
fun main() {
    print(42.to_string()) // 42
    print(true.to_string()) // true
    print(3.14.to_string()) // 3.14

    let count = 3
    print("count = ${count}") // count = 3 (interpolation uses ToString)
}
```

## Eq

```text
trait Eq {
    fun equals(self, other: Self) -> bool
}
```

Structural equality. Built in for `int`, `float`, `bool`, `char`, and
`str`. The scalar impls compare with `==`; `str` compares byte by byte.

```rust
fun main() {
    print(2.equals(2)) // true
    print("ab".equals("ab")) // true
    print("ab".equals("ba")) // false
}
```

## Ord

```text
trait Ord {
    fun compare(self, other: Self) -> int
    fun lt(self, other: Self) -> bool
    fun le(self, other: Self) -> bool
    fun gt(self, other: Self) -> bool
    fun ge(self, other: Self) -> bool
}
```

Total ordering. `compare` returns a negative `int` when `self` sorts before
`other`, zero when they are equal, and a positive `int` when `self` sorts
after. Built in for `int`, `float`, `char`, `bool` (`false` sorts before
`true`), and `str` (lexicographic over bytes).

Only `compare` is required. `lt`, `le`, `gt`, and `ge` have default bodies
built on `compare`, and they are what `<`, `<=`, `>`, and `>=` call on classes
and tuples.

```rust
fun main() {
    print(3.compare(7)) // -1
    print(7.compare(3)) //  1
    print(5.compare(5)) //  0
    print("apple".compare("apply")) // -1
}
```

Use the sign of the result rather than the exact magnitude: only `< 0`,
`== 0`, and `> 0` are guaranteed.

```rust
fun max[T: Ord](a: T, b: T) -> T {
    if a.compare(b) >= 0 {
        return a
    }
    return b
}

fun main() {
    print(max(3, 7)) // 7
    print(max("cat", "ant")) // cat
}
```

## Hash

```text
trait Hash {
    fun hash(self) -> int
}
```

A stable hash for keying hash maps and sets. Built in for `int` (identity),
`bool` (`0` or `1`), `str` (a multiplier-31 rolling hash over the bytes),
`char` (the hash of its one-character string), and tuples of hashable
elements. A `Hash` type should also be `Eq`, so that equal values produce
equal hashes.

`Hash for float` is not provided.

```rust
fun main() {
    print(7.hash()) // 7
    print(true.hash()) // 1
}
```

## Iterator&lt;T&gt;

```text
trait Iterator[T] {
    fun next(self) -> Option[T]
}
```

A sequence that yields values one at a time. `next` returns `Some(value)`
while elements remain and `None` when the sequence is exhausted. The element
type `T` is a generic parameter on the trait (Raven has no associated types
yet). The lazy adapter pipeline that builds on this lives in
[std.iter](iter.md). A function with `yield` returns an `Iterator[T]` too;
see [generators](../language-reference.md#generators).

## Using traits as generic bounds

Write a trait after a type parameter to require that the argument implements
it. Inside the function you can then call the trait's methods on that
parameter. Dispatch is resolved statically at each call site, so there is no
runtime overhead.

```rust
fun describe[T: ToString](x: T) -> str {
    return "value: ${x.to_string()}"
}

fun main() {
    print(describe(42)) // value: 42
    print(describe(true)) // value: true
    print(describe("hi")) // value: hi
}
```

A type participates in a bound by implementing the trait. Implement it for your
own class or enum and that type becomes usable everywhere the bound appears:

```rust
class Point {
    x: int
    y: int
}

impl ToString for Point {
    fun to_string(self) -> str = "(${self.x}, ${self.y})"
}

fun describe[T: ToString](x: T) -> str {
    return "value: ${x.to_string()}"
}

fun main() {
    print(describe(Point(x: 1, y: 2))) // value: (1, 2)
}
```

## Deriving for user types

Most of the time you do not hand-write these impls. A class or enum whose
fields allow it gets `Eq`, `Hash`, and `ToString` automatically, and
`@derive(...)` generates the others from the fields. This covers types
declared in your program and its packages; a standard library type
implements only the traits its own page lists:

```rust
@derive(Ord, Debug)
class User {
    id: int
    name: str
}
```

`Ord`, `Debug`, `ToJson`, and `FromJson` are derivable, and `Eq`, `Hash`, and
`ToString` can be derived explicitly too. Every field must already implement
the trait being derived. See the `@derive` section of the
[language reference](../language-reference.md) for the full list and rules.

## Worked example: generic comparison and sorting key

```rust
class Score {
    name: str
    points: int
}

impl Ord for Score {
    fun compare(self, other: Score) -> int = self.points.compare(other.points)
}

impl ToString for Score {
    fun to_string(self) -> str = "${self.name}: ${self.points}"
}

// Works for int, str, Score, or anything else that is Ord.
fun higher[T: Ord + ToString](a: T, b: T) -> str {
    if a.compare(b) >= 0 {
        return a.to_string()
    }
    return b.to_string()
}

fun main() {
    let ada = Score(name: "Ada", points: 90)
    let bob = Score(name: "Bob", points: 75)
    print(higher(ada, bob)) // Ada: 90
    print(higher(3, 8)) // 8
}
```

## Builtin functions

Python's builtins are in scope everywhere. Each one is rewritten at compile
time into a method call or a call to a prelude function, so it costs nothing
over the method form. A file that declares its own function, value, or import
by one of these names uses its own instead.

| Builtin | Means |
|---|---|
| `len(x)` | `x.len()` |
| `abs(x)`, `hash(x)`, `repr(x)` | `x.abs()`, `x.hash()`, `x.repr()` (strings quoted) |
| `str(x)`, `int(x)`, `float(x)` | `x.to_string()`, `x.as_int()`, `x.as_float()`; with no argument `""`, `0`, `0.0` |
| `bool(x)` | `x != 0` for numbers, not empty for `str`, `list`, `dict`, `set`, `is_some()` for an `Option`; `bool()` is `false` |
| `list(xs)`, `set(xs)`, `dict(pairs)` | a new collection from a list, set, dict, or string; `set()` and `dict()` are empty; `dict(a: 1, b: 2)` has `str` keys |
| `sum(xs)`, `sum(xs, start)` | `xs.sum()`; with `start`, adds with `+` from `start`, so lists and classes with `add` work too |
| `min(xs)`, `max(xs)` | the smallest or largest item; panics on an empty list unless `default:` is given |
| `min(a, b, ...)`, `max(a, b, ...)` | the smallest or largest argument |
| `min(xs, key: f)`, `max(xs, key: f)` | compared by `f(x)`; the first of equal items wins |
| `sorted(xs)`, `sorted(xs, key: f, reverse: true)` | a sorted copy; the sort is stable, also in reverse |
| `xs.sort(key: f, reverse: true)` | sort in place by a key |
| `reversed(xs)` | a reversed copy |
| `enumerate(xs)`, `enumerate(xs, start)` | `(index, item)` pairs counting from `start` (also `start: n`) |
| `zip(a, b)`, `zip(a, b, c)` | tuples of items at the same position, as long as the shortest list |
| `range(stop)`, `range(start, stop, step)` | the integers from `start` up to, not including, `stop` |
| `map(f, xs)`, `filter(f, xs)` | `xs.map(f)`, `xs.filter(f)` |
| `any(xs)`, `all(xs)` | whether some or every item of a `list[bool]` is true; both stop at the first answer |
| `round(x)`, `round(x, n)` | the nearest int; with `n`, `x` rounded to `n` decimals (halves go to the even neighbor) |
| `divmod(a, b)` | `(a div b, a % b)` on ints |
| `pow(a, b)`, `pow(a, b, m)` | `a ** b`; with `m`, the modular power, without overflow |
| `ord(c)`, `chr(n)` | the code point of a one-character string, and back |
| `input()`, `input(prompt)` | print `prompt`, then read a line without its newline |
| `print(a, b, sep: ", ", end: "")` | print the arguments, separated by `sep` |

Where the table says `xs`, a set, a dict (its keys), a string (its
characters) or a tuple whose items share a type works like a list. `sorted`,
`min`, `max`, `sum`, `reversed`, `enumerate`, `list`, `map` and `filter`, and
the first argument of `zip`, also take an iterator.

A call that matches none of the forms is reported with the forms the builtin
takes.

```rust
class Person {
    name: str
    age: int
}

fun main() {
    print(round(2.567, 2), max(3, 1, 2), divmod(7, 2)) // 2.57 3 (3, 1)
    print(any([x > 2 for x in [1, 2, 3]]), all([true, false])) // true false
    print(list(map(x => x * 2, [1, 2])), sum([[1], [2]], [])) // [2, 4] [1, 2]
    print(ord("a"), chr(98), bool(""), pow(3, 200, 1000)) // 97 b false 1
    print(dict([("a", 1)]), set([1, 1, 2])) // {"a": 1} {1, 2}
    let people = [Person(name: "bo", age: 30), Person(name: "al", age: 25)]
    print(max(people, key: p => p.age).name) // bo
    print(sorted(["bb", "a", "ccc"], key: s => len(s), reverse: true)) // ["ccc", "bb", "a"]
    for i, name in enumerate(["x", "y"], start: 1) {
        print(i, name) // 1 x, then 2 y
    }
}
```

## See also

- [std.cmp](cmp.md) for comparison helpers built on `Ord`.
- [std.collections](collections.md) for maps and sets that key on `Eq` and `Hash`.
- [std.iter](iter.md) for the lazy adapter pipeline over `Iterator[T]`.
- The [language reference](../language-reference.md) for traits, generics,
  bounds, and `@derive`.
