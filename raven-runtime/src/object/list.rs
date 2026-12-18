//! In-memory layout, constructor, and accessors for Raven `List<T>`.
//!
//! See `docs/specs/object-layout.md` for the byte-exact field
//! offsets the back-end relies on.

use super::{ObjectHeader, OBJECT_ALIGN, TAG_LIST};
use crate::gc::raven_gc_alloc;
use crate::{raven_alloc, raven_dealloc};
use std::mem::align_of;
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

/// Boxed `List<T>`. The header carries `len` (element count) and
/// `cap` (slot capacity); `element_size`/`element_align` describe one
/// slot; `elements` owns a buffer of `cap * element_size` bytes.
#[repr(C)]
pub struct List {
    /// Standard 16-byte object header. `tag == TAG_LIST`.
    pub header: ObjectHeader,
    /// Size in bytes of one element slot.
    pub element_size: u32,
    /// Alignment in bytes of one element slot.
    pub element_align: u32,
    /// Nonzero when each element slot is a GC pointer the collector must
    /// trace. Zero for scalar elements (the buffer is opaque bytes).
    /// Codegen sets it from the static element type.
    pub elements_are_gc_ptrs: u32,
    /// Reserved padding; keeps `elements` 8-byte aligned. Always zero.
    pub _pad: u32,
    /// Owned buffer of `header.cap * element_size` bytes. Null when
    /// `header.cap == 0`.
    pub elements: *mut u8,
}

/// Allocate a fresh `List` with the given per-element shape and slot
/// capacity. Header is `len = 0`, `cap = cap`. Elements buffer is
/// zero-filled.
///
/// `elements_are_gc_ptrs` is nonzero when each slot holds a GC pointer
/// the collector traces; zero for scalar elements.
///
/// Returns null on allocation failure or invalid layout.
#[no_mangle]
pub extern "C" fn raven_list_new(
    element_size: u32,
    element_align: u32,
    cap: u32,
    elements_are_gc_ptrs: u32,
) -> *mut List {
    if element_align != 0 && !element_align.is_power_of_two() {
        return ptr::null_mut();
    }
    // Allocate the owned buffer first so a body-allocation failure does
    // not leave a half-registered object in the collector.
    let buffer = match alloc_elements(element_size, element_align, cap) {
        Some(p) => p,
        None => return ptr::null_mut(),
    };
    let list_ptr = raven_gc_alloc(size_of_list(), align_of_list(), TAG_LIST) as *mut List;
    if list_ptr.is_null() {
        free_element_buffer(buffer, element_size, element_align, cap);
        return ptr::null_mut();
    }
    // SAFETY: list_ptr points to writable, correctly aligned storage.
    unsafe {
        ptr::write(
            list_ptr,
            List {
                header: ObjectHeader::new(TAG_LIST, 0, cap),
                element_size,
                element_align,
                elements_are_gc_ptrs,
                _pad: 0,
                elements: buffer,
            },
        );
    }
    list_ptr
}

/// Return the current element count, i.e. `header.len`.
///
/// Returns zero when `l` is null.
#[no_mangle]
pub extern "C" fn raven_list_len(l: *const List) -> u32 {
    if l.is_null() {
        return 0;
    }
    // SAFETY: caller passes a pointer obtained from a constructor.
    unsafe { (*l).header.len }
}

/// Return a pointer to the element buffer.
///
/// The buffer holds `raven_list_len(l) * element_size` initialised
/// bytes. Returns null when `l` is null.
#[no_mangle]
pub extern "C" fn raven_list_elements(l: *const List) -> *mut u8 {
    if l.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: caller passes a pointer obtained from a constructor.
    unsafe { (*l).elements }
}

