//! Process options (env, timeout, shell), system information, and stdin
//! helpers for std.process, std.env, and std.io.

use crate::object;
use crate::{
    env_name, fs_record, ignore_sigpipe, process_clear_error, process_next_id, process_registry,
    process_set_error, spawn_command, string_bytes, ProcResult,
};
use std::io::{self, BufRead, Read, Write};
use std::process;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn out_str(s: &[u8]) -> *mut object::String {
    object::raven_string_from_bytes(s.as_ptr(), s.len())
}

/// Split a NUL-prefixed list (the std.process encoding) into its items.
fn nul_items(joined: &str) -> Vec<&str> {
    if joined.is_empty() {
        Vec::new()
    } else {
        joined.split('\0').skip(1).collect()
    }
}

/// Build the command. `env` holds NUL-prefixed `NAME=value` items to set and
/// bare `NAME` items to remove; `clear_env` starts from an empty environment.
/// With `shell`, `program` is a command line for `sh -c` or `cmd /C`.
fn build(
    dir: *const object::String,
    program: *const object::String,
    args: *const object::String,
    env: *const object::String,
    clear_env: bool,
    shell: bool,
) -> Result<process::Command, String> {
    let (Some(dir), Some(program), Some(args), Some(env)) = (
        env_name(dir),
        env_name(program),
        env_name(args),
        env_name(env),
    ) else {
        return Err("program, args, directory, or environment is not valid UTF-8".into());
    };
    if !dir.is_empty() && !std::path::Path::new(dir).is_dir() {
        return Err(format!("no such directory: {dir}"));
    }
    let mut command = if shell {
        shell_command(program)
    } else {
        let mut c = process::Command::new(program);
        c.args(nul_items(args));
        c
    };
    if !dir.is_empty() {
        command.current_dir(dir);
    }
    if clear_env {
        command.env_clear();
    }
    for item in nul_items(env) {
        match item.split_once('=') {
            Some((k, v)) => command.env(k, v),
            None => command.env_remove(item),
        };
    }
    Ok(command)
}

#[cfg(windows)]
fn shell_command(line: &str) -> process::Command {
    use std::os::windows::process::CommandExt;
    let mut c = process::Command::new("cmd");
    c.arg("/C").raw_arg(line);
    c
}

#[cfg(not(windows))]
fn shell_command(line: &str) -> process::Command {
    let mut c = process::Command::new("sh");
    c.arg("-c").arg(line);
    c
}

fn pump<R: Read + Send + 'static>(
    mut pipe: R,
    buf: Arc<Mutex<Vec<u8>>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.lock().unwrap().extend_from_slice(&chunk[..n]),
            }
        }
    })
}

fn run(mut command: process::Command, stdin: Vec<u8>, timeout_ms: i64) -> io::Result<ProcResult> {
    command.stdin(process::Stdio::piped());
    command.stdout(process::Stdio::piped());
    command.stderr(process::Stdio::piped());
    let mut child = command.spawn()?;
    let pipe = child.stdin.take();
    let writer = std::thread::spawn(move || {
        if let Some(mut pipe) = pipe {
            let _ = pipe.write_all(&stdin);
        }
    });
    let out = Arc::new(Mutex::new(Vec::new()));
    let err = Arc::new(Mutex::new(Vec::new()));
    let mut readers = Vec::new();
    if let Some(p) = child.stdout.take() {
        readers.push(pump(p, Arc::clone(&out)));
    }
    if let Some(p) = child.stderr.take() {
        readers.push(pump(p, Arc::clone(&err)));
    }
    let mut timed_out = false;
    let status = if timeout_ms > 0 {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
        loop {
            if let Some(s) = child.try_wait()? {
                break s;
            }
            if Instant::now() >= deadline {
                timed_out = true;
                let _ = child.kill();
                break child.wait()?;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    } else {
        child.wait()?
    };
    // A grandchild can keep the pipes open after the child exits; wait a
    // little for the readers, then take what arrived.
    let until = Instant::now() + Duration::from_millis(if timed_out { 200 } else { 2000 });
    while readers.iter().any(|r| !r.is_finished()) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(1));
    }
    if !timed_out {
        let _ = writer.join();
    }
    let stdout = std::mem::take(&mut *out.lock().unwrap());
    let stderr = std::mem::take(&mut *err.lock().unwrap());
    Ok(ProcResult {
        code: status.code().map(i64::from).unwrap_or(-1),
        stdout,
        stderr,
        timed_out,
    })
}

