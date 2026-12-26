//! The VM's data disk: mounted read-only while it records errors, its new
//! blocks held to the host's free space, and its failures explained.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::host_volume::{DIR_PARAMETER, HEADROOM_BYTES};
use super::ext4::{self, RecordedErrors};
use super::sys;

const DEVICE: &str = "/dev/vda";
const RESERVED_CLUSTERS: &str = "/sys/fs/ext4/vda/reserved_clusters";
const DELAYED_BLOCKS: &str = "/sys/fs/ext4/vda/delayed_allocation_blocks";
const ERRORS_COUNT: &str = "/sys/fs/ext4/vda/errors_count";
const GUARD_PERIOD: Duration = Duration::from_secs(1);
const REOPEN_ALLOWANCE: u64 = 256 << 20;

pub(super) enum Mounted {
    Writable,
    ReadOnly(RecordedErrors),
}

/// Mounts the data disk read-write unless its superblock records errors,
/// before the journal replays or after it: replay moves an error the journal
/// recorded into the superblock.
pub(super) fn mount() -> io::Result<Mounted> {
    let recorded = recorded_errors()?;
    let read_only = if recorded.is_some() { libc::MS_RDONLY } else { 0 };
    // noinit_itable: the disk is made with lazy inode tables; zeroing them in
    // the background would only write gigabytes of zeros to the host.
    sys::mount(c"/dev/vda", c"/var/lib/ctrs", c"ext4", libc::MS_NOATIME | read_only, Some(c"noinit_itable"))?;
    if let Some(errors) = recorded {
        return Ok(Mounted::ReadOnly(errors));
    }
    let Some(errors) = recorded_errors()? else { return Ok(Mounted::Writable) };
    sys::mount(c"/dev/vda", c"/var/lib/ctrs", c"ext4", libc::MS_REMOUNT | libc::MS_RDONLY | libc::MS_NOATIME, None)?;
    Ok(Mounted::ReadOnly(errors))
}

fn recorded_errors() -> io::Result<Option<RecordedErrors>> {
    ext4::recorded_errors(&mut File::open(DEVICE)?)
}

/// Whether the mounted data filesystem is read-only or has met an error since
/// it was mounted; its free-block bitmaps may then be wrong.
pub(super) fn degraded() -> bool {
    let read_only = statvfs(Path::new(super::DATA)).is_ok_and(|s| s.f_flag & libc::ST_RDONLY != 0);
    read_only || read_number(ERRORS_COUNT).is_ok_and(|n| n > 0)
}

/// The error's text with those of its causes: tar-rs's says which file, and
/// only its cause why.
fn with_causes(error: &io::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.get_ref().and_then(std::error::Error::source);
    while let Some(e) = cause {
        let why = e.to_string();
        if !text.ends_with(&why) {
            text.push_str(": ");
            text.push_str(&why);
        }
        cause = e.source();
    }
    text
}

