//! TLS for compiled Raven programs, backing `std/tls`: client connections and
//! the server side of accepted ones.
//!
//! Mirrors `std/net`'s C ABI conventions: each connection and each config lives
//! in a global registry keyed by an opaque `i64` id (0 means failure), inputs
//! and outputs cross as `object::String` byte buffers, and failures are left in
//! a thread-local last-error slot the Raven wrapper reads after every call.
//!
//! TLS is `rustls` with the `ring` crypto provider and the bundled Mozilla root
//! store (`webpki-roots`). A connection is a [`TlsConn`]: the stateful session
//! behind a mutex that is never held across socket I/O, plus the socket. Every
//! blocking handshake and read/write, lock waits included, is wrapped in
//! `gc::blocking`, the same bracket `std/net` uses, so a goroutine waiting on
//! TLS I/O cooperates with the elastic worker pool and parks at a GC
//! safepoint.

use crate::object;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{
    ClientConfig, ClientConnection, Connection, RootCertStore, ServerConfig, ServerConnection,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::slice;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

type TlsStream = (Connection, TcpStream);
type TlsEntry = Arc<TlsConn>;

/// One TLS connection. The session state sits behind `conn`, which is only
/// held for short in-memory work, never across socket I/O. Readers and
/// writers each queue on their own lock, so a reader waiting for the peer
/// does not block a writer, and close can shut the socket down to wake both.
/// Lock order: `read_lock`, then `write_lock`, then `conn`.
struct TlsConn {
    conn: Mutex<Connection>,
    sock: TcpStream,
    read_lock: Mutex<()>,
    write_lock: Mutex<()>,
    /// The read timeout set from Raven, in milliseconds (0 for none).
    read_ms: AtomicI64,
    /// Held while the socket's read timeout changes, so a read restoring it
    /// cannot undo a newer `set_read_timeout_ms`.
    timeout_lock: Mutex<()>,
    /// Set by `close`. A blocked read checks it between waits: on Windows,
    /// shutting down a socket that came from the poller does not wake a
    /// blocking read on it.
    closed: std::sync::atomic::AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl TlsConn {
    fn read(
        &self,
        buf: &mut [u8],
        cancel: Option<&crate::chan::ChanCore>,
    ) -> std::io::Result<usize> {
        let _reader = match cancel {
            None => lock(&self.read_lock),
            Some(c) => self.lock_reader(c)?,
        };
        loop {
            {
                let mut conn = lock(&self.conn);
                match conn.reader().read(buf) {
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    done => return done,
                }
            }
            // Wait for the peer without holding the session; the bytes stay
            // queued, and only this reader takes them.
            self.wait_readable(cancel)?;
            let wants_write = {
                let mut conn = lock(&self.conn);
                conn.read_tls(&mut &self.sock)?;
                conn.process_new_packets()
                    .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e))?;
                conn.wants_write()
            };
            if wants_write {
                self.write(&[])?;
            }
        }
    }

    /// Wait for the reader lock unless `cancel` closes first.
    fn lock_reader(&self, cancel: &crate::chan::ChanCore) -> std::io::Result<MutexGuard<'_, ()>> {
        loop {
            match self.read_lock.try_lock() {
                Ok(g) => return Ok(g),
                Err(std::sync::TryLockError::Poisoned(e)) => return Ok(e.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => {}
            }
            if cancel.is_closed() {
                return Err(crate::netpoll::cancelled());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn set_read_timeout(&self, ms: i64) {
        let _guard = lock(&self.timeout_lock);
        self.read_ms.store(ms.max(0), Ordering::Relaxed);
        let _ = self.sock.set_read_timeout(timeout(ms));
    }

    /// Block until the socket has bytes (or EOF). The wait goes in short
    /// slices so a close, or a `cancel` that closes, ends it; the read
    /// timeout set from Raven bounds the whole wait.
    fn wait_readable(&self, cancel: Option<&crate::chan::ChanCore>) -> std::io::Result<()> {
        let mut probe = [0u8; 1];
        let deadline =
            timeout(self.read_ms.load(Ordering::Relaxed)).map(|t| std::time::Instant::now() + t);
        let poll = if cancel.is_some() {
            CANCEL_POLL
        } else {
            CLOSE_POLL
        };
        let result = loop {
            if self.closed.load(Ordering::SeqCst) {
                break Err(std::io::Error::new(
                    ErrorKind::NotConnected,
                    "socket closed",
                ));
            }
            if cancel.is_some_and(|c| c.is_closed()) {
                break Err(crate::netpoll::cancelled());
            }
            let mut slice = poll;
            if let Some(d) = deadline {
                let left = d.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    break Err(std::io::Error::new(ErrorKind::TimedOut, "timed out"));
                }
                slice = slice.min(left);
            }
            let set = {
                let _guard = lock(&self.timeout_lock);
                self.sock.set_read_timeout(Some(slice))
            };
            if let Err(e) = set {
                break Err(e);
            }
            match self.sock.peek(&mut probe) {
                Ok(_) => break Ok(()),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(e) => break Err(e),
            }
        };
        {
            let _guard = lock(&self.timeout_lock);
            let _ = self
                .sock
                .set_read_timeout(timeout(self.read_ms.load(Ordering::Relaxed)));
        }
        result
    }

    /// Encrypt `data` and send it along with any records the session has
    /// queued. An empty `data` just flushes the queue.
    fn write(&self, data: &[u8]) -> std::io::Result<()> {
        let _writer = lock(&self.write_lock);
        let mut out = Vec::new();
        {
            let mut conn = lock(&self.conn);
            let mut rest = data;
            loop {
                while conn.wants_write() {
                    conn.write_tls(&mut out)?;
                }
                if rest.is_empty() {
                    break;
                }
                let n = conn.writer().write(rest)?;
                if n == 0 {
                    return Err(ErrorKind::WriteZero.into());
                }
                rest = &rest[n..];
            }
        }
        (&self.sock).write_all(&out)?;
        (&self.sock).flush()
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        // A writer stuck on a peer that stopped reading must not hold up the
        // close, so close_notify is best effort.
        if let Ok(_writer) = self.write_lock.try_lock() {
            let mut out = Vec::new();
            {
                let mut conn = lock(&self.conn);
                conn.send_close_notify();
                while conn.wants_write() {
                    if conn.write_tls(&mut out).is_err() {
                        break;
                    }
                }
            }
            // A peer that stopped reading can leave the send buffer full.
            let _ = self.sock.set_write_timeout(Some(Duration::from_secs(1)));
            let _ = (&self.sock).write_all(&out);
        }
        let _ = self.sock.shutdown(std::net::Shutdown::Both);
    }
}

/// Live TLS connections, keyed by the id handed to Raven.
fn tls_registry() -> &'static Mutex<HashMap<i64, TlsEntry>> {
    static REGISTRY: OnceLock<Mutex<HashMap<i64, TlsEntry>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// A client configuration built up by the `raven_tls_config_*` setters and read
/// once when a connect turns it into an `Arc<ClientConfig>`.
#[derive(Default, Clone)]
struct TlsConfigSpec {
    extra_ca_pems: Vec<Vec<u8>>,
    client_cert_pem: Option<Vec<u8>>,
    client_key_pem: Option<Vec<u8>>,
    skip_verify: bool,
}

fn cfg_registry() -> &'static Mutex<HashMap<i64, TlsConfigSpec>> {
    static REGISTRY: OnceLock<Mutex<HashMap<i64, TlsConfigSpec>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Ids start at 1 so 0 stays free as the failure sentinel. Streams and configs
/// share the counter; they live in separate maps, so the values never collide.
fn next_id() -> i64 {
    static NEXT_ID: AtomicI64 = AtomicI64::new(1);
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

thread_local! {
    static TLS_LAST_ERROR: RefCell<std::string::String> =
        const { RefCell::new(std::string::String::new()) };
}

fn set_error(msg: std::string::String) {
    TLS_LAST_ERROR.with(|e| *e.borrow_mut() = msg);
}

fn clear_error() {
    TLS_LAST_ERROR.with(|e| e.borrow_mut().clear());
}

/// Read an incoming Raven `String` as an owned UTF-8 string, or `None` if it is
/// not valid UTF-8. A null or empty string reads as `""`.
fn read_str(s: *const object::String) -> Option<std::string::String> {
    if s.is_null() {
        return None;
    }
    let ptr = object::raven_string_bytes(s);
    let len = object::raven_string_len(s) as usize;
    if ptr.is_null() {
        return Some(std::string::String::new());
    }
    let bytes = unsafe { slice::from_raw_parts(ptr, len) };
    std::str::from_utf8(bytes).ok().map(|s| s.to_string())
}

fn empty_string() -> *mut object::String {
    object::raven_string_from_bytes(std::ptr::null(), 0)
}

#[no_mangle]
pub extern "C" fn raven_tls_last_error() -> *mut object::String {
    TLS_LAST_ERROR.with(|e| {
        let msg = e.borrow();
        object::raven_string_from_bytes(msg.as_ptr(), msg.len())
    })
}

#[no_mangle]
pub extern "C" fn raven_tls_config_new() -> i64 {
    let id = next_id();
    cfg_registry()
        .lock()
        .unwrap()
        .insert(id, TlsConfigSpec::default());
    clear_error();
    id
}

#[no_mangle]
pub extern "C" fn raven_tls_config_add_ca_file(cfg: i64, path: *const object::String) -> i64 {
    let path = match read_str(path) {
        Some(p) => p,
        None => {
            set_error("ca path is not valid UTF-8".to_string());
            return 0;
        }
    };
    let pem = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            set_error(format!("read CA file: {e}"));
            return 0;
        }
    };
    match lock(cfg_registry()).get_mut(&cfg) {
        Some(spec) => {
            spec.extra_ca_pems.push(pem);
            clear_error();
            1
        }
        None => {
            set_error("unknown tls config id".to_string());
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn raven_tls_config_client_cert(
    cfg: i64,
    cert_path: *const object::String,
    key_path: *const object::String,
) -> i64 {
    let cert_path = match read_str(cert_path) {
        Some(p) => p,
        None => {
            set_error("client cert path is not valid UTF-8".to_string());
            return 0;
        }
    };
    let key_path = match read_str(key_path) {
        Some(p) => p,
        None => {
            set_error("client key path is not valid UTF-8".to_string());
            return 0;
        }
    };
    let cert = match std::fs::read(&cert_path) {
        Ok(b) => b,
        Err(e) => {
            set_error(format!("read client cert: {e}"));
            return 0;
        }
    };
    let key = match std::fs::read(&key_path) {
        Ok(b) => b,
        Err(e) => {
            set_error(format!("read client key: {e}"));
            return 0;
        }
    };
    match lock(cfg_registry()).get_mut(&cfg) {
        Some(spec) => {
            spec.client_cert_pem = Some(cert);
            spec.client_key_pem = Some(key);
            clear_error();
            1
        }
        None => {
            set_error("unknown tls config id".to_string());
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn raven_tls_config_insecure_skip_verify(cfg: i64, on: bool) {
    if let Some(spec) = lock(cfg_registry()).get_mut(&cfg) {
        spec.skip_verify = on;
    }
}

#[no_mangle]
pub extern "C" fn raven_tls_config_free(cfg: i64) {
    lock(cfg_registry()).remove(&cfg);
}

/// Resolve a config id (0 = default) and an SNI name into the rustls config and
/// server name a connection needs, without touching the network.
fn prepare(
    sni: &str,
    cfg: i64,
) -> Result<(Arc<ClientConfig>, ServerName<'static>), std::string::String> {
    let spec = if cfg == 0 {
        TlsConfigSpec::default()
    } else {
        match lock(cfg_registry()).get(&cfg) {
            Some(s) => s.clone(),
            None => return Err("unknown tls config id".to_string()),
        }
    };
    let config = build_client_config(&spec)?;
    let server =
        ServerName::try_from(sni.to_string()).map_err(|_| format!("invalid server name: {sni}"))?;
    Ok((config, server))
}

/// Run the TLS handshake to completion over `tcp`. Caller wraps this in
/// `gc::blocking`.
fn drive_handshake(conn: &mut Connection, tcp: &mut TcpStream) -> Result<(), std::string::String> {
    while conn.is_handshaking() {
        let (rd, wr) = conn.complete_io(tcp).map_err(|e| e.to_string())?;
        if rd == 0 && wr == 0 && conn.is_handshaking() {
            return Err("tls handshake stalled".to_string());
        }
    }
    Ok(())
}

/// `drive_handshake` that gives up once `cancel` closes, waiting for the
/// peer in short slices. The socket's read timeout still bounds the whole
/// handshake and is restored after.
fn drive_handshake_cancel(
    conn: &mut Connection,
    tcp: &mut TcpStream,
    cancel: &crate::chan::ChanCore,
) -> Result<(), std::string::String> {
    let user = tcp.read_timeout().ok().flatten();
    let deadline = user.map(|t| std::time::Instant::now() + t);
    let result = loop {
        if !conn.is_handshaking() {
            break Ok(());
        }
        if cancel.is_closed() {
            break Err("cancelled".to_string());
        }
        let mut slice = CANCEL_POLL;
        if let Some(d) = deadline {
            let left = d.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break Err("tls handshake timed out".to_string());
            }
            slice = slice.min(left);
        }
        if let Err(e) = tcp.set_read_timeout(Some(slice)) {
            break Err(e.to_string());
        }
        match conn.complete_io(tcp) {
            Ok((0, 0)) if conn.is_handshaking() => break Err("tls handshake stalled".to_string()),
            Ok(_) => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => break Err(e.to_string()),
        }
    };
    let _ = tcp.set_read_timeout(user);
    result
}

/// Register an established stream and return its id.
fn register_stream((conn, sock): TlsStream) -> i64 {
    let id = next_id();
    // A stream upgraded from std.net keeps the read timeout it had there.
    let read_ms = sock
        .read_timeout()
        .ok()
        .flatten()
        .map_or(0, |t| t.as_millis().min(i64::MAX as u128) as i64);
    let entry = Arc::new(TlsConn {
        conn: Mutex::new(conn),
        sock,
        read_lock: Mutex::new(()),
        write_lock: Mutex::new(()),
        read_ms: AtomicI64::new(read_ms),
        timeout_lock: Mutex::new(()),
        closed: std::sync::atomic::AtomicBool::new(false),
    });
    lock(tls_registry()).insert(id, entry);
    id
}

fn tls_entry(stream_id: i64) -> Option<TlsEntry> {
    lock(tls_registry()).get(&stream_id).cloned()
}

#[no_mangle]
pub extern "C" fn raven_tls_connect(
    addr: *const object::String,
    server_name: *const object::String,
    cfg: i64,
) -> i64 {
    let addr = match read_str(addr) {
        Some(a) => a,
        None => {
            set_error("addr is not valid UTF-8".to_string());
            return 0;
        }
    };
    let sni = match read_str(server_name) {
        Some(s) => s,
        None => {
            set_error("server_name is not valid UTF-8".to_string());
            return 0;
        }
    };
    let (config, server) = match prepare(&sni, cfg) {
        Ok(v) => v,
        Err(e) => {
            set_error(e);
            return 0;
        }
    };

    let result = crate::gc::blocking(|| -> Result<TlsStream, std::string::String> {
        let mut conn: Connection = ClientConnection::new(config, server)
            .map_err(|e| e.to_string())?
            .into();
        let mut tcp = TcpStream::connect(&addr).map_err(|e| e.to_string())?;
        drive_handshake(&mut conn, &mut tcp)?;
        Ok((conn, tcp))
    });

    match result {
        Ok(stream) => {
            clear_error();
            register_stream(stream)
        }
        Err(e) => {
            set_error(e);
            0
        }
    }
}

/// Upgrade an already-connected `std/net` TCP stream to TLS in place, for
/// protocols that negotiate in plaintext first and then start TLS on the same
/// socket (Postgres SSLRequest, MySQL, SMTP STARTTLS). The net stream id is
/// consumed: on success its socket moves into the returned TLS stream, and on
/// failure the connection is closed. Config and SNI are validated before the
/// socket is taken, so a bad config leaves the net stream usable.
#[no_mangle]
pub extern "C" fn raven_tls_upgrade(
    net_stream_id: i64,
    server_name: *const object::String,
    cfg: i64,
) -> i64 {
    let sni = match read_str(server_name) {
        Some(s) => s,
        None => {
            set_error("server_name is not valid UTF-8".to_string());
            return 0;
        }
    };
    let (config, server) = match prepare(&sni, cfg) {
        Ok(v) => v,
        Err(e) => {
            set_error(e);
            return 0;
        }
    };
    let tcp = match crate::net_take_stream(net_stream_id) {
        Ok(t) => t,
        Err(why) => {
            set_error(why.to_string());
            return 0;
        }
    };

    let result = crate::gc::blocking(|| -> Result<TlsStream, std::string::String> {
        let mut conn: Connection = ClientConnection::new(config, server)
            .map_err(|e| e.to_string())?
            .into();
        let mut tcp = tcp;
        drive_handshake(&mut conn, &mut tcp)?;
        Ok((conn, tcp))
    });

    match result {
        Ok(stream) => {
            clear_error();
            register_stream(stream)
        }
        Err(e) => {
            set_error(e);
            0
        }
    }
}

/// Server configurations from `raven_tls_server_config`, keyed by id.
fn server_cfg_registry() -> &'static Mutex<HashMap<i64, Arc<ServerConfig>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<i64, Arc<ServerConfig>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn build_server_config(
    cert_path: &str,
    key_path: &str,
) -> Result<ServerConfig, std::string::String> {
    let cert =
        std::fs::read(cert_path).map_err(|e| format!("read certificate {cert_path}: {e}"))?;
    let key = std::fs::read(key_path).map_err(|e| format!("read key {key_path}: {e}"))?;
    let certs = load_certs(&cert)?;
    let key = load_key(&key)?;
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| e.to_string())
}

/// Load a PEM certificate chain and private key into a server configuration.
/// Returns its id, or 0 with the last error set.
#[no_mangle]
pub extern "C" fn raven_tls_server_config(
    cert_path: *const object::String,
    key_path: *const object::String,
) -> i64 {
    let (Some(cert), Some(key)) = (read_str(cert_path), read_str(key_path)) else {
        set_error("certificate or key path is not valid UTF-8".to_string());
        return 0;
    };
    match crate::gc::blocking(|| build_server_config(&cert, &key)) {
        Ok(config) => {
            let id = next_id();
            lock(server_cfg_registry()).insert(id, Arc::new(config));
            clear_error();
            id
        }
        Err(e) => {
            set_error(e);
            0
        }
    }
}

/// Write a new self-signed certificate for `names` (comma-separated DNS
/// names or IP addresses) and its private key, both PEM, to `cert_path` and
/// `key_path`. Returns 1, or 0 with the last error set.
#[no_mangle]
pub extern "C" fn raven_tls_self_signed(
    names: *const object::String,
    cert_path: *const object::String,
    key_path: *const object::String,
) -> i64 {
    let (Some(names), Some(cert_path), Some(key_path)) =
        (read_str(names), read_str(cert_path), read_str(key_path))
    else {
        set_error("names and paths must be UTF-8".to_string());
        return 0;
    };
    let result = crate::gc::blocking(|| -> Result<(), std::string::String> {
        let names: Vec<std::string::String> = names
            .split(',')
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .collect();
        if names.is_empty() {
            return Err("at least one name is needed".to_string());
        }
        let key = rcgen::KeyPair::generate().map_err(|e| e.to_string())?;
        let cert = rcgen::CertificateParams::new(names)
            .map_err(|e| e.to_string())?
            .self_signed(&key)
            .map_err(|e| e.to_string())?;
        std::fs::write(&cert_path, cert.pem()).map_err(|e| format!("{cert_path}: {e}"))?;
        write_private(&key_path, key.serialize_pem().as_bytes())
            .map_err(|e| format!("{key_path}: {e}"))?;
        Ok(())
    });
    match result {
        Ok(()) => {
            clear_error();
            1
        }
        Err(e) => {
            set_error(e);
            0
        }
    }
}

/// Write `data` to a file only its owner can read (on Unix).
fn write_private(path: &str, data: &[u8]) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut file = opts.open(path)?;
    // An existing file keeps its mode through `open`.
    #[cfg(unix)]
    file.set_permissions(
        <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o600),
    )?;
    file.write_all(data)
}

#[no_mangle]
pub extern "C" fn raven_tls_server_config_free(cfg: i64) {
    lock(server_cfg_registry()).remove(&cfg);
}

/// Run the server side of the TLS handshake on an accepted `std/net` stream.
/// The net stream id is consumed: its socket moves into the returned TLS
/// stream, and a failed handshake closes it. An unknown config leaves the net
/// stream usable.
#[no_mangle]
pub extern "C" fn raven_tls_accept(net_stream_id: i64, cfg: i64) -> i64 {
    tls_accept(net_stream_id, cfg, None)
}

/// Like `raven_tls_accept`, but the handshake fails with "cancelled" once the
/// channel `chan` (a context's done channel) closes: the close shuts the
/// socket down.
#[no_mangle]
pub extern "C" fn raven_tls_accept_ctx(
    net_stream_id: i64,
    cfg: i64,
    chan: *const object::resource::Resource,
) -> i64 {
    let cancel = crate::chan::core_arc(chan);
    tls_accept(net_stream_id, cfg, Some(&cancel))
}

fn tls_accept(net_stream_id: i64, cfg: i64, cancel: Option<&crate::chan::ChanCore>) -> i64 {
    let Some(config) = lock(server_cfg_registry()).get(&cfg).cloned() else {
        set_error("unknown tls server config id".to_string());
        return 0;
    };
    let tcp = match crate::net_take_stream(net_stream_id) {
        Ok(t) => t,
        Err(why) => {
            set_error(why.to_string());
            return 0;
        }
    };
    let hook = match cancel {
        Some(c) => {
            let Ok(clone) = tcp.try_clone() else {
                set_error("could not watch the handshake for cancellation".to_string());
                return 0;
            };
            match c.add_hook(move || {
                let _ = clone.shutdown(std::net::Shutdown::Both);
            }) {
                Some(id) => Some((c, id)),
                None => {
                    set_error("cancelled".to_string());
                    return 0;
                }
            }
        }
        None => None,
    };
    let result = crate::gc::blocking(|| -> Result<TlsStream, std::string::String> {
        let mut conn: Connection = ServerConnection::new(config)
            .map_err(|e| e.to_string())?
            .into();
        let mut tcp = tcp;
        match cancel {
            Some(c) => drive_handshake_cancel(&mut conn, &mut tcp, c)?,
            None => drive_handshake(&mut conn, &mut tcp)?,
        }
        Ok((conn, tcp))
    });
    if let Some((c, id)) = hook {
        c.remove_hook(id);
        if c.is_closed() {
            set_error("cancelled".to_string());
            return 0;
        }
    }
    match result {
        Ok(stream) => {
            clear_error();
            register_stream(stream)
        }
        Err(e) => {
            set_error(e);
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn raven_tls_read(stream_id: i64, max: i64) -> *mut object::String {
    tls_read(stream_id, max, None)
}

/// Like `raven_tls_read`, but give up with the error "cancelled" soon after
/// the channel `chan` (a context's done channel) closes. Records already
/// received stay buffered for the next read.
#[no_mangle]
pub extern "C" fn raven_tls_read_ctx(
    stream_id: i64,
    max: i64,
    chan: *const object::resource::Resource,
) -> *mut object::String {
    let cancel = crate::chan::core_arc(chan);
    tls_read(stream_id, max, Some(&*cancel))
}

/// How often a cancellable TLS read checks its context.
const CANCEL_POLL: Duration = Duration::from_millis(20);

/// How often any other waiting TLS read (or a cancellable handshake) checks
/// whether its stream was closed.
const CLOSE_POLL: Duration = Duration::from_millis(100);

fn tls_read(
    stream_id: i64,
    max: i64,
    cancel: Option<&crate::chan::ChanCore>,
) -> *mut object::String {
    if max < 0 {
        set_error("read size must be non-negative".to_string());
        return empty_string();
    }
    let cap = (max as usize).min(object::string::MAX_STRING_LEN);
    let Some(entry) = tls_entry(stream_id) else {
        set_error("unknown tls stream id".to_string());
        return empty_string();
    };
    let result = crate::gc::blocking(|| -> Result<Vec<u8>, std::string::String> {
        let mut buf: Vec<u8> = Vec::new();
        buf.try_reserve_exact(cap)
            .map_err(|_| "read size too large to allocate".to_string())?;
        buf.resize(cap, 0);
        let n = entry.read(&mut buf, cancel).map_err(|e| e.to_string())?;
        buf.truncate(n);
        Ok(buf)
    });
    match result {
        Ok(bytes) => {
            clear_error();
            object::raven_string_from_bytes(bytes.as_ptr(), bytes.len())
        }
        Err(e) => {
            set_error(e);
            empty_string()
        }
    }
}

#[no_mangle]
pub extern "C" fn raven_tls_write(stream_id: i64, data: *const object::String) -> i64 {
    let ptr = object::raven_string_bytes(data);
    let len = object::raven_string_len(data) as usize;
    let bytes: &[u8] = if ptr.is_null() || len == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(ptr, len) }
    };
    let Some(entry) = tls_entry(stream_id) else {
        set_error("unknown tls stream id".to_string());
        return -1;
    };
    let result = crate::gc::blocking(|| {
        entry
            .write(bytes)
            .map(|()| bytes.len() as i64)
            .map_err(|e| e.to_string())
    });
    match result {
        Ok(n) => {
            clear_error();
            n
        }
        Err(e) => {
            set_error(e);
            -1
        }
    }
}

/// Close the stream. Shutting the socket down wakes a goroutine blocked
/// reading or writing it.
#[no_mangle]
pub extern "C" fn raven_tls_close(stream_id: i64) {
    let entry = lock(tls_registry()).remove(&stream_id);
    if let Some(entry) = entry {
        crate::gc::blocking(|| entry.close());
    }
}

fn timeout(ms: i64) -> Option<Duration> {
    (ms > 0).then(|| Duration::from_millis(ms as u64))
}

#[no_mangle]
pub extern "C" fn raven_tls_set_read_timeout_ms(stream_id: i64, ms: i64) {
    if let Some(entry) = tls_entry(stream_id) {
        entry.set_read_timeout(ms);
    }
}

/// The remote address as "host:port", or "" with the last error set.
#[no_mangle]
pub extern "C" fn raven_tls_peer_addr(stream_id: i64) -> *mut object::String {
    let Some(entry) = tls_entry(stream_id) else {
        set_error("unknown tls stream id".to_string());
        return empty_string();
    };
    match entry.sock.peer_addr() {
        Ok(addr) => {
            clear_error();
            let text = addr.to_string();
            object::raven_string_from_bytes(text.as_ptr(), text.len())
        }
        Err(e) => {
            set_error(e.to_string());
            empty_string()
        }
    }
}

#[no_mangle]
pub extern "C" fn raven_tls_set_write_timeout_ms(stream_id: i64, ms: i64) {
    if let Some(entry) = tls_entry(stream_id) {
        let _ = entry.sock.set_write_timeout(timeout(ms));
    }
}

/// The `ring` crypto provider. rustls deprecates it for lacking post-quantum
/// key exchange, but the alternative (aws-lc-rs) needs cmake and nasm to build.
pub(crate) fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    static P: std::sync::OnceLock<Arc<rustls::crypto::CryptoProvider>> = std::sync::OnceLock::new();
    #[allow(deprecated)]
    P.get_or_init(|| Arc::new(rustls::crypto::ring::default_provider()))
        .clone()
}

fn load_certs(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, std::string::String> {
    let mut rd = std::io::BufReader::new(pem);
    let mut out = Vec::new();
    for c in rustls_pemfile::certs(&mut rd) {
        out.push(c.map_err(|e| e.to_string())?);
    }
    if out.is_empty() {
        return Err("no certificates found in PEM".to_string());
    }
    Ok(out)
}

fn load_key(pem: &[u8]) -> Result<PrivateKeyDer<'static>, std::string::String> {
    let mut rd = std::io::BufReader::new(pem);
    match rustls_pemfile::private_key(&mut rd).map_err(|e| e.to_string())? {
        Some(k) => Ok(k),
        None => Err("no private key found in PEM".to_string()),
    }
}

fn build_client_config(spec: &TlsConfigSpec) -> Result<Arc<ClientConfig>, std::string::String> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for pem in &spec.extra_ca_pems {
        for cert in load_certs(pem)? {
            roots.add(cert).map_err(|e| e.to_string())?;
        }
    }
    let builder = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?;
    let config = if spec.skip_verify {
        let verifier = Arc::new(NoCertVerifier {
            provider: provider(),
        });
        let b = builder
            .dangerous()
            .with_custom_certificate_verifier(verifier);
        finish_auth(b, spec)?
    } else {
        let b = builder.with_root_certificates(roots);
        finish_auth(b, spec)?
    };
    Ok(Arc::new(config))
}

fn finish_auth(
    b: rustls::ConfigBuilder<ClientConfig, rustls::client::WantsClientCert>,
    spec: &TlsConfigSpec,
) -> Result<ClientConfig, std::string::String> {
    match (&spec.client_cert_pem, &spec.client_key_pem) {
        (Some(cert), Some(key)) => {
            let certs = load_certs(cert)?;
            let key = load_key(key)?;
            b.with_client_auth_cert(certs, key)
                .map_err(|e| e.to_string())
        }
        _ => Ok(b.with_no_client_auth()),
    }
}

/// A verifier that accepts any certificate, for `insecure_skip_verify`. It still
/// checks the handshake signatures against the crypto provider, so the session
/// is encrypted; it just does not authenticate the peer. Development only.
#[derive(Debug)]
struct NoCertVerifier {
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for NoCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Registry and error paths that need neither the network nor the GC heap
    // (none of these construct an `object::String`). The handshake itself is
    // covered end to end by the std/tls examples.

    #[test]
    fn config_new_allocates_and_free_removes() {
        let id = raven_tls_config_new();
        assert!(id > 0, "config id must be a non-zero handle");
        assert!(cfg_registry().lock().unwrap().contains_key(&id));
        raven_tls_config_free(id);
        assert!(!cfg_registry().lock().unwrap().contains_key(&id));
    }

    #[test]
    fn config_setters_tolerate_unknown_ids() {
        // No-ops, must not panic on a stale or never-issued id.
        raven_tls_config_insecure_skip_verify(999_999, true);
        raven_tls_config_free(999_999);
    }

    #[test]
    fn connect_rejects_unreadable_addr() {
        // A null addr fails before any socket work and leaves the failure id 0.
        let id = raven_tls_connect(std::ptr::null(), std::ptr::null(), 0);
        assert_eq!(id, 0);
    }

    #[test]
    fn upgrade_rejects_unreadable_server_name() {
        // A null server_name fails before the net stream is taken, id 0.
        let id = raven_tls_upgrade(999_999, std::ptr::null(), 0);
        assert_eq!(id, 0);
    }

    #[test]
    fn io_on_unknown_stream_id_reports_failure() {
        // write returns the -1 failure sentinel for an unknown stream, without
        // constructing a result String.
        assert_eq!(raven_tls_write(999_999, std::ptr::null()), -1);
        // Timeout setters are no-ops on an unknown id.
        raven_tls_set_read_timeout_ms(999_999, 1000);
        raven_tls_set_write_timeout_ms(999_999, 0);
    }

    fn raven_str(s: &str) -> *mut object::String {
        object::raven_string_from_bytes(s.as_ptr(), s.len())
    }

    fn rust_bytes(s: *mut object::String) -> Vec<u8> {
        let len = object::raven_string_len(s) as usize;
        if len == 0 {
            return Vec::new();
        }
        unsafe { slice::from_raw_parts(object::raven_string_bytes(s), len).to_vec() }
    }

    /// A one-connection TLS server on localhost: it waits for `ping`, answers
    /// `pong`, then holds the connection open without sending until the
    /// client goes away.
    fn serve_once() -> std::net::SocketAddr {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let certs = vec![cert.cert.der().clone()];
        let key = PrivateKeyDer::Pkcs8(cert.signing_key.serialize_der().into());
        let config = rustls::ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            let conn = rustls::ServerConnection::new(Arc::new(config)).unwrap();
            let mut tls = rustls::StreamOwned::new(conn, tcp);
            let mut ping = [0u8; 4];
            tls.read_exact(&mut ping).unwrap();
            assert_eq!(&ping, b"ping");
            tls.write_all(b"pong").unwrap();
            let mut rest = Vec::new();
            let _ = tls.read_to_end(&mut rest);
        });
        addr
    }

    fn connect(addr: std::net::SocketAddr) -> i64 {
        let cfg = raven_tls_config_new();
        raven_tls_config_insecure_skip_verify(cfg, true);
        let id = raven_tls_connect(raven_str(&addr.to_string()), raven_str("localhost"), cfg);
        raven_tls_config_free(cfg);
        assert!(id > 0, "connect failed");
        id
    }

    #[test]
    fn write_proceeds_while_another_thread_is_reading() {
        let id = connect(serve_once());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(rust_bytes(raven_tls_read(id, 4)));
        });
        std::thread::sleep(Duration::from_millis(100));
        // The server answers only after this write, so it must get past the
        // blocked reader.
        assert_eq!(raven_tls_write(id, raven_str("ping")), 4);
        let got = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("read never returned");
        assert_eq!(got, b"pong");
        raven_tls_close(id);
    }

    #[test]
    fn close_wakes_a_blocked_reader() {
        let id = connect(serve_once());
        assert_eq!(raven_tls_write(id, raven_str("ping")), 4);
        assert_eq!(rust_bytes(raven_tls_read(id, 4)), b"pong");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(rust_bytes(raven_tls_read(id, 4)));
        });
        std::thread::sleep(Duration::from_millis(100));
        raven_tls_close(id);
        let got = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("close did not wake the reader");
        assert!(got.is_empty());
    }

    #[test]
    fn server_accepts_a_tls_client() {
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["localhost".to_string()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let dir = std::env::temp_dir().join(format!("raven_tls_server_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cert_path = dir.join("cert.pem");
        let key_path = dir.join("key.pem");
        std::fs::write(&cert_path, cert.pem()).unwrap();
        std::fs::write(&key_path, key.serialize_pem()).unwrap();
        let cfg = raven_tls_server_config(
            raven_str(cert_path.to_str().unwrap()),
            raven_str(key_path.to_str().unwrap()),
        );
        assert!(cfg > 0, "server config failed");

        let listener = crate::raven_net_listen(raven_str("127.0.0.1:0"));
        assert!(listener > 0);
        let addr = rust_bytes(crate::raven_net_local_addr(listener));
        let addr = std::string::String::from_utf8(addr).unwrap();
        let server = std::thread::spawn(move || {
            let tcp = crate::raven_net_accept(listener);
            let tls = raven_tls_accept(tcp, cfg);
            assert!(tls > 0, "accept failed");
            let got = rust_bytes(raven_tls_read(tls, 4));
            assert_eq!(raven_tls_write(tls, raven_str("pong")), 4);
            raven_tls_close(tls);
            got
        });
        let parsed: std::net::SocketAddr = addr.parse().unwrap();
        let id = connect(parsed);
        assert_eq!(raven_tls_write(id, raven_str("ping")), 4);
        assert_eq!(rust_bytes(raven_tls_read(id, 4)), b"pong");
        assert_eq!(server.join().unwrap(), b"ping");
        raven_tls_close(id);
        crate::raven_net_close(listener);
        raven_tls_server_config_free(cfg);
        assert_eq!(raven_tls_accept(1, cfg), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
