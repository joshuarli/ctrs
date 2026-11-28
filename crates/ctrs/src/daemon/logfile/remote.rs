//! The `syslog`, `gelf` and `fluentd` log drivers: each container's output
//! goes to the destination its `--log-opt`s name, from this daemon, as
//! dockerd sends it from its host, while the local copy stays readable
//! (Docker's dual logging). A sink connects when the container starts, so
//! an unreachable TCP destination fails the start as it does on Docker,
//! and writes from its own thread: a slow destination never holds up the
//! output of other containers.

use std::io::{self, Write};
use std::net::{TcpStream, ToSocketAddrs, UdpSocket};
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use ctrs_proto::Stream;

use super::{LogConfig, LogContext, Record};

/// Records a sink holds for a destination that is slower than the
/// container: beyond this many lines, or the driver's buffer limit in
/// bytes, new ones are dropped.
const QUEUE: usize = 4096;
/// The buffer limit when the options set none: fluentd's default.
const BUFFER: usize = 1 << 20;
/// The longest one write may take before the record is given up.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a closing sink keeps sending what is still queued.
const DRAIN: Duration = Duration::from_secs(2);
/// go-gelf's UDP chunk size, its 12-byte header included.
const GELF_CHUNK: usize = 1420;
const GELF_MAX_CHUNKS: usize = 128;

/// Where a driver sends to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Address {
    Udp(String),
    Tcp(String),
    /// A stream socket on this daemon's host.
    Unix(PathBuf),
    /// A datagram socket on this daemon's host.
    Unixgram(PathBuf),
    /// The host's own syslog socket, as `syslog` with no address finds it.
    LocalSyslog,
}

/// Go's text for an OS error (`connection refused`), for messages that
/// match Docker's.
fn go_error(e: &io::Error) -> String {
    let text = e.to_string();
    let text = text.split(" (os error").next().unwrap_or(&text);
    let mut c = text.chars();
    c.next().map(|f| f.to_lowercase().chain(c).collect()).unwrap_or_default()
}

/// A URL's scheme and the rest, as Go's `url.Parse` splits the forms these
/// drivers take.
fn split_url(address: &str) -> (&str, &str) {
    address.split_once("://").unwrap_or(("", address))
}

/// `host:port`, with `port` when none is given.
fn host_port(rest: &str, port: u16) -> String {
    let host = rest.split('/').next().unwrap_or("");
    let bracketed = host.starts_with('[');
    let has_port = if bracketed { host.contains("]:") } else { host.contains(':') };
    if has_port { host.to_owned() } else { format!("{host}:{port}") }
}

/// A socket path that must exist now, as Docker stats it at create.
fn existing(path: &str) -> Result<PathBuf, String> {
    std::fs::metadata(path).map_err(|e| format!("stat {path}: {}", go_error(&e)))?;
    Ok(PathBuf::from(path))
}

/// `syslog-address`: `udp://`, `tcp://`, `unix://` or `unixgram://`, or
/// none for the host's syslog.
pub fn syslog_address(address: &str) -> Result<Address, String> {
    if address.is_empty() {
        return Ok(Address::LocalSyslog);
    }
    match split_url(address) {
        ("unix", path) => Ok(Address::Unix(existing(path)?)),
        ("unixgram", path) => Ok(Address::Unixgram(existing(path)?)),
        ("udp", rest) => Ok(Address::Udp(host_port(rest, 514))),
        ("tcp", rest) => Ok(Address::Tcp(host_port(rest, 514))),
        ("tcp+tls", _) => Err("syslog over tcp+tls is not supported: ctrs has no TLS client for log drivers".into()),
        (scheme, _) => Err(format!("unsupported scheme: '{scheme}'")),
    }
}

/// `gelf-address`: `udp://host:port` or `tcp://host:port`.
pub fn gelf_address(address: &str) -> Result<Address, String> {
    let (scheme, rest) = split_url(address);
    let host = rest.split('/').next().unwrap_or("");
    if address.is_empty() {
        return Err("gelf-address is a required parameter".into());
    }
    if !matches!(scheme, "udp" | "tcp") {
        return Err("gelf: endpoint needs to be TCP or UDP".into());
    }
    if !host.rsplit_once(':').is_some_and(|(h, p)| !h.is_empty() && p.parse::<u16>().is_ok()) {
        return Err("gelf: please provide gelf-address as proto://host:port".into());
    }
    Ok(if scheme == "udp" { Address::Udp(host.to_owned()) } else { Address::Tcp(host.to_owned()) })
}

