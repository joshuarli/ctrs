//! Just enough rtnetlink and nf_tables netlink to build Docker-style
//! networking without `ip` or `nft` binaries: bridges, veth pairs, addresses,
//! routes and one masquerade rule.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use super::sys;

#[path = "host_forward.rs"]
mod host_forward;
pub use host_forward::reconcile as host_forwarding;

const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const NLM_F_REQUEST: u16 = 0x1;
const NLM_F_ACK: u16 = 0x4;
const NLM_F_EXCL: u16 = 0x200;
const NLM_F_CREATE: u16 = 0x400;

const RTM_NEWLINK: u16 = 16;
const RTM_DELLINK: u16 = 17;
const RTM_SETLINK: u16 = 19;
const RTM_NEWADDR: u16 = 20;
const RTM_NEWROUTE: u16 = 24;
const RTM_DELROUTE: u16 = 25;
const NLM_F_REPLACE: u16 = 0x100;
const IFLA_ADDRESS: u16 = 1;
const IFLA_IFNAME: u16 = 3;
const IFLA_MTU: u16 = 4;
const IFLA_MASTER: u16 = 10;
const IFLA_PROTINFO: u16 = 12;
const IFLA_BRPORT_MODE: u16 = 4;
const IFLA_BRPORT_ISOLATED: u16 = 33;
const IFLA_LINKINFO: u16 = 18;
const IFLA_GROUP: u16 = 27;
const IFLA_NET_NS_FD: u16 = 28;
const IFLA_INFO_KIND: u16 = 1;
const IFLA_INFO_DATA: u16 = 2;
const VETH_INFO_PEER: u16 = 1;
const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const RTA_DST: u16 = 1;
const RTA_GATEWAY: u16 = 5;
const RTA_OIF: u16 = 4;

/// One netlink message under construction.
pub struct Msg {
    buf: Vec<u8>,
    nests: Vec<usize>,
}

fn pad(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

impl Msg {
    pub fn new(ty: u16, flags: u16) -> Msg {
        let mut buf = vec![0u8; 16];
        buf[4..6].copy_from_slice(&ty.to_ne_bytes());
        buf[6..8].copy_from_slice(&(flags | NLM_F_REQUEST).to_ne_bytes());
        Msg { buf, nests: Vec::new() }
    }

    pub fn raw(&mut self, bytes: &[u8]) -> &mut Self {
        self.buf.extend_from_slice(bytes);
        pad(&mut self.buf);
        self
    }

    pub fn attr(&mut self, ty: u16, data: &[u8]) -> &mut Self {
        self.buf.extend_from_slice(&((4 + data.len()) as u16).to_ne_bytes());
        self.buf.extend_from_slice(&ty.to_ne_bytes());
        self.buf.extend_from_slice(data);
        pad(&mut self.buf);
        self
    }

    pub fn attr_str(&mut self, ty: u16, s: &str) -> &mut Self {
        let mut v = s.as_bytes().to_vec();
        v.push(0);
        self.attr(ty, &v)
    }

    pub fn attr_u32(&mut self, ty: u16, v: u32) -> &mut Self {
        self.attr(ty, &v.to_ne_bytes())
    }

    /// nf_tables attributes are big-endian.
    pub fn attr_be32(&mut self, ty: u16, v: u32) -> &mut Self {
        self.attr(ty, &v.to_be_bytes())
    }

    pub fn nest(&mut self, ty: u16) -> &mut Self {
        self.nests.push(self.buf.len());
        self.buf.extend_from_slice(&[0, 0]);
        self.buf.extend_from_slice(&(ty | 0x8000).to_ne_bytes()); // NLA_F_NESTED
        self
    }

    pub fn end(&mut self) -> &mut Self {
        let start = self.nests.pop().expect("nest() before end()");
        let len = (self.buf.len() - start) as u16;
        self.buf[start..start + 2].copy_from_slice(&len.to_ne_bytes());
        self
    }

    fn finish(&mut self, seq: u32) -> &[u8] {
        let len = self.buf.len() as u32;
        self.buf[0..4].copy_from_slice(&len.to_ne_bytes());
        self.buf[8..12].copy_from_slice(&seq.to_ne_bytes());
        &self.buf
    }
}

pub struct Netlink {
    fd: OwnedFd,
    seq: u32,
    buf: Vec<u8>,
}

impl Netlink {
    /// A socket in the calling thread's current network namespace.
    pub fn open(protocol: i32) -> io::Result<Netlink> {
        // SAFETY: plain socket creation; owned immediately.
        let fd = sys::check(unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, protocol) } as _, "netlink")?;
        // SAFETY: `fd` is a fresh descriptor that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        Ok(Netlink { fd, seq: 1, buf: vec![0u8; 16 * 1024] })
    }

    /// A route socket inside another network namespace: entered just long
    /// enough to create the socket, which stays bound to that namespace.
    pub fn open_in(netns: &std::fs::File) -> io::Result<Netlink> {
        let own = std::fs::File::open("/proc/self/ns/net")?;
        sys::setns(netns.as_raw_fd(), libc::CLONE_NEWNET)?;
        let nl = Netlink::open(libc::NETLINK_ROUTE);
        sys::setns(own.as_raw_fd(), libc::CLONE_NEWNET)?;
        nl
    }

    /// Sends messages (one batch) and waits for every acknowledgement.
    pub fn request(&mut self, msgs: &mut [Msg]) -> io::Result<()> {
        let mut out = Vec::new();
        let first = self.seq;
        for m in msgs.iter_mut() {
            out.extend_from_slice(m.finish(self.seq));
            self.seq += 1;
        }
        // SAFETY: sending a buffer we own on a socket we own (to the kernel).
        sys::check(unsafe { libc::send(self.fd.as_raw_fd(), out.as_ptr().cast(), out.len(), 0) } as _, "netlink send")?;
        let mut acked = 0;
        let want = msgs.iter().filter(|m| u16::from_ne_bytes([m.buf[6], m.buf[7]]) & NLM_F_ACK != 0).count();
        while acked < want {
            // SAFETY: receiving into a buffer we own.
            let n = sys::check(unsafe { libc::recv(self.fd.as_raw_fd(), self.buf.as_mut_ptr().cast(), self.buf.len(), 0) } as _, "netlink recv")? as usize;
            let mut off = 0;
            while off + 16 <= n {
                let len = u32::from_ne_bytes(self.buf[off..off + 4].try_into().expect("4")) as usize;
                let ty = u16::from_ne_bytes(self.buf[off + 4..off + 6].try_into().expect("2"));
                let seq = u32::from_ne_bytes(self.buf[off + 8..off + 12].try_into().expect("4"));
                if len < 16 || off + len > n {
                    break;
                }
                if ty == NLMSG_ERROR && seq >= first && seq < self.seq {
                    let code = i32::from_ne_bytes(self.buf[off + 16..off + 20].try_into().expect("4"));
                    acked += 1;
                    if code != 0 {
                        return Err(io::Error::from_raw_os_error(-code));
                    }
                } else if ty == NLMSG_DONE {
                    acked = want;
                }
                off += (len + 3) & !3;
            }
        }
        Ok(())
    }
}

/// `struct ifinfomsg`.
fn ifinfo(index: i32, flags: u32, change: u32) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[0] = libc::AF_UNSPEC as u8;
    b[4..8].copy_from_slice(&index.to_ne_bytes());
    b[8..12].copy_from_slice(&flags.to_ne_bytes());
    b[12..16].copy_from_slice(&change.to_ne_bytes());
    b
}

/// Creates bridge `name` with a MAC address of its own. Without one a Linux
/// bridge takes the lowest address among its ports, so the gateway's MAC
/// changed whenever a container joined or left: every other container's ARP
/// entry for it went stale, and their connections stalled, were reset or
/// broke mid-TLS until it was asked again. Docker gives its bridges an
/// address for the same reason. A bridge left by an earlier run without
/// one (a Linux host) gets one too.
pub fn create_bridge(nl: &mut Netlink, name: &str) -> io::Result<()> {
    match nl.request(&mut [new_bridge(name, bridge_mac(random_bytes()))]) {
        Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {
            let sys = |f: &str| std::fs::read_to_string(format!("/sys/class/net/{name}/{f}")).unwrap_or_default().trim().to_owned();
            let ours = sys("netdev_group").parse::<u32>().ok() == Some(BRIDGE_GROUP) || name.starts_with("ctrs");
            if !ours {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, if std::path::Path::new(&format!("/sys/class/net/{name}/bridge")).is_dir() {
                    format!("existing bridge {name} is not one ctrs made")
                } else {
                    format!("existing interface {name} is not a bridge")
                }));
            }
            let mut m = Msg::new(RTM_NEWLINK, NLM_F_ACK);
            m.raw(&ifinfo(index_of(name)?, 0, 0)).attr_u32(IFLA_GROUP, BRIDGE_GROUP);
            // NET_ADDR_SET (3): someone set it, so it no longer follows the ports.
            if sys("addr_assign_type") != "3" {
                m.attr(IFLA_ADDRESS, &bridge_mac(random_bytes()));
            }
            nl.request(&mut [m])
        }
        r => r,
    }
}

fn new_bridge(name: &str, mac: [u8; 6]) -> Msg {
    let mut m = Msg::new(RTM_NEWLINK, NLM_F_ACK | NLM_F_CREATE | NLM_F_EXCL);
    m.raw(&ifinfo(0, 0, 0)).attr_str(IFLA_IFNAME, name).attr(IFLA_ADDRESS, &mac).attr_u32(IFLA_GROUP, BRIDGE_GROUP);
    m.nest(IFLA_LINKINFO).attr_str(IFLA_INFO_KIND, "bridge").end();
    m
}

/// Whether `name` is a bridge ctrs made: in its device group.
pub fn is_ctrs_bridge(name: &str) -> bool {
    std::fs::read_to_string(format!("/sys/class/net/{name}/netdev_group")).ok().and_then(|g| g.trim().parse::<u32>().ok()) == Some(BRIDGE_GROUP)
}

/// `b` as a locally administered unicast MAC address.
fn bridge_mac(mut b: [u8; 6]) -> [u8; 6] {
    b[0] = (b[0] & 0xfc) | 0x02;
    b
}

fn random_bytes() -> [u8; 6] {
    let mut b = [0u8; 6];
    let _ = std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b));
    b
}

/// Creates a veth pair: `host` stays here, attached to `bridge` and up; its
/// peer is created straight inside `netns` as `peer`. The kernel picks the
/// peer's interface index: a new namespace is not always only lo (with ipip
/// or gre loaded it has tunl0, gre0 … too), so it is looked up by name.
pub fn create_veth(nl: &mut Netlink, host: &str, bridge_index: i32, netns: &std::fs::File, mtu: u32, peer: &str, peer_mac: Option<[u8; 6]>, port: Port) -> io::Result<()> {
    let mut m = Msg::new(RTM_NEWLINK, NLM_F_ACK | NLM_F_CREATE | NLM_F_EXCL);
    m.raw(&ifinfo(0, libc::IFF_UP as u32, libc::IFF_UP as u32)).attr_str(IFLA_IFNAME, host).attr_u32(IFLA_MASTER, bridge_index as u32);
    m.attr_u32(IFLA_MTU, mtu);
    m.nest(IFLA_LINKINFO).attr_str(IFLA_INFO_KIND, "veth");
    m.nest(IFLA_INFO_DATA).nest(VETH_INFO_PEER);
    m.raw(&ifinfo(0, 0, 0)).attr_str(IFLA_IFNAME, peer).attr_u32(IFLA_NET_NS_FD, netns.as_raw_fd() as u32).attr_u32(IFLA_MTU, mtu);
    if let Some(mac) = peer_mac {
        m.attr(IFLA_ADDRESS, &mac);
    }
    m.end().end().end();
    nl.request(&mut [m])?;
    nl.request(&mut [bridge_port(index_of(host)?, port)])
}

/// How a container's bridge port forwards to the bridge's other ports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Port {
    /// To every port.
    Open,
    /// To no other isolated port: Docker's `enable_icc=false`.
    Isolated,
}

/// Hairpin mode on bridge port `index`: the bridge may send a frame back out
/// of the port it came in by. A container's connection to its own published
/// port at the gateway is DNATed back to it on the same bridge (bridged
/// DNAT, br_netfilter), so it leaves by the port it arrived on. An isolated
/// port is Docker's `enable_icc=false`: the bridge forwards nothing between
/// it and another isolated port, as Docker's rule drops what goes from its
/// bridge to itself.
fn bridge_port(index: i32, port: Port) -> Msg {
    let mut info = ifinfo(index, 0, 0);
    info[0] = libc::AF_BRIDGE as u8;
    let mut m = Msg::new(RTM_SETLINK, NLM_F_ACK);
    m.raw(&info).nest(IFLA_PROTINFO).attr(IFLA_BRPORT_MODE, &[1]);
    if port == Port::Isolated {
        m.attr(IFLA_BRPORT_ISOLATED, &[1]);
    }
    m.end();
    m
}

