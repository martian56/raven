//! JSON scanning and writing for `std.json`.
//!
//! `raven_json_scan` parses a document into a flat token tape that the Raven
//! side walks to build `JsonValue`s; `raven_sb_*` is a byte buffer that
//! `stringify` writes into, so a document is built with one final copy.
//! Both are handed to Raven as an `int` holding a boxed pointer and must be
//! released with their `free`/`finish` call.

use crate::object::string::{float_repr, raven_string_from_bytes, string_slice, String};

const MAX_DEPTH: usize = 256;

pub const TOK_NULL: i64 = 0;
pub const TOK_TRUE: i64 = 1;
pub const TOK_FALSE: i64 = 2;
pub const TOK_INT: i64 = 3;
pub const TOK_FLOAT: i64 = 4;
pub const TOK_STR: i64 = 5;
pub const TOK_ARRAY: i64 = 6;
pub const TOK_OBJECT: i64 = 7;

/// One value on the tape. A string's bytes are `text[a..a + b]`; an array or
/// object stores its member count in `a` (an object's members are key and
/// value token pairs); a number keeps its bits in `n`.
#[derive(Clone, Copy)]
struct Tok {
    kind: u8,
    a: u32,
    b: u32,
    n: u64,
}

pub struct Tape {
    toks: Vec<Tok>,
    text: Vec<u8>,
    error: std::string::String,
    /// Object keys already handed out, so a key repeated across thousands
    /// of objects is one string. Each one is reachable from the value being
    /// built, which holds every key it was given.
    keys: std::collections::HashMap<Vec<u8>, usize>,
}

struct Parser<'a> {
    src: &'a [u8],
    pos: usize,
    depth: usize,
    tape: Tape,
}

