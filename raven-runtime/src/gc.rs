//! Stop-the-world, tracing mark-and-sweep garbage collector for compiled
//! Raven programs with parallel mutators.
//!
//! The collector finds its roots through a shadow stack the code
//! generator maintains: a runtime-owned stack of the addresses of the
//! stack slots that currently hold live GC pointers. Codegen registers
//! a frame's root array on entry and unregisters it on exit. See
//! `docs/specs/gc.md` for the full design and the ABI contract.
//!
//! Each worker owns an allocation list and shadow stack. A process-wide root
//! registry and stop-the-world coordinator park parallel Raven mutators at
//! safepoints before a collection scans every thread and parked goroutine.
//! The initiating thread then sweeps only its own allocation list; globally
//! unique mark epochs keep cross-thread marking sound.

use crate::object::structval::{STRUCT_FIELDS_OFFSET, STRUCT_FIELD_SLOT};
use crate::object::{
    free_object_buffers, object_body_layout, Closure, List, Map, ObjectHeader, Set, TAG_BOX,
    TAG_CLOSURE, TAG_LIST, TAG_MAP, TAG_SET, TAG_STRUCT,
};
use crate::object::{MapEntry, SetEntry, BOX_PAYLOAD_OFFSET};
use crate::raven_dealloc;
use crate::roots::{for_each_chain_slot, FrameRec, RootContext, RootRegistry};
use crate::stw::StopTheWorld;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Mutex;

/// Registry of every live thread's shadow-stack [`RootContext`]. A collection
/// scans every registered context, so an object one thread holds survives a
/// collection another thread triggers (the basis for sharing objects across the
/// OS-thread pool). A single-threaded program registers exactly one context, so
/// the scan is the same set of roots as the old thread-local walk.
static ROOT_REGISTRY: RootRegistry = RootRegistry::new();

/// Coordinates the stop-the-world pause. A collection parks every other
/// in-Raven thread at a safepoint and waits for in-native shadow-stack
/// mutations to drain before it reads the registry, so the cross-thread scan is
/// never a race. Single-threaded programs never wait.
static COORDINATOR: StopTheWorld = StopTheWorld::new();

thread_local! {
    /// This thread's shadow-stack context, owned here and registered in
    /// [`ROOT_REGISTRY`] for the thread's lifetime. Created on first GC touch
    /// and deregistered on thread exit.
    static LOCAL_ROOTS: LocalRoots = LocalRoots::register();

    /// True while this thread is running compiled Raven (it called
    /// `raven_gc_enter_running` and not yet the matching exit). A collection
    /// triggered here must leave the running set before stopping the world, so
    /// it does not wait for itself; the Rust test harness never sets this.
    static IN_RAVEN: Cell<bool> = const { Cell::new(false) };
}

/// Mark the calling OS thread as running compiled Raven. The back end emits a
/// call at program entry, and the scheduler will call it around each dispatched
/// goroutine. Pairs with [`raven_gc_exit_running`].
#[no_mangle]
pub extern "C" fn raven_gc_enter_running() {
    COORDINATOR.enter_running();
    IN_RAVEN.with(|r| r.set(true));
}

/// Mark the calling OS thread as no longer running compiled Raven (it is
/// blocking or exiting). A collection no longer waits for it.
#[no_mangle]
pub extern "C" fn raven_gc_exit_running() {
    IN_RAVEN.with(|r| r.set(false));
    COORDINATOR.exit_running();
}

/// Whether the calling thread is in the collector's running set (it called
/// `raven_gc_enter_running` without a matching exit). The scheduler uses this so
/// a thread that parks (main blocking on a channel) leaves the running set only
/// if it was in it: a compiled `main` is in-Raven, but the Rust test harness
/// thread that drives the scheduler in unit tests is not.
pub(crate) fn thread_in_running() -> bool {
    IN_RAVEN.with(|r| r.get())
}

/// Begin a blocking region around a call that parks the OS thread outside
/// compiled Raven (a sleep, a blocking syscall in std/net, std/fs, ...). Leaves
/// the collector's running set so a stop-the-world collection does not wait for
/// this thread to reach a safepoint it will not reach until the call returns;
/// the thread's roots stay scannable through its registered context, which is
/// stable while it is parked. Returns whether it actually left the set (only an
/// in-Raven thread does), to pass to [`block_end`]. Pair the two around the
/// blocking call only; do not allocate in between (no roots change while out).
pub(crate) fn block_begin() -> bool {
    let was = thread_in_running();
    if was {
        raven_gc_exit_running();
    }
    was
}

/// End a blocking region opened by [`block_begin`], rejoining the running set if
/// it was left (which parks here if a collection is in progress).
pub(crate) fn block_end(was_running: bool) {
    if was_running {
        raven_gc_enter_running();
    }
}

/// Run a blocking call (a syscall in std/net, std/fs, std/http, std/process, or
/// stdin) outside the collector's running set, so a stop-the-world collection
/// another goroutine triggers does not wait for this thread, parked in the
/// kernel, to reach a safepoint it cannot reach until the call returns.
///
/// `f` must NOT allocate a GC object: while out of the running set the thread is
/// not at a safepoint, so a freshly allocated object would not be on the shadow
/// stack and a collection could free it. The runtime IO functions read and write
/// through Rust memory inside `f` and build the Raven result only after it
/// returns, so this holds.
pub(crate) fn blocking<R>(f: impl FnOnce() -> R) -> R {
    let was = block_begin();
    // Keep the scheduler's worker pool from starving while this thread is parked
    // in the kernel: on a worker thread this spawns a replacement so goroutines
    // queued behind blocked I/O still run. A no-op off a worker thread.
    crate::sched::worker_block_begin();
    // Restore the worker accounting and the GC running-state on the way out, even
    // if `f` unwinds, so a panic in the syscall cannot leave the counts skewed.
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            crate::sched::worker_block_end();
            block_end(self.0);
        }
    }
    let _restore = Restore(was);
    f()
}

/// A safepoint poll. The back end emits a call at loop back-edges (and the
/// allocator polls too), points where every live GC pointer is on the shadow
/// stack. A single atomic load when no collection is pending; otherwise the
/// thread parks here until the world resumes.
#[no_mangle]
pub extern "C" fn raven_gc_safepoint() {
    COORDINATOR.safepoint();
    crate::sched::take_interrupt();
}

/// Bracket a shadow-stack mutation (`enter_frame`/`leave_frame`/`push_root`/
/// `pop_roots`) against a concurrent collection.
///
/// An in-native thread, the Rust test harness, or a runtime path not running
/// compiled Raven, is not covered by the safepoint model, so it enters a short
/// unsafe region that the collector drains before it scans. An in-Raman thread
/// IS covered: a collection waits for it to reach a safepoint, where its shadow
/// stack is complete, so between safepoints it may build the shadow stack
/// freely. It must NOT enter an unsafe region here: parking in one (a stop
/// landing mid-mutation) is not counted as a safepoint park, so the collection's
/// `parked == running` wait would never complete. The matching exit reads the
/// same thread-local, which does not change within one bracketed mutation.
fn shadow_guard_enter() {
    if !IN_RAVEN.with(|r| r.get()) {
        COORDINATOR.enter_unsafe();
    }
}

fn shadow_guard_exit() {
    if !IN_RAVEN.with(|r| r.get()) {
        COORDINATOR.exit_unsafe();
    }
}

/// Owns a thread's [`RootContext`] and keeps it registered with the collector.
struct LocalRoots {
    ctx: *mut RootContext,
}

impl LocalRoots {
    fn register() -> Self {
        let mut boxed = Box::new(RootContext::new());
        if let Some(f) = chain_accessor() {
            boxed.chain_slot = f();
        }
        let ctx = Box::into_raw(boxed);
        ROOT_REGISTRY.register(ctx);
        LocalRoots { ctx }
    }
}

impl Drop for LocalRoots {
    fn drop(&mut self) {
        ROOT_REGISTRY.deregister(self.ctx);
        // SAFETY: `ctx` came from `Box::into_raw` in `register`, is freed once
        // here, and the registry no longer holds it.
        unsafe { drop(Box::from_raw(self.ctx)) };
    }
}

/// Run `f` against this thread's root context (initializing and registering it
/// on first use). The thread is the only writer of its own context; the
/// collector reads it only while this thread is parked at a safepoint or its
/// shadow-stack mutations have drained, so the `&mut` never aliases a read.
/// Callers that mutate the shadow stack wrap the call in an unsafe region.
fn with_roots<R>(f: impl FnOnce(&mut RootContext) -> R) -> R {
    LOCAL_ROOTS.with(|lr| {
        // SAFETY: `ctx` is a valid box owned by this thread's `LocalRoots`, and
        // only this thread takes `&mut` to it (sequentially), so no aliasing.
        unsafe { f(&mut *lr.ctx) }
    })
}

/// Monotonic count of collections across all threads, the source of globally
/// unique mark epochs. Global so two threads' collections never pick the same
/// epoch (the basis for distinguishing a stale cross-thread mark once the
/// collector is concurrent).
static GC_EPOCH: AtomicU32 = AtomicU32::new(0);

thread_local! {
    /// The epoch of this thread's collection in progress. Marking writes it
    /// into an object's `gc_bits`; an object is "marked" exactly when `gc_bits`
    /// equals it. Each thread collects its own heap with its own epoch, so this
    /// is thread-local: a global value would be overwritten by another thread's
    /// concurrent collection between this thread's mark and sweep. Reusing the
    /// `gc_bits` word as the epoch (rather than a wider field) keeps the pinned
    /// 16-byte header layout. See `docs/specs/concurrency-parallelism.md`.
    static CURRENT_EPOCH: Cell<u32> = const { Cell::new(0) };
}

/// Allocate the next globally unique mark epoch, skipping 0 (a freshly zeroed
/// header has `gc_bits == 0`, so epoch 0 must never mean "marked").
fn next_epoch() -> u32 {
    loop {
        let e = GC_EPOCH.fetch_add(1, Ordering::Relaxed).wrapping_add(1) & EPOCH_MASK;
        if e != 0 {
            return e;
        }
    }
}

/// Set in `gc_bits` when marking stamps an object, and cleared by the first
/// store into it afterwards, which also logs the object in the remembered
/// set. The low 31 bits hold the mark epoch.
pub(crate) const LOG_BIT: u32 = 1 << 31;
const EPOCH_MASK: u32 = !LOG_BIT;

/// The epoch of the last full collection, 0 before the first: the objects
/// stamped with it are the old ones.
static OLD_EPOCH: AtomicU32 = AtomicU32::new(0);
/// Bytes young collections promoted since the last full one.
static PROMOTED: AtomicUsize = AtomicUsize::new(0);
/// Live bytes the last full collection left.
static LIVE_AFTER_FULL: AtomicUsize = AtomicUsize::new(0);

/// Bytes allocated since the last full collection.
static SINCE_FULL: AtomicUsize = AtomicUsize::new(0);
/// A full collection runs at the latest once this many times the old
/// generation's size has been allocated since the last one.
const FULL_EVERY: usize = 16;
/// Set by a program whose code runs the write barrier. Code from a compiler
/// without it must only see full collections.
static YOUNG_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Called by the program entry the compiler emits: its stores run the write
/// barrier, so automatic collections may be young.
#[no_mangle]
pub extern "C" fn raven_gc_enable_young() {
    YOUNG_ENABLED.store(true, Ordering::Relaxed);
}

/// Whether automatic collections may be young ones. `RAVEN_GC_GENERATIONAL=0`
/// makes every collection full.
fn generational() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    YOUNG_ENABLED.load(Ordering::Relaxed)
        && *ON.get_or_init(|| std::env::var_os("RAVEN_GC_GENERATIONAL").is_none_or(|v| v != "0"))
}

/// Take every remembered-set log. Runs with the world stopped.
fn take_remembered() -> Vec<*mut ObjectHeader> {
    // Lock order as in `AllocState::drop`, so an exiting thread's log is in
    // its heap or in `REMEMBERED` when they are read, never in between.
    let heaps = lock(&HEAPS);
    let mut all: Vec<*mut ObjectHeader> = lock(&REMEMBERED).drain(..).map(|p| p.0).collect();
    let own = ALLOC.with(|a| {
        all.append(&mut a.remembered.borrow_mut());
        a as *const AllocState
    });
    for h in heaps.iter().filter(|h| h.0 != own) {
        // SAFETY: the world is stopped, so the owning thread is not logging.
        all.append(unsafe { &mut (*h.0).remembered.borrow_mut() });
    }
    all
}

/// Remembered objects logged by threads without a registered heap, and by
/// threads that exited.
static REMEMBERED: Mutex<Vec<ObjPtr>> = Mutex::new(Vec::new());

/// The write barrier's slow path: log `obj` once after a collection stamped
/// it. Compiled code calls it after storing a GC pointer into an object whose
/// header has `LOG_BIT` set; the runtime calls [`write_barrier`].
#[no_mangle]
pub extern "C" fn raven_gc_remember(obj: *mut u8) {
    if obj.is_null() {
        return;
    }
    let header = obj as *mut ObjectHeader;
    // SAFETY: `obj` is a live object header; `gc_bits` is an aligned u32 that
    // racing stores into the same object update atomically.
    let bits = unsafe { AtomicU32::from_ptr(std::ptr::addr_of_mut!((*header).gc_bits)) };
    if bits.fetch_and(!LOG_BIT, Ordering::Relaxed) & LOG_BIT == 0 {
        return;
    }
    let logged = ALLOC
        .try_with(|a| {
            if a.registered.get() {
                a.remembered.borrow_mut().push(header);
            }
            a.registered.get()
        })
        .unwrap_or(false);
    if !logged {
        lock(&REMEMBERED).push(ObjPtr(header));
    }
}

/// Record a store of a GC pointer into `obj`. Call it after every runtime
/// write of a pointer into an object that may have survived a collection.
///
/// # Safety
///
/// `obj` must be null or a live object header.
#[inline]
pub(crate) unsafe fn write_barrier(obj: *mut u8) {
    if obj.is_null() {
        return;
    }
    // SAFETY: caller guarantees a live header.
    let bits = unsafe {
        AtomicU32::from_ptr(std::ptr::addr_of_mut!(
            (*(obj as *mut ObjectHeader)).gc_bits
        ))
    };
    if bits.load(Ordering::Relaxed) & LOG_BIT != 0 {
        raven_gc_remember(obj);
    }
}

/// Drop every remembered-set log once a collection has stamped each survivor
/// with `LOG_BIT` again. Runs with the world stopped.
fn clear_remembered() {
    // Lock order as in `AllocState::drop`, so an exiting thread cannot move
    // its log into `REMEMBERED` between the two clears.
    let heaps = lock(&HEAPS);
    lock(&REMEMBERED).clear();
    ALLOC.with(|a| a.remembered.borrow_mut().clear());
    for h in heaps.iter() {
        // SAFETY: the world is stopped, so the owning thread is not logging.
        unsafe { (*h.0).remembered.borrow_mut().clear() };
    }
}

/// A registered root: the address of a stack slot that holds a GC
/// pointer (or null). The collector reads the slot's current value at
/// collection time, so a slot reassigned during the function body is
/// always observed at its live value.
pub(crate) type RootSlot = *mut *mut u8;

/// A saved root chain: the `ROOTS` and `FRAMES` vectors of a goroutine
/// that is not currently running. The scheduler swaps these in and out of
/// the thread-local cells on a context switch.
pub(crate) type SavedRoots = (Vec<RootSlot>, Vec<usize>, Vec<Vec<*mut u8>>, *mut FrameRec);

/// Hook the scheduler installs so the mark phase can reach the roots of
/// every parked goroutine and every buffered channel value. It is called
/// once per collection with a visitor that must be applied to each extra
/// root slot. When no scheduler has started this stays `None`, so a
/// program with no goroutines marks exactly the thread-local chain.
type ExtraRootsHook = fn(&mut dyn FnMut(RootSlot));

/// The scheduler's extra-roots hook, as the function pointer's address (0 means
/// unset). This is process-global, not thread-local: the scheduler installs it
/// on the thread that first spawns a goroutine, but a collection on any worker
/// thread must run it to mark parked-goroutine roots. A thread-local cell left
/// worker collections with no hook, so a parked goroutine's live roots were
/// swept. A `fn` pointer is a plain address, valid for the whole program.
static EXTRA_ROOTS_HOOK: AtomicUsize = AtomicUsize::new(0);

/// Install the scheduler's extra-roots hook. Idempotent; the scheduler
/// installs it the first time a goroutine is spawned.
pub(crate) fn set_extra_roots_hook(hook: ExtraRootsHook) {
    EXTRA_ROOTS_HOOK.store(hook as usize, Ordering::Release);
}

/// Move the live thread-local root chain out, leaving it empty, and
/// return it. The scheduler calls this on a context switch to stash the
/// suspending goroutine's roots on its goroutine struct.
pub(crate) fn take_root_chain() -> SavedRoots {
    with_roots(|ctx| {
        (
            std::mem::take(&mut ctx.roots),
            std::mem::take(&mut ctx.frames),
            std::mem::take(&mut ctx.defer_frames),
            unsafe { std::mem::replace(&mut *ctx.head_slot(), std::ptr::null_mut()) },
        )
    })
}

/// Install `saved` as the live thread-local root chain, replacing whatever
/// was there. The scheduler calls this on a context switch to make the
/// resuming goroutine's roots the live chain.
pub(crate) fn install_root_chain(saved: SavedRoots) {
    with_roots(|ctx| {
        ctx.roots = saved.0;
        ctx.frames = saved.1;
        ctx.defer_frames = saved.2;
        unsafe { *ctx.head_slot() = saved.3 };
    });
}

