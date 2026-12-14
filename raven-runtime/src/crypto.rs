//! std.crypto primitives over `ring`: digests, HMAC, PBKDF2, secure random
//! bytes, constant-time comparison, and password hashing. MD5, which ring
//! does not have, is implemented here for checksums.

use crate::object;
use ring::{digest, hmac, pbkdf2, rand::SecureRandom};
use std::num::NonZeroU32;
use std::slice;

const KDF_ROUNDS: u32 = 600_000;
const KDF_SALT_LEN: usize = 16;
const KDF_HASH_LEN: usize = 32;
const KDF_SCHEME: &str = "pbkdf2-sha256";

fn bytes_of(s: *const object::String) -> Vec<u8> {
    if s.is_null() {
        return Vec::new();
    }
    let ptr = object::raven_string_bytes(s);
    let len = object::raven_string_len(s) as usize;
    if ptr.is_null() || len == 0 {
        return Vec::new();
    }
    // SAFETY: a Raven String holds `len` initialized bytes.
    unsafe { slice::from_raw_parts(ptr, len) }.to_vec()
}

fn new_string(bytes: &[u8]) -> *mut object::String {
    object::raven_string_from_bytes(bytes.as_ptr(), bytes.len())
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 15) as usize] as char);
    }
    out
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

fn algorithm(name: &[u8]) -> Option<&'static digest::Algorithm> {
    match name {
        b"sha1" => Some(&digest::SHA1_FOR_LEGACY_USE_ONLY),
        b"sha256" => Some(&digest::SHA256),
        b"sha384" => Some(&digest::SHA384),
        b"sha512" => Some(&digest::SHA512),
        _ => None,
    }
}

fn hmac_algorithm(name: &[u8]) -> Option<hmac::Algorithm> {
    match name {
        b"sha1" => Some(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY),
        b"sha256" => Some(hmac::HMAC_SHA256),
        b"sha384" => Some(hmac::HMAC_SHA384),
        b"sha512" => Some(hmac::HMAC_SHA512),
        _ => None,
    }
}

/// Digest of `data` with `alg` ("sha256", "sha384", "sha512") as raw bytes,
/// or an empty String for an unknown algorithm.
#[no_mangle]
pub extern "C" fn raven_crypto_digest(
    alg: *const object::String,
    data: *const object::String,
) -> *mut object::String {
    let alg = bytes_of(alg);
    let data = bytes_of(data);
    if alg == b"md5" {
        let mut m = Md5::new();
        m.update(&data);
        return new_string(&m.finish());
    }
    let Some(a) = algorithm(&alg) else {
        return new_string(&[]);
    };
    let d = crate::gc::blocking(|| digest::digest(a, &data));
    new_string(d.as_ref())
}

/// Incremental MD5 (RFC 1321).
#[derive(Clone)]
struct Md5 {
    state: [u32; 4],
    buf: Vec<u8>,
    len: u64,
}

const MD5_S: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9,
    14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15,
    21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

impl Md5 {
    fn new() -> Md5 {
        Md5 {
            state: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476],
            buf: Vec::with_capacity(64),
            len: 0,
        }
    }

    fn block(&mut self, chunk: &[u8]) {
        let mut m = [0u32; 16];
        for (i, w) in m.iter_mut().enumerate() {
            *w = u32::from_le_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        let [mut a, mut b, mut c, mut d] = self.state;
        for (i, &shift) in MD5_S.iter().enumerate() {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let k = ((i as f64 + 1.0).sin().abs() * 4294967296.0) as u32;
            let f = f.wrapping_add(a).wrapping_add(k).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(shift));
        }
        for (s, v) in self.state.iter_mut().zip([a, b, c, d]) {
            *s = s.wrapping_add(v);
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.len = self.len.wrapping_add(data.len() as u64);
        if !self.buf.is_empty() {
            let need = 64 - self.buf.len();
            let take = need.min(data.len());
            self.buf.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.buf.len() == 64 {
                let full = std::mem::take(&mut self.buf);
                self.block(&full);
            }
        }
        let (blocks, rest) = data.as_chunks::<64>();
        for chunk in blocks {
            self.block(chunk);
        }
        self.buf.extend_from_slice(rest);
    }

    fn finish(mut self) -> [u8; 16] {
        let bits = self.len.wrapping_mul(8);
        let mut pad = vec![0x80u8];
        let rem = (self.len as usize + 1) % 64;
        pad.resize(1 + if rem <= 56 { 56 - rem } else { 120 - rem }, 0);
        pad.extend_from_slice(&bits.to_le_bytes());
        let len = self.len;
        self.update(&pad);
        self.len = len;
        let mut out = [0u8; 16];
        for (i, s) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&s.to_le_bytes());
        }
        out
    }
}

