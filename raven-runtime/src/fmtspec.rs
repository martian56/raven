//! Python's format mini-language for `"${x:spec}"`:
//! `[[fill]align][sign][#][0][width][grouping][.precision][type]`. The
//! compiler checks the spec, so parsing here assumes it is well formed.

use crate::object::string::{float_repr, raven_string_from_bytes, string_slice, String};

#[derive(Default)]
struct Spec {
    fill: Option<char>,
    align: Option<char>,
    sign: Option<char>,
    alt: bool,
    zero: bool,
    width: usize,
    group: Option<char>,
    precision: Option<usize>,
    ty: Option<char>,
}

fn parse(spec: &str) -> Spec {
    let c: Vec<char> = spec.chars().collect();
    let mut s = Spec::default();
    let mut i = 0;
    let is_align = |x: char| matches!(x, '<' | '>' | '^' | '=');
    if c.len() >= 2 && is_align(c[1]) {
        s.fill = Some(c[0]);
        s.align = Some(c[1]);
        i = 2;
    } else if !c.is_empty() && is_align(c[0]) {
        s.align = Some(c[0]);
        i = 1;
    }
    if let Some(&x) = c.get(i) {
        if matches!(x, '+' | '-' | ' ') {
            s.sign = Some(x);
            i += 1;
        }
    }
    if c.get(i) == Some(&'#') {
        s.alt = true;
        i += 1;
    }
    if c.get(i) == Some(&'0') {
        s.zero = true;
        i += 1;
    }
    let digits = |i: &mut usize| {
        let start = *i;
        while c.get(*i).is_some_and(|x| x.is_ascii_digit()) {
            *i += 1;
        }
        c[start..*i]
            .iter()
            .collect::<std::string::String>()
            .parse::<usize>()
            .ok()
    };
    s.width = digits(&mut i).unwrap_or(0);
    if let Some(&x) = c.get(i) {
        if x == ',' || x == '_' {
            s.group = Some(x);
            i += 1;
        }
    }
    if c.get(i) == Some(&'.') {
        i += 1;
        s.precision = digits(&mut i);
    }
    s.ty = c.get(i).copied();
    s
}

/// Insert `sep` between groups of `every` digits, counting from the right.
fn group(digits: &str, sep: char, every: usize) -> std::string::String {
    let n = digits.chars().count();
    let mut out = std::string::String::with_capacity(n + n / every);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (n - i).is_multiple_of(every) {
            out.push(sep);
        }
        out.push(ch);
    }
    out
}

/// Pad `prefix + body` to the spec's width. `prefix` is the sign and base
/// prefix, which `=` alignment and zero padding keep in front of the fill.
fn pad(prefix: &str, body: &str, s: &Spec, numeric: bool) -> std::string::String {
    let len = prefix.chars().count() + body.chars().count();
    if s.width <= len {
        return format!("{prefix}{body}");
    }
    let n = s.width - len;
    let (fill, align) = match (s.align, s.zero) {
        (Some(a), _) => (s.fill.unwrap_or(' '), a),
        (None, true) => (s.fill.unwrap_or('0'), '='),
        (None, false) => (' ', if numeric { '>' } else { '<' }),
    };
    let run = |k: usize| std::iter::repeat_n(fill, k).collect::<std::string::String>();
    match align {
        '<' => format!("{prefix}{body}{}", run(n)),
        '^' => format!("{}{prefix}{body}{}", run(n / 2), run(n - n / 2)),
        '=' => format!("{prefix}{}{body}", run(n)),
        _ => format!("{}{prefix}{body}", run(n)),
    }
}

fn sign_of(negative: bool, s: &Spec) -> &'static str {
    match (negative, s.sign) {
        (true, _) => "-",
        (false, Some('+')) => "+",
        (false, Some(' ')) => " ",
        _ => "",
    }
}

