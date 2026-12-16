//! Readiness-based socket I/O. Sockets are non-blocking and registered with one
//! process-wide `mio::Poll` that a dedicated poller thread drives. An operation
//! that would block parks the calling goroutine, freeing its worker thread, and
//! the poller wakes it when the socket becomes ready or its deadline passes. A
//! thread that is not running a goroutine (main, or a native caller) waits on a
//! condvar instead.
//!
//! Registration is edge-triggered, so each socket carries a readiness sequence
//! per direction. A caller reads the sequence before trying the syscall; if the
//! syscall would block, it parks only while the sequence is unchanged, so an
//! event that lands between the attempt and the park is never lost.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::io;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use mio::{Events, Interest, Poll, Registry, Token, Waker};

const WAKER: Token = Token(0);

/// Once the timer heap holds this many entries and is several times larger
/// than the number of open sockets, the poller drops the timers of closed ones.
const COMPACT_AT: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Dir {
    Read,
    Write,
}

#[derive(Clone, Copy)]
enum Waiter {
    Goroutine(usize),
    Thread,
}

#[derive(Clone, Copy)]
struct WaitRec {
    who: Waiter,
    gen: u64,
    deadline: Option<Instant>,
}

/// One direction of a socket. Several callers may wait on it at once (two
/// goroutines accepting on one listener); readiness wakes all of them and each
/// retries its syscall. `armed` is the deadline of this side's one queued heap
/// timer: a timer that fires before any waiter is due re-arms for the earliest
/// remaining deadline, so a busy socket keeps a single heap entry per side.
#[derive(Default)]
struct Side {
    seq: u64,
    waiters: Vec<WaitRec>,
    armed: Option<Instant>,
}

#[derive(Default)]
struct State {
    read: Side,
    write: Side,
    closed: bool,
    next_gen: u64,
    /// The peer hung up or the socket broke.
    hung: bool,
    /// A channel to close when that happens (a request's context).
    hangup: Option<Arc<crate::chan::ChanCore>>,
    /// Asked on readiness while `hangup` is set: true when the peer is gone.
    /// Data that arrives while nobody reads hides a later hang-up from the
    /// poller until a read would block, which the probe also takes care of.
    probe: Option<Probe>,
}

pub(crate) type Probe = Arc<dyn Fn() -> bool + Send + Sync>;

impl State {
    fn side(&mut self, dir: Dir) -> &mut Side {
        match dir {
            Dir::Read => &mut self.read,
            Dir::Write => &mut self.write,
        }
    }
}

/// The readiness state of one registered socket.
pub(crate) struct IoEntry {
    token: Token,
    state: Mutex<State>,
    cv: Condvar,
}

impl IoEntry {
    /// The readiness sequence for `dir`; pass it to `wait` after a syscall
    /// that would block.
    fn seq(&self, dir: Dir) -> u64 {
        let mut st = lock(&self.state);
        st.side(dir).seq
    }
}

/// How a wait ended.
enum Woke {
    Ready,
    TimedOut,
    Closed,
}

struct Poller {
    registry: Registry,
    waker: Waker,
    entries: Mutex<HashMap<Token, Arc<IoEntry>>>,
    timers: Mutex<BinaryHeap<Reverse<(Instant, usize, u8)>>>,
    next_token: AtomicUsize,
    earliest: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

static POLLER: OnceLock<Arc<Poller>> = OnceLock::new();

/// The process poller, started on first use. A failure (for example no file
/// descriptor left for the OS selector) is returned, and the next call tries
/// again.
fn poller() -> io::Result<&'static Poller> {
    static INIT: Mutex<()> = Mutex::new(());
    if let Some(p) = POLLER.get() {
        return Ok(p);
    }
    let _guard = lock(&INIT);
    if let Some(p) = POLLER.get() {
        return Ok(p);
    }
    let poll = Poll::new()?;
    let registry = poll.registry().try_clone()?;
    let waker = Waker::new(poll.registry(), WAKER)?;
    let p = Arc::new(Poller {
        registry,
        waker,
        entries: Mutex::new(HashMap::new()),
        timers: Mutex::new(BinaryHeap::new()),
        next_token: AtomicUsize::new(1),
        earliest: AtomicU64::new(u64::MAX),
    });
    // Published only once its thread runs: a failed spawn drops the last
    // reference and closes the registry and waker. The thread needs no
    // published poller until a socket registers, which waits for this.
    let thread_p = p.clone();
    std::thread::Builder::new()
        .name("raven-netpoll".into())
        .spawn(move || run(poll, &thread_p))?;
    let _ = POLLER.set(p);
    Ok(POLLER.get().expect("poller just published"))
}

