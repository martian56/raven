//! Channels, select, timers, and task handles for `std.sync`.
//!
//! A channel core keeps the counts and the wait queues; the values themselves
//! sit in a Raven `list[T]` owned by the `Channel[T]` object, so the collector
//! traces them with their real type. Every operation is split in two: a
//! `*_begin` call takes the core's lock once the operation can proceed, Raven
//! code moves the value into or out of the list, and the matching `*_end` call
//! updates the count, wakes a waiter, and unlocks. The lock is per channel and
//! the scheduler lock is only taken to park or wake a goroutine, so a send or
//! receive that does not block never touches it.
//!
//! Wakeups always happen with the core locked. A goroutine leaves a queue only
//! under the same lock, so a wake can never reach it after it has moved on to
//! wait for something else.

use crate::object::resource::{self, Resource};
use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, Weak};

pub(crate) struct ChanCore {
    locked: AtomicBool,
    st: UnsafeCell<ChanState>,
    /// Why the channel was closed, for contexts (0 when open).
    reason: AtomicI64,
    /// Set for a task's completion channel: the task's panic, if any.
    panic: Mutex<Option<std::string::String>>,
    panicked: AtomicBool,
    observed: AtomicBool,
    goroutine: AtomicI64,
    /// Run once when the channel closes (a socket read waiting on a context).
    hooks: Mutex<Vec<(u64, CloseHook)>>,
}

type CloseHook = Box<dyn FnOnce() + Send>;

// SAFETY: `st` is only touched with `locked` held.
unsafe impl Sync for ChanCore {}
unsafe impl Send for ChanCore {}

struct ChanState {
    cap: usize,
    count: usize,
    closed: bool,
    recvq: VecDeque<usize>,
    sendq: VecDeque<usize>,
    /// Values ever pushed and taken. A blocked `send` leaves its value in
    /// the list and waits here with its value's number until enough values
    /// are taken that it fits in the buffer, so a receiver takes it without
    /// waking the sender first.
    pushed: u64,
    taken: u64,
    offers: VecDeque<(u64, usize)>,
    /// Channels closed together with this one (child contexts).
    children: Vec<Weak<ChanCore>>,
}

impl ChanState {
    fn can_send(&self) -> bool {
        if self.cap == 0 {
            !self.recvq.is_empty() && self.offers.is_empty()
        } else {
            self.count < self.cap
        }
    }

    /// Whether value number `seq` has been taken or fits in the buffer.
    fn delivered(&self, seq: u64) -> bool {
        seq < self.taken + self.cap as u64
    }
}

impl ChanCore {
    pub(crate) fn new(cap: usize) -> ChanCore {
        ChanCore {
            locked: AtomicBool::new(false),
            st: UnsafeCell::new(ChanState {
                cap,
                count: 0,
                closed: false,
                recvq: VecDeque::new(),
                sendq: VecDeque::new(),
                pushed: 0,
                taken: 0,
                offers: VecDeque::new(),
                children: Vec::new(),
            }),
            reason: AtomicI64::new(0),
            panic: Mutex::new(None),
            panicked: AtomicBool::new(false),
            observed: AtomicBool::new(false),
            goroutine: AtomicI64::new(0),
            hooks: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.reason.load(Ordering::SeqCst) != 0
    }

    /// Run `f` when the channel closes. Returns its id for `remove_hook`, or
    /// None without running it if the channel is already closed.
    pub(crate) fn add_hook(&self, f: impl FnOnce() + Send + 'static) -> Option<u64> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let mut hooks = self.hooks.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_closed() {
            return None;
        }
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        hooks.push((id, Box::new(f)));
        Some(id)
    }

