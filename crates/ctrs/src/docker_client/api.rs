//! The Docker Engine API over [`Transport`]: version negotiation as the
//! moby client of Docker 29.10 does it, and its error text.

use std::io;
use std::path::Path;
use std::time::Duration;

use ctrs_image::http_client::SendError;

use super::endpoint::Address;
use super::endpoint::Endpoint;
use super::endpoint::Source;
use super::gourl;
use super::ssh;
use super::transport::ConnectError;
use super::transport::Dialer;
use super::transport::Request;
use super::transport::RequestBody;
use super::transport::Response;
use super::transport::Transport;
use super::transport::TransportError;
use super::Environment;
use super::Failure;

/// The highest API version this client speaks: that of its pinned oracle,
/// Docker CLI 29.10.0.
pub const MAX_API_VERSION: &str = "1.57";

/// Servers below this version are not negotiated with.
pub const MIN_API_VERSION: &str = "1.40";

/// Docker's limit for the negotiation ping (`defaultInitTimeout`).
const PING_DEADLINE: Duration = Duration::from_secs(2);

/// Docker reads at most this much of an error body.
const ERROR_BODY_LIMIT: usize = 1 << 20;

/// What `/_ping` reported.
#[derive(Clone, Debug, Default)]
#[expect(dead_code, reason = "interface for the commands and plugin host that follow")]
pub struct Ping {
    pub api_version: Option<String>,
    pub os_type: Option<String>,
    pub experimental: bool,
    pub builder_version: Option<String>,
    /// The `Swarm` header: `STATE` or `STATE/ROLE`.
    pub swarm: Option<String>,
}

/// An API call that failed. The message is Docker's text.
#[derive(Debug)]
pub enum ApiError {
    /// The engine could not be reached.
    Connect(String),
    /// The answer was not HTTP, or the exchange broke off before its
    /// headers ended.
    Exchange(String),
    /// The engine answered with status 400 or above.
    Status { status: u16, message: String },
    /// The answer's body broke off or did not decode.
    Protocol(String),
}

impl ApiError {
    pub fn message(&self) -> &str {
        match self {
            ApiError::Connect(m) | ApiError::Exchange(m) | ApiError::Protocol(m) => m,
            ApiError::Status { message, .. } => message,
        }
    }

    /// moby's `IsErrConnectionFailed`: the request got no answer.
    pub fn is_connection_failure(&self) -> bool {
        matches!(self, ApiError::Connect(_) | ApiError::Exchange(_))
    }

    pub fn is_not_found(&self) -> bool {
        matches!(self, ApiError::Status { status: 404, .. })
    }

    /// A body that broke off or did not decode, with Go's wording.
    pub fn body(e: &io::Error) -> ApiError {
        ApiError::Protocol(e.to_string())
    }
}

impl From<ApiError> for Failure {
    fn from(e: ApiError) -> Failure {
        Failure::general(e.message().to_owned())
    }
}

/// Query parameters, encoded as Go's `url.Values.Encode` does: sorted by
/// key, `QueryEscape`d.
#[derive(Clone, Debug, Default)]
pub struct Query(Vec<(String, String)>);

impl Query {
    pub fn new() -> Self {
        Query(Vec::new())
    }

    pub fn push(&mut self, key: &str, value: impl Into<String>) {
        self.0.push((key.to_owned(), value.into()));
    }

    pub fn encode(&self) -> String {
        let mut pairs = self.0.clone();
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        let mut out = String::new();
        for (k, v) in pairs {
            if !out.is_empty() {
                out.push('&');
            }
            out.push_str(&query_escape(&k));
            out.push('=');
            out.push_str(&query_escape(&v));
        }
        out
    }
}

