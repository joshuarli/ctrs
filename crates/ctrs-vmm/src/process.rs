//! Linux: no VM. The guest agent (`ctrs-init`) runs as a root process on the
//! host's kernel, and the vsock ports become unix sockets in a private
//! directory: the agent listens on `g<port>.sock`, the daemon on
//! `h<port>.sock`. Everything above this module is unchanged.

use std::ffi::OsString;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::mpsc::{self, Receiver};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The same fields as on macOS, so callers build one `Config`. On Linux,
/// `initrd` names the agent binary (`ctrs-init`); kernel, disk, shares,
/// memory and network fields do not apply: the host provides them.
#[derive(Debug)]
pub struct Config {
    pub cpus: usize,
    pub memory_mib: u64,
    pub kernel: PathBuf,
    pub initrd: PathBuf,
    pub cmdline: String,
    pub console: Option<OwnedFd>,
    pub agent_port: u32,
    pub disk: Option<PathBuf>,
    pub share: Option<(PathBuf, String)>,
    pub rosetta_tag: Option<String>,
    pub nat_mac: Option<String>,
    /// Variables for the agent's environment.
    pub env: Vec<(&'static str, OsString)>,
}

#[derive(Debug)]
pub enum Event {
    /// The agent connected. The fd is a stream socket owned by the caller.
    GuestConnected(OwnedFd),
    /// The agent exited, with the reason if it failed.
    Stopped(Option<String>),
}

#[derive(Debug)]
pub struct Vm {
    dir: PathBuf,
    child: Arc<Mutex<Child>>,
    events: Receiver<Event>,
    /// What the threads of `start` and `listen` accept on, which end with
    /// the `Vm`.
    listeners: Mutex<Vec<UnixListener>>,
}

/// A connection to one of the agent's ports.
#[derive(Debug)]
pub struct VsockStream {
    pub fd: OwnedFd,
}

/// What `Vm::listen` calls for each connection the agent makes.
pub type Handler = Box<dyn Fn(VsockStream) + Send + Sync>;

/// Rosetta is a macOS feature.
pub fn rosetta_installed() -> bool {
    false
}

pub fn rosetta_enabled() -> bool {
    false
}

impl Vm {
    /// Containers need root on a Linux host (namespaces, cgroups, netlink).
    pub fn is_supported() -> bool {
        // SAFETY: geteuid cannot fail.
        unsafe { libc::geteuid() == 0 }
    }

