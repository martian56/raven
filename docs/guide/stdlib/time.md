# std.time

Date and time over the raven-runtime C ABI, backed by `chrono` and
`chrono-tz`. The timestamp functions work in UTC; a `DateTime` shows its
fields at a fixed offset or in an IANA time zone (see
[Time zones](#time-zones)). Timestamps are Unix time:
whole seconds, except `now_millis`, which is milliseconds. The functions are
brought into scope with a selective import. For dates and times in a program,
use `DateTime` ([Datetime classes](#datetime-classes)); the timestamp
functions are for code that stores Unix seconds.

```rust
from std.time import now, format_timestamp

fun main() {
    print(format_timestamp(now(), "%Y-%m-%d")) // today's UTC date
}
```

## Importing

Pull in the functions you use with a selective `{ ... }` list:

```rust
from std.time import now, now_millis, from_timestamp, weekday, format_timestamp, parse_timestamp, sleep_millis
```

## Timestamp unit

A timestamp is an `int` holding Unix time in UTC. Everywhere except
`now_millis` the unit is **whole seconds** since 1970-01-01 00:00:00 UTC.
`from_timestamp`, `weekday`, `format_timestamp`, and the value returned by
`parse_timestamp` all use seconds. `now_millis` returns **milliseconds**, and
`sleep_millis` takes a duration in **milliseconds**; divide a millisecond
value by 1000 before passing it to the seconds-based functions.

## Datetime classes

`from_timestamp` returns a `DateTime`, which nests a `Date` and a `Time`:

```rust
class Date {
    year: int
    month: int
    day: int
}
class Time {
    hour: int
    minute: int
    second: int
}
class DateTime {
    date: Date
    time: Time
}
```

`month` is 1 through 12, `day` is 1 through 31, `hour` is 0 through 23, and
`minute` and `second` are 0 through 59.

Each class has a `ToString` impl producing ISO-like text. A `Date` renders
as `1970-01-01` (year zero-padded to four digits, month and day to two), a
`Time` as `00:00:00`, and a `DateTime` as the two joined by a space,
`1970-01-01 00:00:00`.

```rust
from std.time import from_timestamp

fun main() {
    let dt = from_timestamp(0)
    print(dt.to_string()) // 1970-01-01 00:00:00
    print(dt.date.year) // 1970
    print(dt.time.hour) // 0
}
```

## Current time

### `now() -> int`

The current Unix timestamp in whole seconds (UTC).

### `now_millis() -> int`

The current Unix time in milliseconds (UTC).

```rust
from std.time import now, now_millis

fun main() {
    let secs = now()
    let millis = now_millis()
    print(millis div 1000 - secs) // 0 (same instant, different units)
}
```

## Decomposition

### `from_timestamp(ts: int) -> DateTime`

Decompose a Unix timestamp (seconds, UTC) into a `DateTime`. A timestamp
outside chrono's representable range falls back to the epoch.

### `weekday(ts: int) -> int`

The weekday of `ts` (UTC) as `0` for Sunday through `6` for Saturday.

```rust
from std.time import from_timestamp, weekday

fun main() {
    let dt = from_timestamp(1700000000)
    print(dt.to_string()) // 2023-11-14 22:13:20
    print(weekday(1700000000)) // 2 (Tuesday)
}
```

## Formatting and parsing

`pattern` is a chrono strftime pattern. Common tokens:

| Token | Meaning |
|-------|---------|
| `%Y`  | year, four digits |
| `%m`  | month, `01` through `12` |
| `%d`  | day of month, `01` through `31` |
| `%H`  | hour, `00` through `23` |
| `%M`  | minute, `00` through `59` |
| `%S`  | second, `00` through `59` |

### `format_timestamp(ts: int, pattern: str) -> str`

Render the UTC datetime of `ts` with the given chrono strftime pattern, for
example `"%Y-%m-%d %H:%M:%S"`.

```rust
from std.time import format_timestamp

fun main() {
    print(format_timestamp(1700000000, "%Y-%m-%d %H:%M:%S")) // 2023-11-14 22:13:20
    print(format_timestamp(1700000000, "%Y/%m/%d")) // 2023/11/14
}
```

### `parse_timestamp(text: str, pattern: str) -> Result[int, Error]`

Parse `text` by the given pattern and return the Unix timestamp in seconds.
A `%z` in the pattern applies the offset in the text
(`"2024-01-15T10:00:00+02:00"` with `"%Y-%m-%dT%H:%M:%S%z"` is 08:00 UTC);
without one the text is read as UTC, and a date-only pattern such as
`"%Y-%m-%d"` gives midnight. Parsing is fallible: on failure it returns an `Err`
holding a `std.error` `Error` tagged with kind `"time"`. Handle the `Result`
with a `match` or the `?` operator.

```rust
from std.time import parse_timestamp

fun main() {
    let parsed = parse_timestamp("2023-11-14 22:13:20", "%Y-%m-%d %H:%M:%S")
    match parsed {
        case Ok(ts) { print(ts) } // 1700000000
        case Err(e) { print(e.to_string()) }
    }

    let bad = parse_timestamp("not a date", "%Y-%m-%d")
    match bad {
        case Ok(ts) { print(ts) }
        case Err(e) { print(e.kind()) } // time
    }
}
```

## Sleep

### `sleep_millis(ms: int)`

Pause for `ms` milliseconds. A negative value is treated as zero. Inside a
goroutine the pause parks the goroutine on a timer, so its worker thread runs
other goroutines meanwhile; a thousand goroutines can sleep at once.

```rust
from std.time import sleep_millis

fun main() {
    sleep_millis(100) // pause for 100 ms
}
```

`std.sync.sleep_millis` is the same function.

### `sleep(seconds: float)`

Pause for `seconds`, as Python's `time.sleep`. The pause is rounded to the
nearest millisecond.

### `sleep_for(d: Duration)`

Pause for the span `d`, rounded up to the millisecond.

```rust
import std.time

fun main() {
    time.sleep(0.05)
    time.sleep_for(time.milliseconds(20))
}
```

## RFC 3339 and UTC offsets

RFC 3339 (`2026-11-23T09:30:00Z`) is the timestamp format of JSON APIs and
databases.

| Function | Does |
|----------|------|
| `format_rfc3339(ts)` | Unix seconds as UTC text ending in `Z` |
| `format_rfc3339_millis(ms, offset_minutes)` | Unix milliseconds at an offset, such as `+04:00`; milliseconds appear when nonzero |
| `parse_rfc3339(text) -> Result[int, Error]` | Unix seconds from text at any offset; a space may stand in for `T` |
| `parse_rfc3339_millis(text) -> Result[int, Error]` | the same, in milliseconds |
| `local_offset_seconds(ts)` | the local time zone's offset from UTC at `ts`, which shifts with daylight saving time |

```rust
from std.time import format_rfc3339, format_rfc3339_millis, parse_rfc3339

fun main() {
    let ts = parse_rfc3339("2026-11-23T13:30:00+04:00").unwrap()
    print(format_rfc3339(ts)) // 2026-11-23T09:30:00Z
    print(format_rfc3339_millis(ts * 1000, 240)) // 2026-11-23T13:30:00+04:00
}
```

## Calendar arithmetic

`is_leap_year(year)`, `days_in_month(year, month)`,
`date_to_timestamp(year, month, day)` (midnight UTC; panics on a month or
day out of range), `start_of_day(ts)`,
`add_days(ts, n)`, and `add_months(ts, n)`. Adding months keeps the time of
day and clamps the day to the target month, so January 31 plus one month is
the last day of February. All of these work in UTC.

```rust
from std.time import add_months, date_to_timestamp, format_rfc3339

fun main() {
    let jan31 = date_to_timestamp(2024, 1, 31)
    print(format_rfc3339(add_months(jan31, 1))) // 2024-02-29T00:00:00Z
}
```

## Durations

`Duration` is a span of time in nanoseconds. Build one with `nanoseconds`,
`microseconds`, `milliseconds`, `seconds`, `minutes`, or `hours`, combine them
with `plus`, `minus`, and `times`, and read them back with `as_nanos`,
`as_micros`, `as_millis`, `as_seconds`, or `as_seconds_float`. `is_zero()`
is true for a zero-length duration. A duration
prints in its largest whole unit:

```rust
from std.time import milliseconds, seconds, minutes

fun main() {
    print(milliseconds(1500)) // 1.5s
    print(milliseconds(250)) // 250ms
    print(minutes(2).plus(seconds(5))) // 2m5s
    print(seconds(90).plus(milliseconds(500))) // 1m30.5s
}
```

## Measuring elapsed time

`now()` follows the system clock, which can jump when it is corrected.
`Instant.now()` reads a clock that only moves forward, so use it for
timeouts, rate limits, and latency:

```rust
from std.time import Instant, sleep_millis

fun main() {
    let start = Instant.now()
    sleep_millis(20)
    let took = start.elapsed()
    print(took.as_millis() >= 20) // true
}
```

`elapsed()` is the time since the instant, `later.since(earlier)` the time
between two, and `plus(d)` an instant moved forward.

## DateTime

A `DateTime` is an instant plus the UTC offset its calendar fields are shown
at, like Python's `datetime` with a time zone. Make one with
`DateTime.now()`, `now_local()`, `of(year, month, day, hour, minute,
second)` (UTC), `from_seconds`, `from_millis`, or `parse(rfc3339_text)`.
`of` panics when a field is out of range (`DateTime.of(2024, 2, 30, 0, 0, 0)`);
`try_of` takes the same arguments and returns a `Result[DateTime, Error]`
instead.

- Fields: `year()`, `month()`, `day()`, `hour()`, `minute()`, `second()`,
  `weekday()` (0 is Sunday), `timestamp()`, `timestamp_millis()`, and the
  `date` and `time` fields.
- `with_offset(minutes)` shows the same instant at another offset;
  `to_utc()` returns to UTC.
- `plus(duration)`, `minus(duration)`, `add_days(n)`, `add_months(n)` (the day
  clamps to the month), `start_of_day()`, and `since(earlier)`, which returns a
  `Duration`.
- `is_before`, `is_after`, `==`, `compare`, and `hash` work on the instant,
  so the same moment at two offsets is equal and is one set element.
- `ToJson` writes an RFC 3339 string with the offset, and `FromJson` reads it
  back at that offset. A `Duration` is a JSON number of nanoseconds.
  `Duration`, `Date`, and `Time` are `==` and hashable by their fields.
- `format(pattern)` (strftime on the local fields; `%Z` is the zone
  abbreviation and `%z` the offset) and `to_rfc3339()`.

```rust
from std.time import DateTime, hours

fun main() {
    let order = DateTime.of(2024, 1, 31, 22, 30, 0)
    let due = order.add_months(1).plus(hours(2))
    print(due.to_rfc3339()) // 2024-03-01T00:30:00Z
    print(order.with_offset(240).to_rfc3339()) // 2024-02-01T02:30:00+04:00
}
```

## Time zones

`Zone` is an IANA time zone, like Python's `zoneinfo.ZoneInfo`. The zone
database ships inside the runtime (chrono-tz), so it works the same on every
machine and needs no system tz files.

| Function | Does |
|----------|------|
| `zone(key) -> Zone` | the zone named `key` (`"Europe/Berlin"`, `"UTC"`); panics on an unknown name |
| `try_zone(key) -> Result[Zone, Error]` | the same, returning an `Err` of kind `"time"` instead |
| `Zone.utc()` | UTC as a zone |
| `local_zone() -> Zone` | the machine's zone, or UTC when it cannot be determined |
| `available_zones() -> list[str]` | every zone name in the bundled database |

A `Zone` has a `key` field, prints as its key, and is `==` and hashable by it.

A `DateTime` in a zone follows the zone's rules: its offset is whatever the
zone uses at that instant, so it moves with daylight saving time.

- `DateTime.now_in(zone)` is the current moment in `zone`.
- `dt.in_zone(zone)` is the same instant in `zone`.
- `DateTime.of_in(zone, year, month, day, hour, minute, second, fold: 0)` is
  a wall-clock time in `zone`; `try_of_in` returns an error for a field out of
  range instead of panicking.
- `dt.zone()` is `Some(zone)`, or `None` for a fixed offset (`of`,
  `with_offset`, `to_utc`, and RFC 3339 parsing give fixed offsets).
- `dt.utc_offset()` is the offset as a `Duration`, `dt.dst()` the daylight
  saving part of it (zero in winter and for a fixed offset), and
  `dt.tzname()` the abbreviation, such as `CEST`.

```rust
from std.time import DateTime, zone

fun main() {
    let berlin = zone("Europe/Berlin")
    let t = DateTime.of(2024, 7, 1, 10, 0, 0).in_zone(berlin)
    print(t.format("%Y-%m-%d %H:%M %Z %z")) // 2024-07-01 12:00 CEST +0200
    print(t.utc_offset()) // 2h0m0s
    print(t.in_zone(zone("America/New_York")).format("%H:%M %Z")) // 06:00 EDT
}
```

### DST gaps and folds

When clocks jump forward, an hour of wall-clock time never happens (a gap);
when they go back, an hour happens twice (a fold). `zone.is_skipped(...)`
and `zone.is_ambiguous(...)` take the same fields as `of_in` and tell you
whether a wall-clock time falls in one. `of_in` never fails on them; its
`fold` argument chooses, as in Python:

| Case | `fold: 0` (default) | `fold: 1` |
|------|---------------------|-----------|
| fold (time happens twice) | the first occurrence | the second occurrence |
| gap (time never happens) | read with the offset from before the change, so the result lands after the gap | read with the offset from after the change, so the result lands before the gap |

In Berlin on 2024-03-31 the clocks go from 02:00 to 03:00, so 02:30 with
`fold: 0` becomes 03:30 CEST and with `fold: 1` becomes 01:30 CET. On
2024-10-27 they go from 03:00 back to 02:00, so 02:30 with `fold: 0` is
02:30 CEST (00:30 UTC) and with `fold: 1` is 02:30 CET (01:30 UTC).

```rust
from std.time import DateTime, zone

fun main() {
    let berlin = zone("Europe/Berlin")
    print(berlin.is_skipped(2024, 3, 31, 2, 30, 0)) // true
    let t = DateTime.of_in(berlin, 2024, 3, 31, 2, 30, 0)
    print(t.format("%H:%M %Z")) // 03:30 CEST
    let late = DateTime.of_in(berlin, 2024, 10, 27, 2, 30, 0, fold: 1)
    print(late.to_utc()) // 2024-10-27 01:30:00
}
```

### Arithmetic in a zone

`plus` and `minus` add exact time, so 24 hours after 09:00 the day before a
spring change is 10:00. `add_days` and `add_months` move the calendar and
keep the wall-clock time, so one day after 09:00 is 09:00 again (23 hours
later). If the target wall-clock time falls in a gap it resolves with
`fold: 0`. `start_of_day()` is local midnight, or the first moment of the day
when a change skips midnight.

```rust
from std.time import DateTime, zone, hours

fun main() {
    let start = DateTime.of_in(zone("America/New_York"), 2024, 3, 9, 9, 0, 0)
    print(start.plus(hours(24)).format("%m-%d %H:%M %Z")) // 03-10 10:00 EDT
    print(start.add_days(1).format("%m-%d %H:%M %Z")) // 03-10 09:00 EDT
    print(start.add_days(1).since(start)) // 23h0m0s
}
```

### Parsing with zones

`DateTime.parse_format(text, pattern)` parses by a strftime pattern. `%z`
reads an offset (`+0530`) and gives a fixed-offset `DateTime`; `%Z` reads a
zone name (`Europe/Berlin`) and gives a `DateTime` in that zone, with the
wall-clock time resolved by `fold: 0`. Without either the text is UTC.
`DateTime.parse_in(text, pattern, zone)` reads a text without `%z` or `%Z` as
wall-clock time in `zone`. A failure is an `Err` of kind `"time"`, including
an unknown zone name.

```rust
from std.time import DateTime, zone

fun main() {
    let a = DateTime.parse_format("2024-07-01 12:00 Europe/Berlin", "%Y-%m-%d %H:%M %Z").unwrap()
    print(a.to_utc()) // 2024-07-01 10:00:00
    let b = DateTime.parse_in("2024-01-15 08:00", "%Y-%m-%d %H:%M", zone("Asia/Tokyo")).unwrap()
    print(b.to_rfc3339()) // 2024-01-15T08:00:00+09:00
}
```

Offsets are whole minutes in `offset` and `to_rfc3339()`. Before about 1900
many zones used local mean time with an offset in seconds; the calendar
fields and `format` stay exact, while `offset` rounds down to the minute.

## Worked example: a formatted timestamp round trip

Format the current time, then parse the formatted text back to a timestamp:

```rust
from std.time import now, format_timestamp, parse_timestamp, from_timestamp, weekday

fun main() {
    let ts = now()
    let pattern = "%Y-%m-%d %H:%M:%S"
    let text = format_timestamp(ts, pattern)
    print(text) // for example 2026-06-05 09:41:00

    let dt = from_timestamp(ts)
    print(dt.date.year) // 2026
    print(weekday(ts)) // 0 (Sunday) through 6 (Saturday)

    match parse_timestamp(text, pattern) {
        case Ok(round_tripped) { print(round_tripped == ts) } // true
        case Err(e) { print(e.to_string()) }
    }
}
```

## See also

- [std.error](error.md) for the `Error` type that `parse_timestamp` returns,
  plus helpers like `is_ok`, `unwrap_or`, and `with_context`.
- [std.string](string.md) for building and inspecting the text you format and
  parse.
