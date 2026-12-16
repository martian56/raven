# std.math

Numeric constants and functions. Everything in `std.math` is a free
function, so you bring names into scope with a selective import:

```rust
from std.math import sqrt, pow_int

fun main() {
    print(sqrt(2.0)) // 1.4142135623730951
    print(pow_int(2, 10)) // 1024
}
```

## Importing

```rust
from std.math import sqrt, pow, abs_int, pi
```

List the names you use after `import`. The transcendental functions (`sqrt`,
`sin`, `erf`, ...) bind to the platform C math
library, so their accuracy is the host libm's. The integer helpers,
`pow_int`, and the constants are pure Raven.

## int and float are separate

Raven has no implicit `int` to `float` conversion, and there is no numeric
overloading. Integer math and float math therefore come as two distinct sets
of functions, named apart (`min_int` vs `min`, `abs_int` vs `abs`). Pass an
`int` to the `_int` helpers and a `float` to the float helpers. Convert with
`float(n)` and `int(x)`; `floor`, `ceil`, and `trunc` already return an
`int`, as in Python.

## Integer functions

All take and return `int`.

### `abs_int(x: int) -> int`

Absolute value.

### `min_int(a: int, b: int) -> int` and `max_int(a: int, b: int) -> int`

The smaller and the larger of two integers.

### `clamp_int(x: int, lo: int, hi: int) -> int`

Clamp `x` into the closed range `[lo, hi]`: return `lo` if `x < lo`, `hi` if
`x > hi`, otherwise `x`.

### `pow_int(base: int, exp: int) -> int`

`base` raised to `exp`, computed by squaring. A negative `exp` has no integer
result and returns `0`. The result is exact when it fits in a 64-bit signed
integer; a result that would overflow aborts with `pow_int overflow` rather
than wrapping.

```rust
from std.math import abs_int, min_int, max_int, clamp_int, pow_int

fun main() {
    print(abs_int(0 - 7)) // 7
    print(min_int(3, 9)) // 3
    print(max_int(3, 9)) // 9
    print(clamp_int(15, 0, 10)) // 10
    print(pow_int(2, 8)) // 256
}
```

### `gcd(a: int, b: int) -> int`

Greatest common divisor of `a` and `b`, always non-negative. `gcd(0, 0)` is
`0`.

### `lcm(a: int, b: int) -> int`

Least common multiple of `a` and `b`. Zero when either argument is zero.

```rust
from std.math import gcd, lcm

fun main() {
    print(gcd(12, 18)) // 6
    print(lcm(4, 6)) // 12
}
```

### `factorial(n: int) -> int`

`n!` for `n` from 0 to 20. Panics outside that range, since `21!` does not fit
in an `int`.

### `sign_int(n: int) -> int`

The sign of an integer: `1` when positive, `-1` when negative, `0` for zero.

```rust
from std.math import sign_int

fun main() {
    print(sign_int(5)) // 1
    print(sign_int(0 - 5)) // -1
    print(sign_int(0)) // 0
}
```

## Float functions

All take and return `float`.

### `abs(x: float) -> float`

Absolute value (the C `fabs`).

### `min(a: float, b: float) -> float` and `max(a: float, b: float) -> float`

The smaller and the larger of two floats.

### `clamp(x: float, lo: float, hi: float) -> float`

Clamp `x` into the closed range `[lo, hi]`.

### `sqrt(x: float) -> float`

Square root.

### `pow(base: float, exp: float) -> float`

`base` raised to `exp`.

### `fmod(a: float, b: float) -> float`

Floating-point remainder of `a / b`, with the sign of `a` (C `fmod`). The `%`
operator on floats takes the sign of the divisor instead, as in Python.

```rust
from std.math import fmod

fun main() {
    print(fmod(7.5, 2.0)) // 1.5
}
```

### `cbrt(x: float) -> float`

Cube root.

### `hypot(a: float, b: float) -> float`

`sqrt(a*a + b*b)`, computed without intermediate overflow.

```rust
from std.math import cbrt, hypot

fun main() {
    print(cbrt(27.0)) // 3.0
    print(hypot(3.0, 4.0)) // 5.0
}
```

### `sign(x: float) -> float`

The sign of a float: `1.0` when positive, `-1.0` when negative, `0.0` for
zero.

