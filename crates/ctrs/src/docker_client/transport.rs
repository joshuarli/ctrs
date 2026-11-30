//! HTTP/1.1 to an engine, one connection per request, over a Unix socket,
//! TCP (TLS when the endpoint asks for it) or a connection helper's
//! command. Bodies stream through [`ResponseBody`] as they arrive; there is
//! no idle deadline unless the caller asks for one, so a quiet log or event
//! stream is never cut off.

use std::io;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::net::Shutdown;
use std::net::TcpStream;
use std::net::ToSocketAddrs;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ctrs_image::http_client::SendError;
use ctrs_image::http_client::TlsConnector;
use ctrs_image::http_client::TlsStream;

use super::ssh;
use super::Environment;

/// The `Host` header Docker's client sends over a local socket.
pub const DUMMY_HOST: &str = "api.moby.localhost";

/// The bytes of a Unix socket path the platform's `sockaddr_un` holds: 104
/// on macOS, 108 on Linux.
pub const SUN_PATH_LEN: usize = std::mem::size_of::<libc::sockaddr_un>() - std::mem::offset_of!(libc::sockaddr_un, sun_path);

/// go-connections' dial timeout for a plain TCP engine (`defaultTimeout`).
const TCP_DIAL_TIMEOUT: Duration = Duration::from_secs(10);

/// The Docker CLI's dial timeout for a TLS engine (`ClientOpts`).
const TLS_DIAL_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a body whose write failed waits for the answer the engine may
/// already have sent: it is in the socket already, so this only bounds a
/// connection that broke in some other way.
const REFUSED_BODY_ANSWER: Duration = Duration::from_secs(2);

/// The keep-alive period moby sets on TCP engine connections.
const KEEPALIVE: libc::c_int = 30;

/// The check go-connections' `ConfigureTransport` makes when the moby
/// client is created, before anything is dialled: a path longer than
/// `sun_path` cannot be used.
pub fn check_socket_path(socket: &Path) -> Result<(), String> {
    if socket.as_os_str().len() > SUN_PATH_LEN {
        return Err(format!("unix socket path {} is too long", super::template::go_quote(&socket.to_string_lossy())));
    }
    Ok(())
}

/// Connects as Go's `net.Dial("unix", …)` does: a path that fills
/// `sun_path` fails with `EINVAL`, as Go's `sockaddr` refuses it.
pub fn connect(socket: &Path) -> io::Result<UnixStream> {
    if socket.as_os_str().len() >= SUN_PATH_LEN {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    UnixStream::connect(socket)
}

/// How a connection to the engine is made.
#[derive(Clone, Debug)]
pub enum Dialer {
    Unix(PathBuf),
    /// `address` is `host:port` as the endpoint names it, an IPv6 host in
    /// brackets; `tls` makes each connection a TLS session with the host.
    Tcp { address: String, tls: Option<TlsConnector> },
    /// A connection helper's command, started for each connection with the
    /// client's environment.
    Command { command: ssh::Command, env: Environment },
}

impl Dialer {
    /// The `Host` header moby's client sends: the dummy name over a socket,
    /// the address over TCP, the helper's dummy host over a command.
    pub fn host_header(&self) -> &str {
        match self {
            Dialer::Unix(_) => DUMMY_HOST,
            Dialer::Tcp { address, .. } => address,
            Dialer::Command { .. } => ssh::HELPER_HOST,
        }
    }

    /// `http` or `https`, as moby's client picks the scheme.
    pub fn scheme(&self) -> &'static str {
        match self {
            Dialer::Tcp { tls: Some(_), .. } => "https",
            _ => "http",
        }
    }

    /// A new connection; `timeout` bounds the dial and a TLS handshake.
    ///
    /// # Errors
    ///
    /// [`ConnectError`] says why no connection was made.
    pub fn connect(&self, timeout: Option<Duration>) -> Result<Conn, ConnectError> {
        match self {
            Dialer::Unix(path) => connect(path).map(|s| Conn(Stream::Unix(s))).map_err(|error| ConnectError::Dial { network: "unix", address: path.display().to_string(), error }),
            Dialer::Tcp { address, tls } => {
                let (host, port) = super::gourl::net_split_host_port(address).ok_or_else(|| ConnectError::Address(format!("address {address}: missing port in address")))?;
                let port: u16 = port.parse().map_err(|_| ConnectError::Address(format!("address {port}: invalid port")))?;
                let limit = timeout.unwrap_or(if tls.is_some() { TLS_DIAL_TIMEOUT } else { TCP_DIAL_TIMEOUT });
                let tcp = dial_tcp(host, port, limit)?;
                match tls {
                    None => Ok(Conn(Stream::Tcp(tcp))),
                    Some(connector) => connector.connect(tcp, host, timeout).map(|s| Conn(Stream::Tls(s))).map_err(ConnectError::Tls),
                }
            }
            Dialer::Command { command, env } => command.start(env).map(|(stream, process)| Conn(Stream::Command(stream, process))).map_err(ConnectError::Command),
        }
    }
}

