# std.io

Console input and output: write lines to standard output and read lines from
standard input. The functions here are free functions, so you import the ones
you need by name.

```rust
from std.io import println, input

fun main() {
    let name = input("Your name: ")
    println("Hello, ${name}")
}
```

## Importing

```rust
from std.io import print, println, input, read_line
```

Use a selective import and list the names you want, or `import std.io` and
call them as `io.read_line_opt()`.

### The global `print` builtin

You do not need `std.io` to print. The `print` builtin is always in scope and
accepts any value whose type implements `ToString`, so it works on numbers,
booleans, and your own types without conversion:

```rust
fun main() {
    print(42) // 42
    print(true) // true
    print(3.14) // 3.14
}
```

Several arguments print separated by spaces. As in Python, `sep:` changes the
separator and `end:` replaces the trailing newline:

```rust
fun main() {
    print("a", 1, true) // a 1 true
    print(1, 2, 3, sep: ", ") // 1, 2, 3
    for i in range(3) {
        print(i, end: " ")
    }
    print() // 0 1 2
}
```

The `print` function from `std.io` is the `str`-only form below. The
always-available builtin is the more convenient choice for most output; reach
for `std.io` when you want `println`, `input`, or `read_line`.

## Output

### `print(s: str)`

Write `s` to standard output with no trailing newline. The argument must be a
`str`; build one with interpolation or [std.string](string.md) methods if
you have other values to include.

```rust
from std.io import print

fun main() {
    print("no newline here")
    print(" and more on the same line")
}
```

### `println(s: str)`

Write `s` to standard output followed by a newline.

```rust
from std.io import println

fun main() {
    println("first line")
    println("second line")
}
```

### `eprint(s: str)`, `eprintln(s: str)`

Write to standard error, with no newline or with one. Standard error is not
buffered, so the text shows at once, and it stays out of a pipe that reads
standard output.

```rust
from std.io import eprintln

fun main() {
    eprintln("warning: no config found, using defaults")
}
```

## Terminals

### `is_terminal() -> bool`, `stdin_is_terminal() -> bool`

Whether standard output (or standard input) is attached to a terminal rather
than a pipe or a file. Check it before emitting colors or prompting.

```rust
from std.io import is_terminal

fun main() {
    let warn = "\u{1b}[33mwarning\u{1b}[0m" if is_terminal() else "warning"
    print(warn)
}
```

## Input

### `input(prompt: str) -> str`

Write `prompt` to standard output with no trailing newline, then read one line
from standard input and return it without its trailing newline. At end of
input the returned string is empty.

```rust
from std.io import input

fun main() {
    let answer = input("Continue? (y/n) ")
    if answer == "y" {
        print("ok")
    }
}
```

### `read_line() -> str`

Read one line from standard input and return it without its trailing newline,
printing no prompt. At end of input the returned string is empty, which is how
you detect that the stream is exhausted.

```rust
from std.io import read_line
import std.string

fun main() {
    let line = read_line()
    print(line.trim().to_upper())
}
```

## Worked example: echo non-empty lines

Read lines until the input ends, skipping blank ones. The empty string from
`read_line` at end of input ends the loop.

```rust
from std.io import read_line, println
import std.string

fun main() {
    var line = read_line()
    while not line.is_blank() {
        println(line.trim())
        line = read_line()
    }
}
```

## Reading all of stdin

`read_line()` returns `""` both for a blank line and at the end of input.
`read_line_opt()` tells them apart: `Some(line)` without its line ending, or
`None` at the end. `stdin_lines()` yields the lines one at a time, and
`read_all()` returns everything left.

```rust
import std.io

fun main() {
    var count = 0
    for line in io.stdin_lines() {
        if line.trim() != "" {
            count += 1
        }
    }
    print("${count} non-blank lines")
}
```

`flush()` pushes pending standard output out, so a prompt or a progress
message shows before a long computation even when stdout is a pipe:

```rust
import std.io

fun main() {
    io.print("working... ")
    io.flush()
    print("done")
}
```

## Reader and Writer

`Reader` and `Writer` are the traits every stream shares, so one function
can take a file, a socket, a TLS stream, standard input, or a buffer:

```rust
trait Reader {
    fun read(self, n: int) -> Result[str, Error]   // up to n bytes, "" at the end
}

trait Writer {
    fun write(self, data: str) -> Result[int, Error]   // bytes written
    fun flush(self) -> Result[Unit, Error]
}
```

| Type | Reader | Writer |
|---|---|---|
| `fs.File` | yes | yes |
| `net.TcpStream`, `tls.TlsStream` | yes | yes |
| `io.stdin()` (`Stdin`) | yes | |
| `io.stdout()`, `io.stderr()` (`Stdout`) | | yes |
| `StringIO` | yes | yes |
| `StringBuilder` | | yes |
| `BufReader` | yes | |

`BufReader.new(reader)` adds `read_line()` (`Ok(Some(line))` without its line
ending, `Ok(None)` at the end) and `lines()` to any Reader.

```rust
import std.fs
from std.io import BufReader, Reader, Writer, StringIO

fun copy_all(r: Reader, w: Writer) -> Result[int, Error] {
    var total = 0
    while true {
        let chunk = r.read(8192)?
        if chunk == "" {
            break
        }
        total += w.write(chunk)?
    }
    w.flush()?
    return Ok(total)
}

fun main() {
    let buf = StringIO.new()
    copy_all(StringIO.new("one\ntwo\n"), buf).unwrap()
    let lines = BufReader.new(StringIO.new(buf.getvalue())).lines().unwrap()
    print(lines) // ["one", "two"]
}
```

## In-memory buffers

`StringIO` is Python's `io.StringIO`: write to it, read it back.
`StringIO.new(initial = "")` starts with `initial`; `write(s)` appends,
`getvalue()` is everything written, and `read(n)`, `readline()` (with its
`\n`, `""` at the end), `readlines()`, `read_all()`, `seek(pos)`, and `tell()`
read from a position that starts at 0. Positions are byte offsets. A `str`
holds bytes, so it serves for `BytesIO` too.

`StringBuilder` builds a string from many pieces without copying it each
time. `write(s)` and `write_line(s = "")` return the builder, so calls chain,
and `to_string()` joins the pieces. It is also a `Writer`: called through
the trait (a `Writer` parameter or a `W: Writer` bound), `write` returns the
byte count instead, like every other Writer.

```rust
from std.io import StringBuilder, StringIO, Writer

fun main() {
    let sb = StringBuilder.new()
    sb.write("a").write("b").write_line("c")
    print(sb.to_string(), sb.len()) // abc\n 4
    let w: Writer = sb
    print(w.write("d").unwrap(), sb.len()) // 1 5

    let f = StringIO.new("first\nsecond\n")
    print(f.readline()) // first\n
    print(f.readlines()) // ["second"]
}
```

## See also

- [std.string](string.md) for building and trimming the strings you read and
  print.
- [std.fmt](fmt.md) for padding, joining, and number formatting before
  output.
- [std.fs](fs.md) when you want to read from and write to files instead of the
  console.
