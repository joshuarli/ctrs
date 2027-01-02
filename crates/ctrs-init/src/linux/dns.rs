//! The embedded DNS server for user-defined networks, as Docker has: at
//! 127.0.0.11:53 inside each container's network namespace (what its
//! resolv.conf names, as with Docker), and on each bridge's gateway address,
//! port 53, over UDP and TCP. Container names and aliases on the container's
//! networks, with or without `.<network>` after them, resolve to their
//! addresses (A, and AAAA on an IPv6 network) and those back to the names
//! (PTR); everything else is forwarded to the VM's upstream resolvers (or the
//! container's own `--dns` servers) and the answer relayed back. The
//! 127.0.0.11 sockets are opened in the container's namespace by this agent,
//! so no process runs in there. They, and those of a Linux host's gateways,
//! are on ports of their own that nf_tables leads port 53 to, which is left
//! to whoever serves DNS there.
//!
//! The upstreams are asked in their order, each after the one before has
//! failed or left the query unanswered for `FALLBACK_AFTER`, and the first
//! good answer counts, from whichever. When none has one the client is told
//! so (SERVFAIL), as by Docker's. A container that has only `--internal`
//! networks gets nothing from outside: a lookup is a message to whoever
//! answers for the name.
//!
//! In the VM the upstream is the Mac's resolver for the NAT network, at its
//! gateway (192.168.64.1). macOS doesn't always answer there: after a
//! network change, sleep or a VPN, lookups are refused or go unanswered
//! while the Mac itself resolves fine. So the last upstream there is the ctrs
//! daemon on the Mac, over vsock, which asks the Mac's own resolvers
//! (crates/ctrs/src/daemon/dns.rs). A container's own `--dns` servers are
//! never second-guessed.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read};
use std::net::IpAddr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

use super::sys;

const TTL: u32 = 600;
/// Names every container's /etc/hosts has for the host. They're answered here
/// too, as Docker Desktop's DNS does, for what reads DNS rather than
/// /etc/hosts: a kind or k3s node's CoreDNS forwards its pods' lookups here.
const HOST_NAMES: &[&str] = &["host.docker.internal", "host.ctrs.internal", "gateway.docker.internal"];
/// Forwarded queries not answered within this have failed. Resolver libraries
/// wait five seconds, and would ask again rather than hear of it.
const FORWARD_TIMEOUT: Duration = Duration::from_millis(4500);
/// At most this many upstreams for a query, as many as Docker's asks.
const MAX_UPSTREAMS: usize = 3;
/// The longest query taken, and the longest message there is.
const MAX_QUERY: usize = 4096;
const MAX_MESSAGE: usize = 65_535;
/// TCP connections to one server, and how long one may do nothing.
const MAX_CONNS: usize = 64;
const CONN_IDLE: Duration = Duration::from_secs(10);
/// At most this many forwarded queries in flight (each has a socket of its
/// own); more are dropped, and the client asks again.
const MAX_PENDING: usize = 256;
/// At most this many of them from one container (or one address on a
/// bridge), so a container flooding lookups can't take DNS from the rest.
const MAX_PER_CLIENT: usize = 64;
/// How long the agent's loop may wait for the host to take a relayed
/// lookup's connection.
const RELAY_CONNECT: Duration = Duration::from_millis(250);
/// After the host failed to take one, lookups aren't relayed for this long:
/// each would stall the loop for `RELAY_CONNECT` again.
const RELAY_BACKOFF: Duration = Duration::from_secs(5);
/// A lookup an upstream hasn't answered within this goes to the next one
/// too. Most answers take milliseconds; a slow recursive one still counts if
/// it comes first.
const FALLBACK_AFTER: Duration = Duration::from_secs(1);

/// Docker's embedded DNS address, inside each container.
pub const EMBEDDED: [u8; 4] = [127, 0, 0, 11];

struct Server {
    /// The networks whose names it answers: a gateway's one, or every
    /// network of the container it is in, each with whether it leads out of
    /// this machine. Names from elsewhere are looked up for a server that
    /// has one that does.
    bridges: Vec<(String, bool)>,
    sock: OwnedFd,
    /// The same port over TCP, for the answers too long for a datagram.
    tcp: OwnedFd,
    place: Place,
}

/// Where a [`Server`] answers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    /// On a bridge, at its gateway's address.
    Gateway([u8; 4]),
    /// In a container's namespace: its PID, and the address its queries
    /// count for. Every query there comes from 127.0.0.1.
    Container(i32, [u8; 4]),
}

impl Server {
    fn is_in(&self, pid: i32) -> bool {
        matches!(self.place, Place::Container(p, _) if p == pid)
    }

    fn has(&self, bridge: &str) -> bool {
        self.bridges.iter().any(|(b, _)| b == bridge)
    }

    /// Whether names from outside may be asked for from this machine: not
    /// for a container that has only `--internal` networks, whose lookups
    /// would carry out what the network keeps in.
    fn external(&self) -> bool {
        self.bridges.iter().any(|(_, external)| *external)
    }
}

/// Who asked, and so where the answer goes.
#[derive(Clone, Copy)]
enum Client {
    /// Over UDP from this address, for an answer of at most so many bytes.
    Udp(libc::sockaddr_in, usize),
    /// On the TCP connection with this number.
    Tcp(u64),
}

/// A client's TCP connection: `u16 len | message` each way.
struct Conn {
    number: u64,
    sock: OwnedFd,
    server: RawFd,
    peer: [u8; 4],
    input: Vec<u8>,
    out: Vec<u8>,
    /// It sends no more queries.
    ended: bool,
    used: Instant,
}

/// Somebody a forwarded query can go to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Upstream {
    /// A resolver, asked over what the client asked over.
    Resolver([u8; 4]),
    /// The host, which asks its own resolvers (in the VM).
    Host,
}

/// A forwarded query on its way to one [`Upstream`].
struct Asked {
    /// Its own socket, connected to the resolver: a fresh source port for
    /// every query, as Docker's embedded DNS does, so one lost or blocked
    /// flow doesn't take the resolver away from every later query, and an
    /// answer has to guess the port as well as the ID. Or the vsock stream
    /// to the host.
    sock: OwnedFd,
    /// Over TCP, or to the host: what is still to send, and the reply's
    /// bytes so far, `u16 len | reply`.
    stream: Option<(Vec<u8>, Vec<u8>)>,
}

struct Pending {
    /// The upstreams that haven't answered: a slow one may still be the first.
    asked: Vec<Asked>,
    /// Those to ask when none has answered by `next_at`, or all have failed.
    next: VecDeque<Upstream>,
    next_at: Instant,
    /// The process in whose network namespace to ask, not this one.
    from: Option<i32>,
    /// The ID it goes out with.
    our: u16,
    /// Who asked, for `MAX_PER_CLIENT`: the container's address.
    key: [u8; 4],
    /// The server's socket the query came in on.
    server: RawFd,
    client: Client,
    id: u16,
    question: Vec<u8>,
    sent: Instant,
    /// The query as sent (with `our` ID).
    query: Vec<u8>,
    /// What an upstream that failed said, for when all of them do.
    failure: Option<Vec<u8>>,
}

/// One name's IPv6 addresses, each with its container's IPv4 address.
type Owned6 = Vec<([u8; 4], [u8; 16])>;

#[derive(Default)]
pub struct Dns {
    servers: Vec<Server>,
    conns: Vec<Conn>,
    conn_count: u64,
    /// bridge → name (lowercase) → addresses.
    names: HashMap<String, HashMap<String, Vec<[u8; 4]>>>,
    /// bridge → name → (the container's IPv4 address there, its IPv6 one):
    /// the IPv4 address is what `unregister` names the container by.
    names6: HashMap<String, HashMap<String, Owned6>>,
    /// bridge → each address, with its container's IPv4 one and first name:
    /// what a reverse lookup is answered with.
    reverse: HashMap<String, Vec<([u8; 4], IpAddr, String)>>,
    /// bridge → its network's name.
    networks: HashMap<String, String>,
    /// The links of a container's endpoint: its PID, the network's bridge,
    /// and each other name (lowercase) with the one it stands for. Only that
    /// container finds anything by them, as with Docker.
    links: Vec<(i32, String, HashMap<String, String>)>,
    /// Container address → its `--dns` servers, used instead of the VM's.
    clients: HashMap<[u8; 4], Vec<[u8; 4]>>,
    /// The same by container PID, for the servers in containers: one may
    /// leave the network that it had its address on.
    own: HashMap<i32, Vec<[u8; 4]>>,
    pending: Vec<Pending>,
    /// Lookups the VM's resolver fails go through the host (in the VM; a
    /// Linux host's agent asks the host's resolvers itself).
    pub relay: bool,
    /// A Linux host's own resolvers, asked from the host's namespace when
    /// the container-facing list (`host_dns`) has nothing a container could
    /// use, as on a machine whose /etc/resolv.conf names only 127.0.0.1.
    /// Empty in the VM, where the lease's resolver answers.
    pub host_upstream: Vec<[u8; 4]>,
    /// The host didn't take a relayed lookup: none are tried until then.
    relay_down_until: Option<Instant>,
}