    pub fn start(cfg: Config) -> io::Result<Vm> {
        // The agent's sockets take root commands, so their folder must be
        // root's alone: /run, not an inherited XDG_RUNTIME_DIR (`sudo -E`
        // keeps the user's, where they could have put the folder first).
        //
        // Each agent has a folder of its own: the next one can be there
        // before the last use of the one before it ends, which deletes it.
        static STARTED: AtomicU64 = AtomicU64::new(0);
        let dir = PathBuf::from("/run").join(format!("ctrs-agent-{}-{}", std::process::id(), STARTED.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        // Made private in one step; an existing entry (a planted folder or
        // link) fails it rather than being used.
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700).create(&dir)?;
        let (sender, events) = mpsc::channel();
        // The agent's first dial: the host's control connection.
        let control = UnixListener::bind(dir.join(format!("h{}.sock", cfg.agent_port)))?;
        let listeners = Mutex::new(vec![control.try_clone()?]);
        let tx = sender.clone();
        let connected = Arc::new(OnceLock::new());
        let kept = connected.clone();
        std::thread::Builder::new().name("ctrs-agent-accept".into()).spawn(move || {
            if let Ok((s, _)) = control.accept() {
                let _ = s.try_clone().map(|s| kept.set(s));
                let _ = tx.send(Event::GuestConnected(OwnedFd::from(s)));
            }
        })?;
        let mut cmd = Command::new(&cfg.initrd);
        cmd.env("CTRS_AGENT_DIR", &dir).env_remove("CTRS_SOCKET").envs(cfg.env);
        match cfg.console {
            Some(fd) => {
                cmd.stdout(std::process::Stdio::from(fd));
            }
            None => {
                cmd.stdout(std::process::Stdio::null());
            }
        }
        let child = Arc::new(Mutex::new(cmd.spawn().map_err(|e| io::Error::new(e.kind(), format!("starting {}: {e}", cfg.initrd.display())))?));
        let (waiter, tx) = (child.clone(), sender);
        std::thread::Builder::new().name("ctrs-agent-wait".into()).spawn(move || loop {
            std::thread::sleep(Duration::from_millis(100));
            let status = waiter.lock().unwrap_or_else(|e| e.into_inner()).try_wait();
            if !matches!(status, Ok(None)) {
                // Ends the connection for the daemon too. A program of the
                // agent's can still have it open: one started in a paused
                // container is stopped before it closes what it inherited.
                if let Some(s) = connected.get() {
                    let _ = s.shutdown(std::net::Shutdown::Both);
                }
            }
            match status {
                Ok(Some(s)) => {
                    let _ = tx.send(Event::Stopped((!s.success()).then(|| format!("the agent exited: {s}"))));
                    return;
                }
                Ok(None) => {}
                Err(e) => {
                    let _ = tx.send(Event::Stopped(Some(e.to_string())));
                    return;
                }
            }
        })?;
        Ok(Vm { dir, child, events, listeners })
    }

    pub fn next_event(&self, timeout: Duration) -> Option<Event> {
        self.events.recv_timeout(timeout).ok()
    }

    pub fn force_stop(&self) {
        let _ = self.child.lock().unwrap_or_else(|e| e.into_inner()).kill();
    }

    pub fn is_running(&self) -> bool {
        matches!(self.child.lock().unwrap_or_else(|e| e.into_inner()).try_wait(), Ok(None))
    }

    /// No balloon: the agent shares the host's memory as it is.
    pub fn set_memory_target(&self, _bytes: u64) -> Option<u64> {
        None
    }

    /// Accepts the agent's connections to `port`.
    pub fn listen(&self, port: u32, handler: Handler) -> io::Result<()> {
        let path = self.dir.join(format!("h{port}.sock"));
        let _ = std::fs::remove_file(&path);
        let l = UnixListener::bind(&path)?;
        self.listeners.lock().unwrap_or_else(|e| e.into_inner()).push(l.try_clone()?);
        std::thread::Builder::new().name(format!("ctrs-agent-{port}")).spawn(move || loop {
            match l.accept() {
                Ok((s, _)) => handler(VsockStream { fd: OwnedFd::from(s) }),
                // `Drop` shut it down.
                Err(e) if e.kind() == io::ErrorKind::InvalidInput => return,
                // Out of descriptors, for now.
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        })?;
        Ok(())
    }

    /// Opens a stream to a port the agent listens on.
    pub fn connect(&self, port: u32) -> io::Result<VsockStream> {
        self.connector().connect(port)
    }

    /// What opens streams to the agent's ports from any thread, while the
    /// `Vm` itself is kept elsewhere.
    pub fn connector(&self) -> Connector {
        Connector { dir: self.dir.clone() }
    }
}

/// Opens streams to the agent's ports (`Vm::connector`).
#[derive(Debug)]
pub struct Connector {
    dir: PathBuf,
}

impl Connector {
    /// Opens a stream to a port the agent listens on. Its listeners appear
    /// just after it connects, so a moment of waiting is allowed for.
    pub fn connect(&self, port: u32) -> io::Result<VsockStream> {
        let path = self.dir.join(format!("g{port}.sock"));
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match UnixStream::connect(&path) {
                Ok(s) => return Ok(VsockStream { fd: OwnedFd::from(s) }),
                Err(e) if Instant::now() < deadline && matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => return Err(e),
            }
        }
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        self.force_stop();
        let _ = self.child.lock().unwrap_or_else(|e| e.into_inner()).wait();
        for l in self.listeners.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            // SAFETY: a socket we own.
            unsafe { libc::shutdown(std::os::fd::AsRawFd::as_raw_fd(l), libc::SHUT_RDWR) };
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An engine that goes to sleep when idle starts an agent each time it is
    /// used: four threads and their sockets stayed of each, and the end of
    /// one could delete the folder of the next.
    #[test]
    fn an_agent_leaves_nothing_and_the_next_one_alone() {
        if !Vm::is_supported() {
            assert!(std::env::var_os("CI").is_none(), "needs root for /run");
            eprintln!("skipped: needs root for /run");
            return;
        }
        let program = std::env::temp_dir().join(format!("ctrs-vmm-agent-{}", std::process::id()));
        std::fs::write(&program, "#!/bin/sh\nexec sleep 60\n").unwrap();
        std::fs::set_permissions(&program, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let start = || {
            let vm = Vm::start(Config {
                cpus: 1,
                memory_mib: 1,
                kernel: PathBuf::new(),
                initrd: program.clone(),
                cmdline: String::new(),
                console: None,
                agent_port: 7,
                disk: None,
                share: None,
                rosetta_tag: None,
                nat_mac: None,
                env: Vec::new(),
            })
            .unwrap();
            for port in [81, 82] {
                vm.listen(port, Box::new(|_| {})).unwrap();
            }
            vm
        };
        let threads = || {
            let names = std::fs::read_dir("/proc/self/task").unwrap().flatten();
            names.filter(|t| std::fs::read_to_string(t.path().join("comm")).is_ok_and(|name| name.starts_with("ctrs-agent-"))).count()
        };
        let (first, second) = (start(), start());
        drop(first);
        assert!(UnixStream::connect(second.dir.join("h81.sock")).is_ok(), "the second agent's folder is gone");
        let dir = second.dir.clone();
        drop(second);
        std::fs::remove_file(&program).unwrap();
        assert!(!dir.exists());
        let deadline = Instant::now() + Duration::from_secs(10);
        while threads() > 0 {
            assert!(Instant::now() < deadline, "{} threads of theirs still run", threads());
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
