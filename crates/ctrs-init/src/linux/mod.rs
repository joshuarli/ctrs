mod agent;
mod cgroup;
mod container;
mod devices;
mod copy;
mod data_disk;
mod dns;
mod firewall;
mod fsview;
mod fsnotify;
mod hostopts;
mod initlayer;
mod inroot;
mod layers;
mod memory;
mod net;
mod netlink;
mod pid1;
mod ps;
mod relay;
mod seccomp;
mod sys;
mod syscalls;
mod transport;
mod trim;
mod usage;
mod usage_worker;
mod volmount;
#[path = "../../../../guest/host_volume.rs"]
mod host_volume;
#[path = "../../../../guest/ext4.rs"]
mod ext4;

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use ctrs_proto::{HOST_PORT, Hello, Msg, PROTOCOL};

use sys::{boottime_ns, check, mount};

const DATA: &str = "/var/lib/ctrs";

pub fn main() {
    if pid1::invoked() {
        pid1::main();
    }
    let init_start_ns = boottime_ns();
    let result = run(init_start_ns);
    if let Err(e) = &result {
        // Nothing above us can handle this; say why on the console and stop.
        eprintln!("ctrs-init: {e}");
    }
    if transport::is_host_process() {
        std::process::exit(i32::from(result.is_err()));
    }
    power_off();
}

fn run(init_start_ns: u64) -> io::Result<()> {
    let paths = if transport::is_host_process() {
        // On a Linux host: the host's kernel filesystems, network and clock.
        host_dirs()?
    } else {
        leave_initramfs()?;
        mount_kernel_filesystems()?;
        // Shared, as Docker Desktop's VM is: a bind with `rshared` or
        // `rslave` propagation then has a peer to propagate with. Each
        // container makes its own copy private before it mounts anything.
        sys::remount(c"/", libc::MS_REC | libc::MS_SHARED)?;
        sys::sethostname(b"ctrs")?;
        // Containers may bind the VM's /etc/hostname, as on a Linux host.
        let _ = std::fs::write("/etc/hostname", "ctrs\n");
        sys::loopback_up()?;
        data_dirs()?
    };

    let served = serve(&paths, init_start_ns);
    if transport::is_host_process() {
        // However the agent stops (Shutdown, its daemon gone, SIGTERM, an
        // error), nothing of the engine stays behind on a Linux host.
        container::sweep(&paths, &paths.cgroup);
        net::remove_host_network();
    }
    served
}

fn serve(paths: &container::Paths, init_start_ns: u64) -> io::Result<()> {
    let mut conn = dial_host()?;
    let memory = memory::Snapshot::read();
    let mem_total_kib = memory.total_kib();
    let mem_available_kib = memory.available_kib();
    let mut out = Vec::with_capacity(256);
    Msg::Hello(Hello { protocol: PROTOCOL, init_start_ns, ready_ns: boottime_ns(), mem_total_kib, mem_available_kib })
        .encode(&mut out);
    conn.write_all(&out)?;
    agent::serve(conn, paths)
}