pub fn delete_link(nl: &mut Netlink, name: &str) -> io::Result<()> {
    let mut m = Msg::new(RTM_DELLINK, NLM_F_ACK);
    m.raw(&ifinfo(0, 0, 0)).attr_str(IFLA_IFNAME, name);
    nl.request(&mut [m])
}

pub fn set_up(nl: &mut Netlink, index: i32) -> io::Result<()> {
    let mut m = Msg::new(RTM_NEWLINK, NLM_F_ACK);
    m.raw(&ifinfo(index, libc::IFF_UP as u32, libc::IFF_UP as u32));
    nl.request(&mut [m])
}

pub fn add_address(nl: &mut Netlink, index: i32, addr: [u8; 4], prefix: u8) -> io::Result<()> {
    let mut m = Msg::new(RTM_NEWADDR, NLM_F_ACK | NLM_F_CREATE | NLM_F_EXCL);
    // struct ifaddrmsg: family, prefixlen, flags, scope, index.
    let mut ifa = [0u8; 8];
    ifa[0] = libc::AF_INET as u8;
    ifa[1] = prefix;
    ifa[4..8].copy_from_slice(&(index as u32).to_ne_bytes());
    m.raw(&ifa).attr(IFA_LOCAL, &addr).attr(IFA_ADDRESS, &addr);
    match nl.request(&mut [m]) {
        Err(e) if e.raw_os_error() == Some(libc::EEXIST) => Ok(()),
        r => r,
    }
}

/// An IPv6 address, usable at once: no duplicate address detection, which
/// would leave it tentative (not usable as a source) for about a second.
/// ctrs hands out every address on its networks, so none can be taken.
pub fn add_address6(nl: &mut Netlink, index: i32, addr: [u8; 16], prefix: u8) -> io::Result<()> {
    const IFA_F_NODAD: u8 = 0x02;
    let mut m = Msg::new(RTM_NEWADDR, NLM_F_ACK | NLM_F_CREATE | NLM_F_EXCL);
    let mut ifa = [0u8; 8];
    ifa[0] = libc::AF_INET6 as u8;
    ifa[1] = prefix;
    ifa[2] = IFA_F_NODAD;
    ifa[4..8].copy_from_slice(&(index as u32).to_ne_bytes());
    m.raw(&ifa).attr(IFA_LOCAL, &addr).attr(IFA_ADDRESS, &addr);
    match nl.request(&mut [m]) {
        Err(e) if e.raw_os_error() == Some(libc::EEXIST) => Ok(()),
        r => r,
    }
}

/// The IPv6 default route through `gateway` on `index`. The first network
/// with IPv6 a container joins keeps it: a second one is EEXIST, left be.
pub fn add_default_route(nl: &mut Netlink, index: i32, gateway: [u8; 4]) -> io::Result<()> {
    let mut m = Msg::new(RTM_NEWROUTE, NLM_F_ACK | NLM_F_CREATE);
    // struct rtmsg: family, dst_len, src_len, tos, table, protocol, scope, type, flags.
    let mut rt = [0u8; 12];
    rt[0] = libc::AF_INET as u8;
    rt[4] = libc::RT_TABLE_MAIN;
    rt[5] = libc::RTPROT_BOOT;
    rt[6] = libc::RT_SCOPE_UNIVERSE;
    rt[7] = libc::RTN_UNICAST;
    m.raw(&rt).attr(RTA_GATEWAY, &gateway).attr_u32(RTA_OIF, index as u32);
    match nl.request(&mut [m]) {
        Err(e) if e.raw_os_error() == Some(libc::EEXIST) => Ok(()),
        r => r,
    }
}

/// Makes `gateway` the interface's default route, replacing any other: how
/// the container's default gateway moves between endpoints.
pub fn set_default_route(nl: &mut Netlink, index: i32, gateway: [u8; 4]) -> io::Result<()> {
    let mut m = Msg::new(RTM_NEWROUTE, NLM_F_ACK | NLM_F_CREATE | NLM_F_REPLACE);
    // struct rtmsg: family, dst_len, src_len, tos, table, protocol, scope, type, flags.
    let mut rt = [0u8; 12];
    rt[0] = libc::AF_INET as u8;
    rt[4] = libc::RT_TABLE_MAIN;
    rt[5] = libc::RTPROT_BOOT;
    rt[6] = libc::RT_SCOPE_UNIVERSE;
    rt[7] = libc::RTN_UNICAST;
    m.raw(&rt).attr(RTA_GATEWAY, &gateway).attr_u32(RTA_OIF, index as u32);
    nl.request(&mut [m])
}

/// Makes `gateway` the interface's default IPv6 route, replacing any other.
pub fn set_default_route6(nl: &mut Netlink, index: i32, gateway: [u8; 16]) -> io::Result<()> {
    let mut m = Msg::new(RTM_NEWROUTE, NLM_F_ACK | NLM_F_CREATE | NLM_F_REPLACE);
    let mut rt = [0u8; 12];
    rt[0] = libc::AF_INET6 as u8;
    rt[4] = libc::RT_TABLE_MAIN;
    rt[5] = libc::RTPROT_BOOT;
    rt[6] = libc::RT_SCOPE_UNIVERSE;
    rt[7] = libc::RTN_UNICAST;
    m.raw(&rt).attr(RTA_GATEWAY, &gateway).attr_u32(RTA_OIF, index as u32);
    nl.request(&mut [m])
}

/// Adds (or replaces) the route `dst/prefix via gateway`, or removes it.
/// Removing one that isn't there is fine.
pub fn set_route(nl: &mut Netlink, dst: [u8; 4], prefix: u8, gateway: [u8; 4], add: bool) -> io::Result<()> {
    let mut m = if add { Msg::new(RTM_NEWROUTE, NLM_F_ACK | NLM_F_CREATE | NLM_F_REPLACE) } else { Msg::new(RTM_DELROUTE, NLM_F_ACK) };
    let mut rt = [0u8; 12];
    rt[0] = libc::AF_INET as u8;
    rt[1] = prefix;
    rt[4] = libc::RT_TABLE_MAIN;
    rt[5] = libc::RTPROT_BOOT;
    rt[6] = libc::RT_SCOPE_UNIVERSE;
    rt[7] = libc::RTN_UNICAST;
    m.raw(&rt).attr(RTA_DST, &dst);
    if add {
        m.attr(RTA_GATEWAY, &gateway);
    }
    match nl.request(&mut [m]) {
        Err(e) if !add && e.raw_os_error() == Some(libc::ESRCH) => Ok(()),
        r => r,
    }
}

/// `index_of` inside another network namespace.
pub fn index_in(netns: &std::fs::File, name: &str) -> io::Result<i32> {
    in_netns(netns, || index_of(name))
}

/// Runs `f` with this thread in `netns`, then back in its own.
pub fn in_netns<T>(netns: &std::fs::File, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let own = std::fs::File::open("/proc/self/ns/net")?;
    sys::setns(netns.as_raw_fd(), libc::CLONE_NEWNET)?;
    let r = f();
    sys::setns(own.as_raw_fd(), libc::CLONE_NEWNET)?;
    r
}

pub fn index_of(name: &str) -> io::Result<i32> {
    let c = std::ffi::CString::new(name).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: valid NUL-terminated name.
    let i = unsafe { libc::if_nametoindex(c.as_ptr()) };
    if i == 0 {
        return Err(io::Error::new(io::ErrorKind::NotFound, format!("no interface {name}")));
    }
    Ok(i as i32)
}

// nf_tables, through NETLINK_NETFILTER.
const NFNL_SUBSYS_NFTABLES: u16 = 10;
const NFNL_MSG_BATCH_BEGIN: u16 = 0x10;
const NFNL_MSG_BATCH_END: u16 = 0x11;
const NFT_MSG_NEWTABLE: u16 = 0;
/// Like DELTABLE, but no error when there is no such table (Linux 6.3+).
const NFT_MSG_DESTROYTABLE: u16 = 26;
const NFT_MSG_NEWCHAIN: u16 = 3;
const NFT_MSG_NEWRULE: u16 = 6;

fn nfgen(family: u8, res_id: u16) -> [u8; 4] {
    let mut b = [0u8; 4];
    b[0] = family;
    b[2..4].copy_from_slice(&res_id.to_be_bytes());
    b
}

fn nft(msg: u16, flags: u16) -> Msg {
    nft_in(libc::NFPROTO_IPV4 as u8, msg, flags)
}

/// An nf_tables message for a table of `family` (NFPROTO_IPV4 or _IPV6).
fn nft_in(family: u8, msg: u16, flags: u16) -> Msg {
    let mut m = Msg::new((NFNL_SUBSYS_NFTABLES << 8) | msg, flags);
    m.raw(&nfgen(family, 0));
    m
}

/// A nat chain on `hook` (NF_INET_*) at `priority`.
fn nat_chain(name: &str, hook: u32, priority: i32) -> Msg {
    nat_chain_in("ctrs", name, hook, priority)
}

fn nat_chain_in(table: &str, name: &str, hook: u32, priority: i32) -> Msg {
    let mut chain = nft(NFT_MSG_NEWCHAIN, NLM_F_ACK | NLM_F_CREATE);
    chain.attr_str(1, table).attr_str(3, name);
    chain.nest(4).attr_be32(1, hook).attr_be32(2, priority as u32).end();
    chain.attr_be32(5, 1).attr_str(7, "nat");
    chain
}

pub use ctrs_proto::BRIDGE_GROUP;

/// Which side of a packet [`match_bridges`] looks at.
#[derive(Clone, Copy)]
enum Side {
    In,
    Out,
}

/// `iifgroup|oifgroup ==|!= ctrs`: the packet came in by, or goes out by,
/// one of ctrs's bridges, or not.
fn match_bridges(rule: &mut Msg, side: Side, eq: bool) {
    // meta iifgroup (NFT_META_IIFGROUP is 21) / oifgroup (22) => reg 1
    let key = match side {
        Side::In => 21,
        Side::Out => 22,
    };
    rule.nest(1).attr_str(1, "meta").nest(2).attr_be32(1, 1).attr_be32(2, key).end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, if eq { 0 } else { 1 }).nest(3).attr(1, &BRIDGE_GROUP.to_ne_bytes()).end().end().end();
}

/// One of ctrs's bridges, as the filters know it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bridge {
    pub name: String,
    /// Its own IPv4 address, when it has one, and its network's prefix.
    pub gateway: Option<([u8; 4], u8)>,
    /// Its IPv6 subnet, when it has one.
    pub subnet6: Option<([u8; 16], u8)>,
    /// `--internal`: its containers start nothing beyond it.
    pub internal: bool,
}

impl Bridge {
    /// The name as the kernel compares it: IFNAMSIZ, NUL-padded.
    fn ifname(&self) -> [u8; 16] {
        let mut full = [0u8; 16];
        let n = self.name.len().min(15);
        full[..n].copy_from_slice(&self.name.as_bytes()[..n]);
        full
    }
}

/// Matches one interface by its whole name (`eq`), or every other one.
fn match_ifname(rule: &mut Msg, side: Side, name: &[u8; 16], eq: bool) {
    // meta iifname (NFT_META_IIFNAME is 6) / oifname (7) => reg 1
    let key = match side {
        Side::In => 6,
        Side::Out => 7,
    };
    rule.nest(1).attr_str(1, "meta").nest(2).attr_be32(1, 1).attr_be32(2, key).end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, if eq { 0 } else { 1 }).nest(3).attr(1, name).end().end().end();
}

/// Matches packets whose address is outside `net/prefix`: the source (`In`)
/// or the destination (`Out`), IPv4 or IPv6 by the length of `net`.
fn match_outside(rule: &mut Msg, side: Side, net: &[u8], prefix: u8) {
    let len = net.len();
    let offset = match (side, len) {
        (Side::In, 4) => 12,
        (Side::Out, 4) => 16,
        (Side::In, _) => 8,
        (Side::Out, _) => 24,
    };
    let mask: Vec<u8> = (0..len).map(|i| !0xffu8.checked_shr(u32::from(prefix).saturating_sub(i as u32 * 8)).unwrap_or(0)).collect();
    let net: Vec<u8> = net.iter().zip(&mask).map(|(a, m)| a & m).collect();
    // payload network header + offset => reg 1; reg 1 &= mask; cmp neq net
    rule.nest(1).attr_str(1, "payload").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, offset).attr_be32(4, len as u32).end().end();
    rule.nest(1).attr_str(1, "bitwise").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, len as u32);
    rule.nest(4).attr(1, &mask).end().nest(5).attr(1, &vec![0; len]).end().end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 1).nest(3).attr(1, &net).end().end().end();
}

