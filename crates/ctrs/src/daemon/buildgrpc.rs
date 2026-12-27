//! The docker driver's BuildKit endpoints (docs/buildkit-driver.md).
//!
//! `docker buildx build` picks its `docker` driver when the engine
//! answers the `/grpc` hijack with h2c to BuildKit's gRPC, plus a
//! hijacked `/session` carrying the build's session (context, secrets,
//! auth) as a byte splice through BuildKit's `Control.Session` RPC.
//!
//! `/grpc` terminates HTTP/2 on both hops: buildx on one side, the
//! managed builder's buildkitd, through `buildctl dial-stdio`, on the
//! other. HPACK header blocks are relayed verbatim — each connection's
//! dynamic table sees the same block sequence, so indexed references
//! stay valid. The one mutation is the `moby` exporter, which buildx's
//! docker driver uses for every image export and standalone BuildKit
//! does not have: each one becomes an `image` export that pushes to the
//! local mirror, which ingests it straight into ctrs's store, and to the
//! named registries for `push=true`; retagging happens when the solve's
//! trailers arrive. A `moby` request the store cannot honor is refused
//! with a gRPC error. Every other exporter passes through untouched.
//!
//! `/session` is a byte-level proxy: buildkitd's session manager is an
//! HTTP hijack endpoint keyed on the `X-Docker-Expose-Session-*`
//! headers, so the client's request head is forwarded verbatim and the
//! h2 bytes are spliced raw in both directions.
//!
//! Flow control: both hops advertise a 1 GiB stream window and a
//! 1 GiB connection window up front, and every DATA frame read from a hop
//! is credited back to that hop at once (`credit`). Each frame is passed
//! on before the next is read, so the sockets bound what is in flight;
//! sends wait on the peer's advertised windows.

