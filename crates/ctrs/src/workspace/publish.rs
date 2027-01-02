//! Writes guest changes below one host directory. Every path is opened from
//! that directory without following links, and each replaced file is checked
//! after it has been moved aside, so a late host edit is put back.
use super::manifest::{Changes, Entry, Manifest, Record, digest};
use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Starts the name of the entry being moved between the staging directory and the tree.
const MOVING: &str = "moving.";
/// A file still being written.
const PARTIAL: &str = "partial";

/// The staging name of `path`'s entry while it moves, so that a rerun can
/// tell which path a leftover belongs to.
fn moving(path: &str) -> io::Result<String> {
    Ok(format!("{MOVING}{}", digest(path.as_bytes(), None)?))
}

#[derive(Clone, Copy)]
enum Rename {
    /// Fails when the destination exists.
    New,
    Swap,
}

fn cstr(name: &str) -> io::Result<CString> {
    Ok(CString::new(name)?)
}

fn check(result: libc::c_int) -> io::Result<()> {
    if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

fn open_at(dir: &File, name: &str, flags: libc::c_int) -> io::Result<File> {
    let name = cstr(name)?;
    // SAFETY: a live directory descriptor and a NUL-terminated name.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0o600 as libc::c_uint) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor that nothing else owns.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn open_dir(dir: &File, name: &str) -> io::Result<File> {
    open_at(dir, name, libc::O_RDONLY | libc::O_DIRECTORY)
}

fn make_dir(dir: &File, name: &str) -> io::Result<()> {
    let name = cstr(name)?;
    // SAFETY: a live directory descriptor and a NUL-terminated name.
    check(unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) })
}

fn unlink(dir: &File, name: &str, flags: libc::c_int) -> io::Result<()> {
    let name = cstr(name)?;
    // SAFETY: a live directory descriptor and a NUL-terminated name.
    check(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) })
}

fn rename(from: &File, old: &str, to: &File, new: &str, how: Rename) -> io::Result<()> {
    let (old, new) = (cstr(old)?, cstr(new)?);
    let (from, to) = (from.as_raw_fd(), to.as_raw_fd());
    #[cfg(target_os = "macos")]
    // SAFETY: live directory descriptors and NUL-terminated names.
    let result = unsafe {
        libc::renameatx_np(from, old.as_ptr(), to, new.as_ptr(), match how { Rename::New => libc::RENAME_EXCL, Rename::Swap => libc::RENAME_SWAP })
    };
    #[cfg(target_os = "linux")]
    // SAFETY: as above. Rust's bundled musl has no renameat2 wrapper.
    let result = unsafe {
        let flags = match how { Rename::New => libc::RENAME_NOREPLACE, Rename::Swap => libc::RENAME_EXCHANGE };
        libc::syscall(libc::SYS_renameat2, from, old.as_ptr(), to, new.as_ptr(), flags) as libc::c_int
    };
    check(result)
}

fn read_link(dir: &File, name: &str) -> io::Result<String> {
    let name = cstr(name)?;
    let mut target = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: the buffer is writable for the length given.
    let n = unsafe { libc::readlinkat(dir.as_raw_fd(), name.as_ptr(), target.as_mut_ptr().cast(), target.len()) };
    target.truncate(usize::try_from(n).map_err(|_| io::Error::last_os_error())?);
    String::from_utf8(target).map_err(io::Error::other)
}

/// What `name` holds now; `None` when nothing does.
fn entry(dir: &File, name: &str) -> io::Result<Option<Entry>> {
    let c = cstr(name)?;
    // SAFETY: stat is a plain C struct; all zeroes is a valid value.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: a live descriptor, a NUL-terminated name and a live stat buffer.
    if let Err(e) = check(unsafe { libc::fstatat(dir.as_raw_fd(), c.as_ptr(), &mut stat, libc::AT_SYMLINK_NOFOLLOW) }) {
        return if e.kind() == io::ErrorKind::NotFound { Ok(None) } else { Err(e) };
    }
    Ok(Some(match stat.st_mode & libc::S_IFMT {
        libc::S_IFDIR => Entry::Dir { mode: u32::from(stat.st_mode & 0o777) },
        libc::S_IFLNK => Entry::Link { target: read_link(dir, name)? },
        libc::S_IFREG => {
            let file = open_at(dir, name, libc::O_RDONLY | libc::O_NONBLOCK)?;
            Entry::File { mode: file.metadata()?.permissions().mode() & 0o777, sha256: digest(file, None)? }
        }
        _ => Entry::Special,
    }))
}

