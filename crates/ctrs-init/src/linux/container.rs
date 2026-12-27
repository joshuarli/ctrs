//! Starts containers and execs.
//!
//! A container is one clone3 straight into fresh namespaces and its cgroup;
//! the child sets up its root and execs. An exec joins a running container's
//! namespaces and cgroup the same way. No runc, no shim, no extra fork:
//! every process is a direct child of the agent, so waiting just works.

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::fs;
use std::io::{self, Write as _};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use ctrs_proto::{ExecSpec, RunSpec, StrList, net_opts, run_flags};

use super::inroot::{self, Last};
use super::layers;
use super::net::{self, Bridges};
use super::sys::{self, CLONE_INTO_CGROUP, CloneArgs, Received, child_fail};
use super::trash::Trash;
use super::volmount::ImageMounts;

/// Capabilities a container keeps; Docker's default set. All others are
/// dropped from the bounding set before exec.
const KEEP_CAPS: [u32; 14] = [
    0,  // CHOWN
    1,  // DAC_OVERRIDE
    3,  // FOWNER
    4,  // FSETID
    5,  // KILL
    6,  // SETGID
    7,  // SETUID
    8,  // SETPCAP
    10, // NET_BIND_SERVICE
    13, // NET_RAW
    18, // SYS_CHROOT
    27, // MKNOD
    29, // AUDIT_WRITE
    31, // SETFCAP
];
const LAST_CAP: u32 = 40;

const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// What networking the agent can offer a new container right now.
pub struct NetCtx<'a> {
    pub bridges: &'a mut Bridges,
    pub dns: &'a mut super::dns::Dns,
    /// The VM's upstream resolvers, once DHCP has delivered them.
    pub upstream_dns: &'a [[u8; 4]],
    /// The DNS settings of the Linux host that the agent runs on.
    pub host_dns: Option<&'a super::transport::HostDns>,
    /// For `--network container:<id>`: that container's PID 1, if running.
    pub join_pid: Option<libc::pid_t>,
    /// A running container's PID 1 by id, for `--pid` and `--ipc container:<id>`.
    pub running: &'a dyn Fn(&str) -> Option<libc::pid_t>,
}

/// Where containers live under the data directory.
#[derive(Debug)]
pub struct Paths {
    pub layers: PathBuf,
    pub containers: PathBuf,
    pub cgroup: PathBuf,
    /// The data was handed to this engine by hand ([`super::owner`]): what it
    /// has no record of stays.
    pub handed_over: bool,
}

impl Paths {
    /// Where the files of removed containers and volumes wait to be deleted.
    pub fn removed(&self) -> PathBuf {
        self.containers.with_file_name("removed")
    }
}

/// A process the agent started: a container's PID 1, or an exec.
#[derive(Debug)]
pub struct Process {
    /// Container id, or exec id for an exec.
    pub id: String,
    /// For an exec, the container it runs in.
    pub container: Option<String>,
    pub pid: libc::pid_t,
    /// Pipe read end, or the pty master for a TTY.
    pub stdout: Option<OwnedFd>,
    /// None for a TTY: the terminal merges both streams.
    pub stderr: Option<OwnedFd>,
    /// Write end for `Input`: a pipe, or a duplicate of the pty master.
    pub stdin: Option<OwnedFd>,
    pub tty: bool,
    /// (bridge, ip) registered with the DNS server, to drop on exit.
    pub dns_entries: Vec<(String, [u8; 4])>,
    pub hosts: Hosts,
    /// What its first user network brings, while it is on none.
    pub late_dns: Option<LateDns>,
    /// Host sides of its veths. Deleted on exit: a container sharing this
    /// network namespace would otherwise keep them, and the address that
    /// goes back to the pool, alive.
    pub veths: Vec<String>,
    /// Inode of its own network namespace, or of the one it joined; 0 for
    /// the host's and for execs. Says whether a namespace outlives this
    /// container (see `teardown`).
    pub netns: u64,
    /// Where its `hostloopback` redirect lands.
    pub loopback: Option<OwnedFd>,
    /// A container sharing another PID namespace (`--pid host` or
    /// `container:`) is not that namespace's init, so its other processes
    /// do not die with its main one: they are killed then, as runc does.
    shares_pid_ns: bool,
    /// What to undo when a container exits; None for execs.
    teardown: Option<Teardown>,
    /// Until its program runs: what its child still has to say.
    pub starting: Option<Starting>,
}

/// A child between its clone and its program, looked at when it has something
/// to say (see [`begun`]): what holds it up holds up nobody else.
#[derive(Debug)]
pub struct Starting {
    /// Where the master of its terminal comes from, until it has.
    terminal: Option<OwnedFd>,
    /// Closed by the exec of its program, or says why there was none.
    report: OwnedFd,
    said: Vec<u8>,
    since: std::time::Instant,
}

impl Starting {
    /// What the child writes to or closes next.
    pub fn fd(&self) -> RawFd {
        self.terminal.as_ref().unwrap_or(&self.report).as_raw_fd()
    }

    /// How long until the start counts as made whatever the child does.
    /// None before it has its terminal, which nothing can do without.
    pub fn left(&self) -> Option<std::time::Duration> {
        self.terminal.is_none().then(|| START_WAIT.saturating_sub(self.since.elapsed()))
    }
}

/// How long the host waits for a program that has not begun yet.
pub const START_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

#[cfg(test)]
impl Process {
    /// A process with its PID and nothing else: no output, input or teardown.
    pub fn bare(id: &str, pid: libc::pid_t) -> Process {
        Process { id: id.to_owned(), container: None, pid, stdout: None, stderr: None, stdin: None, tty: false, dns_entries: Vec::new(), hosts: Hosts::default(), late_dns: None, veths: Vec::new(), netns: 0, loopback: None, shares_pid_ns: false, teardown: None, starting: None }
    }
}

#[derive(Debug)]
struct Teardown {
    base: PathBuf,
    rootfs: PathBuf,
    cgroup: PathBuf,
    remove: bool,
    /// Kill what is left in the cgroup before removing it.
    kill_rest: bool,
}

/// What the container's /dev/shm is.
#[derive(Debug)]
enum Shm {
    /// A tmpfs of this many bytes, its own.
    Own(u64),
    /// This guest path, bound in: a shareable container's tmpfs (its own or
    /// the one it joined) or the engine host's /dev/shm.
    Bind(CString),
    /// `--ipc none`.
    None,
}

/// Everything the child needs, prepared before clone so the child does as
/// little as possible between clone and exec.
struct Prepared {
    argv: Vec<CString>,
    envp: Vec<CString>,
    path_dirs: Vec<Vec<u8>>,
    hostname: Option<Vec<u8>>,
    /// `--domainname`, set in the container's UTS namespace.
    domainname: Option<Vec<u8>>,
    /// `--network container:<id>`: that container's network namespace, joined
    /// instead of a new one.
    net_join: Option<fs::File>,
    /// `--ipc container:<id>`: that container's IPC namespace.
    ipc_join: Option<fs::File>,
    /// `--uts host`: the hostname stays the engine host's.
    uts_host: bool,
    /// Generated /etc files to bind over the image's: (source, target relative to the root).
    etc_files: Vec<(CString, CString)>,
    mounts: Vec<Mount>,
    /// For a bridged container: the child waits here until the agent has
    /// set up its network, so the program never starts without it.
    net_ready: Option<OwnedFd>,
    cwd: CString,
    user: String,
    net_none: bool,
    tty: bool,
    /// The terminal's size (rows, columns) from the start, when known.
    console_size: Option<(u16, u16)>,
    stdin: bool,
    privileged: bool,
    /// Capabilities kept, one bit each.
    caps: u64,
    seccomp: bool,
    /// `--security-opt seccomp=<profile>`, compiled: the filter in place of
    /// the default one.
    profile: Option<super::seccomp::Filter>,
    no_new_privs: bool,
    readonly_rootfs: bool,
    /// Masked and read-only paths, applied after pivot_root so an image's
    /// links resolve inside it; None for a privileged container.
    system_paths: Option<super::hostopts::SystemPaths>,
    writable_cgroups: bool,
    cgroupns_host: bool,
    shm: Shm,
    /// `--init`: PID 1 supervises the program instead of being it.
    init: bool,
    /// Ulimits, groups and device nodes from the `opts` lines.
    host: HostApplied,
    /// Where the child says why it could not start its program. The
    /// agent's end reads EOF once the child has execed (the pipe is
    /// close-on-exec), so a start or an exec fails or succeeds before the
    /// agent answers it, as Docker's does. Set before the clone; the agent
    /// closes its copy after it.
    report: Option<OwnedFd>,
}

/// The parts of [`super::hostopts::HostOpts`] the child applies itself.
#[derive(Default)]
struct HostApplied {
    rlimits: Vec<(u32, u64, u64)>,
    groups: Vec<String>,
    nodes: Vec<super::hostopts::Node>,
    oom_score_adj: Option<i32>,
}

/// Docker's default capability set as a mask.
fn default_caps() -> u64 {
    KEEP_CAPS.iter().fold(0, |m, c| m | 1 << c)
}

/// The child's ends of its standard streams.
enum ChildStdio {
    /// The child makes a pty inside its own /dev and sends the master back.
    Tty { sock: OwnedFd },
    Pipes { stdin: Option<OwnedFd>, stdout: OwnedFd, stderr: OwnedFd },
}

/// The agent's ends.
enum ParentStdio {
    Tty { sock: OwnedFd },
    Pipes { stdin: Option<OwnedFd>, stdout: OwnedFd, stderr: OwnedFd },
}

/// What the child said before it ended, if it could not start (see
/// `sys::child_fail`): read from where it reports, without waiting.
fn child_report(fd: RawFd) -> Option<Refusal> {
    let mut ready = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    // SAFETY: one valid pollfd, no wait.
    if unsafe { libc::poll(&mut ready, 1, 0) } != 1 || ready.revents & libc::POLLIN == 0 {
        return None;
    }
    let mut buf = [0u8; 2048];
    // SAFETY: reading into a local buffer from a descriptor that has data.
    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    if n <= 0 {
        return None;
    }
    start_failure(&String::from_utf8_lossy(&buf[..n as usize]))
}

/// Whether the child of a [`Starting`] process has begun its program, without
/// waiting; None while that is open. Its terminal is the process's from the
/// moment it is there.
pub fn begun(p: &mut Process) -> Option<Result<(), ExecFailure>> {
    let s = p.starting.as_mut()?;
    let told = 'told: {
        if let Some(sock) = &s.terminal {
            if !sys::ready(sock.as_raw_fd()) {
                return None;
            }
            match terminal(sock) {
                Ok((input, master)) => (p.stdin, p.stdout, s.terminal) = (Some(input), Some(master), None),
                // The child's own message is the error, if it left one.
                Err(e) => break 'told Err(child_report(s.report.as_raw_fd()).map_or(ExecFailure::Agent(e), ExecFailure::from)),
            }
        }
        let mut buf = [0u8; 2048];
        loop {
            // SAFETY: reading into a local buffer from a descriptor we own.
            let n = unsafe { libc::read(s.report.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                s.said.extend_from_slice(&buf[..n as usize]);
                continue;
            }
            match (n, io::Error::last_os_error()) {
                (0, _) => break,
                (_, e) if e.kind() == io::ErrorKind::Interrupted => {}
                (_, e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if s.since.elapsed() < START_WAIT {
                        return None;
                    }
                    eprintln!("ctrs-init: {} has not started its program after 10 s", p.id);
                    break;
                }
                (_, e) => break 'told Err(Refusal::Runc(format!("waiting for the container to start: {e}")).into()),
            }
        }
        start_failure(&String::from_utf8_lossy(&s.said)).map_or(Ok(()), |refusal| Err(refusal.into()))
    };
    p.starting = None;
    Some(told)
}

/// The two uses the agent makes of the terminal that the child has sent.
fn terminal(sock: &OwnedFd) -> io::Result<(OwnedFd, OwnedFd)> {
    match sys::recv_fd(sock.as_raw_fd())? {
        Received::Fd(master) => {
            sys::set_nonblocking(master.as_raw_fd())?;
            Ok((master.try_clone()?, master))
        }
        Received::Message(m) if m.is_empty() => Err(io::Error::other("container exited before its terminal was ready")),
        Received::Message(m) => Err(io::Error::other(m)),
    }
}

/// Docker's words for the start of `p` that [`begun`] says failed.
pub fn start_error(p: &Process, why: ExecFailure) -> String {
    match (&p.container, why) {
        (Some(container), why) => exec_error(container, why),
        (None, ExecFailure::Program(why)) => super::data_disk::explain(&io::Error::other(Refusal::Runc(why).start_error())),
        (None, ExecFailure::Daemon(why)) => super::data_disk::explain(&io::Error::other(why)),
        (None, ExecFailure::Agent(e)) => super::data_disk::explain(&e),
    }
}

/// Ends the child of a start that failed, and undoes all that was made for a
/// container: a later start would mount over what is left. `reaped`: the
/// agent has collected it already, and its number may be another's.
pub fn undo_start(p: &Process, reaped: bool) {
    if !reaped {
        // SAFETY: killing a child the agent has not reaped, and for a
        // container waiting for it, since its cgroup can't go before it has.
        unsafe {
            libc::kill(p.pid, libc::SIGKILL);
            while p.teardown.is_some() && libc::waitpid(p.pid, std::ptr::null_mut(), 0) < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {}
        }
    }
    if let Some(t) = &p.teardown {
        undo_now(t);
        if t.remove {
            let _ = fs::remove_dir_all(&t.base);
        }
    }
}

/// Why a child could not start its program, as it reported it.
#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    /// runc's reason, which Docker gives after its own words and runc's.
    Runc(String),
    /// What moby checks before runc runs, which Docker gives alone.
    Daemon(String),
}

impl Refusal {
    /// Docker's error for a container start the child refused.
    fn start_error(self) -> String {
        match self {
            Refusal::Runc(why) => format!("{INIT_FAILED}{why}"),
            Refusal::Daemon(why) => why,
        }
    }
}

/// What Docker's daemon says before runc's reason when a container's init
/// refuses to start it.
pub(super) const INIT_FAILED: &str = "failed to create task for container: failed to create shim task: OCI runtime create failed: runc create failed: unable to start container process: error during container init: ";

/// The refusal in a child's report line (see `sys::child_refuse`).
fn start_failure(said: &str) -> Option<Refusal> {
    said.lines().find_map(|l| {
        let (why, refusal): (&str, fn(String) -> Refusal) = if let Some(why) = l.strip_prefix(sys::RUNC_REFUSES) {
            (why, Refusal::Runc)
        } else {
            (l.strip_prefix(sys::DAEMON_REFUSES)?, Refusal::Daemon)
        };
        Some(why.trim()).filter(|why| !why.is_empty()).map(|why| refusal(why.to_owned()))
    })
}

fn stdio(p: &Prepared) -> io::Result<(ParentStdio, ChildStdio)> {
    if p.tty {
        let (parent, child) = sys::socketpair()?;
        return Ok((ParentStdio::Tty { sock: parent }, ChildStdio::Tty { sock: child }));
    }
    let (out_r, out_w) = sys::pipe()?;
    let (err_r, err_w) = sys::pipe()?;
    // The agent drains these: bigger pipes mean fewer wakeups per byte,
    // and nonblocking reads (as the TTY master already is) let it drain
    // each wakeup fully.
    sys::grow_pipe(out_w.as_raw_fd(), 1 << 20);
    sys::grow_pipe(err_w.as_raw_fd(), 1 << 20);
    sys::set_nonblocking(out_r.as_raw_fd())?;
    sys::set_nonblocking(err_r.as_raw_fd())?;
    let (in_w, in_r) = if p.stdin {
        let (r, w) = sys::pipe()?;
        sys::grow_pipe(w.as_raw_fd(), 1 << 20);
        sys::set_nonblocking(w.as_raw_fd())?;
        (Some(w), Some(r))
    } else {
        (None, None)
    };
    Ok((
        ParentStdio::Pipes { stdin: in_w, stdout: out_r, stderr: err_r },
        ChildStdio::Pipes { stdin: in_r, stdout: out_w, stderr: err_w },
    ))
}

/// After the clone: the agent's ends of the pipes, and what is left to hear
/// from the child. The child's own ends go.
fn left_to_start(parent: ParentStdio, child: ChildStdio, report: OwnedFd) -> io::Result<([Option<OwnedFd>; 3], Starting)> {
    drop(child);
    sys::set_nonblocking(report.as_raw_fd())?;
    let (streams, terminal) = match parent {
        ParentStdio::Pipes { stdin, stdout, stderr } => ([stdin, Some(stdout), Some(stderr)], None),
        ParentStdio::Tty { sock } => ([None, None, None], Some(sock)),
    };
    Ok((streams, Starting { terminal, report, said: Vec::new(), since: std::time::Instant::now() }))
}

/// The containers whose namespaces the new one enters.
pub fn joins<'a>(spec: &RunSpec<'a>) -> Vec<&'a str> {
    let ns = |line: &'a str| line.strip_prefix("ns\tpid\tcontainer\t").or_else(|| line.strip_prefix("ns\tipc\tcontainer\t"));
    net_opts::values(spec.net.opts, net_opts::NETNS).chain(spec.opts.iter().filter_map(ns)).collect()
}