/// Go's `net.Dial("tcp", …)`: each address of `host` in turn, the first
/// failure reported; the connection keeps alive as moby sets it.
fn dial_tcp(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, ConnectError> {
    let addresses: Vec<std::net::SocketAddr> = match (host, port).to_socket_addrs() {
        Ok(found) => found.collect(),
        Err(_) => Vec::new(),
    };
    if addresses.is_empty() {
        let text = match super::registry_client::name_server() {
            Some(server) => format!("lookup {host} on {server}: no such host"),
            None => format!("lookup {host}: no such host"),
        };
        return Err(ConnectError::Lookup(text));
    }
    let mut first = None;
    for candidate in &addresses {
        match TcpStream::connect_timeout(candidate, timeout) {
            Ok(stream) => {
                keep_alive(&stream);
                return Ok(stream);
            }
            Err(error) => {
                first.get_or_insert(ConnectError::Dial { network: "tcp", address: candidate.to_string(), error });
            }
        }
    }
    Err(first.unwrap_or_else(|| ConnectError::Lookup(format!("lookup {host}: no such host"))))
}

/// `SetKeepAlive(true)` and `SetKeepAlivePeriod(30s)`; a socket that
/// refuses them is used as it is.
fn keep_alive(stream: &TcpStream) {
    use std::os::fd::AsRawFd;
    let on: libc::c_int = 1;
    #[cfg(target_os = "linux")]
    let idle_option = libc::TCP_KEEPIDLE;
    #[cfg(target_os = "macos")]
    let idle_option = libc::TCP_KEEPALIVE;
    let size = libc::socklen_t::try_from(std::mem::size_of::<libc::c_int>()).unwrap_or(4);
    for (level, option, value) in [(libc::SOL_SOCKET, libc::SO_KEEPALIVE, on), (libc::IPPROTO_TCP, idle_option, KEEPALIVE), (libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, KEEPALIVE)] {
        // SAFETY: the descriptor is the open socket `stream` owns, and the
        // value points at a c_int that outlives the call, with its size.
        let _ = unsafe { libc::setsockopt(stream.as_raw_fd(), level, option, (&raw const value).cast(), size) };
    }
}

/// Why a connection to the engine could not be made.
#[derive(Debug)]
pub enum ConnectError {
    /// Go's `*net.OpError` of the dial.
    Dial { network: &'static str, address: String, error: io::Error },
    /// The host name did not resolve: Go's `*net.DNSError` text.
    Lookup(String),
    /// The address has no usable port: Go's `*net.AddrError` text.
    Address(String),
    /// The TLS handshake failed.
    Tls(SendError),
    /// The connection helper's command did not start; Go's words.
    Command(String),
}

impl ConnectError {
    /// Go's text for the dial's error, as it follows a request in
    /// `Get "…": …`.
    pub fn text(&self) -> String {
        match self {
            ConnectError::Dial { network, address, error } if error.kind() == io::ErrorKind::TimedOut => format!("dial {network} {address}: i/o timeout"),
            ConnectError::Dial { network, address, error } => format!("dial {network} {address}: connect: {}", super::errno_text(error)),
            ConnectError::Lookup(text) | ConnectError::Address(text) => format!("dial tcp: {text}"),
            ConnectError::Tls(error) => super::registry_client::tls_text(error).unwrap_or_else(|| error.to_string()),
            ConnectError::Command(text) => text.clone(),
        }
    }
}

/// One connection to the engine. A clone from [`Conn::try_clone`] is
/// another handle to the same connection, for writing from one thread while
/// another reads, or for shutting it down from a third.
#[derive(Debug)]
pub struct Conn(Stream);

#[derive(Debug)]
enum Stream {
    Unix(UnixStream),
    Tcp(TcpStream),
    Tls(TlsStream),
    /// The command's standard input and output, and the command.
    Command(UnixStream, Arc<ssh::Process>),
}

impl Conn {
    /// # Errors
    ///
    /// The socket could not be duplicated.
    pub fn try_clone(&self) -> io::Result<Conn> {
        Ok(Conn(match &self.0 {
            Stream::Unix(s) => Stream::Unix(s.try_clone()?),
            Stream::Tcp(s) => Stream::Tcp(s.try_clone()?),
            Stream::Tls(s) => Stream::Tls(s.clone()),
            Stream::Command(s, process) => Stream::Command(s.try_clone()?, process.clone()),
        }))
    }

    /// Shuts the connection down, from any thread. Closing the sending
    /// half of a TLS session sends a close_notify, as Go's `CloseWrite` does.
    ///
    /// # Errors
    ///
    /// The shutdown failed.
    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        match &self.0 {
            Stream::Unix(s) | Stream::Command(s, _) => s.shutdown(how),
            Stream::Tcp(s) => s.shutdown(how),
            Stream::Tls(s) => s.shutdown(how),
        }
    }

    /// Bounds each read, or lifts the bound with `None`.
    ///
    /// # Errors
    ///
    /// The socket refused the timeout.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match &self.0 {
            Stream::Unix(s) | Stream::Command(s, _) => s.set_read_timeout(timeout),
            Stream::Tcp(s) => s.set_read_timeout(timeout),
            Stream::Tls(s) => s.socket().set_read_timeout(timeout),
        }
    }
}