    pub(crate) fn remove_hook(&self, id: u64) {
        self.hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(h, _)| *h != id);
    }

    fn run_hooks(&self) {
        let hooks = std::mem::take(&mut *self.hooks.lock().unwrap_or_else(|e| e.into_inner()));
        for (_, f) in hooks {
            f();
        }
    }

    #[inline]
    fn lock(&self) {
        if self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            self.lock_slow();
        }
    }

    /// Spin, then yield the thread outside the collector's running set: the
    /// holder may be waiting for a collection that must not wait for us.
    #[cold]
    #[inline(never)]
    fn lock_slow(&self) {
        let mut spins = 0u32;
        loop {
            if !self.locked.load(Ordering::Relaxed)
                && self
                    .locked
                    .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
            {
                return;
            }
            spins += 1;
            if spins < 128 {
                std::hint::spin_loop();
            } else {
                let was = crate::gc::block_begin();
                std::thread::yield_now();
                crate::gc::block_end(was);
            }
        }
    }

    #[inline]
    fn unlock(&self) {
        self.locked.store(false, Ordering::Release);
    }

    /// # Safety
    /// The caller holds the lock.
    #[allow(clippy::mut_from_ref)]
    unsafe fn state(&self) -> &mut ChanState {
        // SAFETY: the lock gives exclusive access.
        unsafe { &mut *self.st.get() }
    }
}

// ----- handles -----

fn core<'a>(r: *const Resource) -> &'a ChanCore {
    // SAFETY: a channel resource holds a live Arc<ChanCore> until it is
    // swept, and the caller holds the resource.
    unsafe { &*(resource::value(r) as *const ChanCore) }
}

pub(crate) fn core_arc(r: *const Resource) -> Arc<ChanCore> {
    let p = resource::value(r) as *const ChanCore;
    // SAFETY: as in `core`; this adds a reference for the new Arc.
    unsafe {
        Arc::increment_strong_count(p);
        Arc::from_raw(p)
    }
}

fn new_handle(core: ChanCore) -> *mut Resource {
    resource::new_chan(Arc::into_raw(Arc::new(core)) as i64)
}

/// Release the Arc a swept channel resource held, reporting a task panic
/// that nobody joined.
///
/// # Safety
/// `value` came from `new_handle` and is released once.
pub(crate) unsafe fn release(value: i64) {
    // SAFETY: caller guarantees.
    let core = unsafe { Arc::from_raw(value as *const ChanCore) };
    if report_unjoined(&core) {
        std::process::exit(101);
    }
}

/// Print the panic of a task nobody joined. Returns whether there was one.
fn report_unjoined(core: &ChanCore) -> bool {
    if !core.panicked.load(Ordering::SeqCst) || core.observed.swap(true, Ordering::SeqCst) {
        return false;
    }
    let msg = core
        .panic
        .try_lock()
        .ok()
        .and_then(|m| m.clone())
        .unwrap_or_default();
    eprintln!(
        "raven panic: {msg} (in goroutine {}, whose task was never joined)",
        core.goroutine.load(Ordering::SeqCst)
    );
    true
}

/// Tasks that panicked, checked when the program exits so a panic nobody
/// joined is reported even if its handle was never collected.
static PANICKED: Mutex<Vec<Weak<ChanCore>>> = Mutex::new(Vec::new());

extern "C" {
    fn atexit(f: extern "C" fn()) -> std::ffi::c_int;
    fn _exit(code: std::ffi::c_int) -> !;
}

extern "C" fn check_unjoined_at_exit() {
    let tasks = std::mem::take(&mut *PANICKED.lock().unwrap_or_else(|e| e.into_inner()));
    let mut any = false;
    for t in tasks {
        if let Some(core) = t.upgrade() {
            any |= report_unjoined(&core);
        }
    }
    if any {
        // SAFETY: ends the process without running the remaining exit
        // handlers again.
        unsafe { _exit(101) };
    }
}

/// The close reason `std.sync` reads as "cancelled".
pub(crate) const REASON_CANCELLED: i64 = 1;

// ----- waking -----

/// Wake one goroutine from `q`, with the core locked.
fn wake_one(q: &mut VecDeque<usize>) {
    if let Some(id) = q.pop_front() {
        crate::sched::wake_ids(&[id]);
    }
}