/// Visit every slot in a saved root chain, applying `visit` to each.
/// Used by the scheduler's extra-roots hook to surface a parked
/// goroutine's roots to the collector.
pub(crate) fn for_each_slot_in(saved: &SavedRoots, visit: &mut dyn FnMut(RootSlot)) {
    for &slot in &saved.0 {
        visit(slot);
    }
    // SAFETY: a parked goroutine's records live on its preserved stack.
    unsafe { for_each_chain_slot(saved.3, visit) };
    // A parked goroutine's deferred closures are roots too.
    for frame in &saved.2 {
        for closure_slot in frame.iter() {
            visit(closure_slot as *const *mut u8 as RootSlot);
        }
    }
}

thread_local! {
    /// The all-objects list: the base pointer of every object handed
    /// out by `raven_gc_alloc`. The sweeper walks it once per cycle.
    static ALLOC: AllocState = AllocState {
        heap: RefCell::new(Vec::new()),
        pages: RefCell::new(SmallHeap::new()),
        bytes: Cell::new(0),
        live: Cell::new(0),
        pending: Cell::new(0),
        registered: Cell::new(false),
        threshold: Cell::new(collection_floor()),
        remembered: RefCell::new(Vec::new()),
    };
}

/// ABI of a deferred thunk: the runtime calls the closure's lifted body
/// through this pointer, passing the closure's capture environment. The
/// thunk evaluates the deferred expression for its side effects and
/// returns nothing.
type DeferThunk = extern "C" fn(env: *mut u8);

/// Open a fresh defer frame for the current call. The function epilogue
/// must pair it with one `raven_defer_run_frame`.
#[no_mangle]
pub extern "C" fn raven_defer_enter_frame() {
    with_roots(|ctx| ctx.defer_frames.push(Vec::new()));
}

/// Register a deferred thunk on the current defer frame.
///
/// `closure` is a `Closure` whose lifted body takes only the capture
/// environment and returns unit. It is parked until the frame runs, and
/// stays GC-reachable in the meantime because `mark` visits it.
///
/// A push with no open frame is a no-op, which keeps a stray `defer`
/// outside any frame from corrupting the stack.
///
/// # Safety
///
/// `closure` must be a live `Closure` produced by `raven_closure_new`.
#[no_mangle]
pub extern "C" fn raven_defer_push(closure: *mut crate::object::Closure) {
    if closure.is_null() {
        return;
    }
    with_roots(|ctx| {
        if let Some(top) = ctx.defer_frames.last_mut() {
            top.push(closure as *mut u8);
        }
    });
}

/// Run every open defer frame, innermost first, as a panic does before it ends
/// a goroutine.
pub(crate) fn run_all_defer_frames() {
    // `defer_frame_open` is out of line: a deferred call may park and resume
    // on another worker, and an inlined check would keep reading the old
    // worker's roots.
    while defer_frame_open() {
        raven_defer_run_frame();
    }
}

/// Run and pop the current defer frame.
///
/// Invokes the frame's parked thunks in last-in-first-out order, then
/// discards the frame. A thunk that registers another defer appends to
/// the same frame, so it also runs before the frame is dropped, matching
/// Go's behaviour for defers scheduled during a deferred call. A call
/// with no open frame is a no-op.
#[no_mangle]
pub extern "C" fn raven_defer_run_frame() {
    // The frame stays on the goroutine's defer stack while it drains, so a
    // defer scheduled by a thunk lands in it and runs too. The running closure
    // leaves its entry (a panic while it runs must not run it again) and is
    // rooted through `slot` instead. A thunk may park and resume on another
    // worker, so every thread-local access after it goes through an
    // out-of-line helper that looks up the current thread's roots afresh.
    if !defer_frame_open() {
        return;
    }
    let mut slot: *mut u8 = std::ptr::null_mut();
    while let Some(index) = defer_frame_take(&mut slot) {
        let closure = slot as *mut crate::object::Closure;
        // SAFETY: a parked closure is a live Closure; its lifted body is a
        // `fn(env)` and its capture buffer is the env argument.
        unsafe {
            let fn_ptr = (*closure).fn_ptr;
            let env = (*closure).captures;
            if !fn_ptr.is_null() {
                let thunk: DeferThunk = std::mem::transmute(fn_ptr);
                thunk(env);
            }
        }
        defer_frame_done(index);
    }
    defer_frame_close();
}

#[inline(never)]
fn defer_frame_open() -> bool {
    with_roots(|ctx| !ctx.defer_frames.is_empty())
}

/// Take the last closure of the top defer frame into `slot`, leaving a null
/// entry in its place, and root `slot`. Trailing null entries are dropped.
/// Returns the entry's index.
#[inline(never)]
fn defer_frame_take(slot: *mut *mut u8) -> Option<usize> {
    shadow_guard_enter();
    let index = with_roots(|ctx| {
        let top = ctx.defer_frames.last_mut()?;
        while let Some(&closure) = top.last() {
            if !closure.is_null() {
                let index = top.len() - 1;
                top[index] = std::ptr::null_mut();
                // SAFETY: `slot` is the caller's local, live until
                // `defer_frame_done` unroots it.
                unsafe { *slot = closure };
                ctx.roots.push(slot);
                return Some(index);
            }
            top.pop();
        }
        None
    });
    shadow_guard_exit();
    index
}

/// Unroot the closure taken by `defer_frame_take` and drop its entry. Defers
/// the thunk scheduled sit after it and keep their order.
#[inline(never)]
fn defer_frame_done(index: usize) {
    shadow_guard_enter();
    with_roots(|ctx| {
        ctx.roots.pop();
        if let Some(top) = ctx.defer_frames.last_mut() {
            if index < top.len() && top[index].is_null() {
                top.remove(index);
            }
        }
    });
    shadow_guard_exit();
}

#[inline(never)]
fn defer_frame_close() {
    with_roots(|ctx| {
        ctx.defer_frames.pop();
    });
}

/// Default collection floor in bytes (16 MiB) when no override is set.
const INITIAL_THRESHOLD: usize = 16 * 1024 * 1024;

/// Per-thread allocation bookkeeping, kept in one thread-local so an
/// allocation touches thread-local storage once.
struct AllocState {
    /// Every large object this thread allocated that is not yet freed. Small
    /// objects live in `pages`.
    heap: RefCell<Vec<*mut ObjectHeader>>,
    /// Size-classed pages for objects of at most `SMALL_MAX` bytes.
    pages: RefCell<SmallHeap>,
    /// Live object-body bytes.
    bytes: Cell<usize>,
    /// Live object count.
    live: Cell<usize>,
    /// Bytes allocated on this thread (object bodies and owned buffers) not
    /// yet added to `ALLOCATED`.
    pending: Cell<usize>,
    /// Whether this heap is in `HEAPS`, so every collection sweeps it.
    registered: Cell<bool>,
    /// The trigger for a thread outside compiled Raven (a native caller or a
    /// test), whose heap only its own collections sweep.
    threshold: Cell<usize>,
    /// Old objects this thread stored into since the last collection.
    remembered: RefCell<Vec<*mut ObjectHeader>>,
}

/// Bytes allocated by all threads since the last collection. Threads add to it
/// in `FLUSH_BYTES` batches.
static ALLOCATED: AtomicUsize = AtomicUsize::new(0);
/// Live bytes left by the last collection. The next one runs once `ALLOCATED`
/// passes this (or the floor), so the heap stays about twice the live set no
/// matter how many threads share the allocation.
static LIVE_AFTER_GC: AtomicUsize = AtomicUsize::new(0);
const FLUSH_BYTES: usize = 64 * 1024;

/// Heaps of threads that run compiled Raven. A collection stops all of them, so
/// it sweeps all of them; with one heap per worker thread, sweeping only the
/// collector's own heap let garbage pile up on every other worker.
struct HeapPtr(*const AllocState);
// SAFETY: a registered heap is only touched by another thread while the world
// is stopped, and its thread removes it under the lock before it goes away.
unsafe impl Send for HeapPtr {}
// SAFETY: as for Send; a sweep hands each heap to exactly one helper.
unsafe impl Sync for HeapPtr {}
static HEAPS: Mutex<Vec<HeapPtr>> = Mutex::new(Vec::new());

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A heap whose thread exited. Other threads may still reach its objects, and
/// no thread would ever sweep it again, so the next collection adopts it.
struct OrphanHeap {
    pages: SmallHeap,
    large: Vec<*mut ObjectHeader>,
    bytes: usize,
    live: usize,
}

// SAFETY: the raw pointers are GC heap memory that any thread may touch while
// the world is stopped, which is the only time an orphan is adopted.
unsafe impl Send for OrphanHeap {}

static ORPHANS: Mutex<Vec<OrphanHeap>> = Mutex::new(Vec::new());

/// Collection buffers replaced by a grow while goroutines run. A goroutine
/// racing on the same object may still read or write the old buffer, so it is
/// freed at the next collection, when every such goroutine is at a safepoint
/// and holds no raw buffer pointer.
static RETIRED: Mutex<Vec<(usize, usize, usize)>> = Mutex::new(Vec::new());

/// Hand a replaced buffer to the collector. Before any goroutine is spawned
/// nothing can race on it, so it is freed at once.
pub(crate) fn retire_buffer(ptr: *mut u8, size: usize, align: usize) {
    if !crate::sched::pool_started() {
        raven_dealloc(ptr, size, align);
        return;
    }
    lock(&RETIRED).push((ptr as usize, size, align));
}

fn free_retired() {
    let retired = std::mem::take(&mut *lock(&RETIRED));
    for (ptr, size, align) in retired {
        raven_dealloc(ptr as *mut u8, size, align);
    }
}

#[cfg(test)]
static ADOPTED_OBJECTS: AtomicUsize = AtomicUsize::new(0);

impl Drop for AllocState {
    fn drop(&mut self) {
        // A sweep helper owns nothing and exits while the sweep holds `HEAPS`.
        if !self.registered.get()
            && self.pages.get_mut().is_empty()
            && self.heap.get_mut().is_empty()
            && self.remembered.get_mut().is_empty()
        {
            return;
        }
        let mut heaps = lock(&HEAPS);
        if self.registered.get() {
            let me = self as *const AllocState;
            heaps.retain(|h| h.0 != me);
            ALLOCATED.fetch_add(self.pending.get(), Ordering::Relaxed);
        }
        let remembered = std::mem::take(self.remembered.get_mut());
        if !remembered.is_empty() {
            lock(&REMEMBERED).extend(remembered.into_iter().map(ObjPtr));
        }
        let mut pages = std::mem::replace(self.pages.get_mut(), SmallHeap::new());
        let (lazy_bytes, lazy) = std::mem::take(&mut pages.lazily_freed);
        self.bytes.set(self.bytes.get().saturating_sub(lazy_bytes));
        self.live.set(self.live.get().saturating_sub(lazy));
        let large = std::mem::take(self.heap.get_mut());
        if pages.is_empty() && large.is_empty() {
            return;
        }
        let orphan = OrphanHeap {
            pages,
            large,
            bytes: self.bytes.get(),
            live: self.live.get(),
        };
        lock(&ORPHANS).push(orphan);
    }
}

/// Record `size` bytes of owned buffer allocated on this thread. Buffers die
/// with their objects, so they count toward the next collection.
pub(crate) fn note_buffer_alloc(size: usize) {
    let _ = ALLOC.try_with(|a| a.pending.set(a.pending.get().saturating_add(size)));
}

/// Count `size` new bytes on this thread and report whether the shared budget
/// since the last collection is spent.
fn budget_spent(a: &AllocState, size: usize) -> bool {
    if !a.registered.get() && IN_RAVEN.with(|r| r.get()) {
        lock(&HEAPS).push(HeapPtr(a as *const AllocState));
        a.registered.set(true);
    }
    let pending = a.pending.get() + size;
    if !a.registered.get() {
        a.pending.set(pending);
        return a.bytes.get() + pending > a.threshold.get();
    }
    if pending < FLUSH_BYTES.min(collection_floor()) {
        a.pending.set(pending);
        return false;
    }
    a.pending.set(0);
    let total = ALLOCATED.fetch_add(pending, Ordering::Relaxed) + pending;
    total > shared_floor().max(LIVE_AFTER_GC.load(Ordering::Relaxed))
}

/// The shared budget's minimum: the collection floor once per core, so a
/// collection, which stops every worker, runs about as often as one worker
/// filling its own floor.
fn shared_floor() -> usize {
    static FLOOR: AtomicUsize = AtomicUsize::new(0);
    let cached = FLOOR.load(Ordering::Relaxed);
    if cached != 0 {
        return cached;
    }
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let floor = collection_floor().saturating_mul(cores).max(1);
    FLOOR.store(floor, Ordering::Relaxed);
    floor
}

/// Move every exited thread's heap into this thread's, so the sweep that
/// follows frees its garbage and later allocations reuse its pages. Runs only
/// while the world is stopped.
fn adopt_orphans() {
    let orphans = std::mem::take(&mut *lock(&ORPHANS));
    if orphans.is_empty() {
        return;
    }
    ALLOC.with(|a| {
        let mut pages = a.pages.borrow_mut();
        let mut heap = a.heap.borrow_mut();
        for orphan in orphans {
            #[cfg(test)]
            ADOPTED_OBJECTS.fetch_add(orphan.live, Ordering::SeqCst);
            pages.adopt(orphan.pages);
            heap.extend(orphan.large);
            a.bytes.set(a.bytes.get() + orphan.bytes);
            a.live.set(a.live.get() + orphan.live);
        }
    });
}

/// Objects of at most this many bytes come from size-classed pages.
const SMALL_MAX: usize = 256;
/// Every page slot is aligned to this.
const SLOT_ALIGN: usize = 16;
const PAGE_BYTES: usize = 64 * 1024;
const CLASS_SIZES: [usize; 10] = [16, 32, 48, 64, 80, 96, 128, 160, 192, 256];
/// Written over the tag of a free slot so the sweeper can skip it.
const TAG_FREE: u32 = u32::MAX;

fn size_class(size: usize) -> usize {
    match size {
        0..=16 => 0,
        17..=32 => 1,
        33..=48 => 2,
        49..=64 => 3,
        65..=80 => 4,
        81..=96 => 5,
        97..=128 => 6,
        129..=160 => 7,
        161..=192 => 8,
        _ => 9,
    }
}

/// One size class. Each page with free slots has its own free list threaded
/// through them (the link sits after the header's tag and mark words).
/// Allocation takes slots from the current page's list, then starts the next
/// page in `free_pages`, then bumps into the newest page.
struct SizeClass {
    pages: Vec<*mut u8>,
    /// Per page: allocated into since the last sweep (the bump page always
    /// is), so a young sweep visits it. A page is either touched or waiting in
    /// `free_pages` with its list intact, never both.
    touched: Vec<bool>,
    /// Pages with free slots not allocated from since the last sweep: the
    /// page index and the head of its free list. Popped from the end.
    free_pages: Vec<(usize, *mut u8)>,
    /// Pages a young collection left for allocation to sweep when it needs
    /// slots. Nothing is allocated in them until they are swept.
    unswept: Vec<usize>,
    /// The rest of the current page's free list.
    free: *mut u8,
    bump: *mut u8,
    end: *mut u8,
}

/// A thread's small-object heap. Allocation pops a free slot or bumps into
/// the newest page; sweeping walks the pages and rebuilds their free lists.
struct SmallHeap {
    classes: [SizeClass; 10],
    /// Bytes and objects freed by sweeps during allocation, not yet taken off
    /// the heap's counters.
    lazily_freed: (usize, usize),
}

impl SmallHeap {
    const fn new() -> Self {
        const EMPTY: SizeClass = SizeClass {
            pages: Vec::new(),
            touched: Vec::new(),
            free_pages: Vec::new(),
            unswept: Vec::new(),
            free: std::ptr::null_mut(),
            bump: std::ptr::null_mut(),
            end: std::ptr::null_mut(),
        };
        SmallHeap {
            classes: [EMPTY; 10],
            lazily_freed: (0, 0),
        }
    }

    fn alloc(&mut self, class: usize) -> *mut u8 {
        let size = CLASS_SIZES[class];
        if self.classes[class].free.is_null() {
            self.refill(class);
        }
        let c = &mut self.classes[class];
        let slot = if !c.free.is_null() {
            let slot = c.free;
            // SAFETY: a free-list slot stores the next link at offset 8.
            c.free = unsafe { *(slot.add(8) as *mut *mut u8) };
            slot
        } else {
            if c.bump.is_null() || (c.end as usize) - (c.bump as usize) < size {
                let Ok(layout) = std::alloc::Layout::from_size_align(PAGE_BYTES, 4096) else {
                    return std::ptr::null_mut();
                };
                // SAFETY: the layout has a non-zero size.
                let page = unsafe { std::alloc::alloc(layout) };
                if page.is_null() {
                    return page;
                }
                c.pages.push(page);
                c.touched.push(true);
                c.bump = page;
                // SAFETY: `PAGE_BYTES / size` whole slots fit in the page.
                c.end = unsafe { page.add(PAGE_BYTES / size * size) };
            }
            let slot = c.bump;
            // SAFETY: at least one slot remains before `end`.
            c.bump = unsafe { c.bump.add(size) };
            slot
        };
        // SAFETY: the slot is `size` writable bytes.
        unsafe { std::ptr::write_bytes(slot, 0, size) };
        slot
    }