```rust
from std.math import sign

fun main() {
    print(sign(0.0 - 3.0)) // -1.0
    print(sign(2.5)) // 1.0
}
```

### `exp(x: float) -> float`

`e` raised to `x`.

### `ln(x: float) -> float` and `log(x: float, base: float = E) -> float`

Natural logarithm. `log(x, base)` takes another base, as Python's
`math.log`: `log(8.0, 2.0)` is `3.0`.

### `log_base(x: float, base: float) -> float`

The logarithm of `x` in any `base`, the same as `log(x, base)`.

### `log2(x: float) -> float`

Base-2 logarithm.

### `log10(x: float) -> float`

Base-10 logarithm.

```rust
from std.math import log2

fun main() {
    print(log2(8.0)) // 3.0
}
```

### `floor(x: float) -> int`, `ceil(x: float) -> int`, `trunc(x: float) -> int`

Round toward minus infinity, toward plus infinity, and toward zero, and
return an `int`, as Python does, so `xs[floor(x)]` and `range(ceil(n / 2))`
need no conversion. NaN, infinity, or a value outside the `int` range
panics.

### `round(x: float) -> float`

Round to the nearest whole value, halves away from zero, as a `float`. The
built-in `x.round()` returns an `int` and rounds halves to even, like
Python's `round`.

### `modf(x: float) -> (float, float)`, `frexp(x: float) -> (float, int)`

`modf` splits `x` into its fractional and whole parts, both carrying the
sign of `x`. `frexp` returns `(m, e)` with `x == m * 2**e` and
`0.5 <= abs(m) < 1`.

### `remainder(x: float, y: float) -> float`, `exp2(x: float) -> float`, `ulp(x: float) -> float`

The IEEE remainder of `x / y` (rounded to the nearest quotient), `2**x`,
and the gap between `abs(x)` and the next larger float.

### `erf`, `erfc`, `gamma`, `lgamma` (all `float -> float`)

The error function and its complement, the gamma function, and the natural
log of the absolute value of gamma.

```rust
from std.math import floor, ceil, trunc, erf, gamma, modf, frexp

fun main() {
    print(floor(-2.5), ceil(-2.5), trunc(-2.7)) // -3 -2 -2
    print(erf(0.0), gamma(5.0)) // 0.0 24.0
    print(modf(-2.5), frexp(8.0)) // (-0.5, -2.0) (0.5, 4)
}
```

### `sin(x: float) -> float`, `cos(x: float) -> float`, and `tan(x: float) -> float`

Sine, cosine, and tangent, with the angle in radians.

### `asinh(x: float) -> float`, `acosh(x: float) -> float`, `atanh(x: float) -> float`

Inverse hyperbolic sine, cosine, and tangent.

### `asin(x: float) -> float`, `acos(x: float) -> float`, `atan(x: float) -> float`

Inverse sine, cosine, and tangent. Results are in radians.

### `atan2(y: float, x: float) -> float`

The angle in radians of the point `(x, y)` from the positive x-axis, using the
signs of both arguments to land in the correct quadrant.

```rust
from std.math import asin, acos, atan, atan2

fun main() {
    print(asin(1.0)) // 1.5707963267948966
    print(acos(1.0)) // 0.0
    print(atan(1.0)) // 0.7853981633974483
    print(atan2(1.0, 1.0)) // 0.7853981633974483
}
```

### `sinh(x: float) -> float`, `cosh(x: float) -> float`, `tanh(x: float) -> float`

Hyperbolic sine, cosine, and tangent.

```rust
from std.math import sinh, cosh, tanh

fun main() {
    print(sinh(0.0)) // 0.0
    print(cosh(0.0)) // 1.0
    print(tanh(0.0)) // 0.0
}
```

### `to_radians(deg: float) -> float` and `to_degrees(rad: float) -> float`

Convert between degrees and radians. `radians` and `degrees` are the same
functions under Python's names.

```rust
from std.math import to_radians, to_degrees

fun main() {
    print(to_radians(180.0)) // 3.141592653589793
    print(to_degrees(3.141592653589793)) // 180.0
}
```

