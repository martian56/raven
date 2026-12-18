//! Young collections through the public C ABI.
//!
//! These run in their own test binary, one at a time, as threads in the
//! collector's running set: a test thread outside it is not stopped by
//! another test's collection, which could then mark an object while this
//! thread stores into it.

use raven_runtime::gc::{
    raven_gc_collect, raven_gc_collect_young, raven_gc_enter_running, raven_gc_exit_running,
};
use raven_runtime::{
    raven_gc_pop_roots, raven_gc_push_root, raven_list_new, raven_list_push, raven_string_new,
    ObjectHeader, RavenList as List, RavenString, TAG_STRING,
};
use std::sync::Mutex;

/// Bit 31 of `gc_bits`, set on every object a collection kept.
const LOG_BIT: u32 = 1 << 31;

static SERIAL: Mutex<()> = Mutex::new(());

fn in_raven(body: impl FnOnce() + Send + 'static) {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    std::thread::spawn(move || {
        struct Running;
        impl Drop for Running {
            fn drop(&mut self) {
                raven_gc_exit_running();
            }
        }
        raven_gc_enter_running();
        let _running = Running;
        body();
    })
    .join()
    .unwrap();
}

fn push(list: *mut u8, s: *mut RavenString) {
    raven_list_push(list as *mut List, &s as *const _ as *const u8);
}

/// Every element of `list` is still a live string.
fn assert_strings(list: *mut u8, len: u32) {
    // SAFETY: the list is rooted by the caller.
    unsafe {
        let l = list as *const List;
        assert_eq!((*l).header.len, len);
        let slots = (*l).elements as *const *mut ObjectHeader;
        for i in 0..len as usize {
            assert_eq!((**slots.add(i)).tag, TAG_STRING, "element {i}");
        }
    }
}

#[test]
fn young_collection_keeps_an_object_stored_into_an_old_list() {
    in_raven(|| {
        let mut list = raven_list_new(8, 8, 0, 1) as *mut u8;
        raven_gc_push_root(&mut list);
        for _ in 0..2000 {
            push(list, raven_string_new(40));
        }
        raven_gc_collect();
        for _ in 0..5000 {
            let _garbage = raven_string_new(40);
        }
        let young = raven_string_new(40);
        push(list, young);
        raven_gc_collect_young();
        for _ in 0..5000 {
            let _garbage = raven_string_new(40);
        }
        raven_gc_collect_young();
        // SAFETY: `young` is reachable from the rooted list.
        let bits = unsafe { (*(young as *mut ObjectHeader)).gc_bits };
        assert_ne!(bits & LOG_BIT, 0, "the young string was not promoted");
        assert_strings(list, 2001);
        raven_gc_pop_roots(1);
    });
}

#[test]
fn young_collections_keep_old_objects_and_sweep_pages_on_allocation() {
    in_raven(|| {
        let mut list = raven_list_new(8, 8, 0, 1) as *mut u8;
        raven_gc_push_root(&mut list);
        for _ in 0..10_000 {
            push(list, raven_string_new(40));
        }
        raven_gc_collect();
        for round in 0..5 {
            for i in 0..120_000 {
                if i % 6 == 0 {
                    push(list, raven_string_new(40));
                }
                let _garbage = raven_string_new(40);
            }
            raven_gc_collect_young();
            assert_strings(list, 10_000 + 20_000 * (round + 1));
        }
        raven_gc_collect();
        assert_strings(list, 110_000);
        raven_gc_pop_roots(1);
    });
}
