//! Docker networks and address assignment (IPAM).
//!
//! `bridge` (the default, `ctrs0`, 172.17.0.0/16), `host` and `none` always
//! exist. User-defined bridge networks get their own bridge and a /16 from
//! 172.18.0.0 up, as Docker picks them, and are saved to `networks.json`.
//! `IPAM.Config` (`--subnet`, `--gateway`, `--ip-range`, `--aux-address`)
//! picks them instead, and containers may then ask for fixed addresses.
//!
//! `--ipv6` (Compose `enable_ipv6`) adds an IPv6 subnet beside the IPv4 one:
//! an IPv6 `IPAM.Config` entry, or a /64 from ctrs's own ULA pool (a /48
//! under fd00::/8 per engine), as Docker's default address pools hand out.
//! The default `bridge` stays IPv4-only, as Docker's does.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Network {
    pub id: String,
    pub name: String,
    /// `bridge`, `host` or `null`.
    pub driver: String,
    /// The bridge device in the guest (empty for host and none).
    pub bridge: String,
    pub subnet: [u8; 4],
    pub prefix: u8,
    pub gateway: [u8; 4],
    pub created_ns: u64,
    #[serde(default)]
    pub labels: serde_json::Value,
    #[serde(default)]
    pub internal: bool,
    /// The subnet came from `IPAM.Config`: only then may a container ask
    /// for an address of its own, as with Docker.
    #[serde(default)]
    pub user_subnet: bool,
    /// `--ip-range`: automatic addresses come from here only.
    #[serde(default)]
    pub ip_range: Option<([u8; 4], u8)>,
    /// `--aux-address name=ip`: never handed out.
    #[serde(default)]
    pub aux: BTreeMap<String, [u8; 4]>,
    /// `--opt` and `--ipam-opt`, kept for inspect.
    #[serde(default)]
    pub options: serde_json::Value,
    #[serde(default)]
    pub ipam_options: serde_json::Value,
    #[serde(default)]
    pub attachable: bool,
    /// An IPv6-only network (`--ipv4=false --ipv6`). It still has an IPv4
    /// subnet, inside ctrs only: each container's address there is the
    /// name the guest keeps it by (DNS, MAC), but nothing is given it, the
    /// bridge or the container, and inspect shows none, as with Docker.
    #[serde(default)]
    pub no_ipv4: bool,
    /// The IPv6 side of an `--ipv6` network.
    #[serde(default)]
    pub v6: Option<V6>,
    /// Host parts handed out (runtime only).
    #[serde(skip)]
    used: BTreeSet<u32>,
}

/// An IPv6 network's subnet and addresses, the IPv4 fields' counterparts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct V6 {
    pub subnet: [u8; 16],
    pub prefix: u8,
    pub gateway: [u8; 16],
    /// From `IPAM.Config`, not the pool. (A container may ask for an IPv6
    /// address of its own, `--ip6`, either way, as with Docker 29.)
    #[serde(default)]
    pub user_subnet: bool,
    #[serde(default)]
    pub ip_range: Option<([u8; 16], u8)>,
    #[serde(default)]
    pub aux: BTreeMap<String, [u8; 16]>,
    /// Host parts handed out (runtime only).
    #[serde(skip)]
    used: BTreeSet<u128>,
}

pub fn ip6_str(a: [u8; 16]) -> String {
    std::net::Ipv6Addr::from(a).to_string()
}

pub fn parse_ip6(s: &str) -> Option<[u8; 16]> {
    s.parse::<std::net::Ipv6Addr>().ok().map(|a| a.octets())
}

fn mask6(prefix: u8) -> u128 {
    if prefix == 0 { 0 } else { u128::MAX << (128 - prefix as u32) }
}

pub fn in_subnet6(ip: [u8; 16], subnet: [u8; 16], prefix: u8) -> bool {
    u128::from_be_bytes(ip) & mask6(prefix) == u128::from_be_bytes(subnet)
}

pub fn overlaps6(a: ([u8; 16], u8), b: ([u8; 16], u8)) -> bool {
    in_subnet6(a.0, b.0, b.1) || in_subnet6(b.0, a.0, a.1)
}

impl V6 {
    /// Docker's `"fd00:1::/64"`.
    pub fn subnet_str(&self) -> String {
        format!("{}/{}", ip6_str(self.subnet), self.prefix)
    }

    pub fn ip_range_str(&self) -> Option<String> {
        self.ip_range.map(|(a, p)| format!("{}/{p}", ip6_str(a)))
    }

    fn reserved(&self, ip: [u8; 16]) -> bool {
        ip == self.gateway || self.aux.values().any(|a| *a == ip)
    }

    /// Host part of `ip` in the subnet.
    fn host(&self, ip: [u8; 16]) -> u128 {
        u128::from_be_bytes(ip).wrapping_sub(u128::from_be_bytes(self.subnet))
    }

    /// The highest host part: IPv6 has no broadcast address, so the last one
    /// is a host too, as Docker hands it out.
    fn last(&self) -> u128 {
        !mask6(self.prefix)
    }

    /// The next free address from ::1 up (or the range), past the gateway,
    /// the auxiliary addresses and `avoid`.
    fn allocate_avoiding(&mut self, avoid: &[[u8; 16]]) -> Option<[u8; 16]> {
        let base = u128::from_be_bytes(self.subnet);
        let (first, last) = match self.ip_range {
            Some((r, p)) => {
                let start = u128::from_be_bytes(r) - base;
                (start.max(1), (start + !mask6(p)).min(self.last()))
            }
            None => (1, self.last()),
        };
        // Taken addresses are few: the search ends within as many steps.
        let mut h = first;
        loop {
            if h > last {
                return None;
            }
            let ip = (base + h).to_be_bytes();
            if !self.used.contains(&h) && !self.reserved(ip) && !avoid.contains(&ip) {
                self.used.insert(h);
                return Some(ip);
            }
            h = h.checked_add(1)?;
        }
    }

    fn release(&mut self, ip: [u8; 16]) {
        let h = self.host(ip);
        self.used.remove(&h);
    }
}

impl Network {
    /// Whether a container has an address here, IPv4 or IPv6.
    fn in_use(&self) -> bool {
        !self.used.is_empty() || self.v6.as_ref().is_some_and(|v| !v.used.is_empty())
    }

    /// `com.docker.network.driver.mtu`, unless it is the default.
    pub fn mtu(&self) -> Option<u32> {
        self.options["com.docker.network.driver.mtu"].as_str().and_then(|m| m.parse().ok()).filter(|m| *m != 0)
    }

    /// `com.docker.network.bridge.enable_icc=false`: its containers do not
    /// reach one another.
    pub fn isolated(&self) -> bool {
        self.flag(ENABLE_ICC) == Some(false)
    }

    fn flag(&self, key: &str) -> Option<bool> {
        self.options[key].as_str().and_then(|v| parse_bool("", v).ok())
    }

    /// `com.docker.network.bridge.enable_ip_masquerade=false`: what its
    /// containers send beyond the engine host keeps their own addresses.
    pub fn masquerade(&self) -> bool {
        self.flag(ENABLE_IP_MASQUERADE) != Some(false)
    }

    /// The bridge has no IPv4 address: `com.docker.network.bridge.inhibit_ipv4`,
    /// or no IPv4 gateway at all (`gateway_mode_ipv4=isolated`).
    pub fn bridge_without_ipv4(&self) -> bool {
        self.flag(INHIBIT_IPV4) == Some(true) || self.gateway == [0; 4]
    }

    /// The prefix of its containers' interface names
    /// (`com.docker.network.container_iface_prefix`, else `eth`).
    pub fn iface_prefix(&self) -> &str {
        self.options[CONTAINER_IFACE_PREFIX].as_str().filter(|p| !p.is_empty()).unwrap_or("eth")
    }

    /// The address a port published without one binds
    /// (`com.docker.network.bridge.host_binding_ipv4`), when not every address.
    pub fn host_binding(&self) -> Option<&str> {
        self.options[HOST_BINDING_IPV4].as_str().filter(|v| v.parse::<std::net::IpAddr>().is_ok_and(|a| !a.is_unspecified()))
    }

    pub fn builtin(&self) -> bool {
        matches!(self.name.as_str(), "bridge" | "host" | "none")
    }

    /// Docker's `"172.17.0.0/16"`.
    pub fn subnet_str(&self) -> String {
        format!("{}/{}", ip_str(self.subnet), self.prefix)
    }