type PResult<T> = Result<T, std::string::String>;

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b' ' | b'\t' | b'\n' | b'\r') = self.peek() {
            self.pos += 1;
        }
    }

    fn push(&mut self, kind: i64, a: u32, b: u32, n: u64) -> usize {
        self.tape.toks.push(Tok {
            kind: kind as u8,
            a,
            b,
            n,
        });
        self.tape.toks.len() - 1
    }

    fn value(&mut self) -> PResult<()> {
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.container(b'}'),
            Some(b'[') => self.container(b']'),
            Some(b'"') => {
                self.pos += 1;
                self.string()
            }
            Some(b't') => self.keyword(b"true", TOK_TRUE),
            Some(b'f') => self.keyword(b"false", TOK_FALSE),
            Some(b'n') => self.keyword(b"null", TOK_NULL),
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => Err(format!("unexpected byte at offset {}", self.pos)),
        }
    }

    fn keyword(&mut self, word: &[u8], kind: i64) -> PResult<()> {
        if !self.src[self.pos..].starts_with(word) {
            return Err("invalid token".into());
        }
        self.pos += word.len();
        self.push(kind, 0, 0, 0);
        Ok(())
    }

    fn container(&mut self, close: u8) -> PResult<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err("maximum nesting depth exceeded".into());
        }
        let object = close == b'}';
        let at = self.push(if object { TOK_OBJECT } else { TOK_ARRAY }, 0, 0, 0);
        self.pos += 1;
        self.skip_ws();
        let mut count: u32 = 0;
        if self.peek() == Some(close) {
            self.pos += 1;
        } else {
            loop {
                if object {
                    self.skip_ws();
                    if self.peek() != Some(b'"') {
                        return Err("expected string key in object".into());
                    }
                    self.pos += 1;
                    self.string()?;
                    self.skip_ws();
                    if self.peek() != Some(b':') {
                        return Err("expected : in object".into());
                    }
                    self.pos += 1;
                }
                self.value()?;
                count += 1;
                self.skip_ws();
                match self.peek() {
                    Some(b',') => self.pos += 1,
                    Some(b) if b == close => {
                        self.pos += 1;
                        break;
                    }
                    _ if object => return Err("expected , or } in object".into()),
                    _ => return Err("expected , or ] in array".into()),
                }
            }
        }
        self.tape.toks[at].a = count;
        self.depth -= 1;
        Ok(())
    }

    fn hex4(&mut self) -> Option<u32> {
        let digits = self.src.get(self.pos..self.pos + 4)?;
        let mut v = 0;
        for &d in digits {
            v = v << 4 | (d as char).to_digit(16)?;
        }
        self.pos += 4;
        Some(v)
    }

    /// A string body after its opening quote, appended to the tape's text.
    fn string(&mut self) -> PResult<()> {
        let start = self.tape.text.len();
        loop {
            // Copy the run up to the next quote, backslash, or control byte.
            let rest = &self.src[self.pos..];
            let run = rest
                .iter()
                .position(|&b| b == b'"' || b == b'\\' || b < 0x20)
                .unwrap_or(rest.len());
            let chunk = &rest[..run];
            if !chunk.is_ascii() && std::str::from_utf8(chunk).is_err() {
                return Err("invalid UTF-8 in string".into());
            }
            self.tape.text.extend_from_slice(chunk);
            self.pos += run;
            let Some(b) = self.peek() else {
                return Err("unterminated string".into());
            };
            self.pos += 1;
            match b {
                b'"' => break,
                b'\\' => self.escape()?,
                _ => return Err("unescaped control character in string".into()),
            }
        }
        let len = self.tape.text.len() - start;
        self.push(TOK_STR, start as u32, len as u32, 0);
        Ok(())
    }

    fn escape(&mut self) -> PResult<()> {
        let e = self.peek();
        self.pos += 1;
        let byte = match e {
            Some(b'"') => b'"',
            Some(b'\\') => b'\\',
            Some(b'/') => b'/',
            Some(b'b') => 8,
            Some(b'f') => 12,
            Some(b'n') => b'\n',
            Some(b'r') => b'\r',
            Some(b't') => b'\t',
            Some(b'u') => {
                let cp = self.hex4().ok_or("bad unicode escape")?;
                let cp = match cp {
                    0xD800..=0xDBFF => {
                        if self.peek() != Some(b'\\') {
                            return Err("unpaired high surrogate in \\u escape".into());
                        }
                        self.pos += 1;
                        if self.peek() != Some(b'u') {
                            return Err("unpaired high surrogate in \\u escape".into());
                        }
                        self.pos += 1;
                        match self.hex4() {
                            Some(low @ 0xDC00..=0xDFFF) => {
                                0x10000 + ((cp - 0xD800) << 10) + (low - 0xDC00)
                            }
                            _ => return Err("invalid low surrogate in \\u escape".into()),
                        }
                    }
                    0xDC00..=0xDFFF => return Err("lone low surrogate in \\u escape".into()),
                    _ => cp,
                };
                let ch = char::from_u32(cp).unwrap_or('\u{FFFD}');
                let mut buf = [0u8; 4];
                self.tape
                    .text
                    .extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                return Ok(());
            }
            _ => return Err("bad escape".into()),
        };
        self.tape.text.push(byte);
        Ok(())
    }

    fn digits(&mut self) -> usize {
        let start = self.pos;
        while let Some(b'0'..=b'9') = self.peek() {
            self.pos += 1;
        }
        self.pos - start
    }

    fn number(&mut self) -> PResult<()> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        let lead = self.peek();
        let int_digits = self.digits();
        if int_digits == 0 {
            return Err("invalid number".into());
        }
        if lead == Some(b'0') && int_digits > 1 {
            return Err("number has a leading zero".into());
        }
        let mut integral = true;
        if self.peek() == Some(b'.') {
            self.pos += 1;
            integral = false;
            if self.digits() == 0 {
                return Err("invalid fraction".into());
            }
        }
        if let Some(b'e' | b'E') = self.peek() {
            self.pos += 1;
            integral = false;
            if let Some(b'+' | b'-') = self.peek() {
                self.pos += 1;
            }
            if self.digits() == 0 {
                return Err("invalid exponent".into());
            }
        }
        // SAFETY: the bytes just checked are ASCII digits, signs, `.`, `e`.
        let text = unsafe { std::str::from_utf8_unchecked(&self.src[start..self.pos]) };
        if integral {
            let n: i64 = text
                .parse()
                .map_err(|_| format!("integer {text} does not fit in an int"))?;
            self.push(TOK_INT, 0, 0, n as u64);
        } else {
            let x: f64 = text.parse().map_err(|_| "invalid number".to_string())?;
            self.push(TOK_FLOAT, 0, 0, x.to_bits());
        }
        Ok(())
    }
}