impl Read for &Conn {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        match &self.0 {
            Stream::Unix(s) => Read::read(&mut &*s, output),
            Stream::Tcp(s) => Read::read(&mut &*s, output),
            Stream::Tls(s) => Read::read(&mut &*s, output),
            Stream::Command(s, process) => match Read::read(&mut &*s, output)? {
                0 if !output.is_empty() => match process.eof_error() {
                    Some(text) => Err(io::Error::other(text)),
                    None => Ok(0),
                },
                n => Ok(n),
            },
        }
    }
}

impl Write for &Conn {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        match &self.0 {
            Stream::Unix(s) | Stream::Command(s, _) => Write::write(&mut &*s, input),
            Stream::Tcp(s) => Write::write(&mut &*s, input),
            Stream::Tls(s) => Write::write(&mut &*s, input),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Read for Conn {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        (&*self).read(output)
    }
}

impl Write for Conn {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        (&*self).write(input)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Bounds the status line and headers, not the body.
const MAX_HEAD_BYTES: usize = 1 << 20;

/// A request. `target` is the path and query, already encoded.
pub struct Request<'a, 'b> {
    pub method: &'a str,
    pub target: &'a str,
    pub headers: Vec<(String, String)>,
    pub body: RequestBody<'b>,
}

pub enum RequestBody<'a> {
    Empty,
    /// Sent with `Content-Length`; an empty `content_type` sends no
    /// `Content-Type`.
    Bytes { content_type: &'a str, data: &'a [u8] },
    /// Sent with `Transfer-Encoding: chunked` as `reader` yields it; an
    /// empty `content_type` sends no `Content-Type`.
    Stream { content_type: &'a str, reader: &'a mut dyn Read },
}

/// How a request failed before a response head arrived.
#[derive(Debug)]
pub enum TransportError {
    /// No connection was made.
    Connect(ConnectError),
    /// The server's answer was not an HTTP response; the text is Go's
    /// `net/http` wording without the method and URL.
    Malformed(String),
    /// The connection broke while sending or before the head was read.
    Io(io::Error),
}

/// A response head and its streaming body.
pub struct Response {
    pub status: u16,
    /// The reason phrase, as sent.
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: ResponseBody,
}

impl Response {
    /// The first value of a header, by case-insensitive name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

/// The engine a client sends requests to.
#[derive(Clone, Debug)]
pub struct Transport {
    dialer: Dialer,
}

impl Transport {
    pub fn new(dialer: Dialer) -> Self {
        Transport { dialer }
    }

    pub fn dialer(&self) -> &Dialer {
        &self.dialer
    }