/// Go's `url.QueryEscape`.
pub fn query_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// How Go's `url.URL.String` escapes a path; `/` stays.
fn escape_path(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'$' | b'&' | b'+' | b',' | b'/' | b':' | b';' | b'=' | b'@' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The `User-Agent` of every request the client makes, to engines and
/// registries alike.
pub fn user_agent() -> String {
    format!("ctrs-client/{} ({})", env!("CARGO_PKG_VERSION"), std::env::consts::OS)
}

/// An engine connection with a negotiated API version. A clone shares the
/// negotiated version and headers, for a request made on another thread.
#[derive(Clone)]
pub struct Api {
    transport: Transport,
    /// moby's `DaemonHost`: the endpoint's host, the helper's dummy URL for
    /// an `ssh://` host.
    host: String,
    /// The host part of the URLs errors name, escaped as Go escapes it.
    url_host: String,
    /// The path before every request's, from a `tcp://` host's path.
    base_path: String,
    version: String,
    negotiated: bool,
    pinged: bool,
    user_agent: String,
    headers: Vec<(String, String)>,
    ping: Option<Ping>,
}

impl Api {
    /// The engine API for `endpoint`, made as Docker's `initialize` makes its
    /// client. Each failure is Docker's `Failed to initialize: …`, checked in
    /// Docker's order: the TLS files the endpoint names, an `ssh://` host's
    /// URL or a TCP host's TLS configuration, `headers` (the parsed
    /// `DOCKER_CUSTOM_HEADERS`), the host itself and a socket path too long
    /// to use, then `api_version` (`DOCKER_API_VERSION`).
    pub fn new(endpoint: &Endpoint, config_dir: &Path, env: &Environment, headers: Result<Vec<(String, String)>, String>, api_version: Option<&str>) -> Result<Api, Failure> {
        let fail = |detail: String| Failure::general(format!("Failed to initialize: {detail}"));
        let material = endpoint.tls_material(config_dir).map_err(|e| fail(format!("unable to resolve docker endpoint: {e}")))?;
        if endpoint.source != Source::CtrsDefault {
            gourl::Url::parse(&endpoint.host).map_err(fail)?;
        }
        let proto = endpoint.host.split_once("://").map_or("", |(proto, _)| proto);
        let helper = if proto == "ssh" { Some(ssh::Command::ssh(&ssh::parse(&endpoint.host).map_err(fail)?).map_err(fail)?) } else { None };
        let tls = if helper.is_none() && !matches!(proto, "unix" | "npipe" | "fd") { material.connector().map_err(fail)? } else { None };
        let headers = headers.map_err(fail)?;
        let (dialer, host, url_host, base_path) = match helper {
            Some(command) => (Dialer::Command { command, env: env.clone() }, format!("http://{}", ssh::HELPER_HOST), ssh::HELPER_HOST.to_owned(), String::new()),
            None => match endpoint.address().map_err(fail)? {
                Address::Unix(socket) => {
                    super::transport::check_socket_path(&socket).map_err(fail)?;
                    let escaped = host_escape(&socket.to_string_lossy());
                    (Dialer::Unix(socket), endpoint.host.clone(), escaped, String::new())
                }
                Address::Tcp { address, base_path } => {
                    let escaped = host_escape(&address);
                    (Dialer::Tcp { address, tls }, endpoint.host.clone(), escaped, base_path)
                }
                Address::Ssh(url) => unreachable!("{url} has the ssh scheme, so its helper was made above"),
            },
        };
        let mut api = Api {
            transport: Transport::new(dialer),
            host,
            url_host,
            base_path: base_path.trim_end_matches('/').to_owned(),
            version: MAX_API_VERSION.to_owned(),
            negotiated: false,
            pinged: false,
            user_agent: user_agent(),
            headers: Vec::new(),
            ping: None,
        };
        api.set_headers(headers);
        if let Some(raw) = api_version {
            let trimmed = raw.trim();
            let value = trimmed.strip_prefix('v').unwrap_or(trimmed);
            if !value.is_empty() {
                let version = parse_api_version(value).map_err(|e| Failure::general(format!("Failed to initialize: invalid API version ({trimmed}): {e}")))?;
                api.version = version;
                api.negotiated = true;
            }
        }
        Ok(api)
    }

    /// How this client's connections are made, for `system dial-stdio`.
    pub fn transport(&self) -> &Transport {
        &self.transport
    }

    /// Headers every request carries (`HttpHeaders`, `DOCKER_CUSTOM_HEADERS`),
    /// after Go's canonical capitalization; they never replace `User-Agent`
    /// or `Host`.
    pub fn set_headers(&mut self, headers: Vec<(String, String)>) {
        self.headers = headers.into_iter().map(|(k, v)| (canonical_header(&k), v)).filter(|(k, _)| k != "User-Agent" && k != "Host").collect();
    }

    /// The API version requests use now.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// The host, as errors name it.
    #[expect(dead_code, reason = "interface for the commands and plugin host that follow")]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The first ping's answer, once one succeeded.
    pub fn ping(&mut self) -> Option<&Ping> {
        if !self.pinged {
            self.negotiate(true, Some(PING_DEADLINE));
        }
        self.ping.as_ref()
    }

    /// Pings and lowers the version to the server's. Failures are not
    /// reported here; the request that follows reports its own. `deadline`
    /// bounds the ping: Docker's limit for the first one, which
    /// `initializeFromClient` makes, and none for the one a request makes
    /// while the version is still unnegotiated (moby's `checkVersion`).
    fn negotiate(&mut self, force: bool, deadline: Option<Duration>) {
        if self.negotiated && !force {
            return;
        }
        self.pinged = true;
        let Ok(ping) = self.send_ping(deadline) else { return };
        let server = ping.api_version.clone();
        self.ping = Some(ping);
        let Some(server) = server.filter(|v| !v.is_empty()) else {
            self.version = MAX_API_VERSION.to_owned();
            self.negotiated = true;
            return;
        };
        let Ok(server) = parse_api_version(&server) else { return };
        if version_less(&server, MIN_API_VERSION) {
            return;
        }
        if version_less(&server, &self.version) {
            self.version = server;
        }
        self.negotiated = true;
    }

    fn send_ping(&self, deadline: Option<Duration>) -> Result<Ping, ApiError> {
        let target = format!("{}/_ping", self.base_path);
        let head = self.send_raw("HEAD", &target, RequestBody::Empty, deadline);
        let response = match head {
            Ok(response) if response.status == 200 => response,
            _ => {
                let response = self.send_raw("GET", &target, RequestBody::Empty, deadline)?;
                let ping = ping_of(&response);
                self.check(response, "GET", &target)?;
                return Ok(ping);
            }
        };
        Ok(ping_of(&response))
    }

    /// Sends a request to `/v<version><path>`, with `path` escaped as Go
    /// escapes a URL path; a status of 400 or more becomes
    /// [`ApiError::Status`].
    pub fn request(&mut self, method: &str, path: &str, query: &Query, body: RequestBody<'_>) -> Result<Response, ApiError> {
        let target = self.target(path, query);
        let response = self.send_raw(method, &target, body, None)?;
        self.check(response, method, &target)
    }

    pub fn get(&mut self, path: &str, query: &Query) -> Result<Response, ApiError> {
        self.request("GET", path, query, RequestBody::Empty)
    }

    /// [`Api::request`] with more headers, such as `X-Registry-Auth`.
    pub fn request_with(&mut self, method: &str, path: &str, query: &Query, extra: &[(String, String)], body: RequestBody<'_>) -> Result<Response, ApiError> {
        let target = self.target(path, query);
        let response = self.send_with(method, &target, extra, body, None)?;
        self.check(response, method, &target)
    }

    /// A `POST` asking to upgrade the connection to a raw stream, as moby's
    /// `postHijacked` sends it (`Connection: Upgrade`, `Upgrade: tcp`). The
    /// answer is returned whatever its status: the caller wants `101`, and
    /// Docker reports any other status by its number. An unreachable engine
    /// fails with the hijack's own words.
    pub fn upgrade(&mut self, path: &str, query: &Query, content_type: &str, body: &[u8]) -> Result<Response, ApiError> {
        let target = self.target(path, query);
        let extra = [("Connection".to_owned(), "Upgrade".to_owned()), ("Upgrade".to_owned(), "tcp".to_owned())];
        let body = RequestBody::Bytes { content_type, data: body };
        let mut headers = vec![("User-Agent".to_owned(), self.user_agent.clone())];
        let mut custom = self.headers.clone();
        custom.sort();
        headers.extend(custom);
        headers.extend(extra);
        let request = Request { method: "POST", target: &target, headers, body };
        self.transport.send(request, None).map_err(|e| match e {
            TransportError::Connect(e) => ApiError::Connect(format!("cannot connect to the Docker daemon. Is 'docker daemon' running on this host?: {}", e.text())),
            e => self.transport_error(e, "POST", &target),
        })
    }

    /// The negotiated `/v<version><path>?<query>`, escaped as Go escapes it.
    fn target(&mut self, path: &str, query: &Query) -> String {
        if !self.pinged {
            self.negotiate(true, Some(PING_DEADLINE));
        }
        self.negotiate(false, None);
        let encoded = query.encode();
        let path = escape_path(&format!("{}/v{}{path}", self.base_path, self.version));
        if encoded.is_empty() { path } else { format!("{path}?{encoded}") }
    }

    /// A GET whose whole body is read.
    pub fn get_body(&mut self, path: &str, query: &Query, limit: usize) -> Result<Vec<u8>, ApiError> {
        let mut response = self.get(path, query)?;
        response.body.read_to_end_limited(limit).map_err(|e| ApiError::body(&e))
    }

    fn send_raw(&self, method: &str, target: &str, body: RequestBody<'_>, deadline: Option<Duration>) -> Result<Response, ApiError> {
        self.send_with(method, target, &[], body, deadline)
    }

    fn send_with(&self, method: &str, target: &str, extra: &[(String, String)], body: RequestBody<'_>, deadline: Option<Duration>) -> Result<Response, ApiError> {
        let mut headers = vec![("User-Agent".to_owned(), self.user_agent.clone())];
        let mut custom = self.headers.clone();
        custom.sort();
        headers.extend(custom);
        headers.extend(extra.iter().cloned());
        let request = Request { method, target, headers, body };
        self.transport.send(request, deadline).map_err(|e| self.transport_error(e, method, target))
    }

    /// The URL Go's client puts in its messages: the socket path escaped as
    /// a host, the TCP address, or the helper's dummy host.
    pub fn url(&self, target: &str) -> String {
        format!("{}://{}{target}", self.transport.dialer().scheme(), self.url_host)
    }

    fn transport_error(&self, e: TransportError, method: &str, target: &str) -> ApiError {
        let op = format!("{}{}", &method[..1], method[1..].to_ascii_lowercase());
        let https = self.transport.dialer().scheme() == "https";
        let failed = |detail: String| {
            let message = format!("{op} \"{}\": {detail}", self.url(target));
            if https && (detail.contains("handshake failure") || detail.contains("bad certificate")) {
                return ApiError::Exchange(format!("the server probably has client authentication (--tlsverify) enabled; check your TLS client certification settings: {message}"));
            }
            ApiError::Exchange(format!("error during connect: {message}"))
        };
        match e {
            TransportError::Connect(e) => self.connect_error(&e, failed),
            TransportError::Malformed(detail) => {
                if !https && detail.contains("malformed HTTP response") {
                    ApiError::Exchange(format!("{op} \"{}\": {detail}.\n* Are you trying to connect to a TLS-enabled daemon without TLS?", self.url(target)))
                } else {
                    failed(detail)
                }
            }
            TransportError::Io(e) => failed(io_text(&e)),
        }
    }

    /// moby's `doRequest` for a request that got no connection.
    fn connect_error(&self, e: &ConnectError, failed: impl Fn(String) -> ApiError) -> ApiError {
        let refused = || ApiError::Connect(format!("Cannot connect to the Docker daemon at {}. Is the docker daemon running?", self.host));
        match e {
            ConnectError::Dial { error, .. } if error.kind() == io::ErrorKind::NotFound => ApiError::Connect(format!("failed to connect to the docker API at {}; check if the path is correct and if the daemon is running: {}", self.host, e.text())),
            ConnectError::Dial { error, .. } if error.kind() == io::ErrorKind::PermissionDenied => ApiError::Connect(format!("permission denied while trying to connect to the docker API at {}", self.host)),
            ConnectError::Dial { network: "unix", .. } => refused(),
            ConnectError::Dial { error, .. } if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::ConnectionRefused) => refused(),
            ConnectError::Lookup(text) => ApiError::Connect(format!("failed to connect to the docker API at {}: {text}", self.host)),
            ConnectError::Dial { .. } | ConnectError::Address(_) | ConnectError::Tls(_) | ConnectError::Command(_) => match failed(e.text()) {
                ApiError::Exchange(message) => ApiError::Connect(message),
                other => other,
            },
        }
    }

    /// Docker's `checkResponseErr`.
    fn check(&self, mut response: Response, method: &str, target: &str) -> Result<Response, ApiError> {
        if response.status < 400 {
            return Ok(response);
        }
        let status = response.status;
        let status_text = if response.reason.is_empty() { status.to_string() } else { format!("{status} {}", response.reason) };
        let url = self.url(target);
        let body = if method == "HEAD" {
            Vec::new()
        } else {
            match response.body.read_to_end_limited(ERROR_BODY_LIMIT) {
                Ok(body) => body,
                Err(e) if e.kind() == io::ErrorKind::Other => {
                    return Err(ApiError::Status { status, message: format!("request returned {status_text} with a message (> {ERROR_BODY_LIMIT} bytes) for API route and version {url}, check if the server supports the requested API version") });
                }
                Err(e) => return Err(ApiError::body(&e)),
            }
        };
        if body.is_empty() {
            return Err(ApiError::Status { status, message: format!("request returned {status_text} for API route and version {url}, check if the server supports the requested API version") });
        }
        let message = if response.header("Content-Type") == Some("application/json") {
            match super::value::unmarshal_serde(&body) {
                Err(e) => return Err(ApiError::Status { status, message: format!("error reading JSON: {e}") }),
                Ok(value) => match value.get("message").and_then(serde_json::Value::as_str).map(str::trim) {
                    Some(text) if !text.is_empty() => format!("Error response from daemon: {text}"),
                    _ => format!("Error response from daemon: API returned a {status} ({}) but provided no error-message", status_reason(status)),
                },
            }
        } else {
            format!("Error response from daemon: {}", String::from_utf8_lossy(&body).trim())
        };
        Err(ApiError::Status { status, message })
    }
}

