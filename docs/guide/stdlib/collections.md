# std.collections

Hash-backed `set[T]` and `dict[K, V]` over keys that implement the prelude
`Eq + Hash` traits. Lookup, insert, and remove are O(1) average, and
iteration follows insertion order. Both are built in, like `list[T]`, so
they need no import.

```rust
fun main() {
    let seen = {"ada"}
    seen.add("grace")
    print("ada" in seen) // true

    let counts = {"x": 1}
    counts["y"] = 2
    print(counts["x"], len(counts)) // 1 2
    for (name, n) in counts.items() {
        print(name, n)
    }
}
```

## Empty collections

`{}` is an empty dict and `set()` an empty set. Their element types come from
the first use, or from an annotation when nothing later pins them:

```rust
fun main() {
    let s: set[int] = set()
    let m: dict[str, int] = {}
    print(len(s), len(m)) // 0 0
}
```

`empty_set()` and `empty_map()`, imported from `std.collections`, are older
spellings of `set()` and `{}` kept for code that still imports them. The
classes behind the two types are named `Set` and `Map`; write `set[T]` and
`dict[K, V]` in types.

## Supported key types

`Hash` is implemented for `int`, `bool`, `char`, `str`, and for tuples,
`list`, `Option`, `Result`, `set`, and `dict` of hashable types. A set or dict
hashes the same whatever its insertion order. A class or enum whose fields all
hash gets `Eq` and `Hash` automatically, so it works as an element or key too;
that includes stdlib types such as `Duration`, `DateTime`, `Path`, `Uuid`,
`Url`, and `Error`. `float` does not implement `Hash`, so
`set[float]` and dicts keyed on a float do not satisfy the bound.

| Key type | Usable as `set[T]` / `dict[K, _]` |
|----------|----------------------------------|
| `int`, `bool`, `char`, `str` | yes |
| tuples, `list`, `Option`, `Result`, `set`, `dict` of hashable types | yes |
| a class or enum whose fields hash | yes |
| `float` | no (not hashable) |

## Set and map literals

Set and map values have literal syntax:

```rust
fun main() {
    let s = {1, 2, 2, 3} // set[int], dedups to {1, 2, 3}
    let m = {"a": 1, "b": 2} // dict[str, int]
    let flags = {"x": true} // dict[str, bool]
    let empty: dict[str, int] = {}
}
```

How braces read:

- `{a, b}` and `{a}` are sets; `{k: v, ...}` is a dict; `{}` is an empty
  dict and `set()` an empty set.
- `[x for x in xs]`, `{x for x in xs}`, and `{k: v for k in xs}` build a list,
  set, or dict from a loop.

Element, key, and value types are inferred from the literal contents:
`{1, 2}` is `set[int]`, and `{"x": true}` is `dict[str, bool]`. The set's
`T` and the dict's `K` must implement `Eq + Hash`.

## Python names and signatures

Lists, dicts, and sets take Python's method names and argument forms:

| Type | Methods |
|---|---|
| `list` | `pop()`, `pop(i)` (negative counts from the end), `index(x)` (panics when absent; `index_of` returns an `Option`), `count(x)` (equal items), `count(pred)` or `count_by(pred)`, `insert`, `extend`, `remove`, `copy`, `clear`, `reverse`, `sort(key: f, reverse: true)` |
| `dict` | `get(k)` (an `Option`), `get(k, default)` (the value), `pop(k)`, `pop(k, default)`, `setdefault`, `update(other)` (a dict or a list of pairs), `copy`, `keys`, `values`, `items` |
| `set` | `issubset`, `issuperset`, `isdisjoint` (also `is_subset` and so on), `discard`, `update`, `copy`, `union`, `intersection`, `difference`, `symmetric_difference` |

```rust
fun main() {
    var xs = [3, 1, 2, 1]
    print(xs.pop(0), xs.index(2), xs.count(1), xs.count(x => x > 1)) // 3 1 2 1
    let d = {"a": 1}
    print(d.get("z", 0), d.pop("z", -1), d.get("a")) // 0 -1 Some(1)
    d.update([("b", 2)])
    let s = {1, 2}
    s.discard(1)
    print(d, s.issubset({2, 3})) // {"a": 1, "b": 2} true
}
```

## set[T: Eq + Hash]

A set of distinct elements. Construct with a set literal `{1, 2}`, or
`set()` for an empty one.

### `new() -> set[T]`

A new empty set, the same as `set()`.

### `len(self) -> int`

The number of elements in the set.

### `is_empty(self) -> bool`

True when the set has no elements.

### `contains(self, x: T) -> bool`

True when `x` is in the set. Hashes `x` and probes the index table,
comparing with `Eq`.

### `add(self, x: T)`

Add `x` to the set. Does nothing if `x` is already present, so the set never
holds duplicates.