    /// Give the class a current free list: sweep a page a young collection
    /// left unswept, or start the next page with free slots.
    #[cold]
    fn refill(&mut self, class: usize) {
        let size = CLASS_SIZES[class];
        let c = &mut self.classes[class];
        while let Some(i) = c.unswept.pop() {
            let page = c.pages[i];
            let job = PageJob {
                page,
                // SAFETY: whole slots fit below this bound; the bump page is
                // never left unswept.
                limit: unsafe { page.add(PAGE_BYTES / size * size) },
                size,
                keep: true,
            };
            // SAFETY: only this thread allocates in its heap, and a collection
            // waits for it to reach a safepoint, so nothing else reads the
            // page. Its survivors carry the epoch of the latest collection.
            let r = unsafe { sweep_page(&job, OLD_EPOCH.load(Ordering::Relaxed)) };
            self.lazily_freed.0 += r.freed_bytes;
            self.lazily_freed.1 += r.freed;
            if !r.head.is_null() {
                c.touched[i] = true;
                c.free = r.head;
                return;
            }
        }
        if let Some((i, head)) = c.free_pages.pop() {
            c.touched[i] = true;
            c.free = head;
        }
    }

    fn is_empty(&self) -> bool {
        self.classes.iter().all(|c| c.pages.is_empty())
    }

    /// Count free-list problems: a slot on two lists or not marked free, or a
    /// waiting page that is also touched or unswept. For `RAVEN_GC_VERIFY`.
    fn free_list_errors(&self) -> usize {
        let mut errors = 0;
        for c in &self.classes {
            let mut seen = std::collections::HashSet::new();
            let mut unswept = vec![false; c.pages.len()];
            for &i in &c.unswept {
                unswept[i] = true;
            }
            let mut heads = vec![c.free];
            for &(i, head) in &c.free_pages {
                if c.touched[i] || unswept[i] {
                    errors += 1;
                }
                heads.push(head);
            }
            for mut slot in heads {
                while !slot.is_null() {
                    // SAFETY: a free-list slot holds the free tag and a link.
                    let tag = unsafe { *(slot as *const u32) };
                    if tag != TAG_FREE || !seen.insert(slot as usize) {
                        errors += 1;
                        break;
                    }
                    // SAFETY: as above.
                    slot = unsafe { *(slot.add(8) as *const *mut u8) };
                }
            }
        }
        errors
    }

    /// Take over `other`'s pages, all marked touched so the sweep that
    /// follows rebuilds their free lists. Sweeping trusts every slot of a page
    /// except the newest one, which it reads only up to `bump`, so the adopted
    /// newest page has its untouched tail marked free and this heap's newest
    /// page stays last.
    fn adopt(&mut self, other: SmallHeap) {
        self.lazily_freed.0 += other.lazily_freed.0;
        self.lazily_freed.1 += other.lazily_freed.1;
        for (class, (c, mut o)) in self.classes.iter_mut().zip(other.classes).enumerate() {
            if o.pages.is_empty() {
                continue;
            }
            o.touched.iter_mut().for_each(|t| *t = true);
            o.free_pages.clear();
            o.unswept.clear();
            o.free = std::ptr::null_mut();
            if c.pages.is_empty() {
                *c = o;
                continue;
            }
            let size = CLASS_SIZES[class];
            let mut slot = o.bump;
            while slot < o.end {
                // SAFETY: slots between bump and end lie inside the page; the
                // sweep reads both header words, so set the mark word too.
                unsafe {
                    std::ptr::write_bytes(slot, 0, 8);
                    *(slot as *mut u32) = TAG_FREE;
                }
                // SAFETY: stepping by whole slots stays at or below `end`.
                slot = unsafe { slot.add(size) };
            }
            let n = o.pages.len();
            for entry in c.free_pages.iter_mut() {
                entry.0 += n;
            }
            for i in c.unswept.iter_mut() {
                *i += n;
            }
            o.pages.append(&mut c.pages);
            c.pages = o.pages;
            o.touched.append(&mut c.touched);
            c.touched = o.touched;
        }
    }

    /// The pages to sweep, each with the bound of its allocated slots, and
    /// the (class, index) of each. A young sweep keeps every page, so the
    /// indices in `free_pages` stay valid. An eager one takes the touched
    /// and unswept pages; a lazy one takes the unswept pages and the bump
    /// page, and leaves the other touched pages for allocation to sweep.
    fn page_jobs(&self, sweep: Sweep) -> (Vec<PageJob>, Vec<(usize, usize)>) {
        let young = sweep != Sweep::Full;
        let mut jobs = Vec::new();
        let mut owners = Vec::new();
        for (class, c) in self.classes.iter().enumerate() {
            let size = CLASS_SIZES[class];
            let mut unswept = vec![false; c.pages.len()];
            for &i in &c.unswept {
                unswept[i] = true;
            }
            for (i, &page) in c.pages.iter().enumerate() {
                let last = i + 1 == c.pages.len();
                let take = match sweep {
                    Sweep::Full => true,
                    Sweep::Young => c.touched[i] || unswept[i],
                    Sweep::Lazy => last || unswept[i],
                };
                if !take {
                    continue;
                }
                let limit = if last {
                    c.bump
                } else {
                    // SAFETY: whole slots fit below this bound.
                    unsafe { page.add(PAGE_BYTES / size * size) }
                };
                jobs.push(PageJob {
                    page,
                    limit,
                    size,
                    keep: last || young,
                });
                owners.push((class, i));
            }
        }
        (jobs, owners)
    }

    #[cfg(test)]
    fn release(&mut self, slot: *mut u8, class: usize) {
        let c = &mut self.classes[class];
        let at = slot as usize;
        if let Some(i) = c
            .pages
            .iter()
            .position(|&p| (p as usize..p as usize + PAGE_BYTES).contains(&at))
        {
            c.touched[i] = true;
            c.free_pages.retain(|&(page, _)| page != i);
        }
        // SAFETY: the slot is a dead object of this class; mark it free and
        // link it at offset 8.
        unsafe {
            *(slot as *mut u32) = TAG_FREE;
            *(slot.add(8) as *mut *mut u8) = c.free;
        }
        c.free = slot;
    }

    /// Free the slots not marked with `epoch`. A young sweep visits only the
    /// touched pages and frees none. Returns the bytes and count freed, and
    /// the buffer bytes the survivors on the swept pages own.
    fn sweep(&mut self, epoch: u32, sweep: Sweep) -> (usize, usize, usize) {
        let young = sweep != Sweep::Full;
        let (jobs, owners) = self.page_jobs(sweep);
        let swept = sweep_pages(&jobs, epoch);
        let (mut freed_bytes, mut freed, mut kept_buffers) = (0, 0, 0);
        let mut results: Vec<Vec<Option<PageSwept>>> = self
            .classes
            .iter()
            .map(|c| vec![None; c.pages.len()])
            .collect();
        for (&(class, i), r) in owners.iter().zip(swept) {
            freed_bytes += r.freed_bytes;
            freed += r.freed;
            kept_buffers += r.kept_buffers;
            results[class][i] = Some(r);
        }
        for (c, results) in self.classes.iter_mut().zip(results) {
            // The current page was touched, so its list is rebuilt below or
            // when it is swept later.
            c.free = std::ptr::null_mut();
            c.unswept.clear();
            // The bump page stays touched, so its free slots become the current
            // list rather than a `free_pages` entry.
            let last = results.len().checked_sub(1);
            if young {
                for (i, r) in results.iter().enumerate() {
                    match r {
                        Some(r) if Some(i) == last => c.free = r.head,
                        Some(r) => {
                            c.touched[i] = false;
                            if !r.head.is_null() {
                                c.free_pages.push((i, r.head));
                            }
                        }
                        None if c.touched[i] => {
                            c.touched[i] = false;
                            c.unswept.push(i);
                        }
                        None => {}
                    }
                }
            } else {
                let mut pages = Vec::with_capacity(c.pages.len());
                c.free_pages.clear();
                for (i, r) in results.iter().enumerate() {
                    let r = r.as_ref().expect("a full sweep visits every page");
                    if r.dropped {
                        continue;
                    }
                    if Some(i) == last {
                        c.free = r.head;
                    } else if !r.head.is_null() {
                        c.free_pages.push((pages.len(), r.head));
                    }
                    pages.push(c.pages[i]);
                }
                // Popped from the end, so allocation reuses low pages first.
                c.free_pages.reverse();
                c.touched = vec![false; pages.len()];
                c.pages = pages;
            }
            if let Some(last) = c.touched.last_mut() {
                *last = true;
            }
        }
        (freed_bytes, freed, kept_buffers)
    }
}

/// How much of a small heap a collection sweeps.
#[derive(Clone, Copy, PartialEq)]
enum Sweep {
    /// Every page, returning empty ones to the allocator.
    Full,
    /// The pages allocated in since the last sweep.
    Young,
    /// Only the bump pages and the pages left unswept by the last young
    /// collection; allocation sweeps the rest as it needs them.
    Lazy,
}

/// One page to sweep: its slots of `size` bytes below `limit`.
struct PageJob {
    page: *mut u8,
    limit: *mut u8,
    size: usize,
    /// Keep the page even when it has no survivors: the class's bump page,
    /// and every page in a young sweep.
    keep: bool,
}

/// What sweeping one page found. A page with no survivors that is not kept is
/// freed and `dropped`.
#[derive(Clone, Copy)]
struct PageSwept {
    head: *mut u8,
    freed_bytes: usize,
    freed: usize,
    kept_buffers: usize,
    dropped: bool,
}

// SAFETY: a sweep hands each page to exactly one thread.
unsafe impl Send for PageSwept {}
// SAFETY: jobs are only read while pages are swept.
unsafe impl Sync for PageJob {}

/// Pages swept on the collecting thread alone; more are shared with helpers.
const SERIAL_SWEEP_PAGES: usize = 64;

/// Sweep every page, in parallel when there are many. Pages are disjoint, so
/// each is swept by one thread with its own free list.
fn sweep_pages(jobs: &[PageJob], epoch: u32) -> Vec<PageSwept> {
    let threads = gc_threads().min(jobs.len() / SERIAL_SWEEP_PAGES).max(1);
    if threads <= 1 {
        // SAFETY: the world is stopped and the pages belong to this sweep.
        return jobs
            .iter()
            .map(|j| unsafe { sweep_page(j, epoch) })
            .collect();
    }
    let next = AtomicUsize::new(0);
    let claim = || {
        let mut out = Vec::new();
        loop {
            let i = next.fetch_add(16, Ordering::Relaxed);
            if i >= jobs.len() {
                break out;
            }
            for (k, j) in jobs[i..(i + 16).min(jobs.len())].iter().enumerate() {
                // SAFETY: each page is claimed by exactly one thread.
                out.push((i + k, unsafe { sweep_page(j, epoch) }));
            }
        }
    };
    let claim = &claim;
    let parts: Vec<Vec<(usize, PageSwept)>> = std::thread::scope(|scope| {
        let helpers: Vec<_> = (1..threads)
            .filter_map(|_| std::thread::Builder::new().spawn_scoped(scope, claim).ok())
            .collect();
        let mut parts = vec![claim()];
        parts.extend(
            helpers
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e))),
        );
        parts
    });
    let empty = PageSwept {
        head: std::ptr::null_mut(),
        freed_bytes: 0,
        freed: 0,
        kept_buffers: 0,
        dropped: false,
    };
    let mut out = vec![empty; jobs.len()];
    for (i, r) in parts.into_iter().flatten() {
        out[i] = r;
    }
    out
}

/// Free the dead slots of one page and thread them onto a page-local free
/// list.
///
/// # Safety
///
/// The world is stopped and no other thread touches this page.
unsafe fn sweep_page(job: &PageJob, epoch: u32) -> PageSwept {
    let mut r = PageSwept {
        head: std::ptr::null_mut(),
        freed_bytes: 0,
        freed: 0,
        kept_buffers: 0,
        dropped: false,
    };
    let mut survivors = 0usize;
    let mut slot = job.limit;
    while slot > job.page {
        // SAFETY: stepping back by whole slots stays in the page.
        slot = unsafe { slot.sub(job.size) };
        let header = slot as *mut ObjectHeader;
        // SAFETY: every slot below the bump limit holds a header.
        let (tag, mark) = unsafe { ((*header).tag, (*header).gc_bits) };
        if tag != TAG_FREE && mark & EPOCH_MASK == epoch {
            survivors += 1;
            // SAFETY: a marked slot holds a live object.
            r.kept_buffers += unsafe { crate::object::object_buffer_bytes(header) };
            continue;
        }
        if tag != TAG_FREE {
            // SAFETY: an unmarked live object; release its buffers.
            unsafe { free_object_buffers(header) };
            r.freed_bytes += job.size;
            r.freed += 1;
        }
        // SAFETY: the slot is dead; thread it onto the page's free list.
        unsafe {
            *(slot as *mut u32) = TAG_FREE;
            *(slot.add(8) as *mut *mut u8) = r.head;
        }
        r.head = slot;
    }
    // An empty page other than the bump page goes back to the allocator.
    if survivors == 0 && !job.keep {
        // SAFETY: allocated in `alloc` with this layout; no slot in it is live
        // or on a free list any more.
        unsafe {
            std::alloc::dealloc(
                job.page,
                std::alloc::Layout::from_size_align_unchecked(PAGE_BYTES, 4096),
            )
        };
        r.head = std::ptr::null_mut();
        r.dropped = true;
    }
    r
}

/// Threads a collection may use for marking and sweeping.
fn gc_threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().min(8))
}

/// The collection floor in bytes: the smallest the threshold is ever set
/// to. Defaults to `INITIAL_THRESHOLD`, but a test or a stress program may
/// lower (or raise) it by setting `RAVEN_GC_THRESHOLD` to a byte count, so
/// collections fire after only a few allocations and the frame-based root
/// paths are exercised deterministically. An unset, empty, zero, or
/// unparseable value leaves the default unchanged. Read once and cached so
/// every thread observes the same floor.
fn collection_floor() -> usize {
    use std::sync::OnceLock;
    static FLOOR: OnceLock<usize> = OnceLock::new();
    *FLOOR.get_or_init(|| {
        std::env::var("RAVEN_GC_THRESHOLD")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(INITIAL_THRESHOLD)
    })
}

/// Register a single root slot on the shadow stack.
///
/// `slot` is the address of a stack local holding a GC pointer. It must
/// stay valid (the local must outlive the matching pop) and must be
/// paired with a later `raven_gc_pop_roots`.
///
/// # Safety
///
/// `slot` must point to a writable, properly aligned `*mut u8` that
/// remains live until it is popped.
#[no_mangle]
pub extern "C" fn raven_gc_push_root(slot: *mut *mut u8) {
    if slot.is_null() {
        return;
    }
    shadow_guard_enter();
    with_roots(|ctx| ctx.roots.push(slot));
    shadow_guard_exit();
}

/// Objects the program pinned with `raven_gc_keep`, each with its pin
/// count. A pinned object is a root until it is released as often as it
/// was kept, so a closure handed to C stays alive after its Raven caller
/// returns.
fn pinned() -> &'static Mutex<HashMap<usize, usize>> {
    static PINNED: std::sync::OnceLock<Mutex<HashMap<usize, usize>>> = std::sync::OnceLock::new();
    PINNED.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Pin `obj` (a GC object pointer) as a root. Null is ignored.
#[no_mangle]
pub extern "C" fn raven_gc_keep(obj: *mut u8) {
    if obj.is_null() {
        return;
    }
    *lock(pinned()).entry(obj as usize).or_insert(0) += 1;
}

/// Undo one `raven_gc_keep` of `obj`. Releasing an object that is not
/// pinned does nothing.
#[no_mangle]
pub extern "C" fn raven_gc_release(obj: *mut u8) {
    let mut map = lock(pinned());
    if let Some(n) = map.get_mut(&(obj as usize)) {
        *n -= 1;
        if *n == 0 {
            map.remove(&(obj as usize));
        }
    }
}

/// Pop the last `n` root slots off the shadow stack.
///
/// Popping more slots than are registered clears the stack rather than
/// underflowing.
#[no_mangle]
pub extern "C" fn raven_gc_pop_roots(n: usize) {
    shadow_guard_enter();
    with_roots(|ctx| {
        let new_len = ctx.roots.len().saturating_sub(n);
        ctx.roots.truncate(new_len);
    });
    shadow_guard_exit();
}

/// Register a frame's root array on the shadow stack.
///
/// `roots` points to `count` contiguous slot addresses, each the
/// address of a stack local that holds a GC pointer (or null). The
/// array must outlive the matching `raven_gc_leave_frame` call (it
/// normally lives in the caller's frame). Frames nest in strict
/// last-in-first-out order.
///
/// # Safety
///
/// `roots` must point to `count` readable, properly aligned
/// `*mut *mut u8` entries, each of which stays live until the matching
/// `raven_gc_leave_frame`.
#[no_mangle]
pub extern "C" fn raven_gc_enter_frame(roots: *mut *mut u8, count: usize) {
    let in_raven = IN_RAVEN.with(|r| r.get());
    if !in_raven {
        COORDINATOR.enter_unsafe();
    }
    with_roots(|ctx| {
        ctx.frames.push(ctx.roots.len());
        if !roots.is_null() && count > 0 {
            // Each entry is the address of a stack local holding a GC pointer.
            // SAFETY: caller guarantees `roots` has `count` entries.
            let slots = unsafe { std::slice::from_raw_parts(roots as *const RootSlot, count) };
            ctx.roots.extend_from_slice(slots);
        }
    });
    if !in_raven {
        COORDINATOR.exit_unsafe();
    }
}

/// The compiled program's accessor for its thread-local chain head, or 0.
static CHAIN_ACCESSOR: AtomicUsize = AtomicUsize::new(0);

type ChainAccessor = extern "C" fn() -> *mut *mut FrameRec;

fn chain_accessor() -> Option<ChainAccessor> {
    match CHAIN_ACCESSOR.load(Ordering::Acquire) {
        0 => None,
        // SAFETY: only `raven_gc_set_chain_accessor` stores a nonzero value,
        // and it stores a function pointer of this type.
        f => Some(unsafe { std::mem::transmute::<usize, ChainAccessor>(f) }),
    }
}

