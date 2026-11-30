//! The `syslog`, `gelf` and `fluentd` log drivers: each container's output
//! goes to the destination its `--log-opt`s name, from this daemon, as
//! dockerd sends it from its host, while the local copy stays readable
//! (Docker's dual logging). A sink connects when the container starts, so
//! an unreachable TCP destination fails the start as it does on Docker,
//! and writes from its own thread. In Docker's default `mode=blocking` a
//! destination that falls behind holds back that container's output and
//! nothing else; `mode=non-blocking` and `fluentd-async` drop instead, past
//! the buffer Docker gives them.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::net::{TcpStream, ToSocketAddrs, UdpSocket};
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use ctrs_proto::Stream;

use super::super::vmlink::Carrier;
use super::{LogConfig, LogContext, Record};

/// Records a blocking sink holds for a destination that is slower than the
/// container: past this many, or [`BUFFER`] bytes, the container waits.
const QUEUE: usize = 4096;
const BUFFER: usize = 1 << 20;
/// `max-buffer-size` when `mode=non-blocking` names none: Docker's ring buffer.
const RING: usize = 1_000_000;
/// `fluentd-buffer-limit` when none is given: Docker's fluentd default, a
/// number of records, as fluent-logger counts its async buffer.
const FLUENTD_BUFFER: usize = 1 << 20;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a closed sink keeps sending what is queued, and keeps output
/// still arriving waiting for room: Docker's `loggerCloseTimeout`.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a write that is waiting for a slow reader checks whether to give up.
const STEP: Duration = Duration::from_millis(200);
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

/// `fluentd-address`, as moby's fluentd `parseAddress` reads it with Go's
/// `url.Parse`: `host`, `host:port`, `tcp://host:port` or `unix:///path`,
/// with `127.0.0.1` and 24224 for what it leaves out. ctrs has no TLS
/// client for log drivers, so `tls://` is refused.
pub fn fluentd_address(address: &str) -> Result<Address, String> {
    const PORT: u16 = 24224;
    if address.is_empty() {
        return Ok(Address::Tcp(format!("127.0.0.1:{PORT}")));
    }
    let full = if address.contains("://") { address.to_owned() } else { format!("tcp://{address}") };
    let url = GoUrl::parse(&full)?;
    match url.scheme.as_str() {
        "unix" if url.path.trim_start_matches('/').is_empty() => Err("path is empty".into()),
        "unix" => Ok(Address::Unix(PathBuf::from(url.path))),
        "tcp" | "tls" if !url.path.is_empty() => Err("should not contain a path element".into()),
        "tcp" => {
            let host = if url.hostname.is_empty() { "127.0.0.1" } else { url.hostname.as_str() };
            let port = match url.port.as_str() {
                "" => PORT,
                p => match go_parse_uint(p, u64::from(u16::MAX)).map_err(|e| format!("invalid port: {e}"))? {
                    0 => PORT,
                    p => p as u16,
                },
            };
            Ok(Address::Tcp(if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") }))
        }
        "tls" => Err("fluentd over tls is not supported: ctrs has no TLS client for log drivers".into()),
        other => Err(format!("unsupported scheme: '{other}'")),
    }
}

/// The parts of a `scheme://authority/path` URL Go's `url.Parse` gives,
/// failing in its words for the forms a log address takes.
struct GoUrl {
    scheme: String,
    hostname: String,
    port: String,
    path: String,
}

impl GoUrl {
    fn parse(raw: &str) -> Result<GoUrl, String> {
        let failed = |why: String| format!("parse {raw:?}: {why}");
        if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(failed("net/url: invalid control character in URL".into()));
        }
        let before_fragment = raw.split('#').next().unwrap_or_default();
        let (scheme, rest) = before_fragment.split_once("://").map_or(("", before_fragment), |(s, r)| (s, r));
        if scheme.is_empty() || !scheme.starts_with(|c: char| c.is_ascii_alphabetic()) {
            return Err(failed("missing protocol scheme".into()));
        }
        let rest = rest.split('?').next().unwrap_or_default();
        let (authority, path) = rest.find('/').map_or((rest, ""), |i| rest.split_at(i));
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        let valid_port = |p: &str| p.is_empty() || p.strip_prefix(':').is_some_and(|d| d.bytes().all(|b| b.is_ascii_digit()));
        let (hostname, port) = if let Some(bracketed) = host.strip_prefix('[') {
            let close = bracketed.rfind(']').ok_or_else(|| failed("missing ']' in host".into()))?;
            let colon_port = &bracketed[close + 1..];
            if !valid_port(colon_port) {
                return Err(failed(format!("invalid port {colon_port:?} after host")));
            }
            (&bracketed[..close], colon_port.trim_start_matches(':'))
        } else if let Some(i) = host.rfind(':') {
            if !valid_port(&host[i..]) {
                return Err(failed(format!("invalid port {:?} after host", &host[i..])));
            }
            (&host[..i], &host[i + 1..])
        } else {
            (host, "")
        };
        let host_char = |c: char| c.is_ascii_alphanumeric() || "-._~!$&'()*+,;=:[]<>\"%".contains(c) || !c.is_ascii();
        if let Some(bad) = hostname.chars().find(|c| !host_char(*c)) {
            return Err(failed(format!("invalid character {:?} in host name", bad.to_string())));
        }
        Ok(GoUrl { scheme: scheme.to_ascii_lowercase(), hostname: hostname.to_owned(), port: port.to_owned(), path: path.to_owned() })
    }
}

/// Go's `strconv.ParseUint(s, 10, bits)`, with `max` the largest value of
/// that many bits, and its errors.
fn go_parse_uint(s: &str, max: u64) -> Result<u64, String> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("strconv.ParseUint: parsing {s:?}: invalid syntax"));
    }
    s.parse::<u64>().ok().filter(|n| *n <= max).ok_or_else(|| format!("strconv.ParseUint: parsing {s:?}: value out of range"))
}