/// The error's text, and what the data disk's state says about it.
pub(super) fn explain(error: &io::Error) -> String {
    let observed = if super::transport::is_host_process() {
        Observed::Host { read_only: statvfs(Path::new(super::DATA)).is_ok_and(|s| s.f_flag & libc::ST_RDONLY != 0) }
    } else {
        Observed::Vm { degraded: degraded(), host_available: host_dir().and_then(|dir| available(&dir).ok()) }
    };
    match advice(Failure::of(error), &observed) {
        Some(advice) => format!("{}: {advice}", with_causes(error)),
        None => with_causes(error),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Failure {
    ReadOnly,
    Io,
    NoSpace,
    Other,
}

impl Failure {
    fn of(error: &io::Error) -> Failure {
        match (error.kind(), error.raw_os_error()) {
            (io::ErrorKind::ReadOnlyFilesystem, _) => Failure::ReadOnly,
            (io::ErrorKind::StorageFull, _) => Failure::NoSpace,
            (_, Some(libc::EIO)) => Failure::Io,
            _ => Failure::Other,
        }
    }
}

#[derive(Debug)]
enum Observed {
    Vm { degraded: bool, host_available: Option<u64> },
    Host { read_only: bool },
}

fn advice(failure: Failure, observed: &Observed) -> Option<String> {
    match (observed, failure) {
        (Observed::Vm { degraded: true, .. }, Failure::ReadOnly | Failure::Io) => Some(
            "the VM's data disk is read-only because ext4 recorded an error on it, such as a write the Mac could not store when its disk was full; \
             containers cannot start or write until it is repaired: stop the engine with `ctrs engine stop`, then run `ctrs engine check-disk`"
                .to_owned(),
        ),
        (Observed::Vm { host_available: Some(available), .. }, Failure::NoSpace) => Some(format!(
            "the Mac's disk has {} free, and ctrs leaves {} of it unused so that the VM's data disk never fails a write; \
             free space on the Mac, or remove unused images, containers and volumes",
            gib(*available),
            gib(HEADROOM_BYTES)
        )),
        (Observed::Host { read_only: true }, Failure::ReadOnly | Failure::Io) => {
            Some(format!("the filesystem that holds {} on this machine is read-only; check it with this machine's own tools", super::DATA))
        }
        (Observed::Host { .. }, Failure::NoSpace) => Some(format!("the filesystem that holds {} on this machine is full", super::DATA)),
        _ => None,
    }
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / f64::from(1u32 << 30))
}

fn host_dir() -> Option<PathBuf> {
    std::env::var_os(DIR_PARAMETER).map(|dir| guest_path(&dir))
}

fn guest_path(host_dir: &OsStr) -> PathBuf {
    let host_dir = Path::new(host_dir);
    Path::new(super::MAC_SHARE).join(host_dir.strip_prefix("/").unwrap_or(host_dir))
}

fn statvfs(path: &Path) -> io::Result<libc::statvfs> {
    let c = sys::cstr(path)?;
    let mut st = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `c` is a valid NUL-terminated path and `st` is writable; statvfs initializes it on success.
    if unsafe { libc::statvfs(c.as_ptr(), st.as_mut_ptr()) } != 0 {
        let e = io::Error::last_os_error();
        return Err(io::Error::new(e.kind(), format!("statvfs {}: {e}", path.display())));
    }
    // SAFETY: statvfs returned success.
    Ok(unsafe { st.assume_init() })
}

/// Apple's virtiofs server reports its volume's transfer size as the block
/// size and counts blocks in `f_frsize` units, as POSIX defines them.
fn available(path: &Path) -> io::Result<u64> {
    let st = statvfs(path)?;
    Ok(st.f_bavail.saturating_mul(st.f_frsize))
}

fn read_number(path: &str) -> io::Result<u64> {
    let text = std::fs::read_to_string(path)?;
    text.trim().parse().map_err(|_| io::Error::new(io::ErrorKind::InvalidData, format!("{path}: {}", text.trim())))
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    host_available: u64,
    free: u64,
    dirty: u64,
    cluster_bytes: u64,
    clusters: u64,
}

fn sample(host: &Path, cluster_bytes: u64) -> io::Result<Sample> {
    let host_available = available(host)?;
    let data = statvfs(Path::new(super::DATA))?;
    let block = data.f_frsize;
    Ok(Sample {
        host_available,
        free: data.f_bfree * block,
        dirty: read_number(DELAYED_BLOCKS)? * block,
        cluster_bytes,
        clusters: data.f_blocks * block / cluster_bytes,
    })
}

/// Ext4's `reserved_clusters` that keeps the guest's new blocks, its dirty
/// ones included, within the host's free space less the headroom. Ext4 holds
/// those clusters back from every writer, root's too, and fails the write
/// with ENOSPC; the kernel refuses a value of the whole filesystem or more.
fn reserve_clusters(s: &Sample, floor: u64) -> u64 {
    let writable = s.host_available.saturating_sub(HEADROOM_BYTES).saturating_sub(s.dirty);
    let held_back = s.free.saturating_sub(writable);
    held_back.div_ceil(s.cluster_bytes).max(floor).min(s.clusters.saturating_sub(1))
}

fn allowance(s: &Sample, reserved: u64) -> u64 {
    s.free.saturating_sub(reserved.saturating_mul(s.cluster_bytes))
}

/// Holds the data disk's new blocks to the host's free space less the
/// headroom, from a child of its own, so a slow host share never stalls the
/// agent.
pub(super) fn guard() {
    let Some(host) = host_dir() else {
        eprintln!("ctrs-init: the host named no directory for the data disk, so its writes are not held to the Mac's free space");
        return;
    };
    let cluster_bytes = match File::open(DEVICE).and_then(|mut d| ext4::geometry(&mut d)) {
        Ok(g) => g.cluster_bytes,
        Err(e) => {
            eprintln!("ctrs-init: data disk geometry: {e}; its writes are not held to the Mac's free space");
            return;
        }
    };
    // SAFETY: PID 1 is single-threaded here; the child reads statistics,
    // writes one sysfs file, sleeps and prints, and never returns.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        eprintln!("ctrs-init: data disk guard: {}", io::Error::last_os_error());
    } else if pid == 0 {
        // SAFETY: closing every descriptor but stdio in this child only.
        unsafe { libc::syscall(libc::SYS_close_range, 3, libc::c_uint::MAX, 0) };
        hold(&host, cluster_bytes);
    }
}

