//! The data disk's health as the host sees it. On a Mac, the errors the VM's
//! ext4 records in the disk image's superblock, which the host reads through
//! the same page cache the VM writes it to, and the free space of the volume
//! that holds the image. On Linux, containers' data is a directory of this
//! machine's filesystem, and only that filesystem going read-only is reported.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

#[cfg(target_os = "macos")]
use crate::guest::ext4;
#[cfg(target_os = "macos")]
use crate::guest::host_volume::HEADROOM_BYTES;

#[cfg(target_os = "macos")]
#[derive(Debug)]
pub(crate) struct Health {
    image: PathBuf,
    errors: Option<ext4::RecordedErrors>,
    host_available: u64,
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
pub(crate) struct Health {
    root: PathBuf,
    read_only: bool,
}

/// What needs the user's attention, one variant per condition, so a watcher
/// can tell a condition that persists from one that is new.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Condition {
    #[cfg(target_os = "macos")]
    RecordsErrors,
    #[cfg(target_os = "macos")]
    HostFull,
    #[cfg(target_os = "linux")]
    ReadOnly,
}

#[derive(Debug)]
pub(crate) struct Warning {
    pub(crate) condition: Condition,
    text: String,
}

impl fmt::Display for Warning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl Health {
    #[cfg(target_os = "macos")]
    pub(crate) fn inspect(root: &Path) -> io::Result<Health> {
        let image = crate::guest::data_disk_image(root);
        let mut file = std::fs::File::open(&image)?;
        let errors = ext4::recorded_errors(&mut file)?;
        let host_available = available(&file)?;
        Ok(Health { image, errors, host_available })
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn inspect(root: &Path) -> io::Result<Health> {
        let file = std::fs::File::open(root)?;
        Ok(Health { root: root.to_owned(), read_only: statvfs(&file)?.f_flag & libc::ST_RDONLY != 0 })
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn warnings(&self) -> Vec<Warning> {
        let mut warnings = Vec::new();
        if let Some(errors) = &self.errors {
            warnings.push(Warning {
                condition: Condition::RecordsErrors,
                text: format!(
                    "the VM's data disk records {}: files on it may be damaged, and the engine mounts it read-only until it is repaired, \
                     so containers cannot start or write. Stop the engine with `ctrs engine stop`, then run `ctrs engine check-disk`",
                    errors.summary()
                ),
            });
        }
        if self.host_available <= HEADROOM_BYTES {
            warnings.push(Warning {
                condition: Condition::HostFull,
                text: format!(
                    "the Mac's disk has {} free, and ctrs leaves {} of it unused so that the VM's data disk never fails a write: \
                     writes in containers fail with \"no space left on device\" until space is freed on the Mac, \
                     or unused images, containers and volumes are removed. Should the Mac run out of space entirely, \
                     the VM's writes wait for space, and so would engine operations that need the VM, so docker run, start, exec, pull and build \
                     fail at once with this reason until there is space",
                    gib(self.host_available),
                    gib(HEADROOM_BYTES)
                ),
            });
        }
        warnings
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn warnings(&self) -> Vec<Warning> {
        if !self.read_only {
            return Vec::new();
        }
        vec![Warning {
            condition: Condition::ReadOnly,
            text: format!("the filesystem that holds {} is read-only, so containers cannot start or write; check it with this machine's own tools", self.root.display()),
        }]
    }

    /// `CtrsDataDisk` in `/info`.
    #[cfg(target_os = "macos")]
    pub(crate) fn json(&self) -> Value {
        let record = |r: &ext4::ErrorRecord| {
            let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(r.unix_secs);
            json!({"Time": crate::daemon::time::rfc3339(time), "Function": r.function, "Error": ext4::error_code_name(r.code)})
        };
        json!({
            "Image": self.image.display().to_string(),
            "HostAvailableBytes": self.host_available,
            "HostHeadroomBytes": HEADROOM_BYTES,
            "Errors": self.errors.as_ref().map(|e| json!({"Count": e.count, "First": e.first.as_ref().map(record), "Last": e.last.as_ref().map(record)})),
        })
    }

    /// `CtrsDataDisk` in `/info`.
    #[cfg(target_os = "linux")]
    pub(crate) fn json(&self) -> Value {
        json!({"Root": self.root.display().to_string(), "ReadOnly": self.read_only})
    }
}

/// Refuses work that needs the VM to write while the Mac's volume that holds
/// the data disk is within the headroom. The guest then fails the write with
/// ENOSPC at once, unless the Mac has run out of space entirely: its writes
/// wait for space, and the agent, which makes a container's directories on
/// the data disk itself, would wait with them and answer no other request.
#[cfg(target_os = "macos")]
pub(crate) fn check_writable(root: &Path) -> io::Result<()> {
    let Ok(image) = std::fs::File::open(crate::guest::data_disk_image(root)) else { return Ok(()) };
    let host_available = available(&image)?;
    if host_available > HEADROOM_BYTES {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::StorageFull,
        format!(
            "{}: the Mac's disk has {} free, and ctrs leaves {} of it unused so that the VM's data disk never fails a write; \
             free space on the Mac, or remove unused images, containers and volumes",
            io::Error::from_raw_os_error(libc::ENOSPC),
            gib(host_available),
            gib(HEADROOM_BYTES)
        ),
    ))
}

#[cfg(target_os = "linux")]
pub(crate) fn check_writable(_root: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(target_os = "macos")]
pub(crate) fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / f64::from(1u32 << 30))
}

