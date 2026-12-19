//! M:N green-thread scheduler and channels for compiled Raven programs.
//!
//! See `docs/specs/mn-scheduler.md` for the model. Goroutines are
//! `corosensei` coroutines multiplexed onto a pool of worker OS threads (one
//! per available core), so they run in parallel; the main thread is goroutine 0
//! and runs on its own stack. A goroutine yields at a full/empty channel, at an
//! explicit `raven_go_yield`, and when its body finishes. The scheduler state
//! is global behind a lock; a worker brackets each goroutine it runs with the
//! collector's running-state calls so a stop-the-world parks it at a safepoint.
//! The mark phase scans the saved root chain of every parked goroutine (running
//! goroutines' roots live in their worker's registered context) and every
//! buffered channel value (see `crate::gc`).

use crate::gc::{
    for_each_slot_in, install_root_chain, raven_gc_enter_running, raven_gc_exit_running,
    set_extra_roots_hook, take_root_chain, RootSlot, SavedRoots,
};
use crate::object::Closure;
use corosensei::{Coroutine, CoroutineResult, Yielder};
use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Condvar, LazyLock, Mutex};
use std::time::Duration;

/// Why a goroutine suspended back to the scheduler. Yielded by the
/// coroutine body to the resume loop.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Suspend {
    /// Voluntary yield; the goroutine stays ready and is re-queued.
    Yielded,
    /// Blocked on a channel; the goroutine must not be re-queued until a
    /// counterpart wakes it.
    Blocked,
    /// The body panicked under a panic guard; drop the goroutine without
    /// running the rest of its stack.
    Panicked,
}

/// The yielder a running goroutine uses to suspend back to the scheduler.
/// `corosensei` resumes a coroutine with `()` and the coroutine yields a
/// `Suspend`.
type GoYielder = Yielder<(), Suspend>;

/// A live goroutine: its suspended coroutine handle (None for the main
/// goroutine, which runs on the OS thread stack, and None once finished),
/// and its saved GC root chain while it is parked.
struct Goroutine {
    coro: Option<Coroutine<(), Suspend, ()>>,
    roots: SavedRoots,
    /// The closure this goroutine runs, kept as a root for the goroutine's
    /// whole life. The spawned closure (and its capture buffer) is otherwise
    /// referenced only as a raw integer address inside `coro`, so a collection
    /// between the spawn and the goroutine first running, or during its run,
    /// would free it and the values it captured. Null for goroutine 0 (main),
    /// which has no spawn closure.
    spawn_root: *mut u8,
    /// This goroutine's `corosensei` yielder, published by the coroutine body on
    /// its first run and stable for the goroutine's life (one closure call, one
    /// yielder reference). The worker republishes it into the per-thread
    /// `CURRENT_YIELDER` slot before each resume, so the slot is always written on
    /// the resuming thread. Republishing from inside the coroutine *after*
    /// `yielder.suspend()` instead is unsound: the coroutine can resume on a
    /// different worker than it suspended on, and the optimizer caches the
    /// thread-local base across the suspend (it assumes a function never changes
    /// threads), so the write lands in the old thread's slot and the new thread's
    /// slot stays stale, crashing the next suspend. Null until the first run, and
    /// for goroutine 0 (main), which suspends via a condvar, not a yielder.
    yielder: *const GoYielder,
    /// The panic guard this goroutine runs under (see `raven_panic_guard_arm`),
    /// 0 for none.
    panic_guard: i64,
    /// The REPL input (its panic guard) this goroutine was started by,
    /// directly or through other goroutines; 0 outside the REPL.
    input: i64,
    /// The task handle this goroutine completes (`let t = spawn ...`): a panic
    /// is recorded there and ends only this goroutine.
    task: Option<std::sync::Arc<crate::chan::ChanCore>>,
}

/// A channel: a bounded queue of pointer-width value slots plus the wait
/// lists of goroutine ids blocked on it.
struct Channel {
    cap: usize,
    queue: VecDeque<i64>,
    send_waiters: VecDeque<usize>,
    recv_waiters: VecDeque<usize>,
}

/// A wait group: an outstanding-work counter plus the ids waiting for it to
/// reach zero. `add` adjusts the count; the adjustment that brings it to zero
/// wakes every waiter. Mirrors Go's `sync.WaitGroup`.
struct WaitGroup {
    count: i64,
    waiters: Vec<usize>,
}

/// The scheduler state, held behind a global lock (see [`SCHED`]) so the main
/// thread and the worker pool share one ready queue and channel set.
struct Scheduler {
    goroutines: HashMap<usize, Goroutine>,
    ready: VecDeque<usize>,
    /// Goroutines (and main, id 0) that have committed to blocking on a channel:
    /// registered on a wait list and waiting to be woken. A waker removes the id
    /// here; the deadlock check counts these, and the worker that was resuming a
    /// since-woken goroutine re-queues it when it finds the id gone from here.
    blocked: HashSet<usize>,
    /// Goroutines a worker has claimed and is resuming, set atomically with the
    /// pop from `ready`. Lets the deadlock check tell "about to run" from
    /// "blocked", and keeps a claimed goroutine visible so a quiescence check or
    /// the test reset cannot clear it out from under its worker.
    running: HashSet<usize>,
    next_id: usize,
    channels: HashMap<i64, Channel>,
    next_chan: i64,
    wait_groups: HashMap<i64, WaitGroup>,
    next_wg: i64,
    /// A `select` set: the channel ids a goroutine is selecting over, built up
    /// by `raven_select_add` and consumed by `raven_select_recv`.
    select_sets: HashMap<i64, Vec<i64>>,
    next_select: i64,
    /// Set once the first goroutine is spawned. Until then the program is
    /// strictly non-concurrent and the worker pool is never started.
    started: bool,
    /// Timers and signal subscriptions that may still deliver into a channel.
    /// While any are pending, goroutines blocked on channels are waiting for
    /// them, not deadlocked.
    pending_wakers: usize,
    /// Set to ask the worker pool to exit. Used only by the test harness to
    /// drain workers between isolated scheduler tests; production never sets it
    /// (the process exits when main returns).
    shutdown: bool,
}

/// The global scheduler, shared by the main thread and (once it lands) the
/// worker pool. Holding a `Coroutine` whose closure captures a raw `env`
/// pointer makes `Scheduler` non-`Send`, but that pointer is a GC heap object
/// safe to touch from any thread and each coroutine is resumed by one thread at
/// a time, so sending the scheduler across threads is sound.
struct SchedState(Scheduler);
// SAFETY: see the comment above; the raw pointers inside are thread-safe heap
// objects and the scheduler serializes access to each coroutine.
unsafe impl Send for SchedState {}

static SCHED: LazyLock<Mutex<SchedState>> =
    LazyLock::new(|| Mutex::new(SchedState(Scheduler::new())));

/// Signaled when a goroutine becomes ready, so an idle worker wakes to run it.
static WORK_CV: Condvar = Condvar::new();

/// Signaled when the main goroutine is unblocked. Main cannot suspend a
/// coroutine, so it parks the main OS thread on this condvar instead.
static MAIN_CV: Condvar = Condvar::new();

/// Cleared when main is woken, so a parking main can spin on it briefly
/// before it sleeps on `MAIN_CV`. Only a hint: the `blocked` set decides.
static MAIN_PARKED: AtomicBool = AtomicBool::new(false);

/// Whether main sleeps on `MAIN_CV`, so a waker skips the notify otherwise.
/// Changed and read under the scheduler lock.
static MAIN_SLEEPING: AtomicBool = AtomicBool::new(false);

/// Whether the worker pool has been started (lazily, on the first spawn).
static POOL_STARTED: AtomicBool = AtomicBool::new(false);

pub(crate) fn pool_started() -> bool {
    POOL_STARTED.load(Ordering::Acquire)
}

/// Worker OS threads currently alive. Starts at [`worker_target`]; grows when a
/// worker blocks in a syscall (a replacement is spawned so the pool keeps
/// `worker_target` runnable threads) and shrinks as the extra workers go idle.
static LIVE_WORKERS: AtomicUsize = AtomicUsize::new(0);

/// Worker OS threads currently parked inside a blocking syscall (a `gc::blocking`
/// region). `LIVE_WORKERS - BLOCKED_WORKERS` is how many can still run goroutines.
static BLOCKED_WORKERS: AtomicUsize = AtomicUsize::new(0);

/// Workers asleep on `WORK_CV`, workers spinning for work before they sleep,
/// and the ready queue length as of its last change. Wakers skip the condvar
/// (a futex syscall even with no sleeper) when no worker is asleep or one is
/// already spinning and will find the work itself.
static IDLE_WORKERS: AtomicUsize = AtomicUsize::new(0);
static SPINNING_WORKERS: AtomicUsize = AtomicUsize::new(0);
static READY_LEN: AtomicUsize = AtomicUsize::new(0);

/// How long an idle worker spins before sleeping.
const SPIN: Duration = Duration::from_micros(50);

/// Queue `id` to run. Call with the scheduler lock held, then `notify_worker`.
fn push_ready(sched: &mut Scheduler, id: usize) {
    sched.ready.push_back(id);
    READY_LEN.store(sched.ready.len(), Ordering::SeqCst);
}

/// Wake a sleeping worker for newly queued work, unless a spinning worker
/// will pick it up.
fn notify_worker() {
    if SPINNING_WORKERS.load(Ordering::SeqCst) == 0 && IDLE_WORKERS.load(Ordering::SeqCst) > 0 {
        WORK_CV.notify_one();
    }
}

/// Hard ceiling on worker threads, so a flood of simultaneous blocking
/// connections degrades to queuing rather than spawning threads without bound.
const MAX_WORKERS: usize = 512;

/// How long an idle worker above the target stays before it retires.
const WORKER_LINGER: Duration = Duration::from_secs(2);

/// Goroutine stack size, corosensei's default.
const GOROUTINE_STACK: usize = 1024 * 1024;

/// The steady-state worker count: one per core, capped at [`MAX_WORKERS`] so the
/// initial pool also honors the ceiling on a host with more cores than the cap.
/// Cached after the first read so the idle loop does not query the OS each pass.
fn worker_target() -> usize {
    static TARGET: AtomicUsize = AtomicUsize::new(0);
    let cached = TARGET.load(Ordering::Relaxed);
    if cached != 0 {
        return cached;
    }
    let n = worker_count().min(MAX_WORKERS);
    TARGET.store(n, Ordering::Relaxed);
    n
}

