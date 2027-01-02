//! Guest networking: the uplink (eth0, configured by DHCP from Apple's NAT),
//! container bridges with masquerade, and each container's veth.

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};

use super::netlink::{self, Netlink};
use super::sys;

pub const UPLINK: &str = "eth0";
/// What `host.docker.internal` resolves to inside containers. Connections to
/// it are redirected to the agent and relayed to the Mac's localhost.
pub const HOST_ADDR: [u8; 4] = [198, 19, 248, 254];
/// Where the redirect lands: the agent's listener for host-bound connections.
pub const HOST_RELAY_PORT: u16 = 1026;
/// Container interfaces stay below this, so any uplink MTU fits, unless
/// their network asks for another.
const CONTAINER_MTU: u32 = 1500;

#[derive(Debug, Clone, Default)]
pub struct Lease {
    pub ip: [u8; 4],
    pub prefix: u8,
    pub gateway: [u8; 4],
    pub dns: Vec<[u8; 4]>,
}

pub fn ip_str(a: [u8; 4]) -> String {
    format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3])
}

pub fn parse_ip(s: &str) -> Option<[u8; 4]> {
    s.parse::<std::net::Ipv4Addr>().ok().map(|a| a.octets())
}

/// A container's IPv6 side on an IPv6 network: its address and prefix, and
/// the gateway (the bridge's own address).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ip6 {
    pub ip: [u8; 16],
    pub prefix: u8,
    pub gateway: [u8; 16],
}

impl Ip6 {
    /// Whether the network has an IPv6 gateway (not `gateway_mode_ipv6=isolated`).
    fn has_gateway(&self) -> bool {
        self.gateway != [0; 16]
    }

    /// From a network's `ip6=` and `gw6=` settings; None on IPv4-only ones.
    pub fn from_opts(opts: ctrs_proto::StrList<'_>) -> Option<Ip6> {
        use ctrs_proto::net_opts as k;
        let (ip, prefix) = k::values(opts, k::IP6).next()?.split_once('/')?;
        let gateway = k::values(opts, k::GW6).next()?;
        Some(Ip6 {
            ip: ip.parse::<std::net::Ipv6Addr>().ok()?.octets(),
            prefix: prefix.parse().ok().filter(|p| *p <= 128)?,
            gateway: gateway.parse::<std::net::Ipv6Addr>().ok()?.octets(),
        })
    }

    /// The network's subnet, as the masquerade rule matches it.
    fn subnet(&self) -> [u8; 16] {
        let bits = u128::from_be_bytes(self.ip);
        let mask = if self.prefix == 0 { 0 } else { u128::MAX << (128 - self.prefix as u32) };
        (bits & mask).to_be_bytes()
    }
}

/// How a container is plugged into one network, from its settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Plug {
    /// `--internal`: no default route, and the firewall drops what would
    /// leave the network all the same.
    pub internal: bool,
    /// IPv6-only: no IPv4 address on the container or the bridge.
    pub no_ipv4: bool,
    /// The network's MTU, when it is not [`CONTAINER_MTU`]; the bridge
    /// takes the smallest of its ports'.
    pub mtu: Option<u32>,
    /// No traffic with the network's other containers (ICC off).
    pub isolated: bool,
    /// What leaves the engine keeps the containers' own addresses.
    pub no_masquerade: bool,
    /// The bridge gets no IPv4 address.
    pub bridge_no_ipv4: bool,
}

impl Plug {
    pub fn from_opts(opts: ctrs_proto::StrList<'_>) -> Plug {
        use ctrs_proto::net_opts as k;
        let on = |key| k::values(opts, key).next().is_some();
        Plug {
            internal: on(k::INTERNAL),
            no_ipv4: on(k::NO_IPV4),
            mtu: k::values(opts, k::MTU).next().and_then(|m| m.parse().ok()),
            isolated: on(k::ISOLATED),
            no_masquerade: on(k::NO_MASQUERADE),
            bridge_no_ipv4: on(k::BRIDGE_NO_IPV4),
        }
    }

    /// Whether the bridge has an IPv4 address of its own, the gateway.
    pub fn bridge_has_ipv4(&self) -> bool {
        !self.no_ipv4 && !self.bridge_no_ipv4
    }

    /// Whether an endpoint with these gateways has a way out of its network,
    /// as moby's `hasExternalAccess` asks before it forwards lookups.
    pub fn leads_out(&self, gateway: [u8; 4], v6: Option<Ip6>) -> bool {
        !self.internal && ((!self.no_ipv4 && gateway != [0; 4]) || v6.is_some_and(|v| v.has_gateway()))
    }
}

/// What an endpoint asks of its interface in the container: its name and
/// its interface sysctls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Iface<'a> {
    pub name: String,
    sysctls: Vec<&'a str>,
}

impl<'a> Iface<'a> {
    /// From the network's settings; the name is `eth<n>` unless one is given.
    pub fn from_opts(opts: ctrs_proto::StrList<'a>, n: u32) -> Iface<'a> {
        use ctrs_proto::net_opts as k;
        Iface { name: k::values(opts, k::IFNAME).next().map_or_else(|| format!("eth{n}"), str::to_owned), sysctls: k::values(opts, k::SYSCTL).collect() }
    }
}

/// Writes an endpoint's `net.X.Y.IFNAME.Z=V` sysctls for `ifname`, in the
/// calling thread's network namespace, with libnetwork's checks and words.
fn write_iface_sysctls(ifname: &str, sysctls: &[&str]) -> io::Result<()> {
    for sc in sysctls {
        let Some((key, value)) = sc.split_once('=') else {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("expected sysctl '{sc}' to have format name=value")));
        };
        let parts: Vec<&str> = key.split('.').collect();
        if parts.len() != 5 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("expected sysctl '{sc}' to have format net.X.Y.IFNAME.Z")));
        }
        let path = format!("/proc/sys/{}/{}/{}/{ifname}/{}", parts[0], parts[1], parts[2], parts[4]);
        if !std::fs::metadata(&path).is_ok_and(|m| m.is_file()) {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("{path} is not a sysctl file")));
        }
        let current = std::fs::read_to_string(&path).map_err(|e| io::Error::new(e.kind(), format!("unable to read '{path}': {}", super::hostopts::errno_text(&e))))?;
        if current.trim() != value {
            std::fs::write(&path, value).map_err(|e| io::Error::new(e.kind(), format!("unable to write to '{path}': {}", super::hostopts::errno_text(&e))))?;
        }
    }
    Ok(())
}

pub fn ip6_str(a: [u8; 16]) -> String {
    std::net::Ipv6Addr::from(a).to_string()
}

/// The MAC a container gets on an address when its settings carry none
/// (the host always sends one now: random per start, as Docker 28 makes
/// it): `02:42` then the four bytes. Only a host too old to send a MAC uses
/// it.
pub fn mac_for(ip: [u8; 4]) -> [u8; 6] {
    [0x02, 0x42, ip[0], ip[1], ip[2], ip[3]]
}

/// `02:42:ac:11:00:02`.
pub fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let mut mac = [0u8; 6];
    let mut parts = s.split(':');
    for b in &mut mac {
        *b = u8::from_str_radix(parts.next()?, 16).ok()?;
    }
    parts.next().is_none().then_some(mac)
}

/// Readies a Linux host's network for the containers' traffic, whichever
/// interfaces it has now or gets later: it may be offline yet.
pub fn host_network() -> io::Result<()> {
    sys::write_file("/proc/sys/net/ipv4/ip_forward", "1")?;
    // The tunnel drivers are built in on most hosts, and each adds its idle
    // fallback device (tunl0, gre0, ersat0 …) to every network namespace: a
    // container would see them and a `--network none` one would not have
    // loopback alone. They stay in the host's own namespace, as in the VM
    // and as on a machine that loads the drivers as modules.
    let _ = sys::write_file("/proc/sys/net/core/fb_tunnels_only_for_init_net", "1");
    // No host.docker.internal loopback redirect on a Linux host: it would
    // let containers reach the real machine's 127.0.0.1 services. host.docker
    // .internal maps to the bridge gateway instead (write_etc_files).
    publish(&[])?;
    netlink::host_forwarding(true)
}

/// What ctrs's IPv4 table was last built from, so it can be rebuilt when a
/// bridge comes or goes (the forward filter has a rule per bridge).
struct Nat {
    /// The VM's; a Linux host's rules name none.
    uplink: i32,
    redirect: bool,
    dnat: Vec<netlink::Dnat>,
    gateway: [u8; 4],
}

static NAT: std::sync::Mutex<Option<Nat>> = std::sync::Mutex::new(None);
/// The kernel has no nft_fib_ipv4 (`fib daddr type local`): ports
/// published on every address are matched per address of this machine.
static NO_FIB4: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Builds ctrs's IPv4 table from `nat` and the bridges made so far, and
/// keeps `nat` for `refresh_nat`.
fn install_nat(nat: Nat) -> io::Result<()> {
    use std::sync::atomic::Ordering;
    let made = MADE_BRIDGES.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let bridges: Vec<netlink::Bridge> = made.iter().map(|m| netlink::Bridge { name: m.name.clone(), gateway: m.gateway, subnet6: None, internal: m.internal }).collect();
    let subnets: Vec<([u8; 4], u8)> = made.iter().filter_map(|m| m.subnet).collect();
    let unmasked: Vec<([u8; 4], u8)> = made.iter().filter_map(|m| m.unmasked).collect();
    let dns: Vec<netlink::DnsPorts> = made.iter().filter_map(|m| m.dns.clone()).collect();
    let any_addr = nat.dnat.iter().any(|d| d.host_ip == [0; 4]);
    let install = |local: Option<&[[u8; 4]]>| netlink::install_nat_from(nat.uplink, HOST_ADDR, HOST_RELAY_PORT, nat.redirect, &nat.dnat, nat.gateway, &bridges, &subnets, &unmasked, &dns, local);
    let r = if any_addr && NO_FIB4.load(Ordering::Relaxed) {
        install(Some(&local_addrs()))
    } else {
        match install(None) {
            Err(e) if any_addr && e.raw_os_error() == Some(libc::ENOENT) => {
                eprintln!("ctrs-init: no nft_fib_ipv4 in this kernel; ports published on every address match this machine's addresses one by one");
                NO_FIB4.store(true, Ordering::Relaxed);
                install(Some(&local_addrs()))
            }
            r => r,
        }
    };
    if r.is_ok() {
        *NAT.lock().unwrap_or_else(|e| e.into_inner()) = Some(nat);
    }
    r
}

/// Rebuilds ctrs's IPv4 table as last built, for the bridges there are now.
fn refresh_nat() -> io::Result<()> {
    let nat = NAT.lock().unwrap_or_else(|e| e.into_inner()).take();
    match nat {
        Some(n) => {
            let keep = Nat { uplink: n.uplink, redirect: n.redirect, dnat: n.dnat.clone(), gateway: n.gateway };
            let r = install_nat(n);
            if r.is_err() {
                *NAT.lock().unwrap_or_else(|e| e.into_inner()) = Some(keep);
            }
            r
        }
        None => Ok(()),
    }
}

