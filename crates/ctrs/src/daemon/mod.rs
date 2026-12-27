//! `ctrs daemon`: owns the VM and serves the Docker Engine API on a Unix
//! socket. The docker CLI (context `ctrs`), the ctrs CLI and the window are
//! all clients of it.

#[cfg(target_os = "linux")]
pub mod access;
mod api;
mod binds;
#[cfg(target_os = "macos")]
mod fsevents;
mod builder;
mod changes;
mod copyread;
mod buildgrpc;
pub mod dns;
pub mod proxy;
mod engine;
mod filters;
mod goregex;
mod health;
mod hostetc;
mod hostopts;
mod mirror;
mod http;
mod logfile;
mod names;
mod network;
mod ops;
mod output;
pub(crate) mod ports;
mod pulls;
pub mod time;
mod vmcpu;
mod vmlink;
mod volumes;

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::io::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

use ctrs_image::store::{ROOM, keep_room};

use crate::diag;

/// Writes a file only this user can read: the record files may carry
/// secrets (`containers.json` Spec.env routinely holds API tokens, and a
/// docker config may carry registry credentials). Create with 0600, not
/// the umask's 0644.
pub(super) fn write_private(path: &Path, bytes: &[u8]) -> io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
        f.write_all(bytes)?;
        Ok(f)
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes)?;
        std::fs::File::open(path)
    }
}

#[cfg(test)]
thread_local! {
    /// How many record files this thread wrote.
    pub(super) static RECORDS_WRITTEN: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Writes a record file whole: beside it, then renamed in, each on the disk
/// before the next step. A power cut leaves the old file or the new one, and
/// what was answered as done is in it: a container that is not in its file is
/// deleted with its data at the next start. `must` is for a change that has
/// been made already, such as a removal: on a full disk it may use the room
/// kept for it. The answer is whether the new file is sure to outlast a power
/// cut: it is in place and whole in any case.
fn write_records(path: &Path, json: &[u8], must: bool) -> io::Result<bool> {
    #[cfg(test)]
    RECORDS_WRITTEN.set(RECORDS_WRITTEN.get() + 1);
    let room = path.with_file_name("records.reserve");
    let tmp = path.with_extension("json.tmp");
    let write = || {
        let written = write_private(&tmp, json).and_then(|f| before_what_follows(&f)).and_then(|()| std::fs::rename(&tmp, path));
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written
    };
    let mut written = write();
    if must && written.as_ref().is_err_and(|e| matches!(e.kind(), io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded)) && std::fs::remove_file(&room).is_ok() {
        written = write();
    }
    written?;
    let lasting = path.parent().map_or(Ok(()), |dir| std::fs::File::open(dir)?.sync_all());
    if let Err(e) = &lasting {
        diag::warn!("a record file may be the one before after a power cut", file = path.display(), error = e);
    }
    // The file this one replaced has made room again.
    let _ = keep_room(&room, ROOM.max(2 * json.len() as u64));
    Ok(lasting.is_ok())
}

/// A record file, and who writes it. Each write waits for the disk, so those
/// that ask for one while another is under way share the next.
pub(super) struct Records {
    pub path: PathBuf,
    asked: AtomicU64,
    written: Mutex<Written>,
}

/// What the last writes put in a record file.
#[derive(Default)]
pub(super) struct Written {
    /// How many of the writes asked for it has.
    has: u64,
    /// The file, or nothing when a power cut may still undo its last write:
    /// the next one then writes it again, changed or not.
    json: Vec<u8>,
}

impl Records {
    pub fn new(path: PathBuf) -> Records {
        Records { path, asked: AtomicU64::new(0), written: Mutex::default() }
    }

    /// Writes what `json` reads, unless a write that began after this was
    /// called has done so. To be called once the change is made, without the
    /// lock that `json` takes. See [`write_records`] for `must`.
    pub fn write(&self, must: bool, json: impl FnOnce() -> io::Result<Vec<u8>>) -> io::Result<()> {
        let this = self.asked.fetch_add(1, Ordering::SeqCst) + 1;
        // Held from before the records are read, so the last writer has the
        // newest: one that read first and wrote last put back what had
        // changed meanwhile, and a container missing from the file is
        // deleted with its data at the next start.
        let mut writer = self.hold();
        if writer.0.has >= this { Ok(()) } else { writer.write(must, json) }
    }

    /// Keeps everyone else from writing the file. To be taken before the lock
    /// of what is in it.
    pub fn hold(&self) -> Writer<'_> {
        Writer(self.written.lock().unwrap_or_else(|e| e.into_inner()), self)
    }

    #[cfg(test)]
    pub fn asked(&self) -> u64 {
        self.asked.load(Ordering::SeqCst)
    }
}

