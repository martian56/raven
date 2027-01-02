//! UDP sockets, Unix domain sockets, stream options, and IP address helpers
//! for `std.net`. Sockets live in the same registry as TCP ones, so close,
//! local_addr, and the stream read/write calls work on them unchanged.

use crate::{
    env_name, net_clear_error, net_get, net_get_stream, net_insert, net_set_error, netpoll, object,
    NetStream, Socket,
};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::slice;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

pub(crate) struct NetUdp {
    pub(crate) io: mio::net::UdpSocket,
    pub(crate) entry: Arc<netpoll::IoEntry>,
    read_ms: AtomicI64,
}

fn empty() -> *mut object::String {
    object::raven_string_from_bytes(std::ptr::null(), 0)
}

fn bytes<'a>(s: *const object::String) -> &'a [u8] {
    let ptr = object::raven_string_bytes(s);
    let len = object::raven_string_len(s) as usize;
    if ptr.is_null() || len == 0 {
        return &[];
    }
    // SAFETY: a Raven String holds `len` initialized bytes.
    unsafe { slice::from_raw_parts(ptr, len) }
}

fn text(s: *const object::String, what: &str) -> io::Result<std::string::String> {
    env_name(s).map(str::to_string).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{what} is not valid UTF-8"),
        )
    })
}

fn resolve(addr: &str) -> io::Result<SocketAddr> {
    crate::gc::blocking(|| addr.to_socket_addrs())?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "address resolved to nothing"))
}

fn udp(id: i64) -> io::Result<Arc<NetUdp>> {
    match net_get(id)? {
        Socket::Udp(u) => Ok(u),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "id is not a UDP socket",
        )),
    }
}

fn finish_int(r: io::Result<i64>) -> i64 {
    match r {
        Ok(n) => {
            net_clear_error();
            n
        }
        Err(e) => {
            net_set_error(e.to_string());
            -1
        }
    }
}

/// Bind a UDP socket to `addr` ("host:port") and register it. Returns the id,
/// or 0 with the last error set.
#[no_mangle]
pub extern "C" fn raven_udp_bind(addr: *const object::String) -> i64 {
    let made = text(addr, "addr").and_then(|a| resolve(&a)).and_then(|sa| {
        let mut io = mio::net::UdpSocket::bind(sa)?;
        let entry = netpoll::register(&mut io)?;
        Ok(NetUdp {
            io,
            entry,
            read_ms: AtomicI64::new(0),
        })
    });
    match made {
        Ok(sock) => net_insert(Socket::Udp(Arc::new(sock))),
        Err(e) => {
            net_set_error(e.to_string());
            0
        }
    }
}

/// Fix the peer of a UDP socket, so `send` and `recv` talk to it alone.
/// Returns 1, or 0 with the last error set.
#[no_mangle]
pub extern "C" fn raven_udp_connect(id: i64, addr: *const object::String) -> i64 {
    let r = udp(id).and_then(|u| {
        let sa = resolve(&text(addr, "addr")?)?;
        u.io.connect(sa)?;
        Ok(1)
    });
    finish_int(r).max(0)
}

fn send_with(u: &NetUdp, data: &[u8], to: Option<SocketAddr>) -> io::Result<i64> {
    let n = netpoll::retry(&u.entry, netpoll::Dir::Write, None, || match to {
        Some(sa) => u.io.send_to(data, sa),
        None => u.io.send(data),
    })?;
    Ok(n as i64)
}

/// Send `data` as one datagram to `addr`. Returns the bytes sent, or -1.
#[no_mangle]
pub extern "C" fn raven_udp_send_to(
    id: i64,
    data: *const object::String,
    addr: *const object::String,
) -> i64 {
    finish_int(udp(id).and_then(|u| {
        let sa = resolve(&text(addr, "addr")?)?;
        send_with(&u, bytes(data), Some(sa))
    }))
}

/// Send `data` to the connected peer. Returns the bytes sent, or -1.
#[no_mangle]
pub extern "C" fn raven_udp_send(id: i64, data: *const object::String) -> i64 {
    finish_int(udp(id).and_then(|u| send_with(&u, bytes(data), None)))
}