    /// Docker's `"172.17.0.0/16"`.
    pub fn ip_range_str(&self) -> Option<String> {
        self.ip_range.map(|(a, p)| format!("{}/{p}", ip_str(a)))
    }

    /// Whether `ip` is in the subnet.
    pub fn contains(&self, ip: [u8; 4]) -> bool {
        in_subnet(ip, self.subnet, self.prefix)
    }

    /// Addresses no container may have: the gateway and the auxiliary ones.
    fn reserved(&self, ip: [u8; 4]) -> bool {
        ip == self.gateway || self.aux.values().any(|a| *a == ip)
    }

    /// The next free address, skipping the network, broadcast, gateway and
    /// auxiliary addresses and `avoid`; only from `--ip-range` when one is set.
    fn allocate_avoiding(&mut self, avoid: &[[u8; 4]]) -> Option<[u8; 4]> {
        let base = u32::from_be_bytes(self.subnet);
        let size = 1u32 << (32 - self.prefix as u32);
        let (first, last) = match self.ip_range {
            Some((r, p)) => {
                let start = u32::from_be_bytes(r) - base;
                (start.max(1), (start + (1u32 << (32 - p as u32)) - 1).min(size - 2))
            }
            None => (1, size - 2),
        };
        let host = (first..=last).find(|h| !self.used.contains(h) && !self.reserved((base + h).to_be_bytes()) && !avoid.contains(&(base + h).to_be_bytes()))?;
        self.used.insert(host);
        Some((base + host).to_be_bytes())
    }

    /// Whether a container may ask for `ip` here (`--ip`, Compose
    /// `ipv4_address`), in Docker's words when not. Whether it is free is
    /// only known when the container starts.
    pub fn check_static(&self, ip: [u8; 4]) -> Result<(), String> {
        if self.bridge.is_empty() {
            return Err(format!("user specified IP address is supported only on bridge networks, not {}", self.name));
        }
        if self.builtin() {
            return Err("user specified IP address is supported on user defined networks only".into());
        }
        if !self.user_subnet {
            return Err("user specified IP address is supported only when connecting to networks with user configured subnets".into());
        }
        let size = 1u32 << (32 - self.prefix as u32);
        let host = u32::from_be_bytes(ip).wrapping_sub(u32::from_be_bytes(self.subnet));
        if !self.contains(ip) || host == 0 || host == size - 1 {
            return Err(format!("no configured subnet or ip-range contain the IP address {}", ip_str(ip)));
        }
        Ok(())
    }

    /// Whether a container may ask for `ip` here (`--ip6`, Compose
    /// `ipv6_address`), in Docker's words when not.
    pub fn check_static6(&self, ip: [u8; 16]) -> Result<(), String> {
        if self.bridge.is_empty() {
            return Err(format!("user specified IP address is supported only on bridge networks, not {}", self.name));
        }
        if self.builtin() {
            return Err("user specified IP address is supported on user defined networks only".into());
        }
        let Some(v6) = &self.v6 else {
            return Err(format!("invalid endpoint settings: an IPv6 address was given, but network {} does not have IPv6 enabled", self.name));
        };
        // Docker 29 takes one on an automatically allocated IPv6 subnet too
        // (moby#51569), unlike IPv4.
        if !in_subnet6(ip, v6.subnet, v6.prefix) || v6.host(ip) == 0 {
            return Err(format!("no configured subnet or ip-range contain the IP address {}", ip6_str(ip)));
        }
        Ok(())
    }

    fn reserve6(&mut self, ip: [u8; 16]) -> Result<(), String> {
        self.check_static6(ip)?;
        let v6 = self.v6.as_mut().expect("checked");
        let h = v6.host(ip);
        if v6.reserved(ip) || !v6.used.insert(h) {
            return Err(format!("Address already in use: {}", ip6_str(ip)));
        }
        Ok(())
    }

    /// Takes `ip` for a container that asked for it.
    fn reserve(&mut self, ip: [u8; 4]) -> Result<(), String> {
        self.check_static(ip)?;
        let host = u32::from_be_bytes(ip) - u32::from_be_bytes(self.subnet);
        if self.reserved(ip) || !self.used.insert(host) {
            return Err(format!("Address already in use: {}", ip_str(ip)));
        }
        Ok(())
    }

    fn release(&mut self, ip: [u8; 4]) {
        let host = u32::from_be_bytes(ip).wrapping_sub(u32::from_be_bytes(self.subnet));
        self.used.remove(&host);
    }
}

#[derive(Debug)]
pub struct Networks {
    list: Vec<Network>,
    /// This engine's ULA /48 (fd + 40 bits), where `--ipv6` networks without
    /// a subnet get theirs: made from the engine's directory, so it stays
    /// the same across restarts and differs between engines.
    ula: [u8; 6],
}

/// The /48 for an engine at `root`: RFC 4193's fd00::/8 and a 40-bit global
/// ID, here from a hash of the path in place of a random one.
fn ula_prefix(root: &std::path::Path) -> [u8; 6] {
    use sha2::Digest;
    let h = sha2::Sha256::digest(root.to_string_lossy().as_bytes());
    [0xfd, h[0], h[1], h[2], h[3], h[4]]
}

/// The /64 an `--ipv6` network without a subnet gets: subnet ID from a hash
/// of the name, so a network made again gets the same one, moved on past
/// any taken one (by ctrs, or routed on a Linux host).
fn free_subnet6(ula: [u8; 6], name: &str, taken: &[([u8; 16], u8)]) -> Option<([u8; 16], u8)> {
    use sha2::Digest;
    let h = sha2::Sha256::digest(name.as_bytes());
    let start = u16::from_be_bytes([h[0], h[1]]);
    let routes = host_routes6();
    (0..=u16::MAX).map(|i| start.wrapping_add(i)).find_map(|id| {
        let mut s = [0u8; 16];
        s[..6].copy_from_slice(&ula);
        s[6..8].copy_from_slice(&id.to_be_bytes());
        let cand = (s, 64u8);
        (!taken.iter().chain(&routes).any(|t| overlaps6(*t, cand))).then_some(cand)
    })
}

pub fn ip_str(a: [u8; 4]) -> String {
    format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3])
}

fn now_ns() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0)
}

fn builtin(name: &str, driver: &str, bridge: &str, subnet: [u8; 4], gateway: [u8; 4]) -> Network {
    Network {
        // Stable ids, so clients that remember them keep working.
        id: format!("{:0<64}", name.bytes().map(|b| format!("{b:02x}")).collect::<String>()),
        name: name.into(),
        driver: driver.into(),
        bridge: bridge.into(),
        subnet,
        prefix: if bridge.is_empty() { 0 } else { 16 },
        gateway,
        created_ns: 0,
        labels: serde_json::json!({}),
        internal: false,
        user_subnet: false,
        ip_range: None,
        aux: BTreeMap::new(),
        options: serde_json::json!({}),
        ipam_options: serde_json::Value::Null,
        attachable: false,
        no_ipv4: false,
        v6: None,
        used: BTreeSet::new(),
    }
}

/// What `POST /networks/create` asks for beyond the name.
#[derive(Debug, Default)]
pub struct Settings {
    pub labels: serde_json::Value,
    pub internal: bool,
    pub attachable: bool,
    pub options: serde_json::Value,
    pub ipam_options: serde_json::Value,
    pub ipam: Option<Ipam>,
    /// `EnableIPv6`.
    pub ipv6: bool,
    /// `EnableIPv4: false`: IPv6 only (with `ipv6`).
    pub no_ipv4: bool,
    /// An IPv6 `IPAM.Config` entry; without one an IPv6 network gets a /64
    /// from the pool.
    pub ipam6: Option<Ipam6>,
}

/// One IPv6 `IPAM.Config` entry, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ipam6 {
    pub subnet: [u8; 16],
    pub prefix: u8,
    pub gateway: Option<[u8; 16]>,
    pub ip_range: Option<([u8; 16], u8)>,
    pub aux: BTreeMap<String, [u8; 16]>,
}

/// One IPv4 `IPAM.Config` entry, checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ipam {
    pub subnet: [u8; 4],
    pub prefix: u8,
    pub gateway: Option<[u8; 4]>,
    pub ip_range: Option<([u8; 4], u8)>,
    pub aux: BTreeMap<String, [u8; 4]>,
}

