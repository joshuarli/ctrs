//! The HTTP transport for the registry client.
//!
//! Everything above this module is transport-agnostic: the bearer-auth
//! dance, the token and manifest caches, digest verification, multiarch
//! selection, blob resume over `Range`. The backend is h12tiny-client-sync
//! 0.9.0 with explicit Graviola + platform trust roots (fails closed if the
//! trust store is unreadable). A request that a proxy is set for goes
//! through [`crate::http_client`]'s tunnel, with the same TLS settings.
//! No pool (every request pays TCP+TLS), no automatic redirects — this module resolves them, at most five
//! hops, dropping `Authorization` on every hop. The owner picked this
//! transport for stack coherence over measured pull speed (see
//! docs/evidence/registry.md; the previous incumbent, ureq with a Happy
//! Eyeballs connector and a process-wide pool, was deleted with it).
//!
//! Response bodies are consumed either wholesale with a limit
//! (`bytes`/`text`) or streamed (`into_reader`, for blobs).

use std::io::{self, Read};
use std::net::ToSocketAddrs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// How long a connection may take to be made, its TLS handshake included.
const CONNECT: Duration = Duration::from_secs(15);

/// How long one blocking body read may wait, before a stalled download
/// is resumed from where it got to.
const STALL: Duration = Duration::from_secs(60);

/// How long a registry may take to answer a request that is sent at once.
/// One that said nothing more kept the request's thread and connection for
/// as long as the engine ran, though the client had long given up. A
/// registry that gets the blob from another one first can take minutes.
const ANSWER: Duration = Duration::from_secs(600);

use crate::cancel::{Cancel, RegisteredBody};
use crate::http_client::{HttpResponse, Outgoing, Proxies, ProxyUrl, SendError, TlsSettings, Tunnel};
use crate::registry::Error;

pub(crate) enum Body {
    Empty,
    /// `application/x-www-form-urlencoded`; the content type is implied.
    Form(Vec<(String, String)>),
    Bytes(Vec<u8>),
    /// Streamed from disk; reopened on each redirect hop. The length is
    /// read from the opened file.
    File { path: PathBuf, content_type: Option<&'static str> },
}

pub(crate) struct Request {
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Body,
}

impl Request {
    pub fn get(url: String) -> Request {
        Request { method: "GET", url, headers: Vec::new(), body: Body::Empty }
    }
    pub fn header(mut self, name: &str, value: impl Into<String>) -> Request {
        self.headers.push((name.to_owned(), value.into()));
        self
    }
}

/// A response's head, with its body still attached.
pub(crate) struct Response {
    pub status: u16,
    /// A redirect led to another scheme, host or port than was asked, whose
    /// answer this is.
    pub elsewhere: bool,
    headers: Vec<(String, String)>,
    body: Option<Box<dyn Read + Send>>,
}

struct ResponseReader {
    body: HttpResponse,
    _registered: Option<RegisteredBody>,
}

impl Read for ResponseReader {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.body.read(output)
    }
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// The whole body, bounded at `limit` bytes.
    pub fn bytes(self, limit: u64) -> io::Result<Vec<u8>> {
        let mut body = self.into_reader().take(limit + 1);
        let mut buf = Vec::new();
        body.read_to_end(&mut buf)?;
        if buf.len() as u64 > limit {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "body exceeds limit"));
        }
        Ok(buf)
    }

    pub fn text(self, limit: u64) -> io::Result<String> {
        let bytes = self.bytes(limit)?;
        String::from_utf8(bytes).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "body is not utf-8"))
    }

    pub fn into_reader(mut self) -> Box<dyn Read + Send> {
        self.body.take().expect("body read once")
    }

    /// Reads (at most 64 KiB of) the body and discards it, so the connection
    /// can be reused; h12tiny drops the body instead, which closes it.
    pub fn discard(self) {
        let _ = self.into_reader().take(64 << 10).read_to_end(&mut Vec::new());
    }
}

/// `application/x-www-form-urlencoded` values and query parameters.
pub(crate) fn uri_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Appends a query string, or replaces what is there only when `params`
/// is empty and the caller wants one.
pub(crate) fn with_query(url: &str, params: &[(&str, &str)]) -> String {
    if params.is_empty() {
        return url.to_owned();
    }
    let (base, existing) = url.split_once('?').unwrap_or((url, ""));
    let mut pairs: Vec<String> = Vec::new();
    if !existing.is_empty() {
        pairs.push(existing.to_owned());
    }
    for (k, v) in params {
        pairs.push(format!("{}={}", uri_encode(k), uri_encode(v)));
    }
    format!("{base}?{}", pairs.join("&"))
}

