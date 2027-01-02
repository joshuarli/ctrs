//! Linux: no VM. The guest agent (`ctrs-init`) runs as a root process on the
//! host's kernel, and the vsock ports become unix sockets in a private
//! directory: the agent listens on `g<port>.sock`, the daemon on
//! `h<port>.sock`. Everything above this module is unchanged.

#[cfg(target_os = "linux")]
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::mpsc::{self, Receiver};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
#[cfg(not(feature = "xvmm-trial"))]
use std::time::Instant;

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
    #[cfg(target_os = "linux")]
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
    /// The lock on `dir`, for as long as this engine runs.
    _in_use: File,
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

const DIR_PREFIX: &str = "ctrs-agent-";

fn host_socket(dir: &Path, port: u32) -> PathBuf {
    if cfg!(feature = "xvmm-trial") { dir.join(format!("v_{port}")) } else { dir.join(format!("h{port}.sock")) }
}

#[cfg(not(feature = "xvmm-trial"))]
fn agent_command(cfg: &Config, dir: &Path) -> io::Result<Command> {
    let mut cmd = Command::new(&cfg.initrd);
    cmd.env("CTRS_AGENT_DIR", dir).env_remove("CTRS_SOCKET").envs(cfg.env.iter().map(|(k, v)| (*k, v)));
    Ok(cmd)
}

#[cfg(feature = "xvmm-trial")]
fn agent_command(_: &Config, dir: &Path) -> io::Result<Command> {
    let required = |key: &str| std::env::var_os(key).map(PathBuf::from).filter(|p| p.is_absolute())
        .ok_or_else(|| io::Error::other(format!("XVMM trial requires an absolute {key}")));
    let source = required("CTRS_XVMM_SOURCE")?;
    let mut cmd = Command::new(required("CTRS_XVMM_RUNTIME")?);
    cmd.current_dir(dir).env_clear().env("XSH_MODULE_PATH", &source)
        .env("HOME", dir).env("TMPDIR", dir).env("PATH", "/usr/bin:/bin")
        .stdin(std::process::Stdio::null())
        .arg(source.join("main.xsh")).args(["--", "--no-api"]);
    if cfg!(target_arch = "x86_64") {
        cmd.arg("--enable-pci");
    }
    cmd.arg("--config-file").arg(required("CTRS_XVMM_CONFIG")?);
    Ok(cmd)
}

#[cfg(feature = "xvmm-trial")]
fn xvmm_connect(dir: &Path, port: u32) -> io::Result<VsockStream> {
    use std::io::{Read, Write};
    let mut stream = UnixStream::connect(dir.join("v"))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    writeln!(stream, "CONNECT {port}")?;
    let mut line = Vec::new();
    for _ in 0..16 {
        let mut byte = [0];
        stream.read_exact(&mut byte)?;
        if byte[0] == b'\n' {
            if std::str::from_utf8(&line).ok().and_then(|s| s.strip_prefix("OK ")).and_then(|s| s.parse::<u32>().ok()).is_some() {
                stream.set_read_timeout(None)?;
                return Ok(VsockStream { fd: stream.into() });
            }
            break;
        }
        line.push(byte[0]);
    }
    Err(io::Error::new(io::ErrorKind::InvalidData, "invalid XVMM vsock acknowledgment"))
}

/// Makes a folder in `run` that is root's alone, with a lock on it by which
/// other engines know that it is in use.
fn private_dir(run: &Path) -> io::Result<(PathBuf, File)> {
    static STARTED: AtomicU64 = AtomicU64::new(0);
    loop {
        let dir = run.join(format!("{DIR_PREFIX}{}-{}", std::process::id(), STARTED.fetch_add(1, Ordering::Relaxed)));
        // Made private in one step. An existing entry is never used: a
        // planted folder or link, or one of an engine in another pid namespace.
        match std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700).create(&dir) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            made => made?,
        }
        // An engine that starts now can take it for left over until it is locked.
        let Ok(lock) = open_dir(&dir) else { continue };
        lock.lock()?;
        let (locked, there) = (lock.metadata()?, std::fs::symlink_metadata(&dir));
        if there.is_ok_and(|there| (there.dev(), there.ino()) == (locked.dev(), locked.ino())) {
            return Ok((dir, lock));
        }
    }
}