/// Called when this thread is about to block in a syscall (via `gc::blocking`).
/// On a worker thread it spawns a replacement when blocking would drop the pool
/// below `worker_target` runnable threads, so goroutines queued behind blocked
/// I/O still make progress instead of starving the fixed pool. A no-op off a
/// worker thread (the main accept loop, a native caller), which holds no slot.
pub(crate) fn worker_block_begin() {
    if !IS_WORKER.with(|w| w.get()) {
        return;
    }
    let blocked = BLOCKED_WORKERS.fetch_add(1, Ordering::SeqCst) + 1;
    let live = LIVE_WORKERS.load(Ordering::SeqCst);
    if live.saturating_sub(blocked) < worker_target() && live < MAX_WORKERS {
        LIVE_WORKERS.fetch_add(1, Ordering::SeqCst);
        if spawn_worker() {
            WORK_CV.notify_one();
        } else {
            // Out of threads: block without a replacement.
            LIVE_WORKERS.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Called when this thread's blocking syscall returns. Pairs with
/// [`worker_block_begin`]; a no-op off a worker thread.
pub(crate) fn worker_block_end() {
    if IS_WORKER.with(|w| w.get()) {
        BLOCKED_WORKERS.fetch_sub(1, Ordering::SeqCst);
    }
}

thread_local! {
    /// Set on a worker thread so the blocking hook knows it holds a pool slot,
    /// and the idle loop knows it may retire when the pool is over target.
    static IS_WORKER: Cell<bool> = const { Cell::new(false) };

    /// The yielder of the coroutine this OS thread is currently running, so
    /// `suspend_current` can reach it. Per-thread because each worker runs a
    /// different goroutine; null when the thread is between goroutines or
    /// running the main goroutine (which suspends via a condvar, not a yielder).
    static CURRENT_YIELDER: Cell<*const GoYielder> = const { Cell::new(std::ptr::null()) };

    /// The goroutine id this OS thread is currently running. The main thread is
    /// always 0; a worker holds the id it resumed (and 0 while between
    /// goroutines). Replaces the single `Scheduler::current` now that several
    /// threads run goroutines at once.
    static CURRENT_GOROUTINE: Cell<usize> = const { Cell::new(0) };

    /// The value the most recent `raven_select_recv` took from the ready
    /// channel, fetched by the immediately following `raven_select_value`. The
    /// goroutine does not yield between the two calls, so no other goroutine
    /// running on this worker can overwrite it in between.
    static SELECT_VALUE: Cell<i64> = const { Cell::new(0) };
}

/// Run `f` with exclusive access to the scheduler. The lock is never held
/// across a coroutine resume or suspend (that would deadlock); callers take it
/// only for queue and channel bookkeeping.
/// Lock the scheduler. A panic that poisoned the lock already reported
/// itself; carrying on beats turning it into a second abort.
fn sched_lock() -> std::sync::MutexGuard<'static, SchedState> {
    SCHED.lock().unwrap_or_else(|e| e.into_inner())
}

fn timers_lock() -> std::sync::MutexGuard<'static, Timers> {
    TIMERS.lock().unwrap_or_else(|e| e.into_inner())
}

fn with_sched<R>(f: impl FnOnce(&mut Scheduler) -> R) -> R {
    let mut guard = sched_lock();
    f(&mut guard.0)
}

impl Drop for Scheduler {
    fn drop(&mut self) {
        // A goroutine still suspended at teardown (the program exited while
        // it was parked, which Go also abandons) holds a coroutine whose
        // stack has live `extern "C"` Raven frames. Dropping it would force
        // corosensei to unwind that stack, and unwinding through `extern
        // "C"` frames aborts. Leak the suspended coroutines instead; the OS
        // reclaims their stacks at process exit.
        for (_, g) in self.goroutines.drain() {
            if let Some(coro) = g.coro {
                std::mem::forget(coro);
            }
        }
    }
}

impl Scheduler {
    fn new() -> Self {
        let mut goroutines = HashMap::new();
        // Goroutine 0 is main, running on the OS thread stack with no
        // coroutine handle.
        goroutines.insert(
            0,
            Goroutine {
                coro: None,
                roots: (Vec::new(), Vec::new(), Vec::new(), std::ptr::null_mut()),
                spawn_root: std::ptr::null_mut(),
                yielder: std::ptr::null(),
                panic_guard: 0,
                input: 0,
                task: None,
            },
        );
        Scheduler {
            goroutines,
            ready: VecDeque::new(),
            blocked: HashSet::new(),
            running: HashSet::new(),
            next_id: 1,
            channels: HashMap::new(),
            next_chan: 1,
            wait_groups: HashMap::new(),
            next_wg: 1,
            select_sets: HashMap::new(),
            next_select: 1,
            started: false,
            pending_wakers: 0,
            shutdown: false,
        }
    }
}

/// Visitor for the collector: surface every parked goroutine's root chain as
/// roots.
///
/// Buffered channel values are deliberately not scanned. A channel carries
/// plain `Int` payloads (the `std/sync` Channel API is `Int`-typed), so handing
/// the collector the address of a queue slot made it read the integer value and
/// dereference it as an object pointer, writing GC bits into arbitrary memory.
/// If channels ever carry GC pointers, the queue will need a per-channel flag
/// and the scan reinstated only for those.
fn extra_roots(visit: &mut dyn FnMut(RootSlot)) {
    with_sched(|sched| {
        for g in sched.goroutines.values_mut() {
            // A running goroutine's saved chain is empty (taken into its worker's
            // registered context, scanned via the registry), so scanning it here
            // is a harmless no-op; a parked goroutine's saved chain is
            // authoritative. Either way, scan the saved chain.
            for_each_slot_in(&g.roots, visit);
            // The goroutine's own closure, rooted from spawn until it finishes.
            if !g.spawn_root.is_null() {
                visit(&mut g.spawn_root as *mut *mut u8);
            }
        }
    });
}

/// Spawn a goroutine running the closure `closure` (a `fun() -> Unit`).
///
/// Creates a coroutine with its own stack that, on first resume, calls
/// the closure through its function pointer and capture env, then returns.
/// The goroutine is queued ready; it does not run until the current
/// goroutine yields or blocks.
///
/// # Safety
///
/// `closure` must be a live `Closure` produced by `raven_closure_new`
/// whose lifted body is a `fun() -> Unit`.
#[no_mangle]
pub extern "C" fn raven_go_spawn(closure: *mut Closure) {
    if closure.is_null() {
        return;
    }
    let fn_ptr = unsafe { (*closure).fn_ptr };
    let env = unsafe { (*closure).captures };
    let fn_addr = fn_ptr as usize;
    let env_addr = env as usize;

    let stack = corosensei::stack::DefaultStack::new(GOROUTINE_STACK)
        .unwrap_or_else(|_| crate::fatal("out of memory allocating a goroutine stack"));
    let coro = Coroutine::with_stack(stack, move |yielder: &GoYielder, _input: ()| {
        // Publish this goroutine's yielder so its channel ops and `yield_now`
        // can suspend back to the scheduler. Set the per-thread slot for this
        // first run, and record the (stable) pointer in the goroutine so the
        // worker republishes it on the resuming thread before every later resume
        // (see `Goroutine::yielder`); the coroutine never writes the slot across
        // a suspend itself, where a thread migration would corrupt it.
        let yp = yielder as *const GoYielder;
        CURRENT_YIELDER.with(|y| y.set(yp));
        let gid = CURRENT_GOROUTINE.with(|c| c.get());
        with_sched(|sched| {
            if let Some(g) = sched.goroutines.get_mut(&gid) {
                g.yielder = yp;
            }
        });
        // The closure body is `extern "C" fn(env)`.
        // SAFETY: spawn's contract guarantees a `fun() -> Unit` lifted
        // body taking the capture env.
        let body: extern "C" fn(*mut u8) = unsafe { std::mem::transmute(fn_addr as *const u8) };
        // Return rather than suspend: dropping a suspended coroutine unwinds
        // its stack, which the musl build's unwinder cannot do.
        body(env_addr as *mut u8);
    });

    let parent = on_goroutine().then(|| CURRENT_GOROUTINE.with(|c| c.get()));
    with_sched(|sched| {
        if !sched.started {
            sched.started = true;
            set_extra_roots_hook(extra_roots);
        }
        let input = match parent {
            Some(p) => sched.goroutines.get(&p).map_or(0, |g| g.input),
            None => INPUT_ID.load(Ordering::Relaxed),
        };
        let id = sched.next_id;
        sched.next_id += 1;
        sched.goroutines.insert(
            id,
            Goroutine {
                coro: Some(coro),
                roots: (Vec::new(), Vec::new(), Vec::new(), std::ptr::null_mut()),
                // Root the closure so it and its captures survive until and
                // while the goroutine runs.
                spawn_root: closure as *mut u8,
                yielder: std::ptr::null(),
                panic_guard: 0,
                input,
                task: None,
            },
        );
        push_ready(sched, id);
    });
    // Start the worker pool on the first spawn, then wake a worker to run the
    // new goroutine (parallel with whatever the spawner does next).
    ensure_pool();
    notify_worker();
}

/// Number of worker OS threads: one per available core. Workers run goroutines
/// in parallel with the main thread; main is not a worker.
fn worker_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

/// Start the worker pool once, on the first spawn. Subsequent calls are a cheap
/// no-op. Workers run for the life of the process; the program exits when main
/// returns, which tears them down (matching the leak-on-exit of suspended
/// goroutines).
fn ensure_pool() {
    if POOL_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let n = worker_target();
    LIVE_WORKERS.store(n, Ordering::SeqCst);
    let mut started = 0;
    for _ in 0..n {
        if spawn_worker() {
            started += 1;
        }
    }
    if started == 0 {
        crate::fatal("could not start a goroutine worker thread");
    }
    LIVE_WORKERS.fetch_sub(n - started, Ordering::SeqCst);
}

/// Start a worker thread, reporting failure instead of panicking across the
/// C ABI.
fn spawn_worker() -> bool {
    std::thread::Builder::new().spawn(worker_loop).is_ok()
}

/// Whether every live goroutine (including main) is blocked with nothing ready
/// or running: a deadlock, reported as Go does.
fn is_deadlocked(sched: &Scheduler) -> bool {
    sched.ready.is_empty()
        && sched.running.is_empty()
        && sched.pending_wakers == 0
        && sched.blocked.len() == sched.goroutines.len()
}

/// A worker thread: pull a ready goroutine and run it to its next suspension,
/// forever. Parks on `WORK_CV` when nothing is ready.
fn worker_loop() {
    IS_WORKER.with(|w| w.set(true));
    let mut next: Option<usize> = None;
    loop {
        let id = if let Some(id) = next.take() {
            id
        } else {
            let mut guard = sched_lock();
            let mut idle_since: Option<std::time::Instant> = None;
            let mut spun = false;
            loop {
                if guard.0.shutdown {
                    LIVE_WORKERS.fetch_sub(1, Ordering::SeqCst);
                    return;
                }
                if let Some(id) = guard.0.ready.pop_front() {
                    READY_LEN.store(guard.0.ready.len(), Ordering::SeqCst);
                    // More work is waiting: pass the wakeup on, since a waker
                    // that saw this worker spinning did not notify anyone.
                    if !guard.0.ready.is_empty() && IDLE_WORKERS.load(Ordering::SeqCst) > 0 {
                        WORK_CV.notify_one();
                    }
                    // Claim it into `running` under the same lock as the pop, so
                    // it is never momentarily invisible (in neither `ready` nor
                    // `running`); otherwise a quiescence check or the test reset
                    // could clear the scheduler out from under this worker and
                    // its `expect("live goroutine")` would panic, leaving a
                    // phantom in-Raman thread that hangs every later collection.
                    guard.0.running.insert(id);
                    break id;
                }
                if is_deadlocked(&guard.0) {
                    drop(guard);
                    deadlock_panic();
                }
                // Retire only when there are more *runnable* workers than the
                // target, so the pool shrinks back after a burst of blocking I/O
                // without killing the spares that cover workers still blocked in
                // syscalls (counting total here would drop runnable capacity to
                // zero whenever many workers are parked in I/O). The wait is timed
                // so an idle extra re-checks and exits even when no work wakes it.
                // An extra waits out `WORKER_LINGER` before retiring, so the
                // next blocking call reuses it instead of spawning a thread;
                // retiring at once made a busy server create and destroy a
                // thread for nearly every socket or database call.
                let live = LIVE_WORKERS.load(Ordering::SeqCst);
                let blocked = BLOCKED_WORKERS.load(Ordering::SeqCst);
                if live.saturating_sub(blocked) > worker_target() {
                    let since = *idle_since.get_or_insert_with(std::time::Instant::now);
                    if since.elapsed() >= WORKER_LINGER {
                        LIVE_WORKERS.fetch_sub(1, Ordering::SeqCst);
                        return;
                    }
                } else {
                    idle_since = None;
                }
                // Spin briefly first: under load, work usually arrives within
                // microseconds, and a spinning worker saves the waker a futex
                // wake and itself a sleep. Re-check under the lock afterwards.
                if !spun && SPINNING_WORKERS.load(Ordering::SeqCst) < (worker_target() / 2).max(1) {
                    spun = true;
                    SPINNING_WORKERS.fetch_add(1, Ordering::SeqCst);
                    drop(guard);
                    let start = std::time::Instant::now();
                    while READY_LEN.load(Ordering::SeqCst) == 0 && start.elapsed() < SPIN {
                        for _ in 0..64 {
                            std::hint::spin_loop();
                        }
                    }
                    SPINNING_WORKERS.fetch_sub(1, Ordering::SeqCst);
                    guard = sched_lock();
                    continue;
                }
                IDLE_WORKERS.fetch_add(1, Ordering::SeqCst);
                guard = WORK_CV
                    .wait_timeout(guard, Duration::from_millis(500))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                IDLE_WORKERS.fetch_sub(1, Ordering::SeqCst);
                spun = false;
            }
        };
        next = run_goroutine(id);
    }
}

/// Take the next ready goroutine for this worker, as the idle loop would.
fn claim_ready(sched: &mut Scheduler) -> Option<usize> {
    if sched.shutdown {
        return None;
    }
    let id = sched.ready.pop_front()?;
    READY_LEN.store(sched.ready.len(), Ordering::SeqCst);
    if !sched.ready.is_empty() && IDLE_WORKERS.load(Ordering::SeqCst) > 0 {
        WORK_CV.notify_one();
    }
    sched.running.insert(id);
    Some(id)
}

/// Resume goroutine `id` to its next suspension on this worker thread.
///
/// The collector's running-state brackets the whole body, including the GC
/// root-chain hand-off, so a stop-the-world that another thread starts waits for
/// this worker to reach a safepoint inside `resume` (or to leave the running
/// state) rather than scanning a half-moved root chain. Concretely: `id` is
/// marked `running` and its saved chain installed into this worker's registered
/// context while in the running state, so a collection then sees the live roots
/// via the registry; on the way out the chain is saved and `id` cleared from
/// `running` before leaving the running state, so a collection then sees them
/// via `extra_roots`. The brief in-between windows are covered because the
/// collector waits for this in-Raman worker to park, and it only parks once the
/// chain is in place.
///
/// Returns the next goroutine this worker claimed on the way out, so a
/// goroutine woken just before this one parked runs here without another
/// round through the scheduler lock.
fn run_goroutine(id: usize) -> Option<usize> {
    CURRENT_GOROUTINE.with(|c| c.set(id));
    raven_gc_enter_running();
    // Take this goroutine's saved roots (leaving its saved chain empty) and
    // install them as this worker's live context. `id` was already claimed into
    // `running` by the worker loop. Taking the chain under the lock means a
    // concurrent `extra_roots` sees the chain either full (not yet taken, and it
    // marks it) or empty (taken; the live roots are in this worker's registered
    // context, or in transit while this in-Raman worker has not yet parked, so
    // the collector is still waiting for it).
    let (saved, mut coro, yielder) = with_sched(|sched| {
        let g = sched.goroutines.get_mut(&id).expect("live goroutine");
        (
            std::mem::take(&mut g.roots),
            g.coro.take().expect("coroutine handle"),
            g.yielder,
        )
    });
    install_root_chain(saved);
    // Republish the yielder into this worker's per-thread slot before resuming,
    // so a goroutine that suspended on another worker finds its slot correct on
    // this one. Null on the very first run, where the coroutine body sets the
    // slot itself. See `Goroutine::yielder`.
    if !yielder.is_null() {
        CURRENT_YIELDER.with(|y| y.set(yielder));
    }
    let result = coro.resume(());
    // Save this goroutine's live roots and clear `running` before leaving the
    // running state, so once the collector may proceed the saved chain is
    // authoritative again.
    let live = take_root_chain();
    if let CoroutineResult::Yield(Suspend::Panicked) = result {
        // The chain points into the abandoned stack; drop it before the stack.
        drop(live);
        with_sched(|sched| {
            sched.goroutines.remove(&id);
            sched.running.remove(&id);
        });
        // SAFETY: the stack holds only Raven frames, which own nothing that
        // needs Drop, and runtime frames that at worst leak a small buffer
        // (see `isolate_panic`). Resetting frees it without unwinding through
        // `extern "C"` frames, which would abort.
        unsafe { coro.force_reset() };
        drop(coro);
        raven_gc_exit_running();
        CURRENT_GOROUTINE.with(|c| c.set(0));
        return None;
    }
    let next = with_sched(|sched| {
        if let Some(g) = sched.goroutines.get_mut(&id) {
            g.coro = Some(coro);
            g.roots = live;
        }
        sched.running.remove(&id);
        match result {
            CoroutineResult::Yield(Suspend::Yielded) => {
                push_ready(sched, id);
                notify_worker();
            }
            CoroutineResult::Yield(Suspend::Blocked) => {
                // The goroutine committed to blocking (it is in `blocked` and on
                // a channel wait list). But a waker may have removed it from
                // `blocked` while we were still resuming it (it could not be
                // re-queued then, because we held its coroutine). If so, re-queue
                // it now; otherwise leave it genuinely parked.
                if !sched.blocked.contains(&id) {
                    push_ready(sched, id);
                    notify_worker();
                }
            }
            CoroutineResult::Return(()) => {
                sched.goroutines.remove(&id);
            }
            CoroutineResult::Yield(Suspend::Panicked) => unreachable!(),
        }
        claim_ready(sched)
    });
    raven_gc_exit_running();
    CURRENT_GOROUTINE.with(|c| c.set(0));
    next
}

/// Suspend the running goroutine back to the scheduler with `reason`.
///
/// For a coroutine goroutine this calls its yielder. The main goroutine
/// (id 0) has no yielder; it instead drives the scheduler loop directly
/// and returns when it is runnable again, so this is only ever called
/// from a non-main goroutine's body.
fn suspend_current(reason: Suspend) {
    let yielder = CURRENT_YIELDER.with(|y| y.get());
    assert!(
        !yielder.is_null(),
        "suspend_current called with no running coroutine"
    );
    // SAFETY: `yielder` points to the live yielder of the running
    // coroutine, valid for the duration of the body.
    let yielder = unsafe { &*yielder };
    yielder.suspend(reason);
    // Do not republish the slot here. On resume this body may be running on a
    // different worker than it suspended on, and writing the thread-local across
    // the suspend can land in the wrong thread's slot (the optimizer treats the
    // TLS base as thread-constant within a function). The worker republishes the
    // slot on the resuming thread before each resume instead (see `run_goroutine`
    // and `Goroutine::yielder`).
}

/// Cooperative yield point. A spawned goroutine yields its worker to another
/// ready goroutine. From main it is a hint only: goroutines already run in
/// parallel on the worker pool, so main need not step aside for them.
#[no_mangle]
pub extern "C" fn raven_go_yield() {
    if CURRENT_GOROUTINE.with(|c| c.get()) == 0 {
        std::thread::yield_now();
    } else {
        suspend_current(Suspend::Yielded);
    }
}

/// Park the calling goroutine, which has already, under one scheduler lock,
/// registered on a channel wait list and inserted itself into `blocked`. A
/// spawned goroutine suspends its coroutine so the worker runs something else;
/// main, which has no coroutine, parks the OS thread on `MAIN_CV`. Returns once
/// a counterpart has woken it (removed it from `blocked`).
fn park_current(me: usize) {
    if me == 0 {
        // Leave the running set while main is parked: it is not running compiled
        // Raven, so a worker's collection must not wait for it to reach a
        // safepoint (it never would, and the collection would deadlock). Main's
        // roots stay scannable through its registered context, which is stable
        // while it sits in the wait. A blocked goroutine's worker does the same
        // (it exit_running's after the suspend). Only if this thread is actually
        // in-Raven, though: a compiled `main` is, but the Rust test harness
        // thread that drives the scheduler is not, and must not exit a set it
        // never entered. Re-enter on wake, which parks if a collection is running.
        let was_running = crate::gc::thread_in_running();
        if was_running {
            raven_gc_exit_running();
        }
        // A counterpart that answers within microseconds (a channel ping-pong)
        // is caught by spinning, which saves a sleep and a wake on the condvar.
        MAIN_PARKED.store(true, Ordering::SeqCst);
        let start = std::time::Instant::now();
        while MAIN_PARKED.load(Ordering::SeqCst) && start.elapsed() < SPIN {
            for _ in 0..64 {
                std::hint::spin_loop();
            }
        }
        {
            let mut guard = sched_lock();
            // Committing main to block may complete a deadlock. A waker may also
            // have already cleared the block in the gap since registration, in
            // which case the predicate is false and main does not wait (no lost
            // wakeup).
            // Re-check after every wake: a timer or signal subscription ending
            // can turn a wait into a deadlock.
            while guard.0.blocked.contains(&0) {
                if is_deadlocked(&guard.0) {
                    drop(guard);
                    deadlock_panic();
                }
                MAIN_SLEEPING.store(true, Ordering::SeqCst);
                guard = MAIN_CV.wait(guard).unwrap_or_else(|e| e.into_inner());
                MAIN_SLEEPING.store(false, Ordering::SeqCst);
            }
        }
        if was_running {
            raven_gc_enter_running();
        }
    } else {
        suspend_current(Suspend::Blocked);
    }
}

/// Wake goroutine `id` (called without the scheduler lock held): clear its block
/// and make it runnable. If it is still being resumed by a worker, leave the
/// re-queue to that worker (we must not touch its coroutine); otherwise re-queue
/// it and nudge a worker, or signal main's condvar. A no-op if `id` was already
/// woken, which keeps two counterparts from double-waking it.
fn wake(id: usize) {
    let mut guard = sched_lock();
    wake_locked(&mut guard.0, id);
}

/// Wake `id` with the scheduler lock already held. A goroutine that is itself
/// about to commit to blocking must wake its counterpart this way, in the same
/// critical section that registers and blocks it, so there is never an
/// observable moment where both it and the counterpart sit in `blocked` at once;
/// a concurrent deadlock check in that window would misread it as a real
/// deadlock. Notifying a condvar while the lock is held is fine: the waiter
/// re-tests its predicate on wake.
fn wake_locked(sched: &mut Scheduler, id: usize) {
    if !sched.blocked.remove(&id) {
        return;
    }
    if id == 0 {
        MAIN_PARKED.store(false, Ordering::SeqCst);
        if MAIN_SLEEPING.load(Ordering::SeqCst) {
            MAIN_CV.notify_one();
        }
    } else if sched.running.contains(&id) {
        // Still on a worker; that worker re-queues it when it sees `!blocked`.
    } else {
        if !sched.ready.contains(&id) {
            push_ready(sched, id);
        }
        notify_worker();
    }
}

/// Whether the caller is a spawned goroutine, which can park for socket
/// readiness and free its worker. Out of line because callers loop across a
/// park and may resume on another worker.
#[inline(never)]
pub(crate) fn on_goroutine() -> bool {
    CURRENT_GOROUTINE.with(|c| c.get()) != 0 && !CURRENT_YIELDER.with(|y| y.get()).is_null()
}

/// Park the current goroutine until `wake_io`. `register` runs under the
/// scheduler lock with the goroutine's id; it records the waiter and returns
/// false to skip parking (readiness already moved on). The goroutine counts as
/// a pending waker meanwhile, so idle I/O is not mistaken for a deadlock.
#[inline(never)]
pub(crate) fn park_io(register: impl FnOnce(usize) -> bool) -> bool {
    let me = CURRENT_GOROUTINE.with(|c| c.get());
    {
        let mut guard = sched_lock();
        if !register(me) {
            return false;
        }
        guard.0.blocked.insert(me);
        guard.0.pending_wakers += 1;
    }
    park_current(me);
    true
}

/// Wake several `park_io` goroutines under one scheduler lock.
pub(crate) fn wake_io_batch(ids: &[usize]) {
    if ids.is_empty() {
        return;
    }
    let mut guard = sched_lock();
    for &id in ids {
        if guard.0.blocked.contains(&id) {
            guard.0.pending_wakers = guard.0.pending_wakers.saturating_sub(1);
        }
        wake_locked(&mut guard.0, id);
    }
}

// ----- panic guards -----

/// What a panic guard knows: the wait group to release when its goroutine
/// panics, and the panic message once it has.
struct PanicGuard {
    wait_group: i64,
    message: Option<std::string::String>,
    /// Set once the wait group is released, so a panic raised by a deferred
    /// call while an earlier panic unwinds does not release it twice.
    released: bool,
}

static PANIC_GUARDS: LazyLock<Mutex<(i64, HashMap<i64, PanicGuard>)>> =
    LazyLock::new(|| Mutex::new((1, HashMap::new())));

/// Create a panic guard that lowers wait group `wait_group` by one when the
/// goroutine armed with it panics. Returns the guard id.
#[no_mangle]
pub extern "C" fn raven_panic_guard_new(wait_group: i64) -> i64 {
    let mut guards = PANIC_GUARDS.lock().unwrap();
    let id = guards.0;
    guards.0 += 1;
    guards.1.insert(
        id,
        PanicGuard {
            wait_group,
            message: None,
            released: false,
        },
    );
    id
}

/// Arm guard `id` on the calling goroutine: a later Raven panic on it ends only
/// this goroutine (see `isolate_panic`). A no-op on the main goroutine, which
/// has no coroutine to drop.
#[no_mangle]
pub extern "C" fn raven_panic_guard_arm(id: i64) {
    if !on_goroutine() {
        return;
    }
    let me = CURRENT_GOROUTINE.with(|c| c.get());
    with_sched(|sched| {
        if let Some(g) = sched.goroutines.get_mut(&me) {
            g.panic_guard = id;
        }
    });
}

/// Whether the goroutine guarded by `id` panicked.
#[no_mangle]
pub extern "C" fn raven_panic_guard_panicked(id: i64) -> bool {
    PANIC_GUARDS
        .lock()
        .unwrap()
        .1
        .get(&id)
        .is_some_and(|g| g.message.is_some())
}

/// The panic message recorded by guard `id`, or "".
#[no_mangle]
pub extern "C" fn raven_panic_guard_message(id: i64) -> *mut crate::object::String {
    let msg = PANIC_GUARDS
        .lock()
        .unwrap()
        .1
        .get(&id)
        .and_then(|g| g.message.clone())
        .unwrap_or_default();
    crate::object::raven_string_from_bytes(msg.as_ptr(), msg.len())
}

/// Release guard `id`.
#[no_mangle]
pub extern "C" fn raven_panic_guard_free(id: i64) {
    PANIC_GUARDS.lock().unwrap().1.remove(&id);
}

/// End the current goroutine for a Raven panic with `msg` when it runs under a
/// panic guard; returns only when it does not, so the caller exits the process
/// as before.
///
/// The goroutine's open defers run first (so a `defer mu.unlock()` still
/// releases its lock), then the message is recorded, the guard's wait group is
/// released, and the coroutine suspends for good; the worker drops its stack
/// without unwinding. A panic inside one of those defers replaces the message,
/// as in Go, and the defers not yet run still run.
///
/// Sound because `raven_panic` is only called from compiled Raven code, which
/// keeps no Rust values with destructors on the stack. The runtime frames that
/// can sit between the guard and the panic are the coroutine entry (nothing to
/// drop) and `raven_defer_run_frame`, whose popped frame `Vec` then leaks.
/// Locks held by the dropped frames other than through `defer` stay held.
#[inline(never)]
pub(crate) fn isolate_panic(msg: &str) {
    if !on_goroutine() {
        return;
    }
    let me = CURRENT_GOROUTINE.with(|c| c.get());
    let (guard, task) = with_sched(|sched| {
        sched
            .goroutines
            .get(&me)
            .map_or((0, None), |g| (g.panic_guard, g.task.clone()))
    });
    if let Some(task) = task {
        crate::chan::task_panicked(&task, msg);
        drop(task);
        crate::gc::run_all_defer_frames();
        finish_task_panic();
        return;
    }
    if guard == 0 {
        return;
    }
    // Copy the message before the defers run: it may live in a GC string that
    // their allocations could collect.
    {
        let mut guards = PANIC_GUARDS.lock().unwrap();
        match guards.1.get_mut(&guard) {
            Some(g) => g.message = Some(msg.to_string()),
            None => return,
        }
    }
    // A deferred call may park and resume on another worker, so nothing after
    // this point may reuse a thread-local address computed above.
    crate::gc::run_all_defer_frames();
    finish_panic(guard);
}

#[inline(never)]
fn finish_task_panic() {
    let me = CURRENT_GOROUTINE.with(|c| c.get());
    let task = with_sched(|sched| sched.goroutines.get_mut(&me).and_then(|g| g.task.take()));
    if let Some(task) = task {
        crate::chan::task_done(&task);
    }
    suspend_current(Suspend::Panicked);
    unreachable!("a panicked goroutine was resumed");
}

/// Run the calling goroutine as `task`; see `crate::chan::raven_task_arm`.
#[inline(never)]
pub(crate) fn arm_task(task: std::sync::Arc<crate::chan::ChanCore>) {
    if !on_goroutine() {
        return;
    }
    let me = CURRENT_GOROUTINE.with(|c| c.get());
    with_sched(|sched| {
        if let Some(g) = sched.goroutines.get_mut(&me) {
            g.task = Some(task);
        }
    });
}

#[inline(never)]
pub(crate) fn disarm_task() {
    let me = CURRENT_GOROUTINE.with(|c| c.get());
    let task = with_sched(|sched| sched.goroutines.get_mut(&me).and_then(|g| g.task.take()));
    drop(task);
}

/// The calling goroutine's id (0 for main). Out of line because callers loop
/// across a park and may resume on another worker.
#[inline(never)]
pub(crate) fn current_id() -> usize {
    CURRENT_GOROUTINE.with(|c| c.get())
}

/// Wake each of `ids` under one scheduler lock.
pub(crate) fn wake_ids(ids: &[usize]) {
    if ids.is_empty() {
        return;
    }
    let mut guard = sched_lock();
    for &id in ids {
        wake_locked(&mut guard.0, id);
    }
}

/// Commit the caller to blocking; `park` then waits for a `wake_ids`.
pub(crate) fn block_current(me: usize) {
    with_sched(|sched| {
        sched.blocked.insert(me);
    });
}

#[inline(never)]
pub(crate) fn park(me: usize) {
    park_current(me);
}

#[inline(never)]
fn finish_panic(guard: i64) {
    let wait_group = {
        let mut guards = PANIC_GUARDS.lock().unwrap();
        match guards.1.get_mut(&guard) {
            Some(g) if !g.released => {
                g.released = true;
                g.wait_group
            }
            _ => 0,
        }
    };
    if wait_group != 0 {
        raven_waitgroup_add(wait_group, -1);
    }
    suspend_current(Suspend::Panicked);
    unreachable!("a panicked goroutine was resumed");
}

/// Report an all-goroutines-blocked deadlock and exit, matching Go.
fn deadlock_panic() -> ! {
    eprintln!("raven panic: all goroutines are blocked: deadlock");
    std::process::exit(101);
}

/// A send or receive named a channel id with no registered channel (a freed or
/// invalid handle). Report and exit rather than busy-spinning on a receive or
/// silently dropping a send.
fn unknown_channel_panic(id: i64) -> ! {
    eprintln!(
        "raven panic: operation on unknown channel {id} (it may have been freed or never created)"
    );
    std::process::exit(101);
}

// ----- semaphores -----

/// A counting semaphore behind `std.sync`'s `Mutex` and `Semaphore`. Taking
/// and returning a permit is one atomic operation when nobody waits; the
/// scheduler lock is only taken to park a goroutine or to hand a permit to a
/// parked one.
pub(crate) struct Sema {
    permits: AtomicI64,
    /// Goroutines registered to wait, counted before they enqueue so a
    /// release never misses one (see `release`).
    waiting: AtomicI64,
    /// Parked goroutine ids, touched only under the scheduler lock.
    queue: std::cell::UnsafeCell<VecDeque<usize>>,
}

// SAFETY: `queue` is only accessed with the scheduler lock held.
unsafe impl Sync for Sema {}

impl Sema {
    pub(crate) fn new(permits: i64) -> Sema {
        Sema {
            permits: AtomicI64::new(permits),
            waiting: AtomicI64::new(0),
            queue: std::cell::UnsafeCell::new(VecDeque::new()),
        }
    }

    pub(crate) fn try_acquire(&self) -> bool {
        let mut n = self.permits.load(Ordering::Relaxed);
        while n > 0 {
            match self
                .permits
                .compare_exchange_weak(n, n - 1, Ordering::Acquire, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(cur) => n = cur,
            }
        }
        false
    }

    /// Return a permit. The permit is published before `waiting` is read and
    /// a waiter counts itself before it reads `permits`, both sequentially
    /// consistent, so either the waiter sees the permit or this sees the
    /// waiter and hands the permit over.
    pub(crate) fn release(&self) {
        self.permits.fetch_add(1, Ordering::SeqCst);
        if self.waiting.load(Ordering::SeqCst) > 0 {
            self.hand_off();
        }
    }

    #[cold]
    fn hand_off(&self) {
        let mut guard = sched_lock();
        // SAFETY: the scheduler lock is held.
        let queue = unsafe { &mut *self.queue.get() };
        if queue.is_empty() || !self.try_acquire() {
            return;
        }
        let id = queue.pop_front().expect("checked non-empty");
        self.waiting.fetch_sub(1, Ordering::SeqCst);
        wake_locked(&mut guard.0, id);
    }
}

/// Wait for a permit of `sema`. On wake the permit has already been taken on
/// this goroutine's behalf.
#[inline(never)]
pub(crate) fn sema_acquire_slow(sema: &Sema) {
    let me = CURRENT_GOROUTINE.with(|c| c.get());
    {
        let mut guard = sched_lock();
        sema.waiting.fetch_add(1, Ordering::SeqCst);
        if sema.try_acquire() {
            sema.waiting.fetch_sub(1, Ordering::SeqCst);
            return;
        }
        // SAFETY: the scheduler lock is held.
        unsafe { &mut *sema.queue.get() }.push_back(me);
        guard.0.blocked.insert(me);
    }
    park_current(me);
}

/// Drop the scheduler entries of channels and wait groups whose owning
/// objects were collected.
fn drop_released(sched: &mut Scheduler) {
    for (kind, id) in crate::object::resource::take_released() {
        if crate::object::resource::is_channel_kind(kind) {
            sched.channels.remove(&id);
        } else {
            sched.wait_groups.remove(&id);
        }
    }
}

// ----- channels -----

/// Create a channel with capacity `cap` and return its id. `cap == 0` is
/// an unbuffered rendezvous channel.
fn make_channel(cap: usize) -> i64 {
    with_sched(|sched| {
        drop_released(sched);
        let id = sched.next_chan;
        sched.next_chan += 1;
        sched.channels.insert(
            id,
            Channel {
                cap,
                queue: VecDeque::new(),
                send_waiters: VecDeque::new(),
                recv_waiters: VecDeque::new(),
            },
        );
        id
    })
}

/// Create an unbuffered channel, returning its id.
#[no_mangle]
pub extern "C" fn raven_channel_new() -> i64 {
    make_channel(0)
}

/// Create a buffered channel of capacity `cap` (clamped to at least 0),
/// returning its id.
#[no_mangle]
pub extern "C" fn raven_channel_new_buffered(cap: i64) -> i64 {
    make_channel(cap.max(0) as usize)
}

/// Whether the channel `id`'s queue can accept one more value right now.
fn can_send_now(sched: &Scheduler, id: i64) -> bool {
    match sched.channels.get(&id) {
        Some(ch) => {
            if ch.cap == 0 {
                // Unbuffered: a true rendezvous. A send proceeds only when a
                // receiver is already waiting to take the value directly, so a
                // send with no receiver blocks rather than buffering one value.
                // The deposit below pops exactly one of these waiters, keeping
                // each send paired with one receiver.
                !ch.recv_waiters.is_empty()
            } else {
                ch.queue.len() < ch.cap
            }
        }
        None => false,
    }
}

/// Send `value` on channel `id`, blocking until the channel can accept it.
///
/// A buffered channel blocks only when the buffer is full. An unbuffered
/// channel hands one value at a time: the sender blocks while a previously
/// sent value still waits to be received, so a sender never runs more than
/// one value ahead of its receiver.
#[no_mangle]
pub extern "C" fn raven_channel_send(id: i64, value: i64) {
    let me = CURRENT_GOROUTINE.with(|c| c.get());
    loop {
        // Check the slot and act in one lock so a receiver freeing a slot cannot
        // slip between the check and the register (a lost wakeup) or let two
        // senders both deposit past the bound.
        let waiter = with_sched(|sched| {
            if !sched.channels.contains_key(&id) {
                unknown_channel_panic(id);
            }
            if can_send_now(sched, id) {
                return match sched.channels.get_mut(&id) {
                    Some(ch) => {
                        ch.queue.push_back(value);
                        Some(ch.recv_waiters.pop_front())
                    }
                    None => Some(None),
                };
            }
            // Full: register on the send wait list and commit to blocking,
            // atomically, then park below.
            if let Some(ch) = sched.channels.get_mut(&id) {
                ch.send_waiters.push_back(me);
            }
            sched.blocked.insert(me);
            None
        });
        match waiter {
            Some(recv) => {
                if let Some(w) = recv {
                    wake(w);
                }
                return;
            }
            None => {
                park_current(me);
                with_sched(|sched| {
                    if let Some(ch) = sched.channels.get_mut(&id) {
                        ch.send_waiters.retain(|&w| w != me);
                    }
                });
            }
        }
    }
}

/// Receive a value from channel `id`, blocking until one is available.
#[no_mangle]
pub extern "C" fn raven_channel_recv(id: i64) -> i64 {
    let me = CURRENT_GOROUTINE.with(|c| c.get());
    loop {
        // Take a value, or register-and-commit, in one lock (same lost-wakeup
        // reasoning as send). Taking a value or finding none frees/needs a
        // sender, so wake one either way so it can deposit into the slot.
        enum Recv {
            Got(i64, Option<usize>),
            Block,
        }
        let outcome = with_sched(|sched| {
            let Some(ch) = sched.channels.get_mut(&id) else {
                unknown_channel_panic(id);
            };
            if let Some(v) = ch.queue.pop_front() {
                return Recv::Got(v, ch.send_waiters.pop_front());
            }
            let sender = ch.send_waiters.pop_front();
            ch.recv_waiters.push_back(me);
            // Wake the sender under this same lock, before committing `me` to
            // block, so the two are never both in `blocked` for a concurrent
            // deadlock check to misread.
            if let Some(snd) = sender {
                wake_locked(sched, snd);
            }
            sched.blocked.insert(me);
            Recv::Block
        });
        match outcome {
            Recv::Got(v, sender) => {
                if let Some(snd) = sender {
                    wake(snd);
                }
                return v;
            }
            Recv::Block => {
                park_current(me);
                with_sched(|sched| {
                    if let Some(ch) = sched.channels.get_mut(&id) {
                        ch.recv_waiters.retain(|&w| w != me);
                    }
                });
            }
        }
    }
}

// ----- wait groups -----

/// Create a wait group with a zero counter, returning its id.
#[no_mangle]
pub extern "C" fn raven_waitgroup_new() -> i64 {
    with_sched(|sched| {
        drop_released(sched);
        let id = sched.next_wg;
        sched.next_wg += 1;
        sched.wait_groups.insert(
            id,
            WaitGroup {
                count: 0,
                waiters: Vec::new(),
            },
        );
        id
    })
}

/// Adjust wait group `id`'s counter by `delta` (negative for `done`). When the
/// counter reaches zero, every waiter is woken.
#[no_mangle]
pub extern "C" fn raven_waitgroup_add(id: i64, delta: i64) {
    let woken = with_sched(|sched| match sched.wait_groups.get_mut(&id) {
        Some(wg) => {
            // Saturate at zero: a `done` past zero must not drive the count
            // negative, or a later `add` would bring it back to zero and let a
            // waiter that should still block return early. The add itself also
            // saturates so a huge delta cannot overflow i64 (which aborts the
            // debug runtime, or wraps negative and falsely completes the group).
            wg.count = wg.count.saturating_add(delta).max(0);
            if wg.count <= 0 {
                std::mem::take(&mut wg.waiters)
            } else {
                Vec::new()
            }
        }
        None => Vec::new(),
    });
    for w in woken {
        wake(w);
    }
}

/// Block until wait group `id`'s counter is zero, returning at once if it
/// already is. The waiter registers under the lock before parking (no lost
/// wakeup) and the deadlock check counts it like a channel waiter.
#[no_mangle]
pub extern "C" fn raven_waitgroup_wait(id: i64) {
    let me = CURRENT_GOROUTINE.with(|c| c.get());
    loop {
        let blocked = with_sched(|sched| {
            let should_block = match sched.wait_groups.get_mut(&id) {
                Some(wg) if wg.count > 0 => {
                    wg.waiters.push(me);
                    true
                }
                _ => false,
            };
            if should_block {
                sched.blocked.insert(me);
            }
            should_block
        });
        if !blocked {
            return;
        }
        park_current(me);
    }
}

/// Sleep the caller for `ms` milliseconds (a non-positive duration returns at
/// once). A goroutine parks on a timer, so its worker runs other goroutines.
/// Main sleeps its thread outside the collector's running set.
#[no_mangle]
pub extern "C" fn raven_sleep_millis(ms: i64) {
    if ms <= 0 {
        return;
    }
    // A goroutine parks on a timer so its worker runs other goroutines.
    if CURRENT_GOROUTINE.with(|c| c.get()) != 0 {
        let timer = raven_timer_after(ms);
        raven_channel_recv(timer);
        raven_channel_free(timer);
        return;
    }
    let was = crate::gc::block_begin();
    std::thread::sleep(std::time::Duration::from_millis(ms as u64));
    crate::gc::block_end(was);
}

// ----- select -----

/// Begin a select set (the channels to wait on), returning its id. Add channels
/// with `raven_select_add`, then block on it with `raven_select_recv`.
#[no_mangle]
pub extern "C" fn raven_select_new() -> i64 {
    with_sched(|sched| {
        let id = sched.next_select;
        sched.next_select += 1;
        sched.select_sets.insert(id, Vec::new());
        id
    })
}

/// Add channel `chan_id` to select set `set_id` (its index in the set is the
/// order added).
#[no_mangle]
pub extern "C" fn raven_select_add(set_id: i64, chan_id: i64) {
    with_sched(|sched| {
        if let Some(set) = sched.select_sets.get_mut(&set_id) {
            set.push(chan_id);
        }
    });
}

/// Block until one of select set `set_id`'s channels has a value, then take it,
/// stash it for `raven_select_value`, and return the index of that channel in
/// the set. Returns -1 if the set is unknown or empty. Ties go to the
/// lowest index.
#[no_mangle]
pub extern "C" fn raven_select_recv(set_id: i64) -> i64 {
    let me = CURRENT_GOROUTINE.with(|c| c.get());
    loop {
        enum Outcome {
            Empty,
            // index, value, sender to wake, other receivers to wake.
            Got(i64, i64, Option<usize>, Vec<usize>),
            Block,
        }
        let outcome = with_sched(|sched| {
            let ids = match sched.select_sets.get(&set_id) {
                Some(ids) => ids.clone(),
                None => return Outcome::Empty,
            };
            if ids.is_empty() {
                return Outcome::Empty;
            }
            // A select over a channel that does not exist would otherwise be
            // silently skipped and could block forever; report it instead.
            for &cid in &ids {
                if !sched.channels.contains_key(&cid) {
                    unknown_channel_panic(cid);
                }
            }
            // Clear any registration from a previous iteration so re-registering
            // below cannot duplicate this waiter on a channel's list.
            for &cid in &ids {
                if let Some(ch) = sched.channels.get_mut(&cid) {
                    ch.recv_waiters.retain(|&w| w != me);
                }
            }
            // Take from the first channel that has a value, waking one of its
            // blocked senders so it can refill the freed slot. A deposit on a
            // channel popped and woke this selecting goroutine, so by consuming
            // a different channel this select would otherwise discard that
            // wakeup and strand a receiver parked behind it. So for every other
            // channel that still holds a value, hand its next receiver the
            // wakeup that was consumed here.
            let mut taken: Option<(i64, i64, Option<usize>)> = None;
            let mut wake_receivers = Vec::new();
            for (i, &cid) in ids.iter().enumerate() {
                if let Some(ch) = sched.channels.get_mut(&cid) {
                    if taken.is_none() {
                        if let Some(v) = ch.queue.pop_front() {
                            let sender = ch.send_waiters.pop_front();
                            taken = Some((i as i64, v, sender));
                        }
                    } else if !ch.queue.is_empty() {
                        if let Some(w) = ch.recv_waiters.pop_front() {
                            wake_receivers.push(w);
                        }
                    }
                }
            }
            if let Some((index, value, sender)) = taken {
                return Outcome::Got(index, value, sender, wake_receivers);
            }
            // None ready: register on every channel's recv list and commit to
            // blocking. Wake one blocked sender per channel so an unbuffered
            // sender, which proceeds only once a receiver is waiting, can now
            // rendezvous with this receiver instead of deadlocking. Wake them
            // under this same lock, before committing `me` to block, so the two
            // are never both in `blocked` for a deadlock check to misread.
            let mut wake_senders = Vec::new();
            for &cid in &ids {
                if let Some(ch) = sched.channels.get_mut(&cid) {
                    ch.recv_waiters.push_back(me);
                    if let Some(snd) = ch.send_waiters.pop_front() {
                        wake_senders.push(snd);
                    }
                }
            }
            for snd in wake_senders {
                wake_locked(sched, snd);
            }
            sched.blocked.insert(me);
            Outcome::Block
        });
        match outcome {
            Outcome::Empty => return -1,
            Outcome::Block => {
                park_current(me);
            }
            Outcome::Got(index, value, sender, receivers) => {
                if let Some(snd) = sender {
                    wake(snd);
                }
                // Re-issue the wakeup this select consumed to the receivers
                // parked on the other channels that still hold a value.
                for r in receivers {
                    wake(r);
                }
                set_select_value(value);
                return index;
            }
        }
    }
}

/// Out of line because `raven_select_recv` loops across a park and may
/// resume on another worker.
#[inline(never)]
fn set_select_value(value: i64) {
    SELECT_VALUE.with(|c| c.set(value));
}

/// The value taken by the most recent `raven_select_recv` on this thread.
#[no_mangle]
pub extern "C" fn raven_select_value() -> i64 {
    SELECT_VALUE.with(|c| c.get())
}

/// Discard select set `set_id`.
#[no_mangle]
pub extern "C" fn raven_select_free(set_id: i64) {
    with_sched(|sched| {
        sched.select_sets.remove(&set_id);
    });
}

/// Free a channel's registry entry. The id becomes invalid; a later operation
/// on it panics (see `unknown_channel_panic`). Free only when no goroutine is
/// still using the channel.
#[no_mangle]
pub extern "C" fn raven_channel_free(id: i64) {
    with_sched(|sched| {
        sched.channels.remove(&id);
    });
}

/// Free a wait group's registry entry.
#[no_mangle]
pub extern "C" fn raven_waitgroup_free(id: i64) {
    with_sched(|sched| {
        sched.wait_groups.remove(&id);
    });
}

// ----- timers and signals -----

/// Deposit `value` on channel `id` from outside any goroutine (the timer or
/// signal thread) and wake one receiver. A full channel drops the value, as a
/// Go ticker drops ticks nobody read. `release` ends one pending waker.
fn deliver(id: i64, value: i64, release: bool) {
    let mut guard = sched_lock();
    let sched = &mut guard.0;
    if release {
        sched.pending_wakers = sched.pending_wakers.saturating_sub(1);
    }
    let waiter = match sched.channels.get_mut(&id) {
        Some(ch) if ch.queue.len() < ch.cap.max(1) => {
            ch.queue.push_back(value);
            ch.recv_waiters.pop_front()
        }
        _ => None,
    };
    if let Some(w) = waiter {
        wake_locked(sched, w);
    } else if release && is_deadlocked(sched) {
        // The last pending waker is gone and everything is blocked: wake main
        // and the workers so the deadlock check runs and reports it.
        MAIN_CV.notify_one();
        WORK_CV.notify_all();
    }
}

struct TimerEntry {
    due: std::time::Instant,
    seq: u64,
    chan: i64,
    period: Option<Duration>,
    /// A `std.sync` channel to fill (or close, when `close` is nonzero)
    /// instead of `chan`.
    core: Option<std::sync::Arc<crate::chan::ChanCore>>,
    close: i64,
}

impl PartialEq for TimerEntry {
    fn eq(&self, other: &Self) -> bool {
        (self.due, self.seq) == (other.due, other.seq)
    }
}
impl Eq for TimerEntry {}
impl PartialOrd for TimerEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for TimerEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Reversed so the max-heap pops the earliest deadline.
        (other.due, other.seq).cmp(&(self.due, self.seq))
    }
}

