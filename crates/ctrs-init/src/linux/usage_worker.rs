use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;

use ctrs_proto::{MAX_FRAME, Msg};

pub(super) struct UsageWorker {
    pid: libc::pid_t,
    read: OwnedFd,
    bytes: Vec<u8>,
    eof: bool,
    status: Option<libc::c_int>,
    error: Option<io::Error>,
}

impl UsageWorker {
    pub(super) fn start(layers: &Path, containers: &Path, volumes: &Path) -> io::Result<Self> {
        let mut fds = [0; 2];
        // SAFETY: pipe2 writes exactly two descriptors into the array.
        super::sys::check(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } as _, "usage pipe")?;
        // SAFETY: pipe2 returned two fresh descriptors, each owned once.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        super::sys::set_nonblocking(read.as_raw_fd())?;
        // SAFETY: the child measures, writes its result pipe and exits.
        let pid = unsafe { super::sys::fork() }?;
        if pid == 0 { usage_child(layers, containers, volumes, write); }
        Ok(Self { pid, read, bytes: Vec::new(), eof: false, status: None, error: None })
    }

    pub(super) fn fd(&self) -> RawFd { if self.eof { -1 } else { self.read.as_raw_fd() } }
    pub(super) fn pid(&self) -> libc::pid_t { self.pid }
    pub(super) fn reaped(&mut self, status: libc::c_int) { self.status = Some(status); }
    pub(super) fn complete(&self) -> bool { self.eof && self.status.is_some() }

    pub(super) fn read_ready(&mut self) -> io::Result<()> {
        let mut chunk = [0; 8192];
        loop {
            // SAFETY: read writes at most the size of the live stack buffer.
            let count = unsafe { libc::read(self.read.as_raw_fd(), chunk.as_mut_ptr().cast(), chunk.len()) };
            if count > 0 {
                let count = count as usize;
                if self.bytes.len() + count > MAX_FRAME { return Err(io::Error::new(io::ErrorKind::InvalidData, "usage response exceeds frame limit")); }
                self.bytes.extend_from_slice(&chunk[..count]);
            } else if count == 0 {
                self.eof = true;
                return Ok(());
            } else {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::WouldBlock { return Ok(()); }
                if error.kind() != io::ErrorKind::Interrupted { return Err(error); }
            }
        }
    }

    pub(super) fn fail(&mut self, error: io::Error) {
        self.error = Some(error);
        self.eof = true;
        // SAFETY: the child has not been reaped and cannot have its PID reused.
        if self.status.is_none() { unsafe { libc::kill(self.pid, libc::SIGKILL) }; }
    }

    pub(super) fn finish(mut self) -> io::Result<Vec<u8>> {
        if let Some(error) = self.error.take() { return Err(error); }
        let status = self.status.ok_or_else(|| io::Error::other("usage helper was not reaped"))?;
        if !libc::WIFEXITED(status) || libc::WEXITSTATUS(status) != 0 {
            return Err(io::Error::other("usage helper failed"));
        }
        if self.bytes.len() < 4 || ctrs_proto::frame_len(self.bytes[..4].try_into().expect("four bytes checked")) != Ok(self.bytes.len())
            || !matches!(ctrs_proto::decode(&self.bytes), Ok(Msg::Usage(_))) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid usage helper response"));
        }
        Ok(std::mem::take(&mut self.bytes))
    }
}

impl Drop for UsageWorker {
    fn drop(&mut self) {
        if self.status.is_none() {
            // SAFETY: the child has not been reaped and cannot have its PID reused.
            unsafe { libc::kill(self.pid, libc::SIGKILL) };
        }
    }
}

fn usage_child(layers: &Path, containers: &Path, volumes: &Path, write: OwnedFd) -> ! {
    let fd = write.as_raw_fd();
    // SAFETY: closing descriptor ranges affects only this forked child.
    unsafe {
        if fd > 3 { libc::syscall(libc::SYS_close_range, 3, (fd - 1) as libc::c_uint, 0); }
        libc::syscall(libc::SYS_close_range, (fd + 1) as libc::c_uint, libc::c_uint::MAX, 0);
    }
    let mut frame = Vec::new();
    match super::usage::measure(layers, containers, volumes) {
        Ok(lines) => ctrs_proto::encode_usage(&mut frame, &lines),
        Err(error) => {
            eprintln!("ctrs-init: usage: {error}");
            ctrs_proto::encode_usage(&mut frame, &[ctrs_proto::USAGE_ERROR]);
        }
    }
    let result = File::from(write).write_all(&frame);
    // SAFETY: exit the child without running the parent's destructors.
    unsafe { libc::_exit(i32::from(result.is_err())) }
}

