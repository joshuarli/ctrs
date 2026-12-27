//! HostConfig settings applied when a container starts, from the `opts`
//! lines of `Run` and `Exec`: resource limits (`--ulimit`), sysctls,
//! devices and device rules, supplementary groups (`--group-add`), the OOM
//! score and per-device block IO limits. The daemon has checked them
//! already; this side refuses anything malformed rather than trusting it.

use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::time::{Duration, Instant};

use ctrs_proto::StrList;

use super::devices::{self, Rule};
use super::sys;

/// Which namespace a sysctl is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ns {
    Net,
    Ipc,
    Uts,
}

#[derive(Debug)]
pub struct Sysctl {
    pub ns: Ns,
    /// Relative to /proc/sys.
    pub path: String,
    pub value: String,
}

#[derive(Debug)]
pub struct Device {
    pub host: String,
    pub container: String,
    pub perms: String,
}

/// A device node to make in the container, worked out before clone.
#[derive(Debug)]
pub struct Node {
    /// Relative to the container root.
    pub target: CString,
    /// File type and permission bits, as on the host's node.
    pub mode: libc::mode_t,
    pub major: u32,
    pub minor: u32,
    pub uid: u32,
    pub gid: u32,
}

/// One `io.max` key for a block device (`--device-read-bps` and the like).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoMaxKey {
    Rbps,
    Wbps,
    Riops,
    Wiops,
}

impl IoMaxKey {
    fn parse(s: &str) -> Option<IoMaxKey> {
        Some(match s {
            "rbps" => IoMaxKey::Rbps,
            "wbps" => IoMaxKey::Wbps,
            "riops" => IoMaxKey::Riops,
            "wiops" => IoMaxKey::Wiops,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            IoMaxKey::Rbps => "rbps",
            IoMaxKey::Wbps => "wbps",
            IoMaxKey::Riops => "riops",
            IoMaxKey::Wiops => "wiops",
        }
    }
}

/// A limit or weight for one block device, named by its path in the guest.
#[derive(Debug)]
pub struct DeviceIo {
    pub path: String,
    pub limit: DeviceIoLimit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceIoLimit {
    Max(IoMaxKey, u64),
    /// `--blkio-weight-device`: BFQ's per-device weight, 10–1000.
    Weight(u16),
}

/// A PID namespace: the container's own, the engine host's, or another
/// running container's (`--pid container:<id>`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum PidMode {
    #[default]
    Private,
    Host,
    Join(String),
}

/// `--ipc`: an own namespace that others may join (`shareable`) or not
/// (`private`), none at all for /dev/shm (`none`), the engine host's, or
/// another container's.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum IpcMode {
    #[default]
    Private,
    Shareable,
    None,
    Host,
    Join(String),
}

#[derive(Debug, Default)]
pub struct HostOpts {
    /// (RLIMIT_* resource, soft, hard); u64::MAX is unlimited.
    pub rlimits: Vec<(u32, u64, u64)>,
    pub sysctls: Vec<Sysctl>,
    pub devices: Vec<Device>,
    pub rules: Vec<Rule>,
    /// `--group-add`: names (looked up in the container's /etc/group) or ids.
    pub groups: Vec<String>,
    /// `--oom-score-adj`, -1000–1000; execs get it too.
    pub oom_score_adj: Option<i32>,
    pub device_io: Vec<DeviceIo>,
    /// `--cgroup-parent`, relative to the root of the cgroup tree.
    pub cgroup_parent: Option<String>,
    pub pid: PidMode,
    pub ipc: IpcMode,
    /// `--uts host`: the engine host's hostname, which the container may not change for it.
    pub uts_host: bool,
    /// `--cgroupns host`: the whole cgroup tree in view.
    pub cgroupns_host: bool,
    /// `--security-opt seccomp=<profile>`, in place of the default filter.
    pub seccomp: Option<super::seccomp::Profile>,
    /// `MaskedPaths` and `ReadonlyPaths`; None keeps Docker's defaults.
    pub system_paths: Option<SystemPaths>,
    /// `--security-opt writable-cgroups=true`.
    pub writable_cgroups: bool,
    /// The terminal's size (rows, columns) before the program starts, as
    /// runc sets a process's `consoleSize`; a terminal without it is 0x0.
    pub console: Option<(u16, u16)>,
}

