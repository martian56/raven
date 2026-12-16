# std.shlex

Split and quote command lines with POSIX shell rules, after Python's
`shlex`. `quote` is the safe way to put a file name or a user's value into a
line for `process.shell`.

```rust
import std.shlex

fun main() {
    let name = "my file's.txt"
    print("wc -l " + shlex.quote(name)) // wc -l 'my file'"'"'s.txt'
    print(shlex.join(["ls", "-l", "my dir"])) // ls -l 'my dir'
    print(shlex.split("cp 'a b' \"c d\" e\\ f").unwrap()) // ["cp", "a b", "c d", "e f"]
}
```

| Function | Returns |
|---|---|
| `quote(s)` | `s` unchanged when it holds only letters, digits and `@%+=:,./_-`, otherwise in single quotes (`''` for an empty string) |
| `join(args)` | each argument quoted, joined with spaces |
| `split(line, comments = false)` | `Result[list[str], Error]`: the words of `line` |

`split` follows the POSIX shell: whitespace separates words, single quotes
keep their text as is, double quotes allow the escapes `\"`, `\\`, `\$` and
`` \` ``, and a backslash outside quotes escapes the next character. With
`comments: true`, a `#` at the start of a word starts a comment that runs to
the end of the line. An unclosed quote or a trailing backslash is an `Err`
of kind `shlex`.

The quoting is for POSIX shells (`sh`, `bash`), which `process.shell` uses on
Linux. Windows `cmd.exe` has different rules.
