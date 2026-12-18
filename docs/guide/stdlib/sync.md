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

A channel carries values of one type, `Channel[T]`; the element type is
inferred from use or written out as `channel[str]()`.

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

### `send(self, value: T)`

Send `value`, blocking until the channel can accept it. On an unbuffered
channel it blocks until a receiver is ready; on a buffered channel it blocks
only when the buffer is full. When a `send` blocks, the goroutine yields to the
scheduler so other goroutines can run. A blocked sender leaves its value with
the channel, so the receiver that takes it does not wait for the sender to
wake up first; waiting senders are served in the order they arrived.

### `recv(self) -> T`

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

## Closing and iterating

### `close(self)`, `is_closed(self)`

`close()` tells receivers no more values are coming. Values already sent can
still be received; after that, `for v in ch` ends and `recv_opt()` returns
`None`. Sending on a closed channel panics, `recv()` on a closed and drained
channel panics, and closing twice does nothing. A `send` that was already
waiting when the channel closed returns normally, and receivers still get its
value.

```rust
from std.sync import channel_buffered

fun main() {
    let ch = channel_buffered[int](8)
    spawn {
        for i in range(5) {
            ch.send(i)
        }
        ch.close()
    }
    var total = 0
    for v in ch {
        total += v
    }
    print(total) // 10
}
```

### `recv_opt(self) -> Option[T]`

Receive a value, or `None` once the channel is closed and drained.

## Sending and receiving without blocking

- `try_send(value) -> bool` sends only if the channel can take the value
  now, for load shedding: a full buffer returns `false` instead of blocking.
- `send_timeout(value, ms) -> bool` waits at most `ms` milliseconds.
- `try_recv() -> Option[T]` takes a value that is already waiting.
- `recv_timeout(ms) -> Option[T]` waits at most `ms` milliseconds.
- `len()` is the number of buffered values and `capacity()` the buffer size.

None of the non-blocking forms creates a timer.

```rust
from std.sync import channel_buffered

fun main() {
    let metrics = channel_buffered[str](1)
    print(metrics.try_send("a")) // true
    print(metrics.try_send("b")) // false: full, dropped
    print(metrics.try_recv()) // Some("a")
}
```

`free()` is kept for older code and does nothing: the collector releases a
channel once nothing refers to it.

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

### `Mutex.new()`, `lock(self)`, `unlock(self)`, `try_lock(self)`, `with_lock(self, f)`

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

`with_lock(f)` runs `f` holding the lock and returns what `f` returns. The
lock is released however `f` ends, including by a panic, so it cannot be
left held by an early `return`.

```rust
from std.sync import Mutex

class Counter {
    n: int
}

fun main() {
    let m = Mutex.new()
    let c = Counter(n: 0)
    m.with_lock(() => {
        c.n += 1
    })
    print(m.with_lock(() => c.n * 10)) // 10
}
```

A `Mutex` is also a `Resource`, so `with m { ... }` holds the lock for the
block and releases it on every way out of the block (but not on a panic).
`Semaphore` works the same way with a permit.

```rust
from std.sync import Mutex

fun main() {
    let m = Mutex.new()
    var hits = 0
    with m {
        hits += 1
    }
    print(hits) // 1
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

## Select

`Select` waits on several operations at once: receives and sends on
channels of different element types, timers, and contexts. Add arms, then
call `wait()` to block until one is ready or `poll()` for a non-blocking
select (a `default` arm: it returns `-1` when nothing is ready). Both run
exactly one operation and return the index of its arm. When several arms are
ready, the one added first wins.

- `sel.recv(ch)` returns a `RecvArm[T]`. Once it fires, `arm.value()` is the
  value; `arm.received` is `None` (and `arm.ok()` false) when the channel was
  closed and drained.
- `sel.send(ch, value)` returns a `SendArm`. It fires when the value has
  been sent; a closed channel panics.
- `sel.after(ms)`, `sel.timer(t)`, and `sel.ticker(t)` fire on time.
  Timers made by `after` stop once any arm fires.
- `sel.done(ctx)` fires when a context ends (see below).
- `sel.signal(sub)` fires on a stop request for an `Interrupts` subscription
  from [std.signal](signal.md).

```rust
from std.sync import channel, channel_buffered, Select

class Job {
    id: int
}