/// Append one element to the list, growing the buffer if needed.
///
/// Copies `element_size` bytes from `payload` into the slot at index
/// `header.len`, then increments `header.len`. The growth policy
/// doubles `cap` each time (starting from 4 when the list is empty).
///
/// No-op when `l` is null or `payload` is null.
#[no_mangle]
pub extern "C" fn raven_list_push(l: *mut List, payload: *const u8) {
    if l.is_null() || payload.is_null() {
        return;
    }
    // SAFETY: caller passes a pointer obtained from a constructor.
    let (elem_size, elem_align) = unsafe { ((*l).element_size, (*l).element_align) };
    loop {
        // Read `cap` before `elements`: a grower publishes the buffer before
        // its capacity, so the buffer seen here holds at least `cap` slots.
        let (len, cap, elements) = (load_len(l), load_cap(l), load_elements(l));
        if len == u32::MAX {
            too_long();
        }
        if elem_size == 0 {
            // Zero-sized elements still count for `len` but never copy.
            store_len(l, len + 1);
            return;
        }
        if len < cap {
            // SAFETY: `len < cap`, and `elements` has at least `cap` slots.
            unsafe {
                let dst = elements.add((len as usize) * (elem_size as usize));
                ptr::copy_nonoverlapping(payload, dst, elem_size as usize);
            }
            store_len(l, len + 1);
            // SAFETY: `l` is a live list.
            unsafe {
                if (*l).elements_are_gc_ptrs != 0 {
                    crate::gc::write_barrier(l as *mut u8);
                }
            }
            return;
        }
        let new_cap = if cap == 0 { 4 } else { cap.saturating_mul(2) };
        if !grow_to(l, elem_size, elem_align, new_cap) {
            out_of_memory();
        }
    }
}

/// Make room for at least `additional` more elements without further
/// growth. No-op when the capacity already suffices or `l` is null.
#[no_mangle]
pub extern "C" fn raven_list_reserve(l: *mut List, additional: i64) {
    if l.is_null() || additional <= 0 {
        return;
    }
    // SAFETY: caller passes a pointer obtained from a constructor.
    let (len, cap, elem_size, elem_align) = unsafe {
        (
            (*l).header.len,
            (*l).header.cap,
            (*l).element_size,
            (*l).element_align,
        )
    };
    let need = (len as i64).saturating_add(additional);
    if need > u32::MAX as i64 {
        too_long();
    }
    let need = need as u32;
    if elem_size == 0 || need <= cap {
        return;
    }
    if !grow_to(l, elem_size, elem_align, need.max(cap.saturating_mul(2))) {
        out_of_memory();
    }
}

/// Append `count` more copies of the list's last element, growing the
/// buffer once. A one-byte element fills with `write_bytes` (a memset).
/// No-op when `l` is null, empty, or `count <= 0`.
#[no_mangle]
pub extern "C" fn raven_list_repeat_last(l: *mut List, count: i64) {
    if l.is_null() || count <= 0 {
        return;
    }
    // SAFETY: caller passes a pointer obtained from a constructor.
    let (len, elem_size) = unsafe { ((*l).header.len, (*l).element_size) };
    if len == 0 {
        return;
    }
    if count > (u32::MAX - len) as i64 {
        too_long();
    }
    let count = count as u32;
    if elem_size == 0 {
        // SAFETY: bumping a counter on a live header.
        unsafe { (*l).header.len = len + count };
        return;
    }
    raven_list_reserve(l, count as i64);
    // SAFETY: the reserve panics unless the buffer now has room for
    // `len + count` slots.
    unsafe {
        let size = elem_size as usize;
        let base = load_elements(l);
        let last = base.add((len as usize - 1) * size);
        let dst = base.add(len as usize * size);
        if size == 1 {
            ptr::write_bytes(dst, *last, count as usize);
        } else {
            for i in 0..count as usize {
                ptr::copy_nonoverlapping(last, dst.add(i * size), size);
            }
        }
        (*l).header.len = len + count;
        if (*l).elements_are_gc_ptrs != 0 {
            crate::gc::write_barrier(l as *mut u8);
        }
    }
}

/// Remove and return the last element of the list.
///
/// Copies `element_size` bytes from the slot at index `header.len - 1`
/// into `out`, then decrements `header.len`. The freed slot keeps its
/// bytes; the collector only traces the first `len` slots, so a removed
/// GC pointer is no longer reachable through the list once `len` drops.
///
/// Returns `1` on success and `0` when the list is empty (in which case
/// `out` is not written). Also returns `0` when `l` or `out` is null.
#[no_mangle]
pub extern "C" fn raven_list_pop(l: *mut List, out: *mut u8) -> u32 {
    if l.is_null() || out.is_null() {
        return 0;
    }
    // SAFETY: caller passes a pointer obtained from a constructor.
    let (len, elem_size) = unsafe { ((*l).header.len, (*l).element_size) };
    if len == 0 {
        return 0;
    }
    let new_len = len - 1;
    if elem_size == 0 {
        // Zero-sized elements never copy; just drop the count.
        // SAFETY: bumping a counter on a live header.
        unsafe { (*l).header.len = new_len };
        return 1;
    }
    // SAFETY: the slot at `new_len` holds `elem_size` initialised bytes.
    unsafe {
        let src = (*l).elements.add((new_len as usize) * (elem_size as usize));
        ptr::copy_nonoverlapping(src, out, elem_size as usize);
        (*l).header.len = new_len;
    }
    1
}