/// fluent-logger's settings, read from the options as moby's fluentd
/// `parseConfig` reads them, in its order and words, with fluent-logger's
/// own defaults where a value comes to zero.
#[derive(Debug, Clone, PartialEq)]
pub struct FluentdConfig {
    pub address: Address,
    /// Records an async logger queues before it drops one.
    pub buffer_limit: usize,
    /// fluent-logger's `RetryWait`, in milliseconds; a negative one waits for nothing.
    pub retry_wait_ms: i64,
    /// fluent-logger's `MaxRetry`: dials per failed write, and writes per record.
    pub max_retry: u32,
    pub asynchronous: bool,
    /// An async logger dials again before a write once its connection is older than this.
    pub reconnect_interval: Option<Duration>,
    pub sub_second: bool,
    pub request_ack: bool,
    pub write_timeout: Option<Duration>,
    pub read_timeout: Option<Duration>,
}

pub fn fluentd_config(config: &LogConfig) -> Result<FluentdConfig, String> {
    const FLUENT_LOGGER_BUFFER_LIMIT: usize = 8 * 1024;
    const DEFAULT_RETRY_WAIT_MS: i64 = 1000;
    const FLUENT_LOGGER_RETRY_WAIT_MS: i64 = 500;
    const DEFAULT_MAX_RETRIES: u32 = i32::MAX as u32;
    const FLUENT_LOGGER_MAX_RETRIES: u32 = 13;
    const RECONNECT_INTERVAL: std::ops::RangeInclusive<i64> = 100_000_000..=10_000_000_000;
    let opt = |k: &str| config.config.get(k).map(String::as_str).unwrap_or("");
    let given = |k: &str| Some(opt(k)).filter(|v| !v.is_empty());
    let address = fluentd_address(opt("fluentd-address")).map_err(|e| format!("invalid fluentd-address ({}): {e}", opt("fluentd-address")))?;
    let buffer_limit = match given("fluentd-buffer-limit") {
        None => FLUENTD_BUFFER,
        Some(v) => match super::go_units_size(v, 1 << 10)? {
            0 => FLUENT_LOGGER_BUFFER_LIMIT,
            n => n as usize,
        },
    };
    let retry_wait_ms = match given("fluentd-retry-wait") {
        None => DEFAULT_RETRY_WAIT_MS,
        Some(v) => {
            let ns = super::super::time::go_parse_duration(v)?;
            let seconds = (ns / 1_000_000_000) as f64 + (ns % 1_000_000_000) as f64 / 1e9;
            match (seconds * 1000.0) as i64 {
                0 => FLUENT_LOGGER_RETRY_WAIT_MS,
                ms => ms,
            }
        }
    };
    let max_retry = match given("fluentd-max-retries") {
        None => DEFAULT_MAX_RETRIES,
        Some(v) => match go_parse_uint(v, u64::from(u32::MAX))? {
            n if n > i32::MAX as u64 => return Err("invalid fluentd-max-retries: value out of range".into()),
            0 => FLUENT_LOGGER_MAX_RETRIES,
            n => n as u32,
        },
    };
    let flag = |k: &str| given(k).map_or(Ok(false), super::go_parse_bool);
    let asynchronous = flag("fluentd-async")?;
    let reconnect_interval = match given("fluentd-async-reconnect-interval") {
        None => None,
        Some(v) => match super::super::time::go_parse_duration(v).map_err(|e| format!("invalid value for fluentd-async-reconnect-interval: {e}"))? {
            0 => None,
            ns if !RECONNECT_INTERVAL.contains(&ns) => {
                let shown = format!("{}{}", if ns < 0 { "-" } else { "" }, super::super::health::go_duration(Duration::from_nanos(ns.unsigned_abs())));
                return Err(format!("invalid value for fluentd-async-reconnect-interval: value ({shown:?}) must be between 100ms and 10s"));
            }
            ns => Some(Duration::from_nanos(ns as u64)),
        },
    };
    let sub_second = flag("fluentd-sub-second-precision")?;
    let request_ack = flag("fluentd-request-ack")?;
    let timeout = |k: &str| -> Result<Option<Duration>, String> {
        match given(k).map(super::super::time::go_parse_duration) {
            None => Ok(None),
            Some(Err(e)) => Err(format!("invalid value for {k}: value must be a duration: {e}")),
            Some(Ok(ns)) if ns < 0 => Err(format!("invalid value for {k}: value must be a duration that is non-negative")),
            Some(Ok(0)) => Ok(None),
            Some(Ok(ns)) => Ok(Some(Duration::from_nanos(ns as u64))),
        }
    };
    let write_timeout = timeout("fluentd-write-timeout")?;
    let read_timeout = timeout("fluentd-read-timeout")?;
    Ok(FluentdConfig { address, buffer_limit, retry_wait_ms, max_retry, asynchronous, reconnect_interval, sub_second, request_ack, write_timeout, read_timeout })
}

