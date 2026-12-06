# std.sync

Goroutine-style concurrency primitives: channels for passing values between
green threads, plus a mutex, a wait group, timed sleeping, and a multi-channel
receive. `std.sync` pairs with the `spawn { ... }` statement, which starts a
goroutine. Goroutines run on an M:N scheduler that
spreads them across a pool of worker threads (one per available core), so they
run in parallel. Within a worker, scheduling is cooperative: a goroutine keeps
running until it hits a yield point (a blocking channel operation or an explicit
`yield_now()`), at which the worker resumes another ready goroutine.

```rust
from std.sync import channel, channel_buffered, yield_now

fun main() {
    let ch = channel()
    spawn {
        ch.send(42)
    }
    print(ch.recv()) // 42
}
```

Channels in this slice carry `int` values.

## Importing

```rust
from std.sync import channel, channel_buffered, yield_now
```

`channel`, `channel_buffered`, and `yield_now` are free functions, so import
the ones you use by name. `send` and `recv` are methods on `Channel` and need
no separate import once you hold a channel value.

The `spawn` keyword is part of the language itself and needs no import. `spawn { ... }`
runs the block as a goroutine and returns a handle whose `join()` waits for it.

## Creating channels

### `channel() -> Channel`

Create an unbuffered (rendezvous) channel. A `send` blocks until a receiver is
ready to take the value, and a `recv` blocks until a sender hands one over. The
two sides meet: nothing is stored in between.

```rust
from std.sync import channel, channel_buffered, yield_now

fun main() {
    let ch = channel()
    spawn {
        ch.send(7) // blocks until main receives
    }
    print(ch.recv()) // 7
}
```

### `channel_buffered(cap: int) -> Channel`

Create a buffered channel of capacity `cap`. A `send` returns immediately while
there is room in the buffer, and only blocks once the buffer is full. A `recv`
takes the oldest buffered value, and blocks only when the buffer is empty.

```rust
from std.sync import channel, channel_buffered, yield_now

fun main() {
    let ch = channel_buffered(2)
    ch.send(1) // room: returns at once
    ch.send(2) // room: returns at once
    print(ch.recv()) // 1
    print(ch.recv()) // 2
}
```

## Channel methods

### `send(self, value: int)`

Send `value`, blocking until the channel can accept it. On an unbuffered
channel it blocks until a receiver is ready; on a buffered channel it blocks
only when the buffer is full. When a `send` blocks, the goroutine yields to the
scheduler so other goroutines can run.

### `recv(self) -> int`

Receive a value, blocking until one is available. On an empty channel the
goroutine yields to the scheduler and resumes when a sender delivers a value.

```rust
from std.sync import channel, channel_buffered, yield_now

fun main() {
    let ch = channel()
    spawn {
        ch.send(10)
        ch.send(20)
    }
    print(ch.recv()) // 10
    print(ch.recv()) // 20
}
```

## Yielding

### `yield_now()`

Yield control to the scheduler so other ready goroutines can run, then resume
later. This is the explicit cooperative yield point. You rarely need it when
your goroutines communicate over channels, since `send` and `recv` already
yield when they block, but it is useful for handing off in a tight loop that
otherwise never reaches a blocking operation.

```rust
from std.sync import channel, channel_buffered, yield_now

fun main() {
    spawn {
        print(1)
        yield_now()
        print(3)
    }
    print(2)
}
```

## Pairing channels with `spawn`

`spawn { ... }` starts a goroutine. The block can capture channels from the surrounding scope and use them to communicate with
`main` (which is itself goroutine 0) or with other goroutines.

```rust
from std.sync import channel, channel_buffered, yield_now

fun main() {
    let ch = channel()

    // Producer goroutine: send three values, then a sentinel.
    spawn {
        ch.send(100)
        ch.send(200)
        ch.send(300)
        ch.send(-1)
    }

    // Main consumes until the sentinel.
    loop {
        let v = ch.recv()
        if v == -1 {
            break
        }
        print(v) // 100, 200, 300
    }
}
```

When `main` returns the program exits, and any goroutines still alive (ready or
blocked) are abandoned without finishing. If every goroutine ends up blocked
with none ready, the scheduler reports a deadlock and exits.

## Worked example: a worker over a buffered channel

A buffered channel decouples the producer from the consumer so the producer can
get ahead while the consumer catches up.

```rust
from std.sync import channel_buffered, yield_now

fun main() {
    let jobs = channel_buffered(4)

    // Worker: read each job and print its square.
    spawn {
        loop {
            let n = jobs.recv()
            if n == 0 {
                break
            }
            print(n * n) // 1, 4, 9, 16
        }
    }

    // Feed work, then a 0 to signal done.
    var k = 1
    while k <= 4 {
        jobs.send(k)
        k = k + 1
    }
    jobs.send(0)

    // Give the worker a turn to drain the channel before main exits.
    yield_now()
}
```

## Releasing a channel

### `free(self)`

Release a channel's runtime resources now. You do not need to call it: the
collector releases them once nothing refers to the channel. `free` only makes
the release immediate, and the channel must not be used afterward.

## Sleeping

### `sleep_millis(ms: int)`

Block the current goroutine for `ms` milliseconds. The goroutine parks on a
timer, so its worker thread runs other goroutines in the meantime.

```rust
from std.sync import sleep_millis

fun main() {
    spawn {
        sleep_millis(50)
        print(2)
    }
    print(1)
    sleep_millis(100) // give the goroutine time to finish
}
```

## Mutex

A mutex guards a critical section so only one goroutine holds it at a time,
which matters now that goroutines run in parallel across worker threads.

### `Mutex.new()`, `lock(self)`, `unlock(self)`, `try_lock(self)`

