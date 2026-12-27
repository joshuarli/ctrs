//! One vsock connection to the guest agent, shared by every daemon thread.
//!
//! The agent answers requests in the order it receives them, and tags
//! container output and exits with the container id. So: senders take the
//! write lock, queue a reply slot and write; a single reader thread hands each
//! reply to the oldest waiting slot and each container event to the engine.


use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::mpsc::{self, SyncSender};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};

#[cfg(target_os = "macos")]
use ctrs_proto::LayerFetch;
use ctrs_proto::{HEADER, LayerBegin, Msg, Stats, Stream};
use ctrs_vmm::Vm;

/// A reply to one request.
#[derive(Debug)]
pub enum Reply {
    LayerStatus(bool),
    LayerStored,
    /// The process's PID, as the agent's kernel numbers it.
    Started(u32),
    Stats(Stats),
    Pong,
    Ack,
    ContainerStats(ctrs_proto::ContainerStats),
    Top(Vec<String>),
    Listening(Vec<String>),
    Uplink([u8; 4], [u8; 4]),
    Error(String),
}

/// Something a container did, routed to the engine.
#[derive(Debug)]
pub enum Event<'a> {
    /// `time_ns` is the guest's stamp (Unix nanoseconds), 0 when the agent gave none.
    Output { id: &'a str, stream: Stream, data: &'a [u8], time_ns: u64, carrier: Carrier },
    /// The agent reaped the process; its `Exited` follows its output.
    Reaped { id: &'a str },
    /// `oom` when the kernel killed a process in it for memory.
    Exited { id: &'a str, code: i32, oom: bool, carrier: Carrier },
    /// The guest measured what is on its disk: the lines of `Msg::Usage`,
    /// None if it failed.
    Measured(Option<&'a [String]>),
    /// The end of a `RemoveVolume` that `VmLink::remove_volume` took: the
    /// volume's data is gone, or why it may not be and the volume it is in
    /// then. `measuring` as
    /// `VmLink::measuring` has it.
    VolumeRemoved { name: &'a str, error: Option<&'a str>, left: &'a str, measuring: bool },
    /// The guest is short of memory right now.
    Pressure,
    /// The connection is gone: the VM stopped.
    Lost,
}

/// The connection a process's output came on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Carrier {
    /// The control connection every container and request shares: whoever
    /// handles its output must never wait.
    Shared,
    /// The process's own output connection (`ctrs_proto::EXEC_PORT`):
    /// waiting there holds back that process's output and nothing else.
    Own,
}

pub struct VmLink {
    writer: Mutex<Writer>,
    /// Stdin credit per running process; see `input`.
    windows: Arc<Windows>,
    /// The guest's latest `Usage` lines, for `usage`.
    usage: Arc<UsageSlot>,
    pending: Arc<Mutex<VecDeque<SyncSender<Reply>>>>,
    /// Who waits to hear whether a container or an exec started, by its id.
    starts: Starts,
    removals: Arc<Mutex<Removals>>,
    /// Kept so the VM lives as long as the link. Behind a mutex only so the
    /// link can be shared between threads; nothing touches it after boot.
    _vm: Mutex<Vm>,
    /// Opens vsock streams without that mutex, so connects run side by side.
    connector: ctrs_vmm::Connector,
    /// The protocol the agent said it speaks in its `Hello`.
    agent_protocol: u16,
}

impl std::fmt::Debug for VmLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("VmLink")
    }
}

type Starts = Arc<Mutex<HashMap<String, SyncSender<Reply>>>>;

struct Writer {
    conn: File,
    out: Vec<u8>,
    blob: Vec<u8>,
}

/// How much stdin each running process may still be sent before the guest
/// reports some of it consumed. An entry exists from `run`/`exec` until
/// `Exited`; `input` for a process without one is discarded.
#[derive(Default)]
struct Windows {
    credit: Mutex<Credits>,
    changed: Condvar,
}

#[derive(Default)]
struct Credits {
    by_id: HashMap<String, usize>,
    /// The link is gone; nothing will ever be consumed.
    lost: bool,
}