/// Parse `text` into a tape. Check `raven_json_error` before reading it.
#[no_mangle]
pub extern "C" fn raven_json_scan(text: *const String) -> i64 {
    let src = string_slice(text);
    let mut p = Parser {
        src,
        pos: 0,
        depth: 0,
        tape: Tape {
            toks: Vec::with_capacity(src.len() / 8 + 1),
            text: Vec::with_capacity(src.len() / 2),
            error: std::string::String::new(),
            keys: std::collections::HashMap::new(),
        },
    };
    let result = p.value().and_then(|()| {
        p.skip_ws();
        if p.pos < src.len() {
            Err(format!("trailing content at offset {}", p.pos))
        } else {
            Ok(())
        }
    });
    if let Err(e) = result {
        p.tape.error = e;
    }
    Box::into_raw(Box::new(p.tape)) as i64
}

fn tape<'a>(t: i64) -> &'a Tape {
    // SAFETY: `t` came from `raven_json_scan` and has not been freed.
    unsafe { &*(t as *const Tape) }
}

fn tok(t: i64, i: i64) -> Tok {
    tape(t).toks[i as usize]
}

/// The parse error, empty when the document was valid.
#[no_mangle]
pub extern "C" fn raven_json_error(t: i64) -> *mut String {
    let e = &tape(t).error;
    raven_string_from_bytes(e.as_ptr(), e.len())
}

#[no_mangle]
pub extern "C" fn raven_json_free(t: i64) {
    // SAFETY: `t` came from `raven_json_scan`; this is its only release.
    drop(unsafe { Box::from_raw(t as *mut Tape) });
}

#[no_mangle]
pub extern "C" fn raven_json_kind(t: i64, i: i64) -> i64 {
    tok(t, i).kind as i64
}

/// Member count of an array or object token.
#[no_mangle]
pub extern "C" fn raven_json_count(t: i64, i: i64) -> i64 {
    tok(t, i).a as i64
}

#[no_mangle]
pub extern "C" fn raven_json_int(t: i64, i: i64) -> i64 {
    tok(t, i).n as i64
}

#[no_mangle]
pub extern "C" fn raven_json_float(t: i64, i: i64) -> f64 {
    f64::from_bits(tok(t, i).n)
}

#[no_mangle]
pub extern "C" fn raven_json_str(t: i64, i: i64) -> *mut String {
    let k = tok(t, i);
    let bytes = &tape(t).text[k.a as usize..(k.a + k.b) as usize];
    raven_string_from_bytes(bytes.as_ptr(), bytes.len())
}

/// An object key token as a string, shared with earlier equal short keys.
#[no_mangle]
pub extern "C" fn raven_json_key(t: i64, i: i64) -> *mut String {
    let k = tok(t, i);
    // SAFETY: `t` came from `raven_json_scan` and has not been freed.
    let tape = unsafe { &mut *(t as *mut Tape) };
    let bytes = &tape.text[k.a as usize..(k.a + k.b) as usize];
    if bytes.len() > 32 {
        return raven_string_from_bytes(bytes.as_ptr(), bytes.len());
    }
    if let Some(&s) = tape.keys.get(bytes) {
        return s as *mut String;
    }
    let s = raven_string_from_bytes(bytes.as_ptr(), bytes.len());
    if tape.keys.len() < 1024 {
        tape.keys.insert(bytes.to_vec(), s as usize);
    }
    s
}