/// Read the element at `index` into `out` without removing it.
///
/// Copies `element_size` bytes from the slot at `index` into `out`.
/// Returns `1` on success and `0` when `index` is out of range
/// (`index >= header.len`), in which case `out` is not written. Also
/// returns `0` when `l` or `out` is null.
#[no_mangle]
pub extern "C" fn raven_list_get(l: *const List, index: u32, out: *mut u8) -> u32 {
    if l.is_null() || out.is_null() {
        return 0;
    }
    // SAFETY: caller passes a pointer obtained from a constructor.
    let (len, elem_size) = unsafe { ((*l).header.len, (*l).element_size) };
    if index >= len {
        return 0;
    }
    if elem_size == 0 {
        // Zero-sized elements have nothing to copy; the index is valid.
        return 1;
    }
    // SAFETY: `index < len`, so the slot holds `elem_size` initialised
    // bytes.
    unsafe {
        let src = (*l).elements.add((index as usize) * (elem_size as usize));
        ptr::copy_nonoverlapping(src, out, elem_size as usize);
    }
    1
}

/// Size of the in-memory `List` object.
pub(crate) const fn size_of_list() -> usize {
    std::mem::size_of::<List>()
}

/// Alignment of the in-memory `List` object.
pub(crate) const fn align_of_list() -> usize {
    let a = align_of::<List>();
    if a > OBJECT_ALIGN {
        a
    } else {
        OBJECT_ALIGN
    }
}

/// Free a `List`'s owned element buffer. The collector frees the object
/// body separately after this call.
///
/// # Safety
///
/// `l` must point to a live `List` produced by `raven_list_new`.
/// Bytes of the element buffer `l` owns.
pub(crate) unsafe fn buffer_bytes(l: *mut List) -> usize {
    // SAFETY: caller guarantees `l` is a live List.
    let (cap, elem_size, buffer) = unsafe { ((*l).header.cap, (*l).element_size, (*l).elements) };
    if buffer.is_null() {
        0
    } else {
        (cap as usize) * (elem_size as usize)
    }
}

pub(crate) unsafe fn free_buffers(l: *mut List) {
    // SAFETY: caller guarantees `l` is a live List.
    let cap = unsafe { (*l).header.cap };
    let elem_size = unsafe { (*l).element_size };
    let elem_align = unsafe { (*l).element_align };
    let buffer = unsafe { (*l).elements };
    if !buffer.is_null() && cap > 0 && elem_size > 0 {
        let bytes = (cap as usize) * (elem_size as usize);
        let align = if elem_align == 0 {
            1
        } else {
            elem_align as usize
        };
        raven_dealloc(buffer, bytes, align);
    }
}

fn alloc_elements(element_size: u32, element_align: u32, cap: u32) -> Option<*mut u8> {
    if cap == 0 || element_size == 0 {
        return Some(ptr::null_mut());
    }
    let bytes = (element_size as usize).checked_mul(cap as usize)?;
    let align = if element_align == 0 {
        1
    } else {
        element_align as usize
    };
    let p = raven_alloc(bytes, align);
    if p.is_null() {
        return None;
    }
    // SAFETY: the allocator just gave us `bytes` writable bytes.
    unsafe { ptr::write_bytes(p, 0, bytes) };
    Some(p)
}

/// Release an element buffer allocated by `alloc_elements`. Used to
/// unwind a partly-built list when the body allocation fails.
fn free_element_buffer(buffer: *mut u8, element_size: u32, element_align: u32, cap: u32) {
    if buffer.is_null() || cap == 0 || element_size == 0 {
        return;
    }
    let bytes = (element_size as usize) * (cap as usize);
    let align = if element_align == 0 {
        1
    } else {
        element_align as usize
    };
    raven_dealloc(buffer, bytes, align);
}

#[cold]
fn too_long() -> ! {
    crate::fatal("list too long (limit is 4294967295 elements)")
}