/// `fluentd-address`: `host:port`, `tcp://host:port` or `unix:///path`;
/// `localhost:24224` when none is given.
pub fn fluentd_address(address: &str) -> Result<Address, String> {
    if address.is_empty() {
        return Ok(Address::Tcp("localhost:24224".into()));
    }
    match split_url(address) {
        ("unix", path) => Ok(Address::Unix(PathBuf::from(path))),
        ("" | "tcp", rest) => Ok(Address::Tcp(host_port(rest, 24224))),
        ("tls", _) => Err("fluentd over tls is not supported: ctrs has no TLS client for log drivers".into()),
        (scheme, _) => Err(format!("{scheme}: unsupported protocol")),
    }
}

/// An open connection to a destination.
enum Conn {
    Udp(UdpSocket),
    Tcp(TcpStream),
    Unix(UnixStream),
    Unixgram(UnixDatagram),
}

impl Conn {
    /// Dials as Go's `net.Dial` does, with its error text; writes on a
    /// stream give up after `write_timeout`.
    fn dial(address: &Address, write_timeout: Duration) -> Result<Conn, String> {
        let dial_err = |proto: &str, addr: &str, e: io::Error| format!("dial {proto} {addr}: connect: {}", go_error(&e));
        match address {
            Address::Udp(a) => {
                let target = a.to_socket_addrs().map_err(|e| format!("dial udp {a}: {}", go_error(&e)))?.next().ok_or_else(|| format!("dial udp {a}: no address"))?;
                let local = if target.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
                let s = UdpSocket::bind(local).map_err(|e| dial_err("udp", a, e))?;
                s.connect(target).map_err(|e| dial_err("udp", a, e))?;
                Ok(Conn::Udp(s))
            }
            Address::Tcp(a) => {
                let mut last = format!("dial tcp {a}: no address");
                for target in a.to_socket_addrs().map_err(|e| format!("dial tcp {a}: {}", go_error(&e)))? {
                    match TcpStream::connect_timeout(&target, WRITE_TIMEOUT) {
                        Ok(s) => {
                            s.set_write_timeout(Some(write_timeout)).map_err(|e| dial_err("tcp", a, e))?;
                            return Ok(Conn::Tcp(s));
                        }
                        Err(e) => last = dial_err("tcp", &target.to_string(), e),
                    }
                }
                Err(last)
            }
            Address::Unix(p) => {
                let s = UnixStream::connect(p).map_err(|e| dial_err("unix", &p.display().to_string(), e))?;
                s.set_write_timeout(Some(write_timeout)).map_err(|e| dial_err("unix", &p.display().to_string(), e))?;
                Ok(Conn::Unix(s))
            }
            Address::Unixgram(p) => {
                let s = UnixDatagram::unbound().map_err(|e| dial_err("unixgram", &p.display().to_string(), e))?;
                s.connect(p).map_err(|e| dial_err("unixgram", &p.display().to_string(), e))?;
                Ok(Conn::Unixgram(s))
            }
            Address::LocalSyslog => {
                // srslog's search: a datagram socket first, then a stream one.
                for p in ["/dev/log", "/var/run/syslog", "/var/run/log"] {
                    let p = Path::new(p);
                    if let Ok(s) = UnixDatagram::unbound().and_then(|s| s.connect(p).map(|()| s)) {
                        return Ok(Conn::Unixgram(s));
                    }
                    if let Ok(s) = UnixStream::connect(p) {
                        return Ok(Conn::Unix(s));
                    }
                }
                Err("Unix syslog delivery error".into())
            }
        }
    }

    fn send(&mut self, msg: &[u8]) -> io::Result<()> {
        match self {
            Conn::Udp(s) => s.send(msg).map(drop),
            Conn::Tcp(s) => s.write_all(msg),
            Conn::Unix(s) => s.write_all(msg),
            Conn::Unixgram(s) => s.send(msg).map(drop),
        }
    }

}

/// `syslog-format`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyslogFormat {
    /// srslog's Unix format, Docker's default: no hostname.
    Unix,
    Rfc3164,
    Rfc5424,
    Rfc5424Micro,
}

/// How a driver turns one record into what it sends.
enum Format {
    Syslog { format: SyslogFormat, facility: u8, tag: String, hostname: String, pid: u32 },
    Gelf { fields: serde_json::Map<String, Value>, compression: Compression, tcp: bool },
    Fluentd { tag: String, record: Vec<(String, String)>, sub_second: bool },
}

#[derive(Debug, Clone, Copy)]
enum Compression {
    Gzip(u32),
    Zlib(u32),
    None,
}

