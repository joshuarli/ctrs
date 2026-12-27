//! DNS for containers: the guest relays lookups it cannot resolve itself
//! to the Mac's own resolvers, over vsock.
//!
//! Also the relay for container lookups the VM's gateway resolver fails
//! (`serve_relay`): the guest agent sends them here over vsock, and they're
//! asked of the Mac's own resolvers.

use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, UdpSocket};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// How long one resolver gets to answer a relayed lookup.
const RELAY_TRY: Duration = Duration::from_millis(1500);
/// All the resolvers together: the agent stops waiting 4.5 seconds after the
/// client asked it, and comes here after up to one of them.
const RELAY_BUDGET: Duration = Duration::from_millis(3200);
/// How long the agent gets to send its query, and to take the reply.
const RELAY_IO: Duration = Duration::from_secs(5);
/// Relayed lookups at once, as many as the agent itself keeps in flight;
/// more are dropped (the client asks again).
const MAX_RELAYS: usize = 256;
static RELAYS: AtomicUsize = AtomicUsize::new(0);

pub fn serve_relay(stream: ctrs_vmm::VsockStream) {
    if RELAYS.fetch_add(1, Ordering::Relaxed) >= MAX_RELAYS {
        RELAYS.fetch_sub(1, Ordering::Relaxed);
        return;
    }
    let spawned = std::thread::Builder::new().name("ctrs-dns-relay".into()).spawn(move || {
        relay_one(&stream);
        RELAYS.fetch_sub(1, Ordering::Relaxed);
    });
    if spawned.is_err() {
        RELAYS.fetch_sub(1, Ordering::Relaxed);
    }
}

fn relay_one(stream: &ctrs_vmm::VsockStream) {
    let Ok(fd) = stream.fd.try_clone() else { return };
    // A peer that connects and then says nothing doesn't keep a thread.
    // Best effort: without the timeouts the lookup still works.
    if let Err(e) = set_timeouts(fd.as_raw_fd(), RELAY_IO) {
        crate::diag::debug!("DNS relay: no socket timeouts", error = e);
    }
    let mut conn = std::fs::File::from(fd);
    let mut len = [0u8; 2];
    if conn.read_exact(&mut len).is_err() {
        return;
    }
    let mut query = vec![0u8; u16::from_be_bytes(len) as usize];
    if conn.read_exact(&mut query).is_err() || !is_query(&query) {
        return;
    }
    static SAID: AtomicBool = AtomicBool::new(false);
    if !SAID.swap(true, Ordering::Relaxed) {
        crate::diag::warn!("the VM's DNS at its gateway did not answer; container lookups go through the Mac");
    }
    let name = question_name(&query).unwrap_or_default();
    let servers = mac_resolvers(&name, Path::new("/etc/resolv.conf"), Path::new("/etc/resolver"));
    let Some(reply) = relay_query(&query, &servers).or_else(|| ctrs_dns::servfail(&query)) else { return };
    let mut out = Vec::with_capacity(2 + reply.len());
    out.extend_from_slice(&(reply.len().min(u16::MAX as usize) as u16).to_be_bytes());
    out.extend_from_slice(&reply[..reply.len().min(u16::MAX as usize)]);
    let _ = conn.write_all(&out);
}

/// Whether `q` is a standard DNS query with one well-formed question: the
/// only thing the agent sends, and so all that's passed to the Mac's
/// resolvers (some of which listen on the Mac's loopback).
fn is_query(q: &[u8]) -> bool {
    q.len() >= 12
        && q[2] & 0x80 == 0 // QR: a query
        && (q[2] >> 3) & 0x0f == 0 // OPCODE: QUERY
        && u16::from_be_bytes([q[4], q[5]]) == 1
        && q[6..8] == [0, 0] // no answers
        && ctrs_dns::parse_question(q).is_some()
}