/// Re-roots PID 1 onto a tmpfs. The kernel refuses pivot_root while the
/// current root is the initramfs, and containers need pivot_root (chroot
/// alone can be escaped). This is what switch_root does for normal systems.
fn leave_initramfs() -> io::Result<()> {
    sys::mkdir(c"/root", 0o755);
    mount(c"root", c"/root", c"tmpfs", 0, Some(c"mode=0755"))?;
    // /lib/modules for containers that bind it (kind does); the kernel has
    // no modules, so it stays empty.
    for d in [c"/root/dev", c"/root/proc", c"/root/sys", c"/root/run", c"/root/tmp", c"/root/etc", c"/root/var", c"/root/lib", c"/root/lib/modules"] {
        sys::mkdir(d, 0o755);
    }
    // `--init` containers bind this binary as /sbin/docker-init; this bind
    // is where they find it once the initramfs is out of reach. The file
    // stays linked: the kernel binds no unlinked file, and unlinking it would
    // free nothing while the agent runs from it.
    sys::mkdir(c"/root/sbin", 0o755);
    std::fs::File::create("/root/sbin/docker-init")?;
    mount(c"/init", c"/root/sbin/docker-init", c"none", libc::MS_BIND, None)?;
    // SAFETY: plain path syscalls with valid NUL-terminated strings.
    unsafe {
        check(libc::chdir(c"/root".as_ptr()) as _, "chdir /root")?;
        check(libc::mount(c".".as_ptr(), c"/".as_ptr(), std::ptr::null(), libc::MS_MOVE, std::ptr::null()) as _, "move root")?;
        check(libc::chroot(c".".as_ptr()) as _, "chroot")?;
        check(libc::chdir(c"/".as_ptr()) as _, "chdir /")?;
    }
    // The console descriptors were opened from the old root's /dev/console
    // and keep working; nothing else refers to the initramfs any more.
    Ok(())
}

fn mount_kernel_filesystems() -> io::Result<()> {
    let nosuid_nodev_noexec = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    let m = |src, target: &std::ffi::CStr, fstype, flags, data| {
        sys::mkdir(target, 0o755);
        mount(src, target, fstype, flags, data)
    };
    m(c"proc", c"/proc", c"proc", nosuid_nodev_noexec, None)?;
    m(c"sysfs", c"/sys", c"sysfs", nosuid_nodev_noexec, None)?;
    m(c"devtmpfs", c"/dev", c"devtmpfs", libc::MS_NOSUID, Some(c"mode=0755"))?;
    m(c"devpts", c"/dev/pts", c"devpts", libc::MS_NOSUID | libc::MS_NOEXEC, Some(c"ptmxmode=0666,mode=0620"))?;
    m(c"shm", c"/dev/shm", c"tmpfs", libc::MS_NOSUID | libc::MS_NODEV, Some(c"mode=1777"))?;
    m(c"cgroup2", c"/sys/fs/cgroup", c"cgroup2", nosuid_nodev_noexec, Some(c"nsdelegate,memory_recursiveprot"))?;
    m(c"run", c"/run", c"tmpfs", libc::MS_NOSUID | libc::MS_NODEV, Some(c"mode=0755"))?;
    m(c"tmp", c"/tmp", c"tmpfs", libc::MS_NOSUID | libc::MS_NODEV, Some(c"mode=1777"))?;
    Ok(())
}

/// On a Linux host: images and containers under /var/lib/ctrs, as in the
/// VM, and containers under the `ctrs` cgroup.
///
/// /var/lib/ctrs is 0710 (the ctrs group may pass through it, no one may
/// list it) and what is under it 0700: layer contents and container
/// directories are root's; containers reach them through their mounts. An
/// existing tree is tightened too, in case an older build left it 0755.
/// The umask is set here, not inherited: the unit's UMask=0027 is right for
/// the daemon, but the files this process makes for containers (their
/// /etc/hosts and resolv.conf, bind-mount targets, new volumes) and the
/// umask the containers' own processes start with must stay conventional
/// (022), or nothing running as a non-root user in a container could read
/// its own resolv.conf.
fn host_dirs() -> io::Result<container::Paths> {
    // SAFETY: umask only changes this process's file-creation mask.
    unsafe { libc::umask(0o022) };
    let root = PathBuf::from(DATA);
    let mkdir = |p: &std::path::Path, mode: u32| -> io::Result<()> {
        std::fs::create_dir_all(p)?;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))
    };
    mkdir(&root, 0o710)?;
    mkdir(&root.join("volumes"), 0o700)?;
    take_over(&root)?;
    let paths = container::Paths { layers: root.join("layers"), containers: root.join("containers"), cgroup: host_cgroup()? };
    mkdir(&paths.layers, 0o700)?;
    mkdir(&paths.containers, 0o700)?;
    // What an agent that died uncleanly left running: under the cgroup it
    // used (recorded below), and under this one.
    let record = root.join("agent.cgroup");
    if let Ok(old) = std::fs::read_to_string(&record) {
        let old = PathBuf::from(old.trim());
        if old != paths.cgroup && old.starts_with("/sys/fs/cgroup") {
            container::sweep(&paths, &old);
        }
    }
    container::sweep(&paths, &paths.cgroup);
    std::fs::write(&record, paths.cgroup.as_os_str().as_encoded_bytes())?;
    std::env::set_current_dir(&paths.layers)?;
    Ok(paths)
}