#[cfg(test)]
mod tests {
    use super::super::sys::in_one_thread;
    use super::UsageWorker;

    #[test]
    fn helper_reports_usage_without_a_sibling_thread() {
        let root = std::env::temp_dir().join(format!("ctrs-usage-worker-{}", std::process::id()));
        std::fs::create_dir_all(root.join("layers/one")).unwrap();
        std::fs::create_dir_all(root.join("containers")).unwrap();
        std::fs::create_dir_all(root.join("volumes")).unwrap();
        in_one_thread(std::time::Duration::from_secs(10), || {
            let mut worker = UsageWorker::start(&root.join("layers"), &root.join("containers"), &root.join("volumes")).unwrap();
            assert_eq!(super::super::sys::threads().unwrap(), 1);
            let mut poll = libc::pollfd { fd: worker.fd(), events: libc::POLLIN, revents: 0 };
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !worker.complete() {
                assert!(std::time::Instant::now() < deadline, "usage helper did not finish");
                // SAFETY: poll points at one initialized descriptor for a bounded wait.
                assert!(unsafe { libc::poll(&raw mut poll, 1, 50) } >= 0);
                worker.read_ready().unwrap();
                let mut status = 0;
                // SAFETY: waitpid observes only this test's child without blocking.
                let pid = unsafe { libc::waitpid(worker.pid(), &raw mut status, libc::WNOHANG) };
                if pid > 0 { worker.reaped(status); }
            }
            let frame = worker.finish().unwrap();
            let ctrs_proto::Msg::Usage(lines) = ctrs_proto::decode(&frame).unwrap() else { panic!("expected usage") };
            assert!(lines.iter().any(|line| line.starts_with("l one ")));
        });
        let _ = std::fs::remove_dir_all(root);
    }

