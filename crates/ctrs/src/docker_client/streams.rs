//! Container streams as the Docker CLI 29.10.0 carries them: moby's
//! `stdcopy` framing of stdout and stderr, the raw bytes of a TTY, hijacked
//! attach and exec connections with stdin's half-close and detach keys
//! (`cli/command/container/hijack.go`, moby `term`), the terminal's raw mode,
//! resizes (`tty.go`) and the signals a command forwards or ends on
//! (`signals.go`, `cmd/docker/docker.go`).
//!
//! Writes go straight to the file descriptors, unbuffered, as Go writes
//! `os.Stdout`, so a TTY's bytes appear as they arrive.

use std::io;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::AtomicI32;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Once;

use super::api::Api;
use super::api::Query;
use super::transport::RequestBody;
use super::transport::Response;
use super::Environment;
use super::Exit;
use super::Failure;

/// A file descriptor written without buffering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fd(pub libc::c_int);

pub const STDIN: Fd = Fd(libc::STDIN_FILENO);
pub const STDOUT: Fd = Fd(libc::STDOUT_FILENO);
pub const STDERR: Fd = Fd(libc::STDERR_FILENO);

impl Fd {
    pub fn is_terminal(self) -> bool {
        // SAFETY: isatty only inspects the descriptor.
        unsafe { libc::isatty(self.0) == 1 }
    }

    /// The terminal's `(rows, columns)`, or `(0, 0)` when it is not one.
    pub fn size(self) -> (u16, u16) {
        // SAFETY: winsize is a plain C struct; all zeroes is a valid value.
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        // SAFETY: TIOCGWINSZ writes one winsize into the struct it is given.
        if unsafe { libc::ioctl(self.0, libc::TIOCGWINSZ, &mut ws) } != 0 {
            return (0, 0);
        }
        (ws.ws_row, ws.ws_col)
    }