/// A host directory and its private staging directory.
pub(super) struct Target {
    root: File,
    stage: File,
    stage_name: String,
    stage_path: PathBuf,
}

impl Target {
    /// Opens the staging directory, clearing what an interrupted run left.
    pub(super) fn open(directory: &Path, stage_name: String, record: &Record) -> io::Result<Target> {
        let root = File::options().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(directory)?;
        match make_dir(&root, &stage_name) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        let target = Target { stage: open_dir(&root, &stage_name)?, stage_path: directory.join(&stage_name), root, stage_name };
        for name in target.names()?.iter().filter(|name| name.starts_with(MOVING)) {
            let Some(left) = entry(&target.stage, name)? else { continue };
            if !record.expects(|path| moving(path).is_ok_and(|n| n == *name), &left) {
                return Err(io::Error::other(format!("an interrupted transfer moved a newer host file to {}; put it back or remove it", target.stage_path.join(name).display())));
            }
            unlink(&target.stage, name, 0)?;
        }
        target.clear()?;
        Ok(target)
    }

    fn names(&self) -> io::Result<Vec<String>> {
        std::fs::read_dir(&self.stage_path)?
            .map(|child| child?.file_name().into_string().map_err(|_| io::Error::other("unexpected file in the staging directory"))).collect()
    }

    fn clear(&self) -> io::Result<()> {
        for name in self.names()?.iter().filter(|name| !name.starts_with(MOVING)) {
            unlink(&self.stage, name, 0)?;
        }
        Ok(())
    }

    /// Removes the staging directory; one still holding a host file stays.
    pub(super) fn close(self) -> io::Result<()> {
        self.clear()?;
        unlink(&self.root, &self.stage_name, libc::AT_REMOVEDIR)
            .map_err(|e| io::Error::new(e.kind(), format!("remove {}: {e}", self.stage_path.display())))
    }

    /// A new staged file for content with this digest; `None` once there is one.
    pub(super) fn stage(&self, sha256: &str) -> io::Result<Option<File>> {
        match open_at(&self.stage, sha256, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(None),
            opened => opened.map(Some),
        }
    }