#[cold]
fn out_of_memory() -> ! {
    crate::fatal("out of memory growing a list")
}

fn len_cell<'a>(l: *mut List) -> &'a AtomicU32 {
    // SAFETY: `len` is a naturally aligned u32 inside a live List.
    unsafe { AtomicU32::from_ptr(ptr::addr_of_mut!((*l).header.len)) }
}

fn load_len(l: *mut List) -> u32 {
    len_cell(l).load(Ordering::Acquire)
}

fn store_len(l: *mut List, len: u32) {
    len_cell(l).store(len, Ordering::Release);
}

fn load_cap(l: *mut List) -> u32 {
    // SAFETY: `cap` is a naturally aligned u32 inside a live List.
    unsafe { AtomicU32::from_ptr(ptr::addr_of_mut!((*l).header.cap)) }.load(Ordering::Acquire)
}

fn load_elements(l: *mut List) -> *mut u8 {
    // SAFETY: `elements` is a naturally aligned pointer inside a live List.
    unsafe { AtomicPtr::from_ptr(ptr::addr_of_mut!((*l).elements)) }.load(Ordering::Acquire)
}

/// Serializes buffer growth on one list. Pushes never take it: goroutines
/// that share a list without a lock can lose updates, but two growers never
/// race on the buffer swap.
struct GrowLock(*mut List);

impl GrowLock {
    fn acquire(l: *mut List) -> GrowLock {
        // SAFETY: `_pad` is a naturally aligned u32 inside a live List.
        let word = unsafe { AtomicU32::from_ptr(ptr::addr_of_mut!((*l)._pad)) };
        let mut spins = 0u32;
        while word
            .compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            spins += 1;
            if spins < 64 {
                std::hint::spin_loop();
            } else {
                std::thread::yield_now();
            }
        }
        GrowLock(l)
    }
}

impl Drop for GrowLock {
    fn drop(&mut self) {
        // SAFETY: as in `acquire`.
        unsafe { AtomicU32::from_ptr(ptr::addr_of_mut!((*self.0)._pad)) }
            .store(0, Ordering::Release);
    }
}

/// Grow the buffer to at least `new_cap` slots. Another goroutine may still
/// hold the old buffer, so it goes to the collector instead of being freed
/// here. Fails when the allocation fails.
fn grow_to(l: *mut List, elem_size: u32, elem_align: u32, new_cap: u32) -> bool {
    let _guard = GrowLock::acquire(l);
    let (old_cap, old_buffer) = (load_cap(l), load_elements(l));
    if old_cap >= new_cap {
        return true;
    }
    let new_buffer = match alloc_elements(elem_size, elem_align, new_cap) {
        Some(p) => p,
        None => return false,
    };
    let bytes = (old_cap as usize) * (elem_size as usize);
    if !old_buffer.is_null() && bytes > 0 {
        // SAFETY: both buffers hold at least `old_cap` slots.
        unsafe { ptr::copy_nonoverlapping(old_buffer, new_buffer, bytes) };
    }
    // SAFETY: l is a live List. The buffer goes out before the capacity.
    unsafe {
        AtomicPtr::from_ptr(ptr::addr_of_mut!((*l).elements)).store(new_buffer, Ordering::Release);
        AtomicU32::from_ptr(ptr::addr_of_mut!((*l).header.cap)).store(new_cap, Ordering::Release);
    }
    if !old_buffer.is_null() && bytes > 0 {
        crate::gc::retire_buffer(old_buffer, bytes, align_or_one(elem_align));
    }
    true
}

fn align_or_one(elem_align: u32) -> usize {
    if elem_align == 0 {
        1
    } else {
        elem_align as usize
    }
}

#[cfg(test)]
fn grow_buffer(l: *mut List, elem_size: u32, elem_align: u32, old_cap: u32, new_cap: u32) -> bool {
    if new_cap <= old_cap {
        return false;
    }
    grow_to(l, elem_size, elem_align, new_cap)
}

