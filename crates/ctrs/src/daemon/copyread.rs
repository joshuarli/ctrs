use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufRead, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ctrs_proto::COPY_WINDOW;

const READ_SIZE: usize = 256 * 1024;

/// The zeros a whole archive ends with: a tar's two last blocks.
const ARCHIVE_END: usize = 1024;

/// The longest the pump waits for the stream to become readable before it
/// looks again. macOS can lose the wakeup a blocked read is owed when its
/// peer shuts down writing (a plain socketpair missed it 3 times in 20,000),
/// which left a finished copy waiting for the guest to close; a fresh wait
/// sees the end at once.
const RECHECK_MS: libc::c_int = 1000;

/// Waits up to `timeout_ms` for any of `events` on `fd`: true when one is
/// ready (or the peer hung up), false when the time ran out or a signal
/// came first.
fn wait_ready(fd: BorrowedFd<'_>, events: libc::c_short, timeout_ms: libc::c_int) -> io::Result<bool> {
    let mut p = libc::pollfd { fd: fd.as_raw_fd(), events, revents: 0 };
    // SAFETY: `p` is one valid pollfd that outlives the call.
    match unsafe { libc::poll(&mut p, 1, timeout_ms) } {
        n if n > 0 => Ok(true),
        0 => Ok(false),
        _ => {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted { Ok(false) } else { Err(e) }
        }
    }
}

/// Ends what goes to the guest on `fd` and waits up to `limit` until the
/// guest has closed its side.
pub fn wait_closed(fd: OwnedFd, limit: Duration) {
    let mut conn = File::from(fd);
    // SAFETY: a valid descriptor; a peer that is gone already is no matter.
    unsafe { libc::shutdown(conn.as_raw_fd(), libc::SHUT_WR) };
    let (until, mut rest) = (Instant::now() + limit, [0; 4096]);
    while Instant::now() < until {
        match wait_ready(conn.as_fd(), libc::POLLIN, RECHECK_MS) {
            Ok(true) if matches!(conn.read(&mut rest), Ok(1..)) => {}
            Ok(false) => {}
            _ => return,
        }
    }
}

pub struct CopyReader<C> {
    shared: Arc<Shared>,
    socket: UnixStream,
    pump: Option<JoinHandle<()>>,
    chunk: Vec<u8>,
    pos: usize,
    taken: u64,
    acked: Option<u64>,
    /// For an archive, how many zeros what was read ends with, as far as
    /// [`ARCHIVE_END`]. The stream itself has no mark of its end: a guest that
    /// failed says so after what it sent, and one that died just stops.
    zeros: Option<usize>,
    _conn: C,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    chunks: VecDeque<Vec<u8>>,
    held: u64,
    tail: Tail,
    stopping: bool,
}

#[derive(Default)]
enum Tail {
    #[default]
    Open,
    Ended,
    Failed(io::Error),
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait<'a>(&self, g: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.changed.wait(g).unwrap_or_else(|e| e.into_inner())
    }
}

impl<C> CopyReader<C> {
    pub fn new(fd: OwnedFd, conn: C) -> io::Result<CopyReader<C>> {
        let socket = UnixStream::from(fd);
        let from = File::from(OwnedFd::from(socket.try_clone()?));
        let shared = Arc::new(Shared::default());
        let theirs = shared.clone();
        let pump = std::thread::Builder::new().name("ctrs-copy-read".into()).spawn(move || pump(from, &theirs))?;
        Ok(CopyReader { shared, socket, pump: Some(pump), chunk: Vec::new(), pos: 0, taken: 0, acked: Some(0), zeros: None, _conn: conn })
    }

    /// [`CopyReader::new`] for a tar archive, which fails where the stream
    /// ends before the archive does.
    pub fn archive(fd: OwnedFd, conn: C) -> io::Result<CopyReader<C>> {
        let mut r = CopyReader::new(fd, conn)?;
        r.zeros = Some(0);
        Ok(r)
    }

    /// Why an archive that ended without its last blocks was cut short.
    fn cut_short(&self) -> io::Error {
        // The guest's reason follows the last bytes of the archive.
        let last = &self.chunk[self.chunk.len().saturating_sub(4096)..];
        let said = (0..last.len()).map(|at| &last[at..]).find_map(|frame| match (frame.first_chunk().map(ctrs_proto::frame_len), ctrs_proto::decode(frame)) {
            (Some(Ok(len)), Ok(ctrs_proto::Msg::Error(why))) if len == frame.len() => Some(why.to_owned()),
            _ => None,
        });
        let why = said.unwrap_or_else(|| "the guest stopped sending it".into());
        crate::diag::warn!("an archive was cut short", error = why);
        io::Error::new(io::ErrorKind::UnexpectedEof, format!("the archive was cut short: {why}"))
    }
}