    fn parent<'p>(&self, path: &'p str) -> io::Result<(File, &'p str)> {
        let mut dir = self.root.try_clone()?;
        let mut parts = path.split('/');
        let name = parts.next_back().unwrap_or(path);
        for part in parts {
            dir = open_dir(&dir, part)?;
        }
        Ok((dir, name))
    }

    /// Makes `value` complete and durable as `moving`, ready to enter the tree.
    fn prepare(&self, moving: &str, value: &Entry) -> io::Result<()> {
        match value {
            Entry::File { mode, sha256 } => {
                let mut data = open_at(&self.stage, sha256, libc::O_RDONLY)?;
                let mut file = open_at(&self.stage, PARTIAL, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)?;
                io::copy(&mut data, &mut file)?;
                file.set_permissions(PermissionsExt::from_mode(*mode))?;
                file.sync_all()?;
                rename(&self.stage, PARTIAL, &self.stage, moving, Rename::New)
            }
            Entry::Link { target } => {
                let (target, name) = (cstr(target)?, cstr(moving)?);
                // SAFETY: a live directory descriptor and NUL-terminated strings.
                check(unsafe { libc::symlinkat(target.as_ptr(), self.stage.as_raw_fd(), name.as_ptr()) })
            }
            Entry::Dir { .. } | Entry::Special => Err(io::Error::other("only files and links are staged")),
        }
    }

    /// Replaces `old` with `new`, neither a directory. The old entry leaves
    /// the tree before it is compared, so an edit made since the scan is found.
    fn replace(&self, path: &str, old: Option<&Entry>, new: Option<&Entry>) -> io::Result<()> {
        let (dir, name) = self.parent(path)?;
        let moving = &moving(path)?;
        if let Some(new) = new {
            self.prepare(moving, new)?;
        }
        let moved = match (old, new) {
            (None, None) => return Ok(()),
            (None, Some(_)) => rename(&self.stage, moving, &dir, name, Rename::New),
            (Some(_), Some(_)) => rename(&dir, name, &self.stage, moving, Rename::Swap),
            (Some(_), None) => rename(&dir, name, &self.stage, moving, Rename::New),
        };
        if let Err(e) = moved {
            if new.is_some() {
                unlink(&self.stage, moving, 0)?;
            }
            return Err(e);
        }
        let Some(old) = old else { return Ok(()) };
        if entry(&self.stage, moving)?.as_ref() == Some(old) {
            return unlink(&self.stage, moving, 0);
        }
        rename(&self.stage, moving, &dir, name, if new.is_some() { Rename::Swap } else { Rename::New })?;
        if let Some(new) = new
            && entry(&self.stage, moving)?.as_ref() == Some(new)
        {
            unlink(&self.stage, moving, 0)?;
        }
        Err(io::Error::other("changed on the host during the transfer"))
    }

    fn set_dir_mode(&self, path: &str, old: u32, new: u32) -> io::Result<()> {
        let (parent, name) = self.parent(path)?;
        let dir = open_dir(&parent, name)?;
        if dir.metadata()?.permissions().mode() & 0o777 != old {
            return Err(io::Error::other("changed on the host during the transfer"));
        }
        dir.set_permissions(PermissionsExt::from_mode(new))?;
        dir.sync_all()
    }

    /// Applies `changes` to a tree that held `host`. A failure leaves every
    /// path either as it was or as it should become.
    pub(super) fn publish(&self, host: &Manifest, changes: &Changes) -> io::Result<()> {
        let at = |path: &str, result: io::Result<()>| result.map_err(|e| io::Error::new(e.kind(), format!("{path:?}: {e}")));
        let is_dir = |e: Option<&Entry>| matches!(e, Some(Entry::Dir { .. }));
        for (path, _) in changes.iter().filter(|(p, v)| v.is_none() && !is_dir(host.get(*p))) {
            at(path, self.replace(path, host.get(path), None))?;
        }
        for (path, _) in changes.iter().rev().filter(|(p, v)| v.is_none() && is_dir(host.get(*p))) {
            at(path, self.parent(path).and_then(|(dir, name)| unlink(&dir, name, libc::AT_REMOVEDIR)))?;
        }
        for (path, _) in changes.iter().filter(|(p, v)| is_dir(v.as_ref()) && !host.contains_key(*p)) {
            at(path, self.parent(path).and_then(|(dir, name)| make_dir(&dir, name)))?;
        }
        for (path, value) in changes.iter().filter(|(_, v)| v.is_some() && !is_dir(v.as_ref())) {
            at(path, self.replace(path, host.get(path), value.as_ref()))?;
        }
        let parents: BTreeSet<&str> = changes.keys().map(|p| p.rsplit_once('/').map_or("", |(dir, _)| dir)).collect();
        for dir in parents {
            let opened = if dir.is_empty() { self.root.try_clone() } else { self.parent(dir).and_then(|(up, name)| open_dir(&up, name)) };
            match opened {
                Ok(dir) => dir.sync_all()?,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        // Last, since a directory's new mode may forbid changing or even opening it.
        for (path, value) in changes.iter().rev() {
            if let Some(Entry::Dir { mode }) = value {
                let old = match host.get(path) { Some(Entry::Dir { mode }) => *mode, _ => 0o700 };
                at(path, self.set_dir_mode(path, old, *mode))?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::manifest::scan;
    use crate::docker_client::TarStream;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::symlink;

    fn host(dir: &Path) -> Manifest {
        scan(TarStream::new(dir, b".", Vec::new()), ".", |_| Ok(None)).unwrap()
    }

    fn put(target: &Target, text: &str) -> Entry {
        let sha256 = digest(text.as_bytes(), None).unwrap();
        if let Some(mut file) = target.stage(&sha256).unwrap() {
            file.write_all(text.as_bytes()).unwrap();
        }
        Entry::File { mode: 0o755, sha256 }
    }

    fn setup(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ctrs-publish-{name}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        fs::create_dir(dir.join("d")).unwrap();
        fs::write(dir.join("d/f"), "old").unwrap();
        fs::write(dir.join("gone"), "old").unwrap();
        dir
    }

    fn open(dir: &Path, record: &Record) -> io::Result<Target> {
        Target::open(dir, ".ctrs-ws-0.partial".to_owned(), record)
    }

    #[test]
    fn changes_are_published_and_the_staging_directory_removed() {
        let dir = setup("all");
        let before = host(&dir);
        let target = open(&dir, &Record::new(before.clone())).unwrap();
        let new = put(&target, "new");
        let changes = Changes::from([
            ("d/f".to_owned(), Some(new.clone())),
            ("gone".to_owned(), None),
            ("n".to_owned(), Some(Entry::Dir { mode: 0o555 })),
            ("n/copy".to_owned(), Some(new)),
            ("n/link".to_owned(), Some(Entry::Link { target: "copy".to_owned() })),
        ]);
        target.publish(&before, &changes).unwrap();
        target.close().unwrap();
        let mut expected = before;
        for (path, value) in changes {
            super::super::manifest::set(&mut expected, &path, value);
        }
        assert_eq!(host(&dir), expected);
        assert!(!dir.join(".ctrs-ws-0.partial").exists());
        fs::set_permissions(dir.join("n"), PermissionsExt::from_mode(0o755)).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn host_edits_made_after_the_scan_survive() {
        let dir = setup("late");
        let before = host(&dir);
        fs::write(dir.join("d/f"), "late edit").unwrap();
        fs::write(dir.join("gone"), "late edit").unwrap();
        fs::write(dir.join("added"), "late edit").unwrap();
        let now = host(&dir);
        let target = open(&dir, &Record::new(before.clone())).unwrap();
        let new = put(&target, "new");
        for (path, value) in [("d/f", Some(new.clone())), ("gone", None), ("added", Some(new))] {
            assert!(target.publish(&before, &Changes::from([(path.to_owned(), value)])).is_err(), "{path}");
        }
        target.close().unwrap();
        assert_eq!(host(&dir), now);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_directory_swapped_for_a_link_is_not_followed() {
        let dir = setup("link");
        let outside = setup("outside");
        let before = host(&dir);
        let kept = host(&outside);
        fs::remove_dir_all(dir.join("d")).unwrap();
        symlink(outside.join("d"), dir.join("d")).unwrap();
        let target = open(&dir, &Record::new(before.clone())).unwrap();
        let new = put(&target, "new");
        for (path, value) in [("d/f", Some(new.clone())), ("d/f", None), ("d/added", Some(new))] {
            assert!(target.publish(&before, &Changes::from([(path.to_owned(), value)])).is_err());
        }
        target.close().unwrap();
        assert_eq!(host(&outside), kept);
        fs::remove_dir_all(dir).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    /// The whole transfer was applied, then failed on opening this directory.
    #[test]
    fn a_directory_its_owner_cannot_read_is_published() {
        let dir = setup("closed");
        let before = host(&dir);
        let target = open(&dir, &Record::new(before.clone())).unwrap();
        let new = put(&target, "new");
        target.publish(&before, &Changes::from([
            ("n".to_owned(), Some(Entry::Dir { mode: 0o300 })), ("n/f".to_owned(), Some(new)),
        ])).unwrap();
        target.close().unwrap();
        assert_eq!(fs::read(dir.join("n/f")).unwrap(), b"new");
        fs::set_permissions(dir.join("n"), PermissionsExt::from_mode(0o700)).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_rerun_clears_known_leftovers_and_keeps_unknown_host_files() {
        let dir = setup("rerun");
        let record = Record::new(host(&dir));
        let stage = dir.join(".ctrs-ws-0.partial");
        fs::create_dir(&stage).unwrap();
        fs::write(stage.join(PARTIAL), "torn").unwrap();
        let left = stage.join(moving("d/f").unwrap());
        fs::write(&left, "old").unwrap();
        open(&dir, &record).unwrap().close().unwrap();
        assert!(!stage.exists());
        fs::create_dir(&stage).unwrap();
        fs::write(&left, "an edit nothing else holds").unwrap();
        assert!(open(&dir, &record).is_err());
        assert_eq!(fs::read(&left).unwrap(), b"an edit nothing else holds");
        // The file had only its mode changed, or got what another path held.
        fs::write(&left, "old").unwrap();
        fs::set_permissions(&left, PermissionsExt::from_mode(0o600)).unwrap();
        assert!(open(&dir, &record).is_err());
        fs::rename(&left, stage.join(moving("added").unwrap())).unwrap();
        fs::set_permissions(stage.join(moving("added").unwrap()), PermissionsExt::from_mode(0o644)).unwrap();
        assert!(open(&dir, &record).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
