//! `docker logs` on disk, the way Docker's `json-file` and `local` drivers
//! keep them: each container's output in `containers/<id>/container.log`
//! beside `containers.json`, one record per line with its stream and the
//! time it arrived, removed with the container.
//!
//! A record is `[len u32][stream u8][time ns u64][line][len u32]` (big
//! endian, `len` = 9 + the line's length), the shape of Docker's `local`
//! driver: binary-safe, and the length at the end lets `--tail` walk back
//! from the end of a file without reading the rest. Lines longer than 16
//! KiB are split, as Docker splits them.
//!
//! Writes go to a buffer and reach the file every 32 KiB or second (see
//! [`Late`]), never with an fsync: a crash of the engine loses at most that
//! much. Readers flush it first, so `docker logs` always sees everything.
//!
//! Files rotate as Docker's drivers rotate theirs (see [`Rotation`]):
//! `json-file` keeps one file that grows for as long as the container
//! lives unless `max-size` is set, and `local` keeps 20 MiB × 5. Rotated
//! files are gzipped as `container.log.N.gz` when the driver compresses:
//! `local` unless `compress=false`, `json-file` with `compress=true`.
//!
//! A `--rm` container started with a client attached (`docker run --rm`
//! without `-d`) keeps its newest 1 MiB in memory instead: its client sees
//! the output as it comes, and the files would be deleted with the container
//! as it exits, unread. Writing them cost 5–7% of output throughput on
//! Windows (a 200 MB `docker run` wrote 200 MB to the distro's disk), for
//! nothing. `docker logs` on it while it runs still works, from memory.
//!
//! With `--log-driver syslog`, `gelf` or `fluentd` the output also goes to
//! that destination (see [`remote`]) before the local copy, as Docker's
//! dual logging orders them; the local copy stays unless
//! `cache-disabled=true`.

mod remote;

use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use ctrs_proto::Stream;

use super::vmlink::Carrier;

/// The `local` driver's defaults, which also bound a remote driver's local copy.
const LOCAL_MAX_SIZE: u64 = 20 << 20;
const LOCAL_MAX_FILE: u32 = 5;
const MAX_FILES: i64 = 1000;
/// Docker splits lines longer than this into several messages.
const MAX_LINE: usize = 16 << 10;
/// Anything claiming to be longer is a torn or foreign record.
const MAX_RECORD: u32 = (MAX_LINE as u32) + 9;
const FLUSH_BYTES: usize = 32 << 10;
const FLUSH_AFTER: Duration = Duration::from_secs(1);
const FILE: &str = "container.log";
/// Bytes of records a `docker logs -f` reader may have waiting. One that
/// falls further behind reads on from the files instead, with a batch of
/// up to [`READ_AHEAD`] in memory and, once its file has rotated away, a
/// descriptor open for each newer file: as many as the log's `max-file`.
const FOLLOW_BYTES: usize = 1 << 20;
/// How much of a file a reader that fell behind reads at a time.
const READ_AHEAD: u64 = 256 << 10;

/// One line of output (or a piece of one, without its newline).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub stream: Stream,
    /// Unix nanoseconds.
    pub time: u64,
    pub data: Vec<u8>,
}

/// `HostConfig.LogConfig` as given at create (`--log-driver`, `--log-opt`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogConfig {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub config: BTreeMap<String, String>,
}

impl Default for LogConfig {
    fn default() -> Self {
        LogConfig { kind: "json-file".into(), config: BTreeMap::new() }
    }
}

/// What the log drivers know of a container, as Docker's `logger.Info`.
#[derive(Debug, Clone)]
pub struct LogContext {
    pub id: String,
    /// Without the leading `/`.
    pub name: String,
    pub image: String,
    pub image_id: String,
    pub command: Vec<String>,
    /// RFC 3339 with nanoseconds, UTC.
    pub created: String,
    pub labels: serde_json::Value,
    pub env: Vec<String>,
    /// This daemon's host's name.
    pub daemon_host: String,
}

/// The drivers Docker has that ctrs does not; asking for one fails at
/// create rather than logging nowhere.
const UNSUPPORTED: [&str; 6] = ["journald", "awslogs", "splunk", "gcplogs", "logentries", "etwlogs"];
/// The log drivers ctrs runs, besides `none`, in Docker's sorted order:
/// each with its own options and how Docker's error names it for an
/// unknown one.
const DRIVERS: [(&str, &[&str], &str); 5] = [
    (
        "fluentd",
        &[
            "fluentd-address",
            "fluentd-buffer-limit",
            "fluentd-retry-wait",
            "fluentd-max-retries",
            "fluentd-async",
            "fluentd-async-reconnect-interval",
            "fluentd-sub-second-precision",
            "fluentd-request-ack",
            "fluentd-write-timeout",
            "fluentd-read-timeout",
        ],
        "for fluentd log driver",
    ),
    ("gelf", &["gelf-address", "gelf-compression-level", "gelf-compression-type", "gelf-tcp-max-reconnect", "gelf-tcp-reconnect-delay"], "for gelf log driver"),
    ("json-file", &["max-file", "max-size", "compress"], "for json-file log driver"),
    ("local", &["max-file", "max-size", "compress"], "for log driver local"),
    ("syslog", &["syslog-address", "syslog-facility", "syslog-format", "syslog-tls-ca-cert", "syslog-tls-cert", "syslog-tls-key", "syslog-tls-skip-verify"], "for syslog log driver"),
];

/// The log drivers `/info` lists: those ctrs runs, as Docker leaves out
/// `none`.
pub fn drivers() -> impl Iterator<Item = &'static str> {
    DRIVERS.iter().map(|(name, _, _)| *name)
}
/// Options every driver takes.
const COMMON: [&str; 2] = ["mode", "max-buffer-size"];
/// The local copy's options for a remote driver.
const CACHE: [&str; 4] = ["cache-disabled", "cache-max-size", "cache-max-file", "cache-compress"];
/// What `labels`, `env` and `tag` add to every record (and `--details`).
const ATTRS: [&str; 5] = ["labels", "labels-regex", "env", "env-regex", "tag"];