    fn read(self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            // SAFETY: buf is valid for writes of buf.len() bytes.
            let n = unsafe { libc::read(self.0, buf.as_mut_ptr().cast(), buf.len()) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
}

impl Write for Fd {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            // SAFETY: buf is valid for reads of buf.len() bytes.
            let n = unsafe { libc::write(self.0, buf.as_ptr().cast(), buf.len()) };
            if n >= 0 {
                return Ok(n as usize);
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Writes to stderr as it is; a failure is not reported, as Go's
/// diagnostics ignore theirs.
pub fn write_stderr(bytes: &[u8]) {
    let _ = Fd(libc::STDERR_FILENO).write_all(bytes);
}

/// How copying a stream to the terminal failed.
#[derive(Debug)]
pub enum CopyError {
    /// Reading the engine's stream failed.
    Read(io::Error),
    /// Writing to stdout or stderr failed.
    Write(io::Error),
    /// The stream reported an error or was not framed as Docker frames it.
    Stream(String),
}

impl From<CopyError> for Failure {
    fn from(e: CopyError) -> Failure {
        match e {
            CopyError::Write(e) if e.kind() == io::ErrorKind::BrokenPipe => Failure { exit: Exit::Signal(libc::SIGPIPE), message: String::new() },
            CopyError::Read(e) | CopyError::Write(e) => Failure::general(super::errno_text(&e)),
            CopyError::Stream(message) => Failure::general(message),
        }
    }
}

const FRAME_HEADER: usize = 8;

/// Frames up to this size are written whole, once they have all arrived,
/// as `stdcopy` writes every frame; a larger one goes through in pieces so
/// memory stays bounded.
const WHOLE_FRAME: usize = 1 << 20;

fn read_some(src: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match src.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

/// moby's `stdcopy.StdCopy`: each frame is an 8-byte header (stream, three
/// zero bytes, big-endian length) and the payload, which goes to `out` for
/// stdin and stdout and to `err` for stderr. A system-error frame ends the
/// copy with its message. A stream that ends inside a header or a frame
/// ends the copy without error, and the partial frame is dropped.
pub fn demux(src: &mut dyn Read, out: &mut dyn Write, err: &mut dyn Write) -> Result<u64, CopyError> {
    let mut buf = vec![0u8; 32 * 1024 + FRAME_HEADER];
    let mut have = 0usize;
    let mut written = 0u64;
    loop {
        while have < FRAME_HEADER {
            match read_some(src, &mut buf[have..]).map_err(CopyError::Read)? {
                0 => return Ok(written),
                n => have += n,
            }
        }
        let stream = buf[0];
        let size = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
        let target: &mut dyn Write = match stream {
            0 | 1 => &mut *out,
            2 => &mut *err,
            3 => &mut io::sink(),
            other => return Err(CopyError::Stream(format!("unrecognized stream: {other}"))),
        };
        let frame = FRAME_HEADER + size;
        if frame <= WHOLE_FRAME {
            if buf.len() < frame {
                buf.resize(frame, 0);
            }
            while have < frame {
                match read_some(src, &mut buf[have..]).map_err(CopyError::Read)? {
                    0 => return Ok(written),
                    n => have += n,
                }
            }
            if stream == 3 {
                return Err(CopyError::Stream(format!("error from daemon in stream: {}", String::from_utf8_lossy(&buf[FRAME_HEADER..frame]))));
            }
            target.write_all(&buf[FRAME_HEADER..frame]).map_err(CopyError::Write)?;
            written += size as u64;
            buf.copy_within(frame..have, 0);
            have -= frame;
            continue;
        }
        let mut left = size;
        let mut message = Vec::new();
        let start = FRAME_HEADER;
        let mut chunk = have - start;
        let mut from = start;
        loop {
            let take = chunk.min(left);
            if stream == 3 {
                message.extend_from_slice(&buf[from..from + take].iter().copied().take(WHOLE_FRAME.saturating_sub(message.len())).collect::<Vec<_>>());
            } else {
                target.write_all(&buf[from..from + take]).map_err(CopyError::Write)?;
                written += take as u64;
            }
            left -= take;
            if left == 0 {
                buf.copy_within(from + take..from + chunk, 0);
                have = chunk - take;
                break;
            }
            from = 0;
            chunk = match read_some(src, &mut buf[..]).map_err(CopyError::Read)? {
                0 => return Ok(written),
                n => n,
            };
        }
        if stream == 3 {
            return Err(CopyError::Stream(format!("error from daemon in stream: {}", String::from_utf8_lossy(&message))));
        }
    }
}

/// A TTY's stream: the bytes as they arrive.
pub fn copy_raw(src: &mut dyn Read, out: &mut dyn Write) -> Result<u64, CopyError> {
    let mut buf = vec![0u8; 32 * 1024];
    let mut written = 0u64;
    loop {
        let n = read_some(src, &mut buf).map_err(CopyError::Read)?;
        if n == 0 {
            return Ok(written);
        }
        out.write_all(&buf[..n]).map_err(CopyError::Write)?;
        written += n as u64;
    }
}

/// The detach sequence when none is configured: ctrl-p, ctrl-q.
pub const DEFAULT_DETACH_KEYS: [u8; 2] = [16, 17];

/// moby's `term.ToBytes`: comma-separated keys, each one character,
/// `ctrl-@` to `ctrl-_`, or `DEL`.
pub fn detach_key_bytes(keys: &str) -> Result<Vec<u8>, String> {
    const CTRL: [&str; 32] = [
        "ctrl-@", "ctrl-a", "ctrl-b", "ctrl-c", "ctrl-d", "ctrl-e", "ctrl-f", "ctrl-g", "ctrl-h", "ctrl-i", "ctrl-j", "ctrl-k", "ctrl-l", "ctrl-m", "ctrl-n", "ctrl-o", "ctrl-p", "ctrl-q",
        "ctrl-r", "ctrl-s", "ctrl-t", "ctrl-u", "ctrl-v", "ctrl-w", "ctrl-x", "ctrl-y", "ctrl-z", "ctrl-[", "ctrl-\\", "ctrl-]", "ctrl-^", "ctrl-_",
    ];
    let mut codes = Vec::new();
    for key in keys.split(',') {
        if key.len() == 1 {
            codes.push(key.as_bytes()[0]);
        } else if let Some(code) = CTRL.iter().position(|c| *c == key) {
            codes.push(code as u8);
        } else if key == "DEL" {
            codes.push(127);
        } else {
            return Err(format!("Unknown character: '{key}'"));
        }
    }
    Ok(codes)
}

/// The Docker CLI's `validateDetachKeys`: an empty value is the default.
pub fn validate_detach_keys(keys: &str) -> Result<(), Failure> {
    if keys.is_empty() {
        return Ok(());
    }
    detach_key_bytes(keys).map(|_| ()).map_err(|e| Failure::general(format!("invalid detach keys ({keys}): {e}")))
}

/// What one read through an [`EscapeProxy`] gave.
#[derive(Debug, PartialEq, Eq)]
pub enum Proxied {
    Data(usize),
    /// The detach sequence was read; the count is the data before it.
    Escape(usize),
}

/// moby's `term.escapeProxy`: input with the detach sequence taken out. Bytes
/// that may start the sequence are held back until the next byte decides.
#[derive(Debug)]
pub struct EscapeProxy<R> {
    keys: Vec<u8>,
    pos: usize,
    inner: R,
    held: Vec<u8>,
}

impl<R: FnMut(&mut [u8]) -> io::Result<usize>> EscapeProxy<R> {
    pub fn new(inner: R, keys: Vec<u8>) -> Self {
        EscapeProxy { keys, pos: 0, inner, held: Vec::new() }
    }

    pub fn read(&mut self, buf: &mut [u8]) -> io::Result<Proxied> {
        if !self.keys.is_empty() && self.pos == self.keys.len() {
            return Ok(Proxied::Escape(0));
        }
        let mut n = 0;
        if !self.held.is_empty() {
            n = self.held.len().min(buf.len());
            buf[..n].copy_from_slice(&self.held[..n]);
            self.held.drain(..n);
        }
        let read = (self.inner)(&mut buf[n..]);
        let nr = match read {
            Ok(nr) => nr,
            Err(e) if n == 0 => return Err(e),
            Err(_) => 0,
        };
        n += nr;
        if self.keys.is_empty() {
            return Ok(Proxied::Data(n));
        }
        let mut i = 0;
        while i < n {
            if buf[i] == self.keys[self.pos] {
                self.pos += 1;
                if self.pos == self.keys.len() {
                    return Ok(Proxied::Escape((i + 1).saturating_sub(self.pos)));
                }
                i += 1;
                continue;
            }
            if i < self.pos {
                let mut preserve = self.keys[..self.pos].to_vec();
                preserve.extend_from_slice(&buf[..n]);
                let fits = preserve.len().min(buf.len());
                buf[..fits].copy_from_slice(&preserve[..fits]);
                n = fits;
                i += self.pos;
                self.held.extend_from_slice(&preserve[fits..]);
            }
            self.pos = 0;
            i += 1;
        }
        Ok(Proxied::Data(n.saturating_sub(self.pos)))
    }
}

static SAVED_TERMINAL: Mutex<Option<(libc::c_int, libc::termios)>> = Mutex::new(None);
static PANIC_HOOK: Once = Once::new();

/// Puts the terminal on `fd` in raw mode as moby's `term.MakeRaw` does, and
/// keeps its previous state so every exit restores it: [`restore_terminal`],
/// the signal router, and a panic. Nothing happens when `fd` is not a
/// terminal or `NORAW` is set, as in the Docker CLI.
pub fn enter_raw_mode(fd: Fd, env: &Environment) -> io::Result<()> {
    if env.get_os("NORAW").is_some() || !fd.is_terminal() {
        return Ok(());
    }
    // SAFETY: termios is a plain C struct; all zeroes is a valid value.
    let mut state: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: tcgetattr writes one termios into the struct it is given.
    if unsafe { libc::tcgetattr(fd.0, &mut state) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut raw = state;
    raw.c_iflag &= !(libc::IGNBRK | libc::BRKINT | libc::PARMRK | libc::ISTRIP | libc::INLCR | libc::IGNCR | libc::ICRNL | libc::IXON);
    raw.c_oflag &= !libc::OPOST;
    raw.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ICANON | libc::ISIG | libc::IEXTEN);
    raw.c_cflag &= !(libc::CSIZE | libc::PARENB);
    raw.c_cflag |= libc::CS8;
    raw.c_cc[libc::VMIN] = 1;
    raw.c_cc[libc::VTIME] = 0;
    PANIC_HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            previous(info);
        }));
    });
    let mut saved = SAVED_TERMINAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // SAFETY: tcsetattr reads the termios it is given.
    if unsafe { libc::tcsetattr(fd.0, libc::TCSANOW, &raw) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if saved.is_none() {
        *saved = Some((fd.0, state));
    }
    Ok(())
}

/// Puts back the terminal state [`enter_raw_mode`] saved; later calls do
/// nothing.
pub fn restore_terminal() {
    let mut saved = SAVED_TERMINAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((fd, state)) = saved.take() {
        // SAFETY: tcsetattr reads the termios saved for this descriptor.
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &state) };
    }
}

