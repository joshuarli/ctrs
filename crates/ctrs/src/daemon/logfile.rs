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
//! Writes go to a buffer and reach the file every 32 KiB or second, never
//! with an fsync: a crash of the Mac loses at most that much. Readers flush
//! it first, so `docker logs` always sees everything.
//!
//! Files rotate as Docker's drivers rotate theirs (see [`Rotation`]):
//! `json-file` keeps one file that grows for as long as the container
//! lives unless `max-size` is set, and `local` keeps 20 MiB × 5. Rotated
//! files are not compressed.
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

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use ctrs_proto::Stream;

use super::vmlink::Carrier;

/// The `local` driver's defaults, which also bound a remote driver's local copy.
const LOCAL_MAX_SIZE: u64 = 20 << 20;
const LOCAL_MAX_FILE: u32 = 5;
/// Docker splits lines longer than this into several messages.
const MAX_LINE: usize = 16 << 10;
/// Anything claiming to be longer is a torn or foreign record.
const MAX_RECORD: u32 = (MAX_LINE as u32) + 9;
const FLUSH_BYTES: usize = 32 << 10;
const FLUSH_AFTER: Duration = Duration::from_secs(1);
const FILE: &str = "container.log";
/// How much output a container kept in memory holds.
const RING: usize = 1 << 20;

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
            "fluentd-async-connect",
            "fluentd-async-reconnect-interval",
            "fluentd-sub-second-precision",
            "fluentd-request-ack",
            "fluentd-write-timeout",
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

/// A Go duration as the drivers' options take one: `500ms`, `2s`, `1m30s`;
/// a bare number is milliseconds, as fluentd's options read it.
fn parse_duration(v: &str) -> Option<Duration> {
    if let Ok(ms) = v.parse::<u64>() {
        return Some(Duration::from_millis(ms));
    }
    let mut total = Duration::ZERO;
    let mut rest = v;
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit() && c != '.').filter(|i| *i > 0)?;
        let n: f64 = rest[..digits].parse().ok()?;
        let unit_end = rest[digits..].find(|c: char| c.is_ascii_digit()).map_or(rest.len(), |i| i + digits);
        let scale = match &rest[digits..unit_end] {
            "ns" => 1e-9,
            "us" | "µs" => 1e-6,
            "ms" => 1e-3,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            _ => return None,
        };
        total += Duration::from_secs_f64(n * scale);
        rest = &rest[unit_end..];
    }
    Some(total)
}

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
        for key in ["compress", "cache-disabled", "cache-compress", "fluentd-async", "fluentd-async-connect", "fluentd-sub-second-precision", "fluentd-request-ack", "syslog-tls-skip-verify"] {
            if let Some(v) = self.config.get(key).filter(|v| !v.is_empty())
                && parse_bool(v).is_none()
            {
                return Err(format!("invalid value for {key}: {v}"));
            }
        }
        for key in ["gelf-tcp-max-reconnect", "gelf-tcp-reconnect-delay", "fluentd-max-retries"] {
            if let Some(v) = self.config.get(key).filter(|v| !v.is_empty())
                && v.parse::<u64>().is_err()
            {
                return Err(format!("invalid value for {key}: {v}"));
            }
        }
        for key in ["fluentd-retry-wait", "fluentd-write-timeout", "fluentd-async-reconnect-interval"] {
            if let Some(v) = self.config.get(key).filter(|v| !v.is_empty())
                && parse_duration(v).is_none()
            {
                return Err(format!("invalid value for {key}: {v}"));
            }
        }
        if let Some(v) = self.config.get("fluentd-buffer-limit").filter(|v| !v.is_empty())
            && parse_size(v).is_none()
        {
            return Err(format!("invalid value for fluentd-buffer-limit: {v}"));
        }
        if parse_bool(opt("fluentd-request-ack")) == Some(true) {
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
            "fluentd" => {
                remote::fluentd_address(opt("fluentd-address"))?;
            }
            _ => {}
        }
        self.rotation()?;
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
    /// driver's defaults.
    pub fn rotation(&self) -> Result<Rotation, String> {
        // Docker's local copy reads only the `local` driver's own option
        // names, which a remote driver's options never hold, so the
        // `cache-` bounds it accepts change nothing.
        if self.remote() {
            return Ok(Rotation::BySize { size: LOCAL_MAX_SIZE, files: LOCAL_MAX_FILE });
        }
        let size = match self.config.get("max-size").map(String::as_str) {
            None | Some("") => None,
            Some(s) => {
                let n = parse_human_size(s).ok_or_else(|| format!("invalid size: '{s}'"))?;
                if n == 0 {
                    return Err("max-size must be a positive number".into());
                }
                Some(n)
            }
        };
        let files = match self.config.get("max-file").map(String::as_str) {
            None | Some("") => None,
            Some(s) => {
                let n: i64 = s.parse().map_err(|_| format!("strconv.Atoi: parsing \"{s}\": invalid syntax"))?;
                if n < 1 {
                    return Err("max-file cannot be less than 1".into());
                }
                Some(n.min(1000) as u32)
            }
        };
        Ok(match (self.kind.as_str(), size) {
            ("local", size) => Rotation::BySize { size: size.unwrap_or(LOCAL_MAX_SIZE), files: files.unwrap_or(LOCAL_MAX_FILE) },
            (_, None) => Rotation::Never,
            (_, Some(size)) => Rotation::BySize { size, files: files.unwrap_or(1) },
        })
    }
}