#[derive(Clone)]
pub(crate) struct Transport(Arc<H12TinyClient>);

pub(crate) struct H12TinyClient {
    client: h12tiny_client_sync::Client,
    /// The same handshake settings, for a connection through a proxy; None
    /// when the trust store cannot be read.
    tls: Option<Arc<rustls::ClientConfig>>,
    connect_timeout: Duration,
    /// Stands in for a host that was set as insecure: presents the same
    /// certificates and checks none. None where there are none to present.
    unchecked: Option<Transport>,
    /// How long one blocking body read may wait; blob downloads resume from
    /// where they stopped after a stall.
    stall: Duration,
    /// See [`ANSWER`]. An upload has no such limit.
    answer: Duration,
}

/// A blob on its way to a registry, which ends early when the push is
/// cancelled.
struct Upload {
    file: std::fs::File,
    cancel: Option<Cancel>,
}

impl Read for Upload {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.as_ref().is_some_and(Cancel::is_cancelled) {
            return Err(io::Error::other("cancelled"));
        }
        self.file.read(buf)
    }
}

impl std::fmt::Debug for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Transport(h12tiny)")
    }
}

impl Transport {
    pub fn send(&self, req: Request) -> Result<Response, Error> {
        h12tiny_send(&self.0, req)
    }

    fn with(tls: Option<rustls::ClientConfig>, connect_timeout: Duration, stall: Duration) -> Transport {
        let mut client = h12tiny_client_sync::Client::builder().connect_timeout(connect_timeout).expect("connect timeout");
        if let Some(tls) = &tls {
            client = client.tls_config(tls.clone());
        }
        Transport(Arc::new(H12TinyClient { client: client.build(), tls: tls.map(Arc::new), connect_timeout, unchecked: None, stall, answer: ANSWER }))
    }

    #[cfg(test)]
    pub fn test_h12tiny(stall: Duration) -> Transport {
        Transport::with(Some(TlsSettings::default().client_config().expect("system trust store loads")), stall, stall)
    }

    /// The shared transport; the trust store is read once. A store that
    /// cannot be read fails every HTTPS request, never silently widened to
    /// embedded roots.
    pub fn shared_h12tiny() -> Transport {
        static T: std::sync::OnceLock<Transport> = std::sync::OnceLock::new();
        T.get_or_init(|| {
            let tls = TlsSettings::default().client_config().inspect_err(|e| eprintln!("ctrs: h12tiny trust store unavailable ({e}); HTTPS registry requests will fail"));
            Transport::with(tls.ok(), CONNECT, STALL)
        })
        .clone()
    }

    /// The shared transport that checks no certificate and presents none.
    fn unchecked() -> Result<Transport, Error> {
        static T: std::sync::OnceLock<Transport> = std::sync::OnceLock::new();
        if let Some(transport) = T.get() {
            return Ok(transport.clone());
        }
        let made = Transport::of(&TlsSettings::default().unchecked())?;
        Ok(T.get_or_init(|| made).clone())
    }

    fn of(settings: &TlsSettings) -> Result<Transport, Error> {
        Ok(Transport::with(Some(settings.client_config().map_err(Error::Http)?), CONNECT, STALL))
    }

    /// A transport that trusts and presents what `settings` add.
    pub fn with_tls(settings: &TlsSettings) -> Result<Transport, Error> {
        let Transport(mut made) = Transport::of(settings)?;
        if let Some(made) = Arc::get_mut(&mut made) {
            made.unchecked = Some(Transport::of(&settings.unchecked())?);
        }
        Ok(Transport(made))
    }
}

const H12_MAX_REDIRECTS: usize = 5;

/// Whether two absolute URLs have the same scheme, host and port: what a
/// login for one of them may go to.
pub(crate) fn same_origin(a: &str, b: &str) -> bool {
    let origin = |url: &str| {
        let (scheme, rest) = url.split_once("://")?;
        let (scheme, host) = (scheme.to_ascii_lowercase(), rest.split(['/', '?', '#']).next()?.to_ascii_lowercase());
        let default = if scheme == "https" { ":443" } else { ":80" };
        let host = host.strip_suffix(default).unwrap_or(&host).to_owned();
        Some((scheme, host))
    };
    origin(a).is_some_and(|a| origin(b) == Some(a))
}