/// Restores the terminal when dropped.
#[derive(Debug)]
pub struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

/// What a SIGINT or SIGTERM does to a command. Docker's CLI cancels the
/// command's context on the first one; how the command then ends depends on
/// where the cancellation surfaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnTerminate {
    /// The command fails silently with 128 plus the signal (an interrupted
    /// request, `logs -f`, `wait`, `events`).
    ExitWithSignal,
    /// The command returns the cancellation, which exits 0 (`exec`,
    /// `start -a`, `stats`).
    ExitZero,
    /// The command goes on and [`Signals::terminated`] reports it: `run`
    /// streams on, and `attach` streams on until the container exits.
    Note,
}

/// Signals a forwarding client catches and sends to the container, as Go's
/// `signal.Notify` with no signals catches them: every one but SIGKILL and
/// SIGSTOP. Faults (SIGBUS, SIGFPE, SIGILL, SIGSEGV) stay with the process.
const FORWARDED: &[(libc::c_int, &str)] = &[
    (libc::SIGHUP, "HUP"),
    (libc::SIGINT, "INT"),
    (libc::SIGQUIT, "QUIT"),
    (libc::SIGTRAP, "TRAP"),
    (libc::SIGABRT, "ABRT"),
    #[cfg(target_os = "macos")]
    (libc::SIGEMT, "EMT"),
    (libc::SIGUSR1, "USR1"),
    (libc::SIGUSR2, "USR2"),
    (libc::SIGALRM, "ALRM"),
    (libc::SIGTERM, "TERM"),
    #[cfg(target_os = "linux")]
    (libc::SIGSTKFLT, "STKFLT"),
    (libc::SIGCONT, "CONT"),
    (libc::SIGTSTP, "TSTP"),
    (libc::SIGTTIN, "TTIN"),
    (libc::SIGTTOU, "TTOU"),
    (libc::SIGXCPU, "XCPU"),
    (libc::SIGXFSZ, "XFSZ"),
    (libc::SIGVTALRM, "VTALRM"),
    (libc::SIGPROF, "PROF"),
    (libc::SIGWINCH, "WINCH"),
    (libc::SIGIO, "IO"),
    #[cfg(target_os = "macos")]
    (libc::SIGINFO, "INFO"),
    #[cfg(target_os = "linux")]
    (libc::SIGPWR, "PWR"),
    (libc::SIGSYS, "SYS"),
    (libc::SIGCHLD, "CHLD"),
    (libc::SIGPIPE, "PIPE"),
    (libc::SIGURG, "URG"),
];

