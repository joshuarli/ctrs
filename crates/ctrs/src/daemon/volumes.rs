//! Named volumes: directories on the VM's data disk, recorded in
//! `volumes.json`. Anonymous volumes (an image's VOLUME lines, `-v /path`)
//! are ordinary volumes with generated names that `--rm` and `rm -v` delete.

use std::io;
use std::time::SystemTime;

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use super::engine::Error;

/// Where a volume's data lives inside the VM.
pub fn guest_path(name: &str) -> String {
    format!("/var/lib/ctrs/volumes/{name}/_data")
}

/// The label Docker gives every anonymous volume.
pub const ANONYMOUS_LABEL: &str = "com.docker.volume.anonymous";

/// Docker's rule: `[a-zA-Z0-9][a-zA-Z0-9_.-]*`.
pub fn valid_name(name: &str) -> bool {
    name.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Volume {
    pub name: String,
    pub created_ns: u64,
    #[serde(default)]
    pub labels: serde_json::Value,
    #[serde(default)]
    pub anonymous: bool,
    /// The local driver's options (`--opt`, Compose `driver_opts`):
    /// `type`, `device`, `o`, as the request gave them; None when it gave
    /// none, as for a plain directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<BTreeMap<String, String>>,
    /// Whether it is in `volumes.json`, so that a power cut leaves it.
    #[serde(skip, default = "from_the_file")]
    pub recorded: bool,
}

fn from_the_file() -> bool {
    true
}

#[derive(Debug)]
pub struct Volumes {
    list: Vec<Volume>,
    /// Volumes of containers being made, once for each: in use, though no
    /// container's record names them yet.
    claimed: Vec<String>,
}

impl Volumes {
    pub fn load(root: &std::path::Path) -> io::Result<Volumes> {
        let list = super::read_records(&root.join("volumes.json"))?;
        Ok(Volumes { list, claimed: Vec::new() })
    }

    /// What `volumes.json` is to hold: its caller writes that after each change.
    pub fn json(&self) -> io::Result<Vec<u8>> {
        Ok(serde_json::to_vec(&self.list)?)
    }

    pub fn all(&self) -> &[Volume] {
        &self.list
    }

    pub fn get(&self, name: &str) -> Option<&Volume> {
        self.list.iter().find(|v| v.name == name)
    }

    /// The volume `name`, and whether it was made now, with these labels and
    /// the local driver's options. An existing one keeps its own, as Docker's
    /// local driver does. It is only in the list yet: see [`Volume::recorded`].
    pub fn ensure(&mut self, name: &str, labels: &serde_json::Value, anonymous: bool, options: Option<&BTreeMap<String, String>>) -> Result<(Volume, bool), Error> {
        if !valid_name(name) {
            return Err(Error::BadRequest(format!("invalid volume name {name:?}: only [a-zA-Z0-9][a-zA-Z0-9_.-] are allowed")));
        }
        if let Some(v) = self.get(name) {
            return Ok((v.clone(), false));
        }
        let v = Volume {
            name: name.to_owned(),
            created_ns: SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0),
            labels: labels.clone(),
            anonymous,
            options: options.cloned(),
            recorded: false,
        };
        self.list.push(v.clone());
        Ok((v, true))
    }

    /// The file was written with `v` in the list, or could not be. Whether
    /// there still is that volume: one that isn't on record goes.
    pub fn written(&mut self, v: &Volume, ok: bool) -> bool {
        let Some(at) = self.list.iter().position(|w| w.name == v.name && w.created_ns == v.created_ns) else { return false };
        self.list[at].recorded |= ok;
        let kept = self.list[at].recorded;
        if !kept {
            self.list.remove(at);
        }
        kept
    }

    /// Keeps `name` from being forgotten until it is released as often.
    pub fn claim(&mut self, name: &str) {
        self.claimed.push(name.to_owned());
    }

    pub fn release(&mut self, name: &str) {
        if let Some(at) = self.claimed.iter().position(|n| n == name) {
            self.claimed.swap_remove(at);
        }
    }

    /// Forgets those of `names` that are there and not claimed, and returns
    /// them.
    pub fn forget<'a>(&mut self, names: &[&'a str]) -> Vec<&'a str> {
        let mut gone = Vec::new();
        for &name in names {
            if !self.claimed.iter().any(|n| n == name)
                && let Some(at) = self.list.iter().position(|v| v.name == name)
            {
                self.list.remove(at);
                gone.push(name);
            }
        }
        gone
    }
}