/// fluent-logger's wait after dial `dial` (from 0) of a reconnect has
/// failed: `RetryWait * int(1.5^(dial-1))` milliseconds, at most a minute.
/// The second dial comes at once, as `int(1.5^-1)` is 0.
fn fluent_logger_wait(retry_wait_ms: i64, dial: u32) -> Duration {
    const MAX_RETRY_WAIT_MS: i64 = 60_000;
    let factor = 1.5f64.powi(i32::try_from(dial).unwrap_or(i32::MAX) - 1) as i64;
    Duration::from_millis(retry_wait_ms.saturating_mul(factor).clamp(0, MAX_RETRY_WAIT_MS) as u64)
}

/// An open connection to a destination.
enum Conn {
    Udp(UdpSocket),
    Tcp(TcpStream),
    Unix(UnixStream),
    Unixgram(UnixDatagram),
}

impl Conn {
    /// Dials as Go's `net.Dial` does, with its error text. Writes on the
    /// connection time out every [`STEP`], so a waiting write can give up.
    fn dial(address: &Address) -> Result<Conn, String> {
        let dial_err = |proto: &str, addr: &str, e: io::Error| format!("dial {proto} {addr}: connect: {}", go_error(&e));
        let conn = match address {
            Address::Udp(a) => {
                let target = a.to_socket_addrs().map_err(|e| format!("dial udp {a}: {}", go_error(&e)))?.next().ok_or_else(|| format!("dial udp {a}: no address"))?;
                let local = if target.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
                let s = UdpSocket::bind(local).map_err(|e| dial_err("udp", a, e))?;
                s.connect(target).map_err(|e| dial_err("udp", a, e))?;
                Conn::Udp(s)
            }
            Address::Tcp(a) => {
                let mut last = Err(format!("dial tcp {a}: no address"));
                for target in a.to_socket_addrs().map_err(|e| format!("dial tcp {a}: {}", go_error(&e)))? {
                    match TcpStream::connect_timeout(&target, CONNECT_TIMEOUT) {
                        Ok(s) => {
                            last = Ok(Conn::Tcp(s));
                            break;
                        }
                        Err(e) => last = Err(dial_err("tcp", &target.to_string(), e)),
                    }
                }
                last?
            }
            Address::Unix(p) => Conn::Unix(UnixStream::connect(p).map_err(|e| dial_err("unix", &p.display().to_string(), e))?),
            Address::Unixgram(p) => {
                let s = UnixDatagram::unbound().map_err(|e| dial_err("unixgram", &p.display().to_string(), e))?;
                s.connect(p).map_err(|e| dial_err("unixgram", &p.display().to_string(), e))?;
                Conn::Unixgram(s)
            }
            Address::LocalSyslog => {
                // srslog's search: a datagram socket first, then a stream one.
                let mut found = None;
                for p in ["/dev/log", "/var/run/syslog", "/var/run/log"] {
                    let p = Path::new(p);
                    if let Ok(s) = UnixDatagram::unbound().and_then(|s| s.connect(p).map(|()| s)) {
                        found = Some(Conn::Unixgram(s));
                        break;
                    }
                    if let Ok(s) = UnixStream::connect(p) {
                        found = Some(Conn::Unix(s));
                        break;
                    }
                }
                found.ok_or("Unix syslog delivery error")?
            }
        };
        let stepped = match &conn {
            Conn::Udp(s) => s.set_write_timeout(Some(STEP)),
            Conn::Tcp(s) => s.set_write_timeout(Some(STEP)),
            Conn::Unix(s) => s.set_write_timeout(Some(STEP)),
            Conn::Unixgram(s) => s.set_write_timeout(Some(STEP)),
        };
        stepped.map_err(|e| format!("set write timeout: {}", go_error(&e)))?;
        Ok(conn)
    }