fn close_locked(c: &ChanCore, reason: i64) -> Vec<Weak<ChanCore>> {
    // SAFETY: the caller holds the lock.
    let st = unsafe { c.state() };
    if st.closed {
        return Vec::new();
    }
    st.closed = true;
    c.reason.store(reason, Ordering::SeqCst);
    let ids: Vec<usize> = st
        .recvq
        .drain(..)
        .chain(st.sendq.drain(..))
        .chain(st.offers.drain(..).map(|(_, id)| id))
        .collect();
    crate::sched::wake_ids(&ids);
    std::mem::take(&mut st.children)
}

/// Close `c` and every channel linked below it. Returns whether `c` was open.
pub(crate) fn close_core(c: &ChanCore, reason: i64) -> bool {
    c.lock();
    // SAFETY: locked.
    let was_open = !unsafe { c.state() }.closed;
    let children = close_locked(c, reason);
    c.unlock();
    if was_open {
        c.run_hooks();
    }
    for child in children {
        if let Some(child) = child.upgrade() {
            close_core(&child, reason);
        }
    }
    was_open
}

/// A timer or signal deposit: one valueless item, dropped when the buffer is
/// full (as a Go ticker drops ticks).
pub(crate) fn deliver_core(c: &ChanCore) {
    c.lock();
    // SAFETY: locked.
    let st = unsafe { c.state() };
    if !st.closed && st.count < st.cap.max(1) {
        st.count += 1;
        wake_one(&mut st.recvq);
    }
    c.unlock();
}

// ----- channel operations -----

const OK: i64 = 1;
const CLOSED: i64 = 0;
const WOULD_BLOCK: i64 = -1;
/// A blocking send that must wait: push the value, then call
/// `raven_chan_offer_end`, which waits for it to be taken.
const OFFER: i64 = 2;

/// A channel of capacity `cap` (0 for unbuffered).
#[no_mangle]
pub extern "C" fn raven_chan_new(cap: i64) -> *mut Resource {
    new_handle(ChanCore::new(cap.max(0) as usize))
}

fn send_begin(c: &ChanCore, block: bool) -> i64 {
    c.lock();
    // SAFETY: locked.
    let st = unsafe { c.state() };
    if st.closed {
        c.unlock();
        return CLOSED;
    }
    if st.can_send() {
        return OK;
    }
    if !block {
        c.unlock();
        return WOULD_BLOCK;
    }
    OFFER
}

/// Start a blocking send. Returns 0 if the channel is closed; otherwise the
/// channel is locked and the caller pushes the value, then calls
/// `raven_chan_send_end` on 1 or `raven_chan_offer_end` on 2.
#[no_mangle]
pub extern "C" fn raven_chan_send_begin(r: *const Resource) -> i64 {
    send_begin(core(r), true)
}

/// Like `raven_chan_send_begin` without waiting: -1 when the channel is full.
#[no_mangle]
pub extern "C" fn raven_chan_try_send_begin(r: *const Resource) -> i64 {
    send_begin(core(r), false)
}

/// Finish a send: count the pushed value, wake a receiver, and unlock.
#[no_mangle]
pub extern "C" fn raven_chan_send_end(r: *const Resource) {
    let c = core(r);
    // SAFETY: the matching begin left the channel locked.
    let st = unsafe { c.state() };
    st.count += 1;
    st.pushed += 1;
    wake_one(&mut st.recvq);
    c.unlock();
}

/// Finish a send that could not complete at once: the pushed value waits in
/// the list for a receiver, and the sender parks until it is taken (or fits
/// in the buffer) or the channel closes. Receivers drain it either way.
#[no_mangle]
pub extern "C" fn raven_chan_offer_end(r: *const Resource) {
    offer_end(core(r));
}

