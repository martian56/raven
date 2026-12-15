# std.bisect

Binary search on sorted lists, like Python's `bisect`: find where a value
belongs, or insert it keeping the list sorted.

```rust
import std.bisect

fun main() {
    print(bisect.bisect_left([1, 3, 5], 4)) // 2
    print(bisect.bisect_right([1, 3, 3], 3)) // 3
    let xs = [1, 3, 5]
    bisect.insort(xs, 4)
    print(xs) // [1, 3, 4, 5]
}
```

## Functions

The items need `Ord`. `lo` and `hi` limit the search to `xs[lo..hi]`; a `hi`
of -1 means the end.

| Function | Returns |
|----------|---------|
| `bisect_left(xs, x, lo = 0, hi = -1)` | the first index where `x` fits: before equal items |
| `bisect_right(xs, x, lo = 0, hi = -1)`, `bisect(...)` | the last index where `x` fits: after equal items |
| `insort_left(xs, x)` | inserts `x` before equal items |
| `insort_right(xs, x)`, `insort(xs, x)` | inserts `x` after equal items |
| `bisect_left_by(xs, k, key)`, `bisect_right_by(xs, k, key)` | the same for a list sorted by `key(item)`, searching for key `k` |

```rust
import std.bisect

fun grade(score: int) -> str {
    let cutoffs = [60, 70, 80, 90]
    return "FDCBA"[bisect.bisect_right(cutoffs, score)]
}

fun main() {
    print(grade(33), grade(77), grade(95)) // F C A
}
```