/// Signals whose default action ends the process. Without forwarding they
/// still end it, by the same signal, after the terminal is restored.
const ENDING: &[libc::c_int] = &[libc::SIGHUP, libc::SIGQUIT, libc::SIGUSR1, libc::SIGUSR2, libc::SIGALRM, libc::SIGVTALRM, libc::SIGXCPU, libc::SIGXFSZ];

static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);

/// The byte that ends the router; no signal is numbered 0.
const STOP_ROUTER: u8 = 0;

extern "C" fn note_signal(sig: libc::c_int) {
    let fd = SIGNAL_PIPE.load(Ordering::Relaxed);
    if fd < 0 {
        return;
    }
    let byte = sig as u8;
    let errno = errno_location();
    // SAFETY: errno_location points at this thread's errno, valid for the thread's life.
    let saved = unsafe { errno.read() };
    // SAFETY: write(2) is async-signal-safe; the descriptor stays open while the handler is installed.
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

/// A container a forwarding client sends its signals to.
struct Forward {
    api: Api,
    container: String,
}

/// A TTY the client keeps at its terminal's size.
struct Resize {
    api: Api,
    id: String,
    exec: bool,
}

struct Shared {
    on_terminate: Mutex<OnTerminate>,
    terminations: AtomicUsize,
    first: AtomicI32,
    forward: Mutex<Option<Forward>>,
    resize: Mutex<Option<Resize>>,
}

/// The process's signal handling while a command runs: termination as
/// [`OnTerminate`] says, Docker's forced exit on the third SIGINT or
/// SIGTERM, forwarding to a container, and resizes. Handlers only write the
/// signal to a socket; a router thread acts on it. Dropping puts back the
/// previous handlers.
pub struct Signals {
    shared: Arc<Shared>,
    previous: Vec<(libc::c_int, libc::sigaction)>,
    writer: Option<UnixStream>,
    router: Option<std::thread::JoinHandle<()>>,
    /// The bounded retries of a first resize that failed.
    resize_retry: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for Signals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Signals").field("on_terminate", &*lock(&self.shared.on_terminate)).field("signals", &self.previous.iter().map(|(s, _)| s).collect::<Vec<_>>()).finish()
    }
}