pub fn in_subnet(ip: [u8; 4], subnet: [u8; 4], prefix: u8) -> bool {
    let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix as u32) };
    u32::from_be_bytes(ip) & mask == u32::from_be_bytes(subnet)
}

/// Whether two subnets share any address.
pub fn overlaps(a: ([u8; 4], u8), b: ([u8; 4], u8)) -> bool {
    in_subnet(a.0, b.0, b.1) || in_subnet(b.0, a.0, a.1)
}

pub fn parse_ip(s: &str) -> Option<[u8; 4]> {
    s.parse::<std::net::Ipv4Addr>().ok().map(|a| a.octets())
}

/// `02:42:ac:11:00:02`.
pub fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let mut mac = [0u8; 6];
    let mut parts = s.split(':');
    for b in &mut mac {
        let p = parts.next().filter(|p| p.len() == 2)?;
        *b = u8::from_str_radix(p, 16).ok()?;
    }
    parts.next().is_none().then_some(mac)
}

/// `10.5.0.0/16`; `what` names it in errors, as Docker does.
fn parse_cidr(s: &str, what: &str) -> Result<([u8; 4], u8), String> {
    let bad = || format!("invalid {what} {s}: invalid CIDR block notation");
    let (ip, bits) = s.split_once('/').ok_or_else(bad)?;
    let ip = parse_ip(ip).ok_or_else(bad)?;
    let bits: u8 = bits.parse().ok().filter(|b| *b <= 32).ok_or_else(bad)?;
    let mask = if bits == 0 { 0 } else { u32::MAX << (32 - bits as u32) };
    let net = (u32::from_be_bytes(ip) & mask).to_be_bytes();
    if net != ip {
        return Err(format!("invalid {what} {s}: it should be {}/{bits}", ip_str(net)));
    }
    Ok((ip, bits))
}

/// `fd00:1::/64`; `what` names it in errors, as Docker does.
fn parse_cidr6(s: &str, what: &str) -> Result<([u8; 16], u8), String> {
    let bad = || format!("invalid {what} {s}: invalid CIDR block notation");
    let (ip, bits) = s.split_once('/').ok_or_else(bad)?;
    let ip = parse_ip6(ip).ok_or_else(bad)?;
    let bits: u8 = bits.parse().ok().filter(|b| *b <= 128).ok_or_else(bad)?;
    let net = (u128::from_be_bytes(ip) & mask6(bits)).to_be_bytes();
    if net != ip {
        return Err(format!("invalid {what} {s}: it should be {}/{bits}", ip6_str(net)));
    }
    Ok((ip, bits))
}

/// One IPv6 `IPAM.Config` entry.
fn parse_ipam6(c: &serde_json::Value, subnet: &str) -> Result<Ipam6, String> {
    let field = |k: &str| c[k].as_str().unwrap_or("").to_owned();
    let (net, prefix) = parse_cidr6(subnet, "subnet")?;
    // A network needs room for the gateway and at least one container.
    if !(1..=126).contains(&prefix) {
        return Err(format!("invalid subnet {subnet}: ctrs supports IPv6 prefixes from /1 to /126"));
    }
    let inside = |ip: [u8; 16]| in_subnet6(ip, net, prefix);
    let ip_range = match field("IPRange") {
        r if r.is_empty() => None,
        r => {
            let (rn, rp) = parse_cidr6(&r, "ip-range")?;
            if rp < prefix || !inside(rn) {
                return Err(format!("invalid ip-range {r}: parent subnet {subnet} does not contain ip-range"));
            }
            Some((rn, rp))
        }
    };
    let address = |s: &str, what: &str| -> Result<[u8; 16], String> {
        let ip = parse_ip6(s).ok_or_else(|| format!("invalid {what} {s}: invalid address"))?;
        if !inside(ip) {
            return Err(format!("invalid {what} {s}: parent subnet {subnet} does not contain ip address {s}"));
        }
        Ok(ip)
    };
    let gateway = match field("Gateway") {
        g if g.is_empty() => None,
        g => Some(address(&g, "gateway")?),
    };
    let mut aux = BTreeMap::new();
    if let Some(map) = c["AuxiliaryAddresses"].as_object() {
        for (name, ip) in map {
            aux.insert(name.clone(), address(ip.as_str().unwrap_or(""), &format!("auxiliary address {name}"))?);
        }
    }
    Ok(Ipam6 { subnet: net, prefix, gateway, ip_range, aux })
}


/// The IPv4 pool of a network create request, with the IPv6 entry too.
/// Tests only: nothing in the engine calls it since the pin.
#[cfg(test)]
fn parse_ipam(v: &serde_json::Value) -> Result<Option<Ipam>, String> {
    parse_ipam_both(v, true).map(|(v4, _)| v4)
}