/// Removes the folders in `run` of engines that were killed: those that
/// nobody has locked. A process number alone doesn't tell, as it can be
/// another program's by now, or an engine's in another pid namespace. The
/// ones of engines from before the lock have no second number, and stay.
fn remove_left_over(run: &Path) {
    let numbered = |name: &str| name.strip_prefix(DIR_PREFIX).and_then(|n| n.split_once('-')).is_some_and(|(pid, n)| pid.parse::<u32>().is_ok() && n.parse::<u64>().is_ok());
    for entry in std::fs::read_dir(run).into_iter().flatten().flatten() {
        if entry.file_name().to_str().is_some_and(numbered)
            && let Ok(dir) = open_dir(&entry.path())
            && dir.try_lock().is_ok()
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// The folder itself, never one that a link in its place leads to.
fn open_dir(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(path)
}

impl Vm {
    /// Native Linux containers need root. The XVMM trial runs unprivileged.
    pub fn is_supported() -> bool {
        // SAFETY: geteuid cannot fail.
        let root = unsafe { libc::geteuid() == 0 };
        if cfg!(feature = "xvmm-trial") { !root } else { root }
    }

    pub fn start(cfg: Config) -> io::Result<Vm> {
        if cfg!(feature = "xvmm-trial") && !Self::is_supported() {
            return Err(io::Error::other("run the XVMM trial as an unprivileged user"));
        }
        // The agent's sockets take root commands, so their folder must be
        // root's alone: /run, not an inherited XDG_RUNTIME_DIR (`sudo -E`
        // keeps the user's, where they could have put the folder first).
        //
        // Each agent has a folder of its own: the next one can be there
        // before the last use of the one before it ends, which deletes it.
        let (dir, in_use) = if cfg!(feature = "xvmm-trial") {
            let home = std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME is required"))?;
            private_dir(&Path::new(&home).join(".s"))?
        } else {
            remove_left_over(Path::new("/run"));
            private_dir(Path::new("/run"))?
        };
        let result = Self::start_in(cfg, dir.clone(), in_use);
        if result.is_err() {
            let _ = std::fs::remove_dir_all(dir);
        }
        result
    }

    fn start_in(cfg: Config, dir: PathBuf, in_use: File) -> io::Result<Vm> {
        let mut cmd = agent_command(&cfg, &dir)?;
        let (sender, events) = mpsc::channel();
        // The agent's first dial: the host's control connection.
        let control = UnixListener::bind(host_socket(&dir, cfg.agent_port))?;
        let listeners = Mutex::new(vec![control.try_clone()?]);
        match cfg.console {
            Some(fd) => {
                cmd.stdout(std::process::Stdio::from(fd));
            }
            None => {
                cmd.stdout(std::process::Stdio::null());
            }
        }
        let connected = Arc::new(OnceLock::<UnixStream>::new());
        let (kept, tx) = (connected.clone(), sender.clone());
        let (started, child) = mpsc::channel();
        // The thread that starts the agent waits for it too. XVMM asks Linux
        // to kill it with its parent, which is that thread and not the daemon:
        // the one that asks for the VM can be a request's.
        std::thread::Builder::new().name("ctrs-agent-wait".into()).spawn(move || {
            let waiter = match cmd.spawn() {
                Ok(child) => Arc::new(Mutex::new(child)),
                Err(e) => {
                    let _ = started.send(Err(io::Error::new(e.kind(), format!("starting {}: {e}", Path::new(cmd.get_program()).display()))));
                    return;
                }
            };
            // The command holds the console open.
            drop(cmd);
            let _ = started.send(Ok(waiter.clone()));
            loop {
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
                        let _ = sender.send(Event::Stopped((!s.success()).then(|| format!("the agent exited: {s}"))));
                        return;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        let _ = sender.send(Event::Stopped(Some(e.to_string())));
                        return;
                    }
                }
            }
        })?;
        let child = child.recv().map_err(io::Error::other)??;
        let vm = Vm { dir, child, events, listeners, _in_use: in_use };
        std::thread::Builder::new().name("ctrs-agent-accept".into()).spawn(move || {
            if let Ok((s, _)) = control.accept() {
                let _ = s.try_clone().map(|s| kept.set(s));
                let _ = tx.send(Event::GuestConnected(OwnedFd::from(s)));
            }
        })?;
        Ok(vm)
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

    #[cfg(feature = "xvmm-trial")]
    pub fn exited_successfully(&self) -> bool {
        matches!(self.child.lock().unwrap_or_else(|e| e.into_inner()).try_wait(), Ok(Some(status)) if status.success())
    }

    /// No balloon: the agent shares the host's memory as it is.
    pub fn set_memory_target(&self, _bytes: u64) -> Option<u64> {
        None
    }

    /// Accepts the agent's connections to `port`.
    pub fn listen(&self, port: u32, handler: Handler) -> io::Result<()> {
        let path = host_socket(&self.dir, port);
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
    #[cfg(feature = "xvmm-trial")]
    pub fn connect(&self, port: u32) -> io::Result<VsockStream> {
        xvmm_connect(&self.dir, port)
    }

    /// Opens a stream to a port the agent listens on. Its listeners appear
    /// just after it connects, so a moment of waiting is allowed for.
    #[cfg(not(feature = "xvmm-trial"))]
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

#[cfg(all(test, not(feature = "xvmm-trial")))]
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

    /// A killed engine's sockets stayed in /run until the machine restarted.
    #[test]
    fn the_folders_of_killed_engines_are_removed_and_no_others() {
        let run = std::env::temp_dir().join(format!("ctrs-vmm-run-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&run);
        std::fs::create_dir(&run).unwrap();
        let (mine, lock) = private_dir(&run).unwrap();
        for name in ["ctrs-agent-1-0", "ctrs-agent-1", "ctrs-agent-1-x", "other-1-0"] {
            std::fs::create_dir(run.join(name)).unwrap();
            std::fs::write(run.join(name).join("g7.sock"), "").unwrap();
        }
        std::os::unix::fs::symlink("other-1-0", run.join("ctrs-agent-2-0")).unwrap();
        remove_left_over(&run);
        let left = || {
            let mut names: Vec<String> = std::fs::read_dir(&run).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).collect();
            names.sort();
            names
        };
        let kept = ["ctrs-agent-1", "ctrs-agent-1-x", "ctrs-agent-2-0", "other-1-0"];
        assert!(mine.is_dir(), "one in use is gone");
        assert_eq!(left().iter().filter(|n| **n != mine.file_name().unwrap().to_str().unwrap()).collect::<Vec<_>>(), kept);
        assert!(run.join("other-1-0/g7.sock").exists(), "a link was followed");
        // The engine ended without a word.
        drop(lock);
        // An agent that another test is just starting holds the lock too,
        // from its fork to its exec.
        let deadline = Instant::now() + Duration::from_secs(10);
        while left() != kept && Instant::now() < deadline {
            remove_left_over(&run);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(left(), kept);
        std::fs::remove_dir_all(&run).unwrap();
    }
}
