# std.log

Leveled, structured logging that a library and the application using it can
share, in the spirit of Python's `logging`. A `Logger` has a name, a minimum
level, fields that go into every line, and handlers that receive each line.
A logger with no handlers writes to stderr, as text or as JSON.

```rust
from std.log import Logger

fun main() {
    let log = Logger.from_env("shop")
    let req = log.with_field("request", "r-17")
    req.info("order placed")
    // 2026-11-23T09:30:00.123Z INFO shop: order placed request=r-17
}
```

## Making a logger

- `Logger.new(name)`: text lines at INFO.
- `Logger.from_env(name)`: `LOG_LEVEL` (`debug`, `info`, `warn`, `error`)
  sets the level, and `LOG_FORMAT=json` switches to JSON lines.
- `with_level(level)` and `with_json(on)` return a copy with that setting.
  The original logger is unchanged.
- `with_field(key, value)` returns a child logger with one more field. The
  parent is unchanged, so a handler can add a request id without affecting
  other requests. Fields are stored as `LogField` values (`key` and `value`,
  both `str`) in the logger's `fields` list.

- `with_format(format)` returns a copy whose text lines follow `format`, with
  `%(asctime)s`, `%(levelname)s`, `%(name)s`, `%(levelno)s`, and
  `%(message)s` as in Python. Fields are added after it.
- `with_handler(handler)` returns a copy that also sends lines to `handler`;
  `add_handler(handler)` adds one in place.

## Writing

`debug(msg)`, `info(msg)`, `warn(msg)` (or `warning`), `error(msg)`,
`critical(msg)`, or `log(level, msg)`. `error_with(err, msg)` (or
`exception`) logs at ERROR with the `Error`'s message and kind as fields.
`log_lazy(level, make)` calls `make` for the message only when `level` is
enabled, and `enabled(level)` says whether a line at `level` would be written.

Levels are numbers, as in Python: `Level.DEBUG` (10), `Level.INFO` (20),
`Level.WARNING` (30, also `Level.WARN`), `Level.ERROR` (40), and
`Level.CRITICAL` (50). `Level.parse(name)` reads one from text and returns
`None` for an unknown name; `parse_level(name)` falls back to INFO instead.
`Level.name(n)` is the name printed in lines. The older functions `DEBUG()`,
`INFO()`, `WARN()`, `ERROR()`, and `CRITICAL()` return the same numbers.

## Handlers

A handler receives every line its logger writes, and skips lines below its own
`level` (0 by default). Once a logger has a handler, lines go only to its
handlers; add a `StreamHandler` to keep stderr.

| Handler | Sends lines to |
|---|---|
| `StreamHandler()` | stderr |
| `FileHandler(path: p)` | the end of file `p`, created if needed |
| `FileHandler.rotating(p, max_bytes, backup_count)` | file `p`, moved to `p.1`, `p.2`, ... before it grows past `max_bytes` |
| `MemoryHandler()` | its `lines` list, for tests |
| `CallbackHandler(callback: f)` | a function |

The file handlers open the file on the first line and keep it open, writing
and flushing each line with one write, so lines from several goroutines do
not interleave. `close()` releases the file (the next line opens it again),
and `configure` closes the handlers it replaces. When a file handler cannot
write (a missing folder, a read-only file), the line goes to stderr after a
`--- Logging error ---` line and the reason, so it is not lost.

A custom sink is a subclass of `Handler` that overrides `emit(self, line)`:

```rust
from std.log import Logger, Handler, Level

class Collect: Handler {
    seen: list[str] = []

    fun emit(self, line: str) {
        self.seen.push(line)
    }
}

fun main() {
    let errors = Collect(level: Level.ERROR)
    let log = Logger.new("app").with_handler(errors)
    log.info("not collected")
    log.error("collected")
    print(len(errors.seen)) // 1
}
```

## The root logger

The module functions write through a shared root logger, like
`logging.info(...)`. `configure(level, format, json, filename)` (also
`basicConfig`) sets it up; `add_handler(h)` adds a handler to the root, and
`root()` returns it.

`get_logger(name)` (also `getLogger`) returns the logger called `name`, the
same object on every call, with the root as its `parent`. As in Python, its
level starts at 0 (NOTSET) and its format empty, so it uses the root's level,
format, and JSON setting at the time each line is written. A library can
create its logger at module level and still follow a `basicConfig` that
`main` runs later. Setting `level` (or `with_format`, `with_json`) gives the
logger its own value, and `effective_level()` reports the level in force.
Each line goes to the logger's own handlers and then to the root's (stderr
while the root has none); set `propagate = false` to stop at the logger's
own handlers.

```rust
import std.log
from std.log import Level

fun main() {
    log.configure(level: Level.DEBUG, format: "%(levelname)s %(name)s: %(message)s")
    log.info("server started") // INFO root: server started
    let db = log.get_logger("db").with_field("pool", "main")
    db.warn("slow query") // WARN db: slow query pool=main
    log.get_logger("db").debug("follows the root level") // DEBUG db: follows the root level
}
```

## Line format

A text line is `<RFC 3339 time> <LEVEL> <name>: <message> key=value ...`,
with values quoted when they contain spaces. A JSON line is one object with
`ts`, `level`, `logger`, `msg`, and the fields. `format_line(level, msg, ms)`
returns a line without writing it.