/// The lock on a Linux host's data directory, held while the agent runs.
static AGENT_LOCK: std::sync::OnceLock<File> = std::sync::OnceLock::new();

/// How long an agent starting now waits for the lock while another engine
/// runs (its agent's daemon answers): a daemon still shutting down, or a
/// restart racing it. Past this, starting fails and says why rather than
/// failing later on its sockets and ports.
const LIVE_WAIT: std::time::Duration = std::time::Duration::from_secs(8);

/// How long it waits while an orphan holds it (the daemon that ran it is
/// gone). That agent is on its way out, stopped with SIGTERM and then
/// SIGKILL; but a signal does not reach a process inside uninterruptible
/// I/O, where an agent writing container roots back on a busy disk sits in
/// `sync_filesystem`. The write-back ends on its own, and the
/// newcomer takes the store then rather than booting nothing.
const ORPHAN_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

/// How long an orphan gets between SIGTERM, which lets it clean up, and
/// SIGKILL.
const ORPHAN_TERM_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// How often a wait is said on the console, so a slow start shows why.
const SAY_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// One agent per data directory on a Linux host: takes `agent.lock` (an
/// flock, released when the process ends however it ends). An agent that
/// still holds it is stopped if its daemon is gone (an orphan: SIGTERM, so
/// it cleans up, then SIGKILL) and waited for: [`ORPHAN_WAIT`] while it lets
/// go from uninterruptible I/O, [`LIVE_WAIT`] for one whose daemon still
/// answers. If it stays, starting fails and says why rather than failing
/// later on its sockets and ports.
fn take_over(root: &std::path::Path) -> io::Result<()> {
    // SAFETY: signalling the process that holds our data directory's lock.
    take_over_from(root, &|pid, signal| {
        unsafe { libc::kill(pid, signal) };
    })
}