/// Volume data on the guest's disk that has no record: a removal forgets the
/// record first, and its deletion can fail, be skipped or be cut short. Only
/// ever reported, never deleted: it may be the user's.
#[derive(Debug, Default)]
pub struct LeftBehind {
    /// Volumes whose deletion is under way, once for each.
    deleting: Vec<String>,
    /// Volumes deleted while the guest may have been measuring, whose next
    /// answer can still name them.
    deleted: HashSet<String>,
    /// The bytes each takes, None until the guest has measured it.
    found: BTreeMap<String, Option<u64>>,
    /// The guest has said once what is there.
    measured: bool,
}

impl LeftBehind {
    pub fn deleting(&mut self, name: &str) {
        self.deleting.push(name.to_owned());
    }

    /// A deletion ended, with the data gone or what is left of it in the
    /// volume `left`. `measuring`: the guest may be measuring its disk.
    pub fn deleted(&mut self, name: &str, left: Option<&str>, measuring: bool) {
        if let Some(at) = self.deleting.iter().position(|n| n == name) {
            self.deleting.remove(at);
        }
        if let Some(left) = left {
            self.deleted.remove(left);
            self.found.insert(left.to_owned(), None);
            if left == name {
                return;
            }
        }
        self.found.remove(name);
        if measuring {
            self.deleted.insert(name.to_owned());
        }
    }

    /// Takes the volumes from the lines of a `Msg::Usage`, None if the
    /// measurement failed.
    pub fn measured(&mut self, lines: Option<&[String]>, recorded: &Volumes) {
        // The next measurement starts after this one, so these are gone from it.
        let deleted = std::mem::take(&mut self.deleted);
        let Some(lines) = lines else { return };
        self.measured = true;
        self.found = lines
            .iter()
            .filter_map(|l| match l.split(' ').collect::<Vec<_>>()[..] {
                ["v", name, bytes] => Some((name.to_owned(), Some(bytes.parse().ok()?))),
                _ => None,
            })
            .filter(|(name, _)| recorded.get(name).is_none() && !deleted.contains(name))
            .collect();
    }

    /// Each volume left behind with the bytes it takes, and whether that is
    /// all of them: until the guest has measured, only those a failed
    /// removal told of.
    pub fn report(&self, recorded: &Volumes) -> (Vec<(String, Option<u64>)>, bool) {
        // One created again under the name has its data, and one being
        // deleted is not left yet.
        let left = |name: &String| recorded.get(name).is_none() && !self.deleting.contains(name);
        (self.found.iter().filter(|(name, _)| left(name)).map(|(name, bytes)| (name.clone(), *bytes)).collect(), self.measured)
    }
}

/// Checks `DriverOpts` for the local driver as Docker's does: only `type`,
/// `device` and `o`, and none of them alone (`size` needs a quota-capable
/// filesystem, which the data disk is not). None when no options were given.
pub fn local_options(opts: &serde_json::Value) -> Result<Option<BTreeMap<String, String>>, String> {
    let mut out = BTreeMap::new();
    let Some(map) = opts.as_object() else { return Ok(None) };
    for (k, v) in map {
        let v = v.as_str().unwrap_or_default();
        match k.as_str() {
            "type" | "device" | "o" => {}
            "size" => return Err("quota size requested but no quota support".into()),
            _ => return Err(format!("invalid option: {k:?}")),
        }
        if v.contains(['\t', '\n', '\0']) {
            return Err(format!("invalid value for option {k:?}"));
        }
        out.insert(k.clone(), v.to_owned());
    }
    for (opt, needs) in [("device", &["type"][..]), ("type", &["device"]), ("o", &["device", "type"])] {
        if out.contains_key(opt)
            && let Some(missing) = needs.iter().find(|n| !out.contains_key(**n)) {
                return Err(format!("missing required option: {missing:?}"));
            }
    }
    if out.get("type").map(String::as_str) == Some("cifs") {
        let host = out["device"].strip_prefix("//").and_then(|d| d.split('/').next()).unwrap_or("");
        if host.rsplit_once(':').is_some_and(|(_, p)| p.bytes().all(|b| b.is_ascii_digit())) && !host.ends_with(']') {
            return Err("port not allowed in CIFS device URL, include 'port' in 'o='".into());
        }
    }
    Ok(Some(out))
}

