//! The Docker Engine API over [`Transport`]: version negotiation as the
//! moby client of Docker 29.10 does it, and its error text.

use std::io;
use std::time::Duration;

use super::endpoint::Endpoint;
use super::transport::Request;
use super::transport::RequestBody;
use super::transport::Response;
use super::transport::Transport;
use super::transport::TransportError;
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
    host: String,
    version: String,
    negotiated: bool,
    pinged: bool,
    user_agent: String,
    headers: Vec<(String, String)>,
    ping: Option<Ping>,
}

impl Api {
    /// `api_version` is `DOCKER_API_VERSION`. A socket path too long to use
    /// fails first, then a malformed version, each with Docker's text.
    pub fn new(endpoint: &Endpoint, api_version: Option<&str>) -> Result<Api, Failure> {
        super::transport::check_socket_path(&endpoint.socket).map_err(|e| Failure::general(format!("Failed to initialize: {e}")))?;
        let mut api = Api {
            transport: Transport::new(&endpoint.socket),
            host: endpoint.host.clone(),
            version: MAX_API_VERSION.to_owned(),
            negotiated: false,
            pinged: false,
            user_agent: user_agent(),
            headers: Vec::new(),
            ping: None,
        };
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

    /// The `unix://` host, as errors name it.
    #[expect(dead_code, reason = "interface for the commands and plugin host that follow")]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The first ping's answer, once one succeeded.
    pub fn ping(&mut self) -> Option<&Ping> {
        if !self.pinged {
            self.negotiate(true);
        }
        self.ping.as_ref()
    }

    /// Pings and lowers the version to the server's. Failures are not
    /// reported here; the request that follows reports its own.
    fn negotiate(&mut self, force: bool) {
        if self.negotiated && !force {
            return;
        }
        self.pinged = true;
        let Ok(ping) = self.send_ping() else { return };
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

    fn send_ping(&self) -> Result<Ping, ApiError> {
        let head = self.send_raw("HEAD", "/_ping", RequestBody::Empty, Some(PING_DEADLINE));
        let response = match head {
            Ok(response) if response.status == 200 => response,
            _ => {
                let response = self.send_raw("GET", "/_ping", RequestBody::Empty, Some(PING_DEADLINE))?;
                let ping = ping_of(&response);
                self.check(response, "GET", "/_ping")?;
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
            TransportError::Connect(e) => ApiError::Connect(format!("cannot connect to the Docker daemon. Is 'docker daemon' running on this host?: dial unix {}: connect: {}", self.transport.socket().display(), super::errno_text(&e))),
            e => self.transport_error(e, "POST", &target),
        })
    }

    /// The negotiated `/v<version><path>?<query>`, escaped as Go escapes it.
    fn target(&mut self, path: &str, query: &Query) -> String {
        if !self.pinged {
            self.negotiate(true);
        } else {
            self.negotiate(false);
        }
        let encoded = query.encode();
        let path = escape_path(&format!("/v{}{path}", self.version));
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
    /// a host.
    pub fn url(&self, target: &str) -> String {
        format!("http://{}{target}", host_escape(&self.transport.socket().to_string_lossy()))
    }

    fn transport_error(&self, e: TransportError, method: &str, target: &str) -> ApiError {
        let op = format!("{}{}", &method[..1], method[1..].to_ascii_lowercase());
        match e {
            TransportError::Connect(e) => ApiError::Connect(self.connect_message(&e)),
            TransportError::Malformed(detail) => {
                let message = format!("{op} \"{}\": {detail}", self.url(target));
                if detail.contains("malformed HTTP response") {
                    ApiError::Exchange(format!("{message}.\n* Are you trying to connect to a TLS-enabled daemon without TLS?"))
                } else {
                    ApiError::Exchange(format!("error during connect: {message}"))
                }
            }
            TransportError::Io(e) => ApiError::Exchange(format!("error during connect: {op} \"{}\": {}", self.url(target), super::errno_text(&e))),
        }
    }

    fn connect_message(&self, e: &io::Error) -> String {
        let socket = self.transport.socket().display();
        match e.kind() {
            io::ErrorKind::NotFound => format!("failed to connect to the docker API at {}; check if the path is correct and if the daemon is running: dial unix {socket}: connect: no such file or directory", self.host),
            io::ErrorKind::PermissionDenied => format!("permission denied while trying to connect to the docker API at {}", self.host),
            _ => format!("Cannot connect to the Docker daemon at {}. Is the docker daemon running?", self.host),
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