fn resolve_redirect(base: &str, location: &str) -> Result<String, Error> {
    let location = location.trim();
    if location.starts_with("http://") || location.starts_with("https://") {
        return Ok(location.to_owned());
    }
    let (scheme, rest) = base.split_once("://").ok_or_else(|| Error::Http("redirect base is not absolute".into()))?;
    let authority = rest.split('/').next().ok_or_else(|| Error::Http("redirect base has no authority".into()))?;
    if let Some(abs) = location.strip_prefix('/') {
        return Ok(format!("{scheme}://{authority}/{abs}"));
    }
    let path = &rest[authority.len()..];
    let dir = match path.rfind('/') {
        Some(i) => &path[..=i],
        None => "/",
    };
    Ok(format!("{scheme}://{authority}{dir}{location}"))
}

fn h12tiny_send(h12: &H12TinyClient, req: Request) -> Result<Response, Error> {
    use http::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, TRANSFER_ENCODING};
    let mut method = req.method;
    let mut url = req.url;
    let asked = url.clone();
    let mut headers = req.headers;
    let mut body = req.body;

    for _ in 0..=H12_MAX_REDIRECTS {
        // Only for a host that was set as insecure: not one that it names for
        // its tokens or redirects to.
        let unchecked = url.get(..8).is_some_and(|s| s.eq_ignore_ascii_case("https://")) && crate::insecure::is_set(url[8..].split(['/', '?', '#']).next().unwrap_or_default());
        let unchecked = match &h12.unchecked {
            _ if !unchecked => None,
            Some(own) => Some(own.clone()),
            None => Some(Transport::unchecked()?),
        };
        let h12 = unchecked.as_ref().map_or(h12, |t| &t.0);
        let hmethod = http::Method::from_bytes(method.as_bytes()).map_err(|_| Error::Http(format!("unsupported method {method}")))?;
        let mut builder = http::Request::builder().method(hmethod).uri(&url);
        for (k, v) in &headers {
            let name = http::HeaderName::from_bytes(k.as_bytes()).map_err(|e| Error::Http(format!("header name {k}: {e}")))?;
            let value = http::HeaderValue::from_str(v).map_err(|e| Error::Http(format!("header {k}: {e}")))?;
            builder = builder.header(name, value);
        }

        let failed = |e: h12tiny_client_sync::Error| match unreachable(method, &url, &e) {
            Some(chain) => Error::Unreachable(chain),
            None if e.kind() == h12tiny_client_sync::ErrorKind::Tls || crate::http_client::tls_error(&e).is_some() => not_sent(method, &url, &crate::http_client::classify(e)),
            None => Error::from(e),
        };
        let route = Route::to(&url);
        let buffered = |builder: http::request::Builder, bytes: Vec<u8>| -> Result<HttpResponse, Error> {
            let request = builder.body(bytes).map_err(|e| Error::Http(e.to_string()))?;
            if let Some(proxy) = route.proxy() {
                let (head, bytes) = request.into_parts();
                return route.send(h12, proxy, head, Outgoing::Bytes(&bytes), Some(h12.answer)).map_err(|e| not_sent(method, &url, &e));
            }
            h12.client.request_with_timeout(request, Some(h12.answer)).map(HttpResponse::direct).map_err(failed)
        };

        let mut response = match &mut body {
            Body::Empty => buffered(builder, Vec::new())?,
            Body::Form(form) => {
                let mut encoded = String::new();
                for (i, (k, v)) in form.iter().enumerate() {
                    if i > 0 {
                        encoded.push('&');
                    }
                    encoded.push_str(&uri_encode(k));
                    encoded.push('=');
                    encoded.push_str(&uri_encode(v));
                }
                if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
                    builder = builder.header(http::header::CONTENT_TYPE, "application/x-www-form-urlencoded");
                }
                buffered(builder, encoded.into_bytes())?
            }
            Body::Bytes(bytes) => buffered(builder, bytes.clone())?,
            Body::File { path, content_type } => {
                let file = std::fs::File::open(path).map_err(Error::Io)?;
                let len = file.metadata().map_err(Error::Io)?.len();
                if let Some(ct) = content_type
                    && !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                {
                    builder = builder.header(CONTENT_TYPE, *ct);
                }
                let request = builder.body(Upload { file, cancel: Cancel::current() }).map_err(|e| Error::Http(e.to_string()))?;
                if let Some(proxy) = route.proxy() {
                    let (head, mut upload) = request.into_parts();
                    route.send(h12, proxy, head, Outgoing::Reader(&mut upload, len), None).map_err(|e| not_sent(method, &url, &e))?
                } else {
                    h12.client.request_streaming(request, len, None).map(HttpResponse::direct).map_err(failed)?
                }
            }
        };

        let status = response.status;
        if matches!(status, 301 | 302 | 303 | 307 | 308)
            && let Some(location) = response.header("location").map(str::to_owned)
        {
            let new_url = resolve_redirect(&url, &location)?;
            // Never forward credentials across a redirect hop; the auth
            // header names the previous origin, so drop it on every hop.
            headers.retain(|(k, _)| !k.eq_ignore_ascii_case(AUTHORIZATION.as_str()));
            if matches!(status, 301..=303) && method != "HEAD" {
                method = "GET";
                body = Body::Empty;
                headers.retain(|(k, _)| {
                    let l = k.to_ascii_lowercase();
                    l != CONTENT_LENGTH.as_str() && l != TRANSFER_ENCODING.as_str() && l != CONTENT_TYPE.as_str()
                });
            }
            url = new_url;
            continue;
        }

        let headers = std::mem::take(&mut response.headers);
        let _ = response.set_read_timeout(h12.stall);
        let registered = if response.is_complete() { None } else { Cancel::register_body(&response)? };
        let reader = Box::new(ResponseReader { body: response, _registered: registered });
        return Ok(Response { status, elsewhere: !same_origin(&asked, &url), headers, body: Some(reader) });
    }
    Err(Error::Http(format!("too many redirects (more than {H12_MAX_REDIRECTS})")))
}