fn pump(mut from: File, shared: &Shared) {
    let mut buf = vec![0u8; READ_SIZE];
    loop {
        let room = {
            let mut g = shared.lock();
            while g.held >= COPY_WINDOW && !g.stopping {
                g = shared.wait(g);
            }
            if g.stopping {
                return;
            }
            (COPY_WINDOW - g.held) as usize
        };
        let read = match wait_ready(from.as_fd(), libc::POLLIN, RECHECK_MS) {
            Ok(false) => continue,
            Ok(true) => from.read(&mut buf[..room.min(READ_SIZE)]),
            Err(e) => Err(e),
        };
        let mut g = shared.lock();
        match read {
            Ok(0) => g.tail = Tail::Ended,
            Ok(n) => {
                g.held += n as u64;
                g.chunks.push_back(buf[..n].to_vec());
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            // The copy sender writes every byte, then closes; the reader's
            // last acknowledgement can reach that closed socket and come
            // back as a reset. The close is the data's own end (this stream
            // carries nothing but bytes, with no length in front), so a
            // reset after the sender's last write is the end of the stream:
            // without this a complete `docker export` ended the HTTP stream
            // without its last chunk and the client reported `unexpected
            // EOF` (seen on a Linux host, 2026-11-30).
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => g.tail = Tail::Ended,
            Err(e) => g.tail = Tail::Failed(e),
        }
        let done = !matches!(g.tail, Tail::Open);
        drop(g);
        shared.changed.notify_all();
        if done {
            return;
        }
    }
}

impl<C> BufRead for CopyReader<C> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.pos == self.chunk.len() {
            if let Some(acked) = self.acked
                && self.taken - acked >= COPY_WINDOW / 4
            {
                self.acked = self.socket.write_all(&self.taken.to_be_bytes()).ok().map(|()| self.taken);
            }
            let mut g = self.shared.lock();
            loop {
                if let Some(c) = g.chunks.pop_front() {
                    g.held -= c.len() as u64;
                    drop(g);
                    self.shared.changed.notify_all();
                    if let Some(zeros) = &mut self.zeros {
                        let end = c.iter().rev().take(ARCHIVE_END).take_while(|b| **b == 0).count();
                        *zeros = if end == c.len() { ARCHIVE_END.min(*zeros + end) } else { end };
                    }
                    self.chunk = c;
                    self.pos = 0;
                    break;
                }
                match &mut g.tail {
                    Tail::Open => g = self.shared.wait(g),
                    Tail::Ended if self.zeros.is_some_and(|z| z < ARCHIVE_END) => {
                        drop(g);
                        return Err(self.cut_short());
                    }
                    Tail::Ended => return Ok(&[]),
                    Tail::Failed(e) => {
                        let again = io::Error::new(e.kind(), e.to_string());
                        return Err(std::mem::replace(e, again));
                    }
                }
            }
        }
        Ok(&self.chunk[self.pos..])
    }

    fn consume(&mut self, n: usize) {
        let n = n.min(self.chunk.len() - self.pos);
        self.pos += n;
        self.taken += n as u64;
    }
}

impl<C> Read for CopyReader<C> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let data = self.fill_buf()?;
        let n = data.len().min(out.len());
        out[..n].copy_from_slice(&data[..n]);
        self.consume(n);
        Ok(n)
    }
}

