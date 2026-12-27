//! One agent per data directory on a Linux host. The agent holds an flock on
//! `agent.lock` under the data root for its life; a newcomer finds the
//! processes holding that lock from the kernel's own record of it, never from
//! the pid the file's text names, and signals them only through a handle that
//! cannot reach a process that took their pid since.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

/// The lock on a Linux host's data directory, held while the agent runs.
static AGENT_LOCK: std::sync::OnceLock<File> = std::sync::OnceLock::new();

/// How long an agent starting now waits for the lock while another engine
/// runs (its agent's daemon answers): a daemon still shutting down, or a
/// restart racing it. Past this, starting fails and says why rather than
/// failing later on its sockets and ports. A holder that cannot be identified
/// gets the same wait, and is never signalled.
const LIVE_WAIT: Duration = Duration::from_secs(8);

/// How long it waits while an orphan holds it (the daemon that ran it is
/// gone). That agent is on its way out, stopped with SIGTERM and then
/// SIGKILL; but a signal does not reach a process inside uninterruptible
/// I/O, where an agent writing container roots back on a busy disk sits in
/// `sync_filesystem`. The write-back ends on its own, and the
/// newcomer takes the store then rather than booting nothing.
const ORPHAN_WAIT: Duration = Duration::from_secs(120);

/// How long an orphan gets to clean up before SIGKILL. It starts when it
/// loses its daemon, and takes a fraction of a second unless something holds
/// it up. The SIGTERM it is sent first is for one that doesn't block it.
const ORPHAN_TERM_WAIT: Duration = Duration::from_secs(5);

/// How often a wait is said on the console, so a slow start shows why.
const SAY_EVERY: Duration = Duration::from_secs(5);

/// One agent per data directory on a Linux host: takes `agent.lock` (an
/// flock, released when the process ends however it ends) and keeps it while
/// the agent runs. The processes that still hold it are stopped if none of
/// them belongs to a live daemon (orphans: SIGTERM, so they clean up, then
/// SIGKILL) and waited for: [`ORPHAN_WAIT`] while they let go from
/// uninterruptible I/O, [`LIVE_WAIT`] for an engine whose daemon still
/// answers or a holder that cannot be identified. If the lock stays held,
/// starting fails and says why rather than failing later on its sockets and
/// ports.
pub(super) fn take_over(root: &Path) -> io::Result<()> {
    let lock = take_over_from(root, &Holder::signal)?;
    let _ = AGENT_LOCK.set(lock);
    Ok(())
}