impl From<h12tiny_client_sync::Error> for Error {
    fn from(e: h12tiny_client_sync::Error) -> Self {
        Error::Http(format!("h12tiny {:?}: {e}", e.kind()))
    }
}

/// The request's host and port, as the dial needs them.
fn url_host_port(url: &str) -> Option<(String, u16)> {
    url_scheme_host_port(url).map(|(_, host, port)| (host, port))
}

fn url_scheme_host_port(url: &str) -> Option<(String, String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let scheme = scheme.to_ascii_lowercase();
    let default = match scheme.as_str() {
        "https" => 443,
        "http" => 80,
        _ => return None,
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => (host, port.parse().ok()?),
        _ => (authority, default),
    };
    let host = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    Some((scheme, host.to_owned(), port))
}

/// Where a request's connection goes: to its URL's host, or to the proxy
/// that the settings name for it.
pub(crate) struct Route {
    proxies: Proxies,
    scheme: String,
    host: String,
    port: u16,
}

impl Route {
    /// A URL without a host is left to the client to refuse.
    pub(crate) fn to(url: &str) -> Route {
        match url_scheme_host_port(url) {
            Some((scheme, host, port)) => Route { proxies: crate::registry::proxies(&host), scheme, host, port },
            None => Route { proxies: Proxies::none(), scheme: String::new(), host: String::new(), port: 0 },
        }
    }

    pub(crate) fn proxy(&self) -> Option<&ProxyUrl> {
        self.proxies.proxy_for(&self.scheme, &self.host, self.port).ok().flatten()
    }

    fn send(&self, h12: &H12TinyClient, proxy: &ProxyUrl, request: http::request::Parts, body: Outgoing<'_>, timeout: Option<Duration>) -> Result<HttpResponse, SendError> {
        let tls = h12.tls.as_ref().ok_or_else(|| SendError::Tls("the system trust store cannot be read".into()))?;
        Tunnel { tls, connect_timeout: h12.connect_timeout }.send(proxy, request, body, &self.scheme, &self.host, self.port, timeout)
    }
}

/// Go's words for a request that its proxy or its TLS handshake stopped, in
/// moby's chain (see [`unreachable`]).
fn not_sent(method: &str, url: &str, e: &SendError) -> Error {
    let cause = match e {
        SendError::ProxyConnect { host, port, cause } => {
            let cause = match &**cause {
                SendError::Connect(io) if lookup_failed(Some(io)) => format!("dial tcp: lookup {host}: no such host"),
                SendError::Connect(io) => format!("dial tcp {host}:{port}: {}", dial_reason(Some(io)).map_or_else(|| io.to_string(), str::to_owned)),
                other => handshake_words(other),
            };
            format!("proxyconnect tcp: {cause}")
        }
        SendError::ProxyRefused(Some(reason)) => reason.clone(),
        SendError::Timeout => "i/o timeout".to_owned(),
        other => handshake_words(other),
    };
    let chain = format!("failed to do request: {} {url:?}: {cause}", go_method(method));
    if matches!(e, SendError::RemoteAlert(_)) { Error::TurnedAway(chain) } else { Error::Unreachable(chain) }
}

