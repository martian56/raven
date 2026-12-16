//! Runtime resources owned by the collector: atomics, semaphores, and the
//! scheduler entries behind channels and wait groups.
//!
//! A resource is a small GC object. Raven code holds it in a `str` field, the
//! one pointer type that crosses the C ABI, so it lives exactly as long as the
//! Raven value that owns it, and the sweep releases what it holds. Nothing has
//! to be freed by hand. Its first 24 bytes read as an empty string, so a
//! derived `to_string` or `==` on the owning class is harmless.

use super::{ObjectHeader, OBJECT_ALIGN};
use crate::gc::raven_gc_alloc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Mutex;

pub const TAG_RESOURCE: u32 = 0x08;

/// `header.cap` of a resource: what `value` holds.
const KIND_ATOMIC: u32 = 1;
const KIND_SEMA: u32 = 2;
const KIND_CHANNEL: u32 = 3;
const KIND_WAITGROUP: u32 = 4;
const KIND_CORE: u32 = 5;
const KIND_SELECT: u32 = 6;
const KIND_REGEX: u32 = 7;
const KIND_TLS_CONFIG: u32 = 8;
const KIND_TLS_SERVER_CONFIG: u32 = 9;
const KIND_CHILD: u32 = 10;

#[repr(C)]
pub struct Resource {
    /// `len` is 0, `cap` the kind.
    pub header: ObjectHeader,
    /// Where a `String` keeps its bytes; always points at an empty buffer.
    pub bytes: *const u8,
    /// The atomic value, a `Box<Sema>` pointer, or a scheduler id.
    pub value: AtomicI64,
}

static EMPTY: [u8; 8] = [0; 8];

pub(crate) const fn size_of_resource() -> usize {
    std::mem::size_of::<Resource>()
}

pub(crate) const fn align_of_resource() -> usize {
    OBJECT_ALIGN
}

fn new_resource(kind: u32, value: i64) -> *mut Resource {
    let r = raven_gc_alloc(size_of_resource(), align_of_resource(), TAG_RESOURCE) as *mut Resource;
    if r.is_null() {
        crate::fatal("out of memory allocating a sync object");
    }
    // SAFETY: r points to zeroed, writable, aligned storage.
    unsafe {
        std::ptr::write(
            r,
            Resource {
                header: ObjectHeader::new(TAG_RESOURCE, 0, kind),
                bytes: EMPTY.as_ptr(),
                value: AtomicI64::new(value),
            },
        );
    }
    r
}

pub(crate) fn new_chan(core: i64) -> *mut Resource {
    new_resource(KIND_CORE, core)
}

pub(crate) fn new_select(set: i64) -> *mut Resource {
    new_resource(KIND_SELECT, set)
}

pub(crate) fn value(r: *const Resource) -> i64 {
    cell(r).load(Ordering::Relaxed)
}

fn cell<'a>(r: *const Resource) -> &'a AtomicI64 {
    // SAFETY: Raven passes a live resource it holds a reference to.
    unsafe { &(*r).value }
}

/// Scheduler ids whose owners were collected. The sweep cannot take the
/// scheduler lock, so it queues them and the scheduler drops them the next
/// time it creates a channel or wait group.
static RELEASED: Mutex<Vec<(u32, i64)>> = Mutex::new(Vec::new());

pub(crate) fn take_released() -> Vec<(u32, i64)> {
    let mut q = RELEASED.lock().unwrap_or_else(|e| e.into_inner());
    if q.is_empty() {
        return Vec::new();
    }
    std::mem::take(&mut *q)
}

/// Registry handles (regexes, TLS configs, child processes) whose owners were
/// collected. The sweep cannot take a registry lock, so the next new handle
/// releases them.
static HANDLES: Mutex<Vec<(u32, i64)>> = Mutex::new(Vec::new());

fn release_handle(kind: u32, id: i64) {
    match kind {
        KIND_REGEX => crate::raven_regex_free(id),
        KIND_TLS_CONFIG => crate::tls::raven_tls_config_free(id),
        KIND_TLS_SERVER_CONFIG => crate::tls::raven_tls_server_config_free(id),
        KIND_CHILD => crate::raven_process_spawn_free(id),
        _ => {}
    }
}

fn new_handle(kind: u32, id: i64) -> *mut Resource {
    let queued = std::mem::take(&mut *HANDLES.lock().unwrap_or_else(|e| e.into_inner()));
    for (kind, id) in queued {
        release_handle(kind, id);
    }
    new_resource(kind, id)
}

