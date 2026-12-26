//! Returns the data disk's free blocks to the Mac. The disk is a sparse file
//! there, and blocks the guest frees stay allocated in it until the guest
//! discards them. A batch trim, not the `discard` mount option, which would
//! add latency to every delete.

use std::ffi::{CStr, CString};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

/// How long after a deletion to trim, so the deletions of one prune share a trim.
const AFTER_FREE: Duration = Duration::from_secs(5);
/// How often to trim regardless, for blocks containers free themselves
/// (build caches, temporary files).
const PERIOD: Duration = Duration::from_secs(600);
/// How often at most to trim every block group again (CTRS-263). ext4 skips a
/// group it has trimmed until blocks in it are freed, but marks it only once
/// it is through: what is freed behind the trim meanwhile stays allocated on
/// the Mac, and later trims find nothing to do.
const EVERY_GROUP: Duration = Duration::from_secs(3600);

#[derive(Debug)]
struct Schedule {
    next: Instant,
    running: bool,
    /// The earliest the next trim of every group may be.
    every_group: Instant,
    /// Whether a trim since the last one of every group may have missed
    /// blocks: only one that discarded something can have.
    missed: bool,
}

impl Schedule {
    fn new(now: Instant) -> Self {
        Self { next: now + AFTER_FREE, running: false, every_group: now, missed: true }
    }

    fn freed(&mut self, now: Instant) {
        self.next = self.next.min(now + AFTER_FREE);
    }

    fn due(&self, now: Instant) -> bool {
        !self.running && now >= self.next
    }

    /// Whether the trim is to take every group.
    fn started(&mut self, now: Instant) -> bool {
        self.running = true;
        self.next = now + PERIOD;
        let every_group = self.missed && now >= self.every_group;
        if every_group {
            self.every_group = now + EVERY_GROUP;
            self.missed = false;
        }
        every_group
    }

    /// `missed` says that the trim discarded something, and was not one of
    /// every group: that one always does, and must not lead to the next.
    fn finished(&mut self, missed: bool) {
        self.running = false;
        self.missed |= missed;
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
    /// end-of-file when the child exits, after a byte if the trim may have
    /// missed blocks. The agent's `reap` collects the child.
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

    /// The child's pipe polled ready: it has exited, or is about to.
    pub(super) fn child_exited(&mut self) {
        let missed = self.running.take().is_some_and(|pipe| matches!(std::fs::File::from(pipe).read(&mut [0]), Ok(1)));
        self.schedule.finished(missed);
    }

    pub(super) fn start_if_due(&mut self, now: Instant) {
        if !self.schedule.due(now) {
            return;
        }
        let every_group = self.schedule.started(now);
        match spawn(&self.path, every_group) {
            Ok(fd) => self.running = Some(fd),
            Err(e) => {
                eprintln!("ctrs-init: trim: {e}");
                self.schedule.finished(every_group);
            }
        }
    }
}

fn spawn(path: &CStr, every_group: bool) -> io::Result<OwnedFd> {
    let mut fds = [0; 2];
    // SAFETY: pipe2 writes exactly two descriptors into the array.
    super::sys::check(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } as _, "trim pipe")?;
    // SAFETY: pipe2 returned a fresh read descriptor, owned once.
    let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    // SAFETY: pipe2 returned a fresh write descriptor, owned once.
    let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    // SAFETY: the child only closes descriptors, opens one path, makes one or
    // two ioctls, writes to stderr and the pipe, and exits.
    if unsafe { super::sys::fork() }? == 0 {
        child(path, every_group, write);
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

fn child(path: &CStr, every_group: bool, write: OwnedFd) -> ! {
    let fd = write.as_raw_fd();
    // The child keeps stdio and the pipe whose closing tells the agent it is done.
    if fd > 3 {
        // SAFETY: closing descriptors affects only this forked child.
        unsafe { libc::syscall(libc::SYS_close_range, 3, (fd - 1) as libc::c_uint, 0) };
    }
    // SAFETY: closing descriptors affects only this forked child.
    unsafe { libc::syscall(libc::SYS_close_range, (fd + 1) as libc::c_uint, libc::c_uint::MAX, 0) };
    let failed = match trim(path, every_group) {
        Ok(0) => false,
        Ok(bytes) if every_group => {
            eprintln!("ctrs-init: trim went over all {bytes} free bytes of the data disk");
            false
        }
        Ok(bytes) => {
            let _ = std::fs::File::from(write).write_all(&[1]);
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

/// FITRIM over the whole filesystem; the kernel reports the bytes it
/// discarded. `every_group` has it take the groups it holds for trimmed too.
fn trim(path: &CStr, every_group: bool) -> io::Result<u64> {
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
    if every_group {
        // ext4 keeps to a group's mark only while no smaller extents are
        // asked for than the last time, so a short trim of large ones first
        // makes the next one take every group.
        fitrim(&dir, FstrimRange { start: 0, len: 16 << 20, minlen: 16 << 20 })?;
    }
    fitrim(&dir, FstrimRange { start: 0, len: u64::MAX, minlen: 0 })
}

fn fitrim(dir: &OwnedFd, mut range: FstrimRange) -> io::Result<u64> {
    // SAFETY: FITRIM reads and writes one fstrim_range through the valid pointer.
    super::sys::check(unsafe { libc::ioctl(dir.as_raw_fd(), libc::_IOWR::<FstrimRange>(b'X' as u32, 121), &mut range) } as _, "FITRIM")?;
    Ok(range.len)
}

#[cfg(test)]
mod tests {
    use super::{AFTER_FREE, EVERY_GROUP, PERIOD, Schedule};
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
        s.finished(false);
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
        s.finished(false);
        assert!(!s.due(t0 + PERIOD - Duration::from_secs(1)));
        assert_eq!(s.timeout_ms(t0 + PERIOD - Duration::from_secs(1)), 1000);
        assert!(s.due(t0 + PERIOD));
    }

    /// CTRS-263: what a trim missed is found by a later one, and a disk where
    /// nothing is freed is left alone.
    #[test]
    fn every_group_is_trimmed_again_at_most_hourly_and_only_after_discards() {
        let t0 = Instant::now();
        let mut s = Schedule::new(t0);
        assert!(s.started(t0), "ext4 has marked nothing yet");
        s.finished(false);
        let later = t0 + EVERY_GROUP;
        assert!(!s.started(later), "nothing was discarded since");
        s.finished(true);
        assert!(s.started(later + PERIOD));
        s.finished(false);
        assert!(!s.started(later + 2 * PERIOD));
        s.finished(true);
        assert!(!s.started(later + 3 * PERIOD), "too soon");
        s.finished(false);
        assert!(s.started(later + PERIOD + EVERY_GROUP));
    }

    #[test]
    fn a_deletion_during_a_trim_gets_another_once_it_ends() {
        let t0 = Instant::now();
        let mut s = Schedule::new(t0);
        s.started(t0);
        s.freed(t0 + Duration::from_secs(1));
        assert!(!s.due(t0 + Duration::from_secs(10)), "one trim at a time");
        assert_eq!(s.timeout_ms(t0 + Duration::from_secs(10)), -1);
        s.finished(false);
        assert!(s.due(t0 + Duration::from_secs(10)));
    }
}
