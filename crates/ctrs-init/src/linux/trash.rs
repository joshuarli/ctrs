//! Deletes the files of removed containers and volumes beside the event
//! loop, which a million files would hold up for seconds or minutes. What is
//! removed is renamed into a directory of its own, so its name is free at
//! once, and a forked child empties that directory. Whoever waits for its
//! space does so in another child ([`wait`]), which deletes it itself unless
//! the first is at it: a lock on each directory in there says who is.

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
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        loop {
            let at = OsString::from(format!("{}-{}", self.next, short(&name)));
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
    /// with, each with why some of it is still there and the name of the
    /// volume it is now, go to `told`.
    pub fn reaped(&mut self, pid: libc::pid_t, mut told: impl FnMut(&str, Option<&str>, &str)) -> bool {
        let Some(child) = self.child.take_if(|c| c.pid == pid) else { return false };
        let mut said = Vec::new();
        let _ = fs::File::from(child.said).read_to_end(&mut said);
        let said = String::from_utf8_lossy(&said).into_owned();
        self.volumes.retain_mut(|v| {
            let at = self.dir.join(&v.at);
            if fs::symlink_metadata(&at).is_err() {
                told(&v.name, None, "");
                return false;
            }
            let why = said.lines().filter_map(|l| l.split_once('\t')).find(|(at, _)| v.at == **at).map(|(_, why)| why);
            if why.is_none() && std::mem::take(&mut v.late) {
                return true;
            }
            // Unless someone still deletes it.
            let held = fs::File::open(&at).ok().filter(|dir| dir.try_lock().is_ok());
            let left = held.and_then(|_held| set_aside(&at, &v.from)).unwrap_or_default();
            told(&v.name, Some(why.unwrap_or("its deletion was cut short")), &left);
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

/// Makes `path`, what is left of the volume whose directory was `volume`, a
/// volume with a name of its own, which this returns: a new one by the old
/// name starts empty, and nobody's files are lost.
pub fn set_aside(path: &Path, volume: &Path) -> Option<String> {
    let name = volume.file_name()?.to_str()?;
    for n in 1.. {
        let left = format!("{}.removed-{n}", short(name));
        let c = |p: &Path| sys::cstr(p).unwrap_or_default();
        // SAFETY: valid NUL-terminated paths.
        if unsafe { libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, c(path).as_ptr(), libc::AT_FDCWD, c(&volume.with_file_name(&left)).as_ptr(), libc::RENAME_NOREPLACE) } == 0 {
            return Some(left);
        }
        if io::Error::last_os_error().raw_os_error() != Some(libc::EEXIST) {
            return None;
        }
    }
    None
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
        let (mut failed, mut others) = (HashSet::new(), HashSet::new());
        // Until a look finds nothing new. What another child is at comes
        // last, in case that one fails.
        while let Some(name) = names(dir).find(|n| !failed.contains(n) && !others.contains(n)).or_else(|| others.iter().next().cloned()) {
            let last = others.remove(&name);
            match delete(&dir.join(&name), last) {
                Ok(true) => {}
                Ok(false) => drop(others.insert(name)),
                Err(e) => {
                    let _ = writeln!(tell, "{}\t{e}", name.to_string_lossy());
                    eprintln!("ctrs-init: not all of a removed container or volume is deleted: {e}");
                    failed.insert(name);
                }
            }
        }
        // SAFETY: leaving the child without running the parent's destructors.
        unsafe { libc::_exit(0) }
    }
    Ok(Child { pid, said, missed: false })
}

/// Deletes `path`, a directory in a [`Trash`]. False: another child is at it,
/// and `wait` was false.
fn delete(path: &Path, wait: bool) -> io::Result<bool> {
    let gone = |e: io::Error| if e.kind() == io::ErrorKind::NotFound { Ok(()) } else { Err(e) };
    let dir = match fs::File::open(path) {
        Ok(dir) => dir,
        Err(e) => return gone(e).map(|()| true),
    };
    if wait {
        dir.lock()?;
    } else if dir.try_lock().is_err() {
        return Ok(false);
    }
    fs::remove_dir_all(path).or_else(gone).map(|()| true)
}

/// Returns once what was removed as one of `removed`, container IDs and
/// volume names, is no longer in the directory `dir` of a [`Trash`], or with
/// why some of it still is. For a child of its own.
pub fn wait(dir: &Path, removed: ctrs_proto::StrList<'_>) -> io::Result<()> {
    let removed: HashSet<&str> = removed.iter().map(short).collect();
    let mut result = Ok(());
    for at in names(dir) {
        if at.to_str().and_then(|at| at.split_once('-')).is_some_and(|(_, name)| removed.contains(name)) {
            result = result.and(delete(&dir.join(at), true).map(drop));
        }
    }
    result
}

/// As much of a name as fits with a number. More than the one it is for may
/// wait for it then.
fn short(name: &str) -> &str {
    name.get(..200).unwrap_or(name)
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
    fn reap(trash: &mut Trash) -> Vec<(String, Option<String>, String)> {
        let mut told = Vec::new();
        while let Some(child) = &trash.child {
            let pid = child.pid;
            // SAFETY: plain waitpid on the child just forked.
            assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) }, pid);
            assert!(!trash.reaped(pid + 1, |_, _, _| panic!("another process")));
            assert!(trash.reaped(pid, |name, why, left| told.push((name.to_owned(), why.map(str::to_owned), left.to_owned()))));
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
            assert_eq!(reap(&mut trash), [("v".into(), None, "".into()), ("v".into(), None, "".into())]);
            assert_eq!((left("removed"), left("v/_data/sub")), (0, 1));

            assert!(trash.remove_volume("none", &root.join("none")).unwrap());
            trash.remove(&root.join("none")).unwrap();
            assert!(trash.child.is_none());

            // Killed before it was through, with one left by that name before.
            make("v.removed-1");
            assert!(!trash.remove_volume("v", &root.join("v")).unwrap());
            stop(&trash);
            let whole = names(&root.join("removed")).count() == 1;
            signal(&trash, libc::SIGKILL);
            let told = reap(&mut trash);
            let now = if whole { "v.removed-2" } else { "" };
            assert_eq!(told, [("v".into(), whole.then(|| "its deletion was cut short".into()), now.into())]);
            assert_eq!(root.join("v.removed-2").exists(), whole);
            assert!(!root.join("v").exists(), "a new one has its files");

            // Whoever waits for one deletes it itself, or waits for the child
            // that is at it, and for no other.
            let list = |names: &[&str]| {
                let mut frame = Vec::new();
                ctrs_proto::encode_retain(&mut frame, names);
                frame
            };
            let wait = |names: &[&str]| match ctrs_proto::decode(&list(names)) {
                Ok(ctrs_proto::Msg::Retain(names)) => super::wait(&root.join("removed"), names),
                other => panic!("{other:?}"),
            };
            trash.remove(&make("busy")).unwrap();
            stop(&trash);
            for name in ["b", "a", "long"] {
                trash.remove(&make(&if name == "long" { name.repeat(60) } else { name.into() })).unwrap();
            }
            let busy = names(&root.join("removed")).find(|n| n.to_string_lossy().ends_with("-busy"));
            let held = busy.map(|n| fs::File::open(root.join("removed").join(n)).unwrap());
            if let Some(held) = &held {
                let _ = held.try_lock();
            }
            wait(&["a", &"long".repeat(60), "never there"]).unwrap();
            let still: Vec<String> = names(&root.join("removed")).map(|n| n.into_string().unwrap()).collect();
            assert!(still.iter().any(|n| n.ends_with("-b")) && still.iter().all(|n| n.ends_with("-b") || n.ends_with("-busy")), "{still:?}");
            drop(held);
            signal(&trash, libc::SIGCONT);
            wait(&["b", "busy"]).unwrap();
            assert_eq!(left("removed"), 0);
            assert!(reap(&mut trash).is_empty());

            // The agent ends first, and the next one goes on.
            assert!(!trash.remove_volume("last", &make("last")).unwrap());
            assert_eq!(trash.end().collect::<Vec<_>>(), ["last"]);
        });
        fs::remove_dir_all(&root).unwrap();
    }
}
