//! The process's signal handlers. A handler only writes the signal's
//! number to a socket, which is async-signal-safe; whoever installed the
//! handlers reads the socket and acts. Container streams
//! ([`super::streams::Signals`]), plugins ([`super::plugins::run`]),
//! archives written to a file and `ctrs engine check-disk` and
//! `repair-disk` all catch signals through [`Handlers`].

use std::io;
use std::io::Read;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::fd::RawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::AtomicI32;
use std::sync::atomic::Ordering;

/// The socket the handlers write to, or -1 when none is installed.
static NOTE_FD: AtomicI32 = AtomicI32::new(-1);

/// What a reader gets once the handlers are gone; no signal is numbered 0.
const GONE: u8 = 0;

extern "C" fn note_signal(sig: libc::c_int) {
    let fd = NOTE_FD.load(Ordering::Relaxed);
    if fd < 0 {
        return;
    }
    let byte = sig as u8;
    let errno = errno_location();
    // SAFETY: errno_location points at this thread's errno, valid for the thread's life.
    let saved = unsafe { errno.read() };
    // SAFETY: write(2) is async-signal-safe, and the descriptor is never closed once a handler may load it.
    unsafe { libc::write(fd, (&raw const byte).cast(), 1) };
    // SAFETY: as for the read above.
    unsafe { errno.write(saved) };
}

#[cfg(target_os = "macos")]
fn errno_location() -> *mut libc::c_int {
    // SAFETY: __error takes no arguments and returns this thread's errno; async-signal-safe.
    unsafe { libc::__error() }
}

#[cfg(not(target_os = "macos"))]
fn errno_location() -> *mut libc::c_int {
    // SAFETY: __errno_location takes no arguments and returns this thread's errno; async-signal-safe.
    unsafe { libc::__errno_location() }
}

/// Handlers that note the signals they catch on a socket; [`Notes`]
/// reads them. A system call they interrupt resumes (`SA_RESTART`).
/// Dropping puts back the handlers that were there before, and the reader
/// then sees the end.
pub struct Handlers {
    caught: Vec<(libc::c_int, libc::sigaction)>,
    writer: Option<UnixStream>,
    outer: RawFd,
}

impl std::fmt::Debug for Handlers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Handlers").field("signals", &self.caught.iter().map(|(s, _)| s).collect::<Vec<_>>()).finish()
    }
}

/// The signals [`Handlers`] caught, in the order they came.
#[derive(Debug)]
pub struct Notes(UnixStream);

impl Handlers {
    /// Catches `signals`. Fails, putting back whatever it changed, if any
    /// handler cannot be installed.
    pub fn install(signals: &[libc::c_int]) -> io::Result<(Handlers, Notes)> {
        let (reader, writer) = UnixStream::pair()?;
        writer.set_nonblocking(true)?;
        let outer = NOTE_FD.swap(writer.as_raw_fd(), Ordering::SeqCst);
        let mut handlers = Handlers { caught: Vec::new(), writer: Some(writer), outer };
        for &sig in signals {
            handlers.catch(sig)?;
        }
        Ok((handlers, Notes(reader)))
    }

    /// Catches one more signal; one already caught stays as it is.
    pub fn catch(&mut self, sig: libc::c_int) -> io::Result<()> {
        if self.caught.iter().any(|(s, _)| *s == sig) {
            return Ok(());
        }
        // SAFETY: sigaction is a plain C struct; all zeroes is a valid value.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = note_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        // SAFETY: sigemptyset initializes the mask it is handed.
        unsafe { libc::sigemptyset(&mut action.sa_mask) };
        // SAFETY: as above.
        let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
        // SAFETY: both pointers are to live sigaction values; the handler only writes a byte.
        if unsafe { libc::sigaction(sig, &action, &mut old) } != 0 {
            return Err(io::Error::last_os_error());
        }
        self.caught.push((sig, old));
        Ok(())
    }
}

impl Drop for Handlers {
    fn drop(&mut self) {
        for (sig, old) in self.caught.iter().rev() {
            // SAFETY: restores the action sigaction returned for this signal.
            unsafe { libc::sigaction(*sig, old, std::ptr::null_mut()) };
        }
        NOTE_FD.store(self.outer, Ordering::SeqCst);
        if let Some(writer) = self.writer.take() {
            let _ = (&writer).write_all(&[GONE]);
            // The descriptor stays open for the rest of the process: a
            // handler that loaded it before the store above may still write
            // to it, and must not reach a file that reused its number.
            std::mem::forget(writer);
        }
    }
}

/// The signals that end a command which removes a file of its own first,
/// as each would end the process by default.
pub const TERMINATING: [libc::c_int; 4] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];

/// A thread that waits for a signal the handlers catch wherever the command
/// is, even blocked on the engine or on a child process, removes a file and
/// lets the signal end the process. Dropping puts back the previous handlers.
pub struct RemovedOnSignal {
    handlers: Option<Handlers>,
    watcher: Option<std::thread::JoinHandle<()>>,
}

impl RemovedOnSignal {
    pub fn watch(handlers: Handlers, mut notes: Notes, path: PathBuf) -> RemovedOnSignal {
        let watcher = std::thread::spawn(move || {
            let Some(signal) = notes.next() else { return };
            if let Err(e) = std::fs::remove_file(&path)
                && e.kind() != io::ErrorKind::NotFound
            {
                let _ = writeln!(io::stderr(), "WARNING: could not remove {}: {}", path.display(), super::errno_text(&e));
            }
            // SAFETY: SIG_DFL installs no handler, so no code runs asynchronously.
            unsafe { libc::signal(signal, libc::SIG_DFL) };
            // SAFETY: kill sends this process the signal it just caught, now with its default action.
            unsafe { libc::kill(libc::getpid(), signal) };
        });
        RemovedOnSignal { handlers: Some(handlers), watcher: Some(watcher) }
    }
}

impl Drop for RemovedOnSignal {
    fn drop(&mut self) {
        drop(self.handlers.take());
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
    }
}

impl Notes {
    /// The next signal, waiting for one; `None` once the handlers are gone.
    pub fn next(&mut self) -> Option<libc::c_int> {
        let mut byte = [0u8; 1];
        loop {
            match self.0.read(&mut byte) {
                Ok(1) if byte[0] != GONE => return Some(libc::c_int::from(byte[0])),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                _ => return None,
            }
        }
    }

    /// A signal that has already come, without waiting.
    pub fn try_next(&mut self) -> Option<libc::c_int> {
        let mut fd = libc::pollfd { fd: self.0.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: poll on one pollfd owned by this frame, without waiting.
        let ready = unsafe { libc::poll(&mut fd, 1, 0) };
        if ready == 1 { self.next() } else { None }
    }

    /// The socket, for waiting on it with others in `poll`.
    pub fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caught_signals_arrive_in_order_and_the_end_follows_the_handlers() {
        let (handlers, mut notes) = Handlers::install(&[libc::SIGUSR1, libc::SIGUSR2]).unwrap();
        assert_eq!(notes.try_next(), None);
        // SAFETY: SIGUSR2 has this module's handler, which only writes a byte.
        unsafe { libc::raise(libc::SIGUSR2) };
        // SAFETY: as for SIGUSR2.
        unsafe { libc::raise(libc::SIGUSR1) };
        assert_eq!((notes.next(), notes.try_next(), notes.try_next()), (Some(libc::SIGUSR2), Some(libc::SIGUSR1), None));
        drop(handlers);
        assert_eq!(notes.next(), None);
    }
}