fn socket(kind: libc::c_int) -> io::Result<OwnedFd> {
    // SAFETY: plain socket creation; owned immediately.
    let fd = sys::check(
        unsafe { libc::socket(libc::AF_INET, kind | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) } as _,
        "dns socket",
    )?;
    // SAFETY: `fd` is fresh and ours.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

fn sockaddr(ip: [u8; 4], port: u16) -> libc::sockaddr_in {
    // SAFETY: sockaddr_in is plain data; all-zero is valid.
    let mut a: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    a.sin_family = libc::AF_INET as libc::sa_family_t;
    a.sin_port = port.to_be();
    a.sin_addr.s_addr = u32::from_ne_bytes(ip);
    a
}

fn send_to(fd: RawFd, data: &[u8], to: &libc::sockaddr_in) {
    // SAFETY: sending a buffer we own to a valid sockaddr_in.
    unsafe {
        libc::sendto(
            fd,
            data.as_ptr().cast(),
            data.len(),
            0,
            (to as *const libc::sockaddr_in).cast(),
            std::mem::size_of::<libc::sockaddr_in>() as u32,
        )
    };
}

impl Dns {
    /// Starts answering on a bridge's gateway address (once per bridge).
    /// `external`: the network leads out of this machine.
    ///
    /// Only what comes in by the bridge is answered: the address is this
    /// machine's, and others on its network could reach it there too. On a
    /// Linux host port 53 is left alone, as a DNS server of its own may have
    /// it, or be published by a container: the firewall leads the bridge's
    /// queries to a port of ours (`net::redirect_dns`).
    pub fn serve(&mut self, bridge: &str, gateway: [u8; 4], external: bool) -> io::Result<()> {
        if self.servers.iter().any(|s| s.place == Place::Gateway(gateway) && s.has(bridge)) {
            return Ok(());
        }
        // A network's bridge name used again, with another subnet.
        self.servers.retain(|s| !(matches!(s.place, Place::Gateway(_)) && s.has(bridge)));
        self.forget_unserved();
        let (sock, tcp) = bound(gateway, if self.relay { 53 } else { 0 }, Some(bridge))?;
        if !self.relay {
            super::net::redirect_dns(bridge, gateway, port_of(&sock)?, port_of(&tcp)?)?;
        }
        self.servers.push(Server { bridges: vec![(bridge.to_owned(), external)], sock, tcp, place: Place::Gateway(gateway) });
        Ok(())
    }

    /// Starts answering at 127.0.0.11:53 in container `pid`'s network
    /// namespace `netns` (lo up) for the names on `bridge`, or adds `bridge`
    /// to the networks its server answers for. `owner` is the address its
    /// queries count for, `external` as for [`Dns::serve`].
    ///
    /// The sockets are on other ports there, and the namespace's firewall
    /// leads port 53 to them, as Docker's does: a DNS server in the container
    /// could not take port 53 of every address beside them.
    pub fn serve_in(&mut self, netns: &std::fs::File, pid: i32, owner: [u8; 4], bridge: &str, external: bool) -> io::Result<()> {
        if let Some(s) = self.servers.iter_mut().find(|s| s.is_in(pid)) {
            if !s.has(bridge) {
                s.bridges.push((bridge.to_owned(), external));
            }
            return Ok(());
        }
        let (sock, tcp) = super::netlink::in_netns(netns, || bound(EMBEDDED, 0, None))?;
        super::netlink::install_embedded_dns(netns, EMBEDDED, port_of(&sock)?, port_of(&tcp)?)?;
        self.servers.push(Server { bridges: vec![(bridge.to_owned(), external)], sock, tcp, place: Place::Container(pid, owner) });
        Ok(())
    }

    /// The links of container `pid` on `bridge`, each `name:alias`.
    pub fn link<'a>(&mut self, pid: i32, bridge: &str, links: impl Iterator<Item = &'a str>) {
        let links: HashMap<_, _> = links.filter_map(|l| l.split_once(':')).map(|(name, alias)| (alias.to_ascii_lowercase(), name.to_ascii_lowercase())).collect();
        if !links.is_empty() {
            self.links.push((pid, bridge.to_owned(), links));
        }
    }

    /// Container `pid` left `bridge` (`network disconnect`).
    pub fn leave(&mut self, pid: i32, bridge: &str) {
        self.links.retain(|(p, b, _)| (*p, b.as_str()) != (pid, bridge));
        for s in self.servers.iter_mut().filter(|s| s.is_in(pid)) {
            s.bridges.retain(|(b, _)| b != bridge);
        }
    }

    /// Container `pid` is gone: its 127.0.0.11 server goes.
    pub fn drop_container(&mut self, pid: i32) {
        self.servers.retain(|s| !s.is_in(pid));
        self.own.remove(&pid);
        self.links.retain(|(p, ..)| *p != pid);
        self.forget_unserved();
    }

    /// Forwarded queries and connections whose server is gone go too, so a
    /// reused descriptor never gets another server's answers.
    fn forget_unserved(&mut self) {
        let servers = &self.servers;
        let there = |fd: RawFd| servers.iter().any(|s| s.sock.as_raw_fd() == fd);
        self.pending.retain(|p| there(p.server));
        self.conns.retain(|c| there(c.server));
    }

    /// The name of the network that `bridge` is for: its containers are
    /// found by `<name>.<network>` too, and reverse lookups say so.
    pub fn network(&mut self, bridge: &str, name: &str) {
        self.networks.insert(bridge.to_owned(), name.to_ascii_lowercase());
    }

    pub fn register(&mut self, bridge: &str, names: impl Iterator<Item = impl AsRef<str>>, ip: [u8; 4]) {
        let table = self.names.entry(bridge.to_owned()).or_default();
        let mut first = None;
        for n in names {
            first.get_or_insert_with(|| n.as_ref().to_owned());
            let list = table.entry(n.as_ref().to_ascii_lowercase()).or_default();
            if !list.contains(&ip) {
                list.push(ip);
            }
        }
        self.register_reverse(bridge, ip, IpAddr::from(ip), first);
    }

    /// The IPv6 address of the container that has `owner` on this network.
    pub fn register6(&mut self, bridge: &str, names: impl Iterator<Item = impl AsRef<str>>, owner: [u8; 4], ip: [u8; 16]) {
        let table = self.names6.entry(bridge.to_owned()).or_default();
        let mut first = None;
        for n in names {
            first.get_or_insert_with(|| n.as_ref().to_owned());
            let list = table.entry(n.as_ref().to_ascii_lowercase()).or_default();
            if !list.contains(&(owner, ip)) {
                list.push((owner, ip));
            }
        }
        self.register_reverse(bridge, owner, IpAddr::from(ip), first);
    }

    fn register_reverse(&mut self, bridge: &str, owner: [u8; 4], ip: IpAddr, name: Option<String>) {
        let Some(name) = name else { return };
        let list = self.reverse.entry(bridge.to_owned()).or_default();
        list.retain(|(_, at, _)| *at != ip);
        list.push((owner, ip, name));
    }

    /// A removed network's bridge: its server and names go.
    pub fn forget_bridge(&mut self, bridge: &str) {
        self.servers.retain(|s| !(matches!(s.place, Place::Gateway(_)) && s.has(bridge)));
        for s in &mut self.servers {
            s.bridges.retain(|(b, _)| b != bridge);
        }
        self.names.remove(bridge);
        self.names6.remove(bridge);
        self.reverse.remove(bridge);
        self.networks.remove(bridge);
        self.forget_unserved();
    }

    /// Where queries from `client`, the container `pid`, that no container
    /// name answers go; empty means the VM's resolvers.
    pub fn set_upstream(&mut self, client: [u8; 4], pid: i32, servers: Vec<[u8; 4]>) {
        if servers.is_empty() {
            self.clients.remove(&client);
            self.own.remove(&pid);
        } else {
            self.clients.insert(client, servers.clone());
            self.own.insert(pid, servers);
        }
    }

    /// The container that has `ip` on `bridge` has these names from now on.
    /// One that is gone gets none.
    pub fn rename(&mut self, bridge: &str, names: &[&str], ip: [u8; 4]) {
        if !self.names.get(bridge).is_some_and(|table| table.values().any(|list| list.contains(&ip))) {
            return;
        }
        let ip6 = self.names6.get(bridge).and_then(|table| table.values().flatten().find(|(owner, _)| *owner == ip)).map(|(_, a)| *a);
        self.forget_names(bridge, ip);
        self.register(bridge, names.iter(), ip);
        if let Some(a) = ip6 {
            self.register6(bridge, names.iter(), ip, a);
        }
    }

    pub fn unregister(&mut self, bridge: &str, ip: [u8; 4]) {
        self.clients.remove(&ip);
        self.forget_names(bridge, ip);
    }

    fn forget_names(&mut self, bridge: &str, ip: [u8; 4]) {
        if let Some(table) = self.names.get_mut(bridge) {
            for list in table.values_mut() {
                list.retain(|a| *a != ip);
            }
            table.retain(|_, list| !list.is_empty());
        }
        if let Some(table) = self.names6.get_mut(bridge) {
            for list in table.values_mut() {
                list.retain(|(owner, _)| *owner != ip);
            }
            table.retain(|_, list| !list.is_empty());
        }
        if let Some(list) = self.reverse.get_mut(bridge) {
            list.retain(|(owner, ..)| *owner != ip);
        }
    }

    /// Descriptors to poll, and for what: each server's, its clients'
    /// connections, and each forwarded query's.
    pub fn fds(&self) -> impl Iterator<Item = (RawFd, libc::c_short)> + '_ {
        let servers = self.servers.iter().flat_map(|s| [&s.sock, &s.tcp]).map(|fd| (fd.as_raw_fd(), libc::POLLIN));
        let conns = self.conns.iter().map(|c| (c.sock.as_raw_fd(), if c.ended { 0 } else { libc::POLLIN } | if c.out.is_empty() { 0 } else { libc::POLLOUT }));
        let asked = self.pending.iter().flat_map(|p| &p.asked).map(|a| {
            let to_send = a.stream.as_ref().is_some_and(|(out, _)| !out.is_empty());
            (a.sock.as_raw_fd(), if to_send { libc::POLLOUT } else { libc::POLLIN })
        });
        servers.chain(conns).chain(asked)
    }

    pub fn owns(&self, fd: RawFd) -> bool {
        self.fds().any(|(f, _)| f == fd)
    }

    /// `fd`, one of `fds`, has something of what it was polled for.
    pub fn on_ready(&mut self, fd: RawFd, upstream: &[[u8; 4]]) {
        let asked = self.pending.iter().enumerate().find_map(|(at, p)| p.asked.iter().position(|a| a.sock.as_raw_fd() == fd).map(|which| (at, which)));
        if let Some((at, which)) = asked {
            if self.pending[at].asked[which].stream.is_some() {
                self.on_stream(at, which);
            } else {
                self.on_datagram(at, which);
            }
        } else if let Some(at) = self.conns.iter().position(|c| c.sock.as_raw_fd() == fd) {
            self.on_conn(at, upstream);
        } else if let Some(server) = self.servers.iter().position(|s| s.tcp.as_raw_fd() == fd) {
            self.accept(server);
        } else if let Some(server) = self.servers.iter().position(|s| s.sock.as_raw_fd() == fd) {
            self.on_queries(server, upstream);
        }
    }

    fn on_queries(&mut self, server: usize, upstream: &[[u8; 4]]) {
        let fd = self.servers[server].sock.as_raw_fd();
        let mut buf = [0u8; MAX_QUERY];
        loop {
            // SAFETY: sockaddr_in is plain data; recvfrom fills it in.
            let mut from: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            let mut len = std::mem::size_of::<libc::sockaddr_in>() as u32;
            // SAFETY: receiving into buffers we own.
            let n = unsafe { libc::recvfrom(fd, buf.as_mut_ptr().cast(), buf.len(), 0, (&mut from as *mut libc::sockaddr_in).cast(), &mut len) };
            if n < 12 {
                break;
            }
            let query = &buf[..n as usize];
            let Some(question) = ctrs_dns::parse_question(query) else { continue };
            let limit = ctrs_dns::udp_limit(query, question.end);
            match self.answer(server, query, &question, limit) {
                Some(reply) => send_to(fd, &reply, &from),
                None => self.forward(server, query, &question, Client::Udp(from, limit), from.sin_addr.s_addr.to_ne_bytes(), upstream),
            }
        }
    }

    /// Takes a client's TCP connections. A server has `MAX_CONNS`: the one
    /// that has done nothing for longest makes room.
    fn accept(&mut self, server: usize) {
        let (listener, server) = (self.servers[server].tcp.as_raw_fd(), self.servers[server].sock.as_raw_fd());
        loop {
            // SAFETY: sockaddr_in is plain data; accept4 fills it in.
            let mut from: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            let mut len = std::mem::size_of::<libc::sockaddr_in>() as u32;
            // SAFETY: accepting on a listener we own, into buffers we own.
            let fd = unsafe { libc::accept4(listener, (&mut from as *mut libc::sockaddr_in).cast(), &mut len, libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK) };
            if fd < 0 {
                return;
            }
            if self.conns.iter().filter(|c| c.server == server).count() >= MAX_CONNS
                && let Some(oldest) = self.conns.iter().enumerate().filter(|(_, c)| c.server == server).min_by_key(|(_, c)| c.used).map(|(at, _)| at)
            {
                self.conns.swap_remove(oldest);
            }
            self.conn_count += 1;
            // SAFETY: a fresh descriptor that nothing else owns.
            let sock = unsafe { OwnedFd::from_raw_fd(fd) };
            self.conns.push(Conn { number: self.conn_count, sock, server, peer: from.sin_addr.s_addr.to_ne_bytes(), input: Vec::new(), out: Vec::new(), ended: false, used: Instant::now() });
        }
    }

    fn on_conn(&mut self, at: usize, upstream: &[[u8; 4]]) {
        let conn = &mut self.conns[at];
        if conn.ended && conn.out.is_empty() {
            // Polled for nothing: it broke.
            self.conns.swap_remove(at);
            return;
        }
        let number = conn.number;
        let sent = write_some(&conn.sock, &mut conn.out);
        let ended = conn.ended || !read_some(&conn.sock, &mut conn.input, 2 + MAX_QUERY);
        conn.ended = ended;
        if sent.is_err() {
            self.conns.swap_remove(at);
            return;
        }
        loop {
            let Some(at) = self.conns.iter().position(|c| c.number == number) else { return };
            let conn = &mut self.conns[at];
            let Some(query) = framed(&conn.input).map(<[u8]>::to_vec) else {
                // Nothing whole left: done if it can't grow, and nothing is owed.
                let stuck = conn.input.len() >= 2 + MAX_QUERY;
                if stuck || (ended && conn.out.is_empty() && !self.pending.iter().any(|p| matches!(p.client, Client::Tcp(n) if n == number))) {
                    self.conns.swap_remove(at);
                }
                return;
            };
            conn.input.drain(..2 + query.len());
            conn.used = Instant::now();
            let (server, peer) = (conn.server, conn.peer);
            let Some(server) = self.servers.iter().position(|s| s.sock.as_raw_fd() == server) else { return };
            let question = (query.len() >= 12).then(|| ctrs_dns::parse_question(&query)).flatten();
            let Some(question) = question else {
                self.conns.swap_remove(at);
                return;
            };
            match self.answer(server, &query, &question, MAX_MESSAGE) {
                Some(reply) => self.reply(self.servers[server].sock.as_raw_fd(), Client::Tcp(number), &reply),
                None => self.forward(server, &query, &question, Client::Tcp(number), peer, upstream),
            }
        }
    }

    /// Hands `msg` to whoever asked, if still there.
    fn reply(&mut self, server: RawFd, client: Client, msg: &[u8]) {
        match client {
            Client::Udp(to, _) => {
                if self.servers.iter().any(|s| s.sock.as_raw_fd() == server) {
                    send_to(server, msg, &to);
                }
            }
            Client::Tcp(number) => {
                let Some(at) = self.conns.iter().position(|c| c.number == number) else { return };
                let conn = &mut self.conns[at];
                conn.out.extend_from_slice(&frame(msg));
                conn.used = Instant::now();
                if write_some(&conn.sock, &mut conn.out).is_err() || (conn.ended && conn.out.is_empty() && conn.input.is_empty()) {
                    self.conns.swap_remove(at);
                }
            }
        }
    }

    /// The network of `server`'s that has a container called `name`, and what
    /// it is called there: `name`, or with the network's own name after it,
    /// or what `name` stands for by a link of the container that asks. A
    /// link's name goes before a container's, as Docker has it.
    fn find<'a>(&'a self, server: usize, name: &'a str) -> Option<(&'a str, &'a str)> {
        let has = |bridge: &str, name: &str| self.names.get(bridge).is_some_and(|t| t.contains_key(name)) || self.names6.get(bridge).is_some_and(|t| t.contains_key(name));
        let bridges = || self.servers[server].bridges.iter().map(|(b, _)| b.as_str());
        let linked = |bridge: &str, name: &str| match self.servers[server].place {
            Place::Container(pid, _) => self.links.iter().find(|(p, b, _)| (*p, b.as_str()) == (pid, bridge)).and_then(|(.., links)| links.get(name)).map(String::as_str),
            Place::Gateway(_) => None,
        };
        // The first of the server's networks that has the name answers.
        let look = |called: &dyn Fn(&str) -> Option<&'a str>| {
            let link = bridges().find_map(|b| linked(b, called(b)?).filter(|name| has(b, name)).map(|name| (b, name)));
            link.or_else(|| bridges().find_map(|b| called(b).filter(|name| linked(b, name).is_none() && has(b, name)).map(|name| (b, name))))
        };
        look(&|_| Some(name)).or_else(|| look(&|b| name.strip_suffix(self.networks.get(b)?.as_str())?.strip_suffix('.')))
    }

    /// Answers a query for a name on this network, or None to forward it.
    fn answer(&self, server: usize, q: &[u8], question: &ctrs_dns::Question, limit: usize) -> Option<Vec<u8>> {
        let name = &question.name;
        let qtype = question.record_type;
        let id = u16::from_be_bytes(q[..2].try_into().ok()?);
        if qtype == 12 {
            let ip = ctrs_dns::reverse_address(name)?;
            return self.servers[server].bridges.iter().find_map(|(b, _)| {
                let (.., name) = self.reverse.get(b)?.iter().find(|(_, at, _)| *at == ip)?;
                let whole = self.networks.get(b).map_or_else(|| name.clone(), |network| format!("{name}.{network}"));
                ctrs_dns::pointer(question, id, &whole, TTL, limit)
            });
        }
        let host = vec![super::net::HOST_ADDR];
        let found = self.find(server, name);
        let addrs = found.and_then(|(b, n)| self.names.get(b)?.get(n));
        let addrs6 = found.and_then(|(b, n)| self.names6.get(b)?.get(n));
        // The host's names answer A with the host's address, and AAAA with
        // no records: the host relay is IPv4 only.
        let addrs = match addrs {
            None if addrs6.is_none() && HOST_NAMES.contains(&name.as_str()) => Some(&host),
            a => a,
        };
        // A container name with no address of the asked type is NODATA, not
        // forwarded: the name is this network's.
        if addrs.is_none() && addrs6.is_none() {
            return None;
        }
        let a: &[[u8; 4]] = if qtype == 1 || qtype == 255 { addrs.map_or(&[], Vec::as_slice) } else { &[] };
        let aaaa: &[([u8; 4], [u8; 16])] = if qtype == 28 || qtype == 255 { addrs6.map_or(&[], Vec::as_slice) } else { &[] };
        let addresses = a.iter().copied().map(IpAddr::from).chain(aaaa.iter().map(|(_, ip)| IpAddr::from(*ip)));
        ctrs_dns::answer(question, id, addresses, TTL, limit)
    }

    /// Asks the upstreams for what no container is called, in their order.
    fn forward(&mut self, server: usize, q: &[u8], question: &ctrs_dns::Question, client: Client, peer: [u8; 4], upstream: &[[u8; 4]]) {
        let now = Instant::now();
        let s = &self.servers[server];
        let (key, pid) = match s.place {
            Place::Gateway(_) => (peer, None),
            Place::Container(pid, owner) => (owner, Some(pid)),
        };
        let own = match pid {
            Some(pid) => self.own.get(&pid),
            None => self.clients.get(&key),
        };
        // A container that nothing leads out of may still have `--dns`
        // servers on its own networks: it asks them itself.
        let from = if s.external() { None } else { pid };
        let next: VecDeque<Upstream> = match own {
            Some(own) if s.external() || from.is_some() => own.iter().take(MAX_UPSTREAMS).copied().map(Upstream::Resolver).collect(),
            _ if !s.external() => VecDeque::new(),
            _ => {
                let resolvers = if upstream.is_empty() { &self.host_upstream } else { upstream };
                resolvers.iter().take(MAX_UPSTREAMS).copied().map(Upstream::Resolver).chain(self.relay.then_some(Upstream::Host)).collect()
            }
        };
        let server = s.sock.as_raw_fd();
        if self.pending.len() >= MAX_PENDING || self.pending.iter().filter(|p| p.key == key).count() >= MAX_PER_CLIENT {
            // Over TCP nobody asks again.
            if let (Client::Tcp(_), Some(msg)) = (client, ctrs_dns::servfail(q)) {
                self.reply(server, client, &msg);
            }
            return;
        }
        let Some(our) = random_id() else { return };
        let mut query = q.to_vec();
        let id = u16::from_be_bytes([q[0], q[1]]);
        query[..2].copy_from_slice(&our.to_be_bytes());
        self.pending.push(Pending { asked: Vec::new(), next, next_at: now, from, our, key, server, client, id, question: q[12..question.end].to_vec(), sent: now, query, failure: None });
        self.ask_next(self.pending.len() - 1);
    }

    /// Asks the next upstream that can be asked. With none left, and none
    /// that may still answer, the query has failed.
    fn ask_next(&mut self, at: usize) {
        while let Some(next) = self.pending[at].next.pop_front() {
            let p = &self.pending[at];
            let tcp = matches!(p.client, Client::Tcp(_));
            let asked = match next {
                Upstream::Resolver(ip) => {
                    let ask = || ask(ip, &p.query, tcp);
                    match p.from {
                        None => ask(),
                        Some(pid) => std::fs::File::open(format!("/proc/{pid}/ns/net")).and_then(|ns| super::netlink::in_netns(&ns, ask)),
                    }
                    .ok()
                }
                Upstream::Host => {
                    let query = p.query.clone();
                    self.relay_stream(&query).map(|sock| Asked { sock, stream: Some((Vec::new(), Vec::new())) })
                }
            };
            if let Some(asked) = asked {
                let p = &mut self.pending[at];
                p.asked.push(asked);
                p.next_at = Instant::now() + FALLBACK_AFTER;
                return;
            }
        }
        if self.pending[at].asked.is_empty() {
            self.fail(at);
        }
    }

    /// Upstream `which` of query `at` won't answer: the next one is asked now.
    fn lost(&mut self, at: usize, which: usize) {
        self.pending[at].asked.swap_remove(which);
        self.ask_next(at);
    }

    /// Nobody answered query `at`: the client hears so at once rather than
    /// wait, as from Docker's.
    fn fail(&mut self, at: usize) {
        let p = self.pending.swap_remove(at);
        let Some(mut msg) = p.failure.or_else(|| ctrs_dns::servfail(&p.query)) else { return };
        msg[..2].copy_from_slice(&p.id.to_be_bytes());
        self.reply(p.server, p.client, &msg);
    }

    /// `msg` answers query `at`, or is some upstream's word that it can't,
    /// which counts only when all have failed.
    fn answered(&mut self, at: usize, which: usize, mut msg: Vec<u8>) {
        let p = &mut self.pending[at];
        const SERVFAIL: u8 = 2;
        const REFUSED: u8 = 5;
        if matches!(msg[3] & 15, SERVFAIL | REFUSED) {
            p.failure = Some(msg);
            self.lost(at, which);
            return;
        }
        let p = self.pending.swap_remove(at);
        msg[..2].copy_from_slice(&p.id.to_be_bytes());
        // A resolver asked over UDP has kept to the client's limit, or sends
        // more to anyone. The host has the whole answer.
        if let Client::Udp(_, limit) = p.client
            && p.asked[which].stream.is_some()
        {
            msg = ctrs_dns::fit(msg, 12 + p.question.len(), limit);
        }
        self.reply(p.server, p.client, &msg);
    }

    /// A resolver's datagrams for query `at`.
    fn on_datagram(&mut self, at: usize, which: usize) {
        let fd = self.pending[at].asked[which].sock.as_raw_fd();
        let mut buf = vec![0u8; MAX_MESSAGE];
        loop {
            // SAFETY: receiving into a buffer we own.
            let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
            if n < 0 {
                // Nothing listens at the resolver, or no way leads there.
                if io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock {
                    self.lost(at, which);
                }
                return;
            }
            let msg = &buf[..n as usize];
            if response_matches(msg, &self.pending[at]) {
                self.answered(at, which, msg.to_vec());
                return;
            }
        }
    }

    /// Sends the rest of query `at`, or reads the reply as it arrives.
    fn on_stream(&mut self, at: usize, which: usize) {
        let Asked { sock, stream: Some((out, got)) } = &mut self.pending[at].asked[which] else { return };
        let ended = write_some(sock, out).is_err() || !read_some(sock, got, 2 + MAX_MESSAGE);
        match framed(got).map(<[u8]>::to_vec) {
            Some(msg) if response_matches(&msg, &self.pending[at]) => self.answered(at, which, msg),
            Some(_) => self.lost(at, which),
            None if ended => self.lost(at, which),
            None => {}
        }
    }

    /// A stream to the host's DNS relay with `msg` sent on it, non-blocking
    /// for the reply; None while the host is taken for down.
    fn relay_stream(&mut self, msg: &[u8]) -> Option<OwnedFd> {
        if self.relay_down_until.is_some_and(|t| Instant::now() < t) {
            return None;
        }
        let Ok(stream) = super::transport::dial_within(ctrs_proto::DNS_RELAY_PORT, RELAY_CONNECT) else {
            self.relay_down_until = Some(Instant::now() + RELAY_BACKOFF);
            return None;
        };
        self.relay_down_until = None;
        let frame = frame(msg);
        // A few hundred bytes on a fresh stream: one write, never short.
        // SAFETY: writing a buffer we own to a socket we own.
        if unsafe { libc::write(stream.as_raw_fd(), frame.as_ptr().cast(), frame.len()) } != frame.len() as isize {
            return None;
        }
        sys::set_nonblocking(stream.as_raw_fd()).ok()?;
        Some(stream)
    }

    /// Asks the next upstream for lookups left unanswered too long, gives up
    /// on those nobody answers, and closes connections nobody uses. Called
    /// on every turn of the agent's loop.
    pub fn on_timer(&mut self) {
        let now = Instant::now();
        for at in (0..self.pending.len()).rev() {
            let p = &self.pending[at];
            if now >= p.sent + FORWARD_TIMEOUT {
                self.fail(at);
            } else if !p.next.is_empty() && now >= p.next_at {
                self.ask_next(at);
            }
        }
        self.conns.retain(|c| now < c.used + CONN_IDLE);
    }

    /// Milliseconds until `on_timer` has something to do; -1 for never.
    pub fn timeout_ms(&self) -> i32 {
        let pending = self.pending.iter().map(|p| if p.next.is_empty() { p.sent + FORWARD_TIMEOUT } else { p.next_at.min(p.sent + FORWARD_TIMEOUT) });
        let conns = self.conns.iter().map(|c| c.used + CONN_IDLE);
        // Rounded up, or the loop would turn with nothing to do for the last one.
        pending.chain(conns).min().map_or(-1, |at| at.saturating_duration_since(Instant::now()).as_micros().div_ceil(1000) as i32)
    }
}

