# std.archive

Read and write zip and tar archives, after Python's `zipfile` and `tarfile`.
Gzipped tar files (`.tar.gz`, `.tgz`) are detected on read and written when
the file name asks for it. Archives are handled in memory.

```rust
from std.archive import ZipReader, ZipWriter
import std.fs

fun main() {
    let dir = fs.make_temp_dir("zipdemo").unwrap()
    let path = fs.join(dir, "bundle.zip")
    let w = ZipWriter.new()
    w.add_file("README.md", "# Hello").unwrap()
    w.add_file("data/config.json", "{}").unwrap()
    w.save(path).unwrap()

    let z = ZipReader.open(path).unwrap()
    for e in z.entries() {
        print(e.name, e.size) // README.md 7, then data/config.json 2
    }
    print(z.read("README.md").unwrap()) // # Hello
    z.extract_all(fs.join(dir, "out")).unwrap()
    fs.remove_tree(dir).unwrap()
}
```

## Safe extraction

`extract_all(dest)` checks every member first and fails without writing
anything if a path is absolute, has a drive letter, or climbs out of `dest`
with `..` ("zip slip"), and it refuses to write through a symlink that
already exists under `dest`. A root entry (`./`, as `tar -C dir .` writes)
is allowed and skipped. Tar links and special files are skipped. The writers
reject the same paths, and `safe_path(name)` runs the check on its own.

## Zip

| Function or method | Does |
|--------------------|------|
| `ZipReader.open(path)`, `ZipReader.from_bytes(data)` | opens an archive |
| `entries()`, `names()` | the members, in order |
| `contains(name)` | whether a member exists |
| `read(name)` | a member's contents, checked against its CRC |
| `extract_all(dest)` | writes every member under `dest` |
| `ZipWriter.new()` | starts an archive |
| `add_file(name, data, compress = true)`, `add_dir(name)` | adds a member; files are deflated when that makes them smaller |
| `to_bytes()`, `save(path)` | finishes the archive |

A `ZipEntry` has `name`, `size`, `compressed_size`, `is_dir`, `crc`,
`method` (0 stored, 8 deflated), and `modified` (`"YYYY-MM-DD HH:MM:SS"`).
Stored and deflated members are read; encrypted members and zip64 archives
are not supported.

## Tar

| Function or method | Does |
|--------------------|------|
| `TarReader.open(path)`, `TarReader.from_bytes(data)` | opens a tar or tar.gz archive |
| `entries()`, `names()`, `read(name)`, `extract_all(dest)` | as for zip |
| `TarWriter.new()` | starts an archive |
| `add_file(name, data, mode = 0o644)`, `add_dir(name, mode = 0o755)` | adds a member |
| `to_bytes(compress = false)`, `save(path)` | finishes the archive; `save` gzips when the name ends in `.gz` or `.tgz` |

A `TarEntry` has `name`, `size`, `kind` (`"file"`, `"dir"`, `"symlink"`,
`"link"`, or `"other"`), `mode`, `mtime`, and `link`. Reading understands
ustar, GNU long names, and pax `path` records.

```rust
from std.archive import TarReader, TarWriter

fun main() {
    let t = TarWriter.new()
    t.add_file("pkg/main.rv", "fun main() {}").unwrap()
    let back = TarReader.from_bytes(t.to_bytes(true)).unwrap()
    print(back.names(), back.read("pkg/main.rv").unwrap()) // ["pkg/main.rv"] fun main() {}
}
```

## Whole directories

`make_archive(base_name, format, root_dir)` packs a directory into
`base_name.zip`, `base_name.tar`, or `base_name.tar.gz` (`format` is `"zip"`,
`"tar"`, or `"gztar"`) and returns the archive's path, as Python's
`shutil.make_archive`. `unpack_archive(path, dest)` extracts a zip, tar, or
tar.gz archive, telling them apart by their contents.

```rust
from std.archive import make_archive, unpack_archive
import std.fs

fun main() {
    let dir = fs.make_temp_dir("packdemo").unwrap()
    fs.create_dir_all(fs.join(dir, "site/css")).unwrap()
    fs.write(fs.join(dir, "site/index.html"), "<h1>hi</h1>").unwrap()
    let archive = make_archive(fs.join(dir, "site"), "gztar", fs.join(dir, "site")).unwrap()
    print(unpack_archive(archive, fs.join(dir, "copy")).unwrap()) // 2
    fs.remove_tree(dir).unwrap()
}
```

`crc32(data)` is also exported.

## See also

- [std.compress](compress.md) for gzip, zlib, and deflate on single buffers.