/// Append `s` as a quoted JSON string. Quote, backslash and control bytes are
/// escaped, valid UTF-8 passes through, and each byte of an invalid sequence
/// becomes `\uFFFD`, so the output is always valid JSON.
pub(crate) fn push_json_quoted(out: &mut Vec<u8>, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push(b'"');
    let plain = |b: u8| b >= 0x20 && b != b'"' && b != b'\\';
    if bytes.iter().all(|&b| plain(b) && b < 0x80) {
        out.extend_from_slice(bytes);
    } else {
        for chunk in bytes.utf8_chunks() {
            let valid = chunk.valid().as_bytes();
            let mut last = 0;
            for (i, &b) in valid.iter().enumerate() {
                if plain(b) {
                    continue;
                }
                out.extend_from_slice(&valid[last..i]);
                last = i + 1;
                match b {
                    b'"' => out.extend_from_slice(b"\\\""),
                    b'\\' => out.extend_from_slice(b"\\\\"),
                    8 => out.extend_from_slice(b"\\b"),
                    12 => out.extend_from_slice(b"\\f"),
                    b'\n' => out.extend_from_slice(b"\\n"),
                    b'\r' => out.extend_from_slice(b"\\r"),
                    b'\t' => out.extend_from_slice(b"\\t"),
                    _ => {
                        out.extend_from_slice(b"\\u00");
                        out.push(HEX[(b >> 4) as usize]);
                        out.push(HEX[(b & 15) as usize]);
                    }
                }
            }
            out.extend_from_slice(&valid[last..]);
            for _ in chunk.invalid() {
                out.extend_from_slice(b"\\uFFFD");
            }
        }
    }
    out.push(b'"');
}

/// The JSON text of a float: an integral value that fits an int prints as
/// plain digits (`3`), anything else in its shortest round-trip form, and a
/// non-finite value as `null`.
pub(crate) fn push_json_number(out: &mut Vec<u8>, value: f64) {
    if !value.is_finite() {
        out.extend_from_slice(b"null");
    } else if value.fract() == 0.0 && value.abs() < 9.2e18 {
        if value == 0.0 && value.is_sign_negative() {
            out.extend_from_slice(b"-0");
        } else {
            push_int(out, value as i64);
        }
    } else {
        out.extend_from_slice(float_repr(value).as_bytes());
    }
}

fn push_int(out: &mut Vec<u8>, value: i64) {
    let mut buf = [0u8; 20];
    out.extend_from_slice(format_int(value, &mut buf));
}

fn format_int(value: i64, buf: &mut [u8; 20]) -> &[u8] {
    let mut m = value.unsigned_abs();
    let mut pos = buf.len();
    loop {
        pos -= 1;
        buf[pos] = b'0' + (m % 10) as u8;
        m /= 10;
        if m == 0 {
            break;
        }
    }
    if value < 0 {
        pos -= 1;
        buf[pos] = b'-';
    }
    &buf[pos..]
}

fn sb<'a>(h: i64) -> &'a mut Vec<u8> {
    // SAFETY: `h` came from `raven_sb_new` and has not been finished.
    unsafe { &mut *(h as *mut Vec<u8>) }
}

/// A new, empty byte buffer for building a string.
#[no_mangle]
pub extern "C" fn raven_sb_new() -> i64 {
    Box::into_raw(Box::new(Vec::<u8>::with_capacity(256))) as i64
}

#[no_mangle]
pub extern "C" fn raven_sb_push(h: i64, s: *const String) {
    sb(h).extend_from_slice(string_slice(s));
}