/// How a sink sends a message again after a failed write: a fresh
/// connection, after `wait` (doubling each time with `backoff`), up to
/// `attempts` times. srslog tries once; go-gelf's TCP writer and the
/// fluent logger take their counts from `gelf-tcp-max-reconnect`,
/// `gelf-tcp-reconnect-delay`, `fluentd-max-retries` and `fluentd-retry-wait`.
#[derive(Debug, Clone, Copy)]
struct Retry {
    attempts: u32,
    wait: Duration,
    backoff: bool,
}

/// A container's open log destination. Dropping it stops its thread, after
/// sending what is queued for at most [`DRAIN`] and one write, and joins it.
pub struct Sink {
    tx: Option<SyncSender<Record>>,
    closing: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    id: String,
    warned: AtomicBool,
    /// Bytes queued and not yet sent, against `limit`.
    queued: Arc<std::sync::atomic::AtomicUsize>,
    limit: usize,
}

impl std::fmt::Debug for Sink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sink").field("id", &self.id).finish_non_exhaustive()
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::Relaxed);
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Sink {
    /// Connects to the destination `config` names (unless it asks to
    /// connect later) and starts the sending thread. An error is the reason
    /// the container cannot start.
    pub fn open(config: &LogConfig, ctx: &LogContext) -> Result<Sink, String> {
        let opt = |k: &str| config.config.get(k).map(String::as_str).unwrap_or("");
        let number = |k: &str, default: u64| -> Result<u64, String> {
            match opt(k) {
                "" => Ok(default),
                v => v.parse().map_err(|_| format!("invalid value for {k}: {v}")),
            }
        };
        let duration = |k: &str, default: Duration| -> Result<Duration, String> {
            match opt(k) {
                "" => Ok(default),
                v => super::parse_duration(v).ok_or_else(|| format!("invalid value for {k}: {v}")),
            }
        };
        let tag = super::render_tag(opt("tag"), ctx)?;
        let (address, format, lazy) = match config.kind.as_str() {
            "syslog" => {
                let format = match opt("syslog-format") {
                    "" => SyslogFormat::Unix,
                    "rfc3164" => SyslogFormat::Rfc3164,
                    "rfc5424" => SyslogFormat::Rfc5424,
                    "rfc5424micro" => SyslogFormat::Rfc5424Micro,
                    _ => return Err("Invalid syslog format".into()),
                };
                let facility = super::syslog_facility(opt("syslog-facility"))?;
                (syslog_address(opt("syslog-address"))?, Format::Syslog { format, facility, tag, hostname: ctx.daemon_host.clone(), pid: std::process::id() }, false)
            }
            "gelf" => {
                let address = gelf_address(opt("gelf-address"))?;
                let level = match opt("gelf-compression-level") {
                    "" => 1,
                    l => l.parse::<i32>().map_err(|_| format!("invalid gelf-compression-level: {l}"))?.clamp(0, 9) as u32,
                };
                let compression = match opt("gelf-compression-type") {
                    "" | "gzip" => Compression::Gzip(level),
                    "zlib" => Compression::Zlib(level),
                    "none" => Compression::None,
                    t => return Err(format!("Unknown gelf compression type: {t}")),
                };
                let tcp = matches!(address, Address::Tcp(_));
                (address, Format::Gelf { fields: gelf_fields(ctx, &tag, &super::extras(config, ctx)), compression, tcp }, false)
            }
            "fluentd" => {
                let mut record = vec![("container_id".to_owned(), ctx.id.clone()), ("container_name".to_owned(), format!("/{}", ctx.name))];
                record.extend(super::extras(config, ctx));
                let lazy = super::parse_bool(opt("fluentd-async")).unwrap_or(false) || super::parse_bool(opt("fluentd-async-connect")).unwrap_or(false);
                let sub_second = super::parse_bool(opt("fluentd-sub-second-precision")).unwrap_or(false);
                (fluentd_address(opt("fluentd-address"))?, Format::Fluentd { tag, record, sub_second }, lazy)
            }
            other => return Err(format!("{other} is not a remote log driver")),
        };
        let retry = match config.kind.as_str() {
            "gelf" if matches!(address, Address::Tcp(_)) => {
                Retry { attempts: number("gelf-tcp-max-reconnect", 3)? as u32, wait: Duration::from_secs(number("gelf-tcp-reconnect-delay", 1)?), backoff: false }
            }
            // An async logger reconnects at its own interval, when one is given.
            "fluentd" if lazy && !opt("fluentd-async-reconnect-interval").is_empty() => Retry {
                attempts: number("fluentd-max-retries", u64::from(i32::MAX as u32))?.min(u64::from(u32::MAX)) as u32,
                wait: duration("fluentd-async-reconnect-interval", Duration::from_secs(1))?,
                backoff: false,
            },
            "fluentd" => Retry {
                attempts: number("fluentd-max-retries", u64::from(i32::MAX as u32))?.min(u64::from(u32::MAX)) as u32,
                wait: duration("fluentd-retry-wait", Duration::from_secs(1))?,
                backoff: true,
            },
            _ => Retry { attempts: 1, wait: Duration::ZERO, backoff: false },
        };
        let limit = match (config.kind.as_str(), opt("fluentd-buffer-limit"), opt("max-buffer-size")) {
            ("fluentd", v, _) if !v.is_empty() => super::parse_size(v).ok_or_else(|| format!("invalid value for fluentd-buffer-limit: {v}"))? as usize,
            (_, _, v) if !v.is_empty() => super::parse_size(v).ok_or_else(|| format!("invalid value for max-buffer-size: {v}"))? as usize,
            _ => BUFFER,
        };
        let write_timeout = duration("fluentd-write-timeout", WRITE_TIMEOUT)?;
        let conn = if lazy { None } else { Some(Conn::dial(&address, write_timeout)?) };
        let (tx, rx) = std::sync::mpsc::sync_channel(QUEUE);
        let closing = Arc::new(AtomicBool::new(false));
        let queued = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let id = ctx.id[..ctx.id.len().min(12)].to_owned();
        let link = Link { address, write_timeout, retry };
        let (stop, sent) = (closing.clone(), queued.clone());
        let thread = std::thread::Builder::new().name(format!("log-{id}")).spawn(move || deliver(rx, &stop, &sent, link, conn, format)).map_err(|e| format!("log driver thread: {e}"))?;
        Ok(Sink { tx: Some(tx), closing, thread: Some(thread), id, warned: AtomicBool::new(false), queued, limit })
    }

    /// Queues a record; one that does not fit is dropped, with one warning.
    pub fn send(&self, rec: Record) {
        let size = rec.data.len();
        let full = self.queued.load(Ordering::Relaxed) + size > self.limit
            || match self.tx.as_ref().map(|tx| tx.try_send(rec)) {
                Some(Err(TrySendError::Full(_))) => true,
                _ => {
                    self.queued.fetch_add(size, Ordering::Relaxed);
                    false
                }
            };
        if full && !self.warned.swap(true, Ordering::Relaxed) {
            crate::diag::warn!("log destination too slow; dropping output", id = self.id);
        }
    }
}

