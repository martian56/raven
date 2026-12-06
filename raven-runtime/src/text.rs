//! Bulk string operations behind `std.string`: substring search, split,
//! replace, join, and n-ary concatenation. Each builds its result with one
//! allocation instead of the piece-at-a-time loops the Raven source used.

use crate::gc::{raven_gc_pop_roots, raven_gc_push_root};
use crate::object::list::{raven_list_new, raven_list_push, List};
use crate::object::string::{raven_string_new, string_slice, String, MAX_STRING_LEN};
use crate::object::{ObjectHeader, TAG_STRING};
use memchr::memmem;
use std::ptr;
use std::sync::OnceLock;

/// A fresh string holding the concatenation of `parts`.
fn string_from_parts(parts: &[&[u8]]) -> *mut String {
    let total: usize = parts.iter().map(|p| p.len()).sum();
    if total > MAX_STRING_LEN {
        crate::fatal("string too long (limit is 1 GiB)");
    }
    let out = raven_string_new(total as u32);
    if out.is_null() || total == 0 {
        return out;
    }
    // SAFETY: `out` has `total` bytes of capacity, and the parts are slices of
    // live strings the caller keeps rooted (a non-moving collector leaves
    // their bytes in place across the allocation above).
    unsafe {
        let mut dst = (*out).bytes;
        for p in parts {
            ptr::copy_nonoverlapping(p.as_ptr(), dst, p.len());
            dst = dst.add(p.len());
        }
        (*out).header.len = total as u32;
    }
    out
}

/// The one-character string for an ASCII byte. These live outside the GC
/// heap, like compiled string literals, so handing one out allocates nothing.
pub(crate) fn ascii_char(b: u8) -> *mut String {
    static TABLE: OnceLock<Vec<usize>> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let bytes: &'static [u8] = Box::leak((0..128u8).collect::<Vec<u8>>().into_boxed_slice());
        (0..128)
            .map(|i| {
                let s = Box::new(String {
                    header: ObjectHeader::new(TAG_STRING, 1, 1),
                    bytes: bytes[i..].as_ptr() as *mut u8,
                });
                Box::leak(s) as *mut String as usize
            })
            .collect()
    });
    table[(b & 0x7f) as usize] as *mut String
}

fn list_strings<'a>(list: *const List) -> Vec<&'a [u8]> {
    if list.is_null() {
        return Vec::new();
    }
    // SAFETY: a `list[str]` holds `len` eight-byte slots, each a String pointer.
    unsafe {
        let n = (*list).header.len as usize;
        let slots = (*list).elements as *const *const String;
        (0..n).map(|i| string_slice(*slots.add(i))).collect()
    }
}

/// `sep.join(parts)`: sums the lengths, allocates once, and copies each part.
#[no_mangle]
pub extern "C" fn raven_str_join(list: *const List, sep: *const String) -> *mut String {
    let items = list_strings(list);
    let sep = string_slice(sep);
    let mut pieces: Vec<&[u8]> = Vec::with_capacity(items.len() * 2);
    for (i, item) in items.iter().enumerate() {
        if i > 0 && !sep.is_empty() {
            pieces.push(sep);
        }
        pieces.push(item);
    }
    string_from_parts(&pieces)
}

macro_rules! concat_n {
    ($name:ident, $($arg:ident),+) => {
        /// Concatenate the arguments with a single allocation. String
        /// interpolation with several pieces lowers to one of these.
        #[no_mangle]
        pub extern "C" fn $name($($arg: *const String),+) -> *mut String {
            string_from_parts(&[$(string_slice($arg)),+])
        }
    };
}

concat_n!(raven_string_concat3, a, b, c);
concat_n!(raven_string_concat4, a, b, c, d);
concat_n!(raven_string_concat5, a, b, c, d, e);
concat_n!(raven_string_concat6, a, b, c, d, e, f);
concat_n!(raven_string_concat7, a, b, c, d, e, f, g);
concat_n!(raven_string_concat8, a, b, c, d, e, f, g, h);

/// Byte index of the first `needle` in `hay` at or after `start`, or -1. An
/// empty needle matches at `start` (clamped to the string).
#[no_mangle]
pub extern "C" fn raven_str_find(hay: *const String, needle: *const String, start: i64) -> i64 {
    let h = string_slice(hay);
    let start = start.clamp(0, h.len() as i64) as usize;
    match memmem::find(&h[start..], string_slice(needle)) {
        Some(i) => (start + i) as i64,
        None => -1,
    }
}

/// Byte index of the last `needle` in `hay`, or -1. An empty needle matches at
/// the end.
#[no_mangle]
pub extern "C" fn raven_str_rfind(hay: *const String, needle: *const String) -> i64 {
    memmem::rfind(string_slice(hay), string_slice(needle)).map_or(-1, |i| i as i64)
}

/// The number of non-overlapping `needle`s in `hay`; 0 for an empty needle.
#[no_mangle]
pub extern "C" fn raven_str_count(hay: *const String, needle: *const String) -> i64 {
    let n = string_slice(needle);
    if n.is_empty() {
        return 0;
    }
    memmem::find_iter(string_slice(hay), n).count() as i64
}