/// Starts a container: returns once its child has all it waits for, with
/// `starting` set.
pub fn spawn(spec: &RunSpec<'_>, paths: &Paths, image_mounts: &mut ImageMounts, net: NetCtx<'_>) -> io::Result<Process> {
    if spec.argv.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "no command to run"));
    }
    let rootfs = mount_rootfs(paths, spec.id, spec.layers)?;
    let base = paths.containers.join(spec.id);

    let parsed = super::hostopts::parse(spec.opts);
    let cgroup = match parsed.as_ref().ok().and_then(|h| h.cgroup_parent.as_deref()) {
        Some(parent) => Path::new(CGROUP_ROOT).join(parent).join(spec.id),
        None => paths.cgroup.join(spec.id),
    };
    let remove = spec.flags & run_flags::REMOVE != 0;
    let shares_pid_ns = parsed.as_ref().is_ok_and(|h| h.pid != super::hostopts::PidMode::Private);
    let undo = Teardown { base: base.clone(), rootfs: rootfs.clone(), cgroup: cgroup.clone(), remove, kill_rest: shares_pid_ns };
    // A restart that fails must not take the stopped container's files with it.
    let cleanup = |e: io::Error| {
        undo_now(&undo);
        if remove {
            let _ = fs::remove_dir_all(&undo.base);
        }
        e
    };
    // A previous run may have left sub-cgroups (Kubernetes, Docker in
    // Docker make them); its cgroup would then refuse processes.
    remove_cgroup(&cgroup);
    if !paths.cgroup.is_dir() {
        super::containers_cgroup(&paths.cgroup);
    }
    let mut host = parsed.map_err(cleanup)?;
    if let Some(parent) = &host.cgroup_parent {
        make_cgroup_parent(parent).map_err(cleanup)?;
    }
    let _ = fs::create_dir(&cgroup);
    if spec.limits != ctrs_proto::Limits::default() {
        super::cgroup::apply_limits(&cgroup, &spec.limits).map_err(cleanup)?;
    }
    super::hostopts::apply_device_io(&cgroup, &host.device_io).map_err(cleanup)?;
    let cgroup_fd = fs::File::open(&cgroup).map_err(cleanup)?;
    if spec.flags & run_flags::NET_HOST != 0 && host.sysctls.iter().any(|s| s.ns == super::hostopts::Ns::Net) {
        return Err(cleanup(io::Error::new(io::ErrorKind::InvalidInput, "net.* sysctls are not allowed in the host network namespace")));
    }
    // `--device` nodes are looked up now, so a missing one fails the start.
    let (nodes, device_rules) = super::hostopts::resolve_devices(&host).map_err(cleanup)?;
    // Deny block-device read/write (Docker's default device cgroup). If the
    // kernel cannot attach the filter, CAP_MKNOD is dropped below instead.
    let device_filtered = spec.flags & run_flags::PRIVILEGED != 0
        || match super::devices::restrict(cgroup_fd.as_raw_fd(), &device_rules) {
            Ok(()) => true,
            Err(e) => {
                eprintln!("ctrs: device filter unavailable, dropping CAP_MKNOD: {e}");
                false
            }
        };

    let mut prepared = prepare(spec.argv, spec.env, spec.cwd, spec.user, Some(spec.hostname), spec.flags, spec.caps).map_err(cleanup)?;
    if !device_filtered {
        prepared.caps &= !(1 << super::devices::CAP_MKNOD);
    }
    let shm_size = if spec.limits.shm_size > 0 { spec.limits.shm_size } else { 64 << 20 };
    prepared.shm = Shm::Own(shm_size);
    prepared.uts_host = host.uts_host;
    if !prepared.privileged {
        prepared.system_paths = Some(host.system_paths.clone().unwrap_or_default());
    }
    prepared.writable_cgroups = host.writable_cgroups;
    prepared.cgroupns_host = host.cgroupns_host;
    prepared.console_size = host.console;
    prepared.domainname = net_opts::values(spec.net.opts, net_opts::DOMAINNAME).next().filter(|d| !d.is_empty()).map(|d| d.as_bytes().to_vec());
    let mut netns = 0;
    if let Some(target) = net_opts::values(spec.net.opts, net_opts::NETNS).next() {
        let pid = net.join_pid.ok_or_else(|| cleanup(io::Error::other(format!("cannot join network of a non running container: {target}"))))?;
        let joined = fs::File::open(format!("/proc/{pid}/ns/net")).map_err(cleanup)?;
        netns = netns_inode(&joined);
        prepared.net_join = Some(joined);
    }
    prepared.host = HostApplied { rlimits: host.rlimits.clone(), groups: host.groups.clone(), nodes, oom_score_adj: host.oom_score_adj };
    prepared.profile = custom_filter(&host).map_err(cleanup)?;
    // Small, short-lived files: kept in memory (/run is tmpfs), not on the data disk.
    let etc_dir = PathBuf::from("/run/ctrs").join(spec.id);
    let main_dns = embedded_dns(spec, net.upstream_dns, net.dns.relay);
    // Only user networks are joined beside the first.
    let joins = net_opts::values(spec.net.opts, net_opts::ATTACH).next().is_some();
    let nameserver = if joins { Some(super::dns::EMBEDDED) } else { main_dns.then(|| embedded_address(spec, net.dns.relay)) };
    prepared.etc_files = write_etc_files(spec, &etc_dir, net.upstream_dns, nameserver, net.host_dns).map_err(cleanup)?;
    let joined_ns = |what: &str, kind: &str, id: &str| -> io::Result<fs::File> {
        let pid = (net.running)(id).ok_or_else(|| io::Error::other(format!("failed to join {what} namespace: container {id} is not running")))?;
        fs::File::open(format!("/proc/{pid}/ns/{kind}"))
    };
    let pid_join = match &host.pid {
        super::hostopts::PidMode::Join(id) => Some(joined_ns("PID", "pid", id).map_err(cleanup)?),
        _ => None,
    };
    match &host.ipc {
        super::hostopts::IpcMode::Private => {}
        super::hostopts::IpcMode::None => prepared.shm = Shm::None,
        super::hostopts::IpcMode::Shareable => {
            let shm = etc_dir.join("shm");
            fs::create_dir_all(&shm).map_err(cleanup)?;
            let opts = CString::new(format!("mode=1777,size={}k", shm_size.div_ceil(1024))).expect("no NUL");
            sys::mount(c"shm", &sys::cstr(&shm).map_err(cleanup)?, c"tmpfs", libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC, Some(&opts)).map_err(cleanup)?;
            prepared.shm = Shm::Bind(sys::cstr(&shm).map_err(cleanup)?);
        }
        super::hostopts::IpcMode::Host => {
            host_shm().map_err(cleanup)?;
            prepared.shm = Shm::Bind(c"/dev/shm".to_owned());
        }
        super::hostopts::IpcMode::Join(id) => {
            prepared.ipc_join = Some(joined_ns("IPC", "ipc", id).map_err(cleanup)?);
            valid_id(id).map_err(cleanup)?;
            let shm = PathBuf::from("/run/ctrs").join(id).join("shm");
            if !is_mount_point(&shm) {
                return Err(cleanup(io::Error::other(format!("failed to join IPC namespace: container {id}: non-shareable IPC (hint: use IpcMode:shareable for the donor container)"))));
            }
            prepared.shm = Shm::Bind(sys::cstr(&shm).map_err(cleanup)?);
        }
    }
    prepared.mounts = parse_mounts(&paths.layers, image_mounts, spec.id, spec.mounts.iter()).map_err(cleanup)?;
    // A network namespace of its own gets Docker's two defaults: any port
    // and ping without root. Host networking, and `--network container:`
    // (that container already has them), keep what they have.
    if spec.flags & run_flags::NET_HOST == 0 && prepared.net_join.is_none() {
        super::hostopts::add_net_defaults(&mut host.sysctls);
    }
    let bridged = !spec.net.bridge.is_empty() && spec.flags & (run_flags::NET_HOST | run_flags::NET_NONE) == 0 && prepared.net_join.is_none();
    let mut go = None;
    // Sysctls are written from here once the namespaces exist: the child
    // waits for that as it does for its network.
    if bridged || !host.sysctls.is_empty() {
        let (r, w) = sys::pipe().map_err(cleanup)?;
        prepared.net_ready = Some(r);
        go = Some(w);
    }
    let (parent_io, child_io) = stdio(&prepared).map_err(cleanup)?;
    let (report, report_w) = sys::pipe().map_err(cleanup)?;
    prepared.report = Some(report_w);
    let rootfs_c = sys::cstr(&rootfs).map_err(cleanup)?;

    let mut flags = libc::CLONE_NEWNS as u64 | CLONE_INTO_CGROUP;
    if host.pid == super::hostopts::PidMode::Private {
        flags |= libc::CLONE_NEWPID as u64;
    }
    if matches!(host.ipc, super::hostopts::IpcMode::Private | super::hostopts::IpcMode::Shareable | super::hostopts::IpcMode::None) {
        flags |= libc::CLONE_NEWIPC as u64;
    }
    if !host.uts_host {
        flags |= libc::CLONE_NEWUTS as u64;
    }
    if !host.cgroupns_host {
        flags |= libc::CLONE_NEWCGROUP as u64;
    }
    if spec.flags & run_flags::NET_HOST == 0 && prepared.net_join.is_none() {
        flags |= libc::CLONE_NEWNET as u64;
    }
    let args = CloneArgs { flags, exit_signal: libc::SIGCHLD as u64, cgroup: cgroup_fd.as_raw_fd() as u64, ..Default::default() };

    // setns(CLONE_NEWPID) only changes where the agent's children go, as for
    // an exec; the agent's own is put back right after the clone.
    let own_pid_ns = match &pid_join {
        Some(target) => {
            let own = fs::File::open("/proc/self/ns/pid").map_err(cleanup)?;
            sys::setns(target.as_raw_fd(), libc::CLONE_NEWPID).map_err(cleanup)?;
            Some(own)
        }
        None => None,
    };
    // SAFETY: the clone runs container_child, which execs or exits.
    let cloned = unsafe { sys::clone3(&args) };
    if let Ok(0) = cloned {
        container_child(&prepared, &rootfs_c, &child_io);
    }
    if let Some(own) = &own_pid_ns
        && let Err(e) = sys::setns(own.as_raw_fd(), libc::CLONE_NEWPID)
    {
        eprintln!("ctrs-init: cannot return to its own PID namespace: {e}");
        std::process::abort();
    }
    drop(prepared.report.take());
    let pid = cloned.map_err(cleanup)?;
    if flags & libc::CLONE_NEWNET as u64 != 0 {
        netns = fs::File::open(format!("/proc/{pid}/ns/net")).map_or(0, |f| netns_inode(&f));
    }
    drop(cgroup_fd);
    // The child makes its mounts before it waits for its network, and a
    // mount that fails ends it with a message of its own. A step here then
    // fails on a child that is already gone ("dns: No such file or
    // directory", "failed to set up container networking: Out of memory"): that is only where it was
    // noticed, so the child's own message is the error.
    let report_fd = report.as_raw_fd();
    // Killed, reaped, and all that was made for it undone: nobody else knows
    // it was here, and a later start would mount over what is left. Reaped
    // here because its cgroup can't go before it has.
    let end_child = |e: io::Error| {
        // SAFETY: killing and reaping the child we just cloned, which only
        // this thread, the agent's own, waits for.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            while libc::waitpid(pid, std::ptr::null_mut(), 0) < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {}
        }
        cleanup(e)
    };
    let kill_child = |e: io::Error| match child_report(report_fd) {
        Some(refusal) => end_child(io::Error::new(e.kind(), refusal.start_error())),
        None => end_child(e),
    };
    let mut veths = Vec::new();
    let mut hosts = Hosts::new(spec, &etc_dir);
    let own_servers: Vec<[u8; 4]> = net_opts::values(spec.net.opts, net_opts::NAMESERVER).filter_map(net::parse_ip).collect();
    let late_dns = (nameserver != Some(super::dns::EMBEDDED)).then(|| LateDns {
        file: etc_dir.join("resolv.conf"),
        given: resolv_conf(spec, net.upstream_dns, nameserver, net.host_dns),
        resolv: resolv_conf(spec, net.upstream_dns, Some(super::dns::EMBEDDED), net.host_dns),
        servers: own_servers.clone(),
        first: bridged.then(|| (spec.net.bridge.to_owned(), spec.net.ip, net::Plug::from_opts(spec.net.opts).leads_out(spec.net.gateway, net::Ip6::from_opts(spec.net.opts)))),
    });
    let mut names = super::dns::StartingNames::new(&mut *net.dns, pid);
    let mut loopback = None;
    // Not bridged, but with sysctls to write: no network to wait for.
    if let Some(go) = go.take_if(|_| !bridged) {
        drop(prepared.net_ready.take());
        super::hostopts::apply_sysctls(pid, &host.sysctls).map_err(kill_child)?;
        // SAFETY: one byte to a pipe we own: "go on".
        unsafe { libc::write(go.as_raw_fd(), b"g".as_ptr().cast(), 1) };
    }
    if let Some(go) = go {
        drop(prepared.net_ready.take());
        // Named after the container, plus a per-start counter: after a
        // restart the previous veth may still be on its way out with the old
        // network namespace. 15 characters at most, the kernel's limit.
        static STARTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = STARTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) & 0xffff;
        let host_if = format!("kv{}{n:04x}", &spec.id[..spec.id.len().min(9)]);
        let mac = net_opts::values(spec.net.opts, net_opts::MAC).next().and_then(net::parse_mac);
        let v6 = net::Ip6::from_opts(spec.net.opts);
        let plug = net::Plug::from_opts(spec.net.opts);
        let iface = net::Iface::from_opts(spec.net.opts, 0);
        net::attach_container(net.bridges, spec.net.bridge, &host_if, pid, spec.net.ip, spec.net.prefix, spec.net.gateway, mac, v6, plug, spec.net.opts, &iface)
            .map_err(|e| kill_child(io::Error::new(e.kind(), format!("failed to set up container networking: {e}"))))?;
        veths.push(host_if);
        let attaches: Vec<Vec<u8>> = net_opts::values(spec.net.opts, net_opts::ATTACH)
            .map(ctrs_proto::from_hex)
            .collect::<Option<_>>()
            .ok_or_else(|| kill_child(io::Error::new(io::ErrorKind::InvalidData, "an extra network's attach option is not hex")))?;
        let mut extras = Vec::with_capacity(attaches.len());
        for frame in &attaches {
            let Ok(ctrs_proto::Msg::NetAttach { ifname, net: n, .. }) = ctrs_proto::decode(frame) else {
                return Err(kill_child(io::Error::new(io::ErrorKind::InvalidData, "an extra network's attach option is not a NetAttach frame")));
            };
            let host_if = net::attach_extra(net.bridges, spec.id, pid, ifname, &n).map_err(|e| kill_child(io::Error::new(e.kind(), format!("failed to set up container networking: {e}"))))?;
            veths.push(host_if);
            extras.push(n);
        }
        if main_dns || joins {
            let external = plug.leads_out(spec.net.gateway, v6);
            if let Some(name) = net::network_name(spec.net.opts) {
                names.dns.network(spec.net.bridge, name);
            }
            // An IPv6-only network's bridge has no IPv4 address to serve on,
            // and its containers no A records.
            if main_dns && plug.bridge_has_ipv4() && spec.net.gateway != [0; 4] {
                names.dns.serve(spec.net.bridge, spec.net.gateway, external).map_err(|e| kill_child(io::Error::new(e.kind(), format!("dns: {e}"))))?;
            }
            if !plug.no_ipv4 {
                names.dns.register(spec.net.bridge, spec.net.dns_names.iter(), spec.net.ip);
            }
            names.add(spec.net.bridge, spec.net.ip);
            // 127.0.0.11 in the container, when its resolv.conf names it. Not
            // when it names the gateway (the default bridge in the VM): the
            // listener would only hold port 53, and a DNS server in the
            // container could not bind it.
            if nameserver == Some(super::dns::EMBEDDED) {
                std::fs::File::open(format!("/proc/{pid}/ns/net"))
                    .and_then(|ns| names.dns.serve_in(&ns, pid, spec.net.ip, spec.net.bridge, external))
                    .map_err(|e| kill_child(io::Error::new(e.kind(), format!("dns: {e}"))))?;
            }
            if let Some(v) = v6 {
                names.dns.register6(spec.net.bridge, spec.net.dns_names.iter(), spec.net.ip, v.ip);
            }
            names.dns.link(pid, spec.net.bridge, net_opts::values(spec.net.opts, net_opts::LINK));
            // `--dns`: names the network does not know go to these instead.
            names.dns.set_upstream(spec.net.ip, pid, own_servers);
        }
        for n in &extras {
            hosts.join(n);
            net::extra_dns(names.dns, pid, n).map_err(|e| kill_child(io::Error::new(e.kind(), format!("dns: {e}"))))?;
            names.add(n.bridge, n.ip);
        }
        if let Some(group) = net_opts::values(spec.net.opts, net_opts::HOST_LOOPBACK).next() {
            loopback = Some(host_loopback(pid, &cgroup, group).map_err(|e| kill_child(io::Error::new(e.kind(), format!("failed to set up container networking: host loopback: {e}"))))?);
        }
        super::hostopts::apply_sysctls(pid, &host.sysctls).map_err(kill_child)?;
        // SAFETY: one byte to a pipe we own: "your network is ready".
        unsafe { libc::write(go.as_raw_fd(), b"g".as_ptr().cast(), 1) };
    }
    let ([stdin, stdout, stderr], starting) = left_to_start(parent_io, child_io, report).map_err(kill_child)?;
    Ok(Process {
        id: spec.id.to_owned(),
        container: None,
        pid,
        stdout,
        stderr,
        stdin,
        tty: prepared.tty,
        dns_entries: names.started(),
        hosts,
        late_dns,
        veths,
        netns,
        loopback,
        shares_pid_ns,
        teardown: Some(Teardown { base, rootfs, cgroup, remove, kill_rest: shares_pid_ns }),
        starting: Some(starting),
    })
}

fn host_loopback(pid: libc::pid_t, cgroup: &Path, group: &str) -> io::Result<OwnedFd> {
    if group.is_empty() || group == "." || group == ".." || group.contains('/') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{group:?} is not a cgroup name")));
    }
    let dir = cgroup.join(group);
    match fs::create_dir(&dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let path = dir.strip_prefix(CGROUP_ROOT).ok().and_then(Path::to_str).ok_or_else(|| io::Error::other(format!("{} is outside {CGROUP_ROOT}", dir.display())))?;
    let netns = fs::File::open(format!("/proc/{pid}/ns/net"))?;
    super::netlink::install_host_loopback(&netns, &format!("/{path}"), net::HOST_RELAY_PORT)?;
    super::relay::listen_loopback_in(&netns, net::HOST_RELAY_PORT)
}

/// The container's own seccomp profile, compiled for this kernel.
fn custom_filter(host: &super::hostopts::HostOpts) -> io::Result<Option<super::seccomp::Filter>> {
    host.seccomp.as_ref().map(|profile| profile.filter(&sys::kernel_release())).transpose()
}

/// The engine host's /dev/shm for `--ipc host`: in the VM, a tmpfs made
/// there the first time a container asks.
fn host_shm() -> io::Result<()> {
    let shm = Path::new("/dev/shm");
    if !shm.is_dir() {
        fs::create_dir_all(shm)?;
    }
    if !is_mount_point(shm) {
        sys::mount(c"shm", c"/dev/shm", c"tmpfs", libc::MS_NOSUID | libc::MS_NODEV, Some(c"mode=1777"))?;
    }
    Ok(())
}

/// Whether `path` is a directory something is mounted on.
fn is_mount_point(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(path), path.parent().map(fs::metadata)) {
        (Ok(m), Some(Ok(parent))) => m.is_dir() && m.dev() != parent.dev(),
        _ => false,
    }
}

/// After a container's main process exits: when it shared a PID namespace
/// its other processes are still running, holding its output open, and
/// are killed now (cgroup.kill does not wait).
pub fn kill_others(p: &Process) {
    if p.shares_pid_ns
        && let Some(t) = &p.teardown
    {
        let _ = fs::write(t.cgroup.join("cgroup.kill"), "1");
    }
}

/// Where cgroup v2 is mounted, the root `--cgroup-parent` is relative to.
const CGROUP_ROOT: &str = "/sys/fs/cgroup";

/// Makes `--cgroup-parent`'s cgroups, each passing the controllers a
/// container's limits need on to the next.
fn make_cgroup_parent(parent: &str) -> io::Result<()> {
    let enable = |dir: &Path| {
        for c in ["+cpu", "+memory", "+pids", "+cpuset", "+io"] {
            let _ = fs::write(dir.join("cgroup.subtree_control"), c);
        }
    };
    let mut dir = PathBuf::from(CGROUP_ROOT);
    for part in parent.split('/') {
        enable(&dir);
        dir.push(part);
        match fs::create_dir(&dir) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(io::Error::new(e.kind(), format!("cgroup parent {parent}: {e}"))),
            _ => {}
        }
    }
    enable(&dir);
    Ok(())
}

/// Mounts a container's root: its image layers, its init layer, then its
/// writable layer, at `<containers>/<id>/rootfs`. Returns that path.
pub fn mount_rootfs(paths: &Paths, id: &str, image_layers: StrList<'_>) -> io::Result<PathBuf> {
    mount_root(paths, id, image_layers, false)
}

/// [`mount_rootfs`], or if it is only to be read and nothing was written to
/// it yet, without its writable layer: the unmount of one waits until all
/// that is unsaved on its disk, of any container, is written.
fn mount_root(paths: &Paths, id: &str, image_layers: StrList<'_>, only_read: bool) -> io::Result<PathBuf> {
    valid_id(id)?;
    let base = paths.containers.join(id);
    // Relative to the agent's working directory, the layer store.
    let mut lower = String::with_capacity(image_layers.len() * 65);
    let mut seen = Vec::new();
    for digest in image_layers.iter() {
        if !layers::present(&paths.layers, digest) {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("layer {digest} is not unpacked")));
        }
        // An image can hold the same layer twice (often the empty one,
        // sha256:4f4fb700…), and the store keeps it once: overlayfs refuses
        // a directory listed twice, with ELOOP. The layers come top first,
        // and the topmost copy alone gives the same tree, so later ones go.
        if seen.contains(&digest) {
            continue;
        }
        seen.push(digest);
        if !lower.is_empty() {
            lower.push(':');
        }
        lower.push_str(layers::hex(digest)?);
    }
    let init = super::initlayer::ensure(&base, &lower, || layers::unnamed_dirs(&paths.layers, &seen))?;
    let (upper, work, rootfs) = (base.join("upper"), base.join("work"), base.join("rootfs"));
    for d in [&upper, &work, &rootfs] {
        fs::create_dir_all(d)?;
    }
    let lower = match init {
        Some(init) if lower.is_empty() => init.display().to_string(),
        Some(init) => format!("{}:{lower}", init.display()),
        None => lower,
    };
    // overlayfs stacks two directories at least.
    let writable = !only_read || !lower.contains(':') || fs::read_dir(&upper)?.next().is_some();
    super::overlay::mount(&lower, writable.then_some((upper.as_path(), work.as_path())), &rootfs).map_err(|e| io::Error::new(e.kind(), format!("mount {}: {e}", rootfs.display())))?;
    Ok(rootfs)
}