/// Where a sink sends and how it reconnects.
struct Link {
    address: Address,
    write_timeout: Duration,
    retry: Retry,
}

/// The sending thread: one message per record, sent again on a fresh
/// connection once if the first try fails, as srslog and go-gelf retry.
/// Ends when its sink is gone, sending what is left for at most [`DRAIN`].
fn deliver(rx: Receiver<Record>, closing: &AtomicBool, queued: &std::sync::atomic::AtomicUsize, link: Link, mut conn: Option<Conn>, format: Format) {
    let mut deadline: Option<Instant> = None;
    let over = |deadline: &mut Option<Instant>| {
        if deadline.is_none() && closing.load(Ordering::Relaxed) {
            *deadline = Some(Instant::now() + DRAIN);
        }
        deadline.is_some_and(|d| Instant::now() >= d)
    };
    loop {
        if over(&mut deadline) {
            return;
        }
        let rec = match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(rec) => rec,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        queued.fetch_sub(rec.data.len(), Ordering::Relaxed);
        for msg in format.encode(&rec) {
            if conn.as_mut().is_some_and(|c| c.send(&msg).is_ok()) {
                continue;
            }
            let mut wait = link.retry.wait;
            for _ in 0..link.retry.attempts {
                // Waits in short steps, so a closing sink does not linger.
                let until = Instant::now() + wait;
                while Instant::now() < until && !over(&mut deadline) {
                    std::thread::sleep(Duration::from_millis(50).min(until - Instant::now()));
                }
                if over(&mut deadline) {
                    return;
                }
                conn = Conn::dial(&link.address, link.write_timeout).ok();
                if conn.as_mut().is_some_and(|c| c.send(&msg).is_ok()) {
                    break;
                }
                if link.retry.backoff {
                    wait = (wait * 2).min(Duration::from_secs(60));
                }
            }
        }
    }
}