fn ping_of(response: &Response) -> Ping {
    let header = |name: &str| response.header(name).filter(|v| !v.is_empty()).map(str::to_owned);
    Ping {
        api_version: header("Api-Version"),
        os_type: header("Ostype"),
        experimental: response.header("Docker-Experimental") == Some("true"),
        builder_version: header("Builder-Version"),
        swarm: header("Swarm"),
    }
}

/// Go's `http.CanonicalHeaderKey` for a valid token: each `-`-separated
/// part capitalized.
pub fn canonical_header(key: &str) -> String {
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)) {
        return key.to_owned();
    }
    let mut out = String::with_capacity(key.len());
    let mut upper = true;
    for c in key.chars() {
        out.push(if upper { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() });
        upper = c == '-';
    }
    out
}

/// moby's `parseAPIVersion`: `MAJOR.MINOR`, normalized.
pub fn parse_api_version(v: &str) -> Result<String, &'static str> {
    if v.starts_with('v') {
        return Err("must be formatted <major>.<minor>");
    }
    if v.trim().is_empty() {
        return Err("value is empty");
    }
    let Some((major, minor)) = v.split_once('.') else { return Err("must be formatted <major>.<minor>") };
    let major: i64 = major.parse().map_err(|_| "invalid major version: must be formatted <major>.<minor>")?;
    let minor: i64 = minor.parse().map_err(|_| "invalid minor version: must be formatted <major>.<minor>")?;
    Ok(format!("{major}.{minor}"))
}