/// `take_over`, with the signals it sends delivered through `signal`: a test
/// stands in for a holder inside uninterruptible I/O, where a signal is
/// queued and not acted on until the I/O returns.
fn take_over_from(root: &std::path::Path, signal: &dyn Fn(libc::pid_t, libc::c_int)) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let path = root.join("agent.lock");
    let mut file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).open(&path)?;
    let locked = |f: &File| {
        // SAFETY: flock on a descriptor we own.
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
    };
    let start = std::time::Instant::now();
    let (mut signalled, mut killed, mut said) = (None, false, None);
    while !locked(&file) {
        let mut text = String::new();
        let _ = (&file).read_to_string(&mut text);
        let _ = std::io::Seek::rewind(&mut file);
        let old: libc::pid_t = text.trim().parse().unwrap_or(0);
        let daemon = parent_of(old);
        let orphan = old > 0 && !daemon.is_some_and(is_daemon);
        let waited = start.elapsed();
        if orphan && signalled.is_none() {
            eprintln!("ctrs-init: stopping agent {old}, left running by a daemon that is gone");
            signal(old, libc::SIGTERM);
            signalled = Some(waited);
        } else if orphan && !killed && signalled.is_some_and(|t| waited - t > ORPHAN_TERM_WAIT) {
            signal(old, libc::SIGKILL);
            killed = true;
        }
        if said.is_none_or(|t| waited - t >= SAY_EVERY) {
            eprintln!("ctrs-init: waiting {} s for agent {old} to let go of the data root (daemon {})", waited.as_secs(), daemon.unwrap_or(0));
            said = Some(waited);
        }
        if waited > if orphan { ORPHAN_WAIT } else { LIVE_WAIT } {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("another ctrs engine is running on this machine (agent {old}, daemon {}): stop it first", daemon.unwrap_or(0)),
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    file.set_len(0)?;
    use std::os::unix::fs::FileExt;
    file.write_all_at(format!("{}\n", std::process::id()).as_bytes(), 0)?;
    let _ = AGENT_LOCK.set(file);
    Ok(())
}

/// A live process's parent, from /proc/<pid>/stat.
fn parent_of(pid: libc::pid_t) -> Option<libc::pid_t> {
    if pid <= 0 {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // pid (comm) state ppid …; comm may hold spaces and parentheses.
    stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
}

/// Whether a process is a `ctrs daemon` (by its arguments: the binary may
/// have any name). PID 1 or a subreaper adopting an orphan is not.
fn is_daemon(pid: libc::pid_t) -> bool {
    pid > 1 && std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|c| c.split(|b| *b == 0).any(|a| a == b"daemon"))
}

/// The cgroup containers go under on a Linux host, chosen as dockerd and
/// containerd choose theirs on cgroup v2:
///
/// - In a cgroup delegated to ctrs (a systemd service with `Delegate=yes`,
///   or one made for it that holds only the daemon and this agent): those
///   processes, and no others, move to its `ctrs-host` leaf, so it can hand
///   controllers down; containers go in its `ctrs`.
/// - At the root of a cgroup namespace that holds processes (ctrs inside a
///   container): they move to a `ctrs-host` leaf, as Docker-in-Docker's
///   entrypoint does; containers go in `ctrs` beside it.
/// - Anywhere else (a login session, WSL's `init.scope`: cgroups shared
///   with processes that are not ctrs's): nothing moves, and containers go
///   in `ctrs` at the top of the hierarchy, as dockerd's cgroupfs driver
///   puts them in `docker`. Moving every process of a shared cgroup took
///   WSL's own along, one level deeper on every start.
///
/// Started again from inside a `ctrs-host` leaf (the daemon stays there
/// when its agent restarts), it is not nested again.
fn host_cgroup() -> io::Result<PathBuf> {
    let own = std::fs::read_to_string("/proc/self/cgroup")?;
    let rel = own.lines().find_map(|l| l.strip_prefix("0::")).unwrap_or("/").trim().trim_start_matches('/').to_owned();
    let root = PathBuf::from("/sys/fs/cgroup");
    if !root.join("cgroup.controllers").exists() {
        mount_cgroup2(&root)?;
    }
    let own = root.join(&rel);
    let mut base = own.clone();
    while base != root && base.file_name().is_some_and(|n| n == "ctrs-host") {
        base.pop();
    }
    let procs = |dir: &std::path::Path| -> Vec<String> {
        std::fs::read_to_string(dir.join("cgroup.procs")).unwrap_or_default().lines().map(str::to_owned).collect()
    };
    // Moves processes to the leaf beside the containers' cgroup.
    let to_leaf = |pids: Vec<String>| {
        let leaf = base.join("ctrs-host");
        let _ = std::fs::create_dir(&leaf);
        for pid in pids {
            let _ = std::fs::write(leaf.join("cgroup.procs"), pid);
        }
    };
    let base = if base == root {
        // Only the hierarchy's true root (which has no cgroup.type) may hold
        // processes and hand out controllers; a namespace's root is not it.
        if root.join("cgroup.type").exists() {
            to_leaf(procs(&root));
        }
        root
    } else if delegated(&own, &procs(&own)) {
        if own != base.join("ctrs-host") {
            to_leaf(procs(&own));
        }
        base
    } else {
        root
    };
    let ctrs = base.join("ctrs");
    containers_cgroup(&ctrs);
    Ok(ctrs)
}

/// Makes the cgroup containers go under, with the controllers handed down
/// to it and from it. Also when a container starts and it is gone: systemd
/// removes a stopped service's cgroups when it sees them empty, and on a
/// restart that can land after the new agent made this one, still empty
/// (Fedora 44's systemd 259 did); `ctrs-host`, which holds the daemon,
/// stays, and every container start then failed with ENOENT.
pub fn containers_cgroup(ctrs: &std::path::Path) {
    let _ = std::fs::create_dir(ctrs);
    let Some(base) = ctrs.parent() else { return };
    for c in ["+cpu", "+memory", "+pids", "+cpuset", "+io"] {
        let _ = std::fs::write(base.join("cgroup.subtree_control"), c);
        let _ = std::fs::write(ctrs.join("cgroup.subtree_control"), c);
    }
}

/// `ip netns exec` mounts a fresh /sys for its network namespace, without
/// the cgroup tree, and every container start then failed with ENOENT. An
/// empty /sys/fs/cgroup gets cgroup2 mounted on it (in that command's
/// private mount namespace, so nothing outside changes); anything else
/// there (cgroup v1) fails the start now, saying why.
fn mount_cgroup2(root: &std::path::Path) -> io::Result<()> {
    let empty = std::fs::read_dir(root).map(|mut d| d.next().is_none());
    match empty {
        Ok(true) => mount(c"cgroup2", c"/sys/fs/cgroup", c"cgroup2", libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC, None)
            .map_err(|e| io::Error::new(e.kind(), format!("/sys/fs/cgroup has no cgroup tree (ip netns exec remounts /sys) and mounting cgroup2 there failed: {e}"))),
        Ok(false) => Err(io::Error::new(io::ErrorKind::Unsupported, "ctrs needs cgroup v2 at /sys/fs/cgroup (this machine has cgroup v1 or a hybrid tree there)")),
        Err(e) => Err(io::Error::new(e.kind(), format!("/sys/fs/cgroup: {e}; ctrs needs cgroup v2 mounted there"))),
    }
}

/// Whether the agent's cgroup is ctrs's own: a systemd service's (with
/// `Delegate=yes`, the whole cgroup is the service's), or one holding no
/// process but this agent and its parent, the daemon.
fn delegated(own: &std::path::Path, pids: &[String]) -> bool {
    if own.extension().is_some_and(|e| e == "service") {
        return true;
    }
    let (me, parent) = (std::process::id().to_string(), std::os::unix::process::parent_id().to_string());
    pids.iter().all(|p| *p == me || *p == parent)
}

fn data_dirs() -> io::Result<container::Paths> {
    sys::mkdir(c"/var/lib", 0o755);
    sys::mkdir(c"/var/lib/ctrs", 0o755);
    let writable = match data_disk::mount()? {
        data_disk::Mounted::Writable => {
            grow_data_filesystem()?;
            true
        }
        data_disk::Mounted::ReadOnly(errors) => {
            eprintln!("ctrs-init: the data disk records {}: it is mounted read-only until `ctrs engine repair-disk` repairs it", errors.summary());
            false
        }
    };
    // The Mac's filesystem over virtiofs, for bind mounts.
    sys::mkdir(c"/mnt", 0o755);
    sys::mkdir(c"/mnt/mac", 0o755);
    if let Err(e) = mount(c"ctrs-mac", c"/mnt/mac", c"virtiofs", libc::MS_NOATIME, None) {
        eprintln!("ctrs-init: no Mac file share ({e}); bind mounts of Mac paths will fail");
    }
    if writable {
        data_disk::guard();
    }
    // An x86-64 guest (Intel Macs, WSL2) runs amd64 binaries natively.
    #[cfg(target_arch = "aarch64")]
    rosetta();
    std::fs::create_dir_all(format!("{DATA}/volumes"))?;
    let root = PathBuf::from(DATA);
    let paths = container::Paths {
        layers: root.join("layers"),
        containers: root.join("containers"),
        cgroup: PathBuf::from("/sys/fs/cgroup/ctrs"),
    };
    std::fs::create_dir_all(&paths.layers)?;
    std::fs::create_dir_all(&paths.containers)?;
    // Stopped containers keep their writable layers across boots; the host
    // sends `Retain` with the ones it still knows about, and the rest go.
    let _ = std::fs::create_dir(&paths.cgroup);
    // cpu, memory and pids for limits; cpuset and io so containers that
    // run their own containers (Kubernetes, Docker in Docker) find them.
    sys::write_file("/sys/fs/cgroup/cgroup.subtree_control", "+cpu +memory +pids")?;
    sys::write_file("/sys/fs/cgroup/ctrs/cgroup.subtree_control", "+cpu +memory +pids")?;
    for c in ["+cpuset", "+io"] {
        let _ = sys::write_file("/sys/fs/cgroup/cgroup.subtree_control", c);
        let _ = sys::write_file("/sys/fs/cgroup/ctrs/cgroup.subtree_control", c);
    }
    // Overlay lower dirs are given relative to the layer store.
    std::env::set_current_dir(&paths.layers)?;
    Ok(paths)
}

fn grow_data_filesystem() -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let mut disk = File::open("/dev/vda")?;
    let geometry = ext4::geometry(&mut disk)?;
    let mut device_bytes = 0u64;
    // SAFETY: BLKGETSIZE64 writes one u64 through the valid pointer for this open block device.
    check(unsafe { libc::ioctl(disk.as_raw_fd(), libc::_IOR::<usize>(0x12, 114), &mut device_bytes) } as _, "data disk capacity")?;
    let blocks = device_bytes / geometry.block_bytes;
    let target = blocks * geometry.block_bytes;
    if target < geometry.filesystem_bytes {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "data disk is shorter than its ext4 filesystem"));
    }
    if target == geometry.filesystem_bytes {
        return Ok(());
    }
    let root = File::open(DATA)?;
    // SAFETY: EXT4_IOC_RESIZE_FS takes a pointer to one u64 block count for this mounted filesystem.
    check(unsafe { libc::ioctl(root.as_raw_fd(), libc::_IOW::<u64>(b'f' as u32, 16), &blocks) } as _, "resize data filesystem")?;
    // SAFETY: root owns a live descriptor for the data filesystem.
    check(unsafe { libc::syncfs(root.as_raw_fd()) } as _, "sync resized data filesystem")?;
    let grown = ext4::geometry(&mut disk)?;
    if grown.block_bytes != geometry.block_bytes || grown.filesystem_bytes != target {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "resized data filesystem geometry differs from its device"));
    }
    eprintln!("ctrs-init: expanded data filesystem from {} to {target} bytes", geometry.filesystem_bytes);
    Ok(())
}