impl Format {
    /// What goes on the wire for a record: one message, or for a GELF
    /// message too big for one UDP packet, its chunks.
    fn encode(&self, rec: &Record) -> Vec<Vec<u8>> {
        let line = String::from_utf8_lossy(rec.data.strip_suffix(b"\n").unwrap_or(&rec.data)).into_owned();
        match self {
            Format::Syslog { format, facility, tag, hostname, pid } => {
                let severity = if rec.stream == Stream::Stderr { 3 } else { 6 };
                let pri = u32::from(*facility) * 8 + severity;
                let when = Local::at(rec.time);
                let msg = match format {
                    SyslogFormat::Unix => format!("<{pri}>{} {tag}[{pid}]: {line}\n", when.stamp()),
                    SyslogFormat::Rfc3164 => format!("<{pri}>{} {hostname} {tag}[{pid}]: {line}\n", when.stamp()),
                    SyslogFormat::Rfc5424 => format!("<{pri}>1 {} {hostname} {tag} {pid} {tag} - {line}\n", when.rfc3339(false)),
                    SyslogFormat::Rfc5424Micro => format!("<{pri}>1 {} {hostname} {tag} {pid} {tag} - {line}\n", when.rfc3339(true)),
                };
                vec![msg.into_bytes()]
            }
            Format::Gelf { fields, compression, tcp } => {
                let mut m = fields.clone();
                m.insert("short_message".into(), line.into());
                m.insert("timestamp".into(), json!((rec.time / 1_000_000) as f64 / 1000.0));
                m.insert("level".into(), json!(if rec.stream == Stream::Stderr { 3 } else { 6 }));
                let mut body = serde_json::to_vec(&Value::Object(m)).unwrap_or_default();
                if *tcp {
                    body.push(0);
                    return vec![body];
                }
                let body = compress(&body, *compression);
                gelf_chunks(body, rec.time)
            }
            Format::Fluentd { tag, record, sub_second } => {
                let mut out = Vec::with_capacity(64 + line.len());
                msgpack::array(&mut out, 4);
                msgpack::str(&mut out, tag);
                let (secs, nanos) = (rec.time / 1_000_000_000, (rec.time % 1_000_000_000) as u32);
                if *sub_second {
                    msgpack::event_time(&mut out, secs as u32, nanos);
                } else {
                    msgpack::uint(&mut out, secs);
                }
                msgpack::map(&mut out, record.len() + 2);
                for (k, v) in record {
                    msgpack::str(&mut out, k);
                    msgpack::str(&mut out, v);
                }
                msgpack::str(&mut out, "source");
                msgpack::str(&mut out, if rec.stream == Stream::Stderr { "stderr" } else { "stdout" });
                msgpack::str(&mut out, "log");
                msgpack::str(&mut out, &line);
                msgpack::map(&mut out, 0);
                vec![out]
            }
        }
    }
}

/// GELF's fixed fields for a container, as Docker's gelf driver fills them.
fn gelf_fields(ctx: &LogContext, tag: &str, extras: &[(String, String)]) -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    m.insert("version".into(), "1.1".into());
    m.insert("host".into(), ctx.daemon_host.clone().into());
    m.insert("_container_id".into(), ctx.id.clone().into());
    m.insert("_container_name".into(), ctx.name.clone().into());
    m.insert("_image_id".into(), ctx.image_id.clone().into());
    m.insert("_image_name".into(), ctx.image.clone().into());
    m.insert("_command".into(), ctx.command.join(" ").into());
    m.insert("_tag".into(), tag.into());
    m.insert("_created".into(), ctx.created.clone().into());
    for (k, v) in extras {
        m.insert(format!("_{k}"), v.clone().into());
    }
    m
}

fn compress(body: &[u8], c: Compression) -> Vec<u8> {
    use flate2::Compression as Level;
    let written = match c {
        Compression::None => return body.to_vec(),
        Compression::Gzip(l) => {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), Level::new(l));
            e.write_all(body).and_then(|()| e.finish())
        }
        Compression::Zlib(l) => {
            let mut e = flate2::write::ZlibEncoder::new(Vec::new(), Level::new(l));
            e.write_all(body).and_then(|()| e.finish())
        }
    };
    written.unwrap_or_else(|_| body.to_vec())
}

