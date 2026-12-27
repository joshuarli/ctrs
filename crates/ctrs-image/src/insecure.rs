//! The registries that a person has said may be used without a trusted
//! certificate, as Docker's daemon reads `insecure-registries`: `host[:port]`
//! for one registry, or a network such as `192.168.1.0/24` for each registry
//! with an address there. Only these are asked over HTTPS with the
//! certificate unchecked, and over plain HTTP where that fails.

use std::io;
use std::net::{IpAddr, ToSocketAddrs};
use std::sync::OnceLock;

use crate::http_client::{in_network, parse_cidr, split_host_port};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InsecureRegistries {
    named: Vec<String>,
    networks: Vec<(IpAddr, u32)>,
}

impl InsecureRegistries {
    /// moby's `loadInsecureRegistries`.
    ///
    /// # Errors
    ///
    /// An entry that is neither a registry's address nor a network: left
    /// out, its registry would be asked in another way than was meant.
    pub fn parse(values: &[String]) -> io::Result<Self> {
        let mut out = InsecureRegistries::default();
        for value in values {
            let refused = |why: &str| io::Error::new(io::ErrorKind::InvalidInput, format!("insecure registry {value:?}: {why}"));
            let scheme = ["http://", "https://"].into_iter().find(|s| value.get(..s.len()).is_some_and(|v| v.eq_ignore_ascii_case(s)));
            let entry = &value[scheme.map_or(0, str::len)..];
            if entry.contains("://") {
                return Err(refused("a scheme is not part of it"));
            }
            if let Some((net, bits)) = parse_cidr(entry) {
                let network = (masked(net, bits), bits);
                if !out.networks.contains(&network) {
                    out.networks.push(network);
                }
                continue;
            }
            if !is_host_port(entry) {
                return Err(refused("it is neither host, host:port nor a network such as 192.168.1.0/24"));
            }
            // Docker Hub is always asked over HTTPS, with its certificate checked.
            if !is_docker_hub(entry) && !out.named.iter().any(|n| n == entry) {
                out.named.push(entry.to_owned());
            }
        }
        Ok(out)
    }

    pub fn is_empty(&self) -> bool {
        self.named.is_empty() && self.networks.is_empty()
    }

    /// The registries named one by one, as given.
    pub fn named(&self) -> &[String] {
        &self.named
    }

    /// The networks, as `docker info` writes them.
    pub fn networks(&self) -> Vec<String> {
        self.networks.iter().map(|(net, bits)| format!("{net}/{bits}")).collect()
    }

    /// moby's `isSecureIndex`, the other way round. `registry` is
    /// `host[:port]`; a name is looked up only when a network is given, and
    /// one that is not found is in none.
    pub fn has(&self, registry: &str) -> bool {
        if is_docker_hub(registry) {
            return false;
        }
        if self.named.iter().any(|n| n == registry) {
            return true;
        }
        if self.networks.is_empty() {
            return false;
        }
        let host = split_host_port(registry).map_or_else(|| registry.trim_matches(['[', ']']).to_owned(), |(host, _)| host);
        let within = |ip: IpAddr| self.networks.iter().any(|(net, bits)| in_network(ip, *net, *bits));
        match host.parse::<IpAddr>() {
            Ok(ip) => within(ip),
            Err(_) => (host.as_str(), 0).to_socket_addrs().is_ok_and(|mut found| found.any(|a| within(a.ip()))),
        }
    }
}

fn is_docker_hub(registry: &str) -> bool {
    let host = registry.split(':').next().unwrap_or(registry).to_ascii_lowercase();
    host == "docker.io" || host.ends_with(".docker.io")
}

fn masked(net: IpAddr, bits: u32) -> IpAddr {
    match net {
        IpAddr::V4(v4) => IpAddr::V4((u32::from(v4) & u32::MAX.checked_shl(32 - bits).unwrap_or(0)).into()),
        IpAddr::V6(v6) => IpAddr::V6((u128::from(v6) & u128::MAX.checked_shl(128 - bits).unwrap_or(0)).into()),
    }
}

/// moby's `validateHostPort`.
fn is_host_port(entry: &str) -> bool {
    let (host, port) = match split_host_port(entry) {
        Some((host, port)) => (host, Some(port)),
        None => (entry.to_owned(), None),
    };
    let label = |l: &str| !l.is_empty() && !l.starts_with('-') && !l.ends_with('-') && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let address = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(&host);
    port.is_none_or(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok()) && (host.split('.').all(label) || address.parse::<IpAddr>().is_ok())
}

static SET: OnceLock<InsecureRegistries> = OnceLock::new();

/// Called once by the daemon, before its first request.
pub fn set_insecure_registries(registries: InsecureRegistries) {
    let _ = SET.set(registries);
}

/// Whether `registry`, `host[:port]`, is one of those set. A registry on
/// this machine is not asked about: it is always asked over plain HTTP.
pub(crate) fn is_set(registry: &str) -> bool {
    SET.get().is_some_and(|set| !set.is_empty() && !crate::reference::is_local(registry) && set.has(registry))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(values: &[&str]) -> io::Result<InsecureRegistries> {
        InsecureRegistries::parse(&values.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn entries_are_read_as_docker_reads_them() {
        let set = read(&["nas:5000", "http://reg.home", "HTTPS://10.1.2.3:443", "192.168.1.7/24", "192.168.1.0/24", "fd00::1/8", "nas:5000", "[fd01::1]:5000"]).unwrap();
        assert_eq!(set.named(), ["nas:5000", "reg.home", "10.1.2.3:443", "[fd01::1]:5000"]);
        assert_eq!(set.networks(), ["192.168.1.0/24", "fd00::/8"]);
        for wrong in ["", "ftp://nas", "nas:port", "nas:70000", "nas:", "-nas", "nas/images", "a b", "192.168.1.0/33"] {
            assert!(read(&[wrong]).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn only_what_is_given_is_insecure() {
        let set = read(&["nas:5000", "192.168.1.0/24", "docker.io", "0.0.0.0/8"]).unwrap();
        for yes in ["nas:5000", "192.168.1.9:5000", "192.168.1.9"] {
            assert!(set.has(yes), "{yes}");
        }
        for no in ["nas", "nas:5001", "xnas:5000", "192.168.2.9:5000", "no-such-host.invalid:5000", "docker.io", "registry-1.docker.io"] {
            assert!(!set.has(no), "{no}");
        }
        assert!(read(&["0.0.0.0/0", "::/0"]).unwrap().has("8.8.8.8") && !read(&["0.0.0.0/0"]).unwrap().has("registry-1.docker.io"));
        assert!(!InsecureRegistries::default().has("nas:5000"));
    }
}