fn statvfs(file: &std::fs::File) -> io::Result<libc::statvfs> {
    use std::os::fd::AsRawFd;
    let mut space = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `space` is writable; fstatvfs initializes it on success for this open descriptor.
    if unsafe { libc::fstatvfs(file.as_raw_fd(), space.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstatvfs returned success.
    Ok(unsafe { space.assume_init() })
}

#[cfg(target_os = "macos")]
pub(crate) fn available(file: &std::fs::File) -> io::Result<u64> {
    let space = statvfs(file)?;
    Ok(u64::from(space.f_bavail).saturating_mul(space.f_frsize))
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    const AFTER_JOURNAL_ABORT: &[u8; 1024] = include_bytes!("../../../guest/testdata/journal-abort.sb");

    fn health(errors: bool, host_available: u64) -> Health {
        let errors = errors.then(|| {
            let mut disk = vec![0u8; 2048];
            disk[1024..].copy_from_slice(AFTER_JOURNAL_ABORT);
            ext4::recorded_errors(&mut io::Cursor::new(disk)).unwrap().unwrap()
        });
        Health { image: PathBuf::from("/data/vm/data.img"), errors, host_available }
    }

    fn conditions(h: &Health) -> Vec<Condition> {
        h.warnings().iter().map(|w| w.condition).collect()
    }

    #[test]
    fn a_healthy_disk_on_a_roomy_volume_warns_of_nothing() {
        let h = health(false, 100 << 30);
        assert!(h.warnings().is_empty());
        assert_eq!(h.json()["Errors"], Value::Null);
        assert_eq!(h.json()["HostAvailableBytes"], 100u64 << 30);
        assert_eq!(h.json()["HostHeadroomBytes"], HEADROOM_BYTES);
    }

    #[test]
    fn recorded_errors_send_the_user_to_check_disk() {
        let h = health(true, 100 << 30);
        assert_eq!(conditions(&h), [Condition::RecordsErrors]);
        let text = h.warnings()[0].to_string();
        assert!(text.contains("4 errors, the last in ext4_journal_check_start (EIO)"), "{text}");
        assert!(text.contains("`ctrs engine stop`, then run `ctrs engine check-disk`"), "{text}");
        assert_eq!(
            h.json()["Errors"],
            json!({
                "Count": 4,
                "First": {"Time": "2026-12-05T14:37:46.000000000Z", "Function": "ext4_reserve_inode_write", "Error": "EROFS"},
                "Last": {"Time": "2026-12-05T14:37:46.000000000Z", "Function": "ext4_journal_check_start", "Error": "EIO"},
            })
        );
    }

    #[test]
    fn a_volume_within_the_headroom_blocks_container_writes() {
        assert!(conditions(&health(false, HEADROOM_BYTES + 1)).is_empty());
        let h = health(false, HEADROOM_BYTES);
        assert_eq!(conditions(&h), [Condition::HostFull]);
        assert!(h.warnings()[0].to_string().starts_with("the Mac's disk has 2.0 GiB free, and ctrs leaves 2.0 GiB of it unused"));
        assert_eq!(conditions(&health(true, 0)), [Condition::RecordsErrors, Condition::HostFull]);
    }

    #[test]
    fn the_superblock_and_free_space_are_read_from_the_image_in_the_data_root() {
        let root = std::env::temp_dir().join(format!("ctrs-data-disk-health-{}", std::process::id()));
        std::fs::create_dir_all(root.join("vm")).unwrap();
        let mut disk = vec![0u8; 2048];
        disk[1024..].copy_from_slice(AFTER_JOURNAL_ABORT);
        std::fs::write(root.join("vm/data.img"), &disk).unwrap();
        let h = Health::inspect(&root).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(h.image, root.join("vm/data.img"));
        assert_eq!(h.errors.unwrap().count, 4);
        assert!(h.host_available > 0);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_read_only_data_root_is_reported() {
        let h = Health { root: PathBuf::from("/var/lib/ctrs"), read_only: true };
        assert_eq!(h.warnings().iter().map(|w| w.condition).collect::<Vec<_>>(), [Condition::ReadOnly]);
        assert!(h.warnings()[0].to_string().starts_with("the filesystem that holds /var/lib/ctrs is read-only"));
        assert_eq!(h.json(), json!({"Root": "/var/lib/ctrs", "ReadOnly": true}));
        assert!(Health { root: PathBuf::from("/var/lib/ctrs"), read_only: false }.warnings().is_empty());
    }

    #[test]
    fn a_writable_data_root_is_inspected_as_writable() {
        let root = std::env::temp_dir();
        assert!(!Health::inspect(&root).unwrap().read_only);
    }
}
