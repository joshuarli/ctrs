//! The agent's event loop: one poll over the host connection, a signalfd for
//! child exits, and every process's output (and pending input) descriptors.
//! Single-threaded, which is also what lets clone3 and fork copy the process
//! safely; both refuse to copy it while it has another thread.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;

use ctrs_proto::{Exited, LayerStored, MAX_OUTPUT_CHUNK, Msg, Stats, Stream};

use super::container::{self, NetCtx, Paths, Process};
use super::net::{self, Bridges, Dhcp};
use super::{layers, memory, sys};

/// Input held for a process that is not reading yet. The host sends at most
/// `INPUT_WINDOW` bytes beyond what `InputConsumed` acknowledged, so a
/// correct host never gets here; a broken one has the process's stdin closed
/// rather than the agent holding unbounded memory.
const MAX_PENDING_INPUT: usize = 2 * ctrs_proto::INPUT_WINDOW;

/// How long an exec's output is waited for after its program has ended, as
/// Docker waits: something it left running can hold the pipe open for good.
const LEFT_OPEN_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Outputs still read, and thrown away, for programs an exec left running. A
/// closed pipe would end them at their next word. The oldest goes first.
const LEFT_OPEN_MAX: usize = 64;

pub(super) struct Proc {
    run: Process,
    received_ns: u64,
    cloned_ns: u64,
    /// Set once reaped: (exit code, when).
    exited: Option<(i32, u64)>,
    input: VecDeque<u8>,
    close_stdin_when_drained: bool,
    /// When a running TTY process last had its terminal hung up: no one
    /// held the pty open, as while systemd reopens /dev/console. Kept, and
    /// looked at again shortly, rather than taken for the end of output.
    tty_hup: Option<std::time::Instant>,
    /// This exec's dedicated output connection to the host, when it
    /// dialed back at start. Its `Output` and `Exited` frames bypass the
    /// multiplexed control connection, which is the bulk-stream ceiling.
    bulk: Option<BulkConn>,
    /// The host was told this process was reaped (`Msg::Reaped`).
    reaped_sent: bool,
    /// Set for an exec whose output is still open `LEFT_OPEN_WAIT` after its
    /// end: what its stdout and stderr held then, the last that can be its own.
    owed: Option<[usize; 2]>,
}

impl Proc {
    /// A container whose program runs: neither starting nor ended, and no exec.
    fn runs(&self) -> bool {
        self.run.container.is_none() && self.run.starting.is_none() && self.exited.is_none()
    }

    /// How long until this ended exec's output counts as left open.
    fn left_open_in(&self) -> Option<std::time::Duration> {
        let (_, at) = self.exited.filter(|_| self.run.container.is_some() && self.owed.is_none())?;
        (self.run.stdout.is_some() || self.run.stderr.is_some()).then(|| LEFT_OPEN_WAIT.saturating_sub(std::time::Duration::from_nanos(sys::boottime_ns().saturating_sub(at))))
    }

    /// The outputs that hold nothing more of this ended exec's own, taken
    /// from it once their time is over.
    fn take_left_open(&mut self) -> impl Iterator<Item = OwnedFd> + use<> {
        if self.left_open_in().is_some_and(|t| t.is_zero()) {
            self.owed = Some([&self.run.stdout, &self.run.stderr].map(|fd| fd.as_ref().map_or(0, sys::readable)));
        }
        let [out, err] = self.owed.map_or([false; 2], |o| o.map(|n| n == 0));
        [self.run.stdout.take_if(|_| out), self.run.stderr.take_if(|_| err)].into_iter().flatten()
    }
}

/// A per-exec vsock connection carrying this process's `Output` and
/// `Exited` frames. Writes are nonblocking with a bounded pending buffer;
/// POLLOUT drains it. `closing` means the exit report is already queued,
/// so the process stays until the last byte is on the wire.
struct BulkConn {
    fd: OwnedFd,
    pending: Vec<u8>,
    pos: usize,
    closing: bool,
}

/// Output queued for a bulk connection beyond this stops the process's
/// pipes being read, the same backpressure the control connection gets
/// from a full socket buffer.
const BULK_HIGH: usize = 8 << 20;

impl BulkConn {
    fn drained(&self) -> bool {
        self.pos == self.pending.len()
    }
}

/// Sends what it can of `pending` without blocking.
fn bulk_flush(b: &mut BulkConn) -> io::Result<()> {
    while b.pos < b.pending.len() {
        // SAFETY: `send` on a descriptor and buffer we own.
        let n = unsafe {
            libc::send(
                b.fd.as_raw_fd(),
                b.pending[b.pos..].as_ptr().cast(),
                b.pending.len() - b.pos,
                libc::MSG_DONTWAIT,
            )
        };
        if n > 0 {
            b.pos += n as usize;
        } else if n == 0 {
            break;
        } else {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EAGAIN) {
                break;
            }
            return Err(e);
        }
    }
    if b.drained() {
        b.pending.clear();
        b.pos = 0;
    } else if b.pos >= BULK_HIGH {
        // A host that never quite catches up never drains the buffer:
        // without this, what it has already taken would stay in it.
        b.pending.drain(..b.pos);
        b.pos = 0;
    }
    Ok(())
}

/// Dials the host's exec port and introduces this process. The first
/// frame is `u32 BE len | id`, then `Output`/`Exited` frames follow in
/// order. `None` on any failure: the process simply keeps reporting on
/// the control connection.
fn bulk_connect(id: &str) -> Option<BulkConn> {
    let fd = super::transport::dial_within(ctrs_proto::EXEC_PORT, std::time::Duration::from_millis(500)).ok()?;
    let mut hs = Vec::with_capacity(4 + id.len());
    hs.extend_from_slice(&(id.len() as u32).to_be_bytes());
    hs.extend_from_slice(id.as_bytes());
    // The fresh connection is still blocking; the handshake is tiny and
    // the host reads it at once. Nonblocking starts with the data path.
    let mut file = File::from(fd.try_clone().ok()?);
    file.write_all(&hs).ok()?;
    sys::set_nonblocking(fd.as_raw_fd()).ok()?;
    Some(BulkConn { fd, pending: Vec::new(), pos: 0, closing: false })
}

/// How long a hung-up terminal waits before it's polled again.
const TTY_HUP_WAIT: std::time::Duration = std::time::Duration::from_millis(100);
/// How soon the loop retries host change lines a full pipe refused.
const FSNOTIFY_RETRY_MS: i32 = 20;
/// Published-port legs kept open to the Mac's NAT relay, ready for clients.
const NAT_LEGS: usize = 4;
/// After a leg could not be opened, published ports use vsock this long.
const NAT_LEGS_RETRY: std::time::Duration = std::time::Duration::from_secs(30);

/// One reply slot in `outbox`, in the order the host sent the requests.
/// `AwaitJob` is a `LayerBegin` whose `LayerStored`/`Error` the install
/// worker still owes; everything behind it waits so replies stay FIFO.
enum OutItem {
    Ready(Vec<u8>),
    AwaitJob { seq: u64 },
}

/// Writes the ready prefix of `outbox` to the host connection. An
/// `AwaitJob` at the front is ready once its own install's done record
/// has arrived (installs may finish out of order; replies stay FIFO).
fn drain_outbox(
    conn: &mut File,
    out: &mut Vec<u8>,
    outbox: &mut VecDeque<OutItem>,
    done_jobs: &mut BTreeMap<u64, layers::InstallDone>,
) -> io::Result<()> {
    loop {
        match outbox.front() {
            Some(OutItem::Ready(_)) => {}
            Some(OutItem::AwaitJob { seq }) => {
                if !done_jobs.contains_key(seq) {
                    break;
                }
            }
            None => break,
        }
        match outbox.pop_front().expect("front checked above") {
            OutItem::Ready(bytes) => conn.write_all(&bytes)?,
            OutItem::AwaitJob { seq } => {
                let done = done_jobs.remove(&seq).expect("matched above");
                out.clear();
                match &done.result {
                    Ok(unpacked) => Msg::LayerStored(LayerStored {
                        unpacked_bytes: *unpacked,
                        elapsed_ns: done.started.elapsed().as_nanos() as u64,
                    })
                    .encode(out),
                    Err(e) => Msg::Error(&format!("unpack {}: {e}", done.digest)).encode(out),
                }
                conn.write_all(out)?;
            }
        }
    }
    Ok(())
}

/// One install child: its job, the read end of its result pipe and
/// whatever record bytes have arrived so far.
struct InstallWait {
    job: layers::InstallJob,
    read: OwnedFd,
    pid: libc::pid_t,
    buf: Vec<u8>,
}

/// Forks the child that unpacks and installs `job`'s staged blob. The child
/// keeps only its result pipe, like the `docker cp` children, so it cannot
/// hold the agent's connection or a container's pipes open.
fn start_install(root: &Path, job: &layers::InstallJob) -> io::Result<(OwnedFd, libc::pid_t)> {
    let mut fds = [0; 2];
    sys::check(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } as _, "pipe")?;
    // SAFETY: pipe2 just opened both; each side is owned immediately.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    let result_fd = write.as_raw_fd();
    let agent = std::process::id();
    // SAFETY: the child touches only the layer store, writes one record and exits.
    let pid = unsafe { sys::fork() }?;
    if pid == 0 {
        end_with(agent);
        first_to_go();
        install_child(root, job, result_fd);
    }
    Ok((read, pid))
}

/// When memory runs out, the kernel ends this forked child before any
/// container: what it does can be done again.
pub fn first_to_go() {
    let _ = std::fs::write("/proc/self/oom_score_adj", "1000");
}

/// Ends this forked child when `agent`, its parent, ends however it ends. On
/// a Linux host the next agent clears the layer store and may unpack the same
/// layer; a child left from this one would write into that staging directory
/// and could install it with files missing.
pub fn end_with(agent: u32) {
    // SAFETY: prctl takes no pointers here; it changes this child only.
    unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) };
    // The agent may have ended before the line above.
    if std::os::unix::process::parent_id() != agent {
        // SAFETY: leaving the child without running the parent's destructors.
        unsafe { libc::_exit(1) }
    }
}