/// Tie regex `id` to a GC object that frees it when collected.
#[no_mangle]
pub extern "C" fn raven_regex_owner(id: i64) -> *mut Resource {
    new_handle(KIND_REGEX, id)
}

#[no_mangle]
pub extern "C" fn raven_tls_config_owner(id: i64) -> *mut Resource {
    new_handle(KIND_TLS_CONFIG, id)
}

#[no_mangle]
pub extern "C" fn raven_tls_server_config_owner(id: i64) -> *mut Resource {
    new_handle(KIND_TLS_SERVER_CONFIG, id)
}

#[no_mangle]
pub extern "C" fn raven_child_owner(id: i64) -> *mut Resource {
    new_handle(KIND_CHILD, id)
}

/// Free what a handle owner holds now. Later calls, and the collector, then
/// do nothing.
#[no_mangle]
pub extern "C" fn raven_handle_free(r: *const Resource) {
    // SAFETY: Raven passes a live resource it holds.
    let kind = unsafe { (*r).header.cap };
    let id = cell(r).swap(0, Ordering::AcqRel);
    if id != 0 {
        release_handle(kind, id);
    }
}

pub(crate) fn is_channel_kind(kind: u32) -> bool {
    kind == KIND_CHANNEL
}

/// Release what a dead resource holds. Runs during the sweep, with the world
/// stopped.
///
/// # Safety
///
/// `r` must be an unreachable resource that is about to be freed.
pub(crate) unsafe fn finalize(r: *mut Resource) {
    // SAFETY: caller guarantees r is a resource.
    let (kind, value) = unsafe { ((*r).header.cap, (*r).value.load(Ordering::Relaxed)) };
    match kind {
        KIND_SEMA if value != 0 => {
            // SAFETY: the value came from Box::into_raw in raven_sema_new.
            drop(unsafe { Box::from_raw(value as *mut crate::sched::Sema) });
        }
        KIND_CORE if value != 0 => {
            // SAFETY: the value came from Arc::into_raw in chan::new_handle.
            unsafe { crate::chan::release(value) };
        }
        KIND_SELECT if value != 0 => {
            // SAFETY: the value came from Box::into_raw in raven_select_set_new.
            unsafe { crate::chan::release_select(value) };
        }
        KIND_REGEX | KIND_TLS_CONFIG | KIND_TLS_SERVER_CONFIG | KIND_CHILD if value != 0 => {
            HANDLES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((kind, value));
        }
        KIND_CHANNEL | KIND_WAITGROUP if value != 0 => {
            RELEASED
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((kind, value));
        }
        _ => {}
    }
}

pub(crate) unsafe fn buffer_bytes(r: *mut Resource) -> usize {
    // SAFETY: caller guarantees r is a resource.
    if unsafe { (*r).header.cap } == KIND_SEMA {
        std::mem::size_of::<crate::sched::Sema>()
    } else {
        0
    }
}

// ----- atomics -----

#[no_mangle]
pub extern "C" fn raven_atomic_obj_new(value: i64) -> *mut Resource {
    new_resource(KIND_ATOMIC, value)
}

#[no_mangle]
pub extern "C" fn raven_atomic_obj_load(r: *const Resource) -> i64 {
    cell(r).load(Ordering::SeqCst)
}

#[no_mangle]
pub extern "C" fn raven_atomic_obj_store(r: *const Resource, value: i64) {
    cell(r).store(value, Ordering::SeqCst)
}

/// Add `delta` and return the new value.
#[no_mangle]
pub extern "C" fn raven_atomic_obj_add(r: *const Resource, delta: i64) -> i64 {
    cell(r)
        .fetch_add(delta, Ordering::SeqCst)
        .wrapping_add(delta)
}

