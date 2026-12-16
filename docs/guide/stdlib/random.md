# std.random

Pseudo-random numbers, after Python's `random`. The module functions
(`random.randint`, `random.choice`, ...) draw from one shared generator; an
`Rng` is a generator of your own with its own seed.

```rust
import std.random

fun main() {
    random.seed(42)
    print(random.randint(1, 6)) // a dice roll, 1 to 6
    let rng = Rng.new(42)
    print(rng.gen_range(1, 7)) // also a dice roll, in [1, 7)
}
```

## Module functions

Python's `random` functions, with the same names and argument order:

| Function | Returns |
|---|---|
| `seed(n)` | seeds the shared generator so the draws that follow repeat |
| `random()` | a float in [0.0, 1.0) |
| `randint(a, b)` | an int in [a, b], both ends included |
| `randrange(start, stop, step = 1)` | a value from `range(start, stop, step)` |
| `uniform(a, b)` | a float between `a` and `b` |
| `choice(xs)` | an element of `xs`; panics on an empty list |
| `choices(xs, weights = [], k = 1)` | `k` elements drawn with replacement, weighted by the float `weights` when given |
| `shuffle(xs)` | shuffles `xs` in place |
| `sample(xs, k)` | `k` distinct elements; panics when `k` is larger than the list |
| `getrandbits(k)` | an int of `k` random bits, 0 to 63 |
| `gauss(mu = 0.0, sigma = 1.0)`, `normalvariate` | a normal draw |
| `lognormvariate(mu, sigma)`, `expovariate(lambd = 1.0)` | log-normal and exponential draws |
| `triangular(low = 0.0, high = 1.0, mode = None)` | a triangular draw, peaking at the midpoint when `mode` is None |

The shared generator is seeded from entropy the first time it is used. It
advances with one atomic step, so goroutines can draw from it at once and
each gets a different value. The same names are methods on `Rng`
(`rng.randint(1, 6)`, `rng.gauss()`), so Python code using
`random.Random(seed)` maps onto `Rng.new(seed)`.

```rust
import std.random

fun main() {
    random.seed(7)
    let first = random.random()
    random.seed(7)
    print(random.random() == first) // true
    let xs = [1, 2, 3, 4, 5]
    random.shuffle(xs)
    print(len(random.sample(xs, 3))) // 3
    print(random.randrange(0, 10, 5) in [0, 5]) // true
}
```

## Importing

```rust
import std.random
```

`import std.random` gives `random.randint(...)` and the other module
functions; `from std.random import Rng, randint` imports names directly. A
bare import also brings `Rng` and its constructors (`Rng.new`,
`Rng.from_entropy`) into scope.

This generator is **not** cryptographically secure. Do not use it for keys,
tokens, or anything where predictability is a risk; use `random_bytes` or
`random_hex` from [std.crypto](crypto.md) instead.

## Reproducibility

The generator is splitmix64: the same seed always yields the same sequence of
draws. That determinism is the point of seeded construction, and it makes
`std.random` a good fit for reproducible tests and simulations.

`Rng.from_entropy()` instead seeds from a runtime source (a high-resolution
timestamp mixed with the process id and a per-process counter), so its stream
is not reproducible across runs. Reach for it when you want a fresh, unpredictable sequence.

```rust
import std.random

fun main() {
    let a = Rng.new(7)
    let b = Rng.new(7)
    print(a.next_int() == b.next_int()) // true: same seed, same draw
}
```

## Constructing

### `Rng.new(seed: int) -> Rng`

A generator seeded with `seed`. Deterministic: two generators built from the
same seed produce identical sequences.

### `Rng.from_entropy() -> Rng`

A generator seeded from a runtime time/pid source. Non-reproducible across
runs.

## Drawing numbers

### `next_int(self) -> int`

The next raw 64-bit draw. Values span the full `int` range and may be negative.

```rust
import std.random

fun main() {
    let rng = Rng.new(1)
    print(rng.next_int()) // some i64 value
    print(rng.next_int()) // the next one in the sequence
}
```

### `gen_range(self, lo: int, hi: int) -> int`

A value in the half-open interval `[lo, hi)`: `lo` is possible, `hi` is not.