    /// Sends one message whole, waiting for a slow reader as Docker's
    /// drivers wait: until `limit` (`fluentd-write-timeout`) passes, or
    /// `gave_up` says the sink no longer waits.
    fn send(&mut self, msg: &[u8], limit: Option<Duration>, gave_up: &dyn Fn() -> bool) -> io::Result<()> {
        let start = Instant::now();
        let mut rest = msg;
        while !rest.is_empty() {
            let wrote = match self {
                Conn::Udp(s) => s.send(rest).map(|_| rest.len()),
                Conn::Unixgram(s) => s.send(rest).map(|_| rest.len()),
                Conn::Tcp(s) => s.write(rest),
                Conn::Unix(s) => s.write(rest),
            };
            match wrote {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => rest = &rest[n..],
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    if gave_up() || limit.is_some_and(|l| start.elapsed() >= l) {
                        return Err(e);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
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

/// How a sink sends a message again after a failed write.
#[derive(Debug, Clone, Copy)]
enum Retry {
    /// A fresh connection after `wait`, up to `attempts` times: srslog
    /// tries once; go-gelf's TCP writer takes `gelf-tcp-max-reconnect` and
    /// `gelf-tcp-reconnect-delay`.
    Fixed { attempts: u32, wait: Duration },
    /// fluent-logger's: a failed write drops the connection and writes
    /// again, up to `max_retry` writes, each on a connection of up to
    /// `max_retry` dials spaced as [`fluent_logger_wait`] spaces them; when
    /// none connects, the record is dropped. An async logger also dials
    /// again before a write once its connection is older than
    /// `reconnect_interval`.
    FluentLogger { max_retry: u32, retry_wait_ms: i64, reconnect_interval: Option<Duration> },
}

/// What a sink does with a record when the destination is behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Admission {
    /// Docker's default `mode=blocking`: the container's output waits for
    /// room, so nothing is lost.
    Wait,
    /// `mode=non-blocking`: Docker's ring buffer drops a record that would
    /// take what is queued past `max-buffer-size` bytes of lines, unless
    /// nothing is queued.
    Bytes(usize),
    /// `fluentd-async`: fluent-logger drops a record past
    /// `fluentd-buffer-limit` queued records.
    Records(usize),
}

impl Admission {
    /// `async_records` is an async fluentd logger's buffer limit.
    fn from_config(config: &LogConfig, async_records: Option<usize>) -> Result<Admission, String> {
        let opt = |k: &str| config.config.get(k).map(String::as_str).unwrap_or("");
        if let Some(records) = async_records {
            Ok(Admission::Records(records))
        } else if opt("mode") == "non-blocking" {
            let max = match opt("max-buffer-size") {
                "" => RING,
                v => super::parse_size(v).map(|n| n as usize).ok_or_else(|| format!("invalid value for max-buffer-size: {v}"))?,
            };
            Ok(Admission::Bytes(max))
        } else {
            Ok(Admission::Wait)
        }
    }

    /// Whether a record of `size` bytes goes in the queue now.
    fn admits(self, q: &Queue, size: usize) -> bool {
        match self {
            Admission::Wait => q.records.len() < QUEUE && (q.records.is_empty() || q.bytes + size <= BUFFER),
            Admission::Bytes(max) => q.records.is_empty() || q.bytes + size <= max,
            Admission::Records(max) => q.records.len() < max,
        }
    }
}

/// The length Docker counts for a record: its line without the newline.
fn line_len(rec: &Record) -> usize {
    rec.data.strip_suffix(b"\n").unwrap_or(&rec.data).len()
}

/// The records waiting for the sending thread.
#[derive(Default)]
struct Queue {
    records: VecDeque<Record>,
    bytes: usize,
    /// Nothing waits past this, and the sending thread stops at it.
    give_up: Option<Instant>,
    /// The container stopped: the thread ends once the queue is empty.
    closed: bool,
}

impl Queue {
    fn gave_up(&self) -> bool {
        self.give_up.is_some_and(|t| Instant::now() >= t)
    }
}

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn close_by(&self, at: Instant) {
        let mut q = self.lock();
        q.give_up = Some(q.give_up.map_or(at, |t| t.min(at)));
        q.closed = true;
        drop(q);
        self.changed.notify_all();
    }
}

/// A container's open log destination. Closing it lets its thread send
/// what is queued for at most [`CLOSE_TIMEOUT`] and end; [`Draining`]
/// joins it. Dropping it closes it without waiting.
pub struct Sink {
    shared: Arc<Shared>,
    admission: Admission,
    id: String,
    warned: AtomicBool,
    thread: Mutex<Option<JoinHandle<()>>>,
}

/// A closed sink's thread while it sends what it held.
#[derive(Debug)]
pub struct Draining(Option<JoinHandle<()>>);

impl Draining {
    /// Waits for the thread, which ends within [`CLOSE_TIMEOUT`] and one
    /// connection attempt.
    pub fn wait(mut self) {
        if let Some(t) = self.0.take() {
            let _ = t.join();
        }
    }
}

impl std::fmt::Debug for Sink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sink").field("id", &self.id).finish_non_exhaustive()
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        drop(self.close());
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
        let fluentd = (config.kind == "fluentd").then(|| fluentd_config(config)).transpose()?;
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
                let f = fluentd.as_ref().expect("a fluentd config is read for the fluentd driver");
                let mut record = vec![("container_id".to_owned(), ctx.id.clone()), ("container_name".to_owned(), format!("/{}", ctx.name))];
                record.extend(super::extras(config, ctx));
                (f.address.clone(), Format::Fluentd { tag, record, sub_second: f.sub_second }, f.asynchronous)
            }
            other => return Err(format!("{other} is not a remote log driver")),
        };
        let retry = match config.kind.as_str() {
            "gelf" if matches!(address, Address::Tcp(_)) => {
                Retry::Fixed { attempts: number("gelf-tcp-max-reconnect", 3)? as u32, wait: Duration::from_secs(number("gelf-tcp-reconnect-delay", 1)?) }
            }
            _ => match &fluentd {
                Some(f) => Retry::FluentLogger { max_retry: f.max_retry, retry_wait_ms: f.retry_wait_ms, reconnect_interval: f.reconnect_interval.filter(|_| f.asynchronous) },
                None => Retry::Fixed { attempts: 1, wait: Duration::ZERO },
            },
        };
        let admission = Admission::from_config(config, fluentd.as_ref().filter(|f| f.asynchronous).map(|f| f.buffer_limit))?;
        let write_timeout = fluentd.as_ref().and_then(|f| f.write_timeout);
        let conn = if lazy { None } else { Some(Conn::dial(&address)?) };
        let shared = Arc::new(Shared::default());
        let id = ctx.id[..ctx.id.len().min(12)].to_owned();
        let link = Link { address, write_timeout, retry };
        let theirs = shared.clone();
        let thread = std::thread::Builder::new().name(format!("log-{id}")).spawn(move || deliver(&theirs, link, conn, format)).map_err(|e| format!("log driver thread: {e}"))?;
        Ok(Sink { shared, admission, id, warned: AtomicBool::new(false), thread: Mutex::new(Some(thread)) })
    }

    /// Queues a record. In `mode=blocking` it waits for room when its
    /// output came on the container's own connection, until a closed sink's
    /// timeout; otherwise a record that does not fit is dropped, with one
    /// warning.
    pub fn send(&self, rec: Record, carrier: Carrier) {
        let size = line_len(&rec);
        let mut q = self.shared.lock();
        loop {
            if self.admission.admits(&q, size) {
                q.bytes += size;
                q.records.push_back(rec);
                drop(q);
                self.shared.changed.notify_all();
                return;
            }
            let why = match (self.admission, carrier) {
                (Admission::Bytes(_), _) => "log buffer full in mode=non-blocking; dropping output",
                (Admission::Records(_), _) => "fluentd-async buffer full; dropping output",
                (Admission::Wait, Carrier::Shared) => "log destination too slow for output on the guest's shared connection, which never waits; dropping output",
                (Admission::Wait, Carrier::Own) if q.gave_up() => "log destination still too slow after the container stopped; logs may be truncated",
                (Admission::Wait, Carrier::Own) => {
                    q = match q.give_up {
                        Some(t) => self.shared.changed.wait_timeout(q, t.saturating_duration_since(Instant::now())).unwrap_or_else(|e| e.into_inner()).0,
                        None => self.shared.changed.wait(q).unwrap_or_else(|e| e.into_inner()),
                    };
                    continue;
                }
            };
            drop(q);
            if !self.warned.swap(true, Ordering::Relaxed) {
                crate::diag::warn!(why, id = self.id);
            }
            return;
        }
    }

    /// Queues the line a container left unended as it stopped, whatever
    /// the queue holds: one more record, which nothing may wait for.
    pub fn send_last(&self, rec: Record) {
        let mut q = self.shared.lock();
        q.bytes += line_len(&rec);
        q.records.push_back(rec);
        drop(q);
        self.shared.changed.notify_all();
    }

    /// The container stopped. Someone still delivering its output keeps a
    /// closed sink alive, but waits for room only until the close timeout.
    pub fn close(&self) -> Draining {
        self.close_within(CLOSE_TIMEOUT)
    }

    fn close_within(&self, wait: Duration) -> Draining {
        self.shared.close_by(Instant::now() + wait);
        Draining(self.thread.lock().unwrap_or_else(|e| e.into_inner()).take())
    }
}