/// The poller for an operation on an already registered socket, which exists
/// only once `poller` succeeded.
fn running() -> &'static Poller {
    POLLER
        .get()
        .expect("netpoll: socket registered without a poller")
}

/// Register `source` for read and write readiness.
pub(crate) fn register(source: &mut impl mio::event::Source) -> io::Result<Arc<IoEntry>> {
    let p = poller()?;
    let token = Token(p.next_token.fetch_add(1, Ordering::Relaxed));
    let entry = Arc::new(IoEntry {
        token,
        state: Mutex::new(State::default()),
        cv: Condvar::new(),
    });
    lock(&p.entries).insert(token, entry.clone());
    if let Err(e) = p
        .registry
        .register(source, token, Interest::READABLE | Interest::WRITABLE)
    {
        lock(&p.entries).remove(&token);
        return Err(e);
    }
    Ok(entry)
}

/// Stop tracking `entry` and wake anything still waiting on it; their
/// operations fail with "socket closed".
pub(crate) fn close(entry: &IoEntry) {
    lock(&running().entries).remove(&entry.token);
    let (waiters, hangup) = {
        let mut st = lock(&entry.state);
        st.closed = true;
        st.read.seq += 1;
        st.write.seq += 1;
        let mut all = std::mem::take(&mut st.read.waiters);
        all.append(&mut st.write.waiters);
        (all, st.hangup.take())
    };
    if let Some(core) = hangup {
        crate::chan::close_core(&core, crate::chan::REASON_CANCELLED);
    }
    entry.cv.notify_all();
    let ids: Vec<usize> = waiters
        .iter()
        .filter_map(|w| match w.who {
            Waiter::Goroutine(id) => Some(id),
            Waiter::Thread => None,
        })
        .collect();
    crate::sched::wake_io_batch(&ids);
}

/// Close `core` once the peer hangs up or the socket is closed, at once if
/// that already happened or `probe` says so. Replaces an earlier watch.
pub(crate) fn watch_hangup(entry: &IoEntry, core: Arc<crate::chan::ChanCore>, probe: Probe) {
    let installed = {
        let mut st = lock(&entry.state);
        if st.hung || st.closed {
            false
        } else {
            st.hangup = Some(core.clone());
            st.probe = Some(probe.clone());
            true
        }
    };
    // Probe after installing, so readiness that lands in between is either
    // seen here or runs the stored probe.
    if !installed || probe() {
        peer_gone(entry);
        crate::chan::close_core(&core, crate::chan::REASON_CANCELLED);
    }
}

/// Run the watch's probe now, for a reader that may have left bytes (a TLS
/// alert) behind after the poller's readiness event was used up.
pub(crate) fn recheck_hangup(entry: &IoEntry) {
    let probe = lock(&entry.state).probe.clone();
    if probe.is_some_and(|p| p()) {
        peer_gone(entry);
    }
}

/// Record that the peer is gone (seen by a read rather than the poller) and
/// fire the hang-up watch, if any.
pub(crate) fn peer_gone(entry: &IoEntry) {
    let hangup = {
        let mut st = lock(&entry.state);
        st.hung = true;
        st.probe = None;
        st.hangup.take()
    };
    if let Some(core) = hangup {
        crate::chan::close_core(&core, crate::chan::REASON_CANCELLED);
    }
}

pub(crate) fn unwatch_hangup(entry: &IoEntry) {
    let mut st = lock(&entry.state);
    st.hangup = None;
    st.probe = None;
}

/// Run `op` until it stops returning `WouldBlock`, waiting for `dir`
/// readiness in between. `deadline` bounds the whole operation.
pub(crate) fn retry<T>(
    entry: &IoEntry,
    dir: Dir,
    deadline: Option<Instant>,
    op: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    retry_until(entry, dir, deadline, None, op)
}

/// The error a wait ended by `cancel` returns.
pub(crate) fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "cancelled")
}

/// Like `retry`, but give up with `cancelled()` once `cancel` closes. A wait
/// in progress is woken by the close; bytes not yet read stay in the socket.
pub(crate) fn retry_cancel<T>(
    entry: &Arc<IoEntry>,
    dir: Dir,
    deadline: Option<Instant>,
    cancel: &crate::chan::ChanCore,
    op: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    let weak = Arc::downgrade(entry);
    let Some(hook) = cancel.add_hook(move || {
        if let Some(entry) = weak.upgrade() {
            kick(&entry, dir);
        }
    }) else {
        return Err(cancelled());
    };
    let result = retry_until(entry, dir, deadline, Some(cancel), op);
    cancel.remove_hook(hook);
    result
}