/// GELF over UDP: a message bigger than one chunk goes as up to 128
/// chunks, each `0x1e 0x0f`, an 8-byte message id, its number and the count.
fn gelf_chunks(body: Vec<u8>, time: u64) -> Vec<Vec<u8>> {
    if body.len() <= GELF_CHUNK {
        return vec![body];
    }
    let data = GELF_CHUNK - 12;
    let count = body.len().div_ceil(data);
    if count > GELF_MAX_CHUNKS {
        return Vec::new();
    }
    let id = (time ^ u64::from(std::process::id()) << 32).to_be_bytes();
    body.chunks(data)
        .enumerate()
        .map(|(i, part)| {
            let mut c = Vec::with_capacity(12 + part.len());
            c.extend_from_slice(&[0x1e, 0x0f]);
            c.extend_from_slice(&id);
            c.push(i as u8);
            c.push(count as u8);
            c.extend_from_slice(part);
            c
        })
        .collect()
}

/// A record's time on this host's clock and time zone, for syslog stamps.
struct Local {
    tm: libc::tm,
    nanos: u32,
}

impl Local {
    fn at(ns: u64) -> Local {
        let secs = (ns / 1_000_000_000) as libc::time_t;
        // SAFETY: tm is plain numbers and a pointer the kernel leaves null; all zero is valid.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        // SAFETY: localtime_r fills the tm it is given from a valid time_t.
        unsafe { libc::localtime_r(&secs, &mut tm) };
        Local { tm, nanos: (ns % 1_000_000_000) as u32 }
    }

    /// Go's `time.Stamp`: `Jan _2 15:04:05`.
    fn stamp(&self) -> String {
        const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
        let t = &self.tm;
        format!("{} {:>2} {:02}:{:02}:{:02}", MONTHS[t.tm_mon.clamp(0, 11) as usize], t.tm_mday, t.tm_hour, t.tm_min, t.tm_sec)
    }

    /// RFC 3339 with this zone's offset (`Z` for UTC), and microseconds if `micro`.
    fn rfc3339(&self, micro: bool) -> String {
        let t = &self.tm;
        let frac = if micro { format!(".{:06}", self.nanos / 1000) } else { String::new() };
        let off = t.tm_gmtoff;
        let zone = if off == 0 { "Z".to_owned() } else { format!("{}{:02}:{:02}", if off < 0 { '-' } else { '+' }, off.abs() / 3600, off.abs() / 60 % 60) };
        format!("{}-{:02}-{:02}T{:02}:{:02}:{:02}{frac}{zone}", t.tm_year + 1900, t.tm_mon + 1, t.tm_mday, t.tm_hour, t.tm_min, t.tm_sec)
    }
}

/// The few MessagePack forms fluentd's forward protocol needs.
mod msgpack {
    pub fn array(out: &mut Vec<u8>, n: usize) {
        header(out, n, 0x90, 0xdc);
    }

    pub fn map(out: &mut Vec<u8>, n: usize) {
        header(out, n, 0x80, 0xde);
    }

    fn header(out: &mut Vec<u8>, n: usize, fix: u8, wide: u8) {
        if n < 16 {
            out.push(fix | n as u8);
        } else if n <= u16::MAX as usize {
            out.push(wide);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        } else {
            out.push(wide + 1);
            out.extend_from_slice(&(n as u32).to_be_bytes());
        }
    }

    pub fn str(out: &mut Vec<u8>, s: &str) {
        let n = s.len();
        if n < 32 {
            out.push(0xa0 | n as u8);
        } else if n <= u8::MAX as usize {
            out.extend_from_slice(&[0xd9, n as u8]);
        } else if n <= u16::MAX as usize {
            out.push(0xda);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        } else {
            out.push(0xdb);
            out.extend_from_slice(&(n as u32).to_be_bytes());
        }
        out.extend_from_slice(s.as_bytes());
    }

    pub fn uint(out: &mut Vec<u8>, v: u64) {
        if v < 128 {
            out.push(v as u8);
        } else if v <= u32::MAX as u64 {
            out.push(0xce);
            out.extend_from_slice(&(v as u32).to_be_bytes());
        } else {
            out.push(0xcf);
            out.extend_from_slice(&v.to_be_bytes());
        }
    }

