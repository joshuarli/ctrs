//! A running ctrs guest: the VM plus the agent connection, with boot timings.

// Parts of this serve only the Mac (the window, boot timings).
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
#[cfg(target_os = "macos")]
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::time::Duration;

use ctrs_proto::{HEADER, Hello, Msg};
use ctrs_vmm::{Config, Event, Vm};

#[cfg(target_os = "macos")]
#[path = "../../../guest/disk_capacity.rs"]
mod disk_capacity;
#[cfg(target_os = "macos")]
#[path = "../../../guest/ext4.rs"]
pub(crate) mod ext4;
#[cfg(target_os = "macos")]
#[path = "../../../guest/host_volume.rs"]
pub(crate) mod host_volume;

#[derive(Debug, Default)]
pub struct BootOptions {
    /// Send the guest console to stdout.
    pub console: bool,
    /// Keep the guest console in a file, replacing the previous boot's file
    /// (the pre-capture content moves to `<path>.prev`). Used by the daemon
    /// so a crashed guest's oops trace survives the VM.
    pub console_file: Option<PathBuf>,
    /// Attach the persistent data disk (layers and containers). Without it
    /// the guest keeps them in memory, which is fine for a quick boot test.
    pub data_disk: bool,
    /// The VM's memory ceiling; 1 GiB if not set. The daemon sets a larger
    /// one and keeps the guest inside it with the balloon.
    pub memory_mib: Option<u64>,
    /// The VM's CPUs; 2 if not set.
    pub cpus: Option<usize>,
    /// The engine's data directory: on a Linux host its agent refuses data
    /// that belongs to another's records.
    #[cfg(target_os = "linux")]
    pub records: PathBuf,
    /// Whether a container on the host is in the records; None if that says
    /// nothing (`Engine::has_recorded`).
    #[cfg(target_os = "linux")]
    pub found: Option<bool>,
    /// Opt-in guest kernel features; the default boots the 4 KiB kernel with
    /// no huge pages reserved and one NUMA node.
    pub kernel: KernelOptions,
}

/// How long the host waits for a booted guest's agent to connect. A VM first
/// replays its data disk's journal: under a second as a rule, and past ten for
/// a large disk just cloned. One that dies is reported at once.
pub const CONNECT_WAIT: Duration = Duration::from_secs(if cfg!(feature = "xvmm-trial") {
    90
} else if cfg!(target_os = "macos") {
    60
} else {
    10
});

/// A second boot's wait for the agent, after one that did not connect. On a
/// Linux host the previous agent can still hold the data root's lock while
/// it sits in uninterruptible I/O after its daemon stopped, and the agent
/// started now waits for it: one more attempt, given longer, takes
/// the lock as soon as that write-back finishes. A Mac's VM holds no such
/// lock, and [`CONNECT_WAIT`] leaves it time enough at once.
pub const BOOT_RETRY_WAIT: Option<Duration> = if cfg!(target_os = "linux") { Some(Duration::from_secs(60)) } else { None };

/// The guest kernel's base page size: `Image` (4 KiB) or the opt-in
/// `Image-16k`. Apple silicon has no 64 KiB translation granule.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum PageSize {
    #[default]
    K4,
    K16,
}

impl PageSize {
    pub fn kib(self) -> u32 {
        match self {
            PageSize::K4 => 4,
            PageSize::K16 => 16,
        }
    }
}

/// Guest kernel features a daemon opts into through its environment, for
/// software qualified against them (huge pages, NUMA placement, 16 KiB
/// pages). Each costs nothing unless set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelOptions {
    /// `CTRS_PAGE_SIZE`: `4k` (the default) or `16k`.
    pub page_size: PageSize,
    /// `CTRS_HUGEPAGES_2M`: 2 MiB huge pages reserved at boot.
    pub hugepages_2m: u32,
    /// `CTRS_HUGEPAGES_1G`: 1 GiB huge pages reserved at boot.
    pub hugepages_1g: u32,
    /// `CTRS_NUMA_NODES`: the nodes the guest splits its memory into
    /// (`numa=fake=N`); 1 is the VM's own single node.
    pub numa_nodes: u8,
}

impl Default for KernelOptions {
    fn default() -> Self {
        KernelOptions { page_size: PageSize::K4, hugepages_2m: 0, hugepages_1g: 0, numa_nodes: 1 }
    }
}

/// The most nodes the guest kernel supports (CONFIG_NODES_SHIFT=4).
const MAX_NUMA_NODES: u8 = 16;
/// What the guest keeps outside its huge page pools, at the least.
const UNRESERVED_MIB: u64 = 1024;

impl KernelOptions {
    pub fn from_env() -> io::Result<KernelOptions> {
        Self::parse(|name| std::env::var(name).ok()).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
    }