#[no_mangle]
pub extern "C" fn raven_sb_push_int(h: i64, value: i64) {
    push_int(sb(h), value);
}

#[no_mangle]
pub extern "C" fn raven_sb_push_json_quoted(h: i64, s: *const String) {
    push_json_quoted(sb(h), string_slice(s));
}

#[no_mangle]
pub extern "C" fn raven_sb_push_json_number(h: i64, value: f64) {
    push_json_number(sb(h), value);
}

/// `n` spaces.
#[no_mangle]
pub extern "C" fn raven_sb_push_spaces(h: i64, n: i64) {
    let out = sb(h);
    out.resize(out.len() + n.max(0) as usize, b' ');
}

/// The built string; releases the buffer.
#[no_mangle]
pub extern "C" fn raven_sb_finish(h: i64) -> *mut String {
    // SAFETY: `h` came from `raven_sb_new`; this is its only release.
    let buf = unsafe { Box::from_raw(h as *mut Vec<u8>) };
    raven_string_from_bytes(buf.as_ptr(), buf.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rs(s: &str) -> *mut String {
        raven_string_from_bytes(s.as_ptr(), s.len())
    }

    fn read(s: *const String) -> std::string::String {
        std::string::String::from_utf8(string_slice(s).to_vec()).unwrap()
    }

    fn scan_err(s: &str) -> std::string::String {
        let t = raven_json_scan(rs(s));
        let e = read(raven_json_error(t));
        raven_json_free(t);
        e
    }

    #[test]
    fn scans_a_document_into_tokens() {
        let t = raven_json_scan(rs(
            r#" {"a": [1, -2.5, "x\ny\u00e9"], "b": null, "c": 9007199254740993} "#,
        ));
        assert_eq!(read(raven_json_error(t)), "");
        assert_eq!(raven_json_kind(t, 0), TOK_OBJECT);
        assert_eq!(raven_json_count(t, 0), 3);
        assert_eq!(read(raven_json_str(t, 1)), "a");
        assert_eq!(raven_json_kind(t, 2), TOK_ARRAY);
        assert_eq!(raven_json_count(t, 2), 3);
        assert_eq!(raven_json_int(t, 3), 1);
        assert_eq!(raven_json_float(t, 4), -2.5);
        assert_eq!(read(raven_json_str(t, 5)), "x\nyé");
        assert_eq!(raven_json_kind(t, 7), TOK_NULL);
        assert_eq!(raven_json_int(t, 9), 9007199254740993);
        raven_json_free(t);
    }

    #[test]
    fn reports_errors() {
        assert_eq!(scan_err("[1,]"), "unexpected byte at offset 3");
        assert_eq!(scan_err("01"), "number has a leading zero");
        assert_eq!(scan_err("\"abc"), "unterminated string");
        assert_eq!(scan_err("{\"a\" 1}"), "expected : in object");
        assert_eq!(scan_err("1 2"), "trailing content at offset 2");
        assert_eq!(scan_err("tru"), "invalid token");
        assert_eq!(
            scan_err("\"\\ud800\""),
            "unpaired high surrogate in \\u escape"
        );
        assert_eq!(scan_err(&"[".repeat(300)), "maximum nesting depth exceeded");
        assert_eq!(
            scan_err("99999999999999999999"),
            "integer 99999999999999999999 does not fit in an int"
        );
    }

    #[test]
    fn builder_writes_json() {
        let h = raven_sb_new();
        raven_sb_push(h, rs("["));
        raven_sb_push_json_quoted(h, rs("a\"b\u{1}é"));
        raven_sb_push_int(h, -42);
        raven_sb_push_json_number(h, 3.0);
        raven_sb_push_json_number(h, 0.1);
        raven_sb_push_json_number(h, f64::NAN);
        assert_eq!(read(raven_sb_finish(h)), "[\"a\\\"b\\u0001é\"-4230.1null");
    }
}