/// Paths in the container hidden (`masked`) or made read-only, after
/// Docker's `MaskedPaths` and `ReadonlyPaths`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemPaths {
    pub masked: Vec<String>,
    pub readonly: Vec<String>,
}

impl Default for SystemPaths {
    fn default() -> Self {
        let own = |l: &[&str]| l.iter().map(|p| (*p).to_owned()).collect();
        SystemPaths { masked: own(&ctrs_proto::DEFAULT_MASKED_PATHS), readonly: own(&ctrs_proto::DEFAULT_READONLY_PATHS) }
    }
}

/// A container id as the daemon names one: never a path.
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn bad(line: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("bad host option {line:?}"))
}

pub fn parse(list: StrList<'_>) -> io::Result<HostOpts> {
    let mut o = HostOpts::default();
    for line in list.iter() {
        let f: Vec<&str> = line.split('\t').collect();
        match f.as_slice() {
            ["rlimit", res, soft, hard] => {
                let n = |s: &str| s.parse::<u64>().map_err(|_| bad(line));
                let res: u32 = res.parse().map_err(|_| bad(line))?;
                if res > 15 {
                    return Err(bad(line));
                }
                o.rlimits.push((res, n(soft)?, n(hard)?));
            }
            ["sysctl", ns, path, value] => {
                let ns = match *ns {
                    "net" => Ns::Net,
                    "ipc" => Ns::Ipc,
                    "uts" => Ns::Uts,
                    _ => return Err(bad(line)),
                };
                let first = path.split('/').next().unwrap_or("");
                let allowed = match ns {
                    Ns::Net => first == "net",
                    Ns::Ipc => (first == "kernel" && path.split('/').count() == 2) || path.starts_with("fs/mqueue/"),
                    Ns::Uts => *path == "kernel/domainname",
                };
                if !allowed || path.split('/').any(|c| c.is_empty() || c == "." || c == "..") {
                    return Err(bad(line));
                }
                o.sysctls.push(Sysctl { ns, path: (*path).to_owned(), value: (*value).to_owned() });
            }
            ["device", host, container, perms] => {
                for p in [host, container] {
                    if !p.starts_with('/') || p.split('/').any(|c| c == "..") {
                        return Err(bad(line));
                    }
                }
                devices::access_bits(perms).ok_or_else(|| bad(line))?;
                o.devices.push(Device { host: (*host).to_owned(), container: (*container).to_owned(), perms: (*perms).to_owned() });
            }
            ["devrule", kind, major, minor, perms] => o.rules.push(devices::parse_rule(kind, major, minor, perms).ok_or_else(|| bad(line))?),
            ["group", g] if !g.is_empty() => o.groups.push((*g).to_owned()),
            ["oom_score_adj", n] => {
                let n: i32 = n.parse().map_err(|_| bad(line))?;
                if !(-1000..=1000).contains(&n) {
                    return Err(bad(line));
                }
                o.oom_score_adj = Some(n);
            }
            ["iomax", path, key, value] if path.starts_with('/') => {
                let key = IoMaxKey::parse(key).ok_or_else(|| bad(line))?;
                let value = value.parse().map_err(|_| bad(line))?;
                o.device_io.push(DeviceIo { path: (*path).to_owned(), limit: DeviceIoLimit::Max(key, value) });
            }
            ["ioweight", path, weight] if path.starts_with('/') => {
                let weight: u16 = weight.parse().map_err(|_| bad(line))?;
                if !(10..=1000).contains(&weight) {
                    return Err(bad(line));
                }
                o.device_io.push(DeviceIo { path: (*path).to_owned(), limit: DeviceIoLimit::Weight(weight) });
            }
            ["ns", "pid", "host"] => o.pid = PidMode::Host,
            ["ns", "pid", "container", id] if valid_id(id) => o.pid = PidMode::Join((*id).to_owned()),
            ["ns", "ipc", "shareable"] => o.ipc = IpcMode::Shareable,
            ["ns", "ipc", "none"] => o.ipc = IpcMode::None,
            ["ns", "ipc", "host"] => o.ipc = IpcMode::Host,
            ["ns", "ipc", "container", id] if valid_id(id) => o.ipc = IpcMode::Join((*id).to_owned()),
            ["ns", "uts", "host"] => o.uts_host = true,
            ["ns", "cgroup", "host"] => o.cgroupns_host = true,
            ["seccomp", "default", action] if o.seccomp.is_none() => o.seccomp = Some(super::seccomp::Profile::new(action).ok_or_else(|| bad(line))?),
            ["seccomp", "flag", name] => o.seccomp.as_mut().and_then(|p| p.flag(name)).ok_or_else(|| bad(line))?,
            ["seccomp", "rule", rest @ ..] => o.seccomp.as_mut().and_then(|p| p.rule(rest)).ok_or_else(|| bad(line))?,
            ["paths", "set"] => o.system_paths = Some(SystemPaths { masked: Vec::new(), readonly: Vec::new() }),
            ["paths", kind, path] if path.starts_with('/') && !path.split('/').any(|c| c == "..") => {
                let paths = o.system_paths.as_mut().ok_or_else(|| bad(line))?;
                match *kind {
                    "masked" => paths.masked.push((*path).to_owned()),
                    "readonly" => paths.readonly.push((*path).to_owned()),
                    _ => return Err(bad(line)),
                }
            }
            ["cgroups", "writable"] => o.writable_cgroups = true,
            ["console", rows, cols] => {
                let n = |s: &str| s.parse::<u16>().ok().filter(|n| *n > 0).ok_or_else(|| bad(line));
                o.console = Some((n(rows)?, n(cols)?));
            }
            ["cgroup_parent", parent] if !parent.is_empty() && !parent.starts_with('/') && !parent.split('/').any(|c| c.is_empty() || c == "." || c == "..") => {
                o.cgroup_parent = Some((*parent).to_owned());
            }
            _ => return Err(bad(line)),
        }
    }
    Ok(o)
}