/// Runs in the forked install child and never returns: every descriptor but
/// stdio and the result pipe is closed, the staged blob is installed, one
/// result record (`tag | u64 len | payload`) is written, then _exit.
fn install_child(root: &Path, job: &layers::InstallJob, result_fd: RawFd) -> ! {
    // SAFETY: closing descriptor ranges in this child only.
    unsafe {
        if result_fd > 3 {
            libc::syscall(libc::SYS_close_range, 3, (result_fd - 1) as libc::c_uint, 0);
        }
        libc::syscall(libc::SYS_close_range, (result_fd + 1) as libc::c_uint, libc::c_uint::MAX, 0);
    }
    let mut rec = Vec::with_capacity(24);
    match layers::finish_job(root, job) {
        Ok(unpacked) => {
            rec.push(b'O');
            rec.extend_from_slice(&8u64.to_le_bytes());
            rec.extend_from_slice(&unpacked.to_le_bytes());
        }
        Err(e) => {
            let msg = super::data_disk::explain(&e);
            rec.push(b'E');
            rec.extend_from_slice(&(msg.len() as u64).to_le_bytes());
            rec.extend_from_slice(msg.as_bytes());
        }
    }
    // SAFETY: writing a record we built to a descriptor we own.
    unsafe { libc::write(result_fd, rec.as_ptr().cast(), rec.len()) };
    // SAFETY: leaving the child without running the parent's destructors.
    unsafe { libc::_exit(0) }
}

/// Install children allowed at once. Each unpacks into its own
/// `.tmp-<digest>`/`layers/<hex>` directory, so concurrent installs
/// cannot collide; the cap bounds memory and disk-queue pressure.
const MAX_INSTALLS: usize = 4;

/// Starts forked installs while a slot is free and jobs wait. A fork or
/// pipe failure fails only that job: installs are an optimization of
/// ordering, not a reason to wedge every later reply.
fn pump_installs(
    root: &Path,
    queue: &mut VecDeque<layers::InstallJob>,
    waits: &mut Vec<InstallWait>,
    done: &mut BTreeMap<u64, layers::InstallDone>,
) {
    while waits.len() < MAX_INSTALLS {
        let Some(job) = queue.pop_front() else { return };
        match start_install(root, &job) {
            Ok((read, pid)) => waits.push(InstallWait { job, read, pid, buf: Vec::new() }),
            Err(e) => {
                done.insert(job.seq, layers::InstallDone {
                    digest: job.digest,
                    started: job.started,
                    result: Err(e),
                });
            }
        }
    }
}

/// Takes one complete result record off `buf`, if one has arrived.
fn take_install_record(buf: &mut Vec<u8>) -> Option<io::Result<u64>> {
    if buf.len() < 9 {
        return None;
    }
    let tag = buf[0];
    let len = u64::from_le_bytes(buf[1..9].try_into().expect("9 checked")) as usize;
    if buf.len() < 9 + len {
        return None;
    }
    let payload = &buf[9..9 + len];
    let result = match tag {
        b'O' if len == 8 => Ok(u64::from_le_bytes(payload.try_into().expect("len checked"))),
        b'E' => Err(io::Error::new(io::ErrorKind::InvalidData, String::from_utf8_lossy(payload).into_owned())),
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, "bad install record")),
    };
    buf.drain(..9 + len);
    Some(result)
}