/// The only one who may write a record file now.
pub(super) struct Writer<'a>(MutexGuard<'a, Written>, &'a Records);

impl Writer<'_> {
    pub fn write(&mut self, must: bool, json: impl FnOnce() -> io::Result<Vec<u8>>) -> io::Result<()> {
        // Every change made before its write was asked for is in `json`.
        let has = self.1.asked.load(Ordering::SeqCst);
        let mut json = json()?;
        if json != self.0.json && !write_records(&self.1.path, &json, must)? {
            json.clear();
        }
        *self.0 = Written { has, json };
        Ok(())
    }

    /// As if another write had begun after everyone asked until now.
    #[cfg(test)]
    pub fn has_all_asked(&mut self) {
        self.0.has = self.1.asked();
    }
}

/// Has the disk keep what was written to `file` before anything written after
/// this. On a Mac that needs no wait for its cache to empty, which the flush
/// of the folder then does once for both.
fn before_what_follows(file: &std::fs::File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: `file` owns a valid descriptor; F_BARRIERFSYNC takes no third argument.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) } != -1 {
            return Ok(());
        }
    }
    file.sync_all()
}

/// Where a record file that can't be read is kept: the first is
/// `<name>.unreadable`, later ones `<name>.unreadable.2` and on.
fn aside(records: &Path, n: u32) -> std::path::PathBuf {
    let mut name = records.as_os_str().to_owned();
    name.push(if n == 1 { ".unreadable".to_owned() } else { format!(".unreadable.{n}") });
    name.into()
}

/// Reads a record file, a JSON list; none yet is an empty one. One that
/// can't be parsed is moved out of the next save's way, so what it holds can
/// still be recovered. An error if that fails: the engine must not write
/// over the only copy.
pub(super) fn read_records<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Vec<T>> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    serde_json::from_slice(&bytes).or_else(|e| {
        let kept = (1..).map(|n| aside(path, n)).find(|p| std::fs::symlink_metadata(p).is_err()).expect("a name is free");
        std::fs::rename(path, &kept)?;
        diag::error!("records can't be read: starting without them; the file is kept", file = path.display(), kept = kept.display(), error = e);
        Ok(Vec::new())
    })
}

/// Whether a file [`read_records`] could not read is still kept beside
/// `path` (or nobody can tell): what exists without a record may then be
/// what that file recorded.
pub(super) fn records_unread(path: &Path) -> bool {
    let (Some(dir), Some(name)) = (path.parent(), aside(path, 1).file_name().map(std::ffi::OsStr::to_owned)) else { return true };
    let Ok(mut entries) = std::fs::read_dir(dir) else { return true };
    entries.any(|e| e.map_or(true, |e| e.file_name().as_encoded_bytes().starts_with(name.as_encoded_bytes())))
}

