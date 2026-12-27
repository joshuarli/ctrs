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

/// What a resolv.conf says, as its text has it.
#[derive(Debug, Default)]
struct ResolvConf {
    text: String,
    servers: Vec<String>,
    search: Vec<String>,
    options: Vec<String>,
}

impl ResolvConf {
    fn parse(text: String) -> Self {
        let (mut servers, mut search, mut options) = (Vec::new(), Vec::new(), Vec::new());
        for line in text.lines() {
            let mut fields = line.split_whitespace();
            match fields.next() {
                Some("nameserver") => servers.extend(fields.next().map(str::to_owned)),
                // The last of these counts, as in libc.
                Some("search" | "domain") => search = fields.map(str::to_owned).collect(),
                Some("options") => options.extend(fields.map(str::to_owned)),
                _ => {}
            }
        }
        ResolvConf { text, servers, search, options }
    }

    fn v4(&self, loopback: bool) -> Vec<[u8; 4]> {
        self.servers.iter().filter_map(|s| s.parse::<std::net::Ipv4Addr>().ok()).filter(|ip| loopback || !ip.is_loopback()).map(|ip| ip.octets()).collect()
    }
}

/// The DNS settings of a host process's machine, which has no DHCP lease of
/// its own to ask. Read again when they change: an engine that started before
/// the network was up gave every container a public resolver until its own
/// next start, and one on a laptop the resolver of the last network.
#[derive(Debug, Default)]
pub struct HostDns {
    seen: Option<[Option<(u64, u64, i64, i64, u64)>; 2]>,
    /// /etc/resolv.conf.
    own: ResolvConf,
    /// The settings a container gets.
    given: ResolvConf,
    /// The nameservers a container could use. systemd-resolved's stub
    /// (127.0.0.53) is skipped for its upstreams: the agent asks them from
    /// the host's namespace, so a loopback address works there, but a
    /// container given it would ask itself.
    pub servers: Vec<[u8; 4]>,
}

impl HostDns {
    /// Reads the files if one of them is not as it was; whether so.
    pub fn refresh(&mut self) -> bool {
        self.refresh_from(["/etc/resolv.conf", "/run/systemd/resolve/resolv.conf"])
    }

    fn refresh_from(&mut self, paths: [&str; 2]) -> bool {
        use std::os::unix::fs::MetadataExt;
        let now = paths.map(|p| std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino(), m.mtime(), m.mtime_nsec(), m.size())));
        if self.seen == Some(now) {
            return false;
        }
        let read = |path| ResolvConf::parse(sys::read_text(path).unwrap_or_default());
        self.own = read(paths[0]);
        let direct = !self.own.v4(false).is_empty();
        self.given = read(paths[if direct { 0 } else { 1 }]);
        if self.given.servers.is_empty() {
            self.given = read(paths[0]);
        }
        self.servers = self.given.v4(false);
        self.seen = Some(now);
        true
    }

    /// The nameservers that the agent can ask from the host's namespace. A
    /// host whose /etc/resolv.conf names only 127.0.0.1 (unbound, dnsmasq, a
    /// stub) has nothing a container could use, and `servers` is empty.
    pub fn upstream(&self) -> Vec<[u8; 4]> {
        upstream(&self.servers, &self.own.v4(true))
    }

    /// The search domains and options that a container inherits.
    pub fn inherited(&self) -> (&[String], &[String]) {
        (&self.given.search, &self.given.options)
    }

    /// The resolv.conf of a container on the host's network, which is the
    /// host's own: every nameserver of it can be reached from there. With
    /// what the container names itself in the place of its part.
    pub fn on_host_network(&self, servers: &[&str], search: Option<&[&str]>, options: &[&str]) -> String {
        if servers.is_empty() && search.is_none() && options.is_empty() {
            return self.own.text.clone();
        }
        fn or<'a>(given: &[&'a str], own: &'a [String]) -> Vec<&'a str> {
            if given.is_empty() { own.iter().map(String::as_str).collect() } else { given.to_vec() }
        }
        let search = search.map_or_else(|| or(&[], &self.own.search), <[&str]>::to_vec);
        resolv_conf(&or(servers, &self.own.servers), &search, &or(options, &self.own.options))
    }
}