impl<C> Drop for CopyReader<C> {
    fn drop(&mut self) {
        self.shared.lock().stopping = true;
        self.shared.changed.notify_all();
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
        if let Some(pump) = self.pump.take()
            && pump.join().is_err()
        {
            crate::diag::warn!("a copy stream's reader thread panicked");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::CopyReader;
    use ctrs_proto::COPY_WINDOW;
    use std::io::{BufRead, Read, Write};
    use std::os::fd::{AsFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    /// The fake guest is non-blocking and waits on readiness against one
    /// deadline, so a slow scheduler delays it and only a stream that never
    /// becomes ready fails it, naming the step.
    struct Guest {
        socket: UnixStream,
        deadline: Instant,
    }

    impl Guest {
        fn ready(&self, events: libc::c_short, step: &str) -> std::io::Result<()> {
            loop {
                let left = self.deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, format!("the guest waited 20 s to {step}")));
                }
                if super::wait_ready(self.socket.as_fd(), events, left.as_millis().min(100) as libc::c_int)? {
                    return Ok(());
                }
            }
        }

        fn send(&mut self, mut data: &[u8]) -> std::io::Result<()> {
            while !data.is_empty() {
                self.ready(libc::POLLOUT, "send")?;
                match self.socket.write(data) {
                    Ok(n) => data = &data[n..],
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }

        /// Reads until `out` is full or the stream ends; how much it read.
        fn recv(&mut self, out: &mut [u8], step: &str) -> std::io::Result<usize> {
            let mut got = 0;
            while got < out.len() {
                self.ready(libc::POLLIN, step)?;
                match self.socket.read(&mut out[got..]) {
                    Ok(0) => break,
                    Ok(n) => got += n,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(got)
        }
    }

    /// A `docker export` whose guest failed half-way answered with what it had
    /// so far, as a complete response.
    #[test]
    fn an_archive_that_ends_early_is_an_error_with_the_guests_reason() {
        let read = |parts: &[&[u8]]| {
            let (host, mut guest) = UnixStream::pair().unwrap();
            let mut r = CopyReader::archive(OwnedFd::from(host), ()).unwrap();
            for part in parts {
                guest.write_all(part).unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
            drop(guest);
            let mut got = Vec::new();
            r.read_to_end(&mut got).map(|_| got.len()).map_err(|e| e.to_string())
        };
        let member = [&[b'm'; 512][..], &[b'd'; 512]].concat();
        let mut failed = Vec::new();
        ctrs_proto::Msg::Error("Input/output error (os error 5)").encode(&mut failed);
        assert_eq!(read(&[&member, &[0; 1024]]), Ok(2048));
        assert_eq!(read(&[&member, &[0; 700], &[0; 324]]), Ok(2048), "its end in two pieces");
        let cut = |why: &str| Err(format!("the archive was cut short: {why}"));
        assert_eq!(read(&[&member, &failed]), cut("Input/output error (os error 5)"));
        assert_eq!(read(&[&member, &[0; 1024], &failed]), cut("Input/output error (os error 5)"), "an older guest writes an end before the reason");
        assert_eq!(read(&[&member, &[0; 512]]), cut("the guest stopped sending it"));
        assert_eq!(read(&[]), cut("the guest stopped sending it"));
    }

    #[test]
    fn a_whole_window_is_read_before_anything_is_taken_and_taking_it_acknowledges() {
        let (host, guest) = UnixStream::pair().unwrap();
        let mut r = CopyReader::new(OwnedFd::from(host), ()).unwrap();
        let window = COPY_WINDOW as usize;
        let more = 1 << 20;
        guest.set_nonblocking(true).unwrap();
        let mut guest = Guest { socket: guest, deadline: Instant::now() + Duration::from_secs(20) };
        let (sent_window, window_sent) = std::sync::mpsc::channel();
        let sender = std::thread::spawn(move || -> std::io::Result<u64> {
            let data: Vec<u8> = (0..window + more).map(|i| (i % 251) as u8).collect();
            guest.send(&data[..window])?;
            sent_window.send(()).unwrap();
            let mut ack = [0u8; 8];
            assert_eq!(guest.recv(&mut ack, "read the first acknowledgement")?, ack.len());
            guest.send(&data[window..])?;
            guest.socket.shutdown(std::net::Shutdown::Write)?;
            let mut rest = vec![0u8; 64];
            let acks = guest.recv(&mut rest, "see the reader close")?;
            assert!(acks < rest.len() && acks % 8 == 0, "{acks} bytes of acknowledgements");
            Ok(u64::from_be_bytes(ack))
        });
        window_sent.recv_timeout(Duration::from_secs(20)).expect("the window was read with nothing taken");
        let mut got = Vec::new();
        r.read_to_end(&mut got).unwrap();
        drop(r);
        let acked = sender.join().unwrap().unwrap();
        assert!((COPY_WINDOW / 4..=COPY_WINDOW).contains(&acked), "acknowledged {acked}");
        assert_eq!(got.len(), window + more);
        assert!(got.iter().enumerate().all(|(i, &b)| b == (i % 251) as u8));
    }

    #[test]
    fn a_sender_that_closes_ends_the_stream_with_every_byte() {
        // A copy sender writes its bytes and closes: the reader sees all of
        // them and then the end of the stream (never an error), which is what
        // `docker export`'s tar and `docker cp`'s archives rely on.
        let (host, mut guest) = UnixStream::pair().unwrap();
        let mut r = CopyReader::new(OwnedFd::from(host), ()).unwrap();
        let data: Vec<u8> = (0..4096).map(|i| (i % 253) as u8).collect();
        guest.write_all(&data).unwrap();
        guest.shutdown(std::net::Shutdown::Write).unwrap();
        let mut got = Vec::new();
        let mut buf = vec![0u8; 512];
        loop {
            match r.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => got.extend_from_slice(&buf[..n]),
                Err(e) => panic!("read: {e}"),
            }
        }
        assert_eq!(got, data);
    }

    #[test]
    fn dropping_a_reader_mid_copy_stops_its_thread() {
        let (host, mut guest) = UnixStream::pair().unwrap();
        let mut r = CopyReader::new(OwnedFd::from(host), ()).unwrap();
        guest.write_all(b"partial").unwrap();
        assert_eq!(r.fill_buf().unwrap(), b"partial");
        drop(r);
        let mut b = [0u8; 1];
        assert_eq!(guest.read(&mut b).unwrap(), 0, "the guest sees the copy abandoned");
    }
}