/// How a log's files are bounded, as Docker's drivers bound theirs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rotation {
    /// `json-file` without `max-size`: one file, for as long as the
    /// container lives.
    Never,
    /// A new file before one would pass `size` bytes, keeping the newest
    /// `files`; with one file, it starts over.
    BySize { size: u64, files: u32 },
}

/// `10m`, `1.5g`, `500k`, `2048`, `20MB`: binary units, as Docker's
/// `units.RAMInBytes` reads them.
pub fn parse_size(s: &str) -> Option<u64> {
    parse_units(s, 1 << 10)
}

/// The same in decimal units, as Docker's `units.FromHumanSize` reads a
/// log's `max-size`: `10m` is 10,000,000 bytes.
fn parse_human_size(s: &str) -> Option<u64> {
    parse_units(s, 1000)
}

fn parse_units(s: &str, base: u64) -> Option<u64> {
    let s = s.trim();
    let end = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let (num, unit) = s.split_at(end);
    let n: f64 = num.parse().ok()?;
    let unit = unit.trim_start().to_ascii_lowercase();
    let unit = unit.strip_suffix('b').unwrap_or(&unit);
    let unit = unit.strip_suffix('i').unwrap_or(unit);
    let power = match unit {
        "" => 0,
        "k" => 1,
        "m" => 2,
        "g" => 3,
        "t" => 4,
        "p" => 5,
        _ => return None,
    };
    let mult = base.pow(power);
    Some((n * mult as f64) as u64)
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
    /// Removed with its container: nothing more is written.
    gone: bool,
    file: Option<File>,
    /// Bytes in the current file, flushed or not.
    size: u64,
    buf: Vec<u8>,
    flushed: Instant,
    /// `docker logs -f` readers, sent each record as it is kept.
    followers: Vec<Sender<Record>>,
    /// Kept in memory, not on disk (see `keep_in_memory`).
    ring: Option<Ring>,
    /// A remote driver's destination while the container runs; shared
    /// with whoever is delivering output to it, outside this log's lock.
    remote: Option<Arc<remote::Sink>>,
    /// The line each stream began and has not ended yet, by [`slot`].
    partial: [Vec<u8>; 2],
    /// The last destination's thread, sending what it held when the
    /// container stopped; joined before the next one opens or the log goes.
    draining: Option<remote::Draining>,
}

