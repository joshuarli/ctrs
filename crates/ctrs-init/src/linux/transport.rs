//! How the agent reaches the host. In the VM that is vsock. On a Linux host
//! the agent runs as an ordinary root process beside the daemon (no VM), and
//! the same ports are unix sockets in `CTRS_AGENT_DIR`: the agent listens
//! on `g<port>.sock` and dials the daemon's `h<port>.sock`.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::sync::OnceLock;

use super::sys;

const VMADDR_CID_HOST: u32 = 2;

/// The unix-socket directory when running as a host process.
pub fn host_dir() -> Option<&'static PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| std::env::var_os("CTRS_AGENT_DIR").map(PathBuf::from)).as_ref()
}

/// True when the agent runs on a Linux host rather than as the VM's PID 1.
pub fn is_host_process() -> bool {
    host_dir().is_some()
}

fn unix_addr(path: &std::path::Path) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    // SAFETY: sockaddr_un is plain data; all-zero is valid.
    let mut a: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    a.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str());
    if bytes.len() >= a.sun_path.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("socket path too long: {}", path.display())));
    }
    for (d, s) in a.sun_path.iter_mut().zip(bytes) {
        *d = *s as libc::c_char;
    }
    Ok((a, std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t))
}

/// A non-blocking listener for `port`.
pub fn listen(port: u32) -> io::Result<OwnedFd> {
    // SAFETY: plain socket setup; the fd is owned immediately.
    unsafe {
        if let Some(dir) = host_dir() {
            let path = dir.join(format!("g{port}.sock"));
            let _ = std::fs::remove_file(&path);
            let fd = sys::check(libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) as _, "unix socket")?;
            let sock = OwnedFd::from_raw_fd(fd as RawFd);
            let (a, len) = unix_addr(&path)?;
            sys::check(libc::bind(sock.as_raw_fd(), (&a as *const libc::sockaddr_un).cast(), len) as _, "bind")?;
            sys::check(libc::listen(sock.as_raw_fd(), 128) as _, "listen")?;
            return Ok(sock);
        }
        let fd = sys::check(libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) as _, "vsock socket")?;
        let sock = OwnedFd::from_raw_fd(fd as RawFd);
        // Accepted sockets inherit the listener's stream buffer; bulk
        // host->guest traffic (cp in, published ports) needs the window.
        sys::vsock_stream_buffer(sock.as_raw_fd(), 16 << 20);
        let mut addr: libc::sockaddr_vm = std::mem::zeroed();
        addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
        addr.svm_cid = libc::VMADDR_CID_ANY;
        addr.svm_port = port;
        sys::check(libc::bind(sock.as_raw_fd(), (&addr as *const libc::sockaddr_vm).cast(), std::mem::size_of::<libc::sockaddr_vm>() as u32) as _, "vsock bind")?;
        sys::check(libc::listen(sock.as_raw_fd(), 128) as _, "vsock listen")?;
        Ok(sock)
    }
}

/// A blocking connection to the host's `port`.
pub fn dial(port: u32) -> io::Result<OwnedFd> {
    // SAFETY: plain socket setup and connect; the fd is owned immediately.
    unsafe {
        if let Some(dir) = host_dir() {
            let fd = sys::check(libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) as _, "unix socket")?;
            let sock = OwnedFd::from_raw_fd(fd as RawFd);
            let (a, len) = unix_addr(&dir.join(format!("h{port}.sock")))?;
            sys::check(libc::connect(sock.as_raw_fd(), (&a as *const libc::sockaddr_un).cast(), len) as _, "connect")?;
            return Ok(sock);
        }
        let fd = sys::check(libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) as _, "vsock socket")?;
        let sock = OwnedFd::from_raw_fd(fd as RawFd);
        // Bulk guest→host streams (exec output, cp out) are bounded by the
        // socket buffers on both ends; give them room up front.
        sys::sock_buffers(sock.as_raw_fd(), 4 << 20);
        sys::vsock_stream_buffer(sock.as_raw_fd(), 16 << 20);
        let mut addr: libc::sockaddr_vm = std::mem::zeroed();
        addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
        addr.svm_cid = VMADDR_CID_HOST;
        addr.svm_port = port;
        sys::check(libc::connect(sock.as_raw_fd(), (&addr as *const libc::sockaddr_vm).cast(), std::mem::size_of::<libc::sockaddr_vm>() as u32) as _, "vsock connect")?;
        Ok(sock)
    }
}