impl Windows {
    fn lock(&self) -> std::sync::MutexGuard<'_, Credits> {
        self.credit.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn open(&self, id: &str) {
        self.lock().by_id.insert(id.to_owned(), ctrs_proto::INPUT_WINDOW);
    }
    fn close(&self, id: &str) {
        self.lock().by_id.remove(id);
        self.changed.notify_all();
    }
    fn add(&self, id: &str, n: usize) {
        if let Some(c) = self.lock().by_id.get_mut(id) {
            *c = (*c + n).min(ctrs_proto::INPUT_WINDOW);
        }
        self.changed.notify_all();
    }
    fn lose(&self) {
        let mut g = self.lock();
        g.lost = true;
        g.by_id.clear();
        drop(g);
        self.changed.notify_all();
    }
    /// Waits until `n` bytes may be sent to `id` and takes them. `Ok(false)`:
    /// the process is not running, the bytes should be dropped.
    fn take(&self, id: &str, n: usize) -> io::Result<bool> {
        let mut g = self.lock();
        loop {
            if g.lost {
                return Err(io::Error::other("the VM stopped"));
            }
            let Some(c) = g.by_id.get_mut(id) else { return Ok(false) };
            if *c >= n {
                *c -= n;
                return Ok(true);
            }
            g = self.changed.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Where the reader thread leaves `Usage` for whoever asked: a count of
/// answers so far, and the latest one.
#[derive(Default)]
struct UsageSlot {
    lines: Mutex<(u64, Option<Vec<String>>)>,
    arrived: Condvar,
    /// Requests that may still start or be running a measurement.
    asked: AtomicU32,
}

impl UsageSlot {
    fn measuring(&self) -> bool {
        self.asked.load(Ordering::SeqCst) > 0
    }

    /// An answer came. The guest drops a request that finds a measurement
    /// running, so of those sent before the answer at most one has started
    /// another.
    fn answered(&self) {
        self.asked.update(Ordering::SeqCst, Ordering::SeqCst, |n| n.saturating_sub(1).min(1));
    }
}

fn usage_lines(lines: ctrs_proto::StrList<'_>) -> Option<Vec<String>> {
    if lines.iter().any(|line| line == ctrs_proto::USAGE_ERROR) {
        None
    } else {
        Some(lines.iter().map(str::to_owned).collect())
    }
}

/// The volume deletions the guest was asked for.
struct Removals {
    /// Those it has yet to answer, by volume; None once the connection is
    /// gone.
    unanswered: Option<Vec<String>>,
    /// The connection is gone, and the engine knows which it cut short.
    over: bool,
}

impl Default for Removals {
    fn default() -> Removals {
        Removals { unanswered: Some(Vec::new()), over: false }
    }
}

impl Removals {
    /// One deletion of `name` ended; false if none was unanswered.
    fn answered(&mut self, name: &str) -> bool {
        let Some(names) = &mut self.unanswered else { return false };
        let at = names.iter().position(|n| n == name);
        at.map(|at| names.remove(at)).is_some()
    }
}

fn lock_removals(removals: &Mutex<Removals>) -> std::sync::MutexGuard<'_, Removals> {
    removals.lock().unwrap_or_else(|e| e.into_inner())
}

impl VmLink {
    /// Starts the reader thread. `on_event` runs on that thread, so it must
    /// not block for long: it holds up every reply behind it.
    pub fn new(vm: Vm, conn: File, agent_protocol: u16, on_event: impl Fn(Event<'_>) + Send + 'static) -> io::Result<VmLink> {
        // Bulk guest→host streams (exec output, cp out) are bounded by the
        // socket buffers on both ends; give them room before the reader
        // starts draining.
        for opt in [libc::SO_RCVBUF, libc::SO_SNDBUF] {
            let size: libc::c_int = 4 << 20;
            // SAFETY: `conn` is a live socket; setsockopt on it is harmless.
            unsafe {
                libc::setsockopt(conn.as_raw_fd(), libc::SOL_SOCKET, opt, (&size as *const libc::c_int).cast(), size_of::<libc::c_int>() as libc::socklen_t);
            }
        }
        let pending: Arc<Mutex<VecDeque<SyncSender<Reply>>>> = Arc::new(Mutex::new(VecDeque::new()));
        let mut reader = conn.try_clone()?;
        let queue = pending.clone();
        let starts = Starts::default();
        let starting = starts.clone();
        let windows = Arc::new(Windows::default());
        let wins = windows.clone();
        let usage = Arc::new(UsageSlot::default());
        let slot = usage.clone();
        let removals = Arc::new(Mutex::new(Removals::default()));
        let removing = removals.clone();
        std::thread::Builder::new().name("ctrs-vm-reader".into()).spawn(move || {
            let mut frame = Vec::with_capacity(64 * 1024);
            let waits_for_start = |id: &str| starting.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
            while read_frame(&mut reader, &mut frame).is_ok() {
                let msg = ctrs_proto::decode(&frame);
                let reply = match msg {
                    Ok(Msg::Output { id, stream, data, time_ns }) => {
                        on_event(Event::Output { id, stream, data, time_ns, carrier: Carrier::Shared });
                        continue;
                    }
                    // Not a reply: the guest measures asynchronously and sends
                    // this when done, between other replies.
                    Ok(Msg::Usage(lines)) => {
                        let lines = usage_lines(lines);
                        slot.answered();
                        on_event(Event::Measured(lines.as_deref()));
                        let mut g = slot.lines.lock().unwrap_or_else(|e| e.into_inner());
                        g.0 += 1;
                        g.1 = lines;
                        drop(g);
                        slot.arrived.notify_all();
                        continue;
                    }
                    Ok(Msg::Exited(e)) => {
                        wins.close(e.id);
                        on_event(Event::Exited { id: e.id, code: e.code, oom: e.oom_killed, carrier: Carrier::Shared });
                        continue;
                    }
                    Ok(Msg::Reaped { id }) => {
                        on_event(Event::Reaped { id });
                        continue;
                    }
                    Ok(Msg::VolumeRemoved { name, error, left }) => {
                        if lock_removals(&removing).answered(name) {
                            let left = if left.is_empty() { name } else { left };
                            on_event(Event::VolumeRemoved { name, error, left, measuring: slot.measuring() });
                        }
                        continue;
                    }
                    Ok(Msg::InputConsumed { id, bytes }) => {
                        wins.add(id, bytes as usize);
                        continue;
                    }
                    Ok(Msg::MemoryPressure) => {
                        on_event(Event::Pressure);
                        continue;
                    }
                    Ok(Msg::LayerStatus(have)) => Reply::LayerStatus(have),
                    Ok(Msg::LayerStored(_)) => Reply::LayerStored,
                    Ok(Msg::Started { pid, .. }) if agent_protocol < ctrs_proto::STARTS_APART_SINCE => Reply::Started(pid),
                    // No reply, and never to be taken for one.
                    Ok(Msg::Started { id, pid }) => {
                        if let Some(slot) = waits_for_start(id) {
                            let _ = slot.send(Reply::Started(pid));
                        }
                        continue;
                    }
                    Ok(Msg::NotStarted { id, error }) => {
                        if let Some(slot) = waits_for_start(id) {
                            let _ = slot.send(Reply::Error(error.to_owned()));
                        }
                        continue;
                    }
                    Ok(Msg::Stats(s)) => Reply::Stats(s),
                    Ok(Msg::Pong(_)) => Reply::Pong,
                    Ok(Msg::Ack) => Reply::Ack,
                    Ok(Msg::ContainerStats(s)) => Reply::ContainerStats(s),
                    Ok(Msg::Top(lines)) => Reply::Top(lines.iter().map(str::to_owned).collect()),
                    Ok(Msg::Listening(lines)) => Reply::Listening(lines.iter().map(str::to_owned).collect()),
                    Ok(Msg::Uplink { ip, gateway }) => Reply::Uplink(ip, gateway),
                    Ok(Msg::Error(e)) => Reply::Error(e.to_owned()),
                    Ok(other) => Reply::Error(format!("unexpected message from guest: {other:?}")),
                    Err(e) => Reply::Error(format!("bad frame from guest: {e:?}")),
                };
                if let Some(slot) = queue.lock().unwrap_or_else(|e| e.into_inner()).pop_front() {
                    let _ = slot.send(reply);
                }
            }
            // Wake everyone still waiting, then tell the engine.
            for slot in queue.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
                let _ = slot.send(Reply::Error("the VM stopped".into()));
            }
            starting.lock().unwrap_or_else(|e| e.into_inner()).clear();
            wins.lose();
            on_event(Event::Lost);
            let cut_short = lock_removals(&removing).unanswered.take().unwrap_or_default();
            for name in &cut_short {
                on_event(Event::VolumeRemoved { name, error: Some("the guest agent stopped before it answered"), left: name, measuring: false });
            }
            lock_removals(&removing).over = true;
        })?;
        Ok(VmLink {
            writer: Mutex::new(Writer { conn, out: Vec::with_capacity(4096), blob: vec![0; 256 * 1024] }),
            pending,
            starts,
            removals,
            windows,
            usage,
            connector: vm.connector(),
            _vm: Mutex::new(vm),
            agent_protocol,
        })
    }

    /// Test-only: stops this VMs VM abruptly (Apple's `stop`, not an
    /// orderly ACPI shutdown). The agent connection dies and the engine
    /// takes the Lost path, exactly as killing the helper would. Only ever
    /// this engine's VM.
    pub fn crash_for_test(&self) {
        self._vm.lock().unwrap_or_else(|e| e.into_inner()).force_stop();
    }

    /// Queues a reply slot and writes one request, returning the receiver
    /// its reply will arrive on. Requests complete in send order, so
    /// callers can pipeline requests and await the replies afterwards.
    fn post(&self, encode: impl FnOnce(&mut Vec<u8>), body: Option<(&Path, u64)>) -> io::Result<std::sync::mpsc::Receiver<Reply>> {
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            let Writer { conn, out, blob } = &mut *w;
            out.clear();
            encode(out);
            self.fits(out)?;
            // Queue the slot before writing, so the reply can never arrive first.
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).push_back(tx);
            conn.write_all(out)?;
            if let Some((path, size)) = body {
                let mut file = File::open(path)?;
                let mut left = size;
                while left > 0 {
                    let want = left.min(blob.len() as u64) as usize;
                    let n = file.read(&mut blob[..want])?;
                    if n == 0 {
                        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "layer blob shrank while sending"));
                    }
                    conn.write_all(&blob[..n])?;
                    left -= n as u64;
                }
            }
        }
        Ok(rx)
    }

    /// Refuses a frame that is too long for this guest: its agent would end
    /// the connection, and with it every container.
    pub fn fits(&self, frame: &[u8]) -> io::Result<()> {
        let most = ctrs_proto::max_frame(self.agent_protocol);
        if frame.len() <= most {
            return Ok(());
        }
        let older = if most < ctrs_proto::MAX_FRAME { "; the VM that is running is older than this ctrs, and takes more once ctrs is restarted" } else { "" };
        let mib = |bytes: usize| bytes as f64 / f64::from(1 << 20);
        let why = format!("argument list too long: its environment, arguments, mounts and other settings are {:.1} MiB, and one request can have {:.0} MiB{older}", mib(frame.len()), mib(most));
        Err(io::Error::new(io::ErrorKind::ArgumentListTooLong, why))
    }

    /// Sends one request and waits for its reply.
    fn call(&self, encode: impl FnOnce(&mut Vec<u8>), body: Option<(&Path, u64)>) -> io::Result<Reply> {
        match self.post(encode, body)?.recv() {
            Ok(Reply::Error(e)) => Err(io::Error::other(e)),
            Ok(r) => Ok(r),
            Err(_) => Err(io::Error::other("the VM stopped")),
        }
    }

    /// Asks for the start of the container or exec `id` and waits until its
    /// program runs or could not: its PID.
    fn start(&self, id: &str, encode: impl FnOnce(&mut Vec<u8>)) -> io::Result<u32> {
        if self.agent_protocol < ctrs_proto::STARTS_APART_SINCE {
            return self.call(encode, None).and_then(started);
        }
        let starts = || self.starts.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, rx) = mpsc::sync_channel(1);
        starts().insert(id.to_owned(), tx);
        let begun = match self.call(encode, None) {
            Ok(Reply::Ack) => match rx.recv() {
                Ok(Reply::Error(e)) => Err(io::Error::other(e)),
                Ok(r) => started(r),
                Err(_) => Err(io::Error::other("the VM stopped")),
            },
            Ok(other) => Err(io::Error::other(format!("expected Ack, got {other:?}"))),
            Err(e) => Err(e),
        };
        starts().remove(id);
        begun
    }

    /// Sends a message that has no reply.
    fn send(&self, encode: impl FnOnce(&mut Vec<u8>)) -> io::Result<()> {
        let mut w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let Writer { conn, out, .. } = &mut *w;
        out.clear();
        encode(out);
        self.fits(out)?;
        conn.write_all(out)
    }

    /// Whether every event reached the guest: one too long for a frame,
    /// or a failed send, loses the rest.
    /// Tells the guest where the NAT-network host relay listens.
    pub fn host_relay(&self, addr: [u8; 4], port: u16, token: [u8; 16]) -> io::Result<()> {
        self.send(|o| Msg::HostRelay { addr, port, token }.encode(o))
    }

    pub fn relay_dial(&self, token: [u8; 16], ip: [u8; 4], port: u16) -> io::Result<()> {
        self.send(|o| Msg::RelayDial { token, ip, port }.encode(o))
    }

    #[cfg(target_os = "macos")]
    pub fn send_fs_events(&self, events: &[ctrs_proto::FsEvent<'_>]) -> bool {
        let mut pending = events;
        let mut whole = true;
        while !pending.is_empty() {
            let mut count = 0;
            if self.send(|out| count = ctrs_proto::encode_host_fs_events(out, pending)).is_err() { return false; }
            if count == 0 { whole = false; pending = &pending[1..]; } else { pending = &pending[count..]; }
        }
        whole
    }

    /// What the guest's layers, containers and volumes take on disk: the
    /// `KIND NAME BYTES` lines of `Msg::Usage`, or None if they don't come
    /// within `wait` or the VM stops.
    pub fn usage(&self, wait: std::time::Duration) -> Option<Vec<String>> {
        let asked = self.usage.lines.lock().unwrap_or_else(|e| e.into_inner()).0;
        self.usage.asked.fetch_add(1, Ordering::SeqCst);
        self.send(|o| Msg::UsageQuery.encode(o)).ok()?;
        let g = self.usage.lines.lock().unwrap_or_else(|e| e.into_inner());
        let (g, _) = self.usage.arrived.wait_timeout_while(g, wait, |g| g.0 == asked).unwrap_or_else(|e| e.into_inner());
        if g.0 == asked { None } else { g.1.clone() }
    }

    /// Whether the guest may be measuring its disk, and so answer with what
    /// was there before now.
    pub fn measuring(&self) -> bool {
        self.usage.measuring()
    }

    /// A round trip on the control connection: what the agent wrote on it
    /// before it read this has been handled when it returns.
    pub fn ping(&self) -> io::Result<()> {
        match self.call(|o| Msg::Ping(0).encode(o), None)? {
            Reply::Pong => Ok(()),
            other => Err(io::Error::other(format!("expected Pong, got {other:?}"))),
        }
    }

    pub fn has_layer(&self, digest: &str) -> io::Result<bool> {
        match self.call(|o| Msg::LayerQuery(digest).encode(o), None)? {
            Reply::LayerStatus(have) => Ok(have),
            other => Err(io::Error::other(format!("expected LayerStatus, got {other:?}"))),
        }
    }

    /// Sends a layer's blob over a connection of its own, and returns once
    /// the guest has it unpacked. On the one that every request shares, the
    /// answers to whatever is asked meanwhile would wait for that.
    pub fn send_layer(&self, digest: &str, media_type: &str, blob: &Path) -> io::Result<()> {
        let mut file = File::open(blob)?;
        let size = file.metadata()?.len();
        let begin = Msg::LayerBegin(LayerBegin { digest, media_type, size });
        if !self.copy_port_streams() {
            return Self::layer_reply(self.post(|o| begin.encode(o), Some((blob, size)))?);
        }
        let mut stream = self.open_stream(begin)?;
        let sent = io::copy(&mut io::Read::by_ref(&mut file).take(size), &mut stream.file).and_then(|_| stream.file.write_all(&[ctrs_proto::LAYER_COMMIT]));
        if let Err(e) = sent {
            // The guest stops reading when it can't unpack the layer, and
            // says why. If it still waits for the rest, this ends that.
            // SAFETY: shutting down a socket we hold open.
            unsafe { libc::shutdown(stream.file.as_raw_fd(), libc::SHUT_WR) };
            return Err(stream.reply().err().filter(|why| why.kind() == io::ErrorKind::Other).unwrap_or(e));
        }
        stream.reply()
    }

    /// The same layer, but the guest reads the blob itself from `path` on
    /// the virtiofs share: the store file, no copy and no vsock bytes.
    #[cfg(target_os = "macos")]
    pub fn send_layer_fetch(&self, digest: &str, media_type: &str, path: &str, size: u64) -> io::Result<()> {
        let fetch = Msg::LayerFetch(LayerFetch { path, digest, media_type, size });
        if self.agent_protocol < ctrs_proto::COPY_PORT_FETCHES_SINCE {
            return Self::layer_reply(self.post(|o| fetch.encode(o), None)?);
        }
        self.open_stream(fetch)?.reply()
    }

    /// The answer to a layer sent on the connection every request shares.
    fn layer_reply(rx: std::sync::mpsc::Receiver<Reply>) -> io::Result<()> {
        match rx.recv() {
            Ok(Reply::Error(e)) => Err(io::Error::other(e)),
            Ok(_) => Ok(()),
            Err(_) => Err(io::Error::other("the VM stopped")),
        }
    }

    pub fn run(
        &self,
        id: &str,
        layers: &[String],
        argv: &[String],
        env: &[String],
        cwd: &str,
        user: &str,
        hostname: &str,
        flags: u32,
        net: ctrs_proto::Net<'_, String>,
        mounts: &[String],
        limits: &ctrs_proto::Limits,
        caps: u64,
        opts: &[String],
    ) -> io::Result<u32> {
        self.windows.open(id);
        let run = |flags| self.start(id, |o| ctrs_proto::encode_run(o, id, layers, argv, env, cwd, user, hostname, flags, ctrs_proto::Net { ..net }, mounts, limits, caps, opts));
        let mut r = run(flags | ctrs_proto::run_flags::FILL_APART);
        if r.as_ref().is_err_and(|e| e.to_string() == ctrs_proto::VOLUMES_TO_FILL) {
            // On a connection of its own, as everything asked of the guest
            // meanwhile would wait for it. What fails there fails the start
            // too, which says so in its own words.
            let filled = self.open_copy_port(|o| ctrs_proto::encode_copy(o, ctrs_proto::copy_op::FILL, id, "", 0, layers, "", mounts)).and_then(|mut s| s.reply());
            if let Err(e) = filled {
                crate::diag::info!("volumes not filled before the start", id = id, error = e);
            }
            r = run(flags);
        }
        if r.is_err() {
            self.windows.close(id);
        }
        r
    }

    fn ack(&self, encode: impl FnOnce(&mut Vec<u8>)) -> io::Result<()> {
        match self.call(encode, None)? {
            Reply::Ack => Ok(()),
            other => Err(io::Error::other(format!("expected Ack, got {other:?}"))),
        }
    }

    pub fn update(&self, id: &str, limits: ctrs_proto::Limits) -> io::Result<()> {
        self.ack(|o| Msg::Update { id, limits }.encode(o))
    }

    /// Has the guest keep the files of the running container `id`, which a
    /// `--rm` container's exit deletes, when this run of it ends.
    pub fn keep(&self, id: &str) -> io::Result<()> {
        if self.agent_protocol < ctrs_proto::KEEP_SINCE {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "the running VM is an older version's, which deletes a --rm container when it stops; it was left running"));
        }
        self.ack(|o| Msg::Keep { id }.encode(o))
    }

    pub fn freeze(&self, id: &str, frozen: bool) -> io::Result<()> {
        self.ack(|o| Msg::Freeze { id, frozen }.encode(o))
    }

    pub fn container_stats(&self, id: &str) -> io::Result<ctrs_proto::ContainerStats> {
        match self.call(|o| Msg::StatsQuery { id }.encode(o), None)? {
            Reply::ContainerStats(s) => Ok(s),
            other => Err(io::Error::other(format!("expected ContainerStats, got {other:?}"))),
        }
    }

    /// `ps_args` run by the guest's `ps`: the titles, then a process each.
    pub fn top(&self, id: &str, ps_args: &[String]) -> io::Result<Vec<String>> {
        if self.agent_protocol >= ctrs_proto::TOP_APART_SINCE {
            let mut stream = self.open_copy_port(|o| ctrs_proto::encode_top_query(o, id, ps_args))?;
            let mut frame = Vec::new();
            // The agent gives up after a while.
            read_frame(&mut stream.file, &mut frame).map_err(|e| if e.kind() == io::ErrorKind::UnexpectedEof { io::Error::new(io::ErrorKind::TimedOut, "ps: no answer: a process of the container may wait for a network folder that does not answer") } else { e })?;
            return match ctrs_proto::decode(&frame) {
                Ok(Msg::Top(lines)) => Ok(lines.iter().map(str::to_owned).collect()),
                Ok(Msg::Error(e)) => Err(io::Error::other(e.to_owned())),
                other => Err(io::Error::other(format!("expected Top, got {other:?}"))),
            };
        }
        match self.call(|o| ctrs_proto::encode_top_query(o, id, ps_args), None)? {
            Reply::Top(lines) => Ok(lines),
            other => Err(io::Error::other(format!("expected Top, got {other:?}"))),
        }
    }

    pub fn listening(&self, id: &str) -> io::Result<Vec<String>> {
        match self.call(|o| Msg::ListenQuery { id }.encode(o), None)? {
            Reply::Listening(lines) => Ok(lines),
            other => Err(io::Error::other(format!("expected Listening, got {other:?}"))),
        }
    }

    pub fn net_attach(&self, id: &str, n: u32, bridge: &str, ip: [u8; 4], prefix: u8, gateway: [u8; 4], dns_names: &[String], opts: &[String]) -> io::Result<()> {
        let ifname = format!("eth{n}");
        self.ack(|o| ctrs_proto::encode_net_attach(o, id, &ifname, bridge, ip, prefix, gateway, dns_names, opts))
    }

    /// Has the DNS of the network on `bridge` answer for the container `id`,
    /// if it still has `ip` there, by these names alone. An agent that predates the message goes on
    /// with those from its start.
    pub fn names(&self, id: &str, bridge: &str, ip: [u8; 4], names: &[String]) -> io::Result<()> {
        if self.agent_protocol < ctrs_proto::NAMES_SINCE {
            return Ok(());
        }
        self.ack(|o| ctrs_proto::encode_names(o, id, bridge, ip, names))
    }

    /// Whether the agent's DNS answers by a container's links.
    pub fn knows_links(&self) -> bool {
        self.agent_protocol >= ctrs_proto::LINKS_SINCE
    }

    /// What the container `id` calls `name` in its /etc/hosts is at `ip`. One
    /// of an older agent's goes on with the address from its start.
    pub fn hosts_address(&self, id: &str, name: &str, ip: [u8; 4]) -> io::Result<()> {
        if !self.knows_links() {
            return Ok(());
        }
        self.ack(|o| Msg::HostsAddress { id, name, ip }.encode(o))
    }

    pub fn net_detach(&self, id: &str, n: u32, bridge: &str, ip: [u8; 4]) -> io::Result<()> {
        let ifname = format!("eth{n}");
        self.ack(|o| Msg::NetDetach { id, ifname: &ifname, bridge, ip }.encode(o))
    }

    pub fn exec(&self, container_id: &str, exec_id: &str, argv: &[String], env: &[String], cwd: &str, user: &str, flags: u32, caps: u64, opts: &[String]) -> io::Result<u32> {
        self.windows.open(exec_id);
        let r = self.start(exec_id, |o| ctrs_proto::encode_exec(o, container_id, exec_id, argv, env, cwd, user, flags, caps, opts));
        if r.is_err() {
            self.windows.close(exec_id);
        }
        r
    }

    /// An exec's `Exited` arrived on its dedicated output connection: its
    /// stdin window closes exactly as the control link's `Exited` does.
    pub fn close_window(&self, id: &str) {
        self.windows.close(id);
    }

    /// Sends stdin for a process. Blocks while the guest already holds
    /// `INPUT_WINDOW` bytes it has not consumed, so the pressure reaches the
    /// client (its write blocks) instead of the agent dropping input.
    pub fn input(&self, id: &str, data: &[u8]) -> io::Result<()> {
        // Frames are bounded, so large writes go in pieces.
        for piece in data.chunks(ctrs_proto::MAX_OUTPUT_CHUNK) {
            if !self.windows.take(id, piece.len())? {
                return Ok(());
            }
            self.send(|o| Msg::Input { id, data: piece }.encode(o))?;
        }
        Ok(())
    }

    pub fn close_stdin(&self, id: &str) -> io::Result<()> {
        self.send(|o| Msg::CloseStdin { id }.encode(o))
    }

    pub fn resize(&self, id: &str, rows: u16, cols: u16) -> io::Result<()> {
        self.send(|o| Msg::Resize { id, rows, cols }.encode(o))
    }

    /// The VM's address on the NAT network and its gateway (the Mac's own
    /// address there). `Err` with no lease yet, or from an older agent.
    pub fn uplink(&self) -> io::Result<([u8; 4], [u8; 4])> {
        match self.call(|o| Msg::UplinkQuery.encode(o), None)? {
            Reply::Uplink(ip, gateway) => Ok((ip, gateway)),
            Reply::Error(e) => Err(io::Error::other(e)),
            other => Err(io::Error::other(format!("expected Uplink, got {other:?}"))),
        }
    }

    /// Forwards a published port in the kernel (on a Linux host; in the VM,
    /// from the NAT network). `Err` means the agent could not; the caller
    /// falls back to relaying.
    pub fn publish(&self, p: ctrs_proto::Publish<'_>) -> io::Result<()> {
        match self.call(|o| Msg::Publish(p).encode(o), None)? {
            Reply::Ack => Ok(()),
            Reply::Error(e) => Err(io::Error::other(e)),
            other => Err(io::Error::other(format!("expected Ack, got {other:?}"))),
        }
    }
    pub fn unpublish(&self, id: &str) -> io::Result<()> {
        // No reply: this runs when a container exits, on the link's own reader
        // thread, which could not wait for one.
        self.send(|o| Msg::Unpublish { id }.encode(o))
    }

    /// Has the guest delete a volume's data, without waiting for it, as this
    /// too runs on the reader thread. True if an `Event::VolumeRemoved` says
    /// how it ended; an agent older than protocol 16 never says.
    pub fn remove_volume(&self, name: &str) -> io::Result<bool> {
        let send = || self.send(|o| Msg::RemoveVolume { name }.encode(o));
        if self.agent_protocol < ctrs_proto::VOLUME_REMOVED_SINCE {
            return send().map(|()| false);
        }
        match &mut lock_removals(&self.removals).unanswered {
            Some(names) => names.push(name.to_owned()),
            None => return Err(io::Error::other("the guest agent stopped")),
        }
        match send() {
            // Else the reader has found the connection gone and said so.
            Err(e) if lock_removals(&self.removals).answered(name) => Err(e),
            _ => Ok(true),
        }
    }

    /// Once the guest has stopped: waits until the reader thread has said
    /// how each deletion of a volume ended.
    pub fn wait_removals(&self, timeout: std::time::Duration) {
        let deadline = std::time::Instant::now() + timeout;
        while !lock_removals(&self.removals).over && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// A removed network's bridge goes, with its addresses, routes and DNS
    /// server (and the IPv6 NAT table with the last IPv6 network).
    pub fn remove_bridge(&self, bridge: &str) -> io::Result<()> {
        self.send(|o| Msg::RemoveBridge { bridge }.encode(o))
    }

    /// The Mac's wall clock, for the guest. Sent at boot, and again while it
    /// runs: the VM's clock stops while the Mac sleeps.
    pub fn set_time(&self) -> io::Result<()> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        self.send(|o| Msg::SetTime(now.as_nanos() as u64).encode(o))
    }

    /// Tells the guest which stopped containers still exist; it deletes the rest.
    pub fn retain(&self, ids: &[String]) -> io::Result<()> {
        self.send(|o| ctrs_proto::encode_retain(o, ids))
    }

    /// Tells the guest which unpacked layers are still used; it deletes the rest.
    pub fn retain_layers(&self, digests: &[String]) -> io::Result<()> {
        self.send(|o| ctrs_proto::encode_retain_layers(o, digests))
    }

    pub fn kill(&self, id: &str, signal: u32) -> io::Result<()> {
        self.send(|o| Msg::Kill { id, signal }.encode(o))
    }

    pub fn remove(&self, id: &str) -> io::Result<()> {
        self.send(|o| Msg::Remove { id }.encode(o))
    }

    /// Sets the balloon so the guest runs in `bytes`; returns the old target.
    pub fn set_memory_target(&self, bytes: u64) -> Option<u64> {
        self._vm.lock().unwrap_or_else(|e| e.into_inner()).set_memory_target(bytes)
    }

    /// Accepts guest-initiated streams on `port`.
    pub fn listen(&self, port: u32, handler: ctrs_vmm::Handler) -> io::Result<()> {
        self._vm.lock().unwrap_or_else(|e| e.into_inner()).listen(port, handler)
    }

    /// A new stream to a port the guest agent listens on.
    pub fn connect(&self, port: u32) -> io::Result<ctrs_vmm::VsockStream> {
        self.connector.connect(port)
    }

    /// Whether the agent takes a streamed layer on a copy-port connection;
    /// an older one does not.
    pub fn copy_port_streams(&self) -> bool {
        self.agent_protocol >= ctrs_proto::COPY_PORT_STREAMS_SINCE
    }

    /// A connection to the agent's copy port opened with `first`, a
    /// `LayerBegin` or `LayerFetch` frame, for an agent that takes it.
    pub fn open_stream(&self, first: Msg<'_>) -> io::Result<CopyPortStream> {
        if !self.copy_port_streams() {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "the agent predates copy-port streams"));
        }
        self.open_copy_port(|o| first.encode(o))
    }

    fn open_copy_port(&self, first: impl FnOnce(&mut Vec<u8>)) -> io::Result<CopyPortStream> {
        let mut stream = CopyPortStream::over(self.connect(ctrs_proto::COPY_PORT)?)?;
        let mut out = Vec::new();
        first(&mut out);
        self.fits(&out)?;
        stream.file.write_all(&out)?;
        Ok(stream)
    }

    /// Whether the agent mounts a stopped container's volumes for a copy.
    pub fn copies_into_volumes(&self) -> bool {
        self.agent_protocol >= ctrs_proto::COPY_MOUNTS_SINCE
    }

    /// Whether the agent frees unused layers while it runs. An older one
    /// does only when it starts (`retain_layers`).
    pub fn collects_layers(&self) -> bool {
        self.agent_protocol >= ctrs_proto::COLLECT_LAYERS_SINCE
    }

    /// Has the guest take every unpacked layer but `used` out of its store,
    /// which is done when this returns. The guest closes the connection
    /// returned once it has deleted their files too.
    pub fn collect_layers(&self, used: &[String]) -> io::Result<CopyPortStream> {
        let mut stream = self.open_copy_port(|o| ctrs_proto::encode_collect_layers(o, used))?;
        stream.reply()?;
        Ok(stream)
    }

    /// Asks when nothing is left on the disk of the removed containers and
    /// volumes `names`, which the guest was told to delete before: the
    /// answer is the connection's [`CopyPortStream::reply`]. None if the
    /// agent predates the question.
    pub fn deleted(&self, names: &[String]) -> io::Result<Option<CopyPortStream>> {
        if self.agent_protocol < ctrs_proto::REMOVED_SINCE {
            return Ok(None);
        }
        // It has read what it was told by then, on this connection.
        self.ping()?;
        self.open_copy_port(|o| ctrs_proto::encode_copy(o, ctrs_proto::copy_op::REMOVED, "", "", 0, names, "", &[""; 0])).map(Some)
    }

    pub fn stats(&self) -> io::Result<Stats> {
        match self.call(|o| Msg::StatsRequest.encode(o), None)? {
            Reply::Stats(s) => Ok(s),
            other => Err(io::Error::other(format!("expected Stats, got {other:?}"))),
        }
    }

    /// `stats`, or a `TimedOut` error once `timeout` passes without the
    /// reply, which then goes unread when it comes.
    pub fn stats_within(&self, timeout: std::time::Duration) -> io::Result<Stats> {
        Self::stats_reply(&self.post(|o| Msg::StatsRequest.encode(o), None)?, timeout)
    }

    fn stats_reply(reply: &mpsc::Receiver<Reply>, timeout: std::time::Duration) -> io::Result<Stats> {
        match reply.recv_timeout(timeout) {
            Ok(Reply::Stats(s)) => Ok(s),
            Ok(Reply::Error(e)) => Err(io::Error::other(e)),
            Ok(other) => Err(io::Error::other(format!("expected Stats, got {other:?}"))),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(io::Error::new(io::ErrorKind::TimedOut, "the guest agent did not answer")),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(io::Error::other("the VM stopped")),
        }
    }

    /// Asks the guest to power off. The VM itself is released when the link drops.
    pub fn shutdown(&self) {
        let _ = self.send(|o| Msg::Shutdown.encode(o));
    }

    /// Waits for the guest to stop after `shutdown`, and forces it if it has
    /// not within `timeout`. False if it had to be forced.
    ///
    /// In a VM the guest flushes its disk before powering off; stopping the
    /// VM before then (as dropping it does) loses what was still cached, and
    /// files written shortly before come back empty. On a Linux host the
    /// agent kills what is left and removes its bridges and nftables table
    /// first; an agent left behind kept its containers, ports and sockets,
    /// and the next daemon could not start.
    pub fn wait_stopped(&self, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let vm = self._vm.lock().unwrap_or_else(|e| e.into_inner());
        while vm.is_running() {
            if std::time::Instant::now() >= deadline {
                vm.force_stop();
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        true
    }
}

/// The PID a `Run` or `Exec` was answered with.
fn started(r: Reply) -> io::Result<u32> {
    match r {
        Reply::Started(pid) => Ok(pid),
        other => Err(io::Error::other(format!("expected Started, got {other:?}"))),
    }
}

/// Whether the process that served a copy port connection ended without an
/// answer, as one that the kernel ends for want of memory does.
pub fn cut_short(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset)
}