/// `x` in scientific notation with `p` decimals: `2.560e-01`.
fn sci(x: f64, p: usize, upper: bool) -> std::string::String {
    let s = format!("{:.*e}", p, x);
    let (mant, exp) = s.split_once('e').unwrap_or((&s, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let e = if upper { 'E' } else { 'e' };
    let sign = if exp < 0 { '-' } else { '+' };
    format!("{mant}{e}{sign}{:02}", exp.abs())
}

fn strip_zeros(s: &str) -> std::string::String {
    let (mant, exp) = match s.find(['e', 'E']) {
        Some(i) => (&s[..i], &s[i..]),
        None => (s, ""),
    };
    let mant = if mant.contains('.') {
        mant.trim_end_matches('0').trim_end_matches('.')
    } else {
        mant
    };
    format!("{mant}{exp}")
}

/// Python's `g`: fixed or scientific, whichever suits the exponent, with
/// `p` significant digits.
fn general(x: f64, p: usize, alt: bool, upper: bool) -> std::string::String {
    let p = p.max(1);
    let exp = if x == 0.0 {
        0
    } else {
        let s = format!("{:.*e}", p - 1, x);
        s.split_once('e')
            .and_then(|(_, e)| e.parse::<i32>().ok())
            .unwrap_or(0)
    };
    let out = if -4 <= exp && exp < p as i32 {
        format!("{:.*}", (p as i32 - 1 - exp).max(0) as usize, x)
    } else {
        sci(x, p - 1, upper)
    };
    if alt {
        out
    } else {
        strip_zeros(&out)
    }
}

/// Group the integer digits at the front of `body`.
fn group_lead(body: &str, sep: char) -> std::string::String {
    let end = body
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(body.len());
    format!("{}{}", group(&body[..end], sep, 3), &body[end..])
}

fn format_float(v: f64, s: &Spec) -> std::string::String {
    let upper = s.ty.is_some_and(|t| t.is_ascii_uppercase());
    let negative = v.is_sign_negative() && !v.is_nan();
    let a = v.abs();
    let mut body = if v.is_nan() {
        "nan".to_string()
    } else if v.is_infinite() {
        "inf".to_string()
    } else {
        match s.ty {
            Some('e' | 'E') => sci(a, s.precision.unwrap_or(6), upper),
            Some('%') => format!("{:.*}%", s.precision.unwrap_or(6), a * 100.0),
            Some('g' | 'G') => general(a, s.precision.unwrap_or(6), s.alt, upper),
            Some('f' | 'F') => format!("{:.*}", s.precision.unwrap_or(6), a),
            _ => match s.precision {
                Some(p) => format!("{:.*}", p, a),
                None => float_repr(a),
            },
        }
    };
    if upper {
        body = body.to_uppercase();
    }
    if let Some(sep) = s.group {
        if body.starts_with(|c: char| c.is_ascii_digit()) {
            body = group_lead(&body, sep);
        }
    }
    pad(sign_of(negative, s), &body, s, true)
}

fn format_int(v: i64, s: &Spec) -> std::string::String {
    let a = v.unsigned_abs();
    let (body, prefix) = match s.ty {
        Some('x') => (format!("{a:x}"), "0x"),
        Some('X') => (format!("{a:X}"), "0X"),
        Some('o') => (format!("{a:o}"), "0o"),
        Some('b') => (format!("{a:b}"), "0b"),
        Some('c') => {
            let ch = u32::try_from(v)
                .ok()
                .and_then(char::from_u32)
                .unwrap_or('\u{FFFD}');
            return pad("", &ch.to_string(), s, false);
        }
        Some('e' | 'E' | 'f' | 'F' | 'g' | 'G' | '%') => return format_float(v as f64, s),
        _ => (a.to_string(), ""),
    };
    let body = match (s.group, s.ty) {
        (Some(sep), Some('x' | 'X' | 'o' | 'b')) => group(&body, sep, 4),
        (Some(sep), _) => group(&body, sep, 3),
        (None, _) => body,
    };
    let prefix = if s.alt { prefix } else { "" };
    pad(&format!("{}{prefix}", sign_of(v < 0, s)), &body, s, true)
}

fn format_str(text: &str, s: &Spec) -> std::string::String {
    let body: std::string::String = match s.precision {
        Some(p) => text.chars().take(p).collect(),
        None => text.to_string(),
    };
    pad("", &body, s, false)
}

fn alloc(s: &str) -> *mut String {
    raven_string_from_bytes(s.as_ptr(), s.len())
}

fn spec_text<'a>(spec: *const String) -> &'a str {
    std::str::from_utf8(string_slice(spec)).unwrap_or("")
}

#[no_mangle]
pub extern "C" fn raven_fmt_int(value: i64, spec: *const String) -> *mut String {
    alloc(&format_int(value, &parse(spec_text(spec))))
}

#[no_mangle]
pub extern "C" fn raven_fmt_float(value: f64, spec: *const String) -> *mut String {
    alloc(&format_float(value, &parse(spec_text(spec))))
}

#[no_mangle]
pub extern "C" fn raven_fmt_str(value: *const String, spec: *const String) -> *mut String {
    let text = std::str::from_utf8(string_slice(value)).unwrap_or("");
    alloc(&format_str(text, &parse(spec_text(spec))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn i(v: i64, spec: &str) -> std::string::String {
        format_int(v, &parse(spec))
    }

    fn f(v: f64, spec: &str) -> std::string::String {
        format_float(v, &parse(spec))
    }

    #[test]
    fn integers_match_python() {
        assert_eq!(i(1234567, ","), "1,234,567");
        assert_eq!(i(1234567, "_"), "1_234_567");
        assert_eq!(i(255, "x"), "ff");
        assert_eq!(i(255, "X"), "FF");
        assert_eq!(i(255, "#x"), "0xff");
        assert_eq!(i(5, "08b"), "00000101");
        assert_eq!(i(8, "o"), "10");
        assert_eq!(i(1234567, "+"), "+1234567");
        assert_eq!(i(-42, "08"), "-0000042");
        assert_eq!(i(-255, "#x"), "-0xff");
        assert_eq!(i(42, "*^9"), "***42****");
        assert_eq!(i(42, "=+6"), "+   42");
        assert_eq!(i(65535, "_x"), "ffff");
        assert_eq!(i(1048575, "_x"), "f_ffff");
        assert_eq!(i(i64::MIN, "x"), "-8000000000000000");
    }

    #[test]
    fn floats_match_python() {
        assert_eq!(f(0.256, ".1%"), "25.6%");
        assert_eq!(f(1e10, "e"), "1.000000e+10");
        assert_eq!(f(0.256, ".3e"), "2.560e-01");
        assert_eq!(f(0.256, "g"), "0.256");
        assert_eq!(f(1e10, "g"), "1e+10");
        assert_eq!(f(123456.789, ",.2f"), "123,456.79");
        assert_eq!(f(2.5, "+"), "+2.5");
        assert_eq!(f(-1.5, "08.2f"), "-0001.50");
        assert_eq!(f(0.0001234, "G"), "0.0001234");
        assert_eq!(f(0.00001234, "g"), "1.234e-05");
    }

    #[test]
    fn strings_pad_and_truncate() {
        assert_eq!(format_str("raven", &parse(".3")), "rav");
        assert_eq!(format_str("ab", &parse("*>5")), "***ab");
        assert_eq!(format_str("ab", &parse("5")), "ab   ");
    }
}
