//! Deletes the files of removed containers and volumes beside the event
//! loop, which a million files would hold up for seconds or minutes. What is
//! removed is renamed into a directory of its own, so its name is free at
//! once, and a forked child empties that directory.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use super::sys;

#[derive(Debug)]
pub struct Trash {
    dir: PathBuf,
    /// The number the next one gets as its name.
    next: u64,
    child: Option<Child>,
    /// Volumes in it whose end the host has yet to hear of.
    volumes: Vec<Volume>,
}

#[derive(Debug)]
struct Child {
    pid: libc::pid_t,
    /// What it could not delete: `name\terror` lines.
    said: OwnedFd,
    /// More came after it was started, which it may have missed.
    missed: bool,
}

#[derive(Debug)]
struct Volume {
    name: String,
    from: PathBuf,
    /// Its name in the directory.
    at: OsString,
    /// It came after the child was started.
    late: bool,
}

impl Trash {
    /// The directory `dir`, on the filesystem of what goes in it. What an
    /// agent before this one left there is deleted now.
    pub fn new(dir: PathBuf) -> Trash {
        let mut trash = Trash { dir, next: 0, child: None, volumes: Vec::new() };
        // For no one else, like the directories that things come from.
        if let Err(e) = fs::DirBuilder::new().recursive(true).mode(0o700).create(&trash.dir) {
            eprintln!("ctrs-init: {}: {e}", trash.dir.display());
        }
        if names(&trash.dir).next().is_some() {
            trash.empty();
        }
        trash
    }

    /// Deletes the directory `path`, now or soon: its name is free. An error
    /// leaves some or all of it there.
    pub fn remove(&mut self, path: &Path) -> io::Result<()> {
        match self.take(path) {
            Ok(_) => self.empty(),
            // Another filesystem, or a full one: here and now then.
            Err(e) if e.kind() != io::ErrorKind::NotFound => fs::remove_dir_all(path)?,
            Err(_) => {}
        }
        Ok(())
    }

    /// [`Trash::remove`] for the volume `name`. False: [`Trash::reaped`] says
    /// how it ended.
    pub fn remove_volume(&mut self, name: &str, path: &Path) -> io::Result<bool> {
        match self.take(path) {
            Ok(at) => {
                self.volumes.push(Volume { name: name.to_owned(), from: path.to_owned(), at, late: self.child.is_some() });
                self.empty();
                Ok(false)
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => fs::remove_dir_all(path).map(|()| true),
            // No container ever used it.
            Err(_) => Ok(true),
        }
    }

    fn take(&mut self, path: &Path) -> io::Result<OsString> {
        loop {
            let at = OsString::from(self.next.to_string());
            self.next += 1;
            let to = self.dir.join(&at);
            if fs::symlink_metadata(&to).is_err() {
                return fs::rename(path, to).map(|()| at);
            }
        }
    }

    /// Starts the child, or leaves it for when the one that runs has ended.
    fn empty(&mut self) {
        if let Some(child) = &mut self.child {
            child.missed = true;
            return;
        }
        self.child = spawn(&self.dir).inspect_err(|e| eprintln!("ctrs-init: removed files stay until the next start: {e}")).ok();
    }

    /// Whether the child is `pid`, which was reaped. The volumes it is done
    /// with, each with why some of it is still there, go to `told`.
    pub fn reaped(&mut self, pid: libc::pid_t, mut told: impl FnMut(&str, Option<&str>)) -> bool {
        let Some(child) = self.child.take_if(|c| c.pid == pid) else { return false };
        let mut said = Vec::new();
        let _ = fs::File::from(child.said).read_to_end(&mut said);
        let said = String::from_utf8_lossy(&said).into_owned();
        self.volumes.retain_mut(|v| {
            let at = self.dir.join(&v.at);
            if fs::symlink_metadata(&at).is_err() {
                told(&v.name, None);
                return false;
            }
            let why = said.lines().filter_map(|l| l.split_once('\t')).find(|(at, _)| v.at == **at).map(|(_, why)| why);
            if why.is_none() && std::mem::take(&mut v.late) {
                return true;
            }
            // Where it was, unless there is a new one by that name.
            let c = |p: &Path| sys::cstr(p).unwrap_or_default();
            // SAFETY: valid NUL-terminated paths.
            unsafe { libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, c(&at).as_ptr(), libc::AT_FDCWD, c(&v.from).as_ptr(), libc::RENAME_NOREPLACE) };
            told(&v.name, Some(why.unwrap_or("its deletion was cut short")));
            false
        });
        if child.missed {
            self.empty();
        }
        true
    }

    /// The names of the volumes that are still to be deleted. The agent ends,
    /// and the next one goes on with them.
    pub fn end(self) -> impl Iterator<Item = String> {
        self.volumes.into_iter().map(|v| v.name)
    }
}

fn names(dir: &Path) -> impl Iterator<Item = OsString> {
    fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.file_name())
}