/// Go's `crypto/tls` words where a person looks them up, else this
/// program's own.
fn handshake_words(e: &SendError) -> String {
    let refused = match e {
        SendError::NotTls => return "http: server gave HTTP response to HTTPS client".to_owned(),
        SendError::RemoteAlert(code) => {
            let alert = match code {
                40 => "handshake failure",
                42 => "bad certificate",
                43 => "unsupported certificate",
                44 => "revoked certificate",
                45 => "expired certificate",
                46 => "unknown certificate",
                48 => "unknown certificate authority",
                49 => "access denied",
                70 => "protocol version not supported",
                112 => "unrecognized name",
                116 => "certificate required",
                _ => return e.to_string(),
            };
            return format!("remote error: tls: {alert}");
        }
        SendError::UnknownAuthority => "certificate signed by unknown authority".to_owned(),
        SendError::PlatformChainFailure(message) => message.clone(),
        SendError::NameMismatch { host, dns, ips } => format!("certificate is valid for {}, not {host}", [dns.as_slice(), ips].concat().join(", ")),
        SendError::LegacyCommonName | SendError::Validity { .. } => e.to_string(),
        _ => return e.to_string(),
    };
    format!("tls: failed to verify certificate: x509: {refused}")
}

/// Go's `net/http` names a request's error with its method capitalized
/// (`urlErrorOp`): `Head "URL": <net error>`.
fn go_method(method: &str) -> String {
    let mut bytes = method.to_ascii_lowercase().into_bytes();
    if let Some(first) = bytes.first_mut() {
        first.make_ascii_uppercase();
    }
    String::from_utf8(bytes).unwrap_or_else(|_| method.to_owned())
}