struct Timers {
    heap: std::collections::BinaryHeap<TimerEntry>,
    seq: u64,
    started: bool,
}

static TIMERS: LazyLock<Mutex<Timers>> = LazyLock::new(|| {
    Mutex::new(Timers {
        heap: std::collections::BinaryHeap::new(),
        seq: 0,
        started: false,
    })
});
static TIMER_CV: Condvar = Condvar::new();

fn timer_loop() {
    let mut timers = timers_lock();
    loop {
        let now = std::time::Instant::now();
        match timers.heap.peek().map(|e| e.due) {
            None => timers = TIMER_CV.wait(timers).unwrap_or_else(|e| e.into_inner()),
            Some(due) if due > now => {
                timers = TIMER_CV
                    .wait_timeout(timers, due - now)
                    .unwrap_or_else(|e| e.into_inner())
                    .0
            }
            Some(_) => {
                let entry = timers.heap.pop().unwrap();
                if let Some(period) = entry.period {
                    let seq = timers.seq;
                    timers.seq += 1;
                    timers.heap.push(TimerEntry {
                        due: entry.due + period,
                        seq,
                        chan: entry.chan,
                        period: entry.period,
                        core: entry.core.clone(),
                        close: entry.close,
                    });
                }
                drop(timers);
                match &entry.core {
                    Some(core) => {
                        if entry.close != 0 {
                            crate::chan::close_core(core, entry.close);
                        } else {
                            crate::chan::deliver_core(core);
                        }
                        if entry.period.is_none() {
                            release_waker();
                        }
                    }
                    None => deliver(entry.chan, 1, entry.period.is_none()),
                }
                timers = timers_lock();
            }
        }
    }
}