/// Matches packets that answer no connection: `ct state & (established|related) == 0`.
fn match_new(rule: &mut Msg) {
    rule.nest(1).attr_str(1, "ct").nest(2).attr_be32(1, 1).attr_be32(2, 0).end().end();
    rule.nest(1).attr_str(1, "bitwise").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, 4);
    rule.nest(4).attr(1, &(CT_ESTABLISHED | CT_RELATED).to_ne_bytes()).end().nest(5).attr(1, &0u32.to_ne_bytes()).end().end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &0u32.to_ne_bytes()).end().end().end();
}

/// Drops what comes in by `b` and matches `build`.
fn drop_from(family: u8, chain: &str, b: &Bridge, build: &dyn Fn(&mut Msg)) -> Msg {
    let mut rule = nft_in(family, NFT_MSG_NEWRULE, NLM_F_ACK | NLM_F_CREATE | 0x800);
    rule.attr_str(1, "ctrs").attr_str(2, chain);
    rule.nest(4);
    match_ifname(&mut rule, Side::In, &b.ifname(), true);
    build(&mut rule);
    rule.nest(1).attr_str(1, "immediate").nest(2).attr_be32(1, 0).nest(2).nest(2).attr_be32(1, libc::NF_DROP as u32).end().end().end().end();
    rule.end();
    rule
}

/// What a container on an `--internal` network may reach on this machine:
///
/// ```text
/// iifname <bridge> ip saddr != <subnet> drop     # no address: iifname <bridge> drop
/// iifname <bridge> ip daddr != <gateway> ct state & (established|related) == 0 drop
/// iifname <bridge> tcp dport <relay> drop        # the VM: host.docker.internal
/// ```
///
/// Its network has no default route, but a container with NET_ADMIN can add
/// one. Without these it would reach the other bridges' DNS, which asks
/// outside, and through the relay the Mac's loopback. With a forged source
/// address it would have this machine answer to wherever it likes. Replies
/// pass to any address: this machine reaches a published port from its own.
fn internal_guard(b: &Bridge, relay: Option<u16>) -> Vec<Msg> {
    let rule = |build: &dyn Fn(&mut Msg)| drop_from(libc::NFPROTO_IPV4 as u8, "input", b, build);
    let Some((gateway, prefix)) = b.gateway else { return vec![rule(&|_| {})] };
    let mut msgs = vec![rule(&|r| match_outside(r, Side::In, &gateway, prefix)), rule(&|r| {
        match_outside(r, Side::Out, &gateway, 32);
        match_new(r);
    })];
    msgs.extend(relay.map(|port| {
        rule(&|r| {
            // meta l4proto => reg 1; cmp eq tcp
            r.nest(1).attr_str(1, "meta").nest(2).attr_be32(1, 1).attr_be32(2, 16).end().end();
            r.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &[libc::IPPROTO_TCP as u8]).end().end().end();
            // payload transport header + 2 (dport), 2 bytes => reg 1; cmp eq port
            r.nest(1).attr_str(1, "payload").nest(2).attr_be32(1, 1).attr_be32(2, 2).attr_be32(3, 2).attr_be32(4, 2).end().end();
            r.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &port.to_be_bytes()).end().end().end();
        })
    }));
    msgs
}

/// The same for IPv6, in a chain of its own:
///
/// ```text
/// iifname <bridge> ip6 saddr != { <subnet>, fe80::/10, :: } drop    # no subnet: iifname <bridge> drop
/// iifname <bridge> ip6 daddr != { <subnet>, fe80::/10, ff00::/8 } ct state & (established|related) == 0 drop
/// ```
///
/// The link-local, unspecified and multicast addresses are neighbour
/// discovery's.
fn internal_guard6(bridges: &[Bridge]) -> Vec<Msg> {
    let v6 = libc::NFPROTO_IPV6 as u8;
    let mut chain = nft_in(v6, NFT_MSG_NEWCHAIN, NLM_F_ACK | NLM_F_CREATE);
    chain.attr_str(1, "ctrs").attr_str(3, "input");
    chain.nest(4).attr_be32(1, 1).attr_be32(2, 0).end(); // NF_INET_LOCAL_IN, priority 0
    chain.attr_be32(5, 1).attr_str(7, "filter");
    let (link_local, multicast) = ([0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], [0xff, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    let mut msgs = vec![chain];
    for b in bridges.iter().filter(|b| b.internal) {
        let Some((subnet, prefix)) = b.subnet6 else {
            msgs.push(drop_from(v6, "input", b, &|_| {}));
            continue;
        };
        let outside = |r: &mut Msg, side, other: [u8; 16], other_prefix| {
            match_outside(r, side, &subnet, prefix);
            match_outside(r, side, &link_local, 10);
            match_outside(r, side, &other, other_prefix);
        };
        msgs.push(drop_from(v6, "input", b, &|r| outside(r, Side::In, [0; 16], 128)));
        msgs.push(drop_from(v6, "input", b, &|r| {
            outside(r, Side::Out, multicast, 8);
            match_new(r);
        }));
    }
    msgs
}

/// `ip daddr <addr> tcp redirect to :<port>`: connections to `addr` (any
/// port) go to a local listener, which can read the original port back.
/// With `from_bridges`, only packets arriving on a ctrs bridge match
/// (`iifgroup ctrs`): the redirect leads to the host's loopback, which
/// nothing on the uplink (the LAN, on a Linux host) may reach.
fn redirect_rule(chain: &str, addr: [u8; 4], port: u16, from_bridges: bool) -> Msg {
    let mut rule = nft(NFT_MSG_NEWRULE, NLM_F_ACK | NLM_F_CREATE | 0x800);
    rule.attr_str(1, "ctrs").attr_str(2, chain);
    rule.nest(4);
    if from_bridges {
        match_bridges(&mut rule, Side::In, true);
    }
    // meta l4proto => reg 1; cmp eq tcp
    rule.nest(1).attr_str(1, "meta").nest(2).attr_be32(1, 1).attr_be32(2, 16).end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &[libc::IPPROTO_TCP as u8]).end().end().end();
    // payload network header + 16 (daddr), 4 bytes => reg 1; cmp eq addr
    rule.nest(1).attr_str(1, "payload").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, 16).attr_be32(4, 4).end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &addr).end().end().end();
    // immediate reg 1 = port; redir to it
    rule.nest(1).attr_str(1, "immediate").nest(2).attr_be32(1, 1).nest(2).attr(1, &port.to_be_bytes()).end().end().end();
    rule.nest(1).attr_str(1, "redir").nest(2).attr_be32(1, 1).end().end();
    rule.end();
    rule
}

/// `iifgroup ctrs ip daddr <addr> udp dport 53 redirect to :53`: DNS
/// sent to the host's address goes to the embedded DNS on the receiving
/// bridge's gateway. A kind node rewrites its resolv.conf from 127.0.0.11 to
/// host.docker.internal's address for its pods, expecting the engine's DNS
/// there, as Docker Desktop has it.
fn dns_redirect_rule(addr: [u8; 4]) -> Msg {
    let mut rule = nft(NFT_MSG_NEWRULE, NLM_F_ACK | NLM_F_CREATE | 0x800);
    rule.attr_str(1, "ctrs").attr_str(2, "prerouting");
    rule.nest(4);
    match_bridges(&mut rule, Side::In, true);
    // meta l4proto => reg 1; cmp eq udp
    rule.nest(1).attr_str(1, "meta").nest(2).attr_be32(1, 1).attr_be32(2, 16).end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &[libc::IPPROTO_UDP as u8]).end().end().end();
    rule.nest(1).attr_str(1, "payload").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, 16).attr_be32(4, 4).end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &addr).end().end().end();
    // payload transport header + 2 (dport), 2 bytes => reg 1; cmp eq 53
    rule.nest(1).attr_str(1, "payload").nest(2).attr_be32(1, 1).attr_be32(2, 2).attr_be32(3, 2).attr_be32(4, 2).end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &53u16.to_be_bytes()).end().end().end();
    rule.nest(1).attr_str(1, "immediate").nest(2).attr_be32(1, 1).nest(2).attr(1, &53u16.to_be_bytes()).end().end().end();
    rule.nest(1).attr_str(1, "redir").nest(2).attr_be32(1, 1).end().end();
    rule.end();
    rule
}

/// Where a Linux host's agent answers DNS for a bridge's gateway: ports of
/// its own, as port 53 there would keep any DNS server of the host's, and a
/// container that publishes one, from port 53 of every address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsPorts {
    pub bridge: String,
    pub gateway: [u8; 4],
    pub udp: u16,
    pub tcp: u16,
}

/// `iifname <bridge> ip daddr <gateway> <udp|tcp> dport 53 redirect to :<port>`:
/// DNS that containers send to their network's gateway, on a Linux host.
fn gateway_dns_rule(d: &DnsPorts, protocol: libc::c_int, port: u16) -> Msg {
    let mut rule = nft(NFT_MSG_NEWRULE, NLM_F_ACK | NLM_F_CREATE | 0x800);
    rule.attr_str(1, "ctrs").attr_str(2, "prerouting");
    rule.nest(4);
    // meta iifname => reg 1; cmp eq the whole name (IFNAMSIZ, NUL-padded)
    let mut name = [0u8; 16];
    let n = d.bridge.len().min(15);
    name[..n].copy_from_slice(&d.bridge.as_bytes()[..n]);
    rule.nest(1).attr_str(1, "meta").nest(2).attr_be32(1, 1).attr_be32(2, 6).end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &name).end().end().end();
    // payload network header + 16 (daddr), 4 bytes => reg 1; cmp eq the gateway
    rule.nest(1).attr_str(1, "payload").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, 16).attr_be32(4, 4).end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &d.gateway).end().end().end();
    // meta l4proto => reg 1; cmp eq the protocol
    rule.nest(1).attr_str(1, "meta").nest(2).attr_be32(1, 1).attr_be32(2, 16).end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &[protocol as u8]).end().end().end();
    // payload transport header + 2 (dport), 2 bytes => reg 1; cmp eq 53
    rule.nest(1).attr_str(1, "payload").nest(2).attr_be32(1, 1).attr_be32(2, 2).attr_be32(3, 2).attr_be32(4, 2).end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &53u16.to_be_bytes()).end().end().end();
    // immediate reg 1 = port; redir to it
    rule.nest(1).attr_str(1, "immediate").nest(2).attr_be32(1, 1).nest(2).attr(1, &port.to_be_bytes()).end().end().end();
    rule.nest(1).attr_str(1, "redir").nest(2).attr_be32(1, 1).end().end();
    rule.end();
    rule
}

/// `iifgroup ctrs <udp|tcp> dport 53 fib daddr . iif type local accept`: DNS
/// for the gateway of the bridge it came in by stays with the embedded DNS
/// there, which is the nameserver of the default bridge's containers, when
/// a port 53 published on every address is forwarded from the bridges.
fn own_gateway_dns_rule(protocol: libc::c_int) -> Msg {
    let mut rule = nft(NFT_MSG_NEWRULE, NLM_F_ACK | NLM_F_CREATE | 0x800);
    rule.attr_str(1, "ctrs").attr_str(2, "prerouting");
    rule.nest(4);
    match_bridges(&mut rule, Side::In, true);
    rule.nest(1).attr_str(1, "meta").nest(2).attr_be32(1, 1).attr_be32(2, 16).end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &[protocol as u8]).end().end().end();
    rule.nest(1).attr_str(1, "payload").nest(2).attr_be32(1, 1).attr_be32(2, 2).attr_be32(3, 2).attr_be32(4, 2).end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &53u16.to_be_bytes()).end().end().end();
    // fib daddr . iif type => reg 1 (RESULT = ADDRTYPE 3, FLAGS = DADDR 2 | IIF 8); cmp eq RTN_LOCAL
    rule.nest(1).attr_str(1, "fib").nest(2).attr_be32(1, 1).attr_be32(2, 3).attr_be32(3, 2 | 8).end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &2u32.to_ne_bytes()).end().end().end();
    rule.nest(1).attr_str(1, "immediate").nest(2).attr_be32(1, 0).nest(2).nest(2).attr_be32(1, libc::NF_ACCEPT as u32).end().end().end().end();
    rule.end();
    rule
}

