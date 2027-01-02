# std.decimal

Exact decimal numbers for money and other base-10 quantities, like Python's
`decimal.Decimal`. A `Decimal` is an integer coefficient times a power of ten,
so `0.1 + 0.2` is exactly `0.3`.

```rust
from std.decimal import Decimal

fun main() {
    let price = Decimal.parse("19.99").unwrap()
    print(price * Decimal.from_int(3)) // 59.97
    print(price.round(1, Decimal.HALF_EVEN)) // 20.0
    print(Decimal.of("0.1") + Decimal.of("0.2") == Decimal.of("0.3")) // true
}
```

## Creating

| Function | Returns |
|----------|---------|
| `Decimal.parse(s) -> Result[Decimal, Error]` | `"19.99"`, `"-0.5"`, `"1e3"`, `"2.5E-4"`; an exponent beyond 999999 is an error |
| `Decimal.of(s)` | like `parse`, panicking on bad text; handy for literals |
| `Decimal.from_int(x)`, `Decimal.from_bigint(x)` | a whole number |
| `Decimal.from_float(x) -> Result[Decimal, Error]` | the float's shortest text, so `0.1` becomes 0.1 |

A Decimal keeps the exponent it was written with: `Decimal.of("1.10")` prints
as `1.10`. Equality, ordering, and hashing go by value, so `1.1 == 1.10`.

## Arithmetic

`+`, `-`, and `*` are exact. `/` is exact when the quotient ends and is
otherwise rounded half-even to `Decimal.PRECISION` (28) significant digits.
`div` truncates toward zero and `%` keeps the dividend's sign, as Python does
for Decimals. Dividing by zero panics.

```rust
from std.decimal import Decimal

fun main() {
    print(Decimal.from_int(1) / Decimal.from_int(3)) // 0.3333333333333333333333333333
    print(Decimal.of("1.00") / Decimal.from_int(4)) // 0.25
    print(Decimal.of("-7.5") div Decimal.of("2"), Decimal.of("-7.5") % Decimal.of("2")) // -3 -1.5
}
```

## Rounding

`round(places = 0, mode = Decimal.HALF_EVEN)` rounds to `places` digits after
the point, and `quantize(exp, mode)` rounds to the exponent of another Decimal.
The modes are `Decimal.HALF_EVEN` (banker's rounding), `HALF_UP`, `HALF_DOWN`,
`UP` (away from zero), `DOWN` (toward zero), `CEILING`, and `FLOOR`.

```rust
from std.decimal import Decimal

fun main() {
    print(Decimal.of("2.675").round(2, Decimal.HALF_UP)) // 2.68
    print(Decimal.of("19.999").quantize(Decimal.of("0.01"))) // 20.00
}
```

## Other methods

| Method | Returns |
|--------|---------|
| `abs()`, `neg()`, `sign()`, `is_zero()` | as named |
| `pow(n)` | `self ** n` for an int `n` |
| `normalize()` | the same value without trailing zeros |
| `places()` | digits after the point |
| `to_bigint()`, `to_int() -> Option[int]` | the integer part, truncated |
| `to_float()` | the nearest float |
| `to_string()` | Python's `str(Decimal)`: plain digits, or scientific notation for very large or small exponents |

## See also

- [std.bigint](bigint.md) for the integer coefficient.
- [std.fractions](fractions.md) for exact rationals such as 1/3.