/// Mount flags by option word, as Docker's `mount.ParseOptions` reads `o`:
/// (word, clears the flag, flag). Everything else is filesystem data.
const MOUNT_FLAGS: [(&str, bool, u64); 25] = [
    ("defaults", false, 0),
    ("ro", false, 1),
    ("rw", true, 1),
    ("suid", true, 2),
    ("nosuid", false, 2),
    ("dev", true, 4),
    ("nodev", false, 4),
    ("exec", true, 8),
    ("noexec", false, 8),
    ("sync", false, 16),
    ("async", true, 16),
    ("remount", false, 32),
    ("mand", false, 64),
    ("nomand", true, 64),
    ("dirsync", false, 128),
    ("atime", true, 1024),
    ("noatime", false, 1024),
    ("diratime", true, 2048),
    ("nodiratime", false, 2048),
    ("bind", false, 4096),
    ("rbind", false, 4096 | 16384),
    ("relatime", false, 1 << 21),
    ("norelatime", true, 1 << 21),
    ("strictatime", false, 1 << 24),
    ("nostrictatime", true, 1 << 24),
];

/// Propagation words: Docker's mount sets them on the mount afterwards;
/// a volume's own mount point is private here, so they change nothing.
const PROPAGATION: [&str; 8] = ["private", "rprivate", "shared", "rshared", "slave", "rslave", "unbindable", "runbindable"];

/// `o` as mount(2) takes it: flags and the data string.
pub fn mount_options(o: &str) -> (u64, String) {
    let mut flags = 0;
    let mut data = Vec::new();
    for word in o.split(',').filter(|w| !w.is_empty()) {
        if let Some((_, clear, f)) = MOUNT_FLAGS.iter().find(|(w, _, _)| *w == word) {
            if *clear {
                flags &= !f;
            } else {
                flags |= f;
            }
        } else if !PROPAGATION.contains(&word) {
            data.push(word);
        }
    }
    (flags, data.join(","))
}

/// The extra fields a volume mount carries to the guest when the volume
/// has options: `\ttype\tdevice\tflags(hex)\tdata`; empty when it has none.
/// `host_path` maps a bind device to the guest's path for it; `resolve`
/// turns an NFS or CIFS server name into an address (None leaves it, and
/// the guest reports it at start, as Docker does).
pub fn guest_mount_fields(options: Option<&BTreeMap<String, String>>, host_path: impl Fn(&str) -> String, resolve: impl Fn(&str) -> Option<String>) -> String {
    let Some(options) = options else { return String::new() };
    let Some(kind) = options.get("type").filter(|t| !t.is_empty()) else { return String::new() };
    let device = options.get("device").cloned().unwrap_or_default();
    let (flags, mut data) = mount_options(options.get("o").map_or("", String::as_str));
    let device = if flags & 4096 != 0 {
        // A bind of a host directory. TODO(windows): a `C:\...` device from
        // the Windows CLI needs the same drive-letter translation as binds.
        host_path(&device)
    } else if kind == "cifs" {
        cifs_device(&device, &resolve)
    } else {
        device
    };
    if kind.starts_with("nfs") {
        data = data
            .split(',')
            .map(|w| match w.strip_prefix("addr=") {
                Some(a) if a.parse::<std::net::IpAddr>().is_err() => resolve(a).map_or_else(|| w.to_owned(), |ip| format!("addr={ip}")),
                _ => w.to_owned(),
            })
            .collect::<Vec<_>>()
            .join(",");
    }
    format!("\t{kind}\t{device}\t{flags:x}\t{data}")
}