/// Register the compiled program's accessor for the thread-local head of its
/// root record chain. Compiled code pushes and pops records (see
/// [`FrameRec`]) on that head inline; the collector and the scheduler reach
/// it through each thread's context. Called once at program entry.
#[no_mangle]
pub extern "C" fn raven_gc_set_chain_accessor(f: ChainAccessor) {
    CHAIN_ACCESSOR.store(f as usize, Ordering::Release);
    with_roots(|ctx| ctx.chain_slot = f());
}

/// The calling thread's chain head slot, for code that cannot use a
/// thread-local of its own (the REPL's JIT-compiled code).
#[no_mangle]
pub extern "C" fn raven_gc_chain_head_slot() -> *mut *mut FrameRec {
    with_roots(|ctx| ctx.head_slot())
}

/// Unregister the most recently registered frame, truncating the shadow
/// stack back to the boundary recorded by the matching
/// `raven_gc_enter_frame`.
///
/// A call with no open frame is a no-op.
#[no_mangle]
pub extern "C" fn raven_gc_leave_frame() {
    let in_raven = IN_RAVEN.with(|r| r.get());
    if !in_raven {
        COORDINATOR.enter_unsafe();
    }
    with_roots(|ctx| {
        if let Some(boundary) = ctx.frames.pop() {
            let target = boundary.min(ctx.roots.len());
            ctx.roots.truncate(target);
        }
    });
    if !in_raven {
        COORDINATOR.exit_unsafe();
    }
}

/// Register a struct type's GC pointer descriptor.
///
/// `type_id` is the small integer id the back-end assigns to one
/// monomorphic struct type; `ptr_mask` has bit `i` set when field slot
/// `i` holds a GC pointer the collector traces. Registering the same id
/// twice overwrites the prior descriptor, which is harmless because the
/// back-end always registers the same mask for a given id. The back-end
/// emits these calls in the program entry point before any struct is
/// allocated, so every struct the collector ever sees has a descriptor.
/// Per-struct-type GC pointer descriptors, keyed by the type id the back-end
/// assigns each monomorphic struct. The value is a bitmask where bit `i` is set
/// when field slot `i` holds a GC pointer the collector must trace.
///
/// This is process-global, not thread-local: the back-end registers every
/// struct type once in the program entry point (on the main thread), but a
/// goroutine collects its own heap on a worker thread and must see the same
/// descriptors. A thread-local table left worker collections with an empty map,
/// so struct fields went untraced and were freed while live. Registration runs
/// before any goroutine spawns, so after startup the map is read-only and the
/// read lock never contends.
fn struct_descriptors() -> &'static std::sync::RwLock<HashMap<u32, u64>> {
    static DESCRIPTORS: std::sync::OnceLock<std::sync::RwLock<HashMap<u32, u64>>> =
        std::sync::OnceLock::new();
    DESCRIPTORS.get_or_init(|| std::sync::RwLock::new(HashMap::new()))
}

#[no_mangle]
pub extern "C" fn raven_struct_register(type_id: u32, ptr_mask: u64) {
    struct_descriptors()
        .write()
        .unwrap()
        .insert(type_id, ptr_mask);
}

/// Per-variant GC pointer descriptors for enum types, keyed by the enum's type
/// id and then by the variant discriminant. Unlike a struct, an enum's pointer
/// layout depends on the active variant: variant A may hold a `String` (a GC
/// pointer) in a slot where variant B holds a `Float` (a scalar). A single
/// per-type mask (the union) would trace the scalar's bits as a pointer, so the
/// collector selects the mask by the value's discriminant instead. An enum's id
/// appears only here, never in [`struct_descriptors`], so a present entry marks
/// the value as an enum.
fn enum_descriptors() -> &'static std::sync::RwLock<HashMap<u32, HashMap<u32, u64>>> {
    static ENUM_DESCRIPTORS: std::sync::OnceLock<
        std::sync::RwLock<HashMap<u32, HashMap<u32, u64>>>,
    > = std::sync::OnceLock::new();
    ENUM_DESCRIPTORS.get_or_init(|| std::sync::RwLock::new(HashMap::new()))
}

/// Register the GC pointer mask of one enum variant. `type_id` is the enum
/// type's id (shared by every variant); `variant` is the discriminant; `mask`
/// has bit `slot` set when that slot of this variant holds a GC pointer (slot 0
/// is the discriminant and is never a pointer). The back end emits one call per
/// constructed variant in the program entry point, before any value is built.
///
/// # Safety
///
/// Called only from the generated entry shim with back-end-computed arguments.
#[no_mangle]
pub extern "C" fn raven_enum_register(type_id: u32, variant: u32, mask: u64) {
    enum_descriptors()
        .write()
        .unwrap()
        .entry(type_id)
        .or_default()
        .insert(variant, mask);
}

/// Pointer bits for slots 64 and up of types wider than 64 slots, keyed by
/// `(type_id, variant)` (variant 0 for a struct). Index `w` of the value holds
/// the word for slots `64 * w` to `64 * w + 63`; index 0 is unused because the
/// first word lives in the ordinary descriptor.
type WideDescriptors = std::sync::RwLock<HashMap<(u32, u32), Vec<u64>>>;

fn wide_descriptors() -> &'static WideDescriptors {
    static WIDE: std::sync::OnceLock<WideDescriptors> = std::sync::OnceLock::new();
    WIDE.get_or_init(|| std::sync::RwLock::new(HashMap::new()))
}

/// Register one word of pointer bits (`word >= 1`, covering slots `64 * word`
/// on) for a struct (`variant` 0) or an enum variant wider than 64 slots. The
/// back end emits these in the entry shim next to the ordinary descriptors.
#[no_mangle]
pub extern "C" fn raven_gc_register_wide(type_id: u32, variant: u32, word: u32, bits: u64) {
    if word == 0 {
        return;
    }
    let mut map = wide_descriptors().write().unwrap();
    let words = map.entry((type_id, variant)).or_default();
    let w = word as usize;
    if words.len() <= w {
        words.resize(w + 1, 0);
    }
    words[w] |= bits;
}

/// Number of root slots currently registered. Test and diagnostic aid.
#[cfg(test)]
pub(crate) fn root_count() -> usize {
    with_roots(|ctx| ctx.roots.len())
}

/// Allocate a zeroed object body of `size` bytes aligned to `align`,
/// register it with the collector, and return its base pointer.
///
/// `tag` is the kind's `TAG_*` constant; the constructor writes the
/// full header into the returned memory. The body is zero-filled so an
/// object that is registered before its fields are written never holds
/// a stale pointer the collector might follow. Owned buffers (string
/// bytes, list elements, and so on) are allocated separately through
/// `raven_alloc` and are not registered.
///
/// Returns null on allocation failure or invalid layout.
///
/// # Safety
///
/// The caller (a constructor) must initialise the object header at the
/// returned pointer before the next collection can observe it.
#[no_mangle]
pub extern "C" fn raven_gc_alloc(size: usize, align: usize, tag: u32) -> *mut u8 {
    let _ = tag;
    // Allocation is a safepoint for an in-Raven thread: the shadow stack is
    // complete here, so if another thread is collecting, park until it finishes
    // rather than mutate the heap underneath it. The common case (no collection
    // pending) is a single atomic load that short-circuits the thread-local
    // check. Only in-Raven threads poll: an in-native thread (the test harness)
    // is not in the running set, so parking it would make the collector wait
    // for `parked == running` forever.
    if COORDINATOR.stop_pending() && IN_RAVEN.with(|r| r.get()) {
        COORDINATOR.safepoint();
    }
    // Collect before serving an allocation that would cross the
    // threshold, so the heap stays a bounded multiple of the live set.
    let over = ALLOC.with(|a| budget_spent(a, size));
    if over {
        collect();
    }
    if size <= SMALL_MAX && align <= SLOT_ALIGN {
        let class = size_class(size);
        let ptr = ALLOC.with(|a| {
            a.bytes.set(a.bytes.get() + CLASS_SIZES[class]);
            a.live.set(a.live.get() + 1);
            a.pages.borrow_mut().alloc(class)
        });
        return ptr;
    }
    let Ok(layout) = std::alloc::Layout::from_size_align(size.max(1), align) else {
        return std::ptr::null_mut();
    };
    // SAFETY: the layout has a non-zero size.
    let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
    if ptr.is_null() {
        return std::ptr::null_mut();
    }
    ALLOC.with(|a| {
        a.heap.borrow_mut().push(ptr as *mut ObjectHeader);
        a.bytes.set(a.bytes.get() + size);
        a.live.set(a.live.get() + 1);
    });
    ptr
}

/// Free a single object: its owned buffers, then its body. Decrements
/// the live counters by the body size and one object.
///
/// # Safety
///
/// `header` must point to a live object registered with the collector
/// and not yet freed.
#[cfg(test)]
unsafe fn free_one(header: *mut ObjectHeader) {
    // SAFETY: caller guarantees `header` is a live registered object.
    let (size, align) = unsafe { object_body_layout(header) };
    // SAFETY: same guarantee; release owned buffers before the body.
    unsafe { free_object_buffers(header) };
    raven_dealloc(header as *mut u8, size.max(1), align);
    ALLOC.with(|a| {
        a.bytes.set(a.bytes.get().saturating_sub(size));
        a.live.set(a.live.get().saturating_sub(1));
    });
}

/// Force a full mark-and-sweep collection regardless of the threshold.
///
/// Marks from every shadow-stack root, frees every unmarked object, and
/// resets the threshold to a multiple of the surviving live bytes.
/// Exposed for deterministic testing and for any future explicit
/// collection point; the compiled program never needs to call it.
#[no_mangle]
pub extern "C" fn raven_gc_collect() {
    collect_as(Kind::Full);
}

/// Force a young collection (a full one if nothing has been collected yet).
/// For tests of the write barrier.
#[no_mangle]
pub extern "C" fn raven_gc_collect_young() {
    collect_as(Kind::Young);
}

/// Run one full mark-and-sweep cycle.
///
/// Stops the world first, so the cross-thread root scan in `mark` reads every
/// thread's shadow stack while it is quiescent (parked at a safepoint, or its
/// mutations drained). `mark` reaches objects another thread holds through the
/// shared registry; `sweep` frees only this thread's own heap, so a collection
/// never frees an object another thread allocated. A single-threaded program
/// has no other thread, so the stop returns at once.
fn collect() {
    collect_as(Kind::Auto);
}

/// What a collection may do: decide by the heap's state, or force one kind.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Auto,
    Young,
    Full,
}

fn collect_as(kind: Kind) {
    // An in-Raven thread must leave the running set before stopping the world,
    // or `stop_the_world` would wait for it (itself) to park. A test-harness
    // thread is not in the running set and skips this.
    let was_running = IN_RAVEN.with(|r| r.get());
    if was_running {
        COORDINATOR.exit_running();
    }
    let started = gc_trace().then(std::time::Instant::now);
    COORDINATOR.stop_the_world();
    if verify_enabled() {
        verify_remembered_set();
    }
    let young = OLD_EPOCH.load(Ordering::Relaxed) != 0
        && match kind {
            Kind::Full => false,
            Kind::Young => true,
            Kind::Auto => {
                // Old objects that die are only found by a full collection,
                // so one also runs after enough allocation even when little
                // is promoted.
                let old = shared_floor().max(LIVE_AFTER_FULL.load(Ordering::Relaxed));
                was_running
                    && generational()
                    && PROMOTED.load(Ordering::Relaxed) < old
                    && SINCE_FULL
                        .load(Ordering::Relaxed)
                        .saturating_add(ALLOCATED.load(Ordering::Relaxed))
                        < old.saturating_mul(FULL_EVERY)
            }
        };
    // A full collection takes a fresh epoch: survivors from the previous cycle
    // carry the old one and so count as unmarked, which removes a separate
    // clear-marks pass. A young collection keeps the old epoch, so objects
    // that survived earlier collections stay marked and are not traced again.
    let epoch = if young {
        OLD_EPOCH.load(Ordering::Relaxed)
    } else {
        next_epoch()
    };
    CURRENT_EPOCH.with(|e| e.set(epoch));
    let promoted = mark(young);
    let marked = started.map(|_| std::time::Instant::now());
    // Sweeping during allocation saves pause time when most young objects
    // died. When many survived, their pages yield few free slots, and
    // sweeping them in parallel now costs less than one thread doing it
    // later.
    let sweep_as = if !young {
        Sweep::Full
    } else if promoted.saturating_mul(4) > ALLOCATED.load(Ordering::Relaxed) {
        Sweep::Young
    } else {
        Sweep::Lazy
    };
    let live = sweep(sweep_as);
    clear_remembered();
    if young {
        PROMOTED.fetch_add(promoted, Ordering::Relaxed);
        SINCE_FULL.fetch_add(ALLOCATED.load(Ordering::Relaxed), Ordering::Relaxed);
    } else {
        OLD_EPOCH.store(epoch, Ordering::Relaxed);
        PROMOTED.store(0, Ordering::Relaxed);
        SINCE_FULL.store(0, Ordering::Relaxed);
        LIVE_AFTER_FULL.store(live, Ordering::Relaxed);
    }
    free_retired();
    LIVE_AFTER_GC.store(LIVE_AFTER_FULL.load(Ordering::Relaxed), Ordering::Relaxed);
    ALLOCATED.store(0, Ordering::Relaxed);
    ALLOC.with(|a| {
        a.pending.set(0);
        a.threshold
            .set(collection_floor().max(a.bytes.get().saturating_mul(2)));
    });
    COORDINATOR.resume_the_world();
    if let Some(t) = started {
        let pause = t.elapsed();
        let n = GC_TRACE_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        let max = GC_TRACE_MAX_US
            .fetch_max(pause.as_micros() as usize, Ordering::Relaxed)
            .max(pause.as_micros() as usize);
        let mark_ms = marked.map_or(0.0, |m| (m - t).as_secs_f64() * 1000.0);
        if !gc_trace_summary_only() {
            let what = if young {
                format!("young, promoted {} KiB", promoted / 1024)
            } else {
                format!("full, live {} KiB", live / 1024)
            };
            eprintln!(
                "gc #{n}: pause {:.2} ms (mark {mark_ms:.2} ms, max {:.2} ms), {what}",
                pause.as_secs_f64() * 1000.0,
                max as f64 / 1000.0,
            );
        }
        record_pause(pause.as_micros() as u64);
    }
    if was_running {
        COORDINATOR.enter_running();
    }
}

static GC_TRACE_COUNT: AtomicUsize = AtomicUsize::new(0);
static GC_TRACE_MAX_US: AtomicUsize = AtomicUsize::new(0);

/// Pause counts in log-linear buckets of microseconds (8 per power of two),
/// so the summary needs no per-collection history.
struct PauseStats {
    count: u64,
    total_us: u64,
    max_us: u64,
    buckets: [u64; 512],
}

static PAUSES: Mutex<PauseStats> = Mutex::new(PauseStats {
    count: 0,
    total_us: 0,
    max_us: 0,
    buckets: [0; 512],
});

fn pause_bucket(us: u64) -> usize {
    if us < 8 {
        return us as usize;
    }
    let e = 63 - us.leading_zeros() as u64;
    ((e - 2) * 8 + ((us >> (e - 3)) & 7)) as usize
}

/// The largest pause a bucket holds.
fn pause_bucket_top(i: usize) -> u64 {
    if i < 8 {
        return i as u64;
    }
    let e = (i / 8 + 2) as u64;
    let low = (8 + (i % 8) as u64) << (e - 3);
    low + ((1 << (e - 3)) - 1)
}

extern "C" {
    fn atexit(f: extern "C" fn()) -> std::ffi::c_int;
}

fn record_pause(us: u64) {
    static REGISTER: std::sync::Once = std::sync::Once::new();
    // SAFETY: registers a plain function with the C runtime.
    REGISTER.call_once(|| unsafe {
        atexit(print_pause_summary);
    });
    let mut p = lock(&PAUSES);
    p.count += 1;
    p.total_us += us;
    p.max_us = p.max_us.max(us);
    p.buckets[pause_bucket(us)] += 1;
}

extern "C" fn print_pause_summary() {
    let p = lock(&PAUSES);
    if p.count == 0 {
        return;
    }
    let ms = |us: u64| us as f64 / 1000.0;
    let at = |q: f64| {
        let want = ((p.count - 1) as f64 * q).round() as u64 + 1;
        let mut seen = 0;
        for (i, &n) in p.buckets.iter().enumerate() {
            seen += n;
            if seen >= want {
                return pause_bucket_top(i).min(p.max_us);
            }
        }
        p.max_us
    };
    use std::io::Write;
    // An exit hook cannot unwind, so a failed write is ignored.
    let _ = writeln!(
        std::io::stderr(),
        "gc summary: {} collections, total {:.2} ms, p50 {:.2} ms, p99 {:.2} ms, max {:.2} ms",
        p.count,
        ms(p.total_us),
        ms(at(0.5)),
        ms(at(0.99)),
        ms(p.max_us)
    );
}

/// `RAVEN_GC_TRACE=summary` prints only the summary at exit.
fn gc_trace_summary_only() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RAVEN_GC_TRACE").is_some_and(|v| v == "summary"))
}

/// Whether `RAVEN_GC_TRACE` is set: each collection then reports its pause
/// on stderr, and the program prints a pause summary when it exits.
fn gc_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RAVEN_GC_TRACE").is_some_and(|v| v != "0"))
}

/// A pointer to an object header that may cross to a mark helper thread.
#[derive(Clone, Copy)]
#[repr(transparent)]
struct ObjPtr(*mut ObjectHeader);