/// `SO_VM_SOCKETS_CONNECT_TIMEOUT` (linux/vm_sockets.h, the `_OLD` value,
/// which takes a native `timeval`; libc doesn't name it).
const SO_VM_SOCKETS_CONNECT_TIMEOUT: libc::c_int = 6;

/// Like `dial`, but a connection the host doesn't take within `timeout`
/// fails (vsock waits two seconds by default), for callers in the agent's
/// loop, which nothing else runs in while it waits.
pub fn dial_within(port: u32, timeout: std::time::Duration) -> io::Result<OwnedFd> {
    if host_dir().is_some() {
        return dial(port); // a unix socket: connect never waits
    }
    // SAFETY: plain socket setup and connect; the fd is owned immediately.
    unsafe {
        let fd = sys::check(libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) as _, "vsock socket")?;
        let sock = OwnedFd::from_raw_fd(fd as RawFd);
        // Same bulk buffers `dial` sets: exec output conns are the
        // highest-volume guest→host streams there are.
        sys::sock_buffers(sock.as_raw_fd(), 4 << 20);
        sys::vsock_stream_buffer(sock.as_raw_fd(), 16 << 20);
        let tv = libc::timeval { tv_sec: timeout.as_secs() as _, tv_usec: timeout.subsec_micros() as _ };
        sys::check(
            libc::setsockopt(sock.as_raw_fd(), libc::AF_VSOCK, SO_VM_SOCKETS_CONNECT_TIMEOUT, (&tv as *const libc::timeval).cast(), std::mem::size_of::<libc::timeval>() as u32) as _,
            "vsock connect timeout",
        )?;
        let mut addr: libc::sockaddr_vm = std::mem::zeroed();
        addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
        addr.svm_cid = VMADDR_CID_HOST;
        addr.svm_port = port;
        sys::check(libc::connect(sock.as_raw_fd(), (&addr as *const libc::sockaddr_vm).cast(), std::mem::size_of::<libc::sockaddr_vm>() as u32) as _, "vsock connect")?;
        Ok(sock)
    }
}

/// A host connection whose connect has been started without waiting.
pub struct Dialing {
    pub fd: OwnedFd,
    /// The connect is still in progress: the caller's poll loop finishes it
    /// (`connected`) instead of waiting here.
    pub pending: bool,
}