fn set_timeouts(fd: std::os::fd::RawFd, t: Duration) -> io::Result<()> {
    let tv = libc::timeval { tv_sec: t.as_secs() as _, tv_usec: t.subsec_micros() as _ };
    let len = std::mem::size_of::<libc::timeval>() as libc::socklen_t;
    for opt in [libc::SO_RCVTIMEO, libc::SO_SNDTIMEO] {
        // SAFETY: a valid timeval for a socket option on a descriptor we hold.
        if unsafe { libc::setsockopt(fd, libc::SOL_SOCKET, opt, (&tv as *const libc::timeval).cast(), len) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// The first answer to `query` from `servers`, tried in order. One that
/// failed or refused it counts only when no other has better.
fn relay_query(query: &[u8], servers: &[SocketAddr]) -> Option<Vec<u8>> {
    let end = Instant::now() + RELAY_BUDGET;
    let mut failure = None;
    for server in servers {
        let until = end.min(Instant::now() + RELAY_TRY);
        let Some(reply) = ask_udp(query, *server, until) else { continue };
        if matches!(reply[3] & 0x0f, 2 | 5) {
            failure.get_or_insert(reply);
        } else if reply[2] & 2 != 0 {
            // Cut short to fit a datagram. The agent takes it whole.
            return ask_tcp(query, *server, end).ok().or(Some(reply));
        } else {
            return Some(reply);
        }
    }
    failure
}

fn is_reply(r: &[u8], query: &[u8]) -> bool {
    r.len() >= 12 && r[..2] == query[..2] && r[2] & 0x80 != 0
}

fn left(until: Instant) -> Option<Duration> {
    until.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
}

fn ask_udp(query: &[u8], server: SocketAddr, until: Instant) -> Option<Vec<u8>> {
    let bind: SocketAddr = if server.is_ipv4() { ([0, 0, 0, 0], 0).into() } else { (std::net::Ipv6Addr::UNSPECIFIED, 0).into() };
    let sock = UdpSocket::bind(bind).ok()?;
    sock.connect(server).ok()?;
    sock.send(query).ok()?;
    let mut buf = vec![0u8; 65_535];
    // Read past stray datagrams until this query's answer or the deadline.
    loop {
        sock.set_read_timeout(Some(left(until)?)).ok()?;
        let n = sock.recv(&mut buf).ok()?;
        if is_reply(&buf[..n], query) {
            return Some(buf[..n].to_vec());
        }
    }
}

fn ask_tcp(query: &[u8], server: SocketAddr, until: Instant) -> io::Result<Vec<u8>> {
    let left = || left(until).ok_or(io::ErrorKind::TimedOut);
    let mut conn = TcpStream::connect_timeout(&server, left()?)?;
    conn.set_write_timeout(Some(left()?))?;
    conn.write_all(&[&(query.len() as u16).to_be_bytes(), query].concat())?;
    let mut reply = Vec::new();
    loop {
        let whole = reply.first_chunk::<2>().map(|len| 2 + usize::from(u16::from_be_bytes(*len)));
        if whole == Some(reply.len()) {
            let reply = reply.split_off(2);
            return if is_reply(&reply, query) { Ok(reply) } else { Err(io::ErrorKind::InvalidData.into()) };
        }
        conn.set_read_timeout(Some(left()?))?;
        let mut buf = [0; 4096];
        let want = (whole.unwrap_or(2) - reply.len()).min(buf.len());
        match conn.read(&mut buf[..want])? {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => reply.extend_from_slice(&buf[..n]),
        }
    }
}

fn question_name(q: &[u8]) -> Option<String> {
    ctrs_dns::parse_question(q).map(|question| question.name)
}

/// Where the Mac would send a lookup for `name`: the servers of the
/// `/etc/resolver/<domain>` file with the longest domain that `name` is in
/// (VPNs and tools such as dnsmasq set these up), else `/etc/resolv.conf`'s,
/// which macOS keeps to its current primary DNS servers. Read on every
/// lookup, so network changes are followed. ctrs's own `ctrs.local` file is
/// skipped: its server answers 127.0.0.1, the Mac's loopback, which means
/// nothing in a container.
fn mac_resolvers(name: &str, resolv_conf: &Path, resolver_dir: &Path) -> Vec<SocketAddr> {
    let mut best: Option<(usize, Vec<SocketAddr>)> = None;
    for entry in std::fs::read_dir(resolver_dir).into_iter().flatten().flatten() {
        let Ok(text) = std::fs::read(entry.path()) else { continue };
        let text = String::from_utf8_lossy(&text);
        let file = entry.file_name().to_string_lossy().to_ascii_lowercase();
        let domain = text
            .lines()
            .find_map(|l| l.trim().strip_prefix("domain").map(|d| d.trim().trim_end_matches('.').to_ascii_lowercase()))
            .filter(|d| !d.is_empty())
            .unwrap_or(file);
        if domain == "ctrs.local" {
            continue;
        }
        let inside = name == domain || name.ends_with(&format!(".{domain}"));
        if !inside || best.as_ref().is_some_and(|(len, _)| *len >= domain.len()) {
            continue;
        }
        let servers = parse_servers(&text);
        if !servers.is_empty() {
            best = Some((domain.len(), servers));
        }
    }
    best.map(|(_, s)| s).unwrap_or_else(|| parse_servers(&String::from_utf8_lossy(&std::fs::read(resolv_conf).unwrap_or_default())))
}

/// `nameserver` lines (and a `port` line) of a resolv.conf-style file.
/// Link-local IPv6 servers, which need an interface named, are skipped.
fn parse_servers(text: &str) -> Vec<SocketAddr> {
    let field = |key: &'static str| text.lines().filter_map(move |l| l.trim().strip_prefix(key).filter(|v| v.starts_with([' ', '\t'])).map(str::trim));
    let port = field("port").find_map(|p| p.parse::<u16>().ok()).unwrap_or(53);
    field("nameserver").filter_map(|ip| ip.parse::<IpAddr>().ok()).map(|ip| SocketAddr::new(ip, port)).collect()
}

#[cfg(test)]
mod tests {
    use std::net::UdpSocket;

    fn query(name: &str, qtype: u16) -> Vec<u8> {
        let mut q = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        for l in name.split('.') {
            q.push(l.len() as u8);
            q.extend_from_slice(l.as_bytes());
        }
        q.push(0);
        q.extend_from_slice(&qtype.to_be_bytes());
        q.extend_from_slice(&[0, 1]);
        q
    }

    #[test]
    fn relayed_lookups_go_where_the_mac_would_send_them() {
        let dir = std::env::temp_dir().join(format!("ctrs-dns-test-{}", std::process::id()));
        let resolvers = dir.join("resolver");
        std::fs::create_dir_all(&resolvers).unwrap();
        let conf = dir.join("resolv.conf");
        std::fs::write(&conf, b"# macOS, r\xe9seau\nsearch home\nnameserver 192.168.1.1\nnameserver fe80::1%en0\nnameserver 2001:db8::53\n").unwrap();
        std::fs::write(resolvers.join("corp.example"), b"# r\xe9seau\nnameserver 10.0.0.53\n").unwrap();
        std::fs::write(resolvers.join("eu.corp.example"), "nameserver 10.1.0.53\nport 5353\n").unwrap();
        std::fs::write(resolvers.join("ctrs.local"), "nameserver 127.0.0.1\nport 53535\n").unwrap();
        let r = |name: &str| super::mac_resolvers(name, &conf, &resolvers).iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(r("registry-1.docker.io"), ["192.168.1.1:53", "[2001:db8::53]:53"]);
        assert_eq!(r("git.corp.example"), ["10.0.0.53:53"]);
        assert_eq!(r("corp.example"), ["10.0.0.53:53"]);
        assert_eq!(r("db.eu.corp.example"), ["10.1.0.53:5353"], "the longest domain wins");
        assert_eq!(r("notcorp.example"), ["192.168.1.1:53", "[2001:db8::53]:53"]);
        assert_eq!(r("web.ctrs.local"), ["192.168.1.1:53", "[2001:db8::53]:53"], "ctrs's own resolver is the Mac's loopback");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_relayed_lookup_takes_the_first_resolver_that_answers() {
        let up = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = up.local_addr().unwrap();
        let resolver = std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            let (n, from) = up.recv_from(&mut buf).unwrap();
            // A stray datagram first, then the answer.
            up.send_to(&[9; 12], from).unwrap();
            buf[2] |= 0x80;
            up.send_to(&buf[..n], from).unwrap();
        });
        // A closed port first: refused, then the next one is asked.
        let closed = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let q = query("registry-1.docker.io", 1);
        let r = super::relay_query(&q, &[closed, addr]).expect("answered");
        resolver.join().unwrap();
        assert_eq!((&r[..2], r[2] & 0x80, &r[12..]), (&q[..2], 0x80, &q[12..]));
        assert_eq!(super::question_name(&q).as_deref(), Some("registry-1.docker.io"));
    }

    /// The first resolver of a list often is a router or a VPN's that knows
    /// only some names, and an answer too long for a datagram comes over TCP.
    #[test]
    fn a_resolver_that_fails_is_passed_over_and_a_cut_answer_is_asked_for_whole() {
        use std::io::{Read as _, Write as _};
        let resolver = |rcode: u8, cut: bool| {
            // The same port for both; another test may hold one of them.
            let (udp, tcp) = std::iter::repeat_with(|| UdpSocket::bind("127.0.0.1:0").unwrap())
                .find_map(|u| std::net::TcpListener::bind(u.local_addr().unwrap()).ok().map(|t| (u, t)))
                .unwrap();
            let addr = udp.local_addr().unwrap();
            std::thread::spawn(move || {
                let mut buf = [0u8; 512];
                while let Ok((n, from)) = udp.recv_from(&mut buf) {
                    buf[2] |= 0x80 | if cut { 2 } else { 0 };
                    buf[3] = rcode;
                    udp.send_to(&buf[..n], from).unwrap();
                }
            });
            std::thread::spawn(move || {
                for conn in tcp.incoming() {
                    let mut conn = conn.unwrap();
                    let mut buf = [0u8; 512];
                    let n = conn.read(&mut buf).unwrap();
                    buf[4] |= 0x80;
                    let whole = [&buf[2..n], &[7; 3000]].concat();
                    conn.write_all(&(whole.len() as u16).to_be_bytes()).unwrap();
                    for part in whole.chunks(1000) {
                        conn.write_all(part).unwrap();
                    }
                }
            });
            addr
        };
        let (fails, refuses, good, cuts) = (resolver(2, false), resolver(5, false), resolver(3, false), resolver(0, true));
        let q = query("registry-1.docker.io", 1);
        let code = |servers: &[std::net::SocketAddr]| super::relay_query(&q, servers).unwrap()[3];
        assert_eq!(code(&[fails, refuses, good]), 3, "no such name is an answer");
        assert_eq!(code(&[refuses, fails]), 5, "the first failure when all fail");
        let whole = super::relay_query(&q, &[fails, cuts, good]).unwrap();
        assert_eq!((whole.len(), whole[2] & 2), (q.len() + 3000, 0));
    }

    #[test]
    fn only_standard_queries_are_relayed() {
        let q = query("registry-1.docker.io", 1);
        assert!(super::is_query(&q));
        let mut extended = query("Registry-1.Docker.IO", 65280);
        extended[11] = 1;
        extended.extend_from_slice(&[0, 0, 41, 4, 208, 0, 0, 0, 0, 0, 0]);
        assert!(super::is_query(&extended));
        assert_eq!(super::question_name(&extended).as_deref(), Some("registry-1.docker.io"));
        let mut reply = q.clone();
        reply[2] |= 0x80;
        assert!(!super::is_query(&reply), "a response");
        let mut update = q.clone();
        update[2] = 5 << 3;
        assert!(!super::is_query(&update), "an UPDATE");
        let mut two = q.clone();
        two[5] = 2;
        assert!(!super::is_query(&two), "two questions");
        assert!(!super::is_query(&q[..q.len() - 1]), "cut short");
        assert!(!super::is_query(&[0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0xc0, 12, 0, 1, 0, 1]), "a compression pointer");
        assert!(!super::is_query(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n"), "not DNS at all");
    }

    #[test]
    fn servfail_keeps_the_id_and_question() {
        let q = query("example.com", 1);
        let r = ctrs_dns::servfail(&q).unwrap();
        assert_eq!((&r[..2], r[2] & 0x80, r[3] & 0x0f), (&q[..2], 0x80, 2));
        assert_eq!((&r[4..12], &r[12..]), (&[0, 1, 0, 0, 0, 0, 0, 0][..], &q[12..]));
        assert_eq!(ctrs_dns::servfail(&[0x12, 0x34, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap()[3], 0x82);
        let mut extended = query("MiXeD.example", 65280);
        let question_end = extended.len();
        extended[11] = 1;
        extended.extend_from_slice(&[0, 0, 41, 4, 208, 0, 0, 0, 0, 0, 0]);
        let r = ctrs_dns::servfail(&extended).unwrap();
        assert_eq!(&r[12..], &extended[12..question_end]);
        assert_eq!(&r[10..12], &[0, 0]);
    }
}
