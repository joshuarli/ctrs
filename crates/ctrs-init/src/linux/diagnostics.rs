//! Lines on standard error that can neither end the agent nor hold it up.
//!
//! On a Linux host that is a pipe which the engine reads. The standard
//! `eprintln!` panics once the engine is gone, and a panic aborts: the agent
//! ended before it had stopped the containers and taken its network down. It
//! waits when the engine does not read, as with its own output on a terminal
//! that is stopped, and with it waits everything the agent does. In the VM it
//! is the console, which always takes a line. This one takes the standard
//! one's place in every module here, and drops the line instead.

use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};

/// A pipe that is ready for writing has room for this much.
const MAX_LINE: usize = 4096;

macro_rules! eprintln {
    ($($message:tt)*) => { $crate::linux::diagnostics::line(format_args!($($message)*)) };
}

pub fn line(message: std::fmt::Arguments<'_>) {
    // The test harness collects what the standard macro prints.
    if cfg!(test) {
        return std::eprintln!("{message}");
    }
    // SAFETY: only names the descriptor, and a closed one is refused below.
    let stderr = unsafe { BorrowedFd::borrow_raw(libc::STDERR_FILENO) };
    // Each time anew: a container's process has another one before its exec.
    match reopen(stderr) {
        Some(own) => write_line(own.as_raw_fd(), message),
        None => write_line(stderr.as_raw_fd(), message),
    }
}

/// Opens a terminal or a pipe a second time, so that a write to it never
/// waits: another writer may take the room first, and a terminal is ready
/// while it has any at all. The descriptor itself is shared with the engine
/// and stays as it is. A regular file never waits, and opened again would
/// start at its beginning.
fn reopen(out: BorrowedFd<'_>) -> Option<OwnedFd> {
    // SAFETY: stat is plain data, filled by fstat, and isatty only looks.
    let waits = unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        (libc::fstat(out.as_raw_fd(), &mut st) == 0 && st.st_mode & libc::S_IFMT == libc::S_IFIFO) || libc::isatty(out.as_raw_fd()) == 1
    };
    let path = std::ffi::CString::new(format!("/proc/self/fd/{}", out.as_raw_fd())).ok().filter(|_| waits)?;
    // SAFETY: opens a valid path; the descriptor is owned at once.
    unsafe {
        let fd = libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC);
        (fd >= 0).then(|| OwnedFd::from_raw_fd(fd))
    }
}

/// One write of the whole line, cut to [`MAX_LINE`], if there is room for it.
fn write_line(out: RawFd, message: std::fmt::Arguments<'_>) {
    let mut bytes = message.to_string().into_bytes();
    bytes.truncate(MAX_LINE - 1);
    bytes.push(b'\n');
    let mut ready = libc::pollfd { fd: out, events: libc::POLLOUT, revents: 0 };
    // SAFETY: one live pollfd and no wait, then a write from a buffer this
    // function owns. A failure is the reader's loss.
    unsafe {
        if libc::poll(&mut ready, 1, 0) == 1 && ready.revents & libc::POLLOUT != 0 {
            libc::write(out, bytes.as_ptr().cast(), bytes.len());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, Write};
    use std::os::fd::AsFd;

    #[test]
    fn a_line_that_cannot_be_written_is_dropped() {
        write_line(std::fs::File::options().write(true).open("/dev/full").unwrap().as_raw_fd(), format_args!("full disk"));
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        write_line(writer.as_raw_fd(), format_args!("no reader"));

        // Whole lines fill the pipe, and further ones are dropped, although
        // whoever shares the descriptor still waits for room.
        let (mut reader, writer) = std::io::pipe().unwrap();
        let own = reopen(writer.as_fd()).unwrap();
        for n in 0..100 {
            write_line(own.as_raw_fd(), format_args!("{n} {}", "x".repeat(2 * MAX_LINE)));
        }
        // SAFETY: reads the flags of a descriptor this test owns.
        assert_eq!(unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_GETFL) } & libc::O_NONBLOCK, 0);
        drop((own, writer));
        let mut text = String::new();
        reader.read_to_string(&mut text).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert!(text.ends_with('\n') && (2..100).contains(&lines.len()), "{} lines", lines.len());
        assert!(lines.iter().enumerate().all(|(n, l)| l.len() == MAX_LINE - 1 && l.starts_with(&format!("{n} "))), "a line is cut in two");
    }

    #[test]
    fn a_line_goes_to_the_end_of_an_ordinary_file() {
        let path = std::env::temp_dir().join(format!("ctrs-init-log-{}", std::process::id()));
        let mut file = std::fs::File::options().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        file.write_all(b"before\n").unwrap();
        assert!(reopen(file.as_fd()).is_none());
        write_line(file.as_raw_fd(), format_args!("ctrs-init: {}", 7));
        file.rewind().unwrap();
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "before\nctrs-init: 7\n");
    }
}
