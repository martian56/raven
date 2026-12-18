# std.statistics

Averages, spread, and simple regression over `list[float]`, following
Python's `statistics` module. A function given too little data panics, as
Python raises `StatisticsError`.

```rust
import std.statistics as stats

fun main() {
    let xs = [2.0, 4.0, 4.0, 5.0]
    print(stats.mean(xs), stats.median(xs)) // 3.75 4.0
    print(stats.stdev(xs)) // 1.2583057392117916
    print(stats.quantiles(xs, 4)) // [2.5, 4.0, 4.75]
}
```

Sums go through `math.fsum`, so long lists of floats do not collect rounding
error.

## Averages

| Function | Returns |
|----------|---------|
| `mean(xs)`, `fmean(xs)` | the arithmetic mean |
| `geometric_mean(xs)` | the geometric mean of positive data |
| `harmonic_mean(xs)` | the harmonic mean; 0 when a value is 0 |
| `median(xs)` | the middle value, or the mean of the two middle values |
| `median_low(xs)`, `median_high(xs)` | the lower or higher middle value |
| `mode(xs)` | the most common value of any hashable type; the first seen wins a tie |
| `multimode(xs)` | every most common value, in first-seen order |

```rust
import std.statistics as stats

fun main() {
    print(stats.mode(["red", "blue", "red"])) // red
    print(stats.multimode([1, 1, 2, 2, 3])) // [1, 2]
}
```

## Spread

| Function | Returns |
|----------|---------|
| `pvariance(xs)`, `pstdev(xs)` | population variance and standard deviation |
| `variance(xs)`, `stdev(xs)` | sample variance and standard deviation (divide by n - 1) |
| `quantiles(xs, n = 4, method = "exclusive")` | the `n - 1` cut points; `method` may be `"inclusive"` |

## Two variables

| Function | Returns |
|----------|---------|
| `covariance(xs, ys)` | the sample covariance |
| `correlation(xs, ys)` | Pearson's coefficient, from -1 to 1 |
| `linear_regression(xs, ys)` | a `LinearRegression` with `slope`, `intercept`, and `predict(x)` |

```rust
import std.statistics as stats

fun main() {
    let fit = stats.linear_regression([1.0, 2.0, 3.0], [3.0, 5.0, 7.0])
    print(fit.slope, fit.intercept, fit.predict(10.0)) // 2.0 1.0 21.0
}
```

## See also

- [std.math](math.md) for `fsum`, `prod`, and `isclose`.