/// Run a child to completion with the given directory, environment, and
/// timeout (0 for none), feeding it `stdin`. Returns a result id for the
/// `raven_process_exit_code`/`_stdout`/`_stderr` readers, or 0 with the
/// process last-error set when it cannot start. A child stopped by the
/// timeout is killed and `raven_process_timed_out` reports it.
#[no_mangle]
pub extern "C" fn raven_process_run_opts(
    dir: *const object::String,
    program: *const object::String,
    args: *const object::String,
    stdin: *const object::String,
    env: *const object::String,
    clear_env: bool,
    timeout_ms: i64,
    shell: bool,
) -> i64 {
    ignore_sigpipe();
    let command = match build(dir, program, args, env, clear_env, shell) {
        Ok(c) => c,
        Err(e) => {
            process_set_error(e);
            return 0;
        }
    };
    let input = string_bytes(stdin).to_vec();
    match crate::gc::blocking(|| run(command, input, timeout_ms)) {
        Ok(result) => {
            let id = process_next_id();
            process_registry().lock().unwrap().insert(id, result);
            process_clear_error();
            id
        }
        Err(e) => {
            process_set_error(e.to_string());
            0
        }
    }
}

/// Whether the finished child `id` was killed by its timeout.
#[no_mangle]
pub extern "C" fn raven_process_timed_out(id: i64) -> bool {
    process_registry()
        .lock()
        .unwrap()
        .get(&id)
        .is_some_and(|r| r.timed_out)
}

/// Start a streaming child with a directory and environment, like
/// `raven_process_spawn_in`.
#[no_mangle]
pub extern "C" fn raven_process_spawn_opts(
    dir: *const object::String,
    program: *const object::String,
    args: *const object::String,
    env: *const object::String,
    clear_env: bool,
    shell: bool,
) -> i64 {
    ignore_sigpipe();
    match build(dir, program, args, env, clear_env, shell) {
        Ok(c) => spawn_command(c),
        Err(e) => {
            process_set_error(e);
            0
        }
    }
}

/// The operating system's id for the streaming child `id`, or -1.
#[no_mangle]
pub extern "C" fn raven_process_pid(id: i64) -> i64 {
    crate::spawn_registry()
        .lock()
        .unwrap()
        .get(&id)
        .map(|e| i64::from(e.child.id()))
        .unwrap_or(-1)
}

/// Every environment variable as NUL-prefixed `NAME=value` items. Variables
/// that are not valid UTF-8 are skipped.
#[no_mangle]
pub extern "C" fn raven_env_vars() -> *mut object::String {
    let mut out = String::new();
    for (k, v) in std::env::vars_os() {
        if let (Ok(k), Ok(v)) = (k.into_string(), v.into_string()) {
            out.push('\0');
            out.push_str(&k);
            out.push('=');
            out.push_str(&v);
        }
    }
    out_str(out.as_bytes())
}

#[no_mangle]
pub extern "C" fn raven_env_pid() -> i64 {
    i64::from(process::id())
}

#[no_mangle]
pub extern "C" fn raven_env_cpu_count() -> i64 {
    std::thread::available_parallelism()
        .map(|n| n.get() as i64)
        .unwrap_or(1)
}

#[cfg(unix)]
fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is writable for its length.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return String::new();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

#[cfg(not(unix))]
fn hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

#[no_mangle]
pub extern "C" fn raven_env_hostname() -> *mut object::String {
    out_str(hostname().as_bytes())
}

/// The login name from the environment, "" when unknown.
#[no_mangle]
pub extern "C" fn raven_env_user() -> *mut object::String {
    let names: &[&str] = if cfg!(windows) {
        &["USERNAME"]
    } else {
        &["USER", "LOGNAME"]
    };
    let user = names
        .iter()
        .find_map(|n| std::env::var(n).ok().filter(|v| !v.is_empty()))
        .unwrap_or_default();
    out_str(user.as_bytes())
}

/// Change the working directory; errors go to the fs last-error slot.
#[no_mangle]
pub extern "C" fn raven_env_set_current_dir(path: *const object::String) -> bool {
    let result = match env_name(path) {
        Some(p) => std::env::set_current_dir(p),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not valid UTF-8",
        )),
    };
    fs_record(result).is_some()
}