// Compiled code reads these fields inline at fixed offsets.
const _: () = {
    assert!(std::mem::offset_of!(List, header) == 0);
    assert!(std::mem::offset_of!(List, elements) == 32);
    assert!(std::mem::offset_of!(crate::object::ObjectHeader, len) == 8);
    assert!(std::mem::offset_of!(crate::object::ObjectHeader, cap) == 12);
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{align_of, offset_of, size_of};

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn list_size_and_offsets_match_spec() {
        assert_eq!(size_of::<List>(), 40);
        assert_eq!(offset_of!(List, header), 0);
        assert_eq!(offset_of!(List, element_size), 16);
        assert_eq!(offset_of!(List, element_align), 20);
        assert_eq!(offset_of!(List, elements_are_gc_ptrs), 24);
        assert_eq!(offset_of!(List, elements), 32);
        assert!(align_of::<List>() >= 8);
    }

    #[test]
    fn new_zero_capacity_yields_empty_list() {
        let l = raven_list_new(8, 8, 0, 0);
        assert!(!l.is_null());
        // SAFETY: l came from the constructor.
        unsafe {
            assert_eq!((*l).header.tag, TAG_LIST);
            assert_eq!((*l).header.len, 0);
            assert_eq!((*l).header.cap, 0);
            assert_eq!((*l).element_size, 8);
            assert_eq!((*l).element_align, 8);
            assert_eq!((*l).elements_are_gc_ptrs, 0);
            assert_eq!((*l)._pad, 0);
            assert!((*l).elements.is_null());
        }
        unsafe { drop_list_for_test(l) };
    }

    #[test]
    fn new_records_gc_ptr_flag() {
        let l = raven_list_new(8, 8, 4, 1);
        assert!(!l.is_null());
        // SAFETY: l came from the constructor.
        unsafe {
            assert_eq!((*l).elements_are_gc_ptrs, 1);
        }
        unsafe { drop_list_for_test(l) };
    }

    #[test]
    fn new_with_capacity_zero_fills_buffer() {
        let l = raven_list_new(4, 4, 6, 0);
        assert!(!l.is_null());
        // SAFETY: l has a 24-byte buffer.
        unsafe {
            let bytes = 4 * 6;
            for i in 0..bytes {
                assert_eq!((*l).elements.add(i).read(), 0);
            }
        }
        unsafe { drop_list_for_test(l) };
    }

    #[test]
    fn push_appends_and_grows() {
        // Start with cap 0 so we exercise the grow path.
        let l = raven_list_new(8, 8, 0, 0);
        let values: [u64; 10] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
        for v in &values {
            // SAFETY: each push reads 8 bytes from a stack-local u64.
            raven_list_push(l, v as *const u64 as *const u8);
        }
        assert_eq!(raven_list_len(l), 10);
        // SAFETY: l has 10 valid u64 slots.
        unsafe {
            let slots = (*l).elements as *const u64;
            for (i, v) in values.iter().enumerate() {
                assert_eq!(*slots.add(i), *v);
            }
            assert!((*l).header.cap >= 10);
        }
        unsafe { drop_list_for_test(l) };
    }

    #[test]
    fn push_preserves_earlier_elements_across_grow() {
        let l = raven_list_new(8, 8, 2, 0);
        let first = 0xDEADBEEFu64;
        let second = 0xCAFEBABEu64;
        raven_list_push(l, &first as *const u64 as *const u8);
        raven_list_push(l, &second as *const u64 as *const u8);
        let third = 0x12345678u64;
        // This push forces a grow.
        raven_list_push(l, &third as *const u64 as *const u8);
        assert_eq!(raven_list_len(l), 3);
        // SAFETY: l has at least three valid u64 slots.
        unsafe {
            let slots = (*l).elements as *const u64;
            assert_eq!(*slots.add(0), first);
            assert_eq!(*slots.add(1), second);
            assert_eq!(*slots.add(2), third);
        }
        unsafe { drop_list_for_test(l) };
    }

    #[test]
    fn pop_returns_last_and_shrinks() {
        let l = raven_list_new(8, 8, 0, 0);
        for v in [10u64, 20, 30] {
            raven_list_push(l, &v as *const u64 as *const u8);
        }
        let mut out: u64 = 0;
        // Pop returns 30, then 20, then 10, shrinking each time.
        assert_eq!(raven_list_pop(l, &mut out as *mut u64 as *mut u8), 1);
        assert_eq!(out, 30);
        assert_eq!(raven_list_len(l), 2);
        assert_eq!(raven_list_pop(l, &mut out as *mut u64 as *mut u8), 1);
        assert_eq!(out, 20);
        assert_eq!(raven_list_pop(l, &mut out as *mut u64 as *mut u8), 1);
        assert_eq!(out, 10);
        assert_eq!(raven_list_len(l), 0);
        // A pop on the empty list reports failure and leaves `out` alone.
        out = 999;
        assert_eq!(raven_list_pop(l, &mut out as *mut u64 as *mut u8), 0);
        assert_eq!(out, 999);
        unsafe { drop_list_for_test(l) };
    }

    #[test]
    fn get_reads_in_range_only() {
        let l = raven_list_new(8, 8, 0, 0);
        for v in [7u64, 8, 9] {
            raven_list_push(l, &v as *const u64 as *const u8);
        }
        let mut out: u64 = 0;
        assert_eq!(raven_list_get(l, 0, &mut out as *mut u64 as *mut u8), 1);
        assert_eq!(out, 7);
        assert_eq!(raven_list_get(l, 2, &mut out as *mut u64 as *mut u8), 1);
        assert_eq!(out, 9);
        // Get does not remove: length is unchanged.
        assert_eq!(raven_list_len(l), 3);
        // Out-of-range index reports failure and leaves `out` alone.
        out = 555;
        assert_eq!(raven_list_get(l, 3, &mut out as *mut u64 as *mut u8), 0);
        assert_eq!(out, 555);
        unsafe { drop_list_for_test(l) };
    }

    #[test]
    fn null_accessors_are_safe() {
        assert_eq!(raven_list_len(std::ptr::null()), 0);
        assert!(raven_list_elements(std::ptr::null()).is_null());
        // Null inputs must not crash.
        raven_list_push(std::ptr::null_mut(), std::ptr::null());
        let mut out: u64 = 0;
        assert_eq!(
            raven_list_pop(std::ptr::null_mut(), &mut out as *mut u64 as *mut u8),
            0
        );
        assert_eq!(
            raven_list_get(std::ptr::null(), 0, &mut out as *mut u64 as *mut u8),
            0
        );
        // A null out pointer with a live list is also a no-op failure.
        let l = raven_list_new(8, 8, 0, 0);
        assert_eq!(raven_list_pop(l, std::ptr::null_mut()), 0);
        assert_eq!(raven_list_get(l, 0, std::ptr::null_mut()), 0);
        unsafe { drop_list_for_test(l) };
    }

    fn fake_list(len: u32, cap: u32, element_size: u32) -> List {
        List {
            header: ObjectHeader::new(TAG_LIST, len, cap),
            element_size,
            element_align: 1,
            elements_are_gc_ptrs: 0,
            _pad: 0,
            elements: std::ptr::null_mut(),
        }
    }

    #[test]
    fn grow_refuses_a_capacity_that_does_not_grow() {
        let mut l = fake_list(8, 8, 1);
        assert!(!grow_buffer(&mut l, 1, 1, 8, 8));
        assert!(!grow_buffer(&mut l, 1, 1, 8, 4));
        assert_eq!(l.header.cap, 8);
        assert!(l.elements.is_null());
    }

    crate::raven_panic_test!(push_at_max_length_panics, "list too long", {
        let mut l = fake_list(u32::MAX, u32::MAX, 1);
        raven_list_push(&mut l, &1u8);
    });

    crate::raven_panic_test!(push_of_zero_sized_at_max_length_panics, "list too long", {
        let mut l = fake_list(u32::MAX, 0, 0);
        raven_list_push(&mut l, &0u8);
    });

    #[test]
    fn repeat_last_fills_up_to_the_limit() {
        let mut l = fake_list(u32::MAX - 3, 0, 0);
        raven_list_repeat_last(&mut l, 3);
        assert_eq!(l.header.len, u32::MAX);
    }

    crate::raven_panic_test!(repeat_last_past_the_limit_panics, "list too long", {
        let mut l = fake_list(1, 1, 0);
        raven_list_repeat_last(&mut l, 5_000_000_000);
    });

    crate::raven_panic_test!(reserve_past_the_limit_panics, "list too long", {
        let mut l = fake_list(10, 10, 8);
        raven_list_reserve(&mut l, u32::MAX as i64);
    });

    /// Test-only deallocator: unregister the object from the collector
    /// and free its buffer and body.
    ///
    /// # Safety
    ///
    /// `l` must come from `raven_list_new` and not be freed yet.
    unsafe fn drop_list_for_test(l: *mut List) {
        // SAFETY: matches the construction layout.
        unsafe { crate::gc::free_for_test(l as *mut ObjectHeader) };
    }
}