/// The data root, created and validated before the lock is taken. A
/// daemon meeting a data root it must not trust stops rather than writes
/// into it: the root itself is 0700 and owner-only, a planted symlink or a
/// root owned by someone else fails closed. Intermediate directories above
/// the root are created with the user's umask; the root itself never is.
fn prepare_root(root: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    // SAFETY: geteuid cannot fail.
    let euid = unsafe { libc::geteuid() };
    let created = match std::fs::symlink_metadata(root) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::other(format!("the data root {} is a symlink; refusing to use it", root.display())));
            }
            if !meta.is_dir() {
                return Err(io::Error::other(format!("the data root {} is not a directory", root.display())));
            }
            if meta.uid() != euid {
                return Err(io::Error::other(format!("the data root {} is owned by uid {}; refusing to use it", root.display(), meta.uid())));
            }
            false
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // The root itself is ours from the start: private.
            std::fs::DirBuilder::new().mode(0o700).recursive(true).create(root)?;
            true
        }
        Err(e) => return Err(e),
    };
    let meta = std::fs::metadata(root)?;
    if created || meta.permissions().mode() & 0o077 != 0 {
        // Ours and too open, or freshly created under a loose umask.
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// One engine per data root: an `flock(2)` on `<root>/.lock`, held for the
/// daemon's life. Without it two engines on the same root interleave blob
/// and image writes and both silently corrupt the store.
///
/// The descriptor is close-on-exec, so a child the engine execs keeps the
/// lock only between the `fork` and the `exec`; on Linux, where `exec` keeps
/// a descriptor that is not close-on-exec, that is the difference between a
/// child holding the lock for its life and not at all.
/// `daemon::tests::the_second_lock_is_refused` runs the sequence in a child
/// of its own, where no other test's forks can hold the lock.
pub(crate) fn root_lock(root: &Path) -> io::Result<OwnedFd> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .mode(0o600)
        .open(root.join(".lock"))?;
    // SAFETY: flock on a descriptor this function owns; the lock dies with it.
    let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if ret != 0 {
        return Err(io::Error::new(io::ErrorKind::AddrInUse, format!("the data root {} is in use by another engine", root.display())));
    }
    Ok(OwnedFd::from(file))
}

/// The engine's own state, beside its logs: `CTRS_STATE_DIR`, else `~/.local/share/ctrs`.
/// Never derived from `CTRS_SOCKET`, which may point anywhere, so a socket path cannot
/// move private state into a directory another user can prepare.
pub fn state_dir() -> io::Result<PathBuf> {
    diag::state_dir().ok_or_else(|| io::Error::other("HOME is not set"))
}

/// A loopback address that refuses connections and keeps refusing them for
/// as long as the test runs: the lowest port below the ephemeral range that
/// refuses a connection now. A port freed by dropping an ephemeral listener
/// is handed straight back to the next program that asks for one, and under
/// load that program answered where a test expected a refusal (CTRS-205).
/// Nothing but root binds a port under 1024, no test here does, and the scan
/// skips any port that answers or does not refuse promptly.
#[cfg(test)]
pub(crate) fn closed_loopback() -> String {
    for port in 1..=1023u16 {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        match std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(50)) {
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => return addr.to_string(),
            _ => continue,
        }
    }
    panic!("no loopback port below 1024 refuses a connection");
}

/// `~/.local/share/ctrs/run/docker.sock`, beside OrbStack's `~/.orbstack/run/docker.sock`.
pub fn socket_path() -> io::Result<PathBuf> {
    if let Some(s) = std::env::var_os("CTRS_SOCKET") {
        return Ok(PathBuf::from(s));
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| io::Error::other("HOME is not set"))?;
    Ok(home.join(".local/share/ctrs").join("run/docker.sock"))
}

/// Raises the soft open-file limit to the hard one, as Go does for dockerd.
/// launchd starts the daemon with 256, and each relayed connection holds
/// four or five descriptors: a LAN client opening ~60 connections to a
/// published port ran it out, and the daemon fell over with its VM.
fn raise_open_files() {
    // SAFETY: rlimit is plain data; get/setrlimit read and write it.
    unsafe {
        let mut lim: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) != 0 {
            return;
        }
        // macOS refuses more than OPEN_MAX for the soft limit.
        let want = if cfg!(target_os = "macos") { lim.rlim_max.min(10240) } else { lim.rlim_max };
        if lim.rlim_cur < want {
            lim.rlim_cur = want;
            libc::setrlimit(libc::RLIMIT_NOFILE, &lim);
        }
    }
}