/// The text of a resolv.conf.
pub fn resolv_conf(servers: &[&str], search: &[&str], options: &[&str]) -> String {
    let mut text: String = servers.iter().map(|s| format!("nameserver {s}\n")).collect();
    for (what, values) in [("search", search), ("options", options)] {
        if !values.is_empty() {
            text.push_str(&format!("{what} {}\n", values.join(" ")));
        }
    }
    text
}

/// The resolvers a host process's embedded DNS server forwards to: those a
/// container may use, or, when the host has none of those (a loopback-only
/// /etc/resolv.conf), the machine's own; and when it has none at all, the
/// public resolver a container's resolv.conf falls back to, so lookups on a
/// user network answer rather than time out.
fn upstream(container: &[[u8; 4]], local: &[[u8; 4]]) -> Vec<[u8; 4]> {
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
    use super::{HostDns, upstream};

    /// The host's file was read once, when the engine started.
    #[test]
    fn the_hosts_dns_settings_are_read_again_when_they_change() {
        let dir = std::env::temp_dir().join(format!("ctrs-host-dns-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (own, stub) = (dir.join("resolv.conf"), dir.join("systemd"));
        let paths = [own.to_str().unwrap(), stub.to_str().unwrap()];
        let mut dns = HostDns::default();
        assert!(dns.refresh_from(paths) && !dns.refresh_from(paths));
        assert_eq!((&dns.servers[..], dns.upstream()), (&[][..], vec![[1, 1, 1, 1]]));
        // One old letter in a comment, and containers asked a public resolver.
        std::fs::write(&own, b"# r\xe9seau\nnameserver 10.0.0.52\n").unwrap();
        assert!(dns.refresh_from(paths));
        assert_eq!(dns.servers, [[10, 0, 0, 52]]);
        std::fs::write(&own, "# up\nsearch old.example\nsearch tail.example corp.example\nnameserver\t10.0.0.53\nnameserver fd00::53\noptions ndots:2 timeout:1\n").unwrap();
        assert!(dns.refresh_from(paths) && !dns.refresh_from(paths));
        assert_eq!(dns.servers, [[10, 0, 0, 53]]);
        assert_eq!(dns.inherited().0, ["tail.example", "corp.example"]);
        // On the host's network its file as it stands, or with a part replaced.
        assert!(dns.on_host_network(&[], None, &[]).starts_with("# up\n"));
        assert_eq!(dns.on_host_network(&[], Some(&[]), &[]), "nameserver 10.0.0.53\nnameserver fd00::53\noptions ndots:2 timeout:1\n");
        assert_eq!(dns.on_host_network(&["9.9.9.9"], None, &["ndots:1"]), "nameserver 9.9.9.9\nsearch tail.example corp.example\noptions ndots:1\n");
        // systemd-resolved's stub: a container gets what the stub asks.
        std::fs::write(&own, "nameserver 127.0.0.53\nsearch lan.example\noptions edns0\n").unwrap();
        std::fs::write(&stub, "nameserver 10.0.0.54\nsearch lan.example\n").unwrap();
        assert!(dns.refresh_from(paths));
        assert_eq!((dns.servers.clone(), dns.upstream(), dns.inherited().1.len()), (vec![[10, 0, 0, 54]], vec![[10, 0, 0, 54]], 0));
        assert!(dns.on_host_network(&[], None, &[]).contains("127.0.0.53"));
        // Only the machine's own: the agent asks it, a container can't.
        std::fs::remove_file(&stub).unwrap();
        assert!(dns.refresh_from(paths));
        assert_eq!((&dns.servers[..], dns.upstream()), (&[][..], vec![[127, 0, 0, 53]]));
        assert_eq!(dns.inherited().0, ["lan.example"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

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