fn add_timer(ms: i64, periodic: bool) -> i64 {
    let ms = ms.max(i64::from(periodic)) as u64;
    let chan = make_channel(1);
    with_sched(|sched| sched.pending_wakers += 1);
    let mut timers = timers_lock();
    if !timers.started {
        timers.started = true;
        std::thread::Builder::new()
            .name("raven-timers".into())
            .spawn(timer_loop)
            .expect("start the timer thread");
    }
    let seq = timers.seq;
    timers.seq += 1;
    let period = Duration::from_millis(ms);
    timers.heap.push(TimerEntry {
        due: std::time::Instant::now() + period,
        seq,
        chan,
        period: periodic.then_some(period),
        core: None,
        close: 0,
    });
    TIMER_CV.notify_one();
    chan
}

/// A pending waker ended (a one-shot timer fired). If that leaves every
/// goroutine blocked, wake main and the workers so the deadlock check runs.
fn release_waker() {
    let mut guard = sched_lock();
    let sched = &mut guard.0;
    sched.pending_wakers = sched.pending_wakers.saturating_sub(1);
    if is_deadlocked(sched) {
        MAIN_CV.notify_one();
        WORK_CV.notify_all();
    }
}

/// Fill `core` after `ms` milliseconds (every `ms` when `periodic`), or close
/// it with reason `close` when that is nonzero.
pub(crate) fn add_core_timer(
    ms: i64,
    periodic: bool,
    core: std::sync::Arc<crate::chan::ChanCore>,
    close: i64,
) {
    let ms = ms.max(i64::from(periodic)) as u64;
    with_sched(|sched| sched.pending_wakers += 1);
    let mut timers = timers_lock();
    if !timers.started {
        timers.started = true;
        std::thread::Builder::new()
            .name("raven-timers".into())
            .spawn(timer_loop)
            .expect("start the timer thread");
    }
    let seq = timers.seq;
    timers.seq += 1;
    let period = Duration::from_millis(ms);
    timers.heap.push(TimerEntry {
        due: std::time::Instant::now() + period,
        seq,
        chan: 0,
        period: periodic.then_some(period),
        core: Some(core),
        close,
    });
    TIMER_CV.notify_one();
}