#[no_mangle]
pub extern "C" fn raven_atomic_obj_cas(r: *const Resource, expected: i64, new: i64) -> bool {
    cell(r)
        .compare_exchange(expected, new, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

#[no_mangle]
pub extern "C" fn raven_atomic_obj_swap(r: *const Resource, value: i64) -> i64 {
    cell(r).swap(value, Ordering::SeqCst)
}

// ----- semaphores -----

/// A counting semaphore with `permits` free permits. A mutex is a semaphore
/// with one.
#[no_mangle]
pub extern "C" fn raven_sema_new(permits: i64) -> *mut Resource {
    let sema = Box::into_raw(Box::new(crate::sched::Sema::new(permits.max(0))));
    new_resource(KIND_SEMA, sema as i64)
}

fn sema<'a>(r: *const Resource) -> &'a crate::sched::Sema {
    // SAFETY: a semaphore resource holds a live Box<Sema> until it is swept,
    // and the caller holds the resource.
    unsafe { &*(cell(r).load(Ordering::Relaxed) as *const crate::sched::Sema) }
}

/// Take a permit, parking the goroutine while none is free.
#[no_mangle]
pub extern "C" fn raven_sema_acquire(r: *const Resource) {
    let s = sema(r);
    // Critical sections are usually short, so spin briefly before parking:
    // a park and wake through the scheduler costs far more.
    for _ in 0..64 {
        if s.try_acquire() {
            return;
        }
        std::hint::spin_loop();
    }
    crate::sched::sema_acquire_slow(s);
}

/// Take a permit if one is free right now.
#[no_mangle]
pub extern "C" fn raven_sema_try_acquire(r: *const Resource) -> bool {
    sema(r).try_acquire()
}

/// Return a permit, handing it straight to a parked waiter if there is one.
#[no_mangle]
pub extern "C" fn raven_sema_release(r: *const Resource) {
    sema(r).release();
}

// ----- scheduler handles -----

/// Tie channel `id` to a GC object: when the object is collected, the channel's
/// scheduler entry is dropped.
#[no_mangle]
pub extern "C" fn raven_channel_owner(id: i64) -> *mut Resource {
    new_resource(KIND_CHANNEL, id)
}

/// Like `raven_channel_owner`, for wait group `id`.
#[no_mangle]
pub extern "C" fn raven_waitgroup_owner(id: i64) -> *mut Resource {
    new_resource(KIND_WAITGROUP, id)
}

const _: () = {
    assert!(std::mem::size_of::<Resource>() == 32);
    assert!(std::mem::offset_of!(Resource, bytes) == std::mem::offset_of!(super::String, bytes));
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_object_updates_in_place() {
        let a = raven_atomic_obj_new(5);
        assert_eq!(raven_atomic_obj_add(a, 3), 8);
        assert_eq!(raven_atomic_obj_swap(a, 1), 8);
        assert!(raven_atomic_obj_cas(a, 1, 2));
        assert!(!raven_atomic_obj_cas(a, 1, 3));
        assert_eq!(raven_atomic_obj_load(a), 2);
        // SAFETY: a came from the constructor and is freed once.
        unsafe { crate::gc::free_for_test(a as *mut ObjectHeader) };
    }

    #[test]
    fn sema_counts_permits_without_waiters() {
        let s = raven_sema_new(2);
        assert!(raven_sema_try_acquire(s));
        assert!(raven_sema_try_acquire(s));
        assert!(!raven_sema_try_acquire(s));
        raven_sema_release(s);
        assert!(raven_sema_try_acquire(s));
        // SAFETY: s came from the constructor and is freed once, which drops
        // the semaphore state.
        unsafe { crate::gc::free_for_test(s as *mut ObjectHeader) };
    }

    #[test]
    fn collected_channel_owner_queues_its_id() {
        let r = raven_channel_owner(987_654);
        // SAFETY: r came from the constructor and is freed once.
        unsafe { crate::gc::free_for_test(r as *mut ObjectHeader) };
        assert!(take_released().contains(&(KIND_CHANNEL, 987_654)));
    }

    /// The handle tests share the HANDLES queue.
    static HANDLE_TESTS: Mutex<()> = Mutex::new(());

    #[test]
    fn freed_handle_is_not_released_again() {
        let _serial = HANDLE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let r = raven_regex_owner(876_543);
        raven_handle_free(r);
        raven_handle_free(r);
        assert_eq!(value(r), 0);
        // SAFETY: r came from the constructor and is freed once.
        unsafe { crate::gc::free_for_test(r as *mut ObjectHeader) };
        assert!(!HANDLES.lock().unwrap().contains(&(KIND_REGEX, 876_543)));
    }

    #[test]
    fn collected_handle_is_queued() {
        let _serial = HANDLE_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let r = raven_child_owner(765_432);
        // SAFETY: r came from the constructor and is freed once.
        unsafe { crate::gc::free_for_test(r as *mut ObjectHeader) };
        assert!(HANDLES.lock().unwrap().contains(&(KIND_CHILD, 765_432)));
    }
}
