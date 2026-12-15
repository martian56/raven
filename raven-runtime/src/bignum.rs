//! Arbitrary precision integers behind `std.bigint`. A value crosses the C ABI
//! as its two's complement bytes, least significant first, in a Raven string.
//! An empty string stands for "no value" (a failed parse).

use crate::object::string::{raven_string_from_bytes, string_slice, String};
use num_bigint::{BigInt, Sign};
use num_integer::Integer;
use num_traits::{Signed, ToPrimitive, Zero};

fn get(s: *const String) -> BigInt {
    let b = string_slice(s);
    if b.is_empty() {
        return BigInt::zero();
    }
    BigInt::from_signed_bytes_le(b)
}

fn put(v: &BigInt) -> *mut String {
    let b = v.to_signed_bytes_le();
    raven_string_from_bytes(b.as_ptr(), b.len())
}

fn text(s: &[u8]) -> *mut String {
    raven_string_from_bytes(s.as_ptr(), s.len())
}

#[no_mangle]
pub extern "C" fn raven_bigint_from_int(x: i64) -> *mut String {
    put(&BigInt::from(x))
}

/// `s` in base `radix` (2 to 36), with an optional sign and `_` separators;
/// empty on a malformed number.
#[no_mangle]
pub extern "C" fn raven_bigint_parse(s: *const String, radix: i64) -> *mut String {
    let raw = std::str::from_utf8(string_slice(s)).unwrap_or("").trim();
    if !(2..=36).contains(&radix) {
        return text(b"");
    }
    let cleaned: std::string::String = raw.chars().filter(|c| *c != '_').collect();
    let digits = cleaned.trim_start_matches(['+', '-']);
    if digits.is_empty() || raw.starts_with('_') || raw.ends_with('_') || raw.contains("__") {
        return text(b"");
    }
    match BigInt::parse_bytes(cleaned.as_bytes(), radix as u32) {
        Some(v) => put(&v),
        None => text(b""),
    }
}

#[no_mangle]
pub extern "C" fn raven_bigint_to_str(a: *const String, radix: i64) -> *mut String {
    let s = get(a).to_str_radix(radix.clamp(2, 36) as u32);
    text(s.as_bytes())
}

/// `a op b` for op 0 add, 1 sub, 2 mul, 3 floor div, 4 floor mod, 5 gcd,
/// 6 and, 7 or, 8 xor, 9 lcm, 10 truncating div, 11 truncating rem. The
/// caller rules out a zero divisor.
#[no_mangle]
pub extern "C" fn raven_bigint_binop(op: i64, a: *const String, b: *const String) -> *mut String {
    let (a, b) = (get(a), get(b));
    let r = match op {
        0 => a + b,
        1 => a - b,
        2 => a * b,
        3 => a.div_floor(&b),
        4 => a.mod_floor(&b),
        5 => a.gcd(&b),
        6 => a & b,
        7 => a | b,
        8 => a ^ b,
        9 => a.lcm(&b),
        10 => a / b,
        11 => a % b,
        _ => BigInt::zero(),
    };
    put(&r)
}

#[no_mangle]
pub extern "C" fn raven_bigint_cmp(a: *const String, b: *const String) -> i64 {
    get(a).cmp(&get(b)) as i64
}

#[no_mangle]
pub extern "C" fn raven_bigint_pow(a: *const String, e: i64) -> *mut String {
    put(&get(a).pow(e.max(0) as u32))
}

/// `a ** e mod m`, with `m` non-zero and `e` non-negative.
#[no_mangle]
pub extern "C" fn raven_bigint_modpow(
    a: *const String,
    e: *const String,
    m: *const String,
) -> *mut String {
    let m = get(m);
    let r = get(a).modpow(&get(e), &m);
    put(&r.mod_floor(&m))
}

/// `a` shifted left by `n` bits, or right when `n` is negative (rounding
/// toward negative infinity, as Python does).
#[no_mangle]
pub extern "C" fn raven_bigint_shift(a: *const String, n: i64) -> *mut String {
    let a = get(a);
    let r = if n >= 0 {
        a << (n as usize)
    } else {
        a >> (n.unsigned_abs() as usize)
    };
    put(&r)
}

#[no_mangle]
pub extern "C" fn raven_bigint_neg(a: *const String) -> *mut String {
    put(&-get(a))
}

/// The integer square root of a non-negative `a`.
#[no_mangle]
pub extern "C" fn raven_bigint_isqrt(a: *const String) -> *mut String {
    put(&get(a).sqrt())
}

#[no_mangle]
pub extern "C" fn raven_bigint_bit_length(a: *const String) -> i64 {
    get(a).bits() as i64
}

/// -1, 0 or 1.
#[no_mangle]
pub extern "C" fn raven_bigint_sign(a: *const String) -> i64 {
    match get(a).sign() {
        Sign::Minus => -1,
        Sign::NoSign => 0,
        Sign::Plus => 1,
    }
}

#[no_mangle]
pub extern "C" fn raven_bigint_fits_int(a: *const String) -> bool {
    get(a).to_i64().is_some()
}

/// `a` as an int, saturating at the int range.
#[no_mangle]
pub extern "C" fn raven_bigint_to_int(a: *const String) -> i64 {
    let a = get(a);
    a.to_i64()
        .unwrap_or(if a.is_negative() { i64::MIN } else { i64::MAX })
}

#[no_mangle]
pub extern "C" fn raven_bigint_to_float(a: *const String) -> f64 {
    get(a).to_f64().unwrap_or(f64::NAN)
}

/// The integer part of a finite `x`; empty for NaN or an infinity.
#[no_mangle]
pub extern "C" fn raven_bigint_from_float(x: f64) -> *mut String {
    use num_traits::FromPrimitive;
    match BigInt::from_f64(x.trunc()) {
        Some(v) if x.is_finite() => put(&v),
        _ => text(b""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: *mut String) -> std::string::String {
        std::string::String::from_utf8(string_slice(v).to_vec()).unwrap()
    }

    #[test]
    fn round_trips_and_arithmetic() {
        let two = raven_bigint_from_int(2);
        let big = raven_bigint_pow(two, 100);
        assert_eq!(
            s(raven_bigint_to_str(big, 10)),
            "1267650600228229401496703205376"
        );
        let neg = raven_bigint_from_int(-7);
        let three = raven_bigint_from_int(3);
        assert_eq!(
            s(raven_bigint_to_str(raven_bigint_binop(3, neg, three), 10)),
            "-3"
        );
        assert_eq!(
            s(raven_bigint_to_str(raven_bigint_binop(4, neg, three), 10)),
            "2"
        );
        assert!(string_slice(raven_bigint_parse(text(b"12x"), 10)).is_empty());
    }
}