/// Mounts the root of a container that is not running and, in it, what its
/// program would see mounted there, and makes it the working directory: a
/// `docker cp` reaches its volumes as in a running one. For a process in a
/// mount namespace of its own, whose end undoes it all. A tmpfs is left out,
/// as on Docker: what is copied into one would be gone with this process.
pub fn mount_stopped(paths: &Paths, id: &str, image_layers: StrList<'_>, mounts: StrList<'_>) -> io::Result<()> {
    let rootfs = mount_rootfs(paths, id, image_layers)?;
    // Nothing here is anyone's peer, so a bind's propagation says nothing.
    let lines: Vec<String> = mounts.iter().filter(|m| !Entry::parse(m).is_ok_and(|e| e.has("tmpfs"))).map(without_propagation).collect();
    let mounts = parse_mounts(&paths.layers, &mut ImageMounts::new(super::volmount::IMAGES), id, lines.iter().map(String::as_str))?;
    chdir(&sys::cstr(&rootfs)?)?;
    let root = inroot::open_root(Path::new("."))?;
    let image = if mounts.iter().any(|m| m.copy_up) { image_tree() } else { None };
    for m in &mounts {
        apply_mount(root.as_fd(), image.as_ref().map(|f| f.as_fd()), m).map_err(|e| match e {
            MountFailure::Bind(why) => io::Error::other(why),
            MountFailure::Step(e) => io::Error::new(e.kind(), format!("mount /{}: {e}", m.target.to_string_lossy())),
        })?;
    }
    Ok(())
}

/// Whether a new volume among `mounts` has yet to be filled from the image,
/// or seems so: the image may have nothing for it.
pub fn volumes_to_fill(mounts: StrList<'_>) -> bool {
    mounts.iter().filter_map(|m| Entry::parse(m).ok()).filter(|e| e.has("copyup")).any(|e| match e.driver() {
        // Filled apart, it would be gone with the mount made for that.
        Some(("tmpfs", ..)) => false,
        Some(_) if !super::volmount::mounted(e.source).unwrap_or(false) => true,
        _ => unfilled(Path::new(e.source)),
    })
}

/// Fills the new volumes among `mounts` from the image of a container that is
/// not running, as its start would. For a process as [`mount_stopped`] is for.
pub fn fill_volumes(paths: &Paths, id: &str, image_layers: StrList<'_>, mounts: StrList<'_>) -> io::Result<()> {
    if !volumes_to_fill(mounts) {
        return Ok(());
    }
    let rootfs = mount_root(paths, id, image_layers, true)?;
    let filled = (|| {
        let lines: Vec<String> = mounts.iter().filter(|m| Entry::parse(m).is_ok_and(|e| e.has("copyup"))).map(without_propagation).collect();
        let root = inroot::open_root(&rootfs)?;
        for m in parse_mounts(&paths.layers, &mut ImageMounts::new(super::volmount::IMAGES), id, lines.iter().map(String::as_str))? {
            let at = Path::new(std::ffi::OsStr::from_bytes(m.target.to_bytes()));
            if m.dir && let (Some(volume), Ok(from)) = (&m.source, inroot::open(root.as_fd(), at, Last::Exists)) {
                fill_volume(Path::new(std::ffi::OsStr::from_bytes(from.proc_path().to_bytes())), Path::new(std::ffi::OsStr::from_bytes(volume.to_bytes())))?;
            }
        }
        Ok(())
    })();
    // The start mounts it again, and may come before this process is gone.
    sys::umount(&rootfs)?;
    filled
}

/// Why an exec did not start.
#[derive(Debug)]
pub enum ExecFailure {
    /// Its program could not start, in the words runc gives the reason.
    Program(String),
    /// moby refuses it before runc runs, in moby's words.
    Daemon(String),
    Agent(io::Error),
}

impl From<Refusal> for ExecFailure {
    fn from(r: Refusal) -> Self {
        match r {
            Refusal::Runc(why) => ExecFailure::Program(why),
            Refusal::Daemon(why) => ExecFailure::Daemon(why),
        }
    }
}

impl From<io::Error> for ExecFailure {
    fn from(e: io::Error) -> Self {
        ExecFailure::Agent(e)
    }
}

/// Docker's words for an exec that did not start in `container`.
pub fn exec_error(container: &str, why: ExecFailure) -> String {
    match why {
        ExecFailure::Program(why) => format!("OCI runtime exec failed: exec failed: unable to start container process: {why}"),
        ExecFailure::Daemon(why) => why,
        ExecFailure::Agent(e) => format!("exec in {container}: {e}"),
    }
}

/// Starts a process inside a running container: same namespaces, same
/// cgroup. Returns with `starting` set.
pub fn exec(spec: &ExecSpec<'_>, target_pid: libc::pid_t, container_cgroup: &Path) -> Result<Process, ExecFailure> {
    if spec.argv.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "no command to run").into());
    }
    valid_id(spec.exec_id)?;
    // Paused just before this request: the program would start frozen, and
    // the agent, which serves every container, would wait for it.
    if super::cgroup::frozen(container_cgroup) {
        return Err(ExecFailure::Daemon(format!("Container {} {}", spec.container_id, ctrs_proto::PAUSED)));
    }
    let ns = |name: &str| fs::File::open(format!("/proc/{target_pid}/ns/{name}"));
    let target_pid_ns = ns("pid")?;
    let namespaces = [
        (ns("net")?, libc::CLONE_NEWNET),
        (ns("uts")?, libc::CLONE_NEWUTS),
        (ns("ipc")?, libc::CLONE_NEWIPC),
        (ns("cgroup")?, libc::CLONE_NEWCGROUP),
        // Last: entering the mount namespace also moves the root.
        (ns("mnt")?, libc::CLONE_NEWNS),
    ];
    let own_pid_ns = fs::File::open("/proc/self/ns/pid")?;
    let cgroup_fd = fs::File::open(container_cgroup)?;

    let mut prepared = prepare(spec.argv, spec.env, spec.cwd, spec.user, None, spec.flags, spec.caps)?;
    // The container's ulimits and groups apply to its execs too, as with runc.
    let host = super::hostopts::parse(spec.opts)?;
    prepared.profile = custom_filter(&host)?;
    prepared.console_size = host.console;
    prepared.host = HostApplied { rlimits: host.rlimits, groups: host.groups, nodes: Vec::new(), oom_score_adj: host.oom_score_adj };
    let (parent_io, child_io) = stdio(&prepared)?;
    let (report, report_w) = sys::pipe()?;
    prepared.report = Some(report_w);
    let args = CloneArgs {
        flags: CLONE_INTO_CGROUP,
        exit_signal: libc::SIGCHLD as u64,
        cgroup: cgroup_fd.as_raw_fd() as u64,
        ..Default::default()
    };

    // setns(CLONE_NEWPID) only changes where the agent's *children* go, so
    // the exec is cloned straight into the container's PID namespace and
    // stays the agent's direct child. The agent's own namespace is put back
    // right after.
    sys::setns(target_pid_ns.as_raw_fd(), libc::CLONE_NEWPID)?;
    // SAFETY: the clone runs exec_child, which execs or exits.
    let mut cloned = unsafe { sys::clone3(&args) };
    // A container that manages its own cgroups (Docker in Docker, BuildKit)
    // moves its processes into sub-cgroups, after which its own cgroup takes
    // no processes. Join the one its init lives in, as runc does.
    let init_cgroup;
    if cloned.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::ResourceBusy) {
        let rel = fs::read_to_string(format!("/proc/{target_pid}/cgroup")).unwrap_or_default();
        let rel = rel.lines().find_map(|l| l.strip_prefix("0::")).unwrap_or("").trim_start_matches('/').to_owned();
        init_cgroup = fs::File::open(std::path::Path::new("/sys/fs/cgroup").join(&rel));
        match &init_cgroup {
            Ok(fd) => {
                let retry = CloneArgs { cgroup: fd.as_raw_fd() as u64, ..args };
                // SAFETY: as above.
                cloned = unsafe { sys::clone3(&retry) }.map_err(|e| io::Error::new(e.kind(), format!("joining cgroup {rel}: {e}")));
            }
            Err(e) => cloned = Err(io::Error::new(e.kind(), format!("cgroup {rel}: {e}"))),
        }
    }
    if let Ok(0) = cloned {
        exec_child(&prepared, &namespaces, &child_io);
    }
    let restored = sys::setns(own_pid_ns.as_raw_fd(), libc::CLONE_NEWPID);
    drop(prepared.report.take());
    let pid = cloned?;
    restored?;
    drop(cgroup_fd);
    let ([stdin, stdout, stderr], starting) = left_to_start(parent_io, child_io, report).inspect_err(|_| {
        // SAFETY: killing the child we just cloned.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    })?;
    Ok(Process {
        id: spec.exec_id.to_owned(),
        container: Some(spec.container_id.to_owned()),
        pid,
        stdout,
        stderr,
        stdin,
        tty: prepared.tty,
        dns_entries: Vec::new(),
        hosts: Hosts::default(),
        late_dns: None,
        veths: Vec::new(),
        netns: 0,
        loopback: None,
        shares_pid_ns: false,
        teardown: None,
        starting: Some(starting),
    })
}

/// A container's cgroup; None for an exec.
pub fn cgroup(p: &Process) -> Option<&Path> {
    p.teardown.as_ref().map(|t| t.cgroup.as_path())
}

/// Has the container's files stay when it exits, as without `--rm`.
pub fn keep(p: &mut Process) {
    if let Some(t) = &mut p.teardown {
        t.remove = false;
    }
}

/// Whether the container's files go when it exits (`--rm`), with no
/// `Remove` to follow.
pub fn removed_on_exit(p: &Process) -> bool {
    p.teardown.as_ref().is_some_and(|t| t.remove)
}

/// Whether the container's processes were killed for memory. Read before
/// `teardown`, which removes the cgroup.
pub fn oom_killed(p: &Process) -> bool {
    p.teardown.as_ref().is_some_and(|t| super::cgroup::oom_killed(&t.cgroup))
}

/// `netns_shared`: another live process still uses the container's network
/// namespace (a container started with `--network container:`). Only then
/// are its veths deleted here, or they would live on with that namespace
/// and keep its address. Otherwise the next container to be plugged in
/// deletes them (see `net::retire`). `delete` gets the directory of a
/// container that goes with its exit.
pub fn teardown(p: &Process, netns_shared: bool, delete: impl FnOnce(&Path)) {
    if netns_shared {
        for v in &p.veths {
            let _ = net::detach(v);
        }
    } else {
        net::retire(&p.veths);
    }
    if let Some(t) = &p.teardown {
        undo_now(t);
        if t.remove {
            delete(&t.base);
        }
    }
}

fn netns_inode(f: &fs::File) -> u64 {
    use std::os::unix::fs::MetadataExt;
    f.metadata().map_or(0, |m| m.ino())
}

/// Removes a cgroup and every cgroup below it, deepest first. They are
/// empty once the container's processes are gone; rmdir is all it takes.
fn remove_cgroup(dir: &std::path::Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                remove_cgroup(&e.path());
            }
        }
    }
    let _ = fs::remove_dir(dir);
}

fn undo_now(t: &Teardown) {
    let run = t.base.file_name().map(|id| PathBuf::from("/run/ctrs").join(id));
    let shm = run.as_ref().map(|run| run.join("shm"));
    sys::umount_apart(&[Some(t.rootfs.as_path()), shm.as_deref()].into_iter().flatten().collect::<Vec<_>>());
    if let Some(run) = &run {
        remove_run_dir(run);
    }
    if t.kill_rest {
        kill_cgroup(&t.cgroup);
    }
    remove_cgroup(&t.cgroup);
}

/// Deletes a container's runtime files, unmounting a shareable /dev/shm
/// first if it still is mounted: its files belong to the containers that joined it, not to this
/// delete.
fn remove_run_dir(dir: &Path) {
    let _ = sys::umount_lazy(&dir.join("shm"));
    let _ = fs::remove_dir_all(dir);
}

/// Where volumes live: `<name>/_data` under it.
pub const VOLUMES: &str = "/var/lib/ctrs/volumes";

/// Deletes the volume `name` under `volumes`: [`Trash::remove_volume`]. An
/// error comes with the name of the volume that what is left is now, empty
/// if that is where it was.
pub fn remove_volume(volumes: &str, name: &str, trash: &mut Trash) -> Result<bool, (io::Error, String)> {
    valid_volume(name).map_err(|e| (e, String::new()))?;
    let dir = Path::new(volumes).join(name);
    volume_unmounted(&dir).and_then(|()| trash.remove_volume(name, &dir)).map_err(|e| (e, super::trash::set_aside(&dir, &dir).unwrap_or_default()))
}

fn valid_volume(name: &str) -> io::Result<()> {
    // Docker's rule for volume names: [a-zA-Z0-9][a-zA-Z0-9_.-]*
    let valid = name.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b));
    if !valid {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a volume name"));
    }
    Ok(())
}

/// Leaves nothing mounted in the way of the deletion of the volume whose
/// directory is `dir`. An error leaves all of it.
fn volume_unmounted(dir: &Path) -> io::Result<()> {
    // An NFS export or a host folder mounted there is not the volume's
    // to delete: unmount it first, and keep everything if that fails.
    let data = dir.join("_data").display().to_string();
    if !super::volmount::release(&data) {
        return Err(io::Error::new(io::ErrorKind::ResourceBusy, format!("{data} is still mounted; nothing was deleted")));
    }
    Ok(())
}

pub fn remove(paths: &Paths, id: &str, trash: &mut Trash) {
    if valid_id(id).is_ok() {
        let base = paths.containers.join(id);
        sys::umount_apart(&[&base.join("rootfs")]);
        let _ = trash.remove(&base);
    }
}

/// Linux host: what a previous agent that died without cleaning up (killed,
/// or its machine's daemon killed with it) left of this data directory's
/// containers under `cgroup`: their processes are killed, their mounts,
/// runtime files and cgroups removed, and a veth something else kept alive
/// deleted. Only containers of this data directory are touched: the
/// cgroup and the network namespace may hold another engine's too. The
/// image mounts are all unmounted: one agent runs per host, and it holds
/// them for its own containers only.
pub fn sweep(paths: &Paths, cgroup: &std::path::Path) {
    ImageMounts::new(super::volmount::IMAGES).release_all();
    let Ok(entries) = fs::read_dir(&paths.containers) else { return };
    let ids: Vec<String> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|id| valid_id(id).is_ok() && id.len() >= 12).collect();
    for id in &ids {
        let cg = cgroup.join(id);
        if !cg.is_dir() {
            continue;
        }
        kill_cgroup(&cg);
        let _ = sys::umount_lazy(&paths.containers.join(id).join("rootfs"));
        remove_run_dir(&PathBuf::from("/run/ctrs").join(id));
        remove_cgroup(&cg);
    }
    // Host-side veths are kv<9 characters of the id><4 hex digits>.
    let Ok(links) = fs::read_dir("/sys/class/net") else { return };
    for link in links.flatten() {
        let Ok(name) = link.file_name().into_string() else { continue };
        let ours = name.strip_prefix("kv").and_then(|rest| rest.get(..9)).is_some_and(|p| ids.iter().any(|id| id.starts_with(p)));
        if ours {
            let _ = net::detach(&name);
        }
    }
}

/// Kills every process in a cgroup and below it, and waits (briefly) until
/// it is empty.
fn kill_cgroup(dir: &std::path::Path) {
    // cgroup.kill is Linux 5.14+; before it, each process, deepest first.
    if fs::write(dir.join("cgroup.kill"), "1").is_err() {
        fn each(dir: &std::path::Path) {
            if let Ok(entries) = fs::read_dir(dir) {
                for e in entries.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())) {
                    each(&e.path());
                }
            }
            for pid in fs::read_to_string(dir.join("cgroup.procs")).unwrap_or_default().lines().filter_map(|l| l.parse::<libc::pid_t>().ok()) {
                // SAFETY: SIGKILL to a process of a container cgroup we own.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
        each(dir);
    }
    for _ in 0..300 {
        if fs::read_to_string(dir.join("cgroup.events")).map_or(true, |e| e.lines().any(|l| l == "populated 0")) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Deletes every container directory not in `keep` and not in `running`.
pub fn retain(paths: &Paths, keep: StrList<'_>, running: &[&str], trash: &mut Trash) {
    let Ok(entries) = fs::read_dir(&paths.containers) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !keep.iter().any(|k| k == name) && !running.contains(&name) {
            remove(paths, name, trash);
        }
    }
}

fn valid_id(id: &str) -> io::Result<()> {
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad id"));
    }
    Ok(())
}

fn prepare(argv: StrList<'_>, env: StrList<'_>, cwd: &str, user: &str, hostname: Option<&str>, flags: u32, caps: u64) -> io::Result<Prepared> {
    let c = |s: &str| CString::new(s).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "argument contains NUL"));
    let argv = argv.iter().map(c).collect::<io::Result<Vec<_>>>()?;
    let mut envp = env.iter().map(c).collect::<io::Result<Vec<_>>>()?;
    let path = env.iter().find_map(|e| e.strip_prefix("PATH=")).unwrap_or(DEFAULT_PATH);
    if !env.iter().any(|e| e.starts_with("PATH=")) {
        envp.push(c(&format!("PATH={DEFAULT_PATH}"))?);
    }
    if let Some(h) = hostname
        && !env.iter().any(|e| e.starts_with("HOSTNAME="))
    {
        envp.push(c(&format!("HOSTNAME={h}"))?);
    }
    let tty = flags & run_flags::TTY != 0;
    if tty && !env.iter().any(|e| e.starts_with("TERM=")) {
        envp.push(c("TERM=xterm")?);
    }
    Ok(Prepared {
        argv,
        envp,
        path_dirs: path.split(':').filter(|d| !d.is_empty()).map(|d| d.as_bytes().to_vec()).collect(),
        hostname: hostname.map(|h| h.as_bytes().to_vec()),
        domainname: None,
        net_join: None,
        ipc_join: None,
        uts_host: false,
        etc_files: Vec::new(),
        mounts: Vec::new(),
        net_ready: None,
        cwd: c(if cwd.is_empty() { "/" } else { cwd })?,
        user: user.to_owned(),
        net_none: flags & run_flags::NET_NONE != 0,
        tty,
        console_size: None,
        stdin: flags & run_flags::STDIN != 0,
        privileged: flags & run_flags::PRIVILEGED != 0,
        caps: if caps == 0 { default_caps() } else { caps },
        seccomp: flags & (run_flags::PRIVILEGED | run_flags::NO_SECCOMP) == 0,
        profile: None,
        no_new_privs: flags & run_flags::NO_NEW_PRIVS != 0,
        readonly_rootfs: flags & run_flags::READONLY_ROOTFS != 0,
        system_paths: None,
        writable_cgroups: false,
        cgroupns_host: false,
        shm: Shm::Own(64 << 20),
        init: flags & run_flags::INIT != 0,
        host: HostApplied::default(),
        report: None,
    })
}

/// Writes the container's /etc/hosts, /etc/resolv.conf and /etc/hostname
/// beside its writable layer; the child binds them over the image's files.
fn write_etc_files(spec: &RunSpec<'_>, base: &std::path::Path, upstream: &[[u8; 4]], embedded: Option<[u8; 4]>, host: Option<&super::transport::HostDns>) -> io::Result<Vec<(CString, CString)>> {
    fs::create_dir_all(base)?;
    // `--network container:<id>` shares that container's files, as Docker does.
    if let Some(target) = net_opts::values(spec.net.opts, net_opts::NETNS).next() {
        valid_id(target)?;
        let theirs = PathBuf::from("/run/ctrs").join(target);
        let mut out = Vec::new();
        for name in ["hosts", "resolv.conf", "hostname"] {
            let src = theirs.join(name);
            fs::metadata(&src).map_err(|e| io::Error::new(e.kind(), format!("network container {target}: {name}: {e}")))?;
            out.push((sys::cstr(&src)?, CString::new(format!("etc/{name}")).expect("no NUL")));
        }
        return Ok(out);
    }
    let on_host_network = host.is_some() && spec.flags & run_flags::NET_HOST != 0;
    let host_addr = net::ip_str(net::HOST_ADDR);
    // Like Docker, the host's own file for a container on its network that
    // names no hosts itself.
    let hosts_file = || sys::read_text("/etc/hosts").ok().filter(|_| on_host_network && spec.net.extra_hosts.iter().all(|l| l.starts_with(&host_addr)));
    let mut hosts = hosts_file().unwrap_or_else(|| "127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n".to_owned());
    if !hosts.ends_with('\n') {
        hosts.push('\n');
    }
    // On a Linux host there is no loopback redirect; host.docker.internal
    // points at the bridge gateway, like Docker's host-gateway, so it reaches
    // host services on 0.0.0.0 but not ones bound only to 127.0.0.1. On the
    // host's own network it is the machine itself.
    let gateway = net::ip_str(if on_host_network { [127, 0, 0, 1] } else { spec.net.gateway });
    let map_host = on_host_network || super::transport::is_host_process() && spec.net.gateway != [0; 4];
    // Ahead of the container's own name, which one of these may be: as with
    // Docker, the first line that has a name counts.
    for line in spec.net.extra_hosts.iter() {
        if map_host {
            hosts.push_str(&line.replace(&host_addr, &gateway));
        } else {
            hosts.push_str(line);
        }
        hosts.push('\n');
    }
    hosts.push_str(&own_hosts(&own_names(spec), &spec.net));
    let resolv = resolv_conf(spec, upstream, embedded, host);
    let files = [("hosts", hosts), ("resolv.conf", resolv), ("hostname", format!("{}\n", spec.hostname))];
    let mut out = Vec::with_capacity(files.len());
    for (name, text) in files {
        let src = base.join(name);
        fs::write(&src, text)?;
        out.push((sys::cstr(&src)?, CString::new(format!("etc/{name}")).expect("no NUL")));
    }
    Ok(out)
}