/// Wake everything waiting on `dir` so it retries.
fn kick(entry: &IoEntry, dir: Dir) {
    let woken = {
        let mut st = lock(&entry.state);
        let side = st.side(dir);
        side.seq += 1;
        std::mem::take(&mut side.waiters)
    };
    let mut wake = Vec::new();
    notify(entry, &woken, &mut wake);
    crate::sched::wake_io_batch(&wake);
}

fn retry_until<T>(
    entry: &IoEntry,
    dir: Dir,
    deadline: Option<Instant>,
    cancel: Option<&crate::chan::ChanCore>,
    mut op: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    loop {
        // An attempt that starts after `close` fails: a parked accept woken by
        // the close must not admit one more client.
        if lock(&entry.state).closed {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "socket closed"));
        }
        let seq = entry.seq(dir);
        match attempt(&mut op) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if cancel.is_some_and(|c| c.is_closed()) {
                    return Err(cancelled());
                }
                match wait(entry, dir, seq, deadline) {
                    Woke::Ready => {}
                    Woke::TimedOut => {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"))
                    }
                    Woke::Closed => {
                        return Err(io::Error::new(io::ErrorKind::NotConnected, "socket closed"))
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            other => return other,
        }
    }
}

/// One try of a socket operation, in its own frame: the caller may have parked
/// and resumed on another worker, and thread-local addresses (the GC heap, the
/// read buffer) must be computed on the thread that runs this attempt.
#[inline(never)]
fn attempt<T>(op: &mut impl FnMut() -> io::Result<T>) -> io::Result<T> {
    op()
}

/// Wait until `dir` readiness moves past `seq`, `deadline` passes, or the
/// socket is closed.
fn wait(entry: &IoEntry, dir: Dir, seq: u64, deadline: Option<Instant>) -> Woke {
    loop {
        {
            let mut st = lock(&entry.state);
            if st.closed {
                return Woke::Closed;
            }
            if st.side(dir).seq != seq {
                return Woke::Ready;
            }
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Woke::TimedOut;
        }
        if crate::sched::on_goroutine() {
            crate::sched::park_io(|me| {
                let mut st = lock(&entry.state);
                if st.side(dir).seq != seq || st.closed {
                    return false;
                }
                st.next_gen += 1;
                let gen = st.next_gen;
                let side = st.side(dir);
                side.waiters.push(WaitRec {
                    who: Waiter::Goroutine(me),
                    gen,
                    deadline,
                });
                if let Some(d) = deadline {
                    if side.armed.is_none_or(|t| t > d) {
                        side.armed = Some(d);
                        add_timer(d, entry.token, dir);
                    }
                }
                true
            });
        } else {
            let was = crate::gc::block_begin();
            let mut st = lock(&entry.state);
            if st.side(dir).seq == seq && !st.closed {
                st.next_gen += 1;
                let gen = st.next_gen;
                st.side(dir).waiters.push(WaitRec {
                    who: Waiter::Thread,
                    gen,
                    deadline: None,
                });
                let timeout = deadline.map(|d| d.saturating_duration_since(Instant::now()));
                st = match timeout {
                    Some(t) => {
                        entry
                            .cv
                            .wait_timeout(st, t)
                            .unwrap_or_else(|e| e.into_inner())
                            .0
                    }
                    None => entry.cv.wait(st).unwrap_or_else(|e| e.into_inner()),
                };
                st.side(dir).waiters.retain(|w| w.gen != gen);
            }
            drop(st);
            crate::gc::block_end(was);
        }
    }
}

fn add_timer(deadline: Instant, token: Token, dir: Dir) {
    let p = running();
    lock(&p.timers).push(Reverse((deadline, token.0, dir as u8)));
    let nanos = nanos_since_base(deadline);
    if nanos < p.earliest.fetch_min(nanos, Ordering::AcqRel) {
        let _ = p.waker.wake();
    }
}

fn base() -> Instant {
    static BASE: OnceLock<Instant> = OnceLock::new();
    *BASE.get_or_init(Instant::now)
}

fn nanos_since_base(t: Instant) -> u64 {
    t.saturating_duration_since(base())
        .as_nanos()
        .min(u64::MAX as u128) as u64
}