use std::collections::HashMap;
use std::io::{self, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::time::Duration;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use super::engine::Engine;
use super::http::{self, DynBufRead};
use super::mirror::PushTarget;

const H2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
const H2_MAX_FRAME: usize = 1 << 22;
/// Advertised per-stream and per-conn receive windows (1 GiB).
const BIG_WINDOW: u32 = 1 << 30;
/// Outgoing frames are chunked to the spec minimum max-frame size,
/// which every peer must accept.
const OUT_FRAME: usize = 16 * 1024;

const F_DATA: u8 = 0;
const F_HEADERS: u8 = 1;
const F_RST: u8 = 3;
const F_SETTINGS: u8 = 4;
const F_PING: u8 = 6;
const F_GOAWAY: u8 = 7;
const F_WINDOW_UPDATE: u8 = 8;
const F_CONTINUATION: u8 = 9;

const FL_END_STREAM: u8 = 0x1;
const FL_ACK: u8 = 0x1;
const FL_END_HEADERS: u8 = 0x4;
const FL_PADDED: u8 = 0x8;
const FL_PRIORITY: u8 = 0x20;

const S_INITIAL_WINDOW_SIZE: u16 = 4;
const RST_CANCEL: u32 = 0x8;

fn io_err(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

fn sid_of(h: &[u8; 9]) -> u32 {
    u32::from_be_bytes([h[5], h[6], h[7], h[8]]) & 0x7fff_ffff
}

fn frame_header(len: usize, ftype: u8, flags: u8, sid: u32) -> [u8; 9] {
    let l = len as u32;
    [
        (l >> 16) as u8,
        (l >> 8) as u8,
        l as u8,
        ftype,
        flags,
        ((sid >> 24) & 0x7f) as u8,
        (sid >> 16) as u8,
        (sid >> 8) as u8,
        sid as u8,
    ]
}

/// The upgrade handshake plus the builder dial, shared by both
/// endpoints. The 101 goes out only once buildkitd is reachable, so a
/// dead builder fails the dial as an HTTP error rather than a hung h2
/// connection.
pub fn serve(engine: &Arc<Engine>, req: &http::Request, path: &str, w: &mut UnixStream, r: &mut dyn DynBufRead) -> io::Result<()> {
    crate::diag::info!("build endpoint", path = path);
    // Anything the peer sent behind the request head is already in the
    // BufReader; hand it to the h2 side first.
    let concrete = r
        .as_any_mut()
        .downcast_mut::<BufReader<UnixStream>>()
        .ok_or_else(|| io_err("build endpoints need the socket"))?;
    let early = concrete.buffer().to_vec();
    let sock = concrete.get_ref().try_clone()?;
    let backend = match dial_builder(engine) {
        Ok(b) => b,
        Err(e) => {
            crate::diag::warn!("build endpoint dial failed", path = path, error = format!("{e}"));
            let _ = http::respond_with(w, 500, "text/plain; charset=utf-8", "", format!("ctrs: {e}\n").as_bytes());
            return Ok(());
        }
    };
    w.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: h2c\r\n\r\n")?;
    w.flush()?;
    let stream = backend.stream.try_clone()?;
    match path {
        "/grpc" => grpc(engine, early, sock, stream),
        _ => session(req, early, sock, stream),
    }
}

fn dial_builder(engine: &Arc<Engine>) -> io::Result<super::builder::BuildkitConn> {
    super::builder::dial(engine).map_err(|e| io_err(format!("ensure: {e:?}")))
}

// --- framing ---------------------------------------------------------------

struct Frame {
    ftype: u8,
    flags: u8,
    sid: u32,
    payload: Vec<u8>,
}

/// An h2 frame source: `early` bytes already read past the HTTP head,
/// then the socket.
struct FrameReader<R: Read> {
    s: R,
    pending: Vec<u8>,
}

impl<R: Read> FrameReader<R> {
    fn new(s: R, early: Vec<u8>) -> Self {
        FrameReader { s, pending: early }
    }

    fn fill(&mut self, n: usize) -> io::Result<bool> {
        while self.pending.len() < n {
            let mut tmp = [0u8; 16384];
            match self.s.read(&mut tmp) {
                Ok(0) => return Ok(false),
                Ok(m) => self.pending.extend_from_slice(&tmp[..m]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    fn take(&mut self, n: usize) -> io::Result<Vec<u8>> {
        if !self.fill(n)? {
            return Err(io_err("eof mid-frame"));
        }
        Ok(self.pending.drain(..n).collect())
    }

    /// Consumes the client connection preface when present (h2c
    /// upgrade may skip it and start with SETTINGS).
    fn preface(&mut self) -> io::Result<()> {
        if !self.fill(9)? {
            return Err(io_err("eof before the connection preface"));
        }
        if &self.pending[..9] == b"PRI * HTT" {
            let got = self.take(24)?;
            if got != H2_PREFACE {
                return Err(io_err("bad client preface"));
            }
        }
        Ok(())
    }

    fn frame(&mut self) -> io::Result<Option<Frame>> {
        match self.fill(9) {
            Ok(true) => {}
            Ok(false) => {
                return if self.pending.is_empty() {
                    Ok(None)
                } else {
                    Err(io_err("partial frame header"))
                };
            }
            Err(e) => return Err(e),
        }
        let h: [u8; 9] = self.pending[..9].try_into().expect("9 bytes");
        let len = ((h[0] as usize) << 16) | ((h[1] as usize) << 8) | h[2] as usize;
        if len > H2_MAX_FRAME {
            return Err(io_err("http2 frame too large"));
        }
        let mut all = self.take(9 + len)?;
        let payload = all.split_off(9);
        Ok(Some(Frame { ftype: h[3], flags: h[4], sid: sid_of(&h), payload }))
    }
}

// --- flow control ----------------------------------------------------------

/// Send-window accounting for one direction of one hop, fed by the
/// peer's SETTINGS and WINDOW_UPDATE frames.
struct Win {
    m: Mutex<(u64, u64, HashMap<u32, u64>)>, // conn, default stream, per-stream
    cv: Condvar,
    /// The peer has gone: no window will ever open again.
    gone: AtomicBool,
}

impl Win {
    fn new() -> Self {
        Win { m: Mutex::new((65535, 65535, HashMap::new())), cv: Condvar::new(), gone: AtomicBool::new(false) }
    }

    /// The peer's SETTINGS_INITIAL_WINDOW_SIZE resizes flow windows.
    /// Per RFC 7540 §6.9.2 an existing stream's window shifts by the
    /// difference — resetting it to the new default would over- or
    /// under-count bytes already sent and can produce a FLOW_CONTROL
    /// reset from the peer (grpc-go BDP updates make this reachable
    /// mid-stream).
    fn settings(&self, initial: u32) {
        let mut w = self.m.lock().unwrap_or_else(|e| e.into_inner());
        let new = initial as u64;
        let delta = new as i64 - w.1 as i64;
        if delta != 0 {
            for v in w.2.values_mut() {
                *v = (*v as i64 + delta).max(0) as u64;
            }
        }
        w.1 = new;
        self.cv.notify_all();
    }

    fn update(&self, sid: u32, inc: u32) {
        let mut w = self.m.lock().unwrap_or_else(|e| e.into_inner());
        if sid == 0 {
            w.0 = w.0.saturating_add(inc as u64);
        } else {
            let cur = w.2.get(&sid).copied().unwrap_or(w.1);
            w.2.insert(sid, cur.saturating_add(inc as u64));
        }
        self.cv.notify_all();
    }

    /// Waits for room to send `len` bytes; an error once the peer has gone.
    fn wait(&self, sid: u32, len: usize) -> io::Result<()> {
        if self.wait_dead(sid, len, &self.gone) { Ok(()) } else { Err(io::ErrorKind::BrokenPipe.into()) }
    }

    /// Ends every `wait`, now and later: the peer has gone.
    fn end(&self) {
        self.gone.store(true, Ordering::Relaxed);
        self.cv.notify_all();
    }

    /// Waits for room, or returns false when `dead` is set — a peer that
    /// ended its side never sends another WINDOW_UPDATE, so an
    /// unconditional wait could park the sender forever.
    fn wait_dead(&self, sid: u32, len: usize, dead: &AtomicBool) -> bool {
        let need = len as u64;
        let mut w = self.m.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if dead.load(Ordering::Relaxed) {
                return false;
            }
            let dflt = w.1;
            let sw = *w.2.entry(sid).or_insert(dflt);
            if w.0 >= need && sw >= need {
                return true;
            }
            let (g, _t) = self.cv.wait_timeout(w, Duration::from_millis(250)).unwrap_or_else(|e| e.into_inner());
            w = g;
        }
    }

    fn take(&self, sid: u32, len: usize) {
        let mut w = self.m.lock().unwrap_or_else(|e| e.into_inner());
        if w.0 < len as u64 || w.2.get(&sid).copied().unwrap_or(w.1) < len as u64 {
            crate::diag::warn!(
                "flow window overdraw",
                sid = sid,
                len = len,
                conn = w.0,
                stream = w.2.get(&sid).copied().unwrap_or(w.1),
                default = w.1
            );
        }
        w.0 = w.0.saturating_sub(len as u64);
        let d = w.1;
        if let Some(s) = w.2.get_mut(&sid) {
            *s = s.saturating_sub(len as u64);
        } else {
            w.2.insert(sid, d.saturating_sub(len as u64));
        }
    }

    fn close(&self, sid: u32) {
        self.m.lock().unwrap_or_else(|e| e.into_inner()).2.remove(&sid);
    }

    /// (conn window, this stream's remaining window, default stream window).
    fn snapshot(&self, sid: u32) -> (u64, u64, u64) {
        let w = self.m.lock().unwrap_or_else(|e| e.into_inner());
        (w.0, w.2.get(&sid).copied().unwrap_or(w.1), w.1)
    }
}

/// One side of an h2 hop: the socket (as a File, writable through a
/// shared ref) plus the write lock both relay directions share.
struct Endpoint {
    f: std::fs::File,
    lock: Mutex<()>,
}

impl Endpoint {
    fn new(s: UnixStream) -> Self {
        Endpoint { f: std::fs::File::from(std::os::fd::OwnedFd::from(s)), lock: Mutex::new(()) }
    }

    fn frame(&self, ftype: u8, flags: u8, sid: u32, payload: &[u8]) -> io::Result<()> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut f = &self.f;
        f.write_all(&frame_header(payload.len(), ftype, flags, sid))?;
        f.write_all(payload)?;
        f.flush()
    }

    fn raw(&self, bytes: &[u8]) -> io::Result<()> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut f = &self.f;
        f.write_all(bytes)?;
        f.flush()
    }

    fn shutdown(&self) {
        // SAFETY: f is a valid socket fd for the life of self.
        unsafe { libc::shutdown(std::os::fd::AsRawFd::as_raw_fd(&self.f), libc::SHUT_RDWR) };
    }
}

fn settings_frame(initial_window: u32) -> Vec<u8> {
    // One setting: INITIAL_WINDOW_SIZE.
    let mut p = Vec::with_capacity(6);
    p.extend_from_slice(&S_INITIAL_WINDOW_SIZE.to_be_bytes());
    p.extend_from_slice(&initial_window.to_be_bytes());
    let mut f = frame_header(p.len(), F_SETTINGS, 0, 0).to_vec();
    f.extend_from_slice(&p);
    f
}

fn ack_frame(ftype: u8) -> Vec<u8> {
    frame_header(0, ftype, FL_ACK, 0).to_vec()
}

fn window_update_frame(sid: u32, inc: u32) -> Vec<u8> {
    let p = (inc & 0x7fff_ffff).to_be_bytes();
    let mut f = frame_header(4, F_WINDOW_UPDATE, 0, sid).to_vec();
    f.extend_from_slice(&p);
    f
}

/// Gives a DATA frame read from `ep` back to its sender as window: the
/// connection's, and the stream's unless the frame ended the stream. A
/// window advertised once is all an h2 peer may ever send until it is
/// replenished, and a zero increment is a protocol error.
fn credit(ep: &Endpoint, f: &Frame) -> io::Result<()> {
    if f.ftype != F_DATA || f.sid == 0 || f.payload.is_empty() {
        return Ok(());
    }
    let len = u32::try_from(f.payload.len()).expect("an h2 frame's length fits in 24 bits");
    let mut frames = window_update_frame(0, len);
    if f.flags & FL_END_STREAM == 0 {
        frames.extend_from_slice(&window_update_frame(f.sid, len));
    }
    ep.raw(&frames)
}

// --- payload normalization ---------------------------------------------------

/// Strips PADDED and PRIORITY from a HEADERS/DATA payload, returning
/// the bare bytes and the flags that survive. Priority's dependency
/// stream id would not exist on the other hop.
fn strip_flags(payload: &[u8], flags: u8) -> (Vec<u8>, u8) {
    let mut keep = flags & !(FL_PADDED | FL_PRIORITY);
    let mut start = 0;
    let mut end = payload.len();
    if flags & FL_PADDED != 0 {
        if payload.is_empty() {
            return (Vec::new(), keep);
        }
        let pad = payload[0] as usize;
        end = end.saturating_sub(pad);
        start += 1;
        if flags & FL_PRIORITY != 0 {
            start += 5;
        }
    } else if flags & FL_PRIORITY != 0 {
        start += 5;
    }
    if flags & FL_PADDED != 0 || flags & FL_PRIORITY != 0 {
        keep &= !(FL_PADDED | FL_PRIORITY);
    }
    if start >= end || end > payload.len() {
        return (Vec::new(), keep);
    }
    (payload[start..end].to_vec(), keep)
}

// --- emit helpers ------------------------------------------------------------

/// A header block: HEADERS, then CONTINUATION frames until one ends it,
/// with no other frame in between (RFC 9113 §6.10).
struct Head {
    sid: u32,
    block: Vec<u8>,
    end_stream: bool,
}

/// Adds a HEADERS or CONTINUATION frame to the block that is arriving;
/// returns the block once it is whole.
fn head_frame(arriving: &mut Option<Head>, f: &Frame) -> Option<Head> {
    if f.ftype == F_HEADERS {
        *arriving = Some(Head { sid: f.sid, block: strip_flags(&f.payload, f.flags).0, end_stream: f.flags & FL_END_STREAM != 0 });
    } else if let Some(head) = arriving.as_mut().filter(|h| h.sid == f.sid) {
        head.block.extend_from_slice(&f.payload);
    }
    if f.flags & FL_END_HEADERS != 0 { arriving.take() } else { None }
}

/// Writes a whole header block as a HEADERS frame and the CONTINUATION
/// frames it needs, each of ≤ OUT_FRAME, on `ep`/`sid`. In one write, as
/// the other relay thread's frames may not come between them. Header
/// blocks use no window (RFC 9113 §5.2.1).
fn send_head(ep: &Endpoint, sid: u32, block: &[u8], end_stream: bool) -> io::Result<()> {
    let mut out = Vec::with_capacity(block.len() + 9 * (1 + block.len() / OUT_FRAME));
    let mut rest = block;
    loop {
        let (part, after) = rest.split_at(rest.len().min(OUT_FRAME));
        rest = after;
        let ftype = if out.is_empty() { F_HEADERS } else { F_CONTINUATION };
        let mut flags = if rest.is_empty() { FL_END_HEADERS } else { 0 };
        if out.is_empty() && end_stream {
            flags |= FL_END_STREAM;
        }
        out.extend_from_slice(&frame_header(part.len(), ftype, flags, sid));
        out.extend_from_slice(part);
        if rest.is_empty() {
            return ep.raw(&out);
        }
    }
}

/// Writes `payload` as DATA frames of ≤ OUT_FRAME on `ep`/`sid`,
/// waiting on `win`; END_STREAM rides the last frame.
fn send_data(ep: &Endpoint, win: &Win, sid: u32, payload: &[u8], end: bool) -> io::Result<()> {
    let mut off = 0;
    loop {
        let n = (payload.len() - off).min(OUT_FRAME);
        let last = off + n == payload.len();
        if n == 0 && !end {
            break;
        }
        let flags = if last && end { FL_END_STREAM } else { 0 };
        win.wait(sid, n)?;
        ep.frame(F_DATA, flags, sid, &payload[off..off + n])?;
        win.take(sid, n);
        off += n;
        if last {
            break;
        }
    }
    Ok(())
}

// --- sid maps -----------------------------------------------------------------

#[derive(Default)]
struct Sids {
    /// client stream id → builder stream id.
    c2b: HashMap<u32, u32>,
    /// builder stream id → client stream id.
    b2c: HashMap<u32, u32>,
    /// next odd builder stream id we assign (we are the h2 client).
    next_b: u32,
    /// builder stream id → client stream id of the calls the client gave
    /// up, for the header blocks that were on their way to it.
    cancelled: HashMap<u32, u32>,
}

impl Sids {
    fn new() -> Self {
        Sids { next_b: 1, ..Default::default() }
    }

    fn open_b(&mut self, c: u32) -> u32 {
        if let Some(&b) = self.c2b.get(&c) {
            return b;
        }
        let b = self.next_b;
        self.next_b += 2;
        self.c2b.insert(c, b);
        self.b2c.insert(b, c);
        b
    }

    fn cancel(&mut self, c: u32, b: u32) {
        self.close(c, b);
        self.cancelled.insert(b, c);
    }

    fn c_of(&self, b: u32) -> Option<u32> {
        self.b2c.get(&b).copied()
    }

    fn close(&mut self, c: u32, b: u32) {
        self.c2b.remove(&c);
        self.b2c.remove(&b);
        self.cancelled.remove(&b);
    }
}

// --- the client's header blocks -----------------------------------------------

/// The `Control/Solve` method path, as buildx's docker driver names it in
/// the request's `:path` (buildkit's `control.proto`, service
/// `moby.buildkit.v1.Control`).
const SOLVE_PATH: &str = "/moby.buildkit.v1.Control/Solve";

/// One header block's fields, as (name, value).
type HeaderFields = Vec<(Vec<u8>, Vec<u8>)>;

/// The client's HPACK encoder state, mirrored so each request's `:path`
/// can be read and the relay can tell a `Solve` from every other RPC. Both
/// hops relay header blocks verbatim — each side's dynamic table sees the
/// same block sequence — so only the client's blocks are decoded here.
struct Headers {
    /// Newest entry first, as the table indexes them (RFC 7541 §2.3.2).
    dynamic: std::collections::VecDeque<(Vec<u8>, Vec<u8>)>,
    size: usize,
    max: usize,
    /// A block that did not decode leaves the table out of step with the
    /// client's encoder, so no later block is trusted to name a path.
    broken: bool,
}

impl Headers {
    fn new() -> Headers {
        Headers { dynamic: std::collections::VecDeque::new(), size: 0, max: HPACK_TABLE_MAX, broken: false }
    }

    /// The `:path` one header block names, if the block decodes.
    fn path(&mut self, block: &[u8]) -> Option<String> {
        if self.broken {
            return None;
        }
        let fields = match self.block(block) {
            Ok(fields) => fields,
            Err(()) => {
                self.broken = true;
                return None;
            }
        };
        fields.into_iter().find(|(name, _)| name == b":path").map(|(_, value)| String::from_utf8_lossy(&value).into_owned())
    }

    /// One header block's fields, in order (RFC 7541 §3.2); `Err` for a
    /// block the decoder does not implement.
    fn block(&mut self, block: &[u8]) -> Result<HeaderFields, ()> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < block.len() {
            let first = *block.get(i).ok_or(())?;
            if first & 0x80 != 0 {
                let (index, next) = hpack_int(block, i, 7)?;
                i = next;
                out.push(self.lookup(index as usize)?);
            } else if first & 0xc0 == 0x40 || first & 0xf0 == 0x00 || first & 0xf0 == 0x10 {
                let prefix = if first & 0xc0 == 0x40 { 6 } else { 4 };
                let (index, mut next) = hpack_int(block, i, prefix)?;
                let name = if index == 0 {
                    let (name, after) = hpack_string(block, next)?;
                    next = after;
                    name
                } else {
                    self.lookup(index as usize)?.0
                };
                let (value, after) = hpack_string(block, next)?;
                i = after;
                if first & 0xc0 == 0x40 {
                    self.insert(name.clone(), value.clone());
                }
                out.push((name, value));
            } else if first & 0xe0 == 0x20 {
                let (max, next) = hpack_int(block, i, 5)?;
                i = next;
                self.max = (max as usize).min(HPACK_TABLE_MAX);
                self.evict();
            } else {
                return Err(());
            }
        }
        Ok(out)
    }

    /// The static table first, then the dynamic one, both 1-based.
    fn lookup(&self, index: usize) -> Result<(Vec<u8>, Vec<u8>), ()> {
        if index == 0 {
            return Err(());
        }
        if let Some((name, value)) = HPACK_STATIC.get(index - 1) {
            return Ok((name.as_bytes().to_vec(), value.as_bytes().to_vec()));
        }
        let (name, value) = self.dynamic.get(index - HPACK_STATIC.len() - 1).ok_or(())?;
        Ok((name.clone(), value.clone()))
    }

    /// Adds an entry the client indexed, evicting what no longer fits
    /// (RFC 7541 §4.4); an entry larger than the table empties it.
    fn insert(&mut self, name: Vec<u8>, value: Vec<u8>) {
        let entry = name.len() + value.len() + 32;
        if entry > self.max {
            self.dynamic.clear();
            self.size = 0;
            return;
        }
        self.dynamic.push_front((name, value));
        self.size += entry;
        self.evict();
    }

    fn evict(&mut self) {
        while self.size > self.max {
            let Some((name, value)) = self.dynamic.pop_back() else { break };
            self.size -= name.len() + value.len() + 32;
        }
    }
}

/// The largest dynamic table a header block may name, the default
/// SETTINGS_HEADER_TABLE_SIZE of RFC 7540 §6.5.2, which is what a gRPC
/// server advertises.
const HPACK_TABLE_MAX: usize = 4096;

/// RFC 7541 §5.1: an integer whose first `prefix` bits sit in `block[i]`.
fn hpack_int(block: &[u8], i: usize, prefix: u32) -> Result<(u64, usize), ()> {
    let first = *block.get(i).ok_or(())?;
    let mut i = i + 1;
    let mask = (1u16 << prefix) as u8 - 1;
    let mut value = (first & mask) as u64;
    if value < mask as u64 {
        return Ok((value, i));
    }
    let mut shift = 0u32;
    loop {
        let byte = *block.get(i).ok_or(())?;
        i += 1;
        value = value.checked_add(((byte & 0x7f) as u64) << shift).ok_or(())?;
        if byte & 0x80 == 0 {
            return Ok((value, i));
        }
        shift += 7;
        if shift > 63 {
            return Err(());
        }
    }
}

/// RFC 7541 §5.2: a string literal, Huffman-coded when its first bit is
/// set, and the offset just past it.
fn hpack_string(block: &[u8], i: usize) -> Result<(Vec<u8>, usize), ()> {
    let huffman = block.get(i).is_some_and(|b| b & 0x80 != 0);
    let (len, start) = hpack_int(block, i, 7)?;
    let end = start.checked_add(len as usize).ok_or(())?;
    let bytes = block.get(start..end).ok_or(())?;
    Ok((if huffman { huffman_decode(bytes)? } else { bytes.to_vec() }, end))
}

/// The string `input` codes (RFC 7541 §5.2) with the code of Appendix B.
fn huffman_decode(input: &[u8]) -> Result<Vec<u8>, ()> {
    let mut out = Vec::new();
    let (mut code, mut bits) = (0u32, 0u32);
    for byte in input {
        for bit in (0..8).rev() {
            code = (code << 1) | ((byte >> bit) & 1) as u32;
            bits += 1;
            match HUFFMAN.iter().position(|&(c, l)| l as u32 == bits && c == code) {
                Some(256) => return Err(()),
                Some(symbol) => {
                    out.push(symbol as u8);
                    code = 0;
                    bits = 0;
                }
                None if bits >= 30 => return Err(()),
                None => {}
            }
        }
    }
    // What is left is padding: the leading bits of EOS, fewer than a byte.
    if bits > 7 || code != (1u32 << bits) - 1 {
        return Err(());
    }
    Ok(out)
}

/// The Huffman code of RFC 7541 Appendix B: each symbol's code and its
/// bit length, the last entry EOS.
const HUFFMAN: [(u32, u8); 257] = [
    (0x1ff8, 13), (0x7fffd8, 23), (0xfffffe2, 28), (0xfffffe3, 28),
    (0xfffffe4, 28), (0xfffffe5, 28), (0xfffffe6, 28), (0xfffffe7, 28),
    (0xfffffe8, 28), (0xffffea, 24), (0x3ffffffc, 30), (0xfffffe9, 28),
    (0xfffffea, 28), (0x3ffffffd, 30), (0xfffffeb, 28), (0xfffffec, 28),
    (0xfffffed, 28), (0xfffffee, 28), (0xfffffef, 28), (0xffffff0, 28),
    (0xffffff1, 28), (0xffffff2, 28), (0x3ffffffe, 30), (0xffffff3, 28),
    (0xffffff4, 28), (0xffffff5, 28), (0xffffff6, 28), (0xffffff7, 28),
    (0xffffff8, 28), (0xffffff9, 28), (0xffffffa, 28), (0xffffffb, 28),
    (0x14, 6), (0x3f8, 10), (0x3f9, 10), (0xffa, 12),
    (0x1ff9, 13), (0x15, 6), (0xf8, 8), (0x7fa, 11),
    (0x3fa, 10), (0x3fb, 10), (0xf9, 8), (0x7fb, 11),
    (0xfa, 8), (0x16, 6), (0x17, 6), (0x18, 6),
    (0x0, 5), (0x1, 5), (0x2, 5), (0x19, 6),
    (0x1a, 6), (0x1b, 6), (0x1c, 6), (0x1d, 6),
    (0x1e, 6), (0x1f, 6), (0x5c, 7), (0xfb, 8),
    (0x7ffc, 15), (0x20, 6), (0xffb, 12), (0x3fc, 10),
    (0x1ffa, 13), (0x21, 6), (0x5d, 7), (0x5e, 7),
    (0x5f, 7), (0x60, 7), (0x61, 7), (0x62, 7),
    (0x63, 7), (0x64, 7), (0x65, 7), (0x66, 7),
    (0x67, 7), (0x68, 7), (0x69, 7), (0x6a, 7),
    (0x6b, 7), (0x6c, 7), (0x6d, 7), (0x6e, 7),
    (0x6f, 7), (0x70, 7), (0x71, 7), (0x72, 7),
    (0xfc, 8), (0x73, 7), (0xfd, 8), (0x1ffb, 13),
    (0x7fff0, 19), (0x1ffc, 13), (0x3ffc, 14), (0x22, 6),
    (0x7ffd, 15), (0x3, 5), (0x23, 6), (0x4, 5),
    (0x24, 6), (0x5, 5), (0x25, 6), (0x26, 6),
    (0x27, 6), (0x6, 5), (0x74, 7), (0x75, 7),
    (0x28, 6), (0x29, 6), (0x2a, 6), (0x7, 5),
    (0x2b, 6), (0x76, 7), (0x2c, 6), (0x8, 5),
    (0x9, 5), (0x2d, 6), (0x77, 7), (0x78, 7),
    (0x79, 7), (0x7a, 7), (0x7b, 7), (0x7ffe, 15),
    (0x7fc, 11), (0x3ffd, 14), (0x1ffd, 13), (0xffffffc, 28),
    (0xfffe6, 20), (0x3fffd2, 22), (0xfffe7, 20), (0xfffe8, 20),
    (0x3fffd3, 22), (0x3fffd4, 22), (0x3fffd5, 22), (0x7fffd9, 23),
    (0x3fffd6, 22), (0x7fffda, 23), (0x7fffdb, 23), (0x7fffdc, 23),
    (0x7fffdd, 23), (0x7fffde, 23), (0xffffeb, 24), (0x7fffdf, 23),
    (0xffffec, 24), (0xffffed, 24), (0x3fffd7, 22), (0x7fffe0, 23),
    (0xffffee, 24), (0x7fffe1, 23), (0x7fffe2, 23), (0x7fffe3, 23),
    (0x7fffe4, 23), (0x1fffdc, 21), (0x3fffd8, 22), (0x7fffe5, 23),
    (0x3fffd9, 22), (0x7fffe6, 23), (0x7fffe7, 23), (0xffffef, 24),
    (0x3fffda, 22), (0x1fffdd, 21), (0xfffe9, 20), (0x3fffdb, 22),
    (0x3fffdc, 22), (0x7fffe8, 23), (0x7fffe9, 23), (0x1fffde, 21),
    (0x7fffea, 23), (0x3fffdd, 22), (0x3fffde, 22), (0xfffff0, 24),
    (0x1fffdf, 21), (0x3fffdf, 22), (0x7fffeb, 23), (0x7fffec, 23),
    (0x1fffe0, 21), (0x1fffe1, 21), (0x3fffe0, 22), (0x1fffe2, 21),
    (0x7fffed, 23), (0x3fffe1, 22), (0x7fffee, 23), (0x7fffef, 23),
    (0xfffea, 20), (0x3fffe2, 22), (0x3fffe3, 22), (0x3fffe4, 22),
    (0x7ffff0, 23), (0x3fffe5, 22), (0x3fffe6, 22), (0x7ffff1, 23),
    (0x3ffffe0, 26), (0x3ffffe1, 26), (0xfffeb, 20), (0x7fff1, 19),
    (0x3fffe7, 22), (0x7ffff2, 23), (0x3fffe8, 22), (0x1ffffec, 25),
    (0x3ffffe2, 26), (0x3ffffe3, 26), (0x3ffffe4, 26), (0x7ffffde, 27),
    (0x7ffffdf, 27), (0x3ffffe5, 26), (0xfffff1, 24), (0x1ffffed, 25),
    (0x7fff2, 19), (0x1fffe3, 21), (0x3ffffe6, 26), (0x7ffffe0, 27),
    (0x7ffffe1, 27), (0x3ffffe7, 26), (0x7ffffe2, 27), (0xfffff2, 24),
    (0x1fffe4, 21), (0x1fffe5, 21), (0x3ffffe8, 26), (0x3ffffe9, 26),
    (0xffffffd, 28), (0x7ffffe3, 27), (0x7ffffe4, 27), (0x7ffffe5, 27),
    (0xfffec, 20), (0xfffff3, 24), (0xfffed, 20), (0x1fffe6, 21),
    (0x3fffe9, 22), (0x1fffe7, 21), (0x1fffe8, 21), (0x7ffff3, 23),
    (0x3fffea, 22), (0x3fffeb, 22), (0x1ffffee, 25), (0x1ffffef, 25),
    (0xfffff4, 24), (0xfffff5, 24), (0x3ffffea, 26), (0x7ffff4, 23),
    (0x3ffffeb, 26), (0x7ffffe6, 27), (0x3ffffec, 26), (0x3ffffed, 26),
    (0x7ffffe7, 27), (0x7ffffe8, 27), (0x7ffffe9, 27), (0x7ffffea, 27),
    (0x7ffffeb, 27), (0xffffffe, 28), (0x7ffffec, 27), (0x7ffffed, 27),
    (0x7ffffee, 27), (0x7ffffef, 27), (0x7fffff0, 27), (0x3ffffee, 26),
    (0x3fffffff, 30),
];

/// The HPACK static table (RFC 7541 Appendix A).
const HPACK_STATIC: [(&str, &str); 61] = [
    (":authority", ""),
    (":method", "GET"),
    (":method", "POST"),
    (":path", "/"),
    (":path", "/index.html"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "200"),
    (":status", "204"),
    (":status", "206"),
    (":status", "304"),
    (":status", "400"),
    (":status", "404"),
    (":status", "500"),
    ("accept-charset", ""),
    ("accept-encoding", "gzip, deflate"),
    ("accept-language", ""),
    ("accept-ranges", ""),
    ("accept", ""),
    ("access-control-allow-origin", ""),
    ("age", ""),
    ("allow", ""),
    ("authorization", ""),
    ("cache-control", ""),
    ("content-disposition", ""),
    ("content-encoding", ""),
    ("content-language", ""),
    ("content-length", ""),
    ("content-location", ""),
    ("content-range", ""),
    ("content-type", ""),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("expect", ""),
    ("expires", ""),
    ("from", ""),
    ("host", ""),
    ("if-match", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("if-range", ""),
    ("if-unmodified-since", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("max-forwards", ""),
    ("proxy-authenticate", ""),
    ("proxy-authorization", ""),
    ("range", ""),
    ("referer", ""),
    ("refresh", ""),
    ("retry-after", ""),
    ("server", ""),
    ("set-cookie", ""),
    ("strict-transport-security", ""),
    ("transfer-encoding", ""),
    ("user-agent", ""),
    ("vary", ""),
    ("via", ""),
    ("www-authenticate", ""),
];

// --- SolveRequest rewrite -----------------------------------------------------

/// What one `Solve` asks of the docker driver's `moby` exporter, which
/// standalone BuildKit does not have. ctrs answers it as an image push to
/// its mirror, which is the local image store, plus the push to the named
/// registries when `push=true`.
#[derive(Debug, PartialEq)]
enum SolvePlan {
    /// No `moby` exporter: the request goes to BuildKit byte for byte.
    Forward,
    /// The request to send instead, and the mirror pushes whose images get
    /// the user's tags when the solve ends.
    Rewrite { msg: Vec<u8>, loads: Vec<Load> },
    /// A request the local image store cannot honor: the client gets this
    /// error and BuildKit never runs the solve.
    Refuse(String),
}

/// One `moby` export into the local store: the mirror repo BuildKit
/// pushes to, the tags the image gets (none: untagged, known by its
/// config digest) and the names the export was asked for, as moby
/// reports them back.
#[derive(Debug, PartialEq)]
struct Load {
    repo: String,
    tags: Vec<String>,
    names: Vec<String>,
    /// The solve's `Ref`, which dockerd's exporter keeps as the image's
    /// build reference (`daemon/internal/builder-next/exporter`).
    build_ref: String,
}

/// Exporter attributes carried unchanged to BuildKit's image exporter:
/// they shape the layers, config and manifest format it pushes.
const CARRY_ATTRS: &[&str] = &[
    "compression",
    "compression-level",
    "force-compression",
    "oci-mediatypes",
    "oci-artifact",
    "rewrite-timestamp",
    "source-date-epoch",
    "buildinfo",
    "buildinfo-attrs",
    "attestation-inline",
    "prefer-nondist-layers",
    "registry.insecure",
];
/// The compatibility version dockerd's BuildKit (v0.30) builds at when the
/// client names none, BuildKit's `CompatibilityVersion015`, and the one
/// every solve ctrs forwards asks for: at 0.31, the default of the managed
/// BuildKit (v0.35), an image export uses OCI media types and makes
/// attestation manifests OCI artifacts; at 0.15 it uses Docker media types
/// unless attestations or annotations need OCI ones.
const DOCKERD_COMPATIBILITY_VERSION: u64 = 20;
/// Attributes that only steer how moby reports or unpacks its result:
/// buildx sends `prefer-image-digest` with every docker-driver export and
/// `unpack=false` with `type=registry`.
const DROP_ATTRS: &[&str] = &["prefer-image-digest", "unpack"];

/// Go's `strconv.ParseBool`, with BuildKit's empty value meaning true.
fn export_bool(key: &str, value: &str) -> Result<bool, String> {
    match value {
        "" | "1" | "t" | "T" | "true" | "TRUE" | "True" => Ok(true),
        "0" | "f" | "F" | "false" | "FALSE" | "False" => Ok(false),
        _ => Err(format!("non-bool value {value:?} specified for {key}")),
    }
}

/// A `moby` exporter's request, read the way moby reads it.
#[derive(Debug, Default)]
struct MobyExport {
    names: Vec<String>,
    push: bool,
    store: bool,
    carried: Vec<(String, String)>,
}

fn read_moby(attrs: &[(String, String)]) -> Result<MobyExport, String> {
    let mut m = MobyExport { store: true, ..MobyExport::default() };
    for (k, v) in attrs {
        match k.as_str() {
            "name" => m.names = v.split(',').map(str::trim).filter(|n| !n.is_empty()).map(str::to_owned).collect(),
            "push" => m.push = export_bool(k, v)?,
            "store" => m.store = export_bool(k, v)?,
            "push-by-digest" => {
                if export_bool(k, v)? {
                    return Err("push-by-digest is not implemented for the docker driver: use a docker-container builder".into());
                }
            }
            key if DROP_ATTRS.contains(&key) => {}
            key if key.starts_with("annotation") || CARRY_ATTRS.contains(&key) => m.carried.push((k.clone(), v.clone())),
            key => return Err(format!("ctrs does not implement the image export option {key} for the docker driver: use a docker-container builder")),
        }
    }
    Ok(m)
}

/// The tag the store records for an exported name, as moby normalizes
/// it: `app` is `app:latest`.
fn local_tag(name: &str) -> Result<String, String> {
    let r = ctrs_image::Reference::parse(name).map_err(|e| e.to_string())?;
    if r.is_digest() {
        return Err(format!("invalid reference format: {name}: a tag, not a digest"));
    }
    Ok(r.short())
}

fn exporter_message(attrs: &[(String, String)]) -> Vec<u8> {
    let mut em = Vec::new();
    put_bytes(&mut em, 1, b"image");
    for (k, v) in attrs {
        put_bytes(&mut em, 2, &entry_bytes(k, v));
    }
    em
}

/// The standalone-BuildKit `image` exporter for one `moby` export:
/// pushes to the mirror (`store`) and to the user's names (`push`) in one
/// exporter, so the store and the registry get the same manifest.
fn translate_moby(m: &MobyExport, build_ref: &str, mirror: &mut dyn FnMut() -> Option<PushTarget>) -> Result<(Vec<u8>, Option<Load>), String> {
    let mut targets = Vec::new();
    let mut load = None;
    if m.store {
        let tags = m.names.iter().map(|n| local_tag(n)).collect::<Result<Vec<_>, _>>()?;
        let target = mirror().ok_or("ctrs's image mirror is not listening, so the build cannot load into its image store; the daemon log says why")?;
        targets.push(target.push_ref);
        load = Some(Load { repo: target.repo, tags, names: m.names.clone(), build_ref: build_ref.to_owned() });
    }
    if m.push {
        if m.names.is_empty() {
            return Err("tag is needed when pushing to registry".into());
        }
        targets.extend(m.names.iter().cloned());
    }
    let mut attrs = Vec::new();
    if !targets.is_empty() {
        attrs.push(("name".to_owned(), targets.join(",")));
        attrs.push(("push".to_owned(), "true".to_owned()));
    }
    attrs.extend(m.carried.iter().cloned());
    Ok((exporter_message(&attrs), load))
}

/// Plans a message of a `Control/Solve` stream: every `moby` exporter
/// becomes an `image` export in the same position (BuildKit names an
/// exporter's session targets by its index), the deprecated single-exporter
/// fields go, as BuildKit ignores them once `Exporters` is set, and a solve
/// with no `moby` export is still pinned to dockerd's compatibility version,
/// whatever its exporter (`docker`, `oci`, `tar`, `local` or `image`) names.
/// `mirror` hands out one push target per stored export.
fn plan_solve(msg: &[u8], mirror: &mut dyn FnMut() -> Option<PushTarget>) -> SolvePlan {
    plan_exports(msg, mirror, true)
}

/// Plans a message whose stream's path could not be read: one carrying a
/// `moby` exporter is still a docker-driver solve, and every other RPC's
/// message passes through untouched.
fn plan_unread(msg: &[u8], mirror: &mut dyn FnMut() -> Option<PushTarget>) -> SolvePlan {
    plan_exports(msg, mirror, false)
}

fn plan_exports(msg: &[u8], mirror: &mut dyn FnMut() -> Option<PushTarget>, solve: bool) -> SolvePlan {
    let Some(fields) = parse_fields(msg) else { return SolvePlan::Forward };
    let mut exporters = Vec::new();
    for (i, f) in fields.iter().enumerate().filter(|(_, f)| f.field == 13 && f.wire == 2) {
        let Some((kind, attrs)) = parse_exporter(&msg[f.content.0..f.content.1]) else { return SolvePlan::Forward };
        exporters.push((Some(i), kind, attrs));
    }
    let deprecated = fields.iter().find(|f| f.field == 3 && f.wire == 2).map(|f| &msg[f.content.0..f.content.1]);
    if exporters.is_empty() && deprecated == Some(b"moby".as_slice()) {
        let attrs: Option<Vec<_>> = fields.iter().filter(|f| f.field == 4 && f.wire == 2).map(|f| parse_map_entry(&msg[f.content.0..f.content.1])).collect();
        let Some(attrs) = attrs else { return SolvePlan::Forward };
        exporters.push((None, "moby".to_owned(), attrs));
    }
    if !exporters.iter().any(|(_, kind, _)| kind == "moby") {
        if !solve || fields.iter().any(|f| f.field == 16) {
            return SolvePlan::Forward;
        }
        let mut out = Vec::with_capacity(msg.len() + 3);
        for f in &fields {
            out.extend_from_slice(&msg[f.start..f.end]);
        }
        put_key(&mut out, 16, 0);
        put_varint(&mut out, DOCKERD_COMPATIBILITY_VERSION);
        return SolvePlan::Rewrite { msg: out, loads: Vec::new() };
    }
    let build_ref = fields
        .iter()
        .find(|f| f.field == 1 && f.wire == 2)
        .and_then(|f| std::str::from_utf8(&msg[f.content.0..f.content.1]).ok())
        .unwrap_or_default()
        .to_owned();
    let mut replaced = HashMap::new();
    let mut appended = Vec::new();
    let mut loads = Vec::new();
    for (at, kind, attrs) in &exporters {
        if kind != "moby" {
            continue;
        }
        let m = match read_moby(attrs) {
            Ok(m) => m,
            Err(e) => return SolvePlan::Refuse(e),
        };
        let (em, load) = match translate_moby(&m, &build_ref, mirror) {
            Ok(t) => t,
            Err(e) => return SolvePlan::Refuse(e),
        };
        loads.extend(load);
        match at {
            Some(i) => {
                replaced.insert(*i, em);
            }
            None => appended.push(em),
        }
    }
    let mut out = Vec::with_capacity(msg.len() + 256);
    for (i, f) in fields.iter().enumerate() {
        if f.field == 3 || f.field == 4 {
            continue;
        }
        match replaced.get(&i) {
            Some(em) => put_bytes(&mut out, 13, em),
            None => out.extend_from_slice(&msg[f.start..f.end]),
        }
    }
    for em in &appended {
        put_bytes(&mut out, 13, em);
    }
    if !fields.iter().any(|f| f.field == 16) {
        put_key(&mut out, 16, 0);
        put_varint(&mut out, DOCKERD_COMPATIBILITY_VERSION);
    }
    SolvePlan::Rewrite { msg: out, loads }
}

/// gRPC's percent-encoding for `grpc-message`.
fn grpc_message(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if (0x20..0x7f).contains(&b) && b != b'%' {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A trailers-only gRPC response with FAILED_PRECONDITION. Its fields are
/// HPACK literals without indexing, so the client's dynamic table stays
/// in step with BuildKit's encoder, whose blocks are relayed verbatim.
fn grpc_error_block(message: &str) -> Vec<u8> {
    let mut h = vec![0x88]; // :status 200 (static index 8)
    hpack_lit(&mut h, "content-type", "application/grpc");
    put_grpc_status(&mut h, "9", message);
    h
}

/// The status a trailer block ends with, as literals too.
fn put_grpc_status(block: &mut Vec<u8>, code: &str, message: &str) {
    hpack_lit(block, "grpc-status", code);
    hpack_lit(block, "grpc-message", &grpc_message(message));
}

/// UNKNOWN, the status BuildKit gives a solve that failed.
const GRPC_UNKNOWN: &str = "2";

/// The SolveResponse (`ExporterResponse` = 1, a string map) as moby's
/// exporter would answer: `image.name` lists the names asked for, not
/// the mirror's, and `containerimage.config.digest` names the stored
/// image, which buildx's `--iidfile` and `-q` prefer over the root
/// manifest digest (ctrs's image ids are config digests).
fn rewrite_response(msg: &[u8], loads: &[Load], config_digest: Option<&str>) -> Option<Vec<u8>> {
    let fields = parse_fields(msg)?;
    let names: Vec<&str> = loads.iter().flat_map(|l| l.names.iter().map(String::as_str)).collect();
    let mut out = Vec::with_capacity(msg.len());
    let mut has_config = false;
    for f in &fields {
        if f.field != 1 || f.wire != 2 {
            out.extend_from_slice(&msg[f.start..f.end]);
            continue;
        }
        let (k, _) = parse_map_entry(&msg[f.content.0..f.content.1])?;
        if k == "image.name" {
            if !names.is_empty() {
                put_bytes(&mut out, 1, &entry_bytes(&k, &names.join(",")));
            }
            continue;
        }
        has_config |= k == "containerimage.config.digest";
        out.extend_from_slice(&msg[f.start..f.end]);
    }
    if let (false, Some(d)) = (has_config, config_digest) {
        put_bytes(&mut out, 1, &entry_bytes("containerimage.config.digest", d));
    }
    Some(out)
}

fn entry_bytes(k: &str, v: &str) -> Vec<u8> {
    let mut e = Vec::new();
    put_bytes(&mut e, 1, k.as_bytes());
    put_bytes(&mut e, 2, v.as_bytes());
    e
}

fn varint(msg: &[u8], i: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    let mut shift = 0u32;
    loop {
        let b = *msg.get(*i)?;
        *i += 1;
        v |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Some(v);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn put_key(out: &mut Vec<u8>, field: u32, wire: u8) {
    put_varint(out, ((field as u64) << 3) | wire as u64);
}

fn put_bytes(out: &mut Vec<u8>, field: u32, bytes: &[u8]) {
    put_key(out, field, 2);
    put_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

/// A field's absolute span within the message: `start..end` covers
/// key + length + content; `content` covers just the value bytes.
struct Field {
    field: u32,
    wire: u8,
    start: usize,
    end: usize,
    content: (usize, usize),
}

fn parse_fields(msg: &[u8]) -> Option<Vec<Field>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < msg.len() {
        let start = i;
        let key = varint(msg, &mut i)?;
        let field = (key >> 3) as u32;
        let wire = (key & 7) as u8;
        let content_start;
        match wire {
            0 => {
                content_start = i;
                varint(msg, &mut i)?;
            }
            1 => {
                content_start = i;
                i = i.checked_add(8)?;
            }
            2 => {
                let l = varint(msg, &mut i)? as usize;
                content_start = i;
                i = i.checked_add(l)?;
            }
            5 => {
                content_start = i;
                i = i.checked_add(4)?;
            }
            _ => return None,
        }
        if i > msg.len() {
            return None;
        }
        out.push(Field { field, wire, start, end: i, content: (content_start, i) });
    }
    Some(out)
}

/// A string map entry message: {1: key, 2: value}.
fn parse_map_entry(msg: &[u8]) -> Option<(String, String)> {
    let fields = parse_fields(msg)?;
    let mut k = None;
    let mut v = None;
    for f in fields {
        if f.wire != 2 {
            return None;
        }
        let s = std::str::from_utf8(&msg[f.content.0..f.content.1]).ok()?;
        match f.field {
            1 => k = Some(s.to_owned()),
            2 => v = Some(s.to_owned()),
            _ => {}
        }
    }
    Some((k?, v?))
}

/// The `Exporter` message: Type=1, Attrs=2 (repeated map entries).
fn parse_exporter(msg: &[u8]) -> Option<(String, Vec<(String, String)>)> {
    let fields = parse_fields(msg)?;
    let mut ty = None;
    let mut attrs = Vec::new();
    for f in fields {
        if f.wire != 2 {
            return None;
        }
        let bytes = &msg[f.content.0..f.content.1];
        match f.field {
            1 => ty = Some(std::str::from_utf8(bytes).ok()?.to_owned()),
            2 => attrs.push(parse_map_entry(bytes)?),
            _ => return None,
        }
    }
    Some((ty?, attrs))
}

// --- /grpc -------------------------------------------------------------------

/// Rewritten solves waiting for their trailers: builder stream id → the
/// mirror pushes to retag.
type Pending = Arc<Mutex<HashMap<u32, Vec<Load>>>>;

fn grpc(engine: &Arc<Engine>, early: Vec<u8>, sock: UnixStream, backend: UnixStream) -> io::Result<()> {
    let _reading = super::mirror::reading(&engine.store);
    let cli_rd_sock = sock.try_clone()?;
    let be_rd_sock = backend.try_clone()?;
    let cli_ep = Arc::new(Endpoint::new(sock));
    let be_ep = Arc::new(Endpoint::new(backend));

    // Server connection preface on the client hop: SETTINGS with a
    // big stream window, then a conn-level WINDOW_UPDATE.
    cli_ep.raw(&settings_frame(BIG_WINDOW))?;
    cli_ep.raw(&window_update_frame(0, BIG_WINDOW))?;
    // Client connection preface on the builder hop.
    be_ep.raw(H2_PREFACE)?;
    be_ep.raw(&settings_frame(BIG_WINDOW))?;
    be_ep.raw(&window_update_frame(0, BIG_WINDOW))?;

    let cli_send = Arc::new(Win::new());
    let be_send = Arc::new(Win::new());
    let sids = Arc::new(Mutex::new(Sids::new()));
    let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
    let dead = Arc::new(AtomicBool::new(false));

    // client → builder
    let t1 = {
        let be_ep = be_ep.clone();
        let cli_ep = cli_ep.clone();
        let be_send = be_send.clone();
        let cli_send = cli_send.clone();
        let sids = sids.clone();
        let pending = pending.clone();
        let dead = dead.clone();
        let engine = engine.clone();
        std::thread::Builder::new()
            .name("ctrs-h2c-req".into())
            .spawn(move || relay_c2b(FrameReader::new(cli_rd_sock, early), be_ep, cli_ep, be_send, cli_send, sids, pending, engine, dead))
    }?;

    // builder → client (runs on this thread)
    let r = relay_b2c(FrameReader::new(be_rd_sock, Vec::new()), cli_ep.clone(), be_ep.clone(), cli_send, be_send, sids, pending.clone(), engine.clone(), dead.clone());
    let _ = t1.join();
    // Anything still pending never saw trailers: drop its mirror
    // records so a retry starts clean.
    let leftovers: Vec<_> = pending.lock().unwrap_or_else(|e| e.into_inner()).drain().collect();
    for load in leftovers.into_iter().flat_map(|(_, loads)| loads) {
        super::builder::discard_pushed(engine, &load.repo);
    }
    r
}

/// Reads client-conn frames, forwards stream data to buildkitd.
/// `cli_send` is fed by the client's SETTINGS/WINDOW_UPDATE (my send
/// window toward the client); `be_send` is consumed for writes toward
/// buildkitd and fed by the other thread.
fn relay_c2b<R: Read>(
    rd: FrameReader<R>,
    be_ep: Arc<Endpoint>,
    cli_ep: Arc<Endpoint>,
    be_send: Arc<Win>,
    cli_send: Arc<Win>,
    sids: Arc<Mutex<Sids>>,
    pending: Pending,
    engine: Arc<Engine>,
    dead: Arc<AtomicBool>,
) -> io::Result<()> {
    relay_c2b_run(rd, be_ep.clone(), cli_ep, be_send, cli_send, sids, pending, engine, dead)
}

fn relay_c2b_run<R: Read>(
    mut rd: FrameReader<R>,
    be_ep: Arc<Endpoint>,
    cli_ep: Arc<Endpoint>,
    be_send: Arc<Win>,
    cli_send: Arc<Win>,
    sids: Arc<Mutex<Sids>>,
    pending: Pending,
    engine: Arc<Engine>,
    dead: Arc<AtomicBool>,
) -> io::Result<()> {
    let r = (|| -> io::Result<()> {
    rd.preface()?;
    // Per-stream bytes awaiting their first complete grpc message.
    let mut cbuf: HashMap<u32, (Vec<u8>, bool)> = HashMap::new();
    // Client stream ids whose first gRPC message was already relayed;
    // only that message is eligible for the Solve rewrite.
    let mut seen_first: std::collections::HashSet<u32> = std::collections::HashSet::new();
    // The client's HPACK encoder, mirrored to read each request's `:path`,
    // and each stream's answer: `true` for a `Control/Solve`, `false` for
    // any other RPC, absent while the path is unread.
    let mut headers = Headers::new();
    let mut solves: HashMap<u32, bool> = HashMap::new();
    let mut arriving = None;
    let mut refused_builder_sid: HashMap<u32, u32> = HashMap::new();
    loop {
        if dead.load(Ordering::Relaxed) {
            return Ok(());
        }
        let Some(f) = rd.frame()? else { break Ok(()) };
        credit(&cli_ep, &f)?;
        match f.ftype {
            F_SETTINGS if f.flags & FL_ACK == 0 => {
                let mut i = 0;
                let mut initial = None;
                while i + 6 <= f.payload.len() {
                    let id = u16::from_be_bytes([f.payload[i], f.payload[i + 1]]);
                    let v = u32::from_be_bytes([f.payload[i + 2], f.payload[i + 3], f.payload[i + 4], f.payload[i + 5]]);
                    if id == S_INITIAL_WINDOW_SIZE {
                        initial = Some(v);
                    }
                    i += 6;
                }
                if let Some(v) = initial {
                    cli_send.settings(v);
                }
                cli_ep.raw(&ack_frame(F_SETTINGS))?;
            }
            F_WINDOW_UPDATE => {
                if f.payload.len() >= 4 {
                    let inc = u32::from_be_bytes([f.payload[0], f.payload[1], f.payload[2], f.payload[3]]) & 0x7fff_ffff;
                    cli_send.update(f.sid, inc);
                }
            }
            F_PING if f.flags & FL_ACK == 0 => {
                let mut p = [0u8; 8];
                p.copy_from_slice(&f.payload[..f.payload.len().min(8)]);
                cli_ep.frame(F_PING, FL_ACK, 0, &p)?;
            }
            F_GOAWAY => {
                crate::diag::warn!("builder sent GOAWAY on grpc relay", payload = format!("{:?}", &f.payload[..f.payload.len().min(8)]));
                break Ok(());
            }
            F_HEADERS | F_CONTINUATION if f.sid != 0 => {
                let Some(head) = head_frame(&mut arriving, &f) else { continue };
                // The request's path says whether it is a `Control/Solve`;
                // a trailer block names none, keeping the stream's answer.
                // A block that does not decode leaves every later one
                // unread, and the relay falls back to the first message's
                // exporters.
                if let Some(path) = headers.path(&head.block) {
                    solves.insert(f.sid, path == SOLVE_PATH);
                }
                // A refused stream's header blocks still reach BuildKit:
                // its HPACK decoder must see every block the client encoded.
                let b = match refused_builder_sid.get(&f.sid) {
                    Some(&b) => b,
                    None => sids.lock().unwrap_or_else(|e| e.into_inner()).open_b(f.sid),
                };
                send_head(&be_ep, b, &head.block, head.end_stream)?;
            }
            F_DATA | F_RST if refused_builder_sid.contains_key(&f.sid) => {}
            F_DATA if f.sid != 0 => {
                let (data, _) = strip_flags(&f.payload, f.flags);
                let end = f.flags & FL_END_STREAM != 0;
                let b = {
                    let mut s = sids.lock().unwrap_or_else(|e| e.into_inner());
                    s.open_b(f.sid)
                };
                if seen_first.contains(&f.sid) || solves.get(&f.sid) == Some(&false) {
                    send_data(&be_ep, &be_send, b, &data, end)?;
                    continue;
                }
                // A Solve stream's first bytes are one gRPC message; buffer
                // until it completes so the request can be rewritten. A
                // stream whose path could not be read is buffered the same
                // way, for a `moby` exporter that identifies it. Later
                // messages on the same stream pass through.
                let (mut buf, mut ended) = cbuf.remove(&f.sid).unwrap_or_default();
                buf.extend_from_slice(&data);
                ended |= end;
                if buf.len() >= 5 {
                    let mlen = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
                    if buf.len() >= 5 + mlen || ended {
                        let take = (5 + mlen).min(buf.len());
                        let msg = &buf[..take];
                        let rest = &buf[take..];
                        let mut targets = Vec::new();
                        // BuildKit writes to the VM's data disk, which waits for the Mac's space (CTRS-255).
                        let mac_full = if solves.get(&f.sid) == Some(&true) { engine.check_mac_space().err() } else { None };
                        let plan = if let Some(e) = mac_full {
                            SolvePlan::Refuse(e.to_string())
                        } else if msg.len() >= 5 && msg[0] == 0 {
                            let mut mirror = || {
                                let target = super::mirror::push_target(&engine);
                                targets.extend(target.as_ref().map(|t| t.repo.clone()));
                                target
                            };
                            let body = &msg[5..msg.len().min(5 + mlen)];
                            if solves.get(&f.sid) == Some(&true) { plan_solve(body, &mut mirror) } else { plan_unread(body, &mut mirror) }
                        } else {
                            SolvePlan::Forward
                        };
                        seen_first.insert(f.sid);
                        let mut emit: Vec<u8> = Vec::new();
                        match plan {
                            SolvePlan::Forward => emit.extend_from_slice(msg),
                            SolvePlan::Rewrite { msg: new_msg, loads } => {
                                emit.push(0);
                                emit.extend_from_slice(&(new_msg.len() as u32).to_be_bytes());
                                emit.extend_from_slice(&new_msg);
                                // Only a stored image's response is rewritten.
                                if !loads.is_empty() {
                                    pending.lock().unwrap_or_else(|e| e.into_inner()).insert(b, loads);
                                }
                            }
                            SolvePlan::Refuse(why) => {
                                for repo in &targets {
                                    super::builder::discard_pushed(&engine, repo);
                                }
                                crate::diag::warn!("build refused", error = why.clone());
                                cli_ep.frame(F_HEADERS, FL_END_HEADERS | FL_END_STREAM, f.sid, &grpc_error_block(&why))?;
                                be_ep.frame(F_RST, 0, b, &RST_CANCEL.to_be_bytes())?;
                                sids.lock().unwrap_or_else(|e| e.into_inner()).cancel(f.sid, b);
                                be_send.close(b);
                                cli_send.close(f.sid);
                                refused_builder_sid.insert(f.sid, b);
                                continue;
                            }
                        }
                        emit.extend_from_slice(rest);
                        send_data(&be_ep, &be_send, b, &emit, ended)?;
                        continue;
                    }
                }
                cbuf.insert(f.sid, (buf, ended));
            }
            F_RST if f.sid != 0 => {
                let (b, c) = {
                    let mut s = sids.lock().unwrap_or_else(|e| e.into_inner());
                    let b = s.open_b(f.sid);
                    (b, f.sid)
                };
                cbuf.remove(&c);
                solves.remove(&c);
                for load in pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&b).into_iter().flatten() {
                    super::builder::discard_pushed(&engine, &load.repo);
                }
                {
                    let mut s = sids.lock().unwrap_or_else(|e| e.into_inner());
                    s.cancel(c, b);
                }
                be_send.close(b);
                if f.payload.len() >= 4 {
                    let code = u32::from_be_bytes([f.payload[0], f.payload[1], f.payload[2], f.payload[3]]);
                    crate::diag::warn!("builder reset grpc stream", sid = b, code = code);
                }
                be_ep.frame(F_RST, 0, b, &f.payload)?;
            }
            _ => {}
        }
    }
    })();
    be_ep.shutdown();
    // The other direction may be waiting for this client to read.
    cli_send.end();
    r
}

/// BuildKit's image exporter names the config of a manifest it made, and
/// Docker's containerd store keeps that on the image's target, so a save
/// writes it; the classic builder's images have none.
fn annotate_exported(engine: &Engine, images: &[ctrs_image::Image]) {
    for image in images.iter().filter(|i| i.root.as_deref() == Some(i.digest.as_str())) {
        let annotations = std::collections::BTreeMap::from([("config.digest".to_owned(), image.config_digest.clone())]);
        if let Err(e) = engine.store.annotate_root(&image.digest, annotations) {
            crate::diag::warn!("builder could not keep its image's annotations", error = e);
        }
    }
}

/// Keeps the solve's `Ref` as each stored image's build reference, as
/// dockerd's exporter labels its content with `moby/build.ref.REF` and
/// `{"createdAt": ...}` for the time the build ran
/// (`daemon/internal/builder-next/exporter/wrapper.go`), which image
/// inspect's `Identity.Build` reports.
fn record_builds(engine: &Engine, images: &[ctrs_image::Image], build_ref: &str) {
    if build_ref.is_empty() {
        return;
    }
    let created = super::time::rfc3339(std::time::SystemTime::now());
    for image in images {
        let Some(root) = image.root.as_deref().filter(|r| !r.is_empty()) else { continue };
        if let Err(e) = engine.store.add_build(root, build_ref, &created) {
            crate::diag::warn!("builder could not keep its image's build reference", error = e);
        }
    }
}

/// Tags what a successful rewritten solve pushed to the mirror and
/// returns its response, with the stored image named in it, as the
/// gRPC-framed bytes to relay. An image a tag held is forgotten, as
/// dockerd's BuildKit exporter forgets it. An error when the store has not
/// got what the solve built: buildx takes any response as success.
fn finish_loads(engine: &Engine, buf: Vec<u8>, loads: &[Load]) -> Result<Vec<u8>, String> {
    let mut config = None;
    for load in loads {
        match super::builder::retag_pushed_names(engine, &load.tags, &load.repo, ctrs_image::store::Previous::Forgotten) {
            Ok(images) => {
                config = config.or_else(|| images.first().map(|i| i.config_digest.clone()));
                annotate_exported(engine, &images);
                record_builds(engine, &images, &load.build_ref);
            }
            Err(err) => {
                crate::diag::warn!("builder retag failed", error = err.clone());
                return Err(format!("failed to store the built image: {err}"));
            }
        }
    }
    if buf.len() < 5 || buf[0] != 0 {
        crate::diag::warn!("solve response not rewritten", len = buf.len(), flag = buf.first().copied().unwrap_or(0));
        return Ok(buf);
    }
    let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
    let Some(msg) = buf.get(5..5 + len) else { return Ok(buf) };
    let Some(new) = rewrite_response(msg, loads, config.as_deref()) else {
        crate::diag::warn!("solve response not rewritten", len = len, config = format!("{config:?}"));
        return Ok(buf);
    };
    let mut out = grpc_frame(&new);
    out.extend_from_slice(&buf[5 + len..]);
    Ok(out)
}

/// Reads builder-conn frames, forwards stream data to the client.
fn relay_b2c<R: Read>(
    rd: FrameReader<R>,
    cli_ep: Arc<Endpoint>,
    be_ep: Arc<Endpoint>,
    cli_send: Arc<Win>,
    be_send: Arc<Win>,
    sids: Arc<Mutex<Sids>>,
    pending: Pending,
    engine: Arc<Engine>,
    _dead: Arc<AtomicBool>,
) -> io::Result<()> {
    relay_b2c_run(rd, cli_ep.clone(), be_ep, cli_send, be_send, sids, pending, engine, _dead)
}

fn relay_b2c_run<R: Read>(
    mut rd: FrameReader<R>,
    cli_ep: Arc<Endpoint>,
    be_ep: Arc<Endpoint>,
    cli_send: Arc<Win>,
    be_send: Arc<Win>,
    sids: Arc<Mutex<Sids>>,
    pending: Pending,
    engine: Arc<Engine>,
    _dead: Arc<AtomicBool>,
) -> io::Result<()> {
    let mut partial_responses: HashMap<u32, Vec<u8>> = HashMap::new();
    // Solves that ended without their image in the store, and why.
    let mut unstored: HashMap<u32, String> = HashMap::new();
    let mut arriving = None;
    let r = (|| -> io::Result<()> {
    loop {
        let Some(f) = rd.frame()? else { break Ok(()) };
        // A builder that has gone takes no window back; what it sent last
        // still goes to the client.
        let _ = credit(&be_ep, &f);
        match f.ftype {
            F_SETTINGS if f.flags & FL_ACK == 0 => {
                let mut i = 0;
                let mut initial = None;
                while i + 6 <= f.payload.len() {
                    let id = u16::from_be_bytes([f.payload[i], f.payload[i + 1]]);
                    let v = u32::from_be_bytes([f.payload[i + 2], f.payload[i + 3], f.payload[i + 4], f.payload[i + 5]]);
                    if id == S_INITIAL_WINDOW_SIZE {
                        initial = Some(v);
                    }
                    i += 6;
                }
                if let Some(v) = initial {
                    be_send.settings(v);
                }
                be_ep.raw(&ack_frame(F_SETTINGS))?;
            }
            F_WINDOW_UPDATE => {
                if f.payload.len() >= 4 {
                    let inc = u32::from_be_bytes([f.payload[0], f.payload[1], f.payload[2], f.payload[3]]) & 0x7fff_ffff;
                    be_send.update(f.sid, inc);
                }
            }
            F_PING if f.flags & FL_ACK == 0 => {
                let mut p = [0u8; 8];
                p.copy_from_slice(&f.payload[..f.payload.len().min(8)]);
                be_ep.frame(F_PING, FL_ACK, 0, &p)?;
            }
            F_GOAWAY => {
                crate::diag::warn!("client sent GOAWAY on grpc relay");
                break Ok(());
            }
            F_HEADERS | F_CONTINUATION if f.sid != 0 => {
                let Some(Head { mut block, end_stream, .. }) = head_frame(&mut arriving, &f) else { continue };
                // gRPC ends a failed unary call with trailers and no
                // response message: nothing that solve pushed is kept.
                if end_stream {
                    partial_responses.remove(&f.sid);
                    for load in pending.lock().unwrap_or_else(|x| x.into_inner()).remove(&f.sid).into_iter().flatten() {
                        super::builder::discard_pushed(&engine, &load.repo);
                    }
                }
                // One for a call the client gave up goes on too: its HPACK
                // decoder must see every block BuildKit encoded.
                let c = {
                    let s = sids.lock().unwrap_or_else(|e| e.into_inner());
                    match s.c_of(f.sid).or_else(|| s.cancelled.get(&f.sid).copied()) {
                        Some(c) => c,
                        None => continue,
                    }
                };
                // BuildKit's own trailers say that all went well. They are
                // relayed as they are, for the client's HPACK table, and
                // grpc-go takes the last status they name.
                if let Some(why) = unstored.remove(&f.sid) {
                    put_grpc_status(&mut block, GRPC_UNKNOWN, &why);
                }
                send_head(&cli_ep, c, &block, end_stream)?;
                if end_stream {
                    let mut s = sids.lock().unwrap_or_else(|e| e.into_inner());
                    s.close(c, f.sid);
                    cli_send.close(c);
                }
            }
            F_DATA if f.sid != 0 => {
                let c = {
                    let s = sids.lock().unwrap_or_else(|e| e.into_inner());
                    match s.c_of(f.sid) {
                        Some(c) => c,
                        None => continue,
                    }
                };
                let (data, _) = strip_flags(&f.payload, f.flags);
                let end = f.flags & FL_END_STREAM != 0;
                let data = if pending.lock().unwrap_or_else(|x| x.into_inner()).contains_key(&f.sid) {
                    // buildx takes the solve's response as the build's end,
                    // so the image must be tagged before it is relayed.
                    let buf = partial_responses.entry(f.sid).or_default();
                    buf.extend_from_slice(&data);
                    let whole = buf.len() >= 5 && buf.len() >= 5 + u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
                    if !whole && !end {
                        continue;
                    }
                    let buf = partial_responses.remove(&f.sid).unwrap_or_default();
                    let loads = pending.lock().unwrap_or_else(|x| x.into_inner()).remove(&f.sid).unwrap_or_default();
                    match finish_loads(&engine, buf, &loads) {
                        Ok(response) => response,
                        // No response, and the trailers give the reason.
                        Err(why) if !end => {
                            unstored.insert(f.sid, why);
                            continue;
                        }
                        // Nor any trailers to come: the client sees the
                        // stream end without a status, which is an error.
                        Err(_) => Vec::new(),
                    }
                } else {
                    data
                };
                send_data(&cli_ep, &cli_send, c, &data, end)?;
                if end {
                    let mut s = sids.lock().unwrap_or_else(|e| e.into_inner());
                    s.close(c, f.sid);
                    cli_send.close(c);
                }
            }
            F_RST if f.sid != 0 => {
                let b = f.sid;
                if f.payload.len() >= 4 {
                    let code = u32::from_be_bytes([f.payload[0], f.payload[1], f.payload[2], f.payload[3]]);
                    crate::diag::warn!("builder reset grpc stream (b2c)", sid = b, code = code);
                }
                let c = {
                    let s = sids.lock().unwrap_or_else(|e| e.into_inner());
                    s.c_of(b)
                };
                if let Some(c) = c {
                    for load in pending.lock().unwrap_or_else(|x| x.into_inner()).remove(&b).into_iter().flatten() {
                        super::builder::discard_pushed(&engine, &load.repo);
                    }
                    let mut s = sids.lock().unwrap_or_else(|e| e.into_inner());
                    s.close(c, b);
                    cli_send.close(c);
                    cli_ep.frame(F_RST, 0, c, &f.payload)?;
                }
                be_send.close(b);
            }
            _ => {}
        }
    }
    })();
    cli_ep.shutdown();
    be_send.end();
    r
}

// --- /session -----------------------------------------------------------------

/// HPACK "literal header field without indexing — new name".
fn hpack_lit(out: &mut Vec<u8>, name: &str, value: &str) {
    out.push(0x00);
    hpack_str(out, name);
    hpack_str(out, value);
}

/// A raw (not Huffman-coded) HPACK string: its length as a 7-bit-prefix
/// integer (RFC 7541 §5.1), then the bytes.
fn hpack_str(out: &mut Vec<u8>, s: &str) {
    let b = s.as_bytes();
    if b.len() < 127 {
        out.push(b.len() as u8);
    } else {
        out.push(127);
        let mut n = b.len() - 127;
        while n >= 128 {
            out.push((n & 0x7f) as u8 | 0x80);
            n >>= 7;
        }
        out.push(n as u8);
    }
    out.extend_from_slice(b);
}

/// The `Control.Session` request headers, HPACK-encoded. The session
/// id/shared-key/methods ride the client's `X-Docker-Expose-Session-*`
/// headers, forwarded as gRPC metadata (lowercase, as h2 requires).
fn session_headers(req: &http::Request) -> Vec<u8> {
    let mut h = Vec::new();
    h.push(0x83); // :method POST (static index 3)
    h.push(0x86); // :scheme http (static index 6)
    hpack_lit(&mut h, ":path", "/moby.buildkit.v1.Control/Session");
    hpack_lit(&mut h, ":authority", "buildkit");
    hpack_lit(&mut h, "content-type", "application/grpc");
    hpack_lit(&mut h, "te", "trailers");
    hpack_lit(&mut h, "user-agent", "ctrs");
    for (k, v) in req.headers() {
        if k.to_ascii_lowercase().starts_with("x-docker-expose-session-") {
            hpack_lit(&mut h, &k.to_ascii_lowercase(), v);
        }
    }
    h
}

/// varint-encodes a protobuf `BytesMessage{data}` field.
fn bytes_message(data: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(data.len() + 8);
    m.push(0x0a); // field 1, wire 2
    put_varint(&mut m, data.len() as u64);
    m.extend_from_slice(data);
    m
}

/// grpc frame: compression flag + big-endian length + message.
fn grpc_frame(msg: &[u8]) -> Vec<u8> {
    let mut g = Vec::with_capacity(msg.len() + 5);
    g.push(0);
    g.extend_from_slice(&(msg.len() as u32).to_be_bytes());
    g.extend_from_slice(msg);
    g
}

/// `/session`: splice the client's session bytes through a
/// `Control.Session` bidi stream on a fresh buildkitd connection.
fn session(req: &http::Request, early: Vec<u8>, sock: UnixStream, mut be: UnixStream) -> io::Result<()> {
    let cli_rd_sock = sock.try_clone()?;
    let mut cli_wr_sock = sock.try_clone()?;
    let be_ep = Arc::new(Endpoint::new(be.try_clone()?));
    let be_send = Arc::new(Win::new());
    let dead = Arc::new(AtomicBool::new(false));

    // h2 client handshake toward buildkitd.
    be.write_all(H2_PREFACE)?;
    be.write_all(&settings_frame(BIG_WINDOW))?;
    be.write_all(&window_update_frame(0, BIG_WINDOW))?;

    let mut be_rd = FrameReader::new(be.try_clone()?, Vec::new());
    // Read until the server's SETTINGS, ACKing and learning its
    // initial window; connection frames may interleave.
    loop {
        let Some(f) = be_rd.frame()? else { return Err(io_err("builder closed during handshake")) };
        match f.ftype {
            F_SETTINGS if f.flags & FL_ACK == 0 => {
                let mut i = 0;
                let mut initial = None;
                while i + 6 <= f.payload.len() {
                    let id = u16::from_be_bytes([f.payload[i], f.payload[i + 1]]);
                    let v = u32::from_be_bytes([f.payload[i + 2], f.payload[i + 3], f.payload[i + 4], f.payload[i + 5]]);
                    if id == S_INITIAL_WINDOW_SIZE {
                        initial = Some(v);
                    }
                    i += 6;
                }
                if let Some(v) = initial {
                    be_send.settings(v);
                }
                be_ep.raw(&ack_frame(F_SETTINGS))?;
                break;
            }
            F_SETTINGS => {}
            F_WINDOW_UPDATE if f.payload.len() >= 4 => {
                let inc = u32::from_be_bytes([f.payload[0], f.payload[1], f.payload[2], f.payload[3]]) & 0x7fff_ffff;
                be_send.update(f.sid, inc);
            }
            F_PING if f.flags & FL_ACK == 0 => {
                let mut p = [0u8; 8];
                p.copy_from_slice(&f.payload[..f.payload.len().min(8)]);
                be_ep.frame(F_PING, FL_ACK, 0, &p)?;
            }
            F_GOAWAY => return Err(io_err("builder sent GOAWAY")),
            _ => {}
        }
    }

    // Open the Control.Session stream (client-initiated stream 1).
    be_ep.frame(F_HEADERS, FL_END_HEADERS, 1, &session_headers(req))?;

    // Cumulative DATA payload bytes we put on stream 1, for flow-window
    // forensics when buildkitd resets the stream.
    let sent_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let send_bytes_ctr = sent_bytes.clone();
    // Set when the builder ends its side (trailers/END_STREAM): the
    // sender must stop — DATA after the peer's final frame is what
    // trips buildkitd's flow-control reset.
    let peer_done = Arc::new(AtomicBool::new(false));
    let sender_done = peer_done.clone();

    // Sender: client bytes → BytesMessage → grpc DATA on stream 1.
    let send_ep = be_ep.clone();
    let send_win = be_send.clone();
    let send_dead = dead.clone();
    let sender = std::thread::Builder::new()
        .name("ctrs-h2c-sess-tx".into())
        .spawn(move || -> io::Result<()> {
            let mut rd = FrameReader::new(cli_rd_sock, early);
            let mut buf = vec![0u8; 32 * 1024];
            loop {
                if send_dead.load(Ordering::Relaxed) || sender_done.load(Ordering::Relaxed) {
                    return Ok(());
                }
                // FrameReader's fill would parse h2; the session leg is
                // a raw byte stream — read the socket directly after
                // draining `early`.
                let n = {
                    // Drain early first.
                    if !rd.pending.is_empty() {
                        let n = rd.pending.len().min(buf.len());
                        buf[..n].copy_from_slice(&rd.pending[..n]);
                        rd.pending.drain(..n);
                        n
                    } else {
                        match rd.s.read(&mut buf) {
                            Ok(0) => 0,
                            Ok(n) => n,
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                            Err(e) => return Err(e),
                        }
                    }
                };
                if n == 0 {
                    // Client half-closed: end our side of the stream.
                    send_win.wait(1, 0)?;
                    send_ep.frame(F_DATA, FL_END_STREAM, 1, &[])?;
                    return Ok(());
                }
                let msg = grpc_frame(&bytes_message(&buf[..n]));
                let mut off = 0;
                while off < msg.len() {
                    if sender_done.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    let n2 = (msg.len() - off).min(OUT_FRAME);
                    if !send_win.wait_dead(1, n2, &sender_done) {
                        return Ok(());
                    }
                    if sender_done.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    send_ep.frame(F_DATA, 0, 1, &msg[off..off + n2])?;
                    send_win.take(1, n2);
                    send_bytes_ctr.fetch_add(n2 as u64, Ordering::Relaxed);
                    off += n2;
                }
            }
        })?;

    // Receiver (this thread): builder DATA → grpc messages → session
    // bytes to the client; conn frames handled inline.
    let mut gbuf: Vec<u8> = Vec::new();
    let result = loop {
        let f = match be_rd.frame() {
            Ok(Some(f)) => f,
            Ok(None) => break Err(io_err("builder closed the session")),
            Err(e) => break Err(e),
        };
        // A builder that has gone takes no window back; what it sent last
        // still goes to the client.
        let _ = credit(&be_ep, &f);
        match f.ftype {
            F_SETTINGS if f.flags & FL_ACK == 0 => {
                let mut i = 0;
                let mut initial = None;
                while i + 6 <= f.payload.len() {
                    let id = u16::from_be_bytes([f.payload[i], f.payload[i + 1]]);
                    let v = u32::from_be_bytes([f.payload[i + 2], f.payload[i + 3], f.payload[i + 4], f.payload[i + 5]]);
                    if id == S_INITIAL_WINDOW_SIZE {
                        initial = Some(v);
                    }
                    i += 6;
                }
                if let Some(v) = initial {
                    be_send.settings(v);
                }
                be_ep.raw(&ack_frame(F_SETTINGS))?;
            }
            F_WINDOW_UPDATE if f.payload.len() >= 4 => {
                let inc = u32::from_be_bytes([f.payload[0], f.payload[1], f.payload[2], f.payload[3]]) & 0x7fff_ffff;
                be_send.update(f.sid, inc);
            }
            F_PING if f.flags & FL_ACK == 0 => {
                let mut p = [0u8; 8];
                p.copy_from_slice(&f.payload[..f.payload.len().min(8)]);
                be_ep.frame(F_PING, FL_ACK, 0, &p)?;
            }
            F_DATA if f.sid == 1 => {
                // Reassemble grpc messages; extract BytesMessage.data.
                gbuf.extend_from_slice(&f.payload);
                while gbuf.len() >= 5 {
                    let mlen = u32::from_be_bytes([gbuf[1], gbuf[2], gbuf[3], gbuf[4]]) as usize;
                    if gbuf.len() < 5 + mlen {
                        break;
                    }
                    let msg = gbuf[5..5 + mlen].to_vec();
                    gbuf.drain(..5 + mlen);
                    // BytesMessage: field 1, wire 2.
                    if msg.len() >= 2 && msg[0] == 0x0a {
                        let mut j = 1;
                        if let Some(l) = (|| {
                            let mut v = 0u64;
                            let mut sh = 0u32;
                            loop {
                                let b = *msg.get(j)?;
                                j += 1;
                                v |= ((b & 0x7f) as u64) << sh;
                                if b & 0x80 == 0 {
                                    return Some(v as usize);
                                }
                                sh += 7;
                            }
                        })()
                            && j + l <= msg.len() {
                                let _ = cli_wr_sock.write_all(&msg[j..j + l]);
                                let _ = cli_wr_sock.flush();
                            }
                    }
                }
                if f.flags & FL_END_STREAM != 0 {
                    peer_done.store(true, Ordering::Relaxed);
                    break Ok(());
                }
            }
            F_HEADERS if f.sid == 1 && f.flags & FL_END_STREAM != 0 => {
                peer_done.store(true, Ordering::Relaxed);
                break Ok(());
            }
            F_RST if f.sid == 1 => {
                let code = if f.payload.len() >= 4 {
                    u32::from_be_bytes([f.payload[0], f.payload[1], f.payload[2], f.payload[3]])
                } else {
                    u32::MAX
                };
                let snap = be_send.snapshot(1);
                crate::diag::warn!(
                    "session stream reset",
                    code = code,
                    sent = sent_bytes.load(Ordering::Relaxed),
                    conn_win = snap.0,
                    stream_win = snap.1,
                    default_win = snap.2,
                    peer_done = peer_done.load(Ordering::Relaxed)
                );
                break Err(io_err(format!("builder reset the session (code {code})")));
            }
            F_GOAWAY => break Err(io_err("builder sent GOAWAY")),
            _ => {}
        }
    };
    // Every exit path stops the sender: peer_done releases a sender
    // parked in wait_dead, dead covers the rest, and one that reads from
    // the client sees its end, as the client does.
    peer_done.store(true, Ordering::Relaxed);
    dead.store(true, Ordering::Relaxed);
    be_ep.shutdown();
    let _ = sock.shutdown(Shutdown::Both);
    let _ = sender.join();
    let _ = be.shutdown(Shutdown::Both);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIRROR: &str = "198.19.248.254:47391/token/push/b0";

    fn entry(k: &str, v: &str) -> Vec<u8> {
        let mut e = Vec::new();
        put_bytes(&mut e, 1, k.as_bytes());
        put_bytes(&mut e, 2, v.as_bytes());
        e
    }

    fn exporter(kind: &str, attrs: &[(&str, &str)]) -> Vec<u8> {
        let mut em = Vec::new();
        put_bytes(&mut em, 1, kind.as_bytes());
        for (k, v) in attrs {
            put_bytes(&mut em, 2, &entry(k, v));
        }
        em
    }

    /// A SolveRequest as buildkit's client encodes it: Ref, the first
    /// exporter again in the deprecated fields, FrontendAttrs, Exporters.
    fn solve(exporters: &[(&str, &[(&str, &str)])], frontend: &[(&str, &str)]) -> Vec<u8> {
        let mut m = Vec::new();
        put_bytes(&mut m, 1, b"ref1");
        if let Some((kind, attrs)) = exporters.first() {
            put_bytes(&mut m, 3, kind.as_bytes());
            for (k, v) in attrs.iter() {
                put_bytes(&mut m, 4, &entry(k, v));
            }
        }
        put_bytes(&mut m, 5, b"session1");
        for (k, v) in frontend {
            put_bytes(&mut m, 7, &entry(k, v));
        }
        for (kind, attrs) in exporters {
            put_bytes(&mut m, 13, &exporter(kind, attrs));
        }
        m
    }

    fn plan(msg: &[u8]) -> SolvePlan {
        let mut n = 0;
        plan_solve(msg, &mut || {
            n += 1;
            Some(PushTarget { repo: format!("b{n}"), push_ref: format!("{MIRROR}{n}") })
        })
    }

    /// A message whose stream's `:path` could not be read: only a `moby`
    /// exporter identifies it as the docker driver's solve.
    fn unread(msg: &[u8]) -> SolvePlan {
        plan_exports(msg, &mut || None, false)
    }

    type Exporters = Vec<(String, Vec<(String, String)>)>;

    /// The rewritten request's exporters and the fields it kept.
    fn rewritten(p: SolvePlan) -> (Exporters, Vec<u32>, Vec<Load>) {
        let SolvePlan::Rewrite { msg, loads } = p else { panic!("not rewritten: {p:?}") };
        let fields = parse_fields(&msg).unwrap();
        let exporters = fields.iter().filter(|f| f.field == 13).map(|f| parse_exporter(&msg[f.content.0..f.content.1]).unwrap()).collect();
        (exporters, fields.iter().map(|f| f.field).collect(), loads)
    }

    fn attrs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn refusal(p: SolvePlan) -> String {
        match p {
            SolvePlan::Refuse(why) => why,
            other => panic!("not refused: {other:?}"),
        }
    }

    /// Header blocks Go's own HPACK encoder (golang.org/x/net/http2/hpack)
    /// made for two gRPC requests of one connection: every string is
    /// Huffman-coded, and the second block names its common headers through
    /// dynamic-table indexes.
    const SOLVE_BLOCK: &[u8] = &[
        0x45, 0x97, 0x62, 0x93, 0xc7, 0xe9, 0x78, 0xed, 0x35, 0x12, 0x75, 0x32,
        0x57, 0xee, 0x15, 0xef, 0x1e, 0xa4, 0xd8, 0x7a, 0x18, 0xdc, 0x7a, 0x3b,
        0x97, 0x83, 0x86, 0x41, 0x8a, 0x08, 0x9d, 0x5c, 0x0b, 0x81, 0x70, 0xdc,
        0x08, 0x99, 0x6b, 0x5f, 0x8b, 0x1d, 0x75, 0xd0, 0x62, 0x0d, 0x26, 0x3d,
        0x4c, 0x4d, 0x65, 0x64, 0x7a, 0x8a, 0x9a, 0xca, 0xc8, 0xb4, 0xc7, 0x60,
        0x2b, 0xb8, 0xf2, 0xe0, 0x40, 0x02, 0x74, 0x65, 0x86, 0x4d, 0x83, 0x35,
        0x05, 0xb1, 0x1f, 0x40, 0x8e, 0x9a, 0xca, 0xc8, 0xb0, 0xc8, 0x42, 0xd6,
        0x95, 0x8b, 0x51, 0x0f, 0x21, 0xaa, 0x9b, 0x83, 0x9b, 0xd9, 0xab,
    ];
    const STATUS_BLOCK: &[u8] = &[
        0x45, 0x98, 0x62, 0x93, 0xc7, 0xe9, 0x78, 0xed, 0x35, 0x12, 0x75, 0x32,
        0x57, 0xee, 0x15, 0xef, 0x1e, 0xa4, 0xd8, 0x7a, 0x18, 0xdc, 0x91, 0xa6,
        0xd4, 0x7f, 0x83, 0x86, 0xc3, 0xc2, 0xc1, 0xc0, 0xbf,
    ];
    /// One encoder's next blocks: a sensitive header (never indexed) and
    /// then, after its own dynamic table shrank, a block that begins with
    /// the size update.
    const SENSITIVE_BLOCK: &[u8] = &[
        0x83, 0x45, 0x9b, 0x62, 0x93, 0xc7, 0xe9, 0x78, 0xed, 0x35, 0x12, 0x75,
        0x32, 0x57, 0xee, 0x15, 0xef, 0x1e, 0xa4, 0xd8, 0x7a, 0x18, 0xce, 0x64,
        0x27, 0x91, 0xec, 0xea, 0x5b, 0x11, 0x1f, 0x08, 0x87, 0xba, 0x51, 0xd8,
        0x5b, 0x14, 0x1c, 0x64, 0x5f, 0x8b, 0x1d, 0x75, 0xd0, 0x62, 0x0d, 0x26,
        0x3d, 0x4c, 0x4d, 0x65, 0x64,
    ];
    const RESIZED_BLOCK: &[u8] = &[
        0x20, 0x83, 0x05, 0x96, 0x62, 0x93, 0xc7, 0xe9, 0x78, 0xed, 0x35, 0x12,
        0x75, 0x32, 0x57, 0xee, 0x15, 0xef, 0x1e, 0xa4, 0xd8, 0x7a, 0x18, 0xc9,
        0x54, 0xa7, 0x0f, 0x10, 0x8b, 0x1d, 0x75, 0xd0, 0x62, 0x0d, 0x26, 0x3d,
        0x4c, 0x4d, 0x65, 0x64,
    ];

    /// The relay tells a `Control/Solve` from every other RPC by decoding
    /// the request's `:path`, which needs the client's dynamic table and
    /// the Huffman code, not just its first message.
    #[test]
    fn the_requests_path_names_its_method() {
        let mut headers = Headers::new();
        assert_eq!(headers.path(SOLVE_BLOCK).as_deref(), Some(SOLVE_PATH));
        assert_eq!(headers.path(STATUS_BLOCK).as_deref(), Some("/moby.buildkit.v1.Control/Status"));
        let mut headers = Headers::new();
        assert_eq!(headers.path(SENSITIVE_BLOCK).as_deref(), Some("/moby.buildkit.v1.Control/ListWorkers"));
        assert_eq!(headers.path(RESIZED_BLOCK).as_deref(), Some("/moby.buildkit.v1.Control/Info"), "a size update empties the table");
    }

    fn h2_frame(ftype: u8, flags: u8, sid: u32, payload: &[u8]) -> Vec<u8> {
        let mut f = frame_header(payload.len(), ftype, flags, sid).to_vec();
        f.extend_from_slice(payload);
        f
    }

    /// The frames one hop received, as (type, flags, stream, payload).
    fn frames(mut bytes: &[u8]) -> Vec<(u8, u8, u32, Vec<u8>)> {
        let mut out = Vec::new();
        while bytes.len() >= 9 {
            let len = ((bytes[0] as usize) << 16) | ((bytes[1] as usize) << 8) | bytes[2] as usize;
            let sid = u32::from_be_bytes([bytes[5] & 0x7f, bytes[6], bytes[7], bytes[8]]);
            out.push((bytes[3], bytes[4], sid, bytes[9..9 + len].to_vec()));
            bytes = &bytes[9 + len..];
        }
        out
    }

    /// dockerd's exporter labels what a solve stored with the solve's
    /// `Ref` and the time it ran (daemon/internal/builder-next/exporter/
    /// wrapper.go), which image inspect's `Identity.Build` reports.
    #[test]
    fn a_solve_keeps_its_ref_with_the_image_it_stored() {
        let root_dir = std::env::temp_dir().join(format!("ctrs-build-ref-{}", super::super::engine::random_hex(8)));
        let engine: Arc<Engine> = Engine::boot(ctrs_image::Store::open(&root_dir).unwrap()).unwrap();
        let root = format!("sha256:{}", "8".repeat(64));
        let image = ctrs_image::Image {
            name: "app:latest".into(),
            digest: root.clone(),
            index_digest: None,
            config_digest: format!("sha256:{}", "9".repeat(64)),
            layers: Vec::new(),
            size: 0,
            platform: "linux/arm64".into(),
            created: String::new(),
            pulled_at: 0,
            config: Default::default(),
            root: Some(root.clone()),
        };
        record_builds(&engine, std::slice::from_ref(&image), "ref7");
        let builds = engine.store.builds(&root).unwrap();
        assert_eq!(builds.keys().collect::<Vec<_>>(), vec!["ref7"]);
        let created = &builds["ref7"];
        assert!(created.len() > 20 && created.ends_with('Z'), "an RFC 3339 stamp: {created}");
        // A solve that named no ref keeps none, and an image with no root has none to keep it on.
        record_builds(&engine, std::slice::from_ref(&image), "");
        assert_eq!(engine.store.builds(&root).unwrap().len(), 1);
        record_builds(&engine, &[ctrs_image::Image { root: None, ..image }], "ref8");
        std::fs::remove_dir_all(root_dir).unwrap();
    }

    /// The relay reads each request's `:path`, so a `Control/Solve` of any
    /// exporter is rewritten and every other RPC's message is relayed byte
    /// for byte.
    #[test]
    fn the_relay_rewrites_a_solve_and_forwards_another_rpc() {
        let root = std::env::temp_dir().join(format!("ctrs-buildgrpc-relay-{}", super::super::engine::random_hex(8)));
        let engine: Arc<Engine> = Engine::boot(ctrs_image::Store::open(&root).unwrap()).unwrap();
        let solve_message = solve(&[("docker", &[("name", "app")])], &[]);
        let other_message = response(&[("containerimage.digest", "sha256:00")]);
        let mut client = Vec::new();
        client.extend_from_slice(&h2_frame(F_HEADERS, FL_END_HEADERS, 1, SOLVE_BLOCK));
        client.extend_from_slice(&h2_frame(F_DATA, FL_END_STREAM, 1, &grpc_frame(&solve_message)));
        client.extend_from_slice(&h2_frame(F_HEADERS, FL_END_HEADERS, 3, STATUS_BLOCK));
        client.extend_from_slice(&h2_frame(F_DATA, FL_END_STREAM, 3, &grpc_frame(&other_message)));
        let (builder, mut relayed) = UnixStream::pair().unwrap();
        let (client_side, _client_read) = UnixStream::pair().unwrap();
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let relay = relay_c2b_run(
            FrameReader::new(std::io::Cursor::new(client), Vec::new()),
            Arc::new(Endpoint::new(builder)),
            Arc::new(Endpoint::new(client_side)),
            Arc::new(Win::new()),
            Arc::new(Win::new()),
            Arc::new(Mutex::new(Sids::new())),
            pending.clone(),
            engine,
            Arc::new(AtomicBool::new(false)),
        );
        relay.unwrap();
        let mut got = Vec::new();
        relayed.read_to_end(&mut got).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        let frames = frames(&got);
        assert_eq!(frames.iter().map(|f| (f.0, f.2)).collect::<Vec<_>>(), vec![(F_HEADERS, 1), (F_DATA, 1), (F_HEADERS, 3), (F_DATA, 3)], "each request's two frames");
        assert_eq!(frames[0].3, SOLVE_BLOCK, "header blocks are relayed verbatim");
        let rewritten = &frames[1].3;
        assert_eq!(u32::from_be_bytes([rewritten[1], rewritten[2], rewritten[3], rewritten[4]]) as usize, solve_message.len() + 3, "the compatibility version field is added");
        let fields = parse_fields(&rewritten[5..]).unwrap();
        let version = fields.iter().find(|f| f.field == 16).unwrap();
        let mut at = version.content.0;
        assert_eq!(varint(&rewritten[5..], &mut at), Some(DOCKERD_COMPATIBILITY_VERSION));
        assert!(fields.iter().any(|f| f.field == 13), "the docker export stays in place");
        assert!(pending.lock().unwrap().is_empty(), "nothing was stored, so no response is rewritten");
        assert_eq!(frames[3].3, grpc_frame(&other_message), "another RPC's message is relayed as it is");
    }

    /// The WINDOW_UPDATE increments in `bytes`, summed by stream.
    fn credited(bytes: &[u8]) -> HashMap<u32, u64> {
        let mut by_stream = HashMap::new();
        for (ftype, _, sid, payload) in frames(bytes) {
            if ftype == F_WINDOW_UPDATE {
                *by_stream.entry(sid).or_default() += u64::from(u32::from_be_bytes(payload[..4].try_into().unwrap()));
            }
        }
        by_stream
    }

    /// Every DATA frame the relay reads is given back on the hop it came
    /// from, in either direction, so neither buildx nor buildkitd runs out
    /// of the window it was granted once.
    #[test]
    fn the_relay_gives_back_the_window_of_every_frame_it_reads() {
        let root = std::env::temp_dir().join(format!("ctrs-buildgrpc-credit-{}", super::super::engine::random_hex(8)));
        let engine: Arc<Engine> = Engine::boot(ctrs_image::Store::open(&root).unwrap()).unwrap();
        let message = grpc_frame(&response(&[("k", "v")]));
        let mut client = Vec::new();
        client.extend_from_slice(&h2_frame(F_HEADERS, FL_END_HEADERS, 3, SENSITIVE_BLOCK));
        client.extend_from_slice(&h2_frame(F_DATA, 0, 3, &message[..4]));
        client.extend_from_slice(&h2_frame(F_DATA, 0, 3, &message[4..]));
        client.extend_from_slice(&h2_frame(F_DATA, FL_END_STREAM, 3, &[]));
        let (builder, mut relayed) = UnixStream::pair().unwrap();
        let (client_side, mut to_client) = UnixStream::pair().unwrap();
        let sids = Arc::new(Mutex::new(Sids::new()));
        relay_c2b_run(
            FrameReader::new(std::io::Cursor::new(client), Vec::new()),
            Arc::new(Endpoint::new(builder)),
            Arc::new(Endpoint::new(client_side)),
            Arc::new(Win::new()),
            Arc::new(Win::new()),
            sids.clone(),
            Arc::new(Mutex::new(HashMap::new())),
            engine.clone(),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        let (mut forwarded, mut back) = (Vec::new(), Vec::new());
        relayed.read_to_end(&mut forwarded).unwrap();
        to_client.read_to_end(&mut back).unwrap();
        assert_eq!(frames(&forwarded).iter().filter(|f| f.0 == F_DATA).map(|f| f.3.len()).sum::<usize>(), message.len());
        assert_eq!(credited(&back), HashMap::from([(0, message.len() as u64), (3, message.len() as u64)]), "the client's request bytes come back to it");

        let b = sids.lock().unwrap().open_b(5);
        let mut from_builder = Vec::new();
        from_builder.extend_from_slice(&h2_frame(F_DATA, 0, b, &message));
        from_builder.extend_from_slice(&h2_frame(F_DATA, FL_PADDED | FL_END_STREAM, b, &[3, 0xaa, 0, 0, 0]));
        let (builder, mut to_builder) = UnixStream::pair().unwrap();
        let (client_side, mut relayed) = UnixStream::pair().unwrap();
        relay_b2c_run(
            FrameReader::new(std::io::Cursor::new(from_builder), Vec::new()),
            Arc::new(Endpoint::new(client_side)),
            Arc::new(Endpoint::new(builder)),
            Arc::new(Win::new()),
            Arc::new(Win::new()),
            sids,
            Arc::new(Mutex::new(HashMap::new())),
            engine,
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        let (mut forwarded, mut back) = (Vec::new(), Vec::new());
        relayed.read_to_end(&mut forwarded).unwrap();
        to_builder.read_to_end(&mut back).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(frames(&forwarded).iter().filter(|f| f.0 == F_DATA).map(|f| (f.2, f.3.len())).collect::<Vec<_>>(), vec![(5, message.len()), (5, 1)]);
        assert_eq!(
            credited(&back),
            HashMap::from([(0, message.len() as u64 + 5), (b, message.len() as u64)]),
            "the connection gets padding back too; a stream that ended gets nothing"
        );
    }

    /// `docker build -t app` said that it had named the image when the store
    /// had none: the failure was only in the engine's log.
    #[test]
    fn a_solve_whose_image_could_not_be_stored_fails() {
        let root = std::env::temp_dir().join(format!("ctrs-buildgrpc-unstored-{}", super::super::engine::random_hex(8)));
        let engine: Arc<Engine> = Engine::boot(ctrs_image::Store::open(&root).unwrap()).unwrap();
        let mut sids = Sids::new();
        let b = sids.open_b(7);
        let load = Load { repo: "bnothing".into(), tags: vec!["app:latest".into()], names: vec!["docker.io/library/app:latest".into()], build_ref: String::new() };
        let mut trailers = Vec::new();
        hpack_lit(&mut trailers, "grpc-status", "0");
        let mut from_builder = h2_frame(F_HEADERS, FL_END_HEADERS, b, &[0x88]);
        from_builder.extend_from_slice(&h2_frame(F_DATA, 0, b, &grpc_frame(&response(&[("image.name", "app")]))));
        from_builder.extend_from_slice(&h2_frame(F_HEADERS, FL_END_HEADERS | FL_END_STREAM, b, &trailers));
        let (builder, _to_builder) = UnixStream::pair().unwrap();
        let (client_side, mut relayed) = UnixStream::pair().unwrap();
        relay_b2c_run(
            FrameReader::new(std::io::Cursor::new(from_builder), Vec::new()),
            Arc::new(Endpoint::new(client_side)),
            Arc::new(Endpoint::new(builder)),
            Arc::new(Win::new()),
            Arc::new(Win::new()),
            Arc::new(Mutex::new(sids)),
            Arc::new(Mutex::new(HashMap::from([(b, vec![load])]))),
            engine,
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        let mut got = Vec::new();
        relayed.read_to_end(&mut got).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        let got: Vec<_> = frames(&got).into_iter().filter(|f| f.2 == 7).collect();
        assert_eq!(got.iter().map(|f| f.0).collect::<Vec<_>>(), [F_HEADERS, F_HEADERS], "no response, which would be the build's success");
        assert_eq!(got[1].1 & FL_END_STREAM, FL_END_STREAM);
        let fields = Headers::new().block(&got[1].3).unwrap();
        let last = |name: &str| fields.iter().rev().find(|(n, _)| n == name.as_bytes()).map(|(_, v)| String::from_utf8_lossy(v).into_owned());
        assert_eq!(last("grpc-status").as_deref(), Some("2"));
        assert_eq!(last("grpc-message").as_deref(), Some("failed to store the built image: BuildKit pushed no image"));
    }

    /// buildkitd sends an export to the client on the session's stream 1,
    /// only as far as the windows this end granted allow: unless every
    /// byte delivered comes back as window, buildkitd stops once 1 GiB has
    /// crossed and its session health check cancels the export.
    #[test]
    fn the_session_gives_back_every_byte_it_delivers() {
        let (head_in, head_out) = UnixStream::pair().unwrap();
        (&head_in).write_all(b"POST /session HTTP/1.1\r\nHost: x\r\nUpgrade: h2c\r\nConnection: Upgrade\r\nX-Docker-Expose-Session-Uuid: s1\r\n\r\n").unwrap();
        let req = http::read_request(&mut BufReader::new(head_out.try_clone().unwrap()), &mut head_out.try_clone().unwrap(), |_, _| false).unwrap().unwrap();
        let (builder, be) = UnixStream::pair().unwrap();
        let (client, sock) = UnixStream::pair().unwrap();
        builder.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        std::thread::scope(move |scope| {
            let bridge = scope.spawn(move || session(&req, Vec::new(), sock, be));

            let mut from_bridge = FrameReader::new(builder.try_clone().unwrap(), Vec::new());
            from_bridge.preface().unwrap();
            (&builder).write_all(&settings_frame(65_535)).unwrap();
            while from_bridge.frame().unwrap().is_some_and(|f| f.ftype != F_HEADERS) {}

            let chunks: Vec<Vec<u8>> = (0..24u8).map(|i| vec![i; 16_000]).collect();
            let sent: u64 = chunks.iter().map(|c| grpc_frame(&bytes_message(c)).len() as u64).sum();
            let expected = chunks.concat();
            let reader = scope.spawn(move || {
                let mut got = vec![0u8; expected.len()];
                (&client).read_exact(&mut got).unwrap();
                assert!(got == expected, "the client gets the export's bytes in order");
                client
            });
            let builder_tx = builder.try_clone().unwrap();
            let writer = scope.spawn(move || {
                for c in &chunks {
                    (&builder_tx).write_all(&h2_frame(F_DATA, 0, 1, &grpc_frame(&bytes_message(c)))).unwrap();
                }
            });
            let mut given: HashMap<u32, u64> = HashMap::new();
            while given.get(&0).copied().unwrap_or(0) < sent || given.get(&1).copied().unwrap_or(0) < sent {
                let f = match from_bridge.frame() {
                    Ok(Some(f)) => f,
                    other => panic!("the bridge gave back {given:?} of {sent} delivered bytes, then {:?}", other.map(|f| f.map(|f| f.ftype))),
                };
                if f.ftype == F_WINDOW_UPDATE {
                    *given.entry(f.sid).or_default() += u64::from(u32::from_be_bytes(f.payload[..4].try_into().unwrap()));
                }
            }
            assert_eq!(given, HashMap::from([(0, sent), (1, sent)]));
            writer.join().unwrap();
            let client = reader.join().unwrap();
            (&builder).write_all(&h2_frame(F_HEADERS, FL_END_HEADERS | FL_END_STREAM, 1, &[])).unwrap();
            drop(client);
            bridge.join().unwrap().unwrap();
        });
    }

    /// What the client gets of `from_builder`, whose streams are `sids`'.
    fn to_client(from_builder: Vec<u8>, sids: Sids) -> Vec<(u8, u8, u32, Vec<u8>)> {
        let root = std::env::temp_dir().join(format!("ctrs-buildgrpc-answer-{}", super::super::engine::random_hex(8)));
        let engine: Arc<Engine> = Engine::boot(ctrs_image::Store::open(&root).unwrap()).unwrap();
        let (builder, _to_builder) = UnixStream::pair().unwrap();
        let (client_side, mut relayed) = UnixStream::pair().unwrap();
        let (done, relay) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let r = relay_b2c_run(
                FrameReader::new(std::io::Cursor::new(from_builder), Vec::new()),
                Arc::new(Endpoint::new(client_side)),
                Arc::new(Endpoint::new(builder)),
                Arc::new(Win::new()),
                Arc::new(Win::new()),
                Arc::new(Mutex::new(sids)),
                Arc::new(Mutex::new(HashMap::new())),
                engine,
                Arc::new(AtomicBool::new(false)),
            );
            let _ = done.send(r);
        });
        let reader = std::thread::spawn(move || {
            let mut got = Vec::new();
            relayed.read_to_end(&mut got).unwrap();
            got
        });
        relay.recv_timeout(Duration::from_secs(10)).expect("the relay waits for a window that headers don't use").unwrap();
        std::fs::remove_dir_all(root).unwrap();
        frames(&reader.join().unwrap())
    }

    /// BuildKit answers a failed build with the Dockerfile and the step in
    /// its trailers, which take several frames once the Dockerfile is a few
    /// KB: the client got the first alone, and waited for the rest for good.
    #[test]
    fn a_failed_builds_trailers_arrive_whole_however_long() {
        let mut trailers = Vec::new();
        hpack_lit(&mut trailers, "grpc-status", "2");
        hpack_lit(&mut trailers, "grpc-status-details-bin", &"x".repeat(100_000));
        let mut sids = Sids::new();
        sids.open_b(3);
        let b = sids.open_b(5);
        let mut from_builder = Vec::new();
        for (i, part) in trailers.chunks(OUT_FRAME).enumerate() {
            let last = if (i + 1) * OUT_FRAME >= trailers.len() { FL_END_HEADERS } else { 0 };
            from_builder.extend_from_slice(&if i == 0 { h2_frame(F_HEADERS, last | FL_END_STREAM, b, part) } else { h2_frame(F_CONTINUATION, last, b, part) });
        }
        let got = to_client(from_builder, sids);
        let ends = got.iter().map(|f| (f.0, f.1, f.2)).collect::<Vec<_>>();
        assert_eq!((ends[0], *ends.last().unwrap()), ((F_HEADERS, FL_END_STREAM, 5), (F_CONTINUATION, FL_END_HEADERS, 5)));
        assert!(got.iter().flat_map(|f| f.3.clone()).eq(trailers), "every byte of them");
    }

    /// The same bytes of headers on many short calls.
    #[test]
    fn headers_use_no_window() {
        let mut sids = Sids::new();
        let mut from_builder = Vec::new();
        for i in 0..1000 {
            let b = sids.open_b(2 * i + 1);
            from_builder.extend_from_slice(&h2_frame(F_HEADERS, FL_END_HEADERS | FL_END_STREAM, b, &[0x88; 100]));
        }
        assert_eq!(to_client(from_builder, sids).len(), 1000);
    }

    /// Header blocks change the table that both ends decode the next ones
    /// with, so one for a stream that the client has cancelled goes on too.
    #[test]
    fn an_answer_to_a_cancelled_call_still_reaches_the_clients_header_table() {
        let mut sids = Sids::new();
        sids.open_b(3);
        let b = sids.open_b(7);
        sids.cancel(7, b);
        let mut from_builder = h2_frame(F_HEADERS, FL_END_HEADERS, b, &[0x88]);
        from_builder.extend_from_slice(&h2_frame(F_DATA, 0, b, b"late"));
        from_builder.extend_from_slice(&h2_frame(F_HEADERS, FL_END_HEADERS | FL_END_STREAM, b, &[0x89]));
        let got = to_client(from_builder, sids);
        assert_eq!(got.iter().map(|f| (f.0, f.2, f.3[0])).collect::<Vec<_>>(), [(F_HEADERS, 7, 0x88), (F_HEADERS, 7, 0x89)]);
    }

    /// As little room to write ahead as macOS gives a Unix socket.
    fn small_buffer(s: &UnixStream) {
        let size: libc::c_int = 4096;
        // SAFETY: setsockopt with an int of the stated size on a socket we own.
        let r = unsafe { libc::setsockopt(std::os::fd::AsRawFd::as_raw_fd(s), libc::SOL_SOCKET, libc::SO_SNDBUF, (&raw const size).cast(), size_of::<libc::c_int>() as libc::socklen_t) };
        assert_eq!(r, 0);
    }

    /// A client that is killed while it is behind with a build's output
    /// leaves no window to send in, ever.
    #[test]
    fn the_relay_ends_with_a_client_that_was_behind() {
        let root = std::env::temp_dir().join(format!("ctrs-buildgrpc-gone-{}", super::super::engine::random_hex(8)));
        let engine: Arc<Engine> = Engine::boot(ctrs_image::Store::open(&root).unwrap()).unwrap();
        let (mut client, sock) = UnixStream::pair().unwrap();
        let (mut builder, backend) = UnixStream::pair().unwrap();
        for end in [&client, &sock, &builder, &backend] {
            small_buffer(end);
        }
        let (done, relay) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(grpc(&engine, Vec::new(), sock, backend));
        });
        client.write_all(H2_PREFACE).unwrap();
        client.write_all(&h2_frame(F_HEADERS, FL_END_HEADERS, 1, STATUS_BLOCK)).unwrap();
        let mut seen = FrameReader::new(builder.try_clone().unwrap(), Vec::new());
        seen.preface().unwrap();
        while seen.frame().unwrap().is_some_and(|f| f.ftype != F_HEADERS) {}
        builder.write_all(&h2_frame(F_HEADERS, FL_END_HEADERS, 1, &[0x88])).unwrap();
        // Beside what the client reads, as BuildKit does: it can't write it
        // all until the client has read some. The last of it goes nowhere.
        std::thread::spawn(move || (0..5).try_for_each(|_| builder.write_all(&h2_frame(F_DATA, 0, 1, &[0; OUT_FRAME]))));
        let mut seen = FrameReader::new(client.try_clone().unwrap(), Vec::new());
        let mut got = 0;
        while got < 3 * OUT_FRAME {
            got += seen.frame().unwrap().filter(|f| f.ftype == F_DATA).map_or(0, |f| f.payload.len());
        }
        drop((client, seen));
        let _ = relay.recv_timeout(Duration::from_secs(10)).expect("the relay goes on without its client");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A builder that stops ends the session, though the client has not
    /// hung up: it learns of the end only from here.
    #[test]
    fn the_session_ends_with_its_builder() {
        let (head_in, head_out) = UnixStream::pair().unwrap();
        (&head_in).write_all(b"POST /session HTTP/1.1\r\nHost: x\r\nUpgrade: h2c\r\nConnection: Upgrade\r\n\r\n").unwrap();
        let req = http::read_request(&mut BufReader::new(head_out.try_clone().unwrap()), &mut head_out.try_clone().unwrap(), |_, _| false).unwrap().unwrap();
        let (mut builder, be) = UnixStream::pair().unwrap();
        let (mut client, sock) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        std::thread::spawn(move || session(&req, Vec::new(), sock, be));
        let mut from_bridge = FrameReader::new(builder.try_clone().unwrap(), Vec::new());
        from_bridge.preface().unwrap();
        builder.write_all(&settings_frame(65_535)).unwrap();
        while from_bridge.frame().unwrap().is_some_and(|f| f.ftype != F_HEADERS) {}
        client.write_all(b"hello").unwrap();
        while from_bridge.frame().unwrap().is_some_and(|f| f.ftype != F_DATA) {}
        builder.write_all(&h2_frame(F_DATA, 0, 1, &grpc_frame(&bytes_message(b"last")))).unwrap();
        builder.shutdown(Shutdown::Both).unwrap();
        let mut got = Vec::new();
        client.read_to_end(&mut got).expect("the client's connection ends");
        assert_eq!(got, b"last");
    }

    #[test]
    fn a_header_blocks_priority_is_left_out_whole() {
        assert_eq!(strip_flags(&[0, 0, 0, 1, 16, 0x88], FL_PRIORITY | FL_END_HEADERS), (vec![0x88], FL_END_HEADERS));
        assert_eq!(strip_flags(&[2, 0, 0, 0, 1, 16, 0x88, 0, 0], FL_PADDED | FL_PRIORITY), (vec![0x88], 0));
    }

    #[test]
    fn an_unreadable_block_is_not_trusted_afterwards() {
        let mut headers = Headers::new();
        assert_eq!(headers.path(&[0xff, 0x00]), None, "an index past the table");
        assert!(headers.broken);
        assert_eq!(headers.path(SOLVE_BLOCK), None, "later blocks may index a table this decoder no longer has");
    }

    /// dockerd's BuildKit (v0.30) builds every solve at compatibility
    /// version 0.15 unless the client names one; the managed BuildKit
    /// (v0.35) defaults to 0.31, which stores OCI media types and
    /// attestation artifacts where Docker stores Docker's.
    #[test]
    fn every_exporter_builds_at_dockerds_compatibility_version() {
        let compatibility = |p: SolvePlan| match p {
            SolvePlan::Rewrite { msg, .. } => parse_fields(&msg)
                .unwrap()
                .iter()
                .filter(|f| f.field == 16)
                .map(|f| {
                    let mut at = f.content.0;
                    varint(&msg, &mut at).unwrap()
                })
                .collect::<Vec<u64>>(),
            other => panic!("not rewritten: {other:?}"),
        };
        for (kind, attrs) in [
            ("docker", vec![("name", "app")]),
            ("oci", vec![]),
            ("tar", vec![]),
            ("local", vec![("dest", "/out")]),
            ("image", vec![("name", "app"), ("push", "true")]),
        ] {
            let msg = solve(&[(kind, &attrs)], &[]);
            assert_eq!(compatibility(plan(&msg)), [20], "{kind}");
            let (exporters, _, loads) = rewritten(plan(&msg));
            assert_eq!((exporters[0].0.as_str(), exporters[0].1.clone(), loads.len()), (kind, attrs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), 0), "{kind} keeps its exporter and stores nothing");
            assert_eq!(unread(&msg), SolvePlan::Forward, "only a read `:path` makes a message a solve's");
            let mut named = msg.clone();
            put_key(&mut named, 16, 0);
            put_varint(&mut named, 30);
            assert_eq!(plan(&named), SolvePlan::Forward, "a version the client names is the client's");
        }
        // A `moby` export still becomes an image export into the store.
        let (exporters, _, loads) = rewritten(plan(&solve(&[("moby", &[("name", "app")])], &[])));
        assert_eq!(exporters[0].0, "image");
        assert_eq!(loads.len(), 1);
    }

    #[test]
    fn a_tagged_load_goes_to_the_mirror_and_keeps_the_latest_tag() {
        let (exporters, fields, loads) = rewritten(plan(&solve(&[("moby", &[("name", "docker.io/library/app"), ("prefer-image-digest", "true")])], &[])));
        assert_eq!(exporters, vec![("image".into(), attrs(&[("name", &format!("{MIRROR}1")), ("push", "true")]))]);
        assert_eq!(loads, vec![Load { repo: "b1".into(), tags: vec!["app:latest".into()], names: vec!["docker.io/library/app".into()], build_ref: "ref1".into() }]);
        assert_eq!(fields, vec![1, 5, 13, 16], "the deprecated exporter fields go; the rest stay");
    }

    /// A store export builds at dockerd's BuildKit's compatibility version
    /// unless the client named one: Docker media types without
    /// attestations, and attestation manifests that are not artifacts.
    #[test]
    fn a_moby_export_builds_at_dockerds_compatibility_version() {
        let compatibility = |msg: &[u8]| {
            let SolvePlan::Rewrite { msg, .. } = plan(msg) else { panic!("not rewritten") };
            let fields = parse_fields(&msg).unwrap();
            fields
                .iter()
                .filter(|f| f.field == 16)
                .map(|f| {
                    let mut at = f.content.0;
                    varint(&msg, &mut at).unwrap()
                })
                .collect::<Vec<u64>>()
        };
        assert_eq!(compatibility(&solve(&[("moby", &[])], &[])), [20]);
        let mut named = solve(&[("moby", &[])], &[]);
        put_key(&mut named, 16, 0);
        put_varint(&mut named, 30);
        assert_eq!(compatibility(&named), [30]);
    }

    #[test]
    fn an_untagged_build_loads_without_tags() {
        let (exporters, _, loads) = rewritten(plan(&solve(&[("moby", &[])], &[])));
        assert_eq!(exporters, vec![("image".into(), attrs(&[("name", &format!("{MIRROR}1")), ("push", "true")]))]);
        assert_eq!(loads, vec![Load { repo: "b1".into(), tags: vec![], names: vec![], build_ref: "ref1".into() }]);
    }

    #[test]
    fn a_push_also_stores_unless_store_is_false() {
        let (exporters, _, loads) = rewritten(plan(&solve(&[("moby", &[("name", "localhost:5000/app:v1,ghcr.io/o/app"), ("push", "true")])], &[])));
        assert_eq!(exporters[0].1, attrs(&[("name", &format!("{MIRROR}1,localhost:5000/app:v1,ghcr.io/o/app")), ("push", "true")]));
        assert_eq!(loads[0].tags, vec!["localhost:5000/app:v1".to_owned(), "ghcr.io/o/app:latest".to_owned()]);

        let (exporters, _, loads) = rewritten(plan(&solve(&[("moby", &[("name", "localhost:5000/app:v1"), ("push", "true"), ("store", "false"), ("unpack", "false")])], &[])));
        assert_eq!(exporters[0].1, attrs(&[("name", "localhost:5000/app:v1"), ("push", "true")]));
        assert!(loads.is_empty());
        assert!(refusal(plan(&solve(&[("moby", &[("push", "true")])], &[]))).contains("tag is needed"));
    }

    #[test]
    fn other_exporters_keep_their_index_and_bytes() {
        let local: &[(&str, &str)] = &[];
        let (exporters, _, loads) = rewritten(plan(&solve(&[("moby", &[("name", "app")]), ("local", local), ("moby", &[("name", "app2")])], &[])));
        assert_eq!(exporters.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), vec!["image", "local", "image"]);
        assert_eq!(exporters[2].1[0], ("name".into(), format!("{MIRROR}2")));
        assert_eq!(loads.iter().map(|l| l.tags.clone()).collect::<Vec<_>>(), vec![vec!["app:latest".to_owned()], vec!["app2:latest".to_owned()]]);
        for forwarded in [
            solve(&[("docker", &[("name", "app")])], &[]),
            solve(&[("oci", &[]), ("local", local)], &[("platform", "linux/amd64,linux/arm64")]),
            solve(&[("image", &[("name", "app"), ("push", "true")])], &[]),
        ] {
            assert_eq!(unread(&forwarded), SolvePlan::Forward);
        }
    }

    #[test]
    fn a_deprecated_only_moby_exporter_is_translated() {
        let mut m = Vec::new();
        put_bytes(&mut m, 3, b"moby");
        put_bytes(&mut m, 4, &entry("name", "app"));
        let (exporters, fields, loads) = rewritten(plan(&m));
        assert_eq!(fields, vec![13, 16]);
        assert_eq!(exporters[0].0, "image");
        assert_eq!(loads[0].tags, vec!["app:latest".to_owned()]);
    }

    #[test]
    fn every_platform_attestation_and_annotation_loads_into_the_store() {
        let title = ("annotation.org.opencontainers.image.title", "t");
        for frontend in [
            vec![("platform", "linux/amd64,linux/arm64")],
            vec![("attest:sbom", ""), ("attest:provenance", "mode=max")],
            vec![("attest:provenance", "mode=min,inline-only=true"), ("platform", "linux/arm64")],
        ] {
            let (exporters, _, loads) = rewritten(plan(&solve(&[("moby", &[("name", "app"), title])], &frontend)));
            assert_eq!(exporters, vec![("image".into(), attrs(&[("name", &format!("{MIRROR}1")), ("push", "true"), title]))]);
            assert_eq!(loads[0].tags, vec!["app:latest".to_owned()]);
        }
        assert!(refusal(plan(&solve(&[("moby", &[("name", "app"), ("name-canonical", "true")])], &[]))).contains("name-canonical"));
        assert!(refusal(plan(&solve(&[("moby", &[("name", "app"), ("store", "maybe")])], &[]))).contains("non-bool"));
    }

    #[test]
    fn a_push_without_a_local_copy_keeps_every_platform_and_annotation() {
        let (exporters, _, loads) = rewritten(plan(&solve(
            &[("moby", &[("name", "localhost:5000/app:v1"), ("push", "true"), ("store", "false"), ("annotation.k", "v")])],
            &[("platform", "linux/amd64,linux/arm64"), ("attest:sbom", "")],
        )));
        assert_eq!(exporters[0].1, attrs(&[("name", "localhost:5000/app:v1"), ("push", "true"), ("annotation.k", "v")]));
        assert!(loads.is_empty());
    }

    #[test]
    fn explicit_export_controls_reach_buildkit() {
        for controls in [
            vec![("compression", "gzip"), ("compression-level", "4")],
            vec![("compression", "zstd"), ("force-compression", "true")],
            vec![("oci-mediatypes", "false")],
            vec![("rewrite-timestamp", "true")],
            vec![("registry.insecure", "true")],
        ] {
            let mut given = vec![("name", "app")];
            given.extend(controls.iter().copied());
            let (exporters, _, _) = rewritten(plan(&solve(&[("moby", &given)], &[])));
            let mut want = attrs(&[("name", &format!("{MIRROR}1")), ("push", "true")]);
            want.extend(attrs(&controls));
            assert_eq!(exporters[0].1, want);
        }
    }

    fn response(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut m = Vec::new();
        for (k, v) in entries {
            put_bytes(&mut m, 1, &entry(k, v));
        }
        m
    }

    fn response_map(msg: &[u8]) -> Vec<(String, String)> {
        let mut out: Vec<_> = parse_fields(msg).unwrap().iter().map(|f| parse_map_entry(&msg[f.content.0..f.content.1]).unwrap()).collect();
        out.sort();
        out
    }

    #[test]
    fn the_response_names_the_stored_image_not_the_mirror() {
        let index = format!("sha256:{}", "1".repeat(64));
        let config = format!("sha256:{}", "2".repeat(64));
        let given = response(&[("containerimage.digest", &index), ("image.name", &format!("{MIRROR}1,localhost:5000/app:v1"))]);
        let load = |names: &[&str]| Load { repo: "b1".into(), tags: Vec::new(), names: names.iter().map(|n| n.to_string()).collect(), build_ref: String::new() };
        let got = rewrite_response(&given, &[load(&["localhost:5000/app:v1"])], Some(&config)).unwrap();
        assert_eq!(response_map(&got), attrs(&[("containerimage.config.digest", &config), ("containerimage.digest", &index), ("image.name", "localhost:5000/app:v1")]));
        // Untagged: moby reports no name; a config digest BuildKit gave stays.
        let given = response(&[("containerimage.config.digest", &config), ("image.name", &format!("{MIRROR}1"))]);
        let got = rewrite_response(&given, &[load(&[])], Some(&index)).unwrap();
        assert_eq!(response_map(&got), attrs(&[("containerimage.config.digest", &config)]));
    }

    #[test]
    fn a_refusal_is_a_grpc_status_buildx_can_read() {
        let why = "100% \"no\"\n".repeat(20);
        let block = grpc_error_block(&why);
        assert_eq!(block[0], 0x88);
        let encoded = grpc_message(&why);
        assert!(encoded.starts_with("100%25 \"no\"%0A100%25"));
        let mut want = vec![0x00, 12];
        want.extend_from_slice(b"grpc-message");
        want.push(127);
        want.extend_from_slice(&[((encoded.len() - 127) & 0x7f) as u8 | 0x80, ((encoded.len() - 127) >> 7) as u8]);
        want.extend_from_slice(encoded.as_bytes());
        assert!(block.ends_with(&want), "RFC 7541 §5.1 length prefix for a {}-byte value", encoded.len());
    }
}