/// A published port forwarded in the kernel. `host_ip` 0.0.0.0 means any
/// address of this machine but loopback (`fib daddr type local`, as Docker
/// matches it, and `ip daddr != 127.0.0.0/8`): the host's own loopback
/// connections are relayed by the daemon, which reaches the container
/// itself, so no bridge needs `route_localnet`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dnat {
    pub udp: bool,
    pub host_ip: [u8; 4],
    pub host_port: u16,
    pub to_ip: [u8; 4],
    pub to_port: u16,
}

/// Where the packets a published port's DNAT rule takes come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// Anywhere: a Linux host's LAN and the host itself.
    Anywhere,
    /// One peer on one interface: in the VM, the Mac (`ip saddr`, its
    /// address on the NAT network) on the uplink (`iif`).
    Peer { iif: i32, saddr: [u8; 4] },
    /// The containers: any ctrs bridge (`iifgroup ctrs`).
    Bridges,
}

/// `[ip daddr <host_ip> | fib daddr type local ip daddr != 127.0.0.0/8]
/// <tcp|udp> dport <host_port> dnat to <to_ip>:<to_port>`, matching only
/// packets from `source`.
fn dnat_rule_from(chain: &str, d: &Dnat, source: Source) -> Msg {
    dnat_rule_in("ctrs", chain, d, source)
}

fn dnat_rule_in(table: &str, chain: &str, d: &Dnat, source: Source) -> Msg {
    let mut rule = nft(NFT_MSG_NEWRULE, NLM_F_ACK | NLM_F_CREATE | 0x800);
    rule.attr_str(1, table).attr_str(2, chain);
    rule.nest(4);
    match source {
        Source::Anywhere => {}
        Source::Peer { iif, saddr } => {
            // meta iif (NFT_META_IIF is 4) => reg 1; cmp eq the interface index
            rule.nest(1).attr_str(1, "meta").nest(2).attr_be32(1, 1).attr_be32(2, 4).end().end();
            rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &(iif as u32).to_ne_bytes()).end().end().end();
            // payload network header + 12 (saddr), 4 bytes => reg 1; cmp eq saddr
            rule.nest(1).attr_str(1, "payload").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, 12).attr_be32(4, 4).end().end();
            rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &saddr).end().end().end();
        }
        Source::Bridges => {
            // meta iifname (NFT_META_IIFNAME is 6) => reg 1; cmp eq the "ctrs" prefix
            match_bridges(&mut rule, Side::In, true);
        }
    }
    if d.host_ip == [0; 4] {
        // fib daddr type => reg 1 (NFTA_FIB_DREG, RESULT = ADDRTYPE 3, FLAGS = DADDR 2); cmp eq RTN_LOCAL
        rule.nest(1).attr_str(1, "fib").nest(2).attr_be32(1, 1).attr_be32(2, 3).attr_be32(3, 2).end().end();
        rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &2u32.to_ne_bytes()).end().end().end();
        // payload daddr => reg 1; reg 1 &= 255.0.0.0; cmp neq 127.0.0.0. Without
        // it a packet for 127.0.0.1 is rewritten before routing: one arriving
        // from the LAN would reach the container instead of being dropped.
        rule.nest(1).attr_str(1, "payload").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, 16).attr_be32(4, 4).end().end();
        rule.nest(1).attr_str(1, "bitwise").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, 4);
        rule.nest(4).attr(1, &[255, 0, 0, 0]).end().nest(5).attr(1, &[0; 4]).end().end().end();
        rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 1).nest(3).attr(1, &[127, 0, 0, 0]).end().end().end();
    } else {
        rule.nest(1).attr_str(1, "payload").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, 16).attr_be32(4, 4).end().end();
        rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &d.host_ip).end().end().end();
    }
    let proto = if d.udp { libc::IPPROTO_UDP } else { libc::IPPROTO_TCP } as u8;
    rule.nest(1).attr_str(1, "meta").nest(2).attr_be32(1, 1).attr_be32(2, 16).end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &[proto]).end().end().end();
    // payload transport header + 2 (dport), 2 bytes => reg 1; cmp eq host_port
    rule.nest(1).attr_str(1, "payload").nest(2).attr_be32(1, 1).attr_be32(2, 2).attr_be32(3, 2).attr_be32(4, 2).end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &d.host_port.to_be_bytes()).end().end().end();
    // immediate reg 1 = to_ip, reg 2 = to_port; nat dnat ip addr reg 1 proto reg 2
    rule.nest(1).attr_str(1, "immediate").nest(2).attr_be32(1, 1).nest(2).attr(1, &d.to_ip).end().end().end();
    rule.nest(1).attr_str(1, "immediate").nest(2).attr_be32(1, 2).nest(2).attr(1, &d.to_port.to_be_bytes()).end().end().end();
    rule.nest(1).attr_str(1, "nat").nest(2).attr_be32(1, 1).attr_be32(2, libc::AF_INET as u32).attr_be32(3, 1).attr_be32(5, 2).attr_be32(7, 2).end().end();
    rule.end();
    rule
}

/// `iif <uplink> ip saddr <gateway> oifgroup ctrs masquerade random-fully`:
/// in the VM, the Mac's connections to published ports reach the container
/// from the bridge's own address on a fresh port: the container sees the
/// bridge gateway, as it did when the agent relayed and as Docker's proxy
/// shows, and a Mac source port reused within the container's 60 s
/// TIME_WAIT never meets the old socket.
fn published_masq_rule(uplink_index: i32, gateway: [u8; 4]) -> Msg {
    let mut rule = nft(NFT_MSG_NEWRULE, NLM_F_ACK | NLM_F_CREATE | 0x800);
    rule.attr_str(1, "ctrs").attr_str(2, "postrouting");
    rule.nest(4);
    // meta iif (NFT_META_IIF is 4) => reg 1; cmp eq the uplink
    rule.nest(1).attr_str(1, "meta").nest(2).attr_be32(1, 1).attr_be32(2, 4).end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &(uplink_index as u32).to_ne_bytes()).end().end().end();
    rule.nest(1).attr_str(1, "payload").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, 12).attr_be32(4, 4).end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &gateway).end().end().end();
    match_bridges(&mut rule, Side::Out, true);
    // masq, NFTA_MASQ_FLAGS = NF_NAT_RANGE_PROTO_RANDOM_FULLY (16)
    rule.nest(1).attr_str(1, "masq").nest(2).attr_be32(1, 16).end().end();
    rule.end();
    rule
}

/// `ip saddr <subnet>/<prefix> oifgroup != ctrs masquerade`: on a Linux host,
/// a network's traffic leaves with the address of whichever interface it goes
/// out by, as with Docker's rule per network. The machine may have several,
/// as with a VPN, and change them while the engine runs.
fn masq_rule(subnet: [u8; 4], prefix: u8) -> Msg {
    let mut rule = nft(NFT_MSG_NEWRULE, NLM_F_ACK | NLM_F_CREATE | 0x800);
    rule.attr_str(1, "ctrs").attr_str(2, "postrouting");
    rule.nest(4);
    match_saddr(&mut rule, subnet, prefix);
    match_bridges(&mut rule, Side::Out, false);
    rule.nest(1).attr_str(1, "masq").end();
    rule.end();
    rule
}

/// `ip saddr <subnet>/<prefix> oif <uplink> accept`, ahead of the VM uplink's
/// masquerade: a network with `enable_ip_masquerade=false` sends with its
/// containers' own addresses, as Docker's bridge leaves out its rule.
fn unmasked_rule(uplink_index: i32, subnet: [u8; 4], prefix: u8) -> Msg {
    let mut rule = nft(NFT_MSG_NEWRULE, NLM_F_ACK | NLM_F_CREATE | 0x800);
    rule.attr_str(1, "ctrs").attr_str(2, "postrouting");
    rule.nest(4);
    match_saddr(&mut rule, subnet, prefix);
    // meta oif => reg 1; cmp eq the uplink
    rule.nest(1).attr_str(1, "meta").nest(2).attr_be32(1, 1).attr_be32(2, 5).end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &(uplink_index as u32).to_ne_bytes()).end().end().end();
    rule.nest(1).attr_str(1, "immediate").nest(2).attr_be32(1, 0).nest(2).nest(2).attr_be32(1, libc::NF_ACCEPT as u32).end().end().end().end();
    rule.end();
    rule
}

/// `oifgroup ctrs ct status dnat masquerade`: in the VM, a container's
/// connection to a published port at the guest's own address reaches the
/// container from that container's gateway, as Docker's proxy connects,
/// and its replies come back through the guest even on the same bridge.
fn bridge_published_masq_rule() -> Msg {
    let mut rule = nft(NFT_MSG_NEWRULE, NLM_F_ACK | NLM_F_CREATE | 0x800);
    rule.attr_str(1, "ctrs").attr_str(2, "postrouting");
    rule.nest(4);
    match_bridges(&mut rule, Side::Out, true);
    masquerade_if_dnat(&mut rule);
    rule.end();
    rule
}

/// The same for containers reaching a published port with their own
/// source address, on a Linux host, where the published ports are DNATed
/// from any address:
///
/// ```text
/// table ip ctrs {
///   chain postrouting { type nat hook postrouting priority 100;
///     iifgroup ctrs oifgroup ctrs ct status dnat masquerade
///   }
/// }
/// ```
///
/// Without it a container on the same network as the server it reaches
/// at the gateway's address answers the container's own address directly
/// (never through this machine, so never translated back) and the
/// connection hangs; one on another network has its address shown to the
/// server, where Docker's proxy shows the server's gateway. Docker adds
/// the same rule per network (`-A POSTROUTING -s <subnet> -d <subnet> -j
/// MASQUERADE`); by interface group it covers every network, and leaves
/// a machine outside ctrs's bridges (the LAN) with the client's own
/// address, as Docker without its userland proxy does.
fn bridge_hairpin_masq_rule() -> Msg {
    let mut rule = nft(NFT_MSG_NEWRULE, NLM_F_ACK | NLM_F_CREATE | 0x800);
    rule.attr_str(1, "ctrs").attr_str(2, "postrouting");
    rule.nest(4);
    match_bridges(&mut rule, Side::In, true);
    match_bridges(&mut rule, Side::Out, true);
    masquerade_if_dnat(&mut rule);
    rule.end();
    rule
}

/// The same for a container reaching a published port at the gateway of
/// its own network, `subnet`:
///
/// ```text
///     ip saddr <subnet>/<prefix> oifgroup ctrs ct status dnat masquerade
/// ```
///
/// With br_netfilter loaded and `bridge-nf-call-iptables` on (the default
/// in every network namespace once the module is loaded), the kernel
/// bridges a packet whose DNAT leads back to the bridge it came in by,
/// instead of routing it, and runs this hook for it with no input
/// interface, so `iifgroup ctrs` never matches there. The source address
/// does, as in Docker's per-network rule.
fn subnet_hairpin_masq_rule(subnet: [u8; 4], prefix: u8) -> Msg {
    let mut rule = nft(NFT_MSG_NEWRULE, NLM_F_ACK | NLM_F_CREATE | 0x800);
    rule.attr_str(1, "ctrs").attr_str(2, "postrouting");
    rule.nest(4);
    match_saddr(&mut rule, subnet, prefix);
    match_bridges(&mut rule, Side::Out, true);
    masquerade_if_dnat(&mut rule);
    rule.end();
    rule
}

/// `ip saddr <subnet>/<prefix>`.
fn match_saddr(rule: &mut Msg, subnet: [u8; 4], prefix: u8) {
    let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - u32::from(prefix.min(32))) };
    // payload saddr => reg 1; reg 1 &= mask; cmp eq subnet
    rule.nest(1).attr_str(1, "payload").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, 12).attr_be32(4, 4).end().end();
    rule.nest(1).attr_str(1, "bitwise").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, 4);
    rule.nest(4).attr(1, &mask.to_be_bytes()).end().nest(5).attr(1, &[0; 4]).end().end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &subnet).end().end().end();
}

/// `ct status dnat masquerade`.
fn masquerade_if_dnat(rule: &mut Msg) {
    // ct status => reg 1; reg 1 &= IPS_DST_NAT; cmp neq 0
    rule.nest(1).attr_str(1, "ct").nest(2).attr_be32(1, 1).attr_be32(2, 2).end().end();
    rule.nest(1).attr_str(1, "bitwise").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, 4);
    rule.nest(4).attr(1, &CT_STATUS_DNAT.to_ne_bytes()).end().nest(5).attr(1, &[0; 4]).end().end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 1).nest(3).attr(1, &[0; 4]).end().end().end();
    rule.nest(1).attr_str(1, "masq").end();
}

/// Bits of `ct state` (NF_CT_STATE_BIT) and `ct status` (IPS_DST_NAT).
const CT_ESTABLISHED: u32 = 1 << 1;
const CT_RELATED: u32 = 1 << 2;
const CT_STATUS_DNAT: u32 = 1 << 5;