/// Whether one of `servers` is an address of this machine itself, as WSL's
/// DNS forwarder is (10.255.255.254, on `lo`). Containers on a bridge can't
/// count on such a resolver: under WSL a third of the queries from a
/// container's namespace go unanswered, while the host's own are fine. Their
/// queries then go through the agent's resolver (127.0.0.11), which asks it
/// from the host's side.
pub fn local_resolver(servers: &[[u8; 4]]) -> bool {
    !servers.is_empty() && {
        let local = local_addrs();
        servers.iter().any(|s| local.contains(s))
    }
}

/// This machine's IPv4 addresses but loopback, what `fib daddr type local`
/// matches.
fn local_addrs() -> Vec<[u8; 4]> {
    let mut out = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list`, freed below; entries are read only while it lives.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return out;
    }
    let mut p = list;
    while !p.is_null() {
        // SAFETY: `p` is an entry of the list getifaddrs returned.
        let ifa = unsafe { &*p };
        if !ifa.ifa_addr.is_null() && i32::from(unsafe { (*ifa.ifa_addr).sa_family }) == libc::AF_INET {
            // SAFETY: an AF_INET address is a sockaddr_in.
            let a = unsafe { (*(ifa.ifa_addr as *const libc::sockaddr_in)).sin_addr.s_addr }.to_ne_bytes();
            if a[0] != 127 && !out.contains(&a) {
                out.push(a);
            }
        }
        p = ifa.ifa_next;
    }
    // SAFETY: the list getifaddrs returned, freed once.
    unsafe { libc::freeifaddrs(list) };
    out
}

/// Linux host: makes these, and only these, the published ports the kernel
/// forwards (see `netlink::Dnat`).
pub fn publish(dnat: &[netlink::Dnat]) -> io::Result<()> {
    install_nat(Nat { uplink: 0, redirect: false, dnat: dnat.to_vec(), gateway: [0; 4] })
}

/// Brings the uplink up and returns a DHCP client for it, or None if the VM
/// has no network card.
pub fn uplink() -> io::Result<Option<Dhcp>> {
    let Ok(index) = netlink::index_of(UPLINK) else { return Ok(None) };
    let mut nl = Netlink::open(libc::NETLINK_ROUTE)?;
    netlink::set_up(&mut nl, index)?;
    sys::write_file("/proc/sys/net/ipv4/ip_forward", "1")?;
    // The tunnel drivers are built in, and each would add its idle fallback
    // device (tunl0, gre0, sit0, ip6tnl0...) to every container's network:
    // they stay in the VM's own, as on a machine that loads them as modules.
    let _ = sys::write_file("/proc/sys/net/core/fb_tunnels_only_for_init_net", "1");
    install_nat(Nat { uplink: index, redirect: true, dnat: Vec::new(), gateway: [0; 4] })?;
    let _ = VM_UPLINK_INDEX.set(index);
    Ok(Some(Dhcp::start(index)?))
}

/// The VM's uplink (eth0), once `uplink` brought it up.
static VM_UPLINK_INDEX: std::sync::OnceLock<i32> = std::sync::OnceLock::new();

/// In the VM: makes these the published ports the kernel forwards from the
/// uplink, for connections the Mac makes from `gateway` (its address on the
/// NAT network). The table is rebuilt whole, so the host.docker.internal
/// redirect stays.
pub fn publish_vm(dnat: &[netlink::Dnat], gateway: [u8; 4]) -> io::Result<()> {
    let index = *VM_UPLINK_INDEX.get().ok_or_else(|| io::Error::other("no uplink"))?;
    install_nat(Nat { uplink: index, redirect: true, dnat: dnat.to_vec(), gateway })
}

enum DhcpState {
    Discovering,
    Requesting { offered: [u8; 4], server: [u8; 4] },
    Bound,
}

/// A small DHCP client run from the agent's poll loop: the agent must stay
/// single-threaded, and boot should never wait for a lease.
pub struct Dhcp {
    sock: OwnedFd,
    index: i32,
    mac: [u8; 6],
    xid: u32,
    state: DhcpState,
    next_send: Instant,
    attempt: u32,
    pub lease: Option<Lease>,
}

impl Dhcp {
    fn start(index: i32) -> io::Result<Dhcp> {
        // SAFETY: plain socket setup; the fd is owned immediately.
        let sock = unsafe {
            let fd = sys::check(libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) as _, "dhcp socket")?;
            OwnedFd::from_raw_fd(fd as i32)
        };
        let one: libc::c_int = 1;
        let set = |opt, val: &[u8]| {
            // SAFETY: setsockopt with a buffer of the stated length.
            unsafe { libc::setsockopt(sock.as_raw_fd(), libc::SOL_SOCKET, opt, val.as_ptr().cast(), val.len() as u32) }
        };
        set(libc::SO_BROADCAST, &one.to_ne_bytes());
        set(libc::SO_REUSEADDR, &one.to_ne_bytes());
        set(libc::SO_BINDTODEVICE, b"eth0\0");
        let addr = sockaddr([0, 0, 0, 0], 68);
        // SAFETY: binding to a valid sockaddr_in.
        sys::check(unsafe { libc::bind(sock.as_raw_fd(), (&addr as *const libc::sockaddr_in).cast(), std::mem::size_of::<libc::sockaddr_in>() as u32) } as _, "dhcp bind")?;
        let mut d = Dhcp {
            mac: mac_of(UPLINK)?,
            sock,
            index,
            xid: random_u32(),
            state: DhcpState::Discovering,
            next_send: Instant::now(),
            attempt: 0,
            lease: None,
        };
        d.send()?;
        Ok(d)
    }

    pub fn fd(&self) -> i32 {
        self.sock.as_raw_fd()
    }

    /// Milliseconds until the next retransmission, for poll's timeout.
    pub fn timeout_ms(&self) -> i32 {
        if matches!(self.state, DhcpState::Bound) {
            return -1;
        }
        self.next_send.saturating_duration_since(Instant::now()).as_millis().min(i32::MAX as u128) as i32
    }

    pub fn on_timer(&mut self) -> io::Result<()> {
        if !matches!(self.state, DhcpState::Bound) && Instant::now() >= self.next_send {
            self.send()?;
        }
        Ok(())
    }

    fn send(&mut self) -> io::Result<()> {
        let mut p = vec![0u8; 240];
        p[0] = 1; // BOOTREQUEST
        p[1] = 1; // Ethernet
        p[2] = 6;
        p[4..8].copy_from_slice(&self.xid.to_be_bytes());
        p[10] = 0x80; // ask for broadcast replies: we have no address yet
        p[28..34].copy_from_slice(&self.mac);
        p[236..240].copy_from_slice(&[99, 130, 83, 99]);
        match self.state {
            DhcpState::Discovering => p.extend_from_slice(&[53, 1, 1]),
            DhcpState::Requesting { offered, server } => {
                p.extend_from_slice(&[53, 1, 3, 50, 4]);
                p.extend_from_slice(&offered);
                p.extend_from_slice(&[54, 4]);
                p.extend_from_slice(&server);
            }
            DhcpState::Bound => return Ok(()),
        }
        p.extend_from_slice(&[55, 3, 1, 3, 6, 255]);
        p.resize(300, 0);
        let to = sockaddr([255, 255, 255, 255], 67);
        // SAFETY: sending a buffer we own to a valid sockaddr_in.
        unsafe { libc::sendto(self.sock.as_raw_fd(), p.as_ptr().cast(), p.len(), 0, (&to as *const libc::sockaddr_in).cast(), std::mem::size_of::<libc::sockaddr_in>() as u32) };
        self.attempt += 1;
        self.next_send = Instant::now() + Duration::from_millis((250u64 << self.attempt.min(5)).min(4000));
        Ok(())
    }

    /// Handles a reply. Returns true once a lease has been configured.
    pub fn on_readable(&mut self) -> io::Result<bool> {
        let mut buf = [0u8; 1500];
        loop {
            // SAFETY: receiving into a buffer we own.
            let n = unsafe { libc::recv(self.sock.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
            if n <= 0 {
                return Ok(false);
            }
            let p = &buf[..n as usize];
            if p.len() < 240 || p[0] != 2 || p[4..8] != self.xid.to_be_bytes() || p[236..240] != [99, 130, 83, 99] {
                continue;
            }
            let yiaddr: [u8; 4] = p[16..20].try_into().expect("4");
            let (mut kind, mut mask, mut router, mut server, mut dns) = (0u8, [255, 255, 255, 0], [0u8; 4], [0u8; 4], Vec::new());
            let mut i = 240;
            while i + 1 < p.len() && p[i] != 255 {
                if p[i] == 0 {
                    i += 1;
                    continue;
                }
                let (code, len) = (p[i], p[i + 1] as usize);
                let Some(v) = p.get(i + 2..i + 2 + len) else { break };
                match code {
                    53 if len == 1 => kind = v[0],
                    1 if len == 4 => mask = v.try_into().expect("4"),
                    3 if len >= 4 => router = v[..4].try_into().expect("4"),
                    54 if len == 4 => server = v.try_into().expect("4"),
                    6 => dns = v.as_chunks::<4>().0.to_vec(),
                    _ => {}
                }
                i += 2 + len;
            }
            match (&self.state, kind) {
                (DhcpState::Discovering, 2) => {
                    self.state = DhcpState::Requesting { offered: yiaddr, server };
                    self.attempt = 0;
                    self.send()?;
                }
                (DhcpState::Requesting { .. }, 5) => {
                    let lease = Lease { ip: yiaddr, prefix: u32::from_be_bytes(mask).count_ones() as u8, gateway: router, dns };
                    let mut nl = Netlink::open(libc::NETLINK_ROUTE)?;
                    netlink::add_address(&mut nl, self.index, lease.ip, lease.prefix)?;
                    netlink::add_default_route(&mut nl, self.index, lease.gateway)?;
                    self.state = DhcpState::Bound;
                    self.lease = Some(lease);
                    return Ok(true);
                }
                (DhcpState::Requesting { .. }, 6) => {
                    // NAK: start over.
                    self.state = DhcpState::Discovering;
                    self.attempt = 0;
                    self.send()?;
                }
                _ => {}
            }
        }
    }
}

fn random_u32() -> u32 {
    let mut b = [0u8; 4];
    let _ = std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b));
    u32::from_ne_bytes(b) | 1
}

fn sockaddr(ip: [u8; 4], port: u16) -> libc::sockaddr_in {
    // SAFETY: sockaddr_in is plain data; all-zero is valid.
    let mut a: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    a.sin_family = libc::AF_INET as libc::sa_family_t;
    a.sin_port = port.to_be();
    a.sin_addr.s_addr = u32::from_ne_bytes(ip);
    a
}

fn mac_of(name: &str) -> io::Result<[u8; 6]> {
    // SAFETY: plain socket + SIOCGIFHWADDR on a zeroed ifreq.
    unsafe {
        let fd = sys::check(libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) as _, "socket")?;
        let sock = OwnedFd::from_raw_fd(fd as i32);
        let mut req: libc::ifreq = std::mem::zeroed();
        for (d, s) in req.ifr_name.iter_mut().zip(name.bytes()) {
            *d = s as libc::c_char;
        }
        sys::check(libc::ioctl(sock.as_raw_fd(), libc::SIOCGIFHWADDR as libc::Ioctl, &mut req) as _, "hwaddr")?;
        let mut mac = [0u8; 6];
        for (d, s) in mac.iter_mut().zip(req.ifr_ifru.ifru_hwaddr.sa_data.iter()) {
            *d = c_char_as_u8(*s);
        }
        Ok(mac)
    }
}

// c_char is unsigned on aarch64 and signed on x86_64; the cast is load-bearing on one of them.
fn c_char_as_u8(c: libc::c_char) -> u8 {
    c as u8
}

/// The IPv6 subnet, prefix and gateway a bridge has, if its network has
/// IPv6 (the gateway unspecified when it has none).
type Bridge6 = Option<([u8; 16], u8, [u8; 16])>;

/// Bridges that exist so far: name → (index, gateway (none when the
/// bridge has no IPv4 address), prefix, IPv6, the subnet it does not
/// masquerade, whether it is `--internal`).
type Made6 = HashMap<String, (i32, Option<[u8; 4]>, u8, Bridge6, Unmasked, bool)>;
/// A network's IPv4 subnet (address, prefix) whose traffic leaves the
/// engine unmasqueraded, or none.
type Unmasked = Option<([u8; 4], u8)>;
#[derive(Default)]
pub struct Bridges {
    made: Made6,
    /// Whether ctrs's IPv6 table is there.
    table6: bool,
}

impl Bridges {
    /// Creates the bridge (once) with its gateway address (and IPv6 one)
    /// and brings it up, with its rules in ctrs's tables. All or nothing: on
    /// an error the bridge is gone again and not recorded, so the next
    /// container tries afresh rather than starting with half the rules.
    pub fn ensure(&mut self, name: &str, gateway: Option<[u8; 4]>, prefix: u8, v6: Option<Ip6>, unmasked: Unmasked, internal: bool) -> io::Result<i32> {
        let want6 = v6.map(|v| (v.subnet(), v.prefix, v.gateway));
        match self.made.get(name) {
            Some(&(i, g, p, b6, u, int)) if (g, p, b6, u, int) == (gateway, prefix, want6, unmasked, internal) => return Ok(i),
            // The network was removed and its bridge name reused for one
            // with another subnet: start the bridge afresh.
            Some(_) => {
                self.remove(name);
            }
            None => {}
        }
        let r = self.bring_up(name, gateway, prefix, v6, unmasked, internal);
        if r.is_err() {
            if let Ok(mut nl) = Netlink::open(libc::NETLINK_ROUTE) {
                let _ = netlink::delete_link(&mut nl, name);
            }
            MADE_BRIDGES.lock().unwrap_or_else(|e| e.into_inner()).retain(|m| m.name != name);
            self.made.remove(name);
            let _ = refresh_nat();
            let _ = self.update_v6(None);
        }
        r
    }

    fn bring_up(&mut self, name: &str, gateway: Option<[u8; 4]>, prefix: u8, v6: Option<Ip6>, unmasked: Unmasked, internal: bool) -> io::Result<i32> {
        let mut nl = Netlink::open(libc::NETLINK_ROUTE)?;
        netlink::create_bridge(&mut nl, name)?;
        let mut made = MADE_BRIDGES.lock().unwrap_or_else(|e| e.into_inner());
        made.retain(|m| m.name != name);
        made.push(MadeBridge { name: name.to_owned(), subnet: gateway.map(|g| (subnet_of(g, prefix), prefix)), unmasked, dns: None, gateway: gateway.map(|g| (g, prefix)), internal });
        drop(made);
        let index = netlink::index_of(name)?;
        if let Some(g) = gateway {
            netlink::add_address(&mut nl, index, g, prefix)?;
        }
        if let Some(v) = v6.filter(Ip6::has_gateway) {
            netlink::add_address6(&mut nl, index, v.gateway, v.prefix)?;
        }
        netlink::set_up(&mut nl, index)?;
        if super::transport::is_host_process() {
            // Published ports on a Linux host are relayed on loopback, never
            // DNATed from 127.0.0.1, so the bridge needs no `route_localnet`;
            // an older engine set it on bridges that may still exist.
            let _ = sys::write_file(&format!("/proc/sys/net/ipv4/conf/{name}/route_localnet"), "0");
        }
        // The forward filter's rule for this bridge.
        refresh_nat()?;
        self.made.insert(name.to_owned(), (index, gateway, prefix, v6.map(|v| (v.subnet(), v.prefix, v.gateway)), unmasked, internal));
        self.update_v6(v6)?;
        Ok(index)
    }

    /// A removed network's bridge: deleting it takes its addresses and
    /// routes along; the IPv6 NAT rule for it goes too.
    pub fn remove(&mut self, name: &str) {
        if let Ok(mut nl) = Netlink::open(libc::NETLINK_ROUTE) {
            let _ = netlink::delete_link(&mut nl, name);
        }
        MADE_BRIDGES.lock().unwrap_or_else(|e| e.into_inner()).retain(|m| m.name != name);
        if let Err(e) = refresh_nat() {
            eprintln!("ctrs-init: NAT: {e}");
        }
        self.made.remove(name);
        if let Err(e) = self.update_v6(None) {
            eprintln!("ctrs-init: IPv6 NAT: {e}");
        }
    }

    /// Brings IPv6 in line with the bridges: forwarding is on while one of
    /// them has IPv6. The table is there then too, and for an `--internal`
    /// network without IPv6, whose containers can send such packets all the
    /// same. An engine with neither has none of it.
    fn update_v6(&mut self, added: Option<Ip6>) -> io::Result<()> {
        let mut subnets: Vec<([u8; 16], u8)> = Vec::new();
        let mut bridges: Vec<netlink::Bridge> = Vec::new();
        for (name, &(_, gateway, prefix, b6, unmasked, internal)) in &self.made {
            let subnet6 = b6.map(|(subnet, p, _)| (subnet, p));
            subnets.extend(subnet6.filter(|_| unmasked.is_none()));
            bridges.push(netlink::Bridge { name: name.clone(), gateway: gateway.map(|g| (g, prefix)), subnet6, internal });
        }
        let any6 = bridges.iter().any(|b| b.subnet6.is_some());
        if added.is_some() {
            ipv6_forwarding(true)?;
        } else if !any6 {
            let _ = ipv6_forwarding(false);
        }
        // Opening such a socket loads IPv6 where it is a module, as a
        // container's would after the table was left out. Any other error,
        // such as no descriptor left, does not say that there is none.
        let no_ipv6 = || std::net::UdpSocket::bind((std::net::Ipv6Addr::UNSPECIFIED, 0)).is_err_and(|e| e.raw_os_error() == Some(libc::EAFNOSUPPORT));
        let wanted = any6 || (bridges.iter().any(|b| b.internal) && !no_ipv6());
        if wanted || self.table6 {
            netlink::install_nat6(&subnets, if wanted { &bridges } else { &[] })?;
            self.table6 = wanted;
        }
        Ok(())
    }
}

/// What `ipv6_forwarding` changed, to put back: the old `all.forwarding`
/// and the interfaces whose `accept_ra` went from 1 to 2.
static V6_SAVED: std::sync::Mutex<Option<(String, Vec<String>)>> = std::sync::Mutex::new(None);

/// Turns IPv6 forwarding on (once) or back to how it was. A router ignores
/// router advertisements unless `accept_ra` is 2, so interfaces that took
/// them (the VM's uplink, a Linux host's own) are set to 2 first and keep
/// their IPv6 addresses and default route.
fn ipv6_forwarding(on: bool) -> io::Result<()> {
    let mut saved = V6_SAVED.lock().unwrap_or_else(|e| e.into_inner());
    let conf = "/proc/sys/net/ipv6/conf";
    if on {
        if saved.is_some() {
            return Ok(());
        }
        let old = std::fs::read_to_string(format!("{conf}/all/forwarding")).unwrap_or_default().trim().to_owned();
        if old == "1" {
            *saved = Some((old, Vec::new()));
            return Ok(());
        }
        let mut raised = Vec::new();
        for entry in std::fs::read_dir(conf)?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if matches!(name.as_str(), "all" | "default" | "lo") || name.starts_with("kv") || name.starts_with("kx") || netlink::is_ctrs_bridge(&name) {
                continue;
            }
            let path = format!("{conf}/{name}/accept_ra");
            if std::fs::read_to_string(&path).is_ok_and(|v| v.trim() == "1") && sys::write_file(&path, "2").is_ok() {
                raised.push(name);
            }
        }
        sys::write_file(&format!("{conf}/all/forwarding"), "1")?;
        *saved = Some((old, raised));
    } else if let Some((old, raised)) = saved.take() {
        if old != "1" {
            let _ = sys::write_file(&format!("{conf}/all/forwarding"), if old.is_empty() { "0" } else { &old });
        }
        for name in raised {
            let _ = sys::write_file(&format!("{conf}/{name}/accept_ra"), "1");
        }
    }
    Ok(())
}

/// A bridge this agent brought up, its IPv4 network, and the subnet it
/// does not masquerade.
#[derive(Debug, Clone)]
struct MadeBridge {
    name: String,
    subnet: Option<([u8; 4], u8)>,
    unmasked: Unmasked,
    /// Linux host: where the DNS server for its gateway's address listens.
    dns: Option<netlink::DnsPorts>,
    /// Its own IPv4 address and prefix.
    gateway: Option<([u8; 4], u8)>,
    /// `--internal`: nothing its containers start leaves it.
    internal: bool,
}

/// Linux host: DNS to port 53 of `gateway`, `bridge`'s own address, that comes
/// in by it goes to the agent's sockets there from now on.
pub fn redirect_dns(bridge: &str, gateway: [u8; 4], udp: u16, tcp: u16) -> io::Result<()> {
    if let Some(m) = MADE_BRIDGES.lock().unwrap_or_else(|e| e.into_inner()).iter_mut().find(|m| m.name == bridge) {
        m.dns = Some(netlink::DnsPorts { bridge: bridge.to_owned(), gateway, udp, tcp });
    }
    refresh_nat()
}

/// Every bridge this agent brought up, for `remove_bridges`.
static MADE_BRIDGES: std::sync::Mutex<Vec<MadeBridge>> = std::sync::Mutex::new(Vec::new());

/// Linux host, stopping: removes the bridges this agent brought up (only
/// those: another engine's may share the network namespace) and ctrs's
/// nftables table, so nothing of the engine is left in the host's network.
pub fn remove_host_network() {
    if let Err(e) = netlink::host_forwarding(false) {
        eprintln!("ctrs-init: removing host forwarding rules: {e}");
    }
    let made = std::mem::take(&mut *MADE_BRIDGES.lock().unwrap_or_else(|e| e.into_inner()));
    if let Ok(mut nl) = Netlink::open(libc::NETLINK_ROUTE) {
        for m in made {
            let _ = netlink::delete_link(&mut nl, &m.name);
        }
    }
    if let Err(e) = netlink::remove_nat() {
        eprintln!("ctrs-init: removing the nftables table: {e}");
    }
    let _ = netlink::install_nat6(&[], &[]);
    let _ = ipv6_forwarding(false);
}

/// `gwpriority=<n>`: the endpoint's `GwPriority`, the tie-break-free first
/// key of the default-gateway choice Docker 28 makes (`Endpoint.Less`).
pub const GW_PRIORITY: &str = "gwpriority";
/// `netname=<network>`: the network's name, the last key of that choice.
pub const NETWORK: &str = "netname";

/// The network's name, when the host says it.
pub fn network_name(opts: ctrs_proto::StrList<'_>) -> Option<&str> {
    ctrs_proto::net_opts::values(opts, NETWORK).next()
}

/// One of a container's endpoints, as the default-gateway choice sees it:
/// where it is, the network it is on, its priority, and the gateways it has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayEndpoint {
    /// The interface's name in the container.
    pub ifname: String,
    pub network: String,
    pub priority: i64,
    /// No default route at all (`--internal`, `gateway_mode=isolated`).
    pub internal: bool,
    pub gw4: Option<[u8; 4]>,
    pub gw6: Option<[u8; 16]>,
}

/// The endpoints that provide a container's IPv4 and IPv6 default gateway,
/// as indices into `eps`, in moby's `Endpoint.Less` order: the highest
/// `GwPriority` first; on a tie an endpoint that is not on a `docker_gw_bridge`
/// first (ctrs has none); then one that is not `internal`; then one with both
/// gateways before one with one before one with none; then network name.
/// `Sandbox.getGatewayEndpoint` takes the first endpoint of each family.
pub fn gateway_endpoints(eps: &[GatewayEndpoint]) -> (Option<usize>, Option<usize>) {
    let gateways = |e: &GatewayEndpoint| usize::from(e.gw4.is_some()) + usize::from(e.gw6.is_some());
    let mut order: Vec<usize> = (0..eps.len()).collect();
    order.sort_by(|&a, &b| {
        let (a, b) = (&eps[a], &eps[b]);
        b.priority.cmp(&a.priority).then_with(|| a.internal.cmp(&b.internal)).then_with(|| gateways(b).cmp(&gateways(a))).then_with(|| a.network.cmp(&b.network))
    });
    let first = |has: fn(&GatewayEndpoint) -> bool| order.iter().copied().find(|&i| has(&eps[i]));
    (first(|e| e.gw4.is_some()), first(|e| e.gw6.is_some()))
}

/// A registered endpoint: the container's first process, whose namespace
/// it is in, and the endpoint itself.
struct Registered {
    pid: libc::pid_t,
    endpoint: GatewayEndpoint,
}

/// The endpoints of running containers, by host-side veth. Kept so that a
/// disconnected endpoint's default route can move to the next one with the
/// container still running: the host knows the priorities of all its
/// endpoints and the guest only has to apply the choice again. A
/// container's endpoints are told apart by its first process: no other
/// process has that pid until the agent reaps it, and `forget_container`
/// drops them then. A namespace's inode number would not do, as the next
/// namespace made takes it as soon as the namespace is gone.
static GATEWAYS: std::sync::Mutex<Vec<(String, Registered)>> = std::sync::Mutex::new(Vec::new());

/// Notes the endpoint on `host_ifname` and gives the container the default
/// routes its endpoints' priorities ask for. `mac` is the interface's, and
/// `index` its index in the container's namespace.
fn register_endpoint(netns: &std::fs::File, pid: libc::pid_t, host_ifname: &str, endpoint: GatewayEndpoint, index: i32, mac: [u8; 6], ip: Option<[u8; 4]>, ip6: Option<[u8; 16]>) -> io::Result<()> {
    {
        let mut gateways = GATEWAYS.lock().unwrap_or_else(|e| e.into_inner());
        gateways.retain(|(v, _)| v != host_ifname);
        gateways.push((host_ifname.to_owned(), Registered { pid, endpoint }));
    }
    if let Err(e) = apply_gateways(netns, pid) {
        forget_endpoint(host_ifname);
        return Err(e);
    }
    // Docker 28 announces every endpoint's address as it comes up, so that a
    // neighbour that still holds the address's last MAC (an address is
    // reused at once, with a new random MAC) updates its entry now instead
    // of losing the container's packets until the entry expires.
    if let Err(e) = announce(netns, index, mac, ip, ip6) {
        eprintln!("ctrs-init: announcing the endpoint's address: {e}");
    }
    Ok(())
}

fn forget_endpoint(host_ifname: &str) -> Option<Registered> {
    let mut gateways = GATEWAYS.lock().unwrap_or_else(|e| e.into_inner());
    gateways.iter().position(|(v, _)| v == host_ifname).map(|i| gateways.remove(i).1)
}

/// Forgets every endpoint of the container whose first process is `pid`,
/// which the agent has just reaped: the pid may be another's from now on.
pub fn forget_container(pid: libc::pid_t) {
    GATEWAYS.lock().unwrap_or_else(|e| e.into_inner()).retain(|(_, r)| r.pid != pid);
}

/// Applies the default-gateway choice to the endpoints of the container
/// whose first process is `pid`, in its namespace `netns`: the default
/// routes go on the endpoints `gateway_endpoints` picks, or nowhere when
/// none has a gateway of that family.
fn apply_gateways(netns: &std::fs::File, pid: libc::pid_t) -> io::Result<()> {
    let eps: Vec<GatewayEndpoint> = GATEWAYS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(_, r)| r.pid == pid)
        .map(|(_, r)| r.endpoint.clone())
        .collect();
    if eps.is_empty() {
        return Ok(());
    }
    let (gw4, gw6) = gateway_endpoints(&eps);
    let mut nl = Netlink::open_in(netns)?;
    let index_of = |ifname: &str| netlink::index_in(netns, ifname).ok();
    if let (Some(i), Some(gateway)) = (gw4, gw4.and_then(|i| eps[i].gw4))
        && let Some(index) = index_of(&eps[i].ifname)
    {
        netlink::set_default_route(&mut nl, index, gateway)?;
    }
    if let (Some(i), Some(gateway)) = (gw6, gw6.and_then(|i| eps[i].gw6))
        && let Some(index) = index_of(&eps[i].ifname)
    {
        netlink::set_default_route6(&mut nl, index, gateway)?;
    }
    Ok(())
}

/// Docker 28's gratuitous ARP: an ARP request for the sender's own address,
/// broadcast, with the target's MAC zero and its address the sender's
/// (moby's `l2disco.UnsolARP`).
pub fn arp_announcement(mac: [u8; 6], ip: [u8; 4]) -> [u8; 28] {
    let mut p = [0u8; 28];
    p[0..2].copy_from_slice(&[0x00, 0x01]); // Ethernet
    p[2..4].copy_from_slice(&[0x08, 0x00]); // IPv4
    p[4] = 6; // hardware address length
    p[5] = 4; // protocol address length
    p[6..8].copy_from_slice(&[0x00, 0x01]); // request
    p[8..14].copy_from_slice(&mac);
    p[14..18].copy_from_slice(&ip);
    p[24..28].copy_from_slice(&ip);
    p
}

/// Docker 28's unsolicited Neighbour Advertisement: an NA for the sender's
/// own address with the solicited and router flags clear and override set,
/// carrying its link-layer address, sent to ff02::1 (moby's `l2disco.UnsolNA`).
pub fn na_announcement(mac: [u8; 6], ip: [u8; 16]) -> [u8; 32] {
    let mut p = [0u8; 32];
    p[0] = 136; // Neighbour Advertisement
    p[4] = 0x20; // override, not solicited, not a router
    p[8..24].copy_from_slice(&ip);
    p[24] = 2; // target link-layer address option
    p[25] = 1; // in units of 8 octets
    p[26..32].copy_from_slice(&mac);
    p
}

/// Sends the endpoint's gratuitous ARP and unsolicited NA in the
/// container's namespace.
fn announce(netns: &std::fs::File, index: i32, mac: [u8; 6], ip: Option<[u8; 4]>, ip6: Option<[u8; 16]>) -> io::Result<()> {
    netlink::in_netns(netns, || {
        if let Some(ip) = ip {
            // SAFETY: plain socket setup; the fd is owned immediately.
            let fd = unsafe { sys::check(libc::socket(libc::AF_PACKET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) as _, "ARP socket")? };
            // SAFETY: a fresh descriptor that nothing else owns.
            let sock = unsafe { OwnedFd::from_raw_fd(fd as i32) };
            // SAFETY: sockaddr_ll is plain data; all-zero is valid.
            let mut to: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
            to.sll_family = libc::AF_PACKET as u16;
            to.sll_protocol = (libc::ETH_P_ARP as u16).to_be();
            to.sll_ifindex = index;
            to.sll_hatype = libc::ARPHRD_ETHER;
            to.sll_halen = 6;
            to.sll_addr[..6].copy_from_slice(&[0xff; 6]);
            let pkt = arp_announcement(mac, ip);
            // SAFETY: sending a buffer we own to a valid sockaddr_ll.
            let n = unsafe { libc::sendto(sock.as_raw_fd(), pkt.as_ptr().cast(), pkt.len(), 0, (&to as *const libc::sockaddr_ll).cast(), std::mem::size_of::<libc::sockaddr_ll>() as u32) };
            sys::check(n as _, "unsolicited ARP")?;
        }
        if let Some(ip6) = ip6 {
            // SAFETY: plain socket setup; the fd is owned immediately.
            let fd = unsafe { sys::check(libc::socket(libc::AF_INET6, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::IPPROTO_ICMPV6) as _, "NA socket")? };
            // SAFETY: a fresh descriptor that nothing else owns.
            let sock = unsafe { OwnedFd::from_raw_fd(fd as i32) };
            let set = |opt, val: &libc::c_int| {
                // SAFETY: setsockopt with a c_int of the stated length.
                unsafe { libc::setsockopt(sock.as_raw_fd(), libc::IPPROTO_IPV6, opt, std::ptr::from_ref(val).cast(), std::mem::size_of::<libc::c_int>() as u32) }
            };
            let ifindex = index;
            let hops: libc::c_int = 255; // RFC 4861: ND is one hop
            if set(libc::IPV6_MULTICAST_IF, &ifindex) != 0 || set(libc::IPV6_MULTICAST_HOPS, &hops) != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: sockaddr_in6 is plain data; all-zero is valid.
            let mut src: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            src.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            src.sin6_addr.s6_addr = ip6;
            // SAFETY: binding to an address the interface has.
            sys::check(unsafe { libc::bind(sock.as_raw_fd(), (&src as *const libc::sockaddr_in6).cast(), std::mem::size_of::<libc::sockaddr_in6>() as u32) as _ }, "NA bind")?;
            // SAFETY: sockaddr_in6 is plain data; all-zero is valid.
            let mut to: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            to.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            to.sin6_addr.s6_addr[0] = 0xff;
            to.sin6_addr.s6_addr[1] = 0x02;
            to.sin6_addr.s6_addr[15] = 0x01; // ff02::1, all nodes
            to.sin6_scope_id = index as u32;
            let pkt = na_announcement(mac, ip6);
            // SAFETY: sending a buffer we own to a valid sockaddr_in6.
            let n = unsafe { libc::sendto(sock.as_raw_fd(), pkt.as_ptr().cast(), pkt.len(), 0, (&to as *const libc::sockaddr_in6).cast(), std::mem::size_of::<libc::sockaddr_in6>() as u32) };
            sys::check(n as _, "unsolicited NA")?;
        }
        Ok(())
    })
}

/// Gives a freshly cloned container its network: a veth pair whose peer
/// appears inside the container's namespace as eth0 with `ip`, the default
/// route the container's priorities choose, and loopback up.
pub fn attach_container(
    bridges: &mut Bridges,
    bridge: &str,
    host_ifname: &str,
    pid: libc::pid_t,
    ip: [u8; 4],
    prefix: u8,
    gateway: [u8; 4],
    mac: Option<[u8; 6]>,
    v6: Option<Ip6>,
    plug: Plug,
    opts: ctrs_proto::StrList<'_>,
    iface: &Iface<'_>,
) -> io::Result<()> {
    attach(bridges, bridge, host_ifname, pid, ip, prefix, gateway, mac, v6, plug, opts, iface)
}

/// The network `addr`/`prefix` is in.
fn subnet_of(addr: [u8; 4], prefix: u8) -> [u8; 4] {
    let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - u32::from(prefix.min(32))) };
    (u32::from_be_bytes(addr) & mask).to_be_bytes()
}

/// Plugs the container into `bridge` as `eth{n}`. The default route goes to
/// the endpoint the container's priorities pick, not to `eth0`: every
/// endpoint is noted and the choice is made again, so a `network connect`
/// or `disconnect` on a running container moves it, as Docker 28 does. An
/// `internal` network's endpoint has no gateway, so traffic beyond it fails
/// at once (unreachable), as with Docker. On a network without IPv6 the
/// interface has IPv6 off (no link-local address), as Docker does. On an
/// IPv6-only network `ip` is only the name the container is kept by: neither
/// the interface nor the bridge gets it.
pub fn attach(bridges: &mut Bridges, bridge: &str, host_ifname: &str, pid: libc::pid_t, ip: [u8; 4], prefix: u8, gateway: [u8; 4], mac: Option<[u8; 6]>, v6: Option<Ip6>, plug: Plug, opts: ctrs_proto::StrList<'_>, iface: &Iface<'_>) -> io::Result<()> {
    let unmasked = (plug.no_masquerade && !plug.no_ipv4).then(|| (subnet_of(ip, prefix), prefix));
    let bridge_index = bridges.ensure(bridge, (plug.bridge_has_ipv4() && gateway != [0; 4]).then_some(gateway), prefix, v6, unmasked, plug.internal)?;
    let netns = std::fs::File::open(format!("/proc/{pid}/ns/net"))?;
    plug_in(bridge_index, &netns, pid, host_ifname, ip, prefix, gateway, mac, v6, plug, opts, iface).map_err(|e| io::Error::new(e.kind(), format!("failed to add interface {host_ifname} to sandbox: {}", super::hostopts::errno_text(&e))))
}

fn plug_in(bridge_index: i32, netns: &std::fs::File, pid: libc::pid_t, host_ifname: &str, ip: [u8; 4], prefix: u8, gateway: [u8; 4], mac: Option<[u8; 6]>, v6: Option<Ip6>, plug: Plug, opts: ctrs_proto::StrList<'_>, iface: &Iface<'_>) -> io::Result<()> {
    let Plug { internal, no_ipv4, mtu, isolated, .. } = plug;
    let mac = mac.unwrap_or_else(|| mac_for(ip));
    let mut host = Netlink::open(libc::NETLINK_ROUTE)?;
    // A stopped container's veth may still hold this address and MAC.
    delete_retired(&mut host);
    let ifname = iface.name.as_str();
    let port = if isolated { netlink::Port::Isolated } else { netlink::Port::Open };
    netlink::create_veth(&mut host, host_ifname, bridge_index, netns, mtu.unwrap_or(CONTAINER_MTU), ifname, Some(mac), port).map_err(|e| match e.raw_os_error() {
        // The kernel judges the container side's name as it makes the pair,
        // where libnetwork renames it after: say it as the rename.
        Some(libc::EEXIST | libc::ERANGE | libc::EINVAL) => io::Error::new(e.kind(), format!("error renaming interface \"{host_ifname}\" to \"{ifname}\": {}", super::hostopts::errno_text(&e))),
        _ => e,
    })?;
    // By name: a new namespace may have tunl0, gre0 … before it.
    let index = netlink::index_in(netns, ifname)?;
    if v6.is_none() {
        // Before it is up, so it never gets a link-local address. A kernel
        // without IPv6 has no such file, and nothing to turn off.
        let _ = netlink::in_netns(netns, || sys::write_file(&format!("/proc/sys/net/ipv6/conf/{ifname}/disable_ipv6"), "1"));
    }
    netlink::in_netns(netns, || write_iface_sysctls(ifname, &iface.sysctls))?;
    let mut inner = Netlink::open_in(netns)?;
    netlink::set_up(&mut inner, 1)?; // lo
    if !no_ipv4 {
        netlink::add_address(&mut inner, index, ip, prefix)?;
    }
    if let Some(v) = v6 {
        netlink::add_address6(&mut inner, index, v.ip, v.prefix)?;
    }
    netlink::set_up(&mut inner, index)?;
    drop(inner);
    let endpoints = GatewayEndpoint {
        ifname: ifname.to_owned(),
        network: opt(opts, NETWORK).unwrap_or_default().to_owned(),
        priority: opt(opts, GW_PRIORITY).and_then(|p| p.parse().ok()).unwrap_or(0),
        internal,
        gw4: (!internal && !no_ipv4 && gateway != [0; 4]).then_some(gateway),
        gw6: v6.filter(|v| !internal && v.has_gateway()).map(|v| v.gateway),
    };
    register_endpoint(netns, pid, host_ifname, endpoints, index, mac, (!no_ipv4).then_some(ip), v6.map(|v| v.ip))?;
    Ok(())
}

/// The first value of the `key=value` option `key`, if any.
fn opt<'a>(opts: ctrs_proto::StrList<'a>, key: &'a str) -> Option<&'a str> {
    ctrs_proto::net_opts::values(opts, key).next()
}

/// Host-side veths of stopped containers, deleted by the next `attach`.
static RETIRED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Notes a stopped container's host-side veths for the next `attach` to
/// delete. Deleting one waits out RCU, 15-40 ms that every request after
/// the exit would queue behind on the agent's loop; and the agent stays
/// single-threaded, as clone3 without CLONE_VM needs. Left to the kernel
/// they went only as the namespace did, a second or more later: by then the
/// next container had the same address and MAC, the bridge sent its replies
/// to the old namespace, and that answered with resets (a download that
/// broke mid-TLS or stalled).
pub fn retire(veths: &[String]) {
    RETIRED.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(veths);
}

/// Deletes the veths `retire` noted. Gone already (the kernel took them
/// with their namespace) is fine.
fn delete_retired(nl: &mut Netlink) {
    for v in std::mem::take(&mut *RETIRED.lock().unwrap_or_else(|e| e.into_inner())) {
        let _ = netlink::delete_link(nl, &v);
    }
}

/// Plugs the container whose first process is `pid` into the extra network
/// a `NetAttach` describes, as `eth<n>` of its `ifname` numbers it: the
/// veth, its addresses and sysctls. Returns the veth's host side.
pub fn attach_extra(bridges: &mut Bridges, id: &str, pid: libc::pid_t, ifname: &str, n: &ctrs_proto::NetSpec<'_>) -> io::Result<String> {
    let num: u32 = ifname.strip_prefix("eth").and_then(|v| v.parse().ok()).unwrap_or(1);
    let host_if = ctrs_proto::extra_veth(id, num);
    // A previous run's veth can outlive its namespace for a moment;
    // the name is this container's own, so it can go.
    let _ = detach(&host_if);
    let mac = ctrs_proto::net_opts::values(n.opts, ctrs_proto::net_opts::MAC).next().and_then(parse_mac);
    let iface = Iface::from_opts(n.opts, num);
    attach(bridges, n.bridge, &host_if, pid, n.ip, n.prefix, n.gateway, mac, Ip6::from_opts(n.opts), Plug::from_opts(n.opts), n.opts, &iface)?;
    Ok(host_if)
}

/// The embedded DNS of an extra network `attach_extra` plugged the
/// container into: served at its gateway and in the container, then the
/// container's names registered there.
pub fn extra_dns(dns: &mut super::dns::Dns, pid: libc::pid_t, n: &ctrs_proto::NetSpec<'_>) -> io::Result<()> {
    let plug = Plug::from_opts(n.opts);
    let external = plug.leads_out(n.gateway, Ip6::from_opts(n.opts));
    if let Some(name) = network_name(n.opts) {
        dns.network(n.bridge, name);
    }
    if plug.bridge_has_ipv4() && n.gateway != [0; 4] {
        dns.serve(n.bridge, n.gateway, external)?;
    }
    let ns = std::fs::File::open(format!("/proc/{pid}/ns/net"))?;
    dns.serve_in(&ns, pid, n.ip, n.bridge, external)?;
    if !plug.no_ipv4 {
        dns.register(n.bridge, n.dns_names.iter(), n.ip);
    }
    if let Some(v) = Ip6::from_opts(n.opts) {
        dns.register6(n.bridge, n.dns_names.iter(), n.ip, v.ip);
    }
    Ok(())
}

/// Unplugs a container's extra network by its host-side veth, and gives the
/// container the default route its remaining endpoints now ask for.
pub fn detach(host_ifname: &str) -> io::Result<()> {
    let mut host = Netlink::open(libc::NETLINK_ROUTE)?;
    let dropped = forget_endpoint(host_ifname);
    let r = netlink::delete_link(&mut host, host_ifname);
    if let Some(Registered { pid, .. }) = dropped
        && GATEWAYS.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|(_, g)| g.pid == pid)
    {
        match std::fs::File::open(format!("/proc/{pid}/ns/net")).map_err(|e| io::Error::new(e.kind(), format!("network namespace: {e}"))).and_then(|ns| apply_gateways(&ns, pid)) {
            Ok(()) => {}
            // The container is exiting: its namespace, and its routes, go with it.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => eprintln!("ctrs-init: moving the default route off {host_ifname}: {e}"),
        }
    }
    r
}

/// The LISTEN lines of a process's network namespace, IPv4 and IPv6, as the
/// kernel writes them; the host reads the ports out. Read from /proc, so the
/// container needs no tools of its own. Only listeners are kept: a busy
/// server's connections would not fit in a frame.
pub fn listening(pid: libc::pid_t) -> Vec<String> {
    let mut out = Vec::new();
    for file in ["tcp", "tcp6"] {
        let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/net/{file}")) else { continue };
        // The fourth field is the state; 0A is TCP_LISTEN.
        out.extend(text.lines().filter(|l| l.split_whitespace().nth(3) == Some("0A")).take(512).map(str::to_owned));
    }
    out
}

/// Routes `dst/prefix` through `via` in the VM, or removes that route: how
/// the host's relay reaches a Kubernetes node's pods and services.
pub fn route(dst: [u8; 4], prefix: u8, via: [u8; 4], add: bool) -> io::Result<()> {
    let mut host = Netlink::open(libc::NETLINK_ROUTE)?;
    netlink::set_route(&mut host, dst, prefix, via, add)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An endpoint with an IPv4 gateway (and one of IPv6 too, when `v6`).
    fn ep(ifname: &str, network: &str, priority: i64, internal: bool, v4: bool, v6: bool) -> GatewayEndpoint {
        GatewayEndpoint {
            ifname: ifname.to_owned(),
            network: network.to_owned(),
            priority,
            internal,
            gw4: (v4 && !internal).then_some([10, 0, 0, 1]),
            gw6: (v6 && !internal).then_some([0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
        }
    }

    #[test]
    fn the_highest_gateway_priority_wins() {
        let eps = [ep("eth0", "alpha", 0, false, true, false), ep("eth1", "zulu", 10, false, true, true)];
        assert_eq!(gateway_endpoints(&eps), (Some(1), Some(1)), "the higher priority is the default gateway, whatever eth it is");
        let eps = [ep("eth0", "zulu", 10, false, true, true), ep("eth1", "alpha", 0, false, true, false)];
        assert_eq!(gateway_endpoints(&eps), (Some(0), Some(0)));
        let eps = [ep("eth0", "alpha", -1, false, true, false), ep("eth1", "zulu", -5, false, true, false)];
        assert_eq!(gateway_endpoints(&eps), (Some(0), None), "a negative priority is still a priority");
    }

    #[test]
    fn a_priority_tie_goes_to_the_first_network_name() {
        let eps = [ep("eth0", "zulu", 7, false, true, false), ep("eth1", "alpha", 7, false, true, false)];
        assert_eq!(gateway_endpoints(&eps), (Some(1), None));
        // The name decides across families too: the first network with an
        // IPv6 gateway is the IPv6 one, which may not be the IPv4 one.
        let eps = [ep("eth0", "zulu", 0, false, false, true), ep("eth1", "alpha", 0, false, true, false)];
        assert_eq!(gateway_endpoints(&eps), (Some(1), Some(0)));
    }

    #[test]
    fn internal_endpoints_and_those_without_a_gateway_come_last() {
        // A higher-priority internal (or gateway-less) network provides no
        // default route: the highest-ranked endpoint with one does.
        let eps = [ep("eth0", "alpha", 0, false, true, false), ep("eth1", "zulu", 10, true, false, false)];
        assert_eq!(gateway_endpoints(&eps), (Some(0), None));
        // Both families before one, as moby's Endpoint.Less counts them.
        let eps = [ep("eth0", "alpha", 0, false, true, false), ep("eth1", "zulu", 0, false, true, true)];
        assert_eq!(gateway_endpoints(&eps), (Some(1), Some(1)));
    }

    #[test]
    fn the_gateway_is_chosen_again_on_connect_and_disconnect() {
        let mut eps = vec![ep("eth0", "alpha", 0, false, true, false)];
        assert_eq!(gateway_endpoints(&eps), (Some(0), None), "the only endpoint is the gateway");
        // `docker network connect` of a higher-priority network.
        eps.push(ep("eth1", "zulu", 5, false, true, true));
        assert_eq!(gateway_endpoints(&eps), (Some(1), Some(1)), "the connected network's gateway becomes the default");
        // ... and its disconnect puts the default route back.
        eps.pop();
        assert_eq!(gateway_endpoints(&eps), (Some(0), None), "the first network's gateway is the default again");
    }

    #[test]
    fn the_announcements_are_dockers_bytes_for_byte() {
        // moby docker-v29.5.2 daemon/libnetwork/internal/l2disco/unsol_arp_linux.go
        assert_eq!(
            arp_announcement([0x02, 0x42, 0xac, 0x11, 0x00, 0x02], [172, 17, 0, 2]),
            [
                0x00, 0x01, 0x08, 0x00, 0x06, 0x04, 0x00, 0x01, // Ethernet, IPv4, 6, 4, request
                0x02, 0x42, 0xac, 0x11, 0x00, 0x02, // sender MAC
                0xac, 0x11, 0x00, 0x02, // sender IP
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // target MAC
                0xac, 0x11, 0x00, 0x02, // target IP
            ]
        );
        // .../unsol_na_linux.go
        let ip6: [u8; 16] = [0xfd, 0x00, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2];
        assert_eq!(
            na_announcement([0x02, 0x42, 0xac, 0x11, 0x00, 0x02], ip6),
            [
                0x88, 0x00, 0x00, 0x00, // NA, code 0, checksum (the kernel's)
                0x20, 0x00, 0x00, 0x00, // override, not solicited, not a router
                0xfd, 0x00, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, // target
                0x02, 0x01, // target link-layer address, 8 octets
                0x02, 0x42, 0xac, 0x11, 0x00, 0x02,
            ]
        );
    }

    #[test]
    fn ipv6_settings_come_from_the_options() {
        let mut buf = Vec::new();
        ctrs_proto::encode_net_attach(&mut buf, "c1", "eth1", "ctrs2", [10, 5, 0, 2], 24, [10, 5, 0, 1], &["web"], &["ip6=fd00:1::2/64", "gw6=fd00:1::1"]);
        let Ok(ctrs_proto::Msg::NetAttach { net, .. }) = ctrs_proto::decode(&buf) else { panic!() };
        let v = Ip6::from_opts(net.opts).unwrap();
        assert_eq!(ip6_str(v.ip), "fd00:1::2");
        assert_eq!(ip6_str(v.gateway), "fd00:1::1");
        assert_eq!(v.prefix, 64);
        assert_eq!(ip6_str(v.subnet()), "fd00:1::");
        let mut buf = Vec::new();
        ctrs_proto::encode_net_attach::<&str>(&mut buf, "c1", "eth1", "ctrs2", [10, 5, 0, 2], 24, [10, 5, 0, 1], &[], &[]);
        let Ok(ctrs_proto::Msg::NetAttach { net, .. }) = ctrs_proto::decode(&buf) else { panic!() };
        assert_eq!(Ip6::from_opts(net.opts), None);
    }

    /// A fresh network namespace, made on a thread of its own.
    fn scratch_netns() -> std::fs::File {
        std::thread::spawn(|| {
            // SAFETY: unshare with a valid flag; only this short-lived thread changes namespace.
            assert_eq!(unsafe { libc::unshare(libc::CLONE_NEWNET) }, 0, "{}", io::Error::last_os_error());
            std::fs::File::open("/proc/thread-self/ns/net").unwrap()
        })
        .join()
        .unwrap()
    }

    /// A thread of `scope` that stays in `netns` until the returned sender
    /// is dropped, as a container's first process stays in its namespace;
    /// its id stands for that process's.
    fn resident<'scope>(scope: &'scope std::thread::Scope<'scope, '_>, netns: &std::fs::File) -> (libc::pid_t, std::sync::mpsc::Sender<()>) {
        let ns = netns.try_clone().unwrap();
        let (id_tx, id_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        scope.spawn(move || {
            sys::setns(ns.as_raw_fd(), libc::CLONE_NEWNET).unwrap();
            // SAFETY: a plain getter.
            id_tx.send(unsafe { libc::gettid() }).unwrap();
            let _ = stop_rx.recv();
        });
        (id_rx.recv().expect("the resident thread's id"), stop_tx)
    }

    /// The embedded DNS is where resolv.conf says, and leaves port 53 of
    /// every address to a DNS server in the container, as Docker's does. An
    /// engine run in the container doesn't take it away. Needs root.
    #[test]
    fn embedded_dns_leaves_port_53_to_the_container() {
        use std::io::{Read as _, Write as _};
        // SAFETY: a plain getter.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: needs root for network namespaces");
            return;
        }
        let ns = scratch_netns();
        let mut dns = super::super::dns::Dns::default();
        dns.register("ctrs1", ["web"].iter(), [10, 5, 0, 3]);
        netlink::in_netns(&ns, sys::loopback_up).unwrap();
        dns.serve_in(&ns, 42, [10, 5, 0, 2], "ctrs1", true).unwrap();
        netlink::in_netns(&ns, || netlink::install_nat_from(0, HOST_ADDR, HOST_RELAY_PORT, false, &[], [0; 4], &[], &[], &[], &[], None)).expect("an engine in the container");
        let (_udp, _tcp, client, mut conn) = netlink::in_netns(&ns, || {
            let any = ("0.0.0.0", 53);
            let client = std::net::UdpSocket::bind("127.0.0.1:0")?;
            client.connect(("127.0.0.11", 53))?;
            let conn = std::net::TcpStream::connect(("127.0.0.11", 53))?;
            Ok((std::net::UdpSocket::bind(any).expect("UDP 53 is free"), std::net::TcpListener::bind(any).expect("TCP 53 is free"), client, conn))
        })
        .unwrap();
        let query = b"\0\x07\x01\0\0\x01\0\0\0\0\0\0\x03web\0\0\x01\0\x01";
        let mut answers = Vec::new();
        client.send(query).unwrap();
        conn.write_all(&[&[0, query.len() as u8][..], query].concat()).unwrap();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        client.set_nonblocking(true).unwrap();
        conn.set_nonblocking(true).unwrap();
        let mut buf = [0; 512];
        while answers.len() < 2 {
            assert!(std::time::Instant::now() < end, "answered: {answers:?}");
            let fds: Vec<_> = dns.fds().map(|(fd, _)| fd).collect();
            for fd in fds {
                dns.on_ready(fd, &[]);
            }
            for n in [client.recv(&mut buf).ok(), conn.read(&mut buf).ok()].into_iter().flatten() {
                assert!(buf[..n].ends_with(&[10, 5, 0, 3]), "{:?}", &buf[..n]);
                answers.push(n);
            }
        }
    }

    /// Plugs the container whose first process is `pid` into network
    /// `name`, 10.219.`net`.0/24 on a bridge of its own in `host`.
    fn plug(bridges: &mut Bridges, host: &std::fs::File, pid: libc::pid_t, net: u8, name: &str) -> io::Result<()> {
        let opt = format!("{NETWORK}={name}");
        let mut frame = Vec::new();
        ctrs_proto::encode_net_attach::<&str>(&mut frame, "c219", "eth0", &format!("ctrs219n{net}"), [10, 219, net, 2], 24, [10, 219, net, 1], &[], &[&opt]);
        let Ok(ctrs_proto::Msg::NetAttach { net: n, .. }) = ctrs_proto::decode(&frame) else { panic!("a NetAttach frame") };
        netlink::in_netns(host, || attach(bridges, n.bridge, &format!("kv219n{net}"), pid, n.ip, n.prefix, n.gateway, None, None, Plug::from_opts(n.opts), n.opts, &Iface::from_opts(n.opts, 0)))
    }

    /// A network namespace's inode number goes to the next namespace made
    /// once it is gone, while the endpoints of the container that had it can
    /// still be registered: one whose start failed after its network was
    /// set up, or one that exited and is not torn down yet. A container
    /// given that number had its default route chosen among those endpoints
    /// as well, through a gateway its own interface does not reach, and
    /// failed to start with ENETUNREACH. Here both containers' processes
    /// are in one namespace, which is what the reused number made of them.
    /// Needs root (network namespaces, bridges, nf_tables).
    #[test]
    fn a_container_is_routed_by_its_own_endpoints_alone() {
        // SAFETY: a plain getter.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: needs root");
            return;
        }
        let host = scratch_netns();
        let shared = scratch_netns();
        let (deleted, started, route) = std::thread::scope(|scope| {
            let (gone, _stop_gone) = resident(scope, &shared);
            let (fresh, _stop_fresh) = resident(scope, &shared);
            let mut bridges = Bridges::default();
            plug(&mut bridges, &host, gone, 1, "alpha").expect("the first container's network");
            let deleted = netlink::in_netns(&host, || netlink::delete_link(&mut Netlink::open(libc::NETLINK_ROUTE)?, "kv219n1"));
            let started = plug(&mut bridges, &host, fresh, 2, "bravo");
            let route = netlink::in_netns(&shared, netlink::default_v4_route);
            let _ = netlink::in_netns(&host, || {
                let _ = detach("kv219n1");
                detach("kv219n2")
            });
            (deleted, started, route)
        });
        deleted.expect("the first container's interface is gone");
        started.expect("the second container's network");
        assert_eq!(route.map(|(_, gateway)| gateway).ok(), Some([10, 219, 2, 1]), "the default route is the second container's own gateway");
    }

    /// The table and the bridges it is for are the process's.
    static ONE_TABLE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Traffic was masqueraded only on the interface that had the default
    /// route as the engine started: a machine that was offline then, moved
    /// from a wireless network to a cable, or had a VPN beside it, left its
    /// containers without a way out there. Needs root (network namespaces,
    /// bridges, nf_tables).
    #[test]
    fn containers_go_out_by_whichever_interface_there_is() {
        // SAFETY: a plain getter.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: needs root");
            return;
        }
        let _one = ONE_TABLE.lock().unwrap_or_else(|e| e.into_inner());
        let (host, inside) = (scratch_netns(), scratch_netns());
        let open = || Netlink::open(libc::NETLINK_ROUTE);
        let mut bridges = Bridges::default();
        netlink::in_netns(&host, || {
            // Offline yet.
            publish(&[])?;
            sys::write_file("/proc/sys/net/ipv4/ip_forward", "1")?;
            let bridge = bridges.ensure("ctrs236", Some([10, 236, 0, 1]), 24, None, None, false)?;
            netlink::create_veth(&mut open()?, "kv236", bridge, &inside, 1500, "eth0", None, netlink::Port::Open)
        })
        .expect("the container's network");
        netlink::in_netns(&inside, || {
            let (mut nl, eth0) = (open()?, netlink::index_of("eth0")?);
            netlink::add_address(&mut nl, eth0, [10, 236, 0, 2], 24)?;
            netlink::set_up(&mut nl, eth0)?;
            netlink::add_default_route(&mut nl, eth0, [10, 236, 0, 1])
        })
        .expect("the container's interface");
        // A machine on another network, where this one is `x.2` by an
        // interface called `name`, and what it sees a container come from.
        let seen_on = |name: &str, x: u8| {
            let other = scratch_netns();
            netlink::in_netns(&other, || {
                let mut nl = open()?;
                netlink::create_bridge(&mut nl, "far")?;
                let far = netlink::index_of("far")?;
                netlink::add_address(&mut nl, far, [10, 237, x, 1], 24)?;
                netlink::set_up(&mut nl, far)?;
                netlink::create_veth(&mut nl, "far0", far, &host, 1500, name, None, netlink::Port::Open)
            })
            .expect("another network");
            netlink::in_netns(&host, || {
                let (mut nl, index) = (open()?, netlink::index_of(name)?);
                netlink::add_address(&mut nl, index, [10, 237, x, 2], 24)?;
                netlink::set_up(&mut nl, index)
            })
            .expect("an interface on it");
            let server = netlink::in_netns(&other, || std::net::UdpSocket::bind("0.0.0.0:80")).unwrap();
            let client = netlink::in_netns(&inside, || std::net::UdpSocket::bind("0.0.0.0:0")).unwrap();
            for s in [&server, &client] {
                s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            }
            let mut buf = [0; 8];
            client.send_to(b"ping", (std::net::Ipv4Addr::new(10, 237, x, 1), 80)).unwrap();
            let (_, from) = server.recv_from(&mut buf).expect("the container's datagram");
            server.send_to(b"pong", from).unwrap();
            (from.ip().to_string(), client.recv(&mut buf).map_err(|e| e.to_string()))
        };
        for (name, x) in [("wifi0", 1), ("vpn0", 2), ("cable0", 3)] {
            assert_eq!(seen_on(name, x), (format!("10.237.{x}.2"), Ok(4)), "{name}");
        }
        MADE_BRIDGES.lock().unwrap_or_else(|e| e.into_inner()).retain(|m| m.name != "ctrs236");
        NAT.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    /// A container reaching a published port at its own bridge's gateway,
    /// served by another container on that bridge or by itself: the server
    /// sees the gateway, and its answer comes back from the published port.
    /// br_netfilter, when loaded, hands bridged frames to the IPv4 hooks in
    /// each network namespace that leaves `bridge-nf-call-iptables` on, and
    /// the kernel then bridges such a DNATed packet instead of routing it;
    /// both states are set here, in namespaces of the test's own. Needs root
    /// (network namespaces, bridges, nf_tables).
    #[test]
    fn a_published_port_reached_at_the_gateway_answers_from_the_gateway() {
        // SAFETY: a plain getter.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: needs root");
            return;
        }
        let _one = ONE_TABLE.lock().unwrap_or_else(|e| e.into_inner());
        const KNOB: &str = "/proc/sys/net/bridge/bridge-nf-call-iptables";
        let gw = [10, 235, 0, 1];
        let (client_ip, server_ip) = ([10, 235, 0, 2], [10, 235, 0, 3]);
        let dnat = [
            netlink::Dnat { udp: true, host_ip: [0; 4], host_port: 18080, to_ip: server_ip, to_port: 8080 },
            netlink::Dnat { udp: true, host_ip: [0; 4], host_port: 18081, to_ip: client_ip, to_port: 8081 },
        ];
        let gw_at = |port: u16| std::net::SocketAddr::from((gw, port));
        let mut seen = Vec::new();
        for bridge_nf in [false, true] {
            let host = scratch_netns();
            let knob = netlink::in_netns(&host, || match std::path::Path::new(KNOB).exists() {
                true => sys::write_file(KNOB, if bridge_nf { "1" } else { "0" }).map(|()| true),
                false => Ok(false),
            })
            .expect("bridge-nf-call-iptables set in the test's namespace");
            if bridge_nf && !knob {
                eprintln!("skipped with br_netfilter: the module is not loaded, so bridged frames never reach the IPv4 hooks (modprobe br_netfilter to run it)");
                continue;
            }
            let (client_ns, server_ns) = (scratch_netns(), scratch_netns());
            let mut bridges = Bridges::default();
            netlink::in_netns(&host, || {
                sys::write_file("/proc/sys/net/ipv4/ip_forward", "1")?;
                let bridge = bridges.ensure("ctrs235", Some(gw), 24, None, None, false)?;
                let mut nl = Netlink::open(libc::NETLINK_ROUTE)?;
                netlink::create_veth(&mut nl, "kv235c", bridge, &client_ns, 1500, "eth0", None, netlink::Port::Open)?;
                netlink::create_veth(&mut nl, "kv235s", bridge, &server_ns, 1500, "eth0", None, netlink::Port::Open)?;
                let r = install_nat(Nat { uplink: 0, redirect: false, dnat: dnat.to_vec(), gateway: [0; 4] });
                NAT.lock().unwrap_or_else(|e| e.into_inner()).take();
                r
            })
            .expect("the bridge, both containers' ports and the table");
            for (ns, ip) in [(&client_ns, client_ip), (&server_ns, server_ip)] {
                netlink::in_netns(ns, || {
                    let mut nl = Netlink::open(libc::NETLINK_ROUTE)?;
                    let eth0 = netlink::index_of("eth0")?;
                    netlink::add_address(&mut nl, eth0, ip, 24)?;
                    netlink::set_up(&mut nl, eth0)
                })
                .expect("a container's interface");
            }
            let bind = |ns: &std::fs::File, port: u16| {
                let s = netlink::in_netns(ns, || std::net::UdpSocket::bind(("0.0.0.0", port))).expect("a UDP socket");
                s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                s
            };
            let client = bind(&client_ns, 0);
            for (case, listener) in [("another container", bind(&server_ns, 8080)), ("itself", bind(&client_ns, 8081))] {
                let port = if case == "itself" { 18081 } else { 18080 };
                let exchange = || -> io::Result<(std::net::IpAddr, std::net::SocketAddr)> {
                    let mut buf = [0u8; 16];
                    client.send_to(b"ping", gw_at(port))?;
                    let (_, peer) = listener.recv_from(&mut buf)?;
                    listener.send_to(b"pong", peer)?;
                    let (_, answer) = client.recv_from(&mut buf)?;
                    Ok((peer.ip(), answer))
                };
                seen.push((bridge_nf, case, exchange().map_err(|e| e.to_string())));
            }
            MADE_BRIDGES.lock().unwrap_or_else(|e| e.into_inner()).retain(|m| m.name != "ctrs235");
        }
        let want: Vec<_> = seen.iter().map(|&(bridge_nf, case, _)| (bridge_nf, case, Ok((std::net::IpAddr::from(gw), gw_at(if case == "itself" { 18081 } else { 18080 }))))).collect();
        assert_eq!(seen, want, "(bridge-nf-call-iptables, server, the peer the server saw and where the answer came from)");
    }

    /// An `--internal` network only left out the default route, which a
    /// container with NET_ADMIN adds back: it then reached everything the
    /// engine could route to, the other networks' DNS and, in the VM, the
    /// Mac's loopback. Each container here has that route. Needs root
    /// (network namespaces, bridges, nf_tables).
    #[test]
    fn a_route_does_not_lead_out_of_an_internal_network() {
        use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket};
        // SAFETY: a plain getter.
        if unsafe { libc::geteuid() } != 0 {
            assert!(std::env::var_os("CI").is_none(), "CI runs these tests as root");
            eprintln!("skipped: needs root");
            return;
        }
        let _one = ONE_TABLE.lock().unwrap_or_else(|e| e.into_inner());
        let open = || Netlink::open(libc::NETLINK_ROUTE);
        let six = |net: u8, host: u8| [0xfd, 0, 0, net, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, host];
        let (host, far) = (scratch_netns(), scratch_netns());
        // (bridge, its number, `--internal`, IPv6), a container on each.
        let nets = [("ctrs237", 237, true, true), ("ctrs238", 238, false, true), ("ctrs240", 240, true, false), ("ctrs241", 241, false, false)].map(|n| (n, scratch_netns()));
        let closed = &nets[0].1;
        netlink::in_netns(&far, || {
            let mut nl = open()?;
            netlink::create_bridge(&mut nl, "far")?;
            let index = netlink::index_of("far")?;
            netlink::add_address(&mut nl, index, [10, 239, 0, 1], 24)?;
            netlink::add_address6(&mut nl, index, six(239, 1), 64)?;
            netlink::set_up(&mut nl, index)?;
            netlink::create_veth(&mut nl, "far0", index, &host, 1500, "up0", None, netlink::Port::Open)
        })
        .expect("a network beyond the engine");
        let mut bridges = Bridges::default();
        let link_local = |mac: [u8; 6]| [0xfe, 0x80, 0, 0, 0, 0, 0, 0, mac[0] ^ 2, mac[1], mac[2], 0xff, 0xfe, mac[3], mac[4], mac[5]];
        let (uplink, macs) = netlink::in_netns(&host, || {
            sys::loopback_up()?;
            sys::write_file("/proc/sys/net/ipv4/ip_forward", "1")?;
            let (mut nl, up0) = (open()?, netlink::index_of("up0")?);
            netlink::add_address(&mut nl, up0, [10, 239, 0, 2], 24)?;
            netlink::add_address6(&mut nl, up0, six(239, 2), 64)?;
            netlink::set_up(&mut nl, up0)?;
            let mut macs = Vec::new();
            for &((name, net, internal, has6), ref inside) in &nets {
                let v6 = has6.then(|| Ip6 { ip: six(net, 2), prefix: 64, gateway: six(net, 1) });
                let bridge = bridges.ensure(name, Some([10, net, 0, 1]), 24, v6, None, internal)?;
                netlink::create_veth(&mut nl, &format!("kv{net}"), bridge, inside, 1500, "eth0", None, netlink::Port::Open)?;
                macs.push(mac_of(name)?);
            }
            Ok((up0, macs))
        })
        .expect("the engine's networks");
        for (&((_, net, _, has6), ref ns), &mac) in nets.iter().zip(&macs) {
            netlink::in_netns(ns, || {
                let (mut nl, eth0) = (open()?, netlink::index_of("eth0")?);
                netlink::add_address(&mut nl, eth0, [10, net, 0, 2], 24)?;
                netlink::add_address6(&mut nl, eth0, six(net, 2), 64)?;
                netlink::set_up(&mut nl, eth0)?;
                netlink::add_default_route(&mut nl, eth0, [10, net, 0, 1])?;
                // On a network without IPv6, by the bridge's own link-local address.
                netlink::set_default_route6(&mut nl, eth0, if has6 { six(net, 1) } else { link_local(mac) })
            })
            .expect("a container's interface");
        }
        let udp = |ns: &std::fs::File, port: u16| {
            let s = netlink::in_netns(ns, || UdpSocket::bind(SocketAddr::from(([0u16; 8], port)))).expect("a UDP socket");
            s.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
            s
        };
        let (outside, engine) = (udp(&far, 80), udp(&host, 5300));
        let relay = netlink::in_netns(&host, || TcpListener::bind(SocketAddr::from(([0; 4], HOST_RELAY_PORT)))).expect("the relay's port");
        let count = std::cell::Cell::new(0u8);
        // A late datagram of an earlier try is not taken for this one's.
        let gets = |from: &UdpSocket, server: &UdpSocket, to: IpAddr| {
            count.set(count.get() + 1);
            let mut buf = [0; 8];
            // An IPv4 address as the sockets, which are IPv6 ones, have it.
            let to = match to {
                IpAddr::V4(a) => a.to_ipv6_mapped().into(),
                v6 => v6,
            };
            from.send_to(&[count.get()], (to, server.local_addr().unwrap().port())).is_ok() && std::iter::from_fn(|| server.recv_from(&mut buf).ok().map(|_| buf[0])).any(|n| n == count.get())
        };
        let dials = |ns: &std::fs::File, to: [u8; 4], port: u16| netlink::in_netns(ns, || TcpStream::connect_timeout(&(to, port).into(), Duration::from_millis(500))).is_ok();
        // A datagram to `to`, by way of the internal network's gateway, that
        // says it comes from port 80 of the machine outside.
        let forge = |to: ([u8; 4], u16)| {
            netlink::in_netns(closed, || {
                let mut p = vec![0x45, 0, 0, 32, 0, 1, 0, 0, 64, libc::IPPROTO_UDP as u8, 0, 0, 10, 239, 0, 1];
                p.extend(to.0);
                let sum: u32 = p.chunks(2).map(|w| u32::from(u16::from_be_bytes([w[0], w[1]]))).sum();
                let sum = !((sum & 0xffff) + (sum >> 16)) as u16;
                p[10..12].copy_from_slice(&sum.to_be_bytes());
                p.extend([0, 80]);
                p.extend(to.1.to_be_bytes());
                p.extend([0, 12, 0, 0]);
                p.extend(b"ping");
                // SAFETY: plain socket setup; the fd is owned immediately.
                let fd = unsafe { sys::check(libc::socket(libc::AF_PACKET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) as _, "packet socket")? };
                // SAFETY: a fresh descriptor that nothing else owns.
                let sock = unsafe { OwnedFd::from_raw_fd(fd as i32) };
                // SAFETY: sockaddr_ll is plain data; all-zero is valid.
                let mut ll: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
                ll.sll_family = libc::AF_PACKET as u16;
                ll.sll_protocol = (libc::ETH_P_IP as u16).to_be();
                ll.sll_ifindex = netlink::index_of("eth0")?;
                ll.sll_halen = 6;
                ll.sll_addr[..6].copy_from_slice(&macs[0]);
                // SAFETY: sending a buffer we own to a valid sockaddr_ll.
                let n = unsafe { libc::sendto(sock.as_raw_fd(), p.as_ptr().cast(), p.len(), 0, (&ll as *const libc::sockaddr_ll).cast(), std::mem::size_of::<libc::sockaddr_ll>() as u32) };
                sys::check(n as _, "a forged datagram").map(drop)
            })
            .expect("a forged datagram sent");
        };
        let four = |net: u8| IpAddr::from([10, net, 0, 1]);
        let v6 = |net: u8| IpAddr::from(six(net, 1));
        for &((_, net, internal, has6), ref ns) in &nets {
            let client = udp(ns, 0);
            let ready = || gets(&client, &engine, four(net)) && if has6 { gets(&client, &engine, v6(net)) } else { internal || gets(&client, &outside, v6(239)) };
            assert!((0..20).any(|_| ready()), "{net}: the interfaces are up");
        }
        let published = udp(closed, 8080);
        let mut seen = Vec::new();
        for vm in [false, true] {
            let dnat = vec![netlink::Dnat { udp: true, host_ip: [0; 4], host_port: 8080, to_ip: [10, 237, 0, 2], to_port: 8080 }];
            netlink::in_netns(&host, || install_nat(Nat { uplink: if vm { uplink } else { 0 }, redirect: vm, dnat, gateway: [0; 4] })).expect("the table");
            if !vm {
                // By an address that is not the network's gateway.
                let client = udp(&host, 0);
                assert!(gets(&client, &published, IpAddr::from([10, 239, 0, 2])), "a port published from an internal network");
                published.send_to(b"pong", ("::ffff:10.239.0.2", client.local_addr().unwrap().port())).unwrap();
                client.recv_from(&mut [0; 8]).expect("its answer to the engine host");
            }
            for &((_, net, ..), ref ns) in &nets {
                let (client, other) = (udp(ns, 0), if net == 238 { 237 } else { 238 });
                seen.push((
                    (vm, net),
                    [gets(&client, &engine, four(net)), gets(&client, &engine, v6(net))],
                    [gets(&client, &outside, four(239)), gets(&client, &outside, v6(239))],
                    [gets(&client, &engine, four(other)), gets(&client, &engine, v6(other))],
                    dials(ns, HOST_ADDR, 80),
                ));
            }
            // The engine would answer such a datagram to the machine outside.
            forge(([10, 237, 0, 1], 5300));
            assert!(engine.recv_from(&mut [0; 8]).is_err(), "VM {vm}: the gateway took a forged source");
            // The container's own traffic there would pass as the replies.
            let client = udp(closed, if vm { 4001 } else { 4000 });
            forge(([10, 237, 0, 2], client.local_addr().unwrap().port()));
            assert!(gets(&client, &engine, four(237)), "the forged datagram went ahead of this one");
            assert!(!gets(&client, &outside, IpAddr::from([10, 239, 0, 1])), "VM {vm}: a forged connection led out");
        }
        drop(relay);
        MADE_BRIDGES.lock().unwrap_or_else(|e| e.into_inner()).retain(|m| !nets.iter().any(|((name, ..), _)| *name == m.name));
        NAT.lock().unwrap_or_else(|e| e.into_inner()).take();
        netlink::in_netns(&host, || ipv6_forwarding(false)).unwrap();
        let (yes, no, by4) = ([true; 2], [false; 2], [true, false]);
        assert_eq!(
            seen,
            [
                ((false, 237), yes, no, no, false),
                ((false, 238), yes, yes, yes, false),
                ((false, 240), by4, no, no, false),
                ((false, 241), by4, yes, yes, false),
                ((true, 237), yes, no, no, false),
                ((true, 238), yes, yes, yes, true),
                ((true, 240), by4, no, no, false),
                ((true, 241), by4, yes, yes, true),
            ],
            "((VM, network), its own gateway, outside, the other network's gateway, each by IPv4 and IPv6, the Mac's loopback)"
        );
    }
}
