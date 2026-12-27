//! Just enough HTTP/1.1 for Docker clients: keep-alive, Content-Length and
//! chunked bodies, streamed (chunked) responses and connection upgrades for
//! `attach`. Docker clients keep a few connections open, so the server runs
//! one thread per connection and never parses more than it needs.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

pub fn lingering_close(stream: &mut UnixStream) {
    let _ = stream.flush();
    if stream.shutdown(std::net::Shutdown::Write).is_ok() {
        // Room for the rest of a request that was refused for its size: a
        // client whose write fails may not read the answer.
        drain_input(stream, 64 << 20, Duration::from_millis(500));
    }
}

fn drain_input(stream: &mut UnixStream, mut remaining: usize, window: Duration) {
    let deadline = Instant::now() + window;
    let mut buf = [0u8; 8192];
    while remaining > 0 {
        let wait = deadline.saturating_duration_since(Instant::now());
        if wait.is_zero() || stream.set_read_timeout(Some(wait)).is_err() {
            break;
        }
        let want = remaining.min(buf.len());
        match stream.read(&mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => remaining -= n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

/// API version this daemon speaks. The Docker CLI negotiates down to it.
pub const API_VERSION: &str = "1.54";
/// The oldest API version served, Docker 29's default minimum.
pub const MIN_API_VERSION: &str = "1.40";

/// Largest request body read into memory (container create, etc.). Archives
/// and image loads are streamed with [`Body`] instead, at any size.
pub(crate) const MAX_BODY: usize = 8 << 20;
/// The request line and headers together may not exceed this: an endless
/// header line must not grow memory without bound.
const MAX_HEAD: u64 = 64 << 10;
/// One chunk-size line (hex, plus an optional `;extension`).
const MAX_CHUNK_LINE: u64 = 64;
/// One trailer field line and the number of trailer fields per body.
const MAX_TRAILER_LINE: u64 = 8 << 10;
const MAX_TRAILER_FIELDS: usize = 32;

/// Request body framing, parsed exactly once from the head and carried on
/// the request. The buffered and streamed readers both consume this value;
/// nothing downstream reinterprets the header lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Framing {
    /// No body.
    Empty,
    /// `Content-Length: n`.
    ContentLength(u64),
    /// `Transfer-Encoding: chunked`; the only coding ctrs reads.
    Chunked,
}

#[derive(Debug)]
pub struct Request {
    pub method: String,
    /// Path without the `/v1.xx` prefix or the query string.
    pub path: String,
    /// The `/v1.xx` prefix's version; None for an unversioned path.
    api_version: Option<String>,
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub(crate) framing: Framing,
}

impl Request {
    pub fn query(&self, key: &str) -> Option<&str> {
        self.query.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    /// Whether the request is served at API `v` or later, as moby's
    /// `versions.GreaterThanOrEqualTo` reads it; an unversioned path is
    /// served at the newest version.
    pub fn api_at_least(&self, v: &str) -> bool {
        self.api_version.as_deref().is_none_or(|asked| !newer_than(v, asked))
    }

    /// The query, for diagnostics: `a=1&b=2`, decoded and re-encoded so a
    /// value can never forge another log field. Never contains credentials
    /// (auth rides in headers, which are never logged).
    pub fn query_string(&self) -> String {
        fn encode(s: &str) -> String {
            s.bytes()
                .map(|b| match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
                    _ => format!("%{b:02X}"),
                })
                .collect()
        }
        self.query.iter().map(|(k, v)| if v.is_empty() { encode(k) } else { format!("{}={}", encode(k), encode(v)) }).collect::<Vec<_>>().join("&")
    }

    /// Every value of a repeated key (`names=a&names=b`).
    pub fn queries<'a>(&'a self, key: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.query.iter().filter(move |(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    /// Docker sends booleans as `1`/`true`/`0`/`false`.
    pub fn flag(&self, key: &str) -> bool {
        matches!(self.query(key), Some("1" | "true" | "True"))
    }

    pub fn header(&self, key: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
    }

    /// All request headers, in wire order.
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// A request the daemon makes of itself (the managed builder's
    /// container create), so it goes through the same code as a client's.
    pub fn internal(method: &str, path: &str, query: &[(&str, &str)], body: Vec<u8>) -> Request {
        let query = query.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        Request { method: method.to_owned(), path: path.to_owned(), api_version: None, query, headers: Vec::new(), body, framing: Framing::Empty }
    }

    /// The same request at the API version of `other`.
    pub fn like(self, other: &Request) -> Request {
        Request { api_version: other.api_version.clone(), ..self }
    }

    /// The same request at API version `v`, as a client's `/v{v}` path asks.
    #[cfg(test)]
    pub fn at_api(self, v: &str) -> Request {
        Request { api_version: Some(v.to_owned()), ..self }
    }
}

/// The JSON stream types moby offers for events and logs, in its order.
pub const JSON_STREAMS: [&str; 3] = ["application/jsonl", "application/x-ndjson", "application/json-seq"];

fn accept_ranges(req: &Request) -> Vec<(String, f64)> {
    req.header("Accept")
        .unwrap_or_default()
        .split(',')
        .filter(|r| !r.trim().is_empty())
        .map(|range| {
            let mut parts = range.split(';');
            let value = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
            let q = parts.filter_map(|p| p.trim().strip_prefix("q=")).find_map(|q| q.trim().parse::<f64>().ok()).unwrap_or(1.0);
            (value, q)
        })
        .collect()
}

/// gddo's `httputil.NegotiateContentType`, which moby's
/// `contenttype.Negotiate` is: of `offers`, the best the `Accept` header
/// takes, a more specific range winning a tie, else `default`.
pub fn negotiate(req: &Request, offers: &[&'static str], default: &'static str) -> &'static str {
    let (mut best, mut best_q, mut best_wild) = (default, -1.0, 3);
    for offer in offers {
        for (value, q) in accept_ranges(req) {
            if q == 0.0 || q < best_q {
                continue;
            }
            let wild = if value == "*/*" {
                2
            } else if let Some(kind) = value.strip_suffix("/*") {
                if !offer.starts_with(&format!("{kind}/")) {
                    continue;
                }
                1
            } else if value == *offer {
                0
            } else {
                continue;
            };
            if q > best_q || best_wild > wild {
                (best, best_q, best_wild) = (offer, q, wild);
            }
        }
    }
    best
}

/// moby's `contenttype.MatchAcceptStrict`: of `offers`, the one the
/// request's `Accept` header names outright with the highest q-value,
/// the earlier offer on a tie; wildcards and q=0 name nothing.
pub fn accept_strict(req: &Request, offers: &[&'static str]) -> Option<&'static str> {
    let specs = accept_ranges(req);
    let mut best: Option<(&'static str, f64)> = None;
    for offer in offers {
        for (value, q) in &specs {
            if *q == 0.0 || value != offer {
                continue;
            }
            if best.is_none_or(|(_, b)| *q > b) {
                best = Some((offer, *q));
            }
        }
    }
    best.map(|(offer, _)| offer)
}

/// Reads a line of at most `max` bytes. A line that hits the cap without a
/// newline is too large and is an error.
fn read_capped_line(r: &mut dyn DynBufRead, max: u64) -> io::Result<String> {
    let mut line = String::new();
    let n = (&mut *r).take(max + 1).read_line(&mut line)?;
    if n == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected end of body"));
    }
    if n as u64 > max {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "line too large"));
    }
    Ok(line)
}

/// One chunk-size line: hex with an optional `;extension`. Bounded.
fn read_chunk_size(r: &mut dyn DynBufRead) -> io::Result<u64> {
    let line = read_capped_line(r, MAX_CHUNK_LINE)?;
    let size = line.trim().split(';').next().unwrap_or("");
    u64::from_str_radix(size, 16).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad chunk size"))
}

/// The CRLF terminating one chunk's data.
fn read_chunk_crlf(r: &mut dyn DynBufRead) -> io::Result<()> {
    let mut crlf = [0u8; 2];
    r.read_exact(&mut crlf)?;
    if &crlf != b"\r\n" {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "missing CRLF after chunk"));
    }
    Ok(())
}

/// The trailer section after the zero-size chunk: field lines, then the
/// final empty line. Bounded in line length and field count.
fn consume_trailers(r: &mut dyn DynBufRead) -> io::Result<()> {
    let mut line = String::new();
    for _ in 0..MAX_TRAILER_FIELDS {
        line.clear();
        let n = (&mut *r).take(MAX_TRAILER_LINE).read_line(&mut line)?;
        if n == 0 || line.trim().is_empty() {
            return Ok(());
        }
    }
    Err(io::Error::new(io::ErrorKind::InvalidData, "too many trailer fields"))
}

/// HTTP/1.1: a request with `Expect: 100-continue` waits for the interim
/// status line before the client sends the body; answer it before the
/// body is read, in both the buffered and the streamed path.
fn expects_continue(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("expect") && v.trim().eq_ignore_ascii_case("100-continue"))
}

/// Contradictory or invalid framing is rejected before dispatch: both
/// framings at once, mismatched repeated Content-Length, a non-numeric
/// value, or a Transfer-Encoding ctrs cannot read. Identical repeated
/// Content-Length values are accepted. `chunked` must be the only coding:
/// a list of chunked codings (`chunked, chunked`) is rejected.
fn parse_framing(headers: &[(String, String)]) -> io::Result<Framing> {
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "invalid or contradictory framing");
    let mut codings: Vec<&str> = Vec::new();
    let mut lengths: Vec<&str> = Vec::new();
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("transfer-encoding") {
            codings.extend(v.split(',').map(str::trim));
        } else if k.eq_ignore_ascii_case("content-length") {
            lengths.push(v.trim());
        }
    }
    if !codings.is_empty() {
        if codings.len() != 1 || !codings[0].eq_ignore_ascii_case("chunked") {
            return Err(bad());
        }
        if !lengths.is_empty() {
            return Err(bad());
        }
        return Ok(Framing::Chunked);
    }
    if let Some(first) = lengths.first() {
        if lengths.iter().any(|l| l != first) {
            return Err(bad());
        }
        let n: u64 = first.parse().map_err(|_| bad())?;
        return Ok(Framing::ContentLength(n));
    }
    Ok(Framing::Empty)
}