pub fn serve(mut conn: File, paths: &Paths, copies: OwnedFd) -> io::Result<()> {
    let sigfd = child_signals()?;
    // In the VM a DHCP lease gives the uplink and DNS; on a Linux host the
    // host has them already.
    let host_process = super::transport::is_host_process();
    // The published ports the kernel forwards, by container (on a Linux
    // host; in the VM, TCP ones reached over the NAT network).
    let mut published: Vec<(String, super::netlink::Dnat)> = Vec::new();
    let mut host_dns = super::transport::HostDns::default();
    let mut dhcp: Option<Dhcp> = if host_process {
        if let Err(e) = net::host_network() {
            eprintln!("ctrs-init: the containers' way out: {e}");
        }
        None
    } else {
        match net::uplink() {
            Ok(d) => d,
            Err(e) => {
                eprintln!("ctrs-init: no uplink: {e}");
                None
            }
        }
    };
    // On a Linux host, SIGTERM or SIGINT would stop the agent as Shutdown
    // does, but its daemon starts it with both blocked: sent to them all by
    // Ctrl-C or a service manager, they are for the daemon, which gives each
    // container its stop signal and time first.
    let term = if host_process { Some(term_signals()?) } else { None };
    let mut bridges = Bridges::default();
    let mut image_mounts = super::volmount::ImageMounts::new(super::volmount::IMAGES);
    // In the VM, lookups the gateway's resolver fails go through the host.
    let mut dns = super::dns::Dns::default();
    dns.relay = !host_process;
    // A Linux host's agent asks DNS from the host's namespace, so it can use
    // a resolver on the machine itself (127.0.0.1) that a container cannot.
    if host_process && host_dns.refresh() {
        dns.host_upstream = host_dns.upstream();
    }
    let forward = super::relay::listen()?;
    // host.docker.internal's relay to the Mac (VM only). A Linux host maps
    // that name to the bridge gateway and redirects nothing here, so the
    // listener would only be a port open to the LAN and a clash with any
    // host service on it.
    let host_bound = if host_process { None } else { Some(super::relay::listen_host_bound(net::HOST_RELAY_PORT)?) };
    let ssh_agent = super::relay::listen_ssh_agent()?;
    // The engine's API for containers that mount the docker socket (VM only).
    let engine_api = if host_process {
        None
    } else {
        super::relay::listen_engine().inspect_err(|e| eprintln!("ctrs-init: no engine socket for containers: {e}")).ok()
    };
    let udp = super::relay::listen_udp()?;
    let pressure = memory_pressure_trigger();
    let mut last_pressure = std::time::Instant::now() - std::time::Duration::from_secs(1);
    let mut usage: Option<super::usage_worker::UsageWorker> = None;
    // A Linux host's filesystem is the host's to trim.
    let mut trim = (!host_process).then(|| super::trim::Trim::new(std::time::Instant::now()));
    let mut trash = super::trash::Trash::new(paths.removed());
    // Bulk layer installs run in forked children so decompression,
    // extraction and the filesystem flush never stall the event loop. A
    // child, not a thread: clone3 copies this process for container setup
    // and needs it single-threaded. Up to MAX_INSTALLS children unpack
    // concurrently — each into its own layer directory — while replies
    // still reach the host in request order through `outbox`.
    let mut install_seq = 0u64;
    let mut install_queue: VecDeque<layers::InstallJob> = VecDeque::new();
    let mut install_waits: Vec<InstallWait> = Vec::new();
    let mut outbox: VecDeque<OutItem> = VecDeque::new();
    let mut done_jobs: BTreeMap<u64, layers::InstallDone> = BTreeMap::new();
    let mut relays: Vec<super::relay::Relay> = Vec::new();
    // By process number, until the process is reaped: see `reap`.
    let mut procs: HashMap<libc::pid_t, Proc> = HashMap::new();
    let mut left_open: Vec<OwnedFd> = Vec::new();
    let mut fds: Vec<libc::pollfd> = Vec::with_capacity(16);
    let fsnotify = super::fsnotify::start(super::transport::is_host_process());
    let mut nat_relay: Option<super::relay::NatRelay> = None;
    let mut nat_legs_retry: Option<std::time::Instant> = None;
    let mut next_leg_id: u16 = 0;
    let mut frame = Vec::with_capacity(4096);
    let mut out = Vec::with_capacity(4096);
    let mut chunk = vec![0u8; MAX_OUTPUT_CHUNK];

    loop {
        fds.clear();
        fds.push(libc::pollfd { fd: conn.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        fds.push(libc::pollfd { fd: sigfd.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        // Always present (fd -1 is ignored by poll), so process fds start at 3.
        fds.push(libc::pollfd { fd: dhcp.as_ref().map_or(-1, Dhcp::fd), events: libc::POLLIN, revents: 0 });
        for (fd, events) in dns.fds() {
            fds.push(libc::pollfd { fd, events, revents: 0 });
        }
        fds.push(libc::pollfd { fd: forward.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        fds.push(libc::pollfd { fd: host_bound.as_ref().map_or(-1, |l| l.as_raw_fd()), events: libc::POLLIN, revents: 0 });
        fds.push(libc::pollfd { fd: ssh_agent.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        fds.push(libc::pollfd { fd: engine_api.as_ref().map_or(-1, |l| l.as_raw_fd()), events: libc::POLLIN, revents: 0 });
        fds.push(libc::pollfd { fd: copies.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        fds.push(libc::pollfd { fd: udp.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        fds.push(libc::pollfd { fd: pressure.as_ref().map_or(-1, |f| f.as_raw_fd()), events: libc::POLLPRI, revents: 0 });
        fds.push(libc::pollfd { fd: term.as_ref().map_or(-1, |f| f.as_raw_fd()), events: libc::POLLIN, revents: 0 });
        fds.push(libc::pollfd { fd: usage.as_ref().map_or(-1, |worker| worker.fd()), events: libc::POLLIN, revents: 0 });
        fds.push(libc::pollfd { fd: trim.as_ref().map_or(-1, super::trim::Trim::fd), events: libc::POLLIN, revents: 0 });
        for w in &install_waits {
            fds.push(libc::pollfd { fd: w.read.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        }
        for r in &relays {
            r.interest(&mut fds);
        }
        for fd in &left_open {
            fds.push(libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        }
        let mut hung = false;
        for l in procs.values().filter_map(|p| p.run.loopback.as_ref()) {
            fds.push(libc::pollfd { fd: l.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        }
        for p in procs.values() {
            if let Some(s) = &p.run.starting {
                fds.push(libc::pollfd { fd: s.fd(), events: libc::POLLIN, revents: 0 });
                continue;
            }
            // A hung-up pty polls as ready all the time; skip it a moment.
            if p.tty_hup.is_some_and(|t| t.elapsed() < TTY_HUP_WAIT) {
                hung = true;
                continue;
            }
            // A backed-up bulk connection stops this process's pipes being
            // read until it drains, like a full control-connection buffer.
            let bulk_full = p.bulk.as_ref().is_some_and(|b| b.pending.len() - b.pos > BULK_HIGH);
            for fd in [&p.run.stdout, &p.run.stderr].into_iter().flatten() {
                fds.push(libc::pollfd { fd: fd.as_raw_fd(), events: if bulk_full { 0 } else { libc::POLLIN }, revents: 0 });
            }
            if let (Some(fd), false) = (&p.run.stdin, p.input.is_empty()) {
                fds.push(libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLOUT, revents: 0 });
            }
            if let Some(b) = &p.bulk
                && b.pos < b.pending.len()
            {
                fds.push(libc::pollfd { fd: b.fd.as_raw_fd(), events: libc::POLLOUT, revents: 0 });
            }
        }
        // SAFETY: `fds` is a valid array of pollfd of the given length.
        let mut timeout = dhcp.as_ref().map_or(-1, Dhcp::timeout_ms);
        if hung {
            let wait = TTY_HUP_WAIT.as_millis() as i32;
            timeout = if timeout < 0 { wait } else { timeout.min(wait) };
        }
        if let Some(wait) = procs.values().filter_map(Proc::left_open_in).min() {
            let wait = wait.as_millis() as i32 + 1;
            timeout = if timeout < 0 { wait } else { timeout.min(wait) };
        }
        if let Some(wait) = procs.values().filter_map(|p| p.run.starting.as_ref()?.left()).min() {
            let wait = wait.as_millis() as i32 + 1;
            timeout = if timeout < 0 { wait } else { timeout.min(wait) };
        }
        let wait = dns.timeout_ms();
        if wait >= 0 {
            timeout = if timeout < 0 { wait } else { timeout.min(wait) };
        }
        fsnotify.flush();
        if fsnotify.waiting() {
            timeout = if timeout < 0 { FSNOTIFY_RETRY_MS } else { timeout.min(FSNOTIFY_RETRY_MS) };
        }
        let wait = trim.as_ref().map_or(-1, |t| t.timeout_ms(std::time::Instant::now()));
        if wait >= 0 {
            timeout = if timeout < 0 { wait } else { timeout.min(wait) };
        }
        // SAFETY: `fds` is a valid array of pollfd of the given length.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }

        if let Some(d) = dhcp.as_mut() {
            if fds[2].revents != 0 {
                match d.on_readable() {
                    Ok(true) => {
                        if let Some(l) = &d.lease {
                            eprintln!("ctrs-init: {} is {}/{} via {}", net::UPLINK, net::ip_str(l.ip), l.prefix, net::ip_str(l.gateway));
                        }
                    }
                    Ok(false) => {}
                    Err(e) => eprintln!("ctrs-init: dhcp: {e}"),
                }
            }
            if let Err(e) = d.on_timer() {
                eprintln!("ctrs-init: dhcp: {e}");
            }
        }

        dns.on_timer();
        if let Some(t) = trim.as_mut() { t.start_if_due(std::time::Instant::now()); }

        // Output and input first, so a process's last words go out before its exit.
        for pfd in &fds[3..] {
            if pfd.revents == 0 {
                continue;
            }
            if term.as_ref().is_some_and(|t| t.as_raw_fd() == pfd.fd) {
                drop(usage.take());
                stop_containers(&mut procs);
                return Ok(());
            }
            if let Some(worker) = usage.as_mut().filter(|worker| worker.fd() == pfd.fd) {
                if let Err(error) = worker.read_ready() { worker.fail(error); }
                continue;
            }
            if let Some(t) = trim.as_mut().filter(|t| t.fd() == pfd.fd) {
                t.child_exited();
                continue;
            }
            if let Some(wi) = install_waits.iter().position(|w| w.read.as_raw_fd() == pfd.fd) {
                let mut eof = false;
                {
                    let w = &mut install_waits[wi];
                    let mut tmp = [0u8; 512];
                    loop {
                        // SAFETY: reading into a stack buffer from a descriptor we own.
                        let n = unsafe { libc::read(w.read.as_raw_fd(), tmp.as_mut_ptr().cast(), tmp.len()) };
                        if n > 0 {
                            w.buf.extend_from_slice(&tmp[..n as usize]);
                        } else if n == 0 {
                            eof = true;
                            break;
                        } else if io::Error::last_os_error().raw_os_error() == Some(libc::EAGAIN) {
                            break;
                        } else {
                            eof = true;
                            break;
                        }
                    }
                }
                // A record means the child finished its install; EOF or an
                // error first means it died mid-install.
                let record = take_install_record(&mut install_waits[wi].buf);
                if record.is_some() || eof {
                    let w = install_waits.remove(wi);
                    let result = match record {
                        Some(r) => r,
                        None => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "install child exited without a result")),
                    };
                    // SAFETY: plain waitpid on the child we forked; it has
                    // written its record or died, and reap() may already
                    // have collected it, which is fine.
                    let mut status = 0;
                    unsafe { libc::waitpid(w.pid, &mut status, 0) };
                    done_jobs.insert(w.job.seq, layers::InstallDone {
                        digest: w.job.digest,
                        started: w.job.started,
                        result,
                    });
                    pump_installs(&paths.layers, &mut install_queue, &mut install_waits, &mut done_jobs);
                    drain_outbox(&mut conn, &mut out, &mut outbox, &mut done_jobs)?;
                }
                continue;
            }
            if pfd.fd == forward.as_raw_fd() {
                while let Some(r) = super::relay::accept(&forward) {
                    relays.push(r);
                }
                continue;
            }
            if pressure.as_ref().is_some_and(|f| f.as_raw_fd() == pfd.fd) {
                // At most ten a second: the host reacts to the first one.
                if last_pressure.elapsed() >= std::time::Duration::from_millis(100) {
                    last_pressure = std::time::Instant::now();
                    out.clear();
                    Msg::MemoryPressure.encode(&mut out);
                    conn.write_all(&out)?;
                }
                continue;
            }
            if pfd.fd == udp.as_raw_fd() {
                while let Some(r) = super::relay::accept_udp(&udp) {
                    relays.push(r);
                }
                continue;
            }
            if pfd.fd == copies.as_raw_fd() {
                let running: Vec<(&str, libc::pid_t)> =
                    procs.iter().filter(|(_, p)| p.runs()).map(|(pid, p)| (p.run.id.as_str(), *pid)).collect();
                super::copy::accept(&copies, &running, paths);
                continue;
            }
            if pfd.fd == ssh_agent.as_raw_fd() {
                while let Some(r) = super::relay::accept_ssh_agent(&ssh_agent) {
                    relays.push(r);
                }
                continue;
            }
            if let Some(l) = engine_api.as_ref().filter(|l| l.as_raw_fd() == pfd.fd) {
                while let Some(r) = super::relay::accept_engine(l) {
                    relays.push(r);
                }
                continue;
            }
            if let Some(l) = host_bound.as_ref().filter(|l| l.as_raw_fd() == pfd.fd) {
                while let Some(r) = super::relay::accept_host_bound(l, super::net::HOST_ADDR, nat_relay.as_ref()) {
                    relays.push(r);
                }
                continue;
            }
            if let Some(l) = procs.values().filter_map(|p| p.run.loopback.as_ref()).find(|l| l.as_raw_fd() == pfd.fd) {
                while let Some(r) = super::relay::accept_loopback(l, nat_relay.as_ref()) {
                    relays.push(r);
                }
                continue;
            }
            if let Some(i) = relays.iter().position(|r| r.owns(pfd.fd)) {
                relays[i].step();
                if let Some((id, fd)) = relays[i].take_attach() {
                    let mut src = Some(fd);
                    let _ = relays.iter_mut().any(|r| r.attach_up(id, &mut src));
                }
                continue;
            }
            if dns.owns(pfd.fd) {
                if host_process && host_dns.refresh() {
                    dns.host_upstream = host_dns.upstream();
                }
                let upstream = dhcp.as_ref().and_then(|d| d.lease.as_ref()).map_or(&host_dns.servers[..], |l| &l.dns);
                dns.on_ready(pfd.fd, upstream);
                continue;
            }
            // A bulk connection's POLLOUT: drain its pending output. A dead
            // connection drops the process back to the control connection
            // for whatever has not been written yet.
            if let Some(pid) = procs.iter().find_map(|(pid, p)| {
                p.bulk.as_ref().filter(|b| b.fd.as_raw_fd() == pfd.fd).map(|_| *pid)
            }) {
                let p = procs.get_mut(&pid).expect("found above");
                let failed = p.bulk.as_mut().is_some_and(|b| bulk_flush(b).is_err());
                if failed {
                    p.bulk = None;
                }
                continue;
            }
            // Only process stdin is polled for writing beyond this point.
            if pfd.events & libc::POLLOUT != 0 {
                flush_input(&mut procs, pfd.fd, &mut conn, &mut out)?;
                continue;
            }
            if let Some(i) = left_open.iter().position(|fd| fd.as_raw_fd() == pfd.fd) {
                // SAFETY: reading into a buffer we own from a descriptor we own.
                let got = unsafe { libc::read(pfd.fd, chunk.as_mut_ptr().cast(), chunk.len()) };
                if got == 0 || (got < 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EAGAIN)) {
                    left_open.remove(i);
                }
                continue;
            }
            let Some((pid, stream)) = owner(&procs, pfd.fd) else { continue };
            let p = procs.get_mut(&pid).expect("owner found it");
            let slot = if stream == Stream::Stdout { &mut p.run.stdout } else { &mut p.run.stderr };
            let fd = slot.as_ref().expect("polled fd is open").as_raw_fd();
            // Drain while data is ready: one poll wakeup then pays for
            // many chunks instead of one read per cycle, which matters
            // when several processes stream at once. Reads are
            // nonblocking (as TTY masters already are), so EAGAIN ends
            // the drain; `got` keeps the last read's verdict.
            let mut got = 0;
            for _ in 0..8 {
                // SAFETY: reading into a buffer we own from a descriptor we own.
                got = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
                if got <= 0 {
                    break;
                }
                p.tty_hup = None;
                if let Some(owed) = p.owed.as_mut().map(|o| &mut o[usize::from(stream != Stream::Stdout)]) {
                    *owed = owed.saturating_sub(got as usize);
                }
                if let Some(b) = p.bulk.as_mut() {
                    // Encode straight into the pending buffer: one copy
                    // less per chunk on the bulk path.
                    Msg::Output { id: &p.run.id, stream, data: &chunk[..got as usize], time_ns: wall_clock_ns() }.encode(&mut b.pending);
                    if bulk_flush(b).is_err() {
                        p.bulk = None;
                    }
                } else {
                    out.clear();
                    Msg::Output { id: &p.run.id, stream, data: &chunk[..got as usize], time_ns: wall_clock_ns() }.encode(&mut out);
                    conn.write_all(&out)?;
                }
            }
            if got == 0 || (got < 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EAGAIN)) {
                if got < 0 && p.run.tty && p.exited.is_none() && io::Error::last_os_error().raw_os_error() == Some(libc::EIO) {
                    // Nobody holds the terminal right now, but the process lives
                    // and may open it again (systemd does): keep it.
                    p.tty_hup = Some(std::time::Instant::now());
                } else {
                    // EOF, or EIO from a pty whose other side has closed.
                    *slot = None;
                    if p.run.tty {
                        p.run.stdin = None;
                    }
                }
            }
        }

        // A leg the Mac closed before using it: its relay is gone or refused
        // us, and dialing again at once would spin.
        if relays.iter().any(|r| r.lost_leg()) {
            nat_legs_retry = Some(std::time::Instant::now() + NAT_LEGS_RETRY);
        }
        relays.retain(|r| !r.dead);
        if let Some(nat) = nat_relay.as_ref()
            && nat_legs_retry.is_none_or(|t| std::time::Instant::now() >= t)
        {
            let idle = relays.iter().filter(|r| r.idle_leg()).count();
            for _ in idle..NAT_LEGS {
                next_leg_id = next_leg_id.wrapping_add(1);
                while relays.iter().any(|r| r.is_leg() && r.leg_id() == next_leg_id) {
                    next_leg_id = next_leg_id.wrapping_add(1);
                }
                match super::relay::dial_leg(nat, next_leg_id) {
                    Some(r) => relays.push(r),
                    None => {
                        nat_legs_retry = Some(std::time::Instant::now() + NAT_LEGS_RETRY);
                        break;
                    }
                }
            }
        }

        if fds[1].revents != 0 {
            drain_signals(&sigfd);
            for pid in reap(&mut procs, usage.as_mut()) {
                dns.drop_container(pid);
                out.clear();
                if trash.reaped(pid, |name, error, left| Msg::VolumeRemoved { name, error, left }.encode(&mut out)) {
                    conn.write_all(&out)?;
                    if let Some(t) = trim.as_mut() { t.freed(std::time::Instant::now()); }
                }
            }
        }

        // Also of those that have ended since: first that they began.
        tell_starts(&mut procs, &mut dns, &mut conn, &mut out)?;

        if usage.as_ref().is_some_and(super::usage_worker::UsageWorker::complete) {
            out = match usage.take().expect("completed usage helper").finish() {
                Ok(frame) => frame,
                Err(error) => {
                    eprintln!("ctrs-init: usage: {error}");
                    let mut frame = Vec::new();
                    ctrs_proto::encode_usage(&mut frame, &[ctrs_proto::USAGE_ERROR]);
                    frame
                }
            };
            conn.write_all(&out)?;
        }

        // Its exit waits behind its output on its own connection, which a
        // slow reader holds up: the host hears of the reaping at once.
        for p in procs.values_mut() {
            if p.exited.is_some() && p.bulk.is_some() && !p.reaped_sent {
                out.clear();
                Msg::Reaped { id: &p.run.id }.encode(&mut out);
                conn.write_all(&out)?;
                p.reaped_sent = true;
            }
        }

        for p in procs.values_mut() {
            left_open.extend(p.take_left_open());
        }
        if left_open.len() > LEFT_OPEN_MAX {
            left_open.drain(..left_open.len() - LEFT_OPEN_MAX);
        }

        // Report processes that have exited and whose output is fully read,
        // then tear containers down after the host already has its answer.
        // A process on a bulk connection gets its exit report queued there
        // first, so it stays until the last frame is written; the report
        // then arrives after its output, as it does on the control conn.
        let mut done: Vec<(libc::pid_t, bool)> = Vec::new();
        for (pid, p) in procs.iter_mut() {
            if p.exited.is_none() || p.run.stdout.is_some() || p.run.stderr.is_some() {
                continue;
            }
            let Some(b) = p.bulk.as_mut() else {
                done.push((*pid, false));
                continue;
            };
            if !b.closing {
                let (code, reaped_ns) = p.exited.expect("checked above");
                out.clear();
                Msg::Exited(Exited {
                    id: &p.run.id,
                    code,
                    setup_ns: p.cloned_ns - p.received_ns,
                    run_ns: reaped_ns - p.cloned_ns,
                    oom_killed: container::oom_killed(&p.run),
                })
                .encode(&mut out);
                b.pending.extend_from_slice(&out);
                b.closing = true;
                if bulk_flush(b).is_err() {
                    p.bulk = None;
                    done.push((*pid, false));
                    continue;
                }
            }
            if b.drained() {
                p.bulk = None;
                done.push((*pid, true));
            }
        }
        for (pid, via_bulk) in done {
            let p = procs.remove(&pid).expect("listed above");
            if !via_bulk {
                let (code, reaped_ns) = p.exited.expect("filtered on exited");
                out.clear();
                let oom_killed = container::oom_killed(&p.run);
                Msg::Exited(Exited { id: &p.run.id, code, setup_ns: p.cloned_ns - p.received_ns, run_ns: reaped_ns - p.cloned_ns, oom_killed })
                    .encode(&mut out);
                conn.write_all(&out)?;
            }
            for (bridge, ip) in &p.run.dns_entries {
                dns.unregister(bridge, *ip);
            }
            // A container still running in its network namespace keeps that
            // alive (its execs went with its PID namespace and count as 0).
            let shared = p.run.netns != 0 && procs.values().any(|o| o.exited.is_none() && o.run.netns == p.run.netns);
            container::teardown(&p.run, shared, |base| {
                let _ = trash.remove(base);
            });
            if container::removed_on_exit(&p.run) {
                image_mounts.removed(&p.run.id);
            }
        }

        if fds[0].revents != 0 {
            if !read_frame(&mut conn, &mut frame)? {
                // The host went away: on a Linux host, the daemon died. Its
                // containers do not outlive it (there is no live restore).
                if host_process {
                    stop_containers(&mut procs);
                }
                return Ok(());
            }
            let received_ns = sys::boottime_ns();
            out.clear();
            match ctrs_proto::decode(&frame) {
                Ok(Msg::HostFsEvents { events }) => fsnotify.send(events),
                Ok(Msg::HostRelay { addr, port, token }) => {
                    nat_relay = Some(super::relay::NatRelay { addr, port, token });
                    nat_legs_retry = None;
                }
                Ok(Msg::RelayDial { token, ip, port }) => relays.extend(super::relay::dial_back(token, ip, port)),
                Ok(Msg::Ping(v)) => Msg::Pong(v).encode(&mut out),
                Ok(Msg::Shutdown) => {
                    if host_process {
                        // The daemon has stopped them Docker's way already;
                        // what is left is killed and torn down.
                        stop_containers(&mut procs);
                    } else {
                        for p in procs.values().filter(|p| p.exited.is_none()) {
                            // SAFETY: signalling a child we started and have not reaped.
                            unsafe { libc::kill(p.run.pid, libc::SIGKILL) };
                        }
                    }
                    // The next agent deletes what is left.
                    for name in trash.end() {
                        Msg::VolumeRemoved { name: &name, error: None, left: "" }.encode(&mut out);
                    }
                    let _ = conn.write_all(&out);
                    return Ok(());
                }
                Ok(Msg::StatsRequest) => {
                    let memory = memory::Snapshot::read();
                    let mem_total_kib = memory.total_kib();
                    let mem_available_kib = memory.available_kib();
                    let agent_rss_kib = self_rss_kib();
                    let (mem_stall, oom_kills) = super::cgroup::memory_trouble();
                    Msg::Stats(Stats { uptime_ns: sys::boottime_ns(), mem_total_kib, mem_available_kib, agent_rss_kib, mem_used_kib: held_kib(paths, agent_rss_kib, &memory), mem_stall, oom_kills })
                        .encode(&mut out)
                }
                Ok(Msg::LayerQuery(digest)) => Msg::LayerStatus(layers::present(&paths.layers, digest)).encode(&mut out),
                // The blob follows the frame on the same stream; it is staged
                // here (stream order demands it) but unpacked and flushed on
                // the install worker, so a large layer cannot stall output,
                // exits, execs or relays. Its Stored/Error reply keeps its
                // place in the outbox.
                Ok(Msg::LayerBegin(begin)) => {
                    let seq = install_seq;
                    install_seq += 1;
                    match layers::stage_blob(&mut conn, &begin, &paths.layers, seq) {
                        Ok(blob) => {
                            install_queue.push_back(layers::InstallJob {
                                seq,
                                digest: begin.digest.to_owned(),
                                media_type: begin.media_type.to_owned(),
                                size: begin.size,
                                blob: layers::Blob::Staged(blob),
                                started: std::time::Instant::now(),
                            });
                            outbox.push_back(OutItem::AwaitJob { seq });
                            pump_installs(&paths.layers, &mut install_queue, &mut install_waits, &mut done_jobs);
                            drain_outbox(&mut conn, &mut out, &mut outbox, &mut done_jobs)?;
                            continue;
                        }
                        Err(e) => Msg::Error(&format!("unpack {}: {}", begin.digest, super::data_disk::explain(&e))).encode(&mut out),
                    }
                }
                // The same install, but the blob is the host's store file on
                // the Mac's virtiofs share, which the install child reads
                // where it is. An unreadable path is an Error reply, and the
                // host sends the layer the old way.
                Ok(Msg::LayerFetch(fetch)) => {
                    let seq = install_seq;
                    install_seq += 1;
                    install_queue.push_back(layers::InstallJob {
                        seq,
                        digest: fetch.digest.to_owned(),
                        media_type: fetch.media_type.to_owned(),
                        size: fetch.size,
                        blob: layers::Blob::Shared(fetch.path.into()),
                        started: std::time::Instant::now(),
                    });
                    outbox.push_back(OutItem::AwaitJob { seq });
                    pump_installs(&paths.layers, &mut install_queue, &mut install_waits, &mut done_jobs);
                    drain_outbox(&mut conn, &mut out, &mut outbox, &mut done_jobs)?;
                    continue;
                }
                Ok(Msg::Run(spec)) if spec.flags & ctrs_proto::run_flags::FILL_APART != 0 && container::volumes_to_fill(spec.mounts) => {
                    Msg::Error(ctrs_proto::VOLUMES_TO_FILL).encode(&mut out);
                }
                Ok(Msg::Run(spec)) => {
                    // A container that wants the network must not start before the
                    // VM has it: right after boot the DHCP lease can be a few
                    // hundred milliseconds away.
                    if host_process && host_dns.refresh() {
                        dns.host_upstream = host_dns.upstream();
                    }
                    let prepared = {
                        if spec.flags & (ctrs_proto::run_flags::NET_NONE | ctrs_proto::run_flags::NET_HOST) == 0 {
                            wait_for_lease(&mut dhcp, std::time::Duration::from_secs(3));
                        }
                        // Only a start that needs another container waits for it.
                        for id in container::joins(&spec) {
                            await_start(id, &mut procs, &mut dns, &mut conn, &mut out)?;
                        }
                        out.clear();
                        let join_pid = ctrs_proto::net_opts::values(spec.net.opts, ctrs_proto::net_opts::NETNS).next().and_then(|t| running_pid(&procs, t));
                        let running = |id: &str| running_pid(&procs, id);
                        container::spawn(
                            &spec,
                            paths,
                            &mut image_mounts,
                            NetCtx { bridges: &mut bridges, dns: &mut dns, upstream_dns: dhcp.as_ref().and_then(|d| d.lease.as_ref()).map_or(&host_dns.servers[..], |l| &l.dns), host_dns: host_process.then_some(&host_dns), join_pid, running: &running },
                        )
                    };
                    match prepared {
                        Ok(run) => {
                            Msg::Ack.encode(&mut out);
                            procs.insert(run.pid, new_proc(run, received_ns));
                        }
                        Err(e) => Msg::Error(&super::data_disk::explain(&e)).encode(&mut out),
                    }
                }
                Ok(Msg::Exec(spec)) => {
                    match running_pid(&procs, spec.container_id).zip(running_cgroup(&procs, spec.container_id)) {
                        None => Msg::Error(&format!("container {} is not running", spec.container_id)).encode(&mut out),
                        Some((pid, cgroup)) => match container::exec(&spec, pid, &cgroup) {
                            Ok(run) => {
                                Msg::Ack.encode(&mut out);
                                procs.insert(run.pid, new_proc(run, received_ns));
                            }
                            Err(why) => Msg::Error(&container::exec_error(spec.container_id, why)).encode(&mut out),
                        },
                    }
                }
                Ok(Msg::Input { id, data }) => {
                    let mut target = None;
                    if let Some(p) = procs.values_mut().find(|p| p.run.id == id)
                        && let Some(fd) = p.run.stdin.as_ref().map(|f| f.as_raw_fd())
                    {
                        if p.input.len() + data.len() > MAX_PENDING_INPUT {
                            p.input.clear();
                            p.run.stdin = None;
                        } else {
                            p.input.extend(data);
                            target = Some(fd);
                        }
                    }
                    if let Some(fd) = target {
                        flush_input(&mut procs, fd, &mut conn, &mut out)?;
                    }
                    continue;
                }
                Ok(Msg::CloseStdin { id }) => {
                    if let Some(p) = procs.values_mut().find(|p| p.run.id == id) {
                        // A terminal has no separate end of input; keep it open.
                        if !p.run.tty {
                            if p.input.is_empty() {
                                p.run.stdin = None;
                            } else {
                                p.close_stdin_when_drained = true;
                            }
                        }
                    }
                    continue;
                }
                Ok(Msg::Resize { id, rows, cols }) => {
                    if let Some(fd) = procs.values().find(|p| p.run.id == id && p.run.tty).and_then(|p| p.run.stdout.as_ref()) {
                        sys::resize_pty(fd.as_raw_fd(), rows, cols);
                    }
                    continue;
                }
                Ok(Msg::Kill { id, signal }) => {
                    signal_process(&procs, id, signal as libc::c_int);
                    continue; // no reply: the exit, if any, is reported as Exited
                }
                Ok(Msg::Remove { id }) => {
                    if !procs.values().any(|p| p.run.id == id) {
                        container::remove(paths, id, &mut trash);
                        image_mounts.removed(id);
                        if let Some(t) = trim.as_mut() { t.freed(std::time::Instant::now()); }
                    }
                    continue;
                }
                Ok(Msg::Publish(p)) => {
                    // In the VM: TCP from the Mac over the NAT network, or
                    // TCP and UDP from the bridges (host address 0.0.0.0).
                    let gateway = dhcp.as_ref().and_then(|d| d.lease.as_ref()).map(|l| l.gateway);
                    if !host_process && ((p.udp && p.host_ip != [0; 4]) || gateway.is_none()) {
                        Msg::Error("published ports are relayed on this platform").encode(&mut out);
                    } else {
                        let d = super::netlink::Dnat { udp: p.udp, host_ip: p.host_ip, host_port: p.host_port, to_ip: p.to_ip, to_port: p.to_port };
                        published.push((p.id.to_owned(), d));
                        let all = published.iter().map(|(_, d)| *d).collect::<Vec<_>>();
                        match if host_process { net::publish(&all) } else { net::publish_vm(&all, gateway.expect("checked")) } {
                            Ok(()) => Msg::Ack.encode(&mut out),
                            Err(e) => {
                                published.pop();
                                Msg::Error(&format!("publish {}:{}: {e}", p.host_port, p.to_port)).encode(&mut out)
                            }
                        }
                    }
                }
                Ok(Msg::Unpublish { id }) => {
                    let before = published.len();
                    published.retain(|(i, _)| i != id);
                    if published.len() != before {
                        let all = published.iter().map(|(_, d)| *d).collect::<Vec<_>>();
                        let gateway = dhcp.as_ref().and_then(|d| d.lease.as_ref()).map_or([0; 4], |l| l.gateway);
                        if let Err(e) = if host_process { net::publish(&all) } else { net::publish_vm(&all, gateway) } {
                            eprintln!("ctrs-init: unpublish {id}: {e}");
                        }
                    }
                    continue;
                }
                Ok(Msg::UsageQuery) => {
                    if usage.is_none() {
                        match super::usage_worker::UsageWorker::start(&paths.layers, &paths.containers, Path::new(container::VOLUMES)) {
                            Ok(worker) => usage = Some(worker),
                            Err(error) => {
                                eprintln!("ctrs-init: usage: {error}");
                                out.clear();
                                ctrs_proto::encode_usage(&mut out, &[ctrs_proto::USAGE_ERROR]);
                                conn.write_all(&out)?;
                            }
                        }
                    }
                    continue;
                }
                Ok(Msg::RemoveVolume { name }) => {
                    match container::remove_volume(container::VOLUMES, name, &mut trash) {
                        // The host hears of it when it is.
                        Ok(false) => continue,
                        Ok(true) => Msg::VolumeRemoved { name, error: None, left: "" }.encode(&mut out),
                        Err((why, left)) => Msg::VolumeRemoved { name, error: Some(&why.to_string()), left: &left }.encode(&mut out),
                    }
                }
                Ok(Msg::RemoveBridge { bridge }) => {
                    // Only ctrs's own bridges, never another interface.
                    if bridge != "ctrs0" && (super::netlink::is_ctrs_bridge(bridge) || bridge.starts_with("ctrs")) {
                        dns.forget_bridge(bridge);
                        bridges.remove(bridge);
                    }
                    continue;
                }
                Ok(Msg::Retain(keep)) => {
                    let running: Vec<&str> = procs.values().map(|p| p.run.id.as_str()).collect();
                    if !paths.handed_over {
                        container::retain(paths, keep, &running, &mut trash);
                    }
                    image_mounts.retain(|id| keep.iter().any(|k| k == id) || running.contains(&id));
                    if let Some(t) = trim.as_mut() { t.freed(std::time::Instant::now()); }
                    continue;
                }
                Ok(Msg::RetainLayers(keep)) => {
                    if !paths.handed_over {
                        layers::retain(&paths.layers, keep.iter());
                    }
                    if let Some(t) = trim.as_mut() { t.freed(std::time::Instant::now()); }
                    continue;
                }
                Ok(Msg::SetTime(ns)) => {
                    // A host process shares the host's clock; only the VM needs
                    // telling. The host sends it again every minute and after
                    // the Mac wakes: stepped only when off by more than a
                    // quarter second, so the clock is not nudged back and forth.
                    if !host_process && clock_off(ns) {
                        let ts = libc::timespec { tv_sec: (ns / 1_000_000_000) as _, tv_nsec: (ns % 1_000_000_000) as _ };
                        // SAFETY: `ts` is a valid timespec.
                        unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) };
                    }
                    continue;
                }
                Ok(Msg::Update { id, limits }) => match running_cgroup(&procs, id) {
                    Some(cg) => match super::cgroup::apply_limits(&cg, &limits) {
                        Ok(()) => Msg::Ack.encode(&mut out),
                        Err(e) => Msg::Error(&format!("update: {e}")).encode(&mut out),
                    },
                    None => Msg::Error(&format!("container {id} is not running")).encode(&mut out),
                },
                Ok(Msg::Keep { id }) => match procs.values_mut().find(|p| p.run.id == id && p.runs()) {
                    Some(p) => {
                        container::keep(&mut p.run);
                        Msg::Ack.encode(&mut out);
                    }
                    None => Msg::Error(&format!("container {id} is not running")).encode(&mut out),
                },
                Ok(Msg::Freeze { id, frozen }) => match running_cgroup(&procs, id) {
                    Some(cg) => match super::cgroup::freeze(&cg, frozen) {
                        Ok(()) => Msg::Ack.encode(&mut out),
                        Err(e) => Msg::Error(&format!("freeze: {e}")).encode(&mut out),
                    },
                    None => Msg::Error(&format!("container {id} is not running")).encode(&mut out),
                },
                Ok(Msg::StatsQuery { id }) => match running_pid(&procs, id).zip(running_cgroup(&procs, id)) {
                    Some((pid, cg)) => match super::cgroup::stats(&cg, pid) {
                        Ok(s) => Msg::ContainerStats(s).encode(&mut out),
                        Err(e) => Msg::Error(&format!("stats: {e}")).encode(&mut out),
                    },
                    None => Msg::Error(&format!("container {id} is not running")).encode(&mut out),
                },
                Ok(Msg::TopQuery { id, ps_args }) => match running_cgroup(&procs, id) {
                    Some(cg) => {
                        let args: Vec<&str> = ps_args.map_or_else(|| vec!["-ef"], |a| a.iter().collect());
                        match super::ps::docker_top(&super::cgroup::processes(&cg), &args) {
                            Ok(lines) => ctrs_proto::encode_top(&mut out, &lines[usize::from(ps_args.is_none())..]),
                            Err(e) => Msg::Error(&e).encode(&mut out),
                        }
                    }
                    None => Msg::Error(&format!("container {id} is not running")).encode(&mut out),
                },
                Ok(Msg::ListenQuery { id }) => match running_pid(&procs, id) {
                    Some(pid) => ctrs_proto::encode_listening(&mut out, &net::listening(pid)),
                    None => Msg::Error(&format!("container {id} is not running")).encode(&mut out),
                },
                Ok(Msg::NetAttach { id, ifname, net: n }) => match running_pid(&procs, id) {
                    Some(pid) => match net::attach_extra(&mut bridges, id, pid, ifname, &n).and_then(|host_if| net::extra_dns(&mut dns, pid, &n).map(|()| host_if)) {
                        Ok(host_if) => {
                            if let Some(p) = procs.get_mut(&pid) {
                                p.run.dns_entries.push((n.bridge.to_owned(), n.ip));
                                p.run.hosts.join(&n);
                                if let Some(Err(e)) = p.run.late_dns.take().map(|late| late.joined(&mut dns, pid, n.ip)) {
                                    eprintln!("ctrs-init: the names on the first network that {id} was connected to: {e}");
                                }
                                p.run.veths.push(host_if);
                            }
                            Msg::Ack.encode(&mut out)
                        }
                        Err(e) => Msg::Error(&e.to_string()).encode(&mut out),
                    },
                    None => Msg::Error(&format!("container {id} is not running")).encode(&mut out),
                },
                Ok(Msg::Names { bridge, ip, names, id }) => {
                    if id.is_empty() || has_address(&procs, id, bridge, ip) {
                        dns.rename(bridge, &names.iter().collect::<Vec<_>>(), ip);
                    }
                    Msg::Ack.encode(&mut out)
                }
                Ok(Msg::HostsAddress { id, name, ip }) => {
                    if let Some(p) = running_pid(&procs, id).and_then(|pid| procs.get_mut(&pid)) {
                        p.run.hosts.readdress(name, ip);
                    }
                    Msg::Ack.encode(&mut out)
                }
                Ok(Msg::UplinkQuery) => match super::netlink::default_v4_route().and_then(|(index, gateway)| super::netlink::primary_v4_addr(index).map(|ip| (ip, gateway))) {
                    // The live answer: survives a vmnet re-lease without a
                    // VM restart. The boot-time lease is the fallback for a
                    // route that is not there yet (before DHCP finishes).
                    Ok((ip, gateway)) => Msg::Uplink { ip, gateway }.encode(&mut out),
                    Err(_) => match dhcp.as_ref().and_then(|d| d.lease.as_ref()) {
                        Some(l) => Msg::Uplink { ip: l.ip, gateway: l.gateway }.encode(&mut out),
                        None => Msg::Error("no uplink lease").encode(&mut out),
                    },
                },
                Ok(Msg::Route { dst, prefix, via, add }) => match net::route(dst, prefix, via, add) {
                    Ok(()) => Msg::Ack.encode(&mut out),
                    Err(e) => Msg::Error(&format!("route: {e}")).encode(&mut out),
                },
                Ok(Msg::NetDetach { id, ifname, bridge, ip }) => match running_pid(&procs, id) {
                    Some(pid) => {
                        let num: u32 = ifname.strip_prefix("eth").and_then(|v| v.parse().ok()).unwrap_or(1);
                        dns.unregister(bridge, ip);
                        dns.leave(pid, bridge);
                        let mut host_if = ctrs_proto::extra_veth(id, num);
                        if let Some(p) = procs.get_mut(&pid) {
                            // The first network's is numbered by the start.
                            if num == 0 && let Some(first) = p.run.veths.iter().find(|v| v.starts_with("kv")) {
                                host_if.clone_from(first);
                            }
                            p.run.dns_entries.retain(|(b, a)| !(b == bridge && *a == ip));
                            p.run.veths.retain(|v| *v != host_if);
                            p.run.hosts.leave(bridge);
                            if let Some(late) = &mut p.run.late_dns {
                                late.left(bridge);
                            }
                        }
                        match net::detach(&host_if) {
                            Ok(()) => Msg::Ack.encode(&mut out),
                            Err(e) => Msg::Error(&format!("disconnect: {e}")).encode(&mut out),
                        }
                    }
                    None => Msg::Error(&format!("container {id} is not running")).encode(&mut out),
                },
                Ok(other) => Msg::Error(&format!("unexpected {other:?}")).encode(&mut out),
                Err(e) => Msg::Error(&format!("bad frame: {e:?}")).encode(&mut out),
            }
            // The command lines of `docker top` have no limit of their own,
            // and a reply the host does not accept ends the connection.
            if out.len() > ctrs_proto::MAX_FRAME {
                let why = format!("the answer is too long: {} bytes", out.len());
                out.clear();
                Msg::Error(&why).encode(&mut out);
            }
            // `out` holds this frame's reply. With installs outstanding it
            // queues behind them so the host's FIFO reply matching holds;
            // the drain then writes whatever the front allows.
            if outbox.is_empty() {
                conn.write_all(&out)?;
            } else {
                outbox.push_back(OutItem::Ready(out.clone()));
            }
            drain_outbox(&mut conn, &mut out, &mut outbox, &mut done_jobs)?;
            // A long one is rare: its room is not kept.
            for kept in [&mut frame, &mut out] {
                kept.shrink_to(ctrs_proto::OLD_MAX_FRAME);
            }
        }
    }
}

/// A PSI trigger: readable (POLLPRI) when tasks stall on memory for 50 ms
/// within any 500 ms window. None if the kernel has no PSI.
/// Runs the DHCP client alone until it has a lease or `max` passes.
fn wait_for_lease(dhcp: &mut Option<Dhcp>, max: std::time::Duration) {
    let Some(d) = dhcp.as_mut() else { return };
    let deadline = std::time::Instant::now() + max;
    while d.lease.is_none() {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            eprintln!("ctrs-init: no DHCP lease yet; starting the container without waiting longer");
            return;
        }
        let mut pfd = libc::pollfd { fd: d.fd(), events: libc::POLLIN, revents: 0 };
        let wait = (d.timeout_ms().max(0) as u128).min(left.as_millis()) as libc::c_int;
        // SAFETY: one valid pollfd.
        unsafe { libc::poll(&mut pfd, 1, wait.max(1)) };
        if pfd.revents != 0 {
            let _ = d.on_readable();
        }
        let _ = d.on_timer();
    }
}

fn memory_pressure_trigger() -> Option<std::fs::File> {
    let mut f = std::fs::OpenOptions::new().read(true).write(true).open("/proc/pressure/memory").ok()?;
    f.write_all(b"some 50000 500000\0").ok()?;
    Some(f)
}

/// Whether the container `id` runs and has `ip` on `bridge`. One that ended
/// may have left the address to another before a message about it came.
fn has_address(procs: &HashMap<libc::pid_t, Proc>, id: &str, bridge: &str, ip: [u8; 4]) -> bool {
    running_pid(procs, id).and_then(|pid| procs.get(&pid)).is_some_and(|p| p.run.dns_entries.iter().any(|(b, a)| b == bridge && *a == ip))
}

/// A running container's init (not an exec).
fn running_pid(procs: &HashMap<libc::pid_t, Proc>, id: &str) -> Option<libc::pid_t> {
    procs.iter().find(|(_, p)| p.run.id == id && p.runs()).map(|(pid, _)| *pid)
}

/// Signals the container or exec `id`, unless it was reaped: its entry stays
/// until its exit is reported, which slow output holds up, while its PID may
/// already be another process's (on a Linux host, one that is not ctrs's).
/// An exec is killed with what it started, unless that has left its session:
/// `sh -c 'curl … | grep …'` of a health check that timed out left the rest
/// running in the container, and the next one more of them.
fn signal_process(procs: &HashMap<libc::pid_t, Proc>, id: &str, signal: libc::c_int) {
    if let Some(p) = procs.values().find(|p| p.run.id == id && p.exited.is_none()) {
        // SAFETY: signalling a child we started and have not reaped, or the
        // group it leads since its setsid.
        unsafe {
            if signal != libc::SIGKILL || p.run.container.is_none() || libc::kill(-p.run.pid, signal) != 0 {
                libc::kill(p.run.pid, signal);
            }
        }
    }
}

/// The cgroup of a running container: ctrs's own, or under its `--cgroup-parent`.
fn running_cgroup(procs: &HashMap<libc::pid_t, Proc>, id: &str) -> Option<std::path::PathBuf> {
    procs.values().find(|p| p.run.id == id && p.runs()).and_then(|p| container::cgroup(&p.run)).map(std::path::Path::to_path_buf)
}

fn new_proc(run: Process, received_ns: u64) -> Proc {
    Proc { run, received_ns, cloned_ns: received_ns, exited: None, input: VecDeque::new(), close_stdin_when_drained: false, tty_hup: None, bulk: None, reaped_sent: false, owed: None }
}

/// Tells the host of each start that has come to its end: the program runs,
/// or could not, and then nothing of it is left. One that is still under way
/// is looked at again when its child has something to say. The host has had
/// an `Ack` for it, so this is no reply and may come at any time.
fn tell_starts(procs: &mut HashMap<libc::pid_t, Proc>, dns: &mut super::dns::Dns, conn: &mut File, out: &mut Vec<u8>) -> io::Result<()> {
    let told: Vec<_> = procs.iter_mut().filter_map(|(key, p)| Some((*key, container::begun(&mut p.run)?))).collect();
    for (key, begun) in told {
        out.clear();
        match begun {
            Ok(()) => {
                let p = procs.get_mut(&key).expect("just listed");
                // It can have ended before its beginning was noticed.
                p.cloned_ns = p.exited.map_or_else(sys::boottime_ns, |(_, at)| at);
                Msg::Started { id: &p.run.id, pid: p.run.pid as u32 }.encode(out);
                p.bulk = bulk_connect(&p.run.id);
            }
            Err(why) => {
                let p = procs.remove(&key).expect("just listed");
                let error = container::start_error(&p.run, why);
                container::undo_start(&p.run, p.exited.is_some());
                for (bridge, ip) in &p.run.dns_entries {
                    dns.unregister(bridge, *ip);
                }
                if p.run.container.is_none() && p.exited.is_none() {
                    dns.drop_container(p.run.pid);
                }
                Msg::NotStarted { id: &p.run.id, error: &error }.encode(out);
            }
        }
        conn.write_all(out)?;
    }
    Ok(())
}

/// Waits for the start of the container `id`, if one is under way, as long as
/// the host waits for one.
fn await_start(id: &str, procs: &mut HashMap<libc::pid_t, Proc>, dns: &mut super::dns::Dns, conn: &mut File, out: &mut Vec<u8>) -> io::Result<()> {
    let end = std::time::Instant::now() + container::START_WAIT;
    while let Some(fd) = procs.values().find(|p| p.run.id == id).and_then(|p| p.run.starting.as_ref()).map(container::Starting::fd) {
        let left = end.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            break;
        }
        sys::wait_ready(fd, left);
        tell_starts(procs, dns, conn, out)?;
    }
    Ok(())
}

/// Writes as much pending input as the process will take without blocking,
/// and tells the host how much, so it can send that much more.
fn flush_input(procs: &mut HashMap<libc::pid_t, Proc>, fd: RawFd, conn: &mut File, out: &mut Vec<u8>) -> io::Result<()> {
    let Some(p) = procs.values_mut().find(|p| p.run.stdin.as_ref().is_some_and(|f| f.as_raw_fd() == fd)) else { return Ok(()) };
    let mut consumed = 0usize;
    while !p.input.is_empty() {
        let (front, _) = p.input.as_slices();
        // SAFETY: writing from a buffer we own to a non-blocking descriptor we own.
        let n = unsafe { libc::write(fd, front.as_ptr().cast(), front.len()) };
        if n > 0 {
            p.input.drain(..n as usize);
            consumed += n as usize;
        } else {
            if io::Error::last_os_error().raw_os_error() != Some(libc::EAGAIN) {
                // The reader is gone.
                p.input.clear();
                p.run.stdin = None;
            }
            break;
        }
    }
    if p.input.is_empty() && p.close_stdin_when_drained {
        p.run.stdin = None;
    }
    if consumed > 0 {
        out.clear();
        Msg::InputConsumed { id: &p.run.id, bytes: consumed as u32 }.encode(out);
        conn.write_all(out)?;
    }
    Ok(())
}

fn held_kib(paths: &Paths, agent_rss_kib: u64, memory: &memory::Snapshot) -> u64 {
    if std::process::id() == 1 {
        return match memory.target_used_kib() {
            Ok(used) => used,
            Err(error) => {
                eprintln!("ctrs-init: {error}; falling back to root cgroup memory accounting");
                super::cgroup::held(std::path::Path::new("/sys/fs/cgroup")).unwrap_or(0) >> 10
            }
        };
    }
    match super::cgroup::held(&paths.cgroup) {
        Some(b) => (b >> 10) + agent_rss_kib,
        None => 0,
    }
}

fn self_rss_kib() -> u64 {
    let mut buf = [0u8; 128];
    let n = std::fs::File::open("/proc/self/statm").and_then(|mut f| f.read(&mut buf)).unwrap_or(0);
    let pages: u64 = std::str::from_utf8(&buf[..n]).ok().and_then(|s| s.split_whitespace().nth(1)?.parse().ok()).unwrap_or(0);
    // SAFETY: sysconf takes no pointers.
    pages * unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64 / 1024
}

/// The guest's wall clock in Unix nanoseconds: what stamps a chunk of output
/// (the host's clock reads to 1 us on macOS), and what `clock_off` compares.
fn wall_clock_ns() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64)
}

/// Whether the guest's clock is more than a quarter second from `ns`
/// (Unix nanoseconds, the host's time).
fn clock_off(ns: u64) -> bool {
    let now = wall_clock_ns();
    off_by_more(now, ns, 250_000_000)
}

fn off_by_more(a: u64, b: u64, limit: u64) -> bool {
    a.abs_diff(b) > limit
}

/// Reads one frame into `buf`. Returns false on a clean end of stream.
fn read_frame(conn: &mut File, buf: &mut Vec<u8>) -> io::Result<bool> {
    buf.resize(4, 0);
    if let Err(e) = conn.read_exact(&mut buf[..4]) {
        return if e.kind() == io::ErrorKind::UnexpectedEof { Ok(false) } else { Err(e) };
    }
    let len = ctrs_proto::frame_len(buf[..4].try_into().expect("4 bytes"))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e:?}")))?;
    buf.resize(len, 0);
    conn.read_exact(&mut buf[4..])?;
    Ok(true)
}

fn owner(procs: &HashMap<libc::pid_t, Proc>, fd: RawFd) -> Option<(libc::pid_t, Stream)> {
    procs.iter().find_map(|(pid, p)| {
        if p.run.stdout.as_ref().is_some_and(|f| f.as_raw_fd() == fd) {
            Some((*pid, Stream::Stdout))
        } else if p.run.stderr.as_ref().is_some_and(|f| f.as_raw_fd() == fd) {
            Some((*pid, Stream::Stderr))
        } else {
            None
        }
    })
}

/// Blocks SIGCHLD and returns a signalfd that becomes readable when a child exits.
fn child_signals() -> io::Result<OwnedFd> {
    // SAFETY: sigset manipulation on a local set, then plain syscalls.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGCHLD);
        sys::check(libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) as _, "sigprocmask")?;
        let fd = sys::check(libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK) as _, "signalfd")?;
        Ok(OwnedFd::from_raw_fd(fd as RawFd))
    }
}

/// Linux host: every process still running is killed and reaped (a few
/// seconds at most), and each container torn down: mounts, cgroup, and the
/// writable layer of a `--rm` one. Veths go with their network namespaces.
fn stop_containers(procs: &mut HashMap<libc::pid_t, Proc>) {
    for p in procs.values().filter(|p| p.exited.is_none()) {
        // SAFETY: signalling a child we started and have not reaped.
        unsafe { libc::kill(p.run.pid, libc::SIGKILL) };
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let _ = reap(procs, None);
        if procs.values().all(|p| p.exited.is_some()) || std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    for p in procs.values() {
        container::teardown(&p.run, false, |base| {
            let _ = std::fs::remove_dir_all(base);
        });
    }
    procs.clear();
}

/// The read end of a pipe written to on SIGTERM and SIGINT. A handler, not
/// a blocked signal read from a signalfd: a blocked mask would be inherited
/// by every container process, and a caught signal is reset by exec.
fn term_signals() -> io::Result<OwnedFd> {
    let mut fds = [0; 2];
    // SAFETY: plain pipe2 and sigaction; the handler only calls write(2),
    // which is async-signal-safe, on a descriptor that is never closed.
    unsafe {
        sys::check(libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) as _, "pipe")?;
        TERM_PIPE.store(fds[1], std::sync::atomic::Ordering::SeqCst);
        AGENT_PID.store(libc::getpid(), std::sync::atomic::Ordering::SeqCst);
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_term as *const () as usize;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        for sig in [libc::SIGTERM, libc::SIGINT] {
            sys::check(libc::sigaction(sig, &sa, std::ptr::null_mut()) as _, "sigaction")?;
        }
        Ok(OwnedFd::from_raw_fd(fds[0]))
    }
}

static TERM_PIPE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
static AGENT_PID: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

extern "C" fn on_term(_: libc::c_int) {
    // A container's process, between its clone and its exec, still has
    // this handler (and the pipe): a signal meant for it must not stop the
    // agent.
    // SAFETY: getpid and write(2) are async-signal-safe.
    unsafe {
        if libc::getpid() == AGENT_PID.load(std::sync::atomic::Ordering::SeqCst) {
            libc::write(TERM_PIPE.load(std::sync::atomic::Ordering::SeqCst), b"t".as_ptr().cast(), 1);
        }
    }
}

fn drain_signals(fd: &OwnedFd) {
    let mut info = [0u8; 128 * 8];
    // SAFETY: reading into a local buffer from a non-blocking signalfd.
    while unsafe { libc::read(fd.as_raw_fd(), info.as_mut_ptr().cast(), info.len()) } > 0 {}
}

/// Notes the exit of every child that has ended, and returns their numbers.
/// The kernel may give such a number to the next process, while the entry of
/// the one that had it waits for its output to be read: it moves to a key that
/// no process has, or the next one's exit would be told as its own, and the
/// next container or exec would take its place in the map.
pub(super) fn reap(procs: &mut HashMap<libc::pid_t, Proc>, mut usage: Option<&mut super::usage_worker::UsageWorker>) -> Vec<libc::pid_t> {
    let mut reaped = Vec::new();
    loop {
        let mut status = 0;
        // SAFETY: plain waitpid on any child.
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid <= 0 {
            return reaped;
        }
        super::net::forget_container(pid);
        reaped.push(pid);
        if let Some(worker) = usage.as_deref_mut().filter(|worker| worker.pid() == pid) {
            worker.reaped(status);
            continue;
        }
        let code = if libc::WIFEXITED(status) {
            libc::WEXITSTATUS(status)
        } else if libc::WIFSIGNALED(status) {
            128 + libc::WTERMSIG(status)
        } else {
            continue;
        };
        if let Some(mut p) = procs.remove(&pid) {
            container::kill_others(&p.run);
            p.exited = Some((code, sys::boottime_ns()));
            // Nobody opens a hung-up terminal again to go on with this output.
            p.tty_hup = None;
            // Nobody will read input any more.
            p.input.clear();
            p.run.stdin = None;
            let key = procs.keys().copied().fold(0, libc::pid_t::min) - 1;
            procs.insert(key, p);
        }
    }
}

#[cfg(test)]
mod bulk_tests {
    use super::{BULK_HIGH, BulkConn, bulk_flush};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    /// #134: a host that always reads a little less than is written never
    /// lets the buffer drain. What it has taken goes anyway, so the buffer
    /// stays near `BULK_HIGH` instead of holding all the output.
    #[test]
    fn a_host_that_never_catches_up_leaves_the_buffer_bounded() {
        let mut fds = [0; 2];
        // SAFETY: socketpair writes two new descriptors into `fds`, owned at once below.
        let made = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) };
        assert_eq!(made, 0, "socketpair: {}", std::io::Error::last_os_error());
        // SAFETY: fds[0] is a fresh descriptor owned by nothing else.
        let ours = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: fds[1] is a fresh descriptor owned by nothing else.
        let host = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        let mut b = BulkConn { fd: ours, pending: Vec::new(), pos: 0, closing: false };
        let chunk = vec![1u8; 64 << 10];
        let mut sink = vec![0u8; 32 << 10];
        let (mut read, mut most) = (0, 0);
        while read < 64 << 20 {
            // The agent reads a process's pipes only while no more than
            // BULK_HIGH waits to be sent.
            if b.pending.len() - b.pos <= BULK_HIGH {
                b.pending.extend_from_slice(&chunk);
            }
            bulk_flush(&mut b).unwrap();
            most = most.max(b.pending.len());
            // SAFETY: reading into a buffer we own from a descriptor we own.
            let n = unsafe { libc::recv(host.as_raw_fd(), sink.as_mut_ptr().cast(), sink.len(), libc::MSG_DONTWAIT) };
            read += n.max(0) as usize;
        }
        assert!(b.pos < b.pending.len(), "the host never caught up");
        assert!(most <= 2 * BULK_HIGH + chunk.len(), "the buffer held {most} bytes");
    }
}