pub fn run(_args: &[String]) -> io::Result<()> {
    let t0 = Instant::now();
    raise_open_files();
    // SIGINT/SIGTERM shut down cleanly: power the guest off, remove the socket.
    // Blocked before anything else starts a thread, so every thread inherits
    // it and one thread waits for them. A thread started before this (the
    // socket group's watcher, on a Linux host) took the signal instead, and
    // the daemon died without a shutdown: the agent was killed with its
    // bridges and nftables table still in place.
    // The VM-crash test hook exists only when the daemon is started with
    // CTRS_TEST_VM_CRASH=1; production engines never handle the signal.
    let vm_crash_hook = std::env::var_os("CTRS_TEST_VM_CRASH").is_some();
    // SAFETY: plain signal-mask calls on a local set.
    let set = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGTERM);
        if vm_crash_hook {
            libc::sigaddset(&mut set, libc::SIGUSR2);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    };
    let socket = socket_path()?;
    if UnixStream::connect(&socket).is_ok() {
        // Not an error: launchd (KeepAlive on failure) must not retry it.
        diag::info!("engine already running", socket = socket.display());
        return Ok(());
    }
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Before the socket is touched: a second engine that starts at the same
    // time took the first one's socket away, and then ended for want of the
    // data root.
    let root = ctrs_image::Store::default_root()?;
    prepare_root(&root)?;
    let _root_lock = root_lock(&root)?;
    let _ = std::fs::remove_file(&socket); // stale, from a daemon that died
    let listener = UnixListener::bind(&socket)?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    // On a Linux host the daemon runs as root; `CTRS_SOCKET_GROUP=ctrs`
    // lets that group's users in, as the docker group does for dockerd.
    let access_group = std::env::var_os("CTRS_SOCKET_GROUP");
    if let Some(group) = &access_group {
        socket_group(&socket, group)?;
    }
    // Each member by name too, so one just added needn't sign in again; and
    // connections are checked against the group when made and while open, so
    // a member removed is let go at once, whatever the list still says.
    #[cfg(target_os = "linux")]
    let gate = match &access_group {
        Some(group) => {
            let gate = access::Gate::new(&socket, group)?;
            match gate.grant() {
                Ok(n) => diag::info!("socket access list written", members = n),
                Err(e) => diag::warn!("socket access list not written: new members sign in again first", error = e),
            }
            gate.clone().watch()?;
            Some(gate)
        }
        None => None,
    };

    let store = ctrs_image::Store::open(root)?;
    match store.clear_unfinished() {
        Ok(0) => {}
        Ok(bytes) => diag::info!("freed what an unfinished pull or load had written", bytes = bytes),
        Err(e) => diag::warn!("what an unfinished pull or load had written was not freed", error = e),
    }
    match store.collect() {
        Ok(0) => {}
        Ok(bytes) => diag::info!("freed image blobs no image names", bytes = bytes),
        Err(e) => diag::warn!("image blobs no image names were not freed", error = e),
    }
    let engine = engine::Engine::boot(store).inspect_err(|e| diag::error!("engine did not start", error = e))?;
    diag::info!("engine ready", version = env!("CARGO_PKG_VERSION"), ms = t0.elapsed().as_millis(), socket = format!("unix://{}", socket.display()));
    // The pidfile is the fallback handle for `ctrs engine stop` when the
    // socket is wedged; it exists only once the engine is actually up. It
    // has the time this process started, however long the containers that
    // came back with the engine took.
    {
        use std::os::unix::fs::PermissionsExt;
        let pidfile = crate::config::pidfile(&socket);
        let started = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().saturating_sub(t0.elapsed()).as_secs();
        if let Err(e) = std::fs::write(&pidfile, format!("{} {started}\n", std::process::id())).and_then(|()| std::fs::set_permissions(&pidfile, std::fs::Permissions::from_mode(0o600))) {
            diag::warn!("pidfile not written", error = e);
        }
    }
    ctrs_image::set_proxy_source(proxy::for_registry);
    ctrs_image::set_certificate_source(crate::docker_client::certs::of_registry);
    // The managed BuildKit stops itself when builds have been idle a while.
    builder::watch(engine.clone());
    let on_signal = engine.clone();
    let sock = socket.clone();
    std::thread::Builder::new().name("ctrs-signals".into()).spawn(move || loop {
        let mut sig = 0;
        // SAFETY: waits on the blocked set; writes the signal number to `sig`.
        unsafe { libc::sigwait(&set, &mut sig) };
        if sig == libc::SIGUSR2 {
            diag::warn!("test hook: crashing the VM");
            on_signal.crash_vm_for_test();
            continue;
        }
        diag::info!("engine shutting down", signal = sig);
        // The containers' stop timeouts can take minutes. `ctrs engine`
        // finds in the pidfile that nobody answers because of that.
        let pidfile = crate::config::pidfile(&sock);
        let _ = std::fs::OpenOptions::new().append(true).open(&pidfile).and_then(|mut f| io::Write::write_all(&mut f, b"stopping\n"));
        let _ = std::fs::remove_file(&sock);
        on_signal.shutdown();
        // Give the guest a moment to power off before the VM is released.
        std::thread::sleep(std::time::Duration::from_millis(50));
        let _ = std::fs::remove_file(pidfile);
        std::process::exit(0);
    })?;

    for conn in listener.incoming() {
        let Ok(conn) = conn else { continue };
        // Bounded concurrency, counted from accept to thread end.
        let open = API_CONNECTIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if open >= API_MAX_CONNECTIONS {
            diag::warn!("api connection refused at the limit", limit = API_MAX_CONNECTIONS);
        }
        if open >= API_MAX_CONNECTIONS + API_REFUSALS {
            API_CONNECTIONS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            continue;
        }
        let engine = engine.clone();
        #[cfg(target_os = "linux")]
        let gate = gate.clone();
        let spawned = std::thread::Builder::new().name("ctrs-api".into()).spawn(move || {
            let _admission = ApiConnectionGuard;
            // Checked here, not in the accept loop: a slow user lookup holds up
            // this connection only.
            #[cfg(target_os = "linux")]
            let _seat = match &gate {
                Some(gate) => match gate.admit(&conn) {
                    Some(seat) => Some(seat),
                    None => return,
                },
                None => None,
            };
            let _ = if open < API_MAX_CONNECTIONS { api::serve(conn, engine) } else { api::refuse(conn, API_MAX_CONNECTIONS) };
        });
        if let Err(e) = spawned {
            API_CONNECTIONS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            diag::error!("cannot start a connection thread", error = e);
        }
    }
    Ok(())
}

