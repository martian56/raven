# std.shutil

High level file operations, after Python's `shutil`. Each one returns a
`Result` whose `Err` has kind `"io"`; the work is done by [std.fs](fs.md).

```rust
import std.shutil

fun main() {
    shutil.copytree("assets", "dist/assets").unwrap()
    shutil.copy("README.md", "dist").unwrap() // dist/README.md
    shutil.move("dist", "release").unwrap()
    shutil.rmtree("build").unwrap()
    print(shutil.which("git")) // Some("/usr/bin/git") or None
    let du = shutil.disk_usage(".").unwrap()
    print(du.total, du.used, du.free)
}
```

| Function | Returns |
|---|---|
| `copyfile(src, dst)` | `Result[str, Error]`: copies the contents and permission bits, returns `dst` |
| `copy(src, dst)` | like `copyfile`, but a directory `dst` receives a file of the same name; returns the path written |
| `copytree(src, dst)` | copies a directory tree to `dst`, which must not exist; links are copied as links |
| `rmtree(path)` | `Result[bool, Error]`: removes a tree; links inside are removed, not followed |
| `move(src, dst)` | `Result[str, Error]`: renames, or copies and deletes across volumes; returns the new path |
| `which(name)` | `Option[str]`: the program's full path on `PATH` (with `PATHEXT` on Windows) |
| `disk_usage(path)` | `Result[DiskUsage, Error]` with `total`, `used`, and `free` bytes |