/// The forward filter, so nothing but the containers' own traffic, replies
/// and published ports reaches a container through the kernel:
///
/// ```text
/// chain forward { type filter hook forward priority 0; policy accept;
///   iifname "ctrs2" ip saddr != <subnet> drop  # one per --internal network
///   ct state established,related accept
///   iifname "ctrs2" oifname != "ctrs2" drop    # one per --internal network
///   oifgroup != ctrs accept            # not to a container: not ours
///   ct status dnat accept                # a published port
///   iifname "ctrs1" oifname "ctrs1" accept   # same network, one per bridge
///   drop
/// }
/// ```
///
/// Without it, anything that can route to the engine (another VM on the
/// NAT network, a LAN neighbour of a Linux host) reached every container
/// port, published or not, with ip_forward on. Only traffic headed into a
/// ctrs bridge is judged: a Linux host's other forwarding stays as it was.
///
/// Containers on different networks do not reach each other, as Docker's
/// DOCKER-ISOLATION chains keep them apart: a packet from one bridge is
/// let through only when it leaves by that same bridge. nf_tables cannot
/// compare `iifname` with `oifname` directly, so there is one rule per
/// bridge and the table is rebuilt when a bridge comes or goes. (It used
/// `fib daddr . iif oif`, which needs nft_fib_ipv4/nft_fib_ipv6: WSL2's
/// kernel has no nft_fib_ipv6, and the IPv6 table was refused there.)
/// Traffic within a bridge is switched and never reaches this hook unless
/// br_netfilter is loaded, in which case iif and oif are both that bridge
/// and it passes. A container on two networks talks to each over its own
/// interface there; a published port on another network is still reached
/// through the host's address (ct status dnat), as with Docker.
///
/// A container on an `--internal` network answers what reaches its
/// published ports and starts nothing beyond its bridge. It could forge the
/// first packet of a connection from outside and pass off its own traffic as
/// the replies, so a source outside its subnet is dropped first. Nothing is
/// forwarded into an IPv6 network from outside, so there the drop comes ahead
/// of the replies, and neighbour discovery needs no exception.
fn forward_filter(bridges: &[Bridge]) -> Vec<Msg> {
    forward_filter_in(libc::NFPROTO_IPV4 as u8, bridges)
}

/// `forward_filter` for a table of `family`: the same rules hold for IPv6.
fn forward_filter_in(family: u8, bridges: &[Bridge]) -> Vec<Msg> {
    let nft = |msg, flags| nft_in(family, msg, flags);
    let mut chain = nft(NFT_MSG_NEWCHAIN, NLM_F_ACK | NLM_F_CREATE);
    chain.attr_str(1, "ctrs").attr_str(3, "forward");
    chain.nest(4).attr_be32(1, 2).attr_be32(2, 0).end(); // NF_INET_FORWARD, priority 0
    chain.attr_be32(5, 1).attr_str(7, "filter");
    let rule = |build: &dyn Fn(&mut Msg), verdict: u32| {
        let mut rule = nft(NFT_MSG_NEWRULE, NLM_F_ACK | NLM_F_CREATE | 0x800);
        rule.attr_str(1, "ctrs").attr_str(2, "forward");
        rule.nest(4);
        build(&mut rule);
        // immediate verdict: dreg 0 (NFT_REG_VERDICT), NFTA_DATA_VERDICT { code }
        rule.nest(1).attr_str(1, "immediate").nest(2).attr_be32(1, 0).nest(2).nest(2).attr_be32(1, verdict).end().end().end().end();
        rule.end();
        rule
    };
    let not_into_bridges = |r: &mut Msg| match_bridges(r, Side::Out, false);
    // ct <key> => reg 1; reg 1 &= mask; cmp neq 0
    let ct_any = |key: u32, mask: u32| {
        move |r: &mut Msg| {
            r.nest(1).attr_str(1, "ct").nest(2).attr_be32(1, 1).attr_be32(2, key).end().end();
            r.nest(1).attr_str(1, "bitwise").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, 4);
            r.nest(4).attr(1, &mask.to_ne_bytes()).end().nest(5).attr(1, &0u32.to_ne_bytes()).end().end().end();
            r.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 1).nest(3).attr(1, &0u32.to_ne_bytes()).end().end().end();
        }
    };
    let same_bridge = |b: &Bridge| {
        let name = b.ifname();
        move |r: &mut Msg| {
            match_ifname(r, Side::In, &name, true);
            match_ifname(r, Side::Out, &name, true);
        }
    };
    let (accept, drop) = (libc::NF_ACCEPT as u32, libc::NF_DROP as u32);
    let internal = || bridges.iter().filter(|b| b.internal);
    let closed = internal().map(|b| drop_from(family, "forward", b, &|r| match_ifname(r, Side::Out, &b.ifname(), false)));
    let replies = rule(&ct_any(0, CT_ESTABLISHED | CT_RELATED), accept); // NFT_CT_STATE
    let mut msgs = vec![chain];
    if family == libc::NFPROTO_IPV6 as u8 {
        msgs.extend(closed);
        msgs.push(replies);
    } else {
        msgs.extend(internal().filter_map(|b| b.gateway.map(|(g, prefix)| drop_from(family, "forward", b, &|r| match_outside(r, Side::In, &g, prefix)))));
        msgs.push(replies);
        msgs.extend(closed);
    }
    msgs.push(rule(&not_into_bridges, accept));
    msgs.push(rule(&ct_any(2, CT_STATUS_DNAT), accept)); // NFT_CT_STATUS
    msgs.extend(bridges.iter().map(|b| rule(&same_bridge(b), accept)));
    msgs.push(rule(&|_| {}, drop));
    msgs
}

/// The input filter that keeps containers off the host's loopback:
///
/// ```text
/// chain input { type filter hook input priority 0; policy accept;
///   iifgroup ctrs ip daddr 127.0.0.0/8 ct state & (established|related) == 0
///     ct status & dnat == 0 drop
/// }
/// ```
///
/// With `route_localnet` on a bridge, the kernel would take a packet a
/// container sends to 127.0.0.1 (raw socket, gateway MAC) as local: any
/// service bound to the host's loopback answered (the CVE-2020-8558 hole,
/// closed as kube-proxy does). ctrs no longer sets it (the daemon relays
/// the host's loopback connections to published ports), but something
/// else on a Linux host may (kube-proxy sets `conf.all.route_localnet`),
/// so the guard stays. Replies to established connections still pass.
/// Harmless in the VM, which never sets `route_localnet`.
fn localnet_guard() -> Vec<Msg> {
    let mut chain = nft(NFT_MSG_NEWCHAIN, NLM_F_ACK | NLM_F_CREATE);
    chain.attr_str(1, "ctrs").attr_str(3, "input");
    chain.nest(4).attr_be32(1, 1).attr_be32(2, 0).end(); // NF_INET_LOCAL_IN, priority 0
    chain.attr_be32(5, 1).attr_str(7, "filter");
    let mut rule = nft(NFT_MSG_NEWRULE, NLM_F_ACK | NLM_F_CREATE | 0x800);
    rule.attr_str(1, "ctrs").attr_str(2, "input");
    rule.nest(4);
    // meta iifname => reg 1; cmp eq "ctrs" prefix
    match_bridges(&mut rule, Side::In, true);
    // payload daddr => reg 1; reg 1 &= 255.0.0.0; cmp eq 127.0.0.0
    rule.nest(1).attr_str(1, "payload").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, 16).attr_be32(4, 4).end().end();
    rule.nest(1).attr_str(1, "bitwise").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, 4);
    rule.nest(4).attr(1, &[255, 0, 0, 0]).end().nest(5).attr(1, &[0; 4]).end().end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &[127, 0, 0, 0]).end().end().end();
    // ct state & (established|related) == 0; ct status & dnat == 0
    for (key, mask) in [(0, CT_ESTABLISHED | CT_RELATED), (2, CT_STATUS_DNAT)] {
        rule.nest(1).attr_str(1, "ct").nest(2).attr_be32(1, 1).attr_be32(2, key).end().end();
        rule.nest(1).attr_str(1, "bitwise").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, 4);
        rule.nest(4).attr(1, &mask.to_ne_bytes()).end().nest(5).attr(1, &0u32.to_ne_bytes()).end().end().end();
        rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &0u32.to_ne_bytes()).end().end().end();
    }
    rule.nest(1).attr_str(1, "immediate").nest(2).attr_be32(1, 0).nest(2).nest(2).attr_be32(1, libc::NF_DROP as u32).end().end().end().end();
    rule.end();
    vec![chain, rule]
}

/// In the VM, the host.docker.internal listener (`port`, on 0.0.0.0) takes
/// only connections the prerouting/output redirect sent it:
///
/// ```text
/// chain input { …
///   tcp dport <port> ct status & dnat == 0 drop
/// }
/// ```
///
/// It must listen on every address, since `redirect` delivers to the
/// receiving bridge's own address (or 127.0.0.1 from the VM itself). The
/// agent already closes a connection whose SO_ORIGINAL_DST is not the host
/// address, so a direct one (another VM on the NAT network dialling the
/// VM's address, a container dialling its gateway) never reached the Mac;
/// now it is not even accepted. Redirected connections are DNATed and pass.
fn host_relay_guard(port: u16) -> Msg {
    let mut rule = nft(NFT_MSG_NEWRULE, NLM_F_ACK | NLM_F_CREATE | 0x800);
    rule.attr_str(1, "ctrs").attr_str(2, "input");
    rule.nest(4);
    // meta l4proto => reg 1; cmp eq tcp
    rule.nest(1).attr_str(1, "meta").nest(2).attr_be32(1, 1).attr_be32(2, 16).end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &[libc::IPPROTO_TCP as u8]).end().end().end();
    // payload transport header + 2 (dport), 2 bytes => reg 1; cmp eq port
    rule.nest(1).attr_str(1, "payload").nest(2).attr_be32(1, 1).attr_be32(2, 2).attr_be32(3, 2).attr_be32(4, 2).end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &port.to_be_bytes()).end().end().end();
    // ct status & dnat == 0
    rule.nest(1).attr_str(1, "ct").nest(2).attr_be32(1, 1).attr_be32(2, 2).end().end();
    rule.nest(1).attr_str(1, "bitwise").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, 4);
    rule.nest(4).attr(1, &CT_STATUS_DNAT.to_ne_bytes()).end().nest(5).attr(1, &0u32.to_ne_bytes()).end().end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &0u32.to_ne_bytes()).end().end().end();
    rule.nest(1).attr_str(1, "immediate").nest(2).attr_be32(1, 0).nest(2).nest(2).attr_be32(1, libc::NF_DROP as u32).end().end().end().end();
    rule.end();
    rule
}

/// `struct xt_cgroup_info_v2` (revision 2 of xt_cgroup): four flag bytes,
/// a 512-byte path, then a kernel pointer aligned to 8.
const XT_CGROUP_V2_SIZE: usize = 528;
const XT_CGROUP_PATH_MAX: usize = 512;

/// The path is resolved from the cgroup namespace root of the process that adds the rule.
fn cgroup_match_info(cgroup: &str) -> io::Result<[u8; XT_CGROUP_V2_SIZE]> {
    if cgroup.len() >= XT_CGROUP_PATH_MAX || cgroup.contains('\0') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("cgroup path {cgroup:?} does not fit xt_cgroup")));
    }
    let mut info = [0u8; XT_CGROUP_V2_SIZE];
    info[0] = 1; // has_path
    info[4..4 + cgroup.len()].copy_from_slice(cgroup.as_bytes());
    Ok(info)
}

fn host_loopback_table(cgroup: &str, port: u16) -> io::Result<Vec<Msg>> {
    let info = cgroup_match_info(cgroup)?;
    let mut begin = Msg::new(NFNL_MSG_BATCH_BEGIN, 0);
    begin.raw(&nfgen(libc::AF_UNSPEC as u8, NFNL_SUBSYS_NFTABLES));
    let mut table = nft(NFT_MSG_NEWTABLE, NLM_F_ACK | NLM_F_CREATE);
    table.attr_str(1, "ctrs");
    let chain = nat_chain("output", 3, -100);
    let mut rule = nft(NFT_MSG_NEWRULE, NLM_F_ACK | NLM_F_CREATE | 0x800);
    rule.attr_str(1, "ctrs").attr_str(2, "output");
    rule.nest(4);
    // payload daddr => reg 1; reg 1 &= 255.0.0.0; cmp eq 127.0.0.0
    rule.nest(1).attr_str(1, "payload").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, 16).attr_be32(4, 4).end().end();
    rule.nest(1).attr_str(1, "bitwise").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, 4);
    rule.nest(4).attr(1, &[255, 0, 0, 0]).end().nest(5).attr(1, &[0; 4]).end().end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &[127, 0, 0, 0]).end().end().end();
    // meta l4proto => reg 1; cmp eq tcp
    rule.nest(1).attr_str(1, "meta").nest(2).attr_be32(1, 1).attr_be32(2, 16).end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &[libc::IPPROTO_TCP as u8]).end().end().end();
    rule.nest(1).attr_str(1, "match").nest(2).attr_str(1, "cgroup").attr_be32(2, 2).attr(3, &info).end().end();
    // immediate reg 1 = port; redir to it
    rule.nest(1).attr_str(1, "immediate").nest(2).attr_be32(1, 1).nest(2).attr(1, &port.to_be_bytes()).end().end().end();
    rule.nest(1).attr_str(1, "redir").nest(2).attr_be32(1, 1).end().end();
    rule.end();
    let mut end = Msg::new(NFNL_MSG_BATCH_END, 0);
    end.raw(&nfgen(libc::AF_UNSPEC as u8, NFNL_SUBSYS_NFTABLES));
    Ok(vec![begin, table, chain, rule, end])
}

