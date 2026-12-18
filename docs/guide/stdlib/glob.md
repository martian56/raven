# std.glob

Finding files by pattern, after Python's `glob` and `fnmatch`.

```rust
import std.glob

fun main() {
    for p in glob.glob("src/**/*.rv") {
        print(p)
    }
    print(glob.fnmatch("report.csv", "*.csv")) // true
    print(glob.filter(["a.rv", "b.txt"], "*.rv")) // ["a.rv"]
}
```

## Patterns

| Pattern | Matches |
|---|---|
| `*` | any run of characters within one name |
| `?` | one character |
| `[abc]`, `[a-z]` | one character from the set or range |
| `[!abc]` | one character not in the set |
| `**` | any number of directories, none included |

A name that starts with `.` matches only a pattern part that starts with
`.`, so `*` skips hidden files and `**` does not enter hidden directories.
A pattern that ends in `/` matches only directories. `**` does not descend
through a symbolic link to a directory, so a link that points up the tree
cannot loop. On Windows matching ignores case, like the filesystem.

Results use `/` between parts, keep the pattern's own prefix (a relative
pattern gives relative paths), and are sorted within each directory.

## Functions

| Function | Returns |
|---|---|
| `glob(pattern)` | `list[str]`, the matching paths |
| `glob_in(root_dir, pattern)` | the matches below `root_dir`, relative to it |
| `fnmatch(name, pattern)` | whether `name` matches; case is ignored on Windows |
| `fnmatchcase(name, pattern)` | the same, case always matters |
| `filter(names, pattern)` | the names that match |
| `has_magic(pattern)` | whether `pattern` holds `*`, `?`, or `[` |
| `escape(s)` | `s` with the special characters bracketed, so it matches only itself |

Unlike Python, `**` works without a `recursive` flag. `fs.glob` and
`fs.matches` in [std.fs](fs.md), and `Path.glob` in [std.path](path.md), use
the same matcher.