fn hold(host: &Path, cluster_bytes: u64) -> ! {
    let floor = match read_number(RESERVED_CLUSTERS) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("ctrs-init: data disk guard: {e}");
            // SAFETY: leaving the forked child without running the parent's destructors.
            unsafe { libc::_exit(1) }
        }
    };
    let mut reserved = floor;
    let mut blocked = false;
    let mut announced = false;
    let mut last_error: Option<String> = None;
    loop {
        match sample(host, cluster_bytes) {
            Ok(s) => {
                last_error = None;
                let target = reserve_clusters(&s, floor);
                if target != reserved {
                    match std::fs::write(RESERVED_CLUSTERS, target.to_string()) {
                        Ok(()) => reserved = target,
                        Err(e) => report(&mut last_error, format!("{RESERVED_CLUSTERS}: {e}")),
                    }
                }
                let left = allowance(&s, reserved);
                if !announced {
                    eprintln!(
                        "ctrs-init: writes to the data disk stop {} short of filling the Mac's disk, which has {} free",
                        gib(HEADROOM_BYTES),
                        gib(s.host_available)
                    );
                    announced = true;
                }
                if !blocked && left == 0 {
                    eprintln!("ctrs-init: the Mac's disk has {} free: writes to the data disk fail with ENOSPC until there is more", gib(s.host_available));
                    blocked = true;
                } else if blocked && left >= REOPEN_ALLOWANCE {
                    eprintln!("ctrs-init: the Mac's disk has {} free: the data disk takes writes again", gib(s.host_available));
                    blocked = false;
                }
            }
            Err(e) => report(&mut last_error, e.to_string()),
        }
        std::thread::sleep(GUARD_PERIOD);
    }
}