/// In a container's network namespace: port 53 of `address`, over UDP and TCP,
/// leads to the agent's sockets on these ports of it. The table is one of its
/// own: an engine run in the container replaces the table `ctrs` there.
///
/// ```text
/// table ip ctrs_dns {
///   chain output { type nat hook output priority -100;
///     ip daddr 127.0.0.11 udp dport 53 dnat to 127.0.0.11:<udp>
///     ip daddr 127.0.0.11 tcp dport 53 dnat to 127.0.0.11:<tcp>
///   }
/// }
/// ```
pub fn install_embedded_dns(netns: &std::fs::File, address: [u8; 4], udp: u16, tcp: u16) -> io::Result<()> {
    const TABLE: &str = "ctrs_dns";
    let mut begin = Msg::new(NFNL_MSG_BATCH_BEGIN, 0);
    begin.raw(&nfgen(libc::AF_UNSPEC as u8, NFNL_SUBSYS_NFTABLES));
    let mut table = nft(NFT_MSG_NEWTABLE, NLM_F_ACK | NLM_F_CREATE);
    table.attr_str(1, TABLE);
    let rule = |udp, to_port| dnat_rule_in(TABLE, "output", &Dnat { udp, host_ip: address, host_port: 53, to_ip: address, to_port }, Source::Anywhere);
    let mut end = Msg::new(NFNL_MSG_BATCH_END, 0);
    end.raw(&nfgen(libc::AF_UNSPEC as u8, NFNL_SUBSYS_NFTABLES));
    let mut nl = in_netns(netns, || Netlink::open(libc::NETLINK_NETFILTER))?;
    nl.request(&mut [begin, table, nat_chain_in(TABLE, "output", 3, -100), rule(true, udp), rule(false, tcp), end])
}

/// The cgroup must exist: the kernel resolves the path when the rule is added.
pub fn install_host_loopback(netns: &std::fs::File, cgroup: &str, port: u16) -> io::Result<()> {
    let mut msgs = host_loopback_table(cgroup, port)?;
    let mut nl = in_netns(netns, || Netlink::open(libc::NETLINK_NETFILTER))?;
    nl.request(&mut msgs)
}

/// A published port's DNAT rules: one, or with `local` (a kernel without
/// nft_fib_ipv4, so no `fib daddr type local`) one per address of this
/// machine for a port published on every address.
fn dnat_rules(chain: &str, d: &Dnat, local: Option<&[[u8; 4]]>) -> Vec<Msg> {
    dnat_rules_from(chain, d, Source::Anywhere, local)
}

/// `dnat_rules`, matching only packets from `source`.
fn dnat_rules_from(chain: &str, d: &Dnat, source: Source, local: Option<&[[u8; 4]]>) -> Vec<Msg> {
    match local {
        Some(addrs) if d.host_ip == [0; 4] => addrs.iter().map(|a| dnat_rule_from(chain, &Dnat { host_ip: *a, ..*d }, source)).collect(),
        _ => vec![dnat_rule_from(chain, d, source)],
    }
}

/// `ip6 saddr <subnet>/<prefix> oifgroup != ctrs masquerade`: an IPv6
/// network's traffic leaving the bridges gets the outgoing interface's
/// address, as Docker's MASQUERADE rule per network does (NAT66). Matched by
/// source, as Docker does: an input interface is not known in postrouting.
fn masq6_rule(subnet: [u8; 16], prefix: u8) -> Msg {
    let mut rule = nft_in(libc::NFPROTO_IPV6 as u8, NFT_MSG_NEWRULE, NLM_F_ACK | NLM_F_CREATE | 0x800);
    rule.attr_str(1, "ctrs").attr_str(2, "postrouting");
    rule.nest(4);
    let mut mask = [0u8; 16];
    for (i, b) in mask.iter_mut().enumerate() {
        let bits = (prefix as usize).saturating_sub(i * 8).min(8);
        *b = if bits == 0 { 0 } else { 0xffu8 << (8 - bits) };
    }
    // payload network header + 8 (saddr), 16 bytes => reg 1; reg 1 &= mask; cmp eq subnet
    rule.nest(1).attr_str(1, "payload").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, 8).attr_be32(4, 16).end().end();
    rule.nest(1).attr_str(1, "bitwise").nest(2).attr_be32(1, 1).attr_be32(2, 1).attr_be32(3, 16);
    rule.nest(4).attr(1, &mask).end().nest(5).attr(1, &[0; 16]).end().end().end();
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0).nest(3).attr(1, &subnet).end().end().end();
    // meta oifname => reg 1; cmp neq the "ctrs" prefix
    match_bridges(&mut rule, Side::Out, false);
    rule.nest(1).attr_str(1, "masq").end();
    rule.end();
    rule
}

/// ctrs's IPv6 table, for the networks on `bridges` and the IPv6 ones among
/// them to masquerade, `subnets`, rebuilt whole. It goes when no bridge is
/// IPv6 or `--internal`, so an engine without those has no IPv6 rules:
///
/// ```text
/// table ip6 ctrs {
///   chain postrouting { type nat hook postrouting priority 100;
///     ip6 saddr <subnet> oifgroup != ctrs masquerade   # one per network
///   }
///   chain forward { … }   (the IPv4 table's `forward_filter`)
///   chain input { … }     (`internal_guard6`)
/// }
/// ```
pub fn install_nat6(subnets: &[([u8; 16], u8)], bridges: &[Bridge]) -> io::Result<()> {
    let v6 = libc::NFPROTO_IPV6 as u8;
    let mut nl = Netlink::open(libc::NETLINK_NETFILTER)?;
    let mut begin = Msg::new(NFNL_MSG_BATCH_BEGIN, 0);
    begin.raw(&nfgen(libc::AF_UNSPEC as u8, NFNL_SUBSYS_NFTABLES));
    let mut destroy = nft_in(v6, NFT_MSG_DESTROYTABLE, NLM_F_ACK);
    destroy.attr_str(1, "ctrs");
    let mut end = Msg::new(NFNL_MSG_BATCH_END, 0);
    end.raw(&nfgen(libc::AF_UNSPEC as u8, NFNL_SUBSYS_NFTABLES));
    let mut msgs = vec![begin, destroy];
    if bridges.iter().any(|b| b.internal || b.subnet6.is_some()) {
        let mut table = nft_in(v6, NFT_MSG_NEWTABLE, NLM_F_ACK | NLM_F_CREATE);
        table.attr_str(1, "ctrs");
        let mut chain = nft_in(v6, NFT_MSG_NEWCHAIN, NLM_F_ACK | NLM_F_CREATE);
        chain.attr_str(1, "ctrs").attr_str(3, "postrouting");
        chain.nest(4).attr_be32(1, 4).attr_be32(2, 100).end();
        chain.attr_be32(5, 1).attr_str(7, "nat");
        msgs.push(table);
        msgs.push(chain);
        msgs.extend(subnets.iter().map(|(s, p)| masq6_rule(*s, *p)));
        msgs.extend(forward_filter_in(v6, bridges));
        msgs.extend(internal_guard6(bridges));
    }
    msgs.push(end);
    nl.request(&mut msgs)
}

/// Removes ctrs's table (a Linux host's engine stopping), if there is one.
pub fn remove_nat() -> io::Result<()> {
    let mut nl = Netlink::open(libc::NETLINK_NETFILTER)?;
    let mut begin = Msg::new(NFNL_MSG_BATCH_BEGIN, 0);
    begin.raw(&nfgen(libc::AF_UNSPEC as u8, NFNL_SUBSYS_NFTABLES));
    let mut destroy = nft(NFT_MSG_DESTROYTABLE, NLM_F_ACK);
    destroy.attr_str(1, "ctrs");
    let mut end = Msg::new(NFNL_MSG_BATCH_END, 0);
    end.raw(&nfgen(libc::AF_UNSPEC as u8, NFNL_SUBSYS_NFTABLES));
    nl.request(&mut [begin, destroy, end])
}