/// Remove the timers that target `core`. Returns whether any was pending.
pub(crate) fn stop_core_timers(core: *const crate::chan::ChanCore) -> bool {
    let removed = {
        let mut timers = timers_lock();
        let before = timers.heap.len();
        timers.heap.retain(|e| match &e.core {
            Some(c) => !std::ptr::eq(std::sync::Arc::as_ptr(c), core),
            None => true,
        });
        before - timers.heap.len()
    };
    if removed > 0 {
        with_sched(|sched| sched.pending_wakers = sched.pending_wakers.saturating_sub(removed));
    }
    removed > 0
}

/// A channel that receives one value after `ms` milliseconds.
#[no_mangle]
pub extern "C" fn raven_timer_after(ms: i64) -> i64 {
    add_timer(ms, false)
}

/// A channel that receives a value every `ms` milliseconds (at least 1) until
/// stopped. Ticks nobody reads are dropped.
#[no_mangle]
pub extern "C" fn raven_timer_ticker(ms: i64) -> i64 {
    add_timer(ms, true)
}

/// Stop the timer or ticker delivering to `chan`. Returns false if it had
/// already fired (a one-shot timer) or was stopped before.
#[no_mangle]
pub extern "C" fn raven_timer_stop(chan: i64) -> bool {
    let removed = {
        let mut timers = timers_lock();
        let before = timers.heap.len();
        timers.heap.retain(|e| e.core.is_some() || e.chan != chan);
        before - timers.heap.len()
    };
    if removed > 0 {
        with_sched(|sched| sched.pending_wakers = sched.pending_wakers.saturating_sub(removed));
    }
    removed > 0
}

