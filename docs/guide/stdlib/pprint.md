# std.pprint

Print nested values readably, after Python's `pprint`. `pformat` takes the
`repr` of a value and, when it does not fit in `width` columns, puts each
item of a list, dict, set or tuple on its own line, indented under its
opening bracket. A part that fits stays on one line.

```rust
from std.pprint import pformat, pprint

fun main() {
    let config = {"tags": ["fast", "typed", "compiled", "python-like"], "more": ["a", "b"]}
    pprint(config, width: 40)
    print(pformat([1, 2, 3])) // [1, 2, 3]
}
```

prints

```text
{"tags": ["fast",
          "typed",
          "compiled",
          "python-like"],
 "more": ["a", "b"]}
[1, 2, 3]
```

| Function | Returns |
|---|---|
| `pformat(value, width = 80)` | the laid-out `repr` of `value` |
| `pprint(value, width = 80)` | prints `pformat(value, width)` |

The value needs a `repr`, which every built-in type and every class has.
Strings show with double quotes, as Raven's `repr` writes them.