/// Go's `strconv.ParseBool`.
fn parse_bool(v: &str) -> Option<bool> {
    match v {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

/// `syslog-facility` by name or number; `daemon` when none is given.
fn syslog_facility(v: &str) -> Result<u8, String> {
    const NAMES: [&str; 24] = [
        "kern", "user", "mail", "daemon", "auth", "syslog", "lpr", "news", "uucp", "cron", "authpriv", "ftp", "", "", "", "", "local0", "local1", "local2", "local3", "local4", "local5", "local6", "local7",
    ];
    if v.is_empty() {
        return Ok(3);
    }
    if let Ok(n) = v.parse::<u8>()
        && n < 24
    {
        return Ok(n);
    }
    NAMES.iter().position(|n| !n.is_empty() && *n == v).map(|i| i as u8).ok_or_else(|| "invalid syslog facility".to_owned())
}

/// A `tag` template: `{{.ID}}` (Docker's default), `{{.FullID}}`,
/// `{{.Name}}`, `{{.ImageID}}`, `{{.ImageFullID}}`, `{{.ImageName}}` and
/// `{{.DaemonName}}`, with any text around them.
pub fn render_tag(template: &str, ctx: &LogContext) -> Result<String, String> {
    let template = if template.is_empty() { "{{.ID}}" } else { template };
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let end = rest[start..].find("}}").ok_or_else(|| format!("template: tag: unclosed action in {template:?}"))? + start;
        let image_hex = ctx.image_id.strip_prefix("sha256:").unwrap_or(&ctx.image_id);
        out.push_str(match rest[start + 2..end].trim() {
            ".ID" => &ctx.id[..ctx.id.len().min(12)],
            ".FullID" => &ctx.id,
            ".Name" => &ctx.name,
            ".ImageID" => &image_hex[..image_hex.len().min(12)],
            ".ImageFullID" => &ctx.image_id,
            ".ImageName" => &ctx.image,
            ".DaemonName" => "docker",
            other => return Err(format!("template: tag: ctrs's log tags have no {other:?}")),
        });
        rest = &rest[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

/// The container labels named by `labels` and environment variables named
/// by `env` that it has, sorted, as Docker adds them to each record.
fn extras(config: &LogConfig, ctx: &LogContext) -> Vec<(String, String)> {
    let mut out = BTreeMap::new();
    let listed = |k: &str| config.config.get(k).map(|v| v.split(',').map(str::trim).filter(|n| !n.is_empty()).collect::<Vec<_>>()).unwrap_or_default();
    for key in listed("labels") {
        if let Some(v) = ctx.labels.get(key).and_then(serde_json::Value::as_str) {
            out.insert(key.to_owned(), v.to_owned());
        }
    }
    for key in listed("env") {
        if let Some(v) = ctx.env.iter().find_map(|e| e.strip_prefix(key).and_then(|r| r.strip_prefix('='))) {
            out.insert(key.to_owned(), v.to_owned());
        }
    }
    out.into_iter().collect()
}

impl LogConfig {
    /// From a create body's `HostConfig.LogConfig`, checked as Docker
    /// checks it: the driver, then each option for that driver.
    pub fn from_host(v: &serde_json::Value) -> Result<LogConfig, String> {
        let kind = match v["Type"].as_str() {
            Some("") | None => "json-file".to_owned(),
            Some(t) => t.to_owned(),
        };
        let mut config = BTreeMap::new();
        if let Some(m) = v["Config"].as_object() {
            for (k, v) in m {
                let v = match v {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                config.insert(k.clone(), v);
            }
        }
        let c = LogConfig { kind, config };
        c.check()?;
        Ok(c)
    }

    fn check(&self) -> Result<(), String> {
        let opt = |k: &str| self.config.get(k).map(String::as_str).unwrap_or("");
        let driver = self.kind.as_str();
        if driver == "none" {
            return Ok(());
        }
        let mode = opt("mode");
        if !matches!(mode, "" | "blocking" | "non-blocking") {
            return Err(format!("logger: logging mode not supported: {mode}"));
        }
        if let Some(size) = self.config.get("max-buffer-size") {
            if mode != "non-blocking" {
                return Err("logger: max-buffer-size option is only supported with 'mode=non-blocking'".into());
            }
            parse_size(size).ok_or_else(|| format!("error parsing option max-buffer-size: invalid size: '{size}'"))?;
        }
        if UNSUPPORTED.contains(&driver) {
            return Err(format!("logger: the {driver} log driver is not supported by ctrs"));
        }
        let Some(&(_, own, unknown)) = DRIVERS.iter().find(|(name, _, _)| *name == driver) else {
            return Err(format!("error looking up logging plugin {driver}: plugin \"{driver}\" not found"));
        };
        let remote = self.remote();
        for key in self.config.keys() {
            let known = own.contains(&key.as_str())
                || COMMON.contains(&key.as_str())
                || (driver != "local" && ATTRS.contains(&key.as_str()))
                || (remote && CACHE.contains(&key.as_str()));
            if !known {
                return Err(format!("unknown log opt '{key}' {unknown}"));
            }
        }
        for key in ["labels-regex", "env-regex"] {
            if self.config.contains_key(key) {
                return Err(format!("the {key} log option is not supported by ctrs"));
            }
        }
        for key in ["cache-disabled", "cache-compress", "syslog-tls-skip-verify"] {
            if let Some(v) = self.config.get(key).filter(|v| !v.is_empty())
                && parse_bool(v).is_none()
            {
                return Err(format!("invalid value for {key}: {v}"));
            }
        }
        for key in ["gelf-tcp-max-reconnect", "gelf-tcp-reconnect-delay"] {
            if let Some(v) = self.config.get(key).filter(|v| !v.is_empty())
                && v.parse::<u64>().is_err()
            {
                return Err(format!("invalid value for {key}: {v}"));
            }
        }
        if driver == "fluentd" && remote::fluentd_config(self)?.request_ack {
            return Err("fluentd-request-ack is not supported by ctrs: it sends without waiting for acknowledgements".into());
        }
        match driver {
            "syslog" => {
                remote::syslog_address(opt("syslog-address"))?;
                syslog_facility(opt("syslog-facility"))?;
                if !matches!(opt("syslog-format"), "" | "rfc3164" | "rfc5424" | "rfc5424micro") {
                    return Err("Invalid syslog format".into());
                }
            }
            "gelf" => {
                remote::gelf_address(opt("gelf-address"))?;
                if !matches!(opt("gelf-compression-type"), "" | "gzip" | "zlib" | "none") {
                    return Err(format!("Unknown gelf compression type: {}", opt("gelf-compression-type")));
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Whether records also go to a destination of the driver's.
    pub fn remote(&self) -> bool {
        matches!(self.kind.as_str(), "syslog" | "gelf" | "fluentd")
    }

    /// Whether `docker logs` can read it back: not with `none`, nor a remote
    /// driver told to keep no local copy.
    pub fn readable(&self) -> bool {
        self.kind != "none" && !(self.remote() && self.config.get("cache-disabled").and_then(|v| parse_bool(v)) == Some(true))
    }

    /// What `docker logs --details` puts before each line: the `labels` and
    /// `env` values the container has and the `tag`, as `k=v,…` sorted.
    pub fn attrs(&self, ctx: &LogContext) -> String {
        let mut attrs: BTreeMap<String, String> = extras(self, ctx).into_iter().collect();
        if let Some(tag) = self.config.get("tag").filter(|t| !t.is_empty())
            && let Ok(t) = render_tag(tag, ctx)
        {
            attrs.insert("tag".into(), t);
        }
        attrs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(",")
    }

    /// How the local copy's files are bounded, from the options or the
    /// driver's defaults, or the logger's error for a bad option: Docker
    /// reads these when the container starts.
    pub fn rotation(&self) -> Result<Rotation, String> {
        // Docker's local copy reads only the `local` driver's own option
        // names, which a remote driver's options never hold, so the
        // `cache-` bounds it accepts change nothing.
        if self.remote() {
            return Ok(Rotation::BySize { size: LOCAL_MAX_SIZE, files: LOCAL_MAX_FILE, compress: true });
        }
        let opt = |k: &str| self.config.get(k).map(String::as_str);
        if self.kind == "local" {
            let size = match opt("max-size") {
                Some(v) => go_units_size(v, 1000).map_err(|e| format!("invalid value for max-size: {v}: {e}"))?,
                None => LOCAL_MAX_SIZE as i64,
            };
            let files = match opt("max-file") {
                Some(v) => go_atoi(v).map_err(|e| format!("invalid value for max-file: {v}: {e}"))?,
                None => i64::from(LOCAL_MAX_FILE),
            };
            let compress = match opt("compress") {
                Some(v) => go_parse_bool(v).map_err(|e| format!("invalid boolean value for compress: {e}"))?,
                None => true,
            };
            if size < 0 {
                return Err("max-size must not be negative".into());
            }
            if files < 0 {
                return Err("max-file must not be negative".into());
            }
            if compress && files <= 1 {
                return Err("compression cannot be enabled when max file count is 1".into());
            }
            return Ok(Rotation::BySize { size: size as u64, files: files.min(MAX_FILES) as u32, compress });
        }
        let size = match opt("max-size") {
            Some(v) => match go_units_size(v, 1000)? {
                n if n <= 0 => return Err("max-size must be a positive number".into()),
                n => Some(n as u64),
            },
            None => None,
        };
        let files = match opt("max-file") {
            Some(v) => match go_atoi(v)? {
                n if n < 1 => return Err("max-file cannot be less than 1".into()),
                n => n,
            },
            None => 1,
        };
        let compress = match opt("compress") {
            Some(v) => go_parse_bool(v)?,
            None => false,
        };
        if compress && (files == 1 || size.is_none()) {
            return Err("compress cannot be true when max-file is less than 2 or max-size is not set".into());
        }
        Ok(match size {
            None => Rotation::Never,
            Some(size) => Rotation::BySize { size, files: files.min(MAX_FILES) as u32, compress },
        })
    }

    fn shows_path(&self) -> bool {
        self.kind == "json-file"
    }
}

/// How a log's files are bounded, as Docker's drivers bound theirs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rotation {
    /// `json-file` without `max-size`: one file, for as long as the
    /// container lives.
    Never,
    /// A new file before one would pass `size` bytes, keeping the newest
    /// `files`; with one file, it starts over. With `compress`, each file
    /// that rotates out is gzipped.
    BySize { size: u64, files: u32, compress: bool },
}

/// `10m`, `1.5g`, `500k`, `2048`, `20MB`: binary units, as Docker's
/// `units.RAMInBytes` reads them.
pub fn parse_size(s: &str) -> Option<u64> {
    go_units_size(s, 1 << 10).ok().map(|n| n as u64)
}

/// go-units' `parseSize`, with its errors: `base` is 1000 for
/// `FromHumanSize` and 1024 for `RAMInBytes`.
fn go_units_size(s: &str, base: u64) -> Result<i64, String> {
    let Some(sep) = s.rfind(|c: char| c.is_ascii_digit() || c == '.' || c == ' ') else {
        return Err(format!("invalid size: '{s}'"));
    };
    let (num, sfx) = if s.as_bytes()[sep] == b' ' { (&s[..sep], &s[sep + 1..]) } else { (&s[..=sep], &s[sep + 1..]) };
    let mut size: f64 = num.parse().map_err(|_| format!("strconv.ParseFloat: parsing {num:?}: invalid syntax"))?;
    if size < 0.0 {
        return Err(format!("invalid size: '{s}'"));
    }
    if sfx.is_empty() {
        return Ok(size as i64);
    }
    let bad = |sfx: &str| format!("invalid suffix: '{sfx}'");
    if sfx.len() > 3 {
        return Err(bad(sfx));
    }
    let sfx = sfx.to_ascii_lowercase();
    if sfx.starts_with('b') {
        return if sfx.len() > 1 { Err(bad(&sfx)) } else { Ok(size as i64) };
    }
    let power = match sfx.as_bytes()[0] {
        b'k' => 1,
        b'm' => 2,
        b'g' => 3,
        b't' => 4,
        b'p' => 5,
        _ => return Err(bad(&sfx)),
    };
    size *= base.pow(power) as f64;
    match sfx.len() {
        2 if !sfx.ends_with('b') => Err(bad(&sfx)),
        3 if !sfx.ends_with("ib") => Err(bad(&sfx)),
        _ => Ok(size as i64),
    }
}

/// Go's `strconv.Atoi`, with its words for what it can't read.
pub(super) fn go_atoi(s: &str) -> Result<i64, String> {
    s.parse::<i64>().map_err(|e| {
        let why = match e.kind() {
            std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => "value out of range",
            _ => "invalid syntax",
        };
        format!("strconv.Atoi: parsing {s:?}: {why}")
    })
}

fn go_parse_bool(s: &str) -> Result<bool, String> {
    parse_bool(s).ok_or_else(|| format!("strconv.ParseBool: parsing {s:?}: invalid syntax"))
}

/// Where a container's logs are kept.
pub fn dir(root: &Path, id: &str) -> PathBuf {
    root.join("containers").join(id)
}

/// Which of a log's partial lines `stream` writes to.
fn slot(stream: Stream) -> usize {
    usize::from(stream == Stream::Stderr)
}

fn now_ns() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64)
}

fn encode(out: &mut Vec<u8>, stream: Stream, time: u64, data: &[u8]) {
    let len = (9 + data.len()) as u32;
    out.extend_from_slice(&len.to_be_bytes());
    out.push(stream as u8);
    out.extend_from_slice(&time.to_be_bytes());
    out.extend_from_slice(data);
    out.extend_from_slice(&len.to_be_bytes());
}

fn stream_of(b: u8) -> Option<Stream> {
    match b {
        1 => Some(Stream::Stdout),
        2 => Some(Stream::Stderr),
        _ => None,
    }
}

/// A container's log: the file it appends to and who follows it live.
#[derive(Debug)]
pub struct Log {
    dir: PathBuf,
    rotation: Rotation,
    /// `--log-driver none`: nothing is kept.
    off: bool,
    shows_path: bool,
    logger_started: bool,
    compressing: Option<std::thread::JoinHandle<()>>,
    /// Removed with its container: nothing more is written.
    gone: bool,
    file: Option<File>,
    /// Bytes in the current file, flushed or not.
    size: u64,
    buf: Vec<u8>,
    flushed: Instant,
    /// This log, for [`LATE`], and whether it is there.
    me: Weak<Mutex<Log>>,
    late: bool,
    /// `docker logs -f` readers, sent each record as it is kept.
    followers: Vec<Weak<Feed>>,
    /// How many times the files have rotated since the log was opened:
    /// which file a [`Mark`] is in.
    rotations: u64,
    /// A remote driver's destination while the container runs; shared
    /// with whoever is delivering output to it, outside this log's lock.
    remote: Option<Arc<remote::Sink>>,
    /// The line each stream began and has not ended yet, by [`slot`].
    partial: [Vec<u8>; 2],
    /// The last destination's thread, sending what it held when the
    /// container stopped; joined before the next one opens or the log goes.
    draining: Option<remote::Draining>,
}

/// The logs with something in their buffer. Without it a line that a
/// container goes quiet after, for hours maybe, was in no file until the
/// next one, and lost if the engine was killed first.
static LATE: Late = Late { logs: Mutex::new(Vec::new()), more: Condvar::new() };

struct Late {
    logs: Mutex<Vec<Weak<Mutex<Log>>>>,
    more: Condvar,
}

impl Late {
    /// Has `log` flushed within [`FLUSH_AFTER`] or so. False if it cannot.
    fn add(&'static self, log: Weak<Mutex<Log>>) -> bool {
        static RUNS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*RUNS.get_or_init(|| std::thread::Builder::new().name("log flush".into()).spawn(|| self.run()).is_ok()) {
            return false;
        }
        self.logs.lock().unwrap_or_else(|e| e.into_inner()).push(log);
        self.more.notify_one();
        true
    }

    /// Sleeps for as long as no container says anything.
    fn run(&self) {
        loop {
            drop(self.more.wait_while(self.logs.lock().unwrap_or_else(|e| e.into_inner()), |logs| logs.is_empty()).unwrap_or_else(|e| e.into_inner()));
            std::thread::sleep(FLUSH_AFTER);
            let logs = std::mem::take(&mut *self.logs.lock().unwrap_or_else(|e| e.into_inner()));
            for log in logs.iter().filter_map(Weak::upgrade) {
                let mut log = log.lock().unwrap_or_else(|e| e.into_inner());
                log.late = false;
                log.flush();
            }
        }
    }
}

impl Log {
    /// One that several share, and that [`LATE`] flushes.
    pub fn shared(dir: PathBuf, config: &LogConfig) -> Arc<Mutex<Log>> {
        Arc::new_cyclic(|me| Mutex::new(Log { me: me.clone(), ..Log::new(dir, config) }))
    }

    pub fn new(dir: PathBuf, config: &LogConfig) -> Log {
        Log {
            logger_started: dir.join(FILE).exists(),
            dir,
            rotation: config.rotation().unwrap_or(Rotation::Never),
            off: !config.readable(),
            shows_path: config.shows_path(),
            compressing: None,
            gone: false,
            file: None,
            size: 0,
            buf: Vec::new(),
            flushed: Instant::now(),
            me: Weak::new(),
            late: false,
            followers: Vec::new(),
            rotations: 0,
            remote: None,
            partial: [Vec::new(), Vec::new()],
            draining: None,
        }
    }

    /// Opens a remote driver's destination as the container starts: an
    /// error is why it cannot. Nothing for local drivers.
    pub fn connect(&mut self, config: &LogConfig, ctx: &LogContext) -> Result<(), String> {
        self.close_remote();
        self.wait_for_drain();
        self.logger_started = true;
        self.rotation = config.rotation()?;
        if !self.off && self.file.is_none() {
            self.open().map_err(|e| e.to_string())?;
        }
        if config.remote() {
            self.remote = Some(Arc::new(remote::Sink::open(config, ctx)?));
        }
        Ok(())
    }

    /// Closes a remote destination: what it holds goes out for at most
    /// Docker's logger close timeout, and output still waiting for it is
    /// dropped after that.
    fn close_remote(&mut self) {
        if let Some(sink) = self.remote.take() {
            self.draining = Some(sink.close());
        }
    }

    fn wait_for_drain(&mut self) {
        if let Some(d) = self.draining.take() {
            d.wait();
        }
    }

    /// The file inspect calls `LogPath`: json-file's, once its logger has
    /// started; Docker shows no other driver's files.
    pub fn path(&self) -> String {
        if self.shows_path && self.logger_started { self.dir.join(FILE).display().to_string() } else { String::new() }
    }

    /// The records `data` completes on `stream`: each whole line with its
    /// newline, and a line longer than 16 KiB in pieces that long, as
    /// Docker's copier cuts them. What follows the last newline waits for
    /// the output that ends it.
    fn complete(&mut self, stream: Stream, data: &[u8]) -> Vec<Vec<u8>> {
        let carry = &mut self.partial[slot(stream)];
        let mut out = Vec::new();
        let mut rest = data;
        while !rest.is_empty() {
            let room = MAX_LINE - carry.len();
            let window = &rest[..rest.len().min(room)];
            let end = match window.iter().position(|&b| b == b'\n') {
                Some(i) => i + 1,
                None if window.len() == room => room,
                None => {
                    carry.extend_from_slice(rest);
                    break;
                }
            };
            carry.extend_from_slice(&rest[..end]);
            rest = &rest[end..];
            out.push(std::mem::take(carry));
        }
        out
    }

    /// What each stream has said since its last whole line, which no
    /// snapshot holds yet.
    pub fn unfinished(&self) -> Vec<(Stream, Vec<u8>)> {
        [Stream::Stdout, Stream::Stderr].into_iter().map(|s| (s, self.partial[slot(s)].clone())).filter(|(_, d)| !d.is_empty()).collect()
    }

    /// Keeps records and passes them to followers.
    fn keep(&mut self, stream: Stream, time: u64, records: &[Vec<u8>]) {
        if self.gone {
            return;
        }
        for line in records {
            let at = self.write(stream, time, line);
            if !self.followers.is_empty() {
                self.feed(&Record { stream, time, data: line.clone() }, at);
            }
        }
        if self.buf.len() >= FLUSH_BYTES || self.flushed.elapsed() >= FLUSH_AFTER {
            self.flush();
        } else if !self.buf.is_empty() && !self.late {
            self.late = LATE.add(self.me.clone());
        }
    }

    /// Appends a record, rotating first if it does not fit: where it
    /// starts, or `None` when it is not kept.
    fn write(&mut self, stream: Stream, time: u64, line: &[u8]) -> Option<Mark> {
        if self.off {
            return None;
        }
        if self.file.is_none() {
            self.open().ok()?;
            self.reopened();
        }
        let len = 17 + line.len() as u64;
        if let Rotation::BySize { size, files, compress } = self.rotation
            && self.size > 0
            && self.size + len > size
        {
            self.rotate(files, compress);
            if self.file.is_none() && self.open().is_err() {
                return None;
            }
        }
        let at = Mark { file: self.rotations, offset: self.size };
        encode(&mut self.buf, stream, time, line);
        self.size += len;
        Some(at)
    }

    /// Queues a record for each follower with room for it. One without
    /// room reads on from the files, starting with this record (`at`), so
    /// a slow reader holds up nothing and is held in no more memory.
    fn feed(&mut self, rec: &Record, at: Option<Mark>) {
        let file = self.file.as_ref();
        self.followers.retain(|weak| {
            let Some(feed) = weak.upgrade() else { return false };
            let mut s = feed.lock();
            if s.from_files.is_some() || s.end.is_some() {
                return true;
            }
            let size = rec.data.len() + 17;
            if s.bytes + size <= FOLLOW_BYTES {
                s.bytes += size;
                s.records.push_back(rec.clone());
            } else if let (Some(at), Some(file)) = (at, file.and_then(|f| f.try_clone().ok())) {
                s.behind = Some((at, file));
                s.from_files = Some(at.file);
            } else {
                // Nowhere to read on from: the stream ends.
                s.end = Some(End::AfterQueue);
            }
            drop(s);
            feed.changed.notify_all();
            true
        });
    }

    /// Follows what is kept from now on; `me` is this log, which a reader
    /// that falls behind reads on from.
    pub fn follow(&mut self, me: &Arc<Mutex<Log>>) -> Follow {
        let feed = Arc::new(Feed::default());
        self.followers.push(Arc::downgrade(&feed));
        Follow { log: me.clone(), feed, dir: self.dir.clone(), reading: None, batch: VecDeque::new() }
    }

    /// Ends every follower's stream. One reading from the files reads up to
    /// the end of what is kept now first, unless `now`; the files it has
    /// still to read are opened for it now, as they may be removed next.
    fn end_followers(&mut self, now: bool) {
        let here = (!now && self.file.is_some()).then_some(Mark { file: self.rotations, offset: self.size });
        let followers: Vec<_> = self.followers.drain(..).filter_map(|w| w.upgrade()).collect();
        for feed in followers {
            let mut s = feed.lock();
            s.end = Some(match (here, s.from_files) {
                (Some(here), Some(file)) => {
                    s.rest = self.files_since(file);
                    End::At(here)
                }
                _ => End::AfterQueue,
            });
            drop(s);
            feed.changed.notify_all();
        }
    }

    /// The file was opened again after a write failed. The records in what
    /// failed were lost, and the next starts where the last that was kept
    /// ends. A follower reading from the files further on than that, where
    /// the lost records were, reads on from there instead.
    fn reopened(&mut self) {
        let at = Mark { file: self.rotations, offset: self.size };
        let file = self.file.as_ref();
        self.followers.retain(|weak| {
            let Some(feed) = weak.upgrade() else { return false };
            let mut s = feed.lock();
            if s.from_files.is_none() || s.behind.as_ref().is_some_and(|(m, _)| *m <= at) {
                return true;
            }
            match file.and_then(|f| f.try_clone().ok()) {
                Some(f) => s.behind = Some((at, f)),
                None => s.end = Some(End::AfterQueue),
            }
            drop(s);
            feed.changed.notify_all();
            true
        });
    }

    /// The files that came after the one `file` rotations in, oldest first,
    /// each with the rotations before it. Those rotated away are left out.
    fn files_since(&self, file: u64) -> VecDeque<(u64, Kept)> {
        let newer = self.rotations.saturating_sub(file).min(MAX_FILES as u64 + 1) as u32;
        (0..newer)
            .rev()
            .filter_map(|i| {
                let kept = match File::open(self.file_path(i)) {
                    Ok(f) => Kept::Plain(f, 0),
                    Err(_) if i > 0 => Kept::Gzipped(File::open(self.gzipped_path(i)).ok()?),
                    Err(_) => return None,
                };
                Some((self.rotations - u64::from(i), kept))
            })
            .collect()
    }

    /// Writes what is buffered (no fsync).
    pub fn flush(&mut self) {
        self.flushed = Instant::now();
        if self.buf.is_empty() {
            return;
        }
        let Some(f) = self.file.as_mut() else {
            self.buf.clear();
            return;
        };
        if let Err(e) = f.write_all(&self.buf) {
            crate::diag::warn!("writing container log failed", dir = self.dir.display(), error = e);
            // Start again from what is on disk.
            self.file = None;
        }
        self.buf.clear();
    }

    /// Ends every `docker logs -f` and closes a remote destination: the
    /// container stopped. A line it left unended is kept as it is, as
    /// Docker's copier logs what it has at the end of a stream.
    pub fn end_follow(&mut self) {
        let time = now_ns();
        for stream in [Stream::Stdout, Stream::Stderr] {
            let rest = std::mem::take(&mut self.partial[slot(stream)]);
            if rest.is_empty() {
                continue;
            }
            if let Some(sink) = &self.remote {
                sink.send_last(Record { stream, time, data: rest.clone() });
            }
            self.keep(stream, time, &[rest]);
        }
        self.end_followers(false);
        self.close_remote();
        self.flush();
    }

    /// Deletes the files: the container is gone.
    pub fn remove(&mut self) {
        self.gone = true;
        self.wait_for_compression();
        self.partial = [Vec::new(), Vec::new()];
        self.close_remote();
        self.wait_for_drain();
        self.end_followers(true);
        self.buf.clear();
        self.file = None;
        if let Err(e) = fs::remove_dir_all(&self.dir)
            && e.kind() != io::ErrorKind::NotFound {
                crate::diag::warn!("removing container log failed", dir = self.dir.display(), error = e);
            }
    }

    /// Everything kept so far. With [`Log::follow`] under the same lock,
    /// nothing is missed or sent twice. The files are opened now, so
    /// rotation later does not move them under the reader.
    pub fn snapshot(&mut self) -> Snapshot {
        self.flush();
        let mut files = Vec::new();
        if self.off || self.gone {
            return Snapshot { files, dir: self.dir.clone() };
        }
        let rotated = (1..).take_while(|&i| self.file_path(i).exists() || self.gzipped_path(i).exists()).count() as u32;
        for i in (0..=rotated).rev() {
            let plain = File::open(self.file_path(i)).and_then(|f| Ok((f.metadata()?.len(), f)));
            match plain {
                Ok((len, f)) => {
                    let len = if i == 0 && self.file.is_some() { self.size.min(len) } else { len };
                    files.push(Kept::Plain(f, len));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound && i > 0 => {
                    if let Ok(f) = File::open(self.gzipped_path(i)) {
                        files.push(Kept::Gzipped(f));
                    }
                }
                Err(_) => {}
            }
        }
        Snapshot { files, dir: self.dir.clone() }
    }

    fn file_path(&self, i: u32) -> PathBuf {
        if i == 0 { self.dir.join(FILE) } else { self.dir.join(format!("{FILE}.{i}")) }
    }

    fn gzipped_path(&self, i: u32) -> PathBuf {
        self.dir.join(format!("{FILE}.{i}.gz"))
    }

    fn rotated_path(&self, i: u32, compress: bool) -> PathBuf {
        if compress { self.gzipped_path(i) } else { self.file_path(i) }
    }

    fn wait_for_compression(&mut self) {
        if let Some(job) = self.compressing.take()
            && job.join().is_err()
        {
            crate::diag::warn!("compressing a rotated container log panicked", dir = self.dir.display());
        }
    }

    fn open(&mut self) -> io::Result<()> {
        let open = || -> io::Result<File> {
            fs::create_dir_all(&self.dir)?;
            let f = OpenOptions::new().create(true).append(true).read(true).open(self.dir.join(FILE))?;
            // A crash can leave half a record at the end: cut it off, so
            // what is appended next can be read.
            let len = f.metadata()?.len();
            let good = valid_end(&f, len);
            if good != len {
                f.set_len(good)?;
            }
            Ok(f)
        };
        match open() {
            Ok(f) => {
                self.size = f.metadata().map(|m| m.len()).unwrap_or(0);
                self.file = Some(f);
                Ok(())
            }
            Err(e) => {
                crate::diag::warn!("opening container log failed", dir = self.dir.display(), error = e.to_string());
                Err(e)
            }
        }
    }

    /// `container.log` → `.1` → `.2` …, dropping the oldest; with one file,
    /// it starts over. With `compress` the files that rotated out are
    /// `.N.gz`, and `.1` is gzipped on a thread of its own, as Docker's
    /// logger does it, before the next rotation.
    fn rotate(&mut self, files: u32, compress: bool) {
        self.flush();
        self.rotations += 1;
        self.file = None;
        self.size = 0;
        self.wait_for_compression();
        if files <= 1 {
            let _ = fs::remove_file(self.file_path(0));
            return;
        }
        if compress && self.file_path(1).exists() {
            compress_rotated(&self.file_path(1), &self.gzipped_path(1));
        }
        let _ = fs::remove_file(self.rotated_path(files - 1, compress));
        for i in (1..files - 1).rev() {
            let _ = fs::rename(self.rotated_path(i, compress), self.rotated_path(i + 1, compress));
        }
        let rotated = self.file_path(1);
        if fs::rename(self.file_path(0), &rotated).is_err() || !compress {
            return;
        }
        let gzipped = self.gzipped_path(1);
        self.compressing = Some(std::thread::spawn(move || compress_rotated(&rotated, &gzipped)));
    }
}

/// Takes a chunk of a container's output that arrived on `carrier`, as
/// [`keep`] and [`Unsent::send`] do one after the other.
#[cfg(test)]
pub fn take(log: &Mutex<Log>, stream: Stream, time: u64, data: &[u8], carrier: Carrier) {
    if let Some(unsent) = keep(log, stream, time, data) {
        unsent.send(carrier);
    }
}

/// Takes a chunk of a container's output: each line it completes goes to
/// the local copy and its followers. Returns what is still to go to the
/// remote destination, if there is one.
pub fn keep(log: &Mutex<Log>, stream: Stream, time: u64, data: &[u8]) -> Option<Unsent> {
    let mut log = log.lock().unwrap_or_else(|e| e.into_inner());
    let records = log.complete(stream, data);
    log.keep(stream, time, &records);
    let sink = log.remote.clone()?;
    Some(Unsent { sink, stream, time, records })
}

/// Lines for a remote destination.
pub struct Unsent {
    sink: Arc<remote::Sink>,
    stream: Stream,
    time: u64,
    records: Vec<Vec<u8>>,
}

impl Unsent {
    /// Sends them. A destination in `mode=blocking` can make this wait for
    /// it, with no lock held, so `docker logs`, a stop and every other
    /// container carry on meanwhile.
    pub fn send(self, carrier: Carrier) {
        for data in self.records {
            self.sink.send(Record { stream: self.stream, time: self.time, data }, carrier);
        }
    }
}

/// Where a record starts: in the file that came after `file` rotations,
/// at `offset`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Mark {
    file: u64,
    offset: u64,
}

/// How a follower's stream ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// Once the records queued for it are read.
    AfterQueue,
    /// Once it has read the files up to here: it was reading from them
    /// when the container stopped.
    At(Mark),
}

/// What a log shares with one `docker logs -f` reader.
#[derive(Debug, Default)]
struct Feed {
    state: Mutex<FeedState>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct FeedState {
    records: VecDeque<Record>,
    /// What `records` hold, bounded by [`FOLLOW_BYTES`].
    bytes: usize,
    /// The reader fell behind: after the queued records it reads on from
    /// the files, from this record in this file. It takes them. Set again
    /// while it reads them, it reads on from here if it is further on.
    behind: Option<(Mark, File)>,
    /// Reading from the files since the one that came after this many
    /// rotations, so sent nothing until it catches up.
    from_files: Option<u64>,
    /// The files after that one, opened as the stream was ended.
    rest: VecDeque<(u64, Kept)>,
    end: Option<End>,
}

impl Feed {
    fn lock(&self) -> MutexGuard<'_, FeedState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl FeedState {
    fn pop(&mut self) -> Option<Record> {
        let r = self.records.pop_front()?;
        self.bytes -= r.data.len() + 17;
        Some(r)
    }
}

/// A `docker logs -f` reader's live records: queued as they are kept, and
/// once it falls behind, read from the files until it has caught up.
pub struct Follow {
    log: Arc<Mutex<Log>>,
    feed: Arc<Feed>,
    dir: PathBuf,
    reading: Option<Reading>,
    batch: VecDeque<Record>,
}

/// Where a reader that fell behind is in the files.
struct Reading {
    file: File,
    /// The file it reads and the next record's offset in it.
    at: Mark,
    /// The files that came after it, once it has rotated away.
    next: VecDeque<(u64, Kept)>,
}

impl Follow {
    #[cfg(test)]
    fn recv(&mut self) -> Option<Record> {
        self.recv_while(|| true)
    }

    /// The next record, waiting for it; `None` once the stream is over, or
    /// once `wanted`, asked every second there is none, says no.
    pub fn recv_while(&mut self, wanted: impl Fn() -> bool) -> Option<Record> {
        loop {
            if let Some(r) = self.batch.pop_front() {
                return Some(r);
            }
            if self.reading.is_some() {
                if !self.read_on() {
                    return None;
                }
                continue;
            }
            let mut s = self.feed.lock();
            loop {
                if let Some(r) = s.pop() {
                    return Some(r);
                }
                if let Some((at, file)) = s.behind.take() {
                    self.reading = Some(Reading { file, at, next: VecDeque::new() });
                    break;
                }
                if s.end.is_some() {
                    return None;
                }
                let waited;
                (s, waited) = self.feed.changed.wait_timeout(s, Duration::from_secs(1)).unwrap_or_else(|e| e.into_inner());
                if waited.timed_out() && !wanted() {
                    return None;
                }
            }
        }
    }

    /// The next record if one is ready now.
    pub fn try_recv(&mut self) -> Option<Record> {
        if let Some(r) = self.batch.pop_front() {
            return Some(r);
        }
        if self.reading.is_some() {
            return None;
        }
        self.feed.lock().pop()
    }

    /// One step of reading from the files: a batch of records, the next
    /// file, or back to queued records once there is nothing left to read.
    /// False once the stream is over.
    fn read_on(&mut self) -> bool {
        let r = self.reading.as_mut().expect("reading from the files");
        let end = {
            let mut s = self.feed.lock();
            if let Some((at, file)) = s.behind.take()
                && r.at > at
            {
                *r = Reading { file, at, next: VecDeque::new() };
            }
            s.end
        };
        let limit = match end {
            Some(End::AfterQueue) => return false,
            Some(End::At(m)) if m.file < r.at.file => return false,
            Some(End::At(m)) if m.file == r.at.file => m.offset,
            _ => u64::MAX,
        };
        let (records, offset) = read_records(&r.file, r.at.offset, limit);
        r.at.offset = offset;
        if !records.is_empty() {
            self.batch.extend(records);
            return true;
        }
        if let Some((file, kept)) = r.next.pop_front() {
            if let Some((f, _)) = kept.into_readable(&self.dir) {
                r.file = f;
                r.at = Mark { file, offset: 0 };
            }
            return true;
        }
        // At the end of what this file has: has it more, has it rotated, or
        // has the reader caught up? Asked under the log's lock, so nothing
        // kept meanwhile is missed or read twice.
        let mut log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        log.flush();
        let mut s = self.feed.lock();
        let len = r.file.metadata().map_or(0, |m| m.len());
        match s.end {
            Some(End::AfterQueue) => return false,
            Some(End::At(m)) if m.file < r.at.file || (m.file == r.at.file && r.at.offset >= m.offset.min(len)) => return false,
            Some(End::At(m)) if m.file == r.at.file => return true,
            _ => {}
        }
        if log.rotations == r.at.file {
            // Caught up with what is kept, or with what could be: the file
            // is not open after a write failed.
            if r.at.offset >= log.size || log.file.is_none() {
                s.from_files = None;
                self.reading = None;
            }
            return true;
        }
        let rest = std::mem::take(&mut s.rest);
        r.next = if rest.is_empty() { log.files_since(r.at.file) } else { rest.into_iter().filter(|(file, _)| *file > r.at.file).collect() };
        if r.next.is_empty() {
            // Nothing newer on disk: the file after the rotation is not
            // written yet.
            if s.end.is_some() {
                return false;
            }
            s.from_files = None;
            self.reading = None;
        }
        true
    }
}

/// The whole records in `f` from `from`, up to `limit` and about
/// [`READ_AHEAD`] at a time, and where the next one starts. A record that
/// does not add up ends the file: its offset comes back as `u64::MAX`.
fn read_records(f: &File, from: u64, limit: u64) -> (Vec<Record>, u64) {
    let want = limit.saturating_sub(from).min(READ_AHEAD) as usize;
    let mut buf = vec![0u8; want];
    let mut have = 0;
    while have < want {
        match f.read_at(&mut buf[have..], from + have as u64) {
            Ok(0) => break,
            Ok(n) => have += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    let mut records = Vec::new();
    let mut at = 0;
    while have - at >= 4 {
        let n = u32::from_be_bytes(buf[at..at + 4].try_into().expect("4 bytes"));
        let total = n as usize + 8;
        let sized = (9..=MAX_RECORD).contains(&n);
        if sized && have - at < total {
            break;
        }
        let rec = &buf[at..at + total.min(have - at)];
        let stream = if sized && rec[total - 4..] == n.to_be_bytes() { stream_of(rec[4]) } else { None };
        let Some(stream) = stream else {
            return if records.is_empty() { (records, u64::MAX) } else { (records, from + at as u64) };
        };
        let time = u64::from_be_bytes(rec[5..13].try_into().expect("8 bytes"));
        records.push(Record { stream, time, data: rec[13..total - 4].to_vec() });
        at += total;
    }
    (records, from + at as u64)
}

/// Where a file's records end: its length if the last one is whole, else
/// the end of the last whole record found reading from the start.
fn valid_end(f: &File, len: u64) -> u64 {
    if len == 0 {
        return 0;
    }
    if len >= 8 {
        let mut t = [0u8; 4];
        let mut h = [0u8; 4];
        if f.read_exact_at(&mut t, len - 4).is_ok() {
            let n = u32::from_be_bytes(t);
            if (9..=MAX_RECORD).contains(&n) && u64::from(n) + 8 <= len {
                let start = len - 8 - u64::from(n);
                if f.read_exact_at(&mut h, start).is_ok() && h == t {
                    return len;
                }
            }
        }
    }
    let Ok(f) = f.try_clone() else { return len };
    let mut r = Reader { files: vec![(f, len, 0)], cur: None, pos: 0 };
    while r.next().is_some() {}
    r.pos
}

fn compress_rotated(from: &Path, to: &Path) {
    if let Err(e) = gzip_file(from, to) {
        crate::diag::warn!("compressing a rotated container log failed", file = from.display(), error = e);
        let _ = fs::remove_file(to);
    }
}

fn gzip_file(from: &Path, to: &Path) -> io::Result<()> {
    let mut src = File::open(from)?;
    let mut gz = flate2::write::GzEncoder::new(File::create(to)?, flate2::Compression::default());
    io::copy(&mut src, &mut gz)?;
    gz.finish()?.sync_all()?;
    fs::remove_file(from)
}

#[derive(Debug)]
enum Kept {
    Plain(File, u64),
    Gzipped(File),
}

impl Kept {
    fn readable(&mut self, dir: &Path) -> Option<(&File, u64)> {
        if let Kept::Gzipped(f) = self {
            let unpacked = gunzip_unlinked(f, dir).inspect_err(|e| crate::diag::warn!("reading a gzipped container log failed", dir = dir.display(), error = e)).ok()?;
            *self = unpacked;
        }
        match self {
            Kept::Plain(f, len) => Some((f, *len)),
            Kept::Gzipped(_) => None,
        }
    }

    fn into_readable(mut self, dir: &Path) -> Option<(File, u64)> {
        self.readable(dir)?;
        match self {
            Kept::Plain(f, len) => Some((f, len)),
            Kept::Gzipped(_) => None,
        }
    }
}

fn gunzip_unlinked(gz: &File, dir: &Path) -> io::Result<Kept> {
    static READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = dir.join(format!(".reading-{}-{n}", std::process::id()));
    let mut out = OpenOptions::new().read(true).write(true).create_new(true).open(&path)?;
    fs::remove_file(&path)?;
    let len = io::copy(&mut flate2::read::GzDecoder::new(gz), &mut out)?;
    io::Seek::rewind(&mut out)?;
    Ok(Kept::Plain(out, len))
}

/// A container's files as they were when `docker logs` asked, oldest first,
/// each with how much of it to read; a gzipped one is unpacked when read.
pub struct Snapshot {
    files: Vec<Kept>,
    dir: PathBuf,
}

impl Snapshot {
    /// The records from the `n`th last on, or all of them if `n` is `None`.
    /// The start is found walking back from the end, reading only the
    /// records' length fields, so a short tail of a big log is cheap.
    pub fn tail(mut self, n: Option<usize>) -> Reader {
        let mut start = (0, 0);
        if let Some(n) = n {
            start = (self.files.len(), 0);
            let mut left = n;
            'files: for i in (0..self.files.len()).rev() {
                if left == 0 {
                    break;
                }
                let Some((f, len)) = self.files[i].readable(&self.dir) else { continue };
                let starts = match back_starts(f, len, left) {
                    Some(s) => s,
                    // Not walkable backwards: read it forwards.
                    None => forward_starts(f, len),
                };
                if starts.len() >= left {
                    start = (i, starts[starts.len() - left]);
                    break 'files;
                }
                left -= starts.len();
                start = (i, 0);
            }
        }
        let (i, off) = start;
        let dir = self.dir;
        let files = self.files.into_iter().skip(i).filter_map(|k| k.into_readable(&dir)).enumerate().map(|(j, (f, l))| (f, l, if j == 0 { off } else { 0 })).collect();
        Reader { files, cur: None, pos: 0 }
    }
}

const BLOCK: u64 = 64 << 10;

/// The start offsets of up to the last `want` records of a file, in file
/// order; `None` if a length does not add up.
fn back_starts(f: &File, len: u64, want: usize) -> Option<Vec<u64>> {
    let mut block: Vec<u8> = Vec::new();
    let mut block_at = 0u64;
    let mut read_u32 = |pos: u64| -> Option<u32> {
        if pos < block_at || pos + 4 > block_at + block.len() as u64 {
            let end = (pos + 4).min(len);
            let from = end.saturating_sub(BLOCK);
            block.resize((end - from) as usize, 0);
            f.read_exact_at(&mut block, from).ok()?;
            block_at = from;
        }
        let i = (pos - block_at) as usize;
        Some(u32::from_be_bytes(block[i..i + 4].try_into().ok()?))
    };
    let mut starts = Vec::new();
    let mut pos = len;
    while pos > 0 && starts.len() < want {
        if pos < 8 {
            return None;
        }
        let n = read_u32(pos - 4)?;
        if !(9..=MAX_RECORD).contains(&n) || u64::from(n) + 8 > pos {
            return None;
        }
        let start = pos - 8 - u64::from(n);
        if read_u32(start)? != n {
            return None;
        }
        starts.push(start);
        pos = start;
    }
    starts.reverse();
    Some(starts)
}

fn forward_starts(f: &File, len: u64) -> Vec<u64> {
    let Ok(f) = f.try_clone() else { return Vec::new() };
    let mut r = Reader { files: vec![(f, len, 0)], cur: None, pos: 0 };
    let mut starts = Vec::new();
    loop {
        let at = r.pos;
        if r.next().is_none() {
            break;
        }
        starts.push(at);
    }
    starts
}

/// Reads records forwards through a snapshot's files.
pub struct Reader {
    /// (file, length to read, offset to start at), the next file first.
    files: Vec<(File, u64, u64)>,
    cur: Option<(io::Take<BufReader<File>>, u64)>,
    /// Offset in the current file after the last whole record.
    pos: u64,
}

impl Iterator for Reader {
    type Item = Record;

    fn next(&mut self) -> Option<Record> {
        loop {
            if self.cur.is_none() {
                if self.files.is_empty() {
                    return None;
                }
                let (f, len, off) = self.files.remove(0);
                let mut r = BufReader::with_capacity(64 << 10, f);
                if off > 0 && std::io::Seek::seek(&mut r, io::SeekFrom::Start(off)).is_err() {
                    continue;
                }
                self.pos = off;
                self.cur = Some((r.take(len.saturating_sub(off)), len));
            }
            let (r, _) = self.cur.as_mut().expect("set");
            match read_record(r) {
                Some(rec) => {
                    self.pos += 17 + rec.data.len() as u64;
                    return Some(rec);
                }
                // The end of this file, or a torn record: on to the next.
                None => self.cur = None,
            }
        }
    }
}

fn read_record(r: &mut impl Read) -> Option<Record> {
    let mut head = [0u8; 13];
    r.read_exact(&mut head).ok()?;
    let n = u32::from_be_bytes(head[..4].try_into().ok()?);
    if !(9..=MAX_RECORD).contains(&n) {
        return None;
    }
    let stream = stream_of(head[4])?;
    let time = u64::from_be_bytes(head[5..13].try_into().ok()?);
    let mut data = vec![0u8; n as usize - 9];
    r.read_exact(&mut data).ok()?;
    let mut tail = [0u8; 4];
    r.read_exact(&mut tail).ok()?;
    (u32::from_be_bytes(tail) == n).then_some(Record { stream, time, data })
}

/// `since`/`until` as the CLI sends them, Unix seconds with an optional
/// fraction (`1700000000.123456789`), in nanoseconds: None for no bound
/// (empty or 0), 0 for a time before the epoch. The error is Docker's.
pub fn parse_time(s: &str) -> Result<Option<u64>, String> {
    if s.is_empty() {
        return Ok(None);
    }
    let t = super::time::unix_timestamp(s).map_err(|e| format!("invalid timestamp {s:?}: {e}"))?;
    Ok(match t.unix_nanos() {
        Some(0) => None,
        Some(n) => Some(n),
        None => Some(0),
    })
}

/// `tail`: a number of lines, or everything (`all`, empty, or anything
/// that is not a number, as Docker reads it).
pub fn parse_tail(s: Option<&str>) -> Option<usize> {
    s.and_then(|s| s.trim().parse::<i64>().ok()).filter(|&n| n >= 0).map(|n| n as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// A chunk of output kept as [`take`] keeps it, for a log with no remote destination.
    fn append(log: &mut Log, stream: Stream, time: u64, data: &[u8]) {
        let records = log.complete(stream, data);
        log.keep(stream, time, &records);
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ctrs-logtest-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    fn config(size: &str, files: &str) -> LogConfig {
        let mut c = LogConfig::default();
        c.config.insert("max-size".into(), size.into());
        c.config.insert("max-file".into(), files.into());
        c
    }

    fn text(r: impl Iterator<Item = Record>) -> String {
        r.map(|r| String::from_utf8(r.data).unwrap()).collect()
    }

    #[test]
    fn sizes_and_options() {
        assert_eq!(parse_size("10m"), Some(10 << 20));
        assert_eq!(parse_size("20MB"), Some(20 << 20));
        assert_eq!(parse_size("1.5k"), Some(1536));
        assert_eq!(parse_size("2048"), Some(2048));
        assert_eq!(parse_size("1g"), Some(1 << 30));
        assert_eq!(parse_size("10x"), None);
        assert_eq!(go_units_size("10m", 1000), Ok(10_000_000));
        assert_eq!(go_units_size("1.5k", 1000), Ok(1500));
        assert_eq!(go_units_size("10 MB", 1000), Ok(10_000_000));
        assert_eq!(go_units_size("2KiB", 1000), Ok(2000));
        assert_eq!(go_units_size("bogus", 1000), Err("invalid size: 'bogus'".into()));
        assert_eq!(go_units_size("-1", 1000), Err("invalid size: '-1'".into()));
        assert_eq!(go_units_size("1x", 1000), Err("invalid suffix: 'x'".into()));
        assert_eq!(go_units_size("1kbb", 1000), Err("invalid suffix: 'kbb'".into()));
        assert_eq!(go_units_size("", 1000), Err("invalid size: ''".into()));
        assert!(config("1m", "0").rotation().is_err());
        assert!(config("big", "2").rotation().is_err());
        assert_eq!(LogConfig::from_host(&serde_json::Value::Null).unwrap(), LogConfig::default());
        assert!(!LogConfig::from_host(&serde_json::json!({"Type": "none"})).unwrap().readable());
    }

    #[test]
    fn files_rotate_as_dockers_drivers_rotate_them() {
        let rotation = |kind: &str, opts: serde_json::Value| host(kind, opts).and_then(|c| c.rotation());
        assert_eq!(rotation("json-file", serde_json::json!({})), Ok(Rotation::Never));
        assert_eq!(rotation("json-file", serde_json::json!({"max-file": "3"})), Ok(Rotation::Never), "max-file alone changes nothing");
        assert_eq!(rotation("json-file", serde_json::json!({"max-size": "10m"})), Ok(Rotation::BySize { size: 10_000_000, files: 1, compress: false }));
        assert_eq!(rotation("json-file", serde_json::json!({"max-size": "1k", "max-file": "3"})), Ok(Rotation::BySize { size: 1000, files: 3, compress: false }));
        assert_eq!(rotation("json-file", serde_json::json!({"max-size": "1k", "max-file": "2", "compress": "true"})), Ok(Rotation::BySize { size: 1000, files: 2, compress: true }));
        assert_eq!(rotation("local", serde_json::json!({})), Ok(Rotation::BySize { size: 20 << 20, files: 5, compress: true }));
        assert_eq!(rotation("local", serde_json::json!({"max-size": "1m"})), Ok(Rotation::BySize { size: 1_000_000, files: 5, compress: true }));
        assert_eq!(rotation("local", serde_json::json!({"max-size": "0"})), Ok(Rotation::BySize { size: 0, files: 5, compress: true }));
        assert_eq!(rotation("local", serde_json::json!({"max-file": "0", "compress": "false"})), Ok(Rotation::BySize { size: 20 << 20, files: 0, compress: false }));
        let cache = serde_json::json!({"syslog-address": "udp://x:514", "cache-max-size": "10k", "cache-max-file": "2"});
        assert_eq!(rotation("syslog", cache), Ok(Rotation::BySize { size: 20 << 20, files: 5, compress: true }), "Docker's local copy ignores its cache- bounds");
    }

    #[test]
    fn option_values_are_the_loggers_to_refuse_when_it_starts() {
        let refused = [
            ("json-file", serde_json::json!({"compress": "true"}), "compress cannot be true when max-file is less than 2 or max-size is not set"),
            ("json-file", serde_json::json!({"max-size": "1k", "compress": "true"}), "compress cannot be true when max-file is less than 2 or max-size is not set"),
            ("json-file", serde_json::json!({"max-size": "0"}), "max-size must be a positive number"),
            ("json-file", serde_json::json!({"max-size": "bogus"}), "invalid size: 'bogus'"),
            ("json-file", serde_json::json!({"max-size": "-1"}), "invalid size: '-1'"),
            ("json-file", serde_json::json!({"max-file": "0"}), "max-file cannot be less than 1"),
            ("json-file", serde_json::json!({"max-file": "x"}), "strconv.Atoi: parsing \"x\": invalid syntax"),
            ("json-file", serde_json::json!({"max-file": "99999999999999999999"}), "strconv.Atoi: parsing \"99999999999999999999\": value out of range"),
            ("json-file", serde_json::json!({"compress": "x"}), "strconv.ParseBool: parsing \"x\": invalid syntax"),
            ("local", serde_json::json!({"max-file": "1"}), "compression cannot be enabled when max file count is 1"),
            ("local", serde_json::json!({"max-file": "0"}), "compression cannot be enabled when max file count is 1"),
            ("local", serde_json::json!({"max-file": "-1", "compress": "false"}), "max-file must not be negative"),
            ("local", serde_json::json!({"max-size": "-1"}), "invalid value for max-size: -1: invalid size: '-1'"),
            ("local", serde_json::json!({"max-size": "bogus"}), "invalid value for max-size: bogus: invalid size: 'bogus'"),
            ("local", serde_json::json!({"max-file": "x"}), "invalid value for max-file: x: strconv.Atoi: parsing \"x\": invalid syntax"),
            ("local", serde_json::json!({"compress": "x"}), "invalid boolean value for compress: strconv.ParseBool: parsing \"x\": invalid syntax"),
        ];
        for (kind, opts, why) in refused {
            let config = host(kind, opts.clone()).unwrap_or_else(|e| panic!("{kind} {opts} refused at create: {e}"));
            assert_eq!(config.rotation(), Err(why.to_owned()), "{kind} {opts}");
            let mut log = Log::new(tmp("refused-at-start"), &config);
            assert_eq!(log.connect(&config, &ctx()), Err(why.to_owned()), "{kind} {opts}");
        }
    }

    #[test]
    fn log_path_is_json_files_once_its_logger_has_started() {
        let started = |kind: &str| {
            let config = host(kind, serde_json::json!({})).unwrap();
            let mut log = Log::new(tmp(&format!("log-path-{kind}")), &config);
            let before = log.path();
            log.connect(&config, &ctx()).unwrap();
            (before, log.path())
        };
        let (before, after) = started("json-file");
        assert_eq!(before, "");
        assert!(after.ends_with("/container.log") && Path::new(&after).exists(), "{after}");
        assert_eq!(started("local"), (String::new(), String::new()));
        assert_eq!(started("none"), (String::new(), String::new()));
    }

    #[test]
    fn a_compression_cut_short_is_finished_before_the_next_rotation() {
        let d = tmp("gzip-cut-short");
        let config = host("json-file", serde_json::json!({"max-size": "1k", "max-file": "3", "compress": "true"})).unwrap();
        let mut old = Log::new(d.clone(), &config);
        old.connect(&config, &ctx()).unwrap();
        append(&mut old, Stream::Stdout, 1, b"kept-through-a-restart\n");
        old.flush();
        drop(old);
        fs::rename(d.join("container.log"), d.join("container.log.1")).unwrap();
        fs::write(d.join("container.log.1.gz"), b"\x1f\x8b half").unwrap();
        let mut log = Log::new(d.clone(), &config);
        log.connect(&config, &ctx()).unwrap();
        for i in 0..80u64 {
            append(&mut log, Stream::Stdout, i, format!("line-{i}\n").as_bytes());
        }
        log.flush();
        log.wait_for_compression();
        assert!(!d.join("container.log.1").exists());
        let kept: Vec<Vec<u8>> = log.snapshot().tail(None).map(|r| r.data).collect();
        assert_eq!(kept.first().map(Vec::as_slice), Some(&b"kept-through-a-restart\n"[..]));
        assert_eq!(kept.last().map(Vec::as_slice), Some(&b"line-79\n"[..]));
    }

    #[test]
    fn rotated_files_are_gzipped_and_still_read() {
        let d = tmp("gzipped");
        let config = host("json-file", serde_json::json!({"max-size": "1k", "max-file": "3", "compress": "true"})).unwrap();
        let mut log = Log::new(d.clone(), &config);
        log.connect(&config, &ctx()).unwrap();
        for i in 0..400u64 {
            append(&mut log, Stream::Stdout, i, format!("line-{i}\n").as_bytes());
        }
        log.flush();
        log.wait_for_compression();
        let mut names: Vec<String> = fs::read_dir(&d).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        assert_eq!(names, ["container.log", "container.log.1.gz", "container.log.2.gz"]);
        let mut unpacked = Vec::new();
        flate2::read::GzDecoder::new(File::open(d.join("container.log.1.gz")).unwrap()).read_to_end(&mut unpacked).unwrap();
        assert!(unpacked.windows(5).any(|w| w == b"line-"), "the gzipped file holds records");
        let kept: Vec<u64> = log.snapshot().tail(None).map(|r| String::from_utf8(r.data).unwrap().trim_start_matches("line-").trim_end().parse().unwrap()).collect();
        assert_eq!(kept.last(), Some(&399));
        assert!(kept.windows(2).all(|w| w[1] == w[0] + 1), "{kept:?}");
        assert!(kept.len() > 1000 / 26, "more than the current file's records, so the gzipped ones were read");
        let tail: Vec<Vec<u8>> = log.snapshot().tail(Some(kept.len() - 1)).map(|r| r.data).collect();
        assert_eq!(tail.len(), kept.len() - 1);
        assert_eq!(fs::read_dir(&d).unwrap().count(), 3, "reading leaves no unpacked copy behind");
    }

    #[test]
    fn json_file_without_max_size_keeps_everything() {
        let d = tmp("unbounded");
        let mut log = Log::new(d.clone(), &LogConfig::default());
        let line = [vec![b'y'; MAX_LINE - 1], vec![b'\n']].concat();
        let n = 3000;
        for i in 0..n {
            append(&mut log, Stream::Stdout, i, &line);
        }
        log.flush();
        assert!(n as usize * line.len() > 40 << 20);
        assert!(!d.join("container.log.1").exists());
        let all: Vec<Record> = log.snapshot().tail(None).collect();
        assert_eq!(all.len(), n as usize);
        assert!(all.iter().enumerate().all(|(i, r)| r.time == i as u64 && r.data == line));
        log.remove();
    }

    #[test]
    fn files_rotated_before_are_read_with_the_rest() {
        let d = tmp("rotated-before");
        let mut log = Log::new(d.clone(), &config("1k", "3"));
        for i in 0..100 {
            append(&mut log, Stream::Stdout, i, format!("line {i}\n").as_bytes());
        }
        log.flush();
        let before: Vec<Record> = log.snapshot().tail(None).collect();
        assert!(d.join("container.log.2").exists());
        drop(log);
        let mut log = Log::new(d.clone(), &LogConfig::default());
        append(&mut log, Stream::Stdout, 100, b"after\n");
        let after: Vec<Record> = log.snapshot().tail(None).collect();
        assert_eq!(after.len(), before.len() + 1);
        assert_eq!(after[..before.len()], before[..]);
        log.remove();
    }

    fn host(kind: &str, opts: serde_json::Value) -> Result<LogConfig, String> {
        LogConfig::from_host(&serde_json::json!({"Type": kind, "Config": opts}))
    }

    #[test]
    fn the_listed_drivers_are_the_ones_a_container_can_use() {
        let listed: Vec<&str> = drivers().collect();
        assert_eq!(listed, ["fluentd", "gelf", "json-file", "local", "syslog"], "sorted, without none");
        let known = |driver: &str| host(driver, serde_json::json!({})).map_or_else(|e| !e.contains("not found") && !e.contains("not supported"), |_| true);
        for driver in listed.iter().chain(&["none"]) {
            assert!(known(driver), "{driver}");
        }
        for driver in UNSUPPORTED.iter().chain(&["nope"]) {
            assert!(!known(driver), "{driver}");
        }
    }

    #[test]
    fn drivers_and_options_are_checked_as_docker_checks_them() {
        let syslog = host("syslog", serde_json::json!({"syslog-address": "udp://x:514", "tag": "{{.Name}}"})).unwrap();
        assert!(syslog.remote() && syslog.readable(), "a remote driver keeps a local copy");
        assert!(!host("gelf", serde_json::json!({"gelf-address": "udp://x:1", "cache-disabled": "true"})).unwrap().readable());
        let refused = |kind: &str, opts: serde_json::Value| host(kind, opts).unwrap_err();
        assert_eq!(refused("syslog", serde_json::json!({"foo": "bar"})), "unknown log opt 'foo' for syslog log driver");
        assert_eq!(refused("json-file", serde_json::json!({"foo": "bar"})), "unknown log opt 'foo' for json-file log driver");
        assert_eq!(refused("local", serde_json::json!({"tag": "x"})), "unknown log opt 'tag' for log driver local");
        assert_eq!(refused("json-file", serde_json::json!({"cache-disabled": "true"})), "unknown log opt 'cache-disabled' for json-file log driver");
        assert_eq!(refused("nosuch", serde_json::json!({})), "error looking up logging plugin nosuch: plugin \"nosuch\" not found");
        assert_eq!(refused("json-file", serde_json::json!({"mode": "xx"})), "logger: logging mode not supported: xx");
        assert_eq!(refused("json-file", serde_json::json!({"max-buffer-size": "1m"})), "logger: max-buffer-size option is only supported with 'mode=non-blocking'");
        assert!(refused("journald", serde_json::json!({})).contains("journald"));
        assert_eq!(refused("syslog", serde_json::json!({"syslog-address": "http://x"})), "unsupported scheme: 'http'");
        assert_eq!(refused("syslog", serde_json::json!({"syslog-facility": "nope"})), "invalid syslog facility");
        assert_eq!(refused("gelf", serde_json::json!({})), "gelf-address is a required parameter");
        assert!(refused("json-file", serde_json::json!({"labels-regex": "^a"})).contains("not supported"));
        assert!(refused("fluentd", serde_json::json!({"fluentd-request-ack": "true"})).contains("not supported"));
        assert_eq!(refused("gelf", serde_json::json!({"gelf-address": "tcp://x:1", "gelf-tcp-max-reconnect": "-1"})), "invalid value for gelf-tcp-max-reconnect: -1");
        assert!(host("none", serde_json::json!({"anything": "goes"})).is_ok());
        assert!(host("json-file", serde_json::json!({"mode": "non-blocking", "max-buffer-size": "1m", "compress": "true", "labels": "a", "tag": "t"})).is_ok());
        assert!(host("fluentd", serde_json::json!({"fluentd-address": "logs:24224", "fluentd-async": "true", "cache-max-size": "5m"})).is_ok());
    }

    #[test]
    fn fluentd_options_are_checked_in_dockers_order_and_words() {
        let refused = |opts: serde_json::Value| LogConfig::from_host(&serde_json::json!({"Type": "fluentd", "Config": opts})).unwrap_err();
        let cases = [
            (serde_json::json!({"fluentd-async-connect": "true"}), "unknown log opt 'fluentd-async-connect' for fluentd log driver"),
            (serde_json::json!({"fluentd-read-timeout": "bogus"}), "invalid value for fluentd-read-timeout: value must be a duration: time: invalid duration \"bogus\""),
            (serde_json::json!({"fluentd-read-timeout": "-1s"}), "invalid value for fluentd-read-timeout: value must be a duration that is non-negative"),
            (serde_json::json!({"fluentd-write-timeout": "5"}), "invalid value for fluentd-write-timeout: value must be a duration: time: missing unit in duration \"5\""),
            (serde_json::json!({"fluentd-retry-wait": "500"}), "time: missing unit in duration \"500\""),
            (serde_json::json!({"fluentd-retry-wait": "bogus"}), "time: invalid duration \"bogus\""),
            (serde_json::json!({"fluentd-async-reconnect-interval": "500"}), "invalid value for fluentd-async-reconnect-interval: time: missing unit in duration \"500\""),
            (serde_json::json!({"fluentd-async-reconnect-interval": "50ms"}), "invalid value for fluentd-async-reconnect-interval: value (\"50ms\") must be between 100ms and 10s"),
            (serde_json::json!({"fluentd-async-reconnect-interval": "20m"}), "invalid value for fluentd-async-reconnect-interval: value (\"20m0s\") must be between 100ms and 10s"),
            (serde_json::json!({"fluentd-max-retries": "-1"}), "strconv.ParseUint: parsing \"-1\": invalid syntax"),
            (serde_json::json!({"fluentd-max-retries": "2147483648"}), "invalid fluentd-max-retries: value out of range"),
            (serde_json::json!({"fluentd-buffer-limit": "x"}), "invalid size: 'x'"),
            (serde_json::json!({"fluentd-async": "maybe"}), "strconv.ParseBool: parsing \"maybe\": invalid syntax"),
            (serde_json::json!({"fluentd-address": "ftp://x"}), "invalid fluentd-address (ftp://x): unsupported scheme: 'ftp'"),
            (serde_json::json!({"fluentd-address": "unix://"}), "invalid fluentd-address (unix://): path is empty"),
            (serde_json::json!({"fluentd-address": "tcp://h:99999"}), "invalid fluentd-address (tcp://h:99999): invalid port: strconv.ParseUint: parsing \"99999\": value out of range"),
            (serde_json::json!({"fluentd-address": "tcp://h/p"}), "invalid fluentd-address (tcp://h/p): should not contain a path element"),
            (serde_json::json!({"fluentd-address": "h:abc"}), "invalid fluentd-address (h:abc): parse \"tcp://h:abc\": invalid port \":abc\" after host"),
            (serde_json::json!({"fluentd-address": "tcp://[::1"}), "invalid fluentd-address (tcp://[::1): parse \"tcp://[::1\": missing ']' in host"),
            (serde_json::json!({"fluentd-address": "a b"}), "invalid fluentd-address (a b): parse \"tcp://a b\": invalid character \" \" in host name"),
        ];
        for (opts, want) in cases {
            assert_eq!(refused(opts.clone()), want, "{opts}");
        }
        for opts in [
            serde_json::json!({"fluentd-read-timeout": "1s"}),
            serde_json::json!({"fluentd-read-timeout": "0"}),
            serde_json::json!({"fluentd-retry-wait": "-1s"}),
            serde_json::json!({"fluentd-address": "unix:///x/y.sock"}),
            serde_json::json!({"fluentd-address": "logs"}),
        ] {
            assert!(LogConfig::from_host(&serde_json::json!({"Type": "fluentd", "Config": opts})).is_ok(), "{opts}");
        }
    }

    fn ctx() -> LogContext {
        LogContext {
            id: "0123456789abcdef".repeat(4),
            name: "web".into(),
            image: "alpine:3.23".into(),
            image_id: format!("sha256:{}", "f".repeat(64)),
            command: vec!["true".into()],
            created: "2026-11-28T00:00:00.000000000Z".into(),
            labels: serde_json::json!({"a": "1", "b": "2"}),
            env: vec!["E=2".into(), "PATH=/bin".into()],
            daemon_host: "mac".into(),
        }
    }

    #[test]
    fn tags_and_details_follow_dockers_templates() {
        let c = ctx();
        assert_eq!(render_tag("", &c).unwrap(), "0123456789ab");
        assert_eq!(render_tag("{{.Name}}/{{.ImageName}}:{{.ImageID}}", &c).unwrap(), "web/alpine:3.23:ffffffffffff");
        assert_eq!(render_tag("app-{{ .FullID }}", &c).unwrap(), format!("app-{}", c.id));
        assert!(render_tag("{{.Labels}}", &c).is_err());
        let details = host("json-file", serde_json::json!({"labels": "a,missing", "env": "E", "tag": "tg"})).unwrap();
        assert_eq!(details.attrs(&c), "E=2,a=1,tag=tg");
        assert_eq!(LogConfig::default().attrs(&c), "");
    }

    #[test]
    fn times_and_tails() {
        assert_eq!(parse_time("1700000000.5"), Ok(Some(1_700_000_000_500_000_000)));
        assert_eq!(parse_time("1700000000.000000001"), Ok(Some(1_700_000_000_000_000_001)));
        assert_eq!(parse_time("1700000000"), Ok(Some(1_700_000_000_000_000_000)));
        assert_eq!(parse_time("0"), Ok(None));
        assert_eq!(parse_time(""), Ok(None));
        assert_eq!(parse_time("-5"), Ok(Some(0)));
        assert_eq!(parse_time("1e5"), Err("invalid timestamp \"1e5\": invalid seconds \"1e5\": invalid syntax".into()));
        assert_eq!(parse_tail(Some("all")), None);
        assert_eq!(parse_tail(Some("0")), Some(0));
        assert_eq!(parse_tail(Some("50")), Some(50));
        assert_eq!(parse_tail(None), None);
    }

    /// Nobody writes or reads after it.
    #[test]
    fn a_containers_last_words_reach_the_file() {
        let d = tmp("last-words");
        let log = Log::shared(d.clone(), &LogConfig::default());
        let written = || fs::metadata(d.join(FILE)).map_or(0, |m| m.len());
        for (line, all) in [(&b"up\n"[..], 20), (b"ready\n", 43)] {
            keep(&log, Stream::Stdout, 1, line);
            let started = Instant::now();
            while written() < all {
                assert!(started.elapsed() < Duration::from_secs(10), "{} bytes", written());
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    #[test]
    fn a_line_split_across_chunks_is_one_record() {
        let mut log = Log::new(tmp("lines"), &LogConfig::default());
        assert_eq!(log.complete(Stream::Stdout, b"a\nbb\nccc"), [b"a\n".to_vec(), b"bb\n".to_vec()]);
        assert_eq!(log.complete(Stream::Stderr, b"err "), Vec::<Vec<u8>>::new(), "each stream has its own");
        assert_eq!(log.complete(Stream::Stdout, b"c\nd"), [b"cccc\n".to_vec()]);
        assert_eq!(log.complete(Stream::Stderr, b"line\n"), [b"err line\n".to_vec()]);
        let long = vec![b'x'; 2 * MAX_LINE + 10];
        assert_eq!(log.complete(Stream::Stdout, &long).iter().map(Vec::len).collect::<Vec<_>>(), [MAX_LINE, MAX_LINE], "16 KiB pieces, the first with the d before it");
        assert_eq!(log.complete(Stream::Stdout, b"\n").iter().map(Vec::len).collect::<Vec<_>>(), [12]);
        append(&mut log, Stream::Stdout, 1, b"unended");
        log.end_follow();
        assert_eq!(text(log.snapshot().tail(None)), "unended", "kept as it is when the container stops");
        log.remove();
    }

    #[test]
    fn keeps_tails_rotates_and_survives_reopen() {
        let d = tmp("rotate");
        let mut log = Log::new(d.clone(), &config("1k", "3"));
        for i in 0..200 {
            append(&mut log, if i % 2 == 0 { Stream::Stdout } else { Stream::Stderr }, i, format!("line {i}\n").as_bytes());
        }
        log.flush();
        assert!(d.join("container.log.1").exists() && d.join("container.log.2").exists() && !d.join("container.log.3").exists());
        let all: Vec<Record> = log.snapshot().tail(None).collect();
        // The oldest were rotated away; what is left runs to the end in order.
        assert!(all.len() > 50 && all.len() < 200, "{}", all.len());
        assert_eq!(all.last().unwrap().data, b"line 199\n");
        assert!(all.windows(2).all(|w| w[0].time + 1 == w[1].time));
        assert_eq!(text(log.snapshot().tail(Some(3))), "line 197\nline 198\nline 199\n");
        assert_eq!(log.snapshot().tail(Some(0)).count(), 0);
        // A tail reaching into the rotated files.
        let n = all.len() - 2;
        assert_eq!(log.snapshot().tail(Some(n)).next().unwrap(), all[2]);
        assert_eq!(log.snapshot().tail(Some(100_000)).count(), all.len());
        // A new daemon carries on from the same files.
        drop(log);
        let mut log = Log::new(d.clone(), &config("1k", "3"));
        append(&mut log, Stream::Stdout, 1000, b"after\n");
        assert_eq!(text(log.snapshot().tail(Some(2))), "line 199\nafter\n");
        log.remove();
        assert!(!d.exists());
    }

    #[test]
    fn follow_has_no_gap_or_repeat() {
        let shared = Arc::new(Mutex::new(Log::new(tmp("follow"), &LogConfig::default())));
        let mut log = shared.lock().unwrap();
        append(&mut log, Stream::Stdout, 1, b"one\ntw");
        let snap = log.snapshot();
        let mut live = log.follow(&shared);
        append(&mut log, Stream::Stdout, 2, b"o\nthree\n");
        log.end_follow();
        drop(log);
        assert_eq!(text(snap.tail(None)), "one\n");
        assert_eq!(text(std::iter::from_fn(|| live.recv())), "two\nthree\n");
        shared.lock().unwrap().remove();
    }

    /// `docker logs -f` of a container that says nothing, whose client has
    /// gone: its thread and sockets stayed until the container did.
    #[test]
    fn following_a_quiet_log_ends_with_its_reader() {
        let shared = Arc::new(Mutex::new(Log::new(tmp("quiet"), &LogConfig::default())));
        let mut live = shared.lock().unwrap().follow(&shared);
        let began = Instant::now();
        assert_eq!(live.recv_while(|| began.elapsed() < Duration::from_millis(1500)), None);
        assert!(began.elapsed() < Duration::from_secs(5));
        shared.lock().unwrap().remove();
    }

    #[test]
    fn a_follower_that_falls_behind_reads_on_from_the_files_and_holds_up_nothing() {
        // Rotated and gzipped, so reading on crosses files of both kinds.
        let config = host("json-file", serde_json::json!({"max-size": "1m", "max-file": "100", "compress": "true"})).unwrap();
        let shared = Arc::new(Mutex::new(Log::new(tmp("behind"), &config)));
        shared.lock().unwrap().connect(&config, &ctx()).unwrap();
        let live = shared.lock().unwrap().follow(&shared);
        let feed = live.feed.clone();
        let line = |i: u64| format!("line-{i:06} {}\n", "x".repeat(1000));
        let most = std::cell::Cell::new(0);
        let write = |from: u64, to: u64| {
            for i in from..to {
                take(&shared, Stream::Stdout, i, line(i).as_bytes(), Carrier::Own);
                most.set(most.get().max(feed.lock().bytes));
            }
        };
        // The reader hands over one record at a time, so it reads only as
        // fast as the test takes them.
        let (tx, rx) = mpsc::sync_channel(0);
        let reader = std::thread::spawn(move || {
            let mut live = live;
            loop {
                let r = live.recv();
                let over = r.is_none();
                if tx.send(r).is_err() || over {
                    break;
                }
            }
        });
        let take_records = |from: u64, to: u64| {
            for i in from..to {
                let r = rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap_or_else(|| panic!("the stream ended before line {i}"));
                assert_eq!((r.time, r.data), (i, line(i).into_bytes()), "line {i} in order");
            }
        };
        let from_files = || feed.lock().from_files.is_some();

        let started = Instant::now();
        write(0, 8000);
        assert!(started.elapsed() < Duration::from_secs(10), "8 MiB kept while nobody reads");
        assert!(from_files(), "the reader fell behind");
        assert!(most.get() <= FOLLOW_BYTES, "at most {FOLLOW_BYTES} bytes queued, saw {}", most.get());
        take_records(0, 8000);
        let deadline = Instant::now() + Duration::from_secs(5);
        while from_files() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!from_files(), "having caught up, it is sent records again");
        write(8000, 8100);
        take_records(8000, 8100);

        write(8100, 12_100);
        assert!(from_files(), "behind again");
        shared.lock().unwrap().end_follow();
        take(&shared, Stream::Stdout, 0, b"a later start's output\n", Carrier::Own);
        take_records(8100, 12_100);
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)).unwrap(), None, "the stream ends where the container stopped");
        reader.join().unwrap();
        assert!(most.get() <= FOLLOW_BYTES);
        shared.lock().unwrap().remove();
    }

    fn follow_line(i: u64) -> String {
        format!("line-{i:06} {}\n", "x".repeat(1000))
    }

    /// Everything a follower is sent until its stream ends, as line numbers.
    fn followed(mut live: Follow) -> Vec<u64> {
        std::iter::from_fn(|| live.recv()).map(|r| r.time).collect()
    }

    /// #135: a half record at the end of the file, as a write that ran out
    /// of space leaves, does not keep a follower that fell behind reading
    /// it over and over: it catches up and is sent what is kept next.
    #[test]
    fn a_half_record_left_by_a_failed_write_does_not_keep_a_follower_reading() {
        let config = host("json-file", serde_json::json!({})).unwrap();
        let shared = Arc::new(Mutex::new(Log::new(tmp("half"), &config)));
        shared.lock().unwrap().connect(&config, &ctx()).unwrap();
        let mut live = shared.lock().unwrap().follow(&shared);
        for i in 0..2000 {
            take(&shared, Stream::Stdout, i, follow_line(i).as_bytes(), Carrier::Own);
        }
        assert!(live.feed.lock().from_files.is_some(), "the reader fell behind");
        {
            let mut log = shared.lock().unwrap();
            log.flush();
            let half = [0, 0, 0, 40, 1, 2, 3];
            log.file.as_ref().unwrap().write_all(&half).unwrap();
            log.size += 48;
            log.file = None;
        }
        for i in 0..2000 {
            assert_eq!(live.recv().map(|r| r.time), Some(i));
        }
        let mut steps = 0;
        while live.reading.is_some() {
            assert!(live.read_on(), "the stream goes on");
            steps += 1;
            assert!(steps < 10, "still reading the files after {steps} steps");
        }
        take(&shared, Stream::Stdout, 2000, follow_line(2000).as_bytes(), Carrier::Own);
        assert_eq!(live.try_recv().map(|r| r.time), Some(2000), "sent what is kept next");
        shared.lock().unwrap().remove();
    }

    /// #135: a follower that fell behind at a record whose write then
    /// failed reads on from the records kept once the file is open again,
    /// not from the offset the lost record would have had.
    #[test]
    fn a_follower_that_fell_behind_in_a_failed_write_reads_on_from_what_is_kept_after_it() {
        let config = host("json-file", serde_json::json!({})).unwrap();
        let dir = tmp("failed-write");
        let shared = Arc::new(Mutex::new(Log::new(dir.clone(), &config)));
        shared.lock().unwrap().connect(&config, &ctx()).unwrap();
        let live = shared.lock().unwrap().follow(&shared);
        let queued = (FOLLOW_BYTES / (follow_line(0).len() + 17)) as u64;
        for i in 0..queued - 5 {
            take(&shared, Stream::Stdout, i, follow_line(i).as_bytes(), Carrier::Own);
        }
        {
            let mut log = shared.lock().unwrap();
            log.flush();
            log.file = Some(File::open(dir.join(FILE)).unwrap());
        }
        let mut i = queued - 5;
        while shared.lock().unwrap().file.is_some() {
            take(&shared, Stream::Stdout, i, follow_line(i).as_bytes(), Carrier::Own);
            i += 1;
        }
        assert!(i > queued, "the write failed after the reader fell behind");
        assert!(live.feed.lock().from_files.is_some(), "the reader fell behind in what failed");
        let kept = i..i + 100;
        for i in kept.clone() {
            take(&shared, Stream::Stdout, i, follow_line(i).as_bytes(), Carrier::Own);
        }
        shared.lock().unwrap().end_follow();
        let want: Vec<u64> = (0..queued).chain(kept).collect();
        assert_eq!(followed(live), want, "what was queued, then what was kept after the failure");
        shared.lock().unwrap().remove();
    }

    /// #135: a container started with --rm takes its log with it as it
    /// exits. A follower still reading the rotated files reads to the end.
    #[test]
    fn a_follower_behind_when_the_log_is_removed_reads_to_the_end() {
        let config = host("json-file", serde_json::json!({"max-size": "1m", "max-file": "10"})).unwrap();
        let shared = Arc::new(Mutex::new(Log::new(tmp("removed"), &config)));
        shared.lock().unwrap().connect(&config, &ctx()).unwrap();
        let live = shared.lock().unwrap().follow(&shared);
        for i in 0..4000 {
            take(&shared, Stream::Stdout, i, follow_line(i).as_bytes(), Carrier::Own);
        }
        assert!(live.feed.lock().from_files.is_some(), "the reader fell behind");
        {
            let mut log = shared.lock().unwrap();
            assert!(log.rotations >= 3, "the log rotated");
            log.end_follow();
            log.remove();
        }
        assert_eq!(followed(live), (0..4000).collect::<Vec<u64>>());
    }

    #[test]
    fn torn_end_is_cut() {
        let d = tmp("torn");
        let mut log = Log::new(d.clone(), &LogConfig::default());
        append(&mut log, Stream::Stdout, 1, b"whole\n");
        log.flush();
        drop(log);
        OpenOptions::new().append(true).open(d.join(FILE)).unwrap().write_all(&[0, 0, 0, 20, 1, 2]).unwrap();
        let mut log = Log::new(d.clone(), &LogConfig::default());
        append(&mut log, Stream::Stderr, 2, b"next\n");
        assert_eq!(text(log.snapshot().tail(None)), "whole\nnext\n");
        log.remove();
    }

    #[test]
    fn a_stalled_destination_holds_back_only_its_own_container() {
        let syslog = |addr: &str| LogConfig { kind: "syslog".into(), config: [("syslog-address".to_owned(), format!("tcp://{addr}"))].into() };
        let (stalled_addr, release, stalled_rx) = remote::tests::stalled_receiver();
        let stalled = Arc::new(Mutex::new(Log::new(tmp("stalled"), &LogConfig::default())));
        stalled.lock().unwrap().connect(&syslog(&stalled_addr), &ctx()).unwrap();
        let chunk: String = (0..100).map(|i| format!("stalled-{i:03} {}\n", "x".repeat(190))).collect();
        let writer = {
            let (log, chunk) = (stalled.clone(), chunk.clone());
            std::thread::spawn(move || {
                for t in 0..1000 {
                    take(&log, Stream::Stdout, t, chunk.as_bytes(), Carrier::Own);
                }
            })
        };
        std::thread::sleep(Duration::from_secs(1));
        assert!(!writer.is_finished(), "the stalled container's output waits");

        let readable = (0..100).any(|_| {
            let got = stalled.try_lock().is_ok_and(|mut log| log.snapshot().tail(Some(1)).count() == 1);
            got || {
                std::thread::sleep(Duration::from_millis(20));
                false
            }
        });
        assert!(readable, "its own log stays readable while it waits");

        let (other_addr, other_rx) = remote::tests::tcp_receiver();
        let other = Mutex::new(Log::new(tmp("flowing"), &LogConfig::default()));
        other.lock().unwrap().connect(&syslog(&other_addr), &ctx()).unwrap();
        let started = Instant::now();
        take(&other, Stream::Stdout, 1, b"flowing\n", Carrier::Own);
        assert!(started.elapsed() < Duration::from_secs(1), "another container's output does not wait");
        other.lock().unwrap().end_follow();
        assert!(String::from_utf8_lossy(&other_rx.join().unwrap()).contains(": flowing\n"));
        assert_eq!(text(other.lock().unwrap().snapshot().tail(None)), "flowing\n");

        release.send(()).unwrap();
        writer.join().unwrap();
        stalled.lock().unwrap().end_follow();
        let got = String::from_utf8_lossy(&stalled_rx.join().unwrap()).matches(": stalled-").count();
        assert_eq!(got, 100_000, "and loses no line once the destination reads again");
        assert!(stalled.lock().unwrap().snapshot().tail(Some(1)).next().is_some_and(|r| r.data.starts_with(b"stalled-099")), "the local copy has the last line too");
        other.lock().unwrap().remove();
        stalled.lock().unwrap().remove();
    }

    #[test]
    fn none_keeps_nothing() {
        let d = tmp("none");
        let mut log = Log::new(d.clone(), &LogConfig { kind: "none".into(), config: BTreeMap::new() });
        append(&mut log, Stream::Stdout, 1, b"x\n");
        log.flush();
        assert!(!d.exists());
        assert_eq!(log.path(), "");
        assert_eq!(log.snapshot().tail(None).count(), 0);
    }
}