/// Receive one datagram, cut to `max` bytes. With `with_addr`, the result
/// is the sender's address, a newline, then the payload. On failure the last
/// error is set and the result is empty.
#[no_mangle]
pub extern "C" fn raven_udp_recv(id: i64, max: i64, with_addr: bool) -> *mut object::String {
    if max < 0 {
        net_set_error("read size must be non-negative".to_string());
        return empty();
    }
    let r = udp(id).and_then(|u| {
        let deadline = NetStream::deadline(&u.read_ms);
        // A full-size buffer, cut down afterwards: Windows fails a datagram
        // longer than the buffer where Linux truncates it.
        let mut buf = vec![0u8; 65536];
        let (n, from) = netpoll::retry(&u.entry, netpoll::Dir::Read, deadline, || {
            u.io.recv_from(&mut buf)
        })?;
        let n = n.min(max as usize);
        let mut out = Vec::with_capacity(n + 48);
        if with_addr {
            out.extend_from_slice(from.to_string().as_bytes());
            out.push(b'\n');
        }
        out.extend_from_slice(&buf[..n]);
        Ok(out)
    });
    match r {
        Ok(out) => {
            net_clear_error();
            object::raven_string_from_bytes(out.as_ptr(), out.len())
        }
        Err(e) => {
            net_set_error(e.to_string());
            empty()
        }
    }
}

#[no_mangle]
pub extern "C" fn raven_udp_set_read_timeout_ms(id: i64, ms: i64) {
    match udp(id) {
        Ok(u) => {
            u.read_ms.store(ms.max(0), Ordering::Relaxed);
            net_clear_error();
        }
        Err(e) => net_set_error(e.to_string()),
    }
}

#[no_mangle]
pub extern "C" fn raven_udp_set_broadcast(id: i64, on: bool) -> i64 {
    finish_int(udp(id).and_then(|u| u.io.set_broadcast(on).map(|()| 1))).max(0)
}

/// Turn Nagle's algorithm off (`on`) or back on for a TCP stream.
#[no_mangle]
pub extern "C" fn raven_net_set_nodelay(id: i64, on: bool) -> i64 {
    let r = net_get_stream(id).and_then(|s| match &s.io {
        crate::StreamIo::Tcp(t) => t.set_nodelay(on).map(|()| 1),
        #[cfg(unix)]
        crate::StreamIo::Unix(_) => Ok(1),
    });
    finish_int(r).max(0)
}

#[cfg(unix)]
fn set_keepalive(s: &mio::net::TcpStream, on: bool) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let v: libc::c_int = on.into();
    // SAFETY: a valid socket and a correctly sized option value.
    let rc = unsafe {
        libc::setsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_KEEPALIVE,
            &v as *const libc::c_int as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn set_keepalive(s: &mio::net::TcpStream, on: bool) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    #[link(name = "ws2_32")]
    extern "system" {
        fn setsockopt(s: usize, level: i32, name: i32, value: *const u8, len: i32) -> i32;
    }
    const SOL_SOCKET: i32 = 0xffff;
    const SO_KEEPALIVE: i32 = 8;
    let v: i32 = on.into();
    // SAFETY: a valid socket and a correctly sized option value.
    let rc = unsafe {
        setsockopt(
            s.as_raw_socket() as usize,
            SOL_SOCKET,
            SO_KEEPALIVE,
            &v as *const i32 as *const u8,
            4,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Turn TCP keepalive probes on or off for a stream, with the system's
/// default timing.
#[no_mangle]
pub extern "C" fn raven_net_set_keepalive(id: i64, on: bool) -> i64 {
    let r = net_get_stream(id).and_then(|s| match &s.io {
        crate::StreamIo::Tcp(t) => set_keepalive(t, on).map(|()| 1),
        #[cfg(unix)]
        crate::StreamIo::Unix(_) => Ok(1),
    });
    finish_int(r).max(0)
}

/// Shut down the read side (0), the write side (1), or both (2) of a stream.
#[no_mangle]
pub extern "C" fn raven_net_shutdown(id: i64, how: i64) -> i64 {
    let how = match how {
        0 => std::net::Shutdown::Read,
        1 => std::net::Shutdown::Write,
        _ => std::net::Shutdown::Both,
    };
    finish_int(net_get_stream(id).and_then(|s| s.io.shutdown(how).map(|()| 1))).max(0)
}

// ----- Unix domain sockets -----

#[cfg(unix)]
pub(crate) struct NetUnixListener {
    pub(crate) io: mio::net::UnixListener,
    pub(crate) entry: Arc<netpoll::IoEntry>,
    pub(crate) path: Option<std::path::PathBuf>,
}

#[cfg(unix)]
pub(crate) fn unix_addr_string(a: &std::os::unix::net::SocketAddr) -> std::string::String {
    a.as_pathname()
        .map(|p| p.display().to_string())
        .unwrap_or_default()
}

#[cfg(unix)]
fn unix_connect(path: &str) -> io::Result<Socket> {
    let s = crate::gc::blocking(|| std::os::unix::net::UnixStream::connect(path))?;
    s.set_nonblocking(true)?;
    let io = mio::net::UnixStream::from_std(s);
    Ok(Socket::Stream(Arc::new(NetStream::with_io(
        crate::StreamIo::Unix(io),
    )?)))
}

#[cfg(unix)]
fn unix_listen(path: &str) -> io::Result<Socket> {
    // Absolute, so a later change of directory cannot redirect the cleanup.
    let path = std::path::absolute(path)?;
    let mut io = mio::net::UnixListener::bind(&path)?;
    let entry = match netpoll::register(&mut io) {
        Ok(e) => e,
        Err(e) => {
            let _ = std::fs::remove_file(&path);
            return Err(e);
        }
    };
    Ok(Socket::UnixListener(Arc::new(NetUnixListener {
        io,
        entry,
        path: Some(path),
    })))
}

#[cfg(not(unix))]
fn unsupported() -> io::Result<Socket> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Unix domain sockets are only supported on Linux and other Unix systems",
    ))
}