/// Where a sink sends and how it reconnects.
struct Link {
    address: Address,
    write_timeout: Option<Duration>,
    retry: Retry,
}

/// The sending thread: one message per record, sent again on a fresh
/// connection as the driver retries. Ends when its sink is closed and the
/// queue is empty, or when a closed sink's timeout passes.
fn deliver(shared: &Shared, link: Link, mut conn: Option<Conn>, format: Format) {
    let gave_up = || shared.lock().gave_up();
    // Waits in short steps, so a closed sink does not linger; false once it gives up.
    let pause = |wait: Duration| {
        let until = Instant::now() + wait;
        while Instant::now() < until && !gave_up() {
            std::thread::sleep(Duration::from_millis(50).min(until - Instant::now()));
        }
        !gave_up()
    };
    let mut connected_at = conn.as_ref().map(|_| Instant::now());
    loop {
        let rec = {
            let mut q = shared.lock();
            loop {
                if q.gave_up() {
                    return;
                }
                if let Some(rec) = q.records.pop_front() {
                    q.bytes -= line_len(&rec);
                    break rec;
                }
                if q.closed {
                    return;
                }
                q = shared.changed.wait_timeout(q, STEP).unwrap_or_else(|e| e.into_inner()).0;
            }
        };
        shared.changed.notify_all();
        for msg in format.encode(&rec) {
            let send = |conn: &mut Option<Conn>| conn.as_mut().is_some_and(|c| c.send(&msg, link.write_timeout, &gave_up).is_ok());
            match link.retry {
                Retry::Fixed { attempts, wait } => {
                    let mut sent = send(&mut conn);
                    for _ in 0..attempts {
                        if sent || !pause(wait) {
                            break;
                        }
                        conn = Conn::dial(&link.address).ok();
                        sent = send(&mut conn);
                    }
                }
                Retry::FluentLogger { max_retry, retry_wait_ms, reconnect_interval } => {
                    let connect = || fluent_logger_connect(&link.address, max_retry, retry_wait_ms, &pause);
                    if reconnect_interval.is_some_and(|every| connected_at.is_none_or(|t| t.elapsed() > every)) {
                        conn = connect();
                        connected_at = conn.as_ref().map(|_| Instant::now());
                    }
                    for _ in 0..max_retry {
                        if conn.is_none() {
                            conn = connect();
                            if conn.is_none() {
                                break;
                            }
                            connected_at = Some(Instant::now());
                        }
                        if send(&mut conn) {
                            break;
                        }
                        conn = None;
                    }
                }
            }
            if gave_up() {
                return;
            }
        }
    }
}