/// `take_over`, with the signals it sends delivered through `signal` (a test
/// stands in for a holder inside uninterruptible I/O, where a signal is queued
/// and not acted on until the I/O returns), returning the held lock.
fn take_over_from(root: &Path, signal: &dyn Fn(&Holder, libc::c_int) -> io::Result<()>) -> io::Result<File> {
    use std::os::unix::fs::{FileExt, OpenOptionsExt};
    let path = root.join("agent.lock");
    let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).open(&path)?;
    let lock = LockFile::of(&file)?;
    let start = Instant::now();
    let mut holders: Vec<Holder> = Vec::new();
    let mut said = None;
    while !locked(&file) {
        holders.retain(|h| h.holds(lock));
        if holders.is_empty() {
            holders = Holder::all(lock);
        }
        let waited = start.elapsed();
        let engine = holders.iter().find_map(|h| parent_of(h.pid).filter(|&d| is_daemon(d)).map(|d| (h.pid, d)));
        if engine.is_none() {
            for h in &mut holders {
                h.stop(waited, signal);
            }
        }
        let (agent, daemon) = engine.or_else(|| holders.first().map(|h| (h.pid, parent_of(h.pid).unwrap_or(0)))).unwrap_or((0, 0));
        if said.is_none_or(|t| waited - t >= SAY_EVERY) {
            if holders.is_empty() {
                eprintln!("ctrs-init: waiting {} s for a process that cannot be identified to let go of {}", waited.as_secs(), path.display());
            } else {
                eprintln!("ctrs-init: waiting {} s for agent {agent} to let go of the data root (daemon {daemon})", waited.as_secs());
            }
            said = Some(waited);
        }
        let orphaned = engine.is_none() && !holders.is_empty();
        if waited > if orphaned { ORPHAN_WAIT } else { LIVE_WAIT } {
            let why = if holders.is_empty() {
                format!("{} is held by a process that cannot be identified: stop it first", path.display())
            } else {
                format!("another ctrs engine is running on this machine (agent {agent}, daemon {daemon}): stop it first")
            };
            return Err(io::Error::new(io::ErrorKind::AddrInUse, why));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    file.set_len(0)?;
    file.write_all_at(format!("{}\n", std::process::id()).as_bytes(), 0)?;
    Ok(file)
}

fn locked(file: &File) -> bool {
    // SAFETY: flock on a descriptor this function's caller owns.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// The lock file's identity, as stat reports it through any path to it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct LockFile {
    dev: u64,
    ino: u64,
}

impl LockFile {
    fn of(file: &File) -> io::Result<Self> {
        let meta = file.metadata()?;
        Ok(Self { dev: meta.dev(), ino: meta.ino() })
    }
}

/// A process that holds the lock, pinned so that whatever is done to it
/// reaches it and not a process that took its pid after it ended.
struct Holder {
    pid: libc::pid_t,
    pin: Pin,
    /// When it was sent SIGTERM, counted from the start of the take-over.
    stopped: Option<Duration>,
    killed: bool,
}

enum Pin {
    /// A pidfd: always this process, never one that reused its pid.
    Pidfd(OwnedFd),
    /// Where pidfd_open fails while the process is there (a seccomp filter
    /// that refuses it, or no descriptor left): its start time, in clock
    /// ticks after boot, checked again right before each signal.
    Started(u64),
}

impl Holder {
    /// Every other process that holds the lock, by its open descriptions.
    fn all(lock: LockFile) -> Vec<Self> {
        let me = std::process::id();
        let Ok(procs) = std::fs::read_dir("/proc") else { return Vec::new() };
        procs
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse::<libc::pid_t>().ok())
            .filter(|&pid| pid as u32 != me && holds(pid, lock))
            .filter_map(|pid| Self::pin(pid, lock))
            .collect()
    }

    fn pin(pid: libc::pid_t, lock: LockFile) -> Option<Self> {
        let pin = match pidfd_open(pid) {
            Ok(fd) => Pin::Pidfd(fd),
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => return None,
            Err(_) => Pin::Started(start_time(pid)?),
        };
        let holder = Self { pid, pin, stopped: None, killed: false };
        holder.holds(lock).then_some(holder)
    }

    /// Whether this process, and not one that took its pid since, holds the
    /// lock: it held it at /proc/<pid> and was still running after that look.
    fn holds(&self, lock: LockFile) -> bool {
        holds(self.pid, lock)
            && match &self.pin {
                Pin::Pidfd(fd) => pidfd_send_signal(fd, 0).is_ok(),
                Pin::Started(t) => start_time(self.pid) == Some(*t),
            }
    }

    /// Delivers `signal` to this process; ESRCH once it has ended, whatever
    /// runs under its pid now.
    fn signal(&self, signal: libc::c_int) -> io::Result<()> {
        match &self.pin {
            Pin::Pidfd(fd) => pidfd_send_signal(fd, signal),
            Pin::Started(t) => {
                if start_time(self.pid) != Some(*t) {
                    return Err(io::Error::from_raw_os_error(libc::ESRCH));
                }
                // SAFETY: kill takes no pointers; the pid's start time was just checked again.
                if unsafe { libc::kill(self.pid, signal) } != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            }
        }
    }

    /// SIGTERM on first sight, SIGKILL [`ORPHAN_TERM_WAIT`] later.
    fn stop(&mut self, waited: Duration, signal: &dyn Fn(&Holder, libc::c_int) -> io::Result<()>) {
        let sig = match self.stopped {
            None => {
                eprintln!("ctrs-init: stopping agent {}, left running by a daemon that is gone", self.pid);
                self.stopped = Some(waited);
                libc::SIGTERM
            }
            Some(t) if !self.killed && waited - t > ORPHAN_TERM_WAIT => {
                self.killed = true;
                libc::SIGKILL
            }
            _ => return,
        };
        if let Err(e) = signal(self, sig)
            && e.raw_os_error() != Some(libc::ESRCH)
        {
            eprintln!("ctrs-init: signalling agent {}: {e}", self.pid);
        }
    }
}

/// Whether `pid` has the lock file open through a description that holds the
/// flock: /proc/<pid>/fdinfo lists a file's locks under the descriptions that
/// hold them, and under no other descriptions of the same file.
fn holds(pid: libc::pid_t, lock: LockFile) -> bool {
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else { return false };
    fds.flatten().any(|fd| {
        std::fs::metadata(fd.path()).is_ok_and(|m| LockFile { dev: m.dev(), ino: m.ino() } == lock)
            && std::fs::read_to_string(format!("/proc/{pid}/fdinfo/{}", fd.file_name().to_string_lossy()))
                .is_ok_and(|info| info.lines().any(|l| l.starts_with("lock:") && l.contains("FLOCK")))
    })
}

