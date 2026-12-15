# std.test

Assertions for tests. `rvpm test` finds every zero-argument `fun test_*()` in
the package's `*_test.rv` files and runs each one in its own process: a test
passes when it returns and fails when an assertion panics. A plain program can
use the same assertions in its `main`; a failed one panics and exits nonzero.

```rust
from std.test import assert_eq_int
from std.io import println

fun main() {
    assert 1 + 1 == 2
    assert_eq_int(6 * 7, 42)
    println("all passed")
}
```

## Importing

The assertions are free functions, so import the ones you use with a
selective list:

```rust
from std.test import assert_msg, assert_true, assert_false, assert_eq_int, assert_eq_str
```

## The test model

`rvpm test` discovers the tests, so there is nothing to register. Each test
runs in a fresh process, so a failure stops only that test, and its output is
shown under its `FAIL` line. A test that calls `skip(reason)` is reported as
`skip` and counts as neither passed nor failed. See
[Running tests in a project](#running-tests-in-a-project).

Within one test, a failing assertion ends the test; assertions after it do not
run.

## Assertions

Each assertion checks a condition and, when it does not hold, panics with a
fixed message and exits nonzero.

### `assert cond`

`assert` is a statement built into the language, so it needs no import. It
fails when `cond` is false, and the panic message is the condition as written,
such as `assertion failed: "raven".len() == 5`. Write `assert cond, "message"`
to use your own message instead.

```rust
fun main() {
    assert 2 > 1
    assert "raven".len() == 5, "raven has five letters"
}
```

### `assert_msg(cond: bool, msg: str)`

Fails when `cond` is false, panicking with the caller-supplied `msg`. Use
this when you want the failure to explain itself.

```rust
from std.test import assert_msg

fun main() {
    let n = 7
    assert_msg(n % 2 == 1, "n should be odd")
}
```

### `assert_true(cond: bool)`

Fails when `cond` is false. Panic message: `assertion failed: expected true`.

### `assert_false(cond: bool)`

Fails when `cond` is true. Panic message: `assertion failed: expected false`.

```rust
from std.test import assert_true, assert_false
import std.string

fun main() {
    assert_true("report.csv".ends_with(".csv"))
    assert_false("report.csv".ends_with(".txt"))
}
```

### `assert_eq_int(a: int, b: int)`

Fails when `a != b`. The panic message interpolates both operands
(`assertion failed: ${a} != ${b}`), so a failure shows the mismatched
values.

```rust
from std.test import assert_eq_int

fun double(x: int) -> int {
    return x * 2
}

fun main() {
    assert_eq_int(double(21), 42)
}
```

### `assert_eq_str(a: str, b: str)`

Fails when `a != b`, compared by content. The panic message interpolates
both operands (`assertion failed: ${a} != ${b}`).

```rust
from std.test import assert_eq_str
import std.string

fun main() {
    assert_eq_str("Hello".to_upper(), "HELLO")
}
```

### `assert_eq[T: Eq + ToString](a: T, b: T)` and `assert_ne[T: Eq + ToString](a: T, b: T)`

Generic equality and inequality over any `Eq + ToString` type. `assert_eq`
fails when `a != b`, `assert_ne` fails when `a == b`. Both interpolate the two
values into the failure message.

```rust
from std.test import assert_eq, assert_ne

fun main() {
    assert_eq(2 + 2, 4)
    assert_ne("yes", "no")
}
```

### `assert_eq_float(a: float, b: float, eps: float)`

Fails when `a` and `b` differ by more than `eps`. This is the right way to
compare floats: exact `==` is unreliable for computed results.

```rust
from std.test import assert_eq_float

fun main() {
    assert_eq_float(0.1 + 0.2, 0.3, 0.0001)
}
```

### `assert_some[T](o: Option[T])` and `assert_none[T](o: Option[T])`

`assert_some` fails on `None`, `assert_none` fails on `Some`.

```rust
from std.test import assert_some, assert_none

fun main() {
    assert_some(Some(5))
    let empty: Option[int] = None
    assert_none(empty)
}
```

### `assert_ok[T, E](r: Result[T, E])` and `assert_err[T, E](r: Result[T, E])`

`assert_ok` fails on `Err`, `assert_err` fails on `Ok`. The failure message
shows the unexpected error or value, so the error type of `assert_ok` and the
value type of `assert_err` must implement `ToString`.

```rust
from std.test import assert_ok, assert_err
from std.error import Error, error

fun parse(s: str) -> Result[int, Error] {
    return Ok(7)
}

fun main() {
    assert_ok(parse("7"))
    let bad: Result[int, Error] = Err(error("bad input"))
    assert_err(bad)
}
```

### `assert_panics(f, contains = "") -> str`

Fails unless calling `f` panics. When `contains` is not empty, the panic
message must include it. Returns the message, like `pytest.raises`.

```rust
from std.test import assert_panics

fun parse_positive(n: int) -> int {
    if n <= 0 {
        panic("expected a positive number, got ${n}")
    }
    return n
}

fun main() {
    let msg = assert_panics(() => parse_positive(-1), "positive")
    print(msg) // expected a positive number, got -1
}
```

### `assert_approx(a: float, b: float, rel = 1e-6, abs = 1e-12)`

Fails unless `a` is within `rel` of the larger magnitude, or within `abs`, of
`b`, like `pytest.approx`. Use it instead of `==` for computed floats.

```rust
from std.test import assert_approx

fun main() {
    assert_approx(0.1 + 0.2, 0.3)
    assert_approx(1000.0, 1000.4, rel: 0.001)
}
```

### `assert_contains(haystack: str, needle: str)` and `assert_in(x, xs)`

`assert_contains` fails unless the string contains `needle`; `assert_in`
fails unless the list `xs` holds `x`.

```rust
from std.test import assert_contains, assert_in

fun main() {
    assert_contains("hello world", "world")
    assert_in(3, [1, 2, 3])
}
```

### `skip(reason: str)`

Stops the test and reports it as skipped with `reason`: the test process
prints `rvpm-skip: <reason>` and exits with code 77, which `rvpm test` counts
as a skip. Inside `assert_panics` it panics instead, so it can be asserted on.

```rust
from std.test import skip
import std.env

fun test_windows_only() {
    if env.os_name() != "windows" {
        skip("windows only")
    }
}
```

## Setup and teardown

A test file may define `fun setup_each()` and `fun teardown_each()`.
`rvpm test` calls `setup_each` before every test in that file and
`teardown_each` after it, also when the test fails. `fs.TempDir` gives each test
a scratch directory that cleans up after itself.

```rust
import std.fs

fun setup_each() {
    fs.write("fixture.txt", "data").unwrap()
}

fun teardown_each() {
    fs.remove_file("fixture.txt").unwrap()
}

fun test_reads_fixture() {
    assert fs.read("fixture.txt").unwrap() == "data"
}
```

## Worked example: a test program

A test file is a regular `.rv` program with a `main` that asserts. The
program below exercises a couple of helpers and exits zero only if every
check passes:

```rust
from std.test import assert_eq_int, assert_eq_str
import std.string
from std.io import println

fun add(a: int, b: int) -> int {
    return a + b
}

fun shout(s: str) -> str {
    return s.trim().to_upper()
}

fun main() {
    assert_eq_int(add(2, 3), 5)
    assert_eq_int(add(-1, 1), 0)
    assert add(10, 10) > 15

    assert_eq_str(shout("  hi  "), "HI")
    assert_eq_str(shout("raven"), "RAVEN")

    println("all tests passed")
}
```

Build and run it directly:

```
raven build tests/math_test.rv -o math_test
./math_test
```

If `shout("raven")` ever returned the wrong value, the program would print
the interpolated mismatch to stderr and exit nonzero instead of printing
`all tests passed`.

## Running tests in a project

Put tests in files named `*_test.rv` anywhere in the package and run
`rvpm test`:

```text
running 3 tests
  ok   test_parse
  skip test_windows_only (windows only)
  FAIL test_round (exit code 101)
       | raven panic: assertion failed: 2 != 3
test result: FAILED. 1 passed; 1 failed; 1 skipped
```

`rvpm test name` runs only tests whose name contains `name`. See the
[rvpm guide](../rvpm.md) for the options. A single test program can also be
built and run directly with `raven run tests/math_test.rv`.

## See also

- [rvpm guide](../rvpm.md) for project structure and running a package.
- [std.string](string.md) for the string methods used in the examples above.