```rust
import std.random

fun main() {
    let rng = Rng.new(99)
    print(rng.gen_range(0, 6)) // one of 0, 1, 2, 3, 4, 5
}
```

The result is a non-negative draw reduced modulo `(hi - lo)`. The modulo
introduces a small bias when the range does not evenly divide the draw space,
but for typical small ranges the bias is negligible. If `lo >= hi` the function
returns `lo`.

### `next_float(self) -> float`

A `float` in `[0.0, 1.0)`. It takes the top 53 bits of a draw and scales by
2^-53 (the full f64 mantissa width), so every representable multiple of 2^-53
in the interval is reachable.

```rust
import std.random

fun main() {
    let rng = Rng.new(3)
    print(rng.next_float()) // e.g. 0.234...
}
```

### `gen_range_float(self, lo: float, hi: float) -> float`

A `float` in the half-open interval `[lo, hi)`. Built from `next_float`
scaled into the range.

```rust
import std.random

fun main() {
    let rng = Rng.new(42)
    print(rng.gen_range_float(0.0, 10.0)) // e.g. 7.41...
}
```

### `next_bool(self) -> bool`

`true` or `false` from the low bit of a draw, a fair coin flip.

```rust
import std.random

fun main() {
    let rng = Rng.new(5)
    print(rng.next_bool()) // true or false
}
```

## Working with lists

### `choice[T](self, xs: list[T]) -> Option[T]`

A random element of `xs`, or `None` when the list is empty. Because the result
is an `Option[T]`, unwrap it with a `match` (or your preferred `Option` helper)
before use.

```rust
import std.random

fun main() {
    let rng = Rng.new(12)
    let colors = ["red", "green", "blue"]

    match rng.choice(colors) {
        case Some(c) { print(c) }
        case None { print("empty") }
    }
}
```

### `shuffle[T](self, xs: list[T])`

Shuffles `xs` in place using Fisher-Yates. It returns nothing; the list passed
in is reordered.

```rust
import std.random

fun main() {
    let rng = Rng.new(2024)
    let deck = [1, 2, 3, 4, 5]
    rng.shuffle(deck)
    for card in deck {
        print(card) // some permutation of 1, 2, 3, 4, 5
    }
}
```

### `sample[T](self, xs: list[T], n: int) -> list[T]`

Draw `n` elements from `xs` without replacement, in random order. If `n`
exceeds the list length, every element is returned (shuffled). The source
list is left unchanged.

```rust
import std.random

fun main() {
    let rng = Rng.new(42)
    let xs = ["a", "b", "c", "d", "e"]
    for p in rng.sample(xs, 3) {
        print(p) // three distinct elements, random order
    }
}
```

### `weighted_choice[T](self, xs: list[T], weights: list[int]) -> Option[T]`

Choose an element of `xs` with probability proportional to the matching entry
of `weights`. Returns `None` when the lists are empty or the total weight is
not positive.

Non-positive weights are ignored. Very large positive weights are handled
without saturating the cumulative range, so later positive items remain
reachable even when the exact integer total would overflow.

```rust
import std.random

fun main() {
    let rng = Rng.new(42)
    let items = ["red", "green", "blue"]
    let weights = [1, 1, 8]

    match rng.weighted_choice(items, weights) {
        case Some(c) { print(c) } // "blue" most of the time
        case None { print("empty") }
    }
}
```

## Worked example: a reproducible sampler

A seeded generator makes a test deterministic: pick the same seed and the
output never drifts between runs.

```rust
import std.random

fun main() {
    let rng = Rng.new(7)
    let words = ["alpha", "beta", "gamma", "delta"]

    // Draw three random words.
    var i = 0
    while i < 3 {
        match rng.choice(words) {
            case Some(w) { print(w) }
            case None { print("(none)") }
        }
        i = i + 1
    }

    // Shuffle the deck in place and report a coin flip.
    rng.shuffle(words)
    for w in words {
        print(w)
    }
    print(rng.next_bool())
}
```

Run it twice with the same seed and you get byte-for-byte identical output.
Change the `7` to `Rng.from_entropy()` and each run differs.

## See also

- [std.math](math.md) for the numeric functions you will often pair with
  random draws.
- The [language reference](../language-reference.md) for `Option`, `match`, and
  generics.