/// What /etc/hosts calls the container itself: its full name, and that up to
/// the first dot.
fn own_names(spec: &RunSpec<'_>) -> String {
    let mut names = spec.hostname.to_owned();
    if let Some(d) = net_opts::values(spec.net.opts, net_opts::DOMAINNAME).next().filter(|d| !d.is_empty()) {
        names = format!("{names}.{d}");
    }
    let short = names.split_once('.').map(|(short, _)| format!(" {short}"));
    names + &short.unwrap_or_default()
}

/// The lines of /etc/hosts for the container's addresses on one network.
fn own_hosts(names: &str, n: &ctrs_proto::NetSpec<'_>) -> String {
    let mut lines = String::new();
    if n.ip == [0; 4] {
        return lines;
    }
    // On an IPv6-only network the IPv4 address is ctrs's own name for it.
    if !net::Plug::from_opts(n.opts).no_ipv4 {
        lines.push_str(&format!("{}\t{names}\n", net::ip_str(n.ip)));
    }
    if let Some(v) = net::Ip6::from_opts(n.opts) {
        lines.push_str(&format!("{}\t{names}\n", net::ip6_str(v.ip)));
    }
    lines
}

/// The container's /etc/hosts, for the networks it joins and leaves. A line
/// that the container changed is its own.
#[derive(Debug, Default)]
pub struct Hosts {
    file: PathBuf,
    names: String,
    /// The lines written for each of its networks, by its bridge.
    lines: Vec<(String, String)>,
}

impl Hosts {
    fn new(spec: &RunSpec<'_>, dir: &Path) -> Hosts {
        let names = own_names(spec);
        Hosts { file: dir.join("hosts"), lines: vec![(spec.net.bridge.to_owned(), own_hosts(&names, &spec.net))], names }
    }

    /// Names the container by its addresses on one more network.
    pub fn join(&mut self, n: &ctrs_proto::NetSpec<'_>) {
        let lines = own_hosts(&self.names, n);
        // In place, as the container has the file mounted.
        if let Err(e) = fs::OpenOptions::new().append(true).open(&self.file).and_then(|mut f| f.write_all(lines.as_bytes())) {
            eprintln!("ctrs-init: {}: {e}", self.file.display());
        }
        self.lines.push((n.bridge.to_owned(), lines));
    }

    /// Takes back what was written for the network at `bridge`.
    pub fn leave(&mut self, bridge: &str) {
        let Some(i) = self.lines.iter().position(|(b, _)| b == bridge) else { return };
        let (_, gone) = self.lines.remove(i);
        let kept = fs::read(&self.file).map(|text| {
            text.split_inclusive(|b| *b == b'\n').filter(|l| !gone.as_bytes().split_inclusive(|b| *b == b'\n').any(|g| g == *l)).collect::<Vec<_>>().concat()
        });
        if let Err(e) = kept.and_then(|text| fs::write(&self.file, text)) {
            eprintln!("ctrs-init: {}: {e}", self.file.display());
        }
    }

    /// Gives each line whose first name is `name` the address `ip`, as moby's
    /// `etchosts.Update` does, whoever wrote it.
    pub fn readdress(&mut self, name: &str, ip: [u8; 4]) {
        let done = fs::read(&self.file).and_then(|text| {
            let line = |l: &[u8]| -> Vec<u8> {
                match l.iter().position(|b| *b == b'\t') {
                    Some(tab) if l[tab + 1..].split(u8::is_ascii_whitespace).next() == Some(name.as_bytes()) => [net::ip_str(ip).as_bytes(), &l[tab..]].concat(),
                    _ => l.to_vec(),
                }
            };
            let new = text.split_inclusive(|b| *b == b'\n').map(line).collect::<Vec<_>>().concat();
            if new == text {
                return Ok(());
            }
            // Never empty, for whoever reads it now.
            let mut file = fs::OpenOptions::new().write(true).open(&self.file)?;
            file.write_all(&new)?;
            file.set_len(new.len() as u64)
        });
        if let Err(e) = done {
            eprintln!("ctrs-init: {}: {e}", self.file.display());
        }
    }
}

/// A container on no user network has the host's nameservers. The names on
/// the first one that it is connected to are found at 127.0.0.11 alone, so
/// its resolv.conf changes then, as with Docker, and stays so.
#[derive(Debug)]
pub struct LateDns {
    file: PathBuf,
    /// The file as it was made. One that the container changed is its own.
    given: String,
    resolv: String,
    /// Its `--dns` servers.
    servers: Vec<[u8; 4]>,
    /// The bridge and address of its first network, and whether that leads
    /// out of this machine.
    first: Option<(String, [u8; 4], bool)>,
}

impl LateDns {
    /// The container `pid` was connected to a user network as `ip`.
    pub fn joined(self, dns: &mut super::dns::Dns, pid: libc::pid_t, ip: [u8; 4]) -> io::Result<()> {
        if let Some((bridge, ip, external)) = &self.first {
            dns.serve_in(&fs::File::open(format!("/proc/{pid}/ns/net"))?, pid, *ip, bridge, *external)?;
        }
        dns.set_upstream(ip, pid, self.servers);
        if fs::read(&self.file)? == self.given.as_bytes() {
            fs::write(&self.file, self.resolv)?;
        }
        Ok(())
    }

    /// The container left the network at `bridge`.
    pub fn left(&mut self, bridge: &str) {
        self.first.take_if(|(b, ..)| b == bridge);
    }
}

/// The container's resolv.conf. On a user-defined network the embedded DNS
/// at 127.0.0.11 is the only nameserver, as with Docker (it forwards to
/// `--dns` servers); elsewhere `--dns` servers replace the VM's.
/// `--dns-search` and `--dns-option` apply either way.
/// Whether the container's DNS goes to the agent's resolver (127.0.0.11):
/// on a user network, as Docker's embedded DNS; and on the default bridge
/// when the host's resolver is one of its own addresses (net::local_resolver)
/// or, in the VM (`relay`), so that lookups the Mac's gateway resolver fails
/// can go through the host (dns.rs), unless the container names its own
/// servers (`--dns`).
fn embedded_dns(spec: &RunSpec<'_>, upstream: &[[u8; 4]], relay: bool) -> bool {
    if spec.flags & run_flags::DNS_GATEWAY != 0 {
        return true;
    }
    let bridged = !spec.net.bridge.is_empty()
        && spec.flags & (run_flags::NET_HOST | run_flags::NET_NONE) == 0
        && net_opts::values(spec.net.opts, net_opts::NETNS).next().is_none();
    bridged && net_opts::values(spec.net.opts, net_opts::NAMESERVER).next().is_none() && (relay || net::local_resolver(upstream))
}

/// The address a container that uses the agent's resolver names in its
/// resolv.conf: 127.0.0.11 on a user network, as Docker's embedded DNS;
/// on the default bridge in the VM, the bridge's gateway, where the agent
/// answers too. Not a loopback address there, because what runs builds
/// in a container takes loopback nameservers out of the copy it gives
/// each step and puts Google's in their place (BuildKit does, for every
/// step that isn't `--network=host`): those steps would ask 8.8.8.8, not
/// the Mac's resolver, and VPN and company names would stop resolving.
fn embedded_address(spec: &RunSpec<'_>, relay: bool) -> [u8; 4] {
    if relay && spec.flags & run_flags::DNS_GATEWAY == 0 && spec.net.gateway != [0; 4] { spec.net.gateway } else { super::dns::EMBEDDED }
}

fn resolv_conf(spec: &RunSpec<'_>, upstream: &[[u8; 4]], embedded: Option<[u8; 4]>, host: Option<&super::transport::HostDns>) -> String {
    let named = |opt| net_opts::values(spec.net.opts, opt).collect::<Vec<_>>();
    let (servers, options) = (named(net_opts::NAMESERVER), named(net_opts::OPTION));
    // `--dns-search .` means no search domains.
    let search = Some(named(net_opts::SEARCH)).filter(|s| !s.is_empty()).map(|s| s.into_iter().filter(|s| *s != ".").collect::<Vec<_>>());
    if let (Some(host), true) = (host, spec.flags & run_flags::NET_HOST != 0) {
        return host.on_host_network(&servers, search.as_deref(), &options);
    }
    let (host_search, host_options) = host.map_or((&[][..], &[][..]), |h| h.inherited());
    let servers: Vec<String> = match embedded {
        Some(ns) => vec![net::ip_str(ns)],
        None if !servers.is_empty() => servers.iter().map(|s| (*s).to_owned()).collect(),
        // The VM has no lease yet; a public resolver beats none.
        None if upstream.is_empty() => vec!["1.1.1.1".to_owned()],
        None => upstream.iter().map(|d| net::ip_str(*d)).collect(),
    };
    let servers: Vec<&str> = servers.iter().map(String::as_str).collect();
    let mut options = if options.is_empty() { host_options.iter().map(String::as_str).collect() } else { options };
    let inherits = search.is_none() && !host_search.is_empty();
    // As Docker does: another container's name is looked up as it is, before
    // the search domains of the host are tried.
    if inherits && embedded.is_some() && !options.iter().any(|o| o.starts_with("ndots:")) {
        options.push("ndots:0");
    }
    let search = search.unwrap_or_else(|| host_search.iter().map(String::as_str).collect());
    super::transport::resolv_conf(&servers, &search, &options)
}

/// One mount, resolved before clone.
struct Mount {
    /// A guest path, or None for a tmpfs.
    source: Option<CString>,
    /// Relative to the container root (the child mounts before pivot_root).
    target: CString,
    ro: bool,
    /// How a read-only bind treats the mounts under it.
    ro_kind: ReadOnly,
    dir: bool,
    /// Fill an empty volume from the image's files at the target, as
    /// Docker does the first time a volume is used.
    copy_up: bool,
    /// tmpfs options (`size=64m,mode=1777`).
    tmpfs_opts: Option<CString>,
    /// tmpfs mount flags (`noexec`, `nosuid`, `nodev`, `ro`).
    tmpfs_flags: libc::c_ulong,
    /// The mounts under the source come along (Docker's default; not with
    /// `bind-recursive=disabled`).
    recursive: bool,
    propagation: Propagation,
    /// A detached copy of the source made in the agent's namespace, which
    /// the child attaches: for shared and slave binds, so it stays a peer
    /// of the source's mount when the child makes its own copy private,
    /// and for a volume subpath, found where the agent sees the volume.
    tree: Option<OwnedFd>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadOnly {
    /// The bind and every mount under it, where the kernel can (Docker 25+).
    Recursive,
    /// Only the bind (`bind-recursive=writable`).
    TopOnly,
    /// Every mount under it too, or fail (`bind-recursive=readonly`).
    ForceRecursive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Propagation {
    Private,
    Shared,
    Slave,
}

impl Propagation {
    fn flags(self) -> libc::c_ulong {
        match self {
            Propagation::Private => libc::MS_PRIVATE,
            Propagation::Shared => libc::MS_SHARED,
            Propagation::Slave => libc::MS_SLAVE,
        }
    }
}

/// One `mounts` entry, as the daemon wrote it.
struct Entry<'a> {
    source: &'a str,
    /// Relative to the container root.
    target: CString,
    flags: Vec<&'a str>,
    /// The fields after the flags: the kind's own.
    tail: Vec<&'a str>,
}

impl<'a> Entry<'a> {
    fn parse(m: &'a str) -> io::Result<Self> {
        let mut parts = m.split('\t');
        let (Some(source), Some(target)) = (parts.next(), parts.next()) else {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("bad mount {m}")));
        };
        if !target.starts_with('/') || target.split('/').any(|c| c == "..") {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("bad mount target {target}")));
        }
        let rel = target.trim_start_matches('/');
        Ok(Entry {
            source,
            target: CString::new(if rel.is_empty() { "." } else { rel })?,
            flags: parts.next().unwrap_or("").split(',').filter(|f| !f.is_empty()).collect(),
            tail: parts.collect(),
        })
    }

    fn has(&self, flag: &str) -> bool {
        self.flags.contains(&flag)
    }

    /// The image's layer digests, the bottom first, and the subpath of it to mount
    /// instead of all of it: an image mount (`--mount type=image`).
    fn image(&self) -> Option<(&'a str, Option<&'a str>)> {
        self.has("image").then(|| (self.tail.first().copied().unwrap_or_default(), self.tail.get(1).copied().filter(|s| !s.is_empty())))
    }

    /// A volume with driver options: the filesystem, the device, mount(2)'s
    /// flags in hex and its data, all to mount at the source first.
    fn driver(&self) -> Option<(&'a str, &'a str, &'a str, &'a str)> {
        let kind = self.tail.first().copied().filter(|k| !k.is_empty())?;
        Some((kind, self.tail.get(1).copied()?, self.tail.get(2).copied()?, self.tail.get(3).copied().unwrap_or("")))
    }

    /// A subpath of the source to mount instead of all of it: after a
    /// driver's fields, or an image's layers.
    fn subpath(&self) -> Option<&'a str> {
        let at = if self.has("image") { 1 } else { 4 };
        self.tail.get(at).copied().filter(|s| !s.is_empty())
    }
}

/// `source\ttarget\tflags` entries. Flags: `ro` (with `ro-nonrec` or
/// `ro-rec`), `create` (make the source directory), `copyup`, `nonrec`, a
/// propagation (`rprivate`, `rshared`, `rslave` and their non-recursive
/// forms), `tmpfs` (source ignored) and tmpfs options and flags (`noexec`,
/// `exec`, `nosuid`, …; later ones win), and `image` (the source is where
/// the image's layers are stacked read-only, the field after the flags
/// being their digests). A volume with driver options adds
/// `\ttype\tdevice\tflags(hex)\tdata`, and is mounted at its source
/// first; after those (empty without a driver) may come a subpath of the
/// volume to mount instead of all of it, as an image may have after its
/// layers.
fn parse_mounts<'a>(layer_store: &Path, image_mounts: &mut ImageMounts, id: &str, list: impl Iterator<Item = &'a str>) -> io::Result<Vec<Mount>> {
    let mut out = Vec::new();
    for m in list {
        let e = Entry::parse(m)?;
        let (src, flags) = (e.source, &e.flags);
        let ro = e.has("ro");
        if e.has("tmpfs") {
            let opts: Vec<&str> = flags.iter().copied().filter(|f| f.contains('=')).collect();
            let opts = if opts.is_empty() { "mode=1777".to_owned() } else { opts.join(",") };
            let tmpfs_flags = tmpfs_flags(flags);
            let ro = tmpfs_flags & libc::MS_RDONLY != 0;
            out.push(Mount {
                source: None,
                target: e.target,
                ro,
                ro_kind: ReadOnly::Recursive,
                dir: true,
                copy_up: false,
                tmpfs_opts: Some(CString::new(opts)?),
                tmpfs_flags,
                recursive: true,
                propagation: Propagation::Private,
                tree: None,
            });
            continue;
        }
        refresh_mac_path(src);
        // A missing source becomes a directory, as Docker does; one that is
        // there already (a file such as /etc/hostname, too) is used as it is.
        if e.has("create") && fs::symlink_metadata(src).is_err() {
            fs::create_dir_all(src)?;
        }
        if let Some((digests, _)) = e.image() {
            image_mounts.mount(id, layer_store, src, digests)?;
        } else if let Some((kind, device, mflags, data)) = e.driver() {
            super::volmount::ensure(src, kind, device, mflags, data)?;
        }
        let subpath = e.subpath();
        let meta = fs::metadata(src).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => io::Error::new(e.kind(), format!("invalid mount config for type \"bind\": bind source path does not exist: {src}")),
            _ => io::Error::new(e.kind(), format!("mount source {src}: {e}")),
        })?;
        let propagation = match flags.iter().rev().find(|f| PROPAGATIONS.contains(f)).copied() {
            Some("rshared" | "shared") => Propagation::Shared,
            Some("rslave" | "slave") => Propagation::Slave,
            _ => Propagation::Private,
        };
        let recursive = !flags.contains(&"nonrec");
        let source = sys::cstr(src)?;
        if propagation != Propagation::Private {
            check_shared(&source, propagation)?;
        }
        let (dir, tree) = match subpath {
            Some(sub) => {
                // Looked up inside the volume or image, so its links cannot lead out.
                let root = inroot::open_root(Path::new(src))?;
                let found = inroot::open(root.as_fd(), Path::new(sub), Last::Exists)
                    .map_err(|e| io::Error::new(e.kind(), format!("cannot access path {src}/{sub}: lstat {src}/{sub}: {}", super::hostopts::errno_text(&e))))?;
                let dir = fs::metadata(Path::new(std::ffi::OsStr::from_bytes(found.proc_path().as_bytes()))).is_ok_and(|m| m.is_dir());
                (dir, Some(clone_tree(Some(found.fd.as_fd()), c"", recursive)?))
            }
            None if propagation != Propagation::Private => (meta.is_dir(), Some(clone_tree(None, &source, recursive)?)),
            None => (meta.is_dir(), None),
        };
        let ro_kind = if e.has("ro-nonrec") {
            ReadOnly::TopOnly
        } else if e.has("ro-rec") {
            ReadOnly::ForceRecursive
        } else {
            ReadOnly::Recursive
        };
        let copy_up = e.has("copyup");
        out.push(Mount { source: Some(source), target: e.target, ro, ro_kind, dir, copy_up, tmpfs_opts: None, tmpfs_flags: 0, recursive, propagation, tree });
    }
    // Parents before what's under them, as Docker sorts mounts: the CLI sends
    // `-v` in no set order, and `/app/node_modules` mounted before `/app`
    // would be hidden by it. The sort is stable, so equal depths keep theirs.
    out.sort_by_key(|m| depth(&m.target));
    Ok(out)
}

/// Has the guest look up again, on the Mac, each name on the way to a bind
/// source on the Mac's share, the source's own included, so the bind
/// attaches what the Mac has there now.
///
/// The guest keeps a looked-up name for the server's 1 s entry timeout, and
/// a Mac change notification never drops a directory's entry. A source the
/// Mac had deleted or renamed and then made again within that second still
/// resolved to the old directory, so the container saw the deleted one, or
/// read and wrote the renamed one. A lookup with create intent
/// (LOOKUP_EXCL) always asks a FUSE server again and drops an entry whose
/// node changed. linkat(2) from another mount makes that lookup and never
/// creates: it fails with EEXIST when the name is there and with EXDEV when
/// it is not, and the walk stops at the first name that is not there.
fn refresh_mac_path(src: &str) {
    let Some(rest) = src.strip_prefix(super::MAC_SHARE).filter(|r| r.starts_with('/')) else { return };
    let mut name = String::with_capacity(src.len());
    name.push_str(super::MAC_SHARE);
    for part in rest.split('/').filter(|p| !p.is_empty()) {
        name.push('/');
        name.push_str(part);
        let Ok(path) = CString::new(name.as_str()) else { return };
        // SAFETY: valid NUL-terminated paths; "/" is on the VM's root mount, never the share.
        let linked = unsafe { libc::linkat(libc::AT_FDCWD, c"/".as_ptr(), libc::AT_FDCWD, path.as_ptr(), 0) };
        if linked == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::EEXIST) {
            return;
        }
    }
}

const PROPAGATIONS: [&str; 6] = ["rprivate", "private", "rshared", "shared", "rslave", "slave"];

/// A `mounts` line without its propagation flags.
fn without_propagation(line: &str) -> String {
    let mut fields: Vec<String> = line.split('\t').map(str::to_owned).collect();
    if let Some(flags) = fields.get_mut(2) {
        *flags = flags.split(',').filter(|f| !PROPAGATIONS.contains(f)).collect::<Vec<_>>().join(",");
    }
    fields.join("\t")
}