/// Hex digest of the file at `path` with `alg`, read in pieces. Empty with
/// the fs last-error set when the file cannot be read or `alg` is unknown.
#[no_mangle]
pub extern "C" fn raven_crypto_file_digest(
    path: *const object::String,
    alg: *const object::String,
) -> *mut object::String {
    use std::io::Read;
    let path = crate::fs_path(path);
    let alg = bytes_of(alg);
    let result = crate::gc::blocking(|| -> std::io::Result<String> {
        let mut h = match new_hashing(&alg) {
            Some(h) => h,
            None => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "unknown hash algorithm",
                ))
            }
        };
        let mut f = std::fs::File::open(path?)?;
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let n = f.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            h.update(&chunk[..n]);
        }
        Ok(hex(&h.finish()))
    });
    new_string(crate::fs_record(result).unwrap_or_default().as_bytes())
}

/// HMAC of `data` under `key` as raw bytes, or empty for an unknown algorithm.
#[no_mangle]
pub extern "C" fn raven_crypto_hmac(
    alg: *const object::String,
    key: *const object::String,
    data: *const object::String,
) -> *mut object::String {
    let Some(a) = hmac_algorithm(&bytes_of(alg)) else {
        return new_string(&[]);
    };
    let (key, data) = (bytes_of(key), bytes_of(data));
    let tag = crate::gc::blocking(|| hmac::sign(&hmac::Key::new(a, &key), &data));
    new_string(tag.as_ref())
}

/// PBKDF2-HMAC-SHA256 of `password` and `salt`, `length` bytes long. Returns
/// empty when `iterations` or `length` is not positive.
#[no_mangle]
pub extern "C" fn raven_crypto_pbkdf2_sha256(
    password: *const object::String,
    salt: *const object::String,
    iterations: i64,
    length: i64,
) -> *mut object::String {
    let (Some(iters), true) = (
        u32::try_from(iterations).ok().and_then(NonZeroU32::new),
        (1..=1024).contains(&length),
    ) else {
        return new_string(&[]);
    };
    let (password, salt) = (bytes_of(password), bytes_of(salt));
    let mut out = vec![0u8; length as usize];
    crate::gc::blocking(|| {
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            iters,
            &salt,
            &password,
            &mut out,
        )
    });
    new_string(&out)
}

fn fill_random(buf: &mut [u8]) -> bool {
    ring::rand::SystemRandom::new().fill(buf).is_ok()
}

/// `n` bytes from the operating system's secure random source. Returns empty
/// when `n` is not in 0..=65536 or the source fails.
#[no_mangle]
pub extern "C" fn raven_crypto_random_bytes(n: i64) -> *mut object::String {
    if !(0..=65536).contains(&n) {
        return new_string(&[]);
    }
    let mut buf = vec![0u8; n as usize];
    if !fill_random(&mut buf) {
        return new_string(&[]);
    }
    new_string(&buf)
}

/// Whether `a` and `b` hold the same bytes, in time that depends only on
/// their lengths.
#[no_mangle]
pub extern "C" fn raven_crypto_equal(a: *const object::String, b: *const object::String) -> bool {
    let (a, b) = (bytes_of(a), bytes_of(b));
    if a.len() != b.len() {
        return false;
    }
    let diff = a.iter().zip(&b).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    std::hint::black_box(diff) == 0
}

/// Hash a password for storage as `pbkdf2-sha256$<iterations>$<salt hex>$<hash hex>`.
/// Returns empty if the random source fails.
#[no_mangle]
pub extern "C" fn raven_crypto_hash_password(
    password: *const object::String,
) -> *mut object::String {
    let password = bytes_of(password);
    let mut salt = [0u8; KDF_SALT_LEN];
    if !fill_random(&mut salt) {
        return new_string(&[]);
    }
    let iters = NonZeroU32::new(KDF_ROUNDS).unwrap();
    let mut out = [0u8; KDF_HASH_LEN];
    crate::gc::blocking(|| {
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            iters,
            &salt,
            &password,
            &mut out,
        )
    });
    let stored = format!("{KDF_SCHEME}${KDF_ROUNDS}${}${}", hex(&salt), hex(&out));
    new_string(stored.as_bytes())
}