    /// Fluentd's EventTime: extension type 0, seconds and nanoseconds.
    pub fn event_time(out: &mut Vec<u8>, secs: u32, nanos: u32) {
        out.extend_from_slice(&[0xd7, 0x00]);
        out.extend_from_slice(&secs.to_be_bytes());
        out.extend_from_slice(&nanos.to_be_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::Read;
    use std::net::TcpListener;

    fn ctx() -> LogContext {
        LogContext {
            id: "0123456789abcdef".repeat(4),
            name: "web".into(),
            image: "alpine:3.23".into(),
            image_id: "sha256:abc".into(),
            command: vec!["sh".into(), "-c".into(), "echo hi".into()],
            created: "2026-11-28T00:00:00.000000001Z".into(),
            labels: json!({"app": "x"}),
            env: vec!["E=2".into()],
            daemon_host: "mac".into(),
        }
    }

    fn config(kind: &str, opts: &[(&str, &str)]) -> LogConfig {
        LogConfig { kind: kind.into(), config: opts.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect::<BTreeMap<_, _>>() }
    }

    fn rec(stream: Stream, line: &str) -> Record {
        Record { stream, time: 1_795_895_094_669_000_000, data: line.as_bytes().to_vec() }
    }

    /// Reads what a TCP receiver gets until the sender closes.
    fn tcp_receiver() -> (String, std::thread::JoinHandle<Vec<u8>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let h = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut got = Vec::new();
            c.read_to_end(&mut got).unwrap();
            got
        });
        (addr, h)
    }

    #[test]
    fn syslog_reaches_a_tcp_receiver_in_dockers_format() {
        let (addr, h) = tcp_receiver();
        let sink = Sink::open(&config("syslog", &[("syslog-address", &format!("tcp://{addr}"))]), &ctx()).unwrap();
        sink.send(rec(Stream::Stdout, "out-line\n"));
        sink.send(rec(Stream::Stderr, "err-line\n"));
        drop(sink);
        let got = String::from_utf8(h.join().unwrap()).unwrap();
        let lines: Vec<&str> = got.lines().collect();
        let pid = std::process::id();
        assert_eq!(lines.len(), 2, "{got}");
        assert!(lines[0].starts_with("<30>") && lines[0].ends_with(&format!(" 0123456789ab[{pid}]: out-line")), "{}", lines[0]);
        assert!(lines[1].starts_with("<27>") && lines[1].ends_with(&format!(" 0123456789ab[{pid}]: err-line")), "{}", lines[1]);
    }

