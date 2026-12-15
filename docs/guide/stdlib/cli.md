# std.cli

Command line parsing in the style of Python's `argparse`. Declare the
arguments on an `ArgumentParser`, and `parse_args()` reads the process
arguments. `--help` prints generated help and exits 0; a mistake prints the
usage line and an error to stderr and exits 2, as argparse does.

```rust
import std.cli

fun main() {
    let p = cli.ArgumentParser(prog: "resize", description: "Resize images in a folder")
    p.add_argument("dir", help: "folder to scan")
    p.add_argument("-w", "--width", default: "800", type: "int", help: "target width")
    p.add_argument("-v", "--verbose", action: "store_true", help: "print each file")
    p.add_argument("-f", "--format", choices: ["png", "jpg"], help: "output format")
    p.add_argument("--version", action: "version", version: "%(prog)s 1.0")

    let args = p.parse_args()
    let width = args.get_int("width")
    if args.flag("verbose") {
        print("resizing ${args["dir"]} to ${width}")
    }
}
```

`resize --help` prints:

```text
usage: resize [-h] [-w WIDTH] [-v] [-f {png,jpg}] [--version] dir

Resize images in a folder

positional arguments:
  dir                   folder to scan

options:
  -h, --help            show this help message and exit
  -w WIDTH, --width WIDTH
                        target width
  -v, --verbose         print each file
  -f {png,jpg}, --format {png,jpg}
                        output format
  --version             show program's version number and exit
```

## Declaring arguments

`add_argument(*names, ...)` takes the names first: a positional argument has
one name without a dash, an option has its short and long forms
(`"-v", "--verbose"`). The rest are named:

| Parameter | Meaning |
|---|---|
| `action` | `store` (default), `store_true`, `store_false`, `append`, `count`, or `version` |
| `default` | the value when the argument is not given |
| `type` | `str` (default), `int`, or `float`; other input is a usage error |
| `choices` | the allowed values |
| `required` | whether an option must be given |
| `nargs` | `""` (one value), `"?"`, `"*"`, `"+"`, or a count such as `"2"` |
| `metavar`, `help`, `dest` | the shown placeholder, the help text, and the lookup name |
| `version` | the text for `action: "version"`; `%(prog)s` is the program name |

`dest` defaults to the long name without dashes, with `-` turned into `_`
(`--dry-run` is `dry_run`). `%(default)s` in `help` shows the default.

Options are matched the way argparse matches them: `--width=640` and
`-w640` attach the value, `-vq` bundles flags, a unique prefix of a long
option works (`--wid`), and everything after `--` is positional.

## Reading the results

`parse_args()` returns a `Namespace`:

| Method | Returns |
|---|---|
| `args["name"]`, `get_str(name)` | the value, or `""` |
| `get(name)` | `Option[str]` |
| `get_int(name)`, `get_float(name)` | the value as a number (0 when missing) |
| `flag(name)` | whether a `store_true` flag was given |
| `get_list(name)` | every value of an `append` option or a multi-value positional |
| `has(name)`, `names()` | what was set |

A `count` option holds how many times it was given (`-vvv` is 3), read with
`get_int`.

## Subcommands

`add_subparsers(dest)` returns a `Subparsers`; each `add_parser(name, help)`
returns a parser for that command. The chosen command's name is stored under
`dest`, and the command's own arguments land in the same `Namespace`.
The parent's positionals come first: once they have their minimum number of
values, the next value that names a command starts it.

```rust
import std.cli

fun main() {
    let p = cli.ArgumentParser(prog: "tool")
    let commands = p.add_subparsers(dest: "command")
    let build = commands.add_parser("build", help: "compile the project")
    build.add_argument("--release", action: "store_true")
    commands.add_parser("test", help: "run the tests")

    let args = p.parse(["build", "--release"]).unwrap()
    print(args["command"], args.flag("release")) // build true
}
```

## Testing a parser

`parse(argv)` parses a list (without the program name) and returns
`Result[Namespace, Error]` instead of exiting. The error's `kind` is `usage`
for a mistake, or `help` or `version` for those options, and its `message` is
the text `parse_args` would print. `format_help()`, `format_usage()`,
`print_help()`, and `error(message)` are there as in argparse.

```rust
import std.cli

fun main() {
    let p = cli.ArgumentParser(prog: "greet")
    p.add_argument("name")
    p.add_argument("-n", "--times", type: "int", default: "1")
    match p.parse(["ann", "-n", "x"]) {
        case Ok(args) { print(args["name"]) }
        case Err(e) { print(e.kind) } // usage
    }
}
```
