//! Returns the data disk's free blocks to the Mac. The disk is a sparse file
//! there, and blocks the guest frees stay allocated in it until the guest
//! discards them. A batch trim, not the `discard` mount option, which would
//! add latency to every delete.

use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

/// How long after a deletion to trim, so the deletions of one prune share a trim.
const AFTER_FREE: Duration = Duration::from_secs(5);
/// How often to trim regardless, for blocks containers free themselves
/// (build caches, temporary files).
const PERIOD: Duration = Duration::from_secs(600);

#[derive(Debug)]
struct Schedule {
    next: Instant,
    running: bool,
}

impl Schedule {
    fn new(now: Instant) -> Self {
        Self { next: now + AFTER_FREE, running: false }
    }

    fn freed(&mut self, now: Instant) {
        self.next = self.next.min(now + AFTER_FREE);
    }

    fn due(&self, now: Instant) -> bool {
        !self.running && now >= self.next
    }

    fn started(&mut self, now: Instant) {
        self.running = true;
        self.next = now + PERIOD;
    }

    fn finished(&mut self) {
        self.running = false;
    }

    /// Milliseconds the event loop may sleep before a trim is due; -1 while
    /// one runs, since its exit wakes the loop.
    fn timeout_ms(&self, now: Instant) -> i32 {
        if self.running {
            return -1;
        }
        self.next.saturating_duration_since(now).as_millis().min(i32::MAX as u128) as i32
    }
}

/// Trims the data filesystem in a forked child: a trim of a large disk takes
/// seconds, and the agent must stay single-threaded for container setup.
pub(super) struct Trim {
    path: CString,
    schedule: Schedule,
    /// The read end of a pipe only the running child holds open; it reads as
    /// end-of-file when the child exits. The agent's `reap` collects the child.
    running: Option<OwnedFd>,
}

impl Trim {
    pub(super) fn new(now: Instant) -> Self {
        let path = CString::new(super::DATA).expect("the data path has no NUL");
        Self { path, schedule: Schedule::new(now), running: None }
    }

    pub(super) fn freed(&mut self, now: Instant) {
        self.schedule.freed(now);
    }

    pub(super) fn fd(&self) -> RawFd {
        self.running.as_ref().map_or(-1, AsRawFd::as_raw_fd)
    }

    pub(super) fn timeout_ms(&self, now: Instant) -> i32 {
        self.schedule.timeout_ms(now)
    }

    /// The child's pipe polled ready: it has exited.
    pub(super) fn child_exited(&mut self) {
        self.running = None;
        self.schedule.finished();
    }

    pub(super) fn start_if_due(&mut self, now: Instant) {
        if !self.schedule.due(now) {
            return;
        }
        self.schedule.started(now);
        match spawn(&self.path) {
            Ok(fd) => self.running = Some(fd),
            Err(e) => {
                eprintln!("ctrs-init: trim: {e}");
                self.schedule.finished();
            }
        }
    }
}

fn spawn(path: &CStr) -> io::Result<OwnedFd> {
    let mut fds = [0; 2];
    // SAFETY: pipe2 writes exactly two descriptors into the array.
    super::sys::check(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } as _, "trim pipe")?;
    // SAFETY: pipe2 returned a fresh read descriptor, owned once.
    let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    // SAFETY: pipe2 returned a fresh write descriptor, owned once.
    let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    // SAFETY: the agent is single-threaded; the child only closes descriptors,
    // opens one path, makes one ioctl, writes to stderr and exits.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        child(path, write);
    }
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(read)
}

/// `struct fstrim_range` from linux/fs.h.
#[repr(C)]
struct FstrimRange {
    start: u64,
    len: u64,
    minlen: u64,
}