### `remove(self, x: T) -> bool`

Remove `x` if present, returning whether it was. The most recently added
item moves into its position.

```rust
fun main() {
    let s: set[str] = set()
    s.add("a")
    s.add("b")
    s.add("a") // already present, no-op

    print(s.len()) // 2
    print(s.contains("b")) // true
    print(s.remove("b")) // true
    print(s.remove("z")) // false
    print(s.is_empty()) // false
}
```

### `to_list(self) -> list[T]`

Every element as a list, in insertion order. A `for` loop over the set
itself visits the same elements in the same order.

```rust
fun main() {
    let s = {1, 2, 3}
    for x in s {
        print(x) // 1, 2, 3 (insertion order)
    }
    print(s.to_list()) // [1, 2, 3]
}
```

### `union(self, other: set[T]) -> set[T]`

A new set with every element of `self` or `other`.

### `intersection(self, other: set[T]) -> set[T]`

A new set with the elements in both `self` and `other`.

### `difference(self, other: set[T]) -> set[T]`

A new set with the elements of `self` that are not in `other`.

### `is_subset(self, other: set[T]) -> bool`

True when every element of `self` is in `other`.

### `is_superset(self, other: set[T]) -> bool`

True when every element of `other` is in `self`.

### `is_disjoint(self, other: set[T]) -> bool`

True when the sets share no element.

### `symmetric_difference(self, other: set[T]) -> set[T]`

The elements in exactly one of the two sets.

```rust
fun main() {
    let a = {1, 2, 3}
    let b = {2, 3, 4}

    print(a.union(b).len()) // 4
    print(a.intersection(b).len()) // 2
    print(a.difference(b).len()) // 1
    print({2, 3}.is_subset(a)) // true
    print(a.is_superset({1, 2}), a.is_disjoint({9})) // true true
    print(a.symmetric_difference(b)) // {1, 4}
    print(a | b, a & b, a - b, a ^ b) // {1, 2, 3, 4} {2, 3} {1} {1, 4}
}
```

The operators `|`, `&`, `-` and `^` call `union`, `intersection`,
`difference` and `symmetric_difference`, and `|=` and the others rebind the
name to the new set.

## dict[K: Eq + Hash, V]

A map from keys to values. Construct with a dict literal `{"a": 1}`, or `{}`
for an empty one. `d[k]` reads a value (panicking when `k` is missing),
`d[k] = v` sets one, and `k in d` tests for a key. `for k in d` visits the
keys, as in Python; iterate `d.items()` for `(key, value)` pairs.

### `new() -> dict[K, V]`

A new empty dict, the same as `{}`.

### `with_capacity(n: int) -> dict[K, V]`

A new empty dict with room for `n` entries before it grows. Use it when the
entry count is known up front, as in a parser or a serializer.

```rust
fun main() {
    let m: dict[str, int] = Map.with_capacity(3)
    m["a"] = 1
    print(len(m)) // 1
}
```

### `len(self) -> int`

The number of entries in the map.

### `is_empty(self) -> bool`

True when the map has no entries.

### `has(self, k: K) -> bool`

True when `k` has an entry in the map.

### `get(self, k: K) -> Option[V]`

`Some(v)` when `k` is present, otherwise `None`. Handle it with `match`:

```rust
fun main() {
    let m = {"ada": 1815}

    match m.get("ada") {
        case Some(year) { print(year) } // 1815
        case None { print("missing") }
    }

    match m.get("grace") {
        case Some(year) { print(year) }
        case None { print("missing") } // missing
    }
}
```

### `get_or(self, k: K, default: V) -> V`

The value for `k`, or `default` when the key is absent. The non-`Option`
shortcut for `get` when you have a sensible fallback.

```rust
fun main() {
    let m = {"a": 1}
    print(m.get_or("a", 0)) // 1
    print(m.get_or("z", 0)) // 0
}
```

### `set(self, k: K, v: V)`

Insert `k` with value `v`, or overwrite the existing value when `k` is
already present. `m[k] = v` is the same call.

### `keys(self) -> list[K]`

Every key in the map, in insertion order.

### `items(self) -> list[(K, V)]`

Every `(key, value)` pair, in insertion order.

```rust
fun main() {
    let m = {"a": 1, "b": 2}
    for k in m {
        print(k) // a, then b
    }
    for k, v in m.items() {
        print("${k}=${v}") // a=1, then b=2
    }
}
```

### `values(self) -> list[V]`

Every value in the map, aligned with `keys()`: the value at index `i` in
`values()` belongs to the key at index `i` in `keys()`.

### `entries(self) -> list[Entry[K, V]]`

Every key/value pair as a list of `Entry`, in insertion order. Each `Entry`
has a `.key` and a `.value` field.