/// `IPAM` as a create gives it. Without `ipv6`, an IPv6 subnet is left out,
/// as moby's `validateIpamConfig` and an inspect do: a Compose file with one
/// and no `enable_ipv6` makes an IPv4 network.
pub fn parse_ipam_both(v: &serde_json::Value, ipv6: bool) -> Result<(Option<Ipam>, Option<Ipam6>), String> {
    match v["Driver"].as_str().unwrap_or("") {
        "" | "default" => {}
        d => return Err(format!("ctrs supports only the default IPAM driver, not {d}")),
    }
    let configs = v["Config"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let mut out: Option<Ipam> = None;
    let mut out6: Option<Ipam6> = None;
    for c in configs {
        let field = |k: &str| c[k].as_str().unwrap_or("").to_owned();
        let subnet = field("Subnet");
        if subnet.contains(':') {
            if !ipv6 {
                crate::diag::info!("the subnet of a network without IPv6 is left out", subnet = subnet);
                continue;
            }
            if out6.is_some() {
                return Err("ctrs supports one IPv6 subnet per network".into());
            }
            out6 = Some(parse_ipam6(c, &subnet)?);
            continue;
        }
        if subnet.is_empty() {
            if field("Gateway").is_empty() && field("IPRange").is_empty() {
                continue;
            }
            return Err("invalid network config: an IP range or gateway needs a subnet".into());
        }
        if out.is_some() {
            return Err("ctrs supports one IPv4 subnet per network".into());
        }
        let (net, prefix) = parse_cidr(&subnet, "subnet")?;
        if !(8..=30).contains(&prefix) {
            return Err(format!("invalid subnet {subnet}: ctrs supports prefixes from /8 to /30"));
        }
        let inside = |ip: [u8; 4]| in_subnet(ip, net, prefix);
        let ip_range = match field("IPRange") {
            r if r.is_empty() => None,
            r => {
                let (rn, rp) = parse_cidr(&r, "ip-range")?;
                if rp < prefix || !inside(rn) {
                    return Err(format!("invalid ip-range {r}: parent subnet {subnet} does not contain ip-range"));
                }
                Some((rn, rp))
            }
        };
        let address = |s: &str, what: &str| -> Result<[u8; 4], String> {
            let ip = parse_ip(s).ok_or_else(|| format!("invalid {what} {s}: invalid address"))?;
            if !inside(ip) {
                return Err(format!("invalid {what} {s}: parent subnet {subnet} does not contain ip address {s}"));
            }
            Ok(ip)
        };
        let gateway = match field("Gateway") {
            g if g.is_empty() => None,
            g => Some(address(&g, "gateway")?),
        };
        let mut aux = BTreeMap::new();
        if let Some(map) = c["AuxiliaryAddresses"].as_object() {
            for (name, ip) in map {
                aux.insert(name.clone(), address(ip.as_str().unwrap_or(""), &format!("auxiliary address {name}"))?);
            }
        }
        out = Some(Ipam { subnet: net, prefix, gateway, ip_range, aux });
    }
    Ok((out, out6))
}

/// The MTUs Linux takes for a bridge port: IPv4's minimum to the largest.
const MIN_MTU: i64 = 68;
const MAX_MTU: i64 = 65535;

/// `strconv.ParseBool`, in Docker's words when it fails.
fn parse_bool(key: &str, value: &str) -> Result<bool, String> {
    match value {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Ok(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Ok(false),
        _ => Err(format!("failed to parse {key} value: {value} (strconv.ParseBool: parsing {value:?}: invalid syntax)")),
    }
}

const BRIDGE_NAME: &str = "com.docker.network.bridge.name";
const ENABLE_ICC: &str = "com.docker.network.bridge.enable_icc";
const ENABLE_IP_MASQUERADE: &str = "com.docker.network.bridge.enable_ip_masquerade";
const INHIBIT_IPV4: &str = "com.docker.network.bridge.inhibit_ipv4";
const HOST_BINDING_IPV4: &str = "com.docker.network.bridge.host_binding_ipv4";
const GATEWAY_MODE_IPV4: &str = "com.docker.network.bridge.gateway_mode_ipv4";
const GATEWAY_MODE_IPV6: &str = "com.docker.network.bridge.gateway_mode_ipv6";
const CONTAINER_IFACE_PREFIX: &str = "com.docker.network.container_iface_prefix";
const TRUSTED_HOST_INTERFACES: &str = "com.docker.network.bridge.trusted_host_interfaces";
const HOST_IPV4: &str = "com.docker.network.host_ipv4";
const HOST_IPV6: &str = "com.docker.network.host_ipv6";
/// The kernel's limit on an interface name, NUL excluded.
const MAX_IFNAME: usize = 15;
/// Why the options that open containers' addresses to other machines are
/// refused: nothing outside the engine routes to them.
const NOT_ROUTED: &str = "nothing outside the engine can route to its containers' addresses";
/// Why `host_ipv4` and `host_ipv6`, the address a network's outgoing
/// traffic is translated to, are refused.
const ONE_SOURCE: &str = "a network's outgoing traffic leaves from the engine host's own address";

/// Why a network may not name its bridge `name`: an interface the engine
/// host has that is not a bridge ctrs made. Only a Linux host's daemon
/// sees the interfaces; in the VM the guest refuses it at the first start.
#[cfg(target_os = "linux")]
fn foreign_interface(name: &str) -> Option<String> {
    let dir = std::path::Path::new("/sys/class/net").join(name);
    if !dir.exists() || name.starts_with("ctrs") {
        return None;
    }
    if !dir.join("bridge").is_dir() {
        return Some(format!("existing interface {name} is not a bridge"));
    }
    let group = std::fs::read_to_string(dir.join("netdev_group")).ok().and_then(|g| g.trim().parse::<u32>().ok());
    (group != Some(ctrs_proto::BRIDGE_GROUP)).then(|| format!("existing bridge {name} is not one ctrs made"))
}

#[cfg(not(target_os = "linux"))]
fn foreign_interface(_name: &str) -> Option<String> {
    None
}

/// Checks `docker network create -o` options as Docker's bridge driver
/// parses them, and refuses the values ctrs cannot apply. Options Docker
/// does not know are kept: they change nothing on either engine.
fn check_driver_options(options: &serde_json::Value, ipv4: bool, ipv6: bool, internal: bool) -> Result<(), String> {
    let Some(options) = options.as_object() else { return Ok(()) };
    for (key, value) in options {
        let value = value.as_str().ok_or_else(|| format!("invalid network option {key}: the value must be a string"))?;
        let parse_error = |why: &str| format!("failed to parse {key} value: {value} ({why})");
        let refused = |why: &str| format!("ctrs does not support network option {key}={value}: {why}");
        match key.as_str() {
            "com.docker.network.driver.mtu" => {
                let mtu: i64 = value.parse().map_err(|_| parse_error(&format!("strconv.Atoi: parsing {value:?}: invalid syntax")))?;
                if mtu < 0 {
                    return Err(format!("invalid MTU number: {mtu}"));
                }
                if mtu != 0 && !(MIN_MTU..=MAX_MTU).contains(&mtu) {
                    return Err("invalid argument".into());
                }
            }
            ENABLE_ICC | ENABLE_IP_MASQUERADE | INHIBIT_IPV4 => {
                parse_bool(key, value)?;
            }
            "com.docker.network.enable_ipv4" | "com.docker.network.enable_ipv6" => {
                let wanted = if key.ends_with("ipv4") { ipv4 } else { ipv6 };
                if parse_bool(key, value)? != wanted {
                    return Err(format!("ctrs does not support network option {key}={value}"));
                }
            }
            HOST_BINDING_IPV4 => {
                value.parse::<std::net::IpAddr>().map_err(|_| parse_error("nil ip"))?;
            }
            HOST_IPV4 | HOST_IPV6 => {
                value.parse::<std::net::IpAddr>().map_err(|_| parse_error("nil ip"))?;
                return Err(refused(ONE_SOURCE));
            }
            GATEWAY_MODE_IPV4 | GATEWAY_MODE_IPV6 => match value {
                "nat" => {}
                "isolated" if !internal => return Err("gateway mode 'isolated' can only be used for an internal network".into()),
                "isolated" => {}
                "nat-unprotected" | "routed" => return Err(refused(NOT_ROUTED)),
                _ => return Err(parse_error(&format!("unknown gateway mode {value}"))),
            },
            BRIDGE_NAME if value.len() > MAX_IFNAME => return Err("numerical result out of range".into()),
            // The kernel's dev_valid_name.
            BRIDGE_NAME if value == "." || value == ".." || value.contains(['/', ':']) || value.contains(char::is_whitespace) => return Err("invalid argument".into()),
            TRUSTED_HOST_INTERFACES if !value.split(':').all(str::is_empty) => return Err(refused(NOT_ROUTED)),
            _ => {}
        }
    }
    Ok(())
}

impl Networks {
    pub fn load(root: &std::path::Path) -> io::Result<Networks> {
        let saved: Vec<Network> = super::read_records::<Network>(&root.join("networks.json"))?.into_iter().filter(|n| !n.builtin()).collect();
        // 172.17.0.0/16 as Docker uses, unless the host already routes it
        // (ctrs on a Linux host inside another engine's container) or a
        // saved network has it.
        let taken: Vec<([u8; 4], u8)> = saved.iter().map(|n| (n.subnet, n.prefix)).collect();
        let (subnet, prefix) = free_subnet(&taken, true).unwrap_or(([172, 17, 0, 0], 16));
        let mut bridge = builtin("bridge", "bridge", "ctrs0", subnet, [subnet[0], subnet[1], subnet[2], 1]);
        bridge.prefix = prefix;
        // `CTRS_BRIDGE_IPV6=1`, as Docker's daemon.json `"ipv6": true`: the
        // default bridge gets an IPv6 /64 too. Off by default, as Docker's.
        let ula = ula_prefix(root);
        if std::env::var("CTRS_BRIDGE_IPV6").is_ok_and(|v| v == "1" || v == "true") {
            let taken6: Vec<([u8; 16], u8)> = saved.iter().filter_map(|n| n.v6.as_ref()).map(|v| (v.subnet, v.prefix)).collect();
            if let Some((s6, p6)) = free_subnet6(ula, "bridge", &taken6) {
                let gateway = (u128::from_be_bytes(s6) + 1).to_be_bytes();
                bridge.v6 = Some(V6 { subnet: s6, prefix: p6, gateway, user_subnet: false, ip_range: None, aux: BTreeMap::new(), used: BTreeSet::new() });
            }
        }
        let mut list = vec![bridge, builtin("host", "host", "", [0; 4], [0; 4]), builtin("none", "null", "", [0; 4], [0; 4])];
        list.extend(saved);
        Ok(Networks { list, ula })
    }

    /// What `networks.json` is to hold: its caller writes that after each change.
    pub fn json(&self) -> io::Result<Vec<u8>> {
        let user: Vec<&Network> = self.list.iter().filter(|n| !n.builtin()).collect();
        Ok(serde_json::to_vec(&user)?)
    }

    pub fn all(&self) -> &[Network] {
        &self.list
    }

    /// By name, full id or id prefix. `default` is Docker's alias for `bridge`.
    pub fn find(&self, key: &str) -> Option<&Network> {
        let key = if key == "default" || key.is_empty() { "bridge" } else { key };
        self.list
            .iter()
            .find(|n| n.name == key || n.id == key)
            .or_else(|| self.list.iter().find(|n| key.len() >= 6 && n.id.starts_with(key)))
    }

    /// The network a client means by `key`: a name, an ID, or the start of
    /// one network's ID.
    pub fn asked(&self, key: &str) -> Result<&Network, String> {
        let key = if key == "default" || key.is_empty() { "bridge" } else { key };
        if let Some(n) = self.list.iter().find(|n| n.name == key || n.id == key) {
            return Ok(n);
        }
        match self.list.iter().filter(|n| n.id.starts_with(key)).collect::<Vec<_>>()[..] {
            [n] => Ok(n),
            [] => Err(format!("network {key} not found")),
            ref several => Err(format!("network {key} is ambiguous ({} matches found based on ID prefix)", several.len())),
        }
    }

    fn find_mut(&mut self, name: &str) -> Option<&mut Network> {
        self.list.iter_mut().find(|n| n.name == name)
    }

    pub fn create(&mut self, name: &str, s: Settings) -> Result<Network, String> {
        // Any other name will do, as for libnetwork's `NewNetwork`.
        if name.trim().is_empty() {
            return Err("invalid name: name is empty".into());
        }
        // `default` is what a container's mode calls the bridge.
        if matches!(name, "bridge" | "host" | "none" | "default") {
            return Err(format!("operation is not permitted on predefined {name} network "));
        }
        if self.find(name).is_some_and(|n| n.name == name) {
            return Err(format!("network with name {name} already exists"));
        }
        if s.no_ipv4 && !s.ipv6 {
            return Err("invalid network config: IPv4 or IPv6 must be enabled".into());
        }
        if s.no_ipv4 && s.ipam.is_some() {
            return Err("invalid network config: an IPv4 subnet was given, but IPv4 is disabled (--ipv4=false)".into());
        }
        check_driver_options(&s.options, !s.no_ipv4, s.ipv6, s.internal)?;
        let id = super::engine::random_hex(32);
        let wanted_bridge = s.options[BRIDGE_NAME].as_str().filter(|b| !b.is_empty());
        if let Some(b) = wanted_bridge {
            if let Some(other) = self.list.iter().find(|n| n.bridge == b) {
                return Err(format!("cannot create network {id} ({b}): conflicts with network {} ({b}): networks have same bridge name", other.id));
            }
            if let Some(why) = foreign_interface(b) {
                return Err(why);
            }
        }
        let taken: Vec<([u8; 4], u8)> = self.list.iter().filter(|n| !n.bridge.is_empty()).map(|n| (n.subnet, n.prefix)).collect();
        let (subnet, gateway) = match &s.ipam {
            Some(ipam) => {
                if taken.iter().any(|t| overlaps(*t, (ipam.subnet, ipam.prefix))) {
                    return Err("invalid pool request: Pool overlaps with other one on this address space".into());
                }
                // Docker's default gateway: the subnet's first address.
                let first = (u32::from_be_bytes(ipam.subnet) + 1).to_be_bytes();
                ((ipam.subnet, ipam.prefix), ipam.gateway.unwrap_or(first))
            }
            None => {
                let subnet = free_subnet(&taken, false).ok_or("no free subnet left")?;
                let mut gateway = subnet.0;
                gateway[3] = 1;
                (subnet, gateway)
            }
        };
        // libnetwork's GetSkipGwAlloc: no gateway for an isolated network,
        // nor for an internal one whose bridge gets no IPv4 address.
        let no_gateway = s.options[GATEWAY_MODE_IPV4].as_str() == Some("isolated") || (s.internal && s.options[INHIBIT_IPV4].as_str().and_then(|v| parse_bool("", v).ok()) == Some(true));
        let gateway = if no_gateway { [0; 4] } else { gateway };
        let v6 = if s.ipv6 {
            let taken6: Vec<([u8; 16], u8)> = self.list.iter().filter_map(|n| n.v6.as_ref()).map(|v| (v.subnet, v.prefix)).collect();
            let (subnet, prefix, user) = match &s.ipam6 {
                Some(i) => {
                    if taken6.iter().any(|t| overlaps6(*t, (i.subnet, i.prefix))) {
                        return Err("invalid pool request: Pool overlaps with other one on this address space".into());
                    }
                    (i.subnet, i.prefix, true)
                }
                None => {
                    let (s, p) = free_subnet6(self.ula, name, &taken6).ok_or("no free IPv6 subnet left")?;
                    (s, p, false)
                }
            };
            let first = (u128::from_be_bytes(subnet) + 1).to_be_bytes();
            let isolated = s.options[GATEWAY_MODE_IPV6].as_str() == Some("isolated");
            Some(V6 {
                subnet,
                prefix,
                gateway: if isolated { [0; 16] } else { s.ipam6.as_ref().and_then(|i| i.gateway).unwrap_or(first) },
                user_subnet: user,
                ip_range: s.ipam6.as_ref().and_then(|i| i.ip_range),
                aux: s.ipam6.as_ref().map(|i| i.aux.clone()).unwrap_or_default(),
                used: BTreeSet::new(),
            })
        } else {
            None
        };
        let bridge = match wanted_bridge {
            Some(b) => b.to_owned(),
            None => (1..).map(|i| format!("ctrs{i}")).find(|b| !self.list.iter().any(|n| n.bridge == *b)).expect("unbounded"),
        };
        let n = Network {
            id,
            name: name.into(),
            driver: "bridge".into(),
            bridge,
            subnet: subnet.0,
            prefix: subnet.1,
            gateway,
            created_ns: now_ns(),
            labels: s.labels,
            internal: s.internal,
            user_subnet: s.ipam.is_some(),
            ip_range: s.ipam.as_ref().and_then(|i| i.ip_range),
            aux: s.ipam.map(|i| i.aux).unwrap_or_default(),
            options: if s.options.is_object() { s.options } else { serde_json::json!({}) },
            ipam_options: s.ipam_options,
            attachable: s.attachable,
            no_ipv4: s.no_ipv4,
            v6,
            used: BTreeSet::new(),
        };
        self.list.push(n.clone());
        Ok(n)
    }

    /// Removes those of `names` that are still there and unused, and returns
    /// them.
    pub fn remove_unused(&mut self, names: &[String]) -> Vec<Network> {
        names.iter().filter_map(|name| self.list.iter().any(|n| n.name == *name).then(|| self.remove(name).ok())?).collect()
    }

    /// Takes an unused network of the user's off the list.
    pub fn remove(&mut self, key: &str) -> Result<Network, String> {
        let name = self.asked(key)?.name.clone();
        let n = self.find_mut(&name).expect("found");
        if n.builtin() {
            return Err(format!("{name} is a pre-defined network and cannot be removed"));
        }
        if n.in_use() {
            return Err(format!("error while removing network: network {name} has active endpoints"));
        }
        let at = self.list.iter().position(|n| n.name == name).expect("found");
        Ok(self.list.remove(at))
    }

    /// A free address that none of `avoid` (fixed addresses other
    /// containers will ask for) is, so those still get theirs.
    pub fn allocate_avoiding(&mut self, name: &str, avoid: &[[u8; 4]]) -> Option<[u8; 4]> {
        self.find_mut(name).and_then(|n| n.allocate_avoiding(avoid))
    }

    /// Takes a fixed address on a network, or says why it cannot.
    pub fn reserve(&mut self, name: &str, ip: [u8; 4]) -> Result<(), String> {
        self.find_mut(name).ok_or_else(|| format!("network {name} not found"))?.reserve(ip)
    }

    pub fn release(&mut self, name: &str, ip: [u8; 4]) {
        if let Some(n) = self.find_mut(name) {
            n.release(ip);
        }
    }

    /// An IPv6 address on an `--ipv6` network: the fixed one asked for, or
    /// the next free one past `avoid`. None for a network without IPv6.
    pub fn allocate6(&mut self, name: &str, want: Option<[u8; 16]>, avoid: &[[u8; 16]]) -> Result<Option<[u8; 16]>, String> {
        let n = self.find_mut(name).ok_or_else(|| format!("network {name} not found"))?;
        if n.v6.is_none() {
            return match want {
                Some(ip) => n.check_static6(ip).map(|()| None),
                None => Ok(None),
            };
        }
        match want {
            Some(ip) => n.reserve6(ip).map(|()| Some(ip)),
            None => n.v6.as_mut().expect("checked").allocate_avoiding(avoid).map(Some).ok_or_else(|| format!("no free IPv6 address left on network {name}")),
        }
    }

    pub fn release6(&mut self, name: &str, ip: [u8; 16]) {
        if let Some(v6) = self.find_mut(name).and_then(|n| n.v6.as_mut()) {
            v6.release(ip);
        }
    }

    pub fn in_use(&self, name: &str) -> bool {
        self.list.iter().any(|n| n.name == name && n.in_use())
    }
}

/// The first free subnet: 172.17.0.0/16 (only for the default bridge), then
/// 172.18.0.0/16 … 172.31.0.0/16, then 10.89.N.0/24, skipping ones ctrs
/// already uses and ones the host routes.
fn free_subnet(taken: &[([u8; 4], u8)], default_bridge: bool) -> Option<([u8; 4], u8)> {
    let routes = host_routes();
    let first = if default_bridge { 17 } else { 18 };
    (first..=31u8)
        .map(|b| ([172, b, 0, 0], 16u8))
        .chain((0..=255u8).map(|c| ([10, 89, c, 0], 24u8)))
        .find(|(s, p)| {
            let (net, mask) = (u32::from_be_bytes(*s), u32::MAX << (32 - p));
            !taken.iter().any(|t| overlaps(*t, (*s, *p))) && !routes.iter().any(|(rn, rm)| (net & rm) == *rn || (rn & mask) == net)
        })
}

/// The host's own IPv6 routes, outside ctrs's bridges, the default route
/// and link-local and multicast ones. Only a Linux host shares its routing
/// table with ctrs.
#[cfg(target_os = "linux")]
fn host_routes6() -> Vec<([u8; 16], u8)> {
    let text = std::fs::read_to_string("/proc/net/ipv6_route").unwrap_or_default();
    text.lines()
        .filter_map(|l| {
            // dest prefix src srcprefix next-hop metric ref use flags iface, in hex
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() < 10 || f[9].starts_with("ctrs") || f[9] == "lo" {
                return None;
            }
            let dest = u128::from_str_radix(f[0], 16).ok()?.to_be_bytes();
            let prefix = u8::from_str_radix(f[1], 16).ok()?;
            let special = dest[0] == 0xff || (dest[0] == 0xfe && dest[1] & 0xc0 == 0x80);
            (prefix != 0 && !special).then_some((dest, prefix))
        })
        .collect()
}

#[cfg(not(target_os = "linux"))]
fn host_routes6() -> Vec<([u8; 16], u8)> {
    Vec::new()
}

/// The host's own routes as (network, mask), outside ctrs's bridges and the
/// default route. Only a Linux host shares its routing table with ctrs.
#[cfg(target_os = "linux")]
fn host_routes() -> Vec<(u32, u32)> {
    let text = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() < 8 || f[0].starts_with("ctrs") {
                return None;
            }
            // Little-endian hex, as the kernel prints them.
            let dest = u32::from_str_radix(f[1], 16).ok()?.swap_bytes();
            let mask = u32::from_str_radix(f[7], 16).ok()?.swap_bytes();
            (mask != 0).then_some((dest & mask, mask))
        })
        .collect()
}