    fn parse(var: impl Fn(&str) -> Option<String>) -> Result<KernelOptions, String> {
        let var = |name: &str| var(name).filter(|v| !v.is_empty());
        let mut options = KernelOptions::default();
        if let Some(v) = var("CTRS_PAGE_SIZE") {
            options.page_size = match v.as_str() {
                "4k" | "4096" => PageSize::K4,
                "16k" | "16384" => PageSize::K16,
                _ => return Err(format!("CTRS_PAGE_SIZE={v}: want 4k or 16k (Apple silicon has no 64 KiB pages)")),
            };
        }
        for (name, count) in [("CTRS_HUGEPAGES_2M", &mut options.hugepages_2m), ("CTRS_HUGEPAGES_1G", &mut options.hugepages_1g)] {
            if let Some(v) = var(name) {
                *count = v.parse().map_err(|_| format!("{name}={v}: want a number of huge pages"))?;
            }
        }
        if let Some(v) = var("CTRS_NUMA_NODES") {
            options.numa_nodes = v.parse().ok().filter(|n| (1..=MAX_NUMA_NODES).contains(n))
                .ok_or_else(|| format!("CTRS_NUMA_NODES={v}: want 1 through {MAX_NUMA_NODES}"))?;
        }
        Ok(options)
    }

    /// Bytes the huge page pools take out of the VM's memory.
    fn reserved_bytes(&self) -> u64 {
        (u64::from(self.hugepages_2m) << 21) + (u64::from(self.hugepages_1g) << 30)
    }

    /// Refuses pools that would leave the guest too little memory to boot.
    fn check(&self, memory_mib: u64) -> Result<(), String> {
        let reserved_mib = self.reserved_bytes() >> 20;
        if reserved_mib + UNRESERVED_MIB > memory_mib {
            return Err(format!(
                "CTRS_HUGEPAGES_2M={} and CTRS_HUGEPAGES_1G={} reserve {reserved_mib} MiB of the VM's {memory_mib} MiB: \
                 leave at least {UNRESERVED_MIB} MiB unreserved (reserve fewer, or raise CTRS_MEMORY_MIB)",
                self.hugepages_2m, self.hugepages_1g
            ));
        }
        Ok(())
    }

    /// The kernel command-line parameters these options add.
    fn cmdline(&self) -> String {
        let mut args = String::new();
        for (size, count) in [("2M", self.hugepages_2m), ("1G", self.hugepages_1g)] {
            if count > 0 {
                args.push_str(&format!(" hugepagesz={size} hugepages={count}"));
            }
        }
        if self.numa_nodes > 1 {
            args.push_str(&format!(" numa=fake={}", self.numa_nodes));
        }
        args
    }

    /// The kernel file in the guest directory.
    fn kernel_file(&self) -> Result<&'static str, String> {
        match self.page_size {
            PageSize::K4 => Ok(KERNEL),
            PageSize::K16 if cfg!(target_arch = "aarch64") => Ok("Image-16k"),
            PageSize::K16 => Err("CTRS_PAGE_SIZE=16k: 16 KiB pages need the arm64 guest of an Apple silicon Mac".into()),
        }
    }
}

#[derive(Debug)]
pub struct Guest {
    vm: Vm,
    conn: File,
    /// Reused for every frame, so steady-state traffic does not allocate.
    frame: Vec<u8>,
    out: Vec<u8>,
    pub hello: Hello,
}

impl Guest {
    fn boot(opts: &BootOptions, connect_wait: Duration) -> io::Result<Guest> {
        if !Vm::is_supported() {
            return Err(io::Error::other(if cfg!(target_os = "linux") {
                "on Linux, ctrs runs containers on this machine's kernel and needs root: sudo ctrs daemon"
            } else {
                "this Mac does not support virtualization"
            }));
        }
        // Before the console file is made, which tells a used directory.
        #[cfg(target_os = "linux")]
        let records = Records::open(&opts.records, opts.found)?;
        #[cfg(target_os = "linux")]
        let cfg = Config {
            cpus: 0,
            memory_mib: 0,
            kernel: PathBuf::new(),
            initrd: agent_binary(),
            cmdline: String::new(),
            console: console_fd(opts)?,
            agent_port: ctrs_proto::HOST_PORT,
            disk: None,
            share: None,
            rosetta_tag: None,
            nat_mac: None,
            env: records.env(),
        };
        #[cfg(target_os = "macos")]
        let cfg = Self::vm_config(opts)?;
        let guest = Self::start(cfg, connect_wait)?;
        #[cfg(target_os = "linux")]
        records.accepted()?;
        Ok(guest)
    }