/// Docker's error for a device it cannot add.
fn gather_error(path: &str, e: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("error gathering device information while adding custom device {path:?}: {e}"))
}

/// The nodes `--device` asks for and the rules that let the container use
/// them. A directory adds every device below it, as Docker does.
pub fn resolve_devices(opts: &HostOpts) -> io::Result<(Vec<Node>, Vec<Rule>)> {
    let mut nodes = Vec::new();
    let mut rules = opts.rules.clone();
    for d in &opts.devices {
        let access = devices::access_bits(&d.perms).unwrap_or(devices::MKNOD | devices::READ | devices::WRITE);
        let meta = fs::metadata(&d.host).map_err(|e| gather_error(&d.host, errno_text(&e)))?;
        let mut found = Vec::new();
        if meta.is_dir() {
            if !walk(Path::new(&d.host), Path::new(&d.container), Instant::now() + LONGEST_WALK, &mut found) {
                return Err(gather_error(&d.host, "too many files in it to look for devices"));
            }
        } else if meta.file_type().is_char_device() || meta.file_type().is_block_device() {
            found.push((d.container.clone(), meta));
        }
        if found.is_empty() {
            return Err(gather_error(&d.host, "not a device node"));
        }
        for (target, m) in found {
            let (major, minor) = (libc::major(m.rdev()) as u32, libc::minor(m.rdev()) as u32);
            let kind = if m.file_type().is_block_device() { 1 } else { 2 };
            rules.push(Rule { kind, major: Some(major), minor: Some(minor), access });
            let rel = target.trim_start_matches('/');
            nodes.push(Node { target: CString::new(rel).map_err(|_| gather_error(&d.host, "bad path"))?, mode: m.mode(), major, minor, uid: m.uid(), gid: m.gid() });
        }
    }
    Ok((nodes, rules))
}

/// How long a folder may be searched for devices: /dev takes a few
/// milliseconds. The agent looks while every other command waits, and
/// `--device /` held them up for 13 seconds.
const LONGEST_WALK: Duration = Duration::from_secs(1);

/// Device nodes under `host`, each with its path under `container`. Links are
/// left out, as in Docker: `/dev/fd` leads to /proc, whose links go round.
/// False if that isn't done by `until`.
fn walk(host: &Path, container: &Path, until: Instant, out: &mut Vec<(String, fs::Metadata)>) -> bool {
    for e in fs::read_dir(host).into_iter().flatten().flatten() {
        if Instant::now() > until {
            return false;
        }
        let Ok(m) = e.metadata() else { continue };
        let target = container.join(e.file_name());
        if m.is_dir() {
            if !walk(&e.path(), &target, until, out) {
                return false;
            }
        } else if m.file_type().is_char_device() || m.file_type().is_block_device() {
            out.push((target.to_string_lossy().into_owned(), m));
        }
    }
    true
}