/// `//server/share` with the server as an address: the kernel's cifs
/// client takes an address, not a name, without a userspace resolver.
fn cifs_device(device: &str, resolve: &impl Fn(&str) -> Option<String>) -> String {
    let Some(rest) = device.strip_prefix("//") else { return device.to_owned() };
    let (host, share) = rest.split_once('/').unwrap_or((rest, ""));
    if host.parse::<std::net::IpAddr>().is_ok() {
        return device.to_owned();
    }
    match resolve(host) {
        Some(ip) if share.is_empty() => format!("//{ip}"),
        Some(ip) => format!("//{ip}/{share}"),
        None => device.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_claimed_volume_is_forgotten_only_once_every_claim_is_gone() {
        let root = std::env::temp_dir().join(format!("ctrs-claims-{}", super::super::engine::random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        let mut v = Volumes::load(&root).unwrap();
        v.claim("a");
        v.claim("a");
        v.ensure("a", &json!(null), false, None).unwrap();
        assert_eq!(v.forget(&["a"]), [""; 0]);
        v.release("a");
        assert!(v.forget(&["a"]).is_empty() && v.get("a").is_some());
        v.release("a");
        assert!(v.forget(&["a", "a", "b"]) == ["a"] && v.get("a").is_none());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn local_options_like_docker() {
        let o = local_options(&json!({"type": "none", "o": "bind", "device": "/Users/me/data"})).unwrap().unwrap();
        assert_eq!(o.len(), 3);
        assert_eq!(local_options(&json!({})).unwrap(), Some(BTreeMap::new()));
        assert_eq!(local_options(&serde_json::Value::Null).unwrap(), None);
        assert_eq!(local_options(&json!({"type": "nfs"})).unwrap_err(), "missing required option: \"device\"");
        assert_eq!(local_options(&json!({"device": ":/x"})).unwrap_err(), "missing required option: \"type\"");
        assert_eq!(local_options(&json!({"o": "addr=1.2.3.4", "type": "nfs"})).unwrap_err(), "missing required option: \"device\"");
        assert_eq!(local_options(&json!({"foo": "bar"})).unwrap_err(), "invalid option: \"foo\"");
        assert_eq!(local_options(&json!({"size": "1g"})).unwrap_err(), "quota size requested but no quota support");
        assert!(local_options(&json!({"type": "cifs", "device": "//nas:445/share"})).is_err());
        assert!(local_options(&json!({"type": "cifs", "device": "//nas/share", "o": "port=445"})).is_ok());
    }

    #[test]
    fn o_splits_into_flags_and_data() {
        assert_eq!(mount_options("bind"), (4096, String::new()));
        assert_eq!(mount_options("rbind,ro"), (4096 | 16384 | 1, String::new()));
        assert_eq!(mount_options("size=100m,uid=1000"), (0, "size=100m,uid=1000".into()));
        assert_eq!(mount_options("addr=10.0.0.5,rw,nfsvers=4,noexec"), (8, "addr=10.0.0.5,nfsvers=4".into()));
        assert_eq!(mount_options("ro,rw,rprivate"), (0, String::new()));
    }

    #[test]
    fn guest_fields() {
        let opts = |v: serde_json::Value| local_options(&v).unwrap().unwrap();
        let mac = |p: &str| format!("/mnt/mac{p}");
        let dns = |h: &str| (h == "nas.local").then(|| "10.0.0.9".to_owned());
        assert_eq!(guest_mount_fields(None, mac, dns), "");
        assert_eq!(guest_mount_fields(Some(&BTreeMap::new()), mac, dns), "");
        assert_eq!(guest_mount_fields(Some(&opts(json!({"type": "none", "o": "bind", "device": "/Users/me/d"}))), mac, dns), "\tnone\t/mnt/mac/Users/me/d\t1000\t");
        assert_eq!(
            guest_mount_fields(Some(&opts(json!({"type": "tmpfs", "device": "tmpfs", "o": "size=100m,uid=1000"}))), mac, dns),
            "\ttmpfs\ttmpfs\t0\tsize=100m,uid=1000"
        );
        assert_eq!(
            guest_mount_fields(Some(&opts(json!({"type": "nfs", "device": ":/export", "o": "addr=nas.local,rw,nfsvers=4"}))), mac, dns),
            "\tnfs\t:/export\t0\taddr=10.0.0.9,nfsvers=4"
        );
        // A name that does not resolve is left for the guest to report.
        assert_eq!(guest_mount_fields(Some(&opts(json!({"type": "nfs", "device": ":/e", "o": "addr=gone"}))), mac, dns), "\tnfs\t:/e\t0\taddr=gone");
        assert_eq!(
            guest_mount_fields(Some(&opts(json!({"type": "cifs", "device": "//nas.local/share", "o": "username=u,password=p"}))), mac, dns),
            "\tcifs\t//10.0.0.9/share\t0\tusername=u,password=p"
        );
    }
}