/// The most connections the API serves at once, each on a thread with a few
/// descriptors (on a Mac the daemon has 10240, and four or five more go to
/// each relayed connection). `docker compose up`, `docker compose logs -f`
/// and `docker stats` each hold one for every container.
const API_MAX_CONNECTIONS: u64 = 1024;
/// How many more are told so at once. Any beyond them are closed without a
/// word: the client sees EOF, never a corrupted response.
const API_REFUSALS: u64 = 64;
static API_CONNECTIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Releases one admission slot when the connection thread ends.
struct ApiConnectionGuard;
impl Drop for ApiConnectionGuard {
    fn drop(&mut self) {
        API_CONNECTIONS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Gives `group` read-write access to the socket.
fn socket_group(socket: &std::path::Path, group: &std::ffi::OsStr) -> io::Result<()> {
    let name = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(group)).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: getgrnam with a valid C string; the result is read at once.
    let gid = unsafe {
        let g = libc::getgrnam(name.as_ptr());
        if g.is_null() {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("no group {}", group.to_string_lossy())));
        }
        (*g).gr_gid
    };
    std::os::unix::fs::chown(socket, None, Some(gid))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o660))
}

#[cfg(test)]
mod tests {
    use super::{prepare_root, root_lock};
    use std::os::unix::fs::PermissionsExt;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ctrs-root-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn an_engines_state_files_live_in_its_own_state_directory() {
        let own = crate::diag::state_dir().expect("cargo's [env] sets CTRS_STATE_DIR for tests");
        assert_eq!(super::state_dir().unwrap(), own);
        assert_eq!(super::proxy::path().unwrap(), own.join("proxy.json"));
    }