/// fluent-logger's `connectWithRetry`: up to `max_retry` dials, the first
/// at once and each failure followed by [`fluent_logger_wait`] unless it was
/// the last. None when none connects or the sink gives up meanwhile.
fn fluent_logger_connect(address: &Address, max_retry: u32, retry_wait_ms: i64, pause: &dyn Fn(Duration) -> bool) -> Option<Conn> {
    for dial in 0..max_retry {
        if let Ok(conn) = Conn::dial(address) {
            return Some(conn);
        }
        if dial + 1 < max_retry && !pause(fluent_logger_wait(retry_wait_ms, dial)) {
            return None;
        }
    }
    None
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
        let secs = (ns / 1_000_000_000) as _;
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
pub(super) mod tests {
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
    pub(in crate::daemon::logfile) fn tcp_receiver() -> (String, std::thread::JoinHandle<Vec<u8>>) {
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
        sink.send(rec(Stream::Stdout, "out-line\n"), Carrier::Own);
        sink.send(rec(Stream::Stderr, "err-line\n"), Carrier::Own);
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
        sink.send(rec(Stream::Stdout, "dgram\n"), Carrier::Own);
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
        sink.send(rec(Stream::Stderr, "boom\n"), Carrier::Own);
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
        sink.send(rec(Stream::Stdout, &format!("{big}\n")), Carrier::Own);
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
        sink.send(rec(Stream::Stdout, "fluent-line\n"), Carrier::Own);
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
            sink.send(rec(Stream::Stdout, &format!("line-{i}\n")), Carrier::Own);
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(sink);
        let got = String::from_utf8_lossy(&again.join().unwrap()).into_owned();
        assert!(got.contains("line-49"), "{got}");
    }

    /// A TCP receiver that reads nothing until `release` is sent, then
    /// everything until the sender closes. Its receive buffer is small, so
    /// a stalled receiver holds little.
    pub(in crate::daemon::logfile) fn stalled_receiver() -> (String, std::sync::mpsc::Sender<()>, std::thread::JoinHandle<Vec<u8>>) {
        use std::os::fd::AsRawFd;
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let size: libc::c_int = 4096;
        // SAFETY: setsockopt on a socket this test owns, with a valid int; accepted sockets inherit it.
        unsafe { libc::setsockopt(l.as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVBUF, (&size as *const libc::c_int).cast(), size_of::<libc::c_int>() as libc::socklen_t) };
        let addr = l.local_addr().unwrap().to_string();
        let (release, released) = std::sync::mpsc::channel();
        let h = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            released.recv().unwrap();
            let mut got = Vec::new();
            c.read_to_end(&mut got).unwrap();
            got
        });
        (addr, release, h)
    }

    const PAD: &str = "padding-padding-padding-padding-padding-padding-padding-padding-padding-padding-padding-padding-pad";

    /// Sends `n` numbered lines from a thread; returns how many it has sent so far and the thread.
    fn sender(sink: &Arc<Sink>, n: usize, carrier: Carrier) -> (Arc<std::sync::atomic::AtomicUsize>, std::thread::JoinHandle<()>) {
        let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (sink, count) = (sink.clone(), sent.clone());
        let h = std::thread::spawn(move || {
            for i in 0..n {
                sink.send(rec(Stream::Stdout, &format!("line-{i:06} {PAD}\n")), carrier);
                count.fetch_add(1, Ordering::Relaxed);
            }
        });
        (sent, h)
    }

    fn numbered(got: &[u8]) -> Vec<usize> {
        String::from_utf8_lossy(got).lines().filter_map(|l| l.split_once(": line-").and_then(|(_, r)| r[..6].parse().ok())).collect()
    }

    fn syslog_to(addr: &str, opts: &[(&str, &str)]) -> Arc<Sink> {
        let address = format!("tcp://{addr}");
        let mut all = vec![("syslog-address", address.as_str())];
        all.extend_from_slice(opts);
        Arc::new(Sink::open(&config("syslog", &all), &ctx()).unwrap())
    }

    #[test]
    fn blocking_mode_holds_the_container_back_and_loses_no_line() {
        let (addr, release, h) = stalled_receiver();
        let sink = syslog_to(&addr, &[]);
        let n = 100_000;
        let (sent, sending) = sender(&sink, n, Carrier::Own);
        std::thread::sleep(Duration::from_secs(1));
        let held = sent.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(300));
        assert!(held < n && sent.load(Ordering::Relaxed) == held, "the sender waits while the receiver reads nothing: {held} of {n}");
        release.send(()).unwrap();
        sending.join().unwrap();
        drop(sink);
        let got = numbered(&h.join().unwrap());
        assert_eq!(got.len(), n, "every line arrives");
        assert!(got.iter().enumerate().all(|(i, &l)| i == l), "in order");
    }

    #[test]
    fn non_blocking_mode_drops_past_max_buffer_size_and_never_waits() {
        let (addr, release, h) = stalled_receiver();
        let sink = syslog_to(&addr, &[("mode", "non-blocking"), ("max-buffer-size", "4k")]);
        let n = 100_000;
        let (sent, sending) = sender(&sink, n, Carrier::Own);
        let started = Instant::now();
        while sent.load(Ordering::Relaxed) < n && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(sent.load(Ordering::Relaxed), n, "the sender never waits");
        assert!(sink.shared.lock().bytes <= 4096, "what is queued stays within max-buffer-size");
        release.send(()).unwrap();
        sending.join().unwrap();
        drop(sink);
        let got = numbered(&h.join().unwrap());
        assert!(!got.is_empty() && got.len() < n, "some lines arrive and the rest were dropped: {}", got.len());
        assert!(got.windows(2).all(|w| w[0] < w[1]), "what arrives is in order");
    }

    #[test]
    fn a_ring_admits_a_line_of_any_size_when_nothing_is_queued() {
        let queue = |lines: &[usize]| Queue { records: lines.iter().map(|&n| rec(Stream::Stdout, &"x".repeat(n))).collect(), bytes: lines.iter().sum(), ..Queue::default() };
        assert!(Admission::Bytes(0).admits(&queue(&[]), 10_000));
        assert!(!Admission::Bytes(0).admits(&queue(&[1]), 1));
        assert!(Admission::Bytes(10).admits(&queue(&[4]), 6));
        assert!(!Admission::Bytes(10).admits(&queue(&[4]), 7));
        assert!(!Admission::Records(2).admits(&queue(&[1, 1]), 0));
        assert!(!Admission::Wait.admits(&queue(&[BUFFER]), 1), "a blocking sink waits past its bytes");
        assert!(Admission::Wait.admits(&queue(&[]), BUFFER * 2), "but takes one big line when empty");
    }

    #[test]
    fn fluentd_async_drops_past_its_buffer_limit_in_records() {
        let addr = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
        let c = config("fluentd", &[("fluentd-address", &addr), ("fluentd-async", "true"), ("fluentd-buffer-limit", "10"), ("fluentd-retry-wait", "10ms")]);
        let sink = Arc::new(Sink::open(&c, &ctx()).unwrap());
        assert_eq!(sink.admission, Admission::Records(10));
        let (sent, sending) = sender(&sink, 1000, Carrier::Own);
        sending.join().unwrap();
        assert_eq!(sent.load(Ordering::Relaxed), 1000);
        assert!(sink.shared.lock().records.len() <= 10);
        let l = TcpListener::bind(&addr).unwrap();
        let h = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut got = Vec::new();
            c.read_to_end(&mut got).unwrap();
            got
        });
        drop(sink);
        let got = String::from_utf8_lossy(&h.join().unwrap()).matches("line-").count();
        assert!(got > 0 && got <= 11, "the buffer and the record in flight: {got}");
    }

    #[test]
    fn output_on_the_shared_connection_never_waits() {
        let (addr, release, h) = stalled_receiver();
        let sink = syslog_to(&addr, &[]);
        let n = 100_000;
        let (sent, sending) = sender(&sink, n, Carrier::Shared);
        let started = Instant::now();
        while sent.load(Ordering::Relaxed) < n && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(sent.load(Ordering::Relaxed), n);
        release.send(()).unwrap();
        sending.join().unwrap();
        drop(sink);
        assert!(numbered(&h.join().unwrap()).len() < n);
    }

    #[test]
    fn a_closed_sink_stops_waiting_after_its_timeout() {
        let (addr, release, h) = stalled_receiver();
        let sink = syslog_to(&addr, &[]);
        let n = 100_000;
        let (sent, sending) = sender(&sink, n, Carrier::Own);
        std::thread::sleep(Duration::from_millis(500));
        assert!(sent.load(Ordering::Relaxed) < n, "held back first");
        let draining = sink.close_within(Duration::from_millis(100));
        let started = Instant::now();
        while sent.load(Ordering::Relaxed) < n && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(sent.load(Ordering::Relaxed), n, "the rest is dropped once the timeout passes");
        sending.join().unwrap();
        draining.wait();
        release.send(()).unwrap();
        drop(sink);
        assert!(numbered(&h.join().unwrap()).len() < n);
    }

    #[test]
    fn fluentd_dials_again_on_fluent_loggers_schedule() {
        let waits: Vec<u128> = (0..14).map(|dial| fluent_logger_wait(1000, dial).as_millis()).collect();
        assert_eq!(waits, [0, 1000, 1000, 2000, 3000, 5000, 7000, 11_000, 17_000, 25_000, 38_000, 57_000, 60_000, 60_000]);
        assert_eq!(fluent_logger_wait(-1000, 3), Duration::ZERO, "a negative retry wait waits for nothing");
        assert_eq!(fluent_logger_wait(1000, u32::MAX), Duration::from_secs(60));
    }

    #[test]
    fn options_choose_how_a_full_buffer_is_handled() {
        let admission = |kind: &str, opts: &[(&str, &str)]| {
            let c = config(kind, opts);
            let records = (kind == "fluentd").then(|| fluentd_config(&c).unwrap()).filter(|f| f.asynchronous).map(|f| f.buffer_limit);
            Admission::from_config(&c, records).unwrap()
        };
        assert_eq!(admission("syslog", &[]), Admission::Wait);
        assert_eq!(admission("fluentd", &[("fluentd-buffer-limit", "64")]), Admission::Wait, "a synchronous fluentd logger has no buffer");
        assert_eq!(admission("gelf", &[("mode", "non-blocking")]), Admission::Bytes(1_000_000));
        assert_eq!(admission("gelf", &[("mode", "non-blocking"), ("max-buffer-size", "1m")]), Admission::Bytes(1 << 20));
        assert_eq!(admission("fluentd", &[("fluentd-async", "true")]), Admission::Records(1 << 20));
        assert_eq!(admission("fluentd", &[("fluentd-async", "true"), ("mode", "non-blocking"), ("fluentd-buffer-limit", "8k")]), Admission::Records(8192));
        assert_eq!(admission("fluentd", &[("fluentd-async", "true"), ("fluentd-buffer-limit", "0")]), Admission::Records(8192), "fluent-logger's own default");
    }

    #[test]
    fn unreachable_destinations_fail_as_docker_words_it() {
        // A port below the ephemeral range that refuses now: a port freed by
        // dropping an ephemeral listener is handed to the next program that
        // asks for one, and under load that program answered here (CTRS-205).
        let addr = crate::daemon::closed_loopback();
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