    /// The VM: kernel, initramfs, data disk, NAT, the Mac's files, Rosetta.
    #[cfg(target_os = "macos")]
    fn vm_config(opts: &BootOptions) -> io::Result<Config> {
        let dir = crate::config::guest_dir();
        // swiotlb=noforce: the VM's virtio devices address all of memory, so
        // the kernel's 64 MB bounce buffer would sit there unused. Yama starts
        // at ptrace scope 1, which stops a process attaching to one it did not
        // start; scope 0 allows what a kernel without Yama allowed.
        let mut cmdline = String::from("console=hvc0 rdinit=/init panic=-1 rcupdate.rcu_expedited=1 swiotlb=noforce sysctl.kernel.yama.ptrace_scope=0");
        if !opts.console && opts.console_file.is_none() {
            cmdline.push_str(" quiet loglevel=0");
        }
        let memory_mib = opts.memory_mib.unwrap_or(1024);
        let invalid = |e: String| io::Error::new(io::ErrorKind::InvalidInput, e);
        opts.kernel.check(memory_mib).map_err(invalid)?;
        cmdline.push_str(&opts.kernel.cmdline());
        let data = opts.data_disk && !cfg!(feature = "xvmm-trial");
        let disk = if data { Some(data_disk(&dir)?) } else { None };
        if let Some(disk) = &disk {
            let dir = std::fs::canonicalize(disk.parent().expect("the image is in a directory"));
            match dir.map_err(|e| e.to_string()).and_then(|dir| data_disk_dir_parameter(&dir)) {
                Ok(parameter) => cmdline.push_str(&parameter),
                Err(e) => crate::diag::warn!("the VM's data disk is not held to the Mac's free space", disk = disk.display().to_string(), error = e),
            }
        }
        let cfg = Config {
            cpus: opts.cpus.unwrap_or(2),
            memory_mib,
            kernel: dir.join(opts.kernel.kernel_file().map_err(invalid)?),
            initrd: dir.join("initramfs.cpio"),
            cmdline,
            console: console_fd(opts)?,
            agent_port: ctrs_proto::HOST_PORT,
            disk,
            nat_mac: if data { Some(mac_address()?) } else { None },
            // The Mac's filesystem, for bind mounts: /mnt/mac in the guest.
            share: data.then(|| (PathBuf::from("/"), "ctrs-mac".to_owned())),
            rosetta_tag: data.then(|| "rosetta".to_owned()),
        };
        if !cfg!(feature = "xvmm-trial") && !cfg.kernel.is_file() {
            return Err(missing_kernel(&cfg.kernel, std::env::current_exe().ok().as_deref()));
        }
        Ok(cfg)
    }

    fn start(cfg: Config, connect_wait: Duration) -> io::Result<Guest> {
        let vm = Vm::start(cfg)?;
        let conn = match vm.next_event(connect_wait) {
            Some(Event::GuestConnected(fd)) => File::from(fd),
            Some(Event::Stopped(why)) => {
                return Err(io::Error::new(io::ErrorKind::ConnectionAborted, format!("guest stopped before connecting: {why:?}")));
            }
            None => {
                return Err(io::Error::new(io::ErrorKind::TimedOut, format!("guest did not connect within {} s", connect_wait.as_secs())));
            }
        };
        let mut guest = Guest {
            vm,
            conn,
            frame: Vec::with_capacity(256),
            out: Vec::with_capacity(64),
            hello: Hello { protocol: 0, init_start_ns: 0, ready_ns: 0, mem_total_kib: 0, mem_available_kib: 0 },
        };
        guest.hello = match guest.read()? {
            Msg::Hello(h) => h,
            Msg::Error(why) => return Err(io::Error::other(why.to_owned())),
            other => return Err(io::Error::other(format!("expected Hello, got {other:?}"))),
        };
        // The agent comes from the same install, so an unsupported version means
        // the files changed under a running ctrs: stop rather than misread it.
        // The previous protocol's agent is supported: what it lacks, the host
        // asks only of a newer one.
        if !ctrs_proto::agent_supported(guest.hello.protocol) {
            return Err(io::Error::other(format!(
                "the VM agent speaks protocol {}, this ctrs speaks {}: quit ctrs and open it again",
                guest.hello.protocol,
                ctrs_proto::PROTOCOL
            )));
        }
        // The guest has no real-time clock source of its own.
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        guest.send(Msg::SetTime(now.as_nanos() as u64))?;
        Ok(guest)
    }

    /// Hands over the VM and the agent connection, for callers that drive the
    /// connection from several threads (the daemon).
    pub fn into_parts(self) -> (Vm, File) {
        (self.vm, self.conn)
    }

    fn send(&mut self, msg: Msg<'_>) -> io::Result<()> {
        self.out.clear();
        msg.encode(&mut self.out);
        self.conn.write_all(&self.out)
    }