/// Makes the device nodes in the container (relative paths looked up
/// inside `root`, its root before pivot_root). A node already there (a
/// privileged container's copy of the host's devices) is left alone.
pub fn make_nodes(root: BorrowedFd<'_>, nodes: &[Node]) -> io::Result<()> {
    for n in nodes {
        let path = Path::new(std::ffi::OsStr::from_bytes(n.target.as_bytes()));
        let at = super::inroot::open(root, path, super::inroot::Last::Node(n.mode, libc::makedev(n.major, n.minor)))?;
        if !at.created {
            continue;
        }
        let p = at.proc_path();
        // SAFETY: valid NUL-terminated path; mknod applied the umask, and the
        // node keeps the host node's mode and owner, as Docker's does.
        unsafe {
            libc::chmod(p.as_ptr(), n.mode & 0o7777);
            libc::chown(p.as_ptr(), n.uid, n.gid);
        }
    }
    Ok(())
}

/// What Docker writes in every container with a network namespace of its
/// own: a non-root process may listen on any port (nginx or Caddy on 80 as
/// a user) and ping without CAP_NET_RAW. A `--sysctl` for the same key
/// wins, as it does on Docker.
const NET_DEFAULTS: [(&str, &str); 2] = [("net/ipv4/ip_unprivileged_port_start", "0"), ("net/ipv4/ping_group_range", "0 2147483647")];

/// Puts Docker's defaults first in `sysctls`, leaving out any key the
/// container sets itself.
pub fn add_net_defaults(sysctls: &mut Vec<Sysctl>) {
    let defaults = NET_DEFAULTS
        .iter()
        .filter(|(path, _)| !sysctls.iter().any(|s| s.path == *path))
        .map(|(path, value)| Sysctl { ns: Ns::Net, path: (*path).to_owned(), value: (*value).to_owned() });
    let mine: Vec<Sysctl> = defaults.collect();
    sysctls.splice(0..0, mine);
}

/// Writes the sysctls from the agent, inside the container's namespaces:
/// /proc/sys shows the calling task's network, IPC and UTS namespace, so
/// the agent joins the one each key belongs to, writes, and comes back.
/// Runs after the network is set up, so per-interface keys (eth0) exist.
pub fn apply_sysctls(pid: libc::pid_t, sysctls: &[Sysctl]) -> io::Result<()> {
    for s in sysctls {
        let (name, kind) = match s.ns {
            Ns::Net => ("net", libc::CLONE_NEWNET),
            Ns::Ipc => ("ipc", libc::CLONE_NEWIPC),
            Ns::Uts => ("uts", libc::CLONE_NEWUTS),
        };
        let own = fs::File::open(format!("/proc/self/ns/{name}"))?;
        let theirs = fs::File::open(format!("/proc/{pid}/ns/{name}"))?;
        // The container shares the agent's own namespace (host network,
        // directly or through `--network container:`): the key would change
        // the whole VM or Linux host. The daemon refuses this first.
        if same_namespace(&own, &theirs)? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("sysctl {:?} not allowed in host {name} namespace", s.path.replace('/', ".")),
            ));
        }
        sys::setns(theirs.as_raw_fd(), kind)?;
        let written = fs::write(format!("/proc/sys/{}", s.path), &s.value);
        // Coming back must work, or the agent itself is in the container.
        if let Err(e) = sys::setns(own.as_raw_fd(), kind) {
            eprintln!("ctrs-init: cannot leave a container's {name} namespace: {e}");
            std::process::abort();
        }
        written.map_err(|e| sysctl_error(&s.path, &e))?;
    }
    Ok(())
}

/// Why a sysctl was not written: runc's words, after Docker's prefix, for a
/// key the kernel lacks; ctrs's own for the rest.
fn sysctl_error(path: &str, e: &io::Error) -> io::Error {
    let key = path.replace('/', ".");
    let why = match e.kind() {
        io::ErrorKind::NotFound => format!("{}open sysctl {key} file: unsafe procfs detected: openat2 fsmount:fscontext:proc/./sys/{path}: {}", super::container::INIT_FAILED, errno_text(e)),
        _ => format!("write sysctl key {key}: {}", errno_text(e)),
    };
    io::Error::new(e.kind(), why)
}

