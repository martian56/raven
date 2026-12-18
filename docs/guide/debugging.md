# Debugging

This page covers what Raven prints when a program fails, how to get a call
stack, and the environment variables that help track down a problem.

## Panics

A panic stops the program, prints a message to standard error, and exits with
status 101. Panics come from an explicit `panic(...)`, a failed `assert`, a
failed `std.test` assertion, and the runtime checks Raven does for you: a list
index out of range, a missing dict key, `unwrap` on `None` or `Err`, integer
division by zero, and integer overflow in `**` and `abs`.

```rust
fun inner(x: int) -> int {
    if x > 2 {
        panic("too big")
    }
    return x
}

fun outer() -> int {
    return inner(5)
}

fun main() {
    print(outer())
}
```

The first line is the message, the second says where it happened:

```text
raven panic: too big
  at main.rv:3 in inner
note: run with RAVEN_BACKTRACE=1 to print the Raven call stack
```

The line is the start of the statement that panicked. When the panic comes
from inside the standard library (`unwrap`, a dict lookup, an assertion
helper), the location is your line that called it, not a line in the
library.

## Backtraces

Set `RAVEN_BACKTRACE=1` to print the Raven call stack under the message,
innermost call first:

```text
$ RAVEN_BACKTRACE=1 raven run main.rv
raven panic: called `unwrap` on a `None` value
  at main.rv:4 in main
backtrace:
  0: Option.unwrap at <bundled>/std/core.rv:347
  1: main at main.rv:4
```

On Windows PowerShell, set the variable first: `$env:RAVEN_BACKTRACE = "1"`.

Frames from the standard library show `<bundled>/std/<module>.rv`. The
optimizer inlines small functions into their callers, and an inlined call
does not get a frame of its own: the panicking line is still right, but a
caller can be missing from the list. Set `RAVEN_NO_INLINE=1` while compiling
to see every call:

```text
$ RAVEN_NO_INLINE=1 RAVEN_BACKTRACE=1 raven run main.rv
```

A goroutine's backtrace stops at the start of the goroutine.

## Failing tests

`rvpm test` runs each test in its own process and shows the output of the
ones that fail, so a failed assertion names its line:

```text
  FAIL test_add (exit code 101)
       | raven panic: assertion failed: 3 != 4
       |   at tests/calc_test.rv:12 in test_add
       | note: run with RAVEN_BACKTRACE=1 to print the Raven call stack
```

## Crashes

A crash is different from a panic: the process dies from a signal (a stack
overflow from runaway recursion, or a bug in native code reached through
FFI). `rvpm run` and `rvpm test` say so (`the program crashed`, or `crashed:`
followed by the cause) instead of printing a panic message. Deep recursion is
the usual cause in pure Raven code.

Raven does not emit native debug information yet, so gdb, lldb and the Visual
Studio debugger show machine code without Raven source lines.

## Environment variables

| Variable | Read by | Effect |
| --- | --- | --- |
| `RAVEN_BACKTRACE=1` | your program | Print the Raven call stack on a panic. |
| `RAVEN_GC_THRESHOLD=<bytes>` | your program | The heap size that triggers a collection (16 MiB by default). A small value such as `1` collects at almost every allocation, which makes a memory bug in FFI code show up quickly. |
| `RAVEN_GC_TRACE=1` | your program | Print each garbage collection's pause time on stderr, with the live heap size after a full collection or the bytes promoted by a young one, and a pause summary (count, total, p50, p99, max) at exit. `RAVEN_GC_TRACE=summary` prints only the summary. |
| `RAVEN_GC_GENERATIONAL=0` | your program | Turn off young collections, so every collection traces the whole heap. |
| `RAVEN_GC_VERIFY=1` | your program | Check the collector's write-barrier invariant before every collection and abort if it is broken. Slow; meant for testing the runtime and compiler. |
| `RAVEN_TIMINGS=1` | the compiler | Print how long each compiler phase and the link took. |
| `RAVEN_NO_INLINE=1` | the compiler | Turn off inlining, for complete backtraces. |
| `RAVEN_OPT=none` | the compiler | Compile without Cranelift optimizations (`speed` is the default). |
| `RAVEN_RUNTIME_LIB=<path>` | the compiler | Link against this runtime library instead of the one next to the compiler. |