    #[test]
    fn creates_a_missing_root_private_and_lockable() {
        let parent = scratch("fresh");
        let root = parent.join("data");
        assert!(!root.exists());
        prepare_root(&root).unwrap();
        let mode = std::fs::metadata(&root).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let lock = root_lock(&root).unwrap();
        drop(lock);
        let _ = std::fs::remove_dir_all(&parent);
    }

    /// A second engine on the same data root is refused, and the root is
    /// free again once the first lets go.
    fn lock_sequence() {
        let parent = scratch("held");
        let root = parent.join("data");
        prepare_root(&root).unwrap();
        let first = root_lock(&root).unwrap();
        let err = root_lock(&root).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
        drop(first);
        root_lock(&root).unwrap();
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn the_second_lock_is_refused() {
        // A `fork` duplicates every descriptor the process holds, and a
        // duplicated lock descriptor holds the `flock` just as this one does
        // until that child goes: `access`'s tests fork children of their own
        // that outlive the release below, which failed this test once in four
        // full runs on a busy host (CTRS-205). The sequence wants a process
        // whose only forks are its own, so it runs in one, and this test
        // holds a forked child open across it to keep that true.
        if std::env::var_os("CTRS_TEST_ROOT_LOCK_CHILD").is_some() {
            lock_sequence();
            return;
        }
        // SAFETY: the child sleeps and then ends with `_exit`, touching no
        // lock or allocator state that a `fork` in a threaded process leaves
        // behind.
        let holder = unsafe { libc::fork() };
        assert!(holder >= 0, "fork: {}", std::io::Error::last_os_error());
        if holder == 0 {
            std::thread::sleep(std::time::Duration::from_millis(500));
            // SAFETY: `_exit` ends the forked child without running the
            // parent's destructors.
            unsafe { libc::_exit(0) };
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "daemon::tests::the_second_lock_is_refused", "--nocapture"])
            .env("CTRS_TEST_ROOT_LOCK_CHILD", "1")
            .output()
            .unwrap();
        // SAFETY: waiting for the child this test forked; it is reaped here
        // whether or not the assertions below hold.
        unsafe { libc::waitpid(holder, std::ptr::null_mut(), 0) };
        let ran = String::from_utf8_lossy(&child.stdout).into_owned();
        assert!(child.status.success(), "the lock sequence passed in a child of its own:\n{ran}\n{}", String::from_utf8_lossy(&child.stderr));
        assert!(ran.contains("1 passed"), "the child ran the sequence itself:\n{ran}");
    }

    #[test]
    fn refuses_a_planted_symlink() {
        let parent = scratch("link");
        let elsewhere = scratch("link-elsewhere");
        let root = parent.join("data");
        std::os::unix::fs::symlink(&elsewhere, &root).unwrap();
        let err = prepare_root(&root).unwrap_err();
        assert!(err.to_string().contains("symlink"));
        let _ = std::fs::remove_dir_all(&parent);
        let _ = std::fs::remove_dir_all(&elsewhere);
    }

