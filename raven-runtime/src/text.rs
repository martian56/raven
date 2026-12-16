//! Bulk string operations behind `std.string`: substring search, split,
//! replace, join, and n-ary concatenation. Each builds its result with one
//! allocation instead of the piece-at-a-time loops the Raven source used.

use crate::gc::{raven_gc_pop_roots, raven_gc_push_root};
use crate::object::list::{raven_list_new, raven_list_push, List};
use crate::object::string::{
    raven_string_len, raven_string_new, string_is_ascii, string_slice, String, ASCII,
    MAX_STRING_LEN,
};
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
                    header: ObjectHeader::new(TAG_STRING, 1, 1 | ASCII),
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

#[no_mangle]
pub extern "C" fn raven_str_is_utf8(s: *const String) -> bool {
    std::str::from_utf8(string_slice(s)).is_ok()
}

/// The character starting at byte offset `at` of `s`, as a one-character
/// string (an ASCII character is a shared static string). A `for` loop over
/// a string calls this and steps by the result's byte length. Out of range
/// gives the empty string.
#[no_mangle]
pub extern "C" fn raven_str_char_at(s: *const String, at: i64) -> *mut String {
    let bytes = string_slice(s);
    if at < 0 || at as usize >= bytes.len() {
        return string_from_parts(&[]);
    }
    let a = at as usize;
    if bytes[a] < 0x80 {
        return ascii_char(bytes[a]);
    }
    let w = utf8_width(bytes[a]).min(bytes.len() - a);
    string_from_parts(&[&bytes[a..a + w]])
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

/// Character (code point) count of `bytes`.
fn count_chars(bytes: &[u8]) -> usize {
    bytes.iter().filter(|&&b| (b as i8) >= -0x40).count()
}

/// Byte offset of character `i` (0..=char count) in non-ASCII `bytes`, or
/// `bytes.len()` when `i` is past the end.
fn char_offset(bytes: &[u8], i: usize) -> usize {
    let mut seen = 0;
    for (pos, &b) in bytes.iter().enumerate() {
        if (b as i8) >= -0x40 {
            if seen == i {
                return pos;
            }
            seen += 1;
        }
    }
    bytes.len()
}

/// `len(s)`: the number of characters.
#[no_mangle]
pub extern "C" fn raven_str_char_len(s: *const String) -> i64 {
    if string_is_ascii(s) {
        return raven_string_len(s) as i64;
    }
    count_chars(string_slice(s)) as i64
}

/// The byte range of characters `start..end` (already clamped to
/// `0..=char_len`).
fn char_range(s: *const String, start: usize, end: usize) -> (usize, usize) {
    if string_is_ascii(s) {
        return (start, end);
    }
    let bytes = string_slice(s);
    let a = char_offset(bytes, start);
    let b = a + char_offset(&bytes[a..], end - start);
    (a, b)
}

fn substring_bytes(s: *const String, a: usize, b: usize) -> *mut String {
    let bytes = string_slice(s);
    if b == a + 1 && bytes[a] < 0x80 {
        return ascii_char(bytes[a]);
    }
    string_from_parts(&[&bytes[a..b]])
}

/// `s[i]`: the character at index `i`, counting from the end when `i` is
/// negative. Panics when `i` is out of range.
#[no_mangle]
pub extern "C" fn raven_str_char_index(s: *const String, i: i64) -> *mut String {
    let n = raven_str_char_len(s);
    let k = if i < 0 { i + n } else { i };
    if k < 0 || k >= n {
        crate::fatal(&format!("string index {i} out of range for length {n}"));
    }
    let (a, b) = char_range(s, k as usize, k as usize + 1);
    substring_bytes(s, a, b)
}

/// Characters `start..end`, Python slice style: a negative bound counts
/// from the end and both are clamped to the string.
#[no_mangle]
pub extern "C" fn raven_str_char_slice(s: *const String, start: i64, end: i64) -> *mut String {
    let n = raven_str_char_len(s);
    let fix = |x: i64| if x < 0 { (x + n).max(0) } else { x.min(n) };
    let (lo, hi) = (fix(start), fix(end));
    if lo >= hi {
        return raven_string_new(0);
    }
    let (a, b) = char_range(s, lo as usize, hi as usize);
    substring_bytes(s, a, b)
}

/// Character index of byte offset `byte` (a character boundary), or -1 for
/// a negative offset.
#[no_mangle]
pub extern "C" fn raven_str_byte_to_char(s: *const String, byte: i64) -> i64 {
    if byte < 0 || string_is_ascii(s) {
        return byte;
    }
    let bytes = string_slice(s);
    count_chars(&bytes[..(byte as usize).min(bytes.len())]) as i64
}

/// Byte offset of character index `i`, or -1 when `i` is negative or past
/// the end. The end itself (`i == len(s)`) maps to the byte length.
#[no_mangle]
pub extern "C" fn raven_str_char_to_byte(s: *const String, i: i64) -> i64 {
    if i < 0 || i > raven_str_char_len(s) {
        return -1;
    }
    if string_is_ascii(s) {
        return i;
    }
    char_offset(string_slice(s), i as usize) as i64
}

/// The characters of `s` in reverse order.
#[no_mangle]
pub extern "C" fn raven_str_reverse(s: *const String) -> *mut String {
    let bytes = string_slice(s);
    let mut out = Vec::with_capacity(bytes.len());
    if string_is_ascii(s) {
        out.extend(bytes.iter().rev());
    } else {
        let mut end = bytes.len();
        while end > 0 {
            let mut start = end - 1;
            while start > 0 && (bytes[start] as i8) < -0x40 {
                start -= 1;
            }
            out.extend_from_slice(&bytes[start..end]);
            end = start;
        }
    }
    string_from_parts(&[&out])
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
    fn character_indexing() {
        for text in ["hello", "héllo wörld"] {
            let s = rs(text);
            let chars: Vec<char> = text.chars().collect();
            let n = chars.len() as i64;
            assert_eq!(raven_str_char_len(s), n);
            assert_eq!(read(raven_str_char_index(s, 1)), chars[1].to_string());
            assert_eq!(
                read(raven_str_char_index(s, -1)),
                chars[chars.len() - 1].to_string()
            );
            let mid: std::string::String = chars[1..4].iter().collect();
            assert_eq!(read(raven_str_char_slice(s, 1, 4)), mid);
            let tail: std::string::String = chars[chars.len() - 2..].iter().collect();
            assert_eq!(read(raven_str_char_slice(s, -2, 99)), tail);
            assert_eq!(read(raven_str_char_slice(s, 3, 1)), "");
            let rev: std::string::String = chars.iter().rev().collect();
            assert_eq!(read(raven_str_reverse(s)), rev);
            assert_eq!(raven_str_char_to_byte(s, n), text.len() as i64);
            assert_eq!(raven_str_char_to_byte(s, n + 1), -1);
            assert_eq!(raven_str_byte_to_char(s, text.len() as i64), n);
        }
        let s = rs("aé€😀b");
        assert_eq!(raven_str_char_to_byte(s, 4), 10);
        assert_eq!(raven_str_byte_to_char(s, 10), 4);
        assert!(string_is_ascii(rs("plain")));
        assert!(!string_is_ascii(s));
    }

    crate::raven_panic_test!(
        char_index_out_of_range_panics,
        "string index 5 out of range",
        {
            raven_str_char_index(rs("héllo"), 5);
        }
    );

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