/// Pointer slots still to visit: a part of a list's element buffer. Every
/// slot is null or a pointer the list once held (the buffer is zero-filled
/// when allocated).
#[derive(Clone, Copy)]
struct Slice(*const *mut u8, usize);

// SAFETY: marking runs with the world stopped; pointees are only read, and
// mark words are updated atomically when helpers run.
unsafe impl Send for ObjPtr {}
// SAFETY: as above.
unsafe impl Send for Slice {}

/// List slots scanned as one unit of mark work.
const SLICE_SLOTS: usize = 4096;

/// How the collector finds the pointer slots of one struct or enum type.
enum Layout {
    Struct(u64),
    /// Masks by variant discriminant.
    Enum(Vec<u64>),
    EnumSparse(HashMap<u32, u64>),
}

/// The struct and enum pointer masks, copied out of their locked registries
/// once per collection so tracing an object takes no lock.
struct Masks {
    dense: Vec<Option<Layout>>,
    sparse: HashMap<u32, Layout>,
    wide: HashMap<(u32, u32), Vec<u64>>,
}

const DENSE_TYPE_IDS: usize = 1 << 16;

impl Masks {
    fn snapshot() -> Masks {
        let mut m = Masks {
            dense: Vec::new(),
            sparse: HashMap::new(),
            wide: wide_descriptors().read().unwrap().clone(),
        };
        for (&id, &mask) in struct_descriptors().read().unwrap().iter() {
            m.insert(id, Layout::Struct(mask));
        }
        for (&id, variants) in enum_descriptors().read().unwrap().iter() {
            let max = variants.keys().copied().max().unwrap_or(0) as usize;
            let layout = if max < DENSE_TYPE_IDS {
                let mut v = vec![0; max + 1];
                for (&d, &mask) in variants {
                    v[d as usize] = mask;
                }
                Layout::Enum(v)
            } else {
                Layout::EnumSparse(variants.clone())
            };
            m.insert(id, layout);
        }
        m
    }

    fn insert(&mut self, id: u32, layout: Layout) {
        let i = id as usize;
        if i < DENSE_TYPE_IDS {
            if self.dense.len() <= i {
                self.dense.resize_with(i + 1, || None);
            }
            self.dense[i] = Some(layout);
        } else {
            self.sparse.insert(id, layout);
        }
    }

    fn layout(&self, type_id: u32) -> Option<&Layout> {
        match self.dense.get(type_id as usize) {
            Some(l) => l.as_ref(),
            None => self.sparse.get(&type_id),
        }
    }

    /// The pointer words past the first of a value wider than 64 slots, or
    /// `None` when it has no pointer field past slot 63.
    ///
    /// # Safety
    ///
    /// `fields` must point at the value's first field slot.
    unsafe fn wide(&self, type_id: u32, fields: *const u8) -> Option<&[u64]> {
        if self.wide.is_empty() {
            return None;
        }
        let variant = match self.layout(type_id) {
            // SAFETY: an enum always has slot 0 (the discriminant).
            Some(Layout::Enum(_) | Layout::EnumSparse(_)) => unsafe {
                *(fields as *const usize) as u32
            },
            _ => 0,
        };
        self.wide.get(&(type_id, variant)).map(|v| v.as_slice())
    }

    /// The pointer mask of a struct value whose fields start at `fields`.
    ///
    /// # Safety
    ///
    /// `fields` must point at the value's first field slot.
    unsafe fn mask(&self, type_id: u32, fields: *const u8) -> u64 {
        match self.layout(type_id) {
            None => 0,
            Some(Layout::Struct(m)) => *m,
            Some(Layout::Enum(v)) => {
                // SAFETY: an enum always has slot 0 (the discriminant).
                let disc = unsafe { *(fields as *const usize) } as u32;
                v.get(disc as usize).copied().unwrap_or(0)
            }
            Some(Layout::EnumSparse(v)) => {
                // SAFETY: as above.
                let disc = unsafe { *(fields as *const usize) } as u32;
                v.get(&disc).copied().unwrap_or(0)
            }
        }
    }
}

/// Objects traced on the collecting thread before helpers are started. A
/// small heap finishes inside this budget and never pays for threads.
const SERIAL_MARK_BUDGET: usize = 1 << 16;
/// Objects a busy helper hands to the shared pool at a time.
const MARK_CHUNK: usize = 512;

/// One thread's marking state. `ATOMIC` is set when helpers mark
/// concurrently, so claiming an object must be a single atomic swap.
struct Marker<'a, const ATOMIC: bool> {
    epoch: u32,
    masks: &'a Masks,
    work: Vec<ObjPtr>,
    slices: Vec<Slice>,
    /// Whether to add up the bytes of the objects this marker claims, which
    /// a young collection promotes.
    count: bool,
    promoted: usize,
}

impl<'a, const ATOMIC: bool> Marker<'a, ATOMIC> {
    /// Stamp `object` with the epoch and queue it, unless it is null or
    /// already stamped this cycle.
    #[inline]
    fn mark(&mut self, object: *mut ObjectHeader) {
        if object.is_null() {
            return;
        }
        // SAFETY: a registered object pointer is a live header.
        let bits = unsafe { std::ptr::addr_of_mut!((*object).gc_bits) };
        let stamp = self.epoch | LOG_BIT;
        let claimed = if ATOMIC {
            // SAFETY: `gc_bits` is an aligned u32 that every marking thread
            // accesses atomically while helpers run.
            let a = unsafe { AtomicU32::from_ptr(bits) };
            a.load(Ordering::Relaxed) & EPOCH_MASK != self.epoch
                && a.swap(stamp, Ordering::Relaxed) & EPOCH_MASK != self.epoch
        } else {
            // SAFETY: as above; only this thread marks.
            unsafe {
                if *bits & EPOCH_MASK == self.epoch {
                    false
                } else {
                    *bits = stamp;
                    true
                }
            }
        };
        if claimed {
            if self.count {
                // SAFETY: a claimed object is a live header.
                self.promoted += unsafe {
                    object_body_layout(object).0 + crate::object::object_buffer_bytes(object)
                };
            }
            self.work.push(ObjPtr(object));
        }
    }

    fn new(epoch: u32, masks: &'a Masks, work: Work, count: bool) -> Self {
        Marker {
            epoch,
            masks,
            work: work.objects,
            slices: work.slices,
            count,
            promoted: 0,
        }
    }

    fn take_work(&mut self) -> Work {
        Work {
            objects: std::mem::take(&mut self.work),
            slices: std::mem::take(&mut self.slices),
        }
    }

    /// Trace one queued object or scan one slice. Returns how many slots or
    /// objects that covered, zero when this thread has nothing queued.
    fn step(&mut self) -> usize {
        if let Some(ObjPtr(object)) = self.work.pop() {
            // SAFETY: every queued object was reached from a root.
            unsafe { self.trace(object) };
            return 1;
        }
        let Some(Slice(slots, len)) = self.slices.pop() else {
            return 0;
        };
        for i in 0..len {
            // SAFETY: a queued slice lies inside a live list's buffer.
            self.visit(unsafe { slots.add(i) });
        }
        len
    }

    /// Mark what a slot that may hold a GC pointer points at.
    #[inline]
    fn visit(&mut self, slot: *const *mut u8) {
        // SAFETY: callers pass a readable pointer slot.
        let child = unsafe { *slot } as *mut ObjectHeader;
        self.mark(child);
    }

    /// Trace one already-marked object, queueing its newly marked children.
    ///
    /// # Safety
    ///
    /// `object` must be a live registered header.
    unsafe fn trace(&mut self, object: *mut ObjectHeader) {
        let masks = self.masks;
        // SAFETY: as the caller guarantees.
        unsafe { trace_children(object, masks, self) };
    }
}

impl<const ATOMIC: bool> ChildVisitor for Marker<'_, ATOMIC> {
    #[inline]
    fn slot(&mut self, slot: *const *mut u8) {
        self.visit(slot);
    }

    /// A long list is scanned in slices, so other mark threads can take part
    /// of it.
    fn slots(&mut self, slots: *const *mut u8, count: usize) {
        let mut at = 0;
        while at < count {
            let len = (count - at).min(SLICE_SLOTS);
            // SAFETY: the slice lies inside the `count` slots.
            self.slices.push(Slice(unsafe { slots.add(at) }, len));
            at += len;
        }
    }
}

/// Receives the GC pointer slots of one object.
trait ChildVisitor {
    fn slot(&mut self, slot: *const *mut u8);

    /// `count` consecutive slots of a list's element buffer.
    fn slots(&mut self, slots: *const *mut u8, count: usize) {
        for i in 0..count {
            // SAFETY: the caller passes `count` readable slots.
            self.slot(unsafe { slots.add(i) });
        }
    }
}

/// Visit the slots of `object` that may hold GC pointers, per
/// `docs/specs/object-layout.md`.
///
/// # Safety
///
/// `object` must be a live registered header.
#[inline(always)]
unsafe fn trace_children<V: ChildVisitor>(object: *mut ObjectHeader, masks: &Masks, v: &mut V) {
    // SAFETY: the caller guarantees a live header.
    let tag = unsafe { (*object).tag };
    match tag {
        TAG_LIST => {
            let list = object as *const List;
            // SAFETY: tag confirms the List layout.
            // Every slot up to `cap` is traced, not just `len`: an unlocked
            // push racing a pop can raise `len` back over slots that were
            // popped, so those must still point at live objects.
            let (flag, cap, elements) = unsafe {
                (
                    (*list).elements_are_gc_ptrs,
                    (*list).header.cap,
                    (*list).elements,
                )
            };
            if flag != 0 && !elements.is_null() {
                v.slots(elements as *const *mut u8, cap as usize);
            }
        }
        TAG_MAP => {
            let map = object as *const Map;
            // SAFETY: tag confirms the Map layout.
            let (keys_flag, values_flag, bucket_count, buckets) = unsafe {
                (
                    (*map).keys_are_gc_ptrs,
                    (*map).values_are_gc_ptrs,
                    (*map).bucket_count,
                    (*map).buckets,
                )
            };
            if !buckets.is_null() && (keys_flag != 0 || values_flag != 0) {
                for i in 0..bucket_count as usize {
                    // SAFETY: `buckets` holds `bucket_count` slots.
                    let entry = unsafe { buckets.add(i) } as *const MapEntry;
                    // SAFETY: each entry slot is initialised.
                    let key = unsafe { (*entry).key };
                    if key.is_null() {
                        continue; // empty or tombstoned slot
                    }
                    if keys_flag != 0 {
                        v.slot(unsafe { std::ptr::addr_of!((*entry).key) });
                    }
                    if values_flag != 0 {
                        v.slot(unsafe { std::ptr::addr_of!((*entry).value) });
                    }
                }
            }
        }
        TAG_SET => {
            let set = object as *const Set;
            // SAFETY: tag confirms the Set layout.
            let (flag, bucket_count, buckets) = unsafe {
                (
                    (*set).elements_are_gc_ptrs,
                    (*set).bucket_count,
                    (*set).buckets,
                )
            };
            if flag != 0 && !buckets.is_null() {
                for i in 0..bucket_count as usize {
                    // SAFETY: `buckets` holds `bucket_count` slots.
                    let entry = unsafe { buckets.add(i) } as *const SetEntry;
                    // SAFETY: each entry slot is initialised.
                    let element = unsafe { (*entry).element };
                    if element.is_null() {
                        continue; // empty or tombstoned slot
                    }
                    v.slot(unsafe { std::ptr::addr_of!((*entry).element) });
                }
            }
        }
        TAG_CLOSURE => {
            let closure = object as *const Closure;
            // SAFETY: tag confirms the Closure layout.
            let (ptr_count, captures) =
                unsafe { ((*closure).capture_ptr_count, (*closure).captures) };
            if ptr_count != 0 && !captures.is_null() {
                let slots = captures as *const *mut u8;
                for i in 0..ptr_count as usize {
                    // SAFETY: the first `ptr_count` capture slots are
                    // pointer-sized GC pointers placed by lowering.
                    v.slot(unsafe { slots.add(i) });
                }
            }
        }
        TAG_BOX => {
            // SAFETY: tag confirms the Box layout; the flag sits at the
            // header's start and the payload at BOX_PAYLOAD_OFFSET.
            let flag = unsafe { (*(object as *const crate::object::Box)).payload_is_gc_ptr };
            if flag != 0 {
                let payload = (object as *const u8).wrapping_add(BOX_PAYLOAD_OFFSET);
                v.slot(payload as *const *mut u8);
            }
        }
        TAG_STRUCT => {
            // SAFETY: tag confirms the struct layout. `len` is the field
            // count and `cap` is the per-type descriptor id.
            let (field_count, type_id) = unsafe { ((*object).len, (*object).cap) };
            let fields = (object as *const u8).wrapping_add(STRUCT_FIELDS_OFFSET);
            // An enum's pointer layout depends on its active variant, so select
            // the mask by the discriminant in slot 0; a plain struct uses its
            // single per-type mask. Without this, a scalar payload (a `Float` in
            // one variant) sharing a slot with a pointer payload (a `String` in
            // another) would be traced as a pointer and corrupt the collector.
            // SAFETY: `fields` is this value's first field slot.
            let mask = unsafe { masks.mask(type_id, fields) };
            if mask != 0 {
                // The first word covers slots 0 to 63; wider values keep the
                // rest in the wide table below.
                let traced = (field_count as usize).min(64);
                for i in 0..traced {
                    if mask & (1u64 << i) != 0 {
                        let slot = fields.wrapping_add(i * STRUCT_FIELD_SLOT);
                        v.slot(slot as *const *mut u8);
                    }
                }
            }
            if field_count > 64 {
                // SAFETY: as above.
                if let Some(words) = unsafe { masks.wide(type_id, fields) } {
                    let count = field_count as usize;
                    for (w, &bits) in words.iter().enumerate().skip(1) {
                        let mut bits = bits;
                        while bits != 0 {
                            let i = w * 64 + bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            if i < count {
                                let slot = fields.wrapping_add(i * STRUCT_FIELD_SLOT);
                                v.slot(slot as *const *mut u8);
                            }
                        }
                    }
                }
            }
        }
        // TAG_STRING and unknown tags own no GC pointers.
        _ => {}
    }
}

/// Mark phase: starting from every root, stamp every reachable object with the
/// current collection epoch. Tracing uses explicit work stacks so a deep or
/// cyclic graph cannot overflow the native stack. A large heap is marked by
/// several threads once the serial budget runs out.
/// A young collection marks with the old epoch, so it stops at objects that
/// are already old, and traces the objects the write barrier logged. Returns
/// the bytes a young collection promoted.
fn mark(young: bool) -> usize {
    let epoch = CURRENT_EPOCH.with(|e| e.get());
    let masks = Masks::snapshot();
    let mut m = Marker::<false>::new(epoch, &masks, Work::default(), young);
    if young {
        for object in take_remembered() {
            // SAFETY: a logged object was live when it was logged, and nothing
            // has been freed since; the world is stopped.
            unsafe {
                if (*object).gc_bits & EPOCH_MASK == epoch {
                    (*object).gc_bits |= LOG_BIT;
                    m.work.push(ObjPtr(object));
                }
            }
        }
    }
    for_each_root(|object| m.mark(object));
    for &obj in lock(pinned()).keys() {
        m.mark(obj as *mut ObjectHeader);
    }
    // Roots of every parked goroutine and every buffered channel value. The
    // running goroutine's frames are in its registered root context (marked
    // above); the hook is set only after a scheduler starts.
    let hook_addr = EXTRA_ROOTS_HOOK.load(Ordering::Acquire);
    if hook_addr != 0 {
        // SAFETY: the address was stored by `set_extra_roots_hook` from a valid
        // `ExtraRootsHook` function pointer, which lives for the whole program.
        let hook: ExtraRootsHook =
            unsafe { std::mem::transmute::<usize, ExtraRootsHook>(hook_addr) };
        let mut visit = |slot: RootSlot| {
            if !slot.is_null() {
                // SAFETY: the scheduler only hands the collector live slot
                // addresses from parked chains and channel buffers.
                m.mark(unsafe { *slot } as *mut ObjectHeader);
            }
        };
        hook(&mut visit);
    }
    let mut done = 0;
    while done < SERIAL_MARK_BUDGET {
        match m.step() {
            0 => break,
            n => done += n,
        }
    }
    let rest = m.take_work();
    let mut promoted = m.promoted;
    if !rest.is_empty() {
        promoted += parallel_mark(epoch, &masks, rest, young);
    }
    promoted
}

/// Queued mark work: objects to trace and list slices to scan.
#[derive(Default)]
struct Work {
    objects: Vec<ObjPtr>,
    slices: Vec<Slice>,
}

impl Work {
    fn is_empty(&self) -> bool {
        self.objects.is_empty() && self.slices.is_empty()
    }
}

/// Work shared between mark threads.
struct MarkPool {
    chunks: Mutex<Vec<Work>>,
    pooled: AtomicUsize,
    idle: AtomicUsize,
    threads: usize,
}

impl MarkPool {
    fn give(&self, chunk: Work) {
        let mut chunks = lock(&self.chunks);
        chunks.push(chunk);
        self.pooled.store(chunks.len(), Ordering::Release);
    }

    fn take(&self) -> Option<Work> {
        if self.pooled.load(Ordering::Acquire) == 0 {
            return None;
        }
        let mut chunks = lock(&self.chunks);
        let c = chunks.pop();
        self.pooled.store(chunks.len(), Ordering::Release);
        c
    }
}