#[inline(never)]
fn offer_end(c: &ChanCore) {
    let me = crate::sched::current_id();
    // SAFETY: the matching begin left the channel locked.
    let st = unsafe { c.state() };
    let seq = st.pushed;
    st.count += 1;
    st.pushed += 1;
    wake_one(&mut st.recvq);
    loop {
        // SAFETY: locked.
        let st = unsafe { c.state() };
        if st.closed || st.delivered(seq) {
            st.offers.retain(|&(_, w)| w != me);
            c.unlock();
            return;
        }
        if !st.offers.iter().any(|&(_, w)| w == me) {
            st.offers.push_back((seq, me));
        }
        crate::sched::block_current(me);
        c.unlock();
        crate::sched::park(me);
        c.lock();
    }
}

#[inline(never)]
fn recv_begin(c: &ChanCore, block: bool) -> i64 {
    let me = crate::sched::current_id();
    loop {
        c.lock();
        // SAFETY: locked.
        let st = unsafe { c.state() };
        st.recvq.retain(|&w| w != me);
        if st.count > 0 {
            return OK;
        }
        if st.closed {
            c.unlock();
            return CLOSED;
        }
        if !block {
            c.unlock();
            return WOULD_BLOCK;
        }
        st.recvq.push_back(me);
        // An unbuffered sender waits for a receiver to show up.
        if st.cap == 0 {
            wake_one(&mut st.sendq);
        }
        crate::sched::block_current(me);
        c.unlock();
        crate::sched::park(me);
    }
}

/// Wait until a value can be received. Returns 1 with the channel locked
/// (take the oldest value, then call `raven_chan_recv_end`) or 0 once the
/// channel is closed and drained.
#[no_mangle]
pub extern "C" fn raven_chan_recv_begin(r: *const Resource) -> i64 {
    recv_begin(core(r), true)
}

/// Like `raven_chan_recv_begin` without waiting: -1 when nothing is buffered.
#[no_mangle]
pub extern "C" fn raven_chan_try_recv_begin(r: *const Resource) -> i64 {
    recv_begin(core(r), false)
}

/// Finish a receive: uncount the taken value, wake a sender, and unlock.
#[no_mangle]
pub extern "C" fn raven_chan_recv_end(r: *const Resource) {
    let c = core(r);
    // SAFETY: the matching begin left the channel locked.
    let st = unsafe { c.state() };
    st.count -= 1;
    st.taken += 1;
    while let Some(&(seq, id)) = st.offers.front() {
        if !st.delivered(seq) {
            break;
        }
        st.offers.pop_front();
        crate::sched::wake_ids(&[id]);
    }
    if st.can_send() {
        wake_one(&mut st.sendq);
    }
    // Another receiver may have been promised this value's wakeup.
    if st.count > 0 {
        wake_one(&mut st.recvq);
    }
    c.unlock();
}

/// Close the channel: receivers drain what is buffered and then see the
/// close, and sends fail. Returns false if it was already closed.
#[no_mangle]
pub extern "C" fn raven_chan_close(r: *const Resource) -> bool {
    close_core(core(r), 1)
}

/// Close with a reason code that `raven_chan_reason` reports.
#[no_mangle]
pub extern "C" fn raven_chan_close_with(r: *const Resource, reason: i64) -> bool {
    close_core(core(r), reason.max(1))
}

#[no_mangle]
pub extern "C" fn raven_chan_reason(r: *const Resource) -> i64 {
    core(r).reason.load(Ordering::SeqCst)
}

#[no_mangle]
pub extern "C" fn raven_chan_is_closed(r: *const Resource) -> bool {
    core(r).reason.load(Ordering::SeqCst) != 0
}

/// Values waiting in the buffer.
#[no_mangle]
pub extern "C" fn raven_chan_len(r: *const Resource) -> i64 {
    let c = core(r);
    c.lock();
    // SAFETY: locked.
    let st = unsafe { c.state() };
    let n = st.count.min(st.cap);
    c.unlock();
    n as i64
}

#[no_mangle]
pub extern "C" fn raven_chan_cap(r: *const Resource) -> i64 {
    let c = core(r);
    c.lock();
    // SAFETY: locked.
    let n = unsafe { c.state() }.cap;
    c.unlock();
    n as i64
}

