# std.functools

Python's `functools`: folding a list, fixing arguments, and caching results.

```rust
from std.functools import reduce, reduce_from, partial, memoize, Cache

fun add(a: int, b: int) -> int = a + b

fun fib(n: int, memo: Cache[int, int]) -> int {
    if n < 2 {
        return n
    }
    return memo.get(n - 1, k => fib(k, memo)) + memo.get(n - 2, k => fib(k, memo))
}

fun main() {
    print(reduce(add, [1, 2, 3, 4])) // 10
    print(reduce_from((acc: int, s: str) -> int => acc + len(s), ["ab", "c"], 0)) // 3
    let inc = partial(add, 1)
    print(inc(41)) // 42
    let square = memoize((n: int) -> int => n * n)
    print(square(9)) // 81, computed once
    let values: dict[int, int] = {}
    print(fib(80, Cache(values: values))) // 23416728348467685
}
```

### `reduce(f, xs)` and `reduce_from(f, xs, initial)`

Combine the items left to right with `f`. `reduce` starts from the first
item and panics on an empty list; `reduce_from` is Python's
`reduce(f, xs, initial)` and may change the type as it goes.

### `partial(f, a)` and `partial3(f, a)`

`f` with its first argument fixed, for a function of two or three arguments.

### `memoize(f)`

A function that remembers each result of `f` by argument, like
`functools.cache`. The argument type needs `Eq + Hash`. Calls that `f` makes
to itself still go to `f`, so for a recursive function use a `Cache`.

### `Cache[K, V]`

A table of computed results. `cache.get(k, f)` returns the stored value for
`k`, computing it with `f(k)` and storing it the first time. A recursive
function takes the cache and looks itself up through it, as `fib` does
above. `len()` and `clear()` work as on a dict.

Python's `total_ordering` needs nothing here: a class with `compare` from the
`Ord` trait gets `<`, `<=`, `>`, and `>=` (see [std.core](core.md)).