```rust
fun main() {
    let m = {"a": 1, "b": 2}
    for e in m.entries() {
        print("${e.key}=${e.value}") // a=1, then b=2 (insertion order)
    }
}
```

### `remove(self, k: K) -> bool`

Remove the entry for `k` if present, returning whether it was. The most
recently added entry moves into its position.

```rust
fun main() {
    let m = {"a": 1, "b": 2}
    m["a"] = 10 // overwrites

    print(len(m)) // 2
    print("a" in m) // true
    print(m.remove("b")) // true
    print(m.remove("z")) // false
}
```

### `pop(self, k: K) -> Option[V]`

Remove `k` and return its value, or `None` when it is absent.

### `get_or_insert(self, k: K, default: V) -> V`

The value at `k`, inserting `default` first when `k` is absent. Python's
name, `setdefault`, works too.

### `update(self, other: dict[K, V])`

Copy every entry of `other` in, replacing the values of existing keys.
`d | e` builds a new dict from both instead, and `d |= e` rebinds `d` to it.

```rust
fun main() {
    let m = {"a": 1}
    print(m.pop("a"), m.pop("a")) // Some(1) None
    print(m.get_or_insert("b", 2)) // 2
    m.update({"b": 3, "c": 4})
    print(m) // {"b": 3, "c": 4}
}
```

### `clear(self)`

Remove every entry, leaving an empty map.

```rust
fun main() {
    let m = {"a": 1, "b": 2}
    m.clear()
    print(m.len()) // 0
}
```

## Iteration order

Both types keep their items in dense lists in insertion order and find them
through an open-addressed index table, which is rebuilt once it is three
quarters full. A new dict (or one from `Map.with_capacity(n)` with `n` of
eight or less) starts without the table and scans its keys directly until a
ninth entry arrives; a dict that has a table drops it again when a rebuild
leaves eight entries or fewer. `keys()`, `values()`, `items()`, `entries()`, and `to_list()` follow
insertion order, as Python's dict does. Removing an item keeps the order of
the rest: it leaves a hole that iteration skips, and the lists are compacted
once holes outnumber live items. A removed key that is added again goes to
the end.

```rust
fun main() {
    let d = {"a": 1, "b": 2, "c": 3}
    d.remove("a")
    print(d) // {"b": 2, "c": 3}
    d["a"] = 4
    print(d.keys()) // ["b", "c", "a"]
}
```

## Worked example: word frequencies

```rust
fun main() {
    let words = ["red", "blue", "red", "green", "blue", "red"]

    var counts: dict[str, int] = {}
    for w in words {
        counts[w] = counts.get_or(w, 0) + 1
    }

    for (word, n) in counts.items() {
        print("${word}: ${n}") // red: 3, blue: 2, green: 1
    }
}
```

## Deque[T]

A double-ended queue. `push_back`, `push_front`, `pop_back`, and `pop_front`
run in amortized constant time; the pops return `None` when it is empty.
`peek_front` and `peek_back` look without removing, and `to_list` returns
the items front to back.

```rust
from std.collections import Deque

fun main() {
    let d: Deque[int] = Deque.new()
    d.push_back(2)
    d.push_front(1)
    d.push_back(3)
    print(d.to_list()) // [1, 2, 3]
    print(d) // Deque([1, 2, 3])
    print(d.pop_front().unwrap()) // 1
}
```

Two deques are `==` when they hold equal items in the same order.

Python's deque methods are there too: `append`, `appendleft`, `extend`,
`clear`, indexing with `d[i]` (negative counts from the back), and
`for x in d`. `Deque.with_maxlen(n)` makes a bounded deque: pushing onto a
full one drops an item from the other end, as `deque(maxlen=n)` does.
`rotate(n)` moves the last `n` items to the front (a negative `n` rotates
left).

```rust
from std.collections import Deque

fun main() {
    let recent: Deque[int] = Deque.with_maxlen(3)
    for i in range(5) {
        recent.append(i)
    }
    print(recent, recent[0], recent[-1]) // Deque([2, 3, 4]) 2 4
    recent.rotate(1)
    print(recent) // Deque([4, 2, 3])
}
```

## PriorityQueue[T: Ord]

A binary heap that pops its smallest item first by `Ord.compare`. `push` and
`pop` take logarithmic time; `peek` looks at the smallest without removing
it. For largest first, give the items an `Ord` that compares in reverse.
Items that compare equal come out in no guaranteed order. `to_list` returns
the items smallest first without changing the queue, a queue prints as
`PriorityQueue([1, 2, 3])`, and two queues are `==` when they hold the same
items, whatever order they were pushed in.

```rust
from std.collections import PriorityQueue

class Job {
    priority: int
    name: str
}

impl Ord for Job {
    fun compare(self, other: Job) -> int = self.priority - other.priority
}

fun main() {
    let q: PriorityQueue[Job] = PriorityQueue.new()
    q.push(Job(priority: 5, name: "report"))
    q.push(Job(priority: 1, name: "email"))
    print(q.pop().unwrap().name) // email
}
```