/// Close `child` when `parent` closes, or now if it already has.
#[no_mangle]
pub extern "C" fn raven_chan_link(parent: *const Resource, child: *const Resource) {
    let p = core(parent);
    let c = core_arc(child);
    p.lock();
    // SAFETY: locked.
    let st = unsafe { p.state() };
    if st.closed {
        let reason = p.reason.load(Ordering::SeqCst);
        p.unlock();
        close_core(&c, reason);
        return;
    }
    st.children.retain(|w| w.strong_count() > 0);
    st.children.push(Arc::downgrade(&c));
    p.unlock();
}

// ----- timers -----

/// A channel that receives one value after `ms` milliseconds, or one every
/// `ms` milliseconds when `periodic`.
#[no_mangle]
pub extern "C" fn raven_chan_timer(ms: i64, periodic: bool) -> *mut Resource {
    let r = new_handle(ChanCore::new(1));
    crate::sched::add_core_timer(ms, periodic, core_arc(r), 0);
    r
}

/// Close the channel after `ms` milliseconds with reason `reason`.
#[no_mangle]
pub extern "C" fn raven_chan_close_after(r: *const Resource, ms: i64, reason: i64) {
    crate::sched::add_core_timer(ms, false, core_arc(r), reason.max(1));
}

/// Stop every timer that targets this channel. Returns whether one was
/// still pending.
#[no_mangle]
pub extern "C" fn raven_chan_timer_stop(r: *const Resource) -> bool {
    crate::sched::stop_core_timers(core(r) as *const ChanCore)
}

// ----- select -----

pub(crate) struct SelectSet {
    arms: Vec<(Arc<ChanCore>, bool)>,
    closed: bool,
}

fn select<'a>(r: *const Resource) -> &'a mut SelectSet {
    // SAFETY: a select resource holds a live Box<SelectSet> until it is
    // swept; one goroutine uses it at a time.
    unsafe { &mut *(resource::value(r) as *mut SelectSet) }
}

/// # Safety
/// `value` came from `raven_select_set_new` and is released once.
pub(crate) unsafe fn release_select(value: i64) {
    // SAFETY: caller guarantees.
    drop(unsafe { Box::from_raw(value as *mut SelectSet) });
}

#[no_mangle]
pub extern "C" fn raven_select_set_new() -> *mut Resource {
    let set = Box::new(SelectSet {
        arms: Vec::new(),
        closed: false,
    });
    resource::new_select(Box::into_raw(set) as i64)
}

/// Add a receive arm (`send` false) or a send arm on channel `chan`. Returns
/// the arm's index.
#[no_mangle]
pub extern "C" fn raven_select_set_add(
    set: *const Resource,
    chan: *const Resource,
    send: bool,
) -> i64 {
    let s = select(set);
    s.arms.push((core_arc(chan), send));
    (s.arms.len() - 1) as i64
}

/// Whether the arm the last wait picked fired because its channel is closed
/// (a receive on a drained closed channel, or a send on a closed one). The
/// channel is then not locked.
#[no_mangle]
pub extern "C" fn raven_select_set_closed(set: *const Resource) -> bool {
    select(set).closed
}

fn arm_ready(st: &ChanState, send: bool) -> bool {
    if send {
        st.closed || st.can_send()
    } else {
        st.count > 0 || st.closed
    }
}

/// Hand on a wakeup that was meant for a select which took another arm.
fn pass_on(st: &mut ChanState, send: bool) {
    if send {
        if st.closed || st.can_send() {
            wake_one(&mut st.sendq);
        }
    } else if st.count > 0 || st.closed {
        wake_one(&mut st.recvq);
    }
}

/// Wait for one arm of `set` to be ready, lowest index first. Returns its
/// index with its channel locked, to be finished with the matching `*_end`
/// call, unless `raven_select_set_closed` says it fired on a close. With
/// `block` false, returns -1 at once when no arm is ready.
#[no_mangle]
pub extern "C" fn raven_select_set_wait(set: *const Resource, block: bool) -> i64 {
    select_wait(select(set), block)
}

