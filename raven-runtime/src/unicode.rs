//! Unicode text helpers behind `str` predicates, `strip`, and
//! `std.unicodedata`. The Raven side handles ASCII itself and calls these
//! only for text with other characters.

use crate::object::string::{raven_string_from_bytes, string_slice, String};
use unicode_normalization::{is_nfc, is_nfd, is_nfkc, is_nfkd, UnicodeNormalization};

fn utf8<'a>(s: *const String) -> Option<&'a str> {
    std::str::from_utf8(string_slice(s)).ok()
}

/// A copy of `s`, for text that is not valid UTF-8 and so is left as it is.
fn same(s: *const String) -> *mut String {
    let b = string_slice(s);
    raven_string_from_bytes(b.as_ptr(), b.len())
}

fn text(s: &str) -> *mut String {
    raven_string_from_bytes(s.as_ptr(), s.len())
}

/// Whether `s` is non-empty and every character is of `kind`: 0 alphabetic,
/// 1 numeric, 2 alphanumeric, 3 whitespace, 4 decimal digit (`to_digit` or a
/// numeric character with a decimal value), 5 upper case, 6 lower case.
#[no_mangle]
pub extern "C" fn raven_str_all_kind(s: *const String, kind: i64) -> bool {
    let Some(s) = utf8(s) else {
        return false;
    };
    if s.is_empty() {
        return false;
    }
    match kind {
        5 | 6 => {
            let mut cased = false;
            for c in s.chars() {
                if c.is_uppercase() {
                    if kind == 6 {
                        return false;
                    }
                    cased = true;
                } else if c.is_lowercase() {
                    if kind == 5 {
                        return false;
                    }
                    cased = true;
                }
            }
            cased
        }
        _ => s.chars().all(|c| match kind {
            0 => c.is_alphabetic(),
            1 | 4 => c.is_numeric(),
            2 => c.is_alphanumeric(),
            3 => c.is_whitespace(),
            _ => false,
        }),
    }
}

/// `s` without leading (`ends` 1), trailing (2), or both (3) Unicode
/// whitespace.
#[no_mangle]
pub extern "C" fn raven_str_trim_unicode(s: *const String, ends: i64) -> *mut String {
    let Some(valid) = utf8(s) else {
        return same(s);
    };
    let s = valid;
    let out = match ends {
        1 => s.trim_start(),
        2 => s.trim_end(),
        _ => s.trim(),
    };
    text(out)
}

/// `s` in normal form `form` ("NFC", "NFD", "NFKC" or "NFKD"); the caller
/// checks the form.
#[no_mangle]
pub extern "C" fn raven_unicode_normalize(form: *const String, s: *const String) -> *mut String {
    let Some(valid) = utf8(s) else {
        return same(s);
    };
    let s = valid;
    let out: std::string::String = match utf8(form).unwrap_or("NFC") {
        "NFD" => s.nfd().collect(),
        "NFKC" => s.nfkc().collect(),
        "NFKD" => s.nfkd().collect(),
        _ => s.nfc().collect(),
    };
    text(&out)
}

#[no_mangle]
pub extern "C" fn raven_unicode_is_normalized(form: *const String, s: *const String) -> bool {
    let Some(s) = utf8(s) else {
        return false;
    };
    match utf8(form).unwrap_or("NFC") {
        "NFD" => is_nfd(s),
        "NFKC" => is_nfkc(s),
        "NFKD" => is_nfkd(s),
        _ => is_nfc(s),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predicates_and_normalization() {
        assert!(raven_str_all_kind(text("é"), 0));
        assert!(raven_str_all_kind(text("١٢٣"), 4));
        assert!(!raven_str_all_kind(text("a1"), 0));
        assert_eq!(
            string_slice(raven_str_trim_unicode(text("x\u{a0}"), 3)),
            b"x"
        );
        let nfd = raven_unicode_normalize(text("NFD"), text("é"));
        assert_eq!(string_slice(nfd), "e\u{301}".as_bytes());
        let bin = raven_string_from_bytes([0xff, 0x41].as_ptr(), 2);
        assert_eq!(string_slice(raven_str_trim_unicode(bin, 3)), &[0xff, 0x41]);
        assert!(!raven_str_all_kind(bin, 0));
    }
}