pub struct StartingNames<'a> {
    pub dns: &'a mut Dns,
    pid: i32,
    entries: Vec<(String, [u8; 4])>,
    started: bool,
}

impl<'a> StartingNames<'a> {
    pub fn new(dns: &'a mut Dns, pid: i32) -> Self {
        StartingNames { dns, pid, entries: Vec::new(), started: false }
    }

    pub fn add(&mut self, bridge: &str, ip: [u8; 4]) {
        self.entries.push((bridge.to_owned(), ip));
    }

    pub fn started(mut self) -> Vec<(String, [u8; 4])> {
        self.started = true;
        std::mem::take(&mut self.entries)
    }
}

impl Drop for StartingNames<'_> {
    fn drop(&mut self) {
        if self.started {
            return;
        }
        for (bridge, ip) in &self.entries {
            self.dns.unregister(bridge, *ip);
        }
        self.dns.drop_container(self.pid);
    }
}

/// `msg` on its way to `dest`:53, over TCP or UDP, on a socket of its own.
fn ask(dest: [u8; 4], msg: &[u8], tcp: bool) -> io::Result<Asked> {
    let sock = socket(if tcp { libc::SOCK_STREAM } else { libc::SOCK_DGRAM })?;
    let to = sockaddr(dest, 53);
    // Connected, so it only receives datagrams from this resolver.
    // SAFETY: connecting to a valid sockaddr_in.
    if unsafe { libc::connect(sock.as_raw_fd(), (&to as *const libc::sockaddr_in).cast(), std::mem::size_of::<libc::sockaddr_in>() as u32) } != 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(e);
        }
    }
    if tcp {
        return Ok(Asked { sock, stream: Some((frame(msg), Vec::new())) });
    }
    // SAFETY: sending a buffer we own on a connected socket.
    if unsafe { libc::send(sock.as_raw_fd(), msg.as_ptr().cast(), msg.len(), 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Asked { sock, stream: None })
}