    #[test]
    fn refuses_a_root_that_is_a_file() {
        let parent = scratch("file");
        let root = parent.join("data");
        std::fs::write(&root, b"not a directory").unwrap();
        let err = prepare_root(&root).unwrap_err();
        assert!(err.to_string().contains("not a directory"));
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn tightens_an_open_root_and_keeps_the_lock_private() {
        use std::os::unix::fs::PermissionsExt;
        let parent = scratch("loose");
        let root = parent.join("data");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        prepare_root(&root).unwrap();
        let mode = std::fs::metadata(&root).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let _ = root_lock(&root).unwrap();
        let mode = std::fs::metadata(root.join(".lock")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(&parent);
    }

    /// As below, where nothing can be mounted: the file that is written first
    /// leads to /dev/full, until it is deleted.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_kept_room_is_given_up_only_for_what_is_done() {
        use super::*;
        let root = std::env::temp_dir().join(format!("ctrs-kept-room-{}", engine::random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("containers.json");
        let room = || std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(root.join("records.reserve")).unwrap());
        write_records(&path, b"1", false).unwrap();
        let kept = room();
        std::os::unix::fs::symlink("/dev/full", root.join("containers.json.tmp")).unwrap();
        let refused = write_records(&path, b"2", false).map_err(|e| e.kind());
        assert_eq!((refused, std::fs::read(&path).unwrap(), room()), (Err(io::ErrorKind::StorageFull), b"1".to_vec(), kept));
        // Held open, so that the new file can't get its number.
        let _held = std::fs::File::open(root.join("records.reserve")).unwrap();
        std::os::unix::fs::symlink("/dev/full", root.join("containers.json.tmp")).unwrap();
        write_records(&path, b"3", true).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"3");
        assert_ne!(room(), kept, "the room was not given up");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A removal has to be recorded on a full disk too: a container still on
    /// record came back empty at the next start, and started again. What is
    /// not made yet is refused there, and leaves that room alone.
    #[cfg(target_os = "linux")]
    #[test]
    fn records_of_what_is_done_fit_on_a_full_disk() {
        use super::*;
        // SAFETY: a plain getter.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!("skipped: needs root for a tmpfs");
            return;
        }
        let root = std::env::temp_dir().join(format!("ctrs-full-records-{}", engine::random_hex(8)));
        std::fs::create_dir_all(&root).unwrap();
        let at = std::ffi::CString::new(root.to_str().unwrap()).unwrap();
        // SAFETY: valid NUL-terminated strings; no flags.
        let mounted = unsafe { libc::mount(c"tmpfs".as_ptr(), at.as_ptr(), c"tmpfs".as_ptr(), 0, c"size=2m".as_ptr().cast()) };
        let e = io::Error::last_os_error();
        if mounted != 0 && e.kind() == io::ErrorKind::PermissionDenied {
            let _ = std::fs::remove_dir_all(&root);
            eprintln!("skipped: this environment forbids mounts; the_kept_room_is_given_up_only_for_what_is_done ran");
            return;
        }
        assert_eq!(mounted, 0, "{e}");
        let path = root.join("containers.json");
        let write = |text: u8, must| {
            let done = write_records(&path, &vec![text; 100 << 10], must).map_err(|e| e.kind());
            (done, std::fs::read(&path).unwrap()[0])
        };
        let first = write(b'1', false);
        // Every byte that is left.
        let mut filler = std::fs::File::create(root.join("filler")).unwrap();
        while io::Write::write(&mut filler, &[1; 4096]).is_ok_and(|n| n > 0) {}
        let refused = write(b'2', false);
        let left_behind = root.join("containers.json.tmp").exists();
        let written = [b'3', b'4', b'5'].map(|text| write(text, true));
        let refused_again = write(b'6', false);
        drop(filler);
        // SAFETY: a valid NUL-terminated path.
        unsafe { libc::umount(at.as_ptr()) };
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(first, (Ok(true), b'1'));
        assert_eq!(refused, (Err(io::ErrorKind::StorageFull), b'1'));
        assert!(!left_behind, "the part that fitted takes up the disk");
        assert_eq!(written, [(Ok(true), b'3'), (Ok(true), b'4'), (Ok(true), b'5')]);
        assert_eq!(refused_again, (Err(io::ErrorKind::StorageFull), b'5'));
    }
}