    /// An agent that has gained a thread starts no usage helper: the query
    /// fails with the reason instead of forking a copy that could hold a lock
    /// the other thread had taken.
    #[test]
    fn a_usage_helper_is_not_forked_from_an_agent_with_another_thread() {
        let root = std::env::temp_dir().join(format!("ctrs-usage-threads-{}", std::process::id()));
        std::fs::create_dir_all(root.join("layers")).unwrap();
        in_one_thread(std::time::Duration::from_secs(10), || {
            let (release, parked) = std::sync::mpsc::channel::<()>();
            let other = std::thread::spawn(move || parked.recv());
            let refused = match UsageWorker::start(&root.join("layers"), &root.join("containers"), &root.join("volumes")) {
                Ok(_) => panic!("a usage helper was forked from an agent with two threads"),
                Err(e) => e,
            };
            assert!(refused.to_string().contains("fork refused: the agent has 2 threads"), "{refused}");
            let mut status = 0;
            // SAFETY: a non-blocking probe for any child at all.
            assert_eq!(unsafe { libc::waitpid(-1, &raw mut status, libc::WNOHANG) }, -1, "a refused fork left a child");
            drop(release);
            other.join().unwrap().unwrap_err();
        });
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_blocked_usage_scan_does_not_block_a_new_process() {
        let root = std::env::temp_dir().join(format!("ctrs-usage-concurrent-{}", std::process::id()));
        let layers = root.join("layers");
        std::fs::create_dir_all(&layers).unwrap();
        for index in 0..1024 {
            std::fs::create_dir(layers.join(format!("{index:04}-{}", "x".repeat(140)))).unwrap();
        }
        // SAFETY: fork creates an isolated single-threaded test process.
        let test = unsafe { libc::fork() };
        assert!(test >= 0);
        if test == 0 {
            // SAFETY: the test child creates its own process group before starting helpers.
            if unsafe { libc::setpgid(0, 0) } != 0 { unsafe { libc::_exit(1) } }
            let result = std::panic::catch_unwind(|| {
                let mut worker = UsageWorker::start(&layers, &root.join("containers"), &root.join("volumes")).unwrap();
                let mut ready = libc::pollfd { fd: worker.fd(), events: libc::POLLIN, revents: 0 };
                // SAFETY: ready is a live poll descriptor and the wait is bounded.
                assert_eq!(unsafe { libc::poll(&raw mut ready, 1, 5000) }, 1);
                let mut status = 0;
                // SAFETY: this test owns the helper and only polls its status.
                assert_eq!(unsafe { libc::waitpid(worker.pid(), &raw mut status, libc::WNOHANG) }, 0);
                let args = super::super::sys::CloneArgs { exit_signal: libc::SIGCHLD as u64, ..Default::default() };
                // SAFETY: this test process was forked and has only one thread.
                let child = unsafe { super::super::sys::clone3(&args) }.unwrap();
                if child == 0 {
                    let value = format!("container allocation {}", std::process::id());
                    std::hint::black_box(value);
                    // SAFETY: leave the isolated child without parent destructors.
                    unsafe { libc::_exit(0) }
                }
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    // SAFETY: child is this test's unreaped clone.
                    let result = unsafe { libc::waitpid(child, &raw mut status, libc::WNOHANG) };
                    if result == child { break; }
                    assert_eq!(result, 0);
                    assert!(std::time::Instant::now() < deadline, "container allocation stalled");
                    // SAFETY: a zero-fd poll waits for at most ten milliseconds.
                    unsafe { libc::poll(std::ptr::null_mut(), 0, 10) };
                }
                assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
                while !worker.complete() {
                    // SAFETY: ready is a live poll descriptor and the wait is bounded.
                    assert!(unsafe { libc::poll(&raw mut ready, 1, 50) } >= 0);
                    worker.read_ready().unwrap();
                    let _ = super::super::agent::reap(&mut std::collections::HashMap::new(), Some(&mut worker));
                    assert!(std::time::Instant::now() < deadline, "usage helper did not finish");
                }
                let frame = worker.finish().unwrap();
                let ctrs_proto::Msg::Usage(lines) = ctrs_proto::decode(&frame).unwrap() else { panic!("expected usage") };
                assert_eq!(lines.iter().count(), 1024);

                let mut failed = UsageWorker::start(&layers, &root.join("containers"), &root.join("volumes")).unwrap();
                let mut ready = libc::pollfd { fd: failed.fd(), events: libc::POLLIN, revents: 0 };
                // SAFETY: ready is a live poll descriptor and the wait is bounded.
                assert_eq!(unsafe { libc::poll(&raw mut ready, 1, 5000) }, 1);
                failed.fail(std::io::Error::other("injected read failure"));
                while !failed.complete() {
                    let _ = super::super::agent::reap(&mut std::collections::HashMap::new(), Some(&mut failed));
                    assert!(std::time::Instant::now() < deadline, "failed usage helper was not reaped");
                    // SAFETY: a zero-fd poll waits for at most ten milliseconds.
                    unsafe { libc::poll(std::ptr::null_mut(), 0, 10) };
                }
                assert_eq!(failed.finish().unwrap_err().to_string(), "injected read failure");
            });
            // SAFETY: terminate the isolated test process with its assertion result.
            unsafe { libc::_exit(i32::from(result.is_err())) }
        }
        // SAFETY: assigning the test child to its own group races harmlessly with the child's identical call.
        unsafe { libc::setpgid(test, test) };
        let mut status = 0;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            // SAFETY: test is this test's child and has not been reaped.
            let result = unsafe { libc::waitpid(test, &raw mut status, libc::WNOHANG) };
            if result == test { break; }
            assert_eq!(result, 0);
            if std::time::Instant::now() >= deadline {
                // SAFETY: the isolated process group contains only the test and its helpers.
                unsafe { libc::kill(-test, libc::SIGKILL); libc::waitpid(test, &raw mut status, 0); }
                panic!("isolated usage and launch test timed out");
            }
            // SAFETY: a zero-fd poll waits for at most ten milliseconds.
            unsafe { libc::poll(std::ptr::null_mut(), 0, 10) };
        }
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_and_failed_responses_do_not_become_usage() {
        let mut fds = [0; 2];
        // SAFETY: pipe2 writes two owned descriptors.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        // SAFETY: pipe2 returned two fresh descriptors.
        let (read, write) = unsafe { (std::os::fd::OwnedFd::from_raw_fd(fds[0]), std::os::fd::OwnedFd::from_raw_fd(fds[1])) };
        use std::os::fd::FromRawFd;
        drop(write);
        let worker = UsageWorker { pid: 0, read, bytes: vec![1, 2, 3], eof: true, status: Some(0), error: None };
        assert_eq!(worker.finish().unwrap_err().kind(), std::io::ErrorKind::InvalidData);
        let mut fds = [0; 2];
        // SAFETY: pipe2 writes two owned descriptors.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        // SAFETY: pipe2 returned two fresh descriptors.
        let (read, write) = unsafe { (std::os::fd::OwnedFd::from_raw_fd(fds[0]), std::os::fd::OwnedFd::from_raw_fd(fds[1])) };
        drop(write);
        let worker = UsageWorker { pid: 0, read, bytes: Vec::new(), eof: true, status: Some(1 << 8), error: None };
        assert!(worker.finish().is_err());
    }
}