/// `msg` as it goes over a stream: `u16 len | msg`.
fn frame(msg: &[u8]) -> Vec<u8> {
    let len = msg.len().min(MAX_MESSAGE);
    [&(len as u16).to_be_bytes()[..], &msg[..len]].concat()
}

/// The message in `u16 len | message`, once all of it is there.
fn framed(got: &[u8]) -> Option<&[u8]> {
    let len = u16::from_be_bytes([*got.first()?, *got.get(1)?]) as usize;
    got.get(2..2 + len)
}

/// Sends what the socket takes of `out`. An error is the connection's end.
fn write_some(sock: &OwnedFd, out: &mut Vec<u8>) -> io::Result<()> {
    while !out.is_empty() {
        // SAFETY: sending a buffer we own on a socket we own.
        let n = unsafe { libc::send(sock.as_raw_fd(), out.as_ptr().cast(), out.len(), libc::MSG_NOSIGNAL) };
        if n < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::WouldBlock { Ok(()) } else { Err(e) };
        }
        out.drain(..n as usize);
    }
    Ok(())
}

/// Reads what is there into `got`, to `most` bytes in all; false once the
/// other side sends no more.
fn read_some(sock: &OwnedFd, got: &mut Vec<u8>, most: usize) -> bool {
    let mut buf = [0u8; 4096];
    while got.len() < most {
        let want = buf.len().min(most - got.len());
        // SAFETY: reading into a buffer we own.
        let n = unsafe { libc::read(sock.as_raw_fd(), buf.as_mut_ptr().cast(), want) };
        if n <= 0 {
            return n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock;
        }
        got.extend_from_slice(&buf[..n as usize]);
    }
    true
}

