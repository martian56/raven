# The REPL

Run `raven` with no arguments to start an interactive session, like
`python`:

```text
$ raven
Raven 3.18.0 REPL. Type exit() or press Ctrl-D to quit.
>>> 1 + 2
3
>>> let name = "Raven"
>>> "hello ${name}"
"hello Raven"
```

The REPL starts only when standard input is a terminal. Piped into, or
run from a script, `raven` prints its usage as before, and `raven --help`
always does.

## What you can type

Anything a script can hold: statements, expressions, and definitions.

- A bare expression prints its value the way `repr` shows it, so strings
  are quoted. An expression whose value is `()`, such as a call to
  `print`, prints nothing.
- `let` and `var` bindings stay defined for later inputs, with the type
  they were given. A `let` stays immutable; rebinding a name with a new
  `let` replaces it, possibly with a new type.
- Functions, classes, enums, traits, `impl` blocks, constants, and imports
  stay defined too. Defining a function or class again replaces the old
  definition. Variables whose type was a replaced class or enum are
  dropped, since their values have the old layout.
- `fun main` cannot be defined: the REPL runs your statements as `main`.

```text
>>> class Point {
...     x: int
...     y: int
... }
>>> let p = Point(x: 1, y: 2)
>>> p
Point { x: 1, y: 2 }
>>> import std.math
>>> math.sqrt(16.0)
4.0
```

An input continues on a `... ` line while a `(`, `[`, or `{` is open, or
inside a `"""` block string or a `/* */` comment.

## Errors and panics

A compile error is reported with the usual diagnostic, pointing into the
input, and the input has no effect. A panic prints its message and ends
that input only, and the session goes on. What the input did before the
panic stays done: an assignment that ran keeps its new value. A binding
the input made keeps its old value if the panic came before it was set.

```text
>>> let xs = [1, 2]
>>> xs[10]
raven panic: list index out of bounds
>>> xs
[1, 2]
```

## Keys and history

The prompt has line editing. Up and Down walk the history, which is saved
to `.raven_history` in your home directory. Ctrl-C at the prompt discards
the current input. Ctrl-C while an input runs stops it with
`KeyboardInterrupt` at its next loop iteration; a call blocked in I/O or
`sleep` finishes first. Ctrl-D on an empty line, `exit()`, or `quit()`
ends the session. A stop request from outside the prompt (SIGTERM, or
Ctrl-C while an input is being compiled) ends it too; while an input
runs, it stops the input like Ctrl-C. Two cases keep an input running:
if it subscribed with `std.signal`, the subscription gets the request,
and if it waits on `std.sync.catch_panic`, that call can catch the
`KeyboardInterrupt` and return it. When the input runs several guarded
goroutines at once, one Ctrl-C stops whichever of them reaches a
safepoint first; press it again for the next.

## How it works

Each input is compiled, not interpreted, so code runs at the same speed
as in a built program. The REPL builds a whole program for every input:
the input itself, then every definition from earlier inputs, then a typed
declaration for each variable bound so far. Cranelift compiles that
program into memory, and it runs inside the REPL process against the
runtime, which the REPL loads as a shared library
(`raven_runtime.dll` on Windows, `libraven_runtime.so` on Linux, installed
next to the static runtime). It is looked for next to the `raven` binary
and in `../lib/raven/`, never in the working directory; set
`RAVEN_RUNTIME_DYLIB` to use another file. On Linux the REPL first restarts itself with
the library in `LD_PRELOAD`, because glibc can give the thread-local
storage the runtime's allocator uses only to a library loaded at startup;
programs the session starts do not inherit it.

Variables live in slots the REPL owns and the collector treats as roots.
The program for an input reads and writes the slots of the variables it
uses, so an earlier value is still there and nothing an earlier input did
runs again: each statement runs exactly once, when it is entered. Module
state in imported libraries is initialized the first time an input uses
it, and kept.

The input runs on its own goroutine under a panic guard, the same way
`std.sync.catch_panic` runs a function, which is how a panic ends the
input instead of the process.

Because definitions are compiled again with every input, a change that
breaks an earlier definition (rebinding a variable a function reads to a
value of another type, say) is reported against that definition, and the
input is rejected.

## Limits

- `exit(code)` from `std.env` ends the whole session, like Python's
  `sys.exit`.
- A deadlock (every goroutine blocked) ends the session, as it ends a
  program.
- A value with no `repr`, such as a function, does not print.
- A local import (`import helpers`) is resolved from the current
  directory.
- If an input panics, the initializers it would have marked done run
  again with the next input: module state of a library it imported, and a
  binding a class constant reads, start over.