/// Writes `--device-read-bps` and the other per-device limits into the
/// container's cgroup, as runc does: `io.max` lines by major:minor, and
/// device weights only where BFQ keeps them (without it runc drops them).
pub fn apply_device_io(cgroup: &Path, io: &[DeviceIo]) -> io::Result<()> {
    let bfq = cgroup.join("io.bfq.weight").exists();
    for d in io {
        let meta = fs::metadata(&d.path).map_err(|e| io::Error::new(e.kind(), format!("stat {}: {}", d.path, errno_text(&e))))?;
        let (major, minor) = (libc::major(meta.rdev()), libc::minor(meta.rdev()));
        let (file, line) = match d.limit {
            DeviceIoLimit::Max(key, value) => ("io.max", format!("{major}:{minor} {}={value}", key.name())),
            DeviceIoLimit::Weight(_) if !bfq => continue,
            DeviceIoLimit::Weight(w) => ("io.bfq.weight", format!("{major}:{minor} {w}")),
        };
        fs::write(cgroup.join(file), line).map_err(|e| io::Error::new(e.kind(), format!("{file}: {e}")))?;
    }
    Ok(())
}

/// Sets the process's OOM score adjustment, while it may still lower it.
pub fn set_oom_score_adj(adj: i32) -> io::Result<()> {
    fs::write("/proc/self/oom_score_adj", adj.to_string()).map_err(|e| io::Error::new(e.kind(), format!("oom_score_adj: {e}")))
}

/// Two /proc/*/ns files name the same namespace when their inodes match.
fn same_namespace(a: &fs::File, b: &fs::File) -> io::Result<bool> {
    let (a, b) = (a.metadata()?, b.metadata()?);
    Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
}

/// Sets the resource limits in the child, before it drops capabilities
/// (raising a hard limit needs CAP_SYS_RESOURCE). runc's error on failure.
pub fn set_rlimits(rlimits: &[(u32, u64, u64)]) -> io::Result<()> {
    for &(res, soft, hard) in rlimits {
        let lim = [soft, hard];
        // SAFETY: prlimit64 on ourselves with a valid { cur, max } pair of u64s.
        let r = unsafe { libc::syscall(libc::SYS_prlimit64, 0, res as libc::c_long, lim.as_ptr(), std::ptr::null_mut::<u64>()) };
        if r != 0 {
            let e = io::Error::last_os_error();
            return Err(io::Error::new(e.kind(), format!("error setting rlimit type {res}: {}", errno_text(&e))));
        }
    }
    Ok(())
}

/// An errno as Go prints it (`no such file or directory`), for messages
/// that match Docker's.
pub fn errno_text(e: &io::Error) -> String {
    let Some(n) = e.raw_os_error() else { return e.to_string() };
    // Go keeps glibc's wording; musl's strerror words these differently.
    let go = match n {
        libc::EIO => "input/output error",
        libc::ECHILD => "no child processes",
        libc::ENOMEM => "cannot allocate memory",
        libc::EBUSY => "device or resource busy",
        libc::EXDEV => "invalid cross-device link",
        libc::ENOTTY => "inappropriate ioctl for device",
        libc::EMFILE => "too many open files",
        libc::ESPIPE => "illegal seek",
        libc::EDOM => "numerical argument out of domain",
        libc::ERANGE => "numerical result out of range",
        libc::ENAMETOOLONG => "file name too long",
        libc::ELOOP => "too many levels of symbolic links",
        libc::EOVERFLOW => "value too large for defined data type",
        libc::EILSEQ => "invalid or incomplete multibyte or wide character",
        libc::ENOTSOCK => "socket operation on non-socket",
        libc::EOPNOTSUPP => "operation not supported",
        libc::EADDRINUSE => "address already in use",
        libc::EADDRNOTAVAIL => "cannot assign requested address",
        libc::ENETUNREACH => "network is unreachable",
        libc::ETIMEDOUT => "connection timed out",
        libc::EHOSTUNREACH => "no route to host",
        _ => "",
    };
    if !go.is_empty() {
        return go.to_owned();
    }
    // SAFETY: strerror returns a valid NUL-terminated string for any errno.
    let s = unsafe { std::ffi::CStr::from_ptr(libc::strerror(n)) }.to_string_lossy().into_owned();
    let mut c = s.chars();
    c.next().map(|f| f.to_lowercase().chain(c).collect()).unwrap_or(s)
}