/// Docker's check before a shared or slave bind: the source must be on a
/// shared mount (or a slave one, for `slave`), or there is nothing to
/// propagate with.
fn check_shared(source: &CStr, propagation: Propagation) -> io::Result<()> {
    let path = Path::new(std::ffi::OsStr::from_bytes(source.to_bytes()));
    let (mount_point, fields) = mount_of(path)?;
    let shared = fields.iter().any(|f| f.starts_with("shared:"));
    let slave = fields.iter().any(|f| f.starts_with("master:"));
    if !shared && !(propagation == Propagation::Slave && slave) {
        let what = if propagation == Propagation::Shared { "a shared" } else { "a shared or slave" };
        return Err(io::Error::other(format!("path {} is mounted on {} but it is not {what} mount", path.display(), mount_point)));
    }
    Ok(())
}

/// A detached copy of the mount tree at `path` (relative to `dir`, or the
/// object `dir` itself with an empty path), as a bind would make it. A copy
/// of a shared mount stays in its peer group.
fn clone_tree(dir: Option<BorrowedFd<'_>>, path: &CStr, recursive: bool) -> io::Result<OwnedFd> {
    const OPEN_TREE_CLONE: libc::c_uint = 1;
    let mut flags = OPEN_TREE_CLONE | libc::O_CLOEXEC as libc::c_uint;
    if recursive {
        flags |= libc::AT_RECURSIVE as libc::c_uint;
    }
    if dir.is_some() && path.is_empty() {
        flags |= libc::AT_EMPTY_PATH as libc::c_uint;
    }
    let dirfd = dir.map_or(libc::AT_FDCWD, |d| d.as_raw_fd());
    // SAFETY: a valid descriptor (or AT_FDCWD) and NUL-terminated path; the
    // result is a new descriptor or -1.
    let fd = unsafe { libc::syscall(libc::SYS_open_tree, dirfd, path.as_ptr(), flags) };
    if fd < 0 {
        let e = io::Error::last_os_error();
        return Err(io::Error::new(e.kind(), format!("bind {}: {e}", path.to_string_lossy())));
    }
    // SAFETY: a descriptor the kernel just returned, owned only here.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

/// The mount `path` is on, from /proc/self/mountinfo: its mount point and
/// its optional fields (`shared:N`, `master:N`).
pub(super) fn mount_of(path: &Path) -> io::Result<(String, Vec<String>)> {
    let real = fs::canonicalize(path)?;
    // Compared as told where it isn't UTF-8: this mount, not one above it, counts.
    let real = Path::new(&*real.to_string_lossy()).to_owned();
    let info = sys::read_text("/proc/self/mountinfo")?;
    let mut best: Option<(String, Vec<String>)> = None;
    for line in info.lines() {
        let f: Vec<&str> = line.split(' ').collect();
        let Some(sep) = f.iter().position(|x| *x == "-") else { continue };
        let Some(point) = f.get(4) else { continue };
        let point = point.replace("\\040", " ");
        let within = real.starts_with(&point);
        if within && best.as_ref().is_none_or(|(b, _)| point.len() >= b.len()) {
            best = Some((point, f[6..sep].iter().map(|s| (*s).to_owned()).collect()));
        }
    }
    best.ok_or_else(|| io::Error::other(format!("no mount holds {}", path.display())))
}

/// How deep a mount target is: `.` is 0, `app` 1, `app/node_modules` 2.
fn depth(target: &CStr) -> usize {
    let t = target.to_bytes();
    if t == b"." { 0 } else { t.split(|&b| b == b'/').filter(|c| !c.is_empty()).count() }
}

/// A tmpfs's mount flags from its flag words, in order, so `exec` after
/// Docker's default `noexec` wins.
fn tmpfs_flags(words: &[&str]) -> libc::c_ulong {
    let mut f = 0;
    for w in words {
        match *w {
            "ro" => f |= libc::MS_RDONLY,
            "rw" => f &= !libc::MS_RDONLY,
            "noexec" => f |= libc::MS_NOEXEC,
            "exec" => f &= !libc::MS_NOEXEC,
            "nosuid" => f |= libc::MS_NOSUID,
            "suid" => f &= !libc::MS_NOSUID,
            "nodev" => f |= libc::MS_NODEV,
            "dev" => f &= !libc::MS_NODEV,
            "noatime" => f |= libc::MS_NOATIME,
            "atime" => f &= !libc::MS_NOATIME,
            _ => {}
        }
    }
    f
}

/// Mounts one entry into the container (relative target, before
/// pivot_root), creating the target as a directory or an empty file. The
/// target is looked up inside `root`, so an image's symlink cannot point
/// the mount, the copy-up or the new directory outside the container.
enum MountFailure {
    Bind(String),
    Step(io::Error),
}

impl From<io::Error> for MountFailure {
    fn from(e: io::Error) -> Self {
        MountFailure::Step(e)
    }
}

fn apply_mount(root: BorrowedFd<'_>, image: Option<BorrowedFd<'_>>, m: &Mount) -> Result<(), MountFailure> {
    let t = Path::new(std::ffi::OsStr::from_bytes(m.target.to_bytes()));
    if let Some(opts) = &m.tmpfs_opts {
        let at = inroot::open(root, t, Last::Dir)?;
        return Ok(sys::mount(c"tmpfs", &at.proc_path(), c"tmpfs", m.tmpfs_flags, Some(opts))?);
    }
    let src = m.source.as_ref().expect("bind mounts have a source");
    // A new volume is filled from the image's directory, as Docker does,
    // never from a bind mounted over it earlier (`./:/app` then
    // `/app/node_modules` must get the image's node_modules, not the
    // host's): looked up in the image's own tree when there is one, and
    // before the mount point is made, which would be found there otherwise
    // and copy its owner and mode over the volume's.
    let from = match image {
        Some(img) if m.dir && m.copy_up => inroot::open(img, t, Last::Exists).ok(),
        _ => None,
    };
    let at = inroot::open(root, t, if m.dir { Last::Dir } else { Last::File })?;
    let target = at.proc_path();
    if m.dir && m.copy_up {
        let from_path = match &from {
            Some(f) => Some(f.proc_path()),
            None if image.is_none() && !at.created => Some(target.clone()),
            None => None,
        };
        if let Some(from_path) = from_path {
            let volume = Path::new(std::ffi::OsStr::from_bytes(src.to_bytes()));
            fill_volume(Path::new(std::ffi::OsStr::from_bytes(from_path.to_bytes())), volume)?;
        }
    }
    let flags = libc::MS_BIND | if m.recursive { libc::MS_REC } else { 0 };
    let bound = match &m.tree {
        Some(tree) => move_mount(tree, at.fd.as_fd()),
        None => bind(src, &target, flags),
    };
    if let Err(e) = bound {
        return Err(MountFailure::Bind(bind_failed(src, t, &target, flags, &e)));
    }
    // The descriptor is the directory under the new mount; look again to
    // reach the mount itself.
    let mounted_at = inroot::open(root, t, Last::Exists)?;
    let mounted = mounted_at.proc_path();
    if m.tree.is_some() {
        // An attached copy keeps the propagation of what it copied.
        sys::remount(&mounted, m.propagation.flags() | if m.recursive { libc::MS_REC } else { 0 })?;
    }
    if m.ro {
        sys::mount(c"none", &mounted, c"none", libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY, None)?;
        if m.recursive && m.ro_kind != ReadOnly::TopOnly {
            match read_only_below(&mounted) {
                Err(e) if m.ro_kind == ReadOnly::ForceRecursive || e.raw_os_error() != Some(libc::ENOSYS) => {
                    return Err(io::Error::new(e.kind(), format!("recursive read-only: {e}")).into());
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Attaches a detached mount tree (from `clone_tree`) on the directory or
/// file `target` is open on.
fn move_mount(tree: &OwnedFd, target: BorrowedFd<'_>) -> io::Result<()> {
    const MOVE_MOUNT_F_EMPTY_PATH: libc::c_uint = 4;
    const MOVE_MOUNT_T_EMPTY_PATH: libc::c_uint = 0x40;
    // SAFETY: descriptors we own and empty NUL-terminated paths.
    let r = unsafe { libc::syscall(libc::SYS_move_mount, tree.as_raw_fd(), c"".as_ptr(), target.as_raw_fd(), c"".as_ptr(), MOVE_MOUNT_F_EMPTY_PATH | MOVE_MOUNT_T_EMPTY_PATH) };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn bind(src: &CStr, target: &CStr, flags: libc::c_ulong) -> io::Result<()> {
    // SAFETY: both paths are valid NUL-terminated strings; a bind reads no type or data.
    if unsafe { libc::mount(src.as_ptr(), target.as_ptr(), c"none".as_ptr(), flags, std::ptr::null()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn bind_failed(src: &CStr, target: &Path, at: &CStr, flags: libc::c_ulong, e: &io::Error) -> String {
    let src = src.to_string_lossy();
    let dst = Path::new("/").join(target).display().to_string();
    let flags = if flags & libc::MS_REC != 0 { "MS_BIND|MS_REC" } else { "MS_BIND" };
    let at = at.to_string_lossy();
    as_docker_says(format!("error mounting {src:?} to rootfs at {dst:?}: mount src={src}, dst={dst}, dstFd={at}, flags={flags}: {}", super::hostopts::errno_text(e)), e)
}

/// Makes every mount under `path` read-only too (mount_setattr, Linux 5.12+).
fn read_only_below(path: &CStr) -> io::Result<()> {
    #[repr(C)]
    struct MountAttr {
        attr_set: u64,
        attr_clr: u64,
        propagation: u64,
        userns_fd: u64,
    }
    const MOUNT_ATTR_RDONLY: u64 = 1;
    let attr = MountAttr { attr_set: MOUNT_ATTR_RDONLY, attr_clr: 0, propagation: 0, userns_fd: 0 };
    // SAFETY: a valid NUL-terminated path and a mount_attr of the size passed.
    let r = unsafe { libc::syscall(libc::SYS_mount_setattr, libc::AT_FDCWD, path.as_ptr(), libc::AT_RECURSIVE, &attr as *const MountAttr, std::mem::size_of::<MountAttr>()) };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A detached copy of the current directory's mount (the container's
/// root) without the mounts on it: the image as it is under any bind.
/// None where the kernel has no open_tree (before Linux 5.2); volumes are
/// then filled from what the path shows, as before.
fn image_tree() -> Option<OwnedFd> {
    const OPEN_TREE_CLONE: libc::c_uint = 1;
    // SAFETY: a valid NUL-terminated path; the result is a new descriptor or -1.
    let fd = unsafe { libc::syscall(libc::SYS_open_tree, libc::AT_FDCWD, c".".as_ptr(), OPEN_TREE_CLONE | libc::O_CLOEXEC as libc::c_uint) };
    // SAFETY: a descriptor the kernel just returned, owned only here.
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

/// Beside a volume's data while it is being filled from the image.
const FILLING: &str = ".filling";
/// A file of the image on its way into a volume.
const FILLING_FILE: &str = ".ctrs-filling";

/// Fills an empty volume, whose data is the directory `to`, with the image's
/// directory `from`. A fill cut short (the disk was full, the agent was
/// killed) leaves a mark beside the data, so the next start goes on with it
/// instead of taking the part that is there for a volume in use. Copies into
/// stopped containers and starts fill from different processes, one at a time.
fn fill_volume(from: &Path, to: &Path) -> io::Result<()> {
    let volume = to.parent().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a volume's data"))?;
    let _one_at_a_time = super::layers::lock_dir(volume)?;
    if !from.is_dir() || !unfilled(to) {
        return Ok(());
    }
    let mark = volume.join(FILLING);
    fs::File::create(&mark)?;
    copy_tree(from, to, &mut HashMap::new())?;
    fs::remove_file(&mark)
}

/// Whether the volume whose data is the directory `to` is new, or its fill
/// was cut short.
fn unfilled(to: &Path) -> bool {
    match fs::read_dir(to) {
        Ok(mut files) => files.next().is_none() || to.with_file_name(FILLING).exists(),
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

/// Copies a directory tree with everything in it as it is there, owners,
/// modes, times, xattrs, hard links, devices and pipes: what Docker does to
/// fill a new volume from the image. `from` may be a
/// `/proc/self/fd/N` path to the image's directory (see `apply_mount`): its
/// own owner and mode are read through the link, never off the link itself,
/// which is root's with mode 000. What is there already is whole, from a
/// fill cut short or written since, and stays.
fn copy_tree(from: &std::path::Path, to: &std::path::Path, links: &mut HashMap<(u64, u64), PathBuf>) -> io::Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    let meta = fs::metadata(from)?;
    // Owner first: a chown clears set-user-ID, set-group-ID and file
    // capabilities. Times last, as the rest changes them.
    let keep = |src: &std::path::Path, p: &std::path::Path, m: &fs::Metadata| -> io::Result<()> {
        let c = sys::cstr(p)?;
        // SAFETY: valid NUL-terminated path; lchown does not follow links.
        unsafe { libc::lchown(c.as_ptr(), m.uid(), m.gid()) };
        if !m.file_type().is_symlink() {
            fs::set_permissions(p, fs::Permissions::from_mode(m.mode() & 0o7777))?;
        }
        copy_xattrs(src, p)?;
        let times = [(m.atime(), m.atime_nsec()), (m.mtime(), m.mtime_nsec())].map(|(tv_sec, tv_nsec)| libc::timespec { tv_sec, tv_nsec });
        // SAFETY: valid NUL-terminated path and an array of two timespecs.
        if unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    };
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        let m = fs::symlink_metadata(&src)?;
        let there = fs::symlink_metadata(&dst).ok();
        let kind = m.file_type();
        let first = if m.nlink() > 1 && !m.is_dir() { links.get(&(m.dev(), m.ino())) } else { None };
        if m.is_dir() && there.as_ref().is_none_or(fs::Metadata::is_dir) {
            fs::create_dir_all(&dst)?;
            copy_tree(&src, &dst, links)?;
            continue; // copy_tree set its owner and mode
        } else if there.is_some() {
        } else if let Some(first) = first {
            fs::hard_link(first, &dst)?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&src)?, &dst)?;
            keep(&src, &dst, &m)?;
        } else if m.is_file() {
            // Under its own name only once it is whole.
            let part = to.join(FILLING_FILE);
            fs::copy(&src, &part)?;
            keep(&src, &part, &m)?;
            fs::rename(&part, &dst)?;
        } else {
            let rdev = if kind.is_char_device() || kind.is_block_device() { m.rdev() } else { 0 };
            if !super::layers::make_node(&dst, m.mode() & libc::S_IFMT, m.mode() & 0o7777, (libc::major(rdev), libc::minor(rdev)))? {
                continue;
            }
            keep(&src, &dst, &m)?;
        }
        if m.nlink() > 1 {
            links.entry((m.dev(), m.ino())).or_insert(dst);
        }
    }
    keep(from, to, &meta)
}

/// Gives `to` every extended attribute of `from`, a file's capabilities
/// among them, as far as its filesystem takes them. Neither is followed
/// where it is a link, but `from` itself may be a `/proc/self/fd/N` path.
fn copy_xattrs(from: &std::path::Path, to: &std::path::Path) -> io::Result<()> {
    let (src, dst) = (sys::cstr(from)?, sys::cstr(to)?);
    let opened = from.starts_with("/proc/self/fd") && from.components().count() == 5;
    let mut names = vec![0u8; 64 << 10];
    // SAFETY: a valid NUL-terminated path and a buffer of the length given.
    let n = unsafe {
        let list = if opened { libc::listxattr } else { libc::llistxattr };
        list(src.as_ptr(), names.as_mut_ptr().cast(), names.len())
    };
    // A filesystem without any, or one that does not tell.
    names.truncate(usize::try_from(n).unwrap_or(0));
    let mut value = vec![0u8; if names.is_empty() { 0 } else { 64 << 10 }];
    for name in names.split(|b| *b == 0).filter(|name| !name.is_empty()) {
        let name = std::ffi::CString::new(name)?;
        // SAFETY: valid NUL-terminated path and name, a buffer of the length
        // given, and a value of the length just read.
        unsafe {
            let get = if opened { libc::getxattr } else { libc::lgetxattr };
            let n = get(src.as_ptr(), name.as_ptr(), value.as_mut_ptr().cast(), value.len());
            if let Ok(n) = usize::try_from(n) {
                libc::lsetxattr(dst.as_ptr(), name.as_ptr(), value.as_ptr().cast(), n, 0);
            }
        }
    }
    Ok(())
}

/// The empty /.dockerenv Docker puts in every container, by which tools
/// such as Testcontainers tell they run in one. `docker diff` and commit
/// leave it out, as Docker keeps it out of the container's layer.
fn docker_env(root: BorrowedFd<'_>) -> io::Result<()> {
    let at = inroot::open(root, Path::new(DOCKER_ENV), Last::File)?;
    if at.created {
        let path = at.proc_path();
        // SAFETY: valid NUL-terminated path.
        if unsafe { libc::chmod(path.as_ptr(), 0o755) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Relative to the container root.
pub const DOCKER_ENV: &str = ".dockerenv";

/// Binds `src` over `target` (relative to the container root, looked up
/// inside it), creating the target (and /etc) first if the image does not
/// have it. As read-only as the root is, `ro`.
fn bind_file(root: BorrowedFd<'_>, src: &CStr, target: &CStr, ro: bool) -> io::Result<()> {
    // Only create the target when the image lacks it: opening an existing
    // lower-layer file for writing would copy it up into the writable layer,
    // three times per container, for nothing. A bind mount sits over a
    // lower-layer file just fine, and an O_PATH lookup copies nothing.
    let path = Path::new(std::ffi::OsStr::from_bytes(target.to_bytes()));
    let at = inroot::open(root, path, Last::File)?;
    sys::mount(src, &at.proc_path(), c"none", libc::MS_BIND, None)?;
    if !ro {
        return Ok(());
    }
    let mounted = inroot::open(root, path, Last::Exists)?;
    sys::mount(c"none", &mounted.proc_path(), c"none", libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY, None)
}

/// This agent's binary, read-only at /sbin/docker-init, as Docker binds
/// its docker-init: `--init` containers run it as PID 1 (see `pid1`).
fn bind_init(root: BorrowedFd<'_>) -> io::Result<()> {
    let source = if super::transport::is_host_process() { sys::cstr(&std::env::current_exe()?)? } else { super::pid1::PATH.to_owned() };
    let at = inroot::open(root, Path::new("sbin/docker-init"), Last::File)?;
    let target = at.proc_path();
    sys::mount(&source, &target, c"none", libc::MS_BIND, None)?;
    let mounted = inroot::open(root, Path::new("sbin/docker-init"), Last::Exists)?;
    sys::mount(c"none", &mounted.proc_path(), c"none", libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY, None)
}

fn chdir(dir: &CStr) -> io::Result<()> {
    // SAFETY: valid NUL-terminated path.
    if unsafe { libc::chdir(dir.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Where the child reports a failure before it has execed.
fn report_fd(p: &Prepared) -> RawFd {
    p.report.as_ref().expect("the report pipe is set before the clone").as_raw_fd()
}

/// Runs in the cloned child: PID 1 of the container, in its own namespaces
/// and cgroup. Never returns: it execs or exits 127 with a message.
fn container_child(p: &Prepared, rootfs: &CStr, io: &ChildStdio) -> ! {
    let err = report_fd(p);
    let fail = |what: &str, e: io::Error| -> ! { child_fail(err, what, e) };

    // Mount events must not leak back into the agent's namespace.
    sys::remount(c"/", libc::MS_REC | libc::MS_PRIVATE).unwrap_or_else(|e| fail("make mounts private", e));
    if let Some(ns) = &p.net_join {
        sys::setns(ns.as_raw_fd(), libc::CLONE_NEWNET).unwrap_or_else(|e| fail("join network container", e));
    }
    if let Some(ns) = &p.ipc_join {
        sys::setns(ns.as_raw_fd(), libc::CLONE_NEWIPC).unwrap_or_else(|e| fail("join IPC container", e));
    }
    // SAFETY: `rootfs` is a valid NUL-terminated path.
    if unsafe { libc::chdir(rootfs.as_ptr()) } != 0 {
        fail("enter rootfs", io::Error::last_os_error());
    }
    let root = inroot::open_root(Path::new(".")).unwrap_or_else(|e| fail("enter rootfs", e));
    let root = root.as_fd();
    mount_container_filesystems(p).unwrap_or_else(|e| fail("mount", e));
    super::hostopts::make_nodes(root, &p.host.nodes).unwrap_or_else(|e| fail("devices", e));
    for (src, target) in &p.etc_files {
        bind_file(root, src, target, p.readonly_rootfs).unwrap_or_else(|e| fail(&target.to_string_lossy(), e));
    }
    docker_env(root).unwrap_or_else(|e| fail("/.dockerenv", e));
    if p.init {
        bind_init(root).unwrap_or_else(|e| fail("init", e));
    }
    // The image's tree without the mounts made on it, for filling new
    // volumes; closed (and so unmounted) once they are all in place.
    let image = if p.mounts.iter().any(|m| m.copy_up) { image_tree() } else { None };
    for m in &p.mounts {
        match apply_mount(root, image.as_ref().map(|f| f.as_fd()), m) {
            // Over all of /etc: the container's own files go on top, as with
            // Docker. A read-only mount that lacks them stays without.
            Ok(()) if m.target.as_bytes() == b"etc" => {
                for (src, target) in &p.etc_files {
                    match bind_file(root, src, target, p.readonly_rootfs) {
                        Err(e) if e.kind() != io::ErrorKind::ReadOnlyFilesystem => fail(&target.to_string_lossy(), e),
                        _ => {}
                    }
                }
            }
            Ok(()) => {}
            Err(MountFailure::Bind(why)) => sys::child_refuse(err, &why),
            Err(MountFailure::Step(e)) => fail(&format!("mount {}", m.target.to_string_lossy()), e),
        }
    }
    drop(image);

    // pivot_root(".", ".") stacks the old root under the new one; detaching
    // it leaves only the container's filesystem visible.
    // SAFETY: both arguments are valid NUL-terminated strings.
    if unsafe { libc::syscall(libc::SYS_pivot_root, c".".as_ptr(), c".".as_ptr()) } != 0 {
        fail("pivot_root", io::Error::last_os_error());
    }
    // SAFETY: valid NUL-terminated path.
    unsafe {
        libc::umount2(c".".as_ptr(), libc::MNT_DETACH);
        libc::chdir(c"/".as_ptr());
    }
    if let Some(paths) = &p.system_paths {
        hide_system_paths(paths).unwrap_or_else(|e| fail("masked paths", e));
    }
    if p.readonly_rootfs {
        make_cwd(&p.cwd);
        // Only the root itself: volumes, tmpfs and /dev stay as they are.
        sys::mount(c"none", c"/", c"none", libc::MS_REMOUNT | libc::MS_BIND | libc::MS_RDONLY, None).unwrap_or_else(|e| fail("read-only root", e));
    }
    if let Some(h) = p.hostname.as_ref().filter(|_| !p.uts_host) {
        sys::sethostname(h).unwrap_or_else(|e| fail("hostname", e));
    }
    if let Some(d) = p.domainname.as_ref().filter(|_| !p.uts_host) {
        sys::setdomainname(d).unwrap_or_else(|e| fail("domainname", e));
    }
    if p.net_none {
        sys::loopback_up().unwrap_or_else(|e| fail("loopback", e));
    }
    if let Some(ready) = &p.net_ready {
        let mut b = [0u8; 1];
        // SAFETY: reading one byte into a local buffer.
        if unsafe { libc::read(ready.as_raw_fd(), b.as_mut_ptr().cast(), 1) } != 1 {
            fail("network", io::Error::other("the agent could not set up this container's network"));
        }
    }
    finish_child(p, io, true)
}

/// Runs in the cloned child of an exec: joins the container's remaining
/// namespaces (the PID namespace was set before clone), then execs.
fn exec_child(p: &Prepared, namespaces: &[(fs::File, libc::c_int)], io: &ChildStdio) -> ! {
    let err = report_fd(p);
    for (fd, kind) in namespaces {
        sys::setns(fd.as_raw_fd(), *kind).unwrap_or_else(|e| child_fail(err, "join container", e));
    }
    // SAFETY: valid NUL-terminated path.
    unsafe { libc::chdir(c"/".as_ptr()) };
    finish_child(p, io, false)
}

/// Binds the container's terminal over /dev/console; neither a privileged
/// nor an unprivileged container's /dev has one of its own.
fn bind_console(slave: &OwnedFd) {
    let Ok(pts) = fs::read_link(format!("/proc/self/fd/{}", slave.as_raw_fd())) else { return };
    let Ok(pts) = CString::new(pts.into_os_string().into_encoded_bytes()) else { return };
    if fs::symlink_metadata("/dev/console").is_err() {
        let _ = fs::File::create("/dev/console");
    }
    let _ = sys::mount(&pts, c"/dev/console", c"", libc::MS_BIND, None);
}

/// The part containers and execs share: standard streams, capabilities,
/// user, working directory, exec. `console`: a container's own start, whose
/// terminal also becomes its /dev/console (an exec's doesn't).
fn finish_child(p: &Prepared, io: &ChildStdio, console: bool) -> ! {
    let err = report_fd(p);
    let fail = |what: &str, e: io::Error| -> ! { child_fail(err, what, e) };

    match io {
        ChildStdio::Tty { sock } => {
            // The pty comes from the container's own /dev/pts, so `tty` and
            // job control see a terminal that exists inside the container.
            let (master, slave) = sys::open_pty().unwrap_or_else(|e| fail("terminal", e));
            if let Some((rows, cols)) = p.console_size {
                sys::resize_pty(slave.as_raw_fd(), rows, cols);
            }
            sys::send_fd(sock.as_raw_fd(), master.as_raw_fd()).unwrap_or_else(|e| fail("terminal", e));
            drop(master);
            // As runc does: /dev/console is this terminal, not the VM's
            // console, so what an init such as systemd writes there reaches
            // `docker logs` (kind waits for its "Reached target" line).
            if console {
                bind_console(&slave);
            }
            // SAFETY: new session with the pty as its controlling terminal,
            // then the pty as all three standard streams.
            unsafe {
                libc::setsid();
                if libc::ioctl(slave.as_raw_fd(), libc::TIOCSCTTY as libc::Ioctl, 0) != 0
                    || libc::dup2(slave.as_raw_fd(), 0) < 0
                    || libc::dup2(slave.as_raw_fd(), 1) < 0
                    || libc::dup2(slave.as_raw_fd(), 2) < 0
                {
                    fail("terminal", io::Error::last_os_error());
                }
            }
        }
        ChildStdio::Pipes { stdin, stdout, stderr } => {
            // SAFETY: plain descriptor operations on descriptors we own.
            unsafe {
                // A session of its own, as runc gives every container and
                // exec. Otherwise it stays in the agent's process group, which
                // on a Linux host is the daemon's too: Apache's prefork stop
                // (killpg(getpgrp(), SIGTERM)) then reached `ctrs daemon`, and
                // systemd took the whole engine down with it (#191).
                libc::setsid();
                let input = match stdin {
                    Some(fd) => fd.as_raw_fd(),
                    None => libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY),
                };
                if input < 0 || libc::dup2(input, 0) < 0 || libc::dup2(stdout.as_raw_fd(), 1) < 0 || libc::dup2(stderr.as_raw_fd(), 2) < 0 {
                    fail("stdio", io::Error::last_os_error());
                }
            }
        }
    }

    // The agent's descriptors go now and not only at the exec, which a stuck
    // network folder can hold up: another program would wait for the end of
    // its input as long as this process has the pipe.
    // SAFETY: closing descriptor ranges that nothing below uses; what holds
    // one of them is never dropped, since this process execs or exits.
    unsafe {
        libc::syscall(libc::SYS_close_range, 3, err as libc::c_uint - 1, 0);
        libc::syscall(libc::SYS_close_range, err as libc::c_uint + 1, libc::c_uint::MAX, 0);
    }

    // While still root with every capability: raising a hard limit, or
    // lowering the OOM score, needs CAP_SYS_RESOURCE.
    super::hostopts::set_rlimits(&p.host.rlimits).unwrap_or_else(|e| fail("ulimits", e));
    if let Some(adj) = p.host.oom_score_adj {
        super::hostopts::set_oom_score_adj(adj).unwrap_or_else(|e| fail("oom score", e));
    }
    // Before the filter, as runc does, so a profile need not allow reading
    // /etc/passwd and /etc/group.
    let (uid, gid) = user_ids(&p.user).unwrap_or_else(|e| sys::child_refuse_as_daemon(err, &e.moby()));
    // The user's /etc/group memberships and --group-add, as Docker gives them.
    let groups = super::hostopts::supplementary_groups(&p.user, uid, gid, &p.host.groups).unwrap_or_else(|e| fail("groups", e));
    // As root, as runc enters it, and again after the user switch only
    // when root was refused. Docker makes a container's missing working
    // directory, mkdir -p, before it starts; an exec's must be there.
    let mut entered = chdir(&p.cwd);
    if console && entered.is_err() {
        make_cwd(&p.cwd);
        entered = chdir(&p.cwd);
    }
    let enter_as_user = match entered {
        Ok(()) => false,
        Err(e) if matches!(e.raw_os_error(), Some(libc::EACCES | libc::EPERM)) => true,
        Err(e) if console => fail("working directory", e),
        Err(e) => cwd_failed(err, &p.cwd, &e),
    };

    for cap in 0..=LAST_CAP {
        if !p.privileged && p.caps & (1 << cap) == 0 {
            // SAFETY: PR_CAPBSET_DROP takes a capability number; EINVAL for
            // capabilities this kernel does not know is fine to ignore.
            unsafe { libc::prctl(libc::PR_CAPBSET_DROP, cap as libc::c_ulong, 0, 0, 0) };
        }
    }
    sys::clear_inheritable_caps().unwrap_or_else(|e| fail("capabilities", e));

    if p.no_new_privs {
        // SAFETY: a plain prctl.
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
            fail("no-new-privileges", io::Error::last_os_error());
        }
    }
    // While still root with CAP_SYS_ADMIN, which installing a filter needs.
    // Without the default profile the host boundary stays: vsock is not
    // namespaced, and privileges inside the VM are no reason to reach the host.
    let filter = match (&p.profile, p.seccomp) {
        (_, false) => &super::seccomp::Filter::Boundary,
        (Some(custom), true) => custom,
        (None, true) => &super::seccomp::Filter::Default(p.caps),
    };
    super::seccomp::install(filter).unwrap_or_else(|e| fail("seccomp", e));
    give_stdio([0, 1, 2], uid).unwrap_or_else(|e| fail("stdio", e));
    // runc keeps the container's capabilities across the switch to a
    // non-root user: its permitted and effective sets are the container's,
    // so a program whose file capabilities grant one of them (caddy and
    // coredns images `setcap cap_net_bind_service`) gets it at exec even
    // under no-new-privileges, which only refuses gains beyond what the
    // process already held. A plain setuid empties both sets.
    let keep_caps = uid != 0 && (p.privileged || p.caps != 0);
    if keep_caps {
        // SAFETY: a plain prctl; exec clears the flag again.
        if unsafe { libc::prctl(libc::PR_SET_KEEPCAPS, 1, 0, 0, 0) } != 0 {
            fail("capabilities", io::Error::last_os_error());
        }
    }
    // SAFETY: plain id-setting syscalls; `groups` outlives setgroups.
    unsafe {
        if libc::setgroups(groups.len() as _, groups.as_ptr()) != 0 || libc::setgid(gid) != 0 || libc::setuid(uid) != 0 {
            fail("switch user", io::Error::last_os_error());
        }
    }
    if keep_caps {
        sys::keep_user_caps(if p.privileged { u64::MAX } else { p.caps }).unwrap_or_else(|e| fail("capabilities", e));
    }
    if enter_as_user && let Err(e) = chdir(&p.cwd) {
        if console {
            fail("working directory", e);
        }
        cwd_failed(err, &p.cwd, &e);
    }

    // Docker sets HOME from the user's passwd entry when the image and the
    // run do not: /root for root, else / if the user has no entry.
    let home = (!p.envp.iter().any(|e| e.as_bytes().starts_with(b"HOME="))).then(|| {
        let dir = home_of(uid).unwrap_or_else(|| if uid == 0 { "/root".to_owned() } else { "/".to_owned() });
        CString::new(format!("HOME={dir}")).unwrap_or_default()
    });
    let mut envp: Vec<*const libc::c_char> = p.envp.iter().map(|e| e.as_ptr()).collect();
    if let Some(h) = &home {
        envp.push(h.as_ptr());
    }
    envp.push(std::ptr::null());
    // With `--init` the program is docker-init's to find, so one that is
    // not there ends the container with 127, as tini does, not the start.
    let (exe, mut argv) = if console && p.init {
        (super::pid1::PATH.to_owned(), [super::pid1::PATH.as_ptr(), c"--".as_ptr()].into_iter().chain(p.argv.iter().map(|a| a.as_ptr())).collect::<Vec<_>>())
    } else {
        let exe = look_path(&p.argv[0], &p.path_dirs).unwrap_or_else(|e| cannot_run(err, &e));
        (exe, p.argv.iter().map(|a| a.as_ptr()).collect())
    };
    argv.push(std::ptr::null());
    // The program starts as Docker would start it: nothing blocked and
    // SIGPIPE at its default. The agent blocks SIGCHLD for its signalfd and
    // Rust ignores SIGPIPE, and both survive exec: with SIGCHLD blocked, a
    // shell's `cmd & wait` never wakes once cmd has already exited, and
    // with SIGPIPE ignored, `yes | head -1` never ends.
    // SAFETY: signal calls on a local set in the single-threaded child.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        let mut none: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut none);
        libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
    }
    // SAFETY: NULL-terminated arrays of valid C strings that outlive the call.
    unsafe { libc::execve(exe.as_ptr(), argv.as_ptr(), envp.as_ptr()) };
    // runc reports a program it found but could not execute as that
    // program's own output, and the start succeeds.
    let e = io::Error::last_os_error();
    sys::child_exit(2, &format!("exec {}: {}\n", exe.to_string_lossy(), super::hostopts::errno_text(&e)), 255)
}

/// The container's /proc, /sys, /dev (with the standard device nodes),
/// /dev/pts, /dev/shm, /dev/mqueue and a read-only cgroup view. Relative
/// paths: the current directory is the container root. A privileged
/// container gets the VM's devices and writable /sys and cgroups instead.
fn mount_container_filesystems(p: &Prepared) -> io::Result<()> {
    let privileged = p.privileged;
    let nosuid_nodev_noexec = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    let ro = if privileged { 0 } else { libc::MS_RDONLY };
    for d in [c"proc", c"sys", c"dev"] {
        sys::mkdir(d, 0o755);
        // Everything below is mounted by relative path, so these must be
        // the image's own directories, not symlinks out of it (runc refuses
        // the same).
        let path = Path::new(std::ffi::OsStr::from_bytes(d.to_bytes()));
        if !fs::symlink_metadata(path)?.is_dir() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("/{} in the image must be a directory", path.display())));
        }
    }
    sys::mount(c"proc", c"proc", c"proc", nosuid_nodev_noexec, None)?;
    sys::mount(c"sysfs", c"sys", c"sysfs", nosuid_nodev_noexec | ro, None)?;
    // Never devtmpfs, even for a privileged container: the kernel has one
    // devtmpfs, so mounting it again hands the container the host's own
    // /dev, and the links made below (dev/ptmx -> pts/ptmx) would replace
    // the host's device nodes. On a Linux host that broke every terminal on
    // the machine. A privileged container gets copies of the host's devices
    // on its own tmpfs instead, as runc does.
    sys::mount(c"tmpfs", c"dev", c"tmpfs", libc::MS_NOSUID, Some(c"mode=755,size=65536k"))?;
    if privileged {
        copy_host_devices(Path::new("/dev"), Path::new("dev"))?;
    }
    for (name, major, minor) in [
        (c"dev/null", 1, 3),
        (c"dev/zero", 1, 5),
        (c"dev/full", 1, 7),
        (c"dev/random", 1, 8),
        (c"dev/urandom", 1, 9),
        (c"dev/tty", 5, 0),
    ] {
        if privileged {
            // Copied from the host already.
            continue;
        }
        sys::mknod(name, libc::S_IFCHR | 0o666, major, minor)?;
        // mknod applies the umask; every user in the container needs these.
        // SAFETY: valid NUL-terminated path.
        unsafe { libc::chmod(name.as_ptr(), 0o666) };
    }
    for (target, link) in [
        (c"/proc/self/fd", c"dev/fd"),
        (c"/proc/self/fd/0", c"dev/stdin"),
        (c"/proc/self/fd/1", c"dev/stdout"),
        (c"/proc/self/fd/2", c"dev/stderr"),
        (c"pts/ptmx", c"dev/ptmx"),
    ] {
        // SAFETY: valid NUL-terminated strings; the host copy may have some.
        unsafe {
            libc::unlink(link.as_ptr());
            libc::symlink(target.as_ptr(), link.as_ptr())
        };
    }
    for d in [c"dev/pts", c"dev/mqueue"] {
        sys::mkdir(d, 0o755);
    }
    sys::mount(c"devpts", c"dev/pts", c"devpts", libc::MS_NOSUID | libc::MS_NOEXEC, Some(c"newinstance,ptmxmode=0666,mode=0620,gid=5"))?;
    match &p.shm {
        Shm::Own(size) => {
            sys::mkdir(c"dev/shm", 0o755);
            let opts = CString::new(format!("mode=1777,size={}k", size.div_ceil(1024))).expect("no NUL");
            sys::mount(c"shm", c"dev/shm", c"tmpfs", nosuid_nodev_noexec, Some(&opts))?;
        }
        Shm::Bind(source) => {
            sys::mkdir(c"dev/shm", 0o755);
            sys::mount(source, c"dev/shm", c"none", libc::MS_BIND, None)?;
        }
        Shm::None => {}
    }
    sys::mount(c"mqueue", c"dev/mqueue", c"mqueue", nosuid_nodev_noexec, None)?;
    sys::mkdir(c"sys/fs/cgroup", 0o755);
    let flags = nosuid_nodev_noexec | if p.writable_cgroups { 0 } else { ro };
    if p.cgroupns_host {
        // A cgroup2 mount made in the host's cgroup namespace sets the
        // options of the host's whole hierarchy, so this takes the mount
        // that is there instead of making one.
        sys::mount(c"/sys/fs/cgroup", c"sys/fs/cgroup", c"none", libc::MS_BIND, None)?;
        sys::remount(c"sys/fs/cgroup", libc::MS_REMOUNT | libc::MS_BIND | flags)?;
    } else {
        sys::mount(c"cgroup2", c"sys/fs/cgroup", c"cgroup2", flags, None)?;
    }
    Ok(())
}

/// Recreates the host's character and block devices under `to` (the
/// container's fresh /dev tmpfs), keeping their mode and owner, for a
/// privileged container. Skips what the container gets its own of (pts,
/// shm, mqueue, console, the fd links) and symlinks, as runc does. Devices
/// that appear on the host later don't show up, as on Docker.
fn copy_host_devices(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        if from == Path::new("/dev")
            && matches!(name.as_bytes(), b"pts" | b"shm" | b"mqueue" | b"fd" | b"console" | b".lxc" | b".lxd-mounts" | b".udev")
        {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(entry.path()) else { continue };
        let ft = meta.file_type();
        let dest = to.join(&name);
        if ft.is_dir() {
            if fs::create_dir(&dest).is_ok() {
                let _ = copy_host_devices(&entry.path(), &dest);
            }
            continue;
        }
        if !(ft.is_char_device() || ft.is_block_device()) {
            continue;
        }
        let Ok(c) = CString::new(dest.as_os_str().as_bytes()) else { continue };
        // SAFETY: valid NUL-terminated path.
        if unsafe { libc::mknod(c.as_ptr(), meta.mode() as libc::mode_t, meta.rdev() as libc::dev_t) } != 0 {
            continue;
        }
        // mknod applies the umask; keep the host's permissions and owner.
        // SAFETY: valid NUL-terminated path.
        unsafe {
            libc::chmod(c.as_ptr(), (meta.mode() & 0o7777) as libc::mode_t);
            libc::chown(c.as_ptr(), meta.uid(), meta.gid());
        }
    }
    Ok(())
}

/// Hides `paths.masked` (a file behind /dev/null, a directory behind an
/// empty read-only tmpfs) and makes `paths.readonly` read-only, as runc
/// does with Docker's `MaskedPaths` and `ReadonlyPaths`. The container is
/// real root (no user namespace) and much of /proc is not namespaced, so
/// the defaults keep it from setting `kernel.core_pattern` and running code
/// on the host. Runs in the container's root: a path it lacks is skipped.
fn hide_system_paths(paths: &super::hostopts::SystemPaths) -> io::Result<()> {
    let missing = |e: &io::Error| e.kind() == io::ErrorKind::NotFound;
    for p in &paths.readonly {
        let c = CString::new(p.as_str())?;
        match sys::mount(&c, &c, c"none", libc::MS_BIND | libc::MS_REC, None) {
            Err(e) if missing(&e) => continue,
            r => r.map_err(|e| io::Error::new(e.kind(), format!("{p}: {e}")))?,
        }
        // The flags the mount already has must stay: the kernel refuses a
        // remount that would drop a locked one.
        // SAFETY: statvfs is plain numbers; all zero is a valid value.
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: statvfs fills the struct for a valid NUL-terminated path.
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let kept = st.f_flag & (libc::ST_NOSUID | libc::ST_NODEV | libc::ST_NOEXEC);
        sys::mount(&c, &c, c"none", libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY | kept as libc::c_ulong, None).map_err(|e| io::Error::new(e.kind(), format!("{p}: {e}")))?;
    }
    for p in &paths.masked {
        let c = CString::new(p.as_str())?;
        match sys::mount(c"/dev/null", &c, c"none", libc::MS_BIND, None) {
            Ok(()) => {}
            Err(e) if missing(&e) => {}
            Err(e) if e.kind() == io::ErrorKind::NotADirectory => {
                sys::mount(c"tmpfs", &c, c"tmpfs", libc::MS_RDONLY, None).map_err(|e| io::Error::new(e.kind(), format!("{p}: {e}")))?;
            }
            Err(e) => return Err(io::Error::new(e.kind(), format!("{p}: {e}"))),
        }
    }
    Ok(())
}

/// The home directory /etc/passwd gives `uid`.
fn home_of(uid: u32) -> Option<String> {
    let text = sys::read_text("/etc/passwd").ok()?;
    text.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.len() >= 6 && f[2].parse() == Ok(uid)).then(|| f[5].to_owned()).filter(|h| !h.is_empty())
    })
}

/// As runc's `fixStdioPermissions`: `uid` owns its standard streams `fds`, so it
/// can reopen them by path (`/proc/self/fd/2`, `/dev/stderr`), as php-fpm
/// and nginx open their logs. The agent made them as root, and Linux checks
/// a pipe's or terminal's owner on such an open.
///
/// Only this process's own streams can change hands: `stdio` makes new
/// pipes for every start and every exec, a TTY is a pty the child opens in
/// the container's own devpts instance, and stdin without `-i` is /dev/null.
/// Even so, only a pipe or a terminal is given away, never /dev/null or
/// anything else. The owner changes and the group stays, as in runc. This
/// runs as root, before the user switch: only root may give a file away.
fn give_stdio(fds: [RawFd; 3], uid: libc::uid_t) -> io::Result<()> {
    for fd in fds {
        if !needs_owner(fd, uid)? {
            continue;
        }
        // SAFETY: fchown on one of the process's own descriptors; -1 keeps the group.
        if unsafe { libc::fchown(fd, uid, libc::gid_t::MAX) } != 0 {
            let e = io::Error::last_os_error();
            // As runc, the start goes on without it only for the errors a
            // mount or user namespace causes; anything else fails the start.
            if !chown_refused(&e) {
                return Err(e);
            }
        }
    }
    Ok(())
}

/// Whether `fd` is a pipe or a terminal that `uid` doesn't own.
fn needs_owner(fd: RawFd, uid: libc::uid_t) -> io::Result<bool> {
    // SAFETY: fstat into a zeroed struct, and isatty, on a descriptor number.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) != 0 {
            return Err(io::Error::last_os_error());
        }
        let pipe = st.st_mode & libc::S_IFMT == libc::S_IFIFO;
        Ok(st.st_uid != uid && (pipe || libc::isatty(fd) == 1))
    }
}

/// The `fchown` errors runc lets a start through with: EINVAL (the group
/// isn't mapped), EPERM (the owner isn't mapped), EROFS (read-only).
fn chown_refused(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::EINVAL | libc::EPERM | libc::EROFS))
}


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IdKind {
    User,
    Group,
}

impl IdKind {
    pub(super) fn word(self) -> &'static str {
        match self {
            IdKind::User => "user",
            IdKind::Group => "group",
        }
    }

    fn file(self) -> &'static str {
        match self {
            IdKind::User => "/etc/passwd",
            IdKind::Group => "/etc/group",
        }
    }
}

/// A user or group name that the container's /etc/passwd or /etc/group
/// does not give.
#[derive(Debug)]
pub(super) struct UnknownId {
    pub kind: IdKind,
    pub name: String,
    /// Why the file could not be read; `None` when it has no such entry.
    pub unreadable: Option<io::Error>,
}

impl UnknownId {
    /// moby's start and exec refusal: `unable to find user NAME: no
    /// matching entries in passwd file`, as moby/sys/user takes a file it
    /// cannot open for one that names no one.
    pub(super) fn moby(&self) -> String {
        let reason = match &self.unreadable {
            Some(e) if e.kind() != io::ErrorKind::NotFound => self.reason(),
            _ => format!("no matching entries in {} file", self.kind.file().trim_start_matches("/etc/")),
        };
        format!("unable to find {} {}: {reason}", self.kind.word(), self.name)
    }

    /// Why, in the words of Go's moby/sys/user: `no matching entries in
    /// passwd file`, or `open /etc/passwd: no such file or directory`.
    pub(super) fn reason(&self) -> String {
        match &self.unreadable {
            Some(e) => format!("open {}: {}", self.kind.file(), super::hostopts::errno_text(e)),
            None => format!("no matching entries in {} file", self.kind.file().trim_start_matches("/etc/")),
        }
    }
}

/// `""`, `root`, `1000`, `1000:1000`, `redis`, `redis:redis` as a uid and
/// gid, looked up in the container's /etc/passwd and /etc/group when not
/// numeric. A uid /etc/passwd does not name is in group 0, as with runc.
/// `:1000` is root in that group, and `redis:` is `redis`.
pub(super) fn user_ids(user: &str) -> Result<(libc::uid_t, libc::gid_t), UnknownId> {
    if user.is_empty() {
        return Ok((0, 0));
    }
    let (u, g) = user.split_once(':').map_or((user, None), |(u, g)| (u, Some(g).filter(|g| !g.is_empty())));
    let lookup = |kind: IdKind, name: &str| -> Result<(u32, u32), UnknownId> {
        let unknown = |unreadable| UnknownId { kind, name: name.to_owned(), unreadable };
        let text = sys::read_text(kind.file()).map_err(|e| unknown(Some(e)))?;
        text.lines()
            .find_map(|l| {
                let mut f = l.split(':');
                if f.next()? != name {
                    return None;
                }
                let id = f.nth(1)?.parse().ok()?;
                let gid = f.next().and_then(|g| g.parse().ok()).unwrap_or(id);
                Some((id, gid))
            })
            .ok_or_else(|| unknown(None))
    };
    let (uid, primary_gid) = match u.parse::<u32>() {
        Ok(id) => (id, lookup_gid_for_uid(id).unwrap_or(0)),
        Err(_) if u.is_empty() => (0, 0),
        Err(_) => lookup(IdKind::User, u)?,
    };
    let gid = match g {
        None => primary_gid,
        Some(g) => match g.parse::<u32>() {
            Ok(id) => id,
            Err(_) => lookup(IdKind::Group, g)?.0,
        },
    };
    Ok((uid, gid))
}

fn lookup_gid_for_uid(uid: u32) -> Option<u32> {
    let text = sys::read_text("/etc/passwd").ok()?;
    text.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.get(2)?.parse::<u32>().ok()? == uid).then(|| f.get(3)?.parse().ok()).flatten()
    })
}

