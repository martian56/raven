//! Describing how a compiled program ended, shared by `raven run`,
//! `rvpm run`, and `rvpm test`.

use std::process::ExitStatus;

/// What went wrong when the program died from a crash rather than exiting,
/// so a runner never fails silently.
pub fn crash_description(s: &ExitStatus) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = s.signal() {
            let name = match sig {
                4 => "illegal instruction (SIGILL)",
                6 => "aborted (SIGABRT)",
                7 => "bus error (SIGBUS)",
                8 => "arithmetic error (SIGFPE)",
                9 => "killed (SIGKILL)",
                11 => "segmentation fault (SIGSEGV)",
                _ => return Some(format!("killed by signal {sig}")),
            };
            return Some(name.to_string());
        }
        None
    }
    #[cfg(windows)]
    {
        let code = s.code()? as u32;
        let name = match code {
            0xC000_0005 => "access violation",
            0xC000_00FD => "stack overflow",
            0xC000_0409 => "stack buffer overrun",
            0xC000_001D => "illegal instruction",
            0xC000_0094 => "integer division by zero",
            0xC000_0374 => "heap corruption",
            _ if code >= 0xC000_0000 => return Some(format!("exception 0x{code:08X}")),
            _ => return None,
        };
        Some(format!("{name} (0x{code:08X})"))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = s;
        None
    }
}

/// The exit code to pass on: the program's own when it fits in a byte, 128
/// plus the signal number for a Unix crash, as shells report it, and 1
/// otherwise.
pub fn exit_byte(s: &ExitStatus) -> u8 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = s.signal() {
            return u8::try_from(128 + sig).unwrap_or(1);
        }
    }
    s.code().and_then(|c| u8::try_from(c).ok()).unwrap_or(1)
}