/// A UDP and a listening TCP socket bound to `ip`:`port` (0: any), which with
/// `device` take only what comes in by that interface.
fn bound(ip: [u8; 4], port: u16, device: Option<&str>) -> io::Result<(OwnedFd, OwnedFd)> {
    let bind = |kind, what| {
        let sock = socket(kind)?;
        let addr = sockaddr(ip, port);
        let set = |opt, value: *const libc::c_void, len: usize| {
            // SAFETY: `value` points at `len` bytes that outlive the call.
            unsafe { libc::setsockopt(sock.as_raw_fd(), libc::SOL_SOCKET, opt, value, len as u32) }
        };
        if let Some(name) = device {
            sys::check(set(libc::SO_BINDTODEVICE, name.as_ptr().cast(), name.len()) as _, what)?;
        }
        if kind == libc::SOCK_STREAM {
            // Not held up by a last run's connections in TIME_WAIT.
            let one: libc::c_int = 1;
            set(libc::SO_REUSEADDR, (&raw const one).cast(), std::mem::size_of::<libc::c_int>());
        }
        // SAFETY: binding to a valid sockaddr_in.
        sys::check(unsafe { libc::bind(sock.as_raw_fd(), (&addr as *const libc::sockaddr_in).cast(), std::mem::size_of::<libc::sockaddr_in>() as u32) } as _, what)?;
        Ok::<_, io::Error>(sock)
    };
    let (udp, tcp) = (bind(libc::SOCK_DGRAM, "dns bind")?, bind(libc::SOCK_STREAM, "dns bind")?);
    // SAFETY: listening on a bound stream socket we own.
    sys::check(unsafe { libc::listen(tcp.as_raw_fd(), 16) } as _, "dns listen")?;
    Ok((udp, tcp))
}

fn port_of(sock: &OwnedFd) -> io::Result<u16> {
    // SAFETY: sockaddr_in is plain data; getsockname fills it in.
    let mut addr: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_in>() as u32;
    // SAFETY: an address buffer of the stated size for a socket we own.
    sys::check(unsafe { libc::getsockname(sock.as_raw_fd(), (&mut addr as *mut libc::sockaddr_in).cast(), &mut len) } as _, "dns port")?;
    Ok(u16::from_be(addr.sin_port))
}

/// Whether `msg` is a response with the ID and question `pending` went out with.
fn response_matches(msg: &[u8], pending: &Pending) -> bool {
    msg.get(..2) == Some(&pending.our.to_be_bytes()[..])
        && msg.get(2).is_some_and(|flags| flags & 0x80 != 0)
        && msg.get(12..12 + pending.question.len()).is_some_and(|question| question == pending.question)
}