/// ctrs's NAT table:
///
/// ```text
/// table ip ctrs {
///   chain postrouting { type nat hook postrouting priority 100; oif <uplink> masquerade }
///   chain prerouting  { type nat hook prerouting priority -100; ip daddr <host> tcp redirect to :<port> }
///   chain output      { type nat hook output priority -100;     ip daddr <host> tcp redirect to :<port> }
///   chain forward     { … }   (see `forward_filter`)
///   chain input       { … }   (see `localnet_guard`)
/// }
/// ```
///
/// Everything leaving through the uplink is source-NATed to the VM's
/// address (a Linux host has `masq_rule`s instead); connections to the reserved host address go to the agent, which
/// relays them to the Mac.
///
/// Built by `net::install_nat`. In the VM (`redirect`), `dnat` are published ports the
/// Mac reaches over the NAT network, so they match only connections from
/// the uplink's gateway `gateway` (the Mac itself): other VMs on the NAT
/// network, or the LAN routed through the Mac, never reach a container.
/// Those with host address 0.0.0.0 are instead the Mac's TCP and UDP ports
/// published on every address, as containers reach them at the guest's own
/// addresses: they match only packets from the bridges, and the container
/// serving one sees them come from its gateway. UDP port 53 at a bridge's
/// own gateway stays the embedded DNS.
pub fn install_nat_from(uplink_index: i32, host_addr: [u8; 4], host_port: u16, redirect: bool, dnat: &[Dnat], gateway: [u8; 4], bridges: &[Bridge], subnets: &[([u8; 4], u8)], unmasked: &[([u8; 4], u8)], dns: &[DnsPorts], local: Option<&[[u8; 4]]>) -> io::Result<()> {
    let mut nl = Netlink::open(libc::NETLINK_NETFILTER)?;
    // The table is replaced, not appended to (on a Linux host it outlives
    // the agent and changes with every published port). Destroying it in
    // the same batch keeps the old one if anything below is refused.
    let mut begin = Msg::new(NFNL_MSG_BATCH_BEGIN, 0);
    begin.raw(&nfgen(libc::AF_UNSPEC as u8, NFNL_SUBSYS_NFTABLES));
    let mut destroy = nft(NFT_MSG_DESTROYTABLE, NLM_F_ACK);
    destroy.attr_str(1, "ctrs");

    let mut table = nft(NFT_MSG_NEWTABLE, NLM_F_ACK | NLM_F_CREATE);
    table.attr_str(1, "ctrs"); // NFTA_TABLE_NAME

    let mut chain = nft(NFT_MSG_NEWCHAIN, NLM_F_ACK | NLM_F_CREATE);
    chain.attr_str(1, "ctrs").attr_str(3, "postrouting"); // NFTA_CHAIN_TABLE, NFTA_CHAIN_NAME
    chain.nest(4).attr_be32(1, 4).attr_be32(2, 100).end(); // NFTA_CHAIN_HOOK: hooknum POSTROUTING, priority
    chain.attr_be32(5, 1).attr_str(7, "nat"); // NFTA_CHAIN_POLICY accept, NFTA_CHAIN_TYPE

    let mut end = Msg::new(NFNL_MSG_BATCH_END, 0);
    end.raw(&nfgen(libc::AF_UNSPEC as u8, NFNL_SUBSYS_NFTABLES));
    let mut head = vec![begin, destroy, table, chain];
    if !redirect {
        head.extend(subnets.iter().filter(|s| !unmasked.contains(s)).map(|&(subnet, prefix)| masq_rule(subnet, prefix)));
        // A Linux host: no host.docker.internal redirect, but its published
        // ports are DNATed here (prerouting for the LAN, output for the host
        // itself), the whole table rebuilt on every change, atomically.
        let mut msgs = head;
        msgs.extend(forward_filter(bridges));
        msgs.extend(localnet_guard());
        msgs.extend(bridges.iter().filter(|b| b.internal).flat_map(|b| internal_guard(b, None)));
        msgs.push(nat_chain("prerouting", 0, -100));
        msgs.push(nat_chain("output", 3, -100));
        // Ahead of a port 53 that a container publishes on every address.
        msgs.extend(dns.iter().flat_map(|d| [gateway_dns_rule(d, libc::IPPROTO_UDP, d.udp), gateway_dns_rule(d, libc::IPPROTO_TCP, d.tcp)]));
        for d in dnat {
            msgs.extend(dnat_rules("prerouting", d, local));
            msgs.extend(dnat_rules("output", d, local));
        }
        if !dnat.is_empty() {
            // A container reaching a published port: through the server's
            // gateway, as Docker's proxy connects (see the rule).
            msgs.push(bridge_hairpin_masq_rule());
            msgs.extend(subnets.iter().map(|&(subnet, prefix)| subnet_hairpin_masq_rule(subnet, prefix)));
        }
        msgs.push(end);
        return nl.request(&mut msgs);
    }
    head.extend(unmasked.iter().map(|(subnet, prefix)| unmasked_rule(uplink_index, *subnet, *prefix)));
    let mut rule = nft(NFT_MSG_NEWRULE, NLM_F_ACK | NLM_F_CREATE | 0x800); // NLM_F_APPEND
    rule.attr_str(1, "ctrs").attr_str(2, "postrouting"); // NFTA_RULE_TABLE, NFTA_RULE_CHAIN
    rule.nest(4); // NFTA_RULE_EXPRESSIONS
    // meta load oif => reg 1 (NFTA_META_DREG, NFTA_META_KEY = NFT_META_OIF, which is 5)
    rule.nest(1).attr_str(1, "meta").nest(2).attr_be32(1, 1).attr_be32(2, 5).end().end();
    // cmp eq reg 1, uplink index
    rule.nest(1).attr_str(1, "cmp").nest(2).attr_be32(1, 1).attr_be32(2, 0);
    rule.nest(3).attr(1, &(uplink_index as u32).to_ne_bytes()).end().end().end();
    // masquerade
    rule.nest(1).attr_str(1, "masq").end();
    rule.end();
    head.push(rule);
    let pre = nat_chain("prerouting", 0, -100); // NF_INET_PRE_ROUTING
    let out = nat_chain("output", 3, -100); // NF_INET_LOCAL_OUT
    // Only from ctrs's own bridges: the LAN must not reach the loopback relay.
    let pre_rule = redirect_rule("prerouting", host_addr, host_port, true);
    // The host's own connections (and `--network host` containers).
    let out_rule = redirect_rule("output", host_addr, host_port, false);
    let mut msgs = head;
    msgs.extend([pre, out, dns_redirect_rule(host_addr), pre_rule, out_rule]);
    msgs.extend(forward_filter(bridges));
    msgs.extend(localnet_guard());
    msgs.push(host_relay_guard(host_port));
    msgs.extend(bridges.iter().filter(|b| b.internal).flat_map(|b| internal_guard(b, Some(host_port))));
    let from_mac: Vec<&Dnat> = dnat.iter().filter(|d| d.host_ip != [0; 4] && !d.udp).collect();
    let mut from_bridges: Vec<&Dnat> = dnat.iter().filter(|d| d.host_ip == [0; 4]).collect();
    for d in &from_mac {
        msgs.push(dnat_rule_from("prerouting", d, Source::Peer { iif: uplink_index, saddr: gateway }));
    }
    let dns = |d: &&Dnat| d.host_port == 53;
    if from_bridges.iter().any(dns) {
        // Without fib the gateways are not known apart, so DNS keeps all of them.
        match local {
            None => msgs.extend([libc::IPPROTO_UDP, libc::IPPROTO_TCP].map(own_gateway_dns_rule)),
            Some(_) => from_bridges.retain(|d| !dns(d)),
        }
    }
    for d in &from_bridges {
        msgs.extend(dnat_rules_from("prerouting", d, Source::Bridges, local));
    }
    if !from_mac.is_empty() {
        msgs.push(published_masq_rule(uplink_index, gateway));
    }
    if !from_bridges.is_empty() {
        msgs.push(bridge_published_masq_rule());
    }
    msgs.push(end);
    nl.request(&mut msgs)
}

// The kernel's default IPv4 route and address, read live:
// `RTM_GETROUTE` for dst 0.0.0.0/0 in the main table, then the primary
// `IFA_LOCAL` address on its interface. The agent's DHCP lease is only a
// boot-time starting point; these survive a vmnet re-lease without a
// VM restart, which a lease cached at boot does not.

const NLM_F_DUMP: u16 = 0x300;
const RTM_GETROUTE: u16 = 26;
const RTM_GETADDR: u16 = 22;
const RTN_UNICAST: u8 = 1;
const RT_TABLE_MAIN: u8 = 254;
const RT_SCOPE_UNIVERSE: u8 = 0;

fn nl_raw(protocol: i32, msg_type: u16, payload: &[u8]) -> io::Result<Vec<u8>> {
    // SAFETY: plain socket; owned immediately.
    let fd = sys::check(unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, protocol) } as _, "netlink")?;
    let fd = unsafe { OwnedFd::from_raw_fd(fd as std::os::unix::io::RawFd) };
    let mut hdr = Vec::with_capacity(16 + payload.len());
    hdr.extend_from_slice(&((16 + payload.len()) as u32).to_ne_bytes());
    hdr.extend_from_slice(&msg_type.to_ne_bytes());
    hdr.extend_from_slice(&(NLM_F_REQUEST | NLM_F_DUMP).to_ne_bytes());
    hdr.extend_from_slice(&1u32.to_ne_bytes());
    hdr.extend_from_slice(&0u32.to_ne_bytes());
    hdr.extend_from_slice(payload);
    // SAFETY: sending a buffer we own on a socket we own.
    sys::check(unsafe { libc::send(fd.as_raw_fd(), hdr.as_ptr().cast(), hdr.len(), 0) } as _, "netlink send")?;
    let mut out = Vec::with_capacity(8192);
    let mut buf = [0u8; 65536];
    loop {
        // SAFETY: receiving into a buffer we own.
        let n = sys::check(unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), libc::MSG_TRUNC) } as _, "netlink recv")? as usize;
        if n > buf.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated netlink dump"));
        }
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        // Stop once a DONE or a real error has arrived.
        let mut off = 0;
        let mut done = false;
        while off + 16 <= out.len() {
            let len = u32::from_ne_bytes(out[off..off + 4].try_into().expect("4")) as usize;
            let ty = u16::from_ne_bytes(out[off + 4..off + 6].try_into().expect("2"));
            if len < 16 || off + len > out.len() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid netlink dump"));
            }
            let flags = u16::from_ne_bytes(out[off + 6..off + 8].try_into().expect("2"));
            if flags & 0x10 != 0 {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "netlink dump interrupted"));
            }
            if ty == NLMSG_ERROR || (ty == NLMSG_DONE && len >= 20) {
                if len < 20 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid netlink error"));
                }
                let code = i32::from_ne_bytes(out[off + 16..off + 20].try_into().expect("4"));
                if code != 0 {
                    return Err(io::Error::from_raw_os_error(-code));
                }
                done = true;
            }
            done |= ty == NLMSG_DONE;
            off += (len + 3) & !3;
        }
        if done {
            break;
        }
    }
    Ok(out)
}

fn attrs(mut bytes: &[u8]) -> Vec<(u16, &[u8])> {
    let mut out = Vec::new();
    while bytes.len() >= 4 {
        let len = u16::from_ne_bytes([bytes[0], bytes[1]]) as usize;
        let ty = u16::from_ne_bytes([bytes[2], bytes[3]]);
        if len < 4 || len > bytes.len() {
            break;
        }
        out.push((ty, &bytes[4..len]));
        let next = (len + 3) & !3;
        bytes = &bytes[next..];
    }
    out
}

/// The (ifindex, gateway) of the IPv4 default route, from the kernel.
pub fn default_v4_route() -> io::Result<(i32, [u8; 4])> {
    // struct rtmsg: family, dst_len, src_len, tos, table, protocol, scope, type, flags(4).
    let mut rtm = [0u8; 12];
    rtm[0] = libc::AF_INET as u8;
    let buf = nl_raw(libc::NETLINK_ROUTE, RTM_GETROUTE, &rtm)?;
    let mut off = 0;
    while off + 16 <= buf.len() {
        let len = u32::from_ne_bytes(buf[off..off + 4].try_into().expect("4")) as usize;
        let ty = u16::from_ne_bytes(buf[off + 4..off + 6].try_into().expect("2"));
        if len < 16 || off + len > buf.len() {
            break;
        }
        if ty == RTM_NEWROUTE {
            let payload = &buf[off + 16..off + len];
            if payload.len() >= 8 && payload[0] == libc::AF_INET as u8 && payload[1] == 0 && payload[4] == RT_TABLE_MAIN && payload[7] == RTN_UNICAST {
                let mut gateway = None;
                let mut oif = None;
                for (aty, data) in attrs(&payload[12..]) {
                    match (aty, data.len()) {
                        (RTA_GATEWAY, 4) => gateway = Some(data.try_into().expect("4")),
                        (RTA_OIF, 4) => oif = Some(i32::from_ne_bytes(data.try_into().expect("4"))),
                        _ => {}
                    }
                }
                if let (Some(g), Some(i)) = (gateway, oif) {
                    return Ok((i, g));
                }
            }
        }
        off += (len + 3) & !3;
    }
    Err(io::Error::new(io::ErrorKind::NotFound, "no IPv4 default route"))
}

/// The primary IPv4 address on `index`, from the kernel.
pub fn primary_v4_addr(index: i32) -> io::Result<[u8; 4]> {
    // struct ifaddrmsg: family, prefixlen, flags, scope, index(4).
    let mut ifa = [0u8; 8];
    ifa[0] = libc::AF_INET as u8;
    let buf = nl_raw(libc::NETLINK_ROUTE, RTM_GETADDR, &ifa)?;
    let mut off = 0;
    while off + 16 <= buf.len() {
        let len = u32::from_ne_bytes(buf[off..off + 4].try_into().expect("4")) as usize;
        let ty = u16::from_ne_bytes(buf[off + 4..off + 6].try_into().expect("2"));
        if len < 16 || off + len > buf.len() {
            break;
        }
        if ty == RTM_NEWADDR {
            let payload = &buf[off + 16..off + len];
            if payload.len() >= 8 && payload[0] == libc::AF_INET as u8 {
                let scope = payload[3];
                let idx = i32::from_ne_bytes(payload[4..8].try_into().expect("4"));
                if idx == index && scope == RT_SCOPE_UNIVERSE {
                    for (aty, data) in attrs(&payload[8..]) {
                        if aty == IFA_LOCAL && data.len() == 4 {
                            return Ok(data.try_into().expect("4"));
                        }
                    }
                }
            }
        }
        off += (len + 3) & !3;
    }
    Err(io::Error::new(io::ErrorKind::NotFound, "no IPv4 address on the uplink"))
}

#[cfg(test)]
mod tests {
    use super::*;