impl Signals {
    /// Catches SIGINT, SIGTERM and the signals whose default ends the
    /// process; [`Signals::forward_to`] catches the rest it forwards.
    pub fn install(on_terminate: OnTerminate) -> Result<Signals, Failure> {
        let (reader, writer) = UnixStream::pair().map_err(|e| Failure::general(super::errno_text(&e)))?;
        let shared = Arc::new(Shared {
            on_terminate: Mutex::new(on_terminate),
            terminations: AtomicUsize::new(0),
            first: AtomicI32::new(0),
            forward: Mutex::new(None),
            resize: Mutex::new(None),
        });
        SIGNAL_PIPE.store(writer.as_raw_fd(), Ordering::Relaxed);
        let mut signals = Signals { shared: Arc::clone(&shared), previous: Vec::new(), writer: Some(writer), router: None, resize_retry: None };
        for &sig in [libc::SIGINT, libc::SIGTERM].iter().chain(ENDING) {
            signals.catch(sig)?;
        }
        signals.router = Some(std::thread::spawn(move || route(reader, &shared)));
        Ok(signals)
    }

    fn catch(&mut self, sig: libc::c_int) -> Result<(), Failure> {
        if self.previous.iter().any(|(s, _)| *s == sig) {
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
            return Err(Failure::general(super::errno_text(&io::Error::last_os_error())));
        }
        self.previous.push((sig, old));
        Ok(())
    }

    /// Forwards every caught signal but SIGCHLD, SIGPIPE and SIGURG to the
    /// container, by name, as `ForwardAllSignals` does; SIGTSTP and the
    /// other job-control signals no longer stop the client.
    pub fn forward_to(&mut self, api: &Api, container: &str) -> Result<(), Failure> {
        for &(sig, _) in FORWARDED {
            self.catch(sig)?;
        }
        *lock(&self.shared.forward) = Some(Forward { api: api.clone(), container: container.to_owned() });
        Ok(())
    }

    /// Resizes the TTY of a container (`exec` false) or exec to the
    /// terminal's size now, retrying as `initTtySize` does, and on every
    /// SIGWINCH.
    pub fn monitor_size(&mut self, api: &Api, id: &str, exec: bool) -> Result<(), Failure> {
        self.catch(libc::SIGWINCH)?;
        let mut first = api.clone();
        if resize(&mut first, id, exec).is_err() {
            let id = id.to_owned();
            self.resize_retry = Some(std::thread::spawn(move || {
                for retry in 0..10u64 {
                    std::thread::sleep(std::time::Duration::from_millis((retry + 1) * 10));
                    if resize(&mut first, &id, exec).is_ok() {
                        return;
                    }
                }
                write_stderr(b"failed to resize tty, using default size\n");
            }));
        }
        *lock(&self.shared.resize) = Some(Resize { api: api.clone(), id: id.to_owned(), exec });
        Ok(())
    }

    /// What a SIGINT or SIGTERM does from now on: a command that has
    /// started streaming ends differently from one still waiting on a
    /// request.
    pub fn set_on_terminate(&self, policy: OnTerminate) {
        *lock(&self.shared.on_terminate) = policy;
    }

