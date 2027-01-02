# std.fractions

Exact rational numbers, like Python's `fractions.Fraction`. A `Fraction` is
kept in lowest terms with a positive denominator, so equal values are `==` and
hash alike.

```rust
from std.fractions import Fraction

fun main() {
    print(Fraction.new(1, 3) + Fraction.new(1, 6)) // 1/2
    print(Fraction.new(6, 3)) // 2
    print(Fraction.parse("0.75").unwrap()) // 3/4
}
```

## Creating

| Function | Returns |
|----------|---------|
| `Fraction.new(n, d = 1)` | `n / d`; panics when `d` is 0 |
| `Fraction.from_bigints(n, d)` | the same from BigInts |
| `Fraction.parse(s) -> Result[Fraction, Error]` | `"3/4"`, `"-7"`, `"1.25"`, `"2.5e-3"`; an exponent beyond 99999 is an error |
| `Fraction.from_float(x) -> Result[Fraction, Error]` | the float's exact binary value |

## Operators and methods

`+`, `-`, `*`, `/`, unary `-`, `==`, and the comparisons give Fractions;
`div` gives the floor as a `BigInt` and `%` the matching remainder. Dividing by
zero panics.

| Method | Returns |
|--------|---------|
| `numerator()`, `denominator()` | the parts, as BigInts |
| `pow(n)` | `self ** n` for an int `n` |
| `abs()`, `is_integer()` | as named |
| `to_float()` | the nearest float |
| `limit_denominator(max_den = 1000000)` | the closest fraction with a denominator up to `max_den` |

```rust
from std.fractions import Fraction

fun main() {
    let tenth = Fraction.from_float(0.1).unwrap()
    print(tenth.limit_denominator(100)) // 1/10
    print(Fraction.new(1, 2) < Fraction.new(2, 3)) // true
}
```

## See also

- [std.decimal](decimal.md) for decimal arithmetic.