    #[test]
    fn syslog_reaches_a_unix_datagram_socket_with_tag_and_facility() {
        let dir = std::env::temp_dir().join(format!("ctrs-syslog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.sock");
        let rx = UnixDatagram::bind(&path).unwrap();
        let c = config("syslog", &[("syslog-address", &format!("unixgram://{}", path.display())), ("tag", "{{.Name}}/{{.ID}}"), ("syslog-facility", "local3"), ("syslog-format", "rfc5424")]);
        let sink = Sink::open(&c, &ctx()).unwrap();
        sink.send(rec(Stream::Stdout, "dgram\n"));
        let mut buf = [0u8; 512];
        rx.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let n = rx.recv(&mut buf).unwrap();
        let msg = std::str::from_utf8(&buf[..n]).unwrap();
        let pid = std::process::id();
        assert!(msg.starts_with("<158>1 2026-11-") || msg.starts_with("<158>1 2026-"), "{msg}");
        assert!(msg.ends_with(&format!(" mac web/0123456789ab {pid} web/0123456789ab - dgram\n")), "{msg}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn gelf_tcp_sends_json_ended_by_nul() {
        let (addr, h) = tcp_receiver();
        let sink = Sink::open(&config("gelf", &[("gelf-address", &format!("tcp://{addr}")), ("labels", "app"), ("env", "E")]), &ctx()).unwrap();
        sink.send(rec(Stream::Stderr, "boom\n"));
        drop(sink);
        let got = h.join().unwrap();
        assert_eq!(got.last(), Some(&0));
        let v: Value = serde_json::from_slice(&got[..got.len() - 1]).unwrap();
        assert_eq!((v["version"].as_str(), v["short_message"].as_str(), v["level"].as_i64()), (Some("1.1"), Some("boom"), Some(3)));
        assert_eq!((v["_container_name"].as_str(), v["_tag"].as_str(), v["_app"].as_str(), v["_E"].as_str()), (Some("web"), Some("0123456789ab"), Some("x"), Some("2")));
        assert_eq!((v["_command"].as_str(), v["timestamp"].as_f64()), (Some("sh -c echo hi"), Some(1_795_895_094.669)));
    }

    #[test]
    fn gelf_udp_is_gzipped_and_chunked_when_big() {
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let addr = rx.local_addr().unwrap();
        let sink = Sink::open(&config("gelf", &[("gelf-address", &format!("udp://{addr}")), ("gelf-compression-type", "none")]), &ctx()).unwrap();
        let big = "x".repeat(4000);
        sink.send(rec(Stream::Stdout, &format!("{big}\n")));
        let mut parts: Vec<Vec<u8>> = Vec::new();
        let mut buf = [0u8; 2048];
        while parts.first().is_none_or(|p| parts.len() < usize::from(p[11])) {
            let n = rx.recv(&mut buf).unwrap();
            assert_eq!(&buf[..2], &[0x1e, 0x0f]);
            assert!(n <= GELF_CHUNK);
            parts.push(buf[..n].to_vec());
        }
        assert!(parts.len() > 1 && parts.iter().all(|p| p[11] == parts[0][11] && p[2..10] == parts[0][2..10]));
        parts.sort_by_key(|p| p[10]);
        let whole: Vec<u8> = parts.iter().flat_map(|p| p[12..].to_vec()).collect();
        let v: Value = serde_json::from_slice(&whole).unwrap();
        assert_eq!(v["short_message"].as_str(), Some(big.as_str()));
        let gz = compress(b"{}", Compression::Gzip(1));
        assert_eq!(&gz[..2], &[0x1f, 0x8b]);
    }

    #[test]
    fn fluentd_sends_a_forward_message() {
        let (addr, h) = tcp_receiver();
        let sink = Sink::open(&config("fluentd", &[("fluentd-address", &addr)]), &ctx()).unwrap();
        sink.send(rec(Stream::Stdout, "fluent-line\n"));
        drop(sink);
        let got = h.join().unwrap();
        let mut want = vec![0x94, 0xac];
        want.extend_from_slice(b"0123456789ab");
        want.push(0xce);
        want.extend_from_slice(&1_795_895_094u32.to_be_bytes());
        want.push(0x84);
        assert_eq!(&got[..want.len()], &want[..]);
        let text = String::from_utf8_lossy(&got);
        for part in ["container_id", "container_name", "/web", "source", "stdout", "log", "fluent-line"] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert_eq!(got.last(), Some(&0x80), "an empty option map ends it");
    }

    #[test]
    fn a_dropped_tcp_connection_is_dialed_again() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let sink = Sink::open(&config("gelf", &[("gelf-address", &format!("tcp://{addr}")), ("gelf-tcp-reconnect-delay", "0")]), &ctx()).unwrap();
        drop(l.accept().unwrap().0);
        let again = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut got = Vec::new();
            c.read_to_end(&mut got).unwrap();
            got
        });
        // The first write may still land in the closed socket's buffer; keep
        // writing until the sink notices and dials again.
        for i in 0..50 {
            sink.send(rec(Stream::Stdout, &format!("line-{i}\n")));
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(sink);
        let got = String::from_utf8_lossy(&again.join().unwrap()).into_owned();
        assert!(got.contains("line-49"), "{got}");
    }

    #[test]
    fn a_full_buffer_drops_lines_instead_of_waiting() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let sink = Sink::open(&config("fluentd", &[("fluentd-address", &addr), ("fluentd-buffer-limit", "64")]), &ctx()).unwrap();
        sink.queued.store(60, Ordering::Relaxed);
        sink.send(rec(Stream::Stdout, "too big for what is left\n"));
        assert_eq!(sink.queued.load(Ordering::Relaxed), 60, "dropped, not queued");
        sink.queued.store(0, Ordering::Relaxed);
        drop(sink);
        drop(l);
    }

    #[test]
    fn unreachable_destinations_fail_as_docker_words_it() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        drop(l);
        let e = Sink::open(&config("syslog", &[("syslog-address", &format!("tcp://{addr}"))]), &ctx()).err().unwrap();
        assert_eq!(e, format!("dial tcp {addr}: connect: connection refused"));
        assert_eq!(syslog_address("http://x"), Err("unsupported scheme: 'http'".into()));
        assert_eq!(syslog_address("unixgram:///nonexistent/x.sock"), Err("stat /nonexistent/x.sock: no such file or directory".into()));
        assert_eq!(syslog_address("udp://logs"), Ok(Address::Udp("logs:514".into())));
        assert_eq!(gelf_address("udp://logs"), Err("gelf: please provide gelf-address as proto://host:port".into()));
        assert_eq!(gelf_address("http://logs:1"), Err("gelf: endpoint needs to be TCP or UDP".into()));
        assert_eq!(fluentd_address("logs"), Ok(Address::Tcp("logs:24224".into())));
        assert!(Sink::open(&config("fluentd", &[("fluentd-address", &addr), ("fluentd-async", "true")]), &ctx()).is_ok(), "async connects later");
    }
}
