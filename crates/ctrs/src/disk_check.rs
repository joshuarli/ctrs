//! `ctrs engine check-disk` and `ctrs engine repair-disk`: the VM's data
//! disk, checked and repaired with the Mac's e2fsck while no engine uses it.
//! Both work on an APFS clone of the image, so the image itself is never
//! written. A repair puts its clone in place of the image only once the clone
//! checks clean, and keeps the image it replaces beside it.

#[cfg(target_os = "linux")]
use std::io;

#[cfg(target_os = "macos")]
pub(crate) use mac::{check, repair};

#[cfg(target_os = "linux")]
pub(crate) fn check() -> io::Result<()> {
    Err(linux())
}

#[cfg(target_os = "linux")]
pub(crate) fn repair() -> io::Result<()> {
    Err(linux())
}

#[cfg(target_os = "linux")]
fn linux() -> io::Error {
    io::Error::other("on Linux, containers' data is a directory of this machine's own filesystem, not a VM disk: check that filesystem with this machine's fsck")
}

#[cfg(target_os = "macos")]
mod mac {
    use std::fs::File;
    use std::io;
    use std::os::fd::OwnedFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use crate::docker_client::signals::{self, Handlers, RemovedOnSignal};
    use crate::guest::ext4;
    use crate::guest::host_volume::HEADROOM_BYTES;

    /// The image a repair replaces, beside the repaired one.
    const BACKUP: &str = "data.img.before-repair";

    /// The clones of the image that a check and a repair work on, beside it.
    const CHECK_COPY: &str = "data.img.check";
    const REPAIR_COPY: &str = "data.img.repair";

    /// Homebrew keeps e2fsprogs out of its PATH links, since macOS has tools
    /// of its own named like some of them; its prefix is `HOMEBREW_PREFIX`,
    /// by default /opt/homebrew on Apple silicon.
    const HOMEBREW_PREFIXES: [&str; 1] = ["/opt/homebrew"];

    /// `CLONE_NOFOLLOW` from sys/clonefile.h, which libc does not bind.
    const CLONE_NOFOLLOW: u32 = 0x0001;

    struct Target {
        image: PathBuf,
        e2fsck: PathBuf,
        _lock: OwnedFd,
    }

    fn target() -> io::Result<Target> {
        let root = ctrs_image::Store::default_root()?;
        let image = crate::guest::data_disk_image(&root);
        match image.symlink_metadata() {
            Ok(m) if m.is_file() => {}
            Ok(_) => return Err(io::Error::other(format!("{} is not a regular file", image.display()))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(io::Error::new(e.kind(), format!("there is no data disk at {}; the engine makes one when it first boots", image.display())));
            }
            Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", image.display()))),
        }
        let lock = crate::daemon::root_lock(&root).map_err(|e| match e.kind() {
            io::ErrorKind::AddrInUse => io::Error::new(e.kind(), format!("{e}; stop it with `ctrs engine stop` first")),
            _ => e,
        })?;
        let e2fsck = find_e2fsck().ok_or_else(|| io::Error::other("e2fsck was not found: install it with `brew install e2fsprogs`"))?;
        Ok(Target { image, e2fsck, _lock: lock })
    }

    fn find_e2fsck() -> Option<PathBuf> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let on_path = std::env::split_paths(&path).map(|dir| dir.join("e2fsck"));
        let prefixes = std::env::var_os("HOMEBREW_PREFIX").map(PathBuf::from).into_iter().chain(HOMEBREW_PREFIXES.map(PathBuf::from));
        let kegs = prefixes.map(|prefix| prefix.join("opt/e2fsprogs/sbin/e2fsck"));
        let mut candidates = on_path.chain(kegs);
        candidates.find(|p| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
    }

    pub(crate) fn check() -> io::Result<()> {
        let t = target()?;
        room_for_e2fsck(crate::data_disk::available(&File::open(&t.image)?)?)?;
        let _removed = removed_on_signal(&t.image, CHECK_COPY)?;
        eprintln!("ctrs: checking a copy of {} with {}", t.image.display(), t.e2fsck.display());
        match check_image(&t.e2fsck, &t.image)? {
            Checked::Clean => {
                println!("ctrs: e2fsck found no damage on the data disk, and it records no errors");
                Ok(())
            }
            Checked::RecordsErrors(summary) => Err(io::Error::other(format!(
                "e2fsck found no damage on the data disk, but it records {summary}, so the engine mounts it read-only: \
                 `ctrs engine repair-disk` clears the record"
            ))),
            Checked::Damaged => Err(io::Error::other(format!(
                "e2fsck found damage on the data disk, listed above: `ctrs engine repair-disk` repairs a copy of it, \
                 which may delete damaged files or move them to lost+found, and keeps the disk as it is now at {}",
                t.image.with_file_name(BACKUP).display()
            ))),
        }
    }