/// A connection to the agent's copy port after its first frame: what the
/// host sends next, and the one frame the agent answers with.
pub struct CopyPortStream {
    pub file: File,
    /// The connection itself, which the file's descriptor lives only as long as.
    _vsock: ctrs_vmm::VsockStream,
}

impl CopyPortStream {
    pub fn over(vsock: ctrs_vmm::VsockStream) -> io::Result<CopyPortStream> {
        Ok(CopyPortStream { file: File::from(vsock.fd.try_clone()?), _vsock: vsock })
    }

    /// The agent's answer: `LayerStored` and `Ack` are Ok, `Error` its text.
    pub fn reply(&mut self) -> io::Result<()> {
        let mut frame = Vec::new();
        read_frame(&mut self.file, &mut frame)?;
        match ctrs_proto::decode(&frame) {
            Ok(Msg::LayerStored(_) | Msg::Ack) => Ok(()),
            Ok(Msg::Error(e)) => Err(io::Error::other(e.to_owned())),
            Ok(other) => Err(io::Error::other(format!("unexpected message from guest: {other:?}"))),
            Err(e) => Err(io::Error::other(format!("bad frame from guest: {e:?}"))),
        }
    }

    /// Waits until the agent closes the connection.
    pub fn wait_closed(mut self) {
        let _ = io::copy(&mut self.file, &mut io::sink());
    }
}