/// x86-64 Linux binaries through Rosetta, when the Mac shares it: amd64
/// images then run as they do on Docker Desktop and OrbStack. The `F` flag
/// opens the interpreter now, so it works inside every container's mounts.
#[cfg(target_arch = "aarch64")]
fn rosetta() {
    sys::mkdir(c"/run/rosetta", 0o755);
    if mount(c"rosetta", c"/run/rosetta", c"virtiofs", libc::MS_RDONLY, None).is_err() {
        return;
    }
    if let Err(e) = mount(c"binfmt_misc", c"/proc/sys/fs/binfmt_misc", c"binfmt_misc", 0, None) {
        eprintln!("ctrs-init: no binfmt_misc ({e}); amd64 images will not run");
        return;
    }
    const X86_64: &str = concat!(
        ":rosetta:M::",
        r"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x02\x00\x3e\x00",
        ":",
        r"\xff\xff\xff\xff\xff\xfe\xfe\x00\xff\xff\xff\xff\xff\xff\xff\xff\xfe\xff\xff\xff",
        ":/run/rosetta/rosetta:CF",
    );
    if let Err(e) = sys::write_file("/proc/sys/fs/binfmt_misc/register", X86_64) {
        eprintln!("ctrs-init: registering Rosetta: {e}");
    }
}

