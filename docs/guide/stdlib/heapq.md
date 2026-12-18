# std.heapq

Binary heap functions over a plain `list`, like Python's `heapq`. The list's
first item is always its smallest. For a heap object with its own methods,
see `PriorityQueue` and `KeyedPriorityQueue` in
[std.collections](collections.md).

```rust
import std.heapq

fun main() {
    let h: list[int] = []
    for x in [5, 1, 8, 3] {
        heapq.heappush(h, x)
    }
    print(heapq.heappop(h), heapq.heappop(h)) // Some(1) Some(3)
    print(heapq.nlargest(2, [3, 1, 4, 1, 5])) // [5, 4]
}
```

## Functions

The items need `Ord`.

| Function | Does |
|----------|------|
| `heappush(h, x)` | push `x` |
| `heappop(h) -> Option[T]` | pop the smallest, or `None` when empty |
| `heappushpop(h, x) -> T` | push `x`, then pop the smallest |
| `heapreplace(h, x) -> T` | pop the smallest, then push `x`; panics when empty |
| `heapify(xs)` | rearrange `xs` into a heap in place |
| `nsmallest(n, xs)`, `nlargest(n, xs)` | the `n` smallest or largest items, in order |
| `nsmallest_by(n, xs, key)`, `nlargest_by(n, xs, key)` | the same, comparing `key(item)`; ties keep input order |
| `merge(lists)` | one sorted list from lists that are each sorted |

```rust
import std.heapq

fun main() {
    print(heapq.merge([[1, 4, 9], [2, 3], [5]])) // [1, 2, 3, 4, 5, 9]
    print(heapq.nlargest_by(2, ["bb", "a", "cccc"], s => len(s))) // ["cccc", "bb"]
}
```
