//! Containers, execs and images as the daemon tracks them.
//!
//! Container records are saved to `containers.json` on every change (except
//! `--rm` containers, which are gone by the time anyone could ask), so `docker
//! ps -a` survives a daemon restart. Every state change notifies one
//! condition variable, which is what `wait` blocks on.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use ctrs_image::{Image, Store};
use ctrs_proto::run_flags;

use super::network::Networks;
use super::output::{self, Attached, Output, Reader};
use super::vmlink::{Carrier, Event, VmLink};

const MEMORY_HEADROOM: u64 = 256 << 20;
const MEMORY_FLOOR: u64 = 256 << 20;
/// How much more the guest gets at once when it reports pressure.
const MEMORY_GROW: u64 = 1 << 30;
/// How long `/info` waits for the guest's counts. The agent answers one
/// request at a time, and one it is serving can wait for the Mac to have
/// space for the data disk's writes, while `/info` has to say so.
const GUEST_STATS_WAIT: Duration = Duration::from_secs(2);

// VZ targets total VM memory in whole MiB; Linux MemTotal excludes boot-reserved pages.
fn balloon_memory_target(ceiling: u64, mem_total_kib: u64, held: u64) -> u64 {
    let mem_total = mem_total_kib.saturating_mul(1024);
    if mem_total == 0 || mem_total > ceiling {
        return ceiling;
    }
    let mib = 1 << 20;
    let wanted = held.saturating_add(MEMORY_HEADROOM).saturating_add(ceiling - mem_total);
    (wanted.saturating_add(mib - 1) & !(mib - 1)).clamp(MEMORY_FLOOR, ceiling)
}

/// What a request that needs the VM gets while ctrs is stopped.
pub const STOPPED: &str = "the container engine is stopped: start it with `ctrs daemon`";

/// The file that keeps "stopped" across engine restarts.
fn stopped_marker() -> Option<std::path::PathBuf> {
    super::state_dir().ok().map(|d| d.join("stopped"))
}

/// The VM's memory ceiling: `CTRS_MEMORY_MIB`, else `vm.json`, else 80% of
/// the host's RAM.
pub fn memory_ceiling() -> u64 {
    if let Some(mib) = std::env::var("CTRS_MEMORY_MIB").ok().and_then(|v| v.parse::<u64>().ok()) {
        return mib << 20;
    }
    if let Some(mib) = crate::config::Resources::load().memory_mib {
        return (mib << 20).clamp(1 << 30, physical_memory());
    }
    default_memory(physical_memory())
}

fn default_memory(physical: u64) -> u64 {
    (physical / 5 * 4).max((1 << 30).min(physical))
}

/// The CPU count containers get: `CTRS_CPUS`, else `vm.json`, else on macOS
/// all but one of the Mac's (the Mac keeps one for itself and the VM's own
/// work), else on a Linux host all of them (containers are the only users
/// of the machine's CPUs, and the kernel's cpuset is all of them).
pub fn vm_cpus() -> usize {
    let max = max_cpus();
    std::env::var("CTRS_CPUS").ok().and_then(|v| v.parse().ok()).or_else(|| crate::config::Resources::load().cpus.map(|c| c as usize)).unwrap_or_else(|| default_cpus(max)).clamp(1, max)
}

fn default_cpus(max: usize) -> usize {
    if cfg!(target_os = "macos") { max.saturating_sub(1).max(2) } else { max.max(1) }
}

/// The Mac's CPUs, the most the VM can have; on a Linux host the CPUs this
/// process may run on, which its containers inherit. A CPU quota on the
/// daemon's own cgroup does not lower it: Docker's NCPU counts the affinity
/// mask too (Go's runtime.NumCPU).
pub fn max_cpus() -> usize {
    #[cfg(target_os = "linux")]
    if let Some(n) = affinity_cpus() {
        return n;
    }
    std::thread::available_parallelism().map_or(2, std::num::NonZero::get)
}

#[cfg(target_os = "linux")]
fn affinity_cpus() -> Option<usize> {
    // SAFETY: a zeroed cpu_set_t is an empty set.
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    // SAFETY: sched_getaffinity writes at most the size we pass into `set`.
    if unsafe { libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &raw mut set) } != 0 {
        return None;
    }
    // SAFETY: CPU_COUNT reads the set sched_getaffinity filled.
    usize::try_from(unsafe { libc::CPU_COUNT(&set) }).ok().filter(|&n| n > 0)
}

pub fn physical_memory_bytes() -> u64 {
    physical_memory()
}

#[cfg(target_os = "macos")]
fn physical_memory() -> u64 {
    let mut ram: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: sysctlbyname writes a u64 into `ram`.
    unsafe { libc::sysctlbyname(c"hw.memsize".as_ptr(), (&mut ram as *mut u64).cast(), &mut len, std::ptr::null_mut(), 0) };
    ram
}

/// This process's resident memory, in bytes: on a Linux host the daemon runs
/// beside its containers, so it counts in what ctrs holds.
#[cfg(not(target_os = "macos"))]
fn self_rss() -> u64 {
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let pages: u64 = statm.split_whitespace().nth(1).and_then(|v| v.parse().ok()).unwrap_or(0);
    // SAFETY: sysconf takes no pointers.
    pages * unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(0) as u64
}

#[cfg(target_os = "macos")]
fn self_rss() -> u64 {
    0
}

#[cfg(not(target_os = "macos"))]
fn physical_memory() -> u64 {
    let info = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    info.lines().find_map(|l| l.strip_prefix("MemTotal:")).and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok()).map_or(4 << 30, |k| k << 10)
}

/// Docker's restart backoff: 100 ms doubling, capped at one minute.
const RESTART_BASE: Duration = Duration::from_millis(100);
const RESTART_CAP: Duration = Duration::from_secs(60);
/// A run this long was a good one, as in Docker: the crash that ends it is
/// the first of a row again.
const RESTART_GOOD_RUN: Duration = Duration::from_secs(10);

/// How long a container waits to be started again after a run of `ran`,
/// whatever its exit code, and its short runs in a row from here on, given
/// those before.
fn restart_backoff(short_runs: u32, ran: Duration) -> (Duration, u32) {
    let short_runs = if ran >= RESTART_GOOD_RUN { 0 } else { short_runs };
    (RESTART_BASE.saturating_mul(1 << short_runs.min(10)).min(RESTART_CAP), short_runs.saturating_add(1))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Created,
    Running,
    Exited,
    /// Exited, with its restart policy about to start it again once its
    /// backoff is over: Docker's `restarting`, which counts as running for
    /// `ps` and `rm` but has no process. Recorded on disk as `exited`.
    Restarting,
}

/// A wait for a container's exit or removal, see [`Engine::await_exit`].
pub struct Awaited<'a> {
    id: String,
    condition: &'a str,
    exits: u64,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Created => "created",
            Status::Running => "running",
            Status::Exited => "exited",
            Status::Restarting => "restarting",
        }
    }

    /// Running as Docker's `State.Running` has it: a restarting container too.
    pub fn running_for_docker(self) -> bool {
        matches!(self, Status::Running | Status::Restarting)
    }

    /// What a record keeps: a restart a daemon restart would lose is not kept.
    fn on_disk(self) -> Status {
        match self {
            Status::Restarting => Status::Exited,
            s => s,
        }
    }
}

/// Whether the engine coming back restarts `c`, as moby's restore asks its
/// restart manager (`ShouldRestart`) of each container that has started
/// before: `always` whatever stopped it, `unless-stopped` unless a user
/// did, `on-failure` after a failed exit within its retry count, a user's
/// stop or not.
fn restarts_with_engine(c: &Container) -> bool {
    let p = &c.spec.restart;
    let wanted = match p.name.as_str() {
        "always" => true,
        "unless-stopped" => !c.stopped_by_user,
        "on-failure" => c.exit_code != 0 && (p.max_retries == 0 || c.restart_count < p.max_retries),
        _ => false,
    };
    wanted && c.started.is_some() && !c.spec.auto_remove
}

/// Docker's refusal of what needs a restarting container's process.
fn restarting(id: &str) -> Error {
    Error::Conflict(format!("Container {id} is restarting, wait until the container is running"))
}

/// Docker's refusals of an exec in `c`. A paused builder is only idle: an
/// exec resumes it.
fn execs_allowed(c: &Container) -> Result<(), Error> {
    match c.status {
        Status::Restarting => Err(restarting(&c.id)),
        Status::Running if c.paused && !is_builder(c) => Err(Error::Conflict(format!("Container {} {}", c.id, ctrs_proto::PAUSED))),
        Status::Running => Ok(()),
        _ => Err(not_running(&c.id)),
    }
}

/// Who owns the members a `docker cp` into a container unpacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyOwner {
    /// Whoever the request's flags say: the archive's headers, or root.
    Archive,
    /// The container's user, if it has one, as `copyUIDGID` (`docker cp -a`) asks.
    ContainerUser,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestartPolicy {
    /// `no`, `always`, `unless-stopped` or `on-failure`.
    pub name: String,
    pub max_retries: u32,
}

/// A create request's `AttachStdin`, `AttachStdout`, `AttachStderr` and
/// `StdinOnce`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attach {
    pub stdin: bool,
    pub stdout: bool,
    pub stderr: bool,
    pub stdin_once: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Spec {
    pub image: String,
    pub image_id: String,
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub cwd: String,
    pub user: String,
    pub auto_remove: bool,
    /// The network it is on first, `host`, `none` or `container:<id>`.
    pub network_mode: String,
    /// The `HostConfig.NetworkMode` of the create, once the container has
    /// left that network (`docker network disconnect`): `network_mode` is
    /// then another it is on, or `none`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_mode: Option<String>,
    pub labels: serde_json::Value,
    #[serde(default)]
    pub tty: bool,
    #[serde(default)]
    pub open_stdin: bool,
    #[serde(default)]
    pub restart: RestartPolicy,
    /// Initial terminal size (rows, cols), from `HostConfig.ConsoleSize`.
    #[serde(default)]
    pub console_size: Option<(u16, u16)>,
    /// Which streams the create request said a client attaches, as inspect
    /// shows them back.
    #[serde(default)]
    pub attach: Attach,
    /// Extra names on its network (`--network-alias`, Compose service names).
    #[serde(default)]
    pub aliases: Vec<String>,
    /// `--add-host` lines for /etc/hosts, already as `ip name`.
    #[serde(default)]
    pub extra_hosts: Vec<String>,
    /// `-p` bindings.
    #[serde(default)]
    pub ports: Vec<super::ports::Binding>,
    /// Bind mounts as the guest takes them: `source\ttarget\tflags`, where
    /// `source` is a path inside the VM.
    #[serde(default)]
    pub mounts: Vec<String>,
    /// For `inspect`: Docker's `Mounts` entries.
    #[serde(default)]
    pub mount_info: Vec<serde_json::Value>,
    /// Named volumes it uses (kept while it exists), and the anonymous ones
    /// made for it or for a container it has its volumes from (deleted on
    /// `--rm` or `rm -v`, once no other container uses them).
    #[serde(default)]
    pub volumes: Vec<String>,
    #[serde(default)]
    pub anon_volumes: Vec<String>,
    /// `--privileged`.
    #[serde(default)]
    pub privileged: bool,
    /// cgroup limits; `docker update` changes them.
    #[serde(default)]
    pub limits: Limits,
    /// `--oom-score-adj`.
    #[serde(default)]
    pub oom_score_adj: i32,
    /// `--blkio-weight-device`, `--device-read-bps` and the other
    /// per-device limits, as `HostConfig` gives them.
    #[serde(default)]
    pub device_io: Vec<DeviceIo>,
    /// `--cgroup-parent`: the container's cgroup is `<parent>/<id>` from the
    /// root of the engine host's cgroup tree; empty for ctrs's own.
    #[serde(default)]
    pub cgroup_parent: String,
    /// `--pid`: empty (its own), `host`, or `container:<full id>`.
    #[serde(default)]
    pub pid_mode: String,
    /// `--ipc`: `private`, `shareable`, `none`, `host` or `container:<full id>`;
    /// empty (records from before it) is `private`.
    #[serde(default)]
    pub ipc_mode: String,
    /// `--uts`: empty or `host`.
    #[serde(default)]
    pub uts_mode: String,
    /// `--cgroupns`: `private` or `host`; empty (records from before it) is `private`.
    #[serde(default)]
    pub cgroupns_mode: String,
    /// `--userns`, as given; ctrs has no user namespace to remap into.
    #[serde(default)]
    pub userns_mode: String,
    /// `--cap-add` / `--cap-drop` applied to Docker's default set, one bit
    /// per capability; 0 means the default set.
    #[serde(default)]
    pub caps: u64,
    /// `--cap-add`/`--cap-drop` as given, for inspect.
    #[serde(default)]
    pub cap_add: Vec<String>,
    #[serde(default)]
    pub cap_drop: Vec<String>,
    /// `--security-opt` entries as given.
    #[serde(default)]
    pub security_opt: Vec<String>,
    /// `--read-only`.
    #[serde(default)]
    pub readonly_rootfs: bool,
    /// `HostConfig.MaskedPaths` and `ReadonlyPaths`; Docker's defaults for
    /// None, nothing for a privileged container.
    #[serde(default)]
    pub masked_paths: Option<Vec<String>>,
    #[serde(default)]
    pub readonly_paths: Option<Vec<String>>,
    /// `--hostname`; empty means the short container id, as Docker does.
    #[serde(default)]
    pub hostname: String,
    /// `--stop-signal` (image STOPSIGNAL); SIGTERM if not set.
    #[serde(default)]
    pub stop_signal: Option<u32>,
    /// `--stop-timeout`, seconds (-1: wait for ever); the stop request's own wins.
    #[serde(default)]
    pub stop_timeout: Option<i64>,
    /// `Config.Healthcheck` merged over the image's, as inspect shows it.
    #[serde(default)]
    pub healthcheck: Option<super::health::Healthcheck>,
    /// `Config.Shell` (or the image's SHELL) for `CMD-SHELL` healthchecks.
    #[serde(default)]
    pub shell: Vec<String>,
    /// `--init` (`HostConfig.Init`): a small init as PID 1 that forwards
    /// signals and reaps zombies.
    #[serde(default)]
    pub init: Option<bool>,
    /// Networks beyond `network_mode` (`docker network connect`, Compose):
    /// name and aliases on it.
    #[serde(default)]
    pub extra_networks: Vec<ExtraNetwork>,
    /// `--log-driver` / `--log-opt`; containers from before it have the default.
    #[serde(default)]
    pub log_config: super::logfile::LogConfig,
    /// `--ip` / Compose `ipv4_address` on `network_mode`; empty for any.
    #[serde(default)]
    pub ipv4_address: String,
    /// `--ip6` / Compose `ipv6_address` on `network_mode`; empty for any.
    #[serde(default)]
    pub ipv6_address: String,
    /// `--mac-address` on `network_mode`; empty for the kernel's choice.
    #[serde(default)]
    pub mac_address: String,
    /// The `DriverOpts` of the endpoint on `network_mode`, kept as Docker
    /// keeps them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_driver_opts: Option<BTreeMap<String, String>>,
    /// The `Links` of the endpoint on `network_mode`, a user-defined
    /// network, as given: see [`ExtraNetwork::links`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_links: Option<Vec<String>>,
    /// `--link-local-ip` on `network_mode`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub link_local_ips: Vec<String>,
    /// `GwPriority` of the endpoint on `network_mode`: the endpoint with the
    /// highest one provides the container's default gateway.
    #[serde(default)]
    pub gw_priority: i64,
    /// `--dns`, `--dns-search`, `--dns-option`.
    #[serde(default)]
    pub dns: Vec<String>,
    #[serde(default)]
    pub dns_search: Vec<String>,
    #[serde(default)]
    pub dns_options: Vec<String>,
    /// `--domainname`.
    #[serde(default)]
    pub domainname: String,
    /// `--link` on the default bridge: /etc/hosts entries for these
    /// containers. On a user-defined network links are its DNS's
    /// (`endpoint_links`).
    #[serde(default)]
    pub links: Vec<Link>,
    /// HostConfig's Ulimits, Sysctls, Devices, DeviceCgroupRules and
    /// GroupAdd as given; see [`super::hostopts`].
    #[serde(default)]
    pub host_opts: serde_json::Value,
    #[serde(default)]
    pub declared: Declared,
}

/// What inspect shows of the create request and the image's config as
/// Docker keeps them in the container's: the effects are in the other
/// fields of [`Spec`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Declared {
    /// `HostConfig.PortBindings`: each `80/tcp` key's bindings as given.
    pub port_bindings: BTreeMap<String, Vec<HostPort>>,
    pub publish_all_ports: bool,
    /// `Config.ExposedPorts`, the image's included.
    pub exposed_ports: BTreeSet<String>,
    /// `Config.Volumes`, the image's included.
    pub volumes: BTreeSet<String>,
    /// `HostConfig.Tmpfs`: each mount point's options as given.
    pub tmpfs: BTreeMap<String, String>,
    /// `Config.StopSignal` as given, else the image's; empty for neither.
    pub stop_signal: String,
    /// `HostConfig.Binds` as given: `None` for a request that sent null or
    /// no list (inspect says null), `Some([])` for an empty one, as moby
    /// echoes both. Records from before it was kept have `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binds: Option<Vec<String>>,
    /// `HostConfig.VolumesFrom` as given, likewise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volumes_from: Option<Vec<String>>,
    /// `HostConfig.Mounts`: each mount as given (see `api::said`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mounts: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub annotations: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub container_id_file: String,
    /// The `ImageManifestDescriptor` of the image the container was made
    /// from, as it was at create: moby keeps it in the container, so it
    /// outlives the image (CTRS-198). `None` in records from before it was
    /// kept, which inspect then looks up in the image store.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_manifest: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_target: Option<String>,
}

impl Declared {
    /// `HostConfig.PortBindings` for bindings ctrs was given itself, as the
    /// Docker CLI would have sent them: an unset host port is empty.
    fn port_bindings_of(ports: &[super::ports::Binding]) -> BTreeMap<String, Vec<HostPort>> {
        let mut out: BTreeMap<String, Vec<HostPort>> = BTreeMap::new();
        for b in ports {
            let host_port = match (b.host_port, b.host_port_end) {
                (0, _) => String::new(),
                (only, 0) => only.to_string(),
                (first, last) => format!("{first}-{last}"),
            };
            out.entry(format!("{}/{}", b.container_port, b.proto)).or_default().push(HostPort { host_ip: b.host_ip.clone(), host_port });
        }
        out
    }
}

/// One binding in `HostConfig.PortBindings`, its fields as given.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPort {
    pub host_ip: String,
    pub host_port: String,
}

/// One `--link name:alias`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    /// The linked container's id, and its name when the link was made.
    pub id: String,
    pub name: String,
    pub alias: String,
}

/// cgroup limits as saved with a container; see [`ctrs_proto::Limits`].
/// Fields that came after the first ones keep Docker's own form, so
/// inspect shows them as given.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    pub memory_max: u64,
    /// `--cpu-quota` and `--cpu-period` (0: 100 ms), or what `--cpus` made
    /// them in records from before `nano_cpus`.
    pub cpu_quota: u64,
    pub cpu_period: u32,
    pub cpu_weight: u32,
    pub pids_max: u32,
    #[serde(default)]
    pub shm_size: u64,
    /// `--cpus`, in billionths of a CPU: so much time of every 100 ms.
    #[serde(default)]
    pub nano_cpus: u64,
    /// `--cpu-shares`, which `cpu_weight` was converted from.
    #[serde(default)]
    pub cpu_shares: u64,
    #[serde(default)]
    pub cpuset_cpus: String,
    #[serde(default)]
    pub cpuset_mems: String,
    #[serde(default)]
    pub memory_reservation: u64,
    /// Docker's `MemorySwap`: memory plus swap, -1 for no swap limit, 0
    /// for twice the memory limit.
    #[serde(default)]
    pub memory_swap: i64,
    #[serde(default)]
    pub blkio_weight: u16,
}

impl Limits {
    pub fn wire(&self) -> ctrs_proto::Limits {
        let set = |list: &str| ctrs_proto::CpuSet::parse(list).unwrap_or_default();
        let swap = match (self.memory_max, self.memory_swap) {
            (_, -1) => ctrs_proto::Swap::Unlimited,
            (0, _) => ctrs_proto::Swap::Unset,
            (m, 0) => ctrs_proto::Swap::Bytes(m),
            (m, total) => ctrs_proto::Swap::Bytes((total as u64).saturating_sub(m)),
        };
        let (cpu_quota, cpu_period) = match self.nano_cpus {
            0 => (self.cpu_quota, self.cpu_period),
            n => (n * 100_000 / 1_000_000_000, 100_000),
        };
        ctrs_proto::Limits {
            memory_max: self.memory_max,
            cpu_quota,
            cpu_period,
            cpu_weight: self.cpu_weight,
            pids_max: self.pids_max,
            shm_size: self.shm_size,
            cpuset_cpus: set(&self.cpuset_cpus),
            cpuset_mems: set(&self.cpuset_mems),
            memory_low: self.memory_reservation,
            swap,
            blkio_weight: self.blkio_weight,
        }
    }
}

/// One `HostConfig` per-device block IO setting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceIo {
    /// The `HostConfig` field: `BlkioWeightDevice`, `BlkioDeviceReadBps`,
    /// `BlkioDeviceWriteBps`, `BlkioDeviceReadIOps` or `BlkioDeviceWriteIOps`.
    pub field: String,
    /// The device in the guest (or on a Linux host).
    pub path: String,
    /// The weight, or the rate in bytes or operations a second.
    pub value: u64,
}

impl DeviceIo {
    /// The guest's `opts` line.
    fn line(&self) -> String {
        match self.field.as_str() {
            "BlkioWeightDevice" => format!("ioweight\t{}\t{}", self.path, self.value),
            field => {
                let key = match field {
                    "BlkioDeviceReadBps" => "rbps",
                    "BlkioDeviceWriteBps" => "wbps",
                    "BlkioDeviceReadIOps" => "riops",
                    _ => "wiops",
                };
                format!("iomax\t{}\t{key}\t{}", self.path, self.value)
            }
        }
    }
}

/// Who starts a container.
enum Starter {
    User,
    /// The engine as it comes up, as a user would: earlier stops and
    /// restarts no longer count.
    Engine,
    /// The container's restart policy, after an exit.
    Policy,
}

struct BindSource<'a> {
    guest: &'a str,
    given: &'a str,
    made_when_missing: bool,
}

impl Spec {
    pub(super) fn display_image_id(&self) -> &str {
        self.declared.image_target.as_deref().unwrap_or(&self.image_id)
    }

    fn bind_sources(&self) -> impl Iterator<Item = BindSource<'_>> {
        self.mount_info.iter().filter(|m| m["Type"] == "bind").filter_map(|m| {
            let (given, dst) = (m["Source"].as_str()?, m["Destination"].as_str()?);
            self.mounts.iter().find_map(|line| {
                let mut fields = line.split('\t');
                let (guest, target, flags) = (fields.next()?, fields.next()?, fields.next().unwrap_or(""));
                (target == dst).then(|| BindSource { guest, given, made_when_missing: flags.split(',').any(|f| f == "create") })
            })
        })
    }

    fn with_given_sources(&self, text: &str) -> String {
        let mut binds: Vec<BindSource<'_>> = self.bind_sources().filter(|b| b.guest != b.given).collect();
        binds.sort_by_key(|b| std::cmp::Reverse(b.guest.len()));
        binds.iter().fold(text.to_owned(), |text, b| replace_path(&text, b.guest, b.given))
    }

    /// The guest's `opts` lines for a start or an exec.
    pub fn guest_opts(&self) -> Result<Vec<String>, Error> {
        let mut lines = super::hostopts::guest_lines(&self.host_opts).map_err(Error::BadRequest)?;
        if self.oom_score_adj != 0 {
            lines.push(format!("oom_score_adj\t{}", self.oom_score_adj));
        }
        lines.extend(self.device_io.iter().map(DeviceIo::line));
        if !self.cgroup_parent.is_empty() {
            lines.push(format!("cgroup_parent\t{}", self.cgroup_parent));
        }
        lines.extend(self.namespace_lines());
        let security = self.security()?;
        if !self.privileged {
            if let super::api::security::Seccomp::Profile(json) = &security.seccomp {
                let caps = super::api::cap_names(self.caps);
                lines.extend(super::api::security::profile_lines(json, &caps).map_err(Error::BadRequest)?.unwrap_or_default());
            }
            if let (Some(masked), Some(readonly)) = (&self.masked_paths, &self.readonly_paths) {
                lines.push("paths\tset".to_owned());
                lines.extend(masked.iter().map(|p| format!("paths\tmasked\t{p}")));
                lines.extend(readonly.iter().map(|p| format!("paths\treadonly\t{p}")));
            }
            if security.writable_cgroups {
                lines.push("cgroups\twritable".to_owned());
            }
        }
        Ok(lines)
    }

    /// `--security-opt`, as Docker reads it.
    pub fn security(&self) -> Result<super::api::security::SecurityOpts, Error> {
        super::api::security::parse(&self.security_opt).map_err(Error::BadRequest)
    }

    /// The guest's `ns` lines: every namespace that is not the container's own.
    fn namespace_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        match self.pid_mode.as_str() {
            "host" => lines.push("ns\tpid\thost".to_owned()),
            m => lines.extend(m.strip_prefix("container:").map(|id| format!("ns\tpid\tcontainer\t{id}"))),
        }
        match self.ipc_mode.as_str() {
            m @ ("shareable" | "none" | "host") => lines.push(format!("ns\tipc\t{m}")),
            m => lines.extend(m.strip_prefix("container:").map(|id| format!("ns\tipc\tcontainer\t{id}"))),
        }
        if self.uts_mode == "host" {
            lines.push("ns\tuts\thost".to_owned());
        }
        if self.cgroupns_mode == "host" {
            lines.push("ns\tcgroup\thost".to_owned());
        }
        lines
    }

    /// Whether it has left every network it was on, and so has none, not
    /// even the one that is called `none`.
    pub fn off_networks(&self) -> bool {
        self.asked_mode.is_some() && self.network_mode == "none"
    }

    /// Its links on `network_mode`, a user-defined network, with those that
    /// an engine saved before they were the endpoint's.
    fn network_links(&self) -> impl Iterator<Item = (&str, &str)> {
        given_links(self.endpoint_links.as_ref()).chain(self.links.iter().map(|l| (l.name.as_str(), l.alias.as_str())))
    }

    /// The names of the networks that it is on, its first one first.
    pub fn network_names(&self) -> impl Iterator<Item = &String> {
        let first = (!self.off_networks()).then_some(&self.network_mode);
        first.into_iter().chain(self.extra_networks.iter().map(|x| &x.name))
    }

    /// Containers whose namespaces this one joins, which must run first.
    pub fn joins(&self) -> impl Iterator<Item = &str> {
        [&self.network_mode, &self.pid_mode, &self.ipc_mode].into_iter().filter_map(|m| m.strip_prefix("container:"))
    }

    /// Whether `--sysctl net.ipv6.conf.{all,default,<ifname>}.disable_ipv6=1`
    /// turns IPv6 off on `ifname`: then it gets no IPv6 address (and no AAAA
    /// record), as with Docker.
    pub fn ipv6_disabled(&self, ifname: &str) -> bool {
        super::hostopts::ipv6_disabled(&self.host_opts, ifname)
    }

    /// The security flags for the guest: seccomp, no-new-privileges, read-only root.
    pub fn security_flags(&self) -> Result<u32, Error> {
        let security = self.security()?;
        let mut f = 0;
        let unconfined = match &security.seccomp {
            super::api::security::Seccomp::Unconfined => true,
            super::api::security::Seccomp::Profile(json) => super::api::security::profile_lines(json, &[]).map_err(Error::BadRequest)?.is_none(),
            super::api::security::Seccomp::Default => false,
        };
        if unconfined {
            f |= run_flags::NO_SECCOMP;
        }
        if security.no_new_privileges {
            f |= run_flags::NO_NEW_PRIVS;
        }
        if self.readonly_rootfs {
            f |= run_flags::READONLY_ROOTFS;
        }
        Ok(f)
    }
}

/// A container on a network: (id, name, ip, IPv6 ip).
pub type Member = (String, String, Option<[u8; 4]>, Option<[u8; 16]>, Option<Endpoint>);

/// A volume a container mounts, as its `volume mount` event names it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct VolumeMount {
    name: String,
    destination: String,
    driver: String,
    propagation: String,
    rw: bool,
}

/// The volumes, named and anonymous, among a container's mounts, in the
/// order of its `Mounts`; binds and tmpfs mounts have no volume events.
fn volume_mounts(mount_info: &[serde_json::Value]) -> Vec<VolumeMount> {
    mount_info
        .iter()
        .filter(|m| m["Type"] == "volume")
        .map(|m| VolumeMount {
            name: m["Name"].as_str().unwrap_or_default().to_owned(),
            destination: m["Destination"].as_str().unwrap_or_default().to_owned(),
            driver: m["Driver"].as_str().unwrap_or("local").to_owned(),
            propagation: m["Propagation"].as_str().unwrap_or_default().to_owned(),
            rw: m["RW"].as_bool().unwrap_or(true),
        })
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtraNetwork {
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    /// A fixed address on it (`IPAMConfig.IPv4Address`); empty for any.
    #[serde(default)]
    pub ipv4_address: String,
    /// A fixed IPv6 address on it (`IPAMConfig.IPv6Address`); empty for any.
    #[serde(default)]
    pub ipv6_address: String,
    #[serde(default)]
    pub mac_address: String,
    /// The request's `Aliases` was a list, though an empty one, which
    /// Docker shows as `[]` rather than null.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub aliases_listed: bool,
    /// The request's `DriverOpts`, kept as Docker keeps them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver_opts: Option<BTreeMap<String, String>>,
    /// The request's `Links` as given, `name:alias` each: what this
    /// container alone finds others on the network by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub links: Option<Vec<String>>,
    /// More addresses for the interface (`IPAMConfig.LinkLocalIPs`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub link_local_ips: Vec<String>,
    /// `GwPriority`: the endpoint with the highest one provides the
    /// container's default gateway (API 1.48+).
    #[serde(default)]
    pub gw_priority: i64,
}

/// A running container's interface on a bridge network: `slot` names its
/// veth for the guest (`eth<slot>` in `NetAttach`), `name` is the one the
/// container sees.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Iface {
    network: String,
    slot: u32,
    name: String,
}

const ENDPOINT_IFNAME: &str = "com.docker.network.endpoint.ifname";
/// The guest's default-gateway choice reads these additive network options
/// (crates/ctrs-init/src/linux/net.rs): the endpoint's `GwPriority` and the
/// network's name, for moby's `Endpoint.Less` order.
const GW_PRIORITY: &str = "gwpriority";
const NETWORK_NAME: &str = "netname";
pub(super) const ENDPOINT_SYSCTLS: &str = "com.docker.network.endpoint.sysctls";

impl Iface {
    /// libnetwork's choice: the name the endpoint's options ask for, else
    /// the network's prefix and the lowest number none of `taken` has
    /// (`osl.generateIfaceName`).
    fn named(network: &str, prefix: &str, slot: u32, taken: &[Iface], driver_opts: Option<&BTreeMap<String, String>>) -> Iface {
        let name = match driver_opts.and_then(|o| o.get(ENDPOINT_IFNAME)).filter(|n| !n.is_empty()) {
            Some(n) => n.clone(),
            None => {
                let mut used: Vec<i64> = taken.iter().filter_map(|i| i.name.strip_prefix(prefix)).filter(|s| *s != "-0").filter_map(go_atoi).filter(|v| *v >= 0).collect();
                used.sort_unstable();
                let free = used.iter().enumerate().find(|(i, v)| *i as i64 != **v).map_or(used.len(), |(i, _)| i);
                format!("{prefix}{free}")
            }
        };
        Iface { network: network.to_owned(), slot, name }
    }

    /// The guest's settings for it: its name when that is not `eth<slot>`,
    /// and the endpoint's interface sysctls.
    fn opts(&self, driver_opts: Option<&BTreeMap<String, String>>) -> Vec<String> {
        use ctrs_proto::net_opts as k;
        let mut opts = Vec::new();
        if self.name != format!("eth{}", self.slot) {
            opts.push(format!("{}={}", k::IFNAME, self.name));
        }
        if let Some(list) = driver_opts.and_then(|o| o.get(ENDPOINT_SYSCTLS)) {
            opts.extend(list.split(',').map(|sc| format!("{}={sc}", k::SYSCTL)));
        }
        opts
    }

    /// The guest's refusal when another of the container's interfaces has
    /// this one's name, as the kernel words it to libnetwork.
    fn clash(&self, id: &str) -> Error {
        let veth = ctrs_proto::extra_veth(id, self.slot);
        Error::Io(io::Error::other(format!("failed to set up container networking: failed to add interface {veth} to sandbox: error renaming interface \"{veth}\" to \"{}\": file exists", self.name)))
    }
}

/// A container's endpoint on an extra network, its addresses taken.
struct ExtraEndpoint {
    net: super::network::Network,
    ip: [u8; 4],
    ip6: Option<[u8; 16]>,
    names: Vec<String>,
    opts: Vec<String>,
    endpoint: Endpoint,
}

/// One of a running container's endpoints, as libnetwork makes one at each
/// start or connect: a new ID, and on a bridge the interface's MAC address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub id: String,
    pub mac: String,
}

impl Endpoint {
    /// `mac` empty for an endpoint with no interface.
    fn new(mac: String) -> Endpoint {
        Endpoint { id: random_hex(32), mac }
    }
}

/// The MAC an interface gets unless its endpoint asks for one: a fresh
/// random, locally administered unicast address at each start or connect,
/// as moby 28's `netutils.GenerateRandomMAC` makes it. An address is reused
/// at once and the MAC is not, so the guest announces it with unsolicited
/// ARP and NA (Docker 28 does too) and neighbours update their entries.
fn interface_mac(asked: &str) -> String {
    if !asked.is_empty() {
        return asked.to_ascii_lowercase();
    }
    let mut b = [0u8; 6];
    if std::fs::File::open("/dev/urandom").and_then(|mut f| io::Read::read_exact(&mut f, &mut b)).is_err() {
        let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0).to_le_bytes();
        b[..6].copy_from_slice(&t[..6]);
    }
    b[0] = (b[0] & 0xfe) | 0x02;
    format!("{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", b[0], b[1], b[2], b[3], b[4], b[5])
}

impl ExtraEndpoint {
    /// The `NetAttach` that plugs the container `id` in as `iface`.
    fn frame(&self, id: &str, iface: &Iface) -> Vec<u8> {
        let mut out = Vec::new();
        ctrs_proto::encode_net_attach(&mut out, id, &format!("eth{}", iface.slot), &self.net.bridge, self.ip, self.net.prefix, self.net.gateway, &self.names, &self.opts);
        out
    }
}

/// A container's times from before a start, which a failed start keeps.
#[derive(Debug, Clone, Copy)]
struct BeforeStart {
    started: Option<SystemTime>,
    finished: Option<SystemTime>,
    /// Which run this start makes ([`Container::in_run`]).
    run: u64,
}

/// The guest's settings for a container's port on network `n`'s bridge.
fn bridge_opts(n: &super::network::Network) -> Vec<String> {
    use ctrs_proto::net_opts as k;
    let mut opts = Vec::new();
    for (on, key) in [(n.internal, k::INTERNAL), (n.no_ipv4, k::NO_IPV4), (n.isolated(), k::ISOLATED), (!n.masquerade(), k::NO_MASQUERADE), (n.bridge_without_ipv4(), k::BRIDGE_NO_IPV4)] {
        if on {
            opts.push(format!("{key}=1"));
        }
    }
    if let Some(mtu) = n.mtu() {
        opts.push(format!("{}={mtu}", k::MTU));
    }
    opts
}

/// The name and the alias of each of an endpoint's `Links`.
fn given_links(links: Option<&Vec<String>>) -> impl Iterator<Item = (&str, &str)> {
    links.into_iter().flatten().filter_map(|l| super::api::parse_link(l))
}

/// The guest's settings for an endpoint's links and link-local addresses.
fn link_opts<'a>(links: impl Iterator<Item = (&'a str, &'a str)>, link_local_ips: &[String]) -> Vec<String> {
    use ctrs_proto::net_opts as k;
    let links = links.map(|(name, alias)| format!("{}={name}:{alias}", k::LINK));
    // libnetwork's prefix lengths for them.
    links.chain(link_local_ips.iter().map(|ip| format!("{}={ip}/{}", k::LINK_LOCAL, if ip.contains(':') { 64 } else { 16 }))).collect()
}

/// Go's `strconv.Atoi`: an optional sign, then decimal digits.
fn go_atoi(s: &str) -> Option<i64> {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// What libnetwork's `validateEndpointSettings` refuses in an endpoint's
/// driver options, as it says it: interface sysctls that do not name the
/// interface `IFNAME`, or whose family is not ipv4, ipv6 or mpls.
pub fn endpoint_settings_error(driver_opts: Option<&BTreeMap<String, String>>) -> Option<String> {
    let list = driver_opts.and_then(|o| o.get(ENDPOINT_SYSCTLS))?;
    let errs: Vec<String> = list
        .split(',')
        .filter(|sc| {
            let parts: Vec<&str> = sc.splitn(5, '.').collect();
            parts.len() != 5 || !matches!(parts[1], "ipv4" | "ipv6" | "mpls") || !matches!(parts[3], "IFNAME" | "ifname")
        })
        .map(|sc| format!("unrecognised network interface sysctl '{sc}'; represent 'net.X.Y.ethN.Z=V' as 'net.X.Y.IFNAME.Z=V', 'X' must be 'ipv4', 'ipv6' or 'mpls'"))
        .collect();
    match errs.as_slice() {
        [] => None,
        [one] => Some(format!("invalid endpoint settings:\n{one}")),
        many => Some(format!("invalid endpoint settings:\n{}", many.iter().map(|e| format!("* {e}")).collect::<Vec<_>>().join("\n"))),
    }
}

#[derive(Debug)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub spec: Spec,
    pub layers: Vec<String>,
    pub created: SystemTime,
    pub status: Status,
    pub started: Option<SystemTime>,
    pub finished: Option<SystemTime>,
    pub exit_code: i32,
    /// Docker's `State.Error`: why its last start failed, until one succeeds.
    pub error: String,
    /// Its last run ended with the kernel killing it for memory.
    pub oom_killed: bool,
    /// Its last run ended because the VM or the engine stopped under it,
    /// not because the container failed: Docker's exit code 255, but not a crash.
    pub vm_stopped: bool,
    /// Set by `stop`/`kill`: no automatic restart until started again.
    pub stopped_by_user: bool,
    /// The `docker restart`s under way of a `--rm` container: until they are
    /// done an exit leaves it, and the last of them removes it if it has
    /// ended by then ([`Engine::remove_if_over`]).
    restarts: u32,
    /// The exits of such a container whose events are still to be sent: they
    /// come before its `destroy`.
    exits_untold: u32,
    /// The guest leaves this run's files when it exits, `--rm` or not.
    guest_keeps: bool,
    pub restart_count: u32,
    /// Short runs in a row, for restart backoff only (see
    /// `restart_backoff`); `restart_count` is Docker's cumulative count and
    /// never resets on a long one.
    fail_streak: u32,
    /// How many times it has exited; `wait?condition=next-exit` waits for this to grow.
    exits: u64,
    /// Terminal size asked for before the process existed.
    size: Option<(u16, u16)>,
    /// Its address while running on a bridge network.
    pub ip: Option<[u8; 4]>,
    /// Its first process while running, as the agent's kernel numbers it
    /// (the host's on a Linux host, the VM's otherwise); 0 when not running.
    pub pid: u32,
    /// Published ports while running.
    pub forwards: Option<super::ports::Forwards>,
    /// Frozen by `docker pause`.
    pub paused: bool,
    /// Addresses on `spec.extra_networks` while running, as (network, ip).
    pub extra_ips: Vec<(String, [u8; 4])>,
    /// Its interfaces on bridge networks while running, the first one's
    /// first.
    ifaces: Vec<Iface>,
    /// IPv6 addresses while running: on `network_mode`, and on extra
    /// networks as (network, ip). Only networks with IPv6 give one.
    pub ip6: Option<[u8; 16]>,
    pub extra_ip6s: Vec<(String, [u8; 16])>,
    /// The network each of its endpoints joined at its last start, by
    /// name: moby keeps an endpoint's NetworkID once the container ran,
    /// and finds the network by it at the next start.
    pub endpoint_networks: BTreeMap<String, String>,
    /// Its endpoints while it runs, by network, as inspect names them.
    pub endpoints: BTreeMap<String, Endpoint>,
    /// True while the guest has the process. Until then, input is held here:
    /// `docker run -i` attaches and sends stdin before it starts the container.
    live: bool,
    early_input: Vec<u8>,
    early_close: bool,
    /// `docker logs`: its output on disk, and who follows it.
    log: Arc<Mutex<super::logfile::Log>>,
    attached: Attached,
    /// Held while a chunk of output goes to the log and to the clients
    /// attached, so that [`Engine::attach_after_log`] finds it in both or
    /// in neither. Taken before the engine's lock, never under it.
    turn: Arc<Mutex<()>>,
}

impl Container {
    /// Whether it is in the run that began after `exits` exits, or starting
    /// it: what a start learns or sets up may come after its program's end.
    fn in_run(&self, exits: u64) -> bool {
        self.status == Status::Running && self.exits == exits
    }

    /// Counts the end of a run, or of a start that failed. Input still held
    /// was for that one.
    fn end_run(&mut self) {
        self.exits += 1;
        self.live = false;
        self.early_input = Vec::new();
        self.early_close = false;
    }

    pub fn argv(&self) -> Vec<String> {
        self.spec.entrypoint.iter().chain(&self.spec.cmd).cloned().collect()
    }

    pub fn short_id(&self) -> &str {
        &self.id[..12]
    }

    /// Its address on `network`, while it runs there.
    fn address_on(&self, network: &str) -> Option<[u8; 4]> {
        if self.spec.network_mode == network { self.ip } else { self.extra_ips.iter().find(|(n, _)| n == network).map(|(_, ip)| *ip) }
    }

    /// The line of /etc/hosts that a container linked to this one has.
    fn link_line(&self, ip: [u8; 4], alias: &str) -> String {
        let hostname = if self.spec.hostname.is_empty() { self.short_id() } else { self.spec.hostname.as_str() };
        let name = if alias == self.name { String::new() } else { format!(" {}", self.name) };
        format!("{}\t{alias} {hostname}{name}", super::network::ip_str(ip))
    }

    /// moby's `buildEndpointDNSNames`: what a user-defined network's DNS
    /// calls it, given its aliases there: its name, those, its short ID and
    /// its hostname, each once.
    pub fn dns_names(&self, aliases: &[String]) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for n in std::iter::once(self.name.as_str()).chain(aliases.iter().map(String::as_str)).chain([self.short_id(), &self.spec.hostname]) {
            if !n.is_empty() && !names.iter().any(|have| have == n) {
                names.push(n.to_owned());
            }
        }
        names
    }

    /// What its log driver knows of it.
    pub fn log_context(&self) -> super::logfile::LogContext {
        super::logfile::LogContext {
            id: self.id.clone(),
            name: self.name.clone(),
            image: self.spec.image.clone(),
            image_id: self.spec.image_id.clone(),
            command: self.argv(),
            created: super::time::rfc3339(self.created),
            labels: self.spec.labels.clone(),
            env: self.spec.env.clone(),
            daemon_host: host_name(),
        }
    }
}

impl Container {
    /// Takes the container off its first network: the next one it is on
    /// takes that place. The addresses it had there are the caller's.
    fn leave_first_network(&mut self) -> (Option<[u8; 4]>, Option<[u8; 16]>) {
        self.spec.asked_mode.get_or_insert_with(|| self.spec.network_mode.clone());
        self.spec.network_mode = "none".into();
        let had = (self.ip.take(), self.ip6.take());
        self.fill_first_network();
        had
    }

    /// One that is on no network but has been connected to one is on that
    /// one first.
    fn fill_first_network(&mut self) {
        if !self.spec.off_networks() {
            return;
        }
        let next = if self.spec.extra_networks.is_empty() { ExtraNetwork { name: "none".into(), ..Default::default() } } else { self.spec.extra_networks.remove(0) };
        if let Some(i) = self.extra_ips.iter().position(|(n, _)| *n == next.name) {
            self.ip = Some(self.extra_ips.remove(i).1);
        }
        if let Some(i) = self.extra_ip6s.iter().position(|(n, _)| *n == next.name) {
            self.ip6 = Some(self.extra_ip6s.remove(i).1);
        }
        if next.name != "none" && self.spec.asked_mode.as_ref() == Some(&next.name) {
            self.spec.asked_mode = None;
        }
        self.spec.network_mode = next.name;
        self.spec.aliases = next.aliases;
        self.spec.ipv4_address = next.ipv4_address;
        self.spec.ipv6_address = next.ipv6_address;
        self.spec.mac_address = next.mac_address;
        self.spec.endpoint_driver_opts = next.driver_opts;
        self.spec.endpoint_links = next.links;
        self.spec.link_local_ips = next.link_local_ips;
        self.spec.gw_priority = next.gw_priority;
    }
}

/// Whether a container in `network_mode` can publish ports. On a Linux host's
/// own network its ports are the host's already: a listener of the engine's
/// there took the port that the program was to open.
pub(super) fn publishes(network_mode: &str) -> bool {
    network_mode != "none" && !(cfg!(target_os = "linux") && network_mode == "host")
}

/// This machine's name, as the log drivers give it.
pub(super) fn host_name() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most buf.len() bytes into the buffer.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return String::new();
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

#[derive(Debug, Clone)]
pub struct ExecConfig {
    /// Initial terminal size (rows, cols).
    pub console_size: Option<(u16, u16)>,
    pub argv: Vec<String>,
    pub env: Vec<String>,
    pub cwd: String,
    pub user: String,
    pub tty: bool,
    pub stdin: bool,
    /// `exec --privileged`, or any exec in a privileged container.
    pub privileged: bool,
    /// ctrs's own (the Kubernetes service watcher): no events.
    pub internal: bool,
    /// The keys that detach a client from it, as moby's `term.ToBytes`
    /// reads `DetachKeys`; none for the default.
    pub detach_keys: Vec<u8>,
}

#[derive(Debug)]
pub struct Exec {
    pub id: String,
    pub container_id: String,
    pub config: ExecConfig,
    pub running: bool,
    pub exit_code: Option<i32>,
    /// Its process while running; 0 otherwise.
    pub pid: u32,
    attached: Attached,
    /// When it ended, or failed to start.
    ended: Option<std::time::Instant>,
}

/// How long an exec that ended can be inspected, as long as Docker keeps one
/// at most. They stayed as long as their container: a job that runs
/// `docker exec` every few seconds made the engine larger and slower by the day.
const EXEC_KEPT: Duration = Duration::from_secs(600);

impl Exec {
    fn kept(&self, now: std::time::Instant) -> bool {
        self.ended.is_none_or(|at| now.saturating_duration_since(at) < EXEC_KEPT)
    }
}

/// What [`Engine::attach`] gives a client.
pub type Joined = (String, bool, Output, u64);

/// What `docker logs` reads: the stored part, then (with `follow`) what comes after it.
pub struct Logs {
    pub tty: bool,
    pub past: super::logfile::Snapshot,
    /// What came after `past` and has no end of line yet. It is no record
    /// of the log, so `docker logs` does not show it.
    pub unfinished: Vec<output::Chunk>,
    pub live: Option<super::logfile::Follow>,
    /// What `--details` puts before each line (`labels`, `env`, `tag`).
    pub details: String,
}

fn lock_log(l: &Mutex<super::logfile::Log>) -> MutexGuard<'_, super::logfile::Log> {
    l.lock().unwrap_or_else(|e| e.into_inner())
}

/// What `containers.json` holds for one container.
#[derive(Serialize, Deserialize)]
struct Saved {
    id: String,
    name: String,
    spec: Spec,
    layers: Vec<String>,
    created_ns: u64,
    status: Status,
    started_ns: Option<u64>,
    finished_ns: Option<u64>,
    exit_code: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    error: String,
    #[serde(default)]
    oom_killed: bool,
    #[serde(default)]
    vm_stopped: bool,
    stopped_by_user: bool,
    restart_count: u32,
    #[serde(default)]
    fail_streak: u32,
    #[serde(default)]
    health: Option<super::health::Health>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    endpoint_networks: BTreeMap<String, String>,
}

/// A container's healthcheck while it has one: its `State.Health`, and
/// whether a monitor thread is probing. `epoch` changes whenever the monitor
/// should stop, so a thread that sees a different one quits.
#[derive(Debug, Default)]
struct HealthRun {
    health: super::health::Health,
    epoch: u64,
    monitoring: bool,
}

#[derive(Default)]
struct State {
    containers: HashMap<String, Container>,
    execs: HashMap<String, Exec>,
    /// Exit codes of recently removed containers, for `wait?condition=removed`
    /// (that is how `docker run --rm` learns the exit status). Bounded.
    removed: VecDeque<(String, i32)>,
    /// `State.Health` of containers with a healthcheck, by id.
    health: HashMap<String, HealthRun>,
    /// Copies by container id that the guest may still mount or write to the
    /// container's root for ([`CopyHold`]).
    copies: HashMap<String, usize>,
    /// The old names of containers whose new one is not on disk yet, and
    /// their ids: a rename that can't be recorded gives them back.
    renaming: HashMap<String, String>,
    /// Containers in a `docker update`, which changes some limits and keeps
    /// the others as it read them: the next one waits.
    updating: std::collections::HashSet<String>,
    /// Containers that a request connects to a network or takes off one now.
    networking: std::collections::HashSet<String>,
    /// Those that a request pauses or unpauses.
    freezing: std::collections::HashSet<String>,
    /// What each create under way keeps of the image store, by the id of its
    /// container ([`Creating`]).
    creating: HashMap<String, BTreeSet<String>>,
    /// Signals on their way to a container's process, by container: the next
    /// one is not started before they have left ([`Engine::signal_run`]).
    signals: HashMap<String, usize>,
}

impl State {
    /// The id of the container that has `name`, or may get it back.
    fn holder(&self, name: &str) -> Option<&str> {
        self.containers.values().find(|c| c.name == name).map(|c| &c.id).or_else(|| self.renaming.get(name)).map(String::as_str)
    }
}

/// Set while the daemon shuts down: exits then are not restarts.
static SHUTTING_DOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `docker stop`'s default wait, when neither the request nor the container sets one.
pub const DEFAULT_STOP_TIMEOUT: i64 = 10;

/// A stop timeout in seconds as a wait; negative means as long as it takes.
pub fn stop_wait(secs: i64) -> Duration {
    if secs < 0 { Duration::from_secs(365 * 86_400) } else { Duration::from_secs(secs as u64) }
}

/// Refuses an image with more layers than the guest can stack.
pub(super) fn few_enough_layers(image: &Image) -> Result<(), Error> {
    // The same layer twice, often the empty one, is stacked once.
    let layers = image.layers.iter().map(|l| &l.digest).collect::<std::collections::HashSet<_>>().len();
    if layers > ctrs_proto::MAX_LAYERS {
        return Err(Error::BadRequest(format!("image {} has {layers} layers, and a container can have at most {}", image.name, ctrs_proto::MAX_LAYERS)));
    }
    Ok(())
}

/// A volume that had the image's files once: the container may delete them.
fn fill_no_more(mount: &mut String) {
    let mut fields: Vec<&str> = mount.split('\t').collect();
    if let Some(flags) = fields.get_mut(2)
        && let Some(at) = flags.find(",copyup")
    {
        let without = [&flags[..at], &flags[at + ",copyup".len()..]].concat();
        *flags = &without;
        *mount = fields.join("\t");
    }
}

/// Whether a container's mount, as the guest is told of it, is a volume in
/// the guest that is filled from the image while it is empty.
fn fills_from_image(mount: &str) -> bool {
    let mut fields = mount.split('\t').skip(2);
    fields.next().is_some_and(|flags| flags.split(',').any(|f| f == "copyup")) && fields.next().is_none_or(str::is_empty)
}

/// Every layer a container uses: its image's, and those of the images it
/// mounts (`--mount type=image`).
fn layers_of(c: &Container) -> impl Iterator<Item = &str> {
    c.layers.iter().map(String::as_str).chain(c.spec.mounts.iter().filter_map(|m| super::api::image_mount_layers(m)).flatten())
}

/// A copy session with the guest.
pub struct CopyStream<'a> {
    pub stream: ctrs_vmm::VsockStream,
    _hold: CopyHold<'a>,
}

impl CopyStream<'_> {
    /// The stream alone, once the guest has answered a copy that only reads:
    /// it has its mount by then, and the container may start.
    pub fn answered(self) -> ctrs_vmm::VsockStream {
        self.stream
    }
}

/// Keeps a container from starting, and if it is not running from being
/// copied to or from again, while the guest works on its root. The guest
/// mounts the root of a stopped container anew for each copy: files that
/// come through one mount don't show in another that is there already, and
/// each mount clears the work directory they share. A start waits for as
/// long as the copy takes, as Docker's does on the container's lock.
struct CopyHold<'a> {
    engine: &'a Engine,
    id: String,
    /// The connection a copy into the container goes over.
    writes: Option<std::os::fd::OwnedFd>,
}

impl Drop for CopyHold<'_> {
    fn drop(&mut self) {
        // One its client left goes on until the guest has seen the end.
        if let Some(fd) = self.writes.take() {
            super::copyread::wait_closed(fd, Duration::from_secs(10));
        }
        let mut st = self.engine.lock();
        if let Some(n) = st.copies.get_mut(&self.id) {
            *n -= 1;
            if *n == 0 {
                st.copies.remove(&self.id);
            }
        }
        drop(st);
        self.engine.changed.notify_all();
    }
}

/// A create under way: its image and those it mounts are in use before the
/// container has its record, so none is removed under it. The container ran
/// all the same, but `docker commit` of it failed for good.
struct Creating<'a> {
    engine: &'a Engine,
    id: String,
}

impl<'a> Creating<'a> {
    fn begin(engine: &'a Engine, id: &str, spec: &Spec) -> Self {
        engine.lock().creating.insert(id.to_owned(), super::api::image_blobs(spec).map(str::to_owned).collect());
        Creating { engine, id: id.to_owned() }
    }
}

impl Drop for Creating<'_> {
    fn drop(&mut self) {
        self.engine.lock().creating.remove(&self.id);
    }
}

/// Keeps a container's networks from being changed by another request, and
/// the container from starting, while one of them changes: as on Docker's
/// lock of the container. It may still end, or go.
struct NetworkHold<'a> {
    engine: &'a Engine,
    id: String,
}

impl Drop for NetworkHold<'_> {
    fn drop(&mut self) {
        self.engine.lock().networking.remove(&self.id);
        self.engine.changed.notify_all();
    }
}

/// How many layers the guest unpacks at once for the containers and images
/// that wait for them, which bounds the memory and the disk's queue they take.
/// Up to twice as many if each beyond is the only one its image has on the
/// way: a small image does not wait for a large one.
const LAYERS_AT_ONCE: usize = 4;

/// The layers on their way into the guest, for the calls of
/// [`Engine::ensure_layers_with`] that sent them.
#[derive(Default)]
struct Unpacking {
    layers: Vec<(String, u64)>,
    /// The number of the last call.
    calls: u64,
    /// One goes by itself, or waits to: no other starts.
    alone: bool,
}

/// One layer's place among those on their way.
struct OnTheWay<'a> {
    engine: &'a Engine,
    digest: &'a str,
    alone: bool,
}

impl Drop for OnTheWay<'_> {
    fn drop(&mut self) {
        let mut st = self.engine.lock_unpacking();
        st.layers.retain(|(digest, _)| digest != self.digest);
        st.alone &= !self.alone;
        drop(st);
        self.engine.unpacked_one.notify_all();
    }
}

/// What a pull hands [`Engine::unpack_downloads`]: wake the VM, as the
/// manifest is read, or unpack a layer now in the store. `streamed` is the
/// connection the guest unpacked the layer from as it downloaded, which
/// answers whether it installed it; without one, or when it did not, the
/// layer goes to the guest from the store.
pub enum Downloaded {
    Wake,
    Layer { digest: String, media_type: String, streamed: Option<super::vmlink::CopyPortStream> },
}

/// Where a layer is on its way into the guest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayerUnpack {
    /// Sent; the guest is unpacking it.
    Started,
    /// The guest has it unpacked, now or from before.
    Done,
}

/// The bytes the guest last said each layer it has unpacked takes, and the
/// value of `layers_changed` its answer is from.
///
/// The answer is only ever from a measurement this process asked for after
/// reading that value (`measure`): the agent measures one snapshot at a
/// time and answers only the request that started it, so a second request
/// would wait for, and be answered with, the first one's older sizes. That
/// is why one measurement runs at a time.
#[derive(Default)]
struct Unpacked {
    measured: Mutex<Measured>,
    /// Held across a measurement, so no two run at once.
    asking: Mutex<()>,
}

#[derive(Default)]
struct Measured {
    /// The `layers_changed` value the sizes are from, once the guest has
    /// measured them.
    at: Option<u64>,
    sizes: HashMap<String, u64>,
}

impl Unpacked {
    /// Whether the sizes are what the guest has now: measured after the last
    /// change to its layer store. A layer that arrived without a bump leaves
    /// this true with a map that lacks it, which `measure` cannot produce
    /// from a later store state: an answer is asked for after the value is
    /// read, and any write from then on bumps the counter past it.
    fn current(&self, changed: u64) -> bool {
        self.measured.lock().unwrap_or_else(|e| e.into_inner()).at == Some(changed)
    }

    fn sizes(&self) -> HashMap<String, u64> {
        self.measured.lock().unwrap_or_else(|e| e.into_inner()).sizes.clone()
    }

    /// Asks the guest for its measurements, one request at a time, and keeps
    /// the per-layer sizes it names against `changed` as it read it before
    /// asking. Returns the lines it said, None if it did not answer in time.
    fn measure(&self, changed: &std::sync::atomic::AtomicU64, wait: Duration, ask: &dyn Fn(Duration) -> Option<Vec<String>>) -> Option<Vec<String>> {
        let _one_at_a_time = self.asking.lock().unwrap_or_else(|e| e.into_inner());
        let at = changed.load(std::sync::atomic::Ordering::SeqCst);
        let lines = ask(wait)?;
        let sizes = layer_sizes_of(&lines);
        *self.measured.lock().unwrap_or_else(|e| e.into_inner()) = Measured { at: Some(at), sizes };
        Some(lines)
    }
}

/// The per-layer sizes in a `Msg::Usage` reply's lines, by blob digest.
fn layer_sizes_of(lines: &[String]) -> HashMap<String, u64> {
    lines
        .iter()
        .filter_map(|l| match l.split(' ').collect::<Vec<_>>()[..] {
            ["l", hex, bytes] => Some((format!("sha256:{hex}"), bytes.parse().ok()?)),
            _ => None,
        })
        .collect()
}

/// Whether a thread frees unused layers, one at most
/// ([`Engine::collect_layers_soon`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Collecting {
    #[default]
    Idle,
    Running,
    /// Asked for again since the running collection began, which may have
    /// decided before the layers went unused.
    Again,
}

pub struct Engine {
    pub volumes: Mutex<super::volumes::Volumes>,
    /// Locked before `volumes` where both are.
    left_behind: Mutex<super::volumes::LeftBehind>,
    pub registry_mirrors: ctrs_image::registry::RegistryMirrors,
    pub insecure_registries: ctrs_image::insecure::InsecureRegistries,
    /// The VM, while it is awake. It sleeps (powers off, freeing all its
    /// memory) when idle, and boots again on the next request.
    link: Mutex<Option<Arc<VmLink>>>,
    #[cfg(target_os = "macos")]
    fs_events: OnceLock<super::fsevents::Watcher>,
    /// Unix seconds of the last API request; drives the idle sleep.
    last_activity: std::sync::atomic::AtomicU64,
    expected_vm_stop: std::sync::atomic::AtomicBool,
    /// Stopped from the window: the VM stays off, whatever asks for it
    /// (a build, a docker command, a share), until Start. Unlike the idle
    /// sleep, which the next request wakes. Kept across engine restarts by
    /// a file in the state dir (`stopped`).
    stopped: std::sync::atomic::AtomicBool,
    pub store: Store,
    pub networks: Mutex<Networks>,
    state: Mutex<State>,
    changed: Condvar,
    /// Held while the guest is told a container's names: the last to tell
    /// them has read the newest.
    naming: Mutex<()>,
    /// The layers on their way into the guest.
    unpacking: Mutex<Unpacking>,
    /// Notified whenever one has arrived or failed.
    unpacked_one: Condvar,
    collecting: Mutex<Collecting>,
    /// Counts the changes to the guest's unpacked layers: each send of
    /// layers it did not have, each collection of unused ones, and each
    /// boot, which starts with one.
    layers_changed: std::sync::atomic::AtomicU64,
    /// The bytes each layer the guest has unpacked takes, by blob digest,
    /// and the value of `layers_changed` when the guest measured them.
    unpacked: Unpacked,
    /// Whether the guest's virtiofs share takes layer blobs (`/mnt/mac`).
    /// Cleared for good on the first fetch that cannot be read, so a VM
    /// without the share pays one failed round trip, not one per layer.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    layer_vfs: std::sync::atomic::AtomicBool,
    /// `containers.json`, `volumes.json` and `networks.json`.
    records: super::Records,
    volume_records: super::Records,
    network_records: super::Records,
    me: OnceLock<Weak<Engine>>,
    /// Containers whose restart policy would have started them when the
    /// daemon came up, held because ctrs was stopped (Start starts them) or
    /// because the VM did not boot (`retry_held` tries it again).
    held_restarts: Mutex<Vec<String>>,
    /// Memory ceiling and the balloon's current target, in bytes. The
    /// ceiling is read again at each boot, so Settings applies on restart.
    ceiling: std::sync::atomic::AtomicU64,
    /// CPUs the running VM has.
    cpus: std::sync::atomic::AtomicUsize,
    memory_target: Mutex<u64>,
    /// What the guest last used, in bytes (0 while asleep): the balloon's
    /// measure, without the pages the balloon itself holds.
    memory_used: std::sync::atomic::AtomicU64,
    /// How starved of memory the guest is: PSI "full avg10" in hundredths
    /// of a percent (0 while asleep), and processes killed for memory since it booted.
    memory_stall: std::sync::atomic::AtomicU64,
    oom_kills: std::sync::atomic::AtomicU64,
    /// How busy the VM was over the last couple of seconds, in hundredths of a
    /// percent of all its CPUs (0 while asleep).
    cpu_permyriad: std::sync::atomic::AtomicU32,
    /// `docker events`: recent ones for `--since`, and who is listening.
    events: Mutex<Events>,
    /// Signalled when a container's start is announced (see [`Starting`]).
    announced: Condvar,
}

/// How long an image list waits for the guest to measure its layers
/// before it reports the sizes it knew.
const UNPACKED_WAIT: Duration = Duration::from_secs(10);

/// Events kept for `docker events --since`.
const RECENT_EVENTS: usize = 512;
/// Events queued for a slow listener before it starts missing some, as
/// many as moby queues.
const EVENT_QUEUE: usize = 1024;

/// Events streams whose handler has not finished, which the engine's
/// shutdown waits for.
static OPEN_EVENT_STREAMS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A listener's events to come; it is an open stream until dropped, which
/// its handler does once it has ended its response.
pub struct Subscription {
    pub events: Receiver<serde_json::Value>,
    /// Its listener is dropped by the next one once this is.
    _open: Arc<()>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        OPEN_EVENT_STREAMS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[derive(Default)]
struct Events {
    recent: VecDeque<serde_json::Value>,
    /// Each with what its [`Subscription`] holds.
    listeners: Vec<(std::sync::mpsc::SyncSender<serde_json::Value>, Weak<()>)>,
    /// Containers being started whose `start` is not sent yet, each with
    /// the events of an exit that came first, which wait for it.
    unannounced: HashMap<String, Vec<PendingEvent>>,
}

/// An event before it is sent: what `Engine::emit` takes.
struct PendingEvent {
    typ: &'static str,
    action: String,
    actor: String,
    attributes: serde_json::Map<String, serde_json::Value>,
    /// The container id and image old clients read on container events.
    legacy: Option<(String, String)>,
}

impl PendingEvent {
    fn new(typ: &'static str, action: &str, actor: &str, attributes: serde_json::Map<String, serde_json::Value>, legacy: Option<(&str, &str)>) -> PendingEvent {
        log_event(typ, action, actor, &attributes);
        PendingEvent { typ, action: action.to_owned(), actor: actor.to_owned(), attributes, legacy: legacy.map(|(id, from)| (id.to_owned(), from.to_owned())) }
    }

    fn container(action: &str, id: &str, image: &str, mut attributes: serde_json::Map<String, serde_json::Value>, extra: &[(&str, String)]) -> PendingEvent {
        for (k, v) in extra {
            attributes.insert((*k).to_owned(), v.clone().into());
        }
        PendingEvent::new("container", action, id, attributes, Some((id, image)))
    }

    /// A volume's `mount` or `unmount` by a container, as Docker sends
    /// them around its start and its exit: the mount names where and how.
    fn volume_use(action: &str, mount: &VolumeMount, container: &str) -> PendingEvent {
        let mut attributes = serde_json::Map::new();
        attributes.insert("container".into(), container.into());
        if action == "mount" {
            attributes.insert("destination".into(), mount.destination.clone().into());
        }
        attributes.insert("driver".into(), mount.driver.clone().into());
        if action == "mount" {
            attributes.insert("propagation".into(), mount.propagation.clone().into());
            attributes.insert("read/write".into(), mount.rw.to_string().into());
        }
        PendingEvent::new("volume", action, &mount.name, attributes, None)
    }

    /// A volume's `destroy`.
    fn volume_destroy(name: &str) -> PendingEvent {
        let mut attributes = serde_json::Map::new();
        attributes.insert("driver".into(), "local".into());
        PendingEvent::new("volume", "destroy", name, attributes, None)
    }

    /// A network's event; `connect` and `disconnect` name the container.
    fn network(action: &str, net: &super::network::Network, container: Option<&str>) -> PendingEvent {
        let mut attributes = serde_json::Map::new();
        if let Some(c) = container {
            attributes.insert("container".into(), c.into());
        }
        attributes.insert("name".into(), net.name.clone().into());
        attributes.insert("type".into(), net.driver.clone().into());
        PendingEvent::new("network", action, &net.id, attributes, None)
    }
}

impl Events {
    /// Sends an event to every listener and keeps it for `--since`.
    fn send(&mut self, ev: PendingEvent) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let mut json = serde_json::json!({
            "Type": ev.typ,
            "Action": ev.action,
            "Actor": {"ID": ev.actor, "Attributes": ev.attributes},
            "scope": "local",
            "time": now.as_secs(),
            "timeNano": now.as_nanos() as u64,
        });
        if let Some((id, from)) = ev.legacy {
            json["status"] = ev.action.into();
            json["id"] = id.into();
            json["from"] = from.into();
        }
        self.recent.push_back(json.clone());
        while self.recent.len() > RECENT_EVENTS {
            self.recent.pop_front();
        }
        self.listeners.retain(|(tx, _)| !matches!(tx.try_send(json.clone()), Err(std::sync::mpsc::TrySendError::Disconnected(_))));
    }

    /// Sends events of container `id`'s exit, unless its `start` is still
    /// to be sent: then they follow it.
    fn send_after_start(&mut self, id: &str, events: Vec<PendingEvent>) {
        if let Some(held) = self.unannounced.get_mut(id) {
            held.extend(events);
            return;
        }
        for ev in events {
            self.send(ev);
        }
    }
}

fn lock_events(events: &Mutex<Events>) -> MutexGuard<'_, Events> {
    events.lock().unwrap_or_else(|e| e.into_inner())
}

/// A container's start from the moment it is marked running until its
/// `start` event is sent; dropped without [`Starting::announce`] (the
/// start failed), it sends what it held.
struct Starting<'a> {
    events: &'a Mutex<Events>,
    announced: &'a Condvar,
    /// Until the start is announced.
    id: Option<String>,
}

impl<'a> Starting<'a> {
    /// Waits until an earlier start of the same container is announced: a
    /// restart policy can start it again before that start is done.
    fn begin(events: &'a Mutex<Events>, announced: &'a Condvar, id: &str) -> Starting<'a> {
        let mut e = lock_events(events);
        while e.unannounced.contains_key(id) {
            e = announced.wait(e).unwrap_or_else(|p| p.into_inner());
        }
        e.unannounced.insert(id.to_owned(), Vec::new());
        Starting { events, announced, id: Some(id.to_owned()) }
    }

    /// Sends `events`, its network connections and `start`, then what an
    /// exit sent meanwhile.
    fn announce(mut self, events: Vec<PendingEvent>) {
        self.finish(events);
    }

    fn finish(&mut self, first: Vec<PendingEvent>) {
        let Some(id) = self.id.take() else { return };
        let mut e = lock_events(self.events);
        let held = e.unannounced.remove(&id).unwrap_or_default();
        for ev in first.into_iter().chain(held) {
            e.send(ev);
        }
        drop(e);
        self.announced.notify_all();
    }
}

impl Drop for Starting<'_> {
    fn drop(&mut self) {
        self.finish(Vec::new());
    }
}

/// A `docker restart` under way ([`Container::restarts`]).
struct Restart<'a> {
    engine: &'a Engine,
    id: String,
}

impl Drop for Restart<'_> {
    fn drop(&mut self) {
        self.engine.remove_if_over(&self.id, |c| c.restarts -= 1);
        self.engine.changed.notify_all();
    }
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Engine")
    }
}

#[derive(Debug)]
pub enum Error {
    NotFound(String),
    Conflict(String),
    BadRequest(String),
    Unauthorized(String),
    /// Docker's 403: an operation the object's state forbids.
    Forbidden(String),
    /// Docker's 503: a feature that needs something this engine is not.
    Unavailable(String),
    /// Docker's plain 500: a refusal moby words itself and sends as an internal
    /// server error, not the failure of a system call ([`Error::Io`]).
    Internal(String),
    Io(io::Error),
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

impl Error {
    /// The same error with `context: ` before its message and its status
    /// kept, as Go's `errors.Wrapf` keeps a moby error's kind.
    pub fn wrapped(self, context: &str) -> Error {
        let wrap = |m: String| format!("{context}: {m}");
        match self {
            Error::NotFound(m) => Error::NotFound(wrap(m)),
            Error::Conflict(m) => Error::Conflict(wrap(m)),
            Error::BadRequest(m) => Error::BadRequest(wrap(m)),
            Error::Unauthorized(m) => Error::Unauthorized(wrap(m)),
            Error::Forbidden(m) => Error::Forbidden(wrap(m)),
            Error::Unavailable(m) => Error::Unavailable(wrap(m)),
            Error::Internal(m) => Error::Internal(wrap(m)),
            Error::Io(e) => Error::Io(io::Error::new(e.kind(), wrap(e.to_string()))),
        }
    }
}

/// moby's error for a name another container holds.
fn name_conflict(name: &str, holder: &str) -> Error {
    Error::Conflict(format!("Conflict. The container name \"/{name}\" is already in use by container \"{holder}\". You have to remove (or rename) that container to be able to reuse that name."))
}

fn no_such_container(id: &str) -> Error {
    Error::NotFound(format!("No such container: {id}"))
}

/// moby's `errNotRunning`, naming the container by its full ID.
fn not_running(id: &str) -> Error {
    Error::Conflict(format!("container {id} is not running"))
}

fn ns(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0)
}

/// The timestamp of a chunk of output in the log: the guest's, which reads the clock to the
/// nanosecond where the Mac's resolves 1 us (CTRS-61, CTRS-175), else, from an
/// agent that does not stamp, the time the host received it.
fn output_time(guest_ns: u64) -> u64 {
    if guest_ns != 0 { guest_ns } else { ns(SystemTime::now()) }
}

fn from_ns(n: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_nanos(n)
}

/// The volumes a container being made will use. One found, or made, for it
/// could be removed or pruned before its record was there to say that it is
/// in use.
pub struct VolumeClaims<'a> {
    engine: &'a Engine,
    names: Vec<String>,
    /// The anonymous ones among them made for this container.
    made: Vec<String>,
}

impl VolumeClaims<'_> {
    /// To be called before the volume is looked up or made.
    pub fn claim(&mut self, name: &str) {
        self.engine.lock_volumes().claim(name);
        self.names.push(name.to_owned());
    }

    /// Notes a claimed anonymous volume as made for this container: if no
    /// container is made, it goes too, as Docker's does.
    pub fn made(&mut self, name: &str) {
        self.made.push(name.to_owned());
    }
}

impl Drop for VolumeClaims<'_> {
    fn drop(&mut self) {
        {
            let mut volumes = self.engine.lock_volumes();
            for name in &self.names {
                volumes.release(name);
            }
        }
        // Not one that a container uses.
        self.engine.volumes_delete(&self.made);
    }
}

impl Engine {
    /// Boots the guest, loads saved containers and restarts the ones whose
    /// restart policy says so.
    pub fn boot(store: Store) -> io::Result<Arc<Engine>> {
        let configured_mirrors = crate::config::registry_mirrors()?;
        let registry_mirrors = ctrs_image::registry::RegistryMirrors::parse(&configured_mirrors)?;
        let insecure_registries = ctrs_image::insecure::InsecureRegistries::parse(&crate::config::insecure_registries()?)?;
        ctrs_image::insecure::set_insecure_registries(insecure_registries.clone());
        let records = super::Records::new(store.root().join("containers.json"));
        let volume_records = super::Records::new(store.root().join("volumes.json"));
        let network_records = super::Records::new(store.root().join("networks.json"));
        let ceiling = memory_ceiling();
        let networks = Mutex::new(Networks::load(store.root())?);
        let volumes = Mutex::new(super::volumes::Volumes::load(store.root())?);
        let engine = Arc::new(Engine {
            volumes,
            left_behind: Mutex::default(),
            registry_mirrors,
            insecure_registries,
            link: Mutex::new(None),
            #[cfg(target_os = "macos")]
            fs_events: OnceLock::new(),
            last_activity: std::sync::atomic::AtomicU64::new(now_secs()),
            expected_vm_stop: std::sync::atomic::AtomicBool::new(false),
            stopped: std::sync::atomic::AtomicBool::new(stopped_marker().is_some_and(|f| f.exists())),
            networks,
            store,
            state: Mutex::default(),
            changed: Condvar::new(),
            naming: Mutex::default(),
            unpacking: Mutex::default(),
            unpacked_one: Condvar::new(),
            collecting: Mutex::default(),
            layers_changed: std::sync::atomic::AtomicU64::new(0),
            unpacked: Unpacked::default(),
            layer_vfs: std::sync::atomic::AtomicBool::new(cfg!(target_os = "macos")),
            records,
            volume_records,
            network_records,
            me: OnceLock::new(),
            held_restarts: Mutex::new(Vec::new()),
            ceiling: std::sync::atomic::AtomicU64::new(ceiling),
            cpus: std::sync::atomic::AtomicUsize::new(vm_cpus()),
            memory_target: Mutex::new(ceiling),
            memory_used: std::sync::atomic::AtomicU64::new(0),
            memory_stall: std::sync::atomic::AtomicU64::new(0),
            oom_kills: std::sync::atomic::AtomicU64::new(0),
            cpu_permyriad: std::sync::atomic::AtomicU32::new(0),
            events: Mutex::new(Events::default()),
            announced: Condvar::new(),
        });
        let _ = engine.me.set(Arc::downgrade(&engine));
        let me = Arc::downgrade(&engine);
        engine.store.on_freed(move || {
            if let Some(engine) = me.upgrade() {
                engine.collect_layers_soon();
            }
        });
        #[cfg(target_os = "macos")]
        let _ = engine.fs_events.set(super::fsevents::Watcher::start(Arc::downgrade(&engine)));
        engine.load()?;
        engine.start_balloon();
        engine.start_cpu_meter();
        engine.start_sleeper();
        engine.start_clock();
        engine.start_data_disk_watch();
        Ok(engine)
    }

    /// The running VM, booting it first if it is asleep (about 0.1 s).
    pub fn vm(&self) -> io::Result<Arc<VmLink>> {
        let mut link = self.link.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(vm) = link.as_ref() {
            return Ok(vm.clone());
        }
        if self.is_stopped() {
            return Err(io::Error::other(STOPPED));
        }
        let (ceiling, cpus) = (memory_ceiling(), vm_cpus());
        let kernel = if cfg!(target_os = "macos") {
            crate::guest::KernelOptions::from_env().inspect_err(|e| crate::diag::error!("VM did not boot", error = e))?
        } else {
            crate::guest::KernelOptions::default()
        };
        self.ceiling.store(ceiling, std::sync::atomic::Ordering::Relaxed);
        self.cpus.store(cpus, std::sync::atomic::Ordering::Relaxed);
        if kernel != crate::guest::KernelOptions::default() {
            crate::diag::info!("guest kernel options", page_kib = kernel.page_size.kib(), hugepages_2m = kernel.hugepages_2m, hugepages_1g = kernel.hugepages_1g, numa_nodes = kernel.numa_nodes);
        }
        let t0 = std::time::Instant::now();
        let console_file = self.store.root().join("vm-console.log");
        let guest = crate::guest::boot_or_retry(&crate::guest::BootOptions {
            data_disk: true,
            memory_mib: Some(ceiling >> 20),
            cpus: Some(cpus),
            console_file: Some(console_file),
            #[cfg(target_os = "linux")]
            records: self.store.root().to_owned(),
            #[cfg(target_os = "linux")]
            found: self.has_recorded(std::path::Path::new("/var/lib/ctrs/containers")),
            kernel,
            ..Default::default()
        })
        .inspect_err(|e| crate::diag::error!("VM did not boot", error = e))?;
        let agent_protocol = guest.hello.protocol;
        let (vm, conn) = guest.into_parts();
        let me = self.me.get().cloned().unwrap_or_default();
        let vm = Arc::new(VmLink::new(vm, conn, agent_protocol, move |ev| {
            if let Some(engine) = me.upgrade() {
                engine.on_event(ev);
            }
        })?);
        // host.docker.internal: the guest dials back for each connection.
        vm.listen(super::ports::HOST_BOUND_PORT, Box::new(super::ports::serve_host_bound))?;
        vm.listen(super::ports::HOST_BOUND_FRAMED_PORT, Box::new(super::ports::serve_host_bound_framed))?;
        // The same connections over the VM's NAT network, which carries
        // guest-to-Mac bytes about three times faster than vsock.
        // `CTRS_TEST_NO_NAT_LEGS` leaves it unannounced, so published ports
        // and host.docker.internal use the vsock paths (CTRS-206).
        if cfg!(target_os = "macos") && !super::ports::nat_legs_disabled() {
            super::ports::start_nat_host_bound(Arc::downgrade(&vm));
        }
        // SSH agent forwarding, for containers that mount /run/host-services/ssh-auth.sock.
        vm.listen(super::ports::SSH_AGENT_PORT, Box::new(super::ports::serve_ssh_agent))?;
        // The engine's API, for containers that mount /var/run/docker.sock
        // (a Linux host's containers mount the daemon's socket itself).
        if cfg!(target_os = "macos") {
            vm.listen(super::ports::ENGINE_API_PORT, Box::new(super::ports::serve_engine_api))?;
            vm.listen(super::ports::ENGINE_API_FRAMED_PORT, Box::new(super::ports::serve_engine_api_framed))?;
        }
        // Per-exec output connections: the guest dials back as each exec
        // starts so bulk streams bypass the multiplexed control link.
        let me = self.me.get().cloned().unwrap_or_default();
        vm.listen(ctrs_proto::EXEC_PORT, Box::new(move |s| super::ports::serve_exec(s, me.clone())))?;
        // Container lookups the VM's gateway resolver fails, asked of the
        // Mac's own (VM only: a Linux host's agent asks the host's itself).
        if cfg!(target_os = "macos") {
            vm.listen(ctrs_proto::DNS_RELAY_PORT, Box::new(super::dns::serve_relay))?;
        }
        if cfg!(target_os = "macos") {
            vm.listen(ctrs_proto::RELAY_DIAL_PORT, Box::new(super::ports::serve_relay_dial))?;
        }
        // Everything else on the guest's disk belongs to containers that are
        // gone, or to those of a record file that can't be read, whose data
        // must outlive the mistake.
        if self.records_whole() {
            let keep: Vec<String> = self.lock().containers.keys().cloned().collect();
            vm.retain(&keep)?;
        } else {
            crate::diag::warn!("kept every container's data: some container records can't be read", records = self.records.path.display());
        }
        // And every unpacked layer nothing uses. Skipped if what is used
        // can't be told, rather than deleting everything.
        match self.with_used_layers(|used| vm.retain_layers(used)) {
            Ok(Ok(())) => {}
            Ok(Err(e)) if e.kind() == io::ErrorKind::InvalidInput => crate::diag::warn!("kept every unpacked layer", error = e),
            Ok(Err(e)) => return Err(e),
            Err(e) => crate::diag::warn!("kept every unpacked layer: what uses them can't be told", error = e),
        }
        self.layers_changed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *self.memory_target.lock().unwrap_or_else(|e| e.into_inner()) = ceiling;
        self.expected_vm_stop.store(false, std::sync::atomic::Ordering::SeqCst);
        *link = Some(vm.clone());
        crate::diag::info!("VM booted", ms = t0.elapsed().as_millis(), cpus = cpus, memory_mib = ceiling >> 20);
        Ok(vm)
    }

    /// Whether a container in `dir` is in these records, which makes the data
    /// this engine's. None without a sign either way: `dir` has none, or the
    /// records have none that ran and so left a directory. One that is only
    /// in `dir` is no sign, as `--rm` containers are never recorded.
    #[cfg(target_os = "linux")]
    fn has_recorded(&self, dir: &std::path::Path) -> Option<bool> {
        let on_disk: Vec<_> = std::fs::read_dir(dir).ok()?.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
        let st = self.lock();
        if on_disk.iter().any(|id| st.containers.contains_key(id)) {
            return Some(true);
        }
        (!on_disk.is_empty() && st.containers.values().any(|c| c.started.is_some())).then_some(false)
    }

    /// Gives `f` the blob digest of every layer an image, a container, or a
    /// pull, load, build or create under way uses (and those of the other
    /// blobs they hold). An error, without running `f`, if the images or some
    /// container records can't be read.
    ///
    /// Until `f` returns nobody can come to use another layer: a user holds
    /// it with a lease before it asks the guest for it, and a new container
    /// is recorded before its create's lease ends.
    fn with_used_layers<R>(&self, f: impl FnOnce(&[String]) -> R) -> io::Result<R> {
        if !self.records_whole() {
            return Err(io::Error::other("some container records can't be read"));
        }
        self.store.with_kept(|mut used| {
            for c in self.lock().containers.values() {
                used.extend(layers_of(c).map(str::to_owned));
            }
            f(&used.into_iter().collect::<Vec<_>>())
        })
    }

    /// Has the guest free the unpacked layers nothing uses any more, on a
    /// thread of its own: the store calls it when blobs were freed, and
    /// whatever else may leave a layer unused. Requests that come while a
    /// collection runs share the next one. Does nothing while the VM sleeps;
    /// its next boot collects.
    pub fn collect_layers_soon(&self) {
        let collecting = || self.collecting.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut state = collecting();
            if *state != Collecting::Idle {
                *state = Collecting::Again;
                return;
            }
            *state = Collecting::Running;
        }
        let me = self.me.get().cloned().unwrap_or_default();
        let spawned = std::thread::Builder::new().name("ctrs-layers".into()).spawn(move || {
            while let Some(engine) = me.upgrade() {
                if let Err(e) = engine.collect_layers() {
                    crate::diag::warn!("unused layers not freed", error = e);
                }
                let mut state = engine.collecting.lock().unwrap_or_else(|e| e.into_inner());
                if *state == Collecting::Running {
                    *state = Collecting::Idle;
                    return;
                }
                *state = Collecting::Running;
            }
        });
        if let Err(e) = spawned {
            *collecting() = Collecting::Idle;
            crate::diag::warn!("unused layers not freed", error = e);
        }
    }

    fn collect_layers(&self) -> io::Result<()> {
        let Some(vm) = self.awake() else { return Ok(()) };
        if !vm.collects_layers() {
            crate::diag::debug!("the agent predates live layer collection; its next start frees unused layers");
            return Ok(());
        }
        let started = std::time::Instant::now();
        let collected = self.with_used_layers(|used| vm.collect_layers(used));
        // Not held while the guest deletes: a VM going to sleep is dropped
        // by whoever holds it last.
        drop(vm);
        // On an error too, which may have come after some layers went.
        let changed = || self.layers_changed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        changed();
        collected??.wait_closed();
        changed();
        crate::diag::info!("unused layers collected", ms = started.elapsed().as_millis());
        Ok(())
    }

    /// Collects if a container that is gone was the last to use one of its
    /// `layers`: one whose blob no image keeps.
    fn layers_let_go(&self, layers: &[String]) {
        if layers.iter().any(|d| !self.store.blob_path(d).is_ok_and(|p| p.is_file())) {
            self.collect_layers_soon();
        }
    }

    /// The VM if it is awake; never boots it.
    fn awake(&self) -> Option<Arc<VmLink>> {
        self.link.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Whether the guest has every event. A sleeping VM has nothing
    /// cached to keep coherent, so it counts as delivered.
    #[cfg(target_os = "macos")]
    pub(super) fn send_fs_events(&self, events: &[ctrs_proto::FsEvent<'_>]) -> bool {
        self.awake().is_none_or(|vm| vm.send_fs_events(events))
    }

    pub fn touch(&self) {
        self.last_activity.store(now_secs(), std::sync::atomic::Ordering::Relaxed);
    }

    /// Powers the VM off after `CTRS_IDLE_SECS` (default 60; 0 = never)
    /// with no running containers or execs and no API requests. A VM that
    /// boots in a tenth of a second can afford to sleep, and sleeping is the
    /// one thing that gives all its memory back to macOS: Apple's balloon
    /// device takes pages from the guest but does not release them.
    /// Runs a command in a running container and collects its output.
    pub fn exec_capture(&self, key: &str, argv: &[&str]) -> Result<(i32, String), Error> {
        let config = ExecConfig {
            console_size: None,
            argv: argv.iter().map(|a| (*a).to_owned()).collect(),
            env: Vec::new(),
            cwd: "/".into(),
            user: String::new(),
            tty: false,
            stdin: false,
            privileged: false,
            internal: true,
            detach_keys: Vec::new(),
        };
        let id = self.exec_create(key, config)?;
        let (_, mut rx) = self.exec_start(&id, Reader::Engine)?;
        let mut out = Vec::new();
        for (_, data) in rx.by_ref() {
            out.extend_from_slice(&data);
        }
        let code = self.with_exec(&id, |e| e.exit_code.unwrap_or(-1)).unwrap_or(-1);
        self.lock().execs.remove(&id);
        if rx.cut() {
            return Err(Error::Internal(format!("the output of {} was cut short", argv.join(" "))));
        }
        Ok((code, String::from_utf8_lossy(&out).into_owned()))
    }

    fn start_sleeper(self: &Arc<Self>) {
        let idle: u64 = std::env::var("CTRS_IDLE_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(60);
        if idle == 0 {
            return;
        }
        let builder_idle: u64 = std::env::var("CTRS_BUILDER_IDLE_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(300);
        let me = Arc::downgrade(self);
        let _ = std::thread::Builder::new().name("ctrs-sleeper".into()).spawn(move || loop {
            std::thread::sleep(Duration::from_secs(5));
            let Some(engine) = me.upgrade() else { return };
            let quiet_for = now_secs().saturating_sub(engine.last_activity.load(std::sync::atomic::Ordering::Relaxed));
            // BuildKit containers (buildx's docker-container driver) run until
            // paused, which keeps the VM's state without using CPU. Between
            // builds they are paused; the next build resumes them.
            let idle_builders: Vec<String> = {
                let st = engine.lock();
                let building = st.execs.values().any(|e| e.running);
                let running: Vec<&Container> = st.containers.values().filter(|c| c.status == Status::Running).collect();
                if !building && quiet_for >= builder_idle && !running.is_empty() && running.iter().all(|c| is_builder(c)) {
                    running.iter().filter(|c| !c.paused).map(|c| c.id.clone()).collect()
                } else {
                    Vec::new()
                }
            };
            for id in &idle_builders {
                if engine.pause_idle_builder(id).is_ok() {
                    crate::diag::info!("paused an idle BuildKit container; the next build resumes it", id = &id[..12]);
                }
            }
            // A paused BuildKit container is no reason to stay awake.
            let (busy, parked) = {
                let st = engine.lock();
                let parked: Vec<String> = st.containers.values().filter(|c| c.status == Status::Running && c.paused && is_builder(c)).map(|c| c.id.clone()).collect();
                let busy = st.containers.values().any(|c| c.status == Status::Running && !(c.paused && is_builder(c))) || st.execs.values().any(|e| e.running);
                (busy, parked)
            };
            let quiet = quiet_for >= idle;
            if busy || !quiet {
                continue;
            }
            // Paused, they would keep the VM up for good: stopped before it
            // sleeps, as they were before pausing; the next build starts them.
            for id in &parked {
                if let Err(e) = engine.stop(id, Duration::from_secs(10), None) {
                    crate::diag::warn!("paused BuildKit container did not stop", id = &id[..12], error = format!("{e:?}"));
                }
            }
            if engine.sleep_if_idle() {
                crate::diag::info!("VM asleep: idle; the next request wakes it", idle_s = idle);
            }
        });
    }

    /// Powers the VM off if nothing runs in it. True if it went to sleep.
    fn sleep_if_idle(&self) -> bool {
        let mut link = self.link.lock().unwrap_or_else(|e| e.into_inner());
        // Check under the lock: a request may have woken it.
        let idle = !self.lock().containers.values().any(|c| c.status == Status::Running);
        // Not `link.take().filter(..)`: that takes the VM first and drops it
        // when busy, which powers it off under whatever just started.
        if !idle {
            return false;
        }
        let Some(vm) = link.take() else { return false };
        self.expected_vm_stop.store(true, std::sync::atomic::Ordering::SeqCst);
        self.memory_used.store(0, std::sync::atomic::Ordering::Relaxed);
        self.memory_stall.store(0, std::sync::atomic::Ordering::Relaxed);
        vm.shutdown();
        // Let the guest flush its disk and power off before the VM is dropped.
        if !vm.wait_stopped(Duration::from_secs(10)) {
            crate::diag::warn!("the VM did not power off in 10 s; stopped it");
        }
        // Dropping the last reference stops the VM and frees the data disk
        // before anyone may boot a new one (they wait on `link`).
        drop(vm);
        true
    }

    /// The window's Stop: ctrs off until Start. Marked stopped first, so
    /// nothing that comes in meanwhile boots it again; then every container
    /// stops and the VM powers off.
    pub fn stop_all(&self) -> Result<(), Error> {
        self.stopped.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(f) = stopped_marker() {
            let _ = std::fs::write(f, b"");
        }
        crate::diag::info!("ctrs stopped: the VM stays off until Start");
        self.sleep_now()
    }

    /// Start: no longer stopped (the VM boots on the next request, or now
    /// for `/ctrs/wake`).
    pub fn unstop(&self) {
        if self.stopped.swap(false, std::sync::atomic::Ordering::SeqCst) {
            crate::diag::info!("ctrs started");
        }
        if let Some(f) = stopped_marker() {
            let _ = std::fs::remove_file(f);
        }
        // What the daemon would have restarted when it came up, had ctrs
        // not been stopped then. Off this thread: the caller boots the VM.
        if let Some(me) = self.me.get().and_then(Weak::upgrade) {
            std::thread::spawn(move || me.start_held());
        }
    }

    /// Starts the containers held since the daemon came up. Whoever calls
    /// first takes them: Start, or `retry_held` once the VM boots.
    fn start_held(&self) {
        let held = std::mem::take(&mut *self.held_restarts.lock().unwrap_or_else(|e| e.into_inner()));
        for id in held {
            if let Err(e) = self.start_inner(&id, Starter::Engine) {
                crate::diag::warn!("container did not restart", id = &id[..12], error = format!("{e:?}"));
            }
        }
    }

    /// The VM did not boot when the daemon came up, and containers wait for
    /// it. Tries again after 10 s, then twice as long each time, up to every
    /// 5 minutes: what launchd and systemd did by starting a daemon that
    /// exited, without the exits. Ends when the containers have started, when
    /// Start took them, or when ctrs is stopped (then Start starts them).
    fn retry_held(&self) {
        let Some(me) = self.me.get().and_then(Weak::upgrade) else { return };
        std::thread::spawn(move || {
            let mut delay = Duration::from_secs(10);
            loop {
                std::thread::sleep(delay);
                let none = me.held_restarts.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
                if none || me.is_stopped() || SHUTTING_DOWN.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                if me.vm().is_ok() {
                    return me.start_held();
                }
                delay = (delay * 2).min(Duration::from_secs(300));
            }
        });
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Stop every container, then let the VM sleep (it wakes on the next
    /// request). The window's Stop is stop_all; restarting the engine is this.
    pub fn sleep_now(&self) -> Result<(), Error> {
        let running = self.each(|c| (c.status == Status::Running).then(|| c.id.clone()));
        for id in running {
            self.stop(&id, self.stop_timeout(&id), None)?;
        }
        // Passed-through USB devices go back to the Mac, as containers stop.
        if self.sleep_if_idle() {
            crate::diag::info!("VM stopped on request");
        }
        Ok(())
    }

    fn ceiling(&self) -> u64 {
        self.ceiling.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// CPUs the VM has (or will boot with).
    pub fn cpus(&self) -> usize {
        self.cpus.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether the VM is running right now.
    pub fn is_awake(&self) -> bool {
        self.awake().is_some()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether every container has its record: not while a record file that
    /// could not be read is kept, when a container's logs, writable layer or
    /// image layers may look like nobody's.
    fn records_whole(&self) -> bool {
        !super::records_unread(&self.records.path)
    }

    /// An error while some container records can't be read: what those
    /// containers use looks unused, and a prune would delete it.
    pub fn can_prune(&self, what: &str) -> Result<(), Error> {
        if self.records_whole() {
            return Ok(());
        }
        Err(Error::Conflict(format!("cannot tell which {what} are in use: some container records could not be read and are kept as {}.unreadable; recover or remove that file, then prune", self.records.path.display())))
    }

    /// Restores saved containers. Ones that were running when the daemon
    /// stopped are recorded as exited, as Docker does without live restore.
    fn load(&self) -> io::Result<()> {
        let mut saved: Vec<Saved> = super::read_records(&self.records.path)?;
        let now = SystemTime::now();
        if saved.iter().any(|s| s.spec.declared.image_target.is_none()) {
            match self.store.images() {
                Ok(images) => {
                    for s in saved.iter_mut().filter(|s| s.spec.declared.image_target.is_none()) {
                        let mut targets = images.iter().filter(|i| i.config_digest == s.spec.image_id).map(Image::identity);
                        if let Some(first) = targets.next() && targets.all(|id| id == first) {
                            s.spec.declared.image_target = Some(first.to_owned());
                        }
                    }
                }
                Err(e) => crate::diag::error!("cannot recover image targets for older containers", error = e),
            }
        }
        let mut restart = Vec::new();
        {
            let mut st = self.lock();
            for s in saved {
                let was_running = s.status == Status::Running;
                let c = Container {
                    id: s.id.clone(),
                    name: s.name,
                    layers: s.layers,
                    created: from_ns(s.created_ns),
                    status: if was_running { Status::Exited } else { s.status },
                    started: s.started_ns.map(from_ns),
                    finished: if was_running { Some(now) } else { s.finished_ns.map(from_ns) },
                    exit_code: if was_running { 255 } else { s.exit_code },
                    error: s.error,
                    oom_killed: !was_running && s.oom_killed,
                    vm_stopped: was_running || s.vm_stopped,
                    stopped_by_user: s.stopped_by_user,
                    restarts: 0,
                    exits_untold: 0,
                    guest_keeps: true,
                    restart_count: s.restart_count,
                    fail_streak: s.fail_streak,
                    exits: 0,
                    size: None,
                ip: None,
                pid: 0,
                forwards: None,
                live: false,
                early_input: Vec::new(),
                early_close: false,
                paused: false,
                extra_ips: Vec::new(),
                endpoints: BTreeMap::new(),
                ifaces: Vec::new(),
                ip6: None,
                extra_ip6s: Vec::new(),
                endpoint_networks: s.endpoint_networks,
                    log: super::logfile::Log::shared(super::logfile::dir(self.store.root(), &s.id), &s.spec.log_config),
                    attached: Attached::default(),
                    turn: Arc::default(),
                    spec: s.spec,
                };
                if let Some(mut health) = s.health {
                    // Its monitor stopped with the daemon; Docker reports that as unhealthy.
                    if was_running {
                        health.status = super::health::UNHEALTHY.into();
                    }
                    st.health.insert(c.id.clone(), HealthRun { health, epoch: 0, monitoring: false });
                }
                if restarts_with_engine(&c) {
                    restart.push(c.id.clone());
                }
                st.containers.insert(s.id, c);
            }
            // Logs of containers that are gone (`--rm` ones are never saved).
            if self.records_whole() && let Ok(dirs) = std::fs::read_dir(self.store.root().join("containers")) {
                for d in dirs.flatten() {
                    if !d.file_name().to_str().is_some_and(|n| st.containers.contains_key(n)) {
                        let _ = std::fs::remove_dir_all(d.path());
                    }
                }
            }
            // Containers that join another's network or link to others start
            // after those, as Docker orders them.
            restart.sort_by_key(|id| st.containers.get(id).is_some_and(|c| c.spec.joins().next().is_some() || c.spec.network_links().next().is_some()));
            drop(st);
            // Boot now only when containers restart; otherwise the engine
            // starts asleep (Ready · Sleeping) and the first request boots
            // the VM in about 0.1 s. Every boot tells the guest which
            // stopped containers to keep (vm()).
            if self.is_stopped() {
                // Stopped (the window's Stop, kept across restarts): the
                // daemon still comes up, so Start has something to talk to
                // and launchd has nothing to start again and again.
                *self.held_restarts.lock().unwrap_or_else(|e| e.into_inner()) = std::mem::take(&mut restart);
            } else if !restart.is_empty() && self.vm().is_err() {
                // vm() has said why. The daemon stays up, since exiting only
                // had launchd start one that failed the same way every 10 s;
                // the containers wait and the VM is tried again (retry_held).
                crate::diag::warn!("the VM did not boot: the containers that restart wait while it is tried again", containers = restart.len());
                *self.held_restarts.lock().unwrap_or_else(|e| e.into_inner()) = std::mem::take(&mut restart);
                self.retry_held();
            }
        }
        for id in restart {
            if let Err(e) = self.start_inner(&id, Starter::Engine) {
                crate::diag::warn!("container did not restart", id = &id[..12], error = format!("{e:?}"));
            }
        }
        Ok(())
    }

    /// [`Engine::try_save`], for a change that stands whether or not it is
    /// recorded: it uses the last of the disk if it has to. A removed
    /// container that is still on record comes back empty at the next start.
    fn save(&self) {
        if let Err(e) = self.write_records(true) {
            crate::diag::error!("saving containers failed", error = e);
        }
    }

    /// Writes `containers.json`. `--rm` containers are left out. Not to be
    /// called with the state locked, and only once the change is made.
    fn try_save(&self) -> io::Result<()> {
        self.write_records(false)
    }

    fn write_records(&self, must: bool) -> io::Result<()> {
        self.records.write(must, || {
            let st = self.lock();
            let containers: Vec<Saved> = st
                .containers
                .values()
                .filter(|c| !c.spec.auto_remove)
                .map(|c| Saved {
                    id: c.id.clone(),
                    name: c.name.clone(),
                    spec: c.spec.clone(),
                    layers: c.layers.clone(),
                    created_ns: ns(c.created),
                    status: c.status.on_disk(),
                    started_ns: c.started.map(ns),
                    finished_ns: c.finished.map(ns),
                    exit_code: c.exit_code,
                    error: c.error.clone(),
                    oom_killed: c.oom_killed,
                    vm_stopped: c.vm_stopped,
                    stopped_by_user: c.stopped_by_user,
                    restart_count: c.restart_count,
                    fail_streak: c.fail_streak,
                    health: st.health.get(&c.id).map(|h| h.health.clone()),
                    endpoint_networks: c.endpoint_networks.clone(),
                })
                .collect();
            Ok(serde_json::to_vec(&containers)?)
        })
    }

    pub(crate) fn on_event(&self, ev: Event<'_>) {
        match ev {
            Event::Output { id, stream, data, time_ns, carrier } => {
                let of = self.lock().containers.get(id).map(|c| (c.turn.clone(), c.log.clone()));
                let ((full, mut cut), unsent) = if let Some((turn, log)) = of {
                    let _turn = turn.lock().unwrap_or_else(|e| e.into_inner());
                    let unsent = super::logfile::keep(&log, stream, output_time(time_ns), data);
                    let offered = self.lock().containers.get_mut(id).map(|c| c.attached.offer(stream, data, carrier));
                    (offered.unwrap_or_default(), unsent)
                } else if let Some(e) = self.lock().execs.get_mut(id) {
                    (e.attached.offer(stream, data, carrier), None)
                } else {
                    return;
                };
                // Only this process's own connection waits here: its later
                // output, and its exit after it, wait for the slowest reader.
                for f in full {
                    cut |= f.wait();
                }
                if cut {
                    crate::diag::warn!("a reader of a process's output fell behind; its stream ended early", id = &id[..id.len().min(12)]);
                }
                if let Some(unsent) = unsent {
                    unsent.send(carrier);
                }
            }
            Event::Reaped { id } => {
                let at = std::time::Instant::now();
                let mut st = self.lock();
                if let Some(c) = st.containers.get_mut(id) {
                    c.attached.reaped(at);
                } else if let Some(e) = st.execs.get_mut(id) {
                    e.attached.reaped(at);
                }
            }
            Event::Exited { id, code, oom, carrier } => {
                let mut st = self.lock();
                if let Some(e) = st.execs.get_mut(id) {
                    e.running = false;
                    e.exit_code = Some(code);
                    e.pid = 0;
                    e.ended = Some(std::time::Instant::now());
                    e.attached.clear();
                    let (container, exec_id, internal) = (e.container_id.clone(), e.id.clone(), e.config.internal);
                    drop(st);
                    self.changed.notify_all();
                    if !internal {
                        self.emit_container("exec_die", &container, &[("execID", exec_id), ("exitCode", code.to_string())]);
                    }
                    return;
                }
                #[cfg(target_os = "macos")]
                if let Some(watcher) = self.fs_events.get() { watcher.remove(id); }
                // Its ports are free before anyone can see that it ended, and
                // start it or another with the same ones. Closing listeners
                // joins their threads: never under the lock.
                let closed_ports = st.containers.get_mut(id).and_then(|c| c.forwards.take());
                drop(st);
                drop(closed_ports);
                let mut st = self.lock();
                let mut restart_in = None;
                let mut persist = false;
                let mut in_restart = false;
                let mut closed_ports = None;
                let actor = st.containers.get(id).map(|c| {
                    let ran = c.started.and_then(|t| t.elapsed().ok()).map_or(0, |d| d.as_secs());
                    (c.spec.image.clone(), container_attrs(c), self.joined_networks(&c.spec), ran, volume_mounts(&c.spec.mount_info))
                });
                // Docker stops a container's healthcheck when it exits.
                if let Some(h) = st.health.get_mut(id) {
                    close_monitor(h);
                }
                let remove = match st.containers.get_mut(id) {
                    Some(c) => {
                        c.status = Status::Exited;
                        c.exit_code = code;
                        c.pid = 0;
                        c.oom_killed = oom;
                        // Stopped by the daemon's shutdown, not by the container.
                        c.vm_stopped = SHUTTING_DOWN.load(std::sync::atomic::Ordering::SeqCst);
                        if oom {
                            crate::diag::warn!("container killed for memory", name = c.name.clone(), exit_code = code);
                        }
                        c.end_run();
                        c.endpoints.clear();
                        if let Some(ip) = c.ip.take() {
                            self.release_ip(&c.spec.network_mode, ip);
                        }
                        for (net, ip) in std::mem::take(&mut c.extra_ips) {
                            self.release_ip(&net, ip);
                        }
                        c.ifaces.clear();
                        self.release_ip6s(c);
                        c.paused = false;
                        closed_ports = c.forwards.take();
                        c.finished = Some(SystemTime::now());
                        // Dropping the senders ends every attach stream.
                        c.attached.clear();
                        lock_log(&c.log).end_follow();
                        persist = !c.spec.auto_remove;
                        let p = &c.spec.restart;
                        let wants = match p.name.as_str() {
                            "always" | "unless-stopped" => !c.stopped_by_user,
                            "on-failure" => code != 0 && !c.stopped_by_user && (p.max_retries == 0 || c.restart_count < p.max_retries),
                            _ => false,
                        };
                        if wants && !c.spec.auto_remove && !SHUTTING_DOWN.load(std::sync::atomic::Ordering::SeqCst) {
                            let ran = c.started.and_then(|t| t.elapsed().ok()).unwrap_or_default();
                            let backoff;
                            (backoff, c.fail_streak) = restart_backoff(c.fail_streak, ran);
                            c.restart_count += 1;
                            c.status = Status::Restarting;
                            restart_in = Some((backoff, c.exits));
                        }
                        in_restart = c.spec.auto_remove && c.restarts > 0;
                        c.exits_untold += u32::from(in_restart);
                        c.spec.auto_remove && !in_restart
                    }
                    None => false,
                };
                let removed = if remove { st.containers.remove(id) } else { None };
                if remove {
                    note_removed(&mut st, id, code);
                }
                // Before anyone can see that it ended: who waits for that sends
                // the next event, a `stop`, a `destroy` or another `start`.
                if let Some((image, attrs, nets, ran, mounts)) = actor {
                    let mut events: Vec<PendingEvent> = nets.iter().map(|n| PendingEvent::network("disconnect", n, Some(id))).collect();
                    events.extend(mounts.iter().map(|m| PendingEvent::volume_use("unmount", m, id)));
                    // moby's shutdown stops each container through
                    // containerStop, whose stop comes ahead of the exit's die.
                    if SHUTTING_DOWN.load(std::sync::atomic::Ordering::SeqCst) {
                        events.push(PendingEvent::container("stop", id, &image, attrs.clone(), &[]));
                    }
                    if oom {
                        events.push(PendingEvent::container("oom", id, &image, attrs.clone(), &[]));
                    }
                    events.push(PendingEvent::container("die", id, &image, attrs.clone(), &[("exitCode", code.to_string()), ("execDuration", ran.to_string())]));
                    self.emit_after_start(id, events);
                }
                drop(st);
                let removed_log = removed.map(|c| {
                    let (destroyed, log) = self.gone_with_exit(c);
                    self.emit_after_start(id, destroyed);
                    log
                });
                if in_restart {
                    self.remove_if_over(id, |c| c.exits_untold -= 1);
                }
                // Closing listeners joins their threads: never under the lock.
                drop(closed_ports);
                if let Some(log) = removed_log {
                    lock_log(&log).remove();
                }
                self.changed.notify_all();
                if persist {
                    // Not on the connection that all share: every container's
                    // output and every answer would wait for the disk, once
                    // for each of the containers that exit together.
                    let apart = if carrier == Carrier::Shared { self.me.get().and_then(Weak::upgrade) } else { None };
                    if apart.is_none_or(|me| std::thread::Builder::new().name("ctrs-exit-save".into()).spawn(move || me.save()).is_err()) {
                        self.save();
                    }
                }
                if let (Some((delay, exits)), Some(me)) = (restart_in, self.me.get().and_then(Weak::upgrade)) {
                    let id = id.to_owned();
                    let _ = std::thread::Builder::new().name("ctrs-restart".into()).spawn(move || {
                        std::thread::sleep(delay);
                        // Only if nobody stopped, killed, removed or restarted
                        // it in the meantime: still this exit's restart.
                        let still_wanted = me.lock().containers.get(&id).is_some_and(|c| c.status == Status::Restarting && c.exits == exits);
                        if still_wanted
                            && let Err(e) = me.start_inner(&id, Starter::Policy) {
                                crate::diag::warn!("container did not restart", id = &id[..12], error = format!("{e:?}"));
                            }
                    });
                }
            }
            Event::Measured(lines) => self.lock_left_behind().measured(lines, &self.lock_volumes()),
            Event::VolumeRemoved { name, error, left, measuring } => match error {
                None => self.lock_left_behind().deleted(name, None, measuring),
                Some(e) => self.volume_data_kept(name, left, e, measuring),
            },
            Event::Pressure => self.grow_memory(),
            Event::Lost => {
                let mut st = self.lock();
                #[cfg(target_os = "macos")]
                if let Some(watcher) = self.fs_events.get() { watcher.clear(); }
                let mut closed = Vec::new();
                for c in st.containers.values_mut() {
                    closed.extend(c.forwards.take());
                    c.endpoints.clear();
                    if let Some(ip) = c.ip.take() {
                        self.release_ip(&c.spec.network_mode, ip);
                    }
                    for (net, ip) in std::mem::take(&mut c.extra_ips) {
                        self.release_ip(&net, ip);
                    }
                    c.ifaces.clear();
                    self.release_ip6s(c);
                    c.paused = false;
                    c.pid = 0;
                    if c.status == Status::Running {
                        c.status = Status::Exited;
                        c.end_run();
                        c.exit_code = 255;
                        c.vm_stopped = true;
                        c.finished = Some(SystemTime::now());
                        c.attached.clear();
                        lock_log(&c.log).end_follow();
                    }
                }
                for e in st.execs.values_mut() {
                    e.running = false;
                    e.attached.clear();
                }
                for h in st.health.values_mut() {
                    close_monitor(h);
                }
                drop(st);
                drop(closed);
                self.changed.notify_all();
                if !self.expected_vm_stop.load(std::sync::atomic::Ordering::SeqCst) {
                    crate::diag::error!("the VM stopped unexpectedly; the next request boots a new one");
                    if let Some(tail) = vm_console_tail(self.store.root()) {
                        crate::diag::error!("the guest console tail", tail = tail);
                    }
                    // A crashed VM: forget it, so the next request boots a fresh one.
                    if let Ok(mut link) = self.link.try_lock() {
                        *link = None;
                    }
                    // After that: requests meet the dead one until then.
                    self.save();
                    // The VM dying is a daemon restart for its containers:
                    // the ones that were running come back under their
                    // restart policy once a fresh VM boots, and `--rm` ones
                    // go, as after any exit: nothing else removes them, and
                    // they can't start again but keep their names.
                    let ended = |wanted: fn(&Container) -> bool| {
                        let st = self.lock();
                        let ended = st.containers.values().filter(|c| c.status == Status::Exited && c.vm_stopped && !SHUTTING_DOWN.load(std::sync::atomic::Ordering::SeqCst));
                        ended.filter(|c| wanted(c)).map(|c| c.id.clone()).collect::<Vec<_>>()
                    };
                    let (restart, remove) = (ended(restarts_with_engine), ended(|c| c.spec.auto_remove));
                    if !(restart.is_empty() && remove.is_empty())
                        && let Some(me) = self.me.get().and_then(Weak::upgrade) {
                            std::thread::spawn(move || {
                                for id in remove {
                                    if let Err(e) = me.remove(&id, true, true) {
                                        crate::diag::warn!("container not wholly removed", id = &id[..12], error = format!("{e:?}"));
                                    }
                                }
                                if !restart.is_empty() && me.vm().is_ok() {
                                    for id in restart {
                                        if let Err(e) = me.start_inner(&id, Starter::Engine) {
                                            crate::diag::warn!("container did not restart", id = &id[..12], error = format!("{e:?}"));
                                        }
                                    }
                                }
                            });
                        }
                }
            }
        }
    }

    /// Test-only: crashes this engine's VM the way a helper death does -
    /// the agent connection dies, `Event::Lost` fires, restart policy runs.
    /// Instance-scoped: only ever this engine's own VM. Available only
    /// under CTRS_TEST_VM_CRASH=1 (see daemon::run's signal handler).
    pub fn crash_vm_for_test(&self) {
        let link = self.link.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(vm) = link.as_ref() {
            vm.crash_for_test();
        } else {
            crate::diag::warn!("test hook: no VM to crash");
        }
    }

    /// Every second: read what the guest holds and, on the Mac, give it that
    /// plus headroom through the balloon, the rest back to macOS. Pressure
    /// events grow it at once in between. On a Linux host there is no
    /// balloon and nothing to give back: the reading is all, and it takes in
    /// this process too, which runs beside the containers there.
    fn start_balloon(self: &Arc<Self>) {
        if std::env::var_os("CTRS_NO_BALLOON").is_some() {
            return;
        }
        let me = Arc::downgrade(self);
        // Reclaiming just after the last request taxes the next one:
        // ballooned pages return zeroed and every container re-faults
        // them. Hold the shrink target for a grace window of API quiet,
        // then shrink in steps; growth is never delayed.
        let quiet_secs: u64 = std::env::var("CTRS_BALLOON_QUIET_SECS")
            .ok().and_then(|v| v.parse().ok()).unwrap_or(120);
        let _ = std::thread::Builder::new().name("ctrs-balloon".into()).spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(1));
                let Some(engine) = me.upgrade() else { return };
                let Some(vm) = engine.awake() else { continue };
                let Ok(stats) = vm.stats() else { continue };
                let mut target = engine.memory_target.lock().unwrap_or_else(|e| e.into_inner());
                let ceiling = engine.ceiling();
                let used = if stats.mem_used_kib > 0 {
                    // The agent's count: anonymous, shared and kernel memory
                    // from the cgroup, which neither the page cache nor the
                    // balloon's own pages get into.
                    stats.mem_used_kib * 1024 + if cfg!(target_os = "macos") { 0 } else { self_rss() }
                } else {
                    // An agent from before that count: MemTotal minus
                    // MemAvailable, with the balloon taken back out. Apple's
                    // balloon offers deflate-on-OOM, so Linux counts its pages
                    // as used rather than shrinking MemTotal. The balloon is
                    // guessed at ceiling - target, which it only is once the
                    // guest has inflated that far: short of that, the guess
                    // exceeds the use and the result sits at zero.
                    let apparent = (stats.mem_total_kib.saturating_sub(stats.mem_available_kib)) * 1024;
                    apparent.saturating_sub(ceiling - *target)
                };
                engine.memory_used.store(used, std::sync::atomic::Ordering::Relaxed);
                engine.memory_stall.store(stats.mem_stall, std::sync::atomic::Ordering::Relaxed);
                engine.oom_kills.store(stats.oom_kills, std::sync::atomic::Ordering::Relaxed);
                if !cfg!(target_os = "macos") {
                    continue;
                }
                let want = balloon_memory_target(ceiling, stats.mem_total_kib, used);
                let quiet = now_secs().saturating_sub(
                    engine.last_activity.load(std::sync::atomic::Ordering::Relaxed));
                // Shrink in steps (so the guest's caches go gradually), grow at once.
                let next = if want > *target {
                    want
                } else if quiet >= quiet_secs {
                    want.max(target.saturating_sub(256 << 20))
                } else {
                    *target
                };
                if next.abs_diff(*target) >= 64 << 20 {
                    *target = next;
                    vm.set_memory_target(next);
                }
            }
        });
    }

    fn grow_memory(&self) {
        let mut target = self.memory_target.lock().unwrap_or_else(|e| e.into_inner());
        let next = (*target + MEMORY_GROW).min(self.ceiling());
        if next != *target {
            *target = next;
            if let Some(vm) = self.awake() {
                vm.set_memory_target(next);
            }
        }
    }

    /// (ceiling, current target) in bytes. On a Linux host there is no VM
    /// of ctrs's to bound: both are the machine's memory (in WSL, the memory
    /// .wslconfig gives it), so the window shows use against what is there.
    pub fn memory(&self) -> (u64, u64) {
        if cfg!(target_os = "macos") {
            (self.ceiling(), *self.memory_target.lock().unwrap_or_else(|e| e.into_inner()))
        } else {
            let ram = physical_memory();
            (ram, ram)
        }
    }

    /// What ctrs's Linux holds now, in bytes; 0 while asleep.
    pub fn memory_used(&self) -> u64 {
        self.memory_used.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The share of the last 10 s the guest spent stalled on memory, in
    /// percent, and the processes it has killed for memory since it booted.
    pub fn memory_trouble(&self) -> (f64, u64) {
        let stall = self.memory_stall.load(std::sync::atomic::Ordering::Relaxed) as f64 / 100.0;
        (stall, self.oom_kills.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// How busy the VM is, in percent of all its CPUs; 0 while asleep.
    pub fn cpu_percent(&self) -> f64 {
        f64::from(self.cpu_permyriad.load(std::sync::atomic::Ordering::Relaxed)) / 100.0
    }

    /// Keeps the VM's clock on the Mac's. The guest is told the time at
    /// boot, but its clock stops while the Mac sleeps, so after each sleep it
    /// fell further behind: an hour behind after a few nights, and apt
    /// refused Debian's signatures as made in the future. Sent again within
    /// a few seconds of a wake (the wall clock moved on further than the
    /// monotonic one, which stops in sleep too), and once a minute anyway;
    /// the agent only steps its clock when it is off.
    fn start_clock(self: &Arc<Self>) {
        let me = Arc::downgrade(self);
        let _ = std::thread::Builder::new().name("ctrs-clock".into()).spawn(move || {
            let (mut wall, mut mono) = (SystemTime::now(), std::time::Instant::now());
            let mut sent = std::time::Instant::now();
            loop {
                std::thread::sleep(Duration::from_secs(5));
                let Some(engine) = me.upgrade() else { return };
                let (w, m) = (SystemTime::now(), std::time::Instant::now());
                let slept = w.duration_since(wall).unwrap_or_default().saturating_sub(m.duration_since(mono)) > Duration::from_secs(2);
                (wall, mono) = (w, m);
                if !slept && sent.elapsed() < Duration::from_secs(60) {
                    continue;
                }
                if let Some(vm) = engine.awake()
                    && vm.set_time().is_ok()
                {
                    sent = m;
                }
            }
        });
    }

    /// Logs each data disk condition when it appears and when it clears,
    /// checking every ten seconds.
    fn start_data_disk_watch(self: &Arc<Self>) {
        let me = Arc::downgrade(self);
        let _ = std::thread::Builder::new().name("ctrs-data-disk".into()).spawn(move || {
            let mut logged: Vec<crate::data_disk::Condition> = Vec::new();
            let mut unreadable: Option<io::ErrorKind> = None;
            loop {
                let Some(engine) = me.upgrade() else { return };
                let health = crate::data_disk::Health::inspect(engine.store.root());
                drop(engine);
                let warnings = match health {
                    Ok(health) => {
                        unreadable = None;
                        health.warnings()
                    }
                    // Before the VM's first boot there is no disk to read.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
                    Err(e) => {
                        if unreadable != Some(e.kind()) {
                            crate::diag::warn!("data disk state unreadable", error = e);
                            unreadable = Some(e.kind());
                        }
                        Vec::new()
                    }
                };
                for w in warnings.iter().filter(|w| !logged.contains(&w.condition)) {
                    crate::diag::warn!("data disk", warning = w.to_string());
                }
                for c in logged.iter().filter(|c| !warnings.iter().any(|w| w.condition == **c)) {
                    crate::diag::info!("data disk recovered", condition = format!("{c:?}"));
                }
                logged = warnings.iter().map(|w| w.condition).collect();
                std::thread::sleep(Duration::from_secs(10));
            }
        });
    }

    /// Reads the VM's CPU time every two seconds, for `cpu_percent`.
    fn start_cpu_meter(self: &Arc<Self>) {
        let me = Arc::downgrade(self);
        let _ = std::thread::Builder::new().name("ctrs-cpu".into()).spawn(move || {
            let mut last: Option<(u64, std::time::Instant)> = None;
            loop {
                std::thread::sleep(Duration::from_secs(2));
                let Some(engine) = me.upgrade() else { return };
                let now = engine.awake().and_then(|_| super::vmcpu::cpu_ns()).map(|ns| (ns, std::time::Instant::now()));
                let permyriad = match (last, now) {
                    (Some((a, t0)), Some((b, t1))) if b >= a => {
                        let wall = t1.duration_since(t0).as_nanos() as f64 * engine.cpus().max(1) as f64;
                        ((b - a) as f64 / wall * 10000.0).round().clamp(0.0, 10000.0) as u32
                    }
                    _ => 0,
                };
                engine.cpu_permyriad.store(permyriad, std::sync::atomic::Ordering::Relaxed);
                last = now;
            }
        });
    }

    /// Finds an image by the name a client used.
    pub fn image(&self, name: &str) -> io::Result<Option<Image>> {
        Ok(image_named(self.store.images()?, name))
    }

    /// Whether `name` is the start of more than one image's ID.
    pub fn is_ambiguous(&self, name: &str) -> io::Result<bool> {
        let images = self.store.images()?;
        Ok(image_named(images.clone(), name).is_none() && !images_with_id(&images, name).is_empty())
    }

    fn lock_unpacking(&self) -> MutexGuard<'_, Unpacking> {
        self.unpacking.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits until `call` may send `digest`: until it isn't on the way for
    /// another call, whose unpacking of the same layer this would race, and
    /// there is room. With `alone`, until no other layer is.
    fn layer_may_go<'a>(&'a self, digest: &'a str, call: u64, alone: bool) -> OnTheWay<'a> {
        let wait = |st| self.unpacked_one.wait(st).unwrap_or_else(|e| e.into_inner());
        let mut st = self.lock_unpacking();
        if alone {
            while st.alone {
                st = wait(st);
            }
            st.alone = true;
            while !st.layers.is_empty() {
                st = wait(st);
            }
        } else {
            loop {
                let room = if st.layers.iter().any(|(_, c)| *c == call) { LAYERS_AT_ONCE } else { 2 * LAYERS_AT_ONCE };
                if !st.alone && st.layers.len() < room && !st.layers.iter().any(|(d, _)| d == digest) {
                    break;
                }
                st = wait(st);
            }
        }
        st.layers.push((digest.to_owned(), call));
        OnTheWay { engine: self, digest, alone }
    }

    /// Sends the guest every layer of these (digest, media type) it doesn't
    /// have unpacked, from the blob store.
    fn ensure_layers<'a>(&self, layers: impl Iterator<Item = (&'a str, &'a str)>) -> io::Result<()> {
        self.ensure_layers_with(layers, &|_, _| {})
    }

    /// [`Engine::ensure_layers`], telling `on` when each layer goes to the
    /// guest and when the guest has it, now or from before.
    fn ensure_layers_with<'a>(&self, layers: impl Iterator<Item = (&'a str, &'a str)>, on: &(dyn Fn(&str, LayerUnpack) + Sync)) -> io::Result<()> {
        let vm = self.vm()?;
        // Each once: two unpackings of one layer would only race.
        let mut seen = std::collections::HashSet::new();
        let mut missing = Vec::new();
        for (digest, media_type) in layers.filter(|(digest, _)| seen.insert(*digest)) {
            if vm.has_layer(digest)? {
                on(digest, LayerUnpack::Done);
            } else {
                missing.push((digest, media_type));
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        let call = {
            let mut st = self.lock_unpacking();
            st.calls += 1;
            st.calls
        };
        let next = std::sync::atomic::AtomicUsize::new(0);
        let failed = Mutex::new(None);
        let cut_short = Mutex::new(Vec::new());
        let send = || {
            while let Some((digest, media_type)) = missing.get(next.fetch_add(1, std::sync::atomic::Ordering::SeqCst)) {
                let _on_the_way = self.layer_may_go(digest, call, false);
                // It may have come while this waited.
                let sent = vm.has_layer(digest).and_then(|there| {
                    if there {
                        return Ok(());
                    }
                    on(digest, LayerUnpack::Started);
                    self.push_layer(&vm, digest, media_type)
                });
                match sent {
                    Ok(()) => on(digest, LayerUnpack::Done),
                    Err(e) if super::vmlink::cut_short(&e) => cut_short.lock().unwrap_or_else(|e| e.into_inner()).push((*digest, *media_type)),
                    Err(e) => {
                        next.store(missing.len(), std::sync::atomic::Ordering::SeqCst);
                        failed.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(e);
                    }
                }
            }
        };
        std::thread::scope(|s| {
            for _ in 1..missing.len().min(LAYERS_AT_ONCE) {
                // One that doesn't start leaves its share to the others.
                let _ = std::thread::Builder::new().name("ctrs-layer".into()).spawn_scoped(s, send);
            }
            send();
        });
        let mut result = failed.into_inner().unwrap_or_else(|e| e.into_inner()).map_or(Ok(()), Err);
        // Several large ones together can be too much for the guest's memory,
        // which ends one of them rather than a container. Each has it alone now.
        for (digest, media_type) in cut_short.into_inner().unwrap_or_else(|e| e.into_inner()) {
            if result.is_ok() {
                crate::diag::info!("a layer's unpacking was cut short; doing it again by itself", digest = &digest[..digest.len().min(19)]);
                let _alone = self.layer_may_go(digest, call, true);
                let sent = vm.has_layer(digest).and_then(|there| if there { Ok(()) } else { self.push_layer(&vm, digest, media_type) });
                result = sent.map_err(|e| {
                    if super::vmlink::cut_short(&e) { io::Error::other(format!("unpack {digest}: it was cut short twice; the guest stopped, or has too little free memory for it")) } else { e }
                });
                if result.is_ok() {
                    on(digest, LayerUnpack::Done);
                }
            }
        }
        self.layers_changed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        result
    }

    /// The bytes each layer the guest has unpacked takes, by blob digest,
    /// as `du` counts them: what Docker reports as an image's unpacked
    /// size. The guest measures them again only after a layer may have
    /// come or gone, and only while it is awake; otherwise this is what it
    /// said last, none before it first answers.
    pub fn unpacked_sizes(&self) -> HashMap<String, u64> {
        let now = self.layers_changed.load(std::sync::atomic::Ordering::SeqCst);
        if !self.unpacked.current(now) && let Some(vm) = self.awake() {
            let _ = self.measure_usage(&vm, UNPACKED_WAIT);
        }
        self.unpacked.sizes()
    }

    /// Unpacks every layer of `image` the guest does not have, as Docker's
    /// containerd store unpacks an import. Wakes the VM.
    pub fn unpack(&self, image: &Image) -> io::Result<()> {
        self.ensure_layers(image.layers.iter().map(|l| (l.digest.as_str(), l.media_type.as_str())))
    }

    /// Unpacks a pull's layers in the guest as their downloads finish, as
    /// containerd's unpacker applies each layer once it is fetched, until
    /// `downloads` closes at the end of the pull. Layers that finish while
    /// earlier ones unpack go to the guest together. `on` hears when each
    /// layer goes to the guest and when the guest has it; after a failure
    /// no more are sent and the first error is returned.
    pub fn unpack_downloads(&self, downloads: &std::sync::mpsc::Receiver<Downloaded>, on: &(dyn Fn(&str, LayerUnpack) + Sync)) -> io::Result<()> {
        let mut failed = None;
        while let Ok(first) = downloads.recv() {
            let mut batch: Vec<(String, String)> = Vec::new();
            let mut streamed = Vec::new();
            for d in std::iter::once(first).chain(downloads.try_iter()) {
                match d {
                    Downloaded::Wake => {}
                    Downloaded::Layer { digest, media_type, streamed: Some(stream) } => streamed.push((digest, media_type, stream)),
                    Downloaded::Layer { digest, media_type, streamed: None } => batch.push((digest, media_type)),
                }
            }
            if failed.is_some() {
                continue;
            }
            for (digest, media_type, mut stream) in streamed {
                on(&digest, LayerUnpack::Started);
                match stream.reply() {
                    Ok(()) => {
                        crate::diag::debug!("layer streamed", digest = &digest[..digest.len().min(19)]);
                        self.layers_changed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        on(&digest, LayerUnpack::Done);
                    }
                    Err(e) => {
                        crate::diag::info!("streamed layer not installed; sending it from the store", digest = &digest[..digest.len().min(19)], error = e);
                        batch.push((digest, media_type));
                    }
                }
            }
            let done = if batch.is_empty() { self.vm().map(drop) } else { self.ensure_layers_with(batch.iter().map(|(d, m)| (d.as_str(), m.as_str())), on) };
            failed = done.err();
        }
        failed.map_or(Ok(()), Err)
    }

    /// What each of `image`'s layers takes unpacked, in order, as `du`
    /// counts it: the sizes Docker's history reads from its snapshotter,
    /// which has every layer of a pulled image unpacked. A layer the guest
    /// has not unpacked yet is sent to it first. Wakes the VM.
    pub fn layer_sizes(&self, image: &Image) -> Result<Vec<u64>, Error> {
        self.ensure_layers(image.layers.iter().map(|l| (l.digest.as_str(), l.media_type.as_str())))?;
        let unpacked = self.unpacked_sizes();
        image
            .layers
            .iter()
            .map(|l| unpacked.get(&l.digest).copied().ok_or_else(|| Error::Io(io::Error::other(format!("the VM did not say how much layer {} takes unpacked", l.digest)))))
            .collect()
    }

    /// Each container's SizeRw and SizeRootFs, by id: what its writable
    /// layer takes on disk, and that with its init layer and its image's
    /// unpacked layers, as the guest's `du` counts them. A container whose
    /// writable layer is not there yet has 0. Wakes the VM; None if it does
    /// not answer in time.
    pub fn container_sizes(&self) -> Option<HashMap<String, (u64, u64)>> {
        let vm = self.vm().ok()?;
        let lines = self.measure_usage(&vm, Duration::from_secs(120))?;
        let measured = |kind: &str| -> HashMap<&str, u64> {
            lines
                .iter()
                .filter_map(|l| match l.split(' ').collect::<Vec<_>>()[..] {
                    [k, id, bytes] if k == kind => Some((id, bytes.parse().ok()?)),
                    _ => None,
                })
                .collect()
        };
        let (rw, init) = (measured("c"), measured("i"));
        let unpacked = self.unpacked.sizes();
        Some(
            self.each(|c| {
                let rw = rw.get(c.id.as_str()).copied().unwrap_or(0);
                let init = init.get(c.id.as_str()).copied().unwrap_or(0);
                Some((c.id.clone(), (rw, rw + init + c.layers.iter().filter_map(|l| unpacked.get(l)).sum::<u64>())))
            })
            .into_iter()
            .collect(),
        )
    }

    /// What each volume takes on disk, by name. Wakes the VM; None if it
    /// does not answer in time.
    pub fn volume_sizes(&self) -> Option<HashMap<String, u64>> {
        let vm = self.vm().ok()?;
        let lines = self.measure_usage(&vm, Duration::from_secs(120))?;
        Some(lines.iter().filter_map(|l| l.strip_prefix("v ")?.split_once(' ')).filter_map(|(name, bytes)| Some((name.to_owned(), bytes.parse().ok()?))).collect())
    }

    /// What the guest's layers, containers and volumes take on disk, as the
    /// `KIND NAME BYTES` lines of `Msg::Usage`, measured now; None if the
    /// guest does not answer within `wait`.
    fn measure_usage(&self, vm: &VmLink, wait: Duration) -> Option<Vec<String>> {
        self.unpacked.measure(&self.layers_changed, wait, &|wait| vm.usage(wait))
    }

    /// A connection the guest unpacks a layer from while it downloads, for
    /// an awake VM whose agent takes one. None when the VM is asleep or
    /// booting, which a download must not wait for, when the agent predates
    /// streams, or when the connection could not be opened: the layer then
    /// goes to the guest once in the store.
    pub fn stream_layer(&self, digest: &str, media_type: &str, size: u64) -> Option<super::vmlink::CopyPortStream> {
        let vm = match self.link.try_lock() {
            Ok(link) => link.clone()?,
            Err(std::sync::TryLockError::Poisoned(link)) => link.into_inner().clone()?,
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        if !vm.copy_port_streams() {
            return None;
        }
        vm.open_stream(ctrs_proto::Msg::LayerBegin(ctrs_proto::LayerBegin { digest, media_type, size }))
            .inspect_err(|e| crate::diag::info!("layer stream not opened; unpacking after the download", error = e))
            .ok()
    }

    /// The share path and size for `digest`'s store blob when the virtiofs
    /// layer path is enabled, else None.
    #[cfg(target_os = "macos")]
    fn layer_fetch_target(&self, digest: &str) -> Option<(String, u64)> {
        if !self.layer_vfs.load(std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        let blob = self.store.blob_path(digest).ok()?;
        let path = self.guest_blob_path(&blob).ok()?;
        let size = std::fs::metadata(&blob).ok()?.len();
        Some((path, size))
    }

    /// One layer into the guest: read from the store blob over the
    /// virtiofs share when it takes it (several times the conn's rate,
    /// and the file is already there), else streamed on the conn.
    fn push_layer(&self, vm: &VmLink, digest: &str, media_type: &str) -> io::Result<()> {
        let blob = self.store.blob_path(digest)?;
        #[cfg(target_os = "macos")]
        if let Some((path, size)) = self.layer_fetch_target(digest) {
            // The share lags host file creation by a second or two, so a
            // blob written moments ago can lose the race; retry across
            // that window before giving up on the share for the session.
            for attempt in 0..3 {
                match vm.send_layer_fetch(digest, media_type, &path, size) {
                    Ok(()) => {
                        crate::diag::debug!("layer via share", digest = &digest[..digest.len().min(19)], mib = size >> 20);
                        return Ok(());
                    }
                    // The share is not to blame.
                    Err(e) if super::vmlink::cut_short(&e) => return Err(e),
                    Err(e) if attempt == 2 => {
                        crate::diag::info!("layer fetch over virtiofs failed; streaming instead", error = e);
                        self.layer_vfs.store(false, std::sync::atomic::Ordering::Relaxed);
                    }
                    Err(e) => {
                        crate::diag::debug!("layer fetch retry", attempt = attempt, error = e);
                        std::thread::sleep(Duration::from_millis(800));
                    }
                }
            }
        }
        vm.send_layer(digest, media_type, &blob)
    }

    /// The blob as the guest sees it on the Mac share: `/mnt/mac` is the
    /// host's `/`, so the store's absolute path lands under it.
    #[cfg(target_os = "macos")]
    fn guest_blob_path(&self, blob: &std::path::Path) -> io::Result<String> {
        let root = self.store.root().canonicalize()?;
        let rel = blob.strip_prefix(self.store.root()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "blob outside the store"))?;
        Ok(format!("/mnt/mac/{}", root.join(rel).display()))
    }

    /// A container's layers back in the guest before it runs again: the
    /// guest deletes an unpacked layer at boot when it isn't whole (an unpack
    /// cut short, or one from before layers were marked whole), and a
    /// container created before that would otherwise fail to start with
    /// "layer ... is not unpacked". The media type comes from any image with
    /// the layer; a layer no image has any more can't be sent again.
    fn restore_layers(&self, layers: &[String]) -> Result<(), Error> {
        let vm = self.vm()?;
        let mut missing = Vec::new();
        for digest in layers {
            if !vm.has_layer(digest)? {
                missing.push(digest);
            }
        }
        // The usual case: nothing to send, and no need to read the image index.
        if missing.is_empty() {
            return Ok(());
        }
        let images = self.store.images()?;
        let in_roots: Vec<ctrs_image::Layer> = images.iter().filter_map(|i| i.root.as_deref()).flat_map(|r| self.store.root_layers(r)).collect();
        let mut wanted = Vec::with_capacity(missing.len());
        for digest in missing {
            let Some(l) = images.iter().flat_map(|i| &i.layers).chain(&in_roots).find(|l| &l.digest == digest) else {
                return Err(Error::Conflict(format!("layer {digest} is gone from the engine and no image has it any more: remove this container and create it again")));
            };
            wanted.push((l.digest.as_str(), l.media_type.as_str()));
        }
        Ok(self.ensure_layers(wanted.into_iter())?)
    }

    /// Records a container and makes sure its layers are in the guest, so
    /// `start` has nothing left to do but run it.
    ///
    /// `check` runs once its record is there, before it is announced: an
    /// error from it removes the record, from disk too. So does a record that
    /// can't be written, as on a full disk: the next start of the engine
    /// deletes a container that isn't in the file, with its data.
    pub fn create(&self, name: Option<String>, spec: Spec, image: &Image, check: &dyn Fn(&str) -> Result<(), Error>) -> Result<String, Error> {
        few_enough_layers(image)?;
        let id = random_hex(32);
        let creating = Creating::begin(self, &id, &spec);
        // A removal that did not see it yet may have taken the image.
        if self.store.config_image(&image.config_digest)?.is_none() {
            return Err(Error::NotFound(format!("No such image: {}", spec.image)));
        }
        // Until the container's record names them.
        let lease = self.store.lease();
        for l in &image.layers {
            lease.hold(&l.digest);
        }
        self.ensure_layers(image.layers.iter().map(|l| (l.digest.as_str(), l.media_type.as_str())))?;
        let persist = !spec.auto_remove;
        let (log_dir, log_config) = (super::logfile::dir(self.store.root(), &id), spec.log_config.clone());
        let mut st = self.lock();
        let name = match name.filter(|n| !n.is_empty()) {
            Some(n) => {
                let n = n.trim_start_matches('/').to_owned();
                if !valid_container_name(&n) {
                    return Err(Error::BadRequest(format!("Invalid container name ({n}), only [a-zA-Z0-9][a-zA-Z0-9_.-] are allowed")));
                }
                if let Some(holder) = st.holder(&n) {
                    return Err(name_conflict(&n, holder));
                }
                n
            }
            None => loop {
                let n = super::names::random();
                if st.holder(&n).is_none() {
                    break n;
                }
            },
        };
        st.containers.insert(
            id.clone(),
            Container {
                id: id.clone(),
                name,
                layers: image.layers.iter().rev().map(|l| l.digest.clone()).collect(),
                spec,
                created: SystemTime::now(),
                status: Status::Created,
                started: None,
                finished: None,
                exit_code: 0,
                error: String::new(),
                oom_killed: false,
                vm_stopped: false,
                stopped_by_user: false,
                restarts: 0,
                exits_untold: 0,
                guest_keeps: true,
                restart_count: 0,
                fail_streak: 0,
                exits: 0,
                size: None,
                ip: None,
                pid: 0,
                forwards: None,
                live: false,
                early_input: Vec::new(),
                early_close: false,
                paused: false,
                extra_ips: Vec::new(),
                endpoints: BTreeMap::new(),
                ifaces: Vec::new(),
                ip6: None,
                extra_ip6s: Vec::new(),
                endpoint_networks: BTreeMap::new(),
                log: super::logfile::Log::shared(log_dir, &log_config),
                attached: Attached::default(),
                turn: Arc::default(),
            },
        );
        drop(st);
        drop((creating, lease));
        let saved = || if persist { self.try_save().map_err(|e| Error::from(e).wrapped("saving the container failed")) } else { Ok(()) };
        let checked = check(&id).map(|()| self.fill_new_volumes(&id));
        if let Err(e) = checked.and_then(|()| saved()) {
            let removed = self.lock().containers.remove(&id);
            // The check had the guest mount its root, which made its files.
            if let Some(vm) = self.awake() {
                let _ = vm.remove(&id);
            }
            self.layers_let_go(&removed.iter().flat_map(layers_of).map(str::to_owned).collect::<Vec<_>>());
            if persist {
                self.save();
            }
            return Err(e);
        }
        self.emit_container("create", &id, &[]);
        Ok(id)
    }

    /// Fills a new container's empty volumes from its image, as Docker does
    /// at a create: another container may use them before this one starts,
    /// or this one empty them, and then nothing is copied any more. One that
    /// can't be filled now is left to the start, which says why. So is one
    /// that a driver mounts, as its server may not answer.
    fn fill_new_volumes(&self, id: &str) {
        let waits = |st: &State| st.containers.get(id).is_some_and(|c| c.spec.mounts.iter().any(|m| fills_from_image(m)));
        if !waits(&self.lock()) {
            return;
        }
        let filled = self.open_copy(id, ctrs_proto::copy_op::FILL, "", 0, CopyOwner::Archive, true).and_then(|s| {
            let CopyStream { stream, _hold } = s;
            Ok(super::vmlink::CopyPortStream::over(stream)?.reply()?)
        });
        if let Err(e) = filled {
            crate::diag::info!("volumes not filled at the create", id = &id[..12], error = error_text(&e));
            return;
        }
        if let Some(c) = self.lock().containers.get_mut(id) {
            c.spec.mounts.iter_mut().filter(|m| fills_from_image(m)).for_each(fill_no_more);
        }
    }

    /// Resolves an id, an id prefix or a name to the full id.
    pub fn resolve(&self, key: &str) -> Result<String, Error> {
        let st = self.lock();
        resolve(&st, key)
    }

    /// When the container that `key` names was made.
    pub fn created(&self, key: &str) -> Result<SystemTime, Error> {
        let st = self.lock();
        Ok(st.containers[&resolve(&st, key)?].created)
    }

    /// `docker start`: also clears a previous `stop`, as Docker does.
    pub fn start(&self, key: &str) -> Result<(), Error> {
        self.start_inner(key, Starter::User)
    }

    fn start_inner(&self, key: &str, starter: Starter) -> Result<(), Error> {
        let by_user = matches!(starter, Starter::User);
        if by_user {
            let checked: Vec<(PathBuf, String)> = {
                let st = self.lock();
                let c = st.containers.get(&resolve(&st, key)?).expect("resolved");
                if matches!(c.status, Status::Running | Status::Restarting) {
                    Vec::new()
                } else {
                    c.spec.bind_sources().filter(|b| !b.made_when_missing).filter_map(|b| Some((PathBuf::from(super::api::host_source(b.guest)?), b.given.to_owned()))).collect()
                }
            };
            if let Some((_, given)) = checked.iter().find(|(path, _)| matches!(std::fs::metadata(path), Err(e) if e.kind() == io::ErrorKind::NotFound)) {
                return Err(Error::BadRequest(format!("invalid mount config for type \"bind\": bind source path does not exist: {given}")));
            }
        }
        let (id, name, layers, argv, spec, size, actor, prior) = {
            let mut st = self.lock();
            let mut waited = None;
            let id = loop {
                let id = resolve(&st, key)?;
                let c = st.containers.get(&id).expect("resolved");
                match c.status {
                    Status::Running => return Ok(()),
                    // Docker's start of a restarting container changes nothing;
                    // its restart policy starts it.
                    Status::Restarting if by_user => return Ok(()),
                    Status::Exited if c.spec.auto_remove && c.restarts == 0 => return Err(Error::Conflict("container is being removed".into())),
                    // Stopped while its restart waited here.
                    status if !by_user && waited.is_some_and(|before| before != status) => return Ok(()),
                    _ => {}
                }
                if !st.copies.contains_key(&id) && !st.networking.contains(&id) && !st.signals.contains_key(&id) {
                    break id;
                }
                waited = Some(c.status);
                st = self.changed.wait(st).unwrap_or_else(|e| e.into_inner());
            };
            let c = st.containers.get_mut(&id).expect("resolved");
            let argv = c.argv();
            if argv.is_empty() {
                return Err(Error::BadRequest("no command specified".into()));
            }
            let prior = BeforeStart { started: c.started, finished: c.finished, run: c.exits };
            c.status = Status::Running;
            c.started = Some(SystemTime::now());
            c.exit_code = 0;
            c.error.clear();
            c.oom_killed = false;
            c.vm_stopped = false;
            c.guest_keeps = !c.spec.auto_remove || c.restarts > 0;
            if !matches!(starter, Starter::Policy) {
                c.stopped_by_user = false;
                c.restart_count = 0;
                c.fail_streak = 0;
            }
            let actor = (c.spec.image.clone(), container_attrs(c));
            (id, c.name.clone(), c.layers.clone(), argv, c.spec.clone(), c.size.or(c.spec.console_size), actor, prior)
        };
        self.changed.notify_all();
        let run = prior.run;
        if let Err(e) = self.check_mac_space() {
            let e = Error::Io(e);
            self.fail_start(&id, &spec, &e, prior);
            return Err(e);
        }
        // Made here and not by the guest, so that on a Mac the user has it.
        for b in spec.bind_sources().filter(|b| b.made_when_missing) {
            if let Some(path) = super::api::host_source(b.guest).map(std::path::Path::new).filter(|p| !p.exists())
                && let Err(e) = super::api::make_bind_source(path, b.given)
            {
                self.fail_start(&id, &spec, &e, prior);
                return Err(e);
            }
        }
        let starting = Starting::begin(&self.events, &self.announced, &id);
        let mut hostname = if spec.hostname.is_empty() { id[..12].to_owned() } else { spec.hostname.clone() };
        let mut domainname = spec.domainname.clone();
        // `--network container:<id>`: that container's namespace, hostname
        // and /etc files, as with Docker.
        let mut joined_mode = None;
        let joined = match spec.network_mode.strip_prefix("container:") {
            Some(target) => match self.network_container(&id, target) {
                Ok((target, h, d, mode)) => {
                    (hostname, domainname) = (h, d);
                    joined_mode = Some(mode);
                    Some(target)
                }
                Err(e) => {
                    self.fail_start(&id, &spec, &e, prior);
                    return Err(e);
                }
            },
            None => None,
        };
        let mut flags = 0;
        let main_key = self.endpoint_network(&id, &spec.network_mode);
        let net = self.lock_networks().find(&main_key).cloned();
        if let Some(n) = &net
            && let Some(c) = self.lock().containers.get_mut(&id)
        {
            c.endpoint_networks.insert(n.name.clone(), n.id.clone());
        }
        let links = match net.as_ref().filter(|n| n.name == "bridge").map(|n| self.link_hosts(&id, &spec, n)).transpose() {
            Ok(l) => l.unwrap_or_default(),
            Err(e) => {
                self.fail_start(&id, &spec, &e, prior);
                return Err(e);
            }
        };
        let mut dns_names: Vec<String> = Vec::new();
        let mut net6_opts: Vec<String> = Vec::new();
        let mut gateway6: Option<[u8; 16]> = None;
        let mut ifaces: Vec<Iface> = Vec::new();
        let (bridge, ip, prefix, gateway) = match net.as_ref().map(|n| n.driver.as_str()) {
            Some("host") => {
                flags |= run_flags::NET_HOST;
                (String::new(), [0; 4], 0, [0; 4])
            }
            Some("bridge") => {
                let n = net.as_ref().expect("matched");
                let ip = match super::network::parse_ip(&spec.ipv4_address) {
                    Some(want) => self.lock_networks().reserve(&n.name, want).map(|()| want).map_err(Error::Conflict),
                    None => {
                        let avoid = self.wanted_addresses(&n.name);
                        self.lock_networks().allocate_avoiding(&n.name, &avoid).ok_or_else(|| Error::Conflict(format!("no free address left on network {}", n.name)))
                    }
                };
                let ip = match ip {
                    Ok(ip) => ip,
                    Err(e) => {
                        self.fail_start(&id, &spec, &e, prior);
                        return Err(e);
                    }
                };
                let main = Iface::named(&n.name, n.iface_prefix(), 0, &[], spec.endpoint_driver_opts.as_ref());
                let ip6 = if spec.ipv6_disabled(&main.name) { Ok(None) } else { self.allocate_ip6(n, &spec.ipv6_address) };
                match ip6 {
                    Ok(ip6) => {
                        if let Some(c) = self.lock().containers.get_mut(&id) {
                            c.ip6 = ip6;
                        }
                        gateway6 = n.v6.as_ref().map(|v| v.gateway);
                        if let (Some(a), Some(v)) = (ip6, &n.v6) {
                            net6_opts.push(format!("{}={}/{}", ctrs_proto::net_opts::IP6, super::network::ip6_str(a), v.prefix));
                            net6_opts.push(format!("{}={}", ctrs_proto::net_opts::GW6, super::network::ip6_str(v.gateway)));
                        }
                        net6_opts.extend(bridge_opts(n));
                        net6_opts.extend(main.opts(spec.endpoint_driver_opts.as_ref()));
                        ifaces.push(main);
                    }
                    Err(e) => {
                        self.lock_networks().release(&n.name, ip);
                        self.fail_start(&id, &spec, &e, prior);
                        return Err(e);
                    }
                }
                // User-defined networks resolve container names, as Docker's do;
                // the default bridge does not.
                net6_opts.extend(link_opts(std::iter::empty(), &spec.link_local_ips));
                if !n.builtin() {
                    net6_opts.extend(link_opts(spec.network_links(), &[]));
                    flags |= run_flags::DNS_GATEWAY;
                    dns_names = self.lock().containers.get(&id).map(|c| c.dns_names(&spec.aliases)).unwrap_or_default();
                }
                (n.bridge.clone(), ip, n.prefix, n.gateway)
            }
            Some(_) => {
                flags |= run_flags::NET_NONE;
                (String::new(), [0; 4], 0, [0; 4])
            }
            None if joined.is_some() => (String::new(), [0; 4], 0, [0; 4]),
            None => {
                let e = Error::NotFound(format!("failed to set up container networking: network {main_key} not found"));
                self.fail_start(&id, &spec, &e, prior);
                return Err(e);
            }
        };
        if ip != [0; 4]
            && let Some(c) = self.lock().containers.get_mut(&id) {
                c.ip = Some(ip);
            }
        // A container keeps its writable layer when it exits, but for --rm.
        if spec.auto_remove && self.lock().containers.get(&id).is_some_and(|c| !c.guest_keeps) {
            flags |= run_flags::REMOVE;
        }
        if spec.tty {
            flags |= run_flags::TTY;
        }
        if spec.open_stdin {
            flags |= run_flags::STDIN;
        }
        if spec.privileged {
            flags |= run_flags::PRIVILEGED;
        }
        if spec.init == Some(true) {
            flags |= run_flags::INIT;
        }
        match spec.security_flags() {
            Ok(f) => flags |= f,
            Err(e) => {
                self.fail_start(&id, &spec, &e, prior);
                return Err(e);
            }
        }
        let mut hosts: Vec<String> = spec.extra_hosts.iter().cloned().chain(links).collect();
        // Every container can reach the Mac, as with Docker Desktop and
        // OrbStack, by the names that it gives nothing else (`--add-host`).
        for names in [&["host.docker.internal", "host.ctrs.internal"][..], &["gateway.docker.internal"]] {
            let named = |n: &str| hosts.iter().any(|l| l.split_whitespace().skip(1).any(|h| h.eq_ignore_ascii_case(n)));
            let free: Vec<&str> = names.iter().copied().filter(|n| !named(n)).collect();
            if !free.is_empty() {
                hosts.push(format!("{}\t{}", super::ports::HOST_ADDR, free.join(" ")));
            }
        }
        // Joining a host-network container is the host's namespace too: its
        // net.* sysctls would change the whole VM (or Linux host).
        let joined_host = joined_mode.is_some_and(|m| self.lock_networks().find(&m).is_some_and(|n| n.driver == "host"));
        let host_netns_sysctl = (flags & run_flags::NET_HOST != 0 || joined_host).then(|| super::hostopts::net_sysctl(&spec.host_opts)).flatten();
        let mut host_opts = match spec.guest_opts() {
            Ok(o) => o,
            Err(e) => {
                self.fail_start(&id, &spec, &e, prior);
                return Err(e);
            }
        };
        if let (true, Some(size)) = (spec.tty, size) {
            host_opts.push(super::hostopts::console_line(size));
        }
        let bridged = flags & (run_flags::NET_HOST | run_flags::NET_NONE) == 0 && joined.is_none();
        let mut opts = net_opts(&spec, joined.as_deref(), &domainname);
        let primary = Endpoint::new(if bridged { interface_mac(&spec.mac_address) } else { String::new() });
        if bridged && spec.mac_address.is_empty() {
            opts.push(format!("{}={}", ctrs_proto::net_opts::MAC, primary.mac));
        }
        if bridged && let Some(n) = &net {
            // The guest picks the default-gateway endpoint by these, as
            // moby's Endpoint.Less orders them; see net::gateway_endpoints.
            opts.push(format!("{}={}", GW_PRIORITY, spec.gw_priority));
            opts.push(format!("{}={}", NETWORK_NAME, n.name));
            // 172.17.0.1 is the engine host to many a container that is not
            // on that network. Its own start brings it up as it is set.
            if n.name != "bridge" && !spec.extra_networks.iter().any(|x| x.name == "bridge")
                && let Some(b) = self.lock_networks().find("bridge").filter(|b| !b.no_ipv4 && !b.bridge_without_ipv4())
            {
                opts.push(format!("{}={},{}/{}", ctrs_proto::net_opts::DEFAULT_BRIDGE, b.bridge, super::network::ip_str(b.gateway), b.prefix));
            }
        }
        if joined.is_none()
            && !spec.off_networks()
            && let Some(c) = self.lock().containers.get_mut(&id)
        {
            c.endpoints.insert(spec.network_mode.clone(), primary);
        }
        opts.extend(net6_opts);
        // Docker connects every network before the program runs, so the
        // guest plugs the extra ones in with the first, and one that fails
        // fails the start.
        if bridged {
            for (i, extra) in spec.extra_networks.iter().enumerate() {
                let prefix = self.lock_networks().find(&extra.name).map_or_else(|| "eth".to_owned(), |n| n.iface_prefix().to_owned());
                let next = Iface::named(&extra.name, &prefix, i as u32 + 1, &ifaces, extra.driver_opts.as_ref());
                let endpoint = if ifaces.iter().any(|f| f.name == next.name) {
                    Err(next.clash(&id))
                } else {
                    self.extra_endpoint(&id, &next, extra).map_err(|e| match e {
                        Error::NotFound(m) => Error::NotFound(format!("failed to set up container networking: {m}")),
                        other => other,
                    })
                };
                let endpoint = match endpoint {
                    Ok(ep) => ep,
                    Err(e) => {
                        self.drop_failed_network(&id, &spec, &e);
                        self.fail_start(&id, &spec, &e, prior);
                        return Err(e);
                    }
                };
                opts.push(format!("{}={}", ctrs_proto::net_opts::ATTACH, ctrs_proto::to_hex(&endpoint.frame(&id, &next))));
                if let Some(c) = self.lock().containers.get_mut(&id) {
                    c.extra_ips.push((endpoint.net.name.clone(), endpoint.ip));
                    c.extra_ip6s.extend(endpoint.ip6.map(|a| (endpoint.net.name.clone(), a)));
                    c.endpoints.insert(extra.name.clone(), endpoint.endpoint.clone());
                }
                ifaces.push(Iface { network: endpoint.net.name.clone(), ..next });
            }
        }
        // The bridge, and so its address, is there only once a container is.
        let gateways: Vec<IpAddr> = (gateway != [0; 4]).then(|| IpAddr::from(gateway)).into_iter().chain(gateway6.map(IpAddr::from)).collect();
        let vm = match self.vm() {
            Ok(vm) => vm,
            Err(e) => {
                let e = Error::Io(e);
                self.fail_start(&id, &spec, &e, prior);
                return Err(e);
            }
        };
        if flags & run_flags::DNS_GATEWAY != 0 && !vm.knows_links() {
            match self.older_agents_links(&id, &spec) {
                Ok(lines) => hosts.extend(lines),
                Err(e) => {
                    self.fail_start(&id, &spec, &e, prior);
                    return Err(e);
                }
            }
        }
        let net_args = ctrs_proto::Net { bridge: &bridge, ip, prefix, gateway, extra_hosts: &hosts, dns_names: &dns_names, opts: &opts };
        // An image mount's layers are the container's to keep too: the
        // guest stacks them into the mount's overlay before the program runs.
        let needed: Vec<String> = layers.iter().cloned().chain(spec.mounts.iter().filter_map(|m| super::api::image_mount_layers(m)).flatten().map(str::to_owned)).collect();
        if let Err(e) = self.restore_layers(&needed) {
            self.fail_start(&id, &spec, &e, prior);
            return Err(e);
        }
        #[cfg(target_os = "macos")]
        {
            let roots = super::fsevents::Watcher::roots(&spec.mounts);
            let st = self.lock();
            if st.containers.get(&id).is_some_and(|c| c.status == Status::Running)
                && let Some(watcher) = self.fs_events.get() { watcher.add(&id, roots); }
        }
        // A remote log driver connects now, so an unreachable destination
        // fails the start, as on Docker.
        let log = self.lock().containers.get(&id).map(|c| (c.log.clone(), c.log_context()));
        let connected = match &log {
            Some((log, ctx)) => lock_log(log).connect(&spec.log_config, ctx),
            None => Ok(()),
        };
        if let Err(e) = connected {
            let e = Error::Io(io::Error::other(format!("failed to create task for container: failed to initialize logging driver: {e}")));
            #[cfg(target_os = "macos")]
            if let Some(watcher) = self.fs_events.get() { watcher.remove(&id); }
            self.fail_start(&id, &spec, &e, prior);
            return Err(e);
        }
        if let Some(sysctl) = host_netns_sysctl {
            let e = Error::Io(io::Error::other(format!("{RUNC_CREATE_FAILED}sysctl {sysctl:?} not allowed in host network namespace")));
            #[cfg(target_os = "macos")]
            if let Some(watcher) = self.fs_events.get() { watcher.remove(&id); }
            self.fail_start(&id, &spec, &e, prior);
            return Err(e);
        }
        // The agent writes a process's `Reaped` on the control connection
        // before it queues its `Exited`, which has been handled by now. A
        // round trip on that connection therefore has the last run's
        // `Reaped` handled first, so it cannot land after the rearm.
        if let Err(e) = vm.ping() {
            let e = Error::Io(e);
            #[cfg(target_os = "macos")]
            if let Some(watcher) = self.fs_events.get() { watcher.remove(&id); }
            self.fail_start(&id, &spec, &e, prior);
            return Err(e);
        }
        // Every published port is the container's before its program runs: one
        // that is taken fails the start, as with Docker, and the program never
        // gets to touch its volumes.
        let network = self.publishing_network(&spec);
        let ports = network.as_ref().map(|n| self.published_on(n, &spec.ports)).unwrap_or_default();
        let bound = match super::ports::bind(&ports, &gateways) {
            Ok(bound) => bound,
            Err(e) => {
                let endpoint = self.lock().containers.get(&id).and_then(|c| c.endpoints.get(&spec.network_mode)).map(|ep| format!("driver failed programming external connectivity on endpoint {name} ({}): ", ep.id));
                let e = Error::Io(io::Error::new(e.kind(), format!("failed to set up container networking: {}{e}", endpoint.unwrap_or_default())));
                #[cfg(target_os = "macos")]
                if let Some(watcher) = self.fs_events.get() { watcher.remove(&id); }
                self.fail_start(&id, &spec, &e, prior);
                return Err(e);
            }
        };
        if let Some(c) = self.lock().containers.get_mut(&id) {
            c.attached.rearm();
        }
        match vm.run(&id, &layers, &argv, &daemon_environment(&spec.env, &hostname, spec.tty), &spec.cwd, &spec.user, &hostname, flags, net_args, &spec.mounts, &spec.limits.wire(), spec.caps, &host_opts) {
            Ok(pid) => {
                if let Some(c) = self.lock().containers.get_mut(&id).filter(|c| c.in_run(run)) {
                    c.pid = pid;
                    c.ifaces = ifaces;
                    c.spec.mounts.iter_mut().for_each(fill_no_more);
                }
                // Whoever waits to signal it (`run_once_started`) can now.
                self.changed.notify_all();
            }
            Err(e) => {
                #[cfg(target_os = "macos")]
                if let Some(watcher) = self.fs_events.get() { watcher.remove(&id); }
                crate::diag::warn!("container did not start", id = &id[..12], image = spec.image, error = e);
                let e = io::Error::new(e.kind(), spec.with_given_sources(&e.to_string()));
                let e = if start_exit_code(&e.to_string()) == START_FAILED_UNKNOWN { Error::Io(e) } else { Error::BadRequest(e.to_string()) };
                self.drop_failed_network(&id, &spec, &e);
                self.fail_start(&id, &spec, &e, prior);
                return Err(e);
            }
        }
        if spec.tty {
            let _ = self.resize_begun(&id, |st| st.containers.get(&id).and_then(|c| c.size.or(c.spec.console_size)));
        }
        // Renamed since: the guest may have its old name.
        if self.lock().containers.get(&id).is_some_and(|c| c.name != name) {
            self.tell_names(&id);
        }
        if spec.network_mode == "bridge" || !spec.extra_networks.is_empty() {
            self.tell_links(&id);
        }
        if !ports.is_empty() {
            let target = network.and_then(|n| self.published_address(&id, &n)).unwrap_or(ip);
            match super::ports::serve(vm.clone(), &id, bound, target) {
                Ok(fw) => self.hold_ports(&id, run, fw),
                Err(e) => {
                    crate::diag::warn!("ports not published; container stopped", id = &id[..12], error = e);
                    let _ = self.vm()?.kill(&id, libc::SIGKILL as u32);
                    return Err(Error::Conflict(e.to_string()));
                }
            }
        }
        // The guest has the process now: deliver input that arrived early.
        // It is drained before the container goes live, so input still
        // arriving meanwhile (and its CloseStdin) queues behind it rather
        // than overtaking it.
        loop {
            let (early, close) = {
                let mut st = self.lock();
                let Some(c) = st.containers.get_mut(&id).filter(|c| c.in_run(run)) else { break };
                let early = std::mem::take(&mut c.early_input);
                if !early.is_empty() {
                    (early, false)
                } else {
                    c.live = true;
                    (early, std::mem::take(&mut c.early_close))
                }
            };
            if early.is_empty() {
                if close {
                    let _ = self.vm()?.close_stdin(&id);
                }
                break;
            }
            let _ = self.vm()?.input(&id, &early);
        }
        self.health_start(&id);
        if !spec.auto_remove {
            self.save();
        }
        let mut announced: Vec<PendingEvent> = volume_mounts(&spec.mount_info).iter().map(|m| PendingEvent::volume_use("mount", m, &id)).collect();
        announced.extend(self.joined_networks(&spec).iter().map(|n| PendingEvent::network("connect", n, Some(&id))));
        let (image, attrs) = self.lock().containers.get(&id).map_or(actor, |c| (c.spec.image.clone(), container_attrs(c)));
        announced.push(PendingEvent::container("start", &id, &image, attrs, &[]));
        starting.announce(announced);
        Ok(())
    }

    /// Sends an event to every listener and keeps it for `--since`.
    pub fn emit(&self, typ: &'static str, action: &str, actor: &str, attributes: serde_json::Map<String, serde_json::Value>, legacy: Option<(&str, &str)>) {
        let ev = PendingEvent::new(typ, action, actor, attributes, legacy);
        self.lock_events().send(ev);
    }

    fn lock_events(&self) -> MutexGuard<'_, Events> {
        lock_events(&self.events)
    }

    fn emit_after_start(&self, id: &str, events: Vec<PendingEvent>) {
        self.lock_events().send_after_start(id, events);
    }

    /// Kept events, and a subscription to the ones to come.
    pub fn subscribe(&self) -> (Vec<serde_json::Value>, Subscription) {
        let (tx, rx) = std::sync::mpsc::sync_channel(EVENT_QUEUE);
        let mut e = self.lock_events();
        // One whose client has left goes with the next event, which can be
        // days away: its queue is 32 KiB.
        e.listeners.retain(|(_, open)| open.strong_count() > 0);
        let open = Arc::new(());
        e.listeners.push((tx, Arc::downgrade(&open)));
        OPEN_EVENT_STREAMS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        (e.recent.iter().cloned().collect(), Subscription { events: rx, _open: open })
    }

    /// A container event, with its name, image and labels as attributes.
    pub fn emit_container(&self, action: &str, id: &str, extra: &[(&str, String)]) {
        let Some((image, attrs)) = self.lock().containers.get(id).map(|c| (c.spec.image.clone(), container_attrs(c))) else { return };
        self.emit_container_with(action, id, &image, attrs, extra);
    }

    fn emit_container_with(&self, action: &str, id: &str, image: &str, attrs: serde_json::Map<String, serde_json::Value>, extra: &[(&str, String)]) {
        // A signal sent during a start is told of after it.
        self.emit_after_start(id, vec![PendingEvent::container(action, id, image, attrs, extra)]);
    }

    /// An image event, as Docker sends one: `pull`, `tag`, `untag`,
    /// `delete`, `load`. Open windows refresh their image list on it.
    pub fn emit_image(&self, action: &str, id: &str, name: &str) {
        let mut attrs = serde_json::Map::new();
        attrs.insert("name".into(), name.into());
        self.emit("image", action, id, attrs, None);
    }

    /// The event after a prune of `typ` (`container`, `network`, `volume`), which
    /// names nothing but the bytes it freed.
    pub fn emit_prune(&self, typ: &'static str, reclaimed: u64) {
        let mut attrs = serde_json::Map::new();
        attrs.insert("reclaimed".into(), reclaimed.to_string().into());
        self.emit(typ, "prune", "", attrs, None);
    }

    /// A volume event: `create` or `destroy`.
    fn emit_volume(&self, action: &str, name: &str) {
        let mut attrs = serde_json::Map::new();
        attrs.insert("driver".into(), "local".into());
        self.emit("volume", action, name, attrs, None);
    }

    /// A network's event: `create`, `destroy`, and `connect` and
    /// `disconnect` of a running container.
    pub fn emit_network(&self, action: &str, net: &super::network::Network, container: Option<&str>) {
        let ev = PendingEvent::network(action, net, container);
        self.lock_events().send(ev);
    }

    /// The networks a container is on while it runs, its first one first;
    /// none for one in another container's network namespace.
    fn joined_networks(&self, spec: &Spec) -> Vec<super::network::Network> {
        if spec.network_mode.starts_with("container:") {
            return Vec::new();
        }
        let nets = self.lock_networks();
        spec.network_names().filter_map(|n| nets.find(n).cloned()).collect()
    }

    /// Fixed addresses containers not running ask for on a network: an
    /// automatic address passes over them, so they are free when those start.
    fn wanted_addresses(&self, network: &str) -> Vec<[u8; 4]> {
        let st = self.lock();
        let mut out = Vec::new();
        for c in st.containers.values().filter(|c| c.status != Status::Running) {
            if c.spec.network_mode == network {
                out.extend(super::network::parse_ip(&c.spec.ipv4_address));
            }
            out.extend(c.spec.extra_networks.iter().filter(|x| x.name == network).filter_map(|x| super::network::parse_ip(&x.ipv4_address)));
        }
        out
    }

    /// For `--network container:<target>`: the target's id, hostname and
    /// domain name. It has to be running, as with Docker.
    /// Also the network mode the namespace finally belongs to (following
    /// `container:` chains), so the caller can tell a host-network one.
    fn network_container(&self, id: &str, target: &str) -> Result<(String, String, String, String), Error> {
        let st = self.lock();
        let target = resolve(&st, target)?;
        if target == id {
            return Err(Error::BadRequest("cannot join own network".into()));
        }
        let c = st.containers.get(&target).expect("resolved");
        if c.status != Status::Running {
            return Err(Error::Conflict(format!("cannot join network of a non running container: {target}")));
        }
        let hostname = if c.spec.hostname.is_empty() { c.short_id().to_owned() } else { c.spec.hostname.clone() };
        let mut mode = c.spec.network_mode.clone();
        for _ in 0..8 {
            let Some(next) = mode.strip_prefix("container:").and_then(|t| resolve(&st, t).ok()).and_then(|t| st.containers.get(&t)) else { break };
            mode = next.spec.network_mode.clone();
        }
        Ok((target, hostname, c.spec.domainname.clone(), mode))
    }

    /// `--link` lines for /etc/hosts, as Docker writes them: `ip alias
    /// hostname name`, for the default bridge, which has no DNS. Linked
    /// containers must be running, and on it too. `tell_links` gives a line
    /// the address its container comes back with.
    fn link_hosts(&self, id: &str, spec: &Spec, net: &super::network::Network) -> Result<Vec<String>, Error> {
        let st = self.lock();
        let me = st.containers.get(id).map(|c| c.name.clone()).unwrap_or_default();
        let mut out = Vec::new();
        for l in &spec.links {
            let c = st.containers.get(&l.id).ok_or_else(|| Error::NotFound(format!("could not get container for {}", l.name)))?;
            if c.status != Status::Running {
                return Err(Error::Conflict(format!("Cannot link to a non running container: /{} AS /{me}/{}", c.name, l.alias)));
            }
            let Some(ip) = c.address_on(&net.name) else {
                return Err(Error::BadRequest(format!("Cannot link to /{}, as it does not belong to the default network", c.name)));
            };
            out.push(c.link_line(ip, &l.alias));
        }
        Ok(out)
    }

    /// The same for a user-defined network, whose DNS knows links but for an
    /// agent from before [`ctrs_proto::LINKS_SINCE`]. A name that the DNS
    /// answers anyway (Compose's `links: [db]`) has no line: it goes on
    /// answering when the address changes.
    fn older_agents_links(&self, id: &str, spec: &Spec) -> Result<Vec<String>, Error> {
        let st = self.lock();
        let me = st.containers.get(id).map(|c| c.name.clone()).unwrap_or_default();
        let mut out = Vec::new();
        for (name, alias) in spec.network_links() {
            let c = resolve(&st, name).ok().and_then(|id| st.containers.get(&id)).ok_or_else(|| Error::NotFound(format!("could not get container for {name}")))?;
            if c.status != Status::Running {
                return Err(Error::Conflict(format!("Cannot link to a non running container: /{} AS /{me}/{alias}", c.name)));
            }
            let extra = c.spec.extra_networks.iter().find(|x| x.name == spec.network_mode);
            let known = c.dns_names(extra.map_or(&c.spec.aliases, |x| &x.aliases)).iter().any(|n| n == alias);
            if let Some(ip) = c.address_on(&spec.network_mode).filter(|_| !known) {
                out.push(c.link_line(ip, alias));
            }
        }
        Ok(out)
    }

    /// A container is on the default bridge: those that link to it have
    /// its address, which another can have had meanwhile, in their
    /// /etc/hosts; and it has that of those it links to, which may have
    /// changed as it came.
    fn tell_links(&self, id: &str) {
        let Some(vm) = self.awake() else { return };
        let _naming = self.naming.lock().unwrap_or_else(|e| e.into_inner());
        let told: Vec<(String, String, [u8; 4])> = {
            let st = self.lock();
            let up = |c: &&Container| c.status == Status::Running && c.pid != 0 && c.address_on("bridge").is_some();
            st.containers
                .values()
                .filter(up)
                .flat_map(|c| c.spec.links.iter().filter(move |l| l.id == id || c.id == id).map(move |l| (c, l)))
                .filter_map(|(c, l)| {
                    let ip = st.containers.get(&l.id).filter(|to| to.status == Status::Running)?.address_on("bridge")?;
                    Some((c.id.clone(), l.alias.clone(), ip))
                })
                .collect()
        };
        for (id, alias, ip) in told {
            if let Err(e) = vm.hosts_address(&id, &alias, ip) {
                crate::diag::warn!("a link's new address is not in the container's /etc/hosts", id = &id[..12], link = alias, error = e);
            }
        }
    }

    /// Keeps the ports published for a run until it exits. It may have
    /// already: its exit found none to close, so they are closed here, or
    /// they stayed taken for as long as the container was there.
    fn hold_ports(&self, id: &str, run: u64, ports: super::ports::Forwards) {
        // Closing listeners joins their threads: never under the lock.
        let mut ports = Some(ports);
        if let Some(c) = self.lock().containers.get_mut(id).filter(|c| c.in_run(run)) {
            c.forwards = ports.take();
        }
    }

    /// A start that failed leaves the container as Docker's does: created
    /// if it never ran, else exited with its last run's times, and either
    /// way with the exit code Docker gives that failure (see
    /// `start_exit_code`) and its error.
    fn fail_start(&self, id: &str, spec: &Spec, err: &Error, prior: BeforeStart) {
        let code = start_exit_code(&format!("{err:?}"));
        let nets = self.joined_networks(spec);
        let mut st = self.lock();
        let actor = st.containers.get(id).map(|c| (c.spec.image.clone(), container_attrs(c)));
        if let Some(c) = st.containers.get_mut(id) {
            c.status = if prior.started.is_some() { Status::Exited } else { Status::Created };
            c.end_run();
            c.exit_code = code;
            c.error = error_text(err);
            c.started = prior.started;
            c.finished = prior.finished;
            c.attached.clear();
            lock_log(&c.log).end_follow();
            c.endpoints.clear();
            if let Some(ip) = c.ip.take() {
                self.release_ip(&c.spec.network_mode, ip);
            }
            for (net, ip) in std::mem::take(&mut c.extra_ips) {
                self.release_ip(&net, ip);
            }
            self.release_ip6s(c);
        }
        if let Some(h) = st.health.get_mut(id) {
            close_monitor(h);
        }
        // `--rm`: Docker removes a container whose start failed, and an
        // attached `docker run --rm` waits for exactly that (condition
        // "removed") before it reports the error; without it, it hung.
        let removed = if spec.auto_remove { st.containers.remove(id) } else { None };
        if removed.is_some() {
            note_removed(&mut st, id, code);
        }
        drop(st);
        self.changed.notify_all();
        // Docker mounts a container's volumes before its start fails, and
        // unmounts them after its networks let it go.
        let mounts = volume_mounts(&spec.mount_info);
        let mut events: Vec<PendingEvent> = mounts.iter().map(|m| PendingEvent::volume_use("mount", m, id)).collect();
        events.extend(nets.iter().map(|n| PendingEvent::network("disconnect", n, Some(id))));
        events.extend(mounts.iter().map(|m| PendingEvent::volume_use("unmount", m, id)));
        if let Some(c) = removed {
            if let Some(vm) = self.awake() {
                let _ = vm.remove(id);
            }
            self.layers_let_go(&layers_of(&c).map(str::to_owned).collect::<Vec<_>>());
            lock_log(&c.log).remove();
            events.extend(self.forget_volumes(&c.spec.anon_volumes).iter().map(|v| PendingEvent::volume_destroy(v)));
            if let Some((image, attrs)) = actor {
                events.push(PendingEvent::container("destroy", id, &image, attrs, &[]));
            }
        }
        self.emit_after_start(id, events);
        if !spec.auto_remove {
            self.save();
        }
    }

    pub fn lock_net(&self) -> MutexGuard<'_, Networks> {
        self.lock_networks()
    }

    fn lock_networks(&self) -> MutexGuard<'_, Networks> {
        self.networks.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn release_ip(&self, network: &str, ip: [u8; 4]) {
        let mut nets = self.lock_networks();
        let name = nets.find(network).map(|n| n.name.clone());
        if let Some(name) = name {
            nets.release(&name, ip);
        }
    }

    /// Gives back a stopped container's IPv6 addresses.
    fn release_ip6s(&self, c: &mut Container) {
        let mut nets = self.lock_networks();
        if let Some(ip) = c.ip6.take()
            && let Some(name) = nets.find(&c.spec.network_mode).map(|n| n.name.clone()) {
                nets.release6(&name, ip);
            }
        for (net, ip) in std::mem::take(&mut c.extra_ip6s) {
            nets.release6(&net, ip);
        }
    }

    /// Fixed IPv6 addresses containers not running ask for on a network.
    fn wanted_addresses6(&self, network: &str) -> Vec<[u8; 16]> {
        let st = self.lock();
        let mut out = Vec::new();
        for c in st.containers.values().filter(|c| c.status != Status::Running) {
            if c.spec.network_mode == network {
                out.extend(super::network::parse_ip6(&c.spec.ipv6_address));
            }
            out.extend(c.spec.extra_networks.iter().filter(|x| x.name == network).filter_map(|x| super::network::parse_ip6(&x.ipv6_address)));
        }
        out
    }

    /// The container's IPv6 address on `n` if it has IPv6: the one asked
    /// for (`want`), or the next free one.
    fn allocate_ip6(&self, n: &super::network::Network, want: &str) -> Result<Option<[u8; 16]>, Error> {
        if n.v6.is_none() && want.is_empty() {
            return Ok(None);
        }
        let avoid = self.wanted_addresses6(&n.name);
        self.lock_networks().allocate6(&n.name, super::network::parse_ip6(want), &avoid).map_err(Error::Conflict)
    }

    /// Opens a copy session with the guest for a container, running or not:
    /// the request frame is sent, the caller does the rest. Of a container
    /// that is not running it reaches the root alone, without its volumes.
    pub fn copy(&self, key: &str, op: u8, path: &str, flags: u32, owner: CopyOwner) -> Result<CopyStream<'_>, Error> {
        self.open_copy(key, op, path, flags, owner, false)
    }

    /// [`Engine::copy`] for `docker cp`, which reaches the volumes and binds
    /// of a container that is not running too.
    pub fn copy_mounted(&self, key: &str, op: u8, path: &str, flags: u32, owner: CopyOwner) -> Result<CopyStream<'_>, Error> {
        self.open_copy(key, op, path, flags, owner, true)
    }

    fn open_copy(&self, key: &str, op: u8, path: &str, flags: u32, owner: CopyOwner, mounted: bool) -> Result<CopyStream<'_>, Error> {
        let (mut hold, layers, user, mounts, running) = {
            let mut st = self.lock();
            let id = loop {
                let id = resolve(&st, key)?;
                // The guest knows a container for a running one once it has
                // its process, not while it starts.
                let wait = match st.containers.get(&id) {
                    Some(c) if c.status == Status::Running => c.pid == 0,
                    _ => st.copies.contains_key(&id),
                };
                if !wait {
                    break id;
                }
                st = self.changed.wait(st).unwrap_or_else(|e| e.into_inner());
            };
            *st.copies.entry(id.clone()).or_default() += 1;
            let hold = CopyHold { engine: self, id, writes: None };
            let c = st.containers.get(&hold.id);
            let layers = c.map(|c| c.layers.clone()).unwrap_or_default();
            let user = match owner {
                CopyOwner::Archive => String::new(),
                CopyOwner::ContainerUser => c.map(|c| c.spec.user.clone()).unwrap_or_default(),
            };
            // A running container's too: it may end before the guest looks.
            let mut mounts = c.filter(|_| mounted).map(|c| c.spec.mounts.clone()).unwrap_or_default();
            if op == ctrs_proto::copy_op::FILL {
                mounts.retain(|m| fills_from_image(m));
            }
            let running = c.is_some_and(|c| c.status == Status::Running);
            (hold, layers, user, mounts, running)
        };
        let vm = self.vm()?;
        if !running && !mounts.is_empty() && op == ctrs_proto::copy_op::IN && !vm.copies_into_volumes() {
            return Err(Error::Conflict("the VM that is running is older than this ctrs, and would lose what is copied into a volume of a stopped container: start the container first, or restart ctrs".into()));
        }
        let stream = vm.connect(ctrs_proto::COPY_PORT)?;
        let mut out = Vec::new();
        ctrs_proto::encode_copy(&mut out, op, &hold.id, path, flags, &layers, &user, &mounts);
        vm.fits(&out)?;
        if op == ctrs_proto::copy_op::IN {
            hold.writes = Some(stream.fd.try_clone()?);
        }
        std::io::Write::write_all(&mut std::fs::File::from(stream.fd.try_clone()?), &out)?;
        Ok(CopyStream { stream, _hold: hold })
    }

    /// Containers attached to a network.
    pub fn network_members(&self, network: &str) -> Vec<Member> {
        let canonical = self.lock_networks().find(network).map(|n| n.name.clone()).unwrap_or_default();
        self.each(|c| {
            let theirs = self.lock_networks().find(&c.spec.network_mode).map(|n| n.name.clone()).unwrap_or_default();
            if theirs == canonical && !c.spec.off_networks() {
                return Some((c.id.clone(), c.name.clone(), c.ip, c.ip6, c.endpoints.get(&c.spec.network_mode).cloned()));
            }
            c.spec.extra_networks.iter().any(|x| x.name == canonical).then(|| {
                let ip = c.extra_ips.iter().find(|(n, _)| *n == canonical).map(|(_, ip)| *ip);
                let ip6 = c.extra_ip6s.iter().find(|(n, _)| *n == canonical).map(|(_, ip)| *ip);
                (c.id.clone(), c.name.clone(), ip, ip6, c.endpoints.get(&canonical).cloned())
            })
        })
    }

    /// `POST /networks/create`. Networks made at the same time share the wait
    /// for the disk, and nobody else waits for it.
    pub fn network_create(&self, name: &str, settings: super::network::Settings) -> Result<super::network::Network, String> {
        let n = self.lock_networks().create(name, settings)?;
        if let Err(e) = self.network_records.write(false, || self.lock_networks().json()) {
            // Unless a container that didn't wait for the answer has come to it.
            let _ = self.lock_networks().remove(&n.id);
            self.write_networks();
            return Err(format!("saving the network failed: {e}"));
        }
        self.emit_network("create", &n, None);
        Ok(n)
    }

    /// The name of the network a client means by `key`, which it is itself
    /// if there is none.
    pub fn network_name(&self, key: &str) -> Result<String, Error> {
        match self.lock_networks().asked(key) {
            Ok(n) => Ok(n.name.clone()),
            Err(e) if e.contains(" is ambiguous ") => Err(Error::BadRequest(e)),
            Err(_) => Ok(key.to_owned()),
        }
    }

    /// `DELETE /networks/{id}`: the network goes, and with it its bridge in
    /// the guest (addresses, routes, DNS, the IPv6 NAT rule), if the VM is up.
    pub fn network_remove(&self, key: &str) -> Result<(), String> {
        let n = self.lock_networks().asked(key).ok().cloned();
        let removed = {
            let mut file = self.network_records.hold();
            let mut nets = self.lock_networks();
            nets.remove(key).inspect(|_| recorded("networks", file.write(true, || nets.json())))
        };
        if let (Err(e), Some(n)) = (&removed, &n)
            && e.ends_with("has active endpoints")
        {
            // Docker names each endpoint, by its container's name and its
            // own short id.
            let mut active: Vec<(String, String)> = self.network_members(&n.name).into_iter().filter(|(_, _, ip, ip6, _)| ip.is_some() || ip6.is_some()).map(|(id, name, _, _, ep)| (ep.map_or(id, |e| e.id), name)).collect();
            active.sort();
            if !active.is_empty() {
                let list: Vec<String> = active.iter().map(|(id, name)| format!("name:{name:?} id:{:?}", &id[..id.len().min(12)])).collect();
                return Err(format!("{e} ({})", list.join(", ")));
            }
        }
        removed?;
        if let Some(n) = &n {
            self.network_gone(n);
        }
        Ok(())
    }

    /// Removes those of `names` no container has come to, and returns them.
    pub fn networks_remove_unused(&self, names: &[String]) -> Vec<String> {
        let gone = {
            let mut file = self.network_records.hold();
            let mut nets = self.lock_networks();
            let gone = nets.remove_unused(names);
            if !gone.is_empty() {
                recorded("networks", file.write(true, || nets.json()));
            }
            gone
        };
        gone.iter().for_each(|n| self.network_gone(n));
        gone.into_iter().map(|n| n.name).collect()
    }

    /// The event of a removed network, and the end of its bridge.
    fn network_gone(&self, n: &super::network::Network) {
        self.emit_network("destroy", n, None);
        if !n.bridge.is_empty()
            && let Some(vm) = self.awake() {
                let _ = vm.remove_bridge(&n.bridge);
            }
    }

    /// Subscribes to a container's output from now on. Returns the full id,
    /// whether it runs on a terminal (raw stream, no multiplexing), and the
    /// run it is now in, or next starts, which is all the input is for.
    pub fn attach(&self, key: &str) -> Result<Joined, Error> {
        let mut st = self.lock();
        let id = resolve(&st, key)?;
        let c = st.containers.get_mut(&id).expect("resolved");
        if c.status == Status::Restarting {
            return Err(Error::Conflict(format!("container {key} is restarting, wait until the container is running")));
        }
        if c.paused {
            return Err(Error::Conflict(format!("container {key} is paused, unpause the container before attach")));
        }
        let rx = if c.status != Status::Exited || !c.spec.auto_remove { c.attached.subscribe(Reader::Client) } else { Output::ended() };
        let (tty, image, attrs, run) = (c.spec.tty, c.spec.image.clone(), container_attrs(c), c.exits);
        drop(st);
        self.emit_container_with("attach", &id, &image, attrs, &[]);
        Ok((id, tty, rx, run))
    }

    /// [`Engine::attach`] with the output so far: together they have all
    /// that the container said, each piece once.
    pub fn attach_after_log(&self, key: &str) -> Result<(Joined, Option<Logs>), Error> {
        let turn = {
            let st = self.lock();
            st.containers[&resolve(&st, key)?].turn.clone()
        };
        let _turn = turn.lock().unwrap_or_else(|e| e.into_inner());
        let joined = self.attach(key)?;
        let logs = self.logs(&joined.0, false)?;
        Ok((joined, logs))
    }

    /// Output so far, plus a live subscription if `follow` and still
    /// running; `None` with `--log-driver none`, which cannot be read.
    pub fn logs(&self, key: &str, follow: bool) -> Result<Option<Logs>, Error> {
        let st = self.lock();
        let id = resolve(&st, key)?;
        let c = st.containers.get(&id).expect("resolved");
        if !c.spec.log_config.readable() {
            return Ok(None);
        }
        let (tty, running) = (c.spec.tty, matches!(c.status, Status::Created | Status::Running));
        let details = c.spec.log_config.attrs(&c.log_context());
        // Under the engine's lock, so an exit can't end followers between
        // the status check and joining them.
        let shared = c.log.clone();
        let mut log = lock_log(&shared);
        drop(st);
        let past = log.snapshot();
        let unfinished = log.unfinished();
        let live = (follow && running).then(|| log.follow(&shared));
        Ok(Some(Logs { tty, past, unfinished, live, details }))
    }

    /// Where a container's log is, for inspect's `LogPath`.
    pub fn log_path(c: &Container) -> String {
        lock_log(&c.log).path()
    }

    /// Input for an exec, or from a container's client for its run `run`
    /// ([`Engine::attach`]): held until that run has its process, and
    /// refused once it has ended, though the container may run again.
    pub fn input(&self, id: &str, run: Option<u64>, data: &[u8]) -> io::Result<()> {
        {
            let mut st = self.lock();
            if let Some(c) = st.containers.get_mut(id) {
                if run.is_some_and(|r| r != c.exits) || c.status == Status::Restarting {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "container has exited"));
                }
                if !c.live {
                    c.early_input.extend_from_slice(data);
                    return Ok(());
                }
            }
        }
        self.vm()?.input(id, data)
    }

    /// The end of what [`Engine::input`] takes; nothing once the run ended.
    pub fn close_stdin(&self, id: &str, run: Option<u64>) -> io::Result<()> {
        {
            let mut st = self.lock();
            if let Some(c) = st.containers.get_mut(id) {
                if run.is_some_and(|r| r != c.exits) {
                    return Ok(());
                }
                if !c.live {
                    c.early_close = true;
                    return Ok(());
                }
            }
        }
        self.vm()?.close_stdin(id)
    }

    /// Resizes a container's (or exec's) terminal; remembered for one that
    /// has not started yet.
    pub fn resize(&self, key: &str, rows: u16, cols: u16) -> Result<(), Error> {
        let mut st = self.lock();
        if let Some(e) = st.execs.get_mut(key) {
            e.config.console_size = Some((rows, cols));
            let begun = e.pid != 0;
            drop(st);
            return if begun { Ok(self.vm()?.resize(key, rows, cols)?) } else { Ok(()) };
        }
        let id = resolve(&st, key)?;
        let c = st.containers.get_mut(&id).expect("resolved");
        c.size = Some((rows, cols));
        let begun = c.status == Status::Running && c.pid != 0;
        drop(st);
        if begun {
            self.vm()?.resize(&id, rows, cols)?;
        }
        Ok(())
    }

    /// Gives the terminal of `id`, whose start has just come to its end, the
    /// size last asked for: the guest had no terminal to take one meanwhile.
    fn resize_begun(&self, id: &str, size: impl Fn(&State) -> Option<(u16, u16)>) -> Result<(), Error> {
        let mut given = None;
        loop {
            // Again if another came, which this one may have overtaken.
            let now = size(&self.lock());
            let Some((rows, cols)) = now.filter(|_| now != given) else { return Ok(()) };
            self.vm()?.resize(id, rows, cols)?;
            given = now;
        }
    }

    /// The start of a wait for `condition`: `not-running` (default),
    /// `next-exit` or `removed`. What the container does from here on counts,
    /// even before [`Engine::wait_while`] looks, and even if it is gone then.
    pub fn await_exit<'a>(&self, key: &str, condition: &'a str) -> Result<Awaited<'a>, Error> {
        let st = self.lock();
        let id = resolve(&st, key)?;
        let exits = st.containers.get(&id).map_or(0, |c| c.exits);
        Ok(Awaited { id, condition, exits })
    }

    /// Blocks until the condition holds. Returns the exit code.
    pub fn wait(&self, key: &str, condition: &str) -> Result<i32, Error> {
        Ok(self.wait_while(&self.await_exit(key, condition)?, &|| true)?.unwrap_or(0))
    }

    /// [`Engine::wait`] for as long as `wanted` says so, asked every
    /// second; None once it does not. An error when the container is gone and
    /// nobody knows its exit code any more.
    pub fn wait_while(&self, awaited: &Awaited<'_>, wanted: &dyn Fn() -> bool) -> Result<Option<i32>, Error> {
        let mut st = self.lock();
        let mut asked = std::time::Instant::now();
        loop {
            match st.containers.get(&awaited.id) {
                None => {
                    let ended = st.removed.iter().rev().find(|(r, _)| *r == awaited.id);
                    let unknown = || Error::Internal(format!("container {} is gone, and its exit code is not known any more", awaited.id));
                    return ended.map(|(_, code)| Some(*code)).ok_or_else(unknown);
                }
                Some(c) => match awaited.condition {
                    "removed" => {}
                    "next-exit" if c.exits > awaited.exits => return Ok(Some(c.exit_code)),
                    "next-exit" => {}
                    // A restarting container is running to Docker, so its
                    // wait goes on until it stops or exits again.
                    _ if !c.status.running_for_docker() || c.exits > awaited.exits => return Ok(Some(c.exit_code)),
                    _ => {}
                },
            }
            st = self.changed.wait_timeout(st, Duration::from_secs(1)).unwrap_or_else(|e| e.into_inner()).0;
            // By the clock: what other containers do ends the wait above too.
            if asked.elapsed() >= Duration::from_secs(1) {
                if !wanted() {
                    return Ok(None);
                }
                asked = std::time::Instant::now();
            }
        }
    }

    /// The network that the container `spec` publishes its ports on: its
    /// first that is not internal. An internal one is cut off, so Docker
    /// publishes nothing there. None on internal ones alone, and where a
    /// container has no ports to publish ([`publishes`]).
    fn publishing_network(&self, spec: &Spec) -> Option<String> {
        if !publishes(&spec.network_mode) {
            return None;
        }
        let nets = self.lock_networks();
        spec.network_names().find_map(|name| match nets.find(name) {
            Some(n) if n.internal => None,
            Some(n) => Some(n.name.clone()),
            None => Some(name.clone()),
        })
    }

    /// `ports` as a container on `network` publishes them: a binding
    /// without an address takes the network's `host_binding_ipv4`.
    fn published_on(&self, network: &str, ports: &[super::ports::Binding]) -> Vec<super::ports::Binding> {
        let host = self.lock_networks().find(network).and_then(|n| n.host_binding().map(str::to_owned));
        ports.iter().map(|b| match &host {
            Some(ip) if b.host_ip.is_empty() => super::ports::Binding { host_ip: ip.clone(), ..b.clone() },
            _ => b.clone(),
        }).collect()
    }

    /// The endpoint of the container `id` on the extra network `extra`, as
    /// `iface`, with its addresses taken.
    fn extra_endpoint(&self, id: &str, iface: &Iface, extra: &ExtraNetwork) -> Result<ExtraEndpoint, Error> {
        let key = self.endpoint_network(id, &extra.name);
        let net = self.lock_networks().find(&key).cloned().ok_or_else(|| Error::NotFound(format!("network {key} not found")))?;
        if net.driver != "bridge" {
            return Err(Error::BadRequest(format!("only bridge networks can be connected, not {}", net.driver)));
        }
        let ip = match super::network::parse_ip(&extra.ipv4_address) {
            Some(want) => self.lock_networks().reserve(&net.name, want).map(|()| want).map_err(Error::Conflict)?,
            None => {
                let avoid = self.wanted_addresses(&net.name);
                self.lock_networks().allocate_avoiding(&net.name, &avoid).ok_or_else(|| Error::Conflict(format!("no free address left on network {}", net.name)))?
            }
        };
        let off6 = self.lock().containers.get(id).is_some_and(|c| c.spec.ipv6_disabled(&iface.name));
        let ip6 = match if off6 { Ok(None) } else { self.allocate_ip6(&net, &extra.ipv6_address) } {
            Ok(a) => a,
            Err(e) => {
                self.lock_networks().release(&net.name, ip);
                return Err(e);
            }
        };
        let names = self.lock().containers.get(id).map(|c| c.dns_names(&extra.aliases)).unwrap_or_default();
        let endpoint = Endpoint::new(interface_mac(&extra.mac_address));
        let mut opts = vec![
            format!("{}={}", ctrs_proto::net_opts::MAC, endpoint.mac),
            format!("{}={}", GW_PRIORITY, extra.gw_priority),
            format!("{}={}", NETWORK_NAME, net.name),
        ];
        if let (Some(a), Some(v)) = (ip6, &net.v6) {
            opts.push(format!("{}={}/{}", ctrs_proto::net_opts::IP6, super::network::ip6_str(a), v.prefix));
            opts.push(format!("{}={}", ctrs_proto::net_opts::GW6, super::network::ip6_str(v.gateway)));
        }
        opts.extend(bridge_opts(&net));
        opts.extend(iface.opts(extra.driver_opts.as_ref()));
        opts.extend(link_opts(given_links(extra.links.as_ref()), &extra.link_local_ips));
        if let Some(c) = self.lock().containers.get_mut(id) {
            c.endpoint_networks.insert(net.name.clone(), net.id.clone());
        }
        Ok(ExtraEndpoint { net, ip, ip6, names, opts, endpoint })
    }

    /// How a container's start finds the network `name`: by the ID its
    /// endpoint had there at the last start, else by the name.
    fn endpoint_network(&self, id: &str, name: &str) -> String {
        self.lock().containers.get(id).and_then(|c| c.endpoint_networks.get(name).cloned()).unwrap_or_else(|| name.to_owned())
    }

    /// Plugs a container in its run `run` into one more network as `iface`.
    /// Whether it is on it: not if the run was over first.
    fn attach_extra(&self, id: &str, run: u64, iface: &Iface, extra: &ExtraNetwork) -> Result<bool, Error> {
        let ep = self.extra_endpoint(id, iface, extra)?;
        let told = self.ask_running(id, |vm| {
            let attached = vm.net_attach(id, iface.slot, &ep.net.bridge, ep.ip, ep.net.prefix, ep.net.gateway, &ep.names, &ep.opts);
            // Its process, and so its namespace, went as the guest looked.
            attached.map_err(|e| if e.to_string().ends_with("(os error 2)") { io::Error::other(format!("container {id} is not running")) } else { e })
        });
        let mut renamed = false;
        let attached = matches!(told, Ok(Some(()))) && {
            let mut st = self.lock();
            let c = st.containers.get_mut(id).filter(|c| c.in_run(run));
            c.map(|c| {
                c.extra_ips.push((ep.net.name.clone(), ep.ip));
                c.extra_ip6s.extend(ep.ip6.map(|a| (ep.net.name.clone(), a)));
                c.ifaces.push(Iface { network: ep.net.name.clone(), ..iface.clone() });
                c.endpoints.insert(extra.name.clone(), ep.endpoint.clone());
                renamed = Some(&c.name) != ep.names.first();
            }).is_some()
        };
        if !attached {
            let mut nets = self.lock_networks();
            nets.release(&ep.net.name, ep.ip);
            if let Some(a) = ep.ip6 {
                nets.release6(&ep.net.name, a);
            }
        }
        told?;
        // Renamed since: as at a start.
        if renamed {
            self.tell_names(id);
        }
        Ok(attached)
    }

    /// A start that failed on an extra network's interface takes the
    /// container off that network, as Docker's does, so its next start goes
    /// without it. `fail_start` saves the record after.
    fn drop_failed_network(&self, id: &str, spec: &Spec, err: &Error) {
        let text = error_text(err);
        let failed = |slot: u32| text.contains(&format!("failed to add interface {} to sandbox", ctrs_proto::extra_veth(id, slot)));
        let Some(name) = spec.extra_networks.iter().enumerate().find(|(i, _)| failed(*i as u32 + 1)).map(|(_, x)| x.name.clone()) else { return };
        if let Some(c) = self.lock().containers.get_mut(id) {
            c.spec.extra_networks.retain(|x| x.name != name);
        }
    }

    /// The container `key` names, once no other request changes its networks
    /// and no start of it is under way.
    fn hold_networks(&self, key: &str) -> Result<NetworkHold<'_>, Error> {
        let mut st = self.lock();
        let id = resolve(&st, key)?;
        while st.networking.contains(&id) || st.containers.get(&id).is_some_and(|c| c.status == Status::Running && c.pid == 0) {
            st = self.changed.wait_timeout(st, Duration::from_secs(5)).unwrap_or_else(|e| e.into_inner()).0;
        }
        // Removed while it waited.
        let id = resolve(&st, &id)?;
        st.networking.insert(id.clone());
        Ok(NetworkHold { engine: self, id })
    }

    /// `docker network connect`, with the endpoint the request asks for
    /// (its `name` the network's own).
    pub fn connect(&self, network: &str, key: &str, endpoint: ExtraNetwork) -> Result<(), Error> {
        let held = self.hold_networks(key)?;
        let id = &held.id;
        let net = self.lock_networks().find(network).cloned().ok_or_else(|| Error::NotFound(format!("network {network} not found")))?;
        if let Some(ip) = super::network::parse_ip(&endpoint.ipv4_address) {
            net.check_static(ip).map_err(Error::BadRequest)?;
        }
        if let Some(ip) = super::network::parse_ip6(&endpoint.ipv6_address) {
            net.check_static6(ip).map_err(Error::BadRequest)?;
        }
        let extra = ExtraNetwork { name: net.name.clone(), ..endpoint };
        let publishing = || {
            let spec = self.lock().containers.get(id).map(|c| c.spec.clone());
            self.publishing_network(&spec?)
        };
        let published = publishing();
        let (iface, run) = {
            let mut st = self.lock();
            let c = st.containers.get_mut(id).ok_or_else(|| no_such_container(id))?;
            if c.spec.network_names().any(|n| *n == net.name) {
                return Err(Error::Conflict(format!("endpoint with name {} already exists in network {}", c.name, net.name)));
            }
            if matches!(c.spec.network_mode.as_str(), "host" | "none") && !c.spec.off_networks() {
                return Err(Error::BadRequest(format!("container cannot be connected to {} while on {}", net.name, c.spec.network_mode)));
            }
            if c.spec.network_mode.starts_with("container:") {
                return Err(Error::BadRequest("container sharing network namespace with another container or host cannot be connected to any other network".into()));
            }
            c.spec.extra_networks.push(extra.clone());
            let slot = (1..).find(|s| !c.ifaces.iter().any(|f| f.slot == *s)).expect("a free slot");
            let iface = Iface::named(&net.name, net.iface_prefix(), slot, &c.ifaces, extra.driver_opts.as_ref());
            (iface, (c.status == Status::Running).then_some(c.exits))
        };
        // One that ended meanwhile is on the network from its next start.
        let attached = run.map_or(Ok(false), |run| self.attach_extra(id, run, &iface, &extra));
        if attached.is_err()
            && let Some(c) = self.lock().containers.get_mut(id)
        {
            c.spec.extra_networks.retain(|x| x.name != net.name);
        }
        if let Some(c) = self.lock().containers.get_mut(id) {
            c.fill_first_network();
        }
        self.save();
        if attached? {
            if publishing() != published {
                self.republish(id);
            }
            if net.name == "bridge" {
                self.tell_links(id);
            }
            self.emit_network("connect", &net, Some(id));
        }
        Ok(())
    }

    /// Where the ports of the running container `id` are, published on
    /// `network`.
    fn published_address(&self, id: &str, network: &str) -> Option<[u8; 4]> {
        let st = self.lock();
        let c = st.containers.get(id)?;
        if c.spec.network_mode == "host" { Some([127, 0, 0, 1]) } else { c.address_on(network) }
    }

    /// Publishes a running container's ports at the address that it has now
    /// on the network they are published on, or none when it has none.
    fn republish(&self, id: &str) {
        let (old, spec, run) = {
            let mut st = self.lock();
            let Some(c) = st.containers.get_mut(id) else { return };
            (c.forwards.take(), c.spec.clone(), c.exits)
        };
        // A port that the engine picked stays the one it was.
        let had = old.as_ref().map(|fw| fw.bound.clone()).unwrap_or_default();
        // Closing listeners joins their threads: never under the lock.
        drop(old);
        let ports: Vec<_> = spec.ports.iter().cloned().map(|b| match had.iter().find(|(was, ..)| (was.container_port, &was.proto, was.host_port) == (b.container_port, &b.proto, b.host_port)) {
            Some((_, _, port)) => super::ports::Binding { host_port: *port, host_port_end: *port, ..b },
            None => b,
        }).collect();
        let Some(network) = self.publishing_network(&spec).filter(|_| !ports.is_empty()) else { return };
        let Some(ip) = self.published_address(id, &network) else { return };
        let published = self.vm().and_then(|vm| super::ports::bind(&self.published_on(&network, &ports), &[]).and_then(|bound| super::ports::serve(vm, id, bound, ip)));
        match published {
            Ok(fw) => self.hold_ports(id, run, fw),
            Err(e) => crate::diag::warn!("ports not published on the container's next network", id = &id[..12], network = network, error = e),
        }
    }

    /// `docker network disconnect`.
    pub fn disconnect(&self, network: &str, key: &str) -> Result<(), Error> {
        let held = self.hold_networks(key)?;
        let id = &held.id;
        let net = self.lock_networks().find(network).cloned().ok_or_else(|| Error::NotFound(format!("network {network} not found")))?;
        let publishing = || {
            let spec = self.lock().containers.get(id).map(|c| c.spec.clone());
            self.publishing_network(&spec?)
        };
        let published = publishing();
        let (first, plugged) = {
            let st = self.lock();
            let c = st.containers.get(id).ok_or_else(|| no_such_container(id))?;
            if c.spec.network_mode == "host" && net.name == "host" {
                return Err(Error::BadRequest("container cannot be disconnected from host network or connected to host network".into()));
            }
            if !c.spec.network_names().any(|n| *n == net.name) {
                let the = if c.status == Status::Running { "" } else { "the " };
                return Err(Error::Internal(format!("container {id} is not connected to {the}network {}", net.name)));
            }
            let first = c.spec.network_mode == net.name;
            let slot = c.ifaces.iter().find(|f| f.network == net.name).map_or(0, |f| f.slot);
            let ip = if first { c.ip } else { c.extra_ips.iter().find(|(x, _)| *x == net.name).map(|(_, ip)| *ip) };
            (first, ip.map(|ip| (slot, ip)))
        };
        // Its address is another's to take only once the interface is gone.
        if let Some((slot, ip)) = plugged {
            self.ask_running(id, |vm| vm.net_detach(id, slot, &net.bridge, ip))?;
        }
        let mut unplugged = false;
        if let Some(c) = self.lock().containers.get_mut(id) {
            // An exit meanwhile has released its addresses, and told of it.
            let (ip, ip6) = if first {
                c.leave_first_network()
            } else {
                c.spec.extra_networks.retain(|x| x.name != net.name);
                let ip = c.extra_ips.iter().position(|(x, _)| *x == net.name).map(|i| c.extra_ips.remove(i).1);
                (ip, c.extra_ip6s.iter().position(|(x, _)| *x == net.name).map(|i| c.extra_ip6s.remove(i).1))
            };
            c.endpoint_networks.remove(&net.name);
            unplugged = c.endpoints.remove(&net.name).is_some();
            c.ifaces.retain(|f| f.network != net.name);
            if let Some(ip) = ip {
                self.release_ip(&net.name, ip);
            }
            if let Some(a) = ip6 {
                self.lock_networks().release6(&net.name, a);
            }
        }
        self.save();
        if unplugged {
            if publishing() != published {
                self.republish(id);
            }
            self.emit_network("disconnect", &net, Some(id));
        }
        Ok(())
    }

    /// `docker pause` / `docker unpause`. Requests for one container take
    /// turns, so each finds it as the one before left it.
    pub fn pause(&self, key: &str, paused: bool) -> Result<(), Error> {
        let id = {
            let mut st = self.lock();
            let id = resolve(&st, key)?;
            st = self.changed.wait_while(st, |st| st.freezing.contains(&id)).unwrap_or_else(|e| e.into_inner());
            // Removed while it waited.
            let id = resolve(&st, &id)?;
            let c = st.containers.get(&id).expect("resolved");
            if paused && c.status == Status::Restarting {
                return Err(restarting(&id));
            }
            if paused && c.status != Status::Running {
                return Err(not_running(&id));
            }
            if paused && c.paused {
                return Err(Error::Conflict(format!("container {id} is already paused")));
            }
            if !paused && !c.paused {
                return Err(Error::Internal(format!("Container {id} is not paused")));
            }
            st.freezing.insert(id.clone());
            id
        };
        self.freeze(&id, paused)
    }

    /// Thaws a container the engine paused itself, an idle builder or one
    /// being committed; one that is no longer paused stays as it is.
    pub fn resume(&self, id: &str) -> Result<(), Error> {
        {
            let mut st = self.changed.wait_while(self.lock(), |st| st.freezing.contains(id)).unwrap_or_else(|e| e.into_inner());
            if !st.containers.get(id).is_some_and(|c| c.paused) {
                return Ok(());
            }
            st.freezing.insert(id.to_owned());
        }
        self.freeze(id, false)
    }

    /// Does it for a container that the caller put in `freezing`.
    fn freeze(&self, id: &str, paused: bool) -> Result<(), Error> {
        let done = self.set_frozen(id, paused);
        self.lock().freezing.remove(id);
        self.changed.notify_all();
        done
    }

    fn set_frozen(&self, id: &str, paused: bool) -> Result<(), Error> {
        let id = id.to_owned();
        self.ask_running(&id, |vm| vm.freeze(&id, paused))?.ok_or_else(|| not_running(&id))?;
        {
            let mut st = self.lock();
            if let Some(c) = st.containers.get_mut(&id).filter(|c| c.status == Status::Running) {
                c.paused = paused;
                if is_builder(c) {
                    super::builder::invalidate_readiness();
                }
            }
            // Docker probes only running, unpaused containers. Its monitor
            // ends before a probe can be refused for the pause.
            if let Some(h) = st.health.get_mut(&id).filter(|_| paused) {
                close_monitor(h);
            }
        }
        if paused {
            self.changed.notify_all();
        } else {
            self.health_resume(&id);
        }
        self.emit_container(if paused { "pause" } else { "unpause" }, &id, &[]);
        Ok(())
    }

    /// `docker update`: `change` makes the new limits, and the restart
    /// policy if that is to change too, from the container's own; they hold
    /// now, and at every later start. A change the running container refuses
    /// changes nothing, as with Docker.
    pub fn update(&self, key: &str, change: impl FnOnce(&Container) -> Result<(Limits, Option<RestartPolicy>), Error>) -> Result<(), Error> {
        let id = self.resolve(key)?;
        let mut st = self.changed.wait_while(self.lock(), |st| st.updating.contains(&id)).unwrap_or_else(|e| e.into_inner());
        st.updating.insert(id.clone());
        drop(st);
        let updated = self.update_alone(&id, change);
        self.lock().updating.remove(&id);
        self.changed.notify_all();
        updated?;
        self.emit_container("update", &id, &[]);
        Ok(())
    }

    fn update_alone(&self, id: &str, change: impl FnOnce(&Container) -> Result<(Limits, Option<RestartPolicy>), Error>) -> Result<(), Error> {
        // The container's own first: a start from here on takes them.
        let (limits, before) = {
            let mut st = self.lock();
            let c = st.containers.get_mut(id).ok_or_else(|| no_such_container(id))?;
            let (limits, restart) = change(c)?;
            let before = (std::mem::replace(&mut c.spec.limits, limits.clone()), restart.map(|r| std::mem::replace(&mut c.spec.restart, r)));
            (limits, before)
        };
        if let Err(e) = self.ask_running(id, |vm| vm.update(id, limits.wire())) {
            let (old, restart) = before;
            if let Some(c) = self.lock().containers.get_mut(id) {
                c.spec.limits = old.clone();
                if let Some(r) = restart {
                    c.spec.restart = r;
                }
            }
            // Whatever else was saved meanwhile took the refused ones along.
            self.save();
            // The guest sets one limit after the other: those it had set
            // before the one it refused go back too.
            let _ = self.ask_running(id, |vm| vm.update(id, old.wire()));
            return Err(match e {
                Error::Io(e) => Error::Internal(format!("Cannot update container {id}: {e}")),
                e => e,
            });
        }
        self.save();
        Ok(())
    }

    /// Whether the container has a network of its own, or of the container
    /// it joined, rather than the host's or none.
    pub fn own_network(&self, id: &str) -> bool {
        let st = self.lock();
        let mut c = st.containers.get(id);
        for _ in 0..st.containers.len() {
            match c.map(|c| c.spec.network_mode.as_str()) {
                None | Some("host" | "none") => return false,
                Some(mode) => match mode.strip_prefix("container:") {
                    Some(target) => c = resolve(&st, target).ok().and_then(|id| st.containers.get(&id)),
                    None => return true,
                },
            }
        }
        false
    }

    /// One `docker stats` sample; none while the container is not running.
    pub fn stats(&self, key: &str) -> Result<(String, String, Option<ctrs_proto::ContainerStats>), Error> {
        let id = self.resolve(key)?;
        let name = self.lock().containers.get(&id).map(|c| c.name.clone()).unwrap_or_default();
        let sample = self.ask_running(&id, |vm| vm.container_stats(&id))?;
        Ok((id, name, sample))
    }

    /// `docker top`: the titles, then one process each, from `ps` run with
    /// `ps_args` in the guest, and moby's `top` event.
    pub fn top(&self, key: &str, ps_args: &[String]) -> Result<Vec<String>, Error> {
        let id = self.resolve(key)?;
        if self.lock().containers.get(&id).is_some_and(|c| c.status == Status::Restarting) {
            return Err(restarting(&id));
        }
        let lines = self.ask_running(&id, |vm| vm.top(&id, ps_args))?.ok_or_else(|| not_running(&id))?;
        self.emit_container("top", &id, &[]);
        Ok(lines)
    }

    /// ctrs's own: the TCP ports a running container listens on, split into
    /// those a published port would reach and those it would not.
    pub fn listening(&self, key: &str) -> Result<(Vec<u16>, Vec<u16>), Error> {
        let id = self.resolve(key)?;
        let lines = self.ask_running(&id, |vm| vm.listening(&id))?.ok_or_else(|| Error::Conflict(format!("Container {} is not running", &id[..12])))?;
        let Some(spec) = self.lock().containers.get(&id).map(|c| c.spec.clone()) else { return Err(no_such_container(&id)) };
        let mode = spec.network_mode.as_str();
        let (reach, local) = super::ports::listening(&lines, mode == "host");
        // With no network at all (or another container's, or internal ones
        // alone), nothing can be published.
        if mode == "none" || mode.starts_with("container:") || (publishes(mode) && self.publishing_network(&spec).is_none()) {
            return Ok((Vec::new(), [reach, local].concat()));
        }
        Ok((reach, local))
    }

    /// `docker rename`.
    /// ctrs's own: new published ports for a container. A running one keeps
    /// running: its ports are relays on the Mac, so only they are replaced.
    /// If the new ones cannot be bound, the old ones are put back.
    pub fn set_ports(&self, key: &str, ports: Vec<super::ports::Binding>) -> Result<(), Error> {
        let (id, old_ports, old_declared, old_fw, spec, run) = {
            let mut st = self.lock();
            let id = resolve(&st, key)?;
            let c = st.containers.get_mut(&id).expect("resolved");
            if self.publishing_network(&c.spec).is_none() && !ports.is_empty() {
                return Err(Error::BadRequest(format!("a container with --network {} cannot publish ports", c.spec.network_mode)));
            }
            if c.spec.network_mode.starts_with("container:") && !ports.is_empty() {
                return Err(Error::BadRequest("conflicting options: port publishing and the container type network mode".into()));
            }
            let old = std::mem::replace(&mut c.spec.ports, ports.clone());
            let old_declared = std::mem::replace(&mut c.spec.declared.port_bindings, Declared::port_bindings_of(&ports));
            (id, old, old_declared, c.forwards.take(), (c.status == Status::Running).then(|| c.spec.clone()), c.exits)
        };
        // Closing listeners joins their threads: never under the lock.
        drop(old_fw);
        if let Some(network) = spec.and_then(|spec| self.publishing_network(&spec)).filter(|_| !ports.is_empty()) {
            let vm = self.vm()?;
            let target = self.published_address(&id, &network).unwrap_or([127, 0, 0, 1]);
            let publish = |ports: &[super::ports::Binding]| super::ports::bind(&self.published_on(&network, ports), &[]).and_then(|bound| super::ports::serve(vm.clone(), &id, bound, target));
            match publish(&ports) {
                Ok(fw) => self.hold_ports(&id, run, fw),
                Err(e) => {
                    crate::diag::warn!("new ports not published; the old ones are kept", id = &id[..12], error = e);
                    let back = publish(&old_ports).ok();
                    if let Some(c) = self.lock().containers.get_mut(&id) {
                        c.spec.ports = old_ports;
                        c.spec.declared.port_bindings = old_declared;
                    }
                    if let Some(back) = back {
                        self.hold_ports(&id, run, back);
                    }
                    return Err(Error::Conflict(e.to_string()));
                }
            }
        }
        self.save();
        self.emit_container("update", &id, &[]);
        Ok(())
    }

    /// ctrs's own: a container's environment. Takes effect at its next start;
    /// says whether it is running now, so the caller can restart it.
    pub fn set_env(&self, key: &str, env: Vec<String>) -> Result<bool, Error> {
        let (id, running) = {
            let mut st = self.lock();
            let id = resolve(&st, key)?;
            let c = st.containers.get_mut(&id).expect("resolved");
            c.spec.env = env;
            let running = c.status == Status::Running;
            (id, running)
        };
        self.save();
        self.emit_container("update", &id, &[]);
        Ok(running)
    }

    /// `docker rename`, checked in moby's order: both names given, the
    /// container, a new name, then the name's form and its holder.
    pub fn rename(&self, key: &str, new: &str) -> Result<(), Error> {
        if key.is_empty() || new.is_empty() {
            return Err(Error::BadRequest("Neither old nor new names may be empty".into()));
        }
        let new = new.strip_prefix('/').unwrap_or(new);
        let (id, old) = {
            let mut st = self.lock();
            let id = resolve(&st, key)?;
            if st.containers.get(&id).is_some_and(|c| c.name == new) {
                return Err(Error::BadRequest("Renaming a container with the same name as its current name".into()));
            }
            if !valid_container_name(new) {
                return Err(Error::BadRequest(format!("Invalid container name (/{new}), only [a-zA-Z0-9][a-zA-Z0-9_.-] are allowed")).wrapped("Error when allocating new name"));
            }
            if let Some(holder) = st.holder(new).filter(|holder| *holder != id) {
                return Err(name_conflict(new, holder).wrapped("Error when allocating new name"));
            }
            let c = st.containers.get_mut(&id).expect("resolved");
            let old = std::mem::replace(&mut c.name, new.to_owned());
            st.renaming.insert(old.clone(), id.clone());
            (id, old)
        };
        let saved = self.try_save();
        {
            let mut st = self.lock();
            st.renaming.remove(&old);
            if saved.is_err() && let Some(c) = st.containers.get_mut(&id).filter(|c| c.name == new) {
                c.name.clone_from(&old);
            }
        }
        saved.map_err(|e| Error::from(e).wrapped("saving the new name failed"))?;
        self.tell_names(&id);
        self.emit_container("rename", &id, &[("oldName", format!("/{old}"))]);
        Ok(())
    }

    /// Has the DNS of its networks answer by a running container's names as
    /// they are now.
    fn tell_names(&self, id: &str) {
        let Some(vm) = self.awake() else { return };
        let _naming = self.naming.lock().unwrap_or_else(|e| e.into_inner());
        let endpoints: Vec<(String, [u8; 4], Vec<String>)> = {
            let st = self.lock();
            // One that is starting is told once it has, by its start.
            let Some(c) = st.containers.get(id).filter(|c| c.status == Status::Running && c.pid != 0) else { return };
            let main = c.ip.map(|ip| (c.spec.network_mode.clone(), ip, c.dns_names(&c.spec.aliases)));
            let extra = c.extra_ips.iter().map(|(net, ip)| {
                let aliases = c.spec.extra_networks.iter().find(|x| x.name == *net).map_or(&[][..], |x| &x.aliases);
                (net.clone(), *ip, c.dns_names(aliases))
            });
            main.into_iter().chain(extra).collect()
        };
        for (net, ip, names) in endpoints {
            let bridge = self.lock_networks().find(&net).filter(|n| !n.builtin()).map(|n| n.bridge.clone());
            if let Some(bridge) = bridge
                && let Err(e) = vm.names(id, &bridge, ip, &names)
            {
                crate::diag::warn!("a container's new name is not in its network's DNS", id = &id[..12], network = net, error = e);
            }
        }
    }

    /// Pauses an idle BuildKit container, and resumes it at once if an exec
    /// started in it meanwhile: exec_start marks its exec running before it
    /// looks for the pause, so one of the two sees the other.
    pub fn pause_idle_builder(&self, id: &str) -> Result<(), Error> {
        self.pause(id, true)?;
        if self.running_execs(id) > 0 {
            self.resume(id)?;
            return Err(Error::Conflict("an exec started in it".into()));
        }
        Ok(())
    }

    /// Whether a container is frozen.
    pub fn is_paused(&self, id: &str) -> bool {
        self.lock().containers.get(id).is_some_and(|c| c.paused)
    }

    /// `docker restart`: [`Engine::stop`], if it runs, and a start.
    pub fn restart(&self, key: &str, timeout: Duration, signal: Option<u32>) -> Result<(), Error> {
        let id = self.resolve(key)?;
        let under_way = self.outlast_stops(&id)?;
        self.stop_run(&id, timeout, signal).map_err(|e| e.wrapped(&format!("Cannot restart container {key}")))?;
        let started = self.start(&id);
        match &started {
            Ok(()) => self.emit_container("restart", &id, &[]),
            // Docker's code for a `docker run --rm` that waits.
            Err(_) => {
                if let Some(c) = self.lock().containers.get_mut(&id).filter(|c| c.spec.auto_remove && c.status == Status::Exited && c.exit_code == 0) {
                    c.exit_code = 128;
                }
            }
        }
        drop(under_way);
        started
    }

    /// Removes a `--rm` container as its exit would have, once that has been
    /// told and no restart of it is under way. `done` says which of them is.
    fn remove_if_over(&self, id: &str, done: impl FnOnce(&mut Container)) {
        let mut st = self.lock();
        let Some(c) = st.containers.get_mut(id) else { return };
        done(c);
        if !c.spec.auto_remove || c.status != Status::Exited || c.restarts + c.exits_untold > 0 {
            return;
        }
        let Some(c) = st.containers.remove(id) else { return };
        note_removed(&mut st, id, c.exit_code);
        drop(st);
        let (events, log) = self.gone_with_exit(c);
        self.emit_after_start(id, events);
        lock_log(&log).remove();
        self.changed.notify_all();
    }

    /// What goes with a `--rm` container that has left the list: its files
    /// and its anonymous volumes. The events that say so, and its log.
    fn gone_with_exit(&self, c: Container) -> (Vec<PendingEvent>, Arc<Mutex<super::logfile::Log>>) {
        // Those of a run that no restart kept are gone already.
        if let (true, Some(vm)) = (c.guest_keeps, self.awake()) {
            let _ = vm.remove(&c.id);
        }
        self.layers_let_go(&layers_of(&c).map(str::to_owned).collect::<Vec<_>>());
        // The volumes come before the container, as Docker's order is.
        let mut events: Vec<PendingEvent> = self.forget_volumes(&c.spec.anon_volumes).iter().map(|v| PendingEvent::volume_destroy(v)).collect();
        events.push(PendingEvent::container("destroy", &c.id, &c.spec.image, container_attrs(&c), &[]));
        (events, c.log)
    }

    /// Waits while a `docker restart` has ended the container `id` and not
    /// begun to start it: to a client that inspects it then, it runs, as in
    /// Docker, whose restart holds the container from its exit on. By that
    /// Compose knows the exit of a restart from one that is the end.
    pub fn outlast_restart(&self, id: &str) {
        let between = |st: &mut State| st.containers.get(id).is_some_and(|c| c.restarts > 0 && c.status == Status::Exited);
        drop(self.changed.wait_timeout_while(self.lock(), Duration::from_secs(10), between).unwrap_or_else(|e| e.into_inner()));
    }

    /// Has a `--rm` container stay when it exits, until the returned
    /// restart is done.
    fn outlast_stops(&self, id: &str) -> Result<Restart<'_>, Error> {
        let gone = || Error::NotFound(format!("No such container: {id}"));
        loop {
            let run = {
                let mut st = self.lock();
                let c = st.containers.get_mut(id).ok_or_else(gone)?;
                if c.guest_keeps || c.status != Status::Running {
                    c.restarts += 1;
                    return Ok(Restart { engine: self, id: id.to_owned() });
                }
                c.exits
            };
            // The guest first: once the exit is on its way, the files are gone.
            let kept = self.ask_running(id, |vm| vm.keep(id)).map_err(|e| e.wrapped(&format!("Cannot restart container {id}")))?.is_some();
            let mut st = self.lock();
            match st.containers.get_mut(id) {
                Some(c) => c.guest_keeps |= kept && c.exits == run,
                None => {
                    drop(st);
                    // It ended by itself just then.
                    if let (true, Some(vm)) = (kept, self.awake()) {
                        let _ = vm.remove(id);
                    }
                    return Err(gone());
                }
            }
        }
    }

    /// Sends `signal`, else the container's stop signal, then SIGKILL once
    /// `timeout` passes without an exit.
    pub fn stop(&self, key: &str, timeout: Duration, signal: Option<u32>) -> Result<(), Error> {
        self.stop_run(&self.resolve(key)?, timeout, signal).map_err(|e| e.wrapped(&format!("cannot stop container: {key}")))
    }

    fn stop_run(&self, id: &str, timeout: Duration, signal: Option<u32>) -> Result<(), Error> {
        self.thaw_for_signal(id);
        if self.mark_stopped(id) {
            self.emit_container("stop", id, &[]);
            return Ok(());
        }
        let Some(run) = self.run_once_started(id) else { return Ok(()) };
        let sig = signal.or_else(|| self.lock().containers.get(id).and_then(|c| c.spec.stop_signal)).unwrap_or(libc::SIGTERM as u32);
        self.signal_run(id, run, sig)?;
        if !self.wait_run_end(id, run, Some(timeout)) && self.signal_run(id, run, libc::SIGKILL as u32)? {
            self.abandon_output(id);
        }
        self.wait_recorded(id, run)?;
        self.emit_container("stop", id, &[]);
        Ok(())
    }

    /// Sends `signal` to the container's process if it is still in its run
    /// `run`; whether it was. The guest knows a container by its id alone, so
    /// of two restarts at once, one's late SIGKILL ended what the other had
    /// just started, and the container stayed down with both answered as done.
    fn signal_run(&self, id: &str, run: u64, signal: u32) -> Result<bool, Error> {
        {
            let mut st = self.lock();
            if !st.containers.get(id).is_some_and(|c| c.in_run(run)) {
                return Ok(false);
            }
            *st.signals.entry(id.to_owned()).or_default() += 1;
        }
        self.emit_container("kill", id, &[("signal", signal.to_string())]);
        let sent = self.vm().and_then(|vm| vm.kill(id, signal));
        let mut st = self.lock();
        if let Some(n) = st.signals.get_mut(id) {
            *n -= 1;
            if *n == 0 {
                st.signals.remove(id);
            }
        }
        drop(st);
        self.changed.notify_all();
        sent?;
        Ok(true)
    }

    /// Waits until `run` of the container has ended, for `timeout` at most;
    /// whether it has. It may be started again right after, by a restart at
    /// the same time: that is another run.
    fn wait_run_end(&self, id: &str, run: u64, timeout: Option<Duration>) -> bool {
        let deadline = timeout.map(|t| std::time::Instant::now() + t);
        let mut st = self.lock();
        while st.containers.get(id).is_some_and(|c| c.in_run(run)) {
            let left = deadline.map_or(Duration::from_secs(5), |d| d.saturating_duration_since(std::time::Instant::now()));
            if left.is_zero() {
                return false;
            }
            st = self.changed.wait_timeout(st, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        true
    }

    /// Like Docker: a stop or a SIGKILL returns only once the exit is
    /// recorded, so an immediate inspect, start or rm sees the container
    /// stopped, and so does the engine after a power cut. A process that
    /// waits for a disk or a network folder can outlast SIGKILL: an error,
    /// after as long as Docker takes.
    fn wait_recorded(&self, id: &str, run: u64) -> Result<(), Error> {
        let ended = self.wait_run_end(id, run, Some(Duration::from_secs(12)));
        self.save();
        if ended { Ok(()) } else { Err(Error::Internal("tried to kill container, but did not receive an exit event".into())) }
    }

    /// The container, and with it its execs, was killed or removed, or the
    /// daemon is shutting down: readers without room hold up their output,
    /// and so its exit, for at most `output::GRACE` more. A stop's own
    /// signal does not do this, as the process may run on until its
    /// timeout; once it is reaped, the idle rule applies.
    fn abandon_output(&self, id: &str) {
        let at = std::time::Instant::now() + output::GRACE;
        let mut st = self.lock();
        if let Some(c) = st.containers.get_mut(id) {
            c.attached.abandon(at);
        }
        for e in st.execs.values_mut().filter(|e| e.container_id == id) {
            e.attached.abandon(at);
        }
    }

    /// A frozen process cannot handle a signal; Docker thaws it first.
    fn thaw_for_signal(&self, id: &str) {
        if self.is_paused(id)
            && let Ok(vm) = self.vm()
                && vm.freeze(id, false).is_ok() {
                    if let Some(c) = self.lock().containers.get_mut(id) {
                        c.paused = false;
                    }
                    self.health_resume(id);
                }
    }

    pub fn kill(&self, key: &str, signal: u32) -> Result<(), Error> {
        let id = self.resolve(key)?;
        self.thaw_for_signal(&id);
        // moby's killWithSignal: the restart policy is called off by
        // SIGKILL, or by a container's own stop signal (any signal, when it
        // has none). A restarting container has no process to signal.
        let (restarting, stop_signal) = self.lock().containers.get(&id).map(|c| (c.status == Status::Restarting, c.spec.stop_signal)).unwrap_or_default();
        let calls_off = signal == libc::SIGKILL as u32 || stop_signal.is_none_or(|s| s == signal);
        if restarting {
            if calls_off {
                self.mark_stopped(&id);
            }
            return Ok(());
        }
        let run = self.run_once_started(&id).ok_or_else(|| not_running(&id))?;
        if calls_off {
            self.mark_stopped(&id);
        }
        if !self.signal_run(&id, run, signal)? {
            return Err(not_running(&id));
        }
        if signal == libc::SIGKILL as u32 {
            self.abandon_output(&id);
            self.wait_recorded(&id, run)?;
        }
        Ok(())
    }

    /// `docker rm`; a refusal names the container as the client did. The
    /// container and the volumes the guest was told to delete, for
    /// [`Engine::wait_deleted`].
    pub fn remove(&self, key: &str, force: bool, with_volumes: bool) -> Result<Vec<String>, Error> {
        let id = self.resolve(key)?;
        // Again if it was started since it was last seen stopped: what runs
        // is removed only by force, and never left without its record.
        let mut st = loop {
            let (restarting, paused) = self.lock().containers.get(&id).map(|c| (c.status == Status::Restarting, c.paused)).unwrap_or_default();
            if restarting {
                if !force {
                    return Err(Error::Conflict(format!("cannot remove container \"{key}\": container is restarting: stop the container before removing or force remove")));
                }
                self.mark_stopped(&id);
            }
            if self.is_running(&id) {
                if !force && paused {
                    return Err(Error::Conflict(format!("cannot remove container \"{key}\": container is paused and must be unpaused first")));
                }
                if !force {
                    return Err(Error::Conflict(format!("cannot remove container \"{key}\": container is running: stop the container before removing or force remove")));
                }
                self.mark_stopped(&id);
                if let Some(run) = self.run_once_started(&id)
                    && self.signal_run(&id, run, libc::SIGKILL as u32)?
                {
                    self.abandon_output(&id);
                    self.wait_recorded(&id, run).map_err(|e| e.wrapped(&format!("cannot remove container \"{key}\": could not kill")))?;
                }
            }
            let st = self.lock();
            if !st.containers.get(&id).is_some_and(|c| c.status.running_for_docker()) {
                break st;
            }
        };
        let actor = st.containers.get(&id).map(|c| (c.spec.image.clone(), container_attrs(c)));
        let removed = st.containers.remove(&id);
        // A `--rm` container went with its exit, which has noted its code.
        if let Some(c) = &removed {
            note_removed(&mut st, &id, c.exit_code);
        }
        st.execs.retain(|_, e| e.container_id != id);
        drop(st);
        self.changed.notify_all();
        let mut gone = vec![id.clone()];
        if let Some(c) = &removed {
            lock_log(&c.log).remove();
            // Before the container's own destroy, as Docker's order is.
            if with_volumes {
                self.volumes_delete(&c.spec.anon_volumes);
                gone.extend_from_slice(&c.spec.anon_volumes);
            }
        }
        if let Some((image, attrs)) = actor {
            self.emit_container_with("destroy", &id, &image, attrs, &[]);
        }
        let let_go: Vec<String> = removed.iter().flat_map(layers_of).map(str::to_owned).collect();
        if removed.is_some_and(|c| !c.spec.auto_remove) {
            self.save();
        }
        // Its writable layer is still on the guest's disk.
        self.vm()?.remove(&id)?;
        self.layers_let_go(&let_go);
        Ok(gone)
    }

    /// Returns once the files of the removed containers and volumes `names`
    /// are deleted and their space is free, or can't be. For a request's own
    /// thread, with nothing held. The guest's end is one too: the next one
    /// deletes what is left.
    pub fn wait_deleted(&self, names: &[String]) {
        // As many names as fit a frame, whatever they are.
        for names in names.chunks(1000) {
            let Some(asked) = self.awake().map(|vm| vm.deleted(names)) else { return };
            // The VM is not held here: one that goes to sleep ends the wait.
            match asked.and_then(|answer| answer.map_or(Ok(()), |mut a| a.reply())) {
                Err(e) if e.kind() == io::ErrorKind::Other => crate::diag::warn!("not all files of a removed container or volume may be deleted", error = e),
                _ => {}
            }
        }
    }

    fn lock_volumes(&self) -> MutexGuard<'_, super::volumes::Volumes> {
        self.volumes.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Records a volume (creating it if needed). Its directory appears in
    /// the guest on first use.
    pub fn volume_ensure(&self, name: &str, labels: serde_json::Value, anonymous: bool) -> Result<super::volumes::Volume, Error> {
        self.volume_recorded(name, &labels, anonymous, None)
    }

    /// [`Engine::volume_ensure`] with the local driver's options, which a
    /// new volume keeps (an existing one keeps its own).
    pub fn volume_ensure_with(&self, name: &str, labels: serde_json::Value, options: Option<std::collections::BTreeMap<String, String>>) -> Result<super::volumes::Volume, Error> {
        self.volume_recorded(name, &labels, false, options.as_ref())
    }

    /// The volume `name`, made if it isn't there, once it is on record.
    /// Volumes made at the same time share the wait for the disk, and nobody
    /// else waits for it.
    fn volume_recorded(&self, name: &str, labels: &serde_json::Value, anonymous: bool, options: Option<&std::collections::BTreeMap<String, String>>) -> Result<super::volumes::Volume, Error> {
        loop {
            let (v, new) = self.lock_volumes().ensure(name, labels, anonymous, options)?;
            if v.recorded {
                return Ok(v);
            }
            // Made here, or by another request that waits for the disk too.
            let written = self.volume_records.write(false, || self.lock_volumes().json());
            let kept = self.lock_volumes().written(&v, written.is_ok());
            if let (Err(e), false) = (written, kept) {
                self.write_volumes();
                return Err(Error::from(e).wrapped("saving the volume failed"));
            }
            // It is gone when another request for it could not record it, or
            // when it was removed at once. Then it is made again, whichever
            // request made it first.
            if kept {
                if new {
                    self.emit_volume("create", name);
                }
                return Ok(v);
            }
        }
    }

    /// Has the file follow the list after something left it that could not be
    /// recorded: another request's write may have had it in the meantime.
    /// Nothing is written when none did.
    fn write_volumes(&self) {
        recorded("volumes", self.volume_records.write(true, || self.lock_volumes().json()));
    }

    /// The same for networks.
    fn write_networks(&self) {
        recorded("networks", self.network_records.write(true, || self.lock_networks().json()));
    }

    /// Containers using a volume, by ID.
    pub fn volume_users(&self, name: &str) -> Vec<String> {
        self.each(|c| (c.spec.volumes.iter().chain(&c.spec.anon_volumes).any(|v| v == name)).then(|| c.id.clone()))
    }

    pub fn volume_list(&self) -> Vec<super::volumes::Volume> {
        self.lock_volumes().all().to_vec()
    }

    pub fn volume_get(&self, name: &str) -> Option<super::volumes::Volume> {
        self.lock_volumes().get(name).cloned()
    }

    /// Docker's volume removal: a volume in use stays, `force` or not;
    /// `force` only forgives one that is not there.
    pub fn volume_remove(&self, name: &str, force: bool) -> Result<(), Error> {
        if self.volume_get(name).is_none() {
            if force {
                return Ok(());
            }
            return Err(Error::NotFound(format!("get {name}: no such volume")));
        }
        let users = self.volume_users(name);
        if !users.is_empty() {
            return Err(Error::Conflict(format!("remove {name}: volume is in use - [{}]", users.join(", "))));
        }
        self.volumes_delete(&[name.to_owned()]);
        if self.volume_get(name).is_some() {
            return Err(Error::Conflict(format!("remove {name}: volume is in use by a container being created")));
        }
        Ok(())
    }

    /// Volumes to keep for a container until its record names them.
    pub fn claim_volumes(&self) -> VolumeClaims<'_> {
        VolumeClaims { engine: self, names: Vec::new(), made: Vec::new() }
    }

    /// [`Engine::forget_volumes`], with their `destroy` events.
    pub fn volumes_delete(&self, names: &[String]) -> Vec<String> {
        let gone = self.forget_volumes(names);
        gone.iter().for_each(|name| self.emit_volume("destroy", name));
        gone
    }

    /// Forgets volumes and has the guest delete their data. Returns those it
    /// forgot: not one that isn't there, or that a container uses or is about
    /// to ([`VolumeClaims`]). A removed container's anonymous volume can be
    /// another's too (`--volumes-from`), and stays then, as Docker's does.
    /// Data that stays is logged and reported ([`Engine::left_behind`]), now
    /// or when the guest answers.
    fn forget_volumes(&self, names: &[String]) -> Vec<String> {
        if names.is_empty() {
            return Vec::new();
        }
        let gone: Vec<String> = {
            let mut file = self.volume_records.hold();
            let mut left = self.lock_left_behind();
            let mut volumes = self.lock_volumes();
            let unused: Vec<&str> = names.iter().map(String::as_str).filter(|n| self.volume_users(n).is_empty()).collect();
            let gone = volumes.forget(&unused);
            if !gone.is_empty() {
                // With the list locked: a volume made again under the name
                // must not come before its data is deleted.
                recorded("volumes", file.write(true, || volumes.json()));
            }
            gone.iter().for_each(|name| left.deleting(name));
            gone.into_iter().map(str::to_owned).collect()
        };
        gone.iter().for_each(|name| self.delete_volume_data(name));
        gone
    }

    fn delete_volume_data(&self, name: &str) {
        match self.vm().and_then(|vm| Ok((vm.remove_volume(name)?, vm.measuring()))) {
            // An `Event::VolumeRemoved` says how it ended.
            Ok((true, _)) => {}
            // An older agent never does; the next measurement shows what it left.
            Ok((false, measuring)) => self.lock_left_behind().deleted(name, None, measuring),
            Err(e) => self.volume_data_kept(name, name, &e.to_string(), false),
        }
    }

    /// The deletion of a removed volume failed, or nobody can say it didn't:
    /// what is left is the volume `left`.
    fn volume_data_kept(&self, name: &str, left: &str, error: &str, measuring: bool) {
        crate::diag::warn!("a removed volume's data may be left behind", volume = name, left = left, error = error);
        self.lock_left_behind().deleted(name, Some(left), measuring);
    }

    fn lock_left_behind(&self) -> MutexGuard<'_, super::volumes::LeftBehind> {
        self.left_behind.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The volume data in the guest that no volume has, as far as the engine
    /// knows ([`super::volumes::LeftBehind::report`]). Asks the guest nothing.
    pub fn left_behind(&self) -> (Vec<(String, Option<u64>)>, bool) {
        self.lock_left_behind().report(&self.lock_volumes())
    }

    /// Refuses work that makes the VM write while the Mac's disk is short of
    /// space (CTRS-249, CTRS-255): once its writes wait, so does whatever the
    /// guest agent does on the data disk, and its one request loop answers
    /// nothing else. A container start, a user's exec, a pull and a build
    /// each call this before they ask the VM for anything.
    pub fn check_mac_space(&self) -> io::Result<()> {
        crate::data_disk::check_writable(self.store.root())
    }

    /// `docker exec` step one: record what to run.
    pub fn exec_create(&self, key: &str, config: ExecConfig) -> Result<String, Error> {
        let mut st = self.lock();
        let container_id = resolve(&st, key)?;
        execs_allowed(st.containers.get(&container_id).expect("resolved"))?;
        // A paused BuildKit container is only idle: the exec resumes it. If the
        // idle pause comes back before the exec starts, exec_start resumes it.
        let builder = st.containers.get(&container_id).is_some_and(|c| c.paused && is_builder(c));
        if builder {
            drop(st);
            self.resume(&container_id)?;
            st = self.lock();
        }
        if config.argv.is_empty() {
            return Err(Error::BadRequest("no exec command specified".into()));
        }
        // The engine's own execs (the builder's, the health checks') are not refused.
        if !config.internal {
            drop(st);
            self.check_mac_space().map_err(Error::Io)?;
            st = self.lock();
        }
        // Stopped or removed meanwhile: an exec of none would stay for good.
        execs_allowed(st.containers.get(&container_id).ok_or_else(|| no_such_container(&container_id))?)?;
        let id = random_hex(32);
        let cmd = exec_command(&config.argv);
        let internal = config.internal;
        let now = std::time::Instant::now();
        st.execs.retain(|_, e| e.kept(now));
        st.execs.insert(id.clone(), Exec { id: id.clone(), container_id: container_id.clone(), config, running: false, exit_code: None, pid: 0, attached: Attached::default(), ended: None });
        drop(st);
        if !internal {
            self.emit_container(&format!("exec_create: {cmd}"), &container_id, &[("execID", id.clone())]);
        }
        Ok(id)
    }

    /// `docker exec` step two: start it. Output arrives on the receiver
    /// until the process exits.
    pub fn exec_start(&self, exec_id: &str, reader: Reader) -> Result<(bool, Output), Error> {
        let rx;
        let exec_security;
        let (container_id, config, env) = {
            let mut st = self.lock();
            let st = &mut *st;
            let e = st.execs.get_mut(exec_id).ok_or_else(|| Error::NotFound(format!("No such exec instance: {exec_id}")))?;
            // The container may have been stopped or paused since the exec
            // was made; frozen, the program would hang.
            execs_allowed(st.containers.get(&e.container_id).ok_or_else(|| no_such_container(&e.container_id))?)?;
            if e.exit_code.is_some() {
                return Err(Error::Conflict(format!("exec command {exec_id} has already run")));
            }
            if e.running {
                return Err(Error::Conflict(format!("exec command {exec_id} is already running")));
            }
            e.running = true;
            // Subscribe before the process exists, so no output is missed.
            rx = e.attached.subscribe(reader);
            let (container_id, config) = (e.container_id.clone(), e.config.clone());
            let (security, caps) = st.containers.get(&container_id).map(|c| (c.spec.security_flags().unwrap_or_default() & !run_flags::READONLY_ROOTFS, c.spec.caps)).unwrap_or_default();
            // Execs get the container's ulimits and groups, as with runc.
            let mut opts = st.containers.get(&container_id).map(|c| c.spec.guest_opts().unwrap_or_default()).unwrap_or_default();
            if let (true, Some(size)) = (config.tty, config.console_size) {
                opts.push(super::hostopts::console_line(size));
            }
            exec_security = (security, caps, opts);
            let env = st.containers.get(&container_id).map(|c| replace_or_append(daemon_environment(&c.spec.env, &configured_hostname(&st, c), config.tty), &config.env)).unwrap_or_default();
            (container_id, config, env)
        };
        // Paused by the idle watch since the exec was made: started frozen, it
        // would hang. Marked running first, so pause_idle_builder sees it if
        // it pauses after this look.
        if self.lock().containers.get(&container_id).is_some_and(|c| c.paused && is_builder(c))
            && let Err(e) = self.resume(&container_id)
        {
            crate::diag::warn!("BuildKit container not resumed for an exec", error = format!("{e:?}"));
        }
        let mut flags = 0;
        if config.tty {
            flags |= run_flags::TTY;
        }
        if config.stdin {
            flags |= run_flags::STDIN;
        }
        if config.privileged {
            flags |= run_flags::PRIVILEGED;
        }
        flags |= exec_security.0;
        if !config.internal {
            self.emit_container(&format!("exec_start: {}", exec_command(&config.argv)), &container_id, &[("execID", exec_id.to_owned())]);
        }
        // The guest runs an exec only in a container that has started.
        self.run_once_started(&container_id);
        // An exec created before the Mac filled is refused too.
        let started = match if config.internal { Ok(()) } else { self.check_mac_space() } {
            Ok(()) => self.vm()?.exec(&container_id, exec_id, &config.argv, &env, &config.cwd, &config.user, flags, exec_security.1, &exec_security.2),
            Err(e) => Err(e),
        };
        if let Ok(pid) = started
            && let Some(x) = self.lock().execs.get_mut(exec_id).filter(|x| x.exit_code.is_none()) {
                x.pid = pid;
            }
        if let Err(e) = started {
            let code = start_exit_code(&e.to_string());
            let mut st = self.lock();
            // Paused after the look above: as if that had seen it, so the
            // exec can still be started once the container goes on.
            if e.to_string().ends_with(ctrs_proto::PAUSED) {
                if let Some(x) = st.execs.get_mut(exec_id) {
                    x.running = false;
                    x.attached.clear();
                }
                drop(st);
                self.changed.notify_all();
                return Err(Error::Conflict(e.to_string()));
            }
            if let Some(x) = st.execs.get_mut(exec_id) {
                x.running = false;
                x.exit_code = Some(code);
                x.ended = Some(std::time::Instant::now());
                x.attached.clear();
            }
            drop(st);
            self.changed.notify_all();
            return Err(if code == START_FAILED_UNKNOWN { Error::Io(e) } else { Error::BadRequest(e.to_string()) });
        }
        if config.tty {
            let _ = self.resize_begun(exec_id, |st| st.execs.get(exec_id)?.config.console_size);
        }
        Ok((config.tty, rx))
    }

    /// Sets an exec's initial terminal size, given at start.
    pub fn exec_console(&self, exec_id: &str, size: (u16, u16)) {
        if let Some(e) = self.lock().execs.get_mut(exec_id) {
            e.config.console_size = Some(size);
        }
    }

    pub fn with_exec<T>(&self, exec_id: &str, f: impl FnOnce(&Exec) -> T) -> Result<T, Error> {
        let st = self.lock();
        st.execs.get(exec_id).map(f).ok_or_else(|| Error::NotFound(format!("No such exec instance: {exec_id}")))
    }

    /// `ExecIDs` of a container's inspect: the execs it has not yet seen exit, sorted.
    /// moby's monitor takes an exec out of its container's store when the exec
    /// exits (the daemon's own store keeps it for `exec inspect`), and Docker lists
    /// the ones made but not started. The engine's own (`internal`) are not
    /// Docker's.
    pub fn exec_ids(&self, container_id: &str) -> Vec<String> {
        let mut ids: Vec<String> = self.lock().execs.values().filter(|e| e.container_id == container_id && e.exit_code.is_none() && !e.config.internal).map(|e| e.id.clone()).collect();
        ids.sort();
        ids
    }

    /// Execs running in a container now (buildx's `buildctl dial-stdio`
    /// while it builds, for one): the managed builder isn't idle while any are.
    pub fn running_execs(&self, container_id: &str) -> usize {
        self.lock().execs.values().filter(|e| e.container_id == container_id && e.running).count()
    }

    /// Drops a finished exec's record: ctrs's own, which nobody inspects.
    pub fn forget_exec(&self, exec_id: &str) {
        self.lock().execs.remove(exec_id);
    }

    fn is_running(&self, id: &str) -> bool {
        self.lock().containers.get(id).is_some_and(|c| c.status == Status::Running)
    }

    /// Which run the container is in, once a start under way has ended; None
    /// if it does not run. The agent drops a signal for a process it does
    /// not have yet, so whoever is to signal the container waits for its
    /// process first.
    fn run_once_started(&self, id: &str) -> Option<u64> {
        let mut st = self.lock();
        while st.containers.get(id).is_some_and(|c| c.status == Status::Running && c.pid == 0) {
            st = self.changed.wait_timeout(st, Duration::from_secs(5)).unwrap_or_else(|e| e.into_inner()).0;
        }
        st.containers.get(id).filter(|c| c.status == Status::Running).map(|c| c.exits)
    }

    /// The guest's answer to `ask` about the running container `id`, once a
    /// start under way has ended; None when it does not run, or no longer
    /// does by the time the guest looks.
    fn ask_running<T>(&self, id: &str, ask: impl FnOnce(&super::vmlink::VmLink) -> io::Result<T>) -> Result<Option<T>, Error> {
        let Some(run) = self.run_once_started(id) else { return Ok(None) };
        match ask(&*self.vm()?) {
            Ok(answer) => Ok(Some(answer)),
            // The guest knows of an exit before the engine does.
            Err(e) if e.to_string().ends_with("is not running") => {
                let (st, _) = self
                    .changed
                    .wait_timeout_while(self.lock(), Duration::from_secs(2), |st| st.containers.get(id).is_some_and(|c| c.status == Status::Running && c.exits == run))
                    .unwrap_or_else(|e| e.into_inner());
                if st.containers.get(id).is_some_and(|c| c.status == Status::Running && c.exits == run) { Err(e.into()) } else { Ok(None) }
            }
            Err(e) => Err(e.into()),
        }
    }

    /// No automatic restart until it is started again; a restart its
    /// policy was waiting to make is called off. Returns whether one was.
    fn mark_stopped(&self, id: &str) -> bool {
        let (persist, called_off) = {
            let mut st = self.lock();
            match st.containers.get_mut(id) {
                Some(c) => {
                    c.stopped_by_user = true;
                    let called_off = c.status == Status::Restarting;
                    if called_off {
                        c.status = Status::Exited;
                    }
                    (!c.spec.auto_remove, called_off)
                }
                None => (false, false),
            }
        };
        if called_off {
            self.changed.notify_all();
        }
        if persist {
            self.save();
        }
        called_off
    }

    /// Runs `f` over every container, under the lock.
    pub fn each<T>(&self, mut f: impl FnMut(&Container) -> Option<T>) -> Vec<T> {
        self.lock().containers.values().filter_map(&mut f).collect()
    }

    /// The containers that use an image whose blobs are `held`, those being
    /// created too: the short id of each, and whether it runs.
    pub fn users_of(&self, held: &BTreeSet<String>) -> Vec<(String, bool)> {
        let st = self.lock();
        let made = st.containers.values().filter(|c| super::api::image_blobs(&c.spec).any(|d| held.contains(d))).map(|c| (c.short_id().to_owned(), c.status.running_for_docker()));
        let being_made = st.creating.iter().filter(|(_, blobs)| !blobs.is_disjoint(held)).map(|(id, _)| (id[..12].to_owned(), false));
        made.chain(being_made).collect()
    }

    pub fn with<T>(&self, key: &str, f: impl FnOnce(&Container) -> T) -> Result<T, Error> {
        let st = self.lock();
        let id = resolve(&st, key)?;
        Ok(f(st.containers.get(&id).expect("resolved")))
    }

    /// The guest's own counts, or none when its agent has not answered
    /// within `GUEST_STATS_WAIT`.
    pub fn guest_stats(&self) -> Option<ctrs_proto::Stats> {
        self.awake()?.stats_within(GUEST_STATS_WAIT).ok()
    }

    /// Stops everything for a daemon shutdown, as Docker does: each running
    /// container gets its stop signal and its own stop timeout, then
    /// SIGKILL. They are not stopped by the user, so restart policies bring
    /// them back when the daemon next starts.
    pub fn shutdown(&self) {
        crate::diag::info!("VM stopping for shutdown");
        SHUTTING_DOWN.store(true, std::sync::atomic::Ordering::SeqCst);
        self.save();
        for log in self.each(|c| Some(c.log.clone())) {
            lock_log(&log).flush();
        }
        let ids: Vec<String> = self.each(|c| (c.status == Status::Running).then(|| c.id.clone()));
        if let Some(vm) = self.awake() {
            self.stop_all_for_shutdown(&vm, &ids);
        }
        if let Some(vm) = self.awake() {
            self.expected_vm_stop.store(true, std::sync::atomic::Ordering::SeqCst);
            vm.shutdown();
            if !vm.wait_stopped(Duration::from_secs(10)) {
                crate::diag::warn!("the VM did not power off in 10 s; stopped it");
            }
            vm.wait_removals(Duration::from_secs(1));
        }
        // The exits above, which may still be on their way to the file.
        self.save();
        self.end_event_streams();
    }

    /// Ends every events stream after the events it has, as dockerd's end
    /// when it stops, and waits a moment for them to say so.
    fn end_event_streams(&self) {
        self.lock_events().listeners.clear();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while OPEN_EVENT_STREAMS.load(std::sync::atomic::Ordering::SeqCst) > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// A Docker event in ctrs's log: containers and images coming and going,
/// with name, image and exit code; never labels (they can hold anything).
/// A BuildKit container's exec is a build session (`docker build`).
/// The `key=value` network settings the guest takes with `Run`.
fn net_opts(spec: &Spec, joined: Option<&str>, domainname: &str) -> Vec<String> {
    use ctrs_proto::net_opts as k;
    let mut opts = Vec::new();
    if let Some(target) = joined {
        opts.push(format!("{}={target}", k::NETNS));
    }
    if !spec.mac_address.is_empty() {
        opts.push(format!("{}={}", k::MAC, spec.mac_address));
    }
    opts.extend(spec.dns.iter().map(|d| format!("{}={d}", k::NAMESERVER)));
    opts.extend(spec.dns_search.iter().map(|d| format!("{}={d}", k::SEARCH)));
    opts.extend(spec.dns_options.iter().map(|d| format!("{}={d}", k::OPTION)));
    if !domainname.is_empty() {
        opts.push(format!("{}={domainname}", k::DOMAINNAME));
    }
    if let Some(group) = super::builder::host_loopback_cgroup(&spec.labels) {
        opts.push(format!("{}={group}", k::HOST_LOOPBACK));
    }
    opts
}

fn log_event(typ: &str, action: &str, actor: &str, attrs: &serde_json::Map<String, serde_json::Value>) {
    let attr = |k: &str| attrs.get(k).and_then(|v| v.as_str()).unwrap_or("").to_owned();
    let id: String = actor.strip_prefix("sha256:").unwrap_or(actor).chars().take(12).collect();
    let (name, image) = (attr("name"), attr("image"));
    match (typ, action) {
        ("container", "die") => {
            let code = attr("exitCode");
            if code == "0" {
                crate::diag::info!("container exited", id = id, name = name, image = image, exit_code = code);
            } else {
                crate::diag::warn!("container exited", id = id, name = name, image = image, exit_code = code);
            }
        }
        ("container", "exec_die") if name.starts_with("buildx_buildkit_") => {
            crate::diag::info!("build session ended", builder = name, exit_code = attr("exitCode"));
        }
        ("container", "create" | "start" | "stop" | "destroy" | "kill" | "rename" | "commit") => {
            crate::diag::info!(format!("container {action}"), id = id, name = name, image = image);
        }
        ("image", _) => crate::diag::info!(format!("image {action}"), id = id, name = attr("name")),
        _ => crate::diag::debug!(format!("{typ} {action}"), id = id, name = name),
    }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// What a container event carries: labels, then name and image.
fn container_attrs(c: &Container) -> serde_json::Map<String, serde_json::Value> {
    let mut attrs = c.spec.labels.as_object().cloned().unwrap_or_default();
    attrs.insert("name".into(), c.name.clone().into());
    attrs.insert("image".into(), c.spec.image.clone().into());
    attrs
}

/// The exit code Docker records for a container that never started, read
/// from the error in Docker's order: 126 when it may not be run, 127 when
/// the command (or a file it needs) is missing or a mount puts a directory
/// on a file, and 128 for anything else, such as a network that could not
/// be set up.
fn start_exit_code(err: &str) -> i32 {
    let err = err.to_lowercase();
    if err.contains("permission denied") || err.contains("is a directory") {
        126
    } else if ["not a directory", "executable file not found", "no such file or directory", "system cannot find the file specified"].iter().any(|m| err.contains(m)) {
        127
    } else {
        START_FAILED_UNKNOWN
    }
}

/// Docker's exit code for a start whose error it does not recognize; any
/// other is the request's fault, which Docker answers with 400.
const START_FAILED_UNKNOWN: i32 = 128;

const DEFAULT_PATH: &str = "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

fn daemon_environment(config_env: &[String], hostname: &str, tty: bool) -> Vec<String> {
    let mut defaults = vec![DEFAULT_PATH.to_owned(), format!("HOSTNAME={hostname}")];
    if tty {
        defaults.push("TERM=xterm".to_owned());
    }
    replace_or_append(defaults, config_env)
}

fn replace_or_append(mut defaults: Vec<String>, overrides: &[String]) -> Vec<String> {
    let at: HashMap<String, usize> = defaults.iter().enumerate().map(|(i, e)| (e.split('=').next().unwrap_or_default().to_owned(), i)).collect();
    for value in overrides {
        match value.split_once('=') {
            None => {
                if let Some(&i) = at.get(value.as_str()) {
                    defaults[i].clear();
                }
            }
            Some((key, _)) => match at.get(key) {
                Some(&i) => defaults[i].clone_from(value),
                None => defaults.push(value.clone()),
            },
        }
    }
    defaults.retain(|e| !e.is_empty());
    defaults
}

fn configured_hostname(st: &State, c: &Container) -> String {
    let joined = c.spec.network_mode.strip_prefix("container:").and_then(|t| resolve(st, t).ok()).and_then(|t| st.containers.get(&t));
    let c = joined.unwrap_or(c);
    if c.spec.hostname.is_empty() { c.short_id().to_owned() } else { c.spec.hostname.clone() }
}

const RUNC_CREATE_FAILED: &str = "failed to create task for container: failed to create shim task: OCI runtime create failed: runc create failed: ";

fn replace_path(text: &str, from: &str, to: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(from) {
        let after = &rest[at + from.len()..];
        let whole = after.chars().next().is_none_or(|c| matches!(c, '/' | '"' | ',' | ':' | ' ' | '\''));
        out.push_str(&rest[..at]);
        out.push_str(if whole { to } else { from });
        rest = after;
    }
    out.push_str(rest);
    out
}

/// An exec's command as Docker's exec events show it: the program, a space,
/// then its arguments.
fn exec_command(argv: &[String]) -> String {
    let (program, args) = argv.split_first().map_or(("", &[][..]), |(p, a)| (p.as_str(), a));
    format!("{program} {}", args.join(" "))
}

fn note_removed(st: &mut State, id: &str, code: i32) {
    // A removed container's monitor sees its record gone and quits.
    st.health.remove(id);
    st.removed.push_back((id.to_owned(), code));
    while st.removed.len() > 1024 {
        st.removed.pop_front();
    }
}

/// A BuildKit daemon that buildx runs for its docker-container driver,
/// owned by ctrs (name prefix and ctrs's builder label). ctrs never
/// freezes, stops or pauses a foreign same-name container on the sleep
/// path: pause is reversible, stop destroys state — neither is ctrs's
/// call for a container it does not own.
fn is_builder(c: &Container) -> bool {
    if !c.name.starts_with("buildx_buildkit_") {
        return false;
    }
    c.spec.labels.as_object().is_some_and(|l| l.get("dev.ctrs.builder").is_some_and(|v| v == "1"))
}

fn resolve(st: &State, key: &str) -> Result<String, Error> {
    let key = key.trim_start_matches('/');
    if st.containers.contains_key(key) {
        return Ok(key.to_owned());
    }
    if let Some(c) = st.containers.values().find(|c| c.name == key) {
        return Ok(c.id.clone());
    }
    let mut matches = st.containers.keys().filter(|id| !key.is_empty() && id.starts_with(key));
    match (matches.next(), matches.next()) {
        (Some(id), None) => Ok(id.clone()),
        (Some(_), Some(_)) => Err(Error::NotFound(format!("multiple containers match {key}"))),
        _ => Err(Error::NotFound(format!("No such container: {key}"))),
    }
}

pub fn random_hex(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    if std::fs::File::open("/dev/urandom").and_then(|mut f| io::Read::read_exact(&mut f, &mut b)).is_err() {
        let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        for (i, x) in b.iter_mut().enumerate() {
            *x = (t >> ((i % 16) * 8)) as u8 ^ i as u8;
        }
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Docker's container-name rule: non-empty, `[a-zA-Z0-9_.-]` only. A name
/// is a DNS label on user networks and part of `<name>.ctrs.localhost`, so
/// it must not carry spaces, slashes or control characters.
fn valid_container_name(n: &str) -> bool {
    !n.is_empty() && n.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// The image `name` means: a name, an ID, or `name@digest` and
/// `name:tag@digest` by the platform manifest's digest or the index's it was
/// pulled by. A name comes before an ID that looks like it.
fn image_named(images: Vec<Image>, name: &str) -> Option<Image> {
    let reference = ctrs_image::Reference::parse(name).ok();
    let short = reference.as_ref().map(|r| r.short()).unwrap_or_else(|| name.to_owned());
    let named = images.iter().position(|i| i.name == short || i.name == name || reference.as_ref().is_some_and(|r| i.matches(r)));
    let found = named.or_else(|| match images_with_id(&images, name)[..] {
        [] => None,
        [first, ref rest @ ..] => rest.iter().all(|other| other.0 == first.0 || images[other.1].same_image(&images[first.1])).then_some(first.1),
    })?;
    images.into_iter().nth(found)
}

/// The digests that begin with the ID `id`, each with the place of its
/// image. An ID is the config's digest, or the manifest's or index's, which
/// buildx's default driver reports as the image id (`docker run $(docker
/// build -q .)`); its hex may be cut to 4 characters or more, as Docker
/// allows.
fn images_with_id<'a>(images: &'a [Image], id: &str) -> Vec<(&'a str, usize)> {
    let hex = id.strip_prefix("sha256:").unwrap_or(id);
    if hex.len() < 4 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Vec::new();
    }
    let digests = |i: &'a Image| [Some(&i.config_digest), Some(&i.digest), i.index_digest.as_ref(), i.root.as_ref()].into_iter().flatten();
    let with = |(at, i): (usize, &'a Image)| digests(i).filter(|d| d.strip_prefix("sha256:").is_some_and(|h| h.starts_with(hex))).map(move |d| (d.as_str(), at)).collect::<Vec<_>>();
    images.iter().enumerate().flat_map(with).collect()
}

#[cfg(test)]
mod restart_backoff_tests {
    use super::restart_backoff;
    use std::time::Duration;

    #[test]
    fn a_long_run_ends_a_row_of_short_ones() {
        let ms = Duration::from_millis;
        let mut short_runs = 0;
        let mut after = |ran: u64| {
            let wait;
            (wait, short_runs) = restart_backoff(short_runs, ms(ran));
            wait
        };
        assert_eq!([0; 5].map(&mut after), [100, 200, 400, 800, 1600].map(ms));
        // A server that ran for ten seconds or for days is back at once.
        assert_eq!(after(9_999), ms(3200));
        assert_eq!(after(10_000), ms(100));
        assert_eq!(after(0), ms(200));
        for _ in 0..40 {
            after(0);
        }
        assert_eq!(after(0), ms(60_000));
    }
}

#[cfg(test)]
mod balloon_target_tests {
    use super::balloon_memory_target;

    #[test]
    fn balloon_target_keeps_boot_reserve_out_of_usable_headroom() {
        let mib = 1 << 20;
        assert_eq!(balloon_memory_target(8192 * mib, (8192 - 180) * 1024, 5 * mib), 441 * mib);
        assert_eq!(balloon_memory_target(45 << 30, 44 << 20, 64 * mib), 1344 * mib);
    }

    #[test]
    fn balloon_target_preserves_headroom_after_vz_rounding() {
        let mib = 1 << 20;
        assert_eq!(balloon_memory_target(8192 * mib, (8192 - 180) * 1024 - 512, 5 * mib + 1), 442 * mib);
    }

    #[test]
    fn balloon_target_holds_ceiling_for_unknown_or_excessive_use() {
        let ceiling = 8 << 30;
        assert_eq!(balloon_memory_target(ceiling, 0, 0), ceiling);
        assert_eq!(balloon_memory_target(ceiling, 9 << 20, 0), ceiling);
        assert_eq!(balloon_memory_target(ceiling, 7 << 20, u64::MAX), ceiling);
        assert_eq!(balloon_memory_target(ceiling, u64::MAX, 0), ceiling);
    }
}

#[cfg(test)]
mod image_lookup_tests {
    use ctrs_image::{Image, RunConfig};

    const INDEX: &str = "sha256:a1ed56cfb0e7b93589bdf97c8cd566405a265939e3620fc4f5de89adff580ae5";
    const ARM64: &str = "sha256:6a3345f517a7df05185c648f83d18d464f2a94ea4a69eaee39b7e1de02611e59";

    fn image(name: &str, index: Option<&str>) -> Image {
        Image {
            name: name.into(),
            digest: ARM64.into(),
            index_digest: index.map(str::to_owned),
            config_digest: format!("sha256:{}", "c".repeat(64)),
            layers: Vec::new(),
            size: 0,
            platform: "linux/arm64".into(),
            created: String::new(),
            pulled_at: 0,
            config: RunConfig::default(),
            root: None,
        }
    }

    fn found(images: &[Image], name: &str) -> bool {
        super::image_named(images.to_vec(), name).is_some()
    }

    #[test]
    fn a_pull_by_index_digest_is_found_by_either_digest() {
        // What `kind create cluster` pulls, then creates the node from.
        let pulled = [image(&format!("kindest/node@{INDEX}"), Some(INDEX))];
        for name in [
            format!("kindest/node@{INDEX}"),
            format!("kindest/node:v1.37.0@{INDEX}"),
            format!("docker.io/kindest/node:v1.37.0@{INDEX}"),
            format!("kindest/node@{ARM64}"),
            format!("kindest/node:v1.37.0@{ARM64}"),
        ] {
            assert!(found(&pulled, &name), "{name}");
        }
        assert_eq!(pulled[0].repo_digest(), Some(format!("kindest/node@{INDEX}")));
    }

    #[test]
    fn a_digest_only_finds_images_of_its_repository() {
        let pulled = [image("kindest/node:v1.37.0", Some(INDEX))];
        assert!(found(&pulled, &format!("kindest/node@{INDEX}")));
        assert!(found(&pulled, "kindest/node:v1.37.0"));
        assert!(!found(&pulled, &format!("kindest/haproxy@{INDEX}")));
        assert!(!found(&pulled, &format!("ghcr.io/kindest/node@{INDEX}")));
        assert!(!found(&pulled, &format!("kindest/node@sha256:{}", "b".repeat(64))));
        assert!(!found(&pulled, "kindest/node:v1.36.0"));
    }

    #[test]
    fn an_image_without_an_index_shows_its_manifest_digest() {
        let pulled = image("alpine:latest", None);
        assert_eq!(pulled.repo_digest(), Some(format!("alpine@{ARM64}")));
        assert!(found(&[pulled], &format!("alpine:3@{ARM64}")));
    }
}


/// How often a running probe asks whether its monitor is still wanted.
const PROBE_ASKS: Duration = Duration::from_millis(250);

/// Docker's `CloseMonitorChannel`: the monitor stops, and a container whose
/// monitor has stopped reads as unhealthy.
fn close_monitor(h: &mut HealthRun) {
    if h.monitoring {
        h.monitoring = false;
        h.epoch += 1;
        h.health.status = super::health::UNHEALTHY.into();
    }
}

/// A removal stands whether or not it could be recorded.
fn recorded(what: &str, written: io::Result<()>) {
    if let Err(e) = written {
        crate::diag::error!("saving records failed", what = what, error = e);
    }
}

pub(super) fn error_text(e: &Error) -> String {
    match e {
        Error::NotFound(m) | Error::Conflict(m) | Error::BadRequest(m) | Error::Unauthorized(m) | Error::Forbidden(m) | Error::Unavailable(m) | Error::Internal(m) => m.clone(),
        Error::Io(e) => e.to_string(),
    }
}

/// The longest a daemon shutdown waits for one container, whatever its
/// `--stop-timeout` says.
const SHUTDOWN_WAIT_CAP: Duration = Duration::from_secs(120);

impl Engine {
    /// How long `docker stop` waits when the request does not say: the
    /// container's `--stop-timeout`, else 10 s.
    pub fn stop_timeout(&self, key: &str) -> Duration {
        stop_wait(self.with(key, |c| c.spec.stop_timeout).ok().flatten().unwrap_or(DEFAULT_STOP_TIMEOUT))
    }

    /// Daemon shutdown: every running container gets its stop signal and its
    /// own stop timeout, as `docker stop` would, then SIGKILL.
    fn stop_all_for_shutdown(&self, vm: &VmLink, ids: &[String]) {
        let t0 = std::time::Instant::now();
        // (id, when to SIGKILL it, when it was SIGKILLed)
        let mut pending: Vec<(String, std::time::Instant, Option<std::time::Instant>)> = Vec::new();
        for id in ids {
            let Some((sig, secs)) = self.lock().containers.get(id).map(|c| (c.spec.stop_signal.unwrap_or(libc::SIGTERM as u32), c.spec.stop_timeout.unwrap_or(DEFAULT_STOP_TIMEOUT)))
            else {
                continue;
            };
            self.thaw_for_signal(id);
            self.emit_container("kill", id, &[("signal", sig.to_string())]);
            let _ = vm.kill(id, sig);
            self.abandon_output(id);
            pending.push((id.clone(), t0 + stop_wait(secs).min(SHUTDOWN_WAIT_CAP), None));
        }
        let mut st = self.lock();
        loop {
            let now = std::time::Instant::now();
            pending.retain(|(id, _, _)| st.containers.get(id).is_some_and(|c| c.status == Status::Running));
            let mut escalated = Vec::new();
            for (id, deadline, killed) in &mut pending {
                if *deadline <= now && killed.is_none() {
                    let _ = vm.kill(id, libc::SIGKILL as u32);
                    *killed = Some(now);
                    escalated.push(id.clone());
                }
            }
            if !escalated.is_empty() {
                drop(st);
                for id in &escalated {
                    self.emit_container("kill", id, &[("signal", libc::SIGKILL.to_string())]);
                }
                st = self.lock();
            }
            // A SIGKILLed container's exit is quick; don't hang on one that isn't.
            if pending.iter().all(|(_, _, k)| k.is_some_and(|k| now.duration_since(k) > Duration::from_secs(2))) {
                break;
            }
            let next = pending.iter().filter(|(_, _, k)| k.is_none()).map(|(_, d, _)| d.saturating_duration_since(now)).min().unwrap_or(Duration::from_millis(100));
            st = self.changed.wait_timeout(st, next.clamp(Duration::from_millis(10), Duration::from_millis(250))).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// `State.Health` of a container with a healthcheck.
    pub fn health(&self, id: &str) -> Option<super::health::Health> {
        self.lock().health.get(id).map(|h| h.health.clone())
    }

    /// Health status by container id, for `docker ps`.
    pub fn health_statuses(&self) -> HashMap<String, super::health::Health> {
        self.lock().health.iter().map(|(id, h)| (id.clone(), h.health.clone())).collect()
    }

    /// Docker's `initHealthMonitor` at every start: status back to
    /// starting, failing streak 0, the log kept, and a monitor probing.
    fn health_start(&self, id: &str) {
        {
            let mut st = self.lock();
            let wanted = st.containers.get(id).is_some_and(|c| c.spec.healthcheck.as_ref().and_then(|h| h.probe(&c.spec.shell)).is_some());
            if !wanted {
                return;
            }
            let run = st.health.entry(id.to_owned()).or_default();
            close_monitor(run);
            run.health.status = super::health::STARTING.into();
            run.health.failing_streak = 0;
        }
        self.health_resume(id);
    }

    /// Docker's `updateHealthMonitor`: a monitor while the container runs
    /// unpaused (after `unpause`, its status stays until the next probe).
    fn health_resume(&self, id: &str) {
        let Some(me) = self.me.get().and_then(Weak::upgrade) else { return };
        let epoch = {
            let mut st = self.lock();
            let wanted = st
                .containers
                .get(id)
                .is_some_and(|c| c.status == Status::Running && !c.paused && c.spec.healthcheck.as_ref().and_then(|h| h.probe(&c.spec.shell)).is_some());
            let Some(run) = st.health.get_mut(id) else { return };
            if !wanted || run.monitoring {
                return;
            }
            run.monitoring = true;
            run.epoch += 1;
            run.epoch
        };
        let id = id.to_owned();
        let spawned = std::thread::Builder::new().name("ctrs-health".into()).spawn(move || me.monitor(&id, epoch));
        if let Err(e) = spawned {
            crate::diag::error!("healthcheck not started", error = e);
        }
    }

    /// Probes a container every interval until its monitor is stopped
    /// (exit, pause, removal: `epoch` moves on).
    fn monitor(&self, id: &str, epoch: u64) {
        let current = |st: &State| st.health.get(id).is_some_and(|h| h.epoch == epoch);
        loop {
            let (check, argv, cwd, user, started, wait) = {
                let st = self.lock();
                let (Some(c), Some(run)) = (st.containers.get(id), st.health.get(id)) else { return };
                if run.epoch != epoch {
                    return;
                }
                let Some(check) = c.spec.healthcheck.clone() else { return };
                let Some(argv) = check.probe(&c.spec.shell) else { return };
                let started = c.started.unwrap_or_else(SystemTime::now);
                let since = started.elapsed().unwrap_or_default();
                let wait = run.health.next_wait(since, &check);
                (check, argv, c.spec.cwd.clone(), c.spec.user.clone(), started, wait)
            };
            let deadline = std::time::Instant::now() + wait;
            {
                let mut st = self.lock();
                loop {
                    if !current(&st) {
                        return;
                    }
                    let left = deadline.saturating_duration_since(std::time::Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    st = self.changed.wait_timeout(st, left).unwrap_or_else(|e| e.into_inner()).0;
                }
            }
            let start = SystemTime::now();
            let (exit_code, output) = self.probe(id, argv, cwd, user, check.timeout(), &current);
            let end = SystemTime::now();
            let changed = {
                let mut st = self.lock();
                // Killed together with its container, whose own exit comes
                // right after: that says nothing of its health.
                if exit_code == 128 + i64::from(libc::SIGKILL) {
                    st = self.changed.wait_timeout_while(st, Duration::from_secs(1), |st| current(st)).unwrap_or_else(|e| e.into_inner()).0;
                }
                let Some((image, attrs, auto_remove)) = st.containers.get(id).map(|c| (c.spec.image.clone(), container_attrs(c), c.spec.auto_remove)) else { return };
                let Some(run) = st.health.get_mut(id).filter(|h| h.epoch == epoch) else { return };
                // Stopped meanwhile: Docker drops the result.
                let before = run.health.status.clone();
                let since = start.duration_since(started).unwrap_or_default();
                let probe = super::health::Probe { start: super::time::rfc3339(start), end: super::time::rfc3339(end), exit_code, output };
                run.health.record(probe, since, &check);
                let changed = run.health.status != before;
                if changed {
                    // Ahead of an exit's, which this lock holds up.
                    self.emit_container_with(&format!("health_status: {}", run.health.status), id, &image, attrs, &[]);
                }
                changed.then_some(auto_remove)
            };
            if let Some(auto_remove) = changed {
                self.changed.notify_all();
                if !auto_remove {
                    self.save();
                }
            }
        }
    }

    /// One healthcheck probe: an exec in the container, as Docker runs it
    /// (the container's user and working directory, no terminal). Returns
    /// the exit code (-1 when it could not run or timed out) and output. It
    /// is killed once its monitor is not `current` any more, as Docker's is:
    /// each pause left another one running.
    fn probe(&self, id: &str, argv: Vec<String>, cwd: String, user: String, timeout: Duration, current: &dyn Fn(&State) -> bool) -> (i64, String) {
        use super::health::{OUTPUT_LIMIT, cap_output, go_duration};
        let config = ExecConfig { console_size: None, argv, env: Vec::new(), cwd, user, tty: false, stdin: false, privileged: false, internal: false, detach_keys: Vec::new() };
        let exec_id = match self.exec_create(id, config) {
            Ok(e) => e,
            Err(e) => return (-1, error_text(&e)),
        };
        let rx = match self.exec_start(&exec_id, Reader::Engine) {
            Ok((_, rx)) => rx,
            Err(e) => {
                let mut st = self.lock();
                st.execs.remove(&exec_id);
                // Paused just then, which ends the monitor in a moment: that
                // says nothing of its health.
                drop(self.changed.wait_while(st, |st| st.freezing.contains(id)));
                return (-1, error_text(&e));
            }
        };
        let deadline = std::time::Instant::now() + timeout;
        let mut out = Vec::new();
        let mut timed_out;
        let mut stopped = false;
        let mut asked = std::time::Instant::now();
        loop {
            // Also while there is output, which may never end.
            let now = std::time::Instant::now();
            timed_out = now >= deadline;
            if now.duration_since(asked) >= PROBE_ASKS {
                asked = now;
                stopped = !current(&self.lock());
            }
            if timed_out || stopped {
                break;
            }
            match rx.recv_timeout(deadline.duration_since(now).min(PROBE_ASKS)) {
                Ok((_, data)) => {
                    // One byte past the limit is enough to know it was cut.
                    let room = (OUTPUT_LIMIT + 1).saturating_sub(out.len());
                    out.extend_from_slice(&data[..data.len().min(room)]);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        if timed_out || stopped {
            // Not left running: probes would pile up in a stuck container.
            if let Some(vm) = self.awake() {
                let _ = vm.kill(&exec_id, libc::SIGKILL as u32);
            }
            let until = std::time::Instant::now() + Duration::from_secs(5);
            while std::time::Instant::now() < until && rx.recv_timeout(until.saturating_duration_since(std::time::Instant::now())).is_ok() {}
        }
        let code = self.with_exec(&exec_id, |e| e.exit_code).ok().flatten();
        self.lock().execs.remove(&exec_id);
        if timed_out {
            let said = cap_output(&out);
            let colon = if said.is_empty() { "" } else { ": " };
            return (-1, format!("Health check exceeded timeout ({}){colon}{said}", go_duration(timeout)));
        }
        (code.map_or(-1, i64::from), cap_output(&out))
    }
}

#[cfg(test)]
mod net_opts_tests {
    #[test]
    fn ports_ctrs_is_given_inspect_as_the_cli_would_send_them() {
        let bind = |container_port, proto: &str, host_ip: &str, host_port| super::super::ports::Binding { container_port, proto: proto.into(), host_ip: host_ip.into(), host_port, host_port_end: 0 };
        let host = |host_ip: &str, host_port: &str| super::HostPort { host_ip: host_ip.into(), host_port: host_port.into() };
        let shown = super::Declared::port_bindings_of(&[bind(80, "tcp", "", 0), bind(53, "udp", "", 53), bind(80, "tcp", "127.0.0.1", 8080)]);
        let want = [("53/udp".to_owned(), vec![host("", "53")]), ("80/tcp".to_owned(), vec![host("", ""), host("127.0.0.1", "8080")])];
        assert_eq!(shown, super::BTreeMap::from(want));
    }

    #[test]
    fn dns_mac_and_joined_namespace_reach_the_guest() {
        let spec: super::Spec = serde_json::from_value(serde_json::json!({
            "image": "alpine", "image_id": "sha256:x", "entrypoint": [], "cmd": ["sh"], "env": [], "cwd": "", "user": "",
            "auto_remove": false, "network_mode": "bridge", "labels": {},
            "mac_address": "02:42:ac:11:00:09", "dns": ["8.8.8.8", "1.1.1.1"], "dns_search": ["corp.example"], "dns_options": ["ndots:2"],
        }))
        .unwrap();
        assert_eq!(
            super::net_opts(&spec, Some("abc"), "example.com"),
            ["netns=abc", "mac=02:42:ac:11:00:09", "nameserver=8.8.8.8", "nameserver=1.1.1.1", "search=corp.example", "option=ndots:2", "domainname=example.com"]
        );
        // Records saved before these settings existed still load.
        let old: super::Spec = serde_json::from_value(serde_json::json!({
            "image": "alpine", "image_id": "sha256:x", "entrypoint": [], "cmd": ["sh"], "env": [], "cwd": "", "user": "",
            "auto_remove": false, "network_mode": "bridge", "labels": {},
        }))
        .unwrap();
        assert!(super::net_opts(&old, None, "").is_empty());
    }

    #[test]
    fn an_interface_takes_its_endpoints_name_or_the_lowest_free_number() {
        let opts = |name: &str| Some(super::BTreeMap::from([(super::ENDPOINT_IFNAME.to_owned(), name.to_owned())]));
        let mut taken = vec![super::Iface::named("a", "eth", 0, &[], opts("web0").as_ref())];
        assert_eq!(taken[0].name, "web0");
        taken.push(super::Iface::named("b", "eth", 1, &taken, None));
        assert_eq!(taken[1].name, "eth0", "no eth yet");
        taken.push(super::Iface::named("c", "eth", 2, &taken, opts("eth2").as_ref()));
        assert_eq!(super::Iface::named("d", "eth", 3, &taken, None).name, "eth1", "the gap below eth2");
        assert_eq!(super::Iface::named("d", "net", 3, &taken, None).name, "net0", "each prefix counts its own");
        let odd = ["eth-0", "eth-1", "eth+1", "ethx"].map(|n| super::Iface { network: n.into(), slot: 9, name: n.into() });
        assert_eq!(super::Iface::named("e", "eth", 1, &odd, None).name, "eth0", "eth+1 is 1, the rest are other prefixes");
        assert_eq!(super::Iface::named("f", "eth", 1, &[], None).opts(None), ["ifname=eth0"], "slot 1 is not eth1 here");
        assert!(super::Iface::named("g", "eth", 0, &[], None).opts(None).is_empty());
    }

    #[test]
    fn endpoint_sysctls_must_name_the_interface_ifname() {
        let opts = |v: &str| Some(super::BTreeMap::from([(super::ENDPOINT_SYSCTLS.to_owned(), v.to_owned())]));
        assert_eq!(super::endpoint_settings_error(opts("net.ipv4.conf.IFNAME.forwarding=1,net.ipv6.conf.ifname.accept_ra=2,net.mpls.conf.IFNAME.input=1").as_ref()), None);
        let why = |s: &str| format!("unrecognised network interface sysctl '{s}'; represent 'net.X.Y.ethN.Z=V' as 'net.X.Y.IFNAME.Z=V', 'X' must be 'ipv4', 'ipv6' or 'mpls'");
        assert_eq!(super::endpoint_settings_error(opts("net.ipv4.conf.eth0.x=1").as_ref()), Some(format!("invalid endpoint settings:\n{}", why("net.ipv4.conf.eth0.x=1"))));
        assert_eq!(
            super::endpoint_settings_error(opts("net.core.conf.IFNAME.x=1,x").as_ref()),
            Some(format!("invalid endpoint settings:\n* {}\n* {}", why("net.core.conf.IFNAME.x=1"), why("x")))
        );
        assert_eq!(super::endpoint_settings_error(None), None);
    }

    #[test]
    fn only_the_builders_buildkitd_reaches_the_engine_hosts_loopback() {
        let spec = |labels| -> super::Spec {
            serde_json::from_value(serde_json::json!({
                "image": "moby/buildkit", "image_id": "sha256:x", "entrypoint": [], "cmd": [], "env": [], "cwd": "", "user": "",
                "auto_remove": false, "network_mode": "bridge", "labels": labels,
            }))
            .unwrap()
        };
        assert_eq!(super::net_opts(&spec(serde_json::json!({"dev.ctrs.builder": "1"})), None, ""), ["hostloopback=init"]);
        assert!(super::net_opts(&spec(serde_json::json!({"dev.ctrs.builder": "0"})), None, "").is_empty());
        assert!(super::net_opts(&spec(serde_json::json!({})), None, "").is_empty());
    }

    #[test]
    fn a_process_environment_is_built_as_mobys_create_daemon_environment() {
        let config: Vec<String> = ["B=2", "A=1", "PATH=/bin", "TERM", "A=3"].map(String::from).into();
        assert_eq!(super::daemon_environment(&config, "h", true), ["PATH=/bin", "HOSTNAME=h", "B=2", "A=1", "A=3"]);
        assert_eq!(super::daemon_environment(&config[..2], "h", false), ["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin", "HOSTNAME=h", "B=2", "A=1"]);
        let exec: Vec<String> = ["C=3", "B", "HOSTNAME=x", "NOPE"].map(String::from).into();
        assert_eq!(super::replace_or_append(super::daemon_environment(&config[..2], "h", false), &exec), ["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin", "HOSTNAME=x", "A=1", "C=3"]);
    }

    #[test]
    fn start_errors_name_bind_sources_as_the_client_gave_them() {
        let spec: super::Spec = serde_json::from_value(serde_json::json!({
            "image": "alpine", "image_id": "sha256:x", "entrypoint": [], "cmd": [], "env": [], "cwd": "", "user": "",
            "auto_remove": false, "network_mode": "bridge", "labels": {},
            "mounts": ["/mnt/mac/private/tmp/f\t/etc\t", "/mnt/mac/Users/me/d\t/d\tcreate", "/var/lib/ctrs/volumes/v/_data\t/v\tcreate,copyup"],
            "mount_info": [
                {"Type": "bind", "Source": "/tmp/f", "Destination": "/etc"},
                {"Type": "bind", "Source": "/Users/me/d", "Destination": "/d"},
                {"Type": "volume", "Source": "/var/lib/ctrs/volumes/v/_data", "Destination": "/v"},
            ],
        }))
        .unwrap();
        let said = "error mounting \"/mnt/mac/private/tmp/f\" to rootfs at \"/etc\": mount src=/mnt/mac/private/tmp/f, dst=/etc, dstFd=/proc/self/fd/9, flags=MS_BIND|MS_REC: not a directory; /mnt/mac/Users/me/d/x /mnt/mac/Users/me/dd";
        assert_eq!(
            spec.with_given_sources(said),
            "error mounting \"/tmp/f\" to rootfs at \"/etc\": mount src=/tmp/f, dst=/etc, dstFd=/proc/self/fd/9, flags=MS_BIND|MS_REC: not a directory; /Users/me/d/x /mnt/mac/Users/me/dd"
        );
        let checked: Vec<(&str, &str)> = spec.bind_sources().filter(|b| !b.made_when_missing).map(|b| (b.guest, b.given)).collect();
        assert_eq!(checked, [("/mnt/mac/private/tmp/f", "/tmp/f")]);
    }
}

#[cfg(test)]
mod record_compat_tests {
    use super::{Carrier, Declared, Duration, Engine, Error, Event, STOPPED, Saved, Status, random_hex};
    use serde_json::{Value, json};

    /// A `containers.json` with one container whose spec holds `declared`.
    fn records(declared: Value) -> Vec<u8> {
        json!([{
            "id": "a".repeat(64), "name": "web",
            "spec": {
                "image": "alpine", "image_id": "sha256:x", "entrypoint": [], "cmd": ["sh"], "env": [], "cwd": "", "user": "",
                "auto_remove": false, "network_mode": "bridge", "labels": {}, "declared": declared,
            },
            "layers": [], "created_ns": 1, "status": "created", "started_ns": null, "finished_ns": null,
            "exit_code": 0, "stopped_by_user": false, "restart_count": 0,
        }])
        .to_string()
        .into_bytes()
    }

    #[test]
    fn a_record_from_before_binds_and_the_descriptor_were_kept_loads_without_them() {
        for declared in [json!({}), json!({"port_bindings": {"80/tcp": [{"host_ip": "", "host_port": "8080"}]}, "stop_signal": "SIGQUIT"})] {
            let saved: Vec<Saved> = serde_json::from_slice(&records(declared)).unwrap();
            let d = &saved[0].spec.declared;
            assert_eq!((&d.binds, &d.volumes_from, &d.image_manifest), (&None, &None, &None));
        }
    }

    /// The previous engine decodes with the same derive and no
    /// `deny_unknown_fields`, so a record this engine wrote loads there with
    /// the fields it does not know ignored (proved against release
    /// 4a262b94's binary on a private engine as well).
    #[test]
    fn a_record_with_a_field_the_decoder_does_not_know_still_loads() {
        let saved: Vec<Saved> = serde_json::from_slice(&records(json!({"stop_signal": "SIGINT", "a_later_field": {"x": [1]}}))).unwrap();
        assert_eq!(saved[0].spec.declared.stop_signal, "SIGINT");
    }

    /// The engine before kept a create's links in one place, whatever network
    /// they were for.
    #[test]
    fn a_link_that_an_older_engine_saved_is_still_one() {
        let text = String::from_utf8(records(json!({}))).unwrap().replace(r#""network_mode":"bridge""#, r#""network_mode":"shop","links":[{"id":"b","name":"db","alias":"store"}]"#);
        let mut saved: Vec<Saved> = serde_json::from_str(&text).unwrap();
        assert_eq!(saved[0].spec.network_links().collect::<Vec<_>>(), [("db", "store")]);
        saved[0].spec.endpoint_links = Some(vec!["/web:/me/front".into()]);
        assert_eq!(saved[0].spec.network_links().collect::<Vec<_>>(), [("web", "front"), ("db", "store")]);
    }

    #[test]
    fn what_inspect_shows_back_survives_a_save_and_a_load() {
        let declared = Declared {
            binds: Some(vec!["data:/data".into(), "/srv:/srv:ro".into()]),
            volumes_from: Some(Vec::new()),
            image_target: Some("sha256:target".into()),
            image_manifest: Some(json!({"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": "sha256:aaaa", "size": 1})),
            ..Declared::default()
        };
        let saved: Vec<Saved> = serde_json::from_slice(&records(serde_json::to_value(&declared).unwrap())).unwrap();
        assert_eq!(saved[0].spec.declared, declared);
        let none = serde_json::to_value(Declared::default()).unwrap();
        for key in ["binds", "volumes_from", "image_manifest", "image_target"] {
            assert!(none.get(key).is_none(), "{key} is left out when there is none, so such a record is what an older engine wrote");
        }
    }

    /// An engine started without a VM on a store in `root`.
    fn engine(root: &std::path::Path) -> std::sync::Arc<Engine> {
        let engine = Engine::boot(ctrs_image::Store::open(root).unwrap()).unwrap();
        engine.stopped.store(true, std::sync::atomic::Ordering::SeqCst);
        engine
    }

    /// A rename that can't be recorded gives the old name back, so nobody else
    /// may take it until then.
    #[test]
    fn a_name_is_not_free_until_its_rename_is_recorded() {
        let root = std::env::temp_dir().join(format!("ctrs-rename-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        let mut both: Value = serde_json::from_slice(&records(json!({}))).unwrap();
        let mut other = both[0].clone();
        (other["id"], other["name"]) = (json!("b".repeat(64)), json!("other"));
        both.as_array_mut().unwrap().push(other);
        std::fs::write(root.join("containers.json"), both.to_string()).unwrap();
        let engine = engine(&root);
        let names = || {
            let mut names = engine.each(|c| Some(c.name.clone()));
            names.sort();
            names
        };
        std::fs::create_dir(root.join("containers.json.tmp")).unwrap();
        let writer = engine.records.hold();
        let rename = |from: &'static str, to: &'static str| {
            let engine = engine.clone();
            std::thread::spawn(move || engine.rename(from, to))
        };
        let first = rename("web", "new");
        while names() != ["new", "other"] {
            std::thread::sleep(Duration::from_millis(5));
        }
        let second = rename("other", "web");
        std::thread::sleep(Duration::from_millis(100));
        drop(writer);
        assert!(matches!(first.join().unwrap(), Err(Error::Io(_))));
        assert!(matches!(second.join().unwrap(), Err(Error::Conflict(_))));
        assert_eq!(names(), ["other", "web"]);
        std::fs::remove_dir(root.join("containers.json.tmp")).unwrap();
        engine.rename("web", "new").unwrap();
        engine.rename("other", "web").unwrap();
        assert_eq!(names(), ["new", "web"]);
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_save_that_waited_for_another_writes_what_changed_meanwhile() {
        let root = std::env::temp_dir().join(format!("ctrs-save-order-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("containers.json"), records(json!({}))).unwrap();
        let engine = engine(&root);
        let other_writer = engine.records.hold();
        let waiting = {
            let engine = engine.clone();
            std::thread::spawn(move || engine.save())
        };
        std::thread::sleep(std::time::Duration::from_millis(200));
        engine.lock().containers.values_mut().next().unwrap().name = "renamed".into();
        drop(other_writer);
        waiting.join().unwrap();
        let saved: Vec<Saved> = serde_json::from_slice(&std::fs::read(root.join("containers.json")).unwrap()).unwrap();
        assert_eq!(saved[0].name, "renamed", "the file holds an older state than the engine");
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Fifty containers started at once ask for fifty saves, each a wait for
    /// the disk: those that waited for one write share the next.
    #[test]
    fn a_save_whose_change_is_in_the_file_does_not_write_it_again() {
        let root = std::env::temp_dir().join(format!("ctrs-save-shared-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("containers.json"), records(json!({}))).unwrap();
        let engine = engine(&root);
        let asked = || engine.records.asked();
        let before = asked();
        let mut other_writer = engine.records.hold();
        let waiting: Vec<_> = (0..3)
            .map(|_| {
                let engine = engine.clone();
                std::thread::spawn(move || engine.try_save())
            })
            .collect();
        while asked() < before + 3 {
            std::thread::sleep(Duration::from_millis(5));
        }
        // As if the other writer had read the state after all three asked.
        other_writer.has_all_asked();
        std::fs::remove_file(root.join("containers.json")).unwrap();
        drop(other_writer);
        for save in waiting {
            save.join().unwrap().unwrap();
        }
        assert!(!root.join("containers.json").exists(), "written again");
        engine.try_save().unwrap();
        assert!(root.join("containers.json").exists(), "a later save is not written");
        std::fs::remove_file(root.join("containers.json")).unwrap();
        engine.try_save().unwrap();
        assert!(!root.join("containers.json").exists(), "the same file is written again");
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A folder that can't be opened can't be flushed. The save is done all
    /// the same, but the next one writes the file again.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_save_that_a_power_cut_may_undo_is_written_again() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("ctrs-save-again-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("containers.json"), records(json!({}))).unwrap();
        let engine = engine(&root);
        engine.lock().containers.values_mut().next().unwrap().name = "renamed".into();
        // SAFETY: a plain getter.
        let uid = match unsafe { libc::geteuid() } {
            0 => 65534,
            own => own,
        };
        std::os::unix::fs::chown(&root, Some(uid), None).unwrap();
        let mode = |mode| std::fs::set_permissions(&root, std::fs::Permissions::from_mode(mode)).unwrap();
        let saved = || {
            let _ = std::fs::remove_file(root.join("containers.json"));
            let engine = engine.clone();
            std::thread::spawn(move || {
                // SAFETY: changes how this thread alone is checked, and takes
                // from root what lets it open every folder.
                unsafe { libc::setfsuid(uid) };
                engine.try_save()
            })
            .join()
            .unwrap()
            .unwrap();
            root.join("containers.json").exists()
        };
        mode(0o300);
        let unsure = [saved(), saved()];
        mode(0o700);
        assert_eq!((unsure, saved(), saved()), ([true, true], true, false));
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// On the connection that every container shares, an exit's save must not
    /// hold up what comes after it.
    #[test]
    fn an_exit_on_the_shared_connection_does_not_wait_for_the_disk() {
        let root = std::env::temp_dir().join(format!("ctrs-exit-save-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("containers.json"), records(json!({}))).unwrap();
        let engine = engine(&root);
        engine.lock().containers.values_mut().next().unwrap().status = Status::Running;
        let slow_disk = engine.records.hold();
        let (done, handled) = std::sync::mpsc::channel();
        let link = {
            let engine = engine.clone();
            std::thread::spawn(move || {
                engine.on_event(Event::Exited { id: &"a".repeat(64), code: 7, oom: false, carrier: Carrier::Shared });
                let _ = done.send(());
            })
        };
        let handled = handled.recv_timeout(Duration::from_secs(5));
        drop(slow_disk);
        link.join().unwrap();
        handled.expect("the exit waited for the disk");
        engine.wait_recorded(&"a".repeat(64), 0).unwrap();
        let saved: Vec<Saved> = serde_json::from_slice(&std::fs::read(root.join("containers.json")).unwrap()).unwrap();
        assert_eq!((saved[0].status, saved[0].exit_code), (Status::Exited, 7));
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Beside a client that does not read, which holds the output back, and
    /// in the middle of lines: a piece in neither the log nor the output
    /// was lost to a client that asked for both, and one in both came twice.
    #[test]
    fn a_client_that_attaches_after_the_log_gets_each_piece_once() {
        let root = std::env::temp_dir().join(format!("ctrs-attach-log-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("containers.json"), records(json!({}))).unwrap();
        let engine = engine(&root);
        let id = "a".repeat(64);
        engine.lock().containers.get_mut(&id).unwrap().status = Status::Running;
        let slow = engine.attach("web").unwrap().2;
        // Half a line at a time, of which the slow client's queue holds 32.
        let piece = |n: u32| format!("{n:06}{}{}", "x".repeat(128 << 10), if n % 2 == 1 { "\n" } else { "" });
        let last = 160;
        let said = {
            let (engine, id) = (engine.clone(), id.clone());
            std::thread::spawn(move || {
                for n in 0..last {
                    engine.on_event(Event::Output { id: &id, stream: ctrs_proto::Stream::Stdout, data: piece(n).as_bytes(), time_ns: 0, carrier: Carrier::Own });
                }
                engine.on_event(Event::Exited { id: &id, code: 0, oom: false, carrier: Carrier::Own });
            })
        };
        std::thread::sleep(Duration::from_millis(300));
        assert!(!said.is_finished(), "the slow client held nothing back");
        let join = || {
            let ((_, _, rx, _), logs) = engine.attach_after_log("web").unwrap();
            let logs = logs.unwrap();
            let mut got: Vec<Vec<u8>> = logs.past.tail(None).map(|r| r.data).collect();
            got.extend(logs.unfinished.into_iter().map(|(_, d)| d));
            std::thread::spawn(move || {
                got.extend(rx.map(|(_, d)| d));
                got.concat()
            })
        };
        let mut clients = vec![join()];
        let slow = std::thread::spawn(move || {
            for _ in slow {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        while !said.is_finished() && clients.len() < 12 {
            clients.push(join());
            std::thread::sleep(Duration::from_millis(5));
        }
        said.join().unwrap();
        slow.join().unwrap();
        assert!(clients.len() > 3, "only {} clients came in time", clients.len());
        let all = (0..last).map(piece).collect::<String>().into_bytes();
        for (i, client) in clients.into_iter().enumerate() {
            let got = client.join().unwrap();
            assert!(got == all, "client {i} got {} bytes of {}, the same as far as {:?}", got.len(), all.len(), got.iter().zip(&all).position(|(a, b)| a != b));
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `echo two | docker start -ai web`, for a container that ran before: the
    /// client attaches and sends its input before it asks for the start.
    #[test]
    fn a_container_that_ran_takes_input_for_its_next_run_only() {
        let root = std::env::temp_dir().join(format!("ctrs-next-input-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("containers.json"), records(json!({}))).unwrap();
        let engine = engine(&root);
        let id = "a".repeat(64);
        let held = || {
            let st = engine.lock();
            let c = &st.containers[&id];
            (c.early_input.clone(), c.early_close)
        };
        let first = Some(engine.attach("web").unwrap().3);
        engine.input(&id, first, b"one").unwrap();
        engine.close_stdin(&id, first).unwrap();
        assert_eq!(held(), (b"one".to_vec(), true));
        engine.lock().containers.get_mut(&id).unwrap().status = Status::Running;
        engine.on_event(Event::Exited { id: &id, code: 0, oom: false, carrier: Carrier::Own });
        assert_eq!(held(), (Vec::new(), false), "the next run would read the last one's input");
        // The first run's client is still there, and closes only now.
        assert_eq!(engine.input(&id, first, b"late").unwrap_err().kind(), std::io::ErrorKind::BrokenPipe);
        engine.close_stdin(&id, first).unwrap();
        assert_eq!(held(), (Vec::new(), false), "the last run's client closed the next one's input");
        let next = Some(engine.attach("web").unwrap().3);
        engine.input(&id, next, b"two").unwrap();
        engine.close_stdin(&id, next).unwrap();
        assert_eq!(held(), (b"two".to_vec(), true));
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `docker run --volumes-from first`, then `docker rm -v first`, or the
    /// end of a `first` with `--rm`: the data went with it.
    #[test]
    fn a_volume_another_container_uses_outlives_its_first_container() {
        let root = std::env::temp_dir().join(format!("ctrs-shared-volume-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        let (first, second) = ("a".repeat(64), "b".repeat(64));
        let mut both: Vec<Value> = [&first, &second].map(|id| {
            let mut one: Value = serde_json::from_slice(&records(json!({}))).unwrap();
            (one[0]["id"], one[0]["name"]) = (json!(id), json!(id[..3]));
            one[0].take()
        }).into();
        both[0]["spec"]["anon_volumes"] = json!(["data"]);
        both[1]["spec"]["volumes"] = json!(["data"]);
        for by_exit in [false, true] {
            std::fs::write(root.join("containers.json"), json!(both).to_string()).unwrap();
            let engine = engine(&root);
            engine.volume_ensure("data", Value::Null, true).unwrap();
            if by_exit {
                let mut st = engine.lock();
                let c = st.containers.get_mut(&first).unwrap();
                (c.status, c.spec.auto_remove) = (Status::Running, true);
                drop(st);
                engine.on_event(Event::Exited { id: &first, code: 0, oom: false, carrier: Carrier::Own });
            } else {
                // Without a guest to delete the container's files.
                assert!(engine.remove(&first, false, true).is_err());
            }
            assert!(!engine.lock().containers.contains_key(&first));
            assert!(engine.volume_get("data").is_some(), "the second container lost its data");
            let _ = engine.remove(&second, false, false);
            engine.volume_remove("data", false).unwrap();
            assert!(engine.volume_get("data").is_none(), "nothing uses it now");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Each `docker events` that ended kept its queue of 32 KiB until
    /// something happened, which in an idle engine can take days.
    #[test]
    fn a_listener_that_left_is_dropped_by_the_next_one() {
        let root = std::env::temp_dir().join(format!("ctrs-listeners-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let engine = engine(&root);
        for _ in 0..3 {
            drop(engine.subscribe());
        }
        let (_, stays) = engine.subscribe();
        let (_, last) = engine.subscribe();
        assert_eq!(engine.lock_events().listeners.len(), 2);
        engine.emit("volume", "create", "v", serde_json::Map::new(), None);
        assert!(stays.events.try_recv().is_ok() && last.events.try_recv().is_ok());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A `docker restart` of a `--rm` container whose new run ended before the
    /// restart was done, or was never started: nothing removed it after that.
    #[test]
    fn a_rm_container_that_ended_goes_with_the_last_restart() {
        let root = std::env::temp_dir().join(format!("ctrs-restart-rm-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        let mut one: Value = serde_json::from_slice(&records(json!({}))).unwrap();
        one[0]["spec"]["anon_volumes"] = json!(["data"]);
        std::fs::write(root.join("containers.json"), one.to_string()).unwrap();
        let engine = engine(&root);
        engine.volume_ensure("data", Value::Null, true).unwrap();
        let id = "a".repeat(64);
        {
            let mut st = engine.lock();
            let c = st.containers.get_mut(&id).unwrap();
            c.spec.auto_remove = true;
            (c.status, c.pid, c.guest_keeps) = (Status::Running, 7, true);
        }
        let restarts = [engine.outlast_stops(&id).unwrap(), engine.outlast_stops(&id).unwrap()];
        let (waits, once_waiting) = std::sync::mpsc::channel();
        let waiting = {
            let (engine, id) = (engine.clone(), id.clone());
            std::thread::spawn(move || engine.wait_while(&engine.await_exit(&id, "removed").unwrap(), &|| waits.send(()).is_ok()))
        };
        once_waiting.recv().unwrap();
        let (_, events) = engine.subscribe();
        engine.on_event(Event::Exited { id: &id, code: 9, oom: false, carrier: Carrier::Own });
        for restart in restarts {
            assert!(engine.lock().containers.contains_key(&id) && engine.volume_get("data").is_some(), "gone during a restart");
            drop(restart);
        }
        assert!(engine.lock().containers.is_empty() && engine.volume_get("data").is_none(), "it stays for good");
        assert_eq!(waiting.join().unwrap().unwrap(), Some(9));
        let said: Vec<String> = std::iter::from_fn(|| events.events.try_recv().ok()).map(|e| format!("{} {}", e["Type"], e["Action"]).replace('"', "")).collect();
        assert_eq!(said[said.len() - 3..], ["container die", "volume destroy", "container destroy"], "{said:?}");
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A client starts its container once a wait has its headers. A container
    /// that came to its end before the wait looked was reported as one that
    /// went well, or, not removed, was waited for without end.
    #[test]
    fn a_wait_sees_what_its_container_does_once_it_is_answered() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;
        // Last one whose exit code is forgotten by the time the wait looks.
        for (condition, auto_remove, forgotten) in [("removed", true, false), ("next-exit", true, false), ("next-exit", false, false), ("not-running", true, false), ("removed", true, true)] {
            let root = std::env::temp_dir().join(format!("ctrs-wait-{}", random_hex(8)));
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join("containers.json"), records(json!({}))).unwrap();
            let engine = engine(&root);
            let id = "a".repeat(64);
            {
                let mut st = engine.lock();
                let c = st.containers.get_mut(&id).unwrap();
                c.spec.auto_remove = auto_remove;
                (c.status, c.pid) = (Status::Running, 7);
            }
            let (mut client, server) = UnixStream::pair().unwrap();
            // No room for the headers, so the wait stays right behind them.
            let mut full = server.try_clone().unwrap();
            server.set_nonblocking(true).unwrap();
            let mut filled = 0;
            while let Ok(n) = full.write(&[b' '; 4096]) {
                filled += n;
            }
            server.set_nonblocking(false).unwrap();
            write!(client, "POST /containers/{id}/wait?condition={condition} HTTP/1.1\r\nHost: d\r\nConnection: close\r\n\r\n").unwrap();
            let serving = {
                let engine = engine.clone();
                std::thread::spawn(move || super::super::api::serve(server, engine))
            };
            std::thread::sleep(Duration::from_millis(500));
            engine.on_event(Event::Exited { id: &id, code: 7, oom: false, carrier: Carrier::Own });
            assert_eq!(engine.lock().containers.is_empty(), auto_remove);
            if forgotten {
                engine.lock().removed.clear();
            }
            client.read_exact(&mut vec![0; filled]).unwrap();
            client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut answer = Vec::new();
            let read = client.read_to_end(&mut answer);
            let answer = String::from_utf8_lossy(&answer).into_owned();
            let told = if forgotten { answer.contains(r#""StatusCode":-1"#) && answer.contains("is not known any more") } else { answer.contains(r#""Error":null,"StatusCode":7"#) };
            assert!(read.is_ok() && told, "{condition}, removed {auto_remove}: {read:?} {answer}");
            drop(client);
            let _ = serving.join();
            drop((full, engine));
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// The VM or a Linux host's agent died: no `Exited` comes for its
    /// containers, and `--rm` ones stayed listed, with their names taken.
    #[test]
    fn rm_containers_go_when_the_guest_dies() {
        let root = std::env::temp_dir().join(format!("ctrs-lost-rm-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("containers.json"), records(json!({}))).unwrap();
        let engine = engine(&root);
        let id = "a".repeat(64);
        {
            let mut st = engine.lock();
            let c = st.containers.get_mut(&id).unwrap();
            c.spec.auto_remove = true;
            (c.status, c.pid) = (Status::Running, 7);
        }
        let waiting = {
            let (engine, id) = (engine.clone(), id.clone());
            std::thread::spawn(move || engine.wait(&id, "removed"))
        };
        std::thread::sleep(Duration::from_millis(100));
        engine.on_event(Event::Lost);
        for _ in 0..100 {
            if engine.lock().containers.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(engine.lock().containers.is_empty(), "a --rm container outlived the guest it ran in");
        assert_eq!(waiting.join().unwrap().unwrap(), 255);
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Docker says `oom` before the `die` of a container that was killed for
    /// memory.
    #[test]
    fn a_container_killed_for_memory_says_so_before_it_dies() {
        let root = std::env::temp_dir().join(format!("ctrs-oom-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("containers.json"), records(json!({}))).unwrap();
        let engine = engine(&root);
        let id = "a".repeat(64);
        for (oom, want) in [(true, &["oom", "die"][..]), (false, &["die"])] {
            engine.lock().containers.get_mut(&id).unwrap().status = Status::Running;
            let (_, events) = engine.subscribe();
            engine.on_event(Event::Exited { id: &id, code: 137, oom, carrier: Carrier::Own });
            let said: Vec<String> = events.events.try_iter().filter(|e| e["Type"] == "container").map(|e| e["Action"].as_str().unwrap().to_owned()).collect();
            assert_eq!(said, want);
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The change is made from what the container has then, and one that is
    /// refused leaves it.
    #[test]
    fn updates_build_on_each_other() {
        let root = std::env::temp_dir().join(format!("ctrs-updates-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("containers.json"), records(json!({}))).unwrap();
        let engine = engine(&root);
        let id = "a".repeat(64);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| engine.update(&id, |c| Ok((super::Limits { pids_max: c.spec.limits.pids_max + 1, ..c.spec.limits.clone() }, None))).unwrap());
            }
        });
        assert!(engine.update(&id, |_| Err(Error::Conflict("no".into()))).is_err());
        assert_eq!(engine.lock().containers[&id].spec.limits.pids_max, 8);
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// What is saved while the guest is asked has the limits it then
    /// refuses. And an update that waits for its container's start holds up
    /// no other's.
    #[test]
    fn a_refused_update_is_gone_from_the_disk_and_holds_up_no_other() {
        let root = std::env::temp_dir().join(format!("ctrs-refused-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        let (id, other) = ("a".repeat(64), "b".repeat(64));
        let mut both: Value = serde_json::from_slice(&records(json!({}))).unwrap();
        let mut second = both[0].clone();
        (second["id"], second["name"]) = (json!(other), json!("other"));
        both.as_array_mut().unwrap().push(second);
        std::fs::write(root.join("containers.json"), both.to_string()).unwrap();
        let pids = |n: u32| move |c: &super::Container| Ok((super::Limits { pids_max: n, ..c.spec.limits.clone() }, None));
        let on_disk = || std::fs::read_to_string(root.join("containers.json")).unwrap().contains("77777");
        let engine = engine(&root);
        // On its way up, and without a guest to ask once it is.
        engine.lock().containers.get_mut(&id).unwrap().status = Status::Running;
        std::thread::scope(|s| {
            let refused = s.spawn(|| engine.update(&id, pids(77_777)));
            while engine.lock().containers[&id].spec.limits.pids_max != 77_777 {
                std::thread::sleep(Duration::from_millis(5));
            }
            engine.update(&other, pids(5)).unwrap();
            assert!(on_disk(), "the other's save took it along");
            assert!(!refused.is_finished());
            engine.lock().containers.get_mut(&id).unwrap().pid = 7;
            engine.changed.notify_all();
            assert!(refused.join().unwrap().is_err());
        });
        assert!(!on_disk());
        drop(engine);
        let engine = self::engine(&root);
        let now = |id: &str| engine.lock().containers[id].spec.limits.pids_max;
        let now = (now(&id), now(&other));
        assert_eq!(now, (0, 5));
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_wait_for_a_client_that_left_ends() {
        let root = std::env::temp_dir().join(format!("ctrs-left-wait-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("containers.json"), records(json!({}))).unwrap();
        let engine = engine(&root);
        let id = "a".repeat(64);
        engine.lock().containers.get_mut(&id).unwrap().status = Status::Running;
        // Another container that changes all the time is no sign of the client.
        let (busy, over) = (engine.clone(), std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let ended = over.clone();
        let other = std::thread::spawn(move || {
            for _ in 0..50 {
                if ended.load(std::sync::atomic::Ordering::SeqCst) {
                    return true;
                }
                busy.changed.notify_all();
                std::thread::sleep(Duration::from_millis(100));
            }
            false
        });
        assert_eq!(engine.wait_while(&engine.await_exit(&id, "not-running").unwrap(), &|| false).unwrap(), None);
        over.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(other.join().unwrap(), "waited until nothing changed any more");
        engine.lock().containers.get_mut(&id).unwrap().status = Status::Exited;
        assert_eq!(engine.wait_while(&engine.await_exit(&id, "not-running").unwrap(), &|| false).unwrap(), Some(0), "an answer that is there is given");
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A program that ends before its start is over: its exit has no ports to
    /// close yet, and nothing closed them later.
    #[test]
    fn ports_published_after_the_exit_are_closed() {
        let root = std::env::temp_dir().join(format!("ctrs-late-ports-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("containers.json"), records(json!({}))).unwrap();
        let engine = engine(&root);
        let id = "a".repeat(64);
        let held = |status: Status, exits: u64| {
            {
                let mut st = engine.lock();
                let c = st.containers.get_mut(&id).unwrap();
                (c.status, c.exits, c.forwards) = (status, exits, None);
            }
            engine.hold_ports(&id, 3, super::super::ports::Forwards::empty());
            engine.lock().containers[&id].forwards.is_some()
        };
        assert!(held(Status::Running, 3));
        assert!(!held(Status::Exited, 4), "an ended container holds its ports");
        assert!(!held(Status::Running, 4), "the next run holds the last one's ports");
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Of two restarts at once, one's late SIGKILL ended the run that the
    /// other had started, and nothing started it again.
    #[test]
    fn a_signal_is_for_the_run_it_was_meant_for() {
        let root = std::env::temp_dir().join(format!("ctrs-late-kill-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("containers.json"), records(json!({}))).unwrap();
        let engine = engine(&root);
        let id = "a".repeat(64);
        {
            let mut st = engine.lock();
            let c = st.containers.get_mut(&id).unwrap();
            (c.status, c.exits, c.pid) = (Status::Running, 4, 7);
        }
        assert!(!engine.signal_run(&id, 3, 9).unwrap(), "its run is over");
        assert!(engine.lock_events().recent.is_empty());
        // There is no guest here to take it.
        assert!(engine.signal_run(&id, 4, 9).is_err());
        assert!(engine.lock().signals.is_empty(), "no start would ever go on");
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A stop that came while the container was being started again sent its
    /// `kill` ahead of that `start`: whoever follows the events took the
    /// stopped container for a running one.
    #[test]
    fn a_signal_during_a_start_is_told_of_after_it() {
        let root = std::env::temp_dir().join(format!("ctrs-kill-event-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("containers.json"), records(json!({}))).unwrap();
        let engine = engine(&root);
        let id = "a".repeat(64);
        let starting = super::Starting::begin(&engine.events, &engine.announced, &id);
        engine.emit_container("kill", &id, &[]);
        starting.announce(vec![super::PendingEvent::new("container", "start", &id, serde_json::Map::new(), None)]);
        let sent: Vec<String> = engine.lock_events().recent.iter().map(|e| e["Action"].as_str().unwrap().to_owned()).collect();
        assert_eq!(sent, ["start", "kill"]);
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `docker rm` and `docker start` at once: one of them wins. The program
    /// used to run on with no record, so nothing could stop it.
    #[test]
    fn a_container_started_while_it_is_removed_keeps_its_record() {
        let root = std::env::temp_dir().join(format!("ctrs-rm-start-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("containers.json"), records(json!({}))).unwrap();
        let engine = engine(&root);
        let id = "a".repeat(64);
        // The removal finds it stopped, and waits here to announce itself.
        let hold = engine.lock_events();
        let removal = {
            let (engine, id) = (engine.clone(), id.clone());
            std::thread::spawn(move || engine.remove(&id, false, true))
        };
        std::thread::sleep(Duration::from_millis(200));
        // What a start does first, if there still is a container to start.
        let started = engine.lock().containers.get_mut(&id).map(|c| c.status = Status::Running).is_some();
        drop(hold);
        let _ = removal.join().unwrap();
        assert_eq!(engine.lock().containers.contains_key(&id), started, "a container that was started lost its record");
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `docker rm -f` of a `--rm` container: its exit removes it first, and
    /// a client waiting for it was told 0 instead of 137.
    #[test]
    fn a_removal_keeps_the_exit_code_of_a_container_already_gone() {
        let root = std::env::temp_dir().join(format!("ctrs-rm-code-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("containers.json"), records(json!({}))).unwrap();
        let engine = engine(&root);
        let id = "a".repeat(64);
        engine.lock().containers.get_mut(&id).unwrap().status = Status::Running;
        let removal = {
            let (engine, id) = (engine.clone(), id.clone());
            std::thread::spawn(move || engine.remove(&id, true, false))
        };
        std::thread::sleep(Duration::from_millis(200));
        {
            // As its exit does, while the removal waits for it.
            let mut st = engine.lock();
            assert!(st.containers.remove(&id).is_some());
            super::note_removed(&mut st, &id, 137);
        }
        engine.changed.notify_all();
        let _ = removal.join().unwrap();
        assert_eq!(engine.lock().removed.iter().rev().find(|(r, _)| *r == id), Some(&(id.clone(), 137)));
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The agent has no process to signal until the start is over, and says
    /// nothing of a signal it drops: `docker kill` answered as if done and
    /// `docker rm -f` waited for the program to end by itself.
    #[test]
    fn a_signal_during_a_start_waits_for_the_process() {
        let root = std::env::temp_dir().join(format!("ctrs-kill-in-start-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("containers.json"), records(json!({}))).unwrap();
        let engine = engine(&root);
        let id = "a".repeat(64);
        let phase = |status: Status, pid: u32| {
            let mut st = engine.lock();
            let c = st.containers.get_mut(&id).unwrap();
            (c.status, c.pid) = (status, pid);
            drop(st);
            engine.changed.notify_all();
        };
        let ways: [(&str, fn(&Engine, &str) -> Result<(), Error>); 3] = [
            ("kill", |e, id| e.kill(id, libc::SIGKILL as u32)),
            ("stop", |e, id| e.stop(id, Duration::ZERO, None)),
            ("rm -f", |e, id| e.remove(id, true, false).map(drop)),
        ];
        for (what, signal) in ways {
            phase(Status::Running, 0);
            let asked = {
                let (engine, id) = (engine.clone(), id.clone());
                std::thread::spawn(move || signal(&engine, &id))
            };
            std::thread::sleep(Duration::from_millis(200));
            assert!(!asked.is_finished(), "{what} did not wait for the start");
            // The start is over: the signal goes to the agent, which this
            // engine, stopped, does not have.
            phase(Status::Running, 7);
            assert!(asked.join().unwrap().is_err_and(|e| format!("{e:?}").contains(STOPPED)), "{what} sent nothing");
        }
        // A start that fails leaves nothing to signal.
        phase(Status::Running, 0);
        let asked = {
            let (engine, id) = (engine.clone(), id.clone());
            std::thread::spawn(move || engine.kill(&id, libc::SIGKILL as u32))
        };
        std::thread::sleep(Duration::from_millis(200));
        phase(Status::Created, 0);
        assert!(matches!(asked.join().unwrap(), Err(Error::Conflict(_))));
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A prune by the API's path, with `filters`, as its answer or its error.
    fn prune(engine: &Engine, kind: &str, filters: &str) -> Result<Value, Error> {
        let r = super::super::http::Request::internal("POST", &format!("/{kind}/prune"), &[("filters", filters)], Vec::new());
        match kind {
            "images" => super::super::ops::image_prune(&r, engine),
            "volumes" => super::super::api::volume_prune(&r, engine),
            _ => super::super::api::network_prune(&r, engine),
        }
    }

    /// An image named `name`, with a layer of its own.
    fn image(engine: &Engine, name: &str) -> ctrs_image::Image {
        let lease = engine.store.lease();
        let put = |bytes: &[u8]| {
            let mut w = lease.ingest().unwrap();
            std::io::Write::write_all(&mut w, bytes).unwrap();
            w.finish().unwrap()
        };
        let (digest, size) = put(format!("layer of {name}").as_bytes());
        let config = json!({"os": "linux", "architecture": "amd64", "comment": name, "config": {}, "rootfs": {"type": "layers", "diff_ids": [digest]}});
        let (config_digest, _) = put(config.to_string().as_bytes());
        let layer = ctrs_image::Layer { digest, size, media_type: "application/vnd.oci.image.layer.v1.tar".into() };
        let image = ctrs_image::archive::from_config(name.into(), &config_digest, &config, vec![layer]).unwrap();
        engine.store.put_image(image.clone()).unwrap();
        image
    }

    /// `docker volume prune -a` forgot where an NFS share is, and without
    /// `-a` it left what `docker volume create` had made without a name.
    #[test]
    fn a_prune_keeps_a_volume_with_options_and_takes_one_without_a_name() {
        let root = std::env::temp_dir().join(format!("ctrs-prune-options-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        let engine = engine(&root);
        let create = |body: Value| {
            let r = super::super::http::Request::internal("POST", "/volumes/create", &[], body.to_string().into_bytes());
            super::super::api::volume_create(&r, &engine).unwrap()["Name"].as_str().unwrap().to_owned()
        };
        create(json!({"Name": "named"}));
        create(json!({"Name": "nfs", "DriverOpts": {"type": "nfs", "o": "addr=192.0.2.1", "device": ":/share"}}));
        let unnamed = create(json!({"Labels": {"a": "b"}}));
        assert_eq!(engine.volume_get(&unnamed).unwrap().labels, json!({"a": "b", "com.docker.volume.anonymous": ""}));
        assert_eq!(prune(&engine, "volumes", "{}").unwrap()["VolumesDeleted"], json!([unnamed]));
        assert_eq!(prune(&engine, "volumes", r#"{"all":["true"]}"#).unwrap()["VolumesDeleted"], json!(["named"]));
        assert!(engine.volume_get("nfs").is_some());
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Ports that are exposed and not published were nowhere to be seen, so
    /// a proxy that looks for a service's port, as Traefik does, found none.
    #[test]
    fn a_running_container_shows_the_ports_it_only_exposes() {
        let root = std::env::temp_dir().join(format!("ctrs-exposed-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("containers.json"), records(json!({"exposed_ports": ["80/tcp", "53/udp", "5432"]}))).unwrap();
        let engine = engine(&root);
        let ports = || engine.each(|c| Some(super::super::api::network_settings(c)["Ports"].clone())).remove(0);
        assert_eq!(ports(), json!({}), "it doesn't run");
        for c in engine.lock().containers.values_mut() {
            c.status = Status::Running;
            c.endpoints.insert("bridge".into(), super::Endpoint::new("02:00:00:00:00:01".into()));
        }
        assert_eq!(ports(), json!({"53/udp": null, "80/tcp": null, "5432/tcp": null}));
        for c in engine.lock().containers.values_mut() {
            c.endpoints = [("none".into(), super::Endpoint::new(String::new()))].into();
        }
        assert_eq!(ports(), json!({}), "it has no network");
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `docker image prune --filter dangling=false` sends both values, and
    /// the first alone counted: all unused images went. Docker refuses it.
    #[test]
    fn a_prune_whose_filter_is_no_answer_removes_nothing() {
        let root = std::env::temp_dir().join(format!("ctrs-prune-filters-{}", random_hex(8)));
        let engine = engine(&root);
        // Built long ago, and pulled just now.
        let mut pulled = image(&engine, "pulled:1");
        pulled.created = "2020-01-01T00:00:00Z".into();
        pulled.pulled_at = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
        engine.store.put_image(pulled).unwrap();
        engine.volume_ensure("data", Value::Null, true).unwrap();
        engine.lock_net().create("front", Default::default()).unwrap();
        for (kind, filters) in [
            ("images", r#"{"dangling":["false","true"]}"#),
            ("images", r#"{"dangling":["no"]}"#),
            ("images", r#"{"dangling":["false"],"until":[24]}"#),
            ("images", r#"{"dangling":["false"],"label":{"keep":1}}"#),
            ("volumes", r#"{"all":["true","false"]}"#),
            ("volumes", r#"{"all":["true"],"label":[1]}"#),
            ("networks", r#"{"until":[]}"#),
            ("networks", r#"{"until":24}"#),
        ] {
            let Err(Error::BadRequest(why)) = prune(&engine, kind, filters) else { panic!("{kind} {filters}: pruned") };
            assert!(why.starts_with("invalid filter"), "{why}");
        }
        // `until` goes by when the image came here, as in Docker.
        assert_eq!(prune(&engine, "images", r#"{"dangling":["false"],"until":["24h"]}"#).unwrap()["ImagesDeleted"], Value::Null);
        assert_eq!(engine.store.images().unwrap().len(), 1);
        assert!(engine.volume_get("data").is_some() && engine.lock_net().find("front").is_some());
        assert_eq!(prune(&engine, "images", r#"{"dangling":["false"]}"#).unwrap()["ImagesDeleted"][0], json!({"Untagged": "pulled:1"}));
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `docker ps` refused the filters by port and by another container, and
    /// found a container only by its first network and a plain name.
    #[test]
    fn containers_are_found_by_port_network_name_and_age() {
        let root = std::env::temp_dir().join(format!("ctrs-ps-filters-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        let record = |n: u64, name: &str, ports: Value| {
            let mut c: Value = serde_json::from_slice::<Value>(&records(json!({"exposed_ports": ports}))).unwrap()[0].take();
            (c["id"], c["name"], c["created_ns"]) = (json!(format!("{n}").repeat(64)), json!(name), json!(n));
            c
        };
        let mut saved = [record(1, "web-1", json!(["80/tcp", "53/udp"])), record(2, "db", json!(["5432"])), record(3, "web-2", json!(["80/tcp"]))];
        saved[0]["spec"]["extra_networks"] = json!([{"name": "front"}]);
        std::fs::write(root.join("containers.json"), json!(saved).to_string()).unwrap();
        let engine = engine(&root);
        engine.lock_net().create("front", Default::default()).unwrap();
        for c in engine.lock().containers.values_mut().filter(|c| c.name != "web-2") {
            c.status = Status::Running;
            c.endpoints.insert("bridge".into(), super::Endpoint::new("02:00:00:00:00:01".into()));
        }
        let ps = |filters: Value| {
            let r = super::super::http::Request::internal("GET", "/containers/json", &[("all", "1"), ("filters", &filters.to_string())], Vec::new());
            super::super::api::list(&r, &engine).map(|rows| rows.value.as_array().unwrap().iter().map(|r| r["Names"][0].as_str().unwrap()[1..].to_owned()).collect::<Vec<_>>())
        };
        for (filters, found) in [
            (json!({"network": ["front"]}), &["web-1"][..]),
            (json!({"network": ["bridge"]}), &["web-2", "db", "web-1"]),
            (json!({"name": ["^web-[0-9]$"]}), &["web-2", "web-1"]),
            (json!({"name": ["^/(db|cache)$"]}), &["db"]),
            (json!({"expose": ["80"]}), &["web-1"]),
            (json!({"expose": ["50-60/udp", "5432/tcp"]}), &["db", "web-1"]),
            (json!({"publish": ["80"]}), &[]),
            (json!({"before": ["db"]}), &["web-1"]),
            (json!({"since": ["web-1"]}), &["web-2", "db"]),
            (json!({"is-task": ["true"]}), &[]),
            (json!({"status": ["running"], "is-task": ["false"]}), &["db", "web-1"]),
        ] {
            assert_eq!(ps(filters.clone()).unwrap(), found, "{filters}");
        }
        for (filters, why) in [
            (json!({"status": ["up"]}), "invalid filter 'status=up'"),
            (json!({"exited": ["x"]}), "invalid filter 'exited=x'"),
            (json!({"publish": ["80:80"]}), "should not contain ':'"),
            (json!({"since": ["nope"]}), "No such container: nope"),
        ] {
            let e = format!("{:?}", ps(filters).unwrap_err());
            assert!(e.contains(why), "{e}");
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `docker rmi` refuses an image that a container mounts, and the prune
    /// deleted it: the container could not start any more.
    #[test]
    fn an_image_prune_keeps_what_a_container_runs_or_mounts() {
        let root = std::env::temp_dir().join(format!("ctrs-prune-images-{}", random_hex(8)));
        let (run, mounted) = {
            let engine = engine(&root);
            image(&engine, "unused:1");
            (image(&engine, "run:1"), image(&engine, "mounted:1"))
        };
        let mut saved: Value = serde_json::from_slice(&records(json!({}))).unwrap();
        saved[0]["spec"]["image_id"] = json!(run.config_digest);
        saved[0]["spec"]["mounts"] = json!([format!("/images/x\t/mnt\tro,image\t{}", mounted.layers[0].digest)]);
        std::fs::write(root.join("containers.json"), saved.to_string()).unwrap();
        let engine = engine(&root);
        let gone = prune(&engine, "images", r#"{"dangling":["false"]}"#).unwrap();
        assert_eq!(gone["ImagesDeleted"][0], json!({"Untagged": "unused:1"}));
        let mut left: Vec<String> = engine.store.images().unwrap().into_iter().map(|i| i.name).collect();
        left.sort();
        assert_eq!(left, ["mounted:1", "run:1"]);
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The prune saw that nothing used the image `y:1` was, and removed the
    /// name after it was given to one that a container runs.
    #[test]
    fn an_image_prune_leaves_a_name_that_moves_to_an_image_in_use() {
        let root = std::env::temp_dir().join(format!("ctrs-prune-moved-{}", random_hex(8)));
        let run = image(&engine(&root), "run:1");
        let mut saved: Value = serde_json::from_slice(&records(json!({}))).unwrap();
        saved[0]["spec"]["image_id"] = json!(run.config_digest);
        std::fs::write(root.join("containers.json"), saved.to_string()).unwrap();
        let engine = engine(&root);
        for round in 0..20 {
            for i in 0..8 {
                image(&engine, &format!("other{i}:1"));
            }
            image(&engine, "y:1");
            std::thread::scope(|s| {
                s.spawn(|| prune(&engine, "images", r#"{"dangling":["false"]}"#).unwrap());
                std::thread::sleep(std::time::Duration::from_micros(500 * round));
                engine.store.put_image(run.tagged("y:1".into())).unwrap();
            });
            assert!(engine.store.images().unwrap().iter().any(|i| i.name == "y:1" && i.same_image(&run)), "round {round}");
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// With the containers' records unreadable, all volumes and images look
    /// unused: `docker volume prune -a` deleted the data of a container whose
    /// record was kept to be recovered.
    #[test]
    fn a_prune_deletes_nothing_while_some_container_records_cannot_be_read() {
        let root = std::env::temp_dir().join(format!("ctrs-prune-unread-{}", random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("containers.json"), "[{").unwrap();
        let unread = engine(&root);
        unread.volume_ensure("data", Value::Null, true).unwrap();
        image(&unread, "own:1");
        for (kind, filters) in [("volumes", r#"{"all":["true"]}"#), ("images", r#"{"dangling":["false"]}"#)] {
            let Err(Error::Conflict(why)) = prune(&unread, kind, filters) else { panic!("pruned {kind}") };
            assert!(why.contains("containers.json.unreadable"), "{why}");
        }
        assert!(unread.volume_get("data").is_some() && unread.store.images().unwrap().len() == 1);
        drop(unread);
        std::fs::remove_file(root.join("containers.json.unreadable")).unwrap();
        let engine = engine(&root);
        assert_eq!(prune(&engine, "volumes", r#"{"all":["true"]}"#).unwrap()["VolumesDeleted"], json!(["data"]));
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// CTRS-273: each volume and network a prune removed was a write of its
    /// own, with two waits for the disk, and a listing waited for all of them.
    #[test]
    fn a_prune_writes_the_records_once_for_all_it_removes() {
        let root = std::env::temp_dir().join(format!("ctrs-prune-once-{}", random_hex(8)));
        let engine = engine(&root);
        for n in ["a", "b", "c", "used"] {
            engine.volume_ensure(n, Value::Null, true).unwrap();
            engine.lock_net().create(n, Default::default()).unwrap();
        }
        let mut making = engine.claim_volumes();
        making.claim("used");
        engine.lock_net().allocate_avoiding("used", &[]).unwrap();
        for (kind, answer) in [("volumes", "VolumesDeleted"), ("networks", "NetworksDeleted")] {
            let before = super::super::RECORDS_WRITTEN.get();
            assert_eq!(prune(&engine, kind, "{}").unwrap()[answer], json!(["a", "b", "c"]));
            assert_eq!(super::super::RECORDS_WRITTEN.get() - before, 1, "{kind}");
            let saved: Vec<Value> = serde_json::from_slice(&std::fs::read(root.join(format!("{kind}.json"))).unwrap()).unwrap();
            assert_eq!(saved.iter().map(|v| v["name"].clone()).collect::<Vec<_>>(), ["used"]);
            prune(&engine, kind, "{}").unwrap();
            assert_eq!(super::super::RECORDS_WRITTEN.get() - before, 1, "{kind}: nothing removed, nothing written");
        }
        drop(making);
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// CTRS-273: each request held the list for its own two waits for the
    /// disk, so twenty volumes at once took twenty times as long, and a
    /// listing waited too.
    #[test]
    fn volumes_and_networks_made_at_once_share_a_write() {
        let root = std::env::temp_dir().join(format!("ctrs-made-at-once-{}", random_hex(8)));
        let engine = engine(&root);
        for kind in ["volumes", "networks"] {
            let make = |name: String| {
                let engine = engine.clone();
                std::thread::spawn(move || {
                    let before = super::super::RECORDS_WRITTEN.get();
                    match kind {
                        "volumes" => drop(engine.volume_ensure(&name, Value::Null, false).unwrap()),
                        _ => drop(engine.network_create(&name, Default::default()).unwrap()),
                    }
                    super::super::RECORDS_WRITTEN.get() - before
                })
            };
            let file = if kind == "volumes" { &engine.volume_records } else { &engine.network_records };
            let slow_disk = file.hold();
            // Two of one name: the second finds the first's before it is on record.
            let mut made: Vec<_> = (0..20).map(|i| make(format!("n{i}"))).collect();
            if kind == "volumes" {
                made.push(make("n0".into()));
            }
            while file.asked() < made.len() as u64 {
                std::thread::sleep(Duration::from_millis(5));
            }
            let listed = if kind == "volumes" { engine.volume_list().len() } else { engine.lock_net().all().iter().filter(|n| !n.builtin()).count() };
            assert_eq!(listed, 20, "a listing during the write");
            assert!(made.iter().all(|m| !m.is_finished()), "{kind}: answered before it was on record");
            drop(slow_disk);
            assert_eq!(made.into_iter().map(|m| m.join().unwrap()).sum::<u32>(), 1, "{kind}: writes");
            let saved: Vec<Value> = serde_json::from_slice(&std::fs::read(root.join(format!("{kind}.json"))).unwrap()).unwrap();
            assert_eq!(saved.len(), 20);
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// One request may find a volume that another could not record.
    #[test]
    fn a_volume_or_network_that_cannot_be_recorded_is_not_made() {
        let root = std::env::temp_dir().join(format!("ctrs-not-recorded-{}", random_hex(8)));
        let engine = engine(&root);
        engine.volume_ensure("old", Value::Null, false).unwrap();
        std::fs::create_dir(root.join("volumes.json.tmp")).unwrap();
        std::fs::create_dir(root.join("networks.json.tmp")).unwrap();
        let slow_disk = engine.volume_records.hold();
        let asked = engine.volume_records.asked();
        let both: Vec<_> = (0..2)
            .map(|_| {
                let engine = engine.clone();
                std::thread::spawn(move || engine.volume_ensure("new", Value::Null, false).map(drop))
            })
            .collect();
        while engine.volume_records.asked() < asked + 2 {
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(slow_disk);
        for one in both {
            assert!(matches!(one.join().unwrap(), Err(Error::Io(_))));
        }
        let names = || engine.volume_list().into_iter().map(|v| v.name).collect::<Vec<_>>();
        assert_eq!(names(), ["old"]);
        assert!(engine.volume_ensure("old", Value::Null, false).is_ok(), "one on record needs no write");
        assert!(engine.network_create("net", Default::default()).unwrap_err().starts_with("saving the network failed: "));
        assert!(engine.lock_net().find("net").is_none());
        std::fs::remove_dir(root.join("volumes.json.tmp")).unwrap();
        std::fs::remove_dir(root.join("networks.json.tmp")).unwrap();
        engine.volume_ensure("new", Value::Null, false).unwrap();
        engine.network_create("net", Default::default()).unwrap();
        assert_eq!(names(), ["old", "new"]);
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Two requests made a volume, and the second one's write came first and
    /// failed: it took the volume out of the list and wrote that, which was
    /// a write for the first one too. So that was answered as done, with no
    /// volume there. Seen on a Mac, where the test above failed by it.
    #[test]
    fn a_volume_that_another_request_could_not_record_is_not_answered_as_made() {
        let root = std::env::temp_dir().join(format!("ctrs-not-answered-{}", random_hex(8)));
        let engine = engine(&root);
        for disk_is_back in [false, true] {
            let mut second = engine.volume_records.hold();
            let asked = engine.volume_records.asked();
            let first = {
                let engine = engine.clone();
                std::thread::spawn(move || engine.volume_ensure("new", Value::Null, false).map(|v| v.name))
            };
            while engine.volume_records.asked() < asked + 1 {
                std::thread::sleep(Duration::from_millis(5));
            }
            let v = engine.volume_get("new").unwrap();
            assert!(!engine.lock_volumes().written(&v, false));
            second.has_all_asked();
            if !disk_is_back {
                std::fs::create_dir(root.join("volumes.json.tmp")).unwrap();
            }
            drop(second);
            let answer = first.join().unwrap();
            let there = engine.volume_get("new").is_some_and(|v| v.recorded);
            assert!(answer.is_ok() == there && there == disk_is_back, "{answer:?}, there: {there}");
            let _ = std::fs::remove_dir(root.join("volumes.json.tmp"));
        }
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Its own write failed, and another request's had it before it was taken
    /// out again: it came back at the next start.
    #[test]
    fn what_could_not_be_recorded_does_not_stay_in_the_file() {
        let root = std::env::temp_dir().join(format!("ctrs-not-in-file-{}", random_hex(8)));
        let engine = engine(&root);
        let v = engine.lock_volumes().ensure("a", &Value::Null, false, None).unwrap().0;
        let n = engine.lock_net().create("a", Default::default()).unwrap();
        engine.volume_ensure("b", Value::Null, false).unwrap();
        engine.network_create("b", Default::default()).unwrap();
        let on_disk = |kind: &str| {
            let saved: Vec<Value> = serde_json::from_slice(&std::fs::read(root.join(format!("{kind}.json"))).unwrap()).unwrap();
            saved.into_iter().map(|v| v["name"].clone()).collect::<Vec<_>>()
        };
        assert_eq!((on_disk("volumes"), on_disk("networks")), (vec![json!("a"), json!("b")], vec![json!("a"), json!("b")]));
        assert!(!engine.lock_volumes().written(&v, false));
        engine.lock_net().remove(&n.id).unwrap();
        let before = super::super::RECORDS_WRITTEN.get();
        for _ in 0..2 {
            engine.write_volumes();
            engine.write_networks();
        }
        assert_eq!((on_disk("volumes"), on_disk("networks")), (vec![json!("b")], vec![json!("b")]));
        assert_eq!(super::super::RECORDS_WRITTEN.get() - before, 2, "written again though nothing changed");
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An IPv6-only network has its container in the IPv6 addresses alone.
    #[test]
    fn a_network_prune_names_only_the_networks_it_removed() {
        let root = std::env::temp_dir().join(format!("ctrs-prune-networks-{}", random_hex(8)));
        let engine = engine(&root);
        for name in ["free", "six"] {
            let six = name == "six";
            engine.lock_net().create(name, super::super::network::Settings { ipv6: six, no_ipv4: six, ..Default::default() }).unwrap();
        }
        engine.lock_net().allocate6("six", None, &[]).unwrap().unwrap();
        assert_eq!(prune(&engine, "networks", "{}").unwrap(), json!({"NetworksDeleted": ["free"]}));
        assert!(engine.lock_net().find("six").is_some());
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn records_that_cannot_be_read_delete_nothing_and_are_kept() {
        let root = std::env::temp_dir().join(format!("ctrs-unread-records-{}", random_hex(8)));
        let id = "a".repeat(64);
        let logs = root.join("containers").join(&id);
        std::fs::create_dir_all(&logs).unwrap();
        let whole = records(json!({}));
        for (n, cut) in [(1, whole.len() / 2), (2, 0)] {
            std::fs::write(root.join("containers.json"), &whole[..cut]).unwrap();
            for kind in ["volumes", "networks"] {
                std::fs::write(root.join(format!("{kind}.json")), "[{").unwrap();
            }
            let engine = engine(&root);
            assert!(logs.is_dir(), "the logs of a container whose record can't be read were deleted");
            assert!(engine.lock().containers.is_empty());
            assert!(!engine.records_whole(), "the guest would be told to delete every container's data");
            assert!(engine.with_used_layers(|_| ()).is_err(), "the guest would be told to delete their layers");
            engine.save();
            let kept = root.join(if n == 1 { "containers.json.unreadable".to_owned() } else { format!("containers.json.unreadable.{n}") });
            assert_eq!(std::fs::read(kept).unwrap(), &whole[..cut], "what could not be read is kept as it was");
            assert_eq!(std::fs::read(root.join("containers.json")).unwrap(), b"[]");
            assert!(root.join("volumes.json.unreadable").is_file() && root.join("networks.json.unreadable").is_file());
        }
        // Put back whole, with nothing left aside, it is as it was.
        std::fs::write(root.join("containers.json"), &whole).unwrap();
        for f in ["containers.json.unreadable", "containers.json.unreadable.2"] {
            assert!(!engine(&root).records_whole());
            std::fs::remove_file(root.join(f)).unwrap();
        }
        let engine = engine(&root);
        assert!(engine.records_whole() && engine.lock().containers.contains_key(&id) && logs.is_dir());
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod volume_event_tests {
    use super::{PendingEvent, volume_mounts};
    use serde_json::json;

    #[test]
    fn a_container_mounts_its_volumes_alone_and_says_how() {
        let info = [
            json!({"Type": "bind", "Source": "/x", "Destination": "/bind", "RW": true}),
            json!({"Type": "volume", "Name": "data", "Destination": "/data", "Driver": "local", "RW": false, "Propagation": ""}),
            json!({"Type": "tmpfs", "Destination": "/t"}),
        ];
        let mounts = volume_mounts(&info);
        assert_eq!(mounts.len(), 1, "binds and tmpfs mounts have no volume events");
        let mount = PendingEvent::volume_use("mount", &mounts[0], "c1");
        assert_eq!((mount.typ, mount.action.as_str(), mount.actor.as_str()), ("volume", "mount", "data"));
        assert_eq!(json!(mount.attributes), json!({"container": "c1", "destination": "/data", "driver": "local", "propagation": "", "read/write": "false"}));
        let unmount = PendingEvent::volume_use("unmount", &mounts[0], "c1");
        assert_eq!(json!(unmount.attributes), json!({"container": "c1", "driver": "local"}));
    }
}

#[cfg(test)]
mod start_exit_tests {
    #[test]
    fn a_failed_start_gets_dockers_exit_code() {
        let io = |m: &str| format!("{:?}", super::Error::Io(std::io::Error::other(m.to_owned())));
        assert_eq!(super::start_exit_code(&io("dns: No such file or directory (os error 2)")), 127);
        assert_eq!(super::start_exit_code(&io("exec: \"nope\": executable file not found in $PATH")), 127);
        assert_eq!(super::start_exit_code(&io("mount etc/hosts: mount /proc/self/fd/28: Not a directory (os error 20)")), 127);
        assert_eq!(super::start_exit_code(&io("exec /app: Permission denied (os error 13)")), 126);
        assert_eq!(super::start_exit_code(&io("exec: \"/etc\": is a directory: permission denied")), 126);
        assert_eq!(super::start_exit_code(&io("exec: \"/nope\": stat /nope: no such file or directory")), 127);
        let exec = |why: &str| io(&format!("OCI runtime exec failed: exec failed: unable to start container process: {why}"));
        assert_eq!(super::start_exit_code(&exec("chdir to cwd (\"/nope\") set in config.json failed: no such file or directory")), 127);
        assert_eq!(super::start_exit_code(&exec("chdir to cwd (\"/etc/hosts\") set in config.json failed: not a directory: Are you trying to mount a directory onto a file (or vice-versa)?")), 127);
        assert_eq!(super::start_exit_code(&exec("chdir to cwd (\"/root\") set in config.json failed: permission denied")), 126);
        assert_eq!(super::start_exit_code(&format!("{:?}", super::Error::Conflict("no free address left on network n".into()))), 128);
        assert_eq!(super::start_exit_code(&format!("{:?}", super::Error::NotFound("network x not found".into()))), 128);
    }
}

/// The last 32 KiB of the captured guest console, for the log when the VM
/// dies unexpectedly. A kernel oops trace is the one artifact that says why.
fn vm_console_tail(root: &std::path::Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let path = root.join("vm-console.log");
    let len = std::fs::metadata(&path).ok()?.len();
    let mut file = std::fs::File::open(&path).ok()?;
    let start = len.saturating_sub(32 * 1024);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    file.read_to_end(&mut buf).ok()?;
    let mut s = String::from_utf8_lossy(&buf).into_owned();
    if start > 0
        && let Some(i) = s.find('\n') {
            s.replace_range(..=i, "");
        }
    let s = s.trim().to_owned();
    (!s.is_empty()).then_some(s)
}

#[cfg(test)]
mod event_order_tests {
    use super::{Events, PendingEvent, Starting};
    use std::sync::{Condvar, Mutex};

    fn ev(action: &str) -> PendingEvent {
        PendingEvent::new("container", action, "c1", serde_json::Map::new(), None)
    }

    fn sent(events: &Mutex<Events>) -> Vec<String> {
        super::lock_events(events).recent.iter().map(|e| e["Action"].as_str().unwrap().to_owned()).collect()
    }

    #[test]
    fn an_exit_before_the_start_is_announced_follows_it() {
        let (events, announced) = (Mutex::new(Events::default()), Condvar::new());
        let starting = Starting::begin(&events, &announced, "c1");
        super::lock_events(&events).send_after_start("c1", vec![ev("disconnect"), ev("die")]);
        super::lock_events(&events).send_after_start("c2", vec![ev("die")]);
        assert_eq!(sent(&events), ["die"], "another container's exit is not held");
        starting.announce(vec![ev("connect"), ev("start")]);
        super::lock_events(&events).send_after_start("c1", vec![ev("die")]);
        assert_eq!(sent(&events), ["die", "connect", "start", "disconnect", "die", "die"]);
        assert!(super::lock_events(&events).unannounced.is_empty());
    }

    #[test]
    fn a_start_that_fails_sends_what_it_held() {
        let (events, announced) = (Mutex::new(Events::default()), Condvar::new());
        let starting = Starting::begin(&events, &announced, "c1");
        super::lock_events(&events).send_after_start("c1", vec![ev("disconnect"), ev("destroy")]);
        assert!(sent(&events).is_empty());
        drop(starting);
        assert_eq!(sent(&events), ["disconnect", "destroy"]);
        assert!(super::lock_events(&events).unannounced.is_empty());
    }

    #[test]
    fn a_second_start_waits_for_the_first_to_be_announced() {
        let (events, announced) = (Mutex::new(Events::default()), Condvar::new());
        let first = Starting::begin(&events, &announced, "c1");
        std::thread::scope(|s| {
            let second = s.spawn(|| {
                let again = Starting::begin(&events, &announced, "c1");
                super::lock_events(&events).send_after_start("c1", vec![ev("die")]);
                again.announce(vec![ev("start")]);
            });
            super::lock_events(&events).send_after_start("c1", vec![ev("die")]);
            first.announce(vec![ev("start")]);
            second.join().unwrap();
        });
        assert_eq!(sent(&events), ["start", "die", "start", "die"]);
        assert!(super::lock_events(&events).unannounced.is_empty());
    }
}

#[cfg(test)]
mod interface_mac_tests {
    #[test]
    fn a_generated_mac_is_random_and_locally_administered() {
        let a = super::interface_mac("");
        let b = super::interface_mac("");
        assert_ne!(a, b, "the same MAC twice");
        for mac in [&a, &b] {
            assert_eq!(mac.split(':').count(), 6, "{mac}");
            let first = u8::from_str_radix(&mac[..2], 16).expect("hex");
            assert_eq!(first & 0x01, 0, "{mac} is multicast");
            assert_eq!(first & 0x02, 0x02, "{mac} is not locally administered");
        }
        assert_eq!(super::interface_mac("02:42:AC:11:00:02"), "02:42:ac:11:00:02", "an asked-for MAC is kept as given");
    }
}

#[cfg(test)]
mod cpu_default_tests {
    #[test]
    fn default_leaves_one_mac_cpu_with_a_floor_of_two_and_a_linux_host_none() {
        if cfg!(target_os = "macos") {
            // The Mac keeps one for itself and the VM's own work.
            assert_eq!(super::default_cpus(10), 9);
            assert_eq!(super::default_cpus(16), 15);
            assert_eq!(super::default_cpus(3), 2);
            assert_eq!(super::default_cpus(1), 2);
        } else {
            // A Linux host's containers are the only users of its CPUs, and
            // the kernel's cpuset for them is all of them.
            assert_eq!(super::default_cpus(10), 10);
            assert_eq!(super::default_cpus(16), 16);
            assert_eq!(super::default_cpus(3), 3);
            assert_eq!(super::default_cpus(1), 1);
        }
    }

    #[test]
    fn default_memory_leaves_a_fifth_of_the_host() {
        assert_eq!(super::default_memory(64 << 30), 54_975_581_388);
        assert_eq!(super::default_memory(10 << 30), 8 << 30);
        assert_eq!(super::default_memory(1 << 30), 1 << 30);
    }
}

#[cfg(test)]
mod image_named_tests {
    fn image(name: &str, config: &str, digest: &str, index: Option<&str>) -> super::Image {
        serde_json::from_value(serde_json::json!({
            "name": name, "digest": digest, "index_digest": index, "config_digest": config, "layers": [], "size": 0,
            "platform": "linux/arm64", "pulled_at": 0, "config": {},
        }))
        .unwrap()
    }

    #[test]
    fn ids_name_an_image_by_any_of_its_digests() {
        let a = format!("sha256:{}", "a".repeat(64));
        let b = format!("sha256:{}", "b".repeat(64));
        let c = format!("sha256:{}", "c".repeat(64));
        let images = vec![image("web:latest", &a, &b, Some(&c)), image(&format!("sha256:{}", "d".repeat(64)), &format!("sha256:{}", "d".repeat(64)), &format!("sha256:{}", "e".repeat(64)), None)];
        let found = |n: &str| super::image_named(images.clone(), n).map(|i| i.name);
        for n in [a.as_str(), b.as_str(), c.as_str(), "web", "web:latest", "aaaaaaaaaaaa", "cccccccccccc", &c[..19]] {
            assert_eq!(found(n).as_deref(), Some("web:latest"), "{n}");
        }
        assert!(found(&format!("sha256:{}", "e".repeat(64))).is_some_and(|n| n.starts_with("sha256:d")));
        assert_eq!(found("aaa"), None, "shorter than 4 is no id");
        assert_eq!(found("ffffffffffff"), None);
    }

    /// `docker rmi 4bcf` found no image: an ID had to have 12 characters.
    #[test]
    fn a_short_id_names_one_image_and_a_name_comes_first() {
        let digest = |start: &str| format!("sha256:{start}{}", "0".repeat(64 - start.len()));
        let images = vec![
            image("web:latest", &digest("cafe1"), &digest("beef1"), None),
            image("web:old", &digest("cafe1"), &digest("beef2"), None),
            image("db:latest", &digest("face1"), &digest("beef3"), None),
            image("cafe:latest", &digest("12345"), &digest("67890"), None),
        ];
        let found = |n: &str| super::image_named(images.clone(), n).map(|i| i.name);
        assert_eq!(found("face").as_deref(), Some("db:latest"));
        assert_eq!(found("sha256:face").as_deref(), Some("db:latest"));
        assert_eq!(found("cafe").as_deref(), Some("cafe:latest"));
        assert_eq!(found("cafe1").as_deref(), Some("web:latest"), "two names of one ID");
        assert_eq!(found("beef"), None, "the start of several images' IDs");
        assert_eq!(found("beef3").as_deref(), Some("db:latest"));
        assert_eq!((found("FACE"), found("face2")), (None, None));
    }
}

#[cfg(test)]
mod unpacked_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Condvar};

    /// A layer digest line's blob hex, 64 characters as the guest's is.
    fn hex(b: u8) -> String {
        format!("sha256:{}", (b as char).to_string().repeat(64))
    }

    /// The agent's `Msg::Usage` measurement, as `agent.rs` runs it: one
    /// snapshot at a time, taken when the request arrives, and no answer of
    /// its own to a request that arrives while one runs (the `measuring`
    /// flag), so the frame that comes next is the running measurement's.
    /// A measurement takes a moment, as a `du` of the store does.
    struct Guest {
        layers: Mutex<Vec<(String, u64)>>,
        measuring: Mutex<bool>,
        started: Condvar,
        frames: Mutex<(u64, Option<Vec<String>>)>,
        arrived: Condvar,
    }

    impl Guest {
        fn new(layers: &[(u8, u64)]) -> Guest {
            Guest {
                layers: Mutex::new(layers.iter().map(|(b, size)| (hex(*b), *size)).collect()),
                measuring: Mutex::new(false),
                started: Condvar::new(),
                frames: Mutex::new((0, None)),
                arrived: Condvar::new(),
            }
        }

        /// A layer landing in the store, whatever writes it.
        fn add_layer(&self, b: u8, size: u64) {
            self.layers.lock().unwrap_or_else(|e| e.into_inner()).push((hex(b), size));
        }

        /// Returns once a measurement is running, so a test can change the
        /// store while it does.
        fn wait_until_measuring(&self) {
            let g = self.measuring.lock().unwrap_or_else(|e| e.into_inner());
            let _ = self.started.wait_timeout_while(g, Duration::from_secs(5), |m| !*m).unwrap_or_else(|e| e.into_inner());
        }

        fn ask(&self, wait: Duration) -> Option<Vec<String>> {
            let asked = self.frames.lock().unwrap_or_else(|e| e.into_inner()).0;
            {
                let mut measuring = self.measuring.lock().unwrap_or_else(|e| e.into_inner());
                if !*measuring {
                    *measuring = true;
                    let lines: Vec<String> = self.layers.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(h, size)| format!("l {} {size}", h.trim_start_matches("sha256:"))).collect();
                    self.started.notify_all();
                    drop(measuring);
                    std::thread::sleep(Duration::from_millis(200));
                    let mut frames = self.frames.lock().unwrap_or_else(|e| e.into_inner());
                    frames.0 += 1;
                    frames.1 = Some(lines);
                    *self.measuring.lock().unwrap_or_else(|e| e.into_inner()) = false;
                    self.arrived.notify_all();
                }
            }
            let frames = self.frames.lock().unwrap_or_else(|e| e.into_inner());
            let (frames, _) = self.arrived.wait_timeout_while(frames, wait, |f| f.0 == asked).unwrap_or_else(|e| e.into_inner());
            if frames.0 == asked { None } else { frames.1.clone() }
        }
    }

    /// A layer landing in the store is counted as a change, so the sizes
    /// measured before it are not current: `docker history` measures again
    /// instead of reporting a store it no longer has.
    #[test]
    fn a_store_write_leaves_the_cached_sizes_not_current() {
        let guest = Guest::new(&[(b'a', 1 << 20)]);
        let changed = AtomicU64::new(0);
        let unpacked = Unpacked::default();
        let lines = unpacked.measure(&changed, Duration::from_secs(5), &|w| guest.ask(w)).expect("the guest answered");
        assert_eq!(lines.len(), 1);
        assert!(unpacked.current(0));
        assert_eq!(unpacked.sizes().get(&hex(b'a')).copied(), Some(1 << 20), "the sizes are the ones the guest named");

        // `ensure_layers` after installing a layer in the guest.
        guest.add_layer(b'b', 2 << 20);
        changed.fetch_add(1, Ordering::SeqCst);
        assert!(!unpacked.current(1), "sizes measured before a layer arrived count as current");
        assert_eq!(unpacked.sizes().len(), 1, "and are kept, not thrown away");
        unpacked.measure(&changed, Duration::from_secs(5), &|w| guest.ask(w)).expect("the guest answered");
        assert!(unpacked.current(1));
        assert_eq!(unpacked.sizes().get(&hex(b'b')).copied(), Some(2 << 20));
    }

    /// A store write while the guest is measuring cannot leave a current
    /// cache that lacks the new layer: the agent answers one measurement at
    /// a time, so a request made while one runs is answered with the older
    /// sizes, and caching them as measured after the write loses the layer
    /// for good — the first full e2e run's `history` failure.
    #[test]
    fn a_store_write_during_a_measurement_is_in_the_next_sizes() {
        let guest = Arc::new(Guest::new(&[(b'a', 1 << 20)]));
        let changed = Arc::new(AtomicU64::new(0));
        let unpacked = Arc::new(Unpacked::default());

        let first = {
            let (guest, changed, unpacked) = (guest.clone(), changed.clone(), unpacked.clone());
            std::thread::spawn(move || unpacked.measure(&changed, Duration::from_secs(5), &|w| guest.ask(w)))
        };
        guest.wait_until_measuring();
        // A layer written into the store, and the counter `ensure_layers`
        // bumps for it, while the guest is still measuring.
        guest.add_layer(b'b', 2 << 20);
        changed.fetch_add(1, Ordering::SeqCst);
        let second = unpacked.measure(&changed, Duration::from_secs(5), &|w| guest.ask(w));
        assert_eq!(second.map(|l| l.len()), Some(2), "the guest answered the second request with a measurement of its own");
        assert_eq!(unpacked.sizes().get(&hex(b'b')).copied(), Some(2 << 20), "the sizes count as current without the layer the store got while they were measured");
        assert!(unpacked.current(1));
        assert_eq!(first.join().unwrap().map(|l| l.len()), Some(1), "the first measurement started before the layer arrived");
    }
}

#[cfg(test)]
mod stamp_and_exec_tests {
    use super::super::vmlink::Carrier;
    use super::*;
    use ctrs_proto::Stream;

    fn exec(id: &str, container: &str, exit_code: Option<i32>, internal: bool) -> Exec {
        let config = ExecConfig { console_size: None, argv: vec!["true".into()], env: Vec::new(), cwd: "/".into(), user: String::new(), tty: false, stdin: false, privileged: false, internal, detach_keys: Vec::new() };
        Exec { id: id.into(), container_id: container.into(), config, running: exit_code.is_none(), exit_code, pid: 0, attached: Attached::default(), ended: None }
    }

    #[test]
    fn an_exec_is_kept_while_it_runs_and_ten_minutes_more() {
        let now = std::time::Instant::now();
        let days = now + Duration::from_secs(3 * 86400);
        assert!(exec("runs", "c1", None, false).kept(days));
        let ended = Exec { ended: Some(now), ..exec("ended", "c1", Some(0), false) };
        assert!(ended.kept(now + EXEC_KEPT / 2) && !ended.kept(now + EXEC_KEPT));
    }

    /// It went to the guest, which has no such container either.
    #[test]
    fn an_exec_of_a_removed_container_does_not_start() {
        let root = std::env::temp_dir().join(format!("ctrs-late-exec-{}", random_hex(8)));
        let engine = Engine::boot(ctrs_image::Store::open(&root).unwrap()).unwrap();
        engine.stopped.store(true, std::sync::atomic::Ordering::SeqCst);
        engine.lock().execs.insert("e".into(), Exec { running: false, ..exec("e", "gone", None, false) });
        let said = engine.exec_start("e", Reader::Client).err();
        assert!(matches!(&said, Some(Error::NotFound(why)) if why == "No such container: gone"), "{said:?}");
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn output_is_stamped_by_the_guest_when_it_stamps() {
        assert_eq!(output_time(1_792_800_000_123_456_789), 1_792_800_000_123_456_789, "the guest's nanoseconds, untouched");
        let before = ns(SystemTime::now());
        let host = output_time(0);
        assert!(host >= before && host <= ns(SystemTime::now()), "an unstamped chunk gets the receipt time");
    }

    /// inspect's `ExecIDs` (CTRS-178): the container's execs not yet exited, as moby's
    /// container-side store keeps them.
    #[test]
    fn a_containers_exec_ids_are_its_unexited_execs() {
        let root = std::env::temp_dir().join(format!("ctrs-exec-ids-{}", random_hex(8)));
        let engine = Engine::boot(ctrs_image::Store::open(&root).unwrap()).unwrap();
        assert!(engine.exec_ids("c1").is_empty());
        {
            let mut st = engine.lock();
            for e in [exec("b", "c1", None, false), exec("a", "c1", None, false), exec("done", "c1", Some(0), false), exec("own", "c1", None, true), exec("other", "c2", None, false)] {
                st.execs.insert(e.id.clone(), e);
            }
        }
        assert_eq!(engine.exec_ids("c1"), ["a", "b"], "sorted, without the exited, the engine's own and another container's");
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// #134: a client that does not read holds back its own process's
    /// connection, with the engine free meanwhile, and a reader that keeps
    /// up is not held back. Once the agent says the process was reaped, the
    /// client holds it for at most `output::GRACE`: then its stream ends
    /// after what was queued for it, and the exit is recorded.
    #[test]
    fn a_stalled_client_holds_back_only_its_process_and_its_exit_for_the_grace() {
        let root = std::env::temp_dir().join(format!("ctrs-slow-client-{}", random_hex(8)));
        let engine = Arc::new(Engine::boot(ctrs_image::Store::open(&root).unwrap()).unwrap());
        let (slow, quick) = {
            let mut st = engine.lock();
            st.execs.insert("slow".into(), exec("slow", "c1", None, false));
            let attached = &mut st.execs.get_mut("slow").unwrap().attached;
            (attached.subscribe(Reader::Client), attached.subscribe(Reader::Engine))
        };
        let quick = std::thread::spawn(move || quick.map(|(_, d)| d[0]).collect::<Vec<u8>>());
        let chunk = ctrs_proto::MAX_OUTPUT_CHUNK;
        let output = move |engine: &Engine, byte: u8| engine.on_event(Event::Output { id: "slow", stream: Stream::Stdout, data: &vec![byte; chunk], time_ns: 0, carrier: Carrier::Own });
        let queued = (output::QUEUE_BYTES / chunk) as u8;
        for i in 0..queued {
            output(&engine, i);
        }
        let waiting = {
            let engine = engine.clone();
            std::thread::spawn(move || output(&engine, b'w'))
        };
        std::thread::sleep(Duration::from_millis(300));
        assert!(!waiting.is_finished(), "the next chunk on its own connection waits for the client");
        assert!(engine.with_exec("slow", |e| e.running).unwrap(), "with the engine free meanwhile");
        let reaped = std::time::Instant::now();
        engine.on_event(Event::Reaped { id: "slow" });
        waiting.join().unwrap();
        let waited = reaped.elapsed();
        assert!(waited >= output::GRACE - Duration::from_millis(50) && waited < output::GRACE + Duration::from_secs(2), "held for {waited:?}");
        engine.on_event(Event::Exited { id: "slow", code: 3, oom: false, carrier: Carrier::Own });
        assert_eq!(engine.with_exec("slow", |e| e.exit_code).unwrap(), Some(3));
        let mut slow = slow;
        assert_eq!(slow.by_ref().map(|(_, d)| d[0]).collect::<Vec<u8>>(), (0..queued).collect::<Vec<u8>>(), "what was queued, then the end: no hole");
        assert!(slow.cut(), "and the stream says it was cut");
        let mut all: Vec<u8> = (0..queued).collect();
        all.push(b'w');
        assert_eq!(quick.join().unwrap(), all, "the reader that kept up has every chunk");
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A stop, kill or `rm -f` gives the readers of a container's execs,
    /// as of its own process, `output::GRACE` and no longer, without word
    /// of the reaping, which an older agent never sends.
    #[test]
    fn a_stopped_containers_stalled_exec_client_holds_it_for_the_grace() {
        let root = std::env::temp_dir().join(format!("ctrs-stop-client-{}", random_hex(8)));
        let engine = Arc::new(Engine::boot(ctrs_image::Store::open(&root).unwrap()).unwrap());
        let slow = {
            let mut st = engine.lock();
            st.execs.insert("slow".into(), exec("slow", "c1", None, false));
            st.execs.get_mut("slow").unwrap().attached.subscribe(Reader::Client)
        };
        let output = |engine: &Engine| engine.on_event(Event::Output { id: "slow", stream: Stream::Stdout, data: &[0; 1 << 20], time_ns: 0, carrier: Carrier::Own });
        for _ in 0..output::QUEUE_BYTES >> 20 {
            output(&engine);
        }
        let waiting = {
            let engine = engine.clone();
            std::thread::spawn(move || output(&engine))
        };
        std::thread::sleep(Duration::from_millis(300));
        assert!(!waiting.is_finished());
        let stopped = std::time::Instant::now();
        engine.abandon_output("c1");
        waiting.join().unwrap();
        assert!(stopped.elapsed() < output::GRACE + Duration::from_secs(2), "held for {:?}", stopped.elapsed());
        assert_eq!(slow.count(), output::QUEUE_BYTES >> 20, "the queued chunks, then the end");
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }
}