#[cfg(test)]
mod signal_tests {
    use super::{BulkConn, Process, new_proc, signal_process};
    use std::collections::HashMap;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::ExitStatusExt;

    /// An exec whose output nobody had read yet was reported with the exit
    /// code of whichever process got its number next, and one that was still
    /// to be reported when a new exec got the number never was.
    #[test]
    fn a_reused_process_number_leaves_the_exit_that_is_not_reported_yet() {
        // In a process of its own, as `reap` takes every child there is.
        // SAFETY: the child runs the checks and exits.
        let test = unsafe { libc::fork() };
        if test == 0 {
            let checked = std::panic::catch_unwind(|| {
                let exits = |code: i32| {
                    // SAFETY: the child only exits; it stays for `reap`.
                    unsafe {
                        let mut info: libc::siginfo_t = std::mem::zeroed();
                        let pid = libc::fork();
                        if pid == 0 {
                            libc::_exit(code);
                        }
                        assert_eq!(libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT), 0);
                        pid
                    }
                };
                let first = exits(7);
                let mut procs = HashMap::from([(first, new_proc(Process::bare("first", first), 0))]);
                assert_eq!(super::reap(&mut procs, None), [first]);
                // The number is free, and so is its place.
                assert!(procs.insert(first, new_proc(Process::bare("next", first), 0)).is_none(), "the first one's entry was replaced");
                let mut next = procs.remove(&first).unwrap();
                let second = exits(3);
                next.run.pid = second;
                procs.insert(second, next);
                super::reap(&mut procs, None);
                let mut codes: Vec<_> = procs.values().map(|p| (p.run.id.as_str(), p.exited.map(|(code, _)| code))).collect();
                codes.sort();
                assert_eq!(codes, [("first", Some(7)), ("next", Some(3))]);
            });
            // SAFETY: ends the forked process with the checks' result.
            unsafe { libc::_exit(i32::from(checked.is_err())) }
        }
        let mut status = 0;
        // SAFETY: waits for this test's own child.
        assert_eq!(unsafe { libc::waitpid(test, &mut status, 0) }, test);
        assert_eq!(status, 0, "the checks failed");
    }

    /// A container that ended before its new names came may have left its
    /// address to another, which would answer to them.
    #[test]
    fn new_names_are_for_the_container_that_still_has_the_address() {
        let ip = [10, 5, 0, 2];
        let with = |id: &str, pid| {
            let mut p = new_proc(Process::bare(id, pid), 0);
            p.run.dns_entries.push(("ctrs1".into(), ip));
            p
        };
        let mut procs = HashMap::from([(7, with("first", 7))]);
        assert!(super::has_address(&procs, "first", "ctrs1", ip));
        assert!(!super::has_address(&procs, "first", "ctrs2", ip) && !super::has_address(&procs, "first", "ctrs1", [10, 5, 0, 3]));
        procs.get_mut(&7).unwrap().exited = Some((0, 1));
        procs.insert(8, with("second", 8));
        assert!(!super::has_address(&procs, "first", "ctrs1", ip) && super::has_address(&procs, "second", "ctrs1", ip));
    }

    /// CTRS-260: a reaped process keeps its entry while a reader that does
    /// not read holds up its exit report, and the kernel may give its PID to
    /// another process meanwhile. A kill then signals nothing.
    #[test]
    fn a_reaped_process_whose_exit_waits_behind_output_is_not_signalled() {
        let mut other = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let pid = other.id() as libc::pid_t;
        let (ours, _unread) = UnixStream::pair().unwrap();
        let mut p = new_proc(Process::bare("web", pid), 0);
        p.bulk = Some(BulkConn { fd: OwnedFd::from(ours), pending: vec![0; 1 << 20], pos: 0, closing: true });
        p.exited = Some((0, 1));
        let mut procs = HashMap::from([(pid, p)]);
        signal_process(&procs, "web", libc::SIGKILL);
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(other.try_wait().unwrap().is_none(), "the process that has the PID now was killed");

        // The same process not reaped yet gets the signal.
        procs.get_mut(&pid).unwrap().exited = None;
        signal_process(&procs, "web", libc::SIGKILL);
        assert_eq!(other.wait().unwrap().signal(), Some(libc::SIGKILL));
    }
}

