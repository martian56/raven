# std.env

Access to the process environment: environment variables, command-line
arguments, process exit, and platform info. The primitives bind the
raven-runtime C ABI; the convenience functions are pure Raven on top of them.

```rust
from std.env import get_env_or, os_name

fun main() {
    let level = get_env_or("LOG_LEVEL", "info")
    print(level) // info, unless LOG_LEVEL is set
    print(os_name()) // windows or linux
}
```

## Importing

```rust
from std.env import get_env, has_env, get_env_or, args, arg_count, arg_at, exit, os_name, arch
```

Pull in just the functions you use, or list all of them as above.

## Environment variables

### `get_env(name: str) -> str`

The value of the environment variable `name`, or `""` when it is unset.
A variable set to the empty string and a variable that is not set both
yield `""`, so `get_env` alone cannot tell them apart: use `has_env` to
distinguish unset from empty.

```rust
from std.env import get_env

fun main() {
    print(get_env("HOME")) // the value, or "" when unset
}
```

### `get(name: str) -> Option[str]`

The value of `name`, or `None` when it is unset. Unlike `get_env`, this tells
an unset variable from one set to `""`.

```rust
import std.env

fun main() {
    match env.get("HOME") {
        case Some(home) { print(home) }
        case None { print("HOME is not set") }
    }
}
```

### `has_env(name: str) -> bool`

True when `name` is set in the environment, regardless of its value
(including the empty string).

### `get_env_or(name: str, default: str) -> str`

The value of `name`, or `default` when `name` is unset. This is the usual
way to read configuration with a fallback.

```rust
from std.env import get_env_or

fun main() {
    let port = get_env_or("PORT", "8080")
    print(port) // 8080, unless PORT is set
}
```

### `set_env(name: str, value: str) -> bool`

Sets a variable for this program and every program it starts afterwards
with `std.process`. Returns `false` when `name` is empty or contains `=`.

Set variables at startup, before starting goroutines that use the network
or the clock: on Linux, C library code on another thread (name lookups,
time zones) can read the environment while it changes, which is undefined
behaviour. To give one child its own value, prefer setting it just for that
child's command rather than for the whole program.

```rust
from std.env import set_env, get_env

fun main() {
    let _ = set_env("GIT_TERMINAL_PROMPT", "0")
    print(get_env("GIT_TERMINAL_PROMPT"))
}
```

### `unset_env(name: str) -> bool`

Removes a variable, the opposite of `set_env`. The same advice about
goroutines applies.

## Working directory

### `current_dir() -> str`

The directory the program runs in, with forward slashes on every platform,
or `""` when it cannot be read.

### `home_dir() -> str`

The user's home directory (`HOME`, or `USERPROFILE` on Windows) with
forward slashes, or `""` when it is not set.

### `set_current_dir(path: str) -> Result[bool, Error]`

Change the working directory, like Python's `os.chdir`. Programs started
afterwards inherit it.

## Command-line arguments

### `arg_count() -> int`

The number of process arguments, always at least 1. Index 0 is the program
path; user-supplied arguments start at index 1.

### `arg_at(i: int) -> str`

The argument at index `i` (index 0 is the program path), or `""` when `i`
is out of range.

### `args() -> list[str]`

All process arguments as a list, with index 0 being the program path.
This is pure Raven: it loops `arg_at` over `0..arg_count()`.

```rust
from std.env import args

fun main() {
    let all = args()
    var i = 1
    while i < all.len() {
        print(all[i]) // each user-supplied argument
        i = i + 1
    }
}
```

## Process exit

### `exit(code: int)`

Terminate the process with status `code`. It does not return; any code
after a call to `exit` is unreachable.

```rust
from std.env import arg_count, exit

fun main() {
    if arg_count() < 2 {
        print("usage: tool <name>")
        exit(1)
    }
    print("ok")
}
```

## Platform info

### `os_name() -> str`

The target operating system: `"windows"` or `"linux"` on the release targets.
A source build for another system returns `"unknown"`.

### `arch() -> str`

The target CPU architecture, for example `"x86_64"` or `"aarch64"`.

```rust
from std.env import os_name, arch

fun main() {
    print(os_name()) // linux
    print(arch()) // x86_64
}
```

## System information

| Function | Returns |
|---|---|
| `vars()` | every environment variable as a `dict[str, str]`, like `os.environ` |
| `pid()` | this program's process id |
| `cpu_count()` | how many CPUs the program may use |
| `hostname()` | the machine's network name, `""` when unknown |
| `user()` | the login name (`USER`/`LOGNAME`, or `USERNAME` on Windows), `""` when unknown |
| `executable()` | the full path of the running program |
| `read_password(prompt = "Password: ")` | a line read without echoing it, like `getpass.getpass`; the prompt goes to stderr |

```rust
import std.env

fun main() {
    print(env.pid(), env.cpu_count(), env.hostname(), env.user())
    print(env.vars().len() > 0)
}
```

## .env files

`load_dotenv(path = ".env", override = false)` reads `NAME=value` lines and
sets each variable that is not already set (all of them with
`override: true`). It returns how many it set, or an `Error` when the file
cannot be read. `parse_dotenv(text)` returns the pairs as a dict without
touching the environment.

```rust
from std.env import load_dotenv, parse_dotenv, get_env

fun main() {
    print(parse_dotenv("# settings\nexport PORT=8080\nNAME=\"my app\"\n")) // {"PORT": "8080", "NAME": "my app"}
    if load_dotenv().is_ok() {
        print(get_env("PORT"))
    }
}
```

Blank lines and `#` comments are skipped, a leading `export ` is allowed, a
value may be in single or double quotes (double quotes read `\n` as a line
break), and an unquoted value ends at ` #`.

## Worked example: a small greeting tool

```rust
from std.env import args, get_env_or, os_name, exit

fun main() {
    let argv = args()
    if argv.len() < 2 {
        print("usage: greet <name>")
        exit(1)
    }
    let name = argv[1]
    let greeting = get_env_or("GREETING", "Hello")
    print("${greeting}, ${name}! Running on ${os_name()}.")
}
```

## See also

- [std.io](io.md) for reading from standard input and writing to standard
  output and error.
- [std.fs](fs.md) for working with files and paths.