fn spawn(dir: &Path) -> io::Result<Child> {
    let (said, tell) = sys::pipe()?;
    // It is read once the child has ended, so a full one must not stop it.
    // SAFETY: sets a flag of a descriptor we own.
    unsafe { libc::fcntl(tell.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
    let agent = std::process::id();
    // SAFETY: the child deletes in `dir`, writes to the pipe and exits.
    let pid = unsafe { sys::fork() }?;
    if pid == 0 {
        super::agent::end_with(agent);
        let mut tell = only(tell);
        let mut failed = HashSet::new();
        // Until a look finds nothing new.
        while let Some(name) = names(dir).find(|n| !failed.contains(n)) {
            if let Err(e) = fs::remove_dir_all(dir.join(&name)) {
                let _ = writeln!(tell, "{}\t{e}", name.to_string_lossy());
                eprintln!("ctrs-init: not all of a removed container or volume is deleted: {e}");
                failed.insert(name);
            }
        }
        // SAFETY: leaving the child without running the parent's destructors.
        unsafe { libc::_exit(0) }
    }
    Ok(Child { pid, said, missed: false })
}

/// Closes every descriptor of this forked child but the standard ones and
/// `fd`: it must not hold a container's pipes or the host's connection open.
fn only(fd: OwnedFd) -> fs::File {
    // SAFETY: closing descriptor ranges in this process.
    unsafe {
        let n = fd.as_raw_fd() as libc::c_uint;
        if n > 3 {
            libc::syscall(libc::SYS_close_range, 3, n - 1, 0);
        }
        libc::syscall(libc::SYS_close_range, n + 1, libc::c_uint::MAX, 0);
        let _ = std::mem::ManuallyDrop::new(fd);
        fs::File::from_raw_fd(n as libc::c_int)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reaps the child until it is done; the volumes it tells of.
    fn reap(trash: &mut Trash) -> Vec<(String, Option<String>)> {
        let mut told = Vec::new();
        while let Some(child) = &trash.child {
            let pid = child.pid;
            // SAFETY: plain waitpid on the child just forked.
            assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) }, pid);
            assert!(!trash.reaped(pid + 1, |_, _| panic!("another process")));
            assert!(trash.reaped(pid, |name, why| told.push((name.to_owned(), why.map(str::to_owned)))));
        }
        told
    }

    #[test]
    fn what_is_removed_is_gone_at_once_and_deleted_beside() {
        let root = std::env::temp_dir().join(format!("ctrs-trash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let make = |name: &str| {
            fs::create_dir_all(root.join(name).join("_data/sub")).unwrap();
            fs::write(root.join(name).join("_data/sub/file"), name).unwrap();
            root.join(name)
        };
        let left = |at: &str| names(&root.join(at)).count();
        make("removed/0");
        sys::in_one_thread(std::time::Duration::from_secs(30), || {
            // An agent before this one left something.
            let mut trash = Trash::new(root.join("removed"));
            assert!(reap(&mut trash).is_empty());
            assert_eq!(left("removed"), 0);

            assert!(!trash.remove_volume("v", &make("v")).unwrap());
            // SAFETY: signals the child just forked.
            let signal = |trash: &Trash, signal| unsafe { libc::kill(trash.child.as_ref().unwrap().pid, signal) };
            // Returns once it stands still, or has ended.
            let stop = |trash: &Trash| {
                signal(trash, libc::SIGSTOP);
                let pid = trash.child.as_ref().unwrap().pid;
                // SAFETY: looks at the child just forked, without reaping it, and fills a siginfo_t here.
                assert_eq!(unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut std::mem::zeroed(), libc::WSTOPPED | libc::WEXITED | libc::WNOWAIT) }, 0);
            };
            stop(&trash);
            assert!(!root.join("v").exists());
            // One by the same name is another, also while the first is deleted.
            assert!(!trash.remove_volume("v", &make("v")).unwrap());
            trash.remove(&make("container")).unwrap();
            assert!(!root.join("container").exists());
            make("v");
            signal(&trash, libc::SIGCONT);
            assert_eq!(reap(&mut trash), [("v".into(), None), ("v".into(), None)]);
            assert_eq!((left("removed"), left("v/_data/sub")), (0, 1));

            assert!(trash.remove_volume("none", &root.join("none")).unwrap());
            trash.remove(&root.join("none")).unwrap();
            assert!(trash.child.is_none());

            // Killed before it was through.
            assert!(!trash.remove_volume("v", &root.join("v")).unwrap());
            stop(&trash);
            let whole = left("removed") == 1;
            signal(&trash, libc::SIGKILL);
            let told = reap(&mut trash);
            assert_eq!(told, [("v".into(), whole.then(|| "its deletion was cut short".into()))]);
            assert_eq!(root.join("v").exists(), whole);

            // The agent ends first, and the next one goes on.
            assert!(!trash.remove_volume("last", &make("last")).unwrap());
            assert_eq!(trash.end().collect::<Vec<_>>(), ["last"]);
        });
        fs::remove_dir_all(&root).unwrap();
    }
}