fun main() {
    let jobs = channel_buffered[Job](4)
    let stop = channel_buffered[int](1)
    jobs.send(Job(id: 1))
    stop.send(0)
    var running = true
    while running {
        let sel = Select.new()
        let job = sel.recv(jobs)
        let quit = sel.recv(stop)
        let timeout = sel.after(1000)
        let fired = sel.wait()
        if fired == job.index {
            print("job ${job.value().id}")
        } else {
            running = false
        }
    }
}
```

A select can be waited on again; its arms stay registered.

### `select_recv(channels: list[Channel[T]]) -> SelectResult[T]`

The older form for channels of one element type: block until one of
`channels` has a value, then return a `SelectResult` with `index` (the
position in the list) and `value`. The lowest ready index wins.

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
time. `select_recv_timeout(channels, ms)` is `select_recv` with the same
limit.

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
  starved. Pair each with `read_unlock()` or `write_unlock()`, or use the
  scoped `with_read(f)` and `with_write(f)`.
- `Once.new()`: `call(f)` runs `f` the first time only, and other callers wait
  until it has finished. `is_done()` reports whether it ran.
- `Semaphore.new(n)`: at most `n` goroutines hold a permit between
  `acquire()` and `release()`. `try_acquire()` takes a permit only if one is
  free and returns whether it did. `with_permit(f)` runs `f` holding one.
- `Event.new()`: a flag goroutines wait on, like Python's `threading.Event`.
  `set()` wakes every `wait()`er; `wait_timeout(ms)` returns whether it is set.
  `clear()` resets it, so later waits block until the next `set()`.
- `Condition.new()` (or `Condition.with_lock(m)` over an existing `Mutex`):
  Python's `threading.Condition`. Holding the lock (`acquire()`, `release()`,
  or `with cond { ... }`), `wait()` releases it until another goroutine calls
  `notify(n = 1)` or `notify_all()`, then takes it back. `wait_timeout(ms)`
  returns false when the time ran out, and `wait_for(pred)` waits until
  `pred()` is true.
- `Barrier.new(parties)`: Python's `threading.Barrier`. `wait()` blocks until
  `parties` goroutines are waiting, then releases them all and returns each
  one's arrival index (0 to `parties - 1`); the barrier then resets for the
  next round.

```rust
from std.sync import Condition, Barrier, WaitGroup

fun main() {
    let cond = Condition.new()
    let items: list[int] = []
    let wg = WaitGroup.new()
    wg.add(1)
    spawn {
        with cond {
            cond.wait_for(() => len(items) > 0)
            print("got", items[0]) // got 42
        }
        wg.done()
    }
    with cond {
        items.push(42)
        cond.notify()
    }
    wg.wait()

    let bar = Barrier.new(2)
    wg.add(1)
    spawn {
        let _ = bar.wait()
        wg.done()
    }
    let _ = bar.wait()
    wg.wait()
    print("both passed the barrier")
}
```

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

## Tasks

`spawn` used as a value starts a goroutine and returns a `Task[T]` handle,
where `T` is what the goroutine returns. `spawn f(x)` evaluates `f` and `x`
where the `spawn` runs; `spawn { ... }` runs a block, which can `return` a
value.

- `join()` waits and returns the result. If the goroutine panicked, the
  panic is raised again in the caller.
- `try_join()` returns `Result[T, Panic]`; a `Panic` has the `message` and
  the `goroutine` id.
- `is_done()` reports whether it finished, without waiting.

A panic in a task ends only that goroutine (running its `defer`s first) and
waits in the handle. If nothing joins the task, the panic is reported when
the handle is collected or the program ends, with exit status 101. A panic
in a plain `spawn` statement still ends the program at once.

```rust
fun square(x: int) -> int = x * x

fun main() {
    let t = spawn square(12)
    let label = spawn {
        return "done"
    }
    print(t.join()) // 144
    print(label.join())

    let empty: list[int] = []
    let bad = spawn {
        return empty[3]
    }
    match bad.try_join() {
        case Ok(v) { print(v) }
        case Err(p) { print("task failed: ${p.message}") }
    }
}
```

`join_all(tasks)` joins a list of tasks in order.

## Worker pool

`Pool.new(n)` runs submitted functions on goroutines, at most `n` at a time,
like Python's `concurrent.futures.ThreadPoolExecutor`.

- `submit(f)` returns a `Task` (a future) to join for the result.
- `map(items, f)` applies `f` to every item on the pool and returns the
  results in order, raising the first panic after every call finished.
- `wait()` blocks until everything submitted has finished.

```rust
from std.sync import Pool

fun square(x: int) -> int = x * x

fun main() {
    let pool = Pool.new(4)
    let fut = pool.submit(() => square(9))
    print(fut.join()) // 81
    print(pool.map([1, 2, 3], square)) // [1, 4, 9]
}
```

## Contexts: cancellation and deadlines

A `Context` carries cancellation and a deadline down a call tree, like Go's
`context.Context`. `background()` is the root and is never cancelled.

- `ctx.with_cancel()` derives a child that `cancel()` ends.
- `ctx.with_timeout(ms)` derives a child that ends after `ms` milliseconds.
  A child never outlives its parent: cancelling a context cancels everything
  derived from it.
- `is_cancelled()`, `err()` (`None` while live, else an `Error` of kind
  `"cancelled"` or `"deadline"`), and `remaining_ms()` (`None` without a
  deadline).
- `done()` is a channel closed when the context ends; `Select.done(ctx)`
  waits on it next to other arms.
- `ctx.sleep(ms)` sleeps unless the context ends first and returns whether
  it slept the whole time.
- `recv_ctx(ctx, ch)`, `send_ctx(ctx, ch, value)`, and `join_ctx(ctx, task)`
  are the context-aware forms of receiving, sending, and joining.

```rust
from std.sync import background, channel, recv_ctx

fun main() {
    let ctx = background().with_timeout(20)
    let replies = channel[str]()
    match recv_ctx(ctx, replies) {
        case Ok(r) { print(r) }
        case Err(e) { print(e.kind) } // deadline
    }
}
```

## Catching a panic

### `catch_panic(f: fun() -> Unit) -> Option[str]`

Run `f` on a goroutine of its own and wait for it (a task with `try_join` does
the same and also returns a value). It returns `None` when `f`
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