    /// Sends `request` on a new connection and reads the response head.
    /// `deadline` bounds the dial, a TLS handshake and each read of the head
    /// and body; `None` waits as long as the server takes.
    ///
    /// A streamed body the engine answers before it has read all of it — a
    /// `load --platform` it refuses, say — closes the connection under the
    /// upload, so the write fails with `EPIPE`. The engine's answer is what
    /// the Docker CLI shows, and it is in the socket already: read it, and
    /// report the write only when there is none (CTRS-199).
    pub fn send(&self, request: Request<'_, '_>, deadline: Option<Duration>) -> Result<Response, TransportError> {
        let stream = self.dialer.connect(deadline).map_err(TransportError::Connect)?;
        stream.set_read_timeout(deadline).map_err(TransportError::Io)?;
        let head_only = request.method == "HEAD";
        let streamed_body = matches!(request.body, RequestBody::Stream { .. });
        if let Err(write_error) = write_request(&stream, self.dialer.host_header(), request) {
            if streamed_body {
                // The answer is read even when the timeout cannot be set:
                // macOS refuses `SO_RCVTIMEO` on a socket whose peer has
                // gone, which is exactly the case here, and such a socket
                // reads at once.
                let _ = stream.set_read_timeout(Some(deadline.unwrap_or(REFUSED_BODY_ANSWER)));
                if let Ok(response) = read_response(BufReader::new(stream), head_only) {
                    return Ok(response);
                }
            }
            return Err(TransportError::Io(write_error));
        }
        read_response(BufReader::new(stream), head_only)
    }
}

fn write_request(mut out: &Conn, host: &str, request: Request<'_, '_>) -> io::Result<()> {
    let mut head = format!("{} {} HTTP/1.1\r\nHost: {host}\r\n", request.method, request.target);
    for (name, value) in &request.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    match request.body {
        RequestBody::Empty => {
            if !matches!(request.method, "GET" | "HEAD" | "DELETE" | "OPTIONS") {
                head.push_str("Content-Length: 0\r\n");
            }
            head.push_str("\r\n");
            out.write_all(head.as_bytes())
        }
        RequestBody::Bytes { content_type, data } => {
            if !content_type.is_empty() {
                head.push_str(&format!("Content-Type: {content_type}\r\n"));
            }
            head.push_str(&format!("Content-Length: {}\r\n\r\n", data.len()));
            out.write_all(head.as_bytes())?;
            out.write_all(data)
        }
        RequestBody::Stream { content_type, reader } => {
            if !content_type.is_empty() {
                head.push_str(&format!("Content-Type: {content_type}\r\n"));
            }
            head.push_str("Transfer-Encoding: chunked\r\n\r\n");
            out.write_all(head.as_bytes())?;
            let mut buf = vec![0; 64 * 1024];
            loop {
                let n = match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                };
                out.write_all(format!("{n:x}\r\n").as_bytes())?;
                out.write_all(&buf[..n])?;
                out.write_all(b"\r\n")?;
            }
            out.write_all(b"0\r\n\r\n")
        }
    }
}

fn read_response(mut reader: BufReader<Conn>, head_only: bool) -> Result<Response, TransportError> {
    let broken = |detail: String| TransportError::Malformed(format!("net/http: HTTP/1.x transport connection broken: {detail}"));
    let status_line = match read_line(&mut reader, MAX_HEAD_BYTES) {
        Ok(Some(line)) => line,
        Ok(None) => return Err(TransportError::Malformed("EOF".to_owned())),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Err(TransportError::Malformed("unexpected EOF".to_owned())),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => return Err(broken(e.to_string())),
        Err(e) => return Err(TransportError::Io(e)),
    };
    let status_line = String::from_utf8_lossy(&status_line).into_owned();
    let Some((proto, rest)) = status_line.split_once(' ') else {
        return Err(broken(format!("malformed HTTP response {}", go_quote(&status_line))));
    };
    let rest = rest.trim_start_matches(' ');
    let (code, reason) = rest.split_once(' ').unwrap_or((rest, ""));
    let status = match code.parse::<u16>() {
        Ok(status) if code.len() == 3 => status,
        _ => return Err(broken(format!("malformed HTTP status code {}", go_quote(code)))),
    };
    if !valid_http_version(proto) {
        return Err(broken(format!("malformed HTTP version {}", go_quote(proto))));
    }
    let mut headers = Vec::new();
    let mut head_bytes = status_line.len();
    loop {
        let line = match read_line(&mut reader, MAX_HEAD_BYTES) {
            Ok(Some(line)) => line,
            Ok(None) | Err(_) => return Err(TransportError::Malformed("unexpected EOF".to_owned())),
        };
        if line.is_empty() {
            break;
        }
        head_bytes += line.len();
        if head_bytes > MAX_HEAD_BYTES {
            return Err(broken("server response headers exceeded 1048576 bytes; aborted".to_owned()));
        }
        let text = String::from_utf8_lossy(&line).into_owned();
        let Some((name, value)) = text.split_once(':').filter(|(name, _)| !name.is_empty() && !name.contains([' ', '\t'])) else {
            return Err(broken(format!("malformed MIME header line: {text}")));
        };
        headers.push((name.to_owned(), value.trim().to_owned()));
    }
    let header = |name: &str| headers.iter().find(|(k, _): &&(String, String)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str());
    let framing = if head_only || status < 200 || status == 204 || status == 304 {
        Framing::Empty
    } else if header("Transfer-Encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        Framing::Chunked { left: 0, done: false }
    } else if let Some(length) = header("Content-Length") {
        match length.trim().parse::<u64>() {
            Ok(n) => Framing::Length(n),
            Err(_) => return Err(broken(format!("bad Content-Length {}", go_quote(length)))),
        }
    } else {
        Framing::UntilClose
    };
    Ok(Response { status, reason: reason.to_owned(), headers, body: ResponseBody { reader, framing } })
}

fn valid_http_version(proto: &str) -> bool {
    let Some(version) = proto.strip_prefix("HTTP/") else { return false };
    let Some((major, minor)) = version.split_once('.') else { return false };
    major.len() == 1 && minor.len() == 1 && major.bytes().all(|b| b.is_ascii_digit()) && minor.bytes().all(|b| b.is_ascii_digit())
}

/// Go's `%q` for the ASCII text a status line normally holds.
fn go_quote(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A response body: `Content-Length`, chunked, or until the server closes.
pub struct ResponseBody {
    reader: BufReader<Conn>,
    framing: Framing,
}

enum Framing {
    Empty,
    Length(u64),
    Chunked { left: u64, done: bool },
    UntilClose,
}

impl ResponseBody {
    /// The connection, for a protocol upgrade (`attach`, `exec`): bytes the
    /// server sent after the head stay buffered in the reader.
    pub fn into_connection(self) -> BufReader<Conn> {
        self.reader
    }

    /// The connection the body arrives on, for shutting it down from
    /// another thread to end a read that would otherwise wait.
    pub fn socket(&self) -> &Conn {
        self.reader.get_ref()
    }

    /// Reads the whole body, failing past `limit` bytes.
    pub fn read_to_end_limited(&mut self, limit: usize) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        let n = self.take(limit as u64 + 1).read_to_end(&mut out)?;
        if n > limit {
            return Err(io::Error::other(format!("response body exceeds {limit} bytes")));
        }
        Ok(out)
    }
}

fn unexpected_eof() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF")
}