/// Returns the bytes promoted when `count` is set.
fn parallel_mark(epoch: u32, masks: &Masks, work: Work, count: bool) -> usize {
    let threads = gc_threads();
    if threads <= 1 {
        let mut m = Marker::<false>::new(epoch, masks, work, count);
        while m.step() > 0 {}
        return m.promoted;
    }
    let pool = MarkPool {
        chunks: Mutex::new(Vec::new()),
        pooled: AtomicUsize::new(0),
        idle: AtomicUsize::new(0),
        threads,
    };
    let run = |work: Work| -> usize {
        let mut m = Marker::<true>::new(epoch, masks, work, count);
        let mut promoted = 0;
        loop {
            while m.step() > 0 {
                if pool.pooled.load(Ordering::Relaxed) >= pool.threads {
                    continue;
                }
                if m.slices.len() > 1 {
                    let slice = m.slices.remove(0);
                    pool.give(Work {
                        objects: Vec::new(),
                        slices: vec![slice],
                    });
                } else if m.work.len() > 2 * MARK_CHUNK {
                    let at = m.work.len() - MARK_CHUNK;
                    pool.give(Work {
                        objects: m.work.split_off(at),
                        slices: Vec::new(),
                    });
                }
            }
            if let Some(chunk) = pool.take() {
                promoted += m.promoted;
                m = Marker::new(epoch, masks, chunk, count);
                continue;
            }
            // Out of work: wait for a chunk, or stop once every thread is
            // waiting (no one is left to produce work).
            pool.idle.fetch_add(1, Ordering::AcqRel);
            let mut spins = 0u32;
            loop {
                if pool.pooled.load(Ordering::Acquire) > 0 {
                    pool.idle.fetch_sub(1, Ordering::AcqRel);
                    break;
                }
                if pool.idle.load(Ordering::Acquire) == pool.threads {
                    return promoted + m.promoted;
                }
                spins += 1;
                if spins < 64 {
                    std::hint::spin_loop();
                } else {
                    std::thread::yield_now();
                }
            }
        }
    };
    let run = &run;
    std::thread::scope(|scope| {
        let mut helpers = Vec::new();
        for _ in 1..threads {
            if let Ok(h) =
                std::thread::Builder::new().spawn_scoped(scope, move || run(Work::default()))
            {
                helpers.push(h);
            }
        }
        // A helper the OS refused never counts itself idle, so stand in for it.
        pool.idle
            .fetch_add(threads - 1 - helpers.len(), Ordering::AcqRel);
        let own = run(work);
        own + helpers
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
            .sum::<usize>()
    })
}

/// Sweep phase: free every object not stamped with the current epoch. No
/// clear pass is needed: the next collection takes a fresh epoch, so survivors
/// are implicitly unmarked then.
/// Sweep this thread's heap, the heaps of exited threads, and every other
/// registered heap. Returns the live bytes left across all of them.
fn sweep(sweep_as: Sweep) -> usize {
    let epoch = CURRENT_EPOCH.with(|e| e.get());
    let heaps = lock(&HEAPS);
    adopt_orphans();
    let own = ALLOC.with(|a| a as *const AllocState);
    let mut all: Vec<HeapPtr> = vec![HeapPtr(own)];
    all.extend(heaps.iter().filter(|h| h.0 != own).map(|h| HeapPtr(h.0)));
    let helpers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(all.len());
    if helpers <= 1 {
        // SAFETY: the world is stopped, so each owning thread is parked or
        // outside its heap, and none can unregister while `heaps` is held.
        return all
            .iter()
            .map(|h| unsafe { sweep_heap(&*h.0, epoch, sweep_as) })
            .sum();
    }
    // Heaps are disjoint, so helpers sweep them in parallel, each claiming the
    // next unswept heap.
    let next = AtomicUsize::new(0);
    let all = &all;
    let next = &next;
    let claim = move || {
        let mut live = 0;
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(h) = all.get(i) else { break live };
            // SAFETY: as above; each heap is claimed by exactly one thread.
            live += unsafe { sweep_heap(&*h.0, epoch, sweep_as) };
        }
    };
    std::thread::scope(|scope| {
        // A helper the OS refuses (at its thread limit) is simply skipped: the
        // collecting thread claims heaps too, so every heap is still swept.
        let workers: Vec<_> = (1..helpers)
            .filter_map(|_| std::thread::Builder::new().spawn_scoped(scope, claim).ok())
            .collect();
        let own = claim();
        own + workers
            .into_iter()
            .map(|w| w.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
            .sum::<usize>()
    })
}

/// Free every object in `a` not marked with `epoch`; returns `a`'s live bytes.
///
/// # Safety
///
/// No other thread may touch `a` for the duration of the call.
unsafe fn sweep_heap(a: &AllocState, epoch: u32, sweep_as: Sweep) -> usize {
    // Only a heap whose thread a collection stops can be swept while that
    // thread allocates.
    let sweep = match sweep_as {
        Sweep::Lazy if !a.registered.get() => Sweep::Young,
        other => other,
    };
    let mut pages = a.pages.borrow_mut();
    let (freed_bytes, freed, mut kept_buffers) = pages.sweep(epoch, sweep);
    let (lazy_bytes, lazy) = std::mem::take(&mut pages.lazily_freed);
    drop(pages);
    a.bytes
        .set(a.bytes.get().saturating_sub(freed_bytes + lazy_bytes));
    a.live.set(a.live.get().saturating_sub(freed + lazy));
    let mut heap = a.heap.borrow_mut();
    let mut write = 0usize;
    for read in 0..heap.len() {
        let object = heap[read];
        // SAFETY: every heap entry is a live registered header.
        let marked = unsafe { (*object).gc_bits } & EPOCH_MASK == epoch;
        if marked {
            heap[write] = object;
            write += 1;
            // SAFETY: a marked entry is a live object.
            kept_buffers += unsafe { crate::object::object_buffer_bytes(object) };
        } else {
            // SAFETY: unmarked this cycle and registered in `a`; free it and
            // charge `a`, which may belong to another thread.
            unsafe {
                let (size, align) = object_body_layout(object);
                free_object_buffers(object);
                raven_dealloc(object as *mut u8, size.max(1), align);
                a.bytes.set(a.bytes.get().saturating_sub(size));
            }
            a.live.set(a.live.get().saturating_sub(1));
        }
    }
    heap.truncate(write);
    // The live total sizes the next shared budget, which counts buffer bytes
    // as they are allocated, so it counts the survivors' buffers too.
    a.bytes.get() + kept_buffers
}

fn verify_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RAVEN_GC_VERIFY").is_some_and(|v| v != "0"))
}

/// With `RAVEN_GC_VERIFY=1`, check before each collection that an old object
/// nothing was stored into since the last one (its `LOG_BIT` is still set)
/// points only at old objects, and never at a freed slot. A violation means a
/// store skipped the write barrier, so the program aborts. Runs with the world
/// stopped.
fn verify_remembered_set() {
    let old = OLD_EPOCH.load(Ordering::Relaxed);
    if old == 0 {
        return;
    }
    let masks = Masks::snapshot();
    let heaps = lock(&HEAPS);
    let orphans = lock(&ORPHANS);
    let own = ALLOC.with(|a| a as *const AllocState);
    let mut pages: Vec<PageJob> = Vec::new();
    let mut large: Vec<*mut ObjectHeader> = Vec::new();
    let mut list_errors = 0;
    for h in std::iter::once(own).chain(heaps.iter().map(|h| h.0).filter(|&h| h != own)) {
        // SAFETY: the world is stopped, so no owner touches its heap.
        let a = unsafe { &*h };
        list_errors += a.pages.borrow().free_list_errors();
        pages.extend(a.pages.borrow().page_jobs(Sweep::Full).0);
        large.extend(a.heap.borrow().iter().copied());
    }
    for o in orphans.iter() {
        pages.extend(o.pages.page_jobs(Sweep::Full).0);
        large.extend(o.large.iter().copied());
    }
    if list_errors > 0 {
        eprintln!("raven gc verify: {list_errors} broken free lists");
        std::process::abort();
    }
    let errors = verify_objects(old, &masks, pages, &large);
    if errors > 0 {
        eprintln!("raven gc verify: {errors} missed write barriers");
        std::process::abort();
    }
}

/// Count the slots of unlogged old objects among `pages` and `large` that
/// point at a young object or a freed slot, printing the first few.
fn verify_objects(
    old: u32,
    masks: &Masks,
    mut pages: Vec<PageJob>,
    large: &[*mut ObjectHeader],
) -> usize {
    pages.sort_by_key(|j| j.page as usize);
    let large_set: std::collections::HashSet<usize> = large.iter().map(|&p| p as usize).collect();
    struct Check<'a> {
        old: u32,
        pages: &'a [PageJob],
        large: &'a std::collections::HashSet<usize>,
        parent: *mut ObjectHeader,
        errors: usize,
    }
    impl Check<'_> {
        fn in_heap(&self, p: usize) -> bool {
            let i = self.pages.partition_point(|j| j.page as usize <= p);
            if i > 0 {
                let j = &self.pages[i - 1];
                let start = j.page as usize;
                if p < j.limit as usize {
                    return (p - start).is_multiple_of(j.size);
                }
            }
            self.large.contains(&p)
        }
    }
    impl ChildVisitor for Check<'_> {
        fn slot(&mut self, slot: *const *mut u8) {
            // SAFETY: the tracer hands out readable slots.
            let child = unsafe { *slot } as *mut ObjectHeader;
            if child.is_null() || !self.in_heap(child as usize) {
                return;
            }
            // SAFETY: an in-heap slot holds a header or a free-slot marker.
            let (tag, bits) = unsafe { ((*child).tag, (*child).gc_bits) };
            let problem = if tag == TAG_FREE {
                "a freed slot"
            } else if bits & EPOCH_MASK != self.old {
                "a young object"
            } else {
                return;
            };
            self.errors += 1;
            if self.errors <= 10 {
                // SAFETY: the parent is a live header.
                let (ptag, pcap) = unsafe { ((*self.parent).tag, (*self.parent).cap) };
                eprintln!(
                    "raven gc verify: unlogged old object {:p} (tag {ptag}, cap {pcap}) points at {problem} {:p} (tag {tag})",
                    self.parent, child
                );
            }
        }
    }
    let mut check = Check {
        old,
        pages: &pages,
        large: &large_set,
        parent: std::ptr::null_mut(),
        errors: 0,
    };
    let visit = |object: *mut ObjectHeader, check: &mut Check| {
        // SAFETY: `object` is an allocated slot or a large object.
        let (tag, bits) = unsafe { ((*object).tag, (*object).gc_bits) };
        if tag != TAG_FREE && bits & EPOCH_MASK == old && bits & LOG_BIT != 0 {
            check.parent = object;
            // SAFETY: a live old object.
            unsafe { trace_children(object, masks, check) };
        }
    };
    for j in &pages {
        let mut slot = j.page;
        while slot < j.limit {
            visit(slot as *mut ObjectHeader, &mut check);
            // SAFETY: stepping by whole slots stays at or below `limit`.
            slot = unsafe { slot.add(j.size) };
        }
    }
    for &o in large {
        visit(o, &mut check);
    }
    check.errors
}

/// Visit the current object pointer held by every registered root slot, across
/// every thread's shadow stack. Null slots and slots whose stored pointer is
/// null are skipped.
fn for_each_root(mut visit: impl FnMut(*mut ObjectHeader)) {
    // SAFETY: called only from `mark`, inside a stop-the-world, so every
    // registered context is parked at a safepoint or its shadow-stack mutations
    // have drained, and is not being mutated for the duration of this call.
    unsafe {
        ROOT_REGISTRY.for_each_root_slot(&mut |slot| {
            // SAFETY: a registered slot points to a live `*mut u8`.
            let object = *slot as *mut ObjectHeader;
            if !object.is_null() {
                visit(object);
            }
        });
    }
}

/// Live object-body bytes currently tracked by the collector. A
/// diagnostic entry point used by tests; the compiled program does not
/// call it.
#[no_mangle]
pub extern "C" fn raven_gc_bytes_allocated() -> usize {
    ALLOC.with(|a| a.bytes.get())
}

/// Number of live objects currently tracked by the collector. A
/// diagnostic entry point that lets tests assert bounded liveness
/// without measuring flaky OS memory.
#[no_mangle]
pub extern "C" fn raven_gc_live_objects() -> usize {
    ALLOC.with(|a| a.live.get())
}

/// Unregister a single object from the all-objects list and free it.
/// Used by the object modules' test deallocators so that manually freed
/// objects do not stay in the heap list where a later collection in the
/// same thread would visit a dangling pointer.
///
/// # Safety
///
/// `header` must point to a live object registered with the collector.
#[cfg(test)]
pub(crate) unsafe fn free_for_test(header: *mut ObjectHeader) {
    if header.is_null() {
        return;
    }
    // A young collection reads the logs, so drop the object from them.
    lock(&REMEMBERED).retain(|p| p.0 != header);
    ALLOC.with(|a| a.remembered.borrow_mut().retain(|&p| p != header));
    // SAFETY: caller guarantees `header` is a live registered object.
    let (size, _) = unsafe { object_body_layout(header) };
    if size <= SMALL_MAX {
        // SAFETY: as above; the slot came from this thread's pages.
        unsafe { free_object_buffers(header) };
        ALLOC.with(|a| {
            a.pages
                .borrow_mut()
                .release(header as *mut u8, size_class(size));
            a.bytes
                .set(a.bytes.get().saturating_sub(CLASS_SIZES[size_class(size)]));
            a.live.set(a.live.get().saturating_sub(1));
        });
        return;
    }
    ALLOC.with(|a| {
        let mut heap = a.heap.borrow_mut();
        if let Some(idx) = heap.iter().position(|&p| p == header) {
            heap.swap_remove(idx);
        }
    });
    // SAFETY: caller guarantees `header` is a live registered object.
    unsafe { free_one(header) };
}

#[cfg(test)]
mod shadow_stack_tests {
    use super::*;

    /// Each test runs on its own thread so the thread-local shadow
    /// stack starts empty and does not leak state into sibling tests.
    fn isolated(body: impl FnOnce() + Send + 'static) {
        std::thread::spawn(body).join().unwrap();
    }

    #[test]
    fn push_and_pop_track_root_count() {
        isolated(|| {
            assert_eq!(root_count(), 0);
            let mut a: *mut u8 = std::ptr::null_mut();
            let mut b: *mut u8 = std::ptr::null_mut();
            raven_gc_push_root(&mut a as *mut *mut u8);
            raven_gc_push_root(&mut b as *mut *mut u8);
            assert_eq!(root_count(), 2);
            raven_gc_pop_roots(2);
            assert_eq!(root_count(), 0);
        });
    }

    #[test]
    fn pop_more_than_present_clears_stack() {
        isolated(|| {
            let mut a: *mut u8 = std::ptr::null_mut();
            raven_gc_push_root(&mut a as *mut *mut u8);
            raven_gc_pop_roots(10);
            assert_eq!(root_count(), 0);
        });
    }

    #[test]
    fn frames_nest_last_in_first_out() {
        isolated(|| {
            let mut outer: [*mut u8; 2] = [std::ptr::null_mut(); 2];
            let mut inner: [*mut u8; 3] = [std::ptr::null_mut(); 3];
            raven_gc_enter_frame(outer.as_mut_ptr(), 2);
            assert_eq!(root_count(), 2);
            raven_gc_enter_frame(inner.as_mut_ptr(), 3);
            assert_eq!(root_count(), 5);
            raven_gc_leave_frame();
            assert_eq!(root_count(), 2);
            raven_gc_leave_frame();
            assert_eq!(root_count(), 0);
        });
    }

    #[test]
    fn leave_frame_without_open_frame_is_noop() {
        isolated(|| {
            raven_gc_leave_frame();
            assert_eq!(root_count(), 0);
        });
    }
}

#[cfg(test)]
mod collector_tests {
    use super::*;
    use crate::object::{
        raven_box_new, raven_box_payload, raven_closure_captures, raven_closure_new,
        raven_list_new, raven_map_buckets, raven_map_new, raven_set_buckets, raven_set_new,
        raven_string_new, raven_struct_fields, raven_struct_new,
    };

    /// Run each collector test on its own thread so the thread-local
    /// heap, shadow stack, and counters start clean.
    fn isolated(body: impl FnOnce() + Send + 'static) {
        std::thread::spawn(body).join().unwrap();
    }

    /// A dummy closure body pointer.
    extern "C" fn dummy_body() {}

    #[test]
    fn marking_sets_the_log_bit_and_the_barrier_clears_it() {
        isolated(|| {
            let mut s = raven_struct_new(1, 0) as *mut u8;
            raven_gc_push_root(&mut s);
            raven_gc_collect();
            // SAFETY: `s` is rooted, so it is live and marked.
            assert_ne!(unsafe { (*(s as *mut ObjectHeader)).gc_bits } & LOG_BIT, 0);
            raven_gc_pop_roots(1);

            // An unrooted object no other test's collection touches.
            let o = raven_struct_new(1, 0);
            // SAFETY: `o` is a fresh header only this thread reads.
            unsafe {
                (*o).gc_bits = 5 | LOG_BIT;
                write_barrier(o as *mut u8);
                assert_eq!((*o).gc_bits, 5);
                write_barrier(o as *mut u8);
                assert_eq!((*o).gc_bits, 5);
            }
        });
    }

    #[test]
    fn pause_buckets_cover_every_duration_in_order() {
        let mut last = 0;
        for us in (0..5000u64).chain([1 << 20, 1 << 40, u64::MAX]) {
            let i = pause_bucket(us);
            assert!(i < 512 && i >= last, "{us} us in bucket {i}");
            assert!(pause_bucket_top(i) >= us, "{us} us above its bucket top");
            last = i;
        }
    }