fn child(path: &CStr, write: OwnedFd) -> ! {
    let fd = write.as_raw_fd();
    // The child keeps stdio and the pipe whose closing tells the agent it is done.
    if fd > 3 {
        // SAFETY: closing descriptors affects only this forked child.
        unsafe { libc::syscall(libc::SYS_close_range, 3, (fd - 1) as libc::c_uint, 0) };
    }
    // SAFETY: closing descriptors affects only this forked child.
    unsafe { libc::syscall(libc::SYS_close_range, (fd + 1) as libc::c_uint, libc::c_uint::MAX, 0) };
    let failed = match trim(path) {
        Ok(0) => false,
        Ok(bytes) => {
            eprintln!("ctrs-init: trim returned {bytes} free bytes of the data disk to the host");
            false
        }
        Err(e) => {
            eprintln!("ctrs-init: trim: {e}");
            true
        }
    };
    // SAFETY: exit the child without running the parent's destructors.
    unsafe { libc::_exit(i32::from(failed)) }
}

/// FITRIM over the whole filesystem; the kernel reports the bytes it discarded.
fn trim(path: &CStr) -> io::Result<u64> {
    if super::data_disk::degraded() {
        return Err(io::Error::new(io::ErrorKind::ReadOnlyFilesystem, "skipped: the data disk is read-only or recorded an error, so its free-block bitmaps may be wrong"));
    }
    // SAFETY: `path` is a valid C string; the descriptor is owned below.
    let dir = super::sys::check(unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) } as _, "open data filesystem")?;
    // SAFETY: open returned a fresh descriptor.
    let dir = unsafe { OwnedFd::from_raw_fd(dir as RawFd) };
    // ext4 makes a deletion's blocks free only when its journal transaction
    // commits; until then FITRIM skips them.
    // SAFETY: `dir` is a live descriptor on the data filesystem.
    super::sys::check(unsafe { libc::syncfs(dir.as_raw_fd()) } as _, "sync data filesystem")?;
    let mut range = FstrimRange { start: 0, len: u64::MAX, minlen: 0 };
    // SAFETY: FITRIM reads and writes one fstrim_range through the valid pointer.
    super::sys::check(unsafe { libc::ioctl(dir.as_raw_fd(), libc::_IOWR::<FstrimRange>(b'X' as u32, 121), &mut range) } as _, "FITRIM")?;
    Ok(range.len)
}

#[cfg(test)]
mod tests {
    use super::{AFTER_FREE, PERIOD, Schedule};
    use std::time::{Duration, Instant};

    #[test]
    fn trims_soon_after_boot() {
        let boot = Instant::now();
        let s = Schedule::new(boot);
        assert!(!s.due(boot));
        assert_eq!(s.timeout_ms(boot), AFTER_FREE.as_millis() as i32);
        assert!(s.due(boot + AFTER_FREE));
    }

    #[test]
    fn deletions_in_a_burst_share_one_trim() {
        let t0 = Instant::now();
        let mut s = Schedule::new(t0);
        s.started(t0);
        s.finished();
        s.freed(t0 + Duration::from_secs(60));
        s.freed(t0 + Duration::from_secs(62));
        assert!(!s.due(t0 + Duration::from_secs(64)));
        assert!(s.due(t0 + Duration::from_secs(65)));
        s.started(t0 + Duration::from_secs(65));
        assert!(!s.due(t0 + Duration::from_secs(66)));
    }

    #[test]
    fn trims_periodically_without_deletions() {
        let t0 = Instant::now();
        let mut s = Schedule::new(t0);
        s.started(t0);
        s.finished();
        assert!(!s.due(t0 + PERIOD - Duration::from_secs(1)));
        assert_eq!(s.timeout_ms(t0 + PERIOD - Duration::from_secs(1)), 1000);
        assert!(s.due(t0 + PERIOD));
    }

    #[test]
    fn a_deletion_during_a_trim_gets_another_once_it_ends() {
        let t0 = Instant::now();
        let mut s = Schedule::new(t0);
        s.started(t0);
        s.freed(t0 + Duration::from_secs(1));
        assert!(!s.due(t0 + Duration::from_secs(10)), "one trim at a time");
        assert_eq!(s.timeout_ms(t0 + Duration::from_secs(10)), -1);
        s.finished();
        assert!(s.due(t0 + Duration::from_secs(10)));
    }
}