#[cfg(not(unix))]
fn unix_connect(_path: &str) -> io::Result<Socket> {
    unsupported()
}

#[cfg(not(unix))]
fn unix_listen(_path: &str) -> io::Result<Socket> {
    unsupported()
}

/// Connect to the Unix domain socket at `path`. Returns the stream id, or 0
/// with the last error set (always on Windows).
#[no_mangle]
pub extern "C" fn raven_unix_connect(path: *const object::String) -> i64 {
    match text(path, "path").and_then(|p| unix_connect(&p)) {
        Ok(sock) => net_insert(sock),
        Err(e) => {
            net_set_error(e.to_string());
            0
        }
    }
}

/// Bind a Unix domain socket listener at `path`; closing it removes the file.
/// Returns the listener id, or 0 with the last error set.
#[no_mangle]
pub extern "C" fn raven_unix_listen(path: *const object::String) -> i64 {
    match text(path, "path").and_then(|p| unix_listen(&p)) {
        Ok(sock) => net_insert(sock),
        Err(e) => {
            net_set_error(e.to_string());
            0
        }
    }
}

// ----- IP addresses -----

fn parse_ip(s: *const object::String) -> Option<IpAddr> {
    let t = env_name(s)?.trim();
    let t = t
        .strip_prefix('[')
        .and_then(|r| r.strip_suffix(']'))
        .unwrap_or(t);
    t.parse().ok()
}

/// `s` in canonical form ("::1", "10.0.0.5"), or "" when it is not an IP
/// address.
#[no_mangle]
pub extern "C" fn raven_ip_parse(s: *const object::String) -> *mut object::String {
    match parse_ip(s) {
        Some(ip) => {
            let t = ip.to_string();
            object::raven_string_from_bytes(t.as_ptr(), t.len())
        }
        None => empty(),
    }
}

const IP_V4: i64 = 1;
const IP_V6: i64 = 2;
const IP_LOOPBACK: i64 = 4;
const IP_PRIVATE: i64 = 8;
const IP_MULTICAST: i64 = 16;
const IP_UNSPECIFIED: i64 = 32;
const IP_LINK_LOCAL: i64 = 64;

/// Properties of the address `s` as bit flags (0 when it does not parse):
/// 1 IPv4, 2 IPv6, 4 loopback, 8 private (RFC 1918 or IPv6 unique local),
/// 16 multicast, 32 unspecified, 64 link-local.
#[no_mangle]
pub extern "C" fn raven_ip_flags(s: *const object::String) -> i64 {
    let flag = |on: bool, bit: i64| if on { bit } else { 0 };
    match parse_ip(s) {
        Some(IpAddr::V4(a)) => {
            IP_V4
                | flag(a.is_loopback(), IP_LOOPBACK)
                | flag(a.is_private(), IP_PRIVATE)
                | flag(a.is_multicast(), IP_MULTICAST)
                | flag(a.is_unspecified(), IP_UNSPECIFIED)
                | flag(a.is_link_local(), IP_LINK_LOCAL)
        }
        Some(IpAddr::V6(a)) => {
            let first = a.segments()[0];
            // `::ffff:127.0.0.1` reaches the IPv4 address, so it is as
            // private as that address is.
            let mapped = a.to_ipv4_mapped();
            let v4 = |is: fn(&Ipv4Addr) -> bool| mapped.as_ref().is_some_and(is);
            IP_V6
                | flag(a.is_loopback() || v4(Ipv4Addr::is_loopback), IP_LOOPBACK)
                | flag(
                    first & 0xfe00 == 0xfc00 || v4(Ipv4Addr::is_private),
                    IP_PRIVATE,
                )
                | flag(a.is_multicast() || v4(Ipv4Addr::is_multicast), IP_MULTICAST)
                | flag(
                    a.is_unspecified() || v4(Ipv4Addr::is_unspecified),
                    IP_UNSPECIFIED,
                )
                | flag(
                    first & 0xffc0 == 0xfe80 || v4(Ipv4Addr::is_link_local),
                    IP_LINK_LOCAL,
                )
        }
        None => 0,
    }
}

