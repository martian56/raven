# std.compress

gzip, zlib, and raw DEFLATE. Data is bytes in a `str`.

```rust
import std.compress

fun main() {
    let body = "hello " * 1000
    let packed = compress.gzip(body)
    print(len(body), packed.byte_len() < 100) // 6000 true
    print(compress.gunzip(packed).unwrap() == body) // true
}
```

## Formats

| Compress | Decompress | Used by |
|----------|------------|---------|
| `gzip(data)`, `gzip_level(data, level)` | `gunzip(data)`, `gunzip_limit(data, limit)` | HTTP `Content-Encoding: gzip`, `.gz` files |
| `zlib(data)`, `zlib_level(data, level)` | `unzlib(data)`, `unzlib_limit(data, limit)` | HTTP `Content-Encoding: deflate`, PNG |
| `deflate(data)`, `deflate_level(data, level)` | `inflate(data)`, `inflate_limit(data, limit)` | zip entries, WebSocket compression |

The level runs from 0 (store) through 1 (fastest) to 9 (smallest); the
plain forms use 6. `gunzip` joins concatenated gzip members.

## Size limits

A few kilobytes of compressed data can expand to gigabytes. Decompression
stops with an error once the output passes a limit: 256 MiB for the plain
forms, or the `limit` you pass to the `_limit` forms. When the input comes
from a client, pass the most you are willing to hold:

```rust
import std.compress

fun main() {
    let bomb = compress.gzip("0" * 1000000)
    print(compress.gunzip_limit(bomb, 65536).is_err()) // true
}
```

Corrupt input and output past the limit are errors of kind `"compress"`.

## gzip files

`open_gzip(path)` opens a `.gz` file for reading and `create_gzip(path)`
creates one for writing; both return a [`File`](fs.md) that compresses or
decompresses as it goes, so a large log is read a line at a time without
loading it whole, as with Python's `gzip.open`.

```rust
import std.compress
from std.fs import temp_dir

fun main() {
    let path = temp_dir() + "/access.log.gz"
    let out = compress.create_gzip(path).unwrap()
    for i in range(3) {
        let _ = out.write("GET /page/${i} 200\n")
    }
    let _ = out.close()

    let log = compress.open_gzip(path).unwrap()
    while let Some(line) = log.read_line().unwrap() {
        print(line)
    }
    let _ = log.close()
}
```

`read_line`, `read(n)`, `write`, `flush`, and `close` work as on any `File`;
`seek` is an error. Several gzip members in one file read as one stream. A
gzip file being written is complete only after `close`, which writes its
trailer. Errors here are of kind `"io"`, including corrupt data, which fails
the read that reaches it.