    fn read(&mut self) -> io::Result<Msg<'_>> {
        self.frame.resize(4, 0);
        self.conn.read_exact(&mut self.frame[..4])?;
        let len = ctrs_proto::frame_len(self.frame[..4].try_into().unwrap())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e:?}")))?;
        self.frame.resize(len.max(HEADER), 0);
        self.conn.read_exact(&mut self.frame[4..])?;
        ctrs_proto::decode(&self.frame).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e:?}")))
    }
}

/// Boots the guest, and boots it again once when the agent never connected
/// ([`BOOT_RETRY_WAIT`] says why). The daemon's first request after a restart
/// must not fail because the previous agent was still letting go of the data
/// root.
pub fn boot_or_retry(opts: &BootOptions) -> io::Result<Guest> {
    boot_past_connect(BOOT_RETRY_WAIT, |wait| Guest::boot(opts, wait))
}

/// Calls `boot` with [`CONNECT_WAIT`], then once more with `retry`'s wait when
/// the agent did not connect. Anything else (no virtualization, a missing
/// kernel, a protocol mismatch) is reported at once: another attempt cannot
/// help it.
fn boot_past_connect<T>(retry: Option<Duration>, mut boot: impl FnMut(Duration) -> io::Result<T>) -> io::Result<T> {
    let first = boot(CONNECT_WAIT);
    let error = match first {
        Ok(guest) => return Ok(guest),
        Err(e) if retry.is_some() && agent_never_connected(&e) => e,
        Err(e) => return Err(e),
    };
    let wait = retry.unwrap_or_default();
    crate::diag::warn!("VM did not boot, booting it again", error = error, wait_s = wait.as_secs());
    boot(wait)
}

/// Whether a boot failed with the guest never up: the agent exited before it
/// connected, or did not connect in time. Both leave nothing to lose by
/// starting the guest again.
fn agent_never_connected(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::ConnectionAborted)
}

/// stdout for a debugging session, or the capture file rotated to `.prev`.
fn console_fd(opts: &BootOptions) -> io::Result<Option<std::os::fd::OwnedFd>> {
    if opts.console {
        return Ok(Some(io::stdout().as_fd().try_clone_to_owned()?));
    }
    opts.console_file.as_deref().map(open_console_capture).transpose()
}

/// The capture file for one boot, with the last generation kept as `.prev`.
fn open_console_capture(path: &std::path::Path) -> io::Result<std::os::fd::OwnedFd> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if path.exists() {
        let mut prev = path.as_os_str().to_os_string();
        prev.push(".prev");
        std::fs::rename(path, PathBuf::from(prev))?;
    }
    Ok(std::fs::OpenOptions::new().create(true).append(true).open(path)?.into())
}

/// The agent on a Linux host: `CTRS_AGENT`, else `ctrs-init` beside `ctrs`.
#[cfg(target_os = "linux")]
fn agent_binary() -> PathBuf {
    if let Some(p) = std::env::var_os("CTRS_AGENT") {
        return PathBuf::from(p);
    }
    std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("ctrs-init"))).unwrap_or_else(|| PathBuf::from("ctrs-init"))
}

/// Who the agent of a Linux host is told its engine is.
#[cfg(target_os = "linux")]
struct Records {
    dir: PathBuf,
    id: String,
    doubt: Option<String>,
}

#[cfg(target_os = "linux")]
impl Records {
    /// The records in `dir`, which get their id the first time. That is when
    /// it is told whether a data root without an owner can be theirs. A doubt
    /// stays in a file of its own until an agent takes the engine: a refused
    /// start leaves the traces of a used directory too, and the containers
    /// that did not match can be removed from the records. Records of a
    /// container that is on the host are never in doubt.
    fn open(dir: &std::path::Path, found: Option<bool>) -> io::Result<Records> {
        let (id_file, doubt_file) = (dir.join(ctrs_proto::RECORDS_ID_FILE), Self::doubt_file(dir));
        let named = |path: &std::path::Path, e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", path.display()));
        let read = |path: &std::path::Path| match std::fs::read_to_string(path) {
            Ok(text) => Ok(Some(text.trim().to_owned())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(named(path, e)),
        };
        let mut doubt = if found == Some(true) { None } else { read(&doubt_file)? };
        let id = match read(&id_file)? {
            Some(id) => id,
            None => {
                let new = match found {
                    Some(true) => None,
                    Some(false) => Some(ctrs_proto::DOUBT_UNMATCHED),
                    // An engine that ran left its console log, or the one
                    // before if it died as it made the next.
                    None => (!["vm-console.log", "vm-console.log.prev"].iter().any(|log| dir.join(log).exists())).then_some(ctrs_proto::DOUBT_NEW),
                };
                if let (None, Some(new)) = (&doubt, new) {
                    // Before the id, which says that this was looked at.
                    keep(&doubt_file, new).map_err(|e| named(&doubt_file, e))?;
                    doubt = Some(new.to_owned());
                }
                let mut b = [0u8; 16];
                std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
                let id: String = b.iter().map(|b| format!("{b:02x}")).collect();
                keep(&id_file, &id).map_err(|e| named(&id_file, e))?;
                id
            }
        };
        if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(io::Error::other(format!("{} holds no engine id: restore it, or delete it for a new one", id_file.display())));
        }
        Ok(Records { dir: dir.canonicalize()?, id, doubt })
    }