#[inline(never)]
fn select_wait(s: &mut SelectSet, block: bool) -> i64 {
    s.closed = false;
    if s.arms.is_empty() {
        return -1;
    }
    let me = crate::sched::current_id();
    let mut order: Vec<usize> = (0..s.arms.len()).collect();
    order.sort_by_key(|&i| Arc::as_ptr(&s.arms[i].0) as usize);
    order.dedup_by_key(|i| Arc::as_ptr(&s.arms[*i].0) as usize);
    let mut registered = false;
    loop {
        for &i in &order {
            s.arms[i].0.lock();
        }
        let mut popped = vec![false; s.arms.len()];
        for (i, (c, send)) in s.arms.iter().enumerate() {
            // SAFETY: every arm's channel is locked.
            let st = unsafe { c.state() };
            let q = if *send { &mut st.sendq } else { &mut st.recvq };
            if registered {
                popped[i] = !q.contains(&me);
                q.retain(|&w| w != me);
            }
        }
        let chosen = s.arms.iter().position(|(c, send)| {
            // SAFETY: locked.
            arm_ready(unsafe { c.state() }, *send)
        });
        if chosen.is_some() || !block {
            for (i, (c, send)) in s.arms.iter().enumerate() {
                if popped[i] && Some(i) != chosen {
                    // SAFETY: locked.
                    pass_on(unsafe { c.state() }, *send);
                }
            }
            let keep = chosen.map(|i| {
                let (c, send) = &s.arms[i];
                // SAFETY: locked.
                let st = unsafe { c.state() };
                let closed = if *send {
                    st.closed
                } else {
                    st.count == 0 && st.closed
                };
                s.closed = closed;
                if closed {
                    std::ptr::null()
                } else {
                    Arc::as_ptr(c)
                }
            });
            for &i in &order {
                let c = &s.arms[i].0;
                if keep != Some(Arc::as_ptr(c)) {
                    c.unlock();
                }
            }
            return chosen.map_or(-1, |i| i as i64);
        }
        for (c, send) in &s.arms {
            // SAFETY: locked.
            let st = unsafe { c.state() };
            if *send {
                st.sendq.push_back(me);
            } else {
                st.recvq.push_back(me);
                if st.cap == 0 {
                    wake_one(&mut st.sendq);
                }
            }
        }
        registered = true;
        crate::sched::block_current(me);
        for &i in &order {
            s.arms[i].0.unlock();
        }
        crate::sched::park(me);
    }
}

// ----- tasks -----

/// The completion channel of a task: closed when the task's body returns or
/// panics.
#[no_mangle]
pub extern "C" fn raven_task_new() -> *mut Resource {
    new_handle(ChanCore::new(0))
}

/// Run the calling goroutine as task `r`: a panic ends only this goroutine
/// and is kept for `join`.
#[no_mangle]
pub extern "C" fn raven_task_arm(r: *const Resource) {
    let c = core_arc(r);
    c.goroutine
        .store(crate::sched::current_id() as i64, Ordering::SeqCst);
    crate::sched::arm_task(c);
}

/// The task's body returned.
#[no_mangle]
pub extern "C" fn raven_task_finish(r: *const Resource) {
    crate::sched::disarm_task();
    close_core(core(r), 1);
}

/// Record a panic for the task and wake its joiners. Called from
/// `sched::isolate_panic` after the goroutine's defers ran.
pub(crate) fn task_panicked(c: &Arc<ChanCore>, msg: &str) {
    if let Ok(mut m) = c.panic.lock() {
        *m = Some(msg.to_string());
    }
    if !c.panicked.swap(true, Ordering::SeqCst) {
        static REGISTER: std::sync::Once = std::sync::Once::new();
        // SAFETY: registers a plain function with the C runtime.
        REGISTER.call_once(|| unsafe {
            atexit(check_unjoined_at_exit);
        });
        let mut tasks = PANICKED.lock().unwrap_or_else(|e| e.into_inner());
        tasks.retain(|w| w.strong_count() > 0);
        tasks.push(Arc::downgrade(c));
    }
}