fn dial_host() -> io::Result<File> {
    // The host registers its listener before the VM starts, so the first
    // attempt normally succeeds. Retry briefly in case the vsock device is
    // still being probed.
    let mut last = io::Error::from(io::ErrorKind::NotConnected);
    for attempt in 0..200 {
        match transport::dial(HOST_PORT) {
            Ok(sock) => return Ok(File::from(sock)),
            Err(e) => last = e,
        }
        if attempt > 0 && attempt % 50 == 0 {
            eprintln!("ctrs-init: still dialing host: {last}");
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    Err(io::Error::new(last.kind(), format!("dial host: {last}")))
}

fn power_off() -> ! {
    // SAFETY: sync and reboot take no pointers.
    unsafe {
        libc::sync();
        libc::reboot(libc::LINUX_REBOOT_CMD_POWER_OFF);
    }
    // reboot only returns on failure; PID 1 must never exit.
    loop {
        // SAFETY: pause takes no arguments.
        unsafe { libc::pause() };
    }
}

#[cfg(test)]
mod take_over_tests {
    use std::time::{Duration, Instant};

    use super::{LIVE_WAIT, ORPHAN_WAIT, is_daemon, parent_of, take_over_from};

    /// Where the tests run the previous agent: a data root of their own.
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ctrs-take-over-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn recorded(root: &std::path::Path) -> libc::pid_t {
        std::fs::read_to_string(root.join("agent.lock")).unwrap_or_default().trim().parse().unwrap_or(0)
    }

    /// The lock, opened as the agent opens it, and whether it is free.
    fn lock_is_free(root: &std::path::Path) -> bool {
        use std::os::fd::AsRawFd;
        let path = root.join("agent.lock");
        let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path).unwrap();
        // SAFETY: flock on a descriptor this call owns.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return false;
        }
        // SAFETY: as above; this releases only this probe's lock.
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        true
    }

    /// The previous agent, as the tests start it: it takes the data root's
    /// lock, records its pid in the file, and holds it for
    /// `CTRS_TEST_LOCK_HOLD_MS`, then goes, as an agent writing a container's
    /// roots back to a busy disk does. It does nothing unless a take-over
    /// test started it.
    #[test]
    fn the_previous_agent_holds_the_lock() {
        let (Some(root), Ok(hold)) = (std::env::var_os("CTRS_TEST_LOCK_ROOT"), std::env::var("CTRS_TEST_LOCK_HOLD_MS")) else {
            return;
        };
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::FileExt;
        let root = std::path::PathBuf::from(root);
        let pid = std::process::id();
        let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(root.join("agent.lock")).unwrap();
        file.set_len(0).unwrap();
        file.write_all_at(format!("{pid}\n").as_bytes(), 0).unwrap();
        // SAFETY: flock on a descriptor this process owns.
        assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0, "the lock is free for the first agent");
        std::thread::sleep(Duration::from_millis(hold.parse().unwrap()));
        drop(file);
    }

    /// Waits for that agent to have recorded its pid and taken the lock.
    fn wait_until_held(root: &std::path::Path) -> libc::pid_t {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(20) {
            let pid = recorded(root);
            if pid > 0 && !lock_is_free(root) {
                return pid;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("no agent took {} in 20 s", root.join("agent.lock").display());
    }

    /// An agent whose daemon is gone: started by a shell that exits at once,
    /// so the agent is left to the machine, as after its daemon stopped.
    fn start_an_orphaned_agent(root: &std::path::Path, hold: Duration) {
        let exe = std::env::current_exe().unwrap();
        let status = std::process::Command::new("sh")
            .args(["-c", r#""$0" --exact linux::take_over_tests::the_previous_agent_holds_the_lock >/dev/null 2>&1 & exit 0"#])
            .arg(&exe)
            .env("CTRS_TEST_LOCK_ROOT", root)
            .env("CTRS_TEST_LOCK_HOLD_MS", hold.as_millis().to_string())
            .status()
            .unwrap();
        assert!(status.success(), "starting the previous agent: {status}");
    }

    /// An agent whose daemon is alive: started by a shell that stays, with
    /// `daemon` among its arguments, as `ctrs daemon` has.
    fn start_an_agent_of_a_live_daemon(root: &std::path::Path, hold: Duration) -> std::process::Child {
        let exe = std::env::current_exe().unwrap();
        std::process::Command::new("sh")
            .args(["-c", r#""$1" --exact linux::take_over_tests::the_previous_agent_holds_the_lock >/dev/null 2>&1 & wait"#, "ctrs"])
            .arg(&exe)
            .arg("daemon")
            .env("CTRS_TEST_LOCK_ROOT", root)
            .env("CTRS_TEST_LOCK_HOLD_MS", hold.as_millis().to_string())
            .spawn()
            .unwrap()
    }

    /// A newcomer whose holder is an orphan waits for the data root instead
    /// of giving up at the live engine's window: that agent is on its way
    /// out, and on a busy disk it sits in uninterruptible I/O, where no
    /// signal reaches it, until the write-back ends.
    #[test]
    fn a_newcomer_takes_over_once_an_orphaned_agent_lets_go() {
        let root = scratch("orphaned");
        let hold = Duration::from_secs(10);
        start_an_orphaned_agent(&root, hold);
        let old = wait_until_held(&root);
        let daemon = parent_of(old);
        assert!(old > 0 && !daemon.is_some_and(is_daemon), "the holder was left by a daemon that is gone (agent {old}, daemon {daemon:?})");

        // No signal reaches it: it is in uninterruptible I/O.
        let signals = std::cell::RefCell::new(Vec::new());
        let start = Instant::now();
        take_over_from(&root, &|pid, signal| signals.borrow_mut().push((pid, signal))).unwrap();
        let waited = start.elapsed();
        assert!(waited >= hold - Duration::from_secs(1), "the newcomer waited for the holder, not the live engine's window: {waited:?}");
        assert_eq!(*signals.borrow(), [(old, libc::SIGTERM), (old, libc::SIGKILL)], "stopped on the way out, not refused");
        assert_eq!(recorded(&root), std::process::id() as libc::pid_t, "the lock is the newcomer's");
        assert!(!lock_is_free(&root), "and it is held while the newcomer runs");
    }

    /// An agent whose daemon is alive is another engine: the newcomer must
    /// not take the data root from it, and says so rather than failing later
    /// on its sockets and ports.
    #[test]
    fn a_newcomer_refuses_an_agent_of_a_live_daemon() {
        let root = scratch("live");
        let mut daemon = start_an_agent_of_a_live_daemon(&root, Duration::from_secs(60));
        let old = wait_until_held(&root);
        let parent = parent_of(old);
        assert!(parent.is_some_and(is_daemon), "the holder's daemon is alive (agent {old}, daemon {parent:?})");

        let signalled = std::cell::Cell::new(0);
        let start = Instant::now();
        let e = take_over_from(&root, &|_, _| signalled.set(signalled.get() + 1)).unwrap_err();
        let waited = start.elapsed();
        assert_eq!(e.kind(), std::io::ErrorKind::AddrInUse, "{e}");
        assert!(e.to_string().contains("another ctrs engine is running on this machine"), "{e}");
        assert!(e.to_string().contains(&format!("agent {old}")), "the refusal names the engine: {e}");
        assert!(waited >= LIVE_WAIT - Duration::from_secs(1), "a daemon still shutting down is waited for: {waited:?}");
        assert!(waited < ORPHAN_WAIT, "a live daemon's agent is not waited for as an orphan is: {waited:?}");
        assert_eq!(signalled.get(), 0, "a live engine's agent is not signalled");

        // The test's own agents: the shell that holds `daemon` in its
        // arguments, and the agent it started.
        // SAFETY: signalling the two processes this test started.
        unsafe { libc::kill(old, libc::SIGKILL) };
        let _ = daemon.kill();
        let _ = daemon.wait();
    }
}