#[cfg(test)]
mod install_tests {
    use super::{layers, start_install};
    use std::path::Path;
    use std::time::{Duration, Instant};

    /// An agent forked from the test, so that it has one thread as the real
    /// one does: it starts the install of `job`, stops the child that unpacks
    /// it, writes that child's pid to `child` in the store and waits.
    fn agent_with_a_stopped_install(root: &Path, job: &layers::InstallJob) -> libc::pid_t {
        // SAFETY: the child only starts the install, writes a file and waits.
        let agent = unsafe { libc::fork() };
        if agent == 0 {
            let started = start_install(root, job).inspect(|(_, pid)| {
                // SAFETY: signalling the child just started.
                unsafe { libc::kill(*pid, libc::SIGSTOP) };
            });
            let said = started.as_ref().map_or_else(|e| e.to_string(), |(_, pid)| format!("{pid}\n"));
            let _ = std::fs::write(root.join("child"), said);
            loop {
                std::thread::sleep(Duration::from_secs(60));
            }
        }
        assert!(agent > 0, "fork: {}", std::io::Error::last_os_error());
        agent
    }

    fn ended(pid: libc::pid_t) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |s| s.rsplit_once(") ").is_some_and(|(_, rest)| rest.starts_with('Z')))
    }

    /// An agent killed while a layer unpacks takes the unpack with it. The
    /// child once went on in the store that the next agent had cleared, and
    /// installed what it had left to unpack as the whole layer.
    #[test]
    fn an_install_ends_with_its_agent() {
        let digest = format!("sha256:{}", "1".repeat(64));
        let root = std::env::temp_dir().join(format!("ctrs-install-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let blob = root.join("blob");
        let mut b = tar::Builder::new(std::fs::File::create(&blob).unwrap());
        for i in 0..100 {
            let mut h = tar::Header::new_gnu();
            h.set_size(1);
            h.set_mode(0o644);
            // SAFETY: these getters have no preconditions.
            let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
            h.set_uid(u64::from(uid));
            h.set_gid(u64::from(gid));
            b.append_data(&mut h, format!("f{i}"), &b"x"[..]).unwrap();
        }
        drop(b.into_inner().unwrap());
        let job = layers::InstallJob {
            seq: 0,
            digest: digest.clone(),
            media_type: "application/vnd.oci.image.layer.v1.tar".into(),
            size: std::fs::metadata(&blob).unwrap().len(),
            blob: layers::Blob::Shared(blob),
            started: Instant::now(),
        };
        let agent = agent_with_a_stopped_install(&root, &job);
        let start = Instant::now();
        let child: libc::pid_t = loop {
            let said = std::fs::read_to_string(root.join("child")).unwrap_or_default();
            if said.ends_with('\n') {
                break said.trim().parse().unwrap();
            }
            assert!(start.elapsed() < Duration::from_secs(10), "no install started: {said}");
            std::thread::sleep(Duration::from_millis(5));
        };
        // SAFETY: signalling and reaping the agent forked above, then letting its child go on.
        unsafe {
            libc::kill(agent, libc::SIGKILL);
            libc::waitpid(agent, std::ptr::null_mut(), 0);
            libc::kill(child, libc::SIGCONT);
        }
        let start = Instant::now();
        while !ended(child) {
            assert!(start.elapsed() < Duration::from_secs(10), "the install went on");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!layers::present(&root, &digest), "an install went on after its agent and put its layer in the store");
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[cfg(test)]
mod clock_tests {
    use super::off_by_more;

    #[test]
    fn steps_only_when_the_clock_is_off() {
        let now = 1_792_800_000_000_000_000;
        assert!(!off_by_more(now, now, 250_000_000));
        assert!(!off_by_more(now, now + 200_000_000, 250_000_000));
        assert!(!off_by_more(now + 200_000_000, now, 250_000_000));
        // An hour behind, after the Mac slept.
        assert!(off_by_more(now - 3_600_000_000_000, now, 250_000_000));
        assert!(off_by_more(now + 300_000_000, now, 250_000_000));
    }
}