/// Why a container's program cannot run, in the words Docker shows.
#[derive(Debug, PartialEq, Eq)]
struct NotRunnable {
    why: String,
}

/// The program to run, found as runc finds it with Go's `exec.LookPath`: a
/// name with a slash as it is, any other in the first of `path_dirs` that
/// has it executable.
fn look_path(name: &CStr, path_dirs: &[Vec<u8>]) -> Result<CString, NotRunnable> {
    let quoted = format!("{:?}", name.to_string_lossy());
    let bytes = name.to_bytes();
    if bytes.contains(&b'/') {
        return executable(name).map(|()| name.to_owned()).map_err(|reason| NotRunnable { why: format!("exec: {quoted}: {reason}") });
    }
    let found = path_dirs.iter().find_map(|dir| {
        let full = CString::new([dir.as_slice(), b"/", bytes].concat()).ok()?;
        executable(&full).is_ok().then_some(full)
    });
    found.ok_or_else(|| NotRunnable { why: format!("exec: {quoted}: executable file not found in $PATH") })
}

/// Docker's daemon adds this to any start whose error says "not a
/// directory".
const NOT_A_DIRECTORY_HINT: &str = "Are you trying to mount a directory onto a file (or vice-versa)? Check if the specified host path exists and is the expected type";

/// `reason` with what Docker's daemon adds to it.
fn as_docker_says(reason: String, e: &io::Error) -> String {
    if e.raw_os_error() == Some(libc::ENOTDIR) { format!("{reason}: {NOT_A_DIRECTORY_HINT}") } else { reason }
}