fn pidfd_open(pid: libc::pid_t) -> io::Result<OwnedFd> {
    // SAFETY: pidfd_open takes no pointers.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pidfd_open returned a fresh close-on-exec descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) })
}

fn pidfd_send_signal(fd: &OwnedFd, signal: libc::c_int) -> io::Result<()> {
    // SAFETY: a live pidfd, a null siginfo (as kill sends) and no flags.
    let ret = unsafe { libc::syscall(libc::SYS_pidfd_send_signal, fd.as_raw_fd(), signal, std::ptr::null::<libc::siginfo_t>(), 0) };
    if ret != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The fields of /proc/<pid>/stat after `pid (comm)`, from the state on;
/// comm may hold spaces and parentheses.
fn stat_fields(pid: libc::pid_t) -> Option<Vec<String>> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    Some(stat.rsplit_once(')')?.1.split_whitespace().map(str::to_owned).collect())
}

/// A process's start time, in clock ticks after boot.
fn start_time(pid: libc::pid_t) -> Option<u64> {
    stat_fields(pid)?.get(19)?.parse().ok()
}

/// A live process's parent.
fn parent_of(pid: libc::pid_t) -> Option<libc::pid_t> {
    if pid <= 0 {
        return None;
    }
    stat_fields(pid)?.get(1)?.parse().ok()
}