#[cfg(not(target_os = "linux"))]
fn host_routes() -> Vec<(u32, u32)> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(ipam: Option<Ipam>) -> Network {
        let mut n = builtin("x", "bridge", "ctrs9", [10, 5, 0, 0], [10, 5, 0, 1]);
        n.name = "app".into();
        n.prefix = 24;
        if let Some(i) = ipam {
            n.user_subnet = true;
            n.ip_range = i.ip_range;
            n.aux = i.aux;
            if let Some(g) = i.gateway {
                n.gateway = g;
            }
        }
        n
    }

    #[test]
    fn ipam_config_is_read_and_checked() {
        let v = serde_json::json!({"Driver": "default", "Config": [{"Subnet": "10.5.0.0/24", "Gateway": "10.5.0.254", "IPRange": "10.5.0.128/25", "AuxiliaryAddresses": {"router": "10.5.0.200"}}]});
        let i = parse_ipam(&v).unwrap().unwrap();
        assert_eq!((i.subnet, i.prefix, i.gateway, i.ip_range), ([10, 5, 0, 0], 24, Some([10, 5, 0, 254]), Some(([10, 5, 0, 128], 25))));
        assert_eq!(i.aux.get("router"), Some(&[10, 5, 0, 200]));
        // Compose without an ipam block, and the CLI without --subnet.
        assert_eq!(parse_ipam(&serde_json::json!({"Driver": "default", "Config": []})).unwrap(), None);
        assert_eq!(parse_ipam(&serde_json::Value::Null).unwrap(), None);

        let bad = |cfg: serde_json::Value| parse_ipam(&serde_json::json!({"Config": [cfg]})).unwrap_err();
        assert_eq!(bad(serde_json::json!({"Subnet": "10.5.0.1/24"})), "invalid subnet 10.5.0.1/24: it should be 10.5.0.0/24");
        assert!(bad(serde_json::json!({"Subnet": "nope"})).contains("invalid CIDR block notation"));
        assert!(bad(serde_json::json!({"Subnet": "10.5.0.0/24", "Gateway": "10.6.0.1"})).contains("does not contain"));
        assert!(bad(serde_json::json!({"Subnet": "10.5.0.0/24", "IPRange": "10.5.0.0/16"})).contains("ip-range"));
        assert!(bad(serde_json::json!({"Subnet": "10.5.0.0/24", "AuxiliaryAddresses": {"a": "10.9.0.1"}})).contains("auxiliary address a"));
        assert!(parse_ipam(&serde_json::json!({"Driver": "other"})).is_err());
    }

    #[test]
    fn ipv6_ipam_config_is_read_and_checked() {
        let v = serde_json::json!({"Config": [
            {"Subnet": "10.5.0.0/24"},
            {"Subnet": "fd00:5::/64", "Gateway": "fd00:5::fe", "IPRange": "fd00:5::100/120", "AuxiliaryAddresses": {"r": "fd00:5::200"}},
        ]});
        let (v4, v6) = parse_ipam_both(&v, true).unwrap();
        assert_eq!(v4.unwrap().subnet, [10, 5, 0, 0]);
        let v6 = v6.unwrap();
        assert_eq!((ip6_str(v6.subnet), v6.prefix), ("fd00:5::".to_owned(), 64));
        assert_eq!(v6.gateway.map(ip6_str).as_deref(), Some("fd00:5::fe"));
        assert_eq!(v6.ip_range.map(|(a, p)| (ip6_str(a), p)), Some(("fd00:5::100".to_owned(), 120)));
        assert_eq!(v6.aux.get("r").copied().map(ip6_str).as_deref(), Some("fd00:5::200"));
        // An IPv6 entry alone is fine (the IPv4 subnet comes from the pool).
        let (v4, v6) = parse_ipam_both(&serde_json::json!({"Config": [{"Subnet": "fc00:f853:ccd:e793::/64"}]}), true).unwrap();
        assert!(v4.is_none() && v6.is_some());

        let bad = |cfg: serde_json::Value| parse_ipam_both(&serde_json::json!({"Config": [cfg]}), true).unwrap_err();
        assert_eq!(bad(serde_json::json!({"Subnet": "fd00:5::1/64"})), "invalid subnet fd00:5::1/64: it should be fd00:5::/64");
        assert!(bad(serde_json::json!({"Subnet": "fd00:5::/64", "Gateway": "fd00:6::1"})).contains("does not contain"));
        assert!(bad(serde_json::json!({"Subnet": "fd00:5::/64", "Gateway": "10.0.0.1"})).contains("invalid address"));
        assert!(bad(serde_json::json!({"Subnet": "fd00:5::/127"})).contains("prefixes"));
        assert!(bad(serde_json::json!({"Subnet": "fd00:5::/64", "IPRange": "fd00:5::/48"})).contains("ip-range"));
        let two = serde_json::json!({"Config": [{"Subnet": "fd00:5::/64"}, {"Subnet": "fd00:6::/64"}]});
        assert!(parse_ipam_both(&two, true).unwrap_err().contains("one IPv6 subnet"));
    }

    fn nets() -> (Networks, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ctrs-net-test-{}-{}", std::process::id(), now_ns()));
        std::fs::create_dir_all(&dir).unwrap();
        (Networks::load(&dir).unwrap(), dir)
    }

    /// Docker's bridge options: bad values fail in Docker's words, defaults
    /// and options Docker does not know are kept, and every value whose
    /// effect ctrs does not apply is refused rather than ignored.
    #[test]
    fn bridge_driver_options_are_checked_and_unapplied_ones_refused() {
        let (mut n, dir) = nets();
        let mut create = |opts: serde_json::Value| n.create(&format!("o{}", now_ns()), Settings { options: opts, ..Default::default() }).map(|net| net.options);
        let kept = serde_json::json!({
            "com.docker.network.driver.mtu": "0",
            "com.docker.network.bridge.enable_icc": "true",
            "com.docker.network.bridge.enable_ip_masquerade": "1",
            "com.docker.network.bridge.host_binding_ipv4": "0.0.0.0",
            "com.docker.network.bridge.name": "",
            "com.docker.network.bridge.inhibit_ipv4": "false",
            "com.docker.network.bridge.gateway_mode_ipv4": "nat",
            "com.docker.network.enable_ipv6": "false",
            "foo": "bar",
        });
        assert_eq!(create(kept.clone()).unwrap(), kept);
        let mtu = serde_json::json!({"com.docker.network.driver.mtu": "1400", "com.docker.network.enable_ipv4": "true"});
        assert_eq!(create(mtu.clone()).unwrap(), mtu);
        let icc = serde_json::json!({"com.docker.network.bridge.enable_icc": "False"});
        assert_eq!(create(icc.clone()).unwrap(), icc);
        for (key, value, error) in [
            ("com.docker.network.driver.mtu", "abc", "failed to parse com.docker.network.driver.mtu value: abc (strconv.Atoi: parsing \"abc\": invalid syntax)"),
            ("com.docker.network.driver.mtu", "-1", "invalid MTU number: -1"),
            ("com.docker.network.driver.mtu", "67", "invalid argument"),
            ("com.docker.network.driver.mtu", "65536", "invalid argument"),
            ("com.docker.network.bridge.enable_icc", "maybe", "failed to parse com.docker.network.bridge.enable_icc value: maybe (strconv.ParseBool: parsing \"maybe\": invalid syntax)"),
            ("com.docker.network.bridge.host_binding_ipv4", "nope", "failed to parse com.docker.network.bridge.host_binding_ipv4 value: nope (nil ip)"),
            ("com.docker.network.host_ipv4", "bogus", "failed to parse com.docker.network.host_ipv4 value: bogus (nil ip)"),
            ("com.docker.network.host_ipv6", "", "failed to parse com.docker.network.host_ipv6 value:  (nil ip)"),
            ("com.docker.network.bridge.gateway_mode_ipv4", "bogus", "failed to parse com.docker.network.bridge.gateway_mode_ipv4 value: bogus (unknown gateway mode bogus)"),
        ] {
            assert_eq!(create(serde_json::json!({ key: value })).unwrap_err(), error, "{key}={value}");
        }
        for (key, value, why) in [
            ("com.docker.network.bridge.gateway_mode_ipv4", "routed", super::NOT_ROUTED),
            ("com.docker.network.bridge.gateway_mode_ipv6", "nat-unprotected", super::NOT_ROUTED),
            ("com.docker.network.bridge.trusted_host_interfaces", "eth1:eth2", super::NOT_ROUTED),
            ("com.docker.network.host_ipv4", "10.9.9.9", super::ONE_SOURCE),
            ("com.docker.network.host_ipv6", "fd00::1", super::ONE_SOURCE),
        ] {
            let e = create(serde_json::json!({ key: value })).unwrap_err();
            assert_eq!(e, format!("ctrs does not support network option {key}={value}: {why}"), "{key}={value}");
        }
        assert_eq!(create(serde_json::json!({"com.docker.network.enable_ipv6": "true"})).unwrap_err(), "ctrs does not support network option com.docker.network.enable_ipv6=true");
        assert_eq!(create(serde_json::json!({"com.docker.network.bridge.gateway_mode_ipv4": "isolated"})).unwrap_err(), "gateway mode 'isolated' can only be used for an internal network");
        assert_eq!(create(serde_json::json!({"com.docker.network.bridge.name": "abcdefghijklmnop"})).unwrap_err(), "numerical result out of range");
        assert_eq!(create(serde_json::json!({"com.docker.network.bridge.name": "br/x"})).unwrap_err(), "invalid argument");
        assert!(create(serde_json::json!({"com.docker.network.driver.mtu": 1400})).unwrap_err().contains("string"));
        let applied = serde_json::json!({
            "com.docker.network.bridge.enable_ip_masquerade": "false",
            "com.docker.network.bridge.host_binding_ipv4": "127.0.0.1",
            "com.docker.network.bridge.name": "br-mine",
            "com.docker.network.bridge.inhibit_ipv4": "true",
            "com.docker.network.container_iface_prefix": "net",
            "com.docker.network.bridge.trusted_host_interfaces": "",
        });
        assert_eq!(create(applied.clone()).unwrap(), applied);
        drop(create);
        let e = n.create("same-bridge", Settings { options: serde_json::json!({"com.docker.network.bridge.name": "br-mine"}), ..Default::default() }).unwrap_err();
        assert!(e.ends_with(&format!("conflicts with network {} (br-mine): networks have same bridge name", n.all()[6].id)), "{e}");
        let isolated = n.create("isolated", Settings { internal: true, options: serde_json::json!({"com.docker.network.bridge.gateway_mode_ipv4": "isolated"}), ..Default::default() }).unwrap();
        assert_eq!(isolated.gateway, [0; 4], "an isolated network has no gateway");
        assert!(isolated.bridge_without_ipv4());
        assert_eq!(n.all()[4].mtu(), Some(1400));
        assert_eq!(n.all()[3].mtu(), None, "MTU 0 is the default");
        assert_eq!((n.all()[3].isolated(), n.all()[5].isolated()), (false, true), "ICC off isolates its containers");
        let mine = &n.all()[6];
        assert_eq!((mine.bridge.as_str(), mine.iface_prefix(), mine.host_binding(), mine.masquerade(), mine.bridge_without_ipv4()), ("br-mine", "net", Some("127.0.0.1"), false, true));
        assert_eq!((n.all()[3].iface_prefix(), n.all()[3].host_binding(), n.all()[3].masquerade()), ("eth", None, true), "0.0.0.0 binds every address");
        assert_eq!(n.all().len(), 8, "only the three built-in networks and the five accepted ones exist");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ipv6_only_networks_need_ipv6_and_no_ipv4_subnet() {
        let dir = std::env::temp_dir().join(format!("ctrs-net6only-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut n = Networks::load(&dir).unwrap();
        let only = n.create("only6", Settings { no_ipv4: true, ..v6(None) }).unwrap();
        assert!(only.no_ipv4 && only.v6.is_some());
        assert!(n.create("neither", Settings { no_ipv4: true, ..Default::default() }).unwrap_err().contains("IPv4 or IPv6 must be enabled"));
        let ipam = parse_ipam(&serde_json::json!({"Config": [{"Subnet": "10.77.0.0/24"}]})).unwrap();
        assert!(n.create("both", Settings { no_ipv4: true, ipam, ..v6(None) }).unwrap_err().contains("IPv4 is disabled"));
        let _ = std::fs::remove_dir_all(dir);
    }

    fn v6(ipam6: Option<Ipam6>) -> Settings {
        Settings { labels: serde_json::json!({}), ipv6: true, ipam6, ..Default::default() }
    }

    #[test]
    fn ipv6_networks_get_a_ula_subnet_and_addresses() {
        let (mut n, dir) = nets();
        // The default bridge is IPv4-only, as Docker's.
        assert!(n.find("bridge").unwrap().v6.is_none());
        let a = n.create("a", v6(None)).unwrap();
        let b = n.create("b", v6(None)).unwrap();
        let (va, vb) = (a.v6.clone().unwrap(), b.v6.clone().unwrap());
        assert_eq!((va.subnet[0], va.prefix), (0xfd, 64));
        assert_eq!(va.subnet[..6], vb.subnet[..6], "one /48 per engine");
        assert!(!overlaps6((va.subnet, 64), (vb.subnet, 64)));
        assert_eq!(va.gateway, (u128::from_be_bytes(va.subnet) + 1).to_be_bytes());
        assert!(!va.user_subnet);
        // The same name gets the same subnet again.
        n.remove("a").unwrap();
        assert_eq!(n.create("a", v6(None)).unwrap().v6.unwrap().subnet, va.subnet);
        // Addresses: ::2 up, past the gateway; released ones come back.
        let first = n.allocate6("a", None, &[]).unwrap().unwrap();
        assert_eq!(ip6_str(first), ip6_str((u128::from_be_bytes(va.subnet) + 2).to_be_bytes()));
        assert!(n.remove("a").unwrap_err().contains("active endpoints"));
        n.release6("a", first);
        n.remove("a").unwrap();
        // IPv4-only networks hand out none, and refuse a fixed one.
        n.create("plain", Settings::default()).unwrap();
        assert_eq!(n.allocate6("plain", None, &[]), Ok(None));
        assert!(n.allocate6("plain", parse_ip6("fd00::5"), &[]).unwrap_err().contains("does not have IPv6 enabled"));
        // Persisted.
        std::fs::write(dir.join("networks.json"), n.json().unwrap()).unwrap();
        let again = Networks::load(&dir).unwrap();
        assert_eq!(again.find("b").unwrap().v6.as_ref().unwrap().subnet, vb.subnet);
        assert!(again.find("plain").unwrap().v6.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ipv6_subnets_and_fixed_addresses_follow_dockers_rules() {
        let (mut n, dir) = nets();
        let ipam = |s: &str| parse_ipam_both(&serde_json::json!({"Config": [{"Subnet": s}]}), true).unwrap().1;
        let k = n.create("kind", v6(ipam("fc00:f853:ccd:e793::/64"))).unwrap();
        let kv = k.v6.unwrap();
        assert_eq!(kv.subnet_str(), "fc00:f853:ccd:e793::/64");
        assert_eq!(ip6_str(kv.gateway), "fc00:f853:ccd:e793::1");
        assert!(n.create("again", v6(ipam("fc00:f853:ccd:e793::/80"))).unwrap_err().contains("Pool overlaps"));
        // Without --ipv6 its subnet is left out, whatever it is, as Docker does.
        let both = serde_json::json!({"Config": [{"Subnet": "fd00:9::1/64"}, {"Subnet": "10.9.0.0/24"}]});
        let (only, none) = parse_ipam_both(&both, false).unwrap();
        assert!(only.is_some_and(|i| i.subnet == [10, 9, 0, 0]) && none.is_none());
        // Fixed addresses: in the subnet, free, not the gateway.
        let want = parse_ip6("fc00:f853:ccd:e793::10");
        assert_eq!(n.allocate6("kind", want, &[]), Ok(want));
        assert!(n.allocate6("kind", want, &[]).unwrap_err().starts_with("Address already in use"));
        assert!(n.allocate6("kind", parse_ip6("fc00:f853:ccd:e793::1"), &[]).unwrap_err().starts_with("Address already in use"));
        assert!(n.allocate6("kind", parse_ip6("fd00:1::5"), &[]).unwrap_err().contains("no configured subnet"));
        // Automatic ones pass over addresses other containers asked for.
        let skip = parse_ip6("fc00:f853:ccd:e793::2").unwrap();
        assert_eq!(n.allocate6("kind", None, &[skip]).unwrap().map(ip6_str).as_deref(), Some("fc00:f853:ccd:e793::3"));
        // A pool subnet takes fixed addresses too, as Docker 29 does (moby#51569).
        n.create("pool", v6(None)).unwrap();
        let pv = n.find("pool").unwrap().v6.clone().unwrap();
        let inside = (u128::from_be_bytes(pv.subnet) + 9).to_be_bytes();
        assert_eq!(n.allocate6("pool", Some(inside), &[]), Ok(Some(inside)));
        assert!(n.allocate6("pool", parse_ip6("fd00:dead::9"), &[]).unwrap_err().contains("no configured subnet"));
        // A range: only from there.
        let r = parse_ipam_both(&serde_json::json!({"Config": [{"Subnet": "fd00:7::/64", "IPRange": "fd00:7::40/126"}]}), true).unwrap().1;
        n.create("ranged", v6(r)).unwrap();
        let got: Vec<String> = (0..4).filter_map(|_| n.allocate6("ranged", None, &[]).unwrap()).map(ip6_str).collect();
        assert_eq!(got, ["fd00:7::40", "fd00:7::41", "fd00:7::42", "fd00:7::43"]);
        assert!(n.allocate6("ranged", None, &[]).unwrap_err().contains("no free IPv6 address"));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `docker network rm 3b7` found none: it took six characters, and then
    /// the first network that had them.
    #[test]
    fn the_start_of_an_id_names_a_network_when_it_is_the_only_one() {
        let (mut n, root) = nets();
        for (name, id) in [("one", "abc1"), ("two", "abc2"), ("abc3", "ffff")] {
            n.create(name, Settings::default()).unwrap();
            n.find_mut(name).unwrap().id = format!("{id}{}", "0".repeat(60));
        }
        let name = |n: &Networks, key: &str| n.asked(key).map(|n| n.name.clone());
        assert_eq!(name(&n, "abc2").as_deref(), Ok("two"));
        assert_eq!(name(&n, "abc3").as_deref(), Ok("abc3"));
        assert_eq!(name(&n, "abc"), Err("network abc is ambiguous (2 matches found based on ID prefix)".into()));
        assert!(n.remove("abc").is_err());
        assert_eq!(name(&n, "abc4"), Err("network abc4 not found".into()));
        assert_eq!(n.remove("ff").unwrap().name, "abc3");
        assert!(n.remove_unused(&["abc1".to_owned()]).is_empty(), "a prune goes by names alone");
        assert_eq!(name(&n, "default").as_deref(), Ok("bridge"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn overlapping_subnets_are_found() {
        assert!(overlaps(([172, 18, 0, 0], 16), ([172, 18, 5, 0], 24)));
        assert!(overlaps(([172, 18, 5, 0], 24), ([172, 18, 0, 0], 16)));
        assert!(!overlaps(([172, 18, 0, 0], 16), ([172, 19, 0, 0], 16)));
        // A user's 172.18.0.0/24 keeps the automatic choice off 172.18.0.0/16.
        let free = free_subnet(&[([172, 17, 0, 0], 16), ([172, 18, 0, 0], 24)], false).unwrap();
        assert!(!overlaps(free, ([172, 18, 0, 0], 24)) && !overlaps(free, ([172, 17, 0, 0], 16)));
    }

    #[test]
    fn addresses_come_from_the_range_and_skip_reserved_ones() {
        let mut aux = BTreeMap::new();
        aux.insert("r".to_owned(), [10, 5, 0, 129]);
        let mut n = net(Some(Ipam { subnet: [10, 5, 0, 0], prefix: 24, gateway: Some([10, 5, 0, 128]), ip_range: Some(([10, 5, 0, 128], 30)), aux }));
        // .128 is the gateway, .129 auxiliary: .130 and .131 are left.
        assert_eq!(n.allocate_avoiding(&[]), Some([10, 5, 0, 130]));
        assert_eq!(n.allocate_avoiding(&[]), Some([10, 5, 0, 131]));
        assert_eq!(n.allocate_avoiding(&[]), None);
        n.release([10, 5, 0, 130]);
        assert_eq!(n.allocate_avoiding(&[[10, 5, 0, 130]]), None);
        // Without a range: from .1 up, past the gateway.
        let mut d = net(None);
        assert_eq!(d.allocate_avoiding(&[]), Some([10, 5, 0, 2]));
        d.release([10, 5, 0, 2]);
        let mut g = net(Some(Ipam { subnet: [10, 5, 0, 0], prefix: 24, gateway: Some([10, 5, 0, 254]), ip_range: None, aux: BTreeMap::new() }));
        assert_eq!(g.allocate_avoiding(&[]), Some([10, 5, 0, 1]));
    }

    #[test]
    fn static_addresses_follow_dockers_rules() {
        let mut n = net(Some(Ipam { subnet: [10, 5, 0, 0], prefix: 24, gateway: None, ip_range: Some(([10, 5, 0, 128], 25)), aux: BTreeMap::new() }));
        // Outside the range but inside the subnet is fine, as with Docker.
        assert_eq!(n.reserve([10, 5, 0, 10]), Ok(()));
        assert!(n.reserve([10, 5, 0, 10]).unwrap_err().starts_with("Address already in use"));
        assert!(n.reserve([10, 5, 0, 1]).unwrap_err().starts_with("Address already in use"));
        assert!(n.check_static([10, 6, 0, 10]).unwrap_err().contains("no configured subnet"));
        assert!(n.check_static([10, 5, 0, 255]).is_err());
        n.release([10, 5, 0, 10]);
        assert_eq!(n.reserve([10, 5, 0, 10]), Ok(()));
        assert!(net(None).check_static([10, 5, 0, 10]).unwrap_err().contains("user configured subnets"));
        let mut b = net(None);
        b.name = "bridge".into();
        assert!(b.check_static([10, 5, 0, 10]).unwrap_err().contains("user defined networks only"));
    }
}