/// moby's `versions.LessThan`: dot-separated numeric comparison.
pub fn version_less(a: &str, b: &str) -> bool {
    let parts = |v: &str| v.split('.').map(|p| p.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>();
    let (a, b) = (parts(a), parts(b));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y {
            return x < y;
        }
    }
    false
}

/// Go's text for an error on an engine connection: a TLS failure in
/// `crypto/tls` words, anything else as its errno or own text.
fn io_text(e: &io::Error) -> String {
    match e.get_ref().and_then(|inner| inner.downcast_ref::<SendError>()) {
        Some(tls) => super::registry_client::tls_text(tls).unwrap_or_else(|| tls.to_string()),
        None => super::errno_text(e),
    }
}

/// How Go's `url.URL.String` escapes a host: everything but unreserved
/// characters and sub-delimiters.
fn host_escape(host: &str) -> String {
    let mut out = String::with_capacity(host.len());
    for b in host.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'=' | b':' | b'[' | b']' | b'<' | b'>' | b'"' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Go's `http.StatusText` for the statuses an engine sends.
pub fn status_reason(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        409 => "Conflict",
        412 => "Precondition Failed",
        413 => "Request Entity Too Large",
        415 => "Unsupported Media Type",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_parse_and_compare_as_moby_does() {
        assert_eq!(parse_api_version("1.044"), Ok("1.44".to_owned()));
        assert_eq!(parse_api_version("abc"), Err("must be formatted <major>.<minor>"));
        assert_eq!(parse_api_version("1.x"), Err("invalid minor version: must be formatted <major>.<minor>"));
        assert!(version_less("1.9", "1.40") && version_less("1.47", "1.57") && !version_less("1.57", "1.57"));
    }

    #[test]
    fn queries_and_hosts_escape_as_go_does() {
        let mut q = Query::new();
        q.push("filters", r#"{"label":{"a=b c":true}}"#);
        q.push("all", "1");
        assert_eq!(q.encode(), "all=1&filters=%7B%22label%22%3A%7B%22a%3Db+c%22%3Atrue%7D%7D");
        assert_eq!(host_escape("/tmp/c1f-x.sock"), "%2Ftmp%2Fc1f-x.sock");
        assert_eq!(escape_path("/containers/a b?#%/json"), "/containers/a%20b%3F%23%25/json");
    }
}
