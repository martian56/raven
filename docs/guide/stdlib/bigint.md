# std.bigint

Integers of any size, like Python's `int`. Raven's `int` is 64-bit; use
`BigInt` when values can grow past it (factorials, large powers, exact
cryptographic or financial math).

```rust
from std.bigint import BigInt, big

fun main() {
    print(BigInt.from_int(2).pow(100)) // 1267650600228229401496703205376
    print(big(10).pow(30) + big(1)) // 1000000000000000000000000000001
    print(BigInt.parse("ff", 16).unwrap()) // 255
}
```

## Creating

| Function | Returns |
|----------|---------|
| `BigInt.from_int(x)`, `big(x)` | `x` as a BigInt |
| `BigInt.parse(s, radix = 10) -> Result[BigInt, Error]` | `s` in base 2 to 36; a sign and `_` between digits are allowed |
| `BigInt.from_float(x) -> Result[BigInt, Error]` | the integer part of a finite float |
| `factorial(n)` | `n!` exactly |

## Operators

`+`, `-`, `*`, `div`, `%`, unary `-`, `&`, `|`, `^`, `<<`, `>>`, `==`, and
the comparisons work between two BigInts, as with `int`: `div` rounds toward
negative infinity and `%` takes the divisor's sign. `/` gives a float.
Dividing by zero panics. A BigInt is hashable, so it can key a dict.

```rust
from std.bigint import big

fun main() {
    print(big(-7) div big(2), big(-7) % big(2)) // -4 1
    print(big(1) << 70) // 1180591620717411303424
}
```

## Methods

| Method | Returns |
|--------|---------|
| `pow(e)` | `self ** e` for `e >= 0` |
| `modpow(e, m)` | `self ** e % m`, like Python's three-argument `pow` |
| `gcd(o)`, `lcm(o)` | greatest common divisor, least common multiple |
| `isqrt()` | the integer square root |
| `abs()`, `sign()`, `is_zero()` | magnitude, -1/0/1, zero test |
| `divmod(o)` | `(self div o, self % o)` |
| `bit_length()` | bits needed for the magnitude |
| `to_int() -> Option[int]` | the value, or `None` when it does not fit in 64 bits |
| `to_float()` | the nearest float |
| `to_str_radix(radix)` | the digits in base 2 to 36 |
| `to_string()` | decimal digits |

## See also

- [std.decimal](decimal.md) and [std.fractions](fractions.md), which build on
  BigInt.