fn report(last: &mut Option<String>, message: String) {
    if last.as_deref() != Some(message.as_str()) {
        eprintln!("ctrs-init: data disk guard: {message}");
        *last = Some(message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;
    const CLUSTER: u64 = 4096;
    const FLOOR: u64 = 4096;

    fn sample(host_available: u64, free: u64, dirty: u64) -> Sample {
        Sample { host_available, free, dirty, cluster_bytes: CLUSTER, clusters: (1u64 << 40) / CLUSTER }
    }

    #[test]
    fn a_host_with_room_for_the_whole_disk_leaves_the_kernel_default() {
        let s = sample(2048 * GIB, 900 * GIB, GIB);
        assert_eq!(reserve_clusters(&s, FLOOR), FLOOR);
    }

    #[test]
    fn the_guest_may_fill_the_host_only_to_the_headroom() {
        let s = sample(177 * GIB, 1000 * GIB, 0);
        let reserved = reserve_clusters(&s, FLOOR);
        assert_eq!(allowance(&s, reserved), 175 * GIB, "1 TiB free in the guest, 177 GiB on the host");
    }

    #[test]
    fn dirty_pages_count_against_the_host_before_they_reach_it() {
        let s = sample(10 * GIB, 1000 * GIB, 3 * GIB);
        assert_eq!(allowance(&s, reserve_clusters(&s, FLOOR)), 5 * GIB);
    }

    #[test]
    fn below_the_headroom_the_guest_may_allocate_nothing() {
        for host in [0, GIB, HEADROOM_BYTES] {
            let s = sample(host, 1000 * GIB, 0);
            assert_eq!(allowance(&s, reserve_clusters(&s, FLOOR)), 0, "host {host}");
        }
        let s = sample(HEADROOM_BYTES + GIB, 1000 * GIB, 2 * GIB);
        assert_eq!(allowance(&s, reserve_clusters(&s, FLOOR)), 0, "dirty pages already spend what is left");
    }

    #[test]
    fn the_reserve_never_reaches_the_whole_filesystem() {
        let s = Sample { host_available: 0, free: 1 << 40, dirty: 0, cluster_bytes: CLUSTER, clusters: (1u64 << 40) / CLUSTER };
        assert_eq!(reserve_clusters(&s, FLOOR), s.clusters - 1);
    }

    #[test]
    fn the_allowance_never_exceeds_the_hosts_free_space_less_the_headroom() {
        for cluster in [1024, 4096, 65536] {
            for host in [0, 1, 4095, 2 * GIB + 1, 3 * GIB + 12345, 177 * GIB + 7] {
                for free in [0, 1, 4097, GIB - 1, 900 * GIB + 3] {
                    for dirty in [0, 1, 4096 * 3 + 5, GIB] {
                        let s = Sample { host_available: host, free, dirty, cluster_bytes: cluster, clusters: (1u64 << 40) / cluster };
                        let reserved = reserve_clusters(&s, FLOOR);
                        let writable = host.saturating_sub(HEADROOM_BYTES).saturating_sub(dirty);
                        assert!(allowance(&s, reserved) <= writable, "{s:?} reserved {reserved}");
                        assert!(reserved >= FLOOR && reserved < s.clusters, "{s:?} reserved {reserved}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_read_only_disk_explains_itself_and_names_the_repair() {
        let vm = Observed::Vm { degraded: true, host_available: Some(100 * GIB) };
        for failure in [Failure::ReadOnly, Failure::Io] {
            let text = advice(failure, &vm).expect("a degraded disk explains its failures");
            assert!(text.contains("read-only") && text.contains("ctrs engine stop") && text.contains("ctrs engine check-disk"), "{text}");
        }
        assert_eq!(advice(Failure::Other, &vm), None);
        assert_eq!(advice(Failure::ReadOnly, &Observed::Vm { degraded: false, host_available: None }), None);
    }

    #[test]
    fn no_space_in_the_vm_names_the_hosts_free_space_and_the_headroom() {
        let text = advice(Failure::NoSpace, &Observed::Vm { degraded: false, host_available: Some(1_932_735_283) }).unwrap();
        assert!(text.contains("the Mac's disk has 1.8 GiB free") && text.contains("leaves 2.0 GiB of it unused"), "{text}");
        assert_eq!(advice(Failure::NoSpace, &Observed::Vm { degraded: false, host_available: None }), None);
    }

    #[test]
    fn a_linux_host_names_its_own_filesystem() {
        let text = advice(Failure::ReadOnly, &Observed::Host { read_only: true }).unwrap();
        assert!(text.contains("/var/lib/ctrs") && text.contains("read-only"), "{text}");
        assert!(advice(Failure::NoSpace, &Observed::Host { read_only: false }).unwrap().contains("is full"));
        assert_eq!(advice(Failure::ReadOnly, &Observed::Host { read_only: false }), None);
    }

    #[test]
    fn errors_are_classified_by_kind_or_errno() {
        assert_eq!(Failure::of(&io::Error::from_raw_os_error(libc::EROFS)), Failure::ReadOnly);
        assert_eq!(Failure::of(&io::Error::from_raw_os_error(libc::ENOSPC)), Failure::NoSpace);
        assert_eq!(Failure::of(&io::Error::from_raw_os_error(libc::EIO)), Failure::Io);
        assert_eq!(Failure::of(&io::Error::new(io::ErrorKind::ReadOnlyFilesystem, "mkdir upper: Read-only file system")), Failure::ReadOnly);
        assert_eq!(Failure::of(&io::Error::from_raw_os_error(libc::ENOENT)), Failure::Other);
    }

    #[test]
    fn the_host_directory_is_reached_through_the_share() {
        assert_eq!(guest_path(OsStr::new("/Users/me/.local/share/ctrs/data/vm")), Path::new("/mnt/mac/Users/me/.local/share/ctrs/data/vm"));
    }

    /// tar-rs keeps why an entry can't be unpacked out of its error's text.
    #[test]
    fn an_unpack_that_fails_says_why() {
        let dest = std::env::temp_dir().join(format!("ctrs-causes-{}", std::process::id()));
        std::fs::create_dir_all(dest.join("f/in the way")).unwrap();
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        (h.set_size(0), h.set_mode(0o644), h.set_uid(0), h.set_gid(0), h.set_mtime(0));
        b.append_data(&mut h, "f", &[][..]).unwrap();
        let bytes = b.into_inner().unwrap();
        let error = tar::Archive::new(&bytes[..]).entries().unwrap().next().unwrap().unwrap().unpack_in(&dest).unwrap_err();
        std::fs::remove_dir_all(&dest).unwrap();
        assert!(!error.to_string().contains("Is a directory"));
        let said = explain(&error);
        assert!(said.contains(&error.to_string()) && said.ends_with("Is a directory (os error 21)"), "{said}");
        assert_eq!(with_causes(&io::Error::from_raw_os_error(libc::ENOENT)), "No such file or directory (os error 2)");
    }
}