/// Whether a process is a `ctrs daemon` (by its arguments: the binary may
/// have any name). PID 1 or a subreaper adopting an orphan is not.
fn is_daemon(pid: libc::pid_t) -> bool {
    pid > 1 && std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|c| c.split(|b| *b == 0).any(|a| a == b"daemon"))
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command};
    use std::time::{Duration, Instant};

    use super::{Holder, LIVE_WAIT, ORPHAN_TERM_WAIT, ORPHAN_WAIT, Pin, is_daemon, parent_of, start_time, take_over_from};

    /// Where the tests run the previous agent: a data root of their own.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ctrs-take-over-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn recorded(root: &Path) -> libc::pid_t {
        std::fs::read_to_string(root.join("agent.lock")).unwrap_or_default().trim().parse().unwrap_or(0)
    }

    /// The lock, opened as the agent opens it, and whether it is free.
    fn lock_is_free(root: &Path) -> bool {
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

    /// Whether a process has ended; a zombie its new parent has yet to reap
    /// has.
    fn gone(pid: libc::pid_t) -> bool {
        // SAFETY: signal 0 only asks whether the pid exists.
        let exists = unsafe { libc::kill(pid, 0) } == 0;
        !exists
            || std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| s.rsplit_once(") ").is_some_and(|(_, rest)| rest.starts_with('Z')))
    }

    fn ends_soon(pid: libc::pid_t) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if gone(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    /// The previous agent, as the tests start it: it records
    /// `CTRS_TEST_LOCK_TEXT` in the lock file (its own pid when unset), takes
    /// the data root's lock, tells the test its pid in `holder`, and holds the
    /// lock for `CTRS_TEST_LOCK_HOLD_MS`, then goes, as an agent writing a
    /// container's roots back to a busy disk does. It does nothing unless a
    /// take-over test started it.
    #[test]
    fn the_previous_agent_holds_the_lock() {
        let (Some(root), Ok(hold)) = (std::env::var_os("CTRS_TEST_LOCK_ROOT"), std::env::var("CTRS_TEST_LOCK_HOLD_MS")) else {
            return;
        };
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::FileExt;
        let root = PathBuf::from(root);
        let pid = std::process::id();
        let text = std::env::var("CTRS_TEST_LOCK_TEXT").unwrap_or_else(|_| format!("{pid}\n"));
        let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(root.join("agent.lock")).unwrap();
        file.set_len(0).unwrap();
        file.write_all_at(text.as_bytes(), 0).unwrap();
        // SAFETY: flock on a descriptor this process owns.
        assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0, "the lock is free for the first agent");
        std::fs::write(root.join("holder"), format!("{pid}\n")).unwrap();
        std::thread::sleep(Duration::from_millis(hold.parse().unwrap()));
        drop(file);
    }

    /// Waits for that agent to have taken the lock, and returns its pid.
    fn wait_until_held(root: &Path) -> libc::pid_t {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(20) {
            let pid = std::fs::read_to_string(root.join("holder")).unwrap_or_default().trim().parse().unwrap_or(0);
            if pid > 0 && !lock_is_free(root) {
                return pid;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("no agent took {} in 20 s", root.join("agent.lock").display());
    }

    fn previous_agent(command: &mut Command, root: &Path, hold: Duration, text: Option<&str>) {
        command.env("CTRS_TEST_LOCK_ROOT", root).env("CTRS_TEST_LOCK_HOLD_MS", hold.as_millis().to_string());
        if let Some(text) = text {
            command.env("CTRS_TEST_LOCK_TEXT", text);
        }
    }

    /// An agent whose daemon is gone: started by a shell that exits at once,
    /// so the agent is left to the machine, as after its daemon stopped.
    fn start_an_orphaned_agent(root: &Path, hold: Duration, text: Option<&str>) {
        let exe = std::env::current_exe().unwrap();
        let mut command = Command::new("sh");
        command.args(["-c", r#""$0" --exact linux::take_over::tests::the_previous_agent_holds_the_lock >/dev/null 2>&1 & exit 0"#]).arg(&exe);
        previous_agent(&mut command, root, hold, text);
        let status = command.status().unwrap();
        assert!(status.success(), "starting the previous agent: {status}");
    }

    /// An agent whose daemon is alive: started by a shell that stays, with
    /// `daemon` among its arguments, as `ctrs daemon` has.
    fn start_an_agent_of_a_live_daemon(root: &Path, hold: Duration, text: Option<&str>) -> Child {
        let exe = std::env::current_exe().unwrap();
        let mut command = Command::new("sh");
        command.args(["-c", r#""$1" --exact linux::take_over::tests::the_previous_agent_holds_the_lock >/dev/null 2>&1 & wait"#, "ctrs"]).arg(&exe).arg("daemon");
        previous_agent(&mut command, root, hold, text);
        command.spawn().unwrap()
    }

    /// An unrelated process, standing in for one that took a dead agent's
    /// pid: its parent is this test, not a daemon.
    fn unrelated_process() -> Child {
        Command::new("sleep").arg("60").spawn().unwrap()
    }

    /// A newcomer whose holder is an orphan waits for the data root instead
    /// of giving up at the live engine's window: that agent is on its way
    /// out, and on a busy disk it sits in uninterruptible I/O, where no
    /// signal reaches it, until the write-back ends.
    #[test]
    fn a_newcomer_takes_over_once_an_orphaned_agent_lets_go() {
        let root = scratch("orphaned");
        let hold = Duration::from_secs(10);
        start_an_orphaned_agent(&root, hold, None);
        let old = wait_until_held(&root);
        let daemon = parent_of(old);
        assert!(!daemon.is_some_and(is_daemon), "the holder was left by a daemon that is gone (agent {old}, daemon {daemon:?})");

        // No signal reaches it: it is in uninterruptible I/O.
        let signals = std::cell::RefCell::new(Vec::new());
        let start = Instant::now();
        let _lock = take_over_from(&root, &|holder, signal| {
            signals.borrow_mut().push((holder.pid, signal));
            Ok(())
        })
        .unwrap();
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
        let mut daemon = start_an_agent_of_a_live_daemon(&root, Duration::from_secs(60), None);
        let old = wait_until_held(&root);
        let parent = parent_of(old);
        assert!(parent.is_some_and(is_daemon), "the holder's daemon is alive (agent {old}, daemon {parent:?})");

        let signalled = std::cell::Cell::new(0);
        let start = Instant::now();
        let e = take_over_from(&root, &|_, _| {
            signalled.set(signalled.get() + 1);
            Ok(())
        })
        .unwrap_err();
        let waited = start.elapsed();
        assert_eq!(e.kind(), std::io::ErrorKind::AddrInUse, "{e}");
        assert!(e.to_string().contains("another ctrs engine is running on this machine"), "{e}");
        assert!(e.to_string().contains(&format!("agent {old},")), "the refusal names the engine: {e}");
        assert!(waited >= LIVE_WAIT - Duration::from_secs(1), "a daemon still shutting down is waited for: {waited:?}");
        assert!(waited < ORPHAN_WAIT, "a live daemon's agent is not waited for as an orphan is: {waited:?}");
        assert_eq!(signalled.get(), 0, "a live engine's agent is not signalled");

        // The test's own agents: the shell that holds `daemon` in its
        // arguments, and the agent it started.
        // SAFETY: signalling the agent this test started.
        unsafe { libc::kill(old, libc::SIGKILL) };
        let _ = daemon.kill();
        let _ = daemon.wait();
    }

    /// An orphaned agent is found from the lock it holds, whatever its lock
    /// file reads, and stopped with SIGTERM delivered to it.
    fn stops_an_orphan_whose_lock_file_reads(name: &str, text: &str) {
        let root = scratch(name);
        start_an_orphaned_agent(&root, Duration::from_secs(30), Some(text));
        let old = wait_until_held(&root);
        let start = Instant::now();
        let _lock = take_over_from(&root, &Holder::signal).unwrap();
        let waited = start.elapsed();
        assert!(waited < ORPHAN_TERM_WAIT, "SIGTERM stopped the orphan before SIGKILL was due: {waited:?}");
        assert!(ends_soon(old), "the orphan {old} was stopped");
        assert_eq!(recorded(&root), std::process::id() as libc::pid_t, "the lock is the newcomer's");
    }

    #[test]
    fn an_orphan_behind_an_empty_lock_file_is_stopped() {
        stops_an_orphan_whose_lock_file_reads("empty", "");
    }

    #[test]
    fn an_orphan_behind_garbage_in_its_lock_file_is_stopped() {
        stops_an_orphan_whose_lock_file_reads("garbage", "not a pid\n");
    }

    /// The lock file names a process that is not the holder, as when a dead
    /// agent's pid was reused: that process is left alone, and the orphan
    /// that holds the lock is the one stopped.
    #[test]
    fn a_pid_reused_by_an_unrelated_process_is_left_alone() {
        let root = scratch("reused");
        let mut unrelated = unrelated_process();
        start_an_orphaned_agent(&root, Duration::from_secs(30), Some(&format!("{}\n", unrelated.id())));
        let old = wait_until_held(&root);
        let start = Instant::now();
        let _lock = take_over_from(&root, &Holder::signal).unwrap();
        let waited = start.elapsed();
        let untouched = unrelated.try_wait().unwrap().is_none();
        let _ = unrelated.kill();
        let _ = unrelated.wait();
        assert!(untouched, "the unrelated process the lock file names was signalled");
        assert!(waited < ORPHAN_TERM_WAIT, "the orphan holding the lock was stopped with SIGTERM: {waited:?}");
        assert!(ends_soon(old), "the orphan {old} was stopped");
    }

    /// A live engine is refused whatever its lock file names, and nothing is
    /// signalled: not its agent, and not the unrelated process the file names.
    #[test]
    fn a_live_engine_is_refused_whatever_its_lock_file_names() {
        let root = scratch("live-unrelated");
        let mut unrelated = unrelated_process();
        let mut daemon = start_an_agent_of_a_live_daemon(&root, Duration::from_secs(60), Some(&format!("{}\n", unrelated.id())));
        let old = wait_until_held(&root);
        let start = Instant::now();
        let refused = take_over_from(&root, &Holder::signal).map(drop);
        let waited = start.elapsed();
        let (agent_untouched, unrelated_untouched) = (!gone(old), unrelated.try_wait().unwrap().is_none());
        // SAFETY: signalling the agent this test started.
        unsafe { libc::kill(old, libc::SIGKILL) };
        let _ = daemon.kill();
        let _ = daemon.wait();
        let _ = unrelated.kill();
        let _ = unrelated.wait();
        let e = refused.unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::AddrInUse, "{e}");
        assert!(e.to_string().contains(&format!("agent {old},")), "the refusal names the agent that holds the lock: {e}");
        assert!(waited < ORPHAN_WAIT, "a live engine is not waited for as an orphan is: {waited:?}");
        assert!(agent_untouched, "the live engine's agent was signalled");
        assert!(unrelated_untouched, "the unrelated process the lock file names was signalled");
    }

    /// Without a pidfd a holder is pinned by its start time: a signal reaches
    /// it, and never a process with another start time under its pid.
    #[test]
    fn a_holder_pinned_by_start_time_is_signalled_only_under_its_own_pid() {
        let mut child = unrelated_process();
        let pid = child.id() as libc::pid_t;
        let started = start_time(pid).unwrap();
        let reused = Holder { pid, pin: Pin::Started(started + 1), stopped: None, killed: false };
        assert_eq!(reused.signal(libc::SIGTERM).unwrap_err().raw_os_error(), Some(libc::ESRCH));
        assert!(child.try_wait().unwrap().is_none(), "a process with another start time was signalled");
        let same = Holder { pid, pin: Pin::Started(started), stopped: None, killed: false };
        same.signal(libc::SIGTERM).unwrap();
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
    }
}