static SIGNAL_SUBS: Mutex<Vec<std::sync::Arc<crate::chan::ChanCore>>> = Mutex::new(Vec::new());
static SIGNAL_HANDLER: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Set by the REPL: a stop request nobody subscribed to interrupts the
/// running input instead of ending the process.
static REPL_INTERRUPTS: AtomicBool = AtomicBool::new(false);
/// The panic guard of the REPL input that is running, or 0. Held while an
/// interrupt is published, so one cannot land after its input ended.
static INPUT_GUARD: Mutex<i64> = Mutex::new(0);
/// The same guard, read without the lock when a goroutine is spawned.
static INPUT_ID: AtomicI64 = AtomicI64::new(0);
static INPUT_PANICKED: AtomicBool = AtomicBool::new(false);

fn input_guard() -> std::sync::MutexGuard<'static, i64> {
    INPUT_GUARD.lock().unwrap_or_else(|e| e.into_inner())
}

/// Hand a stop request to every subscription, or end the process with code
/// 130 when there is none.
fn deliver_stop_request() {
    let subs = SIGNAL_SUBS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if subs.is_empty() {
        if REPL_INTERRUPTS.load(Ordering::SeqCst) {
            let input = input_guard();
            if *input != 0 {
                crate::stw::RAVEN_GC_STOP_PENDING
                    .fetch_or(crate::stw::STOP_INTERRUPT, Ordering::SeqCst);
                return;
            }
        }
        std::process::exit(130);
    }
    for core in subs {
        crate::chan::deliver_core(&core);
    }
}

