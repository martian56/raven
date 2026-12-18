# std.calendar

Leap years, weekdays, and month grids, after Python's `calendar`. Weeks start
on Monday, which is weekday `0`; Sunday is `6`.

```rust
import std.calendar

fun main() {
    print(calendar.isleap(2024), calendar.monthrange(2024, 2)) // true (3, 29)
    print(calendar.day_name[calendar.weekday(2026, 12, 18)]) // Friday
    print(calendar.monthcalendar(2024, 2)[0]) // [0, 0, 0, 1, 2, 3, 4]
    print(calendar.month(2024, 1))
}
```

`calendar.month(2024, 1)` is the same text as Python's:

```text
    January 2024
Mo Tu We Th Fr Sa Su
 1  2  3  4  5  6  7
 8  9 10 11 12 13 14
15 16 17 18 19 20 21
22 23 24 25 26 27 28
29 30 31
```

| Name | What it is |
|---|---|
| `isleap(year)` | whether `year` is a Gregorian leap year |
| `leapdays(y1, y2)` | the number of leap years from `y1` up to, not including, `y2` |
| `weekday(year, month, day)` | the weekday, `0` (Monday) to `6` (Sunday) |
| `monthrange(year, month)` | `(weekday of the 1st, days in the month)` |
| `monthcalendar(year, month)` | the weeks of the month, Monday first, with `0` for days outside it |
| `month(year, month, w = 0, l = 0)` | the month as text; `w` is the width of a day (at least 2), `l` the lines per week |
| `prmonth(year, month, w = 0, l = 0)` | prints `month(...)` |
| `month_name`, `month_abbr` | month names by number; index `0` is `""` |
| `day_name`, `day_abbr` | day names by weekday, Monday first |
| `MONDAY` ... `SUNDAY` | the weekday numbers |

A month outside 1 to 12 panics, as Python raises.
