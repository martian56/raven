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

/// `a / b` rounded once to the nearest float (ties to even), subnormals
/// included. The caller rules out a zero `b`.
#[no_mangle]
pub extern "C" fn raven_bigint_div_float(a: *const String, b: *const String) -> f64 {
    ratio_to_f64(&get(a), &get(b))
}

fn ratio_to_f64(a: &BigInt, b: &BigInt) -> f64 {
    if b.is_zero() {
        return f64::NAN;
    }
    if a.is_zero() {
        return if b.is_negative() { -0.0 } else { 0.0 };
    }
    let negative = a.is_negative() != b.is_negative();
    let (n, d) = (a.abs(), b.abs());
    // Scale so the integer quotient carries at least 55 significant bits.
    let shift = 55 - (n.bits() as i64 - d.bits() as i64);
    let (n, d) = if shift >= 0 {
        (n << (shift as usize), d)
    } else {
        (n, d << (shift.unsigned_abs() as usize))
    };
    let (q, r) = n.div_rem(&d);
    let qbits = q.bits() as i64;
    // value = q * 2^-shift; its binary exponent:
    let exp = qbits - 1 - shift;
    if exp > 1023 {
        return if negative {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
    }
    // Bits kept: 53 for a normal result, fewer below the normal range.
    let keep = if exp >= -1022 { 53 } else { 53 - (-1022 - exp) };
    if keep <= 0 && exp < -1075 {
        return if negative { -0.0 } else { 0.0 };
    }
    let drop = (qbits - keep.max(0)) as usize;
    let mut mant = &q >> drop;
    let rest = &q - (&mant << drop);
    let half = if drop > 0 {
        BigInt::from(1) << (drop - 1)
    } else {
        BigInt::zero()
    };
    let sticky = !r.is_zero();
    let round_up = drop > 0 && (rest > half || (rest == half && (sticky || mant.is_odd())));
    if round_up {
        mant += 1;
    }
    let m = mant.to_f64().unwrap_or(0.0);
    let k = drop as i64 - shift;
    let half_k = k / 2;
    let out = m * 2f64.powi(half_k as i32) * 2f64.powi((k - half_k) as i32);
    if negative {
        -out
    } else {
        out
    }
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
        let big = BigInt::from(1) << 2000usize;
        let mid = BigInt::from(1) << 1000usize;
        assert_eq!(ratio_to_f64(&big, &mid), 2f64.powi(1000));
        assert_eq!(ratio_to_f64(&mid, &big), 2f64.powi(-1000));
        assert_eq!(
            ratio_to_f64(&BigInt::from(1), &(BigInt::from(1) << 1074usize)),
            5e-324
        );
        let a = BigInt::from(9007199254740993i64);
        let b = BigInt::from(9007199254740994i64);
        assert_eq!(ratio_to_f64(&a, &b), 0.9999999999999999);
        assert_eq!(
            ratio_to_f64(&BigInt::from(-1), &BigInt::from(3)),
            -1.0 / 3.0
        );
        assert_eq!(ratio_to_f64(&BigInt::from(7), &BigInt::from(2)), 3.5);
        let neg_zero = ratio_to_f64(&BigInt::zero(), &BigInt::from(-3));
        assert!(neg_zero == 0.0 && neg_zero.is_sign_negative());
    }
}