## KeyedPriorityQueue[T, K: Ord]

A priority queue ordered by a key function instead of the items' own `Ord`,
like pushing `(key, item)` pairs onto a `heapq`. The smallest key comes out
first, and items with equal keys come out in the order they were pushed.
Negate the key for a max-heap.

```rust
from std.collections import KeyedPriorityQueue

class Job {
    name: str
    priority: int
}

fun main() {
    let q = KeyedPriorityQueue.by_key((j: Job) => -j.priority)
    q.push(Job("low", 1))
    q.push(Job("high", 9))
    print(q.pop().unwrap().name, q.len()) // high 1
}
```

## Counter[T: Eq + Hash]

Python's `Counter`: counts of hashable items, where a missing item counts 0.
`c[x]` reads a count and `c[x] = n` or `c[x] += 1` sets one.

```rust
from std.collections import Counter

fun main() {
    let c = Counter.from_list("the cat the hat".split(" "))
    print(c.most_common(1), c["the"], c["dog"]) // [("the", 2)] 2 0
    c.update(["cat", "cat"])
    c["dog"] += 1
    print(c) // Counter({"cat": 3, "the": 2, "hat": 1, "dog": 1})
    print(c.total(), len(c), "hat" in c) // 7 4 true
    let a = Counter.from_list(["x", "y", "y"])
    let b = Counter.from_list(["y", "z"])
    print(a + b, a - b, a | b, a & b)
}
```

| Method | Does |
|---|---|
| `Counter()`, `Counter.from_list(xs)`, `Counter.from_dict(d)` | make one, empty or counting `xs` or copying `d` |
| `update(xs)`, `subtract(xs)` | add or take away one per item (counts may go to zero or below) |
| `update_counts(other)` | add another counter's counts |
| `most_common(n)` | the `n` largest counts, ties in first-counted order; all with no argument |
| `elements()` | each item repeated by its count |
| `total()`, `len(c)`, `x in c` | the sum of the counts, the number of items, membership |
| `get(x)`, `keys()`, `values()`, `items()`, `pop(x)`, `clear()`, `to_dict()` | as on a dict |
| `a + b`, `a - b` | add or subtract counts, keeping the positive ones |
| `a \| b`, `a & b` | the larger or smaller count of each item |

A counter prints most common first, and two counters are `==` when their
positive counts match.

## DefaultDict[K: Eq + Hash, V]

Python's `defaultdict`: reading a missing key stores `factory()` there first
and returns it, so a list or count can be filled in place.

```rust
from std.collections import DefaultDict

fun main() {
    let groups = DefaultDict[str, list[str]](() => [])
    for w in ["apple", "avocado", "banana"] {
        groups[w[0..1]].append(w)
    }
    print(groups["a"], len(groups)) // ["apple", "avocado"] 2
    let counts = DefaultDict[str, int](() => 0)
    counts["x"] += 1
    print(counts["x"], counts.get("y")) // 1 None
}
```

`get(k)` reads without inserting. `keys`, `values`, `items`, `pop`, `clear`,
`len`, `in`, `for k in d`, and `to_dict()` work as on a dict.

## ChainMap[K: Eq + Hash, V]

Python's `ChainMap`: several dicts searched in order as one view. Reading
takes the first dict that has the key; writing and `remove` touch only the
first dict. `new_child(m)` puts a dict in front and `parents()` drops the
first one, which suits nested scopes and layered settings.

```rust
from std.collections import ChainMap

fun main() {
    let defaults = {"color": "red", "size": "M"}
    let user = {"color": "blue"}
    let settings = ChainMap.of([user, defaults])
    print(settings["color"], settings["size"]) // blue M
    settings["size"] = "L"
    print(user) // {"color": "blue", "size": "L"}
}
```

`get`, `contains` (`in`), `keys`, `values`, `items`, `len`, `for k in m`,
and `to_dict()` see the merged view.

`Counter`, `DefaultDict`, `ChainMap`, and `KeyedPriorityQueue` are merged
only into programs that import `std.collections` themselves, so other
programs do not pay to compile them.

For heap functions over a plain list see [std.heapq](heapq.md), and for
binary search on sorted lists see [std.bisect](bisect.md).

## See also

- The [core traits spec](../../specs/core-traits.md) for the `Eq` and `Hash`
  traits these types build on.
- The [std.hash spec](../../specs/std-hash.md) for hashing helpers.
- The [std.iter spec](../../specs/std-iter.md) for lazy pipelines over the
  lists returned by `keys()` and `values()`.
- The [language reference](../language-reference.md) for `Option`, `match`,
  and list literals.