/// The newest records, encoded as in a file, and where the oldest kept
/// one starts.
#[derive(Debug, Default)]
struct Ring {
    buf: Vec<u8>,
    start: usize,
}

impl Ring {
    fn push(&mut self, stream: Stream, time: u64, line: &[u8]) {
        encode(&mut self.buf, stream, time, line);
        // Drop whole records from the front until it fits again.
        while self.buf.len() - self.start > RING {
            let n = u32::from_be_bytes(self.buf[self.start..self.start + 4].try_into().expect("4 bytes")) as usize;
            self.start += 8 + n;
        }
        if self.start >= RING {
            self.buf.drain(..self.start);
            self.start = 0;
        }
    }

    fn records(&self) -> &[u8] {
        &self.buf[self.start..]
    }
}

impl Log {
    pub fn new(dir: PathBuf, config: &LogConfig) -> Log {
        Log {
            dir,
            rotation: config.rotation().unwrap_or(Rotation::Never),
            off: !config.readable(),
            gone: false,
            file: None,
            size: 0,
            buf: Vec::new(),
            flushed: Instant::now(),
            followers: Vec::new(),
            ring: None,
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

    /// Keeps output in memory from now on rather than on disk: for a `--rm`
    /// container whose client is attached as it starts. Only before
    /// anything has been written (an `--rm` container starts once).
    pub fn keep_in_memory(&mut self) {
        if !self.off && self.file.is_none() && self.size == 0 {
            self.ring = Some(Ring::default());
        }
    }

    /// The file inspect calls `LogPath`; empty with `none`.
    pub fn path(&self) -> String {
        if self.off { String::new() } else { self.dir.join(FILE).display().to_string() }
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

    /// Keeps records and passes them to followers.
    fn keep(&mut self, stream: Stream, time: u64, records: &[Vec<u8>]) {
        if self.gone {
            return;
        }
        for line in records {
            if !self.followers.is_empty() {
                let rec = Record { stream, time, data: line.clone() };
                self.followers.retain(|tx| tx.send(rec.clone()).is_ok());
            }
            if self.off {
                continue;
            }
            if let Some(ring) = &mut self.ring {
                ring.push(stream, time, line);
                continue;
            }
            if self.file.is_none() && self.open().is_err() {
                continue;
            }
            let len = 17 + line.len() as u64;
            if let Rotation::BySize { size, files } = self.rotation
                && self.size > 0
                && self.size + len > size
            {
                self.rotate(files);
                if self.file.is_none() && self.open().is_err() {
                    continue;
                }
            }
            encode(&mut self.buf, stream, time, line);
            self.size += len;
        }
        if self.buf.len() >= FLUSH_BYTES || self.flushed.elapsed() >= FLUSH_AFTER {
            self.flush();
        }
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
        self.followers.clear();
        self.close_remote();
        self.flush();
    }

    /// Deletes the files: the container is gone.
    pub fn remove(&mut self) {
        self.gone = true;
        self.partial = [Vec::new(), Vec::new()];
        self.close_remote();
        self.wait_for_drain();
        self.followers.clear();
        self.buf.clear();
        self.ring = None;
        self.file = None;
        if let Err(e) = fs::remove_dir_all(&self.dir)
            && e.kind() != io::ErrorKind::NotFound {
                crate::diag::warn!("removing container log failed", dir = self.dir.display(), error = e);
            }
    }

    /// Everything kept so far, and (if `follow`) a subscription to what
    /// comes after it: taken under this log's lock, so nothing is missed or
    /// sent twice. The files are opened now, so rotation later does not
    /// move them under the reader.
    pub fn snapshot(&mut self, follow: Option<Sender<Record>>) -> Snapshot {
        self.flush();
        if let Some(tx) = follow {
            self.followers.push(tx);
        }
        let mut files = Vec::new();
        if self.off || self.gone {
            return Snapshot { files };
        }
        if let Some(ring) = &self.ring {
            // Read as a file like any other: one that is already unlinked.
            match self.memory_file(ring.records()) {
                Ok(f) => files.push((f, ring.records().len() as u64)),
                Err(e) => crate::diag::warn!("reading container log failed", dir = self.dir.display(), error = e),
            }
            return Snapshot { files };
        }
        let rotated = (1..).take_while(|&i| self.file_path(i).exists()).count() as u32;
        for i in (0..=rotated).rev() {
            let p = self.file_path(i);
            if let Ok(f) = File::open(&p)
                && let Ok(m) = f.metadata() {
                    let len = if i == 0 && self.file.is_some() { self.size.min(m.len()) } else { m.len() };
                    files.push((f, len));
                }
        }
        Snapshot { files }
    }

    /// `records` in a file of their own, deleted as soon as it is open.
    fn memory_file(&self, records: &[u8]) -> io::Result<File> {
        fs::create_dir_all(&self.dir)?;
        let p = self.dir.join(format!("{FILE}.memory"));
        let mut f = OpenOptions::new().create(true).truncate(true).write(true).read(true).open(&p)?;
        let _ = fs::remove_file(&p);
        f.write_all(records)?;
        io::Seek::seek(&mut f, io::SeekFrom::Start(0))?;
        Ok(f)
    }

    fn file_path(&self, i: u32) -> PathBuf {
        if i == 0 { self.dir.join(FILE) } else { self.dir.join(format!("{FILE}.{i}")) }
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

    /// `container.log` → `.1` → `.2` …, dropping the oldest; with one file, it starts over.
    fn rotate(&mut self, files: u32) {
        self.flush();
        self.file = None;
        self.size = 0;
        if files <= 1 {
            let _ = fs::remove_file(self.file_path(0));
            return;
        }
        let _ = fs::remove_file(self.file_path(files - 1));
        for i in (0..files - 1).rev() {
            let _ = fs::rename(self.file_path(i), self.file_path(i + 1));
        }
    }
}

/// Takes a chunk of a container's output that arrived on `carrier`: each
/// line it completes goes to the remote destination, if there is one, then
/// to the local copy and followers. A remote destination in `mode=blocking`
/// can make this wait for it, with neither lock held, so `docker logs`, a
/// stop and every other container carry on meanwhile.
pub fn take(log: &Mutex<Log>, stream: Stream, time: u64, data: &[u8], carrier: Carrier) {
    let (records, sink) = {
        let mut log = log.lock().unwrap_or_else(|e| e.into_inner());
        (log.complete(stream, data), log.remote.clone())
    };
    if let Some(sink) = sink {
        for line in &records {
            sink.send(Record { stream, time, data: line.clone() }, carrier);
        }
    }
    log.lock().unwrap_or_else(|e| e.into_inner()).keep(stream, time, &records);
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

/// A container's files as they were when `docker logs` asked, oldest first,
/// each with how much of it to read.
pub struct Snapshot {
    files: Vec<(File, u64)>,
}

impl Snapshot {
    /// The records from the `n`th last on, or all of them if `n` is `None`.
    /// The start is found walking back from the end, reading only the
    /// records' length fields, so a short tail of a big log is cheap.
    pub fn tail(self, n: Option<usize>) -> Reader {
        let mut start = (0, 0);
        if let Some(n) = n {
            start = (self.files.len(), 0);
            let mut left = n;
            'files: for (i, (f, len)) in self.files.iter().enumerate().rev() {
                if left == 0 {
                    break;
                }
                let starts = match back_starts(f, *len, left) {
                    Some(s) => s,
                    // Not walkable backwards: read it forwards.
                    None => forward_starts(f, *len),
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
        Reader { files: self.files.into_iter().skip(i).enumerate().map(|(j, (f, l))| (f, l, if j == 0 { off } else { 0 })).collect(), cur: None, pos: 0 }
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
        assert_eq!(parse_human_size("10m"), Some(10_000_000));
        assert_eq!(parse_human_size("1.5k"), Some(1500));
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
        assert_eq!(rotation("json-file", serde_json::json!({"max-size": "10m"})), Ok(Rotation::BySize { size: 10_000_000, files: 1 }));
        assert_eq!(rotation("json-file", serde_json::json!({"max-size": "1k", "max-file": "3"})), Ok(Rotation::BySize { size: 1000, files: 3 }));
        assert_eq!(rotation("json-file", serde_json::json!({"max-size": "-1"})), Err("invalid size: '-1'".into()));
        assert_eq!(rotation("local", serde_json::json!({})), Ok(Rotation::BySize { size: 20 << 20, files: 5 }));
        assert_eq!(rotation("local", serde_json::json!({"max-size": "1m"})), Ok(Rotation::BySize { size: 1_000_000, files: 5 }));
        let cache = serde_json::json!({"syslog-address": "udp://x:514", "cache-max-size": "10k", "cache-max-file": "2"});
        assert_eq!(rotation("syslog", cache), Ok(Rotation::BySize { size: 20 << 20, files: 5 }), "Docker's local copy ignores its cache- bounds");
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
        let all: Vec<Record> = log.snapshot(None).tail(None).collect();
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
        let before: Vec<Record> = log.snapshot(None).tail(None).collect();
        assert!(d.join("container.log.2").exists());
        drop(log);
        let mut log = Log::new(d.clone(), &LogConfig::default());
        append(&mut log, Stream::Stdout, 100, b"after\n");
        let after: Vec<Record> = log.snapshot(None).tail(None).collect();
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
        assert_eq!(refused("fluentd", serde_json::json!({"fluentd-retry-wait": "soon"})), "invalid value for fluentd-retry-wait: soon");
        assert_eq!(refused("gelf", serde_json::json!({"gelf-address": "tcp://x:1", "gelf-tcp-max-reconnect": "-1"})), "invalid value for gelf-tcp-max-reconnect: -1");
        assert!(host("none", serde_json::json!({"anything": "goes"})).is_ok());
        assert!(host("json-file", serde_json::json!({"mode": "non-blocking", "max-buffer-size": "1m", "compress": "true", "labels": "a", "tag": "t"})).is_ok());
        assert!(host("fluentd", serde_json::json!({"fluentd-address": "logs:24224", "fluentd-async": "true", "cache-max-size": "5m"})).is_ok());
        assert_eq!(parse_duration("1500"), Some(Duration::from_millis(1500)));
        assert_eq!(parse_duration("1m30s"), Some(Duration::from_secs(90)));
        assert_eq!(parse_duration("250ms"), Some(Duration::from_millis(250)));
        assert_eq!(parse_duration("2x"), None);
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
        assert_eq!(text(log.snapshot(None).tail(None)), "unended", "kept as it is when the container stops");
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
        let all: Vec<Record> = log.snapshot(None).tail(None).collect();
        // The oldest were rotated away; what is left runs to the end in order.
        assert!(all.len() > 50 && all.len() < 200, "{}", all.len());
        assert_eq!(all.last().unwrap().data, b"line 199\n");
        assert!(all.windows(2).all(|w| w[0].time + 1 == w[1].time));
        assert_eq!(text(log.snapshot(None).tail(Some(3))), "line 197\nline 198\nline 199\n");
        assert_eq!(log.snapshot(None).tail(Some(0)).count(), 0);
        // A tail reaching into the rotated files.
        let n = all.len() - 2;
        assert_eq!(log.snapshot(None).tail(Some(n)).next().unwrap(), all[2]);
        assert_eq!(log.snapshot(None).tail(Some(100_000)).count(), all.len());
        // A new daemon carries on from the same files.
        drop(log);
        let mut log = Log::new(d.clone(), &config("1k", "3"));
        append(&mut log, Stream::Stdout, 1000, b"after\n");
        assert_eq!(text(log.snapshot(None).tail(Some(2))), "line 199\nafter\n");
        log.remove();
        assert!(!d.exists());
    }

    #[test]
    fn keeps_the_newest_in_memory() {
        let d = tmp("memory");
        let mut log = Log::new(d.clone(), &LogConfig::default());
        log.keep_in_memory();
        let (tx, rx) = mpsc::channel();
        let _ = log.snapshot(Some(tx));
        let n = 3 * RING / 20;
        for i in 0..n {
            append(&mut log, Stream::Stdout, i as u64, format!("line {i:09}\n").as_bytes());
        }
        log.flush();
        // Nothing on disk, followers still fed.
        assert!(!d.join(FILE).exists());
        assert_eq!(rx.try_iter().count(), n);
        let all: Vec<Record> = log.snapshot(None).tail(None).collect();
        let kept: usize = all.iter().map(|r| 17 + r.data.len()).sum();
        assert!(kept <= RING && kept > RING - 64, "{kept}");
        assert_eq!(all.last().unwrap().data, format!("line {:09}\n", n - 1).as_bytes());
        assert!(all.windows(2).all(|w| w[0].time + 1 == w[1].time));
        assert_eq!(text(log.snapshot(None).tail(Some(2))), format!("line {:09}\nline {:09}\n", n - 2, n - 1));
        // Long lines are split and dropped whole, as on disk.
        append(&mut log, Stream::Stderr, 1 << 40, &vec![b'x'; 3 * MAX_LINE]);
        let last: Vec<Record> = log.snapshot(None).tail(Some(3)).collect();
        assert!(last.iter().all(|r| r.stream == Stream::Stderr && r.data.len() == MAX_LINE));
        assert!(!d.join(format!("{FILE}.memory")).exists());
        log.remove();
        assert!(log.snapshot(None).tail(None).next().is_none());
    }

    #[test]
    fn memory_only_before_anything_is_on_disk() {
        let d = tmp("memory-late");
        let mut log = Log::new(d.clone(), &LogConfig::default());
        append(&mut log, Stream::Stdout, 1, b"on disk\n");
        log.keep_in_memory();
        append(&mut log, Stream::Stdout, 2, b"still on disk\n");
        log.flush();
        assert_eq!(text(log.snapshot(None).tail(None)), "on disk\nstill on disk\n");
        assert!(d.join(FILE).exists());
        log.remove();
    }

    #[test]
    fn follow_has_no_gap_or_repeat() {
        let d = tmp("follow");
        let mut log = Log::new(d, &LogConfig::default());
        append(&mut log, Stream::Stdout, 1, b"one\ntw");
        let (tx, rx) = mpsc::channel();
        let snap = log.snapshot(Some(tx));
        append(&mut log, Stream::Stdout, 2, b"o\nthree\n");
        log.end_follow();
        assert_eq!(text(snap.tail(None)), "one\n");
        assert_eq!(text(rx.iter()), "two\nthree\n");
        log.remove();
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
        assert_eq!(text(log.snapshot(None).tail(None)), "whole\nnext\n");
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
            let got = stalled.try_lock().is_ok_and(|mut log| log.snapshot(None).tail(Some(1)).count() == 1);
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
        assert_eq!(text(other.lock().unwrap().snapshot(None).tail(None)), "flowing\n");

        release.send(()).unwrap();
        writer.join().unwrap();
        stalled.lock().unwrap().end_follow();
        let got = String::from_utf8_lossy(&stalled_rx.join().unwrap()).matches(": stalled-").count();
        assert_eq!(got, 100_000, "and loses no line once the destination reads again");
        assert!(stalled.lock().unwrap().snapshot(None).tail(Some(1)).next().is_some_and(|r| r.data.starts_with(b"stalled-099")), "the local copy has the last line too");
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
        assert_eq!(log.snapshot(None).tail(None).count(), 0);
    }
}