impl Read for ResponseBody {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match &mut self.framing {
            Framing::Empty => Ok(0),
            Framing::UntilClose => self.reader.read(buf),
            Framing::Length(left) => {
                if *left == 0 {
                    return Ok(0);
                }
                let want = buf.len().min(usize::try_from(*left).unwrap_or(usize::MAX));
                let n = self.reader.read(&mut buf[..want])?;
                if n == 0 {
                    return Err(unexpected_eof());
                }
                *left -= n as u64;
                Ok(n)
            }
            Framing::Chunked { left, done } => {
                if *done {
                    return Ok(0);
                }
                if *left == 0 {
                    let size = read_chunk_size(&mut self.reader)?;
                    if size == 0 {
                        skip_trailers(&mut self.reader)?;
                        *done = true;
                        return Ok(0);
                    }
                    *left = size;
                }
                let want = buf.len().min(usize::try_from(*left).unwrap_or(usize::MAX));
                let n = self.reader.read(&mut buf[..want])?;
                if n == 0 {
                    return Err(unexpected_eof());
                }
                *left -= n as u64;
                if *left == 0 {
                    let mut crlf = [0; 2];
                    self.reader.read_exact(&mut crlf).map_err(|_| unexpected_eof())?;
                    if &crlf != b"\r\n" {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "malformed chunked encoding"));
                    }
                }
                Ok(n)
            }
        }
    }
}

fn read_line(reader: &mut impl BufRead, limit: usize) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let n = reader.take(limit as u64 + 1).read_until(b'\n', &mut line)?;
    if n == 0 {
        return Ok(None);
    }
    if n > limit {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "header line too long"));
    }
    if line.last() != Some(&b'\n') {
        return Err(unexpected_eof());
    }
    line.pop();
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Ok(Some(line))
}

fn read_chunk_size(reader: &mut impl BufRead) -> io::Result<u64> {
    let line = read_line(reader, 4096)?.ok_or_else(unexpected_eof)?;
    let size = line.split(|b| *b == b';').next().unwrap_or_default();
    let size = std::str::from_utf8(size).unwrap_or("").trim_end_matches([' ', '\t']);
    if size.is_empty() || !size.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid byte in chunk length"));
    }
    u64::from_str_radix(size, 16).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "http chunk length too large"))
}

fn skip_trailers(reader: &mut impl BufRead) -> io::Result<()> {
    loop {
        match read_line(reader, MAX_HEAD_BYTES)? {
            None => return Err(unexpected_eof()),
            Some(line) if line.is_empty() => return Ok(()),
            Some(_) => {}
        }
    }
}