/// The request body reader: usually `BufReader<UnixStream>`, but the
/// chunked decoder is unit-tested through in-memory readers, which is what
/// this indirection is for.
/// Any so the attach/stdin path can recover the socket when there is one.
pub trait DynBufRead: BufRead + std::any::Any {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any;
}
impl<T: BufRead + std::any::Any> DynBufRead for T {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

/// Whether a connection carries another request after the response, as RFC
/// 9112 section 9.3 decides it: HTTP/1.1 persists unless the request names
/// `close`, HTTP/1.0 only when it names `keep-alive`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Persistence {
    /// HTTP/1.1's default; the response says nothing about it.
    Persistent,
    /// HTTP/1.0 that asked for `keep-alive`; the response confirms it.
    KeptAlive,
    /// The response says `close`, and no later request on the connection
    /// is read, pipelined or not.
    Closing,
}

impl Persistence {
    fn of(version: &str, headers: &[(String, String)]) -> Persistence {
        let options: Vec<&str> = headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("connection")).flat_map(|(_, v)| v.split(',')).map(str::trim).collect();
        let named = |option: &str| options.iter().any(|o| o.eq_ignore_ascii_case(option));
        match (version == "HTTP/1.0", named("close"), named("keep-alive")) {
            (_, true, _) | (true, false, false) => Persistence::Closing,
            (true, false, true) => Persistence::KeptAlive,
            (false, false, _) => Persistence::Persistent,
        }
    }

    fn header(self) -> &'static str {
        match self {
            Persistence::Persistent => "",
            Persistence::KeptAlive => "Connection: keep-alive\r\n",
            Persistence::Closing => "Connection: close\r\n",
        }
    }
}