    pub(crate) fn repair() -> io::Result<()> {
        let t = target()?;
        room_for_e2fsck(crate::data_disk::available(&File::open(&t.image)?)?)?;
        let _removed = removed_on_signal(&t.image, REPAIR_COPY)?;
        let backup = t.image.with_file_name(BACKUP);
        eprintln!(
            "ctrs: repairing a copy of {} with {} -f -y, which may delete damaged files or move them to lost+found; the disk as it is now stays at {}",
            t.image.display(),
            t.e2fsck.display(),
            backup.display()
        );
        repair_image(&t.e2fsck, &t.image, &backup)?;
        println!(
            "ctrs: repaired the data disk. The disk as it was is at {}; it shares unchanged blocks with the repaired one, \
             so it takes space on the Mac only as the two differ. Delete it once containers run as they should.",
            backup.display()
        );
        Ok(())
    }

    /// Whether the Mac has room for what e2fsck writes to its clone of the
    /// image, which takes Mac space as it changes: the journal's replay, at
    /// most the 1 GiB journal, and a repair's fixes. With the Mac out of
    /// space those writes fail, and the check reports damage the disk does
    /// not have.
    fn room_for_e2fsck(available: u64) -> io::Result<()> {
        if available > HEADROOM_BYTES {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::StorageFull,
            format!(
                "the Mac's disk has {} free: free at least {} on it first, since e2fsck works on a copy of the data disk and writes to it",
                crate::data_disk::gib(available),
                crate::data_disk::gib(HEADROOM_BYTES)
            ),
        ))
    }

    /// Removes the clone `name` when a signal ends the command, as it may
    /// while e2fsck works on the clone; the signal then ends the process.
    fn removed_on_signal(image: &Path, name: &str) -> io::Result<RemovedOnSignal> {
        let (handlers, notes) = Handlers::install(&signals::TERMINATING)?;
        Ok(RemovedOnSignal::watch(handlers, notes, image.with_file_name(name)))
    }

    #[derive(Debug, PartialEq)]
    enum Checked {
        Clean,
        RecordsErrors(String),
        Damaged,
    }

    fn check_image(e2fsck: &Path, image: &Path) -> io::Result<Checked> {
        let copy = Scratch::clone_of(image, CHECK_COPY)?;
        // The kernel replays the journal when it mounts the disk; a check
        // without the replay reports what the journal would fix as damage.
        e2fsck_status(e2fsck, &["-p", "-E", "journal_only"], &copy.0)?;
        let status = e2fsck_status(e2fsck, &["-f", "-n"], &copy.0)?;
        let errors = ext4::recorded_errors(&mut File::open(&copy.0)?)?;
        Ok(match (status, errors) {
            (0, None) => Checked::Clean,
            (0, Some(errors)) => Checked::RecordsErrors(errors.summary()),
            _ => Checked::Damaged,
        })
    }

    fn repair_image(e2fsck: &Path, image: &Path, backup: &Path) -> io::Result<()> {
        if backup.symlink_metadata().is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} is there from an earlier repair: move it elsewhere, or delete it once its contents are not needed, then repair again", backup.display()),
            ));
        }
        let copy = Scratch::clone_of(image, REPAIR_COPY)?;
        let fixed = e2fsck_status(e2fsck, &["-f", "-y"], &copy.0)?;
        if fixed >= 4 {
            return Err(io::Error::other(format!("e2fsck left errors it could not fix (exit {fixed}); the data disk is unchanged")));
        }
        let status = e2fsck_status(e2fsck, &["-f", "-n"], &copy.0)?;
        if let Some(errors) = ext4::recorded_errors(&mut File::open(&copy.0)?)? {
            return Err(io::Error::other(format!("the repaired copy still records {}; the data disk is unchanged", errors.summary())));
        }
        if status != 0 {
            return Err(io::Error::other(format!("the repaired copy did not check clean (e2fsck -f -n exit {status}); the data disk is unchanged")));
        }
        // A crash at any step leaves data.img in place: the backup is a second
        // link to it until the rename replaces the image's name.
        std::fs::hard_link(image, backup)?;
        if let Err(e) = std::fs::rename(&copy.0, image) {
            // The backup is only a second name for the image here.
            let _ = std::fs::remove_file(backup);
            return Err(e);
        }
        Ok(())
    }

    /// e2fsck's exit status: 0 clean, 1 or 2 errors fixed, 4 errors left.
    /// 8 and above, or a signal, is a failure of e2fsck itself.
    fn e2fsck_status(e2fsck: &Path, args: &[&str], image: &Path) -> io::Result<i32> {
        let status = Command::new(e2fsck).args(args).arg(image).status()?;
        match status.code() {
            Some(code) if code < 8 => Ok(code),
            _ => Err(io::Error::other(format!("{} {} failed ({status})", e2fsck.display(), args.join(" ")))),
        }
    }

    /// A clone of the image beside it, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn clone_of(image: &Path, name: &str) -> io::Result<Scratch> {
            let path = image.with_file_name(name);
            match std::fs::remove_file(&path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            let cstr = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput));
            let (from, to) = (cstr(image)?, cstr(&path)?);
            // SAFETY: both are valid NUL-terminated paths.
            if unsafe { libc::clonefile(from.as_ptr(), to.as_ptr(), CLONE_NOFOLLOW) } != 0 {
                return Err(clone_error(image, &path, &io::Error::last_os_error()));
            }
            Ok(Scratch(path))
        }
    }

    fn clone_error(image: &Path, clone: &Path, e: &io::Error) -> io::Error {
        let advice = match (e.kind(), e.raw_os_error()) {
            (io::ErrorKind::StorageFull, _) => "; free space on the Mac's disk, then try again",
            (_, Some(libc::ENOTSUP)) => "; the data disk must be on an APFS volume",
            _ => "",
        };
        io::Error::new(e.kind(), format!("clone {} to {}: {e}{advice}", image.display(), clone.display()))
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const AFTER_JOURNAL_ABORT: &[u8; 1024] = include_bytes!("../../../guest/testdata/journal-abort.sb");
        const AFTER_REPAIR: &[u8; 1024] = include_bytes!("../../../guest/testdata/repaired.sb");

        /// A data root's `vm` directory with an image whose superblock records
        /// a journal abort, and an e2fsck stand-in that logs its arguments,
        /// exits as told, and on `-f -y` writes the repaired superblock when
        /// `repairs`.
        struct Fixture {
            dir: PathBuf,
            image: PathBuf,
            disk: Vec<u8>,
        }

        impl Fixture {
            fn new(fix_exit: i32, check_exit: i32, repairs: bool) -> Fixture {
                static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let dir = std::env::temp_dir().join(format!("ctrs-disk-check-{}-{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
                std::fs::create_dir_all(dir.join("vm")).unwrap();
                let mut disk = vec![0u8; 8192];
                disk[1024..2048].copy_from_slice(AFTER_JOURNAL_ABORT);
                disk[4096..4104].copy_from_slice(b"userdata");
                let image = dir.join("vm/data.img");
                std::fs::write(&image, &disk).unwrap();
                if repairs {
                    std::fs::write(dir.join("repaired.sb"), AFTER_REPAIR).unwrap();
                }
                let script = format!(
                    "#!/bin/sh\ndir=$(dirname \"$0\")\nprintf '%s\\n' \"$*\" >> \"$dir/calls\"\nfor image; do :; done\n\
                     case \"$1 $2\" in\n\
                     '-f -y') if test -f \"$dir/repaired.sb\"; then dd if=\"$dir/repaired.sb\" of=\"$image\" bs=1024 seek=1 conv=notrunc 2>/dev/null; fi; exit {fix_exit} ;;\n\
                     '-f -n') exit {check_exit} ;;\n\
                     esac\n"
                );
                std::fs::write(dir.join("e2fsck"), script).unwrap();
                std::fs::set_permissions(dir.join("e2fsck"), std::fs::Permissions::from_mode(0o755)).unwrap();
                Fixture { dir, image, disk }
            }

            fn e2fsck(&self) -> PathBuf {
                self.dir.join("e2fsck")
            }

            fn backup(&self) -> PathBuf {
                self.image.with_file_name(BACKUP)
            }

            fn calls(&self) -> Vec<String> {
                let calls = std::fs::read_to_string(self.dir.join("calls")).unwrap_or_default();
                calls.lines().map(|l| l.replace(&*self.dir.to_string_lossy(), "")).collect()
            }

            fn vm_dir(&self) -> Vec<String> {
                let mut names: Vec<String> = std::fs::read_dir(self.dir.join("vm")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
                names.sort();
                names
            }
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        #[test]
        fn e2fsck_needs_room_on_the_mac_for_its_copy() {
            assert!(room_for_e2fsck(HEADROOM_BYTES + 1).is_ok());
            let e = room_for_e2fsck(HEADROOM_BYTES).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::StorageFull);
            assert!(e.to_string().starts_with("the Mac's disk has 2.0 GiB free: free at least 2.0 GiB on it first"), "{e}");
        }

        #[test]
        fn a_check_replays_and_checks_a_copy_and_never_writes_the_disk() {
            let f = Fixture::new(0, 4, true);
            assert_eq!(check_image(&f.e2fsck(), &f.image).unwrap(), Checked::Damaged);
            assert_eq!(f.calls(), ["-p -E journal_only /vm/data.img.check", "-f -n /vm/data.img.check"]);
            assert_eq!(std::fs::read(&f.image).unwrap(), f.disk);
            assert_eq!(f.vm_dir(), ["data.img"]);
        }

        #[test]
        fn a_check_without_damage_still_reports_recorded_errors() {
            let f = Fixture::new(0, 0, false);
            assert_eq!(check_image(&f.e2fsck(), &f.image).unwrap(), Checked::RecordsErrors("4 errors, the last in ext4_journal_check_start (EIO)".into()));
            let mut repaired = f.disk.clone();
            repaired[1024..2048].copy_from_slice(AFTER_REPAIR);
            std::fs::write(&f.image, &repaired).unwrap();
            assert_eq!(check_image(&f.e2fsck(), &f.image).unwrap(), Checked::Clean);
        }

        #[test]
        fn a_repair_puts_the_checked_copy_in_place_and_keeps_the_disk() {
            use std::os::unix::fs::MetadataExt;
            let f = Fixture::new(1, 0, true);
            let inode = std::fs::metadata(&f.image).unwrap().ino();
            repair_image(&f.e2fsck(), &f.image, &f.backup()).unwrap();
            assert_eq!(std::fs::metadata(f.backup()).unwrap().ino(), inode, "the backup is the disk itself, not a copy");
            assert_eq!(f.calls(), ["-f -y /vm/data.img.repair", "-f -n /vm/data.img.repair"]);
            assert_eq!(std::fs::read(f.backup()).unwrap(), f.disk);
            let repaired = std::fs::read(&f.image).unwrap();
            assert_eq!(&repaired[1024..2048], AFTER_REPAIR);
            assert_eq!(&repaired[4096..4104], b"userdata");
            assert_eq!(ext4::recorded_errors(&mut File::open(&f.image).unwrap()).unwrap(), None);
            assert_eq!(f.vm_dir(), ["data.img", BACKUP]);
        }

        #[test]
        fn a_repair_that_does_not_check_clean_leaves_the_disk() {
            for (fix_exit, check_exit, repairs, reason) in [
                (4, 0, true, "e2fsck left errors it could not fix (exit 4)"),
                (1, 4, true, "did not check clean (e2fsck -f -n exit 4)"),
                (1, 0, false, "still records 4 errors"),
                (8, 0, true, "-f -y failed"),
            ] {
                let f = Fixture::new(fix_exit, check_exit, repairs);
                let e = repair_image(&f.e2fsck(), &f.image, &f.backup()).unwrap_err().to_string();
                assert!(e.contains(reason), "{e}");
                assert_eq!(std::fs::read(&f.image).unwrap(), f.disk, "{reason}");
                assert_eq!(f.vm_dir(), ["data.img"], "{reason}");
            }
        }

        #[test]
        fn a_repair_keeps_the_backup_of_an_earlier_one() {
            let f = Fixture::new(1, 0, true);
            std::fs::write(f.backup(), b"earlier").unwrap();
            let e = repair_image(&f.e2fsck(), &f.image, &f.backup()).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
            assert!(f.calls().is_empty());
            assert_eq!(std::fs::read(f.backup()).unwrap(), b"earlier");
            assert_eq!(std::fs::read(&f.image).unwrap(), f.disk);
        }

        #[test]
        fn a_clone_that_fails_for_want_of_space_says_to_free_space() {
            let (image, clone) = (Path::new("/data/vm/data.img"), Path::new("/data/vm/data.img.check"));
            let full = clone_error(image, clone, &io::Error::from_raw_os_error(libc::ENOSPC));
            assert_eq!(full.kind(), io::ErrorKind::StorageFull);
            assert!(full.to_string().contains("free space on the Mac's disk") && !full.to_string().contains("APFS"), "{full}");
            let unsupported = clone_error(image, clone, &io::Error::from_raw_os_error(libc::ENOTSUP)).to_string();
            assert!(unsupported.contains("must be on an APFS volume"), "{unsupported}");
            let denied = clone_error(image, clone, &io::Error::from_raw_os_error(libc::EACCES)).to_string();
            assert!(denied.starts_with("clone /data/vm/data.img to /data/vm/data.img.check: Permission denied") && !denied.contains(';'), "{denied}");
        }
    }
}