/// The supplementary groups for a user, read from the container's
/// /etc/passwd and /etc/group as Docker gives them: the primary group
/// `gid`, every group that lists the user unless the run named a group
/// (`user:group`), then `--group-add`; duplicates kept, as Docker keeps them.
pub fn supplementary_groups(user: &str, uid: u32, gid: libc::gid_t, add: &[String]) -> io::Result<Vec<libc::gid_t>> {
    let group_file = sys::read_text("/etc/group").unwrap_or_default();
    let groups: Vec<Vec<&str>> = group_file.lines().map(|l| l.split(':').collect()).filter(|f: &Vec<&str>| f.len() >= 3).collect();
    let mut out = vec![gid];
    let (name, group) = user.split_once(':').unwrap_or((user, ""));
    if group.is_empty() {
        let name = if name.is_empty() || name.parse::<u32>().is_ok() { user_name(uid) } else { Some(name.to_owned()) };
        if let Some(name) = name {
            for f in &groups {
                if f.get(3).is_some_and(|members| members.split(',').any(|m| m.trim() == name))
                    && let Ok(gid) = f[2].parse()
                {
                    out.push(gid);
                }
            }
        }
    }
    for g in add {
        let gid = match g.parse::<u32>() {
            Ok(id) => id,
            Err(_) => groups
                .iter()
                .find(|f| f[0] == g)
                .and_then(|f| f[2].parse().ok())
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("Unable to find group {g}: no matching entries in group file")))?,
        };
        out.push(gid);
    }
    Ok(out)
}