fn run(mut poll: Poll, p: &Poller) {
    let mut events = Events::with_capacity(1024);
    let mut wake = Vec::with_capacity(1024);
    loop {
        let timeout = next_timeout(p);
        if let Err(e) = poll.poll(&mut events, timeout) {
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            eprintln!("raven netpoll: {e}");
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        for ev in events.iter() {
            if ev.token() == WAKER {
                continue;
            }
            let Some(entry) = lock(&p.entries).get(&ev.token()).cloned() else {
                continue;
            };
            let broken = ev.is_error() || ev.is_read_closed() || ev.is_write_closed();
            let mut woken = Vec::new();
            let mut hangup = None;
            let mut probe = None;
            {
                let mut st = lock(&entry.state);
                if ev.is_error() || ev.is_read_closed() {
                    st.hung = true;
                    hangup = st.hangup.take();
                    st.probe = None;
                } else if ev.is_readable() && st.read.waiters.is_empty() {
                    probe = st.probe.clone();
                }
                if ev.is_readable() || broken {
                    st.read.seq += 1;
                    woken.append(&mut st.read.waiters);
                }
                if ev.is_writable() || broken {
                    st.write.seq += 1;
                    woken.append(&mut st.write.waiters);
                }
            }
            notify(&entry, &woken, &mut wake);
            if probe.is_some_and(|p| p()) {
                let mut st = lock(&entry.state);
                st.hung = true;
                st.probe = None;
                hangup = st.hangup.take();
            }
            if let Some(core) = hangup {
                crate::chan::close_core(&core, crate::chan::REASON_CANCELLED);
            }
        }
        expire_timers(p, &mut wake);
        crate::sched::wake_io_batch(&wake);
        wake.clear();
    }
}

/// Wake `woken`: threads at once, goroutines collected into `wake` so the
/// whole poll batch takes the scheduler lock once.
fn notify(entry: &IoEntry, woken: &[WaitRec], wake: &mut Vec<usize>) {
    let mut thread = false;
    for w in woken {
        match w.who {
            Waiter::Goroutine(id) => wake.push(id),
            Waiter::Thread => thread = true,
        }
    }
    if thread {
        entry.cv.notify_all();
    }
}

fn next_timeout(p: &Poller) -> Option<Duration> {
    let timers = lock(&p.timers);
    match timers.peek() {
        Some(Reverse((d, ..))) => {
            p.earliest.store(nanos_since_base(*d), Ordering::Release);
            Some(d.saturating_duration_since(Instant::now()))
        }
        None => {
            p.earliest.store(u64::MAX, Ordering::Release);
            None
        }
    }
}

fn expire_timers(p: &Poller, wake: &mut Vec<usize>) {
    let now = Instant::now();
    loop {
        let due = {
            let mut timers = lock(&p.timers);
            match timers.peek() {
                Some(Reverse((d, ..))) if *d <= now => timers.pop().map(|Reverse(t)| t),
                _ => None,
            }
        };
        let Some((at, token, dir)) = due else {
            break;
        };
        let Some(entry) = lock(&p.entries).get(&Token(token)).cloned() else {
            continue;
        };
        let dir = if dir == Dir::Read as u8 {
            Dir::Read
        } else {
            Dir::Write
        };
        let woken = {
            let mut st = lock(&entry.state);
            let side = st.side(dir);
            if side.armed != Some(at) {
                Vec::new()
            } else {
                side.armed = None;
                let (due, rest): (Vec<WaitRec>, Vec<WaitRec>) = side
                    .waiters
                    .drain(..)
                    .partition(|w| w.deadline.is_some_and(|d| d <= now));
                side.waiters = rest;
                if let Some(next) = side.waiters.iter().filter_map(|w| w.deadline).min() {
                    side.armed = Some(next);
                    add_timer(next, Token(token), dir);
                }
                due
            }
        };
        notify(&entry, &woken, wake);
    }
    compact_timers(p);
}

/// Drop the queued timers of sockets that have closed, once the heap has grown
/// well past the number of open sockets (connection churn with long timeouts).
fn compact_timers(p: &Poller) {
    if lock(&p.timers).len() < COMPACT_AT {
        return;
    }
    // Hold the entries lock through the filter (timers second): a socket
    // registered meanwhile is either seen here or cannot queue a timer until
    // the filter is done, so no live timer is dropped.
    let entries = lock(&p.entries);
    let mut timers = lock(&p.timers);
    if timers.len() < COMPACT_AT || timers.len() < entries.len() * 4 {
        return;
    }
    let kept: Vec<_> = timers
        .drain()
        .filter(|Reverse((_, token, _))| entries.contains_key(&Token(*token)))
        .collect();
    *timers = kept.into_iter().collect();
}