    /// The first SIGINT or SIGTERM, once one came.
    pub fn terminated(&self) -> Option<libc::c_int> {
        Some(self.shared.first.load(Ordering::SeqCst)).filter(|s| *s != 0)
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        for (sig, old) in &self.previous {
            // SAFETY: restores the action sigaction returned for this signal.
            unsafe { libc::sigaction(*sig, old, std::ptr::null_mut()) };
        }
        SIGNAL_PIPE.store(-1, Ordering::Relaxed);
        if let Some(writer) = self.writer.take() {
            let _ = (&writer).write_all(&[STOP_ROUTER]);
            // The descriptor stays open for the rest of the process: a
            // handler that loaded it before the store above may still write
            // to it, and must not reach a file that reused its number.
            std::mem::forget(writer);
        }
        if let Some(retry) = self.resize_retry.take() {
            let _ = retry.join();
        }
        if let Some(router) = self.router.take() {
            let _ = router.join();
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn exit_now(code: i32) -> ! {
    restore_terminal();
    std::process::exit(code)
}

fn route(mut reader: UnixStream, shared: &Shared) {
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(1) => {}
            Ok(_) => return,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
        if byte[0] == STOP_ROUTER {
            return;
        }
        let sig = libc::c_int::from(byte[0]);
        let forwarding = {
            let mut forward = lock(&shared.forward);
            match forward.as_mut() {
                Some(f) => {
                    if let Some((_, name)) = FORWARDED.iter().find(|(s, _)| *s == sig).filter(|(s, _)| !matches!(*s, libc::SIGCHLD | libc::SIGPIPE | libc::SIGURG)) {
                        let mut query = Query::new();
                        query.push("signal", *name);
                        let _ = f.api.request("POST", &format!("/containers/{}/kill", f.container), &query, RequestBody::Empty);
                    }
                    true
                }
                None => false,
            }
        };
        if sig == libc::SIGWINCH {
            if let Some(r) = lock(&shared.resize).as_mut() {
                let _ = resize(&mut r.api, &r.id, r.exec);
            }
            continue;
        }
        if sig == libc::SIGINT || sig == libc::SIGTERM {
            let n = shared.terminations.fetch_add(1, Ordering::SeqCst) + 1;
            if n >= 3 {
                write_stderr(b"\ngot 3 SIGTERM/SIGINTs, forcefully exiting\n");
                exit_now(1);
            }
            if n == 1 {
                shared.first.store(sig, Ordering::SeqCst);
                let policy = *lock(&shared.on_terminate);
                match policy {
                    OnTerminate::ExitWithSignal => exit_now(128 + sig),
                    OnTerminate::ExitZero => exit_now(0),
                    OnTerminate::Note => {}
                }
            }
            continue;
        }
        if !forwarding && ENDING.contains(&sig) {
            restore_terminal();
            // SAFETY: SIG_DFL installs no handler; kill sends this process its own signal.
            unsafe {
                libc::signal(sig, libc::SIG_DFL);
                libc::kill(libc::getpid(), sig);
            }
        }
    }
}

/// `POST /containers/ID/resize` or `/exec/ID/resize` with the terminal's
/// size; a size of zero is not sent.
pub fn resize(api: &mut Api, id: &str, exec: bool) -> Result<(), ()> {
    let (rows, cols) = STDOUT.size();
    resize_to(api, id, exec, rows, cols)
}

pub fn resize_to(api: &mut Api, id: &str, exec: bool, rows: u16, cols: u16) -> Result<(), ()> {
    if rows == 0 && cols == 0 {
        return Ok(());
    }
    let mut query = Query::new();
    query.push("h", rows.to_string());
    query.push("w", cols.to_string());
    let path = if exec { format!("/exec/{id}/resize") } else { format!("/containers/{id}/resize") };
    api.request("POST", &path, &query, RequestBody::Empty).map(|_| ()).map_err(|_| ())
}

/// An upgraded attach or exec connection: what the engine sends, and the
/// sending half for stdin.
#[derive(Debug)]
pub struct Hijacked {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl Hijacked {
    /// The connection of a `101 Switching Protocols` answer; any other status
    /// fails as moby's `setupHijackConn` does.
    pub fn from_response(response: Response) -> Result<Hijacked, Failure> {
        if response.status != 101 {
            return Err(Failure::general(format!("unable to upgrade to tcp, received {}", response.status)));
        }
        let reader = response.body.into_connection();
        let writer = reader.get_ref().try_clone().map_err(|e| Failure::general(super::errno_text(&e)))?;
        Ok(Hijacked { reader, writer })
    }

    pub fn socket(&self) -> &UnixStream {
        &self.writer
    }
}

/// Which streams a hijacked connection carries, as `hijackedIOStreamer`
/// has them.
#[derive(Clone, Debug)]
pub struct Attached {
    pub stdin: bool,
    pub stdout: bool,
    /// Where the container's stderr goes: stderr, or stdout for a TTY.
    pub stderr: Option<Fd>,
    pub tty: bool,
    /// The detach keys given or configured; empty is the default.
    pub detach_keys: String,
}

/// How a stream ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Ended {
    /// The output ended, or stdin did with no output attached.
    Finished,
    /// The detach sequence was typed.
    Detached,
}

enum Event {
    Output(Result<u64, CopyError>),
    InputDone,
    Detached,
}

/// `hijackedIOStreamer.stream`: stdin to the connection (through the detach
/// keys for a TTY), then the sending half closed; the output to stdout and
/// stderr, demultiplexed unless a TTY's; raw mode while a TTY's stdin is
/// attached. It returns when the output ends, or when stdin ends and no
/// output is attached, or on the detach keys. Both copies run on threads
/// this call joins before it returns: the connection is shut down and the
/// stdin copy told to stop.
pub fn stream(conn: Hijacked, attached: &Attached, env: &Environment) -> Result<Ended, Failure> {
    let raw = attached.stdin && attached.tty;
    let mut keys = Vec::new();
    if raw {
        validate_detach_keys(&attached.detach_keys).map_err(|e| Failure::general(format!("unable to setup input stream: {}", e.message)))?;
        enter_raw_mode(STDIN, env).map_err(|e| Failure::general(format!("unable to setup input stream: unable to set IO streams as raw terminal: {}", super::errno_text(&e))))?;
        keys = if attached.detach_keys.is_empty() { DEFAULT_DETACH_KEYS.to_vec() } else { detach_key_bytes(&attached.detach_keys).unwrap_or_default() };
    }
    let _restore = TerminalGuard;
    let (stop, stopped) = UnixStream::pair().map_err(|e| Failure::general(super::errno_text(&e)))?;
    let (tx, rx) = mpsc::sync_channel(3);
    let Hijacked { mut reader, writer } = conn;
    let has_output = attached.stdout || attached.stderr.is_some();
    std::thread::scope(|scope| {
        if has_output {
            let tx = tx.clone();
            scope.spawn(move || {
                let result = if attached.tty && attached.stdout {
                    let r = copy_raw(&mut reader, &mut STDOUT.clone());
                    restore_terminal();
                    r
                } else {
                    let mut out: Box<dyn Write> = if attached.stdout { Box::new(STDOUT) } else { Box::new(io::sink()) };
                    let mut err: Box<dyn Write> = match attached.stderr {
                        Some(fd) => Box::new(fd),
                        None => Box::new(io::sink()),
                    };
                    demux(&mut reader, &mut out, &mut err)
                };
                let _ = tx.send(Event::Output(result));
            });
        }
        let input = &writer;
        let stopped = &stopped;
        scope.spawn(move || {
            if attached.stdin {
                let detached = send_stdin(input, raw.then_some(keys), stopped);
                restore_terminal();
                if detached {
                    let _ = tx.send(Event::Detached);
                    return;
                }
            }
            let _ = input.shutdown(Shutdown::Write);
            let _ = tx.send(Event::InputDone);
        });
        let ended = loop {
            match rx.recv() {
                Ok(Event::Output(result)) => break result.map(|_| Ended::Finished).map_err(Failure::from),
                Ok(Event::InputDone) if has_output => continue,
                Ok(Event::InputDone) | Err(_) => break Ok(Ended::Finished),
                Ok(Event::Detached) => break Ok(Ended::Detached),
            }
        };
        let _ = writer.shutdown(Shutdown::Both);
        drop(stop);
        ended
    })
}

/// Copies stdin to the connection until it ends or `stop` closes; `true`
/// when the detach keys ended it.
fn send_stdin(mut conn: &UnixStream, keys: Option<Vec<u8>>, stop: &UnixStream) -> bool {
    let mut buf = vec![0u8; 32 * 1024];
    let read = |b: &mut [u8]| -> io::Result<usize> {
        loop {
            let mut fds = [libc::pollfd { fd: STDIN.0, events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: stop.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
            // SAFETY: poll on two pollfd entries owned by this frame.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
            if ready < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if fds[1].revents != 0 {
                return Ok(0);
            }
            return STDIN.read(b);
        }
    };
    match keys {
        None => loop {
            match read(&mut buf) {
                Ok(0) | Err(_) => return false,
                Ok(n) => {
                    if conn.write_all(&buf[..n]).is_err() {
                        return false;
                    }
                }
            }
        },
        Some(keys) => {
            let mut proxy = EscapeProxy::new(read, keys);
            loop {
                match proxy.read(&mut buf) {
                    Ok(Proxied::Data(0)) | Err(_) => return false,
                    Ok(Proxied::Data(n)) => {
                        if conn.write_all(&buf[..n]).is_err() {
                            return false;
                        }
                    }
                    Ok(Proxied::Escape(n)) => {
                        let _ = conn.write_all(&buf[..n]);
                        return true;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(stream: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![stream, 0, 0, 0];
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    /// Hands out its bytes `step` at a time, as a socket might.
    struct Trickle {
        data: Vec<u8>,
        at: usize,
        step: usize,
    }

    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.step.min(buf.len()).min(self.data.len() - self.at);
            buf[..n].copy_from_slice(&self.data[self.at..self.at + n]);
            self.at += n;
            Ok(n)
        }
    }

    #[test]
    fn frames_split_across_reads_reach_their_streams_whole() {
        let mut wire = frame(1, b"out one\n");
        wire.extend(frame(2, b"err\n"));
        wire.extend(frame(0, b"stdin echo"));
        wire.extend(frame(1, &[b'x'; 70_000]));
        for step in [1, 3, 7, 8, 9, 4096, 1 << 20] {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let n = demux(&mut Trickle { data: wire.clone(), at: 0, step }, &mut out, &mut err).unwrap();
            assert_eq!(n, 8 + 4 + 10 + 70_000);
            let mut want = b"out one\nstdin echo".to_vec();
            want.extend([b'x'; 70_000]);
            assert_eq!(out, want, "step {step}");
            assert_eq!(err, b"err\n");
        }
    }

    #[test]
    fn a_frame_larger_than_the_whole_frame_limit_streams_in_pieces() {
        let big = vec![7u8; WHOLE_FRAME * 2 + 5];
        let mut wire = frame(2, &big);
        wire.extend(frame(1, b"after"));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        demux(&mut Trickle { data: wire, at: 0, step: 65_536 }, &mut out, &mut err).unwrap();
        assert_eq!(err, big);
        assert_eq!(out, b"after");
    }

    #[test]
    fn truncation_drops_the_partial_frame_and_bad_frames_fail() {
        let mut wire = frame(1, b"whole");
        wire.extend(&frame(1, b"partial")[..10]);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(demux(&mut &wire[..], &mut out, &mut err).unwrap(), 5);
        assert_eq!(out, b"whole");
        let e = demux(&mut &frame(3, b"boom")[..], &mut out, &mut err).unwrap_err();
        assert!(matches!(e, CopyError::Stream(ref m) if m == "error from daemon in stream: boom"), "{e:?}");
        let e = demux(&mut &frame(9, b"x")[..], &mut out, &mut err).unwrap_err();
        assert!(matches!(e, CopyError::Stream(ref m) if m == "unrecognized stream: 9"), "{e:?}");
    }

    fn proxied(input: &[&[u8]], keys: &[u8]) -> (Vec<u8>, bool) {
        let mut pieces: Vec<Vec<u8>> = input.iter().map(|p| p.to_vec()).collect();
        pieces.reverse();
        let mut proxy = EscapeProxy::new(
            move |b: &mut [u8]| {
                Ok(match pieces.pop() {
                    Some(p) => {
                        b[..p.len()].copy_from_slice(&p);
                        p.len()
                    }
                    None => 0,
                })
            },
            keys.to_vec(),
        );
        let mut out = Vec::new();
        let mut buf = [0u8; 64];
        loop {
            match proxy.read(&mut buf).unwrap() {
                Proxied::Data(0) => return (out, false),
                Proxied::Data(n) => out.extend_from_slice(&buf[..n]),
                Proxied::Escape(n) => {
                    out.extend_from_slice(&buf[..n]);
                    return (out, true);
                }
            }
        }
    }

    #[test]
    fn detach_keys_are_taken_out_even_across_reads() {
        assert_eq!(proxied(&[b"ab\x10\x11cd"], &DEFAULT_DETACH_KEYS), (b"ab".to_vec(), true));
        assert_eq!(proxied(&[b"ab\x10", b"\x11"], &DEFAULT_DETACH_KEYS), (b"ab".to_vec(), true));
        assert_eq!(proxied(&[b"a\x10", b"b"], &DEFAULT_DETACH_KEYS), (b"a\x10b".to_vec(), false));
        assert_eq!(proxied(&[b"\x10\x10\x11"], &DEFAULT_DETACH_KEYS), (b"\x10\x10\x11".to_vec(), false), "moby does not restart a match on the byte that broke one");
        assert_eq!(proxied(&[b"x\x10"], &DEFAULT_DETACH_KEYS), (b"x".to_vec(), false), "a held key at EOF is dropped, as moby drops it");
        assert_eq!(proxied(&[b"q"], b"q"), (Vec::new(), true));
    }

    #[test]
    fn detach_keys_parse_as_moby_term_does() {
        assert_eq!(detach_key_bytes("ctrl-p,ctrl-q"), Ok(vec![16, 17]));
        assert_eq!(detach_key_bytes("a,ctrl-@,DEL,ctrl-_"), Ok(vec![b'a', 0, 127, 31]));
        assert_eq!(detach_key_bytes("ctrl-pp"), Err("Unknown character: 'ctrl-pp'".to_owned()));
        assert_eq!(validate_detach_keys("ctrl-x,bogus").unwrap_err().message, "invalid detach keys (ctrl-x,bogus): Unknown character: 'bogus'");
    }
}