/// The name /etc/passwd gives `uid`.
fn user_name(uid: u32) -> Option<String> {
    let text = sys::read_text("/etc/passwd").ok()?;
    text.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.len() >= 3 && f[2].parse() == Ok(uid)).then(|| f[0].to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(lines: &[&str]) -> Vec<u8> {
        let mut buf = Vec::new();
        ctrs_proto::encode_retain(&mut buf, lines);
        buf
    }

    #[test]
    fn errnos_read_as_go_prints_them() {
        let text = |n| errno_text(&io::Error::from_raw_os_error(n));
        assert_eq!(text(libc::ENOENT), "no such file or directory");
        assert_eq!(text(libc::EEXIST), "file exists");
        assert_eq!(text(libc::ERANGE), "numerical result out of range");
        assert_eq!(text(libc::ELOOP), "too many levels of symbolic links");
        assert_eq!(errno_text(&io::Error::other("as said")), "as said");
    }

    #[test]
    fn a_container_gets_dockers_port_and_ping_defaults_unless_it_sets_them() {
        let mut none = Vec::new();
        add_net_defaults(&mut none);
        let keys: Vec<(&str, &str)> = none.iter().map(|s| (s.path.as_str(), s.value.as_str())).collect();
        assert_eq!(keys, [("net/ipv4/ip_unprivileged_port_start", "0"), ("net/ipv4/ping_group_range", "0 2147483647")]);
        let mut own = vec![Sysctl { ns: Ns::Net, path: "net/ipv4/ip_unprivileged_port_start".into(), value: "1024".into() }];
        add_net_defaults(&mut own);
        let keys: Vec<(&str, &str)> = own.iter().map(|s| (s.path.as_str(), s.value.as_str())).collect();
        assert_eq!(keys, [("net/ipv4/ping_group_range", "0 2147483647"), ("net/ipv4/ip_unprivileged_port_start", "1024")], "--sysctl wins");
    }

    #[test]
    fn parses_and_refuses() {
        let buf = list(&[
            "rlimit\t7\t65536\t65536",
            "sysctl\tnet\tnet/core/somaxconn\t1024",
            "device\t/dev/fuse\t/dev/fuse\trwm",
            "devrule\tc\t10\t229\trwm",
            "group\tvideo",
            "oom_score_adj\t-500",
            "iomax\t/dev/vda\trbps\t1048576",
            "ioweight\t/dev/vda\t300",
            "cgroup_parent\tci/jobs",
            "ns\tpid\tcontainer\tabc123",
            "ns\tipc\tshareable",
            "ns\tuts\thost",
            "ns\tcgroup\thost",
            "seccomp\tdefault\terrno=1",
            "seccomp\tflag\tlog",
            "seccomp\trule\tallow\t4.8\t-\tptrace,uname\t0,eq,1,0",
            "paths\tset",
            "paths\tmasked\t/proc/version",
            "cgroups\twritable",
            "console\t31\t97",
        ]);
        let ctrs_proto::Msg::Retain(l) = ctrs_proto::decode(&buf).unwrap() else { panic!() };
        let o = parse(l).unwrap();
        assert_eq!(o.rlimits, [(7, 65536, 65536)]);
        assert_eq!((o.sysctls[0].ns, o.sysctls[0].path.as_str()), (Ns::Net, "net/core/somaxconn"));
        assert_eq!(o.devices[0].container, "/dev/fuse");
        assert_eq!(o.rules.len(), 1);
        assert_eq!(o.groups, ["video"]);
        assert_eq!(o.oom_score_adj, Some(-500));
        assert_eq!(o.cgroup_parent.as_deref(), Some("ci/jobs"));
        assert_eq!((o.pid, o.ipc, o.uts_host, o.cgroupns_host), (PidMode::Join("abc123".into()), IpcMode::Shareable, true, true));
        assert_eq!(o.system_paths, Some(SystemPaths { masked: vec!["/proc/version".into()], readonly: Vec::new() }));
        assert!(o.writable_cgroups);
        assert_eq!(o.console, Some((31, 97)));
        let profile = o.seccomp.unwrap();
        assert_eq!((profile.default, profile.rules.len(), profile.rules[0].names.len(), profile.rules[0].min_kernel), (super::super::seccomp::Action::Errno(1), 1, 2, Some((4, 8))));
        assert_eq!(o.device_io.iter().map(|d| (d.path.as_str(), d.limit)).collect::<Vec<_>>(), [("/dev/vda", DeviceIoLimit::Max(IoMaxKey::Rbps, 1 << 20)), ("/dev/vda", DeviceIoLimit::Weight(300))]);
        for bad in [
            "sysctl\tnet\tkernel/core_pattern\t|x",
            "sysctl\tipc\tkernel/../x\t1",
            "sysctl\tuts\tkernel/hostname\tx",
            "rlimit\t99\t1\t1",
            "device\tdev\t/x\trwm",
            "oom_score_adj\t1001",
            "iomax\tdev/vda\trbps\t1",
            "iomax\t/dev/vda\tbps\t1",
            "ioweight\t/dev/vda\t5",
            "cgroup_parent\t../escape",
            "cgroup_parent\t/abs",
            "ns\tpid\tcontainer\t../x",
            "ns\tipc\tprivate",
            "ns\tnet\thost",
            "seccomp\trule\tallow\t-\t-\tuname",
            "paths\tmasked\t/proc/kcore",
            "console\t0\t80",
            "console\t24\t70000",
            "nope",
        ] {
            let buf = list(&[bad]);
            let ctrs_proto::Msg::Retain(l) = ctrs_proto::decode(&buf).unwrap() else { panic!() };
            assert!(parse(l).is_err(), "{bad}");
        }
    }

    #[test]
    fn own_namespace_is_refused() {
        // A "container" that is this very process shares every namespace.
        let me = std::process::id() as libc::pid_t;
        let own = fs::File::open("/proc/self/ns/net").unwrap();
        assert!(same_namespace(&own, &fs::File::open(format!("/proc/{me}/ns/net")).unwrap()).unwrap());
        assert!(!same_namespace(&own, &fs::File::open("/proc/self/ns/ipc").unwrap()).unwrap());
        let s = Sysctl { ns: Ns::Net, path: "net/ipv4/ip_unprivileged_port_start".into(), value: "77".into() };
        let e = apply_sysctls(me, &[s]).unwrap_err();
        assert_eq!(e.to_string(), "sysctl \"net.ipv4.ip_unprivileged_port_start\" not allowed in host net namespace");
    }

    #[test]
    fn a_key_the_kernel_lacks_fails_in_runcs_words() {
        let e = sysctl_error("net/ipv4/cs_nosuch", &io::Error::from_raw_os_error(libc::ENOENT));
        assert_eq!(
            e.to_string(),
            "failed to create task for container: failed to create shim task: OCI runtime create failed: runc create failed: unable to start container process: error during container init: open sysctl net.ipv4.cs_nosuch file: unsafe procfs detected: openat2 fsmount:fscontext:proc/./sys/net/ipv4/cs_nosuch: no such file or directory"
        );
        assert_eq!(sysctl_error("net/ipv4/ip_forward", &io::Error::from_raw_os_error(libc::EINVAL)).to_string(), "write sysctl key net.ipv4.ip_forward: invalid argument");
    }
}
