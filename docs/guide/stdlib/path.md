# std.path

Path string manipulation, and the `Path` class, Raven's `pathlib.Path`.
The free functions are plain string work and never touch the disk. The
`Path` methods from `exists` on (see [The Path class](#the-path-class))
read and change the filesystem.

```rust
from std.path import join, basename, dirname, extension, stem, is_absolute

fun main() {
    let p = join("src", "main.rv") // src/main.rv
    print(dirname(p)) // src
    print(basename(p)) // main.rv
    print(extension(p)) // rv
}
```

## Importing

The functions have no natural single receiver, so they are free functions
brought in by a selective import:

```rust
from std.path import join, basename, dirname, extension, stem, is_absolute
```

Pull in only the names you use. The module is built on `std.string`'s
`str` methods, and the import merges that dependency transitively, so
you do not need a separate `import std.string`.

## The path model

A path is a `str` whose components are separated by `/`. On Windows, `\`
is a separator too, and a path may start with a drive letter (`C:`) or a
UNC share (`\\server\share`); `dirname`, `basename`, `components`, `stem`,
`extension`, `normalize`, `is_absolute`, and the `Path` class all
understand them there. On other systems `\` is an ordinary byte in a file
name, as in Python's `os.path`.

`join` and `normalize` always write `/` between segments, on every
platform; Windows accepts `/` wherever it takes a path. `sep()` returns the
native separator (`\` on Windows, `/` elsewhere) for code that wants to
show paths the platform way.

```rust
import std.path

fun main() {
    let p = "C:\\Users\\me\\report.txt"
    // On Windows: C:\Users\me report.txt C:/Users/me/a.txt
    print(path.dirname(p), path.basename(p), path.normalize("C:\\Users\\me\\..\\me\\a.txt"))
}
```

Indices are byte offsets. Paths are assumed to be valid UTF-8 with the
separator and the dot appearing only as their own single-byte ASCII forms.

## Surface

| Function | Result | Summary |
|---|---|---|
| `join(a: str, b: str) -> str` | `str` | join two parts with a single `/` |
| `basename(p: str) -> str` | `str` | final component after the last `/` |
| `dirname(p: str) -> str` | `str` | everything up to the last `/` |
| `extension(p: str) -> str` | `str` | text after the last `.` in the basename |
| `stem(p: str) -> str` | `str` | basename without its extension |
| `is_absolute(p: str) -> bool` | `bool` | whether `p` starts at a root |
| `is_relative(p: str) -> bool` | `bool` | the complement of `is_absolute` |
| `sep() -> str` | `str` | the native separator |
| `components(p: str) -> list[str]` | `list[str]` | the non-empty `/`-separated segments |
| `normalize(p: str) -> str` | `str` | collapse `.`, `..`, and redundant slashes |
| `with_extension(p: str, ext: str) -> str` | `str` | replace the extension |
| `expand_user(p: str) -> str` | `str` | `~` and `~/rest` with the home directory put in |
| `absolute(p: str) -> str` | `str` | `p` joined to the current directory when relative, then normalized |
| `metadata(p: str)` | `Result[Metadata, Error]` | size, times, mode, and kind of `p`, following links |
| `symlink_metadata(p: str)` | `Result[Metadata, Error]` | the same for a link itself |

## Building a path

### `join(a: str, b: str) -> str`

Join two path parts with a single `/`. The result never doubles the
separator: it stays one `/` whether `a` ends with a slash, `b` begins with
one, or both. If either operand is empty, the other is returned unchanged.

```rust
from std.path import join

fun main() {
    print(join("src", "main.rv")) // src/main.rv
    print(join("src/", "main.rv")) // src/main.rv
    print(join("src", "/main.rv")) // src/main.rv
    print(join("src/", "/main.rv")) // src/main.rv
    print(join("", "main.rv")) // main.rv
    print(join("src", "")) // src
}
```

## Decomposing a path

### `basename(p: str) -> str`

The final component, everything after the last `/`. When `p` contains no
`/`, the whole string is the basename.

```rust
from std.path import basename

fun main() {
    print(basename("src/lib/main.rv")) // main.rv
    print(basename("main.rv")) // main.rv (no slash)
    print(basename("/etc/hosts")) // hosts
}
```

### `dirname(p: str) -> str`

Everything up to the last `/`. Two edge cases are worth remembering:

- When there is no `/`, `dirname` returns `"."` (the current directory).
- When the only `/` is at index 0, it returns `"/"` (the root).

```rust
from std.path import dirname

fun main() {
    print(dirname("src/lib/main.rv")) // src/lib
    print(dirname("main.rv")) // . (no slash)
    print(dirname("/hosts")) // / (slash only at index 0)
}
```

### `extension(p: str) -> str`

The substring after the last `.` in the basename, or `""` when there is no
dot. The dot is inspected on the basename only, so a `.` in a parent
directory name does not count. A leading dot marks a dotfile, not an
extension: the extension of `.gitignore` is `""`.

```rust
from std.path import extension

fun main() {
    print(extension("archive.tar.gz")) // gz (last dot wins)
    print(extension("README")) // "" (no dot)
    print(extension(".gitignore")) // "" (leading dot, a dotfile)
    print(extension("a.b/main")) // "" (dot is in the directory part)
}
```

### `stem(p: str) -> str`

The basename with its extension removed: the part `extension` leaves
behind. For a name without an extension, the whole basename is the stem,
and a dotfile keeps its leading dot.

```rust
from std.path import stem

fun main() {
    print(stem("src/main.rv")) // main
    print(stem("archive.tar.gz")) // archive.tar (only the last dot)
    print(stem("README")) // README (no extension)
    print(stem(".gitignore")) // .gitignore (dotfile, no extension)
}
```

### `is_absolute(p: str) -> bool`

True when `p` starts with `/`. On Windows it is also true for `\x`,
`C:\x`, `C:/x`, and a UNC share `\\server\share`; a drive without a root
(`C:x`) is relative to that drive's current directory. The empty string is
relative.

```rust
from std.path import is_absolute

fun main() {
    print(is_absolute("/usr/bin")) // true
    print(is_absolute("usr/bin")) // false
    print(is_absolute("")) // false
}
```

### `is_relative(p: str) -> bool`

True when `p` does not start with `/`. The exact complement of
`is_absolute`, so the empty string is relative.

```rust
from std.path import is_relative

fun main() {
    print(is_relative("usr/bin")) // true
    print(is_relative("/usr/bin")) // false
    print(is_relative("")) // true
}
```

### `components(p: str) -> list[str]`

The non-empty segments of `p`, splitting on `/`. Leading, trailing, and
repeated separators produce no empty entries, so a root path and a bare name
both reduce to their real parts.

```rust
from std.path import components

fun main() {
    let parts = components("/a/b/c") // ["a", "b", "c"]
    for part in parts {
        print(part)
    }
}
```

## Resolving a path

### `normalize(p: str) -> str`

Collapse `.` segments, resolve `..` against the preceding segment, and remove
redundant slashes. A leading `/` is preserved. The result is pure string work:
no `..` is resolved against the real filesystem.

```rust
from std.path import normalize

fun main() {
    print(normalize("/a/b/../c/./d")) // /a/c/d
    print(normalize("a//b/")) // a/b
}
```

### `with_extension(p: str, ext: str) -> str`

Replace the extension of `p` with `ext` (no leading dot). When `p` has no
extension, `ext` is appended. An empty `ext` removes the extension.

```rust
from std.path import with_extension

fun main() {
    print(with_extension("report.txt", "md")) // report.md
    print(with_extension("report", "md")) // report.md
    print(with_extension("report.txt", "")) // report
}
```

## Worked example: rename a path's extension

This walks a path apart, swaps its extension, and joins it back together
using only documented functions.

```rust
from std.path import join, dirname, stem, is_absolute

fun with_extension(p: str, ext: str) -> str {
    let dir = dirname(p)
    let name = stem(p).concat(".").concat(ext)
    if dir == "." {
        return name
    }
    return join(dir, name)
}

fun main() {
    print(with_extension("src/report.txt", "md")) // src/report.md
    print(with_extension("notes.txt", "md")) // notes.md
    print(is_absolute("/tmp/a")) // true
}
```

## Relationship to std.fs

`std.path` and [std.fs](fs.md) split cleanly along one line: `std.path` is
strings, `std.fs` is the disk.

- `std.path` answers questions about the shape of a path string
  (`dirname`, `basename`, `extension`) and builds new ones (`join`). It
  never opens, reads, or stats anything, so its results hold even for
  paths that do not exist.
- [std.fs](fs.md) is where existence checks, reading, writing, and
  directory listing live. When you need to know whether a path is really
  on disk, use `std.fs`.

A common pattern is to compute a target path with `std.path`, then hand
that string to `std.fs` to actually read or write it.

## The Path class

`Path("data")` (or `Path.new("data")`) is a path as a value, like Python's
`pathlib.Path`. `/` joins: `Path("data") / "raw" / "a.csv"`. Two paths are
equal when they normalize to the same text; they hash and sort by that
normalized text too, so a `Path` can be a dict key and a `list[Path]` can be
sorted. `to_string()` (or the `text` field) gives the string for other
modules.

```rust
from std.path import Path

fun main() {
    let p = Path("/srv/app") / "logs" / "api.log"
    print(p.name(), p.parent(), p.with_extension("gz")) // api.log /srv/app/logs /srv/app/logs/api.gz
}
```

These work on the text only:

| Method | Returns |
|---|---|
| `Path.cwd()`, `Path.home()` | the current directory, the home directory |
| `join(part)`, `p / part` | the path with `part` added |
| `parent()` | the containing directory |
| `name()`, `stem()`, `extension()` | `api.log`, `api`, `log` |
| `with_extension(ext)`, `with_name(name)` | a sibling path |
| `components()` | the segments |
| `normalize()` | `.` and `..` collapsed |
| `is_absolute()` | whether it starts at a root |
| `expand_user()` | `~` replaced by the home directory |
| `absolute()` | joined to the current directory, links not resolved |

These touch the disk. Every fallible one returns a `Result` whose `Err` has
kind `"io"`:

| Method | Returns |
|---|---|
| `exists()`, `is_file()`, `is_dir()`, `is_symlink()` | `bool`; a missing path is `false` |
| `stat()`, `lstat()` | `Result[Metadata, Error]`; `lstat` does not follow a link |
| `read_text()`, `read_bytes()` | `Result[str, Error]`; a `str` is bytes, so they are the same |
| `write_text(data)`, `write_bytes(data)`, `append_text(data)` | `Result[bool, Error]` |
| `iterdir()` | `Result[list[Path], Error]`, the entries of a directory |
| `glob(pattern)` | `list[Path]` below this directory matching `pattern`, see [std.glob](glob.md) |
| `rglob(pattern)` | `glob("**/" + pattern)` |
| `mkdir(parents = false, exist_ok = false)` | `Result[bool, Error]` |
| `mkdir_all()` | `mkdir(parents: true, exist_ok: true)` |
| `touch()` | create the file, or update its modification time |
| `unlink(missing_ok = false)` | remove a file |
| `rmdir()` | remove an empty directory |
| `rename(target)` | `Result[Path, Error]`, the new path |
| `resolve()` | `Result[Path, Error]`, absolute with links resolved; the path must exist |
| `chmod(mode)` | set permission bits such as `0o644` |
| `symlink_to(target)`, `readlink()` | make this path a link, read where a link points |

```rust
from std.path import Path

fun main() {
    let cfg = Path.home() / ".config" / "tool"
    cfg.mkdir_all().unwrap()
    let f = cfg / "settings.toml"
    if not f.exists() {
        f.write_text("x = 1\n").unwrap()
    }
    let meta = f.stat().unwrap()
    print(meta.size, meta.modified, meta.is_dir, meta.mode)
    for child in cfg.iterdir().unwrap() {
        print(child.name())
    }
    for src in Path("src").rglob("*.rv") {
        print(src)
    }
}
```

### Metadata

`stat()`, `metadata(p)`, and `fs.metadata(p)` return a `Metadata`:

| Field | Meaning |
|---|---|
| `size` | bytes |
| `modified`, `accessed`, `created` | milliseconds since 1970-01-01 UTC, `-1` when the platform does not record it |
| `mode` | Unix permission bits; on Windows `0o444` or `0o644` (`0o555`/`0o755` for a directory) from the read-only flag |
| `is_dir`, `is_file`, `is_symlink` | the kind; `is_symlink` is only ever true from `lstat` |
| `readonly` | whether nobody may write it |

## See also

- [std.fs](fs.md) for filesystem access (existence, reading, writing).
- [std.glob](glob.md), [std.shutil](shutil.md), and
  [std.tempfile](tempfile.md) for patterns, tree copies, and temporary files.
- [std.string](string.md) for the `str` methods this module builds on.
