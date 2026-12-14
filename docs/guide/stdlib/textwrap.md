# std.textwrap

Wrapping and filling paragraphs, and fixing indentation, after Python's
`textwrap`. Widths count characters.

```rust
import std.textwrap

fun main() {
    let text = "The quick brown fox jumps over the lazy dog. Pack my box with five dozen liquor jugs."
    print(textwrap.wrap(text, 20))
    // ["The quick brown fox", "jumps over the lazy", "dog. Pack my box", "with five dozen", "liquor jugs."]
    print(textwrap.fill(text, 30, initial_indent: "* ", subsequent_indent: "  "))
    print(textwrap.shorten("Hello  world, this is long", 15)) // Hello [...]
    print(textwrap.dedent("    a\n      b")) // "a\n  b"
    print(textwrap.indent("a\nb", "> ")) // "> a\n> b"
}
```

| Function | Returns |
|---|---|
| `wrap(text, width = 70)` | the lines of `text`, each at most `width` characters |
| `fill(text, width = 70)` | the same lines joined with `\n` |
| `shorten(text, width, placeholder = " [...]")` | `text` on one line, cut at a word and ended with `placeholder` when too long |
| `dedent(text)` | `text` without the whitespace every non-blank line starts with |
| `indent(text, prefix)` | `text` with `prefix` before every non-blank line |

`wrap` and `fill` also take `initial_indent` (before the first line),
`subsequent_indent` (before the others), and `break_long_words` (default
`true`: a word longer than the width is split; `false` puts it on a line of
its own). Runs of whitespace, line breaks included, count as one space.

`TextWrapper` holds the same settings, plus `max_lines` and `placeholder`,
for wrapping many texts the same way:

```rust
from std.textwrap import TextWrapper

fun main() {
    let w = TextWrapper(width: 12, max_lines: 2)
    print(w.wrap("one two three four five six")) // ["one two", "three [...]"]
    print(w.fill("short"))
}
```