/// Make Ctrl+C interrupt the REPL's input (see `take_interrupt`). Returns
/// false if the handler cannot be set.
#[no_mangle]
pub extern "C" fn raven_repl_interrupts() -> bool {
    REPL_INTERRUPTS.store(true, Ordering::SeqCst);
    raven_signal_install()
}

/// A pending interrupt is the poll flag's interrupt bit, so the two can
/// never disagree.
fn interrupt_pending() -> bool {
    crate::stw::RAVEN_GC_STOP_PENDING.load(Ordering::Relaxed) & crate::stw::STOP_INTERRUPT != 0
}

/// The REPL's input starts running under panic guard `guard`; a Ctrl+C
/// now interrupts it instead of ending the process.
#[no_mangle]
pub extern "C" fn raven_repl_input_begin(guard: i64) {
    let mut input = input_guard();
    INPUT_PANICKED.store(false, Ordering::SeqCst);
    clear_interrupt();
    *input = guard;
    INPUT_ID.store(guard, Ordering::Relaxed);
}

/// The REPL's input finished, after a panic or not.
#[no_mangle]
pub extern "C" fn raven_repl_input_end(panicked: bool) {
    let mut input = input_guard();
    *input = 0;
    INPUT_ID.store(0, Ordering::Relaxed);
    clear_interrupt();
    INPUT_PANICKED.store(panicked, Ordering::SeqCst);
}

/// Whether the last REPL input panicked.
#[no_mangle]
pub extern "C" fn raven_repl_input_panicked() -> bool {
    INPUT_PANICKED.load(Ordering::SeqCst)
}

/// Forget a pending interrupt; returns whether there was one.
fn clear_interrupt() -> bool {
    crate::stw::RAVEN_GC_STOP_PENDING.fetch_and(!crate::stw::STOP_INTERRUPT, Ordering::SeqCst)
        & crate::stw::STOP_INTERRUPT
        != 0
}

/// At a compiled-code safepoint: when a Ctrl+C is pending, end this
/// goroutine with a panic if the running REPL input started it (itself, or
/// a `catch_panic` it waits on) and a panic guard covers it.
pub(crate) fn take_interrupt() {
    if !interrupt_pending() || !on_goroutine() {
        return;
    }
    let me = CURRENT_GOROUTINE.with(|c| c.get());
    let (guard, owner) = with_sched(|sched| {
        sched
            .goroutines
            .get(&me)
            .map_or((0, 0), |g| (g.panic_guard, g.input))
    });
    let take = {
        let input = input_guard();
        *input != 0 && guard != 0 && owner == *input && clear_interrupt()
    };
    if take {
        crate::fatal("KeyboardInterrupt");
    }
}

/// Install the stop-request handler once. Returns false if it cannot be set.
#[no_mangle]
pub extern "C" fn raven_signal_install() -> bool {
    *SIGNAL_HANDLER.get_or_init(|| ctrlc::set_handler(deliver_stop_request).is_ok())
}

/// A channel that receives a value each time the process is asked to stop
/// (Ctrl+C, SIGINT, SIGTERM, or a console close on Windows). While any
/// subscription exists, those requests no longer end the process; the
/// program decides when to exit. Call `raven_signal_install` first.
#[no_mangle]
pub extern "C" fn raven_signal_subscribe() -> *mut crate::object::resource::Resource {
    let r = crate::chan::raven_chan_new(8);
    with_sched(|sched| sched.pending_wakers += 1);
    SIGNAL_SUBS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(crate::chan::core_arc(r));
    r
}

/// End a subscription from `raven_signal_subscribe`. When none remain, a stop
/// request ends the process again.
#[no_mangle]
pub extern "C" fn raven_signal_unsubscribe(chan: *const crate::object::resource::Resource) {
    let core = crate::chan::core_arc(chan);
    let removed = {
        let mut subs = SIGNAL_SUBS.lock().unwrap_or_else(|e| e.into_inner());
        let before = subs.len();
        subs.retain(|c| !std::sync::Arc::ptr_eq(c, &core));
        before - subs.len()
    };
    if removed > 0 {
        with_sched(|sched| sched.pending_wakers = sched.pending_wakers.saturating_sub(removed));
    }
}

/// Act as if the process had been asked to stop.
#[no_mangle]
pub extern "C" fn raven_signal_raise() {
    deliver_stop_request();
}

/// Nanoseconds since the first call, from a clock that never goes backward.
#[no_mangle]
pub extern "C" fn raven_time_monotonic_nanos() -> i64 {
    static START: LazyLock<std::time::Instant> = LazyLock::new(std::time::Instant::now);
    START.elapsed().as_nanos() as i64
}

/// A new atomic integer cell holding `value`. Free it with `raven_atomic_free`.
#[no_mangle]
pub extern "C" fn raven_atomic_new(value: i64) -> i64 {
    Box::into_raw(Box::new(std::sync::atomic::AtomicI64::new(value))) as i64
}

fn atomic(cell: i64) -> &'static std::sync::atomic::AtomicI64 {
    // SAFETY: `cell` came from raven_atomic_new and has not been freed.
    unsafe { &*(cell as *const std::sync::atomic::AtomicI64) }
}

#[no_mangle]
pub extern "C" fn raven_atomic_load(cell: i64) -> i64 {
    atomic(cell).load(Ordering::SeqCst)
}

#[no_mangle]
pub extern "C" fn raven_atomic_store(cell: i64, value: i64) {
    atomic(cell).store(value, Ordering::SeqCst)
}

/// Add `delta` and return the new value.
#[no_mangle]
pub extern "C" fn raven_atomic_add(cell: i64, delta: i64) -> i64 {
    atomic(cell)
        .fetch_add(delta, Ordering::SeqCst)
        .wrapping_add(delta)
}