fn prefix_matches(ip: &[u8], net: &[u8], bits: u32) -> bool {
    let full = (bits / 8) as usize;
    if ip[..full] != net[..full] {
        return false;
    }
    let rest = bits % 8;
    if rest == 0 {
        return true;
    }
    let mask = 0xffu8 << (8 - rest);
    ip[full] & mask == net[full] & mask
}

/// Whether `ip` lies in the network `cidr` ("10.0.0.0/8", "fd00::/8"): 1 or
/// 0, or -1 when either does not parse. An IPv4 address written as IPv6
/// (`::ffff:10.0.0.1`) counts as IPv4 in an IPv4 network; otherwise addresses
/// of different families are never in each other's networks.
#[no_mangle]
pub extern "C" fn raven_ip_in_network(
    ip: *const object::String,
    cidr: *const object::String,
) -> i64 {
    let Some(ip) = parse_ip(ip) else {
        return -1;
    };
    let Some(spec) = env_name(cidr).map(str::trim) else {
        return -1;
    };
    let (net_text, bits_text) = match spec.split_once('/') {
        Some((n, b)) => (n, Some(b)),
        None => (spec, None),
    };
    let Ok(net) = net_text.parse::<IpAddr>() else {
        return -1;
    };
    let width = if net.is_ipv4() { 32 } else { 128 };
    let bits = match bits_text {
        None => width,
        Some(b) => match b.parse::<u32>() {
            Ok(b) if b <= width => b,
            _ => return -1,
        },
    };
    let inside = match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(n)) => prefix_matches(&a.octets(), &n.octets(), bits),
        (IpAddr::V6(a), IpAddr::V6(n)) => prefix_matches(&a.octets(), &n.octets(), bits),
        (IpAddr::V6(a), IpAddr::V4(n)) => a
            .to_ipv4_mapped()
            .is_some_and(|a| prefix_matches(&a.octets(), &n.octets(), bits)),
        _ => false,
    };
    inside as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rs(s: &str) -> *mut object::String {
        object::raven_string_from_bytes(s.as_ptr(), s.len())
    }

    #[test]
    fn mapped_ipv4_counts_as_ipv4() {
        for (ip, bit) in [
            ("::ffff:127.0.0.1", IP_LOOPBACK),
            ("::ffff:10.0.0.1", IP_PRIVATE),
            ("::ffff:169.254.169.254", IP_LINK_LOCAL),
        ] {
            assert_eq!(raven_ip_flags(rs(ip)) & (IP_V6 | bit), IP_V6 | bit, "{ip}");
        }
        assert_eq!(raven_ip_flags(rs("::ffff:8.8.8.8")), IP_V6);
        assert_eq!(
            raven_ip_in_network(rs("::ffff:127.0.0.1"), rs("127.0.0.0/8")),
            1
        );
        assert_eq!(raven_ip_in_network(rs("::1"), rs("127.0.0.0/8")), 0);
    }

    #[test]
    fn networks() {
        assert_eq!(raven_ip_in_network(rs("10.1.2.3"), rs("10.0.0.0/8")), 1);
        assert_eq!(raven_ip_in_network(rs("11.1.2.3"), rs("10.0.0.0/8")), 0);
        assert_eq!(
            raven_ip_in_network(rs("192.168.1.130"), rs("192.168.1.128/25")),
            1
        );
        assert_eq!(
            raven_ip_in_network(rs("192.168.1.127"), rs("192.168.1.128/25")),
            0
        );
        assert_eq!(raven_ip_in_network(rs("fd00::1"), rs("fc00::/7")), 1);
        assert_eq!(raven_ip_in_network(rs("::1"), rs("10.0.0.0/8")), 0);
        assert_eq!(raven_ip_in_network(rs("1.2.3.4"), rs("1.2.3.4")), 1);
        assert_eq!(raven_ip_in_network(rs("1.2.3.4"), rs("1.2.3.0/33")), -1);
        assert_eq!(raven_ip_in_network(rs("1.2.3.4"), rs("1.2.3.4/")), -1);
        assert_eq!(raven_ip_in_network(rs("nope"), rs("1.2.3.0/24")), -1);
    }

    #[test]
    fn flags() {
        assert_eq!(raven_ip_flags(rs("127.0.0.1")), IP_V4 | IP_LOOPBACK);
        assert_eq!(raven_ip_flags(rs("10.0.0.1")), IP_V4 | IP_PRIVATE);
        assert_eq!(raven_ip_flags(rs("[fe80::1]")), IP_V6 | IP_LINK_LOCAL);
        assert_eq!(raven_ip_flags(rs("x")), 0);
    }
}