/// Starts a connection to the host's `port` and returns at once: the
/// agent's accept paths run this from PID 1's poll loop, where waiting on a
/// dial stalls every other relay and the control link (CTRS-204).
pub fn dial_nonblocking(port: u32) -> io::Result<Dialing> {
    if let Some(dir) = host_dir() {
        // A unix socket connects at once; only a full accept queue on the
        // daemon's side leaves it in progress, and it is left to the caller
        // rather than waited on.
        // SAFETY: plain socket setup and connect; the fd is owned immediately.
        unsafe {
            let fd = sys::check(libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) as _, "unix socket")?;
            let sock = OwnedFd::from_raw_fd(fd as RawFd);
            let (a, len) = unix_addr(&dir.join(format!("h{port}.sock")))?;
            let r = libc::connect(sock.as_raw_fd(), (&a as *const libc::sockaddr_un).cast(), len);
            if r != 0 {
                let e = io::Error::last_os_error();
                // A full accept queue on the daemon's side is `EAGAIN`, which
                // only another `connect` finishes; this connection gives up
                // rather than waiting there.
                if e.raw_os_error() != Some(libc::EINPROGRESS) {
                    return Err(e);
                }
                return Ok(Dialing { fd: sock, pending: true });
            }
            return Ok(Dialing { fd: sock, pending: false });
        }
    }
    // SAFETY: socket(2) takes no pointers.
    let fd = sys::check(unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) } as _, "vsock socket")?;
    // SAFETY: `fd` is a fresh descriptor that nothing else owns.
    let sock = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
    sys::sock_buffers(sock.as_raw_fd(), 4 << 20);
    sys::vsock_stream_buffer(sock.as_raw_fd(), 16 << 20);
    // SAFETY: sockaddr_vm is plain data; all-zero is valid.
    let mut addr: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
    addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
    addr.svm_cid = VMADDR_CID_HOST;
    addr.svm_port = port;
    // SAFETY: `addr` is a sockaddr_vm of the stated length, alive for the call.
    let r = unsafe { libc::connect(sock.as_raw_fd(), (&raw const addr).cast(), std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t) };
    if r != 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(e);
        }
    }
    Ok(Dialing { fd: sock, pending: r != 0 })
}

/// The host's own DNS servers, for a host process (no DHCP lease to ask).
/// systemd-resolved's stub (127.0.0.53) is skipped for its upstreams: the
/// agent asks them from the host's namespace, so a loopback address works
/// there, but a container given it would ask itself.
pub fn host_dns() -> Vec<[u8; 4]> {
    resolvers(false)
}

/// The host's own DNS servers, loopback ones included: the agent asks them
/// from the host's namespace, on the machine itself. A host whose
/// /etc/resolv.conf names only 127.0.0.1 (unbound, dnsmasq, a stub) has
/// nothing a container could use, and `host_dns` is then empty.
pub fn host_dns_local() -> Vec<[u8; 4]> {
    resolvers(true)
}

fn resolvers(loopback: bool) -> Vec<[u8; 4]> {
    let parse = |path: &str| -> Vec<[u8; 4]> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.strip_prefix("nameserver"))
            .filter_map(|ip| ip.trim().parse::<std::net::Ipv4Addr>().ok())
            .filter(|ip| loopback || !ip.is_loopback())
            .map(|ip| ip.octets())
            .collect()
    };
    let direct = parse("/etc/resolv.conf");
    if direct.is_empty() { parse("/run/systemd/resolve/resolv.conf") } else { direct }
}

/// The resolvers a host process's embedded DNS server forwards to: those a
/// container may use, or, when the host has none of those (a loopback-only
/// /etc/resolv.conf), the machine's own; and when it has none at all, the
/// public resolver a container's resolv.conf falls back to, so lookups on a
/// user network answer rather than time out.
pub fn upstream(container: &[[u8; 4]], local: &[[u8; 4]]) -> Vec<[u8; 4]> {
    if !container.is_empty() {
        return container.to_vec();
    }
    if !local.is_empty() {
        return local.to_vec();
    }
    vec![[1, 1, 1, 1]]
}

#[cfg(test)]
mod tests {
    use super::upstream;

    #[test]
    fn a_host_without_a_usable_nameserver_still_resolves() {
        // A resolv.conf a container can use: it is used as it stands.
        assert_eq!(upstream(&[[203, 0, 113, 53]], &[[127, 0, 0, 1]]), [[203, 0, 113, 53]]);
        // Only loopback servers (unbound on the machine): the agent asks
        // 127.0.0.1 from the host's own namespace.
        assert_eq!(upstream(&[], &[[127, 0, 0, 1]]), [[127, 0, 0, 1]]);
        // No resolv.conf at all: the public resolver a container's own
        // resolv.conf falls back to, rather than no answer at all.
        assert_eq!(upstream(&[], &[]), [[1, 1, 1, 1]]);
    }
}
