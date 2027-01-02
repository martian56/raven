# Language reference

Raven reads like Python with braces. Statements end at a newline (a `;` is
allowed but rarely needed), blocks use `{ }`, and types are checked at
compile time but mostly inferred. A program starts at `fun main()`, or, in a
script, at its first top-level statement (see [Scripts](#scripts)).
Inside `( )` and `[ ]` a newline does not end the expression, so a long
condition can break before its operator:

```rust
fun main() {
    let total = (1
        + 2
        + 3)
    let ok = (total > 5
        and total < 10)
    print(total, ok)
}
```

```rust
from std.math import sqrt

class Point {
    x: float = 0.0
    y: float = 0.0

    fun len(self) -> float = sqrt(self.x * self.x + self.y * self.y)
}

fun main() {
    let p = Point(x: 3.0, y: 4.0)
    print("length ${p.len()}")
}
```

## Variables

`let` introduces a binding that cannot be reassigned. `var` introduces one
that can.

```rust
fun main() {
    let name = "raven"
    var count = 0
    count += 1
    print("${name} ${count}")
}
```

Assigning to a `let` binding is a compile error that suggests `var`.
`let` freezes the binding, not the value: a `let` list can still be pushed
to, and a `let` object's fields can still be set.

Types are inferred from the initializer, including from later use: an empty
list takes its element type from what is pushed into it. Annotate when you
want to be explicit.

```rust
let count: int = 0
var names = []
names.push("ann") // names is list[str]
```

At module level (outside any function), `var` declares a mutable global and
`let` an immutable one, initialized before `main` in declaration order;
assigning to a module `let` is an error that suggests `var`. A module `let`
whose value is a literal or arithmetic over literals (including `**`) is a
compile-time constant, inlined at each use.

```rust
let MAX: int = 100
var counter = 0

fun record() {
    counter += 1
}
```

## Built-in types

| Type | Meaning |
|------|---------|
| `int` | 64-bit signed integer |
| `float` | 64-bit floating point |
| `bool` | `true` or `false` |
| `str` | immutable UTF-8 text, indexed by character |
| `char` | a single Unicode scalar value |
| `list[T]` | growable list |
| `dict[K, V]` | hash map (`K` must implement `Eq` and `Hash`) |
| `set[T]` | hash set |
| `Option[T]` | `Some(value)` or `None` |
| `Result[T, E]` | `Ok(value)` or `Err(error)` |
| `(A, B)` | tuple of up to six values |

`T?` is shorthand for `Option[T]`. Integer literals accept `0xff`, `0b1010`,
`0o17`, and `_` separators such as `1_000_000`.

Convert with `x as float`, `x as int` (truncates toward zero), and `x as str`,
or with the builtins `float(x)`, `int(x)`, and `str(x)`. `int("42")` and
`float("3.5")` parse text and panic on bad input; `"42".parse_int()` and
`"3.5".parse_float()` return an `Option` instead. See [Numbers](#numbers) for
how arithmetic mixes the two.
The same conversions are methods: `x.as_int()` and `x.as_float()` on
`int` and `float`, `b.as_int()` on `bool`, and `s.as_int()` and
`s.as_float()` on a `str` (which panic like `int(s)` and `float(s)`).

## Numbers

Numbers behave like Python's, with a fixed 64-bit `int`.

- An `int` mixed with a `float` in arithmetic, including `**`, is promoted to
  `float`: `1 + 2.5` is `3.5` and `2 ** 0.5` is `1.4142135623730951`.
- An `int` compared with a `float` compares the exact values, as in Python:
  `3 == 3.0` is true, and `2 ** 53 + 1 > 2.0 ** 53` is true even though the
  int does not fit a float exactly.
- `/` is true division and always gives a `float`: `7 / 2` is `3.5`. Before
  3.9 two ints gave an int, so the compiler warns when `int / int` is only
  printed, interpolated into a string, or passed to `str`/`to_string`, where
  the change would show up silently as `2.5` or `3.0`. Write `a div b` for
  the integer result, or `a.as_float() / b` to keep the float and silence the
  warning. Warnings are printed like errors but never stop the build.
- `a div b` is floor division. It rounds toward negative infinity, so
  `7 div 2` is `3` and `-7 div 2` is `-4`. On floats it gives the floor as a
  `float`: `7.5 div 2.0` is `3.0`. (`//` starts a comment, so floor division
  is a word, like `and` and `or`.)
- `%` takes the sign of the divisor, so `a == (a div b) * b + a % b`:
  `-7 % 3` is `2` and `7 % -3` is `-2`. The same holds for floats.
- An int `/`, `div`, or `%` by zero panics. Float division by zero follows
  IEEE 754 (`1.0 / 0.0` is `inf`).
- `**` and `abs()` on ints panic when the result does not fit; `+`, `-`, and
  `*` wrap. `int(x)` of a float panics when `x` is NaN, infinite, or out of
  range, and `int(s)` panics when the text is not an int that fits.
- `float(s)` and `parse_float` are correctly rounded (`float("0.3")` is
  `0.3`) and accept `inf`, `-inf`, and `nan`.
- `x.round()` rounds to the nearest int with halves going to the even
  neighbor: `0.5.round()` is `0`, `1.5.round()` and `2.5.round()` are `2`.
- A float prints with the shortest digits that read back as the same value,
  and with an exponent when it is very large or small: `0.1`, `5.0`,
  `1e+300`, `1e-07`.

```rust
print(7 / 2)                 // 3.5
print(7 div 2, -7 div 2)     // 3 -4
print(-7 % 3)                // 2
print(1 + 0.5)               // 1.5
print(float("0.1") * 3)      // 0.30000000000000004
print(2.5.round())           // 2
```

## Tuples

```rust
fun divmod(a: int, b: int) -> (int, int) {
    return (a div b, a % b)
}

let (q, r) = divmod(17, 5)
let pair = ("ada", 36)
print(pair.0, pair.1, pair[0], pair[-1])
var a = 1
var b = 2
(a, b) = (b, a)
```

As in Python, the parentheses are optional when unpacking, assigning, or
returning: `let q, r = divmod(17, 5)`, `a, b = b, a`, and `return a, b`.
Swapping or permuting names this way builds no tuple. When the value is a
list, the names take its items, as in Python's `key, value = line.split("=")`,
and the program panics with the counts when the list has a different length.
`*name` collects the
rest of a list into a new list, and the list must hold at least as many
items as the names around the star (otherwise the program panics with the
counts):

```rust
fun main() {
    var a = 1
    var b = 2
    a, b = b, a
    let first, *rest = [1, 2, 3, 4]
    let *init, last = [1, 2, 3, 4]
    print(a, b, first, rest, init, last) // 2 1 1 [2, 3, 4] [1, 2, 3] 4
    let key, value = "port=8080".split("=")
    print(key, value) // port 8080
    var x = 0
    var y = 0
    x = y = 5 // the value is computed once, then assigned left to right
    print(x, y) // 5 5
}
```

`t[0]` and `t[-1]` read an item as `t.0` does; the position must be written
out, since the items may have different types. `len(t)` works on any tuple,
and a tuple whose items all have one type is also a sequence: `for x in t`,
`x in t`, `list(t)` and `t[i]` with a computed `i`, so
`if ext in (".png", ".jpg")` reads as in Python.

Tuples compare, hash, order, and print by their items, so they work as dict
keys and sort naturally. `()` is the unit value. A tuple of two to six items
is an instance of the prelude classes `Tuple2` to `Tuple6`, so
`Tuple2[int, str]` and `(int, str)` name the same type.

## Strings

Strings use double quotes and support escapes (`\n`, `\t`, `\\`, `\"`,
`\u{1F600}`). `${expr}` interpolates any value that implements `ToString`,
which includes every built-in type and, automatically, your own classes.

```rust
let name = "Raven"
print("Hello, ${name}! 2 + 2 = ${2 + 2}")
print("${3.14159:.2} [${name:>8}] [${7:03}]") // 3.14 [   Raven] [007]
```

A format spec after `:` follows Python's mini-language,
`[[fill]align][sign][#][0][width][,|_][.precision][type]`: alignment is `<`,
`>`, `^`, or `=` (pad after the sign), the sign is `+`, `-`, or a space, `#`
adds `0x`/`0o`/`0b`, `,` and `_` group digits, and the type is one of
`d x X o b c` for integers and `f F e E g G %` for numbers. A precision with
no type gives that many decimals (`${x:.2}` is `3.14`). A width with no
alignment puts numbers on the right and everything else on the left, so
`${n:5}` lines up a column of numbers. `${x!r}` formats the
`repr` (strings in quotes) and `${x=}` writes the expression, `=`, and the
value, as in Python. The spec is read at compile time, so a bad one is a
compile error that lists these parts.

```rust
fun main() {
    let n = 1234567
    let x = 0.256
    print("${n:,} ${255:#x} ${5:08b} ${x:.1%} ${x:.3e} ${n:+}")
    // 1,234,567 0xff 00000101 25.6% 2.560e-01 +1234567
    print("${x=} ${n=:_}") // x=0.256 n=1_234_567
}
```

`+` joins strings, `+=` appends, and `"ab" * 3` repeats. As in Python,
`len(s)`, `s[i]` and `s[1..4]` count characters (`"héllo"[1]` is `"é"`),
`"ell" in s` tests for a substring, and `for c in s` (or `s.chars()`) visits
each character. `s.byte_len()`, `s.byte_at(i)` and `s.byte_slice(a, b)` work
on the UTF-8 bytes. ASCII strings index in constant time; other strings walk
from the start. String methods (`len`, `split`, `strip`, `upper`, `lower`,
`replace`, `startswith`, `endswith`, `join`, `find`, `index_of`, `partition`,
`parse_int`, and more) need no import; `" ".join(parts)` joins a list. Triple-quoted strings
(`"""..."""`) are raw and keep newlines.

## Operators

- Arithmetic: `+ - * / %`, `div` for floor division, and `**` for powers
  (`2 ** 10`, `x ** 0.5`)
- Comparison: `== != < <= > >=`. Comparisons chain as in Python:
  `0 <= i < n` is `0 <= i and i < n`, with `i` evaluated once.
  `x == None` and `x != None` test an `Option`, like `x is None`.
- Logic: `and`, `or`, `not` (see [Truthiness](#truthiness) for non-`bool`
  operands)
- Membership: `x in xs` and `x not in xs` (lists, sets, dict keys, substrings)
- Identity: `a is b` and `a is not b` (the same object; classes and lists), and `x is None` / `x is not None` for options
- Conversion: `x as int`, `x as float`, `x as str`
- Bitwise: `& | ^ << >>` and unary `~` (`~x` is `-x - 1` on an int); on sets, `|`, `&`, `-` and `^` are union,
  intersection, difference and symmetric difference, and `d | e` merges two
  dicts into a new one (`e` wins on a shared key)
- Compound assignment: `+= -= *= /= %= **= &= |= ^= <<= >>=`
- Conditional value: `a if cond else b`
- Ranges: `a..b` (excludes `b`) and `a..=b` (includes `b`)
- `?` propagates an `Err` or `None` out of the current function

`==` compares values and `is` compares identity: two equal objects are
`==` but only `is` the same one when they are one object. Every class and
enum you declare whose fields can be compared gets `==` automatically; a type holding a function or trait object
needs a written `impl Eq` before it can be compared. Standard library types
are not covered by this: one supports `==` only where its module implements
`Eq` (for example `Path`, `Uuid`, and `DateTime`, but not `Duration`).

A class supports an operator by defining its method: `add`, `sub`, `mul`,
`div` (for `/`), `floordiv` (for `div`), `mod`, and `neg` for arithmetic,
`bitor`, `bitand`, `bitxor`, `shl`, `shr` and `bitnot` for `|`, `&`, `^`, `<<`,
`>>` and unary `~`, `index` and `set_index` for `x[i]`
and `x[i] = v`. `lt`, `le`, `gt` and `ge` give the comparisons, and
`equals` (or `eq`, Python's `__eq__`) gives `==` and `!=`. Implementing `Ord`
(its `compare` method) gives `<`, `<=`, `>`, and `>=`. A compound assignment
uses the same method: `v += w` is `v = v + w`, also on a field (`b.pos += w`)
or an item (`vs[0] += w`).

```rust
class Vec2 {
    x: float
    y: float

    fun add(self, o: Vec2) -> Vec2 = Vec2(self.x + o.x, self.y + o.y)

    fun mul(self, k: float) -> Vec2 = Vec2(self.x * k, self.y * k)
}

let v = Vec2(1.0, 2.0) + Vec2(3.0, 4.0) * 2.0
```

When the left operand has no method for the operator, the right operand's
reflected method runs, as with Python's `__rmul__`: `3 * m` calls
`m.rmul(3)` (likewise `radd`, `rsub`, `rdiv`, `rmod`, `rbitor`, ...). A
class with a `call` method can be called like a function, and `sum(xs, start)`
adds any values that support `+`.

```rust
class Money {
    cents: int

    fun add(self, o: Money) -> Money = Money(self.cents + o.cents)
    fun mul(self, k: int) -> Money = Money(self.cents * k)
    fun rmul(self, k: int) -> Money = self.mul(k)
}

class Adder {
    n: int

    fun call(self, x: int) -> int = x + self.n
}

fun main() {
    print((3 * Money(2)).cents) // 6
    print(sum([Money(1), Money(2)], Money(0)).cents) // 3
    let add5 = Adder(5)
    print(add5(10)) // 15
}
```

Python's dunder names work too: a method spelled `__str__`, `__repr__`,
`__eq__`, `__lt__` (and `__le__`, `__gt__`, `__ge__`), `__hash__`, `__len__`,
`__iter__`, `__next__`, `__contains__`, `__getitem__`, `__setitem__`,
`__call__`, `__enter__`, `__exit__`, `__add__` and the other arithmetic and
bitwise dunders (`__truediv__` is `div`, `__floordiv__` is `floordiv`,
`__radd__` is `radd`, `__invert__` is `bitnot`) is the Raven method of the
same meaning, so `print(p)`, `p == q`, `len(p)` and `x in p` call it. A dunder
Raven has no use for (`__del__`, `__ne__`) is an error rather than a method
that is never called.

```rust
class Temp {
    c: float

    fun __str__(self) -> str = "${self.c} C"
    fun __lt__(self, o: Temp) -> bool = self.c < o.c
    fun __len__(self) -> int = 1
}

fun main() {
    print(Temp(21.5), Temp(3.0) < Temp(4.0), len(Temp(0.0))) // 21.5 C true 1
}
```

### Truthiness

A condition (of `if`, `elif`, `while`, a conditional value, a comprehension
`if`, or `assert`), the operand of `not`, and the operands of `and`/`or`
inside a condition may be a value instead of a `bool`, tested as Python tests
it. The test is decided from the type at compile time and costs one compare:

| Type | True when |
| --- | --- |
| `list`, `dict`, `set`, `str` | not empty |
| `int`, `float` | not zero |
| `Option[T]` | `Some` |
| a class with `fun __bool__(self) -> bool` | `__bool__` returns true |

Any other class is not a condition, so `if user` on a plain object is a type
error. Outside a condition, `and` and `or` still take `bool`s, with one
exception: `opt or default` on an `Option[T]` gives the value inside, or the
default (evaluated only when needed) when the option is `None`. With an
`Option` on both sides, it gives the first one that is `Some`.

```rust
fun main() {
    let xs: list[int] = []
    if not xs {
        print("empty")
    }
    var queue = [1, 2]
    while queue {
        print(queue.pop())
    }
    let nick: str? = None
    print(nick or "anon") // anon
    let x = 5
    print(1 < x < 10, x ** 2) // true 25
    print({1, 2} | {2, 3}, {1, 2} & {2, 3}) // {1, 2, 3} {2}
}
```

## Functions

```rust
fun add(a: int, b: int) -> int {
    return a + b
}

fun square(x: int) -> int = x * x
```

Parameters can have default values, and callers can pass arguments by name:

```rust
fun greet(name: str, greeting: str = "hello", punct: str = "!") -> str {
    return greeting + " " + name + punct
}

fun main() {
    print(greet("ann"))
    print(greet("bob", punct: "?"))
}
```

Methods work the same way. Arguments are matched to the method of the
receiver's class once its type is known, so `make().scale(k: 3)`,
`self.items[0].scale(k: 3)`, and `x.grow(by: 2)` on a generic `x: T` with a
`[T: Grower]` bound all reach the right parameters, even when other classes
have a `scale` or `grow` with different ones. Through a trait (a trait-typed
value or a generic bound) the trait's own parameter names and defaults apply.
Named arguments on a method of a built-in type such as `dict.get` are an error.
A class reached through a module alias takes named arguments too: `geo.Point(x: 1, y: 2)`, `time.DateTime.of(...)`.
A function called through its module (`math.isclose(a, b)`) fills its defaults
the same way. A default value is evaluated in the module that declares the
function, so it can name that module's private helpers and constants.

```rust
class Server {
    name: str

    fun listen(self, port: int, host: str = "127.0.0.1") -> str {
        return "${self.name} on ${host}:${port}"
    }
}

fun main() {
    let s = Server(name: "app")
    print(s.listen(8080))
    print(s.listen(8080, host: "0.0.0.0"))
}
```

`*name: T` collects the remaining positional arguments into a `list[T]`, and
`**name: T` collects named arguments that match no other parameter into a
`dict[str, T]`. Parameters after `*name`, or after a bare `*`, can only be
passed by name. At the call site, `*xs` passes a list as all of the `*`
parameter and `**d` passes a dict as all of the `**` parameter. The list and
dict are built where the function is called, so there is no lookup at run
time.

```rust
fun total(*nums: int) -> int = sum(nums)

fun connect(host: str, *, port: int = 80, tls: bool = false) -> str {
    return "${host}:${port} tls=${tls}"
}

fun tag(name: str, **attrs: str) -> str {
    return name + " " + str(len(attrs))
}

fun main() {
    print(total(1, 2, 3))
    let xs = [4, 5]
    print(total(*xs))
    print(connect("db", port: 5432))
    print(tag("a", href: "x.html", id: "top"))
}
```

A function can declare functions inside its body. A nested function sees the
enclosing function's parameters and locals and can call itself and the nested
functions next to it. One that uses none of them, nor `self`, compiles to an
ordinary top-level function; the others become lambdas, so they cannot be
generic or have defaults.

```rust
fun count_down(start: int) -> list[int] {
    var out: list[int] = []
    fun step(k: int) {
        if k < 0 {
            return
        }
        out.append(k)
        step(k - 1)
    }
    step(start)
    return out
}
```

Every path through a function with a return type must return a value.
`return`, `break`, `continue`, and `panic(msg)` never produce a value, so they
fit anywhere a value is expected.

A free (non-method), non-generic function that returns a call to itself runs
as a loop, so deep recursion of that shape does not grow the stack:
`return sum_to(n - 1, acc + n)` recurses millions of times. For an `int`
result, `return x + f(...)` or `return x * f(...)` is handled the same way
through an accumulator, as long as every such return in the function uses the
same operator. The rewrite applies when the function has parameters, its body
ends in `return`, and the body has no lambda, loop, `defer`, or `spawn` and
does not rebind a parameter; methods and other functions recurse normally.

## Lambdas

A lambda is `params => body`. Parameter types are inferred from where the
lambda is used; write them when there is nothing to infer from.

```rust
let doubled = [1, 2, 3].map(x => x * 2)
let total = [1, 2, 3].fold(0, (acc, x) => acc + x)
let clamp = (x: int) => {
    if x > 100 {
        return 100
    }
    return x
}
```

`return` in a block-bodied lambda leaves the lambda. A lambda shares the
`var`s and parameters it uses with the function that created it, so either
side sees the other's assignments, as in Python. Only a variable that a lambda
uses and that is assigned somewhere pays for this: it lives in a small heap
cell. Every other variable is copied into the lambda when it is created, and a
`let` cannot be assigned at all. A function type is written `fun(int) -> int`.

```rust
fun make_counter() -> fun() -> int {
    var n = 0
    return () => {
        n += 1
        return n
    }
}

fun main() {
    let next = make_counter()
    print(next(), next())
}
```

A goroutine started with `spawn` gets its own copy of each variable it uses,
taken when the `spawn` runs.

## Generators

A function whose body contains `yield` is a generator. It returns
`Iterator[T]`, and each `yield value` hands the next item to whoever is
looping over it; the body pauses there and resumes when the next item is asked
for. A bare `return` or the end of the body finishes it. `yield from xs`
yields every item of `xs`.

```rust
fun count_up(n: int) -> Iterator[int] {
    var i = 0
    while i < n {
        yield i
        i += 1
    }
}

fun read_records(lines: list[str]) -> Iterator[(str, int)] {
    for line in lines {
        if line.strip() == "" {
            continue
        }
        let parts = line.split(",")
        yield (parts[0], int(parts[1]))
    }
}

fun main() {
    for x in count_up(3) {
        print(x)
    }
    print(list(read_records(["a,1", "", "b,2"])))
}
```

The compiler turns a generator into a state machine: one object holds the
variables that live across a `yield` and the point to resume from, and
`next()` runs to the following `yield`. No goroutine or thread is involved,
so a generator in a hot loop costs about what a hand-written iterator class
does. A generator works anywhere an `Iterator[T]` does: in `for`, in
comprehensions, and with `next()`. `yield` cannot appear in a lambda, and a
generator cannot use `defer`. A `for` loop that contains a `yield` binds one
name; unpack a tuple inside the loop.

A `for` loop that calls a generator function closes the generator when it ends
early, by `break`, `return` or a failing `?`. The `finally` and `with` cleanup
around the current `yield` then runs:

```rust
fun rows() -> Iterator[int] {
    try {
        yield 1
        yield 2
    } finally {
        print("closed")
    }
}

fun main() {
    for row in rows() {
        print(row)
        break
    }
    print("done")
}
```

This prints `1`, `closed`, `done`. The generator closes before the cleanup of a
`with` or `try` around the loop. A generator kept in a variable stays open, so a
later loop can go on with it; call its `close()` when you are done, after which
`next()` returns `None`. One that is passed to another function or wrapped, as
in `rows().take(1)`, is not closed for you either.

## Control flow

<!-- check: skip -->

```rust
if n > 0 {
    print("positive")
} else if n < 0 {
    print("negative")
} else {
    print("zero")
}

let label = "big" if n > 100 else "small"
```

`elif` is the same as `else if`, and `for i, x in ...` as
`for (i, x) in ...`. `raven fmt` keeps whichever spelling the source uses:
`elif`, `for i, x`, `let a, b = ...`, `a, b = b, a`, `return a, b`,
`@property`, a format spec such as `.2f`, and a number literal such as `0xff`,
`1_000` or `1e-9`. A list written one item per line with a trailing comma
stays one item per line. Python spellings Raven does not take (`True`,
`f"..."`, `lambda`) are errors that name the Raven form.

Loops:

<!-- check: skip -->

```rust
for x in [3, 5, 7] {
    print(x)
}
for i in 0..10 {
    print(i)
}
while queue.len() > 0 {
    queue.pop()
}
let first = loop {
    break 42
}
```

`for` iterates lists, ranges, and anything with an `iter()`. `loop` yields
the value its `break` carries.

A `for` or `while` loop can take an `else` block, which runs when the loop
ends without `break`. This is the usual way to write a search:

```rust
fun report(xs: list[int], target: int) {
    for x in xs {
        if x == target {
            print("found")
            break
        }
    } else {
        print("not found")
    }
}

fun main() {
    report([1, 2, 3], 2) // found
    report([1, 2, 3], 9) // not found
}
```

`pass` is a statement that does nothing, for a body you have not written
yet; `{}` works too.

The walrus `(name := value)` binds `name` and yields the value. It works in
the condition of `if`, `elif`, and `while`, and in the expression a statement
starts with. The name stays in scope after an `if`; in a `while` condition it
is bound afresh on each pass and is visible in the body. The parentheses are
required. The value is computed where the walrus stands, so a walrus to the
right of a call, or on the right of `and`/`or`, is a compile error; bind the
value with `let` first there.

```rust
fun main() {
    let xs = [4, 8, 15]
    if (n := len(xs)) > 2 {
        print("${n} items")
    }
    let words = ["a", "bb", ""]
    var i = 0
    while (w := words[i]) != "" {
        print(w)
        i += 1
    }
}
```

`if let`, `while let`, and `let ... else` test a value against a pattern:

<!-- check: skip -->

```rust
if let Some(user) = find(id) {
    print(user.name)
}

while let Some(job) = jobs.pop_next() {
    run(job)
}

let port = match text.parse_int() {
    case Some(port) { port }
    case _ {
        return Err(error("bad port"))
    }
}
```

The `else` block of a `let ... else` must leave (`return`, `break`,
`continue`, or `panic`).

## Scripts

The file you run or build may hold statements at the top level instead of a
`fun main()`. They run in order, as in Python, and functions and classes can
sit between them. Functions and classes see the script's top-level `let` and
`var` variables, whatever the initializer: the type comes from the value, and
the variable is set when its line runs (one with a written type is set before
the script starts, as in any module). Names bound by unpacking
(`let q, r = divmod(17, 5)`) work the same way. Call a function that reads one
only after that line has run: reading it earlier stops the program with
an error that names the variable, like Python's `NameError`. The same goes
for a module `let x: T` or `var x: T` with no initializer that is read before
anything sets it. A variable whose initializer is a literal (`var n = 1`) is
set before the script starts, so an early read sees that value.

```rust
from std.math import sqrt

let xs = [3.0, 4.0]
print(sqrt(xs[0] * xs[0] + xs[1] * xs[1]))

fun double(v: float) -> float = v * 2.0

print(double(xs[1]))
```

```rust
let words = "red green blue".split(" ")
let q, r = divmod(17, 5)
var calls = 0

fun describe() -> str {
    calls += 1
    return "${len(words)} words, ${q} r ${r}"
}

print(describe())
words.push("black")
print(describe(), calls)
```

A file with both top-level statements and a `fun main` is an error, and so
is an imported module with top-level statements: code that should not run
on import lives in a function, which stands in for Python's
`if __name__ == "__main__":`.

## assert

`assert cond` stops the program when `cond` is false. The failure message is
the condition as written; a message after a comma replaces it. No import is
needed.

```rust
fun mean(xs: list[float]) -> float {
    assert len(xs) > 0, "mean of an empty list"
    return sum(xs) / float(len(xs))
}

fun main() {
    assert mean([3.0, 4.0, 5.0]) == 4.0
}
```

A failed `assert x == 5` prints `raven panic: assertion failed: x == 5`.

## defer

`defer expr` runs `expr` when the function returns, in reverse order of
registration. A `defer` inside a nested block still runs at the function's
return, so a `defer` in a loop holds every iteration's cleanup until then; use
`with` for cleanup at the end of a block. Defers do not run on `panic`.

## with

`with value as name { ... }` calls `value.enter()`, runs the block, and then
calls `value.exit(failed)`. The exit runs however the block ends: at its end,
or through `return`, `break`, `continue`, or a `?` or `raise` that fails out
of it, and `failed` is `true` only in the last case. Several managers can be
listed, `with a as x, b { ... }`; they enter left to right and exit in reverse.
`as name` is optional.

A manager is any value whose class implements the prelude trait `Resource`:

```rust
class Transaction: Resource {
    name: str

    fun enter(self) {
        print("begin " + self.name)
    }

    fun exit(self, failed: bool) {
        print(("rollback " if failed else "commit ") + self.name)
    }
}

fun main() {
    with Transaction("t1") as tx {
        print("working in " + tx.name)
    }
}
```

`enter` has an empty default. `std.sync`'s `Mutex` and `Semaphore` hold the
lock or a permit for the block (`with m { ... }`), and `std.fs`'s `File` and
`std.net`'s sockets close when the block ends. The calls are placed in the
function at compile time; nothing runs when no exit is taken. Like `defer`,
`with` does not run its exit on `panic`.

## try, except, finally

Errors are `Result` values, and `try` handles them where they happen. Inside a
`try` block, a `?` that fails (on an `Err`, or on `None`) and a `raise error`
jump to the first `except` clause that matches the error, instead of returning
from the function. Each clause is a pattern with an optional guard, like a
`case` arm; `except "io" as e` catches an `Error` whose kind is `"io"`, and
`except e` catches the rest. An error no clause matches leaves the function as
`?` would. Every `?` and `raise` in one `try` must have the same error type
(`None` counts as an `Error` with kind `"none"`).

`finally { ... }` runs after the `try` and its handler, and before any
`return`, `break`, or `continue` that leaves them. It runs once on every
path. As in Python, a `break` or `continue` that leaves the `finally` (not
one that only ends a loop inside it) cancels a pending `return`. Outside a `try`, `raise e` is `return Err(e)`.

```rust
fun parse_port(text: str) -> Result[int, Error] {
    let n = text.parse_int().ok_or(error_kind("parse", "not a number: ${text}"))?
    if n < 1 or n > 65535 {
        raise error_kind("range", "port out of range: ${n}")
    }
    return Ok(n)
}

fun describe(text: str) -> str {
    var out = ""
    try {
        out = "port ${parse_port(text)?}"
    } except "parse" as e {
        out = "bad input: " + e.message
    } except e {
        out = "rejected: " + e.message
    } finally {
        out += "."
    }
    return out
}
```

All of this is control flow inside one function: there is no unwinding, and
the success path costs the same branch a plain `?` does.

## Classes

A class has fields and methods. Fields may have default values. Methods take
`self` explicitly; a function without `self` is static (Python's `@staticmethod` above
it is accepted and changes nothing).

```rust
class Counter {
    count: int = 0
    step: int = 1

    fun origin() -> Counter = Counter()

    fun bump(self) {
        self.count += self.step
    }
}

fun main() {
    let c = Counter(step: 5)
    c.bump()
    print(c.count) // 5
    print(Counter.origin().count)
}
```

Construct with positional arguments in field order, with named arguments, or
both. Omitted fields take their defaults. `..base` copies the remaining
fields from another value:

<!-- check: skip -->

```rust
let p = Point(1.0, 2.0)
let q = Point(x: 1.0)
let r = Point(..p, y: 9.0)
```

A method `fun init(self)` with no other parameters runs right after every
construction, once the fields are set, so it can check them or fill in
derived ones. Constants live in the class body as `NAME = value` (or
`let NAME: T = value`) and are read as `Class.NAME`, or as a bare `NAME`
inside the class's methods. `NAME: T = value` without `let` is a field with
a default, not a constant, so reading it as `Class.NAME` is an error. `Self(...)` builds the class and `Self.f()`
calls its static methods.

```rust
class Circle {
    MAX_R = 100.0

    r: float
    area: float = 0.0

    fun init(self) {
        if self.r > MAX_R {
            self.r = MAX_R
        }
        self.area = 3.14159 * self.r * self.r
    }

    fun unit() -> Self = Self(1.0)
}

fun main() {
    print(Circle(2.0).area)
    print(Circle(500.0).r, Circle.MAX_R)
    print(Circle.unit().r)
}
```

A property looks like a field to callers but runs methods: `get name(self)`
reads it and `set name(self, v: T)` writes it, so a field can become a
property without changing any `obj.name` or `obj.name = v` site. Python's
`@property` and `@name.setter` spellings work too.

```rust
class Temp {
    _c: float = 0.0

    get celsius(self) -> float = self._c

    set celsius(self, v: float) {
        self._c = if v < -273.15 { -273.15 } else { v }
    }

    @property
    fun fahrenheit(self) -> float = self._c * 9.0 / 5.0 + 32.0
}

fun main() {
    let t = Temp()
    t.celsius = 100.0
    print(t.celsius, t.fahrenheit) // 100.0 212.0
}
```

Methods are values. `obj.method` without a call is a function bound to
`obj`, and `Type.method` takes the object as its first argument (a static
method keeps its own parameters). A field that holds a function is called
with method syntax, `obj.field(args)`, when the class has no method of that
name.

```rust
class Button {
    label: str
    on_click: fun(str) -> str

    fun press(self) -> str = self.on_click(self.label)
}

class P {
    x: int

    fun get(self) -> int = self.x
}

fun main() {
    print(Button("ok", s => "clicked ${s}").press())
    let ps = [P(1), P(2)]
    print(ps.map(P.get)) // [1, 2]
    let f = ps[0].get
    print(f()) // 1
}
```

`x.copy()` returns a shallow copy of a class value: a new object whose
fields are the same values. `Type(..x, field: v)` copies with some fields
changed, like `dataclasses.replace`. Both build through the constructor, so
`init` runs for the new object too.

```rust
class Item {
    name: str
    tags: list[str] = []
}

fun main() {
    let a = Item("a")
    let b = a.copy()
    b.name = "b"
    let c = Item(..a, name: "c")
    print(a.name, b.name, c.name, a.tags is b.tags)
}
```

A class body can declare classes and enums of its own. Outside the class they
are `Outer.Inner`, in types and expressions alike, also through an import of
`Outer`; inside it, and inside its other nested types, the bare name works.
They are separate types: an `Inner` holds no reference to an `Outer`.

```rust
class Tree {
    root: Tree.Node

    class Node {
        value: int
        kind: Kind = Kind.Leaf

        fun leaf(v: int) -> Node = Node(v)
    }

    enum Kind {
        Leaf,
        Branch,
    }

    fun first(self) -> Node = self.root
}

fun main() {
    let t = Tree(Tree.Node(1, Tree.Kind.Branch))
    let n: Tree.Node = Tree.Node.leaf(2)
    print(t.first().kind, n.value, n.kind) // Branch 2 Leaf
}
```

A class value is a reference: assigning it shares the object. Classes print
and compare by value automatically when their fields allow it. A class
that can hold itself (a tree node with a `parent: Option[Node]`) prints
`Node { ... }` where it meets an object it is already printing, its
automatic hash leaves out such fields, and its automatic `==` is true at
once for the same object, so back references do not recurse forever.

```rust
class Node {
    name: str
    parent: Option[Node] = None
    children: list[Node] = []
}

fun main() {
    let root = Node("root")
    let kid = Node("kid", Some(root))
    root.children.push(kid)
    print(root)
    print(root == root, root is kid, kid.parent.unwrap() is root)
}
```

### Inheritance

A class extends one base class by naming it first after the colon; traits
follow it. The subclass has the base class's fields first, then its own, and
every base method it does not redefine. A method with the same name
overrides the base one, and `super().name(...)` calls the base version.

```rust
class Animal {
    name: str

    fun speak(self) -> str = "..."
    fun describe(self) -> str = "${self.name} says ${self.speak()}"
}

class Dog: Animal {
    breed: str

    fun speak(self) -> str = "woof"
    fun describe(self) -> str = super().describe() + " (${self.breed})"
}

fun main() {
    let d = Dog("rex", "lab") // base fields first: name, then breed
    print(d.describe()) // rex says woof (lab)
}
```

A subclass value goes wherever the base class is expected, and a call
through the base type runs the override, as in Python. A list of classes with
a common base is a list of that base.

```rust
class Animal {
    name: str
    fun speak(self) -> str = "..."
}

class Dog: Animal {
    fun speak(self) -> str = "woof"
}

class Cat: Animal {
    fun speak(self) -> str = "meow"
}

fun main() {
    let pets = [Dog("rex"), Cat("tom")] // list[Animal]
    for p in pets {
        print("${p.name}: ${p.speak()}")
    }
    let a: Animal = Dog("fido")
    print(isinstance(a, Dog), isinstance(a, Cat)) // true false
    match a {
        case Dog(name) { print("a dog called ${name}") }
        case _ { print("another animal") }
    }
    if let Some(d) = cast[Dog](a) {
        print(d.speak())
    }
}
```

`isinstance(x, C)` is true for `C` and its subclasses, `cast[C](x)` returns
`Some` for them, and a class pattern `case C(...)` matches them. A match over
a class that has subclasses needs a `case _`, like a match over a trait
object.

Only methods that some subclass overrides are looked up at run time, with a
check of the object's class; every other call stays a direct call. Fields
cannot be redeclared in a subclass, and an override keeps the base method's
parameter types (its return type may be a subclass of the base's).

There is no `__init__` to chain: `Dog("rex", "lab")` sets every field, the
base class's included. Give a field a default to make it optional.

A method declared without a body is abstract. A class with an abstract
method, declared or inherited, cannot be built; a subclass that implements
every one of them can.

```rust
class Shape {
    name: str

    fun area(self) -> float
    fun describe(self) -> str = "${self.name}: ${self.area()}"
}

class Square: Shape {
    side: float
    fun area(self) -> float = self.side * self.side
}

fun main() {
    let shapes: list[Shape] = [Square("a", 2.0), Square("b", 3.0)]
    for s in shapes {
        print(s.describe())
    }
}
```

`impl Name { ... }` adds methods to any type, including built-in ones:

```rust
impl int {
    fun doubled(self) -> int = self * 2
}
```

## Enums and match

```rust
enum Shape {
    Circle(r: float),
    Rect(w: float, h: float),
    Dot,
}

fun area(s: Shape) -> float {
    match s {
        case Circle(r) {
            return 3.14159 * r * r
        }
        case Rect(w, h) {
            return w * h
        }
        case Dot {
            return 0.0
        }
    }
}
```

Variants are constructed with their enum name: `Shape.Circle(2.0)`. A
variant with named fields also takes them by name, in any order:
`Shape.Rect(h: 3.0, w: 2.0)`. Patterns
may name the variant with or without the enum. `match` must cover every case,
and a capitalized name in a pattern must be a variant, so a typo is an error
instead of a silent catch-all.

A `match` on numbers whose arms are literals dispatches through a jump table
or a tree of comparisons, and one on strings with eight or more literal arms
and no guards finds its arm with one hash lookup. A generated table with
thousands of arms stays fast to compile and to run.

Methods can follow the variants in the enum body:

```rust
enum Color {
    Red,
    Green,

    fun hex(self) -> str {
        match self {
            case Red {
                return "#f00"
            }
            case Green {
                return "#0f0"
            }
        }
    }
}

fun main() {
    print(Color.Red.hex())
}
```

Patterns: literals, ranges (`1..=9`), `_`, bindings, variants with payloads,
tuples (`case (0, y) { ... }`), class fields (`case Point { x, y } { ... }`,
or Python's keyword form `case Point(x: 0, y: y) { ... }`), and guards (`case n if n > 0 { ... }`). Patterns nest to any depth, and the
exhaustiveness check looks inside them:

```rust
fun describe(r: Option[Result[int, str]]) -> str {
    match r {
        case Some(Ok(0)) { return "zero" }
        case Some(Ok(n)) { return "ok ${n}" }
        case Some(Err(e)) { return "error ${e}" }
        case None { return "nothing" }
    }
}
```

`a | b` matches when either side does, at the top of an arm or nested
inside another pattern. Every alternative must bind the same names with the
same types. List patterns match by length and position: `[]`, `[a, b]`,
`[first, *rest]`, and `[*init, last]`. `*rest` binds a new list of the
elements in between; `*_` skips them without copying.

```rust
fun classify(n: int) -> str {
    match n {
        case 1 | 2 | 3 { return "small" }
        case _ { return "big" }
    }
}

fun command(words: list[str]) -> str {
    match words {
        case ["go", dir] { return "going ${dir}" }
        case [] { return "nothing to do" }
        case [verb, *rest] { return "${verb} with ${rest.len()} more" }
    }
}
```

The exhaustiveness check treats a list as "length 0, 1, ..., or more", so
the last `match` above needs no `case _`. An arm that no value can reach
(because earlier arms already cover it) is an error.

A `match` can also produce a value when every case block ends in one.

## Collections

```rust
let xs = [1, 2, 3]
let ages = {"ann": 31, "bob": 27}
let tags = {"a", "b"}
let empty_dict: dict[str, int] = {}
let empty_set: set[str] = set()
```

`xs[-1]` is the last item (any negative index counts from the end, so
`xs[-k]` and `xs[i][-1] = v` work too) and `xs[1:3]` (or `xs[1..3]`) a
slice, with either bound left out as in Python (`xs[:2]`, `xs[2:]`,
`xs[-2:]`). Stepped slices work on lists and strings: `xs[::2]` takes every
other item and `xs[::-1]` or `s[::-1]` reverses, with `xs[a:b:k]` and any part
left out. `xs[a:b] = ys` replaces a range with `ys`, whose length may differ,
so `xs[1:3] = []` deletes two items. `del xs[i]` removes one item, `del
xs[a:b]` a range, and `del d[k]` a dict entry (panicking on a missing key, as
`d[k]` does). `xs + ys` joins two lists
and `[0] * n` repeats one. `d[k]` reads a dict (and panics on a missing key;
`d.get(k)` returns an `Option`), and `d[k] = v` and `d[k] += 1` write it.
`for k in d` visits a dict's keys, as in Python; `for k, v in d.items()`
visits its pairs and `d.values()` its values. `for x in s` visits a set's
items. All of these follow insertion order, which removals do not disturb.
Unpacking a dict directly (`for k, v in d`) is a compile error that points at
`.items()`.

Comprehensions build a collection from a loop:

```rust
let squares = [x * x for x in range(10) if x % 2 == 0]
let lengths = {w: len(w) for w in ["hi", "there"]}
let firsts = {w[0..1] for w in ["ant", "bee", "ape"]}
let pairs = [(i, j) for i in range(3) for j in range(i) if i + j > 1]
```

Any number of `for` and `if` clauses can follow, in Python's order: each `for`
is a loop nested inside the one before it, and each `if` skips the rest for
that item.

A generator expression is the same form in parentheses, or as the only
argument of a call: `sum(x * x for x in xs)`. Passed to `sum`, `any` or `all`,
or looped over with `for`, it runs as a single loop with no list built in
between, and `any` and `all` stop at the first answer. Anywhere else it builds
a list, so `", ".join(str(n) for n in ns)` and `max(len(w) for w in ws)` work
as in Python. `sum` of an empty generator is `0` (or `0.0`).

```rust
let xs = [3, 1, 4, 1, 5]
print(sum(x * x for x in xs if x > 1))
print(any(x > 4 for x in xs))
for big in (x * 10 for x in xs if x > 2) {
    print(big)
}
```

Python's builtins work on these types: `len`, `sum`, `min`, `max`, `sorted`,
`reversed`, `enumerate`, `zip`, `range`, `abs`, `round`, `any`, `all`, `map`,
`filter`, `list`, `dict`, `set`, `divmod`, `pow`, `ord`, `chr`, `bool`,
`hash`, `repr`, `input`, and `print`, which takes any number of arguments,
with the usual extras such as `key:`, `reverse:`, `start`, and `round(x, n)`.
Each is an ordinary method or prelude call underneath (`len(x)` is
`x.len()`), so a file can still define its own function by one of these
names. A builtin passed as a value is the function it names:
`list(map(int, "3 1 2".split()))`, `sorted(words, key: len)`, and
`max(words, key: str.lower)` (a method of a built-in type, called on each
item). `sorted`, `min`, `max`, `sum`, `reversed`, `enumerate`, `zip` and
`list` also take a set, a dict (its keys), a string (its characters), or any
iterator, and `enumerate` yields `(index, item)` tuples for each of them.
The [std.core page](stdlib/core.md#builtin-functions) lists every form.

Lists carry `push`, `pop`, `insert(i, x)`, `remove_at(i)`, `clear`, `copy`,
`len`, `map`, `filter`, `fold`, `each`, `any`, `all`, `find`, `position`,
`count`, `first`, `last`, `slice`, `take`, `skip`, `reversed`, `extend`,
`concat`, `sorted_by`, `sort_by_key`, `sorted_by_key`, `min_by`, `max_by`,
`min_by_key`, `max_by_key`, `chunks(n)`, `windows(n)`, `flat_map`,
`enumerate`, `zip`, plus `contains`, `index_of`, `dedup`, and `remove(x)`
(elements with `Eq`), `unique` (elements with `Eq + Hash`), `sorted`, `sort`,
`sort_desc` (the same as `sort(reverse: true)`), `min`, `max`, and
`binary_search` (elements with `Ord`), `sum`, and `join` on
`list[str]`. Dicts carry `get` (an `Option`), `get_or`, `set`, `has`,
`remove`, `pop` (an `Option`), `get_or_insert` (also `setdefault`), `update`,
`keys`, `values`, `items`, and `len`. None of these need an import.
Python's argument forms work too: `xs.pop(i)`, `xs.index(x)`, `xs.count(x)`,
`d.get(k, default)`, `d.pop(k, default)`, `s.split()`, `s.strip(chars)`, and
`template.format(a, b)`; see [std.string](stdlib/string.md#python-names-and-signatures)
and [std.collections](stdlib/collections.md#python-names-and-signatures).

```rust
class Person {
    name: str
    age: int
}

fun main() {
    let people = [Person(name: "b", age: 30), Person(name: "a", age: 25)]
    people.sort_by_key((p: Person) -> int => p.age)
    print(people[0].name) // a
    print([1, 2, 3, 4, 5].chunks(2)) // [[1, 2], [3, 4], [5]]
    print([1, 2, 3].windows(2)) // [[1, 2], [2, 3]]
    print([3, 1, 3, 2].unique(), [1, 1, 2, 1].dedup()) // [3, 1, 2] [1, 2, 1]
    print([1, 3, 5].binary_search(5)) // Some(2)
    let d = {"a": 1}
    print(d.pop("a"), d.get_or_insert("b", 2)) // Some(1) 2
}
```

## Option and Result

`Option[T]` is `Some(value)` or `None`. `Result[T, E]` is `Ok(value)` or
`Err(error)`. Both have methods with no import: `is_some`/`is_none`,
`is_ok`/`is_err`, `unwrap`, `expect(msg)`, `unwrap_or`, `unwrap_or_else`,
`map`, `and_then`, `or_else`, `ok_or` (Option), `map_err`, `ok`, `err`
(Result). `unwrap` and `expect` panic on the empty case.
`Some`, `Ok` and `Err` are also functions: `[1, 2].map(Some)` is
`[Some(1), Some(2)]`.

```rust
fun port(text: str) -> Result[int, Error] {
    let n = text.parse_int().ok_or(error("not a number"))?
    return Ok(n)
}
```

A call that can fail but has nothing to return succeeds with `Ok(())`. `()`
is the one value of the type `Unit`, the type of a function with no return
value; it plays the part of Python's `None` return. `()` prints as `()` and
always equals itself.

```rust
fun save(path: str, text: str) -> Result[Unit, Error] {
    if text == "" {
        return Err(error("nothing to save"))
    }
    return Ok(())
}

fun main() {
    print(save("notes.txt", "")) // Err(nothing to save)
}
```

## Traits

A trait declares methods; a method can have a default body. A class lists
the traits it implements after `:`.

```rust
trait Shape {
    fun area(self) -> float

    fun describe(self) -> str = "shape with area ${self.area()}"
}

class Circle: Shape {
    r: float

    fun area(self) -> float = 3.14159 * self.r * self.r
}
```

An implementation must provide every method without a default, may not add
methods the trait does not declare, and must match each signature. To
implement a trait for a type declared elsewhere, write
`impl Trait for Type { ... }`.

A type can keep a method of its own and a trait method with the same name,
each in its own `impl`. A call on the value itself runs the type's own
method; a call through the trait (a trait-typed value or a `[T: Trait]`
bound) runs the trait's, and so does a call on `self` in a default method of
that trait. Three cases are errors instead: a class that is subclassed or
subclasses another, a method of a built-in trait the compiler calls itself
(`ToString`, `Eq`, `Ord`, `Hash`, `Iterator`, `Resource`), and a pair where
one of the two has no `self`.

```rust
trait Writer {
    fun write(self, data: str) -> Result[int, Error]
}

class Log {
    lines: list[str]
}

impl Log {
    fun write(self, s: str) -> Log {
        self.lines.push(s)
        return self
    }
}

impl Writer for Log {
    fun write(self, data: str) -> Result[int, Error] {
        self.write(data)
        return Ok(len(data))
    }
}

fun main() {
    let log = Log([])
    log.write("a").write("b")
    let w: Writer = log
    print(w.write("cd").unwrap(), log.lines) // 2 ["a", "b", "cd"]
}
```

Two unrelated traits can declare a method with the same name, and one type
can implement both. A call through either trait runs that trait's method. A
call on the value itself runs the type's own method when it has one;
otherwise it has to name one of the two, so it is an error unless one trait
extends the other.

A class that replaces a default can still call it with `super()`:

```rust
trait Shape {
    fun area(self) -> float
    fun describe(self) -> str = "area ${self.area()}"
}

class Square: Shape {
    s: float

    fun area(self) -> float = self.s * self.s
    fun describe(self) -> str = "square, " + super().describe()
}

fun main() {
    print(Square(2.0).describe()) // square, area 4.0
}
```

A trait can build on other traits, listed after a colon and joined with
`+`. Its methods and defaults can then use theirs, a class that implements
it implements them too, a bound `[T: Greeter]` also allows `Named`'s
methods and `Named`-bounded calls, and a `dyn Greeter` passes where its first
supertrait `dyn Named` is expected.

```rust
trait Named {
    fun name(self) -> str
}

trait Greeter: Named {
    fun greet(self) -> str = "hi ${self.name()}"
}

class Person: Greeter {
    n: str

    fun name(self) -> str = self.n
}

fun show(x: Named) -> str = "named ${x.name()}"

fun welcome[T: Greeter](x: T) -> str = x.greet() + ", " + x.name()

fun main() {
    let g: Greeter = Person("ann")
    print(g.greet()) // hi ann
    print(show(g)) // named ann
    print(welcome(Person("bob")))
}
```

`trait Shape: ToString` makes every shape printable, so a `dyn Shape` prints
through its class.

A trait can extend a generic trait at one type only: `trait Child:
Parent[int]` works, `Parent[bool] + Parent[int]` is an error, and so is a
class that implements `Parent[str]` and `Child`. A method a trait redeclares
from a supertrait keeps the supertrait's signature. The conversion to a
supertrait follows the first one listed, and its first, and so on, with the
same type arguments: a `dyn Child` passes as a `dyn Parent[int]`.

A trait used as a type holds a value of any class implementing it, and its
methods are dispatched at run time. `dyn Shape` is the same type, spelled out:

```rust
trait Shape {
    fun area(self) -> float
}

class Circle: Shape {
    r: float

    fun area(self) -> float = 3.14159 * self.r * self.r
}

class Rect: Shape {
    w: float
    h: float

    fun area(self) -> float = self.w * self.h
}

fun total(shapes: list[Shape]) -> float {
    return sum([s.area() for s in shapes])
}

fun main() {
    print(total([Circle(1.0), Rect(2.0, 3.0)]))
}
```

A value converts to the trait type wherever the expected type asks for it:
a `let` with a type, an argument, a `return`, and the parts of a list, a
tuple, a dict literal, or `Some`/`Ok`/`Err`:

```rust
trait Shape {
    fun area(self) -> float
}

class Sq: Shape {
    s: float

    fun area(self) -> float = self.s * self.s
}

fun main() {
    let o: Option[Shape] = Some(Sq(3.0))
    let byname: dict[str, Shape] = {"a": Sq(2.0)}
    print(o.unwrap().area(), byname["a"].area())
}
```

A generic trait works as a type too. Its type arguments carry into the
methods, so `Iterator[int]` accepts any iterator of ints:

```rust
class Countdown: Iterator[int] {
    n: int

    fun next(self) -> Option[int] {
        if self.n == 0 {
            return None
        }
        self.n -= 1
        return Some(self.n + 1)
    }
}

fun drain(it: Iterator[int]) -> list[int] {
    let out: list[int] = []
    while let Some(x) = it.next() {
        out.push(x * 10)
    }
    return out
}

fun main() {
    print(drain(Countdown(3)))
}
```

Every iterator, whether a class like `Countdown`, a generator, or a
`dyn Iterator[T]`, has the lazy adapters `map`, `filter`, `take`, `skip`,
`enumerate`, `zip`, `chain`, `take_while` and `flat_map`, and the consumers
`to_list`, `count`, `sum`, `product`, `min`, `max`, `fold`, `any`, `all`,
`find`, `for_each`, `position`, `nth` and `last`, from
[std.iter](stdlib/iter.md). A class that defines one of these itself keeps
its own. They are plain generic functions specialized for each iterator, not
trait methods, so `dyn Iterator[T]` stays a trait object.

```rust
class Countdown: Iterator[int] {
    n: int

    fun next(self) -> Option[int] {
        if self.n == 0 {
            return None
        }
        self.n -= 1
        return Some(self.n + 1)
    }
}

fun main() {
    print(Countdown(5).filter(x => x % 2 == 1).map(x => x * 10).to_list()) // [50, 30, 10]
    print(Countdown(4).sum(), Countdown(3).max()) // 10 Some(3)
}
```

A trait object prints, compares, and hashes through the class behind it.
Two trait objects are equal when they hold the same class and that class
says they are equal; a class without `to_string` prints as `<Name object>`.

To ask which class a trait object holds, match it with a class pattern,
call `isinstance`, or `cast` it. A class pattern lists fields by name
(`Circle { r }`) or by position (`Circle(r)`), and `as name` binds the
value with the class type. A match over a trait object needs a `case _`.

```rust
trait Shape {
    fun area(self) -> float
}

class Circle: Shape {
    r: float

    fun area(self) -> float = 3.0 * self.r * self.r
}

class Rect: Shape {
    w: float
    h: float

    fun area(self) -> float = self.w * self.h
}

fun describe(s: Shape) -> str {
    match s {
        case Circle(r) { return "circle of radius ${r}" }
        case Rect() as rect { return "rect ${rect.w} wide" }
        case _ { return "another shape" }
    }
}

fun main() {
    let shapes: list[Shape] = [Circle(1.0), Rect(2.0, 3.0)]
    print(shapes)
    for s in shapes {
        print(describe(s), isinstance(s, Circle))
        let r: Option[Rect] = cast[Rect](s)
        print(r.is_some())
    }
}
```

## Generics

Type parameters go in square brackets, with bounds after `:`:

```rust
fun largest[T: Ord](xs: list[T]) -> Option[T] = xs.max()

class Box[T] {
    value: T

    fun map[U](self, f: fun(T) -> U) -> Box[U] = Box(f(self.value))
}
```

Type arguments are inferred at call sites; write them when needed, as in
`decode[User](text)`. Generic code is compiled once per concrete type.
A bound gives the operators that go with it: two values of a `T: Ord`
compare with `<`, `<=`, `>` and `>=` (and in a chain, `lo <= x < hi`), and
`T: Eq` values with `==`.

```rust
fun clamp[T: Ord](x: T, lo: T, hi: T) -> T {
    if x < lo {
        return lo
    }
    return hi if x > hi else x
}
```

## Concurrency

`spawn { ... }` starts a goroutine. Goroutines run in parallel across all
cores on an M:N scheduler and communicate through channels from `std.sync`.

```rust
from std.sync import channel

fun main() {
    let ch: Channel[int] = channel()
    spawn {
        for i in 1..=5 {
            ch.send(i)
        }
    }
    var sum = 0
    for _ in 0..5 {
        sum += ch.recv()
    }
    print(sum) // 15
}
```

`spawn work(i)` runs one call in a goroutine, as in Go. Variables it reads are
captured when the goroutine starts, so a loop can hand each goroutine its own
`i`:

```rust
from std.sync import WaitGroup

fun work(i: int, wg: WaitGroup) {
    print("job ${i}")
    wg.done()
}

fun main() {
    let wg = WaitGroup.new()
    for i in range(3) {
        wg.add(1)
        spawn work(i, wg)
    }
    wg.wait()
}
```

A `Channel[T]` carries values of any type: classes, strings, tuples. A send on
a full channel and a receive on an empty one block only the goroutine.
`spawn` used as a value returns a handle, a prelude `Task[T]`:
`let t = spawn f(x)` or `let t = spawn { ... return v }`. `t.join()` waits
and returns what the goroutine returned. A panic in a task ends only its
goroutine and is raised again by `join()`; `try_join()` returns it as an
`Err(Panic)` instead.

```rust
fun square(x: int) -> int = x * x

fun main() {
    let t = spawn square(7)
    print(t.join()) // 49
}
```

`ch.close()` ends a channel, and `for v in ch` receives until it is closed
and drained. When `main` returns, the program exits. `std.sync` also
provides `Select` (waiting on several channels, timers, and contexts at
once), a worker `Pool`, locks with scoped `with_lock`, wait groups,
cancellation contexts, and `sleep_millis`.

## Modules and imports

<!-- check: skip -->

```rust
import std.fs
from std.json import parse, stringify
from "./models" import User, Order as PurchaseOrder
import "github.com/martian56/raven-http" as http
```

- `import std.fs` makes the module's functions reachable as `fs.read(...)`,
  and its classes, enums, and constants as `csv.Writer(...)`,
  `json.JsonValue.Int(1)`, and `csv.QUOTE_ALL`.
- `from M import a, b as c` binds names directly; `as` renames one. A long
  list goes in parentheses, one name per line with a trailing comma, as in
  Python; `raven fmt` wraps an import that is too long into that form.
- A quoted path is a local file (`"./models"`) or a package
  (`"github.com/user/repo"`, resolved through rvpm; see the
  [rvpm guide](rvpm.md)).
- `from "./models" import User` needs `User` to be declared in `models`
  itself. A name the module does not declare is an error at the import,
  including one it only imports from somewhere else (import it from the
  module that declares it) and a built-in name such as `Error`, which is
  always in scope anyway.
- The core prelude (traits, `Option`/`Result`/`list`/`str` methods, `dict` and
  `set`) is always available.

A top-level name, field, or method that starts with one `_` is private to
the module that declares it: importing it, reaching it from another module,
or giving a private field a value in a constructor call from another module
is an error. Every other name is public. `pub` is accepted but has no effect,
and the compiler warns about it.

## FFI and C types

`extern "C" { ... }` declares foreign function signatures. Call them like
ordinary functions. Arguments and returns use C types.

```rust
extern "C" {
    fun abs(x: CInt) -> CInt
    fun strlen(s: CStr) -> CSize
}

fun main() {
    print(abs(-7)) // 7
    print(strlen(c"hello")) // 5
}
```

C types map to C as follows:

| Raven   | C              | Width |
|---------|----------------|-------|
| `CInt`  | `int`          | 32-bit |
| `CLong` | `long`         | 64-bit on Linux (LP64), 32-bit on Windows (LLP64) |
| `CSize` | `size_t`       | pointer width (64-bit) |
| `CStr`  | `const char *` | pointer width |
| `CFloat` | `float`       | 32-bit |
| `CDouble` | `double`     | 64-bit |
| `CPtr[T]` | `T *`        | pointer width |
| `CFnPtr` | function pointer | pointer width |

A native `int` is accepted where an integer C type is expected, and a
`c"..."` literal where a `CStr` is expected. A native `float` is accepted
where a `CFloat` or `CDouble` is expected; for `CFloat` the value is
narrowed to f32 at the call and a `CFloat` return is widened back to a
`float`. The integer and float C return types satisfy `ToString`, so a
`CInt` or `CDouble` result prints and interpolates directly. A C integer
mixed with a native `int` in arithmetic or a comparison widens to `int`
(`strlen(c"hi") + 1` is an `int`), and a C float mixed with a `float` widens
to `float`. `as int` and `as float` convert one explicitly.

```rust
extern "C" {
    fun sqrtf(x: CFloat) -> CFloat
}

fun main() {
    print(sqrtf(16.0)) // 4.0
}
```

### Strings across the boundary

To pass a runtime `str` to C, convert it with
[`std.ffi`](stdlib/ffi.md)'s `to_cstr`; a native `str` is
not itself a valid `const char *`. `from_cstr` reads a `CStr` back into a
`str`. `to_cstr` copies into a buffer outside the GC and does not free
it, so it leaks one buffer per call; hoist the conversion out of a hot
loop.

```rust
from std.ffi import to_cstr, from_cstr

extern "C" {
    fun strlen(s: CStr) -> CSize
}

fun main() {
    print(strlen(to_cstr("hello"))) // 5
    print(from_cstr(to_cstr("roundtrip"))) // roundtrip
}
```

### Raw pointers

`CPtr[T]` is a usable raw pointer. `std.ffi` reads and writes C memory
through it: `alloc[T](count)` reserves a buffer, `free[T](p)` releases it,
`load[T](p)` and `store[T](p, v)` read and write the element at `p`,
`offset[T](p, i)` advances by `i` elements (scaled by `sizeof(T)`),
`null_ptr[T]()` is the null pointer, and `is_null[T](p)` tests it.

```rust
from std.ffi import alloc, free, load, store, offset, is_null, null_ptr

fun main() {
    let buf = alloc[CInt](4)
    store[CInt](buf, 10)
    store[CInt](offset[CInt](buf, 1), 20)
    print(load[CInt](buf)) // 10
    print(load[CInt](offset[CInt](buf, 1))) // 20
    print(is_null[CInt](null_ptr[CInt]())) // true
    free[CInt](buf)
}
```

This memory lives outside the garbage collector. It is never traced or
reclaimed automatically, so the caller owns it and must `free` it. There
are no bounds, null, or use-after-free checks: an out-of-range `offset`
or a `load` through a freed pointer is undefined behavior, exactly as in
C. `T` must be a C scalar (`CInt`, `CLong`, `CSize`, `CFloat`, `CDouble`,
`CStr`) or a native `int`/`float`.

### Callbacks

`CFnPtr` is an untyped C function pointer. A C function that takes a
callback can call back into Raven through one. Pass a non-capturing
top-level function by naming it bare; its parameters and return must all
be C-FFI types so the C ABI is well defined.

A capturing closure can also be used as a callback when the C function
carries a userdata pointer (the common C idiom). Pass the closure both
where the `CFnPtr` is expected and where the userdata `CPtr` is expected:
the compiler emits a trampoline for the function-pointer slot and hands the
closure object as the userdata, and C threads it back to the trampoline,
which invokes the closure with its captured values. The garbage collector
traces the suspended Raven stack through the call, so a closure that
allocates mid-callback is safe.

```rust
from std.ffi import alloc, free, load, store, offset

extern "C" {
    fun raven_ffi_qsort_i32(p: CPtr[CInt], n: CSize, cmp: CFnPtr)
}

fun compare(a: CPtr[CInt], b: CPtr[CInt]) -> CInt {
    return load[CInt](a) - load[CInt](b)
}

fun main() {
    let buf = alloc[CInt](3)
    store[CInt](buf, 30)
    store[CInt](offset[CInt](buf, 1), 10)
    store[CInt](offset[CInt](buf, 2), 20)
    raven_ffi_qsort_i32(buf, 3, compare)
    print(load[CInt](buf)) // 10
    free[CInt](buf)
}
```

`CFnPtr` is untyped: the type checker does not verify the function's
signature against what the C side expects. Matching it is your
responsibility, as in C.

### Structs by value

A C struct can cross the boundary by value. Mark the matching Raven class
`@repr(C)` to give it C memory layout. Its fields may be any C scalars,
integer-class (`CInt`, `CLong`, `CSize`, `CStr`, `CPtr[T]`, `CFnPtr`) or
floating-point (`CFloat`, `CDouble`), and a field may itself be a `@repr(C)`
struct. The back end classifies the struct for the platform C ABI, so a
struct larger than one register, or one with float fields, is passed
correctly (in registers, on the stack, or by reference as the ABI requires)
rather than rejected. You can still pass a `CPtr[...]` to a struct when you
need to share or mutate it by address.

```rust
@repr(C)
class Point {
    x: CInt
    y: CInt
}

extern "C" {
    fun raven_ffi_point_sum(p: Point) -> CInt
    fun raven_ffi_translate(p: Point, dx: CInt, dy: CInt) -> Point
}

fun main() {
    let p = Point(x: 3, y: 4)
    print(raven_ffi_point_sum(p)) // 7
    let q = raven_ffi_translate(p, 1, 2) // {4, 6}
    print(q.x) // 4
    print(q.y) // 6
}
```

The fields stay readable on the Raven side (`q.x`); only the call
boundary marshals the struct by value.

## Metaprogramming

Raven has three metaprogramming tools: `@derive` to synthesize trait
impls, declarative macros to rewrite call sites, and reflection to read
type information.

### @derive

A class or enum whose fields allow it already gets `==`, hashing, and
printing without any code. `@derive(...)` sits on its own line before a
`class` or `enum` and synthesizes the rest from the type definition: `Ord`
(ordering), `Debug`, `ToJson`, and `FromJson`. `Eq`, `Hash`, and `ToString`
are accepted too, to make the impl explicit. A field or payload type must
itself implement the trait being derived.

```rust
@derive(Ord, Debug)
class Point {
    x: int
    y: int
}

fun main() {
    let p = Point(x: 1, y: 2)
    let q = Point(x: 1, y: 2)
    print(p == q) // true
    print(p) // Point { x: 1, y: 2 }
    print(Point(0, 9) < p) // true: fields compare in order

    // Equality and hashing let the class key a dict or join a set.
    let m = {p: 100}
    print(q in m) // true
    let s = {p}
    print(s.contains(q)) // true
}
```

`@derive(ToJson, FromJson)` adds JSON serialization built on `std.json`.
`to_json` produces a `JsonValue`, and `from_json` is an associated
function that decodes one back, returning a `Result`. Combine `to_json`
with `stringify`, and `parse` with `from_json`, for a round trip.

```rust
from std.json import JsonValue, stringify, parse

@derive(ToJson, FromJson, Eq)
class User {
    id: int
    name: str
}

fun main() {
    let u = User(id: 7, name: "ada")
    let text = stringify(u.to_json())
    print(text) // {"id":7,"name":"ada"}
    match parse(text) {
        case Ok(v) {
            match User.from_json(v) {
                case Ok(u2) { print(u.equals(u2)) } // true
                case Err(e) { print("decode error") }
            }
        }
        case Err(e) { print("parse error") }
    }
}
```

Object keys keep their insertion order. Every enum variant shape can be
derived: unit, positional, and named-field variants (a named-field variant is
treated like a positional one). `Ord` derives a `compare` that orders field
by field (class) or by variant then payload (enum).

### Declarative macros

A `macro` definition lists one or more rules, each a token matcher and a
template, and a `name!(...)` call is rewritten by matching the argument
tokens against the first matching rule and splicing the captures into the
template. Macros expand before parsing, in expression position.

A matcher binds metavariables: `$x:expr` captures a balanced expression
and `$x:ident` captures one identifier. The template splices `$x` back in.
Wrap each splice in parentheses where precedence matters.

```rust
macro twice { ($x:expr) => { ($x) + ($x) } }

fun main() {
    let n = 3
    print(twice!(n + 1)) // 8
}
```

A repetition group `$(...)*` (zero or more) or `$(...)+` (one or more)
matches a sub-pattern several times, with an optional separator between
the closing `)` and the marker. In the template it expands once per
capture.

```rust
macro sum_all { ($($x:expr), *) => { (0 $(+ ($x)) *) } }

fun main() {
    print(sum_all!(1, 2, 3)) // 6
    print(sum_all!()) // 0
    print(sum_all!(10)) // 10
}
```

A name a template introduces at a `let`, `var`, or `for` binding is
renamed to a fresh name, so a template temporary cannot collide with or
capture a caller's variable of the same spelling.

Another file uses a macro by importing it from the module that defines it,
like a function. Only a selective import of a local file works
(`from "./path" import name`); a macro cannot be reached through a module
alias. A name the template calls, such as a helper function, a class, or
another macro of the same module, still refers to the defining module, so
the importer does not need to import it, and the helper may be private.

<!-- check: skip -->

```rust
// checks.rv
fun _fail(msg: str) {
    panic(msg)
}

macro ensure { ($c:expr, $msg:expr) => { if not ($c) { _fail($msg) } } }

// main.rv
from "./checks" import ensure

fun main() {
    ensure!(1 + 1 == 2, "math is broken")
}
```

A name in the template that the defining module only imports, such as
`math` after `import std.math`, needs the same import in the calling file,
and so does a name inside a `"${...}"` fragment of the template, which is
read in the calling file.

### Reflection

Compile-time reflection reads type information resolved while the program
compiles. `type_name[T]()` returns the rendered name of a type,
`field_names[T]()` returns a class's field names in declaration order, and
`field_types[T]()` returns the matching field type names by position. Inside
a generic function each resolves to the concrete type bound to `T` at that
instantiation.

```rust
class Point { x: int, y: int }

fun introspect[T]() {
    print("type ${type_name[T]()}")
    let names = field_names[T]()
    let types = field_types[T]()
    for i in range(len(names)) {
        print("field ${names[i]}: ${types[i]}")
    }
}

fun main() {
    print(type_name[int]()) // int
    introspect[Point]() // type Point, field x: int, field y: int
}
```

For enums, `variant_names[T]()` lists the variant names in declaration order
and `variant_field_types[T]()` gives each variant's payload type names as an
inner list (empty for a unit variant), so the inner length is the variant's
payload arity.

```rust
enum Shape {
    Circle(radius: float)
    Rectangle(w: float, h: float)
    Dot
}

fun main() {
    print(variant_names[Shape]()) // ["Circle", "Rectangle", "Dot"]
    print(variant_field_types[Shape]()) // [["float"], ["float", "float"], []]
}
```

Runtime reflection works over a value whose type is not known statically.
`to_any[T](v)` boxes a value into an `Any`. Over an `Any`,
`type_name_of(a)` reads its runtime type name, `field_names_of(a)` lists
its class fields, `get_field(a, name)` reads one field back as an
`Option[Any]`, and `cast[T](a)` recovers a concrete value as an
`Option[T]` (`None` for the wrong `T`). A field whose declared type is a
type parameter, such as `value: T` in `Box[T]`, is boxed with its
instantiated type, so `cast[int]` recovers it from a `Box[int]`.

```rust
class User { id: int, name: str }

fun describe(a: Any) {
    print("type: ${type_name_of(a)}")
    for f in field_names_of(a) {
        match get_field(a, f) {
            case Some(v) {
                match cast[int](v) {
                    case Some(n) { print("field ${f} = ${n}") }
                    case None {
                        match cast[str](v) {
                            case Some(s) { print("field ${f} = ${s}") }
                            case None { print("field ${f} = ?") }
                        }
                    }
                }
            }
            case None { print("field ${f}: missing") }
        }
    }
}

fun main() {
    let u = User(id: 7, name: "ada")
    describe(to_any[User](u))
    // type: User, field id = 7, field name = ada
}
```