/// Whether `password` matches a hash from `raven_crypto_hash_password`.
/// A malformed stored hash never matches.
#[no_mangle]
pub extern "C" fn raven_crypto_verify_password(
    password: *const object::String,
    stored: *const object::String,
) -> bool {
    let password = bytes_of(password);
    let stored = bytes_of(stored);
    let Ok(stored) = std::str::from_utf8(&stored) else {
        return false;
    };
    let parts: Vec<&str> = stored.split('$').collect();
    let [scheme, iters, salt, hash] = parts[..] else {
        return false;
    };
    let (Some(iters), Some(salt), Some(hash)) = (
        iters.parse::<u32>().ok().and_then(NonZeroU32::new),
        unhex(salt),
        unhex(hash),
    ) else {
        return false;
    };
    // A shortened hash or salt would make the stored value easy to brute force.
    if scheme != KDF_SCHEME || hash.len() != KDF_HASH_LEN || salt.len() < KDF_SALT_LEN {
        return false;
    }
    crate::gc::blocking(|| {
        pbkdf2::verify(pbkdf2::PBKDF2_HMAC_SHA256, iters, &salt, &password, &hash).is_ok()
    })
}

/// Lowercase hex of the bytes of `data`.
#[no_mangle]
pub extern "C" fn raven_crypto_hex(data: *const object::String) -> *mut object::String {
    new_string(hex(&bytes_of(data)).as_bytes())
}

enum Hashing {
    Digest(digest::Context),
    Mac(hmac::Context),
    Md5(Md5),
}

impl Hashing {
    fn update(&mut self, data: &[u8]) {
        match self {
            Hashing::Digest(c) => c.update(data),
            Hashing::Mac(c) => c.update(data),
            Hashing::Md5(m) => m.update(data),
        }
    }

    fn finish(self) -> Vec<u8> {
        match self {
            Hashing::Digest(c) => c.finish().as_ref().to_vec(),
            Hashing::Mac(c) => c.sign().as_ref().to_vec(),
            Hashing::Md5(m) => m.finish().to_vec(),
        }
    }
}

fn new_hashing(alg: &[u8]) -> Option<Hashing> {
    if alg == b"md5" {
        return Some(Hashing::Md5(Md5::new()));
    }
    algorithm(alg).map(|a| Hashing::Digest(digest::Context::new(a)))
}

fn hashers() -> &'static std::sync::Mutex<std::collections::HashMap<i64, Hashing>> {
    static H: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<i64, Hashing>>> =
        std::sync::OnceLock::new();
    H.get_or_init(Default::default)
}

static NEXT_HASHER: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1);

fn register(h: Hashing) -> i64 {
    let id = NEXT_HASHER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    hashers().lock().unwrap().insert(id, h);
    id
}

/// Start an incremental digest; 0 for an unknown algorithm.
#[no_mangle]
pub extern "C" fn raven_crypto_hasher_new(alg: *const object::String) -> i64 {
    match new_hashing(&bytes_of(alg)) {
        Some(h) => register(h),
        None => 0,
    }
}

/// Start an incremental HMAC under `key`; 0 for an unknown algorithm.
#[no_mangle]
pub extern "C" fn raven_crypto_hmac_new(
    alg: *const object::String,
    key: *const object::String,
) -> i64 {
    match hmac_algorithm(&bytes_of(alg)) {
        Some(a) => register(Hashing::Mac(hmac::Context::with_key(&hmac::Key::new(
            a,
            &bytes_of(key),
        )))),
        None => 0,
    }
}

/// Feed `data` into hasher `id`. Returns false if `id` is unknown or finished.
#[no_mangle]
pub extern "C" fn raven_crypto_hasher_update(id: i64, data: *const object::String) -> bool {
    let data = bytes_of(data);
    let mut map = hashers().lock().unwrap();
    match map.get_mut(&id) {
        Some(h) => h.update(&data),
        None => return false,
    }
    true
}

/// Finish hasher `id` and return its raw result; empty if `id` is unknown or
/// already finished.
#[no_mangle]
pub extern "C" fn raven_crypto_hasher_finish(id: i64) -> *mut object::String {
    let taken = hashers().lock().unwrap().remove(&id);
    match taken {
        Some(h) => new_string(&h.finish()),
        None => new_string(&[]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trips() {
        assert_eq!(hex(&[0, 15, 255]), "000fff");
        assert_eq!(unhex("000fff"), Some(vec![0, 15, 255]));
        assert_eq!(unhex("0g"), None);
        assert_eq!(unhex("abc"), None);
    }

    fn md5_hex(data: &[u8]) -> String {
        let mut m = Md5::new();
        m.update(data);
        hex(&m.finish())
    }

    #[test]
    fn md5_known_answers() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"The quick brown fox jumps over the lazy dog"),
            "9e107d9d372bb6826bd81d3542a419d6"
        );
        let long = vec![b'a'; 1000];
        let mut m = Md5::new();
        for piece in long.chunks(7) {
            m.update(piece);
        }
        assert_eq!(hex(&m.finish()), md5_hex(&long));
        assert_eq!(md5_hex(&long), "cabe45dcc9ae5b66ba86600cca6b8ba8");
    }
}
