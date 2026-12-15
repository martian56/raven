# std.unicodedata

Unicode normalization, like Python's `unicodedata.normalize`. The same text
can be written with different code points: `é` is one character (U+00E9) or
`e` followed by a combining accent (U+0301). Normalize both sides before
comparing user input.

```rust
import std.unicodedata

fun main() {
    let composed = "\u{e9}"
    let decomposed = "e\u{301}"
    print(composed == decomposed) // false
    print(unicodedata.normalize("NFC", decomposed) == composed) // true
}
```

## Functions

| Function | Returns |
|----------|---------|
| `normalize(form, s)` | `s` in normal form `form` |
| `is_normalized(form, s)` | whether `s` is already in that form |

`form` is one of:

- `"NFC"`: composed characters, the usual choice for storage and comparison.
- `"NFD"`: decomposed, base letters followed by combining marks.
- `"NFKC"` and `"NFKD"`: like NFC and NFD, also folding compatibility
  characters (the ligature `ﬁ` becomes `fi`, full-width digits become ASCII).

Any other form panics. ASCII text is returned unchanged without a lookup.

## See also

- [std.string](string.md): `is_alpha`, `is_digit`, and `strip` follow Unicode
  too.