/// Go's `exec.findExecutable`: why `path` cannot be executed, worded as Go
/// words it.
fn executable(path: &CStr) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let meta = match fs::metadata(std::ffi::OsStr::from_bytes(path.to_bytes())) {
        Ok(m) => m,
        Err(e) => return Err(as_docker_says(format!("stat {}: {}", path.to_string_lossy(), super::hostopts::errno_text(&e)), &e)),
    };
    if meta.is_dir() {
        // Go says only "is a directory"; Docker's daemon adds the rest so the
        // CLI still exits 126, as it did when Go said "permission denied".
        return Err("is a directory: permission denied".into());
    }
    // SAFETY: valid NUL-terminated path.
    if unsafe { libc::access(path.as_ptr(), libc::X_OK) } == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        // Go reads the mode bits when the check itself is refused, as a
        // seccomp profile can refuse it.
        Some(libc::ENOSYS | libc::EPERM) if meta.permissions().mode() & 0o111 != 0 => Ok(()),
        Some(libc::ENOSYS | libc::EPERM | libc::EACCES) => Err("permission denied".into()),
        _ => Err(super::hostopts::errno_text(&e)),
    }
}

/// Ends a child whose program cannot run, saying why on its report, which
/// fails the start or the exec.
fn cannot_run(report: RawFd, e: &NotRunnable) -> ! {
    sys::child_exit(report, &format!("ctrs: cannot start container: {}\n", e.why), 127)
}

/// Makes a container's working directory if it is missing; entering it says
/// why it could not be.
fn make_cwd(cwd: &CStr) {
    use std::os::unix::ffi::OsStrExt;
    let _ = fs::create_dir_all(std::ffi::OsStr::from_bytes(cwd.to_bytes()));
}

/// Ends an exec's child that cannot enter its working directory, in
/// runc's words.
fn cwd_failed(report: RawFd, cwd: &CStr, e: &io::Error) -> ! {
    let reason = format!("chdir to cwd ({:?}) set in config.json failed: {}", cwd.to_string_lossy(), super::hostopts::errno_text(e));
    sys::child_exit(report, &format!("ctrs: cannot start container: {}\n", as_docker_says(reason, e)), 127)
}

#[cfg(test)]
mod tests {
    use ctrs_proto::{Limits, Msg, Net, decode, encode_run, run_flags};

    #[test]
    fn a_networks_lines_of_etc_hosts_come_and_go_with_it() {
        let file = std::env::temp_dir().join(format!("ctrs-hosts-{}", std::process::id()));
        std::fs::write(&file, "10.1.0.2\tweb.test web\n").unwrap();
        let mut hosts = super::Hosts { file: file.clone(), names: "web.test web".into(), lines: vec![("one".into(), "10.1.0.2\tweb.test web\n".into())] };
        let mut join = |bridge: &str, ip: [u8; 4], opts: &[&str]| {
            let mut frame = Vec::new();
            ctrs_proto::encode_net_attach::<&str>(&mut frame, "c1", "eth1", bridge, ip, 24, [10, 5, 0, 1], &[], opts);
            let Ok(Msg::NetAttach { net, .. }) = decode(&frame) else { panic!() };
            hosts.join(&net);
        };
        join("both", [10, 2, 0, 2], &["ip6=fd00:2::2/64", "gw6=fd00:2::1"]);
        join("six", [10, 3, 0, 2], &["ip6=fd00:3::2/64", "gw6=fd00:3::1", "noipv4=1"]);
        let now = || std::fs::read_to_string(&file).unwrap();
        assert_eq!(now(), "10.1.0.2\tweb.test web\n10.2.0.2\tweb.test web\nfd00:2::2\tweb.test web\nfd00:3::2\tweb.test web\n");
        // A line that the container changed, and its last without an end.
        std::fs::write(&file, now().replace("10.2.0.2\tweb.test web", "10.2.0.2\tweb.test web db") + "10.9.9.9\tmine").unwrap();
        hosts.leave("both");
        hosts.leave("both");
        assert_eq!(now(), "10.1.0.2\tweb.test web\n10.2.0.2\tweb.test web db\nfd00:3::2\tweb.test web\n10.9.9.9\tmine");
        hosts.leave("one");
        assert_eq!(now(), "10.2.0.2\tweb.test web db\nfd00:3::2\tweb.test web\n10.9.9.9\tmine");
        // A link's container has another address.
        std::fs::write(&file, "10.1.0.200\tdb 0a1b web\n10.1.0.3\tdb2 db\n10.9.9.9 db\n10.9.9.8\tdb").unwrap();
        hosts.readdress("db", [10, 1, 0, 7]);
        assert_eq!(now(), "10.1.0.7\tdb 0a1b web\n10.1.0.3\tdb2 db\n10.9.9.9 db\n10.1.0.7\tdb");
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn a_volume_that_is_not_all_deleted_says_so() {
        let root = std::env::temp_dir().join(format!("ctrs-remove-volume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let volumes = root.join("volumes");
        std::fs::create_dir_all(&volumes).unwrap();
        let volumes = volumes.canonicalize().unwrap();
        // It forks, as the agent does, which has one thread.
        crate::linux::sys::in_one_thread(std::time::Duration::from_secs(30), || {
            let mut trash = super::Trash::new(root.join("removed"));
            let mut remove = |name: &str| {
                let gone = super::remove_volume(volumes.to_str().unwrap(), name, &mut trash).map_err(|(why, left)| (why.to_string(), left))?;
                let mut end = gone.then_some(Ok(()));
                while end.is_none() {
                    // SAFETY: plain waitpid on this process's children.
                    let pid = unsafe { libc::waitpid(-1, std::ptr::null_mut(), 0) };
                    assert!(pid > 0, "nothing deletes it");
                    // Or the child that unmounted.
                    trash.reaped(pid, |of, why, left| {
                        assert_eq!(of, name);
                        end = Some(why.map_or(Ok(()), |why| Err((why.to_owned(), left.to_owned()))));
                    });
                }
                end.unwrap()
            };
            let data = |name: &str| {
                let data = volumes.join(name).join("_data");
                std::fs::create_dir_all(data.join("sub")).unwrap();
                std::fs::write(data.join("file"), "data").unwrap();
                data
            };

            data("used");
            remove("used").unwrap();
            assert!(!volumes.join("used").exists());
            remove("never-used").unwrap();
            assert!(remove("../volumes").is_err() && volumes.exists());

            // SAFETY: a plain getter.
            if unsafe { libc::geteuid() } != 0 {
                eprintln!("skipped the rest: needs root to mount");
                return;
            }
            let mount = |at: &std::path::Path| {
                let at = std::ffi::CString::new(at.to_str().unwrap()).unwrap();
                // SAFETY: valid NUL-terminated strings; tmpfs takes no data here.
                let r = unsafe { libc::mount(c"tmpfs".as_ptr(), at.as_ptr(), c"tmpfs".as_ptr(), 0, std::ptr::null()) };
                assert_eq!(r, 0, "{}", std::io::Error::last_os_error());
            };
            // One mount more than `release` takes off, as if it could not.
            let mounted = data("mounted");
            for _ in 0..17 {
                mount(&mounted);
            }
            let (error, left) = remove("mounted").unwrap_err();
            assert!(error.contains("is still mounted; nothing was deleted"), "{error}");
            // A new one by the name starts empty, and the files are in one of
            // their own.
            assert_eq!(left, "mounted.removed-1");
            assert!(!volumes.join("mounted").exists());
            let mounted = volumes.join(&left).join("_data");
            assert!(super::super::volmount::release(mounted.to_str().unwrap()));
            assert_eq!(std::fs::read_to_string(mounted.join("file")).unwrap(), "data");

            let busy = data("busy");
            mount(&busy.join("sub"));
            let (error, left) = remove("busy").unwrap_err();
            assert!(error.contains("busy"), "{error}");
            assert_eq!(left, "busy.removed-1");
            assert!(!volumes.join("busy").exists());
            let sub = volumes.join(&left).join("_data/sub");
            crate::linux::sys::umount_lazy(&sub).unwrap();
            remove(&left).unwrap();
            assert!(!volumes.join(&left).exists());
        });
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A mistyped command is the usual one: the start mounted the root and
    /// made the cgroup and /run files, and `docker rm` found the mount of a
    /// second try over the first one's and could not delete the files.
    #[test]
    fn a_start_that_fails_in_the_child_leaves_nothing() {
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("ctrs-failed-start-{pid}"));
        let cgroup = std::path::Path::new(super::CGROUP_ROOT).join(format!("ctrs-failed-start-{pid}"));
        if std::fs::metadata("/sys/fs/cgroup/cgroup.controllers").is_err() || std::fs::create_dir(&cgroup).is_err() {
            // The CI container has both, and shows no output of a test that passed.
            assert!(std::env::var_os("CI").is_none(), "needs root and cgroup v2");
            eprintln!("skipped: needs root and cgroup v2");
            return;
        }
        let paths = super::Paths { layers: root.join("layers"), containers: root.join("containers"), cgroup: cgroup.clone(), handed_over: false };
        for d in [&paths.layers, &paths.containers] {
            std::fs::create_dir_all(d).unwrap();
        }
        let id = format!("{pid:064x}");
        let mut frame = Vec::new();
        let none: [&str; 0] = [];
        let net = Net { bridge: "", ip: [0; 4], prefix: 0, gateway: [0; 4], extra_hosts: &none, dns_names: &none, opts: &none };
        encode_run(&mut frame, &id, &none, &["/no-such-program"], &none, "", "", "host", run_flags::NET_NONE, net, &none, &Limits::default(), 0, &none);
        let Ok(Msg::Run(spec)) = decode(&frame) else { panic!("not a Run frame") };
        let mounts = || std::fs::read_to_string("/proc/self/mounts").unwrap().lines().filter(|l| l.contains(&id)).count();
        let starts = || {
            for _ in 0..2 {
                let (mut bridges, mut dns) = Default::default();
                let ctx = super::NetCtx { bridges: &mut bridges, dns: &mut dns, upstream_dns: &[], host_dns: None, join_pid: None, running: &|_| None };
                let mut image_mounts = super::ImageMounts::new("/nowhere/");
                let mut run = super::spawn(&spec, &paths, &mut image_mounts, ctx).unwrap();
                let why = loop {
                    if let Some(begun) = super::begun(&mut run) {
                        break begun.unwrap_err();
                    }
                    crate::linux::sys::wait_ready(run.starting.as_ref().unwrap().fd(), super::START_WAIT);
                };
                let error = super::start_error(&run, why);
                super::undo_start(&run, false);
                assert!(error.contains("no such file or directory"), "{error}");
                assert_eq!(mounts(), 0, "its root is still mounted");
                assert!(!cgroup.join(&id).exists(), "its cgroup is still there");
                assert!(!std::path::Path::new("/run/ctrs").join(&id).exists(), "its files in /run are still there");
            }
        };
        // Only a process with one thread starts containers.
        // SAFETY: the child runs the starts and exits without returning.
        let child = unsafe { libc::fork() };
        if child == 0 {
            let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(starts));
            // SAFETY: ends the child at once.
            unsafe { libc::_exit(done.is_err().into()) };
        }
        let mut status = 0;
        // SAFETY: plain waitpid on the child just forked.
        unsafe { libc::waitpid(child, &mut status, 0) };
        assert!(paths.containers.join(&id).exists(), "only a removal deletes its writable layer");
        super::remove(&paths, &id, &mut super::Trash::new(root.join("removed")));
        let removed = !paths.containers.join(&id).exists();
        super::remove_cgroup(&cgroup);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(status, 0, "see the child's message above");
        assert!(removed);
    }

    /// Only a pipe or a terminal the user doesn't own yet changes hands:
    /// never /dev/null, a file or a socket, which a stream could otherwise be.
    #[test]
    fn only_pipes_and_terminals_are_given_to_the_user() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::MetadataExt;
        let me = std::fs::metadata("/proc/self").unwrap().uid();
        let other = me.wrapping_add(1);
        let (r, w) = super::sys::pipe().unwrap();
        assert!(super::needs_owner(w.as_raw_fd(), other).unwrap(), "a pipe");
        assert!(super::needs_owner(r.as_raw_fd(), other).unwrap(), "its read end");
        assert!(!super::needs_owner(w.as_raw_fd(), me).unwrap(), "a pipe the user owns already");
        let null = std::fs::File::open("/dev/null").unwrap();
        assert!(!super::needs_owner(null.as_raw_fd(), other).unwrap(), "/dev/null");
        let file = std::fs::File::open("/proc/self/status").unwrap();
        assert!(!super::needs_owner(file.as_raw_fd(), other).unwrap(), "a file");
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        assert!(!super::needs_owner(a.as_raw_fd(), other).unwrap(), "a socket");
        if let Ok(ptmx) = std::fs::OpenOptions::new().read(true).write(true).open("/dev/ptmx") {
            assert!(super::needs_owner(ptmx.as_raw_fd(), other).unwrap(), "a terminal");
        }
        assert!(super::needs_owner(9999, other).is_err(), "a closed descriptor");
    }

    /// `give_stdio` through real `fchown` calls: run as root, a pipe changes
    /// hands; run as anyone else, `fchown` gets EPERM and the start goes on,
    /// as in runc. /dev/null never changes, and a descriptor it can't
    /// inspect fails the start.
    #[test]
    fn give_stdio_gives_pipes_and_fails_only_on_unexpected_errors() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::MetadataExt;
        let owner = |fd: i32| std::fs::metadata(format!("/proc/self/fd/{fd}")).unwrap().uid();
        // SAFETY: a plain getter.
        let me = unsafe { libc::geteuid() };
        let other = me.wrapping_add(1);
        let (r, w) = super::sys::pipe().unwrap();
        let null = std::fs::File::open("/dev/null").unwrap();
        let null_owner = owner(null.as_raw_fd());
        super::give_stdio([r.as_raw_fd(), w.as_raw_fd(), null.as_raw_fd()], other).unwrap();
        let pipe_owner = if me == 0 { other } else { me };
        assert_eq!((owner(r.as_raw_fd()), owner(w.as_raw_fd()), owner(null.as_raw_fd())), (pipe_owner, pipe_owner, null_owner));
        assert!(super::give_stdio([9999, r.as_raw_fd(), w.as_raw_fd()], other).is_err(), "a closed descriptor");
    }