/// The path of the running program with `/` separators, "" when unknown.
#[no_mangle]
pub extern "C" fn raven_env_executable() -> *mut object::String {
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let exe = if cfg!(windows) {
        exe.replace('\\', "/")
    } else {
        exe
    };
    out_str(exe.as_bytes())
}

fn read_stdin_line() -> Vec<u8> {
    let mut line = Vec::new();
    let _ = io::stdin().lock().read_until(b'\n', &mut line);
    line
}

#[cfg(unix)]
fn without_echo<T>(f: impl FnOnce() -> T) -> T {
    // SAFETY: termios calls on fd 0 with a zeroed, then filled, struct.
    unsafe {
        let mut old: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(0, &mut old) != 0 {
            return f();
        }
        let mut quiet = old;
        quiet.c_lflag &= !libc::ECHO;
        quiet.c_lflag |= libc::ECHONL;
        libc::tcsetattr(0, libc::TCSANOW, &quiet);
        let out = f();
        libc::tcsetattr(0, libc::TCSANOW, &old);
        out
    }
}

#[cfg(windows)]
fn without_echo<T>(f: impl FnOnce() -> T) -> T {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(which: u32) -> *mut std::ffi::c_void;
        fn GetConsoleMode(h: *mut std::ffi::c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(h: *mut std::ffi::c_void, mode: u32) -> i32;
    }
    const STD_INPUT_HANDLE: u32 = -10i32 as u32;
    const ENABLE_ECHO_INPUT: u32 = 0x4;
    // SAFETY: console calls on this process's own stdin handle.
    unsafe {
        let h = GetStdHandle(STD_INPUT_HANDLE);
        let mut mode = 0u32;
        if GetConsoleMode(h, &mut mode) == 0 {
            return f();
        }
        SetConsoleMode(h, mode & !ENABLE_ECHO_INPUT);
        let out = f();
        SetConsoleMode(h, mode);
        let _ = io::stderr().write_all(b"\n");
        out
    }
}

/// Print `prompt` to stderr and read a line from stdin without echoing it.
#[no_mangle]
pub extern "C" fn raven_env_read_password(prompt: *const object::String) -> *mut object::String {
    let prompt = string_bytes(prompt).to_vec();
    let mut line = crate::gc::blocking(|| {
        let mut err = io::stderr();
        let _ = err.write_all(&prompt);
        let _ = err.flush();
        without_echo(read_stdin_line)
    });
    if line.last() == Some(&b'\n') {
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
    }
    out_str(&line)
}

/// The next line of stdin with its line ending; "" only at end of input.
#[no_mangle]
pub extern "C" fn raven_io_read_line_raw() -> *mut object::String {
    let _ = io::stdout().flush();
    let line = crate::gc::blocking(read_stdin_line);
    out_str(&line)
}

/// Up to `n` bytes of stdin; "" at end of input.
#[no_mangle]
pub extern "C" fn raven_io_read(n: i64) -> *mut object::String {
    let n = n.clamp(0, 1 << 20) as usize;
    let _ = io::stdout().flush();
    let data = crate::gc::blocking(|| {
        let mut stdin = io::stdin().lock();
        let available = match stdin.fill_buf() {
            Ok(b) => b,
            Err(_) => return Vec::new(),
        };
        let take = available.len().min(n);
        let out = available[..take].to_vec();
        stdin.consume(take);
        out
    });
    out_str(&data)
}

/// The rest of stdin.
#[no_mangle]
pub extern "C" fn raven_io_read_all() -> *mut object::String {
    let _ = io::stdout().flush();
    let mut data = Vec::new();
    crate::gc::blocking(|| {
        let _ = io::stdin().lock().read_to_end(&mut data);
    });
    out_str(&data)
}

#[no_mangle]
pub extern "C" fn raven_io_flush() {
    let _ = io::stdout().flush();
}

/// Write `s` to stdout without a newline and without converting it.
#[no_mangle]
pub extern "C" fn raven_io_write(s: *const object::String) -> i64 {
    ignore_sigpipe();
    let bytes = string_bytes(s);
    let mut out = io::stdout().lock();
    match out.write_all(bytes) {
        Ok(()) => bytes.len() as i64,
        Err(_) => -1,
    }
}