thread_local! {
    /// What the request this connection thread is answering asked of the
    /// connection. Each connection has a thread of its own, so this is the
    /// connection's state: response heads state it, and [`read_request`]
    /// reads nothing after a `Closing` one.
    static PERSISTENCE: std::cell::Cell<Persistence> = const { std::cell::Cell::new(Persistence::Persistent) };
}

/// A request line and its headers.
struct Head {
    method: String,
    target: String,
    /// `HTTP/1.1`; empty when the request line has none.
    version: String,
    headers: Vec<(String, String)>,
}

/// The request line and headers, read through a cap so that a client
/// cannot exhaust memory with an endless line. `None` is a clean close.
fn read_head(r: &mut BufReader<UnixStream>) -> io::Result<Option<Head>> {
    let mut capped = (&mut *r).take(MAX_HEAD);
    let mut line = String::new();
    if capped.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad request line"));
    };
    let mut head = Head { method: method.to_owned(), target: target.to_owned(), version: parts.next().unwrap_or_default().to_owned(), headers: Vec::new() };
    loop {
        line.clear();
        if capped.read_line(&mut line)? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "headers too large or cut short"));
        }
        let l = line.trim_end();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            head.headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    Ok(Some(head))
}

/// A body read into memory, at most [`MAX_BODY`] bytes.
fn read_buffered_body(r: &mut BufReader<UnixStream>, framing: Framing) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    match framing {
        Framing::Empty => {}
        Framing::Chunked => loop {
            // A chunk-size line is short hex (plus an optional ;extension).
            let n = read_chunk_size(r)? as usize;
            if n == 0 {
                consume_trailers(r)?;
                break;
            }
            if body.len().checked_add(n).is_none_or(|t| t > MAX_BODY) {
                return Err(io::Error::new(io::ErrorKind::FileTooLarge, "request body too large"));
            }
            let start = body.len();
            body.resize(start + n, 0);
            r.read_exact(&mut body[start..])?;
            read_chunk_crlf(r)?;
        },
        Framing::ContentLength(len) => {
            if len > MAX_BODY as u64 {
                return Err(io::Error::new(io::ErrorKind::FileTooLarge, "request body too large"));
            }
            body.resize(len as usize, 0);
            r.read_exact(&mut body)?;
        }
    }
    Ok(body)
}

/// Reads the next request on a connection. `Ok(None)` is a clean close,
/// and the answer once a response has said `Connection: close`. When
/// `stream` is true of the request, whose body is empty yet, the body stays
/// unread: the handler reads it through [`Body`].
///
/// A request for an API version above [`API_VERSION`] is answered here
/// with Docker's 400, and the next request is read. Its body is read and
/// dropped first; one that could be any size, or that waits for `100
/// Continue`, ends the connection instead.
///
/// The head is the only phase with a read deadline: a peer that connects
/// and sends nothing must not hold the thread forever. The body and any
/// upgraded stream keep no deadline, so legitimate long-running or idle
/// streams (exec, attach) are never cut.
pub fn read_request(r: &mut BufReader<UnixStream>, w: &mut UnixStream, stream: impl Fn(&Request) -> bool) -> io::Result<Option<Request>> {
    loop {
        if PERSISTENCE.get() == Persistence::Closing {
            return Ok(None);
        }
        if !set_head_deadline(r.get_ref(), Some(std::time::Duration::from_secs(10)))? {
            return Ok(None);
        }
        let Some(Head { method, target, version, headers }) = read_head(r)? else {
            return Ok(None);
        };
        set_head_deadline(r.get_ref(), None)?;
        let framing = parse_framing(&headers)?;
        PERSISTENCE.set(Persistence::of(&version, &headers));
        let (raw_path, raw_query) = target.split_once('?').unwrap_or((&target, ""));
        let Some(decoded) = decode_path(raw_path) else {
            w.write_all(MALFORMED_TARGET)?;
            w.flush()?;
            return Ok(None);
        };
        let decoded = single_slashes(decoded);
        let (api_version, path) = split_version(&decoded);
        let query: Vec<(String, String)> = raw_query
            .split('&')
            .filter(|kv| !kv.is_empty())
            .map(|kv| {
                let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                (percent_decode(k), percent_decode(v))
            })
            .collect();
        let mut req = Request { method, path: path.to_owned(), api_version: api_version.map(str::to_owned), query, headers, body: Vec::new(), framing };
        let streamed = stream(&req);
        if let Some(refusal) = api_version.and_then(unsupported_version) {
            serving(&req.method, &req.path, &req.query_string());
            if streamed || expects_continue(&req.headers) {
                PERSISTENCE.set(Persistence::Closing);
            } else {
                read_buffered_body(r, framing)?;
            }
            refusal.write(w)?;
            continue;
        }
        if expects_continue(&req.headers) {
            w.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
            w.flush()?;
        }
        if !streamed {
            req.body = read_buffered_body(r, framing)?;
        }
        return Ok(Some(req));
    }
}

/// Says `Connection: close` on the answer to come and reads no request
/// after it: for an answer that leaves the request's body unread.
pub fn close_after_answer() {
    PERSISTENCE.set(Persistence::Closing);
}

/// Sets the connection's read deadline; false if the peer has closed it.
fn set_head_deadline(conn: &UnixStream, deadline: Option<std::time::Duration>) -> io::Result<bool> {
    match conn.set_read_timeout(deadline) {
        Ok(()) => Ok(true),
        // macOS refuses socket options with EINVAL once both directions of
        // a socket are shut down, which a Unix socket's peer closing does.
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => Ok(false),
        Err(e) => Err(e),
    }
}

/// A streamed request body: Content-Length or chunked, read as it arrives.
pub struct Body<'a> {
    r: &'a mut dyn DynBufRead,
    chunked: bool,
    /// Bytes left in the body (or in the current chunk).
    left: u64,
    done: bool,
}