/// The reason a dial failed, as Go's `syscall` errors word it; None for a
/// failure neither names.
fn dial_reason(e: Option<&(dyn std::error::Error + 'static)>) -> Option<&'static str> {
    let kind = e.and_then(|e| e.downcast_ref::<io::Error>()).map(io::Error::kind);
    match kind {
        Some(io::ErrorKind::ConnectionRefused) => Some("connect: connection refused"),
        Some(io::ErrorKind::NetworkUnreachable) => Some("connect: network is unreachable"),
        Some(io::ErrorKind::HostUnreachable) => Some("connect: no route to host"),
        Some(io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => Some("i/o timeout"),
        _ => None,
    }
}

/// The name `io` could not look up says so in its words: Go's
/// `net.DNSError` for the same failure is `lookup HOST: no such host`
/// (with no nameserver, as a resolver that reports none writes it).
fn lookup_failed(e: Option<&(dyn std::error::Error + 'static)>) -> bool {
    let text = e.map(|e| e.to_string()).unwrap_or_default().to_ascii_lowercase();
    ["failed to lookup", "name or service not known", "nodename nor servname", "temporary failure in name resolution", "no address associated"].iter().any(|w| text.contains(w))
}

/// moby's words for a pull whose request never reached the registry:
/// containerd's client wraps its resolve with `failed to resolve
/// reference %q` (`client/pull.go`), and its docker resolver wraps a
/// failed request with `failed to do request: %w`
/// (`core/remotes/docker/resolver.go`), over Go's `http.Client.Do` error,
/// `Head "URL": dial tcp ADDR: connect: connection refused`. None for a
/// failure that is not the connection's, and for TLS, which keeps the
/// transport's wording rather than Go's `crypto/tls` text.
fn unreachable(method: &str, url: &str, e: &h12tiny_client_sync::Error) -> Option<String> {
    unreachable_chain(method, url, e.kind(), std::error::Error::source(e))
}

fn unreachable_chain(method: &str, url: &str, kind: h12tiny_client_sync::ErrorKind, source: Option<&(dyn std::error::Error + 'static)>) -> Option<String> {
    let (host, port) = url_host_port(url)?;
    let cause = match kind {
        h12tiny_client_sync::ErrorKind::Connect if lookup_failed(source) => format!("dial tcp: lookup {host}: no such host"),
        h12tiny_client_sync::ErrorKind::Connect | h12tiny_client_sync::ErrorKind::Timeout => {
            let reason = match kind {
                h12tiny_client_sync::ErrorKind::Timeout => "i/o timeout",
                _ => dial_reason(source)?,
            };
            match (host.as_str(), port).to_socket_addrs().ok().and_then(|mut a| a.next()) {
                Some(addr) => format!("dial tcp {addr}: {reason}"),
                None => format!("dial tcp: lookup {host}: no such host"),
            }
        }
        _ => return None,
    };
    Some(format!("failed to do request: {} {url:?}: {cause}", go_method(method)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use h12tiny_client_sync::ErrorKind;

    /// A connection the transport cannot open reaches the pull as moby's
    /// chain, not as the transport's own kind name. Port 1 is below the
    /// ephemeral range, so only root could have bound it.
    #[test]
    fn a_refused_connection_reads_as_moby_words_it() {
        let t = Transport::test_h12tiny(Duration::from_secs(5));
        let url = "http://127.0.0.1:1/v2/library/app/manifests/latest";
        let Err(err) = t.send(Request::get(url.into())) else { panic!("port 1 answered") };
        assert_eq!(
            err.to_string(),
            format!(r#"failed to do request: Get "{url}": dial tcp 127.0.0.1:1: connect: connection refused"#),
        );
    }

    /// A registry that took the request and says nothing more.
    #[test]
    fn a_registry_that_does_not_answer_is_given_up_on() {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = h12tiny_client_sync::Client::builder().build();
        let t = Transport(Arc::new(H12TinyClient { client, tls: None, connect_timeout: CONNECT, unchecked: None, stall: STALL, answer: Duration::from_millis(200) }));
        let started = std::time::Instant::now();
        let url = format!("http://{}/v2/app/manifests/latest", silent.local_addr().unwrap());
        let Err(e) = t.send(Request::get(url)) else { panic!("it answered") };
        assert!(started.elapsed() < Duration::from_secs(10), "{e}");
    }

    /// Go's words for a pull that never reached the registry, as containerd
    /// reports it: `failed to resolve reference "REF"` (client/pull.go),
    /// `failed to do request: %w` (core/remotes/docker/resolver.go), and
    /// `Head "URL": <net error>` (net/http's url.Error).
    #[test]
    fn a_pull_that_cannot_reach_the_registry_reads_as_moby_word_it() {
        let ref_url = "https://192.0.2.1/v2/library/app/manifests/latest";
        let words = |kind, source: &(dyn std::error::Error + 'static)| unreachable_chain("HEAD", ref_url, kind, Some(source));
        let refused = io::Error::from(io::ErrorKind::ConnectionRefused);
        assert_eq!(
            words(ErrorKind::Connect, &refused).unwrap(),
            r#"failed to do request: Head "https://192.0.2.1/v2/library/app/manifests/latest": dial tcp 192.0.2.1:443: connect: connection refused"#
        );
        let timeout = io::Error::from(io::ErrorKind::TimedOut);
        assert_eq!(
            words(ErrorKind::Timeout, &timeout).unwrap(),
            r#"failed to do request: Head "https://192.0.2.1/v2/library/app/manifests/latest": dial tcp 192.0.2.1:443: i/o timeout"#
        );
        let unreachable = io::Error::from(io::ErrorKind::NetworkUnreachable);
        assert!(words(ErrorKind::Connect, &unreachable).unwrap().ends_with("dial tcp 192.0.2.1:443: connect: network is unreachable"));
        // A name Go cannot look up names no address: `dial tcp: lookup HOST: no such host`.
        let lookup = io::Error::other("failed to lookup address information: Name or service not known");
        assert_eq!(
            unreachable_chain("GET", "https://registry.example.invalid/v2/", ErrorKind::Connect, Some(&lookup)).unwrap(),
            r#"failed to do request: Get "https://registry.example.invalid/v2/": dial tcp: lookup registry.example.invalid: no such host"#
        );
        // TLS has words of its own.
        let tls = io::Error::other("invalid peer certificate");
        assert_eq!(unreachable_chain("HEAD", ref_url, ErrorKind::Tls, Some(&tls)), None);
        assert_eq!(
            not_sent("HEAD", ref_url, &SendError::UnknownAuthority).to_string(),
            r#"failed to do request: Head "https://192.0.2.1/v2/library/app/manifests/latest": tls: failed to verify certificate: x509: certificate signed by unknown authority"#
        );
        // And a port the URL names is the one Go prints.
        let refused = io::Error::from(io::ErrorKind::ConnectionRefused);
        assert!(unreachable_chain("HEAD", "http://127.0.0.1:5000/v2/x/manifests/1", ErrorKind::Connect, Some(&refused)).unwrap().ends_with("dial tcp 127.0.0.1:5000: connect: connection refused"));
    }

}
