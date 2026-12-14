# std.tempfile

Temporary files and directories, after Python's `tempfile`. The classes
remove what they created when a `with` block ends.

```rust
import std.fs
from std.tempfile import TemporaryDirectory, NamedTemporaryFile

fun main() {
    with TemporaryDirectory.new("job-").unwrap() as tmp {
        fs.write(fs.join(tmp.name, "input.txt"), "data").unwrap()
        print(fs.list_dir(tmp.name).unwrap()) // ["input.txt"]
    }

    with NamedTemporaryFile.new(".json").unwrap() as f {
        f.write("{}").unwrap()
        f.flush().unwrap()
        print(fs.read(f.name).unwrap()) // {}
    }
}
```

| Name | What it is |
|---|---|
| `gettempdir()` | the directory temporary files go in |
| `mkdtemp(prefix = "tmp")` | `Result[str, Error]`: creates a new directory, returns its path |
| `mkstemp(suffix = "", prefix = "tmp", dir = "")` | `Result[str, Error]`: creates a new empty file in `dir` (the temp directory when empty) |
| `TemporaryDirectory.new(prefix = "tmp")` | a directory with a `name` field; `cleanup()` removes it and its contents |
| `NamedTemporaryFile.new(suffix = "", prefix = "tmp", dir = "")` | a file open for writing, with `name`, `write`, `flush`, and `close`; closing removes it |

On Unix the files are created with mode `0o600` and the directories with
`0o700`, so other users cannot read them. Files from `mkdtemp` and `mkstemp`
stay until you remove them. A
`NamedTemporaryFile` is removed by `close()` or the end of its `with` block;
reopen it by `name` (with `fs.read` or `fs.open`) to read it back first.