impl<'a> Body<'a> {
    pub fn new(req: &Request, r: &'a mut dyn DynBufRead) -> Body<'a> {
        match req.framing {
            Framing::Chunked => Body { r, chunked: true, left: 0, done: false },
            Framing::ContentLength(n) => Body { r, chunked: false, left: n, done: n == 0 },
            Framing::Empty => Body { r, chunked: false, left: 0, done: true },
        }
    }
}

impl Read for Body<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        if self.chunked && self.left == 0 {
            self.left = read_chunk_size(self.r)?;
            if self.left == 0 {
                consume_trailers(self.r)?;
                self.done = true;
                return Ok(0);
            }
        }
        let want = buf.len().min(self.left.min(usize::MAX as u64) as usize);
        let n = self.r.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "request body cut short"));
        }
        self.left -= n as u64;
        if self.left == 0 {
            if self.chunked {
                read_chunk_crlf(self.r)?;
            } else {
                self.done = true;
            }
        }
        Ok(n)
    }
}

/// `/v1.47/containers/json` → (`1.47`, `/containers/json`).
pub(crate) fn split_version(path: &str) -> (Option<&str>, &str) {
    if let Some(rest) = path.strip_prefix("/v")
        && let Some(i) = rest.find('/')
        && rest[..i].bytes().all(|b| b.is_ascii_digit() || b == b'.')
    {
        return (Some(&rest[..i]), &rest[i..]);
    }
    (None, path)
}

/// A requested API version this daemon does not serve, refused as moby's
/// version middleware refuses it.
#[derive(Debug, PartialEq, Eq)]
enum VersionRefusal {
    TooNew(String),
    TooOld(String),
}

fn unsupported_version(v: &str) -> Option<VersionRefusal> {
    if newer_than(v, API_VERSION) {
        Some(VersionRefusal::TooNew(v.to_owned()))
    } else if newer_than(MIN_API_VERSION, v) {
        Some(VersionRefusal::TooOld(v.to_owned()))
    } else {
        None
    }
}

impl VersionRefusal {
    fn message(&self) -> String {
        match self {
            VersionRefusal::TooNew(v) => format!("client version {v} is too new. Maximum supported API version is {API_VERSION}"),
            VersionRefusal::TooOld(v) => format!("client version {v} is too old. Minimum supported API version is {MIN_API_VERSION}, please upgrade your client to a newer version"),
        }
    }

    /// moby answers a client below API 1.24 in plain text, as Go's
    /// `http.Error` writes it, since such a client expects no JSON error.
    fn write(&self, w: &mut impl Write) -> io::Result<()> {
        match self {
            VersionRefusal::TooOld(v) if newer_than("1.24", v) => {
                respond_with(w, 400, "text/plain; charset=utf-8", "X-Content-Type-Options: nosniff\r\n", format!("{}\n", self.message()).as_bytes())
            }
            _ => error(w, 400, &self.message()),
        }
    }
}

/// Whether dotted version `v` is above `max`, field by field as numbers,
/// as Docker's `versions.GreaterThan` compares them: a missing or empty
/// field is 0, and one too large for a number is the largest.
fn newer_than(v: &str, max: &str) -> bool {
    let number = |field: Option<&str>| match field {
        None | Some("") => 0,
        Some(f) => f.parse::<u64>().unwrap_or(u64::MAX),
    };
    let (mut v, mut max) = (v.split('.'), max.split('.'));
    loop {
        match (v.next(), max.next()) {
            (None, None) => return false,
            (a, b) => match number(a).cmp(&number(b)) {
                std::cmp::Ordering::Equal => {}
                order => return order == std::cmp::Ordering::Greater,
            },
        }
    }
}

/// Go's net/http answer to a request target it cannot parse, after which
/// it closes the connection.
const MALFORMED_TARGET: &[u8] = b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain; charset=utf-8\r\nConnection: close\r\n\r\n400 Bad Request";

/// A path with every run of slashes as one: Docker's router sends a client
/// on from `/containers//web/json`, which names the container as the list
/// of containers does, to the path without.
fn single_slashes(path: String) -> String {
    let mut before = ' ';
    if path.contains("//") { path.chars().filter(|&c| std::mem::replace(&mut before, c) != '/' || c != '/').collect() } else { path }
}

