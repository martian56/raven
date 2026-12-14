# std.itertools

Python's `itertools` over lists. Each function takes lists and returns a new
list, except `count` and `cycle`, which never end and return an iterator you
`take` from.

```rust
import std.itertools as it

fun main() {
    print(it.product([1, 2], ["x", "y"])) // [(1, "x"), (1, "y"), (2, "x"), (2, "y")]
    print(it.combinations([1, 2, 3], 2)) // [[1, 2], [1, 3], [2, 3]]
    print(it.permutations([1, 2, 3]).len()) // 6
    print(it.accumulate([1, 2, 3], (a, b) => a + b)) // [1, 3, 6]
    print(it.pairwise([1, 2, 3])) // [(1, 2), (2, 3)]
    print(it.count(10, 5).take(3)) // [10, 15, 20]
}
```

| Function | Returns |
|---|---|
| `chain(a, b)`, `chain_all(xss)` | the items of each list in turn (`chain_all` is `chain.from_iterable`) |
| `product(a, b)` | every pair `(x, y)`, `a` varying slowest |
| `product_repeat(xs, n)` | every list of `n` items of `xs` (`product(xs, repeat=n)`) |
| `permutations(xs)`, `permutations(xs, r)` | every ordering of all items, or of `r` of them |
| `combinations(xs, r)` | every choice of `r` items, in their order |
| `combinations_with_replacement(xs, r)` | the same, where an item may repeat |
| `accumulate(xs, f)` | running results of `f` |
| `groupby(xs, key)` | `(key, items)` for each run of adjacent items with an equal key |
| `islice(xs, start, stop)`, `islice(xs, start, stop, step)` | every `step`th item from `start` before `stop` (a negative `stop` means the end) |
| `repeat(x, n)` | `n` copies of `x` |
| `takewhile(pred, xs)`, `dropwhile(pred, xs)` | the leading items `pred` holds for, or the rest after them |
| `filterfalse(pred, xs)` | the items `pred` does not hold for |
| `compress(xs, selectors)` | the items whose selector is `true` |
| `zip_longest(a, b)` | `(Option, Option)` pairs as long as the longer list |
| `pairwise(xs)` | each item with the next |
| `batched(xs, n)` | runs of `n` items, the last maybe shorter |
| `count(start, step)` | a `Count`: `start`, `start + step`, ... |
| `cycle(xs)` | a `Cycle`: the items over and over |

`Count` and `Cycle` have `next()` (so `for` loops over them run until you
`break`) and `take(n)`, which returns the next `n` items as a list.

`groupby` follows Python: equal keys that are not next to each other form
separate groups. Sort by the same key first to get one group per key.

The lazy adapters (`map`, `filter`, `take`, `zip`, ...) are in
[std.iter](iter.md); `any`, `all`, `divmod`, `zip`, and `enumerate` are
builtins (see [std.core](core.md#builtin-functions)).