```rust
from std.math import sqrt, pow, exp, ln, abs, min, max, clamp, floor, ceil, round, trunc, sin, cos

fun main() {
    print(sqrt(2.0)) // 1.4142135623730951
    print(pow(2.0, 10.0)) // 1024.0
    print(abs(0.0 - 3.5)) // 3.5
    print(min(2.5, 1.5)) // 1.5
    print(clamp(9.0, 0.0, 1.0)) // 1.0
    print(floor(2.7)) // 2
    print(ceil(2.1)) // 3
    print(round(2.5)) // 3.0
    print(trunc(0.0 - 2.7)) // -2
}
```

## Special values

### `infinity() -> float` and `nan() -> float`

Positive infinity and a NaN (not-a-number) value.

### `is_nan(x: float) -> bool`

True when `x` is NaN. A NaN is never equal to itself, so a plain `==` test does
not detect it; use this.

### `is_inf(x: float) -> bool`

True when `x` is positive or negative infinity.

```rust
from std.math import infinity, nan, is_nan, is_inf

fun main() {
    print(is_nan(nan())) // true
    print(is_inf(infinity())) // true
    print(is_nan(1.0)) // false
}
```

### `is_finite(x: float) -> bool`

True when `x` is neither NaN nor infinite.

### `isclose(a: float, b: float, rel_tol: float = 1e-9, abs_tol: float = 0.0) -> bool`

Whether `a` and `b` are equal within a relative or an absolute tolerance, as
Python's `math.isclose`. NaN and infinities are close only to themselves.

```rust
from std.math import isclose, is_finite, nan

fun main() {
    print(isclose(0.1 + 0.2, 0.3)) // true
    print(isclose(1.0, 1.05, abs_tol: 0.1)) // true
    print(is_finite(nan())) // false
}
```

## Constants

The constants are zero-argument functions returning `float`. Call them with
`()`.

### `pi() -> float`

3.141592653589793

### `e() -> float`

2.718281828459045

### `tau() -> float`

6.283185307179586 (a full turn, `2 * pi`).

```rust
from std.math import pi, e, tau, sin

fun main() {
    print(pi()) // 3.141592653589793
    print(tau()) // 6.283185307179586
    print(sin(pi())) // ~0 (libm rounding)
}
```

The same values are module constants too: `math.PI`, `math.E`, `math.TAU`,
`math.INF`, and `math.NAN`.

```rust
import std.math

fun main() {
    print(math.PI, math.INF) // 3.141592653589793 inf
}
```

## Counting, products, and sums

| Function | Returns |
|----------|---------|
| `comb(n, k)` | ways to choose `k` of `n` items, order ignored |
| `perm(n, k = n)` | ways to arrange `k` of `n` items |
| `isqrt(n)` | the largest `r` with `r * r <= n` |
| `prod(xs: list[int])`, `prod_float(xs: list[float])` | the product, 1 for an empty list |
| `fsum(xs: list[float])` | the sum without the rounding error a plain loop collects |
| `dist(p, q)` | the Euclidean distance between two points given as `list[float]` |
| `expm1(x)`, `log1p(x)` | `exp(x) - 1` and `log(1 + x)`, accurate near 0 |
| `copysign(x, y)` | `x` with the sign of `y` |
| `ldexp(x, e)` | `x * 2 ** e` |
| `nextafter(x, y)` | the next float after `x` toward `y` |

```rust
import std.math

fun main() {
    print(math.comb(5, 2), math.perm(5, 2), math.isqrt(17)) // 10 20 4
    print(math.prod([1, 2, 3, 4]), math.dist([0.0, 0.0], [3.0, 4.0])) // 24 5.0
}
```

Integers here are 64-bit. For exact results past that range, see
[std.bigint](bigint.md).

## Worked example: distance between two points

`sqrt` plus `pow` gives the Euclidean distance between two points.

```rust
from std.math import sqrt, pow

fun distance(x1: float, y1: float, x2: float, y2: float) -> float {
    let dx = x2 - x1
    let dy = y2 - y1
    return sqrt(pow(dx, 2.0) + pow(dy, 2.0))
}

fun main() {
    print(distance(0.0, 0.0, 3.0, 4.0)) // 5.0
}
```

## See also

- [std.cmp](cmp.md) for `min`/`max`/`clamp` over the generic `Ord` trait
  rather than numbers directly.
- [std.random](random.md) for random number generation.
- The [language reference](../language-reference.md) for the `int` and
  `float` types and numeric literals.
