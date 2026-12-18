# std.difflib

Compare two sequences of strings and describe how they differ, after
Python's `difflib`. Compare text character by character by passing
`list(text)`, or line by line by passing lists of lines.

```rust
from std.difflib import SequenceMatcher, get_close_matches, unified_diff

fun main() {
    print(SequenceMatcher(list("abcd"), list("bcde")).ratio()) // 0.75
    print(get_close_matches("appel", ["ape", "apple", "peach", "puppy"])) // ["apple", "ape"]
    let old = ["one\n", "two\n", "three\n"]
    let new = ["one\n", "tree\n", "three\n"]
    print("".join(unified_diff(old, new, fromfile: "a.txt", tofile: "b.txt")))
}
```

The diff it prints:

```text
--- a.txt
+++ b.txt
@@ -1,3 +1,3 @@
 one
-two
+tree
 three
```

## SequenceMatcher

`SequenceMatcher(a, b, autojunk = true)` compares two `list[str]`. With
`autojunk`, an item that makes up more than 1% of a `b` of 200 or more items
does not start a match, as in Python.

| Method | Returns |
|---|---|
| `ratio()` | how alike the two are, from `0.0` to `1.0`: twice the matched items over the total |
| `quick_ratio()`, `real_quick_ratio()` | cheaper upper bounds on `ratio()` |
| `find_longest_match(alo, ahi, blo, bhi)` | the longest `Match(a, b, size)` within the two ranges |
| `get_matching_blocks()` | every matching run in order, ending with `Match(len(a), len(b), 0)` |
| `get_opcodes()` | `(tag, i1, i2, j1, j2)` steps that turn `a` into `b`; `tag` is `"equal"`, `"replace"`, `"delete"` or `"insert"` |
| `get_grouped_opcodes(n = 3)` | the opcodes in groups of changes with `n` items of context |
| `set_seqs(a, b)`, `set_seq1(a)`, `set_seq2(b)` | replace a sequence; set the one that stays the same as `b` |

## Functions

| Function | Returns |
|---|---|
| `get_close_matches(word, possibilities, n = 3, cutoff = 0.6)` | up to `n` of `possibilities` with a ratio of at least `cutoff` to `word`, best first |
| `unified_diff(a, b, fromfile = "", tofile = "", fromfiledate = "", tofiledate = "", n = 3, lineterm = "\n")` | the unified diff of two lists of lines, one string per output line |
| `ndiff(a, b)` | each line prefixed with `"  "`, `"- "` or `"+ "` |

`unified_diff` copies each line as it is, so lines that keep their newline
give a diff to join with `""`; the header lines end with `lineterm`.
`ndiff` pairs a changed line with the line it replaced, as Python does, but
leaves out the `? ` hint lines Python adds under them, and compares lines
without Python's rule that spaces and tabs are junk.
`get_close_matches` is what a "did you mean" message needs.