/// Set to `new` if the value is `expected`; returns whether it was.
#[no_mangle]
pub extern "C" fn raven_atomic_cas(cell: i64, expected: i64, new: i64) -> bool {
    atomic(cell)
        .compare_exchange(expected, new, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

/// Store `value` and return the previous value.
#[no_mangle]
pub extern "C" fn raven_atomic_swap(cell: i64, value: i64) -> i64 {
    atomic(cell).swap(value, Ordering::SeqCst)
}

#[no_mangle]
pub extern "C" fn raven_atomic_free(cell: i64) {
    if cell != 0 {
        // SAFETY: as for `atomic`; the cell is not used again.
        drop(unsafe { Box::from_raw(cell as *mut std::sync::atomic::AtomicI64) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serializes the scheduler tests and resets the now-global scheduler
    /// between them. The scheduler is shared by all OS threads (it is global so
    /// the future worker pool can share it), so sibling tests running in
    /// parallel would corrupt each other's goroutines; the lock isolates them
    /// and the reset gives each a fresh scheduler. The body still runs on its
    /// own thread so its shadow stack and per-thread yielder start clean.
    static SCHED_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn isolated(body: impl FnOnce() + Send + 'static) {
        let guard = SCHED_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // The worker pool is global and persists across tests. Wait for the
        // previous test's goroutines to drain (nothing ready, nothing being
        // resumed) before resetting, or a worker mid-resume would find its
        // goroutine gone. Quiescence is reached because every parent-process
        // test completes its goroutines.
        loop {
            let quiet = with_sched(|s| s.ready.is_empty() && s.running.is_empty());
            if quiet {
                break;
            }
            std::thread::yield_now();
        }
        with_sched(|sched| *sched = Scheduler::new());
        std::thread::spawn(body).join().unwrap();
        drop(guard);
    }

    #[test]
    fn buffered_channel_send_recv_in_one_goroutine() {
        isolated(|| {
            let ch = raven_channel_new_buffered(4);
            raven_channel_send(ch, 10);
            raven_channel_send(ch, 20);
            assert_eq!(raven_channel_recv(ch), 10);
            assert_eq!(raven_channel_recv(ch), 20);
        });
    }

    // A goroutine body reads its capture env: the first slot is the
    // channel id, the second (when present) is a value to send.
    extern "C" fn producer_body(env: *mut u8) {
        let ch = unsafe { *(env as *const i64) };
        for i in 1..=5 {
            raven_channel_send(ch, i);
        }
    }

    /// Spawn a goroutine whose closure captures `slots` inline as the env.
    fn spawn_with_env(body: extern "C" fn(*mut u8), slots: &[i64]) {
        let size = (slots.len() * 8).max(8) as u32;
        let closure = crate::object::raven_closure_new(body as *const u8, size, 8, 0, 0);
        unsafe {
            let caps = crate::object::raven_closure_captures(closure) as *mut i64;
            for (i, &v) in slots.iter().enumerate() {
                caps.add(i).write(v);
            }
        }
        raven_go_spawn(closure);
    }

    extern "C" fn panicking_body(env: *mut u8) {
        let guard = unsafe { *(env as *const i64) };
        raven_panic_guard_arm(guard);
        let msg = "index out of bounds";
        crate::raven_panic(msg.as_ptr(), msg.len());
    }

    #[test]
    fn a_guarded_panic_ends_only_its_goroutine() {
        isolated(|| {
            for _ in 0..3 {
                let wg = raven_waitgroup_new();
                raven_waitgroup_add(wg, 1);
                let guard = raven_panic_guard_new(wg);
                spawn_with_env(panicking_body, &[guard]);
                raven_waitgroup_wait(wg);
                assert!(raven_panic_guard_panicked(guard));
                let msg = raven_panic_guard_message(guard);
                let len = crate::object::raven_string_len(msg) as usize;
                let bytes = unsafe {
                    std::slice::from_raw_parts(crate::object::raven_string_bytes(msg), len)
                };
                assert_eq!(bytes, b"index out of bounds");
                raven_panic_guard_free(guard);
                raven_waitgroup_free(wg);
            }
            while with_sched(|s| s.goroutines.len()) > 1 {
                std::thread::yield_now();
            }
        });
    }

    #[test]
    fn producer_consumer_over_unbuffered_channel() {
        isolated(|| {
            let ch = raven_channel_new();
            spawn_with_env(producer_body, &[ch]);
            let mut sum = 0;
            for _ in 0..5 {
                sum += raven_channel_recv(ch);
            }
            assert_eq!(sum, 15);
        });
    }

    extern "C" fn fanin_body(env: *mut u8) {
        let pair = env as *const i64;
        let ch = unsafe { *pair };
        let val = unsafe { *pair.add(1) };
        raven_channel_send(ch, val);
    }

    #[test]
    fn fan_in_three_goroutines() {
        isolated(|| {
            let ch = raven_channel_new();
            for v in [3i64, 5, 7] {
                spawn_with_env(fanin_body, &[ch, v]);
            }
            let mut sum = 0;
            for _ in 0..3 {
                sum += raven_channel_recv(ch);
            }
            assert_eq!(sum, 15);
        });
    }

    // A goroutine that allocates a GC string, roots it on its own
    // shadow-stack frame, signals main, then blocks. While it is parked
    // the string is reachable only through the parked goroutine's saved
    // root chain. env slots: [ready_chan, go_chan].
    extern "C" fn gc_holder_body(env: *mut u8) {
        let p = env as *const i64;
        let ready = unsafe { *p };
        let go = unsafe { *p.add(1) };
        // Allocate a GC string and keep it rooted in a frame for the rest
        // of the body, exactly as compiled code would.
        let mut s = crate::object::raven_string_new(16);
        // The GC pointer lives in the `s` slot; the frame's root array holds
        // the *address* of that slot, and the collector dereferences it to
        // read the live pointer, exactly as compiled code emits.
        let mut roots: [*mut *mut u8; 1] = [&mut s as *mut _ as *mut *mut u8];
        crate::gc::raven_gc_enter_frame(roots.as_mut_ptr() as *mut *mut u8, 1);
        // Tell main we have allocated and are about to block. Send a plain
        // sentinel, not the pointer, so the string is reachable ONLY
        // through this parked goroutine's saved root chain (not through a
        // channel buffer), making this a clean test of parked-chain
        // scanning.
        raven_channel_send(ready, 1);
        // Block until main has run a collection and lets us continue.
        let _ = raven_channel_recv(go);
        // The string must still be live here: read its header tag.
        let tag = unsafe { (*s).header.tag };
        crate::gc::raven_gc_leave_frame();
        raven_channel_send(ready, tag as i64);
    }

    #[test]
    fn gc_scans_parked_goroutine_roots() {
        isolated(|| {
            let ready = raven_channel_new_buffered(2);
            let go = raven_channel_new_buffered(1);
            spawn_with_env(gc_holder_body, &[ready, go]);
            // Drive the goroutine until it has allocated and parked: it
            // sends a sentinel on `ready`, then blocks on `go`.
            assert_eq!(raven_channel_recv(ready), 1);
            // Force a collection while the goroutine is parked. The string it
            // allocated is reachable only through the parked goroutine's saved
            // root chain (surfaced by `extra_roots`). We assert survival through
            // the goroutine's own report below rather than a live-object count:
            // under the M:N model the goroutine allocates on its worker's
            // per-thread heap, not this (main) thread's, so a count here would
            // not see it.
            crate::gc::raven_gc_collect();
            // Let the goroutine resume; it reads its string's header (which
            // would be freed memory if the parked chain were not scanned)
            // and reports the tag. A correct scan reports TAG_STRING.
            raven_channel_send(go, 0);
            let reported = raven_channel_recv(ready);
            assert_eq!(reported as u32, crate::object::TAG_STRING);
        });
    }

    // Like gc_holder_body but it writes distinct marker bytes into its
    // string and reports them back so main can verify the buffer is intact,
    // not merely that the header tag survived. env: [ready_chan, go_chan].
    extern "C" fn gc_marker_body(env: *mut u8) {
        let p = env as *const i64;
        let ready = unsafe { *p };
        let go = unsafe { *p.add(1) };
        let mut s = crate::object::raven_string_new(8);
        // SAFETY: write 8 marker bytes 0..8 into the owned buffer.
        unsafe {
            let bytes = crate::object::raven_string_bytes(s) as *mut u8;
            for i in 0..8u8 {
                bytes.add(i as usize).write(i.wrapping_mul(3));
            }
            (*s).header.len = 8;
        }
        let mut roots: [*mut *mut u8; 1] = [&mut s as *mut _ as *mut *mut u8];
        crate::gc::raven_gc_enter_frame(roots.as_mut_ptr() as *mut *mut u8, 1);
        raven_channel_send(ready, 1);
        let _ = raven_channel_recv(go);
        // Sum the marker bytes through the surviving buffer. A freed or
        // corrupted buffer would not sum to the expected value.
        let mut sum = 0i64;
        for i in 0..8usize {
            sum += crate::object::raven_string_byte_at(s, i) as i64;
        }
        crate::gc::raven_gc_leave_frame();
        raven_channel_send(ready, sum);
    }

    #[test]
    fn parked_goroutine_string_survives_heavy_allocation() {
        isolated(|| {
            let ready = raven_channel_new_buffered(2);
            let go = raven_channel_new_buffered(1);
            spawn_with_env(gc_marker_body, &[ready, go]);
            assert_eq!(raven_channel_recv(ready), 1);
            // Allocate heavily and collect repeatedly while the goroutine is
            // parked. Its string is reachable only through the parked
            // goroutine's saved root chain.
            for i in 0..30_000usize {
                let _garbage = crate::object::raven_string_new(16);
                if i % 256 == 0 {
                    crate::gc::raven_gc_collect();
                }
            }
            crate::gc::raven_gc_collect();
            raven_channel_send(go, 0);
            // Expected sum of i*3 for i in 0..8 = 3 * (0+1+...+7) = 84.
            let expected: i64 = (0..8i64).map(|i| (i * 3) & 0xFF).sum();
            assert_eq!(raven_channel_recv(ready), expected);
        });
    }

    // Body that blocks forever on an empty channel, never woken.
    extern "C" fn blocker_body(env: *mut u8) {
        let ch = unsafe { *(env as *const i64) };
        let _ = raven_channel_recv(ch);
    }

    #[test]
    fn all_goroutines_blocked_is_a_deadlock() {
        // The deadlock path exits the process, so run it in a child: this
        // test re-execs the test binary with a trigger env var. The child
        // spawns a goroutine that blocks on an empty channel and then main
        // blocks on a second empty channel, so every goroutine is parked.
        if std::env::var("RAVEN_SCHED_DEADLOCK_CHILD").is_ok() {
            let go_ch = raven_channel_new();
            spawn_with_env(blocker_body, &[go_ch]);
            let main_ch = raven_channel_new();
            // Main blocks with no sender anywhere: deadlock, exit 101.
            let _ = raven_channel_recv(main_ch);
            // Unreachable on a correct deadlock detector.
            std::process::exit(0);
        }
        let exe = std::env::current_exe().expect("test exe path");
        let status = std::process::Command::new(exe)
            .args([
                "sched::tests::all_goroutines_blocked_is_a_deadlock",
                "--exact",
                "--nocapture",
            ])
            .env("RAVEN_SCHED_DEADLOCK_CHILD", "1")
            .output()
            .expect("spawn child");
        // The child must exit 101 (the deadlock panic code), not 0.
        assert_eq!(
            status.status.code(),
            Some(101),
            "expected deadlock exit 101, got {:?}; stderr: {}",
            status.status.code(),
            String::from_utf8_lossy(&status.stderr)
        );
        assert!(
            String::from_utf8_lossy(&status.stderr).contains("deadlock"),
            "expected a deadlock diagnostic on stderr"
        );
    }
}