    #[test]
    fn only_namespace_and_mount_chown_errors_let_a_start_through() {
        for (errno, refused) in [(libc::EPERM, true), (libc::EINVAL, true), (libc::EROFS, true), (libc::EBADF, false), (libc::EIO, false)] {
            assert_eq!(super::chown_refused(&std::io::Error::from_raw_os_error(errno)), refused, "errno {errno}");
        }
    }

    /// A volume is filled from the image's directory as `apply_mount` reaches
    /// it: through `/proc/self/fd/N` of an O_PATH descriptor. The volume
    /// gets the directory's mode (not the link's 000) and its files.
    #[test]
    fn copy_tree_through_a_proc_fd_keeps_the_directory_mode() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let base = std::env::temp_dir().join(format!("ctrs-copy-tree-{}", std::process::id()));
        let (img, vol) = (base.join("img"), base.join("vol"));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(img.join("sub")).unwrap();
        std::fs::create_dir_all(&vol).unwrap();
        std::fs::write(img.join("conf"), b"hello").unwrap();
        std::fs::set_permissions(img.join("conf"), std::fs::Permissions::from_mode(0o640)).unwrap();
        std::fs::set_permissions(img.join("sub"), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink("conf", img.join("link")).unwrap();
        std::fs::set_permissions(&img, std::fs::Permissions::from_mode(0o751)).unwrap();

        let fd = super::inroot::open_root(&img).unwrap();
        let through = std::path::PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()));
        super::copy_tree(&through, &vol, &mut Default::default()).unwrap();

        let mode = |p: &std::path::Path| std::fs::symlink_metadata(p).unwrap().mode() & 0o7777;
        assert_eq!(mode(&vol), 0o751, "the volume takes the image directory's mode");
        assert_eq!(std::fs::metadata(&vol).unwrap().uid(), std::fs::metadata(&img).unwrap().uid());
        assert_eq!(std::fs::read(vol.join("conf")).unwrap(), b"hello");
        assert_eq!(mode(&vol.join("conf")), 0o640);
        assert_eq!(mode(&vol.join("sub")), 0o700);
        assert_eq!(std::fs::read_link(vol.join("link")).unwrap(), std::path::Path::new("conf"));
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Docker fills a volume with the image's files as they are. Here each had
    /// a new time, so that Python compiled every module again and make every
    /// target, and hard links became files of their own.
    #[test]
    fn a_volume_is_filled_with_the_images_times_links_and_pipes() {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let base = std::env::temp_dir().join(format!("ctrs-filltimes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (img, vol) = (base.join("img"), base.join("v/_data"));
        std::fs::create_dir_all(img.join("sub")).unwrap();
        std::fs::create_dir_all(&vol).unwrap();
        std::fs::write(img.join("a"), "a").unwrap();
        std::fs::hard_link(img.join("a"), img.join("sub/b")).unwrap();
        std::os::unix::fs::symlink("gone", img.join("link")).unwrap();
        super::super::layers::make_node(&img.join("pipe"), libc::S_IFIFO, 0o620, (0, 0)).unwrap();
        let named = super::sys::cstr(&img.join("a")).unwrap();
        // SAFETY: valid NUL-terminated names and a value of the length given.
        let labelled = unsafe { libc::setxattr(named.as_ptr(), c"user.note".as_ptr(), b"kept".as_ptr().cast(), 4, 0) } == 0;
        for (n, name) in ["a", "link", "pipe", "sub", "."].iter().enumerate() {
            super::super::layers::set_times(&img.join(name), libc::timespec { tv_sec: 1000 + n as i64, tv_nsec: 500 }).unwrap();
        }
        super::fill_volume(&img, &vol).unwrap();
        let meta = |p: &str| std::fs::symlink_metadata(vol.join(p)).unwrap();
        for (n, name) in ["a", "link", "pipe", "sub", "."].iter().enumerate() {
            assert_eq!((meta(name).mtime(), meta(name).mtime_nsec()), (1000 + n as i64, 500), "{name}");
        }
        assert_eq!((meta("a").ino(), meta("a").nlink()), (meta("sub/b").ino(), 2));
        assert!(meta("pipe").file_type().is_fifo() && meta("pipe").mode() & 0o7777 == 0o620);
        let (at, mut note) = (super::sys::cstr(&vol.join("a")).unwrap(), [0u8; 8]);
        // SAFETY: valid NUL-terminated names and a buffer of the length given.
        let n = unsafe { libc::getxattr(at.as_ptr(), c"user.note".as_ptr(), note.as_mut_ptr().cast(), note.len()) };
        assert!(!labelled || &note[..n as usize] == b"kept");
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// The disk was full at the first start. The second one took the part
    /// that was copied for a volume in use, and the program ran on it.
    #[test]
    fn a_volume_whose_fill_was_cut_short_is_filled_by_the_next_start() {
        // SAFETY: a plain getter.
        if unsafe { libc::geteuid() } != 0 {
            assert!(std::env::var_os("CI").is_none(), "needs root to mount a small disk");
            eprintln!("skipped: needs root to mount a small disk");
            return;
        }
        let base = std::env::temp_dir().join(format!("ctrs-fill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (img, disk) = (base.join("img"), base.join("disk"));
        std::fs::create_dir_all(img.join("sub")).unwrap();
        std::fs::create_dir_all(&disk).unwrap();
        for n in 0..8 {
            std::fs::write(img.join(format!("sub/{n}")), vec![b'0' + n; 100_000]).unwrap();
        }
        let at = super::sys::cstr(&disk).unwrap();
        let sized = |flags, size: &std::ffi::CStr| super::sys::mount(c"tmpfs", &at, c"tmpfs", flags, Some(size)).unwrap();
        sized(0, c"size=400k");
        let data = disk.join("v/_data");
        std::fs::create_dir_all(&data).unwrap();
        for _ in 0..2 {
            let full = super::fill_volume(&img, &data).unwrap_err();
            assert_eq!(full.raw_os_error(), Some(libc::ENOSPC), "a disk still full fails each start");
        }
        sized(libc::MS_REMOUNT, c"size=4m");
        std::fs::write(data.join("sub/mine"), "written since").unwrap();
        let filled = super::fill_volume(&img, &data);
        let files: Vec<(String, usize)> = std::fs::read_dir(data.join("sub")).unwrap().flatten().map(|e| (e.file_name().into_string().unwrap(), std::fs::read(e.path()).unwrap().len())).collect();
        // One in use is left alone, whatever its program deleted.
        std::fs::remove_file(data.join("sub/3")).unwrap();
        let again = super::fill_volume(&img, &data);
        let left = data.join("sub/3").exists();
        super::sys::umount_lazy(&disk).unwrap();
        std::fs::remove_dir_all(&base).unwrap();
        filled.unwrap();
        again.unwrap();
        let mut files = files;
        files.sort();
        let mut want: Vec<(String, usize)> = (0..8).map(|n| (n.to_string(), 100_000)).collect();
        want.push(("mine".into(), 13));
        assert_eq!(files, want, "every file of the image, whole, and what was there");
        assert!(!left, "a volume that was filled once is not filled again");
    }

    /// Docker's CLI takes its exit code from these words: 126 for
    /// "permission denied", 127 for a program that is not there.
    #[test]
    fn a_program_that_cannot_run_is_worded_as_runc_words_it() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;
        use super::NotRunnable;
        let dir = std::env::temp_dir().join(format!("ctrs-lookpath-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        let file = |name: &str, mode: u32| {
            let p = dir.join(name);
            std::fs::write(&p, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
            p
        };
        let c = |p: &std::path::Path| std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
        let plain = file("plain", 0o644);
        let tool = file("bin/tool", 0o755);
        file("bin/listed", 0o644);
        let path = [dir.join("bin").as_os_str().as_bytes().to_vec()];
        let err = |name: &std::ffi::CStr| super::look_path(name, &path).unwrap_err();
        let d = dir.display();
        assert_eq!(err(&c(&plain)), NotRunnable { why: format!("exec: \"{d}/plain\": permission denied") });
        assert_eq!(err(&c(&dir)), NotRunnable { why: format!("exec: \"{d}\": is a directory: permission denied") });
        assert_eq!(err(&c(&dir.join("nope"))), NotRunnable { why: format!("exec: \"{d}/nope\": stat {d}/nope: no such file or directory") });
        let under_a_file = err(&c(&plain.join("x")));
        assert!(under_a_file.why.starts_with(&format!("exec: \"{d}/plain/x\": stat {d}/plain/x: not a directory: Are you trying to mount")), "{}", under_a_file.why);
        assert_eq!(err(c"nope"), NotRunnable { why: "exec: \"nope\": executable file not found in $PATH".into() });
        assert_eq!(err(c"listed"), NotRunnable { why: "exec: \"listed\": executable file not found in $PATH".into() }, "a file on PATH that cannot run is passed over");
        assert_eq!(super::look_path(c"tool", &path), Ok(c(&tool)));
        assert_eq!(super::look_path(&c(&tool), &[]), Ok(c(&tool)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A start that fails on a child already gone reports what the child
    /// said, not the later step that noticed.
    #[test]
    fn a_start_failure_is_the_childs_own_reason() {
        use super::Refusal;
        assert_eq!(super::start_failure("ctrs: cannot start container: mount etc/hosts: mount /proc/self/fd/24: Not a directory (os error 20)\n"), Some(Refusal::Runc("mount etc/hosts: mount /proc/self/fd/24: Not a directory (os error 20)".into())));
        assert_eq!(super::start_failure("noise\nctrs: cannot start container: mount: boom\nmore"), Some(Refusal::Runc("mount: boom".into())));
        let unknown = super::start_failure("ctrs: the daemon refuses the container: unable to find user x: no matching entries in passwd file\n").unwrap();
        assert_eq!(unknown.start_error(), "unable to find user x: no matching entries in passwd file", "moby's own words, without runc's");
        assert_eq!(super::start_failure("hello from the program\n"), None);
        assert_eq!(super::start_failure("ctrs: cannot start container: \n"), None);
        assert_eq!(super::start_failure(""), None);
    }

    /// An image mount is the agent's to stack: read-only, from the image's
    /// layers as it lists them, with an optional directory or file of it alone.
    #[test]
    fn an_image_mount_keeps_its_layers_and_subpath_apart_from_a_drivers() {
        let image = super::Entry::parse("/run/ctrs/image-mounts/ab\t/img\tro,image\tsha256:11,sha256:22\tetc").unwrap();
        assert_eq!(image.image(), Some(("sha256:11,sha256:22", Some("etc"))));
        assert_eq!(image.subpath(), Some("etc"));
        assert!(image.has("ro") && !image.has("create"));
        assert_eq!(image.target.to_str().unwrap(), "img", "mounted under the container root");
        assert_eq!(image.driver(), None, "no driver mount of its own");
        let whole = super::Entry::parse("/run/ctrs/image-mounts/ab\t/img\tro,image\tsha256:11").unwrap();
        assert_eq!(whole.image(), Some(("sha256:11", None)));
        assert_eq!(whole.subpath(), None);
        // A volume is not an image mount, and its driver fields are not layers.
        let volume = super::Entry::parse("/var/lib/ctrs/volumes/v/_data\t/v\tcreate,copyup\tnfs4\tserver:/x\t1\taddr=10.0.0.1\tbox").unwrap();
        assert_eq!(volume.image(), None);
        assert_eq!(volume.driver(), Some(("nfs4", "server:/x", "1", "addr=10.0.0.1")));
        assert_eq!(volume.subpath(), Some("box"), "after the driver's fields");
        let bind = super::Entry::parse("/mnt/mac/x\t/etc\tcreate,ro").unwrap();
        assert_eq!((bind.image(), bind.driver(), bind.subpath()), (None, None, None));
        // Bad entries are refused before anything is mounted.
        assert!(super::Entry::parse("only-a-source").is_err());
        assert!(super::Entry::parse("p\timg\tro,image\tsha256:11").is_err());
        assert!(super::Entry::parse("p\t/a/../b\tro,image\tsha256:11").is_err());
    }

    #[test]
    fn mounts_go_parents_first_whatever_order_they_came_in() {
        let m = |t: &str| super::Mount {
            source: None,
            target: std::ffi::CString::new(t).unwrap(),
            ro: false,
            ro_kind: super::ReadOnly::Recursive,
            dir: true,
            copy_up: false,
            tmpfs_opts: None,
            tmpfs_flags: 0,
            recursive: true,
            propagation: super::Propagation::Private,
            tree: None,
        };
        let mut mounts = [m("app/node_modules"), m("app"), m("data"), m("app/cache/x"), m(".")];
        mounts.sort_by_key(|x| super::depth(&x.target));
        let order: Vec<_> = mounts.iter().map(|x| x.target.to_str().unwrap()).collect();
        assert_eq!(order, [".", "app", "data", "app/node_modules", "app/cache/x"]);
    }

    fn resolv(flags: u32, opts: &[&str], upstream: &[[u8; 4]]) -> String {
        let mut buf = Vec::new();
        let net = Net { bridge: "ctrs1", ip: [10, 5, 0, 2], prefix: 24, gateway: [10, 5, 0, 1], extra_hosts: &[], dns_names: &[], opts };
        encode_run(&mut buf, "c1", &[], &["sh"], &[], "/", "", "c1", flags, net, &[], &Limits::default(), 0, &[] as &[&str]);
        let Ok(Msg::Run(spec)) = decode(&buf) else { panic!() };
        super::resolv_conf(&spec, upstream, (flags & run_flags::DNS_GATEWAY != 0).then_some(super::super::dns::EMBEDDED), None)
    }

    #[test]
    fn resolv_conf_follows_the_dns_settings() {
        let opts = ["nameserver=8.8.8.8", "search=corp.example", "search=.", "option=ndots:2", "option=timeout:1"];
        // A user network keeps the gateway's DNS, which forwards to 8.8.8.8.
        assert_eq!(resolv(run_flags::DNS_GATEWAY, &opts, &[[192, 168, 64, 1]]), "nameserver 127.0.0.11\nsearch corp.example\noptions ndots:2 timeout:1\n");
        // The default bridge and host networks get the servers themselves.
        assert_eq!(resolv(0, &opts, &[[192, 168, 64, 1]]), "nameserver 8.8.8.8\nsearch corp.example\noptions ndots:2 timeout:1\n");
        assert_eq!(resolv(0, &[], &[[192, 168, 64, 1]]), "nameserver 192.168.64.1\n");
    }

    #[test]
    fn a_resolver_at_one_of_the_hosts_own_addresses_goes_through_the_agent() {
        let mut buf = Vec::new();
        let net = Net { bridge: "ctrs0", ip: [172, 17, 0, 2], prefix: 16, gateway: [172, 17, 0, 1], extra_hosts: &[], dns_names: &[], opts: &[] };
        encode_run(&mut buf, "c1", &[], &["sh"], &[], "/", "", "c1", 0, net, &[], &Limits::default(), 0, &[] as &[&str]);
        let Ok(Msg::Run(spec)) = decode(&buf) else { panic!() };
        // TEST-NET-3: no machine running the tests has it.
        assert!(!super::embedded_dns(&spec, &[[203, 0, 113, 53]], false), "a resolver elsewhere is asked directly");
        assert!(!super::embedded_dns(&spec, &[], false), "no resolver: the public fallback, not the agent");
    }

    #[test]
    fn in_the_vm_the_default_bridge_goes_through_the_agent() {
        let spec_with = |flags: u32, opts: &[&str], f: &dyn Fn(&ctrs_proto::RunSpec<'_>)| {
            let mut buf = Vec::new();
            let net = Net { bridge: "ctrs0", ip: [172, 17, 0, 2], prefix: 16, gateway: [172, 17, 0, 1], extra_hosts: &[], dns_names: &[], opts };
            encode_run(&mut buf, "c1", &[], &["sh"], &[], "/", "", "c1", flags, net, &[], &Limits::default(), 0, &[] as &[&str]);
            let Ok(Msg::Run(spec)) = decode(&buf) else { panic!() };
            f(&spec);
        };
        let gateway = [[192, 168, 64, 1]];
        spec_with(0, &[], &|s| assert!(super::embedded_dns(s, &gateway, true), "so a refused gateway can fall back to the host"));
        spec_with(0, &["nameserver=8.8.8.8"], &|s| assert!(!super::embedded_dns(s, &gateway, true), "--dns servers are asked directly"));
        spec_with(run_flags::NET_HOST, &[], &|s| assert!(!super::embedded_dns(s, &gateway, true), "host networking keeps the VM's resolv.conf"));
        // Named by the bridge's gateway, not 127.0.0.11: builders keep it
        // for their steps rather than swapping in 8.8.8.8.
        spec_with(0, &[], &|s| assert_eq!(super::embedded_address(s, true), [172, 17, 0, 1]));
        spec_with(0, &[], &|s| assert_eq!(super::resolv_conf(s, &gateway, Some(super::embedded_address(s, true)), None), "nameserver 172.17.0.1\n"));
        // A user network keeps Docker's 127.0.0.11, as does a Linux host.
        spec_with(run_flags::DNS_GATEWAY, &[], &|s| assert_eq!(super::embedded_address(s, true), super::super::dns::EMBEDDED));
        spec_with(0, &[], &|s| assert_eq!(super::embedded_address(s, false), super::super::dns::EMBEDDED));
    }

    #[test]
    fn macs_parse() {
        assert_eq!(super::net::parse_mac("02:42:ac:11:00:02"), Some([2, 0x42, 0xac, 0x11, 0, 2]));
        assert_eq!(super::net::mac_for([172, 17, 0, 2]), [2, 0x42, 0xac, 0x11, 0, 2]);
        assert_eq!(super::net::parse_mac("02:42:ac:11:00"), None);
        assert_eq!(super::net::parse_mac("02:42:ac:11:00:02:03"), None);
    }
}