fn read_frame(conn: &mut File, buf: &mut Vec<u8>) -> io::Result<()> {
    buf.resize(4, 0);
    conn.read_exact(&mut buf[..4])?;
    let len = ctrs_proto::frame_len(buf[..4].try_into().expect("4 bytes"))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e:?}")))?;
    buf.resize(len.max(HEADER), 0);
    conn.read_exact(&mut buf[4..])
}

#[cfg(test)]
mod tests {
    use super::{Reply, VmLink};
    use std::sync::mpsc;

    #[test]
    fn usage_failure_is_an_async_usage_response() {
        let mut frame = Vec::new();
        ctrs_proto::encode_usage(&mut frame, &[ctrs_proto::USAGE_ERROR]);
        let ctrs_proto::Msg::Usage(lines) = ctrs_proto::decode(&frame).unwrap() else { panic!("expected asynchronous usage response") };
        assert!(super::usage_lines(lines).is_none());
        frame.clear();
        ctrs_proto::encode_usage::<&str>(&mut frame, &[]);
        let ctrs_proto::Msg::Usage(lines) = ctrs_proto::decode(&frame).unwrap() else { panic!("expected usage") };
        assert_eq!(super::usage_lines(lines), Some(Vec::new()));
    }

    #[test]
    fn deferred_installs_keep_independent_results() {
        let (first_tx, first_rx) = mpsc::sync_channel(1);
        let (second_tx, second_rx) = mpsc::sync_channel(1);
        second_tx.send(Reply::LayerStored).unwrap();
        first_tx.send(Reply::Error("unpack failed".into())).unwrap();
        assert_eq!(VmLink::layer_reply(first_rx).unwrap_err().to_string(), "unpack failed");
        VmLink::layer_reply(second_rx).unwrap();
    }

    #[test]
    fn completed_install_survives_sender_exit() {
        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(Reply::LayerStored).unwrap();
        drop(tx);
        VmLink::layer_reply(rx).unwrap();
    }

    #[test]
    fn stats_that_do_not_come_in_time_are_a_timeout_and_their_reply_goes_unread() {
        let (tx, rx) = mpsc::sync_channel(1);
        let e = VmLink::stats_reply(&rx, std::time::Duration::from_millis(10)).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
        drop(rx);
        assert!(tx.send(Reply::Pong).is_err());
    }

    #[test]
    fn disconnected_install_does_not_succeed_without_a_reply() {
        let (tx, rx) = mpsc::sync_channel(1);
        drop(tx);
        assert_eq!(VmLink::layer_reply(rx).unwrap_err().to_string(), "the VM stopped");
    }
}