`mutex()` is the same constructor as a free function. Locking a free mutex and
unlocking one nobody waits for are a single atomic operation each, so
goroutines that lock different mutexes never slow each other down. A goroutine
that finds the mutex held parks, and `unlock` hands the mutex straight to the
longest waiter. `try_lock()` takes the mutex only if it is free and returns
whether it did. Like every `std.sync` object, a mutex needs no explicit
release: the collector frees it with the object that holds it.

```rust
from std.sync import Mutex

fun main() {
    let m = Mutex.new()
    m.lock()
    // ... exclusive section ...
    m.unlock()
}
```

## Wait group

A wait group counts outstanding work and lets one goroutine block until it
reaches zero, the usual way to wait for spawned goroutines to finish.

### `WaitGroup.new()`

Create a wait group with a zero counter. `wait_group()` does the same.

### `add(self, n: int)`, `done(self)`, `wait(self)`, `free(self)`

`add(n)` raises the counter by `n` (call it before spawning the work),
`done()` lowers it by one (call it as each unit finishes), `wait()` blocks
until the counter reaches zero. `free()` releases the wait group at once
instead of when it is collected.

```rust
from std.sync import wait_group, sleep_millis

fun main() {
    let wg = wait_group()
    wg.add(2)
    spawn {
        sleep_millis(20)
        wg.done()
    }
    spawn {
        sleep_millis(20)
        wg.done()
    }
    wg.wait() // both goroutines have finished
    wg.free()
}
```

## Selecting over several channels

### `select_recv(channels: list[Channel]) -> SelectResult`

Block until one of `channels` has a value to receive, then return a
`SelectResult` with `index` (the position in the list of the channel that
produced the value, or `-1` when the list is empty) and `value` (that value).
When several channels are ready, the lowest index wins.

```rust
from std.sync import channel_buffered, select_recv

fun main() {
    let a = channel_buffered(1)
    let b = channel_buffered(1)
    b.send(22)
    let chosen = select_recv([a, b])
    print(chosen.index) // 1
    print(chosen.value) // 22
}
```

## Timeouts

`ch.recv_timeout(ms)` returns `Some(value)`, or `None` if nothing arrives in
time. `ch.try_recv()` takes a value only if one is already waiting.
`select_recv_timeout(channels, ms)` is `select_recv` with the same limit.

```rust
from std.sync import channel_buffered

fun main() {
    let jobs: Channel[str] = channel_buffered(4)
    match jobs.recv_timeout(10) {
        case Some(job) { print(job) }
        case None { print("no job yet") }
    }
}
```

## Timers and tickers

`after(ms)` is a one-shot `Timer`: `wait()` blocks until it fires, and
`stop()` cancels it (returning false if it already fired). `ticker(ms)`
returns a `Ticker` that fires every `ms` milliseconds; `tick()` waits for the
next one and `stop()` ends it. A tick nobody waits for is dropped, so a slow loop does not fall
behind. Waiting on either parks the goroutine, not its thread.

```rust
from std.sync import after, ticker

fun main() {
    after(10).wait()
    let t = ticker(5)
    for _ in range(3) {
        t.tick()
    }
    t.stop()
    print("done")
}
```

## Atomic integers

`AtomicInt.new(v)` is an integer goroutines update without a lock: `load`,
`store`, `add(delta)` (returns the new value), `swap(v)` (returns the old
one), and `compare_and_swap(expected, new)`. It needs no explicit release;
`free()` remains for older code and does nothing.

## Read-write lock, once, and semaphore

- `RwLock.new()`: any number of goroutines hold `read_lock()` at once, or one
  holds `write_lock()`. A waiting writer blocks new readers so it is not
  starved. Pair each with `read_unlock()` or `write_unlock()`.
- `Once.new()`: `call(f)` runs `f` the first time only, and other callers wait
  until it has finished. `is_done()` reports whether it ran.
- `Semaphore.new(n)`: at most `n` goroutines hold a permit between
  `acquire()` and `release()`. `try_acquire()` takes a permit only if one is
  free and returns whether it did.

```rust
from std.sync import Semaphore, WaitGroup, sleep_millis

fun fetch(sem: Semaphore, wg: WaitGroup) {
    sem.acquire()
    sleep_millis(5) // at most 2 of these run at once
    sem.release()
    wg.done()
}

fun main() {
    let sem = Semaphore.new(2)
    let wg = WaitGroup.new()
    wg.add(6)
    for _ in range(6) {
        spawn fetch(sem, wg)
    }
    wg.wait()
    print("all fetched")
}
```

## Catching a panic

### `catch_panic(f: fun() -> Unit) -> Option[str]`

Run `f` on a goroutine of its own and wait for it. It returns `None` when `f`
finishes, or `Some(message)` when `f` panics: the panic runs that goroutine's
pending `defer`s, then ends the goroutine instead of the whole program. Pass
results out through an object the closure captures.

```rust
from std.sync import catch_panic

class Slot {
    value: int
}

fun main() {
    let slot = Slot(value: 0)
    let items = [1, 2, 3]
    match catch_panic(() => {
        slot.value = items[5]
    }) {
        case Some(msg) { print("recovered: ${msg}") } // list index out of bounds
        case None { print("got ${slot.value}") }
    }
}
```

The goroutines `f` spawns are not covered: a panic in one of them still ends
the program. A lock `f` holds when it panics stays locked unless a `defer`
releases it, and any shared state it was changing is left as it was. A
panicking main goroutine still ends the program.

## Deadlocks

When every goroutine is blocked on a channel and nothing can wake them, the
program stops with `all goroutines are blocked: deadlock`. A pending timer or
an open `std.signal` subscription counts as something that can wake them.

## See also

- The [language reference](../language-reference.md#concurrency) for `spawn`,
  goroutines, the parallel scheduler, and deadlock behavior.