/// A request path with its escapes decoded, as Go's `URL.Path` has it,
/// which Docker's router matches: `+` stays itself, and a `%` without two
/// hex digits makes the target malformed.
fn decode_path(raw: &str) -> Option<String> {
    let b = raw.as_bytes();
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            out.push(hex(*b.get(i + 1)?)? << 4 | hex(*b.get(i + 2)?)?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

pub(crate) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() && hex(b[i + 1]).is_some() && hex(b[i + 2]).is_some() => {
                out.push(hex(b[i + 1]).unwrap_or(0) << 4 | hex(b[i + 2]).unwrap_or(0));
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn reason(status: u16) -> &'static str {
    match status {
        101 => "UPGRADED",
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        304 => "Not Modified",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Request Entity Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        _ => "",
    }
}

thread_local! {
    /// The request this connection thread is answering, for the log.
    static SERVING: std::cell::RefCell<(String, String, String)> = const { std::cell::RefCell::new((String::new(), String::new(), String::new())) };
}

/// Notes the request being answered: a failure status written for it is
/// logged with its method, path and (re-encoded) query; never headers, body
/// or credentials.
pub fn serving(method: &str, path: &str, query: &str) {
    SERVING.with(|s| *s.borrow_mut() = (method.to_owned(), path.to_owned(), query.to_owned()));
}

/// Engine API failures in the log: 5xx as errors, 4xx as warnings, except
/// 404s, which clients use to ask (does this image exist yet?).
fn note_failure(status: u16) {
    SERVING.with(|s| {
        let (method, path, query) = &*s.borrow();
        match status {
            404 => crate::diag::debug!("request failed", method = method, path = path, query = query.as_str(), status = status),
            400..=499 => crate::diag::warn!("request failed", method = method, path = path, query = query.as_str(), status = status),
            _ => crate::diag::error!("request failed", method = method, path = path, query = query.as_str(), status = status),
        }
    });
}

fn head(w: &mut impl Write, status: u16, extra: &str) -> io::Result<()> {
    head_with(w, status, extra, PERSISTENCE.get().header())
}

fn head_with(w: &mut impl Write, status: u16, extra: &str, connection: &str) -> io::Result<()> {
    if status >= 400 {
        note_failure(status);
    }
    write!(
        w,
        "HTTP/1.1 {status} {}\r\nApi-Version: {API_VERSION}\r\nDocker-Experimental: false\r\nOstype: linux\r\nServer: ctrs/{} (linux)\r\n{extra}{connection}\r\n",
        reason(status),
        env!("CARGO_PKG_VERSION")
    )
}

pub fn respond(w: &mut impl Write, status: u16, content_type: &str, body: &[u8]) -> io::Result<()> {
    let extra = if status == 204 || status == 304 {
        String::new()
    } else {
        format!("Content-Type: {content_type}\r\nContent-Length: {}\r\n", body.len())
    };
    head(w, status, &extra)?;
    w.write_all(body)?;
    w.flush()
}

/// `respond` plus extra header lines, each ending in CRLF.
pub fn respond_with(w: &mut impl Write, status: u16, content_type: &str, extra: &str, body: &[u8]) -> io::Result<()> {
    head(w, status, &format!("Content-Type: {content_type}\r\nContent-Length: {}\r\n{extra}", body.len()))?;
    w.write_all(body)?;
    w.flush()
}

/// A JSON body as moby's `WriteJSON` sends it: Go's `json.Encoder` ends
/// every value with a newline.
pub fn json(w: &mut impl Write, status: u16, body: &str) -> io::Result<()> {
    respond(w, status, "application/json", format!("{body}\n").as_bytes())
}

pub fn no_content(w: &mut impl Write) -> io::Result<()> {
    respond(w, 204, "", b"")
}

/// Go's answer for a handler that writes nothing.
pub fn empty(w: &mut impl Write) -> io::Result<()> {
    head(w, 200, "Content-Length: 0\r\n")?;
    w.flush()
}

pub fn not_modified(w: &mut impl Write) -> io::Result<()> {
    respond(w, 304, "", b"")
}

/// Docker's error shape: `{"message": "..."}`.
pub fn error(w: &mut impl Write, status: u16, message: &str) -> io::Result<()> {
    json(w, status, &serde_json::json!({ "message": message }).to_string())
}

/// Starts a streamed response; follow with [`chunk`] calls and [`end`].
pub fn begin_stream(w: &mut impl Write, status: u16, content_type: &str) -> io::Result<()> {
    begin_stream_with(w, status, content_type, "")
}

/// `begin_stream` plus extra header lines, each ending in CRLF.
pub fn begin_stream_with(w: &mut impl Write, status: u16, content_type: &str, extra: &str) -> io::Result<()> {
    head(w, status, &format!("Content-Type: {content_type}\r\nTransfer-Encoding: chunked\r\n{extra}"))?;
    w.flush()
}

/// Headers only, for HEAD: `extra` lines end in CRLF.
pub fn head_only(w: &mut impl Write, status: u16, extra: &str) -> io::Result<()> {
    head(w, status, &format!("Content-Length: 0\r\n{extra}"))?;
    w.flush()
}

pub fn chunk(w: &mut impl Write, data: &[u8]) -> io::Result<()> {
    if data.is_empty() {
        return Ok(());
    }
    write!(w, "{:x}\r\n", data.len())?;
    w.write_all(data)?;
    w.write_all(b"\r\n")?;
    w.flush()
}

pub fn chunk_all(w: &mut impl Write, from: &mut impl BufRead) -> io::Result<()> {
    loop {
        let data = from.fill_buf()?;
        if data.is_empty() {
            return Ok(());
        }
        chunk(w, data)?;
        let n = data.len();
        from.consume(n);
    }
}

pub fn end(w: &mut impl Write) -> io::Result<()> {
    w.write_all(b"0\r\n\r\n")?;
    w.flush()
}

/// Hijacks the connection for Docker's raw stream (`attach`, `exec start`).
/// Like moby, it answers `101 UPGRADED` only when the client sent an
/// `Upgrade` header and `200 OK` otherwise, without a persistence header
/// either way. The output follows until the connection closes. An answer to
/// an upgrade says whether it is framed (`mux`), which Go's client asks for;
/// moby says so from API 1.42.
pub fn hijack(w: &mut impl Write, upgrade_requested: bool, mux: bool) -> io::Result<()> {
    if upgrade_requested {
        let kind = if mux { "multiplexed" } else { "raw" };
        head_with(w, 101, &format!("Content-Type: application/vnd.docker.{kind}-stream\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n"), "")?;
    } else {
        head_with(w, 200, "Content-Type: application/vnd.docker.raw-stream\r\n", "")?;
    }
    w.flush()
}

/// Docker's multiplexed stream framing: `[stream, 0, 0, 0, len u32 BE] data`.
pub fn mux_frame(w: &mut impl Write, stream: u8, data: &[u8]) -> io::Result<()> {
    let mut header = [0u8; 8];
    header[0] = stream;
    header[4..].copy_from_slice(&(data.len() as u32).to_be_bytes());
    w.write_all(&header)?;
    w.write_all(data)?;
    w.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hijack_answers_101_only_when_the_client_asked_to_upgrade() {
        let mut upgraded = Vec::new();
        hijack(&mut upgraded, true, false).unwrap();
        let upgraded = String::from_utf8(upgraded).unwrap();
        assert!(upgraded.starts_with("HTTP/1.1 101 UPGRADED\r\n"), "{upgraded}");
        assert!(upgraded.contains("\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n"), "{upgraded}");
        assert!(upgraded.contains("\r\nContent-Type: application/vnd.docker.raw-stream\r\n"), "{upgraded}");
        assert!(upgraded.ends_with("\r\n\r\n"), "{upgraded}");

        let mut framed = Vec::new();
        hijack(&mut framed, true, true).unwrap();
        let framed = String::from_utf8(framed).unwrap();
        assert!(framed.contains("\r\nContent-Type: application/vnd.docker.multiplexed-stream\r\n"), "{framed}");

        let mut plain = Vec::new();
        hijack(&mut plain, false, true).unwrap();
        let plain = String::from_utf8(plain).unwrap();
        assert!(plain.starts_with("HTTP/1.1 200 OK\r\n"), "{plain}");
        assert!(plain.contains("\r\nContent-Type: application/vnd.docker.raw-stream\r\n"), "{plain}");
        assert!(!plain.to_ascii_lowercase().contains("connection:"), "{plain}");
        assert!(!plain.contains("Upgrade:"), "{plain}");
        assert!(plain.ends_with("\r\n\r\n"), "{plain}");
    }

    #[test]
    fn splits_api_version() {
        assert_eq!(split_version("/v1.47/containers/json"), (Some("1.47"), "/containers/json"));
        assert_eq!(split_version("/_ping"), (None, "/_ping"));
        assert_eq!(split_version("/volumes"), (None, "/volumes"));
        assert_eq!(split_version("/v1.4x/_ping"), (None, "/v1.4x/_ping"));
    }

    #[test]
    fn compares_versions_as_docker_does() {
        assert!(newer_than("1.99", "1.47"));
        assert!(newer_than("1.470", "1.47"));
        assert!(newer_than("2", "1.47"));
        assert!(newer_than("1.47.1", "1.47"));
        assert!(newer_than("1.99999999999999999999", "1.47"));
        assert!(!newer_than("1.47", "1.47"));
        assert!(!newer_than("1.47.0", "1.47"));
        assert!(!newer_than("1.5", "1.47"));
        assert!(!newer_than("1..47", "1.47"));
        assert!(!newer_than("", "1.47"));
    }

    #[test]
    fn a_request_is_served_at_its_path_version_or_the_newest() {
        let at = |v: Option<&str>| Request { api_version: v.map(str::to_owned), ..Request::internal("POST", "/volumes/create", &[], Vec::new()) };
        assert!(at(Some("1.42")).api_at_least("1.42"));
        assert!(at(Some("1.47")).api_at_least("1.42"));
        assert!(!at(Some("1.41")).api_at_least("1.42"));
        assert!(at(None).api_at_least("1.42"));
    }

    #[test]
    fn decodes_query_values() {
        assert_eq!(percent_decode("docker.io%2Flibrary%2Falpine"), "docker.io/library/alpine");
        assert_eq!(percent_decode("a+b"), "a b");
        for (path, one) in [("/v1.51/containers//web/json", "/v1.51/containers/web/json"), ("///a//", "/a/"), ("/a/b", "/a/b"), ("", "")] {
            assert_eq!(single_slashes(path.to_owned()), one);
        }
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%7B%22a%22%3A1%7D"), "{\"a\":1}");
    }
}

#[cfg(test)]
mod framing_tests {
    use super::{Framing, parse_framing};

    fn h(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
    }

    #[test]
    fn repeated_chunked_is_rejected() {
        assert!(parse_framing(&h(&[("Transfer-Encoding", "chunked, chunked")])).is_err());
        assert!(parse_framing(&h(&[("Transfer-Encoding", "chunked"), ("Transfer-Encoding", "chunked")])).is_err());
        assert!(parse_framing(&h(&[("Transfer-Encoding", "Chunked")])).is_ok());
    }

    #[test]
    fn any_non_chunked_coding_is_rejected() {
        assert!(parse_framing(&h(&[("Transfer-Encoding", "gzip, chunked")])).is_err());
        assert!(parse_framing(&h(&[("Transfer-Encoding", "gzip")])).is_err());
        assert!(parse_framing(&h(&[("Transfer-Encoding", "")])).is_err());
        assert!(parse_framing(&h(&[("Transfer-Encoding", "chunked,")])).is_err());
    }

    #[test]
    fn te_and_cl_together_are_rejected() {
        assert!(parse_framing(&h(&[("Transfer-Encoding", "chunked"), ("Content-Length", "4")])).is_err());
    }

    #[test]
    fn identical_repeated_cl_is_accepted() {
        assert_eq!(parse_framing(&h(&[("Content-Length", "4"), ("Content-Length", "4")])).unwrap(), Framing::ContentLength(4));
        assert_eq!(parse_framing(&h(&[("Content-Length", " 4 "), ("Content-Length", "4")])).unwrap(), Framing::ContentLength(4));
    }

    #[test]
    fn mismatched_or_nonnumeric_cl_is_rejected() {
        assert!(parse_framing(&h(&[("Content-Length", "4"), ("Content-Length", "5")])).is_err());
        assert!(parse_framing(&h(&[("Content-Length", "four")])).is_err());
        assert!(parse_framing(&h(&[("Content-Length", "")])).is_err());
        // u64 range is all this path needs; the reader caps the buffered size.
        assert_eq!(parse_framing(&h(&[("Content-Length", "18446744073709551615")])).unwrap(), Framing::ContentLength(u64::MAX));
    }

    #[test]
    fn no_framing_headers_is_empty() {
        assert_eq!(parse_framing(&h(&[])).unwrap(), Framing::Empty);
        assert_eq!(parse_framing(&h(&[("Host", "x")])).unwrap(), Framing::Empty);
    }

    #[test]
    fn chunked_roundtrip_is_recognized_identically() {
        assert_eq!(parse_framing(&h(&[("transfer-encoding", "chunked")])).unwrap(), Framing::Chunked);
    }
}

#[cfg(test)]
mod close_tests {
    use super::*;

    #[test]
    fn lingering_close_handles_empty_input() {
        let (mut server, mut client) = UnixStream::pair().unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        error(&mut server, 400, "early error").unwrap();
        lingering_close(&mut server);
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.ends_with("{\"message\":\"early error\"}\n"), "{response}");
    }

    #[test]
    fn drain_stops_at_the_byte_cap() {
        let (mut server, mut client) = UnixStream::pair().unwrap();
        client.write_all(b"12345678").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        drain_input(&mut server, 4, Duration::from_secs(2));
        let mut remaining = String::new();
        server.read_to_string(&mut remaining).unwrap();
        assert_eq!(remaining, "5678");
    }

    #[test]
    fn drain_has_an_absolute_deadline_even_with_trickling_input() {
        let (mut server, mut client) = UnixStream::pair().unwrap();
        let writing = std::thread::spawn(move || {
            for _ in 0..200 {
                if client.write_all(b"x").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let began = Instant::now();
        drain_input(&mut server, 4096, Duration::from_millis(80));
        let elapsed = began.elapsed();
        drop(server);
        writing.join().unwrap();
        assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    }
}

#[cfg(test)]
mod persistence_tests {
    use super::*;

    fn connection() -> (UnixStream, BufReader<UnixStream>, UnixStream) {
        let (server, client) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let r = BufReader::new(server.try_clone().unwrap());
        (client, r, server)
    }

    fn next(r: &mut BufReader<UnixStream>, w: &mut UnixStream) -> io::Result<Option<Request>> {
        read_request(r, w, |_| false)
    }

    fn ping(w: &mut UnixStream) {
        respond(w, 200, "text/plain", b"OK").unwrap();
    }

    fn response_head(client: &mut UnixStream) -> String {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            client.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        String::from_utf8(head).unwrap()
    }

    fn answers_then_closes(request: &[u8]) -> String {
        let (mut client, mut r, mut w) = connection();
        client.write_all(request).unwrap();
        let req = next(&mut r, &mut w).unwrap().expect("the request");
        assert_eq!(req.path, "/_ping");
        ping(&mut w);
        let began = Instant::now();
        assert!(next(&mut r, &mut w).unwrap().is_none(), "a second request was read");
        assert!(began.elapsed() < Duration::from_secs(1), "waited {:?} for a request that may not come", began.elapsed());
        response_head(&mut client)
    }

    #[test]
    fn connection_close_ends_the_connection_after_the_response() {
        let head = answers_then_closes(b"GET /_ping HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
        assert!(head.contains("\r\nConnection: close\r\n"), "{head}");
    }

    #[test]
    fn a_close_token_among_others_counts() {
        answers_then_closes(b"GET /_ping HTTP/1.1\r\nHost: x\r\nConnection: TE, Close\r\n\r\n");
    }

    #[test]
    fn http_1_0_closes_unless_it_asks_to_keep_alive() {
        answers_then_closes(b"GET /_ping HTTP/1.0\r\nHost: x\r\n\r\n");
    }

    #[test]
    fn a_request_pipelined_behind_a_close_is_not_served() {
        answers_then_closes(b"GET /_ping HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\nGET /_ping HTTP/1.1\r\nHost: x\r\n\r\n");
    }

    #[test]
    fn http_1_0_keep_alive_keeps_the_connection_and_says_so() {
        let (mut client, mut r, mut w) = connection();
        client.write_all(b"GET /_ping HTTP/1.0\r\nConnection: keep-alive\r\n\r\nGET /_ping HTTP/1.0\r\n\r\n").unwrap();
        assert!(next(&mut r, &mut w).unwrap().is_some());
        ping(&mut w);
        assert!(response_head(&mut client).contains("\r\nConnection: keep-alive\r\n"));
        assert!(next(&mut r, &mut w).unwrap().is_some(), "the second request was not read");
        ping(&mut w);
        assert!(response_head(&mut client).contains("\r\nConnection: close\r\n"));
        assert!(next(&mut r, &mut w).unwrap().is_none());
    }

    #[test]
    fn http_1_1_keeps_the_connection_by_default() {
        let (mut client, mut r, mut w) = connection();
        client.write_all(b"GET /_ping HTTP/1.1\r\n\r\nGET /version HTTP/1.1\r\n\r\n").unwrap();
        assert!(next(&mut r, &mut w).unwrap().is_some());
        ping(&mut w);
        assert!(!response_head(&mut client).contains("Connection:"));
        assert_eq!(next(&mut r, &mut w).unwrap().expect("the second request").path, "/version");
    }
}

#[cfg(test)]
mod version_tests {
    use super::*;

    fn exchange(request: &[u8], stream: bool) -> (io::Result<Option<Request>>, String) {
        let (server, mut client) = UnixStream::pair().unwrap();
        client.write_all(request).unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut r = BufReader::new(server.try_clone().unwrap());
        let mut w = server;
        let got = read_request(&mut r, &mut w, |_| stream);
        drop(w);
        drop(r);
        let mut answered = String::new();
        client.read_to_string(&mut answered).unwrap();
        (got, answered)
    }

    #[test]
    fn a_client_that_closed_after_its_answer_ends_the_connection_cleanly() {
        let (server, client) = UnixStream::pair().unwrap();
        drop(client);
        let mut r = BufReader::new(server.try_clone().unwrap());
        let mut w = server;
        assert!(read_request(&mut r, &mut w, |_| false).expect("a clean close").is_none());
    }

    #[test]
    fn paths_are_decoded_as_docker_routes_them() {
        let (got, _) = exchange(b"GET /v1.47/images/docker.io%2Flibrary%2Falpine%3A3.23/json?x=a+b HTTP/1.1\r\n\r\n", false);
        let req = got.unwrap().expect("a request");
        assert_eq!((req.api_version.as_deref(), req.path.as_str(), req.query("x")), (Some("1.47"), "/images/docker.io/library/alpine:3.23/json", Some("a b")));
        let (got, _) = exchange(b"GET /images/a+b/json HTTP/1.1\r\n\r\n", false);
        assert_eq!(got.unwrap().expect("a request").path, "/images/a+b/json");
    }

    #[test]
    fn a_path_with_a_bad_escape_gets_gos_400_and_the_connection_ends() {
        for target in ["/images/al%2xpine/json", "/images/alpine%/json", "/images/alpine%4"] {
            let (got, answered) = exchange(format!("GET {target} HTTP/1.1\r\n\r\nGET /_ping HTTP/1.1\r\n\r\n").as_bytes(), false);
            assert!(got.unwrap().is_none(), "{target}");
            assert_eq!(answered, "HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain; charset=utf-8\r\nConnection: close\r\n\r\n400 Bad Request", "{target}");
        }
    }

    fn too_new(v: &str) -> String {
        format!("{{\"message\":\"client version {v} is too new. Maximum supported API version is {API_VERSION}\"}}\n")
    }

    #[test]
    fn a_newer_version_than_the_maximum_is_refused_and_the_connection_kept() {
        let (got, answered) = exchange(b"GET /v1.99/version HTTP/1.1\r\n\r\nGET /v1.47/version HTTP/1.1\r\n\r\n", false);
        assert!(answered.starts_with("HTTP/1.1 400 Bad Request\r\n"), "{answered}");
        assert!(answered.ends_with(&too_new("1.99")), "{answered}");
        assert!(!answered.contains("Connection: close"), "{answered}");
        assert_eq!(got.unwrap().expect("the next request").path, "/version");
    }

    #[test]
    fn a_refused_request_body_is_consumed_before_the_next_request() {
        let (got, answered) = exchange(b"POST /v1.99/containers/create HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}GET /_ping HTTP/1.1\r\n\r\n", false);
        assert!(answered.ends_with(&too_new("1.99")), "{answered}");
        assert_eq!(got.unwrap().expect("the next request").path, "/_ping");
    }

    #[test]
    fn a_refused_streamed_body_ends_the_connection() {
        let (got, answered) = exchange(b"POST /v1.99/images/load HTTP/1.1\r\nContent-Length: 4\r\n\r\nabcdGET /_ping HTTP/1.1\r\n\r\n", true);
        assert!(answered.contains("\r\nConnection: close\r\n"), "{answered}");
        assert!(answered.ends_with(&too_new("1.99")), "{answered}");
        assert!(got.unwrap().is_none());
    }

    #[test]
    fn a_major_version_above_the_maximum_is_refused() {
        let (_, answered) = exchange(b"GET /v2/_ping HTTP/1.1\r\n\r\n", false);
        assert!(answered.ends_with(&too_new("2")), "{answered}");
    }

    #[test]
    fn the_maximum_the_minimum_and_no_version_are_served() {
        for path in [format!("/v{API_VERSION}/_ping"), format!("/v{API_VERSION}.0/_ping"), "/v1.40/_ping".to_owned(), "/v1.47/_ping".to_owned(), "/_ping".to_owned()] {
            let (got, answered) = exchange(format!("GET {path} HTTP/1.1\r\n\r\n").as_bytes(), false);
            assert_eq!(got.unwrap().expect(&path).path, "/_ping", "{path}");
            assert!(answered.is_empty(), "{path}: {answered}");
        }
    }

    #[test]
    fn a_version_below_the_minimum_is_refused_in_mobys_words() {
        for v in ["1.39", "1.24"] {
            let (got, answered) = exchange(format!("GET /v{v}/version HTTP/1.1\r\n\r\nGET /_ping HTTP/1.1\r\n\r\n").as_bytes(), false);
            assert!(answered.starts_with("HTTP/1.1 400 Bad Request\r\n") && answered.contains("\r\nContent-Type: application/json\r\n"), "{v}: {answered}");
            let want = format!("{{\"message\":\"client version {v} is too old. Minimum supported API version is 1.40, please upgrade your client to a newer version\"}}\n");
            assert!(answered.ends_with(&want), "{v}: {answered}");
            assert_eq!(got.unwrap().expect("the next request").path, "/_ping", "{v}");
        }
    }

    #[test]
    fn a_version_below_1_24_is_refused_in_plain_text() {
        for v in ["1.23", "1.5"] {
            let (got, answered) = exchange(format!("GET /v{v}/version HTTP/1.1\r\n\r\nGET /_ping HTTP/1.1\r\n\r\n").as_bytes(), false);
            assert!(answered.starts_with("HTTP/1.1 400 Bad Request\r\n"), "{v}: {answered}");
            assert!(answered.contains("\r\nContent-Type: text/plain; charset=utf-8\r\n") && answered.contains("\r\nX-Content-Type-Options: nosniff\r\n"), "{v}: {answered}");
            let want = format!("\r\n\r\nclient version {v} is too old. Minimum supported API version is 1.40, please upgrade your client to a newer version\n");
            assert!(answered.ends_with(&want), "{v}: {answered}");
            assert_eq!(got.unwrap().expect("the next request").path, "/_ping", "{v}");
        }
    }
}

#[cfg(test)]
mod body_tests {
    use super::*;
    use std::io::Cursor;

    fn req_with(framing: Framing) -> Request {
        Request { method: "POST".into(), path: "/x".into(), api_version: None, query: Vec::new(), headers: Vec::new(), body: Vec::new(), framing }
    }

    fn body_of(bytes: &[u8], framing: Framing) -> io::Result<Vec<u8>> {
        let mut cur = Cursor::new(bytes.to_vec());
        let req = req_with(framing);
        let mut b = Body::new(&req, &mut cur);
        let mut out = Vec::new();
        b.read_to_end(&mut out)?;
        Ok(out)
    }

    #[test]
    fn chunked_body_with_trailers_decodes() {
        let bytes = b"5\r\nhello\r\n6\r\n world\r\n0\r\nX-Trailer: v\r\n\r\n";
        assert_eq!(body_of(bytes, Framing::Chunked).unwrap(), b"hello world");
    }

    #[test]
    fn chunk_extensions_are_ignored() {
        let bytes = b"3;ext=1\r\nabc\r\n0\r\n\r\n";
        assert_eq!(body_of(bytes, Framing::Chunked).unwrap(), b"abc");
    }

    #[test]
    fn a_cut_short_chunk_is_an_error() {
        assert!(body_of(b"5\r\nhel", Framing::Chunked).is_err());
    }

    #[test]
    fn content_length_reads_exactly_that_many_bytes() {
        assert_eq!(body_of(b"hello world", Framing::ContentLength(5)).unwrap(), b"hello");
        assert!(body_of(b"hi", Framing::ContentLength(5)).is_err());
    }

    #[test]
    fn empty_framing_reads_nothing() {
        assert_eq!(body_of(b"", Framing::Empty).unwrap(), b"");
    }
}