    #[test]
    fn verify_reports_an_unlogged_old_object_pointing_at_a_young_one() {
        isolated(|| {
            const TYPE_ID: u32 = 0x0BAD_1163;
            const OLD: u32 = 0x1163;
            raven_struct_register(TYPE_ID, 0b1);
            let parent = raven_struct_new(1, TYPE_ID);
            let child = raven_string_new(4) as *mut ObjectHeader;
            let masks = Masks::snapshot();
            // SAFETY: both objects are fresh and unrooted, so no collection
            // reads them while the test edits their headers.
            unsafe {
                *(raven_struct_fields(parent) as *mut *mut ObjectHeader) = child;
                (*parent).gc_bits = OLD | LOG_BIT;
                (*child).gc_bits = 0;
            }
            let objects = [parent, child];
            assert_eq!(verify_objects(OLD, &masks, Vec::new(), &objects), 1);
            // SAFETY: as above.
            unsafe { (*parent).gc_bits = OLD };
            assert_eq!(verify_objects(OLD, &masks, Vec::new(), &objects), 0);
            // SAFETY: as above.
            unsafe {
                (*parent).gc_bits = OLD | LOG_BIT;
                (*child).gc_bits = OLD | LOG_BIT;
            }
            assert_eq!(verify_objects(OLD, &masks, Vec::new(), &objects), 0);
        });
    }

    #[test]
    fn survivors_report_the_buffers_they_own() {
        isolated(|| {
            let list = crate::object::list::raven_list_new(8, 8, 1000, 0);
            assert!(!list.is_null());
            // SAFETY: a freshly allocated list.
            let bytes = unsafe { crate::object::object_buffer_bytes(list as *mut ObjectHeader) };
            assert_eq!(bytes, 8000);
            let s = raven_string_new(1000);
            // SAFETY: a freshly allocated string.
            let sb = unsafe { crate::object::object_buffer_bytes(s as *mut ObjectHeader) };
            assert!(sb >= 1000);
            let short = raven_string_new(64);
            // SAFETY: as above; a short string keeps its bytes inline.
            let inline = unsafe { crate::object::object_buffer_bytes(short as *mut ObjectHeader) };
            assert_eq!(inline, 0);
        });
    }

