//! Source locations and backtraces for Raven panics.
//!
//! The compiler emits one table per program and the entry shim registers it
//! with `raven_debug_register`. A panic site passes the id of its source
//! location and its frame pointer to `raven_panic_at`; nothing is tracked on
//! the normal path. The backtrace follows the frame pointer chain while the
//! return addresses fall inside compiled Raven functions.
//!
//! Table layout (little endian, 8-byte aligned):
//!
//! ```text
//! header:  n_funcs u64, n_locs u64, ranges_off u64, locs_off u64, strings_off u64
//! funcs:   addr u64, size u32, first_range u32, n_ranges u32, name_off u32, name_len u32, pad u32
//! ranges:  start u32, loc u32             (code offset where `loc` begins)
//! locs:    file_off u32, file_len u32, line u32, func_off u32, func_len u32, pad u32
//! strings: utf-8 bytes
//! ```

use std::sync::atomic::{AtomicPtr, Ordering};

const HEADER: usize = 40;
const FUNC: usize = 32;
const RANGE: usize = 8;
const LOC: usize = 24;
const MAX_FRAMES: usize = 64;
/// Files bundled into the compiler (the standard library) start with this.
const BUNDLED: &str = "<bundled>";

static TABLE: AtomicPtr<u8> = AtomicPtr::new(std::ptr::null_mut());

/// Register the program's debug table. Called once by the entry shim.
#[no_mangle]
pub extern "C" fn raven_debug_register(table: *const u8) {
    TABLE.store(table as *mut u8, Ordering::Release);
}

struct Table {
    base: *const u8,
}

struct Loc<'a> {
    file: &'a str,
    line: u32,
    func: &'a str,
}

struct Frame<'a> {
    func: &'a str,
    loc: Option<Loc<'a>>,
}

impl Table {
    fn get() -> Option<Table> {
        let base = TABLE.load(Ordering::Acquire);
        (!base.is_null()).then_some(Table { base })
    }

    fn u32_at(&self, off: usize) -> u32 {
        // SAFETY: offsets come from the compiler-built table this pointer
        // names; reads are unaligned-safe.
        unsafe { (self.base.add(off) as *const u32).read_unaligned() }
    }

    fn u64_at(&self, off: usize) -> u64 {
        // SAFETY: as in `u32_at`.
        unsafe { (self.base.add(off) as *const u64).read_unaligned() }
    }

    fn str_at(&self, off: u32, len: u32) -> &str {
        let start = self.u64_at(32) as usize + off as usize;
        // SAFETY: the compiler wrote valid UTF-8 at this range.
        let bytes = unsafe { std::slice::from_raw_parts(self.base.add(start), len as usize) };
        std::str::from_utf8(bytes).unwrap_or("?")
    }

    fn n_funcs(&self) -> usize {
        self.u64_at(0) as usize
    }

    fn n_locs(&self) -> usize {
        self.u64_at(8) as usize
    }

    fn func_name(&self, i: usize) -> &str {
        let f = HEADER + i * FUNC;
        self.str_at(self.u32_at(f + 20), self.u32_at(f + 24))
    }

    fn loc(&self, id: u32) -> Option<Loc<'_>> {
        if id as usize >= self.n_locs() {
            return None;
        }
        let l = self.u64_at(24) as usize + id as usize * LOC;
        Some(Loc {
            file: self.str_at(self.u32_at(l), self.u32_at(l + 4)),
            line: self.u32_at(l + 8),
            func: self.str_at(self.u32_at(l + 12), self.u32_at(l + 16)),
        })
    }

    /// The function containing `addr` and the location active there.
    fn lookup(&self, addr: usize) -> Option<Frame<'_>> {
        for i in 0..self.n_funcs() {
            let f = HEADER + i * FUNC;
            let start = self.u64_at(f) as usize;
            let size = self.u32_at(f + 8) as usize;
            if addr < start || addr >= start + size {
                continue;
            }
            let off = (addr - start) as u32;
            let first = self.u32_at(f + 12) as usize;
            let n = self.u32_at(f + 16) as usize;
            let ranges = self.u64_at(16) as usize + first * RANGE;
            // The last range starting at or before `off`.
            let (mut lo, mut hi) = (0, n);
            while lo < hi {
                let mid = (lo + hi) / 2;
                if self.u32_at(ranges + mid * RANGE) <= off {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            let loc = if lo == 0 {
                None
            } else {
                self.loc(self.u32_at(ranges + (lo - 1) * RANGE + 4))
            };
            // The location names the function, which differs from the
            // containing one inside an inlined body.
            return Some(Frame {
                func: loc.as_ref().map_or_else(|| self.func_name(i), |l| l.func),
                loc,
            });
        }
        None
    }

    /// The panic site followed by every Raven caller reachable through the
    /// frame pointer chain.
    fn frames(&self, loc: u32, mut fp: *const usize) -> Vec<Frame<'_>> {
        let mut frames = Vec::new();
        if let Some(l) = self.loc(loc) {
            frames.push(Frame {
                func: l.func,
                loc: Some(l),
            });
        }
        while frames.len() < MAX_FRAMES && !fp.is_null() && (fp as usize).is_multiple_of(8) {
            // SAFETY: `fp` is the frame pointer of a compiled Raven function:
            // the first one comes from the panic site, and later ones are
            // followed only after the return address proved the caller is
            // Raven code, which always keeps a frame pointer.
            let (next, ret) = unsafe { (*fp as *const usize, *fp.add(1)) };
            let Some(frame) = self.lookup(ret.wrapping_sub(1)) else {
                break;
            };
            frames.push(frame);
            if next <= fp {
                break;
            }
            fp = next;
        }
        frames
    }
}

fn is_user(l: &Loc<'_>) -> bool {
    !l.file.starts_with(BUNDLED)
}

fn backtrace_enabled() -> bool {
    std::env::var("RAVEN_BACKTRACE").is_ok_and(|v| !v.is_empty() && v != "0")
}

/// The lines printed under `raven panic: <msg>`: where the panic happened
/// and, with `RAVEN_BACKTRACE=1`, the Raven call stack.
pub(crate) fn panic_report(loc: u32, fp: *const usize) -> String {
    use std::fmt::Write;
    let Some(table) = Table::get() else {
        return String::new();
    };
    let frames = table.frames(loc, fp);
    let mut out = String::new();
    // A panic inside the standard library (`unwrap`, a dict lookup, an
    // assertion) is reported at the user code that called it.
    let at = frames
        .iter()
        .find(|f| f.loc.as_ref().is_some_and(is_user))
        .or(frames.first());
    if let Some(Frame { func, loc: Some(l) }) = at {
        let _ = writeln!(out, "  at {}:{} in {}", l.file, l.line, func);
    }
    if frames.is_empty() {
        return out;
    }
    if backtrace_enabled() {
        let _ = writeln!(out, "backtrace:");
        for (i, f) in frames.iter().enumerate() {
            match &f.loc {
                Some(l) => {
                    let _ = writeln!(out, "  {i}: {} at {}:{}", f.func, l.file, l.line);
                }
                None => {
                    let _ = writeln!(out, "  {i}: {}", f.func);
                }
            }
        }
        if frames.len() == MAX_FRAMES {
            let _ = writeln!(out, "  ... (more frames not shown)");
        }
    } else {
        let _ = writeln!(
            out,
            "note: run with RAVEN_BACKTRACE=1 to print the Raven call stack"
        );
    }
    out
}