fn random_id() -> Option<u16> {
    let mut bytes = [0u8; 2];
    std::fs::File::open("/dev/urandom").ok()?.read_exact(&mut bytes).ok()?;
    Some(u16::from_ne_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::{Asked, Client, Dns, Pending, Place, Server, StartingNames, bound, port_of, response_matches, socket};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::time::Duration;

    const IN_42: Place = Place::Container(42, [10, 5, 0, 2]);

    /// A server for `bridges`, all with a way out, on ports of 127.0.0.3.
    fn server(bridges: &[&str], place: Place) -> Server {
        let (sock, tcp) = bound([127, 0, 0, 3], 0, None).unwrap();
        Server { bridges: bridges.iter().map(|b| ((*b).to_owned(), true)).collect(), sock, tcp, place }
    }

    impl Dns {
        /// What server `at` says to `q` over TCP, None if it is forwarded.
        fn says(&self, at: usize, q: &[u8]) -> Option<Vec<u8>> {
            self.answer(at, q, &ctrs_dns::parse_question(q).unwrap(), super::MAX_MESSAGE)
        }

        /// The agent's loop, with `upstream`, until `done` or for five seconds.
        fn turn_until(&mut self, upstream: &[[u8; 4]], mut done: impl FnMut(&Dns) -> bool) {
            let end = Instant::now() + Duration::from_secs(5);
            while !done(self) {
                assert!(Instant::now() < end, "still waiting");
                let mut fds: Vec<libc::pollfd> = self.fds().map(|(fd, events)| libc::pollfd { fd, events, revents: 0 }).collect();
                let wait = match self.timeout_ms() { -1 => 10, ms => ms.min(10) };
                // SAFETY: a valid array of the given length.
                unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, wait) };
                self.on_timer();
                for fd in fds.iter().filter(|f| f.revents != 0) {
                    if self.owns(fd.fd) {
                        self.on_ready(fd.fd, upstream);
                    }
                }
            }
        }
    }

    /// `q` asked of server `at` over UDP and its answer, as a client gets it.
    fn ask_udp(dns: &mut Dns, at: usize, q: &[u8], upstream: &[[u8; 4]]) -> Vec<u8> {
        let client = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        client.set_nonblocking(true).unwrap();
        client.send_to(q, ("127.0.0.3", port_of(&dns.servers[at].sock).unwrap())).unwrap();
        let mut buf = vec![0; 70_000];
        let mut got = None;
        dns.turn_until(upstream, |_| {
            got = client.recv(&mut buf).ok();
            got.is_some()
        });
        buf.truncate(got.unwrap());
        buf
    }

    /// The same over TCP, sent in two pieces.
    fn ask_tcp(dns: &mut Dns, at: usize, q: &[u8], upstream: &[[u8; 4]]) -> Vec<u8> {
        use std::io::{Read as _, Write as _};
        let mut client = std::net::TcpStream::connect(("127.0.0.3", port_of(&dns.servers[at].tcp).unwrap())).unwrap();
        client.set_nonblocking(true).unwrap();
        let framed = super::frame(q);
        client.write_all(&framed[..5]).unwrap();
        dns.turn_until(upstream, |d| d.conns.iter().any(|c| c.input.len() == 5));
        client.write_all(&framed[5..]).unwrap();
        let mut got = Vec::new();
        dns.turn_until(upstream, |_| {
            let mut buf = [0; 4096];
            while let Ok(n) = client.read(&mut buf) {
                assert_ne!(n, 0, "the connection ended before the answer did");
                got.extend_from_slice(&buf[..n]);
            }
            super::framed(&got).is_some()
        });
        drop(client);
        dns.turn_until(upstream, |d| d.conns.is_empty());
        super::framed(&got).unwrap().to_vec()
    }

    /// A resolver at `ip`:53, over UDP and TCP, that answers with `answer`,
    /// or not at all when that says None.
    fn resolver(ip: [u8; 4], answer: impl Fn(&[u8], bool) -> Option<Vec<u8>> + Send + Clone + 'static) {
        use std::io::{Read as _, Write as _};
        let addr = std::net::SocketAddr::from((ip, 53));
        let (udp, tcp) = (std::net::UdpSocket::bind(addr).unwrap(), std::net::TcpListener::bind(addr).unwrap());
        let over_udp = answer.clone();
        std::thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Ok((n, from)) = udp.recv_from(&mut buf) {
                if let Some(a) = over_udp(&buf[..n], false) {
                    udp.send_to(&a, from).unwrap();
                }
            }
        });
        std::thread::spawn(move || {
            for conn in tcp.incoming() {
                let mut conn = conn.unwrap();
                let mut len = [0; 2];
                conn.read_exact(&mut len).unwrap();
                let mut q = vec![0; u16::from_be_bytes(len) as usize];
                conn.read_exact(&mut q).unwrap();
                if let Some(a) = answer(&q, true) {
                    conn.write_all(&super::frame(&a)).unwrap();
                }
            }
        });
    }

    /// `q` answered with `n` addresses, and response code `rcode`.
    fn reply(q: &[u8], n: usize, rcode: u8) -> Vec<u8> {
        let mut r = q.to_vec();
        r[2] = 0x81;
        r[3] = 0x80 | rcode;
        r[6..8].copy_from_slice(&(n as u16).to_be_bytes());
        for i in 0..n {
            r.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 5, 0, 4, 192, 0, (i >> 8) as u8, i as u8]);
        }
        r
    }

    /// Docker gives a container that has only `--internal` networks no names
    /// from outside: a lookup is a way out for whatever it holds.
    #[test]
    fn a_lookup_does_not_leave_an_internal_network() {
        let mut dns = Dns::default();
        dns.servers.push(server(&["ctrs1"], IN_42));
        dns.servers.push(server(&["ctrs1"], Place::Gateway([10, 5, 0, 1])));
        for s in &mut dns.servers {
            s.bridges[0].1 = false;
        }
        dns.register("ctrs1", ["web"].iter(), [10, 5, 0, 3]);
        let outside = query("secret.example.com", 1);
        // An upstream that nobody is at: a query that went there would wait.
        for at in 0..2 {
            let r = ask_udp(&mut dns, at, &outside, &[[127, 0, 0, 40]]);
            assert_eq!((r[3] & 15, dns.pending.len()), (2, 0), "answered with SERVFAIL");
            assert_eq!(ask_tcp(&mut dns, at, &outside, &[[127, 0, 0, 40]])[3] & 15, 2);
            assert_eq!(answers(&ask_udp(&mut dns, at, &query("web", 1), &[]), query("web", 1).len()), [(1, vec![10, 5, 0, 3])]);
        }
        // One more network, that leads out.
        resolver([127, 0, 0, 41], |q, _| Some(reply(q, 1, 0)));
        dns.servers[0].bridges.push(("ctrs2".into(), true));
        assert_eq!(answers(&ask_udp(&mut dns, 0, &outside, &[[127, 0, 0, 41]]), outside.len()).len(), 1);
        dns.leave(42, "ctrs2");
        assert_eq!(ask_udp(&mut dns, 0, &outside, &[[127, 0, 0, 41]])[3] & 15, 2);
    }

    /// moby's `Sandbox.ResolveName`: a link is a name for the container
    /// that has it alone, on the network of its endpoint, and is looked up
    /// there as it is asked for, so it follows what it stands for.
    #[test]
    fn a_link_is_one_containers_name_for_another() {
        let mut dns = Dns::default();
        dns.servers.push(server(&["ctrs1", "ctrs2"], IN_42));
        dns.servers.push(server(&["ctrs1", "ctrs2"], Place::Container(43, [10, 5, 0, 9])));
        dns.network("ctrs2", "Back");
        dns.link(42, "ctrs2", ["db:Database", "db:web", "gone:cache"].into_iter());
        dns.register("ctrs1", ["web", "cache"].iter(), [10, 5, 0, 3]);
        let ip = |dns: &Dns, at: usize, name: &str| {
            let q = query(name, 1);
            dns.says(at, &q).map(|r| answers(&r, q.len()).into_iter().map(|(_, a)| a).collect::<Vec<_>>().concat())
        };
        assert_eq!(ip(&dns, 0, "database"), None, "nobody is called db yet");
        dns.register("ctrs2", ["DB"].iter(), [10, 6, 0, 3]);
        for name in ["database", "DATABASE.back", "web", "db"] {
            assert_eq!(ip(&dns, 0, name), Some(vec![10, 6, 0, 3]), "{name}");
        }
        assert_eq!(ip(&dns, 0, "cache"), Some(vec![10, 5, 0, 3]), "a link to nobody hides no other network's name");
        assert_eq!((ip(&dns, 1, "database"), ip(&dns, 1, "web")), (None, Some(vec![10, 5, 0, 3])), "another container's link");
        // It starts again, with another address.
        dns.unregister("ctrs2", [10, 6, 0, 3]);
        dns.register("ctrs2", ["db"].iter(), [10, 6, 0, 8]);
        assert_eq!(ip(&dns, 0, "database"), Some(vec![10, 6, 0, 8]));
        dns.leave(42, "ctrs2");
        assert_eq!((ip(&dns, 0, "database"), ip(&dns, 0, "web")), (None, Some(vec![10, 5, 0, 3])));
        dns.link(42, "ctrs2", ["db:database"].into_iter());
        dns.drop_container(42);
        assert!(dns.links.is_empty());
    }

    #[test]
    fn the_next_resolver_is_asked_when_one_fails_or_says_nothing() {
        let (silent, fails, refuses, good, nobody) = ([127, 0, 0, 50], [127, 0, 0, 51], [127, 0, 0, 52], [127, 0, 0, 53], [127, 0, 0, 54]);
        resolver(silent, |_, _| None);
        resolver(fails, |q, _| Some(reply(q, 0, 2)));
        resolver(refuses, |q, _| Some(reply(q, 0, 5)));
        resolver(good, |q, _| Some(reply(q, 1, 0)));
        let mut dns = Dns::default();
        dns.servers.push(server(&["ctrs1"], IN_42));
        let q = query("example.com", 1);
        for (first, wait) in [(fails, 0), (refuses, 0), (nobody, 0), (silent, 900)] {
            let start = Instant::now();
            assert_eq!(answers(&ask_udp(&mut dns, 0, &q, &[first, good]), q.len()).len(), 1, "{first:?}");
            assert!(start.elapsed().as_millis() >= wait);
            assert_eq!(answers(&ask_tcp(&mut dns, 0, &q, &[first, good]), q.len()).len(), 1, "{first:?} over TCP");
        }
        // The container's own servers, in place of those.
        dns.set_upstream([10, 5, 0, 2], 42, vec![fails, good]);
        assert_eq!(answers(&ask_udp(&mut dns, 0, &q, &[nobody]), q.len()).len(), 1);
        // Nobody left to ask: the client hears it at once.
        let start = Instant::now();
        dns.set_upstream([10, 5, 0, 2], 42, vec![refuses, fails, nobody]);
        assert_eq!(ask_udp(&mut dns, 0, &q, &[])[3] & 15, 2);
        dns.set_upstream([10, 5, 0, 2], 42, vec![]);
        assert_eq!(ask_udp(&mut dns, 0, &q, &[])[3] & 15, 2, "no resolver at all");
        assert!(start.elapsed() < Duration::from_millis(900));
    }

    /// An answer too long for a datagram is marked so, and the client asks
    /// again over TCP; one longer than an Ethernet frame came cut short.
    #[test]
    fn a_long_answer_comes_whole() {
        let ip = [127, 0, 0, 60];
        resolver(ip, |q, tcp| {
            let r = reply(q, 400, 0);
            Some(if tcp || q[12..].starts_with(b"\x04over") { r } else { ctrs_dns::fit(r, q.len(), 512) })
        });
        let mut dns = Dns::default();
        dns.servers.push(server(&["ctrs1"], IN_42));
        let q = query("many.example.com", 1);
        let short = ask_udp(&mut dns, 0, &q, &[ip]);
        assert_eq!((short[2] & 2, short.len()), (2, q.len()));
        assert_eq!(answers(&ask_tcp(&mut dns, 0, &q, &[ip]), q.len()).len(), 400);
        // A resolver that sends more than was asked for, as some routers do.
        let q = query("over.example.com", 1);
        assert_eq!(answers(&ask_udp(&mut dns, 0, &q, &[ip]), q.len()).len(), 400);

        // A service of many containers.
        for n in 0..100 {
            dns.register("ctrs1", ["many"].iter(), [10, 5, 1, n]);
        }
        let q = query("many", 1);
        let short = ask_udp(&mut dns, 0, &q, &[]);
        assert!(short[2] & 2 != 0 && short.len() <= 512 && answers(&short, q.len()).len() > 20);
        assert_eq!(u16::from_be_bytes(ask_tcp(&mut dns, 0, &q, &[])[6..8].try_into().unwrap()), 100);
    }

    #[test]
    fn a_name_with_its_network_and_an_address_are_found() {
        let mut dns = Dns::default();
        dns.servers.push(server(&["ctrs1", "ctrs2"], IN_42));
        dns.network("ctrs1", "app_Default");
        dns.network("ctrs2", "back");
        let v6 = [0xfd, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2];
        for (bridge, ip) in [("ctrs1", [10, 5, 0, 3]), ("ctrs2", [10, 6, 0, 3])] {
            dns.register(bridge, ["App-web-1", "web"].iter(), ip);
        }
        dns.register6("ctrs2", ["App-web-1", "web"].iter(), [10, 6, 0, 3], v6);
        let ask = |dns: &Dns, name: &str| dns.says(0, &query(name, 1)).map(|r| answers(&r, query(name, 1).len()));
        assert_eq!(ask(&dns, "web.back"), Some(vec![(1, vec![10, 6, 0, 3])]));
        assert_eq!(ask(&dns, "web.APP_default"), Some(vec![(1, vec![10, 5, 0, 3])]));
        for other in ["web.front", "webback", "nobody.back", "back"] {
            assert!(ask(&dns, other).is_none(), "{other}");
        }
        let reverse = |dns: &Dns, name: &str| dns.says(0, &query(name, 12));
        assert!(reverse(&dns, "3.0.5.10.in-addr.arpa").unwrap().ends_with(b"\x09App-web-1\x0bapp_default\0"));
        assert!(reverse(&dns, "2.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.1.0.0.0.0.0.d.f.ip6.arpa").unwrap().ends_with(b"\x09App-web-1\x04back\0"));
        assert!(reverse(&dns, "4.0.5.10.in-addr.arpa").is_none(), "no container's");
        dns.rename("ctrs1", &["new", "web"], [10, 5, 0, 3]);
        assert!(reverse(&dns, "3.0.5.10.in-addr.arpa").unwrap().ends_with(b"\x03new\x0bapp_default\0"));
        dns.unregister("ctrs2", [10, 6, 0, 3]);
        assert!(reverse(&dns, "3.0.6.10.in-addr.arpa").is_none() && ask(&dns, "web.back").is_none());
    }

    #[test]
    fn question_parser_rejects_compression_and_truncation() {
        let q = query("Web.Example", 1);
        let question = ctrs_dns::parse_question(&q).unwrap();
        assert_eq!((question.name.as_str(), question.record_type, question.end), ("web.example", 1, q.len()));
        assert!(ctrs_dns::parse_question(&q[..q.len() - 1]).is_none());
        let pointer = [0, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0xc0, 12, 0, 1, 0, 1];
        assert!(ctrs_dns::parse_question(&pointer).is_none());
    }

    #[test]
    fn host_names_answer_on_every_network() {
        let mut dns = Dns::default();
        dns.servers.push(server(&["ctrs1"], Place::Gateway([10, 5, 0, 1])));
        let q = b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x04host\x06docker\x08internal\x00\x00\x01\x00\x01";
        let r = dns.says(0, q).expect("answered, not forwarded");
        assert_eq!(&r[6..8], &[0, 1], "one answer");
        assert_eq!(&r[r.len() - 4..], &super::super::net::HOST_ADDR);
        let other = b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x07example\x03com\x00\x00\x01\x00\x01";
        assert!(dns.says(0, other).is_none(), "anything else is forwarded");
        // AAAA: answered with no records (NODATA), not forwarded upstream.
        let q6 = query("host.ctrs.internal", 28);
        let r = dns.says(0, &q6).expect("AAAA answered, not forwarded");
        assert_eq!((r[3] & 0x0f, answers(&r, q6.len()).len()), (0, 0));
        let q = query("gateway.docker.internal", 255);
        assert_eq!(answers(&dns.says(0, &q).unwrap(), q.len()), [(1, super::super::net::HOST_ADDR.to_vec())]);
    }

    #[test]
    fn a_containers_server_answers_for_each_of_its_networks() {
        let mut dns = Dns::default();
        dns.servers.push(server(&["ctrs1", "ctrs2"], IN_42));
        dns.register("ctrs1", ["web"].iter(), [10, 5, 0, 3]);
        dns.register("ctrs2", ["db"].iter(), [10, 6, 0, 3]);
        let q = query("db", 1);
        assert_eq!(answers(&dns.says(0, &q).unwrap(), q.len()), [(1, vec![10, 6, 0, 3])]);
        let q = query("web", 1);
        assert_eq!(answers(&dns.says(0, &q).unwrap(), q.len()), [(1, vec![10, 5, 0, 3])]);
        dns.leave(42, "ctrs2");
        assert!(dns.says(0, &query("db", 1)).is_none(), "gone with the network");
        dns.drop_container(42);
        assert!(dns.servers.is_empty());
    }

    #[test]
    fn a_start_that_fails_takes_back_the_names_it_gave() {
        let mut dns = Dns::default();
        dns.servers.push(server(&["ctrs1"], Place::Gateway([10, 5, 0, 1])));
        {
            let mut names = StartingNames::new(&mut dns, 42);
            names.dns.servers.push(server(&["ctrs1"], IN_42));
            names.dns.register("ctrs1", ["web", "alias"].iter(), [10, 5, 0, 2]);
            names.dns.register6("ctrs1", ["web"].iter(), [10, 5, 0, 2], [0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
            names.dns.set_upstream([10, 5, 0, 2], 42, vec![[9, 9, 9, 9]]);
            names.add("ctrs1", [10, 5, 0, 2]);
        }
        for (name, kind) in [("web", 1), ("alias", 1), ("web", 28)] {
            assert!(dns.says(0, &query(name, kind)).is_none(), "{name} {kind} still answered");
        }
        assert_eq!(dns.servers.len(), 1, "only the gateway's server is left");
        assert!(dns.clients.is_empty());
        let mut names = StartingNames::new(&mut dns, 43);
        names.dns.register("ctrs1", ["db"].iter(), [10, 5, 0, 3]);
        names.add("ctrs1", [10, 5, 0, 3]);
        assert_eq!(names.started(), [("ctrs1".to_owned(), [10, 5, 0, 3])]);
        let q = query("db", 1);
        assert_eq!(answers(&dns.says(0, &q).unwrap(), q.len()), [(1, vec![10, 5, 0, 3])]);
    }

    #[test]
    fn a_renamed_container_answers_to_its_new_names_alone() {
        let mut dns = Dns::default();
        dns.servers.push(server(&["ctrs1"], Place::Gateway([10, 5, 0, 1])));
        let (old, new, v6) = ([10, 5, 0, 2], [10, 5, 0, 3], [0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
        dns.register("ctrs1", ["app", "service"].iter(), old);
        dns.register6("ctrs1", ["app", "service"].iter(), old, v6);
        dns.set_upstream(old, 42, vec![[9, 9, 9, 9]]);
        dns.rename("ctrs1", &["App-Old", "service"], old);
        dns.register("ctrs1", ["app", "service"].iter(), new);
        let ask = |dns: &mut Dns, name: &str, kind: u16| {
            let q = query(name, kind);
            answers(&dns.says(0, &q).unwrap(), q.len())
        };
        assert_eq!(ask(&mut dns, "app", 1), [(1, new.to_vec())]);
        assert_eq!(ask(&mut dns, "app-old", 1), [(1, old.to_vec())]);
        assert_eq!(ask(&mut dns, "app-old", 28), [(28, v6.to_vec())]);
        assert_eq!(ask(&mut dns, "service", 1).len(), 2);
        assert_eq!(dns.clients.len(), 1, "it keeps its --dns servers");

        // One that ended just before leaves no name behind.
        dns.unregister("ctrs1", old);
        dns.rename("ctrs1", &["ghost"], old);
        assert!(dns.says(0, &query("ghost", 1)).is_none());
    }

    #[test]
    fn every_forwarded_query_has_its_own_port_and_its_answer_goes_back() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let ip = [127, 0, 0, 2];
        let udp = std::net::UdpSocket::bind((std::net::Ipv4Addr::from(ip), 53)).unwrap();
        let ports = seen.clone();
        std::thread::spawn(move || {
            let mut buf = [0; 512];
            while let Ok((n, from)) = udp.recv_from(&mut buf) {
                ports.lock().unwrap().push((from.port(), buf[..n].to_vec()));
                buf[2] |= 0x80;
                // Not the answer: another ID, another question, a query.
                udp.send_to(&[&[!buf[0], buf[1]], &buf[2..n]].concat(), from).unwrap();
                udp.send_to(&[&buf[..13], b"X", &buf[14..n]].concat(), from).unwrap();
                udp.send_to(&buf[..n], from).unwrap();
            }
        });
        let mut dns = Dns::default();
        dns.servers.push(server(&["ctrs1"], Place::Gateway([10, 5, 0, 1])));
        for id in [0x1111u16, 0x2222] {
            let mut q = query("example.com", if id == 0x2222 { 65280 } else { 1 });
            if id == 0x2222 {
                q[11] = 1;
                q.extend_from_slice(&[0, 0, 41, 4, 208, 0, 0, 0, 0, 0, 0]);
            }
            q[..2].copy_from_slice(&id.to_be_bytes());
            let mut expected = q.clone();
            expected[2] |= 0x80;
            assert_eq!(ask_udp(&mut dns, 0, &q, &[ip]), expected);
            assert_eq!(seen.lock().unwrap().last().unwrap().1[2..], q[2..], "asked as it came");
        }
        let seen = seen.lock().unwrap();
        assert_ne!(seen[0].0, seen[1].0, "a fresh source port per query");
        assert!(dns.pending.is_empty(), "answered queries close their sockets");
    }

    #[test]
    fn own_servers_go_with_the_container() {
        let mut dns = Dns::default();
        dns.set_upstream([10, 5, 0, 2], 42, vec![[8, 8, 8, 8]]);
        assert_eq!(dns.clients.get(&[10, 5, 0, 2]), Some(&vec![[8, 8, 8, 8]]));
        // It is off this network, and may still ask from others.
        dns.unregister("ctrs1", [10, 5, 0, 2]);
        assert!(dns.clients.is_empty());
        assert_eq!(dns.own.get(&42), Some(&vec![[8, 8, 8, 8]]));
        dns.drop_container(42);
        dns.set_upstream([10, 5, 0, 3], 43, vec![]);
        assert!(dns.clients.is_empty() && dns.own.is_empty());
    }
    use std::time::Instant;

    /// A query for `name` of `qtype`, as a resolver sends it.
    fn query(name: &str, qtype: u16) -> Vec<u8> {
        let mut q = vec![0xab, 0xcd, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in name.split('.') {
            q.push(label.len() as u8);
            q.extend_from_slice(label.as_bytes());
        }
        q.push(0);
        q.extend_from_slice(&qtype.to_be_bytes());
        q.extend_from_slice(&[0, 1]);
        q
    }

    /// (type, data) of each answer.
    fn answers(r: &[u8], qlen: usize) -> Vec<(u16, Vec<u8>)> {
        let count = u16::from_be_bytes([r[6], r[7]]) as usize;
        let mut i = qlen;
        let mut out = Vec::new();
        for _ in 0..count {
            let ty = u16::from_be_bytes([r[i + 2], r[i + 3]]);
            let len = u16::from_be_bytes([r[i + 10], r[i + 11]]) as usize;
            out.push((ty, r[i + 12..i + 12 + len].to_vec()));
            i += 12 + len;
        }
        out
    }

    #[test]
    fn names_answer_a_and_aaaa() {
        let mut dns = Dns::default();
        // A server needs a socket; any UDP socket stands in for the bridge's.
        dns.servers.push(server(&["ctrs1"], Place::Gateway([10, 5, 0, 1])));
        dns.register("ctrs1", ["web", "Alias"].iter(), [10, 5, 0, 2]);
        let v6 = [0xfd, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2];
        dns.register6("ctrs1", ["web", "Alias"].iter(), [10, 5, 0, 2], v6);
        dns.register("ctrs1", ["old"].iter(), [10, 5, 0, 3]);

        let q = query("web", 1);
        let answer = dns.says(0, &q).unwrap();
        assert_eq!(answers(&answer, q.len()), [(1, vec![10, 5, 0, 2])]);
        let mut expected = q.clone();
        expected[2..4].copy_from_slice(&[0x81, 0x80]);
        expected[7] = 1;
        expected.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 2, 88, 0, 4, 10, 5, 0, 2]);
        assert_eq!(answer, expected);
        let q = query("alias", 28);
        assert_eq!(answers(&dns.says(0, &q).unwrap(), q.len()), [(28, v6.to_vec())]);
        let q = query("web", 255);
        assert_eq!(answers(&dns.says(0, &q).unwrap(), q.len()).len(), 2);
        // An IPv4-only container: AAAA is answered, empty (NODATA).
        let q = query("old", 28);
        let r = dns.says(0, &q).unwrap();
        assert_eq!((r[3] & 0x0f, answers(&r, q.len()).len()), (0, 0));
        // Not a container: forwarded.
        assert!(dns.says(0, &query("example.com", 28)).is_none());
        // Gone with the container's IPv4 address.
        dns.unregister("ctrs1", [10, 5, 0, 2]);
        assert!(dns.says(0, &query("web", 28)).is_none());
        dns.forget_bridge("ctrs1");
        assert!(dns.servers.is_empty() && dns.names.is_empty() && dns.names6.is_empty());
    }

    fn pending() -> Pending {
        let question = b"\x03www\x07example\x03com\x00\x00\x01\x00\x01".to_vec();
        Pending {
            asked: vec![Asked { sock: socket(libc::SOCK_DGRAM).unwrap(), stream: None }],
            next: Default::default(),
            next_at: Instant::now() + super::FALLBACK_AFTER,
            from: None,
            our: 1,
            key: [0; 4],
            server: -1,
            client: Client::Udp(super::sockaddr([127, 0, 0, 1], 9), 512),
            id: 7,
            query: [&[0, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0], &question[..]].concat(),
            question,
            sent: Instant::now(),
            failure: None,
        }
    }

    #[test]
    fn one_client_cant_take_every_forwarded_slot() {
        let mut dns = Dns::default();
        dns.servers.push(server(&["ctrs0"], Place::Gateway([172, 17, 0, 1])));
        for _ in 0..super::MAX_PER_CLIENT {
            let mut p = pending();
            p.key = [172, 17, 0, 2];
            dns.pending.push(p);
        }
        let q = query("example.com", 1);
        let question = ctrs_dns::parse_question(&q).unwrap();
        let mut ask = |peer: [u8; 4]| {
            // Loopback as the resolver: sending always works.
            dns.forward(0, &q, &question, Client::Udp(super::sockaddr(peer, 4000), 512), peer, &[[127, 0, 0, 1]]);
            dns.pending.len()
        };
        assert_eq!(ask([172, 17, 0, 2]), super::MAX_PER_CLIENT, "that container's next lookup waits");
        assert_eq!(ask([172, 17, 0, 3]), super::MAX_PER_CLIENT + 1, "another container's goes out");
    }

    #[test]
    fn a_host_that_didnt_answer_isnt_dialled_again_at_once() {
        let mut dns = Dns { relay: true, ..Default::default() };
        // No host to dial in a test: the first try fails and backs off.
        assert!(dns.relay_stream(b"query").is_none());
        let until = dns.relay_down_until.expect("backing off");
        assert!(until > Instant::now());
        assert!(dns.relay_stream(b"query").is_none());
        assert_eq!(dns.relay_down_until, Some(until), "not tried again while backing off");
    }

    #[test]
    fn a_relayed_reply_is_whole_only_once_its_length_is_there() {
        use super::framed;
        assert_eq!(framed(&[]), None);
        assert_eq!(framed(&[0]), None);
        assert_eq!(framed(&[0, 3, 1, 2]), None);
        assert_eq!(framed(&[0, 3, 1, 2, 3]), Some(&[1u8, 2, 3][..]));
        assert_eq!(framed(&[0, 0]), Some(&[][..]));
    }

    #[test]
    fn a_lookup_waits_for_the_next_upstream_and_then_for_its_end() {
        let mut dns = Dns::default();
        assert_eq!(dns.timeout_ms(), -1, "nothing pending");
        dns.pending.push(pending());
        let t = dns.timeout_ms();
        assert!((4000..=4500).contains(&t), "{t}: no other upstream");
        let mut p = pending();
        p.next.push_back(super::Upstream::Host);
        dns.pending.push(p);
        let t = dns.timeout_ms();
        assert!((1..=1000).contains(&t), "{t}");
        // Past the wait the host is tried once, whatever comes of it.
        dns.pending[1].next_at = Instant::now();
        assert_eq!(dns.timeout_ms(), 0);
        dns.on_timer();
        assert!(dns.pending[1].next.is_empty() && dns.pending[1].asked.len() == 1, "the first may still answer");
        assert!(dns.timeout_ms() > 4000);
        dns.pending[1].sent -= super::FORWARD_TIMEOUT;
        assert_eq!(dns.timeout_ms(), 0);
        dns.on_timer();
        assert_eq!(dns.pending.len(), 1);
    }

    #[test]
    fn the_hosts_reply_goes_back_to_whoever_asked() {
        use std::net::UdpSocket;
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let std::net::SocketAddr::V4(addr) = client.local_addr().unwrap() else { panic!() };
        let mut dns = Dns::default();
        dns.servers.push(server(&["ctrs1"], Place::Gateway([10, 5, 0, 1])));
        let mut fds = [0; 2];
        // SAFETY: `fds` has room for the pair.
        assert_eq!(unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_NONBLOCK, 0, fds.as_mut_ptr()) }, 0);
        // SAFETY: fresh descriptors from socketpair.
        let (ours, host) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let fd: RawFd = ours.as_raw_fd();
        let mut p = pending();
        p.asked = vec![Asked { sock: ours, stream: Some((Vec::new(), Vec::new())) }];
        p.server = dns.servers[0].sock.as_raw_fd();
        p.client = Client::Udp(super::sockaddr(addr.ip().octets(), addr.port()), 512);
        let question = p.question.clone();
        dns.pending.push(p);
        let mut reply = vec![0, 1, 0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0];
        reply.extend_from_slice(&question);
        let mut frame = (reply.len() as u16).to_be_bytes().to_vec();
        frame.extend_from_slice(&reply);
        let send = |b: &[u8]| {
            // SAFETY: writing a buffer we own to our end of the pair.
            assert_eq!(unsafe { libc::write(host.as_raw_fd(), b.as_ptr().cast(), b.len()) }, b.len() as isize)
        };
        // Half a reply waits for the rest.
        send(&frame[..5]);
        dns.on_ready(fd, &[]);
        assert_eq!(dns.pending.len(), 1);
        send(&frame[5..]);
        dns.on_ready(fd, &[]);
        assert!(dns.pending.is_empty());
        let mut buf = [0u8; 512];
        let n = client.recv(&mut buf).unwrap();
        assert_eq!(&buf[..2], &[0, 7], "the client's own ID");
        assert_eq!(&buf[2..n], &reply[2..]);
    }

    #[test]
    fn response_must_match_the_whole_question() {
        let p = pending();
        let mut response = vec![0, 1, 0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0];
        response.extend_from_slice(&p.question);
        assert!(response_matches(&response, &p));

        let mut wrong_name = response.clone();
        wrong_name[12] = 3;
        wrong_name[13] = b'x';
        assert!(!response_matches(&wrong_name, &p));

        let mut wrong_type = response.clone();
        *wrong_type.last_mut().unwrap() = 6;
        assert!(!response_matches(&wrong_type, &p));

        let mut wrong_id = response.clone();
        wrong_id[0] = 9;
        assert!(!response_matches(&wrong_id, &p));

        response[2] = 0x01;
        assert!(!response_matches(&response, &p));
    }
}