    #[test]
    fn unrooted_object_is_collected() {
        isolated(|| {
            let s = raven_string_new(8);
            assert!(!s.is_null());
            assert_eq!(raven_gc_live_objects(), 1);
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn rooted_object_survives() {
        isolated(|| {
            let s = raven_string_new(8);
            let mut slot: *mut u8 = s as *mut u8;
            raven_gc_push_root(&mut slot as *mut *mut u8);
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 1);
            // The header is still valid after the sweep.
            // SAFETY: the rooted object survived the sweep.
            unsafe {
                assert_eq!((*(s)).header.tag, crate::object::TAG_STRING);
            }
            raven_gc_pop_roots(1);
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn frame_root_array_holds_slot_addresses() {
        isolated(|| {
            // Exercise the exact frame ABI codegen emits: the local holding
            // a GC pointer lives in its own slot, and the root array holds
            // the *address* of that slot, not the pointer. A collection must
            // trace through the slot address to the live object, and the
            // object (with its transitive payload) must survive.
            let mut slot: *mut u8 = {
                let inner = raven_string_new(4);
                let list = raven_list_new(8, 8, 1, 1);
                // SAFETY: the list has one pointer slot.
                unsafe {
                    let slots = (*list).elements as *mut *mut u8;
                    slots.write(inner as *mut u8);
                    (*list).header.len = 1;
                }
                list as *mut u8
            };
            // The root array entry is the address of `slot`.
            let mut roots: [*mut *mut u8; 1] = [&mut slot as *mut *mut u8];
            raven_gc_enter_frame(roots.as_mut_ptr() as *mut *mut u8, 1);
            assert_eq!(raven_gc_live_objects(), 2);
            raven_gc_collect();
            // Both the list and the string it points at survive.
            assert_eq!(raven_gc_live_objects(), 2);
            raven_gc_leave_frame();
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn transitively_reachable_object_survives() {
        isolated(|| {
            // A list of one GC pointer that points at a string. Root the
            // list; the string must survive transitively.
            let inner = raven_string_new(4);
            let list = raven_list_new(8, 8, 1, 1);
            assert!(!inner.is_null() && !list.is_null());
            // SAFETY: list has capacity 1 for one pointer slot.
            unsafe {
                let slots = (*list).elements as *mut *mut u8;
                slots.write(inner as *mut u8);
                (*list).header.len = 1;
            }
            let mut slot: *mut u8 = list as *mut u8;
            raven_gc_push_root(&mut slot as *mut *mut u8);
            assert_eq!(raven_gc_live_objects(), 2);
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 2);
            raven_gc_pop_roots(1);
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn large_heap_marks_and_sweeps_in_parallel() {
        isolated(|| {
            // Enough live structs to pass the serial mark budget and enough
            // pages to share the sweep, with garbage interleaved on every page.
            const N: usize = 300_000;
            raven_struct_register(31, 0b10);
            let list = raven_list_new(8, 8, N as u32, 1);
            let mut slot: *mut u8 = list as *mut u8;
            raven_gc_push_root(&mut slot as *mut *mut u8);
            // Each new object is stored where the root reaches it before the
            // next allocation, which may collect.
            for i in 0..N {
                let s = raven_struct_new(2, 31);
                // SAFETY: two field slots, and the list holds `N` slots.
                unsafe {
                    (raven_struct_fields(s) as *mut u64).write(i as u64);
                    ((*list).elements as *mut *mut u8)
                        .add(i)
                        .write(s as *mut u8);
                    (*list).header.len = i as u32 + 1;
                }
                let name = raven_string_new(8);
                // SAFETY: as above.
                unsafe {
                    (raven_struct_fields(s) as *mut u64)
                        .add(1)
                        .write(name as u64)
                };
                let _garbage = raven_struct_new(2, 31);
            }
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 1 + 2 * N);
            // Freed slots are reused, and a second cycle keeps the same set.
            for _ in 0..N {
                let _garbage = raven_struct_new(2, 31);
            }
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 1 + 2 * N);
            for i in (0..N).step_by(997) {
                // SAFETY: slot `i` holds a live struct with two fields.
                unsafe {
                    let s = *((*list).elements as *const *const u64).add(i);
                    let fields = raven_struct_fields(s as *mut _) as *const u64;
                    assert_eq!(fields.read(), i as u64);
                    assert!(fields.add(1).read() != 0);
                }
            }
            raven_gc_pop_roots(1);
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn cycle_with_no_root_is_reclaimed() {
        isolated(|| {
            // Two single-slot lists of GC pointers that reference each
            // other. Neither is rooted; mark-sweep reclaims both, which
            // reference counting could not.
            let a = raven_list_new(8, 8, 1, 1);
            let b = raven_list_new(8, 8, 1, 1);
            assert!(!a.is_null() && !b.is_null());
            // SAFETY: each list has one pointer slot.
            unsafe {
                let a_slots = (*a).elements as *mut *mut u8;
                a_slots.write(b as *mut u8);
                (*a).header.len = 1;
                let b_slots = (*b).elements as *mut *mut u8;
                b_slots.write(a as *mut u8);
                (*b).header.len = 1;
            }
            assert_eq!(raven_gc_live_objects(), 2);
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn cycle_survives_while_one_node_is_rooted() {
        isolated(|| {
            let a = raven_list_new(8, 8, 1, 1);
            let b = raven_list_new(8, 8, 1, 1);
            // SAFETY: each list has one pointer slot.
            unsafe {
                ((*a).elements as *mut *mut u8).write(b as *mut u8);
                (*a).header.len = 1;
                ((*b).elements as *mut *mut u8).write(a as *mut u8);
                (*b).header.len = 1;
            }
            let mut slot: *mut u8 = a as *mut u8;
            raven_gc_push_root(&mut slot as *mut *mut u8);
            raven_gc_collect();
            // Rooting one node of the cycle keeps the whole cycle alive.
            assert_eq!(raven_gc_live_objects(), 2);
            raven_gc_pop_roots(1);
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn map_traces_gc_keys_and_values() {
        isolated(|| {
            let key = raven_string_new(2);
            let value = raven_string_new(2);
            let map = raven_map_new(4, 1, 1);
            assert!(!map.is_null());
            // SAFETY: write one live entry into the first bucket.
            unsafe {
                let buckets = raven_map_buckets(map);
                let e = &mut *buckets.add(0);
                e.hash = 1;
                e.key = key as *mut u8;
                e.value = value as *mut u8;
                (*map).header.len = 1;
            }
            let mut slot: *mut u8 = map as *mut u8;
            raven_gc_push_root(&mut slot as *mut *mut u8);
            // map + key + value all live.
            assert_eq!(raven_gc_live_objects(), 3);
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 3);
            raven_gc_pop_roots(1);
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn set_traces_gc_elements() {
        isolated(|| {
            let element = raven_string_new(2);
            let set = raven_set_new(4, 1);
            assert!(!set.is_null());
            // SAFETY: write one live entry into the first bucket.
            unsafe {
                let buckets = raven_set_buckets(set);
                let e = &mut *buckets.add(0);
                e.hash = 1;
                e.element = element as *mut u8;
                (*set).header.len = 1;
            }
            let mut slot: *mut u8 = set as *mut u8;
            raven_gc_push_root(&mut slot as *mut *mut u8);
            assert_eq!(raven_gc_live_objects(), 2);
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 2);
            raven_gc_pop_roots(1);
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn closure_traces_gc_captures() {
        isolated(|| {
            let captured = raven_string_new(2);
            // One pointer-sized capture slot holding a GC pointer.
            let closure = raven_closure_new(dummy_body as *const u8, 8, 8, 1, 1);
            assert!(!closure.is_null());
            // SAFETY: the capture buffer has room for one pointer.
            unsafe {
                let caps = raven_closure_captures(closure) as *mut *mut u8;
                caps.write(captured as *mut u8);
            }
            let mut slot: *mut u8 = closure as *mut u8;
            raven_gc_push_root(&mut slot as *mut *mut u8);
            assert_eq!(raven_gc_live_objects(), 2);
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 2);
            raven_gc_pop_roots(1);
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn box_traces_gc_payload() {
        isolated(|| {
            let inner = raven_string_new(2);
            let boxed = raven_box_new(8, 8, 1);
            assert!(!boxed.is_null());
            // SAFETY: the payload holds one pointer.
            unsafe {
                let payload = raven_box_payload(boxed) as *mut *mut u8;
                payload.write(inner as *mut u8);
            }
            let mut slot: *mut u8 = boxed as *mut u8;
            raven_gc_push_root(&mut slot as *mut *mut u8);
            assert_eq!(raven_gc_live_objects(), 2);
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 2);
            raven_gc_pop_roots(1);
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn struct_traces_gc_pointer_fields() {
        isolated(|| {
            use crate::object::raven_struct_new;
            // Type 1 has two fields: slot 0 is a scalar Int, slot 1 is a
            // GC pointer (bit 1 set).
            raven_struct_register(1, 0b10);
            let inner = raven_string_new(4);
            let s = raven_struct_new(2, 1);
            assert!(!inner.is_null() && !s.is_null());
            // SAFETY: store a scalar in slot 0 and the pointer in slot 1.
            unsafe {
                let fields = crate::object::raven_struct_fields(s) as *mut *mut u8;
                fields.add(0).write(0xDEAD_BEEF as *mut u8);
                fields.add(1).write(inner as *mut u8);
            }
            let mut slot: *mut u8 = s as *mut u8;
            raven_gc_push_root(&mut slot as *mut *mut u8);
            // struct + string both live.
            assert_eq!(raven_gc_live_objects(), 2);
            raven_gc_collect();
            // The scalar slot's pointer-looking integer is not traced, but
            // the string in the pointer slot survives transitively.
            assert_eq!(raven_gc_live_objects(), 2);
            raven_gc_pop_roots(1);
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn wide_struct_traces_fields_past_slot_63() {
        isolated(|| {
            use crate::object::raven_struct_new;
            // 130 slots: scalars everywhere except slots 70 and 129, which
            // hold strings tracked by the wide descriptor words 1 and 2.
            raven_struct_register(9001, 0);
            raven_gc_register_wide(9001, 0, 1, 1 << 6);
            raven_gc_register_wide(9001, 0, 2, 1 << 1);
            let s = raven_struct_new(130, 9001);
            let mut slot: *mut u8 = s as *mut u8;
            raven_gc_push_root(&mut slot as *mut *mut u8);
            let a = raven_string_new(4);
            // SAFETY: slot 70 is in bounds of the 130-slot body.
            unsafe {
                (crate::object::raven_struct_fields(s) as *mut *mut u8)
                    .add(70)
                    .write(a as *mut u8)
            };
            let b = raven_string_new(4);
            // SAFETY: slot 129 is the last slot of the body.
            unsafe {
                (crate::object::raven_struct_fields(s) as *mut *mut u8)
                    .add(129)
                    .write(b as *mut u8)
            };
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 3);
            raven_gc_pop_roots(1);
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn struct_with_no_pointer_fields_traces_nothing() {
        isolated(|| {
            use crate::object::raven_struct_new;
            // Type 2 has two scalar fields (empty mask).
            raven_struct_register(2, 0);
            let s = raven_struct_new(2, 2);
            // SAFETY: fill both slots with pointer-looking integers that
            // must not be traced.
            unsafe {
                let fields = crate::object::raven_struct_fields(s) as *mut u64;
                fields.add(0).write(0xDEAD_BEEF_DEAD_BEEF);
                fields.add(1).write(0x1);
            }
            let mut slot: *mut u8 = s as *mut u8;
            raven_gc_push_root(&mut slot as *mut *mut u8);
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 1);
            raven_gc_pop_roots(1);
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn scalar_list_elements_are_not_traced() {
        isolated(|| {
            // A list of scalar Ints (flag 0). Its 8-byte slots hold
            // integers that look like pointers but must not be traced.
            let list = raven_list_new(8, 8, 4, 0);
            // SAFETY: fill slots with arbitrary non-pointer bit patterns.
            unsafe {
                let slots = (*list).elements as *mut u64;
                slots.add(0).write(0xDEAD_BEEF_DEAD_BEEF);
                slots.add(1).write(0x1);
                (*list).header.len = 2;
            }
            let mut slot: *mut u8 = list as *mut u8;
            raven_gc_push_root(&mut slot as *mut *mut u8);
            // Only the list is live; the integer "pointers" are ignored.
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 1);
            raven_gc_pop_roots(1);
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn bounded_liveness_under_churn() {
        isolated(|| {
            // Keep a bounded working set of rooted lists while churning
            // many short-lived strings. Liveness must stay bounded.
            const WORKING_SET: usize = 4;
            // The working-set pointers live in their own slots; the root
            // array holds the *addresses* of those slots, matching the
            // frame ABI codegen emits.
            let mut slots: [*mut u8; WORKING_SET] = [std::ptr::null_mut(); WORKING_SET];
            for s in slots.iter_mut() {
                *s = raven_list_new(8, 8, 0, 1) as *mut u8;
            }
            let mut roots: [*mut *mut u8; WORKING_SET] = [std::ptr::null_mut(); WORKING_SET];
            for (r, s) in roots.iter_mut().zip(slots.iter_mut()) {
                *r = s as *mut *mut u8;
            }
            raven_gc_enter_frame(roots.as_mut_ptr() as *mut *mut u8, WORKING_SET);

            let mut peak = 0usize;
            for i in 0..5000usize {
                // Allocate a throwaway string that nothing roots.
                let _garbage = raven_string_new(8);
                // Force frequent collection so the churn cannot pile up.
                if i % 64 == 0 {
                    raven_gc_collect();
                    peak = peak.max(raven_gc_live_objects());
                }
            }
            raven_gc_collect();
            // After a final collection only the working set survives.
            assert_eq!(raven_gc_live_objects(), WORKING_SET);
            // Liveness never exceeded the working set plus a small
            // constant of in-flight garbage between collections.
            assert!(
                peak <= WORKING_SET + 64,
                "liveness peaked at {peak}, expected bounded"
            );

            raven_gc_leave_frame();
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn parked_defer_closure_survives_collection() {
        isolated(|| {
            // A closure parked in an open defer frame must survive a
            // collection even with no shadow-stack root, and the GC
            // pointer it captures must survive transitively.
            let captured = raven_string_new(2);
            let closure = raven_closure_new(dummy_body as *const u8, 8, 8, 1, 1);
            // SAFETY: one pointer-sized GC capture slot.
            unsafe {
                let caps = raven_closure_captures(closure) as *mut *mut u8;
                caps.write(captured as *mut u8);
            }
            raven_defer_enter_frame();
            raven_defer_push(closure);
            assert_eq!(raven_gc_live_objects(), 2);
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 2);
            // Running the frame drops the only reference; the closure and
            // its capture are then collectable.
            raven_defer_run_frame();
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn defer_frame_runs_thunks_in_lifo_order() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        // A thunk records its tag; running a frame of two must observe
        // them in reverse registration order.
        static LOG: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn record_a(_env: *mut u8) {
            let i = NEXT.fetch_add(1, Ordering::SeqCst);
            LOG[i].store(1, Ordering::SeqCst);
        }
        extern "C" fn record_b(_env: *mut u8) {
            let i = NEXT.fetch_add(1, Ordering::SeqCst);
            LOG[i].store(2, Ordering::SeqCst);
        }
        isolated(|| {
            let a = raven_closure_new(record_a as *const u8, 0, 0, 0, 0);
            let b = raven_closure_new(record_b as *const u8, 0, 0, 0, 0);
            raven_defer_enter_frame();
            raven_defer_push(a);
            raven_defer_push(b);
            raven_defer_run_frame();
            // b was pushed last, so it runs first.
            assert_eq!(LOG[0].load(Ordering::SeqCst), 2);
            assert_eq!(LOG[1].load(Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn allocation_triggers_collection_at_threshold() {
        isolated(|| {
            // Each string body is 24 bytes, so the 16 MiB floor is about
            // 700k objects. Allocating well past that with unrooted
            // strings must trigger at least one automatic collection,
            // keeping liveness below the total allocated count.
            const COUNT: usize = 2_000_000;
            for _ in 0..COUNT {
                let _garbage = raven_string_new(8);
            }
            assert!(
                raven_gc_live_objects() < COUNT,
                "expected automatic collection to bound liveness, got {}",
                raven_gc_live_objects()
            );
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    fn small_pages() -> usize {
        ALLOC.with(|a| a.pages.borrow().classes.iter().map(|c| c.pages.len()).sum())
    }

    #[test]
    fn sweep_returns_empty_pages() {
        isolated(|| {
            for _ in 0..200_000 {
                let _garbage = raven_string_new(8);
            }
            let grown = small_pages();
            raven_gc_collect();
            assert!(grown > 10, "expected many pages, got {grown}");
            // Another test's exited thread may leave live pages for this
            // collection to adopt, so only require most pages to go.
            assert!(
                small_pages() < grown / 4,
                "kept {} of {grown} pages",
                small_pages()
            );
        });
    }

    #[test]
    fn exited_thread_heap_is_adopted_by_the_next_collection() {
        isolated(|| {
            for _ in 0..100 {
                let _garbage = raven_string_new(8);
            }
            let before = ADOPTED_OBJECTS.load(Ordering::SeqCst);
            std::thread::spawn(|| {
                for _ in 0..5000 {
                    let _garbage = raven_string_new(8);
                }
            })
            .join()
            .unwrap();
            raven_gc_collect();
            let adopted = ADOPTED_OBJECTS.load(Ordering::SeqCst) - before;
            assert!(adopted >= 5000, "adopted {adopted} objects");
            for _ in 0..20_000 {
                let _garbage = raven_string_new(8);
            }
            raven_gc_collect();
        });
    }
}

/// Stress coverage: each live object kind is rooted through the frame ABI
/// and held across many real allocations that force repeated collections,
/// then its transitive contents are verified intact. These mirror the
/// per-kind tracing tests but drive collections under churn rather than a
/// single forced cycle, so a rooting or tracing regression that only shows
/// up after several collections (like the slot-indirection bug) is caught.
#[cfg(test)]
mod stress_tests {
    use super::*;
    use crate::object::{
        raven_box_new, raven_box_payload, raven_closure_captures, raven_closure_new,
        raven_list_new, raven_list_push, raven_map_buckets, raven_map_new, raven_set_buckets,
        raven_set_new, raven_string_byte_at, raven_string_new, raven_struct_fields,
        raven_struct_new,
    };

    fn isolated(body: impl FnOnce() + Send + 'static) {
        std::thread::spawn(body).join().unwrap();
    }

    extern "C" fn dummy_body() {}

    /// Allocate a String of `cap` bytes and write `cap` distinct marker
    /// bytes into it so a later read can prove the buffer is intact.
    fn marked_string(cap: u32, seed: u8) -> *mut crate::object::String {
        let s = raven_string_new(cap);
        assert!(!s.is_null());
        // SAFETY: the string owns `cap` writable bytes.
        unsafe {
            let bytes = crate::object::raven_string_bytes(s) as *mut u8;
            for i in 0..cap as usize {
                bytes.add(i).write(seed.wrapping_add(i as u8));
            }
            (*s).header.len = cap;
        }
        s
    }

    /// Assert a String built by `marked_string(cap, seed)` still holds its
    /// markers, proving the body survived collections unfreed and intact.
    fn assert_marked(s: *mut crate::object::String, cap: u32, seed: u8) {
        assert!(!s.is_null());
        for i in 0..cap as usize {
            let got = raven_string_byte_at(s, i);
            assert_eq!(
                got as u8,
                seed.wrapping_add(i as u8),
                "string byte {i} corrupted after collection"
            );
        }
    }

    /// Churn `n` unrooted strings, forcing a collection every `every`
    /// allocations so the rooted working set is repeatedly swept around, and
    /// a final collection so only the rooted set remains. The rooted objects
    /// are visited by every one of those collections; a regression that
    /// freed or corrupted a live object would show up on the next read.
    fn churn(n: usize, every: usize) {
        for i in 0..n {
            let _garbage = raven_string_new(16);
            if every != 0 && i % every == 0 {
                raven_gc_collect();
            }
        }
        // Sweep away the last batch of unrooted churn strings so a following
        // live-object count sees exactly the rooted working set.
        raven_gc_collect();
    }

    #[test]
    fn struct_with_string_field_survives_churn() {
        isolated(|| {
            // Type 10: slot 0 scalar Int, slot 1 a GC String pointer.
            raven_struct_register(10, 0b10);
            let inner = marked_string(8, 0x40);
            let s = raven_struct_new(2, 10);
            // SAFETY: two field slots.
            unsafe {
                let fields = raven_struct_fields(s) as *mut u64;
                fields.add(0).write(1234);
                fields.add(1).write(inner as u64);
            }
            let mut slot: *mut u8 = s as *mut u8;
            let mut roots: [*mut *mut u8; 1] = [&mut slot as *mut *mut u8];
            raven_gc_enter_frame(roots.as_mut_ptr() as *mut *mut u8, 1);
            churn(20_000, 256);
            // SAFETY: the rooted struct and its String field survive.
            unsafe {
                let fields = raven_struct_fields(s) as *const u64;
                assert_eq!(fields.add(0).read(), 1234);
                assert_eq!(fields.add(1).read(), inner as u64);
            }
            assert_marked(inner, 8, 0x40);
            raven_gc_leave_frame();
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn nested_struct_survives_churn() {
        isolated(|| {
            // Outer type 11: slot 0 a GC pointer to an inner struct.
            // Inner type 12: slot 0 a GC String pointer.
            raven_struct_register(11, 0b1);
            raven_struct_register(12, 0b1);
            let inner_str = marked_string(6, 0x10);
            let inner = raven_struct_new(1, 12);
            let outer = raven_struct_new(1, 11);
            // SAFETY: one field slot each.
            unsafe {
                (raven_struct_fields(inner) as *mut u64).write(inner_str as u64);
                (raven_struct_fields(outer) as *mut u64).write(inner as u64);
            }
            let mut slot: *mut u8 = outer as *mut u8;
            let mut roots: [*mut *mut u8; 1] = [&mut slot as *mut *mut u8];
            raven_gc_enter_frame(roots.as_mut_ptr() as *mut *mut u8, 1);
            // Outer + inner struct + inner string are all live transitively.
            assert_eq!(raven_gc_live_objects(), 3);
            churn(20_000, 256);
            assert_eq!(raven_gc_live_objects(), 3);
            // SAFETY: walk outer -> inner -> string after the churn.
            unsafe {
                let inner_again =
                    (raven_struct_fields(outer) as *const u64).read() as *mut ObjectHeader;
                assert_eq!(inner_again, inner);
                let str_again = (raven_struct_fields(inner_again) as *const u64).read()
                    as *mut crate::object::String;
                assert_eq!(str_again, inner_str);
            }
            assert_marked(inner_str, 6, 0x10);
            raven_gc_leave_frame();
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn enum_traces_by_active_variant_not_union() {
        isolated(|| {
            // Enum type 41: variant 0 (Text) holds a String pointer at slot 1;
            // variant 1 (Num) holds a scalar Float at slot 1. The union of the
            // two masks marks slot 1 as a pointer, so tracing a `Num` value by
            // the union would follow its raw Float bits. Per-variant tracing,
            // selected by the discriminant in slot 0, must not.
            raven_enum_register(41, 0, 0b10); // Text: slot 1 is a GC pointer
            raven_enum_register(41, 1, 0b00); // Num: slot 1 is a scalar

            // A `Num` value: discriminant 1, slot 1 = 1.0's raw f64 bits (which,
            // as an address, would fault if dereferenced).
            let num = raven_struct_new(2, 41);
            // SAFETY: two slots; write discriminant then payload.
            unsafe {
                let f = raven_struct_fields(num) as *mut u64;
                f.write(1);
                f.add(1).write(0x3ff0000000000000);
            }

            // A `Text` value: discriminant 0, slot 1 = a real String pointer.
            let s = marked_string(6, 0x30);
            let text = raven_struct_new(2, 41);
            // SAFETY: two slots; write discriminant then the String pointer.
            unsafe {
                let f = raven_struct_fields(text) as *mut u64;
                f.write(0);
                f.add(1).write(s as u64);
            }

            let mut slot_a: *mut u8 = num as *mut u8;
            let mut slot_b: *mut u8 = text as *mut u8;
            let mut roots: [*mut *mut u8; 2] =
                [&mut slot_a as *mut *mut u8, &mut slot_b as *mut *mut u8];
            raven_gc_enter_frame(roots.as_mut_ptr() as *mut *mut u8, 2);

            // num + text + the String. The Num's float payload is not an object.
            assert_eq!(raven_gc_live_objects(), 3);
            // Every churn collection traces both enums. Before the fix the Num's
            // float bits were followed as a pointer and the collector crashed.
            churn(20_000, 256);
            assert_eq!(raven_gc_live_objects(), 3);
            // SAFETY: the Num's scalar slot is untouched, the Text's String is
            // intact and still marked.
            unsafe {
                let num_payload = (raven_struct_fields(num) as *const u64).add(1).read();
                assert_eq!(
                    num_payload, 0x3ff0000000000000,
                    "Num float payload corrupted"
                );
                let s_again = (raven_struct_fields(text) as *const u64).add(1).read()
                    as *mut crate::object::String;
                assert_eq!(s_again, s);
            }
            assert_marked(s, 6, 0x30);
            raven_gc_leave_frame();
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn list_of_structs_survives_churn() {
        isolated(|| {
            // A List of GC pointers, each a struct whose slot 0 is a String.
            raven_struct_register(13, 0b1);
            const N: u32 = 16;
            let list = raven_list_new(8, 8, 0, 1);
            for i in 0..N {
                let str_i = marked_string(4, (i as u8).wrapping_mul(7));
                let st = raven_struct_new(1, 13);
                // SAFETY: one field slot.
                unsafe {
                    (raven_struct_fields(st) as *mut u64).write(str_i as u64);
                }
                let elem = st as u64;
                raven_list_push(list, &elem as *const u64 as *const u8);
            }
            let mut slot: *mut u8 = list as *mut u8;
            let mut roots: [*mut *mut u8; 1] = [&mut slot as *mut *mut u8];
            raven_gc_enter_frame(roots.as_mut_ptr() as *mut *mut u8, 1);
            // list + N structs + N strings.
            assert_eq!(raven_gc_live_objects() as u32, 1 + 2 * N);
            churn(20_000, 256);
            assert_eq!(raven_gc_live_objects() as u32, 1 + 2 * N);
            // Read each element back through the list and verify its String.
            // SAFETY: the list holds N pointer slots in its element buffer.
            unsafe {
                let elems = (*list).elements as *const *mut u8;
                for i in 0..N {
                    let st = elems.add(i as usize).read() as *mut ObjectHeader;
                    let str_i = (raven_struct_fields(st) as *const u64).read()
                        as *mut crate::object::String;
                    assert_marked(str_i, 4, (i as u8).wrapping_mul(7));
                }
            }
            raven_gc_leave_frame();
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn map_entries_survive_churn() {
        isolated(|| {
            // A Map with GC String keys and GC String values across several
            // buckets, rooted while strings churn around it.
            const N: usize = 6;
            let map = raven_map_new(16, 1, 1);
            let mut keys = [std::ptr::null_mut::<crate::object::String>(); N];
            let mut vals = [std::ptr::null_mut::<crate::object::String>(); N];
            // SAFETY: write N entries into distinct buckets.
            unsafe {
                let buckets = raven_map_buckets(map);
                for i in 0..N {
                    let k = marked_string(4, 0x20 + i as u8);
                    let v = marked_string(4, 0x60 + i as u8);
                    keys[i] = k;
                    vals[i] = v;
                    let e = &mut *buckets.add(i);
                    e.hash = (i as u64) + 1;
                    e.key = k as *mut u8;
                    e.value = v as *mut u8;
                }
                (*map).header.len = N as u32;
            }
            let mut slot: *mut u8 = map as *mut u8;
            let mut roots: [*mut *mut u8; 1] = [&mut slot as *mut *mut u8];
            raven_gc_enter_frame(roots.as_mut_ptr() as *mut *mut u8, 1);
            // map + N keys + N values.
            assert_eq!(raven_gc_live_objects(), 1 + 2 * N);
            churn(20_000, 256);
            assert_eq!(raven_gc_live_objects(), 1 + 2 * N);
            for (i, (&k, &v)) in keys.iter().zip(vals.iter()).enumerate() {
                assert_marked(k, 4, 0x20 + i as u8);
                assert_marked(v, 4, 0x60 + i as u8);
            }
            raven_gc_leave_frame();
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn set_elements_survive_churn() {
        isolated(|| {
            const N: usize = 6;
            let set = raven_set_new(16, 1);
            let mut elems = [std::ptr::null_mut::<crate::object::String>(); N];
            // SAFETY: write N elements into distinct buckets.
            unsafe {
                let buckets = raven_set_buckets(set);
                for (i, slot) in elems.iter_mut().enumerate() {
                    let e_str = marked_string(4, 0x80 + i as u8);
                    *slot = e_str;
                    let e = &mut *buckets.add(i);
                    e.hash = (i as u64) + 1;
                    e.element = e_str as *mut u8;
                }
                (*set).header.len = N as u32;
            }
            let mut slot: *mut u8 = set as *mut u8;
            let mut roots: [*mut *mut u8; 1] = [&mut slot as *mut *mut u8];
            raven_gc_enter_frame(roots.as_mut_ptr() as *mut *mut u8, 1);
            assert_eq!(raven_gc_live_objects(), 1 + N);
            churn(20_000, 256);
            assert_eq!(raven_gc_live_objects(), 1 + N);
            for (i, &e) in elems.iter().enumerate() {
                assert_marked(e, 4, 0x80 + i as u8);
            }
            raven_gc_leave_frame();
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn closure_captures_survive_churn() {
        isolated(|| {
            // A closure capturing two GC String pointers, invoked-equivalent
            // by reading the captures back after churn.
            let cap0 = marked_string(5, 0xA0);
            let cap1 = marked_string(5, 0xC0);
            let closure = raven_closure_new(dummy_body as *const u8, 16, 8, 2, 2);
            // SAFETY: two leading pointer-sized capture slots.
            unsafe {
                let caps = raven_closure_captures(closure) as *mut *mut u8;
                caps.add(0).write(cap0 as *mut u8);
                caps.add(1).write(cap1 as *mut u8);
            }
            let mut slot: *mut u8 = closure as *mut u8;
            let mut roots: [*mut *mut u8; 1] = [&mut slot as *mut *mut u8];
            raven_gc_enter_frame(roots.as_mut_ptr() as *mut *mut u8, 1);
            assert_eq!(raven_gc_live_objects(), 3);
            churn(20_000, 256);
            assert_eq!(raven_gc_live_objects(), 3);
            // SAFETY: read the captures back; both strings must be intact.
            unsafe {
                let caps = raven_closure_captures(closure) as *const *mut u8;
                assert_eq!(caps.add(0).read() as *mut crate::object::String, cap0);
                assert_eq!(caps.add(1).read() as *mut crate::object::String, cap1);
            }
            assert_marked(cap0, 5, 0xA0);
            assert_marked(cap1, 5, 0xC0);
            raven_gc_leave_frame();
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn any_box_payload_survives_churn() {
        isolated(|| {
            // A Box wrapping the only reference to a heap String, mirroring an
            // Any-boxed heap value held across reflection.
            let inner = marked_string(7, 0xE0);
            let boxed = raven_box_new(8, 8, 1);
            // SAFETY: the payload holds one GC pointer.
            unsafe {
                let payload = raven_box_payload(boxed) as *mut *mut u8;
                payload.write(inner as *mut u8);
            }
            let mut slot: *mut u8 = boxed as *mut u8;
            let mut roots: [*mut *mut u8; 1] = [&mut slot as *mut *mut u8];
            raven_gc_enter_frame(roots.as_mut_ptr() as *mut *mut u8, 1);
            assert_eq!(raven_gc_live_objects(), 2);
            churn(20_000, 256);
            assert_eq!(raven_gc_live_objects(), 2);
            // SAFETY: read the payload back through the box.
            unsafe {
                let payload = raven_box_payload(boxed) as *const *mut u8;
                assert_eq!(payload.read() as *mut crate::object::String, inner);
            }
            assert_marked(inner, 7, 0xE0);
            raven_gc_leave_frame();
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }

    #[test]
    fn parked_defer_closure_survives_churn() {
        isolated(|| {
            // A deferred thunk capturing a GC String, parked across heavy
            // allocation before it runs.
            let captured = marked_string(5, 0x33);
            let closure = raven_closure_new(dummy_body as *const u8, 8, 8, 1, 1);
            // SAFETY: one capture slot.
            unsafe {
                let caps = raven_closure_captures(closure) as *mut *mut u8;
                caps.write(captured as *mut u8);
            }
            raven_defer_enter_frame();
            raven_defer_push(closure);
            churn(20_000, 256);
            // SAFETY: the parked closure's capture survived.
            unsafe {
                let caps = raven_closure_captures(closure) as *const *mut u8;
                assert_eq!(caps.read() as *mut crate::object::String, captured);
            }
            assert_marked(captured, 5, 0x33);
            raven_defer_run_frame();
            raven_gc_collect();
            assert_eq!(raven_gc_live_objects(), 0);
        });
    }
}