    fn doubt_file(dir: &std::path::Path) -> PathBuf {
        dir.join("engine.doubt")
    }

    fn env(&self) -> Vec<(&'static str, std::ffi::OsString)> {
        let mut env = vec![(ctrs_proto::RECORDS_DIR_ENV, self.dir.clone().into()), (ctrs_proto::RECORDS_ID_ENV, self.id.clone().into())];
        env.extend(self.doubt.iter().map(|doubt| (ctrs_proto::RECORDS_DOUBT_ENV, doubt.into())));
        env
    }

    /// An agent took the engine, so the data root is its own from here on.
    fn accepted(&self) -> io::Result<()> {
        match std::fs::remove_file(Self::doubt_file(&self.dir)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

/// Writes `text` to a private file, whole or not at all, also through a
/// power cut.
#[cfg(target_os = "linux")]
fn keep(path: &std::path::Path, text: &str) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_added_extension("tmp");
    let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    file.write_all(format!("{text}\n").as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)?;
    std::fs::File::open(path.parent().unwrap_or(path))?.sync_all()
}

/// The VM's data disk image in a data root.
#[cfg(target_os = "macos")]
pub(crate) fn data_disk_image(root: &std::path::Path) -> PathBuf {
    root.join("vm").join("data.img")
}

/// The kernel parameter naming the data disk's directory, which the guest
/// reads under the Mac's share for the free space of the volume that holds
/// the disk. The kernel ends a parameter at a space outside double quotes and
/// passes the value to init without them; it has no escape for a quote.
#[cfg(target_os = "macos")]
fn data_disk_dir_parameter(dir: &std::path::Path) -> Result<String, String> {
    let text = dir.to_str().ok_or_else(|| format!("{} is not UTF-8", dir.display()))?;
    if !dir.is_absolute() || text.chars().any(|c| c == '"' || c.is_control()) {
        return Err(format!("{text:?} cannot be passed on the kernel command line"));
    }
    Ok(format!(" {}=\"{text}\"", host_volume::DIR_PARAMETER))
}

#[cfg(target_os = "macos")]
/// The guest's data disk, copied from the empty template on first use. On
/// APFS the copy is a clone: instant, and it takes no space until written.
fn data_disk(guest_dir: &std::path::Path) -> io::Result<PathBuf> {
    let disk = data_disk_image(&ctrs_image::Store::default_root()?);
    let vm = disk.parent().expect("the image is in a directory");
    std::fs::create_dir_all(vm)?;
    if !disk.exists() {
        let template = guest_dir.join("data.img");
        let tmp = vm.join("data.img.tmp");
        if template.is_file() {
            std::fs::copy(&template, &tmp)
                .map_err(|e| io::Error::new(e.kind(), format!("copy data disk template {}: {e}", template.display())))?;
        } else {
            // The distribution may pack the 1 TiB template as a sparse tarball;
            // tar recreates its holes, so it stays small on disk.
            let packed = guest_dir.join("data.img.tgz");
            let unpack = vm.join("unpack");
            let _ = std::fs::remove_dir_all(&unpack);
            std::fs::create_dir_all(&unpack)?;
            let ok = std::process::Command::new("/usr/bin/tar").args(["-xzf"]).arg(&packed).arg("-C").arg(&unpack).status()?.success();
            if !ok {
                return Err(io::Error::other(format!("could not unpack the data disk template {}", packed.display())));
            }
            std::fs::rename(unpack.join("data.img"), &tmp)?;
            let _ = std::fs::remove_dir_all(&unpack);
        }
        std::fs::rename(tmp, &disk)?;
    }
    expand_data_disk(&disk, disk_capacity::MINIMUM_BYTES)
        .map_err(|e| io::Error::new(e.kind(), format!("validate or expand data disk {}: {e}", disk.display())))?;
    Ok(disk)
}

#[cfg(target_os = "macos")]
fn expand_data_disk(path: &std::path::Path, minimum_bytes: u64) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() % 512 != 0 || minimum_bytes % 512 != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "data disk must be a sector-aligned regular file"));
    }
    let geometry = ext4::geometry(&mut file)?;
    if geometry.filesystem_bytes > metadata.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "data disk is shorter than its ext4 filesystem"));
    }
    let target = metadata.len().max(minimum_bytes);
    let grow_filesystem = geometry.filesystem_bytes < target / geometry.block_bytes * geometry.block_bytes;
    if grow_filesystem {
        let mut space = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: space is writable; fstatvfs initializes it on success for this valid descriptor.
        if unsafe { libc::fstatvfs(file.as_raw_fd(), space.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fstatvfs returned success.
        let space = unsafe { space.assume_init() };
        let available = (space.f_bavail as u64).checked_mul(space.f_frsize)
            .filter(|_| space.f_frsize > 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "host free space is unavailable"))?;
        if available < 1 << 30 {
            return Err(io::Error::new(io::ErrorKind::StorageFull, "at least 1 GiB of free host space is required before expanding the data filesystem"));
        }
    }
    if target > metadata.len() {
        file.set_len(target)?;
    }
    if grow_filesystem {
        // The larger backing length must survive power loss before guest resize can commit a larger filesystem.
        // SAFETY: file owns a valid descriptor; F_FULLFSYNC takes no third argument.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
/// The VM's MAC address: made once (locally administered, unicast) and kept
/// beside the data disk, so the DHCP lease stays the same across boots.
fn mac_address() -> io::Result<String> {
    let path = ctrs_image::Store::default_root()?.join("vm/mac");
    if let Ok(s) = std::fs::read_to_string(&path) {
        let s = s.trim().to_owned();
        if s.len() == 17 {
            return Ok(s);
        }
    }
    let mut b = [0u8; 6];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    b[0] = (b[0] | 0x02) & !0x01;
    let mac = b.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(":");
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, &mac)?;
    Ok(mac)
}

/// The guest kernel: the arm64 `Image` for Apple silicon.
pub const KERNEL: &str = "Image";

/// The error for a guest kernel that isn't there. Usually the engine ran
/// from a checkout whose `guest/out/` was cleaned: say that, not a bare path.
#[cfg(target_os = "macos")]
fn missing_kernel(kernel: &std::path::Path, exe: Option<&std::path::Path>) -> io::Error {
    let msg = match exe {
        Some(exe) if !exe.exists() => format!("{} was deleted or moved while it ran: rebuild it with `cargo xtask host`", "the ctrs binary"),
        _ => {
            let build = if kernel.file_name().is_some_and(|n| n == "Image-16k") { "cargo xtask kernel --page-size 16k" } else { "cargo xtask kernel" };
            // The whole path, so it shows where ctrs looked.
            format!("the guest kernel {} is missing: rebuild it with `{build}`", std::path::absolute(kernel).unwrap_or_else(|_| kernel.to_owned()).display())
        }
    };
    io::Error::new(io::ErrorKind::NotFound, msg)
}


#[cfg(all(test, target_os = "macos"))]
mod disk_expansion_tests {
    use super::*;
    use std::io::Cursor;
    use std::os::unix::fs::MetadataExt;

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!("ctrs-disk-grow-{}-{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }
    fn disk(path: &std::path::Path, declared_bytes: u64) -> Vec<u8> {
        let mut bytes = vec![0u8; 16 * 1024];
        bytes[1024 + 0x38..1024 + 0x3a].copy_from_slice(&0xef53u16.to_le_bytes());
        bytes[1024 + 4..1024 + 8].copy_from_slice(&((declared_bytes / 4096) as u32).to_le_bytes());
        bytes[1024 + 0x18..1024 + 0x1c].copy_from_slice(&2u32.to_le_bytes());
        bytes[4096..4104].copy_from_slice(b"userdata");
        std::fs::write(path, &bytes).unwrap();
        bytes
    }
    #[test]
    fn the_data_disk_directory_is_quoted_on_the_kernel_command_line() {
        use std::os::unix::ffi::OsStrExt;
        let dir = std::path::Path::new("/Users/a b/.local/share/ctrs/data/vm");
        assert_eq!(data_disk_dir_parameter(dir).unwrap(), " ctrs_data_disk_dir=\"/Users/a b/.local/share/ctrs/data/vm\"");
        for unpassable in ["data/vm", "/Users/a\"b/vm", "/Users/a\nb/vm"] {
            assert!(data_disk_dir_parameter(std::path::Path::new(unpassable)).is_err(), "{unpassable:?}");
        }
        assert!(data_disk_dir_parameter(std::path::Path::new(std::ffi::OsStr::from_bytes(b"/Users/\xff/vm"))).is_err());
    }

    #[test]
    fn disk_growth_preserves_bytes_inode_and_larger_capacity() {
        let scratch = Scratch::new();
        let path = scratch.0.join("data.img");
        let before = disk(&path, 16 * 1024);
        let inode = std::fs::metadata(&path).unwrap().ino();
        expand_data_disk(&path, 32 * 1024).unwrap();
        let grown = std::fs::read(&path).unwrap();
        assert_eq!(&grown[..before.len()], before);
        assert!(grown[before.len()..].iter().all(|b| *b == 0));
        assert_eq!(grown.len(), 32 * 1024);
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(ext4::geometry(&mut Cursor::new(grown)).unwrap().filesystem_bytes, 16 * 1024);
        expand_data_disk(&path, 8 * 1024).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 32 * 1024);
    }
    #[test]
    fn unknown_or_truncated_media_is_not_extended() {
        let scratch = Scratch::new();
        let path = scratch.0.join("data.img");
        for declared in [32 * 1024, 0] {
            let mut before = disk(&path, declared);
            if declared == 0 { before[1024 + 0x38] = 0; std::fs::write(&path, &before).unwrap(); }
            assert!(expand_data_disk(&path, 64 * 1024).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
        assert!(expand_data_disk(std::path::Path::new("/dev/null"), 64 * 1024).is_err());
    }
    #[test]
    fn disk_growth_does_not_follow_a_symlink() {
        let scratch = Scratch::new();
        let path = scratch.0.join("data.img");
        let before = disk(&path, 16 * 1024);
        let link = scratch.0.join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(expand_data_disk(&link, 32 * 1024).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

#[cfg(test)]
mod boot_retry_tests {
    use super::*;

    /// A boot that fails the way an agent still waiting for the previous
    /// one's data-root lock does: connected to nothing, then stopped.
    fn agent_stopped_before_connecting() -> io::Error {
        io::Error::new(io::ErrorKind::ConnectionAborted, "guest stopped before connecting: Some(\"the agent exited: exit status: 1\")")
    }

    fn guest_did_not_connect() -> io::Error {
        io::Error::new(io::ErrorKind::TimedOut, "guest did not connect within 10 s")
    }

    #[test]
    fn an_agent_that_never_connected_gets_a_second_boot_with_a_longer_wait() {
        let waits = std::cell::RefCell::new(Vec::new());
        let guest = boot_past_connect(Some(Duration::from_secs(60)), |wait| {
            waits.borrow_mut().push(wait);
            match waits.borrow().len() {
                1 => Err(guest_did_not_connect()),
                _ => Ok(wait),
            }
        });
        assert_eq!(guest.unwrap(), Duration::from_secs(60));
        assert_eq!(*waits.borrow(), [CONNECT_WAIT, Duration::from_secs(60)], "past the first window on the second attempt");
    }

    #[test]
    fn an_agent_that_exited_before_connecting_is_tried_again() {
        let calls = std::cell::RefCell::new(0);
        let guest = boot_past_connect(Some(Duration::from_secs(60)), |wait| {
            *calls.borrow_mut() += 1;
            match *calls.borrow() {
                1 => Err(agent_stopped_before_connecting()),
                _ => Ok(wait),
            }
        });
        assert_eq!(guest.unwrap(), Duration::from_secs(60));
        assert_eq!(*calls.borrow(), 2);
    }

    #[test]
    fn a_boot_that_failed_for_another_reason_is_reported_at_once() {
        for e in [
            io::Error::new(io::ErrorKind::InvalidInput, "this Mac does not support virtualization"),
            io::Error::new(io::ErrorKind::NotFound, "ctrs-init: no such file"),
            io::Error::new(io::ErrorKind::InvalidData, "the VM agent speaks protocol 3, this ctrs speaks 4"),
        ] {
            let message = e.to_string();
            let calls = std::cell::RefCell::new(0);
            let failed: io::Result<()> = boot_past_connect(Some(Duration::from_secs(60)), |_wait| {
                *calls.borrow_mut() += 1;
                Err(io::Error::new(e.kind(), message.clone()))
            });
            assert_eq!(failed.unwrap_err().to_string(), message);
            assert_eq!(*calls.borrow(), 1, "{message}");
        }
    }

    #[test]
    fn a_second_guest_that_does_not_connect_ends_the_boot() {
        let calls = std::cell::RefCell::new(0);
        let failed: io::Result<()> = boot_past_connect(Some(Duration::from_secs(60)), |_wait| {
            *calls.borrow_mut() += 1;
            Err(guest_did_not_connect())
        });
        assert_eq!(failed.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(*calls.borrow(), 2, "one retry, not a loop");
    }

    #[test]
    fn a_host_without_a_second_wait_boots_once() {
        if cfg!(target_os = "linux") {
            assert!(BOOT_RETRY_WAIT.is_some(), "a Linux host waits for the previous agent's lock on a second boot");
        } else {
            assert_eq!(BOOT_RETRY_WAIT, None, "a Mac's VM has its time on the first boot");
        }
        let calls = std::cell::RefCell::new(0);
        let failed: io::Result<()> = boot_past_connect(BOOT_RETRY_WAIT, |_wait| {
            *calls.borrow_mut() += 1;
            Err(guest_did_not_connect())
        });
        assert_eq!(failed.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(*calls.borrow(), if cfg!(target_os = "linux") { 2 } else { 1 });
    }
}

#[cfg(test)]
mod kernel_option_tests {
    use super::*;

    fn parse(vars: &[(&str, &str)]) -> Result<KernelOptions, String> {
        KernelOptions::parse(|name| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| (*v).to_owned()))
    }

    #[test]
    fn unset_or_empty_is_the_default_kernel_and_command_line() {
        for vars in [&[][..], &[("CTRS_PAGE_SIZE", ""), ("CTRS_HUGEPAGES_2M", ""), ("CTRS_NUMA_NODES", "")][..]] {
            let options = parse(vars).unwrap();
            assert_eq!(options, KernelOptions::default());
            assert_eq!(options.cmdline(), "");
            assert_eq!(options.reserved_bytes(), 0);
            assert_eq!(options.kernel_file(), Ok(KERNEL));
        }
        assert_eq!(parse(&[("CTRS_NUMA_NODES", "1")]).unwrap().cmdline(), "", "one node is the VM's own");
    }

    #[test]
    fn options_become_boot_parameters() {
        let options = parse(&[("CTRS_HUGEPAGES_2M", "512"), ("CTRS_HUGEPAGES_1G", "2"), ("CTRS_NUMA_NODES", "2")]).unwrap();
        assert_eq!(options.cmdline(), " hugepagesz=2M hugepages=512 hugepagesz=1G hugepages=2 numa=fake=2");
        assert_eq!(options.reserved_bytes(), 3 << 30);
        assert_eq!(parse(&[("CTRS_HUGEPAGES_1G", "1")]).unwrap().cmdline(), " hugepagesz=1G hugepages=1");
    }

    #[test]
    fn page_size_selects_the_kernel_file() {
        for value in ["16k", "16384"] {
            let options = parse(&[("CTRS_PAGE_SIZE", value)]).unwrap();
            assert_eq!(options.page_size, PageSize::K16, "{value}");
            assert_eq!(options.page_size.kib(), 16);
            assert_eq!(options.cmdline(), "", "the page size is the kernel's, not a parameter");
            if cfg!(target_arch = "aarch64") {
                assert_eq!(options.kernel_file(), Ok("Image-16k"));
            } else {
                assert!(options.kernel_file().is_err(), "an x86-64 guest has no 16 KiB kernel");
            }
        }
        for value in ["4k", "4096"] {
            assert_eq!(parse(&[("CTRS_PAGE_SIZE", value)]).unwrap().kernel_file(), Ok(KERNEL), "{value}");
        }
    }

    #[test]
    fn malformed_values_are_refused_with_the_variable_named() {
        for (name, value) in [
            ("CTRS_PAGE_SIZE", "64k"),
            ("CTRS_PAGE_SIZE", "16K"),
            ("CTRS_HUGEPAGES_2M", "-1"),
            ("CTRS_HUGEPAGES_2M", "lots"),
            ("CTRS_HUGEPAGES_1G", "4294967296"),
            ("CTRS_NUMA_NODES", "0"),
            ("CTRS_NUMA_NODES", "17"),
            ("CTRS_NUMA_NODES", "two"),
        ] {
            let e = parse(&[(name, value)]).unwrap_err();
            assert!(e.contains(name) && e.contains(value), "{name}={value}: {e}");
        }
    }

    #[test]
    fn pools_must_leave_the_guest_a_gibibyte() {
        let options = parse(&[("CTRS_HUGEPAGES_1G", "7")]).unwrap();
        assert_eq!(options.check(8192), Ok(()));
        let e = parse(&[("CTRS_HUGEPAGES_1G", "8")]).unwrap().check(8192).unwrap_err();
        assert!(e.contains("8192 MiB") && e.contains("CTRS_MEMORY_MIB"), "{e}");
        assert!(parse(&[("CTRS_HUGEPAGES_2M", "3585")]).unwrap().check(8192).is_err());
        assert_eq!(parse(&[("CTRS_HUGEPAGES_2M", "3584")]).unwrap().check(8192), Ok(()));
        assert_eq!(KernelOptions::default().check(1024), Ok(()));
    }
}