pub(crate) fn task_done(c: &ChanCore) {
    close_core(c, 2);
}

/// Whether the finished task panicked. Marks the panic as seen.
#[no_mangle]
pub extern "C" fn raven_task_panicked(r: *const Resource) -> bool {
    let c = core(r);
    c.observed.store(true, Ordering::SeqCst);
    c.panicked.load(Ordering::SeqCst)
}

#[no_mangle]
pub extern "C" fn raven_task_panic_message(r: *const Resource) -> *mut crate::object::String {
    let msg = core(r)
        .panic
        .lock()
        .ok()
        .and_then(|m| m.clone())
        .unwrap_or_default();
    crate::object::raven_string_from_bytes(msg.as_ptr(), msg.len())
}

#[no_mangle]
pub extern "C" fn raven_task_goroutine(r: *const Resource) -> i64 {
    core(r).goroutine.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn free(r: *mut Resource) {
        // SAFETY: r came from a constructor here and is freed once.
        unsafe { crate::gc::free_for_test(r as *mut crate::object::ObjectHeader) };
    }

    #[test]
    fn buffered_channel_counts_and_closes() {
        let ch = raven_chan_new(2);
        assert_eq!(raven_chan_try_send_begin(ch), OK);
        raven_chan_send_end(ch);
        assert_eq!(raven_chan_try_send_begin(ch), OK);
        raven_chan_send_end(ch);
        assert_eq!(raven_chan_try_send_begin(ch), WOULD_BLOCK);
        assert_eq!(raven_chan_len(ch), 2);
        assert!(raven_chan_close(ch));
        assert!(!raven_chan_close(ch));
        assert_eq!(raven_chan_try_send_begin(ch), CLOSED);
        // Buffered values still drain after the close.
        assert_eq!(raven_chan_recv_begin(ch), OK);
        raven_chan_recv_end(ch);
        assert_eq!(raven_chan_try_recv_begin(ch), OK);
        raven_chan_recv_end(ch);
        assert_eq!(raven_chan_recv_begin(ch), CLOSED);
        free(ch);
    }

    #[test]
    fn unbuffered_send_needs_a_receiver() {
        let ch = raven_chan_new(0);
        assert_eq!(raven_chan_try_send_begin(ch), WOULD_BLOCK);
        assert_eq!(raven_chan_try_recv_begin(ch), WOULD_BLOCK);
        free(ch);
    }

    #[test]
    fn select_poll_picks_the_first_ready_arm() {
        let a = raven_chan_new(1);
        let b = raven_chan_new(1);
        let set = raven_select_set_new();
        assert_eq!(raven_select_set_add(set, a, false), 0);
        assert_eq!(raven_select_set_add(set, b, true), 1);
        assert_eq!(raven_select_set_add(set, a, true), 2);
        // `a` is empty and `b` has room: the send on `b` is ready.
        assert_eq!(raven_select_set_wait(set, false), 1);
        assert!(!raven_select_set_closed(set));
        raven_chan_send_end(b);
        // `b` is full now, so only the send on `a` is ready.
        assert_eq!(raven_select_set_wait(set, false), 2);
        raven_chan_send_end(a);
        assert_eq!(raven_select_set_wait(set, false), 0);
        raven_chan_recv_end(a);
        raven_chan_close(a);
        assert_eq!(raven_select_set_wait(set, false), 0);
        assert!(raven_select_set_closed(set));
        free(set);
        free(a);
        free(b);
    }

    #[test]
    fn closing_a_parent_closes_linked_children() {
        let parent = raven_chan_new(0);
        let child = raven_chan_new(0);
        let grandchild = raven_chan_new(0);
        raven_chan_link(parent, child);
        raven_chan_link(child, grandchild);
        assert!(raven_chan_close_with(parent, 7));
        assert_eq!(raven_chan_reason(grandchild), 7);
        assert!(raven_chan_is_closed(child));
        free(grandchild);
        free(child);
        free(parent);
    }
}
