//! WebSocket helpers for `std.websocket`.

use crate::object;
use std::slice;

fn bytes<'a>(s: *const object::String) -> &'a [u8] {
    if s.is_null() {
        return &[];
    }
    let ptr = object::raven_string_bytes(s);
    let len = object::raven_string_len(s) as usize;
    if ptr.is_null() || len == 0 {
        return &[];
    }
    // SAFETY: a Raven String holds `len` initialized bytes.
    unsafe { slice::from_raw_parts(ptr, len) }
}

/// `data` XORed with the 4-byte masking `key`, as RFC 6455 section 5.3 masks
/// a frame payload. A key of another length returns `data` unchanged.
#[no_mangle]
pub extern "C" fn raven_ws_mask(
    data: *const object::String,
    key: *const object::String,
) -> *mut object::String {
    let data = bytes(data);
    let key = bytes(key);
    if key.len() != 4 {
        return object::raven_string_from_bytes(data.as_ptr(), data.len());
    }
    let out: Vec<u8> = data
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ key[i & 3])
        .collect();
    object::raven_string_from_bytes(out.as_ptr(), out.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raven_str(b: &[u8]) -> *mut object::String {
        object::raven_string_from_bytes(b.as_ptr(), b.len())
    }

    #[test]
    fn mask_round_trips() {
        let key = raven_str(&[0x37, 0xfa, 0x21, 0x3d]);
        let masked = raven_ws_mask(raven_str(b"Hello"), key);
        assert_eq!(bytes(masked), &[0x7f, 0x9f, 0x4d, 0x51, 0x58]);
        let back = raven_ws_mask(masked, key);
        assert_eq!(bytes(back), b"Hello");
    }
}