    type Exprs<'a> = Vec<(String, Vec<(u16, &'a [u8])>)>;

    /// The attributes in `buf`: (type without NLA_F_NESTED, payload).
    fn attrs(mut buf: &[u8]) -> Vec<(u16, &[u8])> {
        let mut out = Vec::new();
        while buf.len() >= 4 {
            let len = u16::from_ne_bytes([buf[0], buf[1]]) as usize;
            let ty = u16::from_ne_bytes([buf[2], buf[3]]) & 0x7fff;
            out.push((ty, &buf[4..len]));
            buf = &buf[(len + 3) & !3..];
        }
        out
    }

    fn get<'a>(a: &[(u16, &'a [u8])], ty: u16) -> &'a [u8] {
        a.iter().find(|(t, _)| *t == ty).map(|(_, d)| *d).expect("attribute")
    }

    fn be32(d: &[u8]) -> u32 {
        u32::from_be_bytes(d.try_into().unwrap())
    }

    #[test]
    fn a_bridge_is_made_with_a_mac_address_of_its_own() {
        let m = new_bridge("ctrs0", bridge_mac([0xff; 6]));
        let a = attrs(&m.buf[32..]); // nlmsghdr, ifinfomsg
        assert_eq!(get(&a, IFLA_ADDRESS), &[0xfe, 0xff, 0xff, 0xff, 0xff, 0xff]);
        assert_eq!(get(&a, IFLA_IFNAME), b"ctrs0\0");
        // Locally administered, never multicast.
        for b in [[0u8; 6], [0x01; 6], [0xff; 6]] {
            assert_eq!(bridge_mac(b)[0] & 0x03, 0x02);
        }
    }

    /// A rule's expressions: (name, its NFTA_EXPR_DATA attributes).
    fn exprs(m: &Msg) -> Exprs<'_> {
        let top = attrs(&m.buf[20..]); // nlmsghdr, nfgenmsg
        assert_eq!(get(&top, 1), b"ctrs\0");
        attrs(get(&top, 4))
            .into_iter()
            .map(|(_, e)| {
                let e = attrs(e);
                let name = String::from_utf8(get(&e, 1).split(|b| *b == 0).next().unwrap().to_vec()).unwrap();
                (name, e.iter().find(|(t, _)| *t == 2).map_or(Vec::new(), |(_, d)| attrs(d)))
            })
            .collect()
    }

    fn names(m: &Msg) -> Vec<String> {
        exprs(m).into_iter().map(|(n, _)| n).collect()
    }

    /// The verdict of a rule ending in `immediate`.
    fn verdict(m: &Msg) -> u32 {
        let e = exprs(m);
        let (name, data) = e.last().unwrap();
        assert_eq!(name, "immediate");
        be32(get(&attrs(get(&attrs(get(data, 2)), 2)), 1))
    }

    #[test]
    fn forward_keeps_networks_apart() {
        let msgs = forward_filter(&[bridge("ctrs1", false), bridge("ctrs22", false)]);
        assert_eq!(msgs.len(), 7);
        let rules = &msgs[1..];
        // Nothing from a bridge is accepted on the interface name alone: that
        // let any network reach any other.
        for r in rules {
            let e = exprs(r);
            let iifname_only = names(r) == ["meta", "cmp", "immediate"] && be32(get(&e[0].1, 2)) == 6;
            assert!(!iifname_only, "a bridge-to-any-bridge accept");
        }
        // One rule per bridge: in by it and out by it, the whole name. No
        // fib expression anywhere (WSL2's kernel has no nft_fib_ipv6).
        for (same, name) in rules[3..5].iter().zip([&b"ctrs1"[..], b"ctrs22"]) {
            assert_eq!(names(same), ["meta", "cmp", "meta", "cmp", "immediate"]);
            let e = exprs(same);
            let mut full = [0u8; 16];
            full[..name.len()].copy_from_slice(name);
            assert_eq!(be32(get(&e[0].1, 2)), 6, "meta iifname");
            assert_eq!(be32(get(&e[2].1, 2)), 7, "meta oifname");
            for c in [&e[1].1, &e[3].1] {
                assert_eq!(be32(get(c, 2)), 0, "cmp eq");
                assert_eq!(get(&attrs(get(c, 3)), 1), &full);
            }
            assert_eq!(verdict(same), libc::NF_ACCEPT as u32);
        }
        // and everything else headed into a bridge is dropped
        assert_eq!(names(&rules[5]), ["immediate"]);
        assert_eq!(verdict(&rules[5]), libc::NF_DROP as u32);
        // ahead of it: replies, not into a bridge, published ports
        assert_eq!(be32(get(&exprs(&rules[0])[0].1, 2)), 0, "ct state");
        assert_eq!(verdict(&rules[1]), libc::NF_ACCEPT as u32);
        assert_eq!(be32(get(&exprs(&rules[1])[0].1, 2)), 22, "meta oifgroup");
        assert_eq!(get(&attrs(get(&exprs(&rules[1])[1].1, 3)), 1), BRIDGE_GROUP.to_ne_bytes(), "not into one of ctrs's bridges");
        assert_eq!(be32(get(&exprs(&rules[2])[0].1, 2)), 2, "ct status");
    }

    fn bridge(name: &str, internal: bool) -> Bridge {
        Bridge { name: name.to_owned(), gateway: Some(([10, 5, 0, 1], 20)), subnet6: None, internal }
    }

    #[test]
    fn nothing_starts_on_an_internal_network_and_leaves_it() {
        let msgs = forward_filter(&[bridge("ctrs1", false), bridge("ctrs2", true)]);
        assert_eq!(msgs.len(), 9, "two more rules, for the internal bridge alone");
        // A forged source is dropped ahead of the accept for replies.
        let e = exprs(&msgs[1]);
        assert_eq!(names(&msgs[1]), ["meta", "cmp", "payload", "bitwise", "cmp", "immediate"]);
        assert_eq!((be32(get(&e[2].1, 3)), be32(get(&e[2].1, 4))), (12, 4), "ip saddr");
        assert_eq!(get(&attrs(get(&e[3].1, 4)), 1), &[255, 255, 0xf0, 0]);
        assert_eq!((be32(get(&e[4].1, 2)), get(&attrs(get(&e[4].1, 3)), 1)), (1, &[10, 5, 0, 0][..]), "!= the subnet");
        assert_eq!(verdict(&msgs[1]), libc::NF_DROP as u32);
        // Ahead of every accept but the one for replies.
        let e = exprs(&msgs[3]);
        assert_eq!(names(&msgs[3]), ["meta", "cmp", "meta", "cmp", "immediate"]);
        assert_eq!((be32(get(&e[0].1, 2)), be32(get(&e[1].1, 2))), (6, 0), "iifname ==");
        assert_eq!((be32(get(&e[2].1, 2)), be32(get(&e[3].1, 2))), (7, 1), "oifname !=");
        for c in [&e[1].1, &e[3].1] {
            assert_eq!(&get(&attrs(get(c, 3)), 1)[..6], b"ctrs2\0");
        }
        assert_eq!(verdict(&msgs[3]), libc::NF_DROP as u32);
        // IPv6: ahead of the replies too.
        let v6 = forward_filter_in(libc::NFPROTO_IPV6 as u8, &[bridge("ctrs2", true)]);
        assert_eq!((names(&v6[1]), verdict(&v6[1])), (names(&msgs[3]), libc::NF_DROP as u32));
    }

    #[test]
    fn a_container_reaching_a_published_port_is_masqueraded() {
        // A container connecting to a published port arrives on its bridge;
        // the server must see its own gateway, and answer through this
        // machine, or a connection to a server on the same network hangs.
        let r = bridge_hairpin_masq_rule();
        assert_eq!(names(&r), ["meta", "cmp", "meta", "cmp", "ct", "bitwise", "cmp", "masq"]);
        let e = exprs(&r);
        assert_eq!(be32(get(&e[0].1, 2)), 21, "meta iifgroup");
        assert_eq!(get(&attrs(get(&e[1].1, 3)), 1), BRIDGE_GROUP.to_ne_bytes(), "iifgroup ctrs");
        assert_eq!(be32(get(&e[1].1, 2)), 0, "cmp eq");
        assert_eq!(be32(get(&e[2].1, 2)), 22, "meta oifgroup");
        assert_eq!(get(&attrs(get(&e[3].1, 3)), 1), BRIDGE_GROUP.to_ne_bytes(), "oifgroup ctrs");
        assert_eq!(be32(get(&e[4].1, 2)), 2, "ct status");
        let mask = get(&attrs(get(&e[5].1, 4)), 1);
        assert_eq!(mask, &CT_STATUS_DNAT.to_ne_bytes(), "IPS_DST_NAT");
        assert_eq!(be32(get(&e[6].1, 2)), 1, "cmp neq");
        assert_eq!(get(&attrs(get(&e[6].1, 3)), 1), &[0; 4], "a destination-NATed packet");
    }

    #[test]
    fn ipv6_masquerade_matches_the_network_by_source() {
        let subnet = [0xfd, 0, 0, 1, 0, 2, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0];
        let r = masq6_rule(subnet, 64);
        assert_eq!(r.buf[16], libc::NFPROTO_IPV6 as u8, "an ip6 table");
        assert_eq!(names(&r), ["payload", "bitwise", "cmp", "meta", "cmp", "masq"]);
        let e = exprs(&r);
        // network header + 8, 16 bytes: ip6 saddr
        assert_eq!((be32(get(&e[0].1, 2)), be32(get(&e[0].1, 3)), be32(get(&e[0].1, 4))), (1, 8, 16));
        let mask = get(&attrs(get(&e[1].1, 4)), 1);
        assert_eq!(mask, &[255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(get(&attrs(get(&e[2].1, 3)), 1), &subnet);
        assert_eq!(be32(get(&e[3].1, 2)), 22, "meta oifgroup");
        assert_eq!(be32(get(&e[4].1, 2)), 1, "cmp neq");
        let odd = masq6_rule(subnet, 61);
        let e = exprs(&odd);
        assert_eq!(get(&attrs(get(&e[1].1, 4)), 1)[..8], [255, 255, 255, 255, 255, 255, 255, 0xf8]);
        // the IPv6 forward filter is the IPv4 one in another family
        let bridges = [bridge("ctrs3", true)];
        let f = forward_filter_in(libc::NFPROTO_IPV6 as u8, &bridges);
        assert_eq!(f.len() + 1, forward_filter(&bridges).len(), "but for the forged sources of an internal network");
        assert!(f[1..].iter().all(|m| !names(m).contains(&"fib".to_owned())), "no nft_fib_ipv6 needed");
        assert!(f.iter().all(|m| m.buf[16] == libc::NFPROTO_IPV6 as u8));
    }

    #[test]
    fn a_container_port_sends_frames_back_out_of_itself() {
        let m = bridge_port(7, Port::Open);
        assert_eq!(u16::from_ne_bytes([m.buf[4], m.buf[5]]), RTM_SETLINK);
        // ifinfomsg: AF_BRIDGE, then the port's index
        assert_eq!(m.buf[16], libc::AF_BRIDGE as u8);
        assert_eq!(i32::from_ne_bytes(m.buf[20..24].try_into().unwrap()), 7);
        let a = attrs(&m.buf[32..]);
        let port = attrs(get(&a, IFLA_PROTINFO));
        assert_eq!(get(&port, IFLA_BRPORT_MODE), &[1], "hairpin on");
        assert!(port.iter().all(|(k, _)| *k != IFLA_BRPORT_ISOLATED), "not isolated unless ICC is off");
        let m = bridge_port(7, Port::Isolated);
        let port = attrs(get(&attrs(&m.buf[32..]), IFLA_PROTINFO));
        assert_eq!((get(&port, IFLA_BRPORT_MODE), get(&port, IFLA_BRPORT_ISOLATED)), (&[1u8][..], &[1u8][..]), "hairpin on, isolated");
    }

    #[test]
    fn dns_for_a_bridges_own_gateway_is_never_forwarded() {
        let r = own_gateway_dns_rule(libc::IPPROTO_UDP);
        assert_eq!(names(&r), ["meta", "cmp", "meta", "cmp", "payload", "cmp", "fib", "cmp", "immediate"]);
        let e = exprs(&r);
        assert_eq!(be32(get(&e[0].1, 2)), 21, "meta iifgroup");
        assert_eq!(get(&attrs(get(&e[1].1, 3)), 1), BRIDGE_GROUP.to_ne_bytes());
        assert_eq!(get(&attrs(get(&e[3].1, 3)), 1), &[libc::IPPROTO_UDP as u8]);
        assert_eq!(get(&attrs(get(&e[5].1, 3)), 1), &53u16.to_be_bytes());
        // fib daddr . iif type: local on the interface it came in by
        assert_eq!((be32(get(&e[6].1, 2)), be32(get(&e[6].1, 3))), (3, 2 | 8));
        assert_eq!(get(&attrs(get(&e[7].1, 3)), 1), &2u32.to_ne_bytes(), "RTN_LOCAL");
        assert_eq!(verdict(&r), libc::NF_ACCEPT as u32);
    }

    #[test]
    fn host_relay_takes_only_redirected_connections() {
        let r = host_relay_guard(1026);
        assert_eq!(names(&r), ["meta", "cmp", "payload", "cmp", "ct", "bitwise", "cmp", "immediate"]);
        let e = exprs(&r);
        assert_eq!(get(&attrs(get(&e[1].1, 3)), 1), &[libc::IPPROTO_TCP as u8]);
        // transport header + 2, 2 bytes: dport
        assert_eq!((be32(get(&e[2].1, 2)), be32(get(&e[2].1, 3)), be32(get(&e[2].1, 4))), (2, 2, 2));
        assert_eq!(get(&attrs(get(&e[3].1, 3)), 1), &1026u16.to_be_bytes());
        assert_eq!(be32(get(&e[4].1, 2)), 2, "ct status");
        assert_eq!(get(&attrs(get(&e[5].1, 4)), 1), &CT_STATUS_DNAT.to_ne_bytes());
        assert_eq!(be32(get(&e[6].1, 2)), 0, "== 0");
        assert_eq!(verdict(&r), libc::NF_DROP as u32);
    }
}