/// `hay` with every non-overlapping `from` replaced by `to`, left to right.
/// Returns `hay` itself when nothing matches or `from` is empty.
#[no_mangle]
pub extern "C" fn raven_str_replace(
    hay: *const String,
    from: *const String,
    to: *const String,
) -> *mut String {
    let h = string_slice(hay);
    let f = string_slice(from);
    if f.is_empty() {
        return hay as *mut String;
    }
    let t = string_slice(to);
    let mut pieces: Vec<&[u8]> = Vec::new();
    let mut last = 0;
    for i in memmem::find_iter(h, f) {
        pieces.push(&h[last..i]);
        pieces.push(t);
        last = i + f.len();
    }
    if pieces.is_empty() {
        return hay as *mut String;
    }
    pieces.push(&h[last..]);
    string_from_parts(&pieces)
}

/// Build a `list[str]` of `ranges` of `src`. The list is rooted while the
/// pieces are allocated.
fn list_of_ranges(src: &[u8], ranges: &[(usize, usize)]) -> *mut List {
    let list = raven_list_new(8, 8, ranges.len() as u32, 1);
    if list.is_null() {
        return list;
    }
    let mut slot = list as *mut u8;
    raven_gc_push_root(&mut slot as *mut *mut u8);
    for &(a, b) in ranges {
        let s = if b == a + 1 && src[a] < 0x80 {
            ascii_char(src[a])
        } else {
            string_from_parts(&[&src[a..b]])
        } as u64;
        raven_list_push(list, &s as *const u64 as *const u8);
    }
    raven_gc_pop_roots(1);
    list
}

/// Split `hay` on every non-overlapping `sep`. An empty `sep` gives a
/// one-element list holding `hay`.
#[no_mangle]
pub extern "C" fn raven_str_split(hay: *const String, sep: *const String) -> *mut List {
    let h = string_slice(hay);
    let s = string_slice(sep);
    let mut ranges = Vec::new();
    if s.is_empty() {
        ranges.push((0, h.len()));
    } else {
        let mut last = 0;
        for i in memmem::find_iter(h, s) {
            ranges.push((last, i));
            last = i + s.len();
        }
        ranges.push((last, h.len()));
    }
    list_of_ranges(h, &ranges)
}

/// True when `needle` occurs in `hay` at byte offset `at`.
#[no_mangle]
pub extern "C" fn raven_str_matches_at(hay: *const String, needle: *const String, at: i64) -> bool {
    let h = string_slice(hay);
    if at < 0 || at as usize > h.len() {
        return false;
    }
    h[at as usize..].starts_with(string_slice(needle))
}

#[no_mangle]
pub extern "C" fn raven_str_is_ascii(s: *const String) -> bool {
    string_slice(s).is_ascii()
}

/// The characters of `s` as one-character strings. An ASCII character is a
/// shared static string, so only the other characters allocate.
#[no_mangle]
pub extern "C" fn raven_str_chars(s: *const String) -> *mut List {
    let bytes = string_slice(s);
    let mut ranges = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let w = utf8_width(bytes[i]).min(bytes.len() - i);
        ranges.push((i, i + w));
        i += w;
    }
    list_of_ranges(bytes, &ranges)
}

/// Byte width of the UTF-8 sequence a lead byte starts; a stray
/// continuation byte counts as one.
pub(crate) fn utf8_width(b: u8) -> usize {
    match b {
        0xF0.. => 4,
        0xE0.. => 3,
        0xC0.. => 2,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::string::{raven_string_from_bytes, raven_string_len};

    fn rs(s: &str) -> *mut String {
        raven_string_from_bytes(s.as_ptr(), s.len())
    }

    fn read(s: *const String) -> std::string::String {
        std::string::String::from_utf8(string_slice(s).to_vec()).unwrap()
    }

    #[test]
    fn search_finds_and_counts() {
        let h = rs("a,bb,,ccc,");
        assert_eq!(raven_str_find(h, rs(","), 0), 1);
        assert_eq!(raven_str_find(h, rs(","), 2), 4);
        assert_eq!(raven_str_find(h, rs("zz"), 0), -1);
        assert_eq!(raven_str_find(h, rs(""), 3), 3);
        assert_eq!(raven_str_rfind(h, rs(",")), 9);
        assert_eq!(raven_str_rfind(h, rs("")), 10);
        assert_eq!(raven_str_count(h, rs(",")), 4);
        assert_eq!(raven_str_count(rs("aaaa"), rs("aa")), 2);
        assert_eq!(raven_str_count(h, rs("")), 0);
    }

    #[test]
    fn replace_and_concat() {
        let h = rs("user1 user2");
        assert_eq!(read(raven_str_replace(h, rs("user"), rs("u"))), "u1 u2");
        assert_eq!(raven_str_replace(h, rs("zz"), rs("u")), h);
        assert_eq!(read(raven_string_concat3(rs("a"), rs(""), rs("bc"))), "abc");
        let long = "x".repeat(300);
        let joined = raven_string_concat4(rs(&long), rs("-"), rs(&long), rs("!"));
        assert_eq!(raven_string_len(joined), 602);
    }
}
